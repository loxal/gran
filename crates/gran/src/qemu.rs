// SPDX-FileCopyrightText: Copyright 2026 Alexander Orlov <info@lifub.com>

//! QEMU `qemu-system-x86_64` argument builder for GranOS (Asterinas PVH) and
//! baseline Linux bzImage guests.

use std::path::PathBuf;

/// Exact virtio-net-pci feature flags required by Asterinas when running with
/// offloads disabled (and reused on the Linux parity baseline for apples-to-apples
/// comparisons).
pub const ASTERINAS_VIRTIO_NET_OFFLOADS_OFF: &str = "disable-legacy=on,disable-modern=off,csum=off,ctrl_guest_offloads=off,ctrl_mac_addr=off,ctrl_rx_extra=off,ctrl_rx=off,ctrl_vlan=off,ctrl_vq=off,event_idx=off,guest_announce=off,guest_csum=off,guest_ecn=off,guest_tso4=off,guest_tso6=off,guest_ufo=off,guest_uso4=off,guest_uso6=off,host_ecn=off,host_tso4=off,host_tso6=off,host_ufo=off,host_uso=off,indirect_desc=off,mrg_rxbuf=off,queue_reset=off";

/// Minimal modern virtio-net-pci flags leaving host/guest offloads enabled
/// (realistic Linux VM baseline).
pub const MODERN_VIRTIO_NET_OFFLOADS_ON: &str = "disable-legacy=on,disable-modern=off";

/// Minimum safe guest RAM for GranOS (Asterinas PVH): at 256 MiB,
/// `max-ram-below-4g=128M` places `XEN_ELFNOTE_PHYS32_ENTRY` (`0x08001238`)
/// above low RAM and crashes KVM during boot.
pub const GRAN_PVH_MIN_MEMORY_MIB: u32 = 512;

/// Stripped `q35` machine properties verified panic-free on KVM: disables
/// unused ICH9 SATA, SMBus, HPET, graphics, USB, VMware port, and guest-core
/// dumps to cut cold boot by ~48 ms and host QEMU RSS by ~14.0-14.2 MiB.
pub const Q35_STRIPPED_FLAGS: &str =
    "sata=off,smbus=off,hpet=off,graphics=off,usb=off,vmport=off,dump-guest-core=off";

/// Minimum valid guest `AF_VSOCK` context ID (`0=hypervisor`, `1=local`,
/// `2=host`, and `u32::MAX=VMADDR_CID_ANY` are reserved).
pub const MIN_GUEST_VSOCK_CID: u32 = 3;

/// Right-sized default guest RAM in MiB for each guest mode:
/// - `probe` / `exec`: `512 MiB` (`max-ram-below-4g=256M`, ~162 MiB idle QEMU RSS)
/// - `service`: `1024 MiB` (`max-ram-below-4g=512M`, avoids 512 MiB post-load pressure)
pub fn default_memory_mib_for_mode(mode: &str) -> u32 {
    match mode {
        "probe" | "exec" => 512,
        _ => 1024,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelKind {
    GranPvh,
    LinuxBzImage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accel {
    Kvm,
    Tcg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Machine {
    Q35,
    Microvm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offloads {
    Off,
    On,
}

/// TCP host-to-guest port forward for QEMU user-mode (SLIRP) networking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortForward {
    pub host_port: u16,
    pub guest_port: u16,
}

impl PortForward {
    /// Parse a `HOST_PORT:GUEST_PORT` mapping (for example `18080:8080`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        let (h, g) = raw.trim().split_once(':').ok_or_else(|| {
            format!("invalid port forward {raw:?}; expected HOST_PORT:GUEST_PORT")
        })?;
        let host_port = h
            .trim()
            .parse::<u16>()
            .map_err(|e| format!("invalid host port {h:?} in {raw:?}: {e}"))?;
        let guest_port = g
            .trim()
            .parse::<u16>()
            .map_err(|e| format!("invalid guest port {g:?} in {raw:?}: {e}"))?;
        if host_port == 0 || guest_port == 0 {
            return Err(format!(
                "invalid port forward {raw:?}; ports must be non-zero"
            ));
        }
        Ok(Self {
            host_port,
            guest_port,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetConfig {
    None,
    Tap {
        ifname: String,
        vhost: bool,
        offloads: Offloads,
    },
    User {
        hostfwds: Vec<PortForward>,
        offloads: Offloads,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuSpec {
    pub qemu_bin: String,
    pub kernel_kind: KernelKind,
    pub kernel_path: PathBuf,
    pub initrd_path: PathBuf,
    pub accel: Accel,
    pub cpu: Option<String>,
    pub machine: Machine,
    pub cpus: u8,
    pub memory_mib: u32,
    pub net: NetConfig,
    pub vsock_cid: Option<u32>,
    pub data_disk: Option<PathBuf>,
    pub ro_disk: Option<PathBuf>,
    pub mode: String,
    pub exit_after_ready: bool,
    pub self_check: bool,
    pub report_rss: bool,
    pub extra_cmdline: Vec<String>,
}

impl QemuSpec {
    /// Validate invariants that are known to fail hard at QEMU boot.
    pub fn validate(&self) -> Result<(), String> {
        if self.cpus == 0 {
            return Err("cpus must be at least 1".to_string());
        }
        if self.memory_mib == 0 {
            return Err("memory_mib must be at least 1".to_string());
        }
        if self.kernel_kind == KernelKind::GranPvh && self.memory_mib < GRAN_PVH_MIN_MEMORY_MIB {
            return Err(format!(
                "GranOS PVH requires at least {GRAN_PVH_MIN_MEMORY_MIB} MiB RAM (got {} MiB): Asterinas XEN_ELFNOTE_PHYS32_ENTRY (0x08001238) faults when max-ram-below-4g <= 128M",
                self.memory_mib
            ));
        }
        if let Some(cid) = self.vsock_cid {
            if cid < MIN_GUEST_VSOCK_CID || cid == u32::MAX {
                return Err(format!(
                    "invalid --vsock-cid {cid}: guest CID must satisfy 3 <= CID < {} (0, 1, 2, and VMADDR_CID_ANY are reserved)",
                    u32::MAX
                ));
            }
            if self.machine == Machine::Microvm {
                return Err(
                    "--vsock-cid cannot be combined with --machine microvm (virtio-mmio vsock is unverified; use --machine q35)"
                        .to_string(),
                );
            }
        }
        if self.data_disk.is_some() && self.ro_disk.is_some() {
            return Err(
                "--ro-disk and --data-disk cannot be combined: single-block-device assignment maps deterministically to /dev/vda until dual-disk (/dev/vda + /dev/vdb) enumeration is verified"
                    .to_string(),
            );
        }
        Ok(())
    }

    /// Build the exact `qemu-system-x86_64` argv (excluding argv[0]).
    pub fn build_args(&self) -> Vec<String> {
        let mut args = Vec::new();

        // Machine & accelerator.
        // On q35 with <= 2048 MiB RAM, SeaBIOS places ACPI tables just above the
        // highest low-RAM frame (e.g. 0x7ffe23d0 at 2 GiB), outside Asterinas
        // OSTD's 0..max_usable_paddr linear mapping. Splitting RAM across 4 GiB
        // via max-ram-below-4g keeps ACPI tables inside the linear mapping for
        // GranOS while preserving identical topology on baseline Linux.
        // Keep `kernel-irqchip=split` (upstream-tested and faster than `on` in
        // KVM ablations) and disable unused ICH9 SATA, SMBus, HPET, graphics,
        // USB, VMware port, and guest-core dumps.
        let machine_arg = match (self.machine, self.accel) {
            (Machine::Q35, Accel::Kvm) => {
                if self.memory_mib <= 2048 {
                    let low_mib = (self.memory_mib / 2).max(128);
                    format!(
                        "q35,kernel-irqchip=split,max-ram-below-4g={low_mib}M,{Q35_STRIPPED_FLAGS}"
                    )
                } else {
                    format!("q35,kernel-irqchip=split,{Q35_STRIPPED_FLAGS}")
                }
            }
            (Machine::Q35, Accel::Tcg) => {
                if self.memory_mib <= 2048 {
                    let low_mib = (self.memory_mib / 2).max(128);
                    format!("q35,max-ram-below-4g={low_mib}M,{Q35_STRIPPED_FLAGS}")
                } else {
                    format!("q35,{Q35_STRIPPED_FLAGS}")
                }
            }
            (Machine::Microvm, _) => "microvm,rtc=on,pcie=off,acpi=on".to_string(),
        };
        args.push("-machine".to_string());
        args.push(machine_arg);

        let (accel_arg, default_cpu) = match self.accel {
            Accel::Kvm => ("kvm", "host"),
            Accel::Tcg => ("tcg", "max"),
        };
        args.push("-accel".to_string());
        args.push(accel_arg.to_string());
        args.push("-cpu".to_string());
        args.push(self.cpu.clone().unwrap_or_else(|| default_cpu.to_string()));

        args.push("-smp".to_string());
        args.push(self.cpus.to_string());
        args.push("-m".to_string());
        args.push(format!("{}M", self.memory_mib));

        // Headless stripped serial console & clean shutdown behavior.
        // Replacing `-nographic` with `-nodefaults -no-user-config -serial stdio
        // -boot menu=off,strict=on` strips default emulated devices and SeaBIOS
        // boot menu delays (~48 ms faster cold boot, ~14.0-14.2 MiB lower QEMU RSS).
        args.push("-display".to_string());
        args.push("none".to_string());
        args.push("-nodefaults".to_string());
        args.push("-no-user-config".to_string());
        args.push("-serial".to_string());
        args.push("stdio".to_string());
        args.push("-boot".to_string());
        args.push("menu=off,strict=on".to_string());
        args.push("-no-reboot".to_string());

        // Kernel, initramfs, and command line.
        args.push("-kernel".to_string());
        args.push(self.kernel_path.display().to_string());
        args.push("-initrd".to_string());
        args.push(self.initrd_path.display().to_string());
        args.push("-append".to_string());
        args.push(self.build_cmdline());

        // Networking.
        let use_mmio = self.machine == Machine::Microvm;
        match &self.net {
            NetConfig::None => {
                args.push("-nic".to_string());
                args.push("none".to_string());
            }
            NetConfig::Tap {
                ifname,
                vhost,
                offloads,
            } => {
                let escaped_ifname = escape_qemu_opt_value(ifname);
                let mut netdev =
                    format!("tap,id=net0,ifname={escaped_ifname},script=no,downscript=no");
                if *vhost {
                    netdev.push_str(",vhost=on");
                }
                args.push("-netdev".to_string());
                args.push(netdev);
                args.push("-device".to_string());
                args.push(virtio_net_device_arg(*offloads, use_mmio));
            }
            NetConfig::User { hostfwds, offloads } => {
                let mut netdev = String::from("user,id=net0");
                for pf in hostfwds {
                    netdev.push_str(&format!(
                        ",hostfwd=tcp:127.0.0.1:{}-:{}",
                        pf.host_port, pf.guest_port
                    ));
                }
                args.push("-netdev".to_string());
                args.push(netdev);
                args.push("-device".to_string());
                args.push(virtio_net_device_arg(*offloads, use_mmio));
            }
        }

        // Optional host-guest AF_VSOCK device (composable with any --net mode,
        // including --net none).
        if let Some(cid) = self.vsock_cid {
            args.push("-device".to_string());
            args.push(format!(
                "vhost-vsock-pci,guest-cid={cid},disable-legacy=on,disable-modern=off,event_idx=off,indirect_desc=off,queue_reset=off"
            ));
        }

        // Optional writable ext2 data block device.
        if let Some(disk) = &self.data_disk {
            let escaped_disk = escape_qemu_opt_value(&disk.display().to_string());
            args.push("-drive".to_string());
            args.push(format!(
                "file={escaped_disk},format=raw,cache=none,if=none,id=data0"
            ));
            args.push("-device".to_string());
            args.push(virtio_blk_device_arg("data0", use_mmio));
        }

        // Optional read-only ext2 input block device.
        // QEMU 10.2.1 requires `readonly=on` on `-drive` rather than on
        // `-device virtio-blk-pci`, and `gran-init` pairs this with mandatory
        // `MS_RDONLY` at `/input`.
        if let Some(disk) = &self.ro_disk {
            let escaped_disk = escape_qemu_opt_value(&disk.display().to_string());
            args.push("-drive".to_string());
            args.push(format!(
                "file={escaped_disk},format=raw,cache=none,if=none,id=ro0,readonly=on"
            ));
            args.push("-device".to_string());
            args.push(virtio_blk_device_arg("ro0", use_mmio));
        }

        // Entropy device for TLS / getrandom.
        args.push("-object".to_string());
        args.push("rng-random,id=rng0,filename=/dev/urandom".to_string());
        args.push("-device".to_string());
        if use_mmio {
            args.push(
                "virtio-rng-device,rng=rng0,event_idx=off,indirect_desc=off,queue_reset=off"
                    .to_string(),
            );
        } else {
            args.push(
                "virtio-rng-pci,disable-legacy=on,disable-modern=off,rng=rng0,event_idx=off,indirect_desc=off,queue_reset=off"
                    .to_string(),
            );

            // Clean ISA debug exit device (PCI/ISA q35 machines).
            args.push("-device".to_string());
            args.push("isa-debug-exit,iobase=0xf4,iosize=0x04".to_string());
        }

        args
    }

    pub fn build_cmdline(&self) -> String {
        let mut parts = match self.kernel_kind {
            KernelKind::GranPvh => vec![
                "console=ttyS0".to_string(),
                "earlycon".to_string(),
                "loglevel=error".to_string(),
                "rdinit=/init".to_string(),
            ],
            KernelKind::LinuxBzImage => vec![
                "console=ttyS0".to_string(),
                "earlycon".to_string(),
                "quiet".to_string(),
                "panic=-1".to_string(),
                "rdinit=/init".to_string(),
            ],
        };

        if matches!(self.net, NetConfig::None) {
            parts.push("GRAN_NET=none".to_string());
        }
        if self.data_disk.is_some() {
            parts.push("GRAN_DATA_DEV=/dev/vda".to_string());
        }
        if self.ro_disk.is_some() {
            parts.push("GRAN_RO_DEV=/dev/vda".to_string());
        }
        parts.push(format!("GRAN_MODE={}", self.mode));
        if self.exit_after_ready {
            parts.push("GRAN_EXIT_AFTER_READY=1".to_string());
        }
        if self.self_check {
            parts.push("GRAN_SELF_CHECK=1".to_string());
        }
        if self.report_rss {
            parts.push("GRAN_REPORT_RSS=1".to_string());
        }
        for token in &self.extra_cmdline {
            if !token.trim().is_empty() {
                parts.push(token.trim().to_string());
            }
        }
        parts.join(" ")
    }
}

/// Escape literal commas in QEMU keyval option values by doubling them.
fn escape_qemu_opt_value(value: &str) -> String {
    value.replace(',', ",,")
}

fn virtio_blk_device_arg(drive_id: &str, use_mmio: bool) -> String {
    if use_mmio {
        format!("virtio-blk-device,drive={drive_id}")
    } else {
        format!(
            "virtio-blk-pci,drive={drive_id},disable-legacy=on,disable-modern=off,event_idx=off,indirect_desc=off,queue_reset=off"
        )
    }
}

fn virtio_net_device_arg(offloads: Offloads, use_mmio: bool) -> String {
    if use_mmio {
        return match offloads {
            Offloads::Off => {
                let mmio_flags = ASTERINAS_VIRTIO_NET_OFFLOADS_OFF
                    .strip_prefix("disable-legacy=on,disable-modern=off,")
                    .unwrap_or(ASTERINAS_VIRTIO_NET_OFFLOADS_OFF);
                format!("virtio-net-device,netdev=net0,{mmio_flags}")
            }
            Offloads::On => "virtio-net-device,netdev=net0".to_string(),
        };
    }
    let flags = match offloads {
        Offloads::Off => ASTERINAS_VIRTIO_NET_OFFLOADS_OFF,
        Offloads::On => MODERN_VIRTIO_NET_OFFLOADS_ON,
    };
    format!("virtio-net-pci,netdev=net0,romfile=,{flags}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec(
        kernel_kind: KernelKind,
        accel: Accel,
        machine: Machine,
        net: NetConfig,
    ) -> QemuSpec {
        QemuSpec {
            qemu_bin: "qemu-system-x86_64".to_string(),
            kernel_kind,
            kernel_path: PathBuf::from("/tmp/kernel"),
            initrd_path: PathBuf::from("/tmp/initramfs.cpio"),
            accel,
            cpu: None,
            machine,
            cpus: 1,
            memory_mib: 512,
            net,
            vsock_cid: None,
            data_disk: None,
            ro_disk: None,
            mode: "service".to_string(),
            exit_after_ready: false,
            self_check: false,
            report_rss: true,
            extra_cmdline: Vec::new(),
        }
    }

    #[test]
    fn gran_pvh_kvm_tap_offloads_off_emits_exact_flags() {
        let spec = sample_spec(
            KernelKind::GranPvh,
            Accel::Kvm,
            Machine::Q35,
            NetConfig::Tap {
                ifname: "tap-gran0".to_string(),
                vhost: false,
                offloads: Offloads::Off,
            },
        );
        let args = spec.build_args();
        let joined = args.join(" ");
        assert!(joined.contains(
            "-machine q35,kernel-irqchip=split,max-ram-below-4g=256M,sata=off,smbus=off,hpet=off,graphics=off,usb=off,vmport=off,dump-guest-core=off"
        ));
        assert!(joined.contains("-accel kvm -cpu host"));
        assert!(
            joined.contains(
                "-display none -nodefaults -no-user-config -serial stdio -boot menu=off,strict=on -no-reboot"
            )
        );
        assert!(!joined.contains("-nographic"));
        assert!(!joined.contains("qboot"));
        assert!(joined.contains(
            "console=ttyS0 earlycon loglevel=error rdinit=/init GRAN_MODE=service GRAN_REPORT_RSS=1"
        ));
        assert!(joined.contains("tap,id=net0,ifname=tap-gran0,script=no,downscript=no"));
        assert!(!joined.contains("vhost=on"));
        assert!(joined.contains("virtio-net-pci,netdev=net0,romfile=,"));
        assert!(joined.contains(ASTERINAS_VIRTIO_NET_OFFLOADS_OFF));
        assert!(joined.contains("virtio-rng-pci,disable-legacy=on,disable-modern=off,rng=rng0"));
        assert!(joined.contains("isa-debug-exit,iobase=0xf4,iosize=0x04"));
    }

    #[test]
    fn net_none_emits_nic_none_and_gran_net_none() {
        let spec = sample_spec(
            KernelKind::GranPvh,
            Accel::Kvm,
            Machine::Q35,
            NetConfig::None,
        );
        let joined = spec.build_args().join(" ");
        assert!(joined.contains("-nic none"));
        assert!(!joined.contains("-netdev"));
        assert!(joined.contains("GRAN_NET=none"));
    }

    #[test]
    fn linux_baseline_tcg_microvm_user_and_data_disk() {
        let mut spec = sample_spec(
            KernelKind::LinuxBzImage,
            Accel::Tcg,
            Machine::Microvm,
            NetConfig::User {
                hostfwds: vec![
                    PortForward {
                        host_port: 18443,
                        guest_port: 8443,
                    },
                    PortForward {
                        host_port: 18080,
                        guest_port: 8080,
                    },
                ],
                offloads: Offloads::On,
            },
        );
        spec.data_disk = Some(PathBuf::from("/tmp/data.ext2"));
        spec.exit_after_ready = true;
        spec.self_check = true;

        let args = spec.build_args();
        let joined = args.join(" ");
        assert!(joined.contains("-machine microvm,rtc=on,pcie=off,acpi=on"));
        assert!(joined.contains("-accel tcg -cpu max"));
        assert!(joined.contains("quiet panic=-1 rdinit=/init GRAN_DATA_DEV=/dev/vda GRAN_MODE=service GRAN_EXIT_AFTER_READY=1 GRAN_SELF_CHECK=1"));
        assert!(joined.contains(
            "user,id=net0,hostfwd=tcp:127.0.0.1:18443-:8443,hostfwd=tcp:127.0.0.1:18080-:8080"
        ));
        assert!(joined.contains("virtio-net-device,netdev=net0"));
        assert!(joined.contains("file=/tmp/data.ext2,format=raw,cache=none,if=none,id=data0"));
        assert!(joined.contains("virtio-blk-device,drive=data0"));
        assert!(joined.contains("virtio-rng-device,rng=rng0"));
        assert!(!joined.contains("isa-debug-exit"));
    }

    #[test]
    fn q35_splits_ram_for_2048m_and_keeps_default_for_4096m() {
        let mut spec = sample_spec(
            KernelKind::GranPvh,
            Accel::Kvm,
            Machine::Q35,
            NetConfig::Tap {
                ifname: "tap0".to_string(),
                vhost: true,
                offloads: Offloads::Off,
            },
        );
        spec.memory_mib = 2048;
        let args_2g = spec.build_args().join(" ");
        assert!(args_2g.contains(
            "-machine q35,kernel-irqchip=split,max-ram-below-4g=1024M,sata=off,smbus=off,hpet=off,graphics=off,usb=off,vmport=off,dump-guest-core=off"
        ));
        assert!(args_2g.contains("-m 2048M"));

        spec.memory_mib = 1024;
        let args_1g = spec.build_args().join(" ");
        assert!(args_1g.contains(
            "-machine q35,kernel-irqchip=split,max-ram-below-4g=512M,sata=off,smbus=off,hpet=off,graphics=off,usb=off,vmport=off,dump-guest-core=off"
        ));
        assert!(args_1g.contains("-m 1024M"));

        spec.memory_mib = 4096;
        let args_4g = spec.build_args().join(" ");
        assert!(args_4g.contains(
            "-machine q35,kernel-irqchip=split,sata=off,smbus=off,hpet=off,graphics=off,usb=off,vmport=off,dump-guest-core=off -accel"
        ));
        assert!(!args_4g.contains("max-ram-below-4g"));

        spec.accel = Accel::Tcg;
        let args_tcg_4g = spec.build_args().join(" ");
        assert!(args_tcg_4g.contains(
            "-machine q35,sata=off,smbus=off,hpet=off,graphics=off,usb=off,vmport=off,dump-guest-core=off -accel"
        ));
    }

    #[test]
    fn default_memory_per_mode_and_gran_pvh_min_memory_validation() {
        assert_eq!(default_memory_mib_for_mode("probe"), 512);
        assert_eq!(default_memory_mib_for_mode("exec"), 512);
        assert_eq!(default_memory_mib_for_mode("service"), 1024);

        let mut spec = sample_spec(
            KernelKind::GranPvh,
            Accel::Kvm,
            Machine::Q35,
            NetConfig::Tap {
                ifname: "tap-gran0".to_string(),
                vhost: false,
                offloads: Offloads::Off,
            },
        );
        spec.memory_mib = 512;
        assert!(spec.validate().is_ok());

        spec.memory_mib = 256;
        let err = spec.validate().unwrap_err();
        assert!(err.contains("512 MiB"));
        assert!(err.contains("0x08001238"));

        spec.kernel_kind = KernelKind::LinuxBzImage;
        assert!(spec.validate().is_ok());

        spec.memory_mib = 0;
        assert!(spec.validate().is_err());

        spec.memory_mib = 256;
        spec.cpus = 0;
        assert!(spec.validate().is_err());
    }

    #[test]
    fn port_forward_parser_and_comma_escaping() {
        let pf = PortForward::parse("18080:8080").unwrap();
        assert_eq!(
            pf,
            PortForward {
                host_port: 18080,
                guest_port: 8080
            }
        );
        assert!(PortForward::parse("0:8080").is_err());
        assert!(PortForward::parse("8080").is_err());

        let mut spec = sample_spec(
            KernelKind::GranPvh,
            Accel::Kvm,
            Machine::Q35,
            NetConfig::Tap {
                ifname: "tap,0".to_string(),
                vhost: false,
                offloads: Offloads::Off,
            },
        );
        spec.data_disk = Some(PathBuf::from("/tmp/a,b.ext2"));
        let args = spec.build_args();
        assert!(
            args.iter()
                .any(|a| a == "tap,id=net0,ifname=tap,,0,script=no,downscript=no")
        );
        assert!(
            args.iter()
                .any(|a| a == "file=/tmp/a,,b.ext2,format=raw,cache=none,if=none,id=data0")
        );
        assert!(args.iter().any(|a| {
            a == "virtio-blk-pci,drive=data0,disable-legacy=on,disable-modern=off,event_idx=off,indirect_desc=off,queue_reset=off"
        }));
    }

    #[test]
    fn vsock_cid_validates_bounds_rejects_microvm_and_emits_device() {
        let mut spec = sample_spec(
            KernelKind::GranPvh,
            Accel::Kvm,
            Machine::Q35,
            NetConfig::None,
        );

        for invalid in [0, 1, 2, u32::MAX] {
            spec.vsock_cid = Some(invalid);
            assert!(
                spec.validate().is_err(),
                "reserved vsock CID {invalid} must be rejected"
            );
        }

        for valid in [3, 42, u32::MAX - 1] {
            spec.vsock_cid = Some(valid);
            assert!(
                spec.validate().is_ok(),
                "valid vsock CID {valid} must be accepted"
            );
        }

        spec.vsock_cid = Some(7);
        let args = spec.build_args();
        assert!(args.iter().any(|a| {
            a == "vhost-vsock-pci,guest-cid=7,disable-legacy=on,disable-modern=off,event_idx=off,indirect_desc=off,queue_reset=off"
        }));
        assert!(args.iter().any(|a| a == "none"));
        assert!(spec.build_cmdline().contains("GRAN_NET=none"));

        spec.machine = Machine::Microvm;
        let err = spec.validate().unwrap_err();
        assert!(err.contains("microvm"));
    }

    #[test]
    fn ro_disk_emits_readonly_drive_escapes_commas_and_rejects_data_disk_combo() {
        let mut spec = sample_spec(
            KernelKind::GranPvh,
            Accel::Kvm,
            Machine::Q35,
            NetConfig::None,
        );
        spec.ro_disk = Some(PathBuf::from("/tmp/in,put.ext2"));
        assert!(spec.validate().is_ok());

        let args = spec.build_args();
        assert!(args.iter().any(
            |a| a == "file=/tmp/in,,put.ext2,format=raw,cache=none,if=none,id=ro0,readonly=on"
        ));
        assert!(args.iter().any(|a| {
            a == "virtio-blk-pci,drive=ro0,disable-legacy=on,disable-modern=off,event_idx=off,indirect_desc=off,queue_reset=off"
        }));
        assert!(spec.build_cmdline().contains("GRAN_RO_DEV=/dev/vda"));
        assert!(!spec.build_cmdline().contains("GRAN_DATA_DEV="));

        // Microvm uses virtio-blk-device for --ro-disk.
        spec.machine = Machine::Microvm;
        assert!(spec.validate().is_ok());
        let mmio_args = spec.build_args();
        assert!(mmio_args.iter().any(|a| a == "virtio-blk-device,drive=ro0"));

        // Combining --ro-disk and --data-disk fails fast.
        spec.machine = Machine::Q35;
        spec.data_disk = Some(PathBuf::from("/tmp/data.ext2"));
        let err = spec.validate().unwrap_err();
        assert!(err.contains("--ro-disk"));
        assert!(err.contains("--data-disk"));
    }

    #[test]
    fn net_user_without_hostfwds_emits_no_hostfwd_binding() {
        let spec = sample_spec(
            KernelKind::GranPvh,
            Accel::Kvm,
            Machine::Q35,
            NetConfig::User {
                hostfwds: Vec::new(),
                offloads: Offloads::Off,
            },
        );
        let args = spec.build_args();
        assert!(args.iter().any(|a| a == "user,id=net0"));
        assert!(!args.iter().any(|a| a.contains("hostfwd=")));
    }
}
