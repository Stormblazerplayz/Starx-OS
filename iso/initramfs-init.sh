#!/bin/busybox sh
# Starx init — the first program the kernel runs, from the ISO or from a disk.
#
# Its whole job is to find the real root filesystem and hand over to it. There
# are two ways that goes:
#
#   installed  the kernel command line names a root; mount it and switch
#   live       no root was named, so find the disc, mount the squashfs inside
#              it read-only, and stack a tmpfs over it with overlayfs
#
# The overlay is what makes `apt install` work on a live ISO: writes land in
# RAM rather than failing against a read-only image. They do not survive a
# reboot, which is the normal bargain for a live system — and the reason
# starx-install exists.

BB=/bin/busybox
export PATH=/bin:/sbin:/usr/bin:/usr/sbin

$BB mkdir -p /proc /sys /dev /run /mnt/iso /mnt/squash /mnt/rw /mnt/root
$BB mount -t proc proc /proc
$BB mount -t sysfs sysfs /sys
$BB mount -t devtmpfs devtmpfs /dev
$BB mount -t tmpfs tmpfs /run

fail() {
    echo ""
    echo "[starx-init] $1"
    echo "[starx-init] dropping to a shell; the system did not boot."
    exec $BB sh
}

# Load what the search itself needs. squashfs, loop, sr_mod, ext4 and the
# virtio drivers are built into the kernel; isofs and overlay are not, and
# without isofs the iso9660 mount below silently fails on every device.
KVER=$($BB uname -r)

# Two groups, and which group a module is in is a statement about how likely
# this boot is to need it.
#
# CORE is what any boot goes through. isofs and overlay are the live path
# itself; ahci is what a SATA controller needs, and VirtualBox attaches one by
# default, so without it the disks behind it are simply not there.
#
# EXTRA is USB and SD. These used to be loaded here too -- sixteen insmods and
# then a flat one-second sleep waiting for enumeration, on every boot,
# including every boot from a CD that never touches a USB port. They are now
# loaded only when a first pass over the core devices has come up empty, which
# is precisely the situation a USB stick boots in. That case pays what it
# always paid; every other case stops paying it.
#
# Order still matters inside each group: busybox insmod resolves nothing for
# itself, so a module whose dependencies are not in yet simply fails.
CORE="isofs overlay libahci ahci"
EXTRA="usb-common usbcore xhci-hcd xhci-pci ehci-hcd ehci-pci uhci-hcd
       ohci-hcd ohci-pci usb-storage uas
       mmc_core mmc_block sdhci sdhci-pci sdhci-acpi"

load() {
    for m in $1; do
        [ -f "/lib/modules/$KVER/$m.ko" ] && $BB insmod "/lib/modules/$KVER/$m.ko" 2>/dev/null
    done
}
load "$CORE"

# Called once, from inside the search loops, when the devices that need no
# help have not answered.
EXTRA_IN=""
late_hardware() {
    [ -n "$EXTRA_IN" ] && return
    EXTRA_IN=yes
    echo "[starx-init] no medium yet -- bringing up USB and SD"
    load "$EXTRA"
    # A controller that has only just been given a driver has not enumerated
    # anything yet, and the loop around this would otherwise spin through its
    # remaining tries in well under the time that takes.
    $BB sleep 1
}

# Every disk-like device, in the order worth trying.
disks() {
    echo /dev/vd* /dev/sd* /dev/nvme* /dev/mmcblk* /dev/sr*
}

# The UUID of an ext filesystem, read straight out of its superblock.
#
# There is nothing here to ask: this busybox has no blkid applet, and udev —
# which is what makes /dev/disk/by-uuid exist — does not run until long after
# this script has finished. The superblock starts 1024 bytes into the device
# and holds its UUID at offset 104, as sixteen raw bytes, which are the same
# sixteen bytes the dashed form spells out.
fsuuid() {
    $BB dd if="$1" bs=1 skip=1128 count=16 2>/dev/null | $BB od -An -tx1 | $BB tr -d " \n"
}

# Is this an ext filesystem at all?
#
# Asked before the label below is believed. Sixteen bytes read off an
# arbitrary device are sixteen bytes of something, and they could spell the
# label being looked for by chance -- on a disk nobody meant to hand over.
# s_magic is 0xEF53, little-endian, at 0x38 into the superblock.
is_ext() {
    [ "$($BB dd if="$1" bs=1 skip=1080 count=2 2>/dev/null \
        | $BB od -An -tx1 | $BB tr -d " \n")" = "53ef" ]
}

# The volume label of an ext filesystem, for the same reason fsuuid exists:
# no blkid applet here, and no udev to make /dev/disk/by-label. s_volume_name
# is sixteen NUL-padded bytes at 0x78 into the superblock.
fslabel() {
    $BB dd if="$1" bs=1 skip=1144 count=16 2>/dev/null | $BB tr -d "\000"
}

# An installed system names its root on the kernel command line. A live disc
# does not, and that is the entire difference between the two paths.
ROOTSPEC=""
for arg in $($BB cat /proc/cmdline); do
    case "$arg" in
        root=*) ROOTSPEC="${arg#root=}" ;;
    esac
done

if [ -n "$ROOTSPEC" ]; then
    echo "[starx-init] booting the installed system ($ROOTSPEC)"

    DEV=""
    case "$ROOTSPEC" in
        UUID=*)
            WANT=$(echo "${ROOTSPEC#UUID=}" | $BB tr -d - | $BB tr A-Z a-z)
            # Device nodes appear asynchronously, so poll rather than sleeping
            # a fixed time: a slow disk should not be a boot failure, and a
            # fast one should not cost a fixed delay.
            for n in $(seq 1 60); do
                for dev in $(disks); do
                    [ -b "$dev" ] || continue
                    if [ "$(fsuuid "$dev")" = "$WANT" ]; then
                        DEV="$dev"
                        break
                    fi
                done
                [ -n "$DEV" ] && break
                [ "$n" -ge 4 ] && late_hardware
                $BB sleep 0.25
            done
            ;;
        *)
            for n in $(seq 1 60); do
                [ -b "$ROOTSPEC" ] && { DEV="$ROOTSPEC"; break; }
                [ "$n" -ge 4 ] && late_hardware
                $BB sleep 0.25
            done
            ;;
    esac

    [ -n "$DEV" ] || fail "no filesystem matching $ROOTSPEC"
    echo "[starx-init] root is $DEV"
    $BB mount -o rw "$DEV" /mnt/root || fail "could not mount $DEV"
else
    echo "[starx-init] looking for the Starx medium"

    FOUND=""
    for n in $(seq 1 60); do
        for dev in $(disks); do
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
        [ "$n" -ge 4 ] && late_hardware
        $BB sleep 0.25
    done

    [ -n "$FOUND" ] || fail "no medium containing /live/filesystem.squashfs"
    echo "[starx-init] booting from $FOUND"

    # Leave a note of which device this was. /run is carried across the
    # switch_root below, so the installed system can read it -- and the
    # installer uses it to refuse to erase the stick it is running from.
    echo "$FOUND" > /run/starx-medium

    $BB mount -t squashfs -o ro,loop /mnt/iso/live/filesystem.squashfs /mnt/squash \
        || fail "could not mount the squashfs"

    # The writable layer.
    #
    # In RAM by default, which is the live-image bargain: everything works
    # and nothing survives. But a live image with nowhere to write is one you
    # cannot keep anything on, so if the medium has somewhere, it is used
    # instead -- any ext filesystem labelled starx-rw, which is usually a
    # second partition on the stick this booted from:
    #
    #     mkfs.ext4 -L starx-rw /dev/sdX2
    #
    # By label rather than by device, because a stick is whatever the kernel
    # happened to enumerate it as and that changes with what else is plugged
    # in. Nothing is created here: making a filesystem on a disk nobody asked
    # about is not a decision a boot script gets to take.
    PERSIST=""
    for dev in $(disks); do
        [ -b "$dev" ] || continue
        is_ext "$dev" || continue
        [ "$(fslabel "$dev")" = "starx-rw" ] || continue
        PERSIST="$dev"
        break
    done

    if [ -n "$PERSIST" ] && $BB mount -o rw "$PERSIST" /mnt/rw 2>/dev/null; then
        echo "[starx-init] keeping changes on $PERSIST"
        echo "$PERSIST" > /run/starx-persist
    else
        if [ -n "$PERSIST" ]; then
            echo "[starx-init] $PERSIST will not mount; keeping changes in memory"
            PERSIST=""
        fi
        # Sized to most of RAM: it holds anything installed or changed while
        # running.
        $BB mount -t tmpfs -o size=75% tmpfs /mnt/rw
    fi
    $BB mkdir -p /mnt/rw/upper /mnt/rw/work

    if ! $BB mount -t overlay overlay \
        -o lowerdir=/mnt/squash,upperdir=/mnt/rw/upper,workdir=/mnt/rw/work \
        /mnt/root 2>/dev/null
    then
        # A persistent layer overlayfs will not take is a reason to boot
        # without it, not a reason not to boot. Somebody else's ext4, an
        # unclean one, or one on a filesystem without the xattr support
        # overlayfs wants, all land here.
        [ -n "$PERSIST" ] || fail "could not stack the writable layer"
        echo "[starx-init] $PERSIST is not usable as an upper layer; using memory"
        $BB rm -f /run/starx-persist
        $BB umount /mnt/rw 2>/dev/null
        $BB mount -t tmpfs -o size=75% tmpfs /mnt/rw
        $BB mkdir -p /mnt/rw/upper /mnt/rw/work
        $BB mount -t overlay overlay \
            -o lowerdir=/mnt/squash,upperdir=/mnt/rw/upper,workdir=/mnt/rw/work \
            /mnt/root \
            || fail "could not stack the writable layer"
    fi
fi

# Carry the mounts across so the running system does not have to redo them.
$BB mkdir -p /mnt/root/run /mnt/root/proc /mnt/root/sys /mnt/root/dev
$BB mount --move /run /mnt/root/run 2>/dev/null
$BB mount --move /dev /mnt/root/dev 2>/dev/null
$BB mount --move /sys /mnt/root/sys 2>/dev/null
$BB mount --move /proc /mnt/root/proc 2>/dev/null

echo "[starx-init] handing over to Starx"
exec $BB switch_root /mnt/root /sbin/init
