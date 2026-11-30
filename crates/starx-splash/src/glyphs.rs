//! The word "Starx", drawn as rounded strokes.
//!
//! No font: the letters are a handful of lines and arcs in a box one capital
//! high, stroked with round ends so they read as the same family as the
//! capsules of the wallpaper. Nothing here depends on what fonts an image
//! happens to carry, and it is a few kilobytes of code instead of a few hundred
//! of font.
//!
//! Coordinates are y-down, in units of the capital height: the top of the S is
//! y = 0, the baseline y = 1, the lowercase letters stand on the baseline and
//! reach y = XTOP. Angles are in degrees, also y-down: 0 is east, 90 is south,
//! so an increasing angle turns clockwise on screen.

use tiny_skia::{Path, PathBuilder};

/// Top of the lowercase letters (the x-height is 1 - XTOP).
pub const XTOP: f32 = 0.30;
/// Stroke width, in capital heights.
pub const STROKE: f32 = 0.125;
/// Space between one letter's advance and the next letter.
pub const GAP: f32 = 0.20;

#[derive(Clone, Copy, Debug)]
enum Seg {
    Move(f32, f32),
    Line(f32, f32),
    Cubic(f32, f32, f32, f32, f32, f32),
    /// centre, radius, from, to (degrees); continues the current subpath
    /// when it starts where the pen is, otherwise starts a new one.
    Arc(f32, f32, f32, f32, f32),
}

/// One letter: its strokes and how far the pen moves after it.
pub struct Glyph {
    /// which letter (read by the tests)
    #[allow(dead_code)]
    pub ch: char,
    pub advance: f32,
    strokes: &'static [&'static [Seg]],
}

const S: Glyph = Glyph {
    ch: 'S',
    advance: 0.62,
    strokes: &[&[
        // the upper bowl, anticlockwise over the top to the middle...
        Seg::Arc(0.31, 0.25, 0.25, -35.0, -270.0),
        // ...and the lower bowl, clockwise from the middle round the bottom
        Seg::Arc(0.31, 0.75, 0.25, -90.0, 145.0),
    ]],
};

const T: Glyph = Glyph {
    ch: 't',
    advance: 0.56,
    strokes: &[
        // the stem and the hook at its foot
        &[Seg::Move(0.26, 0.06), Seg::Line(0.26, 0.80), Seg::Arc(0.46, 0.80, 0.20, 180.0, 45.0)],
        // the bar
        &[Seg::Move(0.02, XTOP), Seg::Line(0.54, XTOP)],
    ],
};

const A: Glyph = Glyph {
    ch: 'a',
    advance: 0.74,
    strokes: &[
        // the round bowl...
        &[Seg::Arc(0.35, 0.65, 0.35, 0.0, 360.0)],
        // ...and the stem it leans on
        &[Seg::Move(0.70, XTOP), Seg::Line(0.70, 1.0)],
    ],
};

const R: Glyph = Glyph {
    ch: 'r',
    advance: 0.44,
    strokes: &[
        &[Seg::Move(0.06, XTOP), Seg::Line(0.06, 1.0)],
        &[Seg::Move(0.06, 0.66), Seg::Cubic(0.06, 0.44, 0.18, XTOP, 0.40, XTOP)],
    ],
};

const X: Glyph = Glyph {
    ch: 'x',
    advance: 0.64,
    strokes: &[
        &[Seg::Move(0.04, XTOP), Seg::Line(0.60, 1.0)],
        &[Seg::Move(0.60, XTOP), Seg::Line(0.04, 1.0)],
    ],
};

/// "Starx", in order.
pub const WORD: [&Glyph; 5] = [&S, &T, &A, &R, &X];

/// Pen position of each letter's origin, in capital heights from the start of
/// the word, and the total width (stroke ends included).
pub fn layout() -> ([f32; 5], f32) {
    let mut x = [0.0f32; 5];
    let mut pen = STROKE / 2.0;
    for (i, g) in WORD.iter().enumerate() {
        x[i] = pen;
        pen += g.advance + GAP;
    }
    (x, pen - GAP + STROKE / 2.0)
}

/// A cubic approximation of an arc, appended to `pb`. Segments of at most 90
/// degrees; the standard 4/3 * tan(a/4) handle length.
fn arc(pb: &mut PathBuilder, cx: f32, cy: f32, r: f32, a0: f32, a1: f32, scale: f32, ox: f32, oy: f32, pen_at: &mut Option<(f32, f32)>) {
    let steps = ((a1 - a0).abs() / 90.0).ceil().max(1.0) as i32;
    let da = (a1 - a0) / steps as f32;
    let pt = |a: f32| -> (f32, f32) {
        let t = a.to_radians();
        (ox + (cx + r * t.cos()) * scale, oy + (cy + r * t.sin()) * scale)
    };
    let (sx, sy) = pt(a0);
    let eps = 0.01 * scale.max(1.0);
    let continues = match *pen_at {
        Some((px, py)) => (px - sx).abs() < eps && (py - sy).abs() < eps,
        None => false,
    };
    if !continues {
        pb.move_to(sx, sy);
    }
    let k = 4.0 / 3.0 * (da.to_radians() / 4.0).tan();
    for i in 0..steps {
        let t0 = (a0 + da * i as f32).to_radians();
        let t1 = (a0 + da * (i + 1) as f32).to_radians();
        let (x0, y0) = (ox + (cx + r * t0.cos()) * scale, oy + (cy + r * t0.sin()) * scale);
        let (x3, y3) = (ox + (cx + r * t1.cos()) * scale, oy + (cy + r * t1.sin()) * scale);
        let c1 = (x0 + k * r * scale * (-t0.sin()), y0 + k * r * scale * t0.cos());
        let c2 = (x3 - k * r * scale * (-t1.sin()), y3 - k * r * scale * t1.cos());
        pb.cubic_to(c1.0, c1.1, c2.0, c2.1, x3, y3);
        *pen_at = Some((x3, y3));
    }
}

impl Glyph {
    /// The letter's strokes as one path, scaled by `scale` (pixels per capital
    /// height) and moved to (`ox`, `oy`). Stroke it with `STROKE * scale`.
    pub fn path(&self, scale: f32, ox: f32, oy: f32) -> Option<Path> {
        let mut pb = PathBuilder::new();
        for stroke in self.strokes {
            let mut pen: Option<(f32, f32)> = None;
            for seg in stroke.iter() {
                match *seg {
                    Seg::Move(x, y) => {
                        pb.move_to(ox + x * scale, oy + y * scale);
                        pen = Some((ox + x * scale, oy + y * scale));
                    }
                    Seg::Line(x, y) => {
                        pb.line_to(ox + x * scale, oy + y * scale);
                        pen = Some((ox + x * scale, oy + y * scale));
                    }
                    Seg::Cubic(x1, y1, x2, y2, x, y) => {
                        pb.cubic_to(ox + x1 * scale, oy + y1 * scale, ox + x2 * scale, oy + y2 * scale, ox + x * scale, oy + y * scale);
                        pen = Some((ox + x * scale, oy + y * scale));
                    }
                    Seg::Arc(cx, cy, r, a0, a1) => arc(&mut pb, cx, cy, r, a0, a1, scale, ox, oy, &mut pen),
                }
            }
        }
        pb.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_word_is_five_letters_and_has_a_width() {
        let s: String = WORD.iter().map(|g| g.ch).collect();
        assert_eq!(s, "Starx");
        let (x, w) = layout();
        assert!(x.windows(2).all(|p| p[1] > p[0]), "letters advance left to right");
        assert!(w > 3.0 && w < 4.5, "width {w} capital heights");
    }

    #[test]
    fn every_letter_makes_a_path_that_stays_in_its_box() {
        for g in WORD.iter() {
            let p = g.path(100.0, 0.0, 0.0).expect("path");
            let b = p.bounds();
            assert!(b.left() >= -1.0 && b.right() <= (g.advance + 0.1) * 100.0, "{} x {} .. {}", g.ch, b.left(), b.right());
            // bounds of a curve are those of its control points, a few percent wider than the ink
            assert!(b.top() >= -5.0 && b.bottom() <= 105.0, "{} y {} .. {}", g.ch, b.top(), b.bottom());
        }
    }

    #[test]
    fn the_s_is_one_connected_stroke() {
        // the two arcs meet where the pen already is, so the S has a single
        // move-to; a second one would be a gap in the letter
        let p = WORD[0].path(100.0, 0.0, 0.0).unwrap();
        let moves = p.segments().filter(|s| matches!(s, tiny_skia::PathSegment::MoveTo(_))).count();
        assert_eq!(moves, 1);
    }

    #[test]
    fn the_a_is_a_full_circle_and_a_stem() {
        let p = WORD[2].path(100.0, 0.0, 0.0).unwrap();
        let moves = p.segments().filter(|s| matches!(s, tiny_skia::PathSegment::MoveTo(_))).count();
        assert_eq!(moves, 2, "the bowl and the stem");
    }
}
