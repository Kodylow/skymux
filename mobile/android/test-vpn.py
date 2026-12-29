#!/usr/bin/env python3
"""Uses the SkyMux VPN on an Android emulator the way a person would, with real internet.

    test-vpn.py <skymux binary> <screenshot folder> <part>

Needs one running emulator with the app newly installed, and sudo for iptables. Start the emulator with
the group `emulated`, so that websites can be cut off for the phone and nothing else:

    sudo groupadd emulated
    sudo setpriv --reuid "$(id -u)" --regid emulated --init-groups env HOME="$HOME" emulator ...

OtherApp.java is the app that ignores the proxy setting. Chrome is the app that obeys it. Screen.java
reads the screen.
"""

import json
import re
import shlex
import subprocess
import sys
import tempfile
import threading
import time
import traceback
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import quote

from phone import APP, HELPERS, Screen, adb, full_id, install_helpers, shell

PAGE = "https://www.google.com/generate_204"
# Hundreds of MB. Cloudflare's speed test refuses machines that share a busy address.
BIG_FILE = "https://dl.google.com/android/repository/android-ndk-r26d-linux.zip"
RELAY_PORT = 8444
SKYMUX = Path(sys.argv[1]).resolve()
SHOTS = Path(sys.argv[2])
PART = sys.argv[3]
WEBSITES = "OUTPUT ! -o lo -p tcp --dport 443 -m owner --gid-owner emulated -j REJECT --reject-with tcp-reset"


def wait_for(what, seconds, check):
    """Returns the first true answer of `check`, and says how long it took."""
    started = time.monotonic()
    while True:
        found = check()
        took = time.monotonic() - started
        if found is not None and found is not False:
            print(f"    {what}: {took:.1f} s", flush=True)
            return found
        if took > seconds:
            raise AssertionError(f"waited {seconds} s for {what}")
        time.sleep(0.5)


# --- The screen ---


SCREEN = Screen()


def screen():
    return SCREEN.ask()


def find(name):
    return next((node for node in screen() if node.get("resource-id") == full_id(name)), None)


def title():
    view = find("state_title")
    return view.get("text") if view is not None else None


def settled_title():
    """The title once it has stayed the same for two seconds."""
    said, since = title(), time.monotonic()
    while time.monotonic() - since < 2:
        time.sleep(0.2)
        if (now := title()) != said:
            said, since = now, time.monotonic()
    return said


def tap(name, seconds=20):
    wait_for(f"button {name}", seconds, lambda: SCREEN.ask(full_id(name)))


def screenshot(name):
    with open(SHOTS / f"{name}.png", "wb") as file:
        subprocess.run(["adb", "exec-out", "screencap", "-p"], stdout=file, timeout=60, check=False)


def open_app():
    started = shell(f"am start -W -n {APP}/.screens.MainActivity")
    assert "Status: ok" in started, started
    wait_for("the app", 20, title)


# --- Apps ---


class Reply:
    def __init__(self, text):
        self.text = text.strip()
        words = self.text.split()
        done = len(words) == 4 and words[0].isdigit()
        self.status, self.address, self.size, self.seconds = words if done else ("", "", "", "")
        self.through_vpn = self.address.startswith(("198.18.", "198.19."))

    def __repr__(self):
        return self.text[:200] or "no answer"


def load(url=PAGE, proxy=False, seconds=15, paced=False):
    how = " ".join(word for word, wanted in (("proxy", proxy), ("paced", paced)) if wanted)
    run = f"CLASSPATH={HELPERS} app_process / OtherApp"
    return Reply(shell(f"{run} '{url}' {seconds} {how} 2>&1 | tail -1", timeout=seconds * 4 + 30))


def loads(**options):
    reply = load(seconds=5, **options)
    return reply if reply.status == "204" else None


def ask_stun():
    """Sends what a call sends first, and returns the size of the answer."""
    ask = r"\x00\x01\x00\x00\x21\x12\xa4\x42abcdefghijkl"
    return int(shell(f"printf '{ask}' | nc -u -W 3 -q 3 stun.l.google.com 19302 | wc -c") or 0)


def every_app_is_online(seconds=30):
    reply = wait_for("an app that ignores the proxy is online", seconds, loads)
    assert reply.through_vpn, f"it went around SkyMux: {reply}"
    wait_for("an app that uses the proxy is online", seconds, lambda: loads(proxy=True))


def no_vpn_is_left():
    assert not re.search(r"\btun\d", shell("ip -br addr")), "the VPN interface is still there"
    reply = load()
    assert reply.status == "204" and not reply.through_vpn, f"the phone is not back to normal: {reply}"


# --- The world around the phone ---


def websites_blocked(blocked):
    subprocess.run(["sudo", "iptables", "-A" if blocked else "-D", *WEBSITES.split()], check=True)


class SignInPage:
    """Wi-Fi that answers every plain request with a sign-in page and refuses the rest, like a plane's."""

    PORT = 8099
    RULE = f"OUTPUT ! -o lo -p tcp --dport 80 -m owner --gid-owner emulated -j REDIRECT --to-ports {PORT}"

    def __enter__(self):
        class Page(BaseHTTPRequestHandler):
            def do_GET(self):
                is_page = self.path == "/welcome"
                self.send_response(200 if is_page else 302)
                body = b"<h1>Welcome aboard</h1>" if is_page else b""
                if not is_page:
                    self.send_header("Location", f"http://10.0.2.2:{SignInPage.PORT}/welcome")
                self.send_header("Content-Type", "text/html")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", self.PORT), Page)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.is_blocking = True
        websites_blocked(True)
        subprocess.run(["sudo", "iptables", "-t", "nat", "-A", *self.RULE.split()], check=True)
        return self

    def let_through(self):
        if self.is_blocking:
            self.is_blocking = False
            subprocess.run(["sudo", "iptables", "-t", "nat", "-D", *self.RULE.split()], check=True)
            websites_blocked(False)

    def __exit__(self, *_):
        self.let_through()
        self.server.shutdown()
        self.server.server_close()


class Relay:
    def __init__(self, folder):
        self.pki = f"{folder}/pki"
        subprocess.run([SKYMUX, "keygen", "--out-dir", self.pki, "--san", "localhost"], check=True, capture_output=True)
        self.process = None

    def start(self):
        files = ["--ca-cert", f"{self.pki}/ca.crt", "--cert", f"{self.pki}/relay.crt", "--key", f"{self.pki}/relay.key"]
        self.process = subprocess.Popen([SKYMUX, "relay", "--listen", f"127.0.0.1:{RELAY_PORT}", *files])

    def stop(self):
        if self.process:
            self.process.kill()
            self.process.wait()

    def setup_link(self):
        # The emulator reaches this computer's own localhost at 10.0.2.2.
        address = f"10.0.2.2:{RELAY_PORT}"
        command = [SKYMUX, "pair", "--bundle", "--relay", address, "--pki-dir", self.pki]
        bundle = json.loads(subprocess.run(command, check=True, capture_output=True).stdout)
        return f"skymux://pair?relay={quote(address)}&code={quote(json.dumps(bundle))}"


# --- What is checked, in order ---


def the_phone_works_without_skymux(_):
    # An emulator says it has started before it is online.
    wait_for("the phone is online", 60, loads)
    no_vpn_is_left()
    assert ask_stun() > 0, "this network carries no UDP, so calls can't be checked"


def it_never_says_on_while_pages_dont_load(_):
    websites_blocked(True)
    try:
        open_app()
        assert (said := settled_title()) == "Off", said
        tap("main_switch")
        tap("accept")
        tap("android:id/button1")
        seen = set()
        until = time.monotonic() + 36
        while time.monotonic() < until:
            seen.add(title())
            time.sleep(0.5)
        print(f"    it said {seen}")
        assert "No internet" in seen, seen
        assert not any(said and said.startswith("On") for said in seen), seen
    finally:
        websites_blocked(False)


def it_says_on_once_pages_load(_):
    wait_for("On", 40, lambda: (title() or "").startswith("On"))


def an_app_that_ignores_the_proxy_gets_through(_):
    replies = [load() for _ in range(10)]
    print(f"    {replies}")
    assert all(reply.status == "204" and reply.through_vpn for reply in replies)
    big = load("https://speed.cloudflare.com/__down?bytes=20000000", seconds=60)
    print(f"    20 MB: {big}")
    assert big.size == "20000000", f"{big.size} bytes arrived"
    plain = load("http://example.com/")
    assert plain.status == "200" and plain.through_vpn, plain


def calls_get_through(_):
    assert ask_stun() > 0


def chrome_opens_a_page(_):
    shell("am force-stop com.android.chrome")
    shell("am start -W -a android.intent.action.VIEW -d https://example.com/ com.android.chrome", timeout=90)
    wait_for("the page in Chrome", 60, lambda: any("Example Domain" in (node.get("text") or "") for node in screen()))
    screenshot("chrome")
    open_app()


def it_moves_to_mobile_data_and_back(_):
    try:
        shell("svc wifi disable")
        time.sleep(3)
        every_app_is_online()
    finally:
        shell("svc wifi enable")
    time.sleep(10)
    every_app_is_online()
    wait_for("On", 40, lambda: (title() or "").startswith("On"))


def boost_turns_on_from_a_link(relay):
    relay.start()
    shell(f"am start -W -a android.intent.action.VIEW -d {shlex.quote(relay.setup_link())} {APP}")
    tap("use_server")
    wait_for("On with Boost", 40, lambda: title() == "On with Boost")


def boost_carries_every_app(_):
    # The relay runs outside the block, so a page can only come through it.
    websites_blocked(True)
    try:
        every_app_is_online()
    finally:
        websites_blocked(False)
    # Relays carry only HTTPS, so these must go around it.
    for proxy in (False, True):
        plain = load("http://example.com/", proxy=proxy)
        assert plain.status == "200", f"plain HTTP, proxy {proxy}: {plain}"
    assert ask_stun() > 0, "calls stopped"


def moves():
    """How often the app was told that the phone uses another network."""
    return shell("logcat -d -s SkyMuxVpnService").count("The phone uses network")


def moving_between_networks_interrupts_nothing(_):
    before = moves()
    try:
        with ThreadPoolExecutor(1) as pool:
            # Without a pace, a fast machine is done before the move.
            going = pool.submit(load, BIG_FILE, seconds=60, paced=True)
            time.sleep(1.5)
            assert not going.done(), f"over before the move: {going.result()}"
            shell("svc wifi disable")
            reply = going.result()
        print(f"    50 MB while Wi-Fi goes away: {reply}")
        assert reply.size == "50000000", f"{reply} instead of 50 MB"
        wait_for("the app knows", 10, lambda: moves() > before)
    finally:
        shell("svc wifi enable")

    def back_on_wifi():
        reply = load()
        assert reply.status == "204", f"{reply} while Wi-Fi comes back"
        return moves() > before + 1

    wait_for("back on Wi-Fi with every page loaded", 60, back_on_wifi)
    every_app_is_online(5)
    wait_for("On with Boost", 40, lambda: title() == "On with Boost")


def mobile_data_used():
    """What the settings screen says, in bytes, or None while it says something else."""
    texts = (node.get("text") or "" for node in screen())
    said = next((found for text in texts if (found := re.match(r"([\d.]+)\s(k?B|MB) of 500\sMB used", text))), None)
    return said and float(said[1]) * {"B": 1, "kB": 1e3, "MB": 1e6}[said[2]]


def leave_settings():
    # Opening the app again only shows the screen that was open last.
    for _ in range(4):
        if title() is not None:
            break
        shell("input keyevent BACK")
        time.sleep(1)
    open_app()


def reopen_settings():
    leave_settings()
    tap("settings")
    time.sleep(1)
    for _ in range(4):
        if find("mobile_switch") is not None:
            return
        shell("input swipe 500 1500 500 700 300")
        time.sleep(1)


def download():
    reply = load("https://speed.cloudflare.com/__down?bytes=20000000", seconds=60)
    assert reply.size == "20000000", f"{reply} instead of 20 MB"


def mobile_data_helps_only_while_it_may(_):
    def used():
        reopen_settings()
        used = mobile_data_used()
        if used is None:
            print("    no count on", [text for node in screen() if (text := node.get("text"))])
        return used

    def used_some():
        download()
        return used() or None

    try:
        # Off until the person says yes.
        download()
        reopen_settings()
        assert find("mobile_switch").get("checked") == "false"
        tap("mobile_switch")
        tap("android:id/button1")
        wait_for("the count starts", 10, lambda: mobile_data_used() is not None)
        screenshot("mobile-data")
        wait_for("mobile data carries a part", 120, used_some)
        # Flight mode turns Wi-Fi off a moment later. Turned on before that, it would stay off.
        shell("cmd connectivity airplane-mode enable")
        wait_for("flight mode turns Wi-Fi off", 20, lambda: "Wifi is disabled" in shell("cmd wifi status"))
        shell("svc wifi enable")
        wait_for("Wi-Fi is back in flight mode", 60, loads)
        # The app reads the count every 15 seconds.
        time.sleep(20)
        before = used()
        for _ in range(2):
            download()
        time.sleep(20)
        assert used() == before, f"{before} bytes became {used()} in flight mode"
    finally:
        shell("cmd connectivity airplane-mode disable; svc wifi enable")
        print(shell("logcat -d -s MobileData FlightDetector SkyMuxVpnService | tail -40"))
        leave_settings()
    wait_for("On with Boost", 60, lambda: title() == "On with Boost")
    every_app_is_online(20)


def the_phone_test_passes(_):
    """Does what the phone test asks of a person, and reads its report."""

    def at(step):
        return lambda: (find("step") or {}).get("text") == step

    def scroll_to(name):
        for _ in range(8):
            if (view := find(name)) is not None:
                return view
            shell("input swipe 500 1500 500 700 300")
            time.sleep(1)
        raise AssertionError(f"no {name} on this screen")

    try:
        leave_settings()
        tap("settings")
        time.sleep(1)
        scroll_to("details_row")
        tap("details_row")
        # Both screens have a title and a back button, so wait for something only Details has.
        wait_for("Details", 20, lambda: find("record_row"))
        scroll_to("phone_test_row")
        tap("phone_test_row")
        tap("run")
        # Until here it measures, starts SkyMux again, and visits Chrome and comes back by itself.
        wait_for("the test asks for Wi-Fi off", 240, at("Turn Wi\u2011Fi off"))
        screenshot("phone-test-asks")
        shell("svc wifi disable")
        wait_for("it asks for Wi-Fi on", 60, at("Turn Wi\u2011Fi on again"))
        shell("svc wifi enable")
        wait_for("it asks for the screen off", 90, at("Turn the screen off for ten seconds"))
        shell("input keyevent POWER")
        time.sleep(10)
        shell("input keyevent WAKEUP; wm dismiss-keyguard")
        wait_for("the result", 90, lambda: find("verdict"))
        screenshot("phone-test-result")
        report = scroll_to("report")["text"]
        print(report)
        missing = [line for line in report.splitlines() if line.startswith(("FAILED", "not_tested", "STOPPED"))]
        assert not missing, missing
    finally:
        shell("svc wifi enable; input keyevent WAKEUP; wm dismiss-keyguard")
        shell("input keyevent BACK")
        time.sleep(1)
        leave_settings()
    wait_for("On with Boost", 40, lambda: title() == "On with Boost")
    every_app_is_online()


def apps_stay_online_when_the_relay_goes_away(relay):
    relay.stop()
    every_app_is_online()
    wait_for("the app says so", 30, lambda: title() == "On, without Boost")
    every_app_is_online(5)
    chrome_opens_a_page(relay)


def boost_comes_back_with_the_relay(relay):
    relay.start()
    wait_for("On with Boost", 90, lambda: title() == "On with Boost")
    every_app_is_online(5)


def apps_stay_online_after_a_crash(_):
    # Android may not start a VPN again by itself, but it must not leave the phone offline.
    shell(f"am crash {APP}")
    wait_for("an app is online", 20, loads)
    open_app()
    if settled_title() == "Off":
        tap("main_switch")
    wait_for("On with Boost", 60, lambda: title() == "On with Boost")
    every_app_is_online(5)


def vpn_is_up():
    return bool(re.search(r"\btun\d", shell("ip -br addr")))


def app_process():
    return shell(f"pidof {APP}").strip()


def signal_app(name):
    # The app is built for debugging, so the shell may act as it.
    print(f"    {name} {app_process()}: {shell(f'run-as {APP} kill -{name} {app_process()}').strip() or 'sent'}")


def it_says_so_when_the_phone_is_offline(_):
    try:
        shell("svc wifi disable; svc data disable")
        wait_for("it says No internet", 15, lambda: title() == "No internet")
    finally:
        shell("svc wifi enable; svc data enable")
    wait_for("On", 60, lambda: (title() or "").startswith("On"))
    every_app_is_online()


def it_waits_for_the_airlines_sign_in(_):
    try:
        with SignInPage() as page:
            shell("svc wifi disable; svc data disable")
            time.sleep(3)
            shell("svc wifi enable")
            wait_for("SkyMux steps aside", 60, lambda: not vpn_is_up())
            wait_for("it asks to sign in", 20, lambda: title() == "Sign in to the Wi\u2011Fi first")
            screenshot("sign-in")
            tap("state_action")
            wait_for("the airline's page", 60, lambda: any("Welcome aboard" in (node.get("text") or "") for node in screen()))
            page.let_through()
            wait_for("a page loads after signing in", 20, loads)
            # The person stays in the browser. Android itself looks again only after ten minutes.
            wait_for("SkyMux is back on", 120, vpn_is_up)
    finally:
        shell("svc wifi enable; svc data enable")
        open_app()
    wait_for("On", 60, lambda: (title() or "").startswith("On"))


def choose_private_dns():
    """Sets a provider that the Wi-Fi reaches by itself, or nothing here says anything about SkyMux."""
    for _ in range(5):
        shell("settings put global private_dns_specifier dns.google; settings put global private_dns_mode hostname")
        time.sleep(5)
        # Android checks each network by itself, and the Wi-Fi around SkyMux.
        wifi = shell("dumpsys connectivity | grep NetworkAgentInfo | grep 'WIFI CONNECTED'")
        if "IS_VALIDATED" in wifi and "PrivateDnsBroken" not in wifi:
            return
        # After a failure Android waits longer and longer. Choosing again makes it look at once.
        print("    The Wi-Fi does not reach the provider without SkyMux either, so choose it again")
        shell("settings put global private_dns_mode opportunistic")
        time.sleep(5)
    raise AssertionError("the Wi-Fi never reached the private DNS provider, even without SkyMux")


def it_works_with_private_dns(_):
    try:
        choose_private_dns()
        wait_for("an app that ignores the proxy", 30, loads)
        wait_for("an app that uses the proxy", 30, lambda: loads(proxy=True))
        # A new network, so that Android has to find the provider again.
        shell("svc wifi disable")
        time.sleep(3)
        wait_for("the same on mobile data", 30, loads)
    finally:
        shell("settings put global private_dns_mode opportunistic; svc wifi enable")
    time.sleep(5)
    every_app_is_online()


def saving_battery_or_data_stops_nothing(_):
    try:
        shell("svc wifi disable; cmd netpolicy set restrict-background true")
        shell("cmd battery unplug; cmd power set-mode 1; input keyevent HOME")
        time.sleep(10)
        every_app_is_online()
        shell("input keyevent SLEEP")
        print("    " + shell("dumpsys deviceidle force-idle deep").strip())
        time.sleep(10)
        every_app_is_online()
    finally:
        shell("dumpsys deviceidle unforce; cmd power set-mode 0; cmd battery reset; svc wifi enable")
        shell("cmd netpolicy set restrict-background false; input keyevent WAKEUP; wm dismiss-keyguard")
        open_app()
    every_app_is_online()


def pages_load_at_once_after_sleeping(seconds):
    """Android stops every program while the phone sleeps. An alarm then wakes it with the screen off."""

    def check(_):
        signal_app("STOP")
        try:
            time.sleep(seconds)
        finally:
            signal_app("CONT")
        reply = load(seconds=20)
        print(f"    first page: {reply}")
        assert reply.status == "204" and float(reply.seconds) < 5, reply
        every_app_is_online(5)

    check.__name__ = f"pages_load_at_once_after_{seconds}_s_asleep"
    return check


def it_comes_back(what):
    def is_back():
        return bool(app_process()) and vpn_is_up()

    wait_for("other apps are online", 20, loads)
    wait_for(f"SkyMux is back after {what}", 90, is_back)
    every_app_is_online()


def it_stays_off_after_androids_stop_button(_):
    # The button in Android's list of active apps. Android doesn't tell the app, and still runs its jobs.
    shell("input keyevent HOME")
    print("    " + shell(f"cmd activity stop-app {APP}").strip())
    wait_for("it is gone", 10, lambda: not vpn_is_up())
    try:
        until = time.monotonic() + 90
        while time.monotonic() < until:
            assert not vpn_is_up(), "SkyMux turned itself on again"
            time.sleep(1)
        assert loads(), "other apps are offline"
    finally:
        print(shell(f"dumpsys activity exit-info {APP} | grep -m 3 reason="))
        open_app()
    if not vpn_is_up():
        tap("main_switch")
    wait_for("it is on again", 40, vpn_is_up)


def it_comes_back_when_android_ends_it(_):
    # What Android does when it needs the memory.
    shell("input keyevent HOME")
    signal_app("KILL")
    wait_for("it is gone", 10, lambda: not vpn_is_up())
    try:
        it_comes_back("a kill")
    finally:
        print(shell("logcat -d -t 3000 | grep -iE 'dev.skymux' | grep -E 'has died|Scheduling restart|Start proc|FGS|FlightAssist' | cut -c1-400 | tail -8"))
        open_app()


def it_comes_back_after_an_update(_):
    shell("input keyevent HOME")
    if not vpn_is_up():
        open_app()
        tap("main_switch")
        wait_for("it is on", 40, vpn_is_up)
        shell("input keyevent HOME")
    print("    " + adb("install", "-r", str(SKYMUX.with_name("app-debug.apk")), timeout=180).strip())
    try:
        it_comes_back("an update")
    finally:
        print(shell("logcat -d -t 3000 | grep -iE 'dev.skymux' | grep -E 'has died|Scheduling restart|Start proc|FGS|FlightAssist' | cut -c1-400 | tail -8"))
        open_app()


def turning_it_off_restores_the_network(_):
    tap("main_switch")
    wait_for("Off", 10, lambda: title() == "Off")
    no_vpn_is_left()


def it_can_be_switched_fast(_):
    place_when_off = find("main_switch")["bounds"]
    for _ in range(3):
        tap("main_switch")
        time.sleep(0.5)
        tap("main_switch")
    time.sleep(3)
    assert (said := settled_title()) == "Off", said
    no_vpn_is_left()
    tap("main_switch")
    wait_for("On with Boost", 40, lambda: title() == "On with Boost")
    # Otherwise a quick second tap misses it.
    assert (place := find("main_switch")["bounds"]) == place_when_off, f"the switch moved from {place_when_off} to {place}"
    every_app_is_online()


def removing_the_app_restores_the_network(_):
    adb("uninstall", APP)
    time.sleep(2)
    no_vpn_is_left()


def it_turns_on(_):
    open_app()
    tap("main_switch")
    tap("accept")
    tap("android:id/button1")
    wait_for("On", 40, lambda: (title() or "").startswith("On"))


# Each part starts on a new phone, so CI runs them side by side.
PARTS = {
    "first-use": [
        the_phone_works_without_skymux,
        it_never_says_on_while_pages_dont_load,
        it_says_on_once_pages_load,
        an_app_that_ignores_the_proxy_gets_through,
        calls_get_through,
    ],
    "two-networks": [
        the_phone_works_without_skymux,
        it_turns_on,
        boost_turns_on_from_a_link,
        mobile_data_helps_only_while_it_may,
    ],
    "real-life": [
        the_phone_works_without_skymux,
        it_turns_on,
        it_says_so_when_the_phone_is_offline,
        it_works_with_private_dns,
        it_waits_for_the_airlines_sign_in,
        boost_turns_on_from_a_link,
        saving_battery_or_data_stops_nothing,
        pages_load_at_once_after_sleeping(20),
        pages_load_at_once_after_sleeping(100),
        # Before the next two: SkyMux turns itself on only once a minute, which would hide a fault here.
        it_stays_off_after_androids_stop_button,
        it_comes_back_when_android_ends_it,
        it_comes_back_after_an_update,
    ],
    "oldest-android": [
        the_phone_works_without_skymux,
        it_turns_on,
        an_app_that_ignores_the_proxy_gets_through,
        calls_get_through,
        it_moves_to_mobile_data_and_back,
        boost_turns_on_from_a_link,
        boost_carries_every_app,
        moving_between_networks_interrupts_nothing,
        turning_it_off_restores_the_network,
        it_can_be_switched_fast,
        removing_the_app_restores_the_network,
    ],
    "changes": [
        the_phone_works_without_skymux,
        it_turns_on,
        chrome_opens_a_page,
        it_moves_to_mobile_data_and_back,
        boost_turns_on_from_a_link,
        boost_carries_every_app,
        moving_between_networks_interrupts_nothing,
        the_phone_test_passes,
        apps_stay_online_when_the_relay_goes_away,
        boost_comes_back_with_the_relay,
        apps_stay_online_after_a_crash,
        turning_it_off_restores_the_network,
        it_can_be_switched_fast,
        removing_the_app_restores_the_network,
    ],
}


def prepare_phone():
    # Reading the screen needs it to hold still, and the lock screen to be gone.
    for scale in ("window_animation_scale", "transition_animation_scale", "animator_duration_scale"):
        shell(f"settings put global {scale} 0")
    shell("settings put global hide_error_dialogs 1")
    shell("svc power stayon true; input keyevent WAKEUP; wm dismiss-keyguard")
    shell(f"pm grant {APP} android.permission.POST_NOTIFICATIONS")
    # Chrome reads this only while it is the app being debugged. It skips the welcome screens.
    shell("echo '_ --disable-fre --no-default-browser-check --no-first-run' > /data/local/tmp/chrome-command-line")
    shell("am set-debug-app --persistent com.android.chrome")
    # Without it, Chrome covers the page with a question about notifications.
    shell("pm grant com.android.chrome android.permission.POST_NOTIFICATIONS")
    adb("logcat", "-c")
    wait_for("the home screen", 120, lambda: len(screen()) > 5 or None)


def explain_failure():
    print("::group::What the phone looked like")
    print([text[:120] for node in screen() if (text := node.get("text"))])
    print("\n".join(shell("logcat -d -b crash").splitlines()[-25:]))
    print(shell("dumpsys activity activities | grep -m 3 ResumedActivity"))
    print(shell("ip -br addr; dumpsys connectivity | grep -m 12 NetworkAgentInfo"))
    print(shell("dumpsys connectivity requests | grep -i cellular | grep skymux | cut -c1-400"))
    print(shell("logcat -d -t 4000 | grep -iE 'skymux|DEBUG  |vpn|FATAL|ActivityTaskManager' | grep -vE 'AppsFilter|Ims|Satellite' | cut -c1-260 | tail -80"))
    print("::endgroup::", flush=True)


def main():
    checks = PARTS[PART]
    SHOTS.mkdir(parents=True, exist_ok=True)
    failed = []
    with tempfile.TemporaryDirectory() as folder:
        install_helpers(folder, "OtherApp", "Screen")
        prepare_phone()
        relay = Relay(folder)
        try:
            for number, check in enumerate(checks, 1):
                name = check.__name__.replace("_", " ")
                print(f"{number}. {name}", flush=True)
                started = time.monotonic()
                try:
                    check(relay)
                    print(f"    ok, {time.monotonic() - started:.0f} s", flush=True)
                except Exception:  # The later checks still say something, so carry on.
                    traceback.print_exc(file=sys.stdout)
                    failed.append(name)
                    explain_failure()
                screenshot(f"{number}-{check.__name__}")
        finally:
            relay.stop()
            SCREEN.stop()
            (SHOTS / "logcat.txt").write_text(adb("logcat", "-d", timeout=120))
    print(f"\n{len(checks) - len(failed)} of {len(checks)} checks passed.")
    for name in failed:
        print(f"Failed: {name}")
    sys.exit(bool(failed))


if __name__ == "__main__":
    main()
