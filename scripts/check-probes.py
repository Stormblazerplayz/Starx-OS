"""Compile the `python3 -c` probes embedded in vm-test.py, without a VM.

Several modes drive the guest with a Python program written inside a shell
command inside a Python byte string, sent over a serial console. Three layers
of quoting, and nothing checks the innermost one until the mode runs against a
booted image -- minutes away, and when it fails the guest prints nothing, so
the result reads like a broken compositor rather than a typo.

That is not hypothetical. A rewrite of the `cycle` probe used a real newline
for a `for` loop, which over a serial console submits the line early; and the
failure this was written after reported `windows= forward=no back=no saw=//`,
which is what an empty probe looks like from outside.

    python3 scripts/check-probes.py

Exit status is 0 if every probe compiles. It says nothing about whether they do
the right thing -- only that they are Python.
"""

import ast
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
PATH = os.path.join(HERE, "vm-test.py")


def main():
    src = open(PATH, encoding="utf-8").read()

    # Every byte-string constant, already joined across the implicit
    # concatenation the source spells as adjacent `b"..."` lines. Parsing
    # rather than regexing the file is what makes that joining free.
    blobs = [
        node.value.decode("utf-8", "replace")
        for node in ast.walk(ast.parse(src))
        if isinstance(node, ast.Constant) and isinstance(node.value, bytes)
    ]

    found, bad = 0, 0
    for blob in blobs:
        for m in re.finditer(r"python3 -c \\?\"(.+?)\\?\"(?:\s|$)", blob, re.S):
            body = m.group(1).replace('\\"', '"')
            found += 1
            try:
                compile(body, "<probe>", "exec")
            except SyntaxError as e:
                bad += 1
                print("BROKEN probe: %s" % e)
                print("   " + body[:300])

    if not found:
        print("no probes found — has vm-test.py changed shape?")
        return 1
    print("%d probes compiled, %d broken" % (found, bad))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
