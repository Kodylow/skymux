---
name: cargo-gc
description: >-
  Use cargo-gc (https://github.com/leostera/cargo-gc) to keep ./target compact
  across continuous agent builds without sacrificing incremental compilation.
---

# cargo-gc Workflow

Run Cargo through `cargo gc` for all build, test, clippy, and formatting commands:

```sh
cargo gc fmt --all -- --check
cargo gc clippy --workspace --all-targets -- -D warnings
cargo gc test --workspace
cargo gc build --release --workspace
```

Project retention defaults live in `.cargo/config.toml` (`[gc] keep = 4`, `max-size = "10G"`).

## Reclaiming Stale Artifacts

- Preview what would be removed without touching active generations:
  ```sh
  cargo gc --unused --dry-run
  ```
- Reclaim stale artifacts from prior commits/toolchains:
  ```sh
  cargo gc --unused
  ```

Never install `cargo-gc` from crates.io (that name is a placeholder). Install from upstream:
```sh
cargo install --git https://github.com/leostera/cargo-gc --locked
```
