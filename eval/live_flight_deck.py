#!/usr/bin/env python3
"""
Runs a live SkyMux v0.2.0 Flight Deck demo over the 600 ms GEO satellite simulator:
  - 12-carrier mTLS 1.3 pool through GeoLinkSimulator (600 ms RTT, 2.5 Mbps cabin pipe)
  - Embedded Rust Flight Deck Web UI listening on 0.0.0.0:19840
  - Continuous background traffic mix: E2E-TLS SOCKS5 requests, 1-RTT Zstd Edge requests,
    and a periodic carrier blackhole every ~18 seconds so you can watch live race wins,
    watchdog evictions, and automatic carrier replacement in real time.
"""
import asyncio
import os
import shutil
import signal
import socket
import subprocess
import tempfile
import time

from geo_sim import GeoLinkSimulator, LinkProfile
from origin_fixtures import OriginCluster, generate_test_pki

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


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


async def curl_bg(url: str, ca_crt: str, proxy: str | None = None):
    cmd = ["curl", "-sS", "-o", "/dev/null", "--max-time", "8"]
    if url.startswith("https://"):
        cmd += ["--cacert", ca_crt]
    if proxy:
        cmd += ["--proxy", proxy]
    cmd.append(url)
    proc = await asyncio.create_subprocess_exec(*cmd, stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.DEVNULL)
    await proc.communicate()


async def main():
    bin_path = os.path.join(REPO_ROOT, "target", "release", "skymux")
    td = tempfile.mkdtemp(prefix="skymux-live-")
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

    geo_cfg = LinkProfile(one_way_ms=300.0, jitter_ms=20.0, bandwidth_mbps=3.0)
    sim = GeoLinkSimulator("127.0.0.1", sim_port, "127.0.0.1", relay_port, geo_cfg)
    await sim.start()

    relay = subprocess.Popen([
        bin_path, "relay",
        "--listen", f"127.0.0.1:{relay_port}",
        "--ca-cert", os.path.join(pki_dir, "ca.crt"),
        "--cert", os.path.join(pki_dir, "relay.crt"),
        "--key", os.path.join(pki_dir, "relay.key"),
        "--allow-loopback",
        "--edge-ca-cert", ca_crt,
    ], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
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
        "--control-listen", "0.0.0.0:19840",
    ], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    assert await wait_port(19840)
    print("FLIGHT_DECK_READY on 0.0.0.0:19840", flush=True)

    stop_ev = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGINT, signal.SIGTERM):
        loop.add_signal_handler(sig, stop_ev.set)

    step = 0
    try:
        await asyncio.sleep(2.0)
        while not stop_ev.is_set():
            step += 1
            oport = origin_ports[step % len(origin_ports)]
            # Fire real E2E-TLS SOCKS5 request + 1-RTT Zstd Edge request in parallel
            t1 = asyncio.create_task(curl_bg(f"https://127.0.0.1:{oport}/api", ca_crt, proxy=f"socks5h://127.0.0.1:{socks_port}"))
            path = "/repo" if step % 3 == 0 else "/html"
            t2 = asyncio.create_task(curl_bg(f"http://127.0.0.1:{accel_port}/fetch?url=https://127.0.0.1:{oport}{path}", ca_crt))
            await asyncio.gather(t1, t2)

            # Periodically blackhole 1 carrier so the live UI shows watchdog eviction + auto-recovery!
            if step % 6 == 0:
                candidates = [c for c in sim._active_conns if not c["blackholed"] and c["alive"]]
                if len(candidates) > 6:
                    candidates.sort(key=lambda c: c["bytes"], reverse=True)
                    candidates[0]["blackholed"] = True
                    sim.blackholed_count += 1
            await asyncio.sleep(2.0)
    finally:
        client.terminate()
        relay.terminate()
        await sim.stop()
        await cluster.stop()
        shutil.rmtree(td, ignore_errors=True)


if __name__ == "__main__":
    asyncio.run(main())
