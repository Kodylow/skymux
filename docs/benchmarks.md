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

- It is a simulator. Nothing here was measured on a plane, and the loss rate is an assumption.
- SkyMux does not make downloads faster in general. The relay was ahead on a clean link and behind on one that loses packets.
- A download is lost if its connection freezes. In all three tries it stopped with an error about 7 seconds later. New requests carried on.
- Browsers often keep connections open or start spare ones, so they gain less than this test, which opens a new connection each time.
- Eight downloads at once, with each connection limited to 2.5 Mbps, ran at 3.1 to 8.9 Mbps through a relay and a steady 6.7 without one.

### Repeat it

It needs Linux and root, and takes about four minutes. Nothing leaves the machine.

```bash
cargo build --release -p skymux-eval --bin skymux-bench
sudo ./target/release/skymux-bench satellite 3 results.json
```

The first line it prints shows the machine's buffer limits. Compare runs only where those match. These used 212992, the usual Linux value.

## Direct Mode

This test looks only at opening connections. It was measured on 23 December 2026 on the same kind of machine, for [pull request 27](https://github.com/Kodylow/skymux/pull/27). Two isolated networks are joined by a link that adds delay and drops packets, and real kernel TCP runs across it. Each number is the time to open a connection. "Without" is a client that races addresses the way browsers do.

| Situation | Without | With |
| --- | ---: | ---: |
| 40 ms link, 5% of packets lost, slowest 1 in 20 | 1,058 ms | 194 ms |
| 600 ms link, 5% of packets lost, slowest 1 in 20 | 1,617 ms | 1,004 ms |
| Second connection to a site, 0.6 s after the first, 600 ms link | 603 ms | 2 ms |
| First visit to a site, 600 ms link, nothing lost | 1,213 ms | 1,209 ms |
| First two addresses for a site are dead, 600 ms link | 1,712 ms | 2,014 ms |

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

## Several relays

With one far relay, SkyMux makes good connections slower. With [relays in several places](../deploy/README.md#several-places), it keeps up with a direct connection, and is faster to far websites.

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

[A second port](../deploy/README.md#a-second-port) decides whether SkyMux connects at all where something breaks port 443. Where port 443 works badly, it changes little.

Seconds until the same page has finished loading in Chrome, on a simulated 620 ms satellite link with 0.5% loss, where only port 443 is touched. Medians of 8 runs, 5 in the last row, first visit:

| What happens on port 443 | Without | SkyMux on 443 | SkyMux on 443 and 8443 | SkyMux on 8443 |
| --- | ---: | ---: | ---: | ---: |
| Connections are reset, after 20 seconds on average | never complete | 8.9 | 9.0 | 8.2 |
| Connections go silent, after 30 seconds on average | 2 of 8 finished within 2 minutes | 8.9 | 8.7 | 8.4 |
| Every connection ends within a second | never | 3 of 3 not connected after 100 seconds | 8.2 | not run |

What this does not show:

- The links are simulated. That a plane's proxy breaks port 443 and leaves other ports alone comes from [one passenger's measurements](https://github.com/Th0rgal/satmux). How often it breaks connections is a guess.
- It does not help on Wi-Fi that lets only port 443 out, or that blocks everything until you sign in.
- It makes nothing faster elsewhere. On seven other simulated networks, from home Wi-Fi to satellites and one that blocks the second port, pages finished between 3% sooner and 4% later than without it, which is about the noise of 6 runs.

Measured on 24 December 2026 on a 4-core Linux cloud machine.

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
| Edge mode, where the relay can read the request | 610, 625, 615 ms |

All requests succeeded. The command does not report a failure when some don't, so check that every `ok` says `4/4`.

## Updating these numbers

Run each side at least three times on the same machine, report every failure, and update the table, date and commit together. The README quotes the first sentence of the results.
