#!/usr/bin/env bash
set -euo pipefail
# Build the Google Play upload (.aab). Uploads nothing.
# Signing: set ANDROID_KEYSTORE_PATH, ANDROID_KEYSTORE_PASSWORD, ANDROID_KEY_ALIAS and
# ANDROID_KEY_PASSWORD to the upload key. Without them the bundle is unsigned and Play rejects it.
cd "$(dirname "$0")"

./build-android-lib.sh
./gradlew bundleRelease -Pskymux.play=true

AAB="$PWD/app/build/outputs/bundle/release/app-release.aab"
./verify-play-requirements.sh "$AAB"
if [ -z "${ANDROID_KEYSTORE_PATH:-}" ]; then
  echo "WARNING: no upload key configured, so this bundle is unsigned." >&2
elif [[ "$(jarsigner -verify "$AAB" 2>&1)" != *"jar verified."* ]]; then
  # jarsigner exits 0 for an unsigned file, so check what it says.
  echo "ERROR: $AAB is not signed with the upload key" >&2
  exit 1
fi
echo "Google Play bundle: $AAB"
