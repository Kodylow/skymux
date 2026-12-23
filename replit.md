# Running SkyMux on Replit

This is a 100% pure-Rust workspace (no Python runtime required), configured to
build and run out of the box on Replit—including after a fresh fork or import.

## One-Click Run

Click **Run** (or start the **Run SkyMux** workflow). It runs
`bash scripts/replit-start.sh`, which:
1. Bootstraps Rust `1.89.0` and `cargo-gc` into `.cache/` automatically if they
   are not installed yet.
2. Builds the release `skymux` binary with `cargo gc` (falling back to `cargo`).
3. Runs `./target/release/skymux replit-run` and serves the Flight Deck dashboard
   in Preview on port `5000`.

### Modes (`SKYMUX_MODE`)

- **`geo-demo` (default):** Runs the pure-Rust 600 ms GEO satellite simulator
  (`skymux-eval::geo_sim`) with 8 mTLS carriers, continuous E2E-TLS + 1-RTT Zstd
  Edge traffic, and periodic carrier blackholes so you can watch live satellite
  RTT, race wins, Zstd savings, and watchdog recovery in Preview.
- **`demo`:** Starts a fast local mTLS 1.3 relay + client (4 carriers, loopback
  ports only, Edge mode disabled) behind the allowlisted Preview gateway.
  - Local-only listeners: mTLS relay `127.0.0.1:8444`, SOCKS5 `127.0.0.1:1080`,
    HTTP CONNECT `127.0.0.1:8080`, control API `127.0.0.1:19840`.
- **`relay-ws`:** Set `SKYMUX_AUTH_TOKEN` in **Tools > Secrets** and
  `SKYMUX_MODE=relay-ws` (or publish on a Reserved VM with `SKYMUX_AUTH_TOKEN`
  set) to run `skymux relay-ws` directly on `0.0.0.0:$PORT` for real laptop or
  mobile clients over `wss://`.

Set `SKYMUX_SUPPORT_EMAIL` in **Tools > Secrets** to publish the privacy policy at
`/privacy` and link it from the website. Until it is set, the page returns 404.

Only the allowlisted dashboard gateway listens on `0.0.0.0:5000` in demo modes.
It rejects custom probe URLs and does not expose proxy or pairing endpoints.

PKI is generated privately in `.cache/` per run and cleaned up on normal
shutdown. Build outputs, caches, certificates, and generated artifacts are
excluded from Git and deployments.

## Verification & Benchmarks

Run the full pure-Rust verification gate with a single command (it auto-sources
`scripts/replit-env.sh`):

```bash
./scripts/gate.sh
```

The gate runs formatting, Clippy (`-D warnings`), workspace unit + E2E tests,
release builds, the `gcc` C-FFI harness (`skymux ffi-check`), and the 5-part
security gate (`skymux security-check`).

Run the pure-Rust 600 ms GEO satellite benchmark suite:

```bash
./target/release/skymux eval-geo
```

## Real Flight Use

Actual flight acceleration requires a remote ground relay (for example, a Linux
VPS or a published Replit Reserved VM running `SKYMUX_MODE=relay-ws`) and the
`skymux client` running on your laptop or phone. Native macOS/iOS builds require
Apple toolchains and are not compiled on Linux.
