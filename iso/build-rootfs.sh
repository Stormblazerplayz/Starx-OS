#!/usr/bin/env bash
# Build the Starx root filesystem.
#
# This is a real Ubuntu base with a real package manager, not a hand-assembled
# initramfs — which is what makes the resulting ISO able to install software.
# Starx replaces the init and the desktop on top of it; everything below that
# is a normal Linux userland, on purpose.
#
# Runs entirely without root. mmdebstrap's unshare mode uses a user namespace,
# so the "root" doing the bootstrapping is only root inside that namespace.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
case "$ROOT" in
    /mnt/*) WORK="$HOME/.cache/starx" ;;
    *)      WORK="$ROOT" ;;
esac
OUT="$WORK/iso"
PREFIX="$HOME/.local/prefix"

# Tools unpacked with dpkg-deb -x rather than installed; see README.
export PATH="$PREFIX/usr/bin:$PREFIX/usr/sbin:$PATH"
export LD_LIBRARY_PATH="$PREFIX/usr/lib/x86_64-linux-gnu/libfakeroot:$PREFIX/usr/lib/x86_64-linux-gnu${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

MODE="${MODE:-chrootless}"
SUITE="${SUITE:-noble}"
MIRROR="${MIRROR:-http://archive.ubuntu.com/ubuntu}"

say() { printf '\n\033[1;36m>> %s\033[0m\n' "$*"; }

mkdir -p "$OUT"

# What the running system needs. Kept explicit so it is obvious why each is
# here — an ISO that silently pulls a desktop environment would defeat the point.
PACKAGES=$(tr '\n' ',' <<'EOF' | sed 's/,$//'
linux-image-virtual
systemd-sysv
udev
dbus
kmod
busybox-static
iproute2
isc-dhcp-client
iputils-ping
ca-certificates
apt-utils
nano
less
foot
libegl1
libgles2
libgbm1
libinput10
libxkbcommon0
libseat1
seatd
libwayland-server0
mesa-vulkan-drivers
libgl1-mesa-dri
fonts-dejavu-core
fonts-ubuntu
xkb-data
EOF
)

say "Bootstrapping $SUITE (this pulls a few hundred MB)"
echo "  packages: $(echo "$PACKAGES" | tr ',' ' ' | wc -w)"

# --variant=important gives a usable base without recommends pulling a desktop.
fakeroot mmdebstrap \
    --mode="$MODE" \
    --variant=important \
    --include="$PACKAGES" \
    --components="main,universe" \
    --dpkgopt="path-exclude=/lib/firmware/*" \
    --aptopt='Apt::Install-Recommends "false"' \
    --aptopt='APT::Sandbox::User "root"' \
    "$SUITE" \
    "$OUT/rootfs.tar" \
    "$MIRROR"

say "Built $OUT/rootfs.tar ($(du -h "$OUT/rootfs.tar" | cut -f1))"
