#!/usr/bin/env bash
# Assemble the bootable Starx ISO from a built rootfs.
#
#   rootfs.tar  ->  add Starx  ->  squashfs  ->  ISO + initramfs + GRUB
#
# Expects build-rootfs.sh to have run. Needs no root: the tar is unpacked and
# repacked under a user namespace so ownership inside the image is still
# root-owned without this process ever being root.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
case "$ROOT" in
    /mnt/*) WORK="$HOME/.cache/starx" ;;
    *)      WORK="$ROOT" ;;
esac
OUT="$WORK/iso"
BUILD="$OUT/build"
PREFIX="$HOME/.local/prefix"
TARGET="${CARGO_TARGET_DIR:-$WORK/target}/release"

export PATH="$PREFIX/usr/bin:$PREFIX/usr/sbin:$PATH"
export LD_LIBRARY_PATH="$PREFIX/usr/lib/x86_64-linux-gnu${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

say() { printf '\n\033[1;36m>> %s\033[0m\n' "$*"; }

[ -f "$OUT/rootfs.tar" ] || { echo "no rootfs.tar — run build-rootfs.sh first" >&2; exit 1; }
for b in starx-init starx-compositor starx-shell; do
    [ -x "$TARGET/$b" ] || { echo "missing $TARGET/$b — run cargo build --release" >&2; exit 1; }
done

rm -rf "$BUILD"
mkdir -p "$BUILD/iso/live" "$BUILD/iso/boot/grub" "$BUILD/initramfs"

# ---------------------------------------------------------------- root filesystem
say "Unpacking the root filesystem"
mkdir -p "$BUILD/rootfs"
# Ownership only makes sense inside a namespace where we are root.
unshare --user --map-root-user tar -xf "$OUT/rootfs.tar" -C "$BUILD/rootfs"

say "Installing Starx into it"
install -Dm755 "$TARGET/starx-compositor" "$BUILD/rootfs/usr/bin/starx-compositor"
install -Dm755 "$TARGET/starx-shell"      "$BUILD/rootfs/usr/bin/starx-shell"
install -Dm755 "$TARGET/starx-init"       "$BUILD/rootfs/usr/bin/starx-init"

# Start Starx on tty1 once the system is up. A unit rather than a login shell,
# because the compositor needs a seat and DRM master, which logind arranges.
# Shipped but NOT enabled: the compositor needs its DRM/KMS backend before it
# can drive a VM display. Enable later with: systemctl enable starx
install -Dm644 "$ROOT/iso/starx.service" "$BUILD/rootfs/etc/systemd/system/starx.service"
mkdir -p "$BUILD/rootfs/etc/systemd/system/multi-user.target.wants"

# A live system with no password prompt: there is no account to guess at, and
# the image is read-only anyway.
mkdir -p "$BUILD/rootfs/etc/systemd/system/getty@tty1.service.d"
cat > "$BUILD/rootfs/etc/systemd/system/getty@tty1.service.d/autologin.conf" <<'EOF'
[Service]
ExecStart=
ExecStart=-/sbin/agetty --autologin root --noclear %I $TERM
EOF

# chrootless bootstrapping unpacks packages but cannot always run their
# configure step, since that wants a real root. Finish it on the first boot,
# where one exists.
cat > "$BUILD/rootfs/etc/systemd/system/starx-firstboot.service" <<EOF
[Unit]
Description=Finish package configuration on first boot
DefaultDependencies=no
After=local-fs.target
Before=multi-user.target
ConditionPathExists=!/var/lib/starx-configured

[Service]
Type=oneshot
ExecStart=/usr/bin/dpkg --configure -a --force-all
ExecStart=/bin/touch /var/lib/starx-configured
RemainAfterExit=yes

[Install]
WantedBy=multi-user.target
EOF
ln -sf ../starx-firstboot.service     "$BUILD/rootfs/etc/systemd/system/multi-user.target.wants/starx-firstboot.service"

cat > "$BUILD/rootfs/etc/motd" <<EOF

  Starx - live system

  A real Ubuntu base, so real package management works:

      apt update && apt install <anything>

  Installs land in RAM and do not survive a reboot, which is the
  normal bargain for a live image.

EOF

echo 'starx' > "$BUILD/rootfs/etc/hostname"
cat > "$BUILD/rootfs/etc/os-release" <<'EOF'
NAME="Starx"
PRETTY_NAME="Starx"
ID=starx
ID_LIKE=ubuntu debian
VERSION="0.1"
HOME_URL="https://github.com/"
EOF

# apt needs a working sources list to install anything at runtime, which is the
# whole point of shipping a real package manager.
mkdir -p "$BUILD/rootfs/etc/apt"
cat > "$BUILD/rootfs/etc/apt/sources.list" <<'EOF'
deb http://archive.ubuntu.com/ubuntu noble main universe multiverse restricted
deb http://archive.ubuntu.com/ubuntu noble-updates main universe multiverse restricted
deb http://security.ubuntu.com/ubuntu noble-security main universe multiverse restricted
EOF

# DHCP on whatever NIC the VM provides, so networking is up without configuration.
mkdir -p "$BUILD/rootfs/etc/systemd/network"
cat > "$BUILD/rootfs/etc/systemd/network/10-any.network" <<'EOF'
[Match]
Name=en* eth*

[Network]
DHCP=yes
EOF
mkdir -p "$BUILD/rootfs/etc/systemd/system/multi-user.target.wants"
ln -sf /lib/systemd/system/systemd-networkd.service \
    "$BUILD/rootfs/etc/systemd/system/multi-user.target.wants/systemd-networkd.service"
ln -sf /lib/systemd/system/systemd-resolved.service \
    "$BUILD/rootfs/etc/systemd/system/multi-user.target.wants/systemd-resolved.service"

# ---------------------------------------------------------------- kernel
say "Extracting the kernel"
KERNEL=$(ls "$BUILD/rootfs"/boot/vmlinuz-* 2>/dev/null | head -1)
[ -n "$KERNEL" ] || { echo "no kernel in the rootfs" >&2; exit 1; }
KVER=$(basename "$KERNEL" | sed 's/^vmlinuz-//')
cp "$KERNEL" "$BUILD/iso/boot/vmlinuz"
echo "  kernel $KVER"

# ---------------------------------------------------------------- initramfs
say "Building the initramfs"
INIT="$BUILD/initramfs"
mkdir -p "$INIT"/{bin,sbin,proc,sys,dev,run,mnt,lib/modules}

cp "$BUILD/rootfs/bin/busybox" "$INIT/bin/busybox" 2>/dev/null \
    || cp /bin/busybox "$INIT/bin/busybox"
chmod 755 "$INIT/bin/busybox"
( cd "$INIT/bin" && for a in sh mount umount mkdir sleep seq modprobe switch_root echo cat ls; do
    ln -sf busybox "$a"
  done )

install -Dm755 "$ROOT/iso/initramfs-init.sh" "$INIT/init"

# Only the modules needed to reach the real root. Shipping all of them would
# multiply the initramfs size for no benefit.
MODDIR="$BUILD/rootfs/lib/modules/$KVER"
if [ -d "$MODDIR" ]; then
    mkdir -p "$INIT/lib/modules/$KVER"
    for m in squashfs overlay loop isofs cdrom sr_mod virtio_blk virtio_pci \
             virtio_scsi sd_mod ahci libata cdrom/sr_mod; do
        find "$MODDIR" -name "${m##*/}.ko*" 2>/dev/null | while read -r f; do
            install -Dm644 "$f" "$INIT/lib/modules/$KVER/$(basename "$f")"
        done
    done
    cp "$MODDIR/modules.builtin" "$INIT/lib/modules/$KVER/" 2>/dev/null || true
    ( cd "$INIT/lib/modules/$KVER" && depmod -b "$INIT" "$KVER" 2>/dev/null || true )
fi

( cd "$INIT" && find . -print0 | cpio --null -o --format=newc --quiet | gzip -9 ) \
    > "$BUILD/iso/boot/initrd.img"
echo "  initramfs $(du -h "$BUILD/iso/boot/initrd.img" | cut -f1)"

# ---------------------------------------------------------------- squashfs
say "Compressing the root filesystem"
mksquashfs "$BUILD/rootfs" "$BUILD/iso/live/filesystem.squashfs" \
    -comp xz -b 1M -noappend -quiet -e boot/vmlinuz-\* 2>/dev/null \
    || mksquashfs "$BUILD/rootfs" "$BUILD/iso/live/filesystem.squashfs" \
        -comp gzip -noappend -quiet
echo "  squashfs $(du -h "$BUILD/iso/live/filesystem.squashfs" | cut -f1)"

# ---------------------------------------------------------------- bootloader
say "Writing the bootloader"
cat > "$BUILD/iso/boot/grub/grub.cfg" <<'EOF'
set default=0
set timeout=3

insmod all_video
insmod gfxterm
terminal_output gfxterm

menuentry "Starx" {
    linux /boot/vmlinuz quiet loglevel=3
    initrd /boot/initrd.img
}

menuentry "Starx (verbose)" {
    linux /boot/vmlinuz
    initrd /boot/initrd.img
}
EOF

# grub-mkrescue emits a hybrid image: bootable as a CD and from USB, on both
# BIOS and UEFI. One artifact, every way a VM might start it.
grub-mkrescue -o "$OUT/starx.iso" "$BUILD/iso" \
    -- -volid STARX 2>/dev/null \
    || grub-mkrescue -o "$OUT/starx.iso" "$BUILD/iso" 2>&1 | tail -3

say "Built $OUT/starx.iso ($(du -h "$OUT/starx.iso" | cut -f1))"
echo "Boot it:  qemu-system-x86_64 -m 4G -cdrom $OUT/starx.iso"
