//! The picture and its timeline.
//!
//! A dark ground with two soft glows, a ring with a four-point star in it, a
//! bright dot that draws the ring and then circles it, and the word "Starx".
//! Everything is a pure function of the screen size and a time in seconds:
//! nothing in this file touches a screen, so a frame can be drawn into a PNG
//! and looked at, and the tests can ask what is on it.
//!
//! The boot animation runs until it is stopped (the desktop took the screen);
//! the outro (shutdown and restart) is OUTRO_SECS long and ends dark.

use tiny_skia::{
    BlendMode, Color, FillRule, FilterQuality, GradientStop, LineCap, LineJoin, LinearGradient, Paint, Path, PathBuilder, Pixmap,
    PixmapPaint, Point, RadialGradient, Rect, SpreadMode, Stroke, Transform,
};

use crate::glyphs;

/// How long the shutdown / restart animation is, seconds. The caller keeps the
/// machine alive at least this long, so it is seen.
pub const OUTRO_SECS: f32 = 1.3;
/// One lap of the dot around the ring while booting, seconds.
pub const LAP_SECS: f32 = 2.0;
/// One lap in the outro: quicker, it only has a second.
const OUTRO_LAP_SECS: f32 = 0.95;
/// The ring is drawn by the dot between these times (boot). The whole intro is
/// quick on purpose: measured on the Starx machine, the desktop takes the screen
/// as little as 0.3 s after this program starts, and whatever is on the screen
/// at that moment stays there until the desktop's first frame. So the picture
/// is complete by about 0.33 s, and anything after that is the dot circling.
const DRAW_START: f32 = 0.02;
const DRAW_END: f32 = 0.30;
/// The whole picture fades up from black over this long (boot).
const FADE_IN: f32 = 0.14;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Boot,
    Outro,
}

/// A rectangle of the screen, in pixels.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// What the timeline says at one instant.
#[derive(Clone, Copy, Debug)]
pub struct Moment {
    /// whole-picture brightness, 0 (black) to 1
    pub k: f32,
    /// how much of the ring is drawn, 0 to 1 (1 = a full circle)
    pub ring_drawn: f32,
    pub ring_alpha: f32,
    pub star_alpha: f32,
    pub star_scale: f32,
    pub glow_alpha: f32,
    pub dot_alpha: f32,
    /// the dot's place on the ring, radians, 0 = east, increasing = clockwise on screen
    pub dot_angle: f32,
    /// how far round the dot has gone since it was drawing the ring, radians (the trail follows it)
    pub lap_angle: f32,
    pub letter_alpha: [f32; 5],
    /// 0 = in place, 1 = a little low (letters rise into place)
    pub letter_slide: [f32; 5],
}

fn clamp01(x: f32) -> f32 {
    x.max(0.0).min(1.0)
}
pub fn smooth(a: f32, b: f32, x: f32) -> f32 {
    let t = clamp01((x - a) / (b - a));
    t * t * (3.0 - 2.0 * t)
}
pub fn ease_out_cubic(x: f32) -> f32 {
    let t = 1.0 - clamp01(x);
    1.0 - t * t * t
}
/// Ease out with a small overshoot (the star settles into place).
pub fn ease_out_back(x: f32) -> f32 {
    let t = clamp01(x) - 1.0;
    let c = 1.2;
    1.0 + (c + 1.0) * t * t * t + c * t * t
}
/// A cubic Hermite from 0 to 1 whose slope is `m0` at the start and `m1` at the end.
pub fn hermite(x: f32, m0: f32, m1: f32) -> f32 {
    let x = clamp01(x);
    m0 * (x * x * x - 2.0 * x * x + x) + (-2.0 * x * x * x + 3.0 * x * x) + m1 * (x * x * x - x * x)
}

/// The timeline. `t` is seconds since the animation began.
pub fn moment(t: f32, mode: Mode) -> Moment {
    use std::f32::consts::TAU;
    let t = t.max(0.0);
    match mode {
        Mode::Boot => {
            // The dot draws the ring, slowing as it goes round, and carries on at
            // the same speed it ended with: no stop at the top.
            let x = (t - DRAW_START) / (DRAW_END - DRAW_START);
            let end_slope = (DRAW_END - DRAW_START) / LAP_SECS;
            let (ring_drawn, lap_angle) = if t < DRAW_END {
                let p = hermite(x, 2.2, end_slope);
                (p, p * TAU)
            } else {
                (1.0, TAU + TAU * (t - DRAW_END) / LAP_SECS)
            };
            // a slow breath once everything is in
            let breath_in = smooth(0.5, 1.2, t);
            let breath = 0.5 + 0.5 * (TAU * t / 3.4 - 1.2).sin();
            let star_alpha = ease_out_cubic((t - 0.06) / 0.20);
            let mut letter_alpha = [0.0; 5];
            let mut letter_slide = [0.0; 5];
            for i in 0..5 {
                let a = ease_out_cubic((t - (0.08 + 0.025 * i as f32)) / 0.14);
                letter_alpha[i] = a;
                letter_slide[i] = 1.0 - a;
            }
            Moment {
                k: smooth(0.0, FADE_IN, t),
                ring_drawn,
                ring_alpha: smooth(0.0, 0.08, t),
                star_alpha,
                star_scale: (0.82 + 0.18 * ease_out_back((t - 0.06) / 0.28)) * (1.0 + 0.012 * breath * breath_in),
                glow_alpha: star_alpha * (0.58 + 0.22 * breath * breath_in),
                dot_alpha: smooth(0.0, 0.06, t),
                dot_angle: -TAU / 4.0 + lap_angle,
                lap_angle,
                letter_alpha,
                letter_slide,
            }
        }
        Mode::Outro => {
            let lap_angle = TAU * t / OUTRO_LAP_SECS;
            Moment {
                k: smooth(0.0, 0.28, t) * (1.0 - smooth(OUTRO_SECS - 0.32, OUTRO_SECS, t)),
                ring_drawn: 1.0,
                ring_alpha: 1.0,
                star_alpha: 1.0,
                star_scale: 1.0,
                glow_alpha: 0.72,
                dot_alpha: smooth(0.05, 0.25, t),
                dot_angle: -TAU / 4.0 + lap_angle,
                lap_angle: TAU + lap_angle, // the whole ring is already there: the trail is always the full length
                letter_alpha: [1.0; 5],
                letter_slide: [0.0; 5],
            }
        }
    }
}

/// An arc of a circle as a path (angles in radians, y-down: increasing turns
/// clockwise on screen).
fn arc_path(cx: f32, cy: f32, r: f32, a0: f32, a1: f32) -> Option<Path> {
    let sweep = a1 - a0;
    if sweep.abs() < 1e-4 || r <= 0.0 {
        return None;
    }
    let steps = (sweep.abs() / (std::f32::consts::FRAC_PI_2)).ceil().max(1.0) as i32;
    let da = sweep / steps as f32;
    let k = 4.0 / 3.0 * (da / 4.0).tan();
    let mut pb = PathBuilder::new();
    pb.move_to(cx + r * a0.cos(), cy + r * a0.sin());
    for i in 0..steps {
        let t0 = a0 + da * i as f32;
        let t1 = a0 + da * (i + 1) as f32;
        let (x0, y0) = (cx + r * t0.cos(), cy + r * t0.sin());
        let (x3, y3) = (cx + r * t1.cos(), cy + r * t1.sin());
        pb.cubic_to(x0 - k * r * t0.sin(), y0 + k * r * t0.cos(), x3 + k * r * t1.sin(), y3 - k * r * t1.cos(), x3, y3);
    }
    pb.finish()
}

fn rgba(r: u8, g: u8, b: u8, a: f32) -> Color {
    Color::from_rgba8(r, g, b, (clamp01(a) * 255.0).round() as u8)
}

fn gradient_paint(p0: (f32, f32), p1: (f32, f32), c0: Color, c1: Color) -> Paint<'static> {
    let mut paint = Paint::default();
    if let Some(sh) = LinearGradient::new(
        Point::from_xy(p0.0, p0.1),
        Point::from_xy(p1.0, p1.1),
        vec![GradientStop::new(0.0, c0), GradientStop::new(1.0, c1)],
        SpreadMode::Pad,
        Transform::identity(),
    ) {
        paint.shader = sh;
    } else {
        paint.set_color(c0);
    }
    paint.anti_alias = true;
    paint
}

fn glow_paint(cx: f32, cy: f32, r: f32, stops: Vec<GradientStop>) -> Paint<'static> {
    let mut paint = Paint::default();
    if let Some(sh) = RadialGradient::new(Point::from_xy(cx, cy), Point::from_xy(cx, cy), r, stops, SpreadMode::Pad, Transform::identity()) {
        paint.shader = sh;
    }
    paint.anti_alias = true;
    paint
}

/// The ground at a pixel of a w x h screen: a near-black navy with a blue glow
/// at the top left and a violet one at the bottom right. 0..255 per channel,
/// not rounded.
pub fn ground(x: f32, y: f32, w: f32, h: f32) -> [f32; 3] {
    let diag = w.max(h);
    let mut c = [14.0f32, 16.0, 25.0];
    for (cx, cy, col, alpha) in [(0.12 * w, 0.08 * h, [37.0f32, 99.0, 235.0], 0.34f32), (0.93 * w, 0.97 * h, [139.0, 92.0, 246.0], 0.30)] {
        let d = ((x - cx) * (x - cx) + (y - cy) * (y - cy)).sqrt() / (0.95 * diag);
        let a = alpha * (1.0 - d).max(0.0);
        for i in 0..3 {
            c[i] = c[i] * (1.0 - a) + col[i] * a;
        }
    }
    c
}

/// The standard 8x8 Bayer matrix. Ordered, so a downscaled picture averages it
/// out evenly (noise-based dithers leave low-frequency streaks).
const BAYER8: [[u8; 8]; 8] = [
    [0, 32, 8, 40, 2, 34, 10, 42],
    [48, 16, 56, 24, 50, 18, 58, 26],
    [12, 44, 4, 36, 14, 46, 6, 38],
    [60, 28, 52, 20, 62, 30, 54, 22],
    [3, 35, 11, 43, 1, 33, 9, 41],
    [51, 19, 59, 27, 49, 17, 57, 25],
    [15, 47, 7, 39, 13, 45, 5, 37],
    [63, 31, 55, 23, 61, 29, 53, 21],
];

/// A dither threshold in (0, 1) for a pixel: added to the exact value before
/// it is rounded down. Without it a gradient this faint has one-level steps
/// that show as contour lines.
pub fn dither(x: u32, y: u32) -> f32 {
    (BAYER8[(y & 7) as usize][(x & 7) as usize] as f32 + 0.5) / 64.0
}

struct Letter {
    sprite: Pixmap,
    /// where its top-left goes in the logo region (pixels)
    x: i32,
    y: i32,
}

/// Everything pre-drawn for one screen size, and the frame being built.
pub struct Scene {
    w: u32,
    h: u32,
    ok: bool,
    cx: f32,
    cy: f32,
    ring_r: f32,
    ring_w: f32,
    dot_r: f32,
    logo: Region,
    bg: Pixmap,
    bg_logo: Pixmap,
    work: Pixmap,
    frame: Pixmap,
    glow: Pixmap,
    star: Pixmap,
    letters: Vec<Letter>,
    first: bool,
    prev_k: f32,
}

/// `src` scaled by `k` (0..1), RGB only, the alpha left opaque.
fn scale_into(dst: &mut [u8], src: &[u8], k: f32) {
    let mut lut = [0u8; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        *v = (i as f32 * k + 0.5).min(255.0) as u8;
    }
    for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
        d[0] = lut[s[0] as usize];
        d[1] = lut[s[1] as usize];
        d[2] = lut[s[2] as usize];
        d[3] = 255;
    }
}

impl Scene {
    /// Draw the parts that never change. A screen too small to draw on gets an
    /// inert scene whose frames are empty.
    pub fn new(w: u32, h: u32) -> Scene {
        let ok = w >= 64 && h >= 64 && w <= 16384 && h <= 16384;
        let (dw, dh) = if ok { (w, h) } else { (64, 64) };
        let u = dw.min(dh) as f32;
        let cx = dw as f32 / 2.0;
        let cy = dh as f32 * 0.44;
        let ring_r = 0.13 * u;
        let ring_w = (0.007 * u).max(2.0);
        let star_r = 0.58 * ring_r;
        let dot_r = (0.0115 * u).max(2.5);
        let cap = 0.066 * u;

        // the part of the screen that animates, clamped to the screen
        let half_w = (0.37 * u).min(cx);
        let top = (cy - 0.30 * u).max(0.0);
        let bottom = (cy + 0.41 * u).min(dh as f32);
        let logo = Region { x: (cx - half_w).floor() as u32, y: top.floor() as u32, w: (2.0 * half_w).ceil() as u32, h: (bottom - top).ceil() as u32 };

        // ---- the ground, dithered
        let mut bg = Pixmap::new(dw, dh).expect("screen-sized pixmap");
        {
            let (fw, fh) = (dw as f32, dh as f32);
            let data = bg.data_mut();
            for y in 0..dh {
                for x in 0..dw {
                    let g = ground(x as f32 + 0.5, y as f32 + 0.5, fw, fh);
                    let n = dither(x, y);
                    let i = ((y * dw + x) * 4) as usize;
                    data[i] = (g[0] + n).floor().min(255.0) as u8;
                    data[i + 1] = (g[1] + n).floor().min(255.0) as u8;
                    data[i + 2] = (g[2] + n).floor().min(255.0) as u8;
                    data[i + 3] = 255;
                }
            }
        }

        let bg_logo = bg.clone_rect(tiny_skia::IntRect::from_xywh(logo.x as i32, logo.y as i32, logo.w, logo.h).unwrap()).expect("logo region");
        let work = bg_logo.clone();
        let frame = bg.clone();

        // ---- the glow behind the star
        let gr = (2.5 * star_r).ceil();
        let gs = (2.0 * gr) as u32;
        let mut glow = Pixmap::new(gs, gs).expect("glow");
        let gp = glow_paint(
            gr,
            gr,
            gr,
            vec![
                GradientStop::new(0.0, rgba(52, 211, 153, 0.55)),
                GradientStop::new(0.45, rgba(56, 189, 248, 0.20)),
                GradientStop::new(1.0, rgba(56, 189, 248, 0.0)),
            ],
        );
        glow.fill_rect(Rect::from_xywh(0.0, 0.0, gs as f32, gs as f32).unwrap(), &gp, Transform::identity(), None);

        // ---- the four-point star, as a sprite centred on its own middle
        let pad = 4.0;
        let ss = (2.0 * (star_r + pad)).ceil() as u32;
        let mut star = Pixmap::new(ss, ss).expect("star");
        {
            let c = ss as f32 / 2.0;
            let s = star_r / 32.0;
            let mut pb = PathBuilder::new();
            pb.move_to(c, c - 32.0 * s);
            pb.cubic_to(c + 3.0 * s, c - 9.0 * s, c + 9.0 * s, c - 3.0 * s, c + 32.0 * s, c);
            pb.cubic_to(c + 9.0 * s, c + 3.0 * s, c + 3.0 * s, c + 9.0 * s, c, c + 32.0 * s);
            pb.cubic_to(c - 3.0 * s, c + 9.0 * s, c - 9.0 * s, c + 3.0 * s, c - 32.0 * s, c);
            pb.cubic_to(c - 9.0 * s, c - 3.0 * s, c - 3.0 * s, c - 9.0 * s, c, c - 32.0 * s);
            pb.close();
            if let Some(path) = pb.finish() {
                let paint = gradient_paint((c - star_r, c - star_r), (c + star_r, c + star_r), rgba(52, 211, 153, 1.0), rgba(56, 189, 248, 1.0));
                star.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
            }
        }

        // ---- the word
        let (xs, total) = glyphs::layout();
        let word_w = total * cap;
        let word_x = cx - word_w / 2.0;
        let word_y = cy + ring_r + 0.10 * u;
        let mut letters = Vec::new();
        for (i, g) in glyphs::WORD.iter().enumerate() {
            let sw = glyphs::STROKE * cap;
            let lw = ((g.advance + glyphs::STROKE) * cap + 2.0 * sw).ceil() as u32 + 2;
            let lh = (cap + 2.0 * sw).ceil() as u32 + 2;
            let mut sprite = Pixmap::new(lw.max(4), lh.max(4)).expect("letter");
            let ox = sw;
            let oy = sw;
            if let Some(path) = g.path(cap, ox, oy) {
                let paint = gradient_paint((0.0, oy), (0.0, oy + cap), rgba(246, 250, 255, 1.0), rgba(176, 204, 250, 1.0));
                let stroke = Stroke { width: sw, line_cap: LineCap::Round, line_join: LineJoin::Round, ..Stroke::default() };
                sprite.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
            }
            // where the sprite's top-left lands, relative to the logo region
            let x = word_x + xs[i] * cap - sw - logo.x as f32;
            let y = word_y - sw - logo.y as f32;
            letters.push(Letter { sprite, x: x.round() as i32, y: y.round() as i32 });
        }

        Scene { w: dw, h: dh, ok, cx, cy, ring_r, ring_w, dot_r, logo, bg, bg_logo, work, frame, glow, star, letters, first: true, prev_k: 0.0 }
    }

    #[allow(dead_code)]
    pub fn size(&self) -> (u32, u32) {
        (self.w, self.h)
    }

    pub fn is_drawable(&self) -> bool {
        self.ok
    }

    /// The whole composite, RGBA, premultiplied, opaque. Valid for the region
    /// the last `render` returned (and, after a full frame, everywhere).
    pub fn pixels(&self) -> &[u8] {
        self.frame.data()
    }

    /// Draw the picture at time `t`; return the part of the screen that has to
    /// be written. The first frame, and every frame while the picture is
    /// fading, is the whole screen; otherwise it is the logo's own rectangle.
    pub fn render(&mut self, t: f32, mode: Mode) -> Region {
        let whole = Region { x: 0, y: 0, w: self.w, h: self.h };
        if !self.ok {
            return Region { x: 0, y: 0, w: 0, h: 0 };
        }
        let m = moment(t, mode);
        let k = clamp01(m.k);
        let lx = self.logo.x as f32;
        let ly = self.logo.y as f32;
        let (cx, cy) = (self.cx - lx, self.cy - ly);

        // 1. the ground under the logo, as bright as the picture is now
        if k < 0.999 {
            scale_into(self.work.data_mut(), self.bg_logo.data(), k);
        } else {
            self.work.data_mut().copy_from_slice(self.bg_logo.data());
        }

        let plain = PixmapPaint { quality: FilterQuality::Bilinear, ..PixmapPaint::default() };

        // 2. the glow
        if m.glow_alpha * k > 0.002 {
            let g = &self.glow;
            let paint = PixmapPaint { opacity: clamp01(m.glow_alpha * k), ..plain };
            let tr = Transform::from_translate(cx - g.width() as f32 / 2.0, cy - g.height() as f32 / 2.0);
            self.work.draw_pixmap(0, 0, g.as_ref(), &paint, tr, None);
        }

        // 3. the ring (drawn so far)
        let ring_stroke = Stroke { width: self.ring_w, line_cap: LineCap::Round, ..Stroke::default() };
        if m.ring_alpha * k > 0.002 && m.ring_drawn > 0.0005 {
            let a0 = -std::f32::consts::FRAC_PI_2;
            let path = if m.ring_drawn >= 0.9995 {
                PathBuilder::from_circle(cx, cy, self.ring_r)
            } else {
                arc_path(cx, cy, self.ring_r, a0, a0 + m.ring_drawn * std::f32::consts::TAU)
            };
            if let Some(path) = path {
                let a = 0.55 * m.ring_alpha * k;
                let paint = gradient_paint(
                    (cx - self.ring_r, cy - self.ring_r),
                    (cx + self.ring_r, cy + self.ring_r),
                    rgba(52, 211, 153, a),
                    rgba(56, 189, 248, a),
                );
                self.work.stroke_path(&path, &paint, &ring_stroke, Transform::identity(), None);
            }
        }

        // 4. the star
        if m.star_alpha * k > 0.002 {
            let s = &self.star;
            let sc = m.star_scale;
            let paint = PixmapPaint { opacity: clamp01(m.star_alpha * k), ..plain };
            let tr = Transform::from_row(sc, 0.0, 0.0, sc, cx - sc * s.width() as f32 / 2.0, cy - sc * s.height() as f32 / 2.0);
            self.work.draw_pixmap(0, 0, s.as_ref(), &paint, tr, None);
        }

        // 5. the dot with its trail
        let da = m.dot_alpha * k;
        if da > 0.002 {
            // the trail: a bright arc behind the dot, fading backwards
            let trail_len = 1.9_f32.min(m.lap_angle); // radians (~110 degrees)
            let n = 16;
            for i in 0..n {
                let f0 = i as f32 / n as f32;
                let f1 = (i + 1) as f32 / n as f32;
                let a1 = m.dot_angle - trail_len * (1.0 - f1);
                let a0 = m.dot_angle - trail_len * (1.0 - f0);
                if let Some(path) = arc_path(cx, cy, self.ring_r, a0, a1 + 0.01) {
                    let al = f1 * f1 * 0.85 * da;
                    let mut paint = Paint::default();
                    paint.set_color(rgba(167, 243, 208, al));
                    paint.anti_alias = true;
                    let st = Stroke { width: self.ring_w * (0.9 + 0.5 * f1), line_cap: LineCap::Round, ..Stroke::default() };
                    self.work.stroke_path(&path, &paint, &st, Transform::identity(), None);
                }
            }
            let (dx, dy) = (cx + self.ring_r * m.dot_angle.cos(), cy + self.ring_r * m.dot_angle.sin());
            let gp = glow_paint(
                dx,
                dy,
                self.dot_r * 4.2,
                vec![GradientStop::new(0.0, rgba(110, 231, 183, 0.85 * da)), GradientStop::new(1.0, rgba(110, 231, 183, 0.0))],
            );
            if let Some(rect) = Rect::from_xywh(dx - self.dot_r * 4.2, dy - self.dot_r * 4.2, self.dot_r * 8.4, self.dot_r * 8.4) {
                self.work.fill_rect(rect, &gp, Transform::identity(), None);
            }
            let mut core = Paint::default();
            core.set_color(rgba(236, 254, 255, da));
            core.anti_alias = true;
            if let Some(path) = PathBuilder::from_circle(dx, dy, self.dot_r) {
                self.work.fill_path(&path, &core, FillRule::Winding, Transform::identity(), None);
            }
        }

        // 6. the word
        let rise = 0.014 * self.w.min(self.h) as f32;
        for (i, l) in self.letters.iter().enumerate() {
            let a = m.letter_alpha[i] * k;
            if a > 0.002 {
                let paint = PixmapPaint { opacity: clamp01(a), ..PixmapPaint::default() };
                let y = l.y + (m.letter_slide[i] * rise).round() as i32;
                self.work.draw_pixmap(l.x, y, l.sprite.as_ref(), &paint, Transform::identity(), None);
            }
        }

        // 7. into the frame: the whole screen while the brightness is changing (and the first time), the logo's rectangle after
        let src = PixmapPaint { blend_mode: BlendMode::Source, ..PixmapPaint::default() };
        let changing = k < 0.999 || self.prev_k < 0.999;
        self.prev_k = k;
        if changing || self.first {
            if k < 0.999 {
                scale_into(self.frame.data_mut(), self.bg.data(), k);
            } else {
                self.frame.data_mut().copy_from_slice(self.bg.data());
            }
            self.frame.draw_pixmap(self.logo.x as i32, self.logo.y as i32, self.work.as_ref(), &src, Transform::identity(), None);
            self.first = false;
            whole
        } else {
            self.frame.draw_pixmap(self.logo.x as i32, self.logo.y as i32, self.work.as_ref(), &src, Transform::identity(), None);
            self.logo
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brightest(s: &Scene) -> u8 {
        s.pixels().chunks_exact(4).map(|p| p[0].max(p[1]).max(p[2])).max().unwrap_or(0)
    }
    fn lit(s: &Scene, r: Region) -> usize {
        let w = s.size().0 as usize;
        let d = s.pixels();
        let mut n = 0;
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                let i = (y as usize * w + x as usize) * 4;
                if d[i].max(d[i + 1]).max(d[i + 2]) > 150 {
                    n += 1;
                }
            }
        }
        n
    }

    #[test]
    fn the_timeline_starts_dark_and_ends_lit() {
        let a = moment(0.0, Mode::Boot);
        assert!(a.k < 0.01 && a.star_alpha < 0.01 && a.letter_alpha.iter().all(|&l| l < 0.01));
        let b = moment(3.0, Mode::Boot);
        assert!(b.k > 0.99 && b.star_alpha > 0.99 && b.letter_alpha.iter().all(|&l| l > 0.99) && (b.ring_drawn - 1.0).abs() < 1e-6);
    }

    #[test]
    fn the_letters_come_in_order_and_the_picture_is_complete_in_well_under_a_second() {
        let m = moment(0.17, Mode::Boot);
        for i in 0..4 {
            assert!(m.letter_alpha[i] >= m.letter_alpha[i + 1], "letter {i} before letter {}", i + 1);
        }
        assert!(m.letter_alpha[0] > 0.3 && m.letter_alpha[4] < 0.05, "S is in, x has not started: {:?}", m.letter_alpha);
        // the desktop may take the screen as little as 0.3 s in: by 0.36 s everything must be there
        let done = moment(0.36, Mode::Boot);
        assert!(done.k > 0.999 && done.star_alpha > 0.99 && done.ring_drawn > 0.999);
        assert!(done.letter_alpha.iter().all(|&a| a > 0.99), "{:?}", done.letter_alpha);
    }

    #[test]
    fn the_dot_never_stops_or_jumps_where_the_ring_is_finished() {
        // the angle is continuous and always moving forward through the end of the draw-in
        let dt = 0.004;
        let mut last = moment(0.0, Mode::Boot).dot_angle;
        let mut t = dt;
        let mut min_step = f32::MAX;
        let mut max_step = 0.0f32;
        while t < 4.0 {
            let a = moment(t, Mode::Boot).dot_angle;
            let step = a - last;
            if t > DRAW_START + 0.02 {
                min_step = min_step.min(step);
                max_step = max_step.max(step);
            }
            assert!(step >= -1e-6, "went backwards at {t}");
            last = a;
            t += dt;
        }
        // after it starts, its speed stays between a crawl and a sprint: no stop, no jump
        let lap_rate = std::f32::consts::TAU / LAP_SECS * dt;
        assert!(min_step > 0.5 * lap_rate, "stopped: {min_step} vs {lap_rate}");
        // the draw-in starts at 2.2 times its average speed; the average is a lap in DRAW_END - DRAW_START
        let fastest = 1.3 * 2.2 * (LAP_SECS / (DRAW_END - DRAW_START)) * lap_rate;
        assert!(max_step < fastest, "jumped: {max_step} against {fastest}");
        // and the speed is the same just before and just after the draw-in ends
        let e = 0.002;
        let before = moment(DRAW_END, Mode::Boot).dot_angle - moment(DRAW_END - e, Mode::Boot).dot_angle;
        let after = moment(DRAW_END + e, Mode::Boot).dot_angle - moment(DRAW_END, Mode::Boot).dot_angle;
        assert!((before - after).abs() < 0.12 * after, "speed {before} then {after}");
    }

    #[test]
    fn the_outro_goes_dark_at_both_ends() {
        assert!(moment(0.0, Mode::Outro).k < 0.01);
        assert!(moment(OUTRO_SECS, Mode::Outro).k < 0.01);
        assert!(moment(OUTRO_SECS / 2.0, Mode::Outro).k > 0.99);
    }

    #[test]
    fn a_frame_has_the_right_shape_at_several_sizes() {
        for (w, h) in [(1280, 800), (1920, 1080), (800, 600), (320, 200), (1024, 768), (3840, 2160)] {
            let mut s = Scene::new(w, h);
            assert!(s.is_drawable(), "{w}x{h}");
            let r = s.render(2.0, Mode::Boot);
            assert_eq!((r.w, r.h), (w, h), "the first frame is the whole screen at {w}x{h}");
            assert_eq!(s.pixels().len(), (w * h * 4) as usize);
            // the first frame after a fade is still whole; the one after that is the logo only
            s.render(2.03, Mode::Boot);
            let r2 = s.render(2.06, Mode::Boot);
            assert!(r2.w < w && r2.h < h && r2.w > 0, "later frames are the logo only at {w}x{h}: {r2:?}");
            assert!(r2.x + r2.w <= w && r2.y + r2.h <= h);
        }
    }

    #[test]
    fn a_screen_too_small_to_draw_on_does_nothing_and_does_not_panic() {
        for (w, h) in [(0, 0), (1, 1), (10, 10), (63, 400), (400, 63), (20000, 100)] {
            let mut s = Scene::new(w, h);
            assert!(!s.is_drawable(), "{w}x{h}");
            let r = s.render(1.0, Mode::Boot);
            assert_eq!(r.w * r.h, 0);
        }
    }

    #[test]
    fn it_starts_black_and_ends_with_a_picture() {
        let mut s = Scene::new(1280, 800);
        s.render(0.0, Mode::Boot);
        assert_eq!(brightest(&s), 0, "t=0 is black");
        s.render(3.0, Mode::Boot);
        let b = brightest(&s);
        assert!(b > 200, "t=3 has a bright star and word, brightest {b}");
    }

    #[test]
    fn the_word_is_below_the_ring_and_the_star_is_in_it() {
        let mut s = Scene::new(1280, 800);
        s.render(3.0, Mode::Boot);
        // a band under the ring holds the word; a band well above the ring is empty ground
        let word = Region { x: 480, y: 560, w: 320, h: 80 };
        let sky = Region { x: 480, y: 20, w: 320, h: 80 };
        assert!(lit(&s, word) > 300, "the word has bright strokes: {}", lit(&s, word));
        assert_eq!(lit(&s, sky), 0, "nothing bright above the logo");
        // the star is at the centre of the ring
        let centre = Region { x: 620, y: 332, w: 40, h: 40 };
        assert!(lit(&s, centre) > 200, "bright star at the centre: {}", lit(&s, centre));
    }

    #[test]
    fn the_same_time_gives_the_same_picture_and_a_later_time_a_different_one() {
        let mut a = Scene::new(640, 400);
        let mut b = Scene::new(640, 400);
        a.render(2.0, Mode::Boot);
        b.render(2.0, Mode::Boot);
        assert_eq!(a.pixels(), b.pixels(), "deterministic");
        b.render(2.6, Mode::Boot);
        assert_ne!(a.pixels(), b.pixels(), "the dot has moved");
    }

    #[test]
    fn what_changes_between_frames_is_inside_the_region_returned() {
        let mut s = Scene::new(1280, 800);
        s.render(2.0, Mode::Boot);
        let before = s.pixels().to_vec();
        let r = s.render(2.05, Mode::Boot);
        let after = s.pixels();
        let w = 1280usize;
        for y in 0..800usize {
            for x in 0..w {
                let i = (y * w + x) * 4;
                if before[i..i + 4] != after[i..i + 4] {
                    assert!(
                        x as u32 >= r.x && (x as u32) < r.x + r.w && y as u32 >= r.y && (y as u32) < r.y + r.h,
                        "pixel ({x},{y}) changed outside {r:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_outro_ends_black_and_has_a_picture_in_the_middle() {
        let mut s = Scene::new(1280, 800);
        s.render(OUTRO_SECS / 2.0, Mode::Outro);
        assert!(brightest(&s) > 200);
        s.render(OUTRO_SECS, Mode::Outro);
        assert_eq!(brightest(&s), 0, "the last frame is black");
    }

    #[test]
    fn the_ground_is_dithered_so_its_local_average_follows_the_true_colour() {
        // Plain rounding turns a slow gradient into steps: over a patch of pixels the average is
        // off by up to half a level, which the eye reads as a band. Dithered, the average over a
        // patch tracks the exact value. Measured through the blue glow in 16 x 8 pixel patches (an
        // ordered dither is balanced over its 8 x 8 block, not along one row).
        let s = Scene::new(1280, 800);
        let d = s.bg.data();
        let w = 1280usize;
        let (y0, rows, win) = (96usize, 8usize, 16usize);
        let exact = |x: usize, y: usize| ground(x as f32 + 0.5, y as f32 + 0.5, 1280.0, 800.0)[2] as f64;
        let mut worst_dither = 0.0f64;
        let mut worst_plain = 0.0f64;
        for x0 in (0..w - win).step_by(win) {
            let (mut e, mut dsum, mut p) = (0.0, 0.0, 0.0);
            for y in y0..y0 + rows {
                for x in x0..x0 + win {
                    let ex = exact(x, y);
                    e += ex;
                    dsum += d[(y * w + x) * 4 + 2] as f64;
                    p += (ex + 0.5).floor();
                }
            }
            let n = (rows * win) as f64;
            worst_dither = worst_dither.max(((dsum - e) / n).abs());
            worst_plain = worst_plain.max(((p - e) / n).abs());
        }
        assert!(worst_dither < 0.6 * worst_plain, "dithered worst patch error {worst_dither} against {worst_plain} for plain rounding");
        assert!(worst_dither < 0.2, "dithered worst patch error {worst_dither}");
    }

    #[test]
    fn a_half_faded_frame_is_about_half_as_bright() {
        let mut a = Scene::new(640, 400);
        let mut b = Scene::new(640, 400);
        a.render(3.0, Mode::Boot); // k = 1
        b.render(FADE_IN * 0.5, Mode::Boot); // k = smooth(0.5) = 0.5 exactly
        let mean = |s: &Scene| s.pixels().chunks_exact(4).map(|p| (p[0] as u64 + p[1] as u64 + p[2] as u64) as f64).sum::<f64>() / (640.0 * 400.0 * 3.0);
        // compare only the ground: both pictures have a logo, but at k=0.5 it is dim too, and the ground dominates the mean
        let ratio = mean(&b) / mean(&a);
        assert!(ratio > 0.4 && ratio < 0.62, "ratio {ratio}");
    }
}
