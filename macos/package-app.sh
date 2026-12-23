#!/usr/bin/env bash
set -euo pipefail

# Put the built Mac app and command line tool into dist/SkyMux.app and
# release-assets/skymux-macos-arm64.zip (macOS). Build both first:
#   cargo build --locked --profile dist --bin skymux
#   swift build -c release --package-path macos/SkyMuxMenuBar
#
# With nothing set, the app is signed ad hoc: it runs on this Mac, and other Macs block the first
# launch. For a download that opens normally, set:
#   APPLE_SIGNING_IDENTITY   "Developer ID Application: NAME (TEAMID)", from the keychain
# and one of these for notarizing:
#   NOTARY_PROFILE           a profile saved with `xcrun notarytool store-credentials`
#   NOTARY_KEY_PATH, NOTARY_KEY_ID, NOTARY_ISSUER_ID   an App Store Connect API key

cd "$(dirname "$0")/.."
app=dist/SkyMux.app
zip=release-assets/skymux-macos-arm64.zip
identity="${APPLE_SIGNING_IDENTITY:-}"

notary=()
if [ -n "$identity" ]; then
  if [ -n "${NOTARY_PROFILE:-}" ]; then
    notary=(--keychain-profile "$NOTARY_PROFILE")
  else
    notary=(--key "${NOTARY_KEY_PATH:?set NOTARY_PROFILE or the three NOTARY_KEY variables}"
      --key-id "${NOTARY_KEY_ID:?}" --issuer "${NOTARY_ISSUER_ID:?}")
  fi
fi

rm -rf "$app" "$zip"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" release-assets
install -m 755 macos/SkyMuxMenuBar/.build/release/SkyMuxMenuBar target/dist/skymux "$app/Contents/MacOS/"
cp THIRD_PARTY_LICENSES.md "$app/Contents/Resources/"

version="$(scripts/version.sh)"
cp macos/Info.plist "$app/Contents/Info.plist"
plutil -replace CFBundleShortVersionString -string "$version" "$app/Contents/Info.plist"
plutil -replace CFBundleVersion -string "$version" "$app/Contents/Info.plist"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir "$work/AppIcon.iconset"
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" macos/AppIcon.png --out "$work/AppIcon.iconset/icon_${size}x${size}.png" >/dev/null
  sips -z $((size * 2)) $((size * 2)) macos/AppIcon.png --out "$work/AppIcon.iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$work/AppIcon.iconset" -o "$app/Contents/Resources/AppIcon.icns"

# Sign from the inside out. Notarizing needs the hardened runtime and a secure timestamp.
sign=(--force --options runtime --sign "${identity:--}")
[ -z "$identity" ] || sign+=(--timestamp)
codesign "${sign[@]}" --identifier dev.skymux.menubar.skymux "$app/Contents/MacOS/skymux"
codesign "${sign[@]}" "$app"
codesign --verify --strict --deep "$app"

if [ -n "$identity" ]; then
  ditto -c -k --keepParent "$app" "$work/notarize.zip"
  # notarytool also exits 0 for a rejected app, so read the status.
  xcrun notarytool submit "$work/notarize.zip" "${notary[@]}" --wait --output-format json | tee "$work/result.json"
  status="$(plutil -extract status raw "$work/result.json")"
  if [ "$status" != Accepted ]; then
    xcrun notarytool log "$(plutil -extract id raw "$work/result.json")" "${notary[@]}" >&2
    exit 1
  fi
  xcrun stapler staple "$app"
  spctl --assess --type execute --verbose "$app"
fi

ditto -c -k --keepParent "$app" "$zip"
echo "Made $zip, version $version, signed ${identity:-ad hoc}"
