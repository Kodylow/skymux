---
name: skymux-eval
description: >-
  Run and interpret SkyMux's locked GEO outside judge, full head-to-head
  satmux.py benchmark suite, C-FFI harness, and security gates.
---

# SkyMux Evaluation & Benchmark Discipline

## Locked Outside Judge (`eval/run_eval.py`)

- **Never modify `eval/run_eval.py`.** It is the locked 11-scenario (6 train / 5 held-out test) 600 ms GEO satellite judge used for apples-to-apples hillclimb tracking.
- Always run against a freshly built release binary (`cargo gc build --release --bin skymux`).

## Full Head-to-Head Benchmark Suite (`eval/run_head_to_head.py`)

- Runs **Direct GEO**, **Python `satmux.py`**, **SkyMux E2E-TLS**, and **SkyMux 1-RTT Zstd Edge** across all 9 workloads under the same 600 ms GEO simulator and loopback throughput harness:
  1. Cold Origin TTFB
  2. 12-Origin Cold Parallel Page Burst (with `:443` PEP burst resets)
  3. 96 KB HTML/Code Payload over 2.5 Mbps GEO
  4. Repeat Cacheable Asset (`Cache-Control: public, max-age=120`)
  5. Interactive Latency under Dual 1 MB Bulk Downloads
  6. Double Mid-Flight Carrier Blackhole (8 concurrent requests)
  7. Quad-Blackhole + Dual 1 MB Bulk Torture (12 concurrent requests)
  8. Parallel Loopback TLS Throughput (8 × 1.5 MB)
  9. Runtime Memory RSS (Client / Relay MiB)

## Single Verification Gate

Run `./scripts/gate.sh` to execute fmt, clippy (`-D warnings`), workspace unit + E2E tests, release build, C-FFI `gcc` harness, and `eval/security_check.py`.
