# SkyMux

**Faster, steadier browsing on airplane Wi-Fi.**

Satellite Wi-Fi is slow mostly because every request waits about 0.6 seconds for each trip to space and back, and because connections stall without warning. SkyMux keeps several connections open to a small server on the ground (a *relay*), skips some of those trips, and replaces a connection when it freezes.

SkyMux is open source and runs on Android, macOS and Linux. The iOS app is source code only for now.

## Does it work?

On a simulated 600 ms satellite link, new secure connections through a relay start in about 1.2 seconds instead of 1.8.

On the same link, Direct Mode opens another connection to a site you just used in about 1.2 seconds instead of 1.8. First visits are not faster.

These numbers come from a simulator, not a plane. SkyMux does not raise the speed of your Wi-Fi, and on a link that loses data, large downloads can be slower through a relay. [How we test, and how to repeat it](docs/benchmarks.md).

## Get started

SkyMux has two modes:

- **Direct Mode** needs no server. It remembers site addresses and retries connections that are slow to open. Available on Android.
- **Relay Mode** opens sites sooner and recovers from frozen connections. You need a relay: [run your own](docs/self-hosting.md) or, in the Android and Mac apps, buy a 24-hour pass.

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

Needs [Rust](https://rustup.rs) 1.88 or newer, and a C compiler.

```bash
git clone https://github.com/Kodylow/skymux
cd skymux
cargo build --release --bin skymux
./target/release/skymux connect
```

This works without a relay. If you have one, connect to it once with a 6-digit code: `skymux connect 482-917 --relay https://relay.example.com`.

Set your system or browser proxy to HTTP `127.0.0.1:8080`, or SOCKS5 `127.0.0.1:1080`. On a Mac, `skymux connect --whole-mac` does this for you. Open <http://127.0.0.1:19840> to see whether SkyMux is helping. If something doesn't work, run `skymux doctor`.

### iOS

There is no App Store version yet. To run it on your own iPhone you need a Mac with Xcode, Rust, XcodeGen and a paid Apple developer account. Run `./mobile/ios/build-app.sh project`, then open `mobile/ios/SkyMux.xcodeproj`.

### Just looking?

Run `cargo build --release --bin skymux --bin skymux-dev`, then `./target/release/skymux-dev replit-run`. This runs SkyMux over a simulated satellite link. Open <http://127.0.0.1:5000/flight-deck> to watch it.

## Privacy

- Websites stay encrypted between your device and the site. SkyMux never installs a certificate on your device.
- The relay sees which sites you connect to, when, and how much data moves. It does not see what you send, unless its operator turns on Edge TLS.
- The Mac and Android apps ask five airline pages whether you are on a flight. Settings stops them asking in the background.
- The Android app asks ipinfo.io which network you are on. Bug reports you send go to your relay, or to `skymux.replit.app` if you have none.

[How SkyMux works](docs/how-it-works.md) covers this in more detail.

## Limits

- Relay Mode carries secure (`https://`) sites. Plain `http://` pages do not load through a relay with default settings.
- Only apps that use the system proxy are helped. The exception is Android, where SkyMux works for every app and [leaves room for calls](docs/calls.md).

## Guides

- [How it works](docs/how-it-works.md)
- [Run your own relay](docs/self-hosting.md)
- [Calls and video on bad Wi-Fi](docs/calls.md)
- [Read ahead in Chrome, Edge and the Android app](docs/read-ahead.md)
- [Use two networks at once](docs/two-networks.md)
- [Keep the whole home quick, from your router](docs/home.md)
- [How SkyMux learns from everyday use](docs/learning.md)
- [Troubleshooting](docs/troubleshooting.md)
- [Benchmarks](docs/benchmarks.md)
- [Development](docs/development.md)
- [Running on Replit](replit.md)

See also [contributing](CONTRIBUTING.md), [reporting a security problem](SECURITY.md) and [what changed](CHANGELOG.md).

## License

[MIT](LICENSE). Inspired by [Th0rgal/satmux](https://github.com/Th0rgal/satmux).
