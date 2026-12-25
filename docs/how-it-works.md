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

SkyMux runs a small proxy on your device and keeps several encrypted connections, called *carriers*, open to the relay. It starts with two, because on a slow link more of them crowd each other out. Once the link turns out to be fast (4 Mbps) or a high satellite (a round trip over 0.3 seconds), it opens the rest, 8 in all unless you set `--carriers`.

| Problem | What SkyMux does |
| --- | --- |
| Connecting to each site costs a round trip | It sends the request to connect and the site's first encrypted message together. The relay looks up the address and connects from the ground. |
| Downloads hold up small requests | The start of every reply goes ahead of large transfers, and large transfers send only as much as the link can take. |
| You click a link while the old page is still loading | The relay leaves most of what your connection can't take yet with the website, which drops it when the browser moves on. Once something is asked for on a connection, that connection goes ahead of the others again. After a pause in what the page asks for, it goes to the very front. The relay can't read the request. It goes by the length of the encrypted message. Holding back needs a relay on Linux 5.16 or newer. |
| Updates and photo backups compete with pages | Transfers with iCloud, OneDrive and Apple, Google and Windows updates wait while a page loads, for at most 20 seconds at a time. |
| A lost packet slows a download | Each download uses all relay connections at once, so a loss on one of them does not slow the others. |
| A connection freezes silently | It checks each carrier every 750 ms while something is loading, and every 20 seconds when nothing is. If answers stop, what was on that carrier is sent again over the others, and a replacement is opened. Downloads and uploads continue from the last byte that arrived. |
| A new request gets stuck | It sends the site's first encrypted message on two carriers and uses whichever answers first. |
| Other people's downloads keep the access point's queue full | A relay normally keeps little on the way, because that is best on links that lose data. In a full queue that would bring almost nothing. If answers take at least three times as long as usual for 1.5 seconds and hardly anything is lost, the relay competes for room like everyone else, until the queue is gone. This needs a relay on Linux that devices reach directly, not through another web server. |
| The device's Wi-Fi radio naps while it waits for an answer | Just before an answer can arrive, and until it does, it sends an empty packet every 30 ms. That keeps the radio awake. The first router throws these packets away, so they never use the plane's internet. Direct Mode does this too. |

The last two rows were measured only with simulated Wi-Fi. No real radio or access point has shown them yet, and nobody has measured what the empty packets cost in battery.

### When the connection is gone for longer

Satellites leave gaps, laptops sleep and Wi-Fi drops out. SkyMux and the relay keep what was open through the relay for 15 minutes. When many people are gone at once and the relay runs out of room, it lets go of some after the first minute.

- **A download** continues where it stopped. Web servers give up on one in which nothing moves, some after a minute, so the relay keeps reading a little of it and saves that for you. Of 21 public download sites, 10 still had the download after 5 silent minutes, and all 21 when it was read that slowly (HTTP/1.1, from a GitHub machine, 2026-12-24). After 15 minutes it was 2 of 20 and 16 of 21. With HTTP/2, which browsers use for most sites, the browser itself limits how far ahead a site may send, so the site may still give up. The [browser extension](read-ahead.md#finish-downloads) covers those. The relay also can't do this for a website that it reaches through another relay.
- **An upload** continues if the site is still waiting. Many servers wait only a minute. Nothing can keep them waiting longer, because there is nothing new to send them.
- **A page or message** that waits for an answer fails after a minute, so that you or the app can try again.
- **A connection that nobody is using**, such as one an app keeps open for notifications, stays.

There are two kinds of relay connection:

- **WebSocket** (`wss://`), signed in with a token. It looks like ordinary HTTPS on port 443 and works behind any web host.
- **mTLS**, signed in with certificates you generate. It needs a server where you control the port.

**A relay in several places.** Except for [sites closer than the relay](#sites-closer-than-the-relay), every trip goes through it, so a far one makes good connections slower. [Several relays](../deploy/README.md#several-places) work together. Your device measures the round trip to each and uses the nearest. It measures again when the network changes, when no relay answers, and every ten minutes while in use, because a plane changes the place where its signal comes to the ground. When a website is more than 30 ms from that relay, the relay asks the others to connect too, and the first to reach the website carries the connection.

### Sites closer than the relay

A relay in another region can only make a nearby site slower. So SkyMux opens such a site directly, by default and on every device: when a direct connection opens in less than 0.8 of the time that the relay takes to reach the site and say so.

- **How it finds out:** the first time you open a site, SkyMux connects both ways at once, sends the start of encryption over both, and drops the slower way. Both wait in the same queue, so a page that is loading doesn't change the result. Looking the site's address up doesn't count towards the 0.8, but the test waits for it. If your device's name server is slow, a far site's first answer can come that much later, by at most about two trips to the relay. For the next five minutes it goes the same way without asking again. A change of network or relay starts over.
- **When it doesn't look:** when the relay is more than 150 ms away, as over most satellites, during a call, while it [uses two networks](two-networks.md), and for anything but port 443. A name that leads to a private address is never opened this way.
- **When the direct way fails:** if the Wi-Fi refuses, blocks or swallows the connection before the site has answered, SkyMux moves it to the relay, and the app only notices the delay: a second if the Wi-Fi swallows it without a word, once for each site every five minutes. If a filter answers in the site's name with a certificate of its own, your browser shows a warning, as it would without SkyMux. Load the page again: SkyMux then uses the relay.
- **What it gives up:** a direct connection gets none of the relay's help. It doesn't continue after a gap, and it ends when you change network, so that apps connect again.

**What this shows to others.** These sites see your own internet address instead of the relay's. The Wi-Fi's owner, and whoever answers its address lookups, can see which sites you open. Because SkyMux has to try a site to find out how near it is, that covers most sites you open while the relay is within 150 ms, also those that then go through the relay. Those sites can see your address too, from the connection that SkyMux tried and dropped. Without SkyMux they all see the same. Encryption stays as it is.

**To turn it off,** so that secure sites see the relay's address and the Wi-Fi sees only the relay, start with `skymux connect --always-relay`, or turn on **Use Boost for nearby sites too** in the app's settings, under Advanced on Mac and iPhone. On Android and iPhone, sites still open directly while the relay can't be reached.

### Sites that turn the relay away

Some sites refuse or test visitors who come from a data centre, which is where a relay runs. SkyMux doesn't hide that it is a relay and doesn't answer such tests for you. Instead you can open a site without the relay: in the menu of the Android browser, under "Sites without Boost" in Android's settings, or with `skymux connect --without-relay example.com`. The choice covers the site and its subdomains, in every app that SkyMux carries.

That site then sees your own address, and the Wi-Fi's owner sees its name, as without SkyMux. It gets none of the relay's speed. Other sites that the page loads things from still go through the relay, unless they are [closer than it](#sites-closer-than-the-relay), so a test that another site runs may go on failing. Express pages, saved pages and the edge proxy always use the relay.

SkyMux never adds a site to this list by itself. The Mac and iPhone apps have no such list yet.

## Direct Mode

Direct Mode uses no relay. It remembers site addresses and refreshes them in the background. If a connection takes too long to open, it starts another and uses the first to succeed. That helps when Wi-Fi drops packets. Another connection to a site you just used opens about one round trip sooner, but first visits are not faster when nothing is lost. It does not make downloads faster, cannot remove the satellite's delay and cannot rescue a page that stalls halfway. [Measured results](benchmarks.md#direct-mode).

## Every app on Android

Apps that obey Android's proxy setting use the proxy above. SkyMux carries the rest by reading their packets from Android's VPN interface. Both follow the same rules, so a relay that goes away never leaves apps offline:

| Traffic | What SkyMux does |
| --- | --- |
| Address lookups | Answers them on the phone with a placeholder address, which saves a round trip. The relay, or Direct Mode, looks up the real address. |
| HTTPS | Sends it through the relay, or directly to [sites closer than that](#sites-closer-than-the-relay). Without a relay it uses Direct Mode. If no relay connection is ready within 2 seconds, it connects directly. |
| Other TCP ports, such as mail | Connects directly, because relays accept only port 443 by default. |
| QUIC (HTTP/3) | With a relay, refuses it, so the app switches to HTTPS over TCP, which the relay can carry. In Direct Mode it goes straight out. |
| Calls and other UDP | Sends it straight out, or through a relay that [carries calls](calls.md) if the network lets the call through by itself too. During a call, everything else leaves room for it in both directions. |
| Private addresses | Leaves them on the local network, so printers, casting and the plane's own film server keep working. |

IPv6 is off while SkyMux is on, and apps use IPv4. `ping` gets no answer.

## What the relay can see

- Website encryption runs from your browser to the site. The relay passes the encrypted data along and does not decrypt it.
- With relays in several places, the ones that are asked to reach a site see its name too. All of them share their keys, so run all of them yourself.
- The relay does see each site's name and port, the timing and the amount of data. With default settings it does not log them. Of a [site closer than the relay](#sites-closer-than-the-relay) it sees the name when SkyMux tests the way there, and not what follows.
- By default it connects only to port 443 on public addresses. It refuses private networks, loopback and cloud metadata addresses.

**Edge mode is the exception.** An optional faster path (`--accel-listen` on the client, `--allow-edge-tls` on the relay) has the relay fetch pages itself, so the relay can read those requests and replies. It is off by default. `--allow-edge-tls` also lifts the port limit, lets the relay remember site addresses for 60 seconds, and allows logging of addresses. Use it only on a relay you run yourself.

**Express pages are the other exception**: pages you open or save that way, on a computer, or if you turn it on in the Android app, also [some that they link to](#load-the-next-pages-while-you-read) and, if you turn on packing, pages SkyMux picks by the rules you allow. See below.

**[Answers](answers.md) are the third exception**, off by default: the relay reads the questions you ask that way, and so does the AI company that answers them.

**[`skymux run npm install`](coding.md#npm) is the fourth**: the relay learns which packages you install, but can't change them.

## Express pages

A normal page needs many round trips and hundreds of files, and each one crosses the satellite. For an Express page the relay loads everything on the ground and sends one small document with the text and layout. When part of the layout (a stylesheet) takes more than 1.5 seconds, or up to 3 on a slow site, the text goes first and the page may change its look when the rest arrives. The pictures follow at once, resized for a phone, in the order that the relay guesses you will see them. When your browser asks for a picture that is not here yet, that one moves to the front. Browsers don't ask for what is hidden, such as a closed menu, so those pictures go last. All of them stay in SkyMux's memory for up to an hour, never on disk.

[Saved pages](#save-pages-for-the-flight) and [sealed Express](sealed-express.md) carry every picture inside the page instead: a saved page must work offline, and what a browser asks for would tell whoever counts bytes more about the page.

Open `http://127.0.0.1:8080/` on the device that runs SkyMux and type an address. Links inside an Express page open in Express too, and every page has a link to the full one. The relay must offer it: the SkyMux server does, and so does a relay set up with [the install script](../deploy/README.md) on a server with 1 GB of memory. One that you start yourself needs `--express-pages`.

- The relay can read the pages you open, save, or let SkyMux [pack](#pack-before-a-flight) or [load while you read](#load-the-next-pages-while-you-read) this way, and nothing else. It gets the address, your browser's name and your languages. It never gets cookies, so you see the page as if signed out.
- An address that may hold a secret, such as a password reset link, opens directly and the relay never sees it. SkyMux recognizes these by field names and by long random text in the address, so it can miss one. Don't open private links in Express.
- If the local proxy has a password, as it does with `--lan-share`, Express pages do not open.
- Scripts never run on your device. If a page shows little without them, the relay can run them first and send you the result. That needs a browser on the relay: see [Self-hosting](self-hosting.md#pages-that-need-scripts). Without one, such a page opens directly.
- You can search a site from its Express page, in the box under the bar. Many sites whose own box needs scripts get one too. The relay can read what you search for, as it can read the answer. Something that looks like an email address or a card number goes straight to the site instead, encrypted.
- Other forms do nothing here, and each says so. That covers signing in, paying, and any form that asks for a password, an email address or a phone number. A page that is mainly for signing in opens directly. SkyMux recognizes these by names, so think before you type something private into a search.
- Expect to read, not to use an app. Anything that needs you to sign in works only on the full page. So does video, unless the relay has [a video encoder](#videos).
- The relay keeps a page in memory while it is being sent and for 30 seconds after, so that a dropped connection can pick up where it stopped. It does not log the address, and writes no page to disk. A browser on the relay uses a temporary folder of its own, which is deleted with it a few seconds later.

### Videos

This is a test version, and off unless [the relay has an encoder](self-hosting.md#videos-in-express). Express pages then show **Play video** where the page has one. The relay loads the video, shrinks it while you watch, and sends at most about 180 kbps, which fits a link of 0.36 Mbps.

- The copy is 640 pixels wide at 15 pictures a second. You can follow a talk or a news clip, but small text and fine detail can be wrong or missing. The player always has a link to the original.
- The site gets no request until you press **Play video**. The relay then sees which video you watch, and keeps no copy.
- It works for videos that a page names as a file, such as an MP4. YouTube, live video and most players that load in pieces work only on the full page.
- You can't jump ahead of what has loaded.
- Chrome, Edge, Firefox and the Android app's browser can play it. Safari needs a recent device.

A [test version](sealed-express.md) loads these pages inside a sealed part of a server, where not even its owner can read them.

The next page of a site usually repeats much of the last one. SkyMux remembers pieces of recent Express pages for up to an hour, in memory only, and tells the relay which of them it has, as short fingerprints. The relay skips those and keeps nothing itself. This is off for [sealed Express](sealed-express.md), where a smaller page would show that someone had been on the site before.

### Load the next pages while you read

Over a satellite, a tap waits at least half a second for the page to come down. On a computer, SkyMux loads the pages you are likely to open next while you still read. To stop that, turn off **Load the next pages while I read** on the Express page. The Android app can do it too, only on Wi-Fi and only after you turn on **Load the next stories while I read** under **Express pages**.

- **What it loads:** the text of up to 12 pages that the one you are on links to, from the same site only, by the same rules as [packing](#pack-before-a-flight). Their pictures load when you open one. Opening a page stops what still loads for the last one. All of it waits for everything else you do.
- **Who sees it:** the relay can read these pages, and the site sees them loaded, whether or not you open them.
- **What it brings:** on recordings of real plane Wi-Fi, 44 of 53 stories picked from the front pages of 15 news and public sites showed their text at once after ten seconds of reading. The others took about as long as before, typically 1.2 seconds.
- **What it costs:** about 0.1 MB more for a front page and one story in that test, 0.78 MB on average instead of 0.68. The server sends the pages packed together, because pages of one site repeat most of each other. SkyMux waits on an iPhone's hotspot, and while it adds mobile data to weak Wi-Fi, unless you allow **Use a phone's mobile data too**. Other hotspots look like Wi-Fi.
- **What is kept:** up to 16 MB, in memory only. After five minutes a tap loads the page again. Pages load signed out, like every Express page.

This is off for [sealed Express](sealed-express.md), where the sizes of those pages would say something about the one you read.

### Save pages for the flight

On good Wi-Fi before you board, tap **Save for the flight** on an Express page, or type an address at `http://127.0.0.1:8080/` and press the same button. The page then opens from your device at once, whether or not there is Wi-Fi, a relay or a connection to it. SkyMux itself has to be running, except in the Android app.

- **Changes:** when you open a saved page that is more than five minutes old, SkyMux shows your copy first and then loads what changed. If the text or an image is different, a line at the bottom offers the newer version. **Update all** does the same for every saved page before you leave.
- **What crosses the satellite:** SkyMux tells the relay which pieces of the page it has, as short fingerprints, and the relay sends the rest.
- **Only pages you pick:** links on a saved page are not saved with it, unless you turn on packing. Links that may hold a secret can't be saved.
- **Signed out:** a saved page is what the site shows someone who is not signed in, as with every Express page.
- **Limits:** 100 pages, at most 4 MB each to download. The oldest is never removed for you.
- **Load it later:** when a page can't load, you can ask for it. SkyMux loads it as soon as there is a connection and keeps it on your device. It stops trying after two weeks.
- **Load it when I'm online:** the Android app's browser offers this when a page or search can't open for lack of a connection. SkyMux loads it once there is one, also when the app is closed, and sends one notification that opens the page without turning SkyMux on. Only addresses that show something are taken: nothing sent with an order or a sign-up form, no address that may hold a secret, an email address or a card number, and none that says it does something, such as unsubscribe. The relay loads the page without your sign-ins and can read it. It waits for Wi-Fi, or uses mobile data if you allow it, never while roaming. What waits, and a way to cancel it, is under **Express pages** and in the browser's menu. Pages loaded this way go after a week. You can turn it on for every page that fails while you are offline; that is off by default.

### Send saved pages to a device nearby

A page you saved on one device can go to another without using the plane's Wi-Fi again: from your laptop to your phone, or to the person next to you. Press **Send** on the local page of a computer, or **Send to another device** in the phone apps, and pick AirDrop, Quick Share, a cable or anything else that moves a file. The other device opens the file in SkyMux, or adds it with **Add pages**.

- **What is in the file:** the pages, their addresses and when each was saved. Not why it was saved, and never the pages that SkyMux packed by itself unless you send one of them on purpose, because those show which sites you open often. Whoever gets the file can read all of it.
- **Changed pages:** the sender could have changed a page, so SkyMux does not trust it. When you open one, the relay loads the same page itself and sends only what differs from your copy, as short references for the rest. You see the relay's version. Without a connection, SkyMux says that nobody has checked the page, and opens it only if you ask. Forms in an unchecked page do not work.
- **Nothing is found or offered by itself:** SkyMux does not look for devices nearby and does not answer them. It shares pages, never an internet connection, so it does not extend a Wi-Fi pass to a second device.
- **Your own copy wins:** a page that you have already is left as it is. A file holds up to 64 MB, and a device keeps up to 50 pages that nobody has checked yet.

### Pack before a flight

SkyMux can keep your saved pages ready by itself. This is off until you turn on **Pack for me**, on the Express page of a computer, under **Express pages** in the Android app, or under **Pack before a flight** in the iPhone app. Turning it off, or one of the choices below, also ends a round in progress; the one or two pages that are already loading still arrive. The relay loads every page it packs, so it can read them. Each of these is a choice of its own:

- **Stories your pages link to:** up to 12 from each saved page, from the same site only. SkyMux takes links that read like headlines, prefers addresses that look like stories, and leaves out menus and links whose address says that they do something, such as unsubscribe. It does not follow links any further.
- **Sites you open often:** the front pages of up to 10 sites that you opened on at least 3 of the last 30 days, in Express or in the Android app's browser. The count holds site names and days, never pages, and stays on your device. The relay sees which pages it is asked to load. Devices and services at home or at work, such as `192.168.1.1` or `wiki.corp.internal`, are not counted. Turning this or packing off deletes the count.
- **Mobile data:** Android packs only on networks that it reports as free of charge, unless you allow others. An iPhone does the same, and also waits in Low Data Mode. A computer recognizes an iPhone's hotspot; other hotspots look like any Wi-Fi.

SkyMux packs about every three hours. It skips connections with a delay of 350 ms or more, such as most satellite Wi-Fi, where the data is better spent on reading. Android can pack while SkyMux is off, and chooses the moment itself. A computer packs while `skymux connect` or the Mac app is on, and an iPhone while SkyMux is on with Boost.

Packed pages have their own limit of 100 pages and about 50 MB. When it is reached, pages that nothing links to any more go first. Packing never removes a page that you saved yourself. A packed page that you remove does not come back, so your device remembers its address until you turn packing off.

### Get ready to fly, on Android

**Get ready to fly** in the Android app brings this together for one flight:

- **What Wi-Fi to expect** comes from a list inside the app, so your flight is looked up on your phone and sent nowhere. Each airline in the list has a link to its source and the month it was checked. The list says what the airline offers in general, not what your plane has. After six months without a new check, the screen warns that it may be out of date.
- **The test** turns SkyMux on, loads a page through it and turns it off again if it was off before. It shows that SkyMux works on this phone and this connection. It can't show how the Wi-Fi on the plane will behave.
- **Your flight stays on the phone** until you clear the field, so that you can come back to it.

## Read ahead

An optional [extension for Chrome and Edge](read-ahead.md), and the browser inside the Android app, load the page you are likely to open next while you read. The browser loads it through SkyMux with its encryption intact, so the relay learns the same as for any visit: the site's name and the amount of data.

On a slow connection the extension also shows a page's headings and paragraphs before its styles and scripts have arrived. It takes them from the reply the browser is receiving anyway, so nobody learns anything more.

## What is stored on your device

- Saved pages and the packing list, without encryption of their own, in a folder that only your user account can read: `~/.config/skymux/pages` on the command line, and the app's own storage on Android, left out of backups. Removing a page deletes its file.
- Android encrypts the relay token with Android Keystore.
- iOS and macOS keep it in the Keychain.
- On the command line, pass it with `SKYMUX_AUTH_TOKEN` or `--auth-token-file`, so it does not show in the process list.

The local proxy listens only on your own device unless you [share it](self-hosting.md#share-one-connection-with-other-devices). See the [threat model](../threat_model.md) for the full security design.
