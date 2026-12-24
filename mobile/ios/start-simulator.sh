#!/usr/bin/env bash
set -euo pipefail

# Create an iPhone simulator, start it in the background and print its id (macOS with Xcode).
# A new simulator takes about four minutes to start, so CI does this before it compiles anything.

device="$(xcrun simctl list devices available -j | plutil -extract devices json -o - - |
  grep -oE '"name" ?: ?"iPhone [0-9]+"' | head -1 | cut -d'"' -f4)"
udid="$(xcrun simctl create skymux-screenshots "${device:?no iPhone simulator is installed}")"
xcrun simctl boot "$udid"
echo "$udid"
