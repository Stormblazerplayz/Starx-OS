# Starx — design spec

**Charcoal ground. Gradient capsules. A floating bar.**

Preview either half without a running compositor:

```sh
starx-compositor --wallpaper-snapshot wallpaper.png 1920 1080
starx-compositor --wallpaper-snapshot wallpaper.png 1920 1080 tide
starx-shell --snapshot bar.png 3          # 3 = magnification
starx-shell --snapshot-menu menu.png      # the start menu in every state, and a sheet of it opening
starx-shell --snapshot-switcher card.png  # Alt+Tab, and card-sheet.png: the highlight in flight, and a long row scrolling
starx-shell --snapshot-lock lock.png      # the lock field at chosen moments: dots arriving, a refusal, "checking"
starx-shell --snapshot-toasts toasts.png  # the notification stack
```

Both write a PNG. Every visual fault fixed so far was found this way rather than
by squinting at a screenshot.

---

## History

The first spec called for teal/aqua liquid glass, and the first implementation
hand-painted the shell into CPU textures — signed-distance-field glyphs and a
5×7 bitmap font. That was a quality ceiling, not a quality gap: real desktops
render their shells with real fonts and a real vector rasteriser.

The palette below replaces the teal one. The architecture below replaces the
hand-painted one.

---

## Palette

| Token | Value | Applies to |
|---|---|---|
| `ground` | `#1E1F28` | Wallpaper base, faintly blue charcoal |
| `panel` | `#12131C` @ 69% over blurred wallpaper | The bar |
| `panel-menu` | `#14151F` @ 84% over blurred wallpaper | Start menu |
| `panel-page` | `#12131C` @ 83% over blurred wallpaper | Settings, Assistant |
| `panel-card` | `#12131C` @ 86% over blurred wallpaper | Notification cards |
| `violet` | `#8B5CF6` | Capsules, Files launcher |
| `indigo` | `#6366F1` | Capsule gradient partner |
| `sky` | `#5AA5EC` | Capsules, focused window chip |
| `cyan` | `#0EA5E9` | Capsules, Terminal launcher |
| `blue` | `#2563EB` | Capsules, the Firefox launcher |

**Browser.** `crates/starx-browser` is a workspace member again and is intended to ship: Starx chrome around WebKitGTK. The bar still has a Firefox launcher (`blue`); the crate is the path back to a Starx-owned browser. Building it needs `libwebkit2gtk-4.1-dev` (see `scripts/setup.sh` and `scripts/browser-deps.sh`).
| `magenta` | `#D946EF` | Capsules, Calculator launcher |
| `pink` | `#E879F9` | Capsules |
| `lavender` | `#C4B5FD` | Capsules, Editor launcher |

Text is `#ECEEF6` primary, `#A8B0C8` secondary, `#96A2B6` tertiary.

### Surfaces the shell owns

| Surface | Layer | Anchor | Opened by |
|---|---|---|---|
| bar | Top | bottom, 14px margin, exclusive | always |
| start menu | Top | bottom, clear of the bar | the Starx button |
| Settings | Overlay | none, so centred | `Super`+`I`, the menu, the calendar |
| calendar | Overlay | bottom, clear of the bar | the clock |
| Assistant | Overlay | none, so centred | `Super`+`A`, the menu |
| Alt+Tab card | Overlay | none, so centred | the compositor, while Alt is held |
| notifications | Overlay | top right, 14px margin | a card arriving |
| notification centre | Overlay | top right, 14px margin | the bell, `Super`+`N` |
| lock screen | its own protocol | whole output | `Super`+`L`, the menu, the idle timer |

The overview is not in that table, and the omission is the point: it has no
surface of its own. What is on screen is the client windows themselves, scaled
down and moved, so the previews are live and there is no second copy of a
window to keep in step with the first. See `crates/starx-compositor/src/overview.rs`.

The notifications and the centre share a corner, so they never share a moment:
opening the centre takes the cards down, and a notification arriving while it is
open goes to the top of the list rather than putting a card over the panel that
already lists it.

The calendar is bottom-anchored and centred rather than placed above the clock
it belongs to. The bar is centred and its width depends on how many windows are
open, so "above the clock" is a moving target — and the glass under every panel
here is sampled from `anchored_at`, which knows this one shape. A panel that
picked its own position would need its own backdrop arithmetic to go with it.

### Glass

Every panel stands on the wallpaper behind it, blurred. Two alphas per panel,
not one: the first is how solid it looks when there is no backdrop to stand on,
the second is how much of the backdrop may show through before the text on top
stops being comfortable to read. They answer different questions, so neither is
derived from the other.

A Wayland client cannot read the screen underneath it — there is no protocol for
that and there should not be, since a surface that could read the screen could
read every other window on the machine. The shell does not need one. The
wallpaper is arithmetic: `starx-wallpaper` turns a style and a coordinate into a
colour with no image file and no randomness, so the shell asks the same function
the compositor asked and gets the same answer to the byte. `crates/starx-shell/src/glass.rs`
builds it once per wallpaper at a sixth of the screen's size, blurs it three
times, and every panel takes its own rectangle out of that one picture.

So it is glass over the *wallpaper*, not over windows: a window slid under the
bar still disappears behind it. Real blur-behind-windows means the compositor
drawing the shell's background, which is a much larger change; this is the part
that is honest to do from the client side, and it is the part that is on screen
almost all the time.

## Geometry

| Token | Value |
|---|---|
| `bar.height` | 46px |
| `bar.margin` | 14px from the screen edge — it floats |
| `radius.bar` | 15px |
| `radius.tile` | 9px |
| `radius.window` | 18px |
| `tile` | 32px, 6px apart |
| `chip.height` | 30px |
| `meter` | 6×16px upright, 6px to its number, 11px between the pairs |
| `calendar.cell` | 36px square, seven columns by six rows |
| `section.gap` | 12px, with a 1px divider centred in it |
| `shadow.cast` | `0 24px 60px -18px` @ 55% |
| `shadow.contact` | `0 2px 8px` @ 22% |
| `ring.focus` | 1.6px `sky` @ 85%, hugging the window edge |

**Edges.** The specular highlight is a vertical gradient *on the border stroke*
(64 → 22 → 12 alpha, top to bottom), not a separate highlight bar. A straight
bar cannot follow a rounded corner and leaves a visible notch where it stops.

**Shadows are analytic.** The distance to a rounded rectangle has a closed form,
so softness is a smoothstep over that distance — no blur pass. Two layers: one
shadow reads as pasted-on, two read as floating.

**Wallpaper styles rotate the hue, not the composition.** `capsules` is the
arrangement above as drawn. `tide` (−60°) and `ember` (+45°) put every capsule
colour through the same luminance-preserving hue rotation, so the shapes, their
overlaps and their gradient directions are untouched and only the palette moves;
`plain` is the ground with nothing on it. The arrangement is the design and the
colour is a preference, which is why nothing here can produce a composition the
reference did not. Settings > Appearance picks one, and the swatch it draws
carries `cyan` and `magenta` through that same rotation rather than an
approximation of the result.

**The calendar is six rows whatever the month.** Five would do for a month that
starts early, and a panel whose height followed the month would move the button
out from under the pointer between one click and the next. The days either side
are drawn faintly rather than left out: a grid that begins with four blanks
reads as a grid that failed to load. Nothing about a date is clickable, because
there is no calendar store behind it and a control that does nothing is worse
than a date you can only read.

**The ground is dithered.** The vignette falls off across the whole frame, which
is a far slower ramp than 8 bits hold: rounded straight it draws concentric
rings. A 4×4 ordered dither of half a step before the round scatters each band
edge into the next. Ordered rather than random, because the texture is
regenerated on every resize and a wallpaper that came back subtly different each
time would keep the damage tracker redrawing the whole output. The rings were
invisible under the capsules and obvious the moment `plain` existed.

---

## Architecture

Starx is two programs, and the split is the point.

**`starx-compositor`** owns the hardware and the windows: Wayland server,
window management, input routing, the wallpaper, and window shadows. It
implements `wlr-layer-shell` so shells can anchor to screen edges and reserve
space, and `ext-foreign-toplevel-list-v1` so they can see what is open.

**`starx-shell`** is a layer-shell *client*. It draws with `tiny-skia` (real
antialiased vector paths and gradients) and `fontdue` (real glyph
rasterisation) — both pure Rust, so the shell installs with cargo alone and
needs no system graphics or text stack. Restyling it does not mean recompiling
the compositor.

One `Layout` drives both painting and hit testing, so a tile can never be drawn
somewhere the click handler is not looking.

### Two backends, one of which is the OS

The compositor has two frame loops. **winit** runs it as a window inside
another desktop and is what development uses; **DRM/KMS** (`--drm`) owns the
display and is what the ISO boots. `build_elements` is shared — the scene is
written once — but the loops around it are not, and anything added to one is
simply absent from the other with nothing failing to compile.

That is not theoretical. `screenshot` — the control verb, the Print key, and
the **Screenshot** entry in the start menu — was serviced only in the winit
loop. On every ISO ever built the compositor answered `ok` and wrote no file,
and it went unnoticed because every check that looked at a picture took it
through the hypervisor instead of asking the compositor for one. When adding
anything to a frame loop, look for it in `drm.rs` before believing it works.

### The control socket

`ext-foreign-toplevel-list` is deliberately read-only: it can name a window but
not raise one, and Smithay does not implement the wlr management protocol that
can. So the two halves share a private datagram socket, keyed by the Wayland
socket name — a shell always reaches the compositor that spawned it, even with
several instances running.

- Shell → compositor: `focus <id>`, `close <id>`
- Compositor → shell: `focused <id>`, sent only on change

The shell binds its own address as well as connecting, so one socket carries
both directions and the compositor learns where to reply from the first message.

**Anything the socket reports out of a cache has to be refreshed before the
socket is read, not after.** `list` reports which window has focus by comparing
against `reported_focus`, and that is recomputed once per pass of the event
loop. It used to be recomputed *after* the pass had already answered the
socket, so a query arriving in the same pass as a focus change was told where
focus had been a moment earlier — which made Shift+Alt+Tab look broken for as
long as it took to find, while the cycling itself was correct the whole time.
`report_focus` is now called on both sides of `drain_control`: before, because
`apply_actions` can move focus; after, because a verb can too. The general rule
is `refresh(); serve();` and never the other way round.

**Replies are not sent from the socket that talks to the shell.** A datagram that
has been sent and not yet read counts against the *sender's* send buffer, about
200 KB. While the screen is blanked the shell gets no frame callbacks and does
not read its socket, so everything the compositor tells it piles up, and when
the pile reaches the limit that socket can send nothing at all -- including the
replies to `starxctl` and the agent. A machine left blank stopped answering its
own control socket (found by flooding Alt+Tab reports at a blanked machine: it
went silent on round 81 with the compositor sitting idle) until a key or a
pointer woke the screen. Replies to everyone but the shell now go out on a
socket of their own (`replies`), the shell's pointless answers to its own `chips`
messages are not sent at all, and a quarter of a second after the screen wakes
the compositor tells the shell everything again (`resync_shell`), because
whatever was sent while it could not listen was either queued behind a full
buffer or dropped.

**An Alt release has to be honoured when the Tab that opens the switcher has been
seen but not yet acted on.** Actions run once per pass, after that pass's input
has been read. A chord that arrives whole -- as a script sends it, as a bot's
`alt+tab` arrives, or as a quick one is delivered by a machine that stalled --
reaches the release with no switcher yet, and the old check
(`switcher.is_some()`) let it go by. The Tab then opened a card that nothing
would ever close: 25 of 25 back-to-back bursts left it on the screen until
something was clicked. The end is queued behind the cycle now, so the same pass
opens the switcher, lands on the next window and closes it.

**Children are reaped.** Every terminal, browser and the sound stack the compositor
starts used to be dropped on the floor, and a child that exits without being
waited for stays in the process table until its parent does: one zombie for every
window ever closed (seen as a column of `[foot] <defunct>` after a test session).
They are kept in
`Starx::children` now and collected once a second (`reap_children`); the bar has
its own handle and is supervised separately.

**This is a stopgap.** It goes the moment a standard protocol covers it.

**Except while the screen is locked, when it is an allow-list.** The verbs above
can spawn programs, type keystrokes, click, close windows and photograph the
screen, and the socket is reachable by anything running as this user — which,
behind a passwordless `sudo -n`, is anything at all. So a locked compositor
answers `err locked` to everything but `help`, `display`, `locked`, `lock` and
`unlock <password>`. `lock` is on the list only because it is already true: it
answers `ok` and does nothing, so a caller making sure the screen is locked is
told that it is rather than turned away.

Allowing rather than denying, deliberately: a deny-list grows a hole every time
a verb is added, and the hole is silent. This way a new verb is locked out until
somebody has thought about it.

---

### Locking the screen

The lock is `ext-session-lock-v1`, which puts the boundary in the right place:
the *client* holds the lock object, and the session stays locked if that client
dies. Starx honours that rather than treating a dead lock screen as an error to
recover from — recovering would mean unlocking, which is the one thing a lock
must not do by accident.

Which makes the split the protocol's, not ours:

- The **shell** draws the lock screen and owns the password field. It asks for
  the lock, and it is what eventually sends `unlock_and_destroy`.
- The **compositor** decides what is on the screen and whether a password is
  right. While locked it draws the lock surface *alone* — a missing lock surface
  is a blank frame, never a fall-through to the desktop — and it turns off the
  entire shortcut table rather than a chosen subset.
- The **password** crosses between them once, as one datagram, and is scrubbed
  from both sides as it goes.

Checking it is PAM, through `dlopen("libpam.so.0")` rather than a link, so the
build needs no `libpam0g-dev` and a machine without PAM fails as "cannot
authenticate" rather than as a build that cannot be produced. PAM and not
anything cheaper: it knows about yescrypt, expired accounts, and whatever this
machine has been configured to require, and every part of that is a way to be
wrong. The `starx` service file includes `common-auth` and `common-account`, so
a policy set later applies here without this being touched.

The codes PAM returns go to the journal; the screen is told only "no". "No such
user" and "wrong password" told apart is a way to enumerate accounts from a
locked screen.

And the same PAM answers a question asked before any of that: **does this
account have a password at all?** If it does not — the live image, where nobody
has one — then every route to the lock screen is refused, because a lock screen
with nothing behind it is one the reset button is the only way past. All four
routes, not the obvious three: `Super`+`L`, the idle timer and the socket verb
check a flag, and `SessionLockHandler::lock` checks it again, because the start
menu goes straight to the protocol and passes none of the others. Refusing
there means dropping the `SessionLocker`, which is how the protocol says no.

The answer is not cached until reboot. A thread watches `/etc/shadow` and
re-asks PAM when it moves, so `passwd` during a session makes the screen
lockable a couple of seconds later — which matters because "set a password" is
exactly what somebody does after being told the screen will not lock without
one. Watching the file rather than polling PAM keeps that free: a failed
authentication is slow on purpose, and this only pays for it when the answer
could actually have changed.

**A locked account is not an account with a password.** Starx Lite's `orbit`
user is created locked (`!` where the hash would be: nobody logs in, init starts
the session). PAM refuses an empty try for it exactly as it refuses a real
password's, so the check above read "has a password", the idle timer asked for a
lock after ten minutes, and the lock screen came up with nothing that could ever
open it — "Wrong password" to everything. Seen on 2026-10-06 on a Lite machine
left alone. `has_password` (`auth.rs`) now also asks `passwd -S`, which is setuid
and can read what this process cannot: status `L` or `LK` means locked, which
means no password, which means the screen still blanks when idle but cannot lock.
If the tool is missing or says something unexpected the answer stays the old one
(it locks), because a lock that fails closed is the safer mistake. Three unit
tests pin the parsing; the lock itself was not re-tested on a locked account,
because the fixed machine no longer locks.

**An open lock screen, for an account with no password** (Storm, 2026-10-06:
"make a lock screen that has no password"). Everything above refuses to lock an
account with nothing behind it, and that is still right for a screen that is
meant to keep someone out. This is the other thing: a lock screen as a place
for the desktop to rest — the clock, the account's name, one button — that opens
with Enter, Space or a click. It keeps nobody out, and says so: where the
password field would be there is a button, and under it "Press Enter or click to
unlock". It is not dressed as a lock; the reason the password screen refuses an
empty password (a screen that looks protected and is not) does not apply to a
screen that makes no claim.

- `auth::lock_policy` decides, once per answer from PAM: a password is always
  asked for; for an account without one the boot line's `starx.lock=open|off`
  wins, then `~/.config/starx/lock` (one word), then the default — **open
  everywhere except Starx Lite** (`starx.lite=1`), the bots' image, where the
  screen only blanks. A lock screen in front of a bot's work stops the bot, which
  is the reason Lite never locked in the first place. A machine that runs the
  Lite image for a person (Storm's `starx-win`) opts in with
  `"cmdline_extra": "starx.lock=open"`.
- The compositor holds the verdict as `LOCKABLE_OPEN` beside yes and no. All four
  routes to the lock treat it as lockable. When the lock is granted the compositor
  tells the shell `lock-mode open`, so the first frame is already a button.
- The shell asks to open with its own verb, **`unlock-open`**, not an empty
  `unlock ` — control messages are trimmed on the way in, so an empty password
  never arrives as one, and a machine with a password must have no spelling of
  "no password" at all. The compositor answers yes only if the account really
  is open; anything else is `err not open`.
- A click or key in the first 600 ms after the screen appears is ignored, so the
  release of the click that chose "Lock" cannot open it before anyone has seen it.

---

## What is real, and what is not

Everything the bar displays is measured. Launchers spawn actual processes. The
clock reads `localtime_r`, so it is the machine's timezone rather than UTC. CPU
comes from differencing `/proc/stat` jiffies between samples; memory from
`/proc/meminfo` `MemAvailable`, which is the honest figure — `MemFree` alone
ignores reclaimable cache and badly overstates usage.

**There is no battery or bluetooth indicator, on purpose.** In development
Starx runs nested under WSLg, and on the ISO it runs in a VM — neither has a
battery, and neither has a radio. Those readings would be invented, and a bar
that displays a number it did not measure is worse than one that omits it. They
belong on a machine that has the hardware, read from `/sys/class/power_supply`
and friends.

**The network chip is there, and it is there for the same reason.** This
paragraph used to rule it out alongside the other two, on the grounds that a VM
virtualises networking — but a virtualised interface is a real interface. The
kernel says whether it is up, whether it is wireless, and what the signal is;
`/sys/class/net` and `/proc/net/wireless` are as measured as `/proc/meminfo`,
and "offline" is a true statement about a machine with nothing up rather than a
placeholder for one. Nothing is asked of a daemon and nothing is spawned per
poll, so it costs two small reads beside the load figure.

Three details follow from the same rule. Signal is `Option<u8>`: a driver that
will not report quality — every `mac80211_hwsim` radio, and some real ones —
gets a fan drawn at one uniform weight, not three bars nothing measured. Wired
beats wireless when both are up, because the cable is the connection in use.
And the arcs that are not lit are still drawn faintly, which is a drawing
decision rather than an honesty one: a fan with its outer arcs missing reads as
an icon that failed rather than as a signal that is weak.

**The assistant answers from a model on the image, and that model is Tiny 1.2.**
The ship name is `tiny12.gguf` in `/usr/share/starx/models`, served on loopback
by `starx-infer` — Starx's own runtime, which replaced llama.cpp so the image
does not have to carry somebody else's inference stack to run its own model.
Place the GGUF at `~/.cache/starx/models/tiny12.gguf` (or `STARX_MODEL`) before
building the ISO; Thunderhead stays optional later. The panel has spoken that
HTTP shape since before there was anything to answer it, so neither integrating
the model nor later changing the engine underneath it touched any drawing code:
`starx-infer` takes llama-server's flags and speaks its two request shapes on
purpose.

What integrating the model *did* change is the request: a base model has never
been taught that a reply ends, so without a stop list it writes the next `###`
heading and holds both sides of the conversation until the token limit. The
panel sends one.

The panel also waits rather than refusing. The model is not loaded at boot —
126 MB for something most sessions never open — so opening the panel starts it,
and the first question of a session usually arrives while the weights are still
being read. The server says 503 until it is ready; the panel shows "loading the
model" and asks again itself, because telling a person to retype their question
because the machine was not ready is not an answer.

The same honesty applies here as to the missing battery indicator. The panel
looks like a chat window; the thing behind it writes fluent English and gets
facts wrong, and asked for the capital of France does not say Paris. That is
worth stating in the README rather than discovering, and it is a property of
this checkpoint rather than of the design — the seam is one file in
`/usr/share/starx/models`, and a fine-tuned Tiny replaces it without a rebuild.

---

## Two backends, one frame

The compositor runs either nested (`winit`, for development) or on the bare
display (`--drm`, which is what the ISO starts). They share `build_elements`,
`handle_input` and `apply_actions`: the difference is where a framebuffer comes
from and how it is presented, not what a frame contains or what a key does.

**Read the world once more after you start listening to it.** `run()` picks a
mode, builds a surface and a compositor, and only then inserts the udev, DRM,
libinput and session sources into the event loop. Everything between those two
points is a window in which the display can change and nothing is watching —
and a display change does not repeat itself, so a missed one is missed for the
session. `reconfigure()` is therefore called once, deliberately, immediately
before the loop starts: it costs one probe and it compares before it acts, so
the common case where nothing moved is free.

This is not hypothetical. VirtualBox saves the VM window's size and hands it to
the guest as the graphics driver comes up — the same moment the compositor is
starting. It also does this **only for a GUI boot**; headless sends no hint at
all, which is why every automated check passed at every size while a desktop on
a real screen sat at 640x480 inside an 800x600 display. Any backend that learns
about its screen from events, rather than only from asking, needs the same
belt-and-braces read at the point the listening begins.

Three things genuinely differ, and each is a comment in `drm.rs`:

- **Output transform.** winit renders into an EGL window surface whose origin
  is bottom-left, so it declares `Flipped180`. `DrmCompositor` hands the
  renderer a dmabuf that is already the right way up, so DRM declares `Normal`.
- **Pointer motion.** winit reports absolute positions. libinput reports
  relative deltas for a mouse, so the DRM path keeps the cursor position itself
  and clamps it to the output — there is no window manager underneath to do it.
- **Pacing.** The winit loop sleeps a frame budget. The DRM loop waits for the
  VBlank that says the last flip reached the screen, which is the real clock.

A fourth difference is only in how the *same* event arrives. Both backends can
have their output change size -- winit when somebody drags the window's corner,
DRM when a display changes mode under it -- and what has to happen afterwards is
identical: arrange the layer map so the bar is anchored to a width that exists,
re-size the windows that were given the old screen's dimensions, and pull the
pointer back inside a screen that may have shrunk. That is `Starx::output_resized`,
and it is one function on purpose. The winit path had been updating its output's
mode and doing none of the rest since it was written, which is exactly the shape
of bug two copies of this would keep producing.

The DRM backend needs a seat before it can do anything: libseat asks logind
first and falls back to seatd. Without one, the DRM ioctls need root and the
input devices are unreadable.

---

## Motion

One crate, `crates/starx-motion`, holds every curve, spring and duration the
desktop uses, and both halves link it. The compositor moves windows and whole
layer surfaces with it; the shell moves what is inside them. They cannot
disagree about how a panel arrives, because there is one definition of it.

### The rules

1. **Derived from the clock, never stepped.** An animation is a function of when
   it started and what time it is. A late frame draws the right place for its
   time; nothing drifts and nothing depends on the frame rate.
2. **Interruptible.** What moves is a spring, and a spring keeps its velocity
   when it is redirected; what fades is a curve, which has none to keep. Tap Tab
   three times quickly and the Alt+Tab highlight makes one flight that bends at
   each tap.
3. **Arrive slowly, leave quickly.** What comes in lands softly; what goes out
   takes about half as long, because it is no longer information.
4. **Exactly arrived.** A settled value is *exactly* its target (`EPS_PX`,
   `EPS_UNIT`), so a still desktop is one that can stop drawing. The idle budget
   is not negotiable: an idle Lite desktop flips one to three frames a second
   (the clock), and the compositor, shell and agent together used under 2 % of
   one core over fifteen quiet seconds.
5. **One switch.** `STARX_ANIM=<x>` stretches every duration by `x`, and 0 turns
   motion off. It is also how to look at 180 ms of anything. The Full image's
   unit sets nothing, so the designed lengths are what is seen. It set
   `STARX_ANIM=2.5` until 2026-10-14, which made every movement two and a half
   times its design length; that line was removed (`iso/starx.service`).

`feel.rs` is the table: the springs `SNAP` (pointer feedback), `GLIDE` (things
that go somewhere and stop), `POP` (things that arrive, two percent overshoot)
and `BOUNCE` (the one place the desktop is playful); the curves `ARRIVE`,
`DEPART`, `SWEEP` and `SLIDE`; and the durations. Nothing else in the tree should
contain a bare `0.25` that means "how long a panel takes".

### Who moves what

| What | Moved by | How |
|---|---|---|
| Window opens, closes | compositor `anim.rs` (`WinAnim`, `Ghost`) | 0.90 to 1 and a 14 px rise on `POP`; a closed window is drawn on from its last texture, shrinking to 0.94, dropping 10 px and fading |
| Window changes size | compositor | only sizes the compositor *asked for* (`morph()`: maximise, restore, fullscreen, snap, unsnap), so a client resizing itself is never animated |
| Minimise, restore | compositor, with the shell | the shell reports each bar chip's rectangle (`chips`, at most one per 40 ms); the window flies there and back |
| Workspace switch | compositor | both workspaces slide on `feel::SLIDE`; the leaving windows are ghosts |
| Overview | compositor | one spring (`over_p`); every window flies from its live rectangle to its tile |
| Drag, focus | compositor | lift (scale +1.4 %, deeper shadow) on a spring; shadow and ring cross-fade over 0.18 s |
| Menu, calendar, centre, settings, assistant, Alt+Tab card, notifications, bar | compositor `LayerAnim`, styled by `panel_style(namespace)` | the shell draws the **finished** picture once and the compositor animates it in from its first picture; panels that have an exit leave as a ghost made in `layer_destroyed` |
| Wallpaper, login, lock | compositor | cross-fade; a black curtain lifted at the first rendered frame; the lock surface's fade |
| Start menu | shell `menu::View` | glass painted once; a hover and a press spring per tile; a selection box that slides (four springs); a scroll spring; list and home cross-fade; tiles rise in one after another; a ring on the search field |
| Bar | shell `render.rs` | a hover and a press spring per target; chips grow in and leave (presence springs); the launcher hops while its program starts; the orb glows while the menu is open |
| Lock screen | shell `lock.rs` | background cached, redrawn on a change; the field shakes on a refusal, each dot pops in |
| Alt+Tab | shell `switcher::View` | the highlight is a spring that leans into a move; the icon under it swells and lifts; a row longer than the card scrolls on a spring under a feathered edge; a long jump takes a longer spring |
| Notifications | shell `toast::View` | a card arriving into a stack comes in, one leaving thins and shrinks, and the cards below close the gap on `GLIDE` |
| Settings, notification centre, calendar, assistant | shell `dissolve.rs` | each is painted exactly as before; what reaches the screen is a blend of the last picture and the new one over 0.12 s, for hovers and clicks only (typed letters and streamed answers cut). A highlight fades in, moving down a list is one row dimming as the next lights, a toggle or a page change crossfades |

The split is the rule that keeps the shell cheap: **the compositor animates
anything that is a whole surface, and the shell animates only what changes
inside one.** A panel is drawn once and costs nothing while it moves.

### How it was measured

Two instruments that can disagree, which is the point. `STARX_FPS=1` (the kernel
command line `starx.fps=1` on Lite) makes the compositor print, once a second,
frames flipped, drawn and empty with the per-frame build, render and wait times,
and makes the shell print what each menu or Alt+Tab frame cost.
`FrameCap.exe` (`OrbitPC\starxwin`) reads an orbitvm machine's screen from shared
memory every millisecond and reports when the picture *changed*, per stretch of
motion, with a contact sheet. Neither touches the host's screen or input.

### What measuring found

None of these was visible in the code.

- **Rounded windows reported no opaque region**, so every window was blended and
  the stack was overdrawn about three times. `Rounded::opaque_regions` now reports
  the client's opaque area intersected with a cross that leaves the corners out,
  inset 1 px; wallpaper textures are marked opaque.
- **Shadows were generated per size on the CPU**, so opening a window stalled on
  it. They are now nine slices of one template (`shadow.rs`); a window too small
  for slicing keeps an exact texture.
- **The menu repainted its whole panel for every frame of its animation**, and
  the first frame came after the animation had already elapsed. It now caches the
  glass once and a frame is a copy plus the parts that move (2.7 to 4.3 ms on the
  software-rendered test VM).
- **The lock screen redrew four megabytes per callback and rebuilt its shm pool
  every frame**, about six frames a second. The background is cached, redrawn only
  when something changes, and `reclaim_pool` leaves the pool alone while locked.
- **`draw` is called from every event the shell sees**, not only frame callbacks:
  pointer motion, window-list changes, configures. A spring in flight repainted
  ten times between two frames. `Shell::paced` lets each animating surface paint
  at most once per frame; a skipped repaint costs nothing because the next one
  draws where the spring has got to.
- **Animations the shell ran on its own were choppy while the compositor's were
  not.** Opening the menu (a compositor panel) measured 58 fps; the hover easing
  inside it measured 34 and 40. The compositor's loop slept a whole 16 ms tick
  from whenever it woke, so frame callbacks went out 24 to 28 ms apart whenever
  only a client was animating. `next_wake` (`drm.rs`) now sleeps until the
  callbacks are due, and the same hovers measured 65 and 54 fps with a median gap
  of 15 ms.
- **Three panels had no hover feedback at all, and one could not be closed.** The
  notification centre, the calendar and the assistant worked out what the pointer
  was over when they painted, and nothing painted them for a pointer that only
  moved, so their highlights lagged until something else repainted them. The
  assistant noted a "closing" time and nothing ever acted on it (that was already
  so before any of this), so closing it did nothing. Pointer moves now repaint
  them when the highlight changes, and the assistant closes at once like the
  other panels.
- **The shell waited for `wpctl` once a second, on the thread that paints.** A
  hitch in every animation on any image that has PipeWire (Lite has no `wpctl`, so
  the test VM could not show it). The volume is read on a thread now.
- **`OUT_EXPO` on a workspace slide** covered a quarter of the screen in its first
  frame, a 300 px jump from nothing that reads as a cut followed by a slide.
  `curve::CROSS` moves under one percent in the first frame, and a test pins it.
- A first measurement is worth distrusting: the baseline was taken while the VM
  sat on its lock screen, and a "window open" capture of a window that was never
  drawn passes any smoothness test.

Measured on the 2-vCPU, software-rendered test VM at 1280x800 while the host was
under load, so these are floors. Window open went from frame gaps of 25 to 38 ms
to 10 to 17 ms. Across the final passes every stretch of motion had a median
frame gap of 15 to 16 ms: the start menu opening, hovering and closing; Alt+Tab
(a frame costs 0.4 to 0.6 ms of shell time); a card arriving into a stack of
notifications and leaving it; opening and closing a window; the workspace slide
both ways; the overview in and out. Most stretches ran at 54 to 67 fps. The ones
that came in lower (41 to 53) each contain a single hole of 70 to 120 ms, mostly
on the first or the last frame of the stretch; they look like the host
descheduling a VM that runs at BelowNormal on a loaded PC, but that is a guess,
not a measurement.

### Not verified

The wallpaper cross-fade and the login curtain as pictures; the lock screen's
shake and dots on a real lock (a fixed Lite machine can no longer lock; the
contact sheet from `--snapshot-lock` shows the frames, but nothing has run them on
a live lock); a window being dragged and snapped (it followed the pointer and
moved, but the snap itself was not captured cleanly); hover feedback at full
resolution; Firefox's own minimise (foot's was used); anything on a real
display, a GPU or a 144 Hz panel -- every number above is the software-rendered
2-vCPU VM.

Checked in the VM and fine: minimise and restore (foot's `_` button: the window
flies into its bar chip in 250 ms at 64 fps and back out of it at 62 fps), the
idle CPU of the starx processes (0.9 % compositor, 0.7 % shell, 0.07 % agent of
one core over fifteen quiet seconds), and two soak cycles (twelve windows, fifteen
Alt+Tab rounds, ten rounds of settings, assistant and centre opening and closing,
eight notifications) with no panic, no change in the shell's memory, file
descriptors or threads, and the compositor's memory settling (+31 MB over a fresh
boot after the first cycle, +9 MB after the second).

---

## Still open

- **Rounded window corners — done, on by default.**
  `crates/starx-compositor/src/rounded.rs`; `STARX_ROUNDED=0` turns them off.
  Verified on a real scanout with an A/B on the same pixel, because a terminal
  can round its own corner and one photograph cannot say who did it.

  The cost was measured before the default moved, and the first measurement was
  worthless: `vm-test.py motion` opens the settings *panel*, a layer surface
  this never touches, so it compared a desktop the feature does not affect. With
  a real window in the scene the pointer sweep read 265, 270 without and 277,
  251 with — overlapping ranges, fastest run rounded. The wrapper reporting no
  opaque regions does cost overdraw; it does not cost anything this machine can
  see.

  The notes below are kept for what they get right and wrong.

- **The plan that was here first: read this before following it.** It is written
  against a code path the ISO does not use.** `render_output` appears in
  exactly two places — the winit backend (`main.rs`), and `capture()` in
  `drm.rs`, which is the screenshot verb. The DRM backend's actual frame goes
  through `self.compositor.render_frame(...)`, a `DrmCompositor`, which owns
  its own frame and exposes no override. So "take over `render_output`" would
  round the corners in development and in screenshots, and change nothing at
  all on a real screen — while every pixel check in the suite reads the
  *screenshot*, and would agree that it worked.

  That is this project's recurring shape (see **Two backends, one frame**), and
  it is worth saying plainly because the plan looked complete and was not.

  The version that works on both paths is per-element rather than per-frame: a
  custom `RenderElement` wrapping a window's surface tree and drawing it
  through a rounded-corner shader. Element-level drawing is what both
  `render_output` and `DrmCompositor::render_frame` end up calling, so one
  implementation covers the ISO, the nested setup and the screenshot at once,
  and none of the damage-tracking bookkeeping below has to be given up.

  The original per-frame plan, kept because the shader reasoning still holds:
  the hook is `GlesFrame::override_default_tex_program`, on the *frame*, not
  the renderer — it lives only for that frame. `damage_tracker.render_output`
  builds its frame internally and never exposes it, so using the override means
  taking over drawing: `renderer.render(...)` for the frame, set the override,
  then call `element.draw(..)` per element yourself, keeping
  `damage_tracker.damage_output(age, &elements)` purely to decide *whether* to
  render. That part is now affordable — the loop already only renders on damage.

  What it costs is render_output's per-element bookkeeping, and that cannot be
  reproduced faithfully: it intersects the frame damage with each element's
  geometry and subtracts the opaque regions of everything above it, using
  `self.damage`, `self.opaque_regions` and `self.opaque_regions_index`, all
  private to Smithay. `damage_output` exposes only the combined frame damage.

  The workable version is therefore simpler rather than equivalent: draw every
  element with full-element damage and no opaque-region culling, back to front
  (`elements.iter().rev()`, since our list is topmost-first). That redraws the
  whole scene whenever anything changes, which is affordable now that idle
  frames cost nothing — it trades intra-frame damage optimisation for the
  shader hook.

  A single global override may be enough on its own: if the shader rounds in
  pixel space using `1.0 / fwidth(v_coords)` to recover each element size, it
  applies correctly to any element, and the side effects are benign — the
  wallpaper gets rounded screen corners, while shadow and shell textures are
  already transparent at their corners so nothing changes.

  Whoever does this can now check it: `vm-test.py wallpaper` asks the running
  compositor for a screenshot of its own composited frame and reads named
  pixels out of the PNG inside the guest. A window corner that is still square
  is a pixel with a colour, which is the difference between believing a shader
  works and knowing it does.
- **Backdrop blur.** The M2 wgpu render graph (`renderer.rs`, `shaders.wgsl`)
  is parked out of the module tree, awaiting reintegration as a GLES pass.
- **Labels on the overview's previews.** A preview is recognisable by its
  contents, which is the whole argument for showing windows rather than titles,
  and a window whose contents are a wall of text is not. The obstacle is that
  the compositor has no glyph rasteriser -- the shell has one and the
  compositor deliberately does not -- so this is either a font in the
  compositor or a layer surface from the shell drawn over the grid, positioned
  from the tile rectangles the `overview` verb already reports.
- **Server-side decorations**, so every app gets consistent chrome rather than
  drawing its own or none.
- **Real hardware indicators** — battery, wifi, bluetooth — once Starx runs on
  a machine that has them rather than in a VM.
- **A persistent live image that sets itself up.** The overlay's upper layer is
  a partition labelled `starx-rw` when there is one and a tmpfs when there is
  not, so a USB stick can carry a session from one boot to the next -- but the
  partition has to be made by hand. Nothing offers to make it, and a boot script
  should not: putting a filesystem on a disk nobody asked about is not a
  decision to take on somebody's behalf at boot. The missing piece is somewhere
  to ask, which means it belongs in a tool, not in the initramfs.

## Full: web access (2026-10-14)

Starx Full has no network card. orbitvm gives the guest none: its devices are a keyboard, a tablet, the console and the disks. So Full's
web goes through the host, the way Lite's does. `starx-agent` opens a web proxy on 127.0.0.1:3128 and carries each connection over the
Orbit link (`/dev/hvc0`); the host opens the connection.

Storm chose this for Full on 2026-10-14 ("Proxy only"). Full runs the agent with `--proxy-only` (`iso/starx-link.service`): every control
operation (exec, files, screen, input) is refused with an error, and only the handshake and the web proxy answer. The refusal sits on the
op path in `crates/starx-agent/src/link.rs`; the proxy's channel frames (OPEN, DATA, EOF, CREDIT) do not go through it. `--proxy-only`,
`STARX_AGENT_PROXY_ONLY=1` or `starx.proxyonly=1` on the kernel command line turn it on. Lite runs the whole agent and keeps its control.

The pieces:
- the desktop (`iso/starx.service`): http_proxy and https_proxy point at 127.0.0.1:3128, so everything the desktop starts inherits them;
- login shells (`iso/starx-proxy.sh`, /etc/profile.d);
- Firefox (`iso/firefox-policies.json`, the enterprise Proxy policy), because Firefox does not read the environment;
- the image build (`lite/build-update-image.sh`) installs them and checks them in the finished image. It needs the static agent at
  `OrbitPC\guest\full\bin\starx-agent`, built with `cargo build --release --offline --target x86_64-unknown-linux-musl` in
  `crates/starx-agent`.

Checked: `crew-scratch\barry\starx\visual\agent-proxy-only-check.py` (exec, screenshot and read_file are refused; the hello is answered;
without the flag exec returns its output; port 443 through the proxy opens a channel and a host refusal becomes a 502; port 22 gets a 403
and opens no channel in proxy-only mode, and opens one without the flag).

What may pass: in `--proxy-only` mode the proxy carries ports 80 and 443 only (`is_web_port` in `link.rs`; any other port gets a 403 and
no channel). The host opens only public addresses (`OrbitLink.IsPublic` refuses loopback, private, link-local, carrier-grade NAT and
reserved ranges), so the guest cannot reach the LAN through the proxy. The unit (`iso/starx-link.service`) is skipped where there is no
`/dev/hvc0`, and restarts only on failure.

Still open: a booted Full with the proxy (visual4, probe pending); Firefox not opening on Full (the 400 MB cap on the user slice in
`iso/build-iso.sh` is the suspect); Claude Code's download is approved for the test copy only (the window's copy needs its own yes); Claude Desktop is not in Full (starx-app is Lite-only).
