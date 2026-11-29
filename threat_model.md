# Threat Model

## Project Overview

SkyMux is a Rust-native, cross-platform in-flight satellite Wi-Fi accelerator. It
multiplexes a user's traffic across several "carrier" connections to a ground
relay to hide satellite blackholes and cut latency. The workspace is a pure-Rust
Cargo workspace:

- `skymux-proto` — wire framing, mTLS PKI helpers, and the SSRF `EgressPolicy`.
- `skymux-core` — the client carrier pool / scheduler / metrics.
- `skymux-relay` — the ground relay (mTLS `relay` and WebSocket `relay-ws`) that
  performs the actual egress to the public internet.
- `skymux-client` — local SOCKS5 (`:1080`), HTTP CONNECT (`:8080`), 1-RTT Zstd
  "Edge" accelerator, and an unauthenticated local **control API** (`:19840`)
  that backs the Flight Deck dashboard.
- `skymux-eval` — the Replit supervisor and the allowlisted **Preview gateway**
  (`0.0.0.0:5000`), GEO simulator, benchmarks, and the `security-check` gate.
- `skymux-cli` — the `skymux` binary / subcommands.
- `skymux-ffi` — C FFI surface for the mobile / macOS apps.

On Replit, `scripts/replit-start.sh` runs `skymux replit-run`, which selects a
mode from `SKYMUX_MODE`/deployment env:
- `geo-demo` (default) and `demo`: run a local relay+client simulation and expose
  only the allowlisted Flight Deck Preview gateway on `0.0.0.0:5000`. Proxy and
  control ports stay loopback-only.
- `relay-ws`: run the production WebSocket relay directly on `0.0.0.0:$PORT`,
  gated by a `SKYMUX_AUTH_TOKEN` bearer token. The Preview gateway is NOT started
  in this mode.

## Assets

- **Relay auth token** (`SKYMUX_AUTH_TOKEN`) — bearer secret authorizing use of
  the production `relay-ws` open proxy. Compromise turns the relay into an open
  proxy for the attacker.
- **mTLS PKI** — CA + relay/client key pairs generated privately in `.cache/`.
- **User tunneled traffic** — end-to-end TLS is preserved for `:1080`/`:8080`;
  the relay sees destination host/port (and, for Edge mode, terminates TLS to the
  origin unless `--zero-knowledge`).
- **The relay host's own network** — loopback / RFC1918 / link-local / cloud
  metadata reachable from the relay or client host; protected by `EgressPolicy`.
- **Operational telemetry** — metrics, carrier state, A/B probe results, and the
  diagnostic event log exposed by the control API / Preview gateway.

## Trust Boundaries

- **Public internet → Preview gateway (`0.0.0.0:5000`)** — the only internet-
  reachable surface in demo modes. Enforces a strict method+path allowlist and
  forwards a fixed set of GET read paths plus `POST /diagnostics/probe?rounds=3`
  to the loopback control API.
- **Public internet → `relay-ws` (`0.0.0.0:$PORT`)** — production relay; WS
  upgrade requires `Authorization: Bearer <token>` (constant-time compared).
  Non-WS requests get a health JSON only.
- **LAN / aircraft Wi-Fi → client proxy + control ports** — loopback-only by
  default; bound to `0.0.0.0` when the operator passes `--lan-share` (or a
  `0.0.0.0` `--control-listen`). These ports have **no authentication**.
- **Relay → origin servers** — the SSRF boundary. `EgressPolicy` must block
  loopback, RFC1918, CGNAT, link-local/metadata, IPv6 ULA/link-local, and
  IPv4-mapped-IPv6 on both tunnel opens (`run_target_stream`) and edge requests
  (`run_edge_request`).

## Scan Anchors

- Internet entry points: `crates/skymux-eval/src/preview.rs`
  (`run_preview_gateway`, `classify_preview_request`) and
  `crates/skymux-relay/src/lib.rs` (`run_ws_relay`).
- SSRF enforcement: `crates/skymux-proto/src/lib.rs` (`EgressPolicy`),
  applied in `skymux-relay` `run_target_stream` / `run_edge_request`.
- Unauthenticated control API: `crates/skymux-client/src/lib.rs`
  (`handle_control_http`) and the direct, **egress-unchecked** probe helper
  `probe_http_direct`.
- LAN exposure switch: `crates/skymux-cli/src/main.rs` `--lan-share`
  (`rewrite_lan`, lines ~387-404).
- Auth: `constant_time_eq` + bearer check in `skymux-relay`.
- Dev/sim-only (ignore unless proven reachable): `skymux-eval` GEO simulator,
  benchmarks, origin fixtures, `security_check.rs`, and the `demo`/`geo-demo`
  supervised child processes.

## Threat Categories

### Spoofing / Improper Authentication

The production `relay-ws` endpoint is the main authenticated surface; the bearer
token is compared in constant time, and non-WS probes only receive a health
document. The **control API has no authentication** and trusts its loopback
binding; whenever it is exposed beyond loopback (via `--lan-share` or a custom
bind address) any network peer can call every control endpoint.

### Information Disclosure

The Preview gateway and control API expose `/status`, `/metrics`, and
`/diagnostics/bundle` without authentication. In the default demo modes this is
simulated/operational telemetry (carrier RTTs, byte counters, event strings,
`relay_addr`, OS/arch/version) rather than secrets or user data, but in a
non-demo client deployment the bundle reveals the configured relay endpoint and
runtime internals. Guarantee: diagnostics must not be reachable by untrusted
callers outside development, and must never include secrets or tunneled payloads.

### Elevation of Privilege / SSRF

SSRF is the highest-value class here. The relay must apply `EgressPolicy` to
every resolved destination before dialing — it does so for tunnel opens and edge
requests, resolving DNS and connecting only to an allowed resolved IP (no
re-resolution, mitigating rebinding). The client's **diagnostics A/B probe takes
a caller-controlled URL and its `direct` mode connects straight to the target
with no egress policy**, so when the control API is exposed it becomes a blind
SSRF that bypasses SkyMux's own egress controls. Guarantee: every
caller-influenced outbound connection, including diagnostics probes, must pass
`EgressPolicy`.

### Denial of Service

Unauthenticated endpoints that trigger work (the probe launches multiple
outbound HTTP rounds across three modes) can be abused for amplification/outbound
traffic. Request sizes and per-connection timeouts are bounded; proxy ports are
loopback-only by default.
