// SPDX-FileCopyrightText: Copyright 2026 Alexander Orlov <info@lifub.com>

//! Guest execution modes, process specification parsing, environment assembly,
//! and structured serial-console marker formatting for `gran-init`.

use std::collections::BTreeMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

pub const GUEST_CA_BUNDLE_PATH: &str = "/etc/ssl/certs/ca-certificates.crt";
pub const DEFAULT_APP_BIN_PATH: &str = "/bin/app";
pub const DEFAULT_PROXY_BIN_PATH: &str = "/bin/proxy";
pub const DEFAULT_GUEST_IP: &str = "10.0.2.15";
pub const DEFAULT_DNS_IP: &str = "10.0.2.3";
pub const DEFAULT_DATA_DIR: &str = "/tmp/gran-data";
pub const MOUNTED_DATA_DIR: &str = "/data";
pub const MOUNTED_RO_DIR: &str = "/input";
pub const DEFAULT_READY_TIMEOUT_SECS: u64 = 60;

/// Operating mode selected by `--mode` or `GRAN_MODE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Probe,
    Service,
    Exec,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Probe => "probe",
            Self::Service => "service",
            Self::Exec => "exec",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "probe" => Ok(Self::Probe),
            "service" => Ok(Self::Service),
            "exec" => Ok(Self::Exec),
            other => Err(format!(
                "unsupported GRAN_MODE {other:?}; expected one of: probe, service, exec"
            )),
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Cleartext HTTP/1.1 readiness probe parsed from `GRAN_READY_URL` or `GRAN_PROXY_READY_URL`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyProbe {
    pub addr: SocketAddr,
    pub host: String,
    pub path: String,
    pub raw_url: String,
}

/// Parse an in-guest cleartext HTTP readiness URL such as
/// `http://10.0.2.15:8080/health`, `http://localhost:3000/ready`, or `127.0.0.1:8080`.
pub fn parse_ready_url(raw: &str) -> Result<ReadyProbe, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("readiness URL cannot be empty".to_string());
    }
    if trimmed.starts_with("https://") {
        return Err(format!(
            "in-guest readiness URL {trimmed:?} must use cleartext http:// (gran-init stays TLS-free)"
        ));
    }
    let without_scheme = trimmed.strip_prefix("http://").unwrap_or(trimmed);
    let (authority, path) = match without_scheme.find('/') {
        Some(idx) => (&without_scheme[..idx], &without_scheme[idx..]),
        None => (without_scheme, "/health"),
    };
    if authority.is_empty() {
        return Err(format!("missing host:port in readiness URL {trimmed:?}"));
    }
    if path
        .chars()
        .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return Err(format!(
            "readiness URL path cannot contain control characters or whitespace: {trimmed:?}"
        ));
    }

    let (host_part, port_part) = if let Some(rest) = authority.strip_prefix('[') {
        let (addr_s, after) = rest
            .split_once("]:")
            .ok_or_else(|| format!("invalid bracketed IPv6 host:port in {trimmed:?}"))?;
        (addr_s, after)
    } else {
        authority
            .rsplit_once(':')
            .ok_or_else(|| format!("missing :port in readiness URL {trimmed:?}"))?
    };

    let port = port_part
        .parse::<u16>()
        .map_err(|e| format!("invalid port {port_part:?} in readiness URL {trimmed:?}: {e}"))?;
    if port == 0 {
        return Err(format!("port cannot be 0 in readiness URL {trimmed:?}"));
    }

    let ip: IpAddr = if host_part.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        host_part.parse::<IpAddr>().map_err(|e| {
            format!("readiness URL host {host_part:?} must be an IP or localhost: {e}")
        })?
    };

    let normalized_path = if path.is_empty() {
        "/health".to_string()
    } else {
        path.to_string()
    };

    let host_header = if ip.is_ipv6() {
        format!("[{host_part}]")
    } else {
        host_part.to_string()
    };

    Ok(ReadyProbe {
        addr: SocketAddr::new(ip, port),
        host: host_header,
        path: normalized_path,
        raw_url: trimmed.to_string(),
    })
}

/// Process launch specification for a primary application or companion proxy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSpec {
    pub name: &'static str,
    pub exec: String,
    pub args: Vec<String>,
    pub workdir: Option<String>,
    pub env: BTreeMap<String, String>,
    pub ready_url: Option<ReadyProbe>,
}

/// How the optional secondary proxy/companion process is configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyConfig {
    /// Explicitly disabled (`GRAN_PROXY_EXEC=none|off|false|0`).
    Disabled,
    /// Auto-launch `/bin/proxy` if that binary exists in the initramfs.
    AutoIfPresent(ProcessSpec),
    /// Explicitly requested via `GRAN_PROXY_EXEC=<path>` (must exist).
    Explicit(ProcessSpec),
}

/// Runtime options resolved from argv, environment variables, and `/proc/cmdline`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitOptions {
    pub mode: Mode,
    pub net_enabled: bool,
    pub data_dev: Option<String>,
    pub ro_dev: Option<String>,
    pub data_dir: String,
    pub nameserver: String,
    pub exit_after_ready: bool,
    pub self_check: bool,
    pub report_rss: bool,
    pub ready_timeout_secs: u64,
    pub app: ProcessSpec,
    pub proxy: ProxyConfig,
}

impl InitOptions {
    /// Resolve options using precedence: CLI `--mode` > process env >
    /// kernel cmdline `KEY=VALUE` tokens > defaults.
    pub fn resolve(
        args: &[String],
        env: &BTreeMap<String, String>,
        cmdline: &str,
    ) -> Result<Self, String> {
        let cmdline_map = parse_cmdline_kv(cmdline);
        let lookup = |key: &str| -> Option<String> {
            env.get(key)
                .filter(|v| !v.trim().is_empty())
                .cloned()
                .or_else(|| {
                    cmdline_map
                        .get(key)
                        .filter(|v| !v.trim().is_empty())
                        .cloned()
                })
        };

        let mode_raw = parse_mode_arg(args)?
            .or_else(|| lookup("GRAN_MODE"))
            .unwrap_or_else(|| "service".to_string());
        let mode = Mode::parse(&mode_raw)?;

        let net_enabled = !matches!(
            lookup("GRAN_NET")
                .map(|v| v.trim().to_ascii_lowercase())
                .as_deref(),
            Some("none" | "off" | "disabled" | "false" | "0")
        );

        let data_dev = lookup("GRAN_DATA_DEV");
        let ro_dev = lookup("GRAN_RO_DEV");
        if data_dev.is_some() && ro_dev.is_some() {
            return Err(
                "GRAN_DATA_DEV and GRAN_RO_DEV cannot both be set: both map to /dev/vda until dual-disk (/dev/vda + /dev/vdb) enumeration is verified"
                    .to_string(),
            );
        }
        let data_dir = lookup("GRAN_DATA_DIR").unwrap_or_else(|| {
            if data_dev.is_some() {
                MOUNTED_DATA_DIR.to_string()
            } else {
                DEFAULT_DATA_DIR.to_string()
            }
        });

        let exit_after_ready = parse_bool_flag(lookup("GRAN_EXIT_AFTER_READY").as_deref());
        let self_check = parse_bool_flag(lookup("GRAN_SELF_CHECK").as_deref());
        let report_rss = parse_bool_flag(lookup("GRAN_REPORT_RSS").as_deref());
        let nameserver = lookup("GRAN_NAMESERVER").unwrap_or_else(|| DEFAULT_DNS_IP.to_string());
        let ready_timeout_secs = match lookup("GRAN_READY_TIMEOUT_SECS") {
            Some(raw) => {
                let secs = raw
                    .trim()
                    .parse::<u64>()
                    .map_err(|e| format!("invalid GRAN_READY_TIMEOUT_SECS {raw:?}: {e}"))?;
                if secs == 0 {
                    return Err("GRAN_READY_TIMEOUT_SECS must be at least 1".to_string());
                }
                secs
            }
            None => DEFAULT_READY_TIMEOUT_SECS,
        };

        let app_exec = lookup("GRAN_EXEC").unwrap_or_else(|| DEFAULT_APP_BIN_PATH.to_string());
        let app_args = match lookup("GRAN_ARGS") {
            Some(raw) => split_args(&raw)?,
            None => Vec::new(),
        };
        let app_workdir = lookup("GRAN_WORKDIR");
        let app_ready_url = match lookup("GRAN_READY_URL") {
            Some(raw) => Some(parse_ready_url(&raw)?),
            None => None,
        };
        let app_env = collect_child_env("GRAN_ENV", "GRAN_ENV_", env, &cmdline_map)?;

        let app = ProcessSpec {
            name: "app",
            exec: app_exec,
            args: app_args,
            workdir: app_workdir,
            env: app_env,
            ready_url: app_ready_url,
        };

        let proxy_args = match lookup("GRAN_PROXY_ARGS") {
            Some(raw) => split_args(&raw)?,
            None => Vec::new(),
        };
        let proxy_workdir = lookup("GRAN_PROXY_WORKDIR");
        let proxy_ready_url = match lookup("GRAN_PROXY_READY_URL") {
            Some(raw) => Some(parse_ready_url(&raw)?),
            None => None,
        };
        let proxy_env = collect_child_env("GRAN_PROXY_ENV", "GRAN_PROXY_ENV_", env, &cmdline_map)?;

        let proxy = match lookup("GRAN_PROXY_EXEC") {
            Some(raw)
                if matches!(
                    raw.trim().to_ascii_lowercase().as_str(),
                    "none" | "off" | "disabled" | "false" | "0"
                ) =>
            {
                ProxyConfig::Disabled
            }
            Some(exec) => ProxyConfig::Explicit(ProcessSpec {
                name: "proxy",
                exec,
                args: proxy_args,
                workdir: proxy_workdir,
                env: proxy_env,
                ready_url: proxy_ready_url,
            }),
            None => ProxyConfig::AutoIfPresent(ProcessSpec {
                name: "proxy",
                exec: DEFAULT_PROXY_BIN_PATH.to_string(),
                args: proxy_args,
                workdir: proxy_workdir,
                env: proxy_env,
                ready_url: proxy_ready_url,
            }),
        };

        Ok(Self {
            mode,
            net_enabled,
            data_dev,
            ro_dev,
            data_dir,
            nameserver,
            exit_after_ready,
            self_check,
            report_rss,
            ready_timeout_secs,
            app,
            proxy,
        })
    }
}

fn collect_child_env(
    list_key: &str,
    prefix: &str,
    env: &BTreeMap<String, String>,
    cmdline_map: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    let mut resolved = BTreeMap::new();

    // 1. Cmdline list (`GRAN_ENV=K1=V1,K2=V2`).
    if let Some(raw) = cmdline_map.get(list_key).filter(|v| !v.trim().is_empty()) {
        for (k, v) in parse_env_pairs(raw)? {
            resolved.insert(k, v);
        }
    }
    // 2. Cmdline prefixed keys (`GRAN_ENV_RUST_LOG=warn`).
    for (k, v) in cmdline_map {
        if let Some(target) = k.strip_prefix(prefix)
            && !target.is_empty()
        {
            resolved.insert(target.to_string(), v.clone());
        }
    }
    // 3. Process env list overrides cmdline.
    if let Some(raw) = env.get(list_key).filter(|v| !v.trim().is_empty()) {
        for (k, v) in parse_env_pairs(raw)? {
            resolved.insert(k, v);
        }
    }
    // 4. Process env prefixed keys override everything else.
    for (k, v) in env {
        if let Some(target) = k.strip_prefix(prefix)
            && !target.is_empty()
        {
            resolved.insert(target.to_string(), v.clone());
        }
    }

    Ok(resolved)
}

fn parse_mode_arg(args: &[String]) -> Result<Option<String>, String> {
    let mut i = 1;
    while i < args.len() {
        let arg = &args[i];
        if let Some(value) = arg.strip_prefix("--mode=") {
            return Ok(Some(value.to_string()));
        }
        if arg == "--mode" {
            let value = args
                .get(i + 1)
                .ok_or_else(|| "--mode requires a value (probe|service|exec)".to_string())?;
            return Ok(Some(value.clone()));
        }
        i += 1;
    }
    Ok(None)
}

/// Parse `GRAN_*` `KEY=VALUE` tokens from `/proc/cmdline`, respecting single
/// and double quotes so values containing spaces stay intact.
pub fn parse_cmdline_kv(cmdline: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;

    for ch in cmdline.chars() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
            }
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
            }
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }

    for token in tokens {
        if let Some((key, value)) = token.split_once('=')
            && key.starts_with("GRAN_")
        {
            map.insert(key.to_string(), value.to_string());
        }
    }
    map
}

/// Split an argument string into argv tokens with basic shell quoting support.
pub fn split_args(raw: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    if let Some(&next) = chars.peek()
                        && matches!(next, '"' | '\\')
                    {
                        current.push(chars.next().unwrap());
                    } else {
                        current.push(ch);
                    }
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                    in_token = true;
                } else if ch == '\\' {
                    in_token = true;
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        return Err(format!("dangling escape in argument string {raw:?}"));
                    }
                } else if ch.is_whitespace() {
                    if in_token {
                        args.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                } else {
                    in_token = true;
                    current.push(ch);
                }
            }
            Some(_) => unreachable!(),
        }
    }
    if quote.is_some() {
        return Err(format!("unterminated quote in argument string {raw:?}"));
    }
    if in_token {
        args.push(current);
    }
    Ok(args)
}

/// Parse comma- or newline-separated `KEY=VALUE` pairs (supporting `\,` escapes).
pub fn parse_env_pairs(raw: &str) -> Result<Vec<(String, String)>, String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&',') {
            current.push(chars.next().unwrap());
        } else if ch == ',' || ch == '\n' {
            if !current.trim().is_empty() {
                items.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
        } else {
            current.push(ch);
        }
    }
    if !current.trim().is_empty() {
        items.push(current);
    }

    let mut pairs = Vec::with_capacity(items.len());
    for item in items {
        let (k, v) = item
            .split_once('=')
            .ok_or_else(|| format!("invalid env entry {item:?}; expected KEY=VALUE"))?;
        let key = k.trim();
        if key.is_empty() {
            return Err(format!("empty env key in {item:?}"));
        }
        pairs.push((key.to_string(), v.to_string()));
    }
    Ok(pairs)
}

pub fn parse_bool_flag(raw: Option<&str>) -> bool {
    matches!(
        raw.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

/// Kernel identity captured via `uname(2)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelIdentity {
    pub sysname: String,
    pub release: String,
    pub machine: String,
}

impl KernelIdentity {
    pub fn compact(&self) -> String {
        format!("{}:{}", self.sysname, self.release)
    }
}

/// Capability probe results emitted in `probe` mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    pub getrandom_ok: bool,
    pub getrandom_bytes: usize,
    pub bind_loopback_ok: bool,
    pub bind_eth0_ok: bool,
    pub flock_ok: bool,
    pub net_enabled: bool,
    pub kernel: KernelIdentity,
}

impl ProbeReport {
    pub fn to_marker_line(&self) -> String {
        format!(
            "GRAN_PROBE {{\"getrandom_ok\":{},\"getrandom_bytes\":{},\"bind_loopback_ok\":{},\"bind_eth0_ok\":{},\"flock_ok\":{},\"net_enabled\":{},\"sysname\":\"{}\",\"release\":\"{}\",\"machine\":\"{}\"}}",
            self.getrandom_ok,
            self.getrandom_bytes,
            self.bind_loopback_ok,
            self.bind_eth0_ok,
            self.flock_ok,
            self.net_enabled,
            escape_json_str(&self.kernel.sysname),
            escape_json_str(&self.kernel.release),
            escape_json_str(&self.kernel.machine),
        )
    }
}

pub fn format_ready_line(
    mode: Mode,
    boot_ms: u128,
    kernel: &KernelIdentity,
    extra_fields: &[(&str, &str)],
) -> String {
    let mut parts = vec!["GRAN_READY".to_string(), format!("mode={}", mode.as_str())];
    for (key, value) in extra_fields {
        parts.push(format!("{key}={value}"));
    }
    parts.push(format!("boot_ms={boot_ms}"));
    parts.push(format!("kernel={}", kernel.compact()));
    parts.join(" ")
}

pub fn format_child_exited_line(name: &str, status: &str) -> String {
    format!("GRAN_CHILD_EXITED name={name} status={status}")
}

pub fn format_exit_line(name: &str, status: &str) -> String {
    format!("GRAN_EXIT name={name} status={status}")
}

/// Format an RSS report line for `init` and any supervised children.
pub fn format_rss_line(entries: &[(&str, Option<u64>)]) -> String {
    let mut parts = Vec::with_capacity(entries.len() + 2);
    parts.push("GRAN_RSS".to_string());
    let mut total: u64 = 0;
    let mut any_known = false;
    for (name, kib) in entries {
        match kib {
            Some(v) => {
                total = total.saturating_add(*v);
                any_known = true;
                parts.push(format!("{name}_kib={v}"));
            }
            None => {
                parts.push(format!("{name}_kib=unknown"));
            }
        }
    }
    if any_known {
        parts.push(format!("total_kib={total}"));
    } else {
        parts.push("total_kib=unknown".to_string());
    }
    parts.join(" ")
}

/// Escape characters that are not legal unescaped inside a JSON string.
pub fn escape_json_str(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_mode_precedence_cli_env_cmdline_default() {
        let env = BTreeMap::from([("GRAN_MODE".to_string(), "exec".to_string())]);
        let cmdline = "console=ttyS0 GRAN_MODE=probe GRAN_EXIT_AFTER_READY=1 GRAN_REPORT_RSS=1";

        // CLI wins over env and cmdline.
        let opts = InitOptions::resolve(
            &[
                "/init".to_string(),
                "--mode".to_string(),
                "service".to_string(),
            ],
            &env,
            cmdline,
        )
        .unwrap();
        assert_eq!(opts.mode, Mode::Service);
        assert!(opts.exit_after_ready);
        assert!(opts.report_rss);
        assert!(!opts.self_check);

        // Env wins over cmdline.
        let opts = InitOptions::resolve(&["/init".to_string()], &env, cmdline).unwrap();
        assert_eq!(opts.mode, Mode::Exec);

        // Cmdline wins over default.
        let opts = InitOptions::resolve(&["/init".to_string()], &BTreeMap::new(), cmdline).unwrap();
        assert_eq!(opts.mode, Mode::Probe);

        // Default is service.
        let opts = InitOptions::resolve(&["/init".to_string()], &BTreeMap::new(), "").unwrap();
        assert_eq!(opts.mode, Mode::Service);
        assert_eq!(opts.data_dir, DEFAULT_DATA_DIR);
        assert!(opts.net_enabled);
        assert_eq!(opts.app.exec, DEFAULT_APP_BIN_PATH);
    }

    #[test]
    fn resolves_service_and_proxy_specs_from_cmdline_and_env() {
        let cmdline = concat!(
            "console=ttyS0 ",
            "GRAN_EXEC=/bin/server ",
            "GRAN_ARGS=\"--bind 127.0.0.1:8080 --workers 1\" ",
            "GRAN_WORKDIR=/srv/www ",
            "GRAN_READY_URL=http://127.0.0.1:8080/health ",
            "GRAN_ENV=RUST_LOG=warn,PORT=8080 ",
            "GRAN_ENV_APP_MODE=fast ",
            "GRAN_PROXY_EXEC=/bin/edge ",
            "GRAN_PROXY_ARGS=\"/etc/proxy.toml\" ",
            "GRAN_PROXY_READY_URL=http://10.0.2.15:8080/health ",
            "GRAN_PROXY_ENV_LOG_LEVEL=warn"
        );
        let env = BTreeMap::from([("GRAN_ENV_RUST_LOG".to_string(), "error".to_string())]);

        let opts = InitOptions::resolve(&["/init".to_string()], &env, cmdline).unwrap();
        assert_eq!(opts.app.exec, "/bin/server");
        assert_eq!(
            opts.app.args,
            vec!["--bind", "127.0.0.1:8080", "--workers", "1"]
        );
        assert_eq!(opts.app.workdir.as_deref(), Some("/srv/www"));
        assert_eq!(
            opts.app.ready_url.as_ref().map(|r| r.addr.to_string()),
            Some("127.0.0.1:8080".to_string())
        );
        assert_eq!(
            opts.app.env.get("RUST_LOG").map(String::as_str),
            Some("error")
        );
        assert_eq!(opts.app.env.get("PORT").map(String::as_str), Some("8080"));
        assert_eq!(
            opts.app.env.get("APP_MODE").map(String::as_str),
            Some("fast")
        );

        let ProxyConfig::Explicit(proxy) = opts.proxy else {
            panic!("expected Explicit proxy");
        };
        assert_eq!(proxy.exec, "/bin/edge");
        assert_eq!(proxy.args, vec!["/etc/proxy.toml"]);
        assert_eq!(
            proxy.ready_url.as_ref().map(|r| r.addr.to_string()),
            Some("10.0.2.15:8080".to_string())
        );
        assert_eq!(proxy.env.get("LOG_LEVEL").map(String::as_str), Some("warn"));
    }

    #[test]
    fn parses_ready_url_and_rejects_https_or_invalid() {
        let p1 = parse_ready_url("http://10.0.2.15:8080/ready").unwrap();
        assert_eq!(p1.addr, "10.0.2.15:8080".parse().unwrap());
        assert_eq!(p1.host, "10.0.2.15");
        assert_eq!(p1.path, "/ready");

        let p2 = parse_ready_url("http://localhost:3000").unwrap();
        assert_eq!(p2.addr, "127.0.0.1:3000".parse().unwrap());
        assert_eq!(p2.host, "localhost");
        assert_eq!(p2.path, "/health");

        let p3 = parse_ready_url("127.0.0.1:9000/").unwrap();
        assert_eq!(p3.path, "/");

        let p4 = parse_ready_url("http://[::1]:8080/health").unwrap();
        assert_eq!(p4.addr, "[::1]:8080".parse().unwrap());
        assert_eq!(p4.host, "[::1]");
        assert_eq!(p4.path, "/health");

        assert!(parse_ready_url("https://10.0.2.15:8443/health").is_err());
        assert!(parse_ready_url("http://10.0.2.15/health").is_err());
        assert!(parse_ready_url("http://10.0.2.15:0/health").is_err());
        assert!(parse_ready_url("http://127.0.0.1:8080/health extra").is_err());
        assert!(parse_ready_url("http://127.0.0.1:8080/health\r\nX: 1").is_err());
        assert!(parse_ready_url("").is_err());
    }

    #[test]
    fn rejects_invalid_or_zero_ready_timeout_secs() {
        let valid = InitOptions::resolve(
            &["/init".to_string()],
            &BTreeMap::new(),
            "GRAN_READY_TIMEOUT_SECS=15",
        )
        .unwrap();
        assert_eq!(valid.ready_timeout_secs, 15);

        assert!(
            InitOptions::resolve(
                &["/init".to_string()],
                &BTreeMap::new(),
                "GRAN_READY_TIMEOUT_SECS=0",
            )
            .is_err()
        );
        assert!(
            InitOptions::resolve(
                &["/init".to_string()],
                &BTreeMap::new(),
                "GRAN_READY_TIMEOUT_SECS=bogus",
            )
            .is_err()
        );
    }

    #[test]
    fn resolves_data_dev_net_none_and_proxy_disabled() {
        let cmdline = "GRAN_DATA_DEV=/dev/vda GRAN_NET=none GRAN_PROXY_EXEC=off";
        let opts = InitOptions::resolve(&["/init".to_string()], &BTreeMap::new(), cmdline).unwrap();
        assert_eq!(opts.data_dev.as_deref(), Some("/dev/vda"));
        assert!(opts.ro_dev.is_none());
        assert_eq!(opts.data_dir, MOUNTED_DATA_DIR);
        assert!(!opts.net_enabled);
        assert_eq!(opts.proxy, ProxyConfig::Disabled);
    }

    #[test]
    fn resolves_ro_dev_and_rejects_simultaneous_data_and_ro_dev() {
        let cmdline = "GRAN_RO_DEV=/dev/vda GRAN_NET=none GRAN_MODE=exec";
        let opts = InitOptions::resolve(&["/init".to_string()], &BTreeMap::new(), cmdline).unwrap();
        assert!(opts.data_dev.is_none());
        assert_eq!(opts.ro_dev.as_deref(), Some("/dev/vda"));
        assert_eq!(opts.data_dir, DEFAULT_DATA_DIR);

        let err = InitOptions::resolve(
            &["/init".to_string()],
            &BTreeMap::new(),
            "GRAN_DATA_DEV=/dev/vda GRAN_RO_DEV=/dev/vdb",
        )
        .unwrap_err();
        assert!(err.contains("GRAN_DATA_DEV"));
        assert!(err.contains("GRAN_RO_DEV"));

        // Env GRAN_RO_DEV combined with cmdline GRAN_DATA_DEV also fails fast.
        let env = BTreeMap::from([("GRAN_RO_DEV".to_string(), "/dev/vda".to_string())]);
        assert!(
            InitOptions::resolve(&["/init".to_string()], &env, "GRAN_DATA_DEV=/dev/vda").is_err()
        );
    }

    #[test]
    fn split_args_and_env_pairs_handle_quotes_and_escapes() {
        let args = split_args("--flag 'hello world' \"a\\\"b\" plain\\ arg").unwrap();
        assert_eq!(args, vec!["--flag", "hello world", "a\"b", "plain arg"]);
        assert!(split_args("--bad 'unterminated").is_err());

        let pairs = parse_env_pairs("A=1,B=x\\,y,C=two=three").unwrap();
        assert_eq!(
            pairs,
            vec![
                ("A".to_string(), "1".to_string()),
                ("B".to_string(), "x,y".to_string()),
                ("C".to_string(), "two=three".to_string()),
            ]
        );
        assert!(parse_env_pairs("MISSING_EQ").is_err());
    }

    #[test]
    fn formats_ready_probe_and_rss_markers() {
        let kernel = KernelIdentity {
            sysname: "Asterinas".to_string(),
            release: "0.19.0".to_string(),
            machine: "x86_64".to_string(),
        };
        assert_eq!(
            format_ready_line(
                Mode::Service,
                258,
                &kernel,
                &[
                    ("app", "/bin/app"),
                    ("ready", "http://10.0.2.15:8080/health")
                ],
            ),
            "GRAN_READY mode=service app=/bin/app ready=http://10.0.2.15:8080/health boot_ms=258 kernel=Asterinas:0.19.0"
        );
        let probe = ProbeReport {
            getrandom_ok: true,
            getrandom_bytes: 32,
            bind_loopback_ok: true,
            bind_eth0_ok: true,
            flock_ok: true,
            net_enabled: true,
            kernel,
        };
        let line = probe.to_marker_line();
        assert!(line.starts_with("GRAN_PROBE {"));
        assert!(line.contains("\"sysname\":\"Asterinas\""));
        assert!(line.contains("\"net_enabled\":true"));

        let rss = format_rss_line(&[
            ("init", Some(1024)),
            ("app", Some(28672)),
            ("proxy", Some(8192)),
        ]);
        assert_eq!(
            rss,
            "GRAN_RSS init_kib=1024 app_kib=28672 proxy_kib=8192 total_kib=37888"
        );
    }
}
