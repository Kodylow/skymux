#!/usr/bin/env python3
"""Run the existing SkyMux dashboard with a local, authenticated mTLS pool.

The public preview forwards only known dashboard endpoints. Custom diagnostic
targets, proxying, pairing, and arbitrary URLs are deliberately not exposed.
"""
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import signal
import socket
import subprocess
import tempfile
import threading
import time
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/release/skymux"
READ_PATHS = {"/", "/index.html", "/health", "/status", "/metrics",
              "/diagnostics/bundle"}


class Preview(BaseHTTPRequestHandler):
    def do_GET(self):
        self.forward()

    def do_POST(self):
        self.forward()

    def forward(self):
        target = urlsplit(self.path)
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
        connection = http.client.HTTPConnection("127.0.0.1", 19840, timeout=60)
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


def main():
    processes = []
    stop = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: stop.set())
    signal.signal(signal.SIGINT, lambda *_: stop.set())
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
                "--control-listen", "127.0.0.1:19840",
            ])
            processes.append(client)
            wait_port(19840, client)
            server = ThreadingHTTPServer(("0.0.0.0", 5000), Preview)
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            print("SkyMux Preview :5000 — LOCAL demo, not a satellite link. "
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


if __name__ == "__main__":
    main()
