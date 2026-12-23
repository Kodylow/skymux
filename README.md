# SkyMux

**Faster, steadier browsing on airplane Wi-Fi.**

Satellite Wi-Fi is slow mostly because every request waits about 0.6 seconds for each trip to space and back, and because connections stall without warning. SkyMux keeps several connections open to a small server on the ground (a *relay*), skips some of those trips, and moves your traffic when a connection freezes.

SkyMux is open source and runs on Android, macOS and Linux. The iOS app is source code only for now.

## Does it work?

Measured on a simulated satellite link with a delay of 600–620 ms:

| Test | Without SkyMux | With SkyMux and a relay |
| --- | ---: | ---: |
| Small page, one at a time | 1.83 s | **1.22 s** |
| Eight pages at once, typical page | 1.91 s | **1.31 s** |
| Two connections freeze mid-flight | 4 of 8 pages load | **8 of 8 load** |
| All 73 requests in the test suite | 54–55 finish | **73 finish** |

These are the middle results of three runs. They come from a simulator, not a plane, and Direct Mode has not been measured. [How we test, and how to repeat it](docs/benchmarks.md).

## Get started

SkyMux has two modes:

- **Direct Mode** needs no server. It remembers site addresses and retries slow connections. Available on Android.
- **Relay Mode** does everything above. You need a relay: [run your own](docs/self-hosting.md) or, in the Android and Mac apps, buy a 24-hour pass.

Sign in to the airline's Wi-Fi page before you turn SkyMux on.

### Android

Needs Android 10 or newer.

1. On your phone, download the file ending in `android-release.apk` from the [latest release](https://github.com/Kodylow/skymux/releases/latest) and open it. Android will ask you to allow installs from your browser.
2. Open SkyMux, tap the switch and accept the VPN prompt. Direct Mode is now on.
3. To use a relay, tap **8× Turbo Boost**, then enter its address and 6-digit code. (That is only the button's name: it opens 8 connections, not 8 times the speed.)

### Mac

Needs macOS 13 or newer on Apple silicon, and a relay.

1. Download the file ending in `macos-arm64.zip` from the [latest release](https://github.com/Kodylow/skymux/releases/latest), unzip it and move SkyMux to Applications.
2. Open it. The app is not notarized yet, so macOS will block it the first time. Allow it in System Settings, under Privacy & Security.
3. Click the airplane in the menu bar, turn on **8× Turbo Boost**, then enter your relay's address and 6-digit code.

Direct Mode does not start on Mac yet. [Details](docs/troubleshooting.md#direct-mode-fails-on-mac).

### Linux, or any terminal

Needs a relay, [Rust](https://rustup.rs) 1.88 or newer, and a C compiler.

```bash
git clone https://github.com/Kodylow/skymux
cd skymux
cargo build --release --bin skymux

export SKYMUX_AUTH_TOKEN="your relay's token"
./target/release/skymux client \
  --relay wss://relay.example.com/mux \
  --control-listen 127.0.0.1:19840
```

Set your system or browser proxy to HTTP `127.0.0.1:8080`, or SOCKS5 `127.0.0.1:1080`. Open <http://127.0.0.1:19840> to see whether it is helping.

### iOS

There is no App Store version yet. To run it on your own iPhone you need a Mac with Xcode, Rust, XcodeGen and a paid Apple developer account. Run `./mobile/ios/build-app.sh project`, then open `mobile/ios/SkyMux.xcodeproj`.

### Just looking?

`./target/release/skymux replit-run` runs SkyMux over a simulated satellite link. Open <http://127.0.0.1:5000/flight-deck> to watch it.

## Privacy

- Websites stay encrypted between your device and the site. SkyMux never installs a certificate on your device.
- The relay sees which sites you connect to, when, and how much data moves. It does not see what you send, unless its operator turns on Edge TLS.
- The Android app asks ipinfo.io which network you are on. Bug reports you send go to your relay, or to `skymux.replit.app` if you have none.

[How SkyMux works](docs/how-it-works.md) covers this in more detail.

## Limits

- Relay Mode carries secure (`https://`) sites. Plain `http://` pages do not load through a relay with default settings.
- Only apps that use the system proxy are helped. Calls, games and other UDP traffic are not.

## Guides

- [How it works](docs/how-it-works.md)
- [Run your own relay](docs/self-hosting.md)
- [Troubleshooting](docs/troubleshooting.md)
- [Benchmarks](docs/benchmarks.md)
- [Development](docs/development.md)
- [Running on Replit](replit.md)

## License

[MIT](LICENSE). Inspired by [Th0rgal/satmux](https://github.com/Th0rgal/satmux).
