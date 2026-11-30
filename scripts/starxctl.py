#!/usr/bin/env python3
"""Send control messages to the running Starx compositor.

Each argument is one message; the compositor's answer is printed under it.
"ok" is the whole answer for a verb that just does something, so it is not
echoed -- anything else is.

    spawn                 open a terminal
    list                  every window: id, x, y, w, h, state, app_id, title;
                          state is focused, normal, minimized or workspace-N
    blank | wake          switch the screen off, or back on
    display               the screen's mode and size, and every layer on it;
                          a desktop drawn smaller than its screen shows here
    focus <id>            raise it and give it the keyboard
    close [<id>]          ask it to close; no id means the focused window
    settings | assistant  open a shell panel
    centre                open the notification centre (Super+N)
    pointer <x> <y>       put the pointer there
    click [left|right|middle]  press and release where the pointer is
    axis <h> <v>          scroll, in wheel clicks
    key 50+38             press keycodes as a chord (evdev code + 8);
                          the desktop's own shortcuts fire too
    hold 64 | release 64  the two halves of a keystroke on their own, for
                          gestures that last while a key is down -- Alt+Tab's
                          switcher is on screen only between them
    drag <x1> <y1> <x2> <y2>  carry a window from one point to another, as a
                          Super+drag does; let go at an edge and it snaps
    mode [<w>x<h>[@<hz>]]  what the display can do, or drive it at one of them
    switcher              whether an Alt+Tab is in progress, and where it is
    overview              whether the overview is up (Super+W), and where each
                          window went. Each tile is named twice: the cell a
                          click has to land in, and where that window's pixels
                          are. `overview on|off|toggle` moves it; `overview
                          sel <n>` then `overview pick` chooses one
    workspace [<n>|next|prev]  which one is on screen, or go to one
    send <n>|next|prev    put the focused window on another workspace
    type <text>           type text, in whatever layout the keyboard has
    clipboard             what is copied, on the line after `clipboard`
    clipboard set <text>  copy text, as if a window had; Ctrl+V pastes it
    screenshot <path>     write the next frame there
    wallpaper [<n>|<name>]  which one is on, or put another one on:
                          capsules, tide, ember, plain, aurora, ridge, mesh
    lock                  put the lock screen up. `err no password` means this
                          account has none, and a lock screen guarding nothing
                          is one nobody could open
    locked                yes or no
    unlock <password>     try it. The answer goes to the shell, which is what
                          takes the screen down; this prints only whether the
                          attempt was accepted for checking
    suspend               sleep; the machine wakes with this session still on it
    restart               reboot the machine
    help                  ask the compositor for this list
    quit                  end the session

While the screen is locked the compositor answers `err locked` to everything
above except `help`, `display`, `locked`, `lock` and `unlock`. That is
deliberate: this socket can spawn programs, type keystrokes and photograph the
screen, and it is reachable by anything running as this user. (`lock` is on the
list because it is already true — it answers `ok` and does nothing.)
"""
import glob
import os
import socket
import sys
import time

runtime = os.environ.get("XDG_RUNTIME_DIR", "/run/starx")
socks = sorted(glob.glob(os.path.join(runtime, "starx-*-ctl")))
if not socks:
    print("no starx control socket in", runtime)
    sys.exit(1)
# The newest one, not the alphabetically first: a compositor that was killed
# leaves its socket file behind, and the next one then binds starx-2 while this
# still picked up the dead starx-1 and sent every message into it.
ctl = max(socks, key=os.path.getmtime)
s = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
mine = os.path.join(runtime, "starxctl-%d" % os.getpid())
try:
    os.unlink(mine)
except OSError:
    pass
s.bind(mine)
# Run as root against a desktop that is not root's (Starx Lite: the session
# is the user `orbit`, and a shell on the serial line or starx-agent is root),
# the compositor cannot write its answer into a socket root owns -- so every
# command looked unanswered, and was resent five times. Give the reply socket
# to whoever owns the control socket; as anyone but root this is a no-op.
if os.geteuid() == 0:
    try:
        st = os.stat(ctl)
        os.chown(mine, st.st_uid, st.st_gid)
    except OSError:
        pass
s.settimeout(1.0)
failed = False
try:
    for msg in sys.argv[1:]:
        # Sent until it is acknowledged. A unix datagram to a live socket can
        # still be dropped -- a full receive buffer is enough -- and a command
        # that vanished looks exactly like one that was carried out.
        reply = None
        for attempt in range(5):
            try:
                s.sendto(msg.encode(), ctl)
            except OSError as e:
                print("could not send %r to %s: %s" % (msg, os.path.basename(ctl), e))
                sys.exit(1)
            try:
                # Large enough for `list` on a busy screen. The kernel gives
                # up the whole datagram or none of it, so a short buffer here
                # would truncate the answer rather than come back for the rest.
                reply = s.recv(65536).decode(errors="replace").strip()
                break
            except socket.timeout:
                continue
        if reply is None:
            print("no answer to %r from %s" % (msg, os.path.basename(ctl)))
            sys.exit(1)
        print("->", msg, "(%s)" % os.path.basename(ctl))
        # The answer is not a receipt any more: it carries what was asked for,
        # and it says so when the verb was not understood. Passing that through
        # is the whole reason the compositor bothers to compose it.
        if reply and reply != "ok":
            print(reply)
        if reply.startswith("err "):
            failed = True
        time.sleep(0.25)
finally:
    # Leave nothing behind for the next run to trip over.
    s.close()
    try:
        os.unlink(mine)
    except OSError:
        pass

# A rejected verb is a failed run. Printing the error and exiting 0 is how a
# broken script goes on looking like a working one.
sys.exit(1 if failed else 0)
