# Starx Lite

Starx for Orbit's computer: the version of Starx that runs inside **orbitvm**
(`OrbitPC/vmm`), the virtual machine the Orbit AI bots share. One gigabyte of
RAM, one CPU, no graphics card, no network card -- and a desktop, Firefox, and
a desktop per bot on top of it.

```sh
bash lite/build-lite.sh            # everything (about 90 s once the kernel is built)
bash lite/build-lite.sh --quick    # after changing init, the compositor/shell or lite/rootfs/overlay
```

Nothing is downloaded. It is built from what the normal Starx build already
left on this machine: the Linux 6.12 source, the ISO's Ubuntu root filesystem
(with Firefox in it), and the Rust crates in the cargo cache. No root needed.

The results go to `OrbitPC/guest/lite/`: `vmlinuz`, `initrd.img`,
`starx-lite.sqfs`, `VERSION`, `build-info.txt`.

## What is in it

| Piece | What it is |
|---|---|
| `kernel/starx-lite.config` | The kernel: 6.12, everything built in, only what orbitvm has (serial, virtio disks, keyboard, tablet and console, the simple framebuffer). 4.5 MB. Built from a copy of the source, so the normal Starx kernel is untouched. |
| `crates/starx-init` | The first program, twice. In the 320 KB initrd it finds the system disk, gets the data disk ready and builds the root (`early.rs`); then it is PID 1 for the running machine (`lite.rs`). |
| `rootfs/` | How the root filesystem is cut from the ISO's: `keep.txt` (what Lite is for), `drop.txt` (what goes even if something asks for it), `delete.txt`, and `prune.py`, which works out everything else and then proves every program left still finds its libraries. `overlay/` is Lite's own files: branding, Firefox's settings, the start page. |
| `test/` | `boot.ps1` boots it in orbitvm hidden and keeps the serial log; the `.script` files drive the serial shell; `shot-during.ps1` takes screenshots through orbitvm's control pipe; `new-sparse-disk.ps1` makes a test data disk. |

## Changes outside lite/

- `crates/starx-init`: the two Lite stages (committed with lite/).
- `crates/starx-compositor` and `crates/starx-shell`: named desktops
  (`STARX_DESKTOPS`, the `desktops` verb, `workspace <name>`, the desktop
  chip by the clock), the punch-hole island off by default on Lite (it sat
  over a browser's first tab), and a check that the screen is really showing
  the desktop after a restart. Those files also carry other uncommitted work,
  so these changes are kept as `patches/*.patch` as well; `build-lite.sh`
  warns if they have gone missing (`git apply lite/patches/<name>.patch`).
- `scripts/starxctl.py`: answers when run as root against another user's
  desktop (the reply socket is handed to the desktop's owner).

## The two disks

- **System disk** (`/dev/vda`, read-only): `starx-lite.sqfs`.
- **Data disk** (`/dev/vdb`, 60 GB sparse): everything that changes. If its
  first MiB is all zeros it is new, and gets an ext4 filesystem labelled
  `orbit-data`. **A disk with anything at all on it is never formatted** --
  the machine runs with changes in memory instead and says why.
  On it: `system/` (the writable layer over the image: changes to the system
  persist) and `home/` (people's files, kept apart so `starx.reset=system`
  never touches them).

## No systemd

PID 1 is `starx-init`. It mounts what needs mounting, turns on 512 MB of
compressed swap in RAM (zram), and runs six things, restarting any that
crash: `udevd` (libinput needs it), `seatd` (gives the desktop the screen and
input without being root), the session bus, the desktop (`starx-compositor
--drm`, which starts `starx-shell`), Firefox (with Marionette on port 2828),
and `starx-agent` on the Orbit link (`/dev/hvc0`). Their output is in
`/var/log/starx-lite/`. Power-off ends with a write to port `0xF4`, which is
how orbitvm learns the machine is off.

That is the whole reason the idle desktop uses 125 MB instead of the ISO's
400.

## Kernel command line

`starx.lite=1` (required) `starx.data=/dev/vdb` `starx.desktops=Ace,Nova,...`
`starx.tz=Area/City` (or `starx.tzoffset=<minutes>`) `starx.zram=<MB>`
`starx.reset=system` `starx.nobrowser=1` `starx.debug=1` (service logs on the
serial line) `starx.shell=1` (a root shell on the serial line -- for tests).

## Firefox

`/opt/firefox`, Orbit's profile at `~/.local/share/starx-lite/firefox`, its
settings re-laid from `overlay/usr/share/starx-lite/firefox-profile/user.js`
at every start: one content process, software rendering, the proxy on
127.0.0.1:3128 for everything, nothing phoning home. One thing is
deliberately left alone: Firefox's Terms of Use on first run. Firefox's own
automation settings would skip them, so those are turned off
(`remote.prefs.recommended=false`); agreeing is for the person who owns the
machine.
