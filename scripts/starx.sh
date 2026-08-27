#!/usr/bin/env bash
# start | stop | status for the Starx dev session.
#
# Everything here identifies processes by their executable via /proc/PID/exe,
# never by command line. pgrep -f and pkill -f match this script's own
# arguments, which repeatedly killed the wrong process and — worse — silently
# left old compositors running, so two desktops ended up drawing to one screen.
set -u

RUNTIME=/mnt/wslg/runtime-dir

pids() {
    for proc in /proc/[0-9]*; do
        exe=$(readlink "$proc/exe" 2>/dev/null) || continue
        case "$exe" in
            # The trailing glob matters: rebuilding replaces the binary, and
            # /proc/PID/exe then reads ".../starx-compositor (deleted)". Without
            # it every rebuild orphaned the running compositor, and they stacked
            # up drawing over each other.
            */starx-compositor* | */starx-shell*) echo "${proc#/proc/}" ;;
        esac
    done
}

stop() {
    local p
    for p in $(pids); do kill -TERM "$p" 2>/dev/null; done
    sleep 2
    for p in $(pids); do kill -KILL "$p" 2>/dev/null; done
    sleep 1
    # A crashed run leaves its socket behind and the next start picks a new
    # name, which is how two desktops end up side by side.
    rm -f "$RUNTIME"/starx-* 2>/dev/null
}

status() {
    local n
    n=$(pids | wc -l)
    echo "starx processes: $n"
    for p in $(pids); do
        printf '  %s  %s\n' "$p" "$(readlink "/proc/$p/exe" | xargs basename)"
    done
}

case "${1:-status}" in
    stop) stop; status ;;
    status) status ;;
    start)
        stop
        export XDG_RUNTIME_DIR="$RUNTIME" WAYLAND_DISPLAY=wayland-0
        # The GPU: /dev/dxg through WSL's D3D12 stack, rather than llvmpipe.
        export GALLIUM_DRIVER=d3d12
        export LD_LIBRARY_PATH="/usr/lib/wsl/lib:$HOME/.local/prefix/usr/lib/x86_64-linux-gnu"
        exec "$HOME/.cache/starx/target/release/starx-compositor"
        ;;
    *) echo "usage: $0 {start|stop|status}" >&2; exit 2 ;;
esac
