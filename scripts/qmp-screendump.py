#!/usr/bin/env python3
import socket, json, os, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(10)
s.connect("/tmp/starx-vm.qmp")

def recv_msg():
    buf = b""
    while True:
        chunk = s.recv(4096)
        if not chunk:
            break
        buf += chunk
        if b"\n" in buf:
            line, _, rest = buf.partition(b"\n")
            return line.decode("utf-8", "replace")
    return buf.decode("utf-8", "replace")

print("greeting", recv_msg()[:240])
s.sendall(b'{"execute":"qmp_capabilities"}\n')
print("caps", recv_msg()[:240])
path = "/mnt/c/Users/Stormblazer/Documents/Projects/Starx/dist/vm-screendump.ppm"
s.sendall(('{"execute":"screendump","arguments":{"filename":"%s"}}\n' % path).encode())
print("dump", recv_msg()[:300])
if os.path.exists(path):
    print("size", os.path.getsize(path))
else:
    print("missing", path)
    sys.exit(1)