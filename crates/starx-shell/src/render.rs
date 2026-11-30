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
// The bar is a pill (radius = H / 2) and everything on it is rounder to match:
// the 2026-10-06 redesign ("aurora glass", Storm: green and blue, liquid glass).
const RADIUS: f32 = 23.0;
const TILE_RADIUS: f32 = 12.0;
const CHIP_RADIUS: f32 = 15.0;
/// How far in from the right-hand end of a window chip its close button
/// answers. The button is drawn smaller than this (see the chip loop): the
/// extra is so that aiming at the right edge of a chip is enough.
const CLOSE_ZONE: f32 = 26.0;

/// The two ends of the aurora: mint on the left, sky on the right.
pub(crate) const MINT: u32 = 0x34d399;
pub(crate) const SKY: u32 = 0x38bdf8;

// Status-cluster meters left the bar with the 2026-09-25 strip, but the rail
// height stays public: main.rs quantises CPU/mem into this many steps so the
// bar does not repaint on changes nobody can see.
pub const METER_H: f32 = 16.0;

/// How far a tile rises under the pointer. Small: the point is to acknowledge
/// the pointer, not to get out of its way.
const LIFT: f32 = 1.5;

/// What the cursor is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Target {
    /// The Starx button, which opens the application menu.
    Menu,
    Launch(usize),
    Window(usize),
    /// The close button over the right end of a window chip. It is only drawn
    /// while the pointer is on the chip, but it answers to a click whenever the
    /// pointer is on that end of it.
    WindowClose(usize),
    /// The volume chip: scrolled over to change it, clicked to mute.
    Volume,
    /// The network chip, which opens Settings where the network is set up.
    Net,
    /// The bell, which opens the notification centre.
    Bell,
    /// The clock, which opens the calendar.
    Clock,
}

/// An application that is open AND has a launcher on the bar: it is shown by its launcher icon glowing, not by a window chip.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Lit {
    pub launcher: usize,
    pub focused: bool,
    pub here: bool,
}

/// Which launcher an open window belongs to, if any. Only the browser for now (Storm, 2026-10-05: "just show the icon glowing").
pub fn launcher_for_app(app_id: &str) -> Option<usize> {
    let a = app_id.to_lowercase();
    if a.contains("firefox") {
        LAUNCHERS.iter().position(|l| l.label == "Browser")
    } else {
        None
    }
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
    /// Icon names or paths, best first. A themed name for anything installed
    /// from a package; a path for the tarball installs, which ship their
    /// artwork inside their own directory and register nothing.
    pub icons: &'static [&'static str],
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
    Bell,
}

/// What the bar's bell should say.
#[derive(Clone, Copy, Default)]
pub struct BellState {
    /// Anything in the centre at all. Drawn as a dot rather than a count: the
    /// number is in the panel, and a bar is a place for "there is something",
    /// not for arithmetic.
    pub any: bool,
    /// Do Not Disturb is on, so the bell is struck through.
    pub quiet: bool,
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
        icons: &["foot", "utilities-terminal", "terminal"],
        // -T so the window is called Terminal rather than whichever of these
        // happened to be installed. All four accept it.
        args: &["-T", "Terminal"], env: &[],
        icon: Icon::Terminal, from: 0x22d3ee, to: 0x0ea5e9,
    },
    Launcher {
        label: "Browser",
        // Starx's own browser first. Firefox/Chromium remain as fallbacks for
        // a host that has not installed starx-browser yet (dev under WSLg).
        execs: &[
            "starx-browser",
            "/usr/bin/starx-browser",
            "/opt/firefox/firefox",
            "firefox",
            "~/.local/opt/firefox/firefox",
            "chromium",
        ],
        icons: &[
            "starx-browser",
            "web-browser",
            "firefox",
            "/opt/firefox/browser/chrome/icons/default/default128.png",
            "~/.local/opt/firefox/browser/chrome/icons/default/default128.png",
        ],
        args: &[], env: &[],
        icon: Icon::Browser, from: 0x60a5fa, to: 0x2563eb,
    },
    Launcher {
        label: "Files",
        execs: &["~/.local/prefix/usr/bin/pcmanfm", "nautilus", "thunar", "pcmanfm", "nemo"],
        icons: &["pcmanfm", "system-file-manager", "folder"],
        args: &[], env: PREFIX_ENV,
        icon: Icon::Files, from: 0x8b5cf6, to: 0x6366f1,
    },
    Launcher {
        label: "Editor",
        // VS Code ships a tarball too, so it needs no root either. Point at the
        // Electron binary, not bin/code: that wrapper detects WSL and asks an
        // interactive question, which would hang a launcher with no terminal.
        execs: &["~/.local/opt/vscode/code", "gnome-text-editor", "gedit", "mousepad", "kate"],
        icons: &[
            "~/.local/opt/vscode/resources/app/resources/linux/code.png",
            "code",
            "visual-studio-code",
            "text-editor",
            "accessories-text-editor",
        ],
        args: &[], env: VSCODE_ENV,
        icon: Icon::Editor, from: 0xc4b5fd, to: 0xa78bfa,
    },
    Launcher {
        label: "Calculator",
        execs: &["~/.local/prefix/usr/bin/galculator", "gnome-calculator", "galculator", "kcalc"],
        icons: &["galculator", "accessories-calculator", "gnome-calculator"],
        args: &[], env: PREFIX_ENV,
        icon: Icon::Calculator, from: 0xf0abfc, to: 0xd946ef,
    },
];


/// What the pointer is doing to the bar, as amounts.
///
/// Hover is the one piece of feedback that happens on every single interaction,
/// so snapping it on and off is what makes an interface feel like a diagram.
/// Every target has an amount of its own, easing toward one while the pointer is
/// on it and back to zero when it is not -- so a pointer sweeping along a row of
/// tiles lights each in turn and lets each go, instead of handing one highlight
/// from the last to the next. Pressing is the same, on a second set of amounts.
#[derive(Clone, Default)]
pub struct Hover {
    hot: Vec<(Target, f32)>,
    pressed: Vec<(Target, f32)>,
}

impl Hover {
    pub fn new(hot: Vec<(Target, f32)>, pressed: Vec<(Target, f32)>) -> Self {
        Self { hot, pressed }
    }

    /// How lit this target should be, 0..1.
    pub fn mix(&self, target: Target) -> f32 {
        self.hot.iter().find(|(t, _)| *t == target).map(|(_, v)| *v).unwrap_or(0.0)
    }

    /// How far it is pressed in, 0..1.
    pub fn press(&self, target: Target) -> f32 {
        self.pressed.iter().find(|(t, _)| *t == target).map(|(_, v)| *v).unwrap_or(0.0)
    }
}

/// Everything about the bar that is moving and is not the pointer.
#[derive(Clone, Default)]
pub struct BarFx {
    /// Per launcher: how strongly its glow burns, 0..1. Already folded with how
    /// the open app is doing (focused, here, elsewhere) and eased, so an app
    /// that opens or closes fades its glow in or out instead of toggling it.
    pub glow: Vec<f32>,
    /// Per launcher: how far it has hopped up, in pixels, while its app starts.
    pub hop: Vec<f32>,
    /// How open the start menu is, 0..1: the button holds a glow while it is.
    pub menu_open: f32,
}

/// An open window, as the shell sees it.
#[derive(Clone)]
pub struct WinEntry {
    pub title: String,
    /// Opaque handle identifier, used to name this window to the compositor.
    pub id: String,
    pub focused: bool,
    /// On the workspace being shown. A window that is not gets a dimmer chip,
    /// so the bar does not read as a row of windows that are all on screen.
    pub here: bool,
    /// How present its chip is, 0..1. A chip grows in as a window opens and
    /// shrinks away as it closes, and the bar -- which is centred -- breathes
    /// with it, instead of everything jumping by a chip's width.
    pub presence: f32,
    /// How focused, 0..1, so a chip that gains or loses focus crossfades between
    /// its two looks.
    pub focus_amt: f32,
    /// The window has gone and this chip is only finishing leaving: it is drawn
    /// and not clicked.
    pub leaving: bool,
}

impl WinEntry {
    /// A chip that is simply there.
    pub fn new(title: impl Into<String>, id: impl Into<String>, focused: bool, here: bool) -> Self {
        Self {
            title: title.into(),
            id: id.into(),
            focused,
            here,
            presence: 1.0,
            focus_amt: if focused { 1.0 } else { 0.0 },
            leaving: false,
        }
    }
}

/// Computed positions for one frame's contents.
pub struct Layout {
    pub width: f32,
    /// Where the panel starts inside the surface.
    ///
    /// Zero as laid out: `compute` measures the contents from nothing and the
    /// width that comes out is the width of the contents. The surface is the
    /// whole output, so the bar is moved into the middle of it by
    /// [`centre_in`](Self::centre_in), and this is how far it moved.
    pub origin: f32,
    menu_btn: Rect,
    pub tiles: Vec<Rect>,
    /// One per workspace, in order. Empty until the compositor has reported.
    /// Each is the full height of a chip so it can be clicked; the mark drawn
    /// inside is much shorter.
    pub windows: Vec<Rect>,
    div_x: Vec<f32>,
    /// Load and memory, in one chip.
    ///
    /// Two chips before this, each with a word in front of its number: "CPU
    /// 0%" and "RAM 2.5G". That is a hundred and fifty pixels of the bar spent
    /// on two readings, most of it on saying which reading each one is -- and
    /// "2.5G" on its own does not answer the question anybody asks of it,
    /// which is *how much of it*. One chip, two meters, two numbers.
    stat_chip: Rect,
    /// Only present when there is a sound server to report. A machine with no
    /// audio should show no volume rather than a zero.
    pub vol_chip: Option<Rect>,
    /// Wired, wireless or offline. Always present, and square like the bell:
    /// a chip that appeared when a cable went in would slide the clock
    /// sideways every time the network changed, which is the moment you are
    /// most likely to be looking at it.
    pub net_chip: Rect,
    pub bell_chip: Rect,
    clock_chip: Rect,
    /// Starx Lite: whose desktop this is, in a chip just before the clock.
    /// Present only when the session named its desktops (one per bot).
    desk: Option<(Rect, String)>,
}

/// How much room the desktop chip takes, so the window chips can leave it.
pub fn desk_width(text: &Text, name: Option<&str>) -> f32 {
    match name.filter(|n| !n.is_empty()) {
        Some(n) => text.width(&short_title(n), 12.0, true) + 34.0 + 5.0,
        None => 0.0,
    }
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
    /// Roughly what the clock and the stat chips need on the right.
    ///
    /// Used only to decide how many window chips fit. Being approximate is
    /// fine: the cost of guessing high is one chip fewer than could have fit,
    /// and the cost of not guessing at all was the bar growing past the screen
    /// until the Starx button was off the left edge.
    ///
    /// Raised by forty when the bell went in beside them. Anything added to the
    /// right-hand group has to come through here too, or the bar reserves room
    /// for a row that is narrower than the one it draws.
    ///
    /// Lowered by thirty when "CPU 0%" and "RAM 2.5G" became one chip with two
    /// meters in it. Guessing high costs a window chip that would have fitted,
    /// so a reserve left at its old value after the row shrank is a taskbar
    /// quietly listing one window fewer than it could.
    ///
    /// Not lowered by the seventy the chips actually saved, because the row
    /// this reserves for is the widest one and the widest one has a volume
    /// chip in it. The snapshot used to check this has no sound server, so the
    /// row it draws is seventy pixels narrower than the row a real machine
    /// draws -- which is exactly the way to talk yourself into a number that
    /// works everywhere except on the hardware.
    /// Raised by thirty-five when the network chip went in beside the bell.
    const RIGHT_RESERVE: f32 = 120.0; // clock-only after status-chip strip

    pub fn compute(
        text: &Text,
        stats: &Stats,
        clock: &str,
        date: &str,
        wins: &[WinEntry],
        max_w: f32,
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
            let mut gap = 5.0;
            for w in wins {
                let p = w.presence.clamp(0.0, 1.0);
                let label = short_title(&w.title);
                let full = text.width(&label, 12.0, false) + 34.0;
                // Stop rather than run off the screen. The windows that do not
                // fit are still listed by Alt+Tab and the start menu.
                if x + full + Self::RIGHT_RESERVE > max_w && !windows.is_empty() {
                    break;
                }
                // A chip that is still arriving (or leaving) takes the room it
                // has so far, so the chips and the bar around them ease apart
                // rather than one of them jumping.
                let cw = (full * p).max(0.5);
                windows.push(Rect::from_xywh(x, chip_y, cw, CHIP_H).unwrap());
                gap = 5.0 * p;
                x += cw + gap;
            }
            x -= gap;
        }
        x += SECTION_GAP;
        div_x.push(x - SECTION_GAP * 0.5);

        // Text is measured in a settled form, never as it currently reads.
        //
        // Every digit is measured as an '8', because digits are not all the
        // same width and a clock showing seconds therefore changed the bar's
        // width once a second; and a label with a known maximum is measured
        // at that maximum, so "CPU 4%" already reserves the room "CPU 100%"
        // will need. The compositor centres the bar and gives it the width it
        // asks for, so a chip that grows by a character slides the whole bar
        // sideways -- which is what the flickering was.
        let settled = |text: &Text, s: &str, most: &str, px: f32, bold: bool| -> f32 {
            let widened: String = s
                .chars()
                .map(|c| if c.is_ascii_digit() { '8' } else { c })
                .collect();
            let w = text.width(&widened, px, bold);
            if most.is_empty() {
                w
            } else {
                w.max(text.width(most, px, bold))
            }
        };

        let chip = |text: &Text, s: &str, most: &str, x: f32| -> Rect {
            let w = settled(text, s, most, 12.0, false) + 20.0;
            Rect::from_xywh(x, chip_y, w, CHIP_H).unwrap()
        };

        // Storm 2026-09-25: strip net / Vol / bell / CPU·mem status chips from the bar.
        // Zero-size placeholders keep draw/hit struct fields compiling; they are never shown.
        let _ = (&stats, &chip);
        let away = Rect::from_xywh(-1000.0, -1000.0, 0.0, 0.0).unwrap();
        let net_chip = away;
        let vol_chip: Option<Rect> = None;
        let bell_chip = away;
        let stat_chip = away;

        // The clock chip stacks time over date, so it is sized on the wider.
        let cw = settled(text, clock, "", 15.0, true);
        // Measured at the widest date it can produce, not at today's. The
        // chip is normally sized by the time above, but a date that measured
        // narrow today and wide next Wednesday would slide the whole bar
        // sideways on the day it changed.
        let dw = settled(text, date, "Wed 88 Sep", 10.0, false);
        let clock_chip = Rect::from_xywh(x, chip_y, cw.max(dw) + 22.0, CHIP_H).unwrap();
        x += clock_chip.width() + PAD;

        Self {
            width: x,
            origin: 0.0,
            menu_btn,
            tiles,
            windows,
            div_x,
            net_chip,
            vol_chip,
            bell_chip,
            stat_chip,
            clock_chip,
            desk: None,
        }
    }

    /// Put the name of the desktop on screen in front of the clock.
    ///
    /// A step after `compute` rather than a part of it, because only Starx
    /// Lite names its desktops and everything else about the bar is laid out
    /// the same either way: the clock moves right by the chip's width, the bar
    /// grows by the same, and nothing else moves.
    pub fn with_desktop(mut self, text: &Text, name: Option<&str>) -> Self {
        let Some(name) = name.filter(|n| !n.is_empty()) else { return self };
        let label = short_title(name);
        let w = text.width(&label, 12.0, true) + 34.0;
        let r = self.clock_chip;
        let (Some(chip), Some(clock)) = (
            Rect::from_xywh(r.left(), r.top(), w, r.height()),
            Rect::from_xywh(r.left() + w + 5.0, r.top(), r.width(), r.height()),
        ) else {
            return self;
        };
        self.clock_chip = clock;
        self.width += w + 5.0;
        self.desk = Some((chip, label));
        self
    }

    /// What sits at this point, if anything.
    /// Move the contents into the middle of a surface this wide.
    ///
    /// Everything the bar draws and everything it can be clicked on moves
    /// together, so a hit test after this is still asking about the pixels a
    /// person is looking at.
    pub fn centre_in(&mut self, surface_w: f32) {
        let dx = ((surface_w - self.width) * 0.5).max(0.0).floor();
        if dx <= 0.0 {
            return;
        }
        let move_rect = |r: &mut Rect| {
            if let Some(m) = Rect::from_xywh(r.left() + dx, r.top(), r.width(), r.height()) {
                *r = m;
            }
        };
        self.origin += dx;
        move_rect(&mut self.menu_btn);
        move_rect(&mut self.stat_chip);
        move_rect(&mut self.clock_chip);
        if let Some((r, _)) = self.desk.as_mut() {
            move_rect(r);
        }
        move_rect(&mut self.bell_chip);
        move_rect(&mut self.net_chip);
        if let Some(r) = self.vol_chip.as_mut() {
            move_rect(r);
        }
        for r in self
            .tiles
            .iter_mut()
            .chain(self.windows.iter_mut())
        {
            move_rect(r);
        }
        for d in self.div_x.iter_mut() {
            *d += dx;
        }
    }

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
        // Status chips removed from the bar (Storm 2026-09-25).
        if inside(&self.clock_chip) {
            return Some(Target::Clock);
        }
        // A window chip: its right-hand end is the close button. A chip that
        // is still growing in (or shrinking out) is too narrow to have one,
        // and would send every click on it to "close".
        let i = self.windows.iter().position(inside)?;
        let r = &self.windows[i];
        if r.width() >= CLOSE_ZONE * 2.0 && x as f32 >= r.right() - CLOSE_ZONE {
            Some(Target::WindowClose(i))
        } else {
            Some(Target::Window(i))
        }
    }
}

// ------------------------------------------------------------------ shapes

pub(crate) fn rgb(hex: u32) -> Color {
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

/// The background of one of the shell's panels.
///
/// With a backdrop it is glass: the blurred wallpaper first, then the panel's
/// own colour over it thinned to `through`. Without one it is that colour at
/// `opaque`, which is what every panel was before glass existed and is still
/// what they get on a screen whose size the shell has not learned yet.
///
/// Two alphas rather than one because they answer different questions. `opaque`
/// is "how solid does this panel look against a wallpaper it is hiding";
/// `through` is "how much of that wallpaper may show without the text on top of
/// it becoming hard to read". Deriving one from the other would tie a legibility
/// decision to an appearance one.
pub(crate) fn pane(
    pm: &mut Pixmap,
    path: &tiny_skia::Path,
    backdrop: Option<&crate::glass::Backdrop>,
    rgb: (u8, u8, u8),
    opaque: u8,
    through: u8,
) {
    let (r, g, b) = rgb;
    match backdrop {
        Some(back) => {
            let mut glass = Paint::default();
            glass.anti_alias = true;
            glass.shader = back.shader();
            fill(pm, path, &glass);
            fill(pm, path, &solid(Color::from_rgba8(r, g, b, through)));
        }
        None => fill(pm, path, &solid(Color::from_rgba8(r, g, b, opaque))),
    }
}

/// Specular highlight on a panel border, per DESIGN.md.
///
/// A vertical gradient *on the stroke* (64 → 22 → 12 alpha, top to bottom),
/// not a separate highlight bar. A straight bar cannot follow a rounded corner
/// and leaves a visible notch where it stops — which is why every glass panel
/// shares this rather than inventing its own.
pub(crate) fn edge(pm: &mut Pixmap, path: &tiny_skia::Path, top: f32, height: f32) {
    let mut paint = Paint::default();
    paint.anti_alias = true;
    if let Some(sh) = LinearGradient::new(
        Point::from_xy(0.0, top),
        Point::from_xy(0.0, top + height),
        vec![
            GradientStop::new(0.0, Color::from_rgba8(255, 255, 255, 64)),
            GradientStop::new(0.45, Color::from_rgba8(255, 255, 255, 22)),
            GradientStop::new(1.0, Color::from_rgba8(255, 255, 255, 12)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    ) {
        paint.shader = sh;
    }
    pm.stroke_path(
        path,
        &paint,
        &Stroke { width: 1.2, ..Default::default() },
        Transform::identity(),
        None,
    );
}

pub(crate) fn solid(color: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(color);
    p.anti_alias = true;
    p
}

/// A horizontal wash from mint to sky across `r`, at the two alphas.
///
/// The aurora of the bar: used thin over the panel, stronger on the focused
/// window chip and on the rim, so the colour is one family everywhere.
pub(crate) fn aurora(r: Rect, a_left: u8, a_right: u8) -> Paint<'static> {
    let mut p = Paint::default();
    p.anti_alias = true;
    let (m, s) = (rgb(MINT), rgb(SKY));
    if let Some(sh) = LinearGradient::new(
        Point::from_xy(r.left(), r.top()),
        Point::from_xy(r.right(), r.top()),
        vec![
            GradientStop::new(
                0.0,
                Color::from_rgba8((m.red() * 255.0) as u8, (m.green() * 255.0) as u8, (m.blue() * 255.0) as u8, a_left),
            ),
            GradientStop::new(
                1.0,
                Color::from_rgba8((s.red() * 255.0) as u8, (s.green() * 255.0) as u8, (s.blue() * 255.0) as u8, a_right),
            ),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    ) {
        p.shader = sh;
    }
    p
}

/// The wet look of glass: a soft white sheen over the upper half of a rounded
/// shape that fades to nothing before it reaches the middle. Painted last on a
/// shape (under any icon), never as a line, so it follows the corners.
pub(crate) fn sheen(pm: &mut Pixmap, r: Rect, radius: f32, strength: u8) {
    let Some(top) = Rect::from_xywh(r.left() + 1.0, r.top() + 1.0, r.width() - 2.0, r.height() * 0.52)
    else {
        return;
    };
    let Some(path) = round_rect(top, radius) else { return };
    let mut paint = Paint::default();
    paint.anti_alias = true;
    if let Some(sh) = LinearGradient::new(
        Point::from_xy(0.0, top.top()),
        Point::from_xy(0.0, top.bottom()),
        vec![
            GradientStop::new(0.0, Color::from_rgba8(255, 255, 255, strength)),
            GradientStop::new(1.0, Color::from_rgba8(255, 255, 255, 0)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    ) {
        paint.shader = sh;
    }
    fill(pm, &path, &paint);
}

/// A glass plate's body: white, a little brighter at the top than the bottom.
pub(crate) fn plate(r: Rect, top: u8, bottom: u8) -> Paint<'static> {
    let mut p = Paint::default();
    p.anti_alias = true;
    if let Some(sh) = LinearGradient::new(
        Point::from_xy(0.0, r.top()),
        Point::from_xy(0.0, r.bottom()),
        vec![
            GradientStop::new(0.0, Color::from_rgba8(255, 255, 255, top)),
            GradientStop::new(1.0, Color::from_rgba8(255, 255, 255, bottom)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    ) {
        p.shader = sh;
    }
    p
}

/// A one-pixel outline in the given paint.
pub(crate) fn rim(pm: &mut Pixmap, path: &tiny_skia::Path, paint: &Paint) {
    pm.stroke_path(
        path,
        paint,
        &Stroke { width: 1.0, ..Default::default() },
        Transform::identity(),
        None,
    );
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


/// The network glyph: a fan of arcs for a radio, a plug for a cable, and the
/// fan struck through for nothing at all.
///
/// The arcs that are not lit are still drawn, faintly. A fan with its outer
/// arcs missing reads as an icon that failed to draw; a fan with them dimmed
/// reads as a signal that is weak, which is the thing being said.
fn net_icon(pm: &mut Pixmap, r: Rect, link: super::sys::Link) {
    use super::sys::Link;
    let (cx, cy) = (r.left() + r.width() * 0.5, r.top() + r.height() * 0.5);
    let s = r.width() / 24.0;
    let lit = Color::from_rgba8(210, 216, 232, 255);
    let faint = Color::from_rgba8(210, 216, 232, 64);
    let stroke = |w: f32| Stroke {
        width: w * s,
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..Default::default()
    };

    if link == Link::Wired {
        // The keyed silhouette of an RJ45 plug, filled.
        //
        // Two outlined attempts came before it. A body with a lead and three
        // pins read as a rake; the same body with the clip on top and the
        // contacts inside read as a briefcase with a barcode on it, because a
        // tab centred above a rectangle is a handle. Filled and keyed, there
        // is nothing left to misread -- and `Icon::Files` says the same thing
        // about outlines at this size.
        let mut b = PathBuilder::new();
        b.move_to(cx - 7.0 * s, cy - 5.5 * s);
        b.line_to(cx + 7.0 * s, cy - 5.5 * s);
        b.line_to(cx + 7.0 * s, cy + 3.0 * s);
        b.line_to(cx + 2.6 * s, cy + 3.0 * s);
        b.line_to(cx + 2.6 * s, cy + 7.0 * s);
        b.line_to(cx - 2.6 * s, cy + 7.0 * s);
        b.line_to(cx - 2.6 * s, cy + 3.0 * s);
        b.line_to(cx - 7.0 * s, cy + 3.0 * s);
        b.close();
        if let Some(p) = b.finish() {
            fill(pm, &p, &solid(lit));
        }
        return;
    }

    // The fan. Its centre is the dot at the bottom, so the arcs are concentric
    // about the thing they radiate from.
    let (ox, oy) = (cx, cy + 5.5 * s);
    let bars = match link {
        Link::Wireless { bars } => bars,
        _ => Some(0),
    };
    for (i, radius) in [4.0_f32, 7.3, 10.6].into_iter().enumerate() {
        // Sampled rather than approximated with one curve: a 110-degree arc
        // from a single quadratic is visibly flat in the middle at 24px, and
        // twelve segments with round joins is indistinguishable from an arc.
        let mut b = PathBuilder::new();
        const N: usize = 12;
        for k in 0..=N {
            // From -55 to +55 degrees either side of straight up.
            let t = (-55.0 + 110.0 * k as f32 / N as f32).to_radians();
            let (x, y) = (ox + radius * s * t.sin(), oy - radius * s * t.cos());
            if k == 0 {
                b.move_to(x, y);
            } else {
                b.line_to(x, y);
            }
        }
        let on = match bars {
            // Nothing said about the strength: every arc at the same middle
            // weight, which says "connected" without claiming a number.
            None => false,
            Some(n) => (i as u8) < n,
        };
        let ink = match (bars, on) {
            (None, _) => Color::from_rgba8(210, 216, 232, 150),
            (_, true) => lit,
            (_, false) => faint,
        };
        if let Some(p) = b.finish() {
            pm.stroke_path(&p, &solid(ink), &stroke(1.9), Transform::identity(), None);
        }
    }
    // The dot at the origin of the fan, lit whenever there is a link at all.
    let dot = if link == Link::Offline { faint } else { lit };
    if let Some(d) = Rect::from_xywh(ox - 1.6 * s, oy - 1.6 * s, 3.2 * s, 3.2 * s)
        .and_then(|d| round_rect(d, 1.6 * s))
    {
        fill(pm, &d, &solid(dot));
    }
    if link == Link::Offline {
        // Struck through, the same way the bell says muted.
        let mut b = PathBuilder::new();
        b.move_to(cx - 8.0 * s, cy + 8.0 * s);
        b.line_to(cx + 8.0 * s, cy - 8.0 * s);
        if let Some(p) = b.finish() {
            pm.stroke_path(&p, &solid(lit), &stroke(1.8), Transform::identity(), None);
        }
    }
}


/// Every state the network chip can be in, side by side, on one strip.
///
/// The bar draws one of them at a time, and a machine has only ever one to
/// show: this one is wired, so without this the wireless fan and the offline
/// strike would have shipped having been looked at by nobody. `--snapshot-net`
/// is the only way to see the other five before somebody with a laptop does.
pub fn snapshot_net(pm: &mut Pixmap, text: &mut Text) {
    use crate::sys::Link;
    const COL: f32 = 58.0;
    let states: [(&str, Link); 7] = [
        ("wired", Link::Wired),
        ("0 bars", Link::Wireless { bars: Some(0) }),
        ("1 bar", Link::Wireless { bars: Some(1) }),
        ("2 bars", Link::Wireless { bars: Some(2) }),
        ("3 bars", Link::Wireless { bars: Some(3) }),
        ("unknown", Link::Wireless { bars: None }),
        ("offline", Link::Offline),
    ];
    // The bar's own ground, so the glyphs are judged against what they are
    // actually drawn on rather than against white.
    pm.fill(Color::from_rgba8(22, 24, 33, 255));
    for (i, (label, link)) in states.into_iter().enumerate() {
        let x = 10.0 + i as f32 * COL;
        let r = Rect::from_xywh(x, 10.0, CHIP_H, CHIP_H).unwrap_or(
            Rect::from_xywh(0.0, 0.0, 1.0, 1.0).expect("unit"),
        );
        if let Some(p) = round_rect(r, CHIP_RADIUS) {
            fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 16)));
        }
        net_icon(
            pm,
            Rect::from_xywh(r.left() + 3.0, r.top() + 3.0, 24.0, 24.0).unwrap_or(r),
            link,
        );
        let w = text.width(label, 10.0, false);
        text.draw(
            &mut pm.as_mut(),
            label,
            x + (CHIP_H - w) * 0.5,
            56.0,
            10.0,
            false,
            Color::from_rgba8(168, 176, 200, 255),
        );
    }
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
        Icon::Bell => {
            // A dome on a base, with a clapper under it. Drawn rather than set
            // as a character because the image ships no emoji font and a
            // missing glyph is a hollow box where the bar's most-used control
            // should be.
            b.move_to(cx - 5.4 * s, cy + 2.6 * s);
            b.line_to(cx - 5.4 * s, cy - 0.6 * s);
            b.quad_to(cx - 5.4 * s, cy - 6.6 * s, cx, cy - 6.6 * s);
            b.quad_to(cx + 5.4 * s, cy - 6.6 * s, cx + 5.4 * s, cy - 0.6 * s);
            b.line_to(cx + 5.4 * s, cy + 2.6 * s);
            b.line_to(cx + 6.8 * s, cy + 4.4 * s);
            b.line_to(cx - 6.8 * s, cy + 4.4 * s);
            b.close();
            b.move_to(cx - 1.8 * s, cy + 6.0 * s);
            b.quad_to(cx, cy + 7.8 * s, cx + 1.8 * s, cy + 6.0 * s);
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
    hover: Hover,
    available: &[bool],
    accent: Color,
    icons: &mut crate::icons::Icons,
    backdrop: Option<crate::glass::Backdrop>,
    bell: BellState,
    fx: &BarFx,
) {
    pm.fill(Color::TRANSPARENT);

    let bar = Rect::from_xywh(layout.origin, 0.0, layout.width, H).unwrap();

    // Panel: charcoal glass, with the border itself carrying the specular
    // falloff. A separate straight highlight bar cannot follow the corner
    // curve and leaves a notch where it stops.
    if let Some(p) = round_rect(bar, RADIUS) {
        // Glass, where the wallpaper behind the bar is known — the blurred
        // backdrop first, then the charcoal over it thinned enough to let it
        // through. Without a backdrop the charcoal goes on at its full weight,
        // which is exactly what the bar was before.
        //
        // The tint is what keeps the bar readable, so it is not a taste
        // setting: the wallpapers are dark and the backdrop is blurred, and at
        // this weight the brightest thing any of them can put behind a glyph
        // still leaves the text above 7:1.
        // Aurora glass (2026-10-06): a deep teal-navy body, a mint-to-sky wash
        // over it, a sheen on the upper half, and a rim that carries the colour.
        // The body tint is darker than it looks because the wash lifts it; the
        // text sits on chips, not on this, so legibility is the chips' job.
        pane(pm, &p, backdrop.as_ref(), (7, 20, 31), 226, 168);
        fill(pm, &p, &aurora(bar, 40, 40));
        sheen(pm, bar, RADIUS, 34);
        edge(pm, &p, 0.0, H);
        rim(pm, &p, &aurora(bar, 110, 110));
    }

    // Section dividers: a hairline that fades out at both ends, so it reads as
    // a seam in the glass rather than a line drawn on it.
    for dx in &layout.div_x {
        if let Some(r) = Rect::from_xywh(*dx, 10.0, 1.0, H - 20.0) {
            let mut paint = Paint::default();
            paint.anti_alias = true;
            if let Some(sh) = LinearGradient::new(
                Point::from_xy(0.0, r.top()),
                Point::from_xy(0.0, r.bottom()),
                vec![
                    GradientStop::new(0.0, Color::from_rgba8(255, 255, 255, 0)),
                    GradientStop::new(0.5, Color::from_rgba8(255, 255, 255, 52)),
                    GradientStop::new(1.0, Color::from_rgba8(255, 255, 255, 0)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                paint.shader = sh;
            }
            fill(pm, &round_rect(r, 0.5).unwrap(), &paint);
        }
    }

    // The Starx button: a mint-to-sky orb with a glow and a sheen. Its mark is
    // four rounded squares — a nod to the wallpaper's capsules rather than an
    // icon borrowed from anywhere. It holds a brighter glow while the menu it
    // opens is up, so the bar says which thing is open.
    {
        let hot = hover.mix(Target::Menu);
        let prs = hover.press(Target::Menu);
        let r = layout.menu_btn;
        let r = Rect::from_xywh(
            r.left() + r.width() * 0.5 * (0.10 * prs),
            r.top() + r.height() * 0.5 * (0.10 * prs),
            r.width() * (1.0 - 0.10 * prs),
            r.height() * (1.0 - 0.10 * prs),
        )
        .unwrap_or(r);
        let lift = hot * LIFT;
        let lifted =
            Rect::from_xywh(r.left(), r.top() - lift, r.width(), r.height()).unwrap_or(r);
        let orb = lifted.width() * 0.5;
        // A soft halo, brighter under the pointer and while the menu is open.
        let glow = 1.0 + hot * 0.8 + fx.menu_open * 1.0;
        for (grow, a) in [(7.0f32, 14.0f32), (4.5, 24.0), (2.2, 42.0)] {
            if let Some(q) = Rect::from_xywh(
                lifted.left() - grow,
                lifted.top() - grow,
                lifted.width() + 2.0 * grow,
                lifted.height() + 2.0 * grow,
            ) {
                if let Some(p) = round_rect(q, orb + grow) {
                    fill(pm, &p, &solid(Color::from_rgba8(52, 211, 153, (a * glow).min(255.0) as u8)));
                }
            }
        }
        if let Some(p) = round_rect(lifted, orb) {
            fill(pm, &p, &gradient(lifted, MINT, SKY));
            sheen(pm, lifted, orb, 120);
            rim(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 90)));
        }
        let (cx, cy) = (
            lifted.left() + lifted.width() * 0.5,
            lifted.top() + lifted.height() * 0.5,
        );
        let ink = solid(Color::from_rgba8(6, 32, 44, 235));
        for (dx, dy) in [(-4.0_f32, -4.0_f32), (4.0, -4.0), (-4.0, 4.0), (4.0, 4.0)] {
            // The four squares draw apart a touch while the menu is open: the
            // button breathes out.
            let o = 1.0 + 0.16 * fx.menu_open;
            if let Some(q) = Rect::from_xywh(cx + dx * o - 3.4, cy + dy * o - 3.4, 6.8, 6.8)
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
        let hot = if live { hover.mix(Target::Launch(i)) } else { 0.0 };
        let prs = if live { hover.press(Target::Launch(i)) } else { 0.0 };
        let hop = fx.hop.get(i).copied().unwrap_or(0.0);
        // Under the pointer a tile rises and swells a little; pressed it settles
        // in; while its program is starting it hops.
        let scale = 1.0 + 0.06 * hot - 0.10 * prs;
        let (w, h) = (r.width() * scale, r.height() * scale);
        let lifted = Rect::from_xywh(
            r.left() + (r.width() - w) * 0.5,
            r.top() + (r.height() - h) * 0.5 - hot * LIFT - hop,
            w,
            h,
        )
        .unwrap_or(*r);
        // Open application: the icon glows. A soft halo in the accent behind the
        // plate (brighter when it has focus, dimmer when it is on another
        // workspace) and a small bar under it, so an open app reads at a glance
        // without taking bar space for a chip. The glow is an amount, eased by
        // the shell, so it comes up as the app opens and goes down as it closes.
        let strength = fx.glow.get(i).copied().unwrap_or(0.0).clamp(0.0, 1.0);
        if strength > 0.01 {
            for (grow, a) in [(9.0f32, 22.0f32), (6.0, 38.0), (3.0, 64.0)] {
                if let Some(q) = Rect::from_xywh(lifted.left() - grow, lifted.top() - grow, lifted.width() + 2.0 * grow, lifted.height() + 2.0 * grow) {
                    if let Some(p) = round_rect(q, TILE_RADIUS + grow) {
                        fill(pm, &p, &solid(Color::from_rgba8(
                            (accent.red() * 255.0) as u8, (accent.green() * 255.0) as u8, (accent.blue() * 255.0) as u8,
                            (a * strength) as u8)));
                    }
                }
            }
            // The underline grows out from the middle as the glow comes up.
            let uw = 14.0 * strength.sqrt();
            if let Some(q) = Rect::from_xywh(lifted.left() + lifted.width() * 0.5 - uw * 0.5, lifted.bottom() + 3.0, uw, 2.5) {
                if let Some(p) = round_rect(q, 1.25) {
                    fill(pm, &p, &solid(Color::from_rgba8(
                        (accent.red() * 255.0) as u8, (accent.green() * 255.0) as u8, (accent.blue() * 255.0) as u8,
                        (230.0 * strength) as u8)));
                }
            }
        }

        // Every launcher stands on the same plate.
        //
        // Without it the row is two kinds of thing side by side: the ones
        // with a real icon were drawn as bare artwork on the bar, and the
        // ones without were saturated gradient tiles. Half the row floated
        // and half of it sat on something, which is what made the left end
        // look unfinished next to the chips on the right -- and those chips
        // are this same plate, at this same alpha.
        //
        // Drawn first and unconditionally for a live launcher, because
        // whether there is a real icon is only known by trying to draw one.
        // When there is not, the opaque gradient below covers this again.
        if live {
            if let Some(p) = round_rect(lifted, TILE_RADIUS) {
                // Glass: brighter at the top than the bottom, a hairline rim,
                // and more of both under the pointer.
                fill(pm, &p, &plate(lifted, (34.0 + 22.0 * hot) as u8, (12.0 + 12.0 * hot) as u8));
                rim(pm, &p, &solid(Color::from_rgba8(255, 255, 255, (26.0 + 30.0 * hot) as u8)));
            }
        }

        // The application's own icon if it has one. Drawing it over the
        // gradient tile would put a round logo on a coloured square, so the
        // gradient is only drawn when there is no real icon to show.
        let real = live && icons.draw(pm, lifted, l.icons);
        if !real {
            if let Some(p) = round_rect(lifted, TILE_RADIUS) {
                if live {
                    fill(pm, &p, &gradient(lifted, l.from, l.to));
                } else {
                    fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 20)));
                }
            }
        }
        if !real {
            let ink = if live {
                Color::from_rgba8(12, 13, 20, 235)
            } else {
                Color::from_rgba8(150, 158, 182, 190)
            };
            icon(pm, lifted, l.icon, ink);
        }
    }

    // Open windows: a chip each, accented and brighter when focused, with a
    // running underline so an unfocused window still reads as open. A chip fades
    // in as it grows and its text follows a little later, so the label is never
    // squeezed into a chip that has not yet got room for it.
    for (i, (w, r)) in wins.iter().zip(&layout.windows).enumerate() {
        let pres = w.presence.clamp(0.0, 1.0);
        if pres <= 0.02 {
            continue;
        }
        // The pointer on the close button is still the pointer on the chip:
        // the chip's own amount falls while the button's rises (the bar keeps
        // one target hot at a time), so the two are added or the chip would
        // dim for an instant on the way from its body to its button.
        let on_close = hover.mix(Target::WindowClose(i));
        let hot = (hover.mix(Target::Window(i)) + on_close).min(1.0);
        let prs = hover.press(Target::Window(i));
        let foc = w.focus_amt.clamp(0.0, 1.0);
        let r = {
            let s = 1.0 - 0.06 * prs;
            Rect::from_xywh(
                r.left() + r.width() * (1.0 - s) * 0.5,
                r.top() + r.height() * (1.0 - s) * 0.5,
                r.width() * s,
                r.height() * s,
            )
            .unwrap_or(*r)
        };
        let r = &r;
        let (cold_a, warm_a) = if w.here { (16.0, 34.0) } else { (8.0, 26.0) };
        let alpha = (cold_a + (warm_a - cold_a) * hot) * pres;
        if let Some(p) = round_rect(*r, CHIP_RADIUS) {
            // The plain chip, fading out as the aurora one fades in.
            fill(pm, &p, &plate(*r, (alpha + 10.0) as u8, alpha as u8));
            sheen(pm, *r, CHIP_RADIUS, (14.0 * pres) as u8);
            if foc > 0.004 {
                // The focused window is the aurora itself, a little stronger
                // than the bar's own wash, with a coloured rim and a sheen.
                let a = ((62.0 + 22.0 * hot) * 1.6_f32).min(190.0) * foc * pres;
                fill(pm, &p, &aurora(*r, a as u8, a as u8));
                sheen(pm, *r, CHIP_RADIUS, (46.0 * foc * pres) as u8);
                rim(pm, &p, &aurora(*r, (150.0 * foc * pres) as u8, (150.0 * foc * pres) as u8));
            }
        }

        let label_a = ((pres - 0.45) / 0.55).clamp(0.0, 1.0);
        if label_a > 0.01 {
            let dot_c = accent;
            if let Some(p) = round_rect(
                Rect::from_xywh(r.left() + 10.0, r.top() + r.height() * 0.5 - 3.0, 6.0, 6.0).unwrap(),
                3.0,
            ) {
                let grey = if w.here {
                    Color::from_rgba8(140, 148, 172, 255)
                } else {
                    Color::from_rgba8(140, 148, 172, 110)
                };
                let dot = Color::from_rgba(
                    grey.red() + (dot_c.red() - grey.red()) * foc,
                    grey.green() + (dot_c.green() - grey.green()) * foc,
                    grey.blue() + (dot_c.blue() - grey.blue()) * foc,
                    (grey.alpha() + (1.0 - grey.alpha()) * foc) * label_a,
                )
                .unwrap_or(grey);
                fill(pm, &p, &solid(dot));
            }

            let label = short_title(&w.title);
            let (dim, lit) = ((178.0_f32, 185.0_f32, 205.0_f32), (236.0_f32, 240.0_f32, 250.0_f32));
            let mixc = |a: f32, b: f32| (a + (b - a) * foc) as u8;
            text.draw(
                &mut pm.as_mut(),
                &label,
                r.left() + 24.0,
                r.top() + 19.5,
                12.0,
                false,
                Color::from_rgba8(mixc(dim.0, lit.0), mixc(dim.1, lit.1), mixc(dim.2, lit.2), (255.0 * label_a) as u8),
            );

            // The close button, over the right-hand end of the chip, while the
            // pointer is on the chip. A taskbar that can only close a window
            // with a middle click has no way to close one for anybody who has
            // not been told. It has its own plate so the end of a long title
            // does not show through it, and it lights when the pointer is on
            // it, so it is clear which of the chip's two jobs a click will do.
            if hot > 0.02 && r.width() >= CLOSE_ZONE * 2.0 {
                let a = hot * label_a;
                let d = 18.0;
                let (cx, cy) = (r.right() - CLOSE_ZONE * 0.5 - 1.0, r.top() + r.height() * 0.5);
                if let Some(p) = Rect::from_xywh(cx - d * 0.5, cy - d * 0.5, d, d).and_then(|q| round_rect(q, d * 0.5)) {
                    fill(pm, &p, &solid(Color::from_rgba8(28, 30, 42, (205.0 * a) as u8)));
                    fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, ((20.0 + 56.0 * on_close) * a) as u8)));
                }
                let k = 3.1;
                let mut b = PathBuilder::new();
                b.move_to(cx - k, cy - k);
                b.line_to(cx + k, cy + k);
                b.move_to(cx + k, cy - k);
                b.line_to(cx - k, cy + k);
                if let Some(p) = b.finish() {
                    let ink = Color::from_rgba8(236, 240, 250, ((165.0 + 90.0 * on_close) * a) as u8);
                    pm.stroke_path(
                        &p,
                        &solid(ink),
                        &Stroke { width: 1.6, line_cap: tiny_skia::LineCap::Round, ..Default::default() },
                        Transform::identity(),
                        None,
                    );
                }
            }
        }
    }

    // Status cluster (net / Vol / bell / CPU+mem) removed from the bar
    // (Storm 2026-09-25). Clock stays; centre / settings / island own the rest.
    let _ = (stats, bell); // still passed for API stability with callers
    let chip_bg = solid(Color::from_rgba8(255, 255, 255, 18));

    // Whose desktop this is (Starx Lite: one per bot). The chip of the
    // window-chip family, with a small screen glyph in the accent colour where
    // a window chip has its dot, so it reads as "this screen" rather than as
    // one more open window.
    if let Some((r, label)) = &layout.desk {
        if let Some(p) = round_rect(*r, CHIP_RADIUS) {
            fill(pm, &p, &chip_bg);
        }
        let (gx, gy) = (r.left() + 10.0, r.top() + r.height() * 0.5 - 5.0);
        if let Some(p) = Rect::from_xywh(gx, gy, 12.0, 8.0).and_then(|q| round_rect(q, 2.0)) {
            fill(pm, &p, &solid(accent));
        }
        if let Some(p) = Rect::from_xywh(gx + 4.0, gy + 9.0, 4.0, 1.6).and_then(|q| round_rect(q, 0.8)) {
            fill(pm, &p, &solid(accent));
        }
        text.draw(
            &mut pm.as_mut(),
            label,
            r.left() + 28.0,
            r.top() + 19.5,
            12.0,
            true,
            Color::from_rgba8(236, 240, 250, 255),
        );
    }

    // Clock: time over date, on a glass pill of its own.
    if let Some(p) = round_rect(layout.clock_chip, CHIP_RADIUS) {
        fill(pm, &p, &plate(layout.clock_chip, 34, 14));
        sheen(pm, layout.clock_chip, CHIP_RADIUS, 22);
        rim(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 30)));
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


// The start menu used to live here. It is menu.rs now — at 900x600 with four
// regions it had outgrown being a section of the bar renderer.

#[cfg(test)]
mod tests {
    use super::{Layout, Target};
    use tiny_skia::Rect;

    /// A layout with one known button in it, laid out from nothing.
    ///
    /// Built by hand rather than by `compute`, which would need a font.
    fn stub(width: f32) -> Layout {
        let away = Rect::from_xywh(-9.0, -9.0, 1.0, 1.0).unwrap();
        Layout {
            width,
            origin: 0.0,
            menu_btn: Rect::from_xywh(10.0, 8.0, 40.0, 40.0).unwrap(),
            tiles: Vec::new(),
            windows: Vec::new(),
            div_x: vec![100.0],
            stat_chip: away,
            vol_chip: None,
            net_chip: away,
            bell_chip: away,
            clock_chip: away,
            desk: None,
        }
    }

    /// Every rect moves, and every rect moves *once*.
    ///
    /// `centre_in` is a list of things to shift, and the failure it invites is
    /// naming one of them twice -- which is what happened when the clock was
    /// given a click target: a `move_rect(&mut self.clock_chip)` was added
    /// beside the volume chip without noticing there was already one four
    /// lines above. The clock then travelled twice the distance and was drawn
    /// on the wallpaper, past the right-hand end of the bar. Nothing failed;
    /// the only symptom was a photograph.
    #[test]
    fn every_chip_moves_exactly_once() {
        let at = |x: f32| Rect::from_xywh(x, 8.0, 30.0, 30.0).unwrap();
        let mut l = stub(400.0);
        l.menu_btn = at(10.0);
        l.stat_chip = at(100.0);
        l.vol_chip = Some(at(180.0));
        l.net_chip = at(190.0);
        l.bell_chip = at(200.0);
        l.clock_chip = at(220.0);
        l.tiles = vec![at(260.0)];
        l.windows = vec![at(300.0)];

        l.centre_in(1280.0);
        let dx = 440.0;
        assert_eq!(l.origin, dx);
        for (name, r) in [
            ("menu", l.menu_btn),
            ("stat", l.stat_chip),
            ("volume", l.vol_chip.expect("set above")),
            ("net", l.net_chip),
            ("bell", l.bell_chip),
            ("clock", l.clock_chip),
            ("tile", l.tiles[0]),
            ("window", l.windows[0]),
        ] {
            // Each was placed at a distinct x, so "moved by dx" is a different
            // number for each and a doubled shift cannot pass by coincidence.
            let want = match name {
                "menu" => 10.0,
                "stat" => 100.0,
                "volume" => 180.0,
                "net" => 190.0,
                "bell" => 200.0,
                "clock" => 220.0,
                "tile" => 260.0,
                _ => 300.0,
            } + dx;
            assert_eq!(r.left(), want, "{name} did not move exactly once");
        }
        // And nothing may be drawn past the right-hand end of the bar.
        assert!(l.clock_chip.right() <= l.origin + l.width);
    }

    #[test]
    fn centring_moves_the_contents_and_what_they_answer_to() {
        let mut l = stub(400.0);
        // The button is at 10 in a 400-wide bar; in a 1280-wide surface the
        // bar starts at 440, so the button is at 450.
        assert_eq!(l.hit(20.0, 20.0), Some(Target::Menu));
        l.centre_in(1280.0);
        assert_eq!(l.origin, 440.0);
        // What was under the pointer has moved out from under it...
        assert_eq!(l.hit(20.0, 20.0), None);
        // ...to where the button is now drawn. A hit test that did not move
        // with the drawing is the bug this guards: the highlight would come
        // up somewhere the pointer is not.
        assert_eq!(l.hit(460.0, 20.0), Some(Target::Menu));
    }

    /// The right-hand end of a window chip is its close button, and the rest
    /// of the chip is the chip. A chip that has not finished growing in has no
    /// button: every click on a sliver of one would otherwise close it.
    #[test]
    fn the_right_end_of_a_window_chip_is_its_close_button() {
        let mut l = stub(400.0);
        // Chip 0 is 120 wide, from 100 to 220: its button answers from 194.
        // Chip 1 is a 6-pixel sliver, as a chip is while it opens.
        l.windows = vec![
            Rect::from_xywh(100.0, 8.0, 120.0, 30.0).unwrap(),
            Rect::from_xywh(230.0, 8.0, 6.0, 30.0).unwrap(),
        ];
        assert_eq!(l.hit(101.0, 20.0), Some(Target::Window(0)));
        assert_eq!(l.hit(150.0, 20.0), Some(Target::Window(0)));
        assert_eq!(l.hit(193.0, 20.0), Some(Target::Window(0)), "the button starts too far left");
        assert_eq!(l.hit(195.0, 20.0), Some(Target::WindowClose(0)));
        assert_eq!(l.hit(219.0, 20.0), Some(Target::WindowClose(0)));
        assert_eq!(l.hit(233.0, 20.0), Some(Target::Window(1)), "a sliver of a chip has no button");
        // The button moves with the bar, like everything else on it.
        l.centre_in(1280.0);
        // `origin` is f32 and `hit` takes f64 (pointer coordinates), hence the casts.
        assert_eq!(l.hit(f64::from(100.0 + l.origin + 120.0 - 5.0), 20.0), Some(Target::WindowClose(0)));
        assert_eq!(l.hit(f64::from(100.0 + l.origin + 10.0), 20.0), Some(Target::Window(0)));
    }

    #[test]
    fn a_bar_wider_than_its_surface_stays_where_it_is() {
        // Nothing to centre into, and a negative offset would push the
        // contents off the left edge.
        let mut l = stub(1400.0);
        l.centre_in(1280.0);
        assert_eq!(l.origin, 0.0);
        assert_eq!(l.hit(20.0, 20.0), Some(Target::Menu));
    }




    use crate::sys::Stats;
    use crate::text::Text;

    /// The same workspaces in both, so the one thing under test is the text.

    /// Two readings that differ only in their values must give the same bar.
    ///
    /// The compositor centres the bar and gives it the width it asks for, so
    /// a width that follows the contents slides the whole bar sideways every
    /// time a number gains or loses a digit. With seconds on the clock that
    /// is once a second, which is what a flickering bar is.
    #[test]
    fn the_bar_keeps_its_width_whatever_the_numbers_say() {
        let text = Text::new().expect("a font to measure with");
        let mut stats = Stats::new();
        stats.mem_total_gb = 16.0;

        stats.cpu_pct = 4.0;
        stats.mem_used_gb = 0.5;
        stats.volume = Some(40);
        let a = Layout::compute(&text, &stats, "8:13:18 PM", "2026/08/30", &[], 1280.0);

        stats.cpu_pct = 100.0;
        stats.mem_used_gb = 0.6;
        stats.volume = Some(100);
        let b = Layout::compute(&text, &stats, "8:13:19 PM", "2026/08/30", &[], 1280.0);

        assert_eq!(a.width, b.width, "the bar resized because a number changed");
    }
}
