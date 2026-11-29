#!/usr/bin/env bash
set -euo pipefail
# ==============================================================================
# SkyMux Flight-Day Setup (Linux VPS + macOS/Linux/Windows Laptop + Android/iOS)
# ==============================================================================
#
# 1) ON YOUR GROUND VPS (Ubuntu/Debian, port 443 open):
#    ./skymux keygen --out-dir ./pki --san <YOUR_VPS_IP_OR_DOMAIN>
#    sudo ./skymux relay \
#      --listen 0.0.0.0:443 \
#      --ca-cert ./pki/ca.crt \
#      --cert ./pki/relay.crt \
#      --key ./pki/relay.key
#
#    Copy ONLY {ca.crt, client.crt, client.key} to your laptop & phone!
#
# 2) ON YOUR ANDROID PHONE TODAY (ZERO ROOT, ZERO PLAY STORE WAIT — Termux):
#    pkg install rust git openssl
#    git clone <your-skymux-repo> && cd skymux && cargo build --release --bin skymux
#    ./target/release/skymux client \
#      --relay <YOUR_VPS_IP>:443 \
#      --server-name <YOUR_VPS_IP_OR_DOMAIN> \
#      --ca-cert ~/pki/ca.crt --cert ~/pki/client.crt --key ~/pki/client.key \
#      --carriers 8 --control-listen 127.0.0.1:19840
#    Then in Android Wi-Fi settings -> Proxy -> Proxy Auto-Config:
#      http://127.0.0.1:19840/proxy.pac
#
# 3) CABIN HUB MODE (LAPTOP SHARES SKYMUX TO BOTH ANDROID & IPHONE WITH ZERO PHONE INSTALL):
#    ./target/release/skymux client \
#      --relay <YOUR_VPS_IP>:443 \
#      --server-name <YOUR_VPS_IP_OR_DOMAIN> \
#      --ca-cert ~/pki/ca.crt --cert ~/pki/client.crt --key ~/pki/client.key \
#      --lan-share
#    Open http://<LAPTOP_LAN_IP>:19840 on your phone to see the Flight Deck & /proxy.pac URL!
echo "See comments in deploy/flight-day-setup.sh for 60-second VPS, Android Termux, and Cabin Hub commands."
