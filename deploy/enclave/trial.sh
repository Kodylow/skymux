#!/usr/bin/env bash
# Runs on a fresh AWS server from trial.yaml: builds the sealed image, starts it in a Nitro Enclave,
# loads pages through it, and prints a short report. Everything else goes to the error output.
set -euo pipefail
commit=$1
export HOME=/root
cd /root
step() { echo "== $(date -u +%T) $*" >&2; }

step "install the tools"
dnf install -y aws-nitro-enclaves-cli git jq tar xz >&2
curl -fsSL https://nixos.org/nix/install -o nix-install
sh nix-install --daemon --yes >&2
set +u; . /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh; set -u
export NIX_CONFIG="experimental-features = nix-command flakes"

step "build the image and the program"
source=github:Kodylow/skymux/$commit
nix build "$source#sealed-express-image" -o image >&2
nix build "$source#sealed-express" -o program >&2
skymux=program/bin/skymux

step "start the enclave"
# The program and its browser stay in the enclave's memory, so it needs room for both.
# Building leaves the memory in small pieces, and an enclave needs large ones.
sync
echo 3 > /proc/sys/vm/drop_caches
echo 1 > /proc/sys/vm/compact_memory
printf 'memory_mib: 4096\ncpu_count: 2\n' > /etc/nitro_enclaves/allocator.yaml
systemctl enable --now nitro-enclaves-allocator.service >&2
"$skymux" sealed-bridge --enclave 16 >&2 &
enclave=(--eif-path image/sealed-express.eif --enclave-cid 16 --memory 4096 --cpu-count 2)
show_console() {
  step "start it again so that its own messages can be read"
  nitro-cli terminate-enclave --all >&2 || true
  timeout 60 nitro-cli run-enclave "${enclave[@]}" --debug-mode --attach-console 2>&1 | tail -n 40 >&2 || true
}
nitro-cli run-enclave "${enclave[@]}" >&2 || { show_console; exit 1; }
nitro-cli describe-enclaves > enclave.json
jq . enclave.json >&2

step "connect through a relay"
# A relay that readers may not use for plain Express, so every page below is a sealed one.
SKYMUX_AUTH_TOKEN=$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')
export SKYMUX_AUTH_TOKEN
"$skymux" relay --listen 127.0.0.1:5000 --sealed-express 127.0.0.1:8445 >&2 &
sleep 2
"$skymux" connect --relay http://127.0.0.1:5000 --http-listen 127.0.0.1:8080 \
  --sealed-express image/trust.json >&2 &
sleep 20

echo "Version: $commit"
echo "Enclave: $(jq -r '.[0] | "\(.State), flags \(.Flags), \(.MemoryMiB) MB"' enclave.json)"
echo "Hashes the device believes: $(jq -c '.images[0] | map_values(.[:16])' image/trust.json)"
loaded=0
for site in https://en.wikipedia.org/wiki/Satellite https://www.gnu.org/philosophy/free-sw.html \
  https://www.rust-lang.org/ https://news.ycombinator.com/ https://react.dev/learn; do
  result=$(curl -sS --max-time 60 --noproxy '*' -H 'Sec-Fetch-Dest: document' -G -o page.html \
    -w '%{http_code}, first byte %{time_starttransfer} s, all %{time_total} s, %{size_download} bytes' \
    --data-urlencode "url=$site" http://127.0.0.1:8080/page) || result="failed: $result"
  echo "$site: $result"
  case $result in 200*) loaded=$((loaded + 1)) ;; esac
done
echo "Loaded $loaded of 5 sealed pages."
[ "$loaded" -ge 3 ] || { show_console; exit 1; }
