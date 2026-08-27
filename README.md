# Starx

Your own operating system. Built on the Linux kernel, with everything above it written by you.

---

## What this actually is (plain English)

An OS is really two halves:

**The engine (kernel).** Talks to your hardware — GPU, disk, keyboard, network card. Writing
this from scratch means writing GPU drivers, which is a career, not a project. So we use Linux.
That's not cheating; it's the same thing Android, SteamOS, and ChromeOS do.

**The car (userland).** Everything else. The first program that runs at boot. The thing that
draws windows on screen. The taskbar, the launcher, the settings. *This is what you're building*,
and this is what makes it yours rather than "Linux with a theme."

Right now we're building the very first piece of the car: **the ignition.**

---

## The three commands

Everything happens inside WSL2 (the Linux environment already on your PC). Open it by typing
`wsl` in a terminal.

```sh
./scripts/setup.sh     # once, ~5 min   - installs the tools
./scripts/build.sh     # ~10-20 min     - builds the kernel + your OS
./scripts/run.sh       # instant        - boots it
```

After `run.sh` you get a black window with white text — that's Starx booting. It prints a
banner, mounts its filesystems, reports how much RAM it's using, and drops you at a prompt.

**To quit QEMU:** press `Ctrl+A`, let go, then press `X`.

---

## The ISO — a real, bootable Starx

Two scripts, neither of which needs root:

```sh
bash iso/build-rootfs.sh    # ~5 min   - Ubuntu base + the packages Starx needs
bash iso/build-iso.sh       # ~5 min   - squashfs, initramfs, GRUB -> starx.iso
```

Then boot it:

```sh
qemu-system-x86_64 -m 4G -smp 4 -device virtio-gpu-pci -cdrom ~/.cache/starx/iso/starx.iso
```

`virtio-gpu-pci` matters. The desktop needs a DRM device to draw on, and the
kernel in the image carries `virtio_gpu` and `vmwgfx` but not `bochs` — so
QEMU's default `-vga std` boots fine and gives the compositor nothing to use.

**What is actually on the image.** A real Ubuntu 24.04 userland: dpkg, apt,
systemd, systemd-networkd for DHCP and systemd-resolved for DNS. That is what
makes `apt install` work rather than merely appear to:

```
# apt-get install -y htop
Setting up libnl-3-200:amd64 ...
Setting up libnl-genl-3-200:amd64 ...
Setting up htop (3.3.0-4build1) ...
```

Writes land in a tmpfs stacked over the read-only squashfs, so anything
installed is real until the next reboot — the normal bargain for a live image.

**Why it is built the way it is.** Every step runs unprivileged, which ruled
out the obvious approaches: `mmdebstrap --unshare` needs the setuid
`newuidmap`, its fakechroot mode runs `gpgv` from a rootfs that has none yet,
and its chrootless mode cannot run maintainer scripts that must execute inside
the target. So the build starts from Ubuntu's own published base tarball and
unpacks packages into it, deferring their configure step to the first boot,
where a real root exists. `mksquashfs -all-root` fixes ownership on the way
into the image.

---

## What each folder is

| Path | What it is |
|---|---|
| `crates/starx-init/` | **The first program that runs.** See below. |
| `crates/starx-compositor/` | The Wayland server: windows, input, wallpaper. |
| `crates/starx-shell/` | The bar, as a layer-shell client of the compositor. |
| `iso/` | The bootable image: rootfs, initramfs, GRUB, the systemd units. |
| `scripts/` | Build and run scripts. You mostly just run these. |
| `kernel/` | The Linux kernel source + the compiled engine. Downloaded, not written by you. |
| `build/` | Output. Throwaway — safe to delete anytime. |

---

## About `starx-init` — the important one

On Linux, the kernel boots and then hands control to exactly one program, called **PID 1**.
That program is the root of everything; every other program on the system is its descendant.

On normal Linux that's `systemd`. On Starx it's **yours**, and it's already written —
`crates/starx-init/src/main.rs`. Read it. It's short and it does four real things:

1. **Mounts the pseudo-filesystems.** `/proc`, `/sys`, `/dev` — these aren't real folders on
   disk, they're live views into the kernel. Nothing works without them.
2. **Reports memory.** Prints exactly how much RAM the system is using. Your 4 GB target,
   measured from the first second.
3. **Starts a shell** so you have something to type into.
4. **Reaps zombies, forever.** When any program anywhere on the system exits, PID 1 is
   responsible for cleaning it up. If PID 1 ever exits, the kernel panics. So it loops forever.

That's a real init system. It's about 120 lines.

---

## Seeing the desktop without running it

Both halves render to a PNG, so you can review them from a plain shell:

```sh
./scripts/run-compositor.sh                     # the real thing
starx-compositor --wallpaper-snapshot wp.png 1920 1080
starx-shell --snapshot bar.png 3                # 3 = magnification
```

---

## Where this goes next

- **M1 — done.** Boots to your own PID 1 and a shell. First boot 2026-07-29: 42.6 MB at init,
  kernel 6.12.0, `ps` confirms `/init` is PID 1.
- **M2 — done.** A compositor: talks to the GPU, reads your mouse and keyboard.
- **M3 — mostly.** Real Wayland clients, focus, raise, move, resize, maximize, close.
- **M4 — partly.** Wallpaper and window shadows are in. Rounded corners and blur are not.
- **M5 — done.** The bar: launchers, live window list, clock, CPU and RAM.
- **M6 — you are here.** A real ISO. Boots on a VM, reaches a login, gets an
  address by DHCP, resolves names, and installs packages from the Ubuntu
  archive. The compositor has a DRM/KMS backend, so the image boots to the
  desktop rather than to a console.
- **M7** — Persistence: an installer that puts Starx on a disk instead of
  running it from RAM. Audio, wifi, sleep/resume.

**Read [DESIGN.md](DESIGN.md) before changing how anything looks.** It carries the palette,
the geometry, and the reasoning behind the compositor/shell split — including which readings
are real and which indicators are deliberately absent.

---

## If something breaks

**`bad interpreter: No such file or directory`** — Windows line endings. Fix:

```sh
sed -i 's/\r$//' scripts/*.sh && chmod +x scripts/*.sh
```

**Build fails on a missing package** — rerun `./scripts/setup.sh`.

**Installing apps without sudo.** `setup.sh` needs a password, but three
things do not, and between them they cover the whole desktop:

```sh
# 1. Upstream tarballs — extract and run.
wget -O ff.tar.xz "https://download.mozilla.org/?product=firefox-latest-ssl&os=linux64&lang=en-US"
tar -xf ff.tar.xz -C ~/.local/opt

# 2. Debian packages — download and unpack, no install step.
apt-get download pcmanfm libfm4t64 libfm-gtk3-4t64
dpkg-deb -x pcmanfm_*.deb ~/.local/prefix

# 3. Point LD_LIBRARY_PATH at the unpacked libraries.
export LD_LIBRARY_PATH=~/.local/prefix/usr/lib/x86_64-linux-gnu
```

Every launcher in the bar is installed this way. Note Ubuntu 24.04 renamed many
library packages with a `t64` suffix (the time_t transition), so `libfm4` is
now `libfm4t64`.

**Your edit did not take effect** — cargo fingerprints by mtime, and `/mnt/c`
reaches WSL through 9p, whose timestamps do not always advance enough for cargo
to notice. It reports `Finished` in under a second and replays the previous
build's warnings. Force it:

```sh
rm -rf ~/.cache/starx/target/release/.fingerprint/starx-*
```

Suspect this whenever a build is suspiciously fast or a change appears to do
nothing.

**QEMU window never appears** — that's expected, it's text-only in your terminal.
