#!/bin/bash
# Build the Starx Lite kernel.
#
#   bash lite/build-kernel.sh            # build (incremental after the first run)
#
# Source: ~/.cache/starx/kernel/linux-6.12 (the tree the normal Starx build
# uses). That tree has its own .config and objects in it, and Kbuild refuses an
# out-of-tree O= build from a source tree that is not clean -- so it is copied
# once to ~/.cache/starx/lite/linux-6.12, cleaned there, and built out of tree
# into ~/.cache/starx/lite/kbuild. The original tree is never written to.
#
# Output: ~/.cache/starx/lite/out/vmlinuz (+ config, System.map)
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
SRC_ORIG="$HOME/.cache/starx/kernel/linux-6.12"
LITE="$HOME/.cache/starx/lite"
SRC="$LITE/linux-6.12"
KB="$LITE/kbuild"
OUT="$LITE/out"
FRAG="$HERE/kernel/starx-lite.config"

mkdir -p "$LITE" "$KB" "$OUT"

if [ ! -f "$SRC/.starx-lite-copy" ]; then
    echo "[kernel] copying the 6.12 source tree (once) -> $SRC"
    rm -rf "$SRC.partial"
    # Source files only: the original tree carries a full build (objects,
    # vmlinux) that a clean copy does not need.
    mkdir -p "$SRC.partial"
    tar -C "$SRC_ORIG" \
        --exclude='*.o' --exclude='*.a' --exclude='*.cmd' --exclude='.*.cmd' \
        --exclude='*.ko' --exclude='*.mod' --exclude='*.mod.c' --exclude='*.order' \
        --exclude='./vmlinux*' --exclude='./System.map' --exclude='./modules.*' \
        -cf - . | tar -C "$SRC.partial" -xf -
    make -C "$SRC.partial" mrproper >/dev/null
    touch "$SRC.partial/.starx-lite-copy"
    mv "$SRC.partial" "$SRC"
fi

echo "[kernel] config: allnoconfig + $FRAG"
make -C "$SRC" O="$KB" allnoconfig >/dev/null
# Kbuild's merge helper: later lines win, unset lines are written as
# "# CONFIG_X is not set" and honoured.
"$SRC/scripts/kconfig/merge_config.sh" -m -O "$KB" "$KB/.config" "$FRAG" >/dev/null
make -C "$SRC" O="$KB" olddefconfig >/dev/null

# Every option the fragment turns on must still be on. olddefconfig drops an
# option whose dependencies are unmet without a word.
missing=0
while IFS= read -r line; do
    case "$line" in
        CONFIG_*=*)
            key="${line%%=*}"
            if ! grep -qxF "$line" "$KB/.config"; then
                echo "[kernel] NOT APPLIED: $line   (got: $(grep -E "^$key=|^# $key is not set" "$KB/.config" || echo absent))"
                missing=1
            fi ;;
    esac
done < "$FRAG"
[ "$missing" = 0 ] || { echo "[kernel] config fragment did not apply cleanly"; exit 1; }

echo "[kernel] building bzImage with $(nproc) jobs"
rm -f "$KB/arch/x86/boot/bzImage"
if ! make -C "$SRC" O="$KB" -j"$(nproc)" bzImage > "$LITE/kernel-build.log" 2>&1; then
    echo "[kernel] build failed; last lines of $LITE/kernel-build.log:"
    grep -E "error|Error" "$LITE/kernel-build.log" | head -20
    tail -20 "$LITE/kernel-build.log"
    exit 1
fi
grep -E "warning:" "$LITE/kernel-build.log" | head -10 || true

cp "$KB/arch/x86/boot/bzImage" "$OUT/vmlinuz"
cp "$KB/.config" "$OUT/kernel.config"
cp "$KB/System.map" "$OUT/System.map"
echo "[kernel] $(cat "$KB/include/config/kernel.release") -> $OUT/vmlinuz ($(stat -c %s "$OUT/vmlinuz") bytes)"
