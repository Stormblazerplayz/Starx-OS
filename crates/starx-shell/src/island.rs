//! Punch-hole camera → Dynamic Island.
//!
//! A small circular lens sits top-left. Expanding grows the chrome to the
//! right so the lens stays pinned — Nimbus-style, reimplemented in Starx
//! idioms (tiny-skia, layer-shell, STARX_ANIM). First slice shows clock,
//! date, quiet toggle, and a notification glance.

use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, PixmapMut, Rect};

use crate::glass;
use crate::render;
use crate::text::Text;

/// Collapsed camera diameter / island height.
pub const H: f32 = 36.0;
/// Idle width — just the lens.
pub const COLLAPSED_W: f32 = 36.0;
/// Expanded island width (grows rightward from the lens).
pub const EXPANDED_W: f32 = 400.0;
/// Surface size matches expanded, so resize mid-anim is not needed.
pub const SURF_W: u32 = EXPANDED_W as u32 + 8;
pub const SURF_H: u32 = H as u32 + 8;
/// Wall-clock expand / collapse duration before STARX_ANIM.
pub const EXPAND_MS: f32 = 500.0;
/// How long after the pointer leaves before an unpinned island collapses.
pub const HOVER_GRACE_MS: f32 = 700.0;

const PAD: f32 = 4.0;
const LENS: f32 = 28.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hit {
    /// The lens or empty chrome — toggles expand/collapse.
    Body,
    /// Do Not Disturb chip.
    Quiet,
    /// Notification glance — opens the centre.
    Notify,
}

/// Snapshot of what the expanded island shows this frame.
pub struct Content<'a> {
    pub clock: &'a str,
    pub date: &'a str,
    pub quiet: bool,
    pub notify_n: usize,
    pub cpu: &'a str,
    pub mem: &'a str,
    pub accent: Color,
}

/// Progress 0..=1 through the expand (1 = fully open).
pub fn width_for(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    COLLAPSED_W + (EXPANDED_W - COLLAPSED_W) * t
}

/// Where the pill sits inside the surface.
pub fn pill_rect(w: f32) -> Rect {
    Rect::from_xywh(PAD, PAD, w, H).expect("pill")
}

pub fn hit(x: f64, y: f64, t: f32) -> Option<Hit> {
    let w = width_for(t);
    let r = pill_rect(w);
    if x < r.left() as f64
        || x > r.right() as f64
        || y < r.top() as f64
        || y > r.bottom() as f64
    {
        return None;
    }
    // Content chips only once mostly open.
    if t < 0.55 {
        return Some(Hit::Body);
    }
    let chips = chip_rects(w);
    if inside(x, y, chips.quiet) {
        return Some(Hit::Quiet);
    }
    if inside(x, y, chips.notify) {
        return Some(Hit::Notify);
    }
    Some(Hit::Body)
}

fn inside(x: f64, y: f64, r: Rect) -> bool {
    x >= r.left() as f64
        && x <= r.right() as f64
        && y >= r.top() as f64
        && y <= r.bottom() as f64
}

struct Chips {
    quiet: Rect,
    notify: Rect,
}

fn chip_rects(w: f32) -> Chips {
    let chip_h = 22.0;
    let cy = PAD + (H - chip_h) / 2.0;
    let notify_w = 64.0;
    let quiet_w = 52.0;
    let gap = 6.0;
    let right = PAD + w - 10.0;
    let notify = Rect::from_xywh(right - notify_w, cy, notify_w, chip_h).expect("n");
    let quiet = Rect::from_xywh(notify.left() - gap - quiet_w, cy, quiet_w, chip_h).expect("q");
    Chips { quiet, notify }
}

/// Draw the island into `pm`. `t` is expand progress (eased).
pub fn draw(
    pm: &mut Pixmap,
    text: &mut Text,
    t: f32,
    content: &Content<'_>,
    backdrop: Option<&glass::Backdrop<'_>>,
) {
    let t = t.clamp(0.0, 1.0);
    let w = width_for(t);
    let r = pill_rect(w);
    let radius = H / 2.0;

    pm.data_mut().fill(0);

    let Some(path) = render::round_rect(r, radius) else { return };
    render::pane(pm, &path, backdrop, (12, 12, 18), 230, 170);
    render::edge(pm, &path, r.top(), r.height());

    draw_lens(pm, r.left() + H / 2.0, r.top() + H / 2.0, content.accent);

    let fade = ((t - 0.28) / 0.55).clamp(0.0, 1.0);
    if fade <= 0.01 {
        return;
    }
    let a = (fade * 255.0) as u8;
    let mut pm_mut = pm.as_mut();
    draw_payload(&mut pm_mut, text, w, content, a);
}

fn draw_lens(pm: &mut Pixmap, cx: f32, cy: f32, accent: Color) {
    fill_circle(pm, cx, cy, LENS / 2.0, Color::from_rgba8(18, 18, 24, 255));
    stroke_circle(
        pm,
        cx,
        cy,
        LENS / 2.0 - 1.0,
        Color::from_rgba8(
            (accent.red() * 255.0) as u8,
            (accent.green() * 255.0) as u8,
            (accent.blue() * 255.0) as u8,
            90,
        ),
        1.4,
    );
    fill_circle(pm, cx, cy, 7.0, Color::from_rgba8(55, 58, 70, 255));
    fill_circle(pm, cx - 2.0, cy - 2.5, 2.2, Color::from_rgba8(180, 185, 200, 160));
    fill_circle(pm, cx, cy, 3.2, Color::from_rgba8(8, 8, 12, 255));
}

fn draw_payload(
    pm: &mut PixmapMut<'_>,
    text: &mut Text,
    w: f32,
    content: &Content<'_>,
    a: u8,
) {
    let baseline = PAD + H * 0.68;
    let mut x = PAD + H + 6.0;
    let fg = Color::from_rgba8(244, 244, 245, a);
    let muted = Color::from_rgba8(160, 160, 170, a);

    text.draw(pm, content.clock, x, baseline, 13.0, true, fg);
    x += text.width(content.clock, 13.0, true) + 8.0;
    text.draw(pm, content.date, x, baseline, 11.0, false, muted);
    x += text.width(content.date, 11.0, false) + 12.0;

    let chips = chip_rects(w);
    let room = chips.quiet.left() - 8.0;
    if x + 8.0 < room {
        let pill = format!("{} · {}", content.cpu, content.mem);
        text.draw(pm, &pill, x, baseline, 11.0, false, muted);
    }

    draw_chip(
        pm,
        text,
        chips.quiet,
        if content.quiet { "DND" } else { "Audio" },
        content.quiet,
        content.accent,
        a,
    );
    let label = if content.notify_n == 0 {
        "Alerts".to_string()
    } else if content.notify_n == 1 {
        "1 new".to_string()
    } else {
        format!("{} new", content.notify_n.min(99))
    };
    draw_chip(pm, text, chips.notify, &label, content.notify_n > 0, content.accent, a);
}

fn draw_chip(
    pm: &mut PixmapMut<'_>,
    text: &mut Text,
    r: Rect,
    label: &str,
    lit: bool,
    accent: Color,
    a: u8,
) {
    let radius = r.height() / 2.0;
    let Some(path) = render::round_rect(r, radius) else { return };
    let fill = if lit {
        Color::from_rgba8(
            (accent.red() * 255.0) as u8,
            (accent.green() * 255.0) as u8,
            (accent.blue() * 255.0) as u8,
            (a as u16 * 200 / 255) as u8,
        )
    } else {
        Color::from_rgba8(255, 255, 255, (a as u16 * 28 / 255) as u8)
    };
    let mut paint = Paint::default();
    paint.set_color(fill);
    paint.anti_alias = true;
    pm.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        tiny_skia::Transform::identity(),
        None,
    );
    let tw = text.width(label, 10.0, true);
    let tx = r.left() + (r.width() - tw) / 2.0;
    let baseline = r.top() + r.height() * 0.72;
    let fg = if lit {
        Color::from_rgba8(255, 255, 255, a)
    } else {
        Color::from_rgba8(220, 220, 230, a)
    };
    text.draw(pm, label, tx, baseline, 10.0, true, fg);
}

fn fill_circle(pm: &mut Pixmap, cx: f32, cy: f32, radius: f32, color: Color) {
    let mut pb = PathBuilder::new();
    pb.push_circle(cx, cy, radius);
    let Some(path) = pb.finish() else { return };
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    pm.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        tiny_skia::Transform::identity(),
        None,
    );
}

fn stroke_circle(pm: &mut Pixmap, cx: f32, cy: f32, radius: f32, color: Color, width: f32) {
    let mut pb = PathBuilder::new();
    pb.push_circle(cx, cy, radius);
    let Some(path) = pb.finish() else { return };
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    pm.stroke_path(
        &path,
        &paint,
        &tiny_skia::Stroke { width, ..Default::default() },
        tiny_skia::Transform::identity(),
        None,
    );
}
