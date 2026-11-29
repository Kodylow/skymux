#!/usr/bin/env bash
set -euo pipefail
# Requires: rustup target add aarch64-linux-android x86_64-linux-android && cargo install cargo-ndk
cd "$(dirname "$0")/../.."
cargo ndk \
  -t arm64-v8a \
  -t x86_64 \
  -o mobile/android/app/src/main/jniLibs \
  build --release -p skymux-ffi
echo "Built Android libskymux_ffi.so into mobile/android/app/src/main/jniLibs/"
