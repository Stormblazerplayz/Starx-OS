#!/usr/bin/env python3
"""check.py -- tests for assets/starx-files that need no desktop: the wrapper's behaviour, the icon set's coverage, the CSS's shape.

    python3 assets/starx-files/tools/check.py

What it proves, and what it cannot: the wrapper is run for real against a stand-in for pcmanfm that prints its environment, in a
scratch HOME, so what it exports, writes and refuses to overwrite is observed rather than read. The SVGs are parsed as XML and
compared with the names Adwaita draws (a name Adwaita has and this set lacks would show a blue Adwaita icon among Starx ones).
How the result LOOKS is not tested here; that was done by photographing the file manager in a guest, and the screenshots are the
evidence.
"""
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
WRAPPER = os.path.join(HERE, "bin", "pcmanfm")
fails = 0


def check(ok, what, detail=""):
    global fails
    if not ok:
        fails += 1
    print("%s  %s%s" % ("PASS" if ok else "FAIL", what, ("  (" + detail + ")") if detail else ""))


# the places and mime names Adwaita 46 draws (listed from a Starx Lite guest, 2026-10-07)
ADWAITA_PLACES = "folder-documents folder-download folder-drag-accept folder-music folder-pictures folder-publicshare folder-remote folder-templates folder-videos folder network-server network-workgroup user-bookmarks user-desktop user-home user-trash".split()
ADWAITA_MIME = (
    "application-certificate application-x-addon application-x-executable application-x-firmware application-x-generic application-x-sharedlib "
    "audio-x-generic font-x-generic image-x-generic inode-directory inode-symlink model package-x-generic text-html text-x-generic text-x-preview "
    "text-x-script video-x-generic x-office-addressbook x-office-document-template x-office-document x-office-drawing x-office-presentation-template "
    "x-office-presentation x-office-spreadsheet-template x-office-spreadsheet x-package-repository"
).split()

# ---------------------------------------------------------------------------------------------- the icons
icons = os.path.join(HERE, "icons", "Adwaita", "scalable")
for ctx, names in (("places", ADWAITA_PLACES), ("mimetypes", ADWAITA_MIME)):
    missing = [n for n in names if not os.path.exists(os.path.join(icons, ctx, n + ".svg"))]
    check(not missing, "every %s icon Adwaita draws has a Starx one" % ctx, "missing: %s" % ", ".join(missing))
bad = []
count = 0
for root, _, files in os.walk(os.path.join(HERE, "icons")):
    for f in files:
        p = os.path.join(root, f)
        count += 1
        if not f.endswith(".svg"):
            bad.append("not an svg: " + os.path.relpath(p, HERE))
            continue
        try:
            t = ET.parse(p).getroot()
            if not t.tag.endswith("svg") or t.get("viewBox") != "0 0 64 64":
                bad.append("odd root: " + os.path.relpath(p, HERE))
        except ET.ParseError as e:
            bad.append("%s: %s" % (os.path.relpath(p, HERE), e))
check(count > 50 and not bad, "all %d icon files are SVG with a 64x64 viewBox, and well-formed" % count, "; ".join(bad[:4]))
check(not os.path.exists(os.path.join(HERE, "icons", "Adwaita", "index.theme")), "no index.theme is shipped (a second definition of Adwaita would replace the real one)")
check(not any("<filter" in open(os.path.join(r, f), encoding="utf-8").read() for r, _, fs in os.walk(os.path.join(HERE, "icons")) for f in fs), "no SVG filters (each costs a rasterisation per icon and size)")

# -------------------------------------------------------------------------------------------------- the CSS
css = open(os.path.join(HERE, "themes", "Starx", "gtk-3.0", "gtk-dark.css"), encoding="utf-8").read()
check(css.lstrip().startswith("/*") and '@import url("resource:///org/gtk/libgtk/theme/Adwaita/gtk-contained-dark.css");' in css, "the CSS imports the built-in dark Adwaita first")
check(css.count("{") == css.count("}"), "braces balance", "%d open, %d close" % (css.count("{"), css.count("}")))
check(css.count("/*") == css.count("*/"), "comments are closed")
check("#34d399" in css and "#38bdf8" in css, "the shell's accents (mint, sky) are the ones used")

# ------------------------------------------------------------------------------------------------ the wrapper
check(os.path.isfile(WRAPPER), "the wrapper is in bin/pcmanfm")
r = subprocess.run(["sh", "-n", WRAPPER], capture_output=True, text=True)
check(r.returncode == 0, "the wrapper is valid sh", r.stderr.strip())

tmp = tempfile.mkdtemp(prefix="starx-files-check-")
try:
    fake = os.path.join(tmp, "fake-pcmanfm")
    open(fake, "w").write('#!/bin/sh\necho "ARGS=$*"\necho "GTK_THEME=$GTK_THEME"\necho "XDG_DATA_DIRS=$XDG_DATA_DIRS"\n')
    os.chmod(fake, 0o755)

    def run(home, files_dir, args=("~",), env_extra=None):
        env = {"PATH": os.environ["PATH"], "HOME": home, "STARX_FILES_DIR": files_dir, "STARX_PCMANFM": fake}
        env.pop("XDG_CONFIG_HOME", None)
        env.update(env_extra or {})
        p = subprocess.run(["sh", WRAPPER] + list(args), capture_output=True, text=True, env=env)
        return p.returncode, dict(l.split("=", 1) for l in p.stdout.splitlines() if "=" in l)

    # 1. installed: the theme and the data dir are set, the real program is run with its arguments untouched
    home = os.path.join(tmp, "home1")
    for d in ("Documents", "Downloads", "Pictures"):
        os.makedirs(os.path.join(home, d))
    rc, out = run(home, HERE, ("/some/folder", "--no-desktop"))
    check(rc == 0 and out.get("ARGS") == "/some/folder --no-desktop", "the real program is exec'd with the arguments as given", str(out))
    check(out.get("GTK_THEME") == "Starx:dark", "GTK_THEME is Starx:dark when the theme is installed")
    check(out.get("XDG_DATA_DIRS", "").startswith(HERE + ":") and "/usr/share" in out.get("XDG_DATA_DIRS", ""), "the Starx data dir goes FIRST in XDG_DATA_DIRS and the rest is kept", out.get("XDG_DATA_DIRS", ""))

    # 2. first run: the places are written, only for folders that exist
    ud = open(os.path.join(home, ".config", "user-dirs.dirs")).read()
    check('XDG_DOCUMENTS_DIR="$HOME/Documents"' in ud and 'XDG_VIDEOS_DIR="$HOME/Videos"' in ud and ud.count("XDG_") == 8, "user-dirs.dirs names the eight standard folders")
    bm = open(os.path.join(home, ".gtk-bookmarks")).read().splitlines()
    check(bm == ["file://%s/Documents Documents" % home, "file://%s/Downloads Downloads" % home, "file://%s/Pictures Pictures" % home], "bookmarks list the folders that exist, in order, and not the ones that do not", str(bm))

    # 3. never overwritten once they exist
    open(os.path.join(home, ".gtk-bookmarks"), "w").write("file:///mine Mine\n")
    open(os.path.join(home, ".config", "user-dirs.dirs"), "w").write('XDG_DOCUMENTS_DIR="$HOME/Papers"\n')
    run(home, HERE)
    check(open(os.path.join(home, ".gtk-bookmarks")).read() == "file:///mine Mine\n", "an existing ~/.gtk-bookmarks is never touched")
    check(open(os.path.join(home, ".config", "user-dirs.dirs")).read() == 'XDG_DOCUMENTS_DIR="$HOME/Papers"\n', "an existing user-dirs.dirs is never touched")

    # 4. XDG_CONFIG_HOME is honoured
    home2 = os.path.join(tmp, "home2")
    os.makedirs(home2)
    cfg = os.path.join(tmp, "cfg")
    run(home2, HERE, env_extra={"XDG_CONFIG_HOME": cfg})
    check(os.path.exists(os.path.join(cfg, "user-dirs.dirs")) and not os.path.exists(os.path.join(home2, ".config")), "XDG_CONFIG_HOME decides where user-dirs.dirs goes")

    # 5. not installed: nothing about the theme is exported, the program still runs
    empty = os.path.join(tmp, "empty")
    os.makedirs(empty)
    rc, out = run(os.path.join(tmp, "home3"), empty, ("x",), env_extra={"GTK_THEME": "Adwaita:dark", "XDG_DATA_DIRS": "/usr/share"})
    check(rc == 0 and out.get("ARGS") == "x", "without the Starx files the real program still runs")
    check(out.get("GTK_THEME") == "Adwaita:dark" and out.get("XDG_DATA_DIRS") == "/usr/share", "and the environment it was given is left exactly as it was", str(out))

    # 6. no HOME at all is not an error
    env = {"PATH": os.environ["PATH"], "STARX_FILES_DIR": empty, "STARX_PCMANFM": fake}
    p = subprocess.run(["sh", WRAPPER], capture_output=True, text=True, env=env)
    check(p.returncode == 0, "a missing HOME does not stop the file manager from starting", p.stderr.strip())
finally:
    shutil.rmtree(tmp, ignore_errors=True)

print("\n%s: %d failed" % ("FAILED" if fails else "all passed", fails))
sys.exit(1 if fails else 0)
