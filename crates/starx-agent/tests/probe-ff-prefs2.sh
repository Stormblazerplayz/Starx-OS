#!/bin/bash
# Dump Marionette's recommended automation prefs from the cached Firefox
# (read only), to see which ones matter for tab behaviour.
python3 - <<'PY'
import os, re, struct, zlib
ff = os.path.expanduser("~/.cache/starx/iso/rootfs/opt/firefox")
data = open(ff + "/omni.ja", "rb").read()
i = 0
while True:
    i = data.find(b"PK\x03\x04", i)
    if i < 0:
        break
    ver, flags, method, _t, _d, crc, csize, usize, nlen, xlen = struct.unpack("<HHHHHIIIHH", data[i + 4:i + 30])
    name = data[i + 30:i + 30 + nlen].decode(errors="replace")
    start = i + 30 + nlen + xlen
    if name.endswith("RecommendedPreferences.sys.mjs"):
        body = zlib.decompress(data[start:start + csize], -15) if method == 8 else data[start:start + csize]
        for line in body.decode().splitlines():
            line = line.strip()
            if line.startswith('["'):
                print(line)
        break
    i = start + csize
PY
