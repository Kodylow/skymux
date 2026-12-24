#!/usr/bin/env bash
# The SkyMux version lives in one place: `[workspace.package] version` in Cargo.toml.
#
#   scripts/version.sh                     print it, e.g. 0.8.0
#   scripts/version.sh --android-code      print the Android versionCode for it, e.g. 800
#   scripts/version.sh --check-tag v0.8.0  fail unless the tag and the changelog match it
#   scripts/version.sh --set 0.8.1         change it (Cargo.toml and Cargo.lock)
set -euo pipefail
cd "$(dirname "$0")/.."

die() { echo "version.sh: $*" >&2; exit 1; }

current() {
  awk '/^\[/ { in_package = ($0 == "[workspace.package]") }
       in_package && /^version = "/ { split($0, part, "\""); print part[2]; exit }' Cargo.toml
}

version="$(current)"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "no X.Y.Z version in Cargo.toml [workspace.package]"

case "${1:-}" in
  "")
    echo "$version"
    ;;
  --android-code)
    IFS=. read -r major minor patch <<<"$version"
    # Two digits each for minor and patch. Must only ever go up, or Android refuses the update.
    (( minor < 100 && patch < 100 )) || die "minor and patch must stay below 100"
    echo $(( major * 10000 + minor * 100 + patch ))
    ;;
  --check-tag)
    tag="${2:?usage: version.sh --check-tag vX.Y.Z}"
    [[ "$tag" == "v$version" ]] || die "tag $tag does not match Cargo.toml version $version"
    grep -qE "^## \[$version\] - [0-9]{4}-[0-9]{2}-[0-9]{2}$" CHANGELOG.md \
      || die "CHANGELOG.md has no dated '## [$version] - YYYY-MM-DD' section"
    echo "$tag matches Cargo.toml and CHANGELOG.md"
    ;;
  --set)
    next="${2:?usage: version.sh --set X.Y.Z}"
    [[ "$next" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "'$next' is not X.Y.Z"
    # The package version, plus the version each SkyMux crate asks of the others.
    NEXT="$next" perl -pi -e '
      $in = ($_ eq "[workspace.package]\n") if /^\[/;
      s/^version = "[^"]+"/version = "$ENV{NEXT}"/ if $in;
      s/^(skymux-[a-z]+ = \{ path = "[^"]+", version = ")[^"]+"/$1$ENV{NEXT}"/;
    ' Cargo.toml
    cargo update --workspace --quiet
    echo "$version -> $(current)"
    ;;
  *)
    die "unknown option $1"
    ;;
esac
