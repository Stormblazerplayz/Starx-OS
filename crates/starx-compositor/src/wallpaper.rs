//! Wallpaper: gradient capsules on charcoal.
//!
//! Clusters of rounded pills in purple, magenta and blue crowd the four
//! corners and run off the edges, leaving the centre clear so windows sit on a
//! quiet ground.
//!
//! Unlike a smooth gradient, capsule edges are high-frequency — upscaling a
//! small texture would visibly soften them — so this renders at the output's
//! own resolution and regenerates on resize. A capsule is just a line segment
//! with a radius, so the whole thing is one distance function evaluated per
//! pixel per shape.

/// Charcoal ground, faintly blue.
const BG: [f32; 3] = [0.118, 0.122, 0.157];

// Palette sampled from the reference.
const VIOLET: [f32; 3] = [0.545, 0.361, 0.965];
const INDIGO: [f32; 3] = [0.388, 0.400, 0.945];
const SKY: [f32; 3] = [0.353, 0.647, 0.925];
const CYAN: [f32; 3] = [0.055, 0.647, 0.914];
const BLUE: [f32; 3] = [0.145, 0.388, 0.922];
const DEEPBLUE: [f32; 3] = [0.153, 0.322, 0.878];
const MAGENTA: [f32; 3] = [0.851, 0.275, 0.937];
const PINK: [f32; 3] = [0.910, 0.475, 0.976];
const LAVENDER: [f32; 3] = [0.769, 0.710, 0.992];
const ORCHID: [f32; 3] = [0.663, 0.475, 0.933];

/// A pill: the segment a->b swept by `radius`, filled with a gradient running
/// along its own axis. Coordinates are fractions of the shorter output edge, so
/// the composition holds its proportions at any aspect ratio.
struct Capsule {
    a: (f32, f32),
    b: (f32, f32),
    radius: f32,
    from: [f32; 3],
    to: [f32; 3],
}

const fn cap(
    a: (f32, f32),
    b: (f32, f32),
    radius: f32,
    from: [f32; 3],
    to: [f32; 3],
) -> Capsule {
    Capsule { a, b, radius, from, to }
}

/// Painted in order, so later entries sit on top.
///
/// Capsules either overlap generously or clear each other outright — a thin
/// sliver of background between two near-parallel pills reads as a rendering
/// artifact, not as composition.
const SHAPES: &[Capsule] = &[
    // ---- top left: violet through sky, running down-right
    cap((-0.20, -0.06), (0.24, 0.32), 0.100, LAVENDER, SKY),
    cap((-0.04, -0.20), (0.42, 0.18), 0.092, VIOLET, SKY),
    cap((0.14, -0.30), (0.54, 0.04), 0.076, ORCHID, INDIGO),
    // ---- top right: capsules, not blobs — long axes, clear overlap
    cap((0.78, -0.22), (1.14, 0.10), 0.115, MAGENTA, ORCHID),
    cap((0.96, -0.06), (1.30, 0.24), 0.105, PINK, VIOLET),
    cap((0.86, 0.16), (1.16, 0.42), 0.082, LAVENDER, ORCHID),
    // ---- bottom left: cyan through blue, running up-right
    cap((-0.20, 0.72), (0.16, 1.04), 0.104, CYAN, BLUE),
    cap((-0.06, 0.94), (0.34, 1.28), 0.096, SKY, DEEPBLUE),
    cap((0.14, 0.82), (0.44, 1.08), 0.078, DEEPBLUE, BLUE),
    // ---- bottom right: lavender and pink, running up-right
    cap((0.70, 1.16), (1.10, 0.82), 0.104, LAVENDER, PINK),
    cap((0.88, 1.30), (1.26, 0.96), 0.112, ORCHID, LAVENDER),
    cap((0.94, 0.78), (1.24, 0.56), 0.074, PINK, LAVENDER),
];

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Distance to a capsule, plus how far along its axis the nearest point lies.
/// The second value drives the gradient.
fn sd_capsule(px: f32, py: f32, c: &Capsule) -> (f32, f32) {
    let (pax, pay) = (px - c.a.0, py - c.a.1);
    let (bax, bay) = (c.b.0 - c.a.0, c.b.1 - c.a.1);
    let len2 = bax * bax + bay * bay;
    let t = if len2 > 0.0 {
        ((pax * bax + pay * bay) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (dx, dy) = (pax - bax * t, pay - bay * t);
    ((dx * dx + dy * dy).sqrt() - c.radius, t)
}

/// Wallpaper at `w` x `h` as ARGB8888 — memory order B, G, R, A on
/// little-endian, which is what `Fourcc::Argb8888` means to the renderer.
pub fn generate(w: i32, h: i32) -> Vec<u8> {
    let w = w.max(1);
    let h = h.max(1);

    // Normalise against the shorter edge so shapes stay round, then bias the
    // long axis outward so corner clusters reach the corners on any aspect.
    let unit = w.min(h) as f32;
    let sx = w as f32 / unit;
    let sy = h as f32 / unit;

    // One pixel, in normalised units — the antialiasing width.
    let aa = 1.0 / unit;

    let mut buf = Vec::with_capacity((w * h * 4) as usize);

    for y in 0..h {
        let v = (y as f32 + 0.5) / h as f32;
        for x in 0..w {
            let u = (x as f32 + 0.5) / w as f32;

            // Shape space: normalised by the short edge, centred on the frame.
            let px = (u - 0.5) * sx + 0.5;
            let py = (v - 0.5) * sy + 0.5;

            // Ground, with a gentle vignette toward the corners.
            let dc = (((u - 0.5) * 1.15).powi(2) + (v - 0.5).powi(2)).sqrt();
            let mut rgb = [
                BG[0] * (1.0 - dc * 0.28),
                BG[1] * (1.0 - dc * 0.28),
                BG[2] * (1.0 - dc * 0.28),
            ];

            for c in SHAPES {
                let (d, t) = sd_capsule(px, py, c);
                let cover = 1.0 - smoothstep(-aa, aa, d);
                if cover <= 0.002 {
                    continue;
                }
                // Ease the gradient so the midpoint reads as a blend rather
                // than a hard handover between the two stops.
                let g = t * t * (3.0 - 2.0 * t);
                for i in 0..3 {
                    let shape = c.from[i] + (c.to[i] - c.from[i]) * g;
                    rgb[i] = rgb[i] * (1.0 - cover) + shape * cover;
                }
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
