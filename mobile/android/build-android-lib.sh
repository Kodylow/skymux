#!/usr/bin/env bash
set -euo pipefail
# Requires: rustup target add aarch64-linux-android x86_64-linux-android && cargo install cargo-ndk
#
# Fast local loop (one ABI, incremental, unoptimized):
#   SKYMUX_ABIS=arm64-v8a SKYMUX_PROFILE=dev ./build-android-lib.sh
#   ./gradlew installDebug -Pskymux.abis=arm64-v8a
cd "$(dirname "$0")/../.."

PROFILE="${SKYMUX_PROFILE:-release}"
OUT_DIR=mobile/android/app/src/main/jniLibs
TARGET_ARGS=()
for abi in ${SKYMUX_ABIS:-arm64-v8a x86_64}; do
  TARGET_ARGS+=(-t "$abi")
done

# 16 KB ELF page alignment, required by Google Play for apps targeting Android 15+.
export RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-Wl,-z,max-page-size=16384 -C link-arg=-Wl,-z,common-page-size=16384"

# Set here, not in the workspace profile, so desktop builds keep their faster link.
if [ "$PROFILE" = release ]; then
  export CARGO_PROFILE_RELEASE_LTO=fat
  export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1
  # Smaller download. Ciphers are hand-written assembly, so they keep their speed.
  export CARGO_PROFILE_RELEASE_OPT_LEVEL=s
fi

# Drop libraries from earlier runs so a skipped ABI cannot ship a stale engine.
rm -rf "$OUT_DIR"
cargo ndk --platform 29 "${TARGET_ARGS[@]}" -o "$OUT_DIR" \
  build --profile "$PROFILE" -p skymux-ffi
echo "Built Android libskymux_ffi.so ($PROFILE) into $OUT_DIR/"
