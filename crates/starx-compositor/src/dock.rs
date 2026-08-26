//! The dock: launchers, a live window list, and a clock.
//!
//! Everything here does something. The launcher tiles spawn processes, the
//! window tiles focus and raise real windows, and the clock reads the system
//! clock. Indicators that would need hardware this machine does not have
//! (battery, radios) are deliberately absent rather than drawn as decoration —
//! see `indicators` for what gets added once Starx runs on metal.
//!
//! Rendered on the CPU into one premultiplied texture and composited above the
//! windows. It is regenerated only when its contents change — a new window, a
//! focus change, or the displayed second ticking over.

use std::fmt::Write as _;

// ------------------------------------------------------------------ layout

/// Bar height.
pub const H: i32 = 44;
/// Inner padding.
pub const PAD: i32 = 6;
/// Launcher / window tile edge.
pub const TILE: i32 = 32;
/// Tile pitch.
pub const SLOT: i32 = 36;
/// Gap either side of a section divider.
pub const GAP: i32 = 10;
/// gap.edge — nothing touches a screen edge.
pub const EDGE_GAP: i32 = 16;

const PANEL_RADIUS: f32 = 14.0;
const TILE_RADIUS: f32 = 8.0;
const CLOCK_W: i32 = 76;

// Palette, matching the wallpaper.
const VIOLET: [f32; 3] = [0.545, 0.361, 0.965];
const SKY: [f32; 3] = [0.353, 0.647, 0.925];
const CYAN: [f32; 3] = [0.055, 0.647, 0.914];
const MAGENTA: [f32; 3] = [0.851, 0.275, 0.937];
const LAVENDER: [f32; 3] = [0.769, 0.710, 0.992];

#[derive(Clone, Copy)]
enum Glyph {
    Terminal,
    Browser,
    Files,
    Editor,
    Calculator,
}

/// A launcher. `exec` is resolved on PATH; a missing binary fails to spawn and
/// is reported, so an uninstalled app is harmless rather than a crash.
pub struct Item {
    pub label: &'static str,
    pub exec: &'static str,
    tint: [f32; 3],
    glyph: Glyph,
}

pub const ITEMS: &[Item] = &[
    Item { label: "Terminal", exec: "foot", tint: CYAN, glyph: Glyph::Terminal },
    Item { label: "Browser", exec: "epiphany-browser", tint: SKY, glyph: Glyph::Browser },
    Item { label: "Files", exec: "nautilus", tint: VIOLET, glyph: Glyph::Files },
    Item { label: "Editor", exec: "gnome-text-editor", tint: LAVENDER, glyph: Glyph::Editor },
    Item { label: "Calculator", exec: "gnome-calculator", tint: MAGENTA, glyph: Glyph::Calculator },
];

/// What sits under the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// Spawn `ITEMS[i]`.
    Launch(usize),
    /// Focus and raise the i-th open window.
    Window(usize),
}

/// Everything the dock draws that can change between frames.
pub struct State {
    /// One entry per open window; true if it currently holds keyboard focus.
    pub windows: Vec<bool>,
    pub clock: String,
    pub date: String,
}

/// Total width for `n` open windows.
pub fn width(n_windows: usize) -> i32 {
    let launchers = ITEMS.len() as i32 * SLOT - (SLOT - TILE);
    let mut w = PAD + launchers;
    if n_windows > 0 {
        w += GAP * 2 + 1 + n_windows as i32 * SLOT - (SLOT - TILE);
    }
    w + GAP * 2 + 1 + CLOCK_W + PAD
}

/// Hit test in dock-local coordinates.
pub fn hit(x: f64, y: f64, n_windows: usize) -> Option<Target> {
    if y < 0.0 || y >= H as f64 || x < 0.0 || x >= width(n_windows) as f64 {
        return None;
    }

    let launchers_end = PAD + ITEMS.len() as i32 * SLOT - (SLOT - TILE);
    let in_row = |x: f64, start: i32, count: usize| -> Option<usize> {
        let rel = x - start as f64;
        if rel < 0.0 {
            return None;
        }
        let idx = (rel / SLOT as f64) as usize;
        if idx >= count {
            return None;
        }
        // Reject the gaps, so a click lands on a tile or nowhere.
        (rel - idx as f64 * SLOT as f64 <= TILE as f64).then_some(idx)
    };

    if let Some(i) = in_row(x, PAD, ITEMS.len()) {
        return Some(Target::Launch(i));
    }
    if n_windows > 0 {
        let start = launchers_end + GAP * 2 + 1;
        if let Some(i) = in_row(x, start, n_windows) {
            return Some(Target::Window(i));
        }
    }
    None
}

// -------------------------------------------------------------------- font

/// 5x7 bitmaps for the only characters the clock needs.
fn glyph_rows(ch: char) -> Option<[u8; 7]> {
    Some(match ch {
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
        '3' => [0b11111, 0b00010, 0b00100, 0b00010, 0b00001, 0b10001, 0b01110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        ':' => [0b00000, 0b00100, 0b00100, 0b00000, 0b00100, 0b00100, 0b00000],
        '/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        '-' => [0b00000, 0b00000, 0b00000, 0b01110, 0b00000, 0b00000, 0b00000],
        ' ' => [0; 7],
        _ => return None,
    })
}

/// Width in pixels of `s` at the given scale, including inter-character gaps.
fn text_width(s: &str, scale: i32) -> i32 {
    let n = s.chars().count() as i32;
    if n == 0 { 0 } else { n * 5 * scale + (n - 1) * scale }
}

/// Is (x, y) inside a glyph of `s` drawn with its top-left at the origin?
fn text_covers(s: &str, scale: i32, x: i32, y: i32) -> bool {
    if y < 0 || y >= 7 * scale {
        return false;
    }
    let row = (y / scale) as usize;
    let advance = 6 * scale;
    for (i, ch) in s.chars().enumerate() {
        let ox = i as i32 * advance;
        if x < ox || x >= ox + 5 * scale {
            continue;
        }
        if let Some(rows) = glyph_rows(ch) {
            let col = (x - ox) / scale;
            return rows[row] & (1 << (4 - col)) != 0;
        }
    }
    false
}

// --------------------------------------------------------------- distances

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn sd_round_rect(px: f32, py: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let qx = px.abs() - hw + r;
    let qy = py.abs() - hh + r;
    (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - r
}

fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (pax, pay) = (px - ax, py - ay);
    let (bax, bay) = (bx - ax, by - ay);
    let h = ((pax * bax + pay * bay) / (bax * bax + bay * bay)).clamp(0.0, 1.0);
    ((pax - bax * h).powi(2) + (pay - bay * h).powi(2)).sqrt()
}

fn glyph_alpha(g: Glyph, x: f32, y: f32) -> f32 {
    let aa = |d: f32| 1.0 - smoothstep(-0.7, 0.7, d);
    match g {
        Glyph::Terminal => {
            // Chevron and underscore.
            let c1 = sd_segment(x, y, -6.0, -4.5, -1.0, 0.0) - 1.2;
            let c2 = sd_segment(x, y, -1.0, 0.0, -6.0, 4.5) - 1.2;
            let bar = sd_segment(x, y, 1.5, 4.5, 6.5, 4.5) - 1.2;
            aa(c1).max(aa(c2)).max(aa(bar))
        }
        Glyph::Browser => {
            // Globe: ring, equator, and a meridian ellipse, clipped inside.
            let r = (x * x + y * y).sqrt();
            let inside = 1.0 - smoothstep(6.2, 7.2, r);
            let ring = aa((r - 6.8).abs() - 1.1);
            let equator = aa(sd_segment(x, y, -6.2, 0.0, 6.2, 0.0) - 0.9) * inside;
            let e = ((x / 0.42).powi(2) + y * y).sqrt() - 6.8;
            let meridian = aa(e.abs() - 0.9) * inside;
            ring.max(equator).max(meridian)
        }
        Glyph::Files => {
            // Solid folder: tab unioned with body. Filled shapes survive small
            // sizes far better than outlines.
            let tab = sd_round_rect(x + 3.2, y - 4.6, 3.4, 1.5, 0.8);
            let body = sd_round_rect(x, y + 0.8, 7.0, 4.8, 1.4);
            aa(body.min(tab))
        }
        Glyph::Editor => {
            // A page with text lines.
            let page = sd_round_rect(x, y, 5.4, 7.2, 1.4);
            let clip = 1.0 - smoothstep(-0.5, 0.5, page);
            let mut a = aa(page.abs() - 1.0);
            for (i, w) in [3.2_f32, 3.2, 2.2].iter().enumerate() {
                let ly = -3.2 + i as f32 * 3.2;
                a = a.max(aa(sd_segment(x, y, -*w, ly, *w, ly) - 0.8) * clip);
            }
            a
        }
        Glyph::Calculator => {
            // Body, screen, and four keys.
            let body = sd_round_rect(x, y, 5.8, 7.2, 1.6);
            let mut a = aa(body.abs() - 1.0);
            a = a.max(aa(sd_round_rect(x, y + 4.2, 3.6, 1.5, 0.6)));
            for ky in [-0.4_f32, 3.0] {
                for kx in [-2.6_f32, 2.6] {
                    let d = ((x - kx).powi(2) + (y - ky).powi(2)).sqrt() - 1.15;
                    a = a.max(aa(d));
                }
            }
            a
        }
    }
}

/// A tiny window — frame plus titlebar rule — for the window-list tiles.
fn window_glyph(x: f32, y: f32) -> f32 {
    let aa = |d: f32| 1.0 - smoothstep(-0.7, 0.7, d);
    let frame = sd_round_rect(x, y, 6.8, 5.2, 1.2);
    let clip = 1.0 - smoothstep(-0.5, 0.5, frame);
    let bar = aa(sd_segment(x, y, -6.8, -2.2, 6.8, -2.2) - 0.7) * clip;
    aa(frame.abs() - 1.0).max(bar)
}

// ------------------------------------------------------------------ render

/// Format the current local time as `("HH:MM:SS", "YYYY/MM/DD")`.
///
/// Uses `localtime_r` so the displayed time honours the machine's timezone —
/// `SystemTime` alone is UTC and would be wrong for most of the world.
pub fn now() -> (String, String) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs as *const i64 as *const libc::time_t, &mut tm) };

    let mut clock = String::new();
    let _ = write!(clock, "{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec);
    let mut date = String::new();
    let _ = write!(
        date,
        "{:04}/{:02}/{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday
    );
    (clock, date)
}

/// The dock as a premultiplied ARGB8888 buffer, with its dimensions.
pub fn generate(state: &State) -> (Vec<u8>, i32, i32) {
    let n_win = state.windows.len();
    let w = width(n_win);
    let h = H;
    let cy = h as f32 * 0.5;

    let launchers_end = PAD + ITEMS.len() as i32 * SLOT - (SLOT - TILE);
    let win_start = launchers_end + GAP * 2 + 1;
    let win_end = if n_win > 0 {
        win_start + n_win as i32 * SLOT - (SLOT - TILE)
    } else {
        launchers_end
    };
    let div1_x = launchers_end + GAP;
    let div2_x = win_end + GAP;
    let clock_x = div2_x + GAP;

    // Clock text placement, centred in its chip.
    let (cw, dw) = (text_width(&state.clock, 2), text_width(&state.date, 1));
    let clock_tx = clock_x + (CLOCK_W - cw) / 2;
    let date_tx = clock_x + (CLOCK_W - dw) / 2;
    let clock_ty = 8;
    let date_ty = 26;

    let mut buf = Vec::with_capacity((w * h * 4) as usize);

    for y in 0..h {
        let py = y as f32 + 0.5;
        for x in 0..w {
            let px = x as f32 + 0.5;

            let d = sd_round_rect(px - w as f32 * 0.5, py - cy, w as f32 * 0.5, cy, PANEL_RADIUS);
            let inside = 1.0 - smoothstep(-1.0, 1.0, d);
            if inside <= 0.002 {
                buf.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }

            // Dark translucent panel with a lit top edge.
            let mut rgb = [0.086_f32, 0.090, 0.118];
            let mut alpha = 0.88_f32;
            let edge = 1.0 - smoothstep(0.0, 1.6, d.abs());
            let from_top = 1.0 - smoothstep(0.0, h as f32 * 0.8, py);
            let spec = edge * (0.06 + 0.14 * from_top);
            for c in rgb.iter_mut() {
                *c += spec;
            }
            alpha = (alpha + edge * 0.10).min(1.0);

            // Section dividers.
            for dx in [div1_x, div2_x] {
                if (x - dx).abs() == 0 && y > 10 && y < h - 10 {
                    for c in rgb.iter_mut() {
                        *c += 0.10;
                    }
                }
            }

            // Launcher tiles.
            for (i, item) in ITEMS.iter().enumerate() {
                let tcx = PAD as f32 + TILE as f32 * 0.5 + i as f32 * SLOT as f32;
                let half = TILE as f32 * 0.5;
                let td = sd_round_rect(px - tcx, py - cy, half, half, TILE_RADIUS);
                let t_in = 1.0 - smoothstep(-1.0, 1.0, td);
                if t_in <= 0.002 {
                    continue;
                }
                for c in 0..3 {
                    rgb[c] = rgb[c] * (1.0 - t_in) + item.tint[c] * 0.88 * t_in;
                }
                alpha = (alpha * (1.0 - t_in) + 1.0 * t_in).min(1.0);

                let ga = glyph_alpha(item.glyph, px - tcx, py - cy);
                if ga > 0.0 {
                    let luma =
                        0.2126 * item.tint[0] + 0.7152 * item.tint[1] + 0.0722 * item.tint[2];
                    let ink = if luma > 0.5 { 0.05_f32 } else { 0.97 };
                    for c in rgb.iter_mut() {
                        *c = *c * (1.0 - ga) + ink * ga;
                    }
                }
            }

            // Open-window tiles: filled when focused, outlined when not, with a
            // running indicator underneath either way.
            for (i, focused) in state.windows.iter().enumerate() {
                let tcx = win_start as f32 + TILE as f32 * 0.5 + i as f32 * SLOT as f32;
                let half = TILE as f32 * 0.5;
                let td = sd_round_rect(px - tcx, py - cy + 1.5, half, half - 3.0, TILE_RADIUS);
                let t_in = 1.0 - smoothstep(-1.0, 1.0, td);
                if t_in > 0.002 {
                    let tint = if *focused { SKY } else { [0.35_f32, 0.37, 0.45] };
                    let fill = if *focused { 0.85 } else { 0.30 };
                    for c in 0..3 {
                        rgb[c] = rgb[c] * (1.0 - t_in * fill) + tint[c] * t_in * fill;
                    }
                    alpha = (alpha * (1.0 - t_in) + 1.0 * t_in).min(1.0);

                    let ga = window_glyph(px - tcx, py - cy + 1.5);
                    if ga > 0.0 {
                        // Dark ink on the bright focused tile, light on dim.
                        let ink = if *focused { 0.05_f32 } else { 0.88 };
                        for c in rgb.iter_mut() {
                            *c = *c * (1.0 - ga) + ink * ga;
                        }
                    }
                }
                // Running dot.
                let dot = sd_round_rect(px - tcx, py - (h as f32 - 5.0), 5.0, 1.4, 1.4);
                let d_in = 1.0 - smoothstep(-0.8, 0.8, dot);
                if d_in > 0.002 {
                    let tint = if *focused { SKY } else { [0.45_f32, 0.47, 0.55] };
                    for c in 0..3 {
                        rgb[c] = rgb[c] * (1.0 - d_in) + tint[c] * d_in;
                    }
                }
            }

            // Clock text.
            let xi = x;
            let yi = y;
            if text_covers(&state.clock, 2, xi - clock_tx, yi - clock_ty) {
                for c in rgb.iter_mut() {
                    *c = 0.96;
                }
                alpha = 1.0;
            } else if text_covers(&state.date, 1, xi - date_tx, yi - date_ty) {
                for c in rgb.iter_mut() {
                    *c = 0.62;
                }
                alpha = 1.0;
            }

            let a = (alpha * inside).clamp(0.0, 1.0);
            let to8 = |c: f32| (c.clamp(0.0, 1.0) * a * 255.0 + 0.5) as u8;
            buf.push(to8(rgb[2]));
            buf.push(to8(rgb[1]));
            buf.push(to8(rgb[0]));
            buf.push((a * 255.0 + 0.5) as u8);
        }
    }

    (buf, w, h)
}
