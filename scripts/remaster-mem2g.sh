#!/usr/bin/env bash
# Resume: bake MemoryHigh=2G / MemoryMax=4G into dist/starx.iso (or dated copy).
# Sources already carry those values in iso/starx.service + iso/build-iso.sh.
# Cached rootfs under ~/.cache/starx/iso/rootfs was synced to match.
#
# Run from WSL Ubuntu (not Windows PowerShell):
#   bash /mnt/c/Users/Stormblazer/Documents/Projects/Starx/scripts/remaster-mem2g.sh
#
# Blockers this script avoids walking into:
# - Do not sudo-chown the whole /mnt/c tree (WSL permission death-spiral).
# - WORK lands under ~/.cache/starx when ROOT is /mnt/* (see build-iso.sh).
# - Stop any guest that has dist/starx.iso open before overwriting.
set -euo pipefail
ROOT="/mnt/c/Users/Stormblazer/Documents/Projects/Starx"
export PATH="$HOME/.local/prefix/usr/bin:$HOME/.local/prefix/usr/sbin:$PATH"
export LD_LIBRARY_PATH="$HOME/.local/prefix/usr/lib/x86_64-linux-gnu${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

for t in mksquashfs xorriso; do
  command -v "$t" >/dev/null || { echo "missing $t — run scripts/setup.sh in WSL first"; exit 1; }
done

# Prefer a dated ISO so a running VB guest on starx.iso is not stomped.
STAMP=$(date +%Y%m%d)
OUT_NAME="starx-mem2g-${STAMP}.iso"
export STARX_ISO_NAME="$OUT_NAME"

cd "$ROOT"
# build-iso.sh writes to ~/.cache/starx/iso/starx.iso when ROOT is under /mnt.
bash iso/build-iso.sh

CACHE_ISO="$HOME/.cache/starx/iso/starx.iso"
DIST="$ROOT/dist"
mkdir -p "$DIST"
if [ -f "$CACHE_ISO" ]; then
  cp -f "$CACHE_ISO" "$DIST/$OUT_NAME"
  # Also refresh starx.iso only if nothing has it open.
  if ! fuser "$DIST/starx.iso" >/dev/null 2>&1; then
    cp -f "$CACHE_ISO" "$DIST/starx.iso"
    echo "updated dist/starx.iso and dist/$OUT_NAME"
  else
    echo "dist/starx.iso is open — left alone; wrote dist/$OUT_NAME only"
  fi
  ls -lh "$DIST/$OUT_NAME" "$DIST/starx.iso" 2>/dev/null || true
else
  echo "expected $CACHE_ISO after build-iso.sh — check that script's OUT path"
  exit 1
fi
