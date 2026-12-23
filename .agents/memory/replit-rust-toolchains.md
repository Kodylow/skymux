---
name: Replit Rust toolchains
description: Compatibility pitfalls when updating Rust inside this imported Nix environment.
---

A successful rustup installation does not establish that a toolchain can execute
in this environment. Check `rustc --version` before relying on it.

**Why:** The downloaded Rust 1.100.1 stable toolchain installed successfully but
failed to load its compiler driver with “cannot allocate memory in static TLS
block.” Rust 1.89.0 executed successfully in the same environment. The original
Nix Rust 1.88 could not build the upstream cargo-gc helper because its minimum
supported Rust version was 1.89.

**How to apply:** Preserve the known-compatible toolchain until deliberately
testing an upgrade. Do not assume the rolling stable channel works merely
because rustup downloaded it. Keep project tool installations under the ignored
workspace cache so they survive sandbox restarts without entering Git history.

The loader error has a known workaround: reserve more static TLS space with
`GLIBC_TUNABLES=glibc.rtld.optional_static_tls=131072` before starting `rustc`. It let a newer
toolchain run in another Replit workspace. It has not been tried in this one, so check
`rustc --version` with it set before you raise the pinned version.
