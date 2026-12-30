#!/usr/bin/env python3
"""Checks scripts/starx-agents.py without booting anything.

    python3 scripts/test-starx-agents.py

The tool, its keeper, the link and the web proxy are the real ones. Only QEMU is
stood in for: a small program that joins the link to a real starx-agent running
here (bash crates/starx-agent/tests/build.sh builds it). Without that binary the
tests that need it are skipped, and the last line says so.
"""
import http.server
import importlib.util
import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
TOOL = os.path.join(HERE, "starx-agents.py")
AGENT = os.environ.get("AGENT") or os.path.expanduser(
    "~/.cache/starx/agent-target/x86_64-unknown-linux-musl/release/starx-agent")

FAKE_QEMU = r'''#!/usr/bin/env python3
import json, os, re, signal, socket, subprocess, sys
line = " ".join(sys.argv)
open(os.environ["FAKE_LOG"], "a").write(json.dumps(sys.argv) + "\n")
link, mon = (int(re.search(r"id=%s,fd=(\d+)" % n, line).group(1)) for n in ("link", "mon"))
os.write(link, b"login: \x00\xffjunk before the agent opens the line")
port = os.environ["FAKE_PORT_" + re.search(r"-name starx-(\S+)", line).group(1).replace("-", "_")]
home = os.environ["FAKE_HOME"] + "/" + port
os.makedirs(home, exist_ok=True)
user = {"user": 65534, "group": 65534, "extra_groups": []} if os.getuid() == 0 else {}
if user: os.chown(home, 65534, 65534)
a = subprocess.Popen([os.environ["AGENT"], "--stdio", "--proxy-port", port], stdin=link, stdout=link,
                     stderr=subprocess.DEVNULL, env=dict(os.environ, HOME=home, USER="starx"), cwd="/", **user)
signal.signal(signal.SIGTERM, lambda *_: (a.kill(), os._exit(0)))
f = socket.socket(fileno=mon).makefile("rwb", buffering=0)
f.write(b'{"QMP": {}}\n')
def serve():
    for raw in f:
        q = json.loads(raw)
        f.write(b'{"event": "NOISE"}\n{"return": {}}\n')
        if q["execute"] == "system_powerdown":
            return True
try:
    asked = serve()
except OSError:
    asked = False
if not asked:               # the keeper died: only the signal it arranged may end this
    signal.pause()
a.kill()
'''


def tool_module():
    spec = importlib.util.spec_from_file_location("starx_agents", TOOL)
    m = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(m)
    return m


sa = tool_module()


class Rules(unittest.TestCase):
    def test_only_public_addresses(self):
        for a in ("127.0.0.1", "10.0.0.1", "192.168.1.5", "172.16.3.4", "169.254.169.254", "0.0.0.0", "224.0.0.1",
                  "100.64.0.9", "255.255.255.255", "::1", "::", "fe80::1%eth0", "fd00::1", "ff02::1",
                  "::ffff:127.0.0.1", "::ffff:192.168.0.1", "2002:7f00:1::", "64:ff9b::7f00:1", "64:ff9b::a00:1"):
            self.assertFalse(sa.public(a), a)
        for a in ("1.1.1.1", "140.82.112.3", "2606:4700:4700::1111", "::ffff:1.1.1.1", "64:ff9b::101:101"):
            self.assertTrue(sa.public(a), a)

    def test_private_names_are_refused_and_allow_opens_one_port(self):
        s = socket.create_server(("127.0.0.1", 0))
        port = s.getsockname()[1]
        with s:
            for host in ("localhost", "127.0.0.1", "127.1", "0x7f000001", "2130706433", "[::ffff:127.0.0.1]"):
                with self.assertRaisesRegex(sa.Problem, "private address", msg=host):
                    sa.connect_out("%s:%d" % (host, port), True, [])
            sa.connect_out("127.0.0.1:%d" % port, True, ["127.0.0.1:%d" % port]).close()
            sa.connect_out("127.0.0.1:%d" % port, False, ["127.0.0.1:%d" % port]).close()
            with self.assertRaisesRegex(sa.Problem, "private address"):
                sa.connect_out("127.0.0.1:%d" % port, True, ["127.0.0.1:%d" % (port + 1)])
            with self.assertRaisesRegex(sa.Problem, "web is off"):
                sa.connect_out("1.1.1.1:443", False, [])

    def test_the_address_checked_is_the_address_used(self):
        real, asked = socket.getaddrinfo, []

        def rebinding(host, port, **kw):        # public the first time, this computer after that
            asked.append(host)
            return real("192.0.2.1" if len(asked) == 1 else "127.0.0.1", port, **kw)
        socket.getaddrinfo = rebinding
        old, sa.public = sa.public, lambda a: a == "192.0.2.1"
        connected = []
        real_connect = socket.socket.connect
        try:
            socket.socket.connect = lambda s, addr: connected.append(addr[0])
            sa.connect_out("evil.example:80", True, []).close()
        finally:
            socket.getaddrinfo, sa.public, socket.socket.connect = real, old, real_connect
        self.assertEqual((asked, connected), (["evil.example"], ["192.0.2.1"]))

    def test_names_cannot_leave_the_folder(self):
        for n in ("", ".", "..", "../x", "a/b", "A", "-x", "a" * 32, "a\n", "a b", ".new-x"):
            with self.assertRaises(sa.Problem, msg=repr(n)):
                sa.machine_dir(n)
        self.assertEqual(sa.machine_dir("a" * 31), os.path.join(sa.MACHINES, "a" * 31))

    def test_run_options_may_follow_the_name(self):
        f = sa.options_first
        self.assertEqual(f(["run", "a", "--timeout", "5", "ls", "--timeout", "9"]),
                         ["run", "--timeout", "5", "a", "ls", "--timeout", "9"])
        self.assertEqual(f(["run", "a", "ls", "--stdin"]), ["run", "a", "ls", "--stdin"])
        self.assertEqual(f(["list"]), ["list"])


@unittest.skipUnless(os.access(AGENT, os.X_OK), "no starx-agent built")
class Machines(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.mkdtemp(prefix="starx-agents-test-")
        os.chmod(cls.tmp, 0o755)
        bins = os.path.join(cls.tmp, "bin")
        os.mkdir(bins)
        q = os.path.join(bins, "qemu-system-x86_64")
        with open(q, "w") as f:
            f.write(FAKE_QEMU)
        os.chmod(q, 0o755)
        agent = os.path.join(bins, "starx-agent")      # where the unprivileged user can reach it
        shutil.copy(AGENT, agent)
        # A folder deep enough that a plain unix socket path would not fit.
        cls.home = os.path.join(cls.tmp, "a-rather-long-folder-name-for-a-home" * 2, "agents")
        cls.env = dict(os.environ, PATH=bins + ":" + os.environ["PATH"], STARX_AGENTS_DIR=cls.home, AGENT=agent,
                       FAKE_LOG=os.path.join(cls.tmp, "qemu.log"), FAKE_HOME=os.path.join(cls.tmp, "homes"))
        for n in ("one", "two"):
            with socket.create_server(("127.0.0.1", 0)) as s:
                cls.env["FAKE_PORT_" + n] = str(s.getsockname()[1])
        cls.iso = os.path.join(cls.tmp, "starx.iso")
        fake_iso(cls.iso, {"VMLINUZ.;1": b"kernel" * 1000, "INITRD.IMG;1": b"ramdisk"})

    @classmethod
    def tearDownClass(cls):
        for n in ("one", "two"):
            cls.do("stop", n, "--force")
        shutil.rmtree(cls.tmp, ignore_errors=True)

    @classmethod
    def do(cls, *words, **kw):
        return subprocess.run([sys.executable, TOOL, *words], env=cls.env, capture_output=True, text=True,
                              timeout=60, **kw)

    def good(self, *words, **kw):
        r = self.do(*words, **kw)
        self.assertEqual(r.returncode, 0, (words, r.stdout, r.stderr))
        return r.stdout

    def bad(self, expect, *words):
        r = self.do(*words)
        self.assertEqual(r.returncode, 1, (words, r.stdout, r.stderr))
        self.assertIn(expect, r.stderr)
        self.assertNotIn("Traceback", r.stderr)

    def rows(self):
        return {r["name"]: r for r in json.loads(self.good("list", "--json"))}

    def test_a_life(self):
        # --- before there are any
        self.assertIn("no machines yet", self.good("list"))
        self.bad("no machine called one", "start", "one")
        self.bad("no file /nowhere.iso", "create", "one", "--iso", "/nowhere.iso")
        self.bad("not an ISO", "create", "one", "--iso", os.path.join(self.tmp, "bin", "qemu-system-x86_64"))
        self.bad("--ram has to be", "create", "one", "--iso", self.iso, "--ram", "64")
        self.assertEqual(self.rows(), {})

        # --- two machines, one image
        self.good("create", "one", "--iso", self.iso, "--disk", "256")
        self.good("create", "two", "--iso", self.iso, "--disk", "256", "--memory", "full", "--ram", "3000")
        self.bad("already a machine", "create", "one", "--iso", self.iso)
        images = os.listdir(os.path.join(self.home, "images"))
        self.assertEqual(len(images), 1)
        with open(os.path.join(self.home, "images", images[0], "vmlinuz"), "rb") as f:
            self.assertEqual(f.read(), b"kernel" * 1000)
        r = self.rows()
        self.assertEqual((r["one"]["memory"], r["one"]["ram"]), ("swap", sa.MEMORY["swap"]["ram"]))
        self.assertEqual((r["two"]["memory"], r["two"]["ram"]), ("full", 3000))
        self.assertLess(r["one"]["disk_used"], 64)

        # --- on
        self.assertIn("one is on", self.good("start", "one", "--no-desktop"))
        self.assertIn("already on", self.good("start", "one", "--no-desktop"))
        self.good("start", "two", "--no-desktop")
        self.assertEqual({n: v["state"] for n, v in self.rows().items()}, {"one": "on", "two": "on"})
        with open(self.env["FAKE_LOG"]) as f:
            qemu = {a[a.index("-name") + 1]: a for a in map(json.loads, f)}
        one, two = qemu["starx-one"], qemu["starx-two"]
        files = lambda a: {w.split("file=")[1].split(",")[0] for w in a if "file=" in w}
        self.assertEqual({os.path.basename(p) for p in files(one) & files(two)}, {"starx.iso"})
        self.assertFalse([w for w in one if "netdev" in w or "-net" in w or "virtio-net" in w])
        self.assertIn("starx.machine=1", one[one.index("-append") + 1])
        self.assertIn("zswap.enabled=1", one[one.index("-append") + 1])
        self.assertNotIn("zswap", two[two.index("-append") + 1])

        # --- commands
        self.assertEqual(self.good("run", "one", "echo $HOME; echo two words").splitlines()[1], "two words")
        self.assertEqual(self.good("run", "one", "echo", "$HOME", "it's"), "$HOME it's\n")
        r = self.do("run", "one", "echo oops >&2; exit 7")
        self.assertEqual((r.returncode, r.stderr), (7, "oops\n"))
        self.assertEqual(self.good("run", "one", "--stdin", "tr a-z A-Z", input="shout"), "SHOUT")
        self.bad("stopped after 1 seconds", "run", "one", "--timeout", "1", "sleep 9")
        self.assertEqual(len(self.good("run", "one", "head -c 200000 /dev/zero | tr '\\0' x")), 200000)
        self.assertNotEqual(self.good("run", "one", "echo $HOME"), self.good("run", "two", "echo $HOME"))

        # --- files, over one block and over none
        for size in (0, 9 << 20):
            src, back = os.path.join(self.tmp, "src"), os.path.join(self.tmp, "back")
            data = os.urandom(size)
            with open(src, "wb") as f:
                f.write(data)
            self.good("put", "one", src, "box/")
            self.good("get", "one", "box/src", back)
            with open(back, "rb") as f:
                self.assertEqual(f.read(), data)
        self.bad("No such file", "get", "one", "nothing-here", back)
        self.bad("No such file", "get", "two", "box/src", back)

        # --- the web: this computer is out of reach until --allow
        class Page(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                body = b"y" * 3000000
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *a):
                pass
        web = http.server.ThreadingHTTPServer(("127.0.0.2", 0), Page)
        threading.Thread(target=web.serve_forever, daemon=True).start()
        self.addCleanup(web.server_close)
        port = web.server_port
        fetch = ("run", "one", "python3 -c 'import urllib.request as u; print(len(u.build_opener(u.ProxyHandler("
                 "{\"http\": \"http://127.0.0.1:%s\"})).open(\"http://127.0.0.2:%d/\").read()))'" % (
                     self.env["FAKE_PORT_one"], port))
        r = self.do(*fetch)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("counts from its next start", self.good("set", "one", "--allow", "127.0.0.2:%d" % port))
        self.assertNotEqual(self.do(*fetch).returncode, 0)

        # --- stopping one leaves the other
        self.bad("is on: stop it first", "delete", "one", "--yes")
        self.good("stop", "one")
        self.assertIn("already off", self.good("stop", "one"))
        self.assertEqual({n: v["state"] for n, v in self.rows().items()}, {"one": "off", "two": "on"})
        self.assertFalse(os.path.exists(os.path.join(self.home, "machines", "one", "swap.img")))
        self.bad("one is off", "run", "one", "true")
        self.assertIn("one is on", self.good("start", "one", "--no-desktop"))
        self.assertEqual(self.good(*fetch), "3000000\n")

        # --- a killed keeper takes its machine with it and leaves nothing stuck
        pids = sa_call(self.env, "one")
        os.kill(pids["keeper"], 9)
        end = time.time() + 10
        while time.time() < end and alive(pids["qemu"]):
            time.sleep(0.05)
        self.assertFalse(alive(pids["qemu"]))
        self.assertEqual(self.rows()["one"]["state"], "off")
        # (there is no desktop here, so waiting for one has to end by saying so)
        self.bad("its desktop did not come up in 3 seconds", "start", "one", "--timeout", "3")
        self.assertEqual(self.rows()["one"]["state"], "on")
        self.good("stop", "one", "--force")

        # --- gone
        self.bad("add --yes", "delete", "one")
        self.good("delete", "one", "--yes")
        self.assertEqual(len(os.listdir(os.path.join(self.home, "images"))), 1)
        self.good("stop", "two", "--force")
        self.good("delete", "two", "--yes")
        self.assertEqual(os.listdir(os.path.join(self.home, "images")), [])


def alive(pid):
    try:
        with open("/proc/%d/stat" % pid) as f:
            return f.read().rsplit(")", 1)[1].split()[0] != "Z"
    except OSError:
        return False


def sa_call(env, name):
    code = ("import importlib.util as i,json,sys; sys.dont_write_bytecode=True; "
            "s=i.spec_from_file_location('m',sys.argv[1]); m=i.module_from_spec(s); s.loader.exec_module(m); "
            "print(json.dumps(m.call(sys.argv[2],'pids',5)))")
    return json.loads(subprocess.check_output([sys.executable, "-c", code, TOOL, name], env=env))


def fake_iso(path, files):
    """The least ISO 9660 that has /BOOT with these files in it."""
    def rec(name, extent, size):
        n = 33 + len(name) + (1 - len(name) % 2)
        r = bytearray(n)
        r[0], r[32] = n, len(name)
        struct.pack_into("<I", r, 2, extent)
        struct.pack_into("<I", r, 10, size)
        r[33:33 + len(name)] = name
        return bytes(r)
    at, boot, blobs = 20, b"", b""
    for name, data in files.items():
        boot += rec(name.encode(), at, len(data))
        padded = data + b"\0" * (-len(data) % 2048)
        blobs += padded
        at += len(padded) // 2048
    pvd = bytearray(2048)
    pvd[0:6] = b"\x01CD001"
    struct.pack_into("<I", pvd, 158, 18)
    struct.pack_into("<I", pvd, 166, 2048)
    with open(path, "wb") as f:
        f.write(b"\0" * 16 * 2048 + pvd + b"\0" * 2048 + rec(b"BOOT", 19, 2048).ljust(2048, b"\0") +
                boot.ljust(2048, b"\0") + blobs)


if __name__ == "__main__":
    unittest.main(verbosity=2)
