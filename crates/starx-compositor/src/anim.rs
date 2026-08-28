//! Motion.
//!
//! Every animation here is derived from a timestamp and the current time, never
//! stepped frame by frame. A frame that arrives late produces the right value
//! for when it arrives rather than one frame's worth of progress, so nothing
//! drifts, nothing depends on the frame rate, and a dropped frame costs
//! smoothness instead of correctness.
//!
//! The state lives in each window's `user_data`, which is smithay's own place
//! for this — it is created on first sight and destroyed with the window, so
//! there is no table to keep in step with the window list.

use std::cell::Cell;
use std::time::{Duration, Instant};

use smithay::backend::renderer::gles::GlesTexture;
use smithay::utils::{Logical, Point, Size};

/// How long a window takes to appear.
pub const OPEN: Duration = Duration::from_millis(180);
/// How long a window takes to travel to a new position — a snap, a maximise.
pub const MOVE: Duration = Duration::from_millis(200);
/// How long the focus ring and shadow take to change over.
pub const FOCUS: Duration = Duration::from_millis(160);

/// How small a window starts before it grows into place. Subtle on purpose:
/// enough to read as arriving, not so much that it reads as zooming.
const OPEN_SCALE: f64 = 0.94;

/// Fast to start, settling at the end.
///
/// The alternative — linear — is what makes an animation look mechanical: real
/// motion decelerates, so the eye reads a constant rate as artificial.
pub fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// Symmetric ease, for things that travel between two settled states.
pub fn ease_in_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
    }
}

/// A multiplier on every duration here, from STARX_ANIM.
///
/// Set it above 1 to slow everything down. That is how these are tuned — 180ms
/// is too fast to judge by eye and far too fast to photograph — and on a
/// machine with no way to synthesise input it is the only way to see a frame
/// of an animation at all. Set it to 0 to turn motion off entirely.
fn speed() -> f32 {
    use std::sync::OnceLock;
    static SPEED: OnceLock<f32> = OnceLock::new();
    *SPEED.get_or_init(|| {
        std::env::var("STARX_ANIM")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|v| *v >= 0.0)
            .unwrap_or(1.0)
    })
}

/// Linear progress through a span, scaled by STARX_ANIM. 1.0 once it is over.
fn travel(start: Instant, now: Instant, span: Duration) -> f32 {
    let scaled = span.as_secs_f32() * speed();
    if scaled <= 0.0 {
        return 1.0;
    }
    (now.saturating_duration_since(start).as_secs_f32() / scaled).clamp(0.0, 1.0)
}

/// The same, eased.
fn progress(start: Instant, now: Instant, span: Duration) -> f32 {
    ease_out(travel(start, now, span))
}

/// What a window looks like this instant.
#[derive(Clone, Copy)]
pub struct Frame {
    pub alpha: f32,
    pub scale: f64,
    /// Where to draw it relative to where the Space says it is. Non-zero only
    /// while it is travelling.
    pub offset: Point<i32, Logical>,
    /// 0 unfocused, 1 focused, and the crossfade in between.
    pub focus: f32,
}

impl Frame {
    /// Whether this frame differs from a settled one, and so needs another.
    pub fn animating(&self) -> bool {
        self.alpha < 1.0
            || (self.scale - 1.0).abs() > 0.001
            || self.offset != Point::from((0, 0))
    }
}

/// Per-window animation state, kept in the window's user data.
///
/// Every field is a Cell because user_data hands out shared references, and
/// the alternative — a table in the compositor keyed by window — has to be
/// kept in step with windows appearing and disappearing. This cannot fall out
/// of step, because it is part of the window.
pub struct WinAnim {
    born: Cell<Option<Instant>>,
    /// Where it was before the current move, and when the move began.
    from: Cell<Option<(Point<i32, Logical>, Instant)>>,
    last_loc: Cell<Option<Point<i32, Logical>>>,
    /// When focus last changed, and what it changed to.
    focus_at: Cell<Option<Instant>>,
    focused: Cell<bool>,
    /// The most recent texture the window rendered from.
    ///
    /// Kept per frame rather than fetched when the window closes, because by
    /// the time a toplevel is destroyed the surface has usually gone with it
    /// and there is nothing left to read. A GlesTexture is refcounted, so this
    /// is a pointer copy per window per frame, and it is the only reason a
    /// closing window has anything to draw.
    last_texture: std::cell::RefCell<Option<GlesTexture>>,
    /// Where and how big it was, recorded with the texture.
    ///
    /// Queried at destruction it is all zeroes: geometry comes from the
    /// surface's committed state, and by then the surface is gone. That zero
    /// size silently failed the sanity check and skipped the whole animation.
    last_geometry: Cell<Option<(Point<i32, Logical>, Size<i32, Logical>, Point<i32, Logical>)>>,
}

impl Default for WinAnim {
    fn default() -> Self {
        Self {
            born: Cell::new(None),
            from: Cell::new(None),
            last_loc: Cell::new(None),
            focus_at: Cell::new(None),
            focused: Cell::new(false),
            last_texture: std::cell::RefCell::new(None),
            last_geometry: Cell::new(None),
        }
    }
}

impl WinAnim {
    /// Advance to `now` and report how the window should be drawn.
    ///
    /// `settle` skips the travel animation — used while a window is being
    /// dragged, where the position changes every frame and easing toward it
    /// would simply lag the pointer.
    pub fn frame(
        &self,
        now: Instant,
        loc: Point<i32, Logical>,
        focused: bool,
        settle: bool,
    ) -> Frame {
        let born = match self.born.get() {
            Some(b) => b,
            None => {
                self.born.set(Some(now));
                self.last_loc.set(Some(loc));
                self.focused.set(focused);
                self.focus_at.set(Some(now - FOCUS));
                now
            }
        };

        // --- appearing ---------------------------------------------------
        let t = progress(born, now, OPEN);
        let alpha = t;
        let scale = OPEN_SCALE + (1.0 - OPEN_SCALE) * t as f64;

        // --- travelling ---------------------------------------------------
        let previous = self.last_loc.get().unwrap_or(loc);
        if previous != loc {
            self.last_loc.set(Some(loc));
            if settle {
                self.from.set(None);
            } else {
                // Start from wherever it appears to be right now, not from the
                // old anchor: a move that interrupts another must not jump back.
                let carry = self
                    .from
                    .get()
                    .map(|(f, at)| {
                        let p = ease_out(travel(at, now, MOVE));
                        let dx = (f.x - previous.x) as f32 * (1.0 - p);
                        let dy = (f.y - previous.y) as f32 * (1.0 - p);
                        Point::from((previous.x + dx as i32, previous.y + dy as i32))
                    })
                    .unwrap_or(previous);
                self.from.set(Some((carry, now)));
            }
        }

        let offset = match self.from.get() {
            Some((from, at)) => {
                let p = ease_in_out(travel(at, now, MOVE));
                if p >= 1.0 {
                    self.from.set(None);
                    (0, 0).into()
                } else {
                    let dx = (from.x - loc.x) as f32 * (1.0 - p);
                    let dy = (from.y - loc.y) as f32 * (1.0 - p);
                    Point::from((dx as i32, dy as i32))
                }
            }
            None => (0, 0).into(),
        };

        // --- focus ---------------------------------------------------------
        if self.focused.get() != focused {
            self.focused.set(focused);
            self.focus_at.set(Some(now));
        }
        let fp = self
            .focus_at
            .get()
            .map(|at| progress(at, now, FOCUS))
            .unwrap_or(1.0);
        let focus = if focused { fp } else { 1.0 - fp };

        Frame { alpha, scale, offset, focus }
    }

    /// Note what this window is currently drawn from, and where.
    pub fn remember(
        &self,
        texture: GlesTexture,
        loc: Point<i32, Logical>,
        size: Size<i32, Logical>,
        offset: Point<i32, Logical>,
    ) {
        *self.last_texture.borrow_mut() = Some(texture);
        self.last_geometry.set(Some((loc, size, offset)));
    }

    /// The last frame seen, if the window ever rendered one.
    #[allow(clippy::type_complexity)]
    pub fn last_frame(
        &self,
    ) -> Option<(GlesTexture, Point<i32, Logical>, Size<i32, Logical>, Point<i32, Logical>)> {
        let texture = self.last_texture.borrow().clone()?;
        let (loc, size, offset) = self.last_geometry.get()?;
        Some((texture, loc, size, offset))
    }

    /// The same answer as `frame`, without recording anything.
    ///
    /// Used to ask "is anything still moving?" — a question that must not
    /// itself start an animation, which is exactly what `frame` would do the
    /// first time it saw a window.
    pub fn peek(&self, now: Instant, loc: Point<i32, Logical>, focused: bool) -> Frame {
        let Some(born) = self.born.get() else {
            // Never drawn, so it is about to appear: that counts as moving.
            return Frame { alpha: 0.0, scale: OPEN_SCALE, offset: (0, 0).into(), focus: 0.0 };
        };

        let t = progress(born, now, OPEN);
        let offset = match self.from.get() {
            Some((from, at)) => {
                let p = ease_in_out(travel(at, now, MOVE));
                let dx = (from.x - loc.x) as f32 * (1.0 - p);
                let dy = (from.y - loc.y) as f32 * (1.0 - p);
                Point::from((dx as i32, dy as i32))
            }
            None => (0, 0).into(),
        };
        // A pending focus change is motion too, even though it moves nothing.
        let fp = self.focus_at.get().map(|at| progress(at, now, FOCUS)).unwrap_or(1.0);
        let focus = if focused { fp } else { 1.0 - fp };
        let settling = self.focused.get() != focused || fp < 1.0;

        Frame {
            alpha: if settling { t.min(0.999) } else { t },
            scale: OPEN_SCALE + (1.0 - OPEN_SCALE) * t as f64,
            offset,
            focus,
        }
    }
}

/// How long a window takes to disappear.
///
/// Shorter than opening: a window on its way out is no longer information, and
/// waiting for it reads as the system being slow rather than as polish.
pub const CLOSE: Duration = Duration::from_millis(140);

/// How far a closing window shrinks before it is gone.
const CLOSE_SCALE: f64 = 0.90;

/// A window that has been destroyed but is still on screen.
pub struct Ghost {
    pub texture: GlesTexture,
    pub id: smithay::backend::renderer::element::Id,
    pub loc: Point<i32, Logical>,
    pub size: Size<i32, Logical>,
    /// The window's geometry offset — the invisible margin a client keeps
    /// outside its visible rectangle, which has to come back off to draw the
    /// texture where the window actually was.
    pub offset: Point<i32, Logical>,
    pub born: Instant,
}

impl Ghost {
    pub fn alive(&self) -> bool {
        travel(self.born, Instant::now(), CLOSE) < 1.0
    }

    pub fn frame(&self, now: Instant) -> Frame {
        let t = ease_out(travel(self.born, now, CLOSE));
        Frame {
            alpha: 1.0 - t,
            scale: 1.0 - (1.0 - CLOSE_SCALE) * t as f64,
            offset: (0, 0).into(),
            focus: 0.0,
        }
    }
}
