#!/bin/sh
# Checks iso/starx-machine-generator without booting: what it writes for an
# ordinary boot (nothing) and for an agent's machine.
#   sh iso/test-starx-machine.sh
set -u
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d) || exit 1
trap 'rm -rf "${tmp:?}"' EXIT
pass=0 fail=0
ok() { if eval "$2"; then pass=$((pass + 1)); else fail=$((fail + 1)); echo "FAIL $1"; fi; }
gen() { # name, command line
    mkdir -p "$tmp/$1/n" "$tmp/$1/e"
    echo "$2" > "$tmp/$1/cmdline"
    STARX_GEN_CMDLINE="$tmp/$1/cmdline" sh "$here/starx-machine-generator" "$tmp/$1/n" "$tmp/$1/e" "$tmp/$1/n"
}
gen plain  "console=ttyS0 loglevel=4"
gen near   "starx.machine=10 xstarx.machine=1"
gen normal "console=ttyS0 starx.machine=1 loglevel=4"
gen alone  "starx.machine=1"
ok "an ordinary boot is left alone"            '[ -z "$(find "$tmp/plain/n" "$tmp/plain/e" -mindepth 1)" ]'
ok "a similar word does not switch it on"      '[ -z "$(find "$tmp/near/n" "$tmp/near/e" -mindepth 1)" ]'
ok "a machine gets its swap disk"              'grep -q "swapon --discard /dev/disk/by-id/virtio-starx-swap" "$tmp/normal/n/starx-machine-swap.service"'
ok "and the swap unit is wanted at boot"       '[ -e "$tmp/normal/n/sysinit.target.wants/starx-machine-swap.service" ]'
ok "no login prompt on the agent link"         '[ "$(readlink "$tmp/normal/e/serial-getty@hvc0.service")" = /dev/null ]'
ok "the option may be the only word"           '[ -e "$tmp/alone/n/starx-machine-swap.service" ]'
ok "the desktop may be paged out"              'grep -qx "MemorySwapMax=infinity" "$tmp/normal/n/user-1000.slice.d/zz-starx-machine.conf"'
ok "in the slice section, not a service one"   'grep -qx "\[Slice\]" "$tmp/normal/n/user-1000.slice.d/zz-starx-machine.conf"'
ok "and for starx.service too"                 'grep -qx "\[Service\]" "$tmp/normal/n/starx.service.d/zz-starx-machine.conf"'
ok "its drop-in sorts after the image's"       '[ "$(printf "%s\n" zz-starx-machine.conf starx-memory.conf | LC_ALL=C sort | tail -1)" = zz-starx-machine.conf ]'
echo "$pass passed, $fail failed"
[ "$fail" = 0 ] && [ "$pass" = 10 ]
