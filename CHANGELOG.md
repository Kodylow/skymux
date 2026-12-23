# Changelog

What changed for people who use SkyMux. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/). Before 1.0, a minor version (0.**7**.0) may change
command-line options, the relay protocol or the C interface; a patch version won't.

## [0.7.0] - Unreleased

### Added

- Android: a browser inside the app that loads the page you are likely to open next while you read.
  It forgets history, sign-ins and cookies when you close it.
- An extension for Chrome and Edge that loads the page you are likely to open next while you read.
  Pages stay encrypted all the way to the site. It shows the data it used and has an off switch.
- Set up your own relay with one command. It gets its own HTTPS certificate, needs no domain name,
  and ends with a pairing code. Run it again to upgrade without pairing your devices again.
- Android: when your server refuses a 6-digit code, the app says whether the code is wrong, expired,
  already used or cancelled.
- Android: share a link and choose "Save for the flight", then open, update or remove saved pages from
  Express pages on the home screen.
- Android: share a link to SkyMux and choose "Open in Express", or use Express pages on the home screen
  when your server allows them.
- Express pages: open `http://127.0.0.1:8080/` and type an address, and the relay loads that page on
  the ground and sends one small copy, text first. The relay can read pages opened this way, and
  only those, so it must be started with `--express-pages`.
- Save pages for the flight: `http://127.0.0.1:8080/` and every Express page can save a page on this
  device. It then opens at once, even without Wi-Fi or a relay, and SkyMux loads only what changed.
- Express opens pages that are blank without scripts, when the relay has a browser to run them
  (`--express-browser`), and shows more of a page's images and text.
- The relay serves the SkyMux landing page at `/`, with interactive previews of the Android and
  Mac apps.
- `SKYMUX_TRUSTED_PROXIES` lets a relay behind an HTTPS front end limit sign-in attempts per user,
  and `GET /debug/proxy` suggests its value to the operator.
- The status says why SkyMux can't connect: the relay refused the pass, couldn't be reached, or
  failed the security check.
- `skymux record`, and "Record this Wi-Fi" in the Android app, measure a flight's Wi-Fi in about a
  minute: delay, lost packets, speed, blocked ports and whether UDP works. They need no relay, and
  the results stay on the device until you share them.
- The dashboard has a box that opens a page in Express, in a new tab.
- The Mac app says why a pairing code was refused: unknown, expired, used or cancelled.
- The Mac app opens a page in Express from its menu, and "Open in Express" in the Services menu
  opens a link from any app.
- `skymux connect --whole-mac` sends all of a Mac's traffic through SkyMux and puts the Mac's own
  proxy settings back when SkyMux stops.
- `skymux connect` says when the relay stops answering and when it is back.
- The iPhone app opens Express pages from its main screen while Boost is on, and "Open in Express" in
  Safari's share sheet opens the page you are on.
- Every release archive includes the licences of the open-source libraries SkyMux is built from.
- Direct Mode on a computer has the same dashboard, speed check, problem report and Wi-Fi sharing
  as a relay connection.

### Changed

- On Android, SkyMux now covers every app. Before, apps that ignore Android's proxy setting got no
  help. With Boost, HTTPS from every app goes through the relay, and address lookups are answered on
  the phone. Calls and other traffic go straight out.
- On phones with Boost on, browsers stay online when the relay can't be reached, and `http://` pages
  open. Before, both failed until you turned Boost off. Android then says "On, without Boost", and
  Boost comes back by itself.
- The status that apps and scripts read has the same fields in both modes, plus `mode`.
- Problem reports survive a server restart when it has a database. They are deleted after 30 days,
  and one can be deleted sooner by its reference.
- Unknown addresses on the relay show a "page not found" page instead of a success message.
- The website loads with less data, and browsers can keep its pages for ten minutes.
- The website sends the apps itself, so a download starts sooner on slow Wi-Fi, and shows the
  install steps while it runs.
- The Android download is much smaller. It no longer installs on Chromebooks or emulators with
  Intel or AMD chips.
- A paused or slow download no longer holds up everything else on its connection, and pages open
  sooner while a large download runs.
- The command line is smaller. `skymux connect` replaces `client` and `direct`, `relay` also covers
  `relay-ws`, and `pair` replaces `pair-code`. The old names are gone.
- The relay protocol changed. Update the relay and every device together; if they don't match, the
  device reports it.
- A refused pairing code now says whether it is unknown, expired, already used or cancelled, and
  one person's wrong guesses no longer cancel everyone's codes.
- The Flight Deck demo moved from `/` to `/flight-deck`.
- `deploy/flight-day-setup.sh` is gone. Use `deploy/install.sh` for a relay and
  `deploy/share-from-laptop.sh` to share a laptop's connection.
- Building from source needs Rust 1.88 or newer. Earlier versions already failed to build the
  locked dependencies; the requirement is now stated.
- `skymux --version` and diagnostic reports show the release version. Every earlier release
  reported 0.1.0.
- SkyMux checks its relay connections every 20 seconds when nothing is loading, instead of every
  0.75 seconds, so the phone can rest.
- On Android, SkyMux reacts as soon as the phone changes network. Turbo Boost reconnects, and
  Direct Mode forgets addresses it looked up on the old network.
- The iPhone app's source is rebuilt around one switch that works without a relay. It says On only
  after a real request gets through. There is still no iPhone download.

### Fixed

- Switching between Direct Mode and Turbo Boost while connected no longer cuts off the internet
  while the app still says it is connected.
- The app reports an error when another app is using the port SkyMux needs.
- Pages opened while the plane changes satellites load instead of failing first, and SkyMux
  reconnects without a growing delay over a long flight.
- SkyMux no longer drops working relay connections because of a single lost packet, or because a
  slow link is busy. On very slow links that made many of a page's files fail.
- Downloads and uploads carry on when their relay connection is lost, for example when the plane
  changes satellites. They continue over another connection from the last byte that arrived.
- A download that can't be finished now fails in the browser instead of looking complete.
- Downloads, uploads and pages use all relay connections at once, so a lost packet on one of them no
  longer slows the others. Pages go ahead of large files, whichever connection they use.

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

[0.7.0]: https://github.com/Kodylow/skymux/compare/v0.6.8...main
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
