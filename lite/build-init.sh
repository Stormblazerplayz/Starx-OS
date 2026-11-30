#!/bin/bash
# Build starx-init (static, musl) and pack Starx Lite's initrd.img around it.
#
#   bash lite/build-init.sh
#
# The initrd holds exactly one program -- /init, which is starx-init -- plus
# the directories and the /dev/console node the kernel needs before /init
# runs. No busybox, no shell, no modules (the Starx Lite kernel has none).
#
# Output: ~/.cache/starx/lite/out/initrd.img and .../starx-init
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/.." && pwd)"
LITE="$HOME/.cache/starx/lite"
OUT="$LITE/out"
export CARGO_TARGET_DIR="$LITE/target"
# shellcheck disable=SC1091
[ -f "$HOME/.cargo/env" ] && source "$HOME/.cargo/env"
mkdir -p "$OUT"

echo "[init] cargo build -p starx-init (musl, static)"
# A failed build must stop here: the old binary is still in the target dir,
# and packing that would ship an init without the change being tested.
LOG="$LITE/cargo-init.log"
if ! cargo build --release --offline -p starx-init --target x86_64-unknown-linux-musl \
    --manifest-path "$REPO/Cargo.toml" > "$LOG" 2>&1; then
    grep -vE "^\s+(Compiling|Finished|Running)" "$LOG" >&2
    echo "[init] starx-init did not build (log: $LOG)" >&2; exit 1
fi
grep -vE "^\s+(Compiling|Finished|Running)" "$LOG" || true
BIN="$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/starx-init"
[ -x "$BIN" ] || { echo "[init] no binary at $BIN" >&2; exit 1; }
if file "$BIN" | grep -q dynamic; then
    echo "[init] $BIN is dynamically linked; the initrd has no loader" >&2; exit 1
fi
cp "$BIN" "$OUT/starx-init"

# gen_init_cpio is the kernel's own tool for exactly this, built alongside the
# kernel: it writes root-owned entries and device nodes without needing root.
GEN="$LITE/kbuild/usr/gen_init_cpio"
[ -x "$GEN" ] || { echo "[init] $GEN missing -- run lite/build-kernel.sh first" >&2; exit 1; }
SPEC="$LITE/initrd.spec"
cat > "$SPEC" <<EOF
dir /dev 0755 0 0
nod /dev/console 0600 0 0 c 5 1
nod /dev/null 0666 0 0 c 1 3
dir /proc 0755 0 0
dir /sys 0755 0 0
dir /run 0755 0 0
dir /mnt 0755 0 0
dir /etc 0755 0 0
file /etc/starx-lite-initrd $HERE/init/initrd-marker 0644 0 0
file /init $OUT/starx-init 0755 0 0
EOF
"$GEN" "$SPEC" | gzip -9 -n > "$OUT/initrd.img.new"
mv "$OUT/initrd.img.new" "$OUT/initrd.img"
echo "[init] starx-init $(stat -c %s "$OUT/starx-init") bytes, initrd.img $(stat -c %s "$OUT/initrd.img") bytes"
