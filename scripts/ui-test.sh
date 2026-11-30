#!/usr/bin/env bash
# Drive the desktop from a script and photograph the result.
#
#   ui-test.sh <shot.png> <url> [control message]...
#
# Waits for things to actually happen rather than sleeping a fixed time: the
# socket to appear, the window to map, the screenshot to be written. Fixed
# delays turned out to be the main source of failed test runs — a browser
# launched a second too early finds no display, and the whole run is wasted.

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SHOT="${1:?usage: ui-test.sh <shot.png> <url> [message]...}"
URL="${2:-}"
shift 2 || true

WORK="${STARX_WORK:-$HOME/.cache/starx}"
BIN="${CARGO_TARGET_DIR:-$WORK/target}/release"
LOG="$(dirname "$SHOT")"

export XDG_RUNTIME_DIR=/mnt/wslg/runtime-dir
export GALLIUM_DRIVER=d3d12
export LD_LIBRARY_PATH=/usr/lib/wsl/lib

# Anything still running owns the socket this run wants. Matched on the
# executable with a trailing glob, so a binary replaced by a rebuild — which
# shows up as "(deleted)" — is still recognised.
for p in /proc/[0-9]*; do
    exe=$(readlink "$p/exe" 2>/dev/null) || continue
    case "$exe" in */starx-compositor*|*/starx-shell*|*/starx-browser*)
        kill "${p#/proc/}" 2>/dev/null ;;
    esac
done

# A killed compositor leaves its socket files behind, and the next one then
# binds starx-2 while anything looking for "the" socket still finds starx-1 --
# a dead address that accepts messages and drops them. Clearing them first is
# what keeps consecutive runs from failing for no visible reason.
sleep 0.5
rm -f "$XDG_RUNTIME_DIR"/starx-* "$XDG_RUNTIME_DIR"/starxctl-* 2>/dev/null

rm -f "$SHOT"
WAYLAND_DISPLAY=wayland-0 timeout 180 "$BIN/starx-compositor" \
    --screenshot "$SHOT" 100000 > "$LOG/ui-compositor.log" 2>&1 &
COMP=$!

wait_for() {  # <file> <pattern> <seconds>
    for _ in $(seq 1 $(( $3 * 4 ))); do
        grep -aq "$2" "$1" 2>/dev/null && return 0
        sleep 0.25
    done
    return 1
}

wait_for "$LOG/ui-compositor.log" "WAYLAND_DISPLAY=starx-" 30 \
    || { echo "compositor never came up"; kill $COMP 2>/dev/null; exit 1; }
DISPLAY_NAME=$(grep -ao "starx-[0-9]*" "$LOG/ui-compositor.log" | head -1)
echo "compositor on $DISPLAY_NAME"

# The name is printed as soon as the socket is bound, but a client that
# connects in that same instant is refused and reports only "failed to
# initialize GTK", which looks like a browser fault rather than a race.
for _ in $(seq 1 40); do
    [ -S "$XDG_RUNTIME_DIR/$DISPLAY_NAME" ] && break
    sleep 0.25
done
sleep 1

if [ -n "$URL" ]; then
    # Firefox, and only if this machine has one.
    #
    # This used to run scripts/run-browser.sh, which existed to start
    # starx-browser on a development box where WebKit had been unpacked
    # rather than installed. starx-browser is gone -- the image ships Firefox
    # -- so the script went with it.
    #
    # Skipped rather than fatal when there is no Firefox here. This is a
    # development tool for the winit backend, the browser is the optional
    # second argument, and a machine set up by scripts/setup.sh does not
    # install one: `apt install firefox` on 24.04 gives a snap stub that
    # prints an error and exits, so setup deliberately does not ask for it.
    if command -v firefox >/dev/null 2>&1; then
        env -u DISPLAY WAYLAND_DISPLAY="$DISPLAY_NAME" \
            XDG_RUNTIME_DIR=/mnt/wslg/runtime-dir MOZ_ENABLE_WAYLAND=1 \
            firefox --new-instance "$URL" > "$LOG/ui-browser.log" 2>&1 &
        wait_for "$LOG/ui-compositor.log" "window mapped" 60 \
            || { echo "no window ever mapped"; kill $COMP 2>/dev/null; exit 1; }
        echo "window mapped"
        # Let the page finish arriving before anything is sent to it.
        sleep 4
    else
        echo "no firefox on this machine — skipping the browser step"
    fi
fi

for msg in "$@"; do
    python3 "$ROOT/scripts/starxctl.py" "$msg" || echo "control failed: $msg"
    sleep 0.6
done

# Ask for the picture once everything asked for has landed.
#
# Asked for more than once if need be: the request is a datagram, and a single
# dropped one used to fail the whole run with nothing to show for it.
sleep 2
for _ in 1 2 3 4 5; do
    python3 "$ROOT/scripts/starxctl.py" "screenshot $SHOT"
    for _ in $(seq 1 12); do
        [ -f "$SHOT" ] && break 2
        sleep 0.25
    done
done
kill -TERM $COMP 2>/dev/null

if [ -f "$SHOT" ]; then
    echo "wrote $SHOT"
else
    echo "no screenshot written"
    exit 1
fi
