#!/usr/bin/env python3
"""Size and update cost of popular English articles, from their source text. Stays under Wikimedia's
limit of 10 requests a minute for clients without a contact address, so it takes about 20 minutes."""
import collections, json, pathlib, random, re, statistics as st, subprocess, tempfile, time
import urllib.request, urllib.parse, urllib.error
AGENT = "offline-page-study/1.0 (one-off measurement, one request at a time)"
DAY = "https://dumps.wikimedia.org/other/pageview_complete/2026/2026-12/pageviews-20261220-user.bz2"
SKIP = re.compile(r"^(-$|Main_Page|Special:|Wikipedia:|User:|User_talk:|Talk:|File:|Portal:|Help:|Category:|Template:)")
T = pathlib.Path(tempfile.mkdtemp()); last = [0.0]; asked = [0]

def api(**q):
    url = "https://en.wikipedia.org/w/api.php?" + urllib.parse.urlencode({"action": "query", "format": "json", "formatversion": 2, **q})
    for _ in range(4):
        time.sleep(max(0, last[0] + 7 - time.time())); last[0] = time.time(); asked[0] += 1
        try:
            with urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": AGENT}), timeout=60) as r:
                return json.load(r)
        except urllib.error.HTTPError as e:
            print("HTTP", e.code, flush=True); time.sleep(int(e.headers.get("Retry-After") or 30))
        except OSError as e:
            print("ERR", e, flush=True)
    return {}

def z(b, *extra):
    (T / "in").write_bytes(b)
    return len(subprocess.run(["zstd", "-19", "-q", "-c", *extra, str(T / "in")], check=True, capture_output=True).stdout)

c = collections.Counter()
p = subprocess.Popen(f"curl -fsS --retry 4 -A '{AGENT}' {DAY} | lbzip2 -dc | grep '^en.wikipedia '", shell=True, stdout=subprocess.PIPE)
for line in p.stdout:
    f = line.split(b" "); c[f[1].decode("utf-8", "replace")] += int(f[-2])
ranked = [t for t, _ in c.most_common(110000) if not SKIP.match(t)]
print("RANKED", len(ranked), flush=True)
rnd = random.Random(11); now = time.time()
stamp = lambda s: time.mktime(time.strptime(s, "%Y-%m-%dT%H:%M:%SZ")) - time.timezone
pages = []
for lo, hi in ((0, 1000), (1000, 10000), (10000, 100000)):
    for title in rnd.sample(ranked[lo:hi], 30):
        r = api(prop="revisions", titles=title, rvlimit=500, rvprop="ids|timestamp", redirects=1)
        pg = (r.get("query", {}).get("pages") or [{}])[0]; revs = pg.get("revisions")
        if not revs: print("SKIP", title, flush=True); continue
        at = {}
        for ago in (0, 1, 7, 30):
            older = [x["revid"] for x in revs if stamp(x["timestamp"]) <= now - ago * 86400]
            at[ago] = older[0] if older else None
        pages.append((lo, pg["title"], at))
print("PAGES", len(pages), "requests", asked[0], flush=True)
ids = sorted({r for _, _, at in pages for r in at.values() if r}); text = {}
for i in range(0, len(ids), 20):
    r = api(prop="revisions", revids="|".join(map(str, ids[i:i + 20])), rvprop="ids|content", rvslots="main")
    for pg in r.get("query", {}).get("pages", []):
        for x in pg.get("revisions", []):
            text[x["revid"]] = x["slots"]["main"].get("content", "").encode()
print("TEXTS", len(text), "of", len(ids), "requests", asked[0], flush=True)
rows = []
for lo, title, at in pages:
    if at[0] not in text: continue
    cur = text[at[0]]; row = {"band": lo, "title": title, "source": len(cur), "zstd": z(cur)}
    for ago in (1, 7, 30):
        if at[ago] == at[0]: row[f"d{ago}"] = 0
        elif at[ago] in text:
            (T / "old").write_bytes(text[at[ago]]); row[f"d{ago}"] = z(cur, f"--patch-from={T / 'old'}")
        else: row[f"d{ago}"] = None
    rows.append(row); print("ROW", json.dumps(row), flush=True)
for lo in (0, 1000, 10000):
    r = [x for x in rows if x["band"] == lo]
    out = {"n": len(r), "zstd_mean": round(st.mean(x["zstd"] for x in r)), "zstd_median": st.median(x["zstd"] for x in r)}
    for a in ("d1", "d7", "d30"):
        v = [x[a] for x in r if x[a] is not None]
        out[a] = {"n": len(v), "changed": round(sum(1 for y in v if y) / len(v), 2), "bytes_per_page": round(st.mean(v))}
    print("BAND", lo, json.dumps(out), flush=True)
