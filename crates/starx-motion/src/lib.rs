//! Starx motion: one feel for the whole desktop.
//!
//! The compositor moves windows and the shell moves panels, chips and cards,
//! and they are separate programs. Before this crate each had its own easing
//! function, its own durations and its own copy of the `STARX_ANIM` switch, so
//! the two halves of one desktop were tuned by two different people on two
//! different afternoons. They agree now because they cannot disagree: this is the
//! only place a curve, a spring or a duration is defined.
//!
//! # The rules everything follows
//!
//! 1. **Derived from the clock, never stepped.** An animation is a function of
//!    when it started and what time it is. A late frame draws the right place
//!    for the time it arrived; nothing drifts and nothing depends on the frame
//!    rate. (`Chase` and `Tween` take `now`; none of them keeps a running total.)
//! 2. **Interruptible.** Anything can be redirected at any moment and carries on
//!    from where it is. Things that move use springs, which keep their velocity
//!    through a redirect; things that fade use curves, which have none to keep.
//! 3. **Arrive slowly, leave quickly.** What is coming in takes a few hundred
//!    milliseconds and lands softly; what is going out takes about half that,
//!    because it is no longer information and waiting for it reads as lag.
//! 4. **Exactly arrived.** A value that has settled is *exactly* its target, so
//!    the compositor can tell the screen has stopped changing and stop drawing.
//!    An idle desktop costs nothing, and that is not negotiable
//!    (`DESIGN.md`, idle budget).
//! 5. **One switch.** `STARX_ANIM=<x>` stretches every duration by `x` (0 turns
//!    motion off). It is how any of this is tuned by eye -- 180 ms is far too
//!    fast to judge, let alone photograph -- and it is the "reduce motion"
//!    setting.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

pub mod chase;
pub mod curve;
pub mod feel;
pub mod spring;

pub use chase::{Chase, Tween};
pub use curve::Bezier;
pub use spring::Spring;

/// Not read yet. A NaN bit pattern, which no accepted setting can produce.
const UNSET: u32 = u32::MAX;
static SPEED: AtomicU32 = AtomicU32::new(UNSET);

/// How much slower than real every animation runs: 1 is normal, 4 is four times
/// slower, 0 means motion is off and everything is already where it is going.
///
/// Read from `STARX_ANIM` once. An unparseable or negative value is ignored
/// rather than obeyed, because a typo in an environment variable should not be
/// able to switch the desktop's motion off.
pub fn speed() -> f32 {
    let bits = SPEED.load(Ordering::Relaxed);
    if bits != UNSET {
        return f32::from_bits(bits);
    }
    let v = std::env::var("STARX_ANIM")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(1.0);
    SPEED.store(v.to_bits(), Ordering::Relaxed);
    v
}

/// Set the speed from code. For the tools that render a frame at a chosen time
/// (contact sheets, tests) rather than waiting for the wall clock.
pub fn set_speed(v: f32) {
    let v = if v.is_finite() && v >= 0.0 { v } else { 1.0 };
    SPEED.store(v.to_bits(), Ordering::Relaxed);
}

/// Whether motion is switched off.
pub fn off() -> bool {
    speed() <= 0.0
}

/// Seconds of *animation* time between two instants: real time divided by
/// `speed`, infinite when motion is off.
pub fn elapsed(since: Instant, now: Instant) -> f32 {
    let s = speed();
    if s <= 0.0 {
        return f32::INFINITY;
    }
    now.saturating_duration_since(since).as_secs_f32() / s
}

/// How far through a span of `secs` it is, 0..=1, honouring `speed`.
pub fn progress(since: Instant, now: Instant, secs: f32) -> f32 {
    if secs <= 0.0 {
        return 1.0;
    }
    (elapsed(since, now) / secs).clamp(0.0, 1.0)
}

/// Progress of the `index`-th item in a cascade: each starts `step` seconds
/// after the one before, and takes `secs` to arrive.
///
/// For lists that should fill in rather than appear all at once. Keep the step
/// small -- a few hundredths of a second -- or a long list takes longer to
/// arrive than anyone will wait.
pub fn staggered(since: Instant, now: Instant, index: usize, step: f32, secs: f32) -> f32 {
    if secs <= 0.0 {
        return 1.0;
    }
    ((elapsed(since, now) - index as f32 * step) / secs).clamp(0.0, 1.0)
}

/// A decaying wobble: `e^(-decay * t) * sin(2 pi * hz * t)`. Zero at the start
/// and the end, so it can be added to a position without a jump -- a rejected
/// password shaking the field, a bell swinging.
pub fn wobble(t: f32, hz: f32, decay: f32) -> f32 {
    if t <= 0.0 {
        return 0.0;
    }
    (-decay * t).exp() * (std::f32::consts::TAU * hz * t).sin()
}

/// Linear interpolation. Everything that blends two numbers does it here so a
/// rounding choice is made once.
pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn progress_is_clamped_and_a_zero_span_is_already_over() {
        let t0 = Instant::now();
        assert_eq!(progress(t0, t0 + Duration::from_secs(9), 0.0), 1.0);
        assert_eq!(progress(t0, t0, 0.5), 0.0);
        assert_eq!(progress(t0, t0 + Duration::from_secs(9), 0.5), 1.0);
        // A clock that has gone backwards is "not started", not a panic.
        assert_eq!(progress(t0 + Duration::from_secs(5), t0, 0.5), 0.0);
    }

    #[test]
    fn a_cascade_starts_each_item_later_and_finishes_them_all() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        // At 50 ms the first item is under way and the fourth has not started.
        assert!(staggered(t0, at(50), 0, 0.04, 0.2) > 0.0);
        assert_eq!(staggered(t0, at(50), 4, 0.04, 0.2), 0.0);
        for i in 0..8 {
            assert_eq!(staggered(t0, at(2000), i, 0.04, 0.2), 1.0);
        }
    }

    #[test]
    fn a_wobble_starts_and_ends_at_rest() {
        assert_eq!(wobble(0.0, 5.0, 8.0), 0.0);
        assert!(wobble(2.0, 5.0, 8.0).abs() < 1.0e-6);
        let peak = (1..200).map(|i| wobble(i as f32 * 0.002, 5.0, 8.0).abs()).fold(0.0, f32::max);
        assert!(peak > 0.3, "{peak}");
    }
}
