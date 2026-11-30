#!/bin/bash
# Build Starx Lite's root filesystem: starx-lite.sqfs.
#
#   bash lite/build-rootfs.sh [--fast]      # --fast: quicker, larger squashfs
#
# Starts from a COPY of the ISO's root filesystem (~/.cache/starx/iso/rootfs,
# never modified) and makes it Starx Lite:
#
#   1. prune     -- lite/rootfs/prune.py: keep what keep.txt asks for and what
#                   that depends on, drop the rest, then prove every program
#                   left still finds all of its libraries.
#   2. overlay   -- lite/rootfs/overlay/: branding, Firefox policy + profile,
#                   the start page, sudo rule for power-off.
#   3. Starx     -- the compositor and shell built from this repo, starx-init
#                   (static) as /sbin/init, starx-agent if it has been built.
#   4. accounts  -- the ISO's 'starx' user becomes 'orbit'; root is locked.
#   5. squashfs  -- zstd, root-owned, with the modes that matter set
#                   explicitly (sudo, unix_chkpwd, /var/tmp...).
#
# Output: ~/.cache/starx/lite/out/starx-lite.sqfs (+ prune-report.txt)
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/.." && pwd)"
SRC="$HOME/.cache/starx/iso/rootfs"
LITE="$HOME/.cache/starx/lite"
TREE="$LITE/rootfs"
OUT="$LITE/out"
AGENT_BIN="/mnt/c/Users/Stormblazer/Documents/Projects/OrbitPC/guest/lite/bin/starx-agent"
VERSION="Starx Lite 0.1"
FAST=0
SQUASH_ONLY=0
for a in "$@"; do
    case "$a" in
        --fast) FAST=1 ;;
        # Re-make the squashfs from the tree the last full run left.
        --squash-only) SQUASH_ONLY=1 ;;
    esac
done
# shellcheck disable=SC1091
[ -f "$HOME/.cargo/env" ] && source "$HOME/.cargo/env"
say() { printf '\n>> %s\n' "$*"; }
mkdir -p "$OUT"

[ -d "$SRC/usr/bin" ] || { echo "no ISO rootfs at $SRC" >&2; exit 1; }
[ -x "$OUT/starx-init" ] || { echo "run lite/build-init.sh first" >&2; exit 1; }

if [ "$SQUASH_ONLY" = 0 ]; then
# ------------------------------------------------------------------ 1. copy
say "Copying the ISO root filesystem (the original is not touched)"
rm -rf "$TREE"
cp -a "$SRC" "$TREE"
echo "  $(du -sh "$TREE" | cut -f1) before"

# ----------------------------------------------------------------- 2. prune
say "Pruning"
python3 "$HERE/rootfs/prune.py" "$TREE" \
    --keep "$HERE/rootfs/keep.txt" --drop "$HERE/rootfs/drop.txt" \
    --delete "$HERE/rootfs/delete.txt" --report "$OUT/prune-report.txt" \
    | grep -vE "^removed: " || { echo "prune failed -- see $OUT/prune-report.txt" >&2; exit 1; }
echo "  $(du -sh "$TREE" | cut -f1) after"

# ------------------------------------------------------------- 3. overlay
say "Starx Lite files"
rm -f "$TREE/usr/bin/firefox"            # was a symlink into /opt; now a wrapper
cp -r --no-preserve=ownership "$HERE/rootfs/overlay/." "$TREE/"
chmod 0755 "$TREE/usr/bin/firefox" "$TREE/usr/bin/starx-browser"
chmod 0440 "$TREE/etc/sudoers.d/orbit"
mkdir -p "$TREE/etc/starx-lite"
echo "$VERSION" > "$TREE/etc/starx-lite/VERSION"
# A policy this Firefox does not know, or one that does not fit its schema,
# is silently not applied; check against the omni.ja that will run.
python3 "$HERE/rootfs/check-policies.py" "$TREE/opt/firefox" "$TREE/opt/firefox/distribution/policies.json" \
    | sed 's/^/  /'
sed -i 's|^Exec=.*|Exec=/usr/bin/firefox %u|' "$TREE/usr/share/applications/firefox.desktop"

# Things systemd used to own, made plain files or pointed at /run.
ln -sfn /run/starx-lite/localtime "$TREE/etc/localtime"
echo "Etc/UTC" > "$TREE/etc/timezone"
rm -f "$TREE/etc/resolv.conf"
cat > "$TREE/etc/resolv.conf" <<'EOF'
# Starx Lite has no network card and no DNS of its own. Browsing goes through
# starx-agent's proxy on 127.0.0.1:3128, which resolves names on the host.
options timeout:1 attempts:1
EOF
: > "$TREE/etc/machine-id"               # made at first boot (starx-init)
mkdir -p "$TREE/var/lib/dbus"
ln -sfn /etc/machine-id "$TREE/var/lib/dbus/machine-id"
cat > "$TREE/etc/fstab" <<'EOF'
# Starx Lite mounts nothing from here: starx-init sets up / (an overlay of the
# system image and the data disk), /data, /home, /run, /tmp and /dev itself.
EOF
mkdir -p "$TREE/data" "$TREE/home" "$TREE/var/log" "$TREE/var/tmp"
# Bracketed paste wraps every prompt in escape codes, which is noise on the
# serial line the tests read and on any terminal that is not a terminal.
grep -q "enable-bracketed-paste" "$TREE/etc/inputrc" 2>/dev/null \
    || printf '\n# Starx Lite\nset enable-bracketed-paste off\n' >> "$TREE/etc/inputrc"

# --------------------------------------------------------- 4. Starx itself
say "Starx binaries"
CT="$LITE/target-gnu"
if CARGO_TARGET_DIR="$CT" cargo build --release --offline -p starx-compositor -p starx-shell \
        --manifest-path "$REPO/Cargo.toml" > "$LITE/cargo-gnu.log" 2>&1; then
    install -m755 "$CT/release/starx-compositor" "$TREE/usr/bin/starx-compositor"
    install -m755 "$CT/release/starx-shell" "$TREE/usr/bin/starx-shell"
    echo "  compositor + shell built from this repo"
else
    echo "  WARNING: compositor/shell did not build (see $LITE/cargo-gnu.log);" \
         "keeping the ISO's binaries"
fi
install -m755 "$OUT/starx-init" "$TREE/usr/bin/starx-init"
# The repo's starxctl rather than the ISO's copy: it answers when run as root
# against orbit's desktop (see the reply-socket note in it).
[ -f "$REPO/scripts/starxctl.py" ] && install -m755 "$REPO/scripts/starxctl.py" "$TREE/usr/bin/starxctl"
ln -sfn ../bin/starx-init "$TREE/usr/sbin/init"
for n in poweroff reboot halt shutdown; do
    rm -f "$TREE/usr/sbin/$n"
    ln -s ../bin/starx-init "$TREE/usr/sbin/$n"
done
if [ -x "$AGENT_BIN" ] || [ -f "$AGENT_BIN" ]; then
    install -m755 "$AGENT_BIN" "$TREE/usr/bin/starx-agent"
    echo "  starx-agent installed ($(stat -c %s "$AGENT_BIN") bytes)"
else
    echo "  starx-agent not built yet ($AGENT_BIN); the image boots without it"
fi

# ------------------------------------------------------------- 5. accounts
say "Accounts"
python3 - "$TREE" <<'PY'
import sys, os
t = sys.argv[1]
def rw(name, fn):
    p = os.path.join(t, "etc", name)
    lines = open(p).read().splitlines()
    out = [l for l in (fn(l.split(":")) for l in lines) if l is not None]
    open(p, "w").write("\n".join(out) + "\n")

def passwd(f):
    if f[0] == "starx":
        f[0] = "orbit"; f[4] = "Orbit"; f[5] = "/home/orbit"; f[6] = "/bin/bash"
    return ":".join(f)

def shadow(f):
    if f[0] == "starx":
        f[0] = "orbit"
    if f[0] in ("orbit", "root"):
        f[1] = "!"     # no password: nobody logs in; the session is started by init
    return ":".join(f)

def group(f):
    if f[0] == "starx":
        f[0] = "orbit"
    members = [m for m in f[3].split(",") if m and m != "starx"] if len(f) > 3 else []
    if f[0] in ("video", "input", "render", "audio", "users"):
        members.append("orbit")
    if len(f) > 3:
        f[3] = ",".join(dict.fromkeys(members))
    return ":".join(f)

def gshadow(f):
    if f[0] == "starx":
        f[0] = "orbit"
    if len(f) > 3:
        f[3] = ",".join("orbit" if m == "starx" else m for m in f[3].split(",") if m)
    return ":".join(f)

rw("passwd", passwd); rw("shadow", shadow); rw("group", group)
if os.path.exists(os.path.join(t, "etc/gshadow")):
    rw("gshadow", gshadow)
PY
rm -f "$TREE/etc/sudoers.d/starx"
grep -E "^(orbit|root):" "$TREE/etc/passwd"
grep -E "^(video|input|render|orbit):" "$TREE/etc/group"

# --------------------------------------------- 6. caches the prune changed
say "Library and loader caches"
# Run the image's own tools inside it, in a user namespace (no root needed).
inside() { unshare -r chroot "$TREE" "$@"; }
if inside /usr/sbin/ldconfig 2>/dev/null; then
    echo "  ld.so.cache rebuilt"
else
    echo "  WARNING: could not run ldconfig in the tree; ld.so.cache is the ISO's"
fi
GPQL=/usr/lib/x86_64-linux-gnu/gdk-pixbuf-2.0/gdk-pixbuf-query-loaders
if [ -x "$TREE$GPQL" ] && inside "$GPQL" --update-cache 2>/dev/null; then
    echo "  gdk-pixbuf loaders.cache rebuilt"
fi

fi  # SQUASH_ONLY

# ------------------------------------------------------------ 7. squashfs
say "Squashfs"
SHADOW_GID=$(awk -F: '$1=="shadow"{print $3}' "$TREE/etc/group")
PSEUDO="$LITE/pseudo.txt"
cat > "$PSEUDO" <<EOF
usr/bin/sudo m 4755 0 0
usr/bin/su m 4755 0 0
usr/bin/passwd m 4755 0 0
usr/sbin/unix_chkpwd m 2755 0 ${SHADOW_GID:-42}
etc/shadow m 640 0 ${SHADOW_GID:-42}
etc/gshadow m 640 0 ${SHADOW_GID:-42}
etc/sudoers m 440 0 0
etc/sudoers.d m 750 0 0
etc/sudoers.d/orbit m 440 0 0
var/tmp m 1777 0 0
tmp m 1777 0 0
root m 700 0 0
EOF
LEVEL=19
[ "$FAST" = 1 ] && LEVEL=3
rm -f "$OUT/starx-lite.sqfs.new"
# In a user namespace where this build's own uid is root, rather than with
# -all-root: -all-root also overrides the owners the pseudo file sets, which
# left unix_chkpwd setgid to group root instead of shadow -- a setgid bit that
# grants nothing. Every file in the tree is ours, so in here every file is
# root's, and the pseudo entries above are the only exceptions.
unshare -r mksquashfs "$TREE" "$OUT/starx-lite.sqfs.new" -comp zstd -Xcompression-level "$LEVEL" \
    -b 256K -pf "$PSEUDO" -noappend -quiet -no-progress
mv "$OUT/starx-lite.sqfs.new" "$OUT/starx-lite.sqfs"

# Check the modes on the artefact, not on the build log.
LISTING=$(unsquashfs -lln "$OUT/starx-lite.sqfs" 2>/dev/null)
grep -E " squashfs-root/(usr/bin/sudo|usr/sbin/unix_chkpwd|var/tmp|etc/shadow|etc/sudoers.d/orbit|usr/bin/starx-init)$" <<< "$LISTING" | sed 's/^/  /'
grep -q "^-rwxr-sr-x 0/${SHADOW_GID:-42} .* squashfs-root/usr/sbin/unix_chkpwd$" <<< "$LISTING" \
    || { echo "unix_chkpwd is not setgid shadow in the image" >&2; exit 1; }
NOTROOT=$(awk 'NR>3 && $2 !~ /^0\// {print}' <<< "$LISTING" | grep -vE "unix_chkpwd|etc/g?shadow$" | head -5 || true)
[ -z "$NOTROOT" ] || { echo "files not owned by root in the image:" >&2; echo "$NOTROOT" >&2; exit 1; }
echo "  $(du -h "$OUT/starx-lite.sqfs" | cut -f1) starx-lite.sqfs from $(du -sh "$TREE" | cut -f1) of tree"
