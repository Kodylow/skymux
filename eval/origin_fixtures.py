#!/usr/bin/env python3
"""
Deterministic local HTTPS origin fixtures for the outside judge.
Generates a local CA + server certificate for 127.0.0.1 / localhost so curl
verifies genuine end-to-end TLS certificates without external network flakiness.
"""
import asyncio
import hashlib
import os
import ssl
import subprocess
import tempfile
from typing import Dict, List, Tuple


def generate_test_pki(out_dir: str) -> Tuple[str, str, str]:
    ca_key = os.path.join(out_dir, "ca.key")
    ca_crt = os.path.join(out_dir, "ca.crt")
    srv_key = os.path.join(out_dir, "server.key")
    srv_csr = os.path.join(out_dir, "server.csr")
    srv_crt = os.path.join(out_dir, "server.crt")
    ext_cfg = os.path.join(out_dir, "ext.cnf")

    with open(ext_cfg, "w") as f:
        f.write(
            "subjectAltName=DNS:localhost,IP:127.0.0.1\n"
            "extendedKeyUsage=serverAuth\n"
        )

    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1",
         "-nodes", "-keyout", ca_key, "-out", ca_crt, "-days", "7",
         "-subj", "/CN=SkyMuxEvalCA"],
        check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    subprocess.run(
        ["openssl", "req", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1",
         "-nodes", "-keyout", srv_key, "-out", srv_csr,
         "-subj", "/CN=localhost"],
        check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    subprocess.run(
        ["openssl", "x509", "-req", "-in", srv_csr, "-CA", ca_crt, "-CAkey", ca_key,
         "-CAcreateserial", "-out", srv_crt, "-days", "7", "-extfile", ext_cfg],
        check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    return ca_crt, srv_crt, srv_key


def make_payload(seed_tag: str, size_bytes: int, compressible: bool = True) -> bytes:
    if compressible:
        base = (f'{{"origin":"{seed_tag}","status":"ok","items":['
                + ",".join(f'{{"id":{i},"title":"Flight telemetry record {i} for {seed_tag}"}}' for i in range(40))
                + "]}\n").encode()
        rep = (size_bytes // len(base)) + 1
        return (base * rep)[:size_bytes]
    else:
        # High-entropy incompressible payload (like already-compressed image/zip/mp4)
        out = bytearray()
        ctr = 0
        while len(out) < size_bytes:
            out.extend(hashlib.sha256(f"{seed_tag}:{ctr}".encode()).digest())
            ctr += 1
        return bytes(out[:size_bytes])


class OriginCluster:
    """Runs N local HTTPS servers on ephemeral localhost ports."""

    def __init__(self, srv_crt: str, srv_key: str):
        self.ssl_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self.ssl_ctx.load_cert_chain(srv_crt, srv_key)
        self.servers: List[asyncio.AbstractServer] = []
        self.ports: List[int] = []
        self.payloads: Dict[str, bytes] = {
            "/tiny": make_payload("tiny", 512, True),
            "/api": make_payload("api", 4096, True),
            "/html": make_payload("html", 32768, True),
            "/repo": make_payload("repo", 96000, True),
            "/asset": make_payload("asset", 240000, False),
            "/bulk1m": make_payload("bulk1m", 1_048_576, False),
            "/bulk15m": make_payload("bulk15m", 1_572_864, False),
        }

    async def start(self, count: int = 8) -> List[int]:
        for _ in range(count):
            srv = await asyncio.start_server(self._handle, "127.0.0.1", 0, ssl=self.ssl_ctx)
            self.servers.append(srv)
            self.ports.append(srv.sockets[0].getsockname()[1])
        return self.ports

    async def stop(self):
        for srv in self.servers:
            srv.close()
            await srv.wait_closed()

    async def _handle(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
        try:
            req_line = await asyncio.wait_for(reader.readline(), timeout=15.0)
            if not req_line:
                return
            parts = req_line.decode("latin-1", errors="replace").split()
            path = parts[1] if len(parts) >= 2 else "/tiny"
            # Drain request headers
            while True:
                hl = await asyncio.wait_for(reader.readline(), timeout=15.0)
                if hl in (b"\r\n", b"\n", b""):
                    break
            body = self.payloads.get(path, self.payloads["/api"])
            header = (
                f"HTTP/1.1 200 OK\r\n"
                f"Content-Type: application/octet-stream\r\n"
                f"Content-Length: {len(body)}\r\n"
                f"Connection: close\r\n\r\n"
            ).encode()
            writer.write(header)
            # Stream in 32KB slices so slow readers apply real TCP backpressure
            for i in range(0, len(body), 32768):
                writer.write(body[i : i + 32768])
                await writer.drain()
        except Exception:
            pass
        finally:
            try:
                writer.close()
            except Exception:
                pass
