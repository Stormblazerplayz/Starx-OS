//! The notification centre — what you missed, and a switch to stop being told.
//!
//! [`crate::toast`] draws notifications while they are on screen; this draws
//! them after they have gone. Before it, a notification you were not looking at
//! was a notification you never got: the card appeared for five seconds in the
//! corner and then there was no record of it anywhere on the machine.
//!
//! Do Not Disturb lives here rather than in Settings because the two belong
//! together. Turning it on suppresses the cards and nothing else — everything
//! still arrives and still lands in this list, which is what makes it a switch
//! you can safely leave on.
//!
//! One `Geom` measures and one pass draws, the rule every panel here follows:
//! a row has to be clickable exactly where it was painted.

use tiny_skia::{Color, Pixmap, Rect};

use crate::notify::Toast;
use crate::render::{fill, round_rect, solid};
use crate::text::Text;
use crate::toast::{clip_to, wrap};

/// Panel width. The same as a notification card, so a notification looks like
/// the same object in both places.
pub const W: f32 = 340.0;

const PAD: f32 = 14.0;
const GAP: f32 = 8.0;
const RADIUS: f32 = 16.0;
const ROW_RADIUS: f32 = 10.0;

const HEAD_H: f32 = 46.0;
const TITLE_PX: f32 = 14.0;
const SUMMARY_PX: f32 = 12.5;
const META_PX: f32 = 10.0;
const BODY_PX: f32 = 11.5;
const BODY_LEAD: f32 = 15.0;
const ROW_BASE: f32 = 38.0;
/// Body lines per row. One fewer than a live card: the centre is a list to scan
/// rather than a thing to read, and the row you want is opened by clicking it.
const ROW_LINES: usize = 2;

/// Where a row's text starts and ends, measured from the row rather than from
/// the panel.
///
/// A row is inset by half the padding and its text is inset again past the
/// accent dot, so measuring the summary against the panel's width overruns by
/// twenty-six pixels — which is a summary drawn straight through the
/// application name to its right, and it looked exactly like that.
const ROW_INSET_L: f32 = 20.0;
const ROW_INSET_R: f32 = 12.0;
const ROW_TEXT_W: f32 = W - PAD - ROW_INSET_L - ROW_INSET_R;
/// Clear air between the summary and the name and age on the same line.
///
/// Sixteen, not ten. At ten the two do not overlap -- the arithmetic was right
/// and a test says so -- but an elided summary ends in an ellipsis, and three
/// dots ten pixels from the next word read as one word running into another.
/// The measurement was correct and the picture still looked wrong.
const META_GAP: f32 = 16.0;

/// The tallest the panel gets, as a share of the screen.
const MAX_SHARE: f32 = 0.74;

/// The most rows held at all. Older than this and it is not a notification any
/// more, it is a log — and a log is a thing with a file, not a panel.
pub const KEEP: usize = 40;

/// What the cursor is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Close,
    /// The Do Not Disturb switch.
    Quiet,
    /// Clear the whole list.
    Clear,
    /// One notification, by the id it was posted with.
    Item(u32),
}

/// One row, measured.
struct Row {
    rect: Rect,
    id: u32,
    summary: String,
    meta: String,
    body: Vec<String>,
}

/// The panel: its size, and the rows on it.
pub struct Geom {
    pub w: u32,
    pub h: u32,
    /// How many of the list were left off the bottom.
    hidden: usize,
    rows: Vec<Row>,
}

fn close_rect() -> Rect {
    Rect::from_xywh(W - 32.0, 13.0, 20.0, 20.0).unwrap()
}

fn quiet_rect() -> Rect {
    Rect::from_xywh(PAD, HEAD_H, 116.0, 26.0).unwrap()
}

fn clear_rect() -> Rect {
    Rect::from_xywh(PAD + 124.0, HEAD_H, 74.0, 26.0).unwrap()
}

/// Where the list starts, under the header and the two switches.
fn list_top() -> f32 {
    HEAD_H + 26.0 + GAP + 6.0
}

impl Geom {
    /// What is under this point, in surface coordinates.
    pub fn hit(&self, x: f64, y: f64) -> Option<Hit> {
        let (x, y) = (x as f32, y as f32);
        let inside = |r: &Rect| x >= r.left() && x <= r.right() && y >= r.top() && y <= r.bottom();
        if inside(&close_rect()) {
            return Some(Hit::Close);
        }
        if inside(&quiet_rect()) {
            return Some(Hit::Quiet);
        }
        if inside(&clear_rect()) {
            return Some(Hit::Clear);
        }
        self.rows.iter().find(|r| inside(&r.rect)).map(|r| Hit::Item(r.id))
    }
}

/// Measure the panel for a list and a screen.
///
/// Newest first: the centre is opened to find out what just happened, and the
/// thing that just happened is the last one to arrive. That is the opposite
/// order to the live stack, where the newest card appears *below* the ones
/// already being read so it does not shove them out from under your eyes.
pub fn layout(text: &Text, history: &[Toast], now: std::time::SystemTime, screen_h: i32) -> Geom {
    let room = (screen_h as f32 * MAX_SHARE).max(list_top() + 60.0);
    let mut rows: Vec<Row> = Vec::new();
    let mut y = list_top();
    let mut hidden = 0usize;

    for t in history.iter().rev() {
        let meta = meta_line(&t.app, t.at, now);
        let meta_w =
            if meta.is_empty() { 0.0 } else { text.width(&meta, META_PX, false) + META_GAP };
        let summary = clip_to(text, &t.summary, SUMMARY_PX, true, ROW_TEXT_W - meta_w);
        let mut body = wrap(text, &t.body, BODY_PX, ROW_TEXT_W);
        body.truncate(ROW_LINES);

        let h = ROW_BASE + body.len() as f32 * BODY_LEAD;
        if y + h + PAD > room {
            // Everything past here is counted rather than drawn, and the count
            // is shown. A list that silently stopped would look like a list
            // that had ended.
            hidden = history.len() - rows.len();
            break;
        }
        let Some(rect) = Rect::from_xywh(PAD * 0.5, y, W - PAD, h) else { break };
        rows.push(Row { rect, id: t.id, summary, meta, body });
        y += h + GAP;
    }

    let h = if rows.is_empty() { list_top() + 54.0 } else { y - GAP + PAD };
    let h = if hidden > 0 { h + 20.0 } else { h };
    Geom { w: W.ceil() as u32, h: h.ceil() as u32, hidden, rows }
}

/// Paint it.
pub fn draw(
    pm: &mut Pixmap,
    text: &mut Text,
    g: &Geom,
    quiet: bool,
    accent: Color,
    hover: Option<Hit>,
    backdrop: Option<crate::glass::Backdrop>,
) {
    pm.fill(Color::TRANSPARENT);
    let fg = Color::from_rgba8(236, 240, 250, 255);
    let dim = Color::from_rgba8(150, 158, 182, 255);

    if let Some(p) = round_rect(Rect::from_xywh(0.0, 0.0, g.w as f32, g.h as f32).unwrap(), RADIUS)
    {
        crate::render::pane(pm, &p, backdrop.as_ref(), (20, 21, 31), 242, 214);
        crate::render::edge(pm, &p, 0.0, g.h as f32);
    }

    text.draw(&mut pm.as_mut(), "Notifications", PAD, 29.0, TITLE_PX, true, fg);
    let cr = close_rect();
    let cw = text.width("\u{00d7}", 15.0, false);
    text.draw(
        &mut pm.as_mut(),
        "\u{00d7}",
        cr.left() + (cr.width() - cw) / 2.0,
        cr.top() + 15.0,
        15.0,
        false,
        if hover == Some(Hit::Close) { fg } else { dim },
    );

    // The two switches. Quiet is lit when it is on, because a switch that looks
    // the same either way is one you have to try to find out about.
    pill(pm, text, quiet_rect(), "Do Not Disturb", quiet, hover == Some(Hit::Quiet), accent, fg, dim);
    pill(pm, text, clear_rect(), "Clear", false, hover == Some(Hit::Clear), accent, fg, dim);

    if g.rows.is_empty() {
        text.draw(
            &mut pm.as_mut(),
            "Nothing has been missed.",
            PAD,
            list_top() + 24.0,
            BODY_PX,
            false,
            dim,
        );
        return;
    }

    for row in &g.rows {
        let r = row.rect;
        if hover == Some(Hit::Item(row.id)) {
            if let Some(p) = round_rect(r, ROW_RADIUS) {
                fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 22)));
            }
        } else if let Some(p) = round_rect(r, ROW_RADIUS) {
            fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 12)));
        }
        // The accent mark, so a row reads as a notification rather than as a
        // list entry. Same colour and same idea as the live card's stripe.
        if let Some(dot) = Rect::from_xywh(r.left() + 9.0, r.top() + 15.0, 3.0, 3.0)
            .and_then(|d| round_rect(d, 1.5))
        {
            fill(pm, &dot, &solid(accent));
        }

        let x = r.left() + ROW_INSET_L;
        let base = r.top() + 20.0;
        text.draw(&mut pm.as_mut(), &row.summary, x, base, SUMMARY_PX, true, fg);
        if !row.meta.is_empty() {
            let mw = text.width(&row.meta, META_PX, false);
            text.draw(
                &mut pm.as_mut(),
                &row.meta,
                r.right() - ROW_INSET_R - mw,
                base,
                META_PX,
                false,
                Color::from_rgba8(255, 255, 255, 110),
            );
        }
        for (i, line) in row.body.iter().enumerate() {
            text.draw(
                &mut pm.as_mut(),
                line,
                x,
                base + (i as f32 + 1.0) * BODY_LEAD,
                BODY_PX,
                false,
                Color::from_rgba8(255, 255, 255, 175),
            );
        }
    }

    if g.hidden > 0 {
        let more = format!("{} older", g.hidden);
        text.draw(
            &mut pm.as_mut(),
            &more,
            PAD,
            g.h as f32 - 10.0,
            META_PX,
            false,
            dim,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn pill(
    pm: &mut Pixmap,
    text: &mut Text,
    r: Rect,
    label: &str,
    on: bool,
    hovered: bool,
    accent: Color,
    fg: Color,
    dim: Color,
) {
    if let Some(p) = round_rect(r, 8.0) {
        let bg = if on {
            let mut c = accent;
            c.set_alpha(0.32);
            c
        } else if hovered {
            Color::from_rgba8(255, 255, 255, 26)
        } else {
            Color::from_rgba8(255, 255, 255, 14)
        };
        fill(pm, &p, &solid(bg));
    }
    let tw = text.width(label, 11.5, on);
    text.draw(
        &mut pm.as_mut(),
        label,
        r.left() + (r.width() - tw) / 2.0,
        r.top() + 17.0,
        11.5,
        on,
        if on { fg } else { dim },
    );
}

/// "Firefox · 4 min ago", or just the age when the application did not say who
/// it was.
fn meta_line(app: &str, at: std::time::SystemTime, now: std::time::SystemTime) -> String {
    let age = ago(at, now);
    let app = app.trim();
    if app.is_empty() {
        age
    } else {
        format!("{app} \u{00b7} {age}")
    }
}

/// How long ago, in the coarsest unit that still says something.
///
/// Coarse on purpose: the exact second a notification arrived is never the
/// question, and "just now" for anything under a minute is what a person would
/// say. A clock time is shown once it is a day old, because "26 hours ago" is
/// arithmetic the reader should not have to do.
fn ago(at: std::time::SystemTime, now: std::time::SystemTime) -> String {
    let Ok(d) = now.duration_since(at) else {
        // The clock went backwards -- NTP stepping it is the ordinary cause.
        // Saying "just now" is closer to true than a negative age.
        return "just now".into();
    };
    let s = d.as_secs();
    match s {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=86_399 => format!("{} h ago", s / 3600),
        _ => format!("{} d ago", s / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn toast(id: u32, summary: &str, body: &str, age: u64) -> Toast {
        Toast {
            summary: summary.into(),
            body: body.into(),
            app: "Test".into(),
            id,
            expires: std::time::Instant::now(),
            at: SystemTime::now() - Duration::from_secs(age),
        }
    }

    #[test]
    fn an_age_is_said_in_the_coarsest_unit_that_still_says_something() {
        let now = SystemTime::now();
        assert_eq!(ago(now, now), "just now");
        assert_eq!(ago(now - Duration::from_secs(59), now), "just now");
        assert_eq!(ago(now - Duration::from_secs(60), now), "1 min ago");
        assert_eq!(ago(now - Duration::from_secs(7200), now), "2 h ago");
        assert_eq!(ago(now - Duration::from_secs(200_000), now), "2 d ago");
    }

    /// A clock stepped backwards must not produce an age at all.
    #[test]
    fn a_clock_that_went_backwards_says_just_now() {
        let now = SystemTime::now();
        assert_eq!(ago(now + Duration::from_secs(600), now), "just now");
    }

    /// Newest first, because the centre is opened to find out what just
    /// happened.
    #[test]
    fn the_newest_notification_is_at_the_top() {
        let Some(text) = Text::new() else { return };
        let list = vec![
            toast(1, "Oldest", "", 600),
            toast(2, "Middle", "", 300),
            toast(3, "Newest", "", 10),
        ];
        let g = layout(&text, &list, SystemTime::now(), 800);
        assert_eq!(g.rows.len(), 3);
        assert_eq!(g.rows[0].id, 3);
        assert_eq!(g.rows[2].id, 1);
    }

    /// A summary never runs into the name and age to its right.
    ///
    /// Measured, because the two are drawn from opposite ends of the row and
    /// nothing about the drawing makes them notice each other. They did
    /// collide: the summary was fitted against the panel's width rather than
    /// the row's, which is twenty-six pixels too generous, and a long one was
    /// drawn straight through the application name.
    ///
    /// This measures at the weight the summary is *drawn* at, which is what
    /// `clip_to` now fits against as well. On a machine with no bold face
    /// installed the two weights measure the same and this asserts less than it
    /// looks like it does -- the image has one, and that is where it counts.
    #[test]
    fn a_summary_never_runs_into_the_age_beside_it() {
        let Some(text) = Text::new() else { return };
        // A long name as well as a long summary: with a short one there is
        // slack enough to hide the fault this exists to catch.
        let mut t =
            toast(1, "Download complete — ubuntu-24.04.1-desktop-amd64.iso", "", 600);
        t.app = "starx-browser".into();
        let list = vec![t];
        let g = layout(&text, &list, SystemTime::now(), 800);
        let row = &g.rows[0];
        let left = row.rect.left() + ROW_INSET_L;
        let ends = left + text.width(&row.summary, SUMMARY_PX, true);
        let meta_starts =
            row.rect.right() - ROW_INSET_R - text.width(&row.meta, META_PX, false);
        assert!(
            ends <= meta_starts,
            "summary ends at {ends:.1} and the age starts at {meta_starts:.1}"
        );
    }

    /// Every row can be clicked exactly where it was drawn, and the switches
    /// are not underneath any of them.
    #[test]
    fn a_row_is_clickable_where_it_was_drawn() {
        let Some(text) = Text::new() else { return };
        let list: Vec<Toast> =
            (1..=4).map(|i| toast(i, "Something happened", "with detail", 60)).collect();
        let g = layout(&text, &list, SystemTime::now(), 800);
        for row in &g.rows {
            let mid = (
                (row.rect.left() + row.rect.right()) as f64 / 2.0,
                (row.rect.top() + row.rect.bottom()) as f64 / 2.0,
            );
            assert_eq!(g.hit(mid.0, mid.1), Some(Hit::Item(row.id)));
        }
        let q = quiet_rect();
        assert_eq!(g.hit(q.left() as f64 + 2.0, q.top() as f64 + 2.0), Some(Hit::Quiet));
        let c = clear_rect();
        assert_eq!(g.hit(c.left() as f64 + 2.0, c.top() as f64 + 2.0), Some(Hit::Clear));
    }

    /// A long list is cut to fit the screen and says how much it cut.
    ///
    /// The count is the part worth asserting: a panel that stopped drawing at
    /// the bottom of the screen and said nothing would look like a panel that
    /// had shown you everything.
    #[test]
    fn a_list_too_long_for_the_screen_says_how_many_are_left() {
        let Some(text) = Text::new() else { return };
        let list: Vec<Toast> =
            (1..=KEEP as u32).map(|i| toast(i, "Something happened", "", 60)).collect();
        let g = layout(&text, &list, SystemTime::now(), 800);
        assert!(g.rows.len() < list.len(), "all forty fitted on an 800px screen");
        assert!(g.hidden > 0, "rows were dropped without saying so");
        assert_eq!(g.hidden, list.len() - g.rows.len());
        assert!((g.h as f32) <= 800.0 * MAX_SHARE + 21.0, "taller than the screen allows");
    }

    /// An empty centre is still a panel, not a zero-height surface.
    #[test]
    fn an_empty_centre_still_has_a_size() {
        let Some(text) = Text::new() else { return };
        let g = layout(&text, &[], SystemTime::now(), 800);
        assert!(g.w > 0 && g.h > 60);
        assert_eq!(g.hit(20.0, list_top() as f64 + 20.0), None);
    }
}
