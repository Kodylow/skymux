"""What test-vpn.py and test-waiting.py need to use an app on a running Android emulator."""

import json
import os
import select
import subprocess
from pathlib import Path

APP = "dev.skymux"
HELPERS = "/data/local/tmp/helpers.jar"


def adb(*args, timeout=60):
    done = subprocess.run(["adb", *args], capture_output=True, timeout=timeout, check=False)
    if done.stderr.strip():
        print(f"    {args[-1][:60]}: {done.stderr.decode(errors='replace').strip()[:300]}")
    return done.stdout.decode(errors="replace")


def shell(command, timeout=60):
    return adb("shell", command, timeout=timeout)


def install_helpers(folder, *names):
    """Programs beside this file that run from the shell, which Android counts as an app of its own."""
    sdk = Path(os.environ["ANDROID_HOME"])
    android = sorted(sdk.glob("platforms/android-*/android.jar"))[-1]
    d8 = sorted(sdk.glob("build-tools/*/d8"))[-1]
    sources = [Path(__file__).with_name(f"{name}.java") for name in names]
    subprocess.run(["javac", "--release", "17", "-cp", android, "-d", folder, *sources], check=True)
    classes = [f"{folder}/{name}.class" for name in names]
    subprocess.run([d8, "--lib", android, "--output", f"{folder}/helpers.jar", *classes], check=True)
    adb("push", f"{folder}/helpers.jar", HELPERS)


def full_id(name):
    """An id such as `state_title`, or `package:id/name` for other apps."""
    return name if ":" in name else f"{APP}:id/{name}"


class Screen:
    """Screen.java on the phone, which answers every line."""

    def __init__(self):
        self.process = None

    def ask(self, line=""):
        for _ in range(3):
            if self.process is None or self.process.poll() is not None:
                command = f"CLASSPATH={HELPERS} app_process / Screen"
                self.process = subprocess.Popen(
                    ["adb", "shell", "-T", command], stdin=subprocess.PIPE, stdout=subprocess.PIPE
                )
            try:
                self.process.stdin.write(f"{line}\n".encode())
                self.process.stdin.flush()
                if select.select([self.process.stdout], [], [], 20)[0]:
                    return json.loads(self.process.stdout.readline())
                print("    the screen didn't answer")
            except (OSError, ValueError) as problem:
                print(f"    the screen can't be read: {problem}")
            self.stop()
        raise AssertionError("the screen can't be read")

    def stop(self):
        if self.process:
            self.process.kill()
            self.process.wait()
            self.process = None
