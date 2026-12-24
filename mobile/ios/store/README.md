# App Store and Mac distribution

What Apple asks for, ready to copy in. Nothing here submits anything. Rules were checked on 22 December 2026, and each one links its source.

## The main risk: how the iPhone tunnel works

Apple's [note on packet tunnels](https://developer.apple.com/documentation/technotes/tn3120-expected-use-cases-for-network-extension-packet-tunnel-providers) says not to use one "to host a network listener or proxy server". SkyMux does exactly that: the extension runs a proxy on `127.0.0.1:8080` and points iOS at it. With Boost off there is also no remote server, and Apple describes a packet tunnel as something that carries traffic to one.

Apple may reject the app for this. Better answers to a rejection need engineering: read IP packets from the tunnel and carry them to the relay, and make Boost the only mode on iPhone. Submit to external TestFlight first, because Apple reviews the first build there too, and that tests the question before a public launch.

## What only the account owner can do

1. **Enrol as an organization** in the Apple Developer Program. [Guideline 5.4](https://developer.apple.com/app-store/review/guidelines/) accepts VPN apps from organizations only.
2. **Agree to the bundle IDs before the first upload**, because they can't change afterwards: `dev.skymux.app`, `dev.skymux.app.PacketTunnel`, `dev.skymux.app.ExpressAction` and the app group `group.dev.skymux.shared`. Xcode registers them all, with the Network Extensions, App Groups and Keychain Sharing capabilities, the first time `build-app.sh archive` runs.
3. **Create the app** in App Store Connect and check that the name SkyMux is free.
4. **Publish the privacy policy** at `/privacy` on the relay, and choose a support page.
5. **Promise not to share data.** Guideline 5.4 says a VPN app may not "sell, use, or disclose to third parties any data for any purpose, and must commit to this in their privacy policy". The policy needs that sentence, and it must be true.
6. **Answer the encryption, age rating and EU trader questions** described below.
7. **Create a Developer ID Application certificate** and a notarization key for the Mac app.

## iPhone: build and upload

```bash
brew install xcodegen
./mobile/ios/build-app.sh project                          # to run it on your own iPhone from Xcode
APPLE_TEAM_ID=XXXXXXXXXX ./mobile/ios/build-app.sh archive   # makes a signed .ipa, uploads nothing
```

Upload the `.ipa` with Apple's Transporter app. Uploads [need Xcode 26 or later](https://developer.apple.com/support/upcoming-requirements/). The version comes from the root `Cargo.toml`, and the build number is the count of git commits.

A VPN does not run in the simulator. Before uploading, try these on a real iPhone: turning on and off, Safari through Boost, moving between Wi-Fi and mobile data, and a long download. iOS stops a tunnel extension that uses too much memory, and that has not been measured yet.

## Purchases

The iPhone app sells nothing, has no pass codes and connects only to the person's own server, so it needs no in-app purchase. If that changes, [guidelines 3.1.1 and 3.1.3(b)](https://developer.apple.com/app-store/review/guidelines/) apply: an app may not unlock features with its own codes, and a pass bought on the website may work in the app only if the app also sells it as an in-app purchase.

## App privacy answers

- **Do you or your partners collect data from this app?** No. With Boost off, nothing reaches us. With Boost on, traffic goes to a server the person runs. Problem reports go through the iPhone's share sheet to whoever the person picks. If the person agrees to help make SkyMux faster, that same server also learns which way of sending was faster, roughly how fast the network is, and what a check found slow.
- Change this answer if the app ever connects to a relay run by SkyMux. It would then collect browsing history, handled in memory, and from people who agreed to help, performance data that is not linked to them.
- `Resources/PrivacyInfo.xcprivacy` gives the same answer. `build-app.sh check` also compares its list of sensitive system calls with what the finished app really uses.

## Other App Store Connect answers

- **Encryption:** Yes, the app uses standard encryption that is not part of iOS (TLS through rustls and ring). Apple [asks for a French declaration](https://developer.apple.com/help/app-store-connect/reference/app-information/export-compliance-documentation-for-encryption/) if the app is sold in France. Check with a lawyer whether US reporting rules also apply.
- **Countries:** leave out any that license VPN services, such as mainland China. Guideline 5.4 wants the licence details in the review notes.
- **EU:** declare whether you are a trader. Apps without that answer are not sold in the EU.
- **Category:** Utilities. **Price:** Free. **Ads:** None.
- **Age rating:** fill in Apple's questionnaire. The app shows no content of its own.
- **Text:** `en-US/`. **Reviewer instructions:** `review-notes.md`.
- **Screenshots:** iPhone only. `../simulator-screenshots.sh` takes them, but upload only the ones that match what the app does on a real device.
- Do not write "anonymous", add speed multiples, or use airline names or logos.

## Mac: direct download

The Mac app changes the system proxy with `networksetup` and starts a helper program. It uses no VPN tunnel, so it needs no Network Extension entitlement and no system extension. The Mac App Store requires a sandbox that blocks this, so the Mac app is a direct download only.

Without a Developer ID signature, macOS blocks the first launch. To sign and notarize:

1. In Xcode, open Settings, Accounts, Manage Certificates, and add **Developer ID Application**.
2. In App Store Connect, open Users and Access, Integrations, and create a team API key for notarization.
3. Build both programs, then run `macos/package-app.sh` with the variables listed at its top.

The same variables work as GitHub Actions secrets once the release workflow passes them on. Never commit the certificate or the key.
