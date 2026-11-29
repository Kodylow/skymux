#!/usr/bin/env python3
"""Run SkyMux in Replit out of the box.

Modes (selected via SKYMUX_MODE):
  - demo (default): local mTLS 1.3 relay + client + allowlisted Flight Deck
    preview on 0.0.0.0:$PORT (default 5000).
  - geo-demo: 600 ms GEO satellite simulator (eval/geo_sim.py) with live
    carrier blackholes and hedged race failovers behind the same allowlisted
    Flight Deck preview.
  - relay-ws: production WebSocket relay (`skymux relay-ws`) on 0.0.0.0:$PORT
    using SKYMUX_AUTH_TOKEN from Replit Secrets (also auto-selected when
    REPLIT_DEPLOYMENT=1 and SKYMUX_AUTH_TOKEN is set).

In demo modes, the public preview forwards only known dashboard endpoints.
Custom diagnostic targets, proxying, pairing, and arbitrary URLs are not exposed.
"""
import asyncio
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/release/skymux"
READ_PATHS = {"/", "/index.html", "/health", "/status", "/metrics",
              "/diagnostics/bundle"}


class Preview(BaseHTTPRequestHandler):
    control_port = 19840

    def do_GET(self):
        self.forward()

    def do_POST(self):
        self.forward()

    def forward(self):
        target = urlsplit(self.path)
        if (
            self.command == "GET"
            and target.path == "/favicon.ico"
            and not target.query
            and not target.netloc
            and not target.scheme
        ):
            self.send_response(204)
            self.send_header("Cache-Control", "public, max-age=86400")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        probe = (self.command == "POST"
                 and target.path == "/diagnostics/probe"
                 and target.query in ("", "rounds=3"))
        if target.netloc or target.scheme or not (
            probe or (self.command == "GET"
                      and target.path in READ_PATHS and not target.query)
        ):
            self.send_error(403, "Only dashboard endpoints are exposed in Preview")
            return
        # Always use the built-in fixed public diagnostic destination.
        path = "/diagnostics/probe?rounds=3" if probe else target.path
        connection = http.client.HTTPConnection(
            "127.0.0.1", self.control_port, timeout=60
        )
        try:
            connection.request(self.command, path)
            response = connection.getresponse()
            body = response.read()
            self.send_response(response.status)
            self.send_header("Content-Type", response.getheader("Content-Type"))
            self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        except (OSError, http.client.HTTPException):
            self.send_error(502, "SkyMux control service is unavailable")
        finally:
            connection.close()

    def log_message(self, *_args):
        pass  # Avoid logging every 500 ms telemetry poll.


def wait_port(port, process):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError(f"SkyMux exited with code {process.returncode}")
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"SkyMux did not open port {port}")


def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def resolve_mode():
    mode = os.environ.get("SKYMUX_MODE", "").strip().lower()
    if mode:
        return mode
    if os.environ.get("REPLIT_DEPLOYMENT") == "1" and os.environ.get("SKYMUX_AUTH_TOKEN"):
        return "relay-ws"
    return "demo"


def run_relay_ws(port):
    token = os.environ.get("SKYMUX_AUTH_TOKEN", "").strip()
    if not token:
        print(
            "SKYMUX_MODE=relay-ws requires SKYMUX_AUTH_TOKEN to be set in Replit Secrets.",
            file=sys.stderr,
            flush=True,
        )
        sys.exit(2)
    args = [
        str(BIN),
        "relay-ws",
        "--listen",
        f"0.0.0.0:{port}",
        "--auth-token",
        token,
    ]
    print(f"SkyMux WebSocket relay listening on 0.0.0.0:{port}", flush=True)
    os.execv(str(BIN), args)


def run_geo_demo(port, stop):
    sys.path.insert(0, str(ROOT / "eval"))
    from geo_sim import GeoLinkSimulator, LinkProfile
    from origin_fixtures import OriginCluster, generate_test_pki

    async def _run():
        processes = []
        state_dir = ROOT / ".cache"
        state_dir.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="skymux-geo-", dir=state_dir) as td:
            pki = os.path.join(td, "pki")
            subprocess.run(
                [str(BIN), "keygen", "--out-dir", pki, "--san", "localhost", "--san", "127.0.0.1"],
                check=True,
                stdout=subprocess.DEVNULL,
            )
            ca_crt, srv_crt, srv_key = generate_test_pki(td)
            cluster = OriginCluster(srv_crt, srv_key)
            origin_ports = await cluster.start(count=4)
            relay_port = free_port()
            sim_port = free_port()
            socks_port = free_port()
            http_port = free_port()
            accel_port = free_port()
            ctrl_port = Preview.control_port
            sim = GeoLinkSimulator(
                "127.0.0.1",
                sim_port,
                "127.0.0.1",
                relay_port,
                LinkProfile(one_way_ms=300.0, jitter_ms=20.0, bandwidth_mbps=3.0),
            )
            await sim.start()
            server = None
            try:
                relay = subprocess.Popen([
                    str(BIN), "relay", "--listen", f"127.0.0.1:{relay_port}",
                    "--ca-cert", f"{pki}/ca.crt",
                    "--cert", f"{pki}/relay.crt",
                    "--key", f"{pki}/relay.key",
                    "--allow-loopback",
                    "--edge-ca-cert", ca_crt,
                ])
                processes.append(relay)
                wait_port(relay_port, relay)
                client = subprocess.Popen([
                    str(BIN), "client", "--relay", f"127.0.0.1:{sim_port}",
                    "--server-name", "localhost",
                    "--ca-cert", f"{pki}/ca.crt",
                    "--cert", f"{pki}/client.crt",
                    "--key", f"{pki}/client.key",
                    "--carriers", "8",
                    "--socks-listen", f"127.0.0.1:{socks_port}",
                    "--http-listen", f"127.0.0.1:{http_port}",
                    "--accel-listen", f"127.0.0.1:{accel_port}",
                    "--control-listen", f"127.0.0.1:{ctrl_port}",
                ])
                processes.append(client)
                wait_port(ctrl_port, client)
                server = ThreadingHTTPServer(("0.0.0.0", port), Preview)
                thread = threading.Thread(target=server.serve_forever, daemon=True)
                thread.start()
                print(
                    f"SkyMux Preview :{port} — 600 ms GEO satellite simulator demo "
                    "(8 carriers, simulated blackholes + race recovery).",
                    flush=True,
                )

                async def curl_bg(url, proxy=None):
                    cmd = ["curl", "-sS", "-o", "/dev/null", "--max-time", "8"]
                    if url.startswith("https://"):
                        cmd += ["--cacert", ca_crt]
                    if proxy:
                        cmd += ["--noproxy", "", "--proxy", proxy]
                    cmd.append(url)
                    proc = await asyncio.create_subprocess_exec(
                        *cmd,
                        stdout=asyncio.subprocess.DEVNULL,
                        stderr=asyncio.subprocess.DEVNULL,
                    )
                    await proc.communicate()

                step = 0
                while not stop.is_set():
                    if not thread.is_alive() or any(p.poll() is not None for p in processes):
                        raise RuntimeError("A SkyMux service stopped unexpectedly")
                    step += 1
                    oport = origin_ports[step % len(origin_ports)]
                    t1 = asyncio.create_task(
                        curl_bg(f"https://127.0.0.1:{oport}/api", proxy=f"socks5h://127.0.0.1:{socks_port}")
                    )
                    edge_path = "/repo" if step % 3 == 0 else "/html"
                    t2 = asyncio.create_task(
                        curl_bg(f"http://127.0.0.1:{accel_port}/fetch?url=https://127.0.0.1:{oport}{edge_path}")
                    )
                    await asyncio.gather(t1, t2)
                    if step % 6 == 0:
                        candidates = [c for c in sim._active_conns if not c["blackholed"] and c["alive"]]
                        if len(candidates) > 4:
                            candidates.sort(key=lambda c: c["bytes"], reverse=True)
                            candidates[0]["blackholed"] = True
                            sim.blackholed_count += 1
                    for _ in range(20):
                        if stop.is_set():
                            break
                        await asyncio.sleep(0.1)
            finally:
                if server is not None:
                    server.shutdown()
                    server.server_close()
                for process in reversed(processes):
                    if process.poll() is None:
                        process.terminate()
                for process in processes:
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()
                await sim.stop()
                await cluster.stop()

    asyncio.run(_run())


def run_demo(port, stop):
    processes = []
    # Fresh, private PKI per run; no credentials are printed or committed.
    state_dir = ROOT / ".cache"
    state_dir.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="skymux-pki-", dir=state_dir) as pki:
        server = None
        try:
            subprocess.run([str(BIN), "keygen", "--out-dir", pki,
                            "--san", "localhost", "--san", "127.0.0.1"],
                           check=True, stdout=subprocess.DEVNULL)
            common = ["--ca-cert", f"{pki}/ca.crt"]
            relay = subprocess.Popen([
                str(BIN), "relay", "--listen", "127.0.0.1:8444",
                *common, "--cert", f"{pki}/relay.crt",
                "--key", f"{pki}/relay.key",
            ])
            processes.append(relay)
            wait_port(8444, relay)
            client = subprocess.Popen([
                str(BIN), "client", "--relay", "127.0.0.1:8444",
                "--server-name", "localhost", *common,
                "--cert", f"{pki}/client.crt", "--key", f"{pki}/client.key",
                "--carriers", "4", "--socks-listen", "127.0.0.1:1080",
                "--http-listen", "127.0.0.1:8080",
                "--control-listen", f"127.0.0.1:{Preview.control_port}",
            ])
            processes.append(client)
            wait_port(Preview.control_port, client)
            server = ThreadingHTTPServer(("0.0.0.0", port), Preview)
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            print(f"SkyMux Preview :{port} — LOCAL demo, not a satellite link. "
                  "Proxy ports remain loopback-only; Edge mode is disabled.",
                  flush=True)
            while not stop.wait(1):
                if not thread.is_alive() or any(
                    process.poll() is not None for process in processes
                ):
                    raise RuntimeError("A SkyMux service stopped unexpectedly")
        finally:
            if server is not None:
                server.shutdown()
                server.server_close()
            for process in reversed(processes):
                if process.poll() is None:
                    process.terminate()
            for process in processes:
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


def main():
    if not BIN.exists():
        print(
            f"Missing SkyMux release binary at {BIN}. Run `bash scripts/replit-start.sh` first.",
            file=sys.stderr,
            flush=True,
        )
        sys.exit(1)
    port = int(os.environ.get("PORT", "5000"))
    mode = resolve_mode()
    if mode == "relay-ws":
        run_relay_ws(port)
        return
    stop = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: stop.set())
    signal.signal(signal.SIGINT, lambda *_: stop.set())
    if mode == "geo-demo":
        run_geo_demo(port, stop)
    elif mode == "demo":
        run_demo(port, stop)
    else:
        print(
            f"Unknown SKYMUX_MODE={mode!r}. Expected 'demo', 'geo-demo', or 'relay-ws'.",
            file=sys.stderr,
            flush=True,
        )
        sys.exit(2)


if __name__ == "__main__":
    main()
