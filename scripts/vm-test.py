#!/usr/bin/env python3
"""Boot Starx in QEMU over a serial console and drive it by hand.

Used to test the installer against a blank disk without needing a screen.

    live     boot the ISO and check the desktop came up
    install  run the installer onto the blank disk
    secure   install with a password, and check the disk got one
    persist  a live boot keeps what you put on it, if you gave it somewhere
    boot     boot what the installer left on the disk
    apt      install a package on the installed system
    audio    the sound server is running and owns a sink
    apps     the launchers a user expects are installed and in the menu
    window   a window opens and the compositor survives it
    shell    the bar is still running after two minutes
    respawn  and comes back, with its bar, after being killed
    suspend  the machine sleeps, wakes itself, and still has a desktop
    revive   the whole desktop comes back after the compositor is killed
    browser  Super+2 starts Firefox, and it maps a window
    files    Super+3 opens the file manager on the home directory, not on /
    assistant  the model service answers on loopback, in the shape the panel speaks
    ask      the assistant panel itself opens and draws
    drawn    a window is painted where the compositor says it is
    perms    an unprivileged process can verify a password
    logs     what journalctl -u starx actually shows a user
    typing   the compositor can type into a real window
    volume   the volume keys reach the sound server
    clip     the clipboard and the primary selection both work
    picture  frames off the guest's screen, to see what it draws
    burst    the same, one a second, to catch what only lasts a frame
    notify   a notification reaches the session bus
    user     the session is not root, owns its home, and can sudo
    power    the shutdown button actually shuts the machine down

Everything but `live`, `install` and `secure` runs against the installed disk. That is
the configured system: the live image is still running dpkg --configure in the
background for its first few minutes, and a service that has not been
configured yet has not been enabled either, which reads exactly like a broken
one.

The live system autologins, so there is no login prompt to wait for and no
reliable cue that the shell is ready. Rather than guess, this keeps offering
the command every few seconds until the output shows it took.
"""
import json
import os
import re
import socket
import struct
import base64
import subprocess
import sys
import time
import zlib

ISO = os.path.expanduser("~/.cache/starx/iso/starx.iso")
DISK = os.path.expanduser("~/.cache/starx/testdisk.img")
MODES = ("live", "install", "secure", "persist", "boot", "apt", "audio", "apps",
         "respawn", "suspend", "revive", "browser", "files", "assistant", "ask",
         "drawn", "perms", "lock", "idle",
         "window", "shell", "typing", "volume", "clip", "workspace",
         "logs", "notify", "centre", "gui", "cycle", "snap", "switch",
         "overview", "resolution", "wallpaper", "panels", "selftest",
         "user", "picture", "motion", "bar", "power",
         "burst")
MODE = sys.argv[1] if len(sys.argv) > 1 else "install"
LOG = sys.argv[2] if len(sys.argv) > 2 else "/tmp/vm.log"


# A PNG reader, for the guest.
#
# Every other check reads text off the serial line, and text cannot answer what
# is actually on the screen. The compositor writes its own composited frame to a
# PNG on request, which is the only trustworthy picture of a Starx display --
# the hypervisor's screendump has been caught inventing faults that the
# compositor's own framebuffer does not have.
#
# There is nothing in the image that will decode a PNG, so this goes in with the
# command: zlib'd and base64'd onto one line, because the console takes one line
# at a time and has a hard limit on how long it may be. Written out here rather
# than pasted as a blob so it can be read.
#
# It stops decoding at the last row anybody asked about. Filters chain down the
# image so the rows above a sample all have to be undone, but the rows below it
# do not -- and a full 1280x800 unfilter in interpreted python inside a VM is
# the difference between a second and a minute.
PNG_PICK = """import struct,sys,zlib
d=open(sys.argv[1],'rb').read()
pts=[(int(sys.argv[i]),int(sys.argv[i+1])) for i in range(2,len(sys.argv),2)]
p=8;idat=b'';w=h=0;ct=6
while p<len(d):
    n=struct.unpack('>I',d[p:p+4])[0];k=d[p+4:p+8];b=d[p+8:p+8+n]
    if k==b'IHDR':w,h,_,ct=struct.unpack('>IIBB',b[:10])
    elif k==b'IDAT':idat+=b
    p+=12+n
print('size',w,h,ct)
if not pts:sys.exit(0)
raw=zlib.decompress(idat)
bpp=4 if ct==6 else 3
st=w*bpp
rows={};prev=bytearray(st);q=0
for y in range(min(max(v for _,v in pts)+1,h)):
    f=raw[q];ln=bytearray(raw[q+1:q+1+st]);q+=1+st
    for i in range(st):
        a=ln[i-bpp] if i>=bpp else 0
        u=prev[i]
        c=prev[i-bpp] if i>=bpp else 0
        if f==1:ln[i]=(ln[i]+a)&255
        elif f==2:ln[i]=(ln[i]+u)&255
        elif f==3:ln[i]=(ln[i]+(a+u)//2)&255
        elif f==4:
            pa=abs(u-c);pb=abs(a-c);pc=abs(a+u-2*c)
            pr=a if pa<=pb and pa<=pc else (u if pb<=pc else c)
            ln[i]=(ln[i]+pr)&255
    rows[y]=bytes(ln);prev=ln
for x,y in pts:
    r=rows.get(y)
    if r is None or x>=w:print('pixel',x,y,'off');continue
    print('pixel',x,y,r[x*bpp],r[x*bpp+1],r[x*bpp+2])
"""

# One line that leaves the reader at /tmp/pick.py. zlib rather than gzip: gzip
# stamps the time into its header, so the same script would produce a different
# command on every run and nothing here would be reproducible.
# What a mouse move costs the shell, measured in the guest.
#
# Sent straight down the control socket rather than through starxctl, so that a
# run is a few hundred messages from one process rather than a few hundred
# processes: the point is to load the shell, not the guest's fork path. The
# pause between them is what makes it a mouse rather than a burst -- delivered
# back to back they coalesce into a handful of frames and cost nothing, which
# would have this reporting a fix that was not there.
MOTION_PROBE = """import glob,os,socket,sys,time
runtime=os.environ.get('XDG_RUNTIME_DIR','/run/starx')
socks=glob.glob(os.path.join(runtime,'starx-*-ctl'))
if not socks:
    print('motion no-socket');sys.exit(1)
ctl=max(socks,key=os.path.getmtime)
s=socket.socket(socket.AF_UNIX,socket.SOCK_DGRAM)
s.bind(os.path.join(runtime,'motion-%d'%os.getpid()))
s.settimeout(4.0)
def pid(name):
    for d in os.listdir('/proc'):
        if not d.isdigit():
            continue
        try:
            if open('/proc/%s/comm'%d).read().strip().startswith(name):
                return d
        except OSError:
            pass
    return None
def ticks(p):
    if not p:
        return 0
    try:
        f=open('/proc/%s/stat'%p).read().rsplit(')',1)[1].split()
        return int(f[11])+int(f[12])
    except (OSError,IndexError,ValueError):
        return 0
def send(m):
    s.sendto(m.encode(),ctl)
    try:
        s.recvfrom(65536)
    except socket.timeout:
        pass
def threads(p):
    # Per thread, because /proc/<pid>/stat is the whole process and a cost
    # that does not move when the screen does is not being paid by the thread
    # that draws.
    out={}
    try:
        for t in os.listdir('/proc/%s/task'%p):
            try:
                f=open('/proc/%s/task/%s/stat'%(p,t)).read()
                nm=f.split('(',1)[1].rsplit(')',1)[0]
                g=f.rsplit(')',1)[1].split()
                out[t]=(nm,int(g[11])+int(g[12]))
            except (OSError,IndexError,ValueError):
                pass
    except OSError:
        pass
    return out
def busiest(a,b,k):
    d=[(v[1]-a.get(t,(v[0],0))[1],v[0]) for t,v in b.items()]
    d.sort(reverse=True)
    return ','.join('%s:%d'%(n,c) for c,n in d[:k] if c>0) or 'none'
W=int(sys.argv[1]);H=int(sys.argv[2]);N=int(sys.argv[3])
sh=pid('starx-shell');co=pid('starx-composito')
y=H-24;mid=W//2
def phase(fn):
    time.sleep(1.5)
    a,b=ticks(sh),ticks(co);t=time.time()
    fn()
    return ticks(sh)-a,ticks(co)-b,time.time()-t
def sweep(x0,span):
    for i in range(N):
        send('pointer %d %d'%(x0+(i%span),y))
        time.sleep(0.004)
time.sleep(3)
send('pointer %d %d'%(mid,y))
st,sc,sw=phase(lambda:sweep(mid,4))
# The control. Same window, same place, no mouse in it -- so that the cost of
# a shell that is merely running can be told from the cost of moving a mouse
# over it. Without this the two are one number and any fix looks partial.
t0=threads(sh)
it,ic,iw=phase(lambda:time.sleep(sw))
t1=threads(sh)
wt,wc,ww=phase(lambda:sweep(mid-300,600))
print('motion still=%d idle=%d sweep=%d still_comp=%d idle_comp=%d '
      'sweep_comp=%d walls=%.1f/%.1f/%.1f n=%d shell=%s idle_threads=%s'
      %(st,it,wt,sc,ic,wc,sw,iw,ww,N,sh or 'none',busiest(t0,t1,3)))
"""

PROBE = (
    b"echo "
    + base64.b64encode(zlib.compress(MOTION_PROBE.encode(), 9))
    + b" | python3 -c \"import base64,sys,zlib;"
    b"open('/tmp/motion.py','wb').write("
    b"zlib.decompress(base64.b64decode(sys.stdin.read())))\"; "
)


# The bar, read out of the compositor's own composited frame.
#
# This frame is re-rendered from scratch with a tracker that has no history,
# so every element is drawn whether it changed or not. That is the whole point
# here: a region that the *screen* shows as bare ground because it was cleared
# and never redrawn will be filled in correctly in this one. So if the clear
# colour turns up here, the bar is genuinely being drawn wrong, and if it does
# not, the fault is in what reaches the scanout. One number tells the two
# apart, and they have completely different fixes.
BAR_PROBE = """import struct,sys,zlib
d=open(sys.argv[1],'rb').read()
g=tuple(int(v) for v in sys.argv[2:5])
p=8;idat=b'';w=h=0;ct=6
while p<len(d):
    n=struct.unpack('>I',d[p:p+4])[0];k=d[p+4:p+8];b=d[p+8:p+8+n]
    if k==b'IHDR':w,h,_,ct=struct.unpack('>IIBB',b[:10])
    elif k==b'IDAT':idat+=b
    p+=12+n
raw=zlib.decompress(idat)
bpp=4 if ct==6 else 3
st=w*bpp
rows=[];prev=bytearray(st);q=0
for y in range(h):
    f=raw[q];q+=1
    ln=bytearray(raw[q:q+st]);q+=st
    for x in range(st):
        a=ln[x-bpp] if x>=bpp else 0
        b2=prev[x]
        c=prev[x-bpp] if x>=bpp else 0
        if f==1:ln[x]=(ln[x]+a)&255
        elif f==2:ln[x]=(ln[x]+b2)&255
        elif f==3:ln[x]=(ln[x]+(a+b2)//2)&255
        elif f==4:
            pp=a+b2-c;pa=abs(pp-a);pb=abs(pp-b2);pc=abs(pp-c)
            pr=a if (pa<=pb and pa<=pc) else (b2 if pb<=pc else c)
            ln[x]=(ln[x]+pr)&255
    rows.append(bytes(ln));prev=ln
# The bottom fifth: wherever the bar sits, it is in there.
y0=max(0,h-h//5)
gnd=0;gx0=w;gx1=-1;gy0=h;gy1=-1
px0=w;px1=-1;pn=0
for y in range(y0,h):
    r=rows[y]
    for x in range(w):
        o=x*bpp
        cr,cg,cb=r[o],r[o+1],r[o+2]
        if abs(cr-g[0])<=2 and abs(cg-g[1])<=2 and abs(cb-g[2])<=2:
            gnd+=1
            if x<gx0:gx0=x
            if x>gx1:gx1=x
            if y<gy0:gy0=y
            if y>gy1:gy1=y
        # Near-white, which down here means the bar and only the bar: its
        # clock, its labels, its icons. The first version of this counted
        # dark near-neutral pixels instead, on the reasoning that the panel
        # fill is charcoal -- but the wallpaper behind the bar is charcoal
        # too, so it scored a frame with no bar in it exactly the same as a
        # frame with one, and passed while the bar was missing entirely.
        # Checked against three real frames before being trusted: 0 for a
        # desktop whose bar had not come up, 0 for the half-drawn bar this
        # was written to catch, 247 for a complete one.
        elif cr>=235 and cg>=235 and cb>=235:
            pn+=1
            if x<px0:px0=x
            if x>px1:px1=x
print('bar size=%dx%d band=%d-%d ground=%d gbox=%d-%d,%d-%d lit=%d lbox=%d-%d'
      %(w,h,y0,h-1,gnd,gx0,gx1,gy0,gy1,pn,px0,px1))
"""

BAR = (
    b"echo "
    + base64.b64encode(zlib.compress(BAR_PROBE.encode(), 9))
    + b" | python3 -c \"import base64,sys,zlib;"
    b"open('/tmp/bar.py','wb').write("
    b"zlib.decompress(base64.b64decode(sys.stdin.read())))\"; "
)


# Wait until the compositor *answers*, not merely until its socket file exists.
#
# The socket is bound within two seconds of boot; on the live ISO under TCG the
# renderer takes another forty to come up, and the compositor does not read the
# socket while it is building one. A check that starts talking as soon as the
# file appears spends its first minute shouting into a compositor that is busy,
# and every one of those commands times out silently.
#
# That cost a run and a wrong diagnosis: the first `switch` on the ISO came back
# `no answer to 'hold 64'` and looked like a compositor that had crashed. It was
# a compositor that had not finished starting. Expects `$D` to be set.
READY = (
    b"ready() { for i in $(seq 90); do "
    b"runuser -u starx -- env XDG_RUNTIME_DIR=$D starxctl display 2>/dev/null "
    b"| grep -q '^output ' && return 0; sleep 2; done; return 1; }; "
    # Say so when it runs out.
    #
    # Every mode carries on regardless -- the wait is a courtesy, not a
    # precondition -- so a compositor that never came up produces a report in
    # which every field is `?`, and that is the same report as a verb that is
    # broken, a screenshot that never landed, and a window that would not
    # spawn. Three minutes of waiting is a fact worth one line.
    #
    # `$K READY-TIMEOUT`, which is neither `$K OK` nor `$K FAIL`, so `run`
    # reads it as output rather than as a verdict.
    b"ready || echo $K READY-TIMEOUT after 180s; "
)


# Ask for a photograph, and keep asking.
#
# `starxctl screenshot` is a datagram to a compositor that may be in the middle
# of building a renderer, and one that arrives then is answered by nobody. A
# single ask with a fixed wait is a fault this harness has now hit twice, and
# the second time was after the first was fixed -- in eight places, and this
# was the ninth. `bar` asked once, waited forty seconds and reported a missing
# bar, when what was missing was the photograph of it.
#
# So: ask, wait for the PNG to be *complete* -- IEND, not merely non-empty, a
# file that exists is not a file that is finished -- and re-ask every fifteen
# seconds. Errors go to /tmp/shot.err rather than /dev/null, because throwing
# away the only sentence that says why is how the first of those two cost a
# run and a wrong diagnosis.
#
# One copy, so there cannot be a tenth that missed the fix.
SHOT = (
    b'shot() { rm -f $1; runuser -u starx -- env XDG_RUNTIME_DIR=$D '
    b'starxctl "screenshot $1" >/tmp/shot.err 2>&1; '
    b'for i in $(seq 120); do '
    b'tail -c 8 "$1" 2>/dev/null | grep -q IEND && break; '
    b'[ $(( i % 15 )) = 0 ] && runuser -u starx -- env XDG_RUNTIME_DIR=$D '
    b'starxctl "screenshot $1" >>/tmp/shot.err 2>&1; sleep 1; done; }; '
)


PICK = (
    b"echo "
    + base64.b64encode(zlib.compress(PNG_PICK.encode(), 9))
    + b" | python3 -c \"import base64,sys,zlib;"
    b"open('/tmp/pick.py','wb').write("
    b"zlib.decompress(base64.b64decode(sys.stdin.read())))\"; "
)


# What a terminal will take on one line.
#
# A tty in canonical mode holds 4096 bytes and silently drops the rest of a
# longer line: no error, no truncation marker, just a shorter command than the
# one that was sent. Three thousand leaves room for the newline and for a guest
# whose limit is smaller.
SAFE_LINE = 3000

# How much of the packed command goes on one line, and how long to wait before
# sending the next. The queue below is 4096 bytes for *everything* not yet
# read, so this is about not outrunning the shell rather than about one line's
# length: two lines of 900 written back to back overran it.
CHUNK = 900
PACE = 0.6


def offer(stdin, command, started):
    """Type the command at the guest, through a file if it is long.

    Two limits, and the second is the one that is easy to miss.

    A tty in canonical mode holds **4096 bytes**, and that is the whole input
    queue, not a budget per line. So a long command fails twice over: one line
    of 6947 bytes is cut off at 4096, and splitting it into eight lines written
    back to back overruns the same queue while the shell is still working
    through the first. Both drop the remainder silently. The first cost fifteen
    minutes waiting for a marker the surviving fragment could not print; the
    second cost another fifteen, with the split already in place.

    So: shrink it, pace it, and check it.

    * **zlib then base64**, the same pairing the picture payloads here already
      use. These commands are mostly the same forty characters of
      `runuser -u starx -- env XDG_RUNTIME_DIR=$D starxctl` over and over, so
      they compress to about a fifth and usually fit in two lines instead of
      eight. Base64 because the command carries single quotes, double quotes
      *and* literal newlines, and base64 carries none of those.
    * **A pause between lines**, so the shell drains the queue before the next
      one arrives. Under TCG the guest is slow, and this is the only thing
      here that is not a guess: the queue is emptied by a reader we cannot see.
    * **A byte count**, checked in the guest. If anything was lost anyway the
      mode says so in its own failure line, immediately, instead of waiting out
      its timeout looking like a compositor that died.
    """
    if len(command) <= SAFE_LINE:
        stdin.write(b"\n" + command + b"\n")
        stdin.flush()
        return

    packed = base64.b64encode(zlib.compress(command, 9))
    n = str(len(command)).encode()

    stdin.write(b"\n: > /tmp/cmd.b64\n")
    stdin.flush()
    for i in range(0, len(packed), CHUNK):
        stdin.write(b"printf %s " + packed[i:i + CHUNK] + b" >> /tmp/cmd.b64\n")
        stdin.flush()
        time.sleep(PACE)

    # The marker is spoken before the command runs.
    #
    # `run` stops re-offering once it sees `started`, and until now it saw it
    # in the terminal's own echo of the command. A command that arrives packed
    # has no such echo, so without this the harness would decide the guest
    # never took it and type the whole thing again every twenty seconds --
    # eight overlapping copies of a check that photographs a screen, each one
    # truncating the file the last was still writing.
    stdin.write(
        b"python3 -c 'import base64,zlib;open(\"/tmp/cmd.sh\",\"wb\").write("
        b"zlib.decompress(base64.b64decode(open(\"/tmp/cmd.b64\").read())))'"
        b" 2>/dev/null; C=$(wc -c < /tmp/cmd.sh 2>/dev/null); "
        # The failure marker is assembled by the guest, never typed.
        #
        # This line is echoed by the terminal as it is typed, and `run`
        # scans everything that comes back for `failed` -- so a literal
        # "STARX-something FAIL" in the text is read before the command
        # has run, and every mode on this path fails instantly with its
        # own command as the evidence. Which is what happened: `centre`
        # reported "the command did not arrive whole: $C of 3237 bytes"
        # with the `$C` still unexpanded, because what was being read was
        # the typing. Third time this trap has been walked into here.
        b"M=" + started + b"; "
        b'[ "$C" = "' + n + b'" ] '
        b"&& { echo $M; . /tmp/cmd.sh; } "
        b"|| echo $M FAIL the command did not arrive whole: "
        b"$C of " + n + b" bytes\n"
    )
    stdin.flush()


def line_with(seen, marker):
    """The whole line `marker` landed on: the words after it say what was found.

    Reporting the marker alone throws away the only part worth reading — a
    check that says FAIL is not much use without the sink count next to it.
    """
    tail = seen.split(marker, 1)[1].split(b"\n", 1)[0]
    return (marker + tail).decode(errors="replace").strip()


def run(cmd, command=None, started=b"", finished=b"", failed=b"", timeout=1200):
    # A mode cannot be more patient inside than its own timeout allows.
    #
    # These numbers were chosen when a mode slept at the machine for a fixed
    # count. They were not revisited when the waiting got honest: `READY` gives
    # the compositor up to 180s to answer, and each screenshot helper waits up
    # to 120s and re-asks along the way. `switch` then spent 601 seconds of a
    # 600-second budget and was killed between its second and third
    # photograph, printing neither OK nor FAIL -- which on this harness reads
    # exactly like a compositor that died, and was diagnosed as one.
    #
    # So the floor is computed from the command instead of remembered per
    # mode. The next patient thing added inside cannot silently overrun it.
    if command:
        floor = 300                                    # boot, under TCG
        if READY in command:
            floor += 180                               # `ready`: 90 x 2s
        # Each photograph is a 120-second wait plus a full-screen PNG that
        # the guest then decodes in Python, which under TCG is not free.
        floor += 220 * command.count(b"shot /tmp/")
        timeout = max(timeout, floor)

    # Say which machine this is about, before anything else is printed.
    #
    # Half these modes boot the ISO that was just built and half boot the disk
    # some earlier `install` left behind, and the two are indistinguishable in
    # the output: a mode reading a months-old installed system reports
    # cheerfully on a machine nobody asked about. That has cost this project
    # two investigations, and then cost it a third -- a re-check written the
    # day after the second one put `apps` ahead of `install` and got back
    # `still-here=epiphany kernels=2 running=6.8.0-138-generic`, a perfect
    # description of the image from before the fix being tested.
    #
    # Knowing which modes are which is not a thing to remember. It is in the
    # command line: `-cdrom` and `-boot d` mean the ISO, and their absence
    # means whatever is on the disk. So it gets printed, with the timestamp of
    # the thing being booted, and a stale result announces itself.
    if "-cdrom" in cmd:
        i = cmd.index("-cdrom")
        target, path = "the ISO", cmd[i + 1] if i + 1 < len(cmd) else ISO
    else:
        target, path = "the installed disk", DISK
    try:
        when = time.strftime("%Y-%m-%d %H:%M",
                             time.localtime(os.path.getmtime(path)))
    except OSError:
        when = "missing"
    print("  booting %s (%s, %s)" % (target, os.path.basename(path), when))

    # And say so when the disk is older than the image beside it.
    #
    # The line above has been here for a day and was not enough. A `switch` run
    # printed `booting the installed disk (testdisk.img, 2026-09-09 18:09)`
    # against an ISO built at 18:14, and the five-minute gap went unread -- so
    # a check for a feature that was not on the disk reported the feature
    # missing, which is exactly what it saw and exactly the wrong conclusion.
    #
    # A timestamp is a fact you have to compare. This does the comparing.
    if "-cdrom" not in cmd:
        try:
            behind = os.path.getmtime(ISO) - os.path.getmtime(DISK)
        except OSError:
            behind = 0
        if behind > 60:
            print("  !! the disk is %d minutes older than %s."
                  % (behind // 60, os.path.basename(ISO)))
            print("  !! anything built since then is not on it -- run "
                  "`install` first, or this mode is testing the previous build.")

    log = open(LOG, "wb")
    p = subprocess.Popen(
        cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT, bufsize=0,
    )
    os.set_blocking(p.stdout.fileno(), False)

    def stop():
        """Kill the VM and wait until it is actually gone.

        QEMU holds a write lock on the disk image for as long as it exists,
        and kill() only asks. Returning before it has been reaped means the
        next mode opens the same image a few milliseconds later and dies with
        "Failed to get write lock" -- a failure that reads like a broken guest
        and is nothing of the sort.
        """
        p.kill()
        p.wait()
        log.close()

    seen = b""
    started_at = time.time()
    deadline = started_at + timeout
    next_try = started_at + 25   # let it finish booting first
    tries = 0

    # The shell's prompt, and the reason to wait for it.
    #
    # Typing at a guest that has not reached a shell yet does not fail, it
    # disappears: the characters sit in the tty buffer and whatever runs
    # before the shell -- login, in this image -- consumes them. The console
    # still echoes them, and the echo is what `started` matches, so the
    # harness concluded the command had landed, stopped re-offering it, and
    # waited out its whole timeout for a verdict that was never going to come.
    # Both checks that failed that way had passed twenty minutes earlier on a
    # quieter machine; the only thing that changed was how long the boot took.
    PROMPT = b"starx:~#"

    while time.time() < deadline:
        exited = p.poll() is not None
        chunk = p.stdout.read(65536)
        if chunk:
            log.write(chunk)
            log.flush()
            seen += chunk
            if finished and finished in seen:
                print("  saw:", line_with(seen, finished), flush=True)
                stop()
                return True
            # A check that has answered "no" is not going to change its mind,
            # and waiting out the timeout for it hides which half failed
            # behind a bare FAILED several minutes later.
            if failed and failed in seen:
                print("  failed:", line_with(seen, failed), flush=True)
                stop()
                return False
        elif exited:
            # Nothing left to read and the process is gone: say why,
            # rather than reporting a bare failure with an empty log.
            #
            # The code is the whole message. A VM that answered the
            # question and powered off, one that QEMU refused to start,
            # and one the kernel killed for memory all look identical
            # without it -- the audio check has been failing this way
            # with a full boot in its log and no reason anywhere.
            code = p.returncode
            how = f"signal {-code}" if code < 0 else f"exit {code}"
            print(f"  the VM is gone ({how})", flush=True)
            break
        else:
            time.sleep(0.2)

        if command and started not in seen and time.time() >= next_try:
            # ...but not before there is something to type at. The fallback
            # keeps a guest whose prompt never appears from being ignored
            # entirely, which is the case the old unconditional offer was
            # written for.
            if PROMPT not in seen and time.time() < started_at + 90:
                continue
            if tries >= 8:
                print("  it never took the command; giving up", flush=True)
                break
            if tries == 0 and len(command) > SAFE_LINE:
                # Worth one line in the log. The failure this path exists for
                # was invisible from the outside, and a note saying the
                # command was too long to type is the first thing anybody
                # would want to see if it ever comes back in another form.
                print("  the command is %d bytes: sending it through a file"
                      % len(command), flush=True)
            offer(p.stdin, command, started)
            tries += 1
            print(f"  offered the command ({tries})", flush=True)
            next_try = time.time() + 20

    stop()
    return False


qemu = [
    "qemu-system-x86_64",
    "-m", "4G", "-smp", "4",
    "-nographic",
    # Named so the monitor can be told which console to photograph: a VM with
    # a serial line has more than one, and screendump with no -d takes the
    # active one, which is the 80x25 text console. The picture mode spent a
    # run photographing that.
    "-device", "virtio-gpu-pci,id=gpu0",
    "-drive", f"file={DISK},format=raw,if=virtio",
]
# Hardware virtualisation if this machine will give it to us, and **say so
# when it will not**.
#
# Without KVM, QEMU emulates the CPU instruction by instruction. That is not a
# little slower, it is one to two orders of magnitude slower, and it changes
# what the checks are measuring: the model answered 48 tokens in 32.4 seconds
# inside a guest that does 164 tokens a second on the host, and modes with a
# socket timeout fail on a busy machine for reasons that have nothing to do
# with the code under test.
#
# All of that was silent. `/dev/kvm` existed, so the path looked available;
# what was missing was permission to open it, which `os.access` checks and
# nothing reported. A fallback nobody is told about is a measurement everybody
# misreads -- for months, in this case.
KVM = os.path.exists("/dev/kvm") and os.access("/dev/kvm", os.W_OK)
if KVM:
    qemu += ["-enable-kvm", "-cpu", "host"]
else:
    why = "no /dev/kvm" if not os.path.exists("/dev/kvm") \
        else "/dev/kvm is not writable by this user (not in the kvm group?)"
    print("  NOTE: %s — the guest runs under TCG emulation, which is roughly"
          % why)
    print("        a hundred times slower. Timings mean nothing and timing-")
    print("        sensitive modes may fail for that reason alone.")

# The disk is attached in every mode, so it has to exist in every mode. Without
# it QEMU exits before printing anything and the run fails with an empty log.
if not os.path.exists(DISK):
    subprocess.run(["truncate", "-s", "16G", DISK], check=True)

# Every mode but those two boots whatever is on the disk, and a disk nothing has
# been installed to is not a failing test — it is a missing step, worth saying
# in a second rather than after a seven-minute timeout on a VM that had nothing
# to boot. The MBR is the tell: the installer writes GRUB there, truncate
# leaves it zero.
if MODE not in ("live", "install", "picture", "logs"):
    with open(DISK, "rb") as f:
        if not any(f.read(512)):
            print(f"nothing is installed on {DISK} — run the install mode first")
            print("RESULT: FAILED")
            sys.exit(1)

# Every check below prints one line: a marker, then OK or FAIL, then the
# numbers behind the verdict.
#
# The verdict is assembled by the shell instead of being written out here
# because the console echoes back what is sent to it — a command containing the
# literal "STARX-AUDIO OK" would match the moment it was typed, before anything
# had run. The marker itself is bound to K= at the very start of the line for
# the same reason in reverse: `started` has to match the echo, and readline
# wraps a long command at the terminal width, which can split a word in the
# middle. Nothing wraps in the first three columns.
#
# runuser, not sudo, for anything that has to happen as the desktop user: sudo
# is a package like any other and may not be installed, and whether it works is
# precisely what the `user` mode is there to find out.

# The desktop runs under its own dbus-run-session, which names the bus at
# random, so the address cannot be written down here — it has to be read back
# out of a process that is already in the session.
#
# pgrep's own errors are silenced because the case that produces them — no such
# account — is the one whose verdict line has to stay readable.
SESSION_BUS = (
    # The compositor specifically, not the first process owned by starx that
    # happens to have the variable set: logind also opens a user bus at
    # /run/user/1000/bus, and the notification service is not on that one -- it
    # is on the private bus dbus-run-session made for the desktop.
    #
    # Matched on /proc/<pid>/exe rather than on the command line, because
    # ExecStart is "dbus-run-session -- starx-compositor": pgrep -f finds the
    # wrapper too, and the wrapper is the one process in the tree whose
    # environment does *not* have the private bus in it — it still carries the
    # /run/user/1000 one it inherited from PAM. head -1 took that one every
    # time, so this check has been putting its question to the wrong bus. The
    # trailing * on the pattern is for a binary replaced under a running
    # process, which readlink reports as "/usr/bin/starx-compositor (deleted)".
    b"A=; for q in $(pgrep -f starx-compositor 2>/dev/null); do "
    b'case "$(readlink /proc/$q/exe 2>/dev/null)" in */starx-compositor*) '
    b"A=$(tr '\\0' '\\n' < /proc/$q/environ 2>/dev/null "
    b"| grep -m1 ^DBUS_SESSION_BUS_ADDRESS= | cut -d= -f2-); "
    b'[ -n "$A" ] && break;; esac; done; '
)

# The five launchers the shell puts in its bar, plus the installer it offers in
# the menu. By name rather than by package, because what decides whether a user
# can start one is not dpkg: it is a .desktop file in a directory the shell
# scans, next to a binary of that name on PATH.
# starx-install is not here: these are checked against the installed system,
# and an installed system deliberately has no installer entry. Whether it is
# really gone is checked separately below -- an entry that quietly came back
# would otherwise never be noticed.
# firefox and not epiphany. Epiphany was the browser until Firefox replaced
# it, and this line is why nobody noticed it was still on the image: the check
# asserted its presence, so 255 MB of it and two WebKit engines kept passing.
# A list of what should be there is also a list of what must be taken away.
EXPECTED_APPS = b"foot pcmanfm mousepad galculator firefox"

def read_ppm(path):
    """The framebuffer as (width, height, RGB bytes), or None if it is not one.

    Written out by hand rather than with a library: nothing that can read an
    image is installed in this environment, and a P6 header is four numbers.
    """
    d = open(path, "rb").read()
    if not d.startswith(b"P6"):
        return None
    i, vals = 2, []
    while len(vals) < 3:
        while i < len(d) and d[i:i + 1].isspace():
            i += 1
        if d[i:i + 1] == b"#":
            while i < len(d) and d[i:i + 1] != b"\n":
                i += 1
            continue
        j = i
        while j < len(d) and not d[j:j + 1].isspace():
            j += 1
        vals.append(int(d[i:j]))
        i = j
    w, h, _ = vals
    return w, h, d[i + 1:i + 1 + w * h * 3]


def write_png(path, w, h, rgb):
    """A PNG of that framebuffer, so the frame can actually be looked at."""
    raw = b"".join(b"\x00" + rgb[y * w * 3:(y + 1) * w * 3] for y in range(h))

    def chunk(tag, data):
        body = tag + data
        return (struct.pack(">I", len(data)) + body
                + struct.pack(">I", zlib.crc32(body) & 0xFFFFFFFF))

    with open(path, "wb") as f:
        f.write(b"\x89PNG\r\n\x1a\n")
        f.write(chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)))
        f.write(chunk(b"IDAT", zlib.compress(raw, 6)))
        f.write(chunk(b"IEND", b""))


def monitor(path, command, arguments=None):
    """One command to QEMU's monitor, on a fresh connection, over QMP.

    QMP rather than the human monitor because the human one in QEMU 8.2 has
    no way to say which console to photograph -- its screendump takes a
    filename and nothing else, and a VM with a serial line has a text
    console sitting in front of the GPU. QMP's screendump has taken a
    device since 4.0.

    A fresh connection each time because the socket takes a single client
    and a half-read greeting left in the buffer makes the next reply
    unreadable; reconnecting costs a millisecond and cannot desynchronise.
    """
    end = bytes([10])
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(15)
    try:
        s.connect(path)
        f = s.makefile("rwb")
        f.readline()                                  # the greeting
        f.write(b'{"execute":"qmp_capabilities"}' + end)
        f.flush()
        f.readline()                                  # its answer
        req = {"execute": command}
        if arguments:
            req["arguments"] = arguments
        f.write(json.dumps(req).encode() + end)
        f.flush()
        # Events arrive unasked and interleave with replies; the reply is
        # the first line that is not one.
        while True:
            line = f.readline()
            if not line:
                return b"no answer"
            if b'"event"' not in line:
                return line.strip()
    except OSError as e:
        return str(e).encode()
    finally:
        s.close()

def bands(w, h, rgb):
    """Where the picture stops being wallpaper, as a row-by-row description.

    The bar is a horizontal strip, so a row's spread of colour says whether
    anything is drawn on it: a wallpaper row is a smooth gradient with a
    handful of values, a row of bar is not. Reported as the top and bottom
    edges of every run of busy rows, which is enough to say "there is a bar
    132 pixels tall at y=620" without looking, and enough to say "there is
    nothing there at all" -- the answer this mode exists for.
    """
    busy = []
    for y in range(h):
        row = rgb[y * w * 3:(y + 1) * w * 3]
        # Sampled every 8th pixel: a strip of bar differs from wallpaper in
        # far more than one pixel in eight, and reading every pixel of every
        # row of six frames is slow enough to matter here.
        seen = {row[x * 3:x * 3 + 3] for x in range(0, w, 8)}
        busy.append(len(seen) > 24)
    runs, start = [], None
    for y, b in enumerate(busy + [False]):
        if b and start is None:
            start = y
        elif not b and start is not None:
            if y - start >= 8:
                runs.append((start, y - 1))
            start = None
    return runs


def bar_row(w, h, rgb, y):
    """Where the bar is on row `y`, and how solid it is: (first, last, count).

    The bar is a wide block of one flat colour on a wallpaper that is a
    gradient, so the most common colour on a row crossing it is the bar's own
    background. Its first and last column give the bar's width and centring;
    how many pixels carry it says whether the panel is actually filled in.

    That last number is the one that matters. A frame where the bar is drawn
    but its background is missing over half its width looks obviously wrong to
    a person and identical to a good frame in any row-level summary -- the
    same rows are busy either way.
    """
    row = rgb[y * w * 3:(y + 1) * w * 3]
    counts = {}
    for x in range(w):
        px = row[x * 3:x * 3 + 3]
        counts[px] = counts.get(px, 0) + 1
    best = max(counts, key=counts.get)
    xs = [x for x in range(w) if row[x * 3:x * 3 + 3] == best]
    return xs[0], xs[-1], len(xs)


def holes(w, h, rgb):
    """Pixels showing the compositor's clear colour, and where they are.

    GROUND is what the compositor paints a damaged region with before drawing
    the elements that cover it. The wallpaper covers the whole output, so once
    the desktop is up not one pixel of it should ever reach the screen: every
    one that does is a rectangle that was cleared and then not drawn into.

    That makes it the one thing here that cannot be argued with. A frame that
    looks wrong is a matter of opinion until you can count the pixels that
    have no business existing.
    """
    want = (4, 18, 15)
    xs, ys, n = [], [], 0
    for y in range(h):
        row = rgb[y * w * 3:(y + 1) * w * 3]
        for x in range(w):
            p = row[x * 3:x * 3 + 3]
            if (abs(p[0] - want[0]) <= 2 and abs(p[1] - want[1]) <= 2
                    and abs(p[2] - want[2]) <= 2):
                xs.append(x)
                ys.append(y)
                n += 1
    if not n:
        return 0, ""
    return n, f"x {min(xs)}-{max(xs)} y {min(ys)}-{max(ys)}"


def lock_check():
    """Lock the screen, fail a password, pass one, and watch the pixels.

    Driven by hand rather than through `run` because it has to interleave
    commands on the serial line with photographs taken from outside the guest,
    and `run` offers one command and waits for one verdict.

    **Photographed from the host, not with the screenshot verb.** The verb is
    refused while locked -- a lock screen a datagram can photograph is a lock
    screen that leaks whatever it covers -- so the picture has to come from
    somewhere the guest does not control. That is the better instrument here
    anyway: QMP screendump reads the actual scanout, and the compositor's own
    screenshot goes through a second render path that has disagreed with the
    scanout before.

    The password is set here rather than at install time so that the check owns
    it and nothing else on the image has to know it.
    """
    mon = "/tmp/starx-mon-%d" % os.getpid()
    cmd = [a for a in qemu if a != "-nographic"] + [
        "-display", "none", "-serial", "stdio",
        "-qmp", "unix:%s,server=on,wait=off" % mon,
        "-cdrom", ISO, "-boot", "d",
    ]
    log = open(LOG, "wb")
    p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         stderr=subprocess.STDOUT, bufsize=0)
    os.set_blocking(p.stdout.fileno(), False)

    seen = bytearray()

    def pump(seconds):
        end = time.time() + seconds
        while time.time() < end:
            chunk = p.stdout.read(65536)
            if chunk:
                log.write(chunk)
                log.flush()
                seen.extend(chunk)
            elif p.poll() is not None:
                return False
            else:
                time.sleep(0.2)
        return True

    def wait_for(needle, timeout):
        """Read until `needle` shows up. True if it did."""
        end = time.time() + timeout
        while time.time() < end:
            if needle in seen:
                return True
            chunk = p.stdout.read(65536)
            if chunk:
                log.write(chunk)
                log.flush()
                seen.extend(chunk)
            elif p.poll() is not None:
                return False
            else:
                time.sleep(0.2)
        return needle in seen

    def say(command, mark, timeout=90):
        """Run a command and wait for its end marker.

        Every command carries its own marker rather than the harness matching
        on a prompt: the prompt appears in the echo of the command as well as
        after it, so matching on it reads the line that has not run yet.

        The marker is split by a pair of empty quotes on the way out -- `echo
        M""ARK-PROV` prints `MARK-PROV` and echoes as something that is not it.
        Without that the marker matches its own echo, which happens *before*
        the command has run: the first version of this check read the echoed
        command line as the answer and reported the compositor was running as a
        user called `$(stat`. `run` above carries the same warning about
        `started` for the same reason.
        """
        del seen[:]
        hidden = mark[:1] + b'""' + mark[1:]
        p.stdin.write(b"\n" + command + b"; echo " + hidden + b"\n")
        p.stdin.flush()
        if not wait_for(mark, timeout):
            return None
        return bytes(seen)

    def field(text, key):
        """Pull `key=value` out of what a command printed.

        The *last* one, and the rest of the line rather than one word. Both
        halves were wrong first time round, and both were wrong silently.

        The console echoes a command before running it, so a command that
        computes `who=$(stat -c %U ...)` appears in the transcript twice: once
        unexpanded in the echo, and once as the answer. Taking the first match
        read the echo and reported the compositor running as a user called
        `$(stat`. Taking the last one reads the answer.

        And a value can have spaces in it -- `err locked` is two words -- so
        splitting on whitespace truncated every answer to its first word.
        For that one the truncation is `err`: still wrong, still plausible.
        """
        if not text:
            return "?"
        found = "?"
        for line in text.decode("utf-8", "replace").splitlines():
            at = line.rfind(key + "=")
            if at >= 0:
                found = line[at + len(key) + 1:].strip()
        return found

    def shot(tag):
        """The scanout, as (w, h, rgb), with the guest stopped for the copy.

        Each frame is also written out as a PNG beside the log. This check is
        entirely about what is on the screen, and a number saying four samples
        out of forty moved is not something anybody can act on -- the picture
        is. The first real fault it caught was found by looking, after the
        arithmetic said the answer should have been thirty.
        """
        ppm = "/tmp/starx-lock-%d.ppm" % os.getpid()
        if os.path.exists(ppm):
            os.remove(ppm)
        monitor(mon, "stop")
        monitor(mon, "screendump", {"filename": ppm, "device": "gpu0"})
        monitor(mon, "cont")
        img = read_ppm(ppm) if os.path.exists(ppm) else None
        if img:
            out = "%s-%s.png" % (os.path.splitext(LOG)[0], tag)
            write_png(out, *img)
            print("  wrote", out, flush=True)
        return img

    def grid(img):
        """A spread of samples, as one brightness per point.

        A grid rather than named points: the lock screen replaces the entire
        output, so what is being asked is "did everything change", and that is
        a question about coverage rather than about any one pixel.

        The exact centre is left out. The pointer is drawn on top of
        everything, so that sample reads the same whatever is behind it.
        """
        w, h, rgb = img
        out = []
        for fx in (10, 25, 40, 60, 75, 90):
            for fy in (12, 32, 68, 90):
                x, y = w * fx // 100, h * fy // 100
                i = (y * w + x) * 3
                out.append(rgb[i] + rgb[i + 1] + rgb[i + 2] if i + 2 < len(rgb) else -1)
        return out

    def moved(a, b):
        return sum(1 for x, y in zip(a, b) if abs(x - y) > 12)

    def content(img):
        """How much is drawn across the middle of the screen.

        "The desktop is gone" and "the screen is blank" are the same
        twenty-four samples. A compositor that locked and then drew nothing --
        which is what a lock surface that never arrives produces, and is the
        deliberately safe direction of the early return in `build_elements` --
        would pass the coverage test perfectly while showing a black rectangle
        with no way to type into it. It did, once, and scored 24 out of 24.

        Reported as the range across a line through the password field, not as
        a count of samples that differ from one endpoint. The first version did
        the latter, at forty samples across six hundred pixels, and scored 4/40
        on a lock screen that was drawn correctly: the field's interior sits
        within ten units of the background, and its two-pixel border was
        stepped over by a thirteen-pixel stride. Every pixel is read now, and
        the answer is a range, so a bright border two pixels wide counts for as
        much as it should.
        """
        w, h, rgb = img
        y = int(h * 0.44) + 69
        # Two segments, with the middle tenth left out. The pointer starts at
        # the centre of the screen, is pure white, and is drawn above the lock
        # screen deliberately -- so a line straight through it ranges 0 to 765
        # whatever else is on the screen, including nothing. Measured: with the
        # pointer in, a drawn lock screen and a blank one both score 765.
        # With it out, blank scores 0, the desktop's wallpaper on that line
        # scores 7, and a drawn lock screen scores 274.
        xs = list(range(int(w * 0.30), int(w * 0.45)))
        xs += list(range(int(w * 0.55), int(w * 0.70)))
        lo, hi = None, None
        for x in xs:
            i = (y * w + x) * 3
            if i + 2 >= len(rgb):
                continue
            v = rgb[i] + rgb[i + 1] + rgb[i + 2]
            lo = v if lo is None else min(lo, v)
            hi = v if hi is None else max(hi, v)
        return 0 if lo is None else hi - lo

    verdict = False
    notes = []
    try:
        if not wait_for(b"The desktop runs on tty1", 600):
            print("  the desktop never came up", flush=True)
            return False
        if not wait_for(b"starx:~#", 120):
            print("  no shell on the serial line", flush=True)
            return False
        pump(20)

        # Provenance first. A result attributed to a binary that is not on the
        # machine has cost this project two investigations, so the check says
        # which one it tested before it says anything else.
        out = say(
            # `pgrep -x starx-compositor` finds nothing: the name is sixteen
            # characters and pgrep matches a fifteen-character comm. So the pid
            # comes from walking /proc and reading each exe link, which is what
            # the other checks here do, for the same reason.
            b"date -r /usr/bin/starx-compositor +%Y-%m-%dT%H:%M | "
            b"sed 's/^/built=/'; "
            b"for d in /proc/[0-9]*; do "
            b"readlink $d/exe 2>/dev/null | grep -q starx-compositor && "
            b"{ P=${d#/proc/}; break; }; done; "
            b"echo who=$(stat -c %U /proc/${P:-1}); "
            b"echo pid=${P:-none}; "
            b"[ -f /etc/pam.d/starx ] && echo pamd=yes || echo pamd=no",
            b"MARK-PROV",
        )
        built = field(out, "built")
        who = field(out, "who")
        pamd = field(out, "pamd")
        notes.append("built=%s user=%s pamd=%s" % (built, who, pamd))
        print("  compositor built %s, running as %s, pam.d/starx %s"
              % (built, who, pamd), flush=True)
        if pamd != "yes":
            print("  no /etc/pam.d/starx: PAM will refuse the service",
                  flush=True)
            return False

        # The password this check will type. Set here so nothing else on the
        # image has to know it, and set for whoever the compositor runs as --
        # that is the account PAM will be asked about.
        pw = "starxlock1234"
        if who in ("?", ""):
            print("  could not tell which user the compositor runs as",
                  flush=True)
            return False

        at = (b"D=$(dirname $(ls /run/starx/*-ctl /run/user/*/*-ctl "
              b"2>/dev/null | head -1)); "
              b"runuser -u " + who.encode() + b" -- env XDG_RUNTIME_DIR=$D ")

        # Nobody has a password yet -- this is the live image -- and a lock
        # screen with no password behind it is one that never opens again.
        # Refusing is the right answer, and checking it here is the only place
        # the refusal is reachable: three lines further down there is a
        # password and it can never be taken away again.
        out = say(at + b"starxctl lock | sed 's/^/nopw=/'", b"MARK-NOPW")
        nopw = field(out, "nopw")
        notes.append("without-password=%s" % nopw)
        if nopw != "err no password":
            print("  it would lock an account with no password (%r)" % nopw,
                  flush=True)
            return False

        out = say(
            ("echo '%s:%s' | chpasswd; echo set=$?" % (who, pw)).encode(),
            b"MARK-PW",
        )
        if field(out, "set") != "0":
            print("  chpasswd would not set the password", flush=True)
            return False

        before = shot("desktop")
        if not before:
            print("  no picture off the guest before locking", flush=True)
            return False
        w, h, _ = before
        notes.append("screen=%dx%d" % (w, h))

        # Ask until it stops refusing. The compositor watches /etc/shadow and
        # re-asks PAM when it moves, so there is a couple of seconds between
        # `chpasswd` returning and the answer changing -- and sleeping through
        # it would leave the check passing for a reason nobody had measured.
        #
        # What it stops saying is the assertion, not what it starts saying.
        # The request that works is the one that puts the lock screen up, and
        # the compositor is busy enough in that moment -- relayout, focus, a
        # full redraw -- that `starxctl` sometimes gives up waiting and prints
        # no reply at all. That is a lost reply, not a refusal: the lock is
        # already going up. `locked` below is the real answer and it is asked
        # of the compositor rather than inferred from a datagram.
        asked = "?"
        for _ in range(20):
            out = say(at + b"starxctl lock | sed 's/^/ask=/'", b"MARK-LOCK")
            asked = field(out, "ask")
            if asked != "err no password":
                break
            pump(1)
        notes.append("with-password=%s" % (asked or "(no reply)"))
        if asked == "err no password":
            print("  it never noticed the password (%r)" % asked, flush=True)
            return False

        state = "?"
        for _ in range(20):
            out = say(at + b"starxctl locked | sed 's/^/state=/'", b"MARK-Q")
            state = field(out, "state")
            if state == "yes":
                break
            pump(1)
        if state != "yes":
            print("  it would not lock (locked said %r)" % state, flush=True)
            return False
        pump(3)

        after = shot("locked")
        if not after:
            print("  no picture off the guest while locked", flush=True)
            return False
        gone = moved(grid(before), grid(after))
        drawn = content(after)
        notes.append("covered=%d/24 spread=%d" % (gone, drawn))

        # The socket must not be a way round it.
        out = say(at + b"starxctl spawn | sed 's/^/spawn=/'", b"MARK-SPAWN")
        refused = field(out, "spawn")
        out = say(at + b"starxctl \"screenshot /tmp/x.png\" | sed 's/^/shot=/'",
                  b"MARK-SHOT")
        shot_refused = field(out, "shot")
        notes.append("spawn=%s screenshot=%s" % (refused, shot_refused))

        # A wrong password leaves it locked.
        #
        # The reply is captured, not thrown away. `unlock` is accepted for
        # checking rather than answered, so "ok" here means only that -- but
        # "err no shell" and "err busy" are the two ways the attempt never
        # happens, and both would look from outside exactly like a password
        # that was refused.
        out = say(at + b"starxctl \"unlock notthepassword\" | sed 's/^/bad=/'",
                  b"MARK-BAD")
        bad_reply = field(out, "bad")
        pump(8)
        out = say(at + b"starxctl locked | sed 's/^/state=/'", b"MARK-Q2")
        still = field(out, "state")
        notes.append("after-wrong=%s" % still)

        # And the right one opens it. Polled, because a wrong attempt has
        # already made the next one wait.
        out = say(
            at + (' starxctl "unlock %s" | sed %s' % (pw, "'s/^/good=/'")).encode(),
            b"MARK-GOOD",
        )
        good_reply = field(out, "good")
        notes.append("said[wrong=%s right=%s]" % (bad_reply, good_reply))
        opened = "?"
        for _ in range(30):
            pump(2)
            out = say(at + b"starxctl locked | sed 's/^/state=/'", b"MARK-Q3")
            opened = field(out, "state")
            if opened == "no":
                break
        notes.append("after-right=%s" % opened)

        pump(4)
        back = shot("unlocked")
        returned = moved(grid(before), grid(back)) if back else 99
        notes.append("back-differs=%d/24" % returned)

        # Whatever PAM had to say, in its own words.
        #
        # This is the line that tells three failures apart, and from outside
        # the guest they are identical: a password PAM refused, a PAM that
        # could not run here at all, and an answer that was correct but never
        # reached the shell. The first run of this check reported "still
        # locked" for the third of those and gave no way to know it.
        out = say(b"echo pam=none; journalctl -b --no-pager 2>/dev/null | "
                  b"grep 'unlock attempt' | tail -1 | "
                  b"sed 's/.*unlock attempt: /pam=/'", b"MARK-LOG")
        pam = field(out, "pam")
        notes.append("pam[%s]" % pam)

        # And the shell's side of the same handoff. The compositor saying
        # `verdict=ok` and the screen staying locked is one fault; the shell
        # never hearing it is another; the shell hearing it and the lock not
        # coming down is a third. Without both lines only the symptom is
        # visible, and the symptom is the same for all three.
        out = say(b"echo heard=none; journalctl -b --no-pager 2>/dev/null | "
                  b"grep 'unlock verdict' | tail -1 | "
                  b"sed 's/.*unlock verdict: /heard=/'", b"MARK-LOG2")
        notes.append("shell-heard=%s" % field(out, "heard"))
        if out and b"PAM cannot authenticate" in out:
            print("  PAM could not run at all on this image", flush=True)

        # Sixty for the spread, measured rather than picked: a blank screen
        # scores 0, the wallpaper along that line scores 7, and a drawn lock
        # screen scores 274 -- the field's accent border against the
        # background. Sixty sits in the middle of that gap rather than just
        # under the passing score, where an ordinary bad day would trip it.
        #
        # Eighteen of twenty-four covered, and the number has a gap either
        # side of it: the lock screen is a flat dark field where the desktop
        # had a wallpaper, a bar and windows, so nearly every sample moves.
        # The four that do not are where the wallpaper is already close to the
        # lock screen's own background.
        verdict = (
            gone >= 18
            and drawn >= 60
            and refused == "err locked"
            and shot_refused == "err locked"
            and still == "yes"
            and opened == "no"
            and returned <= 6
        )
    finally:
        p.kill()
        p.wait()
        log.close()
        if os.path.exists(mon):
            os.remove(mon)

    print("  " + " ".join(notes), flush=True)
    return verdict


def picture(shots=(10, 25, 45, 75, 120, 180)):
    """Frames off the guest's own screen, at intervals, as PNGs.

    Every other mode reads text over the serial line, and text cannot answer
    the one question worth asking about a bar: whether it is on the screen. A
    bar whose process is running, a bar that painted once and stopped, and a
    bar that was never painted at all are the same three characters over the
    serial line and three different pictures here.

    The ISO rather than the disk, because the ISO is what gets booted in a
    hypervisor window, and the point is to see what that shows.
    """
    mon = f"/tmp/starx-mon-{os.getpid()}"
    stem = os.path.splitext(LOG)[0]
    # -nographic is -display none plus -serial mon:stdio, and the monitor half
    # of that is the half needed here. Spelled out so the monitor can be put
    # on its own socket instead.
    cmd = [a for a in qemu if a != "-nographic"] + [
        "-display", "none", "-serial", "stdio",
        "-qmp", f"unix:{mon},server=on,wait=off",
        "-cdrom", ISO, "-boot", "d",
    ]
    log = open(LOG, "wb")
    p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         stderr=subprocess.STDOUT, bufsize=0)
    os.set_blocking(p.stdout.fileno(), False)

    seen, up = b"", None
    taken = 0
    deadline = time.time() + 900
    try:
        while time.time() < deadline:
            chunk = p.stdout.read(65536)
            if chunk:
                log.write(chunk)
                log.flush()
                seen += chunk
                if up is None and b"The desktop runs on tty1" in seen:
                    up = time.time()
                    print("  desktop up", flush=True)
            elif p.poll() is not None:
                print("  the VM exited before the desktop came up", flush=True)
                break
            else:
                time.sleep(0.2)

            if up is None or taken >= len(shots):
                continue
            if time.time() - up < shots[taken]:
                continue

            at = shots[taken]
            taken += 1
            ppm = f"/tmp/starx-shot-{os.getpid()}-{at}.ppm"
            # Stopped for the duration of the capture.
            #
            # screendump copies the scanout with nothing synchronising it
            # against the guest's own drawing, so a frame caught while the
            # desktop was mid-update comes back part new and part old -- which
            # looks exactly like a rendering bug and is not one. About one
            # frame in fifteen came back like that. With the VM stopped there
            # is nothing to race: whatever the picture shows is what was
            # actually on the screen.
            monitor(mon, "stop")
            said = monitor(mon, "screendump",
                       {"filename": ppm, "device": "gpu0"})
            monitor(mon, "cont")
            img = read_ppm(ppm) if os.path.exists(ppm) else None
            if not img:
                # The monitor's own words: "unknown device" and "the guest has
                # not scanned out yet" are different problems and an empty
                # frame reports neither.
                why = " ".join(said.decode(errors="replace").split())
                print(f"  +{at}s no frame — {why[-120:]}", flush=True)
                continue
            w, h, rgb = img
            out = f"{stem}-{at}s.png"
            write_png(out, w, h, rgb)
            os.unlink(ppm)
            runs = bands(w, h, rgb)
            where = " ".join(f"{a}-{b}" for a, b in runs) or "nothing drawn"
            # A row a third of the way up the bar, clear of the icons' own
            # colours along the middle.
            a, b, n = bar_row(w, h, rgb, h - 18)
            gap, at_xy = holes(w, h, rgb)
            note = f" HOLES {gap}px {at_xy}" if gap else ""
            print(f"  +{at}s {w}x{h} bar {a}-{b} solid={n}{note}", flush=True)

            # Every frame asked for is in hand. Without this the loop
            # idles to the 900s deadline, and a run that had answered
            # everything three minutes in gets killed at fifteen.
            if taken >= len(shots):
                break

        # What was photographed, so a verdict is never about a binary nobody
        # can identify afterwards.
        # A VM that has already exited cannot say what it was running,
        # and the write that asks is the one that raises.
        try:
            p.stdin.write(
                b"\nK=STARX-PICTURE; echo $K $(pgrep -u starx -x starx-shell | wc -l) "
                b"$(md5sum /usr/bin/starx-shell | cut -c1-8) "
                b"$(journalctl -u starx --no-pager 2>/dev/null "
                b"| grep -ci 'shell exited')\n")
            p.stdin.flush()
        except (BrokenPipeError, OSError):
            print("  the VM was gone before it could name what it ran",
                  flush=True)
        end = time.time() + 20
        while time.time() < end and b"\nSTARX-PICTURE " not in seen:
            chunk = p.stdout.read(65536)
            if chunk:
                log.write(chunk)
                seen += chunk
            else:
                time.sleep(0.2)
        for line in seen.split(b"\n"):
            if line.startswith(b"STARX-PICTURE "):
                print(" ", line.decode(errors="replace").strip(), flush=True)
    finally:
        p.kill()
        p.wait()
        log.close()
        if os.path.exists(mon):
            os.unlink(mon)
    return taken >= 2


if MODE == "live":
    # Boot the disc and ask whether the desktop actually came up. A marker of
    # our own, because "active" on its own appears all over systemd output.
    ok = run(
        qemu + ["-cdrom", ISO, "-boot", "d"],
        command=(
            b"echo STARX-CHECK $(systemctl is-active starx) "
            b"as $(ps -o user= -C starx-compositor | head -1)"
        ),
        started=b"STARX-CHECK",
        # Both halves matter: that the desktop came up, and that it is not root.
        finished=b"STARX-CHECK active as starx",
        timeout=420,
    )
elif MODE == "install":
    # `started` is the echo of the command, not the first thing the installer
    # prints. It waits for the live system to finish configuring its packages
    # before it touches the disk, and on a busy host that wait is minutes long
    # -- so "Partitioning" is not evidence the command took, and treating it
    # that way made the harness retype the command eight times and give up
    # while the installer was patiently doing exactly what it should.
    ok = run(
        qemu + ["-cdrom", ISO, "-boot", "d"],
        # --no-password on purpose, and the installer makes it say so rather
        # than defaulting to it. Every check after this one drives the
        # installed machine over its serial console as root, which is exactly
        # what the hardened install takes away. So this leaves the live
        # image's accounts in place and `secure` below covers the other path.
        command=b"starx-install --disk /dev/vda --no-password --yes",
        started=b"starx-install --disk",
        finished=b"Starx is installed on",
        # The wait, then the copy. Both are slow, and neither is stuck.
        timeout=2400,
    )
elif MODE == "secure":
    # The other install: the one a person doing this for real gets.
    #
    # A live image logs straight in as root with no password, on the virtual
    # console and on the serial line both, and that is right for a disc. The
    # installer copies the running system verbatim, so for as long as it said
    # nothing about accounts, every machine installed from that disc kept it:
    # a root shell to anyone who opened a console, and an empty password `su`
    # would accept from any account.
    #
    # Checked from the live system with the target mounted, rather than by
    # booting it, because what a hardened install takes away is precisely the
    # unauthenticated serial console this harness drives machines through.
    # Booting it would leave the check staring at a login prompt.
    #
    # Read out of /etc/shadow rather than asked of the installer, which has its
    # own opinion about whether it succeeded. Three separate things have to be
    # true, and the first character of a shadow hash says two of them: "!" is
    # a locked account and "$" begins a real hash.
    ok = run(
        qemu + ["-cdrom", ISO, "-boot", "d"],
        command=(
            b"starx-install --disk /dev/vda --password sixteencharacters --yes; "
            b"mkdir -p /mnt/chk; mount /dev/vda3 /mnt/chk; "
            b"R=$(grep '^root:' /mnt/chk/etc/shadow | cut -d: -f2 | cut -c1); "
            b"S=$(grep '^starx:' /mnt/chk/etc/shadow | cut -d: -f2 | cut -c1); "
            b"A=$(ls /mnt/chk/etc/systemd/system/*getty*.service.d/"
            b"autologin.conf 2>/dev/null | wc -l); "
            # Then put it back the way the other checks need it.
            #
            # This mode leaves behind the one thing the rest of the harness
            # cannot use: a machine that does not hand out a root shell. Every
            # check that runs against the installed disk drives it over the
            # serial console as root, so running `secure` before any of them
            # made them all fail -- `apt` did, and its failure said nothing
            # about apt. The verdict below is computed before this runs, so
            # what is asserted is still the state the installer produced.
            #
            # Copied from the live system rather than written out again here:
            # it has the same drop-in, so there is no second copy to drift.
            b"for g in getty@tty1 serial-getty@ttyS0; do "
            b"mkdir -p /mnt/chk/etc/systemd/system/$g.service.d; "
            b"cp /etc/systemd/system/$g.service.d/autologin.conf "
            b"/mnt/chk/etc/systemd/system/$g.service.d/ 2>/dev/null; done; "
            b"sed -i 's|^root:[^:]*:|root::|' /mnt/chk/etc/shadow; sync; "
            b"echo STARX-SECURE root=$R starx=$S autologin=$A"
        ),
        started=b"starx-install --disk",
        finished=b"STARX-SECURE root=! starx=$ autologin=0",
        timeout=2400,
    )
elif MODE == "persist":
    # The live image's bargain is that everything works and nothing survives.
    # That is right for a disc and wrong for a USB stick, so the initramfs will
    # use an ext filesystem labelled starx-rw as the overlay's upper layer if it
    # finds one. This checks both halves of that: that it is found at all, and
    # that what was written through it is still there on the next boot.
    #
    # Two boots of the same VM, which no other mode does. One that only wrote
    # would pass with the persistence never mounted, since a tmpfs upper layer
    # accepts writes perfectly well -- it just forgets them.
    #
    # The disk is made fresh here rather than kept between runs: a check that
    # passes because of what a previous run left behind is not checking
    # anything. It goes on /dev/vdb, beside the 16G test disk, which is itself
    # part of the test -- an installed Starx's root is ext4 labelled "starx",
    # and picking that one up instead would be a real fault.
    PERSIST_IMG = os.path.expanduser("~/.cache/starx/persist.img")
    subprocess.run(["rm", "-f", PERSIST_IMG], check=False)
    subprocess.run(["truncate", "-s", "1G", PERSIST_IMG], check=True)
    subprocess.run(["mkfs.ext4", "-q", "-F", "-L", "starx-rw", PERSIST_IMG],
                   check=True)
    live = qemu + [
        "-cdrom", ISO, "-boot", "d",
        "-drive", f"file={PERSIST_IMG},format=raw,if=virtio",
    ]

    # "on /dev/vd" and not merely "on something": the initramfs writes the
    # device it used to /run/starx-persist, and an empty file there is exactly
    # the failure this mode exists to catch.
    ok = run(
        live,
        command=(
            b"P=$(cat /run/starx-persist 2>/dev/null); "
            b"echo kept-across-a-reboot > /root/starx-marker; sync; "
            b"echo STARX-PERSIST $(echo wrote) on ${P:-nothing}"
        ),
        started=b"STARX-PERSIST",
        finished=b"STARX-PERSIST wrote on /dev/vd",
        timeout=600,
    )
    if ok:
        ok = run(
            live,
            command=(
                b"M=$(cat /root/starx-marker 2>/dev/null); "
                b"echo STARX-PERSIST $(echo kept) ${M:-nothing}"
            ),
            started=b"STARX-PERSIST",
            finished=b"STARX-PERSIST kept kept-across-a-reboot",
            timeout=600,
        )
elif MODE == "apt":
    # The point of the whole exercise: an installed machine that can install
    # software. Runs on the disk, with no disc attached, so what is exercised is
    # the dpkg database the installer copied -- built rootlessly and configured
    # on first boot, which is exactly the part most likely to be subtly wrong.
    #
    # The marker is spelled through a substitution so that the literal string
    # is not in the command. The console echoes back what is sent to it, and
    # the older marker — written out in full — matched its own echo, so this
    # passed the instant it was typed and proved nothing.
    #
    # `hello`, because it is the package the archive keeps for exactly this and
    # nothing depends on anybody finding it funny. This installed cowsay until
    # 2026-08-31, when it began failing on an image that was green everywhere
    # else: apt was healthy, all four components were enabled, and the policy
    # line for the package came back empty -- it had been dropped from the
    # archive between one morning's build and the next. A check that somebody
    # else's removal can break is a check that will cry wolf.
    #
    # `-qq` hides why an update went wrong, and "Unable to locate package" then
    # reads the same whether the archive is unreachable, the component holding
    # it is not enabled, or the package is simply gone. So the update's own
    # complaints and what apt thinks it knows about the package are printed
    # alongside the verdict.
    ok = run(
        qemu,
        command=(
            b"systemctl is-active starx; "
            b"U=$(apt-get update 2>&1 | grep -ciE '^(err|w:|e:)'); "
            b"C=$(apt-cache policy hello 2>&1 | tr -d ' ' | tr '\n' ',' "
            b"| cut -c1-70); "
            b"L=$(grep -rhoE '(main|universe|multiverse|restricted)' "
            b"/etc/apt/sources.list /etc/apt/sources.list.d/ 2>/dev/null "
            b"| sort -u | tr '\n' ','); "
            b"echo \"apt-notes update-complaints=$U components=$L policy=$C\"; "
            b"apt-get install -y -qq hello && hello >/dev/null "
            b'&& echo "STARX-APT $(echo OK)"'
        ),
        started=b"apt-get update",
        finished=b"STARX-APT OK",
        timeout=600,
    )
elif MODE == "audio":
    # Give the guest a sound card it can actually drive. linux-image-virtual
    # ships exactly one PCI audio driver — snd-ens1370 — so an intel-hda would
    # appear on the bus, find no driver, and leave the sink missing for a
    # reason that has nothing to do with Starx. audiodev=none because the point
    # is that the guest has a card, not that the host makes a sound.
    #
    # Where the sound server listens is not fixed: a session started by the
    # unit's own RuntimeDirectory answers in /run/starx, one logind opened
    # answers in /run/user/1000. Try each, and let whichever answers name the
    # directory — that is also the answer to "would an app launched from the
    # menu find it", which is the thing worth knowing.
    ok = run(
        qemu + ["-audiodev", "none,id=snd0", "-device", "ES1370,audiodev=snd0"],
        command=(
            b"K=STARX-AUDIO; for i in $(seq 40); do for d in "
            b"$(ls -d /run/user/*/pulse /run/starx/pulse /run/pulse 2>/dev/null "
            b"| sed 's,/pulse$,,'); do "
            b"runuser -u starx -- env XDG_RUNTIME_DIR=$d pactl info >/dev/null 2>&1 "
            b"&& R=$d && break 2; done; sleep 3; done; "
            b"N=$(runuser -u starx -- env XDG_RUNTIME_DIR=$R pactl list short sinks "
            b"2>/dev/null | grep -c .); "
            b'[ -n "$R" ] && [ "$N" -gt 0 ] && S=OK || S=FAIL; '
            b"echo $K $S sinks=$N dir=${R:-none} "
            b"cards=$(ls -d /proc/asound/card[0-9]* 2>/dev/null | grep -c .) "
            b"pactl=$(command -v pactl || echo missing)"
        ),
        started=b"STARX-AUDIO",
        finished=b"STARX-AUDIO OK",
        failed=b"STARX-AUDIO FAIL",
        timeout=600,
    )
elif MODE == "apps":
    # Both halves, because either alone is a menu entry that does nothing: a
    # .desktop file in a directory the shell scans, and a binary of that name
    # to run. Checked from the filesystem rather than through the shell, so
    # this still says something useful when the compositor is the thing that
    # is broken.
    ok = run(
        qemu,
        command=(
            b"K=STARX-APPS; M=; for a in " + EXPECTED_APPS + b"; do "
            b'grep -qi "^Exec=.*$a" /usr/share/applications/*.desktop '
            b"/home/starx/.local/share/applications/*.desktop 2>/dev/null "
            b'&& command -v "$a" >/dev/null 2>&1 || M="$M$a,"; done; '
            b"I=/usr/share/applications/starx-install.desktop; "
            b'[ -e "$I" ] && O=still-here || O=gone; '
            # And what should not be here.
            #
            # A list of what the image must have is only half a check, and the
            # missing half cost 332 MB. Epiphany was replaced by Firefox and
            # starx-browser was deleted from the build, but the rootfs is
            # reused between builds and dpkg had never been told to remove
            # anything -- so epiphany, two complete WebKit engines and the
            # whole GTK4 stack kept shipping. The line above was asserting
            # epiphany was *present* the entire time, which is the only reason
            # it survived this long: the one check that could have caught it
            # was holding it in place.
            #
            # By file rather than by package, because a package can be marked
            # removed while its files are still on disk -- which is exactly
            # the state a rootless purge can leave behind.
            # llama-server and its libraries are in this list for the same
            # reason epiphany is: Starx runs its own model through its own
            # runtime now (`starx-infer`), and the thing it replaced was
            # ~10 MB of somebody else's shared libraries that the build only
            # ever added. Nothing would notice them staying.
            b"E=; for f in /usr/bin/epiphany /usr/bin/starx-browser "
            b"/usr/bin/starx-llama-server /usr/lib/starx/libllama.so.0 "
            b"/etc/ld.so.conf.d/starx.conf "
            b"/usr/lib/x86_64-linux-gnu/libwebkit2gtk-4.1.so.0 "
            b"/usr/lib/x86_64-linux-gnu/libwebkitgtk-6.0.so.4 "
            b"/usr/lib/x86_64-linux-gnu/libgtk-4.so.1; do "
            b'[ -e "$f" ] && E="$E$(basename $f),"; done; '
            # One kernel, and the one the metapackage asks for. The tree had
            # two, and build-iso.sh picked with `ls | head -1`, so every ISO
            # booted 6.8.0-138 while dpkg depended on 6.8.0-139.
            b"KN=$(ls /boot/vmlinuz-* 2>/dev/null | grep -c .); "
            b"KR=$(uname -r); "
            # The file manager's Applications place is deliberately OFF, and
            # this asserts it stays off.
            #
            # It was turned on, and was on and empty for a while. The chain is
            # five links and the last cannot work here: menu-cache names its
            # socket after $DISPLAY, and Starx is Wayland with no DISPLAY, so
            # the daemon starts, cannot name a socket and exits (`daemon=1
            # socket=0`, measured). Setting DISPLAY would satisfy it and make
            # every GTK program on the image try to reach an X server that
            # does not exist.
            #
            # Checked because an entry that is on and empty looks exactly like
            # one that works until it is clicked, and because the temptation to
            # switch it back on is written right next to it in the config.
            b"grep -q '^places_applications=0' /etc/xdg/libfm/libfm.conf "
            b"&& MU=yes || MU=no; "
            # And nothing should be writing the menu file it would have read.
            b"[ -e /etc/xdg/menus/applications.menu ] && MD=stale || MD=none; "
            # Not a menu entry, so it is not in the list above: starxctl is a
            # command, and the image claiming a scriptable desktop rests on it
            # being on PATH rather than only in the source tree.
            b"command -v starxctl >/dev/null 2>&1 && C=yes || C=no; "
            # starxctl, starx-screenshot and starx-assistant are each a shell
            # line wrapped round a python3 heredoc, and python3 is in this
            # image only because something else depends on it. Nothing would
            # say so if that dependency went away: the files would still be
            # there, still on PATH, and every one of them would fail on its
            # first line.
            b"command -v python3 >/dev/null 2>&1 && P=yes || P=no; "
            b'[ -z "$M" ] && [ "$O" = gone ] && [ "$C" = yes ] && [ "$P" = yes ] '
            b'&& [ -z "$E" ] && [ "${KN:-0}" = 1 ] '
            b'&& [ "$MU" = yes ] && [ "$MD" = none ] '
            b"&& S=OK || S=FAIL; "
            b"echo $K $S entries=$(ls /usr/share/applications/*.desktop "
            b"2>/dev/null | grep -c .) missing=${M:-none} installer=$O "
            b"starxctl=$C python3=$P still-here=${E:-none} "
            b"kernels=$KN running=$KR appsplace-off=$MU appmenu=$MD"
        ),
        started=b"STARX-APPS",
        finished=b"STARX-APPS OK",
        failed=b"STARX-APPS FAIL",
        timeout=420,
    )
elif MODE == "window":
    # Does a window actually open? Nothing else here answers that. `live` says
    # the service is running, `apps` says the launchers exist and point at
    # binaries that exist -- and a desktop can pass both while every attempt to
    # open something dies the moment it maps. Which is exactly what happens in
    # the nested development setup, where WSLg's own compositor falls over when
    # a second client appears, so the only place this can be answered honestly
    # is a VM running the real image on real DRM.
    #
    # Driven over the compositor's control socket, the same way the screenshot
    # tool on the image does it: `spawn` opens a terminal, `list` reports what
    # is on screen. python3 because the image already has one.
    # Every step says what it saw. The first version indexed the glob
    # straight away and a missing socket came back as "IndexError: list index
    # out of range", which says nothing about whether the socket was missing,
    # unreadable, or somewhere else entirely.
    #
    # /run/user as well as /run/starx because which of the two the compositor
    # ends up in depends on how the unit was started, and the answer to "there
    # is no socket" should never be "in the one directory I looked in".
    #
    # The reply address carries the pid: a fixed name is a file left behind by
    # a probe that died before its unlink, and every later run then fails to
    # bind for a reason that has nothing to do with the desktop.
    probe = (
        b"python3 -c \"import glob,os,socket,sys,time;"
        b"c=sorted(glob.glob('/run/starx/*-ctl')+glob.glob('/run/user/*/*-ctl'));"
        b"c or sys.exit('no ctl socket; /run/starx holds %s' "
        b"% sorted(os.listdir('/run/starx')));"
        b"a='/run/starx/probe-%d' % os.getpid();"
        b"s=socket.socket(socket.AF_UNIX,socket.SOCK_DGRAM);"
        b"s.bind(a);s.settimeout(5);"
        b"s.sendto(b'spawn',c[-1]);print('spawn said',s.recv(64).decode());"
        b"time.sleep(6);"
        b"s.sendto(b'list',c[-1]);print(s.recv(65536).decode());"
        b"os.unlink(a)\""
    )
    ok = run(
        qemu,
        command=(
            b"K=STARX-WINDOW; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; sleep 2; done; "
            # As the desktop user, not as root. The compositor answers by
            # writing to the socket the sender bound, and a root-owned socket
            # in /run/starx is one the compositor is not allowed to write to --
            # so the question arrives, the answer never comes back, and the
            # check reads as "no windows" when the truth is "no permission".
            b"O=$(runuser -u starx -- env XDG_RUNTIME_DIR=/run/starx " + probe + b" 2>&1); "
            b"N=$(echo \"$O\" | grep -c '^window '); "
            b"F=$(echo \"$O\" | grep -c ' foot '); "
            b"pgrep -f starx-compositor >/dev/null 2>&1 && C=alive || C=gone; "
            # The compositor prints the path it bound at startup. When the
            # probe finds nothing, that line is the difference between "it
            # never got a socket" and "it is somewhere I did not look".
            # By tag, not by unit: PAMName opens a logind session and the
            # process moves into that session's scope, so the unit filter
            # matches none of the compositor's output. This field read
            # "none" on every passing run until the tag was added.
            b"J=$(journalctl -t starx --no-pager 2>/dev/null "
            b"| grep -m1 'control socket' | sed 's/.*control socket //'); "
            b'[ "$N" -gt 0 ] && [ "$F" -gt 0 ] && [ "$C" = alive ] && S=OK || S=FAIL; '
            # The probe's own output, on the verdict line. Without it a
            # failure says only that nothing was found, and every reason --
            # no reply, no permission, a python traceback -- looks the same.
            b"echo $K $S windows=$N foot=$F compositor=$C ctl=${J:-none} "
            b"said=$(echo \"$O\" | tr '\n' '|' | cut -c1-160)"
        ),
        started=b"STARX-WINDOW",
        finished=b"STARX-WINDOW OK",
        failed=b"STARX-WINDOW FAIL",
        timeout=420,
    )
elif MODE == "shell":
    # Is the bar still there a couple of minutes in, and if not, why not?
    #
    # The bar vanishing is what "the taskbar is glitching" turned out to be,
    # and the compositor restarts the shell up to five times before giving up
    # -- so a crash loop looks like a bar that flickers and then is gone. Both
    # halves are reported: whether the process is alive now, and what the
    # journal says about it exiting, which is the only place the reason is
    # written down.
    ok = run(
        qemu,
        command=(
            b"K=STARX-SHELL; sleep 120; "
            b"P=$(pgrep -u starx -x starx-shell | head -1); "
            b'[ -n "$P" ] && S=OK || S=FAIL; '
            b"E=$(journalctl -u starx --no-pager 2>/dev/null "
            b"| grep -ciE 'shell exited|keeps exiting'); "
            b"W=$(journalctl -u starx --no-pager 2>/dev/null "
            b"| grep -iE 'shell exited|keeps exiting|panic|SIG' | tail -2 "
            b"| tr '\n' '|' | cut -c1-140); "
            # How many lines the unit has in the journal at all. Without it
        # "exits=0" reads as "the shell has not crashed" when it can
        # equally mean "nothing is being logged and this count is of an
        # empty file" -- which is what it turned out to be.
        b"L=$(journalctl -u starx --no-pager 2>/dev/null | grep -c .); "
        b'echo $K $S pid=${P:-none} exits=$E journal=$L last="$W"'
        ),
        started=b"STARX-SHELL",
        finished=b"STARX-SHELL OK",
        failed=b"STARX-SHELL FAIL",
        timeout=420,
    )
elif MODE == "respawn":
    # The compositor restarts the shell when it exits, up to five times. That
    # path has existed since the bar was written and nothing has ever taken it:
    # `shell` waits two minutes and asks whether the bar is still there, which
    # is the opposite question -- it passes precisely when the restart is never
    # needed.
    #
    # So kill it and watch. Three things have to be true afterwards, and the
    # weakest of them is the one worth naming: a process being present again is
    # not the same as the bar being back. The shell could respawn, fail to bind
    # its layer surface, and leave a desktop with nothing on it -- so the
    # compositor's own count of bar surfaces has to have gone up too.
    ok = run(
        qemu,
        command=(
            b"K=STARX-RESPAWN; "
            b"for i in $(seq 60); do "
            b"A=$(pgrep -u starx -x starx-shell | head -1); "
            b'[ -n "$A" ] && break; sleep 2; done; '
            # Counted before as well as after. "Two bar surfaces exist" can be
            # true for reasons that have nothing to do with this kill; "one more
            # exists than did a moment ago" cannot.
            b"M=$(journalctl -t starx --no-pager 2>/dev/null "
            b"| grep -c 'shell surface: starx-bar'); "
            b'kill -9 $A 2>/dev/null; '
            b"for i in $(seq 30); do sleep 2; "
            b"B=$(pgrep -u starx -x starx-shell | head -1); "
            b'[ -n "$B" ] && [ "$B" != "$A" ] && break; done; '
            # Waited for, not slept on. This was `sleep 5` and then one count,
            # which asks whether the shell had finished binding within five
            # seconds of the process appearing -- a question about how busy the
            # host is, not about whether the bar comes back. It reported
            # `bars=1 then 1` on a loaded machine and the desktop was fine.
            # Now it polls, so it answers as soon as the surface exists and
            # only fails if it never does.
            b"for i in $(seq 20); do sleep 2; "
            b"N=$(journalctl -t starx --no-pager 2>/dev/null "
            b"| grep -c 'shell surface: starx-bar'); "
            b'[ "${N:-0}" -gt "${M:-0}" ] && break; done; '
            b'if [ -n "$B" ] && [ "$B" != "$A" ] && [ "${N:-0}" -gt "${M:-0}" ]; '
            b"then S=OK; else S=FAIL; fi; "
            b'echo $K $S killed=$A came-back=${B:-none} bars=$M then $N'
        ),
        started=b"STARX-RESPAWN",
        finished=b"STARX-RESPAWN OK",
        failed=b"STARX-RESPAWN FAIL",
        timeout=420,
    )
elif MODE == "suspend":
    # Sleep and wake, with nothing outside the guest doing the waking.
    #
    # rtcwake arms the RTC alarm and returns (-m no), then systemd is asked to
    # suspend the ordinary way. Arming first is what makes this testable at
    # all: the harness drives the guest down a serial console, and there is no
    # way to press a key on a machine that is asleep.
    #
    # `systemctl suspend` rather than rtcwake's own -m mem, because the
    # question is about the path a person takes, which runs logind, the sleep
    # hooks and systemd-suspend.service -- not just the kernel's.
    #
    # Runs against the installed disk, so `install` has to have been run since
    # the compositor was last built -- this asks the compositor for something,
    # and an older one on the disk answers "err unknown verb: suspend", which
    # is a true statement about a Starx that is not the one under test.
    #
    # What is actually being asked is whether the desktop is still there
    # afterwards. Suspending takes the GPU away from the compositor and gives
    # it back, which is the same thing a VT switch does, and the session-pause
    # path in drm.rs is the only reason to expect that to survive. So the
    # compositor has to be the SAME process on the other side: a desktop that
    # came back because systemd restarted a dead one is not a desktop that
    # survived, and it would look identical from here without this.
    ok = run(
        qemu,
        command=(
            b"K=STARX-SUSPEND; "
            b"for i in $(seq 90); do "
            b"systemctl is-active starx | grep -qx active && break; sleep 2; done; "
            # systemctl show, not pgrep: "starx-compositor" is sixteen
            # characters and the kernel truncates comm at fifteen, so pgrep -x
            # matches nothing and says so by finding nothing.
            # Asked for the way the menu asks for it: the same word down the
            # same control socket. Calling `systemctl suspend` here would
            # exercise systemd and skip everything Starx contributes -- the
            # socket verb, the action, and the nested-session guard in front of
            # it -- which is most of what is new and all of what could be wrong.
            b"for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"R=$(dirname $(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null "
            b"| head -1)); "
            b"A=$(systemctl show -p MainPID --value starx); "
            b"rtcwake -m no -s 25 >/dev/null 2>&1; W=$?; "
            # The reply is kept, not discarded. The first version of this sent
            # it to /dev/null and reported "ctl=1" -- which says the verb was
            # refused and nothing whatever about why, so the next step was a
            # rebuild-and-guess rather than a look.
            # No pipe: $? after one would be tail's status, not starxctl's,
            # and this whole check turns on that number being real.
            b"O=$(runuser -u starx -- env XDG_RUNTIME_DIR=$R starxctl suspend "
            b"2>&1); C=$?; "
            b"sleep 55; "
            b"B=$(systemctl show -p MainPID --value starx); "
            b"D=$(dmesg 2>/dev/null | grep -c 'suspend exit'); "
            b"V=$(systemctl is-active starx); "
            b'if [ "$W" = 0 ] && [ "$C" = 0 ] && [ "${D:-0}" -ge 1 ] '
            b'&& [ "$V" = active ] && [ -n "$A" ] && [ "$A" = "$B" ]; '
            b"then S=OK; else S=FAIL; fi; "
            b'echo $K $S armed=$W ctl=$C resumes=$D unit=$V pid=$A then $B'
            b' rundir=$R reply="$O"'
        ),
        started=b"STARX-SUSPEND",
        finished=b"STARX-SUSPEND OK",
        failed=b"STARX-SUSPEND FAIL",
        timeout=900,
    )
elif MODE == "revive":
    # One layer under `respawn`. That one kills the shell, which the compositor
    # restarts itself. This kills the compositor, which nothing inside the
    # session can restart -- it is systemd's `Restart=on-failure` or nothing.
    #
    # That line has been in starx.service since it was written and has never
    # been taken. A desktop that does not come back from a crash is the
    # difference between a bad minute and a lost session, and the only way to
    # find out which one this is, is to crash it on purpose.
    #
    # Three things, and the third is the one that matters. The unit being
    # active again proves systemd tried; a different MainPID proves it is a new
    # process rather than the old one still dying; and a new bar surface proves
    # the desktop actually came back, rather than a compositor coming up to an
    # empty screen with no shell on it -- which would report active and look
    # completely fine from anywhere except in front of it.
    ok = run(
        qemu,
        command=(
            b"K=STARX-REVIVE; "
            b"for i in $(seq 60); do "
            b"systemctl is-active starx | grep -qx active && break; sleep 2; done; "
            b"A=$(systemctl show -p MainPID --value starx); "
            b"M=$(journalctl -t starx --no-pager 2>/dev/null "
            b"| grep -c 'shell surface: starx-bar'); "
            b"kill -9 $A 2>/dev/null; "
            b"for i in $(seq 45); do sleep 2; "
            b"B=$(systemctl show -p MainPID --value starx); "
            b'[ -n "$B" ] && [ "$B" != 0 ] && [ "$B" != "$A" ] '
            b"&& systemctl is-active starx | grep -qx active && break; done; "
            b"sleep 10; "
            b"N=$(journalctl -t starx --no-pager 2>/dev/null "
            b"| grep -c 'shell surface: starx-bar'); "
            b"V=$(systemctl is-active starx); "
            b'if [ "$V" = active ] && [ -n "$B" ] && [ "$B" != "$A" ] '
            b'&& [ "${N:-0}" -gt "${M:-0}" ]; then S=OK; else S=FAIL; fi; '
            b'echo $K $S killed=$A now=$B unit=$V bars=$M then $N'
        ),
        started=b"STARX-REVIVE",
        finished=b"STARX-REVIVE OK",
        failed=b"STARX-REVIVE FAIL",
        timeout=600,
    )
elif MODE == "browser":
    # The web, on the machine, from the bar.
    #
    # This used to check starx-browser -- 560 KB of our own WebKit shell that
    # was the first entry in the launcher's exec list. It is gone, and Firefox
    # is what the second launcher runs now, so this checks Firefox: a real
    # browser, from Mozilla's own tarball, on Wayland, with no X server to
    # fall back to.
    #
    # Driven with the key rather than by running the binary, because the
    # binary is the least interesting part of the chain. Super+2 goes to the
    # compositor, which forwards LaunchNth to the shell, which owns the
    # launcher list and resolves the program and its environment. Running
    # firefox directly would skip all three and would also start it without
    # the session bus the compositor's children inherit -- and /usr/bin/firefox
    # is a symlink into /opt, which is exactly the kind of thing that resolves
    # by hand and not from a service.
    #
    # 133 and 11 are evdev codes plus eight, which is what the key verb takes:
    # KEY_LEFTMETA (125) and KEY_2 (3). Super+2 is the second launcher, and the
    # second launcher is Browser.
    ok = run(
        qemu,
        command=(
            b"K=STARX-BROWSER; "
            b"for i in $(seq 60); do "
            b"systemctl is-active starx | grep -qx active && break; sleep 2; done; "
            b"for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"R=$(dirname $(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null "
            b"| head -1)); "
            b'sx() { runuser -u starx -- env XDG_RUNTIME_DIR=$R starxctl "$1" 2>&1; }; '
            b'sx "key 133+11" >/dev/null; '
            # Firefox on llvmpipe is not quick, and the first start also
            # creates a profile. Two minutes of polling, and it stops the
            # moment the window is listed.
            #
            # Matched case-insensitively on "firefox" rather than on an exact
            # title: what Firefox calls its window depends on what page it
            # opened with, and pinning that would make this check fail on a
            # new release note rather than on a broken browser. The app_id it
            # sets on Wayland carries the name either way.
            # On screen, not merely listed -- the same distinction `files`
            # makes: a minimized window and one on another workspace are both
            # in `list`, tagged in the state field before the app id.
            b"for i in $(seq 60); do sleep 2; L=$(sx list); "
            b'echo "$L" | grep -qiE "(focused|normal) [^ ]*firefox" && break; done; '
            b'N=$(echo "$L" | grep -ciE "(focused|normal) [^ ]*firefox"); '
            # What the shell thought it was doing, so a failure says whether
            # the launcher never fired or the program never came up.
            b"J=$(journalctl -t starx --no-pager 2>/dev/null "
            b"| grep -iE 'launched Firefox|could not launch' | tail -1 "
            b"| cut -c1-80); "
            b'if [ "${N:-0}" -ge 1 ]; then S=OK; else S=FAIL; fi; '
            b'echo $K $S windows=$N shell="$J"'
        ),
        started=b"STARX-BROWSER",
        finished=b"STARX-BROWSER OK",
        failed=b"STARX-BROWSER FAIL",
        timeout=600,
    )
elif MODE == "files":
    # Clicking Files shows you your own files.
    #
    # This was reported as "the file explorer looks awful", and no amount of
    # theming was ever going to be the answer. `starx.service` set no
    # `WorkingDirectory`, so a system service started in `/`, and everything
    # the desktop launched inherited it -- and pcmanfm with no argument opens
    # the working directory, not the home directory. So the file manager
    # opened on twenty-odd entries called `bin`, `srv`, `lib64` and
    # `sbin.usr-is-merged`. A terminal opened from the bar had the same
    # problem, less visibly.
    #
    # The fix is one line in a unit file, which is exactly the kind of thing
    # that gets dropped in an edit and never noticed: `/` is a real directory
    # and a window listing it looks like a working file manager.
    #
    # Driven by the key, for the same reason `browser` is: the working
    # directory is inherited down the chain from the service, through the
    # compositor, through the shell, to the program. Running pcmanfm from this
    # console would inherit *this console's* directory and prove nothing about
    # any of that.
    #
    # 133 and 12 are KEY_LEFTMETA and KEY_3 as X numbers them -- evdev plus
    # eight. Super+3 is the third launcher, and the third launcher is Files.
    #
    # Checked on `/proc/<pid>/cwd`, at both ends of the chain, rather than on
    # the window title. pcmanfm titles its window with the display name of the
    # folder it is showing, and pinning that would make this fail when a
    # translation or a version changes "starx" to "Home" -- a check that
    # breaks for reasons unrelated to the thing it is about gets deleted.
    # The kernel's answer for where a process actually is has no such
    # opinions.
    #
    # Both ends, because they fail differently. The compositor's cwd is what
    # the unit file sets; the file manager's is what actually reached the
    # program, through the compositor and the shell's spawn path. Either one
    # alone can be right while the other is wrong. The title is printed but
    # not asserted, because it is what a person would have looked at.
    ok = run(
        qemu + ["-cdrom", ISO, "-boot", "d"],
        command=(
            b"K=STARX-FILES; "
            b"for i in $(seq 60); do "
            b"systemctl is-active starx | grep -qx active && break; sleep 2; done; "
            b"for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"R=$(dirname $(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null "
            # Wait for the compositor to *answer*, not for its socket to
            # exist. It binds two seconds into a boot and cannot reply for
            # another forty; every command sent in between vanishes, and
            # the mode reports whatever an unanswered machine looks like.
            b"| head -1)); D=$R; " + READY +
            b'sx() { runuser -u starx -- env XDG_RUNTIME_DIR=$R starxctl "$1" 2>&1; }; '
            # Where the compositor itself is, before anything is launched.
            b"CP=$(grep -l '^starx-composito' /proc/[0-9]*/comm 2>/dev/null "
            b"| head -1 | sed 's|/proc/||;s|/comm||'); "
            b"CWD=$(readlink /proc/$CP/cwd 2>/dev/null); "
            b'sx "key 133+12" >/dev/null; '
            # On screen, not merely listed. `list` reports every window the
            # compositor knows about and gives each a state -- focused,
            # normal, minimized, or workspace-N for one sitting on a desktop
            # you are not looking at. Counting every line mentioning pcmanfm
            # counts the last two as well, so the check would pass for a
            # window nobody can see. The state field is the one immediately
            # before the app id.
            b"for i in $(seq 30); do sleep 2; L=$(sx list); "
            b'echo "$L" | grep -qiE "(focused|normal) pcmanfm" && break; done; '
            b'N=$(echo "$L" | grep -ciE "(focused|normal) pcmanfm"); '
            # The title is everything after the app id, which is the eighth
            # field: `window <id> <x> <y> <w> <h> <state> <app> <title...>`.
            b'T=$(echo "$L" | grep -i pcmanfm | head -1 '
            b"| cut -d' ' -f9- ); "
            # And where the file manager itself ended up.
            b"FP=$(grep -l '^pcmanfm' /proc/[0-9]*/comm 2>/dev/null "
            b"| head -1 | sed 's|/proc/||;s|/comm||'); "
            b"FWD=$(readlink /proc/$FP/cwd 2>/dev/null); "
            b'if [ "$CWD" = /home/starx ] && [ "$FWD" = /home/starx ] '
            b'&& [ "${N:-0}" -ge 1 ]; then S=OK; else S=FAIL; fi; '
            b'echo $K $S compositor-cwd=${CWD:-none} files-cwd=${FWD:-none} '
            b'windows=$N showing="${T:-none}"'
        ),
        started=b"STARX-FILES",
        finished=b"STARX-FILES OK",
        failed=b"STARX-FILES FAIL",
        timeout=600,
    )
elif MODE == "assistant":
    # Starx runs its own model, and this asks whether that is true on a booted
    # machine rather than in a build log.
    #
    # Four things, because any three of them can be right while the feature is
    # broken. The unit being active says llama-server started and did not fall
    # over reading the weights. The config file says the panel will look at the
    # right port and speak the right shape -- the shell's own defaults are
    # Ollama on 11434, so an image that shipped the server and forgot the
    # config has a panel talking to nothing on a port nobody is listening to.
    # The answer proves the model actually generates, which neither of the
    # other two touches. And the answer having no heading in it proves the stop
    # list arrived and worked.
    #
    # That last one is not a nicety. Tiny 1.2 is a base model: it was never
    # fine-tuned to answer in the "### Instruction:/### Response:" shape its own
    # chat template emits, so nothing in it knows that a reply ends. Without the
    # stop list it writes the next heading and answers itself until it runs out
    # of tokens -- measured, asked for the capital of France it returned the
    # question four times under "### Response 1:" through "### Response 4:".
    # A panel doing that looks like a broken model rather than a missing
    # parameter, so it is worth a check that can only fail one way.
    #
    # Asked in the OpenAI shape, with the same stop list assistant.rs sends, on
    # purpose: that is the request the panel itself builds, so this exercises
    # the contract rather than a convenient endpoint next to it. chr(10) rather
    # than an escape for the newline in that list -- this string is Python
    # inside shell inside Python, and a backslash does not survive the trip.
    ok = run(
        qemu,
        command=(
            b"K=STARX-ASSISTANT; "
            b"for i in $(seq 90); do "
            b"systemctl is-active starx | grep -qx active && break; sleep 2; done; "
            # Asleep until asked for. The model is 126 MB resident, which was a
            # fifth of the idle footprint of the whole machine, spent on a
            # panel most sessions never open -- so the unit is no longer
            # enabled and the shell starts it when the panel opens.
            #
            # That saving is invisible from inside the feature: an image that
            # went back to starting it at boot would pass every check below
            # and simply be 126 MB heavier. So the first thing asked is that
            # it is NOT running, before anything asks it to be.
            b"B=$(systemctl is-active starx-model); "
            # And started the way the shell starts it -- as starx, over sudo,
            # not as root from this console. That is a different path with a
            # different way to fail: it needs the sudoers rule to allow
            # systemctl without a password, and a desktop that cannot start
            # its own model has an assistant panel that never answers.
            b"runuser -u starx -- sudo -n systemctl --no-block start "
            b"starx-model.service >/dev/null 2>&1; L=$?; "
            # Generous: the weights come off a compressed squashfs, and the
            # unit is niced below the desktop on purpose.
            b"for i in $(seq 90); do "
            b"systemctl is-active starx-model | grep -qx active && break; sleep 3; done; "
            b"U=$(systemctl is-active starx-model); "
            # Started is not ready.
            #
            # The unit is Type=simple, so systemd calls it active the instant
            # the process execs -- before a byte of the model has been read.
            # The runtime says so itself: it answers 503 on every endpoint
            # until the weights are in. Asking `is-active` and then firing the
            # request straight away gets that 503 and reports a broken model.
            #
            # It went unnoticed while llama-server was loading them faster
            # than the console could type the next command. So wait for the
            # readiness the server actually publishes, not for the one systemd
            # infers.
            b"for i in $(seq 150); do "
            b"python3 -c \"import urllib.request as u;"
            b"u.urlopen('http://127.0.0.1:8080/health',timeout=3)\" "
            b"2>/dev/null && break; sleep 2; done; "
            b"H=$?; "
            # Timed, and reported rather than asserted.
            #
            # How fast this answers has moved a long way -- AVX2, a threading
            # threshold that was making more threads slower, and a prompt cache
            # took it from a quarter of llama.cpp's speed to two thirds -- and
            # none of it was visible from here, because this check only ever
            # asked whether an answer arrived. A regression would have been
            # silent.
            #
            # Not asserted, because a threshold would be a check on how busy
            # the host is. A number in the output is what a person reads.
            #
            # And it is worth saying how much that matters, because the number
            # is tempting to compare between runs and it cannot be: three runs
            # of this mode against the same disk image, back to back, reported
            # 19.2s, 46.8s and 43.5s for the same forty-eight tokens. There is
            # no KVM here (see the note in `run`), so the guest is emulated and
            # its clock measures the host's afternoon. A change to the runtime
            # has to be measured on the host, where it can be paired; this
            # number is only good for "it answered, and roughly how long a
            # person waits".
            b'A=$(python3 -c "'
            b"import json,time,urllib.request as u; "
            b"b=json.dumps({'model':'tiny12','messages':"
            b"[{'role':'user','content':'Name the capital of France.'}],"
            b"'stop':[chr(10)+'### ','### Instruction:','### System:'],"
            b"'max_tokens':48,'stream':False}).encode(); "
            b"t=time.time(); "
            b"r=u.urlopen(u.Request('http://127.0.0.1:8080/v1/chat/completions',"
            b"data=b,headers={'Content-Type':'application/json'}),timeout=240); "
            b"j=json.load(r); c=j['choices'][0]['message']['content']; "
            b"took=time.time()-t; "
            b"n=(j.get('usage') or {}).get('completion_tokens') or 0; "
            b"print('RAN' if (chr(10)+'### ') in c else 'STOPPED',"
            b"'%.1fs' % took, '%dtok' % n,"
            b"c.strip().replace(chr(10),' ')[:50])"
            b'" 2>&1 | tail -1); '
            b"R=${A%% *}; T=${A#* }; "
            # How many threads the model server actually has.
            #
            # The unit used to say `--threads 2` and now says nothing at all,
            # so starx-infer counts the machine itself: every CPU, up to four.
            # That is only worth doing if the workers are really there, and
            # nothing else in this suite would notice if they stopped being
            # built -- the answers would be identical and merely slower, which
            # is the shape of regression this project has shipped before.
            #
            # Found by reading /proc rather than with pidof or pgrep, because
            # neither is necessarily on the image and a missing tool would read
            # as a missing pool.
            b"P=; for d in /proc/[0-9]*; do "
            b'[ "$(cat $d/comm 2>/dev/null)" = starx-infer ] && P=${d#/proc/} '
            b"&& break; done; "
            b"TH=$(ls /proc/${P:-0}/task 2>/dev/null | grep -c .); "
            b"N=$(nproc 2>/dev/null || echo 1); "
            # More than one, on a machine with more than one CPU. Deliberately
            # not "as many as the machine has": how many to use is the unit
            # file's business and it has said different things at different
            # times, while "there is a pool at all" is the thing that would
            # otherwise break in silence.
            b'if [ "${N:-1}" -lt 2 ] || [ "${TH:-0}" -ge 2 ]; '
            b"then W=yes; else W=no; fi; "
            b"C=$(grep -c 'api = openai' /home/starx/.config/starx/assistant "
            b"2>/dev/null); "
            b'if [ "$U" = active ] && [ "$R" = STOPPED ] && [ -n "$T" ] '
            b'&& [ "${C:-0}" -ge 1 ] && [ "$B" != active ] && [ "$L" = 0 ] '
            b'&& [ "${H:-1}" = 0 ] && [ "$W" = yes ]; '
            b"then S=OK; else S=FAIL; fi; "
            b'echo $K $S at-boot=$B started-by-shell=$L unit=$U ready=$H '
            b'cfg=$C threads=$TH/$N stop=$R said="$T"'
        ),
        started=b"STARX-ASSISTANT",
        finished=b"STARX-ASSISTANT OK",
        failed=b"STARX-ASSISTANT FAIL",
        timeout=900,
    )
elif MODE == "drawn":
    # NOTE, because it has now cost two separate investigations: this boots the
    # INSTALLED DISK, not the ISO. Every mode that passes a bare `qemu` does.
    # Only the ones that pass `qemu + ["-cdrom", ISO, "-boot", "d"]` test the
    # image you just built.
    #
    # So a change that is in the ISO and not yet installed is invisible here,
    # and the failure is silent and completely convincing: six consecutive runs
    # reported a setting missing while comparing against a binary built eight
    # hours earlier. Run `install` first, or add the cdrom, whenever the thing
    # under test is newer than the last install.
    #
    # `window` proves a window opens. It does not prove anything was painted,
    # and it does not prove the paint landed where the compositor says the
    # window is. Those are different faults with the same passing check: a
    # desktop that reports a window at 300,200 and draws it at 0,0 answers
    # `list` perfectly.
    #
    # So this samples the frame *at the geometry the compositor reports*. A
    # dozen points spread through the reported rectangle, compared before and
    # after the window opens: if the window is really there, most of them
    # changed. If it is drawn somewhere else, none of them did, and the check
    # says so while `list` still looks right.
    #
    # Plus one point at the top-left corner, which the spawned terminal does
    # not cover. It has to stay put. Without it a wallpaper change, a redraw at
    # a different scale, or anything else that repaints the whole screen would
    # satisfy the first half on its own.
    at = b"runuser -u starx -- env XDG_RUNTIME_DIR=$D "
    ok = run(
        qemu,
        command=(
            b"K=STARX-DRAWN; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"D=$(dirname $(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null "
            # Wait for the compositor to *answer*, not for its socket to
            # exist. It binds two seconds into a boot and cannot reply for
            # another forty; every command sent in between vanishes, and
            # the mode reports whatever an unanswered machine looks like.
            b"| head -1)); " + READY + PICK +
            SHOT +
            b"shot /tmp/d0.png; "
            b"" + at + b"starxctl spawn >/dev/null 2>&1; "
            # Poll rather than sleep a fixed time: a terminal off a compressed
            # squashfs on a loaded host is not reliably up in any given number
            # of seconds, and a fixed wait is how the typing check used to flake.
            b"for i in $(seq 40); do " + at + b"starxctl list 2>/dev/null "
            b"| grep -q '^window ' && break; sleep 1; done; sleep 3; "
            b"L=$(" + at + b"starxctl list 2>/dev/null | grep '^window ' | head -1); "
            b"X=$(echo \"$L\" | awk '{print $3}'); "
            b"Y=$(echo \"$L\" | awk '{print $4}'); "
            b"W=$(echo \"$L\" | awk '{print $5}'); "
            b"H=$(echo \"$L\" | awk '{print $6}'); "
            b"shot /tmp/d1.png; "
            # Percentages of the reported rectangle, so this does not care how
            # big the terminal is or where the compositor put it.
            b"P=; for fx in 20 40 60 80; do for fy in 25 50 75; do "
            b"P=\"$P $((X + W * fx / 100)) $((Y + H * fy / 100))\"; done; done; "
            b"for f in 0 1; do python3 /tmp/pick.py /tmp/d$f.png $P 2>/dev/null "
            b"| awk '/^pixel/{print $4+$5+$6}' > /tmp/in$f.txt; "
            b"python3 /tmp/pick.py /tmp/d$f.png 4 4 2>/dev/null "
            b"| awk '/^pixel/{print $4+$5+$6}' > /tmp/out$f.txt; done; "
            b"IN=$(paste /tmp/in0.txt /tmp/in1.txt | awk "
            b"'{d=$1-$2; if(d<0)d=-d; if(d>12)n++} END{print n+0}'); "
            b"N=$(grep -c . /tmp/in1.txt); "
            b"OUT=$(paste /tmp/out0.txt /tmp/out1.txt | awk "
            b"'{d=$1-$2; if(d<0)d=-d; print (d>12) ? 1 : 0}'); "
            # Six of twelve, and the number is measured rather than chosen.
            # A real window scores 9: three samples land where the terminal's
            # black background sits over a dark patch of wallpaper and move by
            # less than the threshold. The same twelve points offset by the
            # window's own size -- same shape, same count, deliberately not
            # where the window is -- score 0. So the gap is 0 against 9, and
            # the bar goes in the middle of it rather than one point under the
            # passing score, where an ordinary bad day would trip it.
            b'if [ -n "$W" ] && [ "${N:-0}" = 12 ] && [ "${IN:-0}" -ge 6 ] '
            b'&& [ "${OUT:-1}" = 0 ]; then S=OK; else S=FAIL; fi; '
            b'echo $K $S rect=${X:-?},${Y:-?} ${W:-?}x${H:-?} '
            b"inside=$IN/$N corner-moved=$OUT"
        ),
        started=b"STARX-DRAWN",
        finished=b"STARX-DRAWN OK",
        failed=b"STARX-DRAWN FAIL",
        timeout=600,
    )
elif MODE == "perms":
    # Are the modes a maintainer script would have set actually on the image,
    # and does a stored password verify?
    #
    # Unpacking .deb files without root keeps the modes carried in the archive
    # and loses the ones a postinst applies. `sudo` and `su` kept their setuid
    # because it is in the .deb; `passwd`, `newgrp` and `unix_chkpwd` did not.
    # Nothing noticed for the life of the project, because `su` and `sudo` are
    # setuid root and read /etc/shadow directly -- what it broke was `passwd`,
    # which could not change a password on any image built before today, and
    # anything unprivileged that wants to verify one. build-iso.sh now restores
    # them with an mksquashfs pseudo file, since -all-root would flatten
    # ownership even if the build user could set it.
    #
    # The second half is the foundation a lock screen rests on: that a password
    # written by chpasswd is one libcrypt will agree with. It is checked
    # directly rather than through PAM so that a failure here means the crypto,
    # not the stack above it.
    #
    # Note what is *not* asserted: that /usr/sbin/unix_chkpwd can be invoked by
    # hand. It returns 7 for a correct password even as root, silently, and it
    # is pam_unix's private helper rather than an interface. Nothing here needs
    # to drive it; the compositor authenticates through pam_authenticate, and
    # `vm-test.py lock` is what proves that works.
    ok = run(
        qemu + ["-cdrom", ISO, "-boot", "d"],
        command=(
            b"K=STARX-PERMS; "
            b"M=$(stat -c %a /usr/sbin/unix_chkpwd); "
            b"P=$(stat -c %a /usr/bin/passwd); "
            b"C=$(echo 'starx:corrects3cret' | chpasswd 2>&1; echo $?); "
            b"H=$(getent shadow starx | cut -d: -f2 | cut -c1-3); "
            # crypt against the stored hash: the standard way to check one, and
            # it reaches libcrypt without PAM in the way.
            b'V=$(python3 -c "'
            b"import crypt, subprocess; "
            b"h=subprocess.run(['getent','shadow','starx'],"
            b"capture_output=True,text=True).stdout.split(chr(58))[1]; "
            b"pw=chr(99)+chr(111)+chr(114)+chr(114)+chr(101)+chr(99)+chr(116)"
            b"+chr(115)+chr(51)+chr(99)+chr(114)+chr(101)+chr(116); "
            b"print(crypt.crypt(pw, h) == h)"
            b'" 2>&1 | tail -1); '
            b'if [ "$M" = 2755 ] && [ "$P" = 4755 ] && [ "$V" = True ]; '
            b"then S=OK; else S=FAIL; fi; "
            b"echo $K $S chkpwd=$M passwd=$P hash=${H:-none} verifies=$V"
        ),
        started=b"STARX-PERMS",
        finished=b"STARX-PERMS OK",
        failed=b"STARX-PERMS FAIL",
        timeout=480,
    )
elif MODE == "ask":
    # The other half of `assistant`: that check proves a model answers on
    # loopback, and says nothing at all about whether the thing a person opens
    # to talk to it arrives on the screen.
    #
    # It is the largest piece of the shell with no check on it -- 850 lines,
    # its own layer surface, its own input handling -- and it fails the way
    # every other layer surface here has failed at least once: the verb is
    # accepted, the socket answers ok, and nothing is drawn. `panels` catches
    # that for Settings. This catches it for the assistant.
    #
    # A grid rather than named points. `panels` samples five places chosen from
    # the settings panel's own layout, which works but ties the check to where
    # a glyph lands; move the font and it reads a background it expected a
    # letter in. The assistant panel is a near-opaque dark card -- rgba
    # 18,19,28,244 over whatever the wallpaper had there -- so almost anywhere
    # inside it changes when it opens, and counting how many of a spread of
    # points changed asks the question that matters (did a 620x460 card appear
    # here) without depending on any one of them.
    #
    # The middle point is dropped. Unanchored layer surfaces are centred, so
    # the panel's middle is the screen's middle, which is where the pointer
    # starts -- and the pointer is drawn above everything, so that sample reads
    # the same in both frames whatever happens behind it.
    #
    # Twelve of twenty-four, and the threshold is not a guess. Measured at
    # 1280x800: the panel opening moves 19 points with a largest change of 534,
    # and the same check with the verb swapped for one the compositor does not
    # know moves 0 with a largest change of 0. So the bar sits in the middle of
    # a gap between everything and nothing, rather than being tuned to sit just
    # under whatever the first passing run happened to produce. Five points not
    # moving on a pass is expected: the wallpaper is not flat, and some of them
    # start on ground that is already close to the panel's own dark card.
    at = b"runuser -u starx -- env XDG_RUNTIME_DIR=$D "
    ok = run(
        qemu + ["-cdrom", ISO, "-boot", "d"],
        command=(
            b"K=STARX-ASK; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"D=$(dirname $(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null "
            # Wait for the compositor to *answer*, not for its socket to
            # exist. It binds two seconds into a boot and cannot reply for
            # another forty; every command sent in between vanishes, and
            # the mode reports whatever an unanswered machine looks like.
            b"| head -1)); " + READY + PICK +
            SHOT +
            b"shot /tmp/a0.png; "
            b"Z=$(python3 /tmp/pick.py /tmp/a0.png 2>/dev/null | grep '^size'); "
            b"W=$(echo $Z | awk '{print $2}'); H=$(echo $Z | awk '{print $3}'); "
            # Once more if that came back empty, then give up rather than
            # carry on without it.
            #
            # Every sample point below is measured from the middle of the
            # screen, so an unread size makes `CX` -310 and puts all
            # twenty-four of them off the left edge -- and this check still
            # passed, because whatever they were clamped to changed when the
            # panel opened. It reported `size=x at=-310,-230` and called it OK.
            # A reading that did not happen has to fail the check that rests
            # on it, or the check is measuring somewhere else and saying so in
            # a field nobody reads.
            b'if [ -z "$W" ] || [ -z "$H" ]; then shot /tmp/a0.png; '
            b"Z=$(python3 /tmp/pick.py /tmp/a0.png 2>/dev/null | grep '^size'); "
            b"W=$(echo $Z | awk '{print $2}'); H=$(echo $Z | awk '{print $3}'); fi; "
            b'[ -n "$W" ] && [ -n "$H" ] && SZ=yes || SZ=no; '
            # 620x460, centred.
            b'CX=$(( ${W:-0}/2 - 310 )); CY=$(( ${H:-0}/2 - 230 )); '
            b"PTS=; for dx in 24 150 310 470 596; do "
            b"for dy in 28 120 230 340 442; do "
            b'[ "$dx" = 310 ] && [ "$dy" = 230 ] && continue; '
            b'PTS="$PTS $((CX+dx)) $((CY+dy))"; done; done; '
            b"python3 /tmp/pick.py /tmp/a0.png $PTS 2>/dev/null "
            b"| awk '/^pixel/{print $4+$5+$6}' > /tmp/a0.txt; "
            b"" + at + b"starxctl assistant >/dev/null 2>&1; sleep 4; "
            b"shot /tmp/a1.png; "
            b"python3 /tmp/pick.py /tmp/a1.png $PTS 2>/dev/null "
            b"| awk '/^pixel/{print $4+$5+$6}' > /tmp/a1.txt; "
            # How many of the twenty-four moved, and by how much at most. The
            # count is the verdict; the maximum is printed beside it because a
            # count that passes on twenty tiny changes and one that passes on
            # twenty large ones are worth telling apart by eye.
            b"MOV=$(paste /tmp/a0.txt /tmp/a1.txt | awk "
            b"'{d=$1-$2; if(d<0)d=-d; if(d>8)n++} END{print n+0}'); "
            b"MAX=$(paste /tmp/a0.txt /tmp/a1.txt | awk "
            b"'{d=$1-$2; if(d<0)d=-d; if(d>m)m=d} END{print m+0}'); "
            b"N=$(grep -c . /tmp/a1.txt); "
            b'[ "${N:-0}" = 24 ] && R=yes || R=no; '
            b'[ "${MOV:-0}" -ge 12 ] && G=yes || G=no; '
            b'[ "$G$R$SZ" = yesyesyes ] && S=OK || S=FAIL; '
            b"echo $K $S size=${W:-?}x${H:-?} at=$CX,$CY moved=$MOV/$N max=$MAX"
        ),
        started=b"STARX-ASK",
        finished=b"STARX-ASK OK",
        failed=b"STARX-ASK FAIL",
        timeout=480,
    )
elif MODE == "typing":
    # Can the compositor put keystrokes into a window that is not ours?
    #
    # Everything the assistant does when it acts rests on this, and nothing
    # else here touches it: `window` proves a terminal opens, and a terminal
    # that opens and ignores the keyboard looks exactly the same.
    #
    # The proof is a file. Reading back what a terminal has on screen means
    # scraping a grid of cells over a serial line; asking the terminal to
    # create a file and then looking for the file is the same question with
    # an answer that is either there or not.
    probe = (
        b"python3 -c \"import glob,os,socket,sys,time;"
        b"c=sorted(glob.glob('/run/starx/*-ctl')+glob.glob('/run/user/*/*-ctl'));"
        b"c or sys.exit('no ctl socket');"
        b"a='/run/starx/typing-%d' % os.getpid();"
        b"s=socket.socket(socket.AF_UNIX,socket.SOCK_DGRAM);"
        # Ten seconds, generously. The reply to `type` is composed and sent
        # synchronously, so this is not waiting on work -- it is waiting on the
        # event loop being scheduled at all, and a software-rendering
        # compositor inside QEMU on a busy host can lose five seconds to that
        # without anything being wrong. Five was enough until it wasn't.
        b"s.bind(a);s.settimeout(10);"
        b"s.sendto(b'spawn',c[-1]);print('spawn said',s.recv(64).decode());"
        # Wait for the window, not for a number of seconds.
        #
        # This used to sleep a flat ten and hope, which is the pattern
        # ui-test.sh warns about in its own comments -- and it duly failed once
        # in a full-suite run, seventeen VM boots deep, while passing on its own
        # against the same image a minute later. A check that only fails when
        # the machine is busy teaches people to re-run it rather than read it.
        #
        # `any` over a generator because a for loop cannot be followed by
        # anything on a `python3 -c` line: the tuple is built each pass, so the
        # send, the receive and the one-second wait all happen, and any() stops
        # the moment `list` reports a window.
        b"any((s.sendto(b'list',c[-1]), b'window ' in s.recv(65536), "
        b"time.sleep(1))[1] for _ in range(40));"
        # Then a moment more: the window exists, and the shell inside it is
        # still starting. That part has nothing to report to us.
        b"time.sleep(4);"
        b"s.sendto(b'type touch /tmp/starx-typed'+bytes([10]),c[-1]);"
        b"print('type said',s.recv(256).decode());"
        b"time.sleep(4);"
        b"os.unlink(a)\""
    )
    ok = run(
        qemu,
        command=(
            b"K=STARX-TYPING; rm -f /tmp/starx-typed; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"O=$(runuser -u starx -- env XDG_RUNTIME_DIR=/run/starx " + probe +
            b" 2>&1); "
            b"[ -f /tmp/starx-typed ] && S=OK || S=FAIL; "
            b"echo $K $S file=$([ -f /tmp/starx-typed ] && echo yes || echo no) "
            b"said=$(echo \"$O\" | tr '\n' '|' | cut -c1-160)"
        ),
        started=b"STARX-TYPING",
        finished=b"STARX-TYPING OK",
        failed=b"STARX-TYPING FAIL",
        timeout=420,
    )
elif MODE == "volume":
    # A volume key, end to end.
    #
    # Three pieces have to line up and none of them is checked anywhere else:
    # the compositor recognising an XF86 keysym with no modifier held, the
    # message it sends the shell, and the shell calling into the sound server.
    # A binding that quietly does nothing looks exactly like a keyboard that
    # has no volume keys, which is what most VMs look like anyway.
    #
    # 122 is XF86AudioLowerVolume: evdev 114, plus the 8 that X keycodes add.
    # Down rather than up, because a sink already at 100% cannot go louder and
    # the check would read as a failure on a machine that was simply loud.
    probe = (
        b"python3 -c \"import glob,os,socket,sys;"
        b"c=sorted(glob.glob('/run/starx/*-ctl')+glob.glob('/run/user/*/*-ctl'));"
        b"c or sys.exit('no ctl socket');"
        b"a='/run/starx/vol-%d' % os.getpid();"
        b"s=socket.socket(socket.AF_UNIX,socket.SOCK_DGRAM);"
        b"s.bind(a);s.settimeout(5);"
        b"s.sendto(b'key 122',c[-1]);print('said',s.recv(64).decode());"
        b"os.unlink(a)\""
    )
    read = (b"runuser -u starx -- env XDG_RUNTIME_DIR=$R "
            b"wpctl get-volume @DEFAULT_AUDIO_SINK@ 2>/dev/null "
            b"| awk '{print $2}'")
    ok = run(
        qemu + ["-audiodev", "none,id=snd0", "-device", "ES1370,audiodev=snd0"],
        command=(
            b"K=STARX-VOLUME; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"R=; for i in $(seq 40); do for d in "
            b"$(ls -d /run/user/*/pulse /run/starx/pulse 2>/dev/null "
            b"| sed 's,/pulse$,,'); do "
            b"runuser -u starx -- env XDG_RUNTIME_DIR=$d wpctl get-volume "
            b"@DEFAULT_AUDIO_SINK@ >/dev/null 2>&1 && R=$d && break 2; done; "
            b"sleep 3; done; "
            b"for i in $(seq 20); do B=$(" + read + b"); "
            b'[ -n "$B" ] && break; sleep 2; done; '
            # Put the sink somewhere it can be turned DOWN from.
            #
            # This asks whether the volume key lowers the volume, and a sink
            # that starts at 0.00 cannot go lower -- so it failed twice in a
            # row reading before=after=direct=0.00, which looks exactly like a
            # broken desktop and is nothing of the sort. Where the volume
            # happens to start is not this check's subject; that the key can
            # move it is. `set` on the verdict line says whether even this
            # took, so a sound server that ignores everything is not read as a
            # dead key binding.
            b"runuser -u starx -- env XDG_RUNTIME_DIR=$R wpctl set-volume "
            b"@DEFAULT_AUDIO_SINK@ 50% >/dev/null 2>&1; sleep 1; "
            b"B=$(" + read + b"); "
            b'case "${B:-0}" in 0|0.00) P=cannot-set;; *) P=ok;; esac; '
            b"O=$(runuser -u starx -- env XDG_RUNTIME_DIR=/run/starx " + probe +
            b" 2>&1); sleep 3; "
            b"A=$(" + read + b"); "
            # And the same call the shell would have made, by hand. If this
            # moves the volume and the key did not, the break is between the
            # compositor and the shell; if neither moves it, it is the sound
            # server. Either way the answer is on the line rather than a
            # boot away.
            b"runuser -u starx -- env XDG_RUNTIME_DIR=$R wpctl set-volume "
            b"-l 1.5 @DEFAULT_AUDIO_SINK@ 5%- >/dev/null 2>&1; sleep 1; "
            b"F=$(" + read + b"); "
            b'D=0; [ -n "$A" ] && [ -n "$B" ] && '
            b'D=$(awk "BEGIN{print ($A < $B) ? 1 : 0}" 2>/dev/null); '
            b'[ "$D" = 1 ] && S=OK || S=FAIL; '
            b"J=$(journalctl -t starx --no-pager -n 3 2>/dev/null "
            b"| tr '\\n' '|' | cut -c1-90); "
            b"echo $K $S set=${P:-none} before=${B:-none} after=${A:-none} direct=${F:-none} "
            b"dir=${R:-none} "
            b"said=$(echo \"$O\" | tr '\\n' '|' | cut -c1-90) last=\"$J\""
        ),
        started=b"STARX-VOLUME",
        finished=b"STARX-VOLUME OK",
        failed=b"STARX-VOLUME FAIL",
        timeout=600,
    )
elif MODE == "clip":
    # Copy and paste, both kinds.
    #
    # Two separate protocols with two separate buffers: the clipboard is what
    # Ctrl+C fills, and the primary selection is what selecting text fills and
    # the middle button pastes. The compositor implemented the first and not
    # the second for a long time, which reads to anyone using a terminal as
    # the middle button being broken rather than as a protocol being absent.
    #
    # Checked with wl-copy and wl-paste rather than by driving a pointer,
    # because selecting text needs a drag and this socket only has whole
    # clicks. They are real Wayland clients either way, so a missing global
    # fails this exactly as a broken one would.
    #
    # The display name comes from the control socket's own filename --
    # "starx-1-ctl" is the compositor on WAYLAND_DISPLAY "starx-1" -- so this
    # does not have to guess which of the two runtime directories it landed in.
    ok = run(
        qemu,
        command=(
            b"K=STARX-CLIP; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"C=$(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null | head -1); "
            b"D=$(dirname $C); W=$(basename $C | sed 's/-ctl$//'); "
            b"AS=\"runuser -u starx -- env XDG_RUNTIME_DIR=$D WAYLAND_DISPLAY=$W\"; "
            b"$AS wl-copy starxclip >/dev/null 2>&1; "
            b"$AS wl-copy --primary starxprimary >/dev/null 2>&1; sleep 2; "
            b"B=$($AS wl-paste --no-newline 2>/dev/null); "
            b"P=$($AS wl-paste --primary --no-newline 2>/dev/null); "
            b'[ "$B" = starxclip ] && [ "$P" = starxprimary ] && S=OK || S=FAIL; '
            b"echo $K $S clipboard=${B:-empty} primary=${P:-empty} "
            b"display=${W:-none} dir=${D:-none}"
        ),
        started=b"STARX-CLIP",
        finished=b"STARX-CLIP OK",
        failed=b"STARX-CLIP FAIL",
        timeout=420,
    )
elif MODE == "workspace":
    # More than one workspace, end to end.
    #
    # A window is opened, sent to the second workspace, and then looked for in
    # three places: it must leave the first workspace's list, the compositor
    # must report the second one as holding something, and it must be there
    # when we follow it. Checking only that the socket answered "ok" would pass
    # a compositor that unmapped the window and lost it, which is the failure
    # actually worth guarding against -- a window you cannot get back is worse
    # than having no workspaces at all.
    probe = (
        b"python3 -c \"import glob,os,socket,sys,time;"
        b"c=sorted(glob.glob('/run/starx/*-ctl')+glob.glob('/run/user/*/*-ctl'));"
        b"c or sys.exit('no ctl socket');"
        b"a='/run/starx/ws-%d' % os.getpid();"
        b"s=socket.socket(socket.AF_UNIX,socket.SOCK_DGRAM);"
        b"s.bind(a);s.settimeout(6);"
        b"ask=lambda m:(s.sendto(m,c[-1]),s.recv(4096).decode())[1];"
        # Wait for the terminal, do not sleep at it.
        #
        # Eight seconds has been enough here so far, and it is the same guess
        # that made `cycle` fail: on a host with no KVM the guest emulates
        # every instruction, and how long a terminal takes to map is a fact
        # about the machine rather than about the code. `cycle` hid a real bug
        # behind that timeout for as long as it took to notice.
        b"ask(b'spawn');"
        b"next((1 for _ in range(60) "
        b"if 'window ' in ask(b'list') or time.sleep(1)),0);"
        b"print('start',ask(b'workspace').strip());"
        b"print('sent',ask(b'send 2').strip());"
        b"time.sleep(1);"
        b"print('here',ask(b'list').replace(chr(10),'/').strip());"
        b"print('mark',ask(b'workspace').strip());"
        b"print('went',ask(b'workspace 2').strip());"
        b"time.sleep(1);"
        b"print('there',ask(b'list').replace(chr(10),'/').strip());"
        # And by the key, not just by the verb. 37 is Ctrl, 133 is Super and
        # 114 is Right, as X numbers them -- evdev plus eight. This is the
        # path a person actually uses, and it is a different path: the verb
        # calls the compositor's own method, the chord has to survive the
        # keymap, the modifier state and the shortcut table first.
        b"print('keyed',ask(b'key 37+133+114').strip());time.sleep(1);"
        b"print('afterkey',ask(b'workspace').strip());"
        b"os.unlink(a)\""
    )
    ok = run(
        qemu,
        command=(
            b"K=STARX-WORKSPACE; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"O=$(runuser -u starx -- env XDG_RUNTIME_DIR=/run/starx " + probe +
            b" 2>&1); "
            # Sent away: gone from the workspace it was on, and the one it went
            # to marked as holding something.
            b"echo \"$O\" | grep -q 'here .*workspace-2' && G=yes || G=no; "
            b"echo \"$O\" | grep -q 'mark workspace 1 01' && M=yes || M=no; "
            # And found again: on the second workspace it is an ordinary window.
            b"echo \"$O\" | grep -qE 'there .*(focused|normal)' && B=yes || B=no; "
            # Ctrl+Super+Right from the second workspace lands on the third.
            b"echo \"$O\" | grep -q 'afterkey workspace 3' && Y=yes || Y=no; "
            b'[ "$G$M$B$Y" = yesyesyesyes ] && S=OK || S=FAIL; '
            b"echo $K $S sent=$G marked=$M back=$B keyed=$Y "
            b"said=$(echo \"$O\" | tr '\\n' '|' | cut -c1-260)"
        ),
        started=b"STARX-WORKSPACE",
        finished=b"STARX-WORKSPACE OK",
        failed=b"STARX-WORKSPACE FAIL",
        timeout=420,
    )
elif MODE == "snap":
    # Throw a window at the side of the screen and see where it lands.
    #
    # `Super`+arrows have snapped a window to a half since M8, but dragging one
    # against an edge did nothing -- the release simply dropped the drag. This
    # is the check for the gesture people actually reach for.
    #
    # Driven with the socket's `drag` verb, which exists because of this: a
    # `click` is a press and a release with nothing between them, so there was
    # no way to script carrying a window anywhere. What that verb does not
    # cover is the branch that decides a Super+left-button press *starts* a
    # drag; what it does cover is every line after that, including the edge
    # arithmetic and the mapping, which is where a fault would live.
    #
    # Three throws, and the third matters as much as the first two: a drag that
    # ends in open ground has to leave the window where it was put. A snap that
    # fires on every release would pass a check that only ever tested edges.
    probe = (
        b"python3 -c \"import glob,os,re,socket,sys,time;"
        b"c=sorted(glob.glob('/run/starx/*-ctl')+glob.glob('/run/user/*/*-ctl'));"
        b"c or sys.exit('no ctl socket');"
        b"a='/run/starx/probe-%d' % os.getpid();"
        b"s=socket.socket(socket.AF_UNIX,socket.SOCK_DGRAM);"
        # Twenty, not six. Six is a bet that the compositor will be scheduled
        # within six seconds, and under TCG on a busy host it is a bet that
        # loses -- a lost one raises socket.timeout out of `ask` and the whole
        # probe dies with a traceback where a result should be. `cycle` learned
        # this first and says so at length.
        b"s.bind(a);s.settimeout(20);"
        b"ask=lambda m:(s.sendto(m.encode(),c[-1]),s.recv(65536).decode())[1];"
        # Wait for a screen before asking about one. The control socket is bound
        # seconds into boot and the display can be a minute behind it, so
        # `display` answers `no outputs` for as long as that takes -- and a
        # screen of 0x0 puts every drag below at the origin.
        b"[0 for _ in range(90) if 'output ' not in ask('display') "
        b"and not time.sleep(2)];"
        b"d=ask('display');"
        b"m=re.search(r'(\\d+)x(\\d+)',d);"
        b"W,H=(int(m.group(1)),int(m.group(2))) if m else (0,0);"
        b"print('screen',W,H);"
        b"ask('spawn');"
        b"win=lambda:[l for l in ask('list').split(chr(10)) "
        b"if l.startswith('window ')];"
        b"r=lambda l:[int(v) for v in l.split()[2:6]];"
        # Wait for the window rather than sleeping seven seconds at it.
        b"[0 for _ in range(60) if not win() and not time.sleep(1)];"
        b"time.sleep(2);"
        b"w=win();"
        b"w or sys.exit('no window opened');"
        b"x,y,ww,hh=r(w[0]);"
        b"print('opened',x,y,ww,hh);"
        # Grab well inside the window so the press lands on it, and let go one
        # pixel from the edge -- which is where a pointer clamped to the output
        # ends up when somebody shoves the mouse left.
        b"ask('drag %d %d 1 %d' % (x+ww//2,y+hh//2,H//2));time.sleep(2);"
        b"print('left',*r(win()[0]));"
        b"x,y,ww,hh=r(win()[0]);"
        b"ask('drag %d %d %d %d' % (x+ww//2,y+hh//2,W-2,H//2));time.sleep(2);"
        b"print('right',*r(win()[0]));"
        b"x,y,ww,hh=r(win()[0]);"
        b"ask('drag %d %d %d 1' % (x+ww//2,y+hh//2,W//2));time.sleep(2);"
        b"print('top',*r(win()[0]));"
        b"x,y,ww,hh=r(win()[0]);"
        # Off the top edge and into open ground. Two things at once, and both
        # are the point: dropping away from every edge must not snap, and
        # dragging a window that IS snapped has to hand it back the size it
        # chose for itself. Away from the centre on purpose -- a maximised
        # window's middle is the screen's middle, so the obvious target made
        # this a drag of zero pixels that proved nothing.
        b"ask('drag %d %d %d %d' % (x+ww//2,y+hh//2,W//2-220,H//2+140));time.sleep(2);"
        b"print('middle',*r(win()[0]));"
        b"x,y,ww,hh=r(win()[0]);"
        # And a corner, which is a quarter rather than a half. Forty pixels
        # down the left edge: hard against the side, and well inside the
        # corner's reach along it.
        b"ask('drag %d %d 1 40' % (x+ww//2,y+hh//2));time.sleep(2);"
        b"print('corner',*r(win()[0]));"
        b"os.unlink(a)\""
    )
    ok = run(
        qemu,
        command=(
            b"K=STARX-SNAP; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; sleep 2; done; "
            b"O=$(runuser -u starx -- env XDG_RUNTIME_DIR=/run/starx " + probe + b" 2>&1); "
            b"W=$(echo \"$O\" | awk '/^screen /{print $2}'); "
            b"H=$(echo \"$O\" | awk '/^screen /{print $3}'); "
            b"LX=$(echo \"$O\" | awk '/^left /{print $2}'); "
            b"LW=$(echo \"$O\" | awk '/^left /{print $4}'); "
            b"RX=$(echo \"$O\" | awk '/^right /{print $2}'); "
            b"TW=$(echo \"$O\" | awk '/^top /{print $4}'); "
            b"OW=$(echo \"$O\" | awk '/^opened /{print $4}'); "
            b"OH=$(echo \"$O\" | awk '/^opened /{print $5}'); "
            b"MX=$(echo \"$O\" | awk '/^middle /{print $2}'); "
            b"MW=$(echo \"$O\" | awk '/^middle /{print $4}'); "
            b"MH=$(echo \"$O\" | awk '/^middle /{print $5}'); "
            b"CX=$(echo \"$O\" | awk '/^corner /{print $2}'); "
            b"CY=$(echo \"$O\" | awk '/^corner /{print $3}'); "
            b"CW=$(echo \"$O\" | awk '/^corner /{print $4}'); "
            b"CH=$(echo \"$O\" | awk '/^corner /{print $5}'); "
            # Half, within a pixel: an odd width gives the right half the
            # spare column, which is arithmetic and not a fault.
            b"HALF=$(( ${W:-0} / 2 )); "
            b'L=no; [ "${LX:-9}" = 0 ] && [ -n "$LW" ] '
            b'&& [ $(( LW > HALF - 2 ? LW - HALF : HALF - LW )) -le 2 ] && L=yes; '
            b'R=no; [ -n "$RX" ] '
            b'&& [ $(( RX > HALF ? RX - HALF : HALF - RX )) -le 2 ] && R=yes; '
            b'T=no; [ -n "$TW" ] && [ "$TW" = "${W:-0}" ] && T=yes; '
            # Dropped in open ground after being maximised: no snap fires, and
            # the window is the size it opened at. Both halves matter. Only
            # "not half the screen" would pass on a window still filling it,
            # which is exactly what used to happen; only "the right size" would
            # pass on a snap that happened to guess it.
            b'M=no; [ -n "$MW" ] && [ "$MW" != "$HALF" ] && [ "${MX:-0}" != 0 ] '
            b'&& [ -n "$OW" ] && [ $(( MW > OW ? MW - OW : OW - MW )) -le 2 ] '
            b'&& [ -n "$MH" ] && [ -n "$OH" ] '
            b'&& [ $(( MH > OH ? MH - OH : OH - MH )) -le 2 ] && M=yes; '
            # The top-left quarter: at the origin, half wide, and shorter than
            # a half-snap would be. The height is the field that says
            # "quarter" rather than "left half that happened to start at the
            # top of the screen".
            b'Q=no; [ "${CX:-9}" = 0 ] && [ "${CY:-9}" = 0 ] && [ -n "$CW" ] '
            b'&& [ $(( CW > HALF ? CW - HALF : HALF - CW )) -le 2 ] '
            b'&& [ -n "$CH" ] && [ "$CH" -lt $(( ${H:-0} / 2 + 8 )) ] && Q=yes; '
            b'[ "$L$R$T$M$Q" = yesyesyesyesyes ] && S=OK || S=FAIL; '
            b"echo $K $S screen=${W}x${H} left=${LX:-?}/${LW:-?} right=${RX:-?} "
            b"top=${TW:-?} loose=${MX:-?}/${MW:-?}x${MH:-?} opened=${OW:-?}x${OH:-?} "
            b"corner=${CX:-?},${CY:-?} ${CW:-?}x${CH:-?} half=$HALF "
            b"said=$(echo \"$O\" | tr '\\n' '|' | cut -c1-140)"
        ),
        started=b"STARX-SNAP",
        finished=b"STARX-SNAP OK",
        failed=b"STARX-SNAP FAIL",
        timeout=420,
    )
elif MODE == "cycle":
    # Alt+Tab, both ways.
    #
    # Three windows, because two cannot tell a cycle from a toggle: with two
    # open, next and previous are the same window, and a backward step that
    # quietly went forward would pass.
    #
    # The assertion is a round trip rather than an order. Which window comes
    # next is the compositor's business and depends on how the stack happens to
    # be arranged; what a person relies on is that Shift+Alt+Tab puts back what
    # Alt+Tab took. That holds whatever the order is, and it is exactly what
    # breaks when the backward path is written as a second forward path.
    #
    # Driven by the key rather than by a verb, because cycling has no verb: the
    # chord is the only way in, and it has to survive the keymap, the modifier
    # state and the shortcut table -- which is where Shift+Tab stops being Tab
    # and becomes ISO_Left_Tab.
    #
    # This found a real fault, and not the one it looks like it is for. It
    # reported `forward=yes back=no`, which reads as the backward path being
    # written as a second forward path -- the thing the round trip above exists
    # to catch. Both directions were correct. `list` reports focus from a value
    # the compositor caches, and the compositor refreshed that cache *after*
    # reading the control socket, so a query arriving in the same pass as a
    # focus change was told where focus had been a moment earlier. On a quick
    # guest that race is rarely lost; under TCG emulation, where passes are
    # sparse, it was lost almost every time.
    #
    # Two things came out of it. The compositor refreshes before answering as
    # well as after, and the reads below take a settled value rather than one
    # sample after a fixed sleep. Either alone would probably have hidden it
    # again.
    #
    # Before that it failed with an empty probe for want of a long enough
    # timeout, and the emptiness was read as the host being busy. It was, and
    # the check was also telling the truth about a bug. Fixing the fragility is
    # what let it be heard.
    probe = (
        b"python3 -c \"import glob,os,socket,sys,time;"
        b"c=sorted(glob.glob('/run/starx/*-ctl')+glob.glob('/run/user/*/*-ctl'));"
        b"c or sys.exit('no ctl socket');"
        b"a='/run/starx/cyc-%d' % os.getpid();"
        b"s=socket.socket(socket.AF_UNIX,socket.SOCK_DGRAM);"
        # Twenty seconds, not eight. This mode starts three terminals, which
        # is the heaviest thing any check here asks for, and on a host that is
        # busy the compositor can be descheduled long enough to miss a tighter
        # deadline. A timeout kills the probe outright, so the whole mode then
        # reports `windows= forward=no back=no saw=//` -- an empty result that
        # reads like a broken compositor rather than a slow one.
        b"s.bind(a);s.settimeout(20);"
        b"ask=lambda m:(s.sendto(m,c[-1]),s.recv(65536).decode())[1];"
        # Whichever window says it is focused, read out of `list` rather than
        # tracked here: the compositor is the one that knows, and a check that
        # keeps its own idea of focus is testing its own bookkeeping.
        b"who=lambda:next((p[1] for p in (l.split() for l in "
        b"ask(b'list').split(chr(10))) if len(p)>6 and p[6]=='focused'),'none');"
        # Read it more than once and take the settled answer.
        #
        # `list` reports focus from a value the compositor caches, and that
        # cache is refreshed at a fixed point in the event loop -- so a query
        # can arrive in the same pass as the change it is asking about and get
        # the previous answer. On a guest fast enough that hardly ever
        # happens; under TCG emulation, where passes are sparse, it decides
        # the result. This asks six times over about two seconds and takes the
        # last, which does not assume what the answer should be.
        b"settle=lambda:[(time.sleep(0.4),who())[1] for _ in range(6)][-1];"
        b"n=lambda:ask(b'list').count('window ');"
        # Wait for each terminal to map, rather than sleeping a fixed six
        # seconds and hoping.
        #
        # It used to be `[(ask(b'spawn'), time.sleep(6)) for i in range(3)]`,
        # and it failed on a machine that was busy with something else --
        # reporting `windows= forward=no back=no saw=//`, which is what an
        # empty probe looks like and reads like a broken compositor rather
        # than a slow one. Starting three terminals is the heaviest thing any
        # mode here does, and six seconds each is a guess about a machine
        # nobody has met.
        #
        # Written as an expression because this whole probe is a `python3 -c`
        # one-liner typed over a serial console, where a real newline submits
        # the line: `or` short-circuits, so once the count has caught up the
        # generator yields and `next` stops, and until then `time.sleep`
        # returns None and it goes round again. Forty seconds a window -- the
        # bound is there to fail eventually, not to be tight.
        b"w=lambda k:next((1 for _ in range(80) if n()>=k or time.sleep(0.5)),0);"
        b"[(ask(b'spawn'),w(i+1)) for i in range(3)];"
        b"print('windows',n());"
        b"print('one',settle());"
        # 64 is Alt, 23 is Tab, 50 is Shift -- evdev plus eight.
        b"ask(b'key 64+23');print('two',settle());"
        b"ask(b'key 50+64+23');print('three',settle());"
        b"os.unlink(a)\""
    )
    ok = run(
        qemu,
        command=(
            b"K=STARX-CYCLE; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"O=$(runuser -u starx -- env XDG_RUNTIME_DIR=/run/starx " + probe +
            b" 2>&1); "
            b"N=$(echo \"$O\" | grep -m1 '^windows ' | awk '{print $2}'); "
            b"A=$(echo \"$O\" | grep -m1 '^one ' | awk '{print $2}'); "
            b"B=$(echo \"$O\" | grep -m1 '^two ' | awk '{print $2}'); "
            b"C=$(echo \"$O\" | grep -m1 '^three ' | awk '{print $2}'); "
            b'[ "$N" = 3 ] && W=yes || W=no; '
            # Forward has to move. An unbound chord and a bound one that does
            # nothing are the same thing from out here otherwise.
            b'[ -n "$A" ] && [ "$A" != none ] && [ "$A" != "$B" ] '
            b"&& F=yes || F=no; "
            b'[ -n "$C" ] && [ "$C" = "$A" ] && R=yes || R=no; '
            # And the tool the image ships for this, run rather than found:
            # starxctl is a python script, and `command -v` says nothing about
            # whether there is an interpreter under it or whether it parses.
            b"D=$(dirname $(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null "
            b"| head -1)); "
            b"H=$(runuser -u starx -- env XDG_RUNTIME_DIR=$D "
            b"starxctl help 2>&1 | grep -c '^workspace'); "
            b'[ "$H" -ge 1 ] && T=yes || T=no; '
            b'[ "$W$F$R$T" = yesyesyesyes ] && S=OK || S=FAIL; '
            b"echo $K $S windows=$N forward=$F back=$R starxctl=$T "
            b"saw=$A/$B/$C"
        ),
        started=b"STARX-CYCLE",
        finished=b"STARX-CYCLE OK",
        failed=b"STARX-CYCLE FAIL",
        timeout=480,
    )
elif MODE == "switch":
    # The Alt+Tab card: on screen while Alt is held, gone when it is let go.
    #
    # Cycling itself is `cycle`, which reads focus off the control socket and
    # never looks at the screen. The card cannot be checked that way -- it is
    # not state anything can be asked for, it is a surface that exists for as
    # long as a key is down. Which is also why it needs `hold` and `release`:
    # `key 64+23` is a whole keystroke, down and back up, and a card that only
    # exists between those two halves is invisible to it. The gesture had to
    # become expressible before it could be checked.
    #
    # One window, deliberately. With two, Alt+Tab raises the other one and the
    # screen after the release is a different picture from the screen before --
    # so "the card went away" and "a different window came forward" would be
    # the same measurement. With one, the only thing that can change is the
    # card.
    at = b"runuser -u starx -- env XDG_RUNTIME_DIR=$D "
    ok = run(
        # The ISO, not the disk. Most modes here boot whatever was installed
        # last, which is a system built at some earlier time -- and the first
        # run of this check spent three minutes proving that a compositor with
        # no switcher in it does not draw one.
        qemu + ["-cdrom", ISO, "-boot", "d"],
        command=(
            b"K=STARX-SWITCH; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"D=$(dirname $(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null "
            b"| head -1)); " + READY + PICK +
            SHOT +
            b"" + at + b"starxctl spawn >/dev/null 2>&1; "
            # Wait for the window rather than sleeping at it.
            b"for i in $(seq 40); do " + at + b"starxctl list 2>/dev/null "
            b"| grep -q '^window ' && break; sleep 1; done; sleep 3; "
            b"shot /tmp/s0.png; "
            b"Z=$(python3 /tmp/pick.py /tmp/s0.png 2>/dev/null | grep '^size'); "
            b"W=$(echo $Z | awk '{print $2}'); H=$(echo $Z | awk '{print $3}'); "
            b'[ -n "$W" ] && [ -n "$H" ] && SZ=yes || SZ=no; '
            # The card for one window is 132x132 and unanchored layer surfaces
            # are centred, so its corner is the middle of the screen less 66.
            b'CX=$(( ${W:-0}/2 - 66 )); CY=$(( ${H:-0}/2 - 66 )); '
            # Two points on the card and one well off it. The first two are the
            # accent fill of the selected tile and the row its title sits on;
            # the third is far enough left to be outside a card of any width
            # this list can produce, and is there to say that the card appeared
            # rather than that the whole screen changed.
            #
            # Neither of the first two is the exact middle of the screen: that
            # is where the pointer sits, the pointer is drawn over everything,
            # and a sample there reads the same cursor in every frame.
            b'PTS="$((CX+30)) $((CY+40)) $((CX+66)) $((CY+100)) '
            b'$(( ${W:-0}/2 - 460 )) $(( ${H:-0}/2 ))"; '
            b"pick() { python3 /tmp/pick.py $1 $PTS 2>/dev/null "
            b"| awk '/^pixel/{print $4+$5+$6}'; }; "
            b"pick /tmp/s0.png > /tmp/s0.txt; "
            # Alt down, Tab tapped, Alt still down.
            b"" + at + b"starxctl 'hold 64' > /tmp/sk.txt 2>&1; sleep 1; "
            b"" + at + b"starxctl 'key 23' >> /tmp/sk.txt 2>&1; sleep 4; "
            # What the compositor thinks, before the photograph asks what is on
            # the screen. A card that never appears is otherwise one symptom
            # for two faults -- a chord that never fired, and a message the
            # shell never drew -- and this separates them.
            b"SW=$(" + at + b"starxctl switcher 2>&1 | grep -m1 '^switcher' "
            b"| tr ' ' '-'); "
            b"shot /tmp/s1.png; pick /tmp/s1.png > /tmp/s1.txt; "
            b"" + at + b"starxctl 'release 64' >> /tmp/sk.txt 2>&1; sleep 4; "
            b"SW2=$(" + at + b"starxctl switcher 2>&1 | grep -m1 '^switcher' "
            b"| tr ' ' '-'); "
            b"shot /tmp/s2.png; pick /tmp/s2.png > /tmp/s2.txt; "
            # Largest change over the two points on the card, and the change at
            # the point off it, each between the frames that matter.
            b"d() { paste $1 $2 | sed -n \"$3\" | awk "
            b"'{d=$1-$2; if(d<0)d=-d; if(d>m)m=d} END{print m+0}'; }; "
            b"UP=$(d /tmp/s0.txt /tmp/s1.txt '1,2p'); "
            b"BACK=$(d /tmp/s0.txt /tmp/s2.txt '1,2p'); "
            b"OFF=$(d /tmp/s0.txt /tmp/s1.txt '3p'); "
            b"N=$(grep -c . /tmp/s1.txt); "
            # Forty is the threshold `panels` uses against the same ground and
            # for the same reason: above what a panel's plain background is
            # worth, below what anything drawn on one is worth.
            b'A=no; [ -n "$UP" ] && [ "$UP" -gt 40 ] && A=yes; '
            # Eight, not zero: the compositor redraws the frame either way and
            # a rounded corner can land a fraction differently.
            b'B=no; [ -n "$BACK" ] && [ "$BACK" -le 8 ] && B=yes; '
            b'C=no; [ -n "$OFF" ] && [ "$OFF" -le 8 ] && C=yes; '
            b'[ "${N:-0}" = 3 ] && R=yes || R=no; '
            # The compositor has to have opened one while Alt was down and
            # closed it when Alt came up. Asserted rather than merely reported:
            # a card drawn from a switcher that was never open would be a card
            # drawn from nothing.
            b'E=no; case "$SW" in switcher-0-of-1) E=yes;; esac; '
            b'G=no; [ "$SW2" = switcher-off ] && G=yes; '
            b'[ "$A$B$C$E$G$R$SZ" = yesyesyesyesyesyesyes ] && S=OK || S=FAIL; '
            b"echo $K $S size=${W:-?}x${H:-?} at=$CX,$CY up=$UP back=$BACK "
            b"off=$OFF held-said=${SW:-?} after-said=${SW2:-?} points=$N "
            b"before=$(tr '\n' '/' < /tmp/s0.txt) "
            b"held=$(tr '\n' '/' < /tmp/s1.txt) "
            b"after=$(tr '\n' '/' < /tmp/s2.txt) "
            b"keys=$(tr '\n' '|' < /tmp/sk.txt | cut -c1-120)"
        ),
        started=b"STARX-SWITCH",
        finished=b"STARX-SWITCH OK",
        failed=b"STARX-SWITCH FAIL",
        timeout=600,
    )
elif MODE == "selftest":
    # The harness, checked without a VM.
    #
    # Everything else here is an assertion about Starx. This is an assertion
    # about the thing making the assertions, and it exists because the harness
    # has now produced two wrong answers of its own: a screenshot asked for
    # once and never re-asked, reported as a missing bar; and a command longer
    # than a terminal line, reported as a compositor that said nothing.
    #
    # Both were found by reading a log for an hour. Both would have been found
    # in a second by the checks below, which need no guest and take no time.
    fails = []

    def claim(ok, what):
        print(("  ok   " if ok else "  FAIL ") + what)
        if not ok:
            fails.append(what)

    # 1. A long command survives the trip.
    class Fake:
        def __init__(self):
            self.buf = b""

        def write(self, b):
            self.buf += b

        def flush(self):
            pass

    # Something shaped like a real one, not a run of the same byte: these
    # commands are repetitive, but they are not *that* repetitive, and a
    # compression claim measured on 6900 x's would be a claim about nothing.
    at = b"runuser -u starx -- env XDG_RUNTIME_DIR=$D starxctl "
    cmd = b"K=STARX-SELF; " + b"".join(
        at + b"'thing %d' >/dev/null 2>&1; sleep 1; V%d=$(%slist "
        b"| awk '$7==\"focused\"{print $%d}'); " % (i, i, at, i % 9 + 1)
        for i in range(40)
    ) + b"; echo done"
    f = Fake()
    offer(f, cmd, b"STARX-SELF")
    lines = f.buf.split(b"\n")
    longest = max(len(x) for x in lines)
    claim(longest < 4090, f"no line typed at the guest exceeds the tty limit ({longest})")
    packed = b"".join(re.findall(rb"printf %s (\S+) >>", f.buf))
    got = zlib.decompress(base64.b64decode(packed))
    claim(got == cmd, "a long command arrives byte for byte")
    claim(b"M=STARX-SELF; " in f.buf and b"echo $M; . /tmp/cmd.sh" in f.buf,
          "the start marker is spoken, so the command is not typed eight times")
    # The guest counts the bytes it got. Without this a command that arrives
    # short runs anyway, and the mode times out looking like a dead machine
    # rather than saying what happened.
    claim(("[ \"$C\" = \"%d\" ]" % len(cmd)).encode() in f.buf,
          "the guest checks the command arrived whole")
    claim(b"|| echo $M FAIL the command did not arrive whole" in f.buf,
          "and says so, in a line this harness reads as a failure")
    # And the marker is never typed in a form `run` would read as one.
    #
    # The terminal echoes what is typed at it and `run` scans everything
    # that comes back, so a literal "<marker> FAIL" in the command text
    # is a failure reported before the command has run.
    claim(b"STARX-SELF FAIL" not in f.buf,
          "the failure marker is assembled by the guest, not typed at it")
    # Compression is what keeps the number of lines small enough to pace.
    claim(len(packed) < len(cmd) // 3,
          f"packing shrinks the command ({len(cmd)} -> {len(packed)} bytes)")

    # 2. A short one still goes straight in, unchanged.
    g = Fake()
    offer(g, b"echo hi", b"M")
    claim(g.buf == b"\necho hi\n", "a short command is typed as it always was")

    # 3. Every mode that photographs the screen uses the patient helper.
    #
    # `bar` did not. It asked once, waited forty seconds and reported a bar
    # that was not drawn -- when the bar was drawn and the photograph had not
    # arrived. Eight other modes already had the fix; this is what stops there
    # being a tenth.
    src = open(os.path.abspath(__file__), encoding="utf-8").read()
    for m in re.finditer(r'elif MODE == "(\w+)":', src):
        name = m.group(1)
        nxt = src.find("elif MODE ==", m.end())
        body = src[m.end(): nxt if nxt > 0 else len(src)]
        if "shot /tmp/" in body:
            claim("SHOT +" in body, f"{name} takes its photographs patiently")
        # 4. And every mode that boots the ISO waits for an answer, not for a
        #    socket file. The socket is bound about two seconds into a boot and
        #    cannot be answered for another forty.
        if '"-cdrom", ISO' in body and "starxctl" in body:
            claim("READY +" in body, f"{name} waits for the compositor to answer")
        # And `READY` says `$K READY-TIMEOUT` when it gives up, so the marker
        # has to have been set before it. Without this the line reads
        # ` READY-TIMEOUT after 180s`, which is a sentence with no mode in it
        # and no way to tell which check printed it.
        if "READY +" in body:
            k = body.find("K=STARX-")
            claim(k >= 0 and k < body.find("READY +"),
                  f"{name} names itself before anything can report a timeout")
        # 5. And no mode redirects its report into a variable.
        #
        #    `focus=$F0->$F1` looks like an arrow and is a redirection: the
        #    verdict is written to a file named by $F1 and the console gets
        #    nothing -- the mode reaches its last step and prints no result,
        #    which is what a dead guest prints too. Every deliberate redirect
        #    in this file names a literal path, so a `>` aimed at an expansion
        #    is an accident every time.
        #
        #    Quoting would make it legal, and this does not accept quoting.
        #    A rule that says "unless it is quoted" is one a reader has to
        #    re-derive at every arrow; "no > in a report field" is one they
        #    can obey without thinking. Write the two values as two fields.
        #
        #    Comments stripped first, because the note explaining this rule
        #    contains the very mistake it describes.
        code = "\n".join(l for l in body.split("\n")
                         if not l.lstrip().startswith("#"))
        stray = re.findall(r"[^<>&\d]>\s*\$\{?\w", code)
        claim(not stray,
              f"{name} sends its report to the console, not to a file named "
              f"by a variable")

    print("selftest: %d failed" % len(fails))
    ok = not fails

elif MODE == "overview":
    # Super+W: every window on the workspace at once, small enough to see
    # together, and a click picks one.
    #
    # Three claims, and only the first is about the compositor answering:
    #
    #   1. It says it opened, and says where it put each window.
    #   2. The screen agrees. A preview is drawn where the report says the
    #      window went, and the wallpaper behind the grid is *darker* than it
    #      was -- a directional claim, not merely "the screen changed", because
    #      the screen changing is what a crash looks like too.
    #   3. Picking a tile lands on that window. Which is the whole point: an
    #      overview you cannot choose from is a screensaver.
    #
    # And one that the first three would pass without: closing it puts the
    # desktop back. A mode that can be entered and not left is worse than one
    # that does not exist, and the samples for it are the same three points, so
    # it costs one more photograph.
    #
    # Two windows, so the grid has more than one cell and "pick the other one"
    # is a question with an answer.
    at = b"runuser -u starx -- env XDG_RUNTIME_DIR=$D "
    ok = run(
        # The ISO. Every mode that boots a bare `qemu` gets whatever was
        # installed last, which has cost this project three investigations --
        # one of them a check for a feature reporting, correctly, that a binary
        # built five minutes later did not have it.
        qemu + ["-cdrom", ISO, "-boot", "d"],
        command=(
            b"K=STARX-OVER; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"D=$(dirname $(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null "
            b"| head -1)); " + READY + PICK + SHOT +
            # Two windows, waited for rather than slept at.
            b"" + at + b"starxctl spawn >/dev/null 2>&1; "
            b"for i in $(seq 40); do [ $(" + at + b"starxctl list 2>/dev/null "
            b"| grep -c '^window ') -ge 1 ] && break; sleep 1; done; "
            b"" + at + b"starxctl spawn >/dev/null 2>&1; "
            b"for i in $(seq 40); do [ $(" + at + b"starxctl list 2>/dev/null "
            b"| grep -c '^window ') -ge 2 ] && break; sleep 1; done; sleep 4; "
            # Say where it has got to, at every step.
            #
            # This mode failed twice with no output at all and a 1800-second
            # timeout, which says only "it did not finish" -- and the same
            # nothing is printed by a guest that crashed, a command that was
            # truncated, and a step that blocks forever. The script runs to the
            # end when run by hand, so the difference is somewhere in here, and
            # the cheapest way to find out which line is to have it say so.
            #
            # `$K@step`, not `$K step`: `run` watches for `$K OK` and `$K FAIL`
            # and neither can begin with an @.
            b'say() { echo "$K@$1"; }; say ready; '
            b"foc() { " + at + b"starxctl list 2>/dev/null "
            b"| awk '$7==\"focused\"{print $2}' | head -1; }; "
            b"F0=$(foc); say focus-read; "
            b"shot /tmp/o0.png; say shot0; "
            # Open it, and keep what it said about where things went.
            b"" + at + b"starxctl 'overview on' > /tmp/ov.txt 2>&1; sleep 3; "
            b"say opened; "
            b"N=$(awk '/^overview /{print $4}' /tmp/ov.txt); "
            b"SEL=$(awk '/^overview /{print $2}' /tmp/ov.txt); "
            b"TL=$(grep -c '^tile ' /tmp/ov.txt); "
            # The middle of each preview, from the rect the compositor
            # reported -- not from a rect this check worked out for itself,
            # which would be a second implementation of the layout and would
            # agree with the first right up until one of them was wrong.
            b"P1=$(awk '$1==\"tile\" && $2==\"0\"{print $9+$11/2, $10+$12/2}' "
            b"/tmp/ov.txt); "
            b"P2=$(awk '$1==\"tile\" && $2==\"1\"{print $9+$11/2, $10+$12/2}' "
            b"/tmp/ov.txt); "
            # And a corner of the wallpaper, outside every cell: the margin is
            # 44 logical pixels and the grid is centred inside that, so six
            # pixels in from the bottom-left is ground in both pictures.
            b"Z=$(python3 /tmp/pick.py /tmp/o0.png 2>/dev/null | grep '^size'); "
            b"W=$(echo $Z | awk '{print $2}'); H=$(echo $Z | awk '{print $3}'); "
            b'[ -n "$W" ] && [ -n "$H" ] && SZ=yes || SZ=no; '
            b'P3="6 $(( ${H:-800} - 6 ))"; '
            b'PTS="$P1 $P2 $P3"; '
            b"pick() { python3 /tmp/pick.py $1 $PTS 2>/dev/null "
            b"| awk '/^pixel/{print $4+$5+$6}'; }; "
            b"pick /tmp/o0.png > /tmp/o0.txt; say picked0; "
            b"shot /tmp/o1.png; say shot1; pick /tmp/o1.png > /tmp/o1.txt; "
            b"say picked1; "
            # Move the selection to the other window and go there.
            b"" + at + b"starxctl 'overview sel 1' >/dev/null 2>&1; sleep 1; "
            b"" + at + b"starxctl 'overview pick' >/dev/null 2>&1; sleep 4; "
            b"F1=$(foc); say chosen; "
            # `overview` on its own only asks -- and asking has to be free of
            # side effects or this line would reopen the thing it is checking
            # is closed. `grep`, not `head -1`: starxctl prints what it sent
            # before it prints the answer.
            b"OFFSAID=$(" + at + b"starxctl overview 2>&1 "
            b"| grep -m1 '^overview' | tr ' ' '-'); "
            b"" + at + b"starxctl 'overview off' >/dev/null 2>&1; sleep 3; "
            b"shot /tmp/o2.png; say shot2; pick /tmp/o2.png > /tmp/o2.txt; "
            b"say picked2; "
            # Is the compositor still there, and did it say why not?
            #
            # `overview on` came back "no answer" on a run where the
            # screenshot before it worked and every screenshot after it did
            # not -- which is a compositor that stopped. A socket that does
            # not answer looks the same whether the process died, wedged, or
            # declined; these two fields tell those apart, and cost nothing
            # on a run that passes.
            #
            # `starx-composit`, not the whole name: comm is capped at fifteen
            # characters, so the sixteen-character binary is stored one short
            # and an exact pattern never matches.
            b"ALIVE=$(pgrep -c starx-composit 2>/dev/null); "
            b"CRASH=$(journalctl -t starx --no-pager 2>/dev/null "
            b"| grep -iE 'panick|fatal|assertion' | tail -1 | tr ' ' '_' "
            b"| cut -c1-160); "
            b"d() { paste $1 $2 | sed -n \"$3\" | awk "
            b"'{d=$1-$2; if(d<0)d=-d; if(d>m)m=d} END{print m+0}'; }; "
            # Signed, for the dim: darker is the claim, and `changed` would be
            # satisfied by the wallpaper getting brighter, which would mean
            # something else entirely had happened.
            b"g() { paste $1 $2 | sed -n \"$3\" | awk '{print $1-$2}'; }; "
            b"UP=$(d /tmp/o0.txt /tmp/o1.txt '1,2p'); "
            b"DIM=$(g /tmp/o0.txt /tmp/o1.txt '3p'); "
            b"BACK=$(d /tmp/o0.txt /tmp/o2.txt '1,3p'); "
            b"NP=$(grep -c . /tmp/o1.txt); "
            # Forty is the threshold `panels` and `switch` use against the same
            # ground and for the same reason: above what a plain panel
            # background is worth, below what anything drawn on one is worth.
            b'A=no; [ -n "$UP" ] && [ "$UP" -gt 40 ] && A=yes; '
            # Three channels summed, so thirty is ten levels each -- small
            # against a 55% black sheet and large against noise.
            b'B=no; [ -n "$DIM" ] && [ "$DIM" -gt 30 ] && B=yes; '
            b'C=no; [ -n "$BACK" ] && [ "$BACK" -le 8 ] && C=yes; '
            b'E=no; [ "${N:-0}" = 2 ] && [ "${TL:-0}" = 2 ] && E=yes; '
            # The focus moved, and it moved because a tile was picked.
            b'G=no; [ -n "$F1" ] && [ "$F1" != "$F0" ] && G=yes; '
            b'J=no; [ "$OFFSAID" = overview-off ] && J=yes; '
            b'[ "${NP:-0}" = 3 ] && R=yes || R=no; '
            b'[ "$A$B$C$E$G$J$R$SZ" = yesyesyesyesyesyesyesyes ] '
            b"&& S=OK || S=FAIL; "
            b"journalctl -t starx --no-pager 2>/dev/null | tail -12; "
            b"echo $K $S size=${W:-?}x${H:-?} n=${N:-?} tiles=${TL:-?} "
            b"sel=${SEL:-?} up=$UP dim=$DIM back=$BACK points=$NP "
            # Two fields, not an arrow. `focus=$F0->$F1` reads as one and is
            # not: the `>` is a redirection, so the entire verdict went into a
            # file named after the focused window and the console saw nothing.
            # The mode ran to its last step and printed no result, which looks
            # exactly like a guest that died -- and cost a 1800-second timeout
            # to find. Quoting it would work and would leave the next reader
            # to notice the quotes matter; `selftest` bans the character.
            b"focus=${F0:-?} then=${F1:-?} shut-said=${OFFSAID:-?} "
            b"alive=${ALIVE:-?} crash=${CRASH:-none} "
            b"before=$(tr '\n' '/' < /tmp/o0.txt) "
            b"open=$(tr '\n' '/' < /tmp/o1.txt) "
            b"after=$(tr '\n' '/' < /tmp/o2.txt) "
            b"said=$(tr '\n' '|' < /tmp/ov.txt | cut -c1-150)"
        ),
        started=b"STARX-OVER",
        finished=b"STARX-OVER OK",
        failed=b"STARX-OVER FAIL",
        # Two windows spawned and waited for, three photographs, four PNGs
        # decoded in the guest. Under TCG that is not 900 seconds -- the first
        # run stopped at exactly 930 with the command still going, which is
        # the one failure mode this harness must not have, because a killed
        # check and a dead machine print the same nothing.
        timeout=1800,
    )
elif MODE == "resolution":
    # Picking a screen resolution, proved by the size of the picture.
    #
    # The Display page in Settings listed what the display supported and said,
    # in as many words, that switching needed a verb the compositor did not
    # have. This is that verb: `mode` lists what the connector offers and
    # `mode 1024x768` drives the screen at one of them.
    #
    # The assertion is the width and height of the compositor's own screenshot.
    # Nothing else here would do: `display` reports what the compositor believes
    # and would agree with itself if the mode set silently failed, and a pixel
    # sample says nothing about how big the frame is. A PNG that comes back
    # 1024 wide is a frame that was rendered 1024 wide.
    #
    # It puts the mode back afterwards. A check that leaves a machine at a
    # resolution nobody asked for is one that changes the thing the next check
    # measures.
    at = b"runuser -u starx -- env XDG_RUNTIME_DIR=$D "
    ok = run(
        qemu + ["-cdrom", ISO, "-boot", "d"],
        command=(
            b"K=STARX-RES; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"D=$(dirname $(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null "
            b"| head -1)); " + READY + PICK +
            SHOT +
            b"sleep 8; "
            b"" + at + b"starxctl mode 2>/dev/null | grep '^mode ' > /tmp/m.txt; "
            b"OFFERS=$(grep -c . /tmp/m.txt); "
            # The one it is on, and the first offered size that is not that.
            b"NOW=$(awk '/current/{print $2}' /tmp/m.txt | cut -d@ -f1 | head -1); "
            b"OTHER=$(awk '{print $2}' /tmp/m.txt | cut -d@ -f1 | sort -u "
            b'| grep -v "^${NOW:-none}$" | head -1); '
            b"shot /tmp/r0.png; "
            b"S0=$(python3 /tmp/pick.py /tmp/r0.png 2>/dev/null | awk "
            b"'/^size/{print $2\"x\"$3}'); "
            b'[ -n "$OTHER" ] && ' + at + b"starxctl \"mode $OTHER\" "
            b">/dev/null 2>&1; sleep 8; "
            b"shot /tmp/r1.png; "
            b"S1=$(python3 /tmp/pick.py /tmp/r1.png 2>/dev/null | awk "
            b"'/^size/{print $2\"x\"$3}'); "
            b'[ -n "$NOW" ] && ' + at + b"starxctl \"mode $NOW\" "
            b">/dev/null 2>&1; sleep 8; "
            b"shot /tmp/r2.png; "
            b"S2=$(python3 /tmp/pick.py /tmp/r2.png 2>/dev/null | awk "
            b"'/^size/{print $2\"x\"$3}'); "
            # More than one size to choose between, or there is nothing to
            # check. Said out loud rather than passed over: a display with one
            # mode makes this check meaningless, and a meaningless check that
            # reports OK is worse than one that reports why it could not run.
            b'A=no; [ "${OFFERS:-0}" -ge 1 ] && [ -n "$OTHER" ] && A=yes; '
            # The screen is the size that was asked for.
            b'B=no; [ -n "$S1" ] && [ "$S1" = "$OTHER" ] && B=yes; '
            # And it went back, so the frame really follows the request rather
            # than having been that size all along.
            b'C=no; [ -n "$S2" ] && [ "$S2" = "$NOW" ] && [ "$S1" != "$S2" ] && C=yes; '
            b'[ "$A$B$C" = yesyesyes ] && S=OK || S=FAIL; '
            b"echo $K $S offers=$OFFERS was=${NOW:-?} asked=${OTHER:-?} "
            b"saw=${S0:-?}/${S1:-?}/${S2:-?} "
            b"list=$(tr '\n' '|' < /tmp/m.txt | cut -c1-120)"
        ),
        started=b"STARX-RES",
        finished=b"STARX-RES OK",
        failed=b"STARX-RES FAIL",
        timeout=600,
    )
elif MODE == "centre":
    # The notification centre: what you missed, after the card has gone.
    #
    # `notify` proves a notification reaches the shell. This is the half after
    # that: five seconds later the card is gone, and until now so was every
    # trace of it. So the check posts one, waits past its life on screen, and
    # then opens the centre and looks.
    #
    # Waiting past the card is the point. Opening the centre while the toast is
    # still up would change the same corner of the screen either way, and the
    # measurement could not tell the panel from the card it replaced.
    at = b"runuser -u starx -- env XDG_RUNTIME_DIR=$D "
    ok = run(
        qemu + ["-cdrom", ISO, "-boot", "d"],
        command=(
            b"K=STARX-CENTRE; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"D=$(dirname $(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null "
            b"| head -1)); " + READY + PICK +
            SHOT +
            # One notification, then long enough for the card to expire. The
            # default life is five seconds; twenty is slack for a guest under
            # emulation, where nothing happens when it is asked to.
            b"B=$(ls -d /run/user/*/bus 2>/dev/null | head -1); "
            b"runuser -u starx -- env "
            b"DBUS_SESSION_BUS_ADDRESS=unix:path=${B:-/run/user/1000/bus} "
            b"notify-send 'Copy finished' 'A thing happened while you were out' "
            b">/dev/null 2>&1; sleep 20; "
            b"shot /tmp/c0.png; "
            b"Z=$(python3 /tmp/pick.py /tmp/c0.png 2>/dev/null | grep '^size'); "
            b"W=$(echo $Z | awk '{print $2}'); H=$(echo $Z | awk '{print $3}'); "
            b'[ -n "$W" ] && [ -n "$H" ] && SZ=yes || SZ=no; '
            # The panel is 340 wide in the top right corner, inset by the usual
            # margin. Two points inside it -- the title, and the Do Not Disturb
            # switch under it -- and one far away on the left, which says the
            # panel appeared rather than that the screen changed.
            b'PX=$(( ${W:-0} - 14 - 340 )); '
            b'PTS="$((PX+70)) 40 $((PX+60)) 74 200 $(( ${H:-0}/2 ))"; '
            b"pick() { python3 /tmp/pick.py $1 $PTS 2>/dev/null "
            b"| awk '/^pixel/{print $4+$5+$6}'; }; "
            b"pick /tmp/c0.png > /tmp/c0.txt; "
            b"" + at + b"starxctl centre > /tmp/ck.txt 2>&1; sleep 5; "
            b"shot /tmp/c1.png; pick /tmp/c1.png > /tmp/c1.txt; "
            # The same verb again closes it, which is the other half of a
            # toggle and the half that is easy to leave unwritten.
            b"" + at + b"starxctl centre >> /tmp/ck.txt 2>&1; sleep 5; "
            b"shot /tmp/c2.png; pick /tmp/c2.png > /tmp/c2.txt; "
            b"d() { paste $1 $2 | sed -n \"$3\" | awk "
            b"'{d=$1-$2; if(d<0)d=-d; if(d>m)m=d} END{print m+0}'; }; "
            b"UP=$(d /tmp/c0.txt /tmp/c1.txt '1,2p'); "
            b"BACK=$(d /tmp/c0.txt /tmp/c2.txt '1,2p'); "
            b"OFF=$(d /tmp/c0.txt /tmp/c1.txt '3p'); "
            b"N=$(grep -c . /tmp/c1.txt); "
            b'A=no; [ -n "$UP" ] && [ "$UP" -gt 40 ] && A=yes; '
            b'B2=no; [ -n "$BACK" ] && [ "$BACK" -le 8 ] && B2=yes; '
            b'C=no; [ -n "$OFF" ] && [ "$OFF" -le 8 ] && C=yes; '
            b'[ "${N:-0}" = 3 ] && R=yes || R=no; '
            b'[ "$A$B2$C$R$SZ" = yesyesyesyesyes ] && S=OK || S=FAIL; '
            b"echo $K $S size=${W:-?}x${H:-?} at=$PX up=$UP back=$BACK "
            b"off=$OFF points=$N "
            b"before=$(tr '\n' '/' < /tmp/c0.txt) "
            b"open=$(tr '\n' '/' < /tmp/c1.txt) "
            b"shut=$(tr '\n' '/' < /tmp/c2.txt) "
            b"said=$(tr '\n' '|' < /tmp/ck.txt | cut -c1-100)"
        ),
        started=b"STARX-CENTRE",
        finished=b"STARX-CENTRE OK",
        failed=b"STARX-CENTRE FAIL",
        timeout=600,
    )
elif MODE == "wallpaper":
    # Changing the wallpaper, proved on the screen rather than in a reply.
    #
    # The verb answering "plain" only says the compositor wrote a field down.
    # What matters is whether the frame changed, and the compositor can be
    # asked for the frame: `screenshot` writes the composited output to a PNG.
    # So this samples one pixel a tenth of the way into the top-left corner --
    # inside the capsule cluster, nowhere near the bar, and with no windows
    # open -- under the default wallpaper and then under the plain one.
    #
    # Bright then dark is the whole assertion. It fails if the verb is ignored,
    # if the texture is swapped but nothing is marked damaged, and if the
    # generator draws the same picture for every style.
    at = (b"runuser -u starx -- env XDG_RUNTIME_DIR=$D ")
    ok = run(
        qemu,
        command=(
            b"K=STARX-WALLPAPER; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"D=$(dirname $(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null "
            b"| head -1)); " + PICK +
            SHOT +
            b"" + at + b"starxctl 'wallpaper capsules' >/dev/null 2>&1; sleep 2; "
            b"shot /tmp/wa.png; "
            # Every step says whether it happened. The first run of this check
            # reported an empty pixel and an empty size, which is the same line
            # whether the reader is missing, the screenshot never arrived, or
            # the picture is not what was expected -- three different faults
            # and one indistinguishable symptom.
            b"PK=$(wc -c < /tmp/pick.py 2>/dev/null || echo 0); "
            b"SA=$(wc -c < /tmp/wa.png 2>/dev/null || echo 0); "
            b"E=$(python3 /tmp/pick.py /tmp/wa.png 2>&1 | head -1 | tr -d ' ' "
            b"| cut -c1-40); "
            # The size comes from the picture, not from an assumption about
            # what the VM booted at.
            b"Z=$(python3 /tmp/pick.py /tmp/wa.png 2>/dev/null | grep '^size'); "
            b"W=$(echo $Z | awk '{print $2}'); H=$(echo $Z | awk '{print $3}'); "
            # A size that did not read has to fail the check that aims
            # by it. See the same guard in `ask` for what it looked like
            # when it did not: every sample point off the left edge, and
            # a pass reported as `size=x at=-310,-230`.
            b'[ -n "$W" ] && [ -n "$H" ] && SZ=yes || SZ=no; '
            b'X=$((${W:-0}/10)); Y=$((${H:-0}/10)); '
            # Two points, because bright-then-dark cannot see a picture that
            # came back upside down: the corner clusters are bright at both
            # ends of the frame. Their colours are not the same, though -- the
            # top-left cluster is lavender and violet and the bottom-left one
            # is cyan and blue, so red is high at the top and low at the
            # bottom. A mirrored readback swaps them, and the winit path has
            # been mirrored before: its comment records a broken display that
            # looked correct in the file.
            b'Y2=$(( ${H:-0} - ${Y:-0} )); '
            b"PX=$(python3 /tmp/pick.py /tmp/wa.png $X $Y $X $Y2 2>/dev/null "
            b"| grep '^pixel'); "
            b'A=$(echo "$PX" | sed -n 1p | awk \'{print $4+$5+$6}\'); '
            b'TR=$(echo "$PX" | sed -n 1p | awk \'{print $4}\'); '
            b'BR=$(echo "$PX" | sed -n 2p | awk \'{print $4}\'); '
            b"" + at + b"starxctl 'wallpaper plain' >/dev/null 2>&1; sleep 3; "
            b"shot /tmp/wb.png; "
            b"B=$(python3 /tmp/pick.py /tmp/wb.png $X $Y 2>/dev/null "
            b"| grep '^pixel' | awk '{print $4+$5+$6}'); "
            b"Q=$(" + at + b"starxctl wallpaper 2>&1 | grep -c '^plain '); "
            # And the tool the start menu actually runs. The verb working says
            # nothing about the script wrapped round it, which has to find the
            # socket from WAYLAND_DISPLAY, wait for a file that appears a frame
            # later, and hand it to a viewer. It is what a person clicks.
            #
            # The display name comes off the socket rather than being assumed:
            # the script falls back to wayland-1, and this compositor has never
            # called itself that.
            b"WD=$(basename $(ls $D/*-ctl | head -1) -ctl); "
            b"rm -f /home/starx/Pictures/*.png 2>/dev/null; "
            b"timeout 30 runuser -u starx -- env HOME=/home/starx "
            b"XDG_RUNTIME_DIR=$D WAYLAND_DISPLAY=$WD starx-screenshot "
            b">/dev/null 2>&1; "
            b"MN=$(ls /home/starx/Pictures/*.png 2>/dev/null | grep -c .); "
            # The capsule colours are pale -- the three channels together run
            # past 500 where they overlap -- and the ground is about 80. Any
            # threshold between the two would do; these are nowhere near
            # either edge.
            b'[ -n "$A" ] && [ "$A" -gt 200 ] && C=yes || C=no; '
            b'[ -n "$B" ] && [ "$B" -lt 150 ] && P=yes || P=no; '
            b'[ "$Q" -ge 1 ] && V=yes || V=no; '
            b'[ -n "$TR" ] && [ -n "$BR" ] && [ "$TR" -gt "$BR" ] '
            b"&& U=yes || U=no; "
            b'[ "${MN:-0}" -ge 1 ] && M=yes || M=no; '
            b'[ "$C$P$V$U$M$SZ" = yesyesyesyesyesyes ] && S=OK || S=FAIL; '
            b"echo $K $S size=${W}x${H} at=$X,$Y capsules=$A plain=$B "
            b"drawn=$C$P verb=$V upright=$U red=$TR/$BR menu=$M "
            b"pick=$PK shot=$SA say=$E "
            b"shoterr=$(tr -d \" \" < /tmp/shot.err | tail -c 60)"
        ),
        started=b"STARX-WALLPAPER",
        finished=b"STARX-WALLPAPER OK",
        failed=b"STARX-WALLPAPER FAIL",
        timeout=480,
    )
elif MODE == "panels":
    # Super+I opens the settings panel. Nothing here has ever checked that it
    # arrives on the screen.
    #
    # The verb is forwarded to the shell, the shell asks for a layer surface,
    # the compositor centres it, and the shell paints into it. Any one of those
    # can fail silently and leave the socket answering ok -- which is exactly
    # how the screenshot verb went missing on this backend for the life of the
    # project. So this compares the frame before with the frame after.
    #
    # Five points rather than one, in panel coordinates: the panel is a fixed
    # 560x400 wherever the screen puts it, and unanchored layer surfaces are
    # centred, so its corner is at the middle of the screen less half of that.
    # The wallpaper leaves its own centre clear, so every one of them is bare
    # ground before the panel opens.
    #
    # Measured rather than assumed: the fill of the selected sidebar entry is
    # worth about seventy against that ground, a letter of its name about six
    # hundred, and the panel's plain background only about fifteen. So the
    # verdict is the largest of the five, and a panel that somehow drew nothing
    # but its own background would not be enough to pass.
    at = b"runuser -u starx -- env XDG_RUNTIME_DIR=$D "
    ok = run(
        qemu,
        command=(
            b"K=STARX-PANELS; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"D=$(dirname $(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null "
            b"| head -1)); " + PICK +
            SHOT +
            b"shot /tmp/q0.png; "
            b"Z=$(python3 /tmp/pick.py /tmp/q0.png 2>/dev/null | grep '^size'); "
            b"W=$(echo $Z | awk '{print $2}'); H=$(echo $Z | awk '{print $3}'); "
            # A size that did not read has to fail the check that aims
            # by it. See the same guard in `ask` for what it looked like
            # when it did not: every sample point off the left edge, and
            # a pass reported as `size=x at=-310,-230`.
            b'[ -n "$W" ] && [ -n "$H" ] && SZ=yes || SZ=no; '
            b'CX=$(( ${W:-0}/2 - 280 )); CY=$(( ${H:-0}/2 - 200 )); '
            # 10,60 sits on the fill of the selected sidebar entry -- the
            # panel opens on About, so that is the first row -- and 30,60 on a
            # letter of its name. The first is structural and worth about
            # seventy; the second is a glyph and worth six hundred when it
            # lands and nothing when the font moves under it, which is why the
            # verdict takes the largest of five rather than trusting one.
            b'PTS="$((CX+10)) $((CY+60)) $((CX+30)) $((CY+60)) '
            b'$((CX+30)) $((CY+20)) $((CX+540)) $((CY+22)) '
            # Low in the page rather than the middle of it. The middle of the
            # panel is the middle of the screen, which is where the pointer
            # starts, and the pointer is drawn above everything -- so that
            # sample read the same black in both frames and said nothing.
            b'$((CX+280)) $((CY+320))"; '
            b"python3 /tmp/pick.py /tmp/q0.png $PTS 2>/dev/null "
            b"| awk '/^pixel/{print $4+$5+$6}' > /tmp/q0.txt; "
            b"" + at + b"starxctl settings >/dev/null 2>&1; sleep 4; "
            b"shot /tmp/q1.png; "
            b"python3 /tmp/pick.py /tmp/q1.png $PTS 2>/dev/null "
            b"| awk '/^pixel/{print $4+$5+$6}' > /tmp/q1.txt; "
            b"DIF=$(paste /tmp/q0.txt /tmp/q1.txt | awk "
            b"'{d=$1-$2; if(d<0)d=-d; if(d>m)m=d} END{print m+0}'); "
            b"N=$(grep -c . /tmp/q1.txt); "
            # Forty sits above the fifteen a bare panel background is worth
            # and below the seventy its selected entry is worth. The number
            # comes back on the line either way, so a marginal pass is visible
            # as one rather than reading like a comfortable one.
            b'[ -n "$DIF" ] && [ "$DIF" -gt 40 ] && G=yes || G=no; '
            b'[ "${N:-0}" = 5 ] && R=yes || R=no; '
            b'[ "$G$R$SZ" = yesyesyes ] && S=OK || S=FAIL; '
            b"echo $K $S size=${W:-?}x${H:-?} at=$CX,$CY changed=$DIF points=$N "
            b"before=$(tr '\\n' '/' < /tmp/q0.txt) "
            b"after=$(tr '\\n' '/' < /tmp/q1.txt)"
        ),
        started=b"STARX-PANELS",
        finished=b"STARX-PANELS OK",
        failed=b"STARX-PANELS FAIL",
        timeout=480,
    )
elif MODE == "bar":
    # Is the bar drawn, all of it, where it belongs?
    #
    # Nothing asked before. The checks that read pixels read the wallpaper's
    # corners, or the settings panel, or a hover -- so a bar drawn as a
    # fragment with the ground showing through the rest passed everything and
    # shipped. It was visible in the first screenshot anybody took of a real
    # machine.
    #
    # The clear colour comes from the compositor source, the same way
    # hole-check.py reads it, so that the two cannot drift apart.
    at = b"runuser -u starx -- env XDG_RUNTIME_DIR=$D "
    here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    src = os.path.join(here, "crates", "starx-compositor", "src", "main.rs")
    m = re.search(
        r"const GROUND: Color32F = Color32F::new\(\s*([0-9.]+),\s*([0-9.]+),"
        r"\s*([0-9.]+)",
        open(src, encoding="utf-8").read(),
    )
    if not m:
        sys.exit("could not find GROUND in the compositor source")
    g = b" ".join(str(round(float(v) * 255)).encode() for v in m.groups())
    ok = run(
        qemu + ["-cdrom", ISO, "-boot", "d"],
        command=(
            b"K=STARX-BAR; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"D=$(dirname $(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null "
            b"| head -1)); " + READY + BAR +
            # Was `sleep 25`, and passed for a year by being longer than the
            # display took to come up. On a loaded host it is not: the same ISO
            # reached `display configured` at 42.9s one hour and 64.8s the next,
            # and twenty-five seconds of sleeping is a bet on which. Waiting for
            # the compositor to answer asks the question the sleep was guessing
            # at; the four seconds after it are for the shell to draw a bar on
            # the output that now exists.
            SHOT +
            # Four seconds for the shell to draw a bar on the output that now
            # exists, then the same patient photograph every other mode takes.
            # This asked once and waited forty seconds, and the run that found
            # that reported `png=none`: the compositor was up, the bar was
            # there, and the picture of it never arrived.
            b"sleep 4; shot /tmp/bar.png; sleep 2; "
            # Keep what the reading said when there was no reading.
            #
            # This was `... 2>&1 | grep '^bar'`, which is a filter that turns
            # every way of failing into the same empty string: a screenshot
            # that never landed, a payload the serial line corrupted, and a
            # traceback all arrive as `STARX-BAR FAIL` with nothing after it.
            # One of those happened and the log could not say which.
            b"R=$(python3 /tmp/bar.py /tmp/bar.png " + g + b" 2>&1); "
            b'O=$(echo "$R" | grep "^bar"); '
            b'[ -z "$O" ] && O="no-reading '
            b'png=$(stat -c %s /tmp/bar.png 2>/dev/null || echo none) '
            b'py=$(stat -c %s /tmp/bar.py 2>/dev/null || echo none) '
            b'why=$(echo "$R" | tail -1 | cut -c1-120)"; '
            b"G=$(echo $O | awk '{print $4}' | cut -d= -f2); "
            b"LT=$(echo $O | awk '{print $6}' | cut -d= -f2); "
            b"W=$(echo $O | awk '{print $2}' | cut -d= -f2 | cut -dx -f1); "
            # A bar has to be there at all, and none of the frame may be
            # bare ground. The second is the fault this exists to catch; the
            # first is the precondition, and it is not optional -- a band
            # with no bar in it has no ground in it either, so without this
            # the check passes most loudly exactly when the bar has gone.
            b'[ -n "$G" ] && [ "$G" -eq 0 ] && [ "${LT:-0}" -ge 100 ] '
            b"&& S=OK || S=FAIL; "
            b"echo $K $S $O"
        ),
        started=b"STARX-BAR",
        finished=b"STARX-BAR OK",
        failed=b"STARX-BAR FAIL",
        timeout=600,
    )
elif MODE == "motion":
    # What moving the mouse costs the shell.
    #
    # It used to cost everything. A pointer frame ended by repainting all three
    # surfaces the shell owns -- the settings panel, the start menu and the bar
    # -- with no test for whether any of them had changed. Each repaint
    # allocated a pixmap the size of the surface, rasterised the whole thing
    # with tiny-skia, and committed a buffer without waiting for a frame
    # callback. On a machine with no GPU, where all of that is llvmpipe, a
    # steady hand on the mouse asked for more work than the frame budget holds,
    # and what reached the screen was a half-drawn surface. It read as flicker.
    #
    # Two sweeps, because they answer different questions:
    #
    # `still` moves the pointer inside a four-pixel box. Nothing it can do
    # changes which chip is highlighted, so a shell that repaints for it is
    # repainting for nothing -- this is the number the fix is about, and it
    # should be near zero.
    #
    # `sweep` crosses the whole bar, changing the highlight many times over.
    # That work is real: a hover moved and the bar has to say so. It is here to
    # be read rather than asserted, because a change that drove it to zero
    # would have broken hover, not fixed anything.
    #
    # The panel is open throughout. It is the surface that made this worth
    # measuring: it is not under the pointer at all, and it was being redrawn
    # anyway.
    #
    # THRESHOLD PENDING MEASUREMENT -- run this against the image before the
    # fix and the image after it, and set the line from the two numbers.
    at = b"runuser -u starx -- env XDG_RUNTIME_DIR=$D "
    ok = run(
        qemu + ["-cdrom", ISO, "-boot", "d"],
        command=(
            b"K=STARX-MOTION; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"D=$(dirname $(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null "
            # Wait for the compositor to *answer*, not for its socket to
            # exist. It binds two seconds into a boot and cannot reply for
            # another forty; every command sent in between vanishes, and
            # the mode reports whatever an unanswered machine looks like.
            b"| head -1)); " + READY + PICK + PROBE +
            SHOT +
            # The screen size, so the sweep can be aimed at the bar rather
            # than at where the bar was the day this was written.
            b"shot /tmp/m0.png; "
            b"Z=$(python3 /tmp/pick.py /tmp/m0.png 2>/dev/null | grep '^size'); "
            b"W=$(echo $Z | awk '{print $2}'); H=$(echo $Z | awk '{print $3}'); "
            # A size that did not read has to fail the check that aims by it.
            # See the same guard in `ask` for what it looked like when it did
            # not: every sample point off the left edge, and a pass reported
            # as `size=x at=-310,-230`. Here the fallback is worse than
            # useless -- `${W:-1280}` is the size this VM usually is, so a
            # failed read would sweep a plausible-looking rectangle and only
            # be wrong on the machines where it mattered.
            b'[ -n "$W" ] && [ -n "$H" ] && SZ=yes || SZ=no; '
            b"" + at + b"starxctl settings >/dev/null 2>&1; sleep 5; "
            b"O=$(" + at + b"python3 /tmp/motion.py ${W:-1280} ${H:-800} 240 "
            b"2>&1 | grep '^motion'); "
            b"ST=$(echo $O | awk '{print $2}' | cut -d= -f2); "
            b"ID=$(echo $O | awk '{print $3}' | cut -d= -f2); "
            b"EX=$(( ${ST:-0} - ${ID:-0} )); "
            b"P=$(echo $O | grep -c 'shell=none'); "
            # A run that could not find the shell measured nothing and must
            # not pass for it: 0 ticks is what both a fixed shell and an
            # absent one report.
            b'[ -n "$ST" ] && [ "$EX" -le 30 ] && [ "$P" = 0 ] '
            b'&& [ "$SZ" = yes ] '
            b"&& S=OK || S=FAIL; "
            b"echo $K $S $O over-idle=$EX size=${W:-?}x${H:-?}"
        ),
        started=b"STARX-MOTION",
        finished=b"STARX-MOTION OK",
        failed=b"STARX-MOTION FAIL",
        timeout=900,
    )
elif MODE == "gui":
    # The whole point, stated as one check: install a graphical application
    # nobody put in the image, and get a window.
    #
    # `apt` already proves a package installs, but what it installs is a
    # command-line toy: that proves dpkg works and says nothing about whether
    # this is a desktop. The things that have to be true for an installed
    # application to be a usable one are checked separately, because they fail
    # separately: the program has to be on PATH, its menu entry has to land
    # where the shell looks, and it has to actually come up on this compositor.
    # A GTK application that cannot find a Wayland display exits without a
    # word, and from the outside that is indistinguishable from a package that
    # did not install.
    #
    # And it has to have been missing first. This check ran against xarchiver
    # for a day before anybody noticed that the image ships xarchiver -- so
    # apt said "already the newest version", the binary was on PATH because it
    # always had been, and a check written to prove that software installs
    # from the archive proved that software already installed opens. Asserting
    # the absence is what stops that happening again quietly: put this package
    # in the image and this check fails and says why. It also means the check
    # wants a freshly installed disk -- run it twice over the same one and the
    # second says `before=already-here`, which is the assertion doing its job
    # rather than a fault in the desktop.
    #
    # gnome-calculator: in main, opens a window with no arguments and no file,
    # and is GTK4 -- so it goes to Wayland natively rather than wanting an X
    # server this system does not have. Its GTK4 and libadwaita are already
    # here for the browser, so what is actually fetched is small.
    probe = (
        b"python3 -c \"import glob,os,socket,sys;"
        b"c=sorted(glob.glob('/run/starx/*-ctl')+glob.glob('/run/user/*/*-ctl'));"
        b"c or sys.exit('no ctl socket');"
        b"a='/run/starx/gui-%d' % os.getpid();"
        b"s=socket.socket(socket.AF_UNIX,socket.SOCK_DGRAM);"
        b"s.bind(a);s.settimeout(6);"
        b"s.sendto(b'list',c[-1]);print(s.recv(65536).decode().replace(chr(10),'/'));"
        b"os.unlink(a)\""
    )
    ok = run(
        qemu,
        command=(
            b"K=STARX-GUI; for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"C=$(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null | head -1); "
            b"D=$(dirname $C); W=$(basename $C | sed 's/-ctl$//'); "
            b"apt-get update -qq >/dev/null 2>&1; "
            # What apt said, kept: "the program is not there" covers a
            # package that does not exist, an archive that could not be
            # reached and a disk that is full, and they are not the same
            # problem to go and look at.
            b"command -v gnome-calculator >/dev/null 2>&1 "
            b"&& B=already-here || B=absent; "
            b"A=$(apt-get install -y -qq gnome-calculator 2>&1 | tail -1 "
            b"| cut -c1-70); "
            b"command -v gnome-calculator >/dev/null 2>&1 && P=yes || P=no; "
            b"grep -q '^Exec=.*gnome-calculator' "
            b"/usr/share/applications/*.desktop 2>/dev/null && M=yes || M=no; "
            # Detached with its own runtime directory and display, exactly as
            # the shell launches a menu entry.
            b"runuser -u starx -- env XDG_RUNTIME_DIR=$D WAYLAND_DISPLAY=$W "
            b"gnome-calculator >/dev/null 2>&1 & "
            # Looked for repeatedly rather than once after a fixed wait. A GTK
            # application's first run on a fresh system builds font and icon
            # caches before it shows anything, and how long that takes is a
            # property of the host this VM is sharing, not of the desktop.
            b"sleep 6; O=; Z=; for i in $(seq 12); do "
            b"O=$(runuser -u starx -- env XDG_RUNTIME_DIR=/run/starx " + probe +
            b" 2>&1); "
            # The size, not just the name. The list carries a toplevel from the
            # moment it exists, which is before it has been configured: the
            # first run of this against gnome-calculator found it at 0x0 and
            # called that a window. A window with no size is not one anybody
            # can use, so this waits for one that has been given a shape.
            b"Z=$(echo \"$O\" | tr '/' '\n' "
            b"| awk '/gnome.calculator/{print $5\"x\"$6; exit}'); "
            b"case \"$Z\" in ''|*0x0) sleep 4;; *) break;; esac; done; "
            b"echo \"$Z\" | grep -qE '^[1-9][0-9]*x[1-9][0-9]*$' "
            b"&& G=yes || G=no; "
            b'[ "$B$P$M$G" = absentyesyesyes ] && S=OK || S=FAIL; '
            b"echo $K $S before=$B program=$P entry=$M window=$G size=${Z:-none} "
            b"display=${W:-none} "
            b"apt=\"${A:-quiet}\" said=$(echo \"$O\" | cut -c1-200)"
        ),
        started=b"STARX-GUI",
        finished=b"STARX-GUI OK",
        failed=b"STARX-GUI FAIL",
        timeout=900,
    )
elif MODE == "logs":
    # The login banner tells a user that if the desktop did not come up, the
    # reason is in `journalctl -u starx`. Whether that is true has never been
    # checked, and the shell check found the unit carrying five lines in
    # total -- which is about as many as systemd writes by itself for starting
    # and stopping something. If the compositor's own output is not in there,
    # the banner is pointing people at an empty file.
    #
    # Not a pass/fail on a number: what makes this useful is reading the lines.
    ok = run(
        qemu + ["-cdrom", ISO, "-boot", "d"],
        command=(
            b"K=STARX-LOGS; for i in $(seq 40); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"D=$(dirname $(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null "
            b"| head -1)); " + READY +
            # Whether the desktop actually came up, beside the journal that is
            # supposed to say why it did not. A shell that died leaves the
            # compositor answering normally and nothing on the screen, and
            # every check that reads a screenshot then fails for a reason none
            # of them can name.
            b"SH=$(pgrep -c starx-shell 2>/dev/null); "
            b"BAR=$(runuser -u starx -- env XDG_RUNTIME_DIR=$D starxctl display "
            b"2>/dev/null | grep -c starx-bar); "
            b"N=$(journalctl -u starx --no-pager 2>/dev/null | grep -c .); "
            # By the command the banner tells people to run. The unit
            # filter is the wrong question: PAMName opens a logind
            # session and the process moves into that session's scope,
            # so `-u starx` will never match however the service is
            # configured. An identifier is independent of the cgroup.
            b"M=$(journalctl -t starx --no-pager 2>/dev/null "
            b"| grep -cF '[starx]'); "
            # Whether the lines exist at all, and if so who the journal
            # thinks wrote them. PAMName=login opens a logind session,
            # and pam_systemd moves the process into that session's own
            # scope -- so its output would be filed under
            # session-c1.scope and `journalctl -u starx` would show
            # none of it, which is exactly the shape of this failure.
            b"A=$(journalctl --no-pager 2>/dev/null | grep -cF '[starx]'); "
            # comm is capped at 15 characters, so the 16-character
            # name is stored one short.
            b"V=$(journalctl _COMM=starx-composito -o verbose --no-pager 2>/dev/null "
            b"| grep -m1 _SYSTEMD_UNIT= | cut -d= -f2); "
            b'[ "$M" -gt 0 ] && S=OK || S=FAIL; '
            # The lines first, the verdict last. run() stops the VM the
            # instant it sees the marker, so anything printed after it
            # is never read -- which is how this check managed to say
            # the journal was wrong without showing what was in it.
            b"journalctl _COMM=starx-composito --no-pager 2>/dev/null | tail -14; "
            b"echo $K $S lines=$N by-tag=$M anywhere=$A filed-as=${V:-nothing} "
            b"shell=${SH:-0} bar=${BAR:-0}"
        ),
        started=b"STARX-LOGS",
        finished=b"STARX-LOGS OK",
        failed=b"STARX-LOGS FAIL",
        timeout=420,
    )
elif MODE == "notify":
    # notify-send's exit status is the whole check: it returns 0 only once
    # something has claimed org.freedesktop.Notifications on that bus and
    # accepted the message, so a success means a daemon answered rather than
    # that a binary exists. Retried, because the session bus comes up before
    # whatever ends up serving notifications on it.
    ok = run(
        qemu,
        command=(
            b"K=STARX-NOTIFY; for i in $(seq 20); do " + SESSION_BUS +
            b'runuser -u starx -- env DBUS_SESSION_BUS_ADDRESS="$A" '
            b"notify-send -a starx-vm-test 'vm-test' 'the bus answered' "
            b">/dev/null 2>&1 && S=OK && break; S=FAIL; sleep 3; done; "
            b"echo $K $S bus=${A:-none} "
            b"tool=$(command -v notify-send || echo missing)"
        ),
        started=b"STARX-NOTIFY",
        finished=b"STARX-NOTIFY OK",
        failed=b"STARX-NOTIFY FAIL",
        timeout=420,
    )
elif MODE == "user":
    # Who the compositor runs as, whether that account can write its own home,
    # and whether it can reach root. touch rather than test -w: the bits can
    # say yes on a filesystem that is mounted read-only underneath them, and
    # the live image's home is on an overlay.
    #
    # The PID comes from pgrep -f, not ps -C: /proc/<pid>/comm is capped at 15
    # characters and "starx-compositor" is 16, so matching on the name alone is
    # matching on a truncation.
    ok = run(
        qemu,
        command=(
            b"K=STARX-USER; P=; for i in $(seq 30); do "
            b"P=$(pgrep -u starx -f starx-compositor 2>/dev/null | tail -1); "
            b'[ -n "$P" ] && break; sleep 2; done; '
            b'U=$(ps -o user= -p "$P" 2>/dev/null | tr -d " "); '
            b"H=$(getent passwd starx | cut -d: -f6); "
            b'runuser -u starx -- touch "$H/.vm-test" 2>/dev/null && W=yes || W=no; '
            b"command -v sudo >/dev/null 2>&1 "
            b"&& { runuser -u starx -- sudo -n true >/dev/null 2>&1 "
            b"&& D=yes || D=no; } || D=missing; "
            b'[ "$U" = starx ] && [ "$W" = yes ] && [ "$D" = yes ] && S=OK || S=FAIL; '
            b"echo $K $S user=${U:-none} home=${H:-none}:$W sudo=$D"
        ),
        started=b"STARX-USER",
        finished=b"STARX-USER OK",
        failed=b"STARX-USER FAIL",
        timeout=420,
    )
elif MODE == "power":
    # Does the shutdown button shut the machine down?
    #
    # Nothing asked before, and it had been broken: the compositor runs as the
    # desktop user, there is no logind session on this image and polkitd is not
    # running, so its `systemctl poweroff` was refused with "Interactive
    # authentication required". It spawned fine, though, and the old code
    # checked the spawn rather than the status -- so the button did nothing, in
    # silence, and no line went to the journal to say why.
    #
    # `quit` over the control socket is exactly what the menu sends, so this
    # exercises the real path rather than a stand-in for it.
    #
    # The verdict is upside down on purpose. Passing means the guest stops
    # answering, which is also what `run` reports when a VM dies for any other
    # reason -- so the check is written as "the machine did NOT still say it was
    # up", and the log is read afterwards to tell those apart.
    run(
        qemu + ["-cdrom", ISO, "-boot", "d"],
        command=(
            b"K=STARX-POWER; for i in $(seq 40); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"C=$(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null | head -1); "
            b"D=$(dirname $C); " + READY +
            # Was `sleep 20`. A quit sent before the compositor can
            # answer vanishes, the machine stays up, and this mode says
            # `still-up` -- which reads as a power button that does not
            # work, and is really a message nobody was listening for.
            b"runuser -u starx -- env XDG_RUNTIME_DIR=$D "
            b"starxctl quit; "
            # Long enough for a real shutdown to finish. If the machine is
            # still here to print this, the button did nothing.
            b"sleep 45; echo $K FAIL still-up; "
            b"journalctl -t starx --no-pager -n 5 | tail -5"
        ),
        started=b"STARX-POWER",
        failed=b"STARX-POWER FAIL",
        timeout=600,
    )
    with open(LOG, "rb") as f:
        said_still_up = b"STARX-POWER FAIL" in f.read()
    ok = not said_still_up
    print("STARX-POWER " + ("OK the machine went down" if ok
                            else "FAIL the machine stayed up"))
elif MODE == "boot":
    # No disc: whatever is on the disk has to boot on its own.
    #
    # The marker is the login banner rather than anything the initramfs prints.
    # Reaching the initramfs only proves GRUB found a kernel; the banner means
    # systemd came up on the disk and got as far as a getty, which is what
    # booting actually means.
    ok = run(qemu, finished=b"The desktop runs on tty1", timeout=420)
elif MODE == "idle":
    # Ten minutes with nobody there, and then: is it locked?
    #
    # Slow, and there is no honest way to make it quick. The timer is
    # `BLANK_AFTER` in drm.rs and it is deliberately not settable from outside
    # -- a knob that shortens the wait before a screen locks is a knob that
    # lengthens it, and it would be reachable by anything running as this user.
    # So the check waits the real ten minutes.
    #
    # Nothing here counts as input. `last_input` is stamped by the libinput
    # handler; the serial console and the control socket are neither, so
    # polling over them does not push the timer back. That is the whole reason
    # this can be driven from the console at all.
    #
    # What it is really testing is an ordering that took a fix to get right.
    # Blanking withholds frame callbacks, and the shell is a Wayland client
    # waiting for one -- so blanking before the lock is up means the lock
    # request is never read, and the screen goes dark with the desktop still
    # underneath it. That failure is invisible until somebody wakes the machine
    # and finds their session, which is the exact thing the lock is for.
    ok = run(
        qemu + ["-cdrom", ISO, "-boot", "d"],
        command=(
            b"K=STARX-IDLE; echo $K waiting; "
            b"for i in $(seq 30); do "
            b"ls /run/starx/*-ctl /run/user/*/*-ctl >/dev/null 2>&1 && break; "
            b"sleep 2; done; "
            b"D=$(dirname $(ls /run/starx/*-ctl /run/user/*/*-ctl 2>/dev/null "
            # Wait for the compositor to *answer*, not for its socket to
            # exist. It binds two seconds into a boot and cannot reply for
            # another forty; every command sent in between vanishes, and
            # the mode reports whatever an unanswered machine looks like.
            b"| head -1)); " + READY +
            # A password first, because without one the compositor refuses to
            # lock at all -- on purpose, and this is the live image, where
            # nobody has one. Left out, this waits eleven minutes to discover
            # that a guard did its job. Not input: the timer is stamped by
            # libinput, and the serial console is not that.
            b"echo 'starx:starxidle1234' | chpasswd; "
            # Longer than the ten minutes, and measured from here rather than
            # from boot, so a slow boot cannot make this pass early.
            b"sleep 660; "
            b"L=$(runuser -u starx -- env XDG_RUNTIME_DIR=$D starxctl locked "
            b"| tail -1); "
            # The journal says which of the two paths ran: the screen locking,
            # or the grace period giving up and blanking it unlocked.
            b"G=$(journalctl -b --no-pager 2>/dev/null | "
            b"grep -c 'blanking unlocked'); "
            # And what the compositor said about locking at all. Without this a
            # refusal and a broken timer are the same line -- `locked=no` --
            # and the compositor's own reason is in the journal, which the
            # serial console never sees.
            b"W=$(journalctl -b --no-pager 2>/dev/null | "
            b"grep -c 'will not lock'); "
            b'if [ "$L" = yes ] && [ "${G:-0}" = 0 ]; then S=OK; else S=FAIL; fi; '
            b"echo $K $S locked=$L gave-up=$G no-password=$W"
        ),
        started=b"STARX-IDLE waiting",
        finished=b"STARX-IDLE OK",
        failed=b"STARX-IDLE FAIL",
        timeout=1500,
    )
elif MODE == "lock":
    ok = lock_check()
elif MODE == "picture":
    ok = picture()
elif MODE == "burst":
    # A second apart, for a fault that is on the screen for one
    # frame and gone. The six spaced-out shots the picture mode
    # takes caught one corrupted bar in six; at this spacing the
    # frames either side of it are in hand too, which is the
    # difference between "it glitches" and knowing what it does
    # immediately before it glitches.
    ok = picture(tuple(range(40, 100)))
else:
    # Anything else is a typo, and a typo used to fall into the boot check
    # above -- which passes on any installed disk. A run of five modes with an
    # unset variable came back five greens for a boot test nobody had asked
    # for. A wrong name has to fail loudly or the suite cannot be trusted.
    print(f"unknown mode {MODE!r}; expected one of {', '.join(MODES)}")
    sys.exit(2)

print("RESULT:", "ok" if ok else "FAILED")
sys.exit(0 if ok else 1)
