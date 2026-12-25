# Google Play submission

Everything Play Console asks for, ready to copy in. Nothing here submits anything. Rules were checked on 22 December 2026; each section links its source.

## Before the first upload

1. **Open an organization developer account.** Google [requires one for VPN apps](https://support.google.com/googleplay/android-developer/answer/13634885?hl=en), and it needs a D-U-N-S number, which is free from Dun & Bradstreet. Start here, because verification is outside our control.
2. **Create an upload key** and keep a backup outside the repository. Turn on Play App Signing so Google holds the app signing key:
   `keytool -genkeypair -v -keystore skymux-upload.jks -alias skymux-upload -keyalg RSA -keysize 4096 -validity 10000`
   Copies signed with a different key cannot update each other, so people with the GitHub APK must uninstall it before installing from Play.
3. **Fill in `privacy-policy.md`** (date and support email; the publisher name must match the developer name on the Play listing) and publish it at `/privacy` on the relay.
4. **Run the SkyMux server without `--allow-all-ports`.** With it, the relay logs client addresses on failed connections and the names of blocked destinations, and the privacy policy would be wrong.
5. **Ship the in-app disclosure** in `vpn-disclosure.md`.
6. **Take at least two phone screenshots** of the finished app, 320 to 3,840 px a side, with the long side at most 2.3 times the short one ([specs](https://support.google.com/googleplay/android-developer/answer/9866151?hl=en)).

Build the upload with `../build-play-bundle.sh`. The version comes from the root `Cargo.toml`; every upload needs a higher one.

## Payments

Play [does not allow](https://support.google.com/googleplay/android-developer/answer/10281818?hl=en) a button that leads from the app to Stripe checkout, unless the app is enrolled in a program such as [US external content links](https://support.google.com/googleplay/android-developer/answer/16470497?hl=en). An app where nothing can be bought is allowed, and people may use a pass they bought elsewhere. `-Pskymux.play=true` sets `BuildConfig.PLAY_STORE`, and the app must hide its buy button, price and pricing links when that is true.

## VpnService declaration

[Policy](https://support.google.com/googleplay/android-developer/answer/12564964?hl=en). Record a video of 90 seconds or less showing the app opening, the full disclosure, "Not now", the disclosure appearing again, then "Accept" and Android's prompt.

- **Is VPN the core functionality?** Yes.
- **How it is used:** SkyMux passes other apps' internet traffic through an engine on the device that retries stalled connections. With Boost on, HTTPS traffic is carried over TLS to a relay server. By default, sites closer to the person than the relay are connected to directly instead, which a setting turns off. Calls and other UDP traffic leave the device directly, unless the relay carries calls too, which its operator chooses. Then they go to it encrypted. Everything leaves directly while the relay can't be reached. With Boost off, the engine connects directly to each site and there is no remote server.
- **Data:** Site names and ports are handled to make connections. The app does not store them as history, sell them, or change or add ads.

**Review risk:** the policy describes a tunnel to a remote server and says traffic to that endpoint must be encrypted. It does not say how it treats a VPN that works only on the device, which is what SkyMux is with Boost off. Describe both modes plainly, and show Boost connected in the video.

## Foreground service declaration

The service uses the `systemExempted` type, which Android [lists for VPN apps](https://developer.android.com/about/versions/14/changes/fgs-types-required). If Play Console [asks about it](https://support.google.com/googleplay/android-developer/answer/13392821):

- **What it does:** keeps the VPN running while the person uses other apps, with a visible notification.
- **If interrupted:** the VPN drops and connections in progress in other apps fail.
- **Video:** turn SkyMux on, open a browser, show the notification, turn SkyMux off.

## Data safety answers

[Definitions](https://support.google.com/googleplay/android-developer/answer/10787469?hl=en). "Collected" means sent off the device.

| Data type | Collected | Shared | Optional | Purpose | Why |
|---|---|---|---|---|---|
| Web browsing history | Yes, processed ephemerally | No | Yes | App functionality | With Boost on, the relay handles site names in memory to connect to them |
| User IDs | Yes | No | Yes | App functionality | Pass code, stored as a hash |
| Crash logs | Yes, stored for up to 30 days, at most the 500 most recent | No | Yes | App functionality | Only when the person taps Send on a report |
| Diagnostics | Yes, as above | No | Yes | App functionality | Same report: app and system log lines, connection status |
| App info and performance: other | Yes | No | Yes | Analytics | Only after the person agrees to help: how two sets of settings compared, roughly how fast the network is, what a check found slow and whether a fix helped, added up without a name |
| Other user-generated content | Yes, as above | No | Yes | App functionality | The optional note in a report |

- **Encrypted in transit:** Yes. The relay and all app requests use TLS.
- **Can people ask for deletion:** Yes, through the support address in the privacy policy.
- **Location:** No. The app reads only the internet provider's name from ipinfo.io, which it contacts after an airline page reports a flight or when the connection is very slow. Change this answer if the app ever uses the city or coordinates in that reply.
- **The browser in the app:** Nothing to declare. Google [says](https://support.google.com/googleplay/android-developer/answer/10787469?hl=en) data from a web view where people browse the open web doesn't count as collected by the app. It finds links on the phone and sends nothing about the pages anywhere.
- **Everything else:** No.

Recheck this table if flight detection, problem reports or pass checks change.

## Other App content answers

- **Privacy policy:** `https://skymux.replit.app/privacy`
- **Ads:** No.
- **App access:** The app works without sign-in. Give reviewers a pass code that stays active, so they can test Boost.
- **Target audience:** 18 and over.
- **Content rating:** Utility. No user content is shared between people. If the questionnaire asks whether the app gives open access to the web, answer yes: it has a browser.
- **Government, financial or health app:** No.

## Store listing

- Text: `en-US/`. The title is at most 30 characters and the short description at most 80.
- Icon: `graphics/icon-512.png`. Feature graphic: `graphics/feature-1024x500.png`. Both come from `graphics/render.cjs`.
- Category: Tools.
- Do not write "anonymous", "zero-knowledge" or "hardware-backed". The code does not support those claims.
- Do not add speed multiples, airline names or logos, or words such as "best" and "free" to the text or images.
