#!/bin/bash
# Build Starx Lite -- Starx for Orbit's computer -- and publish it to OrbitPC.
#
#   bash lite/build-lite.sh             # everything: kernel, init, root filesystem
#   bash lite/build-lite.sh --quick     # starx-init + Starx binaries into the last
#                                       # tree, fast squashfs (for a test cycle)
#   bash lite/build-lite.sh --no-publish
#
# Outputs (contract section 2) in OrbitPC/guest/lite/:
#   vmlinuz  initrd.img  starx-lite.sqfs  VERSION  build-info.txt
#
# Nothing here needs root or the network: the kernel source, the Ubuntu root
# filesystem, Firefox and the Rust crates are all already on this machine.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/.." && pwd)"
LITE="$HOME/.cache/starx/lite"
OUT="$LITE/out"
PUB="/mnt/c/Users/Stormblazer/Documents/Projects/OrbitPC/guest/lite"
VERSION="Starx Lite 0.1"
QUICK=0
PUBLISH=1
for a in "$@"; do
    case "$a" in
        --quick) QUICK=1 ;;
        --no-publish) PUBLISH=0 ;;
        *) echo "unknown option $a" >&2; exit 2 ;;
    esac
done
# shellcheck disable=SC1091
[ -f "$HOME/.cargo/env" ] && source "$HOME/.cargo/env"
START=$(date +%s)

# Starx Lite's changes to the compositor and shell live in files that also
# carry other uncommitted work, so they are kept as patches in lite/patches
# too. If the working tree has lost them, say so before building without them.
missing=""
grep -q "fn desktop_names" "$REPO/crates/starx-compositor/src/main.rs" || missing="$missing compositor-main.patch"
grep -q "fn check_scanout" "$REPO/crates/starx-compositor/src/drm.rs" || missing="$missing compositor-drm.patch"
grep -q "fn clipboard_get" "$REPO/crates/starx-compositor/src/main.rs" || missing="$missing compositor-clipboard.patch"
grep -q "fn island_wanted" "$REPO/crates/starx-shell/src/main.rs" || missing="$missing shell-main.patch"
grep -q "fn with_desktop" "$REPO/crates/starx-shell/src/render.rs" || missing="$missing shell-render.patch"
if [ -n "$missing" ]; then
    echo "WARNING: the Starx Lite changes are missing from the compositor/shell sources:" >&2
    echo "  $missing" >&2
    echo "  re-apply with: git apply$(for p in $missing; do printf ' lite/patches/%s' "$p"; done)" >&2
    echo "  (building anyway: no named desktops / island / scanout check in this image)" >&2
fi

if [ "$QUICK" = 0 ]; then
    bash "$HERE/build-kernel.sh"
fi
bash "$HERE/build-init.sh"

if [ "$QUICK" = 0 ]; then
    bash "$HERE/build-rootfs.sh"
else
    TREE="$LITE/rootfs"
    [ -d "$TREE/usr/bin" ] || { echo "no tree yet -- run without --quick once" >&2; exit 1; }
    echo ">> quick: refreshing starx-init and the Starx binaries in the last tree"
    install -m755 "$OUT/starx-init" "$TREE/usr/bin/starx-init"
    [ -f "$REPO/scripts/starxctl.py" ] && install -m755 "$REPO/scripts/starxctl.py" "$TREE/usr/bin/starxctl"
    CT="$LITE/target-gnu"
    CARGO_TARGET_DIR="$CT" cargo build --release --offline -p starx-compositor -p starx-shell \
        --manifest-path "$REPO/Cargo.toml" > "$LITE/cargo-gnu.log" 2>&1 \
        || { echo "compositor/shell build failed:" >&2; grep -E "^error" -A5 "$LITE/cargo-gnu.log" | head -40 >&2; exit 1; }
    install -m755 "$CT/release/starx-compositor" "$TREE/usr/bin/starx-compositor"
    install -m755 "$CT/release/starx-shell" "$TREE/usr/bin/starx-shell"
    rm -f "$TREE/etc/sudoers.d/orbit"     # read-only (0440); replaced below
    cp -r --no-preserve=ownership "$HERE/rootfs/overlay/." "$TREE/"
    chmod 0755 "$TREE/usr/bin/firefox" "$TREE/usr/bin/starx-browser"; chmod 0440 "$TREE/etc/sudoers.d/orbit"
    grep -q "enable-bracketed-paste" "$TREE/etc/inputrc" 2>/dev/null \
        || printf '\n# Starx Lite\nset enable-bracketed-paste off\n' >> "$TREE/etc/inputrc"
    AGENT_BIN="/mnt/c/Users/Stormblazer/Documents/Projects/OrbitPC/guest/lite/bin/starx-agent"
    [ -f "$AGENT_BIN" ] && install -m755 "$AGENT_BIN" "$TREE/usr/bin/starx-agent" && echo "  starx-agent refreshed"
    bash "$HERE/build-rootfs.sh" --fast --squash-only
fi

# -------------------------------------------------------------- build-info
INFO="$OUT/build-info.txt"
{
    echo "$VERSION -- built $(date -u '+%Y-%m-%d %H:%M UTC') on $(hostname) ($( [ "$QUICK" = 1 ] && echo quick || echo full ) build)"
    echo
    echo "kernel      $(cat "$LITE/kbuild/include/config/kernel.release" 2>/dev/null)  vmlinuz $(stat -c %s "$OUT/vmlinuz") bytes, no modules"
    echo "initrd      $(stat -c %s "$OUT/initrd.img") bytes: /init = starx-init ($(stat -c %s "$OUT/starx-init") bytes, static musl), nothing else"
    echo "system      starx-lite.sqfs $(stat -c %s "$OUT/starx-lite.sqfs") bytes (zstd), tree $(du -sh "$LITE/rootfs" | cut -f1)"
    echo "packages    $(grep -c '^Package:' "$LITE/rootfs/var/lib/dpkg/status") Ubuntu 24.04 packages (from the Starx ISO root filesystem, pruned)"
    echo "firefox     $(sed -n 's/^Version=//p' "$LITE/rootfs/opt/firefox/application.ini" | head -1) in /opt/firefox"
    echo "starx       compositor $(stat -c %s "$LITE/rootfs/usr/bin/starx-compositor") bytes, shell $(stat -c %s "$LITE/rootfs/usr/bin/starx-shell") bytes"
    if [ -f "$LITE/rootfs/usr/bin/starx-agent" ]; then
        echo "agent       starx-agent $(stat -c %s "$LITE/rootfs/usr/bin/starx-agent") bytes"
    else
        echo "agent       starx-agent NOT in this image (not built yet)"
    fi
    echo "repo        $(git -C "$REPO" rev-parse --short HEAD 2>/dev/null) (+ uncommitted work)"
    echo
    echo "PID 1 is starx-init (no systemd). Services: udevd, seatd, dbus (session), desktop"
    echo "(starx-compositor --drm + starx-shell), firefox (--marionette, port 2828), starx-agent."
    echo "Kernel command line it reads: starx.lite=1 starx.data=/dev/vdb starx.desktops=A,B,..."
    echo "  starx.tz=Area/City starx.zram=<MB> starx.shell=1 (root shell on ttyS0) starx.debug=1"
    echo "  starx.nobrowser=1 starx.noagent=1 starx.reset=system starx.anim=<x> starx.trim=<s> (0 = never)"
    echo
    echo "---- what the prune removed and why (lite/rootfs/prune.py) ----"
    grep -v '^removed: ' "$OUT/prune-report.txt" 2>/dev/null || true
} > "$INFO"
echo "$VERSION" > "$OUT/VERSION"

if [ "$PUBLISH" = 1 ]; then
    mkdir -p "$PUB"
    for f in vmlinuz initrd.img starx-lite.sqfs VERSION build-info.txt; do
        cp "$OUT/$f" "$PUB/$f.new" && mv "$PUB/$f.new" "$PUB/$f"
    done
    echo ">> published to $PUB"
fi
echo ">> done in $(( $(date +%s) - START )) s"
