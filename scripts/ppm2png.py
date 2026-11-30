from pathlib import Path
import struct, zlib
p = Path("/mnt/c/Users/Stormblazer/Documents/Projects/Starx/dist/vm-screendump.ppm")
data = p.read_bytes()
assert data.startswith(b"P6")
i = 2

def skip():
    global i
    while True:
        while i < len(data) and data[i] in b" \t\r\n":
            i += 1
        if i < len(data) and data[i] == ord("#"):
            while i < len(data) and data[i] not in b"\r\n":
                i += 1
            continue
        break

def read_token():
    global i
    skip()
    j = i
    while i < len(data) and data[i] not in b" \t\r\n":
        i += 1
    return data[j:i].decode()

w = int(read_token())
h = int(read_token())
maxv = int(read_token())
skip()
raw = data[i:]
assert maxv == 255

def chunk(tag, payload):
    return struct.pack(">I", len(payload)) + tag + payload + struct.pack(">I", zlib.crc32(tag + payload) & 0xffffffff)

stride = w * 3
rows = [b"\x00" + raw[y * stride:(y + 1) * stride] for y in range(h)]
compressed = zlib.compress(b"".join(rows), 9)
png = b"\x89PNG\r\n\x1a\n"
png += chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
png += chunk(b"IDAT", compressed)
png += chunk(b"IEND", b"")
out = p.with_suffix(".png")
out.write_bytes(png)
print(w, h, out, out.stat().st_size)