#!/usr/bin/env python3
"""Check Starx Lite's Firefox policies.json against the policy schema of the
Firefox that ships in the image.

    check-policies.py /opt/firefox policies.json

Firefox ignores a policy it does not know (and says so only in about:policies),
and rejects a known one whose value does not fit its schema. Either way the
setting silently does not apply -- so this reads the schema out of the same
browser/omni.ja that will run, and checks every policy and field we set.
"""
import json
import sys
import zipfile


def open_jar(path):
    """omni.ja is Mozilla's "optimized" jar: the central directory is at the
    front of the file, and the end record's pointer to it is not what a zip
    reader expects. Point it at the real central directory and read on."""
    import io
    import struct
    data = bytearray(open(path, "rb").read())
    try:
        return zipfile.ZipFile(io.BytesIO(bytes(data)))
    except zipfile.BadZipFile:
        pass
    # Copy the central directory to the end, where a zip reader looks for it,
    # with an end record pointing at the copy. The entries' offsets to their
    # local headers are absolute, so the data itself does not move.
    eocd = data.rfind(b"PK\x05\x06")
    size_cd, off_cd = struct.unpack_from("<II", data, eocd + 12)
    cd = bytes(data[off_cd:off_cd + size_cd])
    end = bytearray(data[eocd:eocd + 22])
    struct.pack_into("<I", end, 16, len(data))
    return zipfile.ZipFile(io.BytesIO(bytes(data) + cd + bytes(end)))


def main():
    ff, pol = sys.argv[1], sys.argv[2]
    with open_jar(f"{ff}/browser/omni.ja") as z:
        names = [n for n in z.namelist() if n.endswith("policies-schema.json")]
        if not names:
            print("no policies-schema.json in omni.ja; cannot check")
            return 1
        schema = json.loads(z.read(names[0]))
    props = schema.get("properties", {})
    ours = json.load(open(pol))["policies"]
    bad = 0
    for name, value in ours.items():
        if name not in props:
            print(f"UNKNOWN policy {name} (this Firefox ignores it)")
            bad += 1
            continue
        s = props[name]
        if isinstance(value, dict) and s.get("type") == "object":
            known = s.get("properties", {})
            for k in value:
                if known and k not in known:
                    print(f"UNKNOWN field {name}.{k}")
                    bad += 1
    print(f"{len(ours)} policies checked against {names[0]}: {bad} problem(s)")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
