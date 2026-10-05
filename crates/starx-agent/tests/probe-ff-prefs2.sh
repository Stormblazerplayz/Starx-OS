#!/bin/bash
# Read only: what Firefox 155 writes when the Terms of Use are accepted on its
# welcome screen (so the agent's check looks for the right thing), and
# Marionette's automation pref set.
python3 - <<'PY'
import os, re, struct, zlib
ff = os.path.expanduser("~/.cache/starx/iso/rootfs/opt/firefox")
files = {}
for jar in (ff + "/omni.ja", ff + "/browser/omni.ja"):
    data = open(jar, "rb").read()
    i = 0
    while True:
        i = data.find(b"PK\x03\x04", i)
        if i < 0:
            break
        try:
            ver, flags, method, _t, _d, crc, csize, usize, nlen, xlen = struct.unpack("<HHHHHIIIHH", data[i + 4:i + 30])
            name = data[i + 30:i + 30 + nlen].decode(errors="replace")
            start = i + 30 + nlen + xlen
            if name.endswith((".js", ".mjs")):
                raw = data[start:start + csize]
                files[name] = (zlib.decompress(raw, -15) if method == 8 else raw).decode(errors="replace")
            i = start + csize
        except Exception:
            i += 4
for n in ("modules/asrouter/OnboardingMessageProvider.sys.mjs", "chrome/toolkit/res/messaging-system/lib/SpecialMessageActions.sys.mjs"):
    src = files.get(n, "")
    lines = src.splitlines()
    for k, line in enumerate(lines):
        if "termsofuse.accepted" in line or "SET_TERMS_OF_USE" in line.upper() or "acceptedVersion" in line:
            print("%s:%d: %s" % (n.split("/")[-1], k, line.strip()[:170]))
            for j in range(k + 1, min(k + 4, len(lines))):
                print("        ", lines[j].strip()[:170])
PY
