#!/bin/bash
set -e
PID=$(pgrep -f "qemu-system-x86_64.*starx.iso" | head -1)
echo "qemu pid=$PID"
for i in $(seq 1 18); do
  sleep 10
  if [ -n "$PID" ] && ! kill -0 "$PID" 2>/dev/null; then echo QEMU_DEAD; cat /tmp/starx-qemu-stdout.log; exit 1; fi
  lines=$(wc -l < /tmp/starx-vm.log 2>/dev/null || echo 0)
  tail=$(tail -c 500 /tmp/starx-vm.log 2>/dev/null | tr "\r" "\n" | tail -6)
  echo "t=$((i*10))s lines=$lines"
  echo "$tail" | sed "s/^/  /"
  if echo "$tail" | grep -qiE "login:|starx@|Reached target Graphical|wayland|starx-shell"; then
    echo BOOT_HINT
    break
  fi
done
hostname -I
ss -ltnp | grep 5901 || true