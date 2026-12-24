#!/usr/bin/env python3
"""How much reading would a shared set of popular open pages answer, and what would it cost?
Counts: Wikimedia's public page view files. Sizes and edits: a sample of English articles."""
import collections, json, random, re, subprocess, sys, tempfile, time, pathlib, statistics as st
import urllib.request, urllib.parse, urllib.error, threading, queue

UA = {"User-Agent": "offline-page-study/1.0 (one-off measurement, one request at a time)"}
DUMP = "https://dumps.wikimedia.org/other/pageview_complete/{0}/{0}-{1}/pageviews-{0}{1}{2}-user.bz2"
WIKIS = ["en.wikipedia", "de.wikipedia", "es.wikipedia", "ja.wikipedia", "fr.wikipedia", "en.wikivoyage", "en.wiktionary"]
TRAIN = ["1207", "1208", "1209", "1210", "1211", "1212", "1213"]
TEST = ["1214", "1217", "1220"]
YESTERDAY = "1219"
SIZES = [1000, 3000, 10000, 30000, 100000, 300000, 1000000]
SPECIAL = re.compile(r"^(-|Main_Page|Special:|Wikipedia:|User:|User_talk:|Talk:|File:|Portal:|Help:|Category:|Template:|Wikivoyage:|Wiktionary:|Hauptseite|Spezial:|Especial:|Spécial:|特別:|Datei:|Archivo:|Fichier:|ファイル:|Benutzer:|Usuario:|Wikipédia:)")

def day(d):
    url = DUMP.format("2026", d[:2], d[2:])
    t = time.time()
    p = subprocess.Popen(f"curl -fsS --retry 4 -A '{UA['User-Agent']}' {url} | lbzip2 -dc", shell=True, stdout=subprocess.PIPE)
    out = {w: collections.Counter() for w in WIKIS}
    allw = 0
    for line in p.stdout:
        f = line.split(b" ")
        try:
            n = int(f[-2]); w = f[0].decode()
        except (ValueError, IndexError):
            continue
        allw += n
        if w in out:
            out[w][f[1].decode("utf-8", "replace")] += n
    assert p.wait() == 0, url
    print("DAY", d, "all wikis", allw, {w: sum(c.values()) for w, c in out.items()}, round(time.time() - t), "s", flush=True)
    return out

def coverage(train, test):
    real = {t: n for t, n in test.items() if not SPECIAL.match(t)}
    total, articles = sum(test.values()), sum(real.values())
    order = [t for t, _ in train.most_common(1100000) if not SPECIAL.match(t)]
    res, done, i = {}, 0, 0
    for s in SIZES:
        while i < min(s, len(order)):
            done += real.get(order[i], 0); i += 1
        res[s] = round(done / articles, 4)
    return {"articles_share_of_views": round(articles / total, 3), "covered": res}

last = [0.0]
def get(url, tries=5):
    for k in range(tries):
        time.sleep(max(0, last[0] + 0.7 - time.time())); last[0] = time.time()
        try:
            with urllib.request.urlopen(urllib.request.Request(url, headers=UA), timeout=40) as r:
                return r.read()
        except urllib.error.HTTPError as e:
            if e.code == 404: return None
            wait = int(e.headers.get("Retry-After") or 5 * 2 ** k)
            print("HTTP", e.code, url[:90], "wait", wait, flush=True); time.sleep(min(wait, 90))
        except OSError as e:
            print("ERR", e, flush=True); time.sleep(5)
    return None

def api(**q):
    b = get("https://en.wikipedia.org/w/api.php?" + urllib.parse.urlencode({"format": "json", "formatversion": 2, **q}))
    return json.loads(b) if b else {}

def slim(b):
    """What a reader needs: text, links, tables. No scripts, styles, editor data or navigation boxes."""
    b = re.sub(rb"(?s)<head.*?</head>|<style.*?</style>|<script.*?</script>|<!--.*?-->|<link[^>]*>|<meta[^>]*>", b"", b)
    b = re.sub(rb"""\s(?:data-[\w-]+|typeof|about|rel|resource|id|srcset|decoding)=(?:"[^"]*"|'[^']*')""", b"", b)
    return b

def z(b, extra=()):
    with tempfile.NamedTemporaryFile() as f:
        f.write(b); f.flush()
        return len(subprocess.run(["zstd", "-19", "-q", "-c", *extra, f.name], check=True, capture_output=True).stdout)

def sample(ranked):
    rnd = random.Random(7); T = pathlib.Path(tempfile.mkdtemp()); rows = []
    bands = [(0, 1000, 60), (1000, 10000, 60), (10000, 100000, 60)]
    now = time.time(); iso = lambda ago: time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now - ago * 86400))
    pages = []
    for lo, hi, n in bands:
        for title in rnd.sample(ranked[lo:hi], n):
            revs = {}
            for ago in (0, 1, 7, 30):
                r = api(action="query", prop="revisions|pageimages", titles=title, rvlimit=1, rvstart=iso(ago), rvprop="ids|timestamp", redirects=0, piprop="thumbnail", pithumbsize=330)
                pg = (r.get("query", {}).get("pages") or [{}])[0]
                if pg.get("revisions"): revs[ago] = pg["revisions"][0]["revid"]
                if ago == 0: thumb = (pg.get("thumbnail") or {}).get("source")
            if 0 not in revs: print("SKIP", title, flush=True); continue
            body = {}
            for rev in set(revs.values()):
                h = get(f"https://en.wikipedia.org/api/rest_v1/page/html/{urllib.parse.quote(title, safe='')}/{rev}")
                if h: body[rev] = slim(h)
            if revs[0] not in body: print("NOHTML", title, flush=True); continue
            img = len(get(thumb) or b"") if thumb and len(pages) % 3 == 0 else None
            pages.append((lo, title, revs, body, img))
    for i, p in enumerate(pages): (T / f"{i}.html").write_bytes(p[3][p[2][0]])
    # Trained on the odd pages, judged on the even ones.
    subprocess.run(["zstd", "-q", "--train", *[str(T / f"{i}.html") for i in range(1, len(pages), 2)], "--maxdict=524288", "-B8192", "-o", str(T / "dict")], check=True)
    for i, (lo, title, revs, body, img) in enumerate(pages):
        cur = body[revs[0]]; row = {"band": lo, "title": title, "slim": len(cur), "zstd": z(cur), "dict": z(cur, ["-D", str(T / "dict")]) if i % 2 == 0 else None, "image": img}
        for ago in (1, 7, 30):
            if ago not in revs: row[f"d{ago}"] = "new"; continue
            if revs[ago] == revs[0]: row[f"d{ago}"] = 0; continue
            if revs[ago] not in body: row[f"d{ago}"] = None; continue
            (T / "old").write_bytes(body[revs[ago]])
            row[f"d{ago}"] = z(cur, [f"--patch-from={T/'old'}"])
        rows.append(row); print("ROW", json.dumps(row), flush=True)
    for lo, hi, _ in bands:
        r = [x for x in rows if x["band"] == lo]
        m = lambda k: round(st.mean([x[k] for x in r if x[k] is not None]))
        out = {"n": len(r), "slim": m("slim"), "zstd": m("zstd"), "zstd_median": st.median([x["zstd"] for x in r]), "dict": m("dict"), "image": m("image")}
        for a in ("d1", "d7", "d30"):
            v = [x[a] if x[a] != "new" else x["zstd"] for x in r if x[a] is not None]
            out[a] = {"changed": round(sum(1 for y in v if y) / len(v), 2), "bytes_per_page": round(st.mean(v))}
        print("BAND", lo, hi, json.dumps(out), flush=True)

def main():
    total = {w: collections.Counter() for w in WIKIS}
    for d in TRAIN:
        x = day(d)
        for w in WIKIS: total[w].update(x[w])
    ranked = [t for t, _ in total["en.wikipedia"].most_common(110000) if not SPECIAL.match(t)]
    for d in TEST:
        x = day(d)
        for w in WIKIS: print("COVER", w, "week 7-13 Dec ->", d, json.dumps(coverage(total[w], x[w])), flush=True)
    y = day(YESTERDAY)
    print("COVER en.wikipedia day before -> 1220", json.dumps(coverage(y["en.wikipedia"], x["en.wikipedia"])))
    mix = collections.Counter(total["en.wikipedia"])
    for t, n in y["en.wikipedia"].items(): mix[t] += 7 * n
    print("COVER en.wikipedia week plus day before -> 1220", json.dumps(coverage(mix, x["en.wikipedia"])))
    print("COVER en.wikipedia best possible 1220", json.dumps(coverage(x["en.wikipedia"], x["en.wikipedia"])), flush=True)
    del total, x, y, mix
    sample(ranked)

main()
