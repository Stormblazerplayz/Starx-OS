//! Motion for windows.
//!
//! Everything here is derived from a clock, never stepped frame by frame (that
//! rule, and the springs and curves it is built from, live in `starx-motion`,
//! which the shell shares -- one feel for the whole desktop). A frame that
//! arrives late draws the right place for when it arrives, so nothing drifts,
//! nothing depends on the frame rate, and a dropped frame costs smoothness
//! instead of correctness.
//!
//! The state lives in each window's `user_data`, which is smithay's own place
//! for this: it is created on first sight and destroyed with the window, so
//! there is no table to keep in step with the window list.
//!
//! # One idea: a window is drawn into a rectangle
//!
//! The Space says where a window *is* -- its live rectangle. Everything below is
//! about where it is *drawn*, which is a different rectangle that chases the
//! first one and is then adjusted for whatever else is going on:
//!
//! ```text
//!   live rect ──spring──▶ displayed rect ──open/pop/lift──▶ ──slide──▶ ──overview──▶ drawn
//! ```
//!
//! Each stage is a function of the rectangle before it, so effects compose
//! without knowing about each other, and the renderer needs only one thing: a
//! `Warp` that maps the live rectangle onto the drawn one (see `warp.rs`).
//!
//! The spring that chases the live rectangle is why interruption is free. Drag a
//! window out of a snap and it follows the pointer; let go and it settles; snap
//! it again in the middle of settling and it bends toward the new place at the
//! speed it already has. Nothing restarts and nothing jumps.

use std::cell::{Cell, RefCell};
use std::time::Instant;

use smithay::backend::renderer::gles::GlesTexture;
use smithay::utils::{Logical, Point, Size};
use starx_motion::{curve, feel, lerp, progress, Bezier, Chase, Spring, Tween};

// ------------------------------------------------------------------ geometry

/// A rectangle in logical pixels, in floats: a window mid-flight is not on the
/// pixel grid, and rounding it to one every stage would add up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rectf {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rectf {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn from_logical(loc: Point<i32, Logical>, size: Size<i32, Logical>) -> Self {
        Self::new(loc.x as f32, loc.y as f32, size.w as f32, size.h as f32)
    }

    pub fn has_area(&self) -> bool {
        self.w > 0.0 && self.h > 0.0
    }

    /// The same rectangle scaled about its own centre.
    pub fn grown(&self, s: f32) -> Self {
        let (w, h) = (self.w * s, self.h * s);
        Self::new(self.x + (self.w - w) * 0.5, self.y + (self.h - h) * 0.5, w, h)
    }

    pub fn moved(&self, dx: f32, dy: f32) -> Self {
        Self::new(self.x + dx, self.y + dy, self.w, self.h)
    }

    /// Straight interpolation of position and size. Not a homothety: the corner
    /// and the size travel independently, which is what lets one rectangle
    /// become a differently-shaped one (a window into its chip).
    pub fn lerp(a: &Self, b: &Self, t: f32) -> Self {
        Self::new(lerp(a.x, b.x, t), lerp(a.y, b.y, t), lerp(a.w, b.w, t), lerp(a.h, b.h, t))
    }

    #[allow(dead_code)]
    pub fn centre(&self) -> (f32, f32) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }
}

// ------------------------------------------------------------------- feel
//
// The numbers specific to windows. Anything that is a general property of the
// desktop's motion (how fast a panel opens, how much a spring overshoots) is in
// `starx_motion::feel`; these are only how far a window moves while doing it.

/// How small a window starts before it grows into place. Enough to read as
/// arriving, not so much that it reads as zooming.
const OPEN_FROM: f32 = 0.90;
/// How far below its place it starts, so it rises as it opens.
const OPEN_RISE: f32 = 14.0;

/// How far a closing window shrinks.
const CLOSE_TO: f32 = 0.94;
/// How far a closing window sinks.
const CLOSE_DROP: f32 = 10.0;

/// A window picked up for a drag grows by this much, and its shadow with it.
const LIFT_SCALE: f32 = 0.014;
/// The swell when a window takes focus. A touch, not a pulse.
const POP_KICK: f32 = 0.55;
/// The overview's selected tile is drawn this much bigger than the others.
const HOT_SCALE: f32 = 0.04;

/// How long after the compositor asks a window to change shape the window's own
/// size changes are animated too. The client answers a configure when it
/// likes -- a few milliseconds, or a second for a heavy one -- and the answer
/// is what changes the live rectangle. Outside this window a size change is the
/// client's own business (a terminal re-flowing, a dialog growing) and is shown
/// as it happens rather than smoothed over.
const MORPH_WINDOW_MS: u128 = 900;

/// The spring a window's displayed rectangle follows its live one on.
const FOLLOW: Spring = feel::GLIDE;
/// Focus ring and shadow changing over.
const FOCUS_SPRING: Spring = Spring::new(0.22, 1.0);
/// The swell on gaining focus: under-damped, so it comes back through zero.
const POP_SPRING: Spring = Spring::new(0.30, 0.62);
/// Being picked up and put down. A little give on landing.
const LIFT_SPRING: Spring = Spring::new(0.26, 0.68);

// ------------------------------------------------------------------- frame

/// What a window looks like this instant.
#[derive(Clone, Copy, Debug)]
pub struct Frame {
    /// Where and how big to draw it, in logical pixels.
    pub rect: Rectf,
    pub alpha: f32,
    /// 0 unfocused, 1 focused, and the crossfade in between.
    pub focus: f32,
    /// 0 resting on the desktop, 1 picked up.
    pub lift: f32,
}

/// Where a window sits in the overview and how far in the overview is.
#[derive(Clone, Copy, Debug)]
pub struct TileCtx {
    pub rect: Rectf,
    /// 0 is the desktop as it was, 1 is the overview, in between is the flight.
    pub p: f32,
    pub selected: bool,
}

/// What the compositor knows about a window this frame that the window does not.
#[derive(Clone, Copy, Debug)]
pub struct Ctx {
    pub focused: bool,
    /// Being carried by the pointer. Its position follows exactly instead of
    /// being smoothed: easing toward a target that moves every frame is just a
    /// lag behind the hand.
    pub dragging: bool,
    pub screen: (f32, f32),
    pub tile: Option<TileCtx>,
}

struct State {
    born: Option<Instant>,
    /// Where the opening grows from, when it is not the window's own middle:
    /// the chip it was minimised into.
    from: Option<Rectf>,
    /// The live rectangle as last drawn, so a change can be noticed.
    seen: Rectf,
    /// Displayed x, y, width, height, each a spring.
    disp: [Chase; 4],
    /// When the compositor last asked this window to change shape on purpose.
    morph_at: Option<Instant>,
    focused: bool,
    focus: Chase,
    open: Chase,
    fade: Tween,
    pop: Chase,
    lift: Chase,
    hot: Chase,
    /// Arriving from another workspace: when, and from which side (+1 right).
    slide: Option<(Instant, f32)>,
    /// What was last drawn, for the ghost left behind if the window goes.
    shown: Rectf,
}

/// Per-window animation state, kept in the window's user data.
///
/// A `RefCell` rather than a field of `Cell`s: user_data hands out shared
/// references, `frame` is the only writer, and it is called from one place on
/// one thread, so the borrow is never contended -- and one cell is one place to
/// look.
pub struct WinAnim {
    st: RefCell<Option<State>>,
    /// The most recent texture the window rendered from.
    ///
    /// Kept per frame rather than fetched when the window closes, because by
    /// the time a toplevel is destroyed the surface has usually gone with it
    /// and there is nothing left to read. A GlesTexture is refcounted, so this
    /// is a pointer copy per window per frame, and it is the only reason a
    /// closing window has anything to draw.
    last_texture: RefCell<Option<GlesTexture>>,
    /// How far in from the texture's edge the window's visible rectangle
    /// starts: the invisible margin a client keeps for its own shadows.
    ///
    /// Queried at destruction it is all zeroes: geometry comes from the
    /// surface's committed state, and by then the surface is gone. That zero
    /// size once silently failed a sanity check and skipped the whole close
    /// animation, so it is recorded with the texture while both still exist.
    last_margin: Cell<Point<i32, Logical>>,
    last_size: Cell<Size<i32, Logical>>,
    /// Set by the compositor when it changes the shape of this window on
    /// purpose; consumed by the next `frame`.
    morph_pending: Cell<Option<Instant>>,
    arrive: Cell<Option<(Instant, Option<Rectf>)>>,
    slide: Cell<Option<(Instant, f32)>>,
}

impl Default for WinAnim {
    fn default() -> Self {
        Self {
            st: RefCell::new(None),
            last_texture: RefCell::new(None),
            last_margin: Cell::new((0, 0).into()),
            last_size: Cell::new((0, 0).into()),
            morph_pending: Cell::new(None),
            arrive: Cell::new(None),
            slide: Cell::new(None),
        }
    }
}

impl State {
    fn begin(now: Instant, live: Rectf) -> Self {
        let mut open = Chase::at_rest(now, 0.0, feel::POP, feel::EPS_UNIT);
        open.set(now, 1.0);
        let mut fade = Tween::at_rest(now, 0.0, feel::WINDOW_FADE_IN, feel::ARRIVE);
        fade.set(now, 1.0);
        Self {
            born: Some(now),
            from: None,
            seen: live,
            disp: [
                Chase::at_rest(now, live.x, FOLLOW, feel::EPS_PX),
                Chase::at_rest(now, live.y, FOLLOW, feel::EPS_PX),
                Chase::at_rest(now, live.w, FOLLOW, feel::EPS_PX),
                Chase::at_rest(now, live.h, FOLLOW, feel::EPS_PX),
            ],
            morph_at: None,
            focused: false,
            focus: Chase::at_rest(now, 0.0, FOCUS_SPRING, feel::EPS_UNIT),
            open,
            fade,
            pop: Chase::at_rest(now, 0.0, POP_SPRING, feel::EPS_UNIT),
            lift: Chase::at_rest(now, 0.0, LIFT_SPRING, feel::EPS_UNIT),
            hot: Chase::at_rest(now, 0.0, feel::SNAP, feel::EPS_UNIT),
            slide: None,
            shown: live,
        }
    }

    fn displayed(&self, now: Instant) -> Rectf {
        Rectf::new(
            self.disp[0].get(now),
            self.disp[1].get(now),
            self.disp[2].get(now),
            self.disp[3].get(now),
        )
    }
}

impl WinAnim {
    /// The compositor is changing this window's shape on purpose -- a snap, a
    /// maximise, a restore -- so the size changes that follow are animated.
    pub fn morph(&self, now: Instant) {
        self.morph_pending.set(Some(now));
    }

    /// Grow into place from `from` (the chip it was minimised into) instead of
    /// from its own middle.
    pub fn arrive_from(&self, now: Instant, from: Option<Rectf>) {
        self.arrive.set(Some((now, from)));
    }

    /// Slide in from one side, because the workspace it is on just came to the
    /// screen. `dir` is +1 when the desktop moved to the right, so this arrives
    /// from the right.
    pub fn slide_in(&self, now: Instant, dir: f32) {
        self.slide.set(Some((now, dir)));
    }

    /// Advance to `now` and report how the window should be drawn.
    pub fn frame(&self, now: Instant, live: Rectf, cx: &Ctx) -> Frame {
        // A window that has not committed anything yet has no size and nothing
        // to show. Its arrival waits for its first picture: starting the clock
        // at the moment the window is mapped meant a slow program spent its
        // whole opening animation drawing nothing and then simply appeared.
        if !live.has_area() {
            return Frame { rect: live, alpha: 0.0, focus: 0.0, lift: 0.0 };
        }
        let mut guard = self.st.borrow_mut();
        let st = guard.get_or_insert_with(|| State::begin(now, live));

        // ---- requests made by the compositor since the last frame ---------
        if let Some(at) = self.morph_pending.take() {
            st.morph_at = Some(at);
        }
        if let Some((at, from)) = self.arrive.take() {
            st.born = Some(at);
            st.from = from;
            st.open.jump(at, 0.0);
            st.open.set(at, 1.0);
            st.fade.jump(at, 0.0);
            st.fade.set(at, 1.0);
            st.disp[0].jump(at, live.x);
            st.disp[1].jump(at, live.y);
            st.disp[2].jump(at, live.w);
            st.disp[3].jump(at, live.h);
            st.seen = live;
        }
        if let Some(s) = self.slide.take() {
            st.slide = Some(s);
        }

        // ---- following the live rectangle ---------------------------------
        if live != st.seen {
            if cx.dragging {
                // The hand is the position: easing toward a target that moves
                // every frame is only a lag behind it.
                st.disp[0].jump(now, live.x);
                st.disp[1].jump(now, live.y);
            } else {
                st.disp[0].set(now, live.x);
                st.disp[1].set(now, live.y);
            }
            // The size is its own question, and still a spring while dragging:
            // a window pulled out of a snap pops back to the size it had, under
            // the hand, instead of being that size on the very next frame.
            let deliberate = st
                .morph_at
                .is_some_and(|m| now.saturating_duration_since(m).as_millis() < MORPH_WINDOW_MS);
            if deliberate {
                st.disp[2].set(now, live.w);
                st.disp[3].set(now, live.h);
            } else {
                st.disp[2].jump(now, live.w);
                st.disp[3].jump(now, live.h);
            }
            st.seen = live;
        }

        // ---- focus, lift, overview emphasis -------------------------------
        if st.focused != cx.focused {
            st.focused = cx.focused;
            st.focus.set(now, if cx.focused { 1.0 } else { 0.0 });
            // A swell on gaining focus -- but not for a window that is still
            // arriving, which has its own motion and does not need a second.
            if cx.focused && st.open.settled(now) {
                st.pop.kick(now, POP_KICK);
            }
        }
        st.lift.set(now, if cx.dragging { 1.0 } else { 0.0 });
        st.hot.set(now, if cx.tile.is_some_and(|t| t.selected) { 1.0 } else { 0.0 });

        // ---- composing -----------------------------------------------------
        let base = st.displayed(now);

        // Opening: from a smaller, lower rectangle (or from a chip) to the
        // window's own. The spring overshoots by a hair, so it lands placed.
        let o = st.open.get(now);
        let mut rect = match st.from {
            Some(from) => Rectf::lerp(&from, &base, o),
            None => {
                let start = base.grown(OPEN_FROM).moved(0.0, OPEN_RISE);
                Rectf::lerp(&start, &base, o)
            }
        };
        if st.open.settled(now) {
            st.from = None;
        }
        let mut alpha = st.fade.get(now);

        // Swell and lift, about the middle.
        let lift = st.lift.get(now);
        rect = rect.grown(1.0 + st.pop.get(now) * 0.02 + LIFT_SCALE * lift);

        // Arriving from another workspace.
        if let Some((since, dir)) = st.slide {
            let p = feel::SLIDE.at(progress(since, now, feel::WORKSPACE));
            if p >= 1.0 {
                st.slide = None;
            } else {
                rect.x += dir * cx.screen.0 * (1.0 - p);
                alpha *= lerp(0.5, 1.0, p);
            }
        }

        // The overview: fly toward the tile, and the selected one swells.
        if let Some(t) = cx.tile {
            let hot = st.hot.get(now);
            let target = t.rect.grown(1.0 + HOT_SCALE * hot);
            rect = Rectf::lerp(&rect, &target, t.p);
        }

        st.shown = rect;
        Frame { rect, alpha: alpha.clamp(0.0, 1.0), focus: st.focus.get(now).clamp(0.0, 1.0), lift }
    }

    /// Whether anything about this window is still moving, and so needs another
    /// frame. Read-only: asking must not itself start an animation, which is
    /// exactly what `frame` would do the first time it saw a window.
    pub fn busy(&self, now: Instant, live: Rectf, focused: bool) -> bool {
        if !live.has_area() {
            return false;
        }
        let guard = self.st.borrow();
        let Some(st) = guard.as_ref() else {
            // Never drawn, so it is about to appear: that counts as moving.
            return true;
        };
        live != st.seen
            || focused != st.focused
            || self.morph_pending.get().is_some()
            || self.arrive.get().is_some()
            || self.slide.get().is_some()
            || st.slide.is_some()
            || !st.open.settled(now)
            || !st.fade.done(now)
            || !st.focus.settled(now)
            || !st.pop.settled(now)
            || !st.lift.settled(now)
            || !st.hot.settled(now)
            || st.disp.iter().any(|c| !c.settled(now))
    }

    /// Note what this window is currently drawn from.
    pub fn remember(&self, texture: GlesTexture, margin: Point<i32, Logical>, size: Size<i32, Logical>) {
        *self.last_texture.borrow_mut() = Some(texture);
        self.last_margin.set(margin);
        self.last_size.set(size);
    }

    /// Everything a ghost needs, if the window ever drew a picture.
    pub fn leaving(&self) -> Option<(GlesTexture, Rectf, Point<i32, Logical>, Size<i32, Logical>)> {
        let texture = self.last_texture.borrow().clone()?;
        let shown = self.st.borrow().as_ref()?.shown;
        Some((texture, shown, self.last_margin.get(), self.last_size.get()))
    }
}

// ------------------------------------------------------------------- ghosts

/// How a window leaves the screen.
#[derive(Clone, Copy, Debug)]
pub enum Leave {
    /// Destroyed: shrinks a little, sinks, fades.
    Close,
    /// Its workspace left the screen. `dir` is +1 when the desktop went right,
    /// so this exits to the left.
    Slide(f32),
    /// Minimised: flies into the rectangle it has in the bar.
    Minimise(Rectf),
    /// A shell panel whose surface has been destroyed: the way it arrived,
    /// backwards.
    Panel(PanelStyle),
}

/// A window that has gone from the Space but is still on screen.
///
/// The animation is a separate value from the pixels so it can be checked
/// without a GPU: `Motion::frame` is a function of a clock and nothing else.
#[derive(Clone, Copy, Debug)]
pub struct Motion {
    pub from: Rectf,
    pub born: Instant,
    pub kind: Leave,
    pub screen_w: f32,
}

impl Motion {
    fn secs(&self) -> f32 {
        match self.kind {
            Leave::Close => feel::WINDOW_CLOSE,
            Leave::Slide(_) => feel::WORKSPACE,
            Leave::Minimise(_) => feel::WINDOW_MINIMISE,
            Leave::Panel(s) => s.exit.unwrap_or(0.0),
        }
    }

    pub fn alive(&self, now: Instant) -> bool {
        progress(self.born, now, self.secs()) < 1.0
    }

    pub fn frame(&self, now: Instant) -> Frame {
        let t = progress(self.born, now, self.secs());
        let (rect, alpha) = match self.kind {
            Leave::Close => {
                let p = feel::DEPART.at(t);
                let r = self.from.grown(lerp(1.0, CLOSE_TO, p)).moved(0.0, CLOSE_DROP * p);
                // The fade runs ahead of the shrink: by the time the window has
                // visibly gone smaller it is already mostly not there.
                (r, 1.0 - curve::IN_OUT.at(t))
            }
            Leave::Slide(dir) => {
                let p = feel::SLIDE.at(t);
                let r = self.from.moved(-dir * self.screen_w * p, 0.0);
                (r, lerp(1.0, 0.5, p))
            }
            Leave::Minimise(to) => {
                // Position and size travel on a curve that leaves slowly and
                // arrives slowly; the fade holds off until the last third, so
                // the window is visibly *going* somewhere before it thins out.
                let p = MINIMISE.at(t);
                let r = Rectf::lerp(&self.from, &to, p);
                (r, 1.0 - curve::IN.at(((t - 0.35) / 0.65).clamp(0.0, 1.0)))
            }
            Leave::Panel(style) => {
                // Back into the pose it arrived from, on the departing curve.
                let p = feel::DEPART.at(t);
                let r = Rectf::lerp(&self.from, &style.tucked(&self.from), p);
                (r, 1.0 - curve::IN_OUT.at(t))
            }
        };
        Frame { rect, alpha: alpha.clamp(0.0, 1.0), focus: 0.0, lift: 0.0 }
    }
}

/// Into the chip: a gentle start, then gathering speed, then a soft landing.
const MINIMISE: Bezier = Bezier::new(0.5, 0.0, 0.2, 1.0);

/// A window that has been destroyed (or minimised, or moved to another
/// workspace) but is still on screen, drawn from the last picture it made.
pub struct Ghost {
    pub texture: GlesTexture,
    pub id: smithay::backend::renderer::element::Id,
    pub shadow_ids: [smithay::backend::renderer::element::Id; 9],
    /// The window's visible size, which is what its shadow was generated for.
    pub size: Size<i32, Logical>,
    /// How far in from the texture's edge the visible window starts.
    pub margin: Point<i32, Logical>,
    pub motion: Motion,
}

impl Ghost {
    pub fn alive(&self) -> bool {
        self.motion.alive(Instant::now())
    }

    /// Whether this is a shell panel rather than a window. Panels carry their
    /// own rounded corners and shadow in the picture the shell drew, so the
    /// compositor adds neither.
    pub fn is_panel(&self) -> bool {
        matches!(self.motion.kind, Leave::Panel(_))
    }
}

// ------------------------------------------------------------------- panels
//
// The start menu, the calendar, the notification centre, Settings and the
// toast stack are layer surfaces the shell draws. The shell used to animate
// them itself: every frame of a panel opening it re-rasterised the whole thing
// -- a 900x600 pane of glass, text and icons -- and copied it into a buffer,
// and a machine that could not do that sixty times a second showed the panel
// arriving in jerks. The shell now draws a panel once and the compositor does
// the arriving, from the finished picture: moving a texture costs the same
// whatever is on it, and the compositor is already the thing that decides when
// the next frame is due, so the motion is paced by the same clock as
// everything else on the screen and cannot be starved by the shell.

/// How one kind of layer surface arrives and leaves.
#[derive(Clone, Copy, Debug)]
pub struct PanelStyle {
    /// The point it grows out of and shrinks back into, as a fraction of its
    /// own size: (0.5, 1.0) is the middle of its bottom edge, which is where the
    /// start menu sits just above the bar.
    pub anchor: (f32, f32),
    /// How small it starts, as a fraction of itself.
    pub from_scale: f32,
    /// How far from its place it starts, in pixels, after the scaling.
    pub from_offset: (f32, f32),
    pub spring: Spring,
    /// How long its opacity takes to come up.
    pub fade: f32,
    /// How long it takes to leave, or `None` to simply vanish.
    pub exit: Option<f32>,
}

impl PanelStyle {
    /// The rectangle it starts from (and goes back to): scaled about its
    /// anchor, then moved.
    pub fn tucked(&self, rect: &Rectf) -> Rectf {
        let (ax, ay) = (rect.x + rect.w * self.anchor.0, rect.y + rect.h * self.anchor.1);
        let s = self.from_scale;
        Rectf::new(
            ax + (rect.x - ax) * s + self.from_offset.0,
            ay + (rect.y - ay) * s + self.from_offset.1,
            rect.w * s,
            rect.h * s,
        )
    }
}

/// What the compositor does with a layer surface of this namespace, or `None`
/// to leave it exactly as it is (the notification island, anything unknown).
pub fn panel_style(namespace: &str) -> Option<PanelStyle> {
    const PANEL: Spring = Spring::new(0.34, 0.80);
    let menu = |scale: f32, rise: f32| PanelStyle {
        anchor: (0.5, 1.0),
        from_scale: scale,
        from_offset: (0.0, rise),
        spring: PANEL,
        fade: 0.14,
        exit: Some(0.15),
    };
    let centred = PanelStyle {
        anchor: (0.5, 0.5),
        from_scale: 0.95,
        from_offset: (0.0, 14.0),
        spring: PANEL,
        fade: 0.16,
        exit: Some(0.15),
    };
    Some(match namespace {
        // Rises out of the bar it belongs to.
        "starx-menu" => menu(0.93, 24.0),
        "starx-calendar" => menu(0.95, 18.0),
        // Slides in from the right edge it is anchored to.
        "starx-centre" => PanelStyle {
            anchor: (1.0, 0.0),
            from_scale: 0.97,
            from_offset: (44.0, 0.0),
            spring: PANEL,
            fade: 0.16,
            exit: Some(0.16),
        },
        "starx-settings" | "starx-assistant" => centred,
        // The card behind Alt+Tab is up for as long as a key is held and names
        // windows that have been raised by the time it goes, so it arrives
        // quickly and does not linger on the way out.
        "starx-switcher" => PanelStyle {
            anchor: (0.5, 0.5),
            from_scale: 0.97,
            from_offset: (0.0, 0.0),
            spring: Spring::new(0.24, 0.9),
            fade: 0.09,
            exit: None,
        },
        // Cards arrive from the right and leave to it.
        "starx-notify" => PanelStyle {
            anchor: (1.0, 0.0),
            from_scale: 1.0,
            from_offset: (70.0, 0.0),
            spring: Spring::new(0.32, 0.86),
            fade: 0.18,
            exit: Some(0.20),
        },
        // The bar, once: rising into place when the session starts. It is never
        // destroyed, so it never leaves.
        "starx-bar" => PanelStyle {
            anchor: (0.5, 1.0),
            from_scale: 1.0,
            from_offset: (0.0, 46.0),
            spring: Spring::new(0.50, 0.82),
            fade: 0.40,
            exit: None,
        },
        _ => return None,
    })
}

struct PanelState {
    open: Chase,
    fade: Tween,
    seen: Rectf,
    shown: Rectf,
}

/// Per-surface animation state for a layer surface, kept in its user data.
pub struct LayerAnim {
    st: RefCell<Option<PanelState>>,
    last_texture: RefCell<Option<GlesTexture>>,
}

impl Default for LayerAnim {
    fn default() -> Self {
        Self { st: RefCell::new(None), last_texture: RefCell::new(None) }
    }
}

impl LayerAnim {
    /// Where to draw the surface and how opaque, this instant.
    ///
    /// Like a window's, the arrival waits for the first picture: a layer surface
    /// is created, configured and only then given a buffer, and an animation
    /// that began at creation would be over before there was anything to see.
    pub fn frame(&self, now: Instant, rect: Rectf, style: &PanelStyle) -> (Rectf, f32) {
        if !rect.has_area() {
            return (rect, 0.0);
        }
        let mut guard = self.st.borrow_mut();
        let st = guard.get_or_insert_with(|| {
            let mut open = Chase::at_rest(now, 0.0, style.spring, feel::EPS_UNIT);
            open.set(now, 1.0);
            let mut fade = Tween::at_rest(now, 0.0, style.fade, feel::ARRIVE);
            fade.set(now, 1.0);
            PanelState { open, fade, seen: rect, shown: rect }
        });
        st.seen = rect;
        let o = st.open.get(now);
        let drawn = Rectf::lerp(&style.tucked(&rect), &rect, o);
        st.shown = drawn;
        (drawn, st.fade.get(now).clamp(0.0, 1.0))
    }

    /// Whether it is still arriving.
    pub fn busy(&self, now: Instant, rect: Rectf) -> bool {
        if !rect.has_area() {
            return false;
        }
        match self.st.borrow().as_ref() {
            None => true,
            Some(st) => !st.open.settled(now) || !st.fade.done(now),
        }
    }

    /// Whether it has finished arriving, so it can be drawn as it is.
    pub fn settled(&self, now: Instant) -> bool {
        self.st
            .borrow()
            .as_ref()
            .is_some_and(|st| st.open.settled(now) && st.fade.done(now))
    }

    pub fn remember(&self, texture: GlesTexture) {
        *self.last_texture.borrow_mut() = Some(texture);
    }

    pub fn leaving(&self) -> Option<(GlesTexture, Rectf)> {
        let texture = self.last_texture.borrow().clone()?;
        let shown = self.st.borrow().as_ref()?.shown;
        Some((texture, shown))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    fn cx() -> Ctx {
        Ctx { focused: true, dragging: false, screen: (1280.0, 800.0), tile: None }
    }

    const WIN: Rectf = Rectf::new(100.0, 80.0, 800.0, 500.0);

    #[test]
    fn a_new_window_grows_into_place_and_then_is_exactly_there() {
        let t0 = Instant::now();
        let a = WinAnim::default();
        let first = a.frame(t0, WIN, &cx());
        // At the start it is smaller, lower and see-through.
        assert!(first.rect.w < WIN.w * 0.95, "{:?}", first.rect);
        assert!(first.rect.y > WIN.y, "{:?}", first.rect);
        assert!(first.alpha < 0.05, "{}", first.alpha);
        // Part-way it is in between.
        let mid = a.frame(at(t0, 100), WIN, &cx());
        assert!(mid.rect.w > first.rect.w && mid.rect.w <= WIN.w * 1.03, "{:?}", mid.rect);
        // And it ends exactly where the Space says, with nothing left to draw.
        let end = at(t0, 3000);
        let last = a.frame(end, WIN, &cx());
        assert_eq!(last.rect, WIN);
        assert_eq!(last.alpha, 1.0);
        assert!(!a.busy(end, WIN, true), "still asking for frames after it settled");
    }

    #[test]
    fn a_window_with_no_picture_yet_does_not_start_its_arrival() {
        let t0 = Instant::now();
        let a = WinAnim::default();
        let none = Rectf::new(60.0, 50.0, 0.0, 0.0);
        let f = a.frame(t0, none, &cx());
        assert_eq!(f.alpha, 0.0);
        assert!(!a.busy(t0, none, true), "an empty window must not hold the frame loop awake");
        // Its picture arrives half a second later: the arrival starts *then*.
        let later = at(t0, 500);
        let f = a.frame(later, WIN, &cx());
        assert!(f.alpha < 0.05 && f.rect.w < WIN.w * 0.95, "{f:?}");
    }

    #[test]
    fn a_snap_moves_the_window_by_spring_and_resizes_it_only_when_asked() {
        let t0 = Instant::now();
        let a = WinAnim::default();
        a.frame(t0, WIN, &cx());
        let settled = at(t0, 3000);
        a.frame(settled, WIN, &cx());

        // A deliberate snap: the compositor says so, then the live rect changes.
        let half = Rectf::new(0.0, 40.0, 640.0, 760.0);
        a.morph(settled);
        // The frame that notices the change is where the flight starts from;
        // progress shows on the frames after it.
        a.frame(settled, half, &cx());
        let f = a.frame(at(settled, 60), half, &cx());
        assert!(f.rect.x < WIN.x && f.rect.x > half.x, "x should be mid-flight: {:?}", f.rect);
        assert!(f.rect.w < WIN.w && f.rect.w > half.w, "w should be mid-flight: {:?}", f.rect);
        assert!(a.busy(at(settled, 60), half, true));
        let end = at(settled, 4000);
        assert_eq!(a.frame(end, half, &cx()).rect, half);

        // The same size change with nobody having asked (a client resizing
        // itself) is shown as it happens.
        let own = Rectf::new(0.0, 40.0, 700.0, 700.0);
        let f = a.frame(at(end, 16), own, &cx());
        assert_eq!((f.rect.w, f.rect.h), (own.w, own.h), "{:?}", f.rect);
    }

    #[test]
    fn a_dragged_window_follows_the_hand_exactly_and_lifts() {
        let t0 = Instant::now();
        let a = WinAnim::default();
        a.frame(t0, WIN, &cx());
        let drag = Ctx { dragging: true, ..cx() };
        let mut now = at(t0, 3000);
        a.frame(now, WIN, &drag);
        for i in 1..=10 {
            now = at(now, 16);
            let hand = WIN.moved(i as f32 * 30.0, i as f32 * 12.0);
            let f = a.frame(now, hand, &drag);
            // Lifted a little, so it is a touch bigger than the window, but the
            // centre is exactly where the hand put it.
            let (cx_, cy_) = f.rect.centre();
            let (hx, hy) = hand.centre();
            assert!((cx_ - hx).abs() < 0.5 && (cy_ - hy).abs() < 0.5, "lagged the hand: {:?} vs {:?}", f.rect, hand);
        }
        let held = a.frame(at(now, 400), WIN.moved(300.0, 120.0), &drag);
        assert!(held.lift > 0.9 && held.rect.w > WIN.w, "{held:?}");
        // Dropped: the first frame without the hand notices, and a moment later
        // it has settled back to its own size.
        a.frame(at(now, 416), WIN.moved(300.0, 120.0), &cx());
        let end = at(now, 4000);
        let f = a.frame(end, WIN.moved(300.0, 120.0), &cx());
        assert_eq!(f.rect, WIN.moved(300.0, 120.0));
    }

    #[test]
    fn an_interrupted_move_does_not_jump() {
        let t0 = Instant::now();
        let a = WinAnim::default();
        a.frame(t0, WIN, &cx());
        let now = at(t0, 3000);
        a.frame(now, WIN, &cx());
        let right = WIN.moved(400.0, 0.0);
        a.frame(now, right, &cx());
        let mid = at(now, 100);
        let before = a.frame(mid, right, &cx()).rect;
        // Redirected mid-flight to somewhere else entirely.
        let back = WIN.moved(-200.0, 0.0);
        let after = a.frame(mid, back, &cx()).rect;
        assert!((after.x - before.x).abs() < 0.5, "jumped on redirect: {} -> {}", before.x, after.x);
    }

    #[test]
    fn closing_shrinks_sinks_and_fades_out_completely() {
        let t0 = Instant::now();
        let m = Motion { from: WIN, born: t0, kind: Leave::Close, screen_w: 1280.0 };
        let f0 = m.frame(t0);
        assert_eq!(f0.rect, WIN);
        assert_eq!(f0.alpha, 1.0);
        let end = m.frame(at(t0, 5000));
        assert_eq!(end.alpha, 0.0);
        assert!(end.rect.w < WIN.w && end.rect.y > WIN.y);
        assert!(m.alive(at(t0, 50)));
        assert!(!m.alive(at(t0, 5000)));
        // Monotonic: it never brightens on the way out.
        let mut last = 1.0;
        for ms in (0..300).step_by(8) {
            let a = m.frame(at(t0, ms)).alpha;
            assert!(a <= last + 1.0e-4, "alpha rose at {ms} ms: {a} > {last}");
            last = a;
        }
    }

    #[test]
    fn a_minimised_window_ends_in_its_chip() {
        let t0 = Instant::now();
        let chip = Rectf::new(560.0, 760.0, 120.0, 30.0);
        let m = Motion { from: WIN, born: t0, kind: Leave::Minimise(chip), screen_w: 1280.0 };
        let end = m.frame(at(t0, 5000));
        assert_eq!(end.rect, chip);
        assert_eq!(end.alpha, 0.0);
        // On the way it is the chip's shape growing out of the window's, not a
        // uniformly shrunk copy: width and height arrive at different times.
        let mid = m.frame(at(t0, 120));
        assert!(mid.rect.w < WIN.w && mid.rect.h < WIN.h, "{:?}", mid.rect);
    }

    #[test]
    fn a_window_leaving_by_workspace_exits_the_opposite_way_it_arrives() {
        let t0 = Instant::now();
        let m = Motion { from: WIN, born: t0, kind: Leave::Slide(1.0), screen_w: 1280.0 };
        let end = m.frame(at(t0, 5000));
        assert!(end.rect.x < -1000.0, "{:?}", end.rect);
        // The arriving window starts on the other side.
        let a = WinAnim::default();
        a.frame(t0, WIN, &cx());
        let now = at(t0, 3000);
        a.frame(now, WIN, &cx());
        a.slide_in(now, 1.0);
        let f = a.frame(now, WIN, &cx());
        assert!(f.rect.x > 1000.0, "{:?}", f.rect);
        let done = a.frame(at(now, 3000), WIN, &cx());
        assert_eq!(done.rect, WIN);
    }

    #[test]
    fn the_overview_flies_a_window_to_its_tile_and_back() {
        let t0 = Instant::now();
        let a = WinAnim::default();
        a.frame(t0, WIN, &cx());
        let now = at(t0, 3000);
        let tile = Rectf::new(40.0, 60.0, 300.0, 190.0);
        let at_p = |p: f32, sel: bool| {
            Ctx { tile: Some(TileCtx { rect: tile, p, selected: sel }), ..cx() }
        };
        assert_eq!(a.frame(now, WIN, &at_p(0.0, false)).rect, WIN);
        assert_eq!(a.frame(now, WIN, &at_p(1.0, false)).rect, tile);
        let half = a.frame(now, WIN, &at_p(0.5, false)).rect;
        assert!(half.w < WIN.w && half.w > tile.w, "{half:?}");
        // The selected one is a little bigger once it has had a moment.
        a.frame(at(now, 100), WIN, &at_p(1.0, true));
        let sel = a.frame(at(now, 2000), WIN, &at_p(1.0, true)).rect;
        assert!(sel.w > tile.w, "{sel:?}");
    }

    #[test]
    fn the_menu_rises_out_of_the_bar_and_lands_exactly() {
        let t0 = Instant::now();
        let style = panel_style("starx-menu").unwrap();
        let menu = Rectf::new(190.0, 200.0, 900.0, 540.0);
        let a = LayerAnim::default();
        let (r, alpha) = a.frame(t0, menu, &style);
        // It starts smaller, lower, see-through, and tucked toward its bottom
        // edge -- the edge nearest the bar.
        assert!(r.w < menu.w * 0.95 && r.y + r.h > menu.y + menu.h, "{r:?}");
        assert!(alpha < 0.05);
        assert!(a.busy(t0, menu));
        let end = at(t0, 3000);
        let (r, alpha) = a.frame(end, menu, &style);
        assert_eq!(r, menu);
        assert_eq!(alpha, 1.0);
        assert!(!a.busy(end, menu) && a.settled(end));
    }

    #[test]
    fn a_panel_with_no_picture_yet_does_not_start() {
        let t0 = Instant::now();
        let style = panel_style("starx-menu").unwrap();
        let a = LayerAnim::default();
        let none = Rectf::new(0.0, 0.0, 0.0, 0.0);
        assert_eq!(a.frame(t0, none, &style).1, 0.0);
        assert!(!a.busy(t0, none));
        assert!(!a.settled(t0));
    }

    #[test]
    fn a_panel_leaves_the_way_it_came() {
        let t0 = Instant::now();
        let style = panel_style("starx-menu").unwrap();
        let menu = Rectf::new(190.0, 200.0, 900.0, 540.0);
        let m = Motion { from: menu, born: t0, kind: Leave::Panel(style), screen_w: 1280.0 };
        assert_eq!(m.frame(t0).rect, menu);
        let end = m.frame(at(t0, 3000));
        assert_eq!(end.alpha, 0.0);
        assert_eq!(end.rect, style.tucked(&menu));
        // And it is quicker going than coming.
        assert!(!m.alive(at(t0, 400)));
    }

    #[test]
    fn the_switcher_does_not_linger() {
        let style = panel_style("starx-switcher").unwrap();
        assert!(style.exit.is_none());
        // Anything that is not one of ours is left alone.
        assert!(panel_style("starx-island").is_none());
        assert!(panel_style("some-other-client").is_none());
    }

    #[test]
    fn nothing_is_asked_of_the_frame_loop_when_everything_is_still() {
        let t0 = Instant::now();
        let a = WinAnim::default();
        a.frame(t0, WIN, &cx());
        let still = at(t0, 5000);
        a.frame(still, WIN, &cx());
        assert!(!a.busy(still, WIN, true));
        // A focus change *is* motion, even though it moves nothing.
        assert!(a.busy(still, WIN, false));
    }
}
