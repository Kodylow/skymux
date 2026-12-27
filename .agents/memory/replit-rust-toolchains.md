---
name: Replit Rust toolchains
description: Compatibility pitfalls when updating Rust inside this imported Nix environment.
---

A successful rustup installation does not establish that a toolchain can execute
in this environment. Check `rustc --version` before relying on it. Rust 1.97.0
works with `GLIBC_TUNABLES=glibc.rtld.optional_static_tls=131072` in the Replit
Nix runtime; the smaller configured reserve makes its compiler driver fail to
load.

**Why:** The downloaded Rust 1.100.1 stable toolchain installed successfully but
failed to load its compiler driver with “cannot allocate memory in static TLS
block.” Rust 1.89.0 executed successfully in the same environment. The original
Nix Rust 1.88 could not build the upstream cargo-gc helper because its minimum
supported Rust version was 1.89.

**How to apply:** Pin the compiler to the repository's exact toolchain version,
set the static-TLS reserve in the Replit setup before invoking Rust tools, and
verify that `rustc --version` executes after installation. Do not assume the
rolling stable channel works merely because rustup downloaded it. Keep project
tool installations under the ignored workspace cache so they survive sandbox
restarts without entering Git history.

**Why:** The Replit startup compiler can build the web service but is too old for the mobile tunnel crate. Rolling stable can also introduce new Clippy diagnostics not present with the repository pin.
