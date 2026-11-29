#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
if [ -f scripts/replit-env.sh ]; then
  # shellcheck disable=SC1091
  source scripts/replit-env.sh
fi
export PATH="$HOME/.cargo/bin:$PATH"

CARGO_CMD="cargo"
if command -v cargo-gc >/dev/null 2>&1; then
  CARGO_CMD="cargo gc"
fi

echo "==> [1/6] Formatting check ($CARGO_CMD fmt --all -- --check)"
$CARGO_CMD fmt --all -- --check

echo "==> [2/6] Clippy ($CARGO_CMD clippy --workspace --all-targets -- -D warnings)"
$CARGO_CMD clippy --workspace --all-targets -- -D warnings

echo "==> [3/6] Pure-Rust workspace unit + E2E tests ($CARGO_CMD test --workspace)"
$CARGO_CMD test --workspace

echo "==> [4/6] Release build: CLI + libskymux_ffi ($CARGO_CMD build --release --workspace)"
$CARGO_CMD build --release --workspace

echo "==> [5/6] C-FFI integration test (gcc -> libskymux_ffi.so)"
gcc -O2 eval/test_ffi.c -I crates/skymux-ffi/include -L target/release -Wl,-rpath,"$(pwd)/target/release" -lskymux_ffi -o /tmp/skymux_test_ffi
./target/release/skymux ffi-check --harness /tmp/skymux_test_ffi

echo "==> [6/6] Security & resilience gates (skymux security-check)"
./target/release/skymux security-check

echo "ALL SKYMUX GATES PASSED."
