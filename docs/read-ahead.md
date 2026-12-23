# Read ahead in Chrome and Edge

While you read a page, this browser extension loads the page you are likely to open next. If the guess is right, the page is already there when you click.

Unlike [Express pages](how-it-works.md#express-pages), nobody can read what you open. The browser loads the page itself, through SkyMux, with the site's encryption intact.

## Install

It is not in the Chrome Web Store yet.

1. Download this repository, or run `git clone https://github.com/Kodylow/skymux`.
2. Open `chrome://extensions` (or `edge://extensions`) and turn on **Developer mode**.
3. Choose **Load unpacked** and pick the `extension` folder.
4. Start SkyMux with `skymux connect`. The extension waits until SkyMux is running.

It needs Chrome or Edge 121 or newer on a computer. It doesn't work on phones yet, and Firefox can't show pages loaded this way.

Chrome will say the extension can read your data on all websites. It needs that to find the links on a page. It sends nothing anywhere: it talks only to SkyMux on your own computer, and only to ask whether SkyMux is running and the connection is busy. It keeps the addresses of pages you opened in memory until you close the browser, so that it doesn't load them again.

## What it loads

- At most 2 pages at a time, and only from the site you are on.
- A "next page" link or the largest headline on the screen. Pointing at a link for a moment loads that one instead.
- Only once this page has finished and the connection has gone quiet. A download or a video makes it wait.
- Not again on a site where 4 pages in a row went by with no right guess, until you restart the browser. Pointing at a link still works.

## What it leaves alone

Opening some links changes something, so these are never loaded early: sign-in and sign-out, carts and payment, deleting, voting, subscribing, confirmation links, downloads, and links with a one-time code. Pages with a password or card field are skipped entirely.

This goes by the words in the address and on the link, mostly in English with some other European languages. A badly built site could still have a link that acts when it is loaded and doesn't look like it. If a site misbehaves, open the extension and turn it off for that site.

## What it costs

A wrong guess costs that page's data, up to about 8 MB for one page. The extension shows how much it has used today, how many pages it loaded and how many of those you opened. If your Wi-Fi plan is limited by data, turn it off.

Websites see a visit when a page is loaded early, even if you never open it. The request is marked as early, and good analytics tools leave it out.

## If nothing is loaded ahead

- The extension says "Waiting for SkyMux": start SkyMux with its dashboard on the usual address, `127.0.0.1:19840`.
- In Chrome, check that **Settings > Performance > Preload pages** is on. Some ad blockers turn it off.
- Chrome stops loading pages early in Energy Saver mode and when memory is short.
- Sites that change pages without a real page load, as many web apps do, can't use this. The extension notices and stops trying there.
