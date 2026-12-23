"""page_bytes.py text|images PAGES...: what Express pages are made of, and smaller ways to send them."""
import base64, collections, io, json, pathlib, random, re, statistics as st, subprocess, sys, time
import brotli, pyppmd, zstandard

IMG = re.compile(rb"<style>[^<]{0,300}skymux-[ib][^<]*data:image[^<]*</style>")
B64 = re.compile(rb"base64,([A-Za-z0-9+/=]+)")
STYLE = re.compile(rb"<style[^>]*>.*?</style>", re.S)
pages = sorted(p for d in sys.argv[2:] for p in pathlib.Path(d).glob("*.html"))
z = lambda b, n=12, d=None: len(zstandard.ZstdCompressor(level=n, dict_data=d).compress(b))
med = lambda xs: round(st.median(xs), 3)

def text():
    bodies = {}
    for p in pages:
        raw = p.read_bytes()
        raw = raw.split(b"\r\n\r\n", 1)[1] if raw.startswith(b"HTTP/") else raw
        bodies[p.name] = raw
    texts = {n: IMG.sub(b"", b) for n, b in bodies.items()}
    site = lambda n: n.rsplit(".", 2)[0]
    print("sites", len({site(n) for n in texts}), "pages", len(texts))
    for kind, pick in (("front", lambda n: n.endswith(".0.html")), ("article", lambda n: not n.endswith(".0.html"))):
        names = [n for n in texts if pick(n)]
        pics = [sum(len(base64.b64decode(x + b"==")) for s in IMG.findall(bodies[n]) for x in B64.findall(s)[:1]) for n in names]
        css = [z(b"".join(STYLE.findall(texts[n]))) for n in names]
        rest = [z(STYLE.sub(b"", texts[n])) for n in names]
        print(kind, len(names), "median KB: raw text", med([len(texts[n]) / 1e3 for n in names]), "compressed", med([z(texts[n]) / 1e3 for n in names]),
              "css alone", med([c / 1e3 for c in css]), "html alone", med([c / 1e3 for c in rest]), "pictures+previews", med([c / 1e3 for c in pics]),
              "| mean css", med([sum(css) / len(css) / 1e3]), "html", med([sum(rest) / len(rest) / 1e3]), "pictures", med([sum(pics) / len(pics) / 1e3]))
    sites = sorted({site(n) for n in texts}); random.Random(1).shuffle(sites)
    work = pathlib.Path("work"); work.mkdir(exist_ok=True)
    rows = collections.defaultdict(list); share = collections.defaultdict(list)
    P = lambda b: len(pyppmd.compress(b, max_order=6, mem_size=64 << 20))
    folds = 4
    procs = []
    for f in range(folds):
        # A site's own pages are never in what its pages are measured against.
        test = [n for n in texts if sites.index(site(n)) % folds == f]
        train = [n for n in texts if sites.index(site(n)) % folds != f]
        random.Random(f).shuffle(train)
        samples = [texts[n][i:i + 4096] for n in train for i in range(0, len(texts[n]), 4096)]
        d110 = zstandard.train_dictionary(112_000, samples)
        d1m = zstandard.train_dictionary(1_000_000, samples)
        # An even share of every training page, so no site fills it.
        prime = b"".join(texts[n][:1_500_000 // len(train)] for n in train)
        (work / f"prime{f}").write_bytes(prime)
        for n in test: (work / n).write_bytes(texts[n])
        base = P(prime)
        for n in test:
            t = texts[n]; a = z(t)
            rows[n] = dict(z12=a, z19=z(t, 19), br11=len(brotli.compress(t)), ppmd=P(t), z12_dict110=z(t, 12, d110), z19_dict1M=z(t, 19, d1m), ppmd_primed=P(prime + t) - base)
        for primed in ("-", str(work / f"prime{f}")):
            procs.append((primed, subprocess.Popen(["./cm", primed, *[str(work / n) for n in test]], stdout=subprocess.PIPE, text=True)))
    slow = []
    for primed, p in procs:
        for line in p.communicate()[0].splitlines():
            name, raw, size, secs, _ = line.split("\t")
            rows[pathlib.Path(name).name]["cm" if primed == "-" else "cm_primed"] = float(size); slow.append(float(secs) / int(raw) * 1e6)
    print("cm seconds per MB", med(slow))
    for kind in ("0.html", "1.html", "2.html"):
        R = [r for n, r in rows.items() if n.endswith("." + kind)]
        print(kind, len(R), "share of today's bytes (median):", {k: med([r[k] / r["z12"] for r in R]) for k in R[0]}, "KB total:", {k: round(sum(r[k] for r in R) / 1e3) for k in R[0]})

def score(a, b):
    from ssimulacra2 import compute_ssimulacra2
    x, y = io.BytesIO(), io.BytesIO(); a.save(x, "PNG"); b.save(y, "PNG"); x.seek(0); y.seek(0)
    return compute_ssimulacra2(x, y)

def one(path):
    from PIL import Image
    try:
        im = Image.open(path); im.load()
        if path.stat().st_size <= 4096 or im.mode in ("P", "LA") or min(im.size) < 64: return None
        im = im.convert("RGBA" if im.mode == "RGBA" else "RGB")
        if im.mode == "RGBA": return None
        if im.width > 640: im = im.resize((640, max(1, im.height * 640 // im.width)), Image.BILINEAR)
        im = im.crop((0, 0, im.width // 2 * 2, im.height // 2 * 2))
        def enc(**k):
            t = time.perf_counter(); b = io.BytesIO(); im.save(b, **k); t = time.perf_counter() - t
            return len(b.getvalue()), Image.open(io.BytesIO(b.getvalue())).convert("RGB"), t
        n, dec, t = enc(format="WEBP", quality=45, method=2); goal = score(im, dec)
        row = dict(px=im.width * im.height, webp=n, webp_ms=t * 1e3, goal=goal)
        n6, d6, t6 = enc(format="WEBP", quality=45, method=6); row.update(webp6=n6, webp6_score=score(im, d6), webp6_ms=t6 * 1e3)
        for speed in (9, 6):
            lo, hi, best = 10, 90, None
            while hi - lo > 3:
                q = (lo + hi) // 2; n, dec, t = enc(format="AVIF", quality=q, speed=speed, max_threads=1)
                if score(im, dec) >= goal: hi, best = q, (n, t, q)
                else: lo = q
            if best: row.update({f"avif{speed}": best[0], f"avif{speed}_ms": best[1] * 1e3, f"avif{speed}_q": best[2]})
        return row
    except Exception as e:
        return repr(e)[:80]

def images():
    from concurrent.futures import ProcessPoolExecutor
    files = sorted({p.name: p for d in sys.argv[2:] for p in pathlib.Path(d).glob("*.img")}.values()); print("originals", len(files))
    random.Random(1).shuffle(files)
    rows, bad = [], collections.Counter(); end = time.time() + 420
    with ProcessPoolExecutor(4) as pool:
        for r in pool.map(one, files[:260]):
            if isinstance(r, dict): rows.append(r)
            else: bad[r] += 1
    print("used", len(rows), "skipped", bad.most_common(4))
    print("KB webp", sum(r["webp"] for r in rows) / 1e3, "median score", med([r["goal"] for r in rows]))
    print("webp effort 6 bytes", sum(r["webp6"] for r in rows) / sum(r["webp"] for r in rows), "score", med([r["webp6_score"] - r["goal"] for r in rows]))
    for s in (9, 6):
        R = [r for r in rows if f"avif{s}" in r]
        print(f"avif speed {s}:", len(R), "bytes at equal score", round(sum(r[f"avif{s}"] for r in R) / sum(r["webp"] for r in R), 3), "median", med([r[f"avif{s}"] / r["webp"] for r in R]),
              "ms per image", med([r[f"avif{s}_ms"] for r in R]), "webp ms", med([r["webp_ms"] for r in R]), "q", med([r[f"avif{s}_q"] for r in R]))
        for lo, hi in ((0, 60e3), (60e3, 150e3), (150e3, 1e9)):
            G = [r for r in R if lo <= r["px"] < hi]
            if G: print("   pixels", lo, hi, len(G), "ratio", round(sum(r[f"avif{s}"] for r in G) / sum(r["webp"] for r in G), 3), "webp KB each", med([r["webp"] / 1e3 for r in G]))

{"text": text, "images": images}[sys.argv[1]]()
