<!-- SPDX-FileCopyrightText: Copyright 2026 Alexander Orlov <info@lifub.com> -->

# GranOS

MicroVM appliance toolkit and PID 1 supervisor (`gran` and `gran-init`) for booting static Linux
musl binaries on top of the Rust-written [Asterinas](https://github.com/asterinas/asterinas)
framekernel OS under QEMU/KVM, alongside stock Linux KVM guests from the exact same initramfs image
for apples-to-apples A/B benchmarking and kernel compatibility testing.

**Status: R&D incubator - not production-ready on Asterinas v0.19.0.** Every measurable overhead in
the `gran` / `gran-init` / QEMU foundation has been eliminated through controlled ablations, and
single-vCPU (`--cpus 1`) lab runs complete with zero errors and zero panics. Upstream Asterinas
v0.19.0 (`6b1ee839`) still carries hard blockers for always-on production services (multi-vCPU
atomic-mode page-fault panic, unjournaled `ext2` storage, static IPv4 networking, and missing
`virtio-net` offloads), documented in detail below.

### Workspace layout

- `crates/gran-init` - minimal `libc`-only PID 1 supervisor (`/init`) compiled as a static
  `x86_64-unknown-linux-musl` binary. Runs identically on Asterinas PVH and Linux KVM guests.
  Supports three modes (`probe`, `service`, `exec`), primary app plus optional companion proxy
  launched concurrently with reverse-order shutdown (`SIGTERM` => 3 s wait => `SIGKILL`), stepped
  `1/2/5/10/25 ms` HTTP/1.1 readiness polling, `TcpListener::bind` preconfigured-interface detection
  (skipping unsupported `SIOCSIF*`/`SIOCADDRT` ioctls on Asterinas), fail-closed `ext2` mounting
  (read-write `/data` via `GRAN_DATA_DEV` or mandatory `MS_RDONLY` `/input` via `GRAN_RO_DEV`),
  bounded `tmpfs` mounts (`/tmp` 512 MiB, `/dev/shm` 128 MiB), blocking `waitpid` in `exec` mode,
  single-pass `waitpid(-1, WNOHANG)` zombie reaping in `service` mode, and structured serial markers
  (`GRAN_PROBE`, `GRAN_READY`, `GRAN_RSS`, `GRAN_SELF_CHECK`, `GRAN_CHILD_EXITED`, `GRAN_EXIT`).
- `crates/gran` - host CLI to check local KVM/QEMU/`vhost-net`/`vhost-vsock`/toolchain readiness
  (`doctor`), package deterministic uncompressed SVR4 `newc` `.cpio` (or opt-in `--gzip`) initramfs
  images with `/data` and `/input` mountpoints (`build-initramfs`), render or boot stripped `q35`
  QEMU/KVM guests with protocol-agnostic `--vsock-cid`, fail-closed `--ro-disk`, explicit opt-in
  `--hostfwd` under `--net user`, Linux `--pin-cpus` CPU affinity, `wait4`-captured host peak QEMU
  RSS (`host_peak_rss_kib`), clean `exec` exit-code propagation, and pure-Rust HTTP/1.1 smoke checks
  (`qemu-cmd`, `run`), run multi-round pure-Rust HTTP/1.1 keep-alive benchmarks (`bench`), and
  generate baseline-vs-candidate Markdown/JSON comparisons (`compare`).
- `gran-pin.toml` - pinned upstream Asterinas v0.19.0 PVH substrate (`6b1ee839`), `linux_vdso`
  (`8af57177`), `nightly-2026-11-16`, and baseline Linux 6.16.0 bzImage (`cb44d672`).
- `BENCHMARKS.md` - full empirical benchmark report comparing tuned GranOS against Linux 6.16 KVM
  and all four Docker-equivalent Podman/`crun` container networking modes, plus accepted/rejected
  QEMU ablations and a static-musl allocator study.
- `TODO.md` - February 2027 GranOS re-evaluation checklist and gated follow-up engineering items.

### Quick start

1. Run local workspace checks and inspect host KVM/QEMU readiness:

       just check
       just doctor

2. Build the static `x86_64-unknown-linux-musl` PID 1 supervisor (runs natively on `x86_64` Linux
   and CI; on macOS or non-`x86_64` hosts, configure a Linux ELF cross-linker via
   `CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER`, e.g. `x86_64-linux-musl-gcc`):

       just build-init-musl

3. Package a deterministic uncompressed initramfs (default `.cpio` avoids 564-694 ms of Asterinas
   in-kernel gzip deflate overhead; pass `--gzip` only when `.cpio.gz` is explicitly required):

       # Minimal kernel capability probe image (~0.6 MiB)
       cargo run --locked -p gran -- build-initramfs \
         --init target/x86_64-unknown-linux-musl/release/gran-init \
         --output target/gran-probe.cpio

       # Service image bundling your static-musl binary (and optional companion proxy + bench fixtures)
       cargo run --locked -p gran -- build-initramfs \
         --init target/x86_64-unknown-linux-musl/release/gran-init \
         --app /path/to/your-static-musl-server \
         --with-bench-fixtures \
         --output target/gran-service.cpio

4. Boot a guest on GranOS (Asterinas PVH) or a stock Linux bzImage:

       # Kernel capability probe (defaults to 512 MiB RAM, SMP=1, stripped q35)
       cargo run --locked -p gran -- run \
         --kernel-kind gran-pvh \
         --kernel /path/to/asterinas-osdk-bin.elf \
         --initrd target/gran-probe.cpio \
         --accel kvm --machine q35 --cpus 1 \
         --net user --mode probe --smoke

       # Service mode with TAP networking, 2-core host pinning, and pure-Rust HTTP smoke check
       cargo run --locked -p gran -- run \
         --kernel-kind gran-pvh \
         --kernel /path/to/asterinas-osdk-bin.elf \
         --initrd target/gran-service.cpio \
         --accel kvm --machine q35 --cpus 1 --pin-cpus 0-1 \
         --net tap --tap-ifname tap-gran0 --vhost false --offloads off \
         --mode service \
         --cmdline GRAN_READY_URL=http://10.0.2.15:8080/health \
         --smoke --smoke-url http://10.0.2.15:8080/health

       # Service mode with rootless SLIRP and explicit --hostfwd (zero ports bound by default)
       cargo run --locked -p gran -- run \
         --kernel-kind gran-pvh \
         --kernel /path/to/asterinas-osdk-bin.elf \
         --initrd target/gran-service.cpio \
         --accel kvm --machine q35 --cpus 1 \
         --net user --hostfwd 18080:8080 \
         --mode service \
         --cmdline GRAN_READY_URL=http://10.0.2.15:8080/health \
         --smoke

       # Rootless zero-network one-shot static binary execution (requires only /dev/kvm)
       # With --json, non-zero guest exit codes still emit full RunOutcome JSON (including
       # host_peak_rss_kib and guest_exit_code) and exit gran with that exact guest code.
       cargo run --locked -p gran -- run \
         --kernel-kind gran-pvh \
         --kernel /path/to/asterinas-osdk-bin.elf \
         --initrd target/gran-service.cpio \
         --accel kvm --machine q35 --cpus 1 \
         --net none --mode exec --json

       # Zero-network execution with AF_VSOCK IPC (--vsock-cid) and read-only ext2 input disk (/input)
       cargo run --locked -p gran -- run \
         --kernel-kind gran-pvh \
         --kernel /path/to/asterinas-osdk-bin.elf \
         --initrd target/gran-service.cpio \
         --accel kvm --machine q35 --cpus 1 \
         --net none --vsock-cid 3 \
         --ro-disk /path/to/input.ext2 \
         --mode exec --json

5. Run built-in HTTP/1.1 keep-alive benchmarks and compare tiers:

       cargo run --locked -p gran -- bench \
         --label http-health --tier gran-kvm \
         --url http://10.0.2.15:8080/health \
         --concurrency 16 --duration-secs 5 --warmup-duration-secs 2 --rounds 3 \
         --assert-status 200 --json-out target/gran.json

       cargo run --locked -p gran -- compare \
         --baseline target/linux.json \
         --candidate target/gran.json

### Docker-free native Linux Asterinas PVH kernel build

Building the pinned Asterinas v0.19.0 PVH `release-lto` kernel natively on an `x86_64` Linux host
requires neither Docker nor Nix (~86 s total on an 8-core Ryzen 7 9700X: ~15 s toolchain install,
~12 s `cargo-osdk`, ~60 s kernel build; produces a `6,598,592`-byte / `6.3 MiB` PVH ELF).

**Critical clone-path caveat:** Never clone upstream Asterinas under a path containing `/src/` (for
example `/var/tmp/gran-lab/src/asterinas`). Upstream `component::match_and_call()` parses `file!()`
by splitting on `src/`; a parent `/src/` component shifts the parsed crate root and panics at boot
with `NotIncludeAllComponent(...)`. Always clone into a path with no `/src/` segment (such as
`/var/tmp/gran-lab/upstream-asterinas`).

    # 1. Isolate rustup/cargo state so host toolchains remain untouched.
    export LAB=/var/tmp/gran-lab
    export RUSTUP_HOME="$LAB/rustup"
    export CARGO_HOME="$LAB/cargo"
    mkdir -p "$RUSTUP_HOME" "$CARGO_HOME/bin"
    cp "$(command -v rustup)" "$CARGO_HOME/bin/rustup"
    for tool in cargo rustc rustdoc rustfmt cargo-fmt cargo-clippy clippy-driver; do
      ln -sf rustup "$CARGO_HOME/bin/$tool"
    done
    export PATH="$CARGO_HOME/bin:$PATH"

    # 2. Install Asterinas's pinned nightly toolchain, components, and bare-metal target.
    rustup toolchain install nightly-2026-11-16 --profile minimal --no-self-update \
      -c rust-src -c rustc-dev -c llvm-tools-preview \
      -t x86_64-unknown-none

    # 3. Clone pinned linux_vdso and upstream Asterinas (NO /src/ in path!).
    git clone --depth 1 https://github.com/asterinas/linux_vdso "$LAB/linux_vdso"
    git -C "$LAB/linux_vdso" fetch --depth 1 origin 8af571775a3d3a1df3e84fc9709b9d6b160c771a
    git -C "$LAB/linux_vdso" checkout 8af571775a3d3a1df3e84fc9709b9d6b160c771a

    git clone --depth 1 https://github.com/asterinas/asterinas "$LAB/upstream-asterinas"
    git -C "$LAB/upstream-asterinas" fetch --depth 1 origin 6b1ee8397bf00630b7db939e32c82ffcc4be9741
    git -C "$LAB/upstream-asterinas" checkout 6b1ee8397bf00630b7db939e32c82ffcc4be9741

    # 4. Install cargo-osdk and compile the PVH release-lto kernel.
    cd "$LAB/upstream-asterinas"
    OSDK_LOCAL_DEV=1 cargo +nightly-2026-11-16 install cargo-osdk --path osdk

    cd "$LAB/upstream-asterinas/kernel"
    VDSO_LIBRARY_DIR="$LAB/linux_vdso" \
    OSTD_TASK_STACK_SIZE_IN_PAGES=8 \
    OSDK_LOCAL_DEV=1 \
    cargo +nightly-2026-11-16 osdk build \
      --profile release-lto \
      --boot-method=vmm-direct \
      --features=pvh_boot

    # Output PVH ELF (~6.3 MiB, XEN_ELFNOTE_PHYS32_ENTRY at 0x08001238):
    # $LAB/upstream-asterinas/target/osdk/asterinas/asterinas-osdk-bin.elf

### Guest configuration (`gran-init`)

`gran-init` resolves options with precedence: CLI `--mode` > process environment > `/proc/cmdline`
`GRAN_*` tokens > defaults. Quote values containing spaces in `--cmdline` tokens (for example
`--cmdline 'GRAN_ARGS="--bind 10.0.2.15:8080"'`).

| Key | Default | Purpose |
| --- | --- | --- |
| `GRAN_MODE` | `service` | `probe` (kernel capability check), `service` (supervise app + optional proxy), or `exec` (one-shot command) |
| `GRAN_NET` | enabled | Set `none` (automatic with `gran --net none`) to skip interface setup and allow offline probes |
| `GRAN_EXEC` | `/bin/app` | Primary binary path launched in `service` and `exec` modes |
| `GRAN_ARGS` | empty | Whitespace-separated (quote-aware) argv passed to the primary binary |
| `GRAN_WORKDIR` | unset | Working directory for the primary binary |
| `GRAN_READY_URL` | unset | Cleartext `http://IP:PORT/path` readiness endpoint polled with `1/2/5/10/25 ms` backoff |
| `GRAN_ENV` / `GRAN_ENV_<NAME>` | unset | Comma-separated `K=V` list or individual prefixed env vars passed to the primary binary |
| `GRAN_PROXY_EXEC` | `/bin/proxy` (auto if present) | Optional companion proxy launched concurrently in `service` mode; set `none` to disable |
| `GRAN_PROXY_ARGS` / `GRAN_PROXY_WORKDIR` / `GRAN_PROXY_READY_URL` / `GRAN_PROXY_ENV*` | unset | Companion proxy arguments, working directory, readiness URL, and environment |
| `GRAN_DATA_DEV` / `GRAN_DATA_DIR` | unset / `/tmp/gran-data` | Fail-closed `ext2` block device mounted at `/data`; `GRAN_DATA_DIR` defaults to `/data` when mounted |
| `GRAN_RO_DEV` | unset | Fail-closed read-only `ext2` block device mounted `MS_RDONLY` at `/input` (set by `--ro-disk`; mutually exclusive with `GRAN_DATA_DEV`) |
| `GRAN_NAMESERVER` | `10.0.2.3` | Written to `/etc/resolv.conf` (override to `10.0.2.2` or host DNS under `--net tap`) |
| `GRAN_EXIT_AFTER_READY` / `GRAN_SELF_CHECK` / `GRAN_REPORT_RSS` | `0` / `0` / `0` | Emit ready/RSS/self-check serial markers and optionally power off right after readiness |
| `GRAN_READY_TIMEOUT_SECS` | `60` | Shared readiness deadline across all configured endpoints |

### Benchmark highlights

Measured on an AMD Ryzen 7 9700X (8 cores / 16 threads, 62 GiB RAM, 0 B swap, Ubuntu 26.04.1 LTS,
QEMU 10.2.1 KVM, Podman 5.7.0 / `crun 1.21`) running identical static-musl Rust workloads: a
`~9.9 MiB` TLS 1.3 reverse proxy (`proxy`), a `~42.7 MiB` HTTP/web server (`app`), and both paired
in a two-process `stack`. Full methodology, ablations, 1-CPU parity controls, and static-musl
allocator measurements are in [BENCHMARKS.md](BENCHMARKS.md).

| Metric | GranOS Tuned (Asterinas v0.19.0 PVH, `SMP=1`) | Linux 6.16.0 KVM (`SMP=2`, same initramfs) | Podman `crun` (`FROM scratch`, 4 net modes) |
| --- | --- | --- | --- |
| Cold boot to ready (`stack`) | `305.0 ms` in-guest (`909.4 ms` external HTTP incl. ~600 ms TAP ARP) | `950.7 ms` in-guest | `329.1-379.0 ms` external HTTP (2 containers) |
| Cold boot to ready (`proxy` / `app`) | `259.0` / `224.1 ms` in-guest (`857.4` / `818.9 ms` ext.) | `920.9` / `930.3 ms` in-guest | `153.0-183.9 ms` / `219.9-248.9 ms` ext. |
| Idle host RSS (`proxy` / `app` / `stack`) | `161.8` / `280.9` / `314.7 MiB` | `585.3` / `599.3` / `607.7 MiB` (2 GiB RAM) | `9.8-19.7` / `30.4-40.2` / `41.3-51.3 MiB` |
| Cleartext proxy `/health` (`-c 16`) | `31,297 req/s` (`0.51 ms` mean) | `83,857 req/s` (`0.19 ms` mean) | `179,181-380,224 req/s` (`125.6k-311.3k` 1-CPU) |
| TLS 1.3 proxy edge (`-c 16`) | `38,417 req/s` (`0.41 ms` mean) | `60,554 req/s` (`0.26 ms` mean) | `157,170-334,261 req/s` (`118.5k-217.4k` 1-CPU) |
| Two-process HTTPS `stack` `/health` (`-c 16`) | `15,505 req/s` (`1.03 ms` mean) | `17,690 req/s` (`0.90 ms` mean) | `40,227-59,741 req/s` (`25.5k-27.6k` 1-CPU) |
| Static-musl 64 KiB bulk TCP (`-c 16`) | `6,471 req/s` (`424.1 MB/s`) | `5,571 req/s` (`365.1 MB/s`, `mallocng`) | `15,544-16,477 req/s` (`1,019-1,080 MB/s`) |

**Key engineering takeaways:**

- **Where GranOS wins:** Dedicated hardware KVM + Rust OSTD framekernel isolation without sharing
  the host Linux syscall surface, `3.05x` faster cold boot and `39%-44%` lower QEMU RSS than a
  generic Linux 6.16 KVM guest booting the identical initramfs, and zero container runtime/overlayfs
  stack.
- **Where Linux containers win:** `1.65x-9.95x` higher steady-state throughput even on 1-CPU parity
  controls (KVM exits + TAP + un-offloaded `virtio-net` + `smoltcp` dominate), `6.1x-16.6x` lower
  idle host RSS, faster external-HTTP cold start (no ~600 ms TAP cold ARP), and mature production
  primitives.
- **Static-musl allocator cliff (`mallocng`):** For multi-core static-musl Rust services, switching
  the musl global allocator from default `mallocng` to `tikv-jemallocator` eliminates a
  `1.84x-3.59x` (2-CPU; `3.20x` at `/health -c 64`) to `5.62x-14.34x` (16-thread; `13.29x` at
  `/health -c 64`) global-lock cliff and reclaims `70.5%` of load-time RSS growth during a 30 s
  no-swap cooldown (vs `0.0%` for `mimalloc` and `0.9%` for glibc `ptmalloc2`); see
  [BENCHMARKS.md](BENCHMARKS.md).

### Known upstream Asterinas v0.19.0 caveats

- **Multi-vCPU atomic-mode panic (`SMP >= 2`, upstream `#4434`):** Sustained `SMP >= 2` concurrency
  triggers an Asterinas panic at `kernel/core/src/vm/vmar/vmar_impls/page_fault.rs:10`
  (`preempt_count = 3, is_local_irq_enabled = true`) when `aster-bigtcp` touches user-space buffers
  under a socket `SpinLock` while another vCPU holds the `Vmar` write lock. `gran` defaults to
  `--cpus 1`, which completed every sweep with zero panics.
- **Stripped `q35` + `>= 512 MiB` RAM required:** `microvm` fails ACPI mapping at `2048 MiB` and
  misses `virtio-mmio` TAP RX IRQs at `4096 MiB`. Below `512 MiB` RAM on `gran-pvh`,
  `max-ram-below-4g=128M` places `XEN_ELFNOTE_PHYS32_ENTRY` (`0x08001238`) above low RAM and faults
  KVM (`gran` rejects `< 512 MiB`). `-bios qboot.rom` panics in `virtio-pci` BAR setup; keep
  default SeaBIOS and `kernel-irqchip=split`.
- **TAP `vhost=off` + 2-core host pinning (`--pin-cpus 0-1`):** On `SMP=1`, TAP `vhost=off` beats
  `vhost=on` by `+1.5%` to `+14.1%`, and pinning QEMU to two physical cores separates the single
  vCPU from QEMU's userspace TAP I/O loop. Pinning `SMP=1` + TAP `vhost=off` to one host CPU
  regresses throughput by `30.6%-46.7%` and triggers a warning in `gran`.
- **Networking and storage limits:** Hardcoded `eth0` `10.0.2.15/24` via `10.0.2.2` (`#3222`),
  IPv4-only, `0.0.0.0`/`::` wildcard bind returns `EADDRNOTAVAIL` (`#264`, which also breaks musl
  `getaddrinfo()` UDP queries against SLIRP DNS `10.0.2.3:53`), no-op `SO_REUSEPORT`, no
  `virtio-net` offloads, ~`600-705 ms` cold ARP on both inbound and outbound TAP/SLIRP,
  deterministic ephemeral TCP source port `32769` across boots (risking host `TIME_WAIT` collisions
  across rapid back-to-back VMs targeting the same host port), unjournaled `ext2` with abrupt
  non-ACPI power-off (disposable/lab writable disks only), and severe emulated `ttyS0` logging
  throttling (keep guest logs at `warn` or higher during load).
- **Host-guest IPC and read-only disks:** Protocol-agnostic `AF_VSOCK` (`--vsock-cid <CID>`,
  `3 <= CID < u32::MAX`, requires `/dev/vhost-vsock` and `--machine q35`) works cleanly alongside
  `--net none` (`1.18-3.31 ms` RTT, `31-34 MiB/s`, zero kernel log leakage). By contrast,
  `virtio-console` (`/dev/hvc0`) suffers 1-byte RX IRQ throttling and broadcasts `11.6 kB` of
  kernel boot output onto the port, and `/dev/ttyS1` is unsupported (`COM1`/`ttyS0` only). For
  read-only input media, `--ro-disk <PATH>` pairs QEMU's `-drive ...,readonly=on` with mandatory
  guest `MS_RDONLY` at `/input` because QEMU's drive flag alone does not enforce guest `EROFS` on
  Asterinas; `--ro-disk` and `--data-disk` remain mutually exclusive until dual-disk (`/dev/vda` +
  `/dev/vdb`) enumeration is verified. Under `--net user`, no `hostfwd` is bound unless `--hostfwd`
  is explicitly passed so concurrent SLIRP guests never collide with `EADDRINUSE`.
- **Outbound HTTPS and TAP DNS:** Pass `--ca-bundle /etc/ssl/certs/ca-certificates.crt` to
  `build-initramfs` when guest processes need outbound public HTTPS (`gran-init` automatically sets
  `SSL_CERT_FILE` when present). Under `--net tap`, set `GRAN_NAMESERVER` explicitly (`10.0.2.3` is
  SLIRP-only).

### License and attribution

GranOS (`gran` and `gran-init`) is licensed under `AGPL-3.0-only` (see [LICENSE](LICENSE)).

GranOS boots on top of the upstream [Asterinas](https://github.com/asterinas/asterinas) framekernel
OS and references upstream `asterinas/linux_vdso` and `asterinas/linux_binary_cache` artifacts in
`gran-pin.toml`; those upstream projects remain under their respective licenses.
