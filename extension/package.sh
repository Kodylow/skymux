#!/usr/bin/env bash
# Packs the browser extension into one zip, ready for the Chrome Web Store or Edge Add-ons.
# The version comes from Cargo.toml, like every other SkyMux download.
#
#   extension/package.sh [output.zip]
set -euo pipefail
cd "$(dirname "$0")/.."

version="$(./scripts/version.sh)"
out="$(realpath -m "${1:-target/skymux-read-ahead-v$version.zip}")"
folder="$(mktemp -d)"
trap 'rm -rf "$folder"' EXIT

cp -R extension/*.js extension/popup.html extension/popup.css extension/icons LICENSE "$folder"
sed "s/\"version\": \"[^\"]*\"/\"version\": \"$version\"/" extension/manifest.json >"$folder/manifest.json"
grep -q "\"version\": \"$version\"" "$folder/manifest.json"

mkdir -p "$(dirname "$out")"
rm -f "$out"
(cd "$folder" && zip -qrX "$out" .)
echo "$out"
