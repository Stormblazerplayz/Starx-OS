#!/bin/bash
# Look inside the cached Firefox (read only) for the Terms of Use prefs and
# how acceptance is decided. Mozilla's omni.ja is an "optimized" zip that
# Python's zipfile refuses, so local headers are walked.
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
            raw = data[start:start + csize]
            if name.endswith((".js", ".mjs")):
                body = zlib.decompress(raw, -15) if method == 8 else raw
                files[name] = body.decode(errors="replace")
            i = start + csize
        except Exception:
            i += 4
src = files.get("defaults/preferences/firefox.js", "")
for line in src.splitlines():
    if "termsofuse" in line or "preonboarding" in line:
        print("firefox.js:", line.strip())
src = files.get("modules/TelemetryReportingPolicy.sys.mjs", "")
lines = src.splitlines()
for k, line in enumerate(lines):
    if re.search(r"acceptedVersion|minimumVersion|TOU_|preonboarding|isUserNotifiedOfCurrentPolicy\(\)|get isUserNotified", line):
        print("TRP %4d: %s" % (k, line.strip()[:160]))
PY
