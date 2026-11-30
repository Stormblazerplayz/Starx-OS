//! Fading from one picture of a panel to the next.
//!
//! The panels that are drawn in one pass -- settings, the notification centre,
//! the calendar, the assistant -- know two states for everything on them: under
//! the pointer or not, on or off. A highlight that is simply there the frame
//! after the pointer arrives is a highlight that popped, and giving each of
//! several hundred places in four painters its own spring would have been a
//! rewrite of all four.
//!
//! This gets the same result from outside. The panel is painted exactly as it
//! always was, and the picture it produces is not put on screen at once:
//! `Dissolve` holds the picture that was there and the one that is wanted and
//! shows a blend of the two that moves from the first to the second over about
//! a tenth of a second. A hover appearing is the highlight fading in; moving
//! from one row to the next is one fading out as the other comes up; a toggle
//! flipping and a page changing are crossfades. A new picture that arrives in
//! the middle of a fade starts from the blend that was on screen, not from
//! either end, so nothing jumps.
//!
//! Only changes that are *meant* to fade are given to it as soft ones. A letter
//! typed into the assistant, or an answer streaming in, is content, and content
//! arriving a tenth of a second late and ghosted is worse than it arriving; those
//! cut. A size change cuts too, because there is nothing to blend with.

use std::time::Instant;

use starx_motion::{feel, progress};
use tiny_skia::Pixmap;

/// How long a soft change takes. Long enough to read as a fade, short enough
/// that a pointer moving down a list leaves one row dimming as the next lights.
const SECS: f32 = 0.12;

#[derive(Default)]
pub struct Dissolve {
    /// What is on screen, as of the last `frame`.
    shown: Option<Pixmap>,
    /// While a fade is under way: what it started from and what it is heading for.
    from: Option<Pixmap>,
    to: Option<Pixmap>,
    since: Option<Instant>,
}

impl Dissolve {
    /// The panel has closed: the next picture is the first of a new one.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// A new picture of the panel. `soft` says the change to it is one that
    /// should fade -- the pointer moved, something was clicked -- rather than cut.
    pub fn push(&mut self, next: Pixmap, soft: bool, now: Instant) {
        let comparable = self
            .shown
            .as_ref()
            .is_some_and(|s| s.width() == next.width() && s.height() == next.height());
        if !soft || !comparable {
            self.shown = Some(next);
            self.from = None;
            self.to = None;
            self.since = None;
            return;
        }
        // Start from whatever is on screen this instant, which is the middle of
        // the last fade if there is one.
        self.settle(now);
        self.from = self.shown.clone();
        self.to = Some(next);
        self.since = Some(now);
    }

    /// The picture to put on screen at `now`.
    pub fn frame(&mut self, now: Instant) -> Option<&Pixmap> {
        self.settle(now);
        self.shown.as_ref()
    }

    /// Whether a fade has begun and its last picture has not yet been taken, so
    /// the shell knows to keep presenting.
    ///
    /// True until `frame` has been asked for after the fade's end, not until the
    /// end itself: a tick that found the clock already past it and stopped would
    /// leave the panel showing the blend one step short of the picture it was
    /// heading for.
    pub fn animating(&self, _now: Instant) -> bool {
        self.since.is_some()
    }

    /// Bring `shown` up to date for `now`: a blend part-way, the end picture
    /// exactly once the fade is over.
    fn settle(&mut self, now: Instant) {
        let (Some(t0), Some(from), Some(to)) = (self.since, self.from.as_ref(), self.to.as_ref())
        else {
            return;
        };
        let p = progress(t0, now, SECS);
        if p >= 1.0 {
            self.shown = self.to.take();
            self.from = None;
            self.since = None;
            return;
        }
        let k = (feel::ARRIVE.at(p).clamp(0.0, 1.0) * 256.0) as u32;
        if let Some(out) = self.shown.as_mut() {
            blend(from.data(), to.data(), k, out.data_mut());
        }
    }
}

/// `out = from + (to - from) * k / 256`, channel by channel. Premultiplied
/// pixels blend correctly this way: a linear mix of two premultiplied colours
/// is the premultiplied colour of the same mix.
fn blend(from: &[u8], to: &[u8], k: u32, out: &mut [u8]) {
    let j = 256 - k;
    for ((o, a), b) in out.iter_mut().zip(from).zip(to) {
        *o = ((*a as u32 * j + *b as u32 * k + 128) >> 8) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    /// A pixmap of one flat colour, premultiplied.
    fn flat(w: u32, h: u32, v: u8) -> Pixmap {
        let mut pm = Pixmap::new(w, h).unwrap();
        pm.data_mut().iter_mut().for_each(|b| *b = v);
        pm
    }

    fn first_byte(d: &mut Dissolve, now: Instant) -> u8 {
        d.frame(now).unwrap().data()[0]
    }

    #[test]
    fn the_first_picture_is_shown_as_it_is() {
        let t0 = Instant::now();
        let mut d = Dissolve::default();
        d.push(flat(4, 4, 200), true, t0);
        assert_eq!(first_byte(&mut d, t0), 200, "nothing to fade from");
        assert!(!d.animating(t0));
    }

    #[test]
    fn a_soft_change_fades_from_the_old_picture_to_the_new_and_ends_exactly_on_it() {
        let t0 = Instant::now();
        let mut d = Dissolve::default();
        d.push(flat(4, 4, 0), false, t0);
        d.push(flat(4, 4, 200), true, at(t0, 1000));
        let t1 = at(t0, 1000);
        assert_eq!(first_byte(&mut d, t1), 0, "starts where it was");
        assert!(d.animating(t1));
        let mid = first_byte(&mut d, at(t1, 40));
        assert!(mid > 20 && mid < 200, "partway: {mid}");
        assert!(d.animating(at(t1, 40)));
        assert_eq!(first_byte(&mut d, at(t1, 400)), 200, "ends exactly on the new picture");
        assert!(!d.animating(at(t1, 400)));
        // And stays there.
        assert_eq!(first_byte(&mut d, at(t1, 5000)), 200);
    }

    #[test]
    fn a_hard_change_cuts() {
        let t0 = Instant::now();
        let mut d = Dissolve::default();
        d.push(flat(4, 4, 0), false, t0);
        d.push(flat(4, 4, 200), false, t0);
        assert_eq!(first_byte(&mut d, t0), 200);
        assert!(!d.animating(t0), "typing is content: it does not ghost in");
    }

    #[test]
    fn a_picture_of_another_size_cuts() {
        let t0 = Instant::now();
        let mut d = Dissolve::default();
        d.push(flat(4, 4, 0), false, t0);
        d.push(flat(6, 4, 200), true, t0);
        assert_eq!(d.frame(t0).unwrap().width(), 6);
        assert_eq!(first_byte(&mut d, t0), 200);
        assert!(!d.animating(t0));
    }

    /// The pointer leaves one row and reaches the next before the first fade has
    /// finished: the new fade begins where the old one had got to.
    #[test]
    fn a_change_in_mid_fade_starts_from_the_blend_on_screen() {
        let t0 = Instant::now();
        let mut d = Dissolve::default();
        d.push(flat(4, 4, 0), false, t0);
        d.push(flat(4, 4, 200), true, t0);
        let t1 = at(t0, 50);
        let seen = first_byte(&mut d, t1);
        assert!(seen > 0 && seen < 200);
        d.push(flat(4, 4, 40), true, t1);
        let after = first_byte(&mut d, t1);
        assert!((after as i32 - seen as i32).abs() <= 1, "jumped from {seen} to {after}");
        assert_eq!(first_byte(&mut d, at(t1, 600)), 40);
    }

    #[test]
    fn a_closed_panel_forgets_its_last_picture() {
        let t0 = Instant::now();
        let mut d = Dissolve::default();
        d.push(flat(4, 4, 90), false, t0);
        d.reset();
        assert!(d.frame(t0).is_none());
        d.push(flat(4, 4, 250), true, t0);
        assert_eq!(first_byte(&mut d, t0), 250, "a reopened panel does not fade in from the old one");
    }

    #[test]
    fn blending_is_exact_at_both_ends() {
        let (a, b) = ([0_u8, 10, 255, 77], [255_u8, 20, 0, 78]);
        let mut out = [0_u8; 4];
        blend(&a, &b, 0, &mut out);
        assert_eq!(out, a);
        blend(&a, &b, 256, &mut out);
        assert_eq!(out, b);
        blend(&a, &b, 128, &mut out);
        assert_eq!(out, [128, 15, 128, 78]);
    }
}
