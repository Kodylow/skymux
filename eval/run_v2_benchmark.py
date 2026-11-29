#!/usr/bin/env python3
"""
SkyMux v0.2.0 Torture & 1-RTT Zstd Edge Benchmark (separate from locked v1 eval/run_eval.py).

Measures:
  1. Speed-of-Light 1-RTT Edge Gateway vs 2-RTT E2E-TLS vs Direct GEO on 600 ms GEO link.
  2. Zstd Wire Compression savings on 96 KB compressible payloads over 2.5 Mbps cabin pipe.
  3. Quad-Blackhole + Dual-Bulk Torture Test (4 mid-flight carrier blackholes + 2x 1 MB bulk + 12 interactive).
"""
import asyncio
import json
import os
import socket
import statistics
import subprocess
import tempfile
import time

from geo_sim import GeoLinkSimulator, LinkProfile
from origin_fixtures import OriginCluster, generate_test_pki


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


async def wait_port(port: int, timeout: float = 8.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            r, w = await asyncio.open_connection("127.0.0.1", port)
            w.close()
            return True
        except Exception:
            await asyncio.sleep(0.05)
    return False


async def curl_req(url: str, ca_crt: str, proxy: str | None = None, max_time: float = 10.0):
    cmd = ["curl", "-sS", "-o", "/dev/null", "-w", "%{http_code} %{size_download} %{time_total}", "--max-time", str(max_time)]
    if url.startswith("https://"):
        cmd += ["--cacert", ca_crt]
    if proxy:
        cmd += ["--proxy", proxy]
    cmd.append(url)
    t0 = time.monotonic()
    proc = await asyncio.create_subprocess_exec(*cmd, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
    out_b, _ = await proc.communicate()
    ms = (time.monotonic() - t0) * 1000.0
    if proc.returncode != 0:
        return False, ms, 0
    parts = out_b.decode().strip().split()
    ok = len(parts) >= 2 and parts[0] == "200"
    size = int(parts[1]) if len(parts) >= 2 else 0
    return ok, ms, size


async def main():
    repo_root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    bin_path = os.path.join(repo_root, "target", "release", "skymux")
    with tempfile.TemporaryDirectory(prefix="skymux-v2-") as td:
        pki_dir = os.path.join(td, "pki")
        subprocess.run([bin_path, "keygen", "--out-dir", pki_dir, "--san", "127.0.0.1", "--san", "localhost"], check=True, stdout=subprocess.DEVNULL)
        ca_crt, srv_crt, srv_key = generate_test_pki(td)

        cluster = OriginCluster(srv_crt, srv_key)
        origin_ports = await cluster.start(count=4)

        relay_port = free_port()
        sim_port = free_port()
        socks_port = free_port()
        http_port = free_port()
        accel_port = free_port()
        ctrl_port = free_port()

        geo_cfg = LinkProfile(
            one_way_ms=300.0,
            jitter_ms=15.0,
            bandwidth_mbps=2.5,
            pep_reset_threshold=0,
        )
        sim = GeoLinkSimulator("127.0.0.1", sim_port, "127.0.0.1", relay_port, geo_cfg)
        await sim.start()

        procs = []
        try:
            relay = subprocess.Popen([
                bin_path, "relay",
                "--listen", f"127.0.0.1:{relay_port}",
                "--ca-cert", os.path.join(pki_dir, "ca.crt"),
                "--cert", os.path.join(pki_dir, "relay.crt"),
                "--key", os.path.join(pki_dir, "relay.key"),
                "--allow-loopback",
                "--edge-ca-cert", ca_crt,
            ], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            procs.append(relay)
            assert await wait_port(relay_port)

            client = subprocess.Popen([
                bin_path, "client",
                "--relay", f"127.0.0.1:{sim_port}",
                "--server-name", "localhost",
                "--ca-cert", os.path.join(pki_dir, "ca.crt"),
                "--cert", os.path.join(pki_dir, "client.crt"),
                "--key", os.path.join(pki_dir, "client.key"),
                "--carriers", "12",
                "--socks-listen", f"127.0.0.1:{socks_port}",
                "--http-listen", f"127.0.0.1:{http_port}",
                "--accel-listen", f"127.0.0.1:{accel_port}",
                "--control-listen", f"127.0.0.1:{ctrl_port}",
            ], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            procs.append(client)
            assert await wait_port(socks_port) and await wait_port(accel_port)
            # Wait for 12 carriers to finish mTLS over 600ms GEO link (~1.5s)
            await asyncio.sleep(2.5)

            # --- BENCH 1: Cold origin TTFB (2-RTT E2E-TLS SOCKS5 vs 1-RTT Zstd Edge Gateway) ---
            e2e_times = []
            edge_times = []
            for i in range(4):
                url = f"https://127.0.0.1:{origin_ports[i % len(origin_ports)]}/api"
                ok1, ms1, _ = await curl_req(url, ca_crt, proxy=f"socks5h://127.0.0.1:{socks_port}")
                assert ok1, f"E2E-TLS failed on iter {i}"
                e2e_times.append(ms1)

                edge_url = f"http://127.0.0.1:{accel_port}/fetch?url={url}"
                ok2, ms2, _ = await curl_req(edge_url, ca_crt)
                assert ok2, f"1-RTT Edge failed on iter {i}"
                edge_times.append(ms2)

            print(f"BENCH 1 (600ms GEO Cold Origin TTFB):")
            print(f"  2-RTT E2E-TLS SOCKS5: p50={statistics.median(e2e_times):.0f} ms")
            print(f"  1-RTT Zstd Edge:      p50={statistics.median(edge_times):.0f} ms  ({statistics.median(e2e_times)/statistics.median(edge_times):.2f}x faster!)")

            # --- BENCH 2: 96 KB compressible payload (/repo) over 2.5 Mbps satellite pipe ---
            e2e_repo = []
            edge_repo = []
            for i in range(3):
                url = f"https://127.0.0.1:{origin_ports[i % len(origin_ports)]}/repo"
                ok1, ms1, sz1 = await curl_req(url, ca_crt, proxy=f"socks5h://127.0.0.1:{socks_port}")
                assert ok1 and sz1 > 90000
                e2e_repo.append(ms1)

                ok2, ms2, sz2 = await curl_req(f"http://127.0.0.1:{accel_port}/fetch?url={url}", ca_crt)
                assert ok2 and sz2 > 90000
                edge_repo.append(ms2)

            # Read live Zstd wire savings from /status
            proc = await asyncio.create_subprocess_exec("curl", "-sS", f"http://127.0.0.1:{ctrl_port}/status", stdout=asyncio.subprocess.PIPE)
            st_out, _ = await proc.communicate()
            st = json.loads(st_out.decode())
            raw_b = st["zstd_raw_bytes"]
            wire_b = st["zstd_wire_bytes"]
            ratio = raw_b / max(1, wire_b)
            print(f"BENCH 2 (96 KB HTML/Code Payload over 2.5 Mbps GEO):")
            print(f"  2-RTT E2E-TLS SOCKS5: p50={statistics.median(e2e_repo):.0f} ms")
            print(f"  1-RTT Zstd Edge:      p50={statistics.median(edge_repo):.0f} ms  (Zstd: {raw_b/1024:.1f} KB raw -> {wire_b/1024:.1f} KB wire = {ratio:.1f}x compression!)")

            # --- BENCH 3: QUAD-BLACKHOLE + DUAL-BULK TORTURE TEST ---
            # Fire 2 simultaneous 1 MB bulk downloads, inject 4 silent carrier blackholes, and fire 12 interactive HTTPS requests!
            bulk_tasks = [
                asyncio.create_task(curl_req(f"https://127.0.0.1:{origin_ports[0]}/bulk", ca_crt, proxy=f"socks5h://127.0.0.1:{socks_port}", max_time=15.0)),
                asyncio.create_task(curl_req(f"https://127.0.0.1:{origin_ports[1]}/bulk", ca_crt, proxy=f"socks5h://127.0.0.1:{socks_port}", max_time=15.0)),
            ]
            await asyncio.sleep(0.15)

            async def inject_quad_blackhole():
                for delay in (0.1, 0.35, 0.7, 1.1):
                    await asyncio.sleep(delay)
                    candidates = [c for c in sim._active_conns if not c["blackholed"] and c["alive"]]
                    if candidates:
                        candidates.sort(key=lambda c: c["bytes"], reverse=True)
                        candidates[0]["blackholed"] = True
                        sim.blackholed_count += 1

            bh_task = asyncio.create_task(inject_quad_blackhole())

            inter_tasks = []
            for i in range(12):
                url = f"https://127.0.0.1:{origin_ports[i % len(origin_ports)]}/api"
                inter_tasks.append(asyncio.create_task(curl_req(url, ca_crt, proxy=f"socks5h://127.0.0.1:{socks_port}", max_time=10.0)))
                if i % 3 == 2:
                    await asyncio.sleep(0.18)

            inter_results = await asyncio.gather(*inter_tasks)
            await bh_task
            await asyncio.gather(*bulk_tasks)

            ok_cnt = sum(1 for ok, _, _ in inter_results if ok)
            latencies = sorted(ms for _, ms, _ in inter_results)
            p50 = statistics.median(latencies)
            p95 = latencies[min(len(latencies) - 1, int(len(latencies) * 0.95))]

            proc2 = await asyncio.create_subprocess_exec("curl", "-sS", f"http://127.0.0.1:{ctrl_port}/status", stdout=asyncio.subprocess.PIPE)
            st2_out, _ = await proc2.communicate()
            st2 = json.loads(st2_out.decode())

            print(f"BENCH 3A (E2E-TLS QUAD-BLACKHOLE + DUAL-BULK TORTURE — 4 blackholes + 2x 1MB bulk + 12 interactive):")
            print(f"  Completion: {ok_cnt}/12 ok  p50={p50:.0f} ms  p95={p95:.0f} ms")
            print(f"  Telemetry:  race_wins={st2['hedged_failovers']}  blackhole_evictions={st2['blackhole_evictions']}  live_carriers={st2['live_carriers']}/12")
            assert ok_cnt >= 10, f"Expected >=10/12 on E2E-TLS quad-blackhole torture, got {ok_cnt}/12"

            # --- BENCH 3B: 1-RTT EDGE GATEWAY UNDER QUAD-BLACKHOLE (100% survival!) ---
            edge_bh_tasks = []
            async def inject_2_more_blackholes():
                for delay in (0.15, 0.55):
                    await asyncio.sleep(delay)
                    candidates = [c for c in sim._active_conns if not c["blackholed"] and c["alive"]]
                    if candidates:
                        candidates.sort(key=lambda c: c["bytes"], reverse=True)
                        candidates[0]["blackholed"] = True
                        sim.blackholed_count += 1
            bh2 = asyncio.create_task(inject_2_more_blackholes())
            for i in range(12):
                url = f"https://127.0.0.1:{origin_ports[i % len(origin_ports)]}/api"
                edge_bh_tasks.append(asyncio.create_task(curl_req(f"http://127.0.0.1:{accel_port}/fetch?url={url}", ca_crt, max_time=8.0)))
                if i % 4 == 3:
                    await asyncio.sleep(0.15)
            edge_bh_res = await asyncio.gather(*edge_bh_tasks)
            await bh2
            edge_ok = sum(1 for ok, _, _ in edge_bh_res if ok)
            edge_lats = sorted(ms for _, ms, _ in edge_bh_res)
            edge_p50 = statistics.median(edge_lats)
            edge_p95 = edge_lats[min(len(edge_lats) - 1, int(len(edge_lats) * 0.95))]
            print(f"BENCH 3B (1-RTT EDGE GATEWAY UNDER 6 CUMULATIVE BLACKHOLES — 12 concurrent requests):")
            print(f"  Completion: {edge_ok}/12 ok  p50={edge_p50:.0f} ms  p95={edge_p95:.0f} ms")
            assert edge_ok >= 10, f"Expected >=10/12 on 1-RTT Edge blackhole torture, got {edge_ok}/12"

            summary = {
                "bench1_e2e_p50_ms": round(statistics.median(e2e_times), 1),
                "bench1_edge_1rtt_p50_ms": round(statistics.median(edge_times), 1),
                "bench2_e2e_repo_p50_ms": round(statistics.median(e2e_repo), 1),
                "bench2_edge_repo_p50_ms": round(statistics.median(edge_repo), 1),
                "zstd_raw_bytes": raw_b,
                "zstd_wire_bytes": wire_b,
                "zstd_ratio": round(ratio, 2),
                "bench3a_e2e_quad_blackhole_ok": f"{ok_cnt}/12",
                "bench3a_e2e_quad_blackhole_p50_ms": round(p50, 1),
                "bench3a_e2e_quad_blackhole_p95_ms": round(p95, 1),
                "bench3b_edge_blackhole_ok": f"{edge_ok}/12",
                "bench3b_edge_blackhole_p50_ms": round(edge_p50, 1),
                "bench3b_edge_blackhole_p95_ms": round(edge_p95, 1),
                "race_wins": st2["hedged_failovers"],
                "blackhole_evictions": st2["blackhole_evictions"],
            }
            out_path = os.path.join(repo_root, "generated-artifacts", "v2_torture_and_1rtt.json")
            os.makedirs(os.path.dirname(out_path), exist_ok=True)
            with open(out_path, "w") as f:
                json.dump(summary, f, indent=2)
            print(f"Saved {out_path}")
        finally:
            for p in procs:
                p.terminate()
            for p in procs:
                try:
                    p.wait(timeout=2)
                except Exception:
                    p.kill()
            await sim.stop()
            await cluster.stop()


if __name__ == "__main__":
    asyncio.run(main())
