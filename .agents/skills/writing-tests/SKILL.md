---
name: writing-tests
description: >-
  Write, change or remove SkyMux tests. Use when adding a test, fixing a bug,
  or dealing with a test that is slow or fails only sometimes.
---

# Writing tests

A test earns its place by catching a fault a person would notice: a page that fails to load, a
connection that never recovers, an address that should have been blocked.

## Where to test

Test at the outermost boundary that shows the behavior:

- Bytes in and out of the SOCKS5, HTTP CONNECT and control listeners (`crates/skymux-client/tests`).
- A real relay on loopback (`crates/skymux-relay/tests`).
- Frames, addresses and parsing: unit tests beside the code, with expected values written out by hand.
- The C interface: `eval/test_ffi.c`.

For a bug, write the test first and watch it fail for the reason you expect. Then fix the bug.

## Always keep

Tests for website encryption, blocked destinations, authentication, billing, stream order, and
recovery after a carrier goes silent. Replace one only with a test that catches the same fault.

## Leave out

- Tests that read source text, repeat a constant or check wording in a document.
- Tests whose expected value comes from the code under test.
- A second case that can only fail together with the first.

## Tests that pass every time

- **Ports:** bind to port 0 and keep that listener. Picking a free port, closing it and binding again
  lets another program take it in between. When a separate process has to be told its port, use the
  shared test helper rather than a new one.
- **Time:** wait for the event, with a deadline that fails with a clear message. A fixed sleep is
  either too short or wasted. For timer logic, use Tokio's paused clock.
- **State:** use a temporary directory per test and shut down what you started, including on failure.
- **Proof:** run a new network test 20 times, with the other test programs running beside it.

A test that fails sometimes is a bug in the test or in SkyMux. Find out which. Never skip it, retry
it or lengthen a sleep to get a pass.
