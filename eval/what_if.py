#!/usr/bin/env python3
"""Experiment: open real sites in Chrome over a simulated link and take one cause of slowness away at a
time. sudo eval/what_if.py SKYMUX CHROME NODE LINK PART PARTS RUNS"""

import collections, fcntl, json, os, pathlib, random, shutil, socket, struct, subprocess, sys, tempfile, threading, time

CLONE_NEWNET = 0x40000000
HOME = os.open("/proc/self/ns/net", os.O_RDONLY)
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
    def __init__(self):
        self.shape(100, 100, .02, 0, .1)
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

    def shape(self, down, up, round_trip, loss, queue):
        self.rate = {"down": down * 125000, "up": up * 125000}
        self.delay, self.loss, self.queue = round_trip / 2, loss, queue

    def carry(self, name, source, target):
        waiting, chance, free = collections.deque(), random.Random(name), 0.0
        self.carried[name] = 0

        def receive():
            nonlocal free
            while True:
                packet = os.read(source, 2000)
                now = time.monotonic()
                start = max(now, free)
                rate = self.rate[name]
                if start - now > self.queue:
                    continue
                free = start + len(packet) / rate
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



INSTANT_NAMES = False


def resolver(link):
    """Answers names inside the plane by asking a public resolver over the link."""
    def work():
        link.inside()
        here = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        here.bind(("127.0.0.53", 53))
        def one(query, asker):
            os.setns(HOME if INSTANT_NAMES else link.namespace, CLONE_NEWNET)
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



# down Mbps, up Mbps, round trip, loss, longest queue in seconds
LINKS = {"ka": (42, 8, .62, .01, .62), "home": (200, 20, .015, 0, .2), "geo": (6, 3, .6, .01, .6), "leo": (85, 20, .06, .01, .1), "cafe": (20, 5, .04, .005, .3), "busy": (.36, .36, .75, .01, .75)}
ADS = " ".join(f"*{h}*" for h in "doubleclick.net googlesyndication.com googletagmanager.com google-analytics.com googletagservices.com adservice.google amazon-adsystem.com adnxs.com criteo. taboola.com outbrain.com scorecardresearch.com chartbeat. quantserve.com facebook.net hotjar.com segment. optimizely.com pubmatic.com rubiconproject.com openx.net casalemedia.com moatads.com onetrust.com cookielaw.org permutive. newrelic.com nr-data.net sentry.io branch.io braze.com tiqcdn.com demdex.net omtrdc.net adobedtm.com privacy-mgmt.com sourcepoint. piano.io tinypass.com adsafeprotected.com 3lift.com indexww.com sharethrough.com liadm.com bluekai.com krxd.net mparticle.com".split())
CASES = {
    "as it is": {}, "no loss": {"loss": 0}, "no delay": {"delay": .01}, "no speed limit": {"rate": 500}, "perfect link": {"loss": 0, "delay": .01, "rate": 500},
    "instant names": {"names": True}, "no QUIC": {"env": {"NOQUIC": "1"}}, "no trackers": {"env": {"BLOCK": ADS}}, "no scripts": {"env": {"NOSCRIPT": "1"}}, "slow phone": {"env": {"CPU": "4"}},
}
ONLY_PLAIN = ("instant names", "no QUIC")


def main():
    global INSTANT_NAMES
    skymux, chrome, node, name = sys.argv[1:5]
    part, parts, runs = (int(a) for a in sys.argv[5:8])
    down, up, rtt, loss, queue = LINKS[name]
    folder = pathlib.Path(tempfile.mkdtemp())
    keys = folder / "pki"
    subprocess.run([skymux, "keygen", "--out-dir", keys], check=True, capture_output=True)
    link = Link()
    sh("sysctl -qw net.ipv4.ip_forward=1; iptables -t nat -A POSTROUTING -s 10.9.0.1 ! -d 10.9.0.0/24 -j MASQUERADE; iptables -I FORWARD -i ground -j ACCEPT; iptables -I FORWARD -o ground -j ACCEPT; iptables -t mangle -A FORWARD -p tcp --tcp-flags SYN,RST SYN -j TCPMSS --set-mss 1300")
    def route():
        link.inside()
        sh("ip route add default via 10.9.0.2 dev plane")
    thread = threading.Thread(target=route); thread.start(); thread.join()
    resolver(link)
    jobs = []
    for run in range(runs):
        some = [(site, system, case, run) for site in SITES[part::parts] for case in CASES for system in ("plain", "skymux") if system == "plain" or case not in ONLY_PLAIN]
        random.Random(part * 10 + run).shuffle(some)
        # The first load of a site can be slow for reasons of its own, so it does not count.
        if run == 0: some = [(site, "plain", "as it is", -1) for site in SITES[part::parts]] + some
        jobs += some
    driver = pathlib.Path(__file__).with_name("what_if.js")
    stop = time.monotonic() + float(os.environ.get("MINUTES", 50)) * 60
    for site, system, case, run in jobs:
        if time.monotonic() > stop: print(json.dumps({"error": "out of time"}), flush=True); break
        c = CASES[case]
        INSTANT_NAMES = c.get("names", False)
        link.shape(c.get("rate", down), c.get("rate", up), c.get("delay", rtt), c.get("loss", loss), queue)
        log = open(folder / "log", "w+")
        processes, proxy = [], "-"
        if system == "skymux":
            processes.append(subprocess.Popen([skymux, "relay", "--listen", f"{RELAY}:8444", "--ca-cert", keys / "ca.crt", "--cert", keys / "relay.crt", "--key", keys / "relay.key"], stdout=log, stderr=log))
            time.sleep(1)
            processes.append(subprocess.Popen([skymux, "connect", "--relay", f"{RELAY}:8444", "--server-name", "localhost", "--ca-cert", keys / "ca.crt", "--cert", keys / "client.crt", "--key", keys / "client.key"], preexec_fn=link.inside, stdout=log, stderr=log))
            time.sleep(8 if rtt > .3 else 3)
            proxy = "127.0.0.1:8080"
        before = dict(link.carried)
        limit = "60" if name == "busy" else "40"
        try:
            ran = subprocess.run([node, driver, chrome, proxy, site, "", limit, "load"], preexec_fn=link.inside, capture_output=True, text=True, timeout=100, env=dict(os.environ, **c.get("env", {})))
            result = json.loads(ran.stdout or "{}") or {"error": ran.stderr[-300:]}
        except subprocess.TimeoutExpired:
            result = {"error": "timeout"}
        for process in processes: process.kill(); process.wait()
        print(json.dumps(dict(result, site=site, system=system, case=case, run=run, link=name, kb=(link.carried["down"] - before["down"]) // 1000)), flush=True)


if __name__ == "__main__":
    main()
