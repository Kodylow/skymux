# SkyMux privacy policy

Effective date: [DATE]
Published by: SkyMux
Contact: [SUPPORT EMAIL]

SkyMux helps apps cope with slow Wi-Fi, mainly on planes. It has no ads, no analytics service and no sign-up. This policy covers the SkyMux apps and the SkyMux server at skymux.replit.app. If you connect to someone else's server, or your own, whoever runs it decides what it records.

## What stays on your device

- Settings and server credentials. On Android they are kept in the app's private storage and excluded from backup.
- Pages you save for a flight, until you remove them. On Android they are kept in the app's private storage and excluded from backup.
- Site addresses SkyMux has looked up, kept for a short time to avoid repeating the lookup.
- Pages and searches that the Android app's browser couldn't open and that you had SkyMux load later. An address stays until its page has loaded, you cancel it or two weeks have passed. The page then stays for a week. You can remove both sooner under Express pages.
- The browser's cookies, history and stored files, until you close it. If Android ends the app first, they are cleared the next time you open the browser.
- A recap of your last flight or other use of SkyMux in the Android app: the times, how much data arrived, about how many pages were opened, and the airline and route if the Wi-Fi told them. It names no sites or pages. It leaves your phone only if you share its picture.
- A log of recent app events, and details of the last crash.

## What leaves your device

**When SkyMux is on without Boost.** SkyMux connects directly to the sites and services your apps use. We receive nothing about that traffic.

**When Boost is on.** Your traffic passes through a relay server. On phones, that covers secure web connections (HTTPS). Calls and other traffic go straight out, unless the relay's operator has turned on calls. Then calls from Android apps pass through the relay too, and it can tell which addresses they go to. Airline sign-in pages always go straight out. Sites and services that are closer to you than the relay are the exception: SkyMux connects to them directly, because that is faster. They see your own IP address. To find out which are closer, SkyMux tries most sites directly when you open them, so those sites may see your IP address too, and whoever runs the Wi-Fi can see which sites you open, as without SkyMux. On Android, turn on Use Boost for nearby sites too in Settings to send them through the relay. The Mac and iPhone apps have no such setting yet. While the relay can't be reached, apps connect directly instead. To deliver it, the relay handles your IP address and the name and port of each site you connect to. It can also tell when you connect and how much data moves. Pages that use HTTPS stay encrypted between you and the site, so the relay cannot read them. Traffic that was not encrypted to begin with can be read by any network that carries it, including the relay. Whoever runs a relay can also turn on an optional feature called Edge TLS, which lets the relay read requests sent through Edge. It is off by default, and so is Edge in the app. A relay can also offer Express, as the SkyMux server does. Nothing uses it until you do. When you choose to open a page in Express, the relay loads that page and everything on it for you, so it can read the page. On a computer, it also loads the text of up to 12 pages of the same site that this page links to, so they open at once. It can read those too, and the site sees them being loaded. You can turn this off on the Express page. The Android app does it only if you turn it on, and only on Wi-Fi. It receives the page's address, your browser's name and version, and your languages, but no cookies, and it keeps the page in memory only until shortly after it is sent. The SkyMux server does not save a history of the sites you visit. It keeps IP addresses in memory for a limited time to stop abuse.

**When you use a pass.** The app sends your pass code to the SkyMux server to check it. We store a one-way hash of the code, the plan, its end date, the dates the record was created and changed, and Stripe's reference numbers for the payment. Stripe handles payments made on our website under its own privacy policy, and receives the details you give at checkout. We do not receive your card number.

**When the app checks whether you are on a flight.** While the app is open, and each time you join a new Wi-Fi network after your first successful connection, SkyMux contacts the Wi-Fi pages of five airline services and a Google address that shows whether the network needs a sign-in. To stop the background checks on Android, set On flights to Do nothing. If an airline page reports a flight, or the connection is very slow, the app may also ask ipinfo.io which internet provider you are using. Each of these services sees your IP address. SkyMux adds nothing else about you to the request.

**When the Android app is open and SkyMux is on without Boost.** About twice a minute, SkyMux loads an empty page from Google to check that pages load. Google sees your IP address.

**When the Android app is on with Boost and the screen is on.** Every 10 minutes, SkyMux asks one of seven well-known websites, such as Wikipedia or the BBC, for the headers of its front page, with and without Boost. That shows how much time Boost saves. The website sees your IP address and the relay's, and nothing else about you.

**When you use the browser in the Android app.** The sites you open see what any browser shows them, including cookies while the browser is open. Words you type that aren't an address go to DuckDuckGo as a search. While you read, the browser may load the next page of the same site before you tap it, so that site sees a visit you didn't make. You can turn this off in the browser's menu. Android System WebView may check addresses with Google Safe Browsing. If you have SkyMux load a page or search later because you were offline, the relay loads it in the same way as an Express page, without your cookies, and can read it. We receive none of the rest, apart from what a relay handles when Boost is on.

**When you run a speed check.** SkyMux loads a small test page from Cloudflare, which sees your IP address or the relay's.

**When you look for the cause of slow internet.** SkyMux exchanges small packets with your router, Cloudflare and Google, downloads and uploads test data at Cloudflare, and looks up and connects to 16 well-known websites. Each of them sees your IP address, or the relay's while SkyMux tries Boost. The result stays on your device, unless you agree to help make SkyMux faster.

**When you test your phone in the Android app.** SkyMux looks for the cause of slow internet as described above. Then your browser and the app load empty pages from Google, and exchange a small packet with it as a call would. The app also loads the speed check's page from Cloudflare. Google and Cloudflare see your IP address or the relay's. The report stays on your device until you copy it. It names your phone model and Android version, but no websites, addresses or network names.

**When you turn on faster website lookup.** Without Boost, SkyMux then asks Cloudflare for the addresses of most sites you open, so Cloudflare sees their names and your IP address. It is off until you turn it on.

**When you record a Wi-Fi network.** SkyMux exchanges small packets with Cloudflare and Google, checks which services answer at Cloudflare, Google and GitHub, and downloads and uploads test data at Cloudflare. Each of them sees your IP address. The recording holds the measurements, the time and, in the Android app, the airline or internet provider if SkyMux knows it. It stays on your device until you share or delete it.

**When you agree to help make SkyMux faster.** This is off until you turn it on. While you browse with Boost, SkyMux then compares two sets of its own settings and tells the relay which one was faster, by how much, and roughly how far away the relay is and how fast your network is. When you check why your connection is slow, it also tells the relay which part was slowest, such as a weak or crowded Wi-Fi, which fix was tried, and how many seconds a test page took without and with it. If you name a website for that check, the website is not included. All this contains no sites, pages, Wi-Fi names, addresses or places. The relay adds the results up and does not store single ones. So that nobody can decide for everyone, it remembers who takes part and the average of their last results, only in memory, until that comparison is finished or the relay restarts. For a month, or until it restarts, it also remembers in memory which results of checks it already has from you, so that none counts twice. You can turn it off at any time.

**When you send a problem report.** Nothing is sent unless you tap Send. The report goes to skymux.replit.app, even if you use your own server. A report contains the app version, device model, Android version, network and flight details, recent app and system log lines, the last crash, and any note you add. SkyMux removes access tokens, email addresses and IP addresses it recognises, and you can see exactly what will be sent before you send it. The SkyMux server keeps a report for up to 30 days, and never more than the 500 most recent, then deletes it.

## Sharing

We do not sell your data or use it for advertising. The companies that receive some of it are our hosting provider (Replit), Stripe for payments, and ipinfo.io, Cloudflare, Google, GitHub and airline Wi-Fi services as described above. We may also disclose data if the law requires it.

## Security

Connections to the relay are encrypted with TLS. The SkyMux server stores pass codes only as hashes.

## Your choices

Leave Boost off to keep traffic away from the relay. Uninstall the app to erase everything stored on the device. To have a pass record deleted, contact us and include the pass code, because we have no name or email to find it by. Deleting the record ends the pass. To have a problem report deleted sooner, contact us with the reference shown after you sent it.

## Children

SkyMux is not directed at children under 13.

## Changes

We will post changes on this page and update the date at the top.
