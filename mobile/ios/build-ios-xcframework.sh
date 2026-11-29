#!/usr/bin/env bash
set -euo pipefail
# Run on macOS with Xcode + rustup targets:
#   rustup target add aarch64-apple-ios aarch64-apple-ios-sim aarch64-apple-darwin
cd "$(dirname "$0")/../.."
cargo build --release -p skymux-ffi --target aarch64-apple-ios
cargo build --release -p skymux-ffi --target aarch64-apple-ios-sim

rm -rf mobile/ios/SkyMuxFFI.xcframework
xcodebuild -create-xcframework \
  -library target/aarch64-apple-ios/release/libskymux_ffi.a \
  -headers crates/skymux-ffi/include \
  -library target/aarch64-apple-ios-sim/release/libskymux_ffi.a \
  -headers crates/skymux-ffi/include \
  -output mobile/ios/SkyMuxFFI.xcframework
echo "Created mobile/ios/SkyMuxFFI.xcframework"
