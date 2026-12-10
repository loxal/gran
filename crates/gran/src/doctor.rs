// SPDX-FileCopyrightText: Copyright 2026 Alexander Orlov <info@lifub.com>

//! Local host environment readiness checks for building and running GranOS
//! and baseline Linux VM guests.

use std::fs::OpenOptions;
use std::path::Path;
use std::process::Command;

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct CheckItem {
    pub name: String,
    pub available: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub os: String,
    pub arch: String,
    pub checks: Vec<CheckItem>,
}

/// Inspect local QEMU, KVM, vhost-net, vhost-vsock, mke2fs, openssl, optional
/// HTTP load tools, and rustup targets.
pub fn run_doctor() -> DoctorReport {
    let mut checks = vec![
        check_command("qemu-system-x86_64", &["--version"]),
        check_device("/dev/kvm"),
        check_device("/dev/vhost-net"),
        check_device("/dev/vhost-vsock"),
        check_command("mke2fs", &["-V"]),
        check_command("openssl", &["version"]),
        check_optional_load_tool(),
    ];
    checks.extend(check_rustup_targets(&[
        "x86_64-unknown-linux-musl",
        "x86_64-unknown-linux-gnu",
    ]));

    DoctorReport {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        checks,
    }
}

pub fn render_doctor_text(report: &DoctorReport) -> String {
    let mut out = format!("GranOS host readiness ({}/{})\n", report.os, report.arch);
    for item in &report.checks {
        let status = if item.available { "OK  " } else { "MISS" };
        out.push_str(&format!("  [{status}] {:<32} {}\n", item.name, item.detail));
    }
    out
}

fn check_optional_load_tool() -> CheckItem {
    for (bin, args) in [("oha", &["--version"][..]), ("wrk", &["--version"][..])] {
        let item = check_command(bin, args);
        if item.available {
            return CheckItem {
                name: format!("load-tool:{bin} (optional)"),
                available: true,
                detail: item.detail,
            };
        }
    }
    CheckItem {
        name: "load-tool (optional)".to_string(),
        available: false,
        detail: "neither oha nor wrk found (built-in `gran bench` covers HTTP/1.1)".to_string(),
    }
}

fn check_command(bin: &str, args: &[&str]) -> CheckItem {
    match Command::new(bin).args(args).output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stdout
                .lines()
                .chain(stderr.lines())
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("present")
                .to_string();
            CheckItem {
                name: bin.to_string(),
                available: out.status.success(),
                detail: first,
            }
        }
        Err(err) => CheckItem {
            name: bin.to_string(),
            available: false,
            detail: err.to_string(),
        },
    }
}

fn check_device(path: &str) -> CheckItem {
    let p = Path::new(path);
    if !p.exists() {
        return CheckItem {
            name: path.to_string(),
            available: false,
            detail: "device node not present".to_string(),
        };
    }
    match OpenOptions::new().read(true).write(true).open(p) {
        Ok(_) => CheckItem {
            name: path.to_string(),
            available: true,
            detail: "present and read/write accessible".to_string(),
        },
        Err(err) => CheckItem {
            name: path.to_string(),
            available: false,
            detail: format!("present but inaccessible: {err}"),
        },
    }
}

fn check_rustup_targets(required: &[&str]) -> Vec<CheckItem> {
    let installed = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(|l| l.trim().to_string())
                .collect::<Vec<_>>()
        });

    required
        .iter()
        .map(|target| match &installed {
            Some(list) => {
                let present = list.iter().any(|t| t == target);
                CheckItem {
                    name: format!("rustup:{target}"),
                    available: present,
                    detail: if present {
                        "installed".to_string()
                    } else {
                        format!("not installed (run: rustup target add {target})")
                    },
                }
            }
            None => CheckItem {
                name: format!("rustup:{target}"),
                available: false,
                detail: "rustup not available".to_string(),
            },
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_doctor_report_cleanly() {
        let report = DoctorReport {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            checks: vec![
                CheckItem {
                    name: "/dev/kvm".to_string(),
                    available: true,
                    detail: "present and read/write accessible".to_string(),
                },
                CheckItem {
                    name: "mke2fs".to_string(),
                    available: false,
                    detail: "not found".to_string(),
                },
            ],
        };
        let rendered = render_doctor_text(&report);
        assert!(rendered.contains("linux/x86_64"));
        assert!(rendered.contains("[OK  ] /dev/kvm"));
        assert!(rendered.contains("[MISS] mke2fs"));
    }

    #[test]
    fn run_doctor_includes_vhost_vsock_next_to_kvm_and_vhost_net() {
        let report = run_doctor();
        let names: Vec<&str> = report.checks.iter().map(|c| c.name.as_str()).collect();
        let kvm_idx = names.iter().position(|&n| n == "/dev/kvm").unwrap();
        let net_idx = names.iter().position(|&n| n == "/dev/vhost-net").unwrap();
        let vsock_idx = names.iter().position(|&n| n == "/dev/vhost-vsock").unwrap();
        assert_eq!(net_idx, kvm_idx + 1);
        assert_eq!(vsock_idx, net_idx + 1);
    }
}
