#!/usr/bin/env python3
"""Records what real sites wait for in Chrome over simulated links.
sudo pages_lab.py SKYMUX CHROME NODE PART PARTS PLAN.json   (PLAN: {"sites": [...], "secs": 35, "sessions": [{"link","how","steps","n","extra","server_env"}]})"""
import base64, collections, fcntl, json, os, pathlib, random, socket, struct, subprocess, sys, tempfile, threading, time, zlib

CLONE_NEWNET = 0x40000000
CLIENT, RELAY = "10.9.0.1", "10.9.0.2"
# down Mbps, up Mbps, round trip ms, loss %, queue ms
LINKS = dict(geo0=(6, 6, 600, 0, 600), fast=(900, 900, 1, 0, 200), geo=(6, 6, 600, 1, 600), rough=(2, 2, 760, 6, 760), busy=(.36, .36, 750, 1, 750),
             ka=(42, 10, 620, 1, 400), leo=(85, 85, 60, 1, 60), cafe=(20, 5, 40, .5, 300), home=(200, 20, 15, 0, 200))

def tunnel(name, address, peer):
    control = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    fd = os.open("/dev/net/tun", os.O_RDWR)
    fcntl.ioctl(fd, 0x400454CA, struct.pack("16sH22x", name, 0x1001))
    inet = lambda ip: struct.pack("16sHH4s8x", name, 2, 0, socket.inet_aton(ip)) + b"\0" * 8
    fcntl.ioctl(control, 0x8916, inet(address)); fcntl.ioctl(control, 0x8918, inet(peer))
    fcntl.ioctl(control, 0x8922, struct.pack("16si20x", name, 1400))
    fcntl.ioctl(control, 0x8914, struct.pack("16sH22x", name, 0x1051))
    return fd

class Link:
    def __init__(self):
        self.carried = {}
        home = os.open("/proc/self/ns/net", os.O_RDONLY)
        ground = tunnel(b"ground", RELAY, CLIENT)
        os.unshare(CLONE_NEWNET)
        self.namespace = os.open("/proc/self/ns/net", os.O_RDONLY)
        fcntl.ioctl(socket.socket(socket.AF_INET, socket.SOCK_DGRAM), 0x8914, struct.pack("16sH22x", b"lo", 0x49))
        plane = tunnel(b"plane", CLIENT, RELAY)
        os.setns(home, CLONE_NEWNET)
        self.set("fast")
        self.carry("down", ground, plane); self.carry("up", plane, ground)

    def set(self, name):
        down, up, rtt, loss, queue = LINKS[name]
        self.now = dict(down=down * 125000, up=up * 125000, delay=rtt / 2000, loss=loss / 100, queue=queue / 1000)

    def carry(self, name, source, target):
        waiting, chance, free = collections.deque(), random.Random(name), 0.0
        self.carried[name] = 0
        wake = threading.Semaphore(0)
        def receive():
            nonlocal free
            while True:
                packet = os.read(source, 2000); now = time.monotonic(); link = self.now
                start = max(now, free)
                if start - now > link["queue"]: continue
                free = start + len(packet) / link[name]
                self.carried[name] += len(packet)
                if chance.random() >= link["loss"]:
                    waiting.append((free + link["delay"], packet)); wake.release()
        def send():
            while True:
                wake.acquire()
                due, packet = waiting.popleft()
                while (early := due - time.monotonic()) > 0: time.sleep(early)
                try: os.write(target, packet)
                except OSError: pass
        for work in (receive, send): threading.Thread(target=work, daemon=True).start()

    def inside(self): os.setns(self.namespace, CLONE_NEWNET)

def resolver(link):
    """Answers names inside the plane by asking a public resolver over the link."""
    def work():
        link.inside()
        here = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); here.bind(("127.0.0.53", 53))
        def one(query, asker):
            link.inside()
            out = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            for wait in (2, 4, 8):
                out.settimeout(wait); out.sendto(query, ("8.8.8.8", 53))
                try: here.sendto(out.recv(4096), asker); return
                except OSError: pass
        while True:
            query, asker = here.recvfrom(4096)
            threading.Thread(target=one, args=(query, asker), daemon=True).start()
    threading.Thread(target=work, daemon=True).start()

def sh(c): subprocess.run(c, shell=True, check=True)

def main():
    skymux, chrome, node = sys.argv[1:4]
    part, parts = int(sys.argv[4]), int(sys.argv[5])
    plan = json.loads(pathlib.Path(sys.argv[6]).read_text())
    builds = dict(plan.get("builds", {}), skymux=skymux, base=skymux + "-base")
    folder = pathlib.Path(tempfile.mkdtemp()); keys = folder / "pki"
    subprocess.run([skymux, "keygen", "--out-dir", keys], check=True, capture_output=True)
    link = Link()
    sh("sysctl -qw net.ipv4.ip_forward=1; iptables -t nat -A POSTROUTING -s 10.9.0.1 ! -d 10.9.0.0/24 -j MASQUERADE; iptables -I FORWARD -i ground -j ACCEPT; iptables -I FORWARD -o ground -j ACCEPT; iptables -t mangle -A FORWARD -p tcp --tcp-flags SYN,RST SYN -j TCPMSS --set-mss 1300")
    def route(): link.inside(); sh("ip route add default via 10.9.0.2 dev plane")
    t = threading.Thread(target=route); t.start(); t.join()
    resolver(link)
    sites = plan["sites"][part::parts]
    jobs = [(site, s, run) for site in sites for s in plan["sessions"] for run in range(s.get("n", 1))]
    if plan.get("warm"):
        head = [(site, plan["warm"], -1) for site in sites]
    else: head = []
    if plan.get("shuffle"):  # sessions of one site and run in a changing order
        rng = random.Random(part); blocks = {}
        for j in jobs: blocks.setdefault((j[2], j[0]), []).append(j)
        jobs = []
        for k in sorted(blocks, key=lambda k: k[0]):
            b = blocks[k]; rng.shuffle(b); jobs += b
    began = time.time()
    for site, s, run in head + jobs:
        if time.time() - began > plan.get("budget", 2400): print("BUDGET"); break
        link.set(s["link"]); log = open(folder / "log", "w+"); processes = []; proxy = "-"
        how = s["how"]
        if how != "plain":
            exe = builds[s.get("build", "skymux")]
            relay = [exe, "relay", "--listen", f"{RELAY}:8444", "--ca-cert", keys / "ca.crt", "--cert", keys / "relay.crt", "--key", keys / "relay.key"]
            processes.append(subprocess.Popen(relay, stdout=log, stderr=log, env=dict(os.environ, **s.get("env", {})))); time.sleep(1)
            client = [exe, "connect", "--relay", f"{RELAY}:8444", "--server-name", "localhost", "--ca-cert", keys / "ca.crt", "--cert", keys / "client.crt", "--key", keys / "client.key"]
            processes.append(subprocess.Popen(client, preexec_fn=link.inside, stdout=log, stderr=log, env=dict(os.environ, RUST_LOG="error", **s.get("env", {}))))
            time.sleep(8 if s["link"] in ("geo", "rough", "busy", "ka") else 3)
            proxy = "127.0.0.1:8080"
        before = dict(link.carried); extra = dict(secs=plan.get("secs", 35), **s.get("extra", {}))
        try:
            ran = subprocess.run([node, str(pathlib.Path(__file__).with_name("waits.js")), chrome, proxy, site, s["steps"], json.dumps(extra)], preexec_fn=link.inside, capture_output=True, text=True, timeout=300)
            out = [json.loads(l) for l in ran.stdout.splitlines() if l.startswith("{")] or [{"error": ran.stderr[-300:]}]
        except subprocess.TimeoutExpired: out = [{"error": "timeout"}]
        for p in processes: p.kill(); p.wait()
        row = dict(site=site, name=s.get("name", how), link=s["link"], run=run, kb={k: (link.carried[k] - before[k]) // 1000 for k in before}, steps=out)
        data = base64.b85encode(zlib.compress(json.dumps(row, separators=(",", ":")).encode(), 9)).decode()
        for i in range(0, len(data), 30000): print("Z", i // 30000, (len(data) - 1) // 30000 + 1, data[i:i + 30000], flush=True)
        print("DONE", site[8:40], row["name"], s["link"], [(o.get("step"), (o.get("m") or {}).get("fcp"), (o.get("m") or {}).get("load"), len(o.get("R", []))) for o in out], flush=True)
main()
