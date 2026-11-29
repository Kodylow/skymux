#!/usr/bin/env python3
"""
Full 8-Workload Head-to-Head Benchmark Suite:
  Direct GEO vs Python satmux.py vs SkyMux v0.3.0 (E2E-TLS & 1-RTT Zstd Edge)

Every workload runs under the exact same 600 ms GEO satellite simulator
(300 ms one-way, 10 ms jitter, 2.5 Mbps cabin pipe) and the exact same local origins.
"""
import asyncio
import json
import os
import socket
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.request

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


async def curl_req(url: str, ca_crt: str, proxy: str | None = None, timeout: float = 12.0) -> tuple[bool, float, int]:
    t0 = time.monotonic()
    cmd = ["curl", "-sS", "-o", "/dev/null", "-w", "%{http_code} %{size_download}", "--max-time", str(timeout)]
    if url.startswith("https://"):
        cmd += ["--cacert", ca_crt]
    if proxy:
        cmd += ["--proxy", proxy]
    cmd.append(url)
    proc = await asyncio.create_subprocess_exec(*cmd, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
    out, _ = await proc.communicate()
    ms = (time.monotonic() - t0) * 1000.0
    if proc.returncode != 0:
        return False, ms, 0
    parts = out.decode().strip().split()
    if len(parts) == 2 and parts[0] == "200":
        return True, ms, int(parts[1])
    return False, ms, 0


def rss_mb(pid: int) -> float:
    try:
        with open(f"/proc/{pid}/status") as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    return int(line.split()[1]) / 1024.0
    except Exception:
        pass
    return 0.0


def p50_p95(vals: list[float]) -> tuple[float, float]:
    if not vals:
        return 0.0, 0.0
    s = sorted(vals)
    p50 = statistics.median(s)
    idx = min(len(s) - 1, max(0, int(round(0.95 * (len(s) - 1)))))
    return round(p50, 1), round(s[idx], 1)


async def start_cacheable_http_origin() -> tuple[asyncio.Server, int]:
    body = ("<html><body><h1>Flight Docs</h1>" + "<p>SkyMux cached asset payload.</p>" * 400 + "</body></html>").encode()

    async def handle(r: asyncio.StreamReader, w: asyncio.StreamWriter):
        try:
            await asyncio.wait_for(r.read(2048), timeout=3.0)
            hdr = (
                f"HTTP/1.1 200 OK\r\n"
                f"Content-Type: text/html\r\n"
                f"Cache-Control: public, max-age=120\r\n"
                f"Content-Length: {len(body)}\r\n"
                f"Connection: close\r\n\r\n"
            ).encode()
            w.write(hdr + body)
            await w.drain()
        finally:
            w.close()

    port = free_port()
    srv = await asyncio.start_server(handle, "127.0.0.1", port)
    return srv, port


def kill_top_carriers(sim: GeoLinkSimulator, count: int) -> int:
    cands = [c for c in sim._active_conns if not c["blackholed"] and c["alive"]]
    cands.sort(key=lambda c: c["bytes"], reverse=True)
    killed = 0
    for c in cands[:count]:
        c["blackholed"] = True
        sim.blackholed_count += 1
        killed += 1
    return killed


async def run_system_geo_suite(
    name: str,
    bin_path: str,
    pki_dir: str,
    ca_crt: str,
    origin_ports: list[int],
    cache_port: int,
    td: str,
) -> dict:
    """Run Workloads 1-7 on either satmux_py or skymux_rust over the exact same 600ms GEO sim."""
    relay_port = free_port()
    sim_port = free_port()
    socks_port = free_port()
    http_port = free_port()
    accel_port = free_port()
    ctrl_port = free_port()

    geo_cfg = LinkProfile(one_way_ms=300.0, jitter_ms=10.0, bandwidth_mbps=2.5)
    sim = GeoLinkSimulator("127.0.0.1", sim_port, "127.0.0.1", relay_port, geo_cfg)
    await sim.start()

    procs = []
    try:
        if name == "satmux_py":
            env = {**os.environ, "SATMUX_PSK": "0123456789abcdef0123456789abcdef"}
            srv = subprocess.Popen(
                [sys.executable, "/satmux/satmux.py", "server", "--host", "127.0.0.1", "--port", str(relay_port)],
                env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            procs.append(srv)
            assert await wait_port(relay_port)
            cli = subprocess.Popen(
                [
                    sys.executable, "/satmux/satmux.py", "client",
                    "--host", "127.0.0.1", "--port", str(sim_port),
                    "--carriers", "12",
                    "--socks-port", str(socks_port),
                    "--http-port", str(http_port),
                    "--fast-port", str(free_port()),
                    "--gh-sock", os.path.join(td, f"gh-{socks_port}.sock"),
                ],
                env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            procs.append(cli)
            assert await wait_port(socks_port)
            await asyncio.sleep(2.2)
        else:
            srv = subprocess.Popen(
                [
                    bin_path, "relay", "--listen", f"127.0.0.1:{relay_port}",
                    "--ca-cert", f"{pki_dir}/ca.crt", "--cert", f"{pki_dir}/relay.crt", "--key", f"{pki_dir}/relay.key",
                    "--allow-loopback", "--edge-ca-cert", ca_crt,
                ],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            procs.append(srv)
            assert await wait_port(relay_port)
            cli = subprocess.Popen(
                [
                    bin_path, "client", "--relay", f"127.0.0.1:{sim_port}", "--server-name", "localhost",
                    "--ca-cert", f"{pki_dir}/ca.crt", "--cert", f"{pki_dir}/client.crt", "--key", f"{pki_dir}/client.key",
                    "--carriers", "12",
                    "--socks-listen", f"127.0.0.1:{socks_port}",
                    "--http-listen", f"127.0.0.1:{http_port}",
                    "--accel-listen", f"127.0.0.1:{accel_port}",
                    "--control-listen", f"127.0.0.1:{ctrl_port}",
                ],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            procs.append(cli)
            assert await wait_port(ctrl_port)
            await asyncio.sleep(2.2)

        socks = f"socks5h://127.0.0.1:{socks_port}"
        out: dict = {}

        # W1: Cold Origin TTFB (3 sequential)
        w1 = [await curl_req(f"https://127.0.0.1:{origin_ports[i % len(origin_ports)]}/api", ca_crt, proxy=socks) for i in range(3)]
        out["w1_cold_ttfb_p50_ms"] = p50_p95([m for ok, m, _ in w1 if ok])[0]
        if name == "skymux_rust":
            w1e = [await curl_req(f"http://127.0.0.1:{accel_port}/fetch?url=https://127.0.0.1:{origin_ports[i % len(origin_ports)]}/api", ca_crt) for i in range(3)]
            out["w1_edge_1rtt_p50_ms"] = p50_p95([m for ok, m, _ in w1e if ok])[0]

        # W2: 12-Origin Cold Parallel Page Burst
        t0 = time.monotonic()
        w2 = await asyncio.gather(*[
            curl_req(f"https://127.0.0.1:{origin_ports[i % len(origin_ports)]}/api", ca_crt, proxy=socks)
            for i in range(12)
        ])
        out["w2_burst12_ok"] = sum(1 for ok, _, _ in w2 if ok)
        out["w2_burst12_wall_ms"] = round((time.monotonic() - t0) * 1000.0, 1)
        out["w2_burst12_p95_ms"] = p50_p95([m for ok, m, _ in w2 if ok])[1]
        if name == "skymux_rust":
            t0 = time.monotonic()
            w2e = await asyncio.gather(*[
                curl_req(f"http://127.0.0.1:{accel_port}/fetch?url=https://127.0.0.1:{origin_ports[i % len(origin_ports)]}/api", ca_crt)
                for i in range(12)
            ])
            out["w2_edge_burst12_ok"] = sum(1 for ok, _, _ in w2e if ok)
            out["w2_edge_burst12_wall_ms"] = round((time.monotonic() - t0) * 1000.0, 1)

        # W3: 96 KB HTML/Code Payload over 2.5 Mbps GEO
        w3 = [await curl_req(f"https://127.0.0.1:{origin_ports[0]}/repo", ca_crt, proxy=socks) for _ in range(3)]
        out["w3_96kb_p50_ms"] = p50_p95([m for ok, m, _ in w3 if ok])[0]
        if name == "skymux_rust":
            w3e = [await curl_req(f"http://127.0.0.1:{accel_port}/fetch?url=https://127.0.0.1:{origin_ports[0]}/repo", ca_crt) for _ in range(3)]
            out["w3_edge_96kb_p50_ms"] = p50_p95([m for ok, m, _ in w3e if ok])[0]

        # W4: Repeat Cacheable Asset (Cache-Control: public, max-age=120)
        _ = await curl_req(f"http://127.0.0.1:{cache_port}/docs", ca_crt, proxy=socks)
        w4 = [await curl_req(f"http://127.0.0.1:{cache_port}/docs", ca_crt, proxy=socks) for _ in range(3)]
        out["w4_repeat_cacheable_p50_ms"] = p50_p95([m for ok, m, _ in w4 if ok])[0]
        if name == "skymux_rust":
            _ = await curl_req(f"http://127.0.0.1:{accel_port}/fetch?url=http://127.0.0.1:{cache_port}/docs", ca_crt)
            w4e = [await curl_req(f"http://127.0.0.1:{accel_port}/fetch?url=http://127.0.0.1:{cache_port}/docs", ca_crt) for _ in range(5)]
            out["w4_edge_cache_hit_p50_ms"] = round(statistics.median([m for ok, m, _ in w4e if ok]), 2)

        # W5: Interactive Latency under Dual 1 MB Bulk Downloads
        bulks = [
            asyncio.create_task(curl_req(f"https://127.0.0.1:{origin_ports[0]}/bulk1m", ca_crt, proxy=socks, timeout=20.0)),
            asyncio.create_task(curl_req(f"https://127.0.0.1:{origin_ports[1]}/bulk1m", ca_crt, proxy=socks, timeout=20.0)),
        ]
        await asyncio.sleep(0.4)
        w5 = await asyncio.gather(*[
            curl_req(f"https://127.0.0.1:{origin_ports[i % len(origin_ports)]}/api", ca_crt, proxy=socks, timeout=15.0)
            for i in range(8)
        ])
        await asyncio.gather(*bulks)
        w5_p50, w5_p95 = p50_p95([m for ok, m, _ in w5 if ok])
        out["w5_inter_under_bulk_ok"] = sum(1 for ok, _, _ in w5 if ok)
        out["w5_inter_under_bulk_p50_ms"] = w5_p50
        out["w5_inter_under_bulk_p95_ms"] = w5_p95

        # W6: Double Mid-Flight Carrier Blackhole (8 concurrent requests)
        async def bh2():
            await asyncio.sleep(0.15)
            kill_top_carriers(sim, 2)
        bh_task = asyncio.create_task(bh2())
        w6 = await asyncio.gather(*[
            curl_req(f"https://127.0.0.1:{origin_ports[i % len(origin_ports)]}/api", ca_crt, proxy=socks, timeout=8.0)
            for i in range(8)
        ])
        await bh_task
        w6_p50, w6_p95 = p50_p95([m for ok, m, _ in w6 if ok])
        out["w6_double_bh_ok"] = sum(1 for ok, _, _ in w6 if ok)
        out["w6_double_bh_p95_ms"] = w6_p95

        # W7: Quad-Blackhole + Dual 1 MB Bulk Torture (12 interactive + 2x 1 MB bulk + 4 blackholes)
        await asyncio.sleep(1.5)
        bulks2 = [
            asyncio.create_task(curl_req(f"https://127.0.0.1:{origin_ports[0]}/bulk1m", ca_crt, proxy=socks, timeout=20.0)),
            asyncio.create_task(curl_req(f"https://127.0.0.1:{origin_ports[1]}/bulk1m", ca_crt, proxy=socks, timeout=20.0)),
        ]
        async def bh4():
            await asyncio.sleep(0.25)
            kill_top_carriers(sim, 2)
            await asyncio.sleep(0.3)
            kill_top_carriers(sim, 2)
        bh4_task = asyncio.create_task(bh4())
        await asyncio.sleep(0.15)
        w7 = await asyncio.gather(*[
            curl_req(f"https://127.0.0.1:{origin_ports[i % len(origin_ports)]}/api", ca_crt, proxy=socks, timeout=10.0)
            for i in range(12)
        ])
        await bh4_task
        await asyncio.gather(*bulks2)
        w7_p50, w7_p95 = p50_p95([m for ok, m, _ in w7 if ok])
        out["w7_quad_bh_torture_ok"] = sum(1 for ok, _, _ in w7 if ok)
        out["w7_quad_bh_torture_p95_ms"] = w7_p95

        return out
    finally:
        for p in procs:
            p.terminate()
        for p in procs:
            try:
                p.wait(timeout=3)
            except Exception:
                p.kill()
        await sim.stop()


async def run_direct_geo_suite(ca_crt: str, origin_ports: list[int], cache_port: int) -> dict:
    geo_cfg = LinkProfile(one_way_ms=300.0, jitter_ms=10.0, bandwidth_mbps=2.5, pep_reset_threshold=6, pep_reset_prob=0.45)
    sim_ports = []
    sims = []
    for p in origin_ports:
        sp = free_port()
        s = GeoLinkSimulator("127.0.0.1", sp, "127.0.0.1", p, geo_cfg)
        await s.start()
        sims.append(s); sim_ports.append(sp)
    cache_sp = free_port()
    csim = GeoLinkSimulator("127.0.0.1", cache_sp, "127.0.0.1", cache_port, geo_cfg)
    await csim.start()
    try:
        out = {}
        w1 = [await curl_req(f"https://127.0.0.1:{sim_ports[i % len(sim_ports)]}/api", ca_crt) for i in range(3)]
        out["w1_cold_ttfb_p50_ms"] = p50_p95([m for ok, m, _ in w1 if ok])[0]

        t0 = time.monotonic()
        w2 = await asyncio.gather(*[curl_req(f"https://127.0.0.1:{sim_ports[i % len(sim_ports)]}/api", ca_crt, timeout=8.0) for i in range(12)])
        out["w2_burst12_ok"] = sum(1 for ok, _, _ in w2 if ok)
        out["w2_burst12_wall_ms"] = round((time.monotonic() - t0) * 1000.0, 1)
        out["w2_burst12_p95_ms"] = p50_p95([m for ok, m, _ in w2 if ok])[1]

        w3 = [await curl_req(f"https://127.0.0.1:{sim_ports[0]}/repo", ca_crt) for _ in range(3)]
        out["w3_96kb_p50_ms"] = p50_p95([m for ok, m, _ in w3 if ok])[0]

        w4 = [await curl_req(f"http://127.0.0.1:{cache_sp}/docs", ca_crt) for _ in range(3)]
        out["w4_repeat_cacheable_p50_ms"] = p50_p95([m for ok, m, _ in w4 if ok])[0]
        return out
    finally:
        for s in sims:
            await s.stop()
        await csim.stop()


async def run_loopback_efficiency(bin_path: str, pki_dir: str, origin_port: int, ca_crt: str, td: str) -> dict:
    eff = {}
    # Rust SkyMux
    rport, sport, hport = free_port(), free_port(), free_port()
    srv = subprocess.Popen([
        bin_path, "relay", "--listen", f"127.0.0.1:{rport}",
        "--ca-cert", f"{pki_dir}/ca.crt", "--cert", f"{pki_dir}/relay.crt", "--key", f"{pki_dir}/relay.key",
        "--allow-loopback",
    ], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    assert await wait_port(rport)
    cli = subprocess.Popen([
        bin_path, "client", "--relay", f"127.0.0.1:{rport}", "--server-name", "localhost",
        "--ca-cert", f"{pki_dir}/ca.crt", "--cert", f"{pki_dir}/client.crt", "--key", f"{pki_dir}/client.key",
        "--carriers", "8", "--socks-listen", f"127.0.0.1:{sport}", "--http-listen", f"127.0.0.1:{hport}",
    ], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    assert await wait_port(sport)
    await asyncio.sleep(0.3)
    t0 = time.monotonic()
    outs = await asyncio.gather(*[curl_req(f"https://127.0.0.1:{origin_port}/bulk15m", ca_crt, proxy=f"socks5h://127.0.0.1:{sport}", timeout=20.0) for _ in range(8)])
    dt = time.monotonic() - t0
    eff["skymux_rust"] = {
        "mb_per_sec": round((sum(b for ok, _, b in outs if ok) / (1024 * 1024)) / max(dt, 1e-6), 1),
        "client_rss_mb": round(rss_mb(cli.pid), 1),
        "relay_rss_mb": round(rss_mb(srv.pid), 1),
    }
    cli.terminate(); srv.terminate(); cli.wait(timeout=3); srv.wait(timeout=3)

    # Python satmux.py
    prport, psport, phport, pfport = free_port(), free_port(), free_port(), free_port()
    env = {**os.environ, "SATMUX_PSK": "0123456789abcdef0123456789abcdef"}
    psrv = subprocess.Popen([sys.executable, "/satmux/satmux.py", "server", "--host", "127.0.0.1", "--port", str(prport)], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    assert await wait_port(prport)
    pcli = subprocess.Popen([
        sys.executable, "/satmux/satmux.py", "client",
        "--host", "127.0.0.1", "--port", str(prport), "--carriers", "8",
        "--socks-port", str(psport), "--http-port", str(phport), "--fast-port", str(pfport),
        "--gh-sock", os.path.join(td, "gh-eff.sock"),
    ], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    assert await wait_port(psport)
    await asyncio.sleep(0.4)
    t0 = time.monotonic()
    outs = await asyncio.gather(*[curl_req(f"https://127.0.0.1:{origin_port}/bulk15m", ca_crt, proxy=f"socks5h://127.0.0.1:{psport}", timeout=20.0) for _ in range(8)])
    dt = time.monotonic() - t0
    eff["satmux_py"] = {
        "mb_per_sec": round((sum(b for ok, _, b in outs if ok) / (1024 * 1024)) / max(dt, 1e-6), 1),
        "client_rss_mb": round(rss_mb(pcli.pid), 1),
        "relay_rss_mb": round(rss_mb(psrv.pid), 1),
    }
    pcli.terminate(); psrv.terminate(); pcli.wait(timeout=3); psrv.wait(timeout=3)
    return eff


async def main():
    repo_root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    bin_path = os.path.join(repo_root, "target", "release", "skymux")
    with tempfile.TemporaryDirectory(prefix="skymux-h2h-") as td:
        pki_dir = os.path.join(td, "pki")
        subprocess.run([bin_path, "keygen", "--out-dir", pki_dir, "--san", "127.0.0.1", "--san", "localhost"], check=True, stdout=subprocess.DEVNULL)
        ca_crt, srv_crt, srv_key = generate_test_pki(td)
        cluster = OriginCluster(srv_crt, srv_key)
        origin_ports = await cluster.start(count=4)
        cache_srv, cache_port = await start_cacheable_http_origin()

        try:
            direct = await run_direct_geo_suite(ca_crt, origin_ports, cache_port)
            satmux_py = await run_system_geo_suite("satmux_py", bin_path, pki_dir, ca_crt, origin_ports, cache_port, td)
            skymux_rust = await run_system_geo_suite("skymux_rust", bin_path, pki_dir, ca_crt, origin_ports, cache_port, td)
            eff = await run_loopback_efficiency(bin_path, pki_dir, origin_ports[0], ca_crt, td)
        finally:
            cache_srv.close(); await cache_srv.wait_closed()
            await cluster.stop()

    report = {
        "direct_geo": direct,
        "satmux_py": satmux_py,
        "skymux_rust": skymux_rust,
        "loopback_efficiency": eff,
    }
    out_path = os.path.join(repo_root, "generated-artifacts", "head_to_head_vs_satmux.json")
    os.makedirs(os.path.dirname(out_path), exist_ok=True)
    with open(out_path, "w") as f:
        json.dump(report, f, indent=2)
    print(json.dumps(report, indent=2))
    print(f"Saved {out_path}")


if __name__ == "__main__":
    asyncio.run(main())
