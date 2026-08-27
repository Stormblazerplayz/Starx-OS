//! The start menu.
//!
//! Four regions, laid out the way the reference asks for them: an account
//! column on the left with the search and the full application list, and three
//! stacked cards on the right — places and the clock, pinned applications, and
//! the files most recently touched.
//!
//! Everything shown is read from the machine. The account name comes from the
//! environment, the places are filtered to the directories that actually exist,
//! and the suggested files are the most recently modified files in the usual
//! folders with their real ages. A menu that lists a Documents folder you do
//! not have, or invents a recent file, is worse than one that shows fewer
//! things.

use tiny_skia::{Color, Pixmap, Rect};

use crate::apps::App;
use crate::render::{fill, gradient, icon, round_rect, solid, Icon, LAUNCHERS};
use crate::sys::Recent;
use crate::text::Text;

pub const W: f32 = 900.0;
pub const H: f32 = 600.0;

const PAD: f32 = 16.0;
const LEFT_W: f32 = 292.0;
const GAP: f32 = 14.0;

const ROW_H: f32 = 34.0;
const LIST_TOP: f32 = 246.0;

fn fg() -> Color {
    Color::from_rgba8(236, 240, 250, 255)
}
fn dim() -> Color {
    Color::from_rgba8(138, 146, 170, 255)
}
fn card() -> Color {
    Color::from_rgba8(255, 255, 255, 12)
}

/// How many application rows fit down the left column.
pub fn rows() -> usize {
    ((H - LIST_TOP - PAD) / ROW_H) as usize
}

// ------------------------------------------------------------------ geometry

fn search_rect() -> Rect {
    Rect::from_xywh(PAD + 12.0, 172.0, LEFT_W - 24.0 - PAD, 34.0).unwrap()
}

fn row_rect(i: usize) -> Rect {
    Rect::from_xywh(PAD + 6.0, LIST_TOP + i as f32 * ROW_H, LEFT_W - 12.0 - PAD, ROW_H - 3.0)
        .unwrap()
}

fn right_x() -> f32 {
    LEFT_W + GAP
}
fn right_w() -> f32 {
    W - right_x() - PAD
}

fn top_card() -> Rect {
    Rect::from_xywh(right_x(), PAD, right_w(), 112.0).unwrap()
}

fn place_rect(i: usize) -> Rect {
    Rect::from_xywh(right_x() + 14.0 + i as f32 * 86.0, PAD + 14.0, 78.0, 84.0).unwrap()
}

fn power_rect() -> Rect {
    Rect::from_xywh(W - PAD - 34.0, PAD + 74.0, 24.0, 24.0).unwrap()
}

fn pinned_card() -> Rect {
    Rect::from_xywh(right_x(), 142.0, right_w(), 196.0).unwrap()
}

fn pin_rect(i: usize) -> Rect {
    let (col, row) = (i % 6, i / 6);
    Rect::from_xywh(
        right_x() + 14.0 + col as f32 * 92.0,
        180.0 + row as f32 * 80.0,
        84.0,
        74.0,
    )
    .unwrap()
}

fn recent_card() -> Rect {
    Rect::from_xywh(right_x(), 350.0, right_w(), H - 350.0 - PAD).unwrap()
}

fn recent_rect(i: usize) -> Rect {
    let (col, row) = (i % 2, i / 2);
    Rect::from_xywh(
        right_x() + 14.0 + col as f32 * 268.0,
        388.0 + row as f32 * 52.0,
        256.0,
        46.0,
    )
    .unwrap()
}

/// The pinned grid: the bar's launchers first, then whatever else is installed.
pub fn pinned(apps: &[App]) -> Vec<(String, Option<Icon>, u32, u32, Vec<String>)> {
    let mut out: Vec<(String, Option<Icon>, u32, u32, Vec<String>)> = LAUNCHERS
        .iter()
        .map(|l| {
            (
                l.label.to_string(),
                Some(l.icon),
                l.from,
                l.to,
                l.execs.iter().map(|e| e.to_string()).collect(),
            )
        })
        .collect();

    // Fill the rest of the grid from what is installed, skipping Starx's own
    // entry — it is already reachable from the list on the left.
    for a in apps.iter().filter(|a| a.key != "settings") {
        if out.len() >= 12 {
            break;
        }
        if out.iter().any(|(n, ..)| n.eq_ignore_ascii_case(&a.name)) {
            continue;
        }
        out.push((a.name.clone(), None, 0x64748b, 0x475569, a.argv.clone()));
    }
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

pub fn hit(x: f64, y: f64, rows_shown: usize, pins: usize, places: usize, recents: usize) -> Option<Hit> {
    let (x, y) = (x as f32, y as f32);
    let inside = |r: Rect| x >= r.left() && x <= r.right() && y >= r.top() && y <= r.bottom();

    if inside(power_rect()) {
        return Some(Hit::Power);
    }
    for i in 0..places {
        if inside(place_rect(i)) {
            return Some(Hit::Place(i));
        }
    }
    for i in 0..pins {
        if inside(pin_rect(i)) {
            return Some(Hit::Pin(i));
        }
    }
    for i in 0..recents {
        if inside(recent_rect(i)) {
            return Some(Hit::Recent(i));
        }
    }
    for i in 0..rows_shown {
        if inside(row_rect(i)) {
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
    user: &str,
    query: &str,
    results: &[&App],
    scroll: usize,
    sel: usize,
    pins: &[(String, Option<Icon>, u32, u32, Vec<String>)],
    places: &[(String, String)],
    recents: &[Recent],
    clock: &str,
    date: &str,
    accent: Color,
    hover: Option<Hit>,
) {
    pm.fill(Color::TRANSPARENT);

    if let Some(p) = round_rect(Rect::from_xywh(0.0, 0.0, W, H).unwrap(), 18.0) {
        fill(pm, &p, &solid(Color::from_rgba8(20, 21, 31, 245)));
    }

    // ---------------------------------------------------------- account
    let av = Rect::from_xywh(LEFT_W / 2.0 - 36.0, 26.0, 72.0, 72.0).unwrap();
    if let Some(p) = round_rect(av, 36.0) {
        fill(pm, &p, &gradient(av, 0x8b5cf6, 0x22d3ee));
    }
    let initial: String = user.chars().next().unwrap_or('?').to_uppercase().collect();
    let iw = text.width(&initial, 30.0, true);
    text.draw(
        &mut pm.as_mut(),
        &initial,
        av.left() + (av.width() - iw) / 2.0,
        av.top() + 48.0,
        30.0,
        true,
        Color::from_rgba8(255, 255, 255, 240),
    );

    let nw = text.width(user, 19.0, true);
    text.draw(&mut pm.as_mut(), user, LEFT_W / 2.0 - nw / 2.0, 128.0, 19.0, true, fg());

    // ---------------------------------------------------------- search
    let s = search_rect();
    if let Some(p) = round_rect(s, 10.0) {
        fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 16)));
    }
    // A magnifier, drawn rather than typed: the font has no guaranteed glyph.
    let lens = Rect::from_xywh(s.left() + 11.0, s.top() + 11.0, 11.0, 11.0).unwrap();
    if let Some(p) = round_rect(lens, 5.5) {
        pm.stroke_path(
            &p,
            &solid(dim()),
            &tiny_skia::Stroke { width: 1.4, ..Default::default() },
            tiny_skia::Transform::identity(),
            None,
        );
    }
    if let Some(p) = Rect::from_xywh(s.left() + 21.0, s.top() + 21.0, 5.0, 1.4)
        .and_then(|r| round_rect(r, 0.7))
    {
        fill(pm, &p, &solid(dim()));
    }

    let (shown, colour) = if query.is_empty() {
        ("Search".to_string(), dim())
    } else {
        (query.to_string(), fg())
    };
    text.draw(&mut pm.as_mut(), &shown, s.left() + 34.0, s.top() + 23.0, 13.0, false, colour);
    if !query.is_empty() {
        let w = text.width(query, 13.0, false);
        if let Some(c) = Rect::from_xywh(s.left() + 35.0 + w, s.top() + 8.0, 1.6, 18.0)
            .and_then(|r| round_rect(r, 0.8))
        {
            fill(pm, &c, &solid(accent));
        }
    }

    // ---------------------------------------------------------- app list
    let heading = if query.is_empty() { "System" } else { "Results" };
    text.draw(&mut pm.as_mut(), heading, PAD + 12.0, LIST_TOP - 14.0, 11.5, false, dim());

    for i in 0..rows() {
        let Some(app) = results.get(scroll + i) else { break };
        let r = row_rect(i);
        let selected = scroll + i == sel;
        if selected || hover == Some(Hit::Row(i)) {
            if let Some(p) = round_rect(r, 9.0) {
                let a = if selected { 26 } else { 14 };
                fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, a)));
            }
        }
        let tile = Rect::from_xywh(r.left() + 7.0, r.top() + 5.0, 21.0, 21.0).unwrap();
        letter_tile(pm, text, tile, &app.name, 0x6366f1, 0x8b5cf6);
        let label = elide(text, &app.name, 13.0, false, r.width() - 44.0);
        text.draw(&mut pm.as_mut(), &label, r.left() + 36.0, r.top() + 20.0, 13.0, false, fg());
    }

    // ---------------------------------------------------------- places + clock
    if let Some(p) = round_rect(top_card(), 14.0) {
        fill(pm, &p, &solid(card()));
    }
    for (i, (label, _)) in places.iter().enumerate().take(3) {
        let r = place_rect(i);
        if hover == Some(Hit::Place(i)) {
            if let Some(p) = round_rect(r, 10.0) {
                fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 16)));
            }
        }
        let t = Rect::from_xywh(r.left() + 21.0, r.top() + 12.0, 36.0, 32.0).unwrap();
        if let Some(p) = round_rect(t, 7.0) {
            fill(pm, &p, &gradient(t, 0x60a5fa, 0x6366f1));
        }
        icon(pm, t, Icon::Files, Color::from_rgba8(255, 255, 255, 235));
        let lw = text.width(label, 11.5, false);
        text.draw(
            &mut pm.as_mut(),
            label,
            r.left() + (r.width() - lw) / 2.0,
            r.top() + 66.0,
            11.5,
            false,
            fg(),
        );
    }

    let cw = text.width(clock, 30.0, true);
    text.draw(&mut pm.as_mut(), clock, W - PAD - 14.0 - cw, PAD + 42.0, 30.0, true, fg());
    let dw = text.width(date, 11.5, false);
    text.draw(&mut pm.as_mut(), date, W - PAD - 14.0 - dw, PAD + 62.0, 11.5, false, dim());

    // Power. The only control here that leaves the session, so it is the only
    // one drawn in a warning colour.
    let pw = power_rect();
    if hover == Some(Hit::Power) {
        if let Some(p) = round_rect(pw, 7.0) {
            fill(pm, &p, &solid(Color::from_rgba8(244, 63, 94, 190)));
        }
    }
    if let Some(p) = round_rect(
        Rect::from_xywh(pw.left() + 6.0, pw.top() + 5.0, 12.0, 12.0).unwrap(),
        6.0,
    ) {
        pm.stroke_path(
            &p,
            &solid(fg()),
            &tiny_skia::Stroke { width: 1.6, ..Default::default() },
            tiny_skia::Transform::identity(),
            None,
        );
    }
    if let Some(p) = Rect::from_xywh(pw.left() + 11.2, pw.top() + 3.0, 1.6, 8.0)
        .and_then(|r| round_rect(r, 0.8))
    {
        fill(pm, &p, &solid(Color::from_rgba8(20, 21, 31, 255)));
        fill(pm, &p, &solid(fg()));
    }

    // ---------------------------------------------------------- pinned
    if let Some(p) = round_rect(pinned_card(), 14.0) {
        fill(pm, &p, &solid(card()));
    }
    text.draw(&mut pm.as_mut(), "Pinned", right_x() + 14.0, 168.0, 13.0, true, fg());

    for (i, (label, ic, from, to, _)) in pins.iter().enumerate().take(12) {
        let r = pin_rect(i);
        if hover == Some(Hit::Pin(i)) {
            if let Some(p) = round_rect(r, 10.0) {
                fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 16)));
            }
        }
        let t = Rect::from_xywh(r.left() + 25.0, r.top() + 8.0, 34.0, 34.0).unwrap();
        match ic {
            Some(which) => {
                if let Some(p) = round_rect(t, 9.0) {
                    fill(pm, &p, &gradient(t, *from, *to));
                }
                icon(pm, t, *which, Color::from_rgba8(255, 255, 255, 240));
            }
            None => letter_tile(pm, text, t, label, *from, *to),
        }
        let label = elide(text, label, 11.0, false, r.width() - 6.0);
        let lw = text.width(&label, 11.0, false);
        text.draw(
            &mut pm.as_mut(),
            &label,
            r.left() + (r.width() - lw) / 2.0,
            r.top() + 60.0,
            11.0,
            false,
            fg(),
        );
    }

    // ---------------------------------------------------------- recent files
    if let Some(p) = round_rect(recent_card(), 14.0) {
        fill(pm, &p, &solid(card()));
    }
    text.draw(&mut pm.as_mut(), "Suggested Files", right_x() + 14.0, 376.0, 13.0, true, fg());

    if recents.is_empty() {
        text.draw(
            &mut pm.as_mut(),
            "Nothing opened recently.",
            right_x() + 14.0,
            402.0,
            11.5,
            false,
            dim(),
        );
    }
    for (i, f) in recents.iter().enumerate().take(6) {
        let r = recent_rect(i);
        if hover == Some(Hit::Recent(i)) {
            if let Some(p) = round_rect(r, 9.0) {
                fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 16)));
            }
        }
        let t = Rect::from_xywh(r.left() + 8.0, r.top() + 9.0, 28.0, 28.0).unwrap();
        letter_tile(pm, text, t, &f.name, 0x22d3ee, 0x3b82f6);
        let name = elide(text, &f.name, 12.5, false, r.width() - 50.0);
        text.draw(&mut pm.as_mut(), &name, r.left() + 44.0, r.top() + 20.0, 12.5, false, fg());
        text.draw(&mut pm.as_mut(), &f.ago, r.left() + 44.0, r.top() + 35.0, 10.5, false, dim());
    }
}
