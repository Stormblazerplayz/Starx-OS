#!/bin/bash
# build-update-image.sh -- the Lite-pipeline image (kernel + initrd + system squashfs) with the Starx boot animation, the live-update
# service and the seamless taskbar, from an already-built root tree. Additive: it changes nothing the other lite/ scripts do and
# it publishes NOWHERE -- the result is a folder you copy where you want it.
#
#   bash lite/build-update-image.sh [--out DIR] [--base-tree DIR] [--kernel FILE] [--no-build] [--level N]
#
#   --base-tree  the root tree to start from (default ~/.cache/starx-lite-0.2/rootfs, the tree of the Lite 0.2 image: copied, never modified)
#   --kernel     the kernel to ship (default OrbitPC/guest/lite-0.2/vmlinuz: copied, never modified)
#   --out        where the image folder is made (default ~/.cache/starx-next/image)
#   --no-build   use the programs already built in $CARGO_TARGET_DIR (default ~/.cache/starx-next/target) instead of building them
#   --level      zstd level for the squashfs (default 3: quick; 19 is what the full builds use)
#
# What goes in on top of the base tree:
#   /usr/bin/starx-compositor, starx-shell     the desktop of THIS tree (the shell is the keeper + worker, see crates/starx-shell/src/keeper.rs)
#   /usr/bin/starx-init                        stage two (the animation, the update service)
#   /usr/bin/starx-splash                      the boot / shutdown / restart animation (crates/starx-splash)
#   /usr/bin/starx-update, /etc/starx/update.pub   the live-update service and the public key bundles must be signed with
#   /etc/starx/image-build                     what this image was made from, for later
# and /splash in the initrd (stage one starts the animation from there).
#
# The public key is ~/.starx-update/update.pub (made once by scripts/starx-update-pack.sh --init); the matching secret never leaves WSL.
# The machine runs the animation with starx.splash=1 and the updater with starx.update=1 on its kernel command line.
#
# Gentle: nice 19, 2 jobs, a private cargo target dir, mksquashfs capped at 768 MB and 2 processors, and it refuses to start without 4.5 GB free.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/.." && pwd)"
BASE="$HOME/.cache/starx-lite-0.2/rootfs"
KERNEL="/mnt/c/Users/Stormblazer/Documents/Projects/OrbitPC/guest/lite-0.2/vmlinuz"
OUT="$HOME/.cache/starx-next/image"
BUILD=1
LEVEL=3
PUBKEY="${STARX_UPDATE_PUB:-$HOME/.starx-update/update.pub}"
GEN="$HOME/.cache/starx-lite-0.2/kbuild/usr/gen_init_cpio"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/starx-next/target}"
while [ $# -gt 0 ]; do
    case "$1" in
        --out) OUT="$2"; shift ;;
        --base-tree) BASE="$2"; shift ;;
        --kernel) KERNEL="$2"; shift ;;
        --no-build) BUILD=0 ;;
        --level) LEVEL="$2"; shift ;;
        *) echo "unknown option $1" >&2; exit 2 ;;
    esac
    shift
done
# shellcheck disable=SC1091
[ -f "$HOME/.cargo/env" ] && source "$HOME/.cargo/env"
say() { printf '\n>> %s\n' "$*"; }

avail_mb=$(awk '/MemAvailable/ {print int($2/1024)}' /proc/meminfo)
echo "available RAM: ${avail_mb} MB"
[ "$avail_mb" -ge 4500 ] || { echo "not enough free RAM to build gently (need 4500 MB); stopping" >&2; exit 3; }
[ -d "$BASE/usr/bin" ] || { echo "no base tree at $BASE" >&2; exit 2; }
[ -f "$KERNEL" ] || { echo "no kernel at $KERNEL" >&2; exit 2; }
[ -f "$PUBKEY" ] || { echo "no public key at $PUBKEY -- run scripts/starx-update-pack.sh --init" >&2; exit 2; }
[ -x "$GEN" ] || { echo "no gen_init_cpio at $GEN" >&2; exit 2; }
[ "$(wc -c < "$PUBKEY")" -ge 64 ] || { echo "$PUBKEY is not a public key" >&2; exit 2; }

T="$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release"
D="$CARGO_TARGET_DIR/release"
if [ "$BUILD" = 1 ]; then
    say "Programs (static: init, splash, update; desktop: compositor, shell)"
    cd "$REPO"
    nice -n 19 cargo build --release --offline -j 2 --target x86_64-unknown-linux-musl -p starx-init -p starx-splash -p starx-update 2>&1 | grep -E "^error|Finished|could not" -A6 | head -30
    nice -n 19 cargo build --release --offline -j 2 -p starx-compositor -p starx-shell 2>&1 | grep -E "^error|Finished|could not" -A6 | head -30
fi
for b in starx-init starx-splash starx-update; do
    [ -x "$T/$b" ] || { echo "no $T/$b" >&2; exit 1; }
    file "$T/$b" | grep -q static || { echo "$b is not static" >&2; exit 1; }
done
for b in starx-compositor starx-shell; do [ -x "$D/$b" ] || { echo "no $D/$b" >&2; exit 1; }; done

say "Copying the base tree (the original is not touched)"
rm -rf "$OUT/rootfs"; mkdir -p "$OUT"
cp -a "$BASE" "$OUT/rootfs"
TREE="$OUT/rootfs"

say "Installing"
install -m755 "$D/starx-compositor" "$TREE/usr/bin/starx-compositor"
install -m755 "$D/starx-shell" "$TREE/usr/bin/starx-shell"
install -m755 "$T/starx-init" "$TREE/usr/bin/starx-init"
install -m755 "$T/starx-splash" "$TREE/usr/bin/starx-splash"
install -m755 "$T/starx-update" "$TREE/usr/bin/starx-update"
mkdir -p "$TREE/etc/starx"
install -m644 "$PUBKEY" "$TREE/etc/starx/update.pub"
# A systemd tree (a --base-tree made by iso/, the Full image) takes its desktop unit and the clock's zone unit from THIS repo.
# The base tree is copied as it is, so without these lines a fix to iso/starx.service never reaches an image made here: the
# STARX_ANIM=2.5 taken out of it on 2026-10-14 would have come straight back from the old tree. A Lite tree has no systemd
# (no /usr/lib/systemd/system, no starx.service) and gets neither.
SYSTEMD_TREE=0
if [ -d "$TREE/usr/lib/systemd/system" ] && [ -f "$TREE/etc/systemd/system/starx.service" ]; then
    SYSTEMD_TREE=1
    install -m644 "$REPO/iso/starx.service" "$TREE/etc/systemd/system/starx.service"
    install -m755 "$REPO/iso/starx-tz" "$TREE/usr/sbin/starx-tz"
    install -m644 "$REPO/iso/starx-tz.service" "$TREE/etc/systemd/system/starx-tz.service"
    mkdir -p "$TREE/etc/systemd/system/sysinit.target.wants"
    ln -sfn ../starx-tz.service "$TREE/etc/systemd/system/sysinit.target.wants/starx-tz.service"
    echo "  systemd tree: iso/starx.service, /usr/sbin/starx-tz and starx-tz.service (enabled in sysinit.target)"
    # The web proxy. Starx Full has no network card: the host carries its web traffic over the Orbit link, and starx-agent in
    # --proxy-only mode is the one end of that, with every control operation refused (crates/starx-agent, --proxy-only).
    AGENT_FULL="${STARX_AGENT_FULL:-/mnt/c/Users/Stormblazer/Documents/Projects/OrbitPC/guest/full/bin/starx-agent}"
    [ -f "$AGENT_FULL" ] || { echo "the Full proxy agent is missing: $AGENT_FULL (build crates/starx-agent for x86_64-unknown-linux-musl; it is a static binary)" >&2; exit 1; }
    mkdir -p "$TREE/usr/bin" "$TREE/etc/profile.d"
    install -m755 "$AGENT_FULL" "$TREE/usr/bin/starx-agent"
    install -m644 "$REPO/iso/starx-link.service" "$TREE/etc/systemd/system/starx-link.service"
    mkdir -p "$TREE/etc/systemd/system/multi-user.target.wants"
    ln -sfn /etc/systemd/system/starx-link.service "$TREE/etc/systemd/system/multi-user.target.wants/starx-link.service"
    install -m644 "$REPO/iso/starx-proxy.sh" "$TREE/etc/profile.d/starx-proxy.sh"
    mkdir -p "$TREE/opt/firefox/distribution"
    install -m644 "$REPO/iso/firefox-policies.json" "$TREE/opt/firefox/distribution/policies.json"
    echo "  web proxy: starx-agent --proxy-only (starx-link.service, enabled in multi-user.target), profile.d, Firefox proxy policy"
fi
{
    echo "built $(date -u '+%Y-%m-%d %H:%M UTC') by lite/build-update-image.sh"
    echo "base tree    $BASE"
    echo "kernel       $KERNEL"
    echo "repo         $(git -C "$REPO" rev-parse --short HEAD 2>/dev/null || echo '?') (+ uncommitted work)"
    for f in starx-compositor starx-shell starx-init starx-splash starx-update; do
        printf '%-18s sha256 %s\n' "$f" "$(sha256sum "$TREE/usr/bin/$f" | cut -c1-16)"
    done
    if [ "$SYSTEMD_TREE" = 1 ]; then
        printf '%-18s sha256 %s\n' starx.service "$(sha256sum "$TREE/etc/systemd/system/starx.service" | cut -c1-16)"
        printf '%-18s sha256 %s\n' starx-tz "$(sha256sum "$TREE/usr/sbin/starx-tz" | cut -c1-16)"
        printf '%-18s sha256 %s\n' starx-agent "$(sha256sum "$TREE/usr/bin/starx-agent" | cut -c1-16)"
    fi
    echo "update key   fingerprint $(python3 -c 'import hashlib,sys; print(hashlib.sha256(bytes.fromhex(open(sys.argv[1]).read().strip())).hexdigest()[:16])' "$PUBKEY")"
} > "$TREE/etc/starx/image-build"
chmod 644 "$TREE/etc/starx/image-build"

say "Initrd"
SPEC="$OUT/initrd.spec"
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
file /init $T/starx-init 0755 0 0
file /splash $T/starx-splash 0755 0 0
EOF
"$GEN" "$SPEC" | gzip -9 -n > "$OUT/initrd.img.new" && mv "$OUT/initrd.img.new" "$OUT/initrd.img"
cp "$KERNEL" "$OUT/vmlinuz.new" && mv "$OUT/vmlinuz.new" "$OUT/vmlinuz"
echo "initrd.img $(stat -c %s "$OUT/initrd.img") bytes, vmlinuz $(stat -c %s "$OUT/vmlinuz") bytes"

say "Squashfs (zstd level $LEVEL)"
# the same modes as lite/build-rootfs.sh gives the image: setuid helpers and the shadow group; every other file is root's
SHADOW_GID=$(awk -F: '$1=="shadow"{print $3}' "$TREE/etc/group")
PSEUDO="$OUT/pseudo.txt"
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
rm -f "$OUT/starx-lite.sqfs.new"
nice -n 19 unshare -r mksquashfs "$TREE" "$OUT/starx-lite.sqfs.new" -comp zstd -Xcompression-level "$LEVEL" -processors 2 -mem 768M \
    -b 256K -pf "$PSEUDO" -noappend -quiet -no-progress
mv "$OUT/starx-lite.sqfs.new" "$OUT/starx-lite.sqfs"

# check the modes on the artefact, not on the build log
LISTING=$(unsquashfs -lln "$OUT/starx-lite.sqfs" 2>/dev/null)
grep -E " squashfs-root/(usr/bin/sudo|usr/sbin/unix_chkpwd|etc/shadow|usr/bin/starx-(init|shell|update|splash)|etc/starx/update.pub)$" <<< "$LISTING" | sed 's/^/  /'
grep -q "^-rwxr-sr-x 0/${SHADOW_GID:-42} .* squashfs-root/usr/sbin/unix_chkpwd$" <<< "$LISTING" || { echo "unix_chkpwd is not setgid shadow in the image" >&2; exit 1; }
grep -q " squashfs-root/etc/starx/update.pub$" <<< "$LISTING" || { echo "the public key is not in the image" >&2; exit 1; }
if [ "$SYSTEMD_TREE" = 1 ]; then
    grep -q "^-rwxr-xr-x 0/0 .* squashfs-root/usr/sbin/starx-tz$" <<< "$LISTING" || { echo "starx-tz is not in the image as root's 755" >&2; exit 1; }
    grep -q " squashfs-root/etc/systemd/system/sysinit.target.wants/starx-tz.service -> ../starx-tz.service$" <<< "$LISTING" || { echo "starx-tz.service is not enabled in the image" >&2; exit 1; }
    unsquashfs -cat "$OUT/starx-lite.sqfs" etc/systemd/system/starx.service | cmp -s - "$REPO/iso/starx.service" || { echo "the image's starx.service is not iso/starx.service" >&2; exit 1; }
    grep -q "^-rwxr-xr-x 0/0 .* squashfs-root/usr/bin/starx-agent$" <<< "$LISTING" || { echo "starx-agent is not in the image as root's 755" >&2; exit 1; }
    grep -q " squashfs-root/etc/systemd/system/multi-user.target.wants/starx-link.service -> /etc/systemd/system/starx-link.service$" <<< "$LISTING" || { echo "starx-link.service is not enabled in the image" >&2; exit 1; }
    grep -q " squashfs-root/opt/firefox/distribution/policies.json$" <<< "$LISTING" || { echo "the Firefox proxy policy is not in the image" >&2; exit 1; }
    echo "  systemd tree checked: starx-tz 755, enabled; starx-agent 755; starx-link enabled; starx.service = iso/starx.service"
fi
NOTROOT=$(awk 'NR>3 && $2 !~ /^0\// {print}' <<< "$LISTING" | grep -vE "unix_chkpwd|etc/g?shadow$" | head -5 || true)
[ -z "$NOTROOT" ] || { echo "files not owned by root in the image:" >&2; echo "$NOTROOT" >&2; exit 1; }

cp "$TREE/etc/starx-lite/VERSION" "$OUT/VERSION" 2>/dev/null || true
cp "$TREE/etc/starx/image-build" "$OUT/build-info.txt"
( cd "$OUT" && sha256sum vmlinuz initrd.img starx-lite.sqfs > SHA256SUMS )
say "Done"
ls -l "$OUT/vmlinuz" "$OUT/initrd.img" "$OUT/starx-lite.sqfs" | awk '{print $5, $9}'
cat "$OUT/SHA256SUMS"
echo "folder: $OUT   (nothing published; copy it where it is wanted)"
