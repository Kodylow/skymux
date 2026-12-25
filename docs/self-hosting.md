# Run your own relay

A relay is one program on a server with a fast connection. Set it up and test it before you fly.

## On a Linux server

This is the simplest way. You need a Linux server with a public IP address, and ports 80 and 443 open to the internet. You don't need a domain name.

```bash
curl -fsSL https://raw.githubusercontent.com/Kodylow/skymux/main/deploy/install.sh | sudo sh
```

It installs Docker if it's missing, downloads the relay, gets an HTTPS certificate and ends with a pairing code. Install SkyMux on your phone, then scan the square or [type the code](#connect-your-devices).

To build the relay yourself instead, run `sudo deploy/install.sh --build` in a copy of this repository.

[The relay guide](../deploy/README.md) covers pairing more devices, upgrading, removing it, and the BBR setting that keeps downloads fast when the plane's link loses data.

## By hand

Use this if your host already provides HTTPS, or if you want to run the program yourself.

### Build it

You need [Rust](https://rustup.rs) 1.88 or newer and a C compiler.

```bash
git clone https://github.com/Kodylow/skymux
cd skymux
cargo build --release --bin skymux
```

### Start it

```bash
umask 077
openssl rand -hex 32 > relay-token
./target/release/skymux relay --listen 127.0.0.1:5000 --auth-token-file relay-token
```

`relay-token` is the password to your relay. Keep it private.

### Give it an HTTPS address

The relay speaks plain HTTP, so it needs something in front that handles HTTPS and passes WebSockets through.

**On your own server,** [Caddy](https://caddyserver.com) does this and gets a certificate for you. Point your domain at the server, open ports 80 and 443, and use this `Caddyfile`:

```
relay.example.com {
	reverse_proxy 127.0.0.1:5000
}
```

**On an app host** that provides HTTPS, set `SKYMUX_AUTH_TOKEN` as a secret, leave out `--listen`, and start `skymux relay`. It listens on the port in `PORT`, or 8080 if there is none. For Replit, see [Running on Replit](../replit.md).

Check it from another machine:

```bash
curl https://relay.example.com/health
```

The reply contains `"ok":true`.

#### Count each visitor separately

The relay limits wrong pairing codes, unknown passes and checkout attempts by address. Behind a proxy, everyone appears to come from the proxy's address and shares one limit. Valid tokens keep working either way. If other people use your relay, set `SKYMUX_TRUSTED_PROXIES` where you start it:

| Your proxy | Value |
| --- | --- |
| Caddy or similar, on the same server or private network | `private` |
| A service that publishes its addresses, such as Cloudflare | Its address ranges, separated by commas |
| A known number of proxies, when nobody can reach the relay without passing through them | `hops:` and the number, such as `hops:2` |

A wrong value lets visitors make up addresses and avoid the limits. To see what the relay suggests for a request you send yourself:

```bash
curl -s -H "Authorization: Bearer $(cat relay-token)" https://relay.example.com/debug/proxy
```

For Replit, follow [these steps](../replit.md#tell-your-users-apart).

#### Let it learn

The relay finds better settings from devices whose owners share how connections behave, and sends them to all your devices. It needs at least 20 people who share before anything changes. See [How SkyMux learns from everyday use](learning.md), or set `SKYMUX_LEARNING=off` to turn it off.

## Connect your devices

**Android and Mac:** make a 6-digit code, then enter it in the app with your relay's address. It works once and lasts 5 minutes.

```bash
# If you used the install command, on the server
skymux pair

# If you run the relay yourself
./target/release/skymux pair \
  --relay https://relay.example.com --auth-token-file relay-token
```

Each device gets a token of its own from the code. To shut every device out later, change the relay's token and pair the ones you keep again. With the install command, [this does it](../deploy/README.md#look-after-it).

**Terminal:** make another code, then use it once. After that, `skymux connect` on its own is enough.

```bash
./target/release/skymux connect 482-917 --relay https://relay.example.com
```

If something doesn't work, run `skymux doctor` on that computer.

## Use certificates instead of a token

This connects straight to the relay on port 443, with no web server in front. Phones can't pair with it by code. To run it as a service, see [skymux-relay.service](../deploy/skymux-relay.service).

```bash
# On the server
./target/release/skymux keygen --out-dir ./pki --san relay.example.com
sudo ./target/release/skymux relay --listen 0.0.0.0:443 \
  --ca-cert ./pki/ca.crt --cert ./pki/relay.crt --key ./pki/relay.key
```

Copy only `ca.crt`, `client.crt` and `client.key` to the laptop. Anyone with `ca.key` can create new clients, so keep it off other devices. Certificates cannot be revoked one at a time; to remove a device, run `keygen` again and replace them all.

```bash
# On the laptop: check the connection, then start
./target/release/skymux doctor --relay relay.example.com:443 \
  --server-name relay.example.com \
  --ca-cert ./pki/ca.crt --cert ./pki/client.crt --key ./pki/client.key

./target/release/skymux connect --relay relay.example.com:443 \
  --server-name relay.example.com \
  --ca-cert ./pki/ca.crt --cert ./pki/client.crt --key ./pki/client.key
```

`skymux pair --bundle` puts the same files into one bundle for the Advanced section of the Android app:

```bash
./target/release/skymux pair --bundle --relay relay.example.com:443 \
  --server-name relay.example.com --pki-dir ./pki --out pair.json
```

`pair.json` contains a private key. Delete it once you have imported it.

## Set the Mac proxy from the terminal

The Mac app does this for you. From the terminal, `--whole-mac` sends all of the Mac's traffic through SkyMux and puts your own proxy settings back when SkyMux stops, even if it crashes:

```bash
./target/release/skymux connect --whole-mac
```

It changes the network you are using when SkyMux connects. If you switch between Wi-Fi and Ethernet, run it again.

## Share one connection with other devices

A laptop can share SkyMux with phones on the same Wi-Fi. Nothing is installed on the phone.

```bash
SKYMUX_BIN=./target/release/skymux deploy/share-from-laptop.sh
```

It prints the proxy address, username and password to enter in the phone's Wi-Fi settings. Press Ctrl-C to stop sharing, then remove the proxy from the phone.

**The username and password cross the Wi-Fi unencrypted.** Someone else on the network could read them and use your connection. Websites stay encrypted. Share only on a network you trust, such as your own hotspot, not open cabin Wi-Fi.

## Settings

Run `skymux relay --help` for every option.

| Option | Default | Notes |
| --- | --- | --- |
| `--max-connections` | 4096 | Each phone or computer uses 8. Never more than half of the open files the system allows |
| `--allow-edge-tls` | off | [Lets the relay read Edge requests](how-it-works.md#what-the-relay-can-see) |
| `--express-pages` | off | [Loads Express pages](how-it-works.md#express-pages). The relay can read those pages, and only those. On computers they include up to 12 that each page links to. Also `SKYMUX_EXPRESS_PAGES=true` |
| `--visitor-pages-per-day` | 0 (off) | [Lets anyone read pages on the relay's website](#reading-without-skymux), up to this many a day. Also `SKYMUX_VISITOR_PAGES_PER_DAY` |
| `--express-browser` | none | [Runs the scripts of pages that need them](#pages-that-need-scripts). Also `SKYMUX_EXPRESS_BROWSER` |
| `--express-video-encoder` | none | [Plays videos in Express](#videos-in-express). Also `SKYMUX_EXPRESS_VIDEO_ENCODER`. Test version |
| `--calls-listen` | none | UDP address to [carry calls](calls.md) on, such as `0.0.0.0:8446`. Open that port in the firewall. Also `SKYMUX_CALLS_LISTEN` |
| `--sister-key-file` | none | File with a key that relays in several places share, made like the token. Never give it to a device. Also `SKYMUX_SISTER_KEY_FILE` |
| `--also-listen` | none | More addresses to listen on, such as `0.0.0.0:8443`, for networks that block or break the usual port. Also `SKYMUX_ALSO_LISTEN` |
| `--public-ports` | none | Every port that devices can reach this relay on, such as `443,8443`. The relay names them to devices that connect with a token over HTTPS. Devices on plain `ws://` ignore them. With certificates or plain `ws://`, give `connect` `--relay-ports` instead. Also `SKYMUX_PUBLIC_PORTS` |
| `--sisters` | none | Addresses of [relays in other places](../deploy/README.md#several-places) that have the same token and the same key, such as `wss://eu.example.com/mux`. Needs `--sister-key-file`. One is enough, because it names the others. This relay's own address goes in `--public-address`. Also `SKYMUX_SISTERS` |
| `--answers-key-file` | none | File with a key for Anthropic's API, so that [an AI model answers questions](answers.md). You pay for each one. Also `SKYMUX_ANSWERS_KEY_FILE`, or the key itself in `SKYMUX_ANSWERS_KEY`. Test version |
| `--answers-model` | `claude-opus-5-6` | [The model that answers](answers.md#what-it-costs). Also `SKYMUX_ANSWERS_MODEL` |
| `--answers-per-day` | 30 | Most questions in a day, for everyone together. Also `SKYMUX_ANSWERS_PER_DAY` |
| `--sealed-express` | none | Address of a [sealed Express service](sealed-express.md), whose pages the relay can't read. Test version |
| `--allow-private` | off | Lets clients reach the server's private network. Leave it off |

### Reading without SkyMux

Someone who is on a plane already has no time to install anything. With

```sh
skymux relay --express-pages --visitor-pages-per-day 2000
```

any browser can open `/read` on the relay's website, type an address or a search, and get an [Express page](how-it-works.md#express-pages). The website's front page offers it too. No pass or device is needed, so **strangers use your server and your connection**. It is off until you set a number.

- **Limits:** the number is for everyone together and starts again at midnight UTC, or when the relay restarts. One address, which may be a whole plane, gets at most a quarter of it and 150 pages in 10 minutes. One browser gets 40, and one website is loaded for visitors at most 150 times in 10 minutes. Behind a proxy, set `SKYMUX_TRUSTED_PROXIES`, or all visitors count as one address.
- **What visitors reach:** public websites on port 443, even with `--allow-private`. All visitors together get the processor time of one person with a device to build their pages, and at most 12 of the relay's 32 pages at once.
- **What they don't get:** pages that need scripts, videos and sign-ins. Those open directly.
- **Who can read what:** the relay can read the address, the search and the page. Each page says so. Searches go to DuckDuckGo from your relay. Your proxy or hosting company may log the addresses, because they are part of the request.
- Websites see your relay's address, so complaints about what visitors open come to you.

### Videos in Express

Give the relay ffmpeg 6.1 or later, with `libsvtav1` and `libopus`, and Express pages can play their videos as [small copies](how-it-works.md#videos):

```bash
sudo apt install ffmpeg
skymux relay --express-pages --express-video-encoder /usr/bin/ffmpeg
```

Each viewer keeps about 0.7 of a core busy and takes 180 MB of memory while a video plays. Each person can play one at a time. On a server with 4 cores and 2 GB of memory, up to 3 people can watch at once, because videos and pages that need scripts share one place per core and per 512 MB, and videos leave one free. So it needs at least 2 cores and 1 GB. The relay loads each video at full size, which counts toward your server's incoming traffic. It needs Linux 6.2 or later, and checks ffmpeg when it starts. You re-encode other people's videos for your viewers, so check that you may.

### Pages that need scripts

Many sites are blank until their scripts run. A relay with Express from `deploy/install.sh` already handles them. Otherwise, give the relay Chromium's headless shell and it runs them for Express pages:

```bash
sudo apt install chromium-headless-shell   # Debian
skymux relay --express-pages --express-browser /usr/lib/chromium/chromium-headless-shell
```

- Each such page starts a browser of its own, which ends as soon as the page is ready. Allow 400 MB of free memory for it. The relay runs one at a time for every 512 MB the machine has, and none while no page needs one.
- The browser runs strangers' code, so the relay locks it in. It has no network, sees no files but programs, libraries and fonts, and cannot touch other processes. This needs Linux 6.2 or later with Landlock turned on.
- The browser can read everything in the folder it is installed in, so keep keys and other private files out of there. The relay refuses a browser whose folder contains the relay's own working or home folder.
- A page's scripts can make the relay send requests to other public websites, never to private addresses. A hostile page could use that to get the relay's address blocked by some site.
- `deploy/skymux-relay.service` is too strict for it: systemd may stop a relay that starts a browser there. If you write a service of your own with `MemoryMax`, also set `OOMPolicy=continue`, or systemd stops the relay when a browser runs out of memory.
- At start the relay checks all this and says `Express can run scripts`, or says why not and goes on without. A full Chromium or Chrome does not work, because it needs a socket to start. Where your system has no package for the headless shell, download `chrome-headless-shell` from [Chrome for Testing](https://googlechromelabs.github.io/chrome-for-testing/).
