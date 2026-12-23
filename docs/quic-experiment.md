# QUIC carriers: experiment and verdict

**Verdict: don't ship it yet. Get BBR onto every relay first.** Against a relay with BBR, QUIC nearly
doubles download speed on a 20 Mbps link that loses packets and answers the first request 0.6 s
sooner, but pages load at most about 20% faster. That does not pay for a second transport.

**The exception is a relay host that cannot run BBR but can receive UDP.** There QUIC downloads were
3 to 120 times faster on a 20 Mbps link, because its congestion control runs inside SkyMux and needs nothing from the
kernel.

The QUIC code is not on main. The working version is commit [dcddfa0](https://github.com/Kodylow/skymux/commit/dcddfa0cd8f586592d6ca488682a6e9b2f6acdb3),
behind a `quic` cargo feature. This page records what it did, and the choice is open to change.

## Why BBR matters most

SkyMux asks the kernel for BBR on every TCP connection. An unprivileged process only gets it if the
host has already loaded `tcp_bbr`. Otherwise the relay uses the host default, usually Cubic, which
mistakes radio noise for congestion. The relay's setting is the one that counts, because the relay
paces the downloads.

## Results

Medians of 10 runs at a 600 ms round trip. TCP is today's eight carriers, once with BBR refused by the
relay host (Cubic) and once with it. QUIC is two connections with the `satellite` congestion control
described below, and does not depend on the host.

| 20 Mbps link | Loss | TCP, Cubic | TCP, BBR | QUIC |
| --- | --- | --- | --- | --- |
| Start to first response | 0% | 1.84 s | 1.83 s | 1.22 s |
| | 1% | 1.83 s | 1.83 s | 1.22 s |
| | 3% | 1.83 s | 2.13 s | 1.22 s |
| 30-object page, 1 MB | 0% | 3.12 s | 2.61 s | 2.63 s |
| | 1% | 3.71 s | 2.83 s | 2.92 s |
| | 3% | 6.13 s | 3.74 s | 3.53 s |
| One download | 0% | 4.97 Mbps | 12.8 Mbps | 16.5 Mbps |
| | 1% | 0.52 Mbps | 8.05 Mbps | 14.5 Mbps |
| | 3% | 0.17 Mbps | 7.15 Mbps | 13.6 Mbps |
| Small request during two downloads | 0% | 1.20 s | 1.14 s | 1.21 s |
| | 1% | 0.60 s | 0.71 s | 0.62 s |
| | 3% | 0.60 s | 0.64 s | 0.62 s |
| Small request 1 s after cancelling them | 0% | 0.90 s | 0.99 s | 0.60 s |
| | 1% | 0.60 s | 0.91 s | 0.60 s |
| | 3% | 0.60 s | 1.01 s | 0.60 s |

| 2.5 Mbps link | Loss | TCP, Cubic | TCP, BBR | QUIC |
| --- | --- | --- | --- | --- |
| Start to first response | 0% | 1.86 s | 1.86 s | 1.25 s |
| | 1% | 1.86 s | 1.86 s | 1.25 s |
| | 3% | 1.86 s | 1.86 s | 1.25 s |
| 30-object page, 1 MB | 0% | 5.82 s | 4.36 s | 4.25 s |
| | 1% | 6.27 s | 4.76 s | 4.33 s |
| | 3% | 8.22 s | 6.46 s | 5.22 s |
| One download | 0% | 1.91 Mbps | 1.96 Mbps | 2.26 Mbps |
| | 1% | 0.31 Mbps | 1.67 Mbps | 1.98 Mbps |
| | 3% | 0.20 Mbps | 1.23 Mbps | 1.74 Mbps |
| Small request during two downloads | 0% | 1.06 s | 3.03 s | 1.07 s |
| | 1% | 0.61 s | 2.56 s | 0.88 s |
| | 3% | 0.61 s | 2.86 s | 0.68 s |
| Small request 1 s after cancelling them | 0% | 1.12 s | 1.17 s | 0.61 s |
| | 1% | 0.61 s | 1.17 s | 0.61 s |
| | 3% | 0.61 s | 1.09 s | 0.61 s |

At 7% loss, the median measured on 16 flights in
[2018](https://aqualab.cs.northwestern.edu/publication/2018/jrula-www18):

| | Link | TCP, Cubic | TCP, BBR | QUIC |
| --- | --- | --- | --- | --- |
| Start to first response | 20 Mbps | 2.57 s | 2.50 s | 1.22 s |
| | 2.5 Mbps | 2.52 s | 2.22 s | 1.27 s |
| 30-object page, 1 MB | 20 Mbps | 14.1 s | 4.83 s | 3.88 s |
| | 2.5 Mbps | 15.8 s | 6.63 s | 5.45 s |
| One download | 20 Mbps | 0.08 Mbps | 4.88 Mbps | 9.71 Mbps |
| | 2.5 Mbps | 0.09 Mbps | 1.06 Mbps | 1.32 Mbps |

With loss, Cubic's small requests look quick only because its downloads leave the link nearly empty.

A single download reached 4.97 Mbps with Cubic on the clean 20 Mbps link. The same test gave
15.8 Mbps on main as of 51c67d9, before the relay stopped pausing between
reads. The likely reason is that the pauses kept Cubic from overflowing the link's queue while it
sped up. That has not been confirmed.

The TCP numbers on the slow link vary widely between runs: with BBR, the slowest small request took
63 s. Cancelled downloads explain part of it. The relay keeps sending what it had already
queued, up to 16 MB per carrier, while QUIC can drop a cancelled stream's data. A bound on that queue
would give TCP the same benefit.

Other checks, on the 20 Mbps link:

| | TCP, eight carriers | QUIC, one connection | QUIC, two connections |
| --- | --- | --- | --- |
| Small requests just after the busiest path goes dead (slowest of 8) | 0.64 s | 3.85 s | 0.64 s |
| First response when the network drops UDP | 1.84 s | not run | 2.82 s |

So a single QUIC connection is not enough, and a network that blocks UDP costs one extra second at
start, after which the client runs its normal TCP carriers.

### Congestion control

One download, two QUIC connections, 20 Mbps:

| | No loss | 1% loss | 3% loss |
| --- | --- | --- | --- |
| `satellite` | 16.5 Mbps | 14.5 Mbps | 13.6 Mbps |
| `bbr` | 13.8 Mbps | 13.4 Mbps | 12.3 Mbps |
| `cubic` | 16.5 Mbps | 0.58 Mbps | 0.29 Mbps |
| `newreno` | 16.5 Mbps | 0.34 Mbps | 0.12 Mbps |

- **Cubic and NewReno** are unusable on a lossy satellite link, in QUIC as in TCP.
- **BBR**, as implemented in the quinn library, handles loss but overfills slow links. On the
  2.5 Mbps link with no other loss, one connection lost about a third of its own packets.
- **`satellite`** is Cubic that ignores a loss when round trips are not getting longer, because a
  full queue delays packets and radio noise does not. It is about 100 lines (`satellite.rs`) and has
  only been tried on this emulator, with random loss and one user. Expect it to need work on a link
  with a very short queue or bursty loss.

### Cost

- Stripped `skymux` binary: 11.8 MB without the feature, 13.1 MB with it.
- On loopback, `skymux bench-load` (8 at a time, 24 downloads of 8 MB) moved about 540 MB/s over QUIC
  and 1,000 MB/s over TCP. QUIC encrypts and acknowledges in user space, so expect more battery use.
- About 850 lines of transport code, plus a UDP port to open on the relay.

## Why not ship it

1. **Pages change little.** Up to 3% loss, against BBR, pages on the 20 Mbps link finish within 6% of
   TCP in either direction. The best case, 7% loss or the slow link, is about 20% sooner.
2. **The emulator flatters QUIC.** Many satellite networks split TCP connections and repair loss
   themselves. They cannot do that for QUIC. On such a network, compare the TCP column at 0% loss
   with the QUIC column at 1% or 3%: most of the advantage over BBR disappears.
   [Published measurements](https://arxiv.org/abs/2202.08228) of QUIC over real geostationary links
   found poor goodput, and note that such repair does not work for QUIC.
3. **The hosted relay probably cannot use it.** Replit's
   [port documentation](https://docs.replit.com/replit-workspace/ports.md) describes HTTP ports only
   and does not mention UDP. QUIC therefore works only with a self-hosted mTLS relay.
4. **Some cabins block UDP, and nobody here has measured a real flight.** The
   [satmux notes](https://github.com/Th0rgal/satmux), written from flights, advise pausing UDP VPNs
   because of blocked UDP, and describe cabin gateways splitting TCP on port 443. How often each
   happens, and how much loss TCP really sees, decide this. The emulator cannot answer either.

Reconsider if a flight test on a self-hosted relay shows UDP getting through and TCP downloads
running well below the link speed, or if a relay has to live on a host without BBR.

## Trying it

```sh
git fetch origin pull/47/head && git checkout dcddfa0
cargo build --release -p skymux --features quic

# Relay: also open the UDP port in the firewall
skymux relay --listen 0.0.0.0:443 --quic-listen 0.0.0.0:443 --ca-cert … --cert … --key …

# Client
skymux client --relay relay.example.com:443 --quic --server-name … --ca-cert … --cert … --key …
```

The dashboard then shows two carriers labelled `quic-satellite`, or the usual TCP carriers if UDP is
blocked.

## How it works

- Each browser connection gets its own QUIC stream, so a lost packet delays only that connection.
  The frame format is unchanged, and the relay serves each stream with its normal carrier code.
- The client opens two QUIC connections. The TCP carriers wait up to one second for them, then dial
  anyway. If QUIC fails to connect within four seconds, it is not tried again for ten minutes.
- The relay sends the first 32 KB of every response ahead of bulk downloads.
- Both ends use the same certificates as the TCP carriers. 0-RTT is off.

Known gaps: QUIC connections are counted separately from TCP ones in the relay's connection limit,
failed QUIC handshakes are not rate limited per address (UDP source addresses can be forged), and one
stalled upload can hold up other uploads on the same connection.

### Supporting token relays

The prototype only works with relays reached as `host:port` with client certificates. For relays
reached over `wss://` it would also need:

1. A host that passes UDP to the relay. This is the one that cannot be coded around.
2. A certificate the relay owns, because the platform in front of it usually ends TLS. The relay can
   generate one and put its fingerprint in the pairing data, next to the UDP address to dial.
3. The access token or pass sent on the first QUIC stream, checked by the same code and limits as the
   WebSocket sign-in.

## Reproducing the numbers

`skymux eval-geo` cannot drop packets because it proxies TCP. `lossy_link` puts the client and relay
in separate network namespaces and forwards raw packets between them, with 300 ms each way, random
loss in both directions, one round trip of queue, and an uplink a quarter as fast (at least 1 Mbps).
It needs Linux, root, and `tcp_bbr` loaded. The first command lets it emulate a host without BBR, and
changes a system-wide setting until reboot (`echo "reno bbr"` into the same file undoes it).

On main, `lossy_link` measures the TCP carriers, and its cells are written `8:bbr` and `8:cubic`. For
the QUIC rows, check out dcddfa0 as above and use the cells below.

```sh
echo "reno cubic" | sudo tee /proc/sys/net/ipv4/tcp_allowed_congestion_control
cargo build --release -p skymux-eval --example lossy_link
L="sudo target/release/examples/lossy_link matrix --seeds 10 --jobs 40"
$L --out main.jsonl --cells tcp:8:bbr,tcp:8:cubic,quic:1:satellite,quic:2:satellite,quic:2:bbr,quic:2:cubic,quic:2:newreno
$L --out loss-7.jsonl --loss 7 --cells tcp:8:bbr,tcp:8:cubic,quic:2:satellite,quic:2:bbr
$L --out dead-path.jsonl --mbps 20 --loss 0,1 --cells tcp:8:bbr,quic:1:satellite,quic:2:satellite --blackhole
$L --out udp-blocked.jsonl --mbps 20 --loss 0 --cells tcp:8:bbr,quic:2:satellite --block-udp
```

Measured on 2026-12-22 (Pacific) with main as of ab919e1, on a 4-core Linux 6.18 cloud VM. The 7%
runs came later, on 34fd10f. All 580 runs completed. Each line of output is one run in JSON.

These tables predate per-stream flow control (55273cf). With it, one TCP download with BBR at 20 Mbps
and 1% loss falls from 8.2 to 3.9 Mbps (medians of 20 runs), because `WindowTuner` shrinks the receive
window after a lossy round. Holding the window at 8 MB restores 7.9 Mbps. Without loss, and for pages,
the difference is within 5%.
