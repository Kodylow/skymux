#!/usr/bin/env bash
set -euo pipefail

# Download an Android system image and start an emulator named "skymux" with it, for CI (Linux with KVM).
#   start-emulator.sh <system image> [command...]
# The command, if any, runs the emulator, for example as another user. Returns once the emulator runs,
# which is about a minute before Android answers. CI calls this first and builds the app meanwhile.
# The emulator's own output goes to emulator.log.

image="$1"
shift
export PATH="$ANDROID_HOME/emulator:$ANDROID_HOME/platform-tools:$PATH"
export ANDROID_AVD_HOME="$HOME/.android/avd" # The two tools below have different defaults.
mkdir -p "$ANDROID_AVD_HOME"
sudo chmod 666 /dev/kvm

(yes || true) | "$ANDROID_HOME/cmdline-tools/latest/bin/sdkmanager" emulator platform-tools "$image" >/dev/null
echo no | "$ANDROID_HOME/cmdline-tools/latest/bin/avdmanager" create avd -n skymux -k "$image" -d pixel_6
# Some versions of avdmanager can't read "37.0" and write android-0. The emulator then runs the wrong
# graphics code, and Android's display crashes again and again.
platform="$(cut -d';' -f2 <<<"$image")"
sed -i "s/^target=.*/target=$platform/" "$ANDROID_AVD_HOME/skymux.ini"

adb start-server
"$@" "$ANDROID_HOME/emulator/emulator" -avd skymux -no-window -no-audio -no-boot-anim -no-snapshot -partition-size 8192 \
  -gpu swiftshader_indirect -memory 4096 >emulator.log 2>&1 &
sleep 5
[ -d "/proc/$!" ] || { cat emulator.log; exit 1; }
