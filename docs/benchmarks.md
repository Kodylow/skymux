# Benchmarks

Every speed claim in this repository should point to a command and its result. These were measured on 23 December 2026 at commit `51c67d9`, on a 4-core Linux cloud machine.

## With and without SkyMux

A simulator adds satellite delay (600–640 ms, plus jitter), limits bandwidth, resets some connections when many open at once, and freezes some without closing them. `curl` fetches pages from local test sites over real TLS, first directly and then through SkyMux with a relay. Each number is the median of three runs.

| Test | Measure | Without | With |
| --- | --- | ---: | ---: |
| `tr_cold_single_ttfb`, pages one at a time | typical page | 1,835 ms | 1,215 ms |
| `te_burst_8_origins`, eight at once | typical page | 1,912 ms | 1,310 ms |
| | finished | 4 of 8 | 8 of 8 |
| `te_interactive_under_dual_bulk`, small pages during two downloads | slowest page | 1,908 ms | 1,347 ms |
| | finished | 5 of 8 | 8 of 8 |
| `te_double_blackhole`, two connections freeze | slowest page | 7,512 ms (gave up) | 1,272 ms |
| | finished | 4 of 8 | 8 of 8 |
| All 11 tests | finished, per run | 55, 54, 55 of 73 | 73, 73, 73 of 73 |

In plain terms, pages arrived about 1.5 times sooner, saving one satellite round trip, and no request failed.

What this does not show:

- It is a simulator. The reset and freeze rates are assumptions, and they drive the difference in failures.
- Results vary. In one run, a small page during a download took 2,307 ms with SkyMux instead of the usual 1,250 ms.
- It covers Relay Mode only. [Direct Mode](#direct-mode) is measured separately.

### Repeat it

The test program was removed from the main branch, so these commands take it from history. They need Python 3, `curl` and `openssl`. Run them from the repository root.

```bash
cargo build --release --bin skymux

mkdir -p /tmp/skymux-judge
for f in run_eval geo_sim origin_fixtures; do
  git show b3541861:eval/$f.py > /tmp/skymux-judge/$f.py
done
# The test sites are not on port 443, which a relay refuses by default
perl -pi -e 's/"--allow-loopback",/"--allow-loopback", "--allow-edge-tls",/' \
  /tmp/skymux-judge/run_eval.py

unset http_proxy https_proxy HTTP_PROXY HTTPS_PROXY ALL_PROXY
python3 /tmp/skymux-judge/run_eval.py --system direct
python3 /tmp/skymux-judge/run_eval.py --system skymux_rs \
  --skymux-bin "$PWD/target/release/skymux"
```

## Direct Mode

Measured on 23 December 2026 on the same kind of machine. Two isolated networks are joined by a link that adds delay and drops packets, and real kernel TCP runs across it. Each number is the time to open a connection. "Without" is a client that races addresses the way browsers do.

| Situation | Without | With |
| --- | ---: | ---: |
| 40 ms link, 5% of packets lost, slowest 1 in 20 | 1,058 ms | 194 ms |
| 600 ms link, 5% of packets lost, slowest 1 in 20 | 1,617 ms | 1,004 ms |
| Second connection to a site, 0.6 s after the first, 600 ms link | 603 ms | 2 ms |
| First visit to a site, 600 ms link, nothing lost | 1,213 ms | 1,209 ms |
| First two addresses for a site are dead, 600 ms link | 1,712 ms | 2,014 ms |

What this does not show:

- Direct Mode does not make downloads or a clean first visit faster. On the lossy 600 ms link, the slowest 1 in 20 first replies took about 2.6 s with and without it.
- On a 600 ms link nearly every connection opens a second one, which costs a little data.
- No phone or real flight was tested, and neither was a network that silently drops IPv6.

It needs Linux, root and Python 3.12 or later. Nothing leaves the machine.

```bash
cargo build --release -p skymux-client --example direct_proxy
sudo python3 eval/direct_bench.py after=target/release/examples/direct_proxy
```

## Quick check

`skymux eval-geo` tests SkyMux alone on a 600 ms, 2.5 Mbps link, with four requests per test. It has no "without SkyMux" result to compare with.

```bash
./target/release/skymux eval-geo
```

| Test | Median of each run |
| --- | --- |
| Normal path, website encryption untouched | 1,226, 1,212, 1,225 ms |
| Edge mode, where the relay can read the request | 614, 620, 618 ms |
| Normal path after two connections freeze | 1,229, 1,224, 1,226 ms |

In the second run, one of the four requests after the freeze failed. The other 11 succeeded.

## Updating these numbers

Run each side at least three times on the same machine, report every failure, and update the table, date and commit together. The README quotes the first table.
