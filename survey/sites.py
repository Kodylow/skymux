"""Times the way from this machine to popular websites: name lookup, connect, TLS and first byte."""
import asyncio, csv, io, json, os, random, re, socket, ssl, statistics as st, struct, sys, time, urllib.request, zipfile
N = int(sys.argv[1])
UA = "Mozilla/5.0 (Linux; Android 16; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Mobile Safari/537.36"
RES = [l.split()[1] for l in open("/run/systemd/resolve/resolv.conf") if l.startswith("nameserver")][0]

def query(name, kind):
    i = random.randrange(65536)
    q = struct.pack(">HHHHHH", i, 0x100, 1, 0, 0, 0) + b"".join(bytes([len(p)]) + p.encode() for p in name.split(".")) + b"\0" + struct.pack(">HH", kind, 1)
    return i, q

async def ask(name, kind, limit=6):
    loop = asyncio.get_running_loop(); i, q = query(name, kind)
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.setblocking(False); s.connect((RES, 53))
    t = time.perf_counter()
    try:
        await loop.sock_sendall(s, q)
        while True:
            r = await asyncio.wait_for(loop.sock_recv(s, 4096), limit)
            if r[:2] == q[:2]: break
    except (asyncio.TimeoutError, OSError):
        return None, None, []
    finally: s.close()
    took = time.perf_counter() - t; n = struct.unpack(">H", r[6:8])[0]; at = len(q); ips = []
    for _ in range(n):
        while r[at] and r[at] < 192: at += r[at] + 1
        at += 2 if r[at] >= 192 else 1
        k, _, _, l = struct.unpack(">HHIH", r[at:at + 10]); at += 10
        if k == 1 and l == 4: ips.append(socket.inet_ntoa(r[at:at + 4]))
        if k == 28: ips.append("v6")
        at += l
    return took, r[3] & 15, ips

async def tcp(ip, limit=5):
    t = time.perf_counter()
    try:
        r, w = await asyncio.wait_for(asyncio.open_connection(ip, 443), limit); w.close(); return time.perf_counter() - t
    except Exception as e: return "refused" if isinstance(e, ConnectionRefusedError) else "timeout" if isinstance(e, asyncio.TimeoutError) else "error"

async def get(name, ip):
    c = ssl.create_default_context(); o = {}
    t = time.perf_counter()
    try:
        r, w = await asyncio.wait_for(asyncio.open_connection(ip, 443), 6); o["tcp"] = time.perf_counter() - t; t = time.perf_counter()
        await asyncio.wait_for(w.start_tls(c, server_hostname=name), 8); o["tls"] = time.perf_counter() - t; t = time.perf_counter()
        w.write(f"GET / HTTP/1.1\r\nHost: {name}\r\nUser-Agent: {UA}\r\nAccept: text/html,application/xhtml+xml,*/*;q=0.8\r\nAccept-Language: en-US,en;q=0.9\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n".encode())
        first = await asyncio.wait_for(r.read(65536), 12); o["ttfb"] = time.perf_counter() - t
        head = first.split(b"\r\n\r\n")[0].decode("latin1"); o["status"] = int(head.split(" ")[1])
        o["challenge"] = bool(re.search(r"cf-mitigated|x-datadome|captcha|_abck.*denied", head, re.I)) and o["status"] in (403, 429, 401, 503)
        m = re.search(r"^server: *(.*)$", head, re.I | re.M); o["server"] = m[1].strip()[:30] if m else ""
        w.close()
    except Exception as e: o["err"] = type(e).__name__
    return o

async def site(d, sem):
    async with sem:
        for name in ("www." + d, d):
            a, aaaa = await asyncio.gather(ask(name, 1), ask(name, 28))
            if a[2] or a[0] is None: break
        o = dict(site=d, a=a[0], aaaa=aaaa[0], rcode=a[1], n=len(a[2]), v6="v6" in aaaa[2])
        if a[2]:
            o["conn"] = await asyncio.gather(*(tcp(ip) for ip in a[2][:6]))
            again = await ask(name, 1); o["a2"] = again[0]
            o.update(await get(name, a[2][0]))
        return o

def pct(v, p): v = sorted(v); return v[min(len(v) - 1, int(p * len(v)))] if v else None
def line(label, v): print(f"{label:34} n={len(v):4} " + " ".join(f"p{int(p*100)}={pct(v,p)*1000:.0f}" for p in (.1, .25, .5, .75, .9, .95, .99)) + " ms")

async def main():
    z = zipfile.ZipFile(io.BytesIO(urllib.request.urlopen("https://tranco-list.eu/top-1m.csv.zip", timeout=60).read()))
    names = [r[1] for r in csv.reader(io.TextIOWrapper(z.open(z.namelist()[0])))][:N]
    sem = asyncio.Semaphore(12); rows = await asyncio.gather(*(site(d, sem) for d in names))
    ok = [r for r in rows if r.get("conn")]
    print("resolver", RES, "sites", len(rows), "with an address", len(ok))
    print("A lost (no answer in 6 s)", sum(r["a"] is None for r in rows), " AAAA lost", sum(r["aaaa"] is None for r in rows), "of those with A:", sum(r["aaaa"] is None for r in ok))
    line("A first lookup", [r["a"] for r in ok if r["a"]]); line("A second lookup", [r["a2"] for r in ok if r.get("a2")])
    line("AAAA", [r["aaaa"] for r in ok if r["aaaa"]])
    line("extra wait for AAAA after A", [max(0, r["aaaa"] - r["a"]) for r in ok if r["a"] and r["aaaa"]])
    print("AAAA over 100 ms later:", sum((r["aaaa"] or 6) - r["a"] > .1 for r in ok if r["a"]), " over 1 s later:", sum((r["aaaa"] or 6) - r["a"] > 1 for r in ok if r["a"]), " has IPv6:", sum(r["v6"] for r in ok))
    bad = lambda c: isinstance(c, str); many = [r for r in ok if len(r["conn"]) > 1]
    print("several addresses:", len(many), " first dead, another works:", sum(bad(r["conn"][0]) and not all(map(bad, r["conn"])) for r in many), " some dead, some work:", sum(any(map(bad, r["conn"])) and not all(map(bad, r["conn"])) for r in many), " all dead:", sum(all(map(bad, r["conn"])) for r in ok))
    for r in many:
        if any(map(bad, r["conn"])) and not all(map(bad, r["conn"])): print("  ", r["site"], [c if bad(c) else round(c * 1000) for c in r["conn"]])
    line("connect to first address", [r["conn"][0] for r in ok if not bad(r["conn"][0])])
    line("fastest address saves", [r["conn"][0] - min(c for c in r["conn"] if not bad(c)) for r in many if not bad(r["conn"][0])])
    line("TCP", [r["tcp"] for r in ok if "tcp" in r]); line("TLS", [r["tls"] for r in ok if "tls" in r]); line("first byte after request", [r["ttfb"] for r in ok if "ttfb" in r])
    got = [r for r in ok if "status" in r]
    print("answers", len(got), {s: sum(r["status"] == s for r in got) for s in sorted({r["status"] for r in got})})
    refused = [r for r in got if r["status"] in (401, 403, 429, 503)]
    print("refuse a data centre (401/403/429/503):", len(refused), "of", len(got), " with a visible challenge:", sum(r["challenge"] for r in refused))
    print("  ", " ".join(f"{r['site']}:{r['status']}:{r['server']}" for r in refused[:90]))
    print("RAW " + json.dumps([[r["site"], r["a"], r["aaaa"], r.get("tcp"), r.get("tls"), r.get("ttfb"), r.get("status")] for r in rows], separators=(",", ":"))) if os.environ.get("RAW") else None
asyncio.run(main())
