#!/usr/bin/env bash
# Builds the Linux kernel, starx-init, and packs them into a bootable image.
# First run takes 10-20 min (kernel). Later runs take seconds.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
KVER="${KVER:-6.12}"
JOBS="$(nproc)"

# WSL2 reaches the Windows filesystem through a 9p translation layer that is
# 3-5x slower than ext4 — brutal for a kernel build's ~40k small files. So when
# the source lives on /mnt/c, do all heavy I/O on the Linux side instead. Source
# stays visible and editable from Windows; only the build artifacts move.
case "$ROOT" in
    /mnt/*) WORK="$HOME/.cache/starx" ;;
    *)      WORK="$ROOT" ;;
esac

KSRC="$WORK/kernel/linux-$KVER"
BUILD="$WORK/build"
export CARGO_TARGET_DIR="$WORK/target"

say() { printf '\n\033[1;36m>> %s\033[0m\n' "$*"; }

# shellcheck disable=SC1091
[ -f "$HOME/.cargo/env" ] && source "$HOME/.cargo/env"

mkdir -p "$WORK/kernel" "$BUILD"
[ "$WORK" != "$ROOT" ] && echo ">> building in $WORK (faster than /mnt/c)"

# ------------------------------------------------------------- 1. KERNEL SOURCE
if [ ! -d "$KSRC" ]; then
    say "Downloading Linux $KVER (~140 MB, once)"
    wget -q --show-progress -O "$WORK/kernel/linux-$KVER.tar.xz" \
        "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-$KVER.tar.xz"
    say "Extracting"
    tar -xf "$WORK/kernel/linux-$KVER.tar.xz" -C "$WORK/kernel"
    rm "$WORK/kernel/linux-$KVER.tar.xz"
fi

# --------------------------------------------------------------- 2. KERNEL BUILD
if [ ! -f "$KSRC/arch/x86/boot/bzImage" ]; then
    say "Configuring kernel"
    make -C "$KSRC" -s defconfig
    make -C "$KSRC" -s kvm_guest.config

    # Force on the handful of options Starx actually depends on. defconfig
    # already has most; being explicit means a kernel bump can't silently break
    # boot.
    "$KSRC/scripts/config" --file "$KSRC/.config" \
        -e BLK_DEV_INITRD \
        -e DEVTMPFS \
        -e PROC_FS -e SYSFS -e TMPFS \
        -e UNIX98_PTYS \
        -e SERIAL_8250 -e SERIAL_8250_CONSOLE \
        -e VIRTIO -e VIRTIO_PCI -e VIRTIO_BLK -e VIRTIO_NET -e VIRTIO_CONSOLE \
        -e DRM -e DRM_VIRTIO_GPU
    make -C "$KSRC" -s olddefconfig

    say "Compiling kernel with $JOBS jobs — this is the slow part"
    make -C "$KSRC" -s -j"$JOBS" bzImage
else
    say "Kernel already built (rm -rf $WORK/kernel to rebuild)"
fi

# ------------------------------------------------------------------ 3. YOUR INIT
say "Building starx-init"
# Only starx-init. This is a virtual workspace, so without -p cargo builds
# every member for musl -- including the compositor and the browser, which want
# libinput, libseat, gbm, GTK and WebKit, none of which exist as musl builds
# here. The step then fails at pkg-config before it has built the one binary it
# actually needs.
cargo build --release -p starx-init --target x86_64-unknown-linux-musl \
    --manifest-path "$ROOT/Cargo.toml"

INIT_BIN="$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/starx-init"
[ -f "$INIT_BIN" ] || { echo "init binary missing at $INIT_BIN" >&2; exit 1; }
printf '   size: %s\n' "$(du -h "$INIT_BIN" | cut -f1)"

# -------------------------------------------------------------- 4. THE FILESYSTEM
# An initramfs is a gzipped cpio archive the kernel unpacks into RAM and uses as
# the root filesystem. Whatever sits at /init is the program it runs as PID 1.
say "Packing initramfs"
FS="$BUILD/root"
rm -rf "$FS"
mkdir -p "$FS"/{bin,sbin,dev,proc,sys,run,tmp,root,etc}

cp "$INIT_BIN" "$FS/init"
chmod +x "$FS/init"

# busybox supplies /bin/sh and the standard commands, all from one static binary.
BUSYBOX="$(command -v busybox || echo /bin/busybox)"
[ -f "$BUSYBOX" ] || { echo "busybox not found — run ./scripts/setup.sh" >&2; exit 1; }
cp "$BUSYBOX" "$FS/bin/busybox"
chmod +x "$FS/bin/busybox"

# One symlink per applet, so `ls` and `sh` resolve without busybox's installer.
( cd "$FS/bin" && for app in sh ls cat echo mount umount ps free df dmesg \
    mkdir rm cp mv ln grep sed uname sleep kill top vi clear; do
    ln -sf busybox "$app"
  done )

echo 'starx' > "$FS/etc/hostname"

( cd "$FS" && find . -print0 \
    | cpio --null --create --format=newc --quiet \
    | gzip -9 > "$BUILD/initramfs.cpio.gz" )

printf '   initramfs: %s\n' "$(du -h "$BUILD/initramfs.cpio.gz" | cut -f1)"

cp "$KSRC/arch/x86/boot/bzImage" "$BUILD/bzImage"

say "Built"
echo "Next:  ./scripts/run.sh"
