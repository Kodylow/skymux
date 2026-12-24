#!/usr/bin/env python3
"""Turns published measurements of real connections into link recordings that `skymux-dev link` replays.

    python3 -I convert.py SOURCES OUT

SOURCES holds clones of the repositories in the table below, each in a folder of that name, checked out at the
commit given there. A source that is missing is skipped. README.md describes the format."""

import collections, csv, datetime, glob, gzip, io, json, os, random, re, statistics, sys, zipfile

SOURCES = {
    "geo_to_leo": ("comnetsAD/From_GEO_to_LEO_IMC2025", "MIT", "From GEO to LEO: First Look Into Starlink In-Flight Connectivity, IMC 2025"),
    "autobahn": ("sys-uos/Starlink-on-the-Autobahn", "CC-BY-SA-4.0", "Measuring Mobile Starlink Performance: A Comprehensive Look"),
    "sparktraces": ("hkust-spark/SparkTraces", "GPL-3.0", "Zhuge (SIGCOMM 2022), Hairpin (NSDI 2024) and PiTree"),
    "mahimahi": ("ravinet/mahimahi", "GPL-3.0", "Mahimahi: Accurate Record-and-Replay for HTTP"),
}
NETWORKS = {"AS206433": "Inmarsat (SITA OnAir)", "AS22351": "Intelsat", "AS31515": "Verizon Nederland exit", "AS40306": "Viasat", "AS64294": "Panasonic"}


def recording(source, file, kind, name, seconds, measured, assumed, **fields):
    repository, licence, credit = SOURCES[source]
    return {"schema": "skymux.link-recording.v1", "id": name, "kind": kind,
            "source": {"repository": repository, "commit": COMMITS[source], "file": file, "licence": licence, "credit": credit},
            "seconds": round(seconds, 1), "measured": measured, "assumed": assumed, **fields}


def smooth(values, digits=1):
    return [round(v, digits) for v in values]


# Planes on high satellites: 15 minutes apart, one speed test, up to 40 pings and up to 5 small downloads each

def delays_like(best, average, spread, worst, seed):
    """200 round trips with this least, mean, spread and most. Only their order is made up."""
    extra, chance = max(average - best, .1), random.Random(seed)
    spread = max(spread, .1)
    shape, scale = (extra / spread) ** 2, spread ** 2 / extra
    return smooth(min(worst, best + chance.gammavariate(shape, scale)) for _ in range(200))


def geo_flights(root):
    data = f"{root}/data/GEO_v_LEO/"
    tests = {}
    for path in sorted(glob.glob(data + "speedtest/*.json")):
        network, stamp = os.path.basename(path)[:-5].split("_")
        if network in NETWORKS:
            tests[network, int(stamp)] = json.load(open(path))
    pings, downloads = collections.defaultdict(list), collections.defaultdict(list)
    for path in sorted(glob.glob(data + "mtr/*GEO.txt.gz")):
        network, stamp = os.path.basename(path).split("_")[:2]
        lines = [line.split() for line in gzip.open(path, "rt") if "|--" in line]
        if lines and len(lines[-1]) >= 9 and float(lines[-1][2].rstrip("%")) < 100:
            loss, sent, _, average, best, worst, spread = [float(x.rstrip("%")) for x in lines[-1][2:9]]
            pings[network, int(stamp)].append((loss, sent, average, best, worst, spread))
    for path in sorted(glob.glob(data + "cdn/stats*GEO.gz")):
        _, network, stamp, site, _ = os.path.basename(path).split("_")
        t = {k: float(v) for k, v in re.findall(r"(\w+):([\d.]+) sec", gzip.open(path, "rt").read())}
        downloads[network, int(stamp)].append({"site": site, "name": round(t["t_dns"], 3), "tcp": round(t["t_connect"] - t["t_dns"], 3),
            "tls": round(t["t_appconnect"] - t["t_connect"], 3), "first_byte": round(t["t_starttransfer"] - t["t_appconnect"], 3), "rest": round(t["t_total"] - t["t_starttransfer"], 3)})
    for (network, stamp), test in sorted(tests.items()):
        seen, runs = downloads[network, stamp], pings[network, stamp]
        down, up = test["download"] / 1e6, test["upload"] / 1e6
        if down < .1 or up < .05 or not seen:
            continue
        assumed = ["rates stay the same for the whole time", "loss is even over time and split between the directions", "queue_ms"]
        if runs:
            best, worst = min(r[3] for r in runs), max(r[4] for r in runs)
            average, spread = statistics.mean(r[2] for r in runs), statistics.mean(r[5] for r in runs)
            loss = sum(r[0] / 100 * r[1] for r in runs) / sum(r[1] for r in runs)
            assumed.append("order of rtt_ms")
        else:
            best = min(d["first_byte"] for d in seen) * 1000 - 20
            average, spread, worst, loss = best + 25, 25, best + 200, 0
            assumed += ["rtt_ms, from the quickest first byte", "no loss"]
        splits = statistics.median(d["tcp"] for d in seen) < .1
        # A TLS 1.3 handshake is one round trip, like a request. What it takes beyond that is the new connection.
        quick = [d for d in seen if d["site"] != "microsoft"] or seen
        opening = max(0, statistics.median(d["tls"] for d in quick) - statistics.median(d["first_byte"] for d in quick)) if splits else 0
        # A small reply on an open connection is one round trip and the 20 ms or so that the site takes.
        extra = max(0, statistics.median(d["first_byte"] for d in seen) * 1000 - average - 20) if splits and runs else 0
        lossy = [round(1 - (1 - min(loss, .5)) ** .5, 4)]
        yield recording("geo_to_leo", f"data/GEO_v_LEO/*/{network}_{stamp}*", "plane-geo", f"geo-{network[2:]}-{stamp}", 20,
            ["down_mbps", "up_mbps", "least, mean, most and spread of rtt_ms", "share of packets lost", "splits_tcp", "split_open_ms", "split_extra_ms", "seen"], assumed,
            network=NETWORKS[network], step_ms=100, down_mbps=[round(down, 3)], up_mbps=[round(up, 3)], rtt_ms=delays_like(best, average, spread, worst, stamp),
            loss_down=lossy, loss_up=lossy, queue_ms=600, splits_tcp=splits, split_open_ms=round(opening * 1000), split_extra_ms=round(extra, 1), pings=int(sum(r[1] for r in runs)), seen=seen)


# Planes on Starlink: a packet every 10 ms for minutes, and what BBR moved each second

def outages(lost, step):
    """Two or more probes lost in a row become a stretch in which nothing arrives. Single ones become an even share."""
    stretches, single, start = [], 0, None
    for i, gone in enumerate([*lost, False]):
        if gone and start is None:
            start = i
        elif not gone and start is not None:
            if i - start > 1:
                stretches.append([start * step, (i - start) * step])
            else:
                single += 1
            start = None
    return stretches, [round(single / max(len(lost), 1), 5)]


def by_step(delays, probe, step):
    """Mean round trip in each step. Lost probes take over the one before."""
    last, filled = next(d for d in delays if d is not None), []
    for d in delays:
        last = d if d is not None else last
        filled.append(last)
    width = step // probe
    return smooth(statistics.mean(filled[i:i + width]) for i in range(0, len(filled) - width + 1, width))


def bbr_rates(root):
    """Mbps in each 200 ms of BBR downloads, from the server's count of bytes that arrived."""
    found = []
    for path in sorted(glob.glob(f"{root}/data/Starlink_Extension/tcp_file_transfer/*_bbr_client-socket-stats.log")):
        points = [(int(line.split(None, 1)[0]), int(m[1])) for line in open(path, errors="replace") if (m := re.search(r"bytes_acked:(\d+)", line))]
        rates, (since, before) = [], points[0]
        for now, done in points:
            if done < before:
                since, before = now, done
            elif now - since >= 200:
                rates.append((done - before) * 8 / 1000 / (now - since))
                since, before = now, done
        rates = rates[10:]  # BBR is still speeding up
        if len(rates) > 100:
            found.append((os.path.basename(path), points[0][0] / 1000, os.path.basename(path).split("_")[1], rates))
    return found


def starlink_flights(root):
    rates = bbr_rates(root)
    for path in sorted(glob.glob(f"{root}/data/Starlink_Extension/irtt/*.json")):
        name = os.path.basename(path)[:-5]
        exit_, _, stamp = name.split("_")
        run = json.load(open(path))
        trips = run["round_trips"]
        while trips and trips[-1]["lost"] != "false":  # the path moved to another exit, and this session never came back
            trips.pop()
        if len(trips) < 2000:
            continue
        delay = [t["delay"]["rtt"] / 1e6 if t["lost"] == "false" else None for t in trips]
        gone_up, up_loss = outages([t["lost"] in ("true", "true_up") for t in trips], 10)
        gone_down, down_loss = outages([t["lost"] in ("true", "true_down") for t in trips], 10)
        file, _, where, mbps = min(rates, key=lambda r: (r[2] != exit_, abs(r[1] - int(stamp))))
        whole = [sum(mbps[i:i + 5]) / len(mbps[i:i + 5]) for i in range(0, len(mbps), 5)]
        yield recording("geo_to_leo", f"data/Starlink_Extension/irtt/{name}.json", "plane-leo", f"starlink-plane-{exit_}-{stamp}", len(trips) / 100,
            ["rtt_ms", "loss and outages in each direction", f"down_mbps, by {file}"], ["down_mbps comes from another moment" + ("" if where == exit_ else " and another exit"), "up_mbps", "queue_ms", "splits_tcp"],
            network="Starlink", step_ms=50, down_mbps=smooth(v for v in whole for _ in range(20)), up_mbps=[30], rtt_ms=by_step(delay, 10, 50),
            loss_down=down_loss, loss_up=up_loss, outages_down=gone_down, outages_up=gone_up, queue_ms=60, splits_tcp=False)


def starlink_car(root):
    def rows(name):
        archive = zipfile.ZipFile(f"{root}/Data/Autobahn/{name}.zip")
        return csv.DictReader(io.TextIOWrapper(archive.open(archive.namelist()[0])))
    clock = lambda text: datetime.datetime.fromisoformat(text[:26]).timestamp()
    speeds = [(float(r["download"] or 0), float(r["upload"] or 0)) for r in rows("throughput")]
    delay, begun = [], None
    for r in rows("RTT_Loss"):
        begun = begun or clock(r["timestamp"])
        slot = round((clock(r["timestamp"]) - begun) * 50)
        delay += [None] * (slot + 1 - len(delay))
        delay[slot] = float(r["time"]) if r["lost"] == "False" and r["time"] else None
    for part in range(0, min(len(delay) // 15000, len(speeds) // 300), 2):
        mine, rate = delay[part * 15000:][:15000], speeds[part * 300:][:300]
        if sum(d is None for d in mine) > 7500 or statistics.mean(d for d, _ in rate) < 1:
            continue
        gone, loss = outages([d is None for d in mine], 20)
        yield recording("autobahn", "Data/Autobahn/RTT_Loss.zip, throughput.zip", "car-leo", f"starlink-car-{part:02}", 300,
            ["rtt_ms", "loss and outages", "down_mbps", "up_mbps"], ["the speeds come from another part of the same day's drive", "outages hit both directions", "queue_ms"],
            network="Starlink", step_ms=100, down_mbps=smooth(d for d, _ in rate for _ in range(10)), up_mbps=smooth(max(u, .1) for _, u in rate for _ in range(10)),
            rtt_ms=by_step(mine, 20, 100), loss_down=[loss[0] / 2], loss_up=[loss[0] / 2], outages_down=gone, outages_up=gone, queue_ms=60, splits_tcp=False)


def steady_steps(points, step):
    """The newest value at each step of a list of (seconds, value)."""
    out, i, start = [], 0, points[0][0]
    while start + len(out) * step <= points[-1][0]:
        while i + 1 < len(points) and points[i + 1][0] <= start + len(out) * step:
            i += 1
        out.append(round(points[i][1], 3))
    return out


def spark(root):
    kinds = {"Zhuge/rest-wifi": ("wifi-restaurant", 30, .2, .25), "Zhuge/office-wifi": ("wifi-office", 20, .2, .25), "Zhuge/4g": ("mobile-4g", 50, .2, .25), "PiTree/hsr": ("train-fast", 70, 1, .25)}
    for folder, (kind, rtt, step, share) in kinds.items():
        taken = set()
        for path in sorted(glob.glob(f"{root}/{folder}/*.log"), key=lambda p: int(re.search(r"(\d+)\.log", p)[1])):
            down = steady_steps([tuple(map(float, line.split())) for line in open(path) if line.strip()], step)
            if tuple(down) in taken:
                continue  # the source holds some runs twice
            taken.add(tuple(down))
            number = re.search(r"(\d+)\.log", path)[1]
            yield recording("sparktraces", os.path.relpath(path, root), kind, f"{kind}-{number}", len(down) * step, ["down_mbps"], [f"up_mbps is {share} of it", "rtt_ms", "no loss", "queue_ms"],
                step_ms=int(step * 1000), down_mbps=down, up_mbps=[round(max(v * share, .05), 3) for v in down], rtt_ms=[rtt], loss_down=[0], loss_up=[0], queue_ms=300, splits_tcp=False)


def mahimahi(root):
    for path in sorted(glob.glob(f"{root}/traces/*.down")):
        name = os.path.basename(path)[:-5]
        rates = []
        for end in (path, path[:-5] + ".up"):
            slots = collections.Counter(int(line) // 200 for line in open(end))
            rates.append([round(slots[i] * 1500 * 8 / 200_000, 2) for i in range(max(slots))])
        yield recording("mahimahi", f"traces/{name}.down, .up", "car-mobile", f"car-{name.lower()}", len(rates[0]) / 5, ["down_mbps", "up_mbps"], ["rtt_ms", "no loss", "queue_ms"],
            step_ms=200, down_mbps=rates[0], up_mbps=rates[1], rtt_ms=[50], loss_down=[0], loss_up=[0], queue_ms=500, splits_tcp=False)


def head(folder):
    git = f"{folder}/.git/"
    ref = open(git + "HEAD").read().strip()
    if not ref.startswith("ref: "):
        return ref
    if os.path.exists(git + ref[5:]):
        return open(git + ref[5:]).read().strip()
    return next(line.split()[0] for line in open(git + "packed-refs") if line.strip().endswith(ref[5:]))


COMMITS = {}
FILES = {"plane-geo": ("geo_to_leo", geo_flights), "plane-leo": ("geo_to_leo", starlink_flights), "car-leo": ("autobahn", starlink_car), "wifi-mobile-train": ("sparktraces", spark), "car-mobile": ("mahimahi", mahimahi)}

if __name__ == "__main__":
    sources, out = sys.argv[1:3]
    os.makedirs(out, exist_ok=True)
    for file, (source, convert) in FILES.items():
        root = f"{sources}/{source}"
        if not os.path.isdir(root):
            print(f"{file}: {root} is missing, skipped")
            continue
        COMMITS[source] = head(root)
        found = list(convert(root))
        with open(f"{out}/{file}.jsonl", "w") as f:
            f.writelines(json.dumps(r, separators=(",", ":")) + "\n" for r in found)
        print(f"{file}: {len(found)} recordings, {os.path.getsize(f'{out}/{file}.jsonl') // 1000} KB")
