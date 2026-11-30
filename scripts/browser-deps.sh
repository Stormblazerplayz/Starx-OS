#!/usr/bin/env bash
#
# Fetch what starx-browser needs to build, without root.
#
# `crates/starx-browser` is a workspace member again and is meant to ship.
# Prefer `scripts/setup.sh` when you can install packages with sudo; use this
# script when WebKit headers are not installed system-wide. Fetching and
# unpacking a library tree without root, then making pkg-config find it, is
# the useful part written down here.
#
# WebKitGTK is the only part of Starx that cannot be written from scratch: a
# browser engine is a decade of work by thousands of people. Everything around
# it — the chrome, the tabs, the styling — is ours. This gets the engine and its
# headers.
#
# Same technique as the ISO build and the launcher programs: resolve against the
# machine's real dpkg status so already-installed libraries are not fetched
# again, download the rest, and unpack into a prefix. Nothing is installed
# system-wide and nothing needs a password.
set -euo pipefail

PREFIX="$HOME/.local/prefix"
WORK="$HOME/.cache/starx/browser-deps"
CACHE="$WORK/debs"

PACKAGES="libwebkit2gtk-4.1-dev libgtk-3-dev"

say() { printf '\n\033[1;36m>> %s\033[0m\n' "$*"; }

mkdir -p "$CACHE/archives/partial" "$WORK/lists/partial" "$PREFIX"

APT_OPTS=(
    -o "Dir::State=$WORK"
    -o "Dir::State::status=/var/lib/dpkg/status"
    -o "Dir::Cache=$CACHE"
    -o "Acquire::Languages=none"
    # Downloading changes nothing on this machine, but apt still reaches for
    # the dpkg lock and refuses without root. Nothing here unpacks through
    # dpkg, so there is no lock to respect.
    -o "Debug::NoLocking=1"
)

say "Resolving against what is already installed"
apt-get "${APT_OPTS[@]}" update >/dev/null

say "Downloading"
# shellcheck disable=SC2086
apt-get "${APT_OPTS[@]}" --yes --download-only --no-install-recommends \
    install $PACKAGES 2>&1 | tail -3

COUNT=$(ls "$CACHE"/archives/*.deb 2>/dev/null | wc -l)
echo "  $COUNT packages, $(du -sh "$CACHE/archives" 2>/dev/null | cut -f1)"

say "Unpacking into $PREFIX"
for deb in "$CACHE"/archives/*.deb; do
    dpkg-deb -x "$deb" "$PREFIX"
done

# The .pc files record an absolute prefix of /usr, which is wrong once the
# headers live somewhere else. Point them at the prefix instead, or every
# include path pkg-config emits leads to a directory that does not exist here.
say "Repointing pkg-config to the prefix"
find "$PREFIX/usr/lib/x86_64-linux-gnu/pkgconfig" "$PREFIX/usr/share/pkgconfig" \
    -name '*.pc' 2>/dev/null | while read -r pc; do
    sed -i "s|^prefix=/usr\$|prefix=$PREFIX/usr|" "$pc"
done

# A -dev package ships libfoo.so as a symlink to libfoo.so.0, which lives in the
# runtime package. Most of those runtimes are already installed system-wide and
# were therefore not downloaded, so the symlink here points at a file that is
# not here — and the linker reports "unable to find library -lgtk-3" while the
# library sits in /usr/lib. Repoint the dangling ones at the real thing.
say "Repairing dev symlinks"
LIBDIR="$PREFIX/usr/lib/x86_64-linux-gnu"
SYS=/usr/lib/x86_64-linux-gnu
fixed=0
for link in "$LIBDIR"/*.so; do
    [ -L "$link" ] || continue
    [ -e "$link" ] && continue
    target=$(readlink "$link")
    if [ -e "$SYS/$target" ]; then
        ln -sf "$SYS/$target" "$link"
        fixed=$((fixed + 1))
    fi
done
echo "  $fixed repointed at $SYS"

# Write the paths into the workspace, so plain "cargo build" works afterwards.
# Without this, adding starx-browser to the workspace breaks the build of
# everything else: cargo builds every member, and the GTK crates fail their
# pkg-config probe with an error that mentions nothing about this script.
say "Configuring cargo"
mkdir -p .cargo
cat > .cargo/config.toml <<CARGO
# Written by scripts/browser-deps.sh. WebKit and GTK are unpacked into a prefix
# rather than installed, so their .pc files are not where pkg-config looks.
#
# Machine-specific by nature: it names an absolute path under a home directory.
# Re-run the script on another machine rather than copying this file.
[env]
PKG_CONFIG_PATH = "${PREFIX}/usr/lib/x86_64-linux-gnu/pkgconfig:${PREFIX}/usr/share/pkgconfig"
CARGO
echo "  .cargo/config.toml -> \$PREFIX"

cat <<EOF

Done. Build with:

    export PKG_CONFIG_PATH=$PREFIX/usr/lib/x86_64-linux-gnu/pkgconfig:$PREFIX/usr/share/pkgconfig
    export LD_LIBRARY_PATH=$PREFIX/usr/lib/x86_64-linux-gnu
    cargo build --release -p starx-browser
EOF
