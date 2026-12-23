#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
source scripts/replit-env.sh

if command -v cargo-gc >/dev/null 2>&1; then
  cargo gc build --release --bin skymux --bin skymux-dev
else
  cargo build --release --bin skymux --bin skymux-dev
fi

exec ./target/release/skymux-dev replit-run
