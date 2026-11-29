---
name: dpc-rust-nix
description: >-
  Apply Rust + Nix + Crane build-performance guidance when editing flake.nix,
  Cargo profiles, source filters, dependency caching, or CI gates.
---

# Rust and Nix Build Performance

Modeled on `Kodylow/replmail` and Flakebox/Crane conventions.

## Keep the Feedback Loop Incremental

- Use `cargo gc` inside `nix develop` (or the host dev shell) for fast edit/check/test cycles.
- Reserve `nix build` and `nix flake check` for reproducible release packages and CI gates.
- Never hardcode developer home paths, host library paths, or invented `flake.lock` hashes. Generate `flake.lock` with `nix flake lock` on a Nix-enabled machine.

## Explicit Source Filtering & Crane Artifact Reuse

- `flake.nix` uses an explicit `builtins.path` filter (`Cargo.toml`, `Cargo.lock`, `deny.toml`, `.cargo/`, `crates/**`) so edits to `eval/`, `mobile/`, `macos/`, or docs do not invalidate Rust builds.
- Include every compile-time asset (`crates/skymux-client/src/flight_deck.html` via `include_str!`, `crates/skymux-ffi/include/skymux.h`) in the source filter.
- Share `craneLib.buildDepsOnly` (`native-deps`) across `skymux`, `clippy`, and workspace checks so third-party crates compile once.
- Always measure performance on `--release`, never on unoptimized dev/CI profiles.
