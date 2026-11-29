#!/usr/bin/env python3
"""
Outside Judge for SkyMux vs Direct GEO vs Python satmux.py.

Runs deterministic train and held-out test workloads over the GEO satellite
link simulator with genuine end-to-end TLS verification (`curl --cacert`).
Outputs per-case metrics and an aggregate Flight Quality Score (0-100).
"""
import argparse
import asyncio
import json
import os
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from typing import Any, Dict, List, Optional, Tuple

from geo_sim import GeoLinkSimulator, LinkProfile
from origin_fixtures import OriginCluster, generate_test_pki


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


async def wait_port(port: int, timeout: float = 10.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            r, w = await asyncio.open_connection("127.0.0.1", port)
            w.close()
            return True
        except Exception:
            await asyncio.sleep(0.05)
    return False


async def curl_fetch(
    url: str,
    ca_crt: str,
    proxy: Optional[str],
    timeout_s: float = 12.0,
    expected_min_bytes: int = 100,
) -> Dict[str, Any]:
    t0 = time.perf_counter()
    cmd = [
        "curl",
        "-sS",
        "--cacert", ca_crt,
        "--noproxy", "",
        "--max-time", f"{timeout_s:.1f}",
        "-o", "/dev/null",
        "-w", "%{http_code} %{time_starttransfer} %{time_total} %{size_download}",
    ]
    if proxy:
        cmd.extend(["--proxy", proxy])
    cmd.append(url)
    proc = await asyncio.create_subprocess_exec(
        *cmd, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE
    )
    out_b, err_b = await proc.communicate()
    wall = time.perf_counter() - t0
    parts = out_b.decode().strip().split()
    if proc.returncode != 0 or len(parts) != 4 or parts[0] == "000":
        return {
            "ok": False,
            "code": 0,
            "ttfb_ms": wall * 1000.0,
            "total_ms": wall * 1000.0,
            "bytes": 0,
            "err": err_b.decode().strip()[:160],
        }
    code = int(parts[0])
    ttfb_ms = float(parts[1]) * 1000.0
    total_ms = float(parts[2]) * 1000.0
    size = int(float(parts[3]))
    ok = (200 <= code < 300) and size >= expected_min_bytes
    return {
        "ok": ok,
        "code": code,
        "ttfb_ms": ttfb_ms,
        "total_ms": total_ms,
        "bytes": size,
        "err": "" if ok else f"code={code} size={size}",
    }


def pctl(vals: List[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
    return s[idx]


def score_case(case: Dict[str, Any], res: Dict[str, Any]) -> float:
    """
    Deterministic 0-100 Flight Quality Score per case:
      - Reliability: 45 pts (linear in success_rate, 0 fails = 45)
      - Interactive p95 latency: 35 pts (relative to physical RTT floor)
      - Burst wall efficiency: 20 pts (relative to ideal wall budget)
    """
    rtt_ms = case["profile"]["one_way_ms"] * 2.0
    succ = res["success_rate"]
    rel_pts = 45.0 * succ

    # Target p95: 2.05 * RTT is excellent (100% of pts), 5.0 * RTT or timeout is 0 pts
    p95 = res["interactive_p95_ms"]
    ideal_p95 = max(65.0, rtt_ms * 2.05)
    worst_p95 = max(900.0, rtt_ms * 5.0)
    if p95 <= ideal_p95:
        lat_pts = 35.0
    elif p95 >= worst_p95:
        lat_pts = 0.0
    else:
        lat_pts = 35.0 * (1.0 - (p95 - ideal_p95) / (worst_p95 - ideal_p95))

    # Wall time score against case budget
    wall_ms = res["wall_ms"]
    ideal_wall = case["ideal_wall_ms"]
    worst_wall = case["worst_wall_ms"]
    if wall_ms <= ideal_wall:
        wall_pts = 20.0
    elif wall_ms >= worst_wall:
        wall_pts = 0.0
    else:
        wall_pts = 20.0 * (1.0 - (wall_ms - ideal_wall) / (worst_wall - ideal_wall))

    # Penalize latency/wall if requests failed
    return round(rel_pts + (lat_pts + wall_pts) * succ, 2)


# 6 TRAIN cases (readable during hillclimbing) + 5 HELD-OUT TEST performance cases
TRAIN_CASES = [
    {
        "id": "tr_burst_6_origins",
        "kind": "parallel",
        "paths": ["/api", "/html", "/repo", "/api", "/html", "/tiny"],
        "profile": {"one_way_ms": 300.0, "jitter_ms": 15.0, "bandwidth_mbps": 4.5, "pep_reset_threshold": 3, "pep_reset_prob": 0.45, "blackhole_at_secs": [], "seed": 101},
        "timeout_s": 10.0,
        "ideal_wall_ms": 1700.0,
        "worst_wall_ms": 9500.0,
    },
    {
        "id": "tr_interactive_under_bulk",
        "kind": "mixed_bulk",
        "bulk_paths": ["/bulk1m"],
        "interactive_paths": ["/tiny", "/api", "/tiny", "/api"],
        "stagger_s": 0.35,
        "profile": {"one_way_ms": 300.0, "jitter_ms": 15.0, "bandwidth_mbps": 2.5, "pep_reset_threshold": 2, "pep_reset_prob": 0.35, "blackhole_at_secs": [], "seed": 102},
        "timeout_s": 12.0,
        "ideal_wall_ms": 4000.0,
        "worst_wall_ms": 11500.0,
    },
    {
        "id": "tr_carrier_blackhole",
        "kind": "staggered",
        "paths": ["/api", "/html", "/api", "/tiny", "/html", "/api"],
        "stagger_s": 0.45,
        "profile": {"one_way_ms": 300.0, "jitter_ms": 15.0, "bandwidth_mbps": 4.5, "pep_reset_threshold": 0, "pep_reset_prob": 0.0, "blackhole_at_secs": [0.5, 1.4], "seed": 103},
        "timeout_s": 7.5,
        "ideal_wall_ms": 3500.0,
        "worst_wall_ms": 9500.0,
    },
    {
        "id": "tr_cold_single_ttfb",
        "kind": "sequential",
        "paths": ["/tiny", "/api", "/tiny"],
        "profile": {"one_way_ms": 300.0, "jitter_ms": 10.0, "bandwidth_mbps": 4.5, "pep_reset_threshold": 0, "pep_reset_prob": 0.0, "blackhole_at_secs": [], "seed": 104},
        "timeout_s": 10.0,
        "ideal_wall_ms": 3900.0,
        "worst_wall_ms": 9000.0,
    },
    {
        "id": "tr_high_concurrency_12",
        "kind": "parallel",
        "paths": ["/api", "/tiny", "/html", "/api", "/tiny", "/repo", "/api", "/tiny", "/html", "/api", "/tiny", "/api"],
        "profile": {"one_way_ms": 300.0, "jitter_ms": 20.0, "bandwidth_mbps": 4.5, "pep_reset_threshold": 4, "pep_reset_prob": 0.50, "blackhole_at_secs": [], "seed": 105},
        "timeout_s": 11.0,
        "ideal_wall_ms": 2200.0,
        "worst_wall_ms": 10500.0,
    },
    {
        "id": "tr_low_latency_control",
        "kind": "parallel",
        "paths": ["/api", "/html", "/repo", "/api", "/html", "/tiny"],
        "profile": {"one_way_ms": 15.0, "jitter_ms": 2.0, "bandwidth_mbps": 50.0, "pep_reset_threshold": 0, "pep_reset_prob": 0.0, "blackhole_at_secs": [], "seed": 106},
        "timeout_s": 6.0,
        "ideal_wall_ms": 150.0,
        "worst_wall_ms": 1500.0,
    },
]

TEST_CASES = [
    {
        "id": "te_burst_8_origins",
        "kind": "parallel",
        "paths": ["/tiny", "/api", "/html", "/repo", "/api", "/html", "/tiny", "/api"],
        "profile": {"one_way_ms": 320.0, "jitter_ms": 20.0, "bandwidth_mbps": 4.0, "pep_reset_threshold": 3, "pep_reset_prob": 0.45, "blackhole_at_secs": [], "seed": 201},
        "timeout_s": 11.0,
        "ideal_wall_ms": 2000.0,
        "worst_wall_ms": 10500.0,
    },
    {
        "id": "te_interactive_under_dual_bulk",
        "kind": "mixed_bulk",
        "bulk_paths": ["/bulk1m", "/asset"],
        "interactive_paths": ["/tiny", "/api", "/tiny", "/api", "/tiny", "/api"],
        "stagger_s": 0.30,
        "profile": {"one_way_ms": 310.0, "jitter_ms": 15.0, "bandwidth_mbps": 4.0, "pep_reset_threshold": 2, "pep_reset_prob": 0.40, "blackhole_at_secs": [], "seed": 202},
        "timeout_s": 13.0,
        "ideal_wall_ms": 3800.0,
        "worst_wall_ms": 12500.0,
    },
    {
        "id": "te_double_blackhole",
        "kind": "staggered",
        "paths": ["/api", "/tiny", "/html", "/api", "/tiny", "/api", "/html", "/tiny"],
        "stagger_s": 0.40,
        "profile": {"one_way_ms": 310.0, "jitter_ms": 15.0, "bandwidth_mbps": 4.5, "pep_reset_threshold": 0, "pep_reset_prob": 0.0, "blackhole_at_secs": [0.8, 2.2], "seed": 203},
        "timeout_s": 7.5,
        "ideal_wall_ms": 4200.0,
        "worst_wall_ms": 10500.0,
    },
    {
        "id": "te_sequential_navigation",
        "kind": "sequential",
        "paths": ["/html", "/api", "/tiny", "/html", "/api"],
        "profile": {"one_way_ms": 310.0, "jitter_ms": 15.0, "bandwidth_mbps": 4.5, "pep_reset_threshold": 0, "pep_reset_prob": 0.0, "blackhole_at_secs": [], "seed": 204},
        "timeout_s": 12.0,
        "ideal_wall_ms": 6500.0,
        "worst_wall_ms": 15000.0,
    },
    {
        "id": "te_jitter_constrained",
        "kind": "parallel",
        "paths": ["/api", "/html", "/api", "/repo", "/tiny", "/html"],
        "profile": {"one_way_ms": 310.0, "jitter_ms": 45.0, "bandwidth_mbps": 3.5, "pep_reset_threshold": 3, "pep_reset_prob": 0.40, "blackhole_at_secs": [], "seed": 205},
        "timeout_s": 11.0,
        "ideal_wall_ms": 2100.0,
        "worst_wall_ms": 10500.0,
    },
]


class SystemRunner:
    """Starts and stops the system under test (direct, satmux_py, skymux_rs)."""

    def __init__(self, system: str, skymux_bin: Optional[str], tmpdir: str, profile: LinkProfile, origin_ports: List[int]):
        self.system = system
        self.skymux_bin = skymux_bin
        self.tmpdir = tmpdir
        self.profile = profile
        self.origin_ports = origin_ports
        self.procs: List[subprocess.Popen] = []
        self.sims: List[GeoLinkSimulator] = []
        self.proxy_url: Optional[str] = None
        self.direct_port_map: Dict[int, int] = {}

    async def start(self):
        if self.system == "direct":
            # Each origin gets a GEO simulator (sharing one logical link profile)
            # For shared bandwidth + PEP state, run a single simulator per origin
            # with shared buckets
            base_sim = None
            for idx, oport in enumerate(self.origin_ports):
                p = LinkProfile(**{**self.profile.__dict__, "seed": self.profile.seed + idx})
                sim = GeoLinkSimulator("127.0.0.1", 0, "127.0.0.1", oport, p)
                if base_sim is None:
                    base_sim = sim
                else:
                    sim.up_bucket = base_sim.up_bucket
                    sim.down_bucket = base_sim.down_bucket
                    sim._recent_opens = base_sim._recent_opens
                lport = await sim.start()
                self.sims.append(sim)
                self.direct_port_map[oport] = lport
            self.proxy_url = None
            return

        relay_port = free_port()
        socks_port = free_port()
        http_port = free_port()
        sim = GeoLinkSimulator("127.0.0.1", 0, "127.0.0.1", relay_port, self.profile)
        sim_port = await sim.start()
        self.sims.append(sim)

        if self.system == "satmux_py":
            psk = os.urandom(32).hex()
            env = {**os.environ, "SATMUX_PSK": psk}
            srv = subprocess.Popen(
                ["python3", "/satmux/satmux.py", "server", "--host", "127.0.0.1", "--port", str(relay_port)],
                env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            self.procs.append(srv)
            assert await wait_port(relay_port, 8.0), "satmux.py server failed to start"
            cli = subprocess.Popen(
                [
                    "python3", "/satmux/satmux.py", "client",
                    "--host", "127.0.0.1", "--port", str(sim_port),
                    "--carriers", "12",
                    "--socks-port", str(socks_port),
                    "--http-port", str(http_port),
                    "--fast-port", str(free_port()),
                    "--gh-sock", os.path.join(self.tmpdir, f"gh-{socks_port}.sock"),
                ],
                env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            self.procs.append(cli)
            assert await wait_port(socks_port, 8.0), "satmux.py client failed to start"
            # Wait for carriers to warm across the simulated GEO RTT (2 RTTs for TCP+HMAC)
            warm_s = max(0.35, (self.profile.one_way_ms * 2.0 * 2.6) / 1000.0)
            await asyncio.sleep(warm_s)
            self.proxy_url = f"socks5h://127.0.0.1:{socks_port}"
            return

        if self.system == "skymux_rs":
            assert self.skymux_bin and os.path.exists(self.skymux_bin), f"Missing skymux binary: {self.skymux_bin}"
            pki_dir = os.path.join(self.tmpdir, f"pki-{relay_port}")
            os.makedirs(pki_dir, exist_ok=True)
            subprocess.run(
                [self.skymux_bin, "keygen", "--out-dir", pki_dir, "--san", "127.0.0.1", "--san", "localhost"],
                check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            srv = subprocess.Popen(
                [
                    self.skymux_bin, "relay",
                    "--listen", f"127.0.0.1:{relay_port}",
                    "--ca-cert", os.path.join(pki_dir, "ca.crt"),
                    "--cert", os.path.join(pki_dir, "relay.crt"),
                    "--key", os.path.join(pki_dir, "relay.key"),
                    "--allow-loopback",
                ],
                stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
            )
            self.procs.append(srv)
            assert await wait_port(relay_port, 8.0), f"skymux relay failed to start: {srv.stderr.read().decode() if srv.poll() is not None else ''}"
            cli = subprocess.Popen(
                [
                    self.skymux_bin, "client",
                    "--relay", f"127.0.0.1:{sim_port}",
                    "--server-name", "localhost",
                    "--ca-cert", os.path.join(pki_dir, "ca.crt"),
                    "--cert", os.path.join(pki_dir, "client.crt"),
                    "--key", os.path.join(pki_dir, "client.key"),
                    "--socks-listen", f"127.0.0.1:{socks_port}",
                    "--http-listen", f"127.0.0.1:{http_port}",
                ],
                stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
            )
            self.procs.append(cli)
            assert await wait_port(socks_port, 8.0), f"skymux client failed to start: {cli.stderr.read().decode() if cli.poll() is not None else ''}"
            # Wait for mTLS carriers to warm across simulated GEO RTT (TCP + TLS 1.3 = 2 RTTs)
            warm_s = max(0.35, (self.profile.one_way_ms * 2.0 * 2.8) / 1000.0)
            await asyncio.sleep(warm_s)
            self.proxy_url = f"socks5h://127.0.0.1:{socks_port}"
            return

        raise ValueError(f"Unknown system: {self.system}")

    def target_url(self, origin_port: int, path: str) -> str:
        if self.system == "direct":
            return f"https://127.0.0.1:{self.direct_port_map[origin_port]}{path}"
        return f"https://127.0.0.1:{origin_port}{path}"

    async def stop(self):
        for p in self.procs:
            try:
                p.terminate()
            except Exception:
                pass
        for p in self.procs:
            try:
                p.wait(timeout=2.0)
            except Exception:
                try:
                    p.kill()
                except Exception:
                    pass
        for sim in self.sims:
            await sim.stop()


async def run_case(case: Dict[str, Any], system: str, skymux_bin: Optional[str], ca_crt: str, origin_ports: List[int], tmpdir: str) -> Dict[str, Any]:
    profile = LinkProfile(**case["profile"])
    runner = SystemRunner(system, skymux_bin, tmpdir, profile, origin_ports)
    await runner.start()
    try:
        t0 = time.perf_counter()
        interactive_results: List[Dict[str, Any]] = []
        bulk_results: List[Dict[str, Any]] = []

        if case["kind"] == "parallel":
            tasks = [
                curl_fetch(runner.target_url(origin_ports[i % len(origin_ports)], p), ca_crt, runner.proxy_url, case["timeout_s"])
                for i, p in enumerate(case["paths"])
            ]
            interactive_results = await asyncio.gather(*tasks)

        elif case["kind"] == "sequential":
            for i, p in enumerate(case["paths"]):
                r = await curl_fetch(runner.target_url(origin_ports[i % len(origin_ports)], p), ca_crt, runner.proxy_url, case["timeout_s"])
                interactive_results.append(r)

        elif case["kind"] == "staggered":
            tasks = []
            for i, p in enumerate(case["paths"]):
                async def delayed(idx: int, path: str):
                    if idx > 0:
                        await asyncio.sleep(idx * case["stagger_s"])
                    return await curl_fetch(runner.target_url(origin_ports[idx % len(origin_ports)], path), ca_crt, runner.proxy_url, case["timeout_s"])
                tasks.append(asyncio.create_task(delayed(i, p)))
            interactive_results = await asyncio.gather(*tasks)

        elif case["kind"] == "mixed_bulk":
            bulk_tasks = [
                asyncio.create_task(
                    curl_fetch(runner.target_url(origin_ports[i % len(origin_ports)], p), ca_crt, runner.proxy_url, case["timeout_s"], expected_min_bytes=100_000)
                )
                for i, p in enumerate(case["bulk_paths"])
            ]
            # Start interactive requests slightly after bulk downloads are in flight
            inter_tasks = []
            for i, p in enumerate(case["interactive_paths"]):
                async def delayed_i(idx: int, path: str):
                    await asyncio.sleep(0.25 + idx * case["stagger_s"])
                    return await curl_fetch(runner.target_url(origin_ports[(idx + 2) % len(origin_ports)], path), ca_crt, runner.proxy_url, case["timeout_s"])
                inter_tasks.append(asyncio.create_task(delayed_i(i, p)))
            bulk_results = await asyncio.gather(*bulk_tasks)
            interactive_results = await asyncio.gather(*inter_tasks)

        wall_ms = (time.perf_counter() - t0) * 1000.0
        all_results = interactive_results + bulk_results
        ok_count = sum(1 for r in all_results if r["ok"])
        succ_rate = ok_count / max(1, len(all_results))
        inter_totals = [r["total_ms"] for r in interactive_results]
        inter_ttfbs = [r["ttfb_ms"] for r in interactive_results]

        summary = {
            "id": case["id"],
            "success_rate": round(succ_rate, 4),
            "ok": ok_count,
            "total": len(all_results),
            "wall_ms": round(wall_ms, 1),
            "interactive_p50_ms": round(pctl(inter_totals, 50), 1),
            "interactive_p95_ms": round(pctl(inter_totals, 95), 1),
            "interactive_avg_ttfb_ms": round(statistics.mean(inter_ttfbs), 1) if inter_ttfbs else 0.0,
            "errors": [r["err"] for r in all_results if not r["ok"]][:3],
        }
        summary["score"] = score_case(case, summary)
        return summary
    finally:
        await runner.stop()


async def run_suite(system: str, split: str, skymux_bin: Optional[str], out_path: Optional[str]):
    with tempfile.TemporaryDirectory(prefix="skymux-eval-") as td:
        ca_crt, srv_crt, srv_key = generate_test_pki(td)
        cluster = OriginCluster(srv_crt, srv_key)
        origin_ports = await cluster.start(count=8)
        try:
            cases = []
            if split in ("train", "all"):
                cases.extend([(c, "train") for c in TRAIN_CASES])
            if split in ("test", "all"):
                cases.extend([(c, "test") for c in TEST_CASES])

            train_res = []
            test_res = []
            for case, sp in cases:
                r = await run_case(case, system, skymux_bin, ca_crt, origin_ports, td)
                if sp == "train":
                    train_res.append(r)
                else:
                    test_res.append(r)
                print(
                    f"  [{sp:5s}] {r['id']:<30s} score={r['score']:6.2f}  "
                    f"ok={r['ok']}/{r['total']}  p50={r['interactive_p50_ms']:6.0f}ms  "
                    f"p95={r['interactive_p95_ms']:6.0f}ms  wall={r['wall_ms']:6.0f}ms",
                    flush=True,
                )

            train_score = round(statistics.mean([r["score"] for r in train_res]), 2) if train_res else None
            test_score = round(statistics.mean([r["score"] for r in test_res]), 2) if test_res else None
            report = {
                "system": system,
                "split": split,
                "train_score": train_score,
                "test_score": test_score,
                "train": train_res,
                "test": test_res,
            }
            print(f"\n==> {system} SUMMARY: train={train_score}  test={test_score}\n", flush=True)
            if out_path:
                os.makedirs(os.path.dirname(out_path), exist_ok=True)
                with open(out_path, "w") as f:
                    json.dump(report, f, indent=2)
            return report
        finally:
            await cluster.stop()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--system", choices=["direct", "satmux_py", "skymux_rs"], required=True)
    ap.add_argument("--split", choices=["train", "test", "all"], default="all")
    ap.add_argument("--skymux-bin", default="/skymux/target/release/skymux")
    ap.add_argument("--out", default=None)
    args = ap.parse_args()
    asyncio.run(run_suite(args.system, args.split, args.skymux_bin, args.out))


if __name__ == "__main__":
    main()
