#!/bin/bash
PID=$(cat /tmp/starx-vm.pid 2>/dev/null || true)
for i in $(seq 1 24); do
  sleep 15
  if [ -n "$PID" ] && ! kill -0 "$PID" 2>/dev/null; then
    echo "DEAD at t=$((i*15))" >> /tmp/starx-bootwait.log
    exit 1
  fi
  echo "t=$((i*15))s" >> /tmp/starx-bootwait.log
  tail -c 200 /tmp/starx-vm.log 2>/dev/null | tr '\r' '\n' | tail -3 >> /tmp/starx-bootwait.log
  if python3 /mnt/c/Users/Stormblazer/Documents/Projects/Starx/scripts/qmp-screendump.py >> /tmp/starx-bootwait.log 2>&1; then
    PPM=/mnt/c/Users/Stormblazer/Documents/Projects/Starx/dist/vm-screendump.ppm
    if [ -f "$PPM" ] && [ "$(stat -c%s "$PPM")" -gt 10000 ]; then
      python3 - <<'PY' >> /tmp/starx-bootwait.log 2>&1
from pathlib import Path
try:
    from PIL import Image
    p = Path("/mnt/c/Users/Stormblazer/Documents/Projects/Starx/dist/vm-screendump.ppm")
    Image.open(p).save(str(p.with_suffix(".png")))
    print("png written", p.with_suffix(".png"), p.with_suffix(".png").stat().st_size)
except Exception as e:
    print("png convert failed", e)
PY
      echo DONE >> /tmp/starx-bootwait.log
      exit 0
    fi
  fi
done
echo TIMEOUT >> /tmp/starx-bootwait.log