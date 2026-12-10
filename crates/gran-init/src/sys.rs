// SPDX-FileCopyrightText: Copyright 2026 Alexander Orlov <info@lifub.com>

//! OS-level virtual filesystem mounts, network interface configuration,
//! capability probes, RSS reading, signal handling, and clean power-off.
//!
//! Linux-specific syscalls are gated behind `#[cfg(target_os = "linux")]` so
//! unit tests and clippy run cleanly on both macOS and Linux.

use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use crate::mode::{
    DEFAULT_DNS_IP, DEFAULT_GUEST_IP, KernelIdentity, MOUNTED_DATA_DIR, MOUNTED_RO_DIR, ProbeReport,
};

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_FORWARD_PID: AtomicI32 = AtomicI32::new(0);

/// Atomically forward `SIGTERM` at most once to the registered `exec`-mode
/// child PID. Uses only lock-free atomics and POSIX async-signal-safe `kill(2)`.
fn forward_shutdown_to_exec_child() {
    let pid = SHUTDOWN_FORWARD_PID.swap(0, Ordering::SeqCst);
    if pid > 0 {
        unsafe {
            let _ = libc::kill(pid, libc::SIGTERM);
        }
    }
}

extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    forward_shutdown_to_exec_child();
}

/// RAII registration that forwards `SIGTERM`/`SIGINT` directly to the active
/// `exec`-mode child inside the signal handler, closing the POSIX window
/// between checking `shutdown_requested()` and entering blocking `waitpid`.
pub struct ExecShutdownForwardGuard {
    _private: (),
}

impl ExecShutdownForwardGuard {
    pub fn register(pid: u32) -> Self {
        if let Ok(raw) = i32::try_from(pid)
            && raw > 0
        {
            SHUTDOWN_FORWARD_PID.store(raw, Ordering::SeqCst);
            if shutdown_requested() {
                forward_shutdown_to_exec_child();
            }
        }
        Self { _private: () }
    }

    pub fn disarm(&mut self) {
        SHUTDOWN_FORWARD_PID.store(0, Ordering::SeqCst);
    }
}

impl Drop for ExecShutdownForwardGuard {
    fn drop(&mut self) {
        self.disarm();
    }
}

/// Install `SIGTERM` and `SIGINT` handlers that flag a clean shutdown.
pub fn install_signal_handlers() {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handle_shutdown_signal as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_flags = 0;
        let _ = libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut());
        let _ = libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
    }
}

pub fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::SeqCst)
}

#[cfg(test)]
pub fn simulate_shutdown_signal_for_test() {
    handle_shutdown_signal(libc::SIGTERM);
}

#[cfg(test)]
pub fn reset_shutdown_state_for_test() {
    SHUTDOWN_FORWARD_PID.store(0, Ordering::SeqCst);
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
}

/// Send `SIGTERM` or `SIGKILL` to a child PID.
pub fn send_signal(pid: u32, sig: libc::c_int) {
    if let Ok(raw) = i32::try_from(pid)
        && raw > 0
    {
        unsafe {
            let _ = libc::kill(raw, sig);
        }
    }
}

/// Reap all exited children (and adopted orphans when running as PID 1) in a
/// single non-blocking `waitpid(-1, WNOHANG)` pass.
///
/// Returning `(pid, raw_status)` lets the supervisor match exited supervised
/// children without racing a separate `Child::try_wait()` call.
pub fn reap_zombies() -> Vec<(i32, i32)> {
    let mut reaped = Vec::new();
    unsafe {
        let mut status: libc::c_int = 0;
        loop {
            let pid = libc::waitpid(-1, &mut status, libc::WNOHANG);
            if pid > 0 {
                reaped.push((pid, status));
            } else if pid == 0 {
                break;
            } else {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
        }
    }
    reaped
}

/// Result of a single blocking `waitpid(-1, &status, 0)` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitAnyResult {
    /// Reaped child `(pid, raw_status)`.
    Reaped(i32, i32),
    /// Interrupted by a signal (`EINTR`); caller should check shutdown state and retry.
    Interrupted,
    /// No waitable child remains (`ECHILD`) or another terminal error occurred.
    NoChildren,
}

/// Wait for any child process (including adopted orphans when running as PID 1)
/// with blocking `waitpid(-1, &status, 0)`.
///
/// Signal handlers are installed with `sa_flags = 0` (without `SA_RESTART`), so
/// `SIGTERM`/`SIGINT` interrupts this call cleanly with [`WaitAnyResult::Interrupted`].
pub fn wait_any_child_blocking() -> WaitAnyResult {
    let mut status: libc::c_int = 0;
    let pid = unsafe { libc::waitpid(-1, &mut status, 0) };
    if pid > 0 {
        WaitAnyResult::Reaped(pid, status)
    } else {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            WaitAnyResult::Interrupted
        } else {
            WaitAnyResult::NoChildren
        }
    }
}

/// Block until a specific child PID has exited (used after `SIGKILL`).
pub fn wait_pid_blocking(pid: u32) {
    if let Ok(raw) = i32::try_from(pid)
        && raw > 0
    {
        let mut status: libc::c_int = 0;
        unsafe {
            loop {
                let rc = libc::waitpid(raw, &mut status, 0);
                if rc >= 0 {
                    break;
                }
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EINTR) {
                    break;
                }
            }
        }
    }
}

/// Decode a raw `waitpid(2)` status into a compact human-readable string.
pub fn format_wait_status(raw_status: i32) -> String {
    if libc::WIFEXITED(raw_status) {
        format!("exit-code:{}", libc::WEXITSTATUS(raw_status))
    } else if libc::WIFSIGNALED(raw_status) {
        format!("signal:{}", libc::WTERMSIG(raw_status))
    } else {
        format!("raw-status:{raw_status}")
    }
}

/// Ensure `/etc/hosts` and `/etc/resolv.conf` exist under `root`.
pub fn ensure_etc_files(root: &Path, nameserver: &str) -> Result<(), String> {
    let etc = root.join("etc");
    fs::create_dir_all(&etc).map_err(|e| format!("create {}: {e}", etc.display()))?;

    let hosts = etc.join("hosts");
    if !hosts.exists() {
        let content = format!("127.0.0.1 localhost\n{DEFAULT_GUEST_IP} gran\n");
        fs::write(&hosts, content).map_err(|e| format!("write {}: {e}", hosts.display()))?;
    }

    let resolv = etc.join("resolv.conf");
    if !resolv.exists() {
        let dns = if nameserver.trim().is_empty() {
            DEFAULT_DNS_IP
        } else {
            nameserver.trim()
        };
        let content = format!("nameserver {dns}\n");
        fs::write(&resolv, content).map_err(|e| format!("write {}: {e}", resolv.display()))?;
    }
    Ok(())
}

/// Encode an IPv4 address into a 16-byte `sockaddr_in` layout (`AF_INET` +
/// zero port + big-endian IPv4 bytes + 8 zero padding bytes).
#[cfg(any(target_os = "linux", test))]
pub fn encode_ipv4_sockaddr(octets: [u8; 4]) -> [u8; 16] {
    let mut raw = [0u8; 16];
    let family = (libc::AF_INET as u16).to_ne_bytes();
    raw[0] = family[0];
    raw[1] = family[1];
    raw[4] = octets[0];
    raw[5] = octets[1];
    raw[6] = octets[2];
    raw[7] = octets[3];
    raw
}

/// Parse `VmRSS:` in KiB from `/proc/<pid>/status` content.
pub fn parse_proc_status_vm_rss_kib(status_text: &str) -> Option<u64> {
    for line in status_text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let num = rest.split_whitespace().next()?;
            return num.parse::<u64>().ok();
        }
    }
    None
}

/// Parse resident pages from `/proc/<pid>/statm` (2nd whitespace-delimited field)
/// and convert to KiB using `page_size_bytes`.
pub fn parse_proc_statm_rss_kib(statm_text: &str, page_size_bytes: u64) -> Option<u64> {
    let resident_pages = statm_text.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    Some(resident_pages.saturating_mul(page_size_bytes) / 1024)
}

/// Read RSS in KiB for `pid` (`None` if `/proc` is unavailable or lacks RSS).
pub fn read_process_rss_kib(pid: Option<u32>) -> Option<u64> {
    let proc_dir = match pid {
        Some(p) => format!("/proc/{p}"),
        None => "/proc/self".to_string(),
    };
    if let Ok(status) = fs::read_to_string(format!("{proc_dir}/status"))
        && let Some(kib) = parse_proc_status_vm_rss_kib(&status)
    {
        return Some(kib);
    }
    if let Ok(statm) = fs::read_to_string(format!("{proc_dir}/statm")) {
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let page_bytes = u64::try_from(page_size).unwrap_or(4096);
        return parse_proc_statm_rss_kib(&statm, page_bytes);
    }
    None
}

/// Read `/proc/cmdline` best-effort (returns empty string if unavailable).
pub fn read_proc_cmdline() -> String {
    fs::read_to_string("/proc/cmdline").unwrap_or_default()
}

/// Mount standard Linux virtual filesystems once during PID 1 startup, with
/// bounded `tmpfs` sizes on `/dev/shm` (`128M`) and `/tmp` (`512M`) so runaway
/// temporary writes cannot exhaust RAM-backed guest memory.
#[cfg(target_os = "linux")]
pub fn mount_virtual_filesystems() {
    use std::ffi::CString;

    let mounts: [(&str, &str, &str, usize, Option<&str>); 5] = [
        ("proc", "/proc", "proc", 0, None),
        ("sysfs", "/sys", "sysfs", 0, None),
        ("devtmpfs", "/dev", "devtmpfs", 0, None),
        ("tmpfs", "/dev/shm", "tmpfs", 0, Some("size=128M")),
        ("tmpfs", "/tmp", "tmpfs", 0, Some("size=512M")),
    ];

    for (source, target, fstype, flags, data) in mounts {
        let _ = fs::create_dir_all(target);
        let c_src = CString::new(source).expect("static cstr");
        let c_tgt = CString::new(target).expect("static cstr");
        let c_fs = CString::new(fstype).expect("static cstr");
        let c_data = data.map(|d| CString::new(d).expect("static cstr"));
        let data_ptr = c_data
            .as_ref()
            .map_or(std::ptr::null(), |s| s.as_ptr().cast::<libc::c_void>());
        let rc = unsafe {
            libc::mount(
                c_src.as_ptr(),
                c_tgt.as_ptr(),
                c_fs.as_ptr(),
                flags as libc::c_ulong,
                data_ptr,
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error().unwrap_or(0);
            if raw != libc::EBUSY && raw != libc::EEXIST {
                eprintln!("gran-init: mount {fstype} on {target} skipped: {err}");
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn mount_virtual_filesystems() {}

/// Mount the requested ext2 data block device on `/data`.
///
/// Fails closed on any error other than `EBUSY`/`EEXIST` so guest services
/// never silently boot against an empty volatile initramfs directory when a
/// data disk was explicitly configured.
#[cfg(target_os = "linux")]
pub fn mount_ext2_data_device(dev: &str) -> Result<(), String> {
    use std::ffi::CString;

    fs::create_dir_all(MOUNTED_DATA_DIR).map_err(|e| format!("create {MOUNTED_DATA_DIR}: {e}"))?;
    let c_src = CString::new(dev)
        .map_err(|_| format!("invalid GRAN_DATA_DEV containing NUL byte: {dev:?}"))?;
    let c_tgt = CString::new(MOUNTED_DATA_DIR).expect("static cstr");
    let c_fs = CString::new("ext2").expect("static cstr");
    let rc = unsafe {
        libc::mount(
            c_src.as_ptr(),
            c_tgt.as_ptr(),
            c_fs.as_ptr(),
            0,
            std::ptr::null(),
        )
    };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        let raw = err.raw_os_error().unwrap_or(0);
        if raw != libc::EBUSY && raw != libc::EEXIST {
            return Err(format!(
                "mount ext2 {dev} on {MOUNTED_DATA_DIR} failed: {err}"
            ));
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn mount_ext2_data_device(_dev: &str) -> Result<(), String> {
    let _ = MOUNTED_DATA_DIR;
    Ok(())
}

/// Mount the requested read-only ext2 input block device on `/input` with
/// mandatory `MS_RDONLY`.
///
/// Fails closed on any non-zero `mount(2)` return: QEMU's `-drive readonly=on`
/// alone still permits writes into guest page cache on Asterinas unless
/// `MS_RDONLY` is passed on the guest mount call.
#[cfg(target_os = "linux")]
pub fn mount_ext2_ro_device(dev: &str) -> Result<(), String> {
    use std::ffi::CString;

    fs::create_dir_all(MOUNTED_RO_DIR).map_err(|e| format!("create {MOUNTED_RO_DIR}: {e}"))?;
    let c_src = CString::new(dev)
        .map_err(|_| format!("invalid GRAN_RO_DEV containing NUL byte: {dev:?}"))?;
    let c_tgt = CString::new(MOUNTED_RO_DIR).expect("static cstr");
    let c_fs = CString::new("ext2").expect("static cstr");
    let rc = unsafe {
        libc::mount(
            c_src.as_ptr(),
            c_tgt.as_ptr(),
            c_fs.as_ptr(),
            libc::MS_RDONLY,
            std::ptr::null(),
        )
    };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!(
            "mount read-only ext2 {dev} on {MOUNTED_RO_DIR} failed: {err}"
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn mount_ext2_ro_device(_dev: &str) -> Result<(), String> {
    let _ = MOUNTED_RO_DIR;
    Ok(())
}

/// Check whether both loopback (`127.0.0.1`) and `guest_ip` are already
/// bindable without issuing `SIOCSIF*`/`SIOCADDRT` ioctls.
///
/// Upstream Asterinas v0.19.0 preconfigures `lo` and `eth0` (`10.0.2.15/24`,
/// gateway `10.0.2.2`) in-kernel and reports `uname.sysname == "Linux"` for
/// ABI compatibility, so probing bindability directly skips all 7 unsupported
/// ioctls and eliminates the serial warning while still configuring stock Linux
/// guests whose interfaces start down.
#[cfg(any(target_os = "linux", test))]
pub fn network_interfaces_preconfigured(guest_ip: &str) -> bool {
    TcpListener::bind("127.0.0.1:0").is_ok() && TcpListener::bind(format!("{guest_ip}:0")).is_ok()
}

/// Configure `lo` (`127.0.0.1/8`), `eth0` (`10.0.2.15/24`), and default route
/// (`10.0.2.2`) via Linux `AF_INET` ioctls.
///
/// On Asterinas, `lo` and `eth0` (`10.0.2.15/24`) are already bindable at PID 1
/// startup, so [`network_interfaces_preconfigured`] returns early and skips all
/// 7 `SIOCSIF*`/`SIOCADDRT` ioctls. On Linux guests where `eth0` starts down,
/// the ioctls bring both interfaces and the default route up.
#[cfg(target_os = "linux")]
pub fn configure_network() {
    if network_interfaces_preconfigured(DEFAULT_GUEST_IP) {
        return;
    }

    #[repr(C)]
    struct IfReqFlags {
        ifr_name: [u8; 16],
        ifr_flags: libc::c_short,
        _pad: [u8; 22],
    }

    #[repr(C)]
    struct IfReqAddr {
        ifr_name: [u8; 16],
        ifr_addr: [u8; 16],
        _pad: [u8; 8],
    }

    #[repr(C)]
    struct LinuxRtEntry {
        rt_pad1: libc::c_ulong,
        rt_dst: [u8; 16],
        rt_gateway: [u8; 16],
        rt_genmask: [u8; 16],
        rt_flags: libc::c_ushort,
        rt_pad2: libc::c_short,
        rt_pad3: libc::c_ulong,
        rt_pad4: *mut libc::c_void,
        rt_metric: libc::c_short,
        rt_dev: *mut libc::c_char,
        rt_mtu: libc::c_ulong,
        rt_window: libc::c_ulong,
        rt_irtt: libc::c_ushort,
    }

    #[cfg(target_arch = "x86_64")]
    const _: () = {
        assert!(std::mem::size_of::<IfReqFlags>() == 40);
        assert!(std::mem::size_of::<IfReqAddr>() == 40);
        assert!(std::mem::size_of::<LinuxRtEntry>() == 120);
    };

    const SIOCSIFFLAGS: libc::c_ulong = 0x8914;
    const SIOCSIFADDR: libc::c_ulong = 0x8916;
    const SIOCSIFNETMASK: libc::c_ulong = 0x891c;
    const SIOCADDRT: libc::c_ulong = 0x890b;
    const RTF_UP: libc::c_ushort = 0x0001;
    const RTF_GATEWAY: libc::c_ushort = 0x0002;

    fn copy_ifname(name: &str) -> [u8; 16] {
        let mut buf = [0u8; 16];
        let bytes = name.as_bytes();
        let len = bytes.len().min(15);
        buf[..len].copy_from_slice(&bytes[..len]);
        buf
    }

    fn is_expected_asterinas_errno(raw: i32) -> bool {
        raw == libc::EOPNOTSUPP || raw == libc::ENOSYS || raw == libc::ENOTTY || raw == libc::EEXIST
    }

    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if fd < 0 {
        eprintln!(
            "gran-init: net socket failed: {}",
            std::io::Error::last_os_error()
        );
        return;
    }

    let mut preconfigured_notice = false;

    let mut set_iface = |name: &str, ip: [u8; 4], mask: [u8; 4], extra_flags: libc::c_short| {
        let mut addr_req = IfReqAddr {
            ifr_name: copy_ifname(name),
            ifr_addr: encode_ipv4_sockaddr(ip),
            _pad: [0u8; 8],
        };
        if unsafe { libc::ioctl(fd, SIOCSIFADDR as libc::Ioctl, &mut addr_req) } < 0 {
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error().unwrap_or(0);
            if is_expected_asterinas_errno(raw) {
                preconfigured_notice = true;
            } else {
                eprintln!("gran-init: SIOCSIFADDR {name} failed: {err}");
            }
        }

        let mut mask_req = IfReqAddr {
            ifr_name: copy_ifname(name),
            ifr_addr: encode_ipv4_sockaddr(mask),
            _pad: [0u8; 8],
        };
        if unsafe { libc::ioctl(fd, SIOCSIFNETMASK as libc::Ioctl, &mut mask_req) } < 0 {
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error().unwrap_or(0);
            if is_expected_asterinas_errno(raw) {
                preconfigured_notice = true;
            } else {
                eprintln!("gran-init: SIOCSIFNETMASK {name} failed: {err}");
            }
        }

        let mut flags_req = IfReqFlags {
            ifr_name: copy_ifname(name),
            ifr_flags: (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short | extra_flags,
            _pad: [0u8; 22],
        };
        if unsafe { libc::ioctl(fd, SIOCSIFFLAGS as libc::Ioctl, &mut flags_req) } < 0 {
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error().unwrap_or(0);
            if is_expected_asterinas_errno(raw) {
                preconfigured_notice = true;
            } else {
                eprintln!("gran-init: SIOCSIFFLAGS {name} failed: {err}");
            }
        }
    };

    set_iface(
        "lo",
        [127, 0, 0, 1],
        [255, 0, 0, 0],
        libc::IFF_LOOPBACK as libc::c_short,
    );
    set_iface("eth0", [10, 0, 2, 15], [255, 255, 255, 0], 0);
    let mut rt: LinuxRtEntry = unsafe { std::mem::zeroed() };
    rt.rt_dst = encode_ipv4_sockaddr([0, 0, 0, 0]);
    rt.rt_genmask = encode_ipv4_sockaddr([0, 0, 0, 0]);
    rt.rt_gateway = encode_ipv4_sockaddr([10, 0, 2, 2]);
    rt.rt_flags = RTF_UP | RTF_GATEWAY;
    let mut dev_name = *b"eth0\0";
    rt.rt_dev = dev_name.as_mut_ptr().cast::<libc::c_char>();

    if unsafe { libc::ioctl(fd, SIOCADDRT as libc::Ioctl, &mut rt) } < 0 {
        let err = std::io::Error::last_os_error();
        let raw = err.raw_os_error().unwrap_or(0);
        if is_expected_asterinas_errno(raw) {
            preconfigured_notice = true;
        } else {
            eprintln!("gran-init: SIOCADDRT default via 10.0.2.2 failed: {err}");
        }
    }

    unsafe {
        libc::close(fd);
    }

    if preconfigured_notice {
        eprintln!(
            "gran-init: network ioctl returned EOPNOTSUPP/ENOSYS/ENOTTY/EEXIST (expected on preconfigured Asterinas eth0)"
        );
    }
}

#[cfg(not(target_os = "linux"))]
pub fn configure_network() {}

/// Query kernel identity via `uname(2)`.
pub fn uname_identity() -> KernelIdentity {
    fn c_array_to_string(buf: &[libc::c_char]) -> String {
        let bytes: Vec<u8> = buf
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    unsafe {
        let mut uts: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut uts) == 0 {
            return KernelIdentity {
                sysname: c_array_to_string(&uts.sysname),
                release: c_array_to_string(&uts.release),
                machine: c_array_to_string(&uts.machine),
            };
        }
    }
    KernelIdentity {
        sysname: "unknown".to_string(),
        release: "unknown".to_string(),
        machine: "unknown".to_string(),
    }
}

/// Probe core kernel primitives required by guest services:
/// randomness (`getrandom`), loopback & guest-IP TCP binds, `flock`, and `uname`.
pub fn run_kernel_probe(net_enabled: bool) -> ProbeReport {
    let (getrandom_ok, getrandom_bytes) = probe_random_bytes();
    let bind_loopback_ok = TcpListener::bind("127.0.0.1:0").is_ok();
    let bind_eth0_ok = if net_enabled {
        TcpListener::bind(format!("{DEFAULT_GUEST_IP}:0")).is_ok()
    } else {
        false
    };
    let flock_ok = probe_flock();
    let kernel = uname_identity();

    ProbeReport {
        getrandom_ok,
        getrandom_bytes,
        bind_loopback_ok,
        bind_eth0_ok,
        flock_ok,
        net_enabled,
        kernel,
    }
}

#[cfg(target_os = "linux")]
fn probe_random_bytes() -> (bool, usize) {
    let mut buf = [0u8; 32];
    let rc = unsafe { libc::getrandom(buf.as_mut_ptr().cast::<libc::c_void>(), buf.len(), 0) };
    if rc > 0 {
        let n = usize::try_from(rc).unwrap_or(0);
        let non_zero = buf[..n].iter().any(|&b| b != 0);
        (non_zero, n)
    } else {
        (false, 0)
    }
}

#[cfg(not(target_os = "linux"))]
fn probe_random_bytes() -> (bool, usize) {
    use std::io::Read;
    let mut buf = [0u8; 32];
    match fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut buf)) {
        Ok(()) => (buf.iter().any(|&b| b != 0), buf.len()),
        Err(_) => (false, 0),
    }
}

fn probe_flock() -> bool {
    use std::os::unix::io::AsRawFd;
    use std::sync::atomic::AtomicU64;

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("gran-init-flock-probe-{pid}-{seq}.lock"));
    let Ok(file) = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&path)
    else {
        return false;
    };
    let fd = file.as_raw_fd();
    let lock_rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
    let unlock_rc = unsafe { libc::flock(fd, libc::LOCK_UN) };
    drop(file);
    let _ = fs::remove_file(&path);
    lock_rc == 0 && unlock_rc == 0
}

/// Sync filesystems and power off the guest cleanly. Never returns when running
/// as PID 1 on Linux/Asterinas.
#[cfg(target_os = "linux")]
pub fn power_off() -> ! {
    unsafe {
        libc::sync();
        libc::reboot(libc::LINUX_REBOOT_CMD_POWER_OFF);
    }
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

#[cfg(not(target_os = "linux"))]
pub fn power_off() -> ! {
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_ipv4_sockaddr_with_af_inet_and_network_order_octets() {
        let encoded = encode_ipv4_sockaddr([10, 0, 2, 15]);
        let family = u16::from_ne_bytes([encoded[0], encoded[1]]);
        assert_eq!(family, libc::AF_INET as u16);
        assert_eq!(&encoded[2..4], &[0, 0]);
        assert_eq!(&encoded[4..8], &[10, 0, 2, 15]);
        assert_eq!(&encoded[8..16], &[0; 8]);
    }

    #[test]
    fn parses_proc_status_and_statm_rss() {
        let status = "Name:\tapp\nVmPeak:\t120000 kB\nVmRSS:\t  45128 kB\nThreads:\t4\n";
        assert_eq!(parse_proc_status_vm_rss_kib(status), Some(45_128));
        assert_eq!(parse_proc_status_vm_rss_kib("Name:\tinit\n"), None);

        let statm = "32000 1024 512 100 0 800 0\n";
        assert_eq!(parse_proc_statm_rss_kib(statm, 4096), Some(4096));
    }

    #[test]
    fn ensure_etc_files_creates_expected_hosts_and_resolv() {
        let root = std::env::temp_dir().join(format!("gran-init-etc-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        ensure_etc_files(&root, "10.0.2.2").unwrap();

        let hosts = fs::read_to_string(root.join("etc/hosts")).unwrap();
        assert_eq!(hosts, "127.0.0.1 localhost\n10.0.2.15 gran\n");

        let resolv = fs::read_to_string(root.join("etc/resolv.conf")).unwrap();
        assert_eq!(resolv, "nameserver 10.0.2.2\n");

        // Second call preserves existing files without error.
        fs::write(root.join("etc/hosts"), "custom\n").unwrap();
        ensure_etc_files(&root, DEFAULT_DNS_IP).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("etc/hosts")).unwrap(),
            "custom\n"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn formats_wait_status_for_exit_code_and_signal() {
        assert_eq!(format_wait_status(0), "exit-code:0");
        assert_eq!(format_wait_status(42 << 8), "exit-code:42");
        assert_eq!(format_wait_status(libc::SIGTERM), "signal:15");
    }

    #[test]
    fn network_interfaces_preconfigured_detects_bindable_and_unassigned_ips() {
        assert!(network_interfaces_preconfigured("127.0.0.1"));
        assert!(!network_interfaces_preconfigured("203.0.113.1"));
        assert!(!network_interfaces_preconfigured("not-an-ip"));
    }

    #[test]
    fn kernel_probe_reports_random_loopback_flock_and_uname() {
        let report = run_kernel_probe(true);
        assert!(report.getrandom_ok);
        assert_eq!(report.getrandom_bytes, 32);
        assert!(report.bind_loopback_ok);
        assert!(report.flock_ok);
        assert!(report.net_enabled);
        assert!(!report.kernel.sysname.is_empty());
        assert!(!report.kernel.release.is_empty());
        assert!(!report.kernel.machine.is_empty());

        let offline = run_kernel_probe(false);
        assert!(!offline.net_enabled);
        assert!(!offline.bind_eth0_ok);
    }
}
