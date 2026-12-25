# SkyMux

**Faster, steadier browsing on airplane Wi-Fi.**

Satellite Wi-Fi is slow mostly because every request waits about 0.6 seconds for each trip to space and back, and because connections stall without warning. SkyMux keeps several connections open to a small server on the ground (a *relay*), skips some of those trips, and replaces a connection when it freezes.

SkyMux is open source and runs on Android, macOS and Linux. The iOS app is source code only for now.

So far the Android app has run only on emulators, and the Mac app only on GitHub's test Macs. If something breaks on your device, [please tell us](https://github.com/Kodylow/skymux/issues).

## Does it work?

We opened 24 public websites over recordings of real connections, most of them measured on planes. This is how long a page took to show its first text, as the median:

| | Planes with high satellites | Planes with Starlink |
| --- | ---: | ---: |
| Without SkyMux | 4.9 s | 0.65 s |
| SkyMux, no server, with [the Chrome extension](docs/read-ahead.md) | 3.7 s | 0.64 s |
| With Boost | 3.6 s | 0.47 s |
| With Boost and the Chrome extension | 2.2 s | 0.47 s |
| Opened in Express | 1.2 s | 0.32 s |

These connections were played back. Nobody has measured SkyMux on a plane yet. SkyMux does not raise the speed of your Wi-Fi: on most planes with high satellites a large download takes as long as before, and a large upload takes about 9% longer with Boost. [How we test, and how to repeat it](docs/benchmarks.md#the-whole-product-over-recorded-connections).

## Get started

SkyMux works at three levels, and you choose how far to go:

- **On** needs no server and no account. It remembers site addresses and retries connections that are slow to open.
- **Boost** also sends your traffic through a relay on the ground, over several connections at once. Sites closer to you than the relay open directly, because that is faster. Use a pass, or [run your own relay](docs/self-hosting.md) for free.
- **Express** is for one page at a time, when Boost is on and you want to read it soon. The relay loads the page on the ground and sends one small copy. It can read the pages you open this way and, on a computer, up to 12 that each of them links to, which it [loads while you read](docs/how-it-works.md#load-the-next-pages-while-you-read) unless you turn that off. It never gets your sign-ins.

Sign in to the airline's Wi-Fi page before you turn SkyMux on.

### Android

Needs Android 10 or newer.

1. On your phone, download `skymux-android.apk` from the [latest release](https://github.com/Kodylow/skymux/releases/latest) and open it. Android will ask you to allow installs from your browser.
2. Open SkyMux, tap the switch and accept the VPN prompt. It now works for every app.
3. For slow Wi-Fi, tap **Get Boost**, then use a pass or your own server.

**Browse** in the app opens a small browser that [loads the next page while you read](docs/read-ahead.md#on-android).

Before a trip, tap **Get ready to fly**. It says what Wi-Fi your airline offers, tests SkyMux and packs pages to read offline.

### Mac

Made for macOS 13 or newer on Apple silicon. We test it on macOS 26.

1. Download `skymux-macos-arm64.zip` from the [latest release](https://github.com/Kodylow/skymux/releases/latest), unzip it and move SkyMux to Applications.
2. Open it. The app is not notarized yet, so macOS will block it the first time. Allow it in System Settings, under Privacy & Security.
3. Click SkyMux in the menu bar and turn it on. For slow Wi-Fi, choose **Get Boost**.
4. If you use Chrome or Edge, [add the browser extension](docs/read-ahead.md#install).

### Chrome and Edge on a computer

[The extension](docs/read-ahead.md) works together with SkyMux on the same computer. On slow Wi-Fi it shows a page's words before the rest has arrived. It also loads the next page while you read, keeps silent videos from starting, carries on with broken downloads, and opens a page in Express.

### Linux, or any terminal

Needs [Rust](https://rustup.rs) 1.88 or newer, and a C compiler.

```bash
git clone https://github.com/Kodylow/skymux
cd skymux
cargo build --release --bin skymux
./target/release/skymux connect
```

This works without a relay. If you have one, connect to it once with a 6-digit code: `skymux connect 482-917 --relay https://relay.example.com`.

The [latest release](https://github.com/Kodylow/skymux/releases/latest) also has finished programs for Linux and Mac.

Set your system or browser proxy to HTTP `127.0.0.1:8080`, or SOCKS5 `127.0.0.1:1080`. On a Mac, `skymux connect --whole-mac` does this for you. Open <http://127.0.0.1:19840> to see whether SkyMux is helping. If something doesn't work, run `skymux doctor`.

### iOS

There is no App Store version yet. To run it on your own iPhone you need a Mac with Xcode, Rust, XcodeGen and a paid Apple developer account. Run `./mobile/ios/build-app.sh project`, then open `mobile/ios/SkyMux.xcodeproj`.

### Just looking?

Run `cargo build --release --bin skymux --bin skymux-dev`, then `./target/release/skymux-dev replit-run`. This runs SkyMux over a simulated satellite link. Open <http://127.0.0.1:5000/flight-deck> to watch it.

## Privacy

- Websites stay encrypted between your device and the site. SkyMux never installs a certificate on your device.
- The relay sees which sites you connect to, when, and how much data moves. It does not see what you send, except on pages you open in Express and those it loads ahead for them, or if its operator turns on Edge TLS.
- By default, sites that are closer to you than the relay open directly. They see your own internet address. Other sites may see it too, because SkyMux tries them directly to find out which are closer. The Wi-Fi's owner can see which sites you open, as without SkyMux. To send them through the relay too, use `skymux connect --always-relay`, or **Use Boost for nearby sites too** in the app's settings, under Advanced on Mac and iPhone. [More about this](docs/how-it-works.md#sites-closer-than-the-relay).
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
- [The Chrome and Edge extension, and the Android browser](docs/read-ahead.md)
- [Coding on a plane: npm, pip, ssh and more](docs/coding.md)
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
