#!/usr/bin/env bash
# Builds every image that devices are told to believe, from the commit it is listed under, and
# compares the hashes. Needs Nix, an Intel or AMD computer with Linux, the repository's
# history and an up-to-date origin/main.
set -euo pipefail
cd "$(dirname "$0")/.."
list=crates/skymux-net/src/sealed_images.json
export NIX_CONFIG="experimental-features = nix-command flakes"

wrong=0
while read -r commit; do
  # Not from this change: a commit that a later one undoes would be missing from its comparison.
  if ! git merge-base --is-ancestor "$commit" origin/main; then
    echo "$commit: not on main"
    wrong=1
    continue
  fi
  image=$(nix build --no-link --print-out-paths "git+file://$PWD?rev=$commit#sealed-express-image")
  hashes='[.PCR0, .PCR1, .PCR2]'
  listed=$(jq -r --arg commit "$commit" ".images[] | select(.commit == \$commit) | $hashes" "$list")
  built=$(jq -r ".images[0] | $hashes" "$image/trust.json")
  if [[ $listed == "$built" ]]; then
    echo "$commit: the hashes match"
  else
    echo "$commit: listed $listed but built $built"
    wrong=1
  fi
done < <(jq -r '.images[].commit' "$list")
exit "$wrong"
