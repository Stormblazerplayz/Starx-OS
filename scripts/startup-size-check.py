#!/usr/bin/env python3
"""Change the display while the compositor is still starting, and see if it notices.

    python3 scripts/startup-size-check.py [WxH] [--at SECONDS | --sweep A-B]

`resize-check.py` changes the mode under a desktop that is already up. This
changes it *during startup*, which is a different fault: the compositor is not
yet listening for the display, so there is nothing to notice the change and
nothing will say so later.

Run against a build with `data.reconfigure()` removed from `drm.rs`, a sweep of
eleven delays across startup came up correct every time -- so this covers a
hole that is visible in the code and has not been shown to swallow anything.
That is worth knowing before reading a pass here as proof of much.

The compositor picks a mode near the top of `run()` and inserts the udev source
that watches for the display changing about a hundred and sixty lines later.
Anything that changes in between fires a uevent with nobody listening -- and a
display change does not repeat itself, so the desktop then draws the startup
size for the whole session. Every automated check missed it because every
automated check ran headless, and **headless VirtualBox sends no size hint at
all**: the guest came up at the connector default and stayed there, correct by
accident. A GUI boot sends the window's saved size as the guest's graphics
driver initialises, which is the same moment the compositor is starting.

Rather than require a GUI boot -- which takes over somebody's screen and is
awkward to run unattended -- this sends **one** hint at a chosen delay and then
nothing, which is the real case: VirtualBox hands over the saved window size
once and never repeats it. `--sweep A-B` walks the delay a second at a time,
one boot each, because the blind window is only about a tenth of a second wide
and its position depends on how fast the guest got that far.

Firing hints repeatedly does not work and looks like it does. The first version
of this sent one every half second for thirty seconds and passed against a
build with the fix deliberately removed: the udev source arms partway through,
so a hint missed in the blind window was corrected by the next one along.

The verdict is the one that matters and the one nothing was asking: does the
desktop reach the far edges of the screen it is on. A compositor drawing 640x480
inside an 800x600 scanout leaves the rest **black** -- never drawn, not cleared
-- so it is the reach that has to be measured, not the clear colour.
"""
import os
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
VBOXMANAGE = os.environ.get(
    "VBOXMANAGE", "/mnt/c/Program Files/Oracle/VirtualBox/VBoxManage.exe"
)
VM = os.environ.get("STARX_VM", "Starx")
# Not the connector's default of 1024x768: a pass has to mean the hint was
# followed, not that nothing happened.
DEFAULT = (1152, 864)
SETTLE = 90.0
# Late enough that the compositor has chosen a mode, early enough that it may
# not yet be listening. Measured marks: renderer up 3.3s into its own startup.
DELAY = 8.0


def vbox(*args, **kw):
    return subprocess.run([VBOXMANAGE, *args], capture_output=True, text=True, **kw)


def state():
    return vbox("showvminfo", VM, "--machinereadable").stdout


def power_off():
    """Off *and* unlocked. VirtualBox holds the session after the VM stops."""
    vbox("controlvm", VM, "poweroff")
    for _ in range(120):
        info = state()
        locked = any(
            l.startswith('SessionName="') and l != 'SessionName=""'
            for l in info.splitlines()
        )
        if 'VMState="poweroff"' in info and not locked:
            return True
        time.sleep(0.5)
    return False


def _hole_check():
    """hole-check.py's PNG decoder, borrowed rather than written again.

    It runs its own checks at import, and reads sys.argv while doing it, so
    argv is shielded and the SystemExit it raises on the way out is expected.
    """
    import importlib.util

    spec = importlib.util.spec_from_file_location(
        "hole_check", os.path.join(HERE, "hole-check.py")
    )
    mod = importlib.util.module_from_spec(spec)
    saved = sys.argv
    sys.argv = ["hole-check.py"]
    try:
        spec.loader.exec_module(mod)
    except SystemExit:
        pass
    finally:
        sys.argv = saved
    return mod


HC = _hole_check()


def shot(path):
    """The guest's scanout, as (w, h, rgb) -- or None if it has none yet.

    VBoxManage is told the Windows spelling of the path and this script reads
    the WSL one. Handing a Windows binary /mnt/c/... is not an error anybody
    reports: it writes nothing, every frame comes back missing, and the check
    says the guest never drew. hole-check.py's docstring records that happening
    on its own first run; this repeated it, which is what the helper is for.
    """
    if os.path.exists(path):
        os.remove(path)
    vbox("controlvm", VM, "screenshotpng", HC.windows_path(path))
    if not os.path.exists(path) or os.path.getsize(path) == 0:
        return None
    return HC.decode(path)


def reach(w, h, rgb):
    """How far the drawing gets, in x and y. Black is 'nothing drew here'."""
    rx = ry = 0
    for y in range(0, h, 2):
        row = y * w * 3
        for x in range(0, w, 2):
            i = row + x * 3
            if rgb[i] + rgb[i + 1] + rgb[i + 2] > 40:
                if x > rx:
                    rx = x
                if y > ry:
                    ry = y
    return rx + 1, ry + 1


def main():
    if not os.path.exists(VBOXMANAGE):
        sys.exit(f"VBoxManage not found at {VBOXMANAGE}")

    want, delays = DEFAULT, [DELAY]
    args = list(sys.argv[1:])
    while args:
        a = args.pop(0)
        if a == "--at":
            delays = [float(args.pop(0))]
        elif a == "--sweep":
            lo, _, hi = args.pop(0).partition("-")
            delays = [float(lo) + i for i in range(int(float(hi) - float(lo)) + 1)]
        else:
            x, _, y = a.lower().partition("x")
            want = (int(x), int(y))
    w, h = want

    failed = []
    for delay in delays:
        rc = one_boot(w, h, delay)
        if rc:
            failed.append(delay)
    if len(delays) > 1:
        print()
        if failed:
            print("RESULT: FAILED at t+" + ", t+".join(f"{d:.0f}s" for d in failed))
            return 1
        print(f"RESULT: ok, {len(delays)} delays")
    return 1 if failed else 0


def one_boot(w, h, delay):
    print(f"VM {VM!r}, {w}x{h}, one hint at t+{delay:.0f}s")
    if not power_off():
        sys.exit("the machine never became available")

    r = vbox("startvm", VM, "--type", "headless")
    if r.returncode:
        sys.exit(r.stderr.strip()[:300])
    t0 = time.time()

    # ONE hint, at one moment, and then silence.
    #
    # The first version of this fired every half second for thirty seconds and
    # was worthless: the udev source arms about 3.3s into the compositor's own
    # startup, so any hint missed in the blind window was corrected by the next
    # one a moment later. It passed against a build with the fix deliberately
    # removed, which is the definition of a check that is not checking.
    #
    # The fault needs a change that arrives while nobody is listening and never
    # arrives again -- which is the real case exactly, because VirtualBox sends
    # the saved window size once, as the guest's graphics driver comes up. So:
    # one hint, at a delay the caller chooses, and then nothing to rescue it.
    time.sleep(delay)
    vbox("controlvm", VM, "setvideomodehint", str(w), str(h), "32")
    print(f"  one hint at t+{delay:.1f}s, then silence")

    tmp = os.path.join(ROOT, ".resize-check")
    os.makedirs(tmp, exist_ok=True)
    path = os.path.join(tmp, "startup.png")

    got = None
    deadline = time.time() + SETTLE
    while time.time() < deadline:
        time.sleep(2.0)
        got = shot(path)
        if got and (got[0], got[1]) == (w, h):
            break
    if not got:
        print("RESULT: FAILED -- the guest never produced a frame")
        return 1
    if (got[0], got[1]) != (w, h):
        print(f"RESULT: FAILED -- screen is {got[0]}x{got[1]}, asked for {w}x{h}")
        return 1

    # A moment for the shell: the compositor can be at the new size a frame
    # before the bar has been reconfigured and redrawn at it.
    time.sleep(6.0)
    got = shot(path)
    rx, ry = reach(got[0], got[1], got[2])
    ok = rx >= got[0] - 8 and ry >= got[1] - 8
    print(f"  screen {got[0]}x{got[1]}, desktop drawn to {rx}x{ry}")
    if not ok:
        print("RESULT: FAILED -- the desktop does not fill the screen it is on")
        return 1
    print("RESULT: ok")
    return 0


sys.exit(main())
