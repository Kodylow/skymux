#!/usr/bin/env bash
# Builds every image that devices are told to believe, from the commit it is listed under, and
# compares the hashes. Needs Nix, an Intel or AMD computer with Linux, and the repository's history.
set -euo pipefail
cd "$(dirname "$0")/.."
list=crates/skymux-net/src/sealed_images.json
export NIX_CONFIG="experimental-features = nix-command flakes"

wrong=0
while read -r commit; do
  # What is listed must have been reviewed and merged, or be in this change.
  git merge-base --is-ancestor "$commit" HEAD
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
