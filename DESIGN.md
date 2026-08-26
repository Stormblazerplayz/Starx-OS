# Starx — design spec

**Liquid glass. Floating. Minimalist.**

Visual reference: <https://claude.ai/code/artifact/73edf0e5-db31-44a5-a43a-5ecfd47d81f7>

This is not a skin applied at the end. It dictates compositor architecture, so it is written
down before M2 rather than after.

---

## The three words, as engineering constraints

**Liquid glass** — every floating surface samples what is behind it, blurs it, and boosts its
saturation. This is the constraint that shapes everything: a compositor cannot simply blit
surfaces front-to-back. It must render the scene beneath each translucent surface to an
offscreen texture first.

**Floating** — windows are free-positioned and cast shadows. Starx is a *floating* window
manager, not a tiling one. Nothing ever touches a screen edge; there is always a gap.

**Minimalist** — no chrome that isn't load-bearing. No title bar gradients, no bevels beyond
the single specular edge, no icon labels where the icon is unambiguous. Restraint is the
default; every added element has to justify itself.

---

## Tokens

| Token | Value | Applies to |
|---|---|---|
| `accent.aqua` | `#4FE3C1` | Active state, focus ring, primary action |
| `accent.blue` | `#3D9BE9` | Secondary, gradient partner |
| `glass.tint` | white @ 7% | Every floating surface |
| `glass.blur` | 28px | Backdrop Gaussian radius |
| `glass.saturate` | 180% | Backdrop colour boost |
| `edge.specular` | white @ 26% | Top border only |
| `edge.hairline` | white @ 10% | Left, right, bottom borders |
| `radius.window` | 18px | Top-level windows |
| `radius.panel` | 16px | Docks, panels, popovers |
| `radius.control` | 10px | Buttons, icons, chips |
| `shadow.cast` | `0 24px 60px -18px` @ 55% | The float |
| `shadow.contact` | `0 2px 8px` @ 22% | Grounds the float |
| `motion.snap` | 240ms `cubic-bezier(.2, 0, 0, 1)` | Open, close, focus change |
| `gap.edge` | 24px minimum | Nothing touches a screen edge |

Ground: `#04120F` — a teal-biased near-black, not neutral grey. Wallpaper runs
`#062E2B` → `#0A1F3D`.

---

## The glass material, in order

Four effects stacked. Drop any one and it reads as flat transparency rather than glass.

1. **Backdrop sample + blur.** Capture everything beneath the surface, downsample, two-pass
   separable Gaussian at 28px.
2. **Saturation boost.** Push the blurred result to 180%. Most imitations skip this — real
   glass concentrates colour, it doesn't just fog it. This single step does the most work.
3. **Specular top edge.** One-pixel highlight on the upper border, brighter than the sides.
   Reads as a bevel catching light from above.
4. **Two shadows.** A wide soft cast shadow plus a tight contact shadow. One shadow reads as
   pasted-on; two reads as floating.

---

## Consequences for the compositor

Decisions that follow from the above, and that are expensive to retrofit:

- **The renderer is a graph, not a loop.** Offscreen render targets and multi-pass shaders are
  required from the first commit. A simple front-to-back surface blitter cannot be extended
  into this later without a rewrite.
- **Damage tracking gets harder.** Moving a glass window invalidates everything visible
  *behind* it, not just the window's own rect. Naive damage regions will cause visible tearing
  or force full-screen redraws that waste the GPU.
- **Blur radius is resolution-dependent.** 28px at 1080p is not 28px at 4K. Scale the radius
  with output scale factor or the effect changes character between displays.
- **The wallpaper is functional.** Glass needs something worth refracting. A flat colour makes
  the whole material invisible. The gradient plus light-leak in the reference is the minimum.
- **Budget: ~3ms/frame.** At 60fps with three overlapping glass surfaces on the Arc A580.
  Measure this at M4, not after.

This is the most demanding part of Starx. It is also the entire point of it.
