#!/usr/bin/env python3
"""See which stories SkyMux packs from the front pages of real sites.

    eval/packing_live.py path/to/skymux path/to/chrome-headless-shell

Saves each front page, turns packing on and prints what arrived, and the front page without images,
so that the choice of links can be judged and tried again without the site.
"""

import base64
import json
import lzma
import os
import pathlib
import re
import sys
import tempfile
import time
import urllib.parse
import urllib.request

from express_live import BROWSE, PHONE, Text, load, start

SITES = """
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
https://www.lonelyplanet.com/
https://www.allrecipes.com/
https://www.lemonde.fr/
https://www.spiegel.de/
https://elpais.com/
https://www3.nhk.or.jp/news/
https://www.tagesschau.de/
https://g1.globo.com/
https://timesofindia.indiatimes.com/
https://www.wired.com/
https://www.nature.com/
https://en.wikipedia.org/wiki/Main_Page
https://news.ycombinator.com/
https://lobste.rs/
https://daringfireball.net/
https://simonwillison.net/
https://www.reuters.com/
https://www.nytimes.com/
https://www.reddit.com/r/aviation/
https://github.blog/
""".split()


def press(client, path, form):
    data = urllib.parse.urlencode(form).encode()
    headers = {"Origin": client, "User-Agent": PHONE, "Accept-Language": "en-US,en;q=0.9"}
    with BROWSE.open(urllib.request.Request(client + path, data, headers), timeout=90) as answer:
        return answer.read().decode()


def words(body):
    text = Text()
    text.feed(body.decode("utf-8", "replace"))
    return len(" ".join(text.words))


def saved(folder):
    lines = [open(f, "rb").readline() for f in folder.glob("*.page")]
    return [json.loads(line) for line in lines]


def main():
    skymux, browser = (str(pathlib.Path(p).resolve()) for p in sys.argv[1:3])
    home = pathlib.Path(tempfile.mkdtemp())
    os.environ["HOME"] = str(home)
    pages = home / ".config/skymux/pages"
    client, processes, _ = start(skymux, home, 18440, browser)
    try:
        for site in SITES:
            row = {"site": site, "stories": []}
            try:
                answer = press(client, "/save", {"url": site})
            except OSError as problem:
                answer = getattr(problem, "read", lambda: str(problem).encode())().decode()
            if "Saved for the flight</h1>" not in answer:
                row["not_saved"] = re.findall(r"<h1>.*?</p>", answer, re.S)[:1]
                print("ROW", json.dumps(row), flush=True)
                continue
            began = time.monotonic()
            press(client, "/pack", {"on": "on", "links": "on"})
            state = pages / "pack.json"
            while not json.loads(state.read_text())["packed_at"] and time.monotonic() - began < 150:
                time.sleep(0.2)
            row["seconds"] = round(time.monotonic() - began, 1)
            for page in saved(pages):
                if page["kind"] == "linked":
                    body = load(client, page["url"])[2]
                    row["stories"].append([page["url"], page["title"], words(body), len(body) // 1000])
            row["skipped"] = json.loads(state.read_text())["skipped"]
            front = re.sub(rb"<style>.*?</style>|data:[^)\"' ]+", b"", load(client, site)[2], flags=re.S)
            print("ROW", json.dumps(row), flush=True)
            print("FRONT", site, base64.b64encode(lzma.compress(front)).decode(), flush=True)
            press(client, "/pack", {})
            press(client, "/unpack", {})
            press(client, "/remove", {"url": site})
    finally:
        for process in processes:
            process.terminate()


if __name__ == "__main__":
    main()
