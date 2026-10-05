#!/usr/bin/env python3
"""Cut a copy of the Starx root filesystem down to Starx Lite.

    prune.py TREE --keep keep.txt --drop drop.txt [--report out.txt]

What stays is decided by packages, not by guessing at files:

  1. The packages named in keep.txt, plus the packages that own every library
     the non-package programs need (Firefox in /opt, the Starx binaries), are
     the roots.
  2. Everything those roots Depend / Pre-Depend on, recursively, stays. An
     alternative (`a | b`) is satisfied by the first installed choice that is
     not in drop.txt.
  3. drop.txt names packages that go even when something depends on them --
     systemd itself, the kernel the ISO boots, the sound stack. Each such
     broken dependency is listed in the report, so it is a decision on paper
     rather than an accident.
  4. Every other installed package is removed: its files deleted (unless a
     kept package also owns them) and its dpkg record taken out, so `dpkg -l`
     on Starx Lite tells the truth.

Then the check that makes all of this safe, the same one the ISO build relies
on: every ELF file left on the tree has each of its NEEDED libraries found on
the tree. readelf, not ldd -- ldd resolves against the build machine. A plugin
(gdk-pixbuf loader, GIO module, GTK module) whose library went is deleted with
it; anything else missing a library fails the build.
"""
import argparse
import os
import re
import stat
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor

MERGED = (("/lib64/", "/usr/lib64/"), ("/lib/", "/usr/lib/"), ("/bin/", "/usr/bin/"), ("/sbin/", "/usr/sbin/"))


def canon(path):
    """dpkg lists say /lib/..., the tree is usr-merged: one spelling for both."""
    for old, new in MERGED:
        if path.startswith(old):
            return new + path[len(old):]
    return path


def read_list(path):
    out = []
    try:
        with open(path) as f:
            for line in f:
                line = line.split("#", 1)[0].strip()
                if line:
                    out.extend(line.split())
    except FileNotFoundError:
        pass
    return out


def parse_status(text):
    pkgs = {}
    for stanza in text.split("\n\n"):
        if not stanza.strip():
            continue
        fields = {}
        key = None
        for line in stanza.split("\n"):
            if line.startswith((" ", "\t")) and key:
                fields[key] += "\n" + line
            elif ":" in line:
                key, _, val = line.partition(":")
                fields[key] = val.strip()
        name = fields.get("Package")
        if not name:
            continue
        status = fields.get("Status", "")
        if not (status.endswith(" installed") or status.endswith(" unpacked") or "half-" in status):
            continue
        pkgs[name] = {"fields": fields, "raw": stanza}
    return pkgs


def deps_of(fields):
    groups = []
    for key in ("Pre-Depends", "Depends"):
        val = fields.get(key)
        if not val:
            continue
        for group in val.split(","):
            alts = []
            for alt in group.split("|"):
                alt = alt.strip()
                m = re.match(r"([a-z0-9][a-z0-9+.\-]*)(:[a-z0-9]+)?", alt)
                if m:
                    alts.append(m.group(1))
            if alts:
                groups.append(alts)
    return groups


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("tree")
    ap.add_argument("--keep", required=True)
    ap.add_argument("--drop", required=True)
    ap.add_argument("--delete", help="paths/globs (relative to the tree) to delete outright")
    ap.add_argument("--elf-roots", default="opt/firefox,usr/bin/starx-compositor,usr/bin/starx-shell")
    ap.add_argument("--report", default=None)
    a = ap.parse_args()

    tree = os.path.abspath(a.tree)
    report = []

    def say(msg):
        print(msg)
        report.append(msg)

    status_path = os.path.join(tree, "var/lib/dpkg/status")
    with open(status_path) as f:
        status_text = f.read()
    pkgs = parse_status(status_text)
    info_dir = os.path.join(tree, "var/lib/dpkg/info")

    provides = {}
    for name, p in pkgs.items():
        for prov in (p["fields"].get("Provides") or "").split(","):
            prov = prov.strip().split(" ")[0]
            if prov:
                provides.setdefault(prov, []).append(name)

    def list_file(name):
        for cand in (f"{name}.list", f"{name}:amd64.list"):
            path = os.path.join(info_dir, cand)
            if os.path.exists(path):
                return path
        return None

    owned_by = {}
    files_of = {}
    for name in pkgs:
        lf = list_file(name)
        files = []
        if lf:
            with open(lf) as f:
                files = [canon(l.rstrip("\n")) for l in f if l.strip()]
        files_of[name] = files
        for path in files:
            owned_by.setdefault(path, set()).add(name)

    keep_names = read_list(a.keep)
    drop_names = set()
    for d in read_list(a.drop):
        if "*" in d:
            rx = re.compile("^" + re.escape(d).replace(r"\*", ".*") + "$")
            drop_names.update(n for n in pkgs if rx.match(n))
        elif d in pkgs:
            drop_names.add(d)

    # ---- ELF scanning ------------------------------------------------------
    def is_elf(path):
        try:
            with open(path, "rb") as f:
                return f.read(4) == b"\x7fELF"
        except OSError:
            return False

    def dyn_info(path):
        try:
            out = subprocess.run(["readelf", "-d", "-W", path], capture_output=True, text=True).stdout
        except OSError:
            return [], []
        needed = re.findall(r"\(NEEDED\)\s+Shared library: \[([^\]]+)\]", out)
        rpath = re.findall(r"\((?:RUNPATH|RPATH)\)\s+Library (?:run)?path: \[([^\]]+)\]", out)
        dirs = []
        for r in rpath:
            dirs.extend(r.split(":"))
        return needed, dirs

    def walk_elves(root_rel):
        base = os.path.join(tree, root_rel)
        if os.path.isfile(base):
            yield base
            return
        for dp, dn, fn in os.walk(base):
            for n in fn:
                p = os.path.join(dp, n)
                if os.path.islink(p) or not os.path.isfile(p):
                    continue
                yield p

    lib_dirs = ["/usr/lib/x86_64-linux-gnu", "/usr/lib", "/usr/lib64", "/lib/x86_64-linux-gnu"]
    conf_d = os.path.join(tree, "etc/ld.so.conf.d")
    if os.path.isdir(conf_d):
        for n in sorted(os.listdir(conf_d)):
            for line in read_list(os.path.join(conf_d, n)):
                if line.startswith("/") and line not in lib_dirs:
                    lib_dirs.append(line)

    def resolve(lib, elf_path, extra_dirs):
        dirs = []
        for d in extra_dirs:
            if "$ORIGIN" in d:
                d = d.replace("$ORIGIN", os.path.dirname(elf_path)[len(tree):] or "/")
            dirs.append(d)
        # Firefox's libraries find each other by directory (its launcher sets
        # the search path), so an ELF's own directory counts.
        dirs.append(os.path.dirname(elf_path)[len(tree):])
        # A plugin deep inside a self-contained application (Firefox's
        # gmp-clearkey) is loaded into a process that already has the
        # application's own libraries: /opt/<app> counts for everything below it.
        rel = elf_path[len(tree):]
        if rel.startswith("/opt/"):
            parts = rel.split("/")
            if len(parts) > 3:
                dirs.append("/opt/" + parts[2])
        dirs.extend(lib_dirs)
        for d in dirs:
            p = tree + canon(d.rstrip("/") + "/") + lib
            if os.path.exists(p):
                return p
        return None

    # ---- roots from the non-package programs --------------------------------
    roots = set(n for n in keep_names if n in pkgs)
    for n in keep_names:
        if n not in pkgs:
            say(f"note: keep list names {n}, which is not installed")
    elf_roots = [r.strip() for r in a.elf_roots.split(",") if r.strip()]
    seen_libs = set()
    queue = []
    for r in elf_roots:
        for p in walk_elves(r):
            if is_elf(p):
                queue.append(p)
    while queue:
        p = queue.pop()
        needed, dirs = dyn_info(p)
        for lib in needed:
            hit = resolve(lib, p, dirs)
            if not hit:
                continue
            real = os.path.realpath(hit)
            if real in seen_libs:
                continue
            seen_libs.add(real)
            queue.append(real)
            for cand in (hit, real):
                owners = owned_by.get(canon(cand[len(tree):]), set())
                roots.update(o for o in owners if o not in drop_names)

    # ---- the closure --------------------------------------------------------
    keep = set()
    broken = []
    stack = sorted(roots)
    while stack:
        n = stack.pop()
        if n in keep or n not in pkgs:
            continue
        keep.add(n)
        for alts in deps_of(pkgs[n]["fields"]):
            chosen = None
            for alt in alts:
                cands = [alt] if alt in pkgs else []
                cands += provides.get(alt, [])
                cands = [c for c in cands if c not in drop_names]
                if cands:
                    chosen = cands[0]
                    break
            if chosen:
                stack.append(chosen)
            elif any((alt in pkgs or alt in provides) for alt in alts):
                broken.append(f"{n} -> {' | '.join(alts)}")

    drop = sorted(set(pkgs) - keep)
    say(f"packages: {len(pkgs)} installed, {len(keep)} kept, {len(drop)} removed")
    if broken:
        say("dependencies deliberately left unmet (drop list):")
        for b in sorted(set(broken)):
            say(f"  {b}")

    def size_kb(n):
        try:
            return int(pkgs[n]["fields"].get("Installed-Size", "0"))
        except ValueError:
            return 0

    say("removed: " + " ".join(f"{n}({size_kb(n) // 1024}M)" if size_kb(n) >= 1024 else n for n in drop))

    # ---- remove the dropped packages' files ---------------------------------
    removed_files = 0
    dirs_seen = set()
    for n in drop:
        for path in files_of.get(n, []):
            others = owned_by.get(path, set()) - {n}
            if others & keep:
                continue
            full = tree + path
            try:
                st = os.lstat(full)
            except FileNotFoundError:
                continue
            if stat.S_ISDIR(st.st_mode):
                dirs_seen.add(full)
                continue
            os.unlink(full)
            removed_files += 1
        for suffix in os.listdir(info_dir):
            if suffix.startswith(n + ".") or suffix.startswith(n + ":amd64."):
                os.unlink(os.path.join(info_dir, suffix))
    # Directories the removed packages owned, deepest first, if now empty.
    for d in sorted(dirs_seen, key=len, reverse=True):
        try:
            os.rmdir(d)
        except OSError:
            pass
    stanzas = [s for s in status_text.split("\n\n") if s.strip()]
    kept_stanzas = []
    for s in stanzas:
        m = re.search(r"^Package: (\S+)", s, re.M)
        if m and m.group(1) in drop:
            continue
        kept_stanzas.append(s)
    with open(status_path, "w") as f:
        f.write("\n\n".join(kept_stanzas) + "\n\n")
    say(f"deleted {removed_files} files of removed packages")

    # ---- outright deletions -------------------------------------------------
    if a.delete:
        import glob
        import shutil
        for pat in read_list(a.delete):
            for hit in glob.glob(os.path.join(tree, pat.lstrip("/"))):
                if os.path.isdir(hit) and not os.path.islink(hit):
                    shutil.rmtree(hit)
                else:
                    os.unlink(hit)

    # ---- the NEEDED check, to a fixed point ---------------------------------
    plugin_dirs = ("gdk-pixbuf-2.0/", "/gio/modules/", "/gtk-3.0/3.0.0/", "/gtk-3.0/modules/",
                   "/gvfs/", "/libproxy/", "/dri/", "/gstreamer-1.0/", "/sasl2/", "/libcanberra-")
    removed_plugins = []
    while True:
        elves = []
        for p in walk_elves(""):
            if "/proc/" in p or "/sys/" in p:
                continue
            if is_elf(p):
                elves.append(p)
        with ThreadPoolExecutor(max_workers=os.cpu_count() or 4) as ex:
            infos = list(ex.map(dyn_info, elves))
        missing = []
        for p, (needed, dirs) in zip(elves, infos):
            for lib in needed:
                if not resolve(lib, p, dirs):
                    missing.append((p, lib))
        if not missing:
            break
        progress = False
        hard = []
        for p, lib in missing:
            rel = p[len(tree):]
            protected = rel.startswith(("/opt/", "/usr/local/", "/usr/bin/starx", "/usr/sbin/starx", "/usr/lib/starx"))
            plugin = any(d in rel for d in plugin_dirs)
            stray = not owned_by.get(canon(rel), set()) & keep
            if plugin or (stray and not protected):
                if os.path.exists(p):
                    os.unlink(p)
                    removed_plugins.append(f"{rel} (needs {lib})")
                    progress = True
            else:
                hard.append(f"{rel} needs {lib}")
        if hard:
            say("MISSING LIBRARIES -- these programs would fail to start:")
            for h in sorted(set(hard)):
                say(f"  {h}")
            write_report(a.report, report)
            sys.exit(1)
        if not progress:
            break
    if removed_plugins:
        say("plugins and stray files removed because a library they need is gone:")
        for r in removed_plugins:
            say(f"  {r}")

    # ---- libraries nobody owns and nobody needs -----------------------------
    # Left behind by earlier builds outside dpkg (WebKit for starx-browser was
    # one). Only files no package owns are candidates: a packaged library may
    # be dlopen()ed rather than NEEDED, and the package logic above already
    # decided about those.
    info_of = dict(zip(elves, infos))
    libdir = os.path.join(tree, "usr/lib/x86_64-linux-gnu")
    orphans = []
    while True:
        # Recomputed each round: an orphan may be needed only by another
        # orphan (WebKit's JavaScriptCore), and goes in the round after it.
        needed_real = set()
        for p, (needed, dirs) in info_of.items():
            if not os.path.exists(p):
                continue
            for lib in needed:
                hit = resolve(lib, p, dirs)
                if hit:
                    needed_real.add(os.path.realpath(hit))
        round_ = []
        for n in sorted(os.listdir(libdir)):
            p = os.path.join(libdir, n)
            if ".so" not in n or os.path.isdir(p) or os.path.islink(p):
                continue
            if owned_by.get(canon(p[len(tree):])):
                continue
            if os.path.realpath(p) in needed_real:
                continue
            round_.append(p)
        if not round_:
            break
        for p in round_:
            os.unlink(p)
        orphans.extend(round_)
    # Their symlinks, now dangling.
    for n in os.listdir(libdir):
        p = os.path.join(libdir, n)
        if os.path.islink(p) and not os.path.exists(p) and not owned_by.get(canon(p[len(tree):])):
            os.unlink(p)
            orphans.append(p)
    if orphans:
        say("unowned, unneeded libraries removed: " + " ".join(os.path.basename(o) for o in orphans))
    say(f"NEEDED check: every library of {len(elves)} ELF files is on the tree")
    write_report(a.report, report)


def write_report(path, lines):
    if path:
        with open(path, "w") as f:
            f.write("\n".join(lines) + "\n")


if __name__ == "__main__":
    main()
