//! Notification cards — the stack in the top-right corner.
//!
//! [`crate::notify`] receives notifications and decides when they expire; this
//! decides what they look like and where they sit. The two never meet: the
//! shell holds the list and hands it here whenever it changes.
//!
//! Measuring and drawing are one pass, for the same reason [`crate::render`]
//! keeps them together: a card has to be clickable exactly where it was
//! painted, and wrapping the body text twice is how those two drift apart.

use std::time::Instant;

use starx_motion::{curve, feel, progress, Chase};
use tiny_skia::{Color, FilterQuality, Pixmap, PixmapPaint, Rect, Transform};

use crate::glass::Backdrop;
use crate::notify::Toast;
use crate::render::{fill, round_rect, solid};
use crate::text::Text;

/// Card width. Fixed rather than measured: a stack whose cards each found
/// their own width would shuffle sideways every time one expired.
pub const W: f32 = 340.0;

const PAD: f32 = 14.0;
const GAP: f32 = 8.0;
const RADIUS: f32 = 12.0;
/// The accent stripe down the left edge, inset past the corner curve so it
/// does not poke out of the rounded card behind it.
const STRIPE_W: f32 = 3.0;
const STRIPE_INSET: f32 = 11.0;

const SUMMARY_PX: f32 = 13.0;
const APP_PX: f32 = 10.0;
const BODY_PX: f32 = 11.5;
const BODY_LEAD: f32 = 15.0;
/// Baseline of the first line, from the top of the card.
const FIRST_BASE: f32 = 25.0;

/// Card height with no body text. Each body line adds `BODY_LEAD` on top.
const CARD_BASE: f32 = 40.0;

/// Body lines drawn before the rest is cut off. Three lines of 312px holds
/// most of the 240 characters `notify` lets through.
const MAX_LINES: usize = 3;

/// Cards drawn at once. The rest stay in the shell's list and appear as the
/// stack drains — a screenful of notifications is worse than a late one.
pub const MAX_VISIBLE: usize = 4;

/// One card, measured and ready to draw.
#[derive(Clone)]
pub struct Card {
    rect: Rect,
    /// The notification this came from, so a click can name it.
    id: u32,
    summary: String,
    app: String,
    body: Vec<String>,
}

/// The whole stack, and the surface size it needs.
pub struct Stack {
    pub w: u32,
    pub h: u32,
    cards: Vec<Card>,
}

/// Measure the stack. Oldest at the top, so an arriving notification appears
/// below the ones already being read rather than shoving them down the screen.
pub fn layout(text: &Text, toasts: &[Toast]) -> Stack {
    let first = toasts.len().saturating_sub(MAX_VISIBLE);
    let mut cards = Vec::with_capacity(toasts.len() - first);
    let mut y = 0.0;

    for t in &toasts[first..] {
        let app = clip_to(text, &t.app, APP_PX, false, 110.0);
        let app_w = if app.is_empty() { 0.0 } else { text.width(&app, APP_PX, false) + 10.0 };
        let summary = clip_to(text, &t.summary, SUMMARY_PX, true, W - PAD * 2.0 - app_w);
        let body = wrap(text, &t.body, BODY_PX, W - PAD * 2.0);

        let h = CARD_BASE + body.len() as f32 * BODY_LEAD;
        // Both dimensions are known positive; the fallback exists only because
        // Rect::from_xywh has no way to be told that.
        let rect = Rect::from_xywh(0.0, y, W, h)
            .unwrap_or_else(|| Rect::from_xywh(0.0, 0.0, W, CARD_BASE).unwrap());
        cards.push(Card { rect, id: t.id, summary, app, body });
        y += h + GAP;
    }

    let h = (y - GAP).max(1.0);
    Stack { w: W.ceil() as u32, h: h.ceil() as u32, cards }
}

// --------------------------------------------------------------------- motion
//
// The whole stack arrives and leaves as one surface, which the compositor
// animates (`panel_style("starx-notify")`): the first card slides in from the
// right and the last one leaves to it. What the compositor cannot see is what
// happens *inside* the surface while it stays up, and that is this half: a card
// arriving into a stack that is already there, a card leaving from the middle
// of one, and the cards under it closing up the gap.
//
// Each card is a `Slot` with a spring for its top edge. When the stack is
// re-laid-out the spring is pointed at the card's new place and carries it
// there, so a gap closes the way a drawer does and not in one frame. A card
// that has left the list is not taken off the surface at once: it stays, thinning
// and shrinking, until it is gone, and the surface keeps its height until then.

/// A card arriving starts this much smaller and rises this many pixels.
const ENTER_SCALE: f32 = 0.92;
const ENTER_RISE: f32 = 10.0;
/// A card leaving ends this much smaller.
const LEAVE_SCALE: f32 = 0.94;

struct Slot {
    card: Card,
    /// The card's top edge. Chases wherever the layout last put it.
    y: Chase,
    /// When it arrived, or `None` for a card that was already there when the
    /// surface was made: the compositor animates that one with the surface.
    born: Option<Instant>,
    /// When it came off the list. It stays on the surface until it has left.
    gone: Option<Instant>,
}

/// Whether a slot still has anything to show: every card that is on the list,
/// and a card that has left until its leaving is over.
fn alive(s: &Slot, now: Instant) -> bool {
    s.gone.map_or(true, |t| progress(t, now, feel::TOAST_OUT) < 1.0)
}

/// The stack as it is being drawn: every card, with where it is in its arrival
/// or its leaving.
#[derive(Default)]
pub struct View {
    slots: Vec<Slot>,
}

impl View {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start again: the next stack is a new surface, and the compositor animates
    /// it as a whole.
    pub fn reset(&mut self) {
        self.slots.clear();
    }

    /// Bring the slots up to date with a fresh layout. `settled` says the cards
    /// are not to be animated in: they are the first on a new surface.
    pub fn sync(&mut self, stack: &Stack, now: Instant, settled: bool) {
        for c in &stack.cards {
            let top = c.rect.top();
            match self.slots.iter_mut().find(|s| s.gone.is_none() && s.card.id == c.id) {
                Some(s) => {
                    s.card = c.clone();
                    s.y.set(now, top);
                }
                None => self.slots.push(Slot {
                    card: c.clone(),
                    y: Chase::at_rest(now, top, feel::GLIDE, feel::EPS_PX),
                    born: if settled { None } else { Some(now) },
                    gone: None,
                }),
            }
        }
        for s in self.slots.iter_mut() {
            if s.gone.is_none() && !stack.cards.iter().any(|c| c.id == s.card.id) {
                s.gone = Some(now);
            }
        }
        self.prune(now);
    }

    /// Forget the cards that have finished leaving. They count for nothing from
    /// the moment their leaving is over -- not for the surface's height, not for
    /// the next frame -- but this is what actually lets go of them.
    pub fn prune(&mut self, now: Instant) {
        self.slots.retain(|s| alive(s, now));
    }

    /// Whether anything is still arriving, leaving or sliding into place.
    pub fn animating(&self, now: Instant) -> bool {
        self.slots.iter().filter(|s| alive(s, now)).any(|s| {
            s.gone.is_some()
                || s.born.is_some_and(|t| progress(t, now, feel::TOAST_IN) < 1.0)
                || !s.y.settled(now)
        })
    }

    /// The surface this needs right now: wide enough for a card, tall enough for
    /// the lowest edge any card is at or is heading for.
    pub fn size(&self, now: Instant) -> (u32, u32) {
        let low = self
            .slots
            .iter()
            .filter(|s| alive(s, now))
            .map(|s| s.y.get(now).max(s.y.target()) + s.card.rect.height())
            .fold(0.0_f32, f32::max);
        (W.ceil() as u32, (low.ceil() as u32).max(1))
    }

    /// The notification under a point, in surface coordinates. Where the card
    /// *is*, not where it is going: a click on a card that is still sliding goes
    /// to the card the finger saw. A card that is leaving cannot be clicked.
    pub fn hit(&self, x: f32, y: f32, now: Instant) -> Option<u32> {
        self.slots
            .iter()
            .filter(|s| s.gone.is_none())
            .find(|s| {
                let top = s.y.get(now);
                x >= 0.0 && x <= W && y >= top && y <= top + s.card.rect.height()
            })
            .map(|s| s.card.id)
    }

    /// Paint the stack onto a transparent pixmap the size of the surface.
    ///
    /// `at` is where the surface's top-left corner is on the screen, for the
    /// glass: each card is painted on a sprite of its own, so the glass has to be
    /// asked for at the card's place and not the sprite's.
    pub fn draw(
        &self,
        pm: &mut Pixmap,
        text: &mut Text,
        accent: Color,
        backdrop: Option<Backdrop>,
        now: Instant,
    ) {
        pm.fill(Color::TRANSPARENT);
        for s in self.slots.iter().filter(|s| alive(s, now)) {
            let (w, h) = (W.ceil() as u32, s.card.rect.height().ceil() as u32);
            let arrive = s.born.map_or(1.0, |t| curve::OUT_BACK.at(progress(t, now, feel::TOAST_IN)));
            let leave = s.gone.map_or(0.0, |t| feel::DEPART.at(progress(t, now, feel::TOAST_OUT)));
            let alpha = (s.born.map_or(1.0, |t| curve::OUT.at(progress(t, now, feel::TOAST_IN))))
                * (1.0 - leave);
            if alpha <= 0.004 {
                continue;
            }
            let scale = starx_motion::lerp(ENTER_SCALE, 1.0, arrive) * starx_motion::lerp(1.0, LEAVE_SCALE, leave);
            let top = s.y.get(now) + (1.0 - arrive.min(1.0)) * ENTER_RISE;
            let Some(mut sprite) = Pixmap::new(w, h) else { continue };
            // Painted at the card's own origin, with the glass sampled where
            // the card really is.
            let shifted = backdrop.map(|b| Backdrop { glass: b.glass, at: (b.at.0, b.at.1 + top.round()) });
            paint_card(&mut sprite, text, &s.card, accent, shifted);

            // Scaled about the middle of its right edge, which is the edge the
            // stack is anchored to: a card that shrinks stays where the corner
            // of the screen is.
            let (wf, hf) = (w as f32, h as f32);
            let transform = Transform::from_row(scale, 0.0, 0.0, scale, (1.0 - scale) * wf, (1.0 - scale) * hf * 0.5 + top.round());
            let paint = PixmapPaint {
                opacity: alpha.clamp(0.0, 1.0),
                quality: if scale == 1.0 { FilterQuality::Nearest } else { FilterQuality::Bilinear },
                ..PixmapPaint::default()
            };
            pm.draw_pixmap(0, 0, sprite.as_ref(), &paint, transform, None);
        }
    }
}

/// Paint the measured stack onto a transparent pixmap, settled: every card where
/// the layout put it. For the snapshot tool, and for anything that wants a
/// picture rather than a frame of an animation.
pub fn draw(
    pm: &mut Pixmap,
    text: &mut Text,
    stack: &Stack,
    accent: Color,
    backdrop: Option<Backdrop>,
) {
    let now = Instant::now();
    let mut view = View::new();
    view.sync(stack, now, true);
    view.draw(pm, text, accent, backdrop, now);
}

/// Paint one card at the origin of `pm`, which is the card's own size.
fn paint_card(pm: &mut Pixmap, text: &mut Text, card: &Card, accent: Color, backdrop: Option<Backdrop>) {
    let r = Rect::from_xywh(0.0, 0.0, card.rect.width(), card.rect.height()).unwrap_or(card.rect);
    if let Some(p) = round_rect(r, RADIUS) {
        // Nearly solid even as glass: a notification is read once, in
        // passing, over whatever happens to be on screen. See src/glass.rs.
        crate::render::pane(pm, &p, backdrop.as_ref(), (18, 19, 28), 236, 220);
        crate::render::edge(pm, &p, r.top(), r.height());
    }
    if let Some(s) =
        Rect::from_xywh(r.left() + 1.0, r.top() + STRIPE_INSET, STRIPE_W, r.height() - STRIPE_INSET * 2.0)
            .and_then(|s| round_rect(s, STRIPE_W * 0.5))
    {
        fill(pm, &s, &solid(accent));
    }

    let x = r.left() + PAD;
    let base = r.top() + FIRST_BASE;
    text.draw(
        &mut pm.as_mut(),
        &card.summary,
        x,
        base,
        SUMMARY_PX,
        true,
        Color::from_rgba8(238, 240, 248, 255),
    );
    if !card.app.is_empty() {
        let aw = text.width(&card.app, APP_PX, false);
        text.draw(
            &mut pm.as_mut(),
            &card.app,
            r.right() - PAD - aw,
            base,
            APP_PX,
            false,
            Color::from_rgba8(255, 255, 255, 110),
        );
    }
    for (i, line) in card.body.iter().enumerate() {
        text.draw(
            &mut pm.as_mut(),
            line,
            x,
            base + (i as f32 + 1.0) * BODY_LEAD,
            BODY_PX,
            false,
            Color::from_rgba8(255, 255, 255, 175),
        );
    }
}

/// Cut a string down to a pixel width, ending in an ellipsis.
///
/// `bold` has to be the weight the string will be *drawn* at. It was hardcoded
/// to regular, and every summary here is drawn bold -- about a tenth wider --
/// so a summary fitted against the space beside the application name was drawn
/// straight through it. Visible in the notification centre, where the names are
/// long; latent on the cards, where they are short.
pub(crate) fn clip_to(text: &Text, s: &str, px: f32, bold: bool, max: f32) -> String {
    if max <= 0.0 {
        return String::new();
    }
    if text.width(s, px, bold) <= max {
        return s.to_string();
    }
    let mut out = String::new();
    for c in s.chars() {
        // Measured with the ellipsis already on the end: appending it after
        // fitting the text is how a "fitted" string ends up a glyph too wide.
        let mut probe = out.clone();
        probe.push(c);
        probe.push('\u{2026}');
        if text.width(&probe, px, bold) > max {
            break;
        }
        out.push(c);
    }
    out.push('\u{2026}');
    out
}

/// Greedy word wrap, cut off after [`MAX_LINES`].
///
/// A word wider than the whole line is broken rather than allowed to run off
/// the card — URLs and file paths are the common case, and they contain no
/// spaces to wrap at.
pub(crate) fn wrap(text: &Text, s: &str, px: f32, max: f32) -> Vec<String> {
    let s = s.trim();
    if s.is_empty() || max <= 0.0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();

    for word in s.split_whitespace() {
        let candidate = if line.is_empty() { word.to_string() } else { format!("{line} {word}") };
        if text.width(&candidate, px, false) <= max {
            line = candidate;
            continue;
        }
        if !line.is_empty() {
            lines.push(std::mem::take(&mut line));
        }
        // Break the word itself, one line's worth at a time, until what is
        // left fits and can start the next line.
        let mut rest = word;
        while text.width(rest, px, false) > max {
            let cut = fits(text, rest, px, max);
            lines.push(rest[..cut].to_string());
            rest = &rest[cut..];
        }
        line = rest.to_string();
        // Nothing below can un-truncate this, and a long body would otherwise
        // keep measuring text no card will ever show.
        if lines.len() > MAX_LINES {
            break;
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }

    if lines.len() > MAX_LINES {
        lines.truncate(MAX_LINES);
        // The body stops mid-sentence either way; the ellipsis is what tells
        // the reader that it did.
        if let Some(last) = lines.pop() {
            lines.push(clip_to(text, &format!("{last}\u{2026}"), px, false, max));
        }
    }
    lines
}

/// Byte offset of the longest prefix of `s` that fits in `max`, never 0 — a
/// zero-length cut would loop forever on a glyph wider than the card.
fn fits(text: &Text, s: &str, px: f32, max: f32) -> usize {
    let mut last = 0;
    for (i, _) in s.char_indices().skip(1) {
        if text.width(&s[..i], px, false) > max {
            break;
        }
        last = i;
    }
    if last == 0 {
        s.char_indices().nth(1).map(|(i, _)| i).unwrap_or(s.len())
    } else {
        last
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    /// A card of `lines` body lines, at `y`, as the layout would have made it.
    fn card(id: u32, y: f32, lines: usize) -> Card {
        let h = CARD_BASE + lines as f32 * BODY_LEAD;
        Card {
            rect: Rect::from_xywh(0.0, y, W, h).unwrap(),
            id,
            summary: format!("card {id}"),
            app: String::new(),
            body: vec!["line".to_string(); lines],
        }
    }

    /// The stack `layout` would build: oldest at the top, a gap between.
    fn stack(cards: &[(u32, usize)]) -> Stack {
        let mut y = 0.0;
        let mut out = Vec::new();
        for &(id, lines) in cards {
            let c = card(id, y, lines);
            y += c.rect.height() + GAP;
            out.push(c);
        }
        Stack { w: W.ceil() as u32, h: (y - GAP).max(1.0).ceil() as u32, cards: out }
    }

    #[test]
    fn the_cards_on_a_new_surface_are_not_animated_one_by_one() {
        let t0 = Instant::now();
        let mut v = View::new();
        let s = stack(&[(1, 0), (2, 1)]);
        v.sync(&s, t0, true);
        assert!(!v.animating(t0), "the compositor brings the whole surface in");
        assert_eq!(v.size(t0), (s.w, s.h));
    }

    #[test]
    fn a_card_arriving_into_a_stack_comes_in_and_then_the_stack_is_still() {
        let t0 = Instant::now();
        let mut v = View::new();
        v.sync(&stack(&[(1, 0)]), t0, true);
        let three = stack(&[(1, 0), (2, 0), (3, 0)]);
        let t1 = at(t0, 1000);
        v.sync(&three, t1, false);
        // At once the surface is as tall as the new stack, so the card has
        // somewhere to be, and it is still coming in a moment later.
        assert_eq!(v.size(t1).1, three.h);
        assert!(v.animating(t1));
        assert!(v.animating(at(t1, 100)));
        // Then it is over, and the cards are where the layout put them.
        assert!(!v.animating(at(t1, 3000)));
        assert_eq!(v.hit(10.0, three.cards[2].rect.top() + 5.0, at(t1, 3000)), Some(3));
    }

    #[test]
    fn a_card_leaving_the_top_lets_the_rest_slide_up_and_the_surface_shrinks_after() {
        let t0 = Instant::now();
        let mut v = View::new();
        let before = stack(&[(1, 0), (2, 0), (3, 0)]);
        v.sync(&before, t0, true);
        let t1 = at(t0, 1000);
        let after = stack(&[(2, 0), (3, 0)]);
        v.sync(&after, t1, false);

        // Mid-slide the second card is neither where it was nor where it is
        // going, and the surface still needs more room than the finished stack:
        // a card that is on its way up is using the room it is leaving. (The
        // shell holds the surface at its tallest until everything has stopped.)
        let was = before.cards[1].rect.top();
        let now = after.cards[0].rect.top();
        let y = v.slots.iter().find(|s| s.card.id == 2).unwrap().y.get(at(t1, 80));
        assert!(y < was && y > now, "{y} between {was} and {now}");
        let need = v.size(at(t1, 80)).1;
        assert!(need > after.h && need <= before.h, "{need} between {} and {}", after.h, before.h);
        assert!(v.animating(at(t1, 80)));

        // Settled: the gap has closed, the surface is the new stack's height,
        // and the card that left has been let go of.
        assert!(!v.animating(at(t1, 3000)));
        assert_eq!(v.size(at(t1, 3000)).1, after.h);
        v.prune(at(t1, 3000));
        assert_eq!(v.slots.len(), 2);
    }

    #[test]
    fn a_click_lands_on_the_card_that_is_where_the_pointer_is() {
        let t0 = Instant::now();
        let mut v = View::new();
        v.sync(&stack(&[(1, 0), (2, 0)]), t0, true);
        let t1 = at(t0, 1000);
        v.sync(&stack(&[(2, 0)]), t1, false);
        // Card 1 is leaving: it is still on the surface, and still not a target.
        assert_eq!(v.hit(10.0, 10.0, at(t1, 40)), None);
        // Card 2 is mid-slide upward from y = 48. Where it is now answers, not
        // where it was or where it is going.
        let top = v.slots.iter().find(|s| s.card.id == 2).unwrap().y.get(at(t1, 40));
        assert!(top < 48.0 && top > 0.0, "{top}");
        assert_eq!(v.hit(10.0, top + 5.0, at(t1, 40)), Some(2));
        assert_eq!(v.hit(10.0, top + CARD_BASE + 5.0, at(t1, 40)), None);
    }

    #[test]
    fn a_card_that_leaves_is_gone_once_its_leaving_is_over() {
        let t0 = Instant::now();
        let mut v = View::new();
        v.sync(&stack(&[(1, 0), (2, 0)]), t0, true);
        let t1 = at(t0, 500);
        v.sync(&stack(&[(2, 0)]), t1, false);
        assert!(v.slots.iter().any(|s| s.card.id == 1), "still on the surface while it leaves");
        v.sync(&stack(&[(2, 0)]), at(t1, 400), false);
        assert!(!v.slots.iter().any(|s| s.card.id == 1), "and gone after");
    }

    #[test]
    fn an_empty_surface_still_has_a_size() {
        let v = View::new();
        assert_eq!(v.size(Instant::now()), (W.ceil() as u32, 1));
        assert!(!v.animating(Instant::now()));
    }
}
