#!/usr/bin/env python3
"""A whole Starx computer for each AI agent.

    starx-agents.py create NAME [settings]   make a machine
    starx-agents.py start NAME [--window]    boot it, and wait until its desktop is up
    starx-agents.py run NAME COMMAND...      run a command in it, as its user
    starx-agents.py ctl NAME VERB...         drive its desktop (one of starxctl's verbs)
    starx-agents.py screenshot NAME FILE     its screen, as a PNG
    starx-agents.py put NAME FILE [PATH]     copy a file in
    starx-agents.py get NAME PATH [FILE]     copy a file out
    starx-agents.py list [--json]            every machine, and the real memory it uses
    starx-agents.py set NAME [settings]      change it (from its next start)
    starx-agents.py stop NAME [--force]      shut it down
    starx-agents.py delete NAME --yes        delete it and everything in it

Settings, for create and set:

    --memory swap      small RAM, the rest in swap: the least real memory (default)
    --memory balanced  enough RAM for the desktop, swap for what is open on it
    --memory full      everything in RAM: the fastest
    --ram MB           an exact amount of RAM instead of the preset's
    --swap MB          size of the swap disk (a file that only takes what is used)
    --disk MB          size of its own disk, fixed when it is made (same)
    --cpus N           processors
    --web on|off       whether it can reach the internet
    --allow HOST:PORT  also let it reach this one private address (repeatable;
                       `--allow none` clears the list)

Each machine is a QEMU virtual machine with its own kernel, disk, swap, desktop,
home folder and logins. They share one read-only copy of the Starx image and
nothing else. A machine has no network card: its web traffic comes out through
this program, which only connects to public internet addresses. It cannot reach
this computer, the home network or another machine unless --allow says so.

Needs qemu-system-x86_64, mkfs.ext4 and mkswap, and an image made by
iso/build-iso.sh. Everything is kept in ~/.local/share/starx-agents
(STARX_AGENTS_DIR moves it).
"""
import argparse
import base64
import errno
import fcntl
import hashlib
import ipaddress
import json
import os
import queue
import re
import shutil
import signal
import socket
import struct
import subprocess
import sys
import threading
import time

HOME = os.path.abspath(os.environ.get("STARX_AGENTS_DIR") or os.path.expanduser("~/.local/share/starx-agents"))
MACHINES = os.path.join(HOME, "machines")
IMAGES = os.path.join(HOME, "images")
REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
NAME = re.compile(r"[a-z0-9][a-z0-9-]{0,30}\Z")

# RAM in MB. Measured on the image: see README, "A computer for each agent".
MEMORY = {
    "swap": {"ram": 256, "swap": 4096},
    "balanced": {"ram": 512, "swap": 4096},
    "full": {"ram": 2048, "swap": 1024},
}
MIN_RAM = 256                               # at 192 the taskbar never got drawn

# Frames on the agent link: crates/starx-agent/src/frame.rs.
MSG, MSGPART = 0x01, 0x02
OPEN, OPENED, REFUSED, DATA, EOF, CLOSE, CREDIT = range(0x10, 0x17)
KINDS = {MSG, MSGPART, OPEN, OPENED, REFUSED, DATA, EOF, CLOSE, CREDIT}
MAX_PAYLOAD = 65536
WINDOW = 256 * 1024


class Problem(Exception):
    """Something to tell the person, without a traceback."""


# ------------------------------------------------------------------ machines

def machine_dir(name):
    if not NAME.match(name or ""):
        raise Problem("a name is 1 to 31 small letters, digits and dashes, and starts with a letter or digit")
    return os.path.join(MACHINES, name)


def load(name):
    d = machine_dir(name)
    try:
        with open(os.path.join(d, "machine.json")) as f:
            return json.load(f)
    except FileNotFoundError:
        raise Problem("there is no machine called %s (make it with: create %s)" % (name, name))
    except ValueError as e:
        raise Problem("%s/machine.json is damaged: %s" % (d, e))


def save(name, conf):
    path = os.path.join(machine_dir(name), "machine.json")
    with open(path + ".new", "w") as f:
        json.dump(conf, f, indent=2, sort_keys=True)
        f.write("\n")
        f.flush()
        os.fsync(f.fileno())
    os.replace(path + ".new", path)


def names():
    try:
        found = sorted(os.listdir(MACHINES))
    except FileNotFoundError:
        return []
    return [n for n in found if NAME.match(n) and os.path.exists(os.path.join(MACHINES, n, "machine.json"))]


def take_lock(name):
    """The machine's lock, or None if its keeper holds it. The kernel drops the
    lock when the keeper dies, however it dies, so this cannot go stale."""
    fd = os.open(os.path.join(machine_dir(name), "lock"), os.O_RDWR | os.O_CREAT | os.O_CLOEXEC, 0o600)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return fd
    except OSError as e:
        os.close(fd)
        if e.errno in (errno.EWOULDBLOCK, errno.EACCES):
            return None
        raise


def running(name):
    fd = take_lock(name)
    if fd is None:
        return True
    os.close(fd)
    return False


def sparse(path, mb):
    fd = os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    os.ftruncate(fd, mb * 1024 * 1024)
    os.close(fd)


def tool(name):
    # mkfs and mkswap live in sbin, which is not on every account's PATH.
    path = shutil.which(name, path=os.environ.get("PATH", "") + ":/usr/sbin:/sbin")
    if not path:
        pkg = {"mkfs.ext4": "e2fsprogs", "mkswap": "util-linux"}.get(name, "qemu-system-x86")
        raise Problem("%s is not installed (sudo apt install %s)" % (name, pkg))
    return path


def make_swap(d, mb):
    """The swap disk holds nothing worth keeping, and it is made new at every
    start: one machine's memory from last time is not left lying on the disk."""
    path = os.path.join(d, "swap.img")
    if os.path.exists(path):
        os.unlink(path)
    sparse(path, mb)
    subprocess.run([tool("mkswap"), "-L", "starx-swap", path], check=True, stdout=subprocess.DEVNULL,
                   stderr=subprocess.DEVNULL)


# --------------------------------------------------------------------- image

def iso_file(f, path):
    """(offset, size) of a file in an ISO 9660 image, by its plain ISO names."""
    f.seek(16 * 2048)
    pvd = f.read(2048)
    if pvd[1:6] != b"CD001":
        raise Problem("that is not an ISO image")
    extent, size = struct.unpack("<I", pvd[158:162])[0], struct.unpack("<I", pvd[166:170])[0]
    for part in path.split("/"):
        f.seek(extent * 2048)
        data, i, hit = f.read(size), 0, None
        while i < len(data):
            n = data[i]
            if n == 0:                      # records do not cross a sector
                i = (i // 2048 + 1) * 2048
                continue
            r = data[i:i + n]
            nm = r[33:33 + r[32]].decode("ascii", "replace").split(";")[0].rstrip(".").lower()
            if nm == part.lower():
                hit = struct.unpack("<I", r[2:6])[0], struct.unpack("<I", r[10:14])[0]
                break
            i += n
        if hit is None:
            raise Problem("the image has no /%s: build it with iso/build-iso.sh" % path)
        extent, size = hit
    return extent * 2048, size


def import_image(iso):
    """Keep a copy of the image and its kernel. A copy, because the build writes
    over starx.iso in place and a running machine is reading it. One copy per
    version, shared by every machine made from it."""
    h = hashlib.sha256()
    with open(iso, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    ident = h.hexdigest()[:16]
    d = os.path.join(IMAGES, ident)
    if os.path.isdir(d):
        return ident
    part = d + ".part%d" % os.getpid()
    os.makedirs(part, mode=0o700)
    try:
        with open(iso, "rb") as f:
            for src, dst in (("boot/vmlinuz", "vmlinuz"), ("boot/initrd.img", "initrd.img")):
                off, size = iso_file(f, src)
                f.seek(off)
                with open(os.path.join(part, dst), "wb") as out:
                    out.write(f.read(size))
        shutil.copyfile(iso, os.path.join(part, "starx.iso"))
        try:
            os.rename(part, d)
        except OSError:
            if not os.path.isdir(d):        # somebody else finished it first
                raise
    finally:
        shutil.rmtree(part, ignore_errors=True)
    return ident


def find_iso(given):
    if given:
        if not os.path.isfile(given):
            raise Problem("there is no file %s" % given)
        return given
    for p in (os.path.expanduser("~/.cache/starx/iso/starx.iso"), os.path.join(REPO, "iso", "starx.iso"),
              os.path.join(REPO, "dist", "starx.iso")):
        if os.path.isfile(p):
            return p
    raise Problem("no Starx image found: run iso/build-iso.sh, or say where it is with --iso")


# ------------------------------------------------------------------ settings

def apply_settings(conf, a):
    if a.memory:
        conf["memory"] = a.memory
        conf.update(MEMORY[a.memory])
    for key, low, high in (("ram", MIN_RAM, 1 << 20), ("swap", 64, 1 << 20), ("cpus", 1, 64)):
        v = getattr(a, key)
        if v is not None:
            if not low <= v <= high:
                raise Problem("--%s has to be between %d and %d" % (key, low, high))
            conf[key] = v
    if a.web:
        conf["web"] = a.web == "on"
    for item in a.allow or []:
        if item == "none":
            conf["allow"] = []
            continue
        host, _, port = item.rpartition(":")
        if not host or not port.isdigit() or not 0 < int(port) < 65536:
            raise Problem("--allow wants an address and a port, like 127.0.0.1:8080")
        conf["allow"] = sorted(set(conf["allow"]) | {"%s:%d" % (host.strip("[]").rstrip(".").lower(), int(port))})


def describe(conf):
    return "%s memory: %d MB RAM, %d MB swap, %d cpu%s, web %s" % (
        conf["memory"], conf["ram"], conf["swap"], conf["cpus"], "" if conf["cpus"] == 1 else "s",
        "on" if conf["web"] else "off")


# -------------------------------------------------------------------- keeper
#
# One process per machine, for as long as the machine runs. It starts QEMU,
# holds the only end of the agent link, carries the machine's web traffic, and
# answers this program's other commands on a socket in the machine's folder.

class Web:
    """One connection the machine opened through its proxy."""

    def __init__(self, cid, sock):
        self.cid, self.sock = cid, sock
        self.room = WINDOW                  # what may still be sent to the machine
        self.cv = threading.Condition()
        self.out = queue.Queue()
        self.closed = False


class Keeper:
    def __init__(self, name):
        self.name, self.dir, self.conf = name, machine_dir(name), load(name)
        self.link, self.link_guest = socket.socketpair()
        self.mon, self.mon_guest = socket.socketpair()
        self.wlock, self.cv, self.mon_lock = threading.Lock(), threading.Condition(), threading.Lock()
        self.replies, self.waiting, self.next_id, self.webs = {}, set(), 1, {}
        self.ready = threading.Event()
        self.last_hello = 0.0
        self.qemu = None
        self.stopping = False

    def log(self, text):
        print(time.strftime("%Y-%m-%d %H:%M:%S ") + text, flush=True)

    # ---- the machine
    def command(self, window):
        c, d = self.conf, self.dir
        img = os.path.join(IMAGES, c["image"])
        kvm = os.access("/dev/kvm", os.R_OK | os.W_OK)
        words = ["console=ttyS0,115200", "loglevel=4", "starx.machine=1",
                 "systemd.hostname=" + self.name]
        if c["memory"] != "full":
            # Pages are squeezed in RAM first and only written out when that is
            # full; swappiness above 100 says swapping costs less than dropping
            # and re-reading program files, which are compressed on the image.
            words += ["zswap.enabled=1", "zswap.zpool=zsmalloc", "zswap.max_pool_percent=25",
                      "sysctl.vm.swappiness=150", "sysctl.vm.page-cluster=0"]
        zone = host_zone()
        if zone:
            words.append("starx.tz=" + zone)

        def disk(ident, path, extra):
            return ["-drive", "if=none,id=%s,format=raw,file=%s%s" % (ident, path.replace(",", ",,"), extra),
                    "-device", "virtio-blk-pci,drive=%s,serial=starx-%s" % (ident, ident)]

        # The swap disk skips this computer's own disk cache. Cached, "swapped
        # out" would only mean moved from the machine's RAM into the host's.
        direct = ",cache=none" if can_direct(os.path.join(d, "swap.img")) else ""
        if not direct:
            self.log("this disk does not do direct access: swap will also be cached in RAM")
        cmd = [tool("qemu-system-x86_64"), "-name", "starx-" + self.name, "-nodefaults", "-no-user-config",
               "-machine", "q35", "-accel", "kvm" if kvm else "tcg,tb-size=128", "-cpu", "host" if kvm else "max",
               "-m", "%dM" % c["ram"], "-smp", str(c["cpus"]),
               "-sandbox", "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny",
               "-kernel", os.path.join(img, "vmlinuz"), "-initrd", os.path.join(img, "initrd.img"),
               "-append", " ".join(words)]
        cmd += disk("image", os.path.join(img, "starx.iso"), ",readonly=on")
        cmd += disk("data", os.path.join(d, "disk.img"), ",discard=unmap")
        cmd += disk("swap", os.path.join(d, "swap.img"), ",discard=unmap" + direct)
        cmd += ["-device", "virtio-gpu-pci,xres=1280,yres=800", "-device", "virtio-keyboard-pci",
                "-device", "virtio-tablet-pci", "-device", "virtio-rng-pci",
                # Memory the machine frees goes back to this computer.
                "-device", "virtio-balloon-pci,free-page-reporting=on",
                "-device", "virtio-serial-pci",
                "-chardev", "socket,id=link,fd=%d" % self.link_guest.fileno(),
                "-device", "virtconsole,chardev=link",
                "-chardev", "socket,id=mon,fd=%d" % self.mon_guest.fileno(),
                "-mon", "chardev=mon,mode=control",
                "-chardev", "file,id=con,path=" + os.path.join(d, "console.log").replace(",", ",,"),
                "-serial", "chardev:con",
                "-display", "gtk,gl=off" if window else "none"]
        return cmd, kvm

    def run(self, window):
        ctl_path = os.path.join(self.dir, "keeper.sock")
        if os.path.exists(ctl_path):
            os.unlink(ctl_path)
        server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        bind_unix(server, ctl_path)
        server.listen(16)
        make_swap(self.dir, self.conf["swap"])
        cmd, kvm = self.command(window)
        self.log("starting: %s%s" % (describe(self.conf), "" if kvm else
                 " -- no /dev/kvm here, so it is emulated and slow"))
        fds = (self.link_guest.fileno(), self.mon_guest.fileno())
        self.qemu = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, pass_fds=fds, preexec_fn=die_with_parent)
        self.link_guest.close()
        self.mon_guest.close()
        for f in (self.read_link, self.greet):
            threading.Thread(target=f, daemon=True).start()
        threading.Thread(target=self.serve, args=(server,), daemon=True).start()
        signal.signal(signal.SIGTERM, lambda *_: threading.Thread(target=self.stop, args=(60,), daemon=True).start())
        code = self.qemu.wait()
        self.log("the machine is off (qemu ended with %d)" % code)
        for p in (ctl_path, os.path.join(self.dir, "swap.img")):
            try:
                os.unlink(p)
            except FileNotFoundError:
                pass
        return code

    # ---- the link to starx-agent
    def frame(self, kind, chan, payload=b""):
        with self.wlock:
            self.link.sendall(struct.pack("<IBI", len(payload) + 5, kind, chan) + payload)

    def message(self, obj):
        data = json.dumps(obj).encode()
        pieces = [data[i:i + MAX_PAYLOAD] for i in range(0, len(data), MAX_PAYLOAD)]
        with self.wlock:                    # the pieces of one message stay together
            for i, p in enumerate(pieces):
                kind = MSG if i == len(pieces) - 1 else MSGPART
                self.link.sendall(struct.pack("<IBI", len(p) + 5, kind, 0) + p)

    def greet(self):
        """Say hello until the agent answers: it starts some way into the boot."""
        while not self.ready.wait(2):
            try:
                self.message({"op": "hello", "features": ["msgpart"]})
            except OSError:
                return

    def ask(self, op, args, timeout):
        if not self.ready.is_set():
            return {"ok": False, "error": "the machine is still starting"}
        with self.cv:
            rid, self.next_id = self.next_id, self.next_id + 1
            self.waiting.add(rid)
        try:
            self.message(dict(args, id=rid, op=op))
            end = time.monotonic() + timeout
            with self.cv:
                while rid not in self.replies:
                    left = end - time.monotonic()
                    if left <= 0 or self.qemu.poll() is not None:
                        return {"ok": False, "error": "the machine did not answer in %d seconds" % timeout}
                    self.cv.wait(min(left, 1))
                return self.replies.pop(rid)
        except OSError as e:
            return {"ok": False, "error": "the link to the machine is down: %s" % e}
        finally:
            with self.cv:
                self.waiting.discard(rid)
                self.replies.pop(rid, None)

    def read_link(self):
        # The guest's end is a terminal until the agent opens it, and can echo or
        # drop bytes before then. A header that cannot be right means the place
        # was lost; step on a byte at a time until one can.
        buf, parts = bytearray(), bytearray()
        while True:
            try:
                got = self.link.recv(262144)
            except OSError:
                got = b""
            if not got:
                break
            buf += got
            at = 0
            while len(buf) - at >= 9:
                size, kind, chan = struct.unpack_from("<IBI", buf, at)
                if not 5 <= size <= MAX_PAYLOAD + 5 or kind not in KINDS:
                    at += 1
                    continue
                if len(buf) - at < 4 + size:
                    break
                payload = bytes(buf[at + 9:at + 4 + size])
                at += 4 + size
                if kind == MSGPART:
                    parts += payload
                elif kind == MSG:
                    data, parts = bytes(parts) + payload, bytearray()
                    self.on_message(data)
                else:
                    self.on_web(kind, chan, payload)
            del buf[:at]
        for w in list(self.webs.values()):
            self.drop(w)

    def on_message(self, data):
        try:
            m = json.loads(data)
        except ValueError:
            return
        if not isinstance(m, dict):
            return
        if m.get("event") == "hello" and m.get("agent") == "starx-agent":
            if not self.ready.is_set():
                self.log("starx-agent %s answered; commands run as %s" % (m.get("version"), m.get("user")))
            self.ready.set()
            # The agent says hello by itself when it (re)starts, and by then has
            # forgotten that long replies may come in pieces. Its answer to this
            # is a hello too, hence the clock.
            if time.monotonic() - self.last_hello > 5:
                self.last_hello = time.monotonic()
                threading.Thread(target=self.message, args=({"op": "hello", "features": ["msgpart"]},),
                                 daemon=True).start()
        elif "ok" in m and "id" in m:
            with self.cv:
                if m["id"] in self.waiting:
                    self.replies[m["id"]] = m
                    self.cv.notify_all()

    # ---- its web traffic
    def on_web(self, kind, chan, payload):
        if kind == OPEN:
            threading.Thread(target=self.web_open, args=(chan, payload.decode("utf-8", "replace")),
                             daemon=True).start()
            return
        w = self.webs.get(chan)
        if w is None:
            return
        if kind == DATA:
            w.out.put(payload)
        elif kind == EOF:
            w.out.put(None)
        elif kind == CLOSE:
            self.drop(w)
        elif kind == CREDIT and len(payload) >= 4:
            with w.cv:
                w.room += struct.unpack("<I", payload[:4])[0]
                w.cv.notify_all()

    def web_open(self, chan, target):
        try:
            sock = connect_out(target, self.conf["web"], self.conf["allow"])
        except (OSError, Problem) as e:
            self.log("web: %s refused: %s" % (target, e))
            try:
                self.frame(REFUSED, chan, str(e).encode()[:500])
            except OSError:
                pass
            return
        w = self.webs[chan] = Web(chan, sock)
        try:
            self.frame(OPENED, chan)
        except OSError:
            self.drop(w)
            return
        threading.Thread(target=self.web_out, args=(w,), daemon=True).start()
        self.web_in(w)

    def drop(self, w):
        with w.cv:
            w.closed = True
            w.cv.notify_all()
        self.webs.pop(w.cid, None)
        w.out.put(None)
        try:
            w.sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        w.sock.close()

    def web_out(self, w):
        while True:
            data = w.out.get()
            try:
                if data is None:
                    if not w.closed:
                        w.sock.shutdown(socket.SHUT_WR)
                    return
                w.sock.sendall(data)
                self.frame(CREDIT, w.cid, struct.pack("<I", len(data)))
            except OSError:
                return

    def web_in(self, w):
        while True:
            with w.cv:
                while w.room <= 0 and not w.closed:
                    w.cv.wait()
                if w.closed:
                    return
                want = min(MAX_PAYLOAD, w.room)
            try:
                data = w.sock.recv(want)
            except OSError:
                data = None
            if w.closed:
                return
            try:
                if data is None:
                    self.frame(CLOSE, w.cid)
                    self.drop(w)
                    return
                if not data:
                    self.frame(EOF, w.cid)
                    return
                with w.cv:
                    w.room -= len(data)
                self.frame(DATA, w.cid, data)
            except OSError:
                self.drop(w)
                return

    # ---- qemu's own controls
    def qmp(self, command, **args):
        with self.mon_lock:
            if not hasattr(self, "mon_file"):
                self.mon.settimeout(20)
                self.mon_file = self.mon.makefile("rb")
                self.mon_file.readline()    # the greeting
                self.mon.sendall(b'{"execute":"qmp_capabilities"}\n')
                self.mon_file.readline()
            self.mon.sendall(json.dumps({"execute": command, "arguments": args}).encode() + b"\n")
            while True:
                line = self.mon_file.readline()
                if not line:
                    raise Problem("the machine has just gone off")
                m = json.loads(line)
                if "return" in m:
                    return m["return"]
                if "error" in m:
                    raise Problem(m["error"].get("desc", "qemu refused"))

    def stop(self, timeout):
        self.stopping = True
        if self.ready.is_set():
            r = self.ask("power.shutdown", {}, 10)
            if not r.get("ok"):
                self.log("power.shutdown: %s" % r.get("error"))
                self.qmp("system_powerdown")
        else:
            self.qmp("system_powerdown")
        try:
            self.qemu.wait(timeout)
            return {"ok": True}
        except subprocess.TimeoutExpired:
            return {"ok": False, "error": "it did not shut down in %d seconds (--force pulls the plug)" % timeout}

    # ---- commands from this program
    def serve(self, server):
        while True:
            c, _ = server.accept()
            threading.Thread(target=self.answer, args=(c,), daemon=True).start()

    def answer(self, c):
        with c, c.makefile("rwb") as f:
            try:
                q = json.loads(f.readline())
                do = q["do"]
                if do == "ready":
                    r = {"ok": self.ready.wait(q["timeout"])}
                elif do == "agent":
                    r = self.ask(q["op"], q["args"], q["timeout"])
                elif do == "screen":
                    self.qmp("screendump", filename=q["file"], format="png")
                    r = {"ok": True}
                elif do == "stop":
                    r = self.stop(q["timeout"])
                elif do == "kill":
                    self.qemu.kill()
                    r = {"ok": True}
                elif do == "pids":
                    r = {"ok": True, "qemu": self.qemu.pid, "keeper": os.getpid(), "ready": self.ready.is_set()}
                else:
                    r = {"ok": False, "error": "unknown request"}
            except (Problem, OSError, ValueError, KeyError) as e:
                r = {"ok": False, "error": str(e)}
            try:
                f.write(json.dumps(r).encode() + b"\n")
            except OSError:
                pass


def connect_out(target, web, allow):
    """Connect for a machine, or say why not.

    The address is looked up once, checked, and that same address is connected
    to: looking it up again to connect would let a name that answers with a
    public address first and 127.0.0.1 second walk straight past the check."""
    host, _, port = target.rpartition(":")
    host = host.strip("[]").rstrip(".").lower()
    if not host or not port.isdigit():
        raise Problem("not an address: %s" % target[:100])
    named = "%s:%s" % (host, port) in allow
    if not web and not named:
        raise Problem("the web is off for this machine")
    try:
        found = socket.getaddrinfo(host, int(port), type=socket.SOCK_STREAM)
    except (OSError, UnicodeError, OverflowError) as e:
        raise Problem("no such host: %s" % e)
    why = None
    for family, kind, proto, _, addr in found:
        if not named and not public(addr[0]):
            why = why or Problem("blocked: %s is a private address" % addr[0])
            continue
        s = socket.socket(family, kind, proto)
        s.settimeout(20)
        try:
            s.connect(addr)
            s.settimeout(None)
            return s
        except OSError as e:
            s.close()
            why = e
    raise why or Problem("no address for %s" % host)


def public(address):
    ip = ipaddress.ip_address(address.split("%")[0])
    # ::ffff:127.0.0.1 and the two tunnel forms carry an IPv4 address inside.
    inner = [ip]
    if ip.version == 6:
        inner += [x for x in (ip.ipv4_mapped, ip.sixtofour) if x]
        if ip in ipaddress.ip_network("64:ff9b::/96"):
            inner.append(ipaddress.ip_address(int(ip) & 0xFFFFFFFF))
    return all(x.is_global and not x.is_multicast for x in inner)


def bind_unix(s, path):
    """Unix socket names stop at 107 bytes and a home folder can be long, so
    go by way of the folder's own descriptor when it is."""
    use_unix(s.bind, path)
    os.chmod(path, 0o600)


def use_unix(call, path):
    if len(os.fsencode(path)) < 100:
        return call(path)
    d = os.open(os.path.dirname(path), os.O_PATH | os.O_CLOEXEC)
    try:
        return call("/proc/self/fd/%d/%s" % (d, os.path.basename(path)))
    finally:
        os.close(d)


def can_direct(path):
    try:
        os.close(os.open(path, os.O_RDWR | os.O_DIRECT))
        return True
    except OSError:
        return False


def die_with_parent():
    # If the keeper is killed, QEMU gets a SIGTERM, which closes its disks
    # properly. A machine nobody holds the link of could not be stopped.
    import ctypes
    ctypes.CDLL(None).prctl(1, signal.SIGTERM)


def host_zone():
    p = os.path.realpath("/etc/localtime")
    return p.split("/zoneinfo/", 1)[1] if "/zoneinfo/" in p else None


# ------------------------------------------------------------ talking to one

def call(name, do, timeout, **q):
    load(name)
    if not running(name):
        raise Problem("%s is off (start it with: start %s)" % (name, name))
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout + 15)
    try:
        use_unix(s.connect, os.path.join(machine_dir(name), "keeper.sock"))
        with s, s.makefile("rwb") as f:
            f.write(json.dumps(dict(q, do=do, timeout=timeout)).encode() + b"\n")
            f.flush()
            line = f.readline()
    except OSError as e:
        raise Problem("%s is not answering: %s" % (name, e))
    if not line:
        raise Problem("%s went off" % name)
    return json.loads(line)


def agent(name, op, timeout=60, **args):
    r = call(name, "agent", timeout, op=op, args=args)
    if not r.get("ok"):
        raise Problem(r.get("error") or "%s failed" % op)
    return r


def real_memory(pid):
    """MB this process really holds: (in RAM, its fair share of what is shared;
    in this computer's own swap)."""
    kb = {}
    try:
        with open("/proc/%d/smaps_rollup" % pid) as f:
            for line in f:
                k, _, v = line.partition(":")
                if k in ("Pss", "SwapPss"):
                    kb[k] = int(v.split()[0])
    except (OSError, ValueError):
        return 0, 0
    return kb.get("Pss", 0) / 1024, kb.get("SwapPss", 0) / 1024


def look(name):
    conf = load(name)
    row = {"name": name, "state": "off", "memory": conf["memory"], "ram": conf["ram"], "swap": conf["swap"],
           "web": conf["web"], "allow": conf["allow"], "cpus": conf["cpus"]}
    disk = os.stat(os.path.join(machine_dir(name), "disk.img"))
    row["disk_used"] = round(disk.st_blocks * 512 / 1048576)
    if not running(name):
        return row
    try:
        p = call(name, "pids", 10)
    except Problem:
        row["state"] = "starting"
        return row
    row["state"] = "on" if p["ready"] else "starting"
    held = [real_memory(p["qemu"]), real_memory(p["keeper"])]
    row["real_ram"] = round(sum(h[0] for h in held))
    if p["ready"]:
        try:
            text = agent(name, "exec", 20, cmd="cat /proc/meminfo", timeout_s=15)["stdout"]
            m = {k: int(v.split()[0]) for k, _, v in (x.partition(":") for x in text.splitlines()) if v.split()}
            row["in_swap"] = round((m["SwapTotal"] - m["SwapFree"]) / 1024)
        except (Problem, KeyError, ValueError):
            row["in_swap"] = None           # too busy to say
    return row


# ------------------------------------------------------------------ commands

def cmd_create(a):
    d = machine_dir(a.name)
    if os.path.exists(d):
        raise Problem("there is already a machine called %s" % a.name)
    conf = {"memory": "swap", "cpus": 2, "web": True, "allow": [], "disk": a.disk or 16384}
    conf.update(MEMORY["swap"])
    apply_settings(conf, a)
    if not 256 <= conf["disk"] <= 1 << 22:
        raise Problem("--disk has to be between 256 and %d" % (1 << 22))
    mkfs = tool("mkfs.ext4")
    tool("mkswap")
    iso = find_iso(a.iso)
    os.makedirs(MACHINES, mode=0o700, exist_ok=True)
    os.makedirs(IMAGES, mode=0o700, exist_ok=True)
    conf["image"] = import_image(iso)
    # Made to one side and moved into place, so a half-made machine is never listed.
    part = os.path.join(MACHINES, ".new-%s-%d" % (a.name, os.getpid()))
    os.mkdir(part, 0o700)
    try:
        path = os.path.join(part, "disk.img")
        sparse(path, conf["disk"])
        # The label is what iso/initramfs-init.sh looks for to keep changes.
        subprocess.run([mkfs, "-q", "-F", "-L", "starx-rw", "-m", "1", path], check=True)
        with open(os.path.join(part, "machine.json"), "w") as f:
            json.dump(conf, f, indent=2, sort_keys=True)
        try:
            os.rename(part, d)
        except OSError:
            raise Problem("there is already a machine called %s" % a.name)
    finally:
        shutil.rmtree(part, ignore_errors=True)
    print("made %s -- %s" % (a.name, describe(conf)))


def cmd_set(a):
    conf = load(a.name)
    before = dict(conf)
    apply_settings(conf, a)
    if conf != before:
        save(a.name, conf)
    print("%s -- %s%s" % (a.name, describe(conf),
                          "\nit is running: this counts from its next start" if running(a.name) else ""))


def desktop_up(name):
    """True once the taskbar is on the screen: the last part of the desktop to arrive.
    (Its place is set before its first picture: 12 to 24 seconds before, on an
    emulated machine with 256 MB.)"""
    r = call(name, "agent", 20, op="exec", args={"cmd": "exec starxctl display", "timeout_s": 15})
    return bool(r["ok"]) and '"starx-bar" at' in r.get("stdout", "")


def cmd_start(a):
    load(a.name)
    tool("qemu-system-x86_64")
    if running(a.name):
        print("%s is already on" % a.name)
        return
    d = machine_dir(a.name)
    with open(os.path.join(d, "keeper.log"), "a") as log:
        p = subprocess.Popen([sys.executable, os.path.abspath(__file__), "_keep", a.name] +
                             (["--window"] if a.window else []),
                             stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True, cwd="/")
    on, began, end = False, time.monotonic(), time.monotonic() + a.timeout
    while time.monotonic() < end:
        if p.poll() is not None:
            with open(os.path.join(d, "keeper.log")) as f:
                raise Problem("%s did not start:\n%s" % (a.name, "".join(f.readlines()[-6:]).rstrip()))
        if a.no_wait and os.path.exists(os.path.join(d, "keeper.sock")):
            print("%s is starting" % a.name)
            return
        try:
            if call(a.name, "ready", 2)["ok"]:
                # The agent answers well before the desktop is up, and the first
                # thing most callers do next is use the desktop.
                if a.no_desktop or desktop_up(a.name):
                    print("%s is on (%.0f seconds)" % (a.name, time.monotonic() - began))
                    return
                on = True
        except Problem:
            pass                            # the keeper is not listening yet
        time.sleep(0.3)
    if on:
        raise Problem("%s is on and takes commands, but its desktop did not come up in %d seconds: "
                      "try  run %s sudo journalctl -t starx" % (a.name, a.timeout, a.name))
    raise Problem("%s is still starting after %d seconds; what it is doing is in %s/console.log" % (
        a.name, a.timeout, d))


def cmd_stop(a):
    load(a.name)
    if not running(a.name):
        print("%s is already off" % a.name)
        return
    try:
        r = call(a.name, "kill" if a.force else "stop", a.timeout)
    except Problem:                         # it can be gone before it gets to say so
        r = {"ok": True}
    if not r.get("ok"):
        raise Problem("%s: %s" % (a.name, r.get("error")))
    end = time.monotonic() + 15
    while running(a.name):
        if time.monotonic() > end:
            raise Problem("%s is off, but its keeper has not finished" % a.name)
        time.sleep(0.1)
    print("%s is off" % a.name)


def cmd_run(a):
    words = a.command[1:] if a.command[:1] == ["--"] else a.command
    if not words:
        raise Problem("say what to run, like: run %s ls -l" % a.name)
    # One word is a shell line, as it is for ssh; several are an exact command.
    line = words[0] if len(words) == 1 else " ".join(quote(w) for w in words)
    more = {} if sys.stdin is None or sys.stdin.isatty() or not a.stdin else {"stdin": sys.stdin.read()}
    r = agent(a.name, "exec", a.timeout + 10, cmd=line, timeout_s=a.timeout, **more)
    sys.stdout.write(r["stdout"])
    sys.stdout.flush()
    sys.stderr.write(r["stderr"])
    if r.get("truncated"):
        sys.stderr.write("(the output was too long, and its middle was left out)\n")
    if r.get("timed_out"):
        raise Problem("stopped after %d seconds (--timeout changes that)" % a.timeout)
    return r["code"] if 0 <= r["code"] <= 255 else 1


def options_first(argv):
    """`run NAME --timeout 5 ls -l`: argparse gives everything after the name to
    the command, so move the options that come right after the name in front."""
    if len(argv) < 2 or argv[0] != "run" or argv[1].startswith("-"):
        return argv
    i = 2
    while i < len(argv):
        if argv[i] == "--stdin" or argv[i].startswith("--timeout="):
            i += 1
        elif argv[i] == "--timeout" and i + 1 < len(argv):
            i += 2
        else:
            break
    return [argv[0]] + argv[2:i] + [argv[1]] + argv[i:]


def quote(w):
    return "'" + w.replace("'", "'\\''") + "'"


def cmd_ctl(a):
    # starxctl takes one message per argument; here the words are one message.
    r = agent(a.name, "exec", 60, cmd="exec starxctl " + quote(" ".join(a.verb)), timeout_s=50)
    sys.stdout.write(r["stdout"])
    sys.stderr.write(r["stderr"])
    return r["code"]


def cmd_screenshot(a):
    out = os.path.abspath(a.file)
    if not os.path.isdir(os.path.dirname(out)):
        raise Problem("there is no folder %s" % os.path.dirname(out))
    r = call(a.name, "screen", 30, file=out)
    if not r.get("ok"):
        raise Problem(r["error"])
    print(out)


def cmd_put(a):
    path = a.path or os.path.basename(a.file)
    if path.endswith("/"):
        path += os.path.basename(a.file)
    with open(a.file, "rb") as f:
        first, sent = True, 0
        while True:
            block = f.read(4 << 20)
            if not block and not first:
                break
            r = agent(a.name, "write_file", 120, path=path, append=not first,
                      data_b64=base64.b64encode(block).decode())
            first, sent = False, sent + len(block)
    print("%s:%s (%d bytes)" % (a.name, r["path"], sent))


def cmd_get(a):
    out = a.file or os.path.basename(a.path.rstrip("/"))
    if os.path.isdir(out):
        out = os.path.join(out, os.path.basename(a.path))
    part, at = "%s.part%d" % (out, os.getpid()), 0
    try:
        with open(part, "wb") as f:
            while True:
                r = agent(a.name, "read_file", 120, path=a.path, offset=at)
                data = base64.b64decode(r["data_b64"])
                f.write(data)
                at += len(data)
                if r["eof"] or not data:
                    break
        os.replace(part, out)
    finally:
        if os.path.exists(part):
            os.unlink(part)
    print("%s (%d bytes)" % (out, at))


def cmd_list(a):
    rows = [look(n) for n in ([a.name] if a.name else names())]
    if a.json:
        print(json.dumps(rows, indent=2))
        return
    if not rows:
        print("no machines yet (make one with: create NAME)")
        return
    wide = max(4, max(len(r["name"]) for r in rows))
    print("%-*s  %-8s  %-8s  %10s  %10s  %10s  %10s" % (
        wide, "NAME", "STATE", "MEMORY", "REAL RAM", "RAM LIMIT", "IN SWAP", "DISK USED"))
    for r in rows:
        mb = ["%d MB" % r[k] if r.get(k) is not None else "-" for k in ("real_ram", "ram", "in_swap", "disk_used")]
        print("%-*s  %-8s  %-8s  %10s  %10s  %10s  %10s" % ((wide, r["name"], r["state"], r["memory"]) + tuple(mb)))


def cmd_delete(a):
    conf, d = load(a.name), machine_dir(a.name)
    if not a.yes:
        raise Problem("this deletes %s and every file in it for good: add --yes if you are sure" % a.name)
    lock = take_lock(a.name)
    if lock is None:
        raise Problem("%s is on: stop it first" % a.name)
    shutil.rmtree(d)
    os.close(lock)
    if not any(load(n)["image"] == conf["image"] for n in names()):
        shutil.rmtree(os.path.join(IMAGES, conf["image"]), ignore_errors=True)
    print("%s is gone" % a.name)


def cmd_keep(a):
    # Held until this process ends; QEMU must not inherit it (O_CLOEXEC).
    lock = take_lock(a.name)
    if lock is None:
        raise Problem("%s is already on" % a.name)
    return 0 if Keeper(a.name).run(a.window) == 0 else 1


def main():
    p = argparse.ArgumentParser(prog="starx-agents.py", description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True, metavar="COMMAND")

    def add(name, func, text, machine=True):
        s = sub.add_parser(name, help=text) if text else sub.add_parser(name)
        s.set_defaults(func=func)
        if machine:
            s.add_argument("name")
        return s

    for name, func, text in (("create", cmd_create, "make a machine"), ("set", cmd_set, "change its settings")):
        s = add(name, func, text)
        s.add_argument("--memory", choices=sorted(MEMORY))
        for opt in ("ram", "swap", "cpus"):
            s.add_argument("--" + opt, type=int)
        s.add_argument("--web", choices=("on", "off"))
        s.add_argument("--allow", action="append", metavar="HOST:PORT")
        if name == "create":
            s.add_argument("--disk", type=int)
            s.add_argument("--iso")
    s = add("start", cmd_start, "boot it")
    s.add_argument("--window", action="store_true", help="show its screen in a window")
    s.add_argument("--no-wait", action="store_true", help="do not wait for it at all")
    s.add_argument("--no-desktop", action="store_true", help="wait until it takes commands, not for its desktop")
    s.add_argument("--timeout", type=int, default=600)
    s = add("stop", cmd_stop, "shut it down")
    s.add_argument("--force", action="store_true", help="pull the plug")
    s.add_argument("--timeout", type=int, default=120)
    s = add("run", cmd_run, "run a command in it")
    s.add_argument("--timeout", type=int, default=120, help="seconds, at most 600")
    s.add_argument("--stdin", action="store_true", help="pass this command's input on")
    s.add_argument("command", nargs=argparse.REMAINDER)
    s = add("ctl", cmd_ctl, "drive its desktop")
    s.add_argument("verb", nargs="+")
    s = add("screenshot", cmd_screenshot, "save its screen")
    s.add_argument("file")
    s = add("put", cmd_put, "copy a file in")
    s.add_argument("file")
    s.add_argument("path", nargs="?")
    s = add("get", cmd_get, "copy a file out")
    s.add_argument("path")
    s.add_argument("file", nargs="?")
    s = add("list", cmd_list, "every machine", machine=False)
    s.add_argument("name", nargs="?")
    s.add_argument("--json", action="store_true")
    s = add("delete", cmd_delete, "delete it for good")
    s.add_argument("--yes", action="store_true")
    s = add("_keep", cmd_keep, None)
    s.add_argument("--window", action="store_true")

    a = p.parse_args(options_first(sys.argv[1:]))
    try:
        return a.func(a) or 0
    except Problem as e:
        print("starx-agents: %s" % e, file=sys.stderr)
        return 1
    except subprocess.CalledProcessError as e:
        print("starx-agents: %s failed (%d)" % (e.cmd[0], e.returncode), file=sys.stderr)
        return 1
    except OSError as e:
        print("starx-agents: %s" % e, file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        return 130


if __name__ == "__main__":
    sys.exit(main())
