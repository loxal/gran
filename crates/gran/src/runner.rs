// SPDX-FileCopyrightText: Copyright 2026 Alexander Orlov <info@lifub.com>

//! QEMU guest lifecycle runner, serial-console marker parser, and built-in
//! pure-Rust HTTP/1.1 smoke probe.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::qemu::{NetConfig, QemuSpec};

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_stop(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

fn install_stop_handlers() {
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handle_stop as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_flags = 0;
        let _ = libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
        let _ = libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut());
    }
}

/// Structured event parsed from a `GRAN_READY ...` serial line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyEvent {
    pub mode: String,
    pub boot_ms: u64,
    pub kernel: Option<String>,
    pub fields: BTreeMap<String, String>,
}

/// Result of a `run` invocation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunOutcome {
    pub ready: ReadyEvent,
    pub host_ready_ms: u64,
    pub host_peak_rss_kib: Option<u64>,
    pub probe: Option<serde_json::Value>,
    pub rss_kib: BTreeMap<String, Option<u64>>,
    pub self_check: Option<String>,
    pub exit_status: Option<String>,
    pub guest_exit_code: Option<i32>,
    pub smoke_checks: Vec<SmokeResult>,
}

/// Result of one host-side smoke check executed after guest readiness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmokeResult {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub timeout: Duration,
    pub smoke: bool,
    pub smoke_url: Option<String>,
    pub smoke_host: Option<String>,
    pub smoke_expect_status: u16,
    pub echo_serial: bool,
    pub guest_ip: Option<String>,
    pub pin_cpus: Option<String>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(60),
            smoke: false,
            smoke_url: None,
            smoke_host: None,
            smoke_expect_status: 200,
            echo_serial: true,
            guest_ip: None,
            pin_cpus: None,
        }
    }
}

/// Parsed cleartext HTTP/1.1 target URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHttpUrl {
    pub host: String,
    pub port: u16,
    pub path: String,
    pub default_host_header: String,
}

/// Parse an `http://host[:port][/path]` URL for pure-Rust `TcpStream` requests.
pub fn parse_http_url(raw: &str) -> Result<ParsedHttpUrl, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with("https://") {
        return Err(format!(
            "URL {trimmed:?} uses https://; the built-in client supports cleartext http:// only"
        ));
    }
    let rest = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| format!("invalid URL {trimmed:?}; expected http://HOST[:PORT][/PATH]"))?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(format!("missing host in URL {trimmed:?}"));
    }
    if path
        .chars()
        .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return Err(format!(
            "URL path cannot contain control characters or whitespace: {trimmed:?}"
        ));
    }

    let (host, port, explicit_port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let (addr, tail) = after_bracket
            .split_once(']')
            .ok_or_else(|| format!("unterminated IPv6 host in URL {trimmed:?}"))?;
        if tail.is_empty() {
            (addr.to_string(), 80u16, false)
        } else if let Some(p) = tail.strip_prefix(':') {
            let port = p
                .parse::<u16>()
                .map_err(|e| format!("invalid port {p:?} in URL {trimmed:?}: {e}"))?;
            (addr.to_string(), port, true)
        } else {
            return Err(format!(
                "invalid authority {authority:?} in URL {trimmed:?}"
            ));
        }
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|e| format!("invalid port {p:?} in URL {trimmed:?}: {e}"))?;
        (h.to_string(), port, true)
    } else {
        (authority.to_string(), 80u16, false)
    };

    if host.is_empty()
        || host
            .chars()
            .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return Err(format!("invalid host in URL {trimmed:?}"));
    }
    if port == 0 {
        return Err(format!("port cannot be 0 in URL {trimmed:?}"));
    }

    let default_host_header = if explicit_port && port != 80 {
        if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        }
    } else if host.contains(':') {
        format!("[{host}]")
    } else {
        host.clone()
    };

    Ok(ParsedHttpUrl {
        host,
        port,
        path: path.to_string(),
        default_host_header,
    })
}

/// Resolve `(host, port)` into deduplicated socket addresses ordered IPv4-first
/// so dual-stack `localhost` immediately hits IPv4-only QEMU `--net user`
/// hostfwds while still falling back to IPv6 when only an IPv6 listener exists.
pub(crate) fn resolve_socket_addrs(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    let resolved = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {host}:{port}: {e}"))?;
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    for addr in resolved {
        match addr {
            SocketAddr::V4(_) => {
                if !v4.contains(&addr) {
                    v4.push(addr);
                }
            }
            SocketAddr::V6(_) => {
                if !v6.contains(&addr) {
                    v6.push(addr);
                }
            }
        }
    }
    v4.extend(v6);
    if v4.is_empty() {
        return Err(format!("no socket address resolved for {host}:{port}"));
    }
    Ok(v4)
}

/// Connect to the first reachable address in `addrs` within `timeout`,
/// partitioning remaining budget across remaining candidates so one blackholed
/// address cannot starve a reachable fallback address.
pub(crate) fn connect_any_addr(
    addrs: &[SocketAddr],
    timeout: Duration,
) -> std::io::Result<(TcpStream, SocketAddr)> {
    if addrs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "no socket addresses to connect",
        ));
    }
    let deadline = Instant::now() + timeout;
    let mut last_err = None;
    for (idx, &addr) in addrs.iter().enumerate() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let left = u32::try_from(addrs.len() - idx).unwrap_or(u32::MAX);
        let per_addr = (remaining / left)
            .max(Duration::from_millis(1))
            .min(remaining);
        match TcpStream::connect_timeout(&addr, per_addr) {
            Ok(stream) => return Ok((stream, addr)),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timeout exhausted")
    }))
}

/// Maximum CPU index supported by Linux `libc::cpu_set_t` (`CPU_SETSIZE = 1024`).
const MAX_CPU_INDEX: usize = 1023;

/// Parse a Linux CPU list expression (for example `"0-1"` or `"0,2-3"`) into
/// sorted, deduplicated host CPU indices.
pub fn parse_cpu_list(raw: &str) -> Result<Vec<usize>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("CPU list cannot be empty (expected e.g. '0-1' or '0,1')".to_string());
    }
    let mut cpus = Vec::new();
    for segment in trimmed.split(',') {
        let seg = segment.trim();
        if seg.is_empty() {
            return Err(format!("invalid CPU list {raw:?}: empty segment"));
        }
        if let Some((start_s, end_s)) = seg.split_once('-') {
            let start = start_s
                .trim()
                .parse::<usize>()
                .map_err(|e| format!("invalid CPU index {start_s:?} in {raw:?}: {e}"))?;
            let end = end_s
                .trim()
                .parse::<usize>()
                .map_err(|e| format!("invalid CPU index {end_s:?} in {raw:?}: {e}"))?;
            if start > end {
                return Err(format!("reversed CPU range {seg:?} in {raw:?}"));
            }
            if end > MAX_CPU_INDEX {
                return Err(format!(
                    "CPU index {end} in {raw:?} exceeds maximum supported index {MAX_CPU_INDEX}"
                ));
            }
            for cpu in start..=end {
                cpus.push(cpu);
            }
        } else {
            let cpu = seg
                .parse::<usize>()
                .map_err(|e| format!("invalid CPU index {seg:?} in {raw:?}: {e}"))?;
            if cpu > MAX_CPU_INDEX {
                return Err(format!(
                    "CPU index {cpu} in {raw:?} exceeds maximum supported index {MAX_CPU_INDEX}"
                ));
            }
            cpus.push(cpu);
        }
    }
    cpus.sort_unstable();
    cpus.dedup();
    Ok(cpus)
}

/// Format a sorted, deduplicated slice of CPU indices into a compact,
/// whitespace-free Linux `taskset -c` CPU list specification (for example
/// `"0-1"` or `"0-1,3,5-6"`).
pub fn format_cpu_list(cpus: &[usize]) -> String {
    let mut parts = Vec::new();
    let mut i = 0;
    while i < cpus.len() {
        let start = cpus[i];
        let mut end = start;
        while i + 1 < cpus.len() && cpus[i + 1] == end + 1 {
            i += 1;
            end = cpus[i];
        }
        if start == end {
            parts.push(start.to_string());
        } else {
            parts.push(format!("{start}-{end}"));
        }
        i += 1;
    }
    parts.join(",")
}

/// Return a warning if QEMU SMP=1 with TAP `vhost=off` is pinned to a single
/// host CPU (which forces the KVM vCPU thread and QEMU userspace TAP I/O loop
/// to contend on one core, regressing throughput by 31%-47%).
pub fn single_core_tap_pin_warning(spec: &QemuSpec, pinned_cpus: &[usize]) -> Option<&'static str> {
    if spec.cpus == 1
        && pinned_cpus.len() == 1
        && matches!(spec.net, NetConfig::Tap { vhost: false, .. })
    {
        Some(
            "pinning QEMU SMP=1 + TAP vhost=off to a single host CPU causes 31%-47% vCPU/I/O contention; prefer 2 host CPUs (e.g. --pin-cpus 0-1)",
        )
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn apply_cpu_affinity(cmd: &mut Command, cpus: &[usize]) -> Result<(), String> {
    use std::os::unix::process::CommandExt;

    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    unsafe {
        libc::CPU_ZERO(&mut set);
        for &cpu in cpus {
            libc::CPU_SET(cpu, &mut set);
        }
    }
    let set_size = std::mem::size_of::<libc::cpu_set_t>();
    // SAFETY: `sched_setaffinity` is async-signal-safe and operates solely on
    // stack-copied POD `cpu_set_t` in the forked child before `exec`.
    unsafe {
        cmd.pre_exec(move || {
            let rc = libc::sched_setaffinity(0, set_size, &set);
            if rc == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn apply_cpu_affinity(_cmd: &mut Command, _cpus: &[usize]) -> Result<(), String> {
    Err("--pin-cpus is only supported on Linux hosts".to_string())
}

/// Parse a `GRAN_READY key=value ...` line.
pub fn parse_ready_line(line: &str) -> Option<ReadyEvent> {
    let idx = line.find("GRAN_READY")?;
    let rest = line[idx + "GRAN_READY".len()..].trim();
    let mut fields = BTreeMap::new();
    for token in rest.split_whitespace() {
        if let Some((k, v)) = token.split_once('=') {
            fields.insert(k.to_string(), v.to_string());
        }
    }
    let mode = fields.get("mode")?.clone();
    let boot_ms = fields.get("boot_ms")?.parse::<u64>().ok()?;
    let kernel = fields.get("kernel").cloned();
    Some(ReadyEvent {
        mode,
        boot_ms,
        kernel,
        fields,
    })
}

/// Parse a `GRAN_PROBE {...}` JSON line.
pub fn parse_probe_line(line: &str) -> Option<serde_json::Value> {
    let idx = line.find("GRAN_PROBE")?;
    let rest = line[idx + "GRAN_PROBE".len()..].trim();
    serde_json::from_str(rest).ok()
}

/// Parse a `GRAN_RSS init_kib=... total_kib=...` line.
pub fn parse_rss_line(line: &str) -> Option<BTreeMap<String, Option<u64>>> {
    let idx = line.find("GRAN_RSS")?;
    let rest = line[idx + "GRAN_RSS".len()..].trim();
    let mut map = BTreeMap::new();
    for token in rest.split_whitespace() {
        if let Some((k, v)) = token.split_once('=') {
            let parsed = v.parse::<u64>().ok();
            map.insert(k.to_string(), parsed);
        }
    }
    (!map.is_empty()).then_some(map)
}

/// Parse a `GRAN_CHILD_EXITED ...` line.
pub fn parse_child_exited_line(line: &str) -> Option<String> {
    let idx = line.find("GRAN_CHILD_EXITED")?;
    Some(line[idx..].trim().to_string())
}

/// Parse a `GRAN_EXIT name=... status=...` line (emitted in `exec` mode).
pub fn parse_exit_line(line: &str) -> Option<String> {
    let idx = line.find("GRAN_EXIT")?;
    let rest = line[idx + "GRAN_EXIT".len()..].trim();
    for token in rest.split_whitespace() {
        if let Some(status) = token.strip_prefix("status=") {
            return Some(status.to_string());
        }
    }
    Some(rest.to_string())
}

/// Extract the numeric guest exit code from a `GRAN_EXIT` status token
/// (such as `"exit-code:0"` or `"exit-code:2"`). Returns `None` for signal
/// terminations (such as `"signal:9"`) or unrecognized statuses.
pub fn parse_guest_exit_code(status: &str) -> Option<i32> {
    status
        .strip_prefix("exit-code:")
        .or_else(|| status.strip_prefix("exit:"))
        .and_then(|raw| raw.parse::<i32>().ok())
}

/// Parse a `GRAN_SELF_CHECK ...` line.
pub fn parse_self_check_line(line: &str) -> Option<String> {
    let idx = line.find("GRAN_SELF_CHECK")?;
    Some(line[idx + "GRAN_SELF_CHECK".len()..].trim().to_string())
}

/// Convert a POSIX `rusage.ru_maxrss` reading into KiB.
///
/// Linux reports `ru_maxrss` directly in KiB; macOS reports bytes.
fn normalize_ru_maxrss_kib(raw_maxrss: u64, bytes_unit: bool) -> Option<u64> {
    if raw_maxrss == 0 {
        return None;
    }
    let kib = if bytes_unit {
        raw_maxrss / 1024
    } else {
        raw_maxrss
    };
    (kib > 0).then_some(kib)
}

fn rusage_maxrss_kib(usage: &libc::rusage) -> Option<u64> {
    let val = u64::try_from(usage.ru_maxrss).ok()?;
    normalize_ru_maxrss_kib(val, cfg!(any(target_os = "macos", target_os = "ios")))
}

#[derive(Debug, Clone, Copy)]
struct ReapedChild {
    raw_status: Option<libc::c_int>,
    peak_rss_kib: Option<u64>,
}

impl ReapedChild {
    fn format_status(&self) -> String {
        match self.raw_status {
            Some(raw) if libc::WIFEXITED(raw) => {
                format!("exit status: {}", libc::WEXITSTATUS(raw))
            }
            Some(raw) if libc::WIFSIGNALED(raw) => {
                format!("signal: {}", libc::WTERMSIG(raw))
            }
            Some(raw) => format!("raw status: {raw}"),
            None => "already reaped".to_string(),
        }
    }
}

/// RAII owner of a spawned QEMU child process with explicit single-reap
/// `wait4(2)` state tracking.
///
/// All reaping flows through `wait4(2)` so host peak QEMU RSS (`ru_maxrss`) is
/// recorded on every exit path and `Drop`/`shutdown` never signals or
/// double-waits an already-reaped PID.
struct QemuChildGuard {
    child: Child,
    pid: libc::pid_t,
    reaped: Option<ReapedChild>,
}

impl QemuChildGuard {
    fn new(child: Child) -> Self {
        let pid = libc::pid_t::try_from(child.id()).unwrap_or(0);
        Self {
            child,
            pid,
            reaped: None,
        }
    }

    fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    fn is_reaped(&self) -> bool {
        self.reaped.is_some()
    }

    fn peak_rss_kib(&self) -> Option<u64> {
        self.reaped.as_ref().and_then(|r| r.peak_rss_kib)
    }

    /// Non-blocking `wait4(pid, ..., WNOHANG, &rusage)` with `EINTR` retry.
    fn try_wait(&mut self) -> Result<Option<ReapedChild>, String> {
        if let Some(reaped) = self.reaped {
            return Ok(Some(reaped));
        }
        if self.pid <= 0 {
            self.reaped = Some(ReapedChild {
                raw_status: None,
                peak_rss_kib: None,
            });
            return Err("invalid child PID".to_string());
        }
        let mut status: libc::c_int = 0;
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        loop {
            let rc = unsafe { libc::wait4(self.pid, &mut status, libc::WNOHANG, &mut usage) };
            if rc == self.pid {
                let reaped = ReapedChild {
                    raw_status: Some(status),
                    peak_rss_kib: rusage_maxrss_kib(&usage),
                };
                self.reaped = Some(reaped);
                return Ok(Some(reaped));
            }
            if rc == 0 {
                return Ok(None);
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if err.raw_os_error() == Some(libc::ECHILD) {
                self.reaped = Some(ReapedChild {
                    raw_status: None,
                    peak_rss_kib: None,
                });
            }
            return Err(format!("wait4(WNOHANG) for pid {}: {err}", self.pid));
        }
    }

    /// Blocking `wait4(pid, ..., 0, &rusage)` with `EINTR` retry.
    fn wait_with_rusage(&mut self) -> Result<ReapedChild, String> {
        if let Some(reaped) = self.reaped {
            return Ok(reaped);
        }
        if self.pid <= 0 {
            self.reaped = Some(ReapedChild {
                raw_status: None,
                peak_rss_kib: None,
            });
            return Err("invalid child PID".to_string());
        }
        let mut status: libc::c_int = 0;
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        loop {
            let rc = unsafe { libc::wait4(self.pid, &mut status, 0, &mut usage) };
            if rc == self.pid {
                let reaped = ReapedChild {
                    raw_status: Some(status),
                    peak_rss_kib: rusage_maxrss_kib(&usage),
                };
                self.reaped = Some(reaped);
                return Ok(reaped);
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if err.raw_os_error() == Some(libc::ECHILD) {
                self.reaped = Some(ReapedChild {
                    raw_status: None,
                    peak_rss_kib: None,
                });
            }
            return Err(format!("wait4 for pid {}: {err}", self.pid));
        }
    }

    fn shutdown(&mut self) {
        if self.is_reaped() {
            return;
        }
        if matches!(self.try_wait(), Ok(Some(_))) || self.is_reaped() {
            return;
        }
        if self.pid > 0 {
            unsafe {
                let _ = libc::kill(self.pid, libc::SIGTERM);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if matches!(self.try_wait(), Ok(Some(_))) || self.is_reaped() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        if matches!(self.try_wait(), Ok(Some(_))) || self.is_reaped() {
            return;
        }
        if self.pid > 0 {
            unsafe {
                let _ = libc::kill(self.pid, libc::SIGKILL);
            }
            let _ = self.wait_with_rusage();
        }
    }
}

impl Drop for QemuChildGuard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Validate the in-guest `GRAN_SELF_CHECK` result when `--self-check`
/// was requested.
fn validate_self_check(required: bool, self_check: Option<&str>) -> Result<(), String> {
    if !required {
        return Ok(());
    }
    match self_check {
        Some(line) if line == "ok=true" || line.starts_with("ok=true ") => Ok(()),
        Some(line) => Err(format!("guest self-check failed: {line}")),
        None => Err("guest never emitted GRAN_SELF_CHECK".to_string()),
    }
}

/// Accumulated guest serial markers parsed across the QEMU lifecycle.
#[derive(Debug, Default)]
struct SerialState {
    ready: Option<ReadyEvent>,
    host_ready_ms: u64,
    probe: Option<serde_json::Value>,
    rss_kib: BTreeMap<String, Option<u64>>,
    self_check: Option<String>,
    child_exited: Option<String>,
    exit_status: Option<String>,
    tail_lines: Vec<String>,
}

impl SerialState {
    fn observe_line(&mut self, line: String, start: Instant, echo_serial: bool) {
        if echo_serial {
            eprintln!("[guest] {line}");
        }
        if self.tail_lines.len() >= 30 {
            self.tail_lines.remove(0);
        }
        self.tail_lines.push(line.clone());

        if let Some(p) = parse_probe_line(&line) {
            self.probe = Some(p);
        }
        if let Some(r) = parse_rss_line(&line) {
            self.rss_kib = r;
        }
        if let Some(sc) = parse_self_check_line(&line) {
            self.self_check = Some(sc);
        }
        if let Some(status) = parse_exit_line(&line) {
            self.exit_status = Some(status);
        }
        if let Some(exited) = parse_child_exited_line(&line)
            && self.child_exited.is_none()
        {
            self.child_exited = Some(exited);
        }
        if self.ready.is_none()
            && let Some(ev) = parse_ready_line(&line)
        {
            self.host_ready_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            self.ready = Some(ev);
        }
    }
}

/// Drain the serial line channel after QEMU exits until both reader threads
/// hit EOF and disconnect, bounded by `max_wait` so an inherited pipe cannot
/// hang forever.
fn drain_serial_after_exit(
    rx: &mpsc::Receiver<String>,
    state: &mut SerialState,
    start: Instant,
    echo_serial: bool,
    max_wait: Duration,
) {
    let drain_deadline = Instant::now() + max_wait;
    loop {
        if STOP_REQUESTED.load(Ordering::SeqCst) {
            break;
        }
        let remaining = drain_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let step = remaining.min(Duration::from_millis(25));
        match rx.recv_timeout(step) {
            Ok(line) => state.observe_line(line, start, echo_serial),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// Spawn QEMU, wait for `GRAN_READY`, optionally run smoke probes,
/// and either shut down cleanly or continue serving until interrupted.
pub fn run_qemu(spec: &QemuSpec, opts: &RunOptions) -> Result<RunOutcome, String> {
    spec.validate()?;
    if opts.smoke && spec.exit_after_ready {
        return Err(
            "--smoke cannot be combined with --exit-after-ready (--smoke already shuts down QEMU after probing)"
                .to_string(),
        );
    }
    if opts.guest_ip.is_some() && opts.smoke_url.is_some() {
        return Err(
            "--guest-ip cannot be combined with --smoke-url (--smoke-url already specifies the target address)"
                .to_string(),
        );
    }
    if opts.guest_ip.is_some()
        && (!opts.smoke || spec.mode != "service" || !matches!(spec.net, NetConfig::Tap { .. }))
    {
        return Err(
            "--guest-ip is only valid with --mode service, --smoke, and --net tap".to_string(),
        );
    }
    if opts.smoke && spec.mode == "service" {
        match &spec.net {
            NetConfig::None => {
                return Err(
                    "--smoke in service mode requires networking (use --self-check instead with --net none)"
                        .to_string(),
                );
            }
            NetConfig::User { hostfwds, .. } if hostfwds.is_empty() && opts.smoke_url.is_none() => {
                return Err(
                    "--smoke in service mode with --net user requires --hostfwd HOST_PORT:GUEST_PORT or --smoke-url http://..."
                        .to_string(),
                );
            }
            _ => {}
        }
    }
    if opts.smoke
        && let Some(url) = opts.smoke_url.as_deref()
    {
        parse_http_url(url)?;
    }

    install_stop_handlers();

    if let Some(disk) = &spec.data_disk {
        eprintln!(
            "gran: warning: --data-disk {} attached; host SIGTERM to QEMU is an abrupt power-off (unjournaled ext2 risk) and is intended for lab/disposable disks only",
            disk.display()
        );
    }

    let args = spec.build_args();
    let mut cmd = Command::new(&spec.qemu_bin);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(pin_raw) = opts.pin_cpus.as_deref() {
        let pinned = parse_cpu_list(pin_raw)?;
        if let Some(warn) = single_core_tap_pin_warning(spec, &pinned) {
            eprintln!("gran: warning: {warn}");
        }
        apply_cpu_affinity(&mut cmd, &pinned)?;
    }

    let start = Instant::now();
    let spawned = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {e}", spec.qemu_bin))?;
    let mut qemu = QemuChildGuard::new(spawned);

    let (tx, rx) = mpsc::channel::<String>();

    if let Some(stdout) = qemu.take_stdout() {
        let tx_out = tx.clone();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                let _ = tx_out.send(line);
            }
        });
    }
    if let Some(stderr) = qemu.take_stderr() {
        let tx_err = tx.clone();
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                let _ = tx_err.send(line);
            }
        });
    }
    drop(tx);

    let mut state = SerialState::default();

    let deadline = start + opts.timeout;
    let wait_for_rss = spec.report_rss;
    let mut post_ready_grace_end: Option<Instant> = None;

    while state.ready.is_none() || post_ready_grace_end.is_some_and(|g| Instant::now() < g) {
        if STOP_REQUESTED.load(Ordering::SeqCst) {
            qemu.shutdown();
            return Err("interrupted by signal before guest reached ready state".to_string());
        }

        let now = Instant::now();
        if state.ready.is_none() && now >= deadline {
            qemu.shutdown();
            let tail = state.tail_lines.join("\n");
            return Err(format!(
                "timed out after {}s waiting for GRAN_READY\nlast serial lines:\n{tail}",
                opts.timeout.as_secs()
            ));
        }

        let wait_step = if let Some(grace) = post_ready_grace_end {
            grace
                .saturating_duration_since(now)
                .min(Duration::from_millis(50))
        } else {
            deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(100))
        };

        match rx.recv_timeout(wait_step) {
            Ok(line) => {
                let had_ready = state.ready.is_some();
                state.observe_line(line, start, opts.echo_serial);
                if let Some(exited) = state.child_exited.take() {
                    qemu.shutdown();
                    return Err(format!("guest supervised process exited: {exited}"));
                }
                if !had_ready && state.ready.is_some() {
                    if spec.self_check {
                        post_ready_grace_end = Some(Instant::now() + opts.timeout);
                    } else if wait_for_rss {
                        post_ready_grace_end = Some(Instant::now() + Duration::from_millis(750));
                    } else {
                        break;
                    }
                }
                if state.ready.is_some() {
                    let rss_done = !wait_for_rss || !state.rss_kib.is_empty();
                    let self_check_done = !spec.self_check || state.self_check.is_some();
                    if rss_done && self_check_done {
                        break;
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Ok(Some(reaped)) = qemu.try_wait() {
                    let status = reaped.format_status();
                    drain_serial_after_exit(
                        &rx,
                        &mut state,
                        start,
                        opts.echo_serial,
                        Duration::from_secs(2),
                    );
                    if let Some(exited) = state.child_exited.take() {
                        return Err(format!("guest supervised process exited: {exited}"));
                    }
                    if state.ready.is_some() {
                        break;
                    }
                    let tail = state.tail_lines.join("\n");
                    return Err(format!(
                        "QEMU exited ({status}) before GRAN_READY\nlast serial lines:\n{tail}"
                    ));
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                if state.ready.is_some() {
                    break;
                }
                let status = wait_status_or_shutdown(&mut qemu, Duration::from_secs(2));
                let tail = state.tail_lines.join("\n");
                return Err(format!(
                    "QEMU closed serial stream ({status}) before GRAN_READY\nlast serial lines:\n{tail}"
                ));
            }
        }
    }

    let ready = state
        .ready
        .clone()
        .ok_or_else(|| "guest never emitted GRAN_READY".to_string())?;
    validate_self_check(spec.self_check, state.self_check.as_deref())?;
    let mut smoke_checks = Vec::new();

    if opts.smoke {
        let self_poweroff = ready.mode == "probe" || ready.mode == "exec";
        if self_poweroff {
            // Guest powers off on its own after emitting markers; wait briefly
            // for clean exit before falling back to SIGTERM.
            wait_for_clean_exit_or_shutdown(
                &mut qemu,
                &rx,
                &mut state,
                start,
                opts.echo_serial,
                Duration::from_secs(5),
            );
        }
        smoke_checks = run_smoke_checks(
            spec,
            opts,
            &ready,
            state.probe.as_ref(),
            state.exit_status.as_deref(),
        );
        if !self_poweroff {
            qemu.shutdown();
        }
        let failed: Vec<&SmokeResult> = smoke_checks.iter().filter(|c| !c.ok).collect();
        if !failed.is_empty() {
            let summary = failed
                .iter()
                .map(|c| format!("{}: {}", c.name, c.detail))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(format!("smoke checks failed: {summary}"));
        }
    } else if spec.exit_after_ready || ready.mode == "probe" || ready.mode == "exec" {
        // Guest will power off on its own; wait briefly for clean exit (capturing
        // full wait4 peak RSS), then force-clean if it stalls.
        wait_for_clean_exit_or_shutdown(
            &mut qemu,
            &rx,
            &mut state,
            start,
            opts.echo_serial,
            Duration::from_secs(5),
        );
        if ready.mode == "exec" && state.exit_status.is_none() {
            return Err("guest exec never emitted GRAN_EXIT status".to_string());
        }
    } else {
        // Serving mode: stream serial output until Ctrl-C / SIGTERM; any
        // unexpected QEMU or supervised child exit fails closed after draining
        // remaining buffered serial output.
        loop {
            if STOP_REQUESTED.load(Ordering::SeqCst) {
                qemu.shutdown();
                break;
            }
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(line) => {
                    state.observe_line(line, start, opts.echo_serial);
                    if let Some(exited) = state.child_exited.take() {
                        qemu.shutdown();
                        return Err(format!("guest supervised process exited: {exited}"));
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Ok(Some(reaped)) = qemu.try_wait() {
                        let status = reaped.format_status();
                        drain_serial_after_exit(
                            &rx,
                            &mut state,
                            start,
                            opts.echo_serial,
                            Duration::from_secs(2),
                        );
                        if STOP_REQUESTED.load(Ordering::SeqCst) {
                            break;
                        }
                        if let Some(exited) = state.child_exited.take() {
                            return Err(format!("guest supervised process exited: {exited}"));
                        }
                        let tail = state.tail_lines.join("\n");
                        return Err(format!(
                            "QEMU exited unexpectedly in serving mode ({status})\nlast serial lines:\n{tail}"
                        ));
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    if STOP_REQUESTED.load(Ordering::SeqCst) {
                        qemu.shutdown();
                        break;
                    }
                    let status = wait_status_or_shutdown(&mut qemu, Duration::from_secs(2));
                    if STOP_REQUESTED.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Some(exited) = state.child_exited.take() {
                        return Err(format!("guest supervised process exited: {exited}"));
                    }
                    let tail = state.tail_lines.join("\n");
                    return Err(format!(
                        "QEMU exited unexpectedly in serving mode ({status})\nlast serial lines:\n{tail}"
                    ));
                }
            }
        }
    }

    let guest_exit_code = state.exit_status.as_deref().and_then(parse_guest_exit_code);
    Ok(RunOutcome {
        ready,
        host_ready_ms: state.host_ready_ms,
        host_peak_rss_kib: qemu.peak_rss_kib(),
        probe: state.probe,
        rss_kib: state.rss_kib,
        self_check: state.self_check,
        exit_status: state.exit_status,
        guest_exit_code,
        smoke_checks,
    })
}

fn default_smoke_url(spec: &QemuSpec, opts: &RunOptions) -> Result<String, String> {
    if let Some(url) = &opts.smoke_url {
        return Ok(url.clone());
    }
    match &spec.net {
        NetConfig::User { hostfwds, .. } => {
            let Some(pf) = hostfwds.first() else {
                return Err(
                    "--smoke in service mode with --net user requires --hostfwd HOST_PORT:GUEST_PORT or --smoke-url http://..."
                        .to_string(),
                );
            };
            Ok(format!("http://127.0.0.1:{}/health", pf.host_port))
        }
        NetConfig::Tap { .. } => {
            let ip = opts.guest_ip.as_deref().unwrap_or("10.0.2.15");
            if ip.contains(':') {
                Ok(format!("http://[{ip}]:8080/health"))
            } else {
                Ok(format!("http://{ip}:8080/health"))
            }
        }
        NetConfig::None => Err("no network configured for host HTTP smoke check".to_string()),
    }
}

fn run_smoke_checks(
    spec: &QemuSpec,
    opts: &RunOptions,
    ready: &ReadyEvent,
    probe: Option<&serde_json::Value>,
    exit_status: Option<&str>,
) -> Vec<SmokeResult> {
    match ready.mode.as_str() {
        "probe" => vec![evaluate_probe_smoke(
            probe,
            !matches!(spec.net, NetConfig::None),
        )],
        "exec" => {
            let ok = exit_status == Some("exit-code:0");
            vec![SmokeResult {
                name: "guest-exec".to_string(),
                ok,
                detail: exit_status
                    .map(str::to_string)
                    .unwrap_or_else(|| "missing GRAN_EXIT status".to_string()),
            }]
        }
        _ => match default_smoke_url(spec, opts) {
            Ok(url) => vec![http_smoke_check(
                "http-smoke",
                &url,
                opts.smoke_host.as_deref(),
                opts.smoke_expect_status,
                Duration::from_secs(5),
            )],
            Err(detail) => vec![SmokeResult {
                name: "http-smoke".to_string(),
                ok: false,
                detail,
            }],
        },
    }
}

fn evaluate_probe_smoke(probe: Option<&serde_json::Value>, require_eth0: bool) -> SmokeResult {
    let ok = probe.is_some_and(|v| {
        v["getrandom_ok"].as_bool() == Some(true)
            && v["bind_loopback_ok"].as_bool() == Some(true)
            && (!require_eth0 || v["bind_eth0_ok"].as_bool() == Some(true))
            && v["flock_ok"].as_bool() == Some(true)
    });
    SmokeResult {
        name: "kernel-probe".to_string(),
        ok,
        detail: probe
            .map(|v| v.to_string())
            .unwrap_or_else(|| "missing GRAN_PROBE payload".to_string()),
    }
}

/// Perform a cleartext HTTP/1.1 GET smoke probe, retrying transient connect or
/// ARP startup delays up to `retry_budget` (important for Asterinas TAP's
/// ~600 ms cold ARP resolution right after `GRAN_READY`).
pub fn http_smoke_check(
    name: &str,
    url: &str,
    host_override: Option<&str>,
    expected_status: u16,
    retry_budget: Duration,
) -> SmokeResult {
    let parsed = match parse_http_url(url) {
        Ok(p) => p,
        Err(detail) => {
            return SmokeResult {
                name: name.to_string(),
                ok: false,
                detail,
            };
        }
    };
    let host_header = host_override
        .unwrap_or(&parsed.default_host_header)
        .to_string();
    if host_header.contains('\r') || host_header.contains('\n') {
        return SmokeResult {
            name: name.to_string(),
            ok: false,
            detail: "smoke Host header cannot contain CR/LF".to_string(),
        };
    }

    let addrs = match resolve_socket_addrs(&parsed.host, parsed.port) {
        Ok(list) => list,
        Err(detail) => {
            return SmokeResult {
                name: name.to_string(),
                ok: false,
                detail,
            };
        }
    };

    let deadline = Instant::now() + retry_budget;
    let mut last_err = String::from("smoke budget exhausted");

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return SmokeResult {
                name: name.to_string(),
                ok: false,
                detail: last_err,
            };
        }
        let step_timeout = remaining.min(Duration::from_secs(2));
        match single_http_get(&addrs, &host_header, &parsed.path, step_timeout) {
            Ok((code, body)) => {
                return SmokeResult {
                    name: name.to_string(),
                    ok: code == expected_status,
                    detail: format!("HTTP {code} (expected {expected_status}) body={body:?}"),
                };
            }
            Err(err) => {
                last_err = err;
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return SmokeResult {
                        name: name.to_string(),
                        ok: false,
                        detail: last_err,
                    };
                }
                thread::sleep(Duration::from_millis(50).min(left));
            }
        }
    }
}

const MAX_SMOKE_BODY_BYTES: usize = 65_536;
const MAX_SMOKE_HEADER_BYTES: usize = 65_536;

fn format_addr_list(addrs: &[SocketAddr]) -> String {
    addrs
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn single_http_get(
    addrs: &[SocketAddr],
    host_header: &str,
    path: &str,
    timeout: Duration,
) -> Result<(u16, String), String> {
    let deadline = Instant::now() + timeout;
    let (mut stream, addr) = connect_any_addr(addrs, timeout)
        .map_err(|e| format!("connect {}: {e}", format_addr_list(addrs)))?;
    let io_timeout = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(1));
    let _ = stream.set_read_timeout(Some(io_timeout));
    let _ = stream.set_write_timeout(Some(io_timeout));
    let _ = stream.set_nodelay(true);
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: gran-smoke\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write {addr}{path}: {e}"))?;

    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(1));
    let _ = stream.set_read_timeout(Some(remaining));
    let mut reader = BufReader::new(stream);
    read_smoke_http_response(&mut reader).map_err(|e| format!("read {addr}{path}: {e}"))
}

fn read_smoke_http_response<R: BufRead>(reader: &mut R) -> Result<(u16, String), String> {
    let mut status_line = String::new();
    let n = reader
        .read_line(&mut status_line)
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("empty HTTP response".to_string());
    }
    let status_trimmed = status_line.trim_end_matches(['\r', '\n']);
    let mut parts = status_trimmed.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| format!("malformed status line: {status_trimmed:?}"))?;
    if !version.starts_with("HTTP/1.") {
        return Err(format!(
            "unexpected HTTP version in status line: {status_trimmed:?}"
        ));
    }
    let code = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed status line: {status_trimmed:?}"))?;

    let mut content_length: Option<u64> = None;
    let mut chunked = false;
    let mut header_bytes = n;
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if read == 0 {
            return Err("EOF while reading HTTP headers".to_string());
        }
        header_bytes += read;
        if header_bytes > MAX_SMOKE_HEADER_BYTES {
            return Err("HTTP response headers exceeded 64 KiB limit".to_string());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            let value = val.trim();
            if name.eq_ignore_ascii_case("content-length") {
                if let Ok(len) = value.parse::<u64>() {
                    content_length = Some(len);
                }
            } else if name.eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    let mut body_buf = Vec::new();
    if matches!(code, 100..=199 | 204 | 304) {
        // Status codes without a message body.
    } else if chunked {
        read_smoke_chunked_body(reader, &mut body_buf)?;
    } else if let Some(len) = content_length {
        let to_capture = usize::try_from(len)
            .unwrap_or(MAX_SMOKE_BODY_BYTES)
            .min(MAX_SMOKE_BODY_BYTES);
        body_buf.resize(to_capture, 0);
        reader
            .read_exact(&mut body_buf)
            .map_err(|e| format!("truncated HTTP body: {e}"))?;
    } else {
        let _ = reader
            .take(MAX_SMOKE_BODY_BYTES as u64)
            .read_to_end(&mut body_buf);
    }

    let body = String::from_utf8_lossy(&body_buf).trim().to_string();
    Ok((code, body))
}

fn read_smoke_chunked_body<R: BufRead>(reader: &mut R, out: &mut Vec<u8>) -> Result<(), String> {
    let mut line = String::new();
    let mut discard = [0u8; 4096];
    loop {
        line.clear();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("EOF reading chunk size".to_string());
        }
        let size_hex = line.trim().split(';').next().unwrap_or("").trim();
        let mut remaining = u64::from_str_radix(size_hex, 16)
            .map_err(|_| format!("invalid chunk size {size_hex:?}"))?;
        if remaining == 0 {
            loop {
                line.clear();
                let t = reader.read_line(&mut line).map_err(|e| e.to_string())?;
                if t == 0 || line.trim_end_matches(['\r', '\n']).is_empty() {
                    break;
                }
            }
            return Ok(());
        }
        while remaining > 0 {
            let step = usize::try_from(remaining)
                .unwrap_or(discard.len())
                .min(discard.len());
            let got = reader
                .read(&mut discard[..step])
                .map_err(|e| e.to_string())?;
            if got == 0 {
                return Err("truncated chunked HTTP body".to_string());
            }
            let room = MAX_SMOKE_BODY_BYTES.saturating_sub(out.len());
            if room > 0 {
                out.extend_from_slice(&discard[..got.min(room)]);
            }
            remaining -= got as u64;
        }
        line.clear();
        let _ = reader.read_line(&mut line).map_err(|e| e.to_string())?;
    }
}

fn wait_for_clean_exit_or_shutdown(
    qemu: &mut QemuChildGuard,
    rx: &mpsc::Receiver<String>,
    state: &mut SerialState,
    start: Instant,
    echo_serial: bool,
    wait_budget: Duration,
) {
    let wait_end = Instant::now() + wait_budget;
    let mut serial_open = true;
    while Instant::now() < wait_end {
        if STOP_REQUESTED.load(Ordering::SeqCst) {
            break;
        }
        if let Ok(Some(_)) = qemu.try_wait() {
            if serial_open {
                drain_serial_after_exit(
                    rx,
                    state,
                    start,
                    echo_serial,
                    wait_end.saturating_duration_since(Instant::now()),
                );
            }
            break;
        }
        if serial_open {
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(line) => state.observe_line(line, start, echo_serial),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => serial_open = false,
            }
        } else {
            thread::sleep(Duration::from_millis(10));
        }
    }
    qemu.shutdown();
}

fn wait_status_or_shutdown(qemu: &mut QemuChildGuard, wait_budget: Duration) -> String {
    let deadline = Instant::now() + wait_budget;
    while Instant::now() < deadline {
        match qemu.try_wait() {
            Ok(Some(reaped)) => return reaped.format_status(),
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(err) => return err,
        }
    }
    qemu.shutdown();
    "serial stream closed".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qemu::{Accel, KernelKind, Machine, Offloads, PortForward};
    use std::net::TcpListener;
    use std::path::PathBuf;

    #[test]
    fn parses_ready_probe_rss_exit_and_child_exited_markers() {
        let ready = parse_ready_line(
            "[    0.258] GRAN_READY mode=service app=/bin/app proxy=/bin/proxy boot_ms=258 kernel=Asterinas:0.19.0",
        )
        .unwrap();
        assert_eq!(ready.mode, "service");
        assert_eq!(ready.boot_ms, 258);
        assert_eq!(ready.kernel.as_deref(), Some("Asterinas:0.19.0"));
        assert_eq!(
            ready.fields.get("proxy").map(String::as_str),
            Some("/bin/proxy")
        );

        let probe = parse_probe_line(
            "GRAN_PROBE {\"getrandom_ok\":true,\"bind_loopback_ok\":true,\"bind_eth0_ok\":true,\"flock_ok\":true}",
        )
        .unwrap();
        assert_eq!(probe["getrandom_ok"], true);
        assert_eq!(probe["flock_ok"], true);

        let rss = parse_rss_line(
            "GRAN_RSS init_kib=1200 app_kib=28000 proxy_kib=unknown total_kib=29200",
        )
        .unwrap();
        assert_eq!(rss.get("init_kib"), Some(&Some(1200)));
        assert_eq!(rss.get("app_kib"), Some(&Some(28000)));
        assert_eq!(rss.get("proxy_kib"), Some(&None));
        assert_eq!(rss.get("total_kib"), Some(&Some(29200)));

        let exited =
            parse_child_exited_line("GRAN_CHILD_EXITED name=proxy status=exit-code:1").unwrap();
        assert!(exited.contains("name=proxy"));

        assert_eq!(
            parse_exit_line("GRAN_EXIT name=app status=exit-code:0").as_deref(),
            Some("exit-code:0")
        );
    }

    #[test]
    fn parses_http_urls_and_rejects_https_or_malformed() {
        let u1 = parse_http_url("http://10.0.2.15:8080/health?v=1").unwrap();
        assert_eq!(u1.host, "10.0.2.15");
        assert_eq!(u1.port, 8080);
        assert_eq!(u1.path, "/health?v=1");
        assert_eq!(u1.default_host_header, "10.0.2.15:8080");

        let u2 = parse_http_url("http://127.0.0.1").unwrap();
        assert_eq!(u2.port, 80);
        assert_eq!(u2.path, "/");
        assert_eq!(u2.default_host_header, "127.0.0.1");

        assert!(parse_http_url("https://10.0.2.15:8443/health").is_err());
        assert!(parse_http_url("10.0.2.15:8080/health").is_err());
        assert!(parse_http_url("http://10.0.2.15:0/health").is_err());
    }

    #[test]
    fn http_smoke_check_passes_matching_status_and_fails_mismatch() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let mut stream = stream.unwrap();
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .unwrap();
            }
        });

        let url = format!("http://{addr}/health");
        let pass = http_smoke_check("ok-test", &url, None, 200, Duration::from_secs(2));
        assert!(pass.ok, "expected pass, got: {:?}", pass);

        let fail = http_smoke_check("mismatch-test", &url, None, 204, Duration::from_secs(2));
        assert!(!fail.ok, "expected mismatch fail, got: {:?}", fail);
        server.join().unwrap();
    }

    #[test]
    fn probe_smoke_checks_eth0_only_when_network_is_enabled() {
        let missing_eth0 = serde_json::json!({
            "getrandom_ok": true,
            "bind_loopback_ok": true,
            "bind_eth0_ok": false,
            "flock_ok": true
        });
        assert!(!evaluate_probe_smoke(Some(&missing_eth0), true).ok);
        assert!(evaluate_probe_smoke(Some(&missing_eth0), false).ok);

        let all_ok = serde_json::json!({
            "getrandom_ok": true,
            "bind_loopback_ok": true,
            "bind_eth0_ok": true,
            "flock_ok": true
        });
        assert!(evaluate_probe_smoke(Some(&all_ok), true).ok);
    }

    #[test]
    fn self_check_validation_requires_ok_true_when_enabled() {
        assert!(validate_self_check(false, None).is_ok());
        assert!(validate_self_check(true, None).is_err());
        assert!(validate_self_check(true, Some("ok=false detail=app timeout")).is_err());
        assert!(validate_self_check(true, Some("ok=true_bogus")).is_err());
        assert!(validate_self_check(true, Some("ok=true")).is_ok());
        assert!(validate_self_check(true, Some("ok=true detail=app_health=200")).is_ok());
    }

    #[test]
    fn parse_cpu_list_handles_ranges_dedup_and_rejects_invalid() {
        assert_eq!(parse_cpu_list("0-1").unwrap(), vec![0, 1]);
        assert_eq!(parse_cpu_list("2,0-1,1").unwrap(), vec![0, 1, 2]);
        assert_eq!(parse_cpu_list(" 4 - 7 ").unwrap(), vec![4, 5, 6, 7]);
        assert_eq!(format_cpu_list(&parse_cpu_list(" 4 - 7 ").unwrap()), "4-7");
        assert_eq!(
            format_cpu_list(&parse_cpu_list("2, 0 - 1, 5, 7-8, 1").unwrap()),
            "0-2,5,7-8"
        );
        assert_eq!(format_cpu_list(&[3]), "3");
        assert!(parse_cpu_list("").is_err());
        assert!(parse_cpu_list("   ").is_err());
        assert!(parse_cpu_list("2-1").is_err());
        assert!(parse_cpu_list("0,,1").is_err());
        assert!(parse_cpu_list("abc").is_err());
        assert!(parse_cpu_list("1024").is_err());
    }

    #[test]
    fn single_core_tap_pin_warning_flags_only_smp1_tap_vhost_off_single_cpu() {
        let mut spec = QemuSpec {
            qemu_bin: "qemu-system-x86_64".to_string(),
            kernel_kind: KernelKind::GranPvh,
            kernel_path: PathBuf::from("/tmp/k"),
            initrd_path: PathBuf::from("/tmp/i"),
            accel: Accel::Kvm,
            cpu: None,
            machine: Machine::Q35,
            cpus: 1,
            memory_mib: 512,
            net: NetConfig::Tap {
                ifname: "tap-gran0".to_string(),
                vhost: false,
                offloads: Offloads::Off,
            },
            vsock_cid: None,
            data_disk: None,
            ro_disk: None,
            mode: "service".to_string(),
            exit_after_ready: false,
            self_check: false,
            report_rss: true,
            extra_cmdline: Vec::new(),
        };

        assert!(single_core_tap_pin_warning(&spec, &[0]).is_some());
        assert!(single_core_tap_pin_warning(&spec, &[0, 1]).is_none());

        spec.net = NetConfig::Tap {
            ifname: "tap-gran0".to_string(),
            vhost: true,
            offloads: Offloads::Off,
        };
        assert!(single_core_tap_pin_warning(&spec, &[0]).is_none());

        spec.net = NetConfig::User {
            hostfwds: vec![PortForward {
                host_port: 18080,
                guest_port: 8080,
            }],
            offloads: Offloads::Off,
        };
        assert!(single_core_tap_pin_warning(&spec, &[0]).is_none());
    }

    #[test]
    fn drain_serial_after_exit_waits_for_delayed_reader_thread_disconnect() {
        let (tx, rx) = mpsc::channel::<String>();
        let producer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            tx.send(
                "GRAN_PROBE {\"getrandom_ok\":true,\"bind_loopback_ok\":true,\"bind_eth0_ok\":true,\"flock_ok\":true}"
                    .to_string(),
            )
            .unwrap();
            tx.send("GRAN_READY mode=probe boot_ms=2 kernel=Linux:5.13.0".to_string())
                .unwrap();
            tx.send("GRAN_RSS init_kib=572 total_kib=572".to_string())
                .unwrap();
            tx.send("GRAN_SELF_CHECK ok=true detail=probe=ok".to_string())
                .unwrap();
        });

        let mut state = SerialState::default();
        drain_serial_after_exit(
            &rx,
            &mut state,
            Instant::now(),
            false,
            Duration::from_secs(2),
        );
        producer.join().unwrap();

        assert_eq!(state.ready.as_ref().map(|r| r.mode.as_str()), Some("probe"));
        assert!(state.probe.is_some());
        assert_eq!(state.rss_kib.get("total_kib"), Some(&Some(572)));
        assert_eq!(state.self_check.as_deref(), Some("ok=true detail=probe=ok"));
        assert!(validate_self_check(true, state.self_check.as_deref()).is_ok());
    }

    #[test]
    fn run_qemu_rejects_smoke_combined_with_exit_after_ready_or_net_none_service() {
        let mut spec = QemuSpec {
            qemu_bin: "qemu-system-x86_64".to_string(),
            kernel_kind: KernelKind::GranPvh,
            kernel_path: PathBuf::from("/tmp/k"),
            initrd_path: PathBuf::from("/tmp/i"),
            accel: Accel::Kvm,
            cpu: None,
            machine: Machine::Q35,
            cpus: 1,
            memory_mib: 512,
            net: NetConfig::User {
                hostfwds: vec![PortForward {
                    host_port: 18080,
                    guest_port: 8080,
                }],
                offloads: Offloads::Off,
            },
            vsock_cid: None,
            data_disk: None,
            ro_disk: None,
            mode: "service".to_string(),
            exit_after_ready: true,
            self_check: false,
            report_rss: true,
            extra_cmdline: Vec::new(),
        };
        let opts = RunOptions {
            smoke: true,
            ..RunOptions::default()
        };
        let err = run_qemu(&spec, &opts).unwrap_err();
        assert!(err.contains("--smoke"));
        assert!(err.contains("--exit-after-ready"));

        spec.exit_after_ready = false;
        spec.net = NetConfig::None;
        let err2 = run_qemu(&spec, &opts).unwrap_err();
        assert!(err2.contains("--net none"));

        spec.net = NetConfig::Tap {
            ifname: "tap-gran0".to_string(),
            vhost: false,
            offloads: Offloads::Off,
        };
        let conflict_opts = RunOptions {
            smoke: true,
            guest_ip: Some("10.0.2.15".to_string()),
            smoke_url: Some("http://10.0.2.15:8080/health".to_string()),
            ..RunOptions::default()
        };
        assert!(run_qemu(&spec, &conflict_opts).is_err());

        spec.mode = "probe".to_string();
        let wrong_mode_opts = RunOptions {
            smoke: true,
            guest_ip: Some("10.0.2.15".to_string()),
            ..RunOptions::default()
        };
        assert!(run_qemu(&spec, &wrong_mode_opts).is_err());

        // Service mode `--net user --smoke` fails fast when neither --hostfwd nor --smoke-url is set.
        spec.mode = "service".to_string();
        spec.net = NetConfig::User {
            hostfwds: Vec::new(),
            offloads: Offloads::Off,
        };
        let err_no_fwd = run_qemu(&spec, &opts).unwrap_err();
        assert!(err_no_fwd.contains("--hostfwd"));
        assert!(err_no_fwd.contains("--smoke-url"));
        assert!(default_smoke_url(&spec, &opts).is_err());

        // With explicit --hostfwd, default_smoke_url derives from the first host port.
        spec.net = NetConfig::User {
            hostfwds: vec![PortForward {
                host_port: 19090,
                guest_port: 8080,
            }],
            offloads: Offloads::Off,
        };
        assert_eq!(
            default_smoke_url(&spec, &opts).unwrap(),
            "http://127.0.0.1:19090/health"
        );
    }

    #[test]
    fn resolve_and_connect_prefers_ipv4_and_falls_back_across_addresses() {
        let addrs = resolve_socket_addrs("localhost", 18080).unwrap();
        assert!(
            addrs[0].is_ipv4(),
            "expected IPv4 address first for localhost, got: {addrs:?}"
        );

        let dead_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let live_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let live_addr = live_listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let _accepted = live_listener.accept().unwrap();
        });

        let (_stream, connected) =
            connect_any_addr(&[closed_addr, live_addr], Duration::from_secs(2)).unwrap();
        assert_eq!(connected, live_addr);
        server.join().unwrap();
    }

    #[test]
    fn http_smoke_validates_http1_prefix_and_returns_without_waiting_on_keep_open_server() {
        use std::io::Cursor;

        let mut bad = Cursor::new(b"NOT_HTTP 200 OK\r\nContent-Length: 2\r\n\r\nok".as_slice());
        assert!(read_smoke_http_response(&mut bad).is_err());

        let mut chunked = Cursor::new(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n".as_slice(),
        );
        assert_eq!(
            read_smoke_http_response(&mut chunked).unwrap(),
            (200, "ok".to_string())
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .unwrap();
            let _ = stream.flush();
            // Deliberately ignore Connection: close and hold socket open.
            thread::sleep(Duration::from_millis(600));
        });

        let start = Instant::now();
        let res = http_smoke_check(
            "keep-open",
            &format!("http://{addr}/health"),
            None,
            200,
            Duration::from_secs(2),
        );
        assert!(res.ok, "expected pass, got: {res:?}");
        assert!(
            start.elapsed() < Duration::from_millis(450),
            "smoke probe blocked waiting for peer EOF: {:?}",
            start.elapsed()
        );
        server.join().unwrap();
    }

    #[test]
    fn serving_mode_fails_on_unexpected_exit_and_drains_final_markers() {
        use std::fs::{self, DirBuilder};
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        use std::sync::atomic::AtomicU64;
        use std::time::{SystemTime, UNIX_EPOCH};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "gran-runner-test-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut db = DirBuilder::new();
        db.mode(0o700);
        db.create(&dir).unwrap();

        let write_script = |name: &str, body: &str| -> PathBuf {
            let p = dir.join(name);
            fs::write(&p, body).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            p
        };

        let make_spec = |bin: &PathBuf, mode: &str| QemuSpec {
            qemu_bin: bin.display().to_string(),
            kernel_kind: KernelKind::GranPvh,
            kernel_path: PathBuf::from("/tmp/k"),
            initrd_path: PathBuf::from("/tmp/i"),
            accel: Accel::Kvm,
            cpu: None,
            machine: Machine::Q35,
            cpus: 1,
            memory_mib: 512,
            net: NetConfig::None,
            vsock_cid: None,
            data_disk: None,
            ro_disk: None,
            mode: mode.to_string(),
            exit_after_ready: false,
            self_check: false,
            report_rss: true,
            extra_cmdline: Vec::new(),
        };

        let opts = RunOptions {
            timeout: Duration::from_secs(5),
            echo_serial: false,
            ..RunOptions::default()
        };

        // 1. Serving mode: unexpected panic + exit 0 must fail closed and include panic line.
        let panic_bin = write_script(
            "fake-qemu-panic.sh",
            "#!/bin/sh\necho 'GRAN_READY mode=service boot_ms=5 kernel=Linux:5.13.0'\necho 'GRAN_RSS init_kib=500 total_kib=500'\nsleep 0.05\necho 'ERROR : Uncaught panic: page_fault.rs:10'\nexit 0\n",
        );
        let err = run_qemu(&make_spec(&panic_bin, "service"), &opts).unwrap_err();
        assert!(
            err.contains("exited unexpectedly in serving mode"),
            "expected serving-mode unexpected exit error, got: {err}"
        );
        assert!(
            err.contains("Uncaught panic: page_fault.rs:10"),
            "expected drained panic tail line, got: {err}"
        );

        // 2. Serving mode: late GRAN_CHILD_EXITED right before exit must be captured.
        let child_exit_bin = write_script(
            "fake-qemu-child-exit.sh",
            "#!/bin/sh\necho 'GRAN_READY mode=service boot_ms=5 kernel=Linux:5.13.0'\necho 'GRAN_RSS init_kib=500 total_kib=500'\nsleep 0.05\necho 'GRAN_CHILD_EXITED name=app status=exit-code:1'\nexit 0\n",
        );
        let err_child = run_qemu(&make_spec(&child_exit_bin, "service"), &opts).unwrap_err();
        assert!(
            err_child.contains("GRAN_CHILD_EXITED name=app status=exit-code:1"),
            "expected GRAN_CHILD_EXITED error, got: {err_child}"
        );

        // 3. Non-smoke exec mode: missing GRAN_EXIT must fail; exit-code:0 must succeed.
        let missing_exit_bin = write_script(
            "fake-qemu-exec-missing.sh",
            "#!/bin/sh\necho 'GRAN_READY mode=exec boot_ms=3 kernel=Linux:5.13.0'\necho 'GRAN_RSS init_kib=500 total_kib=500'\nexit 0\n",
        );
        let err_missing = run_qemu(&make_spec(&missing_exit_bin, "exec"), &opts).unwrap_err();
        assert!(
            err_missing.contains("GRAN_EXIT"),
            "expected missing GRAN_EXIT error, got: {err_missing}"
        );

        let ok_exec_bin = write_script(
            "fake-qemu-exec-ok.sh",
            "#!/bin/sh\necho 'GRAN_EXIT name=app status=exit-code:0'\necho 'GRAN_READY mode=exec boot_ms=3 kernel=Linux:5.13.0'\necho 'GRAN_RSS init_kib=500 total_kib=500'\nexit 0\n",
        );
        let outcome = run_qemu(&make_spec(&ok_exec_bin, "exec"), &opts).unwrap();
        assert_eq!(outcome.exit_status.as_deref(), Some("exit-code:0"));
        assert_eq!(outcome.guest_exit_code, Some(0));
        assert!(
            outcome.host_peak_rss_kib.is_some_and(|rss| rss > 0),
            "expected positive wait4 host_peak_rss_kib, got: {:?}",
            outcome.host_peak_rss_kib
        );

        // 4. Non-zero guest exec exit still returns structured RunOutcome with
        // exact guest_exit_code and host_peak_rss_kib (never discards JSON).
        let fail_exec_bin = write_script(
            "fake-qemu-exec-fail2.sh",
            "#!/bin/sh\necho 'GRAN_EXIT name=app status=exit-code:2'\necho 'GRAN_READY mode=exec boot_ms=4 kernel=Linux:5.13.0'\necho 'GRAN_RSS init_kib=500 total_kib=500'\nexit 0\n",
        );
        let fail_outcome = run_qemu(&make_spec(&fail_exec_bin, "exec"), &opts).unwrap();
        assert_eq!(fail_outcome.exit_status.as_deref(), Some("exit-code:2"));
        assert_eq!(fail_outcome.guest_exit_code, Some(2));
        assert!(fail_outcome.host_peak_rss_kib.is_some_and(|rss| rss > 0));

        // 5. Signal-terminated guest exec preserves exit_status with guest_exit_code=None.
        let sig_exec_bin = write_script(
            "fake-qemu-exec-sig9.sh",
            "#!/bin/sh\necho 'GRAN_EXIT name=app status=signal:9'\necho 'GRAN_READY mode=exec boot_ms=4 kernel=Linux:5.13.0'\necho 'GRAN_RSS init_kib=500 total_kib=500'\nexit 0\n",
        );
        let sig_outcome = run_qemu(&make_spec(&sig_exec_bin, "exec"), &opts).unwrap();
        assert_eq!(sig_outcome.exit_status.as_deref(), Some("signal:9"));
        assert_eq!(sig_outcome.guest_exit_code, None);
        assert!(sig_outcome.host_peak_rss_kib.is_some_and(|rss| rss > 0));

        // 6. --smoke in self-powering-off probe/exec modes waits briefly for clean
        // QEMU exit rather than immediately sending SIGTERM.
        let smoke_opts = RunOptions {
            timeout: Duration::from_secs(5),
            smoke: true,
            echo_serial: false,
            ..RunOptions::default()
        };
        let term_marker = dir.join("sigterm-received");
        let probe_smoke_bin = write_script(
            "fake-qemu-probe-smoke.sh",
            &format!(
                "#!/bin/sh\ntrap 'echo signaled > \"{}\" ; exit 143' TERM\necho 'GRAN_PROBE {{\"getrandom_ok\":true,\"bind_loopback_ok\":true,\"bind_eth0_ok\":false,\"flock_ok\":true}}'\necho 'GRAN_READY mode=probe boot_ms=2 kernel=Linux:5.13.0'\necho 'GRAN_RSS init_kib=500 total_kib=500'\nsleep 0.08\nexit 0\n",
                term_marker.display()
            ),
        );
        let probe_outcome = run_qemu(&make_spec(&probe_smoke_bin, "probe"), &smoke_opts).unwrap();
        assert_eq!(probe_outcome.smoke_checks.len(), 1);
        assert!(probe_outcome.smoke_checks[0].ok);
        assert!(probe_outcome.host_peak_rss_kib.is_some_and(|rss| rss > 0));
        assert!(
            !term_marker.exists(),
            "probe --smoke sent premature SIGTERM to self-exiting QEMU"
        );

        let exec_smoke_bin = write_script(
            "fake-qemu-exec-smoke.sh",
            &format!(
                "#!/bin/sh\ntrap 'echo signaled > \"{}\" ; exit 143' TERM\necho 'GRAN_EXIT name=app status=exit-code:0'\necho 'GRAN_READY mode=exec boot_ms=3 kernel=Linux:5.13.0'\necho 'GRAN_RSS init_kib=500 total_kib=500'\nsleep 0.08\nexit 0\n",
                term_marker.display()
            ),
        );
        let exec_smoke_outcome =
            run_qemu(&make_spec(&exec_smoke_bin, "exec"), &smoke_opts).unwrap();
        assert_eq!(exec_smoke_outcome.smoke_checks.len(), 1);
        assert!(exec_smoke_outcome.smoke_checks[0].ok);
        assert_eq!(exec_smoke_outcome.guest_exit_code, Some(0));
        assert!(
            exec_smoke_outcome
                .host_peak_rss_kib
                .is_some_and(|rss| rss > 0)
        );
        assert!(
            !term_marker.exists(),
            "exec --smoke sent premature SIGTERM to self-exiting QEMU"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalizes_ru_maxrss_and_tracks_single_reap_guard() {
        // Linux reports KiB directly; macOS reports bytes.
        assert_eq!(normalize_ru_maxrss_kib(133_336, false), Some(133_336));
        assert_eq!(normalize_ru_maxrss_kib(133_336 * 1024, true), Some(133_336));
        assert_eq!(normalize_ru_maxrss_kib(0, false), None);
        assert_eq!(normalize_ru_maxrss_kib(0, true), None);
        assert_eq!(normalize_ru_maxrss_kib(512, true), None);

        // Negative ru_maxrss yields None.
        let mut neg_usage: libc::rusage = unsafe { std::mem::zeroed() };
        neg_usage.ru_maxrss = -1;
        assert_eq!(rusage_maxrss_kib(&neg_usage), None);

        // parse_guest_exit_code handles exit-code:N, exit:N, and signal:S.
        assert_eq!(parse_guest_exit_code("exit-code:0"), Some(0));
        assert_eq!(parse_guest_exit_code("exit-code:2"), Some(2));
        assert_eq!(parse_guest_exit_code("exit:42"), Some(42));
        assert_eq!(parse_guest_exit_code("signal:9"), None);
        assert_eq!(parse_guest_exit_code("raw-status:1"), None);

        // QemuChildGuard captures peak RSS once via wait4 and never double-waits.
        let child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut guard = QemuChildGuard::new(child);
        assert!(!guard.is_reaped());
        let first = guard.wait_with_rusage().unwrap();
        assert!(guard.is_reaped());
        assert_eq!(first.format_status(), "exit status: 0");
        assert!(first.peak_rss_kib.is_some_and(|rss| rss > 0));
        // Subsequent wait/try_wait/shutdown calls are idempotent and keep captured RSS.
        assert_eq!(
            guard.try_wait().unwrap().and_then(|r| r.peak_rss_kib),
            first.peak_rss_kib
        );
        guard.shutdown();
        assert_eq!(guard.peak_rss_kib(), first.peak_rss_kib);
    }
}
