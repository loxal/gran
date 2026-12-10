<!-- SPDX-FileCopyrightText: Copyright 2026 Alexander Orlov <info@lifub.com> -->

# GranOS Benchmark Report

Empirical evaluation of running static-musl Rust network services on **GranOS** (built on the
upstream [Asterinas](https://github.com/asterinas/asterinas) v0.19.0 framekernel OS substrate)
compared against native Linux, Docker-equivalent Podman (`crun`) containers across four networking
modes, and a baseline Linux 6.16.0 KVM guest booting the exact same initramfs image.

### Testbed and workloads

All measurements were executed on an `x86_64` bare-metal Linux host inside an isolated network
namespace (`gran-bench`, `tap-gran0` at `10.0.2.2/24`, guest at `10.0.2.15/24`).

| Component | Configuration |
| --- | --- |
| CPU | AMD Ryzen 7 9700X (8 physical cores / 16 threads; CPUs 0-7 physical, 8-15 SMT; up to 5.58 GHz; `powersave` governor) |
| Memory | 62 GiB RAM, 0 B swap |
| Host OS / Kernel | Ubuntu 26.04.1 LTS, Linux `7.0.0-43-generic x86_64`, `glibc 2.43` |
| Hypervisor | QEMU `10.2.1` + KVM (`kvm_amd`) + `vhost-net` |
| Container Runtime | Podman `5.7.0` (`crun 1.21`, `netavark 1.16.1`, `pasta`, `slirp4netns 1.3.3`, cgroup v2, `FROM scratch` static-musl images) |
| Asterinas PVH Kernel | Upstream `asterinas/asterinas` `v0.19.0` (`6b1ee8397bf00630b7db939e32c82ffcc4be9741`) + `linux_vdso` (`8af571775a3d3a1df3e84fc9709b9d6b160c771a`), `nightly-2026-11-16`, `release-lto`, `pvh_boot` (`6,598,592` B / `6.3 MiB` ELF, Docker-free native build in `59.5 s`) |
| Linux Baseline Kernel | Upstream `asterinas/linux_binary_cache` `6.16.0/vmlinuz` (`cb44d672f4342b5b0d5ea5a95ebbb05383468cca`, `24,921,088` B / `23.8 MiB` bzImage) |

Three representative static-musl Rust workloads were benchmarked identically across every tier:

- **`proxy`** (`~9.9 MiB` static-PIE musl binary): Rust TLS 1.3 reverse proxy serving cleartext
  `/health` on `:8080` and TLS 1.3 on `:8443` with in-memory response caching.
- **`app`** (`~42.7-49.7 MiB` static-PIE musl binary): Rust HTTP/web application server (Tokio/Axum)
  serving `/health`, `/ready`, and deterministic static fixtures (`/payload-4k.bin` 4,096 B,
  `/payload-4k.txt` 4,096 B, `/payload-64k.bin` 65,536 B) from in-RAM initramfs.
- **`stack`**: Two-process stack running `proxy` (`:8443` TLS) => `app` (`127.0.0.1:3000`) inside a
  single guest VM or paired containers.

Steady-state cells ran a `2 s` warmup (absorbing Asterinas TAP's cold ARP resolution) followed by
`3 x 5 s` measured HTTP/1.1 keep-alive rounds (`3 x 4 s` in the native allocator study), with the
load generator pinned to physical CPUs `4-7` and guest/pinned services on CPUs `0-1`. Every tuned
GranOS cell (`64/64` GranOS-vs-container cells and >2.2M earlier single-vCPU requests) completed
with `0` HTTP/transport errors and `0` kernel panics.

### Executive verdict

1. **Foundation overhead eliminated:** Uncompressed `.cpio` initramfs, stripped `q35` flags,
   right-sized per-mode RAM (`512M`/`1024M`), optimized `gran-init` startup, TAP `vhost=off` +
   2-core host pinning (`--pin-cpus 0-1`), `-cpu host`, `TCP_NODELAY`, and `warn`-level guest
   logging eliminate all measurable toolkit overhead.
2. **Asterinas v0.19.0 is strictly an R&D incubator target today:** Even after removing toolkit
   overhead, upstream Asterinas v0.19.0 carries hard production blockers: reproducible `SMP >= 2`
   atomic-mode page-fault panics (`asterinas/asterinas#4434`), hardcoded IPv4 `10.0.2.15/24`
   (`#3222`), zero IPv6, `0.0.0.0` bind failure (`#264`), no-op `SO_REUSEPORT`, unjournaled `ext2`
   without ACPI shutdown, and missing `virtio-net` offloads.
3. **Where GranOS wins:** Dedicated hardware KVM + Rust OSTD framekernel isolation, `3.05x` faster
   in-guest cold boot (`305-312 ms` vs `951 ms`) and `39%-44%` lower QEMU RSS than a generic Linux
   6.16 KVM guest running the same initramfs, and faster in-guest `stack` ready time (`305.0 ms`)
   than 2-container Podman orchestration (`329.1-379.0 ms`), excluding external TAP ARP.
4. **Where Linux containers win:** `1.68x-12.15x` higher throughput on 2-CPU comparisons and
   `1.65x-9.95x` higher throughput even on 1-CPU parity controls, `6.1x-16.6x` lower idle host RSS
   (`7.7x-22.5x` post-load across complete-RSS modes A/C/D; `22.7x` unadjusted against Container B
   `pasta`, which omits its ~`2-3 MiB` `pasta.avx2` helper), faster external-HTTP cold start
   (`153-379 ms` vs `819-909 ms` due to ~`600 ms` Asterinas TAP cold ARP), and full production
   maturity.

### 1. Cold boot latency and host RSS

#### Tuned GranOS vs Docker-equivalent Podman/`crun` modes

3 sequential cold starts per mode (`0` errors, `0` panics). GranOS reports both in-guest
`GRAN_READY` (serial marker) and external-HTTP-ready (wall clock from QEMU spawn to first external
HTTP `200` over `tap-gran0`, which includes ~`600 ms` of Asterinas cold ARP resolution).

| Runtime and Network Mode | Mode | In-Guest Ready / `podman run` Median (ms) | External HTTP-200 Median [min, max] (ms) | Idle Host RSS (KiB / MiB) | Post-Load Host RSS (KiB / MiB) |
| --- | --- | ---: | --- | ---: | ---: |
| **GranOS Tuned** (`SMP=1`, `512M`, `0.6 MiB` `.cpio`) | `probe` | `229.20` (guest `2 ms`) | - (exits after probe) | Guest `572` (`0.6`) | - |
| **GranOS Tuned** (`SMP=1`, `512M`, `10.5 MiB` `.cpio`) | `proxy` | `258.96` (`[203.87, 259.34]`, guest `28 ms`) | `857.40` `[800.52, 857.64]` | `165,664` (`161.8`; guest `7.8`) | `171,812` (`167.8`) |
| **GranOS Tuned** (`SMP=1`, `1024M`, `43.4 MiB` `.cpio`) | `app` | `224.14` (`[223.74, 282.30]`, guest `37 ms`) | `818.93` `[814.91, 883.36]` | `287,592` (`280.9`; guest `28.6`) | `720,004` (`703.1`) |
| **GranOS Tuned** (`SMP=1`, `1024M`, `53.3 MiB` `.cpio`) | `stack` | `304.97` (`[303.09, 311.22]`, guest `72 ms`) | `909.40` `[904.41, 912.25]` | `322,244` (`314.7`; guest `35.8`) | `506,768` (`494.9`) |
| Container A: Rootless `slirp4netns` (`rootlessport`) | `proxy` | `161.64` | `162.33` `[140.93, 167.57]` | `20,192` (`19.7`)* | `22,320` (`21.8`)* |
| Container A: Rootless `slirp4netns` (`rootlessport`) | `app` | `168.23` | `219.90` `[213.20, 221.62]` | `41,188` (`40.2`)* | `43,116` (`42.1`)* |
| Container A: Rootless `slirp4netns` (`rootlessport`) | `stack` | `326.67` | `329.13` `[310.90, 343.45]` | `52,540` (`51.3`)* | `56,728` (`55.4`)* |
| Container B: Rootless `pasta` | `proxy` | `155.50` | `155.81` `[153.13, 157.27]` | `10,068` (`9.8`)** | `10,964` (`10.7`)** |
| Container B: Rootless `pasta` | `app` | `172.62` | `225.21` `[225.07, 225.89]` | `31,288` (`30.6`)** | `31,684` (`30.9`)** |
| Container B: Rootless `pasta` | `stack` | `336.51` | `337.95` `[326.40, 339.78]` | `42,316` (`41.3`)** | `45,628` (`44.6`)** |
| Container C: Rootful `netavark` bridge (`-p`) | `proxy` | `183.61` | `183.86` `[180.96, 186.86]` | `10,000` (`9.8`) | `11,280` (`11.0`) |
| Container C: Rootful `netavark` bridge (`-p`) | `app` | `200.12` | `248.85` `[245.78, 259.05]` | `31,424` (`30.7`) | `31,948` (`31.2`) |
| Container C: Rootful `netavark` bridge (`-p`) | `stack` | `377.54` | `378.97` `[377.68, 386.20]` | `42,300` (`41.3`) | `45,768` (`44.7`) |
| Container D: Rootful `--network=host` | `proxy` | `152.82` | `153.01` `[147.58, 167.32]` | `10,168` (`9.9`) | `11,072` (`10.8`) |
| Container D: Rootful `--network=host` | `app` | `179.77` | `228.82` `[218.30, 239.39]` | `31,136` (`30.4`) | `32,428` (`31.7`) |
| Container D: Rootful `--network=host` | `stack` | `357.11` | `358.70` `[356.42, 361.42]` | `42,444` (`41.4`) | `46,108` (`45.0`) |

`*` Container A RSS includes `slirp4netns` (~`4.1 MiB`) + `rootlessport` (~`5.7-7.1 MiB`).
`**` Container B RSS reflects app + `conmon` only (omitting ~`2-3 MiB` for `pasta.avx2`).

#### GranOS PVH vs Linux 6.16.0 KVM (identical initramfs, `2048 MiB` `q35`)

| Guest Kernel and Initramfs | Mode | Host Ready Median (ms) | Guest `boot_ms` | Guest App RSS (MiB) | Host QEMU RSS (MiB) |
| --- | --- | ---: | ---: | ---: | ---: |
| Asterinas PVH (`gzip`, `24.2 MB`, `50 ms` poll, `SMP=2`) | `stack` | `1092.57` | `186` | `35.1` | `294.8` |
| Asterinas PVH (`uncompressed`, `63.1 MB`, `50 ms` poll, `SMP=2`) | `stack` | `528.97` | `235` | `35.1` | `369.9` |
| Asterinas PVH (`uncompressed`, stepped poll, `SMP=1`) | `proxy` | `277.27` | `28` | `7.8` | `345.5` |
| Asterinas PVH (`uncompressed`, stepped poll, `SMP=1`) | `app` | `287.12` | `42` | `27.9` | `369.8` |
| Asterinas PVH (`uncompressed`, stepped poll, `SMP=1`) | `stack` | `311.71` | `65` | `35.1` | `369.9` |
| Linux 6.16 (`gzip`, `24.2 MB`, `50 ms` poll, `SMP=2`) | `stack` | `1313.98` | `133` | `35.2` | `526.3` |
| Linux 6.16 (`uncompressed`, `63.1 MB`, `50 ms` poll, `SMP=2`) | `stack` | `1375.09` | `131` | `35.6` | `607.7` |
| Linux 6.16 (`uncompressed`, stepped poll, `SMP=2`) | `proxy` | `920.92` | `26` | `8.0` | `585.3` |
| Linux 6.16 (`uncompressed`, stepped poll, `SMP=2`) | `app` | `930.33` | `35` | `27.8` | `599.3` |
| Linux 6.16 (`uncompressed`, stepped poll, `SMP=2`) | `stack` | `950.65` | `55` | `35.6` | `607.7` |

Removing gzip saves `563.6 ms` (`stack`) to `693.6 ms` (`app`) on Asterinas by bypassing in-kernel
deflate decompression. Combined with stepped readiness polling and `SMP=1`, Asterinas full-stack
cold boot drops `3.51x` (`1092.57 => 311.71 ms`, `3.05x` faster than tuned Linux 6.16 at
`950.65 ms`) with `39.1%-44.0%` lower QEMU RSS (`294.8-369.9 MiB` vs `526.3-607.7 MiB`).

### 2. Steady-state throughput and latency

#### GranOS tuned (`SMP=1`, CPUs `0-1`) vs 2-CPU containers

Cell format: `median RPS` (`mean ms` / `p99 ms`), `0` errors and `0` panics across every cell.

| Workload | GranOS Tuned (`SMP=1`, CPUs `0-1`) | Container A `slirp4netns` (2-CPU) | Container B `pasta` (2-CPU) | Container C `netavark` bridge (2-CPU) | Container D `--network=host` (2-CPU) | Container / GranOS |
| --- | --- | --- | --- | --- | --- | ---: |
| `W1` `app /health` `-c 1` | `13,607` (`0.067`/`0.127`) | `28,063` (`0.032`/`0.063`) | `28,756` (`0.031`/`0.063`) | `34,016` (`0.026`/`0.031`) | `34,597` (`0.025`/`0.031`) | `2.06x-2.54x` |
| `W1` `app /health` `-c 16` | `15,452` (`1.030`/`2.05`) | `64,765` (`0.243`/`1.02`) | `48,005` (`0.329`/`1.02`) | `64,503` (`0.244`/`0.511`) | `63,552` (`0.248`/`0.511`) | `3.11x-4.19x` |
| `W2` `app 4 KiB` `-c 16` | `9,106` (`1.750`/`4.10`) | `19,561` (`0.813`/`2.05`) | `19,902` (`0.799`/`2.05`) | `20,926` (`0.760`/`2.05`) | `21,341` (`0.745`/`2.05`) | `2.15x-2.34x` |
| `W3` `app 64 KiB` `-c 16` | `6,471` (`2.470`/`4.10`, `424.1 MB/s`) | `15,544` (`1.020`/`4.10`, `1,019 MB/s`) | `15,632` (`1.020`/`2.05`, `1,025 MB/s`) | `16,477` (`0.967`/`2.05`, `1,080 MB/s`) | `16,379` (`0.972`/`2.05`, `1,073 MB/s`) | `2.40x-2.55x` |
| `W4` `proxy :8080` `-c 16` | `31,297` (`0.507`/`1.02`) | `205,465` (`0.066`/`0.255`) | `179,181` (`0.077`/`0.127`) | `380,224` (`0.033`/`0.063`) | `378,161` (`0.033`/`0.063`) | `5.73x-12.15x` |
| `W5` `proxy :8443` TLS `-c 16` | `38,417` (`0.413`/`0.511`) | `195,561` (`0.069`/`0.255`) | `157,170` (`0.083`/`0.255`) | `334,261` (`0.039`/`0.063`) | `331,059` (`0.039`/`0.063`) | `4.09x-8.70x` |
| `W6` `stack /health` `-c 1` | `7,941` (`0.119`/`0.255`) | `19,829` (`0.047`/`0.063`) | `18,641` (`0.050`/`0.127`) | `23,938` (`0.038`/`0.063`) | `22,982` (`0.040`/`0.063`) | `2.35x-3.01x` |
| `W6` `stack /health` `-c 16` | `15,505` (`1.030`/`2.05`) | `51,266` (`0.307`/`1.02`) | `40,227` (`0.392`/`1.02`) | `59,675` (`0.264`/`1.02`) | `59,741` (`0.264`/`1.02`) | `2.59x-3.85x` |
| `W7a` `stack 4 KiB hit` `-c 16` | `24,897` (`0.639`/`1.02`) | `168,214` (`0.082`/`0.255`) | `182,438` (`0.076`/`0.255`) | `185,078` (`0.074`/`0.127`) | `192,470` (`0.071`/`0.127`) | `6.76x-7.73x` |
| `W7b` `stack 4 KiB bypass` `-c 16` | `5,672` (`2.810`/`8.19`) | `9,889` (`1.610`/`4.10`) | `9,545` (`1.670`/`4.10`) | `10,695` (`1.490`/`4.10`) | `10,892` (`1.460`/`4.10`) | `1.68x-1.92x` |

#### 1-CPU container parity controls (isolating virtualization + `smoltcp` from `#4434` `SMP=1`)

Restricting containers to 1 CPU (`--cpuset-cpus=0` on rootful modes; app on CPU `0` + helper on
CPU `1` for rootless modes, matching GranOS's 1 vCPU + 1 QEMU TAP I/O core) separates the `SMP=1`
cap from KVM + TAP + un-offloaded `virtio-net` + `smoltcp` overhead:

| Workload (`-c 16`) | GranOS Tuned (`SMP=1`, CPUs `0-1`) | Container A `slirp4netns` (1-CPU app) | Container B `pasta` (1-CPU app) | Container C `netavark` (1-CPU) | Container D `--network=host` (1-CPU) | 1-CPU Container / GranOS |
| --- | --- | --- | --- | --- | --- | ---: |
| `W1` `app /health` | `15,452` (`1.030`/`2.05`) | - | - | `50,552` (`0.313`/`0.511`) | `50,458` (`0.313`/`0.511`) | `3.27x` |
| `W4` `proxy :8080` | `31,297` (`0.507`/`1.02`) | `129,586` (`0.118`/`0.255`) | `125,613` (`0.122`/`0.255`) | `248,941` (`0.051`/`0.127`) | `311,303` (`0.044`/`0.127`) | `4.01x-9.95x` |
| `W5` `proxy :8443` | `38,417` (`0.413`/`0.511`) | `118,502` (`0.127`/`0.255`) | `118,593` (`0.127`/`0.255`) | `180,578` (`0.066`/`0.255`) | `217,362` (`0.060`/`0.255`) | `3.08x-5.66x` |
| `W6` `stack /health` | `15,505` (`1.030`/`2.05`) | - | - | `27,568` (`0.576`/`1.02`) | `25,537` (`0.622`/`1.02`) | `1.65x-1.78x` |
| `W7a` `stack 4 KiB hit` | `24,897` (`0.639`/`1.02`) | - | - | `129,475` (`0.108`/`0.511`) | `169,289` (`0.083`/`0.255`) | `5.20x-6.80x` |

Overhead decomposition (`--network=host` 2-CPU => 1-CPU => GranOS):

- `W4` (`proxy :8080`): `378,161 => 311,303 => 31,297 req/s`. `SMP=1` explains `1.21x`; KVM
  VM-exits + TAP + un-offloaded `virtio-net` + `smoltcp` explain `9.95x` (`12.08x` combined).
- `W5` (`proxy :8443` TLS): `331,059 => 217,362 => 38,417 req/s`. `SMP=1` explains `1.52x`;
  virtualization + `smoltcp` explain `5.66x` (`8.62x` combined).
- Pure `slirp4netns` (`port_handler=slirp4netns`, no `rootlessport` TCP proxy bypass) still
  achieved `194,154 req/s` on `W4` (`6.20x` GranOS) and `168,570 req/s` on `W5` (`4.39x` GranOS) at
  `14.1 MiB` total host RSS.

#### GranOS PVH vs Linux 6.16.0 KVM baseline (same initramfs, TAP)

| Workload | Linux 6.16 KVM (`SMP=2`, `offloads=off`) | Linux 6.16 KVM (`SMP=2`, `offloads=on`) | Asterinas PVH (`SMP=1`, `offloads=off`) | Asterinas PVH (`SMP=2`) |
| --- | --- | --- | --- | --- |
| `W1` `app /health` `-c 1` | `10,801` (`0.086`/`0.127`) | `11,266` (`0.082`/`0.127`) | `12,961` (`0.072`/`0.127`) | `6,936` (`0.137`/`0.255`) |
| `W1` `app /health` `-c 16` | `14,956` (`1.06`/`2.05`) | `22,635` (`0.702`/`2.05`) | `14,152` (`1.13`/`2.05`) | PANIC (`#4434`, err=16) |
| `W3` `app 64 KiB` `-c 16` | `5,320` (`348.7 MB/s`) | `5,571` (`365.1 MB/s`) | `4,812` (`315.4 MB/s`, `424.2` peak) | PANIC (`#4434`) |
| `W4` `proxy :8080` `-c 16` | `83,857` (`0.185`/`0.511`) | `82,754` (`0.187`/`0.511`) | `392`** (`40.81`/`65.54`) => `31,297` | `391`** (`40.84`/`65.54`) |
| `W5` `proxy :8443` TLS `-c 16` | `60,554` (`0.260`/`0.511`) | `59,734` (`0.262`/`0.511`) | `37,348` (`0.425`/`0.511`) | `59,280`* (`0.265`/`0.511`) |
| `W6` `stack /health` `-c 1` | `6,866` (`0.139`/`0.255`) | `6,119` (`0.156`/`0.255`) | `7,857` (`0.120`/`0.255`) | `5,837` (`0.164`/`0.255`) |
| `W6` `stack /health` `-c 16` | `17,690` (`0.899`/`4.10`) | `16,217` (`0.981`/`4.10`) | `15,650` (`1.02`/`2.05`) | `16,094`* (`0.989`/`4.10`) |
| `W7a` `stack 4 KiB hit` `-c 16` | `49,840` (`0.317`/`1.02`) | `53,019` (`0.298`/`0.511`) | `32,078` (`0.495`/`1.02`) | PANIC (`#4434`) |

`*` Asterinas `SMP=2` panics across `5/10` sustained workload cells and `6/6` sustained `stack`
sweeps (`#4434`), and `SMP=4` panics immediately on CPU 2. Note also that default musl `mallocng`
contention penalized 2-CPU Linux VM `app` cells above (see Section 4).
`**` Baseline `W4` ran before enabling cleartext `TCP_NODELAY` on the proxy listener; enabling
`TCP_NODELAY` jumped Asterinas `SMP=1` `W4` `79.8x` from `392` to `31,297 req/s` (see Section 3).

### 3. Accepted vs rejected QEMU, kernel, and initramfs ablations

Every optimization candidate was measured independently before deciding whether to ship it in `gran`
or `gran-init`.

| Candidate | Measured Result | Disposition |
| --- | --- | --- |
| Cleartext `TCP_NODELAY` on proxy `:8080` | `W4` jumped `79.8x-80.3x`: `392 => 31,297-31,495 req/s` (`40.81 => 0.505-0.507 ms` mean), eliminating `smoltcp` Nagle + Linux host 40 ms Delayed ACK stalls | **ACCEPTED** (essential for guest HTTP listeners) |
| Stripped `q35` (`sata=off,smbus=off,hpet=off,graphics=off,usb=off,vmport=off,dump-guest-core=off` + `-nodefaults -no-user-config -serial stdio -boot menu=off,strict=on`) | `proxy` `512M` boot `299.74 => 251.27 ms` (`-48.47 ms`), QEMU RSS `-14.2 MiB`; `stack` `1024M` boot `359.83 => 312.44 ms` (`-47.39 ms`), RSS `-14.0 MiB`; `0` panics | **ACCEPTED** (default in `gran`) |
| Uncompressed slim `.cpio` default | Saves `563.6 ms` (`stack`) to `693.6 ms` (`app`) on Asterinas boot; switching `proxy` from the combined `53.4 MiB` `.cpio` to a slim `10.7 MiB` image at `2048M` (`10.5` / `53.3 MiB` post-opt) cuts idle QEMU RSS `-40.3%` (`314.7 => 187.9 MiB`) | **ACCEPTED** (default in `gran`) |
| Right-sized per-mode RAM (`512M` `probe`/`exec`, `1024M` `service`) | `512M` runs slim `proxy` at `161.8 MiB` idle / `167.8 MiB` post-load RSS; `1024M` avoids `512M` load pressure on heavy apps | **ACCEPTED** (default in `gran`) |
| `gran-init` fast `1/2/5/10/25 ms` poll ladder + parallel spawn + `TcpListener::bind` interface detection | Eliminates all 7 failing `SIOCSIF*`/`SIOCADDRT` ioctls on Asterinas; cuts guest ready time to `2 ms` (`probe`), `21-28 ms` (`proxy`), `37-44 ms` (`app`), `59-72 ms` (`stack`) | **ACCEPTED** (default in `gran-init`) |
| TAP `vhost=off` + 2-core host pinning (`--pin-cpus 0-1`) on `SMP=1` | Beats `vhost=on` by `+14.1%` (`W4`), `+1.5%` (`W5`), `+3.4%` (`W1`) and edges SLIRP (`+14.8%` `W1`, lower p99) | **ACCEPTED** (`--vhost false` default + `--pin-cpus`) |
| Native `-cpu host` vs `Icelake-Server,+x2apic` | `+29.9%` `W1` RPS (`10,869 => 14,115`), `-21.7 ms` boot, `0` CPUID mismatch warnings | **ACCEPTED** (default under KVM) |
| Suppressing per-request `ttyS0` access logs (`warn` level) | `82.7x-199.2x` speedup on `proxy` (`190 => 37,843 req/s` `W5`) and `13.8x-22.6x` on `app` (`361 => 8,158 req/s` `W2`; `8.2x-13.2x` on Linux KVM too) | **ACCEPTED** (document `warn` logging) |
| `-bios qboot.rom` on `q35` PVH | **PANIC** at `t=0.002 s` in `virtio/src/transport/pci/common_cfg.rs:34` (`qboot` omits `q35` virtio-pci BAR setup); `bios-256k.bin` gave zero gain over default SeaBIOS | **REJECTED** |
| QEMU `microvm` machine | Crashes ACPI init at `2048M` (lacks `max-ram-below-4g`); at `4096M` `virtio-mmio`, boots `45-100 ms` faster but drops all external TAP RX traffic (`0` completed; missed RX IRQs) | **REJECTED** |
| `256M` guest RAM (`max-ram-below-4g=128M`) | **KVM CRASH**: `XEN_ELFNOTE_PHYS32_ENTRY` (`0x08001238`) exceeds `128M` low RAM | **REJECTED** (enforced `>= 512M` in `gran`) |
| `kernel-irqchip=on` vs `kernel-irqchip=split` | `0` panics, slightly slower (`W4` `31,130` vs `31,436`, `W1` `14,809` vs `15,158 req/s`) | **REJECTED** (keep `split`) |
| Single-core host pin (`--pin-cpus 0`) for `SMP=1` + TAP `vhost=off` | `-30.6%` to `-46.7%` regression (`W4` `21,866` vs `31,495`, `W5` `20,691` vs `38,787`, `W1` `10,138` vs `15,699 req/s`) from KVM vCPU / QEMU TAP I/O contention on one core | **REJECTED** (`gran` emits warning) |
| Dropping `earlycon` on Asterinas cmdline | Silences all `ttyS0` markers (`GRAN_READY`, `GRAN_PROBE`, `GRAN_RSS`, panics); `loglevel=off` gives zero speedup | **REJECTED** |
| Checking `uname.sysname == "Asterinas"` | Dead check: Asterinas v0.19.0 reports `sysname="Linux"`, `release="5.13.0"` for ABI compatibility | **REJECTED** (use `TcpListener::bind`) |

### 4. Static-musl Rust allocator study (`mallocng` vs `mimalloc` vs `tikv-jemallocator` vs `glibc`)

During multi-tier benchmarking, the multi-threaded static-musl `app` server (Tokio/Axum) exhibited
a severe scaling regression on multi-core hosts under musl's default `mallocng` allocator (`-60%`
when uncapping from 2 CPUs to 16 threads). A controlled native Linux shootout compared five builds
of the exact same Rust HTTP server (`rustc 1.100.1`, `--profile release-fast`, plus an
`opt-level="z"` dynamic glibc reference) across `120` throughput cells (`0` errors) and a `60 s`
mixed-load soak + `30 s` idle cooldown on a no-swap host (`0 B` swap).

#### Throughput (median RPS, `mean`/`p99` ms)

| Endpoint and Concurrency | Mode | `musl-mallocng` | `musl-mimalloc 0.1.52` | `musl-jemalloc 0.8.0` | `glibc 2.43` (`opt=3`) | `glibc 2.43` (`opt=z`) | `jemalloc / mallocng` |
| --- | --- | --- | --- | --- | --- | --- | ---: |
| `/health` `-c 16` | Pinned 2-CPU | `50,649` (`0.31`/`0.51`) | `178,093` (`0.09`/`0.26`) | `182,000` (`0.08`/`0.26`) | `159,388` (`0.10`/`0.26`) | `136,476` (`0.11`/`0.26`) | `3.59x` |
| `/health` `-c 64` | Pinned 2-CPU | `57,565` (`1.11`/`2.05`) | `178,294` (`0.35`/`1.02`) | `183,937` (`0.34`/`1.02`) | `161,701` (`0.39`/`1.02`) | `137,284` (`0.46`/`1.02`) | `3.20x` |
| `4 KiB` `-c 16` | Pinned 2-CPU | `22,234` (`0.72`/`2.05`) | `43,779` (`0.36`/`1.02`) | `42,528` (`0.37`/`1.02`) | `37,384` (`0.42`/`2.05`) | `31,066` (`0.51`/`2.05`) | `1.91x` |
| `64 KiB` `-c 64` | Pinned 2-CPU | `20,190` (`1,323 MB/s`) | `33,038` (`2,165 MB/s`) | `37,244` (`2,441 MB/s`) | `25,250` (`1,655 MB/s`) | `28,566` (`1,872 MB/s`) | `1.84x` |
| `/health` `-c 16` | Uncapped 16-thr | `21,755` (`0.72`/`2.05`) | `243,440` (`0.06`/`0.26`) | `244,927` (`0.06`/`0.26`) | `226,529` (`0.06`/`0.26`) | `193,434` (`0.07`/`0.26`) | `11.26x` |
| `/health` `-c 64` | Uncapped 16-thr | `21,853` (`2.91`/`8.19`) | `313,933` (`0.17`/`0.51`) | `290,394` (`0.19`/`1.02`) | `288,086` (`0.19`/`0.51`) | `263,049` (`0.20`/`0.51`) | `13.29x` |
| `/ready` `-c 64` | Uncapped 16-thr | `21,765` (`2.92`/`8.19`) | `315,105` (`0.17`/`0.51`) | `312,214` (`0.17`/`0.51`) | `294,977` (`0.18`/`0.51`) | `272,458` (`0.20`/`0.51`) | `14.34x` |
| `4 KiB` `-c 64` | Uncapped 16-thr | `15,941` (`4.00`/`16.38`) | `98,316` (`0.61`/`2.05`) | `93,856` (`0.63`/`2.05`) | `87,224` (`0.69`/`2.05`) | `81,655` (`0.75`/`2.05`) | `5.89x` |
| `64 KiB` `-c 64` | Uncapped 16-thr | `15,074` (`988 MB/s`) | `77,612` (`5,086 MB/s`) | `84,749` (`5,554 MB/s`) | `79,898` (`5,236 MB/s`) | `65,526` (`4,294 MB/s`) | `5.62x` |

Across all 24 endpoint/concurrency cells, `tikv-jemallocator 0.8.0` beat `opt-level=z` glibc on
`24/24` cells and `opt-level=3` glibc on `23/24` cells (`12/12` pinned 2-CPU, `11/12` uncapped;
`-1.7%` only on uncapped `64 KiB -c 1`). On pinned 2-CPU blocking file-I/O bursts, `mimalloc`
spiked to `254.1 MiB` RSS across `420` threads, while `tikv-jemallocator` held `307` threads at
`57.0 MiB` post-load RSS (`2.76x` lower than `glibc` `157.6 MiB` and `4.46x` lower than `mimalloc`).

#### 60 s mixed-load soak (`-c 32`) + 30 s idle cooldown (0 B swap, `0` errors)

Three concurrent streams (`/health` `c=12`, `4 KiB` `c=10`, `64 KiB` `c=10`) ran for `60 s`
uncapped, followed by `30 s` idle cooldown sampled every `5 s` from `/proc/<pid>/status`:

| Metric | `musl-jemalloc` (`tikv-jemallocator 0.8.0`) | `musl-mimalloc` (`mimalloc 0.1.52`) | `glibc 2.43` (`ptmalloc2`, `opt=z`) |
| --- | --- | --- | --- |
| Total Requests (`60 s`) | `9,665,676` (`161,095 req/s`, `+67.4%` vs `glibc`) | `8,061,066` (`134,351 req/s`) | `5,775,621` (`96,260 req/s`) |
| Total Bytes Served | `116.0 GiB` | `93.4 GiB` | `64.4 GiB` |
| Idle RSS (`t=-1 s`) | `43.1 MiB` (`44,180 KiB`) | `58.4 MiB` (`59,772 KiB`) | `36.7 MiB` (`37,616 KiB`) |
| Peak Load RSS / `VmHWM` | `76.4 MiB` / `78.6 MiB` | `124.4 MiB` / `130.9 MiB` | `79.8 MiB` / `79.8 MiB` |
| Steady Load (`t=10..60 s`) | Flat plateau `69.6-72.1 MiB` | Upward climb `118.7-124.4 MiB` (`119.3 => 123.4 MiB` at `t=10 => 60 s`) | Monotonic climb `67.1 => 79.8 MiB` |
| End-of-Load RSS (`t=60 s`) | `72.0 MiB` (`73,756 KiB`) | `123.4 MiB` (`126,400 KiB`) | `79.8 MiB` (`81,752 KiB`) |
| End-of-Cooldown RSS (`t=90 s`) | `51.7 MiB` (`52,908 KiB`, settled by `t=75 s`) | `126.9 MiB` (`129,960 KiB`, grew during cooldown) | `79.5 MiB` (`81,360 KiB`) |
| Reclaimed in `30 s` Cooldown | **`20.4 MiB` (`20,848 KiB`, `70.5%` of load growth)** | `0.0%` (`+3.5 MiB` / `+3,560 KiB` cooldown growth) | `0.4 MiB` (`392 KiB`, `0.9%` of load growth) |

Recommendation for static-musl Rust services targeting GranOS or `FROM scratch` containers: gate
`tikv-jemallocator` under `[target.'cfg(target_env = "musl")'.dependencies]`. Avoid `mimalloc` on
memory-constrained or no-swap hosts where thread bursts and `0.0%` cooldown reclamation risk OOM.

### 5. Host-Guest IPC, Read-Only Input Disk, and Outbound Networking Probes

Measured on the same `x86_64` bare-metal Linux testbed (`QEMU 10.2.1` KVM, Asterinas v0.19.0
`6b1ee839` PVH, `SMP=1`, `512M`, stripped `q35`, slim `1,424,884 B` / `1.36 MiB` uncompressed
`.cpio`). IPC and read-only disk probes ran completely network-free (`--net none` / `-nic none`).

#### Host-guest IPC: `AF_VSOCK` vs `virtio-console` vs second ISA serial

Each working transport exchanged a `4,096 B` JSON request and a `102,400 B` (`100 KiB`) JSON
response with 4-byte big-endian length framing and exact SHA-256 verification on every round:

| Transport and Configuration | Status | Connect (ms) | Median RTT [min, max] (ms) | Throughput | Peak Host QEMU RSS | Caveats |
| --- | --- | ---: | --- | ---: | ---: | --- |
| **`AF_VSOCK`** host => guest (`vhost-vsock-pci`, `guest-cid=3`, `:5555`) | `5/5` x2 runs PASS | `0.097-0.099` | `3.03-3.15` `[1.18, 5.79]` (r0 `1.18-1.41`) | `32.2-33.5 MiB/s` | `130,656 KiB` (`127.6 MiB`) | Zero log leakage; guest read `4-19 us`, write `13-247 us`; total VM `482.0-494.8 ms` |
| **`AF_VSOCK`** guest => host (`VMADDR_CID_HOST=2`, `:5556`) | `5/5` x2 runs PASS | `0.090-0.094` | `3.13-3.77` (r0 `1.11-2.12`) | `27.0-32.5 MiB/s` | - | Zero log leakage; total VM `376.0-433.3 ms` |
| **`AF_VSOCK`** modern-only flags (`event_idx=off,indirect_desc=off,queue_reset=off`) | `5/5` PASS | `0.075-0.099` | `3.27-3.31` | `30.7-31.1 MiB/s` | - | Matches `--vsock-cid` device string emitted by `gran` |
| **`AF_VSOCK`** 25-round credit-window stress (`2,662,400 B` / `2.54 MiB`) | `25/25` PASS | - | `4.19` `[1.97, 5.45]` | `23.58 MiB/s` agg. | - | `107.68 ms` total incl. SHA-256 + JSON parse; zero credit stalls |
| `virtio-console` (`/dev/hvc0`, raw mode `cfmakeraw`, default modern flags) | `5/5` PASS | - | `49.53-51.16` `[40.88, 53.22]` | `~2.0 MiB/s` | `130,156 KiB` (`127.1 MiB`) | `11,651 B` (~`11.6 kB`) kernel boot log leakage; 1-byte RX IRQ bottleneck |
| `virtio-console` (`event_idx=off,indirect_desc=off,queue_reset=off`) | `5/5` PASS | - | `40.85-49.25` `[39.03, 51.31]` | `2.06-2.49 MiB/s` | - | Single port only (no `VIRTIO_CONSOLE_F_MULTIPORT`); guest read `33.7-50.4 ms` |
| Second ISA serial (`/dev/ttyS1`, COM2 `0x2f8` IRQ 3) | FAIL (unsupported) | - | - | - | - | `/dev/ttyS1` absent (`ENOENT`); manual `mknod` (`4,65`) fails open with `ENODEV` |

Key IPC findings:

- **`AF_VSOCK` is the clear host-guest IPC primitive:** `13x-17x` faster than `virtio-console`
  (`1.18-3.31 ms` round-0/median RTT vs `40.85-51.16 ms`), `31-34 MiB/s` stream throughput,
  sub-`100 us` connect, multi-connection/multi-port clean binary streams, zero kernel console
  contamination, works with `--net none`, and requires only host access to `/dev/vhost-vsock`
  (same `kvm` group boundary as `/dev/kvm`).
- **`virtio-console` (`/dev/hvc0`) bottlenecks confirmed in Asterinas v0.19.0 source:** (1)
  `aster_console` broadcasts `11,651 B` of kernel boot output and ANSI banner onto every registered
  console including `/dev/hvc0` even with `console=ttyS0`; (2) the `virtio-console` driver posts
  1-byte (`0..1`) RX descriptors, generating `4,096` virtqueue IRQs for `4 KiB` of host => guest
  input (`~80-120 KiB/s` ceiling, while guest => host TX batches 4 KiB pages in `0.17-0.54 ms`).
- **Second serial (`/dev/ttyS1`) unsupported:** Asterinas v0.19.0 initializes only COM1 (`SERIAL0`
  => `/dev/ttyS0`, minor `64`).

#### Read-only `ext2` input disk (`--ro-disk`) vs pure in-RAM `--net none` `exec`

5 sequential cold runs each (`1.36 MiB` `.cpio`, `SMP=1`, `512M`, `-nic none`, host peak RSS from
`wait4(2)` `ru_maxrss`):

| Configuration (5 cold runs each) | Integrity / Write Guard | Mount / Work Median (ms) | Start => `GRAN_READY` Median [min, max] (ms) | Start => Power-Off Median [min, max] (ms) | Peak Host QEMU RSS Median (max) |
| --- | --- | --- | --- | --- | ---: |
| Pure in-RAM `--net none` `exec` (`64 KiB` SHA-256) | `5/5` exact SHA-256 | Work `0.37` (guest `boot_ms` `12`) | `329.21` `[322.11, 344.24]` | `355.43` `[349.46, 369.51]` | `129,676 KiB` / `126.64 MiB` (`126.75 MiB`) |
| `--ro-disk` `16 MiB` `ext2` (`MS_RDONLY` at `/input`, `64 KiB` + `1 MiB` SHA-256) | `5/5` exact SHA-256; `5/5` `EROFS` (`errno=30`); host image SHA-256 unchanged | Mount `8.41` `[8.39, 8.52]`; read+hash `16.28` `[15.40, 23.98]` (guest `boot_ms` `33-41`) | `351.23` `[350.05, 370.94]` | `383.87` `[373.94, 404.92]` (`390.19` w/ off-flags) | `133,336 KiB` / `130.21 MiB` (`130.57 MiB`) |

Attaching, mounting `MS_RDONLY`, and hashing `1.06 MiB` from a `16 MiB` read-only `ext2` image adds
only `+28.4 ms` wall-clock and `+3.57 MiB` peak host RSS over pure in-RAM `--net none` execution.

Two critical implementation constraints were verified during the probe:

- **QEMU 10.2.1 syntax:** `-device virtio-blk-pci,...,readonly=on` fails at startup with
  `Property 'virtio-blk-pci.readonly' not found`; `readonly=on` must be placed on `-drive`
  (`-drive file=<path>,format=raw,cache=none,if=none,id=ro0,readonly=on`).
- **Mandatory guest `MS_RDONLY`:** Mounting `/dev/vda` with `flags=0` on a QEMU `readonly=on` drive
  succeeds in Asterinas v0.19.0 and allows writes into guest page cache without returning `EROFS`
  (leaving the host file unmodified). `gran-init` therefore passes `libc::MS_RDONLY` unconditionally
  and fails closed on any non-zero `mount(2)` return. During `power_off()`/`sync()`, Asterinas
  v0.19.0 may still log benign writeback `IoError` lines when flushing `ext2` read metadata against
  QEMU's `readonly=on` drive; guest write syscalls return `EROFS` (`errno=30`) and the host image
  remains byte-identical.

#### Outbound TAP and rootless SLIRP (`--net user`) networking probes

| Scenario | Cold Connect / Request (ms) | Warm 2nd Request (ms) | Notes |
| --- | --- | --- | --- |
| Outbound TAP (`10.0.2.2` in isolated netns, flushed ARP, distinct ports) | Connect `701.0-701.8`; HTTP 200 `701.5-702.4` (`703.92` from `GRAN_READY`) | Connect `0.054-0.065`; HTTP 200 `0.230-0.276` (`0.109` warm) | Identical to inbound TAP control (`703.01-705.08 ms`); `smoltcp` cold-ARP + SYN retransmit |
| Outbound TAP reusing same host `IP:port` across rapid back-to-back VMs | Req 1 `1,408.0-1,409.4`; Req 2 `704.3-704.6` | - | Asterinas ephemeral source ports start deterministically at `32769` on every boot, colliding with host `TIME_WAIT` |
| Rootless SLIRP (`--net user`, outbound to `10.0.2.2`, zero `ip netns`/TAP) | `GRAN_READY` => HTTP 200 `703.92-704.07` (guest connect `702.0-709.3`) | Connect `0.076-0.424` | Same ~`701-705 ms` cold-ARP symmetry as TAP |
| Rootless SLIRP DNS (`10.0.2.3:53`) + public HTTP (`example.com`) | musl `getaddrinfo()` fails in `15-38 us` (`EADDRNOTAVAIL`); raw UDP bound to `10.0.2.15:0` resolves in `5.77` | DNS `0.434`; public HTTP 200 `7.87-8.09` (TCP connect `1.68-2.17`) | musl binds UDP DNS sockets to `0.0.0.0:0` (`asterinas/asterinas#264`) |

Because `--net user` previously bound `127.0.0.1:18080-:8080` unconditionally, concurrent rootless
SLIRP guests collided with `EADDRINUSE`; `gran` now binds zero host ports under `--net user` unless
`--hostfwd` is passed explicitly.

### 6. Measurement scope and limitations

- **Coarse latency buckets and closed-loop concurrency:** Historical multi-tier HTTPS/HTTP runs
  used a closed-loop concurrency harness with power-of-two microsecond histogram buckets (`127 us`,
  `255 us`, `511 us`, `1.02 ms`, `2.05 ms`, `4.10 ms`, `8.19 ms`, `16.38 ms`), introducing up to
  `2x` upper-bound quantization on p99 and closed-loop coordinated omission. (`gran bench` records
  exact unbucketed microsecond samples.)
- **HTTP/1.1 keep-alive only:** Benchmarks held persistent keep-alive connections; TLS 1.3
  handshake rates, HTTP/2 multiplexing, and WAN packet-loss behavior over `smoltcp` (without
  TSO/GSO/checksum offloads) were not exercised.
- **RAM-only static fixtures:** Guest workloads served static fixtures from initramfs with
  in-memory state; `virtio-blk` + unjournaled `ext2` database I/O was not benchmarked.
- **CPU frequency governor:** Runs executed under the host's default `powersave` governor, which
  explains occasional 10-30 ms run-to-run cold-boot jitter.

### 7. Reproducible commands

Run on an `x86_64` Linux host with `/dev/kvm`, QEMU `10.2+`, and `iproute2`:

    # 1. Build gran-init (static musl) and gran CLI
    just build-init-musl
    cargo build --locked --release -p gran

    # 2. Build uncompressed initramfs with your static-musl HTTP server and generic bench fixtures
    target/release/gran build-initramfs \
      --init target/x86_64-unknown-linux-musl/release/gran-init \
      --app /path/to/your-static-musl-server \
      --with-bench-fixtures \
      --output /var/tmp/gran-service.cpio

    # 3. Create an isolated network namespace + TAP interface
    sudo ip netns add gran-bench
    sudo ip -n gran-bench link set lo up
    sudo ip -n gran-bench tuntap add dev tap-gran0 mode tap
    sudo ip -n gran-bench addr add 10.0.2.2/24 dev tap-gran0
    sudo ip -n gran-bench link set tap-gran0 up

    # 4. Measure cold boot-to-ready (GranOS PVH vs Linux 6.16)
    sudo ip netns exec gran-bench target/release/gran run \
      --kernel-kind gran-pvh \
      --kernel /var/tmp/gran-lab/upstream-asterinas/target/osdk/asterinas/asterinas-osdk-bin.elf \
      --initrd /var/tmp/gran-service.cpio \
      --accel kvm --machine q35 --cpus 1 --pin-cpus 0-1 \
      --net tap --tap-ifname tap-gran0 --vhost false --offloads off \
      --mode service --cmdline GRAN_READY_URL=http://10.0.2.15:8080/health \
      --exit-after-ready --json

    # 5. Boot guest in serving mode (omit --exit-after-ready), then benchmark from CPUs 4-7
    sudo ip netns exec gran-bench taskset -c 4-7 target/release/gran bench \
      --label w1-health-c16 --tier gran-smp1 \
      --url http://10.0.2.15:8080/health \
      --concurrency 16 --duration-secs 5 --warmup-duration-secs 2 --rounds 3 \
      --assert-status 200 --json-out /tmp/w1-gran.json

    target/release/gran compare --baseline /tmp/w1-linux.json --candidate /tmp/w1-gran.json

    # 6. Clean up network namespace
    sudo ip netns del gran-bench
