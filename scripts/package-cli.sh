#!/usr/bin/env bash
# Build the skymux CLI for one target and pack it for a GitHub release.
#
#   scripts/package-cli.sh [target]     defaults to this machine's target
#
# Writes dist/skymux-v<version>-<target>.tar.gz and a matching .sha256. The Homebrew formula and
# `cargo binstall` both depend on these names, so change them together. Publishes nothing.
#
#   CARGO         build command (default: cargo; use "cross" or "cargo zigbuild" to cross-compile)
#   SKYMUX_BIN    pack this already-built binary instead of building one
set -euo pipefail
cd "$(dirname "$0")/.."

version="$(scripts/version.sh)"
target="${1:-$(rustc -vV | awk '/^host:/ { print $2 }')}"
name="skymux-v$version-$target"
max_bytes=7200000

binary="${SKYMUX_BIN:-}"
if [[ -z "$binary" ]]; then
  # Word splitting is wanted: CARGO may be "cargo zigbuild".
  read -ra cargo <<<"${CARGO:-cargo}"
  if [[ "${#cargo[@]}" -eq 1 ]]; then cargo+=(build); fi
  "${cargo[@]}" --profile dist --locked -p skymux --target "$target"
  binary="${CARGO_TARGET_DIR:-target}/$target/dist/skymux"
fi

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/$name" dist
install -m 0755 "$binary" "$stage/$name/skymux"
install -m 0644 LICENSE README.md CHANGELOG.md THIRD_PARTY_LICENSES.md "$stage/$name/"

tar -C "$stage" -cf - "$name" | gzip -9 >"dist/$name.tar.gz"
cd dist
# People download this over plane Wi-Fi, where a megabyte can take ten seconds. If something worth
# its size goes over the limit, raise the limit in the same change.
size="$(wc -c <"$name.tar.gz")"
if ((size > max_bytes)); then
  echo "package-cli: $name.tar.gz is $size bytes, over the limit of $max_bytes" >&2
  exit 1
fi
if command -v sha256sum >/dev/null; then
  sha256sum "$name.tar.gz" >"$name.tar.gz.sha256"
else
  shasum -a 256 "$name.tar.gz" >"$name.tar.gz.sha256"
fi
cat "$name.tar.gz.sha256"
