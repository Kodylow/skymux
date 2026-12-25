#!/usr/bin/env python3
"""Open well-known public pages through Express and report which come out readable.

    eval/express_live.py path/to/skymux path/to/chrome-headless-shell report-folder [1/2 | page...]

Runs two relays, each with a client, on this machine and opens each page once. Every relay loads one
page at a time, so what it says belongs to that page. `1/2` opens every other page of the list, and `2/2`
the rest, for two machines. The report folder gets a table with the relays'
reasons, the pages and pictures of them. Where a page has a search, it is used once.
A site's answer to a data center can differ from its answer to a person at home.
"""

import html
import html.parser
import os
import pathlib
import queue
import re
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import Counter
from concurrent.futures import ThreadPoolExecutor

PAGES = """
https://en.wikipedia.org/wiki/Airplane
https://www.bbc.com/news
https://www.bbc.co.uk/news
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
SEARCH_FOR = "airplane"
LANES = 2  # With more, nasa.gov ran out of time on a GitHub machine, which it does not on its own.


class Text(html.parser.HTMLParser):
    """What a page says and how many pictures it holds."""

    def __init__(self):
        super().__init__()
        self.words, self.links, self.hidden = [], 0, 0

    def handle_starttag(self, tag, attrs):
        self.hidden += tag in ("style", "script", "title")
        self.links += tag == "a"

    def handle_endtag(self, tag):
        # Pages close elements that they never opened.
        self.hidden = max(0, self.hidden - (tag in ("style", "script", "title")))

    def handle_data(self, data):
        if self.hidden <= 0:
            self.words += data.split()


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *_):
        return None


BROWSE = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect)


def start(skymux, folder, port, browser):
    """A relay and a client. Returns the client's address, both processes and the relay's log."""
    keys = folder / "pki"

    def run(name, *args):
        log = open(folder / f"{name}-{port}.log", "w")
        reasons = {**os.environ, "RUST_LOG": "info,skymux_relay::express=debug", "NO_COLOR": "1"}
        return subprocess.Popen([skymux, *args], stdout=log, stderr=log, env=reasons)

    relay = run(
        "relay", "relay", "--listen", f"127.0.0.1:{port}", "--ca-cert", keys / "ca.crt",
        "--cert", keys / "relay.crt", "--key", keys / "relay.key", "--express-pages",
        "--express-browser", browser,
    )
    time.sleep(4)
    client = run(
        "client", "connect", "--relay", f"127.0.0.1:{port}", "--server-name", "localhost",
        "--ca-cert", keys / "ca.crt", "--cert", keys / "client.crt", "--key", keys / "client.key",
        "--socks-listen", f"127.0.0.1:{port + 1}", "--http-listen", f"127.0.0.1:{port + 2}",
        "--control-listen", f"127.0.0.1:{port + 3}",
    )
    time.sleep(3)
    log = folder / f"relay-{port}.log"
    if "Express can run scripts" not in log.read_text():
        sys.exit(f"the relay cannot run scripts:\n{log.read_text()}")
    return f"http://127.0.0.1:{port + 2}", [relay, client], log


def page_address(client, page):
    return f"{client}/page?url={urllib.parse.quote(page, safe='')}"


def load(address):
    """The outcome, the seconds it took and what came."""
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


class SearchBox(html.parser.HTMLParser):
    """The fields of the search under the client's bar, which is the first form of a page."""

    def __init__(self):
        super().__init__()
        self.fields, self.is_open = [], False

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if tag == "form":
            self.is_open = attrs.get("action") == "/find" and not self.fields
        elif tag == "input" and self.is_open:
            self.fields.append((attrs.get("name"), attrs.get("value", SEARCH_FOR)))

    def handle_endtag(self, tag):
        self.is_open = self.is_open and tag != "form"


def search(client, body):
    """What came of searching the page, or nothing when it has no search."""
    box = SearchBox()
    box.feed(body.decode("utf-8", "replace"))
    if not box.fields:
        return ""
    _, _, step = load(f"{client}/find?{urllib.parse.urlencode(box.fields)}")
    found = re.search(r'content="0;url=([^"]+)"', step.decode())
    if not found:
        return "search failed"
    to = html.unescape(found[1])
    if not to.startswith("/page?"):
        return "search opens directly"
    status, seconds, answer = load(client + to)
    verdict, detail = judge(status, answer)
    if verdict == "readable":
        text = Text()
        text.feed(answer.decode("utf-8", "replace"))
        count = " ".join(text.words).lower().count(SEARCH_FOR)
        # Fewer can be a heading over nothing, or results that use other words.
        verdict = f"shows results ({count} mentions)" if count >= 3 else f"names it only {count} times"
    return f"search {verdict} in {seconds:.1f} s, {detail.split(':')[0]}"


def judge(status, body):
    """A verdict and what it rests on."""
    if status == 302:
        return "opens directly", ""
    text = Text()
    text.feed(body.decode("utf-8", "replace"))
    words = " ".join(text.words)
    if status != 200:
        return "failed", f"{status} {words[:120]}"
    pictures = body.count(b"data:image/")
    size = f"{len(words):,} characters, {text.links} links, {pictures} pictures, {len(body) // 1024} KB"
    # The first words are the client's own bar.
    detail = f"{size}: {words[80:280]}"
    if len(words) < 3000 and REFUSAL.search(words):
        return "refused by the site", detail
    return ("readable" if len(words) >= READABLE_CHARACTERS else "too little text"), detail


def reasons(log, start):
    """What the relay said since `start`, most frequent first, and where its log now ends."""
    said = log.read_text()
    lines = re.findall(r" (?:DEBUG|WARN) (.*)", said[start:])
    counted = Counter(lines).most_common(4)
    return "; ".join(f"{line} (x{n})" if n > 1 else line for line, n in counted), len(said)


def take_picture(browser, file):
    flags = ["--headless", "--no-sandbox", "--disable-gpu", "--hide-scrollbars"]
    picture = f"--screenshot={file.with_suffix('.png').resolve()}"
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as profile:
        command = [browser, *flags, "--window-size=500,1400", f"--user-data-dir={profile}", picture]
        environment = {**os.environ, "HOME": profile}
        subprocess.run([*command, file.resolve().as_uri()], capture_output=True, timeout=60, env=environment)


def open_pages(skymux, browser, folder, port, waiting, rows, report):
    """Takes pages from `waiting` until none is left, and puts what came of each into `rows`."""
    client, processes, log = start(skymux, folder, port, browser)
    seen = len(log.read_text())
    try:
        while True:
            try:
                page = waiting.get_nowait()
            except queue.Empty:
                break
            status, seconds, body = load(page_address(client, page))
            verdict, detail = judge(status, body)
            why, seen = reasons(log, seen)
            searched = search(client, body) if status == 200 else ""
            if searched and "shows results" not in searched:
                searched += f" ({reasons(log, seen)[0]})"
            rows[page] = [page, verdict, f"{seconds:.1f} s", detail, searched, why]
            seen = len(log.read_text())
            print(" | ".join(rows[page]), flush=True)
            if status == 200:
                name = re.sub(r"\W+", "-", page.split("//")[1])[:60].strip("-")
                file = report / f"{name}.html"
                file.write_bytes(body)
                take_picture(browser, file)
    finally:
        for process in processes:
            process.terminate()


def main():
    if len(sys.argv) < 4:
        sys.exit(__doc__)
    skymux, browser = (str(pathlib.Path(p).resolve()) for p in sys.argv[1:3])
    report = pathlib.Path(sys.argv[3])
    report.mkdir(parents=True, exist_ok=True)
    pages = sys.argv[4:] or PAGES
    if part := re.fullmatch(r"(\d+)/(\d+)", pages[0]):
        pages = PAGES[int(part[1]) - 1 :: int(part[2])]
    lanes = min(LANES, len(pages))
    folder = pathlib.Path(tempfile.mkdtemp())
    subprocess.run([skymux, "keygen", "--out-dir", folder / "pki"], check=True, capture_output=True)
    waiting, rows = queue.SimpleQueue(), {}
    for page in pages:
        waiting.put(page)
    with ThreadPoolExecutor(lanes) as pool:
        ports = [18440 + 10 * lane for lane in range(lanes)]
        for lane in [pool.submit(open_pages, skymux, browser, folder, port, waiting, rows, report) for port in ports]:
            lane.result()
    rows = [rows[page] for page in pages]
    verdicts = Counter(row[1] for row in rows)
    total = f"Of {len(pages)} pages: " + ", ".join(f"{n} {v}" for v, n in verdicts.most_common()) + "."
    print(total)
    table = ["| Page | Result | Time | What came | Search | What the relay said |", "| --- " * 6 + "|"]
    table += ["| " + " | ".join(cell.replace("|", "\\|") for cell in row) + " |" for row in rows]
    (report / "report.md").write_text("\n".join([total, "", *table, ""]))


if __name__ == "__main__":
    main()
