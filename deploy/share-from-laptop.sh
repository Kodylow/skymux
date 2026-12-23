#!/usr/bin/env bash
# Lets phones and tablets on the same network browse through SkyMux on this laptop, with nothing
# installed on them.
#
#   deploy/share-from-laptop.sh
#
# Uses the relay this laptop is paired with, or takes the same arguments as `skymux connect`, such
# as a pairing code. Use a network you control, such as this laptop's own hotspot: the proxy
# password crosses it unencrypted, and many cabin networks stop devices from reaching each other.
set -euo pipefail

skymux=${SKYMUX_BIN:-skymux}
command -v "$skymux" >/dev/null || {
  echo "Can't find the skymux command. Install it, or set SKYMUX_BIN to its path." >&2
  exit 1
}

# This laptop's address on the network it uses now.
address=${SKYMUX_LAN_ADDRESS:-}
if [[ -z $address && $(uname -s) == Darwin ]]; then
  address=$(ipconfig getifaddr "$(route -n get default | awk '/interface:/ { print $2 }')")
elif [[ -z $address ]]; then
  address=$(ip -4 route get 1.1.1.1 | sed -n 's/.* src \([0-9.]*\).*/\1/p')
fi
[[ -n $address ]] || {
  echo "Can't find this laptop's address. Set SKYMUX_LAN_ADDRESS to it." >&2
  exit 1
}

# Sharing also opens the status page to the network, so skymux insists on a password and
# encryption for it. Make both for this run only.
private=$(mktemp -d)
trap 'rm -rf "$private"' EXIT
random() { od -An -N"$1" -tx1 /dev/urandom | tr -d ' \n'; }
"$skymux" keygen --out-dir "$private" --san "$address" >/dev/null
SKYMUX_CONTROL_TOKEN=$(random 32)
password=$(random 6)
export SKYMUX_CONTROL_TOKEN SKYMUX_PROXY_AUTH="skymux:$password"

cat <<EOF

  On the phone, open the Wi-Fi network's settings and set a manual proxy:

    Server    $address
    Port      8080
    Username  skymux
    Password  $password

  Remove the proxy when you're done. Press Ctrl-C here to stop sharing.

EOF
"$skymux" connect "$@" --lan-share \
  --control-tls-cert "$private/relay.crt" --control-tls-key "$private/relay.key"
