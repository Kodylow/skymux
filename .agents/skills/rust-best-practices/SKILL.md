---
name: rust-best-practices
description: >-
  Write idiomatic, robust, zero-warning Rust in SkyMux. Trigger on any Rust
  crate, async transport, protocol codec, FFI boundary, test, or Cargo.toml edit.
---

# Rust Best Practices (SkyMux)

Drawn from the Google Rust Style Guide, the Rust API Guidelines, Effective Rust and the Pragmatic Rust Guidelines.

## Core Principles

- **Make invalid states unrepresentable.** Use enums, newtypes, and fallible constructors instead of loose booleans or comment-only invariants.
- **No panics on untrusted network or FFI input.** Never `.unwrap()` or `.expect()` on framed bytes, peer headers, DNS lookups, or C pointers. Return `Result` or explicit C error codes (`skymux_last_error()`).
- **Strict FIFO ordering on multiplexed streams.** Never split a single stream's `DATA` and `FIN` across priority queues in a way that lets `FIN` overtake `DATA`.
- **Safe FFI boundaries (`skymux-ffi`).** Validate every incoming `*const c_char` for NULL and UTF-8; return heap strings only via `CString::into_raw` paired with `skymux_free_string`.
- **Preserve E2E TLS & default-deny SSRF.** `:1080` SOCKS5 and `:8080` HTTP CONNECT never terminate origin TLS. `EgressPolicy` blocks loopback, RFC1918, CGNAT (`100.64.0.0/10`), link-local/cloud metadata (`169.254.0.0/16`), IPv6 ULA/link-local, and IPv4-mapped IPv6 by default.

## Async and Hot Paths

- **Give every queue a limit** and decide what happens when it is full. An unlimited one turns a slow reader into memory growth.
- **Never hold a lock across `.await`.** Take what you need, drop the guard, then wait.
- **Every task has an owner that stops it.** Keep the `JoinHandle` or a cancellation signal; a detached task outlives its connection.
- **Assume any `.await` inside `select!` can be cancelled.** Partly read frames belong in the struct, not in a local variable.
- **On the per-frame path, pass `Bytes`** instead of copying into a new `Vec`. Measure with the `skymux-eval` skill before adding complexity for speed.

## Data Layout

For whatever exists once per frame, stream or connection:

- **Find it by a key, not a hash.** `skymux_proto`'s `Slots` hands out keys that find a value with one array read and never match a later one. Keep `HashMap` where the peer chooses the key, with its default hasher.
- **Keep what is scanned together in one `Vec`,** and store the answer a scan needs instead of working it out for every row.
- **Box what is rarely there,** such as state for opening a stream. Keep short lists inline with `SmallVec`.
- **Give idle things small buffers** and grow them when data flows. Hand a buffer on instead of joining it into another.
- **Install the allocator users get in a benchmark.** On Linux the `skymux` command uses mimalloc. The system's own, above all musl's, gives very different numbers.

## Errors, Types and Lints

- Use `anyhow` with `.context(...)` in the CLI. Give library crates error types a caller can match on.
- Prefer a two-variant enum to a `bool` parameter in a shared function.
- Write a `// SAFETY:` comment on every `unsafe` block, saying why it is sound.
- Fix a lint rather than silence it. If it is wrong for one item, use `#[expect(lint, reason = "...")]` on that item.
- Redact tokens and keys in `Debug`, logs and error text.

## Before Handing Back Code

Run the checks in `AGENTS.md`.
