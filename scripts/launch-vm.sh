#!/bin/bash
set -e
CACHE="$HOME/.cache/starx/iso"
ISO_SRC="/mnt/c/Users/Stormblazer/Documents/Projects/Starx/dist/starx.iso"
mkdir -p "$CACHE"
if [ ! -f "$CACHE/starx.iso" ]; then cp -f "$ISO_SRC" "$CACHE/starx.iso"; fi

# Stop old
pkill -9 -f "qemu-system-x86_64.*starx" 2>/dev/null || true
sleep 1

LOG=/tmp/starx-vm.log
QMP=/tmp/starx-vm.qmp
OUT=/tmp/starx-qemu-stdout.log
rm -f "$LOG" "$QMP" "$OUT"

if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then
  echo "Using KVM"
  KVM=(-enable-kvm -cpu host)
else
  echo "Using TCG"
  KVM=(-cpu qemu64)
fi

# setsid so SIGHUP from WSL tool exit does not kill QEMU
# VNC on all interfaces so Windows can reach via WSL IP
setsid qemu-system-x86_64 \
  "${KVM[@]}" \
  -m 400M -smp 4 \
  -device virtio-gpu-pci \
  -cdrom "$CACHE/starx.iso" -boot d \
  -display none \
  -vnc 0.0.0.0:1 \
  -serial file:"$LOG" \
  -qmp unix:"$QMP",server,nowait \
  -name Starx \
  </dev/null >"$OUT" 2>&1 &

PID=$!
sleep 2
if ! kill -0 "$PID" 2>/dev/null; then
  # setsid may reparent; find by name
  PID=$(pgrep -n -f "qemu-system-x86_64.*starx.iso" || true)
fi
echo "PID=$PID"
if [ -z "$PID" ] || ! kill -0 "$PID" 2>/dev/null; then
  echo DEAD
  cat "$OUT"
  exit 1
fi
echo RUNNING
ss -ltnp | grep 5901 || true
hostname -I
echo "$PID" > /tmp/starx-vm.pid