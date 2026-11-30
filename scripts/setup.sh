#!/usr/bin/env bash
# Installs everything needed to build Starx. Run once.
set -euo pipefail

say() { printf '\n\033[1;36m>> %s\033[0m\n' "$*"; }

if ! command -v apt-get >/dev/null 2>&1; then
    echo "This expects a Debian/Ubuntu WSL2 distro. Yours isn't one." >&2
    exit 1
fi

say "Installing build tools (needs your sudo password)"
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
    build-essential flex bison bc \
    libssl-dev libelf-dev libncurses-dev \
    xz-utils cpio gzip wget curl ca-certificates \
    qemu-system-x86 busybox-static musl-tools \
    libwayland-dev libxkbcommon-dev libinput-dev libseat-dev libudev-dev libgbm-dev \
    libwebkit2gtk-4.1-dev libgtk-3-dev \
    foot nautilus gnome-text-editor gnome-calculator mpv

say "Setting up Rust"
if ! command -v rustup >/dev/null 2>&1; then
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path
    # shellcheck disable=SC1091
    source "$HOME/.cargo/env"
fi
# shellcheck disable=SC1091
[ -f "$HOME/.cargo/env" ] && source "$HOME/.cargo/env"

# Static target. Without this the init binary needs a dynamic loader that the
# initramfs doesn't contain, and the kernel fails to exec it.
rustup target add x86_64-unknown-linux-musl

say "Done"
echo "Next:  ./scripts/build.sh"
echo "Note: libwebkit2gtk-4.1-dev is installed for crates/starx-browser."
echo "      Without sudo, use ./scripts/browser-deps.sh instead."
