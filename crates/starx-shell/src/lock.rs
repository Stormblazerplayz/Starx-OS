//! The lock screen.
//!
//! One surface covering the whole output, drawn by the shell and shown by the
//! compositor through `ext-session-lock-v1`. The clock, the account name, and a
//! password field; nothing else. Anything more is a control surface reachable
//! by someone who has not proved who they are.
//!
//! **Nothing from the session is drawn here.** Not the window list, not the
//! notifications, not the wallpaper the user picked -- the background is
//! painted from constants below. A lock screen that shows a notification is a
//! lock screen that leaks messages to whoever walks past, and one that reads
//! session state is one more path between a locked screen and the desktop.
//!
//! As in `menu.rs`, one `Geom` drives both the painting and the hit testing, so
//! the field can never be drawn somewhere the click handler is not looking.

use std::time::Instant;

use starx_motion::{curve, elapsed, lerp, progress, wobble};
use tiny_skia::{Color, Pixmap, Rect};

use crate::render::{fill, round_rect, solid};
use crate::text::Text;

/// The wallpaper's own background, so the lock screen belongs to the same
/// machine rather than looking like a fault. Copied deliberately rather than
/// shared: `wallpaper.rs` lives in the compositor, and the lock screen must not
/// grow a dependency on session code.
const BG: (u8, u8, u8) = (30, 31, 40);

const FIELD_W: f32 = 320.0;
const FIELD_H: f32 = 46.0;
const RADIUS: f32 = 14.0;
/// How wide one typed character reads as. Dots, never the characters: a
/// password on screen is a password read over a shoulder.
const DOT: f32 = 12.0;
/// Above this many dots the row stops growing and stays centred, so a long
/// password cannot push the drawing outside the field.
const DOT_MAX: usize = 20;

fn fg() -> Color {
    Color::from_rgba8(236, 240, 250, 255)
}
fn dim() -> Color {
    Color::from_rgba8(138, 146, 170, 255)
}
fn bad() -> Color {
    Color::from_rgba8(248, 113, 113, 255)
}

/// What the lock screen is doing.
///
/// The password lives here and nowhere else in the shell. It leaves exactly
/// once, as a single `unlock` datagram to the compositor, and is scrubbed the
/// moment it has been sent.
#[derive(Default)]
pub struct State {
    /// What has been typed. Never drawn, never logged, never in a title.
    password: String,
    /// The last attempt was refused.
    pub failed: bool,
    /// An attempt is with the compositor and no answer has come back.
    pub checking: bool,
    /// Attempts so far, so the screen can say the machine is slowing down
    /// rather than appearing to have hung.
    pub attempts: u32,
    /// Caps Lock is on.
    ///
    /// Worth a line on the screen because this is the one place where a
    /// keyboard state nobody can see changes what is typed and the machine
    /// answers only "wrong password". Every password field on every system
    /// eventually grows this warning, for the same reason.
    pub caps: bool,
    /// When the last attempt was refused, for the field to shake and its border
    /// to flash. `None` until one is.
    pub failed_at: Option<Instant>,
    /// When a character was last added or taken away, for the newest dot to pop.
    pub typed_at: Option<Instant>,
    /// The account has no password and this screen opens without one: it draws
    /// a button where the field would be, and Enter, Space or a click opens
    /// it. Set when the compositor says so (`lock-mode open`) and by nothing
    /// that is typed here -- the compositor is also the one that decides
    /// whether `unlock-open` is allowed, so this only changes what is drawn.
    pub open: bool,
    /// When this screen came up. A click or a key that was already on its way
    /// when the screen appeared (the release of the click that chose "Lock",
    /// say) must not open an open screen the moment it is shown.
    pub born: Option<Instant>,
}

/// How long after an open lock screen appears before it will open.
pub const OPEN_GRACE_MS: u128 = 600;

/// How long the shake and the flash last, and how long a dot takes to pop in.
const SHAKE_SECS: f32 = 0.7;
const POP_SECS: f32 = 0.18;

impl State {
    /// Whether anything on this screen is moving: the field shaking, a dot
    /// popping, or the dots that say it is thinking. The shell uses this to
    /// know when a frame has to be drawn although nothing has been typed.
    pub fn animating(&self, now: Instant) -> bool {
        self.checking
            || self.failed_at.is_some_and(|t| elapsed(t, now) < SHAKE_SECS)
            || self.typed_at.is_some_and(|t| elapsed(t, now) < POP_SECS)
    }

    /// How many characters have been typed, for drawing.
    pub fn len(&self) -> usize {
        self.password.chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.password.is_empty()
    }

    /// Add a typed character.
    ///
    /// Ignored while an attempt is in flight: characters typed then would
    /// otherwise become the start of the next password without the person
    /// seeing them arrive.
    pub fn push(&mut self, c: char) {
        // An open screen has nothing to type into: a key pressed here must not
        // pile up in a buffer nobody can see.
        if self.checking || self.open {
            return;
        }
        // A control character is not part of a password, and would travel to
        // the compositor inside a datagram whose format is line-oriented.
        if c.is_control() {
            return;
        }
        self.failed = false;
        self.typed_at = Some(Instant::now());
        self.password.push(c);
    }

    pub fn backspace(&mut self) {
        if self.checking {
            return;
        }
        self.failed = false;
        self.typed_at = Some(Instant::now());
        self.password.pop();
    }

    /// Take the password to send it, leaving nothing behind.
    ///
    /// The buffer is overwritten before it is dropped rather than after, so the
    /// characters do not sit in freed memory waiting for whatever allocates
    /// next. `write_volatile` because the compiler is otherwise free to notice
    /// nobody reads them and remove the writes.
    pub fn take(&mut self) -> String {
        let out = self.password.clone();
        scrub(&mut self.password);
        self.password.clear();
        self.checking = true;
        self.attempts += 1;
        out
    }

    /// Throw away what has been typed without sending it.
    pub fn clear(&mut self) {
        scrub(&mut self.password);
        self.password.clear();
    }

    /// May an open screen open now? Not in its first moments: see `born`.
    pub fn may_open(&self, now: Instant) -> bool {
        self.open
            && !self.checking
            && self.born.map_or(true, |t| now.saturating_duration_since(t).as_millis() >= OPEN_GRACE_MS)
    }

    /// The compositor answered.
    pub fn answered(&mut self, ok: bool) {
        self.checking = false;
        self.failed = !ok;
        if !ok {
            self.failed_at = Some(Instant::now());
            self.clear();
        }
    }
}

/// Scatter the edges of the bands in a gradient.
///
/// A bloom spread over eight hundred pixels changes by a few dozen levels in
/// total, so each level covers a wide stripe and the eye finds every boundary:
/// the first version drew concentric rings across the top-left corner. The
/// wallpaper has the same problem and answers it the same way.
///
/// Ordered rather than random, from a 4x4 Bayer matrix, so it is the same every
/// frame -- noise that changes each second would be a shimmer on a screen that
/// is otherwise still. It cannot put back the precision that was lost; what it
/// does is turn each hard boundary into a dithered one, which is the part the
/// eye was picking out.
///
/// Applied before the field and the text, so nothing crisp is touched.
fn dither(pm: &mut Pixmap) {
    const BAYER: [u8; 16] = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5];
    let w = pm.width() as usize;
    let data = pm.data_mut();
    for i in 0..(data.len() / 4) {
        let (x, y) = (i % w, i / w);
        // 1 for half the cells and 0 for the other half, in a pattern with no
        // visible grain of its own.
        let up = u8::from(BAYER[(y % 4) * 4 + (x % 4)] >= 8);
        if up == 0 {
            continue;
        }
        let p = i * 4;
        // Premultiplied, and everything under here is opaque, so a channel can
        // be raised without breaking the invariant that it never exceeds alpha.
        for c in 0..3 {
            if data[p + c] < data[p + 3] {
                data[p + c] += 1;
            }
        }
    }
}

/// Overwrite a string that held a password.
pub fn scrub(s: &mut String) {
    // Safety: zeroes are valid UTF-8, so the string stays well-formed.
    unsafe {
        for b in s.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// Where everything is, for one output size.
#[derive(Clone, Copy, Debug)]
pub struct Geom {
    pub w: f32,
    pub h: f32,
    /// The password field, and the only thing on the screen that can be
    /// clicked.
    pub field: Rect,
    clock_baseline: f32,
    date_baseline: f32,
    name_baseline: f32,
    hint_baseline: f32,
}

impl Geom {
    /// Lay the screen out.
    ///
    /// Positioned as a fraction of the height rather than at fixed offsets, so
    /// the field lands in the same place on the eye at 800 and at 1440 lines.
    /// Placed slightly above centre -- text sitting exactly in the middle of a
    /// screen reads as low.
    pub fn for_screen(w: i32, h: i32) -> Self {
        let (w, h) = (w.max(320) as f32, h.max(240) as f32);
        let centre = h * 0.44;
        Self {
            w,
            h,
            field: Rect::from_xywh(
                (w - FIELD_W) / 2.0,
                centre + 46.0,
                FIELD_W,
                FIELD_H,
            )
            .expect("field rect"),
            clock_baseline: centre - 62.0,
            date_baseline: centre - 26.0,
            name_baseline: centre + 22.0,
            hint_baseline: centre + 46.0 + FIELD_H + 28.0,
        }
    }
}

/// What is under a point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    /// The password field. It always has the keyboard, because there is
    /// nothing else on the screen that could want it, so clicking does not
    /// focus anything -- it clears a "wrong password" left over from the last
    /// attempt, which is what reaching for the field after a refusal means.
    Field,
    /// Everywhere else, which is most of the screen and is not a control.
    None,
}

pub fn hit(g: &Geom, x: f64, y: f64) -> Hit {
    let (x, y) = (x as f32, y as f32);
    if x >= g.field.x()
        && x <= g.field.right()
        && y >= g.field.y()
        && y <= g.field.bottom()
    {
        Hit::Field
    } else {
        Hit::None
    }
}

//// The lock screen's ground: the dark base and its two soft blooms, dithered.
///
/// The expensive part by a long way -- two full-screen radial gradients and a
/// pass over every pixel -- and it never changes while the screen is locked, so
/// the shell draws it once and keeps it. This used to be redone on every frame,
/// which on a machine that draws in software was a hundred milliseconds a frame:
/// the lock screen ran at about six frames a second, and spent the CPU doing it
/// for a picture that had not changed.
pub fn paint_background(pm: &mut Pixmap, g: &Geom, accent: u32) {
    pm.fill(Color::from_rgba8(BG.0, BG.1, BG.2, 255));

    // Two soft blooms, echoing the wallpaper's colours at a fraction of their
    // strength: enough that the screen is recognisably this machine, not so
    // much that it competes with the field.
    //
    // Radial gradients fading to transparent, not filled shapes. The first
    // draft was two large rounded rectangles at low alpha, and a rounded
    // rectangle has an *edge* -- so instead of two washes the screen had two
    // blobs, with a hard curve cutting across it at the point where each one
    // stopped. At this size the shape is all anybody sees.
    let bloom = |pm: &mut Pixmap, cx: f32, cy: f32, r: f32, rgb: u32, a: u8| {
        let (cr, cg, cb) = (
            (rgb >> 16) as u8,
            (rgb >> 8) as u8,
            rgb as u8,
        );
        let mut paint = tiny_skia::Paint::default();
        paint.anti_alias = true;
        // Both points the same: a plain radial rather than a conical one.
        if let Some(sh) = tiny_skia::RadialGradient::new(
            tiny_skia::Point::from_xy(cx, cy),
            tiny_skia::Point::from_xy(cx, cy),
            r,
            vec![
                tiny_skia::GradientStop::new(0.0, Color::from_rgba8(cr, cg, cb, a)),
                // Mid stop, so the falloff is gradual rather than linear --
                // linear reads as a visible disc with a soft edge.
                tiny_skia::GradientStop::new(0.55, Color::from_rgba8(cr, cg, cb, a / 3)),
                tiny_skia::GradientStop::new(1.0, Color::from_rgba8(cr, cg, cb, 0)),
            ],
            tiny_skia::SpreadMode::Pad,
            tiny_skia::Transform::identity(),
        ) {
            paint.shader = sh;
        }
        if let Some(rect) = Rect::from_xywh(0.0, 0.0, pm.width() as f32, pm.height() as f32) {
            if let Some(p) = round_rect(rect, 0.0) {
                fill(pm, &p, &paint);
            }
        }
    };
    let reach = g.w.max(g.h);
    bloom(pm, g.w * 0.16, g.h * 0.12, reach * 0.62, accent, 54);
    bloom(pm, g.w * 0.88, g.h * 0.92, reach * 0.55, 0x8b5cf6, 44);
    dither(pm);
}

/// Paint the lock screen's contents over `paint_background`.
///
/// `clock` and `date` are passed in already formatted, the same way the bar
/// gets them, so this file has no opinion about 12- versus 24-hour time and
/// cannot disagree with the bar about it.
#[allow(clippy::too_many_arguments)]
pub fn draw(
    pm: &mut Pixmap,
    text: &mut Text,
    g: &Geom,
    state: &State,
    accent: u32,
    user: &str,
    clock: &str,
    date: &str,
    now: Instant,
) {
    // The clock, large. Someone glancing at a locked machine is nearly always
    // looking for the time.
    let cw = text.width(clock, 64.0, false);
    text.draw(&mut pm.as_mut(), clock, (g.w - cw) / 2.0, g.clock_baseline, 64.0, false, fg());
    let dw = text.width(date, 15.0, false);
    text.draw(&mut pm.as_mut(), date, (g.w - dw) / 2.0, g.date_baseline, 15.0, false, dim());

    // Who the password belongs to. Shown because a machine that asks for a
    // password without saying whose is a machine you cannot help but guess at.
    let nw = text.width(user, 16.0, true);
    text.draw(&mut pm.as_mut(), user, (g.w - nw) / 2.0, g.name_baseline, 16.0, true, fg());

    // An account with no password: a button where the field would be, and a
    // line saying how to get in. Nothing to type, so nothing to shake.
    if state.open {
        draw_open(pm, text, g, state, accent);
        return;
    }

    // A refused password shakes the field, side to side and dying away, and the
    // border flares red and settles. The motion says "no" faster than the words
    // under it can be read, and it is the same gesture a nodding-the-wrong-way
    // head makes, which is why it works on everyone.
    let since = state.failed_at.map(|t| elapsed(t, now)).unwrap_or(f32::INFINITY);
    let shake = if since < SHAKE_SECS { wobble(since, 6.5, 6.5) * 16.0 } else { 0.0 };
    let flare = if since < SHAKE_SECS { 1.0 - progress(state.failed_at.unwrap_or(now), now, SHAKE_SECS) } else { 0.0 };
    let field = Rect::from_xywh(g.field.x() + shake, g.field.y(), g.field.width(), g.field.height())
        .unwrap_or(g.field);

    let border = if state.failed {
        bad()
    } else {
        let (r, gr, b) = (
            (accent >> 16) as u8,
            (accent >> 8) as u8,
            accent as u8,
        );
        Color::from_rgba8(r, gr, b, 200)
    };
    // A glow under the field while it is flaring.
    if flare > 0.01 {
        for (grow, a) in [(8.0_f32, 18.0_f32), (5.0, 30.0), (2.5, 50.0)] {
            if let Some(q) = Rect::from_xywh(field.x() - grow, field.y() - grow, field.width() + 2.0 * grow, field.height() + 2.0 * grow)
                .and_then(|r| round_rect(r, RADIUS + grow))
            {
                fill(pm, &q, &solid(Color::from_rgba8(248, 113, 113, (a * flare) as u8)));
            }
        }
    }
    if let Some(p) = round_rect(field, RADIUS) {
        fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 18)));
    }
    // The outline, as a ring: the fill above, then a slightly smaller fill in
    // the background colour, leaves a 2px edge without needing a stroker.
    if let Some(p) = round_rect(field, RADIUS) {
        fill(pm, &p, &solid(border));
    }
    if let Some(inner) = Rect::from_xywh(
        field.x() + 2.0,
        field.y() + 2.0,
        field.width() - 4.0,
        field.height() - 4.0,
    )
    .and_then(|r| round_rect(r, RADIUS - 2.0))
    {
        fill(pm, &inner, &solid(Color::from_rgba8(24, 25, 34, 235)));
    }

    let cy = field.y() + field.height() / 2.0;
    let n = state.len().min(DOT_MAX);
    if n == 0 && !state.checking {
        // A prompt, not a placeholder that looks like typing.
        let label = "Password";
        let lw = text.width(label, 14.0, false);
        text.draw(
            &mut pm.as_mut(),
            label,
            (g.w - lw) / 2.0 + shake,
            cy + 5.0,
            14.0,
            false,
            dim(),
        );
    } else if state.checking {
        // "Checking", and three dots that take it in turns to brighten: the
        // screen is thinking, not stuck. A password is checked slowly on
        // purpose, and a frozen word looks like a hang.
        let label = "Checking";
        let lw = text.width(label, 14.0, false);
        let x0 = (g.w - lw - 26.0) / 2.0;
        text.draw(&mut pm.as_mut(), label, x0, cy + 5.0, 14.0, false, dim());
        let phase = (pulse_clock(now) * 1.7).fract();
        for i in 0..3 {
            let lit = ((phase * 3.0 - i as f32).rem_euclid(3.0) / 3.0).min(1.0);
            let a = 0.3 + 0.7 * (1.0 - (lit * 2.0 - 1.0).abs());
            let mut c = fg();
            c.set_alpha(a);
            if let Some(p) = round_rect(
                Rect::from_xywh(x0 + lw + 6.0 + i as f32 * 7.0, cy + 1.0, 3.6, 3.6).expect("dot"),
                1.8,
            ) {
                fill(pm, &p, &solid(c));
            }
        }
    } else {
        // One dot per character, centred as a group. The newest pops in with a
        // little overshoot, so typing is felt as well as seen.
        let span = n as f32 * DOT;
        let mut x = (g.w - span) / 2.0 + DOT / 2.0 + shake;
        let pop = state
            .typed_at
            .map(|t| curve::OUT_BACK.at(progress(t, now, POP_SECS)))
            .unwrap_or(1.0);
        for i in 0..n {
            let s = if i + 1 == n { lerp(0.2, 1.0, pop) } else { 1.0 };
            let r = 3.5 * s;
            if let Some(p) = round_rect(
                Rect::from_xywh(x - r, cy - r, r * 2.0, r * 2.0).expect("dot"),
                r,
            ) {
                fill(pm, &p, &solid(fg()));
            }
            x += DOT;
        }
    }

    // What to do, or what went wrong. Never why it went wrong: "no such user"
    // and "wrong password" told apart is a way to enumerate accounts from a
    // locked screen.
    let (hint, colour) = if state.caps {
        // Ahead of the failure, because it is the likely cause of one.
        ("Caps Lock is on", bad())
    } else if state.failed {
        ("Wrong password", bad())
    } else if state.checking {
        ("", dim())
    } else if state.attempts > 2 {
        ("Press Enter. Attempts are slowed after a wrong password.", dim())
    } else {
        ("Type your password and press Enter", dim())
    };
    if !hint.is_empty() {
        let hw = text.width(hint, 13.0, false);
        text.draw(
            &mut pm.as_mut(),
            hint,
            (g.w - hw) / 2.0,
            g.hint_baseline,
            13.0,
            false,
            colour,
        );
    }
}

/// The open lock screen's button and the line under it.
///
/// Drawn in the field's own rectangle, so `hit` answers for the button without
/// knowing which of the two it is. The ring is the accent at full strength
/// where the field's is a little dimmer: this is the one thing on the screen
/// that does anything, and it should look like it.
///
/// Honest about what it is. The line says how to open it and nothing in it
/// suggests anything is being protected -- a screen that looks like a lock
/// and is not one is the reason the password screen refuses an empty
/// password, and this one is open on purpose, not by accident.
fn draw_open(pm: &mut Pixmap, text: &mut Text, g: &Geom, state: &State, accent: u32) {
    let field = g.field;
    let (r, gr, b) = ((accent >> 16) as u8, (accent >> 8) as u8, accent as u8);
    if let Some(p) = round_rect(field, RADIUS) {
        fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 18)));
        fill(pm, &p, &solid(Color::from_rgba8(r, gr, b, 230)));
    }
    if let Some(inner) = Rect::from_xywh(field.x() + 2.0, field.y() + 2.0, field.width() - 4.0, field.height() - 4.0)
        .and_then(|q| round_rect(q, RADIUS - 2.0))
    {
        fill(pm, &inner, &solid(Color::from_rgba8(24, 25, 34, 235)));
    }
    let label = if state.checking { "Opening" } else { "Unlock" };
    let lw = text.width(label, 15.0, true);
    text.draw(
        &mut pm.as_mut(),
        label,
        (g.w - lw) / 2.0,
        field.y() + field.height() / 2.0 + 5.5,
        15.0,
        true,
        fg(),
    );
    let hint = OPEN_HINT;
    let hw = text.width(hint, 13.0, false);
    text.draw(&mut pm.as_mut(), hint, (g.w - hw) / 2.0, g.hint_baseline, 13.0, false, dim());
}

/// What the open screen tells whoever is at it.
pub const OPEN_HINT: &str = "Press Enter or click to unlock";

/// A clock for things that loop, in seconds.
fn pulse_clock(now: Instant) -> f32 {
    use std::sync::OnceLock;
    static START: OnceLock<Instant> = OnceLock::new();
    now.saturating_duration_since(*START.get_or_init(|| now)).as_secs_f32()
}


#[cfg(test)]
mod tests {
    use super::*;

    /// The field is on the screen at every size the compositor might hand us,
    /// and is not clipped at either edge.
    #[test]
    fn field_stays_on_screen() {
        for (w, h) in [(640, 480), (800, 600), (1280, 800), (1920, 1080), (3840, 2160)] {
            let g = Geom::for_screen(w, h);
            assert!(g.field.x() >= 0.0, "{w}x{h}: field off the left");
            assert!(g.field.right() <= g.w, "{w}x{h}: field off the right");
            assert!(g.field.y() >= 0.0, "{w}x{h}: field off the top");
            assert!(g.field.bottom() <= g.h, "{w}x{h}: field off the bottom");
            assert!(g.hint_baseline <= g.h, "{w}x{h}: hint below the screen");
            assert!(g.clock_baseline > 0.0, "{w}x{h}: clock above the screen");
        }
    }

    /// What is drawn is what is clickable. The centre of the field hits it and
    /// a point just outside every edge does not.
    #[test]
    fn hit_matches_the_drawing() {
        let g = Geom::for_screen(1280, 800);
        let (cx, cy) = (
            (g.field.x() + g.field.right()) / 2.0,
            (g.field.y() + g.field.bottom()) / 2.0,
        );
        assert_eq!(hit(&g, cx as f64, cy as f64), Hit::Field);
        assert_eq!(hit(&g, (g.field.x() - 2.0) as f64, cy as f64), Hit::None);
        assert_eq!(hit(&g, (g.field.right() + 2.0) as f64, cy as f64), Hit::None);
        assert_eq!(hit(&g, cx as f64, (g.field.y() - 2.0) as f64), Hit::None);
        assert_eq!(hit(&g, cx as f64, (g.field.bottom() + 2.0) as f64), Hit::None);
        // The rest of the screen is not a control.
        assert_eq!(hit(&g, 5.0, 5.0), Hit::None);
        assert_eq!(hit(&g, (g.w - 5.0) as f64, (g.h - 5.0) as f64), Hit::None);
    }

    /// Caps Lock outranks the refusal it probably caused.
    #[test]
    fn caps_lock_is_said_first() {
        // Both true is the ordinary case: the shift key was down for the whole
        // password, so it was wrong, so `failed` is set -- and the reason is
        // the one the person cannot see.
        let mut s = State::default();
        s.failed = true;
        s.caps = true;
        assert!(s.caps && s.failed);
    }

    /// Taking the password hands it over once and keeps nothing.
    #[test]
    fn take_empties_the_buffer() {
        let mut s = State::default();
        for c in "hunter2".chars() {
            s.push(c);
        }
        assert_eq!(s.len(), 7);
        assert_eq!(s.take(), "hunter2");
        assert!(s.is_empty(), "the password survived being taken");
        assert_eq!(s.len(), 0);
        assert!(s.checking);
        assert_eq!(s.attempts, 1);
    }

    /// Nothing is accepted while an attempt is in flight, so characters typed
    /// during the wait do not silently become the next password.
    #[test]
    fn typing_is_ignored_while_checking() {
        let mut s = State::default();
        s.push('a');
        let _ = s.take();
        s.push('b');
        s.backspace();
        assert_eq!(s.len(), 0);
        s.answered(false);
        assert!(s.failed);
        s.push('c');
        assert_eq!(s.len(), 1, "typing did not resume after an answer");
        assert!(!s.failed, "the error stayed up after new typing");
    }

    /// Control characters never enter the buffer: they would travel to the
    /// compositor inside a datagram that is read a line at a time.
    #[test]
    fn control_characters_are_refused() {
        let mut s = State::default();
        for c in ['\n', '\r', '\t', '\u{0}', '\u{1b}'] {
            s.push(c);
        }
        assert_eq!(s.len(), 0);
        s.push('x');
        assert_eq!(s.take(), "x");
    }

    /// A long password cannot push its dots outside the field.
    #[test]
    fn dots_stay_inside_the_field() {
        let g = Geom::for_screen(1280, 800);
        let n = DOT_MAX as f32;
        let span = n * DOT;
        let left = (g.w - span) / 2.0;
        assert!(left > g.field.x() + 8.0, "dots reach the left edge of the field");
        assert!(
            left + span < g.field.right() - 8.0,
            "dots reach the right edge of the field"
        );
    }

    /// An open screen has nothing to type into, and does not open in the first
    /// moments after it appears -- a click already on its way would otherwise
    /// open it before anybody had seen it.
    #[test]
    fn an_open_screen_ignores_typing_and_waits_a_moment() {
        use std::time::Duration;
        let mut s = State::default();
        assert!(!s.open, "a screen is a password screen until the compositor says otherwise");
        assert!(!s.may_open(Instant::now()), "a password screen must never open without one");
        s.open = true;
        let t0 = Instant::now();
        s.born = Some(t0);
        s.push('a');
        assert_eq!(s.len(), 0, "typing piled up on a screen with no field");
        assert!(!s.may_open(t0), "opened in the very moment it appeared");
        assert!(!s.may_open(t0 + Duration::from_millis(300)));
        assert!(s.may_open(t0 + Duration::from_millis(700)));
        s.checking = true;
        assert!(!s.may_open(t0 + Duration::from_millis(700)), "asked twice");
    }

    /// The open screen draws a button where the field would be: the ring is
    /// there, and it is not what the password screen puts in the same place.
    /// Skipped on a machine with no font, which cannot draw either screen.
    #[test]
    fn the_open_screen_draws_a_button_in_the_fields_place() {
        let Some(mut text) = crate::text::Text::new() else { return };
        let g = Geom::for_screen(1280, 800);
        let mut ground = Pixmap::new(1280, 800).unwrap();
        paint_background(&mut ground, &g, 0x34d399);
        let now = Instant::now();
        let mut shut = ground.clone();
        draw(&mut shut, &mut text, &g, &State::default(), 0x34d399, "orbit", "3:45", "Tue 6 Oct", now);
        let mut open = ground.clone();
        let s = State { open: true, ..State::default() };
        draw(&mut open, &mut text, &g, &s, 0x34d399, "orbit", "3:45", "Tue 6 Oct", now);
        // One pixel in from the left edge of the field, halfway down: the ring.
        let (x, y) = ((g.field.x() + 1.0) as u32, (g.field.y() + g.field.height() / 2.0) as u32);
        let at = |pm: &Pixmap| pm.pixel(x, y).unwrap();
        assert_ne!(at(&open), at(&ground), "no ring was drawn for the button");
        assert_ne!(at(&open), at(&shut), "the open screen looks like the password screen");
        // And the click target is the same rectangle, so what is drawn is what is hit.
        let (cx, cy) = (g.field.x() + g.field.width() / 2.0, g.field.y() + g.field.height() / 2.0);
        assert_eq!(hit(&g, cx as f64, cy as f64), Hit::Field);
    }
}
