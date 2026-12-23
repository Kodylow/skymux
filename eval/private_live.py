#!/usr/bin/env python3
"""Experiment: open real sites in Chrome over a simulated satellite link, plain, through SkyMux, and
in a SkyMux window. sudo eval/private_live.py SKYMUX CHROME NODE MBPS ROUND_TRIP_MS LOSS PART PARTS"""

import collections, fcntl, json, os, pathlib, random, shutil, socket, struct, subprocess, sys, tempfile, threading, time

CLONE_NEWNET = 0x40000000
CLIENT, RELAY = "10.9.0.1", "10.9.0.2"
SITES = """https://en.wikipedia.org/wiki/Airplane https://www.bbc.com/news https://apnews.com/ https://www.theguardian.com/international
https://www.cnn.com/ https://www.aljazeera.com/ https://news.ycombinator.com/ https://github.com/rust-lang/rust
https://developer.mozilla.org/en-US/docs/Web/HTTP https://react.dev/learn https://www.nasa.gov/ https://www.weather.gov/
https://www.gov.uk/browse/abroad https://www.who.int/news-room/fact-sheets https://www.tsa.gov/travel/security-screening/whatcanibring/all https://www.flightaware.com/live/airport/KSFO
https://www.delta.com/ https://www.ikea.com/us/en/cat/chairs-fu002/ https://www.allrecipes.com/recipe/10813/best-chocolate-chip-cookies/ https://www.theverge.com/
https://arstechnica.com/ https://www.lonelyplanet.com/france/paris https://www.gutenberg.org/ebooks/1342 https://www.python.org/""".split()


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
        ground = tunnel(b"ground", RELAY, CLIENT)
        os.unshare(CLONE_NEWNET)
        self.namespace = os.open("/proc/self/ns/net", os.O_RDONLY)
        loopback = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        fcntl.ioctl(loopback, 0x8914, struct.pack("16sH22x", b"lo", 0x49))
        plane = tunnel(b"plane", CLIENT, RELAY)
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



def resolver(link):
    """Answers names inside the plane by asking a public resolver over the link."""
    def work():
        link.inside()
        here = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        here.bind(("127.0.0.53", 53))
        def one(query, asker):
            link.inside()
            out = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            for wait in (2, 4, 8):
                out.settimeout(wait)
                out.sendto(query, ("8.8.8.8", 53))
                try:
                    here.sendto(out.recv(4096), asker)
                    return
                except OSError:
                    pass
        while True:
            query, asker = here.recvfrom(4096)
            threading.Thread(target=one, args=(query, asker), daemon=True).start()
    threading.Thread(target=work, daemon=True).start()


def sh(command):
    subprocess.run(command, shell=True, check=True)


def main():
    skymux, chrome, node = sys.argv[1:4]
    mbps, rtt, loss = (float(a) for a in sys.argv[4:7])
    part, parts = int(sys.argv[7]), int(sys.argv[8])
    folder = pathlib.Path(tempfile.mkdtemp())
    keys = folder / "pki"
    subprocess.run([skymux, "keygen", "--out-dir", keys], check=True, capture_output=True)
    link = Link(mbps, rtt / 1000, loss / 100)
    link.__dict__["ready"] = True
    sh("sysctl -qw net.ipv4.ip_forward=1; iptables -t nat -A POSTROUTING -s 10.9.0.1 ! -d 10.9.0.0/24 -j MASQUERADE; iptables -I FORWARD -i ground -j ACCEPT; iptables -I FORWARD -o ground -j ACCEPT; iptables -t mangle -A FORWARD -p tcp --tcp-flags SYN,RST SYN -j TCPMSS --set-mss 1300")
    def route():
        link.inside()
        sh("ip route add default via 10.9.0.2 dev plane")
    thread = threading.Thread(target=route); thread.start(); thread.join()
    resolver(link)
    mode = sys.argv[9]
    if mode == "next":
        sites = [s for s in SITES if s.count("/") > 3 or not s.endswith("/")]
        chosen, systems, runs = sites[part::parts], ("plain", "skymux", "window"), 2
    else:
        slow = "who.int ikea apnews allrecipes theguardian flightaware tsa.gov bbc".split()
        chosen, systems, runs = SITES[part::parts], ("skymux", "window", "right"), 3
    jobs = [(site, system, run) for run in range(runs) for site in chosen for system in systems]
    first = [j for j in jobs if j[1] == "skymux" and j[2] == 0]
    rest = [j for j in jobs if j not in first]
    random.Random(part).shuffle(rest)
    jobs = first + rest
    right = {}
    driver = pathlib.Path(__file__).with_name("private_live.js")
    for site, system, run in jobs:
        log = open(folder / "log", "w+")
        processes, proxy, key = [], "-", ""
        if system != "plain":
            if system == "right": (folder / "right").write_text(json.dumps(right.get(site, [])))
            relay = [skymux, "relay", "--listen", f"{RELAY}:8444", "--ca-cert", keys / "ca.crt", "--cert", keys / "relay.crt", "--key", keys / "relay.key"]
            processes.append(subprocess.Popen(relay, stdout=log, stderr=log, env=dict(os.environ, **({"SKYMUX_RIGHT": str(folder / "right")} if system == "right" else {}))))
            time.sleep(1)
            client = [skymux, "connect", "--relay", f"{RELAY}:8444", "--server-name", "localhost", "--ca-cert", keys / "ca.crt", "--cert", keys / "client.crt", "--key", keys / "client.key"]
            if system in ("window", "right"):
                client += ["--window-listen", "127.0.0.1:8090"]
            env = dict(os.environ, RUST_LOG="error,skymux_client::window=debug")
            processes.append(subprocess.Popen(client, preexec_fn=link.inside, stdout=log, stderr=log, env=env))
            time.sleep(8)
            proxy = "127.0.0.1:8080"
            if system in ("window", "right"):
                proxy = "127.0.0.1:8090"
                key = [l for l in open(folder / "log") if "Window proxy" in l][0].split()[-1]
        before = dict(link.carried)
        try:
            ran = subprocess.run([node, driver, chrome, proxy, site, key, "45", mode], preexec_fn=link.inside, capture_output=True, text=True, timeout=260)
            result = json.loads(ran.stdout or "{}")
            if not result: result = {"error": ran.stderr[-300:]}
        except subprocess.TimeoutExpired:
            result = {"error": "timeout"}
        kb = (link.carried["down"] - before["down"]) // 1000
        for process in processes: process.kill(); process.wait()
        text = open(folder / "log").read()
        notes = collections.Counter(l.split("DEBUG ")[-1][:110] for l in text.splitlines() if "DEBUG" in l)
        if system == "skymux" and run == 0: right[site] = result.get("right", [])
        result["right"] = len(result.get("right", []))
        if mode == "print":
            for r in result.pop("rows", []): print("ROW", system, site[8:24], *r)
            for l in [l for l in text.splitlines() if "DEBUG" in l][:150]: print("LOG", site[8:24], l[11:24], l.split("DEBUG ")[-1][:150])
        result.pop("rows", None)
        print(json.dumps(dict(result, site=site, system=system, run=run, kb=kb, notes=dict(notes.most_common(10)) if system != "skymux" else None)), flush=True)
        time.sleep(1)


main()
