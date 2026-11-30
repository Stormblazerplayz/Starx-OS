#!/usr/bin/env bash
# Finish the root filesystem at build time, instead of on every boot.
#
# build-rootfs.sh unpacks packages without configuring them, because
# configuring needs a real root and the unpack deliberately does not have one.
# The unconfigured half was then handed to the running system: starx-firstboot
# ran `dpkg --configure -a` over ~110 packages at every single boot, because a
# live image keeps nothing, so /var/lib/starx-configured never survived to say
# it had already been done. It took minutes and it took them from the desktop,
# which was coming up on the other of the two CPUs at the time.
#
# The same work, done here, is done once and costs the boot nothing. It also
# fixes something else: polkitd's configure step is what registers polkit, and
# with it never having run, nothing on the image could authorise a privileged
# request -- which is why `systemctl poweroff` needed sudo to work at all.
#
# Needs root, and says so rather than half-doing it. build-rootfs.sh finds the
# best privilege it can and skips this step with a warning if there is none;
# starx-firstboot is still shipped and still runs in that case.
set -euo pipefail

TREE="${1:?usage: finish-rootfs.sh <rootfs>}"
[ -d "$TREE/usr/bin" ] || { echo "no rootfs at $TREE" >&2; exit 1; }
[ "$(id -u)" -eq 0 ] || { echo "finish-rootfs.sh needs root" >&2; exit 1; }

say() { printf '\n\033[1;36m>> %s\033[0m\n' "$*"; }

# --- a chroot to work in ---------------------------------------------------
#
# /dev is built here rather than bind-mounted from the host. A bind of the
# real /dev into a tree that later gets deleted is one failed unmount away
# from a very bad afternoon, and nothing in a maintainer script needs more
# than these five nodes and a pts.
# An array, not a space-separated string. This list is the argument to a
# recursive umount running as root, and word-splitting it would mean a $TREE
# with a space in it -- an ordinary thing for a home directory to have -- being
# unmounted as two paths that are not the ones that were mounted.
#
# Deepest first, which is why each new mount is prepended.
mounted=()
unmount_all() {
    for m in "${mounted[@]}"; do
        umount -R "$m" 2>/dev/null || umount -Rl "$m" 2>/dev/null || true
    done
    mounted=()
}
cleanup() {
    unmount_all
    rm -f "$TREE/usr/sbin/policy-rc.d"
}
# INT and TERM as well as EXIT. Interrupted between the mounts and the trap
# firing, this would leave a procfs and a tmpfs inside a tree that
# build-rootfs.sh deletes with `rm -rf` the next time it runs.
trap cleanup EXIT INT TERM

mount -t proc proc "$TREE/proc";        mounted=("$TREE/proc" "${mounted[@]}")
mount -t tmpfs tmpfs "$TREE/dev";       mounted=("$TREE/dev" "${mounted[@]}")
mkdir -p "$TREE/dev/pts" "$TREE/dev/shm"
mount -t devpts devpts "$TREE/dev/pts"; mounted=("$TREE/dev/pts" "${mounted[@]}")
mknod -m 666 "$TREE/dev/null"    c 1 3
mknod -m 666 "$TREE/dev/zero"    c 1 5
mknod -m 666 "$TREE/dev/random"  c 1 8
mknod -m 666 "$TREE/dev/urandom" c 1 9
mknod -m 666 "$TREE/dev/tty"     c 5 0

# The documented "do not start services" answer. Maintainer scripts run here
# would otherwise try to talk to a systemd that is not running.
printf '#!/bin/sh\nexit 101\n' > "$TREE/usr/sbin/policy-rc.d"
chmod 755 "$TREE/usr/sbin/policy-rc.d"

export DEBIAN_FRONTEND=noninteractive LC_ALL=C

say "Configuring packages"
chroot "$TREE" /usr/bin/dpkg --configure -a --force-all

# Anything left half-configured means the image ships a package that does not
# work, and the old first-boot path would not have fixed it either -- it ran
# the same command. Better to fail the build than to find out in a VM.
LEFT=$(chroot "$TREE" /usr/bin/dpkg-query -f '${Package} ${Status}\n' -W 2>/dev/null \
       | grep -c "not-installed\|half-configured\|unpacked" || true)
[ "$LEFT" -eq 0 ] || { echo "$LEFT package(s) still not configured" >&2; exit 1; }
echo "  all packages configured"

# --- the caches every boot was rebuilding ----------------------------------
#
# Each of these is a service in sysinit.target guarded by
# ConditionNeedsUpdate=/etc, which is true whenever /usr is newer than
# /etc/.updated. On this image it was always true, so all of them ran at every
# boot -- ldconfig alone for 2.6 seconds, in front of the desktop.
say "Building the caches"
chroot "$TREE" /sbin/ldconfig
echo "  ld.so.cache"
chroot "$TREE" /usr/bin/systemd-hwdb update
echo "  udev hwdb"
chroot "$TREE" /usr/bin/journalctl --update-catalog
echo "  journal catalog"
# Not one of the guarded services, but the same shape of problem: with no
# cache, every toolkit that draws text scans the font directories itself, and
# the desktop pays for it while a person is watching an empty screen.
chroot "$TREE" /usr/bin/fc-cache -s -f >/dev/null 2>&1 || true
echo "  fontconfig"

# --- the desktop account ---------------------------------------------------
#
# Made here rather than by starx-user.service on every boot. useradd, seven
# usermods and a passwd is most of a third of a second of process spawning on
# the critical path, to arrive at a state that is identical every time.
say "Creating the desktop account"
if ! chroot "$TREE" /usr/bin/id -u starx >/dev/null 2>&1; then
    chroot "$TREE" /usr/sbin/useradd --create-home --shell /bin/bash --uid 1000 starx \
        || chroot "$TREE" /usr/sbin/useradd --create-home --shell /bin/bash starx
    # No password. The image logs straight in, the way it always has.
    chroot "$TREE" /usr/bin/passwd -d starx >/dev/null
fi
for g in video input render audio dialout plugdev sudo; do
    chroot "$TREE" /usr/bin/getent group "$g" >/dev/null 2>&1 \
        && chroot "$TREE" /usr/sbin/usermod -aG "$g" starx || true
done
# Templates included: pcmanfm names it in a warning on every start, and
# without it File > Create New has nothing in it.
for d in Desktop Documents Downloads Music Pictures Videos Templates; do
    mkdir -p "$TREE/home/starx/$d"
done
mkdir -p "$TREE/etc/sudoers.d"
printf 'starx ALL=(ALL) NOPASSWD: ALL\n' > "$TREE/etc/sudoers.d/starx"
chmod 440 "$TREE/etc/sudoers.d/starx"
echo "  starx, uid $(chroot "$TREE" /usr/bin/id -u starx)"

# The one thing that cannot be baked: mksquashfs is given -all-root, which
# stamps every file in the image as root's, so this home directory arrives on
# the booted system owned by root. tmpfiles puts that right during sysinit,
# in parallel with everything else, rather than in a unit of its own.
cat > "$TREE/etc/tmpfiles.d/starx-home.conf" <<'EOF'
# The desktop account's home. Owned by root in the image because the squashfs
# is built -all-root; this is what hands it back.
d /home/starx 0755 starx starx - -
Z /home/starx -    starx starx - -
EOF

# Says the work is done, so the shipped starx-firstboot.service condition is
# false and it never runs.
touch "$TREE/var/lib/starx-configured"

# --- hand the tree back ----------------------------------------------------
#
# Everything above ran as root, so the files it touched belong to root now, and
# some of them -- /etc/shadow, /etc/sudoers.d, the private key directories --
# are readable only by their owner. The rest of the build is not root, and
# mksquashfs cannot put a file in the image that it cannot open. That failure
# is silent: the file is simply missing from the ISO.
#
# Nothing is lost by giving ownership back, because mksquashfs is given
# -all-root and stamps every file in the image as root's regardless.
say "Handing the tree back to the build"

# Before anything walks the tree, not after. /proc is a live procfs and /dev a
# tmpfs; a recursive find over them races processes that exit while it reads
# them, and the first version of this went down to `set -e` on exactly that --
# leaving the chown below unrun and the image quietly missing 500 files.
unmount_all
rm -f "$TREE/usr/sbin/policy-rc.d"

OWNER=$(stat -c '%u:%g' "$(dirname "$TREE")")

# chown clears the setuid and setgid bits, on the reasoning that a file
# changing hands should not carry its old owner's privileges. Correct in
# general; here it would quietly turn sudo into a program that only fails.
SUID=$(find "$TREE" -type f -perm /6000 -printf '%m %p\n' || true)
chown -R "$OWNER" "$TREE"
printf '%s\n' "$SUID" | while read -r mode path; do
    [ -n "$path" ] && chmod "$mode" "$path"
done
echo "  $OWNER, $(printf '%s\n' "$SUID" | grep -c . || true) setuid file(s) restored"

say "Root filesystem finished"
