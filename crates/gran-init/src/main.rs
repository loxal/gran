// SPDX-FileCopyrightText: Copyright 2026 Alexander Orlov <info@lifub.com>

//! Shared PID 1 supervisor for GranOS (Asterinas framekernel) and baseline Linux VM guests.
//!
//! Runs identically inside both kernels from the same initramfs image so boot
//! time, memory footprint, and request throughput benchmarks are strictly
//! apples-to-apples.

mod health;
mod mode;
mod sys;

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Child, Command, ExitCode};
use std::thread;
use std::time::{Duration, Instant};

use health::{http_get, wait_for_http_200};
use mode::{
    GUEST_CA_BUNDLE_PATH, InitOptions, KernelIdentity, Mode, ProbeReport, ProcessSpec, ProxyConfig,
    ReadyProbe, format_child_exited_line, format_exit_line, format_ready_line, format_rss_line,
};

struct SupervisedChild {
    name: &'static str,
    pid: u32,
    _child: Child,
    exited: bool,
}

impl SupervisedChild {
    fn new(name: &'static str, child: Child) -> Self {
        let pid = child.id();
        Self {
            name,
            pid,
            _child: child,
            exited: false,
        }
    }

    fn pid(&self) -> u32 {
        self.pid
    }
}

/// RAII owner of supervised children so early error returns (for example if a
/// companion proxy fails to spawn or readiness probing times out after the
/// primary app has already started) always terminate remaining live children cleanly.
struct ChildGroup {
    children: Vec<SupervisedChild>,
}

impl ChildGroup {
    fn new() -> Self {
        Self {
            children: Vec::new(),
        }
    }

    fn push(&mut self, child: SupervisedChild) {
        self.children.push(child);
    }

    fn as_slice(&self) -> &[SupervisedChild] {
        &self.children
    }

    fn as_mut_slice(&mut self) -> &mut [SupervisedChild] {
        &mut self.children
    }

    fn terminate_all(&mut self) {
        terminate_children(&mut self.children);
    }
}

impl Drop for ChildGroup {
    fn drop(&mut self) {
        if self.children.iter().any(|c| !c.exited) {
            terminate_children(&mut self.children);
        }
    }
}

/// Match `(pid, raw_status)` pairs reaped by a single `waitpid(-1, WNOHANG)`
/// pass against supervised children, marking every exited child so later
/// `SIGTERM`/`SIGKILL` sweeps skip already-reaped PIDs.
fn apply_reaped_statuses(
    children: &mut [SupervisedChild],
    reaped: &[(i32, i32)],
) -> Option<(&'static str, String)> {
    let mut first_exited = None;
    for &(pid, raw_status) in reaped {
        for child in children.iter_mut() {
            if !child.exited && i32::try_from(child.pid) == Ok(pid) {
                child.exited = true;
                if first_exited.is_none() {
                    first_exited = Some((child.name, sys::format_wait_status(raw_status)));
                }
            }
        }
    }
    first_exited
}

fn main() -> ExitCode {
    let boot_start = Instant::now();
    let is_pid1 = std::process::id() == 1;

    let outcome = std::panic::catch_unwind(|| run(boot_start, is_pid1));
    let exit_code = match outcome {
        Ok(Ok(())) => ExitCode::SUCCESS,
        Ok(Err(err)) => {
            eprintln!("gran-init: fatal: {err}");
            ExitCode::FAILURE
        }
        Err(_) => {
            eprintln!("gran-init: fatal: panic inside init");
            ExitCode::FAILURE
        }
    };

    // Never allow PID 1 to return to the kernel: both Linux and Asterinas panic
    // if PID 1 exits without calling reboot(LINUX_REBOOT_CMD_POWER_OFF).
    if is_pid1 {
        sys::power_off();
    }
    exit_code
}

fn run(boot_start: Instant, is_pid1: bool) -> Result<(), String> {
    sys::install_signal_handlers();

    let args: Vec<String> = std::env::args().collect();
    let env_map: BTreeMap<String, String> = std::env::vars().collect();

    // Mount virtual filesystems once before reading `/proc/cmdline`.
    if is_pid1 {
        sys::mount_virtual_filesystems();
    }

    // Now `/proc` is mounted (when PID 1), so `/proc/cmdline` can supply
    // fallback `GRAN_*` tokens if the bootloader did not export them into env.
    let cmdline = sys::read_proc_cmdline();
    let opts = InitOptions::resolve(&args, &env_map, &cmdline)?;

    if is_pid1 {
        if let Some(dev) = opts.data_dev.as_deref() {
            // Fail closed on ext2 mount failure so services never silently boot
            // against volatile RAM when a data disk was requested.
            sys::mount_ext2_data_device(dev)?;
        } else {
            let _ = fs::create_dir_all(&opts.data_dir);
        }
        if let Some(dev) = opts.ro_dev.as_deref() {
            // Fail closed on read-only ext2 mount failure with mandatory MS_RDONLY.
            sys::mount_ext2_ro_device(dev)?;
        }
        if opts.net_enabled {
            sys::configure_network();
        }
        sys::ensure_etc_files(Path::new("/"), &opts.nameserver)?;
    }

    let kernel = sys::uname_identity();
    let ready_timeout = Duration::from_secs(opts.ready_timeout_secs);

    match opts.mode {
        Mode::Probe => {
            let report = sys::run_kernel_probe(opts.net_enabled);
            emit_marker(&report.to_marker_line());
            let boot_ms = boot_start.elapsed().as_millis();
            emit_marker(&format_ready_line(
                Mode::Probe,
                boot_ms,
                &report.kernel,
                &[],
            ));
            if opts.report_rss {
                emit_rss_report(&[]);
            }
            let result = if opts.self_check {
                let check_outcome = probe_self_check(&report);
                emit_self_check_marker(&check_outcome);
                check_outcome.map(|_| ())
            } else {
                Ok(())
            };
            if is_pid1 {
                sys::power_off();
            }
            result
        }
        Mode::Exec => run_exec_mode(boot_start, &opts, &kernel, is_pid1),
        Mode::Service => run_service_mode(boot_start, &opts, &kernel, ready_timeout, is_pid1),
    }
}

fn spawn_process(spec: &ProcessSpec, data_dir: &str) -> Result<SupervisedChild, String> {
    fs::create_dir_all(data_dir).map_err(|e| format!("create data dir {data_dir}: {e}"))?;
    let mut cmd = Command::new(&spec.exec);
    cmd.args(&spec.args);
    if let Some(dir) = spec.workdir.as_deref() {
        cmd.current_dir(dir);
    }
    if !spec.env.contains_key("GRAN_DATA_DIR") {
        cmd.env("GRAN_DATA_DIR", data_dir);
    }
    if !spec.env.contains_key("SSL_CERT_FILE") && Path::new(GUEST_CA_BUNDLE_PATH).exists() {
        cmd.env("SSL_CERT_FILE", GUEST_CA_BUNDLE_PATH);
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    let child = cmd
        .spawn()
        .map_err(|e| format!("spawn {} ({}): {e}", spec.name, spec.exec))?;
    Ok(SupervisedChild::new(spec.name, child))
}

fn run_exec_mode(
    boot_start: Instant,
    opts: &InitOptions,
    kernel: &KernelIdentity,
    is_pid1: bool,
) -> Result<(), String> {
    let mut children = ChildGroup::new();
    let app = spawn_process(&opts.app, &opts.data_dir)?;
    let app_pid = app.pid();
    children.push(app);
    let mut forward_guard = sys::ExecShutdownForwardGuard::register(app_pid);

    let status = loop {
        match sys::wait_any_child_blocking() {
            sys::WaitAnyResult::Reaped(pid, raw_status) => {
                if i32::try_from(app_pid) == Ok(pid) {
                    forward_guard.disarm();
                }
                if let Some((name, status)) =
                    apply_reaped_statuses(children.as_mut_slice(), &[(pid, raw_status)])
                {
                    emit_marker(&format_exit_line(name, &status));
                    break status;
                }
            }
            sys::WaitAnyResult::Interrupted => continue,
            sys::WaitAnyResult::NoChildren => {
                forward_guard.disarm();
                for child in children.as_mut_slice() {
                    child.exited = true;
                }
                return Err("exec child disappeared without wait status (ECHILD)".to_string());
            }
        }
    };
    drop(forward_guard);

    let boot_ms = boot_start.elapsed().as_millis();
    emit_marker(&format_ready_line(
        Mode::Exec,
        boot_ms,
        kernel,
        &[("app", opts.app.exec.as_str()), ("status", status.as_str())],
    ));
    if opts.report_rss {
        emit_rss_report(&[]);
    }
    let ok = status == "exit-code:0";
    if opts.self_check {
        let check_outcome = if ok {
            Ok(format!("exec={status}"))
        } else {
            Err(format!("exec={status}"))
        };
        emit_self_check_marker(&check_outcome);
    }
    if is_pid1 {
        sys::power_off();
    }
    if ok {
        Ok(())
    } else {
        Err(format!("exec process exited with {status}"))
    }
}

fn run_service_mode(
    boot_start: Instant,
    opts: &InitOptions,
    kernel: &KernelIdentity,
    ready_timeout: Duration,
    is_pid1: bool,
) -> Result<(), String> {
    // Spawn primary app and optional companion proxy concurrently so both
    // initialize in parallel. Keeping `[app, proxy]` order ensures reverse
    // shutdown stops the proxy before the backend app.
    let mut children = ChildGroup::new();
    let app = spawn_process(&opts.app, &opts.data_dir)?;
    children.push(app);

    let active_proxy: Option<&ProcessSpec> = match &opts.proxy {
        ProxyConfig::Disabled => None,
        ProxyConfig::Explicit(spec) => Some(spec),
        ProxyConfig::AutoIfPresent(spec) => Path::new(&spec.exec).exists().then_some(spec),
    };
    if let Some(proxy_spec) = active_proxy {
        let proxy = spawn_process(proxy_spec, &opts.data_dir)?;
        children.push(proxy);
    }

    let mut probes: Vec<(&'static str, &ReadyProbe)> = Vec::new();
    if let Some(ref probe) = opts.app.ready_url {
        probes.push(("app", probe));
    }
    if let Some(proxy_spec) = active_proxy
        && let Some(ref probe) = proxy_spec.ready_url
    {
        probes.push(("proxy", probe));
    }

    if !probes.is_empty() {
        wait_all_endpoints_ready(children.as_mut_slice(), &probes, ready_timeout)?;
    } else {
        // Without an HTTP readiness probe, check briefly for immediate launch crashes.
        thread::sleep(Duration::from_millis(10));
        let reaped = sys::reap_zombies();
        if let Some((name, status)) = apply_reaped_statuses(children.as_mut_slice(), &reaped) {
            emit_marker(&format_child_exited_line(name, &status));
            children.terminate_all();
            return Err(format!(
                "supervised child {name} exited immediately after spawn: {status}"
            ));
        }
    }

    let mut ready_fields: Vec<(&str, &str)> = vec![("app", opts.app.exec.as_str())];
    if let Some(proxy_spec) = active_proxy {
        ready_fields.push(("proxy", proxy_spec.exec.as_str()));
    }
    if let Some(ref probe) = opts.app.ready_url {
        ready_fields.push(("app_ready", probe.raw_url.as_str()));
    }
    if let Some(proxy_spec) = active_proxy
        && let Some(ref probe) = proxy_spec.ready_url
    {
        ready_fields.push(("proxy_ready", probe.raw_url.as_str()));
    }

    let boot_ms = boot_start.elapsed().as_millis();
    emit_marker(&format_ready_line(
        Mode::Service,
        boot_ms,
        kernel,
        &ready_fields,
    ));

    if opts.report_rss {
        emit_rss_report(children.as_slice());
    }

    if opts.self_check {
        let check_outcome = run_in_guest_self_check(children.as_mut_slice(), &probes);
        emit_self_check_marker(&check_outcome);
        if opts.exit_after_ready {
            children.terminate_all();
            if is_pid1 {
                sys::power_off();
            }
            return check_outcome.map(|_| ());
        }
    }

    if opts.exit_after_ready {
        children.terminate_all();
        if is_pid1 {
            sys::power_off();
        }
        return Ok(());
    }

    // Normal serving loop: stay alive as PID 1, reap zombies and supervised
    // exits through a single `waitpid(-1, WNOHANG)` pass, and handle shutdown.
    loop {
        if sys::shutdown_requested() {
            children.terminate_all();
            if is_pid1 {
                sys::power_off();
            }
            return Ok(());
        }

        let reaped = sys::reap_zombies();
        if let Some((name, status)) = apply_reaped_statuses(children.as_mut_slice(), &reaped) {
            emit_marker(&format_child_exited_line(name, &status));
            children.terminate_all();
            return Err(format!("child {name} exited unexpectedly: {status}"));
        }

        thread::sleep(Duration::from_millis(100));
    }
}

fn wait_all_endpoints_ready(
    children: &mut [SupervisedChild],
    endpoints: &[(&'static str, &ReadyProbe)],
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    for &(_name, probe) in endpoints {
        let remaining = deadline.saturating_duration_since(Instant::now());
        wait_child_ready(children, probe, remaining)?;
    }
    Ok(())
}

fn wait_child_ready(
    children: &mut [SupervisedChild],
    probe: &ReadyProbe,
    timeout: Duration,
) -> Result<(), String> {
    let result = wait_for_http_200(probe.addr, &probe.host, &probe.path, timeout, || {
        let reaped = sys::reap_zombies();
        if let Some((name, status)) = apply_reaped_statuses(children, &reaped) {
            emit_marker(&format_child_exited_line(name, &status));
            return Err(format!(
                "supervised child {name} exited before readiness: {status}"
            ));
        }
        if sys::shutdown_requested() {
            return Err("shutdown signal received while waiting for readiness".to_string());
        }
        Ok(())
    });

    if result.is_err() {
        terminate_children(children);
    }
    result.map(|_| ())
}

fn emit_marker(line: &str) {
    println!("{line}");
    let _ = std::io::stdout().flush();
}

fn emit_rss_report(children: &[SupervisedChild]) {
    let mut entries: Vec<(&str, Option<u64>)> = Vec::with_capacity(children.len() + 1);
    entries.push(("init", sys::read_process_rss_kib(None)));
    for child in children {
        entries.push((child.name, sys::read_process_rss_kib(Some(child.pid()))));
    }
    emit_marker(&format_rss_line(&entries));
}

fn emit_self_check_marker(outcome: &Result<String, String>) {
    match outcome {
        Ok(detail) => emit_marker(&format!("GRAN_SELF_CHECK ok=true detail={detail}")),
        Err(err) => emit_marker(&format!("GRAN_SELF_CHECK ok=false detail={err}")),
    }
}

fn probe_self_check(report: &ProbeReport) -> Result<String, String> {
    let mut failed = Vec::new();
    if !report.getrandom_ok {
        failed.push("getrandom");
    }
    if !report.bind_loopback_ok {
        failed.push("bind_loopback");
    }
    if report.net_enabled && !report.bind_eth0_ok {
        failed.push("bind_eth0");
    }
    if !report.flock_ok {
        failed.push("flock");
    }
    if failed.is_empty() {
        Ok("probe=ok".to_string())
    } else {
        Err(format!("failed_probes={}", failed.join(",")))
    }
}

fn run_in_guest_self_check(
    children: &mut [SupervisedChild],
    probes: &[(&'static str, &ReadyProbe)],
) -> Result<String, String> {
    let reaped = sys::reap_zombies();
    if let Some((name, status)) = apply_reaped_statuses(children, &reaped) {
        return Err(format!("{name}_exited={status}"));
    }
    if probes.is_empty() {
        let alive = children.iter().filter(|c| !c.exited).count();
        return Ok(format!("alive_children={alive}"));
    }
    let timeout = Duration::from_secs(3);
    let mut summary = Vec::with_capacity(probes.len());
    for &(name, probe) in probes {
        let resp = http_get(probe.addr, &probe.host, &probe.path, timeout)?;
        if resp.status_code != 200 {
            return Err(format!(
                "{name} {} returned {}",
                probe.path, resp.status_code
            ));
        }
        summary.push(format!("{name}_health={}", resp.status_code));
    }
    Ok(summary.join(","))
}

fn terminate_children(children: &mut [SupervisedChild]) {
    // Reap any already-exited children first so we never signal a reaped PID.
    let initial = sys::reap_zombies();
    let _ = apply_reaped_statuses(children, &initial);

    // Stop live children in reverse startup order (e.g. proxy before backend app).
    for child in children.iter().rev() {
        if !child.exited {
            sys::send_signal(child.pid(), libc::SIGTERM);
        }
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let reaped = sys::reap_zombies();
        let _ = apply_reaped_statuses(children, &reaped);
        if children.iter().all(|c| c.exited) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }

    for child in children.iter_mut().rev() {
        if !child.exited {
            sys::send_signal(child.pid(), libc::SIGKILL);
            sys::wait_pid_blocking(child.pid());
            child.exited = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mode::parse_ready_url;
    use std::sync::Mutex;

    /// Serialize tests that spawn child processes so blocking `waitpid(-1, ...)`
    /// cannot reap a sibling test's child.
    static CHILD_PROC_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn apply_reaped_statuses_marks_all_exited_supervised_children_and_ignores_orphans() {
        let _guard = CHILD_PROC_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let c1 = Command::new("true").spawn().unwrap();
        let c2 = Command::new("true").spawn().unwrap();
        let p1 = c1.id();
        let p2 = c2.id();
        let mut children = vec![
            SupervisedChild::new("app", c1),
            SupervisedChild::new("proxy", c2),
        ];

        assert_eq!(apply_reaped_statuses(&mut children, &[(999_999, 0)]), None);
        assert!(!children[0].exited);
        assert!(!children[1].exited);

        let batch = vec![(p2 as i32, libc::SIGTERM), (p1 as i32, 1 << 8)];
        let first = apply_reaped_statuses(&mut children, &batch);
        assert_eq!(first, Some(("proxy", "signal:15".to_string())));
        assert!(children[0].exited);
        assert!(children[1].exited);

        sys::wait_pid_blocking(p1);
        sys::wait_pid_blocking(p2);
    }

    #[test]
    fn wait_any_child_blocking_reaps_child_exit_status_immediately() {
        let _guard = CHILD_PROC_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Reaped directly by `sys::wait_any_child_blocking()` below.
        #[allow(clippy::zombie_processes)]
        let child = Command::new("/bin/sh")
            .args(["-c", "exit 7"])
            .spawn()
            .unwrap();
        let expected_pid = i32::try_from(child.id()).unwrap();

        let reaped = loop {
            match sys::wait_any_child_blocking() {
                sys::WaitAnyResult::Reaped(pid, raw_status) if pid == expected_pid => {
                    break raw_status;
                }
                sys::WaitAnyResult::Reaped(_, _) | sys::WaitAnyResult::Interrupted => continue,
                sys::WaitAnyResult::NoChildren => panic!("child vanished before waitpid"),
            }
        };
        assert_eq!(sys::format_wait_status(reaped), "exit-code:7");
    }

    #[test]
    fn run_exec_mode_propagates_zero_and_nonzero_exit_via_blocking_wait() {
        let _guard = CHILD_PROC_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let data_dir = std::env::temp_dir().join(format!("gran-init-exec-{}", std::process::id()));
        let kernel = KernelIdentity {
            sysname: "Linux".to_string(),
            release: "6.16.0".to_string(),
            machine: "x86_64".to_string(),
        };

        let ok_opts = InitOptions::resolve(
            &["/init".to_string()],
            &BTreeMap::from([
                ("GRAN_MODE".to_string(), "exec".to_string()),
                ("GRAN_EXEC".to_string(), "/bin/sh".to_string()),
                ("GRAN_ARGS".to_string(), "-c 'exit 0'".to_string()),
                ("GRAN_DATA_DIR".to_string(), data_dir.display().to_string()),
            ]),
            "",
        )
        .unwrap();
        assert!(run_exec_mode(Instant::now(), &ok_opts, &kernel, false).is_ok());

        let fail_opts = InitOptions::resolve(
            &["/init".to_string()],
            &BTreeMap::from([
                ("GRAN_MODE".to_string(), "exec".to_string()),
                ("GRAN_EXEC".to_string(), "/bin/sh".to_string()),
                ("GRAN_ARGS".to_string(), "-c 'exit 2'".to_string()),
                ("GRAN_DATA_DIR".to_string(), data_dir.display().to_string()),
            ]),
            "",
        )
        .unwrap();
        let err = run_exec_mode(Instant::now(), &fail_opts, &kernel, false).unwrap_err();
        assert!(
            err.contains("exit-code:2"),
            "expected exit-code:2, got: {err}"
        );

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn exec_shutdown_forward_guard_signals_child_even_before_waitpid_and_on_signal() {
        let _guard = CHILD_PROC_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        struct ResetGuard;
        impl Drop for ResetGuard {
            fn drop(&mut self) {
                sys::reset_shutdown_state_for_test();
            }
        }
        let _reset = ResetGuard;
        sys::reset_shutdown_state_for_test();

        let data_dir =
            std::env::temp_dir().join(format!("gran-init-exec-sig-{}", std::process::id()));
        let kernel = KernelIdentity {
            sysname: "Linux".to_string(),
            release: "6.16.0".to_string(),
            machine: "x86_64".to_string(),
        };
        let sleep_opts = InitOptions::resolve(
            &["/init".to_string()],
            &BTreeMap::from([
                ("GRAN_MODE".to_string(), "exec".to_string()),
                ("GRAN_EXEC".to_string(), "/bin/sh".to_string()),
                ("GRAN_ARGS".to_string(), "-c 'exec sleep 30'".to_string()),
                ("GRAN_DATA_DIR".to_string(), data_dir.display().to_string()),
            ]),
            "",
        )
        .unwrap();

        // 1. Signal arriving while run_exec_mode is waiting forwards SIGTERM directly.
        let trigger = thread::spawn(|| {
            thread::sleep(Duration::from_millis(80));
            sys::simulate_shutdown_signal_for_test();
        });
        let start = Instant::now();
        let err = run_exec_mode(Instant::now(), &sleep_opts, &kernel, false).unwrap_err();
        trigger.join().unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "exec shutdown forwarding stalled: {:?}",
            start.elapsed()
        );
        assert!(
            err.contains("signal:15"),
            "expected signal:15 termination, got: {err}"
        );

        // 2. Signal already pending before register() forwards SIGTERM immediately.
        let start_pre = Instant::now();
        let err_pre = run_exec_mode(Instant::now(), &sleep_opts, &kernel, false).unwrap_err();
        assert!(
            start_pre.elapsed() < Duration::from_secs(5),
            "pre-pending shutdown forwarding stalled: {:?}",
            start_pre.elapsed()
        );
        assert!(
            err_pre.contains("signal:15"),
            "expected signal:15 termination on pre-pending shutdown, got: {err_pre}"
        );

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn wait_all_endpoints_ready_verifies_concurrent_stack_listeners() {
        use std::io::Read;
        use std::net::TcpListener;

        let l1 = TcpListener::bind("127.0.0.1:0").unwrap();
        let l2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let a1 = l1.local_addr().unwrap();
        let a2 = l2.local_addr().unwrap();

        let serve_once = |listener: TcpListener, delay_ms: u64| {
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(delay_ms));
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 256];
                let _ = stream.read(&mut buf);
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .unwrap();
            })
        };

        let s1 = serve_once(l1, 15);
        let s2 = serve_once(l2, 5);
        let p1 = parse_ready_url(&format!("http://{a1}/health")).unwrap();
        let p2 = parse_ready_url(&format!("http://{a2}/health")).unwrap();
        let mut no_children: Vec<SupervisedChild> = Vec::new();
        wait_all_endpoints_ready(
            &mut no_children,
            &[("app", &p1), ("proxy", &p2)],
            Duration::from_secs(5),
        )
        .unwrap();
        s1.join().unwrap();
        s2.join().unwrap();
    }

    #[test]
    fn probe_self_check_validates_all_kernel_capabilities_and_offline_mode() {
        let mut report = ProbeReport {
            getrandom_ok: true,
            getrandom_bytes: 32,
            bind_loopback_ok: true,
            bind_eth0_ok: true,
            flock_ok: true,
            net_enabled: true,
            kernel: KernelIdentity {
                sysname: "Linux".to_string(),
                release: "5.13.0".to_string(),
                machine: "x86_64".to_string(),
            },
        };
        assert_eq!(probe_self_check(&report).unwrap(), "probe=ok");

        report.bind_eth0_ok = false;
        report.flock_ok = false;
        assert_eq!(
            probe_self_check(&report).unwrap_err(),
            "failed_probes=bind_eth0,flock"
        );

        // With networking disabled, bind_eth0_ok=false is expected and passes.
        report.net_enabled = false;
        report.flock_ok = true;
        assert_eq!(probe_self_check(&report).unwrap(), "probe=ok");
    }
}
