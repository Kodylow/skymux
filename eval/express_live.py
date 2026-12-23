#!/usr/bin/env python3
"""Open well-known public pages through Express and report which come out readable.

    eval/express_live.py path/to/skymux path/to/chrome-headless-shell report-folder [page...]

Runs a relay and a client on this machine. Opens each page once with a relay that runs scripts and
once with one that doesn't, one page at a time. The report folder gets a table, the pages and
pictures of them. A site's answer to a data center can differ from its answer to a person at home.
"""

import html.parser
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

PAGES = """
https://en.wikipedia.org/wiki/Airplane
https://www.bbc.com/news
https://apnews.com/
https://www.npr.org/
https://www.theguardian.com/international
https://www.cnn.com/
https://www.nytimes.com/
https://www.reuters.com/
https://www.aljazeera.com/
https://news.ycombinator.com/
https://www.reddit.com/r/travel/
https://stackoverflow.com/questions/11227809/why-is-processing-a-sorted-array-faster-than-processing-an-unsorted-array
https://github.com/rust-lang/rust
https://developer.mozilla.org/en-US/docs/Web/HTTP
https://doc.rust-lang.org/book/
https://docs.python.org/3/library/asyncio.html
https://react.dev/learn
https://vuejs.org/guide/introduction.html
https://petstore.swagger.io/
https://docsify.js.org/
https://todomvc.com/examples/react/dist/
https://www.nasa.gov/
https://www.weather.gov/
https://www.noaa.gov/
https://www.usa.gov/
https://www.gov.uk/browse/abroad
https://www.who.int/news-room/fact-sheets
https://www.tsa.gov/travel/security-screening/whatcanibring/all
https://www.flightaware.com/live/airport/KSFO
https://www.united.com/en/us
https://www.delta.com/
https://www.amazon.com/gp/bestsellers
https://www.ebay.com/b/Headphones/112529/bn_879608
https://www.ikea.com/us/en/cat/chairs-fu002/
https://www.allrecipes.com/recipe/10813/best-chocolate-chip-cookies/
https://www.imdb.com/title/tt0080339/
https://www.espn.com/
https://www.theverge.com/
https://arstechnica.com/
https://medium.com/
https://www.lonelyplanet.com/france/paris
https://www.gutenberg.org/ebooks/1342
https://www.openstreetmap.org/about
https://archive.org/details/texts
https://bsky.app/profile/bsky.app
https://mastodon.social/explore
""".split()

PHONE = (
    "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) "
    "Chrome/140.0.0.0 Mobile Safari/537.36"
)
REFUSAL = re.compile(
    r"enable javascript|javascript is (disabled|required)|access denied|verify you are|captcha|"
    r"unusual traffic|are you a robot|not a robot|request blocked|checking your browser|"
    r"just a moment|blocked by network security",
    re.IGNORECASE,
)
# Enough for a few sentences. Shorter pages than this are mostly refusals or empty shells.
READABLE_CHARACTERS = 400


class Text(html.parser.HTMLParser):
    """What a page says and how many pictures it holds."""

    def __init__(self):
        super().__init__()
        self.words, self.links, self.hidden = [], 0, 0

    def handle_starttag(self, tag, attrs):
        self.hidden += tag in ("style", "script", "title")
        self.links += tag == "a"

    def handle_endtag(self, tag):
        self.hidden -= tag in ("style", "script", "title")

    def handle_data(self, data):
        if self.hidden <= 0:
            self.words += data.split()


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *_):
        return None


BROWSE = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect)


def start(skymux, folder, port, browser):
    """A relay and a client. Returns the client's address and both processes."""
    keys = folder / "pki"
    if not keys.exists():
        subprocess.run([skymux, "keygen", "--out-dir", keys], check=True, capture_output=True)

    def run(name, *args):
        log = open(folder / f"{name}-{port}.log", "w")
        return subprocess.Popen([skymux, *args], stdout=log, stderr=log)

    script_args = ["--express-browser", browser] if browser else []
    relay = run(
        "relay", "relay", "--listen", f"127.0.0.1:{port}", "--ca-cert", keys / "ca.crt",
        "--cert", keys / "relay.crt", "--key", keys / "relay.key", "--express-pages", *script_args,
    )
    time.sleep(4)
    client = run(
        "client", "connect", "--relay", f"127.0.0.1:{port}", "--server-name", "localhost",
        "--ca-cert", keys / "ca.crt", "--cert", keys / "client.crt", "--key", keys / "client.key",
        "--socks-listen", f"127.0.0.1:{port + 1}", "--http-listen", f"127.0.0.1:{port + 2}",
        "--control-listen", f"127.0.0.1:{port + 3}",
    )
    time.sleep(3)
    log = (folder / f"relay-{port}.log").read_text()
    if browser and "Express can run scripts" not in log:
        sys.exit(f"the relay cannot run scripts:\n{log}")
    return f"http://127.0.0.1:{port + 2}", [relay, client]


def load(client, page):
    """The outcome, the seconds it took and the page."""
    address = f"{client}/page?url={urllib.parse.quote(page, safe='')}"
    headers = {
        "User-Agent": PHONE,
        "Accept-Language": "en-US,en;q=0.9",
        "Sec-Fetch-Dest": "document",
        "Sec-Fetch-Mode": "navigate",
        "Sec-Fetch-Site": "same-origin",
    }
    started = time.monotonic()
    try:
        with BROWSE.open(urllib.request.Request(address, headers=headers), timeout=60) as answer:
            body, status = answer.read(), answer.status
    except urllib.error.HTTPError as answer:
        body, status = answer.read(), answer.code
    except OSError as problem:
        return f"error: {problem}", time.monotonic() - started, b""
    return status, time.monotonic() - started, body


def judge(status, body):
    if status == 302:
        return "opens directly", ""
    text = Text()
    text.feed(body.decode("utf-8", "replace"))
    words = " ".join(text.words)
    if status != 200:
        return "failed", f"{status} {words[:120]}"
    pictures = body.count(b"data:image/")
    detail = f"{len(words):,} characters, {text.links} links, {pictures} pictures, {len(body) // 1024} KB"
    if len(words) < 3000 and REFUSAL.search(words):
        return "refused by the site", detail
    return ("readable" if len(words) >= READABLE_CHARACTERS else "too little text"), detail


def main():
    if len(sys.argv) < 4:
        sys.exit(__doc__)
    skymux, browser = (str(pathlib.Path(p).resolve()) for p in sys.argv[1:3])
    report = pathlib.Path(sys.argv[3])
    report.mkdir(parents=True, exist_ok=True)
    pages = sys.argv[4:] or PAGES
    folder = pathlib.Path(tempfile.mkdtemp())
    plain, one = start(skymux, folder, 18440, None)
    scripted, two = start(skymux, folder, 18450, browser)
    rows, readable = [], {"plain": 0, "scripted": 0}
    try:
        for page in pages:
            row = [page]
            for name, client in (("plain", plain), ("scripted", scripted)):
                status, seconds, body = load(client, page)
                verdict, detail = judge(status, body)
                readable[name] += verdict == "readable"
                row.append(f"{verdict} ({seconds:.1f} s){': ' + detail if detail else ''}")
                file = re.sub(r"\W+", "-", page.split("//")[1])[:60].strip("-") + f"-{name}.html"
                if body:
                    (report / file).write_bytes(body)
            rows.append(row)
            print(" | ".join(row), flush=True)
    finally:
        for process in one + two:
            process.terminate()
    table = ["| Page | Without scripts | With scripts |", "| --- | --- | --- |"]
    table += ["| " + " | ".join(cell.replace("|", "\\|") for cell in row) + " |" for row in rows]
    total = (
        f"Readable: {readable['scripted']} of {len(pages)} with scripts, "
        f"{readable['plain']} without."
    )
    print(total)
    (report / "report.md").write_text("\n".join([total, "", *table, ""]))
    for file in sorted(report.glob("*-scripted.html")):
        picture = f"--screenshot={file.with_suffix('.png').resolve()}"
        flags = ["--headless", "--no-sandbox", "--disable-gpu", "--hide-scrollbars", "--window-size=500,1400"]
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as profile:
            command = [browser, *flags, f"--user-data-dir={profile}", picture, file.resolve().as_uri()]
            subprocess.run(command, capture_output=True, timeout=60, env={**os.environ, "HOME": profile})


if __name__ == "__main__":
    main()
