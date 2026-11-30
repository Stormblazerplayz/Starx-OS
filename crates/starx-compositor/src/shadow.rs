//! Window drop shadows, generated on the CPU.
//!
//! DESIGN.md specifies two: a wide offset `shadow.cast` and a tight
//! `shadow.contact`. One shadow reads as pasted-on; two read as floating.
//!
//! No blur pass is needed. The distance to a rounded rectangle has a closed
//! form, so the softness is just a smoothstep over that distance — exact, and
//! cheaper than blurring a mask.

/// Transparent margin around the window where the shadow lives.
pub const PAD: i32 = 72;

/// radius.window from DESIGN.md.
///
/// Public because `rounded.rs` masks window corners to the same curve, and the
/// two must be one number rather than two that happen to agree. This shadow is
/// drawn with the window's corner *cut out of it* -- see the `inside` term
/// below -- so a window rounded more tightly than this leaves a crescent of
/// shadow sitting inside its own corner, and one rounded less shows the
/// wallpaper through where the shadow was removed.
pub const RADIUS: f32 = 18.0;

// shadow.cast: 0 24px 60px -18px / 55%
const CAST_DY: f32 = 24.0;
const CAST_BLUR: f32 = 60.0;
const CAST_SPREAD: f32 = -18.0;
const CAST_ALPHA: f32 = 0.55;

// shadow.contact: 0 2px 8px / 22%
const CONTACT_DY: f32 = 2.0;
const CONTACT_BLUR: f32 = 8.0;
const CONTACT_ALPHA: f32 = 0.22;

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Signed distance to a rounded rectangle centred at the origin.
/// Negative inside, positive outside.
fn sd_round_rect(px: f32, py: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let qx = px.abs() - hw + r;
    let qy = py.abs() - hh + r;
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    outside + qx.max(qy).min(0.0) - r
}

/// Accent ring drawn just outside a focused window, so the active window is
/// identifiable on screen and not only in the bar.
const RING: [f32; 3] = [0.353, 0.647, 0.925]; // sky, matching the bar
const RING_WIDTH: f32 = 1.6;

/// Shadow for a window of `w` x `h`, as a `PAD`-margined ARGB8888 buffer.
///
/// Returns `(pixels, width, height)` where the dimensions include the padding
/// on all four sides. Premultiplied alpha: the colour is black, so the RGB
/// channels are zero and only alpha carries the shape.
pub fn generate(w: i32, h: i32, focused: bool) -> (Vec<u8>, i32, i32) {
    let tw = w + PAD * 2;
    let th = h + PAD * 2;
    let (hw, hh) = (w as f32 * 0.5, h as f32 * 0.5);
    let (cx, cy) = (tw as f32 * 0.5, th as f32 * 0.5);

    let mut buf = Vec::with_capacity((tw * th * 4) as usize);

    for y in 0..th {
        let py = y as f32 + 0.5 - cy;
        for x in 0..tw {
            let px = x as f32 + 0.5 - cx;

            let d_cast = sd_round_rect(px, py - CAST_DY, hw - CAST_SPREAD, hh - CAST_SPREAD, RADIUS);
            let a_cast = (1.0 - smoothstep(-CAST_BLUR * 0.5, CAST_BLUR * 0.5, d_cast)) * CAST_ALPHA;

            let d_con = sd_round_rect(px, py - CONTACT_DY, hw, hh, RADIUS);
            let a_con = (1.0 - smoothstep(-CONTACT_BLUR * 0.5, CONTACT_BLUR * 0.5, d_con)) * CONTACT_ALPHA;

            // Screen-blend the two so overlapping alpha does not clip flat.
            let mut a = 1.0 - (1.0 - a_cast) * (1.0 - a_con);

            // Punch out the window's own footprint — it will be drawn on top
            // and is opaque, so shading underneath is wasted fill.
            let inside = 1.0 - smoothstep(-1.0, 1.0, sd_round_rect(px, py, hw, hh, RADIUS));
            a *= 1.0 - inside;

            // Premultiplied: shadow is black, so colour stays zero unless the
            // ring contributes.
            let mut rgb = [0.0_f32; 3];
            let mut alpha = a.clamp(0.0, 1.0);

            if focused {
                let d_edge = sd_round_rect(px, py, hw, hh, RADIUS);
                // A band hugging the window boundary. Its inner half is hidden
                // behind the opaque window; the outer half reads as the ring.
                let ring = 1.0 - smoothstep(0.0, RING_WIDTH, (d_edge - RING_WIDTH * 0.5).abs());
                if ring > 0.002 {
                    let ra = ring * 0.85;
                    for i in 0..3 {
                        rgb[i] = rgb[i] * (1.0 - ra) + RING[i] * ra;
                    }
                    alpha = alpha * (1.0 - ra) + ra;
                }
            }

            let a8 = (alpha * 255.0 + 0.5) as u8;
            let to8 = |c: f32| (c.clamp(0.0, 1.0) * alpha * 255.0 + 0.5) as u8;
            buf.push(to8(rgb[2])); // B
            buf.push(to8(rgb[1])); // G
            buf.push(to8(rgb[0])); // R
            buf.push(a8);
        }
    }

    (buf, tw, th)
}

// ---------------------------------------------------------------- slicing
//
// A shadow is the same all the way along an edge, so it does not need a texture
// the size of the window. Drawn in nine slices from one template -- four
// corners, four strips stretched along their length, the middle left out
// because the window covers it -- a window of any size costs the same to shadow
// as the smallest sliceable one, and nothing is generated when it is resized.

/// How far in from the shadow's outer edge a corner slice reaches: the margin
/// itself and a hundred pixels of the window under it, which is more than the
/// blur and the corner radius together.
pub const SLICE: i32 = PAD + 100;
/// The strip, along an edge, that is stretched to fill between two corners.
pub const MID: i32 = 8;
/// The window the template is made for: two corners' worth of window and the
/// strip between them.
pub const TEMPLATE_WINDOW: i32 = 2 * (SLICE - PAD) + MID;
/// The template's size, margin included.
pub const TEMPLATE: i32 = TEMPLATE_WINDOW + 2 * PAD;

/// Whether a window this size can have its shadow drawn from the template. A
/// smaller one has a shadow texture of its own, which at that size is small.
pub fn sliceable(w: i32, h: i32) -> bool {
    w >= TEMPLATE_WINDOW && h >= TEMPLATE_WINDOW
}

/// The template, as ARGB8888: a shadow generated for the smallest window that
/// can be drawn from it.
pub fn template(focused: bool) -> Vec<u8> {
    generate(TEMPLATE_WINDOW, TEMPLATE_WINDOW, focused).0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drawing the template in slices must give the same shadow as generating one
    /// for the window itself -- that is the whole claim. Rebuilt here exactly the
    /// way `emit_shadow` places slices, at 1:1 scale, and compared pixel for
    /// pixel against `generate`.
    #[test]
    fn nine_slices_make_the_shadow_a_window_of_that_size_would_have() {
        for focused in [false, true] {
            for &(w, h) in &[(TEMPLATE_WINDOW, TEMPLATE_WINDOW), (300, 240), (640, 400), (900, 600)] {
                let exact = generate(w, h, focused);
                let tpl = template(focused);
                let (tw, th) = (exact.1 as usize, exact.2 as usize);
                let t = TEMPLATE as usize;
                let (c, m) = (SLICE as usize, MID as usize);
                let mut built = vec![0u8; tw * th * 4];
                // The slices, as source -> destination column and row ranges.
                let cols = [(0usize, 0usize, c), (c, c, tw - 2 * c), (t - c, tw - c, c)];
                let rows = [(0usize, 0usize, c), (c, c, th - 2 * c), (t - c, th - c, c)];
                for (ri, &(sy0, dy0, dh)) in rows.iter().enumerate() {
                    for (ci, &(sx0, dx0, dw)) in cols.iter().enumerate() {
                        if ri == 1 && ci == 1 {
                            continue; // the middle is the window
                        }
                        for dy in 0..dh {
                            for dx in 0..dw {
                                // A strip repeats its single row or column.
                                let sx = if ci == 1 { sx0 + (dx % m) * 0 } else { sx0 + dx };
                                let sy = if ri == 1 { sy0 + (dy % m) * 0 } else { sy0 + dy };
                                let si = (sy * t + sx) * 4;
                                let di = ((dy0 + dy) * tw + (dx0 + dx)) * 4;
                                built[di..di + 4].copy_from_slice(&tpl[si..si + 4]);
                            }
                        }
                    }
                }
                // Compare outside the window's own footprint, where the shadow
                // lives (inside it is covered by the window and left blank).
                let mut worst = 0i32;
                for y in 0..th {
                    for x in 0..tw {
                        let inside = x as i32 >= PAD + 3 && x as i32 <= tw as i32 - PAD - 4
                            && y as i32 >= PAD + 3 && y as i32 <= th as i32 - PAD - 4;
                        // Only the part the slices cover: not the skipped middle.
                        let in_middle = x >= c && x < tw - c && y >= c && y < th - c;
                        if inside || in_middle {
                            continue;
                        }
                        let i = (y * tw + x) * 4;
                        for k in 0..4 {
                            worst = worst.max((exact.0[i + k] as i32 - built[i + k] as i32).abs());
                        }
                    }
                }
                assert!(worst <= 2, "focused={focused} {w}x{h}: slices differ from the exact shadow by {worst}/255");
            }
        }
    }

    #[test]
    fn only_big_enough_windows_are_sliced() {
        assert!(sliceable(TEMPLATE_WINDOW, TEMPLATE_WINDOW));
        assert!(!sliceable(TEMPLATE_WINDOW - 1, 600));
        assert!(!sliceable(600, TEMPLATE_WINDOW - 1));
        // The corner slices must not overlap in the template.
        assert!(2 * SLICE <= TEMPLATE, "{SLICE} {TEMPLATE}");
    }
}
