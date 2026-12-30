# Changelog

What changed for people who use SkyMux. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/). Before 1.0, a minor version (0.**7**.0) may change
command-line options, the relay protocol or the C interface; a patch version won't.

## [0.11.0] - 2026-12-30

Live Wi-Fi spot and router finder on Android, deeper Wi-Fi diagnosis across every device, and full
CoreWLAN radio details on Mac.

### Added

- **Find a better spot on Android.** Open **Find a better spot** from **Fix slow internet** for a
  live 0–100 signal score, warmer/colder haptics, router delay, a 360° body-shield compass that
  points toward the router on any Wi-Fi, walk memory back to your best spot, and 802.11mc distance
  in meters when the access point supports it.
- **Deeper Wi-Fi identification and specific fixes.** SkyMux now spots sticky access points (when a
  much stronger AP for the same network is nearby), 5 GHz or 6 GHz twins while stuck on 2.4 GHz,
  asymmetric TX/RX link speeds, crowded channels with a cleaner channel suggestion, Bluetooth audio
  on 2.4 GHz, Battery Saver throttling, and common router brands (eero, UniFi, TP-Link, Netgear,
  ASUS, Google Nest, Linksys, Starlink, Xfinity) for tailored settings advice.
- **Full Mac Wi-Fi radio diagnostics.** The Mac app now reads live CoreWLAN signal, noise floor
  (SNR), channel, channel width, TX rate, Wi-Fi generation, and Low Power Mode, and passes them
  into **Fix slow internet**.

## [0.10.1] - 2026-12-28

Shorter, calmer screens in every app, and SkyMux says what is wrong when nothing loads. Devices with
0.9.0 keep working with a 0.10.1 server, and the other way round, so you can update them one at a time.
Version 0.10.0 was finished but never published.

### Changed

- **SkyMux says whose fault it is.** When nothing loads on a computer, the status page and
  `skymux connect` name the Wi-Fi, a missing sign-in or the SkyMux server. "On" now means that an answer
  came a moment ago. To find out, SkyMux asks Cloudflare, Google and Apple, or only the relay with
  `--always-relay`.
- **Your place stays put.** With words first, the full page takes over with the line you are reading
  where it was. It waits until that part of the page is there, which was 0.7 seconds later in a simulation.
- **The switch on Android is quieter and quicker.** It no longer pulses or fades, says "On" as soon as an
  answer is in, and ignores a second tap by a finger that bounces. The notification says only what is
  wrong.
- **Turning on Boost on Android no longer starts from nothing.** While the app is open, it connects to
  your server already. That ends when you leave the app or turn Boost off, or after two minutes.
- **Buttons answer your touch.** On the website, Express pages, Android, iPhone, the Mac and in the
  browser extension, a button gives a little while you press it. If your device is set to reduce
  motion, the website, iPhone, Mac and extension dim it instead.
- On iPhone, buttons and messages ease in when SkyMux changes state, instead of jumping.
- **Screens say less.** The apps and the extension show what you need to decide, and keep the rest one
  tap away: an info button in Settings, "Numbers" after a check on Android, and "More options"
  in the extension's menu.
- **Shorter screens in the apps.** Details moved from the home screen to Settings on Android, iPhone and
  the Mac. On Android, "Record this Wi-Fi" and the phone test are in Details, shaking to report is on the
  report screen, and Settings keeps its advanced part folded. On iPhone, saved pages and packing share
  one screen. "Pack for me" is now called "Pack before a flight" everywhere.
- **One look everywhere.** The apps and the browser extension now share the website's colors, wing and
  type, in light and dark. Orange marks the one thing to do, and teal means that SkyMux works.
- **The big switch turns teal only when SkyMux works.** While it connects or waits, the switch stays grey,
  and an icon on its thumb shows what is wrong. The text below no longer jumps.
- **Rows open things and buttons do things.** Parts that fold keep one name and show an arrow, instead of
  a button that changes from "Show" to "Hide". On Android and the Mac, using a pass code or your own server
  are rows below the prices.
- The home page says which Android and macOS versions SkyMux needs, instead of hiding it behind an icon.
- The extension's menu says which site its last switch is for, and opens without its switches moving.

### Fixed

- With text at 200%, pages on the website no longer scroll sideways on a phone.
- On iPhone, Close, Remove server and Privacy policy react to a touch anywhere on the button, not only
  on the words.
- Screen readers no longer hear the status page repeat itself every few seconds.
- On Android, the question about helping SkyMux get faster no longer looks like a warning.

## [0.9.0] - 2026-12-24

Find out why the internet is slow, fix it, and keep it quick for the whole home. Versions 0.7.0 and
0.8.0 were finished but never published, so everything that is new since 0.6.8 is in this release.

On recordings of real plane Wi-Fi with high satellites, a typical web page showed its first text after
3.6 seconds with Boost instead of 4.9, after 2.2 with Boost and the Chrome extension, and after 1.2 when
opened in Express. The recordings were played back; nobody has measured SkyMux on a plane yet. Large
downloads are not faster there.

### Before you update

- **Update your relay and all your devices together.** The way they talk has changed, so a
  device with an older version can't connect until you update it.
- **Rotate the relay's token, then pair your devices again.** Every device paired before 0.9.0 holds
  the token that controls the relay. Now each device gets its own, and you can shut one out with
  `SKYMUX_REVOKED_DEVICES`.
- **If you ran `skymux pair-code` without `--relay`, rotate that relay's token.** Earlier versions sent
  it to skymux.replit.app.
- **If your relay sits behind Replit, Caddy, Cloudflare or another HTTPS front end,** set
  `SKYMUX_TRUSTED_PROXIES`, or all its users share one limit on sign-in attempts.
  `GET /debug/proxy` suggests the value.
- **Commands were renamed:** `client` is now `connect`, `relay-ws` is `relay`, and `pair-code` is
  `pair`. The old names are gone.
- `deploy/flight-day-setup.sh` is gone. Use `deploy/install.sh` for a relay.
- SkyMux listens only on the device it runs on. The dashboard is now a small status page, and sharing
  a computer's SkyMux with other devices is gone, along with its passwords, tokens and certificates.
- The speed check is gone. Fix slow internet compares pages with and without SkyMux, and finds the cause.
- `skymux doctor` is now part of `skymux fix`. `skymux fix --setup-only` checks just that part.
- Edge mode is gone, with `--accel-listen`. `--allow-edge-tls` is now `--allow-all-ports`, because it
  only lifts the port limit, remembers site addresses for a minute and logs addresses.
- Relays no longer connect to port 25, which is for sending mail between servers.
- The Android download no longer installs on Chromebooks or emulators with Intel or AMD chips.
- Building from source needs Rust 1.88 or newer, and 1.91 for the phone library.

### Added

- **Install packages on a plane.** `skymux run npm install` and `skymux run pip install` take a fraction
  of the time, and pick the same versions. On recordings of real plane Wi-Fi, a small web project
  installed in 23 seconds instead of 150, and a Python web framework in 35 instead of 176.
  `skymux run` also works for `git`, AI coding tools and any other program that follows the proxy
  settings. With npm, the relay learns which packages you install. See
  [Coding on a plane](docs/coding.md).
- **Letters show at once in a remote terminal.** With `skymux run ssh my-server`, what you type doesn't
  wait for its echo from the other side of a satellite. The server needs nothing new. See
  [A remote terminal](docs/coding.md#a-remote-terminal).
- **Read a page without installing anything.** Someone on slow Wi-Fi opens `/read` on a relay's website
  in any browser, types an address or a search, and gets one small copy of the page. The relay can
  read those pages. It is off until the relay's owner sets `--visitor-pages-per-day`.
- **Load the next stories while you read, on Android.** While an Express page is open, the app can load
  the words of up to 12 stories it links to, so a tap shows them at once. Your server can read them, and
  the site sees those visits. Off until you turn it on under **Express pages**, and only on Wi-Fi.
- **Pages load when the signal returns, on Android.** When a page or search in SkyMux's browser can't
  open, tap "Load it when I'm online". SkyMux loads it by itself, even after you close the app, and one
  notification opens it. You can have it do this for every page. It never repeats an order or another
  form, and waits for Wi-Fi unless you allow mobile data. It needs Boost, and the server can read these
  pages.
- Saved pages on Android open without turning SkyMux on.
- **A two-minute test for your phone.** In the Android app, Settings > Phone test checks that your
  browser, calls and other apps work through SkyMux, and that it copes with moving between Wi-Fi and
  mobile data and with waking up. It ends in a report that you can copy.
- **Downloads finish after a gap in the connection.** SkyMux and the relay now keep what was open for
  15 minutes instead of one, and the relay keeps the website from giving up on HTTP/1.1 downloads. See
  [How SkyMux works](docs/how-it-works.md#when-the-connection-is-gone-for-longer).
- The browser extension resumes downloads that broke off, once SkyMux is connected again, however long
  the gap was. It needs permission to see your downloads, and has a switch.
- **Open a site without the relay.** Some sites turn away visitors who come through a server. On
  Android, choose "Open … without Boost" in the browser's menu, or "Sites without Boost" in Settings,
  which covers every app. On a computer, start with `skymux connect --without-relay example.com`.
  The site then sees your own address, as it does without SkyMux.
- **Find out why the internet is slow.** `skymux fix` names the part to blame, such as the Wi-Fi, the
  router's queue, the provider or a backup running in the background. It says what you can do, tries
  what SkyMux can do and opens a test page with and without it. Add a website, as in
  `skymux fix example.com`, to check that one too. See
  [Troubleshooting](docs/troubleshooting.md#websites-are-slow).
- **Weak, crowded or on the slow band.** When the Wi-Fi is to blame, the check on Android, Mac and Linux says
  which of these it is, because each needs something else from you.
- **Fix slow internet on Android.** The new first row on the home screen runs the same check. It shows
  the cause, what you can do, and how fast a page opens with and without the fix, which you can then
  turn on with one tap. Check again after changing something to see whether it helped.
- **Fix slow internet on the Mac.** The menu bar app runs the same check and offers to keep what helped.
- **Fix slow internet on iPhone.** The new first row on the home screen runs the same check. It also offers
  to turn Boost on when that helped, and says how to set a faster lookup for the Wi-Fi you are on.
- **Faster website lookup on Android and Mac**, in Settings. Without Boost, SkyMux then asks Cloudflare for
  website addresses, for networks that are slow at it. It is off by default.
- `skymux connect --fast-names` looks websites up at Cloudflare, for networks that are slow at it.
- **Load the next pages while you read.** Express can load the pages you are likely to open next, so a
  tap shows one at once. On recordings of real plane Wi-Fi, 44 of 53 news stories showed their text at
  once, for 14% more data than Express alone. It loads the text of up to 12 pages, and a page's pictures
  when you open it. Your server can read them, and the sites see those visits. On by default on
  computers; to stop it, turn off **Load the next pages while I read** on the Express page. See
  [How SkyMux works](docs/how-it-works.md#load-the-next-pages-while-you-read).
- **Put your relay in several places.** Devices use the nearest one, and change by themselves when you
  travel, also in the middle of a flight. A website far away is reached through the relay close to it.
  `sudo docker exec skymux-relay add-location` prints what to run on the new server. See
  [Several places](deploy/README.md#several-places).
- **Give your relay a second port** with `--second-port`, for networks where port 443 is blocked or
  broken. One connection tries it, and the others follow if theirs doesn't work. See
  [A second port](deploy/README.md#a-second-port).
- **Use two networks at once.** `skymux connect --also-use en7` adds a second network, such as a phone
  on a cable, to your Wi-Fi. Their speeds add up, and a download survives losing one of them. It is off
  until you turn it on, and stops at a data limit. It needs a relay. See
  [Using two networks at once](docs/two-networks.md).
- **Add mobile data to weak Wi-Fi on Android.** Turn on "Add mobile data" in Settings, and SkyMux with
  Boost uses both at once. You choose a monthly limit and see how much was used. It is off by default,
  and stays off in flight mode, while roaming and with Data Saver on.
- **SkyMux Home keeps every device at home quick, from your router.** While someone uploads or
  downloads, calls and pages on all other devices stay fast, TVs, consoles and guests' phones
  included. It finds your line's speed by itself. It runs on routers with OpenWrt and on Linux. See
  [Keep the whole home quick](docs/home.md).
- **SkyMux can pack for a flight by itself.** Turn on "Pack for me", and it keeps your saved pages
  current on good Wi-Fi. If you allow it, it also saves the stories they link to and the front pages
  of sites you open often. It is off by default, waits for Wi-Fi on phones unless you allow mobile
  data, and shows the space it uses. The server can read the pages it loads. On an iPhone it packs
  while SkyMux is on.
- **SkyMux gets faster as people use it.** Devices whose owners agree compare two ways of sending while
  they browse, and what works best goes out to everyone. The Android, iPhone and Mac apps ask once, and
  `skymux share on` does the same in a terminal. It shares how the two compared and roughly how fast
  the network is, never sites, pages or places. What `skymux fix` finds slow, and whether a fix helped,
  counts too. See [How SkyMux learns from everyday use](docs/learning.md).
- When an Express page can't load, "Load it later" fetches it as soon as there is a connection.
- Switch back to the Boost server you used before, on Android and Mac, without a new code.
- The Mac app says so when you join plane Wi-Fi, and turns SkyMux on with one click. It asks five
  airline pages whether you are on a flight. You can turn this off in Settings.
- The Mac app opens your saved pages without Boost and without internet.
- A Wi-Fi recording ends by saying whether several connections were faster than one there.
- The Android browser can send files to a site, and says what to do when a page doesn't open.
- Typing something other than an address in the Express box offers a web search.
- Search a site from its Express page, in the box under the bar. The relay loads the answer, so it
  can read what you search for. Sign-in, payment and contact forms still work only on the full page.
- That search box also works on sites that build their own with scripts, such as GitHub, MDN and the
  BBC, and the answer waits for its results.
- Express opens sites whose program is one very large file, such as Bluesky.
- On iPhone, save Express pages for the flight, open them without internet, and switch back to an
  earlier server.
- **Your own relay can carry calls from Android phones and repair their sound.** Voice packets travel
  twice while packets are getting lost. On a simulated satellite link that loses 6% of packets, a
  voice call lost 5% of its sound before, and now none. It needs an open UDP port: add `--calls` to
  the install command, or start the relay with `--calls-listen`. SkyMux uses it only where the
  network lets the call through by itself too, so an airline's block stays in force. A call
  through a meeting server goes on after a gap of up to about 15 seconds.
  See [Calls and video on bad Wi-Fi](docs/calls.md).
- The Chrome and Edge extension has a button that opens the page you are on in Express.
- The browser extension shows a screen of a web app right away when you open it again on a slow
  connection: a copy with its age on it, until the app has the real one. See
  [Saved screens](docs/read-ahead.md#saved-screens).

### Changed

- **On a computer, sites closer to you than the relay now open directly.** On ordinary Wi-Fi a relay in
  another region could only make them slower. SkyMux tries both ways at once when you first open a
  site, so far sites lose hardly any time. A connection that the Wi-Fi blocks moves to the relay. With
  a relay more than 150 ms away, as on most satellite Wi-Fi, nothing changes.
  **This shows more to others:** those sites see your own internet address instead of the relay's, and
  the Wi-Fi's owner can see which sites you open, as without SkyMux. Their downloads also break off when
  you change network. To send everything through the relay, start with `skymux connect --always-relay`
  or turn on **Use Boost for nearby sites too** in the Mac app's settings, under Advanced.
  On phones nothing changes unless you turn that setting off, because they change network often.
  [How it works](docs/how-it-works.md#sites-closer-than-the-relay).
- The SkyMux server and relays from `deploy/install.sh` offer Express without a setting. You still
  choose each page, and the relay can read only those. Turn it off with `--no-express` in
  `deploy/install.sh`, or `SKYMUX_EXPRESS_PAGES=false` on Replit. A relay you already run keeps what
  it had.
- The Chrome and Edge extension no longer guesses the next page while SkyMux adds mobile data to
  weak Wi-Fi, and neither does the browser in the Android app.

### Faster

- **Links on satellite Wi-Fi without a relay.** Behind any proxy on the same computer, Chrome takes a slow
  network for a fast one and fills it. So on a high satellite, SkyMux without a relay now hands browsers
  that use its automatic setup, as with the Mac app, straight to the sites. On recorded planes a clicked
  link then showed its text as soon as without SkyMux. Before, it took 1.3 times as long on average.
  Browsers with the SkyMux extension stay.
- Downloads and small requests go on sooner after your connection was gone for a few seconds, as in a tunnel. In our
  tests, a download went on after 0.2 seconds instead of 0.7 on mobile data, and after 2.8 instead of 3.9
  on a high satellite. The connections were simulated.
- **Pages open sooner while something large downloads or uploads.** SkyMux now measures the link by when
  data arrives there, sends large files at a steady pace instead of in bursts, and reports arrivals for
  all connections at once. Over 12 simulated links, from hotel Wi-Fi to satellites, a page opened during
  a download showed its first text about a quarter sooner, while downloads were about as fast as before.
  On an uplink of 0.2 Mbps, small requests during an upload took 2.8 s instead of 10.7. On cafe Wi-Fi
  they took 60 ms instead of 50. The relay and the apps need the same version.
- **The first photo or file you send on a plane with a high satellite arrives sooner.** SkyMux finds out how
  fast the way up is while nothing else is going on, instead of during the upload. That sends 42 KB once
  after starting, or 84 KB if a lost packet spoils it, and only where a round trip takes 0.2 s or more.
- **Pages no longer wait for updates and photo backups.** Transfers with iCloud, OneDrive and Apple,
  Google and Windows updates pause while a page loads, for at most 20 seconds at a time, and run at
  full speed otherwise. On a simulated satellite link, a page beside a photo backup finished in 7.8 s
  instead of 9.4, about as fast as with no backup at all.
- **Links open sooner on Starlink, 4G and ordinary Wi-Fi with the Chrome extension.** It asks for the page as
  soon as you point at a link or press the mouse button. On recordings of
  Starlink, 4G, cafe and train connections, a clicked link showed its first text about 1.5 times as fast as
  without SkyMux. Without the extension, links there still open slower than without SkyMux.
- **A clicked link no longer waits behind the rest of the old page.** The relay took up to several megabytes of the
  old page from a website ahead of time, and the new page came after them. Now it takes about as much as
  your connection can use, and a new request goes first.
  On recordings of planes with less than 2 Mbps, the next page showed its first text after 4.1 seconds instead of
  4.8. That is still slower than without SkyMux, where it took 2.6.
- **The Chrome extension has the words of up to 12 linked pages ready while you read.** In a test over
  recordings of planes with high satellites, the next page showed its first text after 0.7 seconds
  instead of 1.2. It uses 0.1 to 0.3 MB more for each page you read, and skips links that do something,
  such as signing out.
- **The Android app's browser does the same on slow Wi-Fi.** On an emulator with 600 ms of delay, a linked
  page whose words were ready showed text 0.2 seconds after the tap instead of 1.0. It works only on Wi-Fi,
  and stops at about 3 MB for a page you read.
- **Read a page before it has finished loading.** On a slow connection, the browser extension shows a
  page's headings and paragraphs as soon as they arrive, instead of a white page until all styles and
  scripts are there. The site gets no extra request, and the relay still can't read the page. On
  simulated satellite links the first text of a heavy page appeared after 1.5 s instead of 3.4 s, and
  after 2.5 s instead of 28 s at 0.36 Mbps. The whole page can finish one to three seconds later. You can
  turn it off in the extension.
  The browser in the Android app does it too, with a switch in its menu. That needs Android System
  WebView 146 or newer, which Google Play installs by itself on most phones.
- **The first reply of a page arrives sooner after a pause.** Its last part no longer waits on one
  connection while the others have nothing to do. On two simulated satellite links with a round trip
  of about 600 ms, a page's HTML took 0.67 s instead of 0.87 s when no packet was lost.
- **Silent videos wait until you press play.** With SkyMux on, the browser extension and the browser in
  the Android app no longer let sites load videos by themselves. On a first visit to 18 popular sites
  that did, over a simulated satellite link, the first 30 seconds took 75 MB in total instead of 121.
  Pages show their text no sooner. In the extension you can turn it off, for one site or for all.
- **Express pages load the pictures you can see first.** The relay sends pictures in the order it
  guesses you will see them, and what your browser asks for moves to the front. Before, small
  previews of all pictures came first, even of those in closed menus. On 23 real sites over simulated
  links, the first screen was complete about 8% sooner on satellite links and 31% sooner on a fast
  one, with a little less data. Saved pages work as before.
- **Pages load much faster during an upload.** An upload also delays the reports about what has
  arrived, and SkyMux took that for a full link and slowed the page down. On two simulated satellite
  links, a heavy page during an upload now finishes in less than half of the time it took before.
- **Pages finish sooner on links that lose a lot of data.** SkyMux no longer mistakes what waits
  behind a lost packet for a full link. On a simulated 2 Mbps satellite link that loses 6% of its
  packets, a heavy page finished about a tenth sooner.
- The first new page during downloads waits less often on slow links. SkyMux sometimes took such a
  link for a fast one and queued up too much.
- **A call no longer suffers from a download on the same Android phone.** SkyMux notices a call and
  leaves room for it in both directions. On a simulated satellite link with a download running, the
  call's added delay fell from about 200 ms to under 10 ms, and downloads slowed by about a fifth
  while it lasted.
- **The next Express page of a site costs less.** SkyMux remembers pieces of the site's recent pages
  for up to an hour, in memory only, and the relay skips the ones you already have.
- **Pages keep their share of busy Wi-Fi.** When someone else on the same home, hotel or cafe Wi-Fi
  was downloading, SkyMux held back too much. On simulated home and hotel links, pages now finish in
  a quarter to 60% of the time they took before. Satellite links work as before.
- **SkyMux no longer starves on crowded Wi-Fi.** When other people's downloads kept the access point's
  queue full, and some of them sat far away from it, pages could take longer with SkyMux than without.
  Your own relay now competes for its share of such a queue, and goes back to normal when the queue
  is gone. On a simulated fast satellite link behind such an access point, a heavy page took 9 s
  instead of 40. On satellites with a delay of 600 ms this rarely helps yet.
- **Small requests wait less for a napping Wi-Fi radio.** To save power, a device's radio sleeps a
  moment after the last packet, and an answer then waits at the access point for up to a tenth of a
  second. SkyMux now keeps the radio awake while an answer is due. On a simulated fast satellite link,
  with a radio that sleeps after 40 ms, a small request took 138 ms instead of 184, and 203 ms instead
  of 327 in Direct Mode. The radio was on for 41% of the time instead of 31% during steady small
  requests, so expect a little more battery use. No real phone was measured.
- The `skymux` command is a smaller download: 6.6 MB instead of 9 MB on Linux, at the same speed.
- A relay with a database accepts connections as soon as it starts, instead of waiting for the
  database first. All the connections a device opens at once now share one check of its pass.
- Pages and small requests wait less behind a large download when the relay is near (a round trip under
  0.2 s, as on Starlink planes, home and cafe Wi-Fi). The download makes room at once instead of only
  after a queue has shown. On simulated and recorded links, first text came 13% sooner and downloads
  were as fast as before.

### Fixed

- Android: the main switch stays in its place when SkyMux turns on, so a quick second tap no longer misses it.
- On Android, SkyMux turns on soon after you sign in to the plane's Wi-Fi, also when you signed in with
  your browser. Before, that could take ten minutes.
- On Android, SkyMux comes back by itself when Android ends the app to free memory.
- On Android, an update of the app no longer turns SkyMux off.
- After an Android phone moves between Wi-Fi and mobile data, lookups that chat, mail and phone apps
  use to find their servers are asked of the new network and no longer of the old one.
- On Android, apps' connections are no longer cut after a quiet minute, so messages arrive, chat
  apps stop reconnecting, and a paused download can continue.
- On Replit, a relay that crashed or ran out of memory starts again by itself. Everyone's devices then
  reconnect.
- If the relay loses its database connection, it recovers within seconds instead of about 16
  minutes, and `skymux connect` keeps trying instead of saying your pass was rejected.
- When the database takes seconds for each answer, people with a pass still get in. The relay asks about
  everyone who waits at once, instead of one after the other.
- Express pages show their text within about 1.5 seconds when one of the site's stylesheets is slow
  or never answers, instead of after 5 to 15 seconds.
- A few people who open Express pages full of large pictures can no longer fill a relay's memory.
- Pictures on an Express page no longer wait for ones that never load, and saved pages keep the
  pictures that work.
- Many devices on one plane or home network now reconnect to a certificate relay in one try after an
  outage, even while strangers flood it with unfinished connections.
- Many downloads at once on a fast network no longer freeze for seconds or fail while the Android VPN
  is on.
- SkyMux on a computer now handles thousands of connections at once, where it could stop at 122, and
  says so instead of hanging when it is full.
- A relay with 1 GB of memory no longer runs out when many people open Express pages on a stalled
  connection.
- One person can no longer fill a relay's memory with downloads that they don't take or uploads that a
  website doesn't take. Two passes were enough to end a relay with 4 GB, for everyone.
- A pass moves 20 GB in 24 hours at full speed, and 2 Mbps after that. Nothing limited what one pass
  could cost the relay's operator. Devices paired with your own relay have no such limit.
- In rare cases a page or connection never got its first data and hung, when the relay answered faster
  than the device had noted what it asked for. This needed a busy device and a relay close by.
- **A plain `http://` site can no longer get, or answer, a request meant for another.** This could
  happen when an app reused its connection to SkyMux's HTTP proxy, and the first site kept its own open
  although SkyMux had asked it to close. The request's cookies went along, and the app took what came
  back for the other site's answer. Sites on `https://` were not affected.
- The first page after turning SkyMux on, changing networks or waking up arrives a round trip sooner
  on computers with a hosted relay, about 0.6 s on a satellite. What the page sends first travels
  with the request that opens the tunnel.
- `skymux connect` with a token starts at once. It used to ask the relay about the token first, which
  took about 2 s on a satellite.
- **SkyMux connects after a sign-in page.** Some Wi-Fi gives out its own address for every site until you
  sign in. SkyMux kept that address and never connected, until you turned it off and on.
- **Pages load on Wi-Fi that silently drops large packets.** SkyMux said it was on, but nothing loaded.
  It now notices and sends smaller packets there. Not on a Mac or iPhone, which don't allow it.
- A lost name lookup no longer holds up connecting for 5 seconds, and after the first time SkyMux
  doesn't need the lookup.
- On computers, SkyMux notices by itself when you change network or wake the computer.
- After a long sleep, the first page no longer fails and has to be loaded again.
- **Sites you have open keep working when the relay goes down.** On Android they hung until the relay was
  back, for up to 15 minutes, while new sites opened directly. Now a page that waits 10 seconds for a
  relay that is gone is asked for again directly. Downloads still wait for the relay.
- **The Mac app does the same,** where an open page hung for a minute, and says "On, without Boost"
  meanwhile. Sites then see your Mac's own address. `skymux connect` still waits for the relay, unless
  you start it with `--direct-when-down`.
- A site whose first address is down opens through its next one.
- On Android, SkyMux now notices at once when the phone moves between Wi-Fi and mobile data. While it was
  on, Android told it only about its own VPN, so it had to find out from connections that stopped working.
- On Android, turning on Boost while SkyMux was already on could leave some apps offline until SkyMux
  restarted, while it said "On with Boost".
- **A lost name lookup costs a website 0.7 seconds instead of 5.** The relay asks again sooner.
- One device whose name lookups get no answer can no longer hold up everyone else's on a relay.
- `deploy/install.sh` adds the command `skymux` to the server, so `skymux pair` works there as the apps
  say. When it can't get a certificate, it shows the whole error, and afterwards it says which port to
  open if a device can't connect.
- A relay ran out of connections at 32 devices, and its own website stopped answering. It now has
  room for about 2,000 devices. On Linux it raises its own limit on open files, and takes fewer devices
  where the system allows fewer than 32,768.
- Strangers who hold connections to a relay without signing in can no longer lock devices out. When the
  relay is full, the oldest of theirs ends.
- On Android, SkyMux needs less of the processor when apps keep many connections open. With 800
  open, a download took 3.5 times as much work as with none, and now takes the same.
- An Express page could end early after a dropped connection while the server was busy, because the
  server made room by discarding any page that nobody was reading at that moment. Now it is the oldest.
- Turning on Boost, or changing networks, could now and then freeze everything that goes through the
  server until SkyMux was turned off and on. The app still said "On with Boost".
- On some older websites, the first swipe or turn of the mouse wheel on an Express page did nothing.
- The website says that SkyMux is free on the Mac too, tells you to install the app before you open it
  with a new pass, and scrolls to messages such as "Checkout canceled" that were out of sight.
- Express pages of sites whose style sheet loads Google Fonts before other style sheets could lose
  those other styles.
- Without Boost, SkyMux took slow satellite Wi-Fi for fast on planes whose equipment answers in place
  of websites. It now goes by how long websites take, so the apps suggest Boost and Words first
  turns on.
- Words first works from the first page after you turn SkyMux on.
- The Android and Mac apps say what is wrong with a mistyped or incomplete pass code.
- The app and the relay could keep a processor busy for up to 0.3 s when a connection went quiet in the
  middle of a transfer.

### Known issues

- Not yet tried on a real flight. The speed improvements were measured on simulated satellite links.
- On Android, if SkyMux crashes it stays off until you turn it on again. Your apps stay online.
- Apple hasn't notarized the Mac app yet, so macOS blocks its first launch. The website shows how to
  open it.

## 0.7.0, first published as part of 0.9.0

SkyMux is now one switch in every app, works without a relay, and says On only when pages really
load. Relays can also send small copies of pages, and pages can be saved before a flight.

### Added

**Express pages**

- The relay loads a page on the ground and sends one small copy, text first, with images small at
  first and then sharp. Open `http://127.0.0.1:8080/` and type an address. The relay can read pages
  opened this way, and only those.
- Save pages for the flight. A saved page opens at once, even without Wi-Fi or a relay, and SkyMux
  loads only what changed. This works on computers and Android.
- Pages that are blank without scripts open too, when the relay has a browser to run them
  (`--express-browser`).
- "Open in Express" is in Android's share menu, Safari's share sheet on iPhone, the Mac's menu and
  Services, and SkyMux's own page on a computer.

**Read ahead**

- An extension for Chrome and Edge loads the page you are likely to open next while you read. Pages
  stay encrypted all the way to the site. It shows the data it used and has an off switch.
- The Android app has a small browser that does the same. It forgets history, sign-ins and cookies
  when you close it.

**Android**

- SkyMux offers to turn on when you join a plane's Wi-Fi, and can do it by itself on every flight if
  you choose. It turns off after landing. There is also a Quick Settings tile.
- "Record this Wi-Fi", and `skymux record` on computers, measure a flight's Wi-Fi in about a minute:
  delay, lost packets, speed, blocked ports and whether UDP works. They need no relay, and the
  results stay on the device until you share them.

**Computers**

- `skymux connect` is the one command to turn SkyMux on. It uses your saved relay, a 6-digit code or
  a pairing link, or runs without a relay. It says when the relay stops answering and when it is
  back. `skymux forget` removes the saved relay.
- `skymux connect --whole-mac` sends all of a Mac's traffic through SkyMux and puts the Mac's own
  proxy settings back when SkyMux stops.
- Direct Mode has the same problem report as a relay connection.

**Relays**

- Set up your own relay with one command. It gets its own HTTPS certificate, needs no domain name,
  and ends with a pairing code. Run it again to upgrade without pairing your devices again.
  With 1 GB of memory, the server loads Express pages too.
- The website has a privacy policy page, shown once `SKYMUX_SUPPORT_EMAIL` is set.
- Monthly passes can be cancelled. The time already paid for is kept.
- Every release archive includes the licences of the open-source libraries SkyMux is built from.

### Changed

**Everywhere**

- The apps and the website are rebuilt around one switch and one sentence about what
  is happening. On means a real page got through. If the plane's Wi-Fi needs a sign-in, SkyMux says
  so.
- Downloads, uploads and pages use all relay connections at once, so a lost packet on one no longer
  slows the others. Pages go ahead of large files.
- A page you open while something downloads over a slow link starts sooner. On a simulated 2.5 Mbps
  link, the first new connection took 1.6 seconds, against about 3.6 without SkyMux.
- When SkyMux can't connect, it says why: the relay refused the pass, couldn't be reached, or failed
  the security check. A refused pairing code is unknown, expired, already used or cancelled.
- In Direct Mode, another connection to a site you just used starts sooner. First visits are not
  faster.

**Phones**

- On Android, SkyMux now covers every app. Before, apps that ignore Android's proxy setting got no
  help. With Boost, HTTPS from every app goes through the relay, and address lookups are answered on
  the phone. Calls and other traffic go straight out.
- With Boost on, browsers stay online when the relay can't be reached, and `http://` pages open.
  Android then says "On, without Boost", and Boost comes back by itself.
- SkyMux checks its relay connections every 20 seconds when nothing is loading, instead of every
  0.75 seconds, so the phone can rest. It reacts as soon as the phone changes network.
- The Android download is much smaller.
- The iPhone app's source is rebuilt and works without a relay. There is still no iPhone download.

**Computers and scripts**

- `skymux keygen` moves old certificates aside instead of overwriting them.
- The status that apps and scripts read has the same fields in both modes, plus `mode`.
- The simulator, benchmarks and security checks are no longer in the `skymux` command. Build
  `skymux-dev` from source to use them.

**Relays and passes**

- `/` shows the website. Unknown addresses show a "page not found" page instead of a success message.
- The website loads with less data and sends the apps itself, so a download starts sooner on slow
  Wi-Fi.
- A 24-hour pass starts when the payment is confirmed, not when checkout opens. Buying a second pass
  early adds its hours. Refunds end the refunded pass. A relay sells passes only when it has a
  database.
- Problem reports survive a server restart when the relay has a database. They are deleted after 30
  days, and one can be deleted sooner by its reference.
- A relay says at startup, and in `/health`, whether it uses BBR, which matters for speed when
  packets get lost.

### Fixed

- Pages opened while the plane changes satellites load instead of failing first, and SkyMux
  reconnects without a growing delay over a long flight.
- Downloads and uploads carry on when their relay connection is lost. They continue over another
  connection from the last byte that arrived. A download that can't be finished fails in the browser
  instead of looking complete.
- SkyMux no longer drops working relay connections because of a single lost packet, or because a slow
  link is busy. On very slow links that made many of a page's files fail.
- A paused or slow download no longer holds up everything else on its connection.
- Relays on Linux no longer cap download speed on long links, or drop the connection of a fast upload.
- The Mac always gets its own network settings back, even if the app is killed.
- Switching between Direct Mode and Turbo Boost while connected no longer cuts off the internet
  while the app still says it is connected.
- SkyMux reports an error when another app is using the port it needs.
- Direct Mode opens sites whose first addresses don't answer.
- `skymux --version` and diagnostic reports show the release version. Every earlier release reported
  0.1.0.

### Security

- One expired pass, or one person sending junk, can no longer lock out everyone on the same Wi-Fi.
- A website could use Direct Mode to reach services on your own device. It can't any more.
- Problem reports leave out pass codes, addresses, relay names and your flight.
- New private keys can't be read by other users of the computer, not even for a moment.
- Relays refuse more kinds of private addresses, close connections that send too slowly, and accept
  only full-length pass codes.

## [0.6.8] - 2026-11-29

### Added

- A Mac app download: `SkyMux.app` for Apple Silicon, with the `skymux` command inside.
- A landing page.

### Known issues

- The Android and Mac apps in this release show their version as 0.6.7.

## [0.6.7] - 2026-11-29

### Changed

- Direct Mode is the main switch on Android and Mac, and needs no relay. Turbo Boost, which uses a
  relay, is optional.

### Added

- SkyMux notices a lagging connection and suggests turning on Turbo Boost.

## [0.6.6] - 2026-11-29

### Changed

- Setting up a relay on Mac and Android no longer needs copying and pasting.

### Fixed

- Twelve bugs in billing, the relay and the Android app.

## [0.6.5] - 2026-11-29

### Security

- Closed billing flaws, including replayed requests.

### Fixed

- Android build errors, and a clearer first-run setup.

## [0.6.4] - 2026-11-29

Tagged, but never published as a download.

### Added

- An optional paid relay with anonymous accounts, alongside the free option of running your own.

## [0.6.3] - 2026-11-29

### Added

- Shake the phone to send an anonymised bug report. Crashes are captured too.

## [0.6.2] - 2026-11-29

### Fixed

- The Android app loads on Android 15 and later devices that use 16 KB memory pages.
- Screenshots work inside the Android app.

## [0.6.1] - 2026-11-29

### Added

- New app and notification icons, a dark theme, and signed Android releases.

## [0.6.0] - 2026-11-29

### Added

- Direct Mode, which speeds up connections without a relay.
- Automatic detection of the airline and satellite provider.
- A live speed test comparing SkyMux with a plain connection.

## [0.5.0] - 2026-11-29

### Added

- Pair a phone with a relay using a one-time 6-digit code or a `skymux://pair` link.

## [0.4.2] - 2026-11-29

### Changed

- Redesigned the Android app around a single switch.

### Fixed

- Saving a pairing, and crashes when the Android VPN started.
- Proxy credentials with leading whitespace in the header are stripped before a request reaches a
  website.

## [0.4.1] - 2026-11-29

### Added

- The Flight Deck shows the credentials and steps for sharing the proxy with other devices.

### Fixed

- 16 KB memory page alignment in the Android library.

## [0.4.0] - 2026-11-29

First release with Android downloads.

[0.11.0]: https://github.com/Kodylow/skymux/compare/v0.10.1...v0.11.0
[0.10.1]: https://github.com/Kodylow/skymux/compare/v0.9.0...v0.10.1
[0.9.0]: https://github.com/Kodylow/skymux/compare/v0.6.8...v0.9.0
[0.6.8]: https://github.com/Kodylow/skymux/compare/v0.6.7...v0.6.8
[0.6.7]: https://github.com/Kodylow/skymux/compare/v0.6.6...v0.6.7
[0.6.6]: https://github.com/Kodylow/skymux/compare/v0.6.5...v0.6.6
[0.6.5]: https://github.com/Kodylow/skymux/compare/v0.6.4...v0.6.5
[0.6.4]: https://github.com/Kodylow/skymux/compare/v0.6.3...v0.6.4
[0.6.3]: https://github.com/Kodylow/skymux/compare/v0.6.2...v0.6.3
[0.6.2]: https://github.com/Kodylow/skymux/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/Kodylow/skymux/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/Kodylow/skymux/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/Kodylow/skymux/compare/v0.4.2...v0.5.0
[0.4.2]: https://github.com/Kodylow/skymux/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/Kodylow/skymux/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/Kodylow/skymux/releases/tag/v0.4.0
