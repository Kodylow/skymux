# Running SkyMux on Replit

This is the original Rust workspace, configured to build and run out of the box
on Replit (including after a fresh fork or import).

## One-Click Run

Click **Run** (or start the **Run SkyMux** workflow). It runs
`bash scripts/replit-start.sh`, which:
1. Bootstraps Rust `1.89.0` and `cargo-gc` into `.cache/` automatically if they
   are not installed yet.
2. Builds the release `skymux` binary with `cargo gc` (falling back to `cargo`).
3. Starts `scripts/replit-run.py` and serves the Flight Deck dashboard in
   Preview on port `5000`.

### Modes (`SKYMUX_MODE`)

- **`demo` (default):** Starts a local mTLS 1.3 relay + client (4 carriers) and
  serves the allowlisted Flight Deck dashboard on `0.0.0.0:5000`.
  - Local-only listeners: mTLS relay `127.0.0.1:8444`, SOCKS5 `127.0.0.1:1080`,
    HTTP CONNECT `127.0.0.1:8080`, control API `127.0.0.1:19840`.
  - Because client and relay share this container, carrier RTT is local (~0–1 ms)
    and Edge mode is disabled.
- **`geo-demo`:** Set `SKYMUX_MODE=geo-demo` to run the 600 ms GEO satellite
  simulator (`eval/geo_sim.py`) with 8 carriers, continuous traffic, and
  periodic carrier blackholes so you can watch RTT, race wins, and watchdog
  evictions live in Preview.
- **`relay-ws`:** Set `SKYMUX_AUTH_TOKEN` in **Tools > Secrets** and
  `SKYMUX_MODE=relay-ws` (or publish on a Reserved VM with `SKYMUX_AUTH_TOKEN`
  set) to run `skymux relay-ws` directly on `0.0.0.0:$PORT` for real laptop or
  mobile clients over `wss://`.

Only the allowlisted dashboard gateway listens on `0.0.0.0:5000` in demo modes.
It rejects custom probe URLs and does not expose proxy or pairing endpoints.

Test real end-to-end HTTPS traffic through the local proxies from the Shell:

```bash
curl --noproxy "" --proxy socks5h://127.0.0.1:1080 https://example.com/
curl --noproxy "" --proxy http://127.0.0.1:8080 https://example.com/
```

PKI is generated privately in `.cache/` per run and cleaned up on normal
shutdown. Build outputs, caches, certificates, and generated artifacts are
excluded from Git and deployments.

## Verification & Benchmarks

Run the full verification gate with a single command (it auto-sources
`scripts/replit-env.sh`):

```bash
./scripts/gate.sh
```

The gate runs formatting, Clippy (`-D warnings`), workspace unit + E2E tests,
release builds, the `gcc` C-FFI harness, and `eval/security_check.py`.

All benchmark and live-demo scripts under `eval/` resolve paths relative to the
repository root (the locked `eval/run_eval.py` judge is untouched):

```bash
python3 eval/run_v2_benchmark.py
python3 eval/run_v3_proof.py
python3 eval/run_head_to_head.py
```

## Real Flight Use

Actual flight acceleration requires a remote ground relay (for example, a Linux
VPS or a published Replit Reserved VM running `SKYMUX_MODE=relay-ws`) and the
`skymux client` running on your laptop or phone. Native macOS/iOS builds require
Apple toolchains and are not compiled on Linux.
