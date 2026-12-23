#!/usr/bin/env bash
set -euo pipefail

# Verify that the R8-minified release APK preserves dev.skymux.engine.SkyMuxBridge
# and all native JNI methods required by libskymux_jni.so.

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
APK_PATH="${1:-$SCRIPT_DIR/app/build/outputs/apk/release/app-release-unsigned.apk}"
if [ ! -f "$APK_PATH" ] && [ -f "$SCRIPT_DIR/app/build/outputs/apk/release/app-release.apk" ]; then
  APK_PATH="$SCRIPT_DIR/app/build/outputs/apk/release/app-release.apk"
fi

if [ ! -f "$APK_PATH" ]; then
  echo "ERROR: Release APK not found at $APK_PATH" >&2
  exit 1
fi

SDK="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
DEXDUMP=""
if [ -n "$SDK" ]; then
  DEXDUMP="$(ls -1 "$SDK"/build-tools/*/dexdump 2>/dev/null | sort -V | tail -n 1 || true)"
fi
if [ -z "$DEXDUMP" ] && command -v dexdump >/dev/null 2>&1; then
  DEXDUMP="$(command -v dexdump)"
fi

if [ -z "$DEXDUMP" ]; then
  echo "ERROR: dexdump not found (set ANDROID_HOME or install Android build-tools)" >&2
  exit 1
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

unzip -q "$APK_PATH" 'classes*.dex' -d "$TMP_DIR"
DUMP_FILE="$TMP_DIR/dexdump.txt"
: > "$DUMP_FILE"
for dex in "$TMP_DIR"/classes*.dex; do
  "$DEXDUMP" -d "$dex" >> "$DUMP_FILE"
done

# Extract only the dev.skymux.engine.SkyMuxBridge class section from dexdump output.
BRIDGE_SECTION="$TMP_DIR/bridge.txt"
awk '
  /Class descriptor[[:space:]]*:[[:space:]]*'\''Ldev\/skymux\/engine\/SkyMuxBridge;'\''/ { found = 1 }
  found && /^Class #[0-9]+/ && NR > 1 { exit }
  found { print }
' "$DUMP_FILE" > "$BRIDGE_SECTION"

if [ ! -s "$BRIDGE_SECTION" ]; then
  echo "ERROR: Ldev/skymux/engine/SkyMuxBridge; was stripped or renamed by R8 in $APK_PATH" >&2
  exit 1
fi

require_pattern() {
  local label="$1"
  local pattern="$2"
  if ! grep -Eq "$pattern" "$BRIDGE_SECTION"; then
    echo "ERROR: Missing preserved JNI symbol ($label) in $APK_PATH" >&2
    cat "$BRIDGE_SECTION" >&2
    exit 1
  fi
}

require_pattern "INSTANCE field" "name[[:space:]]*:[[:space:]]*'INSTANCE'"
require_pattern "INSTANCE type" "type[[:space:]]*:[[:space:]]*'Ldev/skymux/engine/SkyMuxBridge;'"

check_native_method() {
  local method_name="$1"
  local descriptor="$2"
  if ! awk -v name="$method_name" -v desc="$descriptor" '
    $0 ~ ("name[[:space:]]*:[[:space:]]*\x27" name "\x27") { in_method = 1; has_type = 0; has_native = 0; next }
    in_method && /name[[:space:]]*:/ { in_method = 0 }
    in_method && index($0, desc) > 0 { has_type = 1 }
    in_method && /NATIVE/ { has_native = 1 }
    in_method && has_type && has_native { ok = 1; exit }
    END { exit(ok ? 0 : 1) }
  ' "$BRIDGE_SECTION"; then
    echo "ERROR: Missing native JNI method $method_name with descriptor $descriptor in $APK_PATH" >&2
    cat "$BRIDGE_SECTION" >&2
    exit 1
  fi
}

check_native_method "start" "'(Ljava/lang/String;)I'"
check_native_method "attachTun" "'(ILjava/lang/String;)I'"
check_native_method "statusJson" "'()Ljava/lang/String;'"
check_native_method "diagnosticsJson" "'()Ljava/lang/String;'"
check_native_method "lastError" "'()Ljava/lang/String;'"
check_native_method "networkEvent" "'(I)V'"
check_native_method "stop" "'()V'"
check_native_method "recordWifi" "'(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;'"
check_native_method "recordStep" "'()I'"
check_native_method "stopRecording" "'()V'"

echo "OK: Verified all dev.skymux.engine.SkyMuxBridge JNI symbols are preserved in $APK_PATH"

"$SCRIPT_DIR/verify-play-requirements.sh" "$APK_PATH"
