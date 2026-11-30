//! Frosted glass — the wallpaper behind a panel, blurred.
//!
//! A Wayland client cannot read what is underneath it. There is no protocol for
//! it and there should not be: a surface that can sample the screen behind it
//! can read every other window on the machine. Compositors that offer blur do
//! the blurring themselves, in the compositor, and hand the client nothing.
//!
//! Starx does not need either. Its wallpaper is arithmetic — `starx-wallpaper`
//! turns a style and a pair of coordinates into a colour, with no image file and
//! no randomness anywhere in it — so the shell can work out what is behind the
//! bar by asking the same function the compositor asked. Same style, same size,
//! same answer, to the byte. That is the whole reason the wallpaper was lifted
//! out of the compositor into a crate of its own.
//!
//! What this gives is glass over the *wallpaper*, not over windows. A window
//! slid under the bar still disappears behind it rather than showing through.
//! Doing better means the compositor drawing the bar's background, which is a
//! different and much larger change; this is the part that is honest to do from
//! here, and it is the part that is on screen almost all of the time.

use tiny_skia::{FilterQuality, Pattern, Pixmap, Shader, SpreadMode, Transform};

use starx_wallpaper::Style;

/// How much smaller the backdrop is than the screen.
///
/// Throwing away thirty-five pixels in thirty-six before blurring is not a
/// shortcut around the blur, it is the first pass of one: a blur is an average,
/// and sampling a smooth field coarsely then smoothing what is left gets to the
/// same place for a fraction of the work. At 1280x800 the backdrop is 213x133 —
/// about 113 KB, which matters on a desktop with a 150 MB budget for all of it.
const SHRINK: u32 = 6;

/// Box blurs applied to the small image, and how wide each one reaches.
///
/// Three passes of a box blur is the usual stand-in for a Gaussian, and it is
/// cheap enough here to be beneath measuring. Radius two at a sixth scale is a
/// reach of about twenty-four screen pixels, which is roughly what a pane of
/// glass a centimetre thick does.
const BLUR_PASSES: usize = 3;
const BLUR_RADIUS: i32 = 2;

/// The wallpaper behind the shell's surfaces, blurred, at a sixth of scale.
///
/// Held whole rather than cut to any one panel: the bar, the menu and the
/// panels are all in different places and all want the same picture, and one
/// screen-sized backdrop answers every one of them with a translation.
pub struct Glass {
    style: Style,
    screen: (u32, u32),
    small: Pixmap,
}

impl Glass {
    /// Build the backdrop for a screen. `None` if the size is unusable.
    pub fn build(style: Style, screen_w: u32, screen_h: u32) -> Option<Glass> {
        let (sw, sh) = (screen_w.max(1), screen_h.max(1));
        let w = (sw / SHRINK).max(8);
        let h = (sh / SHRINK).max(8);

        // The wallpaper generator normalises against the shorter edge, so the
        // same style at a sixth of the size is the same picture at a sixth of
        // the size — not a crop of it, and not a different composition.
        let src = starx_wallpaper::generate(w as i32, h as i32, style);
        let mut small = Pixmap::new(w, h)?;
        {
            let dst = small.data_mut();
            if dst.len() != src.len() {
                return None;
            }
            // The generator writes what the DRM renderer wants, which is BGRA
            // in memory; tiny-skia wants RGBA. Every pixel is opaque, so
            // premultiplied and straight alpha are the same thing here.
            for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 255;
            }
        }

        for _ in 0..BLUR_PASSES {
            box_blur(&mut small, BLUR_RADIUS);
        }

        Some(Glass { style, screen: (sw, sh), small })
    }

    /// Whether this backdrop is still the right one.
    pub fn matches(&self, style: Style, screen_w: u32, screen_h: u32) -> bool {
        self.style == style && self.screen == (screen_w.max(1), screen_h.max(1))
    }

    /// A shader that paints the backdrop into a surface whose top-left corner
    /// sits at `at` on the screen.
    ///
    /// `Pad` rather than `Repeat` on purpose: a surface that reaches a pixel
    /// past the edge of the screen — which rounding at a sixth scale can do —
    /// should carry the edge colour on, not wrap round to the far side.
    pub fn shader(&self, at: (f32, f32)) -> Shader<'_> {
        let s = SHRINK as f32;
        Pattern::new(
            self.small.as_ref(),
            SpreadMode::Pad,
            FilterQuality::Bilinear,
            1.0,
            Transform::from_translate(-at.0, -at.1).pre_scale(s, s),
        )
    }
}

/// Where a surface sits, so what is behind it can be found.
#[derive(Clone, Copy)]
pub struct Backdrop<'a> {
    pub glass: &'a Glass,
    /// The surface's top-left corner, in screen coordinates.
    pub at: (f32, f32),
}

impl Backdrop<'_> {
    pub fn shader(&self) -> Shader<'_> {
        self.glass.shader(self.at)
    }
}

/// A separable box blur, in place.
///
/// Written out rather than reached for from a crate because it is fifteen lines
/// and the alternative is a dependency in an image the whole point of which is
/// that you can account for everything in it.
fn box_blur(pm: &mut Pixmap, radius: i32) {
    if radius < 1 {
        return;
    }
    let (w, h) = (pm.width() as i32, pm.height() as i32);
    let mut tmp = vec![0u8; (w * h * 4) as usize];

    // Horizontal, into tmp.
    blur_axis(pm.data(), &mut tmp, w, h, radius, true);
    // Vertical, back into the pixmap.
    let mut out = vec![0u8; (w * h * 4) as usize];
    blur_axis(&tmp, &mut out, w, h, radius, false);
    pm.data_mut().copy_from_slice(&out);
}

fn blur_axis(src: &[u8], dst: &mut [u8], w: i32, h: i32, radius: i32, horizontal: bool) {
    let (outer, inner) = if horizontal { (h, w) } else { (w, h) };
    for o in 0..outer {
        for i in 0..inner {
            let mut acc = [0u32; 4];
            let mut n = 0u32;
            for k in -radius..=radius {
                let j = i + k;
                if j < 0 || j >= inner {
                    continue;
                }
                let (x, y) = if horizontal { (j, o) } else { (o, j) };
                let p = ((y * w + x) * 4) as usize;
                for c in 0..4 {
                    acc[c] += src[p + c] as u32;
                }
                n += 1;
            }
            let (x, y) = if horizontal { (i, o) } else { (o, i) };
            let p = ((y * w + x) * 4) as usize;
            for c in 0..4 {
                dst[p + c] = (acc[c] / n.max(1)) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The backdrop is the wallpaper, and it is the wallpaper *blurred*.
    ///
    /// Two claims, and the second is the one that can silently stop being true:
    /// a blur that is accidentally a no-op still looks like a picture of the
    /// wallpaper, because it is one.
    ///
    /// Measured as curvature rather than as the difference between neighbours.
    /// These wallpapers are mostly smooth gradients, and a gradient survives
    /// blurring almost untouched — the first difference across one barely
    /// moves, so it answers "did anything happen" with a shrug. The second
    /// difference is zero on any straight ramp and large wherever the picture
    /// bends or steps, which is exactly what a blur is for and exactly what it
    /// destroys.
    #[test]
    fn the_backdrop_is_smoother_than_the_wallpaper() {
        let g = Glass::build(Style::Capsules, 1280, 800).expect("backdrop");
        let (w, h) = (g.small.width() as i32, g.small.height() as i32);

        let raw = starx_wallpaper::generate(w, h, Style::Capsules);
        let sharp = curvature(&raw, w, h);
        let soft = curvature(g.small.data(), w, h);
        assert!(
            soft * 3.0 < sharp,
            "backdrop is barely blurred: {soft:.3} against {sharp:.3}"
        );
        assert!(
            neighbour_spread(g.small.data(), w, h) > 0.0,
            "backdrop is flat — the wallpaper never got in"
        );
    }

    /// Two styles are two backdrops. Without this a cache that never
    /// invalidated would pass every other test in this file.
    #[test]
    fn each_wallpaper_gets_its_own_glass() {
        let a = Glass::build(Style::Aurora, 640, 480).expect("aurora");
        let b = Glass::build(Style::Ember, 640, 480).expect("ember");
        assert_ne!(a.small.data(), b.small.data());
        assert!(a.matches(Style::Aurora, 640, 480));
        assert!(!a.matches(Style::Ember, 640, 480));
        assert!(!a.matches(Style::Aurora, 1280, 800));
    }

    /// A screen small enough to round the shrunken size to nothing.
    #[test]
    fn a_tiny_screen_still_has_a_backdrop() {
        let g = Glass::build(Style::Mesh, 1, 1).expect("backdrop");
        assert!(g.small.width() >= 8 && g.small.height() >= 8);
    }

    /// Mean absolute second difference along a row: zero on a straight ramp,
    /// large wherever the picture bends. What a blur takes away.
    fn curvature(data: &[u8], w: i32, h: i32) -> f64 {
        let mut total = 0f64;
        let mut n = 0f64;
        for y in 0..h {
            for x in 1..w - 1 {
                let at = |i: i32| ((y * w + i) * 4) as usize;
                let (l, m, r) = (at(x - 1), at(x), at(x + 1));
                for c in 0..3 {
                    let bend = 2.0 * data[m + c] as f64
                        - data[l + c] as f64
                        - data[r + c] as f64;
                    total += bend.abs();
                    n += 1.0;
                }
            }
        }
        total / n.max(1.0)
    }

    /// Mean absolute difference between horizontally adjacent pixels.
    fn neighbour_spread(data: &[u8], w: i32, h: i32) -> f64 {
        let mut total = 0f64;
        let mut n = 0f64;
        for y in 0..h {
            for x in 1..w {
                let a = ((y * w + x) * 4) as usize;
                let b = ((y * w + x - 1) * 4) as usize;
                for c in 0..3 {
                    total += (data[a + c] as f64 - data[b + c] as f64).abs();
                    n += 1.0;
                }
            }
        }
        total / n.max(1.0)
    }
}
