//! The Alt+Tab card.
//!
//! A row of tiles, one per open window, with the one you are about to land on
//! lit. Alt+Tab worked before this and was invisible: the stack changed under
//! you and you found out by looking at the screen afterwards, which is fine
//! with two windows and useless with five.
//!
//! The compositor owns the list and the order — it is the stacking order, held
//! still for as long as Alt is down — so this draws what it is told rather than
//! sorting the windows it happens to know about. A shell that ordered them
//! itself would light the wrong tile.
//!
//! One `Geom` drives painting and the row of tiles, the same rule the bar and
//! the menu follow.
//!
//! # Motion
//!
//! The card as a whole arrives and leaves as a panel: the compositor animates
//! the finished picture, the way it does for the menu. What moves *inside* it
//! is this file's. The highlight is a spring that glides from tile to tile and
//! leans into the move, stretching a few pixels toward where it is going the way
//! a drop of water does; the icon under it swells and lifts as it arrives and
//! the label brightens; and a row too long for the card scrolls on a spring
//! instead of jumping a tile at a time. Tap Tab three times quickly and the
//! highlight makes one flight that bends at each tap, because a spring keeps its
//! speed when it is redirected.
//!
//! Everything is a function of the clock (`starx-motion`), so a late frame draws
//! the right place for its time, and a settled card is exactly the picture it
//! would have been with no animation at all, which is how the shell knows it can
//! stop drawing.

use std::time::Instant;

use starx_motion::{feel, lerp, Chase, Spring};
use tiny_skia::{
    Color, GradientStop, LinearGradient, Mask, MaskType, Paint, Pixmap, PixmapPaint, Point, Rect,
    SpreadMode, Stroke, Transform,
};

use crate::glass::Backdrop;
use crate::icons::Icons;
use crate::render::{aurora, edge, fill, gradient, pane, round_rect, sheen, solid};
use crate::text::Text;

const PAD: f32 = 18.0;
const TILE: f32 = 96.0;
const GAP: f32 = 10.0;
const ICON: f32 = 44.0;
const RADIUS: f32 = 20.0;
const TILE_RADIUS: f32 = 12.0;
/// Never wider than this fraction of the screen. Beyond it the card stops being
/// a thing that appears over your work and becomes a thing that replaces it.
const MAX_SPAN: f32 = 0.86;

/// How close a highlight or scroll position counts as arrived, in tiles: a fifth
/// of a pixel, which is as close as anything can be drawn.
const TILE_EPS: f32 = 0.002;
/// How far the highlight leans into a move, in pixels per pixel-per-second of
/// its speed, up to `LEAN_MAX`. At the fastest a one-tile step ever goes that is
/// the cap; at rest it is nothing.
const LEAN: f32 = 0.010;
const LEAN_MAX: f32 = 14.0;
/// The icon on the lit tile swells by this fraction and rises by this many pixels.
const SWELL: f32 = 0.10;
const RISE: f32 = 2.0;
/// A tile that scrolls out under the card's edge thins to nothing between these
/// two distances from it: gone at the first, whole at the second. Both sit in the
/// card's padding, so a tile at rest is never touched by it.
const FEATHER_FROM: f32 = 2.0;
const FEATHER_TO: f32 = 13.0;

/// One window on the card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub app_id: String,
    pub title: String,
}

/// What the compositor last said. `None` means the card is not up.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub entries: Vec<Entry>,
    pub sel: usize,
}

impl State {
    /// Read one `switcher` message from the compositor.
    ///
    /// `switcher off` takes the card down; anything else is a selection and a
    /// list. Unit separators between entries and a record separator inside one,
    /// because a window title can contain anything a person can type — spaces,
    /// tabs, and on a bad day a newline.
    ///
    /// A message that does not parse takes the card down rather than leaving
    /// the last one on screen: a stale switcher lights a window that may no
    /// longer be there, and that is worse than none.
    pub fn parse(msg: &str) -> Option<State> {
        let rest = msg.strip_prefix("switcher ")?;
        if rest == "off" {
            return Some(State::default());
        }
        let mut parts = rest.split('\u{1f}');
        let sel: usize = parts.next()?.trim().parse().ok()?;
        let entries: Vec<Entry> = parts
            .map(|e| match e.split_once('\u{1e}') {
                Some((app_id, title)) => Entry {
                    app_id: app_id.to_string(),
                    title: title.to_string(),
                },
                None => Entry { app_id: String::new(), title: e.to_string() },
            })
            .collect();
        if entries.is_empty() {
            return Some(State::default());
        }
        Some(State { sel: sel.min(entries.len() - 1), entries })
    }

    pub fn up(&self) -> bool {
        !self.entries.is_empty()
    }
}

/// Where the card is and which tiles are on it.
#[derive(Clone, Copy, Debug)]
pub struct Geom {
    pub w: f32,
    pub h: f32,
    /// The slice of the entry list that is drawn, and where the selection sits
    /// inside it.
    pub first: usize,
    pub shown: usize,
}

impl Geom {
    /// Size the card for a list and a screen.
    ///
    /// Every tile if they fit; otherwise a run of them with the selection in
    /// the middle, so stepping along a long list scrolls the card rather than
    /// walking the highlight off the end of it. Scrolling a window of tiles is
    /// the only honest option: shrinking them until twenty fit makes a row of
    /// squares nobody can read.
    pub fn for_list(n: usize, screen_w: i32) -> Geom {
        let n = n.max(1);
        let room = (screen_w as f32 * MAX_SPAN - PAD * 2.0 + GAP).max(TILE + GAP);
        let fits = ((room / (TILE + GAP)).floor() as usize).max(1);
        let shown = fits.min(n);
        Geom {
            w: PAD * 2.0 + shown as f32 * TILE + (shown.saturating_sub(1)) as f32 * GAP,
            h: PAD * 2.0 + TILE,
            first: 0,
            shown,
        }
    }

    /// Slide the window of tiles so the selection is on it, and as near the
    /// middle as the ends of the list allow.
    pub fn around(mut self, sel: usize, n: usize) -> Geom {
        if self.shown >= n {
            self.first = 0;
            return self;
        }
        let half = self.shown / 2;
        self.first = sel.saturating_sub(half).min(n - self.shown);
        self
    }
}

// --------------------------------------------------------------------- state

/// What a tile shows that does not change from frame to frame: measured and
/// elided once, so a card of ten windows costs ten lookups a frame and no text
/// layout.
struct Tile {
    app_id: String,
    title: String,
    /// The last dotted piece of the application id, lowercased.
    short: String,
    /// The title cut to fit under the icon, and how wide that is.
    shown: String,
    shown_w: f32,
}

impl Tile {
    fn new(text: &Text, e: &Entry) -> Tile {
        let shown = elide(text, &e.title, 11.0, false, TILE - 12.0);
        let shown_w = text.width(&shown, 11.0, false);
        Tile {
            app_id: e.app_id.clone(),
            title: e.title.clone(),
            short: short_name(&e.app_id),
            shown,
            shown_w,
        }
    }
}

/// The spring for chasing a tile `tiles` away.
///
/// A step to the next tile is crisp: it is what Tab does ten times in a row.
/// A jump across the row -- Shift+Tab from the first window wraps to the last --
/// is the same spring doing twelve times the distance in the same tenth of a
/// second, which is a cut with a smear behind it. So the response stretches
/// with the distance, from `feel::SNAP`'s at one tile to three quarters longer
/// at nine or more, and a long move reads as a sweep.
fn reach(tiles: f32) -> Spring {
    let t = ((tiles - 1.0) / 8.0).clamp(0.0, 1.0);
    let snap = std::f32::consts::TAU / feel::SNAP.omega();
    Spring::new(lerp(snap, snap * 1.75, t), 1.0)
}

/// How far a highlight leans into a move at a given speed, in pixels.
fn lean(speed_px_s: f32) -> f32 {
    (speed_px_s.abs() * LEAN).min(LEAN_MAX)
}

/// The card's drawing state: the glass, kept; the springs, in flight; and the
/// tiles' text, measured.
pub struct View {
    /// The window ids the springs below are laid out for. A different list — a
    /// window opened or closed while Alt was down — places them afresh instead
    /// of flying a highlight to a tile that is not where it was.
    ids: Vec<String>,
    tiles: Vec<Tile>,
    /// The highlight as a tile index: 1.0 sits on the second tile, 1.5 between
    /// the second and the third.
    hl: Chase,
    /// How far the row has scrolled, in tiles, when there are more than fit.
    scroll: Chase,
    /// Per tile, how selected it is: 1 on the lit one, 0 on the rest.
    lit: Vec<Chase>,
    placed: bool,
    /// The card's glass and rim, painted once. It cannot change while the card
    /// is up, and painting it is most of what a frame costs.
    base: Option<((u32, u32, Option<(i32, i32)>), Pixmap)>,
    /// The scrolling row's own canvas, and the mask that thins it at both ends.
    strip: Option<Pixmap>,
    fade: Option<((u32, u32), Mask)>,
}

impl Default for View {
    fn default() -> Self {
        Self::new()
    }
}

impl View {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            ids: Vec::new(),
            tiles: Vec::new(),
            hl: Chase::at_rest(now, 0.0, feel::SNAP, TILE_EPS),
            scroll: Chase::at_rest(now, 0.0, feel::SNAP, TILE_EPS),
            lit: Vec::new(),
            placed: false,
            base: None,
            strip: None,
            fade: None,
        }
    }

    /// The card has come down: the next one is a new card and starts where it is
    /// told to, not where this one ended.
    pub fn reset(&mut self) {
        self.placed = false;
        self.ids.clear();
        self.tiles.clear();
        self.lit.clear();
        self.base = None;
        self.strip = None;
    }

    /// Whether anything is still moving, so the shell knows to draw another
    /// frame. False on a card that is simply sitting there.
    pub fn animating(&self, now: Instant) -> bool {
        self.placed
            && (!self.hl.settled(now)
                || !self.scroll.settled(now)
                || self.lit.iter().any(|c| !c.settled(now)))
    }

    /// Point the springs at what the compositor last said. Cheap, and safe to
    /// call on every frame: a spring told to go where it is already going does
    /// nothing.
    fn retarget(&mut self, g: &Geom, state: &State, now: Instant) {
        let same = self.placed
            && self.ids.len() == state.entries.len()
            && self.ids.iter().zip(&state.entries).all(|(id, e)| *id == e.app_id);
        if !same {
            self.ids = state.entries.iter().map(|e| e.app_id.clone()).collect();
            self.lit = (0..state.entries.len())
                .map(|i| {
                    let on = if i == state.sel { 1.0 } else { 0.0 };
                    Chase::at_rest(now, on, feel::SNAP, feel::EPS_UNIT)
                })
                .collect();
            self.hl = Chase::at_rest(now, state.sel as f32, feel::SNAP, TILE_EPS);
            self.scroll = Chase::at_rest(now, g.first as f32, feel::SNAP, TILE_EPS);
            self.placed = true;
            return;
        }
        // A new target gets a spring fitted to how far away it is.
        let target = state.sel as f32;
        if self.hl.target() != target {
            self.hl.retune(now, reach((target - self.hl.get(now)).abs()));
        }
        self.hl.set(now, target);
        let first = g.first as f32;
        if self.scroll.target() != first {
            self.scroll.retune(now, reach((first - self.scroll.get(now)).abs()));
        }
        self.scroll.set(now, first);
        for (i, c) in self.lit.iter_mut().enumerate() {
            c.set(now, if i == state.sel { 1.0 } else { 0.0 });
        }
    }

    /// Keep the tiles' text in step with the titles, which can change under an
    /// open card (a page finishing loading) without anything else changing.
    fn sync_tiles(&mut self, text: &Text, state: &State) {
        self.tiles.truncate(state.entries.len());
        for (i, e) in state.entries.iter().enumerate() {
            match self.tiles.get(i) {
                Some(t) if t.title == e.title && t.app_id == e.app_id => {}
                Some(_) => self.tiles[i] = Tile::new(text, e),
                None => self.tiles.push(Tile::new(text, e)),
            }
        }
    }

    /// Paint one frame of the card into `pm`, which is the card's size.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        pm: &mut Pixmap,
        text: &mut Text,
        g: &Geom,
        state: &State,
        icons: &mut Icons,
        backdrop: Option<Backdrop>,
        now: Instant,
    ) {
        self.retarget(g, state, now);
        self.sync_tiles(text, state);
        let (w, h) = (pm.width(), pm.height());

        // The glass and the rim, once. The key is everything they depend on.
        let key = (w, h, backdrop.map(|b| (b.at.0 as i32, b.at.1 as i32)));
        if self.base.as_ref().map(|(k, _)| *k) != Some(key) {
            let Some(mut base) = Pixmap::new(w, h) else { return };
            if let Some(card) = Rect::from_xywh(0.0, 0.0, g.w, g.h).and_then(|r| round_rect(r, RADIUS)) {
                // Glass, at the menu's weight. This sits over whatever you were
                // working on rather than over the wallpaper, so it has to read as
                // a thing in front.
                pane(&mut base, &card, backdrop.as_ref(), (20, 21, 31), 242, 214);
                edge(&mut base, &card, 0.0, g.h);
            }
            self.base = Some((key, base));
        }
        if let Some((_, base)) = &self.base {
            pm.data_mut().copy_from_slice(base.data());
        }

        let n = state.entries.len();
        if g.shown >= n {
            self.paint_row(pm, text, icons, PAD, 0.0, 0..n, now);
        } else {
            self.paint_scrolling(pm, text, icons, g, n, now);
        }
    }

    /// A row longer than the card: drawn on a strip of its own, as wide as the
    /// card, and laid over it through a mask that thins to nothing at both ends,
    /// so a tile slides in and out under the rim instead of being cut off by it.
    fn paint_scrolling(
        &mut self,
        pm: &mut Pixmap,
        text: &mut Text,
        icons: &mut Icons,
        g: &Geom,
        n: usize,
        now: Instant,
    ) {
        let scroll = self.scroll.get(now).clamp(0.0, (n - g.shown) as f32);
        let (w, h) = (pm.width(), pm.height());
        let sw = w.saturating_sub(2 * FEATHER_FROM as u32).max(1);
        let mut strip = match self.strip.take() {
            Some(s) if s.width() == sw && s.height() == h => s,
            _ => match Pixmap::new(sw, h) {
                Some(s) => s,
                None => return,
            },
        };
        strip.fill(Color::TRANSPARENT);
        let from = (scroll.floor() as usize).saturating_sub(1);
        let to = (scroll.ceil() as usize + g.shown + 1).min(n);
        self.paint_row(&mut strip, text, icons, PAD - FEATHER_FROM, scroll, from..to, now);

        if self.fade.as_ref().map(|(k, _)| *k) != Some((w, h)) {
            self.fade = edge_fade(w, h).map(|m| ((w, h), m));
        }
        let mask = self.fade.as_ref().map(|(_, m)| m);
        pm.draw_pixmap(
            FEATHER_FROM as i32,
            0,
            strip.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            mask,
        );
        self.strip = Some(strip);
    }

    /// The highlight, then the tiles over it. `x0` is where tile 0 would be with
    /// no scroll, `scroll` how many tiles the row has moved left, and `range`
    /// which tiles are close enough to the card to be worth drawing.
    #[allow(clippy::too_many_arguments)]
    fn paint_row(
        &self,
        pm: &mut Pixmap,
        text: &mut Text,
        icons: &mut Icons,
        x0: f32,
        scroll: f32,
        range: std::ops::Range<usize>,
        now: Instant,
    ) {
        let step = TILE + GAP;
        let x_of = |i: f32| x0 + (i - scroll) * step;

        // The highlight goes under the tiles. It leans toward where it is going:
        // its leading edge runs ahead and its trailing edge stays put, and it
        // gets a hair shorter while it does, so a quick move reads as a drop
        // being pulled along and not a box being slid.
        let at = x_of(self.hl.get(now));
        let speed = self.hl.velocity(now) * step;
        let stretch = lean(speed);
        let left = if speed >= 0.0 { at } else { at - stretch };
        let squash = stretch / LEAN_MAX * 3.0;
        if let Some(r) = Rect::from_xywh(left, PAD + squash * 0.5, TILE + stretch, TILE - squash) {
            paint_highlight(pm, r);
        }

        for i in range {
            let Some(tile) = self.tiles.get(i) else { continue };
            let a = self.lit.get(i).map_or(0.0, |c| c.get(now)).clamp(0.0, 1.0);
            let x = x_of(i as f32);

            // The icon swells and lifts as the highlight arrives, and settles
            // back as it leaves.
            let size = ICON * (1.0 + SWELL * a);
            let top = PAD + 12.0 - RISE * a - (size - ICON) / 2.0;
            let Some(icon_r) = Rect::from_xywh(x + TILE / 2.0 - size / 2.0, top, size, size) else {
                continue;
            };
            // The application id first, then its last dotted piece lowercased:
            // `org.gnome.TextEditor` ships its artwork under the full id, and
            // plenty of others ship theirs under the short name. Trying both costs
            // one failed lookup and is the difference between an icon and a letter.
            let names = [tile.app_id.as_str(), tile.short.as_str()];
            if !icons.draw(pm, icon_r, &names) {
                // No themed icon for this application: the same lettered tile the
                // start menu falls back to, so the two never disagree about what an
                // unknown application looks like. Lettered from the application
                // rather than from the title -- a window called "notes.txt — Text
                // Editor" is a text editor, and an N says nothing about that.
                let label = if tile.short.is_empty() { &tile.title } else { &tile.short };
                letter_tile(pm, text, icon_r, label);
            }

            let mix = |lo: u8, hi: u8| (lo as f32 + (hi as f32 - lo as f32) * a).round() as u8;
            text.draw(
                &mut pm.as_mut(),
                &tile.shown,
                x + (TILE - tile.shown_w) / 2.0,
                PAD + TILE - 14.0,
                11.0,
                false,
                Color::from_rgba8(mix(160, 236), mix(168, 240), mix(190, 250), 255),
            );
        }
    }
}

/// The lit tile's plate: aurora glass with a soft glow around it, the same
/// pieces the start menu's selection is made of so the two read as one family.
fn paint_highlight(pm: &mut Pixmap, r: Rect) {
    for (grow, alpha) in [(6.0_f32, 8_u8), (3.5, 14), (1.5, 24)] {
        let Some(outer) =
            Rect::from_xywh(r.left() - grow, r.top() - grow, r.width() + 2.0 * grow, r.height() + 2.0 * grow)
        else {
            continue;
        };
        if let Some(p) = round_rect(outer, TILE_RADIUS + grow) {
            fill(pm, &p, &solid(Color::from_rgba8(52, 211, 153, alpha)));
        }
    }
    if let Some(p) = round_rect(r, TILE_RADIUS) {
        fill(pm, &p, &aurora(r, 58, 58));
        sheen(pm, r, TILE_RADIUS, 26);
        let mut ring = aurora(r, 170, 170);
        ring.anti_alias = true;
        pm.stroke_path(&p, &ring, &Stroke { width: 1.4, ..Default::default() }, Transform::identity(), None);
    }
}

/// A mask the size of the card that is clear at the rim, solid inside, and
/// ramps between the two over the card's padding. Built from a gradient drawn
/// into a pixmap, because a mask has no gradient of its own.
fn edge_fade(w: u32, h: u32) -> Option<Mask> {
    let span = w as f32 - 2.0 * FEATHER_FROM;
    if span <= 2.0 * (FEATHER_TO - FEATHER_FROM) {
        return None;
    }
    let ramp = (FEATHER_TO - FEATHER_FROM) / span;
    let shader = LinearGradient::new(
        Point::from_xy(FEATHER_FROM, 0.0),
        Point::from_xy(w as f32 - FEATHER_FROM, 0.0),
        vec![
            GradientStop::new(0.0, Color::from_rgba8(0, 0, 0, 0)),
            GradientStop::new(ramp, Color::from_rgba8(0, 0, 0, 255)),
            GradientStop::new(1.0 - ramp, Color::from_rgba8(0, 0, 0, 255)),
            GradientStop::new(1.0, Color::from_rgba8(0, 0, 0, 0)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    )?;
    let mut paint = Paint::default();
    paint.shader = shader;
    let mut pm = Pixmap::new(w, h)?;
    pm.fill_rect(Rect::from_xywh(0.0, 0.0, w as f32, h as f32)?, &paint, Transform::identity(), None);
    Some(Mask::from_pixmap(pm.as_ref(), MaskType::Alpha))
}

/// The short form of an application id: `org.gnome.TextEditor` is `texteditor`.
///
/// Empty in, empty out — a window with no application id at all is ordinary
/// (some toolkits never set one), so this has to answer rather than assume.
fn short_name(app_id: &str) -> String {
    app_id.rsplit('.').next().unwrap_or("").to_lowercase()
}

fn letter_tile(pm: &mut Pixmap, text: &mut Text, r: Rect, label: &str) {
    let (from, to) = crate::menu::tile_colours(label);
    if let Some(p) = round_rect(r, r.width() * 0.3) {
        fill(pm, &p, &gradient(r, from, to));
        sheen(pm, r, r.width() * 0.3, 50);
    }
    let ch: String = label.chars().next().unwrap_or('?').to_uppercase().collect();
    let size = r.width() * 0.5;
    let w = text.width(&ch, size, true);
    text.draw(
        &mut pm.as_mut(),
        &ch,
        r.left() + (r.width() - w) / 2.0,
        r.top() + r.height() * 0.72,
        size,
        true,
        Color::from_rgba8(255, 255, 255, 235),
    );
}

fn elide(text: &Text, s: &str, px: f32, bold: bool, max: f32) -> String {
    if text.width(s, px, bold) <= max {
        return s.to_string();
    }
    let mut out = String::new();
    for c in s.chars() {
        let mut trial = out.clone();
        trial.push(c);
        if text.width(&format!("{trial}…"), px, bold) > max {
            break;
        }
        out = trial;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    fn list(n: usize, sel: usize) -> State {
        State {
            sel,
            entries: (0..n)
                .map(|i| Entry { app_id: format!("app{i}"), title: format!("Window {i}") })
                .collect(),
        }
    }

    #[test]
    fn a_message_carries_the_selection_and_the_windows() {
        let s = State::parse("switcher 1\u{1f}foot\u{1e}Terminal\u{1f}firefox\u{1e}Starx — Firefox")
            .expect("parsed");
        assert_eq!(s.sel, 1);
        assert_eq!(s.entries.len(), 2);
        assert_eq!(s.entries[0].app_id, "foot");
        assert_eq!(s.entries[1].title, "Starx — Firefox");
        assert!(s.up());
    }

    /// A title can contain anything a person can type. Splitting on spaces —
    /// which is how every other message from the compositor is read — would cut
    /// this one in half.
    #[test]
    fn a_title_may_contain_spaces_and_tabs() {
        let s = State::parse("switcher 0\u{1f}x\u{1e}a b\tc").expect("parsed");
        assert_eq!(s.entries[0].title, "a b\tc");
    }

    #[test]
    fn off_takes_the_card_down() {
        let s = State::parse("switcher off").expect("parsed");
        assert!(!s.up());
        assert!(s.entries.is_empty());
    }

    /// A selection past the end of the list would index out of the entries and
    /// light nothing. Clamped rather than rejected: the list is the part worth
    /// showing, and the compositor and the shell can disagree by one for a
    /// frame while a window is closing.
    #[test]
    fn a_selection_past_the_end_is_pulled_back_onto_the_list() {
        let s = State::parse("switcher 9\u{1f}a\u{1e}One").expect("parsed");
        assert_eq!(s.sel, 0);
    }

    #[test]
    fn nonsense_is_not_a_switcher() {
        assert!(State::parse("focused 3").is_none());
        assert!(State::parse("switcher").is_none());
        assert!(State::parse("switcher x\u{1f}a\u{1e}One").is_none());
    }

    /// Every tile, when they fit.
    #[test]
    fn a_short_list_is_shown_whole() {
        let g = Geom::for_list(3, 1280).around(2, 3);
        assert_eq!(g.shown, 3);
        assert_eq!(g.first, 0);
        assert!(g.w < 1280.0 * MAX_SPAN + 1.0);
    }

    /// A long list scrolls under the selection rather than walking the
    /// highlight off the end of the card.
    #[test]
    fn a_long_list_keeps_the_selection_on_the_card() {
        let n = 30;
        let g0 = Geom::for_list(n, 1280);
        assert!(g0.shown < n, "1280 should not fit thirty tiles");
        for sel in 0..n {
            let g = g0.around(sel, n);
            assert!(
                sel >= g.first && sel < g.first + g.shown,
                "selection {sel} is off the card: first={} shown={}",
                g.first,
                g.shown
            );
            assert!(g.first + g.shown <= n, "window runs past the end of the list");
        }
    }

    /// The lettered fallback names the application, not the window.
    #[test]
    fn a_short_name_is_the_last_piece_of_the_application_id() {
        assert_eq!(short_name("org.gnome.TextEditor"), "texteditor");
        assert_eq!(short_name("firefox"), "firefox");
        assert_eq!(short_name(""), "");
    }

    /// A screen too narrow for even one tile still gets one.
    #[test]
    fn a_tiny_screen_still_shows_a_tile() {
        let g = Geom::for_list(4, 60).around(3, 4);
        assert_eq!(g.shown, 1);
        assert_eq!(g.first, 3);
    }

    #[test]
    fn the_highlight_starts_on_the_selection_and_is_at_rest() {
        let t0 = Instant::now();
        let g = Geom::for_list(4, 1280).around(2, 4);
        let mut v = View::new();
        v.retarget(&g, &list(4, 2), t0);
        assert_eq!(v.hl.get(t0), 2.0);
        assert_eq!(v.lit[2].get(t0), 1.0);
        assert_eq!(v.lit[0].get(t0), 0.0);
        assert!(!v.animating(t0), "a card that has only just appeared has nothing to animate");
    }

    #[test]
    fn moving_the_selection_slides_the_highlight_there_and_then_stops() {
        let t0 = Instant::now();
        let g = Geom::for_list(4, 1280);
        let mut v = View::new();
        v.retarget(&g.around(0, 4), &list(4, 0), t0);
        v.retarget(&g.around(3, 4), &list(4, 3), t0);

        // Eighty milliseconds in: on its way, past the start, short of the end,
        // and going the right way.
        let mid = v.hl.get(at(t0, 80));
        assert!(mid > 1.5 && mid < 2.9, "{mid}");
        assert!(v.animating(at(t0, 80)));
        assert!(v.hl.velocity(at(t0, 80)) > 0.0);

        // Settled: exactly on the tile, the card stops asking for frames, and
        // the label and icon that were lit have let go.
        assert_eq!(v.hl.get(at(t0, 3000)), 3.0);
        assert_eq!(v.lit[3].get(at(t0, 3000)), 1.0);
        assert_eq!(v.lit[0].get(at(t0, 3000)), 0.0);
        assert!(!v.animating(at(t0, 3000)));
    }

    /// The point of a spring over a tween: tap Tab again while the highlight is
    /// still travelling and it bends toward the new tile at the speed it already
    /// had. A tween would restart from a standstill and the card would stutter.
    #[test]
    fn a_second_tap_in_mid_flight_bends_the_move_instead_of_restarting_it() {
        let t0 = Instant::now();
        let g = Geom::for_list(5, 1280);
        let mut v = View::new();
        v.retarget(&g.around(0, 5), &list(5, 0), t0);
        v.retarget(&g.around(1, 5), &list(5, 1), t0);
        let t1 = at(t0, 60);
        let (x, vel) = (v.hl.get(t1), v.hl.velocity(t1));
        assert!(vel > 1.0, "should be moving by now: {vel}");
        v.retarget(&g.around(2, 5), &list(5, 2), t1);
        assert!((v.hl.get(t1) - x).abs() < 1.0e-4, "position jumped");
        assert!((v.hl.velocity(t1) - vel).abs() < 0.05, "speed jumped");
        assert_eq!(v.hl.get(at(t0, 3000)), 2.0);
    }

    /// A window that opens or closes while Alt is down changes the row under the
    /// highlight. Flying it to a tile that is no longer where it was would be
    /// motion that means nothing; it is placed instead.
    #[test]
    fn a_different_list_is_placed_not_flown_to() {
        let t0 = Instant::now();
        let mut v = View::new();
        v.retarget(&Geom::for_list(4, 1280).around(0, 4), &list(4, 0), t0);
        let other = State {
            sel: 2,
            entries: ["x", "y", "z"]
                .iter()
                .map(|id| Entry { app_id: id.to_string(), title: id.to_string() })
                .collect(),
        };
        let t1 = at(t0, 10);
        v.retarget(&Geom::for_list(3, 1280).around(2, 3), &other, t1);
        assert_eq!(v.hl.get(t1), 2.0);
        assert!(!v.animating(t1));
    }

    /// A title changing is not a different list: a page finishing loading should
    /// not reset the highlight in the middle of its slide.
    #[test]
    fn a_new_title_does_not_replace_the_row() {
        let t0 = Instant::now();
        let g = Geom::for_list(3, 1280);
        let mut v = View::new();
        v.retarget(&g.around(0, 3), &list(3, 0), t0);
        v.retarget(&g.around(2, 3), &list(3, 2), t0);
        let mut renamed = list(3, 2);
        renamed.entries[1].title = "Loaded".into();
        let t1 = at(t0, 50);
        let before = v.hl.get(t1);
        v.retarget(&g.around(2, 3), &renamed, t1);
        assert!((v.hl.get(t1) - before).abs() < 1.0e-6);
        assert!(v.animating(t1));
    }

    #[test]
    fn a_long_row_scrolls_on_a_spring_and_ends_on_the_selection() {
        let t0 = Instant::now();
        let n = 30;
        let g0 = Geom::for_list(n, 1280);
        let mut v = View::new();
        v.retarget(&g0.around(0, n), &list(n, 0), t0);
        let g = g0.around(20, n);
        v.retarget(&g, &list(n, 20), t0);

        let first = g.first as f32;
        let mid = v.scroll.get(at(t0, 60));
        assert!(mid > 0.0 && mid < first, "{mid} of {first}");
        assert_eq!(v.scroll.get(at(t0, 4000)), first);
        // At rest the highlight is inside the window of tiles that is drawn.
        let slot = v.hl.get(at(t0, 4000)) - v.scroll.get(at(t0, 4000));
        assert!(slot >= 0.0 && slot <= (g.shown - 1) as f32, "slot {slot}");
    }

    /// A step is crisp and a jump across the row is a sweep, not a cut: the same
    /// hundred milliseconds into each, the long one has covered much less of its
    /// distance.
    #[test]
    fn a_long_jump_takes_longer_than_a_step_to_get_there() {
        let t0 = Instant::now();
        let g = Geom::for_list(14, 1280);
        let share = |to: usize| {
            let mut v = View::new();
            v.retarget(&g.around(0, 14), &list(14, 0), t0);
            v.retarget(&g.around(to, 14), &list(14, to), t0);
            v.hl.get(at(t0, 100)) / to as f32
        };
        let (step, jump) = (share(1), share(12));
        assert!(step > 0.85, "a step should be nearly there: {step}");
        assert!(jump < step - 0.15, "a jump should be well behind: {jump} against {step}");
        assert!((reach(1.0).omega() - feel::SNAP.omega()).abs() < 1.0e-3);
        assert!((reach(40.0).omega() - feel::SNAP.omega() / 1.75).abs() < 1.0e-3);
        // And both still end exactly on their tile.
        let mut v = View::new();
        v.retarget(&g.around(0, 14), &list(14, 0), t0);
        v.retarget(&g.around(12, 14), &list(14, 12), t0);
        assert_eq!(v.hl.get(at(t0, 6000)), 12.0);
    }

    #[test]
    fn the_highlight_leans_only_while_it_moves_and_never_past_the_cap() {
        assert_eq!(lean(0.0), 0.0);
        assert!((lean(500.0) - 5.0).abs() < 0.01, "{}", lean(500.0));
        assert_eq!(lean(1.0e6), LEAN_MAX);
        assert_eq!(lean(-1.0e6), LEAN_MAX);
        // The fastest a one-tile step goes is about 13.6 tiles a second at the
        // snap spring's response: it should reach the cap there and no further.
        let fastest = 13.6 * (TILE + GAP);
        assert_eq!(lean(fastest), LEAN_MAX);
    }

    /// Clear at the rim, whole inside, even on both sides: a tile at rest sits
    /// well inside the whole part, and one sliding out is thinned symmetrically.
    #[test]
    fn the_edge_fade_is_clear_at_the_rim_solid_inside_and_even_on_both_sides() {
        let (w, h) = (1000_u32, 132_u32);
        let m = edge_fade(w, h).expect("a mask");
        let a = |x: u32| m.data()[(66 * w + x) as usize];
        assert_eq!(a(0), 0);
        assert_eq!(a(1), 0);
        assert!(a(7) > 90 && a(7) < 165, "the middle of the ramp is about half: {}", a(7));
        assert_eq!(a(14), 255);
        assert_eq!(a(500), 255);
        for x in 0..30 {
            let (l, r) = (a(x) as i32, a(w - 1 - x) as i32);
            assert!((l - r).abs() <= 2, "x={x}: {l} against {r}");
        }
        // The row's own padding starts clear of the ramp, so a tile at rest is
        // never touched by it.
        assert!(PAD > FEATHER_TO);
    }
}
