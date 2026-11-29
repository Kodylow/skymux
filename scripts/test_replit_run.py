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
- No orphan processes or lingering listening sockets after failure or restart

All test listeners bind strictly to ephemeral loopback (127.0.0.1) ports.
"""
import importlib.util
import json
import os
from pathlib import Path
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import textwrap
import threading
import time
import unittest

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


def raw_http_request(port, method, target, timeout=5.0):
    """Send a raw HTTP/1.1 request and return (status_code, headers_dict, body)."""
    req = (
        f"{method} {target} HTTP/1.1\r\n"
        f"Host: 127.0.0.1:{port}\r\n"
        f"Connection: close\r\n"
        f"\r\n"
    ).encode("ascii")
    with socket.create_connection(("127.0.0.1", port), timeout=timeout) as sock:
        sock.settimeout(timeout)
        sock.sendall(req)
        chunks = []
        while True:
            data = sock.recv(4096)
            if not data:
                break
            chunks.append(data)
    raw = b"".join(chunks)
    header_blob, _, body = raw.partition(b"\r\n\r\n")
    lines = header_blob.decode("iso-8859-1").split("\r\n")
    status_code = int(lines[0].split(" ", 2)[1])
    headers = {}
    for line in lines[1:]:
        if ":" in line:
            k, v = line.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    return status_code, headers, body


def build_supervisor_cmd(ports, state_dir, binary=SKYMUX_BIN,
                         startup_timeout=10.0, poll_interval=0.1,
                         shutdown_timeout=3.0):
    preview_port, relay_port, socks_port, http_port, control_port = ports
    return [
        sys.executable,
        str(SCRIPT),
        "--bin", str(binary),
        "--preview-host", "127.0.0.1",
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
        pki_dirs = list(self.state_dir.glob("skymux-pki-*"))
        self.assertEqual(
            pki_dirs, [],
            f"Temporary PKI directory not cleaned up: {pki_dirs}",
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

    def test_keygen_startup_failure_cleans_up_pki(self):
        ports = allocate_ephemeral_ports(5)
        result = subprocess.run(
            build_supervisor_cmd(ports, self.state_dir, binary=self.fake_bin),
            env=self._env(FAKE_SKYMUX_KEYGEN_MODE="fail"),
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertNotEqual(result.returncode, 0)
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

    def _start_real(self, ports):
        proc = subprocess.Popen(
            build_supervisor_cmd(
                ports, self.state_dir, binary=SKYMUX_BIN,
                startup_timeout=15.0, poll_interval=0.1, shutdown_timeout=5.0,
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
        pki_dirs = list(self.state_dir.glob("skymux-pki-*"))
        self.assertEqual(
            pki_dirs, [],
            f"Temporary PKI directory leaked: {pki_dirs}",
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


if __name__ == "__main__":
    unittest.main(verbosity=2)
