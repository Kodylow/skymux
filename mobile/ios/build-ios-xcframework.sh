#!/usr/bin/env bash
set -euo pipefail

# Build the Rust engine for iPhone and the Apple silicon simulator as SkyMuxFFI.xcframework
# (macOS with Xcode). SKYMUX_IOS_TARGETS=aarch64-apple-ios builds it for iPhone alone.
# SKYMUX_PROFILE=dev skips optimization, for a build nobody will use.

cd "$(dirname "$0")/../.."
read -ra targets <<<"${SKYMUX_IOS_TARGETS:-aarch64-apple-ios aarch64-apple-ios-sim}"
rustup target add "${targets[@]}"
profile="${SKYMUX_PROFILE:-release}"
folder="${profile/#dev/debug}" # Cargo's own exception.

# Matches the deployment target in project.yml. Without it, C code is built for the SDK's newest iOS.
export IPHONEOS_DEPLOYMENT_TARGET=15.0

headers="$(mktemp -d)"
trap 'rm -rf "$headers"' EXIT
cp crates/skymux-ffi/include/skymux.h "$headers/"
# Lets Swift find the library as `import SkyMuxFFI`.
cat > "$headers/module.modulemap" <<'MAP'
module SkyMuxFFI {
    header "skymux.h"
    export *
}
MAP

libraries=()
for target in "${targets[@]}"; do
  cargo rustc --locked --profile "$profile" -p skymux-ffi --lib --crate-type staticlib --target "$target"
  libraries+=(-library "target/$target/$folder/libskymux_ffi.a" -headers "$headers")
done

rm -rf mobile/ios/SkyMuxFFI.xcframework
xcodebuild -create-xcframework "${libraries[@]}" -output mobile/ios/SkyMuxFFI.xcframework
