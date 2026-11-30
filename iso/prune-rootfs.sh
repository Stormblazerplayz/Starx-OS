#!/usr/bin/env bash
# Take back off the tree what no longer belongs on it.
#
# The rootfs is built once and reused. That is what makes a rebuild take two
# minutes instead of twenty, and it is also the reason deleting a package from
# build-rootfs.sh does not delete it from the image: dpkg was told to install
# it on some earlier run, and nothing has ever told dpkg otherwise. The files
# stay, the status database still lists them as installed, and every check that
# asks "is it there?" answers yes.
#
# That is not theoretical. It shipped:
#
#   * epiphany and two complete WebKit engines -- 255 MB -- for months after
#     the browser they were for stopped being built. `vm-test.py apps` was
#     asserting epiphany was present the whole time, so the one check that
#     could have noticed was instead holding it in place.
#   * the GTK4 stack (gtk4, libadwaita, granite, portal-gtk4), 77 MB, which
#     only epiphany ever linked -- everything else on this image is GTK3.
#   * a second, older kernel. This one was not merely wasted space:
#     build-iso.sh picked the kernel with `ls | head -1`, and `ls` sorts
#     6.8.0-138 ahead of 6.8.0-139, so the ISO booted the stale one while
#     dpkg's own dependency said otherwise.
#
# So removal is explicit and lives here, next to the list that adds things.
# Sourced by build-rootfs.sh with TREE already set.

# Packages to take off, by name, with the reason kept beside them. Purge, not
# remove: the config files are as much dead weight as the binaries, and a
# half-removed package is a worse state than either.
#
# Order matters only in that dpkg complains about breaking dependencies; the
# leaves come first so it does not have to be told twice.
PRUNE="
epiphany-browser
epiphany-browser-data
libwebkit2gtk-4.1-0:amd64
libwebkitgtk-6.0-4:amd64
libjavascriptcoregtk-4.1-0:amd64
libjavascriptcoregtk-6.0-1:amd64
libadwaita-1-0:amd64
libgranite-7-7:amd64
libgranite-7-common
libportal-gtk4-1:amd64
libgtk-4-1:amd64
libgtk-4-common
gstreamer1.0-libav:amd64
gstreamer1.0-plugins-good:amd64
gstreamer1.0-plugins-base:amd64
libgstreamer-plugins-good1.0-0:amd64
libgstreamer-gl1.0-0:amd64
"
# The plugin packages stay in that list. The two libraries do not: WebKit in
# starx-browser NEEDs libgstreamer-1.0.so.0 and libgstbase-1.0.so.0, so
# libgstreamer1.0-0 and libgstreamer-plugins-base1.0-0 are in PACKAGES and must
# not be purged here. plugins-good, the plugins-base plugin package, libav and
# the GL helper are still unused at startup. mpv plays through ffmpeg.

say "Pruning packages the image no longer wants"

# Ask before telling: dpkg errors on a package that is not installed, and the
# steady state here is that none of them are. A prune that prints a page of
# errors every build is a prune nobody reads.
GONE=
for p in $PRUNE; do
    if dpkg --root="$TREE" -s "$p" 2>/dev/null | grep -q "^Status:.*installed"; then
        GONE="$GONE $p"
    fi
done

if [ -n "$GONE" ]; then
    BEFORE=$(du -sm "$TREE" | cut -f1)
    # --force-all because this is a tree the build user does not own and whose
    # maintainer scripts cannot run against it; --no-triggers because there is
    # no running system here for a trigger to mean anything to.
    dpkg --root="$TREE" --purge --force-all --no-triggers $GONE 2>&1 \
        | grep -v "could not open log" || true
    AFTER=$(du -sm "$TREE" | cut -f1)
    echo "  removed$GONE"
    echo "  $((BEFORE - AFTER)) MB freed"
else
    echo "  nothing to remove"
fi

# ------------------------------------------------------------ stale kernels
# One kernel, and the one the metapackage actually asks for.
#
# `linux-image-virtual` names its kernel in Depends, so that is the authority
# rather than whatever happens to be newest on disk -- if the two disagree it
# is the metapackage that decides what the initramfs and the modules were
# built against.
say "Checking for stale kernels"
WANT=$(dpkg --root="$TREE" -s linux-image-virtual 2>/dev/null \
    | sed -n 's/^Depends: *\(linux-image-[0-9][^ ,]*\).*/\1/p' | head -1)
if [ -z "$WANT" ]; then
    # No metapackage to ask: fall back to the newest by version, which is at
    # least deterministic. Never `head -1` -- that is the bug this replaces.
    WANT=$(ls "$TREE"/boot/vmlinuz-* 2>/dev/null | sed 's|.*/vmlinuz-|linux-image-|' \
        | sort -V | tail -1)
fi
KEEP=${WANT#linux-image-}
echo "  keeping $KEEP"

for v in $(ls "$TREE"/boot/vmlinuz-* 2>/dev/null | sed 's|.*/vmlinuz-||'); do
    [ "$v" = "$KEEP" ] && continue
    echo "  removing stale kernel $v"
    dpkg --root="$TREE" --purge --force-all --no-triggers \
        "linux-image-$v" "linux-modules-$v" 2>&1 | grep -v "could not open log" || true
    # dpkg leaves the directory behind when depmod's generated files are in it,
    # and those are not owned by any package.
    rm -rf "$TREE/usr/lib/modules/$v" "$TREE/boot/vmlinuz-$v" \
           "$TREE/boot/System.map-$v" "$TREE/boot/config-$v"
done

N=$(ls "$TREE"/boot/vmlinuz-* 2>/dev/null | grep -c .)
[ "$N" = 1 ] || echo "  WARNING: $N kernels in /boot, expected 1"

# ------------------------------------------------------- nothing is broken
# Every program still has every library it names.
#
# This is the check that makes the list above safe to add to. A purge that
# takes one library too many does not fail: dpkg is being run with
# --force-all against a tree it does not own, so it removes what it is told
# and says nothing. The program then starts on a booted machine and dies with
# "error while loading shared libraries", which is a long way from here.
#
# `ldd` is not usable for this. It resolves against the *host's* libraries,
# not the tree's, so run from the build machine it reported 32 missing
# libraries for mpv on a tree where mpv was perfectly intact. The NEEDED
# entries have to be looked up inside the tree.
#
# By file name anywhere in the tree, not by search path. Plenty of these live
# in a private directory found through RUNPATH rather than on the loader's
# path -- `libsystemd-shared-255.so` is in /usr/lib/systemd, `libsudo_util` in
# /usr/libexec/sudo, `libpulsecommon` in a pulseaudio subdirectory. Checking
# three standard directories called all of those missing, which is 60-odd
# false alarms and a check nobody would keep. This is looser than the loader
# and that is the right trade: the question here is "did a purge delete a
# library something still needs", and a deleted library has no name anywhere.
say "Checking every program still has its libraries"
LIBS="$OUT/tree-libs.txt"
find "$TREE" -name '*.so' -o -name '*.so.*' 2>/dev/null \
    | sed 's|.*/||' | sort -u > "$LIBS"
BROKEN=0
for f in "$TREE"/usr/bin/* "$TREE"/usr/sbin/* "$TREE"/usr/libexec/* \
         "$TREE"/opt/firefox/firefox "$TREE"/usr/lib/x86_64-linux-gnu/*.so*; do
    # Real files only. A symlink inside the tree with an absolute target --
    # /usr/bin/awk -> /etc/alternatives/awk is the usual one -- resolves
    # against the *host's* root when it is read from outside the tree, so
    # following it asks about the build machine's gawk rather than the
    # image's mawk. It reported libsigsegv and libmpfr missing for exactly
    # that reason. Whatever a symlink points at is a real file in this loop
    # already, so nothing is lost by skipping them.
    [ -f "$f" ] && [ ! -L "$f" ] || continue
    for n in $(objdump -p "$f" 2>/dev/null | awk '/NEEDED/{print $2}'); do
        grep -qxF "$n" "$LIBS" && continue
        echo "  ${f#$TREE} needs $n, which is nowhere on the image"
        BROKEN=$((BROKEN + 1))
    done
done
if [ "$BROKEN" = 0 ]; then
    echo "  nothing is missing a library"
else
    echo "  $BROKEN missing — something here cannot start" >&2
    exit 1
fi

# ------------------------------------------------------ and the plug-ins
# The check above reads what a binary *names*. It says nothing about what a
# binary *looks up*, and that is the half a purge is most likely to break:
# gdk-pixbuf finds its image loaders through a cache file, GIO finds its TLS
# and proxy modules the same way, and neither is a NEEDED entry anywhere.
#
# A stale cache does not fail loudly. gdk-pixbuf with a missing loader renders
# a broken-image triangle -- which is exactly what this image did once before,
# when librsvg2-common was left out and every Adwaita icon disappeared.
say "Checking the module caches still point at files"
STALE=0
for C in $(find "$TREE/usr/lib" -name loaders.cache -o -name giomodule.cache 2>/dev/null); do
    listed=0
    for so in $(grep -ohE '"[^"]*\.so"' "$C" 2>/dev/null | tr -d '"'); do
        listed=$((listed + 1))
        case "$so" in
            /*) p="$TREE$so" ;;
            *)  p="$(dirname "$C")/$so" ;;
        esac
        [ -e "$p" ] || { echo "  ${C#$TREE} names $so, which is gone"; STALE=$((STALE + 1)); }
    done
    # A cache in a directory with no modules left in it is a package's
    # leftovers: the .so files went with the purge and the cache did not,
    # because no package owns a generated file.
    if [ "$listed" = 0 ] && [ -z "$(ls "$(dirname "$C")"/*.so 2>/dev/null)" ]; then
        echo "  ${C#$TREE} lists nothing and has no modules beside it — removing"
        rm -f "$C"
        rmdir -p "$(dirname "$C")" 2>/dev/null || true
    fi
done
[ "$STALE" = 0 ] && echo "  every module the caches name is present" \
    || { echo "  $STALE stale entries" >&2; exit 1; }

# ------------------------------------------------------- what nothing wants
# A report, not an action.
#
# Everything above is a name somebody chose. This is the general case: walk
# Depends and Pre-Depends out from the explicit package list plus the base
# system, and print what that never reaches. It is how the WebKit engines were
# found, and it will find the next one.
#
# It deliberately does not delete. Run against the tree that shipped, it called
# the running kernel unreachable -- linux-image-virtual depends on a versioned
# name whose chain it could not follow -- and a prune that trusts it would have
# produced an image that does not boot. Deciding is a person's job; noticing is
# this script's.
say "Packages nothing asks for"
python3 "$(dirname "${BASH_SOURCE[0]}")/unreachable.py" "$TREE" "$PKG_LIST" \
    2>/dev/null || echo "  (report unavailable)"
