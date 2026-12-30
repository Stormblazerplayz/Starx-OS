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

**Unless you give it somewhere to keep them.** If any disk the kernel can see
holds an ext filesystem labelled `starx-rw`, the initramfs uses that as the
overlay's upper layer instead of the tmpfs, and everything installed or changed
is still there next boot. On a USB stick that means a second partition beside
the image:

```sh
mkfs.ext4 -L starx-rw /dev/sdX2
```

By label, not by device: a stick is whatever the kernel enumerated it as, and
that changes with what else is plugged in. Nothing creates it for you — putting
a filesystem on a disk nobody asked about is not a decision a boot script gets
to take. If it is missing, unmountable, or something overlayfs will not accept
as an upper layer, the boot says so on the console and falls back to memory;
a persistence problem is a reason to boot without it, not a reason not to boot.
`starx-install` also refuses to erase the disk holding it, the same way it
already refuses the medium it booted from.

**Why it is built the way it is.** Every step runs unprivileged, which ruled
out the obvious approaches: `mmdebstrap --unshare` needs the setuid
`newuidmap`, its fakechroot mode runs `gpgv` from a rootfs that has none yet,
and its chrootless mode cannot run maintainer scripts that must execute inside
the target. So the build starts from Ubuntu's own published base tarball and
unpacks packages into it, deferring their configure step to the first boot,
where a real root exists. `mksquashfs -all-root` fixes ownership on the way
into the image.

### Accounts

The live image logs straight in as root, with no password, on the virtual
console and on the serial line both. That is deliberate: there is nothing on a
disc worth protecting, and a password nobody has been told is a wall in front
of a room with no door.

The installer used to copy that arrangement onto the disk along with everything
else, because it copies the running system verbatim -- `/etc/shadow` and the
autologin overrides included. So every installed Starx handed a root shell to
anyone who opened a console or reached the serial port, and `su` accepted an
empty password from any account on it.

`starx-install` now asks for a password for the desktop account, sets it, locks
root, and removes both autologin overrides. It refuses to guess: with no
terminal to ask on it stops rather than install something unprotected, and
`--no-password` keeps the old arrangement for anyone who wants a machine they
can drive over a serial line -- which is what the test harness does, and why it
passes that flag.

**What that password does.** Since the lock screen, it also guards the screen
itself. `Super`+`L`, the padlock in the start menu, ten minutes idle, and the
desktop's own Sleep all put up a full-screen surface with a password field
(Sleep waits for it to be up before suspending, so waking finds it). A lid
switch handled by logind rather than by the desktop does not go through this
yet.

The compositor checks what is typed with PAM -- the same stack `su` and `login`
use, against a `starx` service the image ships. Nothing of the session is drawn
while it is up: not the wallpaper, not the bar, not a notification. The whole
shortcut table is switched off rather than a chosen subset, the control socket
answers `err locked` to everything but the attempt to unlock, and the pointer
falls back to the compositor's own arrow -- a client cursor image is client
pixels, of whatever size the client asked for, drawn above everything.

**With no password there is no lock screen**, and that is on purpose: a lock
screen guarding a password that does not exist is one nobody can open, and the
only way past it is the reset button. So the compositor asks PAM at startup
whether this account has a password and refuses every route to the lock screen
if it does not -- `Super`+`L`, the idle timer, the socket verb and the protocol
itself, which is the one the start menu uses. Clicking Lock on the live image
says so in a notification rather than doing nothing. It keeps asking, too: it
watches `/etc/shadow` and re-checks when it moves, so `passwd` during a session
makes the screen lockable a second or two later without a reboot.

**What it still does not do.** The desktop starts on its own: `starx.service`
opens its own logind session, and `sudo` is passwordless behind it because the
compositor's power buttons and the clock in Settings both run `sudo -n`. So
unlocking the screen yields a root-equivalent desktop, and anyone who is
already past the lock screen is root. That is a deliberate trade rather than an
oversight -- the alternative is a password prompt on every volume change and
every clock edit -- but it is worth knowing before treating this as a machine
that protects anything from someone holding it. There is still no greeter: the
first session after boot starts without asking.

Locking root also takes away the shell `sulogin` gives in rescue mode, so the
installer writes a third GRUB entry, **Starx (recovery shell)**, which sets
`SYSTEMD_SULOGIN_FORCE=1` and hands one out anyway. That is what Ubuntu's own
recovery entry does, and it opens nothing that was not already open: anyone who
can edit a GRUB entry can pass `init=/bin/bash`, and the menu has no password.

### The applications are dark too

Files, the text editor and the calculator all come up in dark Adwaita, in
DejaVu Sans — the same face the bar renders with, because the shell's own font
list prefers Ubuntu, which is not on this image, and falls through to DejaVu.
Naming anything else would have put the bar and the applications in different
typefaces.

Left alone they were stock light Adwaita: white sheets of grey widgets on a
charcoal desktop. It reads as unfinished long before anyone can say why, and
Files is usually the first thing opened.

**How, and why not the obvious way.** The polite mechanism is
`gtk-application-prefer-dark-theme` in `/etc/gtk-3.0/settings.ini`, and it does
not work here — measured on the image, pcmanfm's file pane came back
`(246, 245, 244)` with that file present and `(53, 53, 53)` with `GTK_THEME` set
in the environment. So the compositor puts `GTK_THEME=Adwaita:dark` in the
environment it hands its children, next to `GDK_BACKEND` and the rest
(`starx_client_env` in `main.rs`). The settings file ships as well, for anything
that does read it.

That is blunter than it should be: an application can no longer choose its own
theme. On an image whose entire application set is four GTK programs that is a
small price, and it is the one that was measured to work.

### What it costs

The desktop is held to **150 MB**, by the kernel rather than by good
intentions. `MemoryHigh=150M` on `user-1000.slice`, which is where the session
actually lives — a limit on `starx.service` looks right in `systemctl show` and
does nothing at all, because `PAMName=login` makes pam_systemd move the
compositor into the logind session's own scope. Measured before this existed:
the service's cgroup held 2 MB while the session scope used 212 MB.

`MemoryHigh`, not `MemoryMax`. High throttles and reclaims; Max kills, and the
thing it would kill is the largest process in the cgroup, which is the
compositor. A budget that turns a busy second into a black screen is not a
budget anybody would choose. `MemoryMax=1G` sits far above as a runaway catch,
and `MemorySwapMax=0` so "under the limit" means it rather than meaning
"paged out".

**Applications are not in that budget.** It is for the desktop; a browser is
not the desktop. The shell launches programs through `systemd-run --scope
--slice=app.slice`, which puts them in a cgroup of their own with no limit.
That needs polkit to allow this account to make a scope, which the image grants
(`/etc/polkit-1/rules.d/49-starx-units.rules`) — without it the request is
denied silently, because the shell has no tty for a polkit agent to ask on, and
everything you open lands back inside the 150 MB. The shell tests the mechanism
once at startup and says so in the journal if it does not work, rather than
launching into a failure.

Measured on a booted image, idle:

| | before | now |
|---|---|---|
| `starx-compositor` | 153 MB | 48 MB |
| `starx-shell` | 123 MB | 43 MB |
| the model server | 126 MB | not running |

Three things got it there. The model server no longer starts at boot — it held
126 MB for a panel most sessions never open, and the shell starts it when the
assistant is opened instead. The shell's shared-memory pool is thrown away when
it passes 16 MB — SCTK's `SlotPool` only ever grows, doubling each time it runs
out, and a 1280×48 bar had reached 80 MB of it. And both binaries now return
freed memory to the kernel when they go quiet, because glibc keeps every freed
chunk in its arena against a next request that an idle desktop never makes.

With Firefox open the desktop slice sits at 141 MB and Firefox has 949 MB in
`app.slice`, unthrottled.

`free` still reports about 400 MB used for the whole machine, and that is not
the desktop. Roughly 40 MB is base services — pipewire, wireplumber,
systemd-resolved, journald — about 39 MB is kernel slab, and the rest is that a
live ISO has its root filesystem in RAM. Installed to a disk, that last part is
not there. The 147 MB is the number the cap governs.

### What it weighs

Separately from what it runs in: what the image itself is.

`build-rootfs.sh` downloads packages into a cache that is never cleaned —
that is what makes a rebuild fast — and then unpacked **everything in it**.
Not what apt resolved: `dpkg --unpack "$CACHE"/archives/*.deb`, a glob over
every package ever downloaded, for every version of the package list this file
has ever had. So taking a package out of `PACKAGES` did not take it off the
image. It stopped being *resolved* and went on being *installed*.

Measured in September 2026: 521 debs in the cache, 487 packages actually
resolved. The other 34 were:

| | |
|---|---|
| epiphany, and `libwebkit2gtk-4.1` + `libwebkitgtk-6.0` | 255 MB |
| the GTK4 stack — gtk4, libadwaita, granite, portal-gtk4 — which only epiphany linked | 77 MB |
| a second kernel, `6.8.0-138`, left behind by an upgrade to `-139` | 53 MB |
| the gstreamer stack, whose only consumer was WebKit | 17 MB |
| **1.7 GB of tree, down to 1.2 GB** | **349 MB** |

The gstreamer line is the one that shows what the report is for. It was not
obviously dead — `gstreamer1.0-libav` was in the package list with a comment
saying it made video work in the browser. That browser was WebKit; Firefox has
its own media stack.

**`starx-browser` is back in the Cargo workspace and is meant to ship.** It is Starx's own chrome around WebKitGTK (not Epiphany). Workspace builds need the WebKitGTK headers — `libwebkit2gtk-4.1-dev` via `scripts/setup.sh`, or `scripts/browser-deps.sh` when you cannot install packages system-wide. The image-size notes above are about what was stripped from the live ISO; they do not mean the crate is abandoned.

What settled it was `objdump -p` over every binary and
library on the image finding nothing at all with `NEEDED libgstreamer-1.0`, and
libcanberra — which can use gstreamer for event sounds — having only its ALSA
backend installed.

**The kernel was not merely weight.** `build-iso.sh` chose which one to ship
with `ls | head -1`, and `ls` sorts `6.8.0-138` before `6.8.0-139`, so every
ISO booted the older kernel while dpkg's own metapackage depended on the newer
one. A kernel that boots looks exactly like the right kernel. It now sorts by
version and prints which one it took, and so does `starx-install`, which had
the same bug twice over — one `head -1` for the kernel and another for its
modules, two independent guesses that could disagree and leave a machine whose
bootloader names one kernel and whose drivers are another's.

`vm-test.py apps` is the reason all of this lasted as long as it did: it
asserted epiphany was **present**, so the one check that could have noticed was
instead holding it in place. It now also asserts what should be gone.

**The fix is at the unpack.** `build-rootfs.sh` asks apt what it would install
(`--dry-run`, not `--print-uris` — with a warm cache apt fetches nothing and
prints an empty list, which would unpack an empty image) and unpacks exactly
that. On the first clean build afterwards: 442 packages resolved, 442 unpacked,
**79 cached debs left alone**, and `unreachable.py` reporting 514 installed and
514 reachable — nothing on the image that nothing asks for. The tree went from
1.7 GB to 1.2 GB.

Removal is still explicit, in `iso/prune-rootfs.sh`, next to the list that adds
things — it is the safety net for a package that arrives as somebody's
dependency and outlives it, and on a clean build it now says "nothing to
remove". Beside it `iso/unreachable.py` walks Depends out from the package list
and prints what nothing reaches — that is what turned up gstreamer, which
nobody was looking for. It only reports, and should stay that way: an early
version of it called the running kernel unreachable, because
`linux-image-virtual` depends on a versioned name it could not follow, and a
prune that trusted it would have made an image that does not boot.

Two checks make adding to that removal list safe, and both run every build.
One walks the `NEEDED` entries of every binary and library and asks whether
each is anywhere on the tree — a purge that takes one library too many is
otherwise completely silent until something fails to start on a booted
machine. The other reads the module caches, because gdk-pixbuf finds its
image loaders and GIO finds its TLS modules by cache file rather than by
`NEEDED`, and a stale cache shows up as a broken-image triangle rather than an
error. Neither can be done with `ldd`: it resolves against the *host's*
libraries, and run from the build machine it reported 32 missing libraries for
an `mpv` that was perfectly intact.

**The ISO went from 621 MB to 479 MB** — 487 after the packages came off, and
479 once llama.cpp went with them. Checked on the artefact rather than
the build log — `unsquashfs -l` over the filesystem that ships finds no
`epiphany`, no `libwebkit`, no `libgtk-4`, no `libgstreamer`, and exactly one
kernel. `vm-test.py apps` asks the same questions of a machine booted from it,
and adds the one only a running system can answer: `running=6.8.0-139-generic`.

This is image size, not idle memory. None of those pages were ever read on a
booted machine, so none of them were ever resident — the 150 MB budget is
unchanged by any of it.

### The screen turns itself off

Ten minutes untouched and the display goes dark; any key or any movement of the
mouse brings it back, and the keystroke that woke it is still delivered — waking
is not a mode the desktop sits in, so there is nothing to swallow.

Reachable without waiting ten minutes:

```sh
starxctl blank      # off
starxctl wake       # on
```

Done by setting the connector's **DPMS** property directly. Smithay 0.7 has no
API for it and does not need one: it is a single property with four documented
values, of which two matter — 0 is on, 3 is off, and standby and suspend are
for CRTs. The property is looked up by name each time rather than cached; this
runs twice per idle period, not per frame, and a cached handle would have to be
invalidated whenever the display changed underneath, which is exactly the kind
of bookkeeping that goes wrong quietly.

**DRM only.** The winit backend is a window inside somebody else's desktop and
has no connector to switch off, so it ignores the request rather than reporting
success for something that did not happen. A VT switch also clears the state:
the session on the other side left the display however it liked, and somebody
switching back is somebody at the machine.

**Blanking also stops the compositor drawing.** DPMS keeps the picture off a
monitor; it does not stop one being composed, and a machine left alone all night
would otherwise spend a core on frames nobody is looking at. The dirty flag is
deliberately not cleared while dark, so whatever changed in the meantime is
still owed a frame when the screen comes back.

**What is verified, and what is not.** The verb is accepted, the property is set
and the kernel takes it — the journal's `[starx] screen off` line only prints on
success. What has *not* been seen is a display actually going dark, because the
only screen available here is VirtualBox's, whose virtual connector accepts the
property and whose framebuffer reads 100% lit either way. A virtual monitor does
not model powering down. So the observable consequence in a VM is the compositor
going quiet, not the screen going black, and the behaviour on real hardware is
inferred from the property being set rather than watched.

### The calendar

Click the clock. Before this it opened Settings at Date & time, which answers a
question nobody was asking: a person who clicks a clock wants to know what day
the 23rd is, not to set the time zone. Now it opens the month, with today on it,
arrows to page through, **Today** to come back — and **Settings**, so the thing
it used to do is still one click away.

Six week rows, always, even for a month that fits in five. A panel that changed
height as you paged would move the button out from under the pointer between one
click and the next. The days either side of the month are drawn faintly rather
than left blank, because a grid that starts with four blanks reads as a grid
that failed to load. Nothing about a date is clickable: Starx has no calendar
store, so a clickable date would be a control that does nothing.

The arithmetic — which weekday a date falls on, how long February is, what the
month before January was — is Howard Hinnant's days-from-civil in
`crates/starx-shell/src/calendar.rs`, and it is checked against dates whose
answers are not in dispute: the epoch was a Thursday, 2000-01-01 was a Saturday,
and 1900 was not a leap year, which is the case that catches a rule written as
"divisible by four". `starx-shell --snapshot-calendar` draws it.

### The notification centre

The bell on the bar, or `Super`+`N`. Everything that has been notified this
session, newest first, with how long ago and who sent it. Click one to get rid
of it, Clear to get rid of all of them.

Before it, a notification you were not looking at was a notification you never
got: the card was in the corner for five seconds and then there was no record of
it anywhere on the machine. Which is also why the check waits past the card's
life before it looks -- opening the centre while the toast is still up changes
the same corner of the screen either way, and the measurement could not tell the
panel from the card it replaced.

**Do Not Disturb** is the switch at the top of it. It suppresses the cards and
nothing else: everything still arrives and still lands in the list, which is
what makes it a switch you can safely leave on. The bell is struck through while
it is on, and carries a dot when something is waiting -- a dot rather than a
count, because the number is in the panel and a bar says whether, not how many.

It found a fault of its own on the way in. `clip_to` -- the function that cuts a
summary down to the space beside the application name -- measured at the regular
weight while the summary is drawn bold, which is about a tenth wider. On the
cards the names are short and the slack hid it; in the centre they are long and
it showed. The fix is in `toast.rs`, and it fixes the cards too.

### Picking a resolution

Settings > Display lists what the display can do and each one is a button.
Before this it listed them and said, in as many words, that switching needed a
verb the compositor did not have — so the page was a catalogue of things it
declined to offer.

The verb is `mode`. `starxctl mode` lists what the connector reports, current
first; `starxctl 'mode 1024x768'` drives the screen at one of them. A size the
display does not list is refused at the socket rather than accepted and dropped,
because a caller that asks for something impossible should be told, not left
watching a screen that never changes.

It reuses the whole path a display hotplug already goes through — a new surface,
a new swapchain, a new compositor, every cached render element thrown away
because it was built against the old size, and the shell and the windows told.
Those two events need exactly the same work done afterwards, and having them
share one function is what stops the resolution picker and the hotplug drifting
apart.

Nothing is remembered. The panel reads the size back off the output like
everything else does, and a resolution written to a file is how a machine boots
to a black screen after its monitor changes.

`vm-test.py resolution` asserts on the **width and height of the compositor's
own screenshot**, and nothing else would do: `display` reports what the
compositor believes and would agree with itself if the mode set silently failed,
and a pixel sample says nothing about how big the frame is. A PNG that comes
back 1024 wide is a frame that was rendered 1024 wide. It puts the mode back
afterwards — a check that leaves a machine at a resolution nobody asked for is
one that changes what the next check measures.

### The overview

`Super`+`W`, and every window on the workspace is on screen at once: each one
shrunk into its own cell, the wallpaper behind them dimmed, the one you are on
carrying the same accent ring a focused window carries. Arrows move across the
grid, `Tab` runs along the list, `Return` goes to the selection and `Escape`
leaves everything as it was. So does the pointer — moving it highlights a cell
and clicking one goes there.

It answers a different question from the Alt+Tab card, which is why both exist.
Alt+Tab is "the one I was just in", and it is a list you step through. This is
"the one with the chart in it", and the only way to answer that is to show the
windows themselves. With two windows the card is quicker; with six it is a row
of titles you have to read.

Two decisions in it are worth naming.

**The layout is computed once, when it opens.** A window closing while the
overview is up leaves a gap rather than rearranging the rest — because
rearranging would move every tile at the exact moment somebody is moving the
pointer towards one of them, and they would click whatever slid into place.

**A window is drawn by scaling it about a point that is not on it.** A preview
has to be both smaller and somewhere else, and the compositor already had one
wrapper that scales an element about a point — the open animation uses it. It
turns out that is enough for both: scaling by `s` about `O` sends `p` to
`O + (p - O) * s`, so the `O` that lands a window on its cell is
`(to - from * s) / (1 - s)`. One wrapper, one code path, and the rounded-corner
shader keeps working because it is handed the same origin and scale.

That arithmetic has a rounding cost, and `crates/starx-compositor/src/overview.rs`
is honest about it: the origin has to be whole pixels, so where a window lands
is up to `1 / (1 - s)` pixels off the ideal. Rather than let the highlight and
the hit test disagree with the picture by that much, the layout reports where
the window *actually* lands and everything else is told that instead. A layout
a little off the grid that agrees with itself beats one that is exact in three
places and disagrees.

`vm-test.py overview` opens it on a real image and asserts four things: the
compositor says it opened and says where each window went; a preview is drawn
at the place it named; the wallpaper behind the grid got **darker** rather than
merely different — a direction, because "the screen changed" is also what a
crash looks like; and picking the other tile lands on the other window. Then it
closes it and asserts the desktop came back, because a mode you can enter and
not leave is worse than one that does not exist.

### The Alt+Tab card

Hold `Alt` and the windows appear as a row of tiles, the one you are about to
land on lit. Alt+Tab worked before this and was invisible: the stack changed
under you and you found out by looking at the screen afterwards, which is fine
with two windows and useless with five.

The list is taken once, when `Alt` goes down, and held still for as long as it
is held. That is not a detail — each step raises the window it lands on, and so
changes the very order the next step would read, which is why recomputing it
means tabbing twice puts you back where you started. Every desktop with this
gesture holds the list still; this one now does too.

The compositor owns the list and the order and sends both to the shell, which
draws them. A shell sorting the windows it already knows about would list them
in a different order and light the wrong tile.

Checking it needed a new pair of verbs on the control socket. `key 64+23` is a
whole keystroke — down and back up — and a card that exists only *between* those
two halves is invisible to it, so cycling could be checked and the card could
not. `hold 64` and `release 64` are the halves on their own; `vm-test.py switch`
holds `Alt`, taps `Tab`, photographs the screen, lets go, and photographs it
again. It also samples a point well away from the card, so "the card appeared"
cannot be confused with "the screen changed".

### Glass

Every panel the shell draws — the bar, the start menu, Settings, the Assistant,
the notification cards — stands on the wallpaper behind it, blurred, with the
panel's own charcoal thinned over the top.

A Wayland client cannot read the screen underneath itself. There is no protocol
for it and there should not be: a surface that could sample what is behind it
could read every other window on the machine. Compositors that offer blur do the
blurring themselves and hand the client nothing.

Starx needs neither. Its wallpaper is arithmetic — a style and a pair of
coordinates in, a colour out, no image file and no randomness anywhere in it —
so the shell works out what is behind the bar by asking the same function the
compositor asked. Same style, same size, same answer, to the byte. That is what
`crates/starx-wallpaper` was lifted out of the compositor to make possible.

It is built once per wallpaper at a sixth of the screen's size and blurred three
times, and every panel takes its own rectangle out of that one picture — about
113 KB at 1280x800, which is a real number on a desktop budgeted at 150 MB. It
is rebuilt when the wallpaper changes or the screen resizes, and not otherwise.

What this gives is glass over the **wallpaper**, not over windows: a window slid
under the bar still disappears behind it rather than showing through. Doing
better means the compositor drawing the shell's background, which is a much
larger change. This is the part that is honest to do from a client, and it is
the part that is on screen nearly all the time.

Two alphas per panel, not one, and they are not the same decision: how solid a
panel looks when it has no backdrop to stand on, and how much of the backdrop
may show through before small text over it stops being comfortable. The second
is a legibility question, so it is written down separately rather than derived
from the first.

### Rounded window corners

On by default. Turn them off at build time:

```sh
STARX_ROUNDED=0 bash iso/build-iso.sh
```

**They work.** Verified on a real scanout rather than the compositor's own
screenshot — `VBoxManage controlvm Starx screenshotpng`, then the same pixel
read twice at the same window position:

| pixel inside the window's corner | rounding on | rounding off |
|---|---|---|
| +1, +1 | (137, 140, 196) — wallpaper through it | (255, 255, 255) — window |
| +2, +2 | (146, 149, 198) — wallpaper | (255, 255, 255) |
| +4, +4 | (255, 255, 255) — window | (255, 255, 255) |

The A/B matters: `foot` is perfectly capable of drawing its own rounded corner,
and a single photograph of a round corner does not say who rounded it.

Those offsets were read when the radius was 10px. It is 18 now — `shadow::RADIUS`,
which is `radius.window` from DESIGN.md — so +4,+4 falls *outside* the arc on the
shipped build and the table describes the shape of the evidence rather than the
current geometry. The 18px curve has been looked at on a real scanout since:
cleanly antialiased, wallpaper showing through outside it, meeting the shadow. The radius moved because the shadow under every window is
drawn with the window's corner cut out of it at 18px, and a window rounded more
tightly than its own shadow leaves a crescent of shadow sitting inside the
corner. The two are one constant now rather than two that agreed by luck.

**They were off until the cost was measured, not assumed.** A rounded window is
transparent at its corners, so `Rounded` reports no opaque regions at all —
correct, and it means the compositor can no longer skip drawing what sits behind
a window. On a two-CPU guest with software GL that could have mattered.

`vm-test.py motion` was the obvious instrument and the wrong one: it opens the
settings *panel*, a layer surface this feature never touches, so it measured a
desktop the change does not affect and produced a comforting non-difference.
With a real window in the scene, two runs each:

| | rounding off | rounding on |
|---|---|---|
| pointer sweep | 265, 270 | 277, **251** |
| sweep, compositor | 376, 387 | 380, **365** |

The ranges overlap and the single fastest sweep is a rounded one, so the extra
overdraw does not show above this machine's noise. That is what moved the
default, not the fact that the corners look better.

Implementation is per element, in `crates/starx-compositor/src/rounded.rs`, and
not per frame — see the module comment and **Two backends, one frame** in
DESIGN.md for why the per-frame version would have rounded corners in every
check and on no monitor.

### The assistant, and the model behind it

`Super`+`A` opens a panel that talks to a language model. The model is **on the
image**. Nothing here calls a service, and the image has no API key in it,
because a desktop that needs somebody else's server to answer a question is not
running its own assistant.

| | |
|---|---|
| Model | Tiny 1.2 as `tiny12.gguf` under `/usr/share/starx/models/` (place weights at `~/.cache/starx/models/tiny12.gguf` before ISO build; see note below) |
| Server | `starx-infer` — Starx's own runtime — on `127.0.0.1:8080` via `starx-model.service`, started when the panel is opened rather than at boot |
| Panel | `crates/starx-shell/src/assistant.rs`, OpenAI shape |
| Config | `~/.config/starx/assistant`, written by the build |


**Weights (Tiny 1.2).** The ship path expects `tiny12.gguf`. On a build host:

- cache / ISO input: `~/.cache/starx/models/tiny12.gguf` (override with `STARX_MODEL`)
- on the image: `/usr/share/starx/models/tiny12.gguf`

As of this tree, Tiny 1.2 exists as training checkpoints under TinyLM
(`Documents/TinyLM/ckpt_tiny12/*.pt`) but **no GGUF has been exported yet**.
Export or copy a real `tiny12.gguf` into the cache path above; do not invent
weights. Until then the ISO builds without a model and the panel reports that
nothing is answering on `127.0.0.1:8080`.


The service is **not started at boot at all** — it used to be, ordered after the
desktop so that reading the weights did not spend boot time that took a while to
win. It is now not enabled: the weights are 126 MB resident and most sessions
never open the assistant, so the shell starts the unit when the panel opens and
the panel waits for it. It runs as `starx`, not root, niced and weighted below
the compositor: a slow answer is a nuisance, a desktop that stops repainting
while you wait for one is a fault.

**Tiny 1.2 is the Assistant model** (see `STARX_PLAN.md`). Until a Tiny 1.2
GGUF is exported and dropped in place, the panel still speaks the same HTTP
shape to `starx-infer` on loopback — but there is nothing to load. Tiny is a
base-model line: fluent English, often wrong about facts, and it does not know
an answer ends without the panel's stop list.

It also does not know that an answer ends. Its chat template emits the
`### Instruction:` / `### Response:` shape its pretraining text contained, and
left alone it will write the next heading and answer itself until it runs out of
tokens — four rounds of its own invented dialogue, measured. So the panel sends
a stop list (`assistant.rs`, `STOP`) that ends the answer at any line beginning
`### `. The `assistant` check asserts the reply comes back without one.

Two checks cover this, because either half can be right while the feature is
broken. `assistant` boots the installed system and asks the model a question
over loopback — the unit is active, the config points at the right port and
shape, an answer comes back, and it has no runaway heading in it. `ask` boots
the disc and opens the panel, then counts how many of a grid of points over
where it should have landed actually changed. A verb that is accepted and draws
nothing is how every other layer surface here has failed at least once.

Between them those two cover the disc for drawing and the installed system for
answering, which leaves one crossing untested: the model *answering* on the live
disc, where the weights come off compressed squashfs instead of ext4 and
`/home/starx` is a tmpfs overlay under `ProtectHome=read-only`. Checked by hand
on 2026-09-07 and it behaves the same -- `unit=active cfg=1 stop=STOPPED`. Not
made into a third mode: it is the same code on a different filesystem, and a
mode that never varies independently of another is a second thing to maintain
for no second answer.

Fine-tuning is Tiny's business rather than the OS's, and when an instruction-
tuned build exists it drops in by replacing one file — no rebuild of the
desktop, which already speaks the shape it will answer in.

**Quantisation.** F16 is 203 MB, which is a lot of ISO for a model, so the
shipped file is Q5\_K\_M at 86 MB. That was measured rather than assumed —
perplexity over a 400 KB held-out slice of the training distribution:

| | Size | Perplexity | Cost |
|---|---|---|---|
| F16 | 203 MB | 26.116 | — |
| Q8\_0 | 108 MB | 26.137 | +0.08% |
| **Q5\_K\_M** | **86 MB** | **26.248** | **+0.51%** |
| Q4\_K\_M | 81 MB | 26.393 | +1.06% |

Q4\_K\_M saves under 5 MB over Q5\_K\_M and costs twice the accuracy, which is
the wrong trade at this size. Q8\_0 costs 22 MB to buy back half a percent on a
model whose real limit is that it was never fine-tuned.

**The runtime is Starx's own.** `crates/starx-infer` — a GGUF reader, the
quantised arithmetic, the llama forward pass, the tokeniser, and enough HTTP to
answer the panel. One binary under 700 KB in `/usr/bin`, no shared libraries. It says
what it loaded, so `journalctl -t starx` can answer why the panel feels slow:

```
[starx-infer] 14 layers, 100 tensors: Q5_1 x87, Q8_0 x13 — output is Q8_0
```

**Opening the panel starts the model, and asking waits for it.** The weights are
126 MB resident and most sessions never open the assistant, so the service is
not enabled and the shell starts it when the panel opens. The server binds its
port before it has read the weights and answers 503 until it has — which the
panel used to relay as "still loading the model — ask again in a moment".
Asking somebody to retype their question because the machine was not ready is
the wrong response to it, so the panel now waits instead: fifteen seconds for
something to start listening, two minutes for it to finish loading, and it says
so plainly if either runs out.

It replaced `llama-server`, which meant shipping a third-party runtime, its
libraries and its CPU backends inside the image in order to run our own model.
That also forced an awkward layout: ggml's CPU kernels are opened at runtime
from **the directory of the executable and nowhere else**, so the binary had to
live in `/usr/lib/starx/` among its `.so` files with a symlink from `/usr/bin`.
Get it wrong and you have a server that starts, listens, accepts a request, and
answers every one with `no backends are loaded`. All of that is gone.

**What made the swap defensible is `scripts/infer-check.py`**, not the unit
tests. It starts both runtimes on their own ports, sends the same greedy
(temperature 0) request to each, and compares the answers word by word. Unit
tests cannot tell you a runtime computes the right thing; only the same weights,
the same prompt and somebody else's implementation can.

The first run said **1 of 5 prompts identical**, and it was right to. Bisecting
with the chat template removed — llama-server's `/completion` against
`starx-infer --prompt` — put the fault precisely: tokenisation agreed, the first
generated token agreed, everything after drifted. It was the sampler. The
repetition penalty was applied *before* the `temperature <= 0` branch, so
"greedy" decoding was the argmax of penalised logits: deterministic, and not
greedy. llama.cpp was free to repeat; this was being pushed away from repeating.
Moving the penalty inside the sampled path took it to 4 of 5. On
`tiny11-Q8_0`, which quantises less harshly, it is **5 of 5, token for token**.

**The remaining one is rounding, and the way to know that is not the one that
looks obvious.** Reading the divergence, it appears to differ by a single word
and then carry on identically — so it was written up here as re-converging,
which would be the signature of a coin-flip rather than a fault. That was
wrong, and `infer-check.py` now prints enough to say so: thirteen of
twenty-four words differ. The four words of context either side just happened
to line up.

They would. Decoding is greedy, so one flipped token changes the context every
later token is chosen from — a near-tie and a broken forward pass both end in
answers that disagree nearly everywhere, and **no single run can tell them
apart**. Precision can: the same prompt, the same code, the same order, with
less quantisation error, matches exactly. That is the evidence, and the check
now says so on a divergence rather than leaving it to be guessed at.

**It is about 1.4x llama.cpp's time** — 1.38x on Q8_0 and 1.44x on Q5_1, the
median of three runs of `infer-check.py` on the same weights on an otherwise
idle machine, both sides at two threads. It started at 4.3x and 7.5x, and was
2.1x as recently as the thread pool below. In absolute terms it generates
**145 tokens a second on one thread and 346 on four**.

(Those ratios were briefly written here as 1.53x and 1.87x, which were taken
while a suite of QEMU guests was running. Timings from a busy machine are
worth nothing even when they flatter you — see **How long it takes to boot**
for the same lesson learned the expensive way. The same trap sits inside
`vm-test.py assistant`, which prints how long the guest took to answer: three
runs of it against one unchanged image reported 19.2s, 46.8s and 43.5s. There
is no KVM available here, so every guest is emulated and its clock is really a
measurement of the host's afternoon. Nothing about the runtime is ever
concluded from a number taken inside a VM.)

Four things closed most of the gap, and each was found by measuring rather
than by reading the code:

- **AVX2 with runtime dispatch, 4.5x** on the dot product the shipped model
  actually runs. Bit-exact with the scalar path, because the accumulator is an
  integer.
- **The threading threshold, 2.6x.** `thread::scope` spawns fresh OS threads on
  every call, and the threshold for splitting a product was 512 rows — which
  meant about eighty-five splits a token, a hundred and seventy thread
  creations, to do a few million multiplies. It went *monotonically slower*
  with more threads: 142.6, 65.2, 33.4 tok/s for one, two and four. At 8192
  only the output projection qualifies, and the same three numbers are 153.4,
  166.9, 172.2.
- **A pool that outlives the call, another 2.4x at four threads** — and the
  story of how it nearly didn't, below. It is what made the threshold above
  unnecessary, so `--threads` finally buys what it says.
- **The prompt cache**, below, which is not per-token at all but is where the
  panel's waiting actually was.

### Four busy cores, slower than one idle one

The threshold above was a workaround: at 8192 rows only the output projection
was split, so a quarter of the arithmetic used the threads and the rest ran on
one core no matter what `--threads` said. The fix is a pool created when the
model loads, and with it the threshold comes down far enough that every
attention and feed-forward projection splits too.

It made things worse. 144 tokens took 1.09s on one thread and **1.94s on four**,
at 388% CPU — every core busy, and slower than not splitting at all. The
microbenchmark, meanwhile, said each individual product was 2.4x faster.

Two explanations suggested themselves and both were wrong. Memory bandwidth:
85 MB of weights a token at 12 GB/s does look like one core saturating DRAM,
but four cores reach far more than that here. Amdahl's law: the serial part of
a token is negligible, because the matrix products *are* the token.

The cause was that `generation` and `left` were adjacent fields in one struct,
so they shared a cache line. Three workers spun reading one of them while every
worker finishing wrote the other, and each write invalidated that line in all
four caches — so a spin iteration cost a coherence miss instead of a load.
Sixty-four bytes of padding each: **1.94s → 0.43s**.

| threads | 128 tokens | tok/s | vs one |
|---|---|---|---|
| 1 | 0.88s | 145.5 | — |
| 2 | 0.55s | 232.7 | 1.60x |
| 4 | 0.37s | 345.9 | 2.38x |

(Load time cancelled: each row is the same run at 16 tokens and at 144, so the
difference is 128 tokens of generation and nothing else. Best of five.)

The answers are byte-identical at 1, 2, 4 and 8 threads. That is not luck: every
row of the output is an independent sum, so which thread computes it cannot
change a bit — the same property that makes the AVX2 path checkable.

The other half of it was the handoff. A condvar wakeup cost about 115 µs a call,
which is *worse* than the 48 µs thread spawn it replaced; the products arrive
microseconds apart, so a worker now spins briefly — about 0.8 ms, swept — before
it parks, and the common case costs an atomic load and no system call at all.

**But the prompt is where the panel's time actually went, and that is fixed.**
Every turn resends the whole conversation: a ~300-token briefing describing
what is on screen and what can be launched, then everything said since. Prompt
tokens cost a forward pass each, exactly like generated ones, so turn five
re-read turns one to four before it could begin answering — while the cache
still held all of it.

It now keeps the key/value cache between requests and reuses whatever prefix
the new prompt shares with the last. Measured, one server, back to back:

| | |
|---|---|
| first ask, nothing cached | 3.07s |
| same prompt again, prefix reused | **0.12s** |
| one word of the prefix changed — the control | 2.79s |

The third row is why the second is believable: change the first word and the
saving vanishes, so it is the cache doing it and not the weather.

An answer that depends on what was asked before it is the one way this can go
wrong, and a stale entry produces fluent, plausible, *different* text rather
than an error. So `infer-check.py` asks its first question again at the end,
after the others, and requires the answer to be unchanged — and asks llama.cpp
the same way, so it stays a comparison rather than a check of our own
bookkeeping.

---

## A computer for each agent

Every AI agent can have its own whole Starx: its own kernel, disk, swap, desktop, home folder and logins. Each one
is a QEMU virtual machine, and they all share one read-only copy of the Starx image.

It runs on Linux, or in WSL2 with nested virtualization on. It needs `qemu-system-x86_64`, `mkfs.ext4`, `mkswap`,
and an image that has the guest agent in it:

```sh
bash crates/starx-agent/tests/build.sh       # the guest agent
bash iso/build-rootfs.sh && bash iso/build-iso.sh

python3 scripts/starx-agents.py create nova  # make a computer called nova
python3 scripts/starx-agents.py start nova   # boot it, and wait for its desktop
python3 scripts/starx-agents.py run nova uname -a
python3 scripts/starx-agents.py ctl nova spawn          # open a terminal
python3 scripts/starx-agents.py ctl nova type hello
python3 scripts/starx-agents.py screenshot nova nova.png
python3 scripts/starx-agents.py list         # who is on, and the memory each one really uses
python3 scripts/starx-agents.py stop nova
```

`python3 scripts/starx-agents.py --help` lists the rest. Files in a machine survive a restart. `delete NAME --yes`
removes the machine and everything in it.

**Running on swap.** Nothing can run on swap alone: the processor only runs what is in RAM, so a page has to come
back into RAM before it is used. What can change is how little RAM a machine gets. The default gives it 256 MB of RAM
and 4 GB of swap, and `--memory` changes that:

| `--memory` | RAM | swap | RAM the machine held | fill 200 MB | read it back |
|---|---|---|---|---|---|
| `swap` (default) | 256 MB | 4 GB | 256 MB, with 284 MB in swap | 26 s | 54 s |
| `balanced` | 512 MB | 4 GB | 512 MB, with 107 to 194 MB in swap | 16 s | 18 s, then 1.3 s |
| `full` | 2 GB | 1 GB | 838 MB, nothing in swap | 9 s | 1.3 s |

One run each, one processor, on a computer with no hardware virtualization, so compare the rows and do not take the
times as what a PC would show. QEMU itself added about 210 MB per machine there. At 256 MB the desktop works, but it
once froze for 28 seconds while 200 MB was being read back. Use `balanced` for a browser or for Claude Code. Below
256 MB is refused: at 192 MB the taskbar was never drawn.

```sh
python3 scripts/starx-agents.py set nova --memory balanced   # counts from its next start
python3 scripts/starx-agents.py set nova --ram 384 --swap 8192
```

**What a machine can reach.** It has no network card. Its web traffic comes out through the program that runs it,
which connects only to public internet addresses. This computer, the home network and the other machines are refused
unless `--allow HOST:PORT` names one address. `--web off` turns the internet off.

**Not done yet.** No machine has been started with hardware virtualization, in WSL2 or with `--window`. Claude Code
has not been installed or signed in inside one: `run nova starx-claude` is the place to start, and signing in is for
a person to do.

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

## About `starx-init` — and what actually boots

On Linux, the kernel boots and then hands control to exactly one program, called **PID 1**.
That program is the root of everything; every other program on the system is its descendant.

**On the ISO, PID 1 is systemd**, and that is a deliberate trade rather than a
retreat. `/sbin/init` in the image is a symlink to `/usr/lib/systemd/systemd`,
and the initramfs `switch_root`s straight to it. Nothing on the disc execs
`starx-init`. The reason is the whole point of M6: `apt install` working rather
than merely appearing to needs dpkg's maintainer scripts, which need units and
a service manager; the desktop needs logind to be granted the GPU and the input
devices without running as root; and the shutdown button needs polkit. Writing
those again would have been writing systemd again, slowly.

`crates/starx-init/src/main.rs` is still built, still shipped, and was PID 1
for real on 2026-07-29 — that is what M1 was. It is worth reading for exactly
that reason: it is short, and it does the four things every PID 1 has to do.

1. **Mounts the pseudo-filesystems.** `/proc`, `/sys`, `/dev` — these aren't real folders on
   disk, they're live views into the kernel. Nothing works without them.
2. **Reports memory.** Prints exactly how much RAM the system is using. Your 4 GB target,
   measured from the first second.
3. **Starts a shell** so you have something to type into.
4. **Reaps zombies, forever.** When any program anywhere on the system exits, PID 1 is
   responsible for cleaning it up. If PID 1 ever exits, the kernel panics. So it loops forever.

That's a real init system, in about 120 lines. It is not the one running when
you boot the ISO, and the roadmap above is the story of why.

---

## Seeing the desktop without running it

Both halves render to a PNG, so you can review them from a plain shell:

```sh
./scripts/run-compositor.sh                     # the real thing
starx-compositor --wallpaper-snapshot wp.png 1920 1080
starx-compositor --wallpaper-snapshot wp.png 1920 1080 tide   # or ember, plain
starx-shell --snapshot bar.png 3                # 3 = magnification
```

---

## Where this goes next

- **M1 — done, and since superseded.** Boots to your own PID 1 and a shell.
  First boot 2026-07-29: 42.6 MB at init, kernel 6.12.0, `ps` confirms `/init`
  is PID 1. The ISO now boots systemd instead, for the reasons under
  **About `starx-init`** below; the binary is still built and shipped.
- **M2 — done.** A compositor: talks to the GPU, reads your mouse and keyboard.
- **M3 — mostly.** Real Wayland clients, focus, raise, move, resize, maximize, close.
- **M4 — partly.** Wallpaper and window shadows are in, and the wallpaper
  comes in seven: the capsule composition as drawn, the same shapes turned
  toward blue and green (`tide`) or toward magenta and rose (`ember`), the bare
  ground (`plain`), and three that are not capsules at all — `aurora`, curtains
  of green and teal light; `ridge`, a contour map; and `mesh`, four colours bled
  in from the corners and dimmed toward the middle. Settings > Appearance picks
  one and remembers it; `starxctl 'wallpaper tide'` does the same from a shell.
  Rounded window corners are in. So is blur: every panel the shell draws stands
  on the wallpaper behind it, blurred — see **Glass** below.
- **M5 — done.** The bar: launchers, live window list, clock, CPU and RAM.
  Since then it has had a pass for how it reads. Load and memory were two grey
  boxes, `CPU 0%` and `RAM 2.5G`, most of whose width went on saying which
  reading each one was -- and `2.5G` alone does not answer the question anyone
  asks of it, which is *how much of it*. They are one chip now, a small upright
  meter each with the bare number beside it, blue for load and lavender for
  memory. Every launcher stands on the same faint plate, so the ones with a
  real application icon no longer float while the ones drawn from a gradient
  sit on something. And the date under the clock says `Wed 10 Sep` rather than
  `2026/09/10`: the year was never in question and the number of a month is a
  thing you have to convert.

  It also says something about the network now, which it never did — on a
  machine whose whole point is that it installs real software, whether it can
  reach anything is the first thing you want at a glance. A plug when there is
  a cable, a fan of arcs with the signal in bars when there is a radio, and the
  fan struck through when there is neither. It is read from `/sys/class/net`
  and `/proc/net/wireless`, so it needs no NetworkManager and no process per
  poll, and clicking it opens Settings at Network. The arcs that are not lit
  are still drawn faintly: a fan with its outer arcs missing reads as an icon
  that failed rather than as a signal that is weak. `starx-shell
  --snapshot-net` draws all seven states side by side, because a machine has
  one connection and six of them cannot otherwise be looked at.
- **M6 — done.** A real ISO. Boots on a VM, reaches a login, gets an
  address by DHCP, resolves names, and installs packages from the Ubuntu
  archive. The compositor has a DRM/KMS backend, so the image boots to the
  desktop rather than to a console. Boots from IDE and from SATA. A partition
  labelled `starx-rw` on any visible disk becomes the overlay's upper layer, so
  a stick can keep what you put on it; without one it is a tmpfs as before.
- **M7 — mostly.** `starx-install` puts Starx on a disk: GPT, an EFI system
  partition and a BIOS boot partition so one image installs on either kind of
  firmware, and GRUB written for both. Audio is PipeWire, started with the
  desktop, and `apt install` works on the installed system. It is in the live
  image's start menu and not in the installed one's -- a machine that is
  already installed should not be offering to partition a disk -- so to install
  from an installed Starx onto a second disk, run `sudo starx-install` in a
  terminal. It asks for a password for the desktop account and locks root;
  see **Accounts** below. Sleep and resume work -- `systemctl suspend` and the
  machine comes back with the *same* compositor process still driving the
  screen, which is the session-pause path in `drm.rs` doing the same job it
  does for a VT switch; `vm-test.py suspend` is the check. The start menu
  offers it, next to restart and shut down. Wifi is not done.
- **M8 — started.** What a desktop needs before it is somebody's daily
  driver. Four workspaces are in: keys to switch and to send a window, and
  `workspace` and `send` on the control socket. The bar used to carry four
  marks showing which held work; they were taken out on request -- four small
  shapes in a row read as a loading indicator rather than as four places, and
  nothing about the workspaces themselves changed. Display hotplug is in: the
  compositor listens for the display changing under it and rebuilds at the new
  mode, so resizing the window a VM draws into resizes the desktop -- see
  **When the screen changes size** below. The screen turns itself off after ten
  minutes and comes back on a keystroke, through the connector's DPMS property
  — see **The screen turns itself off** above. Windows have rounded corners.
  The assistant is wired for Tiny 1.2 via `starx-infer` on loopback — see
  **The assistant** above. Drop `tiny12.gguf` into `~/.cache/starx/models/`
  (or set `STARX_MODEL`) before the ISO build so the image carries weights.
  A session that survives the compositor being restarted under it is not.

  Since then: **drag-to-edge snapping** with quarter tiling, and dragging a
  snapped window off its edge to get its own size back; an **Alt+Tab card**, so
  the gesture can be seen rather than only felt; an **overview** on `Super`+`W`,
  every window on the workspace at once; **a calendar** behind the clock,
  where clicking it used to jump to Settings; **glass** -- every panel the
  shell draws stands on the wallpaper behind it, blurred; three more
  **wallpapers**, taking it to seven; **a resolution picker** in Settings >
  Display that actually switches the mode; and **a notification centre** with Do
  Not Disturb, so a notification you did not see is not one you never got. Each
  has its own section above and its own check in `vm-test.py`.
- **M9 — done.** The screen locks. `ext-session-lock-v1` in the compositor,
  the lock screen itself in the shell, and a real PAM conversation behind the
  password — see **Accounts** below for what that guards and what it does not.
  Before it, anyone sitting at a running Starx was the desktop user, and
  `sudo` is passwordless behind the session, so they were root as well.

  Three things about it are worth knowing. It refuses to lock an account with
  no password, on every one of the three routes in, and says why in a
  notification rather than failing silently — a lock screen nobody can open is
  worse than no lock screen. It re-reads `/etc/shadow` while running, so
  setting a password makes locking work without a restart. And the control
  socket answers `err locked` to everything but `help`, `display`, `locked`
  and `lock`: a lock a datagram can walk around is not a lock.

  It also needed a fix underneath it. The rootless build drops the setuid and
  setgid bits that maintainer scripts set, so `unix_chkpwd` was not setgid
  `shadow` — meaning **no unprivileged program on the image could verify a
  password at all**, and `passwd` had been quietly unable to change one.
  `mksquashfs -pf` sets the modes inside the image; `vm-test.py perms` checks
  them.

- **M10 — done.** The model runs on Starx's own runtime. `crates/starx-infer`
  replaced llama.cpp: a GGUF reader, the quantised arithmetic, the llama
  forward pass, the tokeniser and enough HTTP to answer the panel, in one
  binary under 700 KB. The image no longer carries somebody else's inference stack
  in order to run its own model — checked on the shipped filesystem, which has
  no `llama-server`, no `libllama` and no `libggml`.

  `scripts/infer-check.py` is what makes that claim worth anything: both
  runtimes on their own ports, the same greedy prompts, answers compared word
  by word. It said **1 of 5** on the first run, and it was right — temperature 0
  applied the repetition penalty before taking the argmax, so "greedy" was
  argmax over reshaped logits. On `tiny11-Q8_0` it is now 5 of 5, token for
  token.

  The dot products exist twice, scalar and AVX2, chosen at runtime — the binary
  cannot be built for AVX2 because it has to boot on whatever a VM presents.
  That is **4.1x** on the loop the shipped model actually runs, and bit-exact
  with the scalar path, which is checkable rather than hopeful because the
  accumulator is an integer.

  It also has a thread pool now, so `--threads` finally does what it says: the
  threads are made once when the model loads and handed each product without a
  system call. That is another **2.4x at four threads**, and getting there
  meant finding that four busy cores were slower than one idle one — see **Four
  busy cores, slower than one idle one** above, because the answer was not the
  one the numbers first suggested. The unit file no longer names a thread count
  at all: it used to say two, from when more threads made it slower.

  Prompts are read sixteen tokens at a time rather than one, which is another
  **1.22x** on a first question — and a useful negative result. Every prompt
  token reads all 45 MB of weights, so reading each row once and using it for
  sixteen tokens should have been worth several times that. It was not, which
  says the dot products are compute-bound rather than waiting on memory: what
  batching removes is the stall around the arithmetic, and that is about a
  fifth of it. So the next useful thing is better arithmetic per weight, not
  fewer passes over them. The logits and the whole key/value cache come out
  bit-identical either way, which is what makes it safe to do to a prompt.

  It is still slower than llama.cpp, and that is the open work here. What is
  left, measured rather than guessed at by building the same source with a
  piece removed: **attention is 35% of a prompt token** at four threads, and it
  is the one part still scalar and on a single thread. Not the `exp` in the
  softmax, which costs nothing measurable. Splitting the attention heads across
  the pool is the way in, and it keeps every sum where it is — vectorising them
  instead would reassociate f32 addition and cost the token-for-token agreement
  with llama.cpp that is the evidence all of this rests on.

**Read [DESIGN.md](DESIGN.md) before changing how anything looks.** It carries the palette,
the geometry, and the reasoning behind the compositor/shell split — including which readings
are real and which indicators are deliberately absent.

---

## Controls

The compositor owns these; the shell owns what they summon.

| | |
|---|---|
| `Super`+`Return` | new terminal |
| `Super`+`Q` | close the focused window |
| `Shift`+`Super`+`Q` | leave Starx |
| `Super`+`F` | maximise or restore |
| `Super`+`←` / `→` | snap to a half |
| `Super`+`↑` / `↓` | fill / restore |
| `Super`+`1`..`5` | run the bar's first five launchers |
| `Super`+`A` | assistant |
| `Super`+`N` | the notification centre |
| `Super`+`I` | settings |
| `Super`+drag | move a window — let go at an edge or corner to snap it, drag a snapped one off to restore it |
| `Super`+right-drag | resize it |
| `Ctrl`+`Super`+`1`..`4` | go to a workspace |
| `Ctrl`+`Super`+`←` / `→` | the workspace either side |
| `Shift`+`Super`+`←` / `→` | send the focused window there |
| `Super`+`W` | the overview: every window on the workspace at once |
| `Alt`+`Tab` | next window — hold `Alt` and the switcher card stays up |
| `Shift`+`Alt`+`Tab` | the window before it |
| volume keys | louder, quieter, mute |
| `Print` | screenshot |
| click the clock | the calendar |
| click the network chip | Settings, at Network |
| middle-click a taskbar chip | close that window |

**Dragging to an edge snaps.** Left or right edge gives that half, a corner
gives that quarter, and the top fills the screen — reached with the hand
already holding the window rather than with `Super`+arrows.

The corners are worth a word, because the reach is not a square box. Being in
a corner means hard against a *side* — within a few pixels, which is where a
pointer ends up when you shove the mouse at the screen edge — and merely near
the end of it, within about ninety. So ninety pixels down the left edge is
still the top-left quarter, and ninety pixels in from the left along the top is
an ordinary maximise. A symmetric 16-pixel corner would be almost impossible to
hit with a mouse, and the test says which way round it goes because the first
version had it backwards. Two things it deliberately will not
do: a *resize* drag that finishes at the side of the screen is a resize that
finished at the side of the screen, and a `Super`+click that never travelled
more than 24 pixels is not a drag at all — without that, clicking a window
while the pointer happened to be near an edge would rearrange the desktop.
**And dragging one off its edge gives it back.** Pick up a window that is
snapped or maximised, move it more than those same 24 pixels, and it returns to
the size it chose for itself — mid-gesture, under the hand, rather than sliding
a screen-sized window about until you remember `Super`+`Down`. The cursor keeps
the same *fraction* across the window's width rather than the same number of
pixels: grab a maximised window near its right edge and a pixel offset would put
the cursor past the right side of the restored one, so the window jumps left out
from under you at the moment you are trying to place it.

The size it goes back to is written down at the moment it is taken away, and
only then — snapping left, then right, then into a corner is three sizes forced
in a row, and the one worth keeping is the one from before any of them.
Un-maximising with `Super`+`Up` uses the same record, so a window put up and
taken down again now goes home instead of staying in the corner it was
maximised into.

`vm-test.py snap` throws a window at all three edges and at a corner, then drops
one in open ground — a snap that fired on every release would pass a check that
only ever tested edges — and asserts that the one dropped in open ground came
back at the width and height it opened with. That last part is the check that
had nothing in it: it used to drag from the window's middle to the screen's
middle, and a maximised window's middle *is* the screen's middle, so it was a
drag of zero pixels that proved a window which had not moved had not snapped.

The start menu's top-right corner has three controls: sleep, restart, and off.
All three go through the compositor rather than running `reboot` or `suspend`
themselves, so none of them does anything when Starx is running as a window
inside another desktop — where they would be acting on somebody else's machine.

Sleep is the odd one of the three: it is the only one that does not end the
session. The machine comes back with the same compositor process still driving
the screen, which is the session-pause path doing for a suspend what it already
does for a VT switch. It takes no warning colour under the pointer for the same
reason — nothing is lost by clicking it.

---

## Checking a build

The desktop cannot be checked by looking at it — a bar that is drawn wrong and
a bar that is drawn differently than you expected are the same photograph. So
each of these asks one question that has a yes or no answer, inside a VM,
against the image you just built:

**Run this first.** It boots nothing and takes seconds:

```sh
bash scripts/check.sh
```

The unit tests, then every shell script and Python file parsed, then the
`python3 -c` probes that several VM modes embed — Python written inside a shell
command inside a Python byte string, sent over a serial console. Each of those
layers fails in a way that names something else: a typo in the innermost one
produces no output at all from the guest and reads as a broken compositor, and
a file saved with CRLF line endings produces errors about missing files.

`python3 scripts/infer-check.py` is the other check that needs no VM, and it
needs a model rather than a guest — see **The assistant**.

**Check that the guests are getting hardware virtualisation.** Every mode below
adds `-enable-kvm -cpu host` only when `/dev/kvm` is *writable*, and falls back
to TCG — QEMU emulating the CPU instruction by instruction — when it is not.
That is one to two orders of magnitude slower, not a little slower: the model
answered 48 tokens in 32.4 seconds inside a guest that does 164 a second on the
host, and modes with a socket timeout fail for that reason and no other.

It was silent for months. `/dev/kvm` existed, so the path looked available;
what was missing was permission to open it. The modes now print a NOTE saying
so. If you see it:

```sh
sudo usermod -aG kvm $USER      # then start a new login session
```

A guest under TCG also has no AVX2, so `starx-infer` takes its scalar path
there — which means **no timing measured inside a VM says anything about the
runtime's speed**. Use `infer-check.py` on the host for that.

```sh
python3 scripts/vm-test.py live       # boot the disc and see the desktop come up
python3 scripts/vm-test.py install    # put it on a blank disk
python3 scripts/vm-test.py secure     # install with a password, and check it took
python3 scripts/vm-test.py persist    # a live boot keeps what you put on it
python3 scripts/vm-test.py boot       # and boot what the installer left
python3 scripts/vm-test.py shell      # the bar is still running after two minutes
python3 scripts/vm-test.py respawn    # and comes back, with its bar, after a kill
python3 scripts/vm-test.py suspend    # sleeps, wakes itself, same desktop after
python3 scripts/vm-test.py revive     # the desktop returns after the compositor dies
python3 scripts/vm-test.py browser    # Super+2 starts Firefox, and it maps a window
python3 scripts/vm-test.py files      # Super+3 opens Files on your home, not on /
python3 scripts/vm-test.py assistant  # the model starts when asked for, and stops
python3 scripts/vm-test.py ask        # and the panel you ask it from draws
python3 scripts/vm-test.py window     # a window opens and the compositor survives it
python3 scripts/vm-test.py drawn      # a window is painted where the compositor says
python3 scripts/vm-test.py typing     # the compositor can type into that window
python3 scripts/vm-test.py volume     # the volume keys reach the sound server
python3 scripts/vm-test.py clip       # clipboard and primary selection both work
python3 scripts/vm-test.py workspace  # a window sent to another workspace comes back
python3 scripts/vm-test.py cycle      # Alt+Tab goes forward, Shift+Alt+Tab comes back
python3 scripts/vm-test.py switch     # the Alt+Tab card is up while Alt is held, gone when it is let go
python3 scripts/vm-test.py overview   # Super+W shows every window; the ground dims; picking a tile goes there
python3 scripts/vm-test.py resolution # a mode asked for is a frame that size
python3 scripts/vm-test.py centre     # the centre still has what a card showed and stopped showing
python3 scripts/vm-test.py snap       # thrown at each edge and at a corner, and dropped in open ground
python3 scripts/vm-test.py wallpaper  # changing the wallpaper changes the pixels
python3 scripts/vm-test.py apt        # a package installs on the installed system
python3 scripts/vm-test.py gui        # a graphical app from the archive opens a window
python3 scripts/vm-test.py audio      # the sound server is up and owns a sink
python3 scripts/vm-test.py notify     # a notification reaches the session bus
python3 scripts/vm-test.py user       # the session is not root and can sudo
python3 scripts/vm-test.py perms      # the setuid bits a rootless build drops
python3 scripts/vm-test.py lock       # the screen refuses to lock with no password,
                                      # locks once there is one, refuses a wrong
                                      # one, opens to the right one, and lets
                                      # nothing through the control socket meanwhile
python3 scripts/vm-test.py idle       # and locks itself after ten minutes alone
                                      # (which takes ten minutes)
python3 scripts/vm-test.py apps       # the launchers, starxctl, and no installer entry
python3 scripts/vm-test.py logs       # journalctl -t starx shows the compositor
python3 scripts/vm-test.py picture    # frames off the guest's own screen
python3 scripts/vm-test.py bar        # the taskbar is drawn, all of it
python3 scripts/vm-test.py panels     # the menu and settings panels draw
python3 scripts/vm-test.py power      # the shutdown button shuts the machine down
python3 scripts/vm-test.py burst      # a frame a second, to catch what lasts one
python3 scripts/vm-test.py motion     # what moving the mouse costs
```

And two that need a hypervisor with a framebuffer you can trust:

```sh
python3 scripts/hole-check.py         # regions cleared and never drawn into,
                                      # and frames with no bar on them at all
python3 scripts/resize-check.py       # change the display's mode underneath
                                      # the desktop and see whether it follows
python3 scripts/startup-size-check.py # change it *while the desktop is still
                                      # starting*, which is a different fault
```

Those last two look alike and are not. `resize-check` pokes a desktop that is
already up. `startup-size-check` fires hints from the instant the VM powers on,
so some of them land in the window between the compositor choosing a mode and
it beginning to listen for the mode changing — a window in which a change is
heard by nobody, and which never gets a second event.

Worth knowing how far that goes. Every check in this project ran the VM
headless, and **headless VirtualBox sends no size hint at all**: the guest came
up at the connector's default and stayed there, correct by accident. A GUI boot
hands the guest the window's saved size exactly as the graphics driver
initialises. So a whole configuration went untested, and it took a photograph of
a real screen to notice.

What has *not* been shown is that anything falls into the startup hole. With
`data.reconfigure()` removed from `drm.rs` on purpose, `--sweep 4-14` came up
correct on all eleven boots — the window is about a tenth of a second wide and
nothing aimed at it landed. The guard stays because a display change is never
repeated, so one missed is missed for the session; but it is a guard against a
hole in the ordering, not a fix for a fault anyone has reproduced.

It counts two different faults, because for a while it only counted one. A
region cleared and never drawn shows the clear colour, which nothing else on a
finished desktop does -- that is the hole count. But an element that is simply
*missing* from a frame leaves the wallpaper showing through where it should
have been, and wallpaper is not the clear colour, so a bar that blinks out of
two frames in five produced a hole count of zero and a clean bill of health.
The second number is how many captured frames have no bar on them at all.

The `wallpaper`, `panels` and `bar` checks are the ones that look at pixels, and they
do it without leaving the guest: they ask the compositor for a screenshot of
its own composited frame and read named pixels out of the PNG. That is a
picture nothing else can argue with -- the hypervisor's screendump has been
caught inventing faults the compositor's framebuffer does not have.

It cannot answer everything, though. That screenshot is drawn fresh, with a
damage tracker that has no history, so every element is redrawn into it -- a
region the real frame cleared and never drew into would be filled in. Holes
are the one question that has to be asked from outside the guest.

### When the screen changes size

A compositor picks its connector and its mode once, when it starts. If nothing
listens afterwards, everything works and nothing looks broken -- the desktop is
simply the size it was at startup, for as long as it runs. Resizing the window
a VM draws into did nothing at all.

It listens now. A udev change event on the DRM device re-probes the connector,
and if the preferred mode is not the one being driven, the surface, the
`DrmCompositor` over it and its damage tracking are all built again at the new
one. The old pipeline is only dropped once the new one exists, so a modeset
that fails leaves a working screen at the wrong size rather than no screen.

Both backends then run the same relayout, which is the point of it being one
function: the bar is a layer surface anchored to a width that no longer exists,
a maximised window is still holding the old screen's dimensions because nothing
has told it otherwise, and the pointer is remembered as a coordinate, which a
smaller screen can leave outside itself. The winit backend had been updating
its output's mode and doing none of that since it was written.

**Testing it needs the VBoxVGA adapter.** This is the part that cost the most
to find. Mode hints reach a guest with no Guest Additions in it only through
HGSMI, and only the legacy adapter serves them:

| adapter | what happens |
|---|---|
| `vmsvga` | nothing reaches the guest. The host logs `SetVideoModeHint`, and no uevent is emitted at all -- delivery needs `VBoxDRMClient`, which ships with Guest Additions. |
| `vboxsvga` | the guest driver says `hgsmi_get_mode_hints failed: -5`. A hotplug event *is* emitted, and the connector still reports the mode it had. |
| `vboxvga` | works. |

The middle row is the trap: the event arrives, so the compositor wakes up, and
the connector's answer is unchanged, so it correctly decides there is nothing
to do. A backend that does everything right is indistinguishable from one that
does nothing. Set the adapter before concluding anything:

```sh
VBoxManage modifyvm Starx --graphicscontroller vboxvga
```

`motion` is the odd one out: it measures rather than looks. It moves the
pointer inside a four-pixel box, where nothing it does can change what is
drawn, and reads the CPU both the compositor and the shell spent doing it --
against a control phase of the same length with the pointer sitting still. A
desktop that costs more to look at than to leave alone is one that will drop
frames, and dropping frames is what flicker is. It is also the check that
catches a rendering "fix" that buys its picture with the whole machine.

That last one counts pixels of the compositor's clear colour. The wallpaper
covers the whole output, so none should ever reach the screen; every one that
does is a rectangle that was cleared and left empty. It is the only check here
with no judgement in it, and it is how a flicker that survived a night of
guessing was finally pinned down.

---

## How long it takes to boot

```sh
python3 scripts/boot-time.py 3     # three runs, best/median/worst
```

It watches the VM's screen from the host and reports when the wallpaper and
then the bar appear. It has to work that way round. The guest's own clock is
not usable here: VirtualBox's timekeeping watchdog marks the TSC unstable
partway through every boot, `CLOCK_MONOTONIC` jumps about fifteen seconds, and
the two CPUs then disagree by that much -- so `systemd-analyze` reports a boot
twice as long as the one that happened, and `dmesg` timestamps alternate
between two series with fictional gaps between them. A frame's arrival time on
the host is not subject to any of that.

Measured against the previous boot path with the same script, same host, same
session -- because a single run of this proves nothing at all:

| | old | now |
|---|---|---|
| to a usable desktop | 20.7 - 21.8s | 13.9 - 14.3s |
| of that, after the guest's first instruction | 15.3 - 16.4s | 8.7 - 9.1s |

Best observed is 13.91s, and it is repeatable: eight consecutive runs gave
13.91, 13.92, 13.94, 14.11, 14.23, 14.28, 14.61 and 17.12s. The tail is the
host, not the image -- see the note on measuring, below.

**The model no longer starts at boot at all**, so the question below is now
historical. It was answered on boot time, and boot time turned out to be the
wrong axis: the service was costing 126 MB of resident memory -- a fifth of an
idle machine -- for a panel most sessions never open. It is no longer enabled,
and the shell starts it when the assistant panel is opened. See "What it
costs". The measurement is kept because it is the honest record of what was
asked and what came back, and because the boot-time answer is still the answer
if the unit is ever enabled again.

**Does the model cost any of this?** It was the obvious suspect: `starx.service`
is `Type=simple`, so `After=starx.service` releases `starx-model.service` almost
at once, and it starts reading 82 MB off a compressed squashfs while the
compositor is still coming up. `Nice` and `CPUWeight` do not govern I/O.

Measured, and no. Six boots of the same installed disk on QEMU, alternating the
service between enabled and masked, reading the compositor socket's own mtime
against `btime` from `/proc/stat` -- both written down by the guest when they
happen, so it does not matter that the harness types its command a minute later:

| | socket ready | userspace, per `systemd-analyze` |
|---|---|---|
| model masked | 19, 21, 21s | 15.11, 16.81, 15.05s |
| model enabled | 20, 25, 14s | 15.57, 20.28, 10.93s |

The fastest boot of the six had the model enabled. Run-to-run noise on this
host is about 10s and swamps whatever the service costs, which is the honest
way to say it: not "free", but smaller than this instrument can see.

QEMU rather than VirtualBox for that A/B, deliberately. The guest clock is the
measurement here, and it is only untrustworthy under VirtualBox -- see the top
of this section. Under QEMU with KVM, kvmclock is stable and the guest can time
itself.

**That result does not automatically carry to VirtualBox, and this is not
settled.** The QEMU guest has four CPUs and the VirtualBox one has two, and the
service no longer names a thread count — it takes every CPU up to four — so
inference is all of the small machine and all of the large one, which is
exactly the case where the nice value has to do the work on its own.
The numbers above were taken on the machine where the A/B was possible, not on
the machine where the pressure is worst. Settling it needs two ISOs, one built
with `STARX_MODEL` pointing at nothing, measured against each other on
VirtualBox; the tree keeps files between builds, so the model has to be removed
from `rootfs/usr/share/starx/models` by hand or the skipped stage still ships
it.

Where the time goes. The first figure is what a stopwatch sees; the rest is
guest time, and everything before the guest's first instruction belongs to
VirtualBox rather than to Starx:

| | |
|---|---|
| VirtualBox starting itself, before the guest runs | 5.4s |
| BIOS | 0.1s |
| GRUB | ~0.4s |
| loading the kernel and initrd | 0.45s |
| kernel, to running the initramfs | ~3.0s |
| initramfs | 0.1s |
| systemd and the compositor, to a drawn bar | ~4.8s |
| **guest total** | **~8.7s** |
| **from `startvm`** | **~14.1s** |

The compositor's own share is itemised in `journalctl -t starx`, because it is
not where anyone guesses: taking the seat and opening the GPU is 90ms, EGL and
the renderer 160ms, setting the mode 30ms. The other 1.23s is a single call,
`GbmDevice::new`, which dlopens Mesa's driver -- and on a VM with no 3D that
means llvmpipe, and 143 MB of LLVM to relocate. That is now the largest thing
in the boot that Starx controls.

What came out to get there:

* **The GRUB menu.** Three seconds of watching a list of two entries, at every
  boot, and the single largest item in the budget. `timeout=0` with
  `timeout_style=hidden`, which still shows the menu for a held SHIFT.

  `hidden` has a cost of its own, and where it does not apply is the useful
  part. Measured with an echo either side it takes 3.006 seconds against 3
  milliseconds without it -- but only with a serial console attached, which is
  GRUB polling the serial terminal for that keypress. With the serial port off,
  which is how this image normally runs, removing it changed nothing: 8.71 to
  8.76s of guest time either way, over eight runs each. So it stays, and what
  is worth knowing is that **every serial trace of this boot carries three
  seconds a normal boot does not** -- enough to make a phase look like the
  problem when it is not.
* **`dpkg --configure -a` on every boot.** The rootless build unpacks packages
  without configuring them, and a live image keeps nothing, so the stamp file
  saying it had been done never survived: `starx-firstboot` reconfigured about
  110 packages at every boot, for minutes, on the other of the two CPUs while
  the desktop was coming up. `iso/finish-rootfs.sh` now does it once, at build
  time, in a chroot. It also fixed something unrelated: polkitd's configure
  step is what registers polkit, and with it never having run there was no
  polkit and no logind session on the image at all.
* **Rebuilding caches nothing had cached.** `ldconfig` (2.6s), the udev
  hardware database and the journal catalog are each guarded by
  `ConditionNeedsUpdate=/etc`, which was true forever because nothing ever
  wrote the stamp. They are built at build time now and the stamp is written
  last, after the Starx binaries land in `/usr`.
* **Sixteen module loads and a flat one-second sleep** in the initramfs, for
  USB and SD controllers, on boots from a CD that never touch either. Loaded
  now only when a first pass over the core devices finds nothing.
* **A device scan for a disc GRUB had already booted from**, and `all_video`
  plus `gfxterm` setting a graphics mode the kernel replaces a moment later.
* **`useradd` and seven `usermod`s** in front of the desktop, at every boot, to
  reach a state that was identical every time. The account is in the image now
  and `systemd-tmpfiles` hands it its home directory during sysinit.
* **Seven systemd generators** for hardware this image cannot have --
  cryptsetup, veritysetup, integritysetup, hibernate-resume and three more --
  each forked and exec'd off a compressed squashfs before the first unit runs.
* **The layout of the archive itself.** squashfs stores files in the order they
  were written and the kernel reads them back with ordinary readahead, so a
  boot walking from `/sbin/init` to systemd's units to udev's rules to Mesa to
  the fonts was jumping around 372 MB and paying a seek and a fresh 1 MB block
  at every hop. `mksquashfs -sort` now places those 510 files first, in the
  order they are read. Median 16.7s to 14.9s, and worst-of-six 21.6s to 17.5s
  -- it was aimed at the variance and that is mostly what it took.

Two of these are VirtualBox settings rather than image changes, and they are
worth having on any VM you test in:

```sh
VBoxManage modifyvm Starx --biosbootmenu disabled
VBoxManage modifyvm Starx --bioslogodisplaytime 1
```

Things that looked obviously right and were not, kept here so they are not
tried again:

* **UEFI instead of BIOS.** The ISO has both boot records, and firmware reading
  a filesystem ought to beat GRUB reading one through INT13. On this hypervisor
  it is nearly twice as slow: 31.9s against 18.2s off the same image.
* **A smaller squashfs block size.** A block is the unit of decompression, so
  pulling one 400-byte unit file out of a megabyte should be waste, and boot is
  hundreds of small scattered reads like that. 128K blocks measured 1.5-2s
  *slower* over five boots each, and made the ISO 29 MB bigger: zstd has less
  to work with per block, and reading more compressed bytes off an emulated CD
  costs more than decompressing fewer.
* **Ordering libLLVM early.** The compositor spends 1.23s in `GbmDevice::new`
  dlopening Mesa, which pulls in 143 MB of LLVM, so placing that file with the
  rest of the Mesa stack looked like the next win. It moved the number by 26
  milliseconds. The cost is relocating and initialising the library, not
  reading it, and no layout fixes that.
* **Loading the kernel faster.** 15 MB off an emulated CD through the BIOS
  sounds like seconds and measures 0.45s.
* **Avoiding the legacy graphics adapter.** Display hotplug needs `vboxvga`
  (see above), and a 1996 VGA card emulated in software looked like an obvious
  thing to pay for it with. It costs nothing measurable: interleaved against
  `vmsvga` under identical load, both came in at a 20.4s median and their best
  runs were 19.59s and 19.58s. Interleaved, because the host was busy at the
  time -- the spread between two runs of the *same* adapter reached 13 seconds,
  which is far wider than anything being compared. A straight before-and-after
  would have "measured" whichever one happened to run in the quieter minute.

The first six seconds are not Starx and cannot be made into Starx: VirtualBox
spends 5.4s starting Qt and setting up the VM's memory before the guest's
first instruction runs, and its BIOS takes more after that. The script reads
the moment of that first instruction out of `VBox.log` and reports it
separately for exactly this reason.

**The commonest reason the host is not quiet is the last measurement.**
`one_run` powers the VM off before it starts one, so runs inside a single
invocation do not tread on each other — but for a long time nothing stopped the
*final* one, and every invocation left a 4 GB VM running afterwards without
saying so. The next measurement then shares the machine with it. That is the
worst shape a measurement fault can take: it lands on the run after the one that
caused it, only sometimes, and the symptom is a spread wide enough to look like
a regression in the image. A five-run pass taken against one of those leftovers
gave 13.74s best against 27.83s worst and read exactly like one. The poweroff is
now in a `finally`, so an interrupted run cleans up too — which is when a
leftover is least likely to be noticed. If a measurement looks strange, check
`VBoxManage list runningvms` before believing it.

**Measure on a quiet machine, and take more than one run.** A busy host does
not cost the boot a little: the same image measured 14s against a quiet host
and 32s against one running a game and a disk scanner, and one run in between
could not start the VM at all.

The host's file cache is in the measurement too. A freshly written 392 MB ISO
is not in it, and the first two boots off one measured 31.4s and 21.9s where
the next four measured 13.92, 13.99, 13.94 and 13.93. The script reads the
attached ISO through once before timing anything, which helps -- but the VM
then allocates 4 GB and can evict what was just cached, so it is not a cure.
Compare best-of-N, not single runs.

---

## If something breaks

**The desktop is drawn smaller than the screen** — black to the right and
below, the bar floating in the middle of nowhere rather than along the bottom.
Ask the machine rather than guessing:

```sh
starxctl display
```

It prints the output's mode and size and every layer's geometry. If the output
is 800x600 and the bar's layer is 640 wide, the shell did not follow a mode
change; if the output itself is 640x480 inside a larger screen, the compositor
never learned the mode changed. They look identical on a monitor and are
different faults, which is why there is a verb for it.

`journalctl -t starx` has the same answer in a different form — the compositor
prints `[starx] VGA 1152x864@60` on the way up, naming the connector and the
mode it chose. Ask that too, because the two disagreeing is itself informative:
the mode in the log with a different size in `display` means something changed
after startup and the change was mishandled.

One warning about asking either of them: **wait for the compositor before
believing a negative.** A probe run at the login prompt can easily beat the
desktop to it, and `no starx control socket` then means "not yet", not "not
working". Two separate diagnoses here were wrong for exactly that reason — one
of them convinced me the journal was dropping output, when the truth was that
I had asked before there was anything to drop.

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
