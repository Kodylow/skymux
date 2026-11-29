#!/usr/bin/env bash
# Source this file from the repository root before using the newer Rust tools.
export RUSTUP_HOME="$PWD/.cache/rustup"
export PATH="$PWD/.cache/tools/bin:$PATH"
if ! command -v rustup >/dev/null 2>&1; then
  echo "rustup is required; install the rustup Nix dependency." >&2
  return 1
fi
toolchain_cargo="$(rustup which --toolchain 1.89.0 cargo)" || return 1
toolchain_bin="${toolchain_cargo%/*}"
export PATH="$toolchain_bin:$PATH"
unset toolchain_bin toolchain_cargo
