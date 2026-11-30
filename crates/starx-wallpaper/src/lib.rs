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

/// Which wallpaper is on.
///
/// The arrangement is the design and the colour is a preference, so a style
/// rotates the hue of every capsule together and leaves the shapes, their
/// overlaps and their gradients exactly where they were. Nothing here can
/// produce a composition the reference did not.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Style {
    /// Violet, magenta and blue, as drawn.
    #[default]
    Capsules,
    /// The same shapes turned toward blue and green.
    Tide,
    /// The same shapes turned toward magenta and rose.
    Ember,
    /// The ground and its vignette, with nothing on it.
    Plain,
    /// Curtains of green and teal light across the upper half.
    Aurora,
    /// Four wells of colour bled into one another.
    Mesh,
    /// Contour lines over a slow height field.
    Ridge,
}

/// Every style, in the order the settings panel offers them.
///
/// The first four are one composition: capsules, the same capsules turned two
/// ways round the hue wheel, and the ground on its own. The last three are
/// different pictures rather than different palettes, which is what "another
/// wallpaper" turned out to mean when it was asked for.
pub const STYLES: [Style; 7] = [
    Style::Capsules,
    Style::Tide,
    Style::Ember,
    Style::Plain,
    Style::Aurora,
    Style::Mesh,
    Style::Ridge,
];

impl Style {
    /// What to call it, in a menu and on the control socket.
    pub fn name(self) -> &'static str {
        match self {
            Style::Capsules => "capsules",
            Style::Tide => "tide",
            Style::Ember => "ember",
            Style::Plain => "plain",
            Style::Aurora => "aurora",
            Style::Mesh => "mesh",
            Style::Ridge => "ridge",
        }
    }

    /// Where it sits in `STYLES`. Counted from one wherever a person reads the
    /// number, and from zero everywhere else.
    pub fn index(self) -> usize {
        STYLES.iter().position(|s| *s == self).unwrap_or(0)
    }

    /// By number or by name, whichever was typed.
    pub fn parse(arg: &str) -> Option<Style> {
        if let Ok(n) = arg.parse::<usize>() {
            return STYLES.get(n.checked_sub(1)?).copied();
        }
        STYLES.iter().find(|s| s.name() == arg).copied()
    }

    /// How far round to turn the capsule colours, in degrees.
    fn hue(self) -> f32 {
        match self {
            Style::Tide => -60.0,
            Style::Ember => 45.0,
            _ => 0.0,
        }
    }
}

/// Turn a colour round the hue wheel, keeping how bright it is.
///
/// The usual luminance-preserving matrix. Applied to the palette rather than to
/// finished pixels: the ground stays the charcoal DESIGN.md names, and only the
/// shapes drawn on it move.
fn rotate_hue(rgb: [f32; 3], degrees: f32) -> [f32; 3] {
    if degrees == 0.0 {
        return rgb;
    }
    let (sn, cs) = degrees.to_radians().sin_cos();
    let m = [
        [
            0.213 + cs * 0.787 - sn * 0.213,
            0.715 - cs * 0.715 - sn * 0.715,
            0.072 - cs * 0.072 + sn * 0.928,
        ],
        [
            0.213 - cs * 0.213 + sn * 0.143,
            0.715 + cs * 0.285 + sn * 0.140,
            0.072 - cs * 0.072 - sn * 0.283,
        ],
        [
            0.213 - cs * 0.213 - sn * 0.787,
            0.715 - cs * 0.715 + sn * 0.715,
            0.072 + cs * 0.928 + sn * 0.072,
        ],
    ];
    let mut out = [0.0; 3];
    for i in 0..3 {
        out[i] = (m[i][0] * rgb[0] + m[i][1] * rgb[1] + m[i][2] * rgb[2]).clamp(0.0, 1.0);
    }
    out
}

/// A 4x4 ordered dither, in sixteenths.
///
/// The ground is a vignette that falls off across the whole frame, which is a
/// far slower ramp than 8 bits can hold: rounding it straight draws concentric
/// rings. They are invisible under the capsules and obvious on the plain style,
/// which is where they were found. Half a step of dither before the round
/// scatters each band edge into the one next to it.
///
/// Ordered rather than random, because this has to be the same picture every
/// time it is generated -- the texture is regenerated on every resize, and a
/// wallpaper that came back subtly different each time would keep the damage
/// tracker redrawing the whole output.
const BAYER: [u8; 16] = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5];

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

// ---------------------------------------------------------------------------
// The compositions that are not capsules.
//
// Each is a function of the normalised pixel and nothing else -- no noise
// tables, no random seeds, no allocation. That is not minimalism for its own
// sake: `generate` is called again on every resize and the damage tracker
// compares the result, so a wallpaper that came back even slightly different
// the second time would keep redrawing the whole screen. A closed-form
// function is the same picture every time by construction.

/// Green over teal over blue, low and cool.
const AURORA_BANDS: [([f32; 3], f32, f32, f32); 4] = [
    // colour, where it sits across the screen, how wide, how bright
    ([0.298, 0.937, 0.647], 0.24, 0.115, 0.80), // spring green
    ([0.180, 0.792, 0.808], 0.46, 0.150, 0.66), // teal
    ([0.271, 0.541, 0.937], 0.68, 0.130, 0.58), // blue
    ([0.545, 0.902, 0.780], 0.87, 0.085, 0.42), // pale mint, off to one side
];

/// One curtain's brightness at a point.
///
/// The curtain is a vertical band whose centre wanders with height, so it
/// leans and folds the way the real thing does rather than standing straight
/// up. Two sines of different periods, because one alone reads as a wave.
fn aurora_band(u: f32, v: f32, centre: f32, width: f32) -> f32 {
    let lean = 0.085 * (v * 2.7 + centre * 9.0).sin() + 0.042 * (v * 6.1 + centre * 4.0).sin();
    let d = (u - (centre + lean)) / width;
    // Gaussian across the band, so it has no edge to catch the eye.
    let across = (-(d * d) * 2.2).exp();
    // Bright at the top, gone before the bottom, and never quite reaching the
    // very top edge -- a curtain that touches the frame looks like a mistake.
    let down = smoothstep(1.02, 0.30, v) * smoothstep(-0.06, 0.10, v);
    // Vertical streaking: the real thing is made of rays, not a smooth wash.
    let rays = 0.78 + 0.22 * ((u * 47.0 + centre * 20.0).sin() * 0.5 + 0.5);
    across * down * rays
}

/// Where the colour wells of the mesh sit, and what colour they are.
///
/// Four, at the corners, and none in the middle. A dark fifth well was the
/// obvious way to keep the centre quiet and it looked exactly like what it
/// was: a round black smudge, because a well is a point and its falloff is
/// circular. The centre is calmed by a mask instead, which follows the frame
/// rather than a radius.
const MESH_WELLS: [((f32, f32), [f32; 3]); 4] = [
    ((0.10, 0.12), [0.180, 0.792, 0.808]), // teal, top left
    ((0.90, 0.08), [0.271, 0.451, 0.937]), // blue, top right
    ((0.94, 0.88), [0.298, 0.870, 0.620]), // green, bottom right
    ((0.06, 0.92), [0.435, 0.361, 0.925]), // violet, bottom left
];

/// A slow height field: three sines that do not share a period.
///
/// Anything simpler contours into straight stripes; anything with a shared
/// period contours into a repeating tile. These three beat against each other
/// over the frame and produce closed rings that never quite repeat.
fn ridge_height(px: f32, py: f32) -> f32 {
    (px * 4.7 + py * 1.3).sin() * 0.55
        + (px * 1.9 - py * 5.3).sin() * 0.34
        + (px * 7.9 + py * 6.7).sin() * 0.14
}

/// What a style draws on top of the ground, as a premultiplied addition.
///
/// `rgb` comes in as the ground and goes out as the finished pixel.
fn paint(style: Style, rgb: &mut [f32; 3], u: f32, v: f32, px: f32, py: f32) {
    match style {
        Style::Aurora => {
            for (colour, centre, width, amp) in AURORA_BANDS {
                let glow = aurora_band(u, v, centre, width) * amp;
                if glow <= 0.002 {
                    continue;
                }
                // Added rather than blended: light over a dark sky adds, and
                // blending would darken the ground where two curtains cross
                // instead of brightening it.
                for i in 0..3 {
                    rgb[i] = (rgb[i] + colour[i] * glow * 0.55).min(1.0);
                }
            }
        }
        Style::Mesh => {
            // Inverse-distance weighting: every well pulls on every pixel, in
            // proportion to how close it is. The exponent decides how tightly
            // each colour keeps to its own corner -- lower and it is one flat
            // average, higher and the wells stop meeting in the middle.
            let mut weight = 0.0f32;
            let mut acc = [0.0f32; 3];
            for ((wx, wy), colour) in MESH_WELLS {
                let (dx, dy) = (u - wx, v - wy);
                let w = 1.0 / (dx * dx + dy * dy + 0.020).powf(1.15);
                weight += w;
                for i in 0..3 {
                    acc[i] += colour[i] * w;
                }
            }
            // The middle is calmed by *dimming the colour that is already
            // there*, not by fading toward the charcoal ground.
            //
            // Fading to the ground was tried twice and looks wrong both
            // times: the ground is a different hue from every well, so the
            // calm area reads as a hole burnt in the picture with a visible
            // edge. Dimming keeps the hue and only takes the light out of it,
            // which is depth rather than damage. The ramp runs across the
            // whole frame for the same reason -- anything tighter draws its
            // own ellipse.
            let dc = (((u - 0.5) * 1.15).powi(2) + (v - 0.5).powi(2)).sqrt();
            let dim = 0.42 + 0.58 * smoothstep(0.0, 0.58, dc);
            for i in 0..3 {
                let mixed = acc[i] / weight.max(1e-6);
                // A little of the ground everywhere, so the wallpaper still
                // belongs to the same desktop as the other six.
                rgb[i] = mixed * dim * 0.88 + rgb[i] * 0.12;
            }
        }
        Style::Ridge => {
            let h = ridge_height(px, py);
            // Contours: the fractional part of the height, so a line falls
            // wherever it crosses a whole number of steps.
            const LINES: f32 = 11.0;
            let f = (h * LINES).fract().abs();
            let edge = (f - 0.5).abs() * 2.0; // 1 at a line, 0 between them
            // The line's width has to follow the gradient or the flat parts
            // of the field turn into wide smears and the steep parts vanish.
            let slope = (ridge_height(px + 0.004, py) - h).abs()
                + (ridge_height(px, py + 0.004) - h).abs();
            let w = (slope * LINES * 2.4).clamp(0.05, 0.9);
            let line = smoothstep(1.0 - w, 1.0, edge);
            // Higher ground is greener, lower is blue, and the whole thing is
            // faint: this is meant to be read past, not looked at.
            let tint = [
                0.20 + 0.10 * h,
                0.62 + 0.22 * h,
                0.70 - 0.14 * h,
            ];
            for i in 0..3 {
                rgb[i] = rgb[i] + tint[i] * line * 0.30;
            }
        }
        _ => {}
    }
}

/// Wallpaper at `w` x `h` as ARGB8888 — memory order B, G, R, A on
/// little-endian, which is what `Fourcc::Argb8888` means to the renderer.
pub fn generate(w: i32, h: i32, style: Style) -> Vec<u8> {
    let w = w.max(1);
    let h = h.max(1);

    // Normalise against the shorter edge so shapes stay round, then bias the
    // long axis outward so corner clusters reach the corners on any aspect.
    let unit = w.min(h) as f32;
    let sx = w as f32 / unit;
    let sy = h as f32 / unit;

    // One pixel, in normalised units — the antialiasing width.
    let aa = 1.0 / unit;

    // Turned once here, not once per pixel: there are a dozen capsules and
    // several million pixels, and the answer is the same for all of them.
    let shapes: Vec<Capsule> = if !matches!(style, Style::Capsules | Style::Tide | Style::Ember) {
        Vec::new()
    } else {
        let deg = style.hue();
        SHAPES
            .iter()
            .map(|c| Capsule {
                a: c.a,
                b: c.b,
                radius: c.radius,
                from: rotate_hue(c.from, deg),
                to: rotate_hue(c.to, deg),
            })
            .collect()
    };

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

            for c in &shapes {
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

            paint(style, &mut rgb, u, v, px, py);

            let dither =
                (BAYER[(y as usize & 3) * 4 + (x as usize & 3)] as f32 / 16.0 - 0.5) / 255.0;
            let to8 = |c: f32| ((c + dither).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            buf.push(to8(rgb[2])); // B
            buf.push(to8(rgb[1])); // G
            buf.push(to8(rgb[0])); // R
            buf.push(255); // A
        }
    }

    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_style_is_asked_for_by_its_number_or_its_name() {
        assert_eq!(Style::parse("1"), Some(Style::Capsules));
        assert_eq!(Style::parse("4"), Some(Style::Plain));
        assert_eq!(Style::parse("tide"), Some(Style::Tide));
        assert_eq!(Style::parse("ember"), Some(Style::Ember));
        assert_eq!(Style::parse("7"), Some(Style::Ridge));
        assert_eq!(Style::parse("aurora"), Some(Style::Aurora));
        assert_eq!(Style::parse("mesh"), Some(Style::Mesh));
    }

    /// Every style has to draw something, and something *different*.
    ///
    /// A new variant that falls through to the ground compiles, runs, renders
    /// a perfectly good picture of the plain style, and is only noticed by
    /// somebody clicking the swatch. So each one is compared against the
    /// ground and against every other style, on a small frame.
    #[test]
    fn every_style_is_its_own_picture() {
        let shot: Vec<(Style, Vec<u8>)> =
            STYLES.iter().map(|&s| (s, generate(96, 60, s))).collect();
        let plain = generate(96, 60, Style::Plain);
        for (style, buf) in &shot {
            assert_eq!(buf.len(), 96 * 60 * 4, "{style:?} is the wrong size");
            if *style != Style::Plain {
                assert_ne!(*buf, plain, "{style:?} draws nothing on the ground");
            }
        }
        for (i, (a, ba)) in shot.iter().enumerate() {
            for (b, bb) in shot.iter().skip(i + 1) {
                assert_ne!(ba, bb, "{a:?} and {b:?} are the same picture");
            }
        }
    }

    /// The same size and style twice gives the same bytes.
    ///
    /// The texture is regenerated on every resize and the damage tracker
    /// compares what comes back; a style that used a clock, a random seed or
    /// an iteration order that varied would keep the whole output redrawing.
    #[test]
    fn a_style_is_the_same_picture_every_time() {
        for &style in &STYLES {
            assert_eq!(generate(64, 40, style), generate(64, 40, style), "{style:?}");
        }
    }

    #[test]
    fn there_is_no_style_zero_and_none_past_the_last() {
        // Zero is the trap: subtracting one from it wraps round to the top of
        // usize rather than failing, and the panel counts from one.
        assert_eq!(Style::parse("0"), None);
        // One past the last, whatever the last currently is -- written from
        // `STYLES` rather than as a literal, because a literal is exactly what
        // broke when the list grew from four to seven.
        assert_eq!(Style::parse(&(STYLES.len() + 1).to_string()), None);
        assert_eq!(Style::parse("teal"), None);
        assert_eq!(Style::parse(""), None);
    }

    #[test]
    fn a_style_and_its_number_agree_both_ways() {
        for (i, style) in STYLES.iter().enumerate() {
            assert_eq!(style.index(), i);
            assert_eq!(Style::parse(&(i + 1).to_string()), Some(*style));
            assert_eq!(Style::parse(style.name()), Some(*style));
        }
    }

    #[test]
    fn turning_the_hue_nowhere_leaves_the_colour_alone() {
        assert_eq!(rotate_hue(VIOLET, 0.0), VIOLET);
    }

    #[test]
    fn turning_the_hue_keeps_the_brightness() {
        // What the matrix is for. A style that quietly darkened half the
        // palette would read as a rendering fault rather than as a choice.
        let lum = |c: [f32; 3]| 0.213 * c[0] + 0.715 * c[1] + 0.072 * c[2];
        for c in [VIOLET, MAGENTA, CYAN, PINK] {
            for deg in [-60.0, 45.0, 120.0] {
                let moved = rotate_hue(c, deg);
                assert!(
                    (lum(moved) - lum(c)).abs() < 0.06,
                    "{c:?} at {deg} went from {} to {}",
                    lum(c),
                    lum(moved)
                );
            }
        }
    }

    #[test]
    fn the_ground_does_not_band() {
        // Banding is a slow ramp rounded straight: whole neighbourhoods land on
        // one value, and the steps between those neighbourhoods draw as rings.
        // So the thing to count is not colours but flat patches -- the dither
        // is doing its job when almost every 4x4 block holds more than one
        // value, which is what breaks the edges up.
        //
        // The plain style, because it is the vignette with nothing over it,
        // which is where the rings were visible.
        const W: usize = 128;
        let buf = generate(W as i32, W as i32, Style::Plain);
        let at = |x: usize, y: usize| {
            let i = (y * W + x) * 4;
            [buf[i], buf[i + 1], buf[i + 2]]
        };
        let (mut flat, mut total) = (0, 0);
        for by in (0..W - 3).step_by(4) {
            for bx in (0..W - 3).step_by(4) {
                total += 1;
                let first = at(bx, by);
                if (0..4).all(|y| (0..4).all(|x| at(bx + x, by + y) == first)) {
                    flat += 1;
                }
            }
        }
        // Three blocks in a thousand survive, where the ramp happens to sit
        // almost exactly on a step. Undithered it is very nearly all of them,
        // so anything in this range says the dither is still there.
        assert!(flat * 20 < total, "{flat} of {total} blocks of ground are flat");
    }

    #[test]
    fn plain_is_the_ground_and_the_styles_are_not_each_other() {
        // One pixel inside the top-left corner cluster, where the capsules are.
        let at = |style| {
            let buf = generate(64, 64, style);
            let i = ((8 * 64) + 8) * 4;
            [buf[i], buf[i + 1], buf[i + 2]]
        };
        let plain = at(Style::Plain);
        let base = at(Style::Capsules);
        assert_ne!(plain, base, "plain drew a capsule");
        assert_ne!(base, at(Style::Tide), "tide drew the default palette");
        assert_ne!(base, at(Style::Ember), "ember drew the default palette");
        assert_ne!(at(Style::Tide), at(Style::Ember), "two styles, one colour");
    }
}
