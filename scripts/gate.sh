#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
if [ -f scripts/replit-env.sh ]; then
  # shellcheck disable=SC1091
  source scripts/replit-env.sh
fi
export PATH="$HOME/.cargo/bin:$PATH"

CARGO_CMD="cargo"
if command -v cargo-gc >/dev/null 2>&1; then
  CARGO_CMD="cargo gc"
fi

echo "==> [1/6] Formatting check ($CARGO_CMD fmt --all -- --check)"
$CARGO_CMD fmt --all -- --check

echo "==> [2/6] Clippy ($CARGO_CMD clippy --workspace --all-targets -- -D warnings)"
$CARGO_CMD clippy --workspace --all-targets -- -D warnings

echo "==> [3/6] Pure-Rust workspace unit + E2E tests ($CARGO_CMD test --workspace)"
$CARGO_CMD test --workspace

echo "==> [4/6] Release build: CLI + libskymux_ffi ($CARGO_CMD build --release --workspace)"
$CARGO_CMD build --release --workspace

echo "==> [5/6] C-FFI integration test (gcc -> libskymux_ffi.so)"
gcc -O2 eval/test_ffi.c -I crates/skymux-ffi/include -L target/release -Wl,-rpath,"$(pwd)/target/release" -lskymux_ffi -o /tmp/skymux_test_ffi
python3 - <<'PY'
import json, socket, subprocess, tempfile, time
def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]
with tempfile.TemporaryDirectory() as td:
    subprocess.run(["./target/release/skymux", "keygen", "--out-dir", td, "--san", "127.0.0.1", "--san", "localhost"], check=True, stdout=subprocess.DEVNULL)
    rport, sport, hport = free_port(), free_port(), free_port()
    relay = subprocess.Popen(["./target/release/skymux", "relay", "--listen", f"127.0.0.1:{rport}", "--ca-cert", f"{td}/ca.crt", "--cert", f"{td}/relay.crt", "--key", f"{td}/relay.key", "--allow-loopback"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.3)
    try:
        cfg = json.dumps({"relay": f"127.0.0.1:{rport}", "server_name": "localhost", "ca_cert_path": f"{td}/ca.crt", "cert_path": f"{td}/client.crt", "key_path": f"{td}/client.key", "carriers": 4, "socks_listen": f"127.0.0.1:{sport}", "http_listen": f"127.0.0.1:{hport}"})
        out = subprocess.run(["/tmp/skymux_test_ffi", cfg], capture_output=True, text=True, check=True).stdout.strip().splitlines()[-1]
        print(out)
    finally:
        relay.terminate(); relay.wait(timeout=2)
PY

echo "==> [6/6] Security & resilience gates (eval/security_check.py)"
python3 eval/security_check.py

echo "ALL SKYMUX GATES PASSED."
