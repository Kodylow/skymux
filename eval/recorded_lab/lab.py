#!/usr/bin/env python3
"""lab.py BIN CHROME SHELL NODE RECORDINGS PLAN PART PARTS: opens real sites over recorded links. Needs root."""
import base64, zlib, statistics, concurrent.futures, itertools, json, os, pathlib, random, subprocess, sys, tempfile, threading, time
BIN, CHROME, SHELL, NODE, REC = [pathlib.Path(a).resolve() for a in sys.argv[1:6]]
PLAN = json.loads(pathlib.Path(sys.argv[6]).read_text()); PART, PARTS = int(sys.argv[7]), int(sys.argv[8])
HERE = pathlib.Path(__file__).resolve().parent; EXT = {"ext": HERE.parent.parent / "extension", "old": HERE / "ext-old"}; TMP = pathlib.Path(tempfile.mkdtemp()); KEYS = TMP / "pki"
subprocess.run([BIN / "skymux", "keygen", "--out-dir", KEYS], check=True, capture_output=True)
R = {}
for f in REC.glob("*.jsonl"):
    for l in open(f): r = json.loads(l); R[r["id"]] = (f, r)
R["none"] = (TMP / "none.jsonl", dict(json.loads(open(REC / "fixed.jsonl").readline()), id="none", down_mbps=[1000], up_mbps=[1000], rtt_ms=[1], loss_down=[0], loss_up=[0], queue_ms=50))
R["none"][0].write_text(json.dumps(R["none"][1]) + "\n")
core = []
for want in PLAN["links"]:
    ids = sorted(i for i, (f, r) in R.items() if f.stem in want["files"] and want["mbps"][0] <= statistics.mean(r["down_mbps"]) < want["mbps"][1] and r["splits_tcp"] == want.get("splits", r["splits_tcp"]))
    core += random.Random(str(want["files"])).sample(ids, min(want["n"], len(ids)))
random.Random(3).shuffle(core)
S = PLAN["sites"]; k = PLAN["sites_each"]
jobs = [(rec, S[(n * k + j) % len(S)], run) for run in range(PLAN.get("from", 0), PLAN.get("from", 0) + PLAN.get("runs", 1)) for n, rec in enumerate(core) for j in range(k)]
random.Random(5).shuffle(jobs); jobs = jobs[PART::PARTS]
ports = itertools.count(9000); say = threading.Lock(); END = time.time() + PLAN.get("budget", 2700)
INNER = """export SKTRACE=$LOG.tc; if [ "$HOW" = direct ]; then "$BIN/skymux" connect --direct >$LOG.c 2>&1 & C=$!; elif [ "$HOW" != plain ] && [ "$HOW" != ideal ]; then "$BIN/$EXE" connect --carriers ${CARRIERS:-8} $MORE --relay $SKYMUX_GROUND:$PORT --server-name localhost --ca-cert $KEYS/ca.crt --cert $KEYS/client.crt --key $KEYS/client.key >$LOG.c 2>&1 & C=$!; fi
URL="${URL//GROUND/$SKYMUX_GROUND}"; FIRST="${FIRST//GROUND/$SKYMUX_GROUND}"; sleep $WARM; for w in $SITES; do timeout 20 curl -sk -o /dev/null -x 127.0.0.1:8080 "$w"; done; "$NODE" "$JS" "$CHROME" "$PROXY" "$URL" "$PIN" $LIMIT "$EXT" "$LINKS"; [ -n "$C" ] && kill $C; exit 0"""
def one(rec, site, run, system):
    real = rec; file, r = R["none" if system == "ideal" else rec]; how, _, opt = system.partition("/"); port = next(ports); log = TMP / f"log{port}"; relay = None
    sky = how not in ("plain", "direct", "ideal"); exe = PLAN.get("exe", {}).get(opt, "skymux")
    rtt = sorted(r["rtt_ms"])[len(r["rtt_ms"]) // 2] / 1000
    warm = min(40, 3 + 8 * rtt + 2.2 * r.get("split_open_ms", 0) / 1000)
    dwell = random.Random(f"d{rec}{site}{run}").choice(PLAN["dwell"])
    at = random.Random(f"{rec}{site}{run}").uniform(0, r["seconds"])
    if opt == "early": at -= 30; warm += 30
    at %= r["seconds"]
    if sky:
        relay = subprocess.Popen([BIN / exe, "relay", "--listen", f"0.0.0.0:{port}", "--ca-cert", KEYS / "ca.crt", "--cert", KEYS / "relay.crt", "--key", KEYS / "relay.key", "--express-pages", "--express-browser", SHELL] + PLAN.get("relay", []), stdout=open(f"{log}.r", "w"), stderr=subprocess.STDOUT, env=dict(os.environ, SKTRACE=f"{log}.tr", **PLAN.get("env", {}).get(opt, {})))
    from urllib.parse import quote
    url = f"http://127.0.0.1:8080/page?url={quote(site, safe='')}" if how == "express" else site
    env = dict(os.environ, HOW=how, EXE=exe, BIN=str(BIN), KEYS=str(KEYS), PORT=str(port), WARM=f"{warm:.1f}", NODE=str(NODE), JS=str(HERE / "open.js"), CHROME=str(CHROME), SITES=PLAN.get("sites_before", {}).get(opt, ""), PROXY=PLAN.get("proxy", {}).get(opt, "127.0.0.1:8080") if how not in ("plain", "ideal", "express") else "-", EXT=str(EXT[opt]) if opt in EXT else "-", LINKS=str(EXT["ext"] / "links.js"), DWELL=str(dwell), PICK=f"{rec}{site}{run}", PIN=PLAN.get("pin", ""), FIRST=PLAN.get("first", ""), EARLY=PLAN.get("early", ""), READ=str(random.Random(f"r{rec}{site}{run}").choice(PLAN["read"])), URL=url, LIMIT="60", LOG=str(log), MORE=PLAN.get("args", {}).get(opt, ""), CARRIERS=str(PLAN.get("carriers", {}).get(opt, 8)), RUST_LOG="error", SKTRACE=f"{log}.tl", **PLAN.get("env", {}).get(opt, {}))
    cmd = [BIN / "skymux-dev", "link", file, "--id", r["id"], "--from", f"{at:.2f}", "--seed", str(run + 1), "--internet", PLAN.get("dns", "8.8.8.8"), "--report", f"{log}.j", "--detour-ms", str(PLAN.get("detour", {}).get(opt, 0))] + (["--whole-tcp"] if opt == "whole" else []) + ["--", "bash", "-c", INNER]
    try:
        ran = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=240)
        lines = [l for l in ran.stdout.splitlines() if l.startswith("{")]
        out = json.loads(lines[-1]) if lines else {"error": ran.stderr[-300:]}
        c = json.loads(open(f"{log}.j").read()); out["kb"] = [c["down"]["bytes"] // 1000, c["up"]["bytes"] // 1000]
    except Exception as e: out = {"error": repr(e)[:300]}
    if relay: relay.kill(); relay.wait()
    k = out.get("click") or {}
    if k.get("tf"):
        def cut(kind, before):
            try: lines = open(f"{log}.{kind}").read().splitlines()
            except OSError: return ""
            keep = []
            for l in lines:
                p = l.split(" ", 2)
                try: t = float(p[0]) - k["t"]
                except ValueError: continue
                if len(p) > 2 and (p[1] in "Oo" or -before < t < k["tp"] - k["t"] + 200): keep.append(f"{t:.0f} {p[1]} {p[2]}")
            return base64.b85encode(zlib.compress("\n".join(keep).encode(), 9)).decode()
        out["trace"] = {kind: cut(kind, 3000) for kind in ("tr", "tc", "tl")}
    with say: print("ROW " + json.dumps(dict(out, rec=rec, site=site, run=run, system=system, dwell=dwell)), flush=True)
def block(job):
    rec, site, run = job; r = R[rec][1]; systems = list(PLAN["systems"])
    if r["splits_tcp"]: systems += PLAN.get("split_only", [])
    random.Random(f"o{rec}{site}{run}").shuffle(systems)
    for s in systems:
        if time.time() > END: return
        one(rec, site, run, s)
with concurrent.futures.ThreadPoolExecutor(PLAN.get("workers", 2)) as pool: list(pool.map(block, jobs))
print("END", flush=True)
