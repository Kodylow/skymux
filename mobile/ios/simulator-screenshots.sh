#!/usr/bin/env bash
set -euo pipefail

# Run the real iPhone interface in the simulator and photograph every state (macOS with Xcode).
#   ./mobile/ios/simulator-screenshots.sh [output-folder]
# SKYMUX_SCREENSHOTS=once takes each state once, in light mode, instead of also in dark mode and with
# the largest text.
# The VPN itself cannot run in the simulator, so each state comes from SkyMuxPreview.swift.

cd "$(dirname "$0")"
OUT="${1:-screenshots}"
BUNDLE_ID=dev.skymux.app
WORK="$(mktemp -d)"
APP="$WORK/SkyMux.app"
mkdir -p "$OUT" "$APP"

xcrun --sdk iphonesimulator swiftc -swift-version 5 -D DEBUG -parse-as-library \
  -target "$(uname -m)-apple-ios15.0-simulator" -module-name SkyMux -o "$APP/SkyMux" Sources/{Engine,State,Screens}/*.swift

cp HostApp-Info.plist "$APP/Info.plist"
plutil -replace CFBundleExecutable -string SkyMux "$APP/Info.plist"
plutil -replace CFBundleIdentifier -string "$BUNDLE_ID" "$APP/Info.plist"
plutil -replace CFBundleName -string SkyMux "$APP/Info.plist"
plutil -replace CFBundleDevelopmentRegion -string en "$APP/Info.plist"
plutil -replace CFBundleShortVersionString -string "$(../../scripts/version.sh)" "$APP/Info.plist"
plutil -replace CFBundleVersion -string 1 "$APP/Info.plist"

swiftc -o "$WORK/check" check-screenshots.swift

DEVICE="$(xcrun simctl list devices available -j | plutil -extract devices json -o - - |
  grep -oE '"name" ?: ?"iPhone [0-9]+"' | head -1 | cut -d'"' -f4)"
UDID="$(xcrun simctl create skymux-screenshots "${DEVICE:?no iPhone simulator is installed}")"
cleanup() {
  xcrun simctl delete "$UDID" || true
  rm -rf "$WORK"
}
trap cleanup EXIT

xcrun simctl bootstatus "$UDID" -b
xcrun simctl install "$UDID" "$APP"

shoot() {
  local scene="$1" name="$2"
  xcrun simctl launch --terminate-running-process "$UDID" "$BUNDLE_ID" -SkyMuxPreview "$scene" >/dev/null
  # A busy Mac can take a while to draw the first frame, so wait for the state's own words. If they
  # never come, the report at the end says so.
  for _ in {1..10}; do
    sleep 1
    xcrun simctl io "$UDID" screenshot "$OUT/$name.png" >/dev/null
    if "$WORK/check" "$OUT/$name.png"; then break; fi
  done
}

scenes=(off permission declined connecting on slow sign-in no-internet boost boost-away reconnecting failed server server-error settings saved-pages packing last-trip share-question fix fixed)
appearances=(light dark)
[ "${SKYMUX_SCREENSHOTS:-}" != once ] || appearances=(light)
for appearance in "${appearances[@]}"; do
  xcrun simctl ui "$UDID" appearance "$appearance"
  for scene in "${scenes[@]}"; do
    shoot "$scene" "$scene-$appearance"
  done
done

if [ "${SKYMUX_SCREENSHOTS:-}" != once ]; then
  xcrun simctl ui "$UDID" content_size accessibility-extra-extra-extra-large
  for scene in off failed boost server settings fixed; do
    shoot "$scene" "$scene-largest-text"
  done
fi
echo "Saved screenshots to $OUT"

"$WORK/check" "$OUT"
