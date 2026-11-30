#!/bin/sh
# test-starx-tz.sh [script] -- every rule of iso/starx-tz, against a throwaway tree.
#   sh iso/test-starx-tz.sh                 the script as shipped
#   sh iso/test-starx-tz.sh /tmp/broken     a copy with something changed: some case here must fail
# Run it with the image's own shell (dash, /bin/sh), which is what systemd runs the script with.
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
S=${1:-$HERE/starx-tz}
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
n=0
fail=0

fresh() {
    rm -rf "$T/root"
    mkdir -p "$T/root/etc"
    for z in UTC Etc/UTC Etc/GMT+4 Etc/GMT-5 Etc/GMT-14 America/New_York America/Chicago Europe/London; do
        mkdir -p "$T/root/usr/share/zoneinfo/$(dirname "$z")"
        : > "$T/root/usr/share/zoneinfo/$z"
    done
    # what the image ships
    ln -s /usr/share/zoneinfo/Etc/UTC "$T/root/etc/localtime"
    # a file for a name that climbs out of zoneinfo to land on: without it, that case would pass with the guard gone
    : > "$T/root/etc/passwd"
}
run() {
    printf '%s\n' "$1" > "$T/cmdline"
    out=$(STARX_TZ_ROOT="$T/root" STARX_TZ_CMDLINE="$T/cmdline" sh "$S" 2>&1)
    rc=$?
}
link() { readlink "$T/root/etc/localtime" 2>/dev/null || echo '(none)'; }
file() { cat "$T/root/$1" 2>/dev/null || echo '(none)'; }
check() {
    n=$((n + 1))
    if [ "$2" = "$3" ]; then
        echo "ok   $1"
    else
        echo "FAIL $1: got '$2', want '$3'"
        fail=$((fail + 1))
    fi
}
says() { case "$out" in *"$1"*) echo yes ;; *) echo "no: $out" ;; esac; }

NY='BOOT_IMAGE=/vmlinuz quiet starx.tz=America/New_York starx.tzoffset=-240 starx.lock=open'

fresh; run "$NY"
check 'host zone over the image UTC: exit 0' "$rc" 0
check 'host zone over the image UTC: the link' "$(link)" /usr/share/zoneinfo/America/New_York
check 'host zone over the image UTC: /etc/timezone' "$(file etc/timezone)" America/New_York
check 'host zone over the image UTC: remembered' "$(file var/lib/starx/tz-from-host)" America/New_York

run "$NY"
check 'second boot, same zone: nothing to do' "$(says 'already America/New_York')" yes
check 'second boot, same zone: the link' "$(link)" /usr/share/zoneinfo/America/New_York

ln -sfn ../usr/share/zoneinfo/Europe/London "$T/root/etc/localtime"
run "$NY"
check 'a zone picked in Settings wins: exit 0' "$rc" 0
check 'a zone picked in Settings wins: the link' "$(link)" ../usr/share/zoneinfo/Europe/London
check 'a zone picked in Settings wins: says so' "$(says 'chosen on this machine')" yes

fresh; run "$NY"; run 'starx.tz=America/Chicago starx.tzoffset=-300'
check 'the host moved: follows it' "$(link)" /usr/share/zoneinfo/America/Chicago
check 'the host moved: remembered' "$(file var/lib/starx/tz-from-host)" America/Chicago

fresh; run 'starx.tzoffset=-240'
check 'offset only, UTC-4: the POSIX sign' "$(link)" /usr/share/zoneinfo/Etc/GMT+4
fresh; run 'starx.tzoffset=300'
check 'offset only, UTC+5: the POSIX sign' "$(link)" /usr/share/zoneinfo/Etc/GMT-5
fresh; run 'starx.tzoffset=840'
check 'offset only, UTC+14: the far edge' "$(link)" /usr/share/zoneinfo/Etc/GMT-14
fresh; run 'starx.tzoffset=0'
check 'offset only, zero: UTC' "$(link)" /usr/share/zoneinfo/UTC

fresh; run 'starx.tzoffset=330'
check 'half-hour offset has no Etc zone: unchanged' "$(link)" /usr/share/zoneinfo/Etc/UTC
check 'half-hour offset has no Etc zone: nothing remembered' "$(file var/lib/starx/tz-from-host)" '(none)'
fresh; run 'starx.tzoffset=-900'
check 'offset past 14 hours: unchanged' "$(link)" /usr/share/zoneinfo/Etc/UTC
fresh; run 'starx.tzoffset=-'
check 'a bare minus: exit 0' "$rc" 0
check 'a bare minus: unchanged' "$(link)" /usr/share/zoneinfo/Etc/UTC
fresh; run 'starx.tzoffset=--60'
check 'two minus signs: unchanged' "$(link)" /usr/share/zoneinfo/Etc/UTC
fresh; run 'starx.tzoffset=4x'
check 'not a number: unchanged' "$(link)" /usr/share/zoneinfo/Etc/UTC

fresh; run 'starx.tz=../../../etc/passwd starx.tzoffset=-240'
check 'a name that climbs out is refused, the offset used' "$(link)" /usr/share/zoneinfo/Etc/GMT+4
fresh; run 'starx.tz=/etc/passwd'
check 'an absolute name is refused' "$(link)" /usr/share/zoneinfo/Etc/UTC
fresh; run 'starx.tz=Mars/Olympus_Mons'
check 'a zone that does not exist is refused' "$(link)" /usr/share/zoneinfo/Etc/UTC

fresh; run 'BOOT_IMAGE=/vmlinuz quiet'
check 'no zone on the command line: exit 0' "$rc" 0
check 'no zone on the command line: unchanged' "$(link)" /usr/share/zoneinfo/Etc/UTC
check 'no zone on the command line: says so' "$(says 'no zone from the host')" yes

fresh; rm "$T/root/etc/localtime"; run "$NY"
check 'no /etc/localtime at all: written' "$(link)" /usr/share/zoneinfo/America/New_York

echo "$((n - fail)) of $n passed"
[ "$fail" -eq 0 ]
