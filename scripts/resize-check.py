#!/usr/bin/env python3
"""Change the display's mode under the running desktop and see if it follows.

    python3 scripts/resize-check.py [WxH ...]

A compositor picks its connector and mode once, at startup. If it never
listens for the display changing after that, everything still works and
nothing looks broken -- the screen is simply the size it was when the desktop
started, forever. That is the fault this looks for, and it is invisible until
somebody resizes the window the VM is drawing into.

The mode is changed from outside the guest, with `VBoxManage setvideomodehint`,
which is the same thing VirtualBox does when you drag the corner of its window.
Then three questions, none of which is a matter of opinion:

    the framebuffer   is the host's own framebuffer now the size we asked for
    the wallpaper     does it fill the new size, rather than leaving a band
    the bar           is the shell still drawn, at the new width

The second is what separates "the mode was set" from "the desktop redrew at
it". A compositor that sets the mode and then keeps compositing at the old
size leaves the rest of the screen showing the clear colour, and the clear
colour is the one thing that should never reach the screen on a finished
desktop -- the wallpaper spans the whole output.

Needs the VM running with the desktop already up; this only watches and pokes.

**The graphics adapter has to be VBoxVGA.** Mode hints reach a guest with no
Guest Additions in it only through HGSMI, and only the legacy adapter serves
them: with VMSVGA nothing arrives at all, and with VBoxSVGA the guest's own
driver says so out loud --

    vboxvideo: hgsmi_get_mode_hints failed: -5

-- after which the kernel still emits a hotplug event, the connector still
reports the mode it had, and a compositor that does everything right looks
exactly like one that does nothing. Set it with:

    VBoxManage modifyvm Starx --graphicscontroller vboxvga
"""
import os
import subprocess
import sys
import time

# The PNG reader and the clear colour come from hole-check.py rather than being
# written again here, so the two checks cannot end up disagreeing about what
# the compositor's clear colour is. Its filename has a hyphen in it, which is
# not an identifier, and it guards its own main -- so it is read and executed
# rather than imported.
_SRC = os.path.join(os.path.dirname(os.path.abspath(__file__)), "hole-check.py")
_ns = {"__name__": "hole_check", "__file__": _SRC}
# With our own argv hidden while it runs. hole-check.py reads a frame count off
# the command line at module level, so running it with "1280x800" in argv --
# which is this script's own argument, and none of its business -- died in
# int() before either of them had done anything.
_argv, sys.argv = sys.argv, sys.argv[:1]
try:
    exec(compile(open(_SRC, encoding="utf-8").read(), _SRC, "exec"), _ns)
finally:
    sys.argv = _argv
decode = _ns["decode"]
ground = _ns["ground"]
windows_path = _ns["windows_path"]

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
VBOXMANAGE = "/mnt/c/Program Files/Oracle/VirtualBox/VBoxManage.exe"
VM = os.environ.get("STARX_VM", "Starx")

# A wide one, a small one, a tall-ish one, and back to where it started. The
# last matters as much as the rest: a compositor that grows and cannot shrink
# passes a test that only ever asks for more room.
SIZES = [(1280, 800), (800, 600), (1600, 900), (1024, 768)]

# How long to wait for a mode change to land. Generous: it is a modeset, a
# fresh set of buffers, and a client that has to be told and then redraw.
SETTLE = 20.0


def shot(path):
    subprocess.run(
        [VBOXMANAGE, "controlvm", VM, "screenshotpng", windows_path(path)],
        capture_output=True,
    )
    return decode(path) if os.path.exists(path) else None


def looks_right(w, h, rgb, clear):
    """Does the wallpaper fill this frame, and is the bar on it?

    Counted rather than eyeballed. The clear colour has no business on a
    finished desktop at all, so a frame composited at the old size inside a
    larger one shows a great deal of it; a handful is the ordinary noise of
    catching a frame mid-settle.

    The bar is near-white pixels along the bottom -- the clock, the chip
    outlines -- and a bar that failed to follow the resize is not merely
    narrow, it is absent from where the bottom of the screen now is.

    And how far the drawing reaches, which is the question the other two do not
    ask. Measured against synthetic frames rather than assumed, because the
    first version of this comment guessed and guessed wrong:

        shortfall in an 800x600 frame   stray  lit   old verdict
        none                                0  8000  pass
        20px                                0  7800  pass   <-- wrong
        60px                                0  7400  pass   <-- wrong
        100px                               0  7000  pass   <-- wrong
        160px (a 640x480 desktop)           0     0  fail

    So the old pair does catch a *gross* shortfall, but only by accident: at
    160px the bar has fallen out of the bottom fifth that `lit` samples. Up to
    about a hundred pixels short -- a visible strip of dead screen down the
    right and along the bottom -- it passes. And note the first column. `stray`
    is zero in every row including the broken ones, because the leftover is not
    the clear colour, it is **black**: nothing ever drew there. The counter this
    function was built around cannot detect the fault it was built for.

    Black is unambiguous, though. The clear colour sums to 37 and the
    wallpaper's own dark ground to about 78, so a threshold at 40 separates
    "the desktop drew here" from "nothing did" with neither landing near it.
    """
    stray, lit = 0, 0
    reach_x, reach_y = 0, 0
    band = h - h // 5
    for y in range(h):
        row = y * w * 3
        for x in range(0, w, 2):        # every other pixel; this is a million
            i = row + x * 3
            r, g, b = rgb[i], rgb[i + 1], rgb[i + 2]
            if (r, g, b) == clear:
                stray += 1
            elif y >= band and r >= 235 and g >= 235 and b >= 235:
                lit += 1
            if r + g + b > 40:
                if x > reach_x:
                    reach_x = x
                if y > reach_y:
                    reach_y = y
    return stray, lit, reach_x, reach_y


def main():
    if not os.path.exists(VBOXMANAGE):
        sys.exit(f"VBoxManage not found at {VBOXMANAGE}")
    running = subprocess.run([VBOXMANAGE, "list", "runningvms"],
                             capture_output=True, text=True).stdout
    if f'"{VM}"' not in running:
        sys.exit(f"{VM} is not running; start it and let the desktop come up")

    sizes = SIZES
    if len(sys.argv) > 1:
        sizes = []
        for a in sys.argv[1:]:
            w, _, h = a.lower().partition("x")
            sizes.append((int(w), int(h)))

    clear = ground()
    tmp = os.path.join(ROOT, ".resize-check")
    os.makedirs(tmp, exist_ok=True)
    print(f"clear colour {clear}, VM {VM!r}")

    first = shot(os.path.join(tmp, "start.png"))
    if not first:
        sys.exit("no screenshot; is the VM running?")
    print(f"starting at {first[0]}x{first[1]}")

    failed = []
    for w, h in sizes:
        subprocess.run(
            [VBOXMANAGE, "controlvm", VM, "setvideomodehint", str(w), str(h), "32"],
            capture_output=True,
        )
        got = None
        deadline = time.time() + SETTLE
        while time.time() < deadline:
            time.sleep(1.0)
            got = shot(os.path.join(tmp, f"{w}x{h}.png"))
            if got and (got[0], got[1]) == (w, h):
                break
        if not got or (got[0], got[1]) != (w, h):
            have = f"{got[0]}x{got[1]}" if got else "nothing"
            print(f"  {w}x{h}: FAILED -- screen is still {have}")
            failed.append(f"{w}x{h}")
            continue

        # A moment more before reading pixels: the mode is set the instant the
        # framebuffer changes size, but the shell is a separate process that
        # has to be told, redraw and commit.
        time.sleep(2.0)
        got = shot(os.path.join(tmp, f"{w}x{h}.png"))
        stray, lit, rx, ry = looks_right(got[0], got[1], got[2], clear)
        # Within a few pixels of both far edges: the sampling steps two columns
        # at a time, and a frame caught a moment early can be a row short.
        fills = rx >= w - 8 and ry >= h - 8
        ok = stray <= 64 and lit >= 40 and fills
        print(f"  {w}x{h}: {'ok' if ok else 'FAILED'} -- "
              f"{stray} clear-colour px, {lit} bar px, "
              f"drawn to {rx + 1}x{ry + 1}")
        if not ok:
            failed.append(f"{w}x{h}")

    if failed:
        print(f"RESULT: FAILED at {', '.join(failed)}")
        return 1
    print(f"RESULT: ok, {len(sizes)} modes")
    return 0


if __name__ == "__main__":
    sys.exit(main())
