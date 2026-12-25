#!/usr/bin/env bash
# Downloads the published measurements and turns them into recordings: eval/recordings/fetch.sh SOURCES OUT
# The plane recordings are already in this folder. This adds the ones whose licences don't let us keep them here.
set -euo pipefail
sources="$1" out="$2" here="$(cd "$(dirname "$0")" && pwd)"
mkdir -p "$sources"
while read -r name repository commit; do
  [ -d "$sources/$name/.git" ] || git init -q "$sources/$name"
  export GIT_LFS_SKIP_SMUDGE=1
  git -C "$sources/$name" fetch -q --depth 1 "https://github.com/$repository" "$commit"
  git -C "$sources/$name" checkout -q --detach "$commit"
done <<'SOURCES'
geo_to_leo comnetsAD/From_GEO_to_LEO_IMC2025 673ef9b0f19137a8815052905a1d043fedaed9fe
autobahn sys-uos/Starlink-on-the-Autobahn 2eec78c93b65f61970f91e1541d603453f3dce4b
sparktraces hkust-spark/SparkTraces 35fd82ddfe3cb164a279af9ef2cb52ba736ea1f1
mahimahi ravinet/mahimahi f1346c38c415abfc98626dd82450f49a57033603
SOURCES
python3 -I "$here/convert.py" "$sources" "$out"
