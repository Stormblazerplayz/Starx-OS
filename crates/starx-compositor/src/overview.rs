//! The overview: every window on the workspace at once, shrunk into a grid.
//!
//! Alt+Tab answers "what else is open" as a list you step through. This answers
//! it as a picture: the windows themselves, in place, small enough to see
//! together, and you point at the one you want. They are different questions --
//! one is "the one I was just in", the other is "the one with the chart in
//! it" -- and a desktop that only has the first makes you cycle through six
//! windows reading titles to find something you would have recognised
//! instantly.
//!
//! Nothing here draws. It is the arithmetic of where each window goes, kept
//! apart from the compositor so it can be checked without a screen: a layout is
//! a claim about rectangles, and rectangles can be asserted.
//!
//! # Scaling that also moves
//!
//! A window is drawn through `RescaleRenderElement`, which scales an element
//! about a point. That is already how the open animation works, and it is
//! enough for this too -- because scaling about a point far enough away *is* a
//! translation with a shrink in it. Scaling by `s` about `O` sends `p` to
//! `O + (p - O) * s`, so the `O` that lands `from` on `to` is
//! `(to - from * s) / (1 - s)`. See [`place`].
//!
//! That is why nothing here introduces a second element type to move a window
//! with: one wrapper, one code path, and the rounded-corner shader keeps
//! working because it is handed the same origin and scale the wrapper was.

use smithay::utils::{Logical, Point, Rectangle, Size};

/// Space left between the grid and the edge of the work area.
pub const MARGIN: i32 = 44;

/// Space between one cell and the next.
pub const GAP: i32 = 26;

/// The largest a window may be drawn in the overview, as a fraction of itself.
///
/// Two reasons, and the first is the one that matters. [`place`] divides by
/// `1 - s`, so a scale of exactly 1 has no origin that moves anything: a window
/// already smaller than its cell would have to be translated by something other
/// than a rescale, which would mean a second element type and a second path
/// through the renderer. Capping the scale below 1 keeps there being one.
///
/// The second is that it looks right. The overview is a step back from the
/// desktop; a window that came out of it at exactly its own size would be the
/// one thing on screen that had not moved.
pub const MAX_SCALE: f64 = 0.86;

/// The smallest a window may be drawn.
///
/// Below this a preview stops being recognisable and becomes a coloured smudge,
/// at which point the overview is no better than the list it exists to improve
/// on. A window that would shrink past this is clipped by its cell instead.
pub const MIN_SCALE: f64 = 0.06;

/// How many columns to lay `n` windows out in.
///
/// The squarest grid that holds them, which keeps each cell as close to the
/// shape of a screen as the count allows -- windows are wider than they are
/// tall, and a grid much wider than it is tall wastes the height.
pub fn columns(n: usize) -> usize {
    if n == 0 {
        return 0;
    }
    let mut c = 1;
    while c * c < n {
        c += 1;
    }
    c
}

/// How many rows `n` windows need in [`columns`] columns.
pub fn rows(n: usize) -> usize {
    let c = columns(n);
    if c == 0 {
        0
    } else {
        n.div_ceil(c)
    }
}

/// The cells, in the order the windows are given, for `n` windows in `area`.
///
/// A short last row is centred rather than left-aligned. Three windows in a
/// two-column grid is one on its own underneath, and putting that one under the
/// left-hand cell makes the arrangement look like a mistake.
///
/// Cells tile the area with [`GAP`] between them, and they -- not the windows
/// inside them -- are what a click is tested against, so there is no dead space
/// between two previews where a click does nothing.
pub fn cells(n: usize, area: Rectangle<i32, Logical>) -> Vec<Rectangle<i32, Logical>> {
    if n == 0 {
        return Vec::new();
    }
    let cols = columns(n) as i32;
    let rows = rows(n) as i32;

    // Never let the margin eat the area on a small screen: a sixth of what is
    // there is better than a negative cell.
    let m = MARGIN.min(area.size.w / 6).min(area.size.h / 6).max(0);
    let g = GAP.min(area.size.w / 20).min(area.size.h / 20).max(0);
    let iw = (area.size.w - 2 * m).max(1);
    let ih = (area.size.h - 2 * m).max(1);

    let cw = ((iw - g * (cols - 1)) / cols).max(1);
    let ch = ((ih - g * (rows - 1)) / rows).max(1);

    // The grid is centred in the area rather than pinned to the margin, so a
    // count that does not divide evenly does not drift to one side.
    let grid_h = rows * ch + (rows - 1) * g;
    let y0 = area.loc.y + m + (ih - grid_h) / 2;

    let mut out = Vec::with_capacity(n);
    for i in 0..n as i32 {
        let r = i / cols;
        let c = i % cols;
        let in_row = if r == rows - 1 {
            n as i32 - r * cols
        } else {
            cols
        };
        let row_w = in_row * cw + (in_row - 1) * g;
        let x0 = area.loc.x + m + (iw - row_w) / 2;
        out.push(Rectangle::new(
            Point::from((x0 + c * (cw + g), y0 + r * (ch + g))),
            Size::from((cw, ch)),
        ));
    }
    out
}

/// The scale that fits a window of `size` into `cell`, aspect preserved.
pub fn scale_for(size: Size<i32, Logical>, cell: Rectangle<i32, Logical>) -> f64 {
    if size.w <= 0 || size.h <= 0 {
        return MAX_SCALE;
    }
    let s = (cell.size.w as f64 / size.w as f64).min(cell.size.h as f64 / size.h as f64);
    s.clamp(MIN_SCALE, MAX_SCALE)
}

/// Where a window of `size` at scale `s` sits inside `cell`, centred.
pub fn centred(size: Size<i32, Logical>, cell: Rectangle<i32, Logical>, s: f64) -> Point<i32, Logical> {
    let w = (size.w as f64 * s).round() as i32;
    let h = (size.h as f64 * s).round() as i32;
    Point::from((
        cell.loc.x + (cell.size.w - w) / 2,
        cell.loc.y + (cell.size.h - h) / 2,
    ))
}

/// Where to scale a window about so that scaling by `s` also moves it.
///
/// Returns the origin -- which is what `RescaleRenderElement` wants, and is
/// therefore whole pixels -- and *where the window actually lands* once that
/// integer origin is used.
///
/// The second half is why this returns a pair. Rounding the origin moves the
/// result by up to `1 / (1 - s)` pixels, which at these scales is several: a
/// highlight drawn at the ideal position would sit a few pixels off the preview
/// it belongs to, and a click tested against the ideal position would miss near
/// the edge. So the realised position is computed from the origin that will
/// really be used, and everything else -- the shadow, the hit test -- is told
/// that instead of the ideal. A layout that is a little off the grid and agrees
/// with itself beats one that is exact in three places and disagrees.
pub fn place(
    from: Point<i32, Logical>,
    to: Point<i32, Logical>,
    s: f64,
) -> (Point<i32, Logical>, Point<i32, Logical>) {
    // `s` comes from `scale_for`, which clamps to at most MAX_SCALE; this is
    // the belt to that brace, because the division below is undefined at 1.
    let s = s.min(MAX_SCALE);
    let ox = ((to.x as f64 - from.x as f64 * s) / (1.0 - s)).round();
    let oy = ((to.y as f64 - from.y as f64 * s) / (1.0 - s)).round();
    // Keep the origin inside what an i32 holds even for a degenerate input.
    let ox = ox.clamp(-1.0e7, 1.0e7) as i32;
    let oy = oy.clamp(-1.0e7, 1.0e7) as i32;
    let landed = Point::from((
        ox + ((from.x - ox) as f64 * s).round() as i32,
        oy + ((from.y - oy) as f64 * s).round() as i32,
    ));
    (Point::from((ox, oy)), landed)
}

/// Which cell contains `p`, if any.
pub fn hit(cells: &[Rectangle<i32, Logical>], p: Point<f64, Logical>) -> Option<usize> {
    let p = Point::<i32, Logical>::from((p.x.floor() as i32, p.y.floor() as i32));
    cells.iter().position(|c| c.contains(p))
}

/// The cell an arrow key moves to from `sel`.
///
/// Movement is within the grid rather than along the list: pressing Down from
/// the top-left goes to the cell underneath, not to the second window. Off the
/// end in either direction clamps rather than wrapping, so holding an arrow
/// settles at the edge instead of cycling.
pub fn step(n: usize, sel: usize, dx: i32, dy: i32) -> usize {
    if n == 0 {
        return 0;
    }
    let cols = columns(n) as i32;
    let rows = rows(n) as i32;
    let sel = sel.min(n - 1) as i32;
    let r = sel / cols;
    let c = sel % cols;
    let nr = (r + dy).clamp(0, rows - 1);
    let nc = (c + dx).clamp(0, cols - 1);
    let i = nr * cols + nc;
    // The last row can be short. Landing past its end goes to the last cell
    // there is, which is what the eye expects of a grid with a ragged bottom.
    i.clamp(0, n as i32 - 1) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> Rectangle<i32, Logical> {
        Rectangle::new(Point::from((0, 40)), Size::from((1280, 760)))
    }

    #[test]
    fn grid_is_as_square_as_the_count_allows() {
        assert_eq!((columns(1), rows(1)), (1, 1));
        assert_eq!((columns(2), rows(2)), (2, 1));
        assert_eq!((columns(3), rows(3)), (2, 2));
        assert_eq!((columns(4), rows(4)), (2, 2));
        assert_eq!((columns(5), rows(5)), (3, 2));
        assert_eq!((columns(9), rows(9)), (3, 3));
        assert_eq!((columns(10), rows(10)), (4, 3));
    }

    #[test]
    fn cells_stay_inside_the_work_area() {
        let a = area();
        for n in 1..=12 {
            for c in cells(n, a) {
                assert!(c.loc.x >= a.loc.x, "n={n} {c:?}");
                assert!(c.loc.y >= a.loc.y, "n={n} {c:?}");
                assert!(c.loc.x + c.size.w <= a.loc.x + a.size.w, "n={n} {c:?}");
                assert!(c.loc.y + c.size.h <= a.loc.y + a.size.h, "n={n} {c:?}");
                assert!(c.size.w > 0 && c.size.h > 0, "n={n} {c:?}");
            }
        }
    }

    #[test]
    fn cells_do_not_overlap() {
        for n in 1..=12 {
            let cs = cells(n, area());
            assert_eq!(cs.len(), n);
            for i in 0..n {
                for j in i + 1..n {
                    assert!(
                        cs[i].intersection(cs[j]).is_none(),
                        "n={n} {i} {j}: {:?} {:?}",
                        cs[i],
                        cs[j]
                    );
                }
            }
        }
    }

    #[test]
    fn a_short_last_row_is_centred() {
        // Three in a two-column grid: the lone one underneath sits between the
        // two above it, not under the left one.
        let cs = cells(3, area());
        let mid_top = (cs[0].loc.x + cs[0].size.w + cs[1].loc.x) / 2;
        let mid_bottom = cs[2].loc.x + cs[2].size.w / 2;
        assert!(
            (mid_top - mid_bottom).abs() <= 1,
            "gap centre {mid_top}, lone cell centre {mid_bottom}"
        );
    }

    #[test]
    fn a_window_keeps_its_shape() {
        let cs = cells(4, area());
        let size = Size::<i32, Logical>::from((1000, 500));
        let s = scale_for(size, cs[0]);
        let (w, h) = (1000.0 * s, 500.0 * s);
        assert!(w <= cs[0].size.w as f64 + 0.5 && h <= cs[0].size.h as f64 + 0.5);
        assert!(((w / h) - 2.0).abs() < 0.01, "{w}x{h}");
    }

    #[test]
    fn a_window_is_never_drawn_at_its_own_size() {
        // The scale has to stay under 1 or `place` has no origin to work
        // with -- this is the property the one-code-path argument rests on, so
        // it is asserted rather than assumed.
        let huge = Rectangle::new(Point::from((0, 0)), Size::from((9000, 9000)));
        assert!(scale_for(Size::from((10, 10)), huge) <= MAX_SCALE);
        assert!(scale_for(Size::from((0, 0)), huge) <= MAX_SCALE);
        // `Size::from` refuses a negative side in a debug build, but a side can
        // still go negative afterwards, so set it the way that would happen.
        let mut negative = Size::from((3, 8));
        negative.w = -3;
        assert!(scale_for(negative, huge) <= MAX_SCALE);
    }

    #[test]
    fn scaling_about_the_origin_lands_where_it_says() {
        // The claim the renderer relies on: apply the transform the compositor
        // will apply, with the integer origin it will really be given, and the
        // window arrives at the reported point exactly.
        for &(fx, fy) in &[(0, 0), (-40, 700), (1279, 799), (37, 41)] {
            for &(tx, ty) in &[(100, 100), (0, 40), (900, 600)] {
                for &s in &[0.1_f64, 0.25, 0.5, 0.7, 0.86] {
                    let from = Point::from((fx, fy));
                    let (o, landed) = place(from, Point::from((tx, ty)), s);
                    let redo = Point::<i32, Logical>::from((
                        o.x + ((from.x - o.x) as f64 * s).round() as i32,
                        o.y + ((from.y - o.y) as f64 * s).round() as i32,
                    ));
                    assert_eq!(redo, landed, "from {from:?} s {s}");
                }
            }
        }
    }

    #[test]
    fn what_it_lands_on_is_close_to_what_was_asked_for() {
        // Rounding the origin costs up to 1/(1-s) pixels. At the scales this
        // uses that is a few, and the number is pinned here so that a change to
        // MAX_SCALE which made it a few dozen is a failing test rather than a
        // highlight that looks slightly wrong.
        let mut worst = 0;
        for &s in &[0.1_f64, 0.3, 0.5, 0.7, 0.86] {
            for x in (0..1200).step_by(37) {
                let (_, landed) = place(Point::from((x, 3 * x / 4)), Point::from((640, 400)), s);
                worst = worst.max((landed.x - 640).abs().max((landed.y - 400).abs()));
            }
        }
        assert!(worst <= 8, "worst placement error {worst}px");
    }

    #[test]
    fn a_click_finds_the_cell_it_is_in() {
        let cs = cells(4, area());
        for (i, c) in cs.iter().enumerate() {
            let mid = Point::<f64, Logical>::from((
                c.loc.x as f64 + c.size.w as f64 / 2.0,
                c.loc.y as f64 + c.size.h as f64 / 2.0,
            ));
            assert_eq!(hit(&cs, mid), Some(i));
        }
        assert_eq!(hit(&cs, Point::from((-5.0, -5.0))), None);
    }

    #[test]
    fn arrows_move_within_the_grid() {
        // Four windows, two by two.
        assert_eq!(step(4, 0, 1, 0), 1);
        assert_eq!(step(4, 0, 0, 1), 2);
        assert_eq!(step(4, 3, -1, 0), 2);
        assert_eq!(step(4, 3, 0, -1), 1);
        // The edges hold rather than wrap.
        assert_eq!(step(4, 0, -1, 0), 0);
        assert_eq!(step(4, 0, 0, -1), 0);
        assert_eq!(step(4, 3, 1, 0), 3);
        assert_eq!(step(4, 3, 0, 1), 3);
        // Three windows: down from the right-hand one of the top row has no
        // cell under it, and goes to the last one rather than nowhere.
        assert_eq!(step(3, 1, 0, 1), 2);
        // And every move from every cell stays in range, for every count.
        for n in 1..=12 {
            for sel in 0..n {
                for (dx, dy) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                    assert!(step(n, sel, dx, dy) < n, "n={n} sel={sel} {dx},{dy}");
                }
            }
        }
    }
}
