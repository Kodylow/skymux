# Running SkyMux on Replit

This is the original Rust workspace, not a migrated web application. The Run
workflow starts the existing Flight Deck dashboard with a local mTLS relay and
client. No external accounts or secrets are needed for this local demonstration.

## Run

Use **Run SkyMux** in Workflows (or the Run button). Preview serves the existing
dashboard on port 5000. The four carriers connect to a relay in this same Replit:
their RTT is **not** satellite performance. The Edge gateway is deliberately off.
The existing dashboard's Edge/acceleration labels do not indicate it is enabled.

The workflow command is:

```bash
source scripts/replit-env.sh
cargo gc build --locked --release --bin skymux
python3 scripts/replit-run.py
```

Local-only listeners:
- mTLS relay: `127.0.0.1:8444`
- SOCKS5: `127.0.0.1:1080`
- HTTP CONNECT: `127.0.0.1:8080`
- Control API: `127.0.0.1:19840`

Only an allowlisted dashboard gateway listens on `0.0.0.0:5000`. It rejects
custom probe URLs and does not expose proxy or pairing endpoints. The A/B button
uses the existing fixed public diagnostic target; it compares local paths, not
satellite links. Do not publish this development setup as a production relay.

For an end-to-end public HTTPS request from the Shell:

```bash
curl --noproxy "" --proxy socks5h://127.0.0.1:1080 https://example.com/
curl --noproxy "" --proxy http://127.0.0.1:8080 https://example.com/
```

PKI is generated privately in `.cache/` for each run and cleaned up on normal
shutdown. Build outputs, local tools, caches, certificates, and generated results
are excluded from Git/deployment. No existing security policy is relaxed.

## Build tools and verification

The imported Nix Rust module provides Rust 1.88; current upstream cargo-gc needs
at least 1.89. The Nix `rustup` dependency supplies Rust 1.89.0 under
`.cache/rustup/`, with cargo-gc installed under `.cache/tools/`. Source
`scripts/replit-env.sh` before Cargo commands. To restore these ignored tools:

```bash
export RUSTUP_HOME="$PWD/.cache/rustup"
rustup toolchain install 1.89.0 --profile minimal --component clippy,rustfmt
rustup run 1.89.0 cargo install --git https://github.com/leostera/cargo-gc --locked --root "$PWD/.cache/tools"
```

Run the repository's full gate:

```bash
source scripts/replit-env.sh
bash scripts/gate.sh
```

The gate covers formatting, Clippy, workspace tests, release builds, the C-FFI
harness, and mTLS/SSRF/end-to-end TLS checks. The locked satellite benchmark is
unchanged and is not needed to establish that this import runs.

## Real use

Actual flight use needs a remote ground relay and a client on the passenger's
device. A client running inside Replit cannot change your laptop's proxy settings
or accelerate its browser. Follow the upstream README for real relay/client PKI.
Native macOS/iOS builds require Apple tools; those aren't validated on Linux.
