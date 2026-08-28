//! The start menu.
//!
//! Four regions: an account column on the left with the search and the full
//! application list, and three cards on the right — places with the clock, a
//! pinned grid, and the files most recently touched.
//!
//! Everything shown is read from the machine. The account name comes from the
//! environment, the places are filtered to directories that actually exist, and
//! the suggested files are the most recently modified files in the usual
//! folders with their real ages. A menu that lists a Documents folder you do
//! not have, or invents a recent file, is worse than one that shows less.
//!
//! The size is a fraction of the display rather than a fixed rectangle. At a
//! fixed 900x600 this covered seventy per cent of a 1280x800 screen, which is
//! not a menu, it is a mode. One `Geom` drives both painting and hit testing —
//! the same rule the bar follows — so a tile can never be drawn somewhere the
//! click handler is not looking.

use tiny_skia::{Color, Pixmap, Rect};

use crate::apps::App;
use crate::render::{fill, gradient, icon, round_rect, solid, Icon, LAUNCHERS};
use crate::sys::Recent;
use crate::text::Text;

/// Marks the built-in menu entry; see settings::MENU_ENTRY for the twin.
const PAD: f32 = 14.0;
const GAP: f32 = 12.0;
const ROW_H: f32 = 33.0;
const PIN_W: f32 = 78.0;
const PIN_H: f32 = 72.0;
const REC_H: f32 = 46.0;

fn fg() -> Color {
    Color::from_rgba8(236, 240, 250, 255)
}
fn dim() -> Color {
    Color::from_rgba8(138, 146, 170, 255)
}
fn card() -> Color {
    Color::from_rgba8(255, 255, 255, 12)
}

/// Where everything is, for one display size.
#[derive(Clone, Copy)]
pub struct Geom {
    pub w: f32,
    pub h: f32,
    left_w: f32,
    list_top: f32,
    /// Columns in the pinned grid — as many as the width honestly fits.
    pins_per_row: usize,
    pinned_top: f32,
    pinned_h: f32,
    recent_top: f32,
    rec_cols: usize,
}

impl Geom {
    /// Size the menu for a display.
    ///
    /// Proportional, then clamped at both ends: a fraction alone would be
    /// unusable on a small screen and absurd on a large one. The text does not
    /// scale — shrinking it is how a menu becomes unreadable — so a smaller
    /// panel shows fewer rows rather than smaller ones.
    pub fn for_screen(screen_w: i32, screen_h: i32) -> Self {
        let w = (screen_w as f32 * 0.52).clamp(540.0, 820.0);
        let h = (screen_h as f32 * 0.62).clamp(400.0, 600.0);

        let left_w = (w * 0.36).clamp(210.0, 270.0);
        let right_w = w - left_w - GAP - PAD;

        let pins_per_row = (((right_w - 24.0) / PIN_W) as usize).clamp(3, 6);
        let rec_cols = if right_w >= 420.0 { 2 } else { 1 };

        let top_h = 100.0;
        let pinned_top = PAD + top_h + GAP;
        // Two rows of pins if there is room for them, otherwise one.
        let pin_rows = if h >= 470.0 { 2 } else { 1 };
        let pinned_h = 30.0 + pin_rows as f32 * PIN_H;
        let recent_top = pinned_top + pinned_h + GAP;

        Self {
            w,
            h,
            left_w,
            list_top: 218.0,
            pins_per_row,
            pinned_top,
            pinned_h,
            recent_top,
            rec_cols,
        }
    }

    /// How many application rows fit down the left column.
    pub fn rows(&self) -> usize {
        (((self.h - self.list_top - PAD) / ROW_H) as usize).max(1)
    }

    /// How many pinned tiles are drawn at all.
    pub fn pins(&self) -> usize {
        let rows = ((self.pinned_h - 30.0) / PIN_H).round() as usize;
        self.pins_per_row * rows.max(1)
    }

    /// How many recent files are drawn.
    pub fn recents(&self) -> usize {
        let rows = (((self.h - PAD - self.recent_top - 34.0) / REC_H) as usize).max(1);
        (rows * self.rec_cols).min(6)
    }

    fn right_x(&self) -> f32 {
        self.left_w + GAP
    }
    fn right_w(&self) -> f32 {
        self.w - self.right_x() - PAD
    }

    fn search(&self) -> Rect {
        Rect::from_xywh(PAD + 8.0, 156.0, self.left_w - 16.0 - PAD, 32.0).unwrap()
    }

    fn row(&self, i: usize) -> Rect {
        Rect::from_xywh(
            PAD + 4.0,
            self.list_top + i as f32 * ROW_H,
            self.left_w - 8.0 - PAD,
            ROW_H - 3.0,
        )
        .unwrap()
    }

    fn top_card(&self) -> Rect {
        Rect::from_xywh(self.right_x(), PAD, self.right_w(), 100.0).unwrap()
    }

    fn place(&self, i: usize) -> Rect {
        Rect::from_xywh(self.right_x() + 12.0 + i as f32 * 76.0, PAD + 12.0, 70.0, 76.0).unwrap()
    }

    fn power(&self) -> Rect {
        Rect::from_xywh(self.w - PAD - 30.0, PAD + 66.0, 22.0, 22.0).unwrap()
    }

    fn pinned_card(&self) -> Rect {
        Rect::from_xywh(self.right_x(), self.pinned_top, self.right_w(), self.pinned_h).unwrap()
    }

    fn pin(&self, i: usize) -> Rect {
        let (col, row) = (i % self.pins_per_row, i / self.pins_per_row);
        Rect::from_xywh(
            self.right_x() + 12.0 + col as f32 * PIN_W,
            self.pinned_top + 28.0 + row as f32 * PIN_H,
            PIN_W - 4.0,
            PIN_H - 6.0,
        )
        .unwrap()
    }

    fn recent_card(&self) -> Rect {
        Rect::from_xywh(
            self.right_x(),
            self.recent_top,
            self.right_w(),
            (self.h - PAD - self.recent_top).max(60.0),
        )
        .unwrap()
    }

    fn recent(&self, i: usize) -> Rect {
        let (col, row) = (i % self.rec_cols, i / self.rec_cols);
        let cw = (self.right_w() - 24.0) / self.rec_cols as f32;
        Rect::from_xywh(
            self.right_x() + 12.0 + col as f32 * cw,
            self.recent_top + 32.0 + row as f32 * REC_H,
            cw - 6.0,
            REC_H - 4.0,
        )
        .unwrap()
    }
}

/// One tile in the pinned grid.
pub struct Pin {
    pub label: String,
    /// The drawn glyph, for the five the bar defines. None for anything
    /// discovered, which falls back to a letter.
    pub glyph: Option<Icon>,
    pub from: u32,
    pub to: u32,
    pub argv: Vec<String>,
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
            argv: l.execs.iter().map(|e| e.to_string()).collect(),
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
            // What the .desktop file said, then the name itself: some packages
            // name the icon after the binary and omit the key.
            icons: vec![a.icon.clone(), a.key.clone()],
        });
    }
    out.truncate(limit);
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// A row in the left-hand application list, as an index into the results.
    Row(usize),
    Pin(usize),
    Place(usize),
    Recent(usize),
    Power,
}

pub fn hit(
    g: &Geom,
    x: f64,
    y: f64,
    rows_shown: usize,
    pins: usize,
    places: usize,
    recents: usize,
) -> Option<Hit> {
    let (x, y) = (x as f32, y as f32);
    let inside = |r: Rect| x >= r.left() && x <= r.right() && y >= r.top() && y <= r.bottom();

    if inside(g.power()) {
        return Some(Hit::Power);
    }
    for i in 0..places.min(3) {
        if inside(g.place(i)) {
            return Some(Hit::Place(i));
        }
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
    for i in 0..rows_shown {
        if inside(g.row(i)) {
            return Some(Hit::Row(i));
        }
    }
    None
}

// ------------------------------------------------------------------- drawing

/// A rounded tile with a letter in it, for anything with no drawn icon.
fn letter_tile(pm: &mut Pixmap, text: &mut Text, r: Rect, label: &str, from: u32, to: u32) {
    if let Some(p) = round_rect(r, r.width() * 0.28) {
        fill(pm, &p, &gradient(r, from, to));
    }
    let ch: String = label.chars().next().unwrap_or('?').to_uppercase().collect();
    let size = r.width() * 0.5;
    let w = text.width(&ch, size, true);
    text.draw(
        &mut pm.as_mut(),
        &ch,
        r.left() + (r.width() - w) / 2.0,
        r.top() + r.height() * 0.72,
        size,
        true,
        Color::from_rgba8(255, 255, 255, 235),
    );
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

#[allow(clippy::too_many_arguments)]
pub fn draw(
    pm: &mut Pixmap,
    text: &mut Text,
    g: &Geom,
    user: &str,
    query: &str,
    results: &[&App],
    scroll: usize,
    sel: usize,
    pins: &[Pin],
    places: &[(String, String)],
    recents: &[Recent],
    clock: &str,
    date: &str,
    accent: Color,
    hover: Option<Hit>,
    icons: &mut crate::icons::Icons,
) {
    pm.fill(Color::TRANSPARENT);

    if let Some(p) = round_rect(Rect::from_xywh(0.0, 0.0, g.w, g.h).unwrap(), 18.0) {
        fill(pm, &p, &solid(Color::from_rgba8(20, 21, 31, 245)));
    }

    // ---------------------------------------------------------- account
    let av = Rect::from_xywh(g.left_w / 2.0 - 30.0, 24.0, 60.0, 60.0).unwrap();
    if let Some(p) = round_rect(av, 30.0) {
        fill(pm, &p, &gradient(av, 0x8b5cf6, 0x22d3ee));
    }
    let initial: String = user.chars().next().unwrap_or('?').to_uppercase().collect();
    let iw = text.width(&initial, 26.0, true);
    text.draw(
        &mut pm.as_mut(),
        &initial,
        av.left() + (av.width() - iw) / 2.0,
        av.top() + 41.0,
        26.0,
        true,
        Color::from_rgba8(255, 255, 255, 240),
    );

    let nw = text.width(user, 17.0, true);
    text.draw(&mut pm.as_mut(), user, g.left_w / 2.0 - nw / 2.0, 110.0, 17.0, true, fg());

    // ---------------------------------------------------------- search
    let s = g.search();
    if let Some(p) = round_rect(s, 9.0) {
        fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 16)));
    }
    let lens = Rect::from_xywh(s.left() + 10.0, s.top() + 10.0, 10.0, 10.0).unwrap();
    if let Some(p) = round_rect(lens, 5.0) {
        pm.stroke_path(
            &p,
            &solid(dim()),
            &tiny_skia::Stroke { width: 1.3, ..Default::default() },
            tiny_skia::Transform::identity(),
            None,
        );
    }
    if let Some(p) = Rect::from_xywh(s.left() + 19.0, s.top() + 19.0, 4.5, 1.3)
        .and_then(|r| round_rect(r, 0.65))
    {
        fill(pm, &p, &solid(dim()));
    }

    let (shown, colour) = if query.is_empty() {
        ("Search".to_string(), dim())
    } else {
        (query.to_string(), fg())
    };
    text.draw(&mut pm.as_mut(), &shown, s.left() + 30.0, s.top() + 21.0, 12.5, false, colour);
    if !query.is_empty() {
        let w = text.width(query, 12.5, false);
        if let Some(c) = Rect::from_xywh(s.left() + 31.0 + w, s.top() + 7.0, 1.6, 17.0)
            .and_then(|r| round_rect(r, 0.8))
        {
            fill(pm, &c, &solid(accent));
        }
    }

    // ---------------------------------------------------------- app list
    let heading = if query.is_empty() { "System" } else { "Results" };
    text.draw(&mut pm.as_mut(), heading, PAD + 8.0, g.list_top - 12.0, 11.0, false, dim());

    for i in 0..g.rows() {
        let Some(app) = results.get(scroll + i) else { break };
        let r = g.row(i);
        let selected = scroll + i == sel;
        if selected || hover == Some(Hit::Row(i)) {
            if let Some(p) = round_rect(r, 8.0) {
                let a = if selected { 26 } else { 14 };
                fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, a)));
            }
        }
        let tile = Rect::from_xywh(r.left() + 6.0, r.top() + 5.0, 20.0, 20.0).unwrap();
        if !icons.draw(pm, tile, &[&app.icon, &app.key]) {
            letter_tile(pm, text, tile, &app.name, 0x6366f1, 0x8b5cf6);
        }
        let label = elide(text, &app.name, 12.5, false, r.width() - 40.0);
        text.draw(&mut pm.as_mut(), &label, r.left() + 33.0, r.top() + 19.0, 12.5, false, fg());
    }

    // ---------------------------------------------------------- places + clock
    if let Some(p) = round_rect(g.top_card(), 13.0) {
        fill(pm, &p, &solid(card()));
    }
    for (i, (label, _)) in places.iter().enumerate().take(3) {
        let r = g.place(i);
        if hover == Some(Hit::Place(i)) {
            if let Some(p) = round_rect(r, 9.0) {
                fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 16)));
            }
        }
        let t = Rect::from_xywh(r.left() + 19.0, r.top() + 10.0, 32.0, 28.0).unwrap();
        if let Some(p) = round_rect(t, 6.0) {
            fill(pm, &p, &gradient(t, 0x60a5fa, 0x6366f1));
        }
        icon(pm, t, Icon::Files, Color::from_rgba8(255, 255, 255, 235));
        let lw = text.width(label, 11.0, false);
        text.draw(
            &mut pm.as_mut(),
            label,
            r.left() + (r.width() - lw) / 2.0,
            r.top() + 58.0,
            11.0,
            false,
            fg(),
        );
    }

    let cw = text.width(clock, 26.0, true);
    text.draw(&mut pm.as_mut(), clock, g.w - PAD - 12.0 - cw, PAD + 36.0, 26.0, true, fg());
    let dw = text.width(date, 11.0, false);
    text.draw(&mut pm.as_mut(), date, g.w - PAD - 12.0 - dw, PAD + 54.0, 11.0, false, dim());

    // Power. The only control here that ends the session, so the only one that
    // turns a warning colour under the pointer.
    let pw = g.power();
    if hover == Some(Hit::Power) {
        if let Some(p) = round_rect(pw, 6.0) {
            fill(pm, &p, &solid(Color::from_rgba8(244, 63, 94, 190)));
        }
    }
    if let Some(p) = round_rect(
        Rect::from_xywh(pw.left() + 5.0, pw.top() + 5.0, 12.0, 12.0).unwrap(),
        6.0,
    ) {
        pm.stroke_path(
            &p,
            &solid(fg()),
            &tiny_skia::Stroke { width: 1.5, ..Default::default() },
            tiny_skia::Transform::identity(),
            None,
        );
    }
    if let Some(p) = Rect::from_xywh(pw.left() + 10.3, pw.top() + 3.0, 1.5, 7.0)
        .and_then(|r| round_rect(r, 0.75))
    {
        fill(pm, &p, &solid(fg()));
    }

    // ---------------------------------------------------------- pinned
    if let Some(p) = round_rect(g.pinned_card(), 13.0) {
        fill(pm, &p, &solid(card()));
    }
    text.draw(
        &mut pm.as_mut(),
        "Pinned",
        g.right_x() + 12.0,
        g.pinned_top + 20.0,
        12.5,
        true,
        fg(),
    );

    for (i, pin) in pins.iter().enumerate() {
        let r = g.pin(i);
        if hover == Some(Hit::Pin(i)) {
            if let Some(p) = round_rect(r, 9.0) {
                fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 16)));
            }
        }
        let t = Rect::from_xywh(r.left() + (r.width() - 30.0) / 2.0, r.top() + 7.0, 30.0, 30.0)
            .unwrap();
        let names: Vec<&str> = pin.icons.iter().map(String::as_str).collect();
        if !icons.draw(pm, t, &names) {
            match pin.glyph {
                Some(which) => {
                    if let Some(p) = round_rect(t, 8.0) {
                        fill(pm, &p, &gradient(t, pin.from, pin.to));
                    }
                    icon(pm, t, which, Color::from_rgba8(255, 255, 255, 240));
                }
                None => letter_tile(pm, text, t, &pin.label, pin.from, pin.to),
            }
        }
        let label = elide(text, &pin.label, 10.5, false, r.width() - 4.0);
        let lw = text.width(&label, 10.5, false);
        text.draw(
            &mut pm.as_mut(),
            &label,
            r.left() + (r.width() - lw) / 2.0,
            r.top() + 54.0,
            10.5,
            false,
            fg(),
        );
    }

    // ---------------------------------------------------------- recent files
    if let Some(p) = round_rect(g.recent_card(), 13.0) {
        fill(pm, &p, &solid(card()));
    }
    text.draw(
        &mut pm.as_mut(),
        "Suggested Files",
        g.right_x() + 12.0,
        g.recent_top + 22.0,
        12.5,
        true,
        fg(),
    );

    if recents.is_empty() {
        text.draw(
            &mut pm.as_mut(),
            "Nothing opened recently.",
            g.right_x() + 12.0,
            g.recent_top + 46.0,
            11.0,
            false,
            dim(),
        );
    }
    for (i, f) in recents.iter().enumerate() {
        let r = g.recent(i);
        if hover == Some(Hit::Recent(i)) {
            if let Some(p) = round_rect(r, 8.0) {
                fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 16)));
            }
        }
        let t = Rect::from_xywh(r.left() + 7.0, r.top() + 8.0, 26.0, 26.0).unwrap();
        letter_tile(pm, text, t, &f.name, 0x22d3ee, 0x3b82f6);
        let name = elide(text, &f.name, 12.0, false, r.width() - 46.0);
        text.draw(&mut pm.as_mut(), &name, r.left() + 40.0, r.top() + 19.0, 12.0, false, fg());
        text.draw(&mut pm.as_mut(), &f.ago, r.left() + 40.0, r.top() + 33.0, 10.0, false, dim());
    }
}
