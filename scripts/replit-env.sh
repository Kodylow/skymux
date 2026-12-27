#!/usr/bin/env bash
# Source this file from anywhere in the repository to put the Rust 1.97.0
# toolchain and cargo-gc on PATH. On a fresh Replit fork/import
# where .cache/ is empty, this bootstraps both tools automatically.

_skymux_env_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
_skymux_repo_root="$(cd "$_skymux_env_dir/.." && pwd)"
_skymux_toolchain="1.97.0"

# The Replit loader's default static-TLS reserve is too small for rustc 1.97.
export GLIBC_TUNABLES="glibc.rtld.optional_static_tls=131072"

# Releases of cargo-gc up to v0.2 can delete folders outside target/ through a symlink. The revision
# is part of the install path, so changing it here replaces the old copy.
_skymux_gc_rev="d7a3f3ee0a58355f3446161ddebbf3750f772c83"
_skymux_gc_root="$_skymux_repo_root/.cache/cargo-gc-${_skymux_gc_rev:0:12}"

export RUSTUP_HOME="$_skymux_repo_root/.cache/rustup"
export PATH="$_skymux_gc_root/bin:$PATH"

if command -v rustup >/dev/null 2>&1; then
  if ! rustup which --toolchain "$_skymux_toolchain" cargo >/dev/null 2>&1; then
    echo "Bootstrapping Rust $_skymux_toolchain into $RUSTUP_HOME..." >&2
    rustup toolchain install "$_skymux_toolchain" \
      --profile minimal \
      --component clippy,rustfmt || {
      echo "Failed to install Rust $_skymux_toolchain via rustup." >&2
      unset _skymux_env_dir _skymux_repo_root _skymux_toolchain _skymux_gc_rev _skymux_gc_root
      return 1
    }
  fi

  _skymux_cargo="$(rustup which --toolchain "$_skymux_toolchain" cargo)" || {
    unset _skymux_env_dir _skymux_repo_root _skymux_toolchain _skymux_gc_rev _skymux_gc_root _skymux_cargo
    return 1
  }
  export PATH="${_skymux_cargo%/*}:$PATH"
  unset _skymux_cargo

  if ! rustc --version >/dev/null 2>&1; then
    echo "Rust $_skymux_toolchain is installed but its compiler cannot run." >&2
    unset _skymux_env_dir _skymux_repo_root _skymux_toolchain _skymux_gc_rev _skymux_gc_root
    return 1
  fi

  if [ ! -x "$_skymux_gc_root/bin/cargo-gc" ]; then
    echo "Bootstrapping cargo-gc into $_skymux_gc_root..." >&2
    cargo install --git https://github.com/leostera/cargo-gc --rev "$_skymux_gc_rev" --locked \
      --root "$_skymux_gc_root" || \
      echo "Warning: cargo-gc install failed; continuing with plain cargo." >&2
  fi
else
  echo "Warning: rustup not found; using system cargo ($(command -v cargo || echo missing))." >&2
fi

unset _skymux_env_dir _skymux_repo_root _skymux_toolchain _skymux_gc_rev _skymux_gc_root
