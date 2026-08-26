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
const RADIUS: f32 = 18.0;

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
