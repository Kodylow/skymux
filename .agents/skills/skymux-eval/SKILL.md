---
name: skymux-eval
description: >-
  Measure SkyMux over a simulated satellite link. Use before and after a change
  meant to make it faster, and before writing any speed claim.
---

# Measuring SkyMux

```sh
cargo build --release --locked -p skymux-cli
./target/release/skymux eval-geo --out generated-artifacts/geo_eval.json
```

`eval-geo` runs SkyMux through a simulated satellite link inside one process. The JSON it writes
includes the link profile it used. `skymux eval-geo --help` lists the current options, and the code is
in `crates/skymux-eval`.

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

- `skymux security-check` runs the security checks.
- `skymux ffi-check --harness PATH` runs the compiled C test. `scripts/gate.sh` shows how to build it.
- `skymux bench-origin` and `skymux bench-load` measure throughput without the simulated delay.
