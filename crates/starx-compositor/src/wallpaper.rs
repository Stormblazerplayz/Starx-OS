//! Wallpaper texture, generated on the CPU.
//!
//! DESIGN.md specifies a teal-to-navy field with two accent light leaks. Glass
//! needs something worth refracting — a flat colour makes the material
//! invisible — so this exists before any blur work does.
//!
//! Generated small and stretched to the output. It is a smooth gradient with no
//! high-frequency detail, so linear filtering hides the upscale completely and
//! we avoid regenerating megabytes on every resize.

/// Source resolution. Small on purpose — see module docs.
pub const W: i32 = 480;
pub const H: i32 = 300;

// DESIGN.md palette.
const DEEP_T: [f32; 3] = [0.024, 0.180, 0.169]; // #062E2B
const DEEP_B: [f32; 3] = [0.039, 0.122, 0.239]; // #0A1F3D
const AQUA: [f32; 3] = [0.310, 0.890, 0.757]; // #4FE3C1
const BLUE: [f32; 3] = [0.239, 0.608, 0.914]; // #3D9BE9

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Distance from a normalised point to a light-leak centre, aspect-corrected so
/// the leaks stay round rather than stretching with the output.
fn leak(u: f32, v: f32, cx: f32, cy: f32, radius: f32, aspect: f32) -> f32 {
    let dx = (u - cx) * aspect;
    let dy = v - cy;
    let d = (dx * dx + dy * dy).sqrt();
    let f = 1.0 - smoothstep(0.0, radius, d);
    f * f // squared: a tighter core and a softer tail than linear falloff
}

/// Returns the wallpaper as ARGB8888 — memory order B, G, R, A on little-endian,
/// which is what `Fourcc::Argb8888` means to the renderer.
pub fn generate() -> Vec<u8> {
    let aspect = W as f32 / H as f32;
    let mut buf = Vec::with_capacity((W * H * 4) as usize);

    for y in 0..H {
        let v = y as f32 / (H - 1) as f32;
        for x in 0..W {
            let u = x as f32 / (W - 1) as f32;

            // Diagonal base gradient, weighted so the teal holds the top-left.
            let t = (u * 0.45 + v * 0.75).clamp(0.0, 1.0);
            let mut rgb = [
                DEEP_T[0] + (DEEP_B[0] - DEEP_T[0]) * t,
                DEEP_T[1] + (DEEP_B[1] - DEEP_T[1]) * t,
                DEEP_T[2] + (DEEP_B[2] - DEEP_T[2]) * t,
            ];

            let a = leak(u, v, 0.72, 0.18, 0.60, aspect) * 0.10;
            let b = leak(u, v, 0.22, 0.82, 0.55, aspect) * 0.09;
            for i in 0..3 {
                rgb[i] += AQUA[i] * a + BLUE[i] * b;
            }

            let to8 = |c: f32| (c.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            buf.push(to8(rgb[2])); // B
            buf.push(to8(rgb[1])); // G
            buf.push(to8(rgb[0])); // R
            buf.push(255); // A
        }
    }

    buf
}
