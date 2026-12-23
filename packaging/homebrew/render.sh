#!/usr/bin/env bash
# Print the Homebrew formula for the current version, using the checksums in dist/.
#
#   packaging/homebrew/render.sh > skymux.rb
#
# Run it after scripts/package-cli.sh has produced all four archives (or after downloading them and
# their .sha256 files from the GitHub release into dist/). Commit the result as Formula/skymux.rb in
# the tap repository; it does not belong in this one.
set -euo pipefail
cd "$(dirname "$0")/../.."

version="$(scripts/version.sh)"
template="$(<packaging/homebrew/skymux.rb.in)"
template="${template//@VERSION@/$version}"

for target in aarch64-apple-darwin x86_64-apple-darwin aarch64-unknown-linux-gnu x86_64-unknown-linux-gnu; do
  file="dist/skymux-v$version-$target.tar.gz.sha256"
  [[ -f "$file" ]] || { echo "render.sh: missing $file" >&2; exit 1; }
  read -r sum _ <"$file"
  [[ "$sum" =~ ^[0-9a-f]{64}$ ]] || { echo "render.sh: no SHA-256 in $file" >&2; exit 1; }
  template="${template//@SHA256_$target@/$sum}"
done
printf '%s\n' "$template"
