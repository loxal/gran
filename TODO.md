<!-- SPDX-FileCopyrightText: Copyright 2026 Alexander Orlov <info@lifub.com> -->

* 2027-02-01 (February 2027) GranOS use-case re-evaluation: re-evaluate whether worthwhile
  real-world production use cases exist for GranOS once upstream
  https://github.com/asterinas/asterinas has evolved further beyond the pinned `v0.19.0`
  (`6b1ee839`, 2026-12-05) / `7e0f2a14ff` (2026-12-09) baseline and `gran 0.2.0`. Check upstream
  Asterinas commit velocity, release cadence, and concrete milestone progress across the blockers
  documented in `README.md` and `BENCHMARKS.md`:
  - Multi-vCPU stability: `#4434` (`SMP >= 2` atomic-mode `Vmar::handle_page_fault` panic under
    spinlock).
  - Durable/shared storage and clean shutdown: `#3810` (writable `ext4` extents), `#3806`
    (`virtiofs`), `#384` (`9pfs`), and ACPI power-off (replacing unjournaled `ext2` + abrupt ISA
    exit).
  - Networking parity and performance: `#3983`/`#264` (wildcard `0.0.0.0`/`::` bind fixing
    standard musl `getaddrinfo()`), `#3988`/`#3222` (configurable IP/DHCP replacing hardcoded
    `10.0.2.15/24`), IPv6 sockets, `SO_REUSEPORT`, randomized ephemeral TCP source ports (fixing
    deterministic boot port `32769`), cold TAP/SLIRP ARP latency (`~600-705 ms`), and `virtio-net`
    offloads (`CSUM`/`TSO`/`GSO`/`MRG_RXBUF`/MQ).
  - Virtio/VMM maturity: `virtio-console` 1-byte RX bottleneck and kernel boot-log broadcast,
    `virtio-mmio` RX IRQ and vsock support on QEMU `microvm`, and Firecracker PVH compatibility.
  - Candidate workload reassessment: re-assess untrusted static-binary execution, networkless
    `AF_VSOCK` payload parsers, multi-vCPU build sandboxes, and stateless network services
    honestly against the simplest native Linux alternatives (`systemd` sandboxing, `bubblewrap`,
    containers) and stock Linux KVM.
* Dual-disk support (`--ro-disk` + `--data-disk`, gated on a real workload): lift the mutual
  exclusion in `gran` and `gran-init` once deterministic `/dev/vda` + `/dev/vdb` enumeration is
  verified live on both Asterinas PVH and Linux KVM.
* Multi-MiB (`1-16 MiB`) host => guest bulk-write `AF_VSOCK` benchmark (gated on a real
  workload): measure RX/TX symmetry before using `AF_VSOCK` for large document or archive
  payloads.
* Multi-vCPU (`--cpus >= 2`) and writable `ext4`/`virtiofs` support in `gran` and `gran-init`
  (gated on upstream Asterinas progress): enable once upstream Asterinas resolves `#4434` and
  `#3810`/`#3806`.
