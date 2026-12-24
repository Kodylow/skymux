# Keep the whole home quick

SkyMux Home runs on your router. It keeps calls, games and pages quick on every device in the home,
including TVs, consoles and guests' phones, while someone uploads or downloads. Nothing is installed
on those devices.

## Do you need it?

Start a large upload on one device, then make a call or open a page on another. If that becomes slow,
your modem is holding a long queue, and everything you do waits at its end. SkyMux Home fixes exactly
this.

It can't make a slow line faster, and it doesn't fix weak Wi-Fi in a far room.

**Look in your router's settings first.** Some routers have this fix built in, often called SQM or
Smart Queues. Turn it on there and you're done.

| Router | Where |
| --- | --- |
| eero | In the eero app: Settings, Advanced networking, Network services, [SQM](https://eero.com/support/articles/what-is-smart-queue-management-sqm). Not in bridge mode |
| UniFi | Settings, Internet, WAN1, Advanced: Manual, [Smart Queues](https://lazyadmin.nl/home-network/unifi-qos/). Not for lines of [300 Mbps or more](https://help.ui.com/hc/en-us/articles/12648661321367) |
| GL.iNet, firmware 4.11 or later | Admin panel, Flow Control, [SQM](https://docs.gl-inet.com/router/en/4/interface_guide/sqm/) |
| Netgear Nighthawk with DumaOS 3 | routerlogin.net, QoS, [Congestion Control](https://kb.netgear.com/000053112/How-do-I-set-up-Quality-of-Service-QoS-on-my-Nighthawk-router) |

If it asks for speeds, type about 90% of what a speed test shows while nobody else is online. Then run
`skymux fix` again to see whether it helped.

## What it gains

Each cell is without / with SkyMux Home. One device uploads or downloads as fast as it can, while a second
is in a call and a third opens a page.

| Internet line | Meanwhile | Slowest calls, delay | Page finished | Large transfers |
| --- | --- | --- | --- | --- |
| Fiber or fast cable, 200/20 Mbps | upload | 214 / 35 ms | 3.2 / 0.6 s | 19 / 17 Mbps |
| The same | download | 211 / 36 ms | 3.0 / 0.7 s | 189 / 154 Mbps |
| Cable, 150/10 Mbps | both | 519 / 49 ms | 8.5 / 0.8 s | down 91 / 112, up 7.8 / 6.5 Mbps |
| DSL, 25/5 Mbps | both | 888 / 67 ms | 11.9 / 2.6 s | down 21 / 16, up 4.3 / 3.8 Mbps |
| 5G home internet, about 100/12 Mbps | upload | 1318 / 77 ms | 11.7 / 1.0 s | 11.8 / 8.2 Mbps |
| The same | download | 726 / 85 ms | 6.1 / 1.5 s | 92 / 49 Mbps |
| Hotel, 8/3 Mbps, on a travel router | both | 949 / 102 ms | 24.3 / 7.4 s | down 6.6 / 3.7, up 2.8 / 2.4 Mbps |
| Fiber, nothing else going on | | 23 / 23 ms | 0.4 / 0.4 s | |

"Slowest calls" is the round trip that 95% of a call's packets stay under. The real cost is in the last
column: large transfers slow down, most of all on 5G home internet, whose speed changes all the time.

A router set up by hand with the line's true speed did about as well on the steady lines. On the 5G line
it did worse, with 280 and 204 ms, because no single number is right there.

These are simulations: five devices, a Linux router in a virtual machine and an internet line with a
long queue, medians of 3 runs, on 24 December 2026. No real home has tried it yet.
[How it was tested](benchmarks.md#skymux-home).

## Set it up

You need a router that runs [OpenWrt](https://openwrt.org), which includes most GL.iNet routers, or a
Linux computer that already is your router. Sign in to it, and run this:

```bash
wget -O /tmp/skymux-home https://github.com/Kodylow/skymux/releases/latest/download/skymux-home-$(uname -m)
chmod +x /tmp/skymux-home
/tmp/skymux-home on
```

That's all. There are no speeds to type in. The first time someone fills the line, SkyMux Home sees how
fast it is, and keeps following it from then on.

- `skymux-home status` shows the speeds it found and how long things wait now.
- `skymux-home off` stops it and removes everything it added.

On OpenWrt, `on` adds up to three of OpenWrt's own packages: `kmod-sched-cake`, `kmod-ifb` and
`tc-tiny`. `off` leaves those installed.

There are downloads for `aarch64`, which fits most routers of the last few years, `armv7l` and
`x86_64`. Older routers that say `mips` aren't covered.

### Before version 0.8.0 is out

The download comes with version 0.8.0. Until then, build it on any computer with
[Rust](https://rustup.rs):

```bash
git clone https://github.com/Kodylow/skymux
cd skymux
rustup target add aarch64-unknown-linux-musl
RUSTFLAGS="-C linker=rust-lld" cargo build --profile dist -p skymux-home --target aarch64-unknown-linux-musl
```

`ssh root@192.168.1.1 uname -m` tells you what your router is. For `armv7l` use
`armv7-unknown-linux-musleabihf`, and for `x86_64` use `x86_64-unknown-linux-musl`. Then copy it over
and turn it on, with your router's address:

```bash
scp -O target/aarch64-unknown-linux-musl/dist/skymux-home root@192.168.1.1:/tmp/
ssh root@192.168.1.1 /tmp/skymux-home on
```

## How it works

A modem's queue fills only while something sends faster than the line carries. At that moment, the
bytes that come through are the line's real speed. SkyMux Home notices because pings start to take
longer. It then lets the router send slightly less than that, so the queue forms in the router instead.
There, Linux's CAKE gives every device its turn, and a small packet from a call never waits behind a
backup. Now and then it tries a little more, in case the line has become faster.

## What to know

- **Large transfers get slightly slower.** It uses about 94% of the line, and less for a moment after a
  line's speed drops.
- **It pings 1.1.1.1, 8.8.8.8 and 9.9.9.9**, which belong to Cloudflare, Google and Quad9: 20 times a
  second while the line is in use, once a second otherwise. They see your home's address, nothing about
  what you do. Choose others with `--ping`.
- **It never reads or stores traffic.** It looks only at byte counters and ping times.
- **Your router has to do more work.** Every packet now passes its processor. If a fast line gets clearly
  slower with it on, the router is too slow for it.
- **Only one at a time.** It refuses to start beside OpenWrt's SQM or a program that filters what
  arrives from the internet with `tc`, and asks you to turn off hardware
  flow offloading, which sends traffic past every queue.
- If the program crashes or is killed, the last limits stay until it starts again, 10 seconds later.
- Use it only on a network that you run.
