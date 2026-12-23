#!/usr/bin/env python3
"""Measure how much of an Express page the reader already has from the page before it.

    eval/page_overlap.py path/to/skymux path/to/chrome-headless-shell report-folder

Opens the front page of public sites through Express, then two pages it links to. Compresses the
text of the second alone, and again with the earlier pages as a dictionary.
"""

import base64
import html
import json
import pathlib
import re
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.parse

from express_live import READABLE_CHARACTERS, Text, load, start

SITES = """
https://en.wikipedia.org/wiki/Airplane
https://www.bbc.com/news
https://apnews.com/
https://www.npr.org/
https://www.theguardian.com/international
https://www.aljazeera.com/
https://www.cnn.com/
https://arstechnica.com/
https://www.theverge.com/
https://www.espn.com/
https://www.nasa.gov/
https://www.noaa.gov/
https://www.gov.uk/browse/abroad
https://www.who.int/news-room/fact-sheets
https://developer.mozilla.org/en-US/docs/Web/HTTP
https://doc.rust-lang.org/book/
https://docs.python.org/3/library/index.html
https://react.dev/learn
https://www.allrecipes.com/recipes/
https://www.lonelyplanet.com/france
https://www.gutenberg.org/ebooks/1342
https://github.com/rust-lang/rust
""".split()
LEVEL = "-12"  # What the relay uses.
IMAGE = re.compile(rb"data:image/[a-z+]+;base64,([A-Za-z0-9+/=]+)")


def links(body, page):
    """Same-site pages, those that look most like an article first."""
    host = urllib.parse.urlsplit(page).netloc
    found = {}
    for href in re.findall(rb'href="([^"]+)"', body):
        target = html.unescape(href.decode("utf-8", "replace"))
        inner = urllib.parse.parse_qs(urllib.parse.urlsplit(target).query).get("url")
        if "/page?" in target and inner:
            target = inner[0]
        parts = urllib.parse.urlsplit(urllib.parse.urljoin(page, target))
        if parts.netloc == host and len(parts.path) > 8 and ":" not in parts.path:
            found.setdefault(parts._replace(fragment="", query="").geturl())
    found.pop(page, None)
    return sorted(found, key=lambda u: -(u.count("-") * 10 + u.count("/")))


def compressed(folder, text, dictionary=None):
    (folder / "text").write_bytes(text)
    command = ["zstd", LEVEL, "-q", "-c"]
    if dictionary:
        (folder / "dictionary").write_bytes(dictionary)
        command += ["-D", folder / "dictionary"]
    return len(subprocess.run([*command, folder / "text"], check=True, capture_output=True).stdout)


def readable(status, body):
    text = Text()
    text.feed(body.decode("utf-8", "replace"))
    return status == 200 and len(" ".join(text.words)) >= READABLE_CHARACTERS


def main():
    skymux, browser = (str(pathlib.Path(p).resolve()) for p in sys.argv[1:3])
    report = pathlib.Path(sys.argv[3])
    report.mkdir(parents=True, exist_ok=True)
    folder = pathlib.Path(tempfile.mkdtemp())
    client, processes, _ = start(skymux, folder, 18440, browser)
    rows = []
    try:
        for site in SITES:
            status, _, front = load(client, site)
            if not readable(status, front):
                print(site, "front page not readable", status, flush=True)
                continue
            pages = []
            for link in links(front, site)[:6]:
                time.sleep(1)
                status, _, body = load(client, link)
                if readable(status, body):
                    pages.append((link, body))
                if len(pages) == 2:
                    break
            if len(pages) < 2:
                print(site, "fewer than two readable pages", flush=True)
                continue
            texts = [IMAGE.sub(b"", b) for b in (front, pages[0][1], pages[1][1])]
            images = [set(IMAGE.findall(b)) for b in (front, pages[0][1], pages[1][1])]
            size = lambda group: sum(len(base64.b64decode(i + b"==")) for i in group)
            row = {
                "first": pages[0][0],
                "second": pages[1][0],
                "raw": len(texts[2]),
                "alone": compressed(folder, texts[2]),
                "after_first": compressed(folder, texts[2], texts[1]),
                "after_both": compressed(folder, texts[2], texts[0] + texts[1]),
                "first_after_front": compressed(folder, texts[1], texts[0]),
                "first_alone": compressed(folder, texts[1]),
                "images": size(images[2]),
                "images_seen": size(images[2] & (images[0] | images[1])),
            }
            rows.append(row)
            print(json.dumps(row), flush=True)
    finally:
        for process in processes:
            process.terminate()
    (report / "overlap.json").write_text(json.dumps(rows, indent=1))
    if rows:
        for key in ("after_first", "after_both"):
            left = [r[key] / r["alone"] for r in rows]
            print(f"{key}: median {statistics.median(left):.0%} of the size alone, {len(rows)} sites")


if __name__ == "__main__":
    main()
