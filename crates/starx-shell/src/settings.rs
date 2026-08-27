//! The settings panel.
//!
//! A floating overlay, like the application menu, rather than a real window:
//! the shell speaks layer-shell and nothing else, and a panel that cannot be
//! buried under a window is the right shape for this anyway.
//!
//! Two rules hold everything here together. Nothing is displayed that was not
//! read from the running system — the same reason the bar has no battery
//! indicator. And nothing is offered as a control unless changing it actually
//! does something; a settings panel full of switches that do nothing is worse
//! than one with four that work.

use tiny_skia::{Color, Pixmap, Rect};

use crate::render::{fill, round_rect, solid};
use crate::sys::SystemInfo;
use crate::text::Text;

/// Marks the built-in menu entry. Not a path, and deliberately not one: it
/// must never resolve to something on disk that could be executed instead.
pub const MENU_ENTRY: &str = "starx:settings";

pub const W: f32 = 560.0;
pub const H: f32 = 400.0;

const NAV_W: f32 = 148.0;
const PAD: f32 = 14.0;
const ROW_H: f32 = 36.0;
const TITLE_H: f32 = 44.0;

fn fg() -> Color {
    Color::from_rgba8(236, 240, 250, 255)
}
fn dim() -> Color {
    Color::from_rgba8(130, 138, 162, 255)
}

/// The sections down the left-hand side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    About,
    Display,
    Network,
    Appearance,
}

impl Page {
    pub const ALL: [Page; 4] = [Page::About, Page::Display, Page::Network, Page::Appearance];

    fn label(self) -> &'static str {
        match self {
            Page::About => "About",
            Page::Display => "Display",
            Page::Network => "Network",
            Page::Appearance => "Appearance",
        }
    }
}

/// The accents on offer. Six, because a colour picker is a lot of interface
/// for a choice that only needs to look right.
pub const ACCENTS: [(&str, u32); 6] = [
    ("Cyan", 0x22d3ee),
    ("Blue", 0x3b82f6),
    ("Indigo", 0x6366f1),
    ("Violet", 0x8b5cf6),
    ("Magenta", 0xd946ef),
    ("Rose", 0xf43f5e),
];

/// What the user has chosen, and where it is kept.
///
/// Written to disk on every change rather than at exit: a compositor that is
/// killed rather than closed is the normal case here, and a preference that
/// does not survive that is not a preference.
#[derive(Clone, Copy)]
pub struct Theme {
    pub accent: u32,
    pub clock24: bool,
}

impl Default for Theme {
    fn default() -> Self {
        Self { accent: 0x3b82f6, clock24: false }
    }
}

fn config_path() -> Option<std::path::PathBuf> {
    let dir = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{}/.config", std::env::var("HOME").unwrap_or_default()));
    Some(std::path::PathBuf::from(dir).join("starx").join("settings"))
}

impl Theme {
    pub fn load() -> Self {
        let mut t = Theme::default();
        let Some(p) = config_path() else { return t };
        let Ok(text) = std::fs::read_to_string(p) else { return t };
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            match k.trim() {
                "accent" => {
                    if let Ok(n) = u32::from_str_radix(v.trim().trim_start_matches("0x"), 16) {
                        t.accent = n;
                    }
                }
                "clock24" => t.clock24 = v.trim() == "true",
                _ => {}
            }
        }
        t
    }

    pub fn save(&self) {
        let Some(p) = config_path() else { return };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(
            &p,
            format!("accent=0x{:06x}\nclock24={}\n", self.accent, self.clock24),
        );
    }

    pub fn accent_color(&self) -> Color {
        Color::from_rgba8(
            (self.accent >> 16) as u8,
            (self.accent >> 8) as u8,
            self.accent as u8,
            255,
        )
    }
}

/// What a click landed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Nav(usize),
    Accent(usize),
    ClockFormat,
    Close,
}

fn nav_rect(i: usize) -> Rect {
    Rect::from_xywh(PAD * 0.5, TITLE_H + i as f32 * ROW_H, NAV_W - PAD, ROW_H - 4.0).unwrap()
}

fn close_rect() -> Rect {
    Rect::from_xywh(W - 34.0, 12.0, 22.0, 22.0).unwrap()
}

fn accent_rect(i: usize) -> Rect {
    let x = NAV_W + PAD + i as f32 * 40.0;
    Rect::from_xywh(x, TITLE_H + 34.0, 30.0, 30.0).unwrap()
}

fn clock_rect() -> Rect {
    Rect::from_xywh(NAV_W + PAD, TITLE_H + 118.0, 120.0, 30.0).unwrap()
}

fn inside(r: &Rect, x: f32, y: f32) -> bool {
    x >= r.left() && x <= r.right() && y >= r.top() && y <= r.bottom()
}

/// Hit test in panel-local coordinates.
pub fn hit(x: f64, y: f64, page: Page) -> Option<Hit> {
    let (x, y) = (x as f32, y as f32);
    if inside(&close_rect(), x, y) {
        return Some(Hit::Close);
    }
    for i in 0..Page::ALL.len() {
        if inside(&nav_rect(i), x, y) {
            return Some(Hit::Nav(i));
        }
    }
    if page == Page::Appearance {
        for i in 0..ACCENTS.len() {
            if inside(&accent_rect(i), x, y) {
                return Some(Hit::Accent(i));
            }
        }
        if inside(&clock_rect(), x, y) {
            return Some(Hit::ClockFormat);
        }
    }
    None
}

/// One label/value pair, the unit the About and Network pages are built from.
fn field(pm: &mut Pixmap, text: &mut Text, x: f32, y: f32, label: &str, value: &str) {
    text.draw(&mut pm.as_mut(), label, x, y, 11.5, false, dim());
    text.draw(&mut pm.as_mut(), value, x, y + 17.0, 13.0, false, fg());
}

pub fn draw(
    pm: &mut Pixmap,
    text: &mut Text,
    page: Page,
    info: &SystemInfo,
    theme: &Theme,
    display: &str,
    hover: Option<Hit>,
) {
    pm.fill(Color::TRANSPARENT);
    let accent = theme.accent_color();

    if let Some(p) = round_rect(Rect::from_xywh(0.0, 0.0, W, H).unwrap(), 16.0) {
        fill(pm, &p, &solid(Color::from_rgba8(18, 19, 28, 244)));
    }

    text.draw(&mut pm.as_mut(), "Settings", PAD, 29.0, 15.0, true, fg());

    // Close.
    let c = close_rect();
    if hover == Some(Hit::Close) {
        if let Some(p) = round_rect(c, 6.0) {
            fill(pm, &p, &solid(Color::from_rgba8(244, 63, 94, 200)));
        }
    }
    text.draw(&mut pm.as_mut(), "x", c.left() + 8.0, c.top() + 16.0, 13.0, false, fg());

    // Nav.
    for (i, p) in Page::ALL.iter().enumerate() {
        let r = nav_rect(i);
        let selected = *p == page;
        if selected || hover == Some(Hit::Nav(i)) {
            let alpha = if selected { 30 } else { 14 };
            if let Some(path) = round_rect(r, 9.0) {
                fill(pm, &path, &solid(Color::from_rgba8(255, 255, 255, alpha)));
            }
        }
        if selected {
            // A bar in the accent, so the current page reads at a glance.
            if let Some(path) =
                Rect::from_xywh(r.left(), r.top() + 7.0, 3.0, r.height() - 14.0)
                    .and_then(|b| round_rect(b, 1.5))
            {
                fill(pm, &path, &solid(accent));
            }
        }
        let colour = if selected { fg() } else { dim() };
        text.draw(
            &mut pm.as_mut(),
            p.label(),
            r.left() + 14.0,
            r.top() + 21.0,
            13.0,
            selected,
            colour,
        );
    }

    let x = NAV_W + PAD;
    let mut y = TITLE_H + 12.0;

    match page {
        Page::About => {
            field(pm, text, x, y, "Operating system", &info.os);
            y += 46.0;
            field(pm, text, x, y, "Kernel", &info.kernel);
            y += 46.0;
            field(pm, text, x, y, "Processor", &format!("{} ({} cores)", info.cpu, info.cores));
            y += 46.0;
            field(pm, text, x, y, "Memory", &format!("{:.1} GB", info.mem_total_gb));
            y += 46.0;
            field(pm, text, x, y, "Uptime", &info.uptime);
        }
        Page::Display => {
            field(pm, text, x, y, "Resolution", display);
            y += 46.0;
            field(pm, text, x, y, "Compositor", "Starx");
            y += 46.0;
            field(pm, text, x, y, "Wayland display", &info.compositor);
            y += 52.0;
            text.draw(
                &mut pm.as_mut(),
                "Mode switching is not implemented yet, so",
                x,
                y,
                11.5,
                false,
                dim(),
            );
            text.draw(
                &mut pm.as_mut(),
                "this page reports rather than offers.",
                x,
                y + 15.0,
                11.5,
                false,
                dim(),
            );
        }
        Page::Network => {
            field(pm, text, x, y, "Address", &info.ip);
            y += 46.0;
            field(pm, text, x, y, "Default route via", &info.gateway_dev);
            y += 46.0;
            field(pm, text, x, y, "Name server", &info.dns);
            y += 52.0;
            text.draw(&mut pm.as_mut(), "Read from the kernel's own routing", x, y, 11.5, false, dim());
            text.draw(&mut pm.as_mut(), "table, not from a configuration file.", x, y + 15.0, 11.5, false, dim());
        }
        Page::Appearance => {
            text.draw(&mut pm.as_mut(), "Accent", x, y + 8.0, 11.5, false, dim());
            for (i, (_, rgb)) in ACCENTS.iter().enumerate() {
                let r = accent_rect(i);
                let col =
                    Color::from_rgba8((rgb >> 16) as u8, (rgb >> 8) as u8, *rgb as u8, 255);
                if let Some(p) = round_rect(r, 8.0) {
                    fill(pm, &p, &solid(col));
                }
                let chosen = *rgb == theme.accent;
                if chosen || hover == Some(Hit::Accent(i)) {
                    // A ring rather than a tick: it does not cover the colour
                    // being chosen.
                    let ring = Rect::from_xywh(
                        r.left() - 3.0,
                        r.top() - 3.0,
                        r.width() + 6.0,
                        r.height() + 6.0,
                    )
                    .and_then(|rr| round_rect(rr, 11.0));
                    if let Some(p) = ring {
                        let a = if chosen { 220 } else { 90 };
                        pm.stroke_path(
                            &p,
                            &solid(Color::from_rgba8(255, 255, 255, a)),
                            &tiny_skia::Stroke { width: 1.6, ..Default::default() },
                            tiny_skia::Transform::identity(),
                            None,
                        );
                    }
                }
            }

            text.draw(&mut pm.as_mut(), "Clock", x, TITLE_H + 104.0, 11.5, false, dim());
            let r = clock_rect();
            let bg = if hover == Some(Hit::ClockFormat) { 26 } else { 16 };
            if let Some(p) = round_rect(r, 9.0) {
                fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, bg)));
            }
            let label = if theme.clock24 { "24-hour" } else { "12-hour" };
            text.draw(&mut pm.as_mut(), label, r.left() + 14.0, r.top() + 20.0, 13.0, false, fg());

            text.draw(
                &mut pm.as_mut(),
                "Saved to ~/.config/starx/settings.",
                x,
                TITLE_H + 186.0,
                11.5,
                false,
                dim(),
            );
        }
    }
}
