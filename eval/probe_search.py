#!/usr/bin/env python3
"""Temporary: what do pages say about their search?"""
import re, sys, urllib.request, urllib.parse, gzip
sys.path.insert(0, "eval")
from express_live import PAGES, PHONE
def get(u):
    r = urllib.request.Request(u, headers={"User-Agent": PHONE, "Accept": "text/html,application/xhtml+xml,image/webp,*/*;q=0.8", "Accept-Language": "en-US,en;q=0.9", "Accept-Encoding": "gzip"})
    with urllib.request.urlopen(r, timeout=20) as a:
        b = a.read(8 << 20)
        if a.headers.get("content-encoding") == "gzip": b = gzip.decompress(b)
        return a.url, a.status, b.decode("utf-8", "replace")
def forms(t):
    out = []
    for f in re.findall(r"(?is)<form\b.*?</form>", t)[:12]:
        out.append(re.match(r"(?s)<form[^>]*>", f)[0][:260] + " :: " + " ".join(x[:200] for x in re.findall(r"(?is)<(?:input|textarea)\b[^>]*>", f)[:4]))
    return out
for p in PAGES:
    try: url, st, t = get(p)
    except Exception as e: print("##", p, "ERR", str(e)[:100]); continue
    print("##", p, st, len(t))
    for l in re.findall(r"(?is)<link\b[^>]*>", t):
        if re.search(r"rel=[\"']?search", l):
            print("  LINK", l[:300])
            h = re.search(r"href=[\"']?([^\"' >]+)", l)
            try:
                u, s, x = get(urllib.parse.urljoin(url, h[1].replace("&amp;", "&")))
                print("   OSD", s, len(x), [m[:260] for m in re.findall(r"(?is)<(?:\w+:)?Url\b.*?>", x)][:5])
            except Exception as e: print("   OSD ERR", str(e)[:80])
    print("  ACTION", re.findall(r"[^\"']{0,80}=\{search_term[^\"']{0,30}", t)[:2])
    for f in forms(t): print("  FORM", f)
    ls = []
    for h in re.findall(r"(?is)<a\b[^>]*?href=[\"']([^\"']+)", t):
        if re.search(r"(?i)\b(search|find|query)\b", h) and h not in ls: ls.append(h)
    print("  LINKS", [x[:140] for x in ls[:6]])
    sp = [x for x in ls if re.search(r"(?i)/search/?$", x.split("?")[0]) and "?" not in x]
    if sp:
        try:
            u, s, x = get(urllib.parse.urljoin(url, sp[0]))
            print("   PAGE", u[:100], s, len(x)); [print("    PFORM", f) for f in forms(x)]
        except Exception as e: print("   PAGE ERR", str(e)[:80])
    print("  INPUTS", [x[:160] for x in re.findall(r"(?is)<input\b[^>]*search[^>]*>", t)][:3], flush=True)
