#!/usr/bin/env python3
"""Look for regions the compositor cleared and then never drew into.

    python3 scripts/hole-check.py [frames]

The compositor paints a damaged region with GROUND before drawing the elements
that cover it. The wallpaper spans the whole output, so once the desktop is up
not one pixel of that colour should ever reach the screen. Every one that does
is a rectangle that was cleared and left empty -- which is what a flickering
desktop looks like from the inside.

That makes this the rare check with no judgement in it. A frame that "looks
wrong" is an opinion until you can count pixels that have no business
existing; nothing else here can tell a bar that is drawn badly from a bar that
is drawn differently than you expected.

Through VirtualBox, deliberately. QEMU's screendump reads the virtio-gpu
resource with nothing synchronising it against the guest's own drawing, so it
returns frames caught halfway through being rendered and invents holes of its
own -- it reported no difference for the change that took these from 31 frames
in 40 down to 2 in 24. Stopping the VM first does not help: the stop lands
mid-render too. VirtualBox reads its own framebuffer and does not have that
problem.

The VM has to be running the desktop already; this only watches.
"""
import os
import re
import shutil
import struct
import subprocess
import sys
import zlib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
VBOXMANAGE = "/mnt/c/Program Files/Oracle/VirtualBox/VBoxManage.exe"
VM = os.environ.get("STARX_VM", "Starx")
FRAMES = int(sys.argv[1]) if len(sys.argv) > 1 else 24

# How many stray pixels to forgive.
#
# Not zero. A frame caught during the desktop's first moments -- while the bar
# is mapping and the layer map is still settling -- can carry a handful, and
# failing the build over sixteen pixels that no one can see would make this
# check something people learn to ignore. The fault it exists to catch is
# hundreds to thousands of pixels at a time.
TOLERANCE = 64

# How many near-white pixels the bar puts on the screen when it is drawn.
#
# Below this it is not damaged, it is absent -- and absence is invisible to the
# hole count, which is why this check reported an improving desktop all evening
# while the bar was blinking out of two frames in five. A missing element
# leaves the wallpaper showing through, the wallpaper is not the clear colour,
# and so there is no hole to find. Measured: a drawn bar puts 250-280 such
# pixels up, a missing one puts exactly none.
LIT = 100


def windows_path(path):
    """The same file, named the way a Windows program can open it.

    VBoxManage is a Windows binary and this script runs under WSL, so the
    path it is told to write to has to cross that boundary. Handing it a
    /tmp/... directory is not an error anyone reports -- it simply writes
    nothing, and every frame comes back missing. Which is exactly what the
    first run of this check did.
    """
    if path.startswith("/mnt/") and len(path) > 6 and path[6] == "/":
        return f"{path[5].upper()}:\\" + path[7:].replace("/", "\\")
    return path


def ground():
    """The compositor's clear colour, read from the compositor.

    Parsed rather than written down here so the two cannot drift apart: a
    check that looks for last month's colour passes no matter what is on the
    screen.
    """
    src = os.path.join(ROOT, "crates", "starx-compositor", "src", "main.rs")
    with open(src, encoding="utf-8") as f:
        m = re.search(
            r"const GROUND: Color32F = Color32F::new\(\s*"
            r"([0-9.]+),\s*([0-9.]+),\s*([0-9.]+)",
            f.read(),
        )
    if not m:
        sys.exit("could not find GROUND in the compositor source")
    return tuple(round(float(v) * 255) for v in m.groups())


def decode(path):
    """A PNG as (width, height, RGB bytes). 8-bit RGB and RGBA only.

    Written out by hand because nothing that can read an image is installed
    here, and the alternative is asking people to install a toolchain to run
    one check.
    """
    d = open(path, "rb").read()
    i, idat, w, h, chans = 8, b"", 0, 0, 3
    while i < len(d):
        n = struct.unpack(">I", d[i:i + 4])[0]
        tag, body = d[i + 4:i + 8], d[i + 8:i + 8 + n]
        if tag == b"IHDR":
            w, h, depth, colour = struct.unpack(">IIBB", body[:10])
            if depth != 8 or colour not in (2, 6):
                sys.exit(f"{path}: not 8-bit RGB or RGBA")
            chans = 3 if colour == 2 else 4
        elif tag == b"IDAT":
            idat += body
        i += 12 + n
    raw = zlib.decompress(idat)
    stride, out, prev, pos = w * chans, bytearray(), bytes(w * chans), 0
    for _ in range(h):
        f = raw[pos]
        pos += 1
        line = bytearray(raw[pos:pos + stride])
        pos += stride
        for x in range(stride):
            a = line[x - chans] if x >= chans else 0
            b = prev[x]
            c = prev[x - chans] if x >= chans else 0
            if f == 1:
                line[x] = (line[x] + a) & 255
            elif f == 2:
                line[x] = (line[x] + b) & 255
            elif f == 3:
                line[x] = (line[x] + (a + b) // 2) & 255
            elif f == 4:
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                pr = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                line[x] = (line[x] + pr) & 255
        out += line
        prev = bytes(line)
    if chans == 3:
        return w, h, bytes(out)
    rgb = bytearray(w * h * 3)
    for n in range(w * h):
        rgb[n * 3:n * 3 + 3] = out[n * 4:n * 4 + 3]
    return w, h, bytes(rgb)


def scan(w, h, rgb, want):
    """Clear-colour pixels and the box they fall in, and how lit the bar is.

    One pass for both. They are looking for opposite faults -- something drawn
    that should not be, and something not drawn that should be -- but they read
    the same million pixels to do it.
    """
    xs, ys, n, bar = [], [], 0, 0
    top = max(0, h - h // 5)
    for y in range(h):
        row = rgb[y * w * 3:(y + 1) * w * 3]
        in_bar = y >= top
        for x in range(w):
            p = row[x * 3:x * 3 + 3]
            if all(abs(p[i] - want[i]) <= 2 for i in range(3)):
                xs.append(x)
                ys.append(y)
                n += 1
            elif in_bar and p[0] >= 235 and p[1] >= 235 and p[2] >= 235:
                bar += 1
    where = f"x {min(xs)}-{max(xs)} y {min(ys)}-{max(ys)}" if n else ""
    return n, where, bar


def main():
    want = ground()
    print(f"clear colour {want}, {FRAMES} frames from VM {VM!r}")
    if not os.path.exists(VBOXMANAGE):
        sys.exit(f"VBoxManage not found at {VBOXMANAGE}")

    running = subprocess.run([VBOXMANAGE, "list", "runningvms"],
                             capture_output=True, text=True).stdout
    if f'"{VM}"' not in running:
        sys.exit(f"{VM} is not running; start it and let the desktop come up")

    # Somewhere both sides can reach: inside the checkout, which is on the
    # Windows filesystem, rather than the Linux temp directory VBoxManage
    # cannot write to.
    tmp = os.path.join(ROOT, ".hole-check")
    os.makedirs(tmp, exist_ok=True)
    worst, bad, total, gone = 0, 0, 0, 0
    try:
        for i in range(FRAMES):
            shot = os.path.join(tmp, f"{i}.png")
            subprocess.run(
                [VBOXMANAGE, "controlvm", VM, "screenshotpng", windows_path(shot)],
                capture_output=True,
            )
            if not os.path.exists(shot):
                print(f"  frame {i}: no screenshot")
                continue
            total += 1
            w, h, rgb = decode(shot)
            n, where, bar = scan(w, h, rgb, want)
            if n:
                bad += 1
                worst = max(worst, n)
                print(f"  frame {i}: {n} px cleared and never drawn  {where}")
            if bar < LIT:
                gone += 1
                print(f"  frame {i}: no bar on the screen ({bar} lit px)")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)

    if not total:
        sys.exit("no frames captured")
    print(f"{bad} of {total} frames with holes, worst {worst} px")
    print(f"{gone} of {total} frames with no bar on the screen")
    if worst > TOLERANCE:
        print(f"RESULT: FAILED (over the {TOLERANCE} px tolerance)")
        return 1
    # No tolerance for this one. A bar that is on the screen for one frame and
    # gone the next is the whole complaint, and one such frame in a couple of
    # dozen is still a bar that visibly blinks.
    if gone:
        print("RESULT: FAILED (the bar left the screen)")
        return 1
    print("RESULT: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
