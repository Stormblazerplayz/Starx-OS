#!/bin/bash
# A Starx Lite data disk for testing a new starx-agent without rebuilding the
# image: an ext4 'orbit-data' filesystem whose system/upper layer already holds
# /usr/bin/starx-agent. starx-init stacks that layer over the read-only image,
# so the newer agent is the one that runs. Root-owned files come from building
# inside a user namespace (no real root needed).
#   bash make-data-disk.sh <agent binary> <output.img> [size, default 512M]
set -euo pipefail
AGENT="$1"; OUT="$2"; SIZE="${3:-512M}"
T="$(mktemp -d ~/.cache/starx/agent-test/datatree.XXXXXX)"
mkdir -p "$T/system/upper/usr/bin" "$T/system/work" "$T/home"
install -m755 "$AGENT" "$T/system/upper/usr/bin/starx-agent"
rm -f "$OUT"
truncate -s "$SIZE" "$OUT"
unshare -r mke2fs -q -t ext4 -L orbit-data -E root_owner=0:0 -d "$T" "$OUT"
rm -rf "$T"
ls -la "$OUT"
