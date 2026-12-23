# Benchmarks

Every speed claim in this repository should point to a command and its result. These were measured on 23 December 2026 at commit `51c67d9`, on a 4-core Linux cloud machine.

## With and without SkyMux

On a simulated 600 ms satellite link, new secure connections through a relay start in about 1.2 seconds instead of 1.8.

A simulator adds satellite delay (600–640 ms, plus jitter) and limits bandwidth. `curl` fetches small pages from local test sites over real TLS, first directly and then through SkyMux with a relay. Each number is the median of three runs of the typical request.

| Test | Without | With a relay |
| --- | ---: | ---: |
| Pages one at a time (`tr_cold_single_ttfb`) | 1,835 ms | 1,215 ms |
| Several pages in a row (`te_sequential_navigation`) | 1,880 ms | 1,269 ms |

The saving is about one satellite round trip per new connection.

What this does not show:

- It is a simulator. Nothing here was measured on a plane.
- The test also resets and freezes some connections on purpose. The rates are invented, so do not quote how many requests finish with and without SkyMux.
- Large downloads can be slower through a relay than without one.
- Direct Mode showed no speedup in our tests: 1.80 seconds with and without it. Those tests did not cover its address cache.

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

## Quick check

`skymux eval-geo` runs four requests per test on a 600 ms, 2.5 Mbps link. It now also reports the same request without SkyMux and through Direct Mode; the results below are from before that was added.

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

Run each side at least three times on the same machine, report every failure, and update the table, date and commit together. The README quotes the first sentence of the results.
