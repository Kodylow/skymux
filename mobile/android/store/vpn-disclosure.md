# VPN disclosure shown in the app

Google Play requires this before Android's VPN prompt. It must appear in normal use, stand apart from other notices, and need a tap to accept. Show it before `VpnService.prepare()` until the person accepts, and again after they decline.

**Title:** Let SkyMux handle your Wi‑Fi traffic?

**Body:** SkyMux uses Android's VPN permission to pass your apps' internet traffic through SkyMux on this phone. That is how it retries slow connections.

With Boost off, SkyMux connects straight to each site and sends nothing about your browsing to us.

With Boost on, most of that traffic also goes through a relay server. Calls go straight out, unless the relay carries calls too. Sites closer to you than the relay open directly. SkyMux tries most sites directly to find those, so any site may see your own internet address, and the Wi‑Fi can see which sites you open. You can turn that off in Settings. The relay can see which sites you connect to and how much data moves, but not what is on pages that use HTTPS, unless you open one in Express. We don't keep a history of the sites you visit or sell your data.

**Link:** Privacy policy

**Buttons:** Accept · Not now

"Not now" closes the notice and leaves SkyMux off. Going back or tapping outside counts as "Not now", never as acceptance.
