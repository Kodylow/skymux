#!/usr/bin/env bash
set -euo pipefail

# Build the SkyMux iPhone app (macOS with Xcode 26, Rust, and `brew install xcodegen`).
#   ./mobile/ios/build-app.sh project   make SkyMux.xcodeproj, to open in Xcode
#   ./mobile/ios/build-app.sh check     build for iPhone without signing, and check the result
#   ./mobile/ios/build-app.sh archive   make a signed build/export/SkyMux.ipa. Nothing is uploaded.
#
# archive needs APPLE_TEAM_ID, and an Apple account signed in to Xcode.
# SKYMUX_BUILD overrides the build number, which the App Store requires to go up with every upload.

cd "$(dirname "$0")"
command="${1:-}"
case "$command" in project | check | archive) ;; *) sed -n '4,11p' "$0" | cut -c3-; exit 2 ;; esac
command -v xcodegen >/dev/null || { echo "error: run 'brew install xcodegen' first" >&2; exit 1; }

SKYMUX_VERSION="$(../../scripts/version.sh)"
if [ -z "${SKYMUX_BUILD:-}" ]; then
  if [ "$command" = archive ] && [ "$(git rev-parse --is-shallow-repository)" = true ]; then
    echo "error: this clone has no full history to count for the build number. Set SKYMUX_BUILD." >&2
    exit 1
  fi
  SKYMUX_BUILD="$(git rev-list --count HEAD)"
fi
export SKYMUX_VERSION SKYMUX_BUILD

if [ "$command" = archive ]; then
  : "${APPLE_TEAM_ID:?set APPLE_TEAM_ID to the 10-character team ID from developer.apple.com/account}"
fi

# Only Xcode's own runs need the engine for the simulator.
[ "$command" = project ] || export SKYMUX_IOS_TARGETS=aarch64-apple-ios
./build-ios-xcframework.sh
xcodegen generate --spec project.yml

# Apple rejects an upload when a binary calls one of these and the privacy manifest gives no reason.
# https://developer.apple.com/documentation/bundleresources/app-privacy-configuration/nsprivacyaccessedapitypes/nsprivacyaccessedapitype
check_privacy_manifest() {
  local bundle="$1" binary symbols manifest failed=0
  binary="$bundle/$(plutil -extract CFBundleExecutable raw "$bundle/Info.plist")"
  symbols="$(nm -u "$binary")"
  manifest="$(plutil -convert xml1 -o - "$bundle/PrivacyInfo.xcprivacy")"
  need() {
    local found
    found="$(grep -E "^ *($2)\$" <<<"$symbols" | tr -d ' ' | paste -sd ' ' -)" || return 0
    echo "$(basename "$bundle"): $1 ($found)"
    grep -q "NSPrivacyAccessedAPICategory$1<" <<<"$manifest" && return 0
    echo "error: PrivacyInfo.xcprivacy does not declare $1" >&2
    failed=1
  }
  need UserDefaults '_OBJC_CLASS_\$_NSUserDefaults'
  need FileTimestamp '_(stat|fstat|lstat|fstatat|f?getattrlist|getattrlistat|getattrlistbulk|NSFile(Creation|Modification)Date|NSURL(Creation|ContentModification)DateKey)'
  need SystemBootTime '_mach_absolute_time'
  need DiskSpace '_(statfs|statvfs|fstatfs|fstatvfs|NSFileSystem(Free)?Size|NSURLVolume(Available|Total)Capacity.*Key)'
  return "$failed"
}

case "$command" in
  project)
    echo "Open mobile/ios/SkyMux.xcodeproj and choose your team under Signing & Capabilities for every target."
    ;;
  check)
    xcodebuild -project SkyMux.xcodeproj -scheme SkyMux -configuration Release \
      -destination 'generic/platform=iOS' -derivedDataPath build/check -quiet \
      CODE_SIGNING_ALLOWED=NO build
    app=build/check/Build/Products/Release-iphoneos/SkyMux.app
    tunnel="$app/PlugIns/PacketTunnel.appex"
    express="$app/PlugIns/ExpressAction.appex"
    for bundle in "$app" "$tunnel" "$express"; do
      [ "$(plutil -extract CFBundleShortVersionString raw "$bundle/Info.plist")" = "$SKYMUX_VERSION" ]
      [ "$(plutil -extract CFBundleVersion raw "$bundle/Info.plist")" = "$SKYMUX_BUILD" ]
      check_privacy_manifest "$bundle"
    done
    [ "$(plutil -extract NSExtension.NSExtensionPrincipalClass raw "$tunnel/Info.plist")" = PacketTunnel.PacketTunnelProvider ]
    [ "$(plutil -extract NSExtension.NSExtensionPrincipalClass raw "$express/Info.plist")" = ExpressAction.ActionHandler ]
    [ -f "$express/Action.js" ]
    plutil -extract CFBundleIcons.CFBundlePrimaryIcon.CFBundleIconName raw "$app/Info.plist" >/dev/null
    echo "Built SkyMux $SKYMUX_VERSION ($SKYMUX_BUILD), $(du -sh "$app" | cut -f1 | tr -d ' ') unsigned"
    ;;
  archive)
    rm -rf build/SkyMux.xcarchive build/export
    xcodebuild -project SkyMux.xcodeproj -scheme SkyMux -configuration Release \
      -destination 'generic/platform=iOS' -archivePath build/SkyMux.xcarchive \
      -allowProvisioningUpdates DEVELOPMENT_TEAM="$APPLE_TEAM_ID" archive
    options="$(mktemp)"
    trap 'rm -f "$options"' EXIT
    plutil -create xml1 "$options"
    plutil -insert method -string app-store-connect "$options"
    plutil -insert destination -string export "$options"
    plutil -insert teamID -string "$APPLE_TEAM_ID" "$options"
    xcodebuild -exportArchive -archivePath build/SkyMux.xcarchive -exportPath build/export \
      -exportOptionsPlist "$options" -allowProvisioningUpdates
    echo "Made mobile/ios/build/export/SkyMux.ipa, version $SKYMUX_VERSION ($SKYMUX_BUILD)"
    ;;
esac
