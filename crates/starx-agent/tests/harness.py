#!/usr/bin/env python3
"""Host-side test harness for starx-agent.

Plays orbitvm's end of the Orbit link (contract section 3) over the agent's
--tcp test transport: sends requests, checks replies and events, and acts as
the host side of web-proxy channels -- making the real TCP connections, but
only to servers on this machine (names ending in .test resolve to 127.0.0.1,
everything else is refused). Run it through run-tests.sh, which puts the
whole thing in a network namespace with nothing but loopback, so no test can
reach the internet even by mistake.

Sections: link, exec, files, msgpart, sysinfo, ui, proxy, browser, memory.
"""
import base64
import hashlib
import http.server
import json
import os
import queue
import random
import re
import shutil
import socket
import socketserver
import struct
import subprocess
import sys
import threading
import time
import traceback

HERE = os.path.dirname(os.path.abspath(__file__))
AGENT = os.environ.get("AGENT") or os.path.expanduser(
    "~/.cache/starx/agent-target/x86_64-unknown-linux-musl/release/starx-agent")
WORK = os.path.expanduser("~/.cache/starx/agent-test/run")
FIREFOX = os.environ.get("FIREFOX") or os.path.expanduser("~/.cache/starx/iso/rootfs/opt/firefox/firefox")
LINK_PORT, PROXY_PORT, MN_PORT, WEB_PORT, ECHO_PORT = 47001, 47128, 47828, 47080, 47007
SITE = "http://site.test:%d" % WEB_PORT

MSG, MSGPART, OPEN, OPENED, REFUSED, DATA, EOF, CLOSE, CREDIT = 1, 2, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16
WINDOW = 256 * 1024
ONLY = set(sys.argv[1:])

results = []


def log(*a):
    print(*a, flush=True)


# --------------------------------------------------------------------- host end

class Chan:
    def __init__(self, host, cid, target):
        self.host, self.cid, self.target = host, cid, target
        self.sock = None
        self.window = WINDOW          # what we may still send as DATA
        self.agent_inflight = 0       # DATA from the agent not yet credited
        self.cv = threading.Condition()
        self.outq = queue.Queue()     # bytes for upstream, None = EOF
        self.closed = False


class Host:
    """The host end of the Orbit link."""

    def __init__(self, port=LINK_PORT):
        deadline = time.time() + 10
        while True:
            try:
                self.sock = socket.create_connection(("127.0.0.1", port), timeout=5)
                break
            except OSError:
                if time.time() > deadline:
                    raise
                time.sleep(0.1)
        self.sock.settimeout(None)
        self.wlock = threading.Lock()
        self.cv = threading.Condition()
        self.replies = {}
        self.events = queue.Queue()
        self.next_id = 1
        self.chans = {}
        self.parts = b""
        self.msgpart = False
        self.violations = []
        self.opens = []
        self.raw_msgs = []
        self.alive = True
        threading.Thread(target=self._read, daemon=True).start()

    def close(self):
        self.alive = False
        try:
            self.sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        self.sock.close()

    def send_frame(self, kind, chan, payload=b""):
        hdr = struct.pack("<IBI", len(payload) + 5, kind, chan)
        with self.wlock:
            self.sock.sendall(hdr + payload)

    def send_raw(self, data):
        with self.wlock:
            self.sock.sendall(data)

    def send_msg(self, obj):
        data = json.dumps(obj).encode()
        if len(data) <= 65536:
            self.send_frame(MSG, 0, data)
            return
        assert self.msgpart, "message too big without msgpart"
        pieces = [data[i:i + 65536] for i in range(0, len(data), 65536)]
        for p in pieces[:-1]:
            self.send_frame(MSGPART, 0, p)
        self.send_frame(MSG, 0, pieces[-1])

    def request(self, op, timeout=60, **args):
        assert "id" not in args, "the request id is the harness's"
        with self.cv:
            rid = self.next_id
            self.next_id += 1
        msg = {"id": rid, "op": op}
        msg.update(args)
        self.send_msg(msg)
        deadline = time.time() + timeout
        with self.cv:
            while rid not in self.replies:
                left = deadline - time.time()
                if left <= 0:
                    raise TimeoutError("no reply to %s in %ss" % (op, timeout))
                self.cv.wait(left)
            return self.replies.pop(rid)

    def ok(self, op, timeout=60, **args):
        r = self.request(op, timeout=timeout, **args)
        if not r.get("ok"):
            raise AssertionError("%s failed: %s" % (op, r.get("error")))
        return r

    def event(self, name, timeout=10):
        deadline = time.time() + timeout
        while True:
            left = deadline - time.time()
            if left <= 0:
                raise TimeoutError("no %s event" % name)
            e = self.events.get(timeout=left)
            if e.get("event") == name:
                return e

    # ---- reader
    def _read(self):
        buf = b""
        try:
            while self.alive:
                d = self.sock.recv(262144)
                if not d:
                    break
                buf += d
                while len(buf) >= 9:
                    ln, kind, chan = struct.unpack("<IBI", buf[:9])
                    if ln < 5 or ln > 65541:
                        self.violations.append("bad frame length %d" % ln)
                        buf = buf[1:]
                        continue
                    if len(buf) < 4 + ln:
                        break
                    payload = buf[9:4 + ln]
                    buf = buf[4 + ln:]
                    self._frame(kind, chan, payload)
        except OSError:
            pass
        self.alive = False

    def _frame(self, kind, chan, payload):
        if kind == MSGPART:
            self.parts += payload
            return
        if kind == MSG:
            data = self.parts + payload
            self.parts = b""
            self.raw_msgs.append(len(data))
            obj = json.loads(data.decode())
            if "id" in obj and "ok" in obj:
                with self.cv:
                    self.replies[obj["id"]] = obj
                    self.cv.notify_all()
            else:
                self.events.put(obj)
            return
        if kind == OPEN:
            self.opens.append(payload.decode())
            threading.Thread(target=self._open, args=(chan, payload.decode()), daemon=True).start()
            return
        c = self.chans.get(chan)
        if kind == CLOSE:
            if c:
                c.closed = True
                self.chans.pop(chan, None)
                try:
                    c.sock.close()
                except Exception:
                    pass
                with c.cv:
                    c.cv.notify_all()
            return
        if c is None:
            return
        if kind == DATA:
            c.agent_inflight += len(payload)
            if c.agent_inflight > WINDOW:
                self.violations.append("chan %d: agent sent %d bytes beyond credit" % (chan, c.agent_inflight - WINDOW))
            if len(payload) > 65536:
                self.violations.append("DATA frame of %d bytes" % len(payload))
            c.outq.put(payload)
        elif kind == EOF:
            c.outq.put(None)
        elif kind == CREDIT:
            n = struct.unpack("<I", payload[:4])[0]
            with c.cv:
                c.window += n
                c.cv.notify_all()

    def _open(self, chan, target):
        host, _, port = target.rpartition(":")
        host = host.strip("[]")
        if host == "blocked.test":
            self.send_frame(REFUSED, chan, b"blocked: private address")
            return
        if not (host.endswith(".test") or host in ("127.0.0.1", "localhost")):
            self.send_frame(REFUSED, chan, b"dns: no internet in tests")
            return
        try:
            s = socket.create_connection(("127.0.0.1", int(port)), timeout=5)
            s.settimeout(None)
        except OSError as e:
            self.send_frame(REFUSED, chan, ("connect: %s" % e).encode())
            return
        c = Chan(self, chan, target)
        c.sock = s
        self.chans[chan] = c
        self.send_frame(OPENED, chan)
        threading.Thread(target=self._upstream_reader, args=(c,), daemon=True).start()
        threading.Thread(target=self._upstream_writer, args=(c,), daemon=True).start()

    def _upstream_writer(self, c):
        while not c.closed:
            try:
                d = c.outq.get(timeout=0.5)
            except queue.Empty:
                continue
            try:
                if d is None:
                    c.sock.shutdown(socket.SHUT_WR)
                    return
                c.sock.sendall(d)
                c.agent_inflight -= len(d)
                self.send_frame(CREDIT, c.cid, struct.pack("<I", len(d)))
            except OSError:
                return

    def _upstream_reader(self, c):
        while not c.closed:
            with c.cv:
                while c.window <= 0 and not c.closed:
                    c.cv.wait(1)
                want = min(65536, c.window)
            if c.closed:
                return
            try:
                d = c.sock.recv(want)
            except OSError:
                d = None
            if c.closed:
                return
            if d is None:
                self.send_frame(CLOSE, c.cid)
                self.chans.pop(c.cid, None)
                c.closed = True
                return
            if not d:
                self.send_frame(EOF, c.cid)
                return
            with c.cv:
                c.window -= len(d)
            self.send_frame(DATA, c.cid, d)


# --------------------------------------------------------------------- local servers

class Handler(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *a, **kw):
        super().__init__(*a, directory=os.path.join(WORK, "site"), **kw)

    def log_message(self, *a):
        pass

    def do_POST(self):
        n = int(self.headers.get("Content-Length", "0"))
        body = b""
        while len(body) < n:
            chunk = self.rfile.read(min(65536, n - len(body)))
            if not chunk:
                break
            body += chunk
        out = json.dumps({"len": len(body), "sha256": hashlib.sha256(body).hexdigest(),
                          "path": self.path}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)


class ThreadingHTTP(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def echo_server():
    srv = socket.socket()
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", ECHO_PORT))
    srv.listen(64)

    def serve(c):
        try:
            while True:
                d = c.recv(65536)
                if not d:
                    c.shutdown(socket.SHUT_WR)
                    break
                c.sendall(d)
        except OSError:
            pass
        finally:
            c.close()

    def loop():
        while True:
            c, _ = srv.accept()
            threading.Thread(target=serve, args=(c,), daemon=True).start()
    threading.Thread(target=loop, daemon=True).start()


class FakeCompositor:
    """Speaks the Starx compositor's control-socket verbs, with its reply formats."""

    def __init__(self, d):
        self.path = os.path.join(d, "starx-1-ctl")
        if os.path.exists(self.path):
            os.unlink(self.path)
        self.s = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
        self.s.bind(self.path)
        self.current = 1
        self.log = []
        self.windows = [
            dict(id="a1", x=0, y=0, w=800, h=600, state="focused", app="foot", title="Terminal"),
            dict(id="b2", x=10, y=20, w=1280, h=760, state="workspace-2", app="firefox", title="Starx \u2014 Firefox"),
            dict(id="c3", x=0, y=0, w=300, h=200, state="minimized", app="-", title=""),
        ]
        threading.Thread(target=self.loop, daemon=True).start()

    def loop(self):
        while True:
            data, addr = self.s.recvfrom(4096)
            verb = data.decode().strip()
            self.log.append(verb)
            reply = self.handle(verb)
            if addr:
                try:
                    self.s.sendto(reply.encode(), addr)
                except OSError:
                    pass

    NAMES = ["Ace", "Nova", "Pebble", "Lumen"]
    clipboard_verbs = False   # the verbs proposed to guest-image (not in Starx yet)
    clip = ""

    def handle(self, v):
        if self.clipboard_verbs and v == "clipboard":
            return "clipboard\n" + self.clip
        if self.clipboard_verbs and v.startswith("clipboard set "):
            self.clip = v[len("clipboard set "):]
            return "ok"
        if v == "desktops":
            return "desktops " + " ".join(self.NAMES)
        if v.startswith("workspace ") and v.split(" ", 1)[1] in self.NAMES:
            v = "workspace %d" % (self.NAMES.index(v.split(" ", 1)[1]) + 1)
        if v == "list":
            if not self.windows:
                return "ok none"
            return "".join("window %s %d %d %d %d %s %s %s\n" % (w["id"], w["x"], w["y"], w["w"], w["h"], w["state"], w["app"], w["title"]) for w in self.windows)
        if v == "workspace":
            return "workspace %d 0011" % self.current
        if v.startswith("workspace "):
            a = v.split(" ", 1)[1]
            if a.isdigit() and 1 <= int(a) <= 4:
                self.current = int(a)
                return "ok workspace %d" % self.current
            return "err workspace: %s; 1..4, next or prev" % a
        if v.startswith("focus ") or v.startswith("close "):
            verb, wid = v.split(" ", 1)
            for w in self.windows:
                if w["id"] == wid:
                    if verb == "focus":
                        for o in self.windows:
                            if o["state"] == "focused":
                                o["state"] = "normal"
                        w["state"] = "focused"
                    else:
                        self.windows.remove(w)
                    return "ok"
            return "err no window %s" % wid
        return "err unknown verb: %s; send help for the list" % v.split(" ")[0]


# --------------------------------------------------------------------- test plumbing

def test(section):
    def deco(fn):
        fn.section = section
        TESTS.append(fn)
        return fn
    return deco


TESTS = []


def check(cond, what):
    if not cond:
        raise AssertionError(what)


def start_agent(extra_env=None, args=None, link_port=LINK_PORT, proxy_port=PROXY_PORT):
    env = dict(os.environ)
    env["HOME"] = os.path.join(WORK, "home")
    env["STARX_RUNTIME_DIR"] = os.path.join(WORK, "runtime")
    env["STARX_AGENT_FIREFOX_HEADLESS"] = "1"
    # Test-only: the headless test Firefox has a fresh profile whose Terms of
    # Use nobody has agreed to (and nothing here agrees to them); the agent
    # would rightly refuse browser ops. t_browser_terms_gate checks that.
    env["STARX_AGENT_TEST_SKIP_TERMS_CHECK"] = "1"
    # The throwaway test Firefox runs in Firefox's stock automation mode (as
    # in any WebDriver test run). The agent's own default, and Starx Lite's
    # profile, turn that mode's consent shortcuts off; see browser.rs.
    env["STARX_AGENT_TEST_FIREFOX_AUTOMATION"] = "1"
    env["STARX_FIREFOX"] = FIREFOX
    env["STARX_AGENT_DEBUG"] = os.environ.get("STARX_AGENT_DEBUG", "1")
    env.pop("XDG_RUNTIME_DIR", None)
    for k, v in (extra_env or {}).items():
        if v is None:
            env.pop(k, None)
        else:
            env[k] = v
    argv = [AGENT, "--tcp", str(link_port), "--proxy-port", str(proxy_port), "--marionette-port", str(MN_PORT)]
    argv += args or []
    errlog = open(os.path.join(WORK, "agent.log"), "ab")
    return subprocess.Popen(argv, env=env, stdin=subprocess.DEVNULL, stdout=errlog, stderr=errlog)


def rss_kb(pid):
    with open("/proc/%d/status" % pid) as f:
        for line in f:
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
    return 0


def proxy_get(url, data=None, timeout=30):
    """Fetch through the agent's proxy with a raw socket (absolute-URI form)."""
    s = socket.create_connection(("127.0.0.1", PROXY_PORT), timeout=timeout)
    method = "POST" if data is not None else "GET"
    req = "%s %s HTTP/1.1\r\nHost: %s\r\nUser-Agent: harness\r\nProxy-Connection: keep-alive\r\n" % (
        method, url, url.split("/")[2])
    if data is not None:
        req += "Content-Length: %d\r\n" % len(data)
    req += "\r\n"
    s.sendall(req.encode() + (data or b""))
    resp = b""
    while True:
        d = s.recv(262144)
        if not d:
            break
        resp += d
    s.close()
    head, _, body = resp.partition(b"\r\n\r\n")
    return head.decode(errors="replace"), body


# --------------------------------------------------------------------- tests: link

@test("link")
def t_hello_on_connect(h, ctx):
    e = ctx["hello"]
    for k in ("agent", "version", "os", "screen", "desktops"):
        check(k in e, "hello has %s" % k)
    check(e["agent"] == "starx-agent", "agent name")
    check(isinstance(e["screen"].get("w"), int) and isinstance(e["screen"].get("h"), int), "screen w/h")
    check("msgpart" in e.get("features", []), "advertises msgpart")
    return "hello: %s" % json.dumps(e)


@test("link")
def t_hello_op(h, ctx):
    h.send_msg({"op": "hello"})
    e = h.event("hello")
    r = h.ok("hello")
    check(r.get("agent") == "starx-agent" and "event" not in r, "hello with id gets a reply too")
    return "event + reply"


@test("link")
def t_bad_messages(h, ctx):
    h.send_frame(MSG, 0, b"{not json")
    e = h.event("error")
    check("bad JSON" in e["error"], e)
    h.send_frame(MSG, 0, b"[1,2]")
    e = h.event("error")
    r = h.request("no.such.op")
    check(not r["ok"] and "unknown op" in r["error"], r)
    h.send_frame(MSG, 0, json.dumps({"id": 991}).encode())
    r = h.request("ping")
    check(r["ok"] and r.get("pong"), "still alive after bad input")
    return "bad JSON/non-object/missing op/unknown op all answered; still alive"


@test("link")
def t_garbage_and_split_frames(h, ctx):
    # Junk bytes between frames, then a request delivered one byte at a time.
    h.send_raw(b"\xff\xfe\x00junk\x01\x02" * 10)
    msg = json.dumps({"id": 777, "op": "ping"}).encode()
    frame = struct.pack("<IBI", len(msg) + 5, MSG, 0) + msg
    for b in frame:
        h.send_raw(bytes([b]))
    with h.cv:
        deadline = time.time() + 10
        while 777 not in h.replies and time.time() < deadline:
            h.cv.wait(0.5)
        r = h.replies.pop(777, None)
    check(r and r["ok"], "reply after garbage + byte-wise frame")
    return "resynced"


@test("link")
def t_ops_list(h, ctx):
    r = h.ok("ops")
    for op in ("exec", "browser.read", "ui.launch", "clipboard.get", "power.shutdown"):
        check(op in r["ops"], op)
    return "%d ops" % len(r["ops"])


# --------------------------------------------------------------------- tests: exec

@test("exec")
def t_exec_basic(h, ctx):
    r = h.ok("exec", cmd="echo hello; echo oops >&2; exit 7")
    check(r["stdout"] == "hello\n" and r["stderr"] == "oops\n" and r["code"] == 7, r)
    check(r["timed_out"] is False and r["truncated"] is False, r)
    return "code 7, both streams"


@test("exec")
def t_exec_stdin_cwd_env(h, ctx):
    r = h.ok("exec", cmd="cat; pwd; echo $http_proxy", stdin="from stdin\n", cwd="/tmp")
    check(r["stdout"] == "from stdin\n/tmp\nhttp://127.0.0.1:%d\n" % PROXY_PORT, r)
    r = h.ok("exec", cmd="pwd")
    check(r["stdout"].strip() == os.path.join(WORK, "home"), "default cwd is home: %r" % r["stdout"])
    r = h.request("exec", cmd="true", cwd="/no/such/dir")
    check(not r["ok"], "bad cwd refused")
    return "stdin, cwd, proxy env"


@test("exec")
def t_exec_timeout(h, ctx):
    t = time.time()
    r = h.ok("exec", cmd="echo before; sleep 30; echo after", timeout_s=1)
    el = time.time() - t
    check(r["timed_out"] and "before" in r["stdout"] and "after" not in r["stdout"], r)
    check(el < 5, "took %.1fs" % el)
    # The whole process group goes, not just the shell.
    r = h.ok("exec", cmd="(sleep 40; echo grandchild) & sleep 40", timeout_s=1)
    time.sleep(0.5)
    out = subprocess.run(["pgrep", "-f", "sleep 40"], capture_output=True, text=True).stdout.strip()
    check(out == "", "grandchild survived: %s" % out)
    return "killed after %.1fs, group gone" % el


@test("exec")
def t_exec_big_output(h, ctx):
    r = h.ok("exec", cmd="seq 1 200000")
    check(r["truncated"], "truncated")
    check(r["stdout"].startswith("1\n2\n3\n") and r["stdout"].rstrip().endswith("200000"), "head and tail kept")
    check(max(h.raw_msgs[-1:]) <= 65536, "reply fits one frame")
    r = h.ok("exec", cmd="head -c 3000 /dev/urandom")
    check(isinstance(r["stdout"], str), "binary output survives as text")
    r = h.ok("exec", cmd="printf 'caf\\303\\251 \\346\\227\\245\\n'")
    check(r["stdout"] == "caf\u00e9 \u65e5\n", r["stdout"])
    return "seq 200000 cut to %d chars" % len(r["stdout"])


@test("exec")
def t_exec_parallel_and_busy(h, ctx):
    t = time.time()
    out = []

    def one(i):
        out.append(h.ok("exec", cmd="sleep 1; echo %d" % i))
    ths = [threading.Thread(target=one, args=(i,)) for i in range(6)]
    [x.start() for x in ths]
    [x.join() for x in ths]
    el = time.time() - t
    check(len(out) == 6 and el < 3.5, "6 parallel 1s execs took %.1fs" % el)
    # More than 16 at once: the extras are refused, not queued forever.
    res = []

    def slow(i):
        res.append(h.request("exec", cmd="sleep 2"))
    ths = [threading.Thread(target=slow, args=(i,)) for i in range(20)]
    [x.start() for x in ths]
    [x.join() for x in ths]
    busy = [r for r in res if not r["ok"] and "busy" in r.get("error", "")]
    check(len(busy) >= 1 and len([r for r in res if r["ok"]]) >= 16, "busy=%d" % len(busy))
    return "parallel %.1fs; %d of 20 refused as busy" % (el, len(busy))


@test("exec")
def t_exec_no_root(h, ctx):
    r = h.ok("exec", cmd="id -u")
    check(r["stdout"].strip() == str(os.getuid()), "runs as the test user here")
    return "uid %s (root path is checked by `starx-agent selftest` in the VM)" % r["stdout"].strip()


# --------------------------------------------------------------------- tests: files

@test("files")
def t_files_roundtrip(h, ctx):
    data = bytes(range(256)) * 40
    r = h.ok("write_file", path="sub/dir/f.bin", data_b64=base64.b64encode(data).decode(), mkdirs=True)
    check(r["written"] == len(data), r)
    r = h.ok("write_file", path="~/sub/dir/f.bin", data_b64=base64.b64encode(b"tail").decode(), append=True)
    r = h.ok("read_file", path="sub/dir/f.bin")
    back = base64.b64decode(r["data_b64"])
    check(back == data + b"tail" and r["size"] == len(data) + 4 and r["eof"], "round trip")
    r = h.ok("list_dir", path="~/sub")
    check(r["entries"] == [{"name": "dir", "type": "dir", "size": r["entries"][0]["size"], "mtime": r["entries"][0]["mtime"]}], r)
    os.symlink("dir/f.bin", os.path.join(WORK, "home", "sub", "lnk"))
    r = h.ok("list_dir", path="~/sub")
    types = {e["name"]: e["type"] for e in r["entries"]}
    check(types == {"dir": "dir", "lnk": "link"}, types)
    return "binary round trip, append, mkdirs, list types"


@test("files")
def t_files_errors(h, ctx):
    r = h.request("read_file", path="/no/such/file")
    check(not r["ok"] and "No such file" in r["error"], r)
    r = h.request("read_file", path="~")
    check(not r["ok"] and "directory" in r["error"], r)
    r = h.request("write_file", path="x.txt", data_b64="!!!")
    check(not r["ok"] and "base64" in r["error"], r)
    r = h.request("write_file", path="x.txt")
    check(not r["ok"], r)
    r = h.request("list_dir", path="/no/such/dir")
    check(not r["ok"], r)
    os.mkfifo(os.path.join(WORK, "home", "a-pipe"))
    t = time.time()
    r = h.request("read_file", path="a-pipe", timeout=10)
    check(not r["ok"] and "not a regular file" in r["error"] and time.time() - t < 2, r)
    r = h.request("write_file", path="a-pipe", data_b64="eA==", timeout=10)
    check(not r["ok"] and "not a regular file" in r["error"], r)
    return "errors are plain; a pipe is refused instead of hanging"


@test("files")
def t_files_paging(h, ctx):
    big = os.urandom(300000)
    with open(os.path.join(WORK, "home", "big.bin"), "wb") as f:
        f.write(big)
    r = h.ok("read_file", path="big.bin")
    check(r["truncated"] and r["size"] == len(big) and r["read"] < 65536, "single frame read is cut: read=%d" % r["read"])
    got = b""
    off = 0
    n = 0
    while True:
        r = h.ok("read_file", path="big.bin", offset=off)
        chunk = base64.b64decode(r["data_b64"])
        got += chunk
        off += len(chunk)
        n += 1
        if r["eof"]:
            break
        check(n < 50, "too many pages")
    check(got == big, "paged read reassembles the file")
    r = h.ok("read_file", path="/proc/self/status", max_bytes=100)
    check(r["read"] == 100, "proc file read")
    return "300 KB in %d pages" % n


@test("msgpart")
def t_msgpart(h, ctx):
    h.msgpart = True
    h.send_msg({"op": "hello", "features": ["msgpart"]})
    h.event("hello")
    before = len(h.raw_msgs)
    r = h.ok("read_file", path="big.bin")
    big = open(os.path.join(WORK, "home", "big.bin"), "rb").read()
    check(base64.b64decode(r["data_b64"]) == big and r["eof"], "whole 300 KB in one (split) reply")
    check(h.raw_msgs[-1] > 65536, "reply was bigger than a frame")
    payload = os.urandom(500000)
    r = h.ok("write_file", path="big2.bin", data_b64=base64.b64encode(payload).decode())
    check(open(os.path.join(WORK, "home", "big2.bin"), "rb").read() == payload, "big write via MSGPART")
    r = h.ok("exec", cmd="seq 1 40000")
    check(not r["truncated"] and r["stdout"].count("\n") == 40000, "full exec output with msgpart")
    # And back to single frames for the rest of the run.
    h.msgpart = False
    h.send_msg({"op": "hello", "features": []})
    h.event("hello")
    r = h.ok("read_file", path="big.bin")
    check(r["truncated"], "back to one-frame replies")
    return "read 300 KB / wrote 500 KB / exec 40000 lines with split messages"


@test("sysinfo")
def t_sysinfo(h, ctx):
    r = h.ok("sysinfo")
    for k in ("uptime_s", "mem_total_kb", "mem_avail_kb", "load1", "disk_total_kb", "disk_used_kb", "firefox"):
        check(k in r, k)
    check(r["mem_total_kb"] > 0 and r["disk_total_kb"] > 0, r)
    return "rss %s KB" % r.get("agent_rss_kb")


# --------------------------------------------------------------------- tests: ui

@test("ui")
def t_ui_windows(h, ctx):
    fc = ctx["comp"]
    r = h.ok("ui.windows")
    w = {x["id"]: x for x in r["windows"]}
    check(set(w) == {"a1", "b2", "c3"}, w)
    check(w["a1"]["focused"] and w["a1"]["app_id"] == "foot" and w["a1"]["desktop"] == 1, w["a1"])
    check(w["b2"]["desktop"] == 2 and w["b2"]["title"] == "Starx \u2014 Firefox" and w["b2"]["w"] == 1280, w["b2"])
    check(w["b2"]["desktop_name"] == "Nova" and w["a1"]["desktop_name"] == "Ace", w)
    r = h.ok("ui.desktops")
    check([d["name"] for d in r["desktops"]] == ["Ace", "Nova", "Pebble", "Lumen"] and r["current"] == 1, r)
    check(w["c3"]["minimized"] and w["c3"]["app_id"] == "", w["c3"])
    return "3 windows parsed"


@test("ui")
def t_ui_actions(h, ctx):
    fc = ctx["comp"]
    h.ok("ui.focus", window="b2")
    check(fc.log[-1] == "focus b2", fc.log[-3:])
    r = h.request("ui.focus", window="zz")
    check(not r["ok"] and "no window zz" in r["error"], r)
    r = h.ok("ui.desktop", n="Lumen")
    check(r["n"] == 4 and r["name"] == "Lumen" and fc.current == 4, r)
    r = h.ok("ui.desktop", n=3)
    check(r["n"] == 3 and r["name"] == "Pebble" and fc.current == 3, r)
    r = h.request("ui.desktop", n=9)
    check(not r["ok"] and "Ace, Nova, Pebble, Lumen" in r["error"], r)
    h.ok("ui.close", window="c3")
    check(fc.log[-1] == "close c3", fc.log[-3:])
    # A string "id" with a numeric request id cannot both exist; the raw
    # form {"id": "a1", "op": "ui.focus"} (string id) is still understood.
    h.send_msg({"id": "a1", "op": "ui.focus"})
    with h.cv:
        deadline = time.time() + 10
        while "a1" not in h.replies and time.time() < deadline:
            h.cv.wait(0.5)
        rr = h.replies.pop("a1", None)
    check(rr and rr["ok"] and fc.log[-1] == "focus a1", rr)
    r = h.ok("ui.windows")
    check(len(r["windows"]) == 2 and r["desktop"] == 3, r)
    r = h.request("ui.focus")
    check(not r["ok"], "missing id")
    return "focus/close/desktop reach the compositor with its verbs"


@test("ui")
def t_ui_launch_program(h, ctx):
    t = time.time()
    r = h.ok("ui.launch", app="sleep", args=["1"], desktop="Nova", timeout=30)
    check(r["pid"] > 0 and ctx["comp"].current == 2, r)
    return "pid %d on desktop 2 (%.1fs)" % (r["pid"], time.time() - t)


@test("ui")
def t_clipboard(h, ctx):
    fc = ctx["comp"]
    # Today's compositor: no clipboard verbs, so wl-clipboard is used.
    r = h.request("clipboard.get")
    if not shutil.which("wl-paste"):
        check(not r["ok"] and "wl-paste" in r["error"], r)
    first = r.get("error")
    # With the proposed verbs, the compositor's clipboard is used directly.
    fc.clipboard_verbs = True
    try:
        h.ok("clipboard.set", text="café 日本 line1\nline2")
        r = h.ok("clipboard.get")
        check(r["text"] == "café 日本 line1\nline2", r)
    finally:
        fc.clipboard_verbs = False
    return "fallback: %s; compositor verbs: round trip ok" % first


# --------------------------------------------------------------------- tests: proxy

@test("proxy")
def t_proxy_http_get(h, ctx):
    head, body = proxy_get(SITE + "/page2.html")
    check(head.startswith("HTTP/1.0 200") or head.startswith("HTTP/1.1 200"), head)
    check(b"You reached the second page" in body, body[:200])
    check("Connection: close" in head, head)
    big = open(os.path.join(WORK, "site", "big.bin"), "rb").read()
    t = time.time()
    head, body = proxy_get(SITE + "/big.bin")
    el = time.time() - t
    check(hashlib.sha256(body).digest() == hashlib.sha256(big).digest(), "5 MB body intact (%d bytes)" % len(body))
    return "page + 5 MB in %.2fs (%.1f MB/s)" % (el, len(big) / el / 1e6)


@test("proxy")
def t_proxy_post(h, ctx):
    data = os.urandom(1500000)
    head, body = proxy_get(SITE + "/upload", data=data)
    j = json.loads(body)
    check(j["len"] == len(data) and j["sha256"] == hashlib.sha256(data).hexdigest(), j)
    return "1.5 MB POST body intact"


@test("proxy")
def t_proxy_connect_echo(h, ctx):
    s = socket.create_connection(("127.0.0.1", PROXY_PORT), timeout=30)
    s.sendall(b"CONNECT echo.test:%d HTTP/1.1\r\nHost: echo.test\r\n\r\n" % ECHO_PORT)
    resp = b""
    while b"\r\n\r\n" not in resp:
        resp += s.recv(1024)
    check(resp.startswith(b"HTTP/1.1 200"), resp)
    data = os.urandom(3 * 1024 * 1024)
    got = bytearray(resp.split(b"\r\n\r\n", 1)[1])

    def send():
        s.sendall(data)
        s.shutdown(socket.SHUT_WR)  # half close: the echo server answers EOF after echoing
    th = threading.Thread(target=send)
    t = time.time()
    th.start()
    while True:
        d = s.recv(262144)
        if not d:
            break
        got += d
    th.join()
    el = time.time() - t
    s.close()
    check(bytes(got) == data, "3 MB echoed intact (%d of %d)" % (len(got), len(data)))
    return "3 MB both ways + half-close in %.2fs" % el


@test("proxy")
def t_proxy_refused_and_bad(h, ctx):
    s = socket.create_connection(("127.0.0.1", PROXY_PORT), timeout=10)
    s.sendall(b"CONNECT blocked.test:443 HTTP/1.1\r\n\r\n")
    resp = s.recv(4096)
    check(resp.startswith(b"HTTP/1.1 502") and b"blocked: private address" in resp, resp)
    s.close()
    head, body = proxy_get("http://www.example.com/")
    check(head.startswith("HTTP/1.1 502") and b"no internet in tests" in body, head)
    for req, code in ((b"garbage\r\n\r\n", b"400"), (b"GET https://x.test/ HTTP/1.1\r\n\r\n", b"501"),
                      (b"GET / HTTP/1.1\r\n\r\n", b"200"), (b"CONNECT nope HTTP/1.1\r\n\r\n", b"400")):
        s = socket.create_connection(("127.0.0.1", PROXY_PORT), timeout=10)
        s.sendall(req)
        resp = b""
        while True:
            d = s.recv(4096)
            if not d:
                break
            resp += d
        s.close()
        check(resp.split(b" ")[1] == code, (req, resp[:80]))
    return "REFUSED -> 502 with reason; bad requests 400/501; status page"


@test("proxy")
def t_proxy_parallel(h, ctx):
    errors = []
    big = hashlib.sha256(open(os.path.join(WORK, "site", "big.bin"), "rb").read()).digest()

    def one(i):
        try:
            if i % 2:
                head, body = proxy_get(SITE + "/big.bin", timeout=120)
                if hashlib.sha256(body).digest() != big:
                    errors.append("big %d corrupt" % i)
            else:
                head, body = proxy_get(SITE + "/page2.html")
                if b"second page" not in body:
                    errors.append("page %d" % i)
        except Exception as e:
            errors.append("%d: %s" % (i, e))
    t = time.time()
    ths = [threading.Thread(target=one, args=(i,)) for i in range(24)]
    [x.start() for x in ths]
    [x.join() for x in ths]
    check(not errors, errors)
    time.sleep(0.5)
    check(not h.chans, "channels left open: %s" % list(h.chans))
    check(not h.violations, h.violations)
    return "24 parallel (12 x 5 MB) in %.1fs; no credit violations, all channels closed" % (time.time() - t)


@test("proxy")
def t_proxy_client_aborts(h, ctx):
    # Browser hangs up mid-download: the channel must be closed, not leaked.
    for _ in range(5):
        s = socket.create_connection(("127.0.0.1", PROXY_PORT), timeout=10)
        s.sendall(("GET %s/big.bin HTTP/1.1\r\nHost: site.test\r\n\r\n" % SITE).encode())
        s.recv(10000)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
        s.close()  # RST
    deadline = time.time() + 10
    while h.chans and time.time() < deadline:
        time.sleep(0.2)
    check(not h.chans, "channels left: %s" % list(h.chans))
    r = h.ok("ping")
    return "5 aborted downloads cleaned up"


@test("proxy")
def t_proxy_offline_mode(h, ctx):
    # --offline (or starx.offline=1 on the kernel command line): only loopback
    # destinations are opened; everything else is refused in the guest and
    # never reaches the host.
    a3 = start_agent(args=["--offline"], link_port=LINK_PORT + 200, proxy_port=PROXY_PORT + 200)
    try:
        h3 = Host(LINK_PORT + 200)
        e = h3.event("hello")
        check(e.get("offline") is True, e)

        def get(url):
            s = socket.create_connection(("127.0.0.1", PROXY_PORT + 200), timeout=10)
            s.sendall(("GET %s HTTP/1.1\r\nHost: x\r\n\r\n" % url).encode())
            resp = b""
            while True:
                d = s.recv(65536)
                if not d:
                    break
                resp += d
            s.close()
            return resp
        r = get(SITE + "/page2.html")
        check(r.startswith(b"HTTP/1.1 502") and b"offline mode" in r, r[:200])
        r = get("http://127.0.0.1:%d/page2.html" % WEB_PORT)
        check(b"second page" in r, r[:200])
        check(h3.opens == ["127.0.0.1:%d" % WEB_PORT], h3.opens)
        h3.close()
        return "site.test refused in the guest; 127.0.0.1 allowed; host saw only %s" % h3.opens
    finally:
        a3.terminate()
        a3.wait(5)


@test("proxy")
def t_proxy_curl(h, ctx):
    if not shutil.which("curl"):
        return "no curl"
    out = subprocess.run(["curl", "-s", "-x", "http://127.0.0.1:%d" % PROXY_PORT, SITE + "/page2.html"],
                         capture_output=True, timeout=30)
    check(b"second page" in out.stdout, out)
    out = subprocess.run(["curl", "-s", "-o", "/dev/null", "-w", "%{http_code}", "-p", "-x",
                          "http://127.0.0.1:%d" % PROXY_PORT, "http://echo.test:%d/" % WEB_PORT],
                         capture_output=True, timeout=30)
    check(out.stdout == b"200", out)
    return "curl via proxy: plain and tunnelled (-p)"


# --------------------------------------------------------------------- tests: browser

@test("browser")
def t_browser_launch(h, ctx):
    fc = ctx["comp"]
    stop = []

    def add_window():
        # Stand in for the compositor mapping Firefox's window.
        while not stop:
            p = subprocess.run(["pgrep", "-f", "firefox-bin|/firefox "], capture_output=True, text=True).stdout.split()
            if p:
                time.sleep(2)
                fc.windows.append(dict(id="ff9", x=0, y=0, w=1280, h=760, state="normal", app="firefox", title="Mozilla Firefox"))
                return
            time.sleep(0.3)
    fc.windows = [w for w in fc.windows if w["app"] != "firefox"]
    th = threading.Thread(target=add_window, daemon=True)
    th.start()
    t = time.time()
    r = h.ok("ui.launch", app="firefox", timeout=60)
    stop.append(1)
    check(r["pid"] > 0 and not r["already_running"], r)
    check(r["window"] and r["window"]["id"] == "ff9", r)
    prof = os.path.join(WORK, "home", ".local/share/starx-agent/firefox-profile/user.js")
    uj = open(prof).read()
    check('user_pref("network.proxy.http_port", %d);' % PROXY_PORT in uj and 'marionette.port", %d' % MN_PORT in uj, "user.js")
    r2 = h.ok("ui.launch", app="firefox", timeout=60)
    check(r2["already_running"], r2)
    return "Firefox pid %d up in %.1fs, window found, second launch reuses it" % (r["pid"], time.time() - t)


@test("browser")
def t_browser_terms_gate(h, ctx):
    # A second agent WITHOUT the test-only skip: until Firefox's Terms of Use
    # have been agreed to in the profile, the browser ops must refuse and say
    # why (nothing accepts them for Storm). It disconnects before the main
    # agent's first browser op, so the two never share a Marionette session.
    env = {"STARX_AGENT_TEST_SKIP_TERMS_CHECK": None}
    a2 = start_agent(extra_env=env, link_port=LINK_PORT + 100, proxy_port=PROXY_PORT + 100)
    try:
        h2 = Host(LINK_PORT + 100)
        h2.event("hello")
        r = h2.request("browser.read", timeout=120)
        check(not r["ok"] and "Terms of Use" in r["error"], r)
        prefs = open(os.path.join(WORK, "home", ".local/share/starx-agent/firefox-profile/prefs.js")).read() \
            if os.path.exists(os.path.join(WORK, "home", ".local/share/starx-agent/firefox-profile/prefs.js")) else ""
        check("termsofuse.acceptedVersion" not in prefs, "nothing accepted the terms")
        h2.close()
        return "refused: %s" % r["error"]
    finally:
        a2.terminate()
        a2.wait(5)
        time.sleep(1)


@test("browser")
def t_browser_open_read(h, ctx):
    t = time.time()
    r = h.ok("browser.open", url=SITE + "/index.html", timeout=120)
    check(r["title"] == "Orbit Test Home", r)
    first = time.time() - t
    r = h.ok("browser.read")
    txt = r["text"]
    ctx["read_index"] = r
    with open(os.path.join(WORK, "read_index.json"), "w") as f:
        json.dump(r, f, indent=1, ensure_ascii=False)
    for want in ("# Welcome to the test site\n\n", "## Things to do", "- First item\n- Second item with bold words",
                 "| Name | Score\n| Groky | 42", "Shadow text inside a component", "\u65e5\u672c\u8a9e", "More details",
                 "Icon to page two", 'def hello():\n    return "pre kept"',
                 "Icon font: Settings and softhyphen and zerowidth."):
        check(want in txt, "text has %r:\n%s" % (want, txt))
    for bad in ("HIDDEN-", "SCRIPT-TEXT", "Footer text"):
        check(bad not in txt, "text must not have %r" % bad)
    check(r["scope"] == "main", r["scope"])
    links = {l["text"]: l for l in r["links"]}
    check("Second page" in links and links["Second page"]["href"].endswith("/page2.html"), links.keys())
    check("Icon to page two" in links, "icon link labelled from aria-label")
    check(links["far link"]["href"] == "https://example.invalid/far/away?x=1", links["far link"])
    btn = {b["text"]: b for b in r["buttons"]}
    check("Click me" in btn and "Shadow button" in btn and "More details" in btn, btn.keys())
    ns = [x["n"] for x in r["links"] + r["buttons"] + r["fields"]]
    check(len(ns) == len(set(ns)), "numbers are unique")
    n_inline = [l for l in r["links"] if l["text"] == "link to page two"][0]["n"]
    check("[%d]link to page two" % n_inline in txt, "marker in text")
    check(r["frames"] == 1, r["frames"])
    check(len(json.dumps(r)) < 65536, "fits a frame")
    return "opened in %.1fs; %d links, %d buttons; text %d chars" % (first, len(r["links"]), len(r["buttons"]), len(txt))


@test("browser")
def t_browser_click_nav(h, ctx):
    r = ctx["read_index"]
    btn = [b for b in r["buttons"] if b["text"] == "Click me"][0]["n"]
    h.ok("browser.click", n=btn)
    h.ok("browser.click", n=btn)
    r2 = h.ok("browser.read")
    check(any(b["text"] == "Clicked 2 times" for b in r2["buttons"]), [b["text"] for b in r2["buttons"]])
    sb = [b for b in r2["buttons"] if b["text"] == "Shadow button"][0]["n"]
    r3 = h.ok("browser.click", n=sb)
    check(r3["title"] == "Shadow clicked", r3)
    r2 = h.ok("browser.read")
    n = [l for l in r2["links"] if l["text"] == "link to page two"][0]["n"]
    r = h.ok("browser.click", n=n)
    check(r["title"] == "Page Two" and r["url"].endswith("/page2.html"), r)
    r = h.request("browser.click", n=n)
    check(not r["ok"], "numbers reset after navigation: %s" % r)
    r = h.ok("browser.back")
    check(r["title"] in ("Orbit Test Home", "Shadow clicked"), r)
    r = h.ok("browser.forward")
    check(r["title"] == "Page Two", r)
    r = h.ok("browser.reload")
    check(r["title"] == "Page Two", r)
    return "button, shadow-DOM button, link, back/forward/reload"


@test("browser")
def t_browser_tabs(h, ctx):
    h.ok("browser.open", url=SITE + "/index.html")
    r = h.ok("browser.read")
    n = [l for l in r["links"] if l["text"] == "Open page two in a new tab"][0]["n"]
    r = h.ok("browser.click", n=n)
    check(r.get("new_tab") and r["title"] == "Page Two", "followed the new tab: %s" % r)
    t = h.ok("browser.tabs")["tabs"]
    check(len(t) == 2 and t[1]["active"] and t[1]["title"] == "Page Two", t)
    r = h.ok("browser.tab", n=1)
    check(r["title"] == "Orbit Test Home", r)
    t = h.ok("browser.tabs")["tabs"]
    check(t[0]["active"] and not t[1]["active"], t)
    r = h.ok("browser.open", url=SITE + "/form.html", new_tab=True)
    check(r["title"] == "Sign Up Form", r)
    t = h.ok("browser.tabs")["tabs"]
    check(len(t) == 3 and t[2]["active"], t)
    r = h.ok("browser.close_tab", n=2)
    check(r["tabs_left"] == 2, r)
    r = h.request("browser.tab", n=7)
    check(not r["ok"], r)
    return "new tab followed, tabs listed, switched, opened, closed"


@test("browser")
def t_browser_form(h, ctx):
    h.ok("browser.open", url=SITE + "/form.html")
    r = h.ok("browser.read")
    with open(os.path.join(WORK, "read_form.json"), "w") as fh:
        json.dump(r, fh, indent=1, ensure_ascii=False)
    for want in ("Your name [1:text]", "[2:email Email address]", '[4:textarea="old text"]', "[5:select=\"Red\"]",
                 "[6:checkbox=off] Send me news", "[7:radio=on] Free"):
        check(want in r["text"], "form text has %r:\n%s" % (want, r["text"]))
    f = {x["label"]: x for x in r["fields"]}
    check(set(f) >= {"Your name", "Email address", "Password", "About you", "Favourite colour", "Send me news", "Free", "Pro"}, f.keys())
    check(f["Your name"].get("required") and f["About you"]["value"] == "old text", f)
    check(f["Favourite colour"]["kind"] == "select" and f["Favourite colour"]["options"] == ["Red", "Green", "Blue"], f["Favourite colour"])
    check(f["Free"]["value"] == "checked" and f["Send me news"]["value"] == "unchecked", f)
    check(not any("hidden-field" in json.dumps(x) for x in r["fields"]), "hidden input not listed")
    h.ok("browser.type", n=f["Your name"]["n"], text="Groky Bot")
    h.ok("browser.type", n=f["Email address"]["n"], text="groky@orbit.test")
    h.ok("browser.type", n=f["Password"]["n"], text="s3cret!")
    r2 = h.ok("browser.type", n=f["About you"]["n"], text="I drive computers.")
    check(r2.get("value") == "I drive computers.", "textarea cleared then typed: %r" % r2.get("value"))
    h.ok("browser.type", n=f["Favourite colour"]["n"], text="Blue")
    h.ok("browser.type", n=f["Send me news"]["n"], text="true")
    h.ok("browser.click", n=f["Pro"]["n"])
    r3 = h.ok("browser.read")
    f3 = {x["label"]: x for x in r3["fields"]}
    check(f3["Password"]["value"].startswith("(7 characters"), f3["Password"])
    check(f3["Favourite colour"]["value"] == "Blue" and f3["Send me news"]["value"] == "checked" and f3["Pro"]["value"] == "checked", f3)
    r = h.ok("browser.type", n=f3["Your name"]["n"], text="Groky Bot", submit=True)
    check(r["title"] == "Form Result", r)
    r = h.ok("browser.read")
    for want in ("name=Groky Bot", "email=groky@orbit.test", "pw=s3cret!", "bio=I drive computers.", "color=b", "news=yes", "plan=pro"):
        check(want in r["text"], "%r in %s" % (want, r["text"]))
    r = h.request("browser.type", n=1, text="x")
    check(not r["ok"], "typing into a non-field is refused")
    return "text/email/password/textarea/select/checkbox/radio + submit with Enter"


@test("browser")
def t_browser_dialogs(h, ctx):
    h.ok("browser.open", url=SITE + "/form.html")
    r = h.ok("browser.read")
    btn = {b["text"]: b["n"] for b in r["buttons"]}
    # alert: reported on the click's reply, blocks other ops until answered.
    r = h.ok("browser.click", n=btn["Show alert"])
    check(r.get("dialog") == "Hello from an alert", r)
    r2 = h.request("browser.read")
    check(not r2["ok"] and "Hello from an alert" in r2["error"] and "browser.dialog" in r2["error"], r2)
    r3 = h.ok("browser.dialog")
    check(r3["answered"] == "Hello from an alert" and r3["accepted"], r3)
    h.ok("browser.read")
    # confirm: the model's answer is the one that counts.
    r = h.ok("browser.click", n=btn["Delete everything"])
    check(r.get("dialog") == "Really delete?", r)
    r = h.ok("browser.dialog", accept=False)
    check(r["title"] == "Cancelled", r)
    h.ok("browser.read")
    # prompt: text typed into it.
    r = h.ok("browser.click", n=btn["Ask name"])
    check(r.get("dialog") == "Your name?", r)
    r = h.ok("browser.dialog", accept=True, text="Groky")
    check(r["title"] == "Name: Groky", r)
    r = h.request("browser.dialog")
    check(not r["ok"] and "no dialog" in r["error"], r)
    return "alert / confirm (dismissed) / prompt (answered) all left to the caller"


@test("browser")
def t_browser_long_and_scroll(h, ctx):
    h.ok("browser.open", url=SITE + "/long.html")
    r = h.ok("browser.read", max_chars=3000)
    check(len(r["text"]) <= 3000 and r["more_text"] and r["text_total"] > 50000, (len(r["text"]), r["text_total"]))
    r2 = h.ok("browser.read", max_chars=3000, start=3000)
    check(r2["text_start"] == 3000 and r2["text"] != r["text"], "paging")
    r = h.ok("browser.read")
    check(len(json.dumps(r)) <= 65536, "default read of a long page fits one frame: %d" % len(json.dumps(r)))
    s1 = h.ok("browser.scroll", dy=800)
    check(s1["y"] >= 700, s1)
    s2 = h.ok("browser.scroll", to="bottom")
    check(s2["y"] > s1["y"], s2)
    s3 = h.ok("browser.scroll", to="top")
    check(s3["y"] == 0, s3)
    return "text %d chars paged; scroll %s -> %s -> 0" % (r["text_total"], s1["y"], s2["y"])


@test("browser")
def t_browser_upload_download(h, ctx):
    payload = b"orbit upload test\n" * 500
    h.ok("write_file", path="upload-me.txt", data_b64=base64.b64encode(payload).decode())
    h.ok("browser.open", url=SITE + "/files.html")
    r = h.ok("browser.read")
    f = [x for x in r["fields"] if x["kind"] == "file"][0]
    r = h.ok("browser.type", n=f["n"], text=os.path.join(WORK, "home", "upload-me.txt"))
    check("upload-me.txt" in str(r.get("value")), r)
    r = h.ok("browser.read")
    btn = [b for b in r["buttons"] if b["text"] == "Upload it"][0]["n"]
    h.ok("browser.click", n=btn)
    r = h.ok("browser.read", scope="page")
    # Firefox shows JSON in its viewer (a table), or as raw text.
    m = re.search(r'"?len"?\s*[:|]?\s*(\d+)', r["text"])
    check(m and "/upload" in r["text"], "upload result page: %r" % r["text"][:400])
    j = {"len": int(m.group(1))}
    check(j["len"] > len(payload), j)
    # Download: lands in ~/Downloads without a question.
    h.ok("browser.open", url=SITE + "/files.html")
    r = h.ok("browser.read")
    link = [l for l in r["links"] if l["text"] == "Download a page"][0]["n"]
    h.ok("browser.click", n=link)
    dl = os.path.join(WORK, "home", "Downloads", "saved-page.html")
    deadline = time.time() + 15
    while not os.path.exists(dl) and time.time() < deadline:
        time.sleep(0.3)
    check(os.path.exists(dl) and b"second page" in open(dl, "rb").read(), "download landed in ~/Downloads")
    r = h.ok("list_dir", path="~/Downloads")
    check(any(e["name"] == "saved-page.html" for e in r["entries"]), r)
    return "uploaded %d bytes (multipart %d); download saved to ~/Downloads" % (len(payload), j["len"])


@test("browser")
def t_browser_screenshot(h, ctx):
    h.ok("browser.open", url=SITE + "/index.html")
    r = h.ok("browser.read")
    n = [b for b in r["buttons"] if b["text"] == "Click me"][0]["n"]
    r = h.ok("browser.screenshot", n=n)
    png = base64.b64decode(r["png_b64"])
    check(png[:8] == b"\x89PNG\r\n\x1a\n", "a PNG")
    w, hh = struct.unpack(">II", png[16:24])
    check(0 < w < 400 and 0 < hh < 100, "element-sized: %dx%d" % (w, hh))
    r = h.request("browser.screenshot", full=True)
    # A whole page is usually too big for one frame without msgpart: refused plainly or sent.
    check(r["ok"] or "msgpart" in r["error"], r)
    return "element shot %dx%d PNG; full page: %s" % (w, hh, "ok" if r["ok"] else r["error"][:60])


@test("browser")
def t_browser_heavy_page(h, ctx):
    h.ok("browser.open", url=SITE + "/heavy.html", timeout=120)
    t = time.time()
    r = h.ok("browser.read", timeout=120)
    el = time.time() - t
    size = h.raw_msgs[-1]  # the reply as it came over the link
    check(size <= 65536, "fits one frame: %d" % size)
    check(r["counts"]["links"] >= 1000 and r["counts"]["buttons"] >= 800, r["counts"])
    check("# Front page" in r["text"] and r["scope"] == "main", r["text"][:200])
    # A number from the text that is not in the (cut) lists still works.
    n = r["counts"]["links"] + r["counts"]["buttons"]  # one of the last elements
    r2 = h.request("browser.scroll", n=min(n, 1500))
    check(r2["ok"], r2)
    return "%d links / %d buttons read in %.2fs; reply %d bytes (lists cut to fit: %d links listed)" % (
        r["counts"]["links"], r["counts"]["buttons"], el, size, r["counts"]["listed_links"])


@test("browser")
def t_browser_errors(h, ctx):
    r = h.request("browser.open", url="https://nowhere.example/", timeout=90)
    check(not r["ok"] and "could not load" in r["error"], r)
    r = h.request("browser.open", url="not a url at all")
    check(not r["ok"] and "not a web address" in r["error"], r)
    r = h.ok("browser.open", url="http://blocked.test/")
    r2 = h.ok("browser.read")
    check("blocked: private address" in r2["text"], r2["text"][:300])
    r = h.request("browser.click", n=999)
    check(not r["ok"] and "found no links" in r["error"], r)
    h.ok("browser.open", url=SITE + "/page2.html")
    h.ok("browser.read")
    r = h.request("browser.click", n=999)
    check(not r["ok"] and "no element 999" in r["error"], r)
    return "proxy refusal and bad input reported plainly: %s" % r["error"]


# --------------------------------------------------------------------- tests: robustness

@test("robust")
def t_fuzz_link(h, ctx):
    rnd = random.Random(1234)
    kinds = [MSG, MSGPART, OPEN, OPENED, REFUSED, DATA, EOF, CLOSE, CREDIT, 0x00, 0x03, 0x17, 0xFF]
    sent = 0
    for i in range(3000):
        k = rnd.choice(kinds)
        chan = rnd.choice([0, 1, 2, 3, 99, 0xFFFFFFFF, rnd.getrandbits(32)])
        n = rnd.choice([0, 1, 4, 5, 17, 300, 4096])
        payload = bytes(rnd.getrandbits(8) for _ in range(n))
        if k == MSG and rnd.random() < 0.3:
            payload = json.dumps({"id": "fz%d" % i, "op": rnd.choice(["exec", "read_file", "ui.focus", "browser.click", "x"]),
                                  "cmd": None, "path": 5, "n": "abc"}).encode()
        if rnd.random() < 0.05:
            h.send_raw(payload)  # not even a frame
        else:
            h.send_frame(k, chan, payload)
        sent += 1
    # The MSGPART pieces above may still be waiting for their last piece; a
    # whole message must get through regardless.
    time.sleep(1)
    r = h.ok("ping", timeout=30)
    check(ctx["agent"].poll() is None, "agent died")
    return "%d random frames/bytes; still answering" % sent


@test("robust")
def t_credit_overrun(h, ctx):
    # A host that ignores the credit window must not make the agent buffer
    # without limit: it closes that channel and carries on.
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)  # little kernel buffering
    s.settimeout(10)
    s.connect(("127.0.0.1", PROXY_PORT))
    s.sendall(b"CONNECT echo.test:%d HTTP/1.1\r\n\r\n" % ECHO_PORT)
    resp = s.recv(39)
    check(resp.startswith(b"HTTP/1.1 200"), resp)
    chan = max(h.chans)  # the newest channel is ours
    for _ in range(160):  # 10 MiB while the browser reads nothing: far past one window
        if chan not in h.chans:
            break
        h.send_frame(DATA, chan, b"x" * 65536)
    deadline = time.time() + 10
    while chan in h.chans and time.time() < deadline:
        time.sleep(0.1)
    check(chan not in h.chans, "agent did not close the overrun channel")
    s.close()
    h.ok("ping")
    return "overrun channel %d closed, agent fine" % chan


@test("robust")
def t_stdio_transport(h, ctx):
    p = subprocess.Popen([AGENT, "--stdio", "--proxy-port", "0"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         stderr=subprocess.DEVNULL, env=dict(os.environ, HOME=os.path.join(WORK, "home")))

    def frame():
        hdr = p.stdout.read(9)
        ln, kind, chan = struct.unpack("<IBI", hdr)
        return kind, chan, p.stdout.read(ln - 5)
    kind, chan, payload = frame()
    hello = json.loads(payload)
    check(kind == MSG and hello["event"] == "hello", hello)
    msg = json.dumps({"id": 5, "op": "exec", "cmd": "echo via stdio"}).encode()
    p.stdin.write(struct.pack("<IBI", len(msg) + 5, MSG, 0) + msg)
    p.stdin.flush()
    kind, chan, payload = frame()
    r = json.loads(payload)
    check(r["id"] == 5 and r["stdout"] == "via stdio\n", r)
    p.stdin.close()
    code = p.wait(10)
    check(code == 0, "exit code %s" % code)
    return "hello, exec, clean exit on stdin EOF"


# --------------------------------------------------------------------- tests: memory

@test("memory")
def t_memory(h, ctx):
    rss = rss_kb(ctx["agent"].pid)
    peak = 0
    with open("/proc/%d/status" % ctx["agent"].pid) as f:
        for line in f:
            if line.startswith("VmHWM:"):
                peak = int(line.split()[1])
    check(peak < 15 * 1024, "agent peak RSS %d KB" % peak)
    return "agent RSS now %d KB, peak %d KB over the whole run (target < 15360)" % (rss, peak)


# --------------------------------------------------------------------- runner

def prepare():
    if os.path.exists(WORK):
        shutil.rmtree(WORK)
    os.makedirs(os.path.join(WORK, "home"))
    os.makedirs(os.path.join(WORK, "runtime"))
    shutil.copytree(os.path.join(HERE, "site"), os.path.join(WORK, "site"))
    rnd = random.Random(7)
    with open(os.path.join(WORK, "site", "big.bin"), "wb") as f:
        f.write(bytes(rnd.getrandbits(8) for _ in range(5 * 1024 * 1024)))
    words = "orbit starx agent model page text browser window desktop proxy channel credit frame".split()
    paras = []
    for i in range(400):
        paras.append("<p>Paragraph %d: %s.</p>" % (i, " ".join(rnd.choice(words) for _ in range(30))))
    with open(os.path.join(WORK, "site", "long.html"), "w") as f:
        f.write("<!doctype html><html><head><meta charset=utf-8><title>Long Page</title></head><body><h1>Long</h1>%s</body></html>" % "".join(paras))
    # A heavy page in the shape of a news or shop front page: nested layout,
    # navigation, many cards with links and buttons, tables, a form.
    cards = []
    for i in range(400):
        cards.append(
            '<div class="card"><div class="inner"><h3><a href="/item/%d">Item %d title</a></h3>'
            '<p>%s</p><div class="meta"><span>by user%d</span> <a href="/u/%d">profile</a> '
            '<button>Like</button> <button>Share</button></div>'
            '<table><tr><td>price</td><td>%d</td></tr><tr><td>stock</td><td>%d</td></tr></table></div></div>'
            % (i, i, " ".join(rnd.choice(words) for _ in range(25)), i, i, i * 3, i % 7))
    nav = "".join('<li><a href="/c/%d">Category %d</a></li>' % (i, i) for i in range(120))
    with open(os.path.join(WORK, "site", "heavy.html"), "w") as f:
        f.write("<!doctype html><html><head><meta charset=utf-8><title>Heavy Page</title>"
                "<style>.card{border:1px solid #ccc;margin:4px;padding:4px}</style></head><body>"
                "<header><nav><ul>%s</ul></nav><form><input name=q placeholder='Search everything'>"
                "<button>Go</button></form></header><main><h1>Front page</h1>%s</main>"
                "<footer>%s</footer></body></html>" % (nav, "".join(cards), nav))


def main():
    prepare()
    srv = ThreadingHTTP(("127.0.0.1", WEB_PORT), Handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    echo_server()
    comp = FakeCompositor(os.path.join(WORK, "runtime"))
    agent = start_agent()
    ctx = {"comp": comp, "agent": agent}
    h = Host()
    ctx["hello"] = h.event("hello")
    failed = 0
    try:
        for t in TESTS:
            if ONLY and t.section not in ONLY and t.__name__ not in ONLY:
                continue
            if not h.alive:
                h = Host()
                ctx["hello"] = h.event("hello")
            t0 = time.time()
            try:
                detail = t(h, ctx)
                results.append(("PASS", t.section, t.__name__, detail))
                log("PASS %-8s %-32s %5.1fs  %s" % (t.section, t.__name__, time.time() - t0, detail))
            except Exception as e:
                failed += 1
                results.append(("FAIL", t.section, t.__name__, str(e)))
                log("FAIL %-8s %-32s %5.1fs  %s" % (t.section, t.__name__, time.time() - t0, str(e)[:2000]))
                if os.environ.get("TRACE"):
                    traceback.print_exc()
        # Link loss: the proxy must say so, and a new connection must work.
        if not ONLY or "link" in ONLY:
            t0 = time.time()
            try:
                h.close()
                time.sleep(0.5)
                head, body = proxy_get(SITE + "/page2.html")
                check(head.startswith("HTTP/1.1 503"), head)
                h = Host()
                e = h.event("hello")
                head, body = proxy_get(SITE + "/page2.html")
                check(b"second page" in body, head)
                log("PASS %-8s %-32s %5.1fs  %s" % ("link", "t_link_drop_and_reconnect", time.time() - t0, "503 while down, hello + proxy after reconnect"))
                results.append(("PASS", "link", "t_link_drop_and_reconnect", ""))
            except Exception as e:
                failed += 1
                log("FAIL link     t_link_drop_and_reconnect  %s" % e)
    finally:
        rss = rss_kb(agent.pid) if agent.poll() is None else -1
        agent.terminate()
        try:
            agent.wait(5)
        except subprocess.TimeoutExpired:
            agent.kill()
        subprocess.run(["pkill", "-f", os.path.join(WORK, "home")], capture_output=True)
    passed = len([r for r in results if r[0] == "PASS"])
    log("\n%d passed, %d failed; agent RSS at the end %d KB" % (passed, failed, rss))
    with open(os.path.join(WORK, "results.json"), "w") as f:
        json.dump(results, f, indent=1)
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
