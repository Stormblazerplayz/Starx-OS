#!/usr/bin/env bash
# Builds and runs the Starx compositor as a window under WSLg.
#
#   Quit:  Esc, or close the window
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

case "$ROOT" in
    /mnt/*) WORK="$HOME/.cache/starx" ;;
    *)      WORK="$ROOT" ;;
esac
export CARGO_TARGET_DIR="$WORK/target"

# shellcheck disable=SC1091
[ -f "$HOME/.cargo/env" ] && source "$HOME/.cargo/env"

# WSL exposes the GPU through /dev/dxg, not /dev/dri — Mesa's usual autodetection
# finds nothing and falls back to a dead software device. These point it at the
# D3D12 gallium driver instead:
#
#   GALLIUM_DRIVER   use d3d12_dri.so rather than probing /dev/dri
#   LD_LIBRARY_PATH  where WSL keeps libd3d12core.so
export GALLIUM_DRIVER=d3d12
export LD_LIBRARY_PATH="/usr/lib/wsl/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

if [ ! -e /dev/dxg ]; then
    echo "warning: /dev/dxg missing — no GPU passthrough, this will fail" >&2
fi

printf '\n\033[1;36m>> Building compositor\033[0m\n'
cargo build --release -p starx-compositor --manifest-path "$ROOT/Cargo.toml"

printf '\n\033[1;36m>> Starting Starx — close the window to quit\033[0m\n\n'
exec "$CARGO_TARGET_DIR/release/starx-compositor"
