# SkyMux: guide for coding agents

SkyMux makes satellite in-flight Wi-Fi faster. A local client multiplexes connections over a warm
pool of carriers to a ground relay. It is one Rust workspace with native Android, iOS and macOS apps
on top.

## Where things live

- `crates/skymux-proto`: frame format and flow control.
- `crates/skymux-net`: TLS, certificate pinning, socket tuning and the shared security rules
  (`egress.rs`, `security.rs`).
- `crates/skymux-core`: carrier pool, streams, scheduling, stall detection and metrics.
- `crates/skymux-relay`: the ground relay over certificates or WebSocket, pairing and device tokens.
- `crates/skymux-service`: the website, paid passes and problem reports, added to a relay through its
  `App` trait.
- `crates/skymux-client`: SOCKS5 and HTTP proxies, Direct Mode, the cache, the control API, the
  status page (`src/status.html`) and the check behind `skymux fix` (`src/doctor/`).
- `crates/skymux-tun`: turns packets from the Android VPN into app connections, answers DNS and
  forwards UDP. Only the phone library uses it.
- `crates/skymux-ffi`: the C interface the mobile apps call. Its header is `include/skymux.h`.
- `crates/skymux-cli`: the `skymux` command.
- `crates/skymux-home`: `skymux-home`, a separate small program for a home's router. It keeps calls and
  pages quick for every device while someone uploads or downloads. It shares no code with the rest.
- `crates/skymux-eval`: the satellite simulator, benchmarks and security checks, run with `skymux-dev`.
  Not published.
- `mobile/android`, `mobile/ios`, `macos/SkyMuxMenuBar`: the native apps.
- `extension/`: the read-ahead extension for Chrome and Edge, in plain JavaScript with no build step.
- `deploy/`: relay container and service files. `threat_model.md`: what SkyMux defends against.

## Build and test

While you work, run the narrowest command that can fail because of your edit:

```sh
cargo check -p skymux-core                      # does it compile
cargo test -p skymux-client                     # one crate's tests
cargo test --workspace FILTER                   # tests whose name contains FILTER
```

Then run the gate. It checks formatting, Clippy with warnings denied, tests, the C interface and the
security checks, and prints output only for a step that fails.

- `./scripts/gate.sh --fast` after each step of your work. It tests only the crates your branch
  affects, compared with `origin/main`.
- `./scripts/gate.sh` before you open a pull request or say a change is done. It runs everything.
- `./scripts/gate.sh --release` before publishing. It runs the C interface and security checks on
  the release build.

Also:

- Run the gate even when you changed no Rust: the security checks read files under `mobile/` and
  `deploy/`.
- HTML pages are compiled into the binaries with `include_str!`. Rebuild before you look at one.
- Keep one feature set and one profile across your commands. A different one rebuilds the
  dependencies.
- `cargo build --profile quick-release` is for iterating on optimized code. Take benchmark numbers
  from `--release` only. `--profile dist` makes the smaller binary that people download.
- `rust-toolchain.toml` pins the Rust version for local work, CI, Nix and Replit.
  `scripts/replit-env.sh` bootstraps that same version in Replit.
- Use `cargo gc` in place of `cargo` when it is installed, to keep `target/` small. Read the
  `cargo-gc` skill before you install it.
- `nix develop` gives you the tools. Keep `nix build` and `nix flake check` for release checks.
  Generate `flake.lock` with Nix, never by hand.
- Stop every test, server and relay you started before you report.

## Rules

- **Website encryption stays end to end** on the SOCKS5 and HTTP CONNECT proxies. Express pages, which
  the relay can read, stay opt-in for each page. The relay flag `--express-pages` is off by default; the hosted
  server and new relays from `deploy/install.sh` set it. `--visitor-pages-per-day`, which lets
  strangers read Express pages on the website, is off everywhere.
- **The relay refuses private destinations by default.** `EgressPolicy` blocks loopback, RFC 1918,
  CGNAT, link-local and metadata, IPv6 local ranges and IPv4-mapped IPv6, for tunnel opens and page
  loads alike. Keep one definition of each security rule, in `skymux-net`.
- **Input from the network or the C interface never panics.** Return an error.
- **Bytes of one stream stay in order.** `FIN` never overtakes that stream's `DATA`.
- **Code uses only what is below it.** Every crate, module and app folder has a place in
  `.config/layers.json`, bottom first, and no two files may use each other, even in a circle. When you
  add a crate, module or folder, add it to that list. Check with
  `cargo test -p skymux-eval --test layers`; `skymux-dev layers --out layers.html` also draws the
  graph. If the check fails, move the code or pass in what it needs; don't reorder the list to get
  past it.
- **One design system.** Colors, spacing, type and icons for every app and page are in
  `docs/design-system.md`. `cargo test -p skymux-eval --test design` checks them. If it fails, use a value
  from the guide; don't add one to get past it.
- **The Rust side stays Rust.** No Node or TypeScript in the server, client, billing or tools.
- **A speed claim comes with its evidence:** the exact command, the numbers before and after, and
  the machine. Say what you did not run. Use the `skymux-eval` skill.
- **This repository is public.** Commit no secret, private address, personal data or detail of
  another project.
- **Fix forward.** SkyMux isn't released yet. When a name, flag, setting or format changes, change
  every caller and delete the old form: no aliases, legacy flags or migrations.
- **Change only what the task needs.** Report other problems you find instead of fixing them in the
  same change.

## Skills

Read the one that fits before you start. They are in `.agents/skills/<name>/SKILL.md`.

- `dev-loop`: a build, test or check is slow, or you are about to change a profile, cache or script.
- `writing-tests`: adding, changing or deleting a test, or a test that fails only sometimes.
- `rust-best-practices`: writing Rust, including async, C interface and `Cargo.toml` changes.
- `rust-review`: reviewing a branch, pull request or file.
- `skymux-eval`: running a benchmark or making any claim about speed.
- `dpc-rust-nix`: changing `flake.nix` or its source filter.
- `emil-design-eng`: building or polishing a screen, button or animation.
- `improve-animations`: reviewing motion that exists already.
- `apple-design`: reviewing a screen for contrast, touch size, text size, words and Apple's conventions.
- `break-ui`: checking a screen with long, missing or extreme data.
- `mobile-native`: a web page that feels wrong on a phone.
- `cargo-gc`: `target/` is too large, or `cargo gc` is missing.

The design skills are general advice. `.agents/memory/web-page-design-rules.md` wins where they differ,
and says how they apply here.

Lessons from earlier work are listed in `.agents/memory/MEMORY.md`.
