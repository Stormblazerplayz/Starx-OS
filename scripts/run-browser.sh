#!/usr/bin/env bash
#
# DEAD. starx-browser is no longer built or shipped — the image has Firefox,
# and `crates/starx-browser` is excluded from the workspace. Nothing calls
# this any more; `scripts/ui-test.sh` used to and now starts Firefox directly.
#
# Kept rather than deleted because the namespace trick below is the only
# written-down way to run a WebKit program against an unpacked-not-installed
# library tree, and that is worth more than the browser it was for.
#
# Run starx-browser on a machine where WebKit was unpacked rather than installed.
#
# WebKit runs its network, GPU and page work in separate processes and hard-codes
# where to find them: /usr/lib/x86_64-linux-gnu/webkit2gtk-4.1. Older versions
# honoured WEBKIT_EXEC_PATH; 2.52 does not — the variable is not in the library
# at all. So the path has to exist.
#
# It cannot be created here without root, and this project does not use root. A
# user namespace can, though: overlay the library directory with an upper layer
# holding one symlink to the unpacked copy. Nothing outside the namespace
# changes, and the browser's child processes inherit it.
#
# On the ISO WebKit is an ordinary package, the directory is real, and this
# script hands straight over.
set -euo pipefail

PREFIX="$HOME/.local/prefix"
BIN="${STARX_BROWSER_BIN:-$HOME/.cache/starx/target/release/starx-browser}"
SYSDIR=/usr/lib/x86_64-linux-gnu
HELPERS="$PREFIX$SYSDIR/webkit2gtk-4.1"

[ -x "$BIN" ] || { echo "no browser at $BIN — cargo build --release -p starx-browser" >&2; exit 1; }

# libproxy dlopens its backend by bare name, expecting it at the path it was
# built for. Unpacked under a prefix it is somewhere else entirely, so name that
# directory too -- otherwise every launch complains that it cannot load
# libpxbackend-1.0.so. Only development is affected: on the installed system the
# library sits where it expects to.
export LD_LIBRARY_PATH="$PREFIX$SYSDIR:$PREFIX$SYSDIR/libproxy${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export GDK_BACKEND=wayland

# TLS is a GIO module, not part of glib. glib-networking ships libgiognutls.so,
# GIO only looks in the system module directory, and ours is in the prefix — so
# without this every https:// page fails with "TLS support is not available".
export GIO_EXTRA_MODULES="$PREFIX$SYSDIR/gio/modules${GIO_EXTRA_MODULES:+:$GIO_EXTRA_MODULES}"

if [ -d "$SYSDIR/webkit2gtk-4.1" ]; then
    exec "$BIN" "$@"
fi

if [ ! -d "$HELPERS" ]; then
    echo "WebKit helpers not found at $HELPERS — run scripts/browser-deps.sh" >&2
    exit 1
fi

OVL=$(mktemp -d)
mkdir -p "$OVL/upper" "$OVL/work"
# A symlink rather than a copy: the helpers are 40 MB and this runs every launch.
ln -s "$HELPERS" "$OVL/upper/webkit2gtk-4.1"

# Not exec'd, and the inner shell does not exec the browser either: both
# would skip the cleanup below, which is why every launch used to leave a
# temporary directory behind for good.
unshare -r -m -- bash -c '
    mount -t overlay overlay \
        -o "lowerdir=$1,upperdir=$2/upper,workdir=$2/work" "$1" || {
        echo "could not overlay $1" >&2
        exit 1
    }
    shift 2
    "$@"
' _ "$SYSDIR" "$OVL" "$BIN" "$@"
rc=$?

rm -rf "$OVL"
exit $rc
