import importlib.util, sys, time
from pathlib import Path
spec = importlib.util.spec_from_file_location("phone", Path(__file__).with_name("test-phone.py"))
p = importlib.util.module_from_spec(spec); spec.loader.exec_module(p)
p.LOG = Path(sys.argv[2]); p.LOG.mkdir(exist_ok=True)
print(p.adb("install", "-r", sys.argv[1], timeout=180))
p.shell(f"svc power stayon usb; pm grant {p.APP} android.permission.POST_NOTIFICATIONS; logcat -G 16M")
def job():
    out = p.shell("dumpsys jobscheduler " + p.APP)
    start = out.find("/7404")
    lines = out[start:start + 3500].splitlines()
    keep = ("7404", "Required", "Satisfied", "Unsatisfied", "Network", "network", "Enqueue", "Run time", "Ready", "Minimum", "Last")
    print("\n".join("      " + l.strip()[:200] for l in lines if any(k in l for k in keep)))
    print("\n".join("      hist " + l.strip()[:160] for l in out.splitlines() if "#7404" in l or "/7404" in l and ("START" in l or "STOP" in l))[-3000:])
p.turn_on(); p.shell("input keyevent HOME")
for age in (3, 10, 40, 100, 200):
    p.open_app(); p.tap("main_switch"); p.wait_for("off", 20, lambda: not p.vpn_is_up())
    time.sleep(65)  # A second return within a minute of the last is refused by design.
    p.turn_on(); p.shell("input keyevent HOME")
    began = time.monotonic()
    while time.monotonic() - began < age:
        time.sleep(1)
    print(f"== kill at age {age}"); job()
    p.shell("logcat -c"); p.end_app()
    try:
        p.wait_for(f"back, age {age}", 100, p.vpn_is_up)
    except AssertionError as e:
        print("   ", e)
    print(p.shell("logcat -d | grep -iE 'dev.skymux' | grep -E 'has died|Scheduling restart|Start proc|FGS|JobStore|JobSched' | cut -c1-260 | head -12"))
    job()
