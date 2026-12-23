---
name: skymux-eval
description: >-
  Measure SkyMux over a simulated satellite link. Use before and after a change
  meant to make it faster, and before writing any speed claim.
---

# Measuring SkyMux

```sh
cargo build --release --locked --bin skymux --bin skymux-dev
./target/release/skymux-dev eval-geo --out generated-artifacts/geo_eval.json
```

`eval-geo` runs SkyMux through a simulated satellite link inside one process. The JSON it writes
includes the link profile it used. `skymux-dev eval-geo --help` lists the current options, and the code is
in `crates/skymux-eval`.

It also sends the same requests without SkyMux and through Direct Mode. Its link ends every TCP
connection locally, so it shows round trips saved but not slow start, socket buffer limits or loss
recovery. For those, and for anything about throughput, use `skymux-bench`:

```sh
cargo build --release --locked -p skymux-eval --bin skymux-bench
./target/release/skymux-bench loopback 5 loopback.json          # about 1 minute
sudo ./target/release/skymux-bench satellite 3 satellite.json   # about 4 minutes, Linux only
```

- `loopback` gives throughput, CPU and allocations per byte for the relay and the client, and the time
  to open a connection.
- `satellite` sends real packets across a 600 ms link with a bottleneck, loss and frozen carriers.
- Read the `failed` rows first.
- Compare runs only where the recorded `rmem_max` and `wmem_max` match. Stock Linux has 212992, which
  is what most relays run with.

## Comparing two versions

1. Build both versions the same way, on the same machine. Leave `CARGO_INCREMENTAL` unset or 0: it can
   change the speed of the release code.
2. Alternate them, old then new, at least five times each, with nothing else running.
3. Compare medians. If the two ranges overlap, report no measurable difference.
4. Check that every request succeeded. A faster run with failures is a regression.
5. Look at the scenarios you did not aim for, and report the ones that got worse.

Changing the simulator changes what the numbers mean. Do that in its own commit, and measure the old
code again on the new simulator before you compare.

## Writing the claim

Give the command, commit, machine, link profile, number of runs, and the numbers before and after.
Say "simulated satellite link" unless it was measured on a flight.

## Other checks in the same binary

- `skymux-dev security-check` runs the security checks.
- `skymux-dev ffi-check --harness PATH` runs the compiled C test. `scripts/gate.sh` shows how to build it.
- `skymux bench-origin` and `skymux bench-load` measure throughput without the simulated delay.
