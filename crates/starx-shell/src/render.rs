//! Bar layout and drawing.
//!
//! One `Layout` drives both painting and hit testing, so a tile can never be
//! drawn somewhere the click handler is not looking.

use tiny_skia::{
    Color, FillRule, GradientStop, LinearGradient, Paint, PathBuilder, Pixmap, Point, Rect,
    SpreadMode, Stroke, Transform,
};

use crate::sys::Stats;
use crate::text::Text;

// ------------------------------------------------------------------ layout

pub const H: f32 = 46.0;
const PAD: f32 = 7.0;
const TILE: f32 = 32.0;
const TILE_GAP: f32 = 6.0;
const SECTION_GAP: f32 = 12.0;
const CHIP_H: f32 = 30.0;
const RADIUS: f32 = 15.0;
const TILE_RADIUS: f32 = 9.0;
const CHIP_RADIUS: f32 = 9.0;

#[derive(Clone, Copy)]
pub struct Launcher {
    pub label: &'static str,
    pub exec: &'static str,
    pub args: &'static [&'static str],
    icon: Icon,
    from: u32,
    to: u32,
}

#[derive(Clone, Copy)]
enum Icon {
    Terminal,
    Browser,
    Files,
    Editor,
    Calculator,
}

pub const LAUNCHERS: &[Launcher] = &[
    Launcher { label: "Terminal", exec: "foot", args: &[], icon: Icon::Terminal, from: 0x22d3ee, to: 0x0ea5e9 },
    Launcher { label: "Browser", exec: "epiphany-browser", args: &[], icon: Icon::Browser, from: 0x60a5fa, to: 0x2563eb },
    Launcher { label: "Files", exec: "nautilus", args: &[], icon: Icon::Files, from: 0x8b5cf6, to: 0x6366f1 },
    Launcher { label: "Editor", exec: "gnome-text-editor", args: &[], icon: Icon::Editor, from: 0xc4b5fd, to: 0xa78bfa },
    Launcher { label: "Calculator", exec: "gnome-calculator", args: &[], icon: Icon::Calculator, from: 0xf0abfc, to: 0xd946ef },
];

/// Computed positions for one frame's contents.
pub struct Layout {
    pub width: f32,
    pub tiles: Vec<Rect>,
    cpu_chip: Rect,
    mem_chip: Rect,
    clock_chip: Rect,
}

impl Layout {
    pub fn compute(text: &Text, stats: &Stats, clock: &str, date: &str) -> Self {
        let mut x = PAD;
        let tile_y = (H - TILE) * 0.5;
        let chip_y = (H - CHIP_H) * 0.5;

        let mut tiles = Vec::with_capacity(LAUNCHERS.len());
        for _ in LAUNCHERS {
            tiles.push(Rect::from_xywh(x, tile_y, TILE, TILE).unwrap());
            x += TILE + TILE_GAP;
        }
        x -= TILE_GAP;
        x += SECTION_GAP;

        let chip = |text: &Text, s: &str, x: f32| -> Rect {
            let w = text.width(s, 12.0, false) + 20.0;
            Rect::from_xywh(x, chip_y, w, CHIP_H).unwrap()
        };

        let cpu_chip = chip(text, &stats.cpu_label(), x);
        x += cpu_chip.width() + 5.0;
        let mem_chip = chip(text, &stats.mem_label(), x);
        x += mem_chip.width() + SECTION_GAP;

        // The clock chip stacks time over date, so it is sized on the wider.
        let cw = text.width(clock, 15.0, true);
        let dw = text.width(date, 10.0, false);
        let clock_chip = Rect::from_xywh(x, chip_y, cw.max(dw) + 22.0, CHIP_H).unwrap();
        x += clock_chip.width() + PAD;

        Self { width: x, tiles, cpu_chip, mem_chip, clock_chip }
    }

    /// Which launcher is at this point, if any.
    pub fn hit(&self, x: f64, y: f64) -> Option<usize> {
        self.tiles.iter().position(|r| {
            x as f32 >= r.left() && x as f32 <= r.right() && y as f32 >= r.top() && y as f32 <= r.bottom()
        })
    }
}

// ------------------------------------------------------------------ shapes

fn rgb(hex: u32) -> Color {
    Color::from_rgba8(
        ((hex >> 16) & 0xff) as u8,
        ((hex >> 8) & 0xff) as u8,
        (hex & 0xff) as u8,
        255,
    )
}

/// Rounded rectangle as a path. Corner arcs use the standard circular cubic
/// constant, so they are visually indistinguishable from true quarter circles.
fn round_rect(r: Rect, radius: f32) -> Option<tiny_skia::Path> {
    const K: f32 = 0.552_284_75;
    let rad = radius.min(r.width() * 0.5).min(r.height() * 0.5);
    let c = rad * K;
    let (l, t, right, b) = (r.left(), r.top(), r.right(), r.bottom());

    let mut p = PathBuilder::new();
    p.move_to(l + rad, t);
    p.line_to(right - rad, t);
    p.cubic_to(right - rad + c, t, right, t + rad - c, right, t + rad);
    p.line_to(right, b - rad);
    p.cubic_to(right, b - rad + c, right - rad + c, b, right - rad, b);
    p.line_to(l + rad, b);
    p.cubic_to(l + rad - c, b, l, b - rad + c, l, b - rad);
    p.line_to(l, t + rad);
    p.cubic_to(l, t + rad - c, l + rad - c, t, l + rad, t);
    p.close();
    p.finish()
}

fn fill(pm: &mut Pixmap, path: &tiny_skia::Path, paint: &Paint) {
    pm.fill_path(path, paint, FillRule::Winding, Transform::identity(), None);
}

fn solid(color: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(color);
    p.anti_alias = true;
    p
}

fn gradient(r: Rect, from: u32, to: u32) -> Paint<'static> {
    let mut p = Paint::default();
    p.anti_alias = true;
    // Diagonal, matching the wallpaper capsules.
    if let Some(sh) = LinearGradient::new(
        Point::from_xy(r.left(), r.top()),
        Point::from_xy(r.right(), r.bottom()),
        vec![
            GradientStop::new(0.0, rgb(from)),
            GradientStop::new(1.0, rgb(to)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    ) {
        p.shader = sh;
    }
    p
}

// ------------------------------------------------------------------- icons

/// Draw an icon centred in `r`, sized to it. Stroked paths rather than filled
/// masks — they stay crisp at any size and read far better than the SDF glyphs
/// this replaced.
fn icon(pm: &mut Pixmap, r: Rect, which: Icon, color: Color) {
    let (cx, cy) = (r.left() + r.width() * 0.5, r.top() + r.height() * 0.5);
    let s = r.width() / 32.0; // design grid is 32px
    let paint = solid(color);
    let stroke = Stroke { width: 1.9 * s, line_cap: tiny_skia::LineCap::Round, ..Default::default() };
    let mut b = PathBuilder::new();

    match which {
        Icon::Terminal => {
            b.move_to(cx - 6.0 * s, cy - 4.5 * s);
            b.line_to(cx - 1.0 * s, cy);
            b.line_to(cx - 6.0 * s, cy + 4.5 * s);
            b.move_to(cx + 1.5 * s, cy + 4.5 * s);
            b.line_to(cx + 6.5 * s, cy + 4.5 * s);
        }
        Icon::Browser => {
            b.push_circle(cx, cy, 7.0 * s);
            b.move_to(cx - 7.0 * s, cy);
            b.line_to(cx + 7.0 * s, cy);
            // Meridian: two arcs approximated by cubics through the poles.
            b.move_to(cx, cy - 7.0 * s);
            b.cubic_to(cx - 4.6 * s, cy - 3.0 * s, cx - 4.6 * s, cy + 3.0 * s, cx, cy + 7.0 * s);
            b.move_to(cx, cy - 7.0 * s);
            b.cubic_to(cx + 4.6 * s, cy - 3.0 * s, cx + 4.6 * s, cy + 3.0 * s, cx, cy + 7.0 * s);
        }
        Icon::Files => {
            // Folder, filled — solid shapes read better than outlines at 32px.
            let mut f = PathBuilder::new();
            f.move_to(cx - 7.5 * s, cy - 5.5 * s);
            f.line_to(cx - 1.5 * s, cy - 5.5 * s);
            f.line_to(cx + 0.2 * s, cy - 3.4 * s);
            f.line_to(cx + 7.5 * s, cy - 3.4 * s);
            f.line_to(cx + 7.5 * s, cy + 5.8 * s);
            f.line_to(cx - 7.5 * s, cy + 5.8 * s);
            f.close();
            if let Some(p) = f.finish() {
                fill(pm, &p, &paint);
            }
            return;
        }
        Icon::Editor => {
            b.move_to(cx - 5.2 * s, cy - 7.2 * s);
            b.line_to(cx + 5.2 * s, cy - 7.2 * s);
            b.line_to(cx + 5.2 * s, cy + 7.2 * s);
            b.line_to(cx - 5.2 * s, cy + 7.2 * s);
            b.close();
            b.move_to(cx - 2.6 * s, cy - 3.2 * s);
            b.line_to(cx + 2.6 * s, cy - 3.2 * s);
            b.move_to(cx - 2.6 * s, cy);
            b.line_to(cx + 2.6 * s, cy);
            b.move_to(cx - 2.6 * s, cy + 3.2 * s);
            b.line_to(cx + 1.0 * s, cy + 3.2 * s);
        }
        Icon::Calculator => {
            b.move_to(cx - 5.6 * s, cy - 7.2 * s);
            b.line_to(cx + 5.6 * s, cy - 7.2 * s);
            b.line_to(cx + 5.6 * s, cy + 7.2 * s);
            b.line_to(cx - 5.6 * s, cy + 7.2 * s);
            b.close();
            b.move_to(cx - 3.0 * s, cy - 4.4 * s);
            b.line_to(cx + 3.0 * s, cy - 4.4 * s);
            for ky in [0.6_f32, 4.2] {
                for kx in [-2.6_f32, 2.6] {
                    b.move_to(cx + kx * s, cy + ky * s);
                    b.line_to(cx + kx * s + 0.01, cy + ky * s);
                }
            }
        }
    }

    if let Some(p) = b.finish() {
        pm.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
    }
}

// ------------------------------------------------------------------ drawing

pub fn draw(
    pm: &mut Pixmap,
    text: &mut Text,
    layout: &Layout,
    stats: &Stats,
    clock: &str,
    date: &str,
    hover: Option<usize>,
) {
    pm.fill(Color::TRANSPARENT);

    let bar = Rect::from_xywh(0.0, 0.0, layout.width, H).unwrap();

    // Panel: charcoal glass with a lit top edge.
    if let Some(p) = round_rect(bar, RADIUS) {
        fill(pm, &p, &solid(Color::from_rgba8(18, 19, 28, 224)));
        let mut edge = solid(Color::from_rgba8(255, 255, 255, 30));
        edge.anti_alias = true;
        pm.stroke_path(
            &p,
            &edge,
            &Stroke { width: 1.0, ..Default::default() },
            Transform::identity(),
            None,
        );
    }
    // Specular: a brighter hairline along the top only.
    if let Some(top) = Rect::from_xywh(RADIUS, 0.5, layout.width - RADIUS * 2.0, 1.0)
        .and_then(|r| round_rect(r, 0.5))
    {
        fill(pm, &top, &solid(Color::from_rgba8(255, 255, 255, 58)));
    }

    // Launchers.
    for (i, (l, r)) in LAUNCHERS.iter().zip(&layout.tiles).enumerate() {
        let lifted = if hover == Some(i) {
            Rect::from_xywh(r.left(), r.top() - 1.5, r.width(), r.height()).unwrap_or(*r)
        } else {
            *r
        };
        if let Some(p) = round_rect(lifted, TILE_RADIUS) {
            fill(pm, &p, &gradient(lifted, l.from, l.to));
        }
        icon(pm, lifted, l.icon, Color::from_rgba8(12, 13, 20, 235));
    }

    // Stat chips.
    let chip_bg = solid(Color::from_rgba8(255, 255, 255, 16));
    let dim = Color::from_rgba8(168, 176, 200, 255);
    for (rect, label) in [
        (layout.cpu_chip, stats.cpu_label()),
        (layout.mem_chip, stats.mem_label()),
    ] {
        if let Some(p) = round_rect(rect, CHIP_RADIUS) {
            fill(pm, &p, &chip_bg);
        }
        let tw = text.width(&label, 12.0, false);
        text.draw(
            &mut pm.as_mut(),
            &label,
            rect.left() + (rect.width() - tw) * 0.5,
            rect.top() + 19.5,
            12.0,
            false,
            dim,
        );
    }

    // Clock: time over date.
    if let Some(p) = round_rect(layout.clock_chip, CHIP_RADIUS) {
        fill(pm, &p, &chip_bg);
    }
    let r = layout.clock_chip;
    let cw = text.width(clock, 15.0, true);
    text.draw(
        &mut pm.as_mut(),
        clock,
        r.left() + (r.width() - cw) * 0.5,
        r.top() + 15.0,
        15.0,
        true,
        Color::from_rgba8(236, 238, 246, 255),
    );
    let dw = text.width(date, 10.0, false);
    text.draw(
        &mut pm.as_mut(),
        date,
        r.left() + (r.width() - dw) * 0.5,
        r.top() + 26.0,
        10.0,
        false,
        Color::from_rgba8(150, 158, 182, 255),
    );
}
