---
name: rust-best-practices
description: >-
  Write idiomatic, robust, zero-warning Rust in SkyMux. Trigger on any Rust
  crate, async transport, protocol codec, FFI boundary, test, or Cargo.toml edit.
---

# Rust Best Practices (SkyMux)

Adapted from the workspace conventions in `Kodylow/replmail` (Google Rust Style Guide, Rust API Guidelines, Effective Rust, Pragmatic Rust Guidelines).

## Core Principles

- **Make invalid states unrepresentable.** Use enums, newtypes, and fallible constructors instead of loose booleans or comment-only invariants.
- **No panics on untrusted network or FFI input.** Never `.unwrap()` or `.expect()` on framed bytes, peer headers, DNS lookups, or C pointers. Return `Result` or explicit C error codes (`skymux_last_error()`).
- **Strict FIFO ordering on multiplexed streams.** Never split a single stream's `DATA` and `FIN` across priority queues in a way that lets `FIN` overtake `DATA`.
- **Safe FFI boundaries (`skymux-ffi`).** Validate every incoming `*const c_char` for NULL and UTF-8; return heap strings only via `CString::into_raw` paired with `skymux_free_string`.
- **Preserve E2E TLS & default-deny SSRF.** `:1080` SOCKS5 and `:8080` HTTP CONNECT never terminate origin TLS. `EgressPolicy` blocks loopback, RFC1918, CGNAT (`100.64.0.0/10`), link-local/cloud metadata (`169.254.0.0/16`), IPv6 ULA/link-local, and IPv4-mapped IPv6 by default.

## Before Handing Back Code

Always run through `cargo gc` (or `./scripts/gate.sh`):

```sh
cargo gc fmt --all -- --check
cargo gc clippy --workspace --all-targets -- -D warnings
cargo gc test --workspace
cargo gc build --release --workspace
```
