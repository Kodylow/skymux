#!/usr/bin/env python3
"""Uses SkyMux on a real Android phone over USB and saves every raw answer.

    test-phone.py checks <app.apk> <log folder>    about 25 minutes, plugged in and unlocked
    test-phone.py battery <log folder>             starts 8 hours on the phone, then unplug it
    test-phone.py collect <log folder>             fetches the battery log afterwards

Needs only Python and adb. It installs the app and changes these settings, which it puts back at the end:
Wi-Fi, mobile data, how long the screen stays on, and the address Android uses to look for sign-in pages.
The checks use less than 10 MB of mobile data. Nothing is sent anywhere: read the logs before sharing them.
"""

import json
import re
import socket
import subprocess
import sys
import threading
import time
import traceback
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from xml.etree import ElementTree

APP = "dev.skymux"
PAGE = "connectivitycheck.gstatic.com"
SCREEN_FILE = "/data/local/tmp/skymux-screen.xml"
BATTERY_LOG = "/data/local/tmp/skymux-battery.csv"
BATTERY_SCRIPT = "/data/local/tmp/skymux-battery.sh"
PORTAL_PORT = 8099
PORTAL_SETTINGS = ("captive_portal_http_url", "captive_portal_https_url")
HOURS_EACH = 4

LOG = None
RESULTS = []


def say(text):
    print(text, flush=True)
    if LOG:
        with open(LOG / "checks.log", "a", encoding="utf-8") as file:
            file.write(f"{time.strftime('%H:%M:%S')} {text}\n")


def adb(*args, timeout=60):
    done = subprocess.run(["adb", *args], capture_output=True, timeout=timeout, check=False)
    return (done.stdout + done.stderr).decode(errors="replace")


def shell(command, timeout=60):
    return adb("shell", command, timeout=timeout)


def wait_for(what, seconds, check):
    """Returns how long it took until `check` was true."""
    started = time.monotonic()
    while not check():
        if time.monotonic() - started > seconds:
            raise AssertionError(f"waited {seconds} s for {what}")
        time.sleep(0.5)
    took = time.monotonic() - started
    say(f"    {what}: {took:.1f} s")
    return took


# --- The phone ---


def nodes():
    shell(f"rm -f {SCREEN_FILE}; uiautomator dump {SCREEN_FILE}")
    try:
        return list(ElementTree.fromstring(adb("exec-out", "cat", SCREEN_FILE)).iter("node"))
    except ElementTree.ParseError:
        return []  # The screen was moving.


def find(name):
    name = name if ":" in name else f"{APP}:id/{name}"
    return next((node for node in nodes() if node.get("resource-id") == name), None)


def tap(name, seconds=20):
    until = time.monotonic() + seconds
    while (view := find(name)) is None:
        assert time.monotonic() < until, f"no {name} on the screen"
        time.sleep(0.5)
    left, top, right, bottom = map(int, re.findall(r"\d+", view.get("bounds")))
    shell(f"input tap {(left + right) // 2} {(top + bottom) // 2}")


def title():
    view = find("state_title")
    return view.get("text") if view is not None else ""


def open_app():
    shell("input keyevent WAKEUP; wm dismiss-keyguard")
    shell(f"am start -W -n {APP}/.screens.MainActivity")


def vpn_is_up():
    return bool(re.search(r"\btun\d", shell("ip -br addr")))


def is_on():
    return title().startswith("On")


def turn_on():
    open_app()
    if vpn_is_up():
        return
    tap("main_switch")
    # Only the first time: what SkyMux does with the VPN, then Android's own question.
    for name in ("accept", "android:id/button1"):
        try:
            tap(name, 6)
        except AssertionError:
            break
    wait_for("SkyMux says On", 60, is_on)


def turn_off():
    open_app()
    if vpn_is_up():
        tap("main_switch")
        wait_for("SkyMux is off", 20, lambda: not vpn_is_up())


def ask(host, port, path, seconds):
    """A command for the phone that loads a page without encryption. Phones have `nc`, but not `curl`.

    Without -q, `nc` gives up at once when the answer isn't there by the time the request has been sent.
    """
    request = f"GET {path} HTTP/1.0\\r\\nHost: {host}\\r\\n\\r\\n"
    return f"printf '{request}' | nc -w {seconds} -W {seconds} -q {seconds} {host} {port}"


def load(seconds=5):
    """One page from the shell, which Android counts as an app: status, own address, seconds."""
    command = (
        f"a=$(date +%s%N); {ask(PAGE, 80, '/generate_204', seconds)} 2>&1 | head -1; b=$(date +%s%N); "
        "echo; echo took $(((b - a) / 1000000)); ip route get 8.8.8.8"
    )
    answer = shell(command, timeout=seconds * 3 + 30)
    status = re.search(r"^HTTP/\S+ (\d+)", answer)
    took, own = re.search(r"^took (\d+)", answer, re.M), re.search(r"\bsrc (\S+)", answer)
    return [status[1] if status else answer.strip()[:80], own[1] if own else "", int(took[1]) / 1000 if took else 0]


def is_online():
    return load()[0] == "204"


def through_vpn(answer):
    return answer[1] == "10.88.0.2"


def time_until_online(what, change, seconds=90):
    """Loads pages one after another through a change, and returns the longest stretch without one."""
    started = time.monotonic()
    last_good, longest, tries = started, 0, []
    change()
    steady = 0
    while steady < 5:
        now = time.monotonic()
        assert now - started < seconds, f"no steady pages within {seconds} s, {what}: {tries[-5:]}"
        answer = load(seconds=3)
        done = time.monotonic()
        tries.append([round(done - started, 2), *answer])
        if answer[0] == "204":
            longest, last_good, steady = (
                max(longest, done - last_good),
                done,
                steady + 1,
            )
        else:
            steady = 0
            time.sleep(0.2)
    say(f"    {what}: longest gap {longest:.1f} s")
    say(f"    raw: {json.dumps(tries)}")
    return longest


def end_app():
    """Ends the app the way Android does when it needs the memory."""
    pid = shell(f"pidof {APP}").strip()
    shell(f"run-as {APP} kill -9 {pid}")
    time.sleep(1)
    if shell(f"pidof {APP}").strip() == pid:
        say("    this build can't be killed directly, so it is crashed instead")
        shell(f"am crash {APP}")


# --- The checks ---


def pages_load_without_skymux():
    turn_off()
    answers = [load() for _ in range(10)]
    say(f"    raw: {answers}")
    assert all(answer[0] == "204" for answer in answers), "the phone itself is not online"


def it_turns_on():
    turn_on()
    answers = [load() for _ in range(10)]
    say(f"    raw: {answers}")
    assert all(answer[0] == "204" and through_vpn(answer) for answer in answers)


def wifi_to_mobile_data_and_back():
    if not re.search(
        r"mobile|MOBILE|cellular",
        shell("dumpsys telephony.registry | grep -m1 -i mDataConnectionState=2; cmd phone data 2>&1"),
    ):
        say("    no sign of mobile data; without a SIM card this check fails")
    for on in (False, True):
        turn_on() if on else turn_off()
        shell("input keyevent HOME")
        for _ in range(3):
            name = "with SkyMux" if on else "without SkyMux"
            time_until_online(f"Wi-Fi to mobile data {name}", lambda: shell("svc wifi disable"))
            time.sleep(5)
            time_until_online(f"back to Wi-Fi {name}", lambda: shell("svc wifi enable"))
            time.sleep(15)


def a_dropped_connection():
    for seconds in (5, 60):
        turn_on()
        shell("svc wifi disable; svc data disable")
        if seconds > 30:
            wait_for("it says No internet", 20, lambda: title() == "No internet")
        time.sleep(seconds)
        time_until_online(
            f"after {seconds} s without any network",
            lambda: shell("svc data enable; svc wifi enable"),
        )
        wait_for("SkyMux says On", 60, is_on)


def asleep_for_ten_minutes():
    turn_on()
    # Android sleeps deeply only on battery, so it is told that the cable is gone.
    shell("dumpsys battery unplug; svc power stayon false; input keyevent HOME; input keyevent SLEEP")
    try:
        time.sleep(5)
        say("    " + shell("dumpsys deviceidle force-idle deep").strip())
        time.sleep(600)
        shell("dumpsys deviceidle unforce; input keyevent WAKEUP; wm dismiss-keyguard")
        time_until_online("after ten minutes asleep", lambda: None)
    finally:
        shell("dumpsys deviceidle unforce; dumpsys battery reset; svc power stayon usb; input keyevent WAKEUP")
    assert vpn_is_up(), "SkyMux is off after sleeping"


class SignInPage:
    """This computer plays the airline: Android asks it whether the Wi-Fi wants a sign-in."""

    def __enter__(self):
        portal = self
        self.signed_in = False
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
            probe.connect(("192.0.2.1", 9))  # Sends nothing. It only finds this computer's own address.
            self.address = probe.getsockname()[0]
        self.home = f"http://{self.address}:{PORTAL_PORT}"

        class Page(BaseHTTPRequestHandler):
            def do_GET(self):
                if self.path == "/sign-in":
                    portal.signed_in = True
                if self.path == "/generate_204":
                    self.send_response(204 if portal.signed_in else 302)
                    if not portal.signed_in:
                        self.send_header("Location", f"{portal.home}/welcome")
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                body = b"<h1>Welcome aboard</h1><a href=/sign-in>Sign in</a>"
                self.send_response(200)
                self.send_header("Content-Type", "text/html")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, form, *args):
                say(f"    sign-in page: {form % args}")

        self.before = {name: shell(f"settings get global {name}").strip() for name in PORTAL_SETTINGS}
        self.server = ThreadingHTTPServer(("0.0.0.0", PORTAL_PORT), Page)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        for name in PORTAL_SETTINGS:
            shell(f"settings put global {name} {self.home}/generate_204")
        return self

    def __exit__(self, *_):
        for name, value in self.before.items():
            shell(f"settings delete global {name}" if value == "null" else f"settings put global {name} '{value}'")
        self.server.shutdown()
        self.server.server_close()


def a_sign_in_page():
    turn_on()
    try:
        with SignInPage() as page:
            reached = shell(ask(page.address, PORTAL_PORT, "/welcome", 5))
            assert "Welcome aboard" in reached, (
                "the phone can't reach this computer; use the same Wi-Fi and allow the port"
            )
            shell("svc data disable; svc wifi disable")
            time.sleep(3)
            shell("svc wifi enable")
            wait_for("SkyMux steps aside", 90, lambda: not vpn_is_up())
            open_app()
            wait_for("it asks to sign in", 30, lambda: title().startswith("Sign in to the"))
            shell("input keyevent HOME")
            page.signed_in = True
            wait_for("SkyMux is back on after the sign-in", 180, vpn_is_up)
    finally:
        shell("svc data enable; svc wifi enable")


def a_killed_app():
    turn_on()
    shell("input keyevent HOME")
    end_app()
    time_until_online("after the app was killed", lambda: None)
    wait_for("SkyMux is back by itself", 90, vpn_is_up)


def an_update(apk):
    def check():
        turn_on()
        shell("input keyevent HOME")
        time_until_online(
            "after an update",
            lambda: say("    " + adb("install", "-r", apk, timeout=180).strip()),
        )
        wait_for("SkyMux is back by itself", 90, vpn_is_up)

    check.__name__ = "an_update"
    return check


def run_checks(apk):
    checks = [
        pages_load_without_skymux,
        it_turns_on,
        wifi_to_mobile_data_and_back,
        a_dropped_connection,
        a_sign_in_page,
        a_killed_app,
        an_update(apk),
        asleep_for_ten_minutes,
    ]
    say(
        shell(
            "getprop ro.product.manufacturer; getprop ro.product.model; getprop ro.build.version.release; getprop ro.build.version.security_patch"
        )
    )
    installed = adb("install", "-r", apk, timeout=180)
    say(installed.strip())
    assert "Success" in installed, "The app was not installed. If an older SkyMux is on the phone, remove it first."
    before = {
        radio: shell(f"settings get global {setting}").strip() != "0"
        for radio, setting in (("wifi", "wifi_on"), ("data", "mobile_data"))
    }
    shell(f"svc wifi enable; svc data enable; svc power stayon usb; pm grant {APP} android.permission.POST_NOTIFICATIONS")
    adb("logcat", "-G", "16M")
    try:
        for check in checks:
            name = check.__name__.replace("_", " ")
            say(f"== {name}")
            try:
                check()
                RESULTS.append(("ok", name))
            except Exception as problem:  # The later checks still say something, so carry on.
                say(traceback.format_exc())
                RESULTS.append(("FAILED", f"{name}: {problem}"))
                (LOG / f"screen-{name.replace(' ', '-')}.png").write_bytes(
                    subprocess.run(
                        ["adb", "exec-out", "screencap", "-p"],
                        capture_output=True,
                        check=False,
                    ).stdout
                )
            (LOG / f"logcat-{name.replace(' ', '-')}.txt").write_text(
                adb("logcat", "-d", timeout=120), encoding="utf-8"
            )
            adb("logcat", "-c")
    finally:
        for radio, was_on in before.items():
            shell(f"svc {radio} {'enable' if was_on else 'disable'}")
        shell("svc power stayon false; dumpsys battery reset")
        shell(f"rm -f {SCREEN_FILE}")
    say("")
    for result, name in RESULTS:
        say(f"{result:7}{name}")


# --- Battery ---

# Runs on the phone, so that the cable can go. Both halves load the same page every five minutes. SkyMux is
# stopped for the second half, because turning it on needs an unlocked screen and stopping it doesn't.
ON_THE_PHONE = f"""
half=on; end=$(($(date +%s) + {HOURS_EACH * 3600}))
echo 'time,half,vpn,level,charge_uah,temperature,page' > {BATTERY_LOG}
while true; do
  now=$(date +%s)
  if [ $now -ge $end ]; then
    [ $half = off ] && break
    half=off; end=$((now + {HOURS_EACH * 3600})); am force-stop {APP}; sleep 5
  fi
  page=$({ask(PAGE, 80, "/generate_204", 20)} 2>&1 | head -1 | tr -dc 'A-Za-z0-9/. ')
  battery=$(dumpsys battery)
  value() {{ echo "$battery" | grep -m1 "$1:" | tr -dc '0-9'; }}
  vpn=$(ip -br addr | grep -c '^tun')
  echo "$now,$half,$vpn,$(value ' level'),$(value 'Charge counter'),$(value temperature),$page" >> {BATTERY_LOG}
  sleep 300
done
dumpsys batterystats --charged > {BATTERY_LOG}.stats
echo done >> {BATTERY_LOG}
"""


def start_battery():
    turn_on()
    script = LOG / "battery.sh"
    script.write_text(ON_THE_PHONE, encoding="utf-8", newline="\n")
    adb("push", str(script), BATTERY_SCRIPT)
    shell("dumpsys battery reset; svc power stayon false; dumpsys batterystats --reset; input keyevent HOME")
    shell(f"nohup setsid sh {BATTERY_SCRIPT} >/dev/null 2>&1 &")
    wait_for("the first line of the log", 60, lambda: ",on,1," in shell(f"cat {BATTERY_LOG}"))
    shell("input keyevent SLEEP")
    say(f"Unplug the phone now and leave it alone for {2 * HOURS_EACH} hours.")


def collect_battery():
    for name in (BATTERY_LOG, f"{BATTERY_LOG}.stats"):
        adb("pull", name, str(LOG / Path(name).name))
    rows = [line.split(",") for line in (LOG / Path(BATTERY_LOG).name).read_text().splitlines()[1:] if "," in line]
    for half in ("on", "off"):
        part = [row for row in rows if row[1] == half]
        if len(part) < 2:
            say(f"SkyMux {half}: no result")
            continue
        hours = (int(part[-1][0]) - int(part[0][0])) / 3600
        used = (int(part[0][4] or 0) - int(part[-1][4] or 0)) / 1000
        say(
            f"SkyMux {half}: {hours:.1f} h, {part[0][3]}% to {part[-1][3]}%, {used:.0f} mAh, {used / hours:.1f} mA, "
            f"VPN up in {sum(row[2] != '0' for row in part)} of {len(part)} lines"
        )


def main():
    global LOG
    if len(sys.argv) < 3 or sys.argv[1] not in ("checks", "battery", "collect"):
        sys.exit(__doc__)
    LOG = Path(sys.argv[-1])
    LOG.mkdir(parents=True, exist_ok=True)
    attached = [line for line in adb("devices").splitlines() if line.endswith("\tdevice")]
    assert len(attached) == 1, f"Connect one phone and allow USB debugging. Seen now:\n{adb('devices')}"
    if sys.argv[1] == "checks":
        run_checks(sys.argv[2])
        sys.exit(any(result == "FAILED" for result, _ in RESULTS))
    start_battery() if sys.argv[1] == "battery" else collect_battery()


if __name__ == "__main__":
    main()
