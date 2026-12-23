#!/usr/bin/env bash
# Proves on a real Mac that a dead SkyMux never leaves it without internet.
# It changes this Mac's proxy settings and puts them back. Usage: check-crash-safety.sh path/to/skymux
set -euo pipefail

skymux=$1
work=$(mktemp -d)
snapshot="$work/snapshot.json"
pac="http://127.0.0.1:19840/proxy.pac"
helper=""
cleanup() {
  "$skymux" macos-proxy off --snapshot-file "$snapshot" || true
  "$skymux" macos-proxy off || true
  [ -z "$helper" ] || kill -9 "$helper" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT

# Unlike curl, a Foundation program follows the Mac's proxy settings.
cat > "$work/fetch.swift" <<'SWIFT'
import Foundation
let config = URLSessionConfiguration.ephemeral
config.timeoutIntervalForRequest = 15
let start = Date()
let done = DispatchSemaphore(value: 0)
var ok = false
URLSession(configuration: config).dataTask(with: URL(string: "https://www.apple.com/robots.txt")!) { _, response, error in
    ok = (response as? HTTPURLResponse)?.statusCode == 200
    if let error { print("error: \(error.localizedDescription)") }
    done.signal()
}.resume()
done.wait()
print(ok ? "page opened in \(Int(Date().timeIntervalSince(start) * 1000)) ms" : "page did not open")
exit(ok ? 0 : 1)
SWIFT
swiftc -o "$work/fetch" "$work/fetch.swift"

start_helper() {
  "$skymux" connect --direct --socks-listen 127.0.0.1:1080 --http-listen 127.0.0.1:8080 \
    --control-listen 127.0.0.1:19840 > "$work/helper.log" 2>&1 &
  helper=$!
  curl --noproxy '*' -s --retry 20 --retry-connrefused --retry-delay 1 -o /dev/null "$pac"
}
pages() { curl --noproxy '*' -s http://127.0.0.1:19840/status | grep -oE '"total_streams_opened": *[0-9]+' | grep -oE '[0-9]+$'; }
fail() { echo "FAIL: $1"; exit 1; }
uses_skymux() { scutil --proxy | grep -q "$pac"; }
wait_until_restored() {
  for _ in $(seq 20); do uses_skymux || return 0; sleep 0.5; done
  fail "$1"
}
start_whole_mac() {
  "$skymux" connect --direct --whole-mac > "$work/helper.log" 2>&1 &
  helper=$!
  for _ in $(seq 40); do
    if uses_skymux; then return 0; fi
    sleep 0.5
  done
  cat "$work/helper.log"
  fail "connect --whole-mac did not change the settings"
}

echo "== 1. While on, traffic goes through SkyMux"
start_helper
"$skymux" macos-proxy on --pac-url "$pac" --snapshot-file "$snapshot"
sleep 2
uses_skymux
before=$(pages)
"$work/fetch"
[ "$(pages)" -gt "$before" ] || fail "the page did not go through SkyMux"

echo "== 2. SkyMux dies and nothing cleans up: pages still open"
kill -9 "$helper"
sleep 1
uses_skymux
"$work/fetch"

echo "== 3. The next launch restores the settings"
"$skymux" macos-proxy off --snapshot-file "$snapshot"
sleep 1
if uses_skymux; then fail "off did not restore the settings"; fi

echo "== 4. The app is force quit: the guardian restores settings and stops the helper"
start_helper
"$skymux" macos-proxy on --pac-url "$pac" --snapshot-file "$snapshot"
sleep 1
uses_skymux
python3 - "$skymux" "$helper" "$snapshot" <<'PY'
import os, signal, subprocess, sys, time
# Stands in for the app: it holds the guardian's input open, then is killed.
guard = [sys.argv[1], "macos-proxy", "guard", "--stop-pid", sys.argv[2], "--snapshot-file", sys.argv[3]]
app = os.fork()
if app == 0:
    subprocess.Popen(guard, stdin=subprocess.PIPE)
    time.sleep(60)
time.sleep(1)
os.kill(app, signal.SIGKILL)
os.waitpid(app, 0)
PY
wait_until_restored "the guardian did not restore the settings"
for _ in $(seq 20); do kill -0 "$helper" 2>/dev/null || break; sleep 0.5; done
if kill -0 "$helper" 2>/dev/null; then fail "the guardian left the helper running"; fi
"$work/fetch"

echo "== 5. connect --whole-mac restores the settings when it is stopped"
start_whole_mac
"$work/fetch"
kill -TERM "$helper"
wait "$helper" || fail "connect did not stop cleanly"
wait_until_restored "connect did not restore the settings"

echo "== 6. connect --whole-mac is killed: the settings are restored anyway"
start_whole_mac
kill -9 "$helper"
wait_until_restored "the settings outlived a killed connect"
"$work/fetch"
echo "ALL CRASH SAFETY CHECKS PASSED"
