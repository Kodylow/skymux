# SkyMux

A Rust-native in-flight satellite Wi-Fi accelerator for macOS and Linux ground relays, inspired by [`Th0rgal/satmux`](https://github.com/Th0rgal/satmux).

SkyMux multiplexes your browser and developer connections over a pool of warm **mTLS 1.3** carrier connections to your own ground relay, while preserving **end-to-end website TLS** (no MITM, no custom browser root CA).

## Why SkyMux exists

High-altitude GEO satellite Wi-Fi (600–650 ms RTT) suffers from four compounding failure modes:
1. **Per-origin TCP + TLS cold-start penalties** (~3 RTTs / ~1.8–2.5 s per new host) plus airline `:443` PEP burst resets.
2. **Head-of-line bufferbloat**: a single background download saturates the aircraft's shared per-seat downlink shaper, stalling interactive page loads and API calls to 2.5 s+.
3. **Silent carrier blackholes**: satellite beam handoffs freeze individual TCP connections without sending `FIN` or `RST`, hanging streams until application timeouts (7.5 s+).
4. **Operational & security footguns**: unauthenticated relays become open proxies/SSRF pivots, and naive macOS proxy scripts wipe pre-existing corporate proxy settings on exit.

## Architecture

- **`skymux-proto`** — Compact 9-byte binary framing (`OPEN`, `OPEN_OK`, `DATA`, `FIN`, `RST`, `PING`, `PONG`), `rcgen` + `rustls` **mTLS 1.3** PKI helper, default-deny SSRF/private-IP egress policy, and honest OS socket tuning (`TCP_NODELAY`, `TCP_MAXSEG`, actual congestion-control inspection).
- **`skymux-core`** — Warm carrier pool with:
  - **0-RTT pipelined stream open**: sends `OPEN` + the browser's first TLS `ClientHello` in the same satellite flight (saving 1 full 600 ms RTT per new origin while keeping website TLS strictly end-to-end).
  - **Interactive-first priority mux**: strict order-preserving `hi_tx -> lo_tx` priority queues for control frames and the first 8–16 KiB of each stream, paired with cross-carrier relay bulk yielding when interactive handshakes are active.
  - **Active carrier blackhole watchdog**: 750 ms heartbeats, EWMA RTT stall eviction (`last_rx`-guarded), and **pre-first-byte idempotent TLS `ClientHello` hedged failover** onto a healthy backup carrier before any `ServerHello` arrives.
- **`skymux-relay`** — Hardened Linux ground relay with mTLS 1.3 client verification, 60 s DNS TTL cache, SSRF/private-IP egress guard, and cross-carrier interactive-first bulk yielding.
- **`skymux-client`** — Local SOCKS5 (`127.0.0.1:1080`), HTTP `CONNECT` (`127.0.0.1:8080`), and live JSON telemetry API (`127.0.0.1:19840/status`).
- **`skymux-cli`** — Single binary (`keygen`, `relay`, `client`, `doctor`, `macos-proxy on|off`).
- **`macos/SkyMuxMenuBar`** — Native SwiftUI macOS menu-bar app that monitors `/status` and manages transactional macOS proxy snapshot/restore.

## Verified Benchmark Results (Locked GEO Satellite Simulator)

All runs were evaluated against the locked outside judge (`eval/run_eval.py`) simulating 600–640 ms GEO RTT, jitter, shared per-seat downlink shaper, `:443` PEP burst resets, and mid-flight silent carrier blackholes with real `curl --cacert` E2E TLS verification across 6 train and 5 held-out test scenarios.

Eval measurement noise (measured across 2 consecutive runs of `satmux.py`): **±0.31 train / ±0.86 test**.

| System / Hillclimb Round | Train Score | Held-Out Test Score | Interactive under Bulk p95 | Held-Out Double Blackhole |
| --- | ---: | ---: | ---: | --- |
| Direct GEO + `:443` PEP | 72.58 | 52.64 | 2545 ms | 7/8 ok (7510 ms) |
| Python `satmux.py` (SOCKS5 baseline, avg of 2 runs) | 95.08 | 86.01 | 2558 ms | 7/8 ok (7510 ms) |
| **SkyMux Round 0** (strict `OPEN_OK`, FIFO, no watchdog) | 76.36 | 74.66 | 3356 ms | 7/8 ok (7510 ms) |
| **SkyMux Round 1** (+ 0-RTT pipelined open + DNS cache) | 95.24 | 85.04 | 2550 ms | 7/8 ok (7511 ms) |
| **SkyMux Round 2** (+ interactive-first priority + relay bulk yield) | 98.82 | 88.31 | **1238 ms** | 7/8 ok (7512 ms) |
| **SkyMux Round 3** (+ blackhole watchdog + ClientHello hedge) | **98.82** | **93.73** | **1258 ms** | **8/8 ok (2634 ms)** |

Security & resilience gate (`eval/security_check.py`):
- Untrusted client certificate rejected at mTLS handshake: **PASS**
- Default-deny SSRF/loopback egress guard: **PASS**
- End-to-end TLS verified (`curl --cacert`) over SOCKS5 & HTTP CONNECT: **PASS**
- `skymux doctor` mTLS + honest OS congestion controller report: **PASS**
- Live `/status` JSON telemetry API: **PASS**

## Quickstart

```bash
# 1. Build release binary
cargo build --release --bin skymux

# 2. Generate mTLS 1.3 PKI (CA + relay + client certs)
./target/release/skymux keygen --out-dir ./pki --san relay.example.com

# 3. Start ground relay on your Linux VPS (port 443)
./target/release/skymux relay \
  --listen 0.0.0.0:443 \
  --ca-cert ./pki/ca.crt \
  --cert ./pki/relay.crt \
  --key ./pki/relay.key

# 4. Verify reachability and RTT from your laptop
./target/release/skymux doctor \
  --relay relay.example.com:443 \
  --server-name relay.example.com \
  --ca-cert ./pki/ca.crt \
  --cert ./pki/client.crt \
  --key ./pki/client.key

# 5. Start local client (SOCKS5 :1080, HTTP CONNECT :8080, telemetry :19840)
./target/release/skymux client \
  --relay relay.example.com:443 \
  --server-name relay.example.com \
  --ca-cert ./pki/ca.crt \
  --cert ./pki/client.crt \
  --key ./pki/client.key \
  --control-listen 127.0.0.1:19840

# 6. (macOS) Transactionally enable/restore system proxy
./target/release/skymux macos-proxy on
./target/release/skymux macos-proxy off
```

## Honest Limitations

- **Simulated vs live flight validation**: All benchmarks were verified in a Linux GEO satellite simulator with real E2E TLS origins, not on a live commercial flight or paid cloud VPS.
- **macOS SwiftUI menu-bar app**: Written and structured as a SwiftPM package (`macos/SkyMuxMenuBar`), and `networksetup` parsing is unit-tested on Linux, but Xcode compilation, code signing, notarization, and live macOS `networksetup` toggling must be run on a Mac.
- **No UDP/QUIC tunneling yet**: SkyMux accelerates TCP/HTTPS streams (including standard HTTP/1.1 & HTTP/2 over TLS); UDP/HTTP3 traffic is not tunneled.

## License

MIT — inspired by [`Th0rgal/satmux`](https://github.com/Th0rgal/satmux).
