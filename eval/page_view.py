"""page_view.py PAGES...: how much of what an Express page sends does a phone's first screen need?"""
import base64, http.server, io, json, pathlib, re, statistics as st, sys, threading
from PIL import Image
from playwright.sync_api import sync_playwright

W, H, DPR = 412, 780, 2.625
BLOCK = re.compile(rb"<style>([^<]{0,300}?skymux-[ib][^<]*?data:image/([a-z+]+);base64,([A-Za-z0-9+/=]+)[^<]*)</style>")
ID = re.compile(rb"skymux-([ib])([0-9a-f]+)")
files = sorted(p for d in sys.argv[1:] for p in pathlib.Path(d).glob("*.html"))
body = lambda p: (lambda r: r.split(b"\r\n\r\n", 1)[1] if r.startswith(b"HTTP/") else r)(p.read_bytes())

class Serve(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        b = body(files[int(self.path[1:])]) if self.path[1:].isdigit() else b""
        self.send_response(200); self.send_header("Content-Type", "text/html; charset=utf-8"); self.end_headers(); self.wfile.write(b)
    def log_message(self, *a): pass
server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Serve)
threading.Thread(target=server.serve_forever, daemon=True).start()

LOOK = """() => [...document.querySelectorAll('[class*=skymux-i],[class*=skymux-b]')].map(e => {
  const r = e.getBoundingClientRect(), m = [...e.classList].filter(c => /^skymux-[ib][0-9a-f]/.test(c));
  return [m, r.top + scrollY, r.left, r.width, r.height, e.checkVisibility()] })"""

def small(raw, kind, width):
    """The picture again at the width it is shown."""
    if kind == b"svg+xml" or len(raw) <= 2000: return len(raw)
    im = Image.open(io.BytesIO(raw)); im = im.convert("RGBA" if im.mode in ("RGBA", "LA", "P") else "RGB")
    if im.width <= width * 1.15: return len(raw)
    b = io.BytesIO(); im.resize((width, max(1, im.height * width // im.width)), Image.LANCZOS).save(b, "WEBP", quality=45, method=2)
    return min(len(raw), len(b.getvalue()))

rows = []
with sync_playwright() as p:
    page = p.chromium.launch(channel="chrome").new_context(viewport={"width": W, "height": H}, device_scale_factor=DPR, is_mobile=True, java_script_enabled=True).new_page()
    for n, f in enumerate(files):
        try:
            b = body(f)
            page.goto(f"http://127.0.0.1:{server.server_port}/{n}", wait_until="load", timeout=30000)
            seen = {}
            for classes, top, left, width, height, visible in page.evaluate(LOOK):
                for c in classes:
                    if visible and width >= 1 and height >= 1 and left < W and left + width > 0:
                        t, w = seen.get(c, (1e9, 0)); seen[c] = (min(t, top), max(w, width))
            full, order, at = {}, [], 0
            for m in BLOCK.finditer(b):
                raw = base64.b64decode(m[3] + b"=="); at += len(raw)
                names = {f"skymux-{a.decode()}{i.decode()}" for a, i in ID.findall(m[1])}
                key = sorted(names)[0]; full[key] = (raw, m[2], names, at)
            text = len(b) - sum(len(m[0]) for m in BLOCK.finditer(b))
            place = {k: min((seen[c] for c in v[2] if c in seen), default=None) for k, v in full.items()}
            size = lambda k, w: small(full[k][0], full[k][1], min(640, max(48, int(w * DPR))))
            screen = [k for k, v in place.items() if v and v[0] < H]
            near = [k for k, v in place.items() if v and v[0] < H + 1250]
            far = [k for k, v in place.items() if v and v[0] < H + 2500]
            row = dict(page=f.name, pictures=len(full), all=at, hidden=sum(v is None for v in place.values()),
                       on_screen=len(screen), today_until_screen=max((full[k][3] for k in screen), default=0),
                       screen_as_sent=sum(len(full[k][0]) for k in screen), screen=sum(size(k, place[k][1]) for k in screen),
                       near=sum(size(k, place[k][1]) for k in near), near_n=len(near), far=sum(size(k, place[k][1]) for k in far),
                       all_sized=sum(size(k, v[1]) for k, v in place.items() if v))
            rows.append(row); print(json.dumps(row), flush=True)
        except Exception as e:
            print(f.name, repr(e)[:200], flush=True)
med = lambda k, R: round(st.median(r[k] for r in R) / (1 if k in ("pictures", "on_screen", "near_n", "hidden") else 1000), 1)
for kind, R in (("front", [r for r in rows if r["page"].endswith(".0.html")]), ("article", [r for r in rows if not r["page"].endswith(".0.html")])):
    print(kind, len(R), "medians", {k: med(k, R) for k in rows[0] if k != "page"})
    print("   totals KB", {k: round(sum(r[k] for r in R) / 1000) for k in rows[0] if k != "page"})
