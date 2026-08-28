#!/usr/bin/env bash
# Assemble the bootable Starx ISO.
#
#   rootfs/  ->  add Starx + config  ->  squashfs  ->  ISO + initramfs + GRUB
#
# Expects build-rootfs.sh to have run. Needs no root: mksquashfs -all-root
# stamps root ownership into the image, so nothing here has to own a file it
# cannot.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
case "$ROOT" in
    /mnt/*) WORK="$HOME/.cache/starx" ;;
    *)      WORK="$ROOT" ;;
esac
OUT="$WORK/iso"
TREE="$OUT/rootfs"
BUILD="$OUT/build"
PREFIX="$HOME/.local/prefix"
TARGET="${CARGO_TARGET_DIR:-$WORK/target}/release"

# Tools unpacked with dpkg-deb -x rather than installed; see the README.
export PATH="$PREFIX/usr/bin:$PREFIX/usr/sbin:$PATH"
export LD_LIBRARY_PATH="$PREFIX/usr/lib/x86_64-linux-gnu${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

say() { printf '\n\033[1;36m>> %s\033[0m\n' "$*"; }

[ -d "$TREE/usr/bin" ] || { echo "no rootfs — run build-rootfs.sh first" >&2; exit 1; }

rm -rf "$BUILD"
mkdir -p "$BUILD/iso/live" "$BUILD/iso/boot/grub" "$BUILD/initramfs"

KERNEL=$(ls "$TREE"/boot/vmlinuz-* 2>/dev/null | head -1)
[ -n "$KERNEL" ] || { echo "no kernel in the rootfs" >&2; exit 1; }
KVER=$(basename "$KERNEL" | sed 's/^vmlinuz-//')

# -------------------------------------------------------------------- Starx
say "Installing Starx"
for b in starx-compositor starx-shell starx-init starx-browser; do
    if [ -x "$TARGET/$b" ]; then
        install -Dm755 "$TARGET/$b" "$TREE/usr/bin/$b"
        echo "  $b"
    else
        echo "  (skipping $b — not built)"
    fi
done

# Shipped but NOT enabled: the compositor needs its DRM/KMS backend before it
# can drive a VM's display. A unit that fails at every boot is worse than one
# that is honestly absent. Enable later with: systemctl enable starx
install -Dm644 "$ROOT/iso/starx.service" "$TREE/etc/systemd/system/starx.service"

# ------------------------------------------------------------------- system
say "Configuring the system"

echo 'starx' > "$TREE/etc/hostname"
cat > "$TREE/etc/hosts" <<'EOF'
127.0.0.1   localhost starx
::1         localhost ip6-localhost ip6-loopback
EOF

cat > "$TREE/etc/os-release" <<'EOF'
NAME="Starx"
PRETTY_NAME="Starx 0.1"
ID=starx
ID_LIKE=ubuntu debian
VERSION="0.1"
VERSION_ID="0.1"
EOF

# Autologin. A live image has no account worth protecting, and a password
# prompt with no documented password is just a wall. Both the virtual console
# and the serial line, so the image is equally usable in a VM window and over
# `qemu -serial`.
for g in getty@tty1 serial-getty@ttyS0; do
    mkdir -p "$TREE/etc/systemd/system/$g.service.d"
    cat > "$TREE/etc/systemd/system/$g.service.d/autologin.conf" <<'EOF'
[Service]
ExecStart=
ExecStart=-/sbin/agetty --autologin root --noclear %I $TERM
EOF
done

# Root with no password, matching the autologin.
sed -i 's|^root:[^:]*:|root::|' "$TREE/etc/shadow" 2>/dev/null || true

# Packages were unpacked but not configured — that needs a real root, which the
# rootless build did not have. Finish it on the first boot, where one exists.
cat > "$TREE/usr/sbin/starx-firstboot" <<'EOF'
#!/bin/sh
exec >>/var/log/starx-firstboot.log 2>&1
set -x

# Maintainer scripts must not try to start services while the system is still
# coming up; 101 is the documented "do not run" answer.
printf '#!/bin/sh\nexit 101\n' > /usr/sbin/policy-rc.d
chmod 755 /usr/sbin/policy-rc.d

dpkg --configure -a --force-all

rm -f /usr/sbin/policy-rc.d
touch /var/lib/starx-configured

# Nothing was allowed to start while packages were being configured, and some
# of these could not have started before it anyway — systemd-resolved runs as a
# user its own postinst creates. Bring them up now that they are complete.
systemctl --no-block restart systemd-networkd systemd-resolved || true
EOF
chmod 755 "$TREE/usr/sbin/starx-firstboot"

# Deliberately NOT ordered before the login prompt. Configuring ~110 packages
# takes minutes, and the earlier version of this ran Before=sysinit.target with
# `quiet` on the kernel command line: the boot simply stopped, with nothing on
# screen to say why. It now runs alongside the console rather than in front of
# it, and logs where it can be read.
cat > "$TREE/etc/systemd/system/starx-firstboot.service" <<'EOF'
[Unit]
Description=Finish package configuration on first boot
After=local-fs.target systemd-tmpfiles-setup.service
ConditionPathExists=!/var/lib/starx-configured

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/sbin/starx-firstboot

[Install]
WantedBy=multi-user.target
EOF

# DHCP on whatever NIC the VM provides, so networking is up without setup —
# without which apt cannot reach the archive.
mkdir -p "$TREE/etc/systemd/network"
cat > "$TREE/etc/systemd/network/10-any.network" <<'EOF'
[Match]
Name=en* eth*

[Network]
DHCP=yes
EOF

# Nothing here was enabled the normal way: `systemctl enable` and the package
# presets both need a running system, and the build had neither. So every
# symlink a preset would have written has to be written by hand.
SYS="$TREE/etc/systemd/system"
mkdir -p "$SYS/multi-user.target.wants" "$SYS/sockets.target.wants" \
         "$SYS/getty.target.wants"

# The shipped default is graphical.target, which waits on a display manager
# this image does not have. Point at the console instead.
ln -sf /usr/lib/systemd/system/multi-user.target "$SYS/default.target"

# getty.target ships an empty .wants, because which terminals exist is a
# per-machine decision normally made at install time. Make it here.
ln -sf /usr/lib/systemd/system/getty@.service \
    "$SYS/getty.target.wants/getty@tty1.service"
ln -sf /usr/lib/systemd/system/serial-getty@.service \
    "$SYS/getty.target.wants/serial-getty@ttyS0.service"

ln -sf ../starx-firstboot.service \
    "$SYS/multi-user.target.wants/starx-firstboot.service"
for u in systemd-networkd systemd-resolved; do
    ln -sf "/usr/lib/systemd/system/$u.service" \
        "$SYS/multi-user.target.wants/$u.service"
done
ln -sf /usr/lib/systemd/system/systemd-networkd.socket \
    "$SYS/sockets.target.wants/systemd-networkd.socket"

# The desktop. It takes tty1 from the getty enabled above — that Conflicts is
# in the unit — and hands it back if it fails to start.
ln -sf ../starx.service "$SYS/multi-user.target.wants/starx.service"

# libseat asks logind for the GPU first and falls back to seatd. logind should
# answer, but a compositor that cannot get a seat cannot draw anything at all,
# so having the fallback present beats having it theoretical.
ln -sf /usr/lib/systemd/system/seatd.service \
    "$SYS/multi-user.target.wants/seatd.service"

# resolved manages this symlink; point at its stub so DNS works from boot.
ln -sf /run/systemd/resolve/stub-resolv.conf "$TREE/etc/resolv.conf" 2>/dev/null || true

cat > "$TREE/etc/motd" <<'EOF'

  Starx 0.1  -  live system

  A real Ubuntu base, so real package management works:

      apt update
      apt install <anything>

  Installs land in RAM and do not survive a reboot, which is the
  normal bargain for a live image.

  The desktop runs on tty1 (Alt+F1). If it did not come up, the
  reason is in:  journalctl -u starx

EOF

# ----------------------------------------------------------------- initramfs
say "Building the initramfs"
INIT="$BUILD/initramfs"
mkdir -p "$INIT"/{bin,proc,sys,dev,run,mnt} "$INIT/lib/modules/$KVER"

# From the image, not from this machine. The initramfs has no libc of its own,
# so this must be the static build — and falling back to the host's copy made
# the ISO quietly depend on whatever busybox the build machine happened to have.
BUSYBOX="$TREE/bin/busybox"
[ -x "$BUSYBOX" ] || BUSYBOX="$TREE/usr/bin/busybox"
[ -x "$BUSYBOX" ] || { echo "no busybox in the rootfs (busybox-static)" >&2; exit 1; }
cp "$BUSYBOX" "$INIT/bin/busybox"
chmod 755 "$INIT/bin/busybox"
( cd "$INIT/bin" && for a in sh mount umount mkdir sleep seq modprobe switch_root echo cat ls insmod; do
    ln -sf busybox "$a"
  done )

install -Dm755 "$ROOT/iso/initramfs-init.sh" "$INIT/init"

# Only what is needed to reach the real root. Everything else for boot —
# squashfs, loop, sr_mod, virtio — is built into Ubuntu's kernel already; these
# two are the exceptions that ship as modules.
MODDIR="$TREE/lib/modules/$KVER"
for m in isofs overlay; do
    f=$(find "$MODDIR" -name "$m.ko*" 2>/dev/null | head -1)
    [ -n "$f" ] || continue
    case "$f" in
        # Ubuntu ships modules zstd-compressed and busybox's insmod cannot
        # decompress them, so unpack here rather than at boot.
        *.zst) zstd -q -d -f "$f" -o "$INIT/lib/modules/$KVER/$m.ko" ;;
        *)     install -Dm644 "$f" "$INIT/lib/modules/$KVER/$m.ko" ;;
    esac
    echo "  module $m"
done

( cd "$INIT" && find . -print0 | cpio --null -o --format=newc --quiet | gzip -9 ) \
    > "$BUILD/iso/boot/initrd.img"
cp "$KERNEL" "$BUILD/iso/boot/vmlinuz"
echo "  initramfs $(du -h "$BUILD/iso/boot/initrd.img" | cut -f1), kernel $KVER"

# ------------------------------------------------------------------ squashfs
say "Compressing the root filesystem"
# -all-root is what makes a rootless build produce a correctly-owned image.
#
# zstd rather than xz: about 15% larger, but it compresses several times faster
# and decompresses far faster, and on a live image every read goes through this
# — the ISO is the running disk, not just its installer.
COMP=(-comp zstd -Xcompression-level 19)
mksquashfs -version 2>&1 | grep -q zstd || COMP=(-comp xz)
mksquashfs "$TREE" "$BUILD/iso/live/filesystem.squashfs" \
    "${COMP[@]}" -b 1M -all-root -noappend -quiet
echo "  squashfs $(du -h "$BUILD/iso/live/filesystem.squashfs" | cut -f1)"

# ---------------------------------------------------------------- bootloader
say "Writing the bootloader"
cat > "$BUILD/iso/boot/grub/grub.cfg" <<'EOF'
set default=0
set timeout=3

serial --unit=0 --speed=115200
insmod all_video
insmod gfxterm

# Both, listed together. Setting gfxterm on its own line after the serial one
# replaces it rather than adding to it, and GRUB then goes silent on the serial
# console — which is the only console a headless boot has.
terminal_input console serial
terminal_output gfxterm serial

# No `quiet`. A boot that stops has to say where it stopped — the alternative
# is a black screen and a guess.
menuentry "Starx" {
    linux /boot/vmlinuz loglevel=4 console=tty0 console=ttyS0,115200
    initrd /boot/initrd.img
}

menuentry "Starx (debug boot)" {
    linux /boot/vmlinuz loglevel=7 systemd.log_level=debug console=tty0 console=ttyS0,115200
    initrd /boot/initrd.img
}
EOF

# grub-mkrescue is not used here, and that is deliberate. It takes one platform
# directory and silently omits every platform it was not pointed at — normally
# it finds the rest under its compiled-in /usr/lib/grub, which is empty on this
# machine because GRUB was unpacked into a prefix rather than installed. The
# result is an ISO that boots on BIOS and is invisible to UEFI firmware, with
# nothing in the build output to say so. Assembling both halves by hand is
# longer but says what it is doing.

# What GRUB runs before it has found anything: locate the disc by a file only
# this image has, then hand over to the real menu on it.
#
# Two versions, and the difference matters. The BIOS core keeps its own module
# list and can safely repoint its prefix at the disc. The UEFI image carries its
# modules in a memdisk, so repointing the prefix sends it looking for
# configfile.mod in /boot/grub/x86_64-efi on the ISO — which is not there, and
# the boot stops at a rescue prompt.
cat > "$BUILD/early-bios.cfg" <<'EOF'
search --no-floppy --set=root --file /boot/vmlinuz
set prefix=($root)/boot/grub
configfile /boot/grub/grub.cfg
EOF

cat > "$BUILD/early-efi.cfg" <<'EOF'
search --no-floppy --set=root --file /boot/vmlinuz
configfile ($root)/boot/grub/grub.cfg
EOF

# A BIOS El Torito core. Only these modules: the format caps the core at
# ~480 KB, and asking for all of them overflows it.
mkdir -p "$BUILD/iso/boot/grub/i386-pc"
grub-mkimage -O i386-pc-eltorito -d "$PREFIX/usr/lib/grub/i386-pc" \
    -c "$BUILD/early-bios.cfg" -p /boot/grub \
    -o "$BUILD/iso/boot/grub/i386-pc/eltorito.img" \
    biosdisk iso9660 search search_fs_file configfile normal linux gzio \
    part_msdos part_gpt all_video gfxterm serial terminal echo test sleep \
    minicmd boot ls cat halt reboot

# The UEFI half. No size limit here, so a standalone image is simpler.
grub-mkstandalone -O x86_64-efi -d "$PREFIX/usr/lib/grub/x86_64-efi" \
    -o "$BUILD/bootx64.efi" "boot/grub/grub.cfg=$BUILD/early-efi.cfg"

# Firmware reads FAT and nothing else, and looks for exactly this path.
EFI_KB=$(( $(stat -c%s "$BUILD/bootx64.efi") / 1024 + 1024 ))
rm -f "$BUILD/efi.img"
mkfs.vfat -C -n STARXEFI "$BUILD/efi.img" "$EFI_KB" >/dev/null
mmd   -i "$BUILD/efi.img" ::/EFI ::/EFI/BOOT
mcopy -i "$BUILD/efi.img" "$BUILD/bootx64.efi" ::/EFI/BOOT/BOOTX64.EFI

# One image, three ways to boot it: BIOS from the El Torito record, UEFI from
# the appended EFI system partition, and either of those from a USB stick
# because --grub2-mbr makes it hybrid.
xorriso -as mkisofs -volid STARX -o "$OUT/starx.iso" \
    -b boot/grub/i386-pc/eltorito.img \
        -no-emul-boot -boot-load-size 4 -boot-info-table \
        --grub2-boot-info --grub2-mbr "$PREFIX/usr/lib/grub/i386-pc/boot_hybrid.img" \
    -append_partition 2 0xef "$BUILD/efi.img" \
    -eltorito-alt-boot -e '--interval:appended_partition_2:all::' -no-emul-boot \
    -graft-points "$BUILD/iso" 2>&1 | tail -2

# Check, rather than trust. A silently unbootable ISO costs a full boot attempt
# to discover otherwise, and a missing UEFI record stays invisible until someone
# boots it on firmware with no CSM.
RECORDS=$(xorriso -indev "$OUT/starx.iso" -report_el_torito plain 2>&1 \
    | grep "El Torito boot img" || true)
case "$RECORDS" in
    *BIOS*) ;;
    *) echo "ISO has no BIOS boot record — it will not boot" >&2; exit 1 ;;
esac
case "$RECORDS" in
    *UEFI*) echo "  boot records: BIOS + UEFI" ;;
    *) echo "ISO has no UEFI boot record" >&2; exit 1 ;;
esac

say "Built $OUT/starx.iso ($(du -h "$OUT/starx.iso" | cut -f1))"
cat <<EOF

Boot it:

    qemu-system-x86_64 -m 4G -smp 4 -device virtio-gpu-pci         -cdrom $OUT/starx.iso

virtio-gpu, not the default VGA: the desktop needs a DRM device, and
linux-image-virtual carries virtio_gpu and vmwgfx but not bochs. QEMU's
default -vga std therefore gives a console and nothing to draw on.
EOF
