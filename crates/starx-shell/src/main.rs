//! starx-shell — the Starx bar.
//!
//! A Wayland client that anchors itself to the bottom of the screen with
//! wlr-layer-shell and reserves space so maximised windows stop above it.
//!
//! It draws with tiny-skia (real antialiased vector paths and gradients) and
//! fontdue (real glyph rasterisation), both pure Rust. That matters practically:
//! the shell installs with cargo alone, needs no system graphics or text stack,
//! and restyling it does not mean recompiling the compositor.

use std::os::unix::net::UnixDatagram;
use std::process::Command;
use std::time::Instant;

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    delegate_dispatch2, delegate_registry,
    foreign_toplevel_list::{ForeignToplevelList, ForeignToplevelListHandler},
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use tiny_skia::Pixmap;
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
    Connection, QueueHandle,
};

mod apps;
mod icons;
mod menu;
mod render;
mod settings;
mod sys;
mod text;

use apps::App;
use render::{Layout, Target, WinEntry, LAUNCHERS};
use sys::Stats;
use text::Text;

/// Distance from the screen edge — the bar floats rather than sitting flush.
const MARGIN: i32 = 14;

/// Connect to the compositor's control socket, if it is there.
///
/// The Wayland socket name doubles as the key, so a shell always talks to the
/// compositor that started it even with several Starx instances running.

/// How long a panel takes to appear, and how far it travels doing it.
const OPEN_MS: f32 = 150.0;
/// Closing is quicker than opening. A panel on its way out is not information
/// any more, and waiting for it reads as lag rather than as polish.
const CLOSE_MS: f32 = 110.0;
/// How long a tile takes to light up under the pointer.
const HOVER_MS: f32 = 110.0;
const OPEN_RISE: f32 = 14.0;

/// Ease-out cubic: fast at the start, settling at the end. A linear fade reads
/// as a dissolve; this reads as something arriving.

fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// A multiplier on every duration in the shell, from STARX_ANIM — the same
/// variable the compositor reads, so one setting slows the whole desktop down.
/// Above 1 to tune or record; 0 to turn motion off.
fn anim_speed() -> f32 {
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

/// Progress through a span in milliseconds, honouring STARX_ANIM.
fn phase(since: Instant, ms: f32) -> f32 {
    let scaled = ms * anim_speed();
    if scaled <= 0.0 {
        return 1.0;
    }
    (since.elapsed().as_secs_f32() * 1000.0 / scaled).clamp(0.0, 1.0)
}

/// Copy a panel into its Wayland buffer, lifting and fading it as it opens.
///
/// Done here rather than by drawing the panel somewhere else each frame: the
/// layout code stays free of animation state, and shifting rows during the
/// copy costs nothing that the copy was not already paying.
///
/// tiny-skia is premultiplied, so scaling all four channels by the same alpha
/// leaves a valid premultiplied pixel — no un-premultiply round trip needed.
fn blit_panel(canvas: &mut [u8], pm: &Pixmap, dy: i32, alpha: f32) {
    let (w, h) = (pm.width() as usize, pm.height() as usize);
    let src = pm.data();
    let a = alpha.clamp(0.0, 1.0);
    for y in 0..h {
        // Where this output row comes from: shifting the source down by dy
        // makes the panel appear to rise into place.
        let sy = y as i32 - dy;
        let d = y * w * 4;
        if sy < 0 || sy >= h as i32 {
            canvas[d..d + w * 4].fill(0);
            continue;
        }
        let soff = sy as usize * w * 4;
        for x in 0..w {
            let (di, si) = (d + x * 4, soff + x * 4);
            // tiny-skia is RGBA; wl_shm Argb8888 is BGRA on little-endian.
            canvas[di] = (src[si + 2] as f32 * a) as u8;
            canvas[di + 1] = (src[si + 1] as f32 * a) as u8;
            canvas[di + 2] = (src[si] as f32 * a) as u8;
            canvas[di + 3] = (src[si + 3] as f32 * a) as u8;
        }
    }
}

fn connect_ctl() -> Option<UnixDatagram> {
    let display = std::env::var("WAYLAND_DISPLAY").ok()?;
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    let base = std::path::Path::new(&dir);

    // Bind our own address as well as connecting: the compositor replies to it
    // with focus changes, so one socket carries both directions.
    let mine = base.join(format!("{display}-shell"));
    let _ = std::fs::remove_file(&mine);
    let sock = UnixDatagram::bind(&mine).ok()?;
    sock.set_nonblocking(true).ok()?;
    sock.connect(base.join(format!("{display}-ctl"))).ok()?;
    // Announce ourselves so the compositor learns where to send.
    let _ = sock.send(b"hello -");
    Some(sock)
}

struct Shell {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    shm: Shm,
    pool: SlotPool,
    compositor: CompositorState,
    layer_shell: LayerShell,
    toplevels: ForeignToplevelList,
    ctl: Option<UnixDatagram>,
    /// Identifier of the focused window, as reported by the compositor.
    focused: String,
    /// Identifiers of the windows as last drawn, in chip order. Recorded rather
    /// than re-derived so a click always addresses the chip that was actually
    /// rendered — deriving it twice invites the two filters to drift.
    win_ids: Vec<String>,
    layer: LayerSurface,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,

    /// The application menu, present only while open. Destroying the surface
    /// is how it closes — a hidden layer surface would still reserve input.
    menu: Option<LayerSurface>,
    menu_ready: bool,
    apps: Vec<App>,
    query: String,
    sel: usize,
    scroll: usize,
    menu_cursor: Option<(f64, f64)>,
    menu_hover: Option<menu::Hit>,
    /// Recomputed each time the menu opens, and then fixed for as long as it
    /// is up: a panel that resized itself mid-open would move under the cursor.
    geom: menu::Geom,
    /// Read when the menu opens. Recent files and the places both come off the
    /// filesystem, and neither is worth a stat() every frame.
    places: Vec<(String, String)>,
    recents: Vec<sys::Recent>,
    /// When the menu began opening, so the frames in between can show it
    /// arriving rather than simply being there.
    menu_opened: Option<Instant>,

    /// The settings panel, present only while open — same reasoning as the
    /// menu above: a hidden layer surface still takes input.
    settings: Option<LayerSurface>,
    settings_ready: bool,
    page: settings::Page,
    theme: settings::Theme,
    /// Read when the panel opens, not continuously. Uptime is the only field
    /// that drifts, and a panel that repaints once a second to age a number is
    /// a worse trade than one that is right when you open it.
    sysinfo: sys::SystemInfo,
    settings_cursor: Option<(f64, f64)>,
    settings_opened: Option<Instant>,
    settings_hover: Option<settings::Hit>,
    /// Set from the control socket and acted on in draw(): poll_focus has no
    /// QueueHandle, and creating a surface needs one.
    pending_settings: bool,
    /// The output's resolution. Not self.width/self.height — those are the
    /// bar's own surface, which is a strip, and reporting them as the screen
    /// size would be a confidently wrong number.
    screen: Option<(i32, i32)>,

    text: Text,
    /// Decoded application icons, kept for the life of the session: resolving
    /// one walks the icon theme, which is not something to do per frame.
    icon_cache: icons::Icons,
    stats: Stats,
    /// Resolved program path per launcher, None when nothing matched.
    resolved: Vec<Option<String>>,

    width: u32,
    height: u32,
    configured: bool,
    exit: bool,

    /// Cursor position within the bar, if it is over us.
    cursor: Option<(f64, f64)>,
    hover: Option<Target>,
    /// When the hover last changed, and what it moved off. Together these turn
    /// a boolean into something that can be drawn part-way.
    hover_since: Instant,
    /// Cursor as of the last layout. A hover can only change when this does,
    /// which is what lets an idle frame skip measuring any text at all.
    last_cursor: Option<(f64, f64)>,
    hover_prev: Option<Target>,
    /// Set while a panel is playing its closing animation. The surface outlives
    /// the decision to close it by exactly that long.
    menu_closing: Option<Instant>,
    settings_closing: Option<Instant>,
    /// Content signature — redraw only when what is displayed actually changes.
    sig: String,
    last_stats: Instant,
}

fn main() {
    // --snapshot <path>: render one frame to a PNG and exit. The bar is only
    // ever visible inside a running compositor, so this is the only way to
    // inspect its output directly - including from CI or a headless shell.
    let args: Vec<String> = std::env::args().collect();
    // --snapshot-settings <path> [page]: the panel, without a compositor. The
    // same reason the bar and menu have one — a layout is easier to judge from
    // a file than from a screen you have to reproduce first.
    if let Some(i) = args.iter().position(|a| a == "--snapshot-settings") {
        let path = args.get(i + 1).cloned().unwrap_or_else(|| "settings.png".into());
        let page = match args.get(i + 2).map(String::as_str) {
            Some("display") => settings::Page::Display,
            Some("network") => settings::Page::Network,
            Some("appearance") => settings::Page::Appearance,
            _ => settings::Page::About,
        };
        snapshot_settings(&path, page);
        return;
    }
    if args.iter().any(|a| a == "--snapshot-menu") {
        snapshot_menu(
            args.iter()
                .position(|a| a == "--snapshot-menu")
                .and_then(|i| args.get(i + 1))
                .cloned()
                .unwrap_or_else(|| "menu.png".into())
                .as_str(),
        );
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--snapshot") {
        let path = args.get(i + 1).cloned().unwrap_or_else(|| "bar.png".into());
        snapshot(&path);
        return;
    }

    let conn = match Connection::connect_to_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[shell] no Wayland display: {e}");
            std::process::exit(1);
        }
    };

    let (globals, mut queue) = registry_queue_init(&conn).expect("registry");
    let qh = queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).expect("wl_compositor");
    let layer_shell = LayerShell::bind(&globals, &qh).expect("wlr-layer-shell not supported");
    let shm = Shm::bind(&globals, &qh).expect("wl_shm");

    let Some(text) = Text::new() else {
        eprintln!("[shell] no usable font found");
        std::process::exit(1);
    };

    let surface = compositor.create_surface(&qh);
    let layer =
        layer_shell.create_layer_surface(&qh, surface, Layer::Top, Some("starx-bar"), None);

    // Anchored to the bottom only, so the compositor centres us horizontally.
    layer.set_anchor(Anchor::BOTTOM);
    layer.set_margin(0, 0, MARGIN, 0);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer.set_size(600, render::H as u32);
    // Reserve the strip we occupy, so maximised windows stop above the bar.
    layer.set_exclusive_zone(render::H as i32 + MARGIN);
    layer.commit();

    let pool = SlotPool::new(600 * render::H as usize * 4, &shm).expect("shm pool");

    let mut shell = Shell {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        shm,
        pool,
        compositor,
        layer_shell,
        toplevels: ForeignToplevelList::new(&globals, &qh),
        ctl: connect_ctl(),
        focused: String::new(),
        win_ids: Vec::new(),
        layer,
        pointer: None,
        keyboard: None,
        menu: None,
        menu_ready: false,
        apps: apps::scan(),
        query: String::new(),
        sel: 0,
        scroll: 0,
        menu_cursor: None,
        menu_hover: None,
        geom: menu::Geom::for_screen(1280, 800),
        places: Vec::new(),
        recents: Vec::new(),
        menu_opened: None,
        settings: None,
        settings_ready: false,
        page: settings::Page::About,
        theme: settings::Theme::load(),
        sysinfo: sys::SystemInfo::read(),
        settings_cursor: None,
        settings_opened: None,
        settings_hover: None,
        pending_settings: false,
        screen: None,

        text,
        icon_cache: icons::Icons::default(),
        stats: Stats::new(),
        resolved: LAUNCHERS.iter().map(|l| sys::resolve(l.execs)).collect(),
        width: 600,
        height: render::H as u32,
        configured: false,
        exit: false,
        cursor: None,
        hover: None,
        hover_since: Instant::now(),
        last_cursor: None,
        hover_prev: None,
        menu_closing: None,
        settings_closing: None,
        sig: String::new(),
        last_stats: Instant::now(),
    };
    shell.stats.refresh();

    let missing: Vec<&str> = LAUNCHERS
        .iter()
        .zip(&shell.resolved)
        .filter(|(_, r)| r.is_none())
        .map(|(l, _)| l.label)
        .collect();
    if missing.is_empty() {
        println!("[shell] starx-shell up");
    } else {
        println!("[shell] starx-shell up — not installed: {}", missing.join(", "));
    }
    loop {
        if queue.blocking_dispatch(&mut shell).is_err() || shell.exit {
            break;
        }
    }
}

/// Render the settings panel to a PNG.
fn snapshot_settings(path: &str, page: settings::Page) {
    let Some(mut text) = Text::new() else {
        eprintln!("[shell] no usable font");
        std::process::exit(1);
    };
    let (w, h) = (settings::W as u32, settings::H as u32);
    let mut pm = Pixmap::new(w, h).expect("pixmap");
    // Opaque behind the panel: its own background is translucent, and contrast
    // cannot be judged against transparency.
    pm.fill(tiny_skia::Color::from_rgba8(30, 31, 41, 255));

    let info = sys::SystemInfo::read();
    let theme = settings::Theme::load();
    settings::draw(&mut pm, &mut text, page, &info, &theme, "1280 x 800", None);

    match pm.save_png(path) {
        Ok(()) => println!("[shell] wrote {path} ({w}x{h})"),
        Err(e) => eprintln!("[shell] could not write {path}: {e}"),
    }
}

/// Render the application menu to a PNG, with a sample query typed in.
fn snapshot_menu(path: &str) {
    let Some(mut text) = Text::new() else {
        eprintln!("[shell] no usable font");
        std::process::exit(1);
    };
    let apps = apps::scan();
    let query = "";
    let hits = apps::filter(&apps, query);

    // The snapshot targets a 1280x800 display, which is what the ISO runs at.
    let g = menu::Geom::for_screen(1280, 800);
    let mut pm = Pixmap::new(g.w as u32, g.h as u32).expect("pixmap");
    // Composited over the wallpaper charcoal: the menu is translucent, so its
    // contrast cannot be judged against transparency.
    pm.fill(tiny_skia::Color::from_rgba8(30, 31, 41, 255));
    let theme = settings::Theme::load();
    let (clock, date) = sys::clock(theme.clock24);
    let pins = menu::pinned(&apps, g.pins());
    menu::draw(
        &mut pm,
        &mut text,
        &g,
        &sys::user_name(),
        query,
        &hits,
        0,
        0,
        &pins,
        &sys::places(),
        &sys::recent_files(g.recents()),
        &clock,
        &date,
        theme.accent_color(),
        None,
        &mut icons::Icons::default(),
    );

    match pm.save_png(path) {
        Ok(()) => println!("[shell] wrote {path} ({} apps)", hits.len()),
        Err(e) => {
            eprintln!("[shell] could not write {path}: {e}");
            std::process::exit(1);
        }
    }
}

/// Magnification for --snapshot, from the optional third argument.
fn args_scale() -> u32 {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == "--snapshot")
        .and_then(|i| args.get(i + 2))
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
        .clamp(1, 8)
}

/// Render one representative frame to a PNG, with stand-in windows so the
/// window-chip styling is visible too.
fn snapshot(path: &str) {
    let Some(mut text) = Text::new() else {
        eprintln!("[shell] no usable font");
        std::process::exit(1);
    };
    let mut stats = Stats::new();
    stats.refresh();
    let (clock, date) = sys::clock(settings::Theme::load().clock24);

    let wins = vec![
        WinEntry { title: "Terminal".into(), id: "1".into(), focused: true },
        WinEntry { title: "Epiphany — Starx".into(), id: "2".into(), focused: false },
    ];

    let layout = Layout::compute(&text, &stats, &clock, &date, &wins);
    let w = layout.width.ceil() as u32;
    let mut pm = Pixmap::new(w, render::H as u32).expect("pixmap");

    // The bar is translucent; on a transparent PNG its own contrast is
    // impossible to judge, so composite it over the wallpaper charcoal.
    pm.fill(tiny_skia::Color::from_rgba8(30, 31, 41, 255));
    let available: Vec<bool> =
        LAUNCHERS.iter().map(|l| sys::resolve(l.execs).is_some()).collect();
    render::draw(
        &mut pm, &mut text, &layout, &stats, &clock, &date, &wins,
        render::Hover::default(), &available,
        settings::Theme::load().accent_color(),
        &mut icons::Icons::default(),
    );

    // Optional integer magnification, nearest-neighbour: shows exactly the
    // pixels the user sees, just large enough to judge 32px icon detail.
    let scale: u32 = args_scale();
    if scale > 1 {
        let (sw, sh) = (pm.width() * scale, pm.height() * scale);
        let mut big = Pixmap::new(sw, sh).expect("pixmap");
        {
            let src = pm.data().to_vec();
            let (w0, h0) = (pm.width(), pm.height());
            let dst = big.data_mut();
            for y in 0..sh {
                for x in 0..sw {
                    let (sx, sy) = (x / scale, y / scale);
                    let si = (((sy.min(h0 - 1)) * w0 + sx.min(w0 - 1)) * 4) as usize;
                    let di = ((y * sw + x) * 4) as usize;
                    dst[di..di + 4].copy_from_slice(&src[si..si + 4]);
                }
            }
        }
        pm = big;
    }

    match pm.save_png(path) {
        Ok(()) => println!("[shell] wrote {path} ({w}x{})", render::H as u32),
        Err(e) => {
            eprintln!("[shell] could not write {path}: {e}");
            std::process::exit(1);
        }
    }
}

impl Shell {
    /// The hover as something drawable: which target, and how far through.
    fn hover_state(&self) -> render::Hover {
        let t = ease_out(phase(self.hover_since, HOVER_MS));
        render::Hover {
            target: self.hover,
            t,
            leaving: self.hover_prev,
            leaving_t: 1.0 - t,
        }
    }

    /// Note a hover change so it can be animated rather than switched.
    fn set_hover(&mut self, next: Option<Target>) {
        if next != self.hover {
            // Whatever was arriving becomes what is leaving, so a pointer
            // sweeping along the bar hands off cleanly instead of snapping.
            self.hover_prev = self.hover;
            self.hover = next;
            self.hover_since = Instant::now();
        }
    }

    /// Whether a hover transition is still running.
    fn hover_animating(&self) -> bool {
        (self.hover.is_some() || self.hover_prev.is_some())
            && phase(self.hover_since, HOVER_MS) < 1.0
    }

    fn spawn(&self, i: usize) {
        let Some(l) = LAUNCHERS.get(i) else { return };
        let Some(Some(exec)) = self.resolved.get(i) else {
            eprintln!("[shell] {} is not installed", l.label);
            return;
        };
        let mut cmd = Command::new(exec);
        cmd.args(l.args);
        // Before the launcher's own env, so a launcher can still override it.
        sys::wayland_only(&mut cmd);
        for (k, v) in l.env {
            let v = sys::expand(v);
            // LD_LIBRARY_PATH must extend, not replace: the compositor sets it
            // to reach WSL's GPU libraries, and children inherit that.
            if *k == "LD_LIBRARY_PATH" {
                let merged = match std::env::var("LD_LIBRARY_PATH") {
                    Ok(existing) if !existing.is_empty() => format!("{v}:{existing}"),
                    _ => v,
                };
                cmd.env(k, merged);
            } else {
                cmd.env(k, v);
            }
        }
        match cmd.spawn() {
            Ok(_) => println!("[shell] launched {} ({exec})", l.label),
            // A launcher whose program vanished should say so, not die.
            Err(e) => eprintln!("[shell] {} failed: {e}", l.label),
        }
    }

    /// Ask the compositor to raise the i-th chip's window.
    fn focus_window(&mut self, i: usize) {
        let Some(id) = self.win_ids.get(i).cloned() else {
            return;
        };
        match self.ctl.as_ref() {
            Some(c) => {
                if let Err(e) = c.send(format!("focus {id}").as_bytes()) {
                    eprintln!("[shell] control send failed: {e}");
                }
            }
            None => eprintln!("[shell] no control socket; cannot focus"),
        }
    }

    /// Read any focus updates the compositor has pushed. Returns true if the
    /// focused window changed.
    fn poll_focus(&mut self) -> bool {
        let Some(ctl) = self.ctl.as_ref() else { return false };
        let mut buf = [0u8; 256];
        let mut changed = false;
        let mut launch = None;
        let mut open_settings = false;
        while let Ok(n) = ctl.recv(&mut buf) {
            if n == 0 {
                break;
            }
            let msg = String::from_utf8_lossy(&buf[..n]).trim().to_string();
            if let Some(id) = msg.strip_prefix("focused ") {
                if self.focused != id {
                    self.focused = id.to_string();
                    changed = true;
                }
            } else if msg == "settings" {
                open_settings = true;
            } else if let Some(n) = msg.strip_prefix("launch ") {
                // The compositor owns the keybinding; the shell owns the
                // launcher list, so it does the spawning.
                if let Ok(i) = n.parse::<usize>() {
                    launch = Some(i);
                }
            }
        }
        if let Some(i) = launch {
            self.spawn(i);
        }
        if open_settings {
            self.pending_settings = true;
        }
        changed
    }

    /// Per-launcher availability, for the renderer's dimming.
    fn availability(&self) -> Vec<bool> {
        self.resolved.iter().map(|r| r.is_some()).collect()
    }

    /// Open or close the application menu.
    fn toggle_menu(&mut self, qh: &QueueHandle<Self>) {
        if self.menu.is_some() {
            // Kept alive until the animation finishes; draw_menu destroys it.
            if self.menu_closing.is_none() {
                self.menu_closing = Some(Instant::now());
                self.menu_cursor = None;
                self.menu_hover = None;
            }
            return;
        }

        // Sized to the screen at the moment it opens. A display can change
        // under a running session, and the panel that opens after that should
        // be the right size for it.
        let (sw, sh) = self.screen.unwrap_or((1280, 800));
        self.geom = menu::Geom::for_screen(sw, sh);

        // Rescan on open: something may have been installed since startup, and
        // the recent files are certainly not what they were.
        self.apps = apps::scan();
        self.places = sys::places();
        self.recents = sys::recent_files(6);
        self.menu_hover = None;
        self.query.clear();
        self.sel = 0;
        self.scroll = 0;

        let surface = self.compositor.create_surface(qh);
        let menu = self.layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Overlay,
            Some("starx-menu"),
            None,
        );
        // Anchored to the bottom and centred horizontally: it rises from the
        // bar rather than from a corner, and at this size a left-aligned panel
        // would sit off to one side of the screen.
        menu.set_anchor(Anchor::BOTTOM);
        menu.set_margin(0, 0, (render::H as i32) + MARGIN * 2, 0);
        menu.set_size(self.geom.w as u32, self.geom.h as u32);
        // Exclusive so typing goes to the search field rather than a window.
        menu.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        // Not an exclusive zone: a menu overlays, it does not reserve space.
        menu.set_exclusive_zone(0);
        menu.commit();
        self.menu_opened = Some(Instant::now());
        self.menu_closing = None;
        self.menu = Some(menu);
    }

    /// Record the output's resolution, preferring the mode the display is
    /// actually running over any logical size a scale factor may have derived.
    fn note_output(&mut self, o: &wl_output::WlOutput) {
        let Some(info) = self.output_state.info(o) else { return };
        self.screen = info
            .modes
            .iter()
            .find(|m| m.current)
            .map(|m| m.dimensions)
            .or(info.logical_size);
    }

    /// Open or close the settings panel.
    fn toggle_settings(&mut self, qh: &QueueHandle<Self>) {
        if self.settings.is_some() {
            if self.settings_closing.is_none() {
                self.settings_closing = Some(Instant::now());
                self.settings_cursor = None;
                self.settings_hover = None;
            }
            return;
        }

        // Re-read on open. Uptime and the address both change while Starx runs.
        self.sysinfo = sys::SystemInfo::read();

        let surface = self.compositor.create_surface(qh);
        let panel = self.layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Overlay,
            Some("starx-settings"),
            None,
        );
        // No anchor: the compositor centres a layer surface that asks for no
        // edge, which is where a settings panel belongs.
        panel.set_size(settings::W as u32, settings::H as u32);
        panel.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        panel.set_exclusive_zone(0);
        panel.commit();
        self.settings_opened = Some(Instant::now());
        self.settings_closing = None;
        self.settings = Some(panel);
    }

    fn draw_settings(&mut self, _qh: &QueueHandle<Self>) {
        let Some(panel) = self.settings.as_ref() else { return };
        if !self.settings_ready {
            return;
        }
        let (w, h) = (settings::W as u32, settings::H as u32);
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };

        let display = match self.screen {
            Some((w, h)) => format!("{w} x {h}"),
            None => "unknown".to_string(),
        };
        let mut pm = Pixmap::new(w, h).expect("pixmap");
        settings::draw(
            &mut pm,
            &mut self.text,
            self.page,
            &self.sysinfo,
            &self.theme,
            &display,
            self.settings_hover,
        );

        let t = match self.settings_closing {
            Some(at) => 1.0 - ease_out(phase(at, CLOSE_MS)),
            None => self
                .settings_opened
                .map(|o| ease_out(phase(o, OPEN_MS)))
                .unwrap_or(1.0),
        };
        blit_panel(canvas, &pm, ((1.0 - t) * OPEN_RISE) as i32, t);

        let surface = panel.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        if buffer.attach_to(surface).is_ok() {
            panel.commit();
        }
    }

    /// Act on a click inside the settings panel.
    fn settings_click(&mut self, hit: settings::Hit, qh: &QueueHandle<Self>) {
        match hit {
            settings::Hit::Close => self.toggle_settings(qh),
            settings::Hit::Nav(i) => {
                if let Some(p) = settings::Page::ALL.get(i) {
                    self.page = *p;
                }
            }
            settings::Hit::Accent(i) => {
                if let Some((_, rgb)) = settings::ACCENTS.get(i) {
                    self.theme.accent = *rgb;
                    self.theme.save();
                    // The bar draws in the accent too, so it has to repaint.
                    self.sig.clear();
                }
            }
            settings::Hit::ClockFormat => {
                self.theme.clock24 = !self.theme.clock24;
                self.theme.save();
                self.sig.clear();
            }
        }
    }

    /// Act on a click somewhere in the start menu.
    fn menu_click(&mut self, hit: menu::Hit, qh: &QueueHandle<Self>) {
        match hit {
            menu::Hit::Row(row) => {
                self.sel = self.scroll + row;
                self.launch_selected(qh);
            }
            menu::Hit::Pin(i) => {
                let pins = menu::pinned(&self.apps, self.geom.pins());
                if let Some(pin) = pins.get(i) {
                    if let Some(exec) = sys::resolve(
                        &pin.argv.iter().map(String::as_str).collect::<Vec<_>>(),
                    ) {
                        self.run(&exec, &[]);
                    }
                }
                self.toggle_menu(qh);
            }
            menu::Hit::Place(i) => {
                if let Some((_, path)) = self.places.get(i).cloned() {
                    self.open_path(&path);
                }
                self.toggle_menu(qh);
            }
            menu::Hit::Recent(i) => {
                if let Some(path) = self.recents.get(i).map(|r| r.path.clone()) {
                    self.open_path(&path);
                }
                self.toggle_menu(qh);
            }
            menu::Hit::Power => {
                // Ask the compositor rather than running poweroff here. The
                // shell cannot tell whether Starx owns the machine or is a
                // window inside another desktop, and running poweroff in the
                // second case would try to shut down the host.
                if let Some(ctl) = self.ctl.as_ref() {
                    let _ = ctl.send(b"quit");
                }
                self.toggle_menu(qh);
            }
        }
    }

    /// Hand a file or folder to whatever opens it.
    fn open_path(&self, path: &str) {
        let candidates: [(&str, Vec<&str>); 2] =
            [("xdg-open", vec![path]), ("pcmanfm", vec![path])];
        for (exec, args) in candidates {
            let Some(found) = sys::resolve(&[exec]) else { continue };
            let mut c = Command::new(found);
            c.args(args);
            sys::wayland_only(&mut c);
            if c.spawn().is_ok() {
                return;
            }
        }
        eprintln!("[shell] nothing available to open {path}");
    }

    /// Spawn a resolved program as a Starx client.
    fn run(&self, exec: &str, args: &[&str]) {
        let mut c = Command::new(exec);
        c.args(args);
        sys::wayland_only(&mut c);
        match c.spawn() {
            Ok(_) => println!("[shell] launched {exec}"),
            Err(e) => eprintln!("[shell] {exec} failed: {e}"),
        }
    }

    fn launch_selected(&mut self, qh: &QueueHandle<Self>) {
        let hits = apps::filter(&self.apps, &self.query);
        let Some(app) = hits.get(self.sel).copied().cloned() else { return };

        // Settings is not a program, so it cannot be spawned like one. The
        // menu is still the right place to find it — that is where anyone
        // would look.
        if app.argv.first().map(String::as_str) == Some(settings::MENU_ENTRY) {
            self.toggle_menu(qh);
            self.toggle_settings(qh);
            return;
        }

        let mut cmd = if app.terminal {
            // Terminal apps need an emulator to live in.
            let mut c = Command::new("foot");
            c.args(["-T", "Terminal", "-e"]);
            for a in &app.argv {
                c.arg(a);
            }
            c
        } else {
            let mut c = Command::new(&app.argv[0]);
            c.args(&app.argv[1..]);
            c
        };
        sys::wayland_only(&mut cmd);
        match cmd.spawn() {
            Ok(_) => println!("[shell] launched {}", app.name),
            Err(e) => eprintln!("[shell] {} failed: {e}", app.name),
        }
        self.toggle_menu(qh);
    }

    /// Keep the selected row on screen.
    fn scroll_to_sel(&mut self) {
        let rows = self.geom.rows();
        if self.sel < self.scroll {
            self.scroll = self.sel;
        } else if self.sel >= self.scroll + rows {
            self.scroll = self.sel + 1 - rows;
        }
    }

    fn draw_menu(&mut self, qh: &QueueHandle<Self>) {
        let Some(menu) = self.menu.as_ref() else { return };
        if !self.menu_ready {
            return;
        }
        let (w, h) = (self.geom.w as u32, self.geom.h as u32);
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };

        let g = self.geom;
        let hits = apps::filter(&self.apps, &self.query);
        let pins = menu::pinned(&self.apps, g.pins());
        let shown = g.rows().min(hits.len().saturating_sub(self.scroll));
        let recents = self.recents.len().min(g.recents());
        let hover = self.menu_cursor.and_then(|(x, y)| {
            menu::hit(&g, x, y, shown, pins.len(), self.places.len(), recents)
        });
        self.menu_hover = hover;

        let (clock, date) = sys::clock(self.theme.clock24);
        let mut pm = Pixmap::new(w, h).expect("pixmap");
        menu::draw(
            &mut pm,
            &mut self.text,
            &g,
            &sys::user_name(),
            &self.query,
            &hits,
            self.scroll,
            self.sel,
            &pins,
            &self.places,
            &self.recents[..recents],
            &clock,
            &date,
            self.theme.accent_color(),
            hover,
            &mut self.icon_cache,
        );

        let t = match self.menu_closing {
            // Closing runs the same shape backwards: it sinks as it fades.
            Some(at) => 1.0 - ease_out(phase(at, CLOSE_MS)),
            None => self
                .menu_opened
                .map(|o| ease_out(phase(o, OPEN_MS)))
                .unwrap_or(1.0),
        };
        blit_panel(canvas, &pm, ((1.0 - t) * OPEN_RISE) as i32, t);

        let surface = menu.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        if buffer.attach_to(surface).is_ok() {
            menu.commit();
        }
        let _ = qh;
    }

    fn draw(&mut self, qh: &QueueHandle<Self>) {
        // Stats are polled, not pushed; once a second is plenty.
        if self.last_stats.elapsed().as_millis() >= 1000 {
            self.stats.refresh();
            self.last_stats = Instant::now();
        }

        self.poll_focus();
        if std::mem::take(&mut self.pending_settings) {
            self.toggle_settings(qh);
        }

        // A panel on its way in or out is the only thing on screen that changes
        // without input, so it has to ask for the frames it needs.
        let running = |o: &Option<Instant>, ms: f32| {
            o.is_some_and(|t| phase(t, ms) < 1.0)
        };

        // Finished closing: now the surface can go. Dropping it is what closes
        // a layer surface — a hidden one would still take input.
        if self.menu_closing.is_some_and(|t| phase(t, CLOSE_MS) >= 1.0) {
            self.menu = None;
            self.menu_ready = false;
            self.menu_closing = None;
            self.query.clear();
            self.sel = 0;
            self.scroll = 0;
        } else if self.menu.is_some()
            && (running(&self.menu_opened, OPEN_MS) || self.menu_closing.is_some())
        {
            self.draw_menu(qh);
        }

        if self.settings_closing.is_some_and(|t| phase(t, CLOSE_MS) >= 1.0) {
            self.settings = None;
            self.settings_ready = false;
            self.settings_closing = None;
        } else if self.settings.is_some()
            && (running(&self.settings_opened, OPEN_MS) || self.settings_closing.is_some())
        {
            self.draw_settings(qh);
        }
        let (clock, date) = sys::clock(self.theme.clock24);

        // The protocol lists toplevels but says nothing about focus, so the
        // compositor reports it separately over the control socket.
        let wins: Vec<WinEntry> = self
            .toplevels
            .toplevels()
            .iter()
            .filter_map(|t| self.toplevels.info(t))
            .map(|i| WinEntry {
                title: apps::display_name(&i.app_id, &i.title),
                focused: !self.focused.is_empty() && i.identifier == self.focused,
                id: i.identifier.clone(),
            })
            .filter(|w| !w.title.is_empty())
            .collect();

        self.win_ids = wins.iter().map(|w| w.id.clone()).collect();

        // Decide whether to draw before doing anything expensive.
        //
        // Layout::compute measures every label with fontdue, and it used to run
        // above this check — so the bar measured its own text sixty times a
        // second in order to conclude it had nothing to redraw. Idle cost was
        // a fifth of a core. The signature is built from the raw values
        // instead, which is a handful of string compares.
        let titles: Vec<&str> = wins.iter().map(|w| w.title.as_str()).collect();
        let sig = format!(
            "{clock}|{date}|{}|{:?}|{}",
            self.stats.cpu_label(),
            titles,
            self.focused
        );
        // Hover is not in the signature: it is derived from the layout, which
        // is what this is trying to avoid computing. The cursor moving is the
        // cheaper question, and it is the only thing that can change a hover.
        let cursor_moved = self.cursor != self.last_cursor;
        if sig == self.sig && !cursor_moved && !self.hover_animating() {
            // Nothing visible changed — keep the callback chain alive without
            // repainting, so the clock still ticks next second.
            let s = self.layer.wl_surface();
            s.frame(qh, FrameCallbackData(s.clone()));
            self.layer.commit();
            return;
        }
        self.sig = sig;
        self.last_cursor = self.cursor;

        let layout = Layout::compute(&self.text, &self.stats, &clock, &date, &wins);
        self.set_hover(self.cursor.and_then(|(x, y)| layout.hit(x, y)));
        // Resolved before the buffer is taken: create_buffer borrows the pool
        // out of self for as long as the canvas lives.
        let hover = self.hover_state();

        let want_w = layout.width.ceil() as u32;
        if want_w != self.width {
            // Content changed width (the CPU chip grew a digit); ask for the
            // new size and let the configure that follows drive the redraw.
            self.width = want_w;
            self.layer.set_size(want_w, self.height);
            self.layer.commit();
        }

        // Computed before the pool is borrowed mutably below.
        let available = self.availability();

        let (w, h) = (self.width.max(1), self.height.max(1));
        let stride = w as i32 * 4;
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, stride, wl_shm::Format::Argb8888)
        else {
            eprintln!("[shell] could not allocate buffer");
            return;
        };

        let mut pm = Pixmap::new(w, h).expect("pixmap");
        render::draw(
            &mut pm,
            &mut self.text,
            &layout,
            &self.stats,
            &clock,
            &date,
            &wins,
            hover,
            &available,
            self.theme.accent_color(),
            &mut self.icon_cache,
        );

        // tiny-skia is premultiplied RGBA; wl_shm Argb8888 is premultiplied
        // BGRA in memory on little-endian. Same alpha convention, swapped
        // channels.
        for (dst, src) in canvas.chunks_exact_mut(4).zip(pm.data().chunks_exact(4)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = src[3];
        }

        let surface = self.layer.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        surface.frame(qh, FrameCallbackData(surface.clone()));
        if let Err(e) = buffer.attach_to(surface) {
            eprintln!("[shell] attach failed: {e}");
            return;
        }
        self.layer.commit();
    }
}

// ---------------------------------------------------------------- handlers

impl CompositorHandler for Shell {
    fn scale_factor_changed(
        &mut self,
        _c: &Connection,
        _qh: &QueueHandle<Self>,
        _s: &wl_surface::WlSurface,
        _new: i32,
    ) {
    }

    fn transform_changed(
        &mut self,
        _c: &Connection,
        _qh: &QueueHandle<Self>,
        _s: &wl_surface::WlSurface,
        _t: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _c: &Connection,
        qh: &QueueHandle<Self>,
        s: &wl_surface::WlSurface,
        _time: u32,
    ) {
        // Only the bar drives itself off frame callbacks; the menu repaints on
        // input.
        if s == self.layer.wl_surface() {
            self.draw(qh);
        }
    }

    fn surface_enter(
        &mut self,
        _c: &Connection,
        _qh: &QueueHandle<Self>,
        _s: &wl_surface::WlSurface,
        _o: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _c: &Connection,
        _qh: &QueueHandle<Self>,
        _s: &wl_surface::WlSurface,
        _o: &wl_output::WlOutput,
    ) {
    }
}

impl LayerShellHandler for Shell {
    fn closed(&mut self, _c: &Connection, _qh: &QueueHandle<Self>, _l: &LayerSurface) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _c: &Connection,
        qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        if self.menu.as_ref().is_some_and(|m| m.wl_surface() == layer.wl_surface()) {
            self.menu_ready = true;
            self.draw_menu(qh);
            return;
        }
        if self.settings.as_ref().is_some_and(|p| p.wl_surface() == layer.wl_surface()) {
            self.settings_ready = true;
            self.draw_settings(qh);
            return;
        }
        if configure.new_size.0 > 0 {
            self.width = configure.new_size.0;
        }
        if configure.new_size.1 > 0 {
            self.height = configure.new_size.1;
        }
        // Force a repaint: the signature is unchanged but the buffer is not.
        self.sig.clear();
        if !self.configured {
            self.configured = true;
        }
        self.draw(qh);
    }
}

impl PointerHandler for Shell {
    fn pointer_frame(
        &mut self,
        _c: &Connection,
        qh: &QueueHandle<Self>,
        _p: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let mut clicked = None;
        let mut menu_click = None;
        let mut settings_click = None;
        for e in events {
            // The settings panel is its own surface, with its own coordinates.
            if self.settings.as_ref().is_some_and(|p| &e.surface == p.wl_surface()) {
                match e.kind {
                    PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                        self.settings_cursor = Some(e.position);
                        self.settings_hover =
                            settings::hit(e.position.0, e.position.1, self.page);
                    }
                    PointerEventKind::Leave { .. } => {
                        self.settings_cursor = None;
                        self.settings_hover = None;
                    }
                    PointerEventKind::Release { button, .. } if button == 0x110 => {
                        settings_click = settings::hit(e.position.0, e.position.1, self.page);
                    }
                    _ => {}
                }
                continue;
            }
            // The menu is a separate surface with its own coordinate space.
            if self.menu.as_ref().is_some_and(|m| &e.surface == m.wl_surface()) {
                match e.kind {
                    PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                        self.menu_cursor = Some(e.position);
                    }
                    PointerEventKind::Leave { .. } => self.menu_cursor = None,
                    PointerEventKind::Release { button, .. } if button == 0x110 => {
                        self.menu_cursor = Some(e.position);
                        menu_click = self.menu_hover;
                    }
                    _ => {}
                }
                continue;
            }
            if &e.surface != self.layer.wl_surface() {
                continue;
            }
            match e.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    self.cursor = Some(e.position);
                }
                PointerEventKind::Leave { .. } => {
                    self.cursor = None;
                }
                // Act on release, not press: it is the standard affordance, and
                // it lets a mis-aimed press be cancelled by moving off the tile.
                PointerEventKind::Release { button, .. } if button == 0x110 => {
                    self.cursor = Some(e.position);
                    clicked = self.hover;
                }
                _ => {}
            }
        }
        match clicked {
            Some(Target::Menu) => self.toggle_menu(qh),
            Some(Target::Launch(i)) => self.spawn(i),
            // ext-foreign-toplevel-list is read-only: it can name a window but
            // not raise one. Focusing from here needs an activation protocol.
            Some(Target::Window(i)) => self.focus_window(i),
            None => {}
        }
        if let Some(hit) = settings_click {
            self.settings_click(hit, qh);
            self.draw_settings(qh);
            self.draw(qh);
            return;
        }
        if let Some(hit) = menu_click {
            self.menu_click(hit, qh);
            self.draw(qh);
            return;
        }

        // Hover changed the frame's contents, so repaint.
        self.draw_settings(qh);
        self.draw_menu(qh);
        self.draw(qh);
    }
}

impl SeatHandler for Shell {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _c: &Connection, _qh: &QueueHandle<Self>, _s: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _c: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer && self.pointer.is_none() {
            match self.seat_state.get_pointer(qh, &seat) {
                Ok(p) => self.pointer = Some(p),
                Err(e) => eprintln!("[shell] no pointer: {e}"),
            }
        }
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            match self.seat_state.get_keyboard(qh, &seat, None) {
                Ok(k) => self.keyboard = Some(k),
                Err(e) => eprintln!("[shell] no keyboard: {e}"),
            }
        }
    }

    fn remove_capability(
        &mut self,
        _c: &Connection,
        _qh: &QueueHandle<Self>,
        _s: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer {
            if let Some(p) = self.pointer.take() {
                p.release();
            }
        }
        if capability == Capability::Keyboard {
            if let Some(k) = self.keyboard.take() {
                k.release();
            }
        }
    }

    fn remove_seat(&mut self, _c: &Connection, _qh: &QueueHandle<Self>, _s: wl_seat::WlSeat) {}
}

impl OutputHandler for Shell {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _c: &Connection, _qh: &QueueHandle<Self>, o: wl_output::WlOutput) {
        self.note_output(&o);
    }
    fn update_output(&mut self, _c: &Connection, _qh: &QueueHandle<Self>, o: wl_output::WlOutput) {
        self.note_output(&o);
    }
    fn output_destroyed(&mut self, _c: &Connection, _qh: &QueueHandle<Self>, _o: wl_output::WlOutput) {}
}

impl KeyboardHandler for Shell {
    fn enter(
        &mut self,
        _c: &Connection,
        _qh: &QueueHandle<Self>,
        _kb: &wl_keyboard::WlKeyboard,
        _s: &wl_surface::WlSurface,
        _serial: u32,
        _raw: &[u32],
        _keysyms: &[Keysym],
    ) {
    }

    fn leave(
        &mut self,
        _c: &Connection,
        _qh: &QueueHandle<Self>,
        _kb: &wl_keyboard::WlKeyboard,
        _s: &wl_surface::WlSurface,
        _serial: u32,
    ) {
    }

    fn press_key(
        &mut self,
        _c: &Connection,
        qh: &QueueHandle<Self>,
        _kb: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        // The panel takes keyboard focus while open, so it answers first.
        if self.settings.is_some() {
            if event.keysym == Keysym::Escape {
                self.toggle_settings(qh);
                self.draw(qh);
            }
            return;
        }
        if self.menu.is_none() {
            return;
        }
        let hits_len = apps::filter(&self.apps, &self.query).len();

        match event.keysym {
            Keysym::Escape => {
                self.toggle_menu(qh);
                self.draw(qh);
                return;
            }
            Keysym::Return | Keysym::KP_Enter => {
                self.launch_selected(qh);
                self.draw(qh);
                return;
            }
            Keysym::BackSpace => {
                self.query.pop();
                self.sel = 0;
                self.scroll = 0;
            }
            Keysym::Down => {
                if hits_len > 0 {
                    self.sel = (self.sel + 1).min(hits_len - 1);
                    self.scroll_to_sel();
                }
            }
            Keysym::Up => {
                self.sel = self.sel.saturating_sub(1);
                self.scroll_to_sel();
            }
            _ => {
                // Only characters that actually type something; modifiers and
                // function keys produce no utf8 and must not corrupt the query.
                if let Some(t) = event.utf8.as_deref() {
                    if !t.is_empty() && !t.chars().any(|c| c.is_control()) {
                        self.query.push_str(t);
                        self.sel = 0;
                        self.scroll = 0;
                    }
                }
            }
        }
        self.draw_menu(qh);
    }

    fn release_key(
        &mut self,
        _c: &Connection,
        _qh: &QueueHandle<Self>,
        _kb: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _event: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _c: &Connection,
        _qh: &QueueHandle<Self>,
        _kb: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _mods: Modifiers,
        _raw: RawModifiers,
        _layout: u32,
    ) {
    }

    /// Held keys repeat, which is what makes backspace usable in the search
    /// field; route them exactly like a fresh press.
    fn repeat_key(
        &mut self,
        c: &Connection,
        qh: &QueueHandle<Self>,
        kb: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        self.press_key(c, qh, kb, serial, event);
    }
}

impl ForeignToplevelListHandler for Shell {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelList {
        &mut self.toplevels
    }

    fn new_toplevel(
        &mut self,
        _c: &Connection,
        qh: &QueueHandle<Self>,
        _h: wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
    ) {
        self.sig.clear();
        self.draw(qh);
    }

    fn update_toplevel(
        &mut self,
        _c: &Connection,
        qh: &QueueHandle<Self>,
        _h: wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
    ) {
        self.sig.clear();
        self.draw(qh);
    }

    fn toplevel_closed(
        &mut self,
        _c: &Connection,
        qh: &QueueHandle<Self>,
        _h: wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
    ) {
        self.sig.clear();
        self.draw(qh);
    }
}

impl ShmHandler for Shell {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for Shell {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(Shell);
// 0.21 replaced the per-protocol delegate macros with one blanket impl.
delegate_dispatch2!(Shell);
