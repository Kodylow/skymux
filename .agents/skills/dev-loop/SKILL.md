---
name: dev-loop
description: >-
  Make SkyMux builds, tests or checks faster. Use when one is slow or runs out of
  disk, and before changing a Cargo profile, cache, linker or check script.
---

# Faster builds and checks

Measure, remove work, then measure again. Add a cache only for work that has to happen.

## 1. Measure the loop people actually run

Time these on one machine, with nothing else running:

- **Cold:** empty `target/`, `cargo test --workspace --locked --no-run`.
- **Edit:** change code that runs, then the same command. Do it at the bottom of the graph
  (`skymux-proto`), in the middle (`skymux-core`) and at the top (`skymux`). `touch`, a
  comment or an unused function is not an edit: the compiler skips most of the work.
- **No change:** the same command again.
- **Run:** the tests with nothing to rebuild.

Record seconds, the size of `target/`, the Rust version and the core count. Repeat each edit at least
twice and ignore a difference smaller than the spread. `cargo build --timings` shows what the time
went on.

Done when you can name the largest cost in seconds.

## 2. Remove work

Try in this order, one change at a time:

1. Stop running it. An everyday check needs no release build when the dev binary answers the same
   question.
2. Run less of it: one crate, one test program, only what the diff can affect.
3. Run it beside something else. Cargo locks `target/`, so its commands queue behind each other;
   test programs that are already built do not.
4. Make it smaller: less debug information, fewer dependency features.
5. Cache what is left.

Keep every check that catches a real fault. Moving one to a slower, less frequent run is fine when
the guide says where it went.

## 3. Prove it

Repeat step 1 on the same machine. Report before and after for every row, including the rows that got
worse. Undo a change that shows no gain.

## Already measured

SkyMux at commit `51c67d9`, 4 cores, Rust 1.97.0, Linux, December 2026. Mostly one or two runs each,
so treat small gaps as noise. Measure again before you rely on a row.

| Change | Before | After |
|---|---|---|
| `debug = "line-tables-only"`, dependencies `debug = false`: cold test build | 40 s, 3.3 GB | 28 s, 1.3 GB |
| Built test programs started together, not in turn | 10.3 s | 3.1 s |

From pull request 35, on the same Rust version and core count, after an edit to the relay's
`carrier.rs`:

| Change | Before | After |
|---|---|---|
| Check after an edit: `gate.sh --fast`, with no release build | 40 to 44 s | 10 s |
| Optimized rebuild: `--profile quick-release` in place of `--release` | 31.6 s | 14 to 16 s |

Starting test programs together first exposed tests that raced for ports: 3 of 12 runs failed. With
the ports fixed (pull request 16), 20 of 20 passed. If failures return, use the `writing-tests` skill.

For 0.8.0, on the same Rust version and core count:

| Change | Before | After |
|---|---|---|
| All tests in the full gate: test programs together, and one test that waited 8 s twice in turn | 48 s | 13 s |
| Command-line program: `--profile dist` in place of `--release`, compressed | 8.9 MB | 5.5 MB |

`dist` optimizes for size except in the crates that move or rewrite traffic. Loopback downloads (9
alternating pairs) and Express pages (5 pairs) showed no speed difference. It builds in about three
minutes, so use it only for packages.

Tried and not worth it:

- `opt-level = 1` for dependencies: the cold build went from 28 s to 62 s and tests ran no faster.
- The mold linker: no faster than LLD, which Rust already uses on Linux.
- One combined test program for `skymux-client`: edit time stayed within the spread.
