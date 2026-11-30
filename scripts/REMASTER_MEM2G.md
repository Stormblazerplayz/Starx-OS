# ISO remaster — MemoryHigh=2G / MemoryMax=4G

## Status (2026-09-25 ~02:46 ET)

**Sources correct:**
- `iso/starx.service` — `MemoryHigh=2G` / `MemoryMax=4G` (unchanged, was already baked)
- `iso/build-iso.sh` — installs that unit, plus `user-1000.slice.d/starx-memory.conf` with the same numbers (slice is what actually binds; see comments in starx.service)
- Cached rootfs `~/.cache/starx/iso/rootfs` synced to 2G/4G (service + slice drop-in)

**ISO remaster:** NOT run this turn. Avoided WSL permission death-spiral and a long squash/xorriso while VB Starx is live.

## One-command resume (WSL Ubuntu)

```bash
bash /mnt/c/Users/Stormblazer/Documents/Projects/Starx/scripts/remaster-mem2g.sh
```

Writes a dated `dist/starx-mem2g-YYYYMMDD.iso` from `~/.cache/starx/iso/starx.iso`, and refreshes `dist/starx.iso` only if nothing has it open.

## Blocker / damage note

An accidental PowerShell `Set-Content` on `iso/build-iso.sh` truncated the **uncommitted evolved** (~1600-line) script. Recovered HEAD (~365-line) version via `git checkout`. Local history / other machines had no copy. The MemoryHigh graft above was re-applied on HEAD. Other ISO features that lived only in the evolved uncommitted script are **not** restored — check with whoever last expanded build-iso.sh before relying on remaster for non-memory work.
