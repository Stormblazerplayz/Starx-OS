//! The named feelings: every duration and spring the desktop uses, in one table.
//!
//! Nothing elsewhere should contain a bare `0.25` that means "how long a panel
//! takes". If a number is worth tuning it is worth a name here, so tuning the
//! desktop's character is an edit to one file and not a search.
//!
//! A spring is `(response, damping)`: see `spring.rs`.

use crate::curve::{self, Bezier};
use crate::spring::Spring;

// ---------------------------------------------------------------- springs

/// Pointer feedback: a tile lighting under the pointer, a button pressing in, a
/// highlight sliding between rows. Quick and never overshoots -- a hover that
/// wobbled would be a hover that could not make up its mind.
pub const SNAP: Spring = Spring::new(0.17, 1.0);

/// Things that glide somewhere else and stop: a window snapping to a half, the
/// bar making room for a chip, a workspace arriving. Critically damped, so it
/// arrives as fast as it can without ever overshooting.
pub const GLIDE: Spring = Spring::new(0.36, 1.0);

/// Things that *arrive*: a window or a panel opening. A hair under-damped, so
/// it lands with the smallest overshoot -- about two percent, enough to feel
/// placed and not enough to feel like a toy.
pub const POP: Spring = Spring::new(0.40, 0.80);

/// The one place the desktop is allowed to be playful: a launcher hopping while
/// its program starts, a switch knob, the dot on a bell. Roughly ten percent
/// overshoot. Use it for small things; a whole window doing this is seasick.
pub const BOUNCE: Spring = Spring::new(0.42, 0.56);

/// How close a position counts as arrived, in pixels.
pub const EPS_PX: f32 = 0.02;
/// How close a 0..1 value (opacity, scale, a mix) counts as arrived.
pub const EPS_UNIT: f32 = 0.0008;

// --------------------------------------------------------------- durations
//
// For fades and anything else that is a timed curve rather than a spring.
// In seconds. Entrances are longer than exits, on purpose (see lib.rs).

/// A window's opacity coming up as it opens.
pub const WINDOW_FADE_IN: f32 = 0.16;
/// A window leaving. Short: it is already gone as far as anyone cares.
pub const WINDOW_CLOSE: f32 = 0.20;
/// A window flying into its bar chip, or back out of it.
pub const WINDOW_MINIMISE: f32 = 0.30;
/// Switching workspace.
pub const WORKSPACE: f32 = 0.42;
/// The overview opening or closing.
pub const OVERVIEW: f32 = 0.36;
/// Shadow and focus ring changing over between two windows.
pub const FOCUS: f32 = 0.18;
/// The wallpaper changing.
pub const WALLPAPER: f32 = 0.55;
/// The desktop coming up out of black after login or unlock.
pub const REVEAL: f32 = 0.55;
/// The lock screen fading in over black.
pub const LOCK_IN: f32 = 0.28;

/// A panel (menu, calendar, centre, settings) opening.
pub const PANEL_IN: f32 = 0.24;
/// A panel closing.
pub const PANEL_OUT: f32 = 0.13;
/// A toast sliding in.
pub const TOAST_IN: f32 = 0.30;
/// A toast leaving.
pub const TOAST_OUT: f32 = 0.20;

/// How far apart, in seconds, the items of a list start arriving.
pub const CASCADE: f32 = 0.022;

// ------------------------------------------------------------------ curves

/// Arrivals.
pub const ARRIVE: Bezier = curve::OUT;
/// Departures.
pub const DEPART: Bezier = curve::IN;
/// The big gestures: the overview, a panel's long tail.
pub const SWEEP: Bezier = curve::OUT_EXPO;
/// Crossing the whole screen: a workspace arriving and the one it replaces
/// leaving. Not `SWEEP` -- see `curve::CROSS` for what that did on frame one.
pub const SLIDE: Bezier = curve::CROSS;
