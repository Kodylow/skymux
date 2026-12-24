"""Keeps the names that answer a browser's request with a page: many popular names serve no page."""
import concurrent.futures as cf, subprocess, sys
def page(d):
    for n in ("www." + d, d):
        o = subprocess.run(["curl", "-sL", "-m", "8", "-o", "/dev/null", "-w", "%{http_code} %{content_type}", "https://" + n + "/"], capture_output=True, text=True).stdout
        if "text/html" in o and o[:3] in ("200", "403", "429", "503", "401", "202"): return n
names = open(sys.argv[1]).read().split()
with cf.ThreadPoolExecutor(24) as ex: print("\n".join([n for n in ex.map(page, names) if n][:400]))
