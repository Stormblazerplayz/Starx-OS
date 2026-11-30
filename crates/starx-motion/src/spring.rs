//! Springs: motion that remembers how fast it was going.
//!
//! A spring pulls a value toward a target with a force proportional to how far
//! away it is, and a drag proportional to how fast it is moving. That one rule
//! gives every motion on the desktop the same character -- it accelerates out of
//! rest, arrives, and (when it is meant to) overshoots a little and settles --
//! and, more usefully, it gives interruption for free. Hand a spring a new
//! target in the middle of a flight and it simply carries on from where it is,
//! at the speed it has, toward the new place. A tween has to start over; a
//! window dragged back out of a snap would visibly stutter.
//!
//! # Closed form, not a simulation
//!
//! The usual way to run a spring is to step it every frame. That makes the
//! result depend on the frame rate, drifts when a frame is late, and can blow up
//! when one is very late. A damped spring has an exact solution, so this
//! evaluates it: given where the value *was* and how fast it was going when the
//! clock started, the position and velocity at any later time are one formula.
//! A frame that arrives 80 ms late draws the right position for 80 ms later, not
//! one step of it -- which is the rule the rest of the desktop's motion already
//! follows (`anim.rs` in the compositor says why).
//!
//! # Parameters
//!
//! Two numbers a person can reason about, not a stiffness and a damping
//! constant that mean nothing until you have tried them:
//!
//!   * **response** -- how long, in seconds, one undamped swing would take. It
//!     is the "speed" of the spring; a response of 0.3 settles in roughly 0.4 to
//!     0.5 seconds depending on the damping.
//!   * **damping** -- 1.0 is critical: arrives as fast as it can without ever
//!     crossing the target. Below 1 it overshoots (0.8 by about 1.5%, 0.6 by
//!     about 10%, 0.5 by about 16%). Above 1 it is lazy and never overshoots.

use std::f32::consts::TAU;

/// A damped spring, as the two numbers above.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spring {
    /// Natural angular frequency, radians per second.
    omega: f32,
    /// Damping ratio.
    zeta: f32,
}

impl Spring {
    /// `response` in seconds, `damping` as a ratio (1.0 is critical).
    pub const fn new(response: f32, damping: f32) -> Self {
        // A response of zero would be an infinite frequency. Clamped rather than
        // asserted: a spring that is merely extremely stiff is what was meant.
        let r = if response < 0.01 { 0.01 } else { response };
        Self { omega: TAU / r, zeta: if damping < 0.05 { 0.05 } else { damping } }
    }

    pub fn omega(&self) -> f32 {
        self.omega
    }

    pub fn damping(&self) -> f32 {
        self.zeta
    }

    /// Where the spring is `t` seconds after it was at displacement `y0` from
    /// its target moving at `v0`, as `(displacement, velocity)`.
    ///
    /// Displacement is measured from the target, so "settled" is simply zero,
    /// and the numbers stay small however far across the screen the target is --
    /// which matters for an `f32` carrying a position in the thousands.
    pub fn eval(&self, y0: f32, v0: f32, t: f32) -> (f32, f32) {
        if t <= 0.0 {
            return (y0, v0);
        }
        let w = self.omega;
        let z = self.zeta;

        if (z - 1.0).abs() < 1.0e-3 {
            // Critical. The two roots coincide, which is where the general
            // formulas below divide by zero.
            let e = (-w * t).exp();
            let c = v0 + w * y0;
            let y = e * (y0 + c * t);
            let v = e * (v0 - w * c * t);
            (y, v)
        } else if z < 1.0 {
            // Under-damped: a decaying oscillation.
            let a = z * w;
            let wd = w * (1.0 - z * z).sqrt();
            let e = (-a * t).exp();
            let (s, c) = (wd * t).sin_cos();
            let b = (v0 + a * y0) / wd;
            let y = e * (y0 * c + b * s);
            let v = e * ((wd * b - a * y0) * c - (a * b + wd * y0) * s);
            (y, v)
        } else {
            // Over-damped: two decaying exponentials, no oscillation.
            let r = w * (z * z - 1.0).sqrt();
            let (r1, r2) = (-z * w + r, -z * w - r);
            let c2 = (v0 - r1 * y0) / (r2 - r1);
            let c1 = y0 - c2;
            let (e1, e2) = ((r1 * t).exp(), (r2 * t).exp());
            (c1 * e1 + c2 * e2, c1 * r1 * e1 + c2 * r2 * e2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reference answer: step the same equation of motion numerically with a
    /// tiny time step. If the closed forms disagree with this anywhere, one of
    /// them has a sign wrong.
    fn stepped(s: Spring, y0: f32, v0: f32, t: f32) -> (f32, f32) {
        let (w, z) = (s.omega as f64, s.zeta as f64);
        let (mut y, mut v) = (y0 as f64, v0 as f64);
        let dt = 1.0e-5;
        let n = (t as f64 / dt) as usize;
        for _ in 0..n {
            // Semi-implicit Euler: stable for a spring at this step size.
            let a = -w * w * y - 2.0 * z * w * v;
            v += a * dt;
            y += v * dt;
        }
        (y as f32, v as f32)
    }

    #[test]
    fn closed_form_matches_a_stepped_simulation_in_every_regime() {
        for (name, s) in [
            ("under", Spring::new(0.4, 0.5)),
            ("barely under", Spring::new(0.3, 0.9)),
            ("critical", Spring::new(0.35, 1.0)),
            ("over", Spring::new(0.3, 1.6)),
        ] {
            for &(y0, v0) in &[(100.0, 0.0), (-40.0, 300.0), (0.0, -500.0), (25.0, -900.0)] {
                for &t in &[0.02, 0.1, 0.25, 0.6] {
                    let (ay, av) = s.eval(y0, v0, t);
                    let (by, bv) = stepped(s, y0, v0, t);
                    assert!(
                        (ay - by).abs() < 0.05 + by.abs() * 1.0e-3,
                        "{name} y0={y0} v0={v0} t={t}: closed {ay} stepped {by}"
                    );
                    assert!(
                        (av - bv).abs() < 0.5 + bv.abs() * 2.0e-3,
                        "{name} y0={y0} v0={v0} t={t}: closed v {av} stepped v {bv}"
                    );
                }
            }
        }
    }

    #[test]
    fn at_time_zero_it_is_where_it_was() {
        let s = Spring::new(0.3, 0.7);
        assert_eq!(s.eval(12.0, -3.0, 0.0), (12.0, -3.0));
    }

    #[test]
    fn a_critical_spring_never_crosses_its_target_from_rest() {
        let s = Spring::new(0.3, 1.0);
        let mut last = 100.0_f32;
        for i in 0..=200 {
            let (y, _) = s.eval(100.0, 0.0, i as f32 * 0.01);
            assert!(y >= -1.0e-3, "crossed at {i}: {y}");
            assert!(y <= last + 1.0e-3, "went backwards at {i}: {y} > {last}");
            last = y;
        }
    }

    /// The textbook overshoot of an under-damped step response is
    /// `exp(-pi * z / sqrt(1 - z^2))` of the distance travelled. It is what a
    /// person means by "a bit bouncy", so the numbers in the docs are checked.
    #[test]
    fn overshoot_matches_the_textbook_figure() {
        for &z in &[0.5_f32, 0.6, 0.8] {
            let s = Spring::new(0.4, z);
            let mut worst = 0.0_f32;
            for i in 0..=2000 {
                let (y, _) = s.eval(1.0, 0.0, i as f32 * 0.001);
                worst = worst.min(y); // displacement goes negative = past the target
            }
            let want = (-std::f32::consts::PI * z / (1.0 - z * z).sqrt()).exp();
            assert!((-worst - want).abs() < 0.01, "z={z}: overshoot {} want {want}", -worst);
        }
    }

    #[test]
    fn it_comes_to_rest() {
        for s in [Spring::new(0.2, 0.6), Spring::new(0.4, 1.0), Spring::new(0.3, 1.4)] {
            let (y, v) = s.eval(500.0, 800.0, 3.0);
            assert!(y.abs() < 1.0e-3 && v.abs() < 1.0e-2, "{y} {v}");
        }
    }
}
