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
# The five launchers in the bar resolve to real programs. Four of them come
# from this list -- foot, pcmanfm, mousepad and galculator -- and the fifth is
# Firefox, which is fetched from Mozilla further down rather than installed
# from the archive, for the reason given there. A desktop whose only icon is a
# terminal is a demo, not a system — and the shell greys out what it cannot
# find, so a missing one is visibly missing.
#
# librsvg2-common is only a Recommends of the GTK stack, and this build takes
# none: without it gdk-pixbuf has no SVG loader, and every icon in the Adwaita
# theme — which ships as SVG — silently renders as a broken-image triangle.
#
# glib-networking is the GIO module that gives GLib programs TLS. Without it
# every https:// fetch fails with "TLS support is not available", which reads
# as a network fault rather than a missing module.
#
# libwebkit2gtk used to be here for starx-browser, which is no longer shipped.
# That is ~100 MB of engine off the image; Firefox brings its own.
#
# Sound: PipeWire is the server, pipewire-pulse is the front end almost every
# application actually speaks, and WirePlumber is what creates the devices —
# PipeWire alone comes up with no sinks at all, which looks exactly like broken
# hardware. libspa-0.2-modules carries the ALSA plugin underneath all of it.
#
# The kernel decides whether any of that has a card to find, and it is the part
# that surprises: linux-image-virtual ships snd-ens1370 and no HDA driver, so
# QEMU's usual -device intel-hda gives a guest with no sound card at all. The
# boot line printed by build-iso.sh uses -device ES1370 for that reason.
#
# The applications are a desktop's worth rather than a demo's: an image viewer,
# an archive manager and a media player. mpv drags in ffmpeg, which is most of
# the size here, and mpv plays through ffmpeg directly.
#
# starx-browser links WebKit, which NEEDs libatomic.so.1, libgstreamer-1.0.so.0
# and libgstbase-1.0.so.0. Those three are listed below, plus libdw1t64,
# libelf1t64 and libunwind8, which libgstreamer itself NEEDs. Without them the
# browser exits 127 before it draws anything. The plugin packages stay pruned
# in prune-rootfs.sh: the process starts without plugins-good, plugins-base,
# libav or the GL helper.
#
# xarchiver is a front end that shells out, so without zip, unzip and xz-utils
# it opens an archive and then reports a failure with nothing to say why.
#
# fonts-noto-color-emoji because a system with only DejaVu draws every emoji as
# a hollow box, and that is what a good half of the web looks like now.
#
# systemd-resolved is its own package in Ubuntu 24.04, not part of systemd.
# Leaving it out gives a system that gets an address and a default route and
# still resolves nothing, because /etc/resolv.conf points at a stub that never
# appears — apt then fails on every host it tries. This list is expanded
# unquoted, so it cannot carry comments of its own.
PACKAGES="
linux-image-virtual
sudo
libnotify-bin
pulseaudio-utils
rsync
curl
git
ripgrep
bubblewrap
xdg-dbus-proxy
dosfstools
fdisk
grub-pc-bin
grub-efi-amd64-bin
grub2-common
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
wl-clipboard
glib-networking
pcmanfm
libmenu-cache-bin
mousepad
galculator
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
pipewire
pipewire-pulse
pipewire-alsa
wireplumber
libspa-0.2-modules
rtkit
alsa-utils
pavucontrol
mpv
ristretto
xarchiver
unzip
zip
xz-utils
fonts-noto-color-emoji
fonts-liberation2
libatomic1
libgstreamer1.0-0
libgstreamer-plugins-base1.0-0
libdw1t64
libelf1t64
libunwind8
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

COUNT=$(ls "$CACHE"/archives/*.deb 2>/dev/null | wc -l || true)
echo "  $COUNT packages, $(du -sh "$CACHE/archives" | cut -f1)"
[ "$COUNT" -gt 0 ] || { echo "nothing downloaded" >&2; exit 1; }

# ------------------------------------------------------------ what to unpack
# Exactly what apt resolved, and not everything the cache happens to hold.
#
# **This is the line that decides what is on the image, and it used to be a
# glob.** `--unpack "$CACHE"/archives/*.deb` unpacks every package ever
# downloaded into this directory, across every build, for every package list
# this file has ever had. The cache is never cleaned -- that is what makes a
# rebuild fast -- so it is a growing record of everything that was ever
# wanted, and the glob installed all of it.
#
# Measured in September 2026: 521 debs in the cache, 487 packages actually
# resolved. The other 34 were epiphany, two complete WebKit engines, the GTK4
# stack, the gstreamer stack -- all removed from PACKAGES months earlier and
# all still going onto every image -- and, worse than any of them, a second
# kernel. `linux-image-6.8.0-138` had been superseded by `-139`; both .debs
# sat in the cache, both were unpacked, and `build-iso.sh` then picked between
# them with `ls | head -1`, which sorts 138 first. So the ISO booted a kernel
# that nothing depended on any more.
#
# `--dry-run` rather than `--print-uris`, because print-uris lists what apt
# would *fetch* and a warm cache means it fetches nothing at all -- it prints
# an empty list, which would unpack an empty image. dry-run lists what apt
# would *install*, cache or no cache.
#
# The version is turned into the filename apt gives it: an epoch's colon is
# written `%3a`, and the architecture is left as a glob because a package can
# be `_amd64.deb` or `_all.deb` and the Inst line says which architecture it
# is being installed *for*, not which one it ships.
say "Choosing what to unpack"
WANT_DEBS="$OUT/resolved-debs.txt"
# shellcheck disable=SC2086
apt-get "${APT_OPTS[@]}" --dry-run --yes --no-install-recommends \
    install $PACKAGES 2>/dev/null \
    | sed -n 's/^Inst \([^ ]*\) \(\[[^]]*\] \)\?(\([^ ]*\) .*/\1_\3/p' \
    | sed 's/:/%3a/g' | sort -u > "$WANT_DEBS"

DEBS=()
MISSING=()
while read -r n; do
    [ -n "$n" ] || continue
    # shellcheck disable=SC2206
    hit=($CACHE/archives/${n}_*.deb)
    if [ -e "${hit[0]}" ]; then DEBS+=("${hit[0]}"); else MISSING+=("$n"); fi
done < "$WANT_DEBS"

echo "  $(grep -c . "$WANT_DEBS") resolved, ${#DEBS[@]} in the cache, \
$((COUNT - ${#DEBS[@]})) cached debs left alone"
if [ "${#MISSING[@]}" -gt 0 ]; then
    # Not a warning. A package apt says to install and that is not in the
    # cache after a download pass is a hole in the image, and the holes this
    # produces are the quiet kind -- a missing library nothing reports until
    # something fails to start on a booted machine.
    printf '  not downloaded: %s\n' "${MISSING[@]}" >&2
    echo "apt resolved packages that are not in the cache" >&2
    exit 1
fi

# ----------------------------------------------------------------- unpack
say "Unpacking into the root filesystem"
# --force-not-root: dpkg otherwise refuses to touch a tree it does not own.
# --force-depends: packages arrive in whatever order apt fetched them; the
# ordering is settled by the configure pass on first boot.
UNPACK_LOG="$OUT/unpack.log"
dpkg --root="$TREE" \
     --force-not-root --force-script-chrootless --force-depends \
     --unpack "${DEBS[@]}" > "$UNPACK_LOG" 2>&1 || true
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
        # Make everything writable by its owner before rebuilding.
        #
        # This is the other half of unpacking as an ordinary user, and it is
        # what kept sudo out of the image entirely: sudo ships /etc/sudoers.d/
        # README as 0440, dpkg creates the file with that mode and then reopens
        # it to write the contents, and a non-root owner cannot open its own
        # read-only file for writing. Root never notices because root bypasses
        # the check. The modes that matter are put back after the unpack.
        chmod -R u+rwX "$x"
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
# sudo refuses to run if any of these are writable by anyone but root, and the
# retry above deliberately loosened them to get the package unpacked at all.
[ -d "$TREE/etc/sudoers.d" ] && chmod 0750 "$TREE/etc/sudoers.d"
[ -f "$TREE/etc/sudoers" ] && chmod 0440 "$TREE/etc/sudoers"
[ -f "$TREE/etc/sudoers.d/README" ] && chmod 0440 "$TREE/etc/sudoers.d/README"
# The setuid bit is the whole point of the binary, and rebuilding the package
# through dpkg-deb can drop it.
[ -f "$TREE/usr/bin/sudo" ] && chmod 4755 "$TREE/usr/bin/sudo"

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

# ----------------------------------------------------------------- prune
# What the list above no longer asks for, taken back off. The tree is reused
# between builds, so a package deleted from PACKAGES stays installed until
# something removes it -- see iso/prune-rootfs.sh for what that shipped.
PKG_LIST="$OUT/wanted-packages.txt"
printf '%s\n' $PACKAGES > "$PKG_LIST"
. "$(dirname "$0")/prune-rootfs.sh"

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

# --------------------------------------------------------------- firefox
# Firefox, from Mozilla rather than from the archive.
#
# `apt install firefox` on 24.04 installs a five-kilobyte package whose only
# job is to install a snap, and there is no snapd on this image -- so the
# archive route ends with a `firefox` on PATH that prints an error and exits.
# Mozilla's own tarball is a self-contained build that runs from wherever it
# is unpacked, which is exactly what is wanted here.
#
# Cached like the base image is: this is 80 MB over the wire, and a rootfs
# rebuild should not pay for it twice.
FF_URL="https://download.mozilla.org/?product=firefox-latest-ssl&os=linux64&lang=en-US"
FF_TAR="$OUT/firefox-linux64.tar.xz"
if [ ! -s "$FF_TAR" ]; then
    say "Fetching Firefox"
    if wget -q --show-progress -O "$FF_TAR.part" "$FF_URL"; then
        mv "$FF_TAR.part" "$FF_TAR"
    else
        rm -f "$FF_TAR.part"
        echo "warning: could not fetch Firefox; the image will have no browser" >&2
    fi
fi

if [ -s "$FF_TAR" ]; then
    say "Installing Firefox"
    rm -rf "$TREE/opt/firefox"
    mkdir -p "$TREE/opt"
    tar -xf "$FF_TAR" -C "$TREE/opt" --no-same-owner
    ln -sf /opt/firefox/firefox "$TREE/usr/bin/firefox"

    # Its own launcher entry. The tarball ships none -- it expects a distro to
    # package it -- so the start menu would list every other application and
    # not the browser.
    mkdir -p "$TREE/usr/share/applications"
    cat > "$TREE/usr/share/applications/firefox.desktop" <<'FFDESK'
[Desktop Entry]
Name=Firefox
Comment=Browse the web
Exec=/opt/firefox/firefox %u
Icon=firefox
Terminal=false
Type=Application
Categories=Network;WebBrowser;
MimeType=text/html;x-scheme-handler/http;x-scheme-handler/https;
StartupNotify=true
FFDESK

    # And an icon, from the copy inside the tarball, so the menu entry is not
    # a blank square.
    for s in 128 64 48 32 16; do
        src="$TREE/opt/firefox/browser/chrome/icons/default/default$s.png"
        [ -f "$src" ] || continue
        d="$TREE/usr/share/icons/hicolor/${s}x${s}/apps"
        mkdir -p "$d"
        cp "$src" "$d/firefox.png"
    done
    echo "  $(du -sh "$TREE/opt/firefox" | cut -f1) in /opt/firefox"
fi

# ---------------------------------------------------------------- finish
# Configuring what was just unpacked needs a real root, which this build does
# not have and deliberately never asked for. So: find the best privilege
# actually available, and skip loudly rather than quietly if there is none.
#
# The image boots either way. Without this it boots slowly -- starx-firstboot
# runs `dpkg --configure -a` over every package at every boot, for minutes,
# competing with the desktop coming up -- and nothing on screen says why.
say "Finishing the root filesystem"
FINISH="$ROOT/iso/finish-rootfs.sh"
if [ "$(id -u)" -eq 0 ]; then
    bash "$FINISH" "$TREE"
elif sudo -n true 2>/dev/null; then
    sudo bash "$FINISH" "$TREE"
elif grep -qi microsoft /proc/version 2>/dev/null && command -v wsl.exe >/dev/null 2>&1; then
    # WSL hands out a root shell without a password, and this build runs in one.
    wsl.exe -u root -e bash "$FINISH" "$TREE"
else
    echo "warning: no root available. Packages stay unconfigured, and the image" >&2
    echo "         will configure them on every boot -- minutes, every time." >&2
    echo "         Fix with: sudo bash iso/finish-rootfs.sh $TREE" >&2
fi

INSTALLED=$(grep -c "^Package:" "$TREE/var/lib/dpkg/status" 2>/dev/null || echo 0)
say "Root filesystem ready: $INSTALLED packages, $(du -sh "$TREE" | cut -f1)"
echo "Next: bash iso/build-iso.sh"
