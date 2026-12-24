#!/usr/bin/env python3
"""Experiment: how long a tap in a web app takes over a simulated link, and how many requests wait for each other.
sudo eval/taps.py SKYMUX CHROME PART PARTS RUNS"""
import base64, io, json, os, pathlib, random, subprocess, sys, tempfile, threading, time
import numpy as np
from PIL import Image
from playwright.sync_api import sync_playwright
import what_if as W

LINKS = {"geo": (6, 3, .6, .01, .6), "leo": (85, 20, .06, .01, .1), "near": (85, 20, .01, 0, .1)}
click = lambda selector, nth=0: lambda p: p.locator(selector).nth(nth).click(timeout=20000, no_wait_after=True)
def typing(selector, text):
    def act(p):
        box = p.locator(selector).first; box.click(timeout=20000); box.press_sequentially(text, delay=120)
    return act
# What a person would do in mail, chat, office and forum apps, on sites that need no account.
APPS = {
    "bluesky post": ("https://bsky.app/profile/bsky.app", click('[data-testid^="feedItem-by-"]', 1)),
    "mastodon post": ("https://mastodon.social/@Mastodon", click(".status__content", 1)),
    "discourse topic": ("https://meta.discourse.org/latest", click("a.raw-topic-link", 4)),
    "rust forum topic": ("https://users.rust-lang.org/latest", click("a.raw-topic-link", 4)),
    "gitlab issue list": ("https://gitlab.com/gitlab-org/gitlab/-/issues", click('[data-testid="issuable-title-link"], .issue-title a, a[href*="/-/issues/"], a[href*="/-/work_items/"]', 3)),
    "github issues": ("https://github.com/rust-lang/rust", click("#issues-tab")),
    "github file": ("https://github.com/rust-lang/rust", click('a[title="src"], a[href$="/tree/main/src"], a[href$="/tree/master/src"]')),
    "crates search": ("https://crates.io/", typing("input[type=search], input[name=q]", "tokio\n")),
    "grafana dashboard": ("https://play.grafana.org/dashboards", click('a[href*="/d/"], a[href*="/dashboards/f/"]', 1)),
    "docs page": ("https://react.dev/learn", click('aside a[href^="/learn/"], nav a[href^="/learn/"]', 4)),
    "wikipedia suggestions": ("https://en.wikipedia.org/wiki/Airplane", typing("input[name=search]", "satell")),
    "map zoom": ("https://www.openstreetmap.org/#map=12/51.5/-0.12", click("a.control-button.zoomin, .zoomin")),
}

def frame(cdp):
    d = cdp.send("Page.captureScreenshot", {"format": "png", "optimizeForSpeed": True})["data"]
    return np.asarray(Image.open(io.BytesIO(base64.b64decode(d))).convert("RGB"), dtype=np.int16)

def blocks(a, b):
    if a.shape != b.shape: return 1.0
    d = np.abs(a - b).mean(2); h, w = d.shape[0] // 32 * 32, d.shape[1] // 32 * 32
    return float((d[:h, :w].reshape(h // 32, 32, w // 32, 32).mean((1, 3)) > 5).mean())

def chain(requests, end):
    """The longest run of requests in which each began after the one before had ended."""
    done = sorted((r for r in requests if r["end"] and r["start"] <= end and r["end"] - r["start"] > .02), key=lambda r: r["end"])
    best = {}
    longest = 0
    for r in sorted(done, key=lambda r: r["start"]):
        before = max((best[id(q)] for q in done if id(q) in best and q["end"] <= r["start"] + .005), default=0)
        best[id(r)] = before + 1
        longest = max(longest, before + 1)
    return longest

def tap(chrome, app, pause, watch, proxy):
    url, act = APPS[app]
    ctx = chrome.new_context(viewport={"width": 1100, "height": 800}, user_agent="Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36", **({"proxy": {"server": "http://127.0.0.1:8080"}} if proxy else {}))
    page = ctx.new_page(); cdp = ctx.new_cdp_session(page)
    seen = {}; order = []
    def sent(e):
        if e.get("redirectResponse") and e["requestId"] in seen: seen[e["requestId"]]["end"] = e["timestamp"]
        r = {"start": e["timestamp"], "end": None, "kind": e.get("type"), "url": e["request"]["url"][:110], "method": e["request"]["method"], "bytes": 0}
        seen[e["requestId"]] = r; order.append(r)
    def ended(e):
        r = seen.get(e["requestId"])
        if r: r["end"] = e["timestamp"]; r["bytes"] = e.get("encodedDataLength", 0)
    cdp.on("Network.requestWillBeSent", sent); cdp.on("Network.loadingFinished", ended); cdp.on("Network.loadingFailed", ended)
    cdp.send("Network.enable")
    try:
        page.goto(url, wait_until="load", timeout=60000)
        page.wait_for_timeout(pause * 1000)
        first = frame(cdp); order.clear(); t0 = time.monotonic(); act(page); acted = time.monotonic() - t0
        frames = []
        while time.monotonic() - t0 < watch:
            t = time.monotonic() - t0; f = frame(cdp)
            if not frames or blocks(f, frames[-1][1]) > 0: frames.append((t, f))
            page.wait_for_timeout(60)
        last = frames[-1][1]
        change = next((t for t, f in frames if blocks(f, first) > .02), None)
        # Settled: 95 of 100 squares look as they do at the end, so that a blinking cursor or a video does not count.
        settled = next((t for i, (t, f) in enumerate(frames) if all(blocks(g, last) < .05 for _, g in frames[i:])), None)
        began = order[0]["start"] if order else 0
        inside = [r for r in order if r["start"] - began < (settled or watch)]
        rows = [[round((r["start"] - began) * 1000), round((r["end"] - began) * 1000) if r["end"] else None, r["kind"], r["method"], r["url"], round(r["bytes"])] for r in order[:60]]
        return dict(acted=round(acted, 2), change=change and round(change, 2), settled=settled and round(settled, 2), requests=len(inside), preflights=sum(r["kind"] == "Preflight" or r["method"] == "OPTIONS" for r in inside), chain=chain(inside, began + (settled or watch)), moved=round(blocks(first, last), 2), rows=rows)
    except Exception as e:
        return dict(error=str(e).splitlines()[0][:160], at=page.url[:100], title=page.title()[:60] if not page.is_closed() else "")
    finally:
        ctx.close()

def main():
    skymux, chrome_path = sys.argv[1:3]
    part, parts, runs = (int(a) for a in sys.argv[3:6])
    folder = pathlib.Path(tempfile.mkdtemp()); keys = folder / "pki"
    subprocess.run([skymux, "keygen", "--out-dir", keys], check=True, capture_output=True)
    link = W.Link()
    W.sh("sysctl -qw net.ipv4.ip_forward=1; iptables -t nat -A POSTROUTING -s 10.9.0.1 ! -d 10.9.0.0/24 -j MASQUERADE; iptables -I FORWARD -i ground -j ACCEPT; iptables -I FORWARD -o ground -j ACCEPT; iptables -t mangle -A FORWARD -p tcp --tcp-flags SYN,RST SYN -j TCPMSS --set-mss 1300")
    def work():
        link.inside()
        W.sh("ip route add default via 10.9.0.2 dev plane")
        jobs = []
        for run in range(runs):
            some = [(app, name, system, pause, run) for app in list(APPS)[part::parts] for name in LINKS for system in ("plain", "skymux") for pause in ((8, 100) if name == "geo" and run < 1 else (8,)) if not (name == "near" and system == "skymux")]
            random.Random(run).shuffle(some); jobs += some
        stop = time.monotonic() + float(os.environ.get("MINUTES", 45)) * 60
        with sync_playwright() as pw:
            for app, name, system, pause, run in jobs:
                if time.monotonic() > stop: print(json.dumps({"error": "out of time"}), flush=True); break
                down, up, rtt, loss, queue = LINKS[name]; link.shape(down, up, rtt, loss, queue)
                ps = []
                if system == "skymux":
                    log = open(folder / "log", "w")
                    ps.append(subprocess.Popen([skymux, "relay", "--listen", f"{W.RELAY}:8444", "--ca-cert", keys / "ca.crt", "--cert", keys / "relay.crt", "--key", keys / "relay.key"], preexec_fn=lambda: os.setns(W.HOME, W.CLONE_NEWNET), stdout=log, stderr=log)); time.sleep(1)
                    ps.append(subprocess.Popen([skymux, "connect", "--relay", f"{W.RELAY}:8444", "--server-name", "localhost", "--ca-cert", keys / "ca.crt", "--cert", keys / "client.crt", "--key", keys / "client.key"], stdout=log, stderr=log)); time.sleep(6)
                browser = pw.chromium.launch(executable_path=chrome_path, args=["--no-sandbox"], proxy={"server": "http://per-context"} if system == "skymux" else None)
                result = tap(browser, app, pause, 14 if name == "geo" else 6, system == "skymux")
                browser.close()
                for p in ps: p.kill(); p.wait()
                print(json.dumps(dict(result, app=app, link=name, system=system, pause=pause, run=run)), flush=True)
    W.resolver(link)
    t = threading.Thread(target=work); t.start(); t.join()

main()
