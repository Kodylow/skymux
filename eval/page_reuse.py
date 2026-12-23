#!/usr/bin/env python3
"""Time pages of real sites over a simulated satellite link, with two builds of SkyMux in turn.

    sudo eval/page_reuse.py BEFORE AFTER MBPS ROUND_TRIP_MS LOSS_PERCENT report-folder PART PARTS

The relay runs on this machine and loads the pages from the internet. The client runs in a network
of its own behind the link, which delays, limits and drops real packets. Each build opens the front
page of a site and then articles from different parts of it. Prints one line of JSON per page: time
to the first text, time to the end and bytes over the link.
"""

import collections
import fcntl
import json
import os
import pathlib
import random
import re
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse



CLONE_NEWNET = 0x40000000
AGENT = "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Mobile Safari/537.36"
CLIENT, RELAY = "10.9.0.1", "10.9.0.2"


def tunnel(name, address, peer):
    """A network interface whose packets this program carries."""
    control = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    fd = os.open("/dev/net/tun", os.O_RDWR)
    fcntl.ioctl(fd, 0x400454CA, struct.pack("16sH22x", name, 0x1001))
    inet = lambda ip: struct.pack("16sHH4s8x", name, 2, 0, socket.inet_aton(ip)) + b"\0" * 8
    fcntl.ioctl(control, 0x8916, inet(address))
    fcntl.ioctl(control, 0x8918, inet(peer))
    fcntl.ioctl(control, 0x8922, struct.pack("16si20x", name, 1400))
    fcntl.ioctl(control, 0x8914, struct.pack("16sH22x", name, 0x1051))
    return fd


class Link:
    def __init__(self, mbps, round_trip, loss):
        self.rate, self.delay, self.loss = mbps * 125000, round_trip / 2, loss
        self.queue = self.rate * round_trip
        self.carried = {}
        home = os.open("/proc/self/ns/net", os.O_RDONLY)
        ground = tunnel(b"g%d" % (os.getpid() % 100000), RELAY, CLIENT)
        os.unshare(CLONE_NEWNET)
        self.namespace = os.open("/proc/self/ns/net", os.O_RDONLY)
        loopback = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        fcntl.ioctl(loopback, 0x8914, struct.pack("16sH22x", b"lo", 0x49))
        plane = tunnel(b"p%d" % (os.getpid() % 100000), CLIENT, RELAY)
        os.setns(home, CLONE_NEWNET)
        self.carry("down", ground, plane)
        self.carry("up", plane, ground)

    def carry(self, name, source, target):
        waiting, chance, free = collections.deque(), random.Random(name), 0.0
        self.carried[name] = 0

        def receive():
            nonlocal free
            while True:
                packet = os.read(source, 2000)
                now = time.monotonic()
                start = max(now, free)
                if (start - now) * self.rate > self.queue:
                    continue
                free = start + len(packet) / self.rate
                self.carried[name] += len(packet)
                if chance.random() >= self.loss:
                    waiting.append((free + self.delay, packet))

        def send():
            while True:
                if not waiting:
                    time.sleep(0.0005)
                    continue
                due, packet = waiting[0]
                early = due - time.monotonic()
                if early > 0:
                    time.sleep(min(early, 0.002))
                    continue
                waiting.popleft()
                try:
                    os.write(target, packet)
                except OSError:
                    pass

        for work in (receive, send):
            threading.Thread(target=work, daemon=True).start()

    def inside(self):
        os.setns(self.namespace, CLONE_NEWNET)


def open_page(link, url):
    """Runs on a thread of its own, because a thread can be in one network only."""
    result = {}

    def work():
        link.inside()
        before = dict(link.carried)
        started = time.monotonic()
        sock = socket.create_connection(("127.0.0.1", 8080), timeout=90)
        ask = f"/page?url={urllib.parse.quote(url, safe='')}"
        sock.sendall(
            f"GET {ask} HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nUser-Agent: {AGENT}\r\n"
            "Accept-Language: en-US,en;q=0.9\r\nSec-Fetch-Dest: document\r\n\r\n".encode()
        )
        parts, text = [], None
        while True:
            try:
                part = sock.recv(1 << 20)
            except OSError:
                break
            if not part:
                break
            text = text or time.monotonic() - started
            parts.append(part)
        result.update(end=time.monotonic() - started, text=text, body=b"".join(parts))
        time.sleep(1.5)
        result.update({way: link.carried[way] - before[way] for way in before})

    thread = threading.Thread(target=work)
    thread.start()
    thread.join()
    return result


def is_whole(body):
    return body.startswith(b"HTTP/1.1 200") and b"The connection dropped before" not in body


def start(skymux, keys, link, folder):
    log = open(folder / "skymux.log", "a")
    common = {"stdout": log, "stderr": log}
    relay = subprocess.Popen(
        [skymux, "relay", "--listen", f"{RELAY}:8444", "--ca-cert", keys / "ca.crt",
         "--cert", keys / "relay.crt", "--key", keys / "relay.key", "--express-pages"], **common)
    time.sleep(1)
    client = subprocess.Popen(
        [skymux, "connect", "--relay", f"{RELAY}:8444", "--server-name", "localhost",
         "--ca-cert", keys / "ca.crt", "--cert", keys / "client.crt", "--key", keys / "client.key"],
        preexec_fn=link.inside, **common)
    time.sleep(6)
    return [client, relay]


def pick(front, site):
    """Articles from different sections, and one from the same section as the first."""
    found = [url for url in links(front, site) if url.count("-") >= 2] or links(front, site)
    section = lambda url: urllib.parse.urlsplit(url).path.split("/")[1]
    if not found:
        return []
    first = found[0]
    other = [url for url in found if section(url) != section(first)][:1]
    same = [url for url in found[1:] if section(url) == section(first)][:1]
    steps = [("first", [first]), ("other section", other), ("same section", same)]
    return [(step, url) for step, urls in steps for url in urls]


def main():
    builds = {"before": sys.argv[1], "after": sys.argv[2]}
    mbps, round_trip, loss = (float(a) for a in sys.argv[3:6])
    report = pathlib.Path(sys.argv[6])
    part, parts = int(sys.argv[7]), int(sys.argv[8])
    report.mkdir(parents=True, exist_ok=True)
    folder = pathlib.Path(tempfile.mkdtemp())
    keys = folder / "pki"
    subprocess.run([builds["after"], "keygen", "--out-dir", keys], check=True, capture_output=True)
    link = Link(mbps, round_trip / 1000, loss / 100)
    results = open(report / f"times-{part}.jsonl", "w")
    sites, picked = SITES[part::parts], {}
    for number, site in enumerate(sites + sites):
        # The second round turns the order around.
        order = list(builds)[:: 1 if (number + (number >= len(sites))) % 2 else -1]
        for build in order:
            processes = start(builds[build], keys, link, folder)
            try:
                steps = [("front", site)]
                while steps:
                    step, url = steps.pop(0)
                    page = open_page(link, url)
                    body = page.pop("body")
                    whole = is_whole(body)
                    row = dict(site=site, round=number >= len(sites), build=build, step=step, url=url, whole=whole, size=len(body), **page)
                    print(json.dumps(row), flush=True)
                    print(json.dumps(row), file=results, flush=True)
                    if whole and build == "after":
                        name = re.sub(r"\W+", "-", site.split("//")[1])[:40]
                        (report / f"{name}-{step}.html").write_bytes(body)
                    if step == "front":
                        if not whole:
                            break
                        # Both builds open the same pages.
                        steps = list(picked.setdefault(site, pick(body, site)))
            finally:
                for process in processes:
                    process.kill()
                    process.wait()


if __name__ == "__main__":
    main()
