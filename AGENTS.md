# SkyMux — Agent Engineering Guide

SkyMux is a Rust-native, cross-platform in-flight satellite Wi-Fi accelerator (`crates/skymux-proto`, `skymux-core`, `skymux-relay`, `skymux-client`, `skymux-cli`, `skymux-ffi`) with native mobile bindings (`mobile/android/`, `mobile/ios/`) and a macOS menu-bar app (`macos/SkyMuxMenuBar/`).

## Build & Verification Rules

- **Run Cargo through `cargo gc`:** `cargo gc build`, `cargo gc test`, `cargo gc clippy --all-targets -- -D warnings`, `cargo gc fmt --check`. Project retention settings live in `.cargo/config.toml`.
- **Single local gate:** Run `./scripts/gate.sh` before claiming completion. It checks formatting, Clippy (`-D warnings`), workspace unit + E2E integration tests, release build (CLI + `libskymux_ffi`), the `gcc` C-FFI integration harness (`skymux ffi-check`), and the pure-Rust security gate (`skymux security-check`).
- **Nix builds:** `flake.nix` provides a Crane-cached reproducible release build, `clippy`/`fmt` checks, and `nix develop`. Use incremental `cargo gc` inside the dev shell for edit/test loops; reserve `nix build` / `nix flake check` for reproducible CI verification. Never invent `flake.lock` hashes by hand.
- **GEO benchmark discipline:** Run `./target/release/skymux eval-geo` (implemented in `crates/skymux-eval`) to measure 600 ms GEO satellite performance and blackhole recovery. Never claim a speedup without citing the exact command and measured numbers.
- **Security invariants:** Preserve 100% end-to-end website TLS on `:1080` SOCKS5 and `:8080` HTTP CONNECT. Keep the 1-RTT Zstd Edge Gateway strictly opt-in on `--accel-listen`. Default-deny SSRF (`EgressPolicy`) must block loopback, RFC1918, CGNAT, link-local/metadata, IPv6 ULA/link-local, and IPv4-mapped IPv6 on both tunnel opens and edge requests.

## Repo Skills (`.agents/skills/`)

- `.agents/skills/cargo-gc/SKILL.md` — autocompactable `./target` workflow
- `.agents/skills/rust-best-practices/SKILL.md` — idiomatic Rust, error handling, FFI safety, clippy/fmt hygiene
- `.agents/skills/dpc-rust-nix/SKILL.md` — Nix + Crane + incremental Cargo build performance
- `.agents/skills/skymux-eval/SKILL.md` — locked GEO eval, head-to-head `satmux.py` benchmark suite, and C-FFI/security gates
