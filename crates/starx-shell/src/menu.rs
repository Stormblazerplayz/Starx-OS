//! The start menu.
//!
//! Three things on one panel of aurora glass: who you are and how to leave
//! (a greeting, the clock, lock / sleep / restart / power), a search field, and
//! then, under it, either **home** -- the places you go, the apps you pinned and
//! the files you touched last -- or a **list**: every installed app, or the
//! results of what you are typing. The same panel, the same keys; typing is what
//! turns home into a list, and clearing the field is what turns it back.
//!
//! Everything shown is read from the machine. The account name comes from the
//! environment, the places are filtered to directories that actually exist, and
//! the suggested files are the most recently modified files in the usual
//! folders with their real ages. A menu that lists a Documents folder you do
//! not have, or invents a recent file, is worse than one that shows less.
//!
//! # Why it is built the way it is
//!
//! The menu used to be rasterised from scratch for every frame of every
//! animation: a pane of blurred glass, a dozen gradients, every icon and every
//! word, up to sixty times a second. On a machine that draws in software that
//! is a hundred milliseconds a frame, and the menu arrived in two jerks -- or,
//! when the surface took longer to come up than the animation lasted, did not
//! animate at all.
//!
//! So the expensive part is drawn **once**. [`View`] keeps the glass as a
//! cached picture and puts everything that can move on top of a copy of it each
//! frame: the plates under the pointer, the selection that slides from one item
//! to the next, the rows that scroll, the tiles that rise in one after another.
//! That is a few dozen small shapes and a few hundred glyphs, a few milliseconds
//! on the slowest machine here -- and nothing at all when nothing is moving.
//! The panel *arriving* is not done here at all: the compositor does that, from
//! the finished picture, on its own clock (`anim::panel_style` in the
//! compositor).
//!
//! One `Geom` drives painting and hit testing -- the same rule the bar follows
//! -- so a tile can never be drawn somewhere the click handler is not looking.

use std::collections::HashMap;
use std::time::Instant;

use starx_motion::{feel, lerp, staggered, Chase};
use tiny_skia::{
    Color, GradientStop, LineCap, LineJoin, LinearGradient, Paint, PathBuilder, Pixmap, Point,
    Rect, SpreadMode, Stroke, Transform,
};

use crate::apps::App;
use crate::glass::Backdrop;
use crate::icons::Icons;
use crate::render::{
    aurora, edge, fill, gradient, icon, pane, plate, rim, round_rect, sheen, solid, Icon,
    LAUNCHERS, MINT, SKY,
};
use crate::sys::Recent;
use crate::text::Text;

// ------------------------------------------------------------------ metrics

const PAD: f32 = 22.0;
const RADIUS: f32 = 26.0;
const SEARCH_Y: f32 = 88.0;
const SEARCH_H: f32 = 44.0;
/// Where the body starts, under the search field.
const BODY_Y: f32 = 148.0;
const CHIP_H: f32 = 28.0;
const PLACE_W: f32 = 112.0;
const SECTION_H: f32 = 28.0;
/// One pinned tile's cell. The plate inside it is `PLATE` square.
const CELL_H: f32 = 98.0;
const PLATE: f32 = 56.0;
const REC_H: f32 = 50.0;
const ROW_H: f32 = 46.0;
/// How much later each thing in the menu starts arriving than the one before it,
/// and how long each takes. Short on purpose: a menu is something you reach for,
/// and one that takes half a second to finish arriving is one you are waiting for.
const ENTER_STEP: f32 = 0.014;
const ENTER_TIME: f32 = 0.18;
/// The session controls in the header: size and spacing.
const CTRL: f32 = 34.0;
const CTRL_GAP: f32 = 4.0;
const CONTROLS: usize = 4;

fn fg() -> Color {
    Color::from_rgba8(236, 240, 250, 255)
}
fn dim() -> Color {
    Color::from_rgba8(146, 154, 178, 255)
}
fn faded(c: Color, a: f32) -> Color {
    let mut c = c;
    c.set_alpha((c.alpha() * a).clamp(0.0, 1.0));
    c
}
fn white(a: f32) -> Paint<'static> {
    solid(Color::from_rgba8(255, 255, 255, (a.clamp(0.0, 1.0) * 255.0) as u8))
}
/// A rectangle that cannot fail to be one: animation arithmetic produces zero
/// and negative sizes at the edges, and a `None` there is a panic in a frame
/// that has nothing wrong with it.
fn rc(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect::from_xywh(x, y, w.max(0.5), h.max(0.5))
        .unwrap_or_else(|| Rect::from_xywh(0.0, 0.0, 1.0, 1.0).expect("unit"))
}
fn stroke(width: f32) -> Stroke {
    Stroke { width, line_cap: LineCap::Round, line_join: LineJoin::Round, ..Default::default() }
}

// ---------------------------------------------------------------- the modes

/// What the body of the menu is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Places, pinned apps, suggested files.
    Home,
    /// Every installed app, as a list.
    All,
    /// What the field matches.
    Search,
}

impl Mode {
    pub fn of(query: &str, all: bool) -> Mode {
        if !query.trim().is_empty() {
            Mode::Search
        } else if all {
            Mode::All
        } else {
            Mode::Home
        }
    }

    pub fn is_list(self) -> bool {
        self != Mode::Home
    }
}

// --------------------------------------------------------------------- Geom

/// Where everything is, for one display size.
#[derive(Clone, Copy)]
pub struct Geom {
    pub w: f32,
    pub h: f32,
    cols: usize,
    places_y: Option<f32>,
    head_y: f32,
    grid_y: f32,
    pin_rows: usize,
    rec_head_y: f32,
    rec_y: f32,
    rec_cols: usize,
    rec_rows: usize,
    list_y: f32,
    list_rows: usize,
}

impl Geom {
    /// Size the menu for a display.
    ///
    /// Proportional, then clamped at both ends: a fraction alone would be
    /// unusable on a small screen and absurd on a large one. The text does not
    /// scale -- shrinking it is how a menu becomes unreadable -- so a smaller
    /// panel shows fewer tiles and rows rather than smaller ones.
    pub fn for_screen(screen_w: i32, screen_h: i32) -> Self {
        let w = (screen_w as f32 * 0.54).clamp(560.0, 800.0);
        let h = (screen_h as f32 * 0.72).clamp(420.0, 640.0);
        let inner = w - 2.0 * PAD;
        let cols = ((inner / 100.0) as usize).clamp(3, 7);

        let mut y = BODY_Y;
        let places_y = if h >= 500.0 {
            let p = y;
            y += CHIP_H + 12.0;
            Some(p)
        } else {
            None
        };
        let head_y = y;
        let grid_y = head_y + SECTION_H;
        let avail = h - PAD - grid_y;
        // Two rows of pins if that still leaves room for a row of files under
        // them; one otherwise.
        let pin_rows = if avail >= 2.0 * CELL_H + 12.0 + SECTION_H + REC_H { 2 } else { 1 };
        let rec_head_y = grid_y + pin_rows as f32 * CELL_H + 8.0;
        let rec_y = rec_head_y + SECTION_H;
        let rec_rows = (((h - PAD - rec_y) / REC_H) as usize).min(3);
        let rec_cols = if inner >= 500.0 { 2 } else { 1 };
        let list_y = BODY_Y + 30.0;
        let list_rows = (((h - PAD - list_y) / ROW_H) as usize).max(1);

        Self {
            w,
            h,
            cols,
            places_y,
            head_y,
            grid_y,
            pin_rows,
            rec_head_y,
            rec_y,
            rec_cols,
            rec_rows,
            list_y,
            list_rows,
        }
    }

    /// How many list rows fit under the field.
    pub fn rows(&self) -> usize {
        self.list_rows
    }

    /// How many pinned tiles are drawn at all.
    pub fn pins(&self) -> usize {
        self.cols * self.pin_rows
    }

    /// How many suggested files are drawn.
    pub fn recents(&self) -> usize {
        (self.rec_cols * self.rec_rows).min(6)
    }

    /// Tiles per row in the pinned grid, for the arrow keys.
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// How many place shortcuts are drawn: none when the panel is too short to
    /// spare the row.
    pub fn places_shown(&self, places: usize) -> usize {
        if self.places_y.is_some() {
            places.min(4)
        } else {
            0
        }
    }

    /// Columns in the suggested files, for the arrow keys.
    pub fn rec_cols(&self) -> usize {
        self.rec_cols
    }

    fn inner_w(&self) -> f32 {
        self.w - 2.0 * PAD
    }

    fn avatar(&self) -> Rect {
        rc(PAD, 18.0, 44.0, 44.0)
    }

    /// One session control, counted from the right.
    ///
    /// `CTRL` and `CTRL_GAP` are the only places the spacing exists, so a fifth
    /// control is `CONTROLS = 5` and not four rectangles to keep in step.
    fn control(&self, from_right: usize) -> Rect {
        rc(
            self.w - PAD - 6.0 - CTRL - from_right as f32 * (CTRL + CTRL_GAP),
            20.0,
            CTRL,
            CTRL,
        )
    }

    /// The capsule the controls sit in.
    fn capsule(&self) -> Rect {
        let left = self.control(CONTROLS - 1).left() - 6.0;
        let right = self.control(0).right() + 6.0;
        rc(left, 14.0, right - left, CTRL + 12.0)
    }

    fn search(&self) -> Rect {
        rc(PAD, SEARCH_Y, self.inner_w(), SEARCH_H)
    }

    fn clear(&self) -> Rect {
        let s = self.search();
        rc(s.right() - 36.0, s.top() + 9.0, 26.0, 26.0)
    }

    fn place(&self, i: usize) -> Rect {
        rc(
            PAD + i as f32 * (PLACE_W + 8.0),
            self.places_y.unwrap_or(BODY_Y),
            PLACE_W,
            CHIP_H,
        )
    }

    /// "All apps >", right-aligned in the Pinned heading's row.
    fn all_chip(&self) -> Rect {
        rc(self.w - PAD - 96.0, self.head_y, 96.0, 24.0)
    }

    /// "< Pinned", in the same place on the list's heading row.
    fn back_chip(&self) -> Rect {
        rc(self.w - PAD - 96.0, BODY_Y, 96.0, 24.0)
    }

    /// A pinned tile's whole cell: what the pointer is tested against.
    fn pin(&self, i: usize) -> Rect {
        let cw = self.inner_w() / self.cols as f32;
        let (col, row) = (i % self.cols, i / self.cols);
        rc(PAD + col as f32 * cw, self.grid_y + row as f32 * CELL_H, cw, CELL_H - 2.0)
    }

    /// The plate a pinned tile's icon stands on, centred at the top of its cell.
    fn pin_plate(&self, i: usize) -> Rect {
        let c = self.pin(i);
        rc(c.left() + (c.width() - PLATE) / 2.0, c.top() + 4.0, PLATE, PLATE)
    }

    fn recent(&self, i: usize) -> Rect {
        let cw = self.inner_w() / self.rec_cols as f32;
        let (col, row) = (i % self.rec_cols, i / self.rec_cols);
        rc(PAD + col as f32 * cw, self.rec_y + row as f32 * REC_H, cw - 8.0, REC_H - 4.0)
    }

    /// Row `i` of the list as it is on screen when it is not mid-scroll.
    fn row(&self, i: usize) -> Rect {
        rc(PAD - 8.0, self.list_y + i as f32 * ROW_H, self.inner_w() + 16.0, ROW_H - 4.0)
    }
}

// ---------------------------------------------------------------------- Pin

/// One tile in the pinned grid.
pub struct Pin {
    pub label: String,
    /// The drawn glyph, for the five the bar defines. None for anything
    /// discovered, which falls back to a letter.
    pub glyph: Option<Icon>,
    pub from: u32,
    pub to: u32,
    /// The command to run, arguments and all.
    ///
    /// Resolved here rather than at the click. The bar's own launchers are
    /// written as a list of alternative executables, and treating that list as
    /// a command ran the first name that existed with none of its arguments --
    /// so a pin for `foot -e starx-install` opened a bare terminal.
    pub argv: Vec<String>,
    /// Whether it has to be run inside a terminal emulator.
    pub terminal: bool,
    /// Icon names or paths to try, best first.
    pub icons: Vec<String>,
}

/// The pinned grid: the bar's launchers first, then whatever else is installed.
pub fn pinned(apps: &[App], limit: usize) -> Vec<Pin> {
    let mut out: Vec<Pin> = LAUNCHERS
        .iter()
        .map(|l| Pin {
            label: l.label.to_string(),
            glyph: Some(l.icon),
            from: l.from,
            to: l.to,
            // The first alternative that is actually installed, as a command of
            // its own. Falling back to the first name keeps the tile drawn even
            // when nothing matches, which is how it behaved before.
            argv: vec![crate::sys::resolve(l.execs)
                .unwrap_or_else(|| l.execs.first().copied().unwrap_or("").to_string())],
            terminal: false,
            icons: l.icons.iter().map(|i| i.to_string()).collect(),
        })
        .collect();

    for a in apps.iter().filter(|a| a.key != "settings") {
        if out.len() >= limit {
            break;
        }
        if out.iter().any(|p| p.label.eq_ignore_ascii_case(&a.name)) {
            continue;
        }
        out.push(Pin {
            label: a.name.clone(),
            glyph: None,
            from: 0x64748b,
            to: 0x475569,
            argv: a.argv.clone(),
            terminal: a.terminal,
            // What the .desktop file said, then the name itself: some packages
            // name the icon after the binary and omit the key.
            icons: vec![a.icon.clone(), a.key.clone()],
        });
    }
    out.truncate(limit);
    out
}

// ---------------------------------------------------------------------- Hit

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Hit {
    /// A row in the list, as an index into what is on screen.
    Row(usize),
    Pin(usize),
    Place(usize),
    Recent(usize),
    /// "All apps >".
    AllApps,
    /// "< Pinned", back from the full list.
    Back,
    /// The little x in the search field.
    Clear,
    /// The field itself: it highlights, and clicking it does nothing.
    Search,
    Power,
    Restart,
    Sleep,
    Lock,
}

#[allow(clippy::too_many_arguments)]
pub fn hit(
    g: &Geom,
    x: f64,
    y: f64,
    mode: Mode,
    rows_shown: usize,
    pins: usize,
    places: usize,
    recents: usize,
) -> Option<Hit> {
    let (x, y) = (x as f32, y as f32);
    let inside = |r: Rect| x >= r.left() && x <= r.right() && y >= r.top() && y <= r.bottom();

    // The controls first, and as a table: a row of `if`s was the shape that
    // made adding another one a chance to forget it.
    for (r, what) in [
        (g.control(0), Hit::Power),
        (g.control(1), Hit::Restart),
        (g.control(2), Hit::Sleep),
        (g.control(3), Hit::Lock),
    ] {
        if inside(r) {
            return Some(what);
        }
    }
    if mode == Mode::Search && inside(g.clear()) {
        return Some(Hit::Clear);
    }
    if inside(g.search()) {
        return Some(Hit::Search);
    }
    match mode {
        Mode::Home => {
            for i in 0..g.places_shown(places) {
                if inside(g.place(i)) {
                    return Some(Hit::Place(i));
                }
            }
            if inside(g.all_chip()) {
                return Some(Hit::AllApps);
            }
            for i in 0..pins {
                if inside(g.pin(i)) {
                    return Some(Hit::Pin(i));
                }
            }
            for i in 0..recents {
                if inside(g.recent(i)) {
                    return Some(Hit::Recent(i));
                }
            }
        }
        Mode::All | Mode::Search => {
            if mode == Mode::All && inside(g.back_chip()) {
                return Some(Hit::Back);
            }
            for i in 0..rows_shown {
                if inside(g.row(i)) {
                    return Some(Hit::Row(i));
                }
            }
        }
    }
    None
}

/// Where an arrow key takes the selection on the home page.
///
/// The selection runs over the pinned tiles and then the suggested files as one
/// list, but it moves as two grids: left and right along a row, up and down a
/// column, and off the bottom of the tiles onto the file beneath them (and back).
/// A move that has nowhere to go stays where it is -- it does not wrap, because
/// holding an arrow should settle at an edge rather than loop.
pub fn home_step(
    sel: usize,
    dx: i32,
    dy: i32,
    pins: usize,
    cols: usize,
    recents: usize,
    rec_cols: usize,
) -> usize {
    let total = pins + recents;
    if total == 0 {
        return 0;
    }
    let sel = sel.min(total - 1);
    let (cols, rec_cols) = (cols.max(1), rec_cols.max(1));
    if sel < pins {
        let (row, col) = (sel / cols, sel % cols);
        if dx < 0 {
            return if col > 0 { sel - 1 } else { sel };
        }
        if dx > 0 {
            return if col + 1 < cols && sel + 1 < pins { sel + 1 } else { sel };
        }
        if dy < 0 {
            return if row > 0 { sel - cols } else { sel };
        }
        if dy > 0 {
            if sel + cols < pins {
                return sel + cols;
            }
            if recents > 0 {
                // The file under the tile's middle, not under its left edge.
                let c = (((col as f32 + 0.5) / cols as f32) * rec_cols as f32) as usize;
                return pins + c.min(rec_cols - 1).min(recents - 1);
            }
        }
        sel
    } else {
        let i = sel - pins;
        let (row, col) = (i / rec_cols, i % rec_cols);
        if dx < 0 {
            return if col > 0 { sel - 1 } else { sel };
        }
        if dx > 0 {
            return if col + 1 < rec_cols && i + 1 < recents { sel + 1 } else { sel };
        }
        if dy < 0 {
            if row > 0 {
                return sel - rec_cols;
            }
            if pins > 0 {
                let last_row = (pins - 1) / cols;
                let c = (((col as f32 + 0.5) / rec_cols as f32) * cols as f32) as usize;
                return (last_row * cols + c.min(cols - 1)).min(pins - 1);
            }
            return sel;
        }
        if dy > 0 && i + rec_cols < recents {
            return sel + rec_cols;
        }
        sel
    }
}

// -------------------------------------------------------------------- small

/// The clock without its seconds: "2:07:48 AM" is "2:07 AM". A menu is not a
/// stopwatch, and a number that changes every second is a number that draws
/// the eye away from everything else on it.
pub fn no_seconds(clock: &str) -> String {
    let mut parts = clock.splitn(3, ':');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(h), Some(m), Some(rest)) => {
            let suffix = rest.split_once(' ').map(|(_, s)| s).unwrap_or("");
            if suffix.is_empty() {
                format!("{h}:{m}")
            } else {
                format!("{h}:{m} {suffix}")
            }
        }
        _ => clock.to_string(),
    }
}

/// Draw something at an opacity.
///
/// A gradient fill has no opacity of its own, and the stand-in for one -- laying
/// the glass colour back over it -- leaves a dark square where a tile that has
/// not arrived yet should be nothing at all. So it is drawn full strength into a
/// small pixmap of its own and that is what is faded, which is also how every
/// real compositor does it.
fn faded_draw(pm: &mut Pixmap, r: Rect, a: f32, draw: impl FnOnce(&mut Pixmap, Rect)) {
    if a <= 0.004 {
        return;
    }
    if a >= 0.996 {
        draw(pm, r);
        return;
    }
    let (w, h) = (r.width().ceil() as u32 + 4, r.height().ceil() as u32 + 4);
    let Some(mut tmp) = Pixmap::new(w, h) else { return };
    // The same shape, two pixels in from the corner of the small pixmap, so its
    // antialiased edge is inside it.
    let local = rc(2.0, 2.0, r.width(), r.height());
    draw(&mut tmp, local);
    pm.draw_pixmap(
        (r.left() - 2.0).round() as i32,
        (r.top() - 2.0).round() as i32,
        tmp.as_ref(),
        &tiny_skia::PixmapPaint { opacity: a.clamp(0.0, 1.0), ..Default::default() },
        Transform::identity(),
        None,
    );
}

/// The gradient a name gets when it has no icon of its own: one of eight pairs
/// from the aurora's own family, chosen by the name so the same app is always
/// the same colour. A row of identical grey tiles with different letters on them
/// reads as a list of placeholders.
pub(crate) fn tile_colours(name: &str) -> (u32, u32) {
    const PAIRS: [(u32, u32); 8] = [
        (0x34d399, 0x0ea5e9),
        (0x38bdf8, 0x6366f1),
        (0x8b5cf6, 0xd946ef),
        (0xf472b6, 0xfb7185),
        (0xfbbf24, 0xf97316),
        (0x2dd4bf, 0x22c55e),
        (0x60a5fa, 0x2563eb),
        (0xa78bfa, 0x6366f1),
    ];
    let h = name
        .bytes()
        .fold(2166136261u32, |h, b| (h ^ b as u32).wrapping_mul(16777619));
    PAIRS[(h as usize) % PAIRS.len()]
}

/// A rounded tile with a letter in it, for anything with no drawn icon.
fn letter_tile(pm: &mut Pixmap, text: &mut Text, r: Rect, label: &str, from: u32, to: u32, a: f32) {
    let (from, to) = if from == 0x64748b { tile_colours(label) } else { (from, to) };
    faded_draw(pm, r, a, |pm, r| {
        if let Some(p) = round_rect(r, r.width() * 0.3) {
            fill(pm, &p, &gradient(r, from, to));
            sheen(pm, r, r.width() * 0.3, 50);
        }
        let ch: String = label.chars().next().unwrap_or('?').to_uppercase().collect();
        let size = r.width() * 0.5;
        let w = text.width(&ch, size, true);
        text.draw(
            &mut pm.as_mut(),
            &ch,
            r.left() + (r.width() - w) / 2.0,
            r.top() + r.height() * 0.7,
            size,
            true,
            Color::from_rgba8(255, 255, 255, 235),
        );
    });
}

/// Clip a label to a width, with an ellipsis rather than a hard cut.
fn elide(text: &mut Text, s: &str, px: f32, bold: bool, max: f32) -> String {
    if text.width(s, px, bold) <= max {
        return s.to_string();
    }
    let mut out = String::new();
    for c in s.chars() {
        let mut trial = out.clone();
        trial.push(c);
        if text.width(&format!("{trial}…"), px, bold) > max {
            break;
        }
        out.push(c);
    }
    format!("{out}…")
}

// ------------------------------------------------------------------- glyphs
//
// The session controls are drawn, not set in the font: the font in here is a
// text face, and whatever arrow or moon it happens to carry is not something
// to build a control out of. Each is drawn about a centre, at 1x.

fn glyph_power(pm: &mut Pixmap, cx: f32, cy: f32, ink: Color) {
    if let Some(p) = round_rect(rc(cx - 6.0, cy - 5.0, 12.0, 12.0), 6.0) {
        pm.stroke_path(&p, &solid(ink), &stroke(1.6), Transform::identity(), None);
    }
    if let Some(p) = round_rect(rc(cx - 0.8, cy - 8.0, 1.6, 7.5), 0.8) {
        fill(pm, &p, &solid(ink));
    }
}

/// An arc most of the way round with a head on the end. The gap is what stops
/// it reading as the power button's ring.
fn glyph_restart(pm: &mut Pixmap, cx: f32, cy: f32, ink: Color) {
    let rad = 5.6;
    let mut arc = PathBuilder::new();
    const STEPS: usize = 24;
    for i in 0..=STEPS {
        let a = -0.9 - i as f32 / STEPS as f32 * 5.2;
        let (x, y) = (cx + rad * a.cos(), cy + rad * a.sin());
        if i == 0 {
            arc.move_to(x, y);
        } else {
            arc.line_to(x, y);
        }
    }
    if let Some(p) = arc.finish() {
        pm.stroke_path(&p, &solid(ink), &stroke(1.6), Transform::identity(), None);
    }
    let mut head = PathBuilder::new();
    head.move_to(cx + rad + 2.4, cy - 3.6);
    head.line_to(cx + rad - 2.4, cy - 4.6);
    head.line_to(cx + rad + 0.2, cy - 0.4);
    head.close();
    if let Some(p) = head.finish() {
        fill(pm, &p, &solid(ink));
    }
}

/// A crescent: the part of one disc that a second, pushed to the right, does
/// not cover. Drawn that way rather than as a thick arc because a crescent's
/// whole shape is that it is wide in the middle and comes to a point at both
/// tips, and a stroked arc has two ends of equal width.
fn glyph_sleep(pm: &mut Pixmap, cx: f32, cy: f32, ink: Color) {
    let (mx, my, mr, md) = (cx + 1.6, cy, 6.4_f32, 2.6_f32);
    let cross = (md / 2.0).atan2((mr * mr - md * md / 4.0).sqrt());
    let a0 = std::f32::consts::FRAC_PI_2 - cross;
    let mut moon = PathBuilder::new();
    const N: usize = 26;
    for i in 0..=N {
        let a = a0 + i as f32 / N as f32 * (2.0 * std::f32::consts::PI - 2.0 * a0);
        let (x, y) = (mx + mr * a.cos(), my + mr * a.sin());
        if i == 0 {
            moon.move_to(x, y);
        } else {
            moon.line_to(x, y);
        }
    }
    let b0 = std::f32::consts::PI - a0;
    for i in 0..=N {
        let a = (2.0 * std::f32::consts::PI - b0)
            - i as f32 / N as f32 * (2.0 * std::f32::consts::PI - 2.0 * b0);
        moon.line_to(mx + md + mr * a.cos(), my + mr * a.sin());
    }
    moon.close();
    if let Some(p) = moon.finish() {
        fill(pm, &p, &solid(ink));
    }
}

/// A padlock: a filled body with a shackle above it, the keyhole punched out.
fn glyph_lock(pm: &mut Pixmap, cx: f32, cy: f32, ink: Color, hole: Color) {
    if let Some(p) = round_rect(rc(cx - 5.6, cy - 0.6, 11.2, 8.6), 2.0) {
        fill(pm, &p, &solid(ink));
    }
    let mut shackle = PathBuilder::new();
    const ARCH: usize = 18;
    let sr = 3.5_f32;
    let top = cy - 3.4;
    shackle.move_to(cx - sr, cy + 0.4);
    shackle.line_to(cx - sr, top);
    for i in 0..=ARCH {
        let a = std::f32::consts::PI + i as f32 / ARCH as f32 * std::f32::consts::PI;
        shackle.line_to(cx + sr * a.cos(), top + sr * a.sin());
    }
    shackle.line_to(cx + sr, cy + 0.4);
    if let Some(p) = shackle.finish() {
        pm.stroke_path(&p, &solid(ink), &stroke(1.6), Transform::identity(), None);
    }
    if let Some(p) = round_rect(rc(cx - 0.8, cy + 2.0, 1.6, 3.6), 0.8) {
        fill(pm, &p, &solid(hole));
    }
}

fn glyph_search(pm: &mut Pixmap, cx: f32, cy: f32, ink: Color) {
    let mut c = PathBuilder::new();
    c.push_circle(cx - 1.2, cy - 1.2, 5.2);
    if let Some(p) = c.finish() {
        pm.stroke_path(&p, &solid(ink), &stroke(1.7), Transform::identity(), None);
    }
    let mut h = PathBuilder::new();
    h.move_to(cx + 2.6, cy + 2.6);
    h.line_to(cx + 6.4, cy + 6.4);
    if let Some(p) = h.finish() {
        pm.stroke_path(&p, &solid(ink), &stroke(1.9), Transform::identity(), None);
    }
}

fn glyph_cross(pm: &mut Pixmap, cx: f32, cy: f32, ink: Color) {
    let mut c = PathBuilder::new();
    c.move_to(cx - 3.6, cy - 3.6);
    c.line_to(cx + 3.6, cy + 3.6);
    c.move_to(cx + 3.6, cy - 3.6);
    c.line_to(cx - 3.6, cy + 3.6);
    if let Some(p) = c.finish() {
        pm.stroke_path(&p, &solid(ink), &stroke(1.6), Transform::identity(), None);
    }
}

/// A small chevron, pointing right or left.
fn glyph_chevron(pm: &mut Pixmap, cx: f32, cy: f32, ink: Color, right: bool) {
    let d = if right { 1.0 } else { -1.0 };
    let mut c = PathBuilder::new();
    c.move_to(cx - 2.0 * d, cy - 3.6);
    c.line_to(cx + 1.8 * d, cy);
    c.line_to(cx - 2.0 * d, cy + 3.6);
    if let Some(p) = c.finish() {
        pm.stroke_path(&p, &solid(ink), &stroke(1.6), Transform::identity(), None);
    }
}

// --------------------------------------------------------------------- View

/// The inputs a frame of the menu is drawn from. All borrowed: the menu owns
/// nothing it did not make itself, so the shell stays the one place the apps,
/// the places and the query live.
pub struct Ctx<'a> {
    pub g: &'a Geom,
    pub user: &'a str,
    pub greeting: &'a str,
    pub clock: &'a str,
    pub date: &'a str,
    pub query: &'a str,
    pub all: bool,
    pub results: &'a [&'a App],
    /// The first result shown.
    pub scroll: usize,
    /// The selection: an index into the list, or in home into the pins and then
    /// the files.
    pub sel: usize,
    /// Whether the keyboard has been used, which is what makes the selection
    /// show on the home grid. (In a list it always shows: Enter needs a target.)
    pub kbd: bool,
    pub pins: &'a [Pin],
    pub places: &'a [(String, String)],
    pub recents: &'a [Recent],
    pub accent: Color,
    pub hover: Option<Hit>,
    pub pressed: Option<Hit>,
    pub backdrop: Option<Backdrop<'a>>,
    /// Bumped by the shell whenever it rebuilds the backdrop, so a changed
    /// wallpaper redraws the glass.
    pub glass_gen: u32,
}

#[derive(Clone, Copy, PartialEq)]
struct BaseKey {
    w: u32,
    h: u32,
    at: (i32, i32),
    gen: u32,
    has_glass: bool,
}

/// The menu's drawing state: the cached glass, the frame being composed, and
/// every spring that is in flight.
pub struct View {
    base: Option<(Pixmap, BaseKey)>,
    frame: Pixmap,
    /// The first frame of this opening, for the tiles rising in one by one.
    born: Option<Instant>,
    /// When the list last changed what it holds (the query, the mode), so its
    /// rows rise in again.
    list_at: Option<Instant>,
    last_query: String,
    mode: Mode,
    /// 0 is home, 1 is the list.
    mode_t: Chase,
    hov: HashMap<Hit, Chase>,
    prs: HashMap<Hit, Chase>,
    /// The selection highlight's rectangle: x, y, w, h, each a spring.
    sel_box: [Chase; 4],
    sel_on: Chase,
    sel_placed: bool,
    ring: Chase,
    scroll: Chase,
}

impl Default for View {
    fn default() -> Self {
        Self::new()
    }
}

impl View {
    pub fn new() -> Self {
        let now = Instant::now();
        let sp = |v: f32| Chase::at_rest(now, v, feel::SNAP, feel::EPS_PX);
        Self {
            base: None,
            frame: Pixmap::new(1, 1).expect("1x1"),
            born: None,
            list_at: None,
            last_query: String::new(),
            mode: Mode::Home,
            mode_t: Chase::at_rest(now, 0.0, feel::GLIDE, feel::EPS_UNIT),
            hov: HashMap::new(),
            prs: HashMap::new(),
            sel_box: [sp(0.0), sp(0.0), sp(0.0), sp(0.0)],
            sel_on: Chase::at_rest(now, 0.0, feel::SNAP, feel::EPS_UNIT),
            sel_placed: false,
            ring: Chase::at_rest(now, 0.0, feel::SNAP, feel::EPS_UNIT),
            scroll: Chase::at_rest(now, 0.0, feel::GLIDE, 0.002),
        }
    }

    /// The composed frame, as tiny-skia's premultiplied RGBA.
    pub fn pixmap(&self) -> &Pixmap {
        &self.frame
    }

    /// Whether anything is still moving, so the shell knows to ask for another
    /// frame. False on a menu that is simply sitting there.
    pub fn animating(&self, now: Instant) -> bool {
        self.born
            .is_some_and(|b| starx_motion::elapsed(b, now) < ENTER_TIME + 24.0 * ENTER_STEP + 0.05)
            || self
                .list_at
                .is_some_and(|l| starx_motion::elapsed(l, now) < ENTER_TIME + 13.0 * ENTER_STEP + 0.05)
            || !self.mode_t.settled(now)
            || !self.sel_on.settled(now)
            || self.sel_box.iter().any(|c| !c.settled(now))
            || !self.ring.settled(now)
            || !self.scroll.settled(now)
            || self.hov.values().any(|c| !c.settled(now))
            || self.prs.values().any(|c| !c.settled(now))
    }

    /// Draw one frame. Returns whether it needs another.
    pub fn paint(&mut self, c: &Ctx, text: &mut Text, icons: &mut Icons, now: Instant) -> bool {
        let (w, h) = (c.g.w.ceil() as u32, c.g.h.ceil() as u32);

        // ---- the glass: once, and again only if it would come out different
        let key = BaseKey {
            w,
            h,
            at: c.backdrop.map(|b| (b.at.0 as i32, b.at.1 as i32)).unwrap_or((0, 0)),
            gen: c.glass_gen,
            has_glass: c.backdrop.is_some(),
        };
        if self.base.as_ref().map(|(_, k)| *k) != Some(key) {
            if let Some(mut pm) = Pixmap::new(w, h) {
                paint_glass(&mut pm, c.g, c.backdrop.as_ref());
                self.base = Some((pm, key));
            }
        }
        if self.frame.width() != w || self.frame.height() != h {
            if let Some(pm) = Pixmap::new(w, h) {
                self.frame = pm;
            }
        }
        let Some((base, _)) = self.base.as_ref() else { return false };
        self.frame.data_mut().copy_from_slice(base.data());

        // ---- what has changed since the last frame
        let born = *self.born.get_or_insert(now);
        let mode = Mode::of(c.query, c.all);
        if mode != self.mode {
            self.mode = mode;
            self.mode_t.set(now, if mode.is_list() { 1.0 } else { 0.0 });
            self.list_at = Some(now);
            self.sel_placed = false;
        }
        if c.query != self.last_query {
            self.last_query = c.query.to_string();
            self.list_at = Some(now);
        }
        self.ring.set(now, if c.query.is_empty() { 0.0 } else { 1.0 });
        self.scroll.set(now, c.scroll as f32);

        // Each thing the pointer can be over has an amount, easing toward one
        // while it is under the pointer and back to zero when it is not.
        if let Some(hv) = c.hover {
            self.hov.entry(hv).or_insert_with(|| Chase::at_rest(now, 0.0, feel::SNAP, feel::EPS_UNIT));
        }
        if let Some(pr) = c.pressed {
            self.prs.entry(pr).or_insert_with(|| Chase::at_rest(now, 0.0, feel::SNAP, feel::EPS_UNIT));
        }
        for (k, ch) in self.hov.iter_mut() {
            ch.set(now, if c.hover == Some(*k) { 1.0 } else { 0.0 });
        }
        for (k, ch) in self.prs.iter_mut() {
            ch.set(now, if c.pressed == Some(*k) { 1.0 } else { 0.0 });
        }
        let hov: HashMap<Hit, f32> = self.hov.iter().map(|(k, v)| (*k, v.get(now).clamp(0.0, 1.0))).collect();
        let prs: HashMap<Hit, f32> = self.prs.iter().map(|(k, v)| (*k, v.get(now).clamp(0.0, 1.0))).collect();
        self.hov.retain(|k, v| !v.settled(now) || v.target() > 0.0 || c.hover == Some(*k));
        self.prs.retain(|k, v| !v.settled(now) || v.target() > 0.0 || c.pressed == Some(*k));

        let mt = self.mode_t.get(now).clamp(0.0, 1.0);
        let scroll_f = self.scroll.get(now);

        // ---- the selection, sliding to wherever it now is
        let target = selection_rect(c, mode, scroll_f);
        match target {
            Some(r) => {
                if !self.sel_placed {
                    for (ch, v) in self.sel_box.iter_mut().zip([r.left(), r.top(), r.width(), r.height()]) {
                        ch.jump(now, v);
                    }
                    self.sel_placed = true;
                } else {
                    for (ch, v) in self.sel_box.iter_mut().zip([r.left(), r.top(), r.width(), r.height()]) {
                        ch.set(now, v);
                    }
                }
                self.sel_on.set(now, 1.0);
            }
            None => self.sel_on.set(now, 0.0),
        }
        let sel_a = self.sel_on.get(now).clamp(0.0, 1.0);
        let sel_r = rc(
            self.sel_box[0].get(now),
            self.sel_box[1].get(now),
            self.sel_box[2].get(now),
            self.sel_box[3].get(now),
        );

        let ring = self.ring.get(now).clamp(0.0, 1.0);
        let list_born = self.list_at.unwrap_or(born);

        let mut d = D { pm: &mut self.frame, text, icons };

        // ---- header, field
        let ent_head = feel::ARRIVE.at(staggered(born, now, 0, ENTER_STEP, ENTER_TIME));
        paint_header(&mut d, c, &hov, &prs, ent_head);
        paint_search(&mut d, c, &hov, &prs, ring, feel::ARRIVE.at(staggered(born, now, 1, ENTER_STEP, ENTER_TIME)));

        // ---- the body: home and the list trade places
        if mt < 0.999 {
            let a = 1.0 - mt;
            paint_home(&mut d, c, &hov, &prs, born, now, a, -mt * 20.0, sel_a, sel_r);
        }
        if mt > 0.001 {
            paint_list(&mut d, c, &hov, &prs, list_born, now, mt, (1.0 - mt) * 20.0, sel_a, sel_r, scroll_f, mode);
        }

        self.animating(now)
    }
}

/// What the painters draw with.
struct D<'a> {
    pm: &'a mut Pixmap,
    text: &'a mut Text,
    icons: &'a mut Icons,
}

/// Where the selection is, if there is one to show.
fn selection_rect(c: &Ctx, mode: Mode, scroll_f: f32) -> Option<Rect> {
    match mode {
        Mode::Home => {
            if !c.kbd {
                return None;
            }
            let n = c.pins.len();
            if c.sel < n {
                let cell = c.g.pin(c.sel);
                Some(rc(cell.left() + 4.0, cell.top(), cell.width() - 8.0, cell.height()))
            } else {
                let i = c.sel - n;
                (i < c.recents.len()).then(|| c.g.recent(i))
            }
        }
        Mode::All | Mode::Search => {
            if c.sel >= c.results.len() {
                return None;
            }
            let y = c.g.list_y + (c.sel as f32 - scroll_f) * ROW_H;
            let r0 = c.g.row(0);
            Some(rc(r0.left(), y, r0.width(), r0.height()))
        }
    }
}

/// The glass the menu stands on. The expensive part, and drawn once.
///
/// Aurora glass, like the bar -- but heavier. The menu is a wall of small text
/// over a list of icons and it covers a third of the screen, so what a thin
/// tint lets through is not atmosphere, it is competition.
fn paint_glass(pm: &mut Pixmap, g: &Geom, backdrop: Option<&Backdrop>) {
    pm.fill(Color::TRANSPARENT);
    let body = rc(0.0, 0.0, g.w, g.h);
    let Some(p) = round_rect(body, RADIUS) else { return };
    pane(pm, &p, backdrop, (7, 20, 31), 244, 206);
    fill(pm, &p, &aurora(body, 30, 30));
    // A second, fainter wash from the top left, so the light has a direction.
    fill(pm, &p, &wash(rc(0.0, 0.0, g.w * 0.9, g.h * 0.7), Color::from_rgba8(52, 211, 153, 26), Color::from_rgba8(52, 211, 153, 0)));
    sheen(pm, body, RADIUS, 30);
    edge(pm, &p, 0.0, g.h);
    rim(pm, &p, &aurora(body, 110, 110));
}

/// A diagonal wash from one colour to another across `r`.
fn wash(r: Rect, from: Color, to: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.anti_alias = true;
    if let Some(sh) = LinearGradient::new(
        Point::from_xy(r.left(), r.top()),
        Point::from_xy(r.right(), r.bottom()),
        vec![GradientStop::new(0.0, from), GradientStop::new(1.0, to)],
        SpreadMode::Pad,
        Transform::identity(),
    ) {
        p.shader = sh;
    }
    p
}

// ------------------------------------------------------------------- header

fn paint_header(d: &mut D, c: &Ctx, hov: &HashMap<Hit, f32>, prs: &HashMap<Hit, f32>, ent: f32) {
    let g = c.g;
    let rise = (1.0 - ent) * 8.0;

    // Avatar: an aurora disc with the account's initial.
    let av = g.avatar();
    let av = rc(av.left(), av.top() - rise, av.width(), av.height());
    if let Some(p) = round_rect(av, av.width() / 2.0) {
        // A halo first, so it glows a little.
        for (grow, a) in [(5.0_f32, 14.0_f32), (3.0, 26.0)] {
            if let Some(q) = round_rect(rc(av.left() - grow, av.top() - grow, av.width() + 2.0 * grow, av.height() + 2.0 * grow), av.width() / 2.0 + grow) {
                fill(d.pm, &q, &solid(Color::from_rgba8(52, 211, 153, (a * ent) as u8)));
            }
        }
        fill(d.pm, &p, &gradient(av, MINT, SKY));
        sheen(d.pm, av, av.width() / 2.0, 110);
        rim(d.pm, &p, &solid(Color::from_rgba8(255, 255, 255, 90)));
    }
    let initial: String = c.user.chars().next().unwrap_or('?').to_uppercase().collect();
    let iw = d.text.width(&initial, 20.0, true);
    d.text.draw(
        &mut d.pm.as_mut(),
        &initial,
        av.left() + (av.width() - iw) / 2.0,
        av.top() + 29.5,
        20.0,
        true,
        Color::from_rgba8(6, 32, 44, (240.0 * ent) as u8),
    );

    // Greeting and the date and time under it.
    let tx = PAD + 58.0;
    let hello = format!("{}, {}", c.greeting, c.user);
    d.text.draw(&mut d.pm.as_mut(), &hello, tx, 38.0 - rise, 16.0, true, faded(fg(), ent));
    let sub = format!("{}   \u{b7}   {}", c.date, no_seconds(c.clock));
    d.text.draw(&mut d.pm.as_mut(), &sub, tx, 57.0 - rise, 11.5, false, faded(dim(), ent));

    // The controls, in one capsule.
    let cap = g.capsule();
    let cap = rc(cap.left(), cap.top() - rise, cap.width(), cap.height());
    if let Some(p) = round_rect(cap, cap.height() / 2.0) {
        fill(d.pm, &p, &solid(Color::from_rgba8(255, 255, 255, (18.0 * ent) as u8)));
        rim(d.pm, &p, &solid(Color::from_rgba8(255, 255, 255, (30.0 * ent) as u8)));
    }
    for (i, what) in [Hit::Power, Hit::Restart, Hit::Sleep, Hit::Lock].into_iter().enumerate() {
        let r = g.control(i);
        let h = hov.get(&what).copied().unwrap_or(0.0);
        let p = prs.get(&what).copied().unwrap_or(0.0);
        let (cx, cy) = (r.left() + r.width() / 2.0, r.top() + r.height() / 2.0 - rise);
        let size = r.width() * (1.0 - 0.10 * p);
        let circle = rc(cx - size / 2.0, cy - size / 2.0, size, size);
        if h > 0.004 {
            // Power is the one that ends the session, so it is the one that
            // turns a warning colour; restart, which leaves the machine on, is
            // amber; the two that end nothing just brighten.
            let (cr, cg, cb, ca) = match what {
                Hit::Power => (244, 63, 94, 200.0),
                Hit::Restart => (245, 158, 11, 200.0),
                _ => (255, 255, 255, 40.0),
            };
            if let Some(q) = round_rect(circle, size / 2.0) {
                fill(d.pm, &q, &solid(Color::from_rgba8(cr, cg, cb, (ca * h * ent) as u8)));
            }
        }
        let ink = faded(fg(), ent);
        match what {
            Hit::Power => glyph_power(d.pm, cx, cy, ink),
            Hit::Restart => glyph_restart(d.pm, cx, cy, ink),
            Hit::Sleep => glyph_sleep(d.pm, cx, cy, ink),
            _ => glyph_lock(d.pm, cx, cy, ink, Color::from_rgba8(20, 28, 40, 255)),
        }
    }
}

// ------------------------------------------------------------------- search

fn paint_search(d: &mut D, c: &Ctx, hov: &HashMap<Hit, f32>, prs: &HashMap<Hit, f32>, ring: f32, ent: f32) {
    let g = c.g;
    let s = g.search();
    let rise = (1.0 - ent) * 8.0;
    let s = rc(s.left(), s.top() - rise, s.width(), s.height());
    let hot = hov.get(&Hit::Search).copied().unwrap_or(0.0);

    // The glow under a field that has text in it.
    if ring > 0.004 {
        for (grow, a) in [(5.0_f32, 14.0_f32), (3.0, 26.0), (1.5, 44.0)] {
            if let Some(q) = round_rect(rc(s.left() - grow, s.top() - grow, s.width() + 2.0 * grow, s.height() + 2.0 * grow), s.height() / 2.0 + grow) {
                fill(d.pm, &q, &solid(Color::from_rgba8(56, 189, 248, (a * ring * ent) as u8)));
            }
        }
    }
    if let Some(p) = round_rect(s, s.height() / 2.0) {
        fill(d.pm, &p, &solid(Color::from_rgba8(8, 16, 26, (120.0 * ent) as u8)));
        fill(d.pm, &p, &white((0.07 + 0.04 * hot) * ent));
        rim(d.pm, &p, &solid(Color::from_rgba8(255, 255, 255, ((30.0 + 18.0 * hot) * ent) as u8)));
        if ring > 0.004 {
            // The aurora rim, fading in as the field fills.
            let alpha = (ring * ent).clamp(0.0, 1.0);
            let mut ring_paint = aurora(s, (200.0 * alpha) as u8, (200.0 * alpha) as u8);
            ring_paint.anti_alias = true;
            d.pm.stroke_path(&p, &ring_paint, &Stroke { width: 1.6, ..Default::default() }, Transform::identity(), None);
        }
    }

    glyph_search(d.pm, s.left() + 24.0, s.top() + s.height() / 2.0 - 1.0, faded(dim(), ent));

    let base = s.top() + s.height() / 2.0 + 5.0;
    if c.query.is_empty() {
        d.text.draw(&mut d.pm.as_mut(), "Search apps and files", s.left() + 46.0, base, 13.5, false, faded(dim(), ent));
    } else {
        d.text.draw(&mut d.pm.as_mut(), c.query, s.left() + 46.0, base, 13.5, false, faded(fg(), ent));
        let w = d.text.width(c.query, 13.5, false);
        if let Some(cr) = round_rect(rc(s.left() + 47.0 + w, s.top() + 11.0, 1.8, s.height() - 22.0), 0.9) {
            fill(d.pm, &cr, &solid(c.accent));
        }
        // The clear button.
        let x = g.clear();
        let x = rc(x.left(), x.top() - rise, x.width(), x.height());
        let h = hov.get(&Hit::Clear).copied().unwrap_or(0.0);
        let p = prs.get(&Hit::Clear).copied().unwrap_or(0.0);
        let size = x.width() * (1.0 - 0.1 * p);
        let (cx, cy) = (x.left() + x.width() / 2.0, x.top() + x.height() / 2.0);
        if let Some(q) = round_rect(rc(cx - size / 2.0, cy - size / 2.0, size, size), size / 2.0) {
            fill(d.pm, &q, &white((0.10 + 0.16 * h) * ent));
        }
        glyph_cross(d.pm, cx, cy, faded(fg(), ent));
    }
}

// --------------------------------------------------------------------- home

#[allow(clippy::too_many_arguments)]
fn paint_home(
    d: &mut D,
    c: &Ctx,
    hov: &HashMap<Hit, f32>,
    prs: &HashMap<Hit, f32>,
    born: Instant,
    now: Instant,
    alpha: f32,
    dx: f32,
    sel_a: f32,
    sel_r: Rect,
) {
    let g = c.g;
    let ent = |i: usize| feel::ARRIVE.at(staggered(born, now, 2 + i, ENTER_STEP, ENTER_TIME));

    // The selection first, under everything it highlights.
    if sel_a > 0.004 && c.kbd {
        paint_selection(d, sel_r, sel_a * alpha, dx, 18.0);
    }

    // ---- places
    for (i, (label, _)) in c.places.iter().enumerate().take(g.places_shown(c.places.len())) {
        let e = ent(i) * alpha;
        let r = g.place(i);
        let r = rc(r.left() + dx, r.top() + (1.0 - e) * 8.0, r.width(), r.height());
        let h = hov.get(&Hit::Place(i)).copied().unwrap_or(0.0);
        let p = prs.get(&Hit::Place(i)).copied().unwrap_or(0.0);
        let r = r_scaled(r, 1.0 - 0.04 * p);
        if let Some(path) = round_rect(r, r.height() / 2.0) {
            fill(d.pm, &path, &white((0.07 + 0.07 * h) * e));
            if h > 0.004 {
                fill(d.pm, &path, &aurora(r, (46.0 * h * e) as u8, (46.0 * h * e) as u8));
            }
            rim(d.pm, &path, &solid(Color::from_rgba8(255, 255, 255, ((26.0 + 30.0 * h) * e) as u8)));
        }
        let folder = rc(r.left() + 12.0, r.top() + (r.height() - 13.0) / 2.0, 15.0, 13.0);
        icon(d.pm, folder, Icon::Files, faded(Color::from_rgba8(125, 211, 252, 255), e));
        let name = elide(d.text, label, 11.5, false, r.width() - 42.0);
        d.text.draw(&mut d.pm.as_mut(), &name, r.left() + 33.0, r.top() + r.height() / 2.0 + 4.2, 11.5, false, faded(fg(), e));
    }

    // ---- the Pinned heading, and the way to every app
    let e0 = ent(4) * alpha;
    d.text.draw(&mut d.pm.as_mut(), "Pinned", PAD + dx, g.head_y + 17.0, 12.5, true, faded(fg(), e0));
    {
        let r = g.all_chip();
        let r = rc(r.left() + dx, r.top(), r.width(), r.height());
        let h = hov.get(&Hit::AllApps).copied().unwrap_or(0.0);
        let p = prs.get(&Hit::AllApps).copied().unwrap_or(0.0);
        let r = r_scaled(r, 1.0 - 0.04 * p);
        if let Some(path) = round_rect(r, r.height() / 2.0) {
            fill(d.pm, &path, &white((0.06 + 0.10 * h) * e0));
            rim(d.pm, &path, &solid(Color::from_rgba8(255, 255, 255, ((22.0 + 30.0 * h) * e0) as u8)));
        }
        d.text.draw(&mut d.pm.as_mut(), "All apps", r.left() + 14.0, r.top() + 16.4, 11.5, false, faded(lerp_color(dim(), fg(), h), e0));
        glyph_chevron(d.pm, r.right() - 14.0, r.top() + r.height() / 2.0, faded(lerp_color(dim(), fg(), h), e0), true);
    }

    // ---- the grid
    for (i, pin) in c.pins.iter().enumerate().take(g.pins()) {
        let e = ent(5 + (i / g.cols()) * 2 + i % g.cols()) * alpha;
        paint_pin(d, g, i, pin, hov.get(&Hit::Pin(i)).copied().unwrap_or(0.0), prs.get(&Hit::Pin(i)).copied().unwrap_or(0.0), e, dx);
    }

    // ---- suggested files
    if g.rec_rows > 0 {
        let after_pins = 5 + g.pin_rows * 2 + g.cols;
        let e1 = ent(after_pins) * alpha;
        d.text.draw(&mut d.pm.as_mut(), "Suggested", PAD + dx, g.rec_head_y + 17.0, 12.5, true, faded(fg(), e1));
        if c.recents.is_empty() {
            d.text.draw(&mut d.pm.as_mut(), "Nothing opened recently.", PAD + dx, g.rec_y + 14.0, 11.5, false, faded(dim(), e1));
        }
        for (i, f) in c.recents.iter().enumerate().take(g.recents()) {
            let e = ent(after_pins + 1 + i) * alpha;
            let r = g.recent(i);
            let r = rc(r.left() + dx, r.top() + (1.0 - e) * 8.0, r.width(), r.height());
            let h = hov.get(&Hit::Recent(i)).copied().unwrap_or(0.0);
            let p = prs.get(&Hit::Recent(i)).copied().unwrap_or(0.0);
            let r = r_scaled(r, 1.0 - 0.03 * p);
            if h > 0.004 {
                if let Some(path) = round_rect(r, 14.0) {
                    fill(d.pm, &path, &white(0.10 * h * e));
                    rim(d.pm, &path, &solid(Color::from_rgba8(255, 255, 255, (28.0 * h * e) as u8)));
                }
            }
            let t = rc(r.left() + 8.0, r.top() + (r.height() - 32.0) / 2.0, 32.0, 32.0);
            letter_tile(d.pm, d.text, t, &f.name, 0x22d3ee, 0x3b82f6, e);
            let name = elide(d.text, &f.name, 12.5, false, r.width() - 58.0);
            d.text.draw(&mut d.pm.as_mut(), &name, r.left() + 50.0, r.top() + 21.0, 12.5, false, faded(fg(), e));
            d.text.draw(&mut d.pm.as_mut(), &f.ago, r.left() + 50.0, r.top() + 36.0, 10.5, false, faded(dim(), e));
        }
    }
}

fn r_scaled(r: Rect, s: f32) -> Rect {
    let (w, h) = (r.width() * s, r.height() * s);
    rc(r.left() + (r.width() - w) / 2.0, r.top() + (r.height() - h) / 2.0, w, h)
}

fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    Color::from_rgba(
        lerp(a.red(), b.red(), t),
        lerp(a.green(), b.green(), t),
        lerp(a.blue(), b.blue(), t),
        lerp(a.alpha(), b.alpha(), t),
    )
    .unwrap_or(a)
}

fn paint_selection(d: &mut D, r: Rect, a: f32, dx: f32, radius: f32) {
    let r = rc(r.left() + dx, r.top(), r.width(), r.height());
    if let Some(p) = round_rect(r, radius) {
        fill(d.pm, &p, &aurora(r, (58.0 * a) as u8, (58.0 * a) as u8));
        sheen(d.pm, r, radius, (26.0 * a) as u8);
        let mut paint = aurora(r, (170.0 * a) as u8, (170.0 * a) as u8);
        paint.anti_alias = true;
        d.pm.stroke_path(&p, &paint, &Stroke { width: 1.4, ..Default::default() }, Transform::identity(), None);
    }
}

/// One tile of the pinned grid: a glass plate with the icon on it and the name
/// under it. Under the pointer the plate lifts, swells and glows; pressed, it
/// settles back in.
fn paint_pin(d: &mut D, g: &Geom, i: usize, pin: &Pin, h: f32, p: f32, e: f32, dx: f32) {
    let cell = g.pin(i);
    let plate_r = g.pin_plate(i);
    let rise = (1.0 - e) * 10.0;
    let lift = 3.0 * h;
    let scale = 1.0 + 0.07 * h - 0.09 * p;
    let size = PLATE * scale;
    let cx = plate_r.left() + PLATE / 2.0 + dx;
    let cy = plate_r.top() + PLATE / 2.0 - lift + rise;
    let pr = rc(cx - size / 2.0, cy - size / 2.0, size, size);

    // The glow.
    if h > 0.004 {
        for (grow, a) in [(9.0_f32, 14.0_f32), (6.0, 24.0), (3.0, 40.0)] {
            if let Some(q) = round_rect(rc(pr.left() - grow, pr.top() - grow, pr.width() + 2.0 * grow, pr.height() + 2.0 * grow), 18.0 + grow) {
                fill(d.pm, &q, &solid(Color::from_rgba8(52, 211, 153, (a * h * e) as u8)));
            }
        }
    }
    if let Some(path) = round_rect(pr, 18.0 * scale) {
        fill(d.pm, &path, &plate(pr, ((34.0 + 26.0 * h) * e) as u8, ((14.0 + 14.0 * h) * e) as u8));
        sheen(d.pm, pr, 18.0 * scale, ((26.0 + 20.0 * h) * e) as u8);
        rim(d.pm, &path, &solid(Color::from_rgba8(255, 255, 255, ((34.0 + 40.0 * h) * e) as u8)));
    }

    // The icon on its plate.
    let ir = r_scaled(pr, 0.64);
    let names: Vec<&str> = pin.icons.iter().map(String::as_str).collect();
    if !d.icons.draw_alpha(d.pm, ir, &names, e) {
        match pin.glyph {
            Some(which) => faded_draw(d.pm, ir, e, |pm, ir| {
                if let Some(q) = round_rect(ir, ir.width() * 0.3) {
                    fill(pm, &q, &gradient(ir, pin.from, pin.to));
                }
                icon(pm, ir, which, Color::from_rgba8(255, 255, 255, 240));
            }),
            None => letter_tile(d.pm, d.text, ir, &pin.label, pin.from, pin.to, e),
        }
    }

    // The name.
    let label = elide(d.text, &pin.label, 11.0, false, cell.width() - 10.0);
    let lw = d.text.width(&label, 11.0, false);
    d.text.draw(
        &mut d.pm.as_mut(),
        &label,
        cell.left() + dx + (cell.width() - lw) / 2.0,
        cell.top() + PLATE + 20.0 + rise,
        11.0,
        false,
        faded(lerp_color(Color::from_rgba8(206, 212, 230, 255), fg(), h), e),
    );
}

// --------------------------------------------------------------------- list

#[allow(clippy::too_many_arguments)]
fn paint_list(
    d: &mut D,
    c: &Ctx,
    hov: &HashMap<Hit, f32>,
    prs: &HashMap<Hit, f32>,
    born: Instant,
    now: Instant,
    alpha: f32,
    dx: f32,
    sel_a: f32,
    sel_r: Rect,
    scroll_f: f32,
    mode: Mode,
) {
    let g = c.g;

    // ---- the heading row
    let title = match mode {
        Mode::Search => format!("Results for \u{201c}{}\u{201d}", elide(d.text, c.query.trim(), 12.5, true, g.w - 2.0 * PAD - 140.0)),
        _ => "All apps".to_string(),
    };
    d.text.draw(&mut d.pm.as_mut(), &title, PAD + dx, BODY_Y + 17.0, 12.5, true, faded(fg(), alpha));
    if mode == Mode::All {
        let r = g.back_chip();
        let r = rc(r.left() + dx, r.top(), r.width(), r.height());
        let h = hov.get(&Hit::Back).copied().unwrap_or(0.0);
        let p = prs.get(&Hit::Back).copied().unwrap_or(0.0);
        let r = r_scaled(r, 1.0 - 0.04 * p);
        if let Some(path) = round_rect(r, r.height() / 2.0) {
            fill(d.pm, &path, &white((0.06 + 0.10 * h) * alpha));
            rim(d.pm, &path, &solid(Color::from_rgba8(255, 255, 255, ((22.0 + 30.0 * h) * alpha) as u8)));
        }
        let ink = faded(lerp_color(dim(), fg(), h), alpha);
        glyph_chevron(d.pm, r.left() + 14.0, r.top() + r.height() / 2.0, ink, false);
        d.text.draw(&mut d.pm.as_mut(), "Pinned", r.left() + 27.0, r.top() + 16.4, 11.5, false, ink);
    } else if !c.results.is_empty() {
        let n = format!("{} {}", c.results.len(), if c.results.len() == 1 { "app" } else { "apps" });
        let w = d.text.width(&n, 11.0, false);
        d.text.draw(&mut d.pm.as_mut(), &n, g.w - PAD - w + dx, BODY_Y + 17.0, 11.0, false, faded(dim(), alpha));
    }

    if c.results.is_empty() {
        let msg = "Nothing matches that.";
        let w = d.text.width(msg, 13.5, true);
        d.text.draw(&mut d.pm.as_mut(), msg, (g.w - w) / 2.0 + dx, g.list_y + 70.0, 13.5, true, faded(fg(), alpha));
        let hint = "Try fewer letters, or clear the field.";
        let hw = d.text.width(hint, 11.5, false);
        d.text.draw(&mut d.pm.as_mut(), hint, (g.w - hw) / 2.0 + dx, g.list_y + 92.0, 11.5, false, faded(dim(), alpha));
        return;
    }

    // The selection under the rows.
    if sel_a > 0.004 {
        paint_selection(d, sel_r, sel_a * alpha, dx, 14.0);
    }

    // ---- the rows, positioned by the scroll spring so a scroll glides
    let rows = g.rows() as f32;
    let first = (scroll_f.floor() as isize - 1).max(0) as usize;
    let last = ((scroll_f + rows).ceil() as usize + 1).min(c.results.len());
    let top = g.list_y;
    let bottom = g.list_y + rows * ROW_H;
    for idx in first..last {
        let Some(app) = c.results.get(idx) else { break };
        let slot = idx as f32 - scroll_f;
        let y = top + slot * ROW_H;
        // Rows leaving at either end fade rather than being cut: fully there
        // while they are inside the list, fully gone a little way past its edge.
        let edge_a = (((y - top) / (ROW_H * 0.6)) + 1.0).clamp(0.0, 1.0)
            * (((bottom - (y + ROW_H)) / (ROW_H * 0.6)) + 1.0).clamp(0.0, 1.0);
        let vis = (idx as isize - c.scroll as isize).max(0) as usize;
        let e = feel::ARRIVE.at(staggered(born, now, vis.min(12), ENTER_STEP, ENTER_TIME)) * alpha * edge_a;
        if e <= 0.004 {
            continue;
        }
        let shown = idx as isize - c.scroll as isize;
        let hit_idx = if shown >= 0 { Some(shown as usize) } else { None };
        let h = hit_idx.and_then(|i| hov.get(&Hit::Row(i)).copied()).unwrap_or(0.0);
        let p = hit_idx.and_then(|i| prs.get(&Hit::Row(i)).copied()).unwrap_or(0.0);
        let r0 = g.row(0);
        let r = rc(r0.left() + dx, y + (1.0 - e.min(1.0)) * 6.0, r0.width(), r0.height());
        let r = r_scaled(r, 1.0 - 0.02 * p);
        if h > 0.004 {
            if let Some(path) = round_rect(r, 14.0) {
                fill(d.pm, &path, &white(0.09 * h * e));
            }
        }
        let tile = rc(r.left() + 12.0, r.top() + (r.height() - 30.0) / 2.0, 30.0, 30.0);
        if let Some(path) = round_rect(tile, 9.0) {
            fill(d.pm, &path, &white(0.10 * e));
        }
        let inner = r_scaled(tile, 0.76);
        if !d.icons.draw_alpha(d.pm, inner, &[&app.icon, &app.key], e) {
            letter_tile(d.pm, d.text, inner, &app.name, 0x6366f1, 0x8b5cf6, e);
        }
        let label = elide(d.text, &app.name, 13.5, false, r.width() - 70.0);
        d.text.draw(&mut d.pm.as_mut(), &label, r.left() + 54.0, r.top() + r.height() / 2.0 + 4.6, 13.5, false, faded(fg(), e));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZES: [(i32, i32); 6] = [(800, 600), (1024, 768), (1280, 720), (1280, 800), (1920, 1080), (3840, 2160)];

    /// A click in the middle of each control reaches that control.
    ///
    /// They are placed by one step from one edge, which is the sort of
    /// arithmetic that quietly stops working when somebody adds a fifth. Swept
    /// over sizes, because the row is anchored to the right edge and the menu's
    /// width follows the screen.
    #[test]
    fn each_control_is_reachable() {
        for (sw, sh) in SIZES {
            let g = Geom::for_screen(sw, sh);
            for (want, r) in [
                (Hit::Lock, g.control(3)),
                (Hit::Sleep, g.control(2)),
                (Hit::Restart, g.control(1)),
                (Hit::Power, g.control(0)),
            ] {
                let x = ((r.left() + r.right()) / 2.0) as f64;
                let y = ((r.top() + r.bottom()) / 2.0) as f64;
                assert_eq!(hit(&g, x, y, Mode::Home, 8, 8, 3, 4), Some(want), "{sw}x{sh} at {x},{y}");
            }
        }
    }

    #[test]
    fn the_controls_have_daylight_between_them() {
        let g = Geom::for_screen(1280, 800);
        let y = ((g.control(0).top() + g.control(0).bottom()) / 2.0) as f64;
        for (a, b) in [(g.control(3), g.control(2)), (g.control(2), g.control(1)), (g.control(1), g.control(0))] {
            let mid = ((a.right() + b.left()) / 2.0) as f64;
            assert_eq!(hit(&g, mid, y, Mode::Home, 8, 8, 3, 4), None, "gap at {mid}");
        }
    }

    /// Nothing is drawn outside the panel, and no two regions of the same mode
    /// answer for the same point.
    #[test]
    fn the_layout_fits_and_does_not_overlap() {
        for (sw, sh) in SIZES {
            let g = Geom::for_screen(sw, sh);
            let inside = |r: Rect| r.left() >= 0.0 && r.top() >= 0.0 && r.right() <= g.w && r.bottom() <= g.h;
            for i in 0..g.pins() {
                assert!(inside(g.pin(i)), "{sw}x{sh}: pin {i} {:?}", g.pin(i));
            }
            for i in 0..g.recents() {
                assert!(inside(g.recent(i)), "{sw}x{sh}: recent {i} {:?}", g.recent(i));
            }
            for i in 0..g.rows() {
                assert!(g.row(i).bottom() <= g.h, "{sw}x{sh}: row {i}");
            }
            assert!(g.rows() >= 1 && g.pins() >= 3, "{sw}x{sh}: nothing to show");
            // The last pin ends above the suggested files' heading.
            if g.rec_rows > 0 {
                let last = g.pin(g.pins() - 1);
                assert!(last.bottom() <= g.rec_head_y + 1.0, "{sw}x{sh}: pins run into the heading");
            }
        }
    }

    #[test]
    fn every_tile_answers_to_its_own_centre() {
        for (sw, sh) in SIZES {
            let g = Geom::for_screen(sw, sh);
            for i in 0..g.pins() {
                let r = g.pin(i);
                let (x, y) = (((r.left() + r.right()) / 2.0) as f64, ((r.top() + r.bottom()) / 2.0) as f64);
                assert_eq!(hit(&g, x, y, Mode::Home, 0, g.pins(), 0, g.recents()), Some(Hit::Pin(i)), "{sw}x{sh}");
            }
            for i in 0..g.recents() {
                let r = g.recent(i);
                let (x, y) = (((r.left() + r.right()) / 2.0) as f64, ((r.top() + r.bottom()) / 2.0) as f64);
                assert_eq!(hit(&g, x, y, Mode::Home, 0, g.pins(), 0, g.recents()), Some(Hit::Recent(i)), "{sw}x{sh}");
            }
            for i in 0..g.rows() {
                let r = g.row(i);
                let (x, y) = (((r.left() + r.right()) / 2.0) as f64, ((r.top() + r.bottom()) / 2.0) as f64);
                assert_eq!(hit(&g, x, y, Mode::All, g.rows(), 0, 0, 0), Some(Hit::Row(i)), "{sw}x{sh}");
            }
        }
    }

    /// What is not drawn is not clickable, and the home controls are not
    /// answered while a list is up (or the reverse).
    #[test]
    fn hidden_things_are_not_clickable() {
        let g = Geom::for_screen(1280, 800);
        let r = g.pin(0);
        let (x, y) = (((r.left() + r.right()) / 2.0) as f64, ((r.top() + r.bottom()) / 2.0) as f64);
        assert_ne!(hit(&g, x, y, Mode::Search, 3, 8, 3, 4), Some(Hit::Pin(0)), "a pin answered under a list");
        let r = g.row(0);
        let (x, y) = (((r.left() + r.right()) / 2.0) as f64, ((r.top() + r.bottom()) / 2.0) as f64);
        assert_ne!(hit(&g, x, y, Mode::Home, 8, 8, 3, 4), Some(Hit::Row(0)), "a row answered on home");
        // A place that is not shown cannot be hit.
        let small = Geom::for_screen(800, 600);
        assert_eq!(small.places_shown(3), if small.places_y.is_some() { 3 } else { 0 });
    }

    /// The arrows walk the grid the way the eye sees it, and never leave it.
    #[test]
    fn the_arrows_walk_the_grid_and_stay_in_it() {
        // 6 tiles in two rows of three, then 4 files in two columns.
        let step = |sel, dx, dy| home_step(sel, dx, dy, 6, 3, 4, 2);
        assert_eq!(step(0, 1, 0), 1);
        assert_eq!(step(2, 1, 0), 2, "right at the end of a row stays");
        assert_eq!(step(3, -1, 0), 3, "left at the start of a row stays");
        assert_eq!(step(0, 0, 1), 3);
        assert_eq!(step(0, 0, -1), 0);
        // Off the bottom of the tiles onto the file beneath, and back up.
        assert_eq!(step(3, 0, 1), 6);
        assert_eq!(step(5, 0, 1), 7);
        assert_eq!(step(6, 0, -1), 3);
        assert_eq!(step(7, 0, -1), 5);
        // Within the files.
        assert_eq!(step(6, 1, 0), 7);
        assert_eq!(step(6, 0, 1), 8);
        assert_eq!(step(9, 0, 1), 9);
        // Every move from every place lands somewhere that exists.
        for pins in 0..=7 {
            for recents in 0..=5 {
                for sel in 0..=(pins + recents + 2) {
                    for (dx, dy) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                        let n = home_step(sel, dx, dy, pins, 3, recents, 2);
                        assert!(
                            pins + recents == 0 || n < pins + recents,
                            "pins {pins} recents {recents} sel {sel} {dx},{dy} -> {n}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn typing_makes_a_list_and_clearing_makes_home() {
        assert_eq!(Mode::of("", false), Mode::Home);
        assert_eq!(Mode::of("   ", false), Mode::Home);
        assert_eq!(Mode::of("", true), Mode::All);
        assert_eq!(Mode::of("fi", false), Mode::Search);
        assert_eq!(Mode::of("fi", true), Mode::Search);
    }

    #[test]
    fn the_clock_loses_its_seconds_and_keeps_its_meaning() {
        assert_eq!(no_seconds("2:07:48 AM"), "2:07 AM");
        assert_eq!(no_seconds("12:00:01 PM"), "12:00 PM");
        assert_eq!(no_seconds("23:59:59"), "23:59");
        assert_eq!(no_seconds("nonsense"), "nonsense");
    }

    #[test]
    fn a_panel_that_is_too_short_drops_the_places_row_rather_than_the_pins() {
        let tall = Geom::for_screen(1280, 800);
        let short = Geom::for_screen(1024, 600);
        assert!(tall.places_y.is_some());
        assert!(short.places_y.is_none() || short.pins() >= 3);
        assert!(short.pins() >= 3);
    }
}
