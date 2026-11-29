#!/usr/bin/env bash
# Source this file from anywhere in the repository to put the Replit-compatible
# Rust 1.89.0 toolchain and cargo-gc on PATH. On a fresh Replit fork/import
# where .cache/ is empty, this bootstraps both tools automatically.

_skymux_env_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
_skymux_repo_root="$(cd "$_skymux_env_dir/.." && pwd)"
_skymux_toolchain="1.89.0"

export RUSTUP_HOME="$_skymux_repo_root/.cache/rustup"
export PATH="$_skymux_repo_root/.cache/tools/bin:$PATH"

if command -v rustup >/dev/null 2>&1; then
  if ! rustup which --toolchain "$_skymux_toolchain" cargo >/dev/null 2>&1; then
    echo "Bootstrapping Rust $_skymux_toolchain into $RUSTUP_HOME..." >&2
    rustup toolchain install "$_skymux_toolchain" \
      --profile minimal \
      --component clippy,rustfmt || {
      echo "Failed to install Rust $_skymux_toolchain via rustup." >&2
      unset _skymux_env_dir _skymux_repo_root _skymux_toolchain
      return 1
    }
  fi

  _skymux_cargo="$(rustup which --toolchain "$_skymux_toolchain" cargo)" || {
    unset _skymux_env_dir _skymux_repo_root _skymux_toolchain _skymux_cargo
    return 1
  }
  export PATH="${_skymux_cargo%/*}:$PATH"
  unset _skymux_cargo

  if ! command -v cargo-gc >/dev/null 2>&1; then
    echo "Bootstrapping cargo-gc into $_skymux_repo_root/.cache/tools..." >&2
    cargo install --git https://github.com/leostera/cargo-gc --locked \
      --root "$_skymux_repo_root/.cache/tools" || \
      echo "Warning: cargo-gc install failed; continuing with plain cargo." >&2
  fi
else
  echo "Warning: rustup not found; using system cargo ($(command -v cargo || echo missing))." >&2
fi

unset _skymux_env_dir _skymux_repo_root _skymux_toolchain
