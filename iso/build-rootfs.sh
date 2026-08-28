#!/usr/bin/env bash
# Build the Starx root filesystem.
#
# A real Ubuntu base with a real dpkg and apt, which is what lets the finished
# ISO install software rather than only run what was baked in.
#
# Built entirely without root, which shaped the approach. Bootstrapping from
# scratch does not work here: mmdebstrap's unshare mode needs the setuid
# newuidmap; its fakechroot mode has apt run gpgv from a rootfs that has no gpgv
# yet; and its chrootless mode cannot run maintainer scripts that must execute
# inside the target (python3-minimal's bytecode compilation being the one that
# finally settled it).
#
# So: start from Ubuntu's own published base image, which is already correctly
# built and configured, and add packages by unpacking them into the tree. dpkg
# registers them; their configure step runs on first boot, where a real root
# exists. Ownership does not matter while building, because mksquashfs -all-root
# stamps root ownership into the image afterwards.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
case "$ROOT" in
    /mnt/*) WORK="$HOME/.cache/starx" ;;
    *)      WORK="$ROOT" ;;
esac
OUT="$WORK/iso"
TREE="$OUT/rootfs"
CACHE="$OUT/debs"

RELEASE="${RELEASE:-24.04.3}"
SUITE="${SUITE:-noble}"
BASE_URL="https://cdimage.ubuntu.com/ubuntu-base/releases/24.04/release/ubuntu-base-${RELEASE}-base-amd64.tar.gz"

say() { printf '\n\033[1;36m>> %s\033[0m\n' "$*"; }

mkdir -p "$OUT" "$CACHE"

# What the system needs beyond the base. Listed explicitly so it is obvious why
# each is here, rather than arriving through some metapackage.
#
# The five launchers in the bar resolve to real programs here: foot, pcmanfm,
# mousepad, galculator and epiphany. A desktop whose only working icon is a
# terminal is a demo, not a system — and the shell greys out what it cannot
# find, so a missing one is visibly missing.
#
# librsvg2-common is only a Recommends of the GTK stack, and this build takes
# none: without it gdk-pixbuf has no SVG loader, and every icon in the Adwaita
# theme — which ships as SVG — silently renders as a broken-image triangle.
#
# starx-browser needs the engine and the GIO module that gives it TLS. Without
# the second, every https:// page fails with "TLS support is not available",
# which reads as a network fault rather than a missing module.
#
# systemd-resolved is its own package in Ubuntu 24.04, not part of systemd.
# Leaving it out gives a system that gets an address and a default route and
# still resolves nothing, because /etc/resolv.conf points at a stub that never
# appears — apt then fails on every host it tries. This list is expanded
# unquoted, so it cannot carry comments of its own.
PACKAGES="
linux-image-virtual
busybox-static
systemd-sysv
systemd-resolved
udev
dbus
kmod
iproute2
isc-dhcp-client
iputils-ping
netbase
ca-certificates
nano
less
foot
libwebkit2gtk-4.1-0
glib-networking
pcmanfm
mousepad
galculator
epiphany-browser
fontconfig
shared-mime-info
adwaita-icon-theme
librsvg2-common
libegl1
libgles2
libgbm1
libinput10
libxkbcommon0
libseat1
seatd
libwayland-server0
libgl1-mesa-dri
fonts-dejavu-core
xkb-data
"

# ------------------------------------------------------------------- base
if [ ! -s "$OUT/ubuntu-base.tar.gz" ]; then
    say "Fetching the Ubuntu base image"
    wget -q --show-progress -O "$OUT/ubuntu-base.tar.gz.part" "$BASE_URL"
    mv "$OUT/ubuntu-base.tar.gz.part" "$OUT/ubuntu-base.tar.gz"
fi

say "Unpacking the base"
rm -rf "$TREE"
mkdir -p "$TREE"
# --no-same-owner because we are not root. mksquashfs -all-root fixes ownership
# in the image, and permission bits (setuid included) survive regardless.
tar -xzf "$OUT/ubuntu-base.tar.gz" -C "$TREE" --no-same-owner
echo "  $(du -sh "$TREE" | cut -f1) unpacked"

# The base ships a minimal sources list. The ISO needs the full archive, both to
# resolve the packages below and to install anything at runtime.
cat > "$TREE/etc/apt/sources.list" <<EOF
deb http://archive.ubuntu.com/ubuntu $SUITE main universe multiverse restricted
deb http://archive.ubuntu.com/ubuntu $SUITE-updates main universe multiverse restricted
deb http://security.ubuntu.com/ubuntu $SUITE-security main universe multiverse restricted
EOF
rm -f "$TREE"/etc/apt/sources.list.d/*.sources 2>/dev/null || true

# ---------------------------------------------------------------- resolve
say "Resolving dependencies against the base"
APT_STATE="$OUT/aptstate"
rm -rf "$APT_STATE"
mkdir -p "$APT_STATE/lists/partial" "$CACHE/archives/partial"

# Resolve against the target's dpkg status, not this machine's: the host has
# hundreds of packages the base does not, and resolving against it would
# silently omit most of what actually needs installing.
APT_OPTS=(
    -o "Dir::State=$APT_STATE"
    -o "Dir::State::status=$TREE/var/lib/dpkg/status"
    -o "Dir::Cache=$CACHE"
    -o "Dir::Etc::sourcelist=$TREE/etc/apt/sources.list"
    -o "Dir::Etc::sourceparts=/dev/null"
    -o "Dir::Etc::preferences=/dev/null"
    -o "Dir::Etc::preferencesparts=/dev/null"
    -o "APT::Architecture=amd64"
    -o "Acquire::Languages=none"
)

apt-get "${APT_OPTS[@]}" update

say "Downloading packages"
# shellcheck disable=SC2086
apt-get "${APT_OPTS[@]}" --yes --download-only \
    --no-install-recommends install $PACKAGES

COUNT=$(ls "$CACHE"/archives/*.deb 2>/dev/null | wc -l)
echo "  $COUNT packages, $(du -sh "$CACHE/archives" | cut -f1)"
[ "$COUNT" -gt 0 ] || { echo "nothing downloaded" >&2; exit 1; }

# ----------------------------------------------------------------- unpack
say "Unpacking into the root filesystem"
# --force-not-root: dpkg otherwise refuses to touch a tree it does not own.
# --force-depends: packages arrive in whatever order apt fetched them; the
# ordering is settled by the configure pass on first boot.
UNPACK_LOG="$OUT/unpack.log"
dpkg --root="$TREE" \
     --force-not-root --force-script-chrootless --force-depends \
     --unpack "$CACHE"/archives/*.deb > "$UNPACK_LOG" 2>&1 || true
grep -viE "^(Selecting|Preparing|Unpacking)|ignoring pre-dep" "$UNPACK_LOG" \
    | tail -6 || true

# --force-script-chrootless runs maintainer scripts outside the target, against
# this machine's real paths. Most do not care. The kernel's preinst does: it
# mkdirs /lib/modules/<version>, which here is not ours to write, so it exits 1
# and dpkg then refuses the entire package — leaving the tree with no vmlinuz
# and the ISO unbootable, with the only clue buried in the unpack output.
#
# Rebuild whatever failed without its scripts and unpack again. Nothing of value
# is lost: those scripts generate an initramfs and update a bootloader, and this
# build does both itself.
mapfile -t BROKEN < <(grep -oE '^ (/\S+\.deb)$' "$UNPACK_LOG" | tr -d ' ' | sort -u)
if [ "${#BROKEN[@]}" -gt 0 ]; then
    say "Retrying ${#BROKEN[@]} package(s) without maintainer scripts"
    NOSCRIPT="$OUT/noscript"
    rm -rf "$NOSCRIPT"; mkdir -p "$NOSCRIPT"
    for deb in "${BROKEN[@]}"; do
        n=$(basename "$deb"); x="$NOSCRIPT/${n%.deb}"
        dpkg-deb -R "$deb" "$x"
        rm -f "$x/DEBIAN/preinst" "$x/DEBIAN/postinst" \
              "$x/DEBIAN/prerm" "$x/DEBIAN/postrm"
        dpkg-deb --build --root-owner-group "$x" "$NOSCRIPT/$n" >/dev/null
        rm -rf "$x"
        echo "  $n"
    done
    dpkg --root="$TREE" \
         --force-not-root --force-script-chrootless --force-depends \
         --unpack "$NOSCRIPT"/*.deb 2>&1 | tail -3 || true
fi

# The one thing that must be true, checked where it breaks rather than three
# steps later in the ISO build.
ls "$TREE"/boot/vmlinuz-* >/dev/null 2>&1 \
    || { echo "no kernel in the rootfs — see $UNPACK_LOG" >&2; exit 1; }

# ------------------------------------------------------------- usr-merge
# dpkg unpacking into --root does not honour the usr-merge symlinks. A package
# that still ships ./lib/... — linux-modules, seatd, libinput-bin — replaces the
# /lib -> usr/lib symlink with a real directory, and every path that resolves
# through it then dangles: /sbin/init's target, and every unit file that refers
# to /lib/systemd/system. Silent, and fatal at boot. Put the merge back.
say "Restoring the usr-merge"
for d in lib lib64 bin sbin; do
    if [ -L "$TREE/$d" ] || [ ! -d "$TREE/$d" ]; then continue; fi
    mkdir -p "$TREE/usr/$d"
    # tar rather than mv: it merges into the existing tree instead of colliding.
    ( cd "$TREE/$d" && tar cf - . ) | ( cd "$TREE/usr/$d" && tar xf - )
    rm -rf "$TREE/$d"
    ln -s "usr/$d" "$TREE/$d"
    echo "  /$d -> usr/$d"
done

# --------------------------------------------------------------- modules
# linux-modules ships the .ko files but not modules.dep or modules.alias —
# those are generated by depmod in the postinst, which never ran. Without
# modules.alias udev cannot map a PCI ID to a driver, so nothing autoloads:
# no network card, and therefore no apt. depmod needs no root, only -b.
say "Indexing kernel modules"
for KVER_D in "$TREE"/usr/lib/modules/*/; do
    [ -d "$KVER_D" ] || continue
    depmod -b "$TREE" "$(basename "$KVER_D")"
    echo "  $(basename "$KVER_D"): $(wc -l < "$KVER_D/modules.dep") modules indexed"
done

INSTALLED=$(grep -c "^Package:" "$TREE/var/lib/dpkg/status" 2>/dev/null || echo 0)
say "Root filesystem ready: $INSTALLED packages, $(du -sh "$TREE" | cut -f1)"
echo "Next: bash iso/build-iso.sh"
