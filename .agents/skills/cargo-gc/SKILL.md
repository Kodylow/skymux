---
name: cargo-gc
description: >-
  Keep target/ small with cargo-gc. Use when target/ is too large, the disk is
  full, or cargo gc is missing or needs an update.
---

# cargo-gc

`cargo gc <command>` runs the Cargo command, then deletes build files that no current build uses. It
saves disk, not compile time. Plain `cargo` works everywhere too, and `scripts/gate.sh` falls back to
it.

## Install a version with the safety fixes

```sh
cargo install --git https://github.com/leostera/cargo-gc \
  --rev d7a3f3ee0a58355f3446161ddebbf3750f772c83 --locked
```

Use this commit, the same one `scripts/replit-env.sh` pins, or a later one that you have checked. Versions before 9 December 2026, including the
`v0.2` tag, could delete folders outside `target/`:

- when a program run by `cargo gc test` or `cargo gc run` printed a line that looked like Cargo's log
  ([issue 1](https://github.com/leostera/cargo-gc/issues/1));
- when a folder inside `target/` was a symbolic link
  ([issue 3](https://github.com/leostera/cargo-gc/issues/3)).

`cargo gc --version` does not show the commit. If you don't know which one is installed, install again
with `--force`.

## Use

```sh
cargo gc test --workspace       # any Cargo command
cargo gc --unused --dry-run     # list what is no longer used
cargo gc --unused               # delete it
```

The limits are under `[gc]` in `.cargo/config.toml`. cargo-gc treats files from another Rust version
or another `Cargo.lock` as unused, so give each toolchain its own `--target-dir`. Sharing one makes
them delete each other's builds.
