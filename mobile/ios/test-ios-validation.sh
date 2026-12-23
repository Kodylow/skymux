#!/usr/bin/env bash
set -euo pipefail

# Test the SkyMux iPhone app.
#   - Any system with Swift 5.9+: unit tests for pairing, credentials, states and the view model.
#   - macOS with Xcode: also type-checks the app and its two extensions against the iOS SDK.
# Extra arguments go to `swift test`.

cd "$(dirname "$0")"

if ! swift test --help >/dev/null 2>&1; then
  echo "error: 'swift test' not found. Install Xcode (macOS) or a Swift 5.9+ toolchain (Linux)." >&2
  exit 1
fi

echo "==> Unit tests"
swift test "$@"

if ! xcrun --sdk iphonesimulator --show-sdk-path >/dev/null 2>&1; then
  echo "==> Skipped the iOS SDK type-check: it needs macOS with Xcode"
  exit 0
fi

typecheck() {
  xcrun --sdk iphonesimulator swiftc -typecheck -swift-version 5 -D DEBUG \
    -target arm64-apple-ios15.0-simulator "$@"
}

echo "==> Type-check the app against the iOS SDK"
app_sources=()
for file in Sky*.swift; do
  app_sources+=("$file")
done
typecheck -parse-as-library "${app_sources[@]}"

echo "==> Type-check the tunnel extension against the iOS SDK"
typecheck -parse-as-library -application-extension -I FFIModule \
  PacketTunnelProvider.swift SkyMuxCredentialStore.swift \
  SkyMuxTunnelManager.swift SkyMuxTunnelSettings.swift

echo "==> Type-check Open in Express against the iOS SDK"
typecheck -parse-as-library -application-extension \
  ExpressAction/ActionHandler.swift SkyMuxCredentialStore.swift SkyMuxExpress.swift \
  SkyMuxNetworkCheck.swift SkyMuxTunnelManager.swift SkyMuxTunnelSettings.swift
