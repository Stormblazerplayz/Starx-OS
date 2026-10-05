#!/usr/bin/env python3
"""Print a saved browser.read result the way a model would see it (debug aid)."""
import json
import os
import sys

name = sys.argv[1] if len(sys.argv) > 1 else "read_index.json"
r = json.load(open(os.path.expanduser("~/.cache/starx/agent-test/run/" + name)))
print("TITLE:", r["title"], "| URL:", r["url"], "| scope:", r.get("scope"))
print("----- text")
print(r["text"])
print("----- fields")
for f in r["fields"]:
    print(json.dumps(f, ensure_ascii=False))
print("----- buttons")
for b in r["buttons"]:
    print(json.dumps(b, ensure_ascii=False))
print("----- links")
for l in r["links"]:
    print(json.dumps(l, ensure_ascii=False))
print("----- size", len(json.dumps(r, ensure_ascii=False).encode()))
