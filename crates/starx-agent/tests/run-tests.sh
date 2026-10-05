#!/bin/bash
# Run the host-side harness against the built agent, inside a network
# namespace that has only loopback: nothing in here (agent, Firefox, the
# local web servers) can reach the internet, by construction.
#   wsl -d Ubuntu -- bash .../tests/run-tests.sh [section ...]
HERE="$(cd "$(dirname "$0")" && pwd)"
exec unshare --map-current-user --net --keep-caps bash -c '
  ip link set lo up || exit 1
  ip route get 1.1.1.1 >/dev/null 2>&1 && { echo "network namespace still has a route out; refusing to run"; exit 1; }
  exec python3 "$0"/harness.py "${@}"
' "$HERE" "$@"
