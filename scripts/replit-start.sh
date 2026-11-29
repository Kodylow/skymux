#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
source scripts/replit-env.sh

if command -v cargo-gc >/dev/null 2>&1; then
  cargo gc build --locked --release --bin skymux
else
  cargo build --locked --release --bin skymux
fi

exec python3 scripts/replit-run.py
