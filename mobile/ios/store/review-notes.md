# Notes for App Review

Paste the text below into App Store Connect, under App Review Information. Replace the brackets.

> SkyMux helps web pages load on slow in-flight Wi-Fi. It needs no account and sells nothing.
>
> **How it uses NetworkExtension.** The app installs one VPN configuration through NETunnelProviderManager. While it is on, HTTP and HTTPS traffic goes through the SkyMux packet tunnel extension. SkyMux does not filter or change what sites send, and HTTPS stays encrypted between the device and the site. Express pages, below, are the one exception.
>
> **Boost off:** the extension connects directly to each site, reuses DNS answers and retries stalled connections. There is no remote server.
>
> **Boost on:** the extension sends the traffic over TLS to a relay server that the user runs and has paired. By default, sites closer to the user than the relay are connected to directly instead, which a setting turns off.
>
> **Express pages:** while Boost is on, the user can choose to open a page in Express. Their server then loads that page and returns a small copy, so it can read that page. This happens one page at a time, only when the user asks, and only if the server's operator has turned it on.
>
> **To test:**
> 1. Open SkyMux and turn on the switch. Read the explanation, continue, and allow the VPN configuration.
> 2. Open Safari and load any site. Return to SkyMux, tap Fix slow internet and run the speed check.
> 3. To test Boost, copy the setup bundle below. In SkyMux, open Settings, tap "Connect your server", then paste it.
> 4. To test Express, tap "Open a page in Express" on the main screen and enter an address.
>
> Setup bundle: [PASTE THE OUTPUT OF `skymux pair --bundle`]
>
> **Data:** we receive nothing from the app. The relay used for review is ours and keeps no history of sites visited.

A 6-digit code lasts 5 minutes, so don't give reviewers one. Run a relay for the review with its own token and `--express-pages`, make the bundle with `skymux pair --bundle`, and turn the relay off after approval.
