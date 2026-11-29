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
import argparse
import asyncio
from dataclasses import dataclass
import hmac
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import ipaddress
import math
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
PUBLIC_READ_PATHS = {"/", "/index.html", "/health"}
RESTRICTED_DIAGNOSTIC_PATHS = {"/metrics", "/diagnostics/bundle"}
READ_PATHS = PUBLIC_READ_PATHS | {"/status"} | RESTRICTED_DIAGNOSTIC_PATHS


def _is_loopback_ip(host: str) -> bool:
    try:
        ip = ipaddress.ip_address(host.split("%", 1)[0])
    except ValueError:
        return False
    if ip.is_loopback:
        return True
    if isinstance(ip, ipaddress.IPv6Address) and ip.ipv4_mapped is not None:
        return ip.ipv4_mapped.is_loopback
    return False


def _resolve_control_token() -> str | None:
    raw = os.environ.get("SKYMUX_CONTROL_TOKEN") or os.environ.get(
        "SKYMUX_CONTROL_AUTH_TOKEN", ""
    )
    tok = raw.strip()
    return tok or None


def _extract_auth_token(headers) -> str | None:
    auth = headers.get("Authorization")
    if auth:
        parts = auth.strip().split(None, 1)
        if len(parts) == 2 and parts[0].lower() == "bearer" and parts[1].strip():
            return parts[1].strip()
    alt = headers.get("X-SkyMux-Token")
    if alt and alt.strip():
        return alt.strip()
    return None


@dataclass(frozen=True)
class RunConfig:
    binary: Path = BIN
    preview_host: str = "0.0.0.0"
    preview_port: int = 5000
    relay_port: int = 8444
    socks_port: int = 1080
    http_port: int = 8080
    control_port: int = 19840
    accel_port: int = 0
    sim_port: int = 0
    state_dir: Path = ROOT / ".cache"
    startup_timeout: float = 20.0
    poll_interval: float = 1.0
    shutdown_timeout: float = 5.0
    allow_loopback: bool = False


class PreviewServer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(
        self,
        server_address,
        handler_class,
        control_port=19840,
        is_deployment=None,
        control_auth_token=None,
    ):
        self.control_port = control_port
        self.is_deployment = (
            os.environ.get("REPLIT_DEPLOYMENT") == "1"
            if is_deployment is None
            else bool(is_deployment)
        )
        self.control_auth_token = (
            _resolve_control_token()
            if control_auth_token is None
            else (control_auth_token.strip() or None)
        )
        super().__init__(server_address, handler_class)


class Preview(BaseHTTPRequestHandler):
    control_port = 19840

    def do_GET(self):
        self.forward()

    def do_POST(self):
        self.forward()

    def do_CONNECT(self):
        self.send_error(403, "Only dashboard endpoints are exposed in Preview")

    def _send_unauthorized(self):
        body = b"Authentication required for telemetry endpoints\n"
        self.send_response(401)
        self.send_header("WWW-Authenticate", 'Bearer realm="skymux-preview"')
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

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
        if target.netloc or target.scheme or not target.path.startswith("/"):
            self.send_error(403, "Only dashboard endpoints are exposed in Preview")
            return

        is_deployment = getattr(self.server, "is_deployment", False)
        expected_token = getattr(self.server, "control_auth_token", None)
        submitted_token = _extract_auth_token(self.headers)
        bearer_ok = bool(
            expected_token
            and submitted_token
            and hmac.compare_digest(submitted_token, expected_token)
        )

        probe = (
            self.command == "POST"
            and target.path == "/diagnostics/probe"
            and target.query in ("", "rounds=3")
        )
        is_public_read = (
            self.command == "GET"
            and target.path in PUBLIC_READ_PATHS
            and not target.query
        )
        is_status_read = (
            self.command == "GET"
            and target.path == "/status"
            and not target.query
        )
        is_restricted_diag = (
            self.command == "GET"
            and target.path in RESTRICTED_DIAGNOSTIC_PATHS
            and not target.query
        )

        if not (is_public_read or is_status_read or is_restricted_diag or probe):
            self.send_error(403, "Only dashboard endpoints are exposed in Preview")
            return

        if not is_public_read:
            if is_deployment:
                self.send_error(403, "Only landing and health endpoints are exposed in deployment")
                return
            if expected_token:
                if not bearer_ok:
                    self._send_unauthorized()
                    return
            elif is_restricted_diag and not _is_loopback_ip(self.client_address[0]):
                self.send_error(403, "Diagnostics restricted to loopback or authenticated callers")
                return

        # Always use the built-in fixed public diagnostic destination.
        path = "/diagnostics/probe?rounds=3" if probe else target.path
        control_port = getattr(self.server, "control_port", self.control_port)
        upstream_token = submitted_token or expected_token
        upstream_headers = (
            {"Authorization": f"Bearer {upstream_token}"} if upstream_token else {}
        )
        connection = http.client.HTTPConnection(
            "127.0.0.1", control_port, timeout=60
        )
        try:
            connection.request(self.command, path, headers=upstream_headers)
            response = connection.getresponse()
            body = response.read()
            self.send_response(response.status)
            content_type = response.getheader("Content-Type")
            if content_type is not None:
                self.send_header("Content-Type", content_type)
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


def ensure_port_available(host, port, name):
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            sock.bind((host, port))
            sock.listen(1)
        except OSError as exc:
            raise RuntimeError(
                f"Port {port} for {name} ({host}) is already in use"
            ) from exc


def wait_port(port, process, timeout=20.0, stop=None):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if stop is not None and stop.is_set():
            return False
        if process.poll() is not None:
            raise RuntimeError(f"SkyMux exited with code {process.returncode}")
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                if process.poll() is not None:
                    raise RuntimeError(
                        f"SkyMux exited with code {process.returncode}"
                    )
                return True
        except OSError:
            if stop is not None:
                if stop.wait(0.05):
                    return False
            else:
                time.sleep(0.05)
    raise RuntimeError(f"SkyMux did not open port {port}")


def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def _allocate_distinct_ports(count, exclude=()):
    excluded = set(exclude)
    sockets = []
    ports = []
    try:
        while len(ports) < count:
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
            if port in excluded or port in ports:
                sock.close()
                continue
            ports.append(port)
            sockets.append(sock)
    finally:
        for sock in sockets:
            sock.close()
    return ports


def _resolve_geo_ports(config):
    ensure_port_available(config.preview_host, config.preview_port, "preview")
    seen_ports = {config.preview_port}
    named_internal = [
        ("relay", config.relay_port),
        ("sim", config.sim_port),
        ("socks", config.socks_port),
        ("http", config.http_port),
        ("accel", config.accel_port),
        ("control", config.control_port),
    ]
    resolved = {}
    need_ephemeral = []
    for name, port in named_internal:
        if port:
            if port in seen_ports:
                raise RuntimeError(f"Duplicate port {port} configured for {name}")
            seen_ports.add(port)
            ensure_port_available("127.0.0.1", port, name)
            resolved[name] = port
        else:
            need_ephemeral.append(name)
    if need_ephemeral:
        allocated = _allocate_distinct_ports(len(need_ephemeral), exclude=seen_ports)
        for name, port in zip(need_ephemeral, allocated):
            resolved[name] = port
    return resolved


def _parse_port(value, source):
    if isinstance(value, str):
        stripped = value.strip()
        if not stripped:
            raise ValueError(
                f"Invalid {source} value {value!r}: expected an integer between 1 and 65535."
            )
        try:
            port = int(stripped)
        except ValueError as exc:
            raise ValueError(
                f"Invalid {source} value {value!r}: expected an integer between 1 and 65535."
            ) from exc
    else:
        port = value
    if port < 1 or port > 65535:
        raise ValueError(
            f"Invalid {source} value {value!r}: expected an integer between 1 and 65535."
        )
    return port


def _validate_port(parser, flag, value, *, allow_ephemeral=False):
    min_port = 0 if allow_ephemeral else 1
    if not (min_port <= value <= 65535):
        parser.error(
            f"{flag} must be between {min_port} and 65535 (got {value})"
        )


def _validate_positive_finite(parser, flag, value):
    if not (math.isfinite(value) and value > 0):
        parser.error(
            f"{flag} must be a positive finite number (got {value})"
        )


def resolve_port_env(env=None):
    if env is None:
        env = os.environ
    raw = env.get("PORT")
    if raw is None:
        return 5000
    return _parse_port(raw, "PORT environment variable")


def parse_args(argv=None, mode=None):
    if mode is None:
        mode = resolve_mode()
    is_geo = mode == "geo-demo"
    parser = argparse.ArgumentParser(
        description="Supervise a local SkyMux mTLS relay/client and Preview gateway."
    )
    parser.add_argument("--bin", dest="binary", type=Path, default=BIN)
    parser.add_argument("--preview-host", default="0.0.0.0")
    parser.add_argument("--preview-port", type=int, default=None)
    parser.add_argument("--relay-port", type=int, default=0 if is_geo else 8444)
    parser.add_argument("--socks-port", type=int, default=0 if is_geo else 1080)
    parser.add_argument("--http-port", type=int, default=0 if is_geo else 8080)
    parser.add_argument("--control-port", type=int, default=0 if is_geo else 19840)
    parser.add_argument("--accel-port", type=int, default=0)
    parser.add_argument("--sim-port", type=int, default=0)
    parser.add_argument("--state-dir", type=Path, default=ROOT / ".cache")
    parser.add_argument("--startup-timeout", type=float, default=20.0)
    parser.add_argument("--poll-interval", type=float, default=1.0)
    parser.add_argument("--shutdown-timeout", type=float, default=5.0)
    parser.add_argument("--allow-loopback", action="store_true", default=False)
    args = parser.parse_args(argv)
    if args.preview_port is None:
        try:
            preview_port = resolve_port_env()
        except ValueError as exc:
            parser.error(str(exc))
    else:
        try:
            preview_port = _parse_port(args.preview_port, "--preview-port")
        except ValueError as exc:
            parser.error(str(exc))
    _validate_port(parser, "--relay-port", args.relay_port, allow_ephemeral=is_geo)
    _validate_port(parser, "--socks-port", args.socks_port, allow_ephemeral=is_geo)
    _validate_port(parser, "--http-port", args.http_port, allow_ephemeral=is_geo)
    _validate_port(parser, "--control-port", args.control_port, allow_ephemeral=is_geo)
    _validate_port(parser, "--accel-port", args.accel_port, allow_ephemeral=True)
    _validate_port(parser, "--sim-port", args.sim_port, allow_ephemeral=True)
    _validate_positive_finite(parser, "--startup-timeout", args.startup_timeout)
    _validate_positive_finite(parser, "--poll-interval", args.poll_interval)
    _validate_positive_finite(parser, "--shutdown-timeout", args.shutdown_timeout)
    return RunConfig(
        binary=args.binary,
        preview_host=args.preview_host,
        preview_port=preview_port,
        relay_port=args.relay_port,
        socks_port=args.socks_port,
        http_port=args.http_port,
        control_port=args.control_port,
        accel_port=args.accel_port,
        sim_port=args.sim_port,
        state_dir=args.state_dir,
        startup_timeout=args.startup_timeout,
        poll_interval=args.poll_interval,
        shutdown_timeout=args.shutdown_timeout,
        allow_loopback=args.allow_loopback,
    )


def resolve_mode():
    mode = os.environ.get("SKYMUX_MODE", "").strip().lower()
    if mode:
        return mode
    if os.environ.get("REPLIT_DEPLOYMENT") == "1" and os.environ.get("SKYMUX_AUTH_TOKEN"):
        return "relay-ws"
    return "demo"


def run_relay_ws(port, binary=BIN, host="0.0.0.0"):
    token = os.environ.get("SKYMUX_AUTH_TOKEN", "").strip()
    if not token:
        print(
            "SKYMUX_MODE=relay-ws requires SKYMUX_AUTH_TOKEN to be set in Replit Secrets.",
            file=sys.stderr,
            flush=True,
        )
        sys.exit(2)
    listen_addr = (
        f"[{host}]:{port}"
        if ":" in host and not host.startswith("[")
        else f"{host}:{port}"
    )
    args = [
        str(binary),
        "relay-ws",
        "--listen",
        listen_addr,
        "--auth-token",
        token,
    ]
    print(f"SkyMux WebSocket relay listening on {listen_addr}", flush=True)
    os.execv(str(binary), args)


def run_geo_demo(config=None, stop=None, binary=BIN):
    if config is None:
        config = RunConfig(
            relay_port=0,
            socks_port=0,
            http_port=0,
            control_port=0,
            accel_port=0,
            sim_port=0,
            binary=binary,
        )
    elif isinstance(config, int):
        config = RunConfig(
            preview_port=config,
            relay_port=0,
            socks_port=0,
            http_port=0,
            control_port=0,
            accel_port=0,
            sim_port=0,
            binary=binary,
        )
    if stop is None:
        stop = threading.Event()

    ports = _resolve_geo_ports(config)
    relay_port = ports["relay"]
    sim_port = ports["sim"]
    socks_port = ports["socks"]
    http_port = ports["http"]
    accel_port = ports["accel"]
    ctrl_port = ports["control"]

    eval_dir = str(ROOT / "eval")
    if eval_dir not in sys.path:
        sys.path.insert(0, eval_dir)
    from geo_sim import GeoLinkSimulator, LinkProfile
    from origin_fixtures import OriginCluster, generate_test_pki

    async def _run():
        processes = []
        bg_procs = set()
        config.state_dir.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="skymux-geo-", dir=config.state_dir) as td:
            cluster = None
            sim = None
            server = None
            thread = None
            try:
                if stop.is_set():
                    return
                pki = os.path.join(td, "pki")
                os.makedirs(pki, exist_ok=True)
                subprocess.run(
                    [str(config.binary), "keygen", "--out-dir", pki, "--san", "localhost", "--san", "127.0.0.1"],
                    check=True,
                    stdout=subprocess.DEVNULL,
                )
                if stop.is_set():
                    return
                ca_crt, srv_crt, srv_key = generate_test_pki(td)
                if stop.is_set():
                    return
                cluster = OriginCluster(srv_crt, srv_key)
                origin_ports = await cluster.start(count=4)
                sim = GeoLinkSimulator(
                    "127.0.0.1",
                    sim_port,
                    "127.0.0.1",
                    relay_port,
                    LinkProfile(one_way_ms=300.0, jitter_ms=20.0, bandwidth_mbps=3.0),
                )
                await sim.start()
                if stop.is_set():
                    return
                relay = subprocess.Popen([
                    str(config.binary), "relay", "--listen", f"127.0.0.1:{relay_port}",
                    "--ca-cert", f"{pki}/ca.crt",
                    "--cert", f"{pki}/relay.crt",
                    "--key", f"{pki}/relay.key",
                    "--allow-loopback",
                    "--edge-ca-cert", ca_crt,
                ])
                processes.append(relay)
                if not wait_port(relay_port, relay, timeout=config.startup_timeout, stop=stop):
                    return
                client = subprocess.Popen([
                    str(config.binary), "client", "--relay", f"127.0.0.1:{sim_port}",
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
                for client_port in (socks_port, http_port, accel_port, ctrl_port):
                    if not wait_port(client_port, client, timeout=config.startup_timeout, stop=stop):
                        return
                server = PreviewServer(
                    (config.preview_host, config.preview_port),
                    Preview,
                    control_port=ctrl_port,
                )
                thread = threading.Thread(
                    target=server.serve_forever,
                    kwargs={"poll_interval": 0.1},
                    daemon=True,
                )
                thread.start()
                print(
                    f"SkyMux Preview :{config.preview_port} — 600 ms GEO satellite simulator demo "
                    "(8 carriers, simulated blackholes + race recovery).",
                    flush=True,
                )

                async def _terminate_async_proc(proc):
                    if proc.returncode is not None:
                        return
                    try:
                        proc.terminate()
                    except ProcessLookupError:
                        return
                    try:
                        await asyncio.wait_for(proc.wait(), timeout=1.0)
                    except asyncio.TimeoutError:
                        try:
                            proc.kill()
                        except ProcessLookupError:
                            return
                        await proc.wait()

                async def curl_bg(url, proxy=None):
                    if stop.is_set():
                        return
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
                    bg_procs.add(proc)
                    try:
                        await proc.communicate()
                    except asyncio.CancelledError:
                        await _terminate_async_proc(proc)
                        raise
                    finally:
                        bg_procs.discard(proc)

                async def watch_stop_or_crash():
                    while not stop.is_set():
                        if not thread.is_alive() or any(p.poll() is not None for p in processes):
                            raise RuntimeError("A SkyMux service stopped unexpectedly")
                        await asyncio.sleep(0.05)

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
                    batch = asyncio.gather(t1, t2)
                    watcher = asyncio.create_task(watch_stop_or_crash())
                    done, pending = await asyncio.wait(
                        [batch, watcher],
                        return_when=asyncio.FIRST_COMPLETED,
                    )
                    for task in pending:
                        task.cancel()
                    await asyncio.gather(*pending, return_exceptions=True)
                    if watcher in done:
                        watcher.result()
                        break
                    if step % 6 == 0:
                        candidates = [c for c in sim._active_conns if not c["blackholed"] and c["alive"]]
                        if len(candidates) > 4:
                            candidates.sort(key=lambda c: c["bytes"], reverse=True)
                            candidates[0]["blackholed"] = True
                            sim.blackholed_count += 1
                    for _ in range(20):
                        if stop.is_set():
                            break
                        if not thread.is_alive() or any(p.poll() is not None for p in processes):
                            raise RuntimeError("A SkyMux service stopped unexpectedly")
                        await asyncio.sleep(0.1)
            finally:
                for proc in list(bg_procs):
                    if proc.returncode is None:
                        try:
                            proc.terminate()
                        except ProcessLookupError:
                            pass
                        try:
                            await asyncio.wait_for(proc.wait(), timeout=1.0)
                        except asyncio.TimeoutError:
                            try:
                                proc.kill()
                            except ProcessLookupError:
                                pass
                            await proc.wait()
                bg_procs.clear()
                if server is not None:
                    server.shutdown()
                    server.server_close()
                if thread is not None:
                    thread.join(timeout=2)
                for process in reversed(processes):
                    if process.poll() is None:
                        process.terminate()
                for process in processes:
                    try:
                        process.wait(timeout=config.shutdown_timeout)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()
                if sim is not None:
                    try:
                        await asyncio.wait_for(sim.stop(), timeout=config.shutdown_timeout)
                    except asyncio.TimeoutError:
                        pass
                if cluster is not None:
                    try:
                        await asyncio.wait_for(cluster.stop(), timeout=config.shutdown_timeout)
                    except asyncio.TimeoutError:
                        pass

    asyncio.run(_run())


def run(config=None, stop=None):
    if config is None:
        config = RunConfig()
    if stop is None:
        stop = threading.Event()
    ports = [
        ("127.0.0.1", config.relay_port, "relay"),
        ("127.0.0.1", config.socks_port, "socks"),
        ("127.0.0.1", config.http_port, "http"),
        ("127.0.0.1", config.control_port, "control"),
        (config.preview_host, config.preview_port, "preview"),
    ]
    seen_ports = set()
    for host, port, name in ports:
        if port in seen_ports:
            raise RuntimeError(f"Duplicate port {port} configured for {name}")
        seen_ports.add(port)
        ensure_port_available(host, port, name)
    processes = []
    # Fresh, private PKI per run; no credentials are printed or committed.
    config.state_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="skymux-pki-",
                                     dir=config.state_dir) as pki:
        server = None
        thread = None
        try:
            if stop.is_set():
                return
            subprocess.run([str(config.binary), "keygen", "--out-dir", pki,
                            "--san", "localhost", "--san", "127.0.0.1"],
                           check=True, stdout=subprocess.DEVNULL)
            if stop.is_set():
                return
            common = ["--ca-cert", f"{pki}/ca.crt"]
            relay_cmd = [
                str(config.binary), "relay",
                "--listen", f"127.0.0.1:{config.relay_port}",
                *common, "--cert", f"{pki}/relay.crt",
                "--key", f"{pki}/relay.key",
            ]
            if config.allow_loopback:
                relay_cmd.append("--allow-loopback")
            relay = subprocess.Popen(relay_cmd)
            processes.append(relay)
            if not wait_port(config.relay_port, relay,
                             timeout=config.startup_timeout, stop=stop):
                return
            client = subprocess.Popen([
                str(config.binary), "client",
                "--relay", f"127.0.0.1:{config.relay_port}",
                "--server-name", "localhost", *common,
                "--cert", f"{pki}/client.crt", "--key", f"{pki}/client.key",
                "--carriers", "4",
                "--socks-listen", f"127.0.0.1:{config.socks_port}",
                "--http-listen", f"127.0.0.1:{config.http_port}",
                "--control-listen", f"127.0.0.1:{config.control_port}",
            ])
            processes.append(client)
            for client_port in (
                config.socks_port,
                config.http_port,
                config.control_port,
            ):
                if not wait_port(client_port, client,
                                 timeout=config.startup_timeout, stop=stop):
                    return
            server = PreviewServer(
                (config.preview_host, config.preview_port),
                Preview,
                control_port=config.control_port,
            )
            thread = threading.Thread(
                target=server.serve_forever,
                kwargs={"poll_interval": 0.1},
                daemon=True,
            )
            thread.start()
            print(
                f"SkyMux Preview :{config.preview_port} — LOCAL demo, not a "
                "satellite link. Proxy ports remain loopback-only; Edge mode "
                "is disabled.",
                flush=True,
            )
            while not stop.wait(config.poll_interval):
                if not thread.is_alive() or any(
                    process.poll() is not None for process in processes
                ):
                    raise RuntimeError("A SkyMux service stopped unexpectedly")
        finally:
            if server is not None:
                server.shutdown()
                server.server_close()
            if thread is not None:
                thread.join(timeout=2)
            for process in reversed(processes):
                if process.poll() is None:
                    process.terminate()
            for process in processes:
                try:
                    process.wait(timeout=config.shutdown_timeout)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


def run_demo(port, stop):
    run(RunConfig(preview_port=port), stop=stop)


def _format_startup_error(exc: Exception) -> str:
    if isinstance(exc, subprocess.CalledProcessError):
        cmd = exc.cmd if isinstance(exc.cmd, (list, tuple)) else [str(exc.cmd)]
        cmd_parts = [str(part) for part in cmd]
        if "keygen" in cmd_parts:
            label = "SkyMux certificate generation (keygen)"
        elif cmd_parts and os.path.basename(cmd_parts[0]) == "openssl":
            label = "Origin certificate generation (openssl)"
        elif cmd_parts:
            label = f"Startup command ({os.path.basename(cmd_parts[0])})"
        else:
            label = "Startup command"
        if exc.returncode < 0:
            raw = f"{label} terminated by signal {-exc.returncode}"
        else:
            raw = f"{label} failed with exit code {exc.returncode}"
    elif isinstance(exc, OSError):
        detail = exc.strerror or str(exc) or exc.__class__.__name__
        if exc.filename and exc.filename2:
            raw = f"SkyMux startup failed: {detail}: {exc.filename} -> {exc.filename2}"
        elif exc.filename:
            raw = f"SkyMux startup failed: {detail}: {exc.filename}"
        else:
            raw = f"SkyMux startup failed: {detail}"
    else:
        raw = str(exc)
    return " ".join(raw.splitlines()).strip() or "SkyMux failed to start"


def main(argv=None):
    mode = resolve_mode()
    config = parse_args(argv, mode=mode)
    if not config.binary.exists():
        print(
            f"Missing SkyMux release binary at {config.binary}. Run `bash scripts/replit-start.sh` first.",
            file=sys.stderr,
            flush=True,
        )
        sys.exit(1)
    if not config.binary.is_file():
        print(
            f"SkyMux binary path is not a regular file: {config.binary}",
            file=sys.stderr,
            flush=True,
        )
        sys.exit(1)
    if not os.access(config.binary, os.X_OK):
        print(
            f"SkyMux binary is not executable: {config.binary}",
            file=sys.stderr,
            flush=True,
        )
        sys.exit(1)
    if mode == "relay-ws":
        try:
            run_relay_ws(
                config.preview_port,
                binary=config.binary,
                host=config.preview_host,
            )
        except OSError as exc:
            print(_format_startup_error(exc), file=sys.stderr, flush=True)
            sys.exit(1)
        return
    stop = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: stop.set())
    signal.signal(signal.SIGINT, lambda *_: stop.set())
    try:
        if mode == "geo-demo":
            run_geo_demo(config, stop=stop)
        elif mode == "demo":
            run(config, stop=stop)
        else:
            print(
                f"Unknown SKYMUX_MODE={mode!r}. Expected 'demo', 'geo-demo', or 'relay-ws'.",
                file=sys.stderr,
                flush=True,
            )
            sys.exit(2)
    except (RuntimeError, subprocess.CalledProcessError, OSError) as exc:
        print(_format_startup_error(exc), file=sys.stderr, flush=True)
        sys.exit(1)


if __name__ == "__main__":
    main()
