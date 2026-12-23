"""picture_times.py BEFORE AFTER LINK PART PARTS [local]: when a phone's screen is complete, in Chrome, over a simulated link. Each build twice, after a warm-up load that does not count."""
import base64, io, json, os, pathlib, subprocess, sys, tempfile, threading, time, urllib.parse
import numpy as np
from PIL import Image
import page_reuse as P
from playwright.sync_api import sync_playwright

LINKS = {"busy": (.36, 750, 1, 40), "rough": (2, 760, 6, 25), "geo": (6, 600, 1, 15), "leo": (85, 60, 1, 8)}
BUILDS = {"before": sys.argv[1], "after": sys.argv[2]}
name, part, parts = sys.argv[3], int(sys.argv[4]), int(sys.argv[5])
LOCAL = len(sys.argv) > 6
mbps, rtt, loss, watch = LINKS[name]
K = 50 + part + 20 * list(LINKS).index(name)
P.CLIENT, P.RELAY = f"10.9.{K}.1", f"10.9.{K}.2"
tmp = pathlib.Path(tempfile.mkdtemp())
subprocess.run([BUILDS["after"], "keygen", "--out-dir", tmp / "pki"], check=True, capture_output=True)
HOME_NET = os.open("/proc/self/ns/net", os.O_RDONLY)
link = P.Link(mbps, rtt / 1000, loss / 100)
CHROME = os.environ.get("CHROME", "/usr/bin/google-chrome")

def start(build):
    k = tmp / "pki"; log = open(tmp / "log", "a"); io_ = dict(stdout=log, stderr=log)
    extra = ["--allow-private", "--allow-edge-tls", "--edge-ca-cert", tmp / "s.crt"] if LOCAL else ["--express-browser", os.environ["SHELL_CHROME"]]
    ps = [subprocess.Popen([BUILDS[build], "relay", "--listen", f"{P.RELAY}:8444", "--ca-cert", k / "ca.crt", "--cert", k / "relay.crt", "--key", k / "relay.key", "--express-pages", *extra], preexec_fn=lambda: os.setns(HOME_NET, 0x40000000), **io_)]
    time.sleep(2 if not LOCAL else .5)
    ps.append(subprocess.Popen([BUILDS[build], "connect", "--relay", f"{P.RELAY}:8444", "--server-name", "localhost", "--ca-cert", k / "ca.crt", "--cert", k / "client.crt", "--key", k / "client.key"], preexec_fn=link.inside, **io_))
    time.sleep(6)
    return ps

def frame(cdp):
    for attempt in range(40):
        try: d = cdp.send("Page.captureScreenshot", {"format": "png", "optimizeForSpeed": True})["data"]; break
        except Exception:
            if attempt == 39: raise
            time.sleep(.05)
    return np.asarray(Image.open(io.BytesIO(base64.b64decode(d))).convert("RGB"), dtype=np.int16)

def settle(frames):
    """When the screen last changed visibly, in any 32 pixel square."""
    last = frames[-1][1]; done = frames[0][0]; texted = None
    for (t, f), (t2, _) in zip(frames, frames[1:] + frames[-1:]):
        if f.shape != last.shape: done = t2; continue
        d = np.abs(f - last).mean(2); h, w = d.shape[0] // 32 * 32, d.shape[1] // 32 * 32
        if d[:h, :w].reshape(h // 32, 32, w // 32, 32).mean((1, 3)).max() > 5: done = t2
    for t, f in frames:
        if texted is None and f.std() > 12 and f[120:].std() > 8: texted = t
    return done, texted

def look(cdp, t0, seconds):
    frames = []
    while time.monotonic() - t0 < seconds:
        t = time.monotonic() - t0
        f = frame(cdp)
        if not frames or f.shape != frames[-1][1].shape or np.abs(f - frames[-1][1]).max() > 8: frames.append((t, f))
        time.sleep(.08)
    return frames

def main():
    if LOCAL: sites = LOCAL_SITES
    else:
        from sites import SITES
        sites = SITES[part::parts]
    with sync_playwright() as pw:
        chrome = pw.chromium.launch(executable_path=CHROME, args=["--no-sandbox", "--no-proxy-server"])
        for n, site in enumerate(sites):
            for step in os.environ.get("STEPS", "open,scroll").split(","):
                # The first load of a site is slow whichever build makes it, so it does not count.
                a, b = ("before", "after") if (n + part) % 2 else ("after", "before")
                for turn, build in enumerate((a, a, b, b, a)):
                    ps = start(build)
                    try:
                        ctx = chrome.new_context(viewport={"width": 412, "height": 780}, device_scale_factor=1, is_mobile=True, has_touch=True, user_agent=P.AGENT)
                        page = ctx.new_page(); cdp = ctx.new_cdp_session(page)
                        b0 = link.carried["down"]; t0 = time.monotonic()

                        try: page.goto("http://127.0.0.1:8080/page?url=" + urllib.parse.quote(site, safe=""), wait_until="commit", timeout=40000)
                        except Exception as e: print(json.dumps(dict(site=site, build=build, step=step, error=str(e)[:90])), flush=True); break
                        ok = page.url.startswith("http://127.0.0.1")
                        row = dict(turn=turn, link=name, site=site, build=build, step=step, ok=ok)
                        if step == "open":
                            frames = look(cdp, t0, watch); row["screen"], row["text"] = settle(frames)
                            row["kb"] = (link.carried["down"] - b0) // 1000
                        else:
                            # Reads for five seconds, then goes two and a half screens down.
                            time.sleep(max(0, 5 + (watch > 20) * 3 - (time.monotonic() - t0)))
                            cdp.send("Input.synthesizeScrollGesture", {"x": 200, "y": 600, "yDistance": -1950, "speed": 8000, "preventFling": True, "gestureSourceType": "mouse"}); time.sleep(.1); row["at"] = cdp.send("Page.getLayoutMetrics")["cssVisualViewport"]["pageY"]
                            t1 = time.monotonic(); frames = look(cdp, t1, watch); row["screen"], _ = settle(frames)
                            row["kb"] = (link.carried["down"] - b0) // 1000
                        if os.environ.get("SHOTS"): Image.fromarray(frames[-1][1].astype("uint8")).save(f"{os.environ['SHOTS']}/{name}-{n}-{step}-{build}.png")
                        print(json.dumps(row), flush=True); ctx.close()
                    finally:
                        for p in ps: p.kill(); p.wait()
        chrome.close()

def local():
    import http.server, ssl
    subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-keyout", tmp / "s.key", "-out", tmp / "s.crt", "-days", "9", "-subj", "/CN=site", "-addext", f"subjectAltName=IP:{P.RELAY}", "-addext", "basicConstraints=critical,CA:FALSE"], check=True, capture_output=True)
    r = np.random.default_rng(1); words = ["".join(chr(97 + c) for c in r.integers(0, 26, r.integers(3, 10))) for _ in range(3000)]
    pics = {}
    for i in range(45):
        b = io.BytesIO(); Image.fromarray(r.integers(0, 255, (24 + i % 5 * 3, 36, 3), dtype="uint8")).resize((1200, 700 + i % 5 * 60), Image.BICUBIC).save(b, "JPEG", quality=85); pics[f"/i{i}.jpg"] = b.getvalue()
    text = lambda n: " ".join(words[i] for i in r.integers(0, 3000, n))
    html = "<!doctype html><html><head><meta name=viewport content='width=device-width'><title>t</title><style>img{width:100%}</style></head><body><h1>News</h1>" + "".join(f"<h2>{text(6)}</h2><img src=/i{i}.jpg {'width=1200 height=700' if i % 3 == 0 else ''}><p>{text(35)}</p>" for i in range(30)) + "</body></html>"
    menu = "<div style='display:none'>" + "".join(f"<img src=/i{i + 30}.jpg>" for i in range(15)) + "</div>"
    pages = {"/a": html.replace("<h1>", menu + "<h1>"), "/b": html.split("<img src=/i4.jpg")[0] + "".join(f"<p>{text(60)}</p>" for _ in range(40)) + "</body></html>"}
    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            time.sleep(.08); path = self.path.split("?")[0]; b = pics.get(path) or pages[path].encode()
            self.send_response(200); self.send_header("Content-Type", "image/jpeg" if path in pics else "text/html"); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
        def log_message(self, *a): pass
    s = http.server.ThreadingHTTPServer((P.RELAY, 443), H); c = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); c.load_cert_chain(tmp / "s.crt", tmp / "s.key")
    s.socket = c.wrap_socket(s.socket, server_side=True); threading.Thread(target=s.serve_forever, daemon=True).start()
    return [f"https://{P.RELAY}/a", f"https://{P.RELAY}/b"]

# Chrome runs inside the simulated network, so everything that starts it does too.
LOCAL_SITES = local() if LOCAL else None
def run():
    link.inside(); main()
t = threading.Thread(target=run); t.start(); t.join()
