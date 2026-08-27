//! Bar layout and drawing.
//!
//! One `Layout` drives both painting and hit testing, so a tile can never be
//! drawn somewhere the click handler is not looking.

use tiny_skia::{
    Color, FillRule, GradientStop, LinearGradient, Paint, PathBuilder, Pixmap, Point, Rect,
    SpreadMode, Stroke, Transform,
};

use crate::apps::App;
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

/// What the cursor is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// The Starx button, which opens the application menu.
    Menu,
    Launch(usize),
    Window(usize),
}

#[derive(Clone, Copy)]
pub struct Launcher {
    pub label: &'static str,
    /// Candidate programs, best first; the first that resolves is used. A
    /// leading `~/` is expanded against $HOME.
    pub execs: &'static [&'static str],
    pub args: &'static [&'static str],
    /// Environment the program needs. Firefox, for one, only picks Wayland
    /// over XWayland when told to.
    pub env: &'static [(&'static str, &'static str)],
    pub(crate) icon: Icon,
    pub(crate) from: u32,
    pub(crate) to: u32,
}

#[derive(Clone, Copy)]
pub(crate) enum Icon {
    Terminal,
    Browser,
    Files,
    Editor,
    Calculator,
}

const WAYLAND_FF: &[(&str, &str)] = &[("MOZ_ENABLE_WAYLAND", "1")];
// Silences the WSL prompt, and asks Electron for Wayland rather than XWayland.
/// Programs unpacked into ~/.local/prefix need to find their libraries there.
const PREFIX_ENV: &[(&str, &str)] = &[("LD_LIBRARY_PATH", "~/.local/prefix/usr/lib/x86_64-linux-gnu")];

const VSCODE_ENV: &[(&str, &str)] = &[
    ("DONT_PROMPT_WSL_INSTALL", "1"),
    ("ELECTRON_OZONE_PLATFORM_HINT", "auto"),
    // native-keymap links libxkbfile, which is not installed system-wide.
    // apt-get download + dpkg-deb -x put it here without root; see README.
    ("LD_LIBRARY_PATH", "~/.local/prefix/usr/lib/x86_64-linux-gnu"),
];

pub const LAUNCHERS: &[Launcher] = &[
    Launcher {
        label: "Terminal",
        execs: &["foot", "alacritty", "kitty", "xterm"],
        // -T so the window is called Terminal rather than whichever of these
        // happened to be installed. All four accept it.
        args: &["-T", "Terminal"], env: &[],
        icon: Icon::Terminal, from: 0x22d3ee, to: 0x0ea5e9,
    },
    Launcher {
        label: "Browser",
        // The tarball under ~/.local/opt needs no root, so it is tried first.
        execs: &["~/.local/opt/firefox/firefox", "firefox", "epiphany-browser", "chromium"],
        args: &[], env: WAYLAND_FF,
        icon: Icon::Browser, from: 0x60a5fa, to: 0x2563eb,
    },
    Launcher {
        label: "Files",
        execs: &["~/.local/prefix/usr/bin/pcmanfm", "nautilus", "thunar", "pcmanfm", "nemo"],
        args: &[], env: PREFIX_ENV,
        icon: Icon::Files, from: 0x8b5cf6, to: 0x6366f1,
    },
    Launcher {
        label: "Editor",
        // VS Code ships a tarball too, so it needs no root either. Point at the
        // Electron binary, not bin/code: that wrapper detects WSL and asks an
        // interactive question, which would hang a launcher with no terminal.
        execs: &["~/.local/opt/vscode/code", "gnome-text-editor", "gedit", "mousepad", "kate"],
        args: &[], env: VSCODE_ENV,
        icon: Icon::Editor, from: 0xc4b5fd, to: 0xa78bfa,
    },
    Launcher {
        label: "Calculator",
        execs: &["~/.local/prefix/usr/bin/galculator", "gnome-calculator", "galculator", "kcalc"],
        args: &[], env: PREFIX_ENV,
        icon: Icon::Calculator, from: 0xf0abfc, to: 0xd946ef,
    },
];

/// An open window, as the shell sees it.
pub struct WinEntry {
    pub title: String,
    /// Opaque handle identifier, used to name this window to the compositor.
    pub id: String,
    pub focused: bool,
}

/// Computed positions for one frame's contents.
pub struct Layout {
    pub width: f32,
    menu_btn: Rect,
    pub tiles: Vec<Rect>,
    pub windows: Vec<Rect>,
    div_x: Vec<f32>,
    cpu_chip: Rect,
    mem_chip: Rect,
    clock_chip: Rect,
}

/// Titles run long; a taskbar chip needs a recognisable prefix, not the whole
/// string. Cut on a character boundary so multi-byte titles cannot panic.
pub fn short_title(t: &str) -> String {
    const MAX: usize = 16;
    if t.chars().count() <= MAX {
        return t.to_string();
    }
    let mut out: String = t.chars().take(MAX - 1).collect();
    out.push('\u{2026}');
    out
}

impl Layout {
    pub fn compute(
        text: &Text,
        stats: &Stats,
        clock: &str,
        date: &str,
        wins: &[WinEntry],
    ) -> Self {
        let mut x = PAD;
        let tile_y = (H - TILE) * 0.5;
        let chip_y = (H - CHIP_H) * 0.5;
        let mut div_x = Vec::new();

        let menu_btn = Rect::from_xywh(x, tile_y, TILE, TILE).unwrap();
        x += TILE + TILE_GAP + 4.0;
        div_x.push(x - (TILE_GAP + 4.0) * 0.5);

        let mut tiles = Vec::with_capacity(LAUNCHERS.len());
        for _ in LAUNCHERS {
            tiles.push(Rect::from_xywh(x, tile_y, TILE, TILE).unwrap());
            x += TILE + TILE_GAP;
        }
        x -= TILE_GAP;

        // Open windows, each a chip wide enough for its truncated title.
        let mut windows = Vec::with_capacity(wins.len());
        if !wins.is_empty() {
            x += SECTION_GAP;
            div_x.push(x - SECTION_GAP * 0.5);
            for w in wins {
                let label = short_title(&w.title);
                let cw = text.width(&label, 12.0, false) + 34.0;
                windows.push(Rect::from_xywh(x, chip_y, cw, CHIP_H).unwrap());
                x += cw + 5.0;
            }
            x -= 5.0;
        }
        x += SECTION_GAP;
        div_x.push(x - SECTION_GAP * 0.5);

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

        Self { width: x, menu_btn, tiles, windows, div_x, cpu_chip, mem_chip, clock_chip }
    }

    /// What sits at this point, if anything.
    pub fn hit(&self, x: f64, y: f64) -> Option<Target> {
        let inside = |r: &Rect| {
            x as f32 >= r.left()
                && x as f32 <= r.right()
                && y as f32 >= r.top()
                && y as f32 <= r.bottom()
        };
        if inside(&self.menu_btn) {
            return Some(Target::Menu);
        }
        if let Some(i) = self.tiles.iter().position(inside) {
            return Some(Target::Launch(i));
        }
        self.windows.iter().position(inside).map(Target::Window)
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
pub(crate) fn round_rect(r: Rect, radius: f32) -> Option<tiny_skia::Path> {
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

pub(crate) fn fill(pm: &mut Pixmap, path: &tiny_skia::Path, paint: &Paint) {
    pm.fill_path(path, paint, FillRule::Winding, Transform::identity(), None);
}

pub(crate) fn solid(color: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(color);
    p.anti_alias = true;
    p
}

pub(crate) fn gradient(r: Rect, from: u32, to: u32) -> Paint<'static> {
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
pub(crate) fn icon(pm: &mut Pixmap, r: Rect, which: Icon, color: Color) {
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

#[allow(clippy::too_many_arguments)]
pub fn draw(
    pm: &mut Pixmap,
    text: &mut Text,
    layout: &Layout,
    stats: &Stats,
    clock: &str,
    date: &str,
    wins: &[WinEntry],
    hover: Option<Target>,
    available: &[bool],
    accent: Color,
) {
    pm.fill(Color::TRANSPARENT);

    let bar = Rect::from_xywh(0.0, 0.0, layout.width, H).unwrap();

    // Panel: charcoal glass, with the border itself carrying the specular
    // falloff. A separate straight highlight bar cannot follow the corner
    // curve and leaves a notch where it stops.
    if let Some(p) = round_rect(bar, RADIUS) {
        fill(pm, &p, &solid(Color::from_rgba8(18, 19, 28, 224)));

        let mut edge = Paint::default();
        edge.anti_alias = true;
        if let Some(sh) = LinearGradient::new(
            Point::from_xy(0.0, 0.0),
            Point::from_xy(0.0, H),
            vec![
                GradientStop::new(0.0, Color::from_rgba8(255, 255, 255, 64)),
                GradientStop::new(0.45, Color::from_rgba8(255, 255, 255, 22)),
                GradientStop::new(1.0, Color::from_rgba8(255, 255, 255, 12)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        ) {
            edge.shader = sh;
        }
        pm.stroke_path(
            &p,
            &edge,
            &Stroke { width: 1.2, ..Default::default() },
            Transform::identity(),
            None,
        );
    }

    // Section dividers.
    for dx in &layout.div_x {
        if let Some(r) = Rect::from_xywh(*dx, 13.0, 1.0, H - 26.0) {
            fill(pm, &round_rect(r, 0.5).unwrap(), &solid(Color::from_rgba8(255, 255, 255, 26)));
        }
    }

    // The Starx button. Its mark is four rounded squares — a nod to the
    // wallpaper's capsules rather than an icon borrowed from anywhere.
    {
        let r = layout.menu_btn;
        let lifted = if hover == Some(Target::Menu) {
            Rect::from_xywh(r.left(), r.top() - 1.5, r.width(), r.height()).unwrap_or(r)
        } else {
            r
        };
        if let Some(p) = round_rect(lifted, TILE_RADIUS) {
            fill(pm, &p, &gradient(lifted, 0x8b5cf6, 0x22d3ee));
        }
        let (cx, cy) = (
            lifted.left() + lifted.width() * 0.5,
            lifted.top() + lifted.height() * 0.5,
        );
        let ink = solid(Color::from_rgba8(12, 13, 20, 235));
        for (dx, dy) in [(-4.0_f32, -4.0_f32), (4.0, -4.0), (-4.0, 4.0), (4.0, 4.0)] {
            if let Some(q) = Rect::from_xywh(cx + dx - 3.4, cy + dy - 3.4, 6.8, 6.8)
                .and_then(|q| round_rect(q, 2.0))
            {
                fill(pm, &q, &ink);
            }
        }
    }

    // Launchers. A program that is not installed gets a flat grey tile rather
    // than its gradient, so the bar never offers an action it cannot perform.
    for (i, (l, r)) in LAUNCHERS.iter().zip(&layout.tiles).enumerate() {
        let live = available.get(i).copied().unwrap_or(true);
        let lifted = if live && hover == Some(Target::Launch(i)) {
            Rect::from_xywh(r.left(), r.top() - 1.5, r.width(), r.height()).unwrap_or(*r)
        } else {
            *r
        };
        if let Some(p) = round_rect(lifted, TILE_RADIUS) {
            if live {
                fill(pm, &p, &gradient(lifted, l.from, l.to));
            } else {
                fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 20)));
            }
        }
        let ink = if live {
            Color::from_rgba8(12, 13, 20, 235)
        } else {
            Color::from_rgba8(150, 158, 182, 190)
        };
        icon(pm, lifted, l.icon, ink);
    }

    // Open windows: a chip each, accented and brighter when focused, with a
    // running underline so an unfocused window still reads as open.
    for (i, (w, r)) in wins.iter().zip(&layout.windows).enumerate() {
        let hot = hover == Some(Target::Window(i));
        let bg = if w.focused {
            Color::from_rgba8(
                (accent.red() * 255.0) as u8,
                (accent.green() * 255.0) as u8,
                (accent.blue() * 255.0) as u8,
                if hot { 84 } else { 62 },
            )
        } else {
            Color::from_rgba8(255, 255, 255, if hot { 34 } else { 16 })
        };
        if let Some(p) = round_rect(*r, CHIP_RADIUS) {
            fill(pm, &p, &solid(bg));
        }

        let dot_c = accent;
        if let Some(p) = round_rect(
            Rect::from_xywh(r.left() + 10.0, r.top() + r.height() * 0.5 - 3.0, 6.0, 6.0).unwrap(),
            3.0,
        ) {
            fill(
                pm,
                &p,
                &solid(if w.focused { dot_c } else { Color::from_rgba8(140, 148, 172, 255) }),
            );
        }

        let label = short_title(&w.title);
        text.draw(
            &mut pm.as_mut(),
            &label,
            r.left() + 24.0,
            r.top() + 19.5,
            12.0,
            false,
            if w.focused {
                Color::from_rgba8(236, 240, 250, 255)
            } else {
                Color::from_rgba8(178, 185, 205, 255)
            },
        );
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

// ------------------------------------------------------------------- menu

pub const MENU_W: f32 = 360.0;
pub const MENU_H: f32 = 440.0;
const MENU_PAD: f32 = 10.0;
const SEARCH_H: f32 = 38.0;
const ROW_H: f32 = 34.0;

/// How many result rows fit.
pub fn menu_rows() -> usize {
    ((MENU_H - MENU_PAD * 3.0 - SEARCH_H) / ROW_H) as usize
}

/// Which result row is at this point, in menu-local coordinates.
pub fn menu_hit(x: f64, y: f64) -> Option<usize> {
    let top = MENU_PAD * 2.0 + SEARCH_H;
    if (x as f32) < MENU_PAD || x as f32 > MENU_W - MENU_PAD || (y as f32) < top {
        return None;
    }
    let idx = ((y as f32 - top) / ROW_H) as usize;
    (idx < menu_rows()).then_some(idx)
}

/// Draw the application menu.
///
/// `sel` is the keyboard selection and `scroll` the index of the first visible
/// row, so a long list stays navigable without a scrollbar.
pub fn draw_menu(
    pm: &mut Pixmap,
    text: &mut Text,
    apps: &[&App],
    query: &str,
    sel: usize,
    scroll: usize,
    hover: Option<usize>,
    accent: Color,
) {
    pm.fill(Color::TRANSPARENT);
    let panel = Rect::from_xywh(0.0, 0.0, MENU_W, MENU_H).unwrap();

    if let Some(p) = round_rect(panel, 16.0) {
        fill(pm, &p, &solid(Color::from_rgba8(18, 19, 28, 240)));
        let mut edge = Paint::default();
        edge.anti_alias = true;
        if let Some(sh) = LinearGradient::new(
            Point::from_xy(0.0, 0.0),
            Point::from_xy(0.0, MENU_H),
            vec![
                GradientStop::new(0.0, Color::from_rgba8(255, 255, 255, 60)),
                GradientStop::new(1.0, Color::from_rgba8(255, 255, 255, 12)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        ) {
            edge.shader = sh;
        }
        pm.stroke_path(
            &p,
            &edge,
            &Stroke { width: 1.2, ..Default::default() },
            Transform::identity(),
            None,
        );
    }

    // Search field.
    let search = Rect::from_xywh(MENU_PAD, MENU_PAD, MENU_W - MENU_PAD * 2.0, SEARCH_H).unwrap();
    if let Some(p) = round_rect(search, 10.0) {
        fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 18)));
    }
    let (shown, colour) = if query.is_empty() {
        ("Search applications".to_string(), Color::from_rgba8(130, 138, 162, 255))
    } else {
        (query.to_string(), Color::from_rgba8(236, 240, 250, 255))
    };
    text.draw(&mut pm.as_mut(), &shown, search.left() + 12.0, search.top() + 25.0, 13.0, false, colour);
    if !query.is_empty() {
        // Caret, so the field reads as focused.
        let w = text.width(query, 13.0, false);
        if let Some(c) = Rect::from_xywh(search.left() + 13.0 + w, search.top() + 10.0, 1.6, 18.0)
            .and_then(|r| round_rect(r, 0.8))
        {
            fill(pm, &c, &solid(accent));
        }
    }

    // Results.
    let top = MENU_PAD * 2.0 + SEARCH_H;
    let visible = menu_rows();
    if apps.is_empty() {
        text.draw(
            &mut pm.as_mut(),
            "No matches",
            MENU_PAD + 12.0,
            top + 24.0,
            13.0,
            false,
            Color::from_rgba8(130, 138, 162, 255),
        );
        return;
    }

    for row in 0..visible {
        let Some(app) = apps.get(scroll + row) else { break };
        let r = Rect::from_xywh(MENU_PAD, top + row as f32 * ROW_H, MENU_W - MENU_PAD * 2.0, ROW_H - 2.0)
            .unwrap();

        let selected = scroll + row == sel;
        let hovered = hover == Some(row);
        if selected || hovered {
            let a = if selected { 70 } else { 30 };
            if let Some(p) = round_rect(r, 8.0) {
                fill(pm, &p, &solid(Color::from_rgba8(
                    (accent.red() * 255.0) as u8,
                    (accent.green() * 255.0) as u8,
                    (accent.blue() * 255.0) as u8,
                    a,
                )));
            }
        }

        // A small accent dot stands in for an icon; .desktop icon themes are a
        // whole lookup system and not worth pulling in for this.
        if let Some(d) = Rect::from_xywh(r.left() + 11.0, r.top() + ROW_H * 0.5 - 4.0, 7.0, 7.0)
            .and_then(|q| round_rect(q, 3.5))
        {
            let c = if selected {
                Color::from_rgba8(147, 197, 253, 255)
            } else {
                Color::from_rgba8(110, 118, 145, 255)
            };
            fill(pm, &d, &solid(c));
        }

        text.draw(
            &mut pm.as_mut(),
            &app.name,
            r.left() + 28.0,
            r.top() + 22.0,
            13.0,
            selected,
            if selected {
                Color::from_rgba8(240, 244, 252, 255)
            } else {
                Color::from_rgba8(198, 205, 224, 255)
            },
        );
    }
}
