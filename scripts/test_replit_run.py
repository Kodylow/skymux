#!/usr/bin/env python3
"""Standard-library tests for scripts/replit-run.py.

Covers:
- Permitted dashboard routes and Cache-Control headers
- Rejected custom probe URLs, query parameters, methods, and proxy/pairing paths
- Child-process startup failures (keygen, relay, client, timeout)
- Signal shutdown (SIGTERM, SIGINT, signal during startup, SIGTERM-ignoring child)
- Occupied ports (relay, socks, http, control, preview)
- Temporary PKI creation and cleanup across all exit paths
- Mid-run failure of either child (relay or client)
- Strict 127.0.0.1 binding for relay, SOCKS5, HTTP CONNECT, and control ports
- GEO demo mode configurable ephemeral ports, strict 127.0.0.1 binding
  (relay, proxy, accelerator, simulator, origin cluster), and SIGTERM cleanup
- Rejection of non-loopback and proxy-style Preview forwarding
- End-to-end SOCKS5 and HTTP CONNECT traffic through the supervised mTLS pair
- No orphan processes or lingering listening sockets after failure or restart
- Mode resolution (SKYMUX_MODE, REPLIT_DEPLOYMENT auto-selection, unknown modes)
- WebSocket relay mode (relay-ws) auth token enforcement and execv flag passing
- Missing binary handling in main(), PORT env defaulting/override, and /favicon.ico 204 handling

All test listeners bind strictly to ephemeral loopback (127.0.0.1) ports.
"""
import contextlib
import http.server
import importlib.util
import io
import json
import os
from pathlib import Path
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import textwrap
import threading
import time
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "replit-run.py"
SKYMUX_BIN = ROOT / "target" / "release" / "skymux"


def allocate_ephemeral_ports(count):
    """Allocate `count` distinct ephemeral loopback ports."""
    sockets = []
    ports = []
    try:
        for _ in range(count):
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.bind(("127.0.0.1", 0))
            ports.append(sock.getsockname()[1])
            sockets.append(sock)
    finally:
        for sock in sockets:
            sock.close()
    return ports


def assert_port_free(test_case, port, timeout=3.0):
    """Verify no socket is actively listening on 127.0.0.1:<port>."""
    deadline = time.monotonic() + timeout
    last_err = None
    while time.monotonic() < deadline:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            try:
                sock.bind(("127.0.0.1", port))
                sock.listen(1)
                return
            except OSError as exc:
                last_err = exc
                time.sleep(0.05)
    test_case.fail(f"Port 127.0.0.1:{port} is still occupied: {last_err}")


def pid_exists(pid):
    """Return True if process `pid` still exists and is not a zombie."""
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    stat_path = Path(f"/proc/{pid}/stat")
    if stat_path.exists():
        try:
            content = stat_path.read_text(encoding="utf-8", errors="ignore")
            state = content.rsplit(")", 1)[1].strip().split()[0]
            if state == "Z":
                return False
        except (OSError, IndexError):
            return False
    return True


def find_child_processes(parent_pid):
    """Return list of (pid, cmdline_list) for direct children of `parent_pid`."""
    children = []
    proc_root = Path("/proc")
    if not proc_root.is_dir():
        return children
    for entry in proc_root.iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        try:
            stat_text = (entry / "stat").read_text(encoding="utf-8",
                                                   errors="ignore")
            after_comm = stat_text.rsplit(")", 1)[1].strip().split()
            state = after_comm[0]
            ppid = int(after_comm[1])
            if ppid == parent_pid and state != "Z":
                raw_cmd = (entry / "cmdline").read_bytes()
                args = [
                    part.decode("utf-8", errors="replace")
                    for part in raw_cmd.split(b"\x00")
                    if part
                ]
                children.append((pid, args))
        except (OSError, IndexError, ValueError):
            continue
    return children


def wait_for_ready(proc, preview_port, timeout=15.0):
    """Wait until the supervisor's Preview server accepts TCP connections."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            stdout, stderr = proc.communicate(timeout=5)
            raise AssertionError(
                f"Supervisor exited early (code {proc.returncode}).\n"
                f"stdout: {stdout}\nstderr: {stderr}"
            )
        try:
            with socket.create_connection(("127.0.0.1", preview_port),
                                          timeout=0.2):
                return
        except OSError:
            time.sleep(0.05)
    proc.terminate()
    stdout, stderr = proc.communicate(timeout=5)
    raise AssertionError(
        f"Supervisor did not open preview port {preview_port} in {timeout}s.\n"
        f"stdout: {stdout}\nstderr: {stderr}"
    )


def _decode_proc_net_addr(addr_hex, is_ipv6=False):
    ip_hex, port_hex = addr_hex.split(":", 1)
    port = int(port_hex, 16)
    if not is_ipv6:
        ip_bytes = struct.pack("=I", int(ip_hex, 16))
        ip = socket.inet_ntop(socket.AF_INET, ip_bytes)
    else:
        words = [
            struct.pack("=I", int(ip_hex[i:i + 8], 16))
            for i in range(0, 32, 8)
        ]
        ip = socket.inet_ntop(socket.AF_INET6, b"".join(words))
    return ip, port


def get_process_listening_sockets(pid):
    """Return sorted list of (ip, port) TCP LISTEN sockets owned by `pid`."""
    fd_dir = Path(f"/proc/{pid}/fd")
    if not fd_dir.is_dir():
        return []
    inodes = set()
    for entry in fd_dir.iterdir():
        try:
            target = os.readlink(entry)
        except OSError:
            continue
        if target.startswith("socket:[") and target.endswith("]"):
            inodes.add(target[8:-1])
    if not inodes:
        return []

    listeners = []
    for proc_file, is_ipv6 in (("/proc/net/tcp", False),
                               ("/proc/net/tcp6", True)):
        path = Path(proc_file)
        if not path.is_file():
            continue
        lines = path.read_text(encoding="utf-8", errors="ignore").splitlines()
        for line in lines[1:]:
            parts = line.split()
            if len(parts) < 10:
                continue
            # TCP_LISTEN is state 0A
            if parts[3] != "0A":
                continue
            if parts[9] in inodes:
                listeners.append(_decode_proc_net_addr(parts[1], is_ipv6))
    return sorted(set(listeners))


def _recv_exact(sock, count):
    buf = bytearray()
    while len(buf) < count:
        chunk = sock.recv(count - len(buf))
        if not chunk:
            raise EOFError(
                f"Unexpected EOF after {len(buf)} of {count} bytes"
            )
        buf.extend(chunk)
    return bytes(buf)


def parse_http_response(raw):
    header_blob, _, body = raw.partition(b"\r\n\r\n")
    lines = header_blob.decode("iso-8859-1").split("\r\n")
    status_code = int(lines[0].split(" ", 2)[1])
    headers = {}
    for line in lines[1:]:
        if ":" in line:
            k, v = line.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    return status_code, headers, body


def raw_http_request(port, method, target, timeout=5.0, extra_headers=None):
    """Send a raw HTTP/1.1 request and return (status_code, headers_dict, body)."""
    header_lines = [f"{method} {target} HTTP/1.1"]
    has_host = False
    if extra_headers:
        for k, v in extra_headers:
            if k.lower() == "host":
                has_host = True
            header_lines.append(f"{k}: {v}")
    if not has_host:
        header_lines.append(f"Host: 127.0.0.1:{port}")
    header_lines.append("Connection: close")
    req = ("\r\n".join(header_lines) + "\r\n\r\n").encode("ascii")
    with socket.create_connection(("127.0.0.1", port), timeout=timeout) as sock:
        sock.settimeout(timeout)
        sock.sendall(req)
        chunks = []
        while True:
            data = sock.recv(4096)
            if not data:
                break
            chunks.append(data)
    return parse_http_response(b"".join(chunks))


def socks5_http_get(socks_port, target_host, target_port, path, timeout=10.0):
    """Perform an HTTP GET over a local SOCKS5 proxy.

    Returns (reply_code, (status_code, headers, body) | None).
    """
    with socket.create_connection(("127.0.0.1", socks_port),
                                  timeout=timeout) as sock:
        sock.settimeout(timeout)
        # Greeting: SOCKS5, 1 method, NO AUTH (0x00)
        sock.sendall(b"\x05\x01\x00")
        greeting = _recv_exact(sock, 2)
        if greeting != b"\x05\x00":
            raise AssertionError(f"Unexpected SOCKS5 greeting: {greeting!r}")

        try:
            addr_bytes = socket.inet_aton(target_host)
            connect_req = (
                b"\x05\x01\x00\x01" + addr_bytes + struct.pack("!H", target_port)
            )
        except OSError:
            host_bytes = target_host.encode("ascii")
            connect_req = (
                b"\x05\x01\x00\x03"
                + bytes([len(host_bytes)])
                + host_bytes
                + struct.pack("!H", target_port)
            )
        sock.sendall(connect_req)

        reply_hdr = _recv_exact(sock, 4)
        if reply_hdr[0] != 0x05:
            raise AssertionError(f"Invalid SOCKS5 reply version: {reply_hdr!r}")
        rep = reply_hdr[1]
        atyp = reply_hdr[3]
        if atyp == 0x01:
            _recv_exact(sock, 4 + 2)
        elif atyp == 0x04:
            _recv_exact(sock, 16 + 2)
        elif atyp == 0x03:
            domain_len = _recv_exact(sock, 1)[0]
            _recv_exact(sock, domain_len + 2)
        else:
            raise AssertionError(f"Unexpected SOCKS5 ATYP: {atyp}")

        if rep != 0x00:
            return rep, None

        req = (
            f"GET {path} HTTP/1.1\r\n"
            f"Host: {target_host}:{target_port}\r\n"
            f"Connection: close\r\n"
            f"\r\n"
        ).encode("ascii")
        sock.sendall(req)
        chunks = []
        while True:
            data = sock.recv(4096)
            if not data:
                break
            chunks.append(data)
        raw = b"".join(chunks)
        if not raw:
            return 0, None
        return 0, parse_http_response(raw)


def http_connect_get(http_proxy_port, target_host, target_port, path,
                     timeout=10.0):
    """Perform an HTTP GET through a local HTTP CONNECT proxy tunnel.

    Returns (proxy_status_code, (origin_status, headers, body) | None).
    """
    with socket.create_connection(("127.0.0.1", http_proxy_port),
                                  timeout=timeout) as sock:
        sock.settimeout(timeout)
        connect_req = (
            f"CONNECT {target_host}:{target_port} HTTP/1.1\r\n"
            f"Host: {target_host}:{target_port}\r\n"
            f"\r\n"
        ).encode("ascii")
        sock.sendall(connect_req)

        buf = bytearray()
        while b"\r\n\r\n" not in buf:
            chunk = sock.recv(4096)
            if not chunk:
                break
            buf.extend(chunk)
        raw_head, sep, leftover = bytes(buf).partition(b"\r\n\r\n")
        if not sep:
            raise AssertionError(
                f"Incomplete HTTP CONNECT response: {bytes(buf)!r}"
            )
        status_line = raw_head.decode("iso-8859-1").split("\r\n", 1)[0]
        proxy_status = int(status_line.split(" ", 2)[1])
        if proxy_status != 200:
            return proxy_status, None

        origin_req = (
            f"GET {path} HTTP/1.1\r\n"
            f"Host: {target_host}:{target_port}\r\n"
            f"Connection: close\r\n"
            f"\r\n"
        ).encode("ascii")
        sock.sendall(origin_req)
        chunks = [leftover] if leftover else []
        while True:
            data = sock.recv(4096)
            if not data:
                break
            chunks.append(data)
        raw = b"".join(chunks)
        if not raw:
            return 200, None
        return 200, parse_http_response(raw)


class LoopbackTestOrigin:
    """Ephemeral 127.0.0.1 HTTP origin for end-to-end proxy verification."""

    def __init__(self):
        self.requests = []
        self._lock = threading.Lock()
        self._server = None
        self._thread = None
        self.port = None

    def __enter__(self):
        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                with parent._lock:
                    parent.requests.append((self.command, self.path))
                payload = json.dumps({
                    "origin": "skymux-loopback-test",
                    "path": self.path,
                }).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *_args):
                pass

        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0),
                                                       Handler)
        self._server.daemon_threads = True
        self.port = self._server.server_address[1]
        self._thread = threading.Thread(
            target=self._server.serve_forever,
            kwargs={"poll_interval": 0.05},
            daemon=True,
        )
        self._thread.start()
        return self

    def __exit__(self, *_exc):
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
        if self._thread is not None:
            self._thread.join(timeout=2)

    def snapshot_requests(self):
        with self._lock:
            return list(self.requests)


def build_supervisor_cmd(ports, state_dir, binary=SKYMUX_BIN,
                         startup_timeout=10.0, poll_interval=0.1,
                         shutdown_timeout=3.0, preview_host="127.0.0.1",
                         allow_loopback=False, accel_port=None, sim_port=None):
    preview_port, relay_port, socks_port, http_port, control_port = ports
    cmd = [
        sys.executable,
        str(SCRIPT),
        "--bin", str(binary),
        "--preview-host", preview_host,
        "--preview-port", str(preview_port),
        "--relay-port", str(relay_port),
        "--socks-port", str(socks_port),
        "--http-port", str(http_port),
        "--control-port", str(control_port),
        "--state-dir", str(state_dir),
        "--startup-timeout", str(startup_timeout),
        "--poll-interval", str(poll_interval),
        "--shutdown-timeout", str(shutdown_timeout),
    ]
    if accel_port is not None:
        cmd += ["--accel-port", str(accel_port)]
    if sim_port is not None:
        cmd += ["--sim-port", str(sim_port)]
    if allow_loopback:
        cmd.append("--allow-loopback")
    return cmd


def write_fake_skymux(path):
    """Write a controllable fake skymux executable driven by FAKE_SKYMUX_* env."""
    script = textwrap.dedent("""\
        #!/usr/bin/env python3
        import http.server
        import json
        import os
        from pathlib import Path
        import signal
        import socket
        import sys
        import threading
        import time

        def get_opt(args, name):
            idx = args.index(name)
            return args[idx + 1]

        def record_pid(role):
            pid_file = os.environ.get("FAKE_SKYMUX_PID_LOG")
            if pid_file:
                with open(pid_file, "a", encoding="utf-8") as fh:
                    fh.write(f"{role}:{os.getpid()}\\n")

        def run_tcp_listener(host, port, stop_event):
            srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            srv.bind((host, port))
            srv.listen(8)
            srv.settimeout(0.1)
            try:
                while not stop_event.is_set():
                    try:
                        conn, _ = srv.accept()
                        conn.close()
                    except socket.timeout:
                        continue
            finally:
                srv.close()

        class FakeControlHandler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                self._handle()

            def do_POST(self):
                self._handle()

            def _handle(self):
                log_path = os.environ.get("FAKE_SKYMUX_REQ_LOG")
                if log_path:
                    with open(log_path, "a", encoding="utf-8") as fh:
                        fh.write(f"{self.command} {self.path}\\n")
                if self.path in ("/", "/index.html"):
                    body = b"<html><body>Flight Deck</body></html>"
                    ctype = "text/html; charset=utf-8"
                elif self.path == "/health":
                    body = b'{"ok":true}\\n'
                    ctype = "application/json"
                elif self.path in ("/status", "/metrics", "/diagnostics/bundle"):
                    body = json.dumps({"path": self.path}).encode("utf-8")
                    ctype = "application/json"
                elif self.path.startswith("/diagnostics/probe"):
                    body = json.dumps({
                        "method": self.command,
                        "path": self.path,
                    }).encode("utf-8")
                    ctype = "application/json"
                else:
                    body = b'{"error":"not found"}'
                    ctype = "application/json"
                self.send_response(200)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_args):
                pass

        def main():
            args = sys.argv[1:]
            cmd = args[0]
            mode = os.environ.get(f"FAKE_SKYMUX_{cmd.upper()}_MODE", "ok")
            ignore_sigterm = (
                os.environ.get(f"FAKE_SKYMUX_{cmd.upper()}_IGNORE_SIGTERM") == "1"
            )
            record_pid(cmd)

            stop = threading.Event()
            if ignore_sigterm:
                signal.signal(signal.SIGTERM, signal.SIG_IGN)
            else:
                signal.signal(signal.SIGTERM, lambda *_: stop.set())
                signal.signal(signal.SIGINT, lambda *_: stop.set())

            if cmd == "keygen":
                if mode == "fail":
                    sys.exit(42)
                out_dir = Path(get_opt(args, "--out-dir"))
                for fname in ("ca.crt", "relay.crt", "relay.key",
                              "client.crt", "client.key"):
                    (out_dir / fname).write_text("dummy-pem\\n", encoding="utf-8")
                return

            if cmd == "relay":
                if mode == "fail":
                    sys.exit(43)
                if mode == "hang":
                    while not stop.wait(0.1):
                        pass
                    return
                host, port_s = get_opt(args, "--listen").rsplit(":", 1)
                run_tcp_listener(host, int(port_s), stop)
                return

            if cmd == "client":
                if mode == "fail":
                    sys.exit(44)
                if mode == "hang":
                    while not stop.wait(0.1):
                        pass
                    return
                control_host, control_port_s = get_opt(
                    args, "--control-listen"
                ).rsplit(":", 1)
                socks_host, socks_port_s = get_opt(
                    args, "--socks-listen"
                ).rsplit(":", 1)
                http_host, http_port_s = get_opt(
                    args, "--http-listen"
                ).rsplit(":", 1)
                t_socks = threading.Thread(
                    target=run_tcp_listener,
                    args=(socks_host, int(socks_port_s), stop),
                    daemon=True,
                )
                t_http = threading.Thread(
                    target=run_tcp_listener,
                    args=(http_host, int(http_port_s), stop),
                    daemon=True,
                )
                t_socks.start()
                t_http.start()
                if "--accel-listen" in args:
                    accel_host, accel_port_s = get_opt(
                        args, "--accel-listen"
                    ).rsplit(":", 1)
                    t_accel = threading.Thread(
                        target=run_tcp_listener,
                        args=(accel_host, int(accel_port_s), stop),
                        daemon=True,
                    )
                    t_accel.start()
                srv = http.server.ThreadingHTTPServer(
                    (control_host, int(control_port_s)),
                    FakeControlHandler,
                )
                srv.daemon_threads = True
                t_srv = threading.Thread(
                    target=srv.serve_forever,
                    kwargs={"poll_interval": 0.05},
                    daemon=True,
                )
                t_srv.start()
                while not stop.wait(0.05):
                    pass
                srv.shutdown()
                srv.server_close()
                return

            if cmd == "relay-ws":
                argv_log = os.environ.get("FAKE_SKYMUX_ARGV_LOG")
                if argv_log:
                    with open(argv_log, "w", encoding="utf-8") as fh:
                        json.dump(args, fh)
                return

            sys.exit(2)

        if __name__ == "__main__":
            main()
    """)
    path.write_text(script, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


class ReplitGatewayStubTests(unittest.TestCase):
    """Fast, deterministic gateway and lifecycle tests using a fake binary."""

    def setUp(self):
        self.tmpdir = tempfile.TemporaryDirectory(prefix="skymux-test-")
        self.base = Path(self.tmpdir.name)
        self.state_dir = self.base / "state"
        self.fake_bin = self.base / "fake-skymux"
        write_fake_skymux(self.fake_bin)
        self.pid_log = self.base / "pids.log"
        self.req_log = self.base / "reqs.log"

    def tearDown(self):
        self.tmpdir.cleanup()

    def _env(self, **overrides):
        env = os.environ.copy()
        env["FAKE_SKYMUX_PID_LOG"] = str(self.pid_log)
        env["FAKE_SKYMUX_REQ_LOG"] = str(self.req_log)
        env.update(overrides)
        return env

    def _logged_pids(self):
        if not self.pid_log.exists():
            return []
        result = []
        for line in self.pid_log.read_text(encoding="utf-8").splitlines():
            role, pid_s = line.split(":", 1)
            result.append((role, int(pid_s)))
        return result

    def _assert_clean_after_exit(self, ports):
        for role, pid in self._logged_pids():
            self.assertFalse(
                pid_exists(pid),
                f"Orphan {role} process {pid} still alive after exit",
            )
        for port in ports:
            assert_port_free(self, port)
        temp_dirs = (
            list(self.state_dir.glob("skymux-pki-*"))
            + list(self.state_dir.glob("skymux-geo-*"))
        )
        self.assertEqual(
            temp_dirs, [],
            f"Temporary directory not cleaned up: {temp_dirs}",
        )

    def test_permitted_routes_and_rejected_paths(self):
        ports = allocate_ephemeral_ports(5)
        preview_port = ports[0]
        proc = subprocess.Popen(
            build_supervisor_cmd(ports, self.state_dir, binary=self.fake_bin),
            env=self._env(),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            wait_for_ready(proc, preview_port)

            # PKI directory should exist while running
            pki_dirs = list(self.state_dir.glob("skymux-pki-*"))
            self.assertEqual(len(pki_dirs), 1)
            for fname in ("ca.crt", "relay.crt", "relay.key",
                          "client.crt", "client.key"):
                self.assertTrue((pki_dirs[0] / fname).is_file())

            # Permitted GET routes
            for path in ("/", "/index.html", "/health", "/status",
                         "/metrics", "/diagnostics/bundle"):
                status, headers, body = raw_http_request(
                    preview_port, "GET", path
                )
                self.assertEqual(status, 200, f"GET {path} failed")
                self.assertEqual(headers.get("cache-control"), "no-store")
                self.assertTrue(len(body) > 0)

            # Permitted POST /diagnostics/probe (both bare and ?rounds=3)
            for path in ("/diagnostics/probe", "/diagnostics/probe?rounds=3"):
                status, headers, body = raw_http_request(
                    preview_port, "POST", path
                )
                self.assertEqual(status, 200, f"POST {path} failed")
                self.assertEqual(headers.get("cache-control"), "no-store")
                payload = json.loads(body.decode("utf-8"))
                self.assertEqual(payload["method"], "POST")
                self.assertEqual(payload["path"], "/diagnostics/probe?rounds=3")

            recorded_before_reject = self.req_log.read_text(
                encoding="utf-8"
            ).splitlines()

            # Rejected custom URLs, query parameters, proxy & pairing paths
            rejected_403 = [
                ("POST", "/diagnostics/probe?url=http://169.254.169.254/latest/meta-data/"),
                ("POST", "/diagnostics/probe?rounds=3&url=http://127.0.0.1:8080/"),
                ("POST", "/diagnostics/probe?rounds=10"),
                ("GET", "/diagnostics/probe"),
                ("GET", "/diagnostics/probe?rounds=3"),
                ("GET", "/diagnostics/probe?url=http://example.com/"),
                ("GET", "/proxy.pac"),
                ("GET", "/pair"),
                ("GET", "/admin"),
                ("GET", "/status?extra=1"),
                ("POST", "/status"),
                ("GET", "http://example.com/"),
                ("GET", "//example.com/status"),
                ("GET", "/../proxy.pac"),
                ("GET", "/%2e%2e/proxy.pac"),
                ("GET", "/status/extra"),
            ]
            for method, target in rejected_403:
                status, _, _ = raw_http_request(preview_port, method, target)
                self.assertEqual(
                    status, 403,
                    f"Expected 403 for {method} {target}, got {status}",
                )

            # Unsupported HTTP methods (proxy CONNECT, PUT, DELETE) are rejected
            for method, target in (
                ("CONNECT", "example.com:443"),
                ("PUT", "/status"),
                ("DELETE", "/status"),
            ):
                status, _, _ = raw_http_request(preview_port, method, target)
                self.assertIn(
                    status, (403, 405, 501),
                    f"Expected rejection for {method} {target}, got {status}",
                )

            # None of the rejected requests should ever reach the upstream control port
            recorded_after_reject = self.req_log.read_text(
                encoding="utf-8"
            ).splitlines()
            self.assertEqual(recorded_before_reject, recorded_after_reject)
        finally:
            if proc.poll() is None:
                proc.send_signal(signal.SIGTERM)
                proc.communicate(timeout=10)

        self.assertEqual(proc.returncode, 0)
        self._assert_clean_after_exit(ports)

    def test_favicon_returns_204_without_hitting_upstream(self):
        ports = allocate_ephemeral_ports(5)
        preview_port = ports[0]
        proc = subprocess.Popen(
            build_supervisor_cmd(ports, self.state_dir, binary=self.fake_bin),
            env=self._env(),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            wait_for_ready(proc, preview_port)

            status, headers, body = raw_http_request(
                preview_port, "GET", "/favicon.ico"
            )
            self.assertEqual(status, 204)
            self.assertEqual(
                headers.get("cache-control"), "public, max-age=86400"
            )
            self.assertEqual(headers.get("content-length"), "0")
            self.assertEqual(body, b"")

            # Variants with query, non-GET method, or proxy-style target are rejected
            for method, target in (
                ("GET", "/favicon.ico?v=1"),
                ("POST", "/favicon.ico"),
                ("GET", "http://example.com/favicon.ico"),
            ):
                rej_status, _, _ = raw_http_request(
                    preview_port, method, target
                )
                self.assertEqual(
                    rej_status, 403,
                    f"Expected 403 for {method} {target}, got {rej_status}",
                )

            # None of the /favicon.ico requests should reach the upstream control port
            self.assertFalse(
                self.req_log.exists(),
                "GET /favicon.ico must not hit the upstream control service",
            )

            # Verify upstream logging actually works for a forwarded route
            health_status, _, _ = raw_http_request(
                preview_port, "GET", "/health"
            )
            self.assertEqual(health_status, 200)
            self.assertEqual(
                self.req_log.read_text(encoding="utf-8").splitlines(),
                ["GET /health"],
            )
        finally:
            if proc.poll() is None:
                proc.send_signal(signal.SIGTERM)
                proc.communicate(timeout=10)

        self.assertEqual(proc.returncode, 0)
        self._assert_clean_after_exit(ports)

    def test_keygen_startup_failure_cleans_up_pki(self):
        ports = allocate_ephemeral_ports(5)
        result = subprocess.run(
            build_supervisor_cmd(ports, self.state_dir, binary=self.fake_bin),
            env=self._env(FAKE_SKYMUX_KEYGEN_MODE="fail"),
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("keygen", result.stderr)
        self.assertNotIn("Traceback", result.stderr)
        self.assertNotIn("CalledProcessError", result.stderr)
        self._assert_clean_after_exit(ports)

    def test_relay_startup_failure_exits_and_cleans_up(self):
        ports = allocate_ephemeral_ports(5)
        result = subprocess.run(
            build_supervisor_cmd(ports, self.state_dir, binary=self.fake_bin),
            env=self._env(FAKE_SKYMUX_RELAY_MODE="fail"),
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertNotEqual(result.returncode, 0)
        self._assert_clean_after_exit(ports)

    def test_relay_startup_timeout_kills_child_and_cleans_up(self):
        ports = allocate_ephemeral_ports(5)
        result = subprocess.run(
            build_supervisor_cmd(
                ports, self.state_dir, binary=self.fake_bin,
                startup_timeout=0.5, shutdown_timeout=1.0,
            ),
            env=self._env(FAKE_SKYMUX_RELAY_MODE="hang"),
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertNotEqual(result.returncode, 0)
        self._assert_clean_after_exit(ports)

    def test_client_startup_failure_terminates_already_running_relay(self):
        ports = allocate_ephemeral_ports(5)
        result = subprocess.run(
            build_supervisor_cmd(ports, self.state_dir, binary=self.fake_bin),
            env=self._env(FAKE_SKYMUX_CLIENT_MODE="fail"),
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertNotEqual(result.returncode, 0)
        roles = [role for role, _ in self._logged_pids()]
        self.assertIn("relay", roles)
        self.assertIn("client", roles)
        self._assert_clean_after_exit(ports)

    def test_client_startup_timeout_terminates_relay_and_client(self):
        ports = allocate_ephemeral_ports(5)
        result = subprocess.run(
            build_supervisor_cmd(
                ports, self.state_dir, binary=self.fake_bin,
                startup_timeout=0.5, shutdown_timeout=1.0,
            ),
            env=self._env(FAKE_SKYMUX_CLIENT_MODE="hang"),
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertNotEqual(result.returncode, 0)
        self._assert_clean_after_exit(ports)

    def test_sigterm_during_startup_aborts_promptly(self):
        ports = allocate_ephemeral_ports(5)
        proc = subprocess.Popen(
            build_supervisor_cmd(
                ports, self.state_dir, binary=self.fake_bin,
                startup_timeout=15.0, shutdown_timeout=1.0,
            ),
            env=self._env(FAKE_SKYMUX_RELAY_MODE="hang"),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        # Wait until fake relay has started
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline:
            if any(role == "relay" for role, _ in self._logged_pids()):
                break
            time.sleep(0.05)
        t0 = time.monotonic()
        proc.send_signal(signal.SIGTERM)
        proc.communicate(timeout=5)
        elapsed = time.monotonic() - t0
        self.assertEqual(proc.returncode, 0)
        self.assertLess(elapsed, 3.0)
        self._assert_clean_after_exit(ports)

    def test_sigkill_escalation_when_child_ignores_sigterm(self):
        ports = allocate_ephemeral_ports(5)
        preview_port = ports[0]
        proc = subprocess.Popen(
            build_supervisor_cmd(
                ports, self.state_dir, binary=self.fake_bin,
                shutdown_timeout=0.5,
            ),
            env=self._env(FAKE_SKYMUX_RELAY_IGNORE_SIGTERM="1"),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            wait_for_ready(proc, preview_port)
            proc.send_signal(signal.SIGTERM)
            proc.communicate(timeout=5)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.communicate(timeout=5)
        self.assertEqual(proc.returncode, 0)
        self._assert_clean_after_exit(ports)

    def test_occupied_ports_fail_fast_for_every_listener(self):
        port_names = ("preview", "relay", "socks", "http", "control")
        for idx, name in enumerate(port_names):
            with self.subTest(occupied=name):
                ports = allocate_ephemeral_ports(5)
                blocker = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
                blocker.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                blocker.bind(("127.0.0.1", ports[idx]))
                blocker.listen(4)
                try:
                    result = subprocess.run(
                        build_supervisor_cmd(
                            ports, self.state_dir, binary=self.fake_bin,
                            startup_timeout=2.0,
                        ),
                        env=self._env(),
                        capture_output=True,
                        text=True,
                        timeout=10,
                    )
                    self.assertNotEqual(
                        result.returncode, 0,
                        f"Expected non-zero exit when {name} port is occupied",
                    )
                    self.assertIn(str(ports[idx]), result.stderr)
                    self.assertIn("already in use", result.stderr)
                    self.assertNotIn("Traceback", result.stderr)
                    self.assertNotIn("RuntimeError", result.stderr)
                    self.assertEqual(
                        len(result.stderr.strip().splitlines()),
                        1,
                        f"Expected a single-line error, got: {result.stderr!r}",
                    )
                    # All non-occupied ports must remain free
                    for other_idx, other_port in enumerate(ports):
                        if other_idx != idx:
                            assert_port_free(self, other_port)
                    pki_dirs = list(self.state_dir.glob("skymux-pki-*"))
                    self.assertEqual(pki_dirs, [])
                finally:
                    blocker.close()
                assert_port_free(self, ports[idx])

    def test_gateway_returns_502_when_control_service_unavailable(self):
        spec = importlib.util.spec_from_file_location("replit_run", SCRIPT)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        preview_port, dead_control_port = allocate_ephemeral_ports(2)
        server = mod.PreviewServer(
            ("127.0.0.1", preview_port),
            mod.Preview,
            control_port=dead_control_port,
        )
        thread = threading.Thread(
            target=server.serve_forever,
            kwargs={"poll_interval": 0.05},
            daemon=True,
        )
        thread.start()
        try:
            status, _, _ = raw_http_request(preview_port, "GET", "/health")
            self.assertEqual(status, 502)
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)
        assert_port_free(self, preview_port)

    def test_preview_rejects_non_loopback_and_proxy_forwarding(self):
        ports = allocate_ephemeral_ports(5)
        preview_port, relay_port, socks_port, http_port, control_port = ports
        with LoopbackTestOrigin() as origin:
            proc = subprocess.Popen(
                build_supervisor_cmd(
                    ports, self.state_dir, binary=self.fake_bin,
                    preview_host="0.0.0.0",
                ),
                env=self._env(),
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                wait_for_ready(proc, preview_port)

                # Even when Preview binds 0.0.0.0, relay/SOCKS5/HTTP/control
                # must bind strictly to 127.0.0.1.
                pids_by_role = dict(self._logged_pids())
                relay_listeners = get_process_listening_sockets(
                    pids_by_role["relay"]
                )
                client_listeners = get_process_listening_sockets(
                    pids_by_role["client"]
                )
                self.assertEqual(relay_listeners, [("127.0.0.1", relay_port)])
                self.assertEqual(
                    client_listeners,
                    sorted([
                        ("127.0.0.1", socks_port),
                        ("127.0.0.1", http_port),
                        ("127.0.0.1", control_port),
                    ]),
                )

                # Reject CONNECT and absolute-URI forwarding via Preview
                forwarding_attempts = [
                    ("CONNECT", "example.com:443"),
                    ("CONNECT", f"127.0.0.1:{origin.port}"),
                    ("GET", "http://example.com/status"),
                    ("GET", "https://example.com/health"),
                    ("GET", f"http://127.0.0.1:{origin.port}/origin-check"),
                    ("POST", "http://example.com/diagnostics/probe"),
                    ("GET", "//example.com/health"),
                ]
                for method, target in forwarding_attempts:
                    status, _, _ = raw_http_request(
                        preview_port, method, target
                    )
                    self.assertEqual(
                        status, 403,
                        f"Expected 403 for {method} {target}, got {status}",
                    )

                # Raw SOCKS5 greeting sent to Preview must never negotiate
                with socket.create_connection(
                    ("127.0.0.1", preview_port), timeout=5.0
                ) as sock:
                    sock.settimeout(2.0)
                    sock.sendall(b"\x05\x01\x00\r\n\r\n")
                    reply = sock.recv(64)
                    self.assertFalse(
                        reply.startswith(b"\x05\x00"),
                        f"Preview negotiated SOCKS5: {reply!r}",
                    )

                # Spoofed Host / X-Forwarded-Host must still only reach local
                # 127.0.0.1 control service, never the sentinel or external host
                status, _, body = raw_http_request(
                    preview_port,
                    "GET",
                    "/health",
                    extra_headers=[
                        ("Host", "example.com:80"),
                        ("X-Forwarded-Host", f"127.0.0.1:{origin.port}"),
                    ],
                )
                self.assertEqual(status, 200)
                self.assertEqual(json.loads(body.decode("utf-8")), {"ok": True})
                self.assertEqual(origin.snapshot_requests(), [])

                proc.send_signal(signal.SIGTERM)
                proc.communicate(timeout=10)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.communicate(timeout=5)

            origin_port = origin.port
        self.assertEqual(proc.returncode, 0)
        self._assert_clean_after_exit(ports)
        assert_port_free(self, origin_port)

    def test_geo_demo_configurable_ports_strict_loopback_and_sigterm_cleanup(self):
        ports = allocate_ephemeral_ports(7)
        (
            preview_port,
            relay_port,
            socks_port,
            http_port,
            control_port,
            accel_port,
            sim_port,
        ) = ports
        proc = subprocess.Popen(
            build_supervisor_cmd(
                ports[:5],
                self.state_dir,
                binary=self.fake_bin,
                preview_host="0.0.0.0",
                accel_port=accel_port,
                sim_port=sim_port,
            ),
            env=self._env(SKYMUX_MODE="geo-demo"),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        origin_ports = []
        child_pids = []
        try:
            wait_for_ready(proc, preview_port, timeout=15.0)

            geo_dirs = list(self.state_dir.glob("skymux-geo-*"))
            self.assertEqual(len(geo_dirs), 1)

            pids_by_role = dict(self._logged_pids())
            relay_listeners = get_process_listening_sockets(
                pids_by_role["relay"]
            )
            client_listeners = get_process_listening_sockets(
                pids_by_role["client"]
            )
            supervisor_listeners = get_process_listening_sockets(proc.pid)

            self.assertEqual(relay_listeners, [("127.0.0.1", relay_port)])
            self.assertEqual(
                client_listeners,
                sorted([
                    ("127.0.0.1", socks_port),
                    ("127.0.0.1", http_port),
                    ("127.0.0.1", accel_port),
                    ("127.0.0.1", control_port),
                ]),
            )
            self.assertIn(("0.0.0.0", preview_port), supervisor_listeners)
            self.assertIn(("127.0.0.1", sim_port), supervisor_listeners)
            non_preview_supervisor = [
                (ip, p) for ip, p in supervisor_listeners if p != preview_port
            ]
            for ip, _p in non_preview_supervisor:
                self.assertEqual(
                    ip, "127.0.0.1",
                    f"Non-loopback listener on supervisor: {non_preview_supervisor}",
                )
            origin_ports = [p for _ip, p in non_preview_supervisor if p != sim_port]
            self.assertEqual(
                len(origin_ports), 4,
                f"Expected 4 origin cluster listeners, got {origin_ports}",
            )

            status, headers, body = raw_http_request(
                preview_port, "GET", "/health"
            )
            self.assertEqual(status, 200)
            self.assertEqual(headers.get("cache-control"), "no-store")
            self.assertEqual(json.loads(body.decode("utf-8")), {"ok": True})

            for method, target in (
                ("GET", "/proxy.pac"),
                ("CONNECT", "example.com:443"),
                ("GET", "http://example.com/status"),
            ):
                status, _, _ = raw_http_request(preview_port, method, target)
                self.assertEqual(status, 403)

            child_pids = [pid for pid, _args in find_child_processes(proc.pid)]
            proc.send_signal(signal.SIGTERM)
            proc.communicate(timeout=10)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.communicate(timeout=5)

        self.assertEqual(proc.returncode, 0)
        for pid in child_pids:
            self.assertFalse(
                pid_exists(pid),
                f"Orphan child process {pid} still alive after SIGTERM",
            )
        self._assert_clean_after_exit(ports + origin_ports)

    def test_geo_demo_defaults_use_ephemeral_ports_when_19840_occupied(self):
        preview_port = allocate_ephemeral_ports(1)[0]
        blocker = None
        try:
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            sock.bind(("127.0.0.1", 19840))
            sock.listen(4)
            blocker = sock
        except OSError:
            # Port 19840 is already occupied externally, which still exercises
            # that geo-demo does not require 19840.
            sock.close()

        cmd = [
            sys.executable,
            str(SCRIPT),
            "--bin", str(self.fake_bin),
            "--preview-host", "127.0.0.1",
            "--preview-port", str(preview_port),
            "--state-dir", str(self.state_dir),
            "--startup-timeout", "10.0",
            "--shutdown-timeout", "3.0",
        ]
        all_ports = [preview_port]
        try:
            proc = subprocess.Popen(
                cmd,
                env=self._env(SKYMUX_MODE="geo-demo"),
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                wait_for_ready(proc, preview_port, timeout=15.0)
                pids_by_role = dict(self._logged_pids())
                client_listeners = get_process_listening_sockets(
                    pids_by_role["client"]
                )
                relay_listeners = get_process_listening_sockets(
                    pids_by_role["relay"]
                )
                supervisor_listeners = get_process_listening_sockets(proc.pid)

                self.assertEqual(len(relay_listeners), 1)
                self.assertEqual(relay_listeners[0][0], "127.0.0.1")
                self.assertEqual(len(client_listeners), 4)
                for ip, port in client_listeners:
                    self.assertEqual(ip, "127.0.0.1")
                    self.assertNotEqual(
                        port, 19840,
                        "geo-demo must not hardcode control port 19840",
                    )
                for ip, port in supervisor_listeners:
                    self.assertEqual(ip, "127.0.0.1")
                    all_ports.append(port)
                all_ports.extend(p for _ip, p in relay_listeners + client_listeners)

                status, _, body = raw_http_request(
                    preview_port, "GET", "/health"
                )
                self.assertEqual(status, 200)
                self.assertEqual(json.loads(body.decode("utf-8")), {"ok": True})

                proc.send_signal(signal.SIGTERM)
                proc.communicate(timeout=10)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.communicate(timeout=5)
        finally:
            if blocker is not None:
                blocker.close()

        self.assertEqual(proc.returncode, 0)
        self._assert_clean_after_exit(sorted(set(all_ports)))

    def test_geo_demo_occupied_ports_fail_fast_without_leaking_temp_dir(self):
        port_names = ("preview", "relay", "socks", "http", "control", "accel", "sim")
        for idx, name in enumerate(port_names):
            with self.subTest(occupied=name):
                ports = allocate_ephemeral_ports(7)
                blocker = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
                blocker.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                blocker.bind(("127.0.0.1", ports[idx]))
                blocker.listen(4)
                try:
                    result = subprocess.run(
                        build_supervisor_cmd(
                            ports[:5],
                            self.state_dir,
                            binary=self.fake_bin,
                            startup_timeout=2.0,
                            accel_port=ports[5],
                            sim_port=ports[6],
                        ),
                        env=self._env(SKYMUX_MODE="geo-demo"),
                        capture_output=True,
                        text=True,
                        timeout=10,
                    )
                    self.assertNotEqual(
                        result.returncode, 0,
                        f"Expected non-zero exit when {name} port is occupied",
                    )
                    self.assertIn(str(ports[idx]), result.stderr)
                    self.assertIn("already in use", result.stderr)
                    self.assertNotIn("Traceback", result.stderr)
                    self.assertNotIn("RuntimeError", result.stderr)
                    self.assertEqual(
                        len(result.stderr.strip().splitlines()),
                        1,
                        f"Expected a single-line error, got: {result.stderr!r}",
                    )
                    for other_idx, other_port in enumerate(ports):
                        if other_idx != idx:
                            assert_port_free(self, other_port)
                    geo_dirs = list(self.state_dir.glob("skymux-geo-*"))
                    self.assertEqual(geo_dirs, [])
                finally:
                    blocker.close()
                assert_port_free(self, ports[idx])

    def test_duplicate_ports_exit_nonzero_without_traceback(self):
        cases = (
            ("demo", {}, False),
            ("geo-demo", {"SKYMUX_MODE": "geo-demo"}, True),
        )
        for label, extra_env, include_geo_ports in cases:
            with self.subTest(mode=label):
                ports = allocate_ephemeral_ports(7 if include_geo_ports else 5)
                dup_port = ports[0]
                dup_ports = [dup_port, dup_port, ports[2], ports[3], ports[4]]
                kwargs = {}
                if include_geo_ports:
                    kwargs["accel_port"] = ports[5]
                    kwargs["sim_port"] = ports[6]
                result = subprocess.run(
                    build_supervisor_cmd(
                        dup_ports,
                        self.state_dir,
                        binary=self.fake_bin,
                        startup_timeout=2.0,
                        **kwargs,
                    ),
                    env=self._env(**extra_env),
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
                self.assertEqual(
                    result.returncode,
                    1,
                    f"Expected exit code 1 for duplicate ports in {label}, got {result.returncode}: {result.stderr!r}",
                )
                self.assertIn("Duplicate port", result.stderr)
                self.assertIn(str(dup_port), result.stderr)
                self.assertNotIn("Traceback", result.stderr)
                self.assertNotIn("RuntimeError", result.stderr)
                self.assertEqual(
                    len(result.stderr.strip().splitlines()),
                    1,
                    f"Expected a single-line error, got: {result.stderr!r}",
                )
                self.assertEqual(list(self.state_dir.glob("skymux-pki-*")), [])
                self.assertEqual(list(self.state_dir.glob("skymux-geo-*")), [])


@unittest.skipUnless(
    SKYMUX_BIN.is_file(),
    f"Release binary not built at {SKYMUX_BIN}",
)
class ReplitRealSkymuxIntegrationTests(unittest.TestCase):
    """End-to-end supervision tests against the real release skymux binary."""

    def setUp(self):
        self.tmpdir = tempfile.TemporaryDirectory(prefix="skymux-real-test-")
        self.state_dir = Path(self.tmpdir.name) / "state"

    def tearDown(self):
        self.tmpdir.cleanup()

    def _start_real(self, ports, preview_host="127.0.0.1",
                    allow_loopback=False):
        proc = subprocess.Popen(
            build_supervisor_cmd(
                ports, self.state_dir, binary=SKYMUX_BIN,
                startup_timeout=15.0, poll_interval=0.1, shutdown_timeout=5.0,
                preview_host=preview_host, allow_loopback=allow_loopback,
            ),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        wait_for_ready(proc, ports[0], timeout=15.0)
        return proc

    def _find_relay_and_client(self, supervisor_pid):
        deadline = time.monotonic() + 3.0
        while time.monotonic() < deadline:
            children = find_child_processes(supervisor_pid)
            relay_pid = None
            client_pid = None
            for pid, args in children:
                if "relay" in args:
                    relay_pid = pid
                elif "client" in args:
                    client_pid = pid
            if relay_pid is not None and client_pid is not None:
                return relay_pid, client_pid
            time.sleep(0.05)
        self.fail(
            f"Could not locate relay/client children of {supervisor_pid}: "
            f"{find_child_processes(supervisor_pid)}"
        )

    def _assert_all_cleaned(self, ports, pids):
        for pid in pids:
            deadline = time.monotonic() + 3.0
            while time.monotonic() < deadline and pid_exists(pid):
                time.sleep(0.05)
            self.assertFalse(
                pid_exists(pid),
                f"Process {pid} still alive after supervisor exit",
            )
        for port in ports:
            assert_port_free(self, port)
        temp_dirs = (
            list(self.state_dir.glob("skymux-pki-*"))
            + list(self.state_dir.glob("skymux-geo-*"))
        )
        self.assertEqual(
            temp_dirs, [],
            f"Temporary directory leaked: {temp_dirs}",
        )

    def test_real_dashboard_routes_and_sigterm_shutdown(self):
        ports = allocate_ephemeral_ports(5)
        preview_port = ports[0]
        proc = self._start_real(ports)
        relay_pid, client_pid = self._find_relay_and_client(proc.pid)
        try:
            # Verify permitted dashboard endpoints on real mTLS pair
            for path in ("/", "/index.html"):
                status, headers, body = raw_http_request(
                    preview_port, "GET", path
                )
                self.assertEqual(status, 200)
                self.assertEqual(headers.get("cache-control"), "no-store")
                self.assertIn("text/html", headers.get("content-type", ""))
                self.assertIn(b"<!DOCTYPE html>", body)

            status, headers, body = raw_http_request(
                preview_port, "GET", "/health"
            )
            self.assertEqual(status, 200)
            self.assertEqual(json.loads(body.decode("utf-8")), {"ok": True})

            for path in ("/status", "/metrics", "/diagnostics/bundle"):
                status, headers, body = raw_http_request(
                    preview_port, "GET", path
                )
                self.assertEqual(status, 200)
                self.assertEqual(headers.get("cache-control"), "no-store")
                json.loads(body.decode("utf-8"))

            # Verify rejected paths on real stack
            for method, target in (
                ("GET", "/proxy.pac"),
                ("GET", "/pair"),
                ("POST", "/diagnostics/probe?url=http://169.254.169.254/"),
                ("GET", "http://example.com/"),
            ):
                status, _, _ = raw_http_request(preview_port, method, target)
                self.assertEqual(status, 403)

            # Send SIGTERM for clean shutdown
            proc.send_signal(signal.SIGTERM)
            proc.communicate(timeout=10)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.communicate(timeout=5)

        self.assertEqual(proc.returncode, 0)
        self._assert_all_cleaned(ports, [relay_pid, client_pid])

    def test_real_sigint_shutdown_and_clean_restart_on_same_ports(self):
        ports = allocate_ephemeral_ports(5)
        proc = self._start_real(ports)
        relay_pid, client_pid = self._find_relay_and_client(proc.pid)
        try:
            proc.send_signal(signal.SIGINT)
            proc.communicate(timeout=10)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.communicate(timeout=5)
        self.assertEqual(proc.returncode, 0)
        self._assert_all_cleaned(ports, [relay_pid, client_pid])

        # Restart immediately on the exact same ephemeral loopback ports
        proc2 = self._start_real(ports)
        relay_pid2, client_pid2 = self._find_relay_and_client(proc2.pid)
        try:
            status, _, body = raw_http_request(ports[0], "GET", "/health")
            self.assertEqual(status, 200)
            self.assertEqual(json.loads(body.decode("utf-8")), {"ok": True})
            proc2.send_signal(signal.SIGTERM)
            proc2.communicate(timeout=10)
        finally:
            if proc2.poll() is None:
                proc2.kill()
                proc2.communicate(timeout=5)
        self.assertEqual(proc2.returncode, 0)
        self._assert_all_cleaned(ports, [relay_pid2, client_pid2])

    def test_real_relay_crash_stops_client_and_cleans_up(self):
        ports = allocate_ephemeral_ports(5)
        proc = self._start_real(ports)
        relay_pid, client_pid = self._find_relay_and_client(proc.pid)
        try:
            os.kill(relay_pid, signal.SIGKILL)
            proc.communicate(timeout=10)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.communicate(timeout=5)
        self.assertNotEqual(proc.returncode, 0)
        self._assert_all_cleaned(ports, [relay_pid, client_pid])

    def test_real_client_crash_stops_relay_and_cleans_up(self):
        ports = allocate_ephemeral_ports(5)
        proc = self._start_real(ports)
        relay_pid, client_pid = self._find_relay_and_client(proc.pid)
        try:
            os.kill(client_pid, signal.SIGKILL)
            proc.communicate(timeout=10)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.communicate(timeout=5)
        self.assertNotEqual(proc.returncode, 0)
        self._assert_all_cleaned(ports, [relay_pid, client_pid])

        # Verify a subsequent run on the same ports succeeds cleanly
        proc2 = self._start_real(ports)
        relay_pid2, client_pid2 = self._find_relay_and_client(proc2.pid)
        try:
            status, _, _ = raw_http_request(ports[0], "GET", "/health")
            self.assertEqual(status, 200)
            proc2.send_signal(signal.SIGTERM)
            proc2.communicate(timeout=10)
        finally:
            if proc2.poll() is None:
                proc2.kill()
                proc2.communicate(timeout=5)
        self.assertEqual(proc2.returncode, 0)
        self._assert_all_cleaned(ports, [relay_pid2, client_pid2])

    def test_real_proxy_listeners_bind_loopback_only_and_reject_preview_forwarding(self):
        ports = allocate_ephemeral_ports(5)
        preview_port, relay_port, socks_port, http_port, control_port = ports
        with LoopbackTestOrigin() as origin:
            proc = self._start_real(ports, preview_host="0.0.0.0")
            relay_pid, client_pid = self._find_relay_and_client(proc.pid)
            try:
                relay_listeners = get_process_listening_sockets(relay_pid)
                client_listeners = get_process_listening_sockets(client_pid)
                self.assertEqual(
                    relay_listeners,
                    [("127.0.0.1", relay_port)],
                    f"Relay bound non-loopback or unexpected sockets: {relay_listeners}",
                )
                self.assertEqual(
                    client_listeners,
                    sorted([
                        ("127.0.0.1", socks_port),
                        ("127.0.0.1", http_port),
                        ("127.0.0.1", control_port),
                    ]),
                    f"Client bound non-loopback or unexpected sockets: {client_listeners}",
                )
                for ip, _port in relay_listeners + client_listeners:
                    self.assertEqual(ip, "127.0.0.1")

                # Preview rejects CONNECT and non-loopback / proxy forwarding
                for method, target in (
                    ("CONNECT", "example.com:443"),
                    ("CONNECT", f"127.0.0.1:{origin.port}"),
                    ("GET", "http://example.com/"),
                    ("GET", f"http://127.0.0.1:{origin.port}/blocked"),
                    ("GET", "/proxy.pac"),
                    ("GET", "/pair"),
                ):
                    status, _, _ = raw_http_request(
                        preview_port, method, target
                    )
                    self.assertEqual(
                        status, 403,
                        f"Expected 403 for {method} {target}, got {status}",
                    )

                # Default demo relay blocks loopback egress (SSRF protection).
                # With optimistic open, the local client may accept the proxy
                # handshake before the relay resets the stream with no body.
                _socks_rep, socks_resp = socks5_http_get(
                    socks_port, "127.0.0.1", origin.port, "/blocked-socks"
                )
                self.assertIsNone(socks_resp)

                _http_status, http_resp = http_connect_get(
                    http_port, "127.0.0.1", origin.port, "/blocked-http"
                )
                self.assertIsNone(http_resp)
                self.assertEqual(origin.snapshot_requests(), [])

                proc.send_signal(signal.SIGTERM)
                proc.communicate(timeout=10)
            finally:
                if proc.poll() is None:
                    proc.send_signal(signal.SIGTERM)
                    try:
                        proc.communicate(timeout=5)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        for child_pid in (relay_pid, client_pid):
                            try:
                                os.kill(child_pid, signal.SIGKILL)
                            except ProcessLookupError:
                                pass
                        proc.communicate(timeout=5)
            origin_port = origin.port

        self.assertEqual(proc.returncode, 0)
        self._assert_all_cleaned(ports, [relay_pid, client_pid])
        assert_port_free(self, origin_port)

    def test_real_end_to_end_socks5_and_http_connect_to_loopback_origin(self):
        ports = allocate_ephemeral_ports(5)
        preview_port, relay_port, socks_port, http_port, control_port = ports
        with LoopbackTestOrigin() as origin:
            proc = self._start_real(
                ports, preview_host="127.0.0.1", allow_loopback=True
            )
            relay_pid, client_pid = self._find_relay_and_client(proc.pid)
            try:
                # Confirm strict 127.0.0.1 binding on all supervised listeners
                self.assertEqual(
                    get_process_listening_sockets(relay_pid),
                    [("127.0.0.1", relay_port)],
                )
                self.assertEqual(
                    get_process_listening_sockets(client_pid),
                    sorted([
                        ("127.0.0.1", socks_port),
                        ("127.0.0.1", http_port),
                        ("127.0.0.1", control_port),
                    ]),
                )

                # End-to-end SOCKS5 request through supervised mTLS relay/client
                rep, socks_resp = socks5_http_get(
                    socks_port, "127.0.0.1", origin.port, "/via-socks5"
                )
                self.assertEqual(rep, 0, f"SOCKS5 connect failed: rep={rep}")
                self.assertIsNotNone(socks_resp)
                s_status, _s_headers, s_body = socks_resp
                self.assertEqual(s_status, 200)
                self.assertEqual(
                    json.loads(s_body.decode("utf-8")),
                    {"origin": "skymux-loopback-test", "path": "/via-socks5"},
                )

                # End-to-end HTTP CONNECT tunnel through supervised mTLS pair
                proxy_status, http_resp = http_connect_get(
                    http_port, "127.0.0.1", origin.port, "/via-http-connect"
                )
                self.assertEqual(
                    proxy_status, 200,
                    f"HTTP CONNECT failed: status={proxy_status}",
                )
                self.assertIsNotNone(http_resp)
                h_status, _h_headers, h_body = http_resp
                self.assertEqual(h_status, 200)
                self.assertEqual(
                    json.loads(h_body.decode("utf-8")),
                    {
                        "origin": "skymux-loopback-test",
                        "path": "/via-http-connect",
                    },
                )

                # Preview still rejects proxy forwarding to the loopback origin
                for method, target in (
                    ("CONNECT", f"127.0.0.1:{origin.port}"),
                    ("GET", f"http://127.0.0.1:{origin.port}/via-preview"),
                ):
                    status, _, _ = raw_http_request(
                        preview_port, method, target
                    )
                    self.assertEqual(status, 403)

                self.assertEqual(
                    origin.snapshot_requests(),
                    [("GET", "/via-socks5"), ("GET", "/via-http-connect")],
                )

                proc.send_signal(signal.SIGTERM)
                proc.communicate(timeout=10)
            finally:
                if proc.poll() is None:
                    proc.send_signal(signal.SIGTERM)
                    try:
                        proc.communicate(timeout=5)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        for child_pid in (relay_pid, client_pid):
                            try:
                                os.kill(child_pid, signal.SIGKILL)
                            except ProcessLookupError:
                                pass
                        proc.communicate(timeout=5)
            origin_port = origin.port

        self.assertEqual(proc.returncode, 0)
        self._assert_all_cleaned(ports, [relay_pid, client_pid])
        assert_port_free(self, origin_port)

    def test_real_geo_demo_loopback_bindings_and_sigterm_cleanup(self):
        ports = allocate_ephemeral_ports(7)
        (
            preview_port,
            relay_port,
            socks_port,
            http_port,
            control_port,
            accel_port,
            sim_port,
        ) = ports
        env = os.environ.copy()
        env["SKYMUX_MODE"] = "geo-demo"
        proc = subprocess.Popen(
            build_supervisor_cmd(
                ports[:5],
                self.state_dir,
                binary=SKYMUX_BIN,
                startup_timeout=20.0,
                poll_interval=0.1,
                shutdown_timeout=5.0,
                preview_host="0.0.0.0",
                accel_port=accel_port,
                sim_port=sim_port,
            ),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        relay_pid = None
        client_pid = None
        origin_ports = []
        observed_child_pids = []
        try:
            wait_for_ready(proc, preview_port, timeout=20.0)
            relay_pid, client_pid = self._find_relay_and_client(proc.pid)

            # Temp dir should exist while running
            geo_dirs = list(self.state_dir.glob("skymux-geo-*"))
            self.assertEqual(len(geo_dirs), 1)

            # Verify strict 127.0.0.1 binding for relay, proxy, accelerator,
            # control, simulator, and origin cluster listeners.
            relay_listeners = get_process_listening_sockets(relay_pid)
            client_listeners = get_process_listening_sockets(client_pid)
            supervisor_listeners = get_process_listening_sockets(proc.pid)

            self.assertEqual(
                relay_listeners,
                [("127.0.0.1", relay_port)],
                f"GEO relay bound unexpected sockets: {relay_listeners}",
            )
            self.assertEqual(
                client_listeners,
                sorted([
                    ("127.0.0.1", socks_port),
                    ("127.0.0.1", http_port),
                    ("127.0.0.1", accel_port),
                    ("127.0.0.1", control_port),
                ]),
                f"GEO client bound unexpected sockets: {client_listeners}",
            )
            for ip, _p in relay_listeners + client_listeners:
                self.assertEqual(ip, "127.0.0.1")

            self.assertIn(("0.0.0.0", preview_port), supervisor_listeners)
            self.assertIn(("127.0.0.1", sim_port), supervisor_listeners)
            non_preview_supervisor = [
                (ip, p) for ip, p in supervisor_listeners if p != preview_port
            ]
            for ip, _p in non_preview_supervisor:
                self.assertEqual(
                    ip, "127.0.0.1",
                    f"GEO supervisor bound non-loopback internal socket: {non_preview_supervisor}",
                )
            origin_ports = [p for _ip, p in non_preview_supervisor if p != sim_port]
            self.assertEqual(
                len(origin_ports), 4,
                f"Expected 4 GEO origin cluster listeners, got {origin_ports}",
            )

            # Verify Preview dashboard routes work and proxy paths are rejected
            status, headers, body = raw_http_request(
                preview_port, "GET", "/health"
            )
            self.assertEqual(status, 200)
            self.assertEqual(headers.get("cache-control"), "no-store")
            self.assertEqual(json.loads(body.decode("utf-8")), {"ok": True})

            for path in ("/status", "/metrics"):
                status, headers, body = raw_http_request(
                    preview_port, "GET", path
                )
                self.assertEqual(status, 200)
                self.assertEqual(headers.get("cache-control"), "no-store")
                json.loads(body.decode("utf-8"))

            for method, target in (
                ("GET", "/proxy.pac"),
                ("GET", "/pair"),
                ("CONNECT", "example.com:443"),
                ("GET", "http://example.com/"),
            ):
                status, _, _ = raw_http_request(preview_port, method, target)
                self.assertEqual(status, 403)

            # Snapshot all children (relay, client, any in-flight curl procs)
            observed_child_pids = [
                pid for pid, _args in find_child_processes(proc.pid)
            ]

            # SIGTERM must cleanly stop relay, client, simulator, origin cluster,
            # and any background traffic generators.
            proc.send_signal(signal.SIGTERM)
            proc.communicate(timeout=15)
        finally:
            if proc.poll() is None:
                proc.send_signal(signal.SIGTERM)
                try:
                    proc.communicate(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    for child_pid in filter(None, [relay_pid, client_pid]):
                        try:
                            os.kill(child_pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                    proc.communicate(timeout=5)

        self.assertEqual(proc.returncode, 0)
        all_pids = sorted(
            set(filter(None, [relay_pid, client_pid] + observed_child_pids))
        )
        self._assert_all_cleaned(ports + origin_ports, all_pids)


def load_replit_run_module():
    """Load scripts/replit-run.py as a Python module for direct unit tests."""
    spec = importlib.util.spec_from_file_location("replit_run_unit", SCRIPT)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class ReplitRelayWsModeTests(unittest.TestCase):
    """Unit and subprocess tests for resolve_mode() and run_relay_ws()."""

    def setUp(self):
        self.mod = load_replit_run_module()
        self.tmpdir = tempfile.TemporaryDirectory(prefix="skymux-relay-ws-")
        self.base = Path(self.tmpdir.name)
        self.fake_bin = self.base / "fake-skymux"
        write_fake_skymux(self.fake_bin)
        self.argv_log = self.base / "argv.json"

    def tearDown(self):
        self.tmpdir.cleanup()

    def _clean_env(self, **overrides):
        env = os.environ.copy()
        for key in ("SKYMUX_MODE", "REPLIT_DEPLOYMENT", "SKYMUX_AUTH_TOKEN",
                    "PORT"):
            env.pop(key, None)
        env["FAKE_SKYMUX_ARGV_LOG"] = str(self.argv_log)
        env.update(overrides)
        return env

    def test_resolve_mode_explicit_values(self):
        cases = [
            ("demo", "demo"),
            ("geo-demo", "geo-demo"),
            ("relay-ws", "relay-ws"),
            ("  RELAY-WS \t\n", "relay-ws"),
            (" Geo-Demo ", "geo-demo"),
            ("DEMO", "demo"),
        ]
        for raw, expected in cases:
            with self.subTest(skymux_mode=raw):
                with mock.patch.dict(os.environ, {"SKYMUX_MODE": raw},
                                     clear=True):
                    self.assertEqual(self.mod.resolve_mode(), expected)

    def test_resolve_mode_explicit_overrides_deployment_auto_selection(self):
        with mock.patch.dict(
            os.environ,
            {
                "SKYMUX_MODE": "demo",
                "REPLIT_DEPLOYMENT": "1",
                "SKYMUX_AUTH_TOKEN": "secret-token",
            },
            clear=True,
        ):
            self.assertEqual(self.mod.resolve_mode(), "demo")

    def test_resolve_mode_replit_deployment_auto_selection(self):
        # REPLIT_DEPLOYMENT=1 with token auto-selects relay-ws
        for mode_env in ({}, {"SKYMUX_MODE": ""}, {"SKYMUX_MODE": "   "}):
            with self.subTest(mode_env=mode_env):
                env = {
                    **mode_env,
                    "REPLIT_DEPLOYMENT": "1",
                    "SKYMUX_AUTH_TOKEN": "prod-secret",
                }
                with mock.patch.dict(os.environ, env, clear=True):
                    self.assertEqual(self.mod.resolve_mode(), "relay-ws")

        # Missing or empty token falls back to demo
        for token_env in ({}, {"SKYMUX_AUTH_TOKEN": ""}):
            with self.subTest(replit_deployment="1", token_env=token_env):
                env = {"REPLIT_DEPLOYMENT": "1", **token_env}
                with mock.patch.dict(os.environ, env, clear=True):
                    self.assertEqual(self.mod.resolve_mode(), "demo")

        # Non-deployment environments stay in demo even when token is set
        for deploy_env in ({}, {"REPLIT_DEPLOYMENT": "0"},
                           {"REPLIT_DEPLOYMENT": "true"}):
            with self.subTest(deploy_env=deploy_env):
                env = {**deploy_env, "SKYMUX_AUTH_TOKEN": "dev-secret"}
                with mock.patch.dict(os.environ, env, clear=True):
                    self.assertEqual(self.mod.resolve_mode(), "demo")

        # Empty environment defaults to demo
        with mock.patch.dict(os.environ, {}, clear=True):
            self.assertEqual(self.mod.resolve_mode(), "demo")

    def test_resolve_mode_unknown_value_and_main_error(self):
        with mock.patch.dict(os.environ, {"SKYMUX_MODE": "  Invalid-Mode  "},
                             clear=True):
            self.assertEqual(self.mod.resolve_mode(), "invalid-mode")

            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                with self.assertRaises(SystemExit) as ctx:
                    self.mod.main(["--bin", str(self.fake_bin)])
            self.assertEqual(ctx.exception.code, 2)
            err_text = stderr.getvalue()
            self.assertIn("Unknown SKYMUX_MODE='invalid-mode'", err_text)
            self.assertIn("'demo'", err_text)
            self.assertIn("'geo-demo'", err_text)
            self.assertIn("'relay-ws'", err_text)

    def test_run_relay_ws_missing_or_blank_token_exits_nonzero(self):
        cases = [
            ("unset", {}),
            ("empty", {"SKYMUX_AUTH_TOKEN": ""}),
            ("spaces", {"SKYMUX_AUTH_TOKEN": "   "}),
            ("tabs_newlines", {"SKYMUX_AUTH_TOKEN": "\t\n "}),
        ]
        for label, env in cases:
            with self.subTest(token=label):
                stderr = io.StringIO()
                with mock.patch.dict(os.environ, env, clear=True):
                    with mock.patch.object(os, "execv") as execv_mock:
                        with contextlib.redirect_stderr(stderr):
                            with self.assertRaises(SystemExit) as ctx:
                                self.mod.run_relay_ws(
                                    8081, binary=self.fake_bin
                                )
                self.assertEqual(ctx.exception.code, 2)
                execv_mock.assert_not_called()
                err_text = stderr.getvalue()
                self.assertIn("SKYMUX_AUTH_TOKEN", err_text)
                self.assertIn("Replit Secrets", err_text)

    def test_run_relay_ws_configured_token_passes_expected_flags(self):
        stdout = io.StringIO()
        stderr = io.StringIO()
        with mock.patch.dict(
            os.environ,
            {"SKYMUX_AUTH_TOKEN": "  my-secret-token-123  "},
            clear=True,
        ):
            with mock.patch.object(os, "execv") as execv_mock:
                with contextlib.redirect_stdout(stdout), \
                        contextlib.redirect_stderr(stderr):
                    self.mod.run_relay_ws(8443, binary=self.fake_bin)

        execv_mock.assert_called_once_with(
            str(self.fake_bin),
            [
                str(self.fake_bin),
                "relay-ws",
                "--listen",
                "0.0.0.0:8443",
                "--auth-token",
                "my-secret-token-123",
            ],
        )
        self.assertIn("0.0.0.0:8443", stdout.getvalue())
        self.assertNotIn("my-secret-token-123", stdout.getvalue())
        self.assertEqual(stderr.getvalue(), "")

    def test_run_relay_ws_honors_custom_host(self):
        for host, expected_listen in (
            ("127.0.0.1", "127.0.0.1:8443"),
            ("::1", "[::1]:8443"),
            ("[::1]", "[::1]:8443"),
        ):
            with self.subTest(host=host):
                stdout = io.StringIO()
                stderr = io.StringIO()
                with mock.patch.dict(
                    os.environ,
                    {"SKYMUX_AUTH_TOKEN": "host-test-token"},
                    clear=True,
                ):
                    with mock.patch.object(os, "execv") as execv_mock:
                        with contextlib.redirect_stdout(stdout), \
                                contextlib.redirect_stderr(stderr):
                            self.mod.run_relay_ws(
                                8443, binary=self.fake_bin, host=host
                            )

                execv_mock.assert_called_once_with(
                    str(self.fake_bin),
                    [
                        str(self.fake_bin),
                        "relay-ws",
                        "--listen",
                        expected_listen,
                        "--auth-token",
                        "host-test-token",
                    ],
                )
                self.assertIn(expected_listen, stdout.getvalue())
                self.assertNotIn("host-test-token", stdout.getvalue())
                self.assertEqual(stderr.getvalue(), "")

    def test_subprocess_relay_ws_missing_and_blank_token_fails_safely(self):
        for label, overrides in (
            ("missing", {"SKYMUX_MODE": "relay-ws"}),
            ("blank", {"SKYMUX_MODE": "relay-ws", "SKYMUX_AUTH_TOKEN": "   "}),
            (
                "deployment_blank_token",
                {"REPLIT_DEPLOYMENT": "1", "SKYMUX_AUTH_TOKEN": "   "},
            ),
        ):
            with self.subTest(case=label):
                result = subprocess.run(
                    [
                        sys.executable,
                        str(SCRIPT),
                        "--bin",
                        str(self.fake_bin),
                        "--preview-port",
                        "5050",
                    ],
                    env=self._clean_env(**overrides),
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
                self.assertEqual(result.returncode, 2)
                self.assertIn("SKYMUX_AUTH_TOKEN", result.stderr)
                self.assertFalse(
                    self.argv_log.exists(),
                    "relay-ws binary should not be executed without a token",
                )

    def test_subprocess_relay_ws_execs_with_expected_flags(self):
        for label, overrides in (
            (
                "explicit_mode",
                {
                    "SKYMUX_MODE": "relay-ws",
                    "SKYMUX_AUTH_TOKEN": "  explicit-token  ",
                },
            ),
            (
                "deployment_auto",
                {
                    "REPLIT_DEPLOYMENT": "1",
                    "SKYMUX_AUTH_TOKEN": "deploy-token",
                },
            ),
        ):
            with self.subTest(case=label):
                if self.argv_log.exists():
                    self.argv_log.unlink()
                expected_token = overrides["SKYMUX_AUTH_TOKEN"].strip()
                result = subprocess.run(
                    [
                        sys.executable,
                        str(SCRIPT),
                        "--bin",
                        str(self.fake_bin),
                        "--preview-port",
                        "6123",
                    ],
                    env=self._clean_env(**overrides),
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
                self.assertEqual(
                    result.returncode, 0,
                    f"Unexpected failure: stderr={result.stderr!r}",
                )
                self.assertIn("0.0.0.0:6123", result.stdout)
                self.assertNotIn(expected_token, result.stdout)
                self.assertNotIn(expected_token, result.stderr)
                recorded_argv = json.loads(
                    self.argv_log.read_text(encoding="utf-8")
                )
                self.assertEqual(
                    recorded_argv,
                    [
                        "relay-ws",
                        "--listen",
                        "0.0.0.0:6123",
                        "--auth-token",
                        expected_token,
                    ],
                )

    def test_subprocess_relay_ws_honors_preview_host(self):
        for label, overrides in (
            (
                "explicit_mode",
                {
                    "SKYMUX_MODE": "relay-ws",
                    "SKYMUX_AUTH_TOKEN": "loopback-token",
                },
            ),
            (
                "deployment_auto",
                {
                    "REPLIT_DEPLOYMENT": "1",
                    "SKYMUX_AUTH_TOKEN": "deploy-loopback-token",
                },
            ),
        ):
            with self.subTest(case=label):
                if self.argv_log.exists():
                    self.argv_log.unlink()
                expected_token = overrides["SKYMUX_AUTH_TOKEN"].strip()
                result = subprocess.run(
                    [
                        sys.executable,
                        str(SCRIPT),
                        "--bin",
                        str(self.fake_bin),
                        "--preview-host",
                        "127.0.0.1",
                        "--preview-port",
                        "6124",
                    ],
                    env=self._clean_env(**overrides),
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
                self.assertEqual(
                    result.returncode, 0,
                    f"Unexpected failure: stderr={result.stderr!r}",
                )
                self.assertIn("127.0.0.1:6124", result.stdout)
                self.assertNotIn("0.0.0.0:6124", result.stdout)
                self.assertNotIn(expected_token, result.stdout)
                self.assertNotIn(expected_token, result.stderr)
                recorded_argv = json.loads(
                    self.argv_log.read_text(encoding="utf-8")
                )
                self.assertEqual(
                    recorded_argv,
                    [
                        "relay-ws",
                        "--listen",
                        "127.0.0.1:6124",
                        "--auth-token",
                        expected_token,
                    ],
                )

    def test_subprocess_unknown_mode_exits_nonzero(self):
        result = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--bin",
                str(self.fake_bin),
            ],
            env=self._clean_env(SKYMUX_MODE="bogus"),
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("Unknown SKYMUX_MODE='bogus'", result.stderr)

    def test_main_missing_binary_exits_nonzero_with_clear_message(self):
        missing_bin = self.base / "nonexistent-skymux"
        self.assertFalse(missing_bin.exists())

        for mode_env in ({}, {"SKYMUX_MODE": "relay-ws", "SKYMUX_AUTH_TOKEN": "tok"}):
            with self.subTest(mode_env=mode_env):
                stderr = io.StringIO()
                with mock.patch.dict(os.environ, mode_env, clear=True):
                    with contextlib.redirect_stderr(stderr):
                        with self.assertRaises(SystemExit) as ctx:
                            self.mod.main(["--bin", str(missing_bin)])
                self.assertEqual(ctx.exception.code, 1)
                err_text = stderr.getvalue()
                self.assertIn("Missing SkyMux release binary", err_text)
                self.assertIn(str(missing_bin), err_text)
                self.assertIn("bash scripts/replit-start.sh", err_text)

        result = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--bin",
                str(missing_bin),
            ],
            env=self._clean_env(),
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("Missing SkyMux release binary", result.stderr)
        self.assertIn(str(missing_bin), result.stderr)
        self.assertIn("bash scripts/replit-start.sh", result.stderr)

    def test_main_directory_binary_exits_nonzero_with_clear_message(self):
        dir_bin = self.base / "skymux-dir"
        dir_bin.mkdir()
        self.assertTrue(dir_bin.is_dir())

        mode_envs = (
            {},
            {"SKYMUX_MODE": "geo-demo"},
            {"SKYMUX_MODE": "relay-ws", "SKYMUX_AUTH_TOKEN": "tok"},
        )
        for mode_env in mode_envs:
            with self.subTest(in_process=True, mode_env=mode_env):
                stderr = io.StringIO()
                with mock.patch.dict(os.environ, mode_env, clear=True):
                    with contextlib.redirect_stderr(stderr):
                        with self.assertRaises(SystemExit) as ctx:
                            self.mod.main(["--bin", str(dir_bin)])
                self.assertEqual(ctx.exception.code, 1)
                err_text = stderr.getvalue()
                self.assertIn("not a regular file", err_text)
                self.assertIn(str(dir_bin), err_text)
                self.assertNotIn("Traceback", err_text)

        for mode_env in ({}, {"SKYMUX_MODE": "relay-ws", "SKYMUX_AUTH_TOKEN": "tok"}):
            with self.subTest(subprocess=True, mode_env=mode_env):
                result = subprocess.run(
                    [
                        sys.executable,
                        str(SCRIPT),
                        "--bin",
                        str(dir_bin),
                    ],
                    env=self._clean_env(**mode_env),
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
                self.assertEqual(result.returncode, 1)
                self.assertIn("not a regular file", result.stderr)
                self.assertIn(str(dir_bin), result.stderr)
                self.assertNotIn("Traceback", result.stderr)

    def test_main_non_executable_binary_exits_nonzero_with_clear_message(self):
        non_exec_bin = self.base / "non-exec-skymux"
        non_exec_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        os.chmod(non_exec_bin, 0o644)
        self.assertTrue(non_exec_bin.is_file())
        self.assertFalse(os.access(non_exec_bin, os.X_OK))

        mode_envs = (
            {},
            {"SKYMUX_MODE": "geo-demo"},
            {"SKYMUX_MODE": "relay-ws", "SKYMUX_AUTH_TOKEN": "tok"},
        )
        for mode_env in mode_envs:
            with self.subTest(in_process=True, mode_env=mode_env):
                stderr = io.StringIO()
                with mock.patch.dict(os.environ, mode_env, clear=True):
                    with contextlib.redirect_stderr(stderr):
                        with self.assertRaises(SystemExit) as ctx:
                            self.mod.main(["--bin", str(non_exec_bin)])
                self.assertEqual(ctx.exception.code, 1)
                err_text = stderr.getvalue()
                self.assertIn("not executable", err_text)
                self.assertIn(str(non_exec_bin), err_text)
                self.assertNotIn("Traceback", err_text)

        for mode_env in ({}, {"SKYMUX_MODE": "relay-ws", "SKYMUX_AUTH_TOKEN": "tok"}):
            with self.subTest(subprocess=True, mode_env=mode_env):
                result = subprocess.run(
                    [
                        sys.executable,
                        str(SCRIPT),
                        "--bin",
                        str(non_exec_bin),
                    ],
                    env=self._clean_env(**mode_env),
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
                self.assertEqual(result.returncode, 1)
                self.assertIn("not executable", result.stderr)
                self.assertIn(str(non_exec_bin), result.stderr)
                self.assertNotIn("Traceback", result.stderr)

    def test_parse_args_port_env_default_and_cli_override(self):
        with mock.patch.dict(os.environ, {}, clear=True):
            cfg = self.mod.parse_args([])
            self.assertEqual(cfg.preview_port, 5000)

        with mock.patch.dict(os.environ, {"PORT": "6234"}, clear=True):
            cfg = self.mod.parse_args([])
            self.assertEqual(cfg.preview_port, 6234)

            cfg_override = self.mod.parse_args(["--preview-port", "7345"])
            self.assertEqual(cfg_override.preview_port, 7345)

        for boundary in ("1", "65535"):
            with self.subTest(boundary=boundary):
                with mock.patch.dict(os.environ, {"PORT": boundary}, clear=True):
                    cfg = self.mod.parse_args([])
                    self.assertEqual(cfg.preview_port, int(boundary))

    def test_parse_args_invalid_port_env_exits_with_clear_error(self):
        invalid_values = ["", "   ", "abc", "5000.5", "0", "-1", "65536", "99999"]
        for raw_port in invalid_values:
            with self.subTest(port=raw_port):
                stderr = io.StringIO()
                with mock.patch.dict(os.environ, {"PORT": raw_port}, clear=True):
                    with contextlib.redirect_stderr(stderr):
                        with self.assertRaises(SystemExit) as ctx:
                            self.mod.parse_args([])
                self.assertEqual(ctx.exception.code, 2)
                err_text = stderr.getvalue()
                self.assertIn("PORT", err_text)
                self.assertIn("1", err_text)
                self.assertIn("65535", err_text)

    def test_parse_args_explicit_preview_port_ignores_invalid_port_env(self):
        env_cases = [
            {},
            {"PORT": ""},
            {"PORT": "not-a-number"},
            {"PORT": "0"},
            {"PORT": "-5"},
            {"PORT": "70000"},
        ]
        for env in env_cases:
            with self.subTest(env=env):
                with mock.patch.dict(os.environ, env, clear=True):
                    cfg = self.mod.parse_args(["--preview-port", "7345"])
                    self.assertEqual(cfg.preview_port, 7345)

        for bad_cli_port in ("0", "-1", "65536"):
            with self.subTest(bad_cli_port=bad_cli_port):
                stderr = io.StringIO()
                with mock.patch.dict(os.environ, {}, clear=True):
                    with contextlib.redirect_stderr(stderr):
                        with self.assertRaises(SystemExit) as ctx:
                            self.mod.parse_args(["--preview-port", bad_cli_port])
                self.assertEqual(ctx.exception.code, 2)
                err_text = stderr.getvalue()
                self.assertIn("--preview-port", err_text)
                self.assertIn("65535", err_text)

    def test_parse_args_rejects_invalid_ports(self):
        required_demo_flags = (
            "--preview-port",
            "--relay-port",
            "--socks-port",
            "--http-port",
            "--control-port",
        )
        for flag in required_demo_flags:
            for bad in ("0", "-1", "65536", "100000"):
                with self.subTest(mode="demo", flag=flag, value=bad):
                    stderr = io.StringIO()
                    with mock.patch.dict(os.environ, {}, clear=True):
                        with contextlib.redirect_stderr(stderr):
                            with self.assertRaises(SystemExit) as ctx:
                                self.mod.parse_args([flag, bad], mode="demo")
                    self.assertEqual(ctx.exception.code, 2)
                    err_text = stderr.getvalue()
                    self.assertIn(flag, err_text)
                    self.assertIn("1 and 65535", err_text)
                    self.assertNotIn("Traceback", err_text)

        for flag in ("--accel-port", "--sim-port"):
            for bad in ("-1", "65536", "100000"):
                with self.subTest(mode="demo", flag=flag, value=bad):
                    stderr = io.StringIO()
                    with mock.patch.dict(os.environ, {}, clear=True):
                        with contextlib.redirect_stderr(stderr):
                            with self.assertRaises(SystemExit) as ctx:
                                self.mod.parse_args([flag, bad], mode="demo")
                    self.assertEqual(ctx.exception.code, 2)
                    err_text = stderr.getvalue()
                    self.assertIn(flag, err_text)
                    self.assertIn("0 and 65535", err_text)
                    self.assertNotIn("Traceback", err_text)

        # In geo-demo mode, --preview-port is still required (1-65535), while
        # internal ports allow ephemeral 0 (0-65535).
        for bad in ("0", "-1", "65536"):
            with self.subTest(mode="geo-demo", flag="--preview-port", value=bad):
                stderr = io.StringIO()
                with mock.patch.dict(os.environ, {}, clear=True):
                    with contextlib.redirect_stderr(stderr):
                        with self.assertRaises(SystemExit) as ctx:
                            self.mod.parse_args(
                                ["--preview-port", bad], mode="geo-demo"
                            )
                self.assertEqual(ctx.exception.code, 2)
                self.assertIn("--preview-port", stderr.getvalue())
                self.assertIn("1 and 65535", stderr.getvalue())

        geo_ephemeral_flags = (
            "--relay-port",
            "--socks-port",
            "--http-port",
            "--control-port",
            "--accel-port",
            "--sim-port",
        )
        for flag in geo_ephemeral_flags:
            for bad in ("-1", "65536"):
                with self.subTest(mode="geo-demo", flag=flag, value=bad):
                    stderr = io.StringIO()
                    with mock.patch.dict(os.environ, {}, clear=True):
                        with contextlib.redirect_stderr(stderr):
                            with self.assertRaises(SystemExit) as ctx:
                                self.mod.parse_args([flag, bad], mode="geo-demo")
                    self.assertEqual(ctx.exception.code, 2)
                    self.assertIn(flag, stderr.getvalue())
                    self.assertIn("0 and 65535", stderr.getvalue())

    def test_parse_args_accepts_boundary_ports(self):
        with mock.patch.dict(os.environ, {}, clear=True):
            cfg_demo = self.mod.parse_args(
                [
                    "--preview-port", "1",
                    "--relay-port", "65535",
                    "--socks-port", "1",
                    "--http-port", "65535",
                    "--control-port", "1",
                    "--accel-port", "0",
                    "--sim-port", "65535",
                ],
                mode="demo",
            )
            self.assertEqual(cfg_demo.preview_port, 1)
            self.assertEqual(cfg_demo.relay_port, 65535)
            self.assertEqual(cfg_demo.accel_port, 0)
            self.assertEqual(cfg_demo.sim_port, 65535)

            cfg_geo = self.mod.parse_args(
                [
                    "--preview-port", "65535",
                    "--relay-port", "0",
                    "--socks-port", "0",
                    "--http-port", "0",
                    "--control-port", "0",
                    "--accel-port", "0",
                    "--sim-port", "0",
                ],
                mode="geo-demo",
            )
            self.assertEqual(cfg_geo.preview_port, 65535)
            self.assertEqual(cfg_geo.relay_port, 0)
            self.assertEqual(cfg_geo.socks_port, 0)
            self.assertEqual(cfg_geo.http_port, 0)
            self.assertEqual(cfg_geo.control_port, 0)

    def test_parse_args_rejects_non_positive_or_non_finite_timeouts(self):
        timeout_flags = (
            "--startup-timeout",
            "--poll-interval",
            "--shutdown-timeout",
        )
        bad_values = ("0", "0.0", "-0.0", "-1", "-0.5", "nan", "inf", "-inf")
        for flag in timeout_flags:
            for bad in bad_values:
                with self.subTest(flag=flag, value=bad):
                    stderr = io.StringIO()
                    with mock.patch.dict(os.environ, {}, clear=True):
                        with contextlib.redirect_stderr(stderr):
                            with self.assertRaises(SystemExit) as ctx:
                                self.mod.parse_args([f"{flag}={bad}"], mode="demo")
                    self.assertEqual(ctx.exception.code, 2)
                    err_text = stderr.getvalue()
                    self.assertIn(flag, err_text)
                    self.assertIn("positive finite", err_text)
                    self.assertNotIn("Traceback", err_text)

        with mock.patch.dict(os.environ, {}, clear=True):
            cfg = self.mod.parse_args(
                [
                    "--startup-timeout", "0.001",
                    "--poll-interval", "0.25",
                    "--shutdown-timeout", "30.5",
                ],
                mode="demo",
            )
            self.assertAlmostEqual(cfg.startup_timeout, 0.001)
            self.assertAlmostEqual(cfg.poll_interval, 0.25)
            self.assertAlmostEqual(cfg.shutdown_timeout, 30.5)

    def test_subprocess_invalid_port_env_exits_cleanly_without_traceback(self):
        for raw_port in ("", "not-a-port", "0", "65536"):
            with self.subTest(port=raw_port):
                result = subprocess.run(
                    [
                        sys.executable,
                        str(SCRIPT),
                        "--bin",
                        str(self.fake_bin),
                    ],
                    env=self._clean_env(PORT=raw_port),
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
                self.assertEqual(result.returncode, 2)
                self.assertIn("PORT", result.stderr)
                self.assertNotIn("Traceback", result.stderr)

        if self.argv_log.exists():
            self.argv_log.unlink()
        override_result = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--bin",
                str(self.fake_bin),
                "--preview-port",
                "7456",
            ],
            env=self._clean_env(
                SKYMUX_MODE="relay-ws",
                SKYMUX_AUTH_TOKEN="tok-override",
                PORT="not-a-port",
            ),
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(
            override_result.returncode, 0,
            f"Unexpected failure: stderr={override_result.stderr!r}",
        )
        recorded_argv = json.loads(self.argv_log.read_text(encoding="utf-8"))
        self.assertEqual(
            recorded_argv,
            [
                "relay-ws",
                "--listen",
                "0.0.0.0:7456",
                "--auth-token",
                "tok-override",
            ],
        )

    def test_subprocess_rejects_invalid_port_and_timeout_before_starting(self):
        for flag, bad, expected_substr in (
            ("--preview-port", "70000", "1 and 65535"),
            ("--startup-timeout", "0", "positive finite"),
        ):
            with self.subTest(flag=flag, value=bad):
                result = subprocess.run(
                    [
                        sys.executable,
                        str(SCRIPT),
                        "--bin",
                        str(self.fake_bin),
                        flag,
                        bad,
                    ],
                    env=self._clean_env(),
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
                self.assertEqual(result.returncode, 2)
                self.assertIn(flag, result.stderr)
                self.assertIn(expected_substr, result.stderr)
                self.assertNotIn("Traceback", result.stderr)

    def test_subprocess_relay_ws_uses_port_env_when_preview_port_omitted(self):
        cases = [
            (
                "default_port_when_unset",
                {"SKYMUX_MODE": "relay-ws", "SKYMUX_AUTH_TOKEN": "tok-default"},
                "5000",
            ),
            (
                "explicit_mode_port_env",
                {
                    "SKYMUX_MODE": "relay-ws",
                    "SKYMUX_AUTH_TOKEN": "tok-port",
                    "PORT": "6432",
                },
                "6432",
            ),
            (
                "deployment_auto_port_env",
                {
                    "REPLIT_DEPLOYMENT": "1",
                    "SKYMUX_AUTH_TOKEN": "tok-deploy-port",
                    "PORT": "8765",
                },
                "8765",
            ),
        ]
        for label, overrides, expected_port in cases:
            with self.subTest(case=label):
                if self.argv_log.exists():
                    self.argv_log.unlink()
                expected_token = overrides["SKYMUX_AUTH_TOKEN"].strip()
                result = subprocess.run(
                    [
                        sys.executable,
                        str(SCRIPT),
                        "--bin",
                        str(self.fake_bin),
                    ],
                    env=self._clean_env(**overrides),
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
                self.assertEqual(
                    result.returncode, 0,
                    f"Unexpected failure: stderr={result.stderr!r}",
                )
                self.assertIn(f"0.0.0.0:{expected_port}", result.stdout)
                self.assertNotIn(expected_token, result.stdout)
                self.assertNotIn(expected_token, result.stderr)
                recorded_argv = json.loads(
                    self.argv_log.read_text(encoding="utf-8")
                )
                self.assertEqual(
                    recorded_argv,
                    [
                        "relay-ws",
                        "--listen",
                        f"0.0.0.0:{expected_port}",
                        "--auth-token",
                        expected_token,
                    ],
                )

    def test_main_catches_runtime_error_from_mode_runners(self):
        cases = (
            ("demo", {}, "run", "A SkyMux service stopped unexpectedly"),
            ("geo-demo", {"SKYMUX_MODE": "geo-demo"}, "run_geo_demo", "SkyMux exited with code 2"),
        )
        for label, mode_env, runner_name, error_message in cases:
            with self.subTest(mode=label):
                stderr = io.StringIO()
                with mock.patch.dict(os.environ, mode_env, clear=True):
                    with mock.patch.object(
                        self.mod,
                        runner_name,
                        side_effect=RuntimeError(error_message),
                    ):
                        with contextlib.redirect_stderr(stderr):
                            with self.assertRaises(SystemExit) as ctx:
                                self.mod.main(["--bin", str(self.fake_bin)])
                self.assertEqual(ctx.exception.code, 1)
                err_text = stderr.getvalue()
                self.assertIn(error_message, err_text)
                self.assertNotIn("Traceback", err_text)
                self.assertNotIn("RuntimeError", err_text)
                self.assertEqual(
                    len(err_text.strip().splitlines()),
                    1,
                    f"Expected a single-line error, got: {err_text!r}",
                )

    def test_main_catches_called_process_error_and_os_error_from_mode_runners(self):
        cases = (
            (
                "demo_keygen_exit",
                {},
                "run",
                subprocess.CalledProcessError(2, [str(self.fake_bin), "keygen", "--out-dir", "/tmp/pki"]),
                "keygen",
                "exit code 2",
                "CalledProcessError",
            ),
            (
                "geo_demo_keygen_signal",
                {"SKYMUX_MODE": "geo-demo"},
                "run_geo_demo",
                subprocess.CalledProcessError(-9, [str(self.fake_bin), "keygen"]),
                "keygen",
                "signal 9",
                "CalledProcessError",
            ),
            (
                "demo_permission_error",
                {},
                "run",
                PermissionError(13, "Permission denied", "/tmp/locked-state"),
                "Permission denied",
                "/tmp/locked-state",
                "PermissionError",
            ),
            (
                "geo_demo_socket_bind_error",
                {"SKYMUX_MODE": "geo-demo"},
                "run_geo_demo",
                OSError(98, "Address already in use"),
                "Address already in use",
                "SkyMux startup failed",
                "OSError",
            ),
            (
                "relay_ws_exec_os_error",
                {"SKYMUX_MODE": "relay-ws", "SKYMUX_AUTH_TOKEN": "tok-err"},
                "run_relay_ws",
                OSError(8, "Exec format error", str(self.fake_bin)),
                "Exec format error",
                str(self.fake_bin),
                "OSError",
            ),
        )
        for label, mode_env, runner_name, exc, expected_a, expected_b, forbidden_cls in cases:
            with self.subTest(case=label):
                stderr = io.StringIO()
                with mock.patch.dict(os.environ, mode_env, clear=True):
                    with mock.patch.object(
                        self.mod,
                        runner_name,
                        side_effect=exc,
                    ):
                        with contextlib.redirect_stderr(stderr):
                            with self.assertRaises(SystemExit) as ctx:
                                self.mod.main(["--bin", str(self.fake_bin)])
                self.assertEqual(ctx.exception.code, 1)
                err_text = stderr.getvalue()
                self.assertIn(expected_a, err_text)
                self.assertIn(expected_b, err_text)
                self.assertNotIn("Traceback", err_text)
                self.assertNotIn(forbidden_cls, err_text)
                self.assertEqual(
                    len(err_text.strip().splitlines()),
                    1,
                    f"Expected a single-line error, got: {err_text!r}",
                )

    def test_subprocess_keygen_failure_exits_nonzero_without_traceback(self):
        failing_keygen_bin = self.base / "failing-keygen-skymux"
        failing_keygen_bin.write_text(
            "#!/bin/sh\nif [ \"$1\" = \"keygen\" ]; then exit 7; fi\nexit 0\n",
            encoding="utf-8",
        )
        os.chmod(failing_keygen_bin, 0o755)
        state_dir = self.base / "keygen-fail-state"

        for mode_label, extra_env in (("demo", {}), ("geo-demo", {"SKYMUX_MODE": "geo-demo"})):
            with self.subTest(mode=mode_label):
                ports = allocate_ephemeral_ports(5)
                result = subprocess.run(
                    [
                        sys.executable,
                        str(SCRIPT),
                        "--bin",
                        str(failing_keygen_bin),
                        "--preview-host",
                        "127.0.0.1",
                        "--preview-port",
                        str(ports[0]),
                        "--relay-port",
                        str(ports[1]),
                        "--socks-port",
                        str(ports[2]),
                        "--http-port",
                        str(ports[3]),
                        "--control-port",
                        str(ports[4]),
                        "--state-dir",
                        str(state_dir),
                    ],
                    env=self._clean_env(**extra_env),
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
                self.assertEqual(result.returncode, 1)
                self.assertIn("keygen", result.stderr)
                self.assertIn("7", result.stderr)
                self.assertNotIn("Traceback", result.stderr)
                self.assertNotIn("CalledProcessError", result.stderr)
                self.assertEqual(
                    len(result.stderr.strip().splitlines()),
                    1,
                    f"Expected a single-line error, got: {result.stderr!r}",
                )

    def test_subprocess_unwritable_state_dir_exits_nonzero_without_traceback(self):
        file_as_dir = self.base / "state-dir-is-file"
        file_as_dir.write_text("not a directory\n", encoding="utf-8")

        cases = [("file_path", file_as_dir)]
        readonly_dir = None
        if hasattr(os, "geteuid") and os.geteuid() != 0:
            readonly_dir = self.base / "readonly-state-dir"
            readonly_dir.mkdir()
            os.chmod(readonly_dir, 0o555)
            cases.append(("readonly_dir", readonly_dir))

        try:
            for case_label, bad_state_dir in cases:
                for mode_label, extra_env in (("demo", {}), ("geo-demo", {"SKYMUX_MODE": "geo-demo"})):
                    with self.subTest(case=case_label, mode=mode_label):
                        ports = allocate_ephemeral_ports(5)
                        result = subprocess.run(
                            [
                                sys.executable,
                                str(SCRIPT),
                                "--bin",
                                str(self.fake_bin),
                                "--preview-host",
                                "127.0.0.1",
                                "--preview-port",
                                str(ports[0]),
                                "--relay-port",
                                str(ports[1]),
                                "--socks-port",
                                str(ports[2]),
                                "--http-port",
                                str(ports[3]),
                                "--control-port",
                                str(ports[4]),
                                "--state-dir",
                                str(bad_state_dir),
                            ],
                            env=self._clean_env(**extra_env),
                            capture_output=True,
                            text=True,
                            timeout=10,
                        )
                        self.assertEqual(result.returncode, 1)
                        self.assertIn("SkyMux startup failed", result.stderr)
                        self.assertNotIn("Traceback", result.stderr)
                        self.assertNotIn("PermissionError", result.stderr)
                        self.assertNotIn("FileExistsError", result.stderr)
                        self.assertEqual(
                            len(result.stderr.strip().splitlines()),
                            1,
                            f"Expected a single-line error, got: {result.stderr!r}",
                        )
        finally:
            if readonly_dir is not None and readonly_dir.exists():
                os.chmod(readonly_dir, 0o755)


class TestPythonPreviewDisclosureHardening(unittest.TestCase):
    """Verify deployment exposure limits and SKYMUX_CONTROL_TOKEN auth on PreviewServer."""

    def _start_stub_control(self, expected_token=None):
        class ControlHandler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                self._handle()

            def do_POST(self):
                self._handle()

            def _handle(self):
                if expected_token and self.path not in ("/", "/index.html", "/health"):
                    auth = self.headers.get("Authorization", "")
                    if auth != f"Bearer {expected_token}":
                        body = b'{"error":"unauthorized"}\n'
                        self.send_response(401)
                        self.send_header("Content-Type", "application/json")
                        self.send_header("Content-Length", str(len(body)))
                        self.end_headers()
                        self.wfile.write(body)
                        return
                body = json.dumps({"ok": True, "path": self.path}).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_args):
                pass

        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), ControlHandler)
        t = threading.Thread(target=srv.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        t.start()
        return srv, srv.server_address[1]

    def test_deployment_mode_blocks_telemetry_and_diagnostics(self):
        mod = load_replit_run_module()
        ctrl_srv, ctrl_port = self._start_stub_control()
        gw = mod.PreviewServer(
            ("127.0.0.1", 0),
            mod.Preview,
            control_port=ctrl_port,
            is_deployment=True,
            control_auth_token="",
        )
        gw_thread = threading.Thread(target=gw.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        gw_thread.start()
        gw_port = gw.server_address[1]
        try:
            for path in ("/", "/index.html", "/health"):
                conn = http.client.HTTPConnection("127.0.0.1", gw_port, timeout=5)
                conn.request("GET", path)
                self.assertEqual(conn.getresponse().status, 200, path)
                conn.close()
            for method, path in (
                ("GET", "/status"),
                ("GET", "/metrics"),
                ("GET", "/diagnostics/bundle"),
                ("POST", "/diagnostics/probe?rounds=3"),
            ):
                conn = http.client.HTTPConnection("127.0.0.1", gw_port, timeout=5)
                conn.request(method, path)
                self.assertEqual(conn.getresponse().status, 403, f"{method} {path}")
                conn.close()
        finally:
            gw.shutdown()
            gw.server_close()
            ctrl_srv.shutdown()
            ctrl_srv.server_close()

    def test_control_token_enforced_and_forwarded_in_dev_preview(self):
        mod = load_replit_run_module()
        token = "py-preview-secret"
        ctrl_srv, ctrl_port = self._start_stub_control(expected_token=token)
        gw = mod.PreviewServer(
            ("127.0.0.1", 0),
            mod.Preview,
            control_port=ctrl_port,
            is_deployment=False,
            control_auth_token=token,
        )
        gw_thread = threading.Thread(target=gw.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        gw_thread.start()
        gw_port = gw.server_address[1]
        try:
            for path in ("/status", "/metrics", "/diagnostics/bundle"):
                conn = http.client.HTTPConnection("127.0.0.1", gw_port, timeout=5)
                conn.request("GET", path)
                self.assertEqual(conn.getresponse().status, 401, f"unauth {path}")
                conn.close()

                conn = http.client.HTTPConnection("127.0.0.1", gw_port, timeout=5)
                conn.request("GET", path, headers={"Authorization": "Bearer wrong"})
                self.assertEqual(conn.getresponse().status, 401, f"wrong {path}")
                conn.close()

                conn = http.client.HTTPConnection("127.0.0.1", gw_port, timeout=5)
                conn.request("GET", path, headers={"Authorization": f"Bearer {token}"})
                self.assertEqual(conn.getresponse().status, 200, f"authed {path}")
                conn.close()
        finally:
            gw.shutdown()
            gw.server_close()
            ctrl_srv.shutdown()
            ctrl_srv.server_close()


if __name__ == "__main__":
    unittest.main(verbosity=2)
