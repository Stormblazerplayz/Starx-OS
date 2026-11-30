//! Values that travel: a spring you can redirect, and a fade you can redirect.
//!
//! Both are a pure function of the clock. Nothing here is stepped, nothing keeps
//! a running total, and asking for the value twice at the same instant gives the
//! same answer -- so the compositor can ask "is anything still moving?" and "where
//! should this be drawn?" without the first question changing the second.

use std::time::Instant;

use crate::curve::Bezier;
use crate::spring::Spring;
use crate::{elapsed, speed};

/// How much faster than the position tolerance a value may still be moving and
/// count as at rest. Units per second per unit of tolerance.
const REST_VELOCITY: f32 = 20.0;

/// A value that chases a target on a spring.
///
/// The one thing it does that matters: [`set`](Chase::set) in the middle of a
/// flight keeps both the position *and the velocity*, so a redirected motion
/// bends toward its new target instead of stopping and starting again. Dragging
/// a window out of a snap, then dropping it into another, is one continuous
/// curve rather than two animations stuck end to end.
///
/// `Copy`, deliberately, so it can sit in a `Cell` in a window's user data: the
/// compositor hands out shared references to that and mutates through them.
#[derive(Clone, Copy, Debug)]
pub struct Chase {
    spring: Spring,
    target: f32,
    /// Displacement from `target` when the clock started.
    y0: f32,
    /// Velocity then, in units per second of *animation* time (see `speed`).
    v0: f32,
    since: Instant,
    /// How close counts as arrived. Pixels want 0.02; a 0..1 opacity wants 0.001.
    eps: f32,
}

impl Chase {
    /// Sitting still at `value`.
    pub fn at_rest(now: Instant, value: f32, spring: Spring, eps: f32) -> Self {
        Self { spring, target: value, y0: 0.0, v0: 0.0, since: now, eps }
    }

    /// Where it is headed.
    pub fn target(&self) -> f32 {
        self.target
    }

    /// Displacement and velocity now, with "close enough" snapped to exactly
    /// arrived so a settled value is *exactly* its target and the compositor
    /// can stop drawing frames for it.
    fn state(&self, now: Instant) -> (f32, f32) {
        let t = elapsed(self.since, now);
        if !t.is_finite() {
            // STARX_ANIM=0: motion is off, everything is already there.
            return (0.0, 0.0);
        }
        let (y, v) = self.spring.eval(self.y0, self.v0, t);
        if y.abs() < self.eps && v.abs() < self.eps * REST_VELOCITY {
            (0.0, 0.0)
        } else {
            (y, v)
        }
    }

    pub fn get(&self, now: Instant) -> f32 {
        self.target + self.state(now).0
    }

    /// Units per second, in real time.
    pub fn velocity(&self, now: Instant) -> f32 {
        let s = speed();
        if s <= 0.0 {
            return 0.0;
        }
        self.state(now).1 / s
    }

    /// Whether it has arrived and stopped.
    pub fn settled(&self, now: Instant) -> bool {
        self.state(now) == (0.0, 0.0)
    }

    /// Head for a new target from wherever it is, at whatever speed it has.
    pub fn set(&mut self, now: Instant, target: f32) {
        if target == self.target {
            return;
        }
        let (y, v) = self.state(now);
        let here = self.target + y;
        self.y0 = here - target;
        self.v0 = v;
        self.target = target;
        self.since = now;
    }

    /// Travel on a different spring from here on, without moving it or changing
    /// how fast it is going. For a distance that should not take the same
    /// effort as a step: a highlight that crosses a whole row in a tenth of a
    /// second is a cut, and a longer response is what makes it a move.
    pub fn retune(&mut self, now: Instant, spring: Spring) {
        let (y, v) = self.state(now);
        self.spring = spring;
        self.y0 = y;
        self.v0 = v;
        self.since = now;
    }

    /// Be at `value` now, with no travel and no leftover speed.
    pub fn jump(&mut self, now: Instant, value: f32) {
        self.target = value;
        self.y0 = 0.0;
        self.v0 = 0.0;
        self.since = now;
    }

    /// Give it a shove, in units per second, without moving the target. The
    /// spring carries it out and brings it back: how a thing is made to "pop".
    pub fn kick(&mut self, now: Instant, dv: f32) {
        let (y, v) = self.state(now);
        self.y0 = y;
        self.v0 = v + dv * speed();
        self.since = now;
    }
}

/// A fade: a value that travels between two settled numbers along a curve.
///
/// For opacity and colour, which have no momentum worth keeping. Redirecting one
/// starts a new fade from the current value, so a fade-out interrupted by a
/// fade-in does not jump to either end.
#[derive(Clone, Copy, Debug)]
pub struct Tween {
    from: f32,
    to: f32,
    since: Instant,
    secs: f32,
    curve: Bezier,
}

impl Tween {
    pub fn at_rest(now: Instant, value: f32, secs: f32, curve: Bezier) -> Self {
        Self { from: value, to: value, since: now, secs, curve }
    }

    pub fn target(&self) -> f32 {
        self.to
    }

    pub fn get(&self, now: Instant) -> f32 {
        let p = crate::progress(self.since, now, self.secs);
        if p >= 1.0 {
            return self.to;
        }
        self.from + (self.to - self.from) * self.curve.at(p)
    }

    pub fn done(&self, now: Instant) -> bool {
        crate::progress(self.since, now, self.secs) >= 1.0
    }

    /// Fade toward `to` from wherever the value is now.
    pub fn set(&mut self, now: Instant, to: f32) {
        if to == self.to {
            return;
        }
        self.from = self.get(now);
        self.to = to;
        self.since = now;
    }

    pub fn jump(&mut self, now: Instant, value: f32) {
        self.from = value;
        self.to = value;
        self.since = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::curve::{LINEAR, OUT};
    use std::time::Duration;

    const S: Spring = Spring::new(0.3, 1.0);

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    #[test]
    fn it_arrives_and_then_is_exactly_there() {
        let t0 = Instant::now();
        let mut c = Chase::at_rest(t0, 0.0, S, 0.02);
        c.set(t0, 500.0);
        assert!(!c.settled(at(t0, 50)));
        assert!(c.get(at(t0, 50)) > 0.0 && c.get(at(t0, 50)) < 500.0);
        assert!(c.settled(at(t0, 3000)));
        assert_eq!(c.get(at(t0, 3000)), 500.0, "settled must be exact");
    }

    /// The whole point of a spring: redirect it mid-flight and neither the
    /// position nor the velocity jumps.
    #[test]
    fn redirecting_keeps_position_and_velocity() {
        let t0 = Instant::now();
        let mut c = Chase::at_rest(t0, 0.0, S, 0.02);
        c.set(t0, 400.0);
        let now = at(t0, 120);
        let (x, v) = (c.get(now), c.velocity(now));
        assert!(v > 100.0, "should be moving fast by now: {v}");
        c.set(now, -200.0);
        assert!((c.get(now) - x).abs() < 0.01, "position jumped: {x} -> {}", c.get(now));
        assert!((c.velocity(now) - v).abs() < 0.5, "velocity jumped: {v} -> {}", c.velocity(now));
        // It was heading up and is now going down. A stiff spring turns in a
        // few milliseconds, but it must still carry on up for those few rather
        // than reverse on the spot -- that is the momentum a tween would lose.
        let furthest = (0..30).map(|ms| c.get(at(now, ms))).fold(f32::MIN, f32::max);
        assert!(furthest > x + 1.0, "reversed instantly: {x} -> {furthest}");
        assert!(c.get(at(now, 2500)) < -199.9);
    }

    #[test]
    fn a_late_frame_draws_the_right_place_not_one_more_step() {
        let t0 = Instant::now();
        let mut a = Chase::at_rest(t0, 0.0, S, 0.02);
        let mut b = a;
        a.set(t0, 300.0);
        b.set(t0, 300.0);
        // `a` is asked every 16 ms, `b` only once, 400 ms in.
        for ms in (0..400).step_by(16) {
            let _ = a.get(at(t0, ms));
        }
        assert_eq!(a.get(at(t0, 400)), b.get(at(t0, 400)));
    }

    /// A different spring changes how a flight is made and nothing about where
    /// the thing is: retuned mid-flight it neither jumps nor changes speed, and
    /// retuned at rest it makes the next flight visibly slower.
    #[test]
    fn retuning_keeps_position_and_speed_and_slows_the_next_flight() {
        let t0 = Instant::now();
        let mut c = Chase::at_rest(t0, 0.0, S, 0.02);
        c.set(t0, 400.0);
        let now = at(t0, 90);
        let (x, v) = (c.get(now), c.velocity(now));
        c.retune(now, Spring::new(0.9, 1.0));
        assert!((c.get(now) - x).abs() < 0.01, "position jumped");
        assert!((c.velocity(now) - v).abs() < 0.5, "speed jumped");

        let mut stiff = Chase::at_rest(t0, 0.0, S, 0.02);
        let mut soft = stiff;
        soft.retune(t0, Spring::new(0.9, 1.0));
        stiff.set(t0, 400.0);
        soft.set(t0, 400.0);
        let later = at(t0, 400);
        assert!(soft.get(later) < stiff.get(later) - 50.0, "{} vs {}", soft.get(later), stiff.get(later));
        assert_eq!(soft.get(at(t0, 8000)), 400.0);
    }

    #[test]
    fn a_kick_goes_out_and_comes_back() {
        let t0 = Instant::now();
        let mut c = Chase::at_rest(t0, 1.0, Spring::new(0.35, 0.5), 0.0005);
        c.kick(t0, 3.0);
        let mut peak = 1.0_f32;
        for ms in (0..600).step_by(8) {
            peak = peak.max(c.get(at(t0, ms)));
        }
        assert!(peak > 1.05, "the kick did nothing: {peak}");
        assert_eq!(c.get(at(t0, 5000)), 1.0);
    }

    #[test]
    fn a_jump_leaves_nothing_moving() {
        let t0 = Instant::now();
        let mut c = Chase::at_rest(t0, 0.0, S, 0.02);
        c.set(t0, 100.0);
        c.jump(at(t0, 30), 7.0);
        assert!(c.settled(at(t0, 30)));
        assert_eq!(c.get(at(t0, 31)), 7.0);
    }

    #[test]
    fn a_tween_runs_its_length_and_can_be_turned_around() {
        let t0 = Instant::now();
        let mut f = Tween::at_rest(t0, 0.0, 0.2, LINEAR);
        f.set(t0, 1.0);
        assert!((f.get(at(t0, 100)) - 0.5).abs() < 0.01);
        assert!(!f.done(at(t0, 100)));
        assert!(f.done(at(t0, 200)));
        assert_eq!(f.get(at(t0, 900)), 1.0);
        // Turned around at 50%: the new fade starts there, not at 1.0 or 0.0.
        let mut g = Tween::at_rest(t0, 0.0, 0.2, OUT);
        g.set(t0, 1.0);
        let mid = g.get(at(t0, 60));
        g.set(at(t0, 60), 0.0);
        assert!((g.get(at(t0, 60)) - mid).abs() < 1.0e-5);
        assert_eq!(g.get(at(t0, 2000)), 0.0);
    }
}
