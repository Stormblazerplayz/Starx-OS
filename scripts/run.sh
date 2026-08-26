#!/usr/bin/env bash
# Boots Starx in QEMU.
#
#   Quit:  Ctrl+A  then  X
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# Must match build.sh — artifacts live on the Linux filesystem when the source
# is on /mnt/c.
case "$ROOT" in
    /mnt/*) WORK="$HOME/.cache/starx" ;;
    *)      WORK="$ROOT" ;;
esac
BUILD="$WORK/build"

[ -f "$BUILD/bzImage" ] || { echo "Nothing built yet. Run ./scripts/build.sh" >&2; exit 1; }

# Hardware acceleration if WSL2 exposes nested virtualisation; otherwise QEMU
# emulates, which is slower but boots fine at this size.
ACCEL=()
if [ -w /dev/kvm ]; then
    ACCEL=(-enable-kvm -cpu host)
    echo ">> KVM acceleration available"
else
    echo ">> No KVM — using software emulation (fine for now)"
fi

echo ">> Booting. Ctrl+A then X to quit."
echo

exec qemu-system-x86_64 \
    "${ACCEL[@]}" \
    -m 2G \
    -smp 4 \
    -kernel "$BUILD/bzImage" \
    -initrd "$BUILD/initramfs.cpio.gz" \
    -append "console=ttyS0 rdinit=/init loglevel=3" \
    -nographic \
    -no-reboot
