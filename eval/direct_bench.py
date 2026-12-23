#!/usr/bin/env python3
"""Measure Direct Mode against no Skymux on an emulated satellite link.

Real kernel TCP runs in two network namespaces joined by two TUN devices. This
script carries every packet between them, adding delay and dropping packets, so
lost SYNs, kernel retransmits and resets behave as they do on a real link.

Needs Linux, root and Python 3.12+. Nothing leaves the machine.

    cargo build --release -p skymux-client --example direct_proxy
    sudo python3 eval/direct_bench.py after=target/release/examples/direct_proxy

Pass several name=path pairs to compare builds in one run.
"""

import argparse
import asyncio
import ctypes
import fcntl
import heapq
import json
import os
import random
import select
import signal
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor

CLIENT4, DNS4 = "45.0.0.1", "45.1.0.53"
SERVERS4 = [f"45.1.0.{i}" for i in range(1, 5)]
DEAD4 = ["45.1.9.1", "45.1.9.2"]  # routed over the link, but no host answers
CLIENT6, SERVER6 = "2a00:1::1", "2a00:1::2"
DEAD6 = ["2a00:1::dead", "2a00:1::beef"]
PORT = 80

# name prefix -> (A answers, AAAA answers)
ZONES = {
    "one": (SERVERS4[:1], []),
    "dead2": (DEAD4 + SERVERS4[:1], []),
    "badv6": (SERVERS4[:1], DEAD6),
}


def ioctl_ifreq(sock, req, name, payload):
    fcntl.ioctl(sock, req, struct.pack("16s", name.encode()) + payload.ljust(24, b"\0"))


def sockaddr4(ip):
    return struct.pack("=HH4s8x", socket.AF_INET, 0, socket.inet_aton(ip))


def has_ipv6():
    return os.path.exists("/proc/net/if_inet6")


def new_namespace(tun, addrs4, addr6):
    """Enter a fresh network namespace and return its TUN fd."""
    os.unshare(os.CLONE_NEWNET)
    fd = os.open("/dev/net/tun", os.O_RDWR | os.O_NONBLOCK)
    fcntl.ioctl(fd, 0x400454CA, struct.pack("16sH22x", tun.encode(), 0x1001))
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        for i, ip in enumerate(addrs4):
            name = f"{tun}:{i}" if i else tun
            ioctl_ifreq(s, 0x8916, name, sockaddr4(ip))
            ioctl_ifreq(s, 0x891C, name, sockaddr4("255.0.0.0"))
        for name in ("lo", tun):
            ioctl_ifreq(s, 0x8914, name, struct.pack("H", 0x41))
        ioctl_ifreq(s, 0x8922, tun, struct.pack("i", 1400))
        idx = socket.if_nametoindex(tun)
    if not has_ipv6():
        return fd
    with socket.socket(socket.AF_INET6, socket.SOCK_DGRAM) as s:
        # IFA_F_NODAD is not reachable by ioctl, so wait out duplicate detection.
        fcntl.ioctl(s, 0x8916, socket.inet_pton(socket.AF_INET6, addr6) + struct.pack("Ii", 64, idx))
    return fd


class Link(threading.Thread):
    """Carries packets between two TUN fds with delay and independent loss."""

    def __init__(self, a, b):
        super().__init__(daemon=True)
        self.fds = {a: b, b: a}
        self.client_fd = a
        self.configure(0, 0)

    def configure(self, rtt_ms, loss, seed=1):
        self.delay, self.loss, self.rng = rtt_ms / 2000, loss, random.Random(seed)
        self.syns = 0

    def run(self):
        queue, seq = [], 0
        poll = select.poll()
        for fd in self.fds:
            poll.register(fd, select.POLLIN)
        while True:
            now = time.monotonic()
            while queue and queue[0][0] <= now:
                _, _, out, pkt = heapq.heappop(queue)
                try:
                    os.write(out, pkt)
                except OSError:
                    pass
            wait = 50 if not queue else max(0, (queue[0][0] - now) * 1000)
            for fd, _ in poll.poll(wait):
                while True:
                    try:
                        pkt = os.read(fd, 2048)
                    except BlockingIOError:
                        break
                    v4 = pkt[0] >> 4 == 4
                    proto, l4 = (pkt[9], 20) if v4 else (pkt[6], 40)
                    if fd == self.client_fd and proto == 6 and pkt[l4 + 13] & 0x12 == 0x02:
                        self.syns += 1
                    if self.rng.random() < self.loss:
                        continue
                    seq += 1
                    heapq.heappush(queue, (time.monotonic() + self.delay, seq, self.fds[fd], pkt))


def dns_reply(q):
    end = 12
    labels = []
    while q[end]:
        labels.append(q[end + 1 : end + 1 + q[end]].decode())
        end += q[end] + 1
    qtype = struct.unpack("!H", q[end + 1 : end + 3])[0]
    a, aaaa = ZONES.get(labels[0].split("-")[0], ([], []))
    fam, ips = (socket.AF_INET, a) if qtype == 1 else (socket.AF_INET6, aaaa if qtype == 28 else [])
    out = q[:2] + struct.pack("!HHHHH", 0x8180, 1, len(ips), 0, 0) + q[12 : end + 5]
    for ip in ips:
        raw = socket.inet_pton(fam, ip)
        out += struct.pack("!HHHIH", 0xC00C, qtype, 1, 60, len(raw)) + raw
    return out


def serve():
    async def handle(r, w):
        try:
            while await r.readuntil(b"\r\n\r\n"):
                w.write(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                await w.drain()
        except (asyncio.IncompleteReadError, ConnectionError):
            pass
        finally:
            w.close()

    class Dns(asyncio.DatagramProtocol):
        def connection_made(self, t):
            self.t = t

        def datagram_received(self, data, addr):
            self.t.sendto(dns_reply(data), addr)

    async def main():
        loop = asyncio.get_running_loop()
        await loop.create_datagram_endpoint(Dns, local_addr=(DNS4, 53))
        srv = await asyncio.start_server(handle, None, PORT, backlog=4096)
        await srv.serve_forever()

    asyncio.run(main())


async def request(r, w):
    w.write(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
    head = await r.readuntil(b"\r\n\r\n")
    assert b" 200 " in head
    await r.readexactly(2)


class Plain:
    """No Skymux: `browser` races IPv6 and IPv4 (RFC 8305); `simple` tries addresses in order."""

    def __init__(self, browser):
        self.browser, self.cache = browser, {}

    async def connect(self, host):
        loop = asyncio.get_running_loop()
        if host not in self.cache:  # stands in for the OS cache; TTLs never expire in a run
            self.cache[host] = loop.create_task(loop.getaddrinfo(host, PORT, type=socket.SOCK_STREAM))
        infos = await self.cache[host]
        if self.browser:
            v6 = [i for i in infos if i[0] == socket.AF_INET6]
            v4 = [i for i in infos if i[0] == socket.AF_INET]
            order = [i for p in zip(v6, v4) for i in p] + v6[len(v4) :] + v4[len(v6) :]
            return await self.race(order)
        for info in infos:
            try:
                return await asyncio.open_connection(info[4][0], PORT)
            except OSError:
                pass
        raise OSError("all addresses failed")

    async def race(self, order):
        loop, tasks = asyncio.get_running_loop(), set()
        try:
            for i, info in enumerate(order):
                tasks.add(loop.create_task(asyncio.open_connection(info[4][0], PORT)))
                last = i == len(order) - 1
                done, _ = await asyncio.wait(tasks, timeout=None if last else 0.25, return_when="FIRST_COMPLETED")
                for t in done:
                    tasks.discard(t)
                    if not t.exception():
                        return t.result()
            raise OSError("all addresses failed")
        finally:
            for t in tasks:
                t.cancel()


class Proxy:
    def __init__(self, path, ports, *flags):
        self.port = ports[1]
        self.proc = subprocess.Popen(
            [path, f"127.0.0.1:{ports[0]}", f"127.0.0.1:{ports[1]}", *flags],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        )
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", self.port)).close()
                return
            except OSError:
                time.sleep(0.02)
        raise RuntimeError(f"{path} did not start")

    async def connect(self, host):
        r, w = await asyncio.open_connection("127.0.0.1", self.port)
        w.write(f"CONNECT {host}:{PORT} HTTP/1.1\r\nHost: {host}\r\n\r\n".encode())
        try:
            head = await r.readuntil(b"\r\n\r\n")
        except asyncio.IncompleteReadError as e:
            w.close()
            raise OSError("proxy closed") from e
        if b" 200 " not in head:
            w.close()
            raise OSError("proxy refused")
        return r, w

    def cpu(self):
        with open(f"/proc/{self.proc.pid}/stat") as f:
            v = f.read().rsplit(")", 1)[1].split()
        return (int(v[11]) + int(v[12])) / os.sysconf("SC_CLK_TCK")

    def close(self):
        out, _ = self.proc.communicate()
        return json.loads(out)


async def one(client, host, limit=30):
    t0 = time.monotonic()
    try:
        async with asyncio.timeout(limit):
            r, w = await client.connect(host)
            t1 = time.monotonic()
            await request(r, w)
            t2 = time.monotonic()
            w.close()
            return (t1 - t0) * 1000, (t2 - t0) * 1000
    except (OSError, TimeoutError, asyncio.IncompleteReadError):
        return None


def summary(samples):
    ok = sorted(s[0] for s in samples if s)
    total = sorted(s[1] for s in samples if s)
    if not ok:
        return {"failed": f"{len(samples)}/{len(samples)}"}
    pick = lambda v, q: round(v[min(len(v) - 1, int(q * len(v)))])
    return {
        "connect_p50_ms": pick(ok, 0.5),
        "connect_p95_ms": pick(ok, 0.95),
        "connect_p99_ms": pick(ok, 0.99),
        "connect_mean_ms": round(statistics.mean(ok)),
        "first_reply_p95_ms": pick(total, 0.95),
        "failed": f"{len(samples) - len(ok)}/{len(samples)}",
    }


async def cold(client):
    """First connection to 12 different hosts, one lookup each."""
    return await asyncio.gather(*(one(client, f"one-c{i}.test") for i in range(12)))


async def burst(client):
    """Six connections at once to each of 6 new hosts, like an HTTP/1.1 page load."""
    return await asyncio.gather(*(one(client, f"one-b{i}.test") for i in range(6) for _ in range(6)))


def second(gap):
    async def run(client):
        """A second connection to a host, `gap` seconds after the first is up."""
        async def pair(i):
            first = await client.connect(f"one-s{i}.test")
            await asyncio.sleep(gap)
            s = await one(client, f"one-s{i}.test")
            first[1].close()
            return s
        return await asyncio.gather(*(pair(i) for i in range(12)))
    return run


def many(n):
    async def run(client):
        """n connections to different hosts, spread over time, with every DNS answer already cached."""
        gate = asyncio.Semaphore(100)
        loss, client.link.loss = client.link.loss, 0

        async def warm(i):
            async with gate:
                await one(client, f"one-m{i}.test")

        await asyncio.gather(*(warm(i) for i in range(n)))
        await asyncio.sleep(6)  # let connections left over from warming expire
        client.link.loss, client.link.syns = loss, 0
        out = []
        for i in range(n):
            out.append(asyncio.ensure_future(one(client, f"one-m{i}.test")))
            await asyncio.sleep(0.02)
        return await asyncio.gather(*out)
    return run


async def dead_addresses(client):
    """DNS lists two dead IPv4 addresses before the live one."""
    return await asyncio.gather(*(one(client, f"dead2-{i}.test") for i in range(4)))


async def broken_ipv6(client):
    """DNS lists two IPv6 addresses the network silently drops, then a live IPv4 one."""
    return await asyncio.gather(*(one(client, f"badv6-{i}.test") for i in range(4)))


SCENARIOS = [
    ("cold", 600, 0.0, cold),
    ("burst", 600, 0.0, burst),
    ("second_after_0.1s", 600, 0.0, second(0.1)),
    ("second_after_0.6s", 600, 0.0, second(0.6)),
    ("geo_loss_5pct", 600, 0.05, many(400)),
    ("leo_loss_5pct", 40, 0.05, many(400)),
    ("leo_clean", 40, 0.0, many(200)),
    ("dead_addresses", 600, 0.0, dead_addresses),
    ("broken_ipv6", 600, 0.0, broken_ipv6),
]


def bulk(builds, gib):
    """Loopback copy: speed ceiling and proxy CPU per GiB. The satellite is far slower than either."""
    size, chunk = int(gib * 2**30), b"\0" * (1 << 20)
    srv = socket.create_server(("127.0.0.1", 0))

    def feeder():
        while True:
            c, _ = srv.accept()
            with c:
                c.recv(1)
                left = size
                while left > 0:
                    left -= c.send(chunk[:left] if left < len(chunk) else chunk)

    threading.Thread(target=feeder, daemon=True).start()
    host, port = srv.getsockname()
    buf, out = bytearray(1 << 20), {}
    for name, path in [("none", None)] + builds:
        runs = []
        proxy = Proxy(path, free_ports(), "allow-loopback") if path else None
        for _ in range(3):
            c = socket.create_connection((host, port) if not proxy else ("127.0.0.1", proxy.port))
            if proxy:
                c.sendall(f"CONNECT {host}:{port} HTTP/1.1\r\n\r\n".encode())
                assert b" 200 " in c.recv(4096)
            cpu0, t0, got = proxy.cpu() if proxy else 0, time.monotonic(), 0
            c.sendall(b"x")
            while got < size:
                got += c.recv_into(buf) or sys.exit("bulk copy ended early")
            dt = time.monotonic() - t0
            c.close()
            runs.append((round(size * 8 / dt / 1e9, 1), round(((proxy.cpu() if proxy else 0) - cpu0) / gib, 2)))
        if proxy:
            proxy.close()
        runs.sort()
        out[name] = {"gbit_per_s": runs[1][0], "proxy_cpu_s_per_gib": statistics.median(r[1] for r in runs)}
    return out


def free_ports():
    socks = [socket.create_server(("127.0.0.1", 0)) for _ in range(2)]
    ports = [s.getsockname()[1] for s in socks]
    for s in socks:
        s.close()
    return ports


def private_resolv_conf():
    """Point the resolver at the emulated DNS server, in a private mount namespace."""
    os.unshare(os.CLONE_NEWNS)
    libc = ctypes.CDLL(None, use_errno=True)
    MS_BIND, MS_REC, MS_PRIVATE = 4096, 16384, 1 << 18
    if libc.mount(None, b"/", None, MS_REC | MS_PRIVATE, None):
        raise OSError(ctypes.get_errno(), "making mounts private")
    for target, text in (("/etc/resolv.conf", f"nameserver {DNS4}\n"), ("/etc/nsswitch.conf", "hosts: files dns\n")):
        if not os.path.exists(target):
            continue
        with tempfile.NamedTemporaryFile("w", delete=False) as f:
            f.write(text)
        os.chmod(f.name, 0o644)
        if libc.mount(f.name.encode(), os.path.realpath(target).encode(), None, MS_BIND, None):
            raise OSError(ctypes.get_errno(), f"bind mount over {target}")
        os.unlink(f.name)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("builds", nargs="+", metavar="name=path")
    ap.add_argument("--only", help="comma-separated scenarios, or 'bulk'")
    ap.add_argument("--gib", type=float, default=2.0)
    args = ap.parse_args()
    builds = [(n, os.path.abspath(p)) for n, p in (b.split("=", 1) for b in args.builds)]
    wanted = args.only.split(",") if args.only else [s[0] for s in SCENARIOS] + ["bulk"]
    if "bulk" in wanted:
        print(json.dumps({"scenario": "bulk", **bulk(builds, args.gib)}), flush=True)
    chosen = [s for s in SCENARIOS if s[0] in wanted]
    if not has_ipv6() and any(s[0] == "broken_ipv6" for s in chosen):
        print("this kernel has IPv6 off: skipping broken_ipv6", file=sys.stderr)
        chosen = [s for s in chosen if s[0] != "broken_ipv6"]
    if not chosen:
        return

    private_resolv_conf()
    # Every side and scenario gets its own link and runs at once; the work is nearly all waiting.
    sides = [("simple", None), ("browser", None)] + builds
    pipes = []
    for scenario in chosen:
        for name, path in sides:
            r, w = os.pipe()
            if os.fork() == 0:
                os.close(r)
                run_side(name, path, scenario, w)
                os._exit(0)
            os.close(w)
            pipes.append((scenario, name, os.fdopen(r)))
    for i, (scenario, name, pipe) in enumerate(pipes):
        if i % len(sides) == 0:
            print(json.dumps({"scenario": scenario[0], "rtt_ms": scenario[1], "loss": scenario[2]}))
        print(f"  {name:8} {pipe.read().strip() or 'DID NOT FINISH'}", flush=True)
    while pipes:
        pipes.pop()
        os.wait()


async def with_threads(work):
    """Enough threads that getaddrinfo calls never queue behind each other."""
    asyncio.get_running_loop().set_default_executor(ThreadPoolExecutor(128))
    return await work


def run_side(name, path, scenario, out):
    _, rtt, loss, fn = scenario
    far = new_namespace("far", SERVERS4 + [DNS4], SERVER6)
    server = os.fork()
    if server == 0:
        serve()
        os._exit(0)
    near = new_namespace("near", [CLIENT4], CLIENT6)
    try:
        time.sleep(2.5)  # IPv6 duplicate address detection
        link = Link(near, far)
        link.configure(rtt, loss)
        link.start()
        client = Proxy(path, free_ports()) if path else Plain(browser=name == "browser")
        client.link = link
        samples = asyncio.run(with_threads(fn(client)))
        row = summary(samples)
        row["syns_per_try"] = round(link.syns / len(samples), 2)
        if path:
            client.close()
        os.write(out, json.dumps(row).encode())
    finally:
        os.kill(server, signal.SIGKILL)
        os.waitpid(server, 0)


if __name__ == "__main__":
    main()
