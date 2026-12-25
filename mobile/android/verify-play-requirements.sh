#!/usr/bin/env bash
set -euo pipefail
# Check an .apk or .aab against the Google Play rules that can be tested offline:
# 64-bit libraries with 16 KB page alignment and, for an APK, the target API level and size.
# Also checks that the libraries look for each other by name, since a path only exists on the build
# machine.

MIN_TARGET_SDK=36
# People install this over plane Wi-Fi. If something worth its size goes over the limit, raise the
# limit in the same change.
MAX_APK_BYTES=3200000
FILE="${1:?usage: verify-play-requirements.sh <app.apk|app.aab>}"
[ -f "$FILE" ] || { echo "ERROR: not found: $FILE" >&2; exit 1; }

READELF="$(command -v readelf || command -v llvm-readelf || true)"
[ -n "$READELF" ] || { echo "ERROR: readelf not found" >&2; exit 1; }

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
unzip -q "$FILE" '*.so' -d "$TMP"

COUNT=0
while IFS= read -r lib; do
  COUNT=$((COUNT + 1))
  if "$READELF" -dW "$lib" | grep 'NEEDED' | grep '/' >&2; then
    echo "ERROR: ${lib#"$TMP"/} needs a library at a path that phones don't have" >&2
    exit 1
  fi
  aligns="$("$READELF" -lW "$lib" | awk '$1 == "LOAD" { print $NF }')"
  [ -n "$aligns" ] || { echo "ERROR: no LOAD segments in ${lib#"$TMP"/}" >&2; exit 1; }
  for align in $aligns; do
    if [ $((align)) -lt 16384 ]; then
      echo "ERROR: ${lib#"$TMP"/} has a LOAD segment aligned to $align, below 16 KB" >&2
      exit 1
    fi
  done
done < <(find "$TMP" -name '*.so' | sort)
[ "$COUNT" -gt 0 ] || { echo "ERROR: no native libraries in $FILE" >&2; exit 1; }
[ -n "$(find "$TMP" -path '*arm64-v8a/libskymux_ffi.so')" ] || {
  echo "ERROR: arm64-v8a engine missing from $FILE" >&2
  exit 1
}

if [[ "$FILE" == *.apk ]]; then
  SDK="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
  TOOLS="$(ls -1d "$SDK"/build-tools/*/ 2>/dev/null | sort -V | tail -n 1 || true)"
  [ -n "$TOOLS" ] || { echo "ERROR: Android build-tools not found (set ANDROID_HOME)" >&2; exit 1; }
  "${TOOLS}zipalign" -c -P 16 4 "$FILE" || { echo "ERROR: $FILE is not 16 KB zip-aligned" >&2; exit 1; }
  BADGING="$("${TOOLS}aapt2" dump badging "$FILE")"
  TARGET="$(sed -n "s/^targetSdkVersion:'\([0-9]*\)'.*/\1/p" <<<"$BADGING")"
  if [ "${TARGET:-0}" -lt "$MIN_TARGET_SDK" ]; then
    echo "ERROR: targetSdk ${TARGET:-unknown} is below $MIN_TARGET_SDK" >&2
    exit 1
  fi
  if [ "$(wc -c <"$FILE")" -gt "$MAX_APK_BYTES" ]; then
    echo "ERROR: $FILE is $(wc -c <"$FILE") bytes, over the limit of $MAX_APK_BYTES" >&2
    exit 1
  fi
  sed -n '1p' <<<"$BADGING"
fi
echo "OK: $COUNT native libraries are 16 KB aligned in $FILE ($(wc -c <"$FILE") bytes)"
