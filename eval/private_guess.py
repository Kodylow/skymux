#!/usr/bin/env python3
"""Experiment: how well do a site's front page, and a few pages it links to, tell what another page
of that site needs?"""
import collections, concurrent.futures, gzip, html, json, re, time, urllib.parse, urllib.request
import pathlib

SITES = re.search(r'SITES = """(.*?)"""', pathlib.Path(__file__).with_name("private_live.py").read_text(), re.S)[1].split()

AGENT = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36"
MORE = """https://en.wikipedia.org/wiki/Ada_Lovelace https://stackoverflow.com/questions/11227809/why-is-processing-a-sorted-array-faster-than-processing-an-unsorted-array
https://www.npr.org/sections/news/ https://doc.rust-lang.org/std/vec/struct.Vec.html https://www.nps.gov/yose/index.htm https://www.usa.gov/passport
https://www.mayoclinic.org/diseases-conditions/migraine-headache/symptoms-causes/syc-20360201 https://www.nih.gov/news-events https://www.seriouseats.com/the-best-slow-cooked-bolognese-sauce-recipe
https://www.rei.com/c/backpacks https://www.booking.com/city/fr/paris.html https://www.espn.com/nba/standings""".split()


def load(url):
    start = time.time()
    request = urllib.request.Request(url, headers={"User-Agent": AGENT, "Accept": "text/html,*/*;q=0.8", "Accept-Language": "en-US,en;q=0.9", "Accept-Encoding": "gzip"})
    with urllib.request.urlopen(request, timeout=10) as answer:
        body = answer.read(4_000_000)
        if answer.headers.get("content-encoding") == "gzip":
            body = gzip.decompress(body)
        return answer.url, body.decode("utf8", "replace"), time.time() - start


def look(url, page):
    page = re.sub(r"<!--.*?-->|<noscript.*?</noscript>", "", page, flags=re.S)
    files, links = {}, []
    for tag, text in re.findall(r"<(link|script|a)\b([^>]*)>", page, re.I):
        of = {k.lower(): html.unescape(a or b or c) for k, a, b, c in re.findall(r"""([\w-]+)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))""", text)}
        full = lambda v: urllib.parse.urldefrag(urllib.parse.urljoin(url, v.strip()))[0]
        try:
            if tag.lower() == "script" and of.get("src"):
                files[full(of["src"])] = "late" if re.search(r"\b(async|defer)\b|module", text) else "blocking"
            elif tag.lower() == "link" and of.get("href") and "stylesheet" in of.get("rel", "").lower():
                files[full(of["href"])] = "style"
            elif tag.lower() == "a" and of.get("href"):
                links.append(full(of["href"]))
        except ValueError:
            pass
    return files, links


def segments(url):
    return [s for s in urllib.parse.urlsplit(url).path.split("/") if s]


def alike(a, b):
    a, b = segments(a), segments(b)
    same = 0
    while same < min(len(a), len(b)) and a[same] == b[same]:
        same += 1
    return (same, -abs(len(a) - len(b)))


def one(site):
    try:
        url, page, _ = load(site)
        front, front_page, front_time = load("https://" + urllib.parse.urlsplit(site).hostname + "/")
    except Exception as e:
        return site, str(e)[:80]
    want, _ = look(url, page)
    have, links = look(front, front_page)
    groups = collections.OrderedDict()
    for link in links:
        s = segments(link)
        if urllib.parse.urlsplit(link).hostname != urllib.parse.urlsplit(front).hostname or not s or link in (url, site) or re.search(r"\.(pdf|jpg|png|zip|xml)$|log.?in|sign|account|cart", link):
            continue
        groups.setdefault((s[0] if len(s) > 1 else "", min(len(s), 3)), []).append(link)
    order = sorted(groups.values(), key=lambda g: -len(set(g)))
    chosen = [max(g, key=len) for g in order[:4]]
    samples, times = {}, []
    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        for link, got in zip(chosen, pool.map(lambda l: safe(l), chosen)):
            if got:
                samples[link] = look(got[0], got[1])[0]
                times.append(round(got[2], 2))
    best = max(samples, key=lambda l: alike(l, url), default=None)
    urgent = {u for u, k in want.items() if k != "late"}

    def score(files):
        files = set(files)
        return f"{len(urgent & files)}/{len(urgent)} urgent, {len(set(want) & files)}/{len(want)} all, wrong {len(files - set(want))}"

    return site, dict(front=score(have), best=score(samples.get(best, {})), like=best, every=score({u for s in samples.values() for u in s}), took=[round(front_time, 2), times])


def safe(link):
    try:
        return load(link)
    except Exception:
        return None


with concurrent.futures.ThreadPoolExecutor(12) as pool:
    for site, result in pool.map(one, [s for s in SITES + MORE if segments(s)]):
        print(json.dumps([site, result]), flush=True)
