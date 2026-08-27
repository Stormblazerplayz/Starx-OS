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
mod render;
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

    text: Text,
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
    /// Content signature — redraw only when what is displayed actually changes.
    sig: String,
    last_stats: Instant,
}

fn main() {
    // --snapshot <path>: render one frame to a PNG and exit. The bar is only
    // ever visible inside a running compositor, so this is the only way to
    // inspect its output directly - including from CI or a headless shell.
    let args: Vec<String> = std::env::args().collect();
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
        text,
        stats: Stats::new(),
        resolved: LAUNCHERS.iter().map(|l| sys::resolve(l.execs)).collect(),
        width: 600,
        height: render::H as u32,
        configured: false,
        exit: false,
        cursor: None,
        hover: None,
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

/// Render the application menu to a PNG, with a sample query typed in.
fn snapshot_menu(path: &str) {
    let Some(mut text) = Text::new() else {
        eprintln!("[shell] no usable font");
        std::process::exit(1);
    };
    let apps = apps::scan();
    let query = "";
    let hits = apps::filter(&apps, query);

    let mut pm = Pixmap::new(render::MENU_W as u32, render::MENU_H as u32).expect("pixmap");
    // Composited over the wallpaper charcoal: the menu is translucent, so its
    // contrast cannot be judged against transparency.
    pm.fill(tiny_skia::Color::from_rgba8(30, 31, 41, 255));
    render::draw_menu(&mut pm, &mut text, &hits, query, 0, 0, None);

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
    let (clock, date) = sys::clock();

    let wins = vec![
        WinEntry { title: "foot".into(), id: "1".into(), focused: true },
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
    render::draw(&mut pm, &mut text, &layout, &stats, &clock, &date, &wins, None, &available);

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
        changed
    }

    /// Per-launcher availability, for the renderer's dimming.
    fn availability(&self) -> Vec<bool> {
        self.resolved.iter().map(|r| r.is_some()).collect()
    }

    /// Open or close the application menu.
    fn toggle_menu(&mut self, qh: &QueueHandle<Self>) {
        if self.menu.take().is_some() {
            // Dropping the LayerSurface destroys it; nothing else to undo.
            self.menu_ready = false;
            self.query.clear();
            self.sel = 0;
            self.scroll = 0;
            self.menu_cursor = None;
            return;
        }

        // Rescan on open: something may have been installed since startup.
        self.apps = apps::scan();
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
        menu.set_anchor(Anchor::BOTTOM | Anchor::LEFT);
        // Sits just above the bar, aligned to its left edge.
        menu.set_margin(0, 0, (render::H as i32) + MARGIN * 2, MARGIN);
        menu.set_size(render::MENU_W as u32, render::MENU_H as u32);
        // Exclusive so typing goes to the search field rather than a window.
        menu.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        // Not an exclusive zone: a menu overlays, it does not reserve space.
        menu.set_exclusive_zone(0);
        menu.commit();
        self.menu = Some(menu);
    }

    fn launch_selected(&mut self, qh: &QueueHandle<Self>) {
        let hits = apps::filter(&self.apps, &self.query);
        let Some(app) = hits.get(self.sel).copied().cloned() else { return };

        let mut cmd = if app.terminal {
            // Terminal apps need an emulator to live in.
            let mut c = Command::new("foot");
            c.arg("-e");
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
        let rows = render::menu_rows();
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
        let (w, h) = (render::MENU_W as u32, render::MENU_H as u32);
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };

        let hits = apps::filter(&self.apps, &self.query);
        let hover = self
            .menu_cursor
            .and_then(|(x, y)| render::menu_hit(x, y))
            .filter(|row| self.scroll + row < hits.len());

        let mut pm = Pixmap::new(w, h).expect("pixmap");
        render::draw_menu(&mut pm, &mut self.text, &hits, &self.query, self.sel, self.scroll, hover);

        for (dst, src) in canvas.chunks_exact_mut(4).zip(pm.data().chunks_exact(4)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = src[3];
        }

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
        let (clock, date) = sys::clock();

        // The protocol lists toplevels but says nothing about focus, so the
        // compositor reports it separately over the control socket.
        let wins: Vec<WinEntry> = self
            .toplevels
            .toplevels()
            .iter()
            .filter_map(|t| self.toplevels.info(t))
            .map(|i| WinEntry {
                title: if i.title.is_empty() { i.app_id.clone() } else { i.title.clone() },
                focused: !self.focused.is_empty() && i.identifier == self.focused,
                id: i.identifier.clone(),
            })
            .filter(|w| !w.title.is_empty())
            .collect();

        self.win_ids = wins.iter().map(|w| w.id.clone()).collect();
        let layout = Layout::compute(&self.text, &self.stats, &clock, &date, &wins);
        self.hover = self.cursor.and_then(|(x, y)| layout.hit(x, y));

        let want_w = layout.width.ceil() as u32;
        if want_w != self.width {
            // Content changed width (the CPU chip grew a digit); ask for the
            // new size and let the configure that follows drive the redraw.
            self.width = want_w;
            self.layer.set_size(want_w, self.height);
            self.layer.commit();
        }

        let titles: Vec<&str> = wins.iter().map(|w| w.title.as_str()).collect();
        let sig = format!(
            "{clock}|{date}|{}|{:?}|{:?}|{}",
            self.stats.cpu_label(),
            self.hover,
            titles,
            self.focused
        );
        if sig == self.sig {
            // Nothing visible changed — keep the callback chain alive without
            // repainting, so the clock still ticks next second.
            let s = self.layer.wl_surface();
            s.frame(qh, FrameCallbackData(s.clone()));
            self.layer.commit();
            return;
        }
        self.sig = sig;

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
            self.hover,
            &available,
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
        for e in events {
            // The menu is a separate surface with its own coordinate space.
            if self.menu.as_ref().is_some_and(|m| &e.surface == m.wl_surface()) {
                match e.kind {
                    PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                        self.menu_cursor = Some(e.position);
                    }
                    PointerEventKind::Leave { .. } => self.menu_cursor = None,
                    PointerEventKind::Release { button, .. } if button == 0x110 => {
                        self.menu_cursor = Some(e.position);
                        menu_click = render::menu_hit(e.position.0, e.position.1);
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
        if let Some(row) = menu_click {
            self.sel = self.scroll + row;
            self.launch_selected(qh);
            self.draw(qh);
            return;
        }

        // Hover changed the frame's contents, so repaint.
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
    fn new_output(&mut self, _c: &Connection, _qh: &QueueHandle<Self>, _o: wl_output::WlOutput) {}
    fn update_output(&mut self, _c: &Connection, _qh: &QueueHandle<Self>, _o: wl_output::WlOutput) {}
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
