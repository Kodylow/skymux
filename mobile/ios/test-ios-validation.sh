#!/usr/bin/env bash
set -euo pipefail

# Run the SkyMux iOS validation & Keychain credential store SwiftPM test suite.
# Works on macOS (Xcode / Swift 5.9+ toolchain) and Linux (Swift 5.9+ toolchain with SwiftPM).

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
cd "$SCRIPT_DIR"

if ! command -v swift >/dev/null 2>&1; then
  echo "error: swift toolchain not found in PATH. Install Xcode (macOS) or Swift 5.9+ (Linux)." >&2
  exit 1
fi

if ! swift test --help >/dev/null 2>&1; then
  echo "error: 'swift test' (SwiftPM) is not available in this Swift installation." >&2
  echo "Run this script on macOS with Xcode Command Line Tools or a full Swift 5.9+ toolchain." >&2
  exit 1
fi

echo "==> Running SkyMux iOS validation SwiftPM test suite (mobile/ios)"
swift test "$@"
