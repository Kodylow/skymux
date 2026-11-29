#!/usr/bin/env python3
"""
Security & Resilience Gate for SkyMux:
  1. mTLS enforcement: client with untrusted CA is rejected by relay.
  2. Default-deny SSRF/egress policy: relay without --allow-loopback rejects 127.0.0.1.
  3. End-to-end TLS verification: curl --cacert verifies origin certificate through SOCKS5 & HTTP CONNECT.
  4. Doctor & Live Telemetry API: skymux doctor reports real RTT & OS congestion controller; /status returns live pool JSON.
"""
import asyncio
import json
import os
import socket
import subprocess
import tempfile
import time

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


async def main():
    bin_path = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "target", "release", "skymux")
    with tempfile.TemporaryDirectory(prefix="skymux-sec-") as td:
        pki_good = os.path.join(td, "pki_good")
        pki_rogue = os.path.join(td, "pki_rogue")
        subprocess.run([bin_path, "keygen", "--out-dir", pki_good, "--san", "127.0.0.1", "--san", "localhost"], check=True, stdout=subprocess.DEVNULL)
        subprocess.run([bin_path, "keygen", "--out-dir", pki_rogue, "--san", "127.0.0.1", "--san", "localhost"], check=True, stdout=subprocess.DEVNULL)

        ca_crt, srv_crt, srv_key = generate_test_pki(td)
        cluster = OriginCluster(srv_crt, srv_key)
        origin_ports = await cluster.start(count=1)
        oport = origin_ports[0]

        procs = []
        try:
            # --- Check 1 & 2: Strict relay (no --allow-loopback) ---
            strict_port = free_port()
            strict_relay = subprocess.Popen([
                bin_path, "relay",
                "--listen", f"127.0.0.1:{strict_port}",
                "--ca-cert", os.path.join(pki_good, "ca.crt"),
                "--cert", os.path.join(pki_good, "relay.crt"),
                "--key", os.path.join(pki_good, "relay.key"),
            ], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            procs.append(strict_relay)
            assert await wait_port(strict_port), "strict relay did not start"

            # 1. Rogue client (different CA) must fail doctor mTLS handshake
            rogue = subprocess.run([
                bin_path, "doctor",
                "--relay", f"127.0.0.1:{strict_port}",
                "--server-name", "localhost",
                "--ca-cert", os.path.join(pki_good, "ca.crt"),
                "--cert", os.path.join(pki_rogue, "client.crt"),
                "--key", os.path.join(pki_rogue, "client.key"),
            ], capture_output=True, text=True)
            assert rogue.returncode != 0, "FAIL: untrusted client cert was accepted!"
            print("SEC 1 (mTLS rejects untrusted client cert): PASS")

            # 2. Good client against strict relay must be blocked from reaching 127.0.0.1 (SSRF guard)
            socks_strict = free_port()
            http_strict = free_port()
            cli_strict = subprocess.Popen([
                bin_path, "client",
                "--relay", f"127.0.0.1:{strict_port}",
                "--server-name", "localhost",
                "--ca-cert", os.path.join(pki_good, "ca.crt"),
                "--cert", os.path.join(pki_good, "client.crt"),
                "--key", os.path.join(pki_good, "client.key"),
                "--carriers", "2",
                "--socks-listen", f"127.0.0.1:{socks_strict}",
                "--http-listen", f"127.0.0.1:{http_strict}",
            ], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            procs.append(cli_strict)
            assert await wait_port(socks_strict)
            await asyncio.sleep(0.3)

            ssrf = subprocess.run([
                "curl", "-sS", "--cacert", ca_crt, "--max-time", "5",
                "--proxy", f"socks5h://127.0.0.1:{socks_strict}",
                f"https://127.0.0.1:{oport}/tiny",
            ], capture_output=True, text=True)
            assert ssrf.returncode != 0, "FAIL: strict relay allowed loopback SSRF!"
            print("SEC 2 (default-deny SSRF/loopback egress guard): PASS")

            # --- Check 3 & 4: Loopback-enabled relay for E2E TLS + doctor + /status telemetry ---
            open_port = free_port()
            open_relay = subprocess.Popen([
                bin_path, "relay",
                "--listen", f"127.0.0.1:{open_port}",
                "--ca-cert", os.path.join(pki_good, "ca.crt"),
                "--cert", os.path.join(pki_good, "relay.crt"),
                "--key", os.path.join(pki_good, "relay.key"),
                "--allow-loopback",
            ], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            procs.append(open_relay)
            assert await wait_port(open_port)

            doc = subprocess.run([
                bin_path, "doctor",
                "--relay", f"127.0.0.1:{open_port}",
                "--server-name", "localhost",
                "--ca-cert", os.path.join(pki_good, "ca.crt"),
                "--cert", os.path.join(pki_good, "client.crt"),
                "--key", os.path.join(pki_good, "client.key"),
            ], capture_output=True, text=True, check=True)
            doc_json = json.loads(doc.stdout)
            assert doc_json["ok"] is True
            print(f"SEC 3 (skymux doctor mTLS + honest CC report): PASS (cc={doc_json['socket_tuning']['congestion_control']}, ping_ms={doc_json['frame_ping_rtt_ms']})")

            socks_ok = free_port()
            http_ok = free_port()
            ctrl_ok = free_port()
            cli_ok = subprocess.Popen([
                bin_path, "client",
                "--relay", f"127.0.0.1:{open_port}",
                "--server-name", "localhost",
                "--ca-cert", os.path.join(pki_good, "ca.crt"),
                "--cert", os.path.join(pki_good, "client.crt"),
                "--key", os.path.join(pki_good, "client.key"),
                "--carriers", "4",
                "--socks-listen", f"127.0.0.1:{socks_ok}",
                "--http-listen", f"127.0.0.1:{http_ok}",
                "--control-listen", f"127.0.0.1:{ctrl_ok}",
            ], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            procs.append(cli_ok)
            assert await wait_port(socks_ok) and await wait_port(ctrl_ok)
            await asyncio.sleep(0.35)

            # E2E TLS through SOCKS5 and HTTP CONNECT (use async subprocess so OriginCluster event loop stays live!)
            for label, proxy in [("SOCKS5", f"socks5h://127.0.0.1:{socks_ok}"), ("HTTP CONNECT", f"http://127.0.0.1:{http_ok}")]:
                proc = await asyncio.create_subprocess_exec(
                    "curl", "-sS", "--cacert", ca_crt, "--max-time", "5",
                    "--proxy", proxy, f"https://127.0.0.1:{oport}/api",
                    stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
                )
                out_b, err_b = await proc.communicate()
                assert proc.returncode == 0, f"{label} failed: {err_b.decode()}"
                assert '"origin":"api"' in out_b.decode(), f"unexpected body over {label}"
            print("SEC 4 (E2E TLS verified over SOCKS5 & HTTP CONNECT): PASS")

            # Live JSON telemetry API
            proc = await asyncio.create_subprocess_exec(
                "curl", "-sS", f"http://127.0.0.1:{ctrl_ok}/status",
                stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
            )
            out_b, err_b = await proc.communicate()
            assert proc.returncode == 0, f"/status failed: {err_b.decode()}"
            st_json = json.loads(out_b.decode())
            assert st_json["live_carriers"] == 4 and st_json["total_streams_opened"] >= 2
            print(f"SEC 5 (live JSON telemetry /status): PASS (live={st_json['live_carriers']}/4, streams={st_json['total_streams_opened']})")
        finally:
            for p in procs:
                p.terminate()
            for p in procs:
                try:
                    p.wait(timeout=2)
                except Exception:
                    p.kill()
            await cluster.stop()


if __name__ == "__main__":
    asyncio.run(main())
