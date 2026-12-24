#!/usr/bin/env python3
"""Compares a replay with the flight: downloads an 89 KB file over recorded links, as the flight did.

    sudo unshare -n python3 eval/recordings/check.py target/release/skymux-dev [EVERY]

Takes every third recording of plane-geo.jsonl unless EVERY says otherwise, about a minute."""

import concurrent.futures, json, os, pathlib, socket, ssl, subprocess, sys, tempfile, threading

SIZE = 89501
STEPS = ("tcp", "tls", "first_byte", "rest")
FILE = pathlib.Path(__file__).with_name("plane-geo.jsonl")


def serve(listener):
    """A quick website: the start of its answer leaves at once, in a record of its own."""
    def answer(plain):
        try:
            with CONTEXT.wrap_socket(plain, server_side=True) as s:
                s.recv(4096)
                s.sendall(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: %d\r\n\r\n" % SIZE)
                s.sendall(bytes(SIZE))
                s.recv(1)
        except OSError:
            pass
    while True:
        connection, _ = listener.accept()
        connection.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        threading.Thread(target=answer, args=(connection,), daemon=True).start()


def download(recording):
    times = "%{time_connect} %{time_appconnect} %{time_starttransfer} %{time_total}\\n"
    script = f"for i in 1 2 3 4; do curl --noproxy '*' -sk -o /dev/null -w '{times}' https://$SKYMUX_GROUND/; done"
    ran = subprocess.run([PROGRAM, "link", FILE, "--id", recording["id"], "--", "bash", "-c", script], capture_output=True, text=True)
    if ran.returncode:
        sys.exit(ran.stderr)
    found = []
    for line in ran.stdout.splitlines():
        ends = [float(x) for x in line.split()]
        found.append(dict(zip(STEPS, (end - start for start, end in zip([0, *ends], ends)))))
    return found


def spread(values):
    values = sorted(values)
    return " ".join(f"{values[round(p * (len(values) - 1))]:.2f}" for p in (.1, .25, .5, .75, .9))


if __name__ == "__main__":
    PROGRAM, every = sys.argv[1], int(sys.argv[2]) if len(sys.argv) > 2 else 3
    recordings = [json.loads(line) for line in open(FILE)][::every]
    with tempfile.TemporaryDirectory() as folder:
        key, certificate = f"{folder}/key", f"{folder}/certificate"
        subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-keyout", key,
                        "-out", certificate, "-subj", "/CN=check"], check=True, capture_output=True)
        CONTEXT = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        CONTEXT.load_cert_chain(certificate, key)
    threading.Thread(target=serve, args=(socket.create_server(("0.0.0.0", 443), backlog=100),), daemon=True).start()
    with concurrent.futures.ThreadPoolExecutor(12) as pool:
        replayed = list(pool.map(download, recordings))
    print("seconds, at 10, 25, 50, 75 and 90 of 100 downloads")
    for network in sorted({r["network"] for r in recordings}):
        mine = [(r, times) for r, times in zip(recordings, replayed) if r["network"] == network]
        print(f"{network}, {len(mine)} recordings")
        for step in STEPS:
            # The fifth site still used TLS 1.2, which takes a round trip more.
            flight = [d[step] for r, _ in mine for d in r["seen"] if d["site"] != "microsoft"]
            print(f"  {step:10} flight {spread(flight)}   replay {spread(t[step] for _, times in mine for t in times)}")
