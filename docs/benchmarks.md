# Benchmarks

Every speed claim in this repository should point to a command and its result. Unless a section says otherwise, these were measured on 23 December 2026 at commit `bf65060`, on a 4-core Linux cloud machine with Linux's usual buffer limits.

## With and without SkyMux

On a simulated 600 ms satellite link, new secure connections through a relay start in about 1.2 seconds instead of 1.8.

`skymux-bench` sends real network packets over a link that adds 600 ms per round trip and limits speed to 20 Mbps down and 5 Mbps up. It runs each test through a relay, through Direct Mode and without SkyMux. These are medians of three runs. No request in the table failed.

| Test | Without | Direct Mode | Relay |
| --- | ---: | ---: | ---: |
| First connection to a site, first reply | 1.80 s | 1.81 s | 1.21 s |
| Second connection to it, first reply | 1.80 s | 1.20 s | 1.21 s |
| First connection, 1% of packets lost | 1.80 s | 1.81 s | 1.21 s |
| Page of 12 files, 32 KB each | 2.70 s | 2.70 s | 2.63 s |
| Same page at 2.5 Mbps | 3.20 s | 3.20 s | 2.60 s |
| 16 MB download | 9.9 Mbps | 9.9 Mbps | 11.6 Mbps |
| Same download, 1% of packets lost | 7.8 Mbps | 7.8 Mbps | 6.8 Mbps |

The saving is about one satellite round trip per new connection.

What this does not show:

- It is a simulator. Nothing here was measured on a plane, and the loss rate is an assumption. [Recordings from planes](#real-websites-over-recorded-connections) lost far less.
- SkyMux does not make downloads faster in general. The relay was ahead on a clean link and behind on one that loses packets.
- What a frozen connection does to a download has improved since. Measured again on 25 December 2026 at commit `8690203`, all three downloads finished although their connection froze 3 seconds in. With two of eight connections frozen, new requests got their first reply after 1.2 seconds.
- Browsers often keep connections open or start spare ones, so they gain less than this test, which opens a new connection each time.
- Eight downloads at once, with each connection limited to 2.5 Mbps, ran at 3.1 to 8.9 Mbps through a relay and a steady 6.7 without one.

### Repeat it

It needs Linux and root, and takes about four minutes. Nothing leaves the machine.

```bash
cargo build --release -p skymux-eval --bin skymux-bench
sudo ./target/release/skymux-bench satellite 3 results.json
```

The first line it prints shows the machine's buffer limits. Compare runs only where those match. These used 212992, the usual Linux value.

## The whole product over recorded connections

This compares what a person gets at each step, in a browser that is already in use. On planes with high satellites, first text appears about 1.4 times sooner with SkyMux alone or with Boost, 2.2 times with Boost and [the Chrome extension](read-ahead.md), and 3.8 times in [Express](how-it-works.md#express-pages).

Chrome opened 24 public websites on GitHub's machines, over [recordings of real connections](../eval/recordings/README.md) played back on Linux. It had shown one small page of another site before. Each site was opened in all five ways over the same moment of the same recording, in random order. "Sooner" is the average ratio (geometric mean) to the page without SkyMux, with its 95% range. The seconds are medians.

| First text | High satellites on planes: 14 recordings, 134 comparisons | | Starlink on planes: 3 recordings, 14 comparisons | |
| --- | ---: | ---: | ---: | ---: |
| Without SkyMux | 4.9 s | | 0.65 s | |
| SkyMux without a relay, with the extension | 3.7 s | 1.4× (1.3 to 1.4) | 0.64 s | 0.9× (0.8 to 1.1) |
| Boost | 3.6 s | 1.4× (1.4 to 1.5) | 0.47 s | 1.5× (1.3 to 1.7) |
| Boost with the extension | 2.2 s | 2.2× (2.0 to 2.4) | 0.47 s | 1.4× (1.3 to 1.6) |
| Express | 1.2 s | 3.8× (3.5 to 4.2) | 0.32 s | 2.0× (1.7 to 2.3) |

- **On the ground** (Starlink in a car, restaurant Wi-Fi, 4G and a fast train, 20 comparisons) Boost showed text 1.2 times sooner and Express 1.6 times. SkyMux without a relay changed nothing.
- **The whole page** finished 1.8 times sooner with Boost on high satellites, and 1.6 times where the site asked for about the same number of files both times. The extension did not change that. Without a relay it was 1.4 and 1.2 times.
- **The next page:** after 20 seconds of reading, the test opened the link that the extension would guess. On 17 pages over high satellites the extension with Boost had it ready. Its text showed after 0.06 seconds instead of 1.4. This holds only if the guess is right, and the extension found something to guess on 8 of the 24 sites.
- **The words of more pages** (added after 0.9.0, 25 December 2026, GitHub runs 51704570850 and 51719927128): the same 24 sites over 14 recordings of high satellites, with Boost. After 20 seconds of reading the test pointed at a random link on the screen for 0.3 seconds and clicked it. On 97 clicks in two runs the next page's first text took 1.6 seconds without SkyMux, 1.2 with the extension from 0.9.0 and 0.7 with the new one (medians). Its words were ready on 54 clicks, which took 0.2 seconds instead of 0.9 to 1.0. On the others it made no clear difference. Between the runs the extension became stricter about links that act and about pages where someone is signed in. The second run alone, with the stricter rules, had 48 clicks: 1.6 seconds without SkyMux, 1.1 with the old extension and 0.8 with the new one, and the words were ready on 26. People don't click at random, so their share of ready pages will differ. Sites that change pages without a real page load, such as react.dev and aljazeera.com, are not in these numbers, and neither is the first page of a visit, which is no faster. The extension used 0.1 to 0.3 MB more.

What this does not show:

- A replay is not a flight, and the other limits [below](#real-websites-over-recorded-connections) hold here too.
- Express was slower than the page without SkyMux in 8 of the 134 comparisons. Some sites, such as Delta's, turn out to need their full page, which then opens after the relay has tried.
- One site, apnews.com, often refused GitHub's machines. Seven comparisons with a refused page are left out.
- The Android app's browser was not part of it. It now has [Words first](read-ahead.md#words-first) too. On an emulator with WebView 149, over a link with 600 ms of delay and no other limit, five public pages showed text after 0.86 seconds instead of 1.47 (medians of 20 pairs, 1.7 times sooner, `BrowserLiveTest`, 24 December 2026). With the words of more pages loaded ahead as well, a linked page showed text 0.23 seconds after the tap instead of 0.96 (medians of 10 pairs on 4 public sites, `showsANextPageFromWordsItLoadedEarly`, 25 December 2026). Those were taps on links whose words were ready. That took 0.02 to 0.07 MB for each page read on three of the sites, and 1.9 MB on Wikipedia, whose pages are long. No phone and no plane recording was tried.

Measured on 24 December 2026 at `a597782`, before the Express page work was shared out between people. The older test below started a new browser for each page, which makes the wait without SkyMux longer.

## The race on the website

The website's `/race` page shows one page loading without SkyMux, with Boost and in Express. The pages are drawn, and the times are from one real load of each, over a recording from a plane with a high satellite.

Chrome opened five public pages on GitHub's machines, with a phone's screen size and browser name, over the same 14 recordings and in the same way as in [the whole-product test](#the-whole-product-over-recorded-connections), twice each. These are medians in seconds, first text and then the end of loading. "Sooner" is the average ratio (geometric mean) for first text.

| Page | Comparisons | Without | Boost | Express | Boost sooner | Express sooner |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Wikipedia, "Airplane" | 27 | 3.8, 7.5 | 2.7, 4.4 | 1.1, 2.0 | 1.6× | 3.5× |
| GOV.UK, living abroad | 28 | 3.9, 5.0 | 2.6, 3.5 | 1.1, 1.1 | 1.6× | 3.8× |
| weather.gov | 28 | 4.9, 11.4 | 3.4, 9.4 | 1.0, 1.1 | 1.5× | 5.0× |
| nasa.gov | 24 | 4.9, 19.3 | 3.5, 12.0 | 1.1, 2.8 | 1.4× | 4.8× |
| tsa.gov, what you can bring | 26 | 4.1, 20.0 | 2.7, 13.3 | 1.0, 1.2 | 1.6× | 4.2× |

The race uses the first three, because loading ends within about ten seconds. For each it shows the load whose six times are closest to these medians:

| Page | Recording | Without | Boost | Express |
| --- | --- | ---: | ---: | ---: |
| Wikipedia | `geo-64294-1702583497` | 3.763, 6.660 | 2.780, 4.259 | 1.172, 1.529 |
| GOV.UK | `geo-64294-1702583497` | 3.764, 4.809 | 2.692, 3.603 | 1.060, 1.041 |
| weather.gov | `geo-64294-1741353143` | 4.740, 10.737 | 3.515, 9.036 | 1.064, 1.126 |

- These pages were picked because they are in the public domain or openly licensed, before they were timed. All five work in Express, which not every site does, so Express gains a little more here than over 24 sites.
- The browser also filmed its screen, in all three ways alike.
- An Express page is simpler than the page it copies. The race draws both the same.
- Seven of the 140 comparisons are left out: Wikipedia refused one load, and in six a load didn't end within 45 seconds. Those were NASA's and TSA's pages without SkyMux, once also with Boost, so the real gap there is a little wider.
- SkyMux without a relay was not part of it.

Measured on 25 December 2026 at `d760ed4`.

## Real websites over recorded connections

On recordings of connections that people measured on real planes, first text appears about 1.8 times sooner with SkyMux on high satellites, and about 4.8 times sooner with Express. On good Wi-Fi, 4G and trains, SkyMux makes little difference.

Chrome opened 24 public websites on GitHub's machines, over [recordings of real connections](../eval/recordings/README.md) played back on Linux. Each site was opened without SkyMux, with it and as an Express page over the same moment of the same recording. "Sooner" is the average ratio (geometric mean) over all pairs, with its 95% range. The seconds are medians.

| Recorded connection | Pairs | First text without | SkyMux | Express | SkyMux sooner | Express sooner |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| High satellites on planes, 14 recordings | 80 | 6.2 s | 3.6 s | 1.2 s | 1.8× (1.6 to 2.0) | 4.8× (4.0 to 5.7) |
| Starlink on planes, 3 recordings | 26 | 0.9 s | 0.7 s | 0.5 s | 1.35× (1.3 to 1.4) | 1.5× (1.1 to 1.6) |
| Starlink in a car, 2 recordings | 11 | 1.6 s | 0.6 s | 0.5 s | 1.6× (1.2 to 2.1) | 2.6× (2.5 to 2.7) |
| Restaurant Wi-Fi, 4G and fast trains, 7 recordings | 96 | 0.8 s | 0.7 s | 0.5 s | 1.1× (1.0 to 1.2) | 1.8× (1.5 to 2.3) |
| 4G in a car, 2 recordings | 34 | 1.1 s | 1.0 s | 0.6 s | 1.0× (1.0 to 1.1) | 1.8× (1.8 to 1.9) |

On the high satellites the whole page finished 1.9 times sooner with SkyMux, and 1.6 to 1.8 times sooner in the 48 pairs where the site asked for about the same number of files both times. Ads that start later or not at all explain the rest.

Large transfers over the same recordings, without a browser. "Without" is a server with Cubic, the most common congestion control, or BBR:

| Recorded connection | Download, against Cubic | Against BBR | Upload, against Cubic |
| --- | ---: | ---: | ---: |
| High satellites whose planes answer for websites, 12 recordings | 1.0× | 1.0× | 0.9× |
| High satellites without that, 2 recordings | 1.4× | 1.2× | 1.3× |
| Starlink on planes, 3 recordings | 6× | 1.0× | 2.7× on one, unfinished without on two |

What the recordings say about earlier numbers on this page:

- **Planes with high satellites rarely lose packets.** 207 of 228 moments lost no ping at all. The steady 1% in most tests here is harsher than that, and makes connections without SkyMux look slower than they are, above all for downloads.
- **Equipment on most of these planes already speeds up downloads.** On four of five networks it answers a website's handshake itself, within about 5 ms. So SkyMux gains nothing on a large download there, and uploads of about 8 seconds take 9% longer. Pages still gain, because encryption and requests cross the satellite.

What this does not show:

- A replay is not a flight. Nothing here was measured on a plane with SkyMux.
- On high satellites the recorded speed stays constant for the length of a page. Queues are assumed everywhere, and round trips on Wi-Fi, 4G and trains are too.
- The replay is harder on Cubic than the Starlink flights were: 10 to 17 Mbps against 17 to 53 for most downloads in the air. So the real gain there is below 6×. The upload speed is assumed, 30 Mbps, and an upload that took over 45 seconds counts as unfinished.
- The relay stood right next to the link's end on the ground. A relay further away takes more of the gain on quick connections.
- On the slowest train recording SkyMux may be slower: first text 0.84× as soon, with a 95% range of 0.69 to 1.01 in 16 pairs.

Measured on 24 December 2026 at `2e6cc6f`. `skymux-dev link` plays the recordings back.

## Clicking a link on Starlink and ordinary Wi-Fi

With the Chrome extension, a clicked link shows its first text about 1.5 times as fast as without SkyMux on recordings of Starlink, 4G, trains and restaurant Wi-Fi. Without the extension, SkyMux makes clicks there slower.

The setup is that of [Real websites over recorded connections](#real-websites-over-recorded-connections): 24 public sites in Chrome, 34 recordings, 770 page visits. Chrome read a page for 0, 2 or 6 seconds, moved a real mouse to a link picked by chance and clicked it 150, 365 or 800 ms later. The button went down 80 ms before the click. "Before" is main at `d760ed4` or later, without the extension. Each cell says how many times as fast the first text came (geometric mean over pairs, 95% range).

| Clicked link, first text | Pairs | Extension, against no SkyMux | Extension, against SkyMux before | Relay change alone, against SkyMux before |
| --- | ---: | ---: | ---: | ---: |
| Restaurant Wi-Fi, 4G and trains, 21 recordings | 76 to 84 | 1.5× (1.2 to 1.9) | 1.9× (1.5 to 2.5) | 1.1× (0.95 to 1.3) |
| Starlink, 8 recordings | 32 to 34 | 1.6× (1.2 to 1.9) | 1.7× (1.3 to 2.1) | 1.0× (0.9 to 1.15) |
| High satellites on planes, 5 recordings | 14 to 24 | 0.75× (0.6 to 0.9) | 1.2× (1.0 to 1.4) | 1.0× (0.85 to 1.15) |

The first byte of a clicked page came 1.1 times as fast (1.0 to 1.3) with the relay change alone. An earlier run with 177 clicks compared the new extension with the one before it: 1.2 times as fast (1.1 to 1.3).

What this does not show:

- **Without the extension, SkyMux still slows clicks down**: first text 0.77× as fast on ordinary connections (0.7 to 0.9), 0.65× on high satellites. First visits to a site are faster with SkyMux, or as fast.
- **On high satellites a click within 6 seconds of opening a page is slower than without SkyMux**, also before this change. The first page still gains more than the click loses: both waits together are 1.1× (1.0 to 1.2) as fast without the extension and 1.3× (1.1 to 1.4) with it. Where a round trip takes 200 ms or more, the extension does the same as before this change. The satellite row was measured while it still loaded pages on a mouse press there too.
- People don't pick links by chance or hover for exactly these times. The times follow [instant.page](https://instant.page/), which says that half the links pointed at for 65 ms get clicked.
- On ordinary connections the first page finished loading later with the extension than without it, 0.9× as fast (0.8 to 1.0).
- On a simulated link with a 700 ms round trip and 10% loss, calls beside a download were as good as before in the median of 33 pairs of runs. The slowest 5% of round trips took over a second in 4 of the new runs and none of the old, which may be chance.

Measured on 24 December 2026.

### Slow satellite connections on planes

Here the extension leaves clicks alone, and a click soon after opening a page takes longer than without SkyMux. The slower the connection, the larger the loss. SkyMux now makes such a click about 1.1 times as fast as before on connections under 2 Mbps, which leaves most of the loss.

Chrome opened one of the 24 sites, waited 0, 2 or 4 seconds after the first text and clicked a link. The time runs from the click to the first text of the next page. Each ratio is a geometric mean over pairs with its 95% range, and above 1 means SkyMux was faster.

| Recorded high-satellite flights | Pairs | Middle value | Speed |
| --- | ---: | --- | --- |
| Under 2 Mbps, 35 recordings: before against new | 99 | 4.8 s, 4.1 s | 1.11× (1.04 to 1.19) |
| Under 2 Mbps: no SkyMux against new | 96 | 2.6 s, 4.1 s | 0.66× (0.60 to 0.74) |
| Under 2 Mbps: no SkyMux against before | 96 | 2.6 s, 4.7 s | 0.59× (0.53 to 0.66) |
| All speeds, 24 recordings: no SkyMux against before | 181 | | 0.81× |

- **First pages keep their lead**: on connections under 2 Mbps their first text came 1.2 times as fast as without SkyMux (1.1 to 1.3), before and after this change.
- On connections of 2 Mbps and more, an almost identical version made no difference that 83 clicks could show.
- Why the rest is slower is only partly known. SkyMux puts seconds of the old page on a slow connection before it knows how slow it is. Putting less there, or keeping one connection free for clicks, did not help on a test page.
- Calls beside a download, downloads, uploads and pages on seven simulated bad connections were level with before (48 calls, 42 runs).

Measured on 25 December 2026 (UTC) on GitHub's 4-core Ubuntu machines. "Before" is main at `de78550`. The test ran from commit `cf8039e`, for parts 0 to 5, and was removed afterwards:

```sh
sudo python3 eval/recorded_lab/lab.py bin chrome-linux64/chrome chrome-headless-shell-linux64/chrome-headless-shell "$NODE" recordings eval/recorded_lab/plan.json 0 6
```

## Reading on the website, with nothing installed

Someone on a plane without SkyMux opens [`/read`](self-hosting.md#reading-without-skymux) on a relay's website and types an address. On planes with high satellites, first text appears about 1.3 times sooner on the first visit, counting the wait for `/read` itself, and about 3.6 times sooner for each page after that. On Starlink planes, the first visit gains nothing certain.

Middle value of each time, with the average gain and the range it lies in with 95% certainty:

| Recorded plane | Pairs | Page opened directly | `/read` itself | Page through `/read` | Sooner, first visit | Sooner, each page after |
| --- | --- | --- | --- | --- | --- | --- |
| High satellite | 120 | 4.8 s | 2.1 s | 1.2 s | 1.3× (1.25 to 1.42) | 3.6× (3.2 to 4.0) |
| Starlink | 25 | 0.73 s | 0.20 s | 0.42 s | 1.1× (0.95 to 1.20) | 1.6× (1.4 to 1.95) |

- **All 24 websites count**, also the four that mostly or sometimes open their full page instead (AP News, Delta, Allrecipes, FlightAware). There, trying the relay first costs time: 15 of the 120 first visits on high satellites were more than a tenth slower.
- The time to type the address is not counted, nor the time to find the website.
- 8 of 153 comparisons are left out, because one of the two pages showed no text within a minute or came back as an error.
- Data per page, middle value on high satellites: 0.46 MB instead of 2.5 MB. That counts `/read` too.

Measured on 25 December 2026 (UTC) at `6c3ec4d`, with Chrome on GitHub's 4-core Ubuntu machines, over 17 recordings of plane connections and 9 of the 24 websites from the tests above on each. A new browser opened each page. The relay ran beside the recording, not on Replit. That commit holds the test, which was removed afterwards; its workflow `visitor-lab.yml` ran this for parts 0 to 5:

```sh
sudo python3 eval/visitor_lab/lab.py bin chrome-linux64/chrome chrome-headless-shell-linux64/chrome-headless-shell "$NODE" recordings eval/visitor_lab/plan.json 0 6
```

## Direct Mode

This test looks only at opening connections. It was measured on 23 December 2026 on the same kind of machine, for [pull request 27](https://github.com/Kodylow/skymux/pull/27). Two isolated networks are joined by a link that adds delay and drops packets, and real kernel TCP runs across it. Each number is the time to open a connection. "Without" is a client that races addresses the way browsers do.

| Situation | Without | With |
| --- | ---: | ---: |
| 40 ms link, 5% of packets lost, slowest 1 in 20 | 1,058 ms | 194 ms |
| 600 ms link, 5% of packets lost, slowest 1 in 20 | 1,617 ms | 1,004 ms |
| Second connection to a site, 0.6 s after the first, 600 ms link | 603 ms | 2 ms |
| First visit to a site, 600 ms link, nothing lost | 1,213 ms | 1,209 ms |
| First two addresses for a site are dead, 600 ms link | 1,712 ms | 2,014 ms |

Real pages on a high satellite, with Chrome set up by the automatic setup file. Measured on 25 December 2026 for the change that hands browsers straight to the sites there: 24 real sites, 28 recorded flights, 103 to 138 paired visits on GitHub's machines. Each number is the speed until text shows against no SkyMux, where 1 is level and more is faster, with 95% intervals.

| | Before the change | After it |
| --- | ---: | ---: |
| First page | 0.99 (0.97 to 1.01) | 1.02 (level: half of the visits were no faster) |
| Clicked link | 0.78 (0.72 to 0.85) | 0.99 (0.96 to 1.03) |

In the last column three sites had answered before the browser opened. Without that, the first click came at 0.90 (0.84 to 0.97).

What this does not show:

- The 5% loss rate is an assumption, not a measurement from a plane.
- Direct Mode does not make downloads or a clean first visit faster. On the lossy 600 ms link, the slowest 1 in 20 first replies took about 2.6 s with and without it.
- On a 600 ms link nearly every connection opens a second one, which costs a little data.
- No phone or real flight was tested, and neither was a network that silently drops IPv6.

It needs Linux, root and Python 3.12 or later. Nothing leaves the machine.

```bash
cargo build --release -p skymux-client --example direct_proxy
sudo python3 eval/direct_bench.py after=target/release/examples/direct_proxy
```

## SkyMux Home

The results are in [Keep the whole home quick](home.md#what-it-gains). The test isn't in this repository,
because it needs a virtual machine that boots a router's kernel.

- Router: Linux 6.8 in QEMU without hardware help, 2 cores, on a machine with 4. Built with
  `cargo build --profile dist -p skymux-home --target x86_64-unknown-linux-musl`, started with
  `skymux-home run --log --ping` and three addresses behind the simulated line.
- Modem: a plain queue of 200 ms at 200/20 Mbps, 120 ms down and 500 ms up at 150/10 and
  400 ms down and 800 ms up on the others. The hotel line also loses 0.2% of packets.
- Load: 4 uploads or 8 downloads from one device, with TCP Cubic. The call sends a packet every 20 ms. The
  page opens in Chrome again and again for 21 seconds, starting 8 seconds after the load.
- The virtual router can't carry 200 Mbps while it queues. The router set by hand reached 136 Mbps there
  and SkyMux Home 154, so part of that row's lost speed belongs to the test.

It was also tried on OpenWrt 25.12.7 with that kernel: turning it on, crashing it, turning it off, and
one run of the DSL line, which gave 62 ms and 2.6 s. OpenWrt's own firewall didn't start on that kernel,
so plain address translation stood in for it. Not tested: a real router, its download of packages, and
fast lines on slow routers.

## Finding the cause of slow internet

In 300 simulated homes, `skymux fix` named the slowest part correctly in 290, and named every fault and nothing else in 284. An earlier run of the same homes gave 290 and 280. It blamed nothing in the 44 homes without a fault.

`doctor_lab` builds each home from a random number: a Wi-Fi network, a router and an internet line that carry real packets, with no, one or two of 13 faults, or a sign-in page. It runs the check, then opens a test page three times without and with the fix the check picked. Times are for the middle home. Measured on 24 December 2026 on the machine above, with 22 homes at a time.

| What was wrong | Found | Fix tried | Page without | Page with it | At least 20% faster |
| --- | ---: | --- | ---: | ---: | ---: |
| Slow at looking up websites | 21 of 21 | Fast lookup | 11.05 s | 0.39 s | 17 of 17 |
| Big packets get lost | 18 of 18 | Boost | not in 15 s | 0.69 s | 18 of 18 |
| Line loses packets | 20 of 21 | Boost | 6.10 s | 1.04 s | 19 of 19 |
| Satellite or other far link | 31 of 31 | Boost | 9.20 s | 4.46 s | 28 of 28 |
| Long way to one website | 28 of 28 | Boost | 2.18 s | 0.61 s | 26 of 27 |
| Others use the connection | 15 of 18 | Boost | 5.62 s | 2.83 s | 16 of 16 |
| App on this device uses it | 25 of 25 | Boost | 3.72 s | 1.53 s | 18 of 23 |
| Weak or crowded Wi-Fi | 19 of 19 | Boost | 4.68 s | 2.23 s | 12 of 18 |
| Long queue at the router | 14 of 22 | Boost | 0.76 s | 0.61 s | 7 of 13 |
| Limit on each connection | 18 of 19 | Boost | 1.57 s | 1.31 s | 9 of 18 |
| Slow line | 23 of 23 | none | | | |
| Website slow to answer | 21 of 21 | none | | | |
| Boost server far away or down | 34 of 34 | none | | | |
| Sign-in page | 2 of 2 | none | | | |

A home with two faults counts in both rows. A page that took over 15 seconds counts as 15.

What this does not show:

- These are simulated homes, made by the people who wrote the check. No real Wi-Fi, router or provider was tested, and it has not run on a Mac yet.
- Boost made the page at least 25% slower in 4 of 178 homes, all with a busy app. The command says so when that happens.
- The Boost server sat next to the websites. A real one adds the distance between them.
- A long queue on a fast line is often missed, because a three-second test can't fill it.
- Whether slow Wi-Fi has a weak signal, the slow band or too many devices comes from the radio, on Linux, Android and Mac. The simulated radio is always right, so the lab doesn't show how well real ones tell.
- A page that is waiting for a lost lookup can take five seconds or more, which makes the lookup rows look so large.
- Broken IPv6 is checked by unit tests only, because the lab machine has no IPv6.

It needs Linux and root:

```bash
cargo build --release -p skymux-eval --example doctor_lab
L=target/release/examples/doctor_lab
sudo $L run --from 20000 --count 300 --jobs 22 --fix > runs.jsonl
$L score runs.jsonl --wrong
```

## Several relays

These were measured before SkyMux opened [sites closer than the relay](how-it-works.md#sites-closer-than-the-relay) directly, which changes the results for near websites. With one far relay, SkyMux made good connections slower. With [relays in several places](../deploy/README.md#several-places), it keeps up with a direct connection, and is faster to far websites.

Seconds until a page of 75 files, 2.5 MB together, has finished loading in Chrome, on simulated links. Medians of 5 or 6 runs, first visit:

| Where the device's internet comes out, and the website | Without | One relay, US East | Relays in US East, West Europe, Southeast Asia |
| --- | ---: | ---: | ---: |
| Home Wi-Fi, West Europe: site served from nearby | 0.37 | 0.97 | 0.40 |
| Home Wi-Fi, West Europe: site in West Europe | 0.36 | 1.63 | 0.37 |
| Home Wi-Fi, West Europe: site in US East | 1.31 | 0.94 | 0.90 |
| Home Wi-Fi, Southeast Asia: site served from nearby | 0.39 | 2.13 | 0.37 |
| Home Wi-Fi, Southeast Asia: site in US East | 3.14 | 2.14 | 2.02 |
| Home Wi-Fi, US East: site in US West | 1.11 | 1.07 | 1.08 |
| Low satellites, UAE: site served from nearby | 1.29 | 2.21 | 1.40 |
| Low satellites, UAE: site in US East | 3.27 | 2.27 | 2.55 |
| High satellite, West Europe: site served from nearby | 17.7 | 9.3 | 8.0 |
| High satellite, US West: site served from nearby | 18.9 | 9.1 | 8.8 |

The second visit to a far site gains more, because the first one measured the way: from West Europe to US East 1.30 s without, 0.84 with one relay and 0.62 with three.

What this does not show:

- The links are simulated, with 0.5% loss on low satellites and 1% on the high one. Times between places are [Microsoft's medians for its own network](https://learn.microsoft.com/en-us/azure/networking/azure-network-latency), where a detour hardly ever helps. On the public internet it may help more often.
- Not everything got faster. From the UAE, with the nearest of the three relays 83 ms away, first visits to the US site were 0.3 s slower than with one relay there. A 10 MB download from US East to Southeast Asia took 3.1 s with three relays, 2.2 with one and 3.2 without. The reason is not known.

Measured on 24 December 2026 on a 4-core Linux cloud machine, `b1fcdfb` against `2c5c2d5`.

## A second port

[A second port](../deploy/README.md#a-second-port) decides whether pages load at all where port 443 can't be used. Where port 443 works badly, it changes little.

Seconds until the same page has finished loading in Chrome, on a simulated 620 ms satellite link with 0.5% loss, where only port 443 is touched. Medians of 8 runs, 5 in the last row, first visit:

| What happens on port 443 | Without | SkyMux on 443 | SkyMux on 443 and 8443 | SkyMux on 8443 |
| --- | ---: | ---: | ---: | ---: |
| Connections are reset, after 20 seconds on average | never complete | 8.9 | 9.0 | 8.2 |
| Connections go silent, after 30 seconds on average | 2 of 8 finished within 2 minutes | 8.9 | 8.7 | 8.4 |
| Every connection ends within a second | never | no page loaded, 2 runs | 8.2 | not run |

What this does not show:

- The links are simulated. That a plane's proxy breaks port 443 and leaves other ports alone comes from [one passenger's measurements](https://github.com/Th0rgal/satmux). How often it breaks connections is a guess.
- It does not help on Wi-Fi that lets only port 443 out, or that blocks everything until you sign in.
- It makes nothing faster elsewhere. On seven other simulated networks, from home Wi-Fi to satellites and one that blocks the second port, pages finished between 3% sooner and 4% later than without it, which is about the noise of 6 runs.

Measured on 24 December 2026 on a 4-core Linux cloud machine.

## Installing packages

On recordings of real plane Wi-Fi, `skymux run npm install` took 23 seconds instead of 150 for a small project with Vite and React, and `skymux run pip install "fastapi[standard]"` took 35 instead of 176.

These are medians of ten runs each on 25 December 2026: two at different moments of each of five recordings, four from planes with high satellites and one from a Starlink plane. All 100 runs finished. "Times as fast" compares runs over the same moment and is their geometric mean.

| Command | Without | With `skymux run` | Times as fast | Downloaded |
| --- | ---: | ---: | ---: | ---: |
| `npm install`, Vite and React, 308 packages | 150 s | 23 s | 6.0 | 71 → 21 MB |
| `npm install express`, 65 packages | 27 s | 6.3 s | 3.9 | 1.8 → 1.4 MB |
| `npm ci`, the first project with its lockfile | 23 s | 20 s | 1.2 | 21 → 21 MB |
| `pip install "fastapi[standard]"`, 59 packages | 176 s | 35 s | 4.1 | 23 → 24 MB |
| `pip install requests`, 5 packages | 17 s | 8.5 s | 1.8 | 1.2 → 1.3 MB |

An earlier single run on each recording, with SkyMux as a plain proxy, was about as fast as without it for `git clone`, `cargo fetch`, `npm install` and `pip install` (1.0 to 1.1 times).

With and without `skymux run`, npm wrote the same `package-lock.json` for 21 sets of popular packages, and pip chose the same versions for 18. One more set of each can't be installed, and failed the same way.

What this does not show:

- The recordings were played back with `skymux-dev link`, and nobody has tried this on a plane.
- The registries' real answers were recorded once and played back by a server next to the relay. The real ones take longer to answer, on both sides. Looking up a very large project for the first time can take much longer than here: up to 46 seconds for 1,166 packages while the server was still recording.
- npm and pip started with empty caches. A tool that has the packages already gains little.
- On a fast connection `skymux run pip install` can take a second or two longer.

### Typing in a remote terminal

On a link that adds 600 ms per round trip, a letter typed in `skymux run ssh` showed after 7 to 8 ms, against 430 to 620 with `ssh` (median of 20 to 41 letters in each of six programs). Between 23 of 41 letters (`vim`) and 35 of 38 (`tmux`) showed within 50 ms. The others waited for their echo as usual, because nothing had been echoed yet since Enter or an arrow key, or because they were commands. At the end, the screen was the same as with `ssh` in the shell, `vim`, `nano`, `tmux`, `less` and Python. This link has a fixed delay and loses nothing.

## Quick check

`skymux-dev eval-geo` runs four requests per test on a 600 ms, 2.5 Mbps link. Its link is simpler than the one above, so use it to check that SkyMux works, not to compare download speeds.

```bash
./target/release/skymux-dev eval-geo
```

| Test | Median of each run |
| --- | --- |
| Without SkyMux | 1,815, 1,815, 1,812 ms |
| Direct Mode, first visit | 1,850, 1,849, 1,840 ms |
| Relay, website encryption untouched | 1,233, 1,222, 1,241 ms |
| Relay, after two connections freeze | 1,222, 1,234, 1,222 ms |

All requests succeeded. The command does not report a failure when some don't, so check that every `ok` says `4/4`.

## Updating these numbers

Run each side at least three times on the same machine, report every failure, and update the table, date and commit together. The README quotes the first sentence of the results.
