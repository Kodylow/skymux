#!/usr/bin/env bash
# Refresh THIRD_PARTY_LICENSES.md, the notices that ship with every SkyMux binary.
#
#   scripts/third-party-licenses.sh           rewrite the file
#   scripts/third-party-licenses.sh --check   fail if it is out of date (run before a release)
#
# Needs cargo-about: cargo install cargo-about --locked --features cli
# It covers the Rust libraries in the CLI, relay and mobile engine.
set -euo pipefail
cd "$(dirname "$0")/.."

fresh="$(mktemp)"
trap 'rm -f "$fresh"' EXIT
cargo about generate --locked --workspace --fail about.hbs >"$fresh"

if [[ "${1:-}" == "--check" ]]; then
  if ! cmp -s "$fresh" THIRD_PARTY_LICENSES.md; then
    echo "THIRD_PARTY_LICENSES.md is out of date; run scripts/third-party-licenses.sh" >&2
    exit 1
  fi
else
  install -m 0644 "$fresh" THIRD_PARTY_LICENSES.md
fi
