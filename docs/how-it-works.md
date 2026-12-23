# How SkyMux works

## Why airplane Wi-Fi feels slow

A geostationary satellite sits about 22,236 miles up, so one round trip takes roughly 600 ms. Opening a secure site normally takes several round trips in a row: look up the address, connect, agree on encryption, then ask for the page. That is about two seconds before anything appears.

Two other things make it worse. A large download can hold up everything queued behind it. And a connection can freeze during a satellite handover without being closed, so the browser waits until it gives up.

## Relay Mode

```mermaid
flowchart LR
    Apps["Browser and apps"] --> Proxy["SkyMux on your device<br/>HTTP 8080, SOCKS5 1080"]
    Proxy -->|"several open connections<br/>over satellite"| Relay["Your relay<br/>on the ground"]
    Relay --> Web["Websites"]
```

SkyMux runs a small proxy on your device and keeps several encrypted connections, called *carriers*, open to the relay. It keeps 8 unless you set `--carriers`.

| Problem | What SkyMux does |
| --- | --- |
| Connecting to each site costs a round trip | It sends the request to connect and the site's first encrypted message together. The relay looks up the address and connects from the ground. |
| Downloads hold up small requests | The start of every reply goes ahead of large transfers, and large transfers send only as much as the link can take. |
| A lost packet slows a download | Each download uses all relay connections at once, so a loss on one of them does not slow the others. |
| A connection freezes silently | It checks each carrier every 750 ms while something is loading, and every 20 seconds when nothing is. If answers stop, what was on that carrier is sent again over the others, and a replacement is opened. Downloads and uploads continue from the last byte that arrived. |
| A new request gets stuck | It sends the site's first encrypted message on two carriers and uses whichever answers first. |

There are two kinds of relay connection:

- **WebSocket** (`wss://`), signed in with a token. It looks like ordinary HTTPS on port 443 and works behind any web host.
- **mTLS**, signed in with certificates you generate. It needs a server where you control the port.

## Direct Mode

Direct Mode uses no relay. It remembers site addresses and refreshes them in the background. If a connection takes too long to open, it starts another and uses the first to succeed. That helps when Wi-Fi drops packets. Another connection to a site you just used opens about one round trip sooner, but first visits are not faster when nothing is lost. It does not make downloads faster, cannot remove the satellite's delay and cannot rescue a page that stalls halfway. [Measured results](benchmarks.md#direct-mode).

## Every app on Android

Apps that obey Android's proxy setting use the proxy above. SkyMux carries the rest by reading their packets from Android's VPN interface. Both follow the same rules, so a relay that goes away never leaves apps offline:

| Traffic | What SkyMux does |
| --- | --- |
| Address lookups | Answers them on the phone with a placeholder address, which saves a round trip. The relay, or Direct Mode, looks up the real address. |
| HTTPS | Sends it through the relay, or through Direct Mode without one. If no relay connection is ready within 2 seconds, it connects directly. |
| Other TCP ports, such as mail | Connects directly, because relays accept only port 443 by default. |
| QUIC (HTTP/3) | With a relay, refuses it, so the app switches to HTTPS over TCP, which the relay can carry. In Direct Mode it goes straight out. |
| Calls and other UDP | Sends it straight out, because the relay carries only TCP. |
| Private addresses | Leaves them on the local network, so printers, casting and the plane's own film server keep working. |

IPv6 is off while SkyMux is on, and apps use IPv4. `ping` gets no answer.

## What the relay can see

- Website encryption runs from your browser to the site. The relay passes the encrypted data along and does not decrypt it.
- The relay does see each site's name and port, the timing and the amount of data. With default settings it does not log them.
- By default it connects only to port 443 on public addresses. It refuses private networks, loopback and cloud metadata addresses.

**Edge mode is the exception.** An optional faster path (`--accel-listen` on the client, `--allow-edge-tls` on the relay) has the relay fetch pages itself, so the relay can read those requests and replies. It is off by default. `--allow-edge-tls` also lifts the port limit, lets the relay remember site addresses for 60 seconds, and allows logging of addresses. Use it only on a relay you run yourself.

**Express pages are the other exception**, one page at a time and only when you ask. See below.

## Express pages

A normal page needs many round trips and hundreds of files, and each one crosses the satellite. For an Express page the relay loads everything on the ground and sends one small document: the text first, then a small preview of every image, then the images themselves, resized for a phone.

Open `http://127.0.0.1:8080/` on the device that runs SkyMux and type an address. Links inside an Express page open in Express too, and every page has a link to the full one. The relay must run with `--express-pages`, which is off by default.

- The relay can read the pages you open this way, and nothing else. It gets the address, your browser's name and your languages. It never gets cookies, so you see the page as if signed out.
- An address that may hold a secret, such as a password reset link, opens directly and the relay never sees it. SkyMux recognizes these by field names and by long random text in the address, so it can miss one. Don't open private links in Express.
- If the local proxy has a password, as it does with `--lan-share`, Express pages do not open.
- Scripts never run on your device. If a page shows little without them, the relay can run them first and send you the result. That needs a browser on the relay: see [Self-hosting](self-hosting.md#pages-that-need-scripts). Without one, such a page opens directly.
- You can search a site from its Express page, in the box under the bar. Many sites whose own box needs scripts get one too. The relay can read what you search for, as it can read the answer. Something that looks like an email address or a card number goes straight to the site instead, encrypted.
- Other forms do nothing here, and each says so. That covers signing in, paying, and any form that asks for a password, an email address or a phone number. A page that is mainly for signing in opens directly. SkyMux recognizes these by names, so think before you type something private into a search.
- Expect to read, not to use an app. Video and anything that needs you to sign in work only on the full page.
- The relay keeps a page in memory while it is being sent and for 30 seconds after, so that a dropped connection can pick up where it stopped. It does not log the address, and writes no page to disk. A browser on the relay uses a temporary folder of its own, which is deleted with it a few seconds later.

A [test version](sealed-express.md) loads these pages inside a sealed part of a server, where not even its owner can read them.

The next page of a site usually repeats much of the last one. SkyMux remembers pieces of recent Express pages for up to an hour, in memory only, and tells the relay which of them it has, as short fingerprints. The relay skips those and keeps nothing itself. This is off for [sealed Express](sealed-express.md), where a smaller page would show that someone had been on the site before.

### Save pages for the flight

On good Wi-Fi before you board, tap **Save for the flight** on an Express page, or type an address at `http://127.0.0.1:8080/` and press the same button. The page then opens from your device at once, whether or not there is Wi-Fi, a relay or a connection to it. SkyMux itself has to be running.

- **Changes:** when you open a saved page that is more than five minutes old, SkyMux shows your copy first and then loads what changed. If the text or an image is different, a line at the bottom offers the newer version. **Update all** does the same for every saved page before you leave.
- **What crosses the satellite:** SkyMux tells the relay which pieces of the page it has, as short fingerprints, and the relay sends the rest.
- **Only pages you pick:** links on a saved page are not saved with it. Links that may hold a secret can't be saved.
- **Signed out:** a saved page is what the site shows someone who is not signed in, as with every Express page.
- **Limits:** 100 pages, at most 4 MB each to download. The oldest is never removed for you.

## Read ahead

An optional [extension for Chrome and Edge](read-ahead.md), and the browser inside the Android app, load the page you are likely to open next while you read. The browser loads it through SkyMux with its encryption intact, so the relay learns the same as for any visit: the site's name and the amount of data.

## What is stored on your device

- Saved pages, without encryption of their own, in a folder that only your user account can read: `~/.config/skymux/pages` on the command line, and the app's own storage on Android, left out of backups. Removing a page deletes its file.
- Android encrypts the relay token with Android Keystore.
- iOS and macOS keep it in the Keychain.
- On the command line, pass it with `SKYMUX_AUTH_TOKEN` or `--auth-token-file`, so it does not show in the process list.

The local proxy listens only on your own device unless you [share it](self-hosting.md#share-one-connection-with-other-devices). See the [threat model](../threat_model.md) for the full security design.
