//! The month behind the clock.
//!
//! Clicking the clock used to open Settings at Date & time, which answers a
//! question nobody was asking: a person who clicks a clock wants to know what
//! day the 23rd is, not to set the time zone. This is what every other desktop
//! puts there, and the way back to Settings is a button in its corner.
//!
//! The arithmetic is here rather than in `sys.rs` because it is arithmetic:
//! `localtime_r` says what today is, and everything after that -- which day the
//! first of a month falls on, how long February is, what the month before this
//! one was -- is a pure function that can be checked against dates whose answers
//! are already known.
//!
//! One `Geom` measures and one pass draws, the rule every panel here follows.

use tiny_skia::{Color, Pixmap, Rect};

use crate::render::{fill, round_rect, solid};
use crate::text::Text;

/// Panel width: seven columns and the padding either side.
pub const W: f32 = 7.0 * CELL + 2.0 * PAD;
pub const H: f32 = HEAD_H + DOW_H + ROWS as f32 * CELL + FOOT_H;

const PAD: f32 = 14.0;
const RADIUS: f32 = 16.0;
const CELL: f32 = 36.0;
const HEAD_H: f32 = 46.0;
const DOW_H: f32 = 22.0;
/// Six, always. A month needs six rows only when it starts late and runs long,
/// but a panel that changes height as you page through the year moves the
/// button under your pointer between one click and the next.
const ROWS: usize = 6;
const FOOT_H: f32 = 46.0;

pub const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September",
    "October", "November", "December",
];
/// Two letters, not three: at 36px columns "Wed" is wider than the number under
/// it and the row stops lining up with the grid it heads.
const DOW: [&str; 7] = ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"];

// ------------------------------------------------------------------- dates

/// Days since 1970-01-01 for a civil date, proleptic Gregorian.
///
/// Howard Hinnant's algorithm. Chosen over Zeller because it is exact for every
/// year rather than for years after 1752, and because the same function gives
/// both the weekday and the ordering of two dates.
fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y } as i64;
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = ((m as i64) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// 0 is Sunday. 1970-01-01 was a Thursday, which is where the 4 comes from.
pub fn weekday(y: i32, m: u32, d: u32) -> u32 {
    (days_from_civil(y, m, d) + 4).rem_euclid(7) as u32
}

pub fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub fn days_in(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(y) => 29,
        2 => 28,
        // Out of range rather than panicking: this is drawn every frame the
        // panel is up, and a bad month should cost an empty grid.
        _ => 0,
    }
}

/// The month being looked at. Not necessarily this one — the arrows page.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct View {
    pub year: i32,
    /// 1..=12.
    pub month: u32,
}

impl View {
    /// The month `by` months away, carrying the year with it.
    pub fn shift(self, by: i32) -> Self {
        // Counted in months since year zero so that December to January is the
        // same arithmetic as March to April, rather than a special case that
        // has to be right in both directions.
        let n = self.year as i64 * 12 + (self.month as i64 - 1) + by as i64;
        Self { year: n.div_euclid(12) as i32, month: n.rem_euclid(12) as u32 + 1 }
    }

    pub fn title(self) -> String {
        let name = MONTHS.get((self.month.clamp(1, 12) - 1) as usize).copied().unwrap_or("");
        format!("{name} {}", self.year)
    }
}

/// Today, from the same clock the bar reads.
pub fn today() -> (i32, u32, u32) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs, &mut tm) };
    (tm.tm_year + 1900, tm.tm_mon.clamp(0, 11) as u32 + 1, tm.tm_mday.clamp(1, 31) as u32)
}

/// A cell of the grid: the date it stands for, and whether that date is in the
/// month being looked at.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cell {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    /// False for the days either side that fill out the first and last weeks.
    /// They are drawn, faintly: a grid that begins with four blanks reads as a
    /// grid that failed to load.
    pub inside: bool,
}

/// Forty-two cells, six weeks of seven, starting on the Sunday on or before the
/// first of the month.
pub fn cells(view: View) -> Vec<Cell> {
    let mut out = Vec::with_capacity(ROWS * 7);
    let lead = weekday(view.year, view.month, 1) as i32;
    let prev = view.shift(-1);
    let prev_len = days_in(prev.year, prev.month) as i32;
    let len = days_in(view.year, view.month) as i32;
    for i in 0..(ROWS * 7) as i32 {
        let n = i - lead + 1;
        out.push(if n < 1 {
            Cell {
                year: prev.year,
                month: prev.month,
                day: (prev_len + n).max(1) as u32,
                inside: false,
            }
        } else if n > len {
            let next = view.shift(1);
            Cell { year: next.year, month: next.month, day: (n - len) as u32, inside: false }
        } else {
            Cell { year: view.year, month: view.month, day: n as u32, inside: true }
        });
    }
    out
}

// ---------------------------------------------------------------- geometry

/// What the pointer is over.
///
/// There is deliberately nothing for a day. Starx has no calendar store, so a
/// clickable date would be a control that does nothing — and a control that
/// does nothing is worse than a date you can only read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hit {
    Prev,
    Next,
    /// Back to the month that has today in it.
    Today,
    /// Settings, at the page where the clock is set.
    Settings,
}

fn arrow(right: bool) -> Rect {
    let w = 28.0;
    let x = if right { W - PAD - w } else { W - PAD - w * 2.0 - 4.0 };
    Rect::from_xywh(x, (HEAD_H - w) * 0.5, w, w).expect("arrow")
}

fn cell_rect(i: usize) -> Rect {
    let (col, row) = (i % 7, i / 7);
    Rect::from_xywh(
        PAD + col as f32 * CELL,
        HEAD_H + DOW_H + row as f32 * CELL,
        CELL,
        CELL,
    )
    .expect("cell")
}

fn foot_top() -> f32 {
    H - FOOT_H
}

fn today_rect() -> Rect {
    Rect::from_xywh(PAD, foot_top() + 8.0, 62.0, 28.0).expect("today")
}

fn settings_rect() -> Rect {
    let w = 78.0;
    Rect::from_xywh(W - PAD - w, foot_top() + 8.0, w, 28.0).expect("settings")
}

/// What sits at this point, if anything.
pub fn hit(x: f64, y: f64) -> Option<Hit> {
    let inside = |r: Rect| {
        x as f32 >= r.left() && x as f32 <= r.right() && y as f32 >= r.top() && y as f32 <= r.bottom()
    };
    if inside(arrow(false)) {
        return Some(Hit::Prev);
    }
    if inside(arrow(true)) {
        return Some(Hit::Next);
    }
    if inside(today_rect()) {
        return Some(Hit::Today);
    }
    if inside(settings_rect()) {
        return Some(Hit::Settings);
    }
    None
}

// ----------------------------------------------------------------- drawing

pub fn draw(
    pm: &mut Pixmap,
    text: &mut Text,
    view: View,
    now: (i32, u32, u32),
    accent: Color,
    hover: Option<Hit>,
    backdrop: Option<crate::glass::Backdrop>,
) {
    pm.fill(Color::TRANSPARENT);
    let fg = Color::from_rgba8(236, 240, 250, 255);
    let dim = Color::from_rgba8(150, 158, 182, 255);
    let faint = Color::from_rgba8(150, 158, 182, 110);

    if let Some(p) = round_rect(Rect::from_xywh(0.0, 0.0, W, H).expect("panel"), RADIUS) {
        crate::render::pane(pm, &p, backdrop.as_ref(), (20, 21, 31), 242, 214);
        crate::render::edge(pm, &p, 0.0, H);
    }

    // Month and year, and the two arrows.
    text.draw(&mut pm.as_mut(), &view.title(), PAD, 29.0, 14.0, true, fg);
    for (right, glyph, which) in
        [(false, "\u{2039}", Hit::Prev), (true, "\u{203a}", Hit::Next)]
    {
        let r = arrow(right);
        if hover == Some(which) {
            if let Some(p) = round_rect(r, 8.0) {
                fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 22)));
            }
        }
        let w = text.width(glyph, 17.0, false);
        text.draw(
            &mut pm.as_mut(),
            glyph,
            r.left() + (r.width() - w) * 0.5,
            r.top() + 20.0,
            17.0,
            false,
            if hover == Some(which) { fg } else { dim },
        );
    }

    // The weekday heads, over the columns they head.
    for (i, d) in DOW.iter().enumerate() {
        let r = cell_rect(i);
        let w = text.width(d, 10.5, false);
        text.draw(
            &mut pm.as_mut(),
            d,
            r.left() + (CELL - w) * 0.5,
            HEAD_H + 15.0,
            10.5,
            false,
            faint,
        );
    }

    // The days.
    for (i, c) in cells(view).into_iter().enumerate() {
        let r = cell_rect(i);
        let n = c.day.to_string();
        let is_today = (c.year, c.month, c.day) == now;
        if is_today {
            // A filled disc, not a ring: at 36px a ring around a two-digit
            // number is three concentric shapes and reads as noise.
            let d = 27.0;
            if let Some(p) = Rect::from_xywh(
                r.left() + (CELL - d) * 0.5,
                r.top() + (CELL - d) * 0.5,
                d,
                d,
            )
            .and_then(|q| round_rect(q, d * 0.5))
            {
                fill(pm, &p, &solid(accent));
            }
        }
        let ink = if is_today {
            Color::from_rgba8(12, 14, 22, 255)
        } else if c.inside {
            fg
        } else {
            faint
        };
        let w = text.width(&n, 12.5, is_today);
        text.draw(
            &mut pm.as_mut(),
            &n,
            r.left() + (CELL - w) * 0.5,
            r.top() + 23.0,
            12.5,
            is_today,
            ink,
        );
    }

    // A rule above the footer, so the two buttons read as a strip rather than
    // as two days that lost their grid.
    if let Some(p) =
        Rect::from_xywh(PAD, foot_top() - 1.0, W - 2.0 * PAD, 1.0).and_then(|r| round_rect(r, 0.5))
    {
        fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 20)));
    }

    for (r, label, which) in [
        (today_rect(), "Today", Hit::Today),
        (settings_rect(), "Settings", Hit::Settings),
    ] {
        let lit = hover == Some(which);
        if let Some(p) = round_rect(r, 9.0) {
            fill(
                pm,
                &p,
                &solid(Color::from_rgba8(255, 255, 255, if lit { 34 } else { 16 })),
            );
        }
        let w = text.width(label, 11.5, false);
        text.draw(
            &mut pm.as_mut(),
            label,
            r.left() + (r.width() - w) * 0.5,
            r.top() + 18.5,
            11.5,
            false,
            if lit { fg } else { dim },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Dates whose weekday is not in dispute.
    #[test]
    fn known_days_land_on_their_known_weekdays() {
        // The Unix epoch, a Thursday.
        assert_eq!(weekday(1970, 1, 1), 4);
        // 2000-01-01, a Saturday — the century leap year, which is the case a
        // "divisible by four" rule gets wrong.
        assert_eq!(weekday(2000, 1, 1), 6);
        // 1900-03-01, a Thursday. 1900 was *not* a leap year, so a rule
        // without the 400 exception puts this one day out.
        assert_eq!(weekday(1900, 3, 1), 4);
        // Today, as this was written.
        assert_eq!(weekday(2026, 9, 10), 4);
    }

    #[test]
    fn february_knows_its_own_length() {
        assert_eq!(days_in(2024, 2), 29);
        assert_eq!(days_in(2025, 2), 28);
        assert_eq!(days_in(2000, 2), 29);
        assert_eq!(days_in(1900, 2), 28);
        assert_eq!(days_in(2026, 9), 30);
        assert_eq!(days_in(2026, 12), 31);
    }

    /// Paging over a year boundary is the same arithmetic in both directions.
    #[test]
    fn paging_carries_the_year() {
        let dec = View { year: 2026, month: 12 };
        assert_eq!(dec.shift(1), View { year: 2027, month: 1 });
        let jan = View { year: 2026, month: 1 };
        assert_eq!(jan.shift(-1), View { year: 2025, month: 12 });
        // And a long way, in both directions, still lands on a real month.
        for by in [-40, -13, -1, 0, 1, 13, 40] {
            let v = View { year: 2026, month: 6 }.shift(by);
            assert!((1..=12).contains(&v.month), "{by} gave month {}", v.month);
        }
    }

    /// Twelve steps forward is a year, and twelve back is where you started.
    #[test]
    fn paging_round_trips() {
        let v = View { year: 2026, month: 9 };
        assert_eq!(v.shift(12), View { year: 2027, month: 9 });
        assert_eq!(v.shift(7).shift(-7), v);
    }

    /// The grid is six weeks, in order, with no gaps and no repeats.
    #[test]
    fn the_grid_is_a_run_of_consecutive_days() {
        for (y, m) in [(2026, 9), (2026, 2), (2024, 2), (2026, 5), (2027, 1)] {
            let cs = cells(View { year: y, month: m });
            assert_eq!(cs.len(), 42);
            for w in cs.windows(2) {
                let a = days_from_civil(w[0].year, w[0].month, w[0].day);
                let b = days_from_civil(w[1].year, w[1].month, w[1].day);
                assert_eq!(b - a, 1, "{y}-{m}: {:?} then {:?}", w[0], w[1]);
            }
        }
    }

    /// Every column holds one weekday, and the first is Sunday.
    #[test]
    fn columns_are_weekdays() {
        let cs = cells(View { year: 2026, month: 9 });
        for (i, c) in cs.iter().enumerate() {
            assert_eq!(
                weekday(c.year, c.month, c.day),
                (i % 7) as u32,
                "cell {i} is in the wrong column"
            );
        }
    }

    /// Every day of the month is in the grid exactly once, and marked as
    /// belonging to it.
    #[test]
    fn the_month_is_all_there_and_only_once() {
        for (y, m) in [(2026, 9), (2026, 2), (2024, 2), (2026, 8)] {
            let cs = cells(View { year: y, month: m });
            let mine: Vec<u32> = cs.iter().filter(|c| c.inside).map(|c| c.day).collect();
            let want: Vec<u32> = (1..=days_in(y, m)).collect();
            assert_eq!(mine, want, "{y}-{m}");
        }
    }

    /// The two buttons and the two arrows answer where they are drawn, and
    /// nothing else does.
    #[test]
    fn the_controls_are_where_they_are_drawn() {
        let mid = |r: Rect| (r.left() as f64 + 2.0, r.top() as f64 + 2.0);
        assert_eq!(hit(mid(arrow(false)).0, mid(arrow(false)).1), Some(Hit::Prev));
        assert_eq!(hit(mid(arrow(true)).0, mid(arrow(true)).1), Some(Hit::Next));
        assert_eq!(hit(mid(today_rect()).0, mid(today_rect()).1), Some(Hit::Today));
        assert_eq!(
            hit(mid(settings_rect()).0, mid(settings_rect()).1),
            Some(Hit::Settings)
        );
        // The middle of the grid is a date, and a date is not a control.
        assert_eq!(hit((W * 0.5) as f64, (HEAD_H + DOW_H + CELL * 2.0) as f64), None);
    }

    /// Nothing is drawn outside the panel, and nothing overlaps.
    #[test]
    fn the_grid_fits_the_panel() {
        for i in 0..42 {
            let r = cell_rect(i);
            assert!(r.left() >= 0.0 && r.right() <= W, "cell {i} is off the side");
            assert!(r.bottom() <= foot_top(), "cell {i} runs into the footer");
        }
        assert!(arrow(false).right() <= arrow(true).left());
        assert!(today_rect().right() < settings_rect().left());
        assert!(settings_rect().bottom() <= H);
    }
}
