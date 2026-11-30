# Starx Lite

Starx for Orbit's computer: the version of Starx that runs inside **orbitvm**
(`OrbitPC/vmm`), the virtual machine the Orbit AI bots share. One gigabyte of
RAM, one CPU, no graphics card, no network card -- and a desktop, Firefox, and
a desktop per bot on top of it.

**Starx Lite is only for the bots** (Storm, 2026-10-06: "Starx lite should only
be for the bots"). It is Orbit's computer and nothing else. A person's own Starx
machine -- his apps, an app installer, Claude Desktop, an account of his own --
does not run on this image and does not get built into it. `scripts/starx-app`
(the installer for people's machines) is deliberately not in here.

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
  over a browser's first tab), a check that the screen is really showing
  the desktop after a restart, and the clipboard verbs (`clipboard`,
  `clipboard set <text>`) that starx-agent's `clipboard.get`/`clipboard.set`
  use -- the image has no wl-clipboard and does not need one. Those files also carry other uncommitted work,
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
serial line) `starx.shell=1` (a root shell on the serial line -- for tests)
`starx.noagent=1` (no starx-agent: the Orbit link stays idle -- for tests)
`starx.trim=<seconds>` (when the first data-disk trim runs; default 300, then
daily; 0 = never). `starx.lock=open` makes the screen lock after ten idle
minutes with a button instead of a password (Enter or a click opens it); the
default on Lite is that it only blanks, because a lock screen in front of a
bot's work stops the bot.

`starx.splash=1` plays the Starx animation on boot, shutdown and restart
(`crates/starx-splash`; it needs `/splash` in the initrd and
`/usr/bin/starx-splash` in the system image, and does nothing without them).
`starx.update=1` runs the live-update service (`crates/starx-update`; it needs
`/usr/bin/starx-update` and `/etc/starx/update.pub`). Both are off unless asked
for: a bot's machine has neither the animation nor the updater, and their
absence changes nothing about how it boots.

## An image with the animation and live updates

`bash lite/build-update-image.sh` makes a folder (`~/.cache/starx-next/image` by default) holding `vmlinuz`, `initrd.img` (with `/splash`) and `starx-lite.sqfs`, from a
copy of an existing root tree (default: the Lite 0.2 tree, never modified) plus the programs of this tree: the desktop (the shell is a keeper and a worker, see
`crates/starx-shell/src/keeper.rs`), `starx-init`, `starx-splash`, `starx-update` and the public key `/etc/starx/update.pub` (`scripts/starx-update-pack.sh --init` makes the key
pair once; the secret stays in WSL). It publishes nowhere. Boot it with `starx.splash=1 starx.update=1`; after that a signed bundle sent with
`scripts/starx-publish-update.ps1` is applied to the running machine without restarting or pausing anything (`crates/starx-update/README.md`).

## The Orbit link

`/dev/hvc0` is opened raw by the initrd stage, before orbitvm's first hello,
and PID 1 keeps it open for good (descriptor 9, close-on-exec). The virtio
console holds host data until the first open, and hvc resets the line to
echo-on at every last close; without the held descriptor the host's hellos
came straight back as garbage frames whenever starx-agent started late
(`test/agent-late.script`: 74 bad frames before, 0 after).

## Disk space on the host

orbitvm keeps the data disk as a sparse file and turns blocks the guest
discards into holes. PID 1 trims `/data` (the FITRIM ioctl, what `fstrim`
does) 5 minutes after boot and then once a day, on its own thread, logging to
`/var/log/starx-lite/trim.log`. Measured with `test/trim.script`: write
300 MB, delete it, wait for the trim -- the host file ends at 9 MB; with
`starx.trim=0` it stays at 309 MB.

## Firefox

`/opt/firefox`, Orbit's profile at `~/.local/share/starx-lite/firefox`, its
settings re-laid from `overlay/usr/share/starx-lite/firefox-profile/user.js`
at every start: one content process, software rendering, the proxy on
127.0.0.1:3128 for everything, nothing phoning home. One thing is
deliberately left alone: Firefox's Terms of Use on first run. Firefox's own
automation settings would skip them, so those are turned off
(`remote.prefs.recommended=false`); agreeing is for the person who owns the
machine.
