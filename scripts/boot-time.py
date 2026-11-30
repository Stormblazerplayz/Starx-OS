#!/usr/bin/env python3
"""Time a boot, from the host, in seconds off `VBoxManage startvm`.

    python3 scripts/boot-time.py [runs]

Nothing inside the guest is asked anything, and that is the point. The guest's
own clock cannot be used for this: VirtualBox's timekeeping watchdog marks the
TSC unstable partway through every boot, CLOCK_MONOTONIC jumps about fifteen
seconds, and `systemd-analyze` then reports a boot roughly twice as long as
the one that happened. Worse, the two CPUs disagree by that amount, so dmesg
timestamps alternate between two series and the gaps between them are fiction.

So this watches the screen instead, which is also what a person waiting for
the desktop is doing. Frames are classified by what they can only be:

    dark      firmware, GRUB, or the kernel and systemd consoles
    desktop   the wallpaper -- the first colourful thing drawn
    bar       the desktop with the shell's bar on it, which is usable

It also reports when the guest's CPU actually started, read out of VBox.log.
The gap in front of that is Qt starting, VBoxSVC answering and the VM's memory
being set up: real time a person waits, and nothing Starx can influence. Worth
separating rather than quietly carrying, because it is a quarter of the total.

Measure on a quiet machine, and compare best-of-N rather than single runs.
A busy host does not slow the boot a little: a run taken against a game and a
disk scanner measured 31s where the same image took 14s an hour earlier, and
one attempt could not start the VM at all.

The host's file cache counts too, so the ISO is read through once before
anything is timed -- the first two boots off a freshly written 392 MB image
measured 31.4s and 21.9s where the next four measured 13.92, 13.99, 13.94 and
13.93. That warming is not a cure: the VM then allocates 4 GB and can evict
what was just cached.
"""
import datetime
import os
import re
import subprocess
import sys
import time

VBOX = r"C:\Program Files\Oracle\VirtualBox\VBoxManage.exe"
if not os.path.exists(VBOX):
    VBOX = "VBoxManage"
VM = os.environ.get("STARX_VM", "Starx")
RUNS = int(sys.argv[1]) if len(sys.argv) > 1 else 1
LIMIT = 120.0

try:
    import numpy as np
    from PIL import Image
except ImportError:
    sys.exit("needs numpy and pillow (this is a Windows-side script)")

HERE = os.path.dirname(os.path.abspath(__file__))
SHOTS = os.path.join(os.path.dirname(HERE), ".boot-time")


def classify(path):
    """dark / desktop / bar, and the numbers behind the verdict."""
    a = np.asarray(Image.open(path).convert("RGB")).astype(np.int16)
    h = a.shape[0]
    mean = float(a.mean())
    # How far the channels sit apart. Console text is grey; the wallpaper is
    # not, and that separates them far more reliably than brightness alone.
    spread = float((a.max(axis=2) - a.min(axis=2)).mean())
    bottom = a[max(0, h - h // 5):]
    lit = int(((bottom[:, :, 0] >= 235) & (bottom[:, :, 1] >= 235)
               & (bottom[:, :, 2] >= 235)).sum())
    if spread >= 8 and mean >= 20:
        # A drawn bar puts 250-280 near-white pixels on the screen. A missing
        # one puts none, which is why this is a threshold and not a test for
        # any at all.
        return "bar" if lit >= 100 else "desktop"
    return "dark"


def state():
    return subprocess.run([VBOX, "showvminfo", VM, "--machinereadable"],
                          capture_output=True, text=True).stdout


def stop():
    """Stop, and wait for the state to say so.

    Polled at 0.5s rather than 0.25s for the same reason as the frame loop
    below: each check is a process, and this one runs while the host is still
    tearing down the previous VM.

    Not for the command to return: VirtualBox releases the machine session a
    moment after it reports the VM stopped, and a startvm inside that window
    blocks. That lands as several unexplained seconds at the front of the
    measurement, or as a run where the VM never starts at all.
    """
    subprocess.run([VBOX, "controlvm", VM, "poweroff"], capture_output=True)
    for _ in range(80):
        if 'VMState="poweroff"' in state():
            return
        time.sleep(0.5)


def guest_cpu_start(t0):
    """When the guest's first instruction ran, in seconds after startvm."""
    log = os.path.join(os.path.expandvars("%USERPROFILE%"),
                       "VirtualBox VMs", VM, "Logs", "VBox.log")
    if not os.path.exists(log):
        return None
    base = on = None
    stamp = re.compile(r"(\d\d):(\d\d):(\d\d\.\d+) ")
    for line in open(log, encoding="utf-8", errors="replace"):
        m = stamp.match(line)
        if not m:
            continue
        rel = int(m.group(1)) * 3600 + int(m.group(2)) * 60 + float(m.group(3))
        if base is None and "Log opened " in line:
            when = line.split("Log opened ", 1)[1].strip().rstrip("Z")[:26]
            base = (datetime.datetime.fromisoformat(when)
                    .replace(tzinfo=datetime.timezone.utc).timestamp() - rel)
        if on is None and "to 'POWERING_ON'" in line:
            on = rel
        if base is not None and on is not None:
            return base + on - t0
    return None


def one_run(n):
    os.makedirs(SHOTS, exist_ok=True)
    for f in os.listdir(SHOTS):
        os.remove(os.path.join(SHOTS, f))

    stop()
    time.sleep(1.0)

    # Retried, because VMState="poweroff" is not the same as the machine
    # session having been released, and LaunchVMProcess fails outright inside
    # that window rather than waiting. It is a short window on an idle host
    # and a longer one on a busy machine, so the fix is to ask again rather
    # than to sleep longer and hope.
    for attempt in range(6):
        t0 = time.time()
        r = subprocess.run([VBOX, "startvm", VM, "--type", "gui"],
                           capture_output=True, text=True)
        if not r.returncode:
            break
        time.sleep(2.0)
    else:
        print("  startvm kept failing:")
        for line in r.stderr.strip().splitlines()[:3]:
            print(f"    {line}")
        return None

    seen, i = {}, 0
    while time.time() - t0 < LIMIT:
        shot = os.path.join(SHOTS, f"{i:04d}.png")
        subprocess.run([VBOX, "controlvm", VM, "screenshotpng", shot],
                       capture_output=True)
        t = time.time() - t0
        i += 1
        if not os.path.exists(shot):
            continue          # the window does not exist yet
        kind = classify(shot)
        seen.setdefault(kind, t)
        if kind == "bar":
            break
        # Slowly while the screen is dark, quickly once it is not.
        #
        # Every screenshot is a whole VBoxManage process talking to VBoxSVC
        # over COM, and a tight loop of those is load the boot being measured
        # has to share the machine with. At 0.3s throughout, the same image
        # measured 15.8s, 25.5s and 26.6s on three consecutive runs, while
        # serial traces of the same boots -- which poll nothing at all -- came
        # in within a second of each other. The instrument was most of the
        # spread. Nothing changes during the dark phase anyway; the resolution
        # is only wanted for the half-second between wallpaper and bar.
        time.sleep(0.15 if "desktop" in seen else 1.0)

    cpu = guest_cpu_start(t0)
    if cpu is not None:
        print(f"  run {n}: guest CPU at {cpu:5.2f}s"
              f"   (VirtualBox's own startup)")
    for k in ("desktop", "bar"):
        if k in seen:
            print(f"  run {n}: {k:8s} at {seen[k]:5.2f}s"
                  + (f"   ({seen[k] - cpu:5.2f}s of it Starx)"
                     if cpu is not None else ""))
        elif k == "desktop" and "bar" in seen:
            # The dark phase is sampled once a second and the wallpaper is only
            # on screen for about half of one before the bar joins it, so this
            # is the common case and not a fault.
            print(f"  run {n}: desktop  not sampled (bar came within the second)")
        else:
            print(f"  run {n}: {k:8s} never appeared")
    return seen.get("bar")


def warm_the_host_cache():
    """Read the attached ISO once, before timing anything.

    The host's file cache is part of this measurement whether it is
    acknowledged or not. A freshly written 392 MB ISO is not in it, and the
    first boots off one measured 31.4s and 21.9s where the next four measured
    13.92, 13.99, 13.94 and 13.93 -- the same image, the same host, a spread of
    seventy milliseconds once the file was cached.

    Which means the interesting comparison, "did this change to the image make
    the boot faster", was being answered partly by "how recently was this file
    written". Reading it through once costs a few seconds and takes the
    question off the table.
    """
    info = state()
    iso = None
    for line in info.splitlines():
        if line.lower().endswith('.iso"') and "=" in line:
            iso = line.split("=", 1)[1].strip('"')
    if not iso or not os.path.exists(iso):
        print("  (no ISO found to warm; first run may read cold)")
        return
    n = 0
    with open(iso, "rb") as f:
        while True:
            b = f.read(8 << 20)
            if not b:
                break
            n += len(b)
    print(f"  warmed {n / (1 << 20):.0f} MB of {os.path.basename(iso)}")


def main():
    print(f"{RUNS} run(s) of {VM!r}")
    warm_the_host_cache()
    try:
        got = [t for t in (one_run(n + 1) for n in range(RUNS)) if t]
    finally:
        # The last VM has to be turned off here, and this is not tidiness.
        #
        # one_run stops the VM before it starts one, so the runs inside a
        # single invocation do not tread on each other -- but nothing stopped
        # the final one, so every invocation left a 4 GB VM running afterwards
        # and nothing said so. That poisons the next measurement in the worst
        # possible way: quietly, and only some of the time. A five-run pass
        # taken against one of those leftovers measured 13.74s best against
        # 27.83s worst, a 2x spread that reads exactly like a boot regression
        # and was the instrument.
        #
        # In a finally, because a run interrupted halfway leaves the same
        # thing behind, and that is when it is least likely to be noticed.
        stop()
    if got:
        got.sort()
        print(f"\nto a usable desktop: best {min(got):.2f}s, "
              f"median {got[len(got) // 2]:.2f}s, worst {max(got):.2f}s")
    else:
        print("\nno run reached the desktop")


main()
