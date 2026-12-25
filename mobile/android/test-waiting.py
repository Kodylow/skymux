#!/usr/bin/env python3
"""Opens pages on an Android emulator without a connection, brings it back, and looks for the pages.

    test-waiting.py <skymux binary> <screenshot folder>

Needs one running emulator with the app installed and an image that allows `adb root`, which can
open screens that other apps can't. The pages are real ones, loaded by a relay on this computer.
"""

import json
import os
import re
import shlex
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from urllib.parse import quote, unquote

from phone import APP, Screen, adb, full_id, install_helpers, shell

RELAY_PORT = 8444
SKYMUX = Path(sys.argv[1]).resolve()
SHOTS = Path(sys.argv[2])
# Wikipedia often turns GitHub's machines down (429).
PAGE = "docs.python.org/3/library/asyncio.html"
SCREEN = Screen()


def wait_for(what, seconds, check):
    started = time.monotonic()
    while not (found := check()):
        if time.monotonic() - started > seconds:
            screenshot("failed")
            print([view.get("text") for view in screen() if view.get("text")])
            print(shell("dumpsys jobscheduler dev.skymux | grep -iE '7411|satisfied|required|expedited|metered' | head -30"))
            print(shell(f"cat $(find /data/data/{APP} -name pack.json)"))
            print(shell("logcat -d -t 3000 | grep -iE 'skymux|JobScheduler' | tail -60"))
            raise AssertionError(f"waited {seconds} s for {what}")
        time.sleep(0.5)
    print(f"    {what}: {time.monotonic() - started:.1f} s", flush=True)
    return found


def screen():
    return SCREEN.ask()


def find(name):
    return next((view for view in screen() if view.get("resource-id") == full_id(name)), None)


def shows(text):
    return any(text in view.get("text", "") or text in view.get("content-desc", "") for view in screen())


def tap(name, seconds=20):
    """Taps the view with this id, or with this text if it has spaces."""
    wait_for(f"button {name}", seconds, lambda: SCREEN.ask(name if " " in name else full_id(name)))


def screenshot(name):
    SHOTS.mkdir(parents=True, exist_ok=True)
    (SHOTS / f"{name}.png").write_bytes(subprocess.run(["adb", "exec-out", "screencap", "-p"], capture_output=True).stdout)


def open_screen(name):
    shell(f"am start -W -n {APP}/.screens.{name}")


def networks(*on):
    for name in ("wifi", "data"):
        shell(f"svc {name} {'enable' if name in on else 'disable'}")


def go_offline():
    networks()
    wait_for("no connection", 30, lambda: "Active default network: none" in shell("dumpsys connectivity"))


def browse(typed):
    shell(f"am force-stop {APP}")
    open_screen("BrowserActivity")
    tap("address")
    shell(f"input text {shlex.quote(typed.replace(' ', '%s'))}")
    shell("input keyevent ENTER")


def keep(typed):
    browse(typed)
    tap("keep")
    wait_for("it waits", 10, lambda: find("kept_cancel"))


def notification():
    # Android 16 leaves the words out unless asked.
    records = shell("dumpsys notification --noredact").split("NotificationRecord(")[1:]
    ours = next((r for r in records if "channel=skymux_pages" in r.split("\n")[0] or "id=11 " in r.split("\n")[0]), None)
    return ours and " | ".join(re.findall(r"android\.(?:title|text)=String \((.*)\)", ours))


def leave_the_app():
    """Goes home and ends the app, as Android does when it needs the memory."""
    shell("input keyevent HOME")
    time.sleep(1)
    shell(f"am kill {APP}")


def title():
    view = find("state_title")
    return view.get("text", "") if view else ""


def turn_on_boost(relay_link):
    shell(f"am start -W -a android.intent.action.VIEW -d {shlex.quote(relay_link)} {APP}")
    tap("use_server")
    tapped = time.monotonic()

    def is_on():
        nonlocal tapped
        if find("accept"):
            tap("accept")
        elif time.monotonic() - tapped > 10 and shows("Connect your server"):
            # An emulator that has only just started can lose a touch.
            print("    Nothing happened, so tap once more")
            tap("use_server")
            tapped = time.monotonic()
        return title() == "On with Boost"

    wait_for("On with Boost", 60, is_on)


def a_page_waits_for_wifi_and_opens_from_its_notification():
    go_offline()
    keep(PAGE)
    screenshot("kept")
    leave_the_app()
    networks("data")
    time.sleep(30)
    assert not notification(), "it used mobile data without a yes"
    networks("wifi", "data")
    print("   ", wait_for("the notification after Wi-Fi was turned on", 90, notification))
    assert "asyncio" in notification()
    shell("cmd statusbar expand-notifications")
    time.sleep(2)
    screenshot("notification")
    go_offline()
    tap("Your page is ready")
    wait_for("the page, offline and with SkyMux off", 20, lambda: shows("concurrent code"))
    screenshot("page")
    assert not notification()


def a_search_loads_over_mobile_data_with_a_yes(relay_log):
    def turned_down():
        """DuckDuckGo may refuse GitHub's machines. Then the app keeps the search for another try."""
        kept = json.loads(shell(f"cat $(find /data/data/{APP} -name pack.json)") or "{}").get("later", [])
        if "turned a page down for now: 202" in relay_log.read_text(errors="replace"):
            return next((page for page in kept if page["tries"] and not page["problem"]), None)

    go_offline()
    keep("wright brothers airplane")
    tap("kept_mobile_switch")
    time.sleep(2)
    screenshot("search-kept")
    leave_the_app()
    networks("data")
    print("   ", wait_for("an answer after mobile data was turned on", 90, lambda: notification() or turned_down()))
    open_screen("SavedPagesActivity")
    time.sleep(3)
    screenshot("list")
    print("   ", [view.get("text") for view in screen() if view.get("text")])


def someone_who_waits_sees_the_page_itself():
    go_offline()
    browse("example.com")
    wait_for("the message", 20, lambda: shows("no internet right now"))
    networks("wifi", "data")
    wait_for("the page after Wi-Fi was turned on", 60, lambda: shows("Example Domain"))


def it_works_while_skymux_is_on(relay_link):
    networks("wifi", "data")
    # Android would only bring an open browser forward instead of starting the screens below.
    shell(f"am force-stop {APP}")
    turn_on_boost(relay_link)
    networks()
    time.sleep(5)
    open_screen("BrowserActivity")
    tap("address")
    shell("input text docs.python.org/3/library/socket.html")
    shell("input keyevent ENTER")
    tap("keep", 40)
    wait_for("it waits", 10, lambda: find("kept_cancel"))
    # Off again since the search. Android counts the VPN itself as mobile data.
    tap("kept_mobile_switch")
    time.sleep(1)
    shell("input keyevent HOME")
    networks("wifi", "data")
    print("   ", wait_for("the notification after Wi-Fi was turned on", 120, lambda: "socket" in (notification() or "") and notification()))


def read_in_express(address):
    """Opens a page as the phone's browser would, and returns it with the seconds until it began."""
    adb("forward", "tcp:18080", "tcp:8080")
    url = f"http://127.0.0.1:18080/page?url={quote(address, safe='')}"
    command = ["curl", "-sN", "-m", "20", "-H", "Host: 127.0.0.1:8080", "-H", "Sec-Fetch-Dest: document"]
    done = subprocess.run([*command, "-w", "\n%{time_starttransfer}", url], capture_output=True)
    page, _, seconds = done.stdout.decode(errors="replace").rpartition("\n")
    assert "<" in page, f"no page: {done}"
    return page, float(seconds)


def the_next_stories_load_only_on_wifi_and_with_a_yes(relay_log):
    def rounds():
        return relay_log.read_text(errors="replace").count("pages for later")

    def flip():
        open_screen("SavedPagesActivity")
        for _ in range(8):
            if find("next_switch") is not None:
                break
            shell("input swipe 500 1500 500 700 300")
        screenshot("next-stories")
        tap("next_switch")
        time.sleep(1)

    front = "https://hacks.mozilla.org/"
    read_in_express(front)
    assert rounds() == 0, "it loaded stories without a yes"
    flip()
    networks("data")
    time.sleep(10)
    read_in_express(front)
    assert rounds() == 0, "it used mobile data"
    networks("wifi", "data")
    time.sleep(10)
    page, _ = read_in_express(front)
    wait_for("the next stories", 30, lambda: rounds() == 1)
    story = next(unquote(link) for link in re.findall(r'href="/page\?url=([^"]+)"', page) if re.search(r"%2F20\d\d%2F\d\d%2F.+-.+-", link))
    _, seconds = read_in_express(story)
    print(f"    {story} began after {seconds:.3f} s", flush=True)
    flip()
    before = rounds()
    read_in_express(front)
    assert rounds() == before, "it went on after it was turned off"


def main():
    adb("root")
    adb("wait-for-device")
    for scale in ("window_animation_scale", "transition_animation_scale", "animator_duration_scale"):
        shell(f"settings put global {scale} 0")
    shell("svc power stayon true; input keyevent WAKEUP; wm dismiss-keyguard")
    shell(f"pm clear {APP}; pm grant {APP} android.permission.POST_NOTIFICATIONS; appops set {APP} ACTIVATE_VPN allow")
    networks("wifi", "data")
    adb("logcat", "-c")
    with tempfile.TemporaryDirectory() as folder:
        install_helpers(folder, "Screen")
        pki = f"{folder}/pki"
        subprocess.run([SKYMUX, "keygen", "--out-dir", pki, "--san", "localhost"], check=True, capture_output=True)
        files = ["--ca-cert", f"{pki}/ca.crt", "--cert", f"{pki}/relay.crt", "--key", f"{pki}/relay.key"]
        relay_log = Path(folder, "relay.log")
        relay = subprocess.Popen([SKYMUX, "relay", "--listen", f"127.0.0.1:{RELAY_PORT}", *files, "--express-pages"], env={**os.environ, "RUST_LOG": "info,skymux_relay::express=debug"}, stdout=relay_log.open("w"), stderr=subprocess.STDOUT)
        try:
            # The emulator reaches this computer's own localhost at 10.0.2.2.
            address = f"10.0.2.2:{RELAY_PORT}"
            command = [SKYMUX, "pair", "--bundle", "--relay", address, "--pki-dir", pki]
            bundle = json.loads(subprocess.run(command, check=True, capture_output=True).stdout)
            link = f"skymux://pair?relay={quote(address)}&code={quote(json.dumps(bundle))}"
            turn_on_boost(link)
            tap("main_switch")
            wait_for("Off", 20, lambda: title() == "Off")
            failed = False
            for check, args in (
                (a_page_waits_for_wifi_and_opens_from_its_notification, ()),
                (a_search_loads_over_mobile_data_with_a_yes, (relay_log,)),
                (someone_who_waits_sees_the_page_itself, ()),
                (it_works_while_skymux_is_on, (link,)),
                (the_next_stories_load_only_on_wifi_and_with_a_yes, (relay_log,)),
            ):
                print(check.__name__.replace("_", " "), flush=True)
                try:
                    check(*args)
                except AssertionError as error:  # The others say more about what is wrong.
                    print(f"FAILED: {error}", flush=True)
                    failed = True
            if failed:
                sys.exit(1)
        finally:
            relay.kill()
            SCREEN.stop()
            print("The relay said:", *relay_log.read_text(errors="replace").splitlines()[-60:], sep="\n    ")
            networks("wifi", "data")


if __name__ == "__main__":
    main()
