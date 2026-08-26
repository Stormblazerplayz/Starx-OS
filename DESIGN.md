# Starx — design spec

**Charcoal ground. Gradient capsules. A floating bar.**

Preview either half without a running compositor:

```sh
starx-compositor --wallpaper-snapshot wallpaper.png 1920 1080
starx-shell --snapshot bar.png 3          # 3 = magnification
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
| `panel` | `#12131C` @ 88% | The bar |
| `violet` | `#8B5CF6` | Capsules, Files launcher |
| `indigo` | `#6366F1` | Capsule gradient partner |
| `sky` | `#5AA5EC` | Capsules, focused window chip |
| `cyan` | `#0EA5E9` | Capsules, Terminal launcher |
| `blue` | `#2563EB` | Capsules, Browser launcher |
| `magenta` | `#D946EF` | Capsules, Calculator launcher |
| `pink` | `#E879F9` | Capsules |
| `lavender` | `#C4B5FD` | Capsules, Editor launcher |

Text is `#ECEEF6` primary, `#A8B0C8` secondary, `#96A2B6` tertiary.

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

**This is a stopgap.** It goes the moment a standard protocol covers it.

---

## What is real, and what is not

Everything the bar displays is measured. Launchers spawn actual processes. The
clock reads `localtime_r`, so it is the machine's timezone rather than UTC. CPU
comes from differencing `/proc/stat` jiffies between samples; memory from
`/proc/meminfo` `MemAvailable`, which is the honest figure — `MemFree` alone
ignores reclaimable cache and badly overstates usage.

**There is no battery, wifi, or bluetooth indicator, on purpose.** Starx
currently runs nested under WSLg, which has no battery and virtualised
networking. Those readings would be invented, and a bar that displays a number
it did not measure is worse than one that omits it. They arrive with the
DRM/KMS backend, reading `/sys/class/power_supply` and friends.

---

## Still open

- **Rounded window corners.** The hook is
  `GlesFrame::override_default_tex_program`, and note it is on the *frame*, not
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
- **Backdrop blur.** The M2 wgpu render graph (`renderer.rs`, `shaders.wgsl`)
  is parked out of the module tree, awaiting reintegration as a GLES pass.
- **Server-side decorations**, so every app gets consistent chrome rather than
  drawing its own or none.
- **Real hardware** — the DRM/KMS backend, and with it the hardware indicators.
