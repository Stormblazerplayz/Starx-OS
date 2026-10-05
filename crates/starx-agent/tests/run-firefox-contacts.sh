#!/bin/bash
# Find out what Starx Lite's Firefox reaches for by itself (see
# firefox-contacts.py). Uses a private copy of Firefox 155 from the cached
# tarball, with guest-image's policies.json, inside a network namespace that
# has only loopback - nothing can leave this machine.
#   wsl -d Ubuntu -- bash .../tests/run-firefox-contacts.sh [seconds] [extra-prefs.js]
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../../.." && pwd)"
FF=~/.cache/starx/agent-test/firefox
if [ ! -x "$FF/firefox" ]; then
  mkdir -p ~/.cache/starx/agent-test
  tar -xJf ~/.cache/starx/iso/firefox-linux64.tar.xz -C ~/.cache/starx/agent-test
fi
mkdir -p "$FF/distribution"
cp "$REPO/lite/rootfs/overlay/opt/firefox/distribution/policies.json" "$FF/distribution/policies.json"
USERJS="$REPO/lite/rootfs/overlay/usr/share/starx-lite/firefox-profile/user.js"
exec unshare --map-current-user --net --keep-caps bash -c '
  ip link set lo up || exit 1
  ip route get 1.1.1.1 >/dev/null 2>&1 && { echo "network namespace still has a route out; refusing to run"; exit 1; }
  exec python3 "$0"/firefox-contacts.py "$1" "$2" "$3" "$4"
' "$HERE" "$FF" "$USERJS" "${1:-120}" "${2:-}"
