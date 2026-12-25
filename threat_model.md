# Threat Model

## Project Overview

SkyMux is a Rust-native, cross-platform in-flight satellite Wi-Fi accelerator. It
multiplexes a user's traffic across several "carrier" connections to a ground
relay to hide satellite blackholes and cut latency. The workspace is a pure-Rust
Cargo workspace:

- `skymux-proto` — wire framing and flow control.
- `skymux-net` — mTLS PKI helpers, certificate pinning, rate limits, and the SSRF
  `EgressPolicy`.
- `skymux-core` — the client carrier pool / scheduler / metrics.
- `skymux-relay` — the ground relay (`skymux relay`: a WebSocket relay with a token, or mTLS with certificates) that
  performs the actual egress to the public internet.
- `skymux-service` — the website, paid passes and problem reports that `skymux relay` adds to it.
  The relay checks the operator token before it hands over an operator-only request.
- `skymux-client` — local SOCKS5 (`:1080`), HTTP CONNECT (`:8080`), 1-RTT Zstd
  "Edge" accelerator, and a local **control API** (`:19840`) that backs the
  Flight Deck dashboard.
- `skymux-eval` — the Replit supervisor and the allowlisted **Preview gateway**
  (`0.0.0.0:5000`), GEO simulator, benchmarks, and the `security-check` gate.
- `skymux-cli` — the `skymux` binary / subcommands.
- `skymux-ffi` — C FFI surface for the mobile / macOS apps.

On Replit, `scripts/replit-start.sh` runs `skymux-dev replit-run`, which selects a
mode from `SKYMUX_MODE`/deployment env:
- `geo-demo` (default) and `demo`: run a local relay+client simulation and expose
  only the allowlisted Flight Deck Preview gateway on `0.0.0.0:5000`. Proxy and
  control ports stay loopback-only.
- `relay-ws`: run the production WebSocket relay directly on `0.0.0.0:$PORT`,
  gated by a `SKYMUX_AUTH_TOKEN` bearer token. The Preview gateway is NOT started
  in this mode.

## Assets

- **Operator token** (`SKYMUX_AUTH_TOKEN`) — authorizes the token relay, mints pairing
  codes, reads bug reports, and is the key that device tokens are derived from.
  Compromise turns the relay into an open proxy for the attacker.
- **Device tokens** (`skd1.<id>.<mac>`) — what a paired device receives. They open
  carriers and nothing else. List an id in `SKYMUX_REVOKED_DEVICES` and restart the
  relay to shut one out. Devices paired before device tokens existed still hold the
  operator token; rotate it and pair them again.
- **Pass codes** (`SKYMUX-…`) — bearer credentials for the paid relay. The relay
  stores only a SHA-256 hash.
- **Session ids** — 128 random bits that each running client sends on all its carriers, after
  signing in and inside TLS. A signed-in caller who knows another device's id could take over or
  end its streams, so the id is never logged and the relay never tells it to anyone.
- **Problem reports** — what people send from the apps, scrubbed of credentials and
  stored without the sender's address. Kept in PostgreSQL when `DATABASE_URL` is set,
  otherwise in memory. Deleted after 30 days, and only the 500 newest are kept.
- **mTLS PKI** — CA + relay/client key pairs generated privately in `.cache/`.
- **User tunneled traffic** — end-to-end TLS is preserved for `:1080`/`:8080`;
  the relay sees destination host/port (and, for Edge mode, terminates TLS to the
  origin, which only happens with `--allow-edge-tls`).
- **The relay host's own network** — loopback / RFC1918 / link-local / cloud
  metadata reachable from the relay or client host; protected by `EgressPolicy`.
- **Operational telemetry** — metrics, carrier state, A/B probe results, and the
  diagnostic event log exposed by the control API / Preview gateway.

## Trust Boundaries

- **Public internet → Preview gateway (`0.0.0.0:5000`)** — the only internet-
  reachable surface in demo modes. Enforces a strict method+path allowlist and
  forwards a fixed set of GET read paths plus `POST /diagnostics/probe?rounds=3`
  to the loopback control API.
- **Public internet → token relay (`0.0.0.0:$PORT`)** — production relay. A WS
  upgrade requires the operator token, a device token, or an active pass. Without
  one a caller reaches the public pages, billing routes, `POST /pair/claim` and
  `POST /debug/report`.
- **A tunnel's first bytes** — up to 4 KB travel in the `Authorization` header of the WebSocket
  upgrade, after the token. They hold site names and the start of the browser's own encrypted
  connection. The relay uses them only after it accepts the token. A front proxy sees no more than it
  sees inside the tunnel, and that header is one that web servers leave out of their logs. This is not
  TLS early data, which stays off, so an outsider cannot replay it. A front proxy that repeats an
  upgrade joins the same session twice, and sessions ignore bytes they already have.
- **Front proxy → token relay** — TLS normally ends at a proxy, so every socket comes
  from one address. The relay believes `X-Forwarded-For` only from proxies listed in
  `SKYMUX_TRUSTED_PROXIES` (addresses, CIDR ranges, or `private`), and takes the
  right-most entry that is not itself a listed proxy. `hops:N` trusts a number of
  proxies instead, which is only safe where clients cannot reach the relay directly. A listed proxy must append to or
  replace the header. With no list, the header is ignored and all users share one set
  of attempt limits; valid tokens and public pages still work, but junk pairing
  attempts can delay other people's pairing.
- **LAN / aircraft Wi-Fi → client proxy + control ports** — loopback-only by
  default. A non-loopback bind is refused without proxy credentials, and without a
  bearer token plus TLS for the control API.
- **Web page or app → `skymux://` links** — anyone can open one. The app only
  fills in a form from it, and the person decides whether to continue.
- **Web page → browser in the Android app** — pages run in Android System WebView. The app adds no
  JavaScript bridge, and pages can't reach its files. The app asks each page for its links, and a
  page can answer anything, so the app loads only https addresses on the same site. Cookies, history
  and stored files are cleared when the browser closes, and page addresses are kept out of the logs
  that problem reports include.
- **Web page → read-ahead extension** — every page can choose its links, so a page can make
  the browser load other pages of the same site, which it could already do itself. The
  extension never runs a page's code, and reads only the byte counter and the round-trip time
  from the control API. On slow connections it also shows a page's words before the page is
  drawn. It parses the page's own reply in a document where nothing runs or loads, asks only the
  browser's cache for it, and copies text alone, never markup, into a closed shadow root that the
  page can remove but not read. In the Android app's browser it runs in an isolated world with no way to
  reach the app, and the site's content security policy binds it. `screens.js` keeps copies of a web app's screens in the memory of
  that page alone and shows them over it, in a frame without scripts or forms. A copy can be out of
  date: it is labelled with its age, never handed to the app, and thrown away in every tab of the
  site after signs that something was sent, deleted or signed out, or when a sign-in page or password
  field appears. Some of those signs are words, mostly English, so a copy can outlast an action with
  another name, such as a switch of accounts without a password. A tap on a link in a copy is passed
  on only to a link of the app with the same address and text that does nothing but open it. `videos.js` runs inside the page, in the extension and in the
  Android app's browser. It can do nothing that the page couldn't do itself and has no way to reach
  the extension, but a page can notice or undo it.
- **Device → what the relay learns** (`skymux_proto::learning`) — a device whose owner agreed sends
  how two sets of settings compared. Notes have a fixed form, a size limit and bounded numbers, and
  one that doesn't fit is dropped. The relay judges people, not results: four results make one say, a
  say is cut to what real results reach, and nobody speaks more often than people do on average,
  across devices with the same pass and across reconnects. No trial ends before 20 people had a say.
  Results that come faster than a device makes them are ignored, and lessons go out at most once an
  hour. People who lie together still move the result by their share of everyone who takes part, so
  many sign-ins can steer the settings, but only within their fixed limits. Only sums are stored. Who
  took part in a running trial is kept in memory only.
- **What the relay learned → every device** — a lesson can only hold settings from a fixed list
  within limits built into the app (`skymux_proto::tuning`), and one bad value refuses all of it. It
  is signed with a key made from the operator token. The device pins the first key it sees over the
  signed-in connection until the last lesson from it runs out, and refuses older lessons. So a lesson
  can make a device slower, but not run code on it or send its traffic elsewhere.
- **Relay → device, other ports** — a relay can name up to four ports of its own. The device tries
  them only at the relay's address, with the same certificate check, so the list can't send it
  elsewhere. Over plain `ws://` nothing proves who answers, so there the device ignores the list and
  uses only ports given with `--relay-ports`.
- **Relay → origin servers** — the SSRF boundary. `EgressPolicy` must block
  loopback, RFC1918, CGNAT, link-local/metadata, IPv6 ULA/link-local, and
  IPv4-mapped-IPv6 on both tunnel opens (`run_target_stream`) and edge requests
  (`run_edge_request`).

## Scan Anchors

- Internet entry points: `crates/skymux-eval/src/preview/` (Preview gateway) and
  `crates/skymux-relay/src/ws_http.rs` (`run_ws_relay`), which passes other HTTP requests to
  `crates/skymux-service/src/service.rs`.
- Relay sign-in: `trusted_proxy.rs`, `device_token.rs`, `pairing.rs`, `auth.rs`, and `passes.rs` in
  `skymux-service`.
- UDP relay for calls: `crates/skymux-relay/src/calls.rs`.
- SSRF enforcement: `crates/skymux-net/src/egress.rs`, applied by
  `select_allowed_addr` in the relay's `stream.rs` and `edge.rs`, and by the
  client's `probe/`.
- Control API: `crates/skymux-client/src/control/`.
- Android link handling: `SetupLink` in `ServerCode.kt`.
- Dev/sim-only (ignore unless proven reachable): `skymux-eval` GEO simulator,
  benchmarks, origin fixtures, `security_check/`, and the `demo`/`geo-demo`
  supervised child processes.

## Threat Categories

### Spoofing / Improper Authentication

Operator and device tokens are compared in constant time and carry at least 128 bits
from a random generator or MAC, so online guessing is not practical and a valid one is
always accepted. Passengers share an address, so a rejected credential must never
close that address to others: a failing pass backs off by pass and address together,
and an address has a refilling budget of *different* unknown passes. While the database can't
answer, a pass it hasn't confirmed opens no tunnel. The answer is then 503 instead of 401, and the
try counts against neither the pass nor the address.

Six-digit pairing codes are the weak secret. Each is random, single use, lives five
minutes and dies after twenty wrong guesses, a 1 in 50,000 chance per code. Guesses are
also limited per client, to fewer than twenty in five minutes, so cancelling a waiting
code takes more than one address. The relay says whether a code is unknown, expired,
used or cancelled. That tells a guesser nothing useful, because a finished code never
works again.

### Information Disclosure

Diagnostics must never include secrets, tunneled payloads or relay hostnames. The app
redacts bug reports before showing and sending them, and the relay scrubs them again.
A report still contains device model, airline, satellite provider and a free-text note.

The relay sees each destination host and port, when it was opened and how much was
sent. With `--allow-edge-tls` and an Edge listener it also sees those requests in
clear text. That mode is off by default.

By default the client opens sites that are closer than the relay directly (`nearer.rs` and `race.rs` in
the client), so SkyMux doesn't hide a device's address from sites or its destinations from the network.
Someone who needs that uses `--always-relay`, or the same setting in the Android, Mac and iPhone
apps. On Android and iPhone, the fallback for a relay that is down still connects directly.

- **What the network learns.** Nearness is found out by trying, so with a relay up to 150 ms away the
  network sees the lookup of, and a connection to, nearly every site on port 443, and a site that then
  goes through the relay may have seen the device's address in the connection that lost. That is what
  both see without SkyMux. With `--always-relay` nothing is looked up or tried for this.
- **What a network can do with it.** It can answer a lookup wrongly or accept connections itself, and so
  draw any site to the direct way. Website encryption is untouched, so it can block or delay but not read
  or change. If the site refuses, stays silent for a second or sends a TLS alert before it answers, the
  connection moves to the relay. A forged certificate is turned down by the app, which shows its
  warning. The client notices that the app hung up during the handshake and uses the relay next time.
- **Nothing is sent twice that a site acts on.** Only the TLS greeting goes out both ways, or again
  after a refusal. Early data and anything that isn't TLS goes one way.
- **Private addresses.** `direct/destination.rs` applies, and is stricter here: a name that leads to a
  private address is never opened directly by this path, so a network can't use it to point an app at
  a device beside it.

A client that was asked to use a second network joins it to the same session, so the relay learns
the device's address on both, and that they belong together. The client ties those connections to
that network and never uses it unasked. It counts what it carries and stops at the limit it was given.
On Android this is off by default. Once a person turns it on, the app asks each Wi-Fi network it joins
while SkyMux is on the same questions as flight detection does, to keep mobile data off on planes.

With `--sister-key-file`, relays in several places work together. The setup command makes that key
on every server, but without a second relay it opens nothing new. All relays hold the operator
token and the sister key, so they are one trust domain: whoever controls one controls all.

- Only the sister key lets a relay name others, and through them move devices to another server. It
  is random, must differ from the operator token, and never goes to a device, because older paired
  devices and command-line clients hold that token. The relay logs each new sister and who named it.
- A relay passes the sister key only to `wss://` addresses that its operator set or that another
  holder of the key named. Loopback and private addresses are refused unless the relay may reach
  them anyway. Sisters name each other, up to eight.
- A device takes the list only from the relay it was set up with, over TLS, asks that relay again at
  each comparison, and sends its credential to the relays on the list. That relay could pass the
  credential on by itself anyway. A device that pins a certificate ignores the list, and guests
  with a pass don't get it.
- A removed relay is shut out by a new sister key (`new-key`), which every remaining relay gets by
  joining again. Until then the others keep offering the key to its old address, whoever has it now.
  `SKYMUX_REVOKED_DEVICES` and a new operator token count only on the relays that got them.
- What a sister sends waits in this relay until the device takes it. All tunnels of one session
  together get at most 64 MiB for that, on top of its other data. Without room, a website is
  reached from here.
- For a website more than 30 ms away, the relay names the site to all of its sisters. The TLS
  greeting goes out twice only if it is complete and holds no early data, so nothing that a website
  acts on is ever repeated. Anything else goes from here after a sister was asked only if the sister
  says that it sent nothing. When the connection to it is lost, the stream ends. Every sister applies its own `EgressPolicy`, and declines sites that are
  far from it, so a request never travels on to a third relay.
- Which sister was fastest for a site is remembered for ten minutes within one session, never across
  devices. Otherwise timing would tell one person what another opened.

With `--express-pages`, which the hosted server and `deploy/install.sh` set, the relay loads pages that a person opens or saves
in Express, that they let the client pack, or that failed on Android and that they let it load
later, and can read those pages. The client sends the address, `User-Agent`
and `Accept-Language`, never cookies or the part after `#`, and withholds addresses that
look like they hold a secret: user info, telling field names, or a long random run in the
path. That check goes by names and shapes, so it can miss one. Pages are
held in memory under a random 128-bit id for up to 30 seconds after the last read, and
never longer than five minutes.

`skymux run npm install` asks a relay with `--express-pages` which versions npm will want
(`packages/` in the relay and the client). The relay learns the names and version ranges in the
project's `package.json`, on the command line and in its lockfile, but no names from a scope that npm
is set to load from another registry, and no addresses, which can hold a password. It answers with names and version numbers only. The client asks
`registry.npmjs.org` for the descriptions, with their hashes, over its own TLS connection, and serves them
to npm on the local proxy's address. So a relay can't bring in a package or a release that the
registry doesn't have. It can hide releases: npm then picks an older one that fits the range.
The client always asks for `latest` itself, so this works only for ranges that leave out the latest
release, and gives no warning. The names in the answer are checked before they become part of an address. Anyone can publish a
package, so its list is input from a stranger: names, ranges, tables and lists each have a limit. Per
person, two searches run at once and six more wait, still packed. Four run on a relay. Each ends after
60 seconds, 5000 packages, 128 MB of lists or about a second of choosing, and the computing counts toward the
same share of the cores as the person's Express pages. A relay
never sees npm's sign-in, because npm doesn't send it to another address.

`skymux run pip install` involves the relay only as a tunnel. The client serves PyPI's index on the
local proxy's address with only the addresses of the files changed, so pip checks each file against the hash
from PyPI. It answers only requests that call themselves pip or carry `x-skymux-run`. A website can
send neither without a preflight, which is never answered. Another program on the computer can use
both registries, as it can use the proxy. SkyMux asks PyPI for the packages that it expects pip to
need, which can be a few more than pip asks for. It never does so when pip has another index, since
names of private packages would then reach PyPI.

`skymux run ssh` sits between the person's terminal and `ssh`, as `script` or `tmux` do, and so handles
what is typed and shown, passwords included. It keeps the current screen in memory and writes nothing down.
Letters are drawn before their echo only after the echo of a letter or digit since the last Enter, arrow
or control key, and since the last output that was anything but an echo. So a question for a password ends it.
A program that stops echoing without any output would have what is typed next shown for up to
two seconds, or three round trips. So would letters typed ahead of a question for a password, if the
other side had already echoed the first of them.

All Express pages share the local proxy's address, so the client serves them sandboxed,
with no scripts or network loads, and never passes on headers or a redirect to a
non-web address from the relay. It answers only requests whose `Host` is that address and
which a browser marks as opening a document. The exception is `/picture`, the only address a page
may load from, which a browser must mark as an image. Each picture's address holds a name that the
relay makes with a random key, new each time the client starts, so a website
cannot find out which pictures the client holds.

The relay loads the pictures that a page lists after it sends the page, and nothing else but
stylesheets of the page that the site had not sent by then. It asks for those in an order and at
times that the reader has no part in. A
request from the browser only changes the order in which they are sent. A picture that failed, or that no page is
bringing, is never loaded again for that page. Otherwise a site could hide a missing picture behind
a style for `:hover` or a filled-in field, and learn when the reader moves the pointer or types.
Which
picture the relay loads next depends only on the page and on how soon the sites answer: while an answer
is overdue, pictures from sites that do answer go first. So what the browser asks for does not change
what a site sees, but a site can tell that another one on the same page is slow. The site can tell when the reader leaves before all are loaded, because the requests stop. A
page with more than 4 MB of pictures loads at the pace of the reader's link. The relay learns which
pictures the browser asks for. Someone who only sees the encrypted link sees
sizes and times, as with ordinary browsing. Sealed Express sends all pictures in the page and asks
for none.

A page's form can reach only the proxy's `/find`, which the browser enforces through the page's
content policy. The relay points a form there only if it is a search with one field to type in, sent
as an address. Forms that use POST, or whose names, hints or labels ask for a password, an email
address, a phone number or the like, send nothing, and their fields lose their names. The relay
reads what is searched for. Before that the client withholds text that looks like an email address
or a card number, and addresses that look like they hold a secret, and opens those directly over
HTTPS. All of this goes by names and shapes, mostly English ones, so it can miss something private,
such as a field explained only by the text beside it. For a page without such a form the relay may
use a search that the page or its site describes for browsers and search engines, but only one that
leads to the page's own site, because a visitor's comment could hold such a description.

With sealed Express, a test version that no released list of images turns on yet, a service inside an AWS Nitro
Enclave loads the pages instead, and the relay only passes on TLS that ends there. The enclave is
trusted; the relay, the server around the enclave and its operator are not. The rules, in
`proxy/express/sealed.rs` and `skymux-net`'s `attestation.rs`:

- The client accepts any certificate in the handshake and sends nothing but a challenge until the
  hardware has vouched for that certificate's hash, under Amazon's root, for that challenge, and
  for an image on the client's list. Debug enclaves report hashes of zero, which no list may hold.
- Later connections skip the proof only if they show the same certificate, whose key TLS checks
  each time and which never leaves the enclave. TLS sessions are not resumed. A proof counts for
  a day.
- A trust file can replace Amazon's root, for tests. The command line warns about it, because
  whoever made the file can then fake every proof.
- Without a trust file, the client believes the images in `skymux-net`'s `sealed_images.json`, which
  are part of the program, so whoever can sign an update decides. A relay cannot add one. CI builds
  every listed image again from its commit. While the list is empty, devices ignore sealed services.
- The relay offers its service in the answer that opens a WebSocket tunnel. A client with a list
  waits for that answer before the first page, and after one offer uses only the sealed service until
  it is restarted. A relay can leave the offer out and read pages, as with normal Express. The
  client's start page, which no relay writes, then says that the server can read them. Pages
  themselves make no claim, because a relay or a website could write the same words. mTLS relays make no offer.
- A failed proof never falls back to Express that the relay can read.
- The service loads only `https`, because the server around it carries its traffic. That server
  still sees site names, times and sizes, and can block or delay anything. It also looks up names,
  so it chooses which address answers, but TLS inside the enclave decides whether that is the site.
- Before the service makes its key, it mixes random numbers from the hardware into the kernel's
  and makes the kernel use them at once.
  It takes the time from the hardware too, now and every hour, so the server cannot make an expired
  site certificate count. Without either, it does not start.
- `skymux sealed-bridge`, on the server around the enclave, treats the enclave as a stranger, since
  it loads any page that people ask for: it connects only to port 443 on public addresses, only for
  the one enclave it was given, and checks every address that a name leads to. Whoever reaches the
  bridge can load pages, so it listens on `127.0.0.1` unless told otherwise.
- The bridge gives up a connection 30 seconds after either end closed it, so a website that never
  closes cannot use up all of them.
- The image's Linux has no network devices, no loadable modules and no user namespaces. Its build
  repeats byte for byte, so anyone can match the hashes to this source. The page browser is a
  ready-made Chromium from Playwright, pinned by its hash.
- The relay lets any signed-in device reach the service, at the one address its operator set, so
  `EgressPolicy` does not apply to it. The service cannot tell people apart, so the relay counts for
  it: six connections for each pass or paired device. The operator's own token has no limit. A page that lost its reader
  stays for 30 seconds, but makes room for others when all 32 places are taken.

What this protects, and what is untested, is in `docs/sealed-express.md`.

A reader can save Express pages on the device. The relay stores nothing for this: an update
names the pieces the device holds by 48-bit hashes, which tell the relay how much of the page the
reader has seen before. Only a form on the client's own page, checked by its `Origin`, can save,
update or remove a page. Files are readable by the user's account only. On a computer, any program
of that user can read them or open the list. On a phone, where any app can open the local address,
the list is served only to the SkyMux app; another app could still ask for one exact address and
see from the answer whether it was saved.

A reader can put saved pages in a file for another device. Nothing in such a file is trusted. The
receiver takes only addresses that it could have saved itself, and leaves a page it has as it is. A
page is left out if it unpacks to more than 8 MB or 5,000 pieces, which is checked while unpacking
because an iPhone gives the extension that does this about 50 MB. At most 50 unchecked pages are
kept, apart from the reader's own 100. Android asks before it adds a file that another app opens. A received copy stays marked as unchecked. Opening it makes the
relay load the page and refer to the pieces that match, so a changed piece is replaced by the real
one: a piece's name depends on the request's random id, which the sender cannot know. If the relay
cannot be reached, the client shows a page of its own first, because the sender controls everything
in the copy, a warning included. A reader can then open the copy anyway, sandboxed like every
Express page, with SkyMux's bar at the top and with forms that cannot be sent, since one could ask
for a password. The copy's own styles could still cover the bar, and its links work. Links in an unchecked page are not packed. The relay learns that the reader holds a
copy, as with an update. The file is not encrypted, and holds addresses and times of saving but not
why a page was saved. Sending all pages leaves out those that packing chose. SkyMux does not look
for nearby devices or answer them.

Packing is off until someone turns it on. The client then asks for pages that nobody tapped: stories
linked from saved pages and, with a second choice, front pages of sites opened often. The relay can
read them, and learns from the requests which sites someone returns to. The count behind that choice
holds site origins and days, stays in the folder of saved pages, and is deleted when the choice or
packing is turned off. IP addresses, names that only work on a private network and names that look
random are not counted. Links come from pages that the relay wrote, so the client puts each one through the same
check for secrets as a typed address, and follows only links to the same site, one step deep. It leaves out
addresses with words such as `unsubscribe`, `delete` or `confirm`, because opening one can do
something that nobody asked for. That goes by words, so it can miss one. The relay sends no cookies,
so what such a link can do is limited to what its address alone allows. A
website can choose which of its own pages are packed, within 12 per page and the limits on number and
size. On a phone, another app could ask for a page to be loaded later, as it could already ask for one
to be saved; the choices, the list and the space used are shown only in the SkyMux app.

On a computer, the client also loads the text of up to 12 pages that the open one links to, while
someone reads. This is on until they turn it off, and never happens with sealed Express, where the
sizes of those pages would tell more about the open one. The relay can read them. The site sees a
visit to each from the relay, without cookies and without its pictures or scripts. A tap shows the
text that is here and opens the page as usual, so the relay and the site see that as they would
without this. Someone who counts bytes on the way sees more of them. The relay packs these pages
together, so their total size also depends on how much they have in common. The links pass the same
checks as those that packing follows, so the same limits hold: words can miss a link that does
something, and a website can choose which of its own pages are loaded. The client reads the choice
again whenever a page arrives. When it is off, or the reader opens another page, the client hangs up
and the relay stops at once, with at most two pages half loaded. The client drops the pages when the
choices change. They stay in memory, at most 16 MB, and a tap after five minutes loads anew. In the
Android app all this is off until the person turns it on, and stops on any network but Wi-Fi that
costs nothing. While it is on, another app on the phone can open an Express page and so cause these
visits too, within the relay's limits, and could tell from how fast a page opens that an open one
links to it.

The client also keeps pieces of recent Express pages, in memory only and for up to an hour, and
names them to the relay when the next page of the same site is opened. The relay stores nothing for
this. Someone who takes over a running relay can still learn from the names which pages of that site
were opened within the hour, by loading those pages and comparing. Each name depends on the random
id of its request, so a site cannot prepare a piece that takes the place of another site's text.
Another app on the device could guess from the loading time that a site was visited within the hour,
and so might a website that opens the local address in a new window. Sealed Express names no
pieces, because the size of the answer would show a repeat visit to whoever carries it.

#### Reading on the website

With `--visitor-pages-per-day`, off by default, anyone can read Express pages at `/read` on the relay's
website, with no client, pass or device (`skymux-relay`'s `visitors`). There is no client to trust, so
the relay does what it would do:

- **Not an open proxy.** Only `GET` of a web page, which comes back rewritten and without scripts,
  through an `EgressPolicy` of its own: public addresses, port 443, whatever `--allow-private`,
  `--allow-loopback` or `--allow-edge-tls` allow devices. No cookies, no headers but the browser's name
  and languages, no scripts and no videos run on the relay. Limits count per browser, address
  (IPv6: /64) and website for ten minutes, and per address and in all for a day. A program can throw
  away the browser's id and claim to be a browser, so only the limits per address, per website and per
  day hold against it. Someone with many addresses can use up the day for all visitors. Visitors
  share one person's part of the processor and name lookups, and 12 of 32 pages, so people with a
  device keep the rest. Compressing a page for the browser is not part of that share. A page that
  takes longer than five minutes is cut off.
- **A stranger's page on our address.** The page is sent with `sandbox` and without
  `allow-same-origin` or `allow-scripts`, so it has an origin of its own: it cannot run code, read this
  website's cookies or storage, or load anything. Its links and searches go to `/read`, and a search
  can send nothing else. The browser enforces all of this through the headers, and the relay has
  also removed scripts and other forms.
- **Passing off a page as ours.** Someone could send a link to `/read` that shows a page of theirs
  under this website's name. So a page opens only from this website (`Sec-Fetch-Site`), or with a key
  that the relay put into a page for the same browser (an HMAC of its cookie). Any other link shows
  the address first and waits for a press of the button. An address that the same browser opened here in
  the last ten to twenty minutes opens again without asking, because Safari does not say that the Back
  button was used. For that the relay remembers an HMAC of the cookie and the address. A page can still cover SkyMux's bar with styles of its
  own, but it has no place to type a password that would send it anywhere. A search box could ask for
  something private. What looks like an email address or a card number goes to the site directly.
  Search engines are asked not to list these pages.
- **Who reads it.** The relay reads the address, the search and the page, and says so beside the box and
  on each page. An address that may hold a secret is not loaded by the relay but sends the browser to
  the site. Unlike with a client, the relay and any proxy in front of it have seen that address by then.
  Searches go to the search engine from the relay's address. The relay logs no address.
- **What stays.** The cookie is random, lasts a day and is not stored on the relay beyond the counts and visits of the last ten to twenty minutes.
  The browser keeps a page for ten minutes, so that going back loads nothing. Someone else at the same
  computer could open it again.

A website can make the relay ask other sites for up to 30 pictures and 32 stylesheets per page, as
with every Express page. The limits bound how often.

#### Answers

With `--answers-key-file` or `SKYMUX_ANSWERS_KEY`, off by default, the relay has an AI model answer
questions (`skymux-relay`'s `ask`). Only what someone types on the local `/ask` page goes this way.

- **Who reads it.** The relay and Anthropic read the question and the answer, and whoever runs
  Anthropic's search gets the search words. Websites hear nothing from the relay or the device. The
  relay writes neither to disk nor to its log, which counts only tokens and searches. It keeps an
  answer in memory until the device has it, for a day at most. Anthropic keeps requests under its own
  rules: 30 days for the default model. The device keeps its last 50 questions beside the saved pages,
  readable only by their owner.
- **Web pages are untrusted input to the model.** One can try to give it orders. The model has a
  single tool, searching, and it cannot open an address, sign in, send or buy anything, and it is
  given no secret. So a page can make an answer wrong, and no more than that. It could also make the
  model search for words of the question, which the search company has already. A page written to
  mislead can still win, so each answer says that it is AI and links to its sources.
- **What comes back is text.** The device escapes all of it. Links come only from the citations of the
  search, must be `http` or `https`, and open in Express. The relay removes characters that hide or
  reorder text.
- **Money.** Every question costs the relay's owner. A day has a limit for everyone, and one person
  with a pass or a paired device gets a quarter of it. The operator's own token has no share of its
  own, so whoever holds it can use up the day. The counts start again when the relay does. The
  spend limit in Anthropic's console is the one that always holds.
- **Asking twice.** The device chooses a random id for each question and repeats it after a lost
  connection, so the relay does not pay again unless it restarted. An answer goes only to the person
  who asked. The device sends a question only to the relay it was asked on, and gives up a day after
  the relay got it, because the relay forgets the answer then.
- **Other apps on a phone** can use the local page and write any `Origin`, so they can ask in the
  person's name and at the owner's cost. At most five questions are open at once, and the relay's
  daily limits hold. Such an app can't read or push out the person's open questions without their
  random ids.
- **One person** gets two of the eight places for questions being answered at once.
- **The key** goes only to an `https` address or to this computer, and is not logged.
- Something that looks like an email address or a card number is not sent. That is a help and not a
  guarantee: the page says who can read a question. With a sealed Express server nothing is sent.

Untested: the real API. Every test uses a stand-in.

### Elevation of Privilege / SSRF

Every caller-influenced outbound connection from the relay, and every diagnostics
probe, must pass `EgressPolicy` on all resolved addresses and then dial one of those
addresses without resolving again. That ordering is what defeats DNS rebinding. The
default blind relay allows port 443 only; port 25 always needs an explicit
opt-in.

With `--express-browser`, off by default, the relay also runs the scripts of Express pages, in a
headless Chromium started for one page and killed after it. Assume a page can take that browser
over. Chromium's own sandbox is off, because it needs privileges a relay should not have, so the
boundary is the jail in `express/jail.rs`, which the kernel enforces on every process of
the browser:

- seccomp refuses every socket but a connected pair of streams, and so any network or local
  service. It also refuses signals, tracing, new namespaces, io_uring, changing who may use a
  file, slowing other processes and memory that outlives the browser.
- It has no capabilities, even when the relay runs as root, and a crash saves no copy of its
  memory. The exception is a machine that hands such copies to a program while it limits them to 0
  for the relay: Linux ignores a limit of 0 there, and the relay may not raise it.
- Landlock allows reading programs, libraries and fonts, and writing to a folder deleted after
  the page. The relay's token, certificates, environment and memory are out of reach.
- The browser asks the relay for everything over a pipe. The relay loads it like any other part
  of a page: through `EgressPolicy`, with no cookies, at most 400 requests and 32 MiB per page.
  What scripts ask for never goes to a private or loopback address, even with `--allow-private`
  or `--allow-loopback`. Otherwise any website could read the relay's private network.
- The relay measures the browser ten times a second and ends it above 400 threads, 512 MB of
  memory in all, or 256 MB of disk. Free disk space and shared memory are measured for the whole
  machine, so a page that uses them up can also end the browsers of others at that moment. Their
  pages then open without scripts.

What a page gains by taking the browser over is that page and what its scripts could ask for
anyway. A flaw in the kernel's own code could still let it out, and only the listed system calls
are refused. Between two measurements it can go well over its limits (a test reached 700 processes),
so on a small server also give the relay limits of its own, such as systemd's `TasksMax` and
`MemoryMax`. With those, set `OOMPolicy=continue` too, or systemd stops the relay when the kernel
ends a browser. If the kernel cannot enforce the jail, the relay does not use the browser. The browser
can read all of the folder it is installed in; the relay refuses one that holds its own working or
home folder, but cannot know of keys kept elsewhere in it. A hostile page can also send requests of
its choice to public sites from the relay's address. No reader's cookies or sign-in go with them.
The result is cleaned like any other page, so it cannot run anything on the reader's device.

With `--express-video-encoder`, off by default, `ffmpeg` reads videos that strangers made
(`express/player.rs`). Assume a file can take it over. It runs in the same jail, and there it may
write no file and share no memory, so nothing it takes escapes the measurement of its own
memory. A person has one copy at a time, and one place always stays free for pages. It gets the video over one pipe, in parts that the relay
loads through `EgressPolicy` with no cookies, and answers over another. What a file gains by taking
it over is to choose the bytes of the video that its own viewer sees, which the device passes on
only as `video/webm`. A copy ends with its viewer, after a pause of 10 minutes, or after 4 hours.

A video link in an Express page goes to `/watch` on the device, which skips the check for secrets in
the address: the relay wrote the link, so it knows the address. Another website can link there too,
and learns nothing from it. The site hears of a viewer only once **Play video** is pressed, because
the video needs a ticket that only the player page holds. The relay then learns what is watched.

### Calls over UDP

With `--calls-listen`, off by default, the relay also carries UDP between Android phones and the people
they call (`calls.rs` in `skymux-proto`, `skymux-relay` and `skymux-core`). An open UDP relay would
hide attackers and multiply floods, so:

- **Only signed-in devices.** The relay makes a path with fresh random keys for each session and sends
  them over a carrier. Every packet carries a ChaCha20-Poly1305 tag. Packets that do not open, or
  that arrived before, get no answer, so scanning the port shows nothing.
- **Only call destinations.** Every datagram passes `EgressPolicy::check_addr`, so private, loopback and
  cloud metadata addresses stay out of reach, and so do the server's own addresses. Behind address
  translation, as in Docker, the relay knows its public address only from `--public-address`
  (`SKYMUX_ADDRESS`), which the container sets. Ports below 1024 are refused, and so are the ports of
  servers known to answer small questions with large replies. There are no names, so there is no
  rebinding.
- **Only wanted traffic.** One person can send an address 60 datagrams on all of its ports together
  without an answer, and can write to 128 addresses that do not answer. Both count for 5 minutes, over
  all sessions of a pass or a paired device. Everyone with the operator's own token or a certificate
  counts as one person. An answer allows more for 60 seconds. Only addresses that the device wrote to
  can write back.
- **No forged return address.** A device may change address in the middle of a call. A new one gets
  at most three times what came from there, until the device sends back a random value that the relay
  sent there.
- **Limits.** One path for each session, 4 for each pass or paired device, and 64 for everyone with the
  operator's own token or a certificate. A path has at most 32 app sockets with 64 destinations each,
  and carries 750 KB/s and 1500 datagrams a second each way.

What remains: a signed-in person can still probe 128 silent addresses in 5 minutes from the relay's
address, and any number that answer. The relay learns who a device calls and when, and the other
people in a call see the relay's address instead of the device's. The path hides what it carries from
the cabin network, but the relay sees what the app sent, so a call app without encryption of its own
can be overheard there.

The path must not get around an airline's block on calls (`Proof` in `skymux-tun`). Only app sockets
that begin with STUN, as call apps do, use the relay at all. Their first datagrams go out both ways, and
what the relay brings counts only after an answer came directly. Servers on the usual ports of call
apps must each answer directly. From then on, one question goes out directly every 5 seconds, and the
call leaves the relay after 5 of them in a row stay unanswered. They don't count while the relay has
been silent for 3 seconds too, because then the whole network is gone and nothing gets around anything.
After a change of network it starts over directly. Three gaps remain. The other person's phone often can't answer directly, because its router
expects only the relay, so the server where the two met has to stand in for it. A server
that ignores SkyMux's own questions is checked only while the app asks it something. And a network
that recognizes calls only by the amount of sound and pictures sees too little of them. This is a promise
about the app; it does not bind a client that someone else writes.

### SkyMux Home on a router

`skymux-home` runs as root on the router, because it changes the kernel's queues. It is kept small for
that reason, and uses no code from the rest of SkyMux.

- It opens no port and downloads nothing itself. `on` installs three packages with the router's own
  package manager.
- It reads byte counters and the answers to its own pings, never what people send. Nothing about the
  home's traffic is stored or sent anywhere.
- An answer to a ping comes from outside, so it is parsed as untrusted. A false quick answer would make
  every honest one look late, and hold the home at 128 kbps. So answers count only if they arrive on
  the internet card, which keeps out devices in the home, and repeat a random number that was in the
  ping. Someone on the way to the server, such as the internet provider, can still forge or delay
  them, but could slow the home down anyway.
- It removes only the queues and the filter that it added. It refuses to start on a card where another
  program limits the speed or filters what arrives, because that can be a firewall.
- With systemd it may only change the network and send pings. OpenWrt gives it all of root's rights.
- `--interface` and `--ping` end up in the service's start line, so only the characters of a network
  card's name and plain addresses are accepted.
- It manages only what passes through its own machine. It never redirects other devices' traffic to
  itself.

### Denial of Service

Express pages cost the relay more than tunnels do. Each has 20 seconds
to load its text. Its pictures then go at the pace of the reader's link, for up to five minutes.
Each is limited to 4 MiB per file and 4 MiB sent, at most 32 are held at once, and page work uses at
most one thread per core. Of all those pages, at most 48 pictures wait in memory for a core, 16 for one
person, as they came from the website. A picture is unpacked, to at most 8 MiB, only on the core that
shrinks it. A browser that runs scripts may use 512 MB. One
runs per 512 MB of memory, behind the relay in priority, and is the first thing the kernel ends
when memory runs out. The relay holds at most 64 MiB of answers for each, and one larger
file of up to 16 MiB for all of them together. On a small relay one
slow page can keep the only browser for 12 seconds, and other pages then open without scripts. One pass holds at most four of those pages, on all of its
connections together. A client signed in with the operator's own token or a certificate
gets four per connection, so such clients can still use up all 32 and deny Express, though
not tunnels, to others.

Request sizes, connection counts and the total time to send a request are bounded.
Unauthenticated callers share the relay's connection cap, but only get what connected devices leave
free. When a new connection finds none left, the oldest one that has not signed in ends, whether it
is silent or a visitor reading a page. A small machine takes at most one connection for each 128 KiB
of its memory. At most 512 requests over 16 KiB are read or answered at once. The oldest one that is
still arriving ends when another needs its place.
When a device disappears, its streams stay open for 15 minutes so that it can continue them. After the
first minute the relay keeps at most 4,096 streams, or a quarter of the files it may open if that is
less, and 256 MiB of their data, over all devices. A person gets at most a quarter of both. Everyone
with the operator's token counts as one person, and a sister relay has no limit of its own. A device
that doesn't fit loses its streams. Its room is free again within five seconds of its return.
While a device can't be reached, the relay keeps reading a little of each download, so that the
website doesn't give up. That data stays in memory, encrypted as the website sent it. It counts
towards the same 256 MiB, with at most 40 MiB for each stream. Four people can still use up everything.
Others then lose what they had open after a minute, or when the website gives up.
Each session keeps at most about 64 MiB of unacknowledged data and the same number of streams per
carrier as while connected.
The data of all sessions, uploads that a website does not take included, may use a quarter of the
memory that the machine, container or service has, and at most 1 GiB. A person's downloads together
may hold as much of it as is still free, and so may their uploads. So one person gets two thirds at
most, and always 4 MiB of each, however much the others hold. Over that, their downloads wait, and
the upload that holds the most ends. Everyone behind a sister relay's session counts as one person.
One person also has at most 2,048 connections to websites, and as many as are still free of 32,768,
or of one for each 128 KiB of a smaller machine, but always 128. The memory still runs out when
several hundred people do this together. Everyone with the operator's token is exempt from the last,
and counts by session.

## Known Gaps

- The read-ahead extension loads links before a person clicks them. It skips addresses and labels
  that suggest an action, but a site that changes something on a plain, innocent-looking link would
  be triggered. On slow connections it asks for up to 36 pages from each page read, and on quick ones
  for up to 20 that the pointer rested on for 65 ms. The Android app's browser, which follows the same
  rules on slow connections, asks for up to 20. They leave that out
  where someone seems to be signed in, since opening a page may mark something as read there, and for
  addresses of messages and the like. They can't tell on sites that hide signing out in a menu, or
  until a script has added it. Nothing is
  loaded early from IP addresses and local names, where a plain request often does something.
- In the Android app's browser, the app itself asks for a page that was loaded early, as if someone had
  typed its address. A hostile page can name up to 20 of its own addresses for that, and those can lead
  on to another site. That site may then get its `SameSite=Strict` cookies, which a link never brings.
  It matters where a site changes something on a plain request and relies on those cookies alone.
- The mTLS relay does not slow down failed handshakes, because that would lock out everyone at the
  same address. The same goes for the WebSocket relay until a device has signed in, and there a front
  end can make everyone look like one address. An address can have as many unfinished ones as the relay has connections free, and
  always 32, so a stranger at one address leaves room for the others. Over that, a new one ends the
  oldest at its own address. Only on a full relay can it end one of another address, and first one
  that is over five seconds old. With the default limit of 16,384 connections, one address can hold
  about 8,000 for up to 12 seconds each. Nine that fill up one after the other can take nearly every
  connection that is free for that long, and about 512 can keep it so. Devices still get in then,
  but not if their handshakes take longer than five seconds. A flood of junk handshakes still costs
  the relay processor time, and a fast enough one can push out a neighbor's handshake: about 8,000
  new ones within a round trip from the same address.
- mTLS client certificates cannot be revoked individually, and generated certificates
  effectively never expire. Losing one means generating a new CA.
- Direct Mode never connects to this device. It does follow a site name to a private address on
  ports 80 and 443, because airline sign-in pages live there, so a website can point its own name
  at a web server on the local network.
- `skymux fix` talks to the network as it is: it pings Cloudflare, Google and the router, moves test
  data to and from Cloudflare, and looks up 16 well-known websites and connects to them. Whoever
  runs the network can see that a check ran. When this device's own lookup is slow, Cloudflare is
  also asked for the website the person named and for their relay, unless the name is local. The result stays in a file that only the person can read.
- `skymux connect --fast-names` sends lookups to Cloudflare over plain UDP. Cloudflare and the network
  can read them, and a hostile network can forge the answers, as it can with its own name server.
  HTTPS still protects the pages, and connections to port 80 keep using the network's own name
  server. So do names in the hosts file, names without a dot, local endings such as `nas.local`, and
  the names that common routers answer to, such as `fritz.box`. Other names skip the network's
  filters, and a company's internal names under a public ending go to Cloudflare.
- `--lan-share` credentials cross the cabin Wi-Fi in clear text (HTTP Basic, SOCKS5).
- Any app on the same device can use the loopback proxy ports.
