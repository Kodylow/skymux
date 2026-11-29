# SkyMux

**Make airplane Wi-Fi feel like ground Wi-Fi.**

SkyMux is a fast, open-source Rust accelerator for high-latency satellite Wi-Fi (Viasat, Anuvu, Intelsat/Gogo, Panasonic). It runs on **Android**, **macOS**, **Linux**, and **iOS**, and pairs with a tiny ground relay you can self-host anywhere in 60 seconds.

- **No VPN company reading your traffic.** Your browser's HTTPS stays 100% end-to-end encrypted — SkyMux never installs a root certificate and never decrypts your websites.
- **Works out of the box.** Use **Direct Mode** on Android with zero setup, or pair a relay with a 6-digit code for full **8-carrier satellite racing**.
- **Built for real airline networks.** Runs over standard HTTPS/WebSocket (`wss://` on port 443) or native mTLS 1.3 so airline firewalls don't block it.

---

## Why Airplane Wi-Fi Feels So Slow

A geostationary (GEO) satellite sits **22,236 miles** above Earth. Every single round trip takes **~600–650 ms**. Normal web browsing falls apart on that link for four reasons:

```text
WITHOUT SKYMUX (Direct over GEO Satellite)
══════════════════════════════════════════════════════════════════════════

  New website?
  Phone ──(DNS lookup: 650 ms)──▶ Satellite ──▶ Internet
  Phone ──(TCP SYN/ACK: 650 ms)─▶ Satellite ──▶ Internet
  Phone ──(TLS hello:  650 ms)──▶ Satellite ──▶ Internet
  Phone ──(HTTP GET:   650 ms)──▶ Satellite ──▶ Internet
          ▲
          └─ ~2.6 seconds BEFORE the first byte of the page even arrives!

  Background download running?
  [████████████ BIG DOWNLOAD ████████████][your tap stuck in line: 2.5s+]

  Satellite beam handoff?
  Connection freezes silently ──▶ browser hangs for 7.5+ seconds waiting.
```

```text
WITH SKYMUX (8 Warm Racing Carriers + Ground Relay)
══════════════════════════════════════════════════════════════════════════

  ┌──────────────┐                                    ┌──────────────┐
  │ Your Phone   │═══ Carrier 1 (warm TLS/WSS) ══════▶│ Ground Relay │──▶ Internet
  │ or Laptop    │═══ Carrier 2 (warm TLS/WSS) ══════▶│ (Fast Fiber, │   (5 ms RTT
  │              │═══ Carrier 3..8 (racing pool) ════▶│  60s DNS     │    to sites)
  │ Local Proxy  │                                    │  cache)      │
  └──────────────┘                                    └──────────────┘
        │                                                    │
        ├─ 1. 0-RTT Open: sends OPEN + TLS ClientHello in ONE flight (saves 650 ms)
        ├─ 2. Priority Queue: taps & handshakes jump ahead of big downloads
        ├─ 3. Blackhole Watchdog: 750 ms heartbeats evict frozen carriers fast
        └─ 4. Hedged Racing: if a carrier stalls before first byte, another wins
```

---

## How It Works (Architecture)

```mermaid
flowchart LR
    subgraph Device["Your Device (Android / macOS / Linux / iOS)"]
        Apps["Browser & Apps\n(E2E HTTPS untouched)"]
        Proxy["Local Proxy\nSOCKS5 :1080 · HTTP :8080"]
        Pool["SkyMux Engine (Rust)\n• 0-RTT Pipelined Open\n• Interactive-First Mux\n• Blackhole Watchdog\n• ClientHello Racing"]
        Apps --> Proxy --> Pool
    end

    subgraph Sat["GEO Satellite Cabin Wi-Fi (~620 ms RTT)"]
        C1["Carrier 1 (WSS / mTLS)"]
        C2["Carrier 2 (WSS / mTLS)"]
        C8["Carrier 3–8 (Warm Pool)"]
    end

    subgraph Relay["Your Ground Relay (Replit / VPS)"]
        R["skymux-relay\n• Zero-Knowledge (no TLS MITM)\n• 60s DNS Cache\n• Bulk Yielding\n• SSRF / Private-IP Block"]
    end

    Pool --> C1 & C2 & C8 --> R --> Web["Websites & APIs\n(Fast Ground Fiber)"]
```

### Direct Mode vs. Relay Mode

SkyMux gives you two modes in one app:

| Feature | Direct Mode (Free) | Relay Mode (8× Speed) |
| --- | --- | --- |
| **Setup required** | **Zero** — flip the switch | 6-digit pairing code (30 sec) |
| **Ground server needed** | No | Your own VPS / Replit / SkyMux Pro |
| **Local DNS cache** | Yes (kills repeat 1–3s DNS stalls) | Yes (on device + 60s on ground fiber) |
| **Hedged TCP dialing** | Races 2nd SYN after 400 ms | 8 warm racing carriers + 0-RTT open |
| **Beats bufferbloat** | Basic | Interactive-first priority + bulk yielding |
| **Beats beam handoffs** | Retries failed connects | 750 ms watchdog + mid-flight failover |
| **End-to-end TLS** | 100% preserved | 100% preserved (zero-knowledge relay) |

---

## Quickstart

### 1. Android App (Fastest Way to Try It)

1. Download the signed release APK from **[GitHub Releases](https://github.com/Kodylow/skymux/releases/latest)** (`skymux-v*-android-release.apk`).
2. Open SkyMux:
   - **No relay yet?** Just flip the big switch — **Direct Mode** starts immediately.
   - **Have a relay?** Tap **+ Pair Relay**, type your 6-digit code, and it pairs and connects automatically.
3. SkyMux automatically detects your airline and satellite provider (Southwest, Delta, United, American, Intelsat/Gogo, Viasat, Anuvu, Starlink) with **zero extra permissions**.
4. Tap **Run Live A/B Speed Test** on the main screen to measure real Direct vs. SkyMux latency on your flight.

### 2. Self-Host a Ground Relay (WebSocket over HTTPS — Works Through Airline Firewalls)

Run this on any Linux VPS, Fly.io, Railway, or Replit deployment behind HTTPS:

```bash
# Build SkyMux
cargo build --release --bin skymux

# Start the zero-knowledge WebSocket relay (set a strong random token)
export SKYMUX_AUTH_TOKEN="$(openssl rand -hex 32)"
./target/release/skymux relay-ws --listen 0.0.0.0:5000 --ws-path /mux
```

Mint a one-time 6-digit pairing code (valid for 5 minutes) for your phone:

```bash
./target/release/skymux pair-code --relay https://your-relay.example.com
# Outputs a 6-digit code (e.g. 482-917) and a skymux://pair deep link
```

### 3. Desktop / Laptop (macOS & Linux)

**Option A — Connect to a WebSocket relay (`wss://`):**

```bash
./target/release/skymux client \
  --relay wss://your-relay.example.com/mux \
  --auth-token "$SKYMUX_AUTH_TOKEN" \
  --carriers 8
```

**Option B — Native mTLS 1.3 relay (direct port 443 on your own VPS):**

```bash
# 1. Generate mTLS 1.3 certificates (CA + relay + client)
./target/release/skymux keygen --out-dir ./pki --san relay.example.com

# 2. Start the ground relay on your VPS
./target/release/skymux relay \
  --listen 0.0.0.0:443 \
  --ca-cert ./pki/ca.crt \
  --cert ./pki/relay.crt \
  --key ./pki/relay.key

# 3. Verify reachability, RTT, and congestion control from your laptop
./target/release/skymux doctor \
  --relay relay.example.com:443 \
  --server-name relay.example.com \
  --ca-cert ./pki/ca.crt \
  --cert ./pki/client.crt \
  --key ./pki/client.key

# 4. Start the local accelerator (SOCKS5 :1080, HTTP CONNECT :8080, Telemetry :19840)
./target/release/skymux client \
  --relay relay.example.com:443 \
  --server-name relay.example.com \
  --ca-cert ./pki/ca.crt \
  --cert ./pki/client.crt \
  --key ./pki/client.key \
  --control-listen 127.0.0.1:19840

# 5. (macOS) Transactionally enable & cleanly restore system proxy
./target/release/skymux macos-proxy on
./target/release/skymux macos-proxy off
```

---

## Verified Benchmark Results

Evaluated against a locked GEO satellite simulator (`eval/run_eval.py`) modeling 600–640 ms RTT, jitter, a shared per-seat downlink shaper, `:443` PEP burst resets, and mid-flight silent carrier blackholes — with real end-to-end TLS (`curl --cacert`) across 6 train and 5 held-out test scenarios:

| System | Train Score | Held-Out Test Score | Interactive under Bulk (p95) | Double Blackhole Recovery |
| --- | ---: | ---: | ---: | --- |
| Direct GEO + `:443` PEP | 72.58 | 52.64 | 2,545 ms | 7/8 ok (7,510 ms) |
| Python `satmux.py` (baseline) | 95.08 | 86.01 | 2,558 ms | 7/8 ok (7,510 ms) |
| **SkyMux** (0-RTT + Priority + Watchdog + Racing) | **98.82** | **93.73** | **1,258 ms** | **8/8 ok (2,634 ms)** |

*Eval noise floor: ±0.31 train / ±0.86 test.*

---

## Security & Privacy by Design

SkyMux is built to be safe on hostile public Wi-Fi and untrusted relays:

- **End-to-end website TLS stays intact.** SkyMux tunnels encrypted TCP/TLS bytes verbatim. It never decrypts your HTTPS traffic and never asks you to install a custom root CA.
- **Zero-knowledge relay.** The relay only sees destination `host:port` to open the TCP socket — never your URLs, cookies, or page contents.
- **Authenticated relays only.** Requires either mTLS 1.3 client certificates or a Bearer token over `wss://` (plaintext `ws://` is rejected on mobile).
- **Default-deny SSRF protection.** The ground relay blocks loopback, private RFC1918/ULA, link-local, and cloud metadata IPs so it can never be abused as an internal network pivot.
- **Hardware-backed mobile storage.** Android encrypts your relay token with Android Keystore (AES-256-GCM) and stores mTLS keys with `0600` permissions; iOS stores tokens in Apple Keychain.
- **Loopback-only local proxies.** Mobile FFI listeners bind strictly to `127.0.0.1` so other devices on cabin Wi-Fi cannot use your proxy.

---

## Repository Map

```text
skymux/
├── crates/
│   ├── skymux-proto/   # 9-byte binary framing, mTLS 1.3 PKI, SSRF egress guard
│   ├── skymux-core/    # Warm carrier pool, 0-RTT open, priority mux, blackhole watchdog
│   ├── skymux-relay/   # Hardened ground relay (mTLS + WebSocket /mux + /pair codes)
│   ├── skymux-client/  # Local SOCKS5/HTTP proxy, Direct Mode, live A/B probe
│   ├── skymux-cli/     # Single CLI binary (relay, relay-ws, client, pair-code, doctor)
│   └── skymux-ffi/     # Panic-safe C-FFI library for Android JNI and iOS Swift
├── mobile/
│   ├── android/        # Native Android VpnService app (Direct + Relay + FlightDetector)
│   └── ios/            # SwiftUI companion + NetworkExtension PacketTunnelProvider
├── macos/
│   └── SkyMuxMenuBar/  # Native macOS menu-bar app with transactional proxy restore
└── eval/               # Locked GEO satellite simulator + security verification suite
```

---

## Honest Limitations

- **TCP/HTTPS only (no UDP/QUIC tunneling yet):** Standard HTTPS (HTTP/1.1 & HTTP/2 over TLS) is accelerated; UDP/HTTP3 traffic is not tunneled.
- **iOS builds require Xcode on macOS:** The Swift sources, Keychain store, and `PacketTunnelProvider` are unit-tested, while signing and running the NetworkExtension requires macOS + Xcode.
- **Android proxy-mode VPN:** Uses Android 10+ `VpnService.Builder.setHttpProxy()` so browsers and standard HTTP/HTTPS apps are accelerated with zero root and zero battery-heavy `tun2socks` overhead.

---

## License

MIT — inspired by [`Th0rgal/satmux`](https://github.com/Th0rgal/satmux).
