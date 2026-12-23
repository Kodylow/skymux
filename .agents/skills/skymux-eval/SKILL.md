---
name: skymux-eval
description: >-
  Measure SkyMux performance and run its C-FFI and security gates. Use before
  and after any change that claims to make SkyMux faster.
---

# SkyMux Evaluation

Build in release mode first. Quote the exact command and its numbers with every speed claim.

## `skymux-bench`: before and after a performance change

```bash
cargo gc build --release -p skymux-eval --bin skymux-bench
./target/release/skymux-bench loopback 5 loopback.json     # about 1 minute
sudo ./target/release/skymux-bench satellite 3 satellite.json  # about 4 minutes, Linux only
```

- `loopback`: throughput, CPU and allocations per byte for the relay and the client, and the time to
  open a connection. The network is free, so this shows what SkyMux itself costs.
- `satellite`: real TCP across a packet-level 600 ms link with a bottleneck, loss and frozen
  carriers. Each scenario runs through the relay, through Direct Mode and without SkyMux.
- Read the `failed` rows first. A fast median over the requests that survived is not an improvement.
- `net.core.rmem_max` and `wmem_max` change the results. The report records them; compare runs only
  where they match. Stock Linux has 212992, which is what most relays run with.
- Run nothing else on the machine during `loopback`.

## `skymux eval-geo`: a quick look at round trips

Compares no SkyMux, Direct Mode, the relay and the 1-RTT Edge Gateway in about 10 seconds, without
root. Its simulated link ends each TCP connection locally, so it cannot show slow start, socket
buffer limits or loss recovery.

## Gate

Run `./scripts/gate.sh` before claiming completion.
