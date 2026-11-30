//! Easing curves: how a fade or a colour travels between two settled values.
//!
//! These are cubic Béziers in the CSS sense -- the two control points that
//! shape the middle of a curve whose ends are pinned at (0, 0) and (1, 1) --
//! because that is the one description of an easing that every designer, every
//! browser and every reference chart agrees on. A curve here and the same four
//! numbers in a stylesheet draw the same line.
//!
//! Springs (see `spring.rs`) are for things that *move*, because a spring keeps
//! the momentum of whatever it was doing when it is interrupted. A curve has no
//! momentum to keep, which is exactly right for opacity and colour: nothing
//! about a fade has a speed that the next fade should inherit.

/// A cubic Bézier easing: control points `(x1, y1)` and `(x2, y2)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bezier {
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
}

impl Bezier {
    pub const fn new(x1: f32, y1: f32, x2: f32, y2: f32) -> Self {
        Self { x1, y1, x2, y2 }
    }

    // The curve in polynomial form, `((a*u + b)*u + c)*u`, which is three
    // multiplies per axis instead of the textbook expansion's dozen.
    fn coeffs(p1: f32, p2: f32) -> (f32, f32, f32) {
        let c = 3.0 * p1;
        let b = 3.0 * (p2 - p1) - c;
        let a = 1.0 - c - b;
        (a, b, c)
    }

    fn sample(p1: f32, p2: f32, u: f32) -> f32 {
        let (a, b, c) = Self::coeffs(p1, p2);
        ((a * u + b) * u + c) * u
    }

    fn slope(p1: f32, p2: f32, u: f32) -> f32 {
        let (a, b, c) = Self::coeffs(p1, p2);
        (3.0 * a * u + 2.0 * b) * u + c
    }

    /// The eased value at linear progress `x`, 0..=1 in and (for the
    /// overshooting curves) a little outside 0..=1 out.
    ///
    /// The curve is parametric -- x and y are both functions of a hidden `u` --
    /// so asking for y at a given x means first finding the `u` that has that x.
    /// Newton's method does it in two or three steps for any sane curve; a
    /// bisection behind it covers the ones whose slope goes flat, so this never
    /// returns an answer for the wrong `x`.
    pub fn at(&self, x: f32) -> f32 {
        if x <= 0.0 {
            return 0.0;
        }
        if x >= 1.0 {
            return 1.0;
        }
        let mut u = x;
        let mut solved = false;
        for _ in 0..8 {
            let err = Self::sample(self.x1, self.x2, u) - x;
            if err.abs() < 1.0e-5 {
                solved = true;
                break;
            }
            let d = Self::slope(self.x1, self.x2, u);
            if d.abs() < 1.0e-6 {
                break;
            }
            u -= err / d;
        }
        if !solved || !(0.0..=1.0).contains(&u) {
            let (mut lo, mut hi) = (0.0_f32, 1.0_f32);
            u = x;
            for _ in 0..28 {
                if Self::sample(self.x1, self.x2, u) < x {
                    lo = u;
                } else {
                    hi = u;
                }
                u = (lo + hi) * 0.5;
            }
        }
        Self::sample(self.y1, self.y2, u)
    }
}

/// Constant speed. Almost nothing should use it: real things do not move at a
/// constant rate, and the eye reads one that does as a machine.
pub const LINEAR: Bezier = Bezier::new(0.0, 0.0, 1.0, 1.0);

/// Arriving: fast off the line, long soft landing. The default for anything
/// that appears -- a panel, a card, a fade in -- because it is already nearly
/// there by the time the eye has found it.
pub const OUT: Bezier = Bezier::new(0.22, 1.0, 0.36, 1.0);

/// Leaving: starts gently and gathers speed, so a thing that is going away
/// gets out of the road instead of lingering. Pair with a shorter duration than
/// the matching `OUT`: what is leaving is no longer information.
pub const IN: Bezier = Bezier::new(0.4, 0.0, 0.9, 0.55);

/// Between two settled states: eases off both ends.
pub const IN_OUT: Bezier = Bezier::new(0.65, 0.0, 0.35, 1.0);

/// A much longer tail than `OUT`, for the big slow gestures -- the overview, a
/// workspace -- where the last tenth of the distance should take a visible
/// moment to arrive.
pub const OUT_EXPO: Bezier = Bezier::new(0.16, 1.0, 0.3, 1.0);

/// Crossing a whole screen: a gentle start, a quick middle, a long soft tail.
///
/// `OUT_EXPO` is wrong for this and the numbers say why. It covers a quarter of
/// the distance in the first frame, which on a 1280 px screen is a 300 px jump
/// from nothing: the eye reads it as a cut followed by a slide, not as a slide.
/// This one's first frame moves under one percent and its fastest frame moves
/// 13 percent -- a third of the old curve's worst step -- and it still has the
/// tail that lets the arriving workspace settle instead of stop.
pub const CROSS: Bezier = Bezier::new(0.32, 0.0, 0.08, 1.0);

/// Overshoots by about ten percent and comes back. For one thing at a time:
/// two of these on screen at once read as a UI that cannot make up its mind.
pub const OUT_BACK: Bezier = Bezier::new(0.34, 1.56, 0.64, 1.0);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ends_are_pinned() {
        for c in [LINEAR, OUT, IN, IN_OUT, OUT_EXPO, CROSS, OUT_BACK] {
            assert_eq!(c.at(0.0), 0.0);
            assert_eq!(c.at(1.0), 1.0);
            assert_eq!(c.at(-3.0), 0.0);
            assert_eq!(c.at(7.0), 1.0);
        }
    }

    #[test]
    fn linear_is_linear() {
        for i in 0..=20 {
            let x = i as f32 / 20.0;
            assert!((LINEAR.at(x) - x).abs() < 1.0e-4, "{x} -> {}", LINEAR.at(x));
        }
    }

    /// The CSS `ease` curve, whose value at 0.5 is the one number everybody
    /// has seen in a reference chart: 0.8024. A solver that is wrong anywhere
    /// in its Newton step is wrong here.
    #[test]
    fn matches_the_published_css_ease() {
        let ease = Bezier::new(0.25, 0.1, 0.25, 1.0);
        let y = ease.at(0.5);
        assert!((y - 0.8024).abs() < 0.002, "ease(0.5) = {y}");
    }

    /// Every curve that is not meant to overshoot must never go backwards or
    /// past the end, or an opacity driven by it flickers.
    #[test]
    fn the_plain_curves_are_monotonic_and_stay_in_range() {
        for (name, c) in [
            ("OUT", OUT),
            ("IN", IN),
            ("IN_OUT", IN_OUT),
            ("OUT_EXPO", OUT_EXPO),
            ("CROSS", CROSS),
        ] {
            let mut last = 0.0;
            for i in 0..=400 {
                let y = c.at(i as f32 / 400.0);
                assert!(y >= last - 1.0e-4, "{name} went backwards at {i}: {y} < {last}");
                assert!((-1.0e-4..=1.0 + 1.0e-4).contains(&y), "{name} left [0,1] at {i}: {y}");
                last = y;
            }
        }
    }

    /// The numbers the crossing curve was chosen for, pinned: a retune that
    /// quietly brings back the 300 px first-frame jump should fail here and not
    /// in somebody's eyes.
    #[test]
    fn the_crossing_curve_never_jumps() {
        // One 60 Hz frame into a 0.42 s slide.
        let first = CROSS.at(1.0 / 60.0 / 0.42);
        assert!((first - 0.0058).abs() < 0.002, "first frame covers {first}");
        assert!((CROSS.at(0.25) - 0.4296).abs() < 0.003);
        assert!((CROSS.at(0.5) - 0.8432).abs() < 0.003);
        assert!((CROSS.at(0.9) - 0.9958).abs() < 0.002);
        // The largest step between two consecutive frames anywhere on the way.
        let frames = (0.42_f32 * 60.0) as usize;
        let mut worst = 0.0_f32;
        for i in 0..frames {
            let a = CROSS.at(i as f32 / frames as f32);
            let b = CROSS.at((i + 1) as f32 / frames as f32);
            worst = worst.max(b - a);
        }
        assert!(worst < 0.16, "worst frame covers {worst} of the distance");
        // And the curve it replaced was much worse, which is the whole point.
        let old_first = OUT_EXPO.at(1.0 / 60.0 / 0.42);
        assert!(old_first > 0.2 && first < old_first / 20.0);
    }

    #[test]
    fn the_overshooting_curve_overshoots_once() {
        let mut peak = 0.0_f32;
        for i in 0..=400 {
            peak = peak.max(OUT_BACK.at(i as f32 / 400.0));
        }
        assert!(peak > 1.04 && peak < 1.2, "peak {peak}");
    }

    #[test]
    fn arriving_is_front_loaded_and_leaving_is_back_loaded() {
        // At a third of the way through, an arrival has covered most of the
        // distance and a departure has covered very little.
        assert!(OUT.at(0.33) > 0.6, "{}", OUT.at(0.33));
        assert!(IN.at(0.33) < 0.25, "{}", IN.at(0.33));
    }
}
