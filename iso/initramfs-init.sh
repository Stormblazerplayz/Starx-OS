#!/bin/busybox sh
# Starx live init — the first program the kernel runs from the ISO.
#
# Its whole job is to find the real root filesystem and hand over to it:
#
#   1. mount the kernel's pseudo-filesystems
#   2. find the ISO by its label (the boot device is not knowable in advance)
#   3. mount the squashfs inside it, read-only
#   4. stack a tmpfs over it with overlayfs, so the system is writable
#   5. switch_root into the result
#
# Step 4 is what makes `apt install` work on a live ISO: writes land in RAM
# rather than failing against a read-only image. They do not survive a reboot,
# which is the normal bargain for a live system.

BB=/bin/busybox
export PATH=/bin:/sbin:/usr/bin:/usr/sbin

$BB mkdir -p /proc /sys /dev /run /mnt/iso /mnt/squash /mnt/rw /mnt/root
$BB mount -t proc proc /proc
$BB mount -t sysfs sysfs /sys
$BB mount -t devtmpfs devtmpfs /dev
$BB mount -t tmpfs tmpfs /run

fail() {
    echo ""
    echo "[starx-live] $1"
    echo "[starx-live] dropping to a shell; the system did not boot."
    exec $BB sh
}

# Load what the search itself needs. squashfs, loop, sr_mod and the virtio
# drivers are built into the kernel; isofs and overlay are not, and without
# isofs the iso9660 mount below silently fails on every device.
KVER=$($BB uname -r)
for m in isofs overlay; do
    [ -f "/lib/modules/$KVER/$m.ko" ] && $BB insmod "/lib/modules/$KVER/$m.ko" 2>/dev/null
done

echo "[starx-live] looking for the Starx medium"

# Device nodes appear asynchronously. Poll rather than sleeping a fixed time:
# a slow virtual CD-ROM should not be a boot failure, and a fast one should not
# cost a fixed delay.
FOUND=""
for _ in $(seq 1 60); do
    for dev in /dev/sr* /dev/vd* /dev/sd* /dev/nvme*; do
        [ -b "$dev" ] || continue
        if $BB mount -t iso9660 -o ro "$dev" /mnt/iso 2>/dev/null; then
            if [ -f /mnt/iso/live/filesystem.squashfs ]; then
                FOUND="$dev"
                break
            fi
            $BB umount /mnt/iso 2>/dev/null
        fi
    done
    [ -n "$FOUND" ] && break
    $BB sleep 0.25
done

[ -n "$FOUND" ] || fail "no medium containing /live/filesystem.squashfs"
echo "[starx-live] booting from $FOUND"

$BB mount -t squashfs -o ro,loop /mnt/iso/live/filesystem.squashfs /mnt/squash \
    || fail "could not mount the squashfs"

# The writable layer. Sized to most of RAM: it holds anything installed or
# changed while running.
$BB mount -t tmpfs -o size=75% tmpfs /mnt/rw
$BB mkdir -p /mnt/rw/upper /mnt/rw/work

$BB mount -t overlay overlay \
    -o lowerdir=/mnt/squash,upperdir=/mnt/rw/upper,workdir=/mnt/rw/work \
    /mnt/root \
    || fail "could not stack the writable layer"

# Carry the mounts across so the running system does not have to redo them.
$BB mkdir -p /mnt/root/run /mnt/root/proc /mnt/root/sys /mnt/root/dev
$BB mount --move /run /mnt/root/run 2>/dev/null
$BB mount --move /dev /mnt/root/dev 2>/dev/null
$BB mount --move /sys /mnt/root/sys 2>/dev/null
$BB mount --move /proc /mnt/root/proc 2>/dev/null

echo "[starx-live] handing over to Starx"
exec $BB switch_root /mnt/root /sbin/init
