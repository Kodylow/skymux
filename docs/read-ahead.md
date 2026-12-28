# Read ahead

While you read a page, this browser extension loads the page you are likely to open next. If the guess is right, the page is already there when you click.

On a slow connection it also shows [what a page says](#words-first) while the rest of that page is still loading, and [screens of web apps that you open again](#saved-screens) right away.

Unlike [Express pages](how-it-works.md#express-pages), the relay can't read the pages. The browser loads them itself, through SkyMux, with each site's encryption intact.

## Install

It is not in the Chrome Web Store yet.

1. Download `skymux-read-ahead.zip` from the [latest release](https://github.com/Kodylow/skymux/releases/latest) and unzip it. Keep the folder: Chrome runs the extension from there.
2. Open `chrome://extensions` (or `edge://extensions`) and turn on **Developer mode**.
3. Choose **Load unpacked** and pick that folder.
4. Turn on SkyMux, in the Mac app or with `skymux connect`. The extension waits until it is running.

It is made for Chrome or Edge 121 or newer on a computer. We test it in current versions of Chrome, and nobody has tried it in Edge yet. On Android, use [the browser in the SkyMux app](#on-android). Firefox can't show pages loaded this way.

Chrome will say the extension can read your data on all websites. It needs that to find the links and the words on a page. It sends nothing anywhere: it talks only to SkyMux on your own computer, and only to ask whether SkyMux is running, how busy and how slow the connection is, and whether it uses mobile data. It keeps the addresses of pages you opened in memory until you close the browser, so that it doesn't load them again.

## What it loads

- At most 2 whole pages at a time, and only from the site you are on.
- A "next page" link or the largest headline on the screen. Pointing at a link for a fifth of a second loads that one instead.
- On a connection that answers within 200 ms, such as Starlink or home Wi-Fi, a short look is enough: after the pointer has been on a link for 65 ms, the browser asks for that page alone, without its pictures, styles and scripts. The rest follows if the pointer stays. That is at most 20 pages for each page you read. It is off while SkyMux adds mobile data, where you seem to be signed in, and on sites that took more than half a second to answer.
- On such a connection also the page behind a link when you press the mouse button on it. The click itself comes when you let go, about a tenth of a second later.
- Guesses load only once this page has finished and the connection has gone quiet. A download or a video makes it wait.
- Not while SkyMux [adds mobile data](two-networks.md) to weak Wi-Fi, because a wrong guess would cost some of it. Pointing at a link still works.
- Not again on a site that refused it twice in a row, until you restart the browser. Some sites answer only real clicks.
- Not again on a site where 4 pages in a row went by with no right guess, until you restart the browser. Pointing at a link still works.

### The words of more pages

On a slow connection, where a round trip takes 200 ms or more, the extension also loads only the words of up to 12 pages that the links on your screen lead to, and of up to 36 as you scroll. That is each page itself, without its pictures, styles and scripts. When you open one, [Words first](#words-first) shows its text right away while the rest loads, so a guess needn't be the best one to help.

- It follows the same rules as above: only this site, never links that look like they do something, not over mobile data that SkyMux added, and not where guesses keep being wrong.
- It starts once the page has loaded and the connection is quiet, or 6 seconds later, because some pages never go quiet.
- Not on pages where you seem to be signed in: ones that offer to sign out, or link to your account without offering to sign in. There, opening a page can mark a message as read. Some sites hide all that until you open a menu, and then the extension can't tell. So it never does this for messages, inboxes, mail, notifications and chats.
- The browser keeps them for 5 minutes.
- It is off while **Read ahead** or **Words first on slow Wi-Fi** is off.

## Open a page in Express

With Boost on, the extension has a button that opens the page you are on [in Express](how-it-works.md#express-pages): the relay loads it on the ground and sends one small copy. **The relay can read that page** and up to 12 that it links to, which it [loads while you read](how-it-works.md#load-the-next-pages-while-you-read). So it is never done for you, and don't use it for private links. The button is there while SkyMux goes through a relay.

## Videos wait for you

Many sites start silent videos by themselves. While SkyMux is on, those wait, and nothing of them loads until you press play. A video without a picture of its own shows as an empty box with a play button. Videos with sound, and videos that start because you pressed something, work as always.

Sites see a browser that doesn't allow videos to start by themselves. One that looks closely can tell that SkyMux is on. Cameras and video calls are never held back. If a site shows something wrong, turn it off for that site, or turn off **Videos wait for play** under **More options**. A page that is already open changes when you load it again.

## What it leaves alone

Opening some links changes something, so these are never loaded early: sign-in and sign-out, carts and payment, deleting, voting, subscribing, confirmation links, restarting or stopping something, downloads, and links with a one-time code. Nothing is loaded early from devices at home, such as a router or a printer. Pages with a password or card field are skipped entirely.

This goes by the words in the address and on the link, mostly in English with some other European languages. A badly built site could still have a link that acts when it is loaded and doesn't look like it. If a site misbehaves, open the extension and turn it off for that site.

## Finish downloads

When a download breaks off because the connection was lost, the extension waits until SkyMux is connected again and lets the browser carry on. The browser asks the site only for the part that is missing. Without this, Chrome shows the download as failed and waits for you to press Resume. It also does that whenever a computer's Wi-Fi turns off for a moment, or a Mac sleeps.

- It resumes what broke off in the last 24 hours. It gives up on a download after 5 tries in which nothing arrived.
- It leaves alone what you paused or cancelled, and downloads that the site can't continue.
- Uploads can't be continued this way. Only the site itself can offer that.
- To do this it sees your browser's list of downloads. It doesn't read the files and sends the list nowhere.
- Turn it off with the switch in the extension.

## What it costs

A wrong guess costs that page's data, up to about 8 MB for one page. The words of 12 pages are usually well under 1 MB together, and the extension stops at about 3 MB. The extension shows how much it has used today, how many pages it loaded and how many of those you opened, under **More options**. If your Wi-Fi plan is limited by data, turn it off.

Websites see a visit when a page is loaded early, even if you never open it. The request is marked as early, and good analytics tools leave it out.

## If nothing is loaded ahead

- The extension says "Waiting for SkyMux": start SkyMux with its status on the usual address, `127.0.0.1:19840`.
- In Chrome, check that **Settings > Performance > Preload pages** is on. Some ad blockers turn it off.
- Chrome stops loading pages early in Energy Saver mode and when memory is short.
- Sites that change pages without a real page load, as many web apps do, can't use this. The extension notices and stops trying there.

## Words first

A browser shows nothing of a page until the page's styles and many of its scripts have arrived. On satellite Wi-Fi that takes seconds after the text is already there. With **Words first on slow Wi-Fi**, the extension shows headings and paragraphs as plain text as soon as they arrive, and gives way to the real page once that can be drawn. It keeps your place.

- It works while SkyMux is on and a round trip takes 200 ms or more. On faster connections pages open as they always do.
- The words come from the reply your browser is receiving anyway. The site gets no extra request, the relay still can't read the page, and nothing is stored.
- Links in the plain text don't work. They do once the page is there, usually a few seconds later.
- Some pages gain nothing: those that consist of scripts only, and those whose reply the browser doesn't hand to extensions. They open as before.
- A page can finish later than without it, because your browser starts drawing earlier. On simulated satellite links a heavy page finished about one to three seconds later.
- A script that expects the page to be empty while it runs could notice that it isn't. If a site misbehaves, turn it off for that site, or turn off **Words first on slow Wi-Fi**.

The browser in the Android app has it too, with a switch in its menu. It needs a recent Android System WebView. There the script has to keep to the site's own rules, so it stays off on sites that don't let scripts write to their pages. A site that forbids its pages to load anything from itself can get one report, of about a kilobyte, that something was blocked.

## Saved screens

Mail, chat, forums and office tools load every screen from their servers again, even one you saw a minute ago. On satellite Wi-Fi each takes seconds. With **Saved screens in web apps**, the extension remembers how a screen looked and shows that at once when you open it again. The app loads the real screen underneath, and the copy goes away when that is there. A screen you open for the first time takes as long as before.

- A line at the bottom says how old the copy is. You can read and scroll it, and links in it work. Buttons and keyboard shortcuts wait for the real screen. Press Esc to put the copy away.
- The app never gets old data. The copy lies on top of the page and nothing in it runs. The app asks the site for exactly what it always asks for.
- After you press a button or a shortcut, type or drop something, the copy of that screen is deleted and no screen is copied for 30 seconds, because an app may show a message as sent before the site has it. After you send a form, or press something named like "Send", "Delete" or "Sign out", all copies of that site are deleted, in its other tabs too. The names are mostly English.
- Pages with a password or card field are never copied, nor are addresses for signing in, carts, orders, payments and banking. Coming across one deletes all copies of that site, because the next person to sign in may be someone else.
- Copies stay in the memory of the tab, at most 20 for up to 30 minutes. They are never stored or sent, and go when you close or reload the page.
- It works while SkyMux is on and a round trip takes 200 ms or more, in apps that change screens without a full page load.
- The browser may ask again for a picture or style sheet of the copy that it didn't keep.
- If a site misbehaves, turn it off for that site, or turn off **Saved screens in web apps**.

## On Android

Chrome on Android takes no extensions, so the SkyMux app has a small browser of its own. Turn on SkyMux, tap **Browse** on the home screen and open a page. The menu has the switches and today's numbers: pages loaded early, pages you opened, and data used.

It picks links by the same rules as the extension, with these differences:

- It keeps one page ready, not two, to save memory.
- It keeps [the words of more pages](#the-words-of-more-pages) too, of up to 20 for each page you read. That is often less than 0.1 MB, but can be 2 MB where pages are long, and it stops at about 3 MB.
- It works only on Wi‑Fi, and not while SkyMux adds mobile data. Phones with little memory still get the browser, but it doesn't read ahead.
- It needs a recent Android System WebView. The menu says so if yours is too old.
- Silent videos always wait for you there.
- It opens only https pages. A site that insists on http opens in your usual browser.
- When you close it, it clears history, sign-ins, cookies and stored files. If Android ends the app first, that happens the next time you open the browser.

The menu can also open the page in Express, save it for the flight, or open it in your usual browser.
