# Development

## Build and check

You need [rustup](https://rustup.rs) and a C compiler. The project is tested with Rust 1.89.

```bash
cargo build --release --bin skymux
./scripts/gate.sh
```

`gate.sh` runs formatting, Clippy, all Rust tests, a C test of the mobile library, and the security checks. Run it before you open a pull request. It needs a C compiler and the Rust version in `rust-toolchain.toml`, which rustup installs for you. On Replit it installs Rust 1.89 and `cargo-gc` into `.cache/` instead.

While editing, `./scripts/gate.sh --fast` takes seconds and tests only the crates your change can affect. Before a release, `./scripts/gate.sh --release` tests the C library and security on the release build.

For optimized builds while iterating, `cargo build --profile quick-release` rebuilds in about half the time. Take benchmark numbers from `--release`. To step through code in a debugger, use `cargo build --profile debugging`.

## See it running

```bash
./target/release/skymux replit-run
```

This starts a relay, a client and a simulated satellite link, then serves the dashboard at <http://127.0.0.1:5000/flight-deck>.

## Apps

The [GitHub workflows](../.github/workflows) build the Android and Mac apps, and are the reference for tool versions.

| App | Build | Needs |
| --- | --- | --- |
| Android | `./mobile/android/build-android-lib.sh`, then `./gradlew assembleDebug` in `mobile/android` | JDK 17, Android SDK 34 and NDK, `cargo-ndk`, the two Rust Android targets |
| macOS | `cargo build --release -p skymux`, `swift build -c release --package-path macos/SkyMuxMenuBar`, then `./macos/package-app.sh` | macOS 13 and Swift |
| iOS tests | `./mobile/ios/test-ios-validation.sh` | Swift 5.9 |
| iOS project | `./mobile/ios/build-app.sh project` | Xcode, Rust and `brew install xcodegen` |
| iOS build check | `./mobile/ios/build-app.sh check` | The same |

## Where things are

| Path | What it holds |
| --- | --- |
| `crates/skymux-proto` | Message format and flow control |
| `crates/skymux-net` | TLS setup, rules for allowed destinations, rate limits, socket tuning |
| `crates/skymux-core` | Carriers, scheduling, freeze detection |
| `crates/skymux-relay` | Relay, pairing codes, website and payments |
| `crates/skymux-client` | Local proxy, Direct Mode, dashboard |
| `crates/skymux-cli` | The `skymux` command |
| `crates/skymux-tun` | Android VPN packets, DNS and UDP |
| `crates/skymux-ffi` | Library used by the mobile apps |
| `crates/skymux-eval` | Simulator, benchmarks, security checks, Replit runner |
| `mobile/`, `macos/` | The apps |
| `deploy/` | Docker and systemd files |

## Changing the docs

Run every command you add or change. Speed claims need a command and a result in [benchmarks](benchmarks.md). Describe what is on `main`, not what is planned.
