#!/usr/bin/env python3
"""Build a tiny test initramfs for running starx-agent inside orbitvm.

/init is the agent itself (it notices it is PID 1 and runs its test init:
mounts the basics, then `starx.agent.test=selftest` runs the root-only checks
and powers off through port 0xF4, or `starx.agent.test=link` runs the real
agent on /dev/hvc0). A shell and a handful of tools are copied from this
machine with the libraries ldd says they need, so `exec` has something to run.
Users: root and orbit (uid 1000), like Starx Lite.

    python3 make-initramfs.py <agent binary> <output.img>
"""
import os
import stat
import subprocess
import sys

AGENT, OUT = sys.argv[1], sys.argv[2]
TOOLS = ["sh", "dash", "bash", "id", "cat", "ls", "sleep", "seq", "head", "printf", "true", "false", "rm",
         "mkdir", "echo", "env", "grep", "pkill", "pgrep", "curl", "wc", "sha256sum", "tr", "uname", "whoami", "stat", "touch"]

entries = []  # (path, mode, uid, gid, data or None, rdev)


def add_dir(path, mode=0o755, uid=0, gid=0):
    entries.append((path, stat.S_IFDIR | mode, uid, gid, None, (0, 0)))


def add_file(path, data, mode=0o644, uid=0, gid=0):
    entries.append((path, stat.S_IFREG | mode, uid, gid, data, (0, 0)))


def add_link(path, target):
    entries.append((path, stat.S_IFLNK | 0o777, 0, 0, target.encode(), (0, 0)))


def add_chr(path, major, minor, mode=0o600):
    entries.append((path, stat.S_IFCHR | mode, 0, 0, None, (major, minor)))


have_dirs = set()


def ensure_dirs(path):
    parts = path.strip("/").split("/")[:-1]
    cur = ""
    for p in parts:
        cur += "/" + p
        if cur not in have_dirs:
            have_dirs.add(cur)
            add_dir(cur)


copied = set()


def copy_host_file(src, dst=None):
    dst = dst or src
    if dst in copied:
        return
    copied.add(dst)
    ensure_dirs(dst)
    real = os.path.realpath(src)
    with open(real, "rb") as f:
        add_file(dst, f.read(), mode=os.stat(real).st_mode & 0o7777)


def libs_of(path):
    out = subprocess.run(["ldd", path], capture_output=True, text=True).stdout
    libs = []
    for line in out.splitlines():
        line = line.strip()
        if "=>" in line:
            p = line.split("=>")[1].split("(")[0].strip()
            if p.startswith("/"):
                libs.append(p)
        elif line.startswith("/"):
            libs.append(line.split("(")[0].strip())
    return libs


for d in ("/dev", "/proc", "/sys", "/run", "/etc", "/bin", "/usr", "/usr/bin", "/lib", "/lib64", "/root", "/tmp", "/home"):
    have_dirs.add(d)
    mode = 0o700 if d == "/root" else (0o1777 if d == "/tmp" else 0o755)
    add_dir(d, mode)
add_dir("/home/orbit", 0o755, 1000, 1000)
have_dirs.add("/home/orbit")
add_chr("/dev/console", 5, 1)
add_chr("/dev/null", 1, 3, 0o666)

with open(AGENT, "rb") as f:
    agent = f.read()
add_file("/init", agent, 0o755)
add_file("/usr/bin/starx-agent", agent, 0o755)

for tool in TOOLS:
    src = None
    for d in ("/usr/bin", "/bin"):
        if os.path.exists(os.path.join(d, tool)):
            src = os.path.join(d, tool)
            break
    if not src:
        print("skip (not here):", tool)
        continue
    real = os.path.realpath(src)
    if tool == "sh":
        copy_host_file(real, "/bin/sh")
    copy_host_file(real, "/usr/bin/" + tool)
    for lib in libs_of(real):
        copy_host_file(lib)
# Merged /usr like Ubuntu: /lib -> usr/lib would collide with the dirs above,
# so libraries were copied to their real paths; make /bin/<tool> resolve too.
for tool in TOOLS:
    if "/usr/bin/" + tool in copied and tool != "sh":
        add_link("/bin/" + tool, "/usr/bin/" + tool)

add_file("/etc/passwd", b"root:x:0:0:root:/root:/bin/sh\norbit:x:1000:1000:Orbit:/home/orbit:/bin/sh\n")
add_file("/etc/group", b"root:x:0:\norbit:x:1000:\nvideo:x:44:orbit\n")
add_file("/etc/shadow", b"root:*:20000:0:99999:7:::\norbit:*:20000:0:99999:7:::\n", 0o600)
add_file("/etc/os-release", b'NAME="Starx Lite"\nPRETTY_NAME="Starx Lite agent test"\nID=starx-lite\n')
add_file("/etc/hostname", b"agent-test\n")


def newc(entries):
    out = bytearray()
    ino = 1000
    for path, mode, uid, gid, data, (maj, mino) in entries + [("TRAILER!!!", 0, 0, 0, None, (0, 0))]:
        name = path.lstrip("/").encode() + b"\0"
        body = data or b""
        hdr = "070701" + "".join("%08X" % v for v in (
            ino, mode, uid, gid, 2 if stat.S_ISDIR(mode) else 1, 0, len(body), 0, 0, maj, mino, len(name), 0))
        ino += 1
        out += hdr.encode() + name
        out += b"\0" * ((4 - len(out) % 4) % 4)
        out += body
        out += b"\0" * ((4 - len(out) % 4) % 4)
    return bytes(out)


img = newc(entries)
with open(OUT, "wb") as f:
    f.write(img)
print("wrote %s: %d entries, %.1f MB" % (OUT, len(entries), len(img) / 1e6))
