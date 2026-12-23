"""crawl.py SKYMUX CHROME FOLDER PART PARTS: saves Express pages (front and two articles) of public sites."""
import pathlib, re, sys, tempfile, time
from express_live import load, start
from page_overlap import SITES, links, readable

skymux, browser = (str(pathlib.Path(p).resolve()) for p in sys.argv[1:3])
out, part, parts = pathlib.Path(sys.argv[3]), int(sys.argv[4]), int(sys.argv[5])
MORE = """https://www.cbsnews.com/ https://www.nbcnews.com/ https://www.wired.com/ https://www.nature.com/
https://www.nps.gov/yose/index.htm https://www.smithsonianmag.com/ https://www.space.com/ https://www.seriouseats.com/
https://www.britannica.com/ https://www.techcrunch.com/ https://www.pbs.org/newshour/ https://www.economist.com/""".split()
sites = (SITES + MORE)[part::parts]
client, processes, _ = start(skymux, pathlib.Path(tempfile.mkdtemp()), 18440, browser)
for site in sites:
    name = re.sub(r"\W+", "-", site.split("//")[1])[:40]
    try:
        status, _, front = load(client, site)
        if not readable(status, front):
            print(site, "not readable", status, flush=True)
            continue
        (out / f"{name}.0.html").write_bytes(front)
        n = 1
        for link in links(front, site)[:5]:
            time.sleep(0.5)
            status, _, body = load(client, link)
            if readable(status, body):
                (out / f"{name}.{n}.html").write_bytes(body)
                n += 1
            if n == 3:
                break
        print(site, n, flush=True)
    except Exception as e:
        print(site, repr(e), flush=True)
for p in processes:
    p.terminate()
