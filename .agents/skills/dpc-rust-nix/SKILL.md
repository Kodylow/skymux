---
name: dpc-rust-nix
description: >-
  Change the Nix build safely. Use when editing flake.nix, its source filter,
  Crane dependency caching or the Rust toolchain it selects.
---

# Rust with Nix and Crane

Edit and test with Cargo inside `nix develop`. Use `nix build` and `nix flake check` to prove that a
release can be reproduced.

- **Source filter.** `flake.nix` lists the files the Rust build may see, so an edit to docs or mobile
  code rebuilds nothing. When you add an `include_str!`, `include_bytes!` or `#[path]` that points
  outside `crates/`, add that exact file to the filter. Add files, not whole folders: whatever Nix
  copies into its store stays there, including a stray credential.
- **Dependencies once.** The package and Clippy share one `buildDepsOnly` result. Keep their
  profile, features and target the same, or each compiles its own dependencies.
- **Tests in the sandbox.** They get only the tools you list and no network beyond loopback. Declare
  each command a test runs.
- **Toolchain.** Pin an exact Rust version. A floating `stable` changes the lints and the build
  without a commit.
- **Lock file.** Create and update `flake.lock` with `nix flake lock`. Never write a hash by hand.
- **Moving a binary.** A Nix-built program can point at libraries in `/nix/store`. Check with `ldd`
  before you copy it to a machine without Nix.

Profile and build-speed changes belong to the `dev-loop` skill.
