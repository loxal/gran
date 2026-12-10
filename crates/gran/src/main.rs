// SPDX-FileCopyrightText: Copyright 2026 Alexander Orlov <info@lifub.com>

//! `gran` - CLI to build deterministic GranOS / Linux initramfs images, launch
//! GranOS (Asterinas framekernel) or baseline Linux guests in QEMU/KVM, and run
//! reproducible HTTP/1.1 benchmarks and tier comparisons.

mod bench;
mod cpio;
mod doctor;
mod qemu;
mod runner;

use std::fs;
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};

use bench::{
    BenchReport, BenchSpec, compare_reports, execute_bench, render_bench_markdown,
    render_comparison_markdown,
};
use cpio::CpioBuilder;
use doctor::{render_doctor_text, run_doctor};
use qemu::{
    Accel, KernelKind, Machine, NetConfig, Offloads, PortForward, QemuSpec,
    default_memory_mib_for_mode,
};
use runner::{
    RunOptions, RunOutcome, format_cpu_list, parse_cpu_list, parse_http_url, run_qemu,
    single_core_tap_pin_warning,
};

#[derive(Debug, Parser)]
#[command(
    name = "gran",
    version,
    about = "GranOS / Linux KVM microVM builder, runner, and HTTP benchmark CLI"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Check host readiness (QEMU, KVM, vhost-net, vhost-vsock, mke2fs, openssl, rustup).
    Doctor {
        /// Emit machine-readable JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Build a deterministic SVR4 newc initramfs (.cpio or .cpio.gz).
    BuildInitramfs(BuildInitramfsArgs),
    /// Print the exact qemu-system-x86_64 command for a guest specification.
    QemuCmd(QemuArgs),
    /// Boot a GranOS or Linux guest in QEMU and detect readiness.
    Run(RunArgs),
    /// Run a warmup + N-round pure-Rust HTTP/1.1 benchmark and write JSON/Markdown results.
    Bench(BenchArgs),
    /// Compare baseline and candidate benchmark JSON reports.
    Compare(CompareArgs),
}

#[derive(Debug, Args)]
struct BuildInitramfsArgs {
    /// Path to static Linux `gran-init` binary placed at `/init`.
    #[arg(long)]
    init: PathBuf,
    /// Output `.cpio` (or `.cpio.gz` with `--gzip`) path.
    #[arg(long)]
    output: PathBuf,
    /// Optional primary static Linux binary placed at `/bin/app` (`0755`).
    #[arg(long)]
    app: Option<PathBuf>,
    /// Optional companion/proxy static Linux binary placed at `/bin/proxy` (`0755`).
    #[arg(long)]
    proxy: Option<PathBuf>,
    /// Optional CA certificate bundle installed at `/etc/ssl/certs/ca-certificates.crt`.
    #[arg(long)]
    ca_bundle: Option<PathBuf>,
    /// Bundle deterministic benchmark fixtures (`index.html`, 4 KiB, 64 KiB) under `/srv/www/`.
    #[arg(long, default_value_t = false)]
    with_bench_fixtures: bool,
    /// Compress the initramfs with gzip (writes `.cpio.gz`; adds ~564-694 ms to GranOS cold boot).
    #[arg(long, default_value_t = false)]
    gzip: bool,
    /// Extra host files to include as `GUEST_PATH=HOST_PATH` (repeatable; preserves host exec bit).
    #[arg(long = "file")]
    files: Vec<String>,
    /// Extra symlinks to include as `GUEST_PATH=TARGET` (repeatable).
    #[arg(long = "symlink")]
    symlinks: Vec<String>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum KernelKindArg {
    GranPvh,
    LinuxBzimage,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum AccelArg {
    Kvm,
    Tcg,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum MachineArg {
    Q35,
    Microvm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum NetModeArg {
    None,
    Tap,
    User,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OffloadsArg {
    Off,
    On,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum GuestMode {
    Probe,
    Service,
    Exec,
}

impl GuestMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Probe => "probe",
            Self::Service => "service",
            Self::Exec => "exec",
        }
    }
}

#[derive(Debug, Args, Clone)]
struct QemuArgs {
    #[arg(long, default_value = "qemu-system-x86_64")]
    qemu_bin: String,
    #[arg(long, value_enum, default_value_t = KernelKindArg::GranPvh)]
    kernel_kind: KernelKindArg,
    #[arg(long)]
    kernel: PathBuf,
    #[arg(long)]
    initrd: PathBuf,
    #[arg(long, value_enum, default_value_t = AccelArg::Kvm)]
    accel: AccelArg,
    #[arg(long)]
    cpu: Option<String>,
    #[arg(long, value_enum, default_value_t = MachineArg::Q35)]
    machine: MachineArg,
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..))]
    cpus: u8,
    /// Guest RAM in MiB (defaults to 512 for `probe`/`exec` and 1024 for `service`).
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    memory_mib: Option<u32>,
    /// Pin QEMU to specific host CPUs on Linux (e.g. `0-1` for SMP=1 + TAP `vhost=off`).
    #[arg(long)]
    pin_cpus: Option<String>,
    #[arg(long, value_enum, default_value_t = NetModeArg::User)]
    net: NetModeArg,
    /// TAP interface name for `--net tap` (defaults to `tap-gran0`).
    #[arg(long)]
    tap_ifname: Option<String>,
    /// Enable kernel `vhost-net` for `--net tap` (defaults to `false`).
    #[arg(long)]
    vhost: Option<bool>,
    /// Enable or disable `virtio-net` offloads (defaults to `off` for `--net tap`/`user`; invalid with `--net none`).
    #[arg(long, value_enum)]
    offloads: Option<OffloadsArg>,
    /// TCP port forward `HOST_PORT:GUEST_PORT` for `--net user` (repeatable; none bound by default).
    #[arg(long = "hostfwd")]
    hostfwds: Vec<String>,
    /// Attach an AF_VSOCK device with guest CID (`3 <= CID < 4294967295`; requires `--machine q35`).
    #[arg(long, value_name = "CID")]
    vsock_cid: Option<u32>,
    /// Attach a writable raw ext2 data disk mounted at `/data` (cannot combine with `--ro-disk`).
    #[arg(long)]
    data_disk: Option<PathBuf>,
    /// Attach a read-only raw ext2 input disk mounted `MS_RDONLY` at `/input` (cannot combine with `--data-disk`).
    #[arg(long)]
    ro_disk: Option<PathBuf>,
    #[arg(long, value_enum, default_value_t = GuestMode::Service)]
    mode: GuestMode,
    #[arg(long, default_value_t = false)]
    exit_after_ready: bool,
    #[arg(long, default_value_t = false)]
    self_check: bool,
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    report_rss: bool,
    #[arg(long = "cmdline")]
    extra_cmdline: Vec<String>,
}

impl QemuArgs {
    fn to_spec(&self) -> Result<QemuSpec, String> {
        let net = match self.net {
            NetModeArg::None => {
                if self.tap_ifname.is_some() || self.vhost.is_some() || self.offloads.is_some() {
                    return Err(
                        "--tap-ifname, --vhost, and --offloads cannot be combined with --net none"
                            .to_string(),
                    );
                }
                if !self.hostfwds.is_empty() {
                    return Err("--hostfwd cannot be combined with --net none".to_string());
                }
                NetConfig::None
            }
            NetModeArg::Tap => {
                if !self.hostfwds.is_empty() {
                    return Err("--hostfwd is only valid with --net user".to_string());
                }
                let offloads = match self.offloads.unwrap_or(OffloadsArg::Off) {
                    OffloadsArg::Off => Offloads::Off,
                    OffloadsArg::On => Offloads::On,
                };
                NetConfig::Tap {
                    ifname: self
                        .tap_ifname
                        .clone()
                        .unwrap_or_else(|| "tap-gran0".to_string()),
                    vhost: self.vhost.unwrap_or(false),
                    offloads,
                }
            }
            NetModeArg::User => {
                if self.tap_ifname.is_some() || self.vhost.is_some() {
                    return Err(
                        "--tap-ifname and --vhost are only valid with --net tap".to_string()
                    );
                }
                let offloads = match self.offloads.unwrap_or(OffloadsArg::Off) {
                    OffloadsArg::Off => Offloads::Off,
                    OffloadsArg::On => Offloads::On,
                };
                let hostfwds = self
                    .hostfwds
                    .iter()
                    .map(|raw| PortForward::parse(raw))
                    .collect::<Result<Vec<_>, _>>()?;
                NetConfig::User { hostfwds, offloads }
            }
        };
        let mode_str = self.mode.as_str();
        let memory_mib = self
            .memory_mib
            .unwrap_or_else(|| default_memory_mib_for_mode(mode_str));
        let spec = QemuSpec {
            qemu_bin: self.qemu_bin.clone(),
            kernel_kind: match self.kernel_kind {
                KernelKindArg::GranPvh => KernelKind::GranPvh,
                KernelKindArg::LinuxBzimage => KernelKind::LinuxBzImage,
            },
            kernel_path: self.kernel.clone(),
            initrd_path: self.initrd.clone(),
            accel: match self.accel {
                AccelArg::Kvm => Accel::Kvm,
                AccelArg::Tcg => Accel::Tcg,
            },
            cpu: self.cpu.clone(),
            machine: match self.machine {
                MachineArg::Q35 => Machine::Q35,
                MachineArg::Microvm => Machine::Microvm,
            },
            cpus: self.cpus,
            memory_mib,
            net,
            vsock_cid: self.vsock_cid,
            data_disk: self.data_disk.clone(),
            ro_disk: self.ro_disk.clone(),
            mode: mode_str.to_string(),
            exit_after_ready: self.exit_after_ready,
            self_check: self.self_check,
            report_rss: self.report_rss,
            extra_cmdline: self.extra_cmdline.clone(),
        };
        spec.validate()?;
        Ok(spec)
    }
}

#[derive(Debug, Args)]
struct RunArgs {
    #[command(flatten)]
    qemu: QemuArgs,
    /// Timeout in seconds to wait for `GRAN_READY`.
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..))]
    timeout_secs: u64,
    /// Run host-side smoke check after readiness, then shut down.
    #[arg(long, conflicts_with = "exit_after_ready")]
    smoke: bool,
    /// Explicit cleartext HTTP URL to probe under `--smoke` (service mode).
    #[arg(long, requires = "smoke")]
    smoke_url: Option<String>,
    /// Optional HTTP `Host` header override for `--smoke`.
    #[arg(long, requires = "smoke")]
    smoke_host: Option<String>,
    /// Expected HTTP status code for `--smoke` (defaults to `200`).
    #[arg(long, requires = "smoke")]
    smoke_expect_status: Option<u16>,
    /// Guest IP address probed by `--smoke` under `--net tap` (defaults to `10.0.2.15`).
    #[arg(long, requires = "smoke", conflicts_with = "smoke_url")]
    guest_ip: Option<String>,
    /// Suppress forwarding guest serial lines to stderr.
    #[arg(long)]
    quiet_serial: bool,
    /// Emit structured RunOutcome JSON on stdout.
    #[arg(long)]
    json: bool,
}

impl RunArgs {
    fn build_run_inputs(&self) -> Result<(QemuSpec, RunOptions), String> {
        if self.smoke && self.qemu.exit_after_ready {
            return Err(
                "--smoke cannot be combined with --exit-after-ready (--smoke already shuts down QEMU after probing)"
                    .to_string(),
            );
        }
        if !self.smoke
            && (self.smoke_url.is_some()
                || self.smoke_host.is_some()
                || self.smoke_expect_status.is_some()
                || self.guest_ip.is_some())
        {
            return Err(
                "--smoke-url, --smoke-host, --smoke-expect-status, and --guest-ip require --smoke"
                    .to_string(),
            );
        }
        if self.guest_ip.is_some() && self.smoke_url.is_some() {
            return Err(
                "--guest-ip cannot be combined with --smoke-url (--smoke-url already specifies the target address)"
                    .to_string(),
            );
        }
        if self.guest_ip.is_some() && !matches!(self.qemu.net, NetModeArg::Tap) {
            return Err(
                "--guest-ip is only valid with --smoke and --net tap (under --net user, smoke checks connect via 127.0.0.1 hostfwd ports)"
                    .to_string(),
            );
        }
        if self.qemu.mode != GuestMode::Service
            && (self.smoke_url.is_some()
                || self.smoke_host.is_some()
                || self.smoke_expect_status.is_some()
                || self.guest_ip.is_some())
        {
            return Err(
                "--smoke-url, --smoke-host, --smoke-expect-status, and --guest-ip are only valid with --mode service"
                    .to_string(),
            );
        }
        if self.smoke && self.qemu.mode == GuestMode::Service && self.qemu.net == NetModeArg::None {
            return Err(
                "--smoke in service mode requires networking (use --self-check with --net none)"
                    .to_string(),
            );
        }
        if self.smoke
            && self.qemu.mode == GuestMode::Service
            && self.qemu.net == NetModeArg::User
            && self.smoke_url.is_none()
            && self.qemu.hostfwds.is_empty()
        {
            return Err(
                "--smoke in service mode with --net user requires --hostfwd HOST_PORT:GUEST_PORT or --smoke-url http://..."
                    .to_string(),
            );
        }
        if let Some(url) = self.smoke_url.as_deref() {
            parse_http_url(url)?;
        }
        let guest_ip = match self.guest_ip.as_deref() {
            Some(raw) => {
                let parsed: IpAddr = raw.trim().parse().map_err(|e| {
                    format!("invalid --guest-ip {raw:?}; expected IPv4 or IPv6 address: {e}")
                })?;
                Some(parsed.to_string())
            }
            None => None,
        };

        let spec = self.qemu.to_spec()?;
        let opts = RunOptions {
            timeout: Duration::from_secs(self.timeout_secs),
            smoke: self.smoke,
            smoke_url: self.smoke_url.clone(),
            smoke_host: self.smoke_host.clone(),
            smoke_expect_status: self.smoke_expect_status.unwrap_or(200),
            echo_serial: !self.quiet_serial,
            guest_ip,
            pin_cpus: self.qemu.pin_cpus.clone(),
        };
        Ok((spec, opts))
    }
}

#[derive(Debug, Args)]
struct BenchArgs {
    #[arg(long)]
    label: String,
    #[arg(long)]
    tier: String,
    #[arg(long)]
    url: String,
    #[arg(long)]
    host: Option<String>,
    #[arg(long = "header")]
    headers: Vec<String>,
    #[arg(long, short = 'c', default_value_t = 16, value_parser = clap::value_parser!(u32).range(1..))]
    concurrency: u32,
    #[arg(
        long,
        short = 'n',
        conflicts_with = "duration_secs",
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    requests: Option<u64>,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    duration_secs: Option<u64>,
    /// Warmup duration in seconds (default 2s when `--warmup-requests` is omitted; 0 disables warmup).
    #[arg(long)]
    warmup_duration_secs: Option<u64>,
    /// Warmup request count (conflicts with `--warmup-duration-secs`; 0 disables warmup).
    #[arg(long, conflicts_with = "warmup_duration_secs")]
    warmup_requests: Option<u64>,
    #[arg(long, default_value_t = 3, value_parser = parse_nonzero_usize)]
    rounds: usize,
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..))]
    connect_timeout_secs: u64,
    #[arg(long, default_value_t = 15, value_parser = clap::value_parser!(u64).range(1..))]
    max_time_secs: u64,
    #[arg(long)]
    assert_status: Option<u16>,
    #[arg(long)]
    json_out: Option<PathBuf>,
    #[arg(long)]
    md_out: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct CompareArgs {
    #[arg(long)]
    baseline: PathBuf,
    #[arg(long)]
    candidate: PathBuf,
    #[arg(long)]
    json_out: Option<PathBuf>,
    #[arg(long)]
    md_out: Option<PathBuf>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("gran: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_outcome_exit_code(outcome: &RunOutcome) -> ExitCode {
    if outcome.ready.mode != "exec" {
        return ExitCode::SUCCESS;
    }
    if let Some(code) = outcome.guest_exit_code {
        return if code == 0 {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(code.clamp(1, 255) as u8)
        };
    }
    match outcome.exit_status.as_deref() {
        Some("exit-code:0") | Some("exit:0") => ExitCode::SUCCESS,
        Some(status) => {
            if let Some(sig) = status
                .strip_prefix("signal:")
                .and_then(|s| s.parse::<i32>().ok())
                && sig > 0
            {
                ExitCode::from(sig.saturating_add(128).clamp(1, 255) as u8)
            } else {
                ExitCode::FAILURE
            }
        }
        None => ExitCode::FAILURE,
    }
}

fn dispatch(cli: Cli) -> Result<ExitCode, String> {
    match cli.command {
        Commands::Doctor { json } => {
            let report = run_doctor();
            if json {
                let s = serde_json::to_string_pretty(&report)
                    .map_err(|e| format!("serialize doctor JSON: {e}"))?;
                println!("{s}");
            } else {
                print!("{}", render_doctor_text(&report));
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::BuildInitramfs(args) => {
            handle_build_initramfs(args)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::QemuCmd(args) => {
            let spec = args.to_spec()?;
            let (cmd, warning) = format_qemu_cmd(&spec, args.pin_cpus.as_deref())?;
            if let Some(warn) = warning {
                eprintln!("gran: warning: {warn}");
            }
            println!("{cmd}");
            Ok(ExitCode::SUCCESS)
        }
        Commands::Run(args) => {
            let (spec, opts) = args.build_run_inputs()?;
            let outcome = run_qemu(&spec, &opts)?;
            if args.json {
                let s = serde_json::to_string_pretty(&outcome)
                    .map_err(|e| format!("serialize RunOutcome: {e}"))?;
                println!("{s}");
            } else {
                let mut summary = format!(
                    "ready mode={} guest_boot_ms={} host_ready_ms={} kernel={}",
                    outcome.ready.mode,
                    outcome.ready.boot_ms,
                    outcome.host_ready_ms,
                    outcome.ready.kernel.as_deref().unwrap_or("unknown"),
                );
                if let Some(rss) = outcome.host_peak_rss_kib {
                    summary.push_str(&format!(" host_peak_rss_kib={rss}"));
                }
                if let Some(status) = outcome.exit_status.as_deref() {
                    summary.push_str(&format!(" exit_status={status}"));
                }
                println!("{summary}");
                for check in &outcome.smoke_checks {
                    println!(
                        "smoke [{}] {}: {}",
                        if check.ok { "PASS" } else { "FAIL" },
                        check.name,
                        check.detail
                    );
                }
            }
            Ok(run_outcome_exit_code(&outcome))
        }
        Commands::Bench(args) => {
            let (warmup_duration_secs, warmup_requests) =
                match (args.warmup_duration_secs, args.warmup_requests) {
                    (Some(secs), None) => (Some(secs), None),
                    (None, Some(reqs)) => (None, Some(reqs)),
                    (None, None) => (Some(2), None),
                    (Some(_), Some(_)) => {
                        return Err(
                            "--warmup-duration-secs and --warmup-requests cannot be combined"
                                .to_string(),
                        );
                    }
                };
            let spec = BenchSpec {
                label: args.label,
                tier: args.tier,
                url: args.url,
                host_header: args.host,
                extra_headers: args.headers,
                concurrency: args.concurrency,
                requests: if args.duration_secs.is_some() {
                    None
                } else {
                    Some(args.requests.unwrap_or(5000))
                },
                duration_secs: args.duration_secs,
                warmup_duration_secs,
                warmup_requests,
                rounds: args.rounds,
                connect_timeout_secs: args.connect_timeout_secs,
                max_time_secs: args.max_time_secs,
                assert_status: args.assert_status,
            };
            let report = execute_bench(&spec)?;
            let json = serde_json::to_string_pretty(&report)
                .map_err(|e| format!("serialize BenchReport: {e}"))?;
            let md = render_bench_markdown(&report);
            if let Some(path) = args.json_out {
                write_text_file(&path, &(json + "\n"))?;
            }
            if let Some(path) = args.md_out {
                write_text_file(&path, &md)?;
            }
            print!("{md}");
            Ok(ExitCode::SUCCESS)
        }
        Commands::Compare(args) => {
            let base_raw = fs::read_to_string(&args.baseline)
                .map_err(|e| format!("read baseline {}: {e}", args.baseline.display()))?;
            let cand_raw = fs::read_to_string(&args.candidate)
                .map_err(|e| format!("read candidate {}: {e}", args.candidate.display()))?;
            let base: BenchReport =
                serde_json::from_str(&base_raw).map_err(|e| format!("parse baseline JSON: {e}"))?;
            let cand: BenchReport = serde_json::from_str(&cand_raw)
                .map_err(|e| format!("parse candidate JSON: {e}"))?;
            let cmp = compare_reports(&base, &cand);
            let json = serde_json::to_string_pretty(&cmp)
                .map_err(|e| format!("serialize ComparisonReport: {e}"))?;
            let md = render_comparison_markdown(&[cmp]);
            if let Some(path) = args.json_out {
                write_text_file(&path, &(json + "\n"))?;
            }
            if let Some(path) = args.md_out {
                write_text_file(&path, &md)?;
            }
            print!("{md}");
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Deterministic generic static-file benchmark fixtures installed under `/srv/www/`
/// when `--with-bench-fixtures` is passed to `build-initramfs`.
fn static_bench_fixtures() -> Vec<(&'static str, Vec<u8>)> {
    let index =
        b"<!doctype html><html><head><title>GranOS</title></head><body>ok</body></html>\n".to_vec();
    let payload_4k: Vec<u8> = b"GRAN-4K\n".iter().copied().cycle().take(4096).collect();
    let payload_64k: Vec<u8> = b"GRAN-64K".iter().copied().cycle().take(65_536).collect();
    vec![
        ("index.html", index),
        ("payload-4k.bin", payload_4k.clone()),
        ("payload-4k.txt", payload_4k),
        ("payload-64k.bin", payload_64k),
    ]
}

fn assemble_initramfs(args: &BuildInitramfsArgs) -> Result<CpioBuilder, String> {
    let mut builder = CpioBuilder::new();
    for dir in [
        "/bin", "/data", "/dev", "/dev/shm", "/etc", "/input", "/proc", "/sys", "/tmp",
    ] {
        builder.add_dir(dir, 0o755)?;
    }

    builder.add_file_from_disk("/init", &args.init, 0o755)?;
    if let Some(app) = &args.app {
        builder.add_file_from_disk("/bin/app", app, 0o755)?;
    }
    if let Some(proxy) = &args.proxy {
        builder.add_file_from_disk("/bin/proxy", proxy, 0o755)?;
    }
    if let Some(ca) = &args.ca_bundle {
        builder.add_file_from_disk("/etc/ssl/certs/ca-certificates.crt", ca, 0o644)?;
    }
    if args.with_bench_fixtures {
        for (filename, content) in static_bench_fixtures() {
            builder.add_file_bytes(&format!("/srv/www/{filename}"), content, 0o644)?;
        }
    }

    for spec in &args.files {
        let (guest, host) = spec
            .split_once('=')
            .ok_or_else(|| format!("invalid --file {spec:?}; expected GUEST_PATH=HOST_PATH"))?;
        let host_path = PathBuf::from(host);
        let perms = extra_file_perms(&host_path)?;
        builder.add_file_from_disk(guest, &host_path, perms)?;
    }

    for spec in &args.symlinks {
        let (guest, target) = spec
            .split_once('=')
            .ok_or_else(|| format!("invalid --symlink {spec:?}; expected GUEST_PATH=TARGET"))?;
        builder.add_symlink(guest, target)?;
    }

    Ok(builder)
}

fn handle_build_initramfs(args: BuildInitramfsArgs) -> Result<(), String> {
    let builder = assemble_initramfs(&args)?;
    let use_gzip = args.gzip;
    let size = builder.write_to_path(&args.output, use_gzip)?;
    println!(
        "wrote {} ({size} bytes, gzip={}, app={}, proxy={}, fixtures={})",
        args.output.display(),
        use_gzip,
        args.app.is_some(),
        args.proxy.is_some(),
        args.with_bench_fixtures,
    );
    Ok(())
}

fn parse_nonzero_usize(raw: &str) -> Result<usize, String> {
    let val = raw
        .parse::<usize>()
        .map_err(|e| format!("invalid integer {raw:?}: {e}"))?;
    if val == 0 {
        return Err("value must be at least 1".to_string());
    }
    Ok(val)
}

fn extra_file_perms(host_path: &Path) -> Result<u32, String> {
    let meta = fs::metadata(host_path)
        .map_err(|e| format!("stat host file {}: {e}", host_path.display()))?;
    Ok(if (meta.permissions().mode() & 0o111) != 0 {
        0o755
    } else {
        0o644
    })
}

fn write_text_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    fs::write(path, content).map_err(|e| format!("write {}: {e}", path.display()))
}

fn format_qemu_cmd(
    spec: &QemuSpec,
    pin_cpus: Option<&str>,
) -> Result<(String, Option<&'static str>), String> {
    let argv = spec.build_args();
    let bin = shell_quote(&spec.qemu_bin);
    let preview = shell_preview(&argv);
    if let Some(pin) = pin_cpus {
        let pinned = parse_cpu_list(pin)?;
        let warning = single_core_tap_pin_warning(spec, &pinned);
        let cpu_spec = format_cpu_list(&pinned);
        Ok((format!("taskset -c {cpu_spec} {bin} {preview}"), warning))
    } else {
        Ok((format!("{bin} {preview}"), None))
    }
}

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '@' | '%' | '+' | '=' | ':' | ',' | '.' | '/' | '-' | '_')
        })
    {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

fn shell_preview(args: &[String]) -> String {
    args.iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::DirBuilder;
    use std::os::unix::fs::DirBuilderExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn create_test_temp_dir(prefix: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let candidate = base.join(format!("{prefix}-{pid}-{nanos}-{seq}"));
            let mut builder = DirBuilder::new();
            builder.mode(0o700);
            if builder.create(&candidate).is_ok() {
                return candidate;
            }
        }
        panic!("failed to create unique test temp dir");
    }

    #[test]
    fn qemu_mode_and_memory_defaults_and_net_modes() {
        assert!(
            Cli::try_parse_from([
                "gran", "qemu-cmd", "--kernel", "k", "--initrd", "i", "--mode", "bogus",
            ])
            .is_err()
        );

        for (mode, expected_mib) in [("probe", 512), ("exec", 512), ("service", 1024)] {
            let cli = Cli::try_parse_from([
                "gran",
                "qemu-cmd",
                "--kernel",
                "k",
                "--initrd",
                "i",
                "--mode",
                mode,
                "--pin-cpus",
                "0-1",
            ])
            .unwrap();
            let Commands::QemuCmd(qa) = cli.command else {
                panic!("expected QemuCmd");
            };
            assert_eq!(qa.pin_cpus.as_deref(), Some("0-1"));
            assert_eq!(qa.to_spec().unwrap().memory_mib, expected_mib);
        }

        // `--net tap` defaults to `tap-gran0` and `vhost = false`.
        let tap_cli = Cli::try_parse_from([
            "gran", "qemu-cmd", "--kernel", "k", "--initrd", "i", "--net", "tap",
        ])
        .unwrap();
        let Commands::QemuCmd(tap_args) = tap_cli.command else {
            panic!("expected QemuCmd");
        };
        assert_eq!(
            tap_args.to_spec().unwrap().net,
            NetConfig::Tap {
                ifname: "tap-gran0".to_string(),
                vhost: false,
                offloads: Offloads::Off,
            }
        );

        // `--net none` produces NetConfig::None.
        let none_cli = Cli::try_parse_from([
            "gran", "qemu-cmd", "--kernel", "k", "--initrd", "i", "--net", "none",
        ])
        .unwrap();
        let Commands::QemuCmd(none_args) = none_cli.command else {
            panic!("expected QemuCmd");
        };
        assert_eq!(none_args.to_spec().unwrap().net, NetConfig::None);

        // Explicit --memory-mib < 512 fails fast on gran-pvh.
        let cli_256 = Cli::try_parse_from([
            "gran",
            "qemu-cmd",
            "--kernel-kind",
            "gran-pvh",
            "--kernel",
            "k",
            "--initrd",
            "i",
            "--memory-mib",
            "256",
        ])
        .unwrap();
        let Commands::QemuCmd(qa_256) = cli_256.command else {
            panic!("expected QemuCmd");
        };
        assert!(qa_256.to_spec().is_err());
    }

    #[test]
    fn cli_rejects_silently_ignored_and_contradictory_flags() {
        // TAP-only flags fail under default `--net user` and `--net none`.
        for net_mode in ["user", "none"] {
            for extra in [["--tap-ifname", "tap-gran0"], ["--vhost", "true"]] {
                let cli = Cli::try_parse_from([
                    "gran", "qemu-cmd", "--kernel", "k", "--initrd", "i", "--net", net_mode,
                    extra[0], extra[1],
                ])
                .unwrap();
                let Commands::QemuCmd(qa) = cli.command else {
                    panic!("expected QemuCmd");
                };
                assert!(qa.to_spec().is_err());
            }
        }

        // `--offloads` fails under `--net none`.
        for offloads_val in ["off", "on"] {
            let cli = Cli::try_parse_from([
                "gran",
                "qemu-cmd",
                "--kernel",
                "k",
                "--initrd",
                "i",
                "--net",
                "none",
                "--offloads",
                offloads_val,
            ])
            .unwrap();
            let Commands::QemuCmd(qa) = cli.command else {
                panic!("expected QemuCmd");
            };
            assert!(
                qa.to_spec().is_err(),
                "--net none --offloads {offloads_val} must be rejected"
            );
        }

        // `--hostfwd` fails under `--net tap` and `--net none`.
        for net_mode in ["tap", "none"] {
            let cli = Cli::try_parse_from([
                "gran",
                "qemu-cmd",
                "--kernel",
                "k",
                "--initrd",
                "i",
                "--net",
                net_mode,
                "--hostfwd",
                "18080:8080",
            ])
            .unwrap();
            let Commands::QemuCmd(qa) = cli.command else {
                panic!("expected QemuCmd");
            };
            assert!(qa.to_spec().is_err());
        }

        // `--smoke` conflicts with `--exit-after-ready`.
        assert!(
            Cli::try_parse_from([
                "gran",
                "run",
                "--kernel",
                "k",
                "--initrd",
                "i",
                "--smoke",
                "--exit-after-ready",
            ])
            .is_err()
        );

        // `--smoke-url` and `--guest-ip` require `--smoke`.
        assert!(
            Cli::try_parse_from([
                "gran",
                "run",
                "--kernel",
                "k",
                "--initrd",
                "i",
                "--smoke-url",
                "http://127.0.0.1:18080/health",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "gran",
                "run",
                "--kernel",
                "k",
                "--initrd",
                "i",
                "--guest-ip",
                "10.0.2.15",
            ])
            .is_err()
        );

        // `--guest-ip` with `--smoke` fails under `--net user`, succeeds under `--net tap`.
        let user_smoke = Cli::try_parse_from([
            "gran",
            "run",
            "--kernel",
            "k",
            "--initrd",
            "i",
            "--smoke",
            "--guest-ip",
            "10.0.2.15",
        ])
        .unwrap();
        let Commands::Run(ra) = user_smoke.command else {
            panic!("expected Run");
        };
        assert!(ra.build_run_inputs().is_err());

        // `--guest-ip` cannot be combined with `--smoke-url`.
        assert!(
            Cli::try_parse_from([
                "gran",
                "run",
                "--kernel",
                "k",
                "--initrd",
                "i",
                "--net",
                "tap",
                "--smoke",
                "--guest-ip",
                "10.0.2.15",
                "--smoke-url",
                "http://10.0.2.15:8080/health",
            ])
            .is_err()
        );

        let tap_smoke_ip = Cli::try_parse_from([
            "gran",
            "run",
            "--kernel",
            "k",
            "--initrd",
            "i",
            "--net",
            "tap",
            "--vhost",
            "false",
            "--smoke",
            "--guest-ip",
            "10.0.2.15",
            "--smoke-expect-status",
            "200",
        ])
        .unwrap();
        let Commands::Run(ra_tap_ip) = tap_smoke_ip.command else {
            panic!("expected Run");
        };
        let (tap_spec, tap_opts) = ra_tap_ip.build_run_inputs().unwrap();
        assert!(matches!(tap_spec.net, NetConfig::Tap { vhost: false, .. }));
        assert_eq!(tap_opts.guest_ip.as_deref(), Some("10.0.2.15"));
        assert!(tap_opts.smoke_url.is_none());

        let tap_smoke_url = Cli::try_parse_from([
            "gran",
            "run",
            "--kernel",
            "k",
            "--initrd",
            "i",
            "--net",
            "tap",
            "--vhost",
            "false",
            "--smoke",
            "--smoke-url",
            "http://10.0.2.15:8080/health",
            "--smoke-expect-status",
            "200",
        ])
        .unwrap();
        let Commands::Run(ra_tap_url) = tap_smoke_url.command else {
            panic!("expected Run");
        };
        let (_, tap_url_opts) = ra_tap_url.build_run_inputs().unwrap();
        assert!(tap_url_opts.guest_ip.is_none());
        assert_eq!(
            tap_url_opts.smoke_url.as_deref(),
            Some("http://10.0.2.15:8080/health")
        );

        // `--smoke-url` and `--guest-ip` are rejected in `probe` and `exec` modes.
        for mode in ["probe", "exec"] {
            let mode_smoke_url = Cli::try_parse_from([
                "gran",
                "run",
                "--kernel",
                "k",
                "--initrd",
                "i",
                "--mode",
                mode,
                "--smoke",
                "--smoke-url",
                "http://127.0.0.1:18080/health",
            ])
            .unwrap();
            let Commands::Run(ra_mode) = mode_smoke_url.command else {
                panic!("expected Run");
            };
            assert!(ra_mode.build_run_inputs().is_err());

            let mode_guest_ip = Cli::try_parse_from([
                "gran",
                "run",
                "--kernel",
                "k",
                "--initrd",
                "i",
                "--mode",
                mode,
                "--net",
                "tap",
                "--smoke",
                "--guest-ip",
                "10.0.2.15",
            ])
            .unwrap();
            let Commands::Run(ra_mode_ip) = mode_guest_ip.command else {
                panic!("expected Run");
            };
            assert!(
                ra_mode_ip.build_run_inputs().is_err(),
                "--mode {mode} --net tap --smoke --guest-ip must be rejected"
            );
        }

        // Invalid `--guest-ip` is rejected.
        let bad_guest_ip = Cli::try_parse_from([
            "gran",
            "run",
            "--kernel",
            "k",
            "--initrd",
            "i",
            "--net",
            "tap",
            "--smoke",
            "--guest-ip",
            "not-an-ip",
        ])
        .unwrap();
        let Commands::Run(ra_bad_ip) = bad_guest_ip.command else {
            panic!("expected Run");
        };
        assert!(ra_bad_ip.build_run_inputs().is_err());

        // Zero values are rejected for `--timeout-secs`, `--cpus`, and `--memory-mib`.
        for flag in ["--timeout-secs", "--cpus", "--memory-mib"] {
            assert!(
                Cli::try_parse_from(["gran", "run", "--kernel", "k", "--initrd", "i", flag, "0"])
                    .is_err(),
                "{flag} 0 must be rejected"
            );
        }
    }

    #[test]
    fn qemu_cmd_normalizes_pin_cpus_quotes_shell_args_and_warns_on_single_core_tap() {
        let cli = Cli::try_parse_from([
            "gran",
            "qemu-cmd",
            "--qemu-bin",
            "/opt/my qemu/bin/qemu's-x86_64",
            "--kernel",
            "k",
            "--initrd",
            "i",
            "--net",
            "tap",
            "--vhost",
            "false",
            "--pin-cpus",
            " 4 - 7 ",
            "--cmdline",
            "FOO='bar'",
        ])
        .unwrap();
        let Commands::QemuCmd(qa) = cli.command else {
            panic!("expected QemuCmd");
        };
        let spec = qa.to_spec().unwrap();
        let (cmd, warning) = format_qemu_cmd(&spec, qa.pin_cpus.as_deref()).unwrap();
        assert!(
            cmd.starts_with("taskset -c 4-7 '/opt/my qemu/bin/qemu'\\''s-x86_64' "),
            "unexpected formatted command: {cmd}"
        );
        assert!(
            cmd.contains("'\\''bar'\\''"),
            "embedded single quotes must be POSIX-escaped: {cmd}"
        );
        assert!(warning.is_none());

        let (cmd_single, warning_single) = format_qemu_cmd(&spec, Some(" 0 ")).unwrap();
        assert!(cmd_single.starts_with("taskset -c 0 "));
        assert!(warning_single.is_some());
    }

    #[test]
    fn bench_cli_enforces_nonzero_and_conflict_constraints() {
        let base = [
            "gran",
            "bench",
            "--label",
            "w1",
            "--tier",
            "gran",
            "--url",
            "http://10.0.2.15:8080/health",
        ];

        assert!(Cli::try_parse_from(base).is_ok());

        // --requests conflicts with --duration-secs.
        assert!(
            Cli::try_parse_from([
                base[0],
                base[1],
                base[2],
                base[3],
                base[4],
                base[5],
                base[6],
                base[7],
                "--requests",
                "100",
                "--duration-secs",
                "5",
            ])
            .is_err()
        );

        // --warmup-requests conflicts with --warmup-duration-secs.
        assert!(
            Cli::try_parse_from([
                base[0],
                base[1],
                base[2],
                base[3],
                base[4],
                base[5],
                base[6],
                base[7],
                "--warmup-requests",
                "200",
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                base[0],
                base[1],
                base[2],
                base[3],
                base[4],
                base[5],
                base[6],
                base[7],
                "--warmup-duration-secs",
                "2",
                "--warmup-requests",
                "200",
            ])
            .is_err()
        );

        for flag in [
            "--concurrency",
            "--rounds",
            "--duration-secs",
            "--requests",
            "--connect-timeout-secs",
            "--max-time-secs",
        ] {
            assert!(
                Cli::try_parse_from([
                    base[0], base[1], base[2], base[3], base[4], base[5], base[6], base[7], flag,
                    "0",
                ])
                .is_err(),
                "{flag} 0 must be rejected"
            );
        }
    }

    #[test]
    fn build_initramfs_bundles_generic_app_proxy_files_ca_and_bench_fixtures() {
        let dir = create_test_temp_dir("gran-initramfs-test");
        let init_bin = dir.join("gran-init");
        let app_bin = dir.join("app");
        let proxy_bin = dir.join("proxy");
        let ca_pem = dir.join("ca.pem");
        let cfg_file = dir.join("app.toml");
        let helper_bin = dir.join("helper.sh");

        fs::write(&init_bin, b"INIT").unwrap();
        fs::write(&app_bin, b"APP").unwrap();
        fs::write(&proxy_bin, b"PROXY").unwrap();
        fs::write(&ca_pem, b"CA").unwrap();
        fs::write(&cfg_file, b"port = 8080\n").unwrap();
        fs::set_permissions(&cfg_file, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&helper_bin, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&helper_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let args = BuildInitramfsArgs {
            init: init_bin.clone(),
            output: dir.join("service.cpio"),
            app: Some(app_bin),
            proxy: Some(proxy_bin),
            ca_bundle: Some(ca_pem),
            with_bench_fixtures: true,
            gzip: false,
            files: vec![
                format!("/etc/app.toml={}", cfg_file.display()),
                format!("/bin/helper={}", helper_bin.display()),
            ],
            symlinks: vec!["/bin/sh=/init".to_string()],
        };
        let paths = assemble_initramfs(&args).unwrap().entry_paths();
        assert!(paths.iter().any(|p| p == "init"));
        assert!(paths.iter().any(|p| p == "data"));
        assert!(paths.iter().any(|p| p == "input"));
        assert!(paths.iter().any(|p| p == "bin/app"));
        assert!(paths.iter().any(|p| p == "bin/proxy"));
        assert!(paths.iter().any(|p| p == "bin/helper"));
        assert!(paths.iter().any(|p| p == "bin/sh"));
        assert!(paths.iter().any(|p| p == "etc/app.toml"));
        assert!(
            paths
                .iter()
                .any(|p| p == "etc/ssl/certs/ca-certificates.crt")
        );
        assert!(paths.iter().any(|p| p == "srv/www/index.html"));
        assert!(paths.iter().any(|p| p == "srv/www/payload-4k.bin"));
        assert!(paths.iter().any(|p| p == "srv/www/payload-64k.bin"));

        assert_eq!(extra_file_perms(&cfg_file).unwrap(), 0o644);
        assert_eq!(extra_file_perms(&helper_bin).unwrap(), 0o755);

        let raw_path = dir.join("probe.cpio");
        handle_build_initramfs(BuildInitramfsArgs {
            init: init_bin.clone(),
            output: raw_path.clone(),
            app: None,
            proxy: None,
            ca_bundle: None,
            with_bench_fixtures: false,
            gzip: false,
            files: Vec::new(),
            symlinks: Vec::new(),
        })
        .unwrap();
        assert!(fs::read(&raw_path).unwrap().starts_with(b"070701"));

        let gz_path = dir.join("probe.cpio.gz");
        handle_build_initramfs(BuildInitramfsArgs {
            init: init_bin,
            output: gz_path.clone(),
            app: None,
            proxy: None,
            ca_bundle: None,
            with_bench_fixtures: false,
            gzip: true,
            files: Vec::new(),
            symlinks: Vec::new(),
        })
        .unwrap();
        assert!(fs::read(&gz_path).unwrap().starts_with(&[0x1f, 0x8b]));

        let fixtures = static_bench_fixtures();
        assert_eq!(fixtures[1].1.len(), 4096);
        assert_eq!(fixtures[2].1.len(), 4096);
        assert_eq!(fixtures[3].1.len(), 65_536);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_supports_vsock_cid_ro_disk_explicit_user_hostfwd_and_exec_exit_codes() {
        // Default --net user binds zero hostfwds across probe, exec, and service.
        for mode in ["probe", "exec", "service"] {
            let cli = Cli::try_parse_from([
                "gran", "qemu-cmd", "--kernel", "k", "--initrd", "i", "--net", "user", "--mode",
                mode,
            ])
            .unwrap();
            let Commands::QemuCmd(qa) = cli.command else {
                panic!("expected QemuCmd");
            };
            let spec = qa.to_spec().unwrap();
            assert_eq!(
                spec.net,
                NetConfig::User {
                    hostfwds: Vec::new(),
                    offloads: Offloads::Off,
                },
                "--net user in mode {mode} must bind zero hostfwds by default"
            );
        }

        // `--net user --mode service --smoke` without --hostfwd or --smoke-url fails fast.
        let user_smoke_missing = Cli::try_parse_from([
            "gran", "run", "--kernel", "k", "--initrd", "i", "--net", "user", "--mode", "service",
            "--smoke",
        ])
        .unwrap();
        let Commands::Run(ra_missing) = user_smoke_missing.command else {
            panic!("expected Run");
        };
        let err = ra_missing.build_run_inputs().unwrap_err();
        assert!(err.contains("--hostfwd"));
        assert!(err.contains("--smoke-url"));

        // Passing explicit --hostfwd or --smoke-url succeeds under `--net user --smoke`.
        let user_smoke_fwd = Cli::try_parse_from([
            "gran",
            "run",
            "--kernel",
            "k",
            "--initrd",
            "i",
            "--net",
            "user",
            "--hostfwd",
            "18081:8080",
            "--mode",
            "service",
            "--smoke",
        ])
        .unwrap();
        let Commands::Run(ra_fwd) = user_smoke_fwd.command else {
            panic!("expected Run");
        };
        assert!(ra_fwd.build_run_inputs().is_ok());

        let user_smoke_url = Cli::try_parse_from([
            "gran",
            "run",
            "--kernel",
            "k",
            "--initrd",
            "i",
            "--net",
            "user",
            "--mode",
            "service",
            "--smoke",
            "--smoke-url",
            "http://127.0.0.1:18082/health",
        ])
        .unwrap();
        let Commands::Run(ra_url) = user_smoke_url.command else {
            panic!("expected Run");
        };
        assert!(ra_url.build_run_inputs().is_ok());

        // `--net user --mode probe --smoke` and `--mode exec --smoke` need no hostfwd.
        for mode in ["probe", "exec"] {
            let cli = Cli::try_parse_from([
                "gran", "run", "--kernel", "k", "--initrd", "i", "--net", "user", "--mode", mode,
                "--smoke",
            ])
            .unwrap();
            let Commands::Run(ra) = cli.command else {
                panic!("expected Run");
            };
            assert!(
                ra.build_run_inputs().is_ok(),
                "--mode {mode} --net user --smoke must not require --hostfwd"
            );
        }

        // `--vsock-cid` composes with `--net none` and `--ro-disk`, rejects reserved CIDs and microvm.
        let vsock_ro = Cli::try_parse_from([
            "gran",
            "qemu-cmd",
            "--kernel",
            "k",
            "--initrd",
            "i",
            "--net",
            "none",
            "--vsock-cid",
            "3",
            "--ro-disk",
            "/tmp/input.ext2",
            "--mode",
            "exec",
        ])
        .unwrap();
        let Commands::QemuCmd(qa_vsock) = vsock_ro.command else {
            panic!("expected QemuCmd");
        };
        let spec_vsock = qa_vsock.to_spec().unwrap();
        assert_eq!(spec_vsock.vsock_cid, Some(3));
        assert_eq!(spec_vsock.ro_disk, Some(PathBuf::from("/tmp/input.ext2")));

        for bad_cid in ["0", "1", "2", "4294967295"] {
            let cli = Cli::try_parse_from([
                "gran",
                "qemu-cmd",
                "--kernel",
                "k",
                "--initrd",
                "i",
                "--vsock-cid",
                bad_cid,
            ])
            .unwrap();
            let Commands::QemuCmd(qa) = cli.command else {
                panic!("expected QemuCmd");
            };
            assert!(qa.to_spec().is_err(), "CID {bad_cid} must fail");
        }

        let microvm_vsock = Cli::try_parse_from([
            "gran",
            "qemu-cmd",
            "--kernel",
            "k",
            "--initrd",
            "i",
            "--machine",
            "microvm",
            "--vsock-cid",
            "3",
        ])
        .unwrap();
        let Commands::QemuCmd(qa_mv) = microvm_vsock.command else {
            panic!("expected QemuCmd");
        };
        assert!(qa_mv.to_spec().is_err());

        // Combining `--ro-disk` and `--data-disk` fails fast.
        let both_disks = Cli::try_parse_from([
            "gran",
            "qemu-cmd",
            "--kernel",
            "k",
            "--initrd",
            "i",
            "--ro-disk",
            "/tmp/ro.ext2",
            "--data-disk",
            "/tmp/data.ext2",
        ])
        .unwrap();
        let Commands::QemuCmd(qa_disks) = both_disks.command else {
            panic!("expected QemuCmd");
        };
        assert!(qa_disks.to_spec().is_err());

        // Exec exit code mapping preserves exact codes (0, 1, 2, clamped 255, and 128+sig).
        let make_outcome = |mode: &str, status: Option<&str>, code: Option<i32>| RunOutcome {
            ready: runner::ReadyEvent {
                mode: mode.to_string(),
                boot_ms: 10,
                kernel: Some("Linux:5.13.0".to_string()),
                fields: std::collections::BTreeMap::new(),
            },
            host_ready_ms: 100,
            host_peak_rss_kib: Some(130_000),
            probe: None,
            rss_kib: std::collections::BTreeMap::new(),
            self_check: None,
            exit_status: status.map(str::to_string),
            guest_exit_code: code,
            smoke_checks: Vec::new(),
        };
        assert_eq!(
            run_outcome_exit_code(&make_outcome("service", None, None)),
            ExitCode::SUCCESS
        );
        assert_eq!(
            run_outcome_exit_code(&make_outcome("exec", Some("exit-code:0"), Some(0))),
            ExitCode::SUCCESS
        );
        assert_eq!(
            run_outcome_exit_code(&make_outcome("exec", Some("exit-code:1"), Some(1))),
            ExitCode::from(1)
        );
        assert_eq!(
            run_outcome_exit_code(&make_outcome("exec", Some("exit-code:2"), Some(2))),
            ExitCode::from(2)
        );
        assert_eq!(
            run_outcome_exit_code(&make_outcome("exec", Some("exit-code:300"), Some(300))),
            ExitCode::from(255)
        );
        assert_eq!(
            run_outcome_exit_code(&make_outcome("exec", Some("signal:9"), None)),
            ExitCode::from(137)
        );

        // End-to-end dispatch of `gran run --mode exec --json` returns the exact
        // non-zero guest exit code without returning Err or dropping RunOutcome.
        let dir = create_test_temp_dir("gran-exec-dispatch");
        let fake_qemu = dir.join("fake-qemu.sh");
        fs::write(
            &fake_qemu,
            "#!/bin/sh\necho 'GRAN_EXIT name=app status=exit-code:2'\necho 'GRAN_READY mode=exec boot_ms=3 kernel=Linux:5.13.0'\necho 'GRAN_RSS init_kib=512 total_kib=512'\nexit 0\n",
        )
        .unwrap();
        fs::set_permissions(&fake_qemu, fs::Permissions::from_mode(0o755)).unwrap();

        let cli = Cli::try_parse_from([
            "gran",
            "run",
            "--qemu-bin",
            &fake_qemu.display().to_string(),
            "--kernel",
            "k",
            "--initrd",
            "i",
            "--net",
            "none",
            "--mode",
            "exec",
            "--quiet-serial",
            "--json",
        ])
        .unwrap();
        assert_eq!(dispatch(cli).unwrap(), ExitCode::from(2));
        let _ = fs::remove_dir_all(&dir);
    }
}
