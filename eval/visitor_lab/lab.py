#!/usr/bin/env python3
"""lab.py BIN CHROME SHELL NODE RECORDINGS PLAN PART PARTS: opens real sites over recorded links. Needs root."""
import concurrent.futures, itertools, json, os, pathlib, random, subprocess, sys, tempfile, threading, time
BIN, CHROME, SHELL, NODE, REC = [pathlib.Path(a).resolve() for a in sys.argv[1:6]]
PLAN = json.loads(pathlib.Path(sys.argv[6]).read_text()); PART, PARTS = int(sys.argv[7]), int(sys.argv[8])
HERE = pathlib.Path(__file__).resolve().parent; EXT = HERE.parent.parent / "extension"; TMP = pathlib.Path(tempfile.mkdtemp()); KEYS = TMP / "pki"
subprocess.run([BIN / "skymux", "keygen", "--out-dir", KEYS], check=True, capture_output=True)
subprocess.run(f"openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout {TMP}/s.key -out {TMP}/s.crt -days 9 -subj /CN=skymux.example -addext subjectAltName=DNS:skymux.example", shell=True, check=True, capture_output=True)
PIN = subprocess.run(f"openssl x509 -in {TMP}/s.crt -pubkey -noout | openssl pkey -pubin -outform der | openssl dgst -sha256 -binary | base64", shell=True, check=True, capture_output=True, text=True).stdout.strip()
R = {}
for f in REC.glob("*.jsonl"):
    for l in open(f): r = json.loads(l); R[r["id"]] = (f, r)
core = PLAN.get("core") or [i for _, i in json.load(open(REC / "core.json"))]
S = PLAN["sites"]; k = PLAN["sites_each"]
jobs = [(rec, S[(n * k + j) % len(S)], run) for run in range(PLAN.get("runs", 1)) for n, rec in enumerate(core) for j in range(k)]
random.Random(5).shuffle(jobs); jobs = jobs[PART::PARTS]
ports = itertools.count(9000); say = threading.Lock(); END = time.time() + PLAN.get("budget", 2700)
INNER = """if [ "$HOW" = direct ]; then "$BIN/skymux" connect --direct >$LOG.c 2>&1 & C=$!; elif [ "$HOW" != plain ] && [ "$HOW" != visitor ]; then "$BIN/skymux" connect --relay $SKYMUX_GROUND:$PORT --server-name localhost --ca-cert $KEYS/ca.crt --cert $KEYS/client.crt --key $KEYS/client.key >$LOG.c 2>&1 & C=$!; fi
URL="${URL//GROUND/$SKYMUX_GROUND}"; VISIT="${VISIT//GROUND/$SKYMUX_GROUND}"; export VISIT; FIRST="${FIRST//GROUND/$SKYMUX_GROUND}"; sleep $WARM; "$NODE" "$JS" "$CHROME" "$PROXY" "$URL" "$PIN" $LIMIT "$EXT" "$LINKS"; [ -n "$C" ] && kill $C; exit 0"""
def one(rec, site, run, system):
    file, r = R[rec]; how, _, opt = system.partition("/"); port = next(ports); log = TMP / f"log{port}"; relay = None
    sky = how not in ("plain", "direct", "visitor"); exe = "skymux"
    rtt = sorted(r["rtt_ms"])[len(r["rtt_ms"]) // 2] / 1000
    warm = min(40, 3 + 8 * rtt + 2.2 * r.get("split_open_ms", 0) / 1000)
    at = random.Random(f"{rec}{site}{run}").uniform(0, r["seconds"])
    if opt == "early": at -= 30; warm += 30
    at %= r["seconds"]
    if how == "visitor":
        tls = port + 5000; conf = TMP / f"n{port}.conf"
        conf.write_text(f"""daemon off; pid {TMP}/n{port}.pid; error_log {TMP}/n{port}.err; events {{}} http {{ access_log off; server {{ listen 0.0.0.0:{tls} ssl http2; ssl_certificate {TMP}/s.crt; ssl_certificate_key {TMP}/s.key; location / {{ proxy_pass http://127.0.0.1:{port}; proxy_http_version 1.1; proxy_set_header Host $http_host; }} }} }}""")
        relay = subprocess.Popen(["bash", "-c", f"trap 'kill 0' TERM; '{BIN}/skymux' relay --listen 127.0.0.1:{port} --express-pages --visitor-pages-per-day 100000 & nginx -c {conf} & wait"], env=dict(os.environ, SKYMUX_AUTH_TOKEN="9f4c2a8b7e1d6f0a3c5e8b2d4a7f9c1e7b0d5a3f"), stdout=open(f"{log}.r", "w"), stderr=subprocess.STDOUT, start_new_session=True)
    elif sky:
        relay = subprocess.Popen([BIN / exe, "relay", "--listen", f"0.0.0.0:{port}", "--ca-cert", KEYS / "ca.crt", "--cert", KEYS / "relay.crt", "--key", KEYS / "relay.key", "--express-pages", "--express-browser", SHELL] + PLAN.get("relay", []), stdout=open(f"{log}.r", "w"), stderr=subprocess.STDOUT)
    from urllib.parse import quote
    url = f"http://127.0.0.1:8080/page?url={quote(site, safe='')}" if how == "express" else site
    visit = f"https://GROUND:{port + 5000}/read" if how == "visitor" else ""
    env = dict(os.environ, HOW=how, EXE=exe, BIN=str(BIN), KEYS=str(KEYS), PORT=str(port), WARM=f"{warm:.1f}", NODE=str(NODE), JS=str(HERE / "open.js"), CHROME=str(CHROME), PROXY="127.0.0.1:8080" if how not in ("plain", "express", "visitor") else "-", EXT=str(EXT) if opt == "ext" else "-", LINKS=str(EXT / "links.js"), PIN=PIN, VISIT=visit, FIRST=PLAN.get("first", ""), READ="" if how == "express" else str(PLAN.get("read", "")), URL=url, LIMIT="60", LOG=str(log), RUST_LOG="error")
    cmd = [BIN / "skymux-dev", "link", file, "--id", rec, "--from", f"{at:.2f}", "--seed", str(run + 1), "--internet", PLAN.get("dns", "8.8.8.8"), "--report", f"{log}.j"] + (["--whole-tcp"] if opt == "whole" else []) + ["--", "bash", "-c", INNER]
    try:
        ran = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=240)
        lines = [l for l in ran.stdout.splitlines() if l.startswith("{")]
        out = json.loads(lines[-1]) if lines else {"error": ran.stderr[-300:]}
        c = json.loads(open(f"{log}.j").read()); out["kb"] = [c["down"]["bytes"] // 1000, c["up"]["bytes"] // 1000]
    except Exception as e: out = {"error": repr(e)[:300]}
    if relay and how == "visitor":
        import signal; os.killpg(relay.pid, signal.SIGKILL); relay.wait()
    elif relay: relay.kill(); relay.wait()
    with say: print("ROW " + json.dumps(dict(out, rec=rec, site=site, run=run, system=system)), flush=True)
def block(job):
    rec, site, run = job; r = R[rec][1]; systems = list(PLAN["systems"])
    if r["splits_tcp"]: systems += PLAN.get("split_only", [])
    random.Random(f"o{rec}{site}{run}").shuffle(systems)
    for s in systems:
        if time.time() > END: return
        one(rec, site, run, s)
with concurrent.futures.ThreadPoolExecutor(PLAN.get("workers", 2)) as pool: list(pool.map(block, jobs))
print("END", flush=True)
