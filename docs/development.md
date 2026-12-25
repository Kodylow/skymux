# Development

## Build and check

You need [rustup](https://rustup.rs) and a C compiler. Rustup installs the version in `rust-toolchain.toml` for you.

```bash
cargo build --release --bin skymux
./scripts/gate.sh
```

`gate.sh` runs formatting, Clippy, all Rust tests, a C test of the mobile library, and the security checks. Run it before you open a pull request. On Replit it installs its own Rust and `cargo-gc` into `.cache/`.

While editing, `./scripts/gate.sh --fast` takes seconds and tests only the crates your change can affect. Before a release, `./scripts/gate.sh --release` tests the C library and security on the release build.

For optimized builds while iterating, `cargo build --profile quick-release` rebuilds in about half the time. Take benchmark numbers from `--release`. To step through code in a debugger, use `cargo build --profile debugging`.

## See it running

```bash
cargo build --release --bin skymux --bin skymux-dev
./target/release/skymux-dev replit-run
```

This starts a relay with its website at <http://127.0.0.1:5000>. To see what SkyMux gains on a simulated satellite link, run `./target/release/skymux-dev eval-geo`.

## Apps

The [GitHub workflows](../.github/workflows) build the Android and Mac apps, and are the reference for tool versions.

| App | Build | Needs |
| --- | --- | --- |
| Android | `./mobile/android/build-android-lib.sh`, then `./gradlew assembleDebug` in `mobile/android` | JDK 17, Android SDK 34 and NDK, `cargo-ndk`, the two Rust Android targets |
| macOS | `cargo build --profile dist -p skymux`, `swift build -c release --package-path macos/SkyMuxMenuBar`, then `./macos/package-app.sh` | macOS 13 and Swift |
| iOS tests | `./mobile/ios/test-ios-validation.sh` | Swift 5.9 |
| iOS project | `./mobile/ios/build-app.sh project` | Xcode, Rust and `brew install xcodegen` |
| iOS build check | `./mobile/ios/build-app.sh check` | The same |

To test the browser extension, run `node --test extension/test/*.test.mjs`. It needs Node 22 and a Chromium that accepts `--load-extension`; Google Chrome doesn't. Set `CHROME` to its path. `./extension/package.sh` makes the zip for the extension stores.

## Where things are

| Path | What it holds |
| --- | --- |
| `crates/skymux-proto` | Message format and flow control |
| `crates/skymux-net` | TLS setup, rules for allowed destinations, rate limits, socket tuning |
| `crates/skymux-core` | Carriers, scheduling, freeze detection |
| `crates/skymux-relay` | Relay and pairing codes |
| `crates/skymux-service` | Website, passes, payments and problem reports |
| `crates/skymux-client` | Local proxy, Direct Mode, status page |
| `crates/skymux-cli` | The `skymux` command |
| `crates/skymux-home` | `skymux-home`, for a home's router |
| `crates/skymux-tun` | Android VPN packets, DNS and UDP |
| `crates/skymux-ffi` | Library used by the mobile apps |
| `crates/skymux-eval` | Simulator, benchmarks, security checks, Replit runner |
| `mobile/`, `macos/` | The apps |
| `extension/` | Read ahead, for Chrome and Edge |
| `deploy/` | One-command relay setup, Docker and systemd files |

## Changing the docs

Run every command you add or change. Speed claims need a command and a result in [benchmarks](benchmarks.md). Describe what is on `main`, not what is planned.
