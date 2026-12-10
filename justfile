# SPDX-FileCopyrightText: Copyright 2026 Alexander Orlov <info@lifub.com>

set positional-arguments

# Format check, clippy, and unit tests across the workspace.
check: fmt-check clippy test

# Verify formatting.
fmt-check:
    cargo fmt --check

# Apply rustfmt across the workspace.
fmt:
    cargo fmt

# Run unit tests across all targets with the committed lockfile.
test:
    cargo test --locked --all-targets

# Run clippy with warnings denied across all targets.
clippy:
    cargo clippy --locked --all-targets -- -D warnings

# Inspect local host readiness (QEMU, KVM, vhost-net, vhost-vsock, mke2fs, openssl, rustup).
doctor:
    cargo run --locked -p gran -- doctor

# Build static x86_64-unknown-linux-musl gran-init binary for the initramfs.
build-init-musl:
    cargo build --locked --release -p gran-init --target x86_64-unknown-linux-musl

# Run a GranOS or Linux guest via `gran run`.
run *args:
    cargo run --locked -p gran -- run "$@"

# Forward arbitrary subcommands to `gran`.
ctl *args:
    cargo run --locked -p gran -- "$@"
