# The private window

`skymux connect --window` opens a browser window in which many pages start sooner over a slow connection. Unlike [Express pages](how-it-works.md#express-pages), these are the real pages: signing in, forms and web apps work, and the relay can't read them.

```bash
skymux connect --window
```

It needs a relay, and Chrome, Edge, Brave or Chromium on a computer. The window has its own profile, so it starts signed out and without your extensions. Close SkyMux and the window stops working.

## How it works

A browser learns what a page needs only from what has arrived, one round trip after another. SkyMux can't shorten that from outside, because it sees only encrypted bytes. So in this window, the encryption to each website ends in SkyMux on your computer instead of in the browser. SkyMux checks every site's certificate and then:

1. asks for the page, and at the same moment asks the relay what the site's **front page** needs. The relay looks at the front page as a stranger would.
2. asks the sites for those files, over connections that only your computer can read, before the page itself has arrived.
3. lets the relay start connections to the page's other hosts with a first message that your computer made. Your computer finishes them. The relay never has a key.

When the page has arrived, SkyMux stops guessing and cancels style sheets that the page does not use.

## What the relay can see

The same as with any site: its name, when you visit and how much data moves. It can't read the page or its address. New is that:

- The relay learns that you use this window, and whether it is a phone or a computer.
- It loads the site's front page and style sheets itself. The website sees one more visitor, coming from the relay, without cookies.
- It names files for your computer to ask for. A dishonest relay could make your computer load a public address without cookies, but could not read the answer or put anything into a page.

## What changes on your computer

- **SkyMux holds your pages in memory**, including passwords you type into them, as the browser does. It writes none of it to disk or to its log.
- **The window trusts one extra key.** SkyMux makes it when it starts, keeps it in memory only, and tells this one window its hash. Nothing is installed on your computer, and no other browser trusts it. Chrome may show a bar about an unsupported option.
- **The padlock shows SkyMux's certificate**, not the website's. SkyMux checks the real one against Mozilla's list of authorities. If something is wrong with it, the browser connects by itself and shows its usual warning.
- **Files asked for ahead carry no cookies.** An answer goes only to the page it was fetched for, and only if the site would have given your browser the same one.
- **Certificates get fewer checks than in Chrome.** SkyMux doesn't look up whether one was revoked, or whether it was logged publicly.
- **Sites can learn a little about each other.** They share SkyMux's connections, so a page can probably tell from how fast a host connects whether you used it lately.
- **Connections that the relay starts** always use TLS 1.3 with an ordinary X25519 key. Chrome adds a second key against future quantum computers, which this window does not.

The window's own proxy has no password, so other accounts and programs on the computer can use your relay through it. They can't see your pages. SkyMux refuses `--window` together with `--proxy-auth`.

## What it leaves to the browser

WebSockets, sites that ask for a certificate from you, and sites that check which browser they talk to. The browser connects to those by itself, through SkyMux, encrypted all the way as usual. The first page of a site that checks browsers takes about two round trips longer.

## How much sooner

Timed in Chrome on 2026-12-23 over a simulated satellite link (6 Mbps, 600 ms, 1% loss), not on a real flight. Seconds, median of 24 real websites, each opened twice:

| | Without SkyMux | SkyMux | Private window |
| --- | --- | --- | --- |
| First text | 6.7 | 3.9 | 3.2 |
| Largest text or image | 8.2 | 4.6 | 4.1 |

Compared with SkyMux in your usual browser, the window gains most on sites that ask for many files and little on others. On 8 of the 24 the first text came later. Whole pages finished in about the same time.

## When it doesn't help

- The page has little in common with the site's front page, or the site turns the relay away.
- The site is one you opened recently in this window, so the browser has its files already.
