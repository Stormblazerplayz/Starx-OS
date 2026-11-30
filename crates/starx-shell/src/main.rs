//! starx-shell — the Starx bar.
//!
//! A Wayland client that anchors itself to the bottom of the screen with
//! wlr-layer-shell and reserves space so maximised windows stop above it.
//!
//! It draws with tiny-skia (real antialiased vector paths and gradients) and
//! fontdue (real glyph rasterisation), both pure Rust. That matters practically:
//! the shell installs with cargo alone, needs no system graphics or text stack,
//! and restyling it does not mean recompiling the compositor.

use std::cell::Cell;
use std::collections::HashMap;
use std::os::unix::net::UnixDatagram;
use std::process::Command;
use std::time::Instant;

use starx_motion::{feel, Chase};

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    delegate_dispatch2, delegate_registry,
    foreign_toplevel_list::{ForeignToplevelList, ForeignToplevelListHandler},
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    session_lock::{
        SessionLock, SessionLockHandler, SessionLockState, SessionLockSurface,
        SessionLockSurfaceConfigure,
    },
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

mod act;
mod apps;
mod assistant;
mod calendar;
mod centre;
mod dissolve;
mod island;
mod glass;
mod handover;
mod icons;
mod keeper;
mod lock;
mod menu;
mod notify;
mod render;
mod settings;
mod store;
mod switcher;
mod sys;
mod text;
mod toast;

use apps::App;

/// One window chip on the bar, with the springs that grow it in, shrink it away
/// and fade it between its two looks. A slot outlives its window by exactly as
/// long as the chip takes to leave.
struct ChipSlot {
    entry: WinEntry,
    pres: Chase,
    foc: Chase,
    leaving: bool,
}

/// One pass over everything the start menu lists.
struct Scanned {
    apps: Vec<App>,
    places: Vec<(String, String)>,
    recents: Vec<sys::Recent>,
}
use render::{Layout, Target, WinEntry, LAUNCHERS};
use sys::Stats;
use text::Text;

/// Distance from the screen edge — the bar floats rather than sitting flush.
const MARGIN: i32 = 14;

/// Connect to the compositor's control socket, if it is there.
///
/// The Wayland socket name doubles as the key, so a shell always talks to the
/// compositor that started it even with several Starx instances running.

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

/// Whether the punch-hole island (the camera-lens dot in the top-left corner)
/// is shown. Off by default since 2026-10-06 (Storm: "remove the camera"):
/// STARX_ISLAND=1 brings it back, and the code behind it is untouched so that
/// is the whole of the change. See `ensure_island`.
fn island_wanted() -> bool {
    static WANTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WANTED.get_or_init(|| match std::env::var("STARX_ISLAND").as_deref() {
        Ok("0") | Ok("off") | Ok("no") | Err(_) => false,
        Ok(_) => true,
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

/// Indices into `Shell::anim_at`: one repaint clock per animating surface, so
/// the bar and a panel moving at the same time do not take turns.
const PACE_BAR: usize = 0;
const PACE_MENU: usize = 1;
const PACE_SWITCHER: usize = 2;
const PACE_TOASTS: usize = 3;
const PACE_PANELS: usize = 4;

/// Indices into `Shell::fades` and `Shell::soft`.
const PANEL_SETTINGS: usize = 0;
const PANEL_ASSISTANT: usize = 1;
const PANEL_CENTRE: usize = 2;
const PANEL_CAL: usize = 3;

/// How long a launcher hops while its program starts, in animation seconds.
const HOP_SECS: f32 = 1.65;

/// How high a launcher has hopped, in pixels, `secs` after it was started:
/// three hops, each a little lower than the last, then still.
fn hop_height(secs: f32) -> f32 {
    const CYCLE: f32 = 0.55;
    if secs <= 0.0 || secs >= HOP_SECS {
        return 0.0;
    }
    let k = (secs / CYCLE).floor();
    let p = (secs / CYCLE).fract();
    let height = 10.0 * (1.0 - k * 0.3);
    height * 4.0 * p * (1.0 - p)
}

/// Copy a rendered pixmap into a wl_shm buffer.
///
/// tiny-skia is premultiplied RGBA; `wl_shm` Argb8888 is premultiplied BGRA in
/// memory on a little-endian machine. Same alpha convention, red and blue the
/// other way round.
///
/// A function because it was written out four times and two of them forgot the
/// swap and used `copy_from_slice`. The symptom is not a crash or a blank
/// surface: everything draws, and the colours come out as their own opposites.
/// #3b82f6, the default accent blue, arrives as #f6823b -- a perfectly
/// plausible orange, on a panel nobody had photographed. The lock screen was
/// drawn in it, and the assistant panel had been for as long as it has existed.
fn blit(canvas: &mut [u8], pm: &Pixmap) {
    for (dst, src) in canvas.chunks_exact_mut(4).zip(pm.data().chunks_exact(4)) {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = src[3];
    }
}

/// Put a finished picture on a layer surface: a buffer of its size, the pixels,
/// damage, commit.
fn present_pixmap(pool: &mut SlotPool, layer: &LayerSurface, pm: &Pixmap) {
    let (w, h) = (pm.width(), pm.height());
    let Ok((buffer, canvas)) =
        pool.create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)
    else {
        return;
    };
    blit(canvas, pm);
    let surface = layer.wl_surface();
    surface.damage_buffer(0, 0, w as i32, h as i32);
    if buffer.attach_to(surface).is_ok() {
        layer.commit();
    }
}

/// Show the next step of a panel's fade, if it has one running. The panel is
/// not painted again: the two pictures it is fading between already exist.
fn present_fade(
    pool: &mut SlotPool,
    layer: Option<&LayerSurface>,
    ready: bool,
    fade: &mut dissolve::Dissolve,
    now: Instant,
) {
    let Some(layer) = layer else { return };
    if !ready || !fade.animating(now) {
        return;
    }
    if let Some(frame) = fade.frame(now) {
        present_pixmap(pool, layer, frame);
    }
}

fn connect_ctl(announce: bool) -> Option<UnixDatagram> {
    let display = std::env::var("WAYLAND_DISPLAY").ok()?;
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    let base = std::path::Path::new(&dir);

    // Bind our own address as well as connecting: the compositor replies to it
    // with focus changes, so one socket carries both directions.
    //
    // Under a keeper (see keeper.rs) the address is this process's own, so a
    // second shell can be listening beside the first while it takes over --
    // binding the shared name would take the first one's address away.
    let mine = if handover::under_keeper() {
        base.join(format!("{display}-shell.{}", std::process::id()))
    } else {
        base.join(format!("{display}-shell"))
    };
    let _ = std::fs::remove_file(&mine);
    let sock = UnixDatagram::bind(&mine).ok()?;
    sock.set_nonblocking(true).ok()?;
    sock.connect(base.join(format!("{display}-ctl"))).ok()?;
    // Announce ourselves so the compositor learns where to send. A shell that
    // is only taking over does this later, when it is told it is the shell.
    if announce {
        let _ = sock.send(b"hello -");
    }
    Some(sock)
}

/// The notification list the last shell kept, if it kept one. See handover.rs.
fn load_history() -> Vec<notify::Toast> {
    let Some(path) = handover::history_path() else { return Vec::new() };
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let mut list: Vec<notify::Toast> = handover::parse_history(&text)
        .into_iter()
        .map(|s| notify::Toast {
            summary: s.summary,
            body: s.body,
            app: s.app,
            id: s.id,
            // Long past: these are on the list, not on screen.
            expires: Instant::now(),
            at: std::time::UNIX_EPOCH + std::time::Duration::from_secs(s.at),
        })
        .collect();
    if list.len() > centre::KEEP {
        let drop = list.len() - centre::KEEP;
        list.drain(..drop);
    }
    list
}

/// Ask the compositor one question over a socket of its own and return what it
/// answers.
///
/// A socket of its own, and not the shell's: that one is connected to the
/// compositor's, and a connected datagram socket only receives from the address
/// it is connected to -- while the answer to anyone who has not said `hello`
/// comes from a different one.
fn ask_compositor(verb: &str) -> Option<String> {
    let display = std::env::var("WAYLAND_DISPLAY").ok()?;
    let dir = std::env::var("XDG_RUNTIME_DIR").ok()?;
    let base = std::path::Path::new(&dir);
    let mine = base.join(format!("{display}-shell.{}.q", std::process::id()));
    let _ = std::fs::remove_file(&mine);
    let sock = UnixDatagram::bind(&mine).ok()?;
    let answer = (|| {
        sock.set_read_timeout(Some(std::time::Duration::from_millis(300))).ok()?;
        sock.send_to(verb.as_bytes(), base.join(format!("{display}-ctl"))).ok()?;
        let mut buf = vec![0u8; 65536];
        let n = sock.recv(&mut buf).ok()?;
        Some(String::from_utf8_lossy(&buf[..n]).into_owned())
    })();
    let _ = std::fs::remove_file(&mine);
    answer
}

/// What a `list` answer says about focus and about the windows that are on
/// another workspace: `window <id> <x> <y> <w> <h> <state> <app> <title>`, where
/// the state is `focused`, `normal`, `minimized` or `workspace-N`.
fn parse_list(reply: &str) -> (String, std::collections::HashSet<String>) {
    let mut focused = String::new();
    let mut elsewhere = std::collections::HashSet::new();
    for line in reply.lines() {
        let mut f = line.split_whitespace();
        if f.next() != Some("window") {
            continue;
        }
        let Some(id) = f.next() else { continue };
        let Some(state) = f.nth(4) else { continue };
        if state == "focused" {
            focused = id.to_string();
        } else if state.starts_with("workspace-") {
            elsewhere.insert(id.to_string());
        }
    }
    (focused, elsewhere)
}

/// The running mode of the first output from a `display` answer:
/// `output <name> mode 1280x800@60.000 at 0,0 size 1280x800`.
fn parse_display(reply: &str) -> Option<(i32, i32)> {
    let line = reply.lines().find(|l| l.starts_with("output "))?;
    let mode = line.split_whitespace().skip_while(|w| *w != "mode").nth(1)?;
    let (w, h) = mode.split('@').next()?.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// The desktop's name from a `workspace <n> <mask> [<name>]` line.
fn parse_workspace(reply: &str) -> Option<String> {
    let rest = reply.lines().find_map(|l| l.strip_prefix("workspace "))?;
    rest.split_whitespace().nth(2).map(str::to_string)
}

/// Keep the list where the next shell can read it.
fn save_history(history: &[notify::Toast]) {
    let Some(path) = handover::history_path() else { return };
    let saved: Vec<handover::Saved> = history
        .iter()
        .map(|t| handover::Saved {
            id: t.id,
            at: t.at.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
            app: t.app.clone(),
            summary: t.summary.clone(),
            body: t.body.clone(),
        })
        .collect();
    handover::write_atomic(&path, &handover::history_text(&saved));
}

/// The assistant's conversation, as the last shell left it.
fn load_chat() -> Vec<assistant::Turn> {
    let Some(path) = handover::chat_path() else { return Vec::new() };
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    handover::parse_chat(&text).into_iter().map(|(mine, text)| assistant::Turn { mine, text }).collect()
}

fn save_chat(turns: &[assistant::Turn]) {
    let Some(path) = handover::chat_path() else { return };
    let v: Vec<(bool, String)> = turns.iter().map(|t| (t.mine, t.text.clone())).collect();
    handover::write_atomic(&path, &handover::chat_text(&v));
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
    /// The lock-screen half of the shell. See `lock.rs`.
    ///
    /// `lock` is `Some` from the moment the compositor grants the lock until
    /// the password is accepted. The protocol says the session stays locked if
    /// this client dies, so dropping these without unlocking leaves the screen
    /// locked -- which is the safe direction and is why nothing here tidies
    /// them up on error.
    session_lock_state: SessionLockState,
    lock: Option<SessionLock>,
    /// Every lock surface, one per output.
    ///
    /// All of them, not just the one drawn on: `SessionLockSurface` destroys
    /// its protocol object when the last handle drops, so keeping only the
    /// first would tear down the second screen's cover the instant it was
    /// created -- leaving an output with the desktop on it while the session
    /// is locked, which is the one thing this must not do.
    lock_surfaces: Vec<SessionLockSurface>,
    lock_size: (u32, u32),
    lock_geom: lock::Geom,
    lock_ui: lock::State,
    /// What the lock screen was last drawn from. It is drawn again only when
    /// this changes or something on it is moving: a still lock screen that
    /// repainted a whole display sixty times a second was most of what a locked
    /// machine spent its CPU on.
    lock_sig: String,
    /// The lock screen's ground, drawn once, and the size and accent it was
    /// drawn for. Freed on unlock: four megabytes is not something to keep for
    /// a screen that is not up.
    lock_bg: Option<(Pixmap, (u32, u32, u32))>,
    /// Whether a frame of the lock screen has been put on the surface yet.
    lock_drawn: bool,
    /// Whose password is being asked for, read once at startup.
    lock_user: String,
    /// Identifier of the focused window, as reported by the compositor.
    focused: String,
    /// Which workspace is on screen, as reported by the compositor.
    /// Windows that are open but on one of the other workspaces.
    elsewhere: std::collections::HashSet<String>,
    /// Starx Lite names its desktops, one per bot (STARX_DESKTOPS, from the
    /// kernel command line), and the bar shows whose desktop is on screen.
    /// The name comes with the compositor's `workspace` report; this is the
    /// one it last sent, or the first desktop's before it has said anything.
    /// None when the desktops are not named, which is every non-Lite session.
    desk_name: Option<String>,
    /// Identifiers of the windows as last drawn, in chip order. Recorded rather
    /// than re-derived so a click always addresses the chip that was actually
    /// rendered — deriving it twice invites the two filters to drift.
    win_ids: Vec<String>,
    /// Open apps shown by a glowing launcher: (launcher index, window to raise when the icon is clicked).
    lit_ids: Vec<(usize, String)>,
    layer: LayerSurface,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,

    /// The application menu, present only while open. Destroying the surface
    /// is how it closes — a hidden layer surface would still reserve input.
    menu: Option<LayerSurface>,
    menu_ready: bool,
    apps: Vec<App>,
    /// A rescan running on another thread, if one is.
    ///
    /// Opening the menu used to walk every .desktop directory and stat every
    /// file in five more, on the thread that draws -- so the menu appeared only
    /// once all of that had finished, and the whole shell was frozen until it
    /// did. Now the menu opens with what it already knows and takes the new
    /// answer whenever it arrives.
    scan_rx: Option<std::sync::mpsc::Receiver<Scanned>>,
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
    /// The menu's drawing state: its cached glass and every spring in flight.
    /// Made when the menu opens and dropped when it closes, so a closed menu
    /// holds none of it.
    menu_view: menu::View,
    /// Showing every installed app rather than the home page.
    menu_all: bool,
    /// The keyboard has been used since the menu opened, which is what makes
    /// the selection show on the home grid.
    menu_kbd: bool,
    /// The button is down on this target.
    menu_press: Option<menu::Hit>,
    /// The pinned tiles, worked out when the menu opens and when a rescan
    /// lands -- not on every pointer motion, which resolving them once was.
    menu_pins: Vec<menu::Pin>,
    /// Bumped whenever the blurred backdrop is rebuilt, so a panel that cached
    /// its glass knows to draw it again.
    glass_gen: u32,

    /// The settings panel, present only while open — same reasoning as the
    /// menu above: a hidden layer surface still takes input.
    settings: Option<LayerSurface>,
    /// The assistant panel, and everything said in it.
    ///
    /// The conversation outlives the panel on purpose: closing it and opening
    /// it again should not throw away what was being discussed.
    assistant: Option<LayerSurface>,
    assistant_state: assistant::Assistant,
    assistant_ready: bool,
    /// The Alt+Tab card: its surface, whether it has been configured, and what
    /// the compositor last said should be on it.
    ///
    /// No closing animation, unlike every other panel here. This one is up for
    /// as long as a key is held — often under a second — and fading it out
    /// would mean the card was still on screen after the window it named had
    /// been raised.
    switcher: Option<LayerSurface>,
    switcher_ready: bool,
    switcher_state: switcher::State,
    /// The card's springs and its kept glass; see `switcher::View`.
    switcher_view: switcher::View,
    /// The notification centre: its surface, whether it is configured, and
    /// where the pointer is on it.
    centre: Option<LayerSurface>,
    centre_ready: bool,
    centre_cursor: Option<(f64, f64)>,
    /// The calendar behind the clock: its surface, whether it is configured,
    /// where the pointer is in it, and which month is being looked at.
    ///
    /// The month is kept here rather than worked out at paint time because it
    /// is the one thing about this panel a person changes: paging to December
    /// and having it snap back on the next repaint would make the arrows look
    /// broken.
    cal: Option<LayerSurface>,
    cal_ready: bool,
    cal_cursor: Option<(f64, f64)>,
    cal_hover: Option<calendar::Hit>,
    cal_view: calendar::View,
    centre_hover: Option<centre::Hit>,
    /// Punch-hole camera / Dynamic Island (top-left layer surface).
    island: Option<LayerSurface>,
    island_ready: bool,
    /// Desired expanded state.
    island_open: bool,
    /// When `island_open` last changed — drives the expand/collapse ease.
    island_since: Instant,
    /// Click-pinned open: hover-leave will not auto-collapse.
    island_pinned: bool,
    /// Pointer left; collapse after grace if unpinned.
    island_leave_at: Option<Instant>,
    island_cursor: Option<(f64, f64)>,
    island_hover: Option<island::Hit>,
    pending_island: bool,
    /// The compositor's overview is up.
    ///
    /// Nothing here draws it -- the previews are the windows themselves, which
    /// only the compositor can draw. This is only so the shell knows not to put
    /// a notification card on top of it.
    over: bool,
    /// Every notification this session has received, newest last.
    ///
    /// Capped at `centre::KEEP`. Kept even while Do Not Disturb is on -- that
    /// switch suppresses the cards, not the notifications, which is the whole
    /// of what makes it safe to leave on.
    history: Vec<notify::Toast>,
    /// A shell that is taking over from another draws its first moments as a
    /// bar that has been there all along: chips and glows start where they
    /// would have got to, instead of growing in from nothing under the old bar
    /// that is still showing the finished picture. Until this time.
    settle_until: Option<Instant>,
    /// How many turns of the assistant's conversation are in the file the next
    /// shell would read; written again when that changes.
    chat_saved: usize,
    assistant_cursor: Option<(f64, f64)>,
    /// The time the menu was last painted with. The menu shows a clock, so a
    /// menu left open goes stale unless something notices the minute changed.
    menu_clock: String,
    /// A width already asked for and not yet configured, so the request is not
    /// repeated on every frame while the answer is in flight.
    requested_w: u32,
    assistant_hover: Option<assistant::Hit>,
    settings_ready: bool,
    page: settings::Page,
    theme: settings::Theme,
    /// Read when the panel opens, not continuously. Uptime is the only field
    /// that drifts, and a panel that repaints once a second to age a number is
    /// a worse trade than one that is right when you open it.
    sysinfo: sys::SystemInfo,
    settings_cursor: Option<(f64, f64)>,
    settings_hover: Option<settings::Hit>,
    /// Set from the control socket and acted on in draw(): poll_focus has no
    /// QueueHandle, and creating a surface needs one.
    pending_settings: bool,
    pending_assistant: bool,
    /// The last switcher message read, waiting for a pass that can put a
    /// surface on screen. `poll_focus` has no queue handle and cannot.
    pending_switcher: Option<switcher::State>,
    /// Super+N, or the `centre` verb, waiting for a pass that can put a
    /// surface on screen.
    pending_centre: bool,
    /// A lock has been asked for and not yet requested of the compositor.
    /// Deferred because asking needs the queue handle, which the control-socket
    /// pump does not have.
    pending_lock: bool,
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
    /// How lit each thing on the bar is: a spring apiece, easing toward one
    /// under the pointer and back to zero off it, so a pointer sweeping along a
    /// row of tiles lights each in turn and lets each go.
    bar_hov: HashMap<Target, Chase>,
    /// And how far each is pressed in.
    bar_prs: HashMap<Target, Chase>,
    /// The button is down on this.
    bar_press: Option<Target>,
    /// The window chips as drawn: one slot per window, with the chips that are
    /// still on their way out.
    chips: Vec<ChipSlot>,
    /// How strongly each launcher's glow burns, eased.
    glow: Vec<Chase>,
    /// When each launcher was last started, for its hop while the program loads.
    launched: Vec<Cell<Option<Instant>>>,
    /// How open the start menu is, for the button that opened it.
    menu_open: Chase,
    /// What the compositor was last told about where the chips are, and when,
    /// and what is waiting to be told. See `send_chips`.
    chips_sent: String,
    chips_sent_at: Instant,
    chips_pending: Option<String>,
    /// The layout the bar was last drawn from, kept so that a motion can be
    /// answered without building a new one.
    ///
    /// `Layout::compute` measures every label with fontdue; `Layout::hit` is
    /// a handful of rect compares. Keeping the old layout is what lets the
    /// bar tell "the pointer moved onto a different chip" from "the pointer
    /// moved four pixels inside the same one" without paying for a layout to
    /// find out -- and only the first of those changes anything drawn.
    last_layout: Option<Layout>,
    /// The wallpaper behind the shell, blurred, for the glass panels to
    /// stand on. Rebuilt only when the wallpaper or the screen changes --
    /// it is the same picture every frame otherwise, and it is the one
    /// thing the shell draws that costs real arithmetic.
    glass: Option<glass::Glass>,
    /// Content signature — redraw only when what is displayed actually changes.
    sig: String,
    last_stats: Instant,
    /// When each animating surface was last repainted, for `paced`.
    anim_at: [Instant; 5],
    /// When glibc was last asked to hand memory back. See trim_heap.
    last_trim: Instant,

    /// The org.freedesktop.Notifications service, when a session bus exists
    /// and no other daemon already owns the name.
    notify: Option<notify::Notifications>,
    /// Notifications currently on screen, oldest first. Collected from the
    /// service each frame and dropped as each one's time runs out.
    toasts: Vec<notify::Toast>,
    /// The card stack, present only while there is something to show — the
    /// same reason the menu and the panel come and go: an empty surface would
    /// still sit over the desktop taking clicks.
    toast_layer: Option<LayerSurface>,
    toast_ready: bool,
    /// Size last asked of the compositor, so a stack that has not changed
    /// shape does not re-request the size it already has.
    toast_size: (u32, u32),
    /// Which notifications the stack was last painted with. Toasts live on
    /// their own surface, so the bar's signature cannot speak for them.
    toast_sig: Vec<u32>,
    /// The cards as drawn, each with its own spring; see `toast::View`.
    toast_view: toast::View,
    /// The four panels that are painted in one pass, each with the picture it is
    /// fading from and to (see `dissolve`), indexed by `PANEL_*`.
    fades: [dissolve::Dissolve; 4],
    /// Set by whatever is about to repaint a panel for a reason that should
    /// fade -- the pointer moved, something was clicked -- and taken by the paint.
    soft: [bool; 4],
    /// The centre's layout as last drawn, so a pointer move can be hit-tested
    /// without measuring every notification again.
    centre_geom: Option<centre::Geom>,
    /// What the pointer was over in the last picture of the centre and of the
    /// calendar. Not `centre_hover`/`cal_hover`: a pointer that leaves clears
    /// those at once, which would hide the very change that needs a repaint.
    centre_drawn: Option<centre::Hit>,
    cal_drawn: Option<calendar::Hit>,
    /// The mode the display is actually running, in mHz, when it reports one.
    /// Kept beside `screen` because the settings panel shows them together.
    refresh: Option<i32>,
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
            Some("sound") => settings::Page::Sound,
            Some("network") => settings::Page::Network,
            Some("keyboard") => settings::Page::Keyboard,
            Some("datetime") => settings::Page::DateTime,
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
    // --notify-test: serve org.freedesktop.Notifications and print what
    // arrives, without a compositor. The service is the one part of the shell
    // a client can reach on its own, so it is also the one part that can be
    // checked without a screen — `notify-send hello` and this should agree.
    // --snapshot-switcher <path>: the Alt+Tab card, with stand-in windows.
    // The card is up for as long as a key is held, which is not long enough to
    // photograph by hand and not something a screenshot verb can catch.
    if let Some(i) = args.iter().position(|a| a == "--snapshot-switcher") {
        let path = args.get(i + 1).cloned().unwrap_or_else(|| "switcher.png".into());
        snapshot_switcher(&path);
        return;
    }
    // --snapshot-lock <path>: the lock screen's motion, as a contact sheet of
    // the field at chosen moments -- dots arriving, a refusal shaking it,
    // "checking". A machine whose account has no password cannot be locked, so
    // there is nothing to wait for and nothing a screenshot verb could catch.
    if let Some(i) = args.iter().position(|a| a == "--snapshot-lock") {
        let path = args.get(i + 1).cloned().unwrap_or_else(|| "lock.png".into());
        snapshot_lock(&path);
        return;
    }
    // --snapshot-centre <path>: the notification centre, with made-up history.
    if let Some(i) = args.iter().position(|a| a == "--snapshot-centre") {
        let path = args.get(i + 1).cloned().unwrap_or_else(|| "centre.png".into());
        snapshot_centre(&path);
        return;
    }
    // --snapshot-calendar <path>: the month behind the clock, on the
    // wallpaper it stands on.
    if let Some(i) = args.iter().position(|a| a == "--snapshot-calendar") {
        let path = args.get(i + 1).cloned().unwrap_or_else(|| "calendar.png".into());
        snapshot_calendar(&path);
        return;
    }
    // --snapshot-net <path>: every state of the network chip on one strip.
    // A machine has one connection, so six of the seven cannot be seen on it.
    if let Some(i) = args.iter().position(|a| a == "--snapshot-net") {
        let path = args.get(i + 1).cloned().unwrap_or_else(|| "net.png".into());
        let Some(mut text) = Text::new() else {
            eprintln!("[shell] no usable font");
            std::process::exit(1);
        };
        let mut pm = Pixmap::new(426, 66).expect("pixmap");
        render::snapshot_net(&mut pm, &mut text);
        match pm.save_png(&path) {
            Ok(()) => println!("[shell] wrote {path} (426x66)"),
            Err(e) => {
                eprintln!("[shell] could not write {path}: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if args.iter().any(|a| a == "--notify-test") {
        notify_test();
        return;
    }
    // --snapshot-toasts <path>: the notification stack, with made-up
    // notifications. Wrapping and truncation are the parts of this that go
    // wrong, and neither is worth waiting for a real client to demonstrate.
    if let Some(i) = args.iter().position(|a| a == "--snapshot-toasts") {
        let path = args.get(i + 1).cloned().unwrap_or_else(|| "toasts.png".into());
        snapshot_toasts(&path);
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--snapshot") {
        let path = args.get(i + 1).cloned().unwrap_or_else(|| "bar.png".into());
        snapshot(&path);
        return;
    }

    // Started by the compositor with no flags, this process is the keeper: it
    // holds the strip the bar reserves, starts the shell that draws (this same
    // program with --worker, below) and swaps in a new version of it without a
    // gap when the updater asks. See keeper.rs. STARX_SHELL_KEEPER=0 runs the
    // shell directly, as it used to be, for debugging.
    if keeper::wanted(&args) {
        std::process::exit(keeper::run(&args));
    }
    // A worker joins its keeper first of all, so the keeper's wait for the bar
    // is a wait for a shell that exists. Without a keeper this does nothing.
    handover::start();
    let taking_over = handover::is_takeover();
    // A shell that is taking over draws a first picture that is already right,
    // under an old bar that is still showing its finished one: it needs the
    // screen's size before it makes its surface (so the surface starts at full
    // width, with nothing to resize), and a namespace the compositor has no
    // entrance animation for -- `starx-bar` rises into place and fades in, once,
    // which is right for a session starting and wrong for a second copy of the
    // bar appearing over the first.
    let first_screen = if taking_over { ask_compositor("display").and_then(|r| parse_display(&r)) } else { None };
    let first_w = first_screen.map(|(w, _)| w.max(1) as u32).unwrap_or(600);
    let bar_namespace = if taking_over { "starx-bar-next" } else { "starx-bar" };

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
        layer_shell.create_layer_surface(&qh, surface, Layer::Top, Some(bar_namespace), None);

    // Anchored to the bottom only, so the compositor centres us horizontally.
    layer.set_anchor(Anchor::BOTTOM);
    layer.set_margin(0, 0, MARGIN, 0);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer.set_size(first_w, render::H as u32);
    // Reserve the strip we occupy, so maximised windows stop above the bar --
    // or, under a keeper, leave that to the keeper, which holds the same strip
    // on a surface of its own. A bar that claimed it too would, while a second
    // bar is taking over, double the claim and move every maximised window.
    // -1 asks to be placed on the whole output whatever else has claimed, which
    // puts the bar exactly where it was.
    if handover::zone_by_keeper() {
        layer.set_exclusive_zone(-1);
    } else {
        layer.set_exclusive_zone(render::H as i32 + MARGIN);
    }
    handover::zone(render::H as i32 + MARGIN, MARGIN);
    layer.commit();

    let pool = SlotPool::new(first_w as usize * render::H as usize * 4, &shm).expect("shm pool");

    // The notifications the last shell had on its list, and the numbers to count
    // on from: a new one must not take the number of one already in the list,
    // or dismissing it would dismiss the other.
    let restored = load_history();
    let first_id = restored.iter().map(|t| t.id).filter(|id| *id < u32::MAX / 2).max().unwrap_or(0);
    notify::seed_local(restored.iter().map(|t| t.id).filter(|id| *id >= u32::MAX / 2).min());
    let chat = load_chat();
    let chat_n = chat.len();

    let mut shell = Shell {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        shm,
        pool,
        compositor,
        layer_shell,
        toplevels: ForeignToplevelList::new(&globals, &qh),
        ctl: connect_ctl(!taking_over),
        session_lock_state: SessionLockState::new(&globals, &qh),
        lock: None,
        lock_surfaces: Vec::new(),
        lock_size: (0, 0),
        lock_geom: lock::Geom::for_screen(1280, 800),
        lock_ui: lock::State::default(),
        lock_sig: String::new(),
        lock_bg: None,
        lock_drawn: false,
        lock_user: std::env::var("USER").unwrap_or_else(|_| "starx".into()),
        focused: String::new(),
        elsewhere: std::collections::HashSet::new(),
        desk_name: std::env::var("STARX_DESKTOPS")
            .ok()
            .and_then(|v| v.split(',').map(str::trim).find(|n| !n.is_empty()).map(str::to_string)),
        win_ids: Vec::new(),
        lit_ids: Vec::new(),
        layer,
        pointer: None,
        keyboard: None,
        menu: None,
        menu_ready: false,
        apps: apps::scan(),
        scan_rx: None,
        query: String::new(),
        sel: 0,
        scroll: 0,
        menu_cursor: None,
        menu_hover: None,
        geom: menu::Geom::for_screen(1280, 800),
        places: Vec::new(),
        recents: Vec::new(),
        menu_view: menu::View::new(),
        menu_all: false,
        menu_kbd: false,
        menu_press: None,
        menu_pins: Vec::new(),
        glass_gen: 0,
        settings: None,
        settings_ready: false,
        page: settings::Page::About,
        assistant: None,
        assistant_state: {
            // What was said in the panel survives a change of shell: the
            // conversation is read back from the file the last one kept.
            let mut a = assistant::Assistant::default();
            a.turns = chat;
            a
        },
        chat_saved: chat_n,
        assistant_ready: false,
        switcher: None,
        switcher_ready: false,
        switcher_state: switcher::State::default(),
        switcher_view: switcher::View::new(),
        centre: None,
        centre_ready: false,
        centre_cursor: None,
        cal: None,
        cal_ready: false,
        cal_cursor: None,
        cal_hover: None,
        cal_view: {
            let (y, m, _) = calendar::today();
            calendar::View { year: y, month: m }
        },
        centre_hover: None,
        island: None,
        island_ready: false,
        island_open: false,
        island_since: Instant::now(),
        island_pinned: false,
        island_leave_at: None,
        island_cursor: None,
        island_hover: None,
        pending_island: false,
        over: false,
        history: restored,
        settle_until: taking_over.then(|| Instant::now() + std::time::Duration::from_millis(700)),
        assistant_cursor: None,
        menu_clock: String::new(),
        requested_w: 0,
        assistant_hover: None,
        theme: settings::Theme::load(),
        sysinfo: sys::SystemInfo::read(),
        settings_cursor: None,
        settings_hover: None,
        pending_settings: false,
        pending_assistant: false,
        pending_switcher: None,
        pending_centre: false,
        pending_lock: false,
        screen: first_screen,

        text,
        icon_cache: icons::Icons::default(),
        stats: Stats::new(),
        resolved: LAUNCHERS.iter().map(|l| sys::resolve(l.execs)).collect(),
        width: first_w,
        height: render::H as u32,
        configured: false,
        exit: false,
        cursor: None,
        hover: None,
        bar_hov: HashMap::new(),
        bar_prs: HashMap::new(),
        bar_press: None,
        chips: Vec::new(),
        glow: LAUNCHERS
            .iter()
            .map(|_| Chase::at_rest(Instant::now(), 0.0, feel::GLIDE, feel::EPS_UNIT))
            .collect(),
        launched: LAUNCHERS.iter().map(|_| Cell::new(None)).collect(),
        menu_open: Chase::at_rest(Instant::now(), 0.0, feel::SNAP, feel::EPS_UNIT),
        chips_sent: String::new(),
        chips_sent_at: Instant::now(),
        chips_pending: None,
        last_layout: None,
        glass: None,
        sig: String::new(),
        last_stats: Instant::now(),
        anim_at: [Instant::now(); 5],
        last_trim: Instant::now(),
        // A shell that is only taking over leaves the service to the one that
        // has it until it is told it is the shell; see `handover::on_take`.
        notify: notify::Notifications::start_with(!taking_over, first_id),
        toasts: Vec::new(),
        toast_layer: None,
        toast_ready: false,
        toast_size: (0, 0),
        toast_sig: Vec::new(),
        toast_view: toast::View::new(),
        fades: Default::default(),
        soft: [false; 4],
        centre_geom: None,
        centre_drawn: None,
        cal_drawn: None,
        refresh: None,
    };
    shell.stats.refresh();

    // The compositor starts on its default wallpaper and has nowhere to read a
    // preference from -- the config file belongs to the shell. So the choice is
    // sent once here, at every login, which is what makes the setting survive a
    // reboot at all. Sent even when it is the default: the compositor may have
    // been restarted under a shell that outlived it.
    //
    // Not by a shell that is only taking over: the compositor has had it from the
    // shell before, and saying it again is a change the person would not expect.
    if !taking_over {
        if let Some(c) = shell.ctl.as_ref() {
            let _ = c.send(format!("wallpaper {}", shell.theme.wallpaper_key()).as_bytes());
        }
    }

    // What a shell does when its keeper says it is now the shell: tell the
    // compositor where to send the control messages, and take the notification
    // service. Both are done from the link's own thread, so neither waits for a
    // frame. If the service is still held (an older shell that would not give
    // it up), it is asked for again until the old shell has gone.
    if handover::under_keeper() {
        let hello = shell.ctl.as_ref().and_then(|c| c.try_clone().ok());
        let claim = shell.notify.as_ref().map(|n| n.claimer());
        handover::on_take(move || {
            if let Some(h) = &hello {
                let _ = h.send(b"hello -");
            }
            if let Some(c) = claim.clone() {
                if !c.claim() {
                    let _ = std::thread::Builder::new().name("starx-claim".into()).spawn(move || {
                        for _ in 0..50 {
                            std::thread::sleep(std::time::Duration::from_millis(200));
                            if c.claim() {
                                return;
                            }
                        }
                    });
                }
            }
        });
    }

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
    if taking_over {
        // Before the first picture, so that it is the right one: ask the
        // compositor what it knows, then let the window list and the bar's
        // configure arrive. Twice, because the second round carries what the
        // first one asked for.
        shell.sync_from_compositor();
        let _ = queue.roundtrip(&mut shell);
        let _ = queue.roundtrip(&mut shell);
    }
    loop {
        if queue.blocking_dispatch(&mut shell).is_err() || shell.exit {
            break;
        }
    }
}

/// Serve notifications on the terminal, in place of the bar.
fn notify_test() {
    let Some(n) = notify::Notifications::start() else {
        eprintln!("[shell] notification service did not start");
        std::process::exit(1);
    };
    println!("[shell] serving; press ctrl-c to stop");
    let mut live: Vec<notify::Toast> = Vec::new();
    loop {
        // The same steps poll_toasts takes, at the same rate, so what this
        // prints is what the card stack would have shown.
        let arrived = n.drain();
        for t in &arrived {
            println!("  shown #{} [{}] {} — {}", t.id, t.app, t.summary, t.body);
        }
        live.extend(arrived);
        let closed = n.closed();
        live.retain(|t| !closed.contains(&t.id));
        let now = Instant::now();
        for t in live.iter().filter(|t| t.expires <= now) {
            println!("  gone  #{}", t.id);
        }
        live.retain(|t| t.expires > now);
        std::thread::sleep(std::time::Duration::from_millis(16));
    }
}

/// Render the lock screen's field at chosen moments, as a contact sheet.
///
/// Four columns. Row one: empty, then four dots typed with the newest popping
/// in (at 0, 60 and 200 ms). Row two: a refusal, 0 to 800 ms in (the field
/// shakes and its border flashes, then both die away). Row three: "checking"
/// at three moments, for the dots that say it is thinking.
fn snapshot_lock(path: &str) {
    use std::time::Duration;

    let Some(mut text) = Text::new() else {
        eprintln!("[shell] no usable font");
        std::process::exit(1);
    };
    let (sw, sh) = (1280_i32, 800_i32);
    let g = lock::Geom::for_screen(sw, sh);
    let accent = settings::Theme::load().accent;
    let mut ground = Pixmap::new(sw as u32, sh as u32).expect("pixmap");
    lock::paint_background(&mut ground, &g, accent);

    let mut shots: Vec<Pixmap> = Vec::new();
    let mut shoot = |state: &lock::State, now: Instant| {
        let mut pm = ground.clone();
        lock::draw(&mut pm, &mut text, &g, state, accent, "orbit", "3:45", "Tue 6 Oct", now);
        shots.push(pm);
    };

    let idle = lock::State::default();
    let now = Instant::now();
    shoot(&idle, now);
    let mut typed = lock::State::default();
    for c in "pass".chars() {
        typed.push(c);
    }
    let t = typed.typed_at.unwrap_or(now);
    for ms in [0, 60, 200] {
        shoot(&typed, t + Duration::from_millis(ms));
    }
    let mut refused = lock::State::default();
    for c in "wrong".chars() {
        refused.push(c);
    }
    let _ = refused.take();
    refused.answered(false);
    let t = refused.failed_at.unwrap_or(now);
    for ms in [0, 80, 160, 240, 400, 800] {
        shoot(&refused, t + Duration::from_millis(ms));
    }
    let mut checking = lock::State::default();
    for c in "pass".chars() {
        checking.push(c);
    }
    let _ = checking.take();
    for ms in [0, 250, 500] {
        shoot(&checking, now + Duration::from_millis(ms));
    }
    // The screen of an account with no password: a button, and how to open it.
    let mut open = lock::State::default();
    open.open = true;
    shoot(&open, now);
    open.checking = true;
    shoot(&open, now);

    // Crop each to the field and what is around it, and lay them out four wide.
    let (cx, cy) = ((g.field.x() - 90.0) as i32, (g.field.y() - 150.0) as i32);
    let (cw, ch) = ((g.field.width() + 180.0) as u32, (g.field.height() + 230.0) as u32);
    let cols = 4_u32;
    let rows = (shots.len() as u32).div_ceil(cols);
    let Some(mut sheet) = Pixmap::new(cols * cw, rows * ch) else { return };
    for (i, shot) in shots.iter().enumerate() {
        let Some(crop) = tiny_skia::IntRect::from_xywh(cx, cy, cw, ch).and_then(|r| shot.clone_rect(r)) else {
            continue;
        };
        let (col, row) = (i as u32 % cols, i as u32 / cols);
        sheet.draw_pixmap(
            (col * cw) as i32,
            (row * ch) as i32,
            crop.as_ref(),
            &tiny_skia::PixmapPaint::default(),
            tiny_skia::Transform::identity(),
            None,
        );
    }
    match sheet.save_png(path) {
        Ok(()) => println!("[shell] wrote {path} ({}x{}, {} frames)", sheet.width(), sheet.height(), shots.len()),
        Err(e) => {
            eprintln!("[shell] could not write {path}: {e}");
            std::process::exit(1);
        }
    }
}

/// Render the notification stack to a PNG.
fn snapshot_toasts(path: &str) {
    let Some(mut text) = Text::new() else {
        eprintln!("[shell] no usable font");
        std::process::exit(1);
    };
    let now = Instant::now();
    let sample = |app: &str, summary: &str, body: &str, id: u32| notify::Toast {
        summary: summary.to_string(),
        body: body.to_string(),
        app: app.to_string(),
        id,
        expires: now,
        at: std::time::SystemTime::now(),
    };
    let toasts = vec![
        sample("Files", "Copy finished", "", 1),
        sample(
            "starx-browser",
            "Download complete — ubuntu-24.04.1-live-server-amd64.iso",
            "Saved to /home/starx/Downloads. The file is 2.1 GB and was verified \
             against the published SHA-256 sum before this said so.",
            2,
        ),
        sample(
            "Updates",
            "7 packages can be upgraded",
            "https://changelogs.ubuntu.com/very/long/path/with/no/spaces/at/all/in/it/whatsoever",
            3,
        ),
    ];

    let stack = toast::layout(&text, &toasts);
    let mut pm = Pixmap::new(stack.w, stack.h).expect("pixmap");
    // Where toasts stack: the top right corner, inset by the usual margin.
    let at = (1280 - MARGIN - stack.w as i32, MARGIN);

    // Drawn onto its own transparent pixmap and composited over the wallpaper
    // below, because toast::draw clears what it is given. So the ground is
    // built first and the backdrop taken from it.
    let mut bg = Pixmap::new(stack.w, stack.h).expect("pixmap");
    let backing = snapshot_ground(&mut bg, snapshot_style(), (1280, 800), at);
    let backdrop = backing
        .as_ref()
        .map(|g| glass::Backdrop { glass: g, at: (at.0 as f32, at.1 as f32) });
    toast::draw(
        &mut pm,
        &mut text,
        &stack,
        settings::Theme::load().accent_color(),
        backdrop,
    );
    bg.draw_pixmap(
        0,
        0,
        pm.as_ref(),
        &tiny_skia::PixmapPaint::default(),
        tiny_skia::Transform::identity(),
        None,
    );

    match bg.save_png(path) {
        Ok(()) => println!("[shell] wrote {path} ({}x{})", stack.w, stack.h),
        Err(e) => eprintln!("[shell] could not write {path}: {e}"),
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
    // On the wallpaper, in the middle of the screen, which is where an
    // unanchored layer surface goes.
    let at = ((1280 - w as i32) / 2, (800 - h as i32) / 2);
    let backing = snapshot_ground(&mut pm, snapshot_style(), (1280, 800), at);
    let backdrop = backing
        .as_ref()
        .map(|g| glass::Backdrop { glass: g, at: (at.0 as f32, at.1 as f32) });

    let info = sys::SystemInfo::read();
    let theme = settings::Theme::load();
    settings::draw(
        &mut pm, &mut text, page, &info, &theme, "1280 x 800", None, backdrop,
    );

    match pm.save_png(path) {
        Ok(()) => println!("[shell] wrote {path} ({w}x{h})"),
        Err(e) => eprintln!("[shell] could not write {path}: {e}"),
    }
}

//// Render the start menu to PNGs, in every state worth looking at.
///
/// `path` is the home page; the other states are written beside it with a
/// suffix (`-hover`, `-kbd`, `-search`, `-all`, and `-enter-1..3` for frames
/// part-way through its tiles arriving) and `-sheet` has them all on one page.
/// Each is the menu where it really sits, on the wallpaper, so what is judged is
/// what is on the screen and not a panel floating on transparent.
fn snapshot_menu(path: &str) {
    let Some(mut text) = Text::new() else {
        eprintln!("[shell] no usable font");
        std::process::exit(1);
    };
    let apps = apps::scan();

    // The snapshot targets a 1280x800 display, which is what the ISO runs at.
    let g = menu::Geom::for_screen(1280, 800);
    // Where the menu sits: centred, and clear of the bar.
    let at = (
        (1280 - g.w as i32) / 2,
        800 - (render::H as i32 + MARGIN * 2) - g.h as i32,
    );
    let mut ground = Pixmap::new(1280, 800).expect("pixmap");
    let glass = snapshot_ground(&mut ground, snapshot_style(), (1280, 800), (0, 0));

    let theme = settings::Theme::load();
    let (clock, date) = sys::clock(theme.clock24);
    let pins = menu::pinned(&apps, g.pins());
    let places = sys::places();
    let mut recents = sys::recent_files(g.recents());
    if recents.is_empty() {
        // A machine with nothing in its home folder still has to show what the
        // section looks like with files in it.
        for (name, ago) in [
            ("Quarterly report.pdf", "2 hours ago"),
            ("notes.txt", "Yesterday"),
            ("holiday.jpg", "3 days ago"),
            ("budget.ods", "Last week"),
        ] {
            recents.push(sys::Recent { name: name.into(), path: String::new(), ago: ago.into() });
        }
        recents.truncate(g.recents());
    }
    let mut icons = icons::Icons::default();

    // (name, query, all, selection, keyboard used, hover, milliseconds in)
    type Scene = (&'static str, &'static str, bool, usize, bool, Option<menu::Hit>, u64);
    let scenes: [Scene; 8] = [
        ("", "", false, 0, false, None, 2500),
        ("-hover", "", false, 0, false, Some(menu::Hit::Pin(1)), 2500),
        ("-kbd", "", false, 7, true, None, 2500),
        ("-search", "e", false, 0, false, Some(menu::Hit::Row(2)), 2500),
        ("-all", "", true, 3, true, None, 2500),
        ("-enter-1", "", false, 0, false, None, 50),
        ("-enter-2", "", false, 0, false, None, 120),
        ("-enter-3", "", false, 0, false, None, 200),
    ];

    let stem = path.strip_suffix(".png").unwrap_or(path);
    let mut shots: Vec<(String, Pixmap)> = Vec::new();
    for (suffix, query, all, sel, kbd, hover, ms) in scenes {
        let hits = apps::filter(&apps, query);
        let mut view = menu::View::new();
        let t0 = Instant::now();
        let backdrop = glass
            .as_ref()
            .map(|gl| glass::Backdrop { glass: gl, at: (at.0 as f32, at.1 as f32) });
        let ctx = menu::Ctx {
            g: &g,
            user: &sys::user_name(),
            greeting: sys::greeting(),
            clock: &clock,
            date: &date,
            query,
            all,
            results: &hits,
            scroll: 0,
            sel,
            kbd,
            pins: &pins,
            places: &places,
            recents: &recents,
            accent: theme.accent_color(),
            hover,
            pressed: None,
            backdrop,
            glass_gen: 1,
        };
        // The frame that notices the state, then the one `ms` later: a spring
        // only shows what it has done once there has been time to do it.
        view.paint(&ctx, &mut text, &mut icons, t0);
        view.paint(&ctx, &mut text, &mut icons, t0 + std::time::Duration::from_millis(ms));

        let mut shot = ground.clone();
        shot.draw_pixmap(
            at.0,
            at.1,
            view.pixmap().as_ref(),
            &tiny_skia::PixmapPaint::default(),
            tiny_skia::Transform::identity(),
            None,
        );
        // Cropped to the menu with a margin, so the picture is the menu.
        let (m, cw, ch) = (24, g.w as i32 + 48, g.h as i32 + 48);
        let rect = tiny_skia::IntRect::from_xywh((at.0 - m).max(0), (at.1 - m).max(0), cw as u32, ch as u32);
        let cropped = rect.and_then(|r| shot.clone_rect(r)).unwrap_or(shot);
        let file = format!("{stem}{suffix}.png");
        match cropped.save_png(&file) {
            Ok(()) => println!("[shell] wrote {file}"),
            Err(e) => {
                eprintln!("[shell] could not write {file}: {e}");
                std::process::exit(1);
            }
        }
        shots.push((suffix.to_string(), cropped));
    }

    // Everything on one page, at half size.
    let (tw, th) = (shots[0].1.width() / 2, shots[0].1.height() / 2);
    let cols = 4u32;
    let rows = (shots.len() as u32).div_ceil(cols);
    if let Some(mut sheet) = Pixmap::new(tw * cols, th * rows) {
        sheet.fill(tiny_skia::Color::from_rgba8(10, 12, 18, 255));
        for (i, (_, shot)) in shots.iter().enumerate() {
            let (cx, cy) = ((i as u32 % cols) * tw, (i as u32 / cols) * th);
            sheet.draw_pixmap(
                0,
                0,
                shot.as_ref(),
                &tiny_skia::PixmapPaint { quality: tiny_skia::FilterQuality::Bilinear, ..Default::default() },
                tiny_skia::Transform::from_scale(0.5, 0.5).post_translate(cx as f32, cy as f32),
                None,
            );
        }
        let file = format!("{stem}-sheet.png");
        match sheet.save_png(&file) {
            Ok(()) => println!("[shell] wrote {file}"),
            Err(e) => eprintln!("[shell] could not write {file}: {e}"),
        }
    }
}


// Render the calendar, for this month.
fn snapshot_calendar(path: &str) {
    let Some(mut text) = Text::new() else {
        eprintln!("[shell] no usable font");
        std::process::exit(1);
    };
    let (w, h) = (calendar::W as u32, calendar::H as u32);
    let mut pm = Pixmap::new(w, h).expect("pixmap");
    // Where it sits on a 1280x800 screen: bottom-centred, clear of the bar.
    // The same arithmetic the running shell uses, so the glass behind it is
    // sampled from the part of the wallpaper it would really stand on.
    let at = ((1280 - w as i32) / 2, 800 - (render::H as i32 + MARGIN * 2) - h as i32);
    let backing = snapshot_ground(&mut pm, snapshot_style(), (1280, 800), at);
    let backdrop = backing
        .as_ref()
        .map(|gl| glass::Backdrop { glass: gl, at: (at.0 as f32, at.1 as f32) });
    let (y, m, _) = calendar::today();
    calendar::draw(
        &mut pm,
        &mut text,
        calendar::View { year: y, month: m },
        calendar::today(),
        settings::Theme::load().accent_color(),
        None,
        backdrop,
    );
    match pm.save_png(path) {
        Ok(()) => println!("[shell] wrote {path} ({w}x{h})"),
        Err(e) => {
            eprintln!("[shell] could not write {path}: {e}");
            std::process::exit(1);
        }
    }
}

/// Render the notification centre, with a made-up history.
fn snapshot_centre(path: &str) {
    let Some(mut text) = Text::new() else {
        eprintln!("[shell] no usable font");
        std::process::exit(1);
    };
    let now = std::time::SystemTime::now();
    let mut id = 0u32;
    let mut one = |app: &str, summary: &str, body: &str, age: u64| {
        id += 1;
        notify::Toast {
            summary: summary.into(),
            body: body.into(),
            app: app.into(),
            id,
            expires: Instant::now(),
            at: now - std::time::Duration::from_secs(age),
        }
    };
    // Oldest first, the order the shell keeps them in; the panel turns them
    // round. Ages spread across the units so all four of them read out.
    let history = vec![
        one("Updates", "7 packages can be upgraded", "", 200_000),
        one("Files", "Copy finished", "3.2 GB to /home/starx/Videos", 7200),
        one(
            "starx-browser",
            "Download complete \u{2014} ubuntu-24.04.1.iso",
            "Saved to /home/starx/Downloads. Verified against the published SHA-256 sum.",
            600,
        ),
        one("Starx", "The screen did not lock", "This account has no password.", 20),
    ];

    let g = centre::layout(&text, &history, now, 800);
    let (w, h) = (g.w.max(1), g.h.max(1));
    let mut pm = Pixmap::new(w, h).expect("pixmap");
    let at = (1280 - MARGIN - w as i32, MARGIN);
    let backing = snapshot_ground(&mut pm, snapshot_style(), (1280, 800), at);
    let backdrop = backing
        .as_ref()
        .map(|gl| glass::Backdrop { glass: gl, at: (at.0 as f32, at.1 as f32) });
    centre::draw(
        &mut pm,
        &mut text,
        &g,
        false,
        settings::Theme::load().accent_color(),
        None,
        backdrop,
    );
    match pm.save_png(path) {
        Ok(()) => println!("[shell] wrote {path} ({w}x{h})"),
        Err(e) => {
            eprintln!("[shell] could not write {path}: {e}");
            std::process::exit(1);
        }
    }
}

/// Render the Alt+Tab card, with stand-in windows: the settled card to `path`,
/// and a contact sheet beside it (`-sheet.png`) of the highlight in flight.
///
/// The frames are drawn at chosen times rather than waited for, which is what
/// lets a still picture show a motion: a move starting at one second, looked at
/// 40 and 90 milliseconds into it, is the lean and the stretch the eye gets in
/// real time and cannot hold still long enough to judge.
fn snapshot_switcher(path: &str) {
    use std::time::Duration;

    let Some(mut text) = Text::new() else {
        eprintln!("[shell] no usable font");
        std::process::exit(1);
    };
    let entry = |app: &str, title: &str| switcher::Entry { app_id: app.into(), title: title.into() };
    // Four: enough to show a lit tile with an unlit one on either side, which
    // is the whole of what the card has to get right.
    let few = vec![
        entry("foot", "Terminal"),
        entry("firefox", "Starx — Firefox"),
        entry("pcmanfm", "Files"),
        entry("org.gnome.TextEditor", "notes.txt — Text Editor"),
    ];
    // Fourteen, which is more than a 1280 px screen holds: the row has to scroll.
    let kinds = [("foot", "Terminal"), ("firefox", "Firefox"), ("pcmanfm", "Files"), ("mpv", "Video")];
    let many: Vec<switcher::Entry> = (0..14)
        .map(|i| entry(kinds[i % 4].0, &format!("{} {}", kinds[i % 4].1, i + 1)))
        .collect();

    let mut icons = icons::Icons::default();
    let t0 = Instant::now();
    let mut render = |view: &mut switcher::View, entries: &[switcher::Entry], sel: usize, ms: u64| -> Pixmap {
        let state = switcher::State { sel, entries: entries.to_vec() };
        let n = entries.len();
        let g = switcher::Geom::for_list(n, 1280).around(sel, n);
        let (w, h) = ((g.w as u32).max(1), (g.h as u32).max(1));
        let mut pm = Pixmap::new(w, h).expect("pixmap");
        let at = ((1280 - w as i32) / 2, (800 - h as i32) / 2);
        let backing = snapshot_ground(&mut pm, snapshot_style(), (1280, 800), at);
        let backdrop = backing
            .as_ref()
            .map(|gl| glass::Backdrop { glass: gl, at: (at.0 as f32, at.1 as f32) });
        view.draw(&mut pm, &mut text, &g, &state, &mut icons, backdrop, t0 + Duration::from_millis(ms));
        pm
    };

    // Short list: sitting on the second tile, then a move to the third.
    let mut v = switcher::View::new();
    let settled = render(&mut v, &few, 1, 0);
    let mut frames = vec![settled.clone()];
    for ms in [1000, 1040, 1090, 1150, 1600] {
        frames.push(render(&mut v, &few, 2, ms));
    }
    // Long list: sitting at the start, then a jump of twelve tiles.
    let mut v = switcher::View::new();
    frames.push(render(&mut v, &many, 0, 0));
    for ms in [1000, 1070, 1140, 1230, 2600] {
        frames.push(render(&mut v, &many, 12, ms));
    }

    match settled.save_png(path) {
        Ok(()) => println!("[shell] wrote {path} ({}x{})", settled.width(), settled.height()),
        Err(e) => {
            eprintln!("[shell] could not write {path}: {e}");
            std::process::exit(1);
        }
    }

    // The sheet: every frame stacked on a flat ground, so the glass has
    // something to be translucent over.
    let (gap, margin) = (10_u32, 16_u32);
    let sw = frames.iter().map(|f| f.width()).max().unwrap_or(1) + 2 * margin;
    let sh = frames.iter().map(|f| f.height() + gap).sum::<u32>() + margin;
    if let Some(mut sheet) = Pixmap::new(sw, sh) {
        sheet.fill(tiny_skia::Color::from_rgba8(24, 40, 52, 255));
        let mut y = margin as i32;
        for f in &frames {
            sheet.draw_pixmap(
                margin as i32,
                y,
                f.as_ref(),
                &tiny_skia::PixmapPaint::default(),
                tiny_skia::Transform::identity(),
                None,
            );
            y += (f.height() + gap) as i32;
        }
        let sheet_path = path.replace(".png", "-sheet.png");
        match sheet.save_png(&sheet_path) {
            Ok(()) => println!("[shell] wrote {sheet_path} ({sw}x{sh}, {} frames)", frames.len()),
            Err(e) => eprintln!("[shell] could not write {sheet_path}: {e}"),
        }
    }
}

/// Fill a snapshot's pixmap with the wallpaper that would be behind it.
///
/// The panels are glass now, so a PNG of one over flat charcoal is a picture of
/// something nobody sees. This puts the sharp wallpaper underneath and the
/// blurred one comes through the panel, which is what a person looking at the
/// screen gets — and it means the effect can be checked by looking at a file
/// rather than by booting a VM.
///
/// Returns the backdrop the panel should be drawn with, which is `None` only if
/// the wallpaper could not be built at all.
fn snapshot_ground(
    pm: &mut Pixmap,
    style: starx_wallpaper::Style,
    screen: (u32, u32),
    at: (i32, i32),
) -> Option<glass::Glass> {
    let (sw, sh) = (screen.0.max(1) as i32, screen.1.max(1) as i32);
    let full = starx_wallpaper::generate(sw, sh, style);
    let (w, h) = (pm.width() as i32, pm.height() as i32);
    let dst = pm.data_mut();
    for y in 0..h {
        for x in 0..w {
            let sx = (x + at.0).clamp(0, sw - 1);
            let sy = (y + at.1).clamp(0, sh - 1);
            let si = ((sy * sw + sx) * 4) as usize;
            let di = ((y * w + x) * 4) as usize;
            // BGRA out of the generator, RGBA into tiny-skia.
            dst[di] = full[si + 2];
            dst[di + 1] = full[si + 1];
            dst[di + 2] = full[si];
            dst[di + 3] = 255;
        }
    }
    glass::Glass::build(style, screen.0, screen.1)
}

/// Which wallpaper the snapshots stand on: whichever one is set.
fn snapshot_style() -> starx_wallpaper::Style {
    starx_wallpaper::Style::parse(&settings::Theme::load().wallpaper_key())
        .unwrap_or(starx_wallpaper::Style::Capsules)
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
        WinEntry::new("Terminal", "1", true, true),
        // One of the stand-ins is on another workspace, so the snapshot shows
        // both ways a chip can be drawn rather than only the bright one.
        WinEntry::new("Epiphany — Starx", "2", false, false),
    ];

    let layout = Layout::compute(&text, &stats, &clock, &date, &wins, f32::MAX);
    let w = layout.width.ceil() as u32;
    let mut pm = Pixmap::new(w, render::H as u32).expect("pixmap");

    // Stood on the wallpaper it would stand on, at the place it would stand.
    let theme = settings::Theme::load();
    let (screen_w, screen_h) = (1280u32, 800u32);
    let at = (
        (screen_w as i32 - w as i32) / 2,
        screen_h as i32 - MARGIN - render::H as i32,
    );
    let backing = snapshot_ground(&mut pm, snapshot_style(), (screen_w, screen_h), at);
    let backdrop = backing
        .as_ref()
        .map(|g| glass::Backdrop { glass: g, at: (at.0 as f32, at.1 as f32) });
    let available: Vec<bool> =
        LAUNCHERS.iter().map(|l| sys::resolve(l.execs).is_some()).collect();
    // STARX_SNAPSHOT_HOVER=chip puts the pointer on the second window chip,
    // =close on its close button, so the snapshot can show what the bar does
    // when it is pointed at. Nothing else reads it.
    let hover = match std::env::var("STARX_SNAPSHOT_HOVER").as_deref() {
        Ok("chip") => render::Hover::new(vec![(Target::Window(1), 1.0)], Vec::new()),
        Ok("close") => render::Hover::new(vec![(Target::WindowClose(1), 1.0)], Vec::new()),
        _ => render::Hover::default(),
    };
    render::draw(
        &mut pm, &mut text, &layout, &stats, &clock, &date, &wins,
        hover, &available,
        theme.accent_color(),
        &mut icons::Icons::default(),
        backdrop,
        render::BellState { any: true, quiet: theme.dnd },
        &render::BarFx::default(),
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
    /// The pointer's effect on the bar as something drawable: how lit each
    /// target is, and how far each is pressed in.
    fn hover_state(&self, now: Instant) -> render::Hover {
        render::Hover::new(
            self.bar_hov.iter().map(|(t, c)| (*t, c.get(now).clamp(0.0, 1.0))).collect(),
            self.bar_prs.iter().map(|(t, c)| (*t, c.get(now).clamp(0.0, 1.0))).collect(),
        )
    }

    /// Point the springs at what the pointer is over and what is held down.
    fn set_hover(&mut self, next: Option<Target>) {
        let now = Instant::now();
        self.hover = next;
        let press = self.bar_press;
        for t in [next, press].into_iter().flatten() {
            self.bar_hov
                .entry(t)
                .or_insert_with(|| Chase::at_rest(now, 0.0, feel::SNAP, feel::EPS_UNIT));
            self.bar_prs
                .entry(t)
                .or_insert_with(|| Chase::at_rest(now, 0.0, feel::SNAP, feel::EPS_UNIT));
        }
        for (k, c) in self.bar_hov.iter_mut() {
            c.set(now, if Some(*k) == next { 1.0 } else { 0.0 });
        }
        for (k, c) in self.bar_prs.iter_mut() {
            c.set(now, if Some(*k) == press { 1.0 } else { 0.0 });
        }
        // The ones that have come to rest at nothing are not worth keeping.
        self.bar_hov.retain(|k, c| Some(*k) == next || !c.settled(now) || c.target() > 0.0);
        self.bar_prs.retain(|k, c| Some(*k) == press || !c.settled(now) || c.target() > 0.0);
    }

    /// Whether anything on the bar is still moving: a hover or press easing, a
    /// glow coming up or going down, a chip growing or leaving, a launcher
    /// hopping. While it is, the bar draws every frame; when it is not, it draws
    /// only what has changed.
    /// Whether a surface that is animating should repaint now, and note that it
    /// did.
    ///
    /// `draw` is not only called on frame callbacks. Pointer motion, window
    /// list changes and configures all end in it, so while a spring was in
    /// flight a surface could be repainted ten times between two frames of the
    /// display -- measured on the Alt+Tab card, in bursts of ten every forty
    /// milliseconds -- and every one after the first was a picture nobody saw.
    /// A spring is a function of the clock, so skipping one costs nothing: the
    /// next frame callback paints where it has got to. The gap is a little
    /// under a frame, so a callback that arrives on time is never the one turned
    /// away.
    fn paced(&mut self, which: usize, now: Instant) -> bool {
        let hz = self
            .refresh
            .map(|mhz| mhz as f32 / 1000.0)
            .filter(|hz| *hz >= 24.0)
            .unwrap_or(60.0);
        let gap = std::time::Duration::from_secs_f32(0.7 / hz);
        if now.saturating_duration_since(self.anim_at[which]) >= gap {
            self.anim_at[which] = now;
            true
        } else {
            false
        }
    }

    fn bar_animating(&self, now: Instant) -> bool {
        self.bar_hov.values().any(|c| !c.settled(now))
            || self.bar_prs.values().any(|c| !c.settled(now))
            || self.glow.iter().any(|c| !c.settled(now))
            || !self.menu_open.settled(now)
            || self.chips.iter().any(|c| !c.pres.settled(now) || !c.foc.settled(now))
            || self
                .launched
                .iter()
                .filter_map(|c| c.get())
                .any(|t| starx_motion::elapsed(t, now) < HOP_SECS)
    }

    /// Whether this shell is still in the first moments after taking over from
    /// another, when everything is drawn as it already is. See `settle_until`.
    fn settling(&self, now: Instant) -> bool {
        self.settle_until.is_some_and(|t| now < t)
    }

    /// What a shell that is taking over has not been told: which window has
    /// focus and which are on other workspaces, and which desktop this is. The
    /// compositor tells whoever said `hello` last, which stays the old shell
    /// until this one is made the shell; so this asks, once, before the first
    /// picture. An answer that does not come leaves things as they were.
    fn sync_from_compositor(&mut self) {
        if let Some(reply) = ask_compositor("list") {
            let (focused, elsewhere) = parse_list(&reply);
            self.focused = focused;
            self.elsewhere = elsewhere;
        }
        if let Some(name) = ask_compositor("workspace").and_then(|r| parse_workspace(&r)) {
            self.desk_name = Some(name);
        }
    }

    /// Bring the chips up to date with the windows that exist, keeping the ones
    /// that have just closed on screen until they have finished leaving.
    ///
    /// The chip list used to be exactly the window list, so a window opening
    /// added a chip all at once -- and the bar, which is centred, jumped by its
    /// width -- and one closing took it away the same way. Now every window has
    /// a slot with a presence that eases from nothing to one and back, and the
    /// layout gives each chip the room it has so far.
    fn reconcile_chips(&mut self, wins: Vec<WinEntry>, now: Instant) -> Vec<WinEntry> {
        for slot in self.chips.iter_mut() {
            match wins.iter().find(|w| w.id == slot.entry.id) {
                Some(w) => {
                    slot.entry = w.clone();
                    slot.leaving = false;
                    slot.pres.set(now, 1.0);
                    slot.foc.set(now, if w.focused { 1.0 } else { 0.0 });
                }
                None => {
                    slot.leaving = true;
                    slot.pres.set(now, 0.0);
                }
            }
        }
        let settled = self.settling(now);
        for w in &wins {
            if !self.chips.iter().any(|s| s.entry.id == w.id) {
                // A chip for a window that was open before this shell began is
                // simply there; only a window that opens now grows in.
                let mut pres = Chase::at_rest(now, if settled { 1.0 } else { 0.0 }, feel::GLIDE, feel::EPS_UNIT);
                pres.set(now, 1.0);
                self.chips.push(ChipSlot {
                    entry: w.clone(),
                    pres,
                    foc: Chase::at_rest(
                        now,
                        if w.focused { 1.0 } else { 0.0 },
                        feel::SNAP,
                        feel::EPS_UNIT,
                    ),
                    leaving: false,
                });
            }
        }
        self.chips.retain(|s| !(s.leaving && s.pres.settled(now)));
        self.chips
            .iter()
            .map(|s| {
                let mut e = s.entry.clone();
                e.presence = s.pres.get(now).clamp(0.0, 1.0);
                e.focus_amt = s.foc.get(now).clamp(0.0, 1.0);
                e.leaving = s.leaving;
                e
            })
            .collect()
    }

    /// The bar's moving parts for this frame.
    fn bar_fx(&mut self, lit: &[render::Lit], now: Instant) -> render::BarFx {
        let mut glow = Vec::with_capacity(LAUNCHERS.len());
        let mut hop = Vec::with_capacity(LAUNCHERS.len());
        for i in 0..LAUNCHERS.len() {
            let target = lit
                .iter()
                .find(|g| g.launcher == i)
                .map(|g| if g.focused { 1.0 } else if g.here { 0.65 } else { 0.35 })
                .unwrap_or(0.0);
            if self.settling(now) {
                self.glow[i].jump(now, target);
            } else {
                self.glow[i].set(now, target);
            }
            glow.push(self.glow[i].get(now).clamp(0.0, 1.0));
            hop.push(
                self.launched[i]
                    .get()
                    .map(|t| hop_height(starx_motion::elapsed(t, now)))
                    .unwrap_or(0.0),
            );
        }
        self.menu_open.set(now, if self.menu.is_some() { 1.0 } else { 0.0 });
        render::BarFx { glow, hop, menu_open: self.menu_open.get(now).clamp(0.0, 1.0) }
    }

    /// Tell the compositor where each window's chip is on the screen, so a window
    /// that is minimised can fly into it and one that is restored can fly out.
    ///
    /// Screen coordinates, one `id x y w h` per chip, and an open app that is
    /// shown by its launcher's glow instead of a chip names that launcher's tile.
    /// Not more than about twenty-five times a second: the layout moves every
    /// frame while a chip is growing, and the compositor only needs to know
    /// where the chip ends up -- the last word is always sent, a moment late.
    fn send_chips(&mut self, layout: &Layout, wins: &[WinEntry], at: (f32, f32), now: Instant) {
        let mut msg = String::from("chips");
        for (w, r) in wins.iter().zip(&layout.windows) {
            if w.leaving || w.presence < 0.5 || w.id.is_empty() {
                continue;
            }
            msg.push_str(&format!(
                " {} {:.0} {:.0} {:.0} {:.0}",
                w.id,
                at.0 + r.left(),
                at.1 + r.top(),
                r.width(),
                r.height()
            ));
        }
        for (launcher, id) in &self.lit_ids {
            if let Some(r) = layout.tiles.get(*launcher) {
                msg.push_str(&format!(
                    " {} {:.0} {:.0} {:.0} {:.0}",
                    id,
                    at.0 + r.left(),
                    at.1 + r.top(),
                    r.width(),
                    r.height()
                ));
            }
        }
        if msg.len() > 3500 {
            msg.truncate(msg[..3500].rfind(' ').unwrap_or(0));
        }
        if msg == self.chips_sent {
            self.chips_pending = None;
            return;
        }
        if self.chips_sent_at.elapsed() >= std::time::Duration::from_millis(40) {
            self.flush_chips(msg, now);
        } else {
            self.chips_pending = Some(msg);
        }
    }

    fn flush_chips(&mut self, msg: String, now: Instant) {
        if let Some(c) = self.ctl.as_ref() {
            let _ = c.send(msg.as_bytes());
        }
        self.chips_sent = msg;
        self.chips_sent_at = now;
        self.chips_pending = None;
    }

    fn spawn(&self, i: usize) {
        let Some(l) = LAUNCHERS.get(i) else { return };
        // It hops while the program loads, whether or not the launch works: a
        // click that appears to do nothing is the worse failure.
        if let Some(c) = self.launched.get(i) {
            c.set(Some(Instant::now()));
        }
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
        match sys::detach(cmd).spawn() {
            Ok(_) => println!("[shell] launched {} ({exec})", l.label),
            // A launcher whose program vanished should say so, not die.
            Err(e) => eprintln!("[shell] {} failed: {e}", l.label),
        }
    }

    /// Ask the compositor to close the i-th chip's window.
    ///
    /// The compositor asks the window to close rather than killing it, so a
    /// document with unsaved work still gets to put its dialog up. What
    /// happens after that is the application's business, not the bar's.
    fn close_window(&mut self, i: usize) {
        let Some(id) = self.win_ids.get(i).cloned() else {
            return;
        };
        match self.ctl.as_ref() {
            Some(c) => {
                if let Err(e) = c.send(format!("close {id}").as_bytes()) {
                    eprintln!("[shell] control send failed: {e}");
                }
            }
            None => eprintln!("[shell] no control socket; cannot close"),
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
        // Big enough for the list of windows on other workspaces, which is
        // one 32-character identifier each. At 256 it truncated at seven
        // windows, and a truncated list is a chip wrongly drawn as present.
        let mut buf = [0u8; 4096];
        let mut changed = false;
        let mut launch = None;
        let mut open_settings = false;
        let mut open_assistant = false;
        let mut open_centre = false;
        let mut want_lock = false;
        let mut lock_open = false;
        let mut unlocked: Option<bool> = None;
        let mut volume: Option<String> = None;
        while let Ok(n) = ctl.recv(&mut buf) {
            if n == 0 {
                break;
            }
            // Only line endings are stripped. trim() also ate the trailing
            // space of "focused ", the message that says nothing is focused, so
            // the bar never stopped highlighting the last window to have it.
            let msg = String::from_utf8_lossy(&buf[..n])
                .trim_end_matches(['\n', '\r'])
                .to_string();
            if let Some(id) = msg.strip_prefix("focused ") {
                if self.focused != id {
                    self.focused = id.to_string();
                    changed = true;
                }
            } else if msg == "lock" {
                // Super+L, the menu, or the idle timer. Asking for the lock is
                // all that happens here; the screen goes up when the compositor
                // grants it, in `locked` below.
                want_lock = true;
            } else if msg == "lock-mode open" {
                // The account has no password and the compositor will open
                // this screen without one. Sent as the lock is granted; the
                // shell never works this out for itself, because the
                // compositor is also the one that has to say yes to opening.
                lock_open = true;
            } else if msg == "unlock ok" || msg == "unlock no" {
                // The verdict on the last password. "no" covers every reason a
                // password can be refused -- the compositor deliberately does
                // not say which, and the shell has nothing to add.
                unlocked = Some(msg == "unlock ok");
            } else if msg == "no-lock nopassword" {
                // Otherwise the Lock entry in the start menu is a button that
                // does nothing, and looks broken rather than inapplicable.
                // The compositor knows why and the shell does not, so it is
                // the compositor that sends the reason.
                self.toasts.push(notify::local(
                    "The screen did not lock",
                    "This account has no password, so a lock screen would be one \
                     nobody could open. Set a password to use it.",
                ));
            } else if msg == "assistant" {
                open_assistant = true;
            } else if msg == "centre" {
                open_centre = true;
            } else if msg == "island" {
                // Super+D — toggle the punch-hole Dynamic Island.
                self.pending_island = true;
            } else if msg == "settings" {
                open_settings = true;
            } else if let Some(rest) = msg.strip_prefix("workspace ") {
                // `workspace <n> <mask> [<name>]`. Only the name is used here;
                // the third field is there only when the desktops are named.
                if let Some(name) = rest.split_whitespace().nth(2) {
                    if self.desk_name.as_deref() != Some(name) {
                        self.desk_name = Some(name.to_string());
                        changed = true;
                    }
                }
            } else if let Some(rest) = msg.strip_prefix("elsewhere") {
                // Rebuilt from each report rather than added to: this is the
                // whole set every time, so a window coming back has to be able
                // to leave the set as well as join it.
                let away: std::collections::HashSet<String> =
                    rest.split_whitespace().map(str::to_string).collect();
                if self.elsewhere != away {
                    self.elsewhere = away;
                    changed = true;
                }
            } else if let Some(what) = msg.strip_prefix("volume ") {
                // The compositor owns the key, the shell owns the sound
                // server. Only the last one in a burst matters: holding a
                // volume key delivers a stream of these and acting on each
                // would run wpctl once per repeat.
                volume = Some(what.to_string());
            } else if msg == "overview off" || msg.starts_with("overview ") {
                // The compositor draws the overview -- it is the client
                // windows themselves, scaled -- so there is nothing here to
                // put on screen. What the shell has to do is stop putting
                // things *over* it: a notification card floating above a set
                // of previews belongs to none of them, and covers one.
                //
                // The cards are not lost. They go to the history like every
                // other notification, and the centre lists them afterwards.
                let over = msg != "overview off";
                if over != self.over {
                    self.over = over;
                    if over {
                        self.toasts.clear();
                        changed = true;
                    }
                }
            } else if let Some(next) = switcher::State::parse(&msg) {
                // Alt+Tab. Only the last of a burst matters -- holding Tab
                // sends one of these per step, and every one but the newest
                // describes a card that is already out of date.
                self.pending_switcher = Some(next);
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
        if open_assistant {
            self.pending_assistant = true;
        }
        if open_centre {
            self.pending_centre = true;
        }
        if want_lock {
            self.pending_lock = true;
        }
        // Only for a lock that exists: a stale message from a screen that has
        // already gone must not turn the next, password, one into a button.
        if lock_open && self.lock.is_some() {
            self.lock_ui.open = true;
            changed = true;
        }
        if let Some(ok) = unlocked {
            // Logged both ways, and on purpose. The compositor already records
            // what PAM said; without a matching line here, a correct password
            // that never reaches this point and one that reaches it and fails
            // to take the screen down are the same symptom -- a lock screen
            // that will not open -- with nothing to tell them apart.
            eprintln!(
                "[shell] unlock verdict: {}",
                if ok { "ok" } else { "refused" }
            );
            self.lock_ui.answered(ok);
            if ok {
                // Tell the compositor through the protocol, not the socket:
                // `unlock_and_destroy` is what actually ends the locked state,
                // and it is the client holding the lock that has to send it.
                match self.lock.take() {
                    Some(l) => {
                        l.unlock();
                        eprintln!("[shell] asked the compositor to unlock");
                    }
                    // The verdict arrived without a lock to release. Worth
                    // saying: it means the two halves disagree about whether
                    // this session is locked.
                    None => eprintln!("[shell] unlocked, but held no lock"),
                }
                self.lock_surfaces.clear();
                self.lock_ui = lock::State::default();
                self.lock_bg = None;
                self.lock_drawn = false;
                self.lock_sig.clear();
            }
            changed = true;
        }
        if let Some(what) = volume.as_deref() {
            match what {
                "up" => sys::nudge_volume(5),
                "down" => sys::nudge_volume(-5),
                "mute" => sys::toggle_mute(),
                other => eprintln!("[shell] unknown volume request: {other}"),
            }
            // The number in the bar comes from the next poll of the sound
            // server rather than from what was asked for, so what is shown is
            // always what actually happened. Repainting here only makes that
            // arrive as soon as it can.
            self.sig.clear();
            changed = true;
        }
        changed
    }

    /// Ask the compositor to lock the session.
    ///
    /// Nothing is drawn yet: the compositor answers with `locked`, and only
    /// then is there a surface to put anything on. An unanswered request is
    /// not an error to recover from -- a compositor that refuses simply
    /// answers `finished`, and the desktop stays as it was.
    fn begin_lock(&mut self, qh: &QueueHandle<Self>) {
        if self.lock.is_some() {
            return;
        }
        // Whatever was open goes away before the screen is covered. A menu or
        // a settings panel left underneath is a surface holding keyboard focus
        // that the lock screen would then have to fight for.
        self.menu = None;
        self.menu_ready = false;
        self.settings = None;
        self.assistant = None;
        for f in self.fades.iter_mut() {
            f.reset();
        }
        self.lock_ui = lock::State::default();
        self.lock_ui.born = Some(Instant::now());
        match self.session_lock_state.lock(qh) {
            Ok(l) => self.lock = Some(l),
            Err(e) => eprintln!("[shell] the compositor will not lock: {e}"),
        }
    }

    fn draw_lock(&mut self, qh: &QueueHandle<Self>) {
        let Some(surface) = self.lock_surfaces.first().cloned() else { return };
        let (w, h) = self.lock_size;
        if w == 0 || h == 0 {
            return;
        }
        let wl = surface.wl_surface();
        let (clock, date) = sys::clock(self.theme.clock24);
        let now = Instant::now();

        // Draw only if there is something new to show. The clock moves once a
        // second and typing moves it when it happens; between those the screen
        // is exactly what it was, and the only job is to stay in the frame
        // callback chain so the next change is noticed.
        let sig = format!(
            "{clock}|{date}|{}|{}|{}|{}|{}|{}|{}",
            self.lock_ui.len(),
            self.lock_ui.failed,
            self.lock_ui.checking,
            self.lock_ui.caps,
            self.lock_ui.attempts,
            self.theme.accent,
            self.lock_ui.open
        );
        if self.lock_drawn && sig == self.lock_sig && !self.lock_ui.animating(now) {
            wl.frame(qh, FrameCallbackData(wl.clone()));
            wl.commit();
            return;
        }

        // The ground is the costly part and does not change: made once.
        let key = (w, h, self.theme.accent);
        if self.lock_bg.as_ref().map(|(_, k)| *k) != Some(key) {
            let Some(mut bg) = Pixmap::new(w, h) else { return };
            lock::paint_background(&mut bg, &self.lock_geom, self.theme.accent);
            self.lock_bg = Some((bg, key));
        }
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };
        let Some(mut pm) = Pixmap::new(w, h) else { return };
        if let Some((bg, _)) = self.lock_bg.as_ref() {
            pm.data_mut().copy_from_slice(bg.data());
        }
        lock::draw(
            &mut pm,
            &mut self.text,
            &self.lock_geom,
            &self.lock_ui,
            self.theme.accent,
            &self.lock_user,
            &clock,
            &date,
            now,
        );
        blit(canvas, &pm);
        self.lock_sig = sig;
        self.lock_drawn = true;

        wl.damage_buffer(0, 0, w as i32, h as i32);
        // The clock has to keep moving, and "Checking" has to stop. Both are
        // changes with no input behind them, so the surface asks for the next
        // frame itself.
        wl.frame(qh, FrameCallbackData(wl.clone()));
        if let Err(e) = buffer.attach_to(wl) {
            eprintln!("[shell] lock attach: {e}");
            return;
        }
        wl.commit();
    }

    /// Send what has been typed for checking.
    ///
    /// The password crosses one boundary, once. It is scrubbed out of the
    /// shell as it goes and the datagram buffer is scrubbed straight after,
    /// so neither this process nor the string it built keeps a copy while the
    /// compositor is deciding.
    fn submit_password(&mut self) {
        if self.lock.is_none() || self.lock_ui.checking {
            return;
        }
        // An open screen has no password: asking the compositor to open it is
        // the whole of the attempt, and the compositor decides whether it may
        // (it says no unless the account really has none). Not in the first
        // moments the screen is up -- see `lock::State::born`.
        if self.lock_ui.open {
            if !self.lock_ui.may_open(Instant::now()) {
                return;
            }
            self.lock_ui.checking = true;
            let sent = self.ctl.as_ref().is_some_and(|c| c.send(b"unlock-open").is_ok());
            if !sent {
                // Nobody is listening, so no answer will come.
                self.lock_ui.answered(false);
            }
            return;
        }
        if self.lock_ui.is_empty() {
            return;
        }
        let mut password = self.lock_ui.take();
        let mut msg = format!("unlock {password}");
        lock::scrub(&mut password);
        if let Some(ctl) = self.ctl.as_ref() {
            if ctl.send(msg.as_bytes()).is_err() {
                // Nobody is listening, so no answer will come. Say so rather
                // than leaving the screen on "Checking" for ever.
                self.lock_ui.answered(false);
            }
        } else {
            self.lock_ui.answered(false);
        }
        lock::scrub(&mut msg);
    }

    /// Per-launcher availability, for the renderer's dimming.
    fn availability(&self) -> Vec<bool> {
        self.resolved.iter().map(|r| r.is_some()).collect()
    }

    /// Open or close the application menu.
    /// Start a rescan in the background, unless one is already running.
    fn start_scan(&mut self) {
        if self.scan_rx.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        // Detached deliberately: if the shell closes the menu, or exits, the
        // result is simply dropped. There is nothing to wait for.
        if std::thread::Builder::new()
            .name("starx-scan".into())
            .spawn(move || {
                let _ = tx.send(Scanned {
                    apps: apps::scan(),
                    places: sys::places(),
                    recents: sys::recent_files(6),
                });
            })
            .is_ok()
        {
            self.scan_rx = Some(rx);
        }
    }

    /// Take the result of a rescan if one has finished.
    fn poll_scan(&mut self) -> bool {
        let Some(rx) = self.scan_rx.as_ref() else { return false };
        match rx.try_recv() {
            Ok(found) => {
                self.apps = found.apps;
                self.places = found.places;
                self.recents = found.recents;
                self.menu_pins = menu::pinned(&self.apps, self.geom.pins());
                self.scan_rx = None;
                true
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => false,
            // The thread died without sending. Nothing to do but forget it, so
            // the next open can try again.
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.scan_rx = None;
                false
            }
        }
    }

    fn toggle_menu(&mut self, qh: &QueueHandle<Self>) {
        if self.menu.is_some() {
            // Dropping the surface is what closes it -- a hidden layer surface
            // would still take input. The compositor keeps the last picture of
            // the menu on screen and plays the exit from that, so it does not
            // vanish between two frames even though it is already gone here.
            self.menu = None;
            self.menu_ready = false;
            self.menu_cursor = None;
            self.menu_hover = None;
            self.menu_press = None;
            self.query.clear();
            self.sel = 0;
            self.scroll = 0;
            self.menu_all = false;
            self.menu_kbd = false;
            // A closed menu holds none of its drawing state.
            self.menu_view = menu::View::new();
            return;
        }

        // Sized to the screen at the moment it opens. A display can change
        // under a running session, and the panel that opens after that should
        // be the right size for it.
        let (sw, sh) = self.screen.unwrap_or((1280, 800));
        self.geom = menu::Geom::for_screen(sw, sh);

        // Rescan on open, but not here: something may have been installed
        // since startup and the recent files are certainly not what they were,
        // yet neither is worth making the menu wait to appear. It opens with
        // the previous answer and updates in place a frame or two later.
        self.start_scan();
        self.menu_hover = None;
        self.query.clear();
        self.sel = 0;
        self.scroll = 0;
        self.menu_all = false;
        self.menu_kbd = false;
        self.menu_press = None;
        self.menu_view = menu::View::new();
        self.menu_pins = menu::pinned(&self.apps, self.geom.pins());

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
        self.menu = Some(menu);
    }

    /// Make sure the blurred wallpaper is the one for the wallpaper that is on.
    ///
    /// Cheap when nothing has changed, which is every frame but a handful: it
    /// compares a style and a size. Building one is a fraction of a second and
    /// happens when the screen resizes or somebody picks a different wallpaper
    /// in Settings.
    fn ensure_glass(&mut self) {
        let Some((sw, sh)) = self.screen else { return };
        let (sw, sh) = (sw.max(1) as u32, sh.max(1) as u32);
        // The shell and the compositor name wallpapers the same way -- the
        // shell is what tells the compositor which one to draw -- so the key
        // that went over the socket is the key that picks the backdrop.
        let Some(style) = starx_wallpaper::Style::parse(&self.theme.wallpaper_key()) else {
            self.glass = None;
            return;
        };
        if self.glass.as_ref().map(|g| g.matches(style, sw, sh)) == Some(true) {
            return;
        }
        self.glass = glass::Glass::build(style, sw, sh);
        self.glass_gen = self.glass_gen.wrapping_add(1);
    }

    /// Where a surface of this size sits on screen, given how it is anchored.
    ///
    /// The shell's panels are anchored to the bottom and centred, so a surface
    /// narrower than the screen -- which happens for a frame during a resize
    /// handshake -- is not at x=0, and glass drawn as though it were would slide
    /// sideways under the bar for that frame.
    fn anchored_at(&self, w: u32, h: u32, bottom_margin: i32) -> (f32, f32) {
        let (sw, sh) = self.screen.unwrap_or((w as i32, h as i32 + bottom_margin));
        (
            ((sw - w as i32) as f32 / 2.0).max(0.0),
            (sh - bottom_margin - h as i32) as f32,
        )
    }

    /// The middle of the screen, which is where an unanchored layer surface
    /// goes: Settings and the Assistant set no anchor at all.
    fn centred_at(&self, w: u32, h: u32) -> (f32, f32) {
        let (sw, sh) = self.screen.unwrap_or((w as i32, h as i32));
        (
            ((sw - w as i32) as f32 / 2.0).max(0.0),
            ((sh - h as i32) as f32 / 2.0).max(0.0),
        )
    }

    /// The top right corner, inset by the usual margin: where toasts stack.
    fn top_right_at(&self, w: u32) -> (f32, f32) {
        let sw = self.screen.map(|(w, _)| w).unwrap_or(w as i32);
        (((sw - MARGIN - w as i32) as f32).max(0.0), MARGIN as f32)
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
        self.refresh = info.modes.iter().find(|m| m.current).map(|m| m.refresh_rate);
    }

    /// Put the Alt+Tab card up, take it down, or repaint it.
    ///
    /// Driven entirely by what the compositor says: the shell never decides
    /// that a switcher should exist. The card is up exactly while the gesture
    /// is, and the gesture is a key being held, which only the compositor sees.
    fn set_switcher(&mut self, next: switcher::State, qh: &QueueHandle<Self>) {
        if next == self.switcher_state && self.switcher.is_some() == next.up() {
            return;
        }
        self.switcher_state = next;

        if !self.switcher_state.up() {
            // Dropping the surface destroys it, which is what takes the card
            // off the screen. It has no exit, here or in the compositor
            // (`panel_style` gives it `exit: None` on purpose): it is gone the
            // moment Alt is let go, because a card that lingered would be
            // naming a window that has already been raised.
            self.switcher = None;
            self.switcher_ready = false;
            self.switcher_view.reset();
            return;
        }

        let n = self.switcher_state.entries.len();
        let g = switcher::Geom::for_list(n, self.screen.map(|(w, _)| w).unwrap_or(1280))
            .around(self.switcher_state.sel, n);

        if self.switcher.is_none() {
            let surface = self.compositor.create_surface(qh);
            let layer = self.layer_shell.create_layer_surface(
                qh,
                surface,
                Layer::Overlay,
                Some("starx-switcher"),
                None,
            );
            // No anchor: the compositor centres an unanchored layer surface,
            // which is where this belongs. No keyboard either — the keys that
            // drive it are the compositor's, and taking the keyboard here would
            // mean the Alt the gesture is holding arrived somewhere else.
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            layer.set_exclusive_zone(0);
            layer.set_size(g.w as u32, g.h as u32);
            layer.commit();
            self.switcher_ready = false;
            self.switcher = Some(layer);
            return;
        }

        // Already up: the list can change width as windows appear or close.
        if let Some(layer) = self.switcher.as_ref() {
            layer.set_size(g.w as u32, g.h as u32);
        }
        self.draw_switcher(qh);
    }

    fn draw_switcher(&mut self, _qh: &QueueHandle<Self>) {
        if self.switcher.is_none() || !self.switcher_ready || !self.switcher_state.up() {
            return;
        }
        let n = self.switcher_state.entries.len();
        let g = switcher::Geom::for_list(n, self.screen.map(|(w, _)| w).unwrap_or(1280))
            .around(self.switcher_state.sel, n);
        let (w, h) = ((g.w as u32).max(1), (g.h as u32).max(1));

        // Before the surface and the pool are borrowed out of self.
        self.ensure_glass();
        let at = self.centred_at(w, h);
        let Some(layer) = self.switcher.as_ref() else { return };
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };

        let mut pm = Pixmap::new(w, h).expect("pixmap");
        let held = self.glass.take();
        let backdrop = held.as_ref().map(|glass| glass::Backdrop { glass, at });
        let began = Instant::now();
        self.switcher_view.draw(
            &mut pm,
            &mut self.text,
            &g,
            &self.switcher_state,
            &mut self.icon_cache,
            backdrop,
            began,
        );
        self.glass = held;
        blit(canvas, &pm);
        if std::env::var_os("STARX_FPS").is_some() {
            eprintln!("[shell] switcher frame {:.1} ms", began.elapsed().as_secs_f64() * 1000.0);
        }

        let surface = layer.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        if buffer.attach_to(surface).is_ok() {
            layer.commit();
        }
    }

    /// Expand progress 0..=1 for the island (eased, STARX_ANIM aware).
    fn island_t(&self) -> f32 {
        let raw = phase(self.island_since, island::EXPAND_MS);
        let eased = ease_out(raw);
        if self.island_open { eased } else { 1.0 - eased }
    }

    /// Ensure the punch-hole surface exists (created once, kept for the session).
    ///
    /// Not on Starx Lite unless asked for (`STARX_ISLAND=1`): there the
    /// desktop is driven by bots clicking at coordinates, and a surface in the
    /// top-left corner that grows when the pointer passes over it sits on
    /// exactly the spot where a browser draws its first tab.
    fn ensure_island(&mut self, qh: &QueueHandle<Self>) {
        if self.island.is_some() || !island_wanted() {
            return;
        }
        let surface = self.compositor.create_surface(qh);
        let layer = self.layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Overlay,
            Some("starx-island"),
            None,
        );
        // Top-left: the lens is the hinge; expand grows to the right inside
        // a fixed surface so we never re-anchor mid-animation.
        layer.set_anchor(Anchor::TOP | Anchor::LEFT);
        layer.set_margin(MARGIN, 0, 0, MARGIN);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_exclusive_zone(0);
        layer.set_size(island::SURF_W, island::SURF_H);
        layer.commit();
        self.island_ready = false;
        self.island = Some(layer);
        self.island_since = Instant::now();
    }

    /// Toggle expand/collapse; pins open so hover-leave will not fold it.
    fn toggle_island(&mut self, qh: &QueueHandle<Self>) {
        self.ensure_island(qh);
        self.island_open = !self.island_open;
        self.island_pinned = self.island_open;
        self.island_leave_at = None;
        self.island_since = Instant::now();
        self.draw_island(qh);
    }

    fn set_island_open(&mut self, open: bool, pin: bool, qh: &QueueHandle<Self>) {
        self.ensure_island(qh);
        if self.island_open == open {
            if pin {
                self.island_pinned = true;
            }
            return;
        }
        self.island_open = open;
        self.island_pinned = pin && open;
        self.island_leave_at = None;
        self.island_since = Instant::now();
        self.draw_island(qh);
    }

    fn draw_island(&mut self, qh: &QueueHandle<Self>) {
        if self.island.is_none() || !self.island_ready {
            return;
        }
        self.ensure_glass();
        let t = self.island_t();
        let (clock, date) = sys::clock(self.theme.clock24);
        let cpu = self.stats.cpu_value();
        let mem = self.stats.mem_value();
        let content = island::Content {
            clock: &clock,
            date: &date,
            quiet: self.theme.dnd,
            notify_n: self.history.len(),
            cpu: &cpu,
            mem: &mem,
            accent: self.theme.accent_color(),
        };
        let (w, h) = (island::SURF_W, island::SURF_H);
        let at = (MARGIN as f32, MARGIN as f32);
        let Some(layer) = self.island.as_ref() else { return };
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };
        let mut pm = Pixmap::new(w, h).expect("island pixmap");
        let held = self.glass.take();
        let backdrop = held.as_ref().map(|glass| glass::Backdrop { glass, at });
        island::draw(&mut pm, &mut self.text, t, &content, backdrop.as_ref());
        self.glass = held;
        blit(canvas, &pm);
        let surface = layer.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        let animating = phase(self.island_since, island::EXPAND_MS) < 1.0
            || self.island_leave_at.is_some();
        if animating {
            surface.frame(qh, FrameCallbackData(surface.clone()));
        }
        if buffer.attach_to(surface).is_ok() {
            layer.commit();
        }
    }

    fn island_click(&mut self, hit: island::Hit, qh: &QueueHandle<Self>) {
        match hit {
            island::Hit::Body => self.toggle_island(qh),
            island::Hit::Quiet => {
                self.theme.dnd = !self.theme.dnd;
                self.theme.save();
                self.draw_island(qh);
                self.sig.clear();
            }
            island::Hit::Notify => {
                self.toggle_centre(qh);
                self.set_island_open(false, false, qh);
            }
        }
    }

    /// Open or close the notification centre.
    fn toggle_centre(&mut self, qh: &QueueHandle<Self>) {
        if self.centre.is_some() {
            self.centre = None;
            self.centre_ready = false;
            self.centre_cursor = None;
            self.centre_hover = None;
            self.centre_geom = None;
            self.fades[PANEL_CENTRE].reset();
            return;
        }
        // Opening it takes the live cards down. They are the same
        // notifications, and having a card and its own list entry on screen at
        // once reads as two of everything.
        self.toasts.clear();
        self.toast_layer = None;
        self.toast_ready = false;
        self.toast_size = (0, 0);
        self.toast_sig.clear();
        self.toast_view.reset();

        let surface = self.compositor.create_surface(qh);
        let layer = self.layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Overlay,
            Some("starx-centre"),
            None,
        );
        // Where the cards come from, so the list appears in the place the
        // things it lists appeared.
        layer.set_anchor(Anchor::TOP | Anchor::RIGHT);
        layer.set_margin(MARGIN, MARGIN, 0, 0);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_exclusive_zone(0);
        let g = centre::layout(
            &self.text,
            &self.history,
            std::time::SystemTime::now(),
            self.screen.map(|(_, h)| h).unwrap_or(800),
        );
        layer.set_size(g.w, g.h);
        layer.commit();
        self.centre_ready = false;
        self.centre = Some(layer);
    }

    fn draw_centre(&mut self, _qh: &QueueHandle<Self>) {
        if self.centre.is_none() || !self.centre_ready {
            return;
        }
        let g = centre::layout(
            &self.text,
            &self.history,
            std::time::SystemTime::now(),
            self.screen.map(|(_, h)| h).unwrap_or(800),
        );
        let (w, h) = (g.w.max(1), g.h.max(1));
        // Before the surface and the pool are borrowed out of self.
        self.ensure_glass();
        let at = self.top_right_at(w);
        self.centre_hover = self.centre_cursor.and_then(|(x, y)| g.hit(x, y));
        let hover = self.centre_hover;
        self.centre_drawn = hover;
        let quiet = self.theme.dnd;
        let accent = self.theme.accent_color();
        let Some(layer) = self.centre.as_ref() else { return };
        // The list changes height as notifications are cleared, so the surface
        // has to be resized before the buffer is made for it.
        layer.set_size(w, h);
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };

        let mut pm = Pixmap::new(w, h).expect("pixmap");
        let held = self.glass.take();
        let backdrop = held.as_ref().map(|glass| glass::Backdrop { glass, at });
        centre::draw(&mut pm, &mut self.text, &g, quiet, accent, hover, backdrop);
        self.glass = held;
        // Through the fade: a highlight that moved is a highlight that eases.
        let now = Instant::now();
        let soft = std::mem::take(&mut self.soft[PANEL_CENTRE]);
        self.fades[PANEL_CENTRE].push(pm, soft, now);
        if let Some(out) = self.fades[PANEL_CENTRE].frame(now) {
            blit(canvas, out);
        }
        self.centre_geom = Some(g);

        let surface = layer.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        if buffer.attach_to(surface).is_ok() {
            layer.commit();
        }
    }

    /// Open or close the calendar.
    fn toggle_calendar(&mut self, qh: &QueueHandle<Self>) {
        if self.cal.is_some() {
            self.cal = None;
            self.cal_ready = false;
            self.cal_cursor = None;
            self.cal_hover = None;
            self.fades[PANEL_CAL].reset();
            return;
        }
        // Opening always starts at this month. Paging is something you do while
        // it is up, not a place it should remember having been left.
        let (y, m, _) = calendar::today();
        self.cal_view = calendar::View { year: y, month: m };

        let surface = self.compositor.create_surface(qh);
        let layer = self.layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Overlay,
            Some("starx-calendar"),
            None,
        );
        // Bottom-anchored and centred, like the menu and the switcher. Above
        // the clock would be nearer the thing that was clicked, but the bar is
        // centred and its width depends on how many windows are open, so
        // "above the clock" is a moving target -- and the glass under every
        // panel here is sampled from `anchored_at`, which knows this one shape.
        layer.set_anchor(Anchor::BOTTOM);
        layer.set_margin(0, 0, (render::H as i32) + MARGIN * 2, 0);
        layer.set_size(calendar::W as u32, calendar::H as u32);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_exclusive_zone(0);
        layer.commit();
        self.cal_ready = false;
        self.cal = Some(layer);
    }

    fn draw_calendar(&mut self, _qh: &QueueHandle<Self>) {
        if self.cal.is_none() || !self.cal_ready {
            return;
        }
        let (w, h) = (calendar::W as u32, calendar::H as u32);
        self.ensure_glass();
        let at = self.anchored_at(w, h, render::H as i32 + MARGIN * 2);
        self.cal_hover = self.cal_cursor.and_then(|(x, y)| calendar::hit(x, y));
        let hover = self.cal_hover;
        self.cal_drawn = hover;
        let view = self.cal_view;
        let now = calendar::today();
        let accent = self.theme.accent_color();
        let Some(layer) = self.cal.as_ref() else { return };
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };
        let mut pm = Pixmap::new(w, h).expect("pixmap");
        let held = self.glass.take();
        let backdrop = held.as_ref().map(|glass| glass::Backdrop { glass, at });
        calendar::draw(&mut pm, &mut self.text, view, now, accent, hover, backdrop);
        self.glass = held;
        let tick = Instant::now();
        let soft = std::mem::take(&mut self.soft[PANEL_CAL]);
        self.fades[PANEL_CAL].push(pm, soft, tick);
        if let Some(out) = self.fades[PANEL_CAL].frame(tick) {
            blit(canvas, out);
        }

        let surface = layer.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        if buffer.attach_to(surface).is_ok() {
            layer.commit();
        }
    }

    /// Act on a click inside the calendar.
    fn calendar_click(&mut self, hit: calendar::Hit, qh: &QueueHandle<Self>) {
        match hit {
            calendar::Hit::Prev => self.cal_view = self.cal_view.shift(-1),
            calendar::Hit::Next => self.cal_view = self.cal_view.shift(1),
            calendar::Hit::Today => {
                let (y, m, _) = calendar::today();
                self.cal_view = calendar::View { year: y, month: m };
            }
            calendar::Hit::Settings => {
                // What clicking the clock used to do, kept as the thing it
                // always should have been: a way out of the calendar rather
                // than the only thing the clock could do.
                self.toggle_calendar(qh);
                self.page = settings::Page::DateTime;
                self.toggle_settings(qh);
                return;
            }
        }
        self.draw_calendar(qh);
    }

    /// Act on a click inside the notification centre.
    fn centre_click(&mut self, hit: centre::Hit, qh: &QueueHandle<Self>) {
        match hit {
            centre::Hit::Close => self.toggle_centre(qh),
            centre::Hit::Quiet => {
                self.theme.dnd = !self.theme.dnd;
                self.theme.save();
                self.draw_centre(qh);
            }
            centre::Hit::Clear => {
                self.history.clear();
                save_history(&self.history);
                self.draw_centre(qh);
            }
            // Clicking one is how you get rid of it, the same gesture as
            // clicking a live card.
            centre::Hit::Item(id) => {
                self.history.retain(|t| t.id != id);
                save_history(&self.history);
                self.draw_centre(qh);
            }
        }
    }

    /// Open or close the assistant panel.
    fn toggle_assistant(&mut self, qh: &QueueHandle<Self>) {
        if self.assistant.is_some() {
            // Dropped at once; the compositor plays the exit from the last
            // picture it had (see the menu). It used to note a closing time and
            // wait for something to act on it, and nothing ever did, so the
            // panel could be asked to close for ever.
            self.assistant = None;
            self.assistant_ready = false;
            self.assistant_cursor = None;
            self.assistant_hover = None;
            self.fades[PANEL_ASSISTANT].reset();
            return;
        }

        // Start the model now, not at boot.
        //
        // It held 126 MB of an idle desktop -- a fifth of everything in use --
        // for a panel most sessions never open. `--no-block` because loading
        // the weights takes seconds and this is on the path that puts a window
        // on screen; the panel comes up straight away and the first answer
        // waits instead. Started every time and not just the first: systemd
        // treats a start of a running unit as a no-op, so there is nothing to
        // remember and nothing to get wrong.
        //
        // `sudo -n` for the same reason the power buttons use it -- the unit
        // is a system one and the shell is not root. If it fails, the panel
        // still opens and says it cannot reach a model, which is the same
        // thing it says on a machine that never had one.
        let _ = std::process::Command::new("sudo")
            .args(["-n", "systemctl", "--no-block", "start", "starx-model.service"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();

        let surface = self.compositor.create_surface(qh);
        let panel = self.layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Overlay,
            Some("starx-assistant"),
            None,
        );
        panel.set_size(assistant::W as u32, assistant::H as u32);
        // It is typed into, so it needs the keyboard for as long as it is up.
        panel.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        panel.set_exclusive_zone(0);
        panel.commit();
        self.assistant_ready = false;
        // So a click it asks for is clamped to a screen that exists rather
        // than to the guess the panel was built with.
        if let Some(screen) = self.screen {
            self.assistant_state.screen = screen;
        }
        self.assistant = Some(panel);
    }

    fn draw_assistant(&mut self, _qh: &QueueHandle<Self>) {
        if self.assistant.is_none() || !self.assistant_ready {
            return;
        }
        let (w, h) = (assistant::W as u32, assistant::H as u32);
        // Before the surface and the pool are borrowed out of self.
        self.ensure_glass();
        let at = self.centred_at(w, h);
        let Some(panel) = self.assistant.as_ref() else { return };
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };

        let mut pm = Pixmap::new(w, h).expect("pixmap");
        let held = self.glass.take();
        let backdrop = held.as_ref().map(|glass| glass::Backdrop { glass, at });
        assistant::draw(
            &mut pm,
            &mut self.text,
            &self.assistant_state,
            &settings::Theme::load(),
            self.assistant_hover,
            backdrop,
        );
        self.glass = held;
        // Only a hover changing fades; letters and streamed answers cut.
        let now = Instant::now();
        let soft = std::mem::take(&mut self.soft[PANEL_ASSISTANT]);
        self.fades[PANEL_ASSISTANT].push(pm, soft, now);
        if let Some(out) = self.fades[PANEL_ASSISTANT].frame(now) {
            blit(canvas, out);
        }

        let surface = panel.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        // While an answer is arriving, ask for another frame. The tokens come
        // in on a channel rather than as Wayland events, so without this the
        // panel would sit still until something else happened to wake it.
        if self.assistant_state.busy() {
            surface.frame(_qh, FrameCallbackData(surface.clone()));
        }
        if let Err(e) = buffer.attach_to(surface) {
            eprintln!("[shell] assistant attach: {e}");
            return;
        }
        surface.commit();
    }

    /// Open or close the settings panel.
    fn toggle_settings(&mut self, qh: &QueueHandle<Self>) {
        if self.settings.is_some() {
            // Dropped at once; the compositor plays the exit from the last
            // picture it had (see the menu).
            self.settings = None;
            self.settings_ready = false;
            self.settings_cursor = None;
            self.settings_hover = None;
            self.fades[PANEL_SETTINGS].reset();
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
        self.settings = Some(panel);
    }

    fn draw_settings(&mut self, _qh: &QueueHandle<Self>) {
        if self.settings.is_none() || !self.settings_ready {
            return;
        }
        let (w, h) = (settings::W as u32, settings::H as u32);
        // Before the surface and the pool are borrowed out of self.
        self.ensure_glass();
        let at = self.centred_at(w, h);
        let Some(panel) = self.settings.as_ref() else { return };
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };

        // The panel prints this verbatim. Refresh belongs on the same line as
        // the resolution: they describe one mode, not two facts.
        let display = match (self.screen, self.refresh) {
            (Some((w, h)), Some(mhz)) if mhz > 0 => {
                format!("{w} x {h} at {:.1} Hz", mhz as f32 / 1000.0)
            }
            (Some((w, h)), _) => format!("{w} x {h}"),
            (None, _) => "unknown".to_string(),
        };
        let mut pm = Pixmap::new(w, h).expect("pixmap");
        let held = self.glass.take();
        let backdrop = held.as_ref().map(|glass| glass::Backdrop { glass, at });
        settings::draw(
            &mut pm,
            &mut self.text,
            self.page,
            &self.sysinfo,
            &self.theme,
            &display,
            self.settings_hover,
            backdrop,
        );
        self.glass = held;

        // Through the fade: hovers ease, a toggle or a page change crossfades.
        let now = Instant::now();
        let soft = std::mem::take(&mut self.soft[PANEL_SETTINGS]);
        self.fades[PANEL_SETTINGS].push(pm, soft, now);
        if let Some(out) = self.fades[PANEL_SETTINGS].frame(now) {
            blit(canvas, out);
        }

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
            settings::Hit::Mode(i) => {
                // The compositor owns the connector, so it does the mode set.
                // Nothing is written down here: the screen either changes or it
                // does not, and the panel reads the size back off the output
                // like everything else does. A remembered resolution that the
                // next display cannot do is a machine that boots to nothing.
                let Some(m) = settings::display_modes().get(i).cloned() else { return };
                if let Some(c) = self.ctl.as_ref() {
                    if let Err(e) = c.send(format!("mode {m}").as_bytes()) {
                        eprintln!("[shell] could not ask for {m}: {e}");
                    }
                }
            }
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
            settings::Hit::Wallpaper(i) => {
                if i < settings::WALLPAPERS.len() {
                    self.theme.wallpaper = i;
                    self.theme.save();
                    // The compositor draws it, so it has to be told. By name
                    // rather than by number: the two lists are kept in step by
                    // hand, and a name that has gone away is refused where a
                    // number that has moved is obeyed.
                    let name = self.theme.wallpaper_key();
                    if let Some(c) = self.ctl.as_ref() {
                        if let Err(e) = c.send(format!("wallpaper {name}").as_bytes()) {
                            eprintln!("[shell] control send failed: {e}");
                        }
                    }
                }
            }
            settings::Hit::ClockFormat => {
                self.theme.clock24 = !self.theme.clock24;
                self.theme.save();
                self.sig.clear();
            }
            // The three below change the system rather than this shell, so
            // each drops the cached reading: the panel redraws immediately
            // afterwards, and showing the old value for up to a second reads
            // as the click having missed.
            settings::Hit::Volume(pct) => {
                settings::set_volume(pct);
                settings::invalidate();
                self.sig.clear();
            }
            settings::Hit::Mute => {
                settings::toggle_mute();
                settings::invalidate();
                self.sig.clear();
            }
            settings::Hit::Ntp => {
                settings::set_ntp(!settings::network_time_on());
                settings::invalidate();
                self.sig.clear();
            }
            settings::Hit::Zone(i) => {
                if let Some(z) = settings::ZONES.get(i) {
                    settings::set_zone(z);
                    settings::invalidate();
                    self.sig.clear();
                }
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
                self.launch_pin(i);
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
            // These change what the menu shows and leave it open.
            menu::Hit::AllApps => {
                self.menu_all = true;
                self.menu_kbd = false;
                self.sel = 0;
                self.scroll = 0;
                self.draw_menu(qh);
            }
            menu::Hit::Back => {
                self.menu_all = false;
                self.sel = 0;
                self.scroll = 0;
                self.draw_menu(qh);
            }
            menu::Hit::Clear => {
                self.query.clear();
                self.sel = 0;
                self.scroll = 0;
                self.draw_menu(qh);
            }
            // The field highlights under the pointer and clicking it does
            // nothing: the keyboard is already on it.
            menu::Hit::Search => {}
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
            menu::Hit::Sleep => {
                // Through the compositor like the other two, and for a reason
                // of its own: nested, "suspend" would put the machine hosting
                // the development session to sleep. Only the compositor knows
                // which it is.
                if let Some(ctl) = self.ctl.as_ref() {
                    let _ = ctl.send(b"suspend");
                }
                self.toggle_menu(qh);
            }
            menu::Hit::Lock => {
                // Closes the menu and asks for the lock, in that order. The
                // lock screen takes the whole output, and a layer surface left
                // open underneath it is a surface still holding keyboard focus.
                self.toggle_menu(qh);
                self.pending_lock = true;
            }
            menu::Hit::Restart => {
                // Through the compositor for the same reason as power: only it
                // knows whether Starx owns this machine or is a window inside
                // somebody else's desktop, and rebooting in the second case
                // would take the host down with it.
                if let Some(ctl) = self.ctl.as_ref() {
                    let _ = ctl.send(b"restart");
                }
                self.toggle_menu(qh);
            }
        }
    }

    /// Run the i-th pinned tile.
    fn launch_pin(&self, i: usize) {
        let Some(pin) = self.menu_pins.get(i) else { return };
        if pin.argv.is_empty() || pin.argv[0].is_empty() {
            return;
        }
        let args: Vec<&str> = pin.argv[1..].iter().map(String::as_str).collect();
        if pin.terminal {
            // Something that expects a terminal needs one, the same way the
            // application list launches it.
            let mut wrapped = vec!["-T", "Terminal", "-e", &pin.argv[0]];
            wrapped.extend_from_slice(&args);
            self.run("foot", &wrapped);
        } else {
            self.run(&pin.argv[0], &args);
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
        // On the home page the selection is a pinned tile, or -- past the end
        // of those -- a suggested file.
        if menu::Mode::of(&self.query, self.menu_all) == menu::Mode::Home {
            let pins = self.menu_pins.len().min(self.geom.pins());
            if self.sel < pins {
                self.launch_pin(self.sel);
                self.toggle_menu(qh);
            } else if let Some(path) = self.recents.get(self.sel - pins).map(|r| r.path.clone()) {
                self.open_path(&path);
                self.toggle_menu(qh);
            }
            return;
        }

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

    /// What the pointer is over in the menu, as of now.
    ///
    /// Split out of `draw_menu` so that a motion can ask the question without
    /// painting the answer.
    fn menu_hover_now(&self) -> Option<menu::Hit> {
        let g = self.geom;
        let mode = menu::Mode::of(&self.query, self.menu_all);
        let hits = apps::filter(&self.apps, &self.query);
        let shown = g.rows().min(hits.len().saturating_sub(self.scroll));
        let pins = self.menu_pins.len().min(g.pins());
        let recents = self.recents.len().min(g.recents());
        self.menu_cursor.and_then(|(x, y)| {
            menu::hit(&g, x, y, mode, shown, pins, self.places.len(), recents)
        })
    }

    /// Paint the menu: the glass is cached, everything that moves is drawn over
    /// a copy of it. See `menu::View`.
    ///
    /// Arriving and leaving are not done here. The compositor does both, from
    /// the finished picture, on its own clock -- this used to rasterise the
    /// whole menu for every frame of its own animation, and on a machine that
    /// draws in software the menu arrived in two jerks.
    fn draw_menu(&mut self, qh: &QueueHandle<Self>) {
        // A finished rescan lands here, between frames, rather than in the
        // middle of laying the menu out.
        self.poll_scan();

        if self.menu.is_none() || !self.menu_ready {
            return;
        }
        let (w, h) = (self.geom.w.ceil() as u32, self.geom.h.ceil() as u32);

        // Before the surface is borrowed out of self, and before the pool is:
        // both hold a piece of self for the rest of the frame.
        self.ensure_glass();
        let menu_at = self.anchored_at(w, h, render::H as i32 + MARGIN * 2);
        let Some(menu) = self.menu.as_ref() else { return };

        // The same question the motion path asks, asked the one way -- and
        // asked before the buffer is taken, because create_buffer borrows the
        // pool out of self for as long as the canvas lives and this needs all
        // of self to answer.
        let hover = self.menu_hover_now();
        self.menu_hover = hover;

        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };

        let g = self.geom;
        let hits = apps::filter(&self.apps, &self.query);
        let recents = self.recents.len().min(g.recents());
        let (clock, date) = sys::clock(self.theme.clock24);
        self.menu_clock = menu::no_seconds(&clock);
        let user = sys::user_name();

        let held = self.glass.take();
        let backdrop = held
            .as_ref()
            .map(|glass| glass::Backdrop { glass, at: menu_at });
        let ctx = menu::Ctx {
            g: &g,
            user: &user,
            greeting: sys::greeting(),
            clock: &clock,
            date: &date,
            query: &self.query,
            all: self.menu_all,
            results: &hits,
            scroll: self.scroll,
            sel: self.sel,
            kbd: self.menu_kbd,
            pins: &self.menu_pins[..self.menu_pins.len().min(g.pins())],
            places: &self.places,
            recents: &self.recents[..recents],
            accent: self.theme.accent_color(),
            hover,
            pressed: self.menu_press,
            backdrop,
            glass_gen: self.glass_gen,
        };
        let began = Instant::now();
        self.menu_view
            .paint(&ctx, &mut self.text, &mut self.icon_cache, began);
        self.glass = held;
        blit(canvas, self.menu_view.pixmap());
        if std::env::var_os("STARX_FPS").is_some() {
            // Where a menu frame goes, for tuning: the cost of the paint and
            // the copy, on whatever machine this is running on.
            eprintln!("[shell] menu frame {:.1} ms", began.elapsed().as_secs_f64() * 1000.0);
        }

        let surface = menu.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        if buffer.attach_to(surface).is_ok() {
            menu.commit();
        }
        let _ = qh;
    }

    /// Take what the notification service has received, retire whatever has
    /// run out of time, and put the card stack on screen or take it off.
    ///
    /// Give freed memory back to the kernel.
    ///
    /// Every panel this shell draws allocates a `Pixmap` the size of its
    /// surface, fills it, hands the pixels over and drops it. The bar does
    /// that once a second for the clock; the menu, the settings panel and the
    /// assistant are megabytes each. All of it is freed correctly -- and none
    /// of it goes back to the kernel, because glibc keeps freed chunks in its
    /// arena to hand out again. That is the right default for a program that
    /// will ask again in a microsecond, and the wrong one for a desktop
    /// component that has just closed a panel and will sit still for an hour.
    ///
    /// So: on the frame where nothing changed, and no more than once every
    /// few seconds, ask glibc to release what it is holding. It walks the
    /// free list and madvises the pages away -- tens of microseconds, on a
    /// frame that was not going to draw anything anyway.
    fn trim_heap(&mut self) {
        const EVERY: std::time::Duration = std::time::Duration::from_secs(5);
        if self.last_trim.elapsed() < EVERY {
            return;
        }
        self.last_trim = Instant::now();
        // Only glibc has it. musl frees eagerly and has nothing to trim.
        #[cfg(target_env = "gnu")]
        unsafe {
            libc::malloc_trim(0);
        }
    }

    /// Throw the shared-memory pool away when it has grown out of proportion.
    ///
    /// Every surface this shell draws comes out of one `SlotPool`, and that
    /// pool only ever grows: its allocator takes the first free run big enough
    /// and, when none is, resizes to *at least double*. Nothing ever gives the
    /// memory back.
    ///
    /// Measured on an idle desktop it had reached **80 MB** -- more than half
    /// of the shell's 123 MB, for a bar that is 1280x48. It gets there by
    /// fragmentation rather than by any single big buffer: the bar is only as
    /// wide as its contents, so every window title that opens or closes, and
    /// every clock string a pixel wider than the last, asks for a size that
    /// fits no existing hole.
    ///
    /// Recreating the pool is the only way to shrink it -- SCTK's `resize`
    /// grows and does not shrink. Safe here because this runs at the top of a
    /// frame, before anything is drawn: buffers still held by the compositor
    /// keep their own mapping alive until it releases them, so the pixels on
    /// screen do not change. The next `create_buffer` starts from an empty
    /// pool, which is the point.
    fn reclaim_pool(&mut self) {
        /// Comfortably above what is actually needed -- a full-screen lock
        /// surface is 4 MB at 1280x800, and three of those with room to spare
        /// is still a fraction of what this replaces. High enough that a busy
        /// session does not churn the pool, low enough to matter.
        const CEILING: usize = 16 * 1024 * 1024;
        if self.pool.len() < CEILING {
            return;
        }
        // Not while locked. The lock screen is a full-screen surface: a few of
        // its four-megabyte buffers outstanding are over the ceiling by
        // themselves, and starting a new pool every frame to "reclaim" memory
        // that is genuinely in use was most of why a locked screen drew at six
        // frames a second.
        if self.lock.is_some() {
            return;
        }
        // Only when the bar is the only thing drawn.
        //
        // Dropping the pool destroys every `wl_buffer` made from it, and the
        // menu, the two panels and the toast stack each hold one on a surface
        // this function does not repaint -- they draw on their own events, not
        // on the bar's frame. Clearing `self.sig` below forces the *bar* to
        // paint again from the new pool and does nothing for them, so a panel
        // left open across a reclaim would be showing a buffer that no longer
        // exists. `wl_shm` says the mapping outlives the pool, but it says
        // nothing that makes a destroyed buffer safe to leave attached.
        //
        // Nothing is lost by waiting. The pool grows through the bar
        // repainting, and the bar is what is left when these are closed, so
        // the next frame after that does the reclaim.
        if self.menu.is_some()
            || self.settings.is_some()
            || self.assistant.is_some()
            || !self.toasts.is_empty()
        {
            return;
        }
        let start = 600 * render::H as usize * 4;
        match SlotPool::new(start, &self.shm) {
            Ok(fresh) => {
                eprintln!(
                    "[shell] shm pool had grown to {} MB; started a new one",
                    self.pool.len() / (1024 * 1024)
                );
                self.pool = fresh;
                // The bar's "this is what I last drew" signature described a
                // buffer out of the pool that has just gone. Empty it, so the
                // frame this call is the start of paints from scratch instead
                // of deciding nothing has changed and skipping. The guard
                // above is what makes this the only surface that needs it.
                self.sig.clear();
            }
            // Nothing to do about it and nothing worth crashing over: the old
            // pool is still perfectly usable, just large.
            Err(e) => eprintln!("[shell] could not start a new shm pool: {e}"),
        }
    }

    /// Called before `draw` decides whether anything changed, because toasts
    /// are their own surface: the bar's signature says nothing about them, and
    /// a frame the bar skips is still a frame a notification has to appear in.
    fn poll_toasts(&mut self, qh: &QueueHandle<Self>) {
        // Notifications arrive on zbus's thread; this is the only point where
        // they cross into the shell.
        // Taken out of `self.notify` first and acted on after: drawing the
        // centre needs all of self, and the borrow of the service would still
        // be alive inside the `if let`.
        let (arrived, closed) = match self.notify.as_ref() {
            Some(n) => (n.drain(), n.closed()),
            None => (Vec::new(), Vec::new()),
        };
        // The centre keeps everything; the screen may keep none of it. Recorded
        // before the switch is consulted, because Do Not Disturb suppresses the
        // interruption and not the notification -- one that threw them away
        // would be a switch nobody could leave on.
        if !arrived.is_empty() {
            self.history.extend(arrived.iter().cloned());
            if self.history.len() > centre::KEEP {
                let drop = self.history.len() - centre::KEEP;
                self.history.drain(..drop);
            }
            // Kept in a file as well, for the shell that replaces this one.
            save_history(&self.history);
            // No card while the centre is open: it is already the same
            // notification, in the same corner of the screen, and two of them
            // would be one on top of the other. The panel redraws instead, so
            // the new one appears at the top of the list as it arrives.
            // Nor while the overview is up; see the `overview` message.
            if !self.theme.dnd && self.centre.is_none() && !self.over {
                self.toasts.extend(arrived);
            }
            if self.centre.is_some() {
                self.draw_centre(qh);
            }
        }
        if !closed.is_empty() {
            self.toasts.retain(|t| !closed.contains(&t.id));
        }
        let now = Instant::now();
        self.toasts.retain(|t| t.expires > now);

        // Ids, not contents: a notification's text never changes once posted,
        // so the list of ids is the whole of what the stack can look like.
        let ids: Vec<u32> = self.toasts.iter().map(|t| t.id).collect();
        if ids == self.toast_sig {
            // Nothing new on the list, but the cards already up may still be
            // arriving, leaving or sliding into the gap one left behind.
            if self.toast_layer.is_some()
                && self.toast_ready
                && self.toast_view.animating(now)
                && self.paced(PACE_TOASTS, now)
            {
                self.draw_toasts();
            }
            return;
        }
        self.toast_sig = ids;

        if self.toasts.is_empty() {
            // Dropping the surface is what closes it. A hidden layer surface
            // would go on covering the top-right corner of the desktop. The last
            // card's exit is the compositor's: it makes it from the surface's
            // last picture, so there is nothing for the shell to animate here.
            self.toast_layer = None;
            self.toast_ready = false;
            self.toast_size = (0, 0);
            self.toast_view.reset();
            return;
        }

        if self.toast_layer.is_none() {
            let surface = self.compositor.create_surface(qh);
            let layer = self.layer_shell.create_layer_surface(
                qh,
                surface,
                Layer::Overlay,
                Some("starx-notify"),
                None,
            );
            layer.set_anchor(Anchor::TOP | Anchor::RIGHT);
            layer.set_margin(MARGIN, MARGIN, 0, 0);
            // Never takes the keyboard: a notification arriving while you are
            // typing must not be where the next keystroke goes.
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            // No exclusive zone either — toasts float over windows rather than
            // shrinking them for the few seconds they are up.
            layer.set_exclusive_zone(0);
            let stack = toast::layout(&self.text, &self.toasts);
            // The cards on a new surface are not animated one by one: the
            // compositor brings the whole surface in.
            self.toast_view.reset();
            self.toast_view.sync(&stack, now, true);
            self.toast_size = (stack.w, stack.h);
            layer.set_size(stack.w, stack.h);
            layer.commit();
            self.toast_layer = Some(layer);
            // The first paint waits for the configure: there is nothing to
            // attach a buffer to until the compositor has sized the surface.
            return;
        }
        // The surface is already up. A card that is new arrives, one that has
        // come off the list leaves, and the rest slide into place.
        let stack = toast::layout(&self.text, &self.toasts);
        self.toast_view.sync(&stack, now, !self.toast_ready);
        self.draw_toasts();
    }

    /// Paint the card stack.
    fn draw_toasts(&mut self) {
        if self.toast_layer.is_none() || !self.toast_ready || self.toasts.is_empty() {
            return;
        }
        let now = Instant::now();
        self.toast_view.prune(now);
        // Before the surface and the pool are borrowed out of self.
        self.ensure_glass();
        let Some(layer) = self.toast_layer.as_ref() else { return };
        // The surface grows at once, because a card that has arrived needs the
        // room, and shrinks only when everything has stopped moving, because a
        // card sliding up into a gap is still using the room it is leaving.
        let (sw, sh) = self.toast_view.size(now);
        let want = if sh > self.toast_size.1 || !self.toast_view.animating(now) {
            (sw, sh)
        } else {
            self.toast_size
        };
        if want != self.toast_size {
            self.toast_size = want;
            layer.set_size(want.0, want.1);
        }
        let (w, h) = (want.0.max(1), want.1.max(1));
        let at = self.top_right_at(w);
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };

        let mut pm = Pixmap::new(w, h).expect("pixmap");
        let held = self.glass.take();
        let backdrop = held.as_ref().map(|glass| glass::Backdrop { glass, at });
        self.toast_view.draw(&mut pm, &mut self.text, self.theme.accent_color(), backdrop, now);
        self.glass = held;
        blit(canvas, &pm);

        let surface = layer.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        if buffer.attach_to(surface).is_ok() {
            layer.commit();
        }
    }

    /// Whether something is up that a person is using or that must not be cut
    /// off: a lock (above all -- the session stays locked if its shell goes), a
    /// panel, a card, a button held down. A change of shell version waits until
    /// this is false.
    fn is_busy(&self) -> bool {
        self.lock.is_some()
            || !self.lock_surfaces.is_empty()
            || self.pending_lock
            || self.menu.is_some()
            || self.settings.is_some()
            || self.assistant.is_some()
            || self.assistant_state.busy()
            || self.switcher.is_some()
            || self.centre.is_some()
            || self.cal.is_some()
            || self.island_open
            || self.pending_settings
            || self.pending_assistant
            || self.pending_centre
            || self.pending_island
            || self.pending_switcher.is_some()
            || !self.toasts.is_empty()
            || self.bar_press.is_some()
            || self.over
    }

    fn draw(&mut self, qh: &QueueHandle<Self>) {
        // Stats are polled, not pushed; once a second is plenty.
        if self.last_stats.elapsed().as_millis() >= 1000 {
            self.stats.refresh();
            self.stats.refresh_volume();
            self.last_stats = Instant::now();
        }

        self.reclaim_pool();
        self.poll_focus();
        self.poll_toasts(qh);
        // Tell the keeper whether anything a person is using is up, so a new
        // version of this shell waits for a quiet moment. After the control
        // socket has been read, so a lock that has just been asked for counts.
        handover::busy(self.is_busy());
        if self.assistant_state.turns.len() != self.chat_saved {
            save_chat(&self.assistant_state.turns);
            self.chat_saved = self.assistant_state.turns.len();
        }
        if std::mem::take(&mut self.pending_settings) {
            self.toggle_settings(qh);
        }
        if std::mem::take(&mut self.pending_assistant) {
            self.toggle_assistant(qh);
        }
        if let Some(next) = std::mem::take(&mut self.pending_switcher) {
            self.set_switcher(next, qh);
        }
        if std::mem::take(&mut self.pending_centre) {
            self.toggle_centre(qh);
        }
        if std::mem::take(&mut self.pending_island) {
            self.toggle_island(qh);
        }
        if std::mem::take(&mut self.pending_lock) {
            self.begin_lock(qh);
        }
        if self.lock.is_some() {
            // While locked this is the only thing drawn. Returning here rather
            // than drawing the bar first is the point: the bar lists the
            // windows that are open, which is session information, and the
            // lock surface covering it is not a reason to have painted it.
            self.draw_lock(qh);
            return;
        }

        // The menu repaints while something in it is moving -- a hover easing
        // in, the selection sliding, a list scrolling -- and when the minute
        // changes. Arriving and leaving are the compositor's.
        if self.menu.is_some() {
            let now = Instant::now();
            let minute = self.menu_clock != menu::no_seconds(&sys::clock(self.theme.clock24).0);
            if minute || (self.menu_view.animating(now) && self.paced(PACE_MENU, now)) {
                self.draw_menu(qh);
            }
        }

        // The Alt+Tab card repaints while its highlight is in flight, and not
        // otherwise: a card that is sitting on a tile costs nothing.
        if self.switcher.is_some() {
            let now = Instant::now();
            if self.switcher_view.animating(now) && self.paced(PACE_SWITCHER, now) {
                self.draw_switcher(qh);
            }
        }

        // The panels that fade between pictures: show the next step of the
        // blend. Presented, not painted -- both pictures already exist.
        {
            let now = Instant::now();
            if self.fades.iter().any(|f| f.animating(now)) && self.paced(PACE_PANELS, now) {
                let [settings, assistant, centre, cal] = &mut self.fades;
                present_fade(&mut self.pool, self.settings.as_ref(), self.settings_ready, settings, now);
                present_fade(&mut self.pool, self.assistant.as_ref(), self.assistant_ready, assistant, now);
                present_fade(&mut self.pool, self.centre.as_ref(), self.centre_ready, centre, now);
                present_fade(&mut self.pool, self.cal.as_ref(), self.cal_ready, cal, now);
            }
        }

        // Island: create on first draw so DRM and winit both get it.
        self.ensure_island(qh);
        if let Some(left) = self.island_leave_at {
            if !self.island_pinned
                && self.island_open
                && phase(left, island::HOVER_GRACE_MS) >= 1.0
            {
                self.island_leave_at = None;
                self.set_island_open(false, false, qh);
            }
        }
        if self.island.is_some()
            && (phase(self.island_since, island::EXPAND_MS) < 1.0
                || self.island_leave_at.is_some()
                || self.island_open)
        {
            self.draw_island(qh);
        }

        let (clock, date) = sys::clock(self.theme.clock24);

        // The protocol lists toplevels but says nothing about focus, so the
        // compositor reports it separately over the control socket.
        // Windows of an app that has a launcher on the bar (Firefox) are shown by that launcher glowing, not by a chip.
        let mut lit: Vec<render::Lit> = Vec::new();
        let mut lit_ids: Vec<(usize, String)> = Vec::new();
        let now = Instant::now();
        let wins: Vec<WinEntry> = self
            .toplevels
            .toplevels()
            .iter()
            .filter_map(|t| self.toplevels.info(t))
            .filter(|i| match render::launcher_for_app(&i.app_id) {
                Some(l) => {
                    let focused = !self.focused.is_empty() && i.identifier == self.focused;
                    let here = !self.elsewhere.contains(&i.identifier);
                    match lit.iter_mut().find(|g| g.launcher == l) {
                        Some(g) => {
                            // several windows of one app: lit if any is here, focused if any is focused
                            g.focused |= focused;
                            g.here |= here;
                            if focused { if let Some(e) = lit_ids.iter_mut().find(|e| e.0 == l) { e.1 = i.identifier.clone(); } }
                        }
                        None => {
                            lit.push(render::Lit { launcher: l, focused, here });
                            lit_ids.push((l, i.identifier.clone()));
                        }
                    }
                    false
                }
                None => true,
            })
            .map(|i| {
                WinEntry::new(
                    apps::display_name(&i.app_id, &i.title),
                    i.identifier.clone(),
                    !self.focused.is_empty() && i.identifier == self.focused,
                    !self.elsewhere.contains(&i.identifier),
                )
            })
            .filter(|w| !w.title.is_empty())
            .collect();

        // The chips as they are drawn: the windows there are, and the ones that
        // have just gone, finishing leaving. A leaving chip names no window, so
        // clicking it does nothing.
        let wins = self.reconcile_chips(wins, now);
        self.win_ids = wins
            .iter()
            .map(|w| if w.leaving { String::new() } else { w.id.clone() })
            .collect();
        self.lit_ids = lit_ids;

        // Decide whether to draw before doing anything expensive.
        //
        // Layout::compute measures every label with fontdue, and it used to run
        // above this check — so the bar measured its own text sixty times a
        // second in order to conclude it had nothing to redraw. Idle cost was
        // a fifth of a core. The signature is built from the raw values
        // instead, which is a handful of string compares.
        let titles: Vec<&str> = wins.iter().map(|w| w.title.as_str()).collect();
        // In the signature with the titles: a window moving to another
        // workspace changes how its chip is drawn and nothing else, so without
        // this the chip stays bright until something else forces a repaint.
        let away: Vec<bool> = wins.iter().map(|w| w.here).collect();
        let sig = format!(
            "{clock}|{date}|{:?}|{}|{:?}|{:?}|{}|{:?}|{}|{:?}",
            // Whose desktop is on screen (Starx Lite): a switch changes the
            // chip's text and nothing else the bar draws.
            self.desk_name,
            // Both loads, quantised to the pixel heights their rails
            // are drawn at. This used to be `cpu_label()` alone, from
            // when the bar said "CPU 4%" and nothing else about the
            // machine; the memory rail would then have moved without
            // anything repainting it, and stayed wrong until the clock
            // ticked. The numbers beside the rails are in it too --
            // "0.6G" changes in steps a rail height cannot see.
            format!(
                "{} {} {} {}",
                (self.stats.cpu_frac() * render::METER_H) as i32,
                (self.stats.mem_frac() * render::METER_H) as i32,
                self.stats.cpu_value(),
                self.stats.mem_value(),
            ),
            // A cable going in or a radio dropping changes one glyph and
            // nothing else the bar draws, so without this the chip would keep
            // saying "offline" until the clock next ticked -- which is the
            // one second in which somebody is actually watching it.
            self.stats.link,
            titles,
            self.focused,
            // `away` is here because a workspace switch changes nothing else
            // the bar draws -- not the clock, not the titles, not the focus.
            // Without it the dimmed chips would stay as they were until the
            // clock happened to tick.
            away,
            // The bar stands on the wallpaper now, so which wallpaper is on is
            // something the bar draws. Without this, picking a new one in
            // Settings left the old one showing through the glass until the
            // clock ticked.
            self.theme.wallpaper,
            // An open app is drawn as its launcher glowing, which nothing above covers.
            lit,
        );
        // Hover is not in the signature: it is derived from the layout, which
        // is what this is trying to avoid computing. But "did the cursor
        // move" is not the right question either, and asking it was
        // expensive: every pixel of pointer travel repainted the whole bar,
        // so crossing it once cost tens of full software rasters that each
        // drew the same picture. The question is whether the pointer is over
        // a different *target* now, and last frame's layout answers that in a
        // few rect compares -- no text measured, nothing drawn.
        let want = self
            .cursor
            .and_then(|(x, y)| self.last_layout.as_ref().and_then(|l| l.hit(x, y)));
        let hover_moved = self.last_layout.is_none() || want != self.hover;
        // Nothing changed, or nothing but a spring is moving and a frame has
        // not yet gone by since the last time it was painted.
        if sig == self.sig
            && !hover_moved
            && (!self.bar_animating(now) || !self.paced(PACE_BAR, now))
        {
            // The compositor may be waiting on the last chip position.
            if let Some(m) = self.chips_pending.take() {
                if self.chips_sent_at.elapsed() >= std::time::Duration::from_millis(40) {
                    self.flush_chips(m, now);
                } else {
                    self.chips_pending = Some(m);
                }
            }
            self.trim_heap();
            // Nothing visible changed — keep the callback chain alive without
            // repainting, so the clock still ticks next second.
            let s = self.layer.wl_surface();
            s.frame(qh, FrameCallbackData(s.clone()));
            self.layer.commit();
            return;
        }
        self.sig = sig;

        let desk = self.desk_name.as_deref();
        let mut layout = Layout::compute(
            &self.text,
            &self.stats,
            &clock,
            &date,
            &wins,
            self.screen.map(|(w, _)| w as f32).unwrap_or(f32::MAX)
                - render::desk_width(&self.text, desk),
        )
        .with_desktop(&self.text, desk);

        // As wide as the output, whatever is in it.
        //
        // It used to ask for exactly the width its contents needed. That made
        // every change of contents a resize: a frame where a statistic was
        // not ready yet computed a narrower bar, the compositor moved and
        // resized the surface to match, and what was on screen for that frame
        // was half a bar with the wallpaper showing through the rest and the
        // icons still sitting where the wider one had been.
        //
        // That paragraph was here, describing a fix, above a line that asked
        // for the width of the contents. The contents change width constantly
        // -- the clock is the widest thing on the bar and its digits are not
        // all the same width -- so the bar asked to be resized about once a
        // second for as long as the desktop was up. Every one of those moves
        // a surface's geometry under a damage tracker, and what came out had
        // bands of bare ground in the bar's own rows: eleven frames in
        // twenty-four, measured through VirtualBox on 2026-08-31. A surface
        // that never changes size cannot do that.
        let want_w = self
            .screen
            .map(|(w, _)| w as u32)
            .unwrap_or(layout.width.ceil() as u32);
        let (ask, paint_w) = resize(want_w, self.width, self.requested_w);
        if let Some(w) = ask {
            self.requested_w = w;
            self.layer.set_size(w, self.height);
            self.layer.commit();
        }
        // Laid out from nothing and then moved into the middle, so the bar
        // still floats where it always did rather than starting at the left
        // edge of a surface that is now the whole screen. Before the hit
        // test, which has to answer about the pixels a person is looking at.
        layout.centre_in(paint_w as f32);

        self.set_hover(self.cursor.and_then(|(x, y)| layout.hit(x, y)));
        // Resolved before the buffer is taken: create_buffer borrows the pool
        // out of self for as long as the canvas lives.
        let hover = self.hover_state(now);
        let fx = self.bar_fx(&lit, now);

        // Computed before the pool is borrowed mutably below.
        let available = self.availability();

        let (w, h) = (paint_w.max(1), self.height.max(1));
        // Before the pool is borrowed, and before the backdrop is taken out of
        // self: both of those hold pieces of `self` for the rest of the frame.
        self.ensure_glass();
        let bar_at = self.anchored_at(w, h, MARGIN);
        let stride = w as i32 * 4;
        let Ok((buffer, canvas)) =
            self.pool
                .create_buffer(w as i32, h as i32, stride, wl_shm::Format::Argb8888)
        else {
            eprintln!("[shell] could not allocate buffer");
            return;
        };

        let mut pm = Pixmap::new(w, h).expect("pixmap");
        // Lent out for the duration of the draw. `render::draw` needs the text
        // rasteriser and the icon cache mutably at the same time, so the
        // backdrop cannot stay borrowed out of `self` while it runs.
        let held = self.glass.take();
        let backdrop = held
            .as_ref()
            .map(|g| glass::Backdrop { glass: g, at: bar_at });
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
            backdrop,
            render::BellState { any: !self.history.is_empty(), quiet: self.theme.dnd },
            &fx,
        );
        self.glass = held;

        blit(canvas, &pm);

        self.send_chips(&layout, &wins, bar_at, now);

        // Kept for the next motion to hit-test against, so the gate above can
        // answer without building one of these.
        self.last_layout = Some(layout);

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
        // input. The assistant is the exception while a reply is streaming in.
        if self
            .assistant
            .as_ref()
            .is_some_and(|p| p.wl_surface() == s)
        {
            self.assistant_state.poll();
            self.draw_assistant(qh);
            return;
        }
        if self.island.as_ref().is_some_and(|p| p.wl_surface() == s) {
            self.draw_island(qh);
            return;
        }
        // The lock screen, while it is up. Through `draw` rather than
        // straight to `draw_lock`, because `draw` is also what reads the
        // control socket -- and the compositor's answer to a password arrives
        // there. Calling `draw_lock` directly leaves the clock running and the
        // verdict unread, so a correct password would never take the screen
        // down.
        //
        // It matters more than it looks: while locked, the bar is not drawn,
        // so the bar stops asking for frames and this becomes the only thing
        // waking the shell at all.
        if self
            .lock_surfaces
            .first()
            .is_some_and(|l| l.wl_surface() == s)
        {
            self.draw(qh);
            return;
        }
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
        if self.assistant.as_ref().is_some_and(|p| p.wl_surface() == layer.wl_surface()) {
            self.assistant_ready = true;
            self.draw_assistant(qh);
            return;
        }
        if self.toast_layer.as_ref().is_some_and(|l| l.wl_surface() == layer.wl_surface()) {
            self.toast_ready = true;
            self.draw_toasts();
            return;
        }
        if self.switcher.as_ref().is_some_and(|l| l.wl_surface() == layer.wl_surface()) {
            self.switcher_ready = true;
            self.draw_switcher(qh);
            return;
        }
        if self.centre.as_ref().is_some_and(|l| l.wl_surface() == layer.wl_surface()) {
            self.centre_ready = true;
            self.draw_centre(qh);
            return;
        }
        if self.island.as_ref().is_some_and(|l| l.wl_surface() == layer.wl_surface()) {
            self.island_ready = true;
            self.draw_island(qh);
            return;
        }
        if self.cal.as_ref().is_some_and(|l| l.wl_surface() == layer.wl_surface()) {
            self.cal_ready = true;
            self.draw_calendar(qh);
            return;
        }
        if configure.new_size.0 > 0 {
            self.width = configure.new_size.0;
        }
        // Whatever was asked for has now been answered, one way or the other.
        self.requested_w = 0;
        if configure.new_size.1 > 0 {
            self.height = configure.new_size.1;
        }
        // Force a repaint: the signature is unchanged but the buffer is not.
        self.sig.clear();
        if !self.configured {
            self.configured = true;
        }
        self.draw(qh);
        // The bar is on its surface: a keeper waiting for this shell to take
        // over from another can now ask the other to go.
        handover::ready();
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
        // What the pointer was over before this batch of events. A motion
        // that does not move a highlight changes nothing anybody can see, and
        // repainting for it was the whole of the flicker: three full-surface
        // software rasters per motion event -- the settings panel, the menu
        // and the bar -- each allocating a pixmap the size of the surface and
        // committing a buffer without waiting for a frame callback. On a
        // machine with no GPU that is more work than the frame budget holds.
        let menu_was = self.menu_hover;
        let press_was = self.menu_press;
        let settings_was = self.settings_hover;
        let assistant_was = self.assistant_hover;
        let mut menu_wheel: i32 = 0;

        // While locked, the pointer reaches one thing: the password field,
        // and clicking it only clears a stale error. Every other event is
        // dropped here rather than falling through to the bar, which would
        // read lock-screen coordinates as clicks on launchers underneath.
        if self.lock.is_some() {
            let mut redraw = false;
            let mut open_it = false;
            for e in events {
                if let PointerEventKind::Release { button: 0x110, .. } = e.kind {
                    // An open screen opens on a click anywhere on it, not only
                    // on its button: there is nothing else here to click.
                    if self.lock_ui.open {
                        open_it = true;
                        continue;
                    }
                    if lock::hit(&self.lock_geom, e.position.0, e.position.1)
                        == lock::Hit::Field
                        && self.lock_ui.failed
                    {
                        self.lock_ui.failed = false;
                        redraw = true;
                    }
                }
            }
            if open_it {
                self.submit_password();
                redraw = true;
            }
            if redraw {
                self.draw_lock(qh);
            }
            return;
        }

        let mut clicked = None;
        let mut middle_closed: Option<usize> = None;
        let mut menu_click = None;
        let mut settings_click = None;
        let mut assistant_click = None;
        let mut assistant_scrolled = false;
        let mut toast_click = None;
        let mut centre_click = None;
        let mut cal_click = None;
        let mut island_click = None;
        for e in events {
            // Notifications are their own surface, and the only thing that can
            // be done to one is get rid of it. That gesture is why `notify`
            // may cap a critical notification's lifetime at all: without a way
            // to dismiss one, a permanent toast would be permanent.
            if self.island.as_ref().is_some_and(|l| &e.surface == l.wl_surface()) {
                let t = self.island_t();
                match e.kind {
                    PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                        self.island_cursor = Some(e.position);
                        self.island_hover = island::hit(e.position.0, e.position.1, t);
                        self.island_leave_at = None;
                        if !self.island_open {
                            self.set_island_open(true, false, qh);
                        }
                    }
                    PointerEventKind::Leave { .. } => {
                        self.island_cursor = None;
                        self.island_hover = None;
                        if !self.island_pinned && self.island_open {
                            self.island_leave_at = Some(Instant::now());
                        }
                    }
                    PointerEventKind::Release { button, .. } if button == 0x110 => {
                        island_click = island::hit(e.position.0, e.position.1, t);
                    }
                    _ => {}
                }
                continue;
            }
            if self.toast_layer.as_ref().is_some_and(|l| &e.surface == l.wl_surface()) {
                if let PointerEventKind::Release { button, .. } = e.kind {
                    if button == 0x110 {
                        toast_click = Some(e.position);
                    }
                }
                continue;
            }
            // The assistant is its own surface too. Its buttons were drawn
            // and never wired up: Send and the close cross did nothing, and
            // the only way to use the panel was the keyboard.
            if self.assistant.as_ref().is_some_and(|p| &e.surface == p.wl_surface()) {
                let waiting = self.assistant_state.waiting.is_some();
                match e.kind {
                    PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                        self.assistant_cursor = Some(e.position);
                        self.assistant_hover =
                            assistant::hit(e.position.0, e.position.1, waiting);
                    }
                    PointerEventKind::Leave { .. } => {
                        self.assistant_cursor = None;
                        self.assistant_hover = None;
                    }
                    PointerEventKind::Release { button, .. } if button == 0x110 => {
                        assistant_click =
                            assistant::hit(e.position.0, e.position.1, waiting);
                    }
                    // Scroll back through the conversation. Up is negative,
                    // and up means older -- the transcript is drawn from the
                    // bottom, so scrolling up walks backwards through it.
                    PointerEventKind::Axis { vertical, .. } => {
                        let steps = if vertical.discrete != 0 {
                            -vertical.discrete
                        } else if vertical.absolute > 0.0 {
                            -1
                        } else if vertical.absolute < 0.0 {
                            1
                        } else {
                            0
                        };
                        if steps != 0 {
                            // Three lines a click, the usual amount. Saturating
                            // so scrolling past the top is a no-op rather than
                            // a wrap to the end of a very long conversation.
                            let by = steps.unsigned_abs() as usize * 3;
                            let s = &mut self.assistant_state.scroll;
                            *s = if steps > 0 { s.saturating_add(by) } else { s.saturating_sub(by) };
                            assistant_scrolled = true;
                        }
                    }
                    _ => {}
                }
                continue;
            }
            // The notification centre, likewise.
            if self.centre.as_ref().is_some_and(|p| &e.surface == p.wl_surface()) {
                match e.kind {
                    PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                        self.centre_cursor = Some(e.position);
                    }
                    PointerEventKind::Leave { .. } => {
                        self.centre_cursor = None;
                        self.centre_hover = None;
                    }
                    PointerEventKind::Release { button, .. } if button == 0x110 => {
                        self.centre_cursor = Some(e.position);
                        centre_click = Some(e.position);
                    }
                    _ => {}
                }
                continue;
            }
            // The calendar, likewise.
            if self.cal.as_ref().is_some_and(|p| &e.surface == p.wl_surface()) {
                match e.kind {
                    PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                        self.cal_cursor = Some(e.position);
                    }
                    PointerEventKind::Leave { .. } => {
                        self.cal_cursor = None;
                        self.cal_hover = None;
                    }
                    PointerEventKind::Release { button, .. } if button == 0x110 => {
                        self.cal_cursor = Some(e.position);
                        cal_click = Some(e.position);
                    }
                    _ => {}
                }
                continue;
            }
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
                        self.menu_hover = self.menu_hover_now();
                    }
                    PointerEventKind::Leave { .. } => {
                        self.menu_cursor = None;
                        self.menu_hover = None;
                        self.menu_press = None;
                    }
                    // The press is what makes the tile settle in under the
                    // finger; the action still waits for the release.
                    PointerEventKind::Press { button, .. } if button == 0x110 => {
                        self.menu_cursor = Some(e.position);
                        self.menu_hover = self.menu_hover_now();
                        self.menu_press = self.menu_hover;
                    }
                    PointerEventKind::Release { button, .. } if button == 0x110 => {
                        self.menu_cursor = Some(e.position);
                        // Resolved from where the button came up rather than
                        // from the last motion, which need not be the same
                        // place: a press that lands after the pointer has
                        // stopped moving used to act on whatever the previous
                        // motion had highlighted.
                        self.menu_hover = self.menu_hover_now();
                        menu_click = self.menu_hover;
                        self.menu_press = None;
                    }
                    // The wheel scrolls a list. One click is one row.
                    PointerEventKind::Axis { vertical, .. } => {
                        menu_wheel += if vertical.discrete != 0 {
                            vertical.discrete
                        } else if vertical.absolute > 0.0 {
                            1
                        } else if vertical.absolute < 0.0 {
                            -1
                        } else {
                            0
                        };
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
                    self.bar_press = None;
                }
                // Pressing settles the tile in under the finger; what it does
                // still waits for the button to come up.
                PointerEventKind::Press { button, .. } if button == 0x110 => {
                    self.cursor = Some(e.position);
                    self.bar_press = self.hover;
                }
                // Scrolling over the volume chip changes it. self.hover is
                // what the last motion resolved, which is the same thing the
                // chip is drawn highlighted from -- so what responds is always
                // what looks like it will.
                PointerEventKind::Axis { vertical, .. } => {
                    if self.hover == Some(Target::Volume) {
                        // Up is negative. One wheel click is five per cent:
                        // fine enough to land on a number you meant, coarse
                        // enough to cross the range quickly.
                        let steps = if vertical.discrete != 0 {
                            -vertical.discrete
                        } else if vertical.absolute > 0.0 {
                            -1
                        } else if vertical.absolute < 0.0 {
                            1
                        } else {
                            0
                        };
                        if steps != 0 {
                            sys::nudge_volume(steps as i32 * 5);
                            self.stats.refresh_volume_now();
                            // The label is about to change width, so the whole
                            // bar has to be laid out again.
                            self.sig.clear();
                        }
                    }
                }
                // Act on release, not press: it is the standard affordance, and
                // it lets a mis-aimed press be cancelled by moving off the tile.
                PointerEventKind::Release { button, .. } if button == 0x110 => {
                    self.cursor = Some(e.position);
                    clicked = self.hover;
                    self.bar_press = None;
                }
                // Middle click closes a window from its chip, which is what a
                // taskbar has done for as long as taskbars have had chips.
                // The right button does the same: it is the one people reach
                // for first ("I can't even close apps in the taskbar", Storm,
                // 2026-10-06), and a right click on a chip that did nothing
                // read as a bar that could not close anything.
                // Only the chips take either: a second meaning for these
                // buttons on a launcher, which already has one, would be a
                // guess about what somebody meant.
                // 0x112 is the middle button and 0x111 the right, as the
                // protocol numbers them; 0x110 above is the left one.
                PointerEventKind::Release { button, .. } if button == 0x112 || button == 0x111 => {
                    self.cursor = Some(e.position);
                    if let Some(Target::Window(i) | Target::WindowClose(i)) = self.hover {
                        middle_closed = Some(i);
                    }
                }
                _ => {}
            }
        }
        if let Some(i) = middle_closed {
            self.close_window(i);
        }
        if let Some((x, y)) = cal_click {
            if let Some(hit) = calendar::hit(x, y) {
                self.calendar_click(hit, qh);
            }
        }
        if let Some((x, y)) = centre_click {
            // Measured again rather than remembered, for the same reason the
            // toast stack is: the panel is rebuilt from `self.history` every
            // paint, so this is the layout the click landed on.
            let g = centre::layout(
                &self.text,
                &self.history,
                std::time::SystemTime::now(),
                self.screen.map(|(_, h)| h).unwrap_or(800),
            );
            if let Some(hit) = g.hit(x, y) {
                self.centre_click(hit, qh);
            }
        }
        if let Some(hit) = island_click {
            self.island_click(hit, qh);
        }
        if let Some((x, y)) = toast_click {
            // Asked of the cards as they are drawn, so a click lands on the
            // card the pointer was over even while it is still sliding, and a
            // card that is leaving can no longer be clicked.
            if let Some(id) = self.toast_view.hit(x as f32, y as f32, Instant::now()) {
                self.toasts.retain(|t| t.id != id);
                // poll_toasts sees a shorter id list on the next frame and
                // repaints or tears down the surface from there.
            }
        }
        match clicked {
            Some(Target::Menu) => self.toggle_menu(qh),
            Some(Target::Bell) => self.toggle_centre(qh),
            // an app that is already open: the icon raises it instead of starting a second one
            Some(Target::Launch(i)) => match self.lit_ids.iter().find(|e| e.0 == i).map(|e| e.1.clone()) {
                Some(id) => match self.ctl.as_ref() {
                    Some(c) => {
                        if let Err(e) = c.send(format!("focus {id}").as_bytes()) {
                            eprintln!("[shell] control send failed: {e}");
                        }
                    }
                    None => self.spawn(i),
                },
                None => self.spawn(i),
            },
            // ext-foreign-toplevel-list is read-only: it can name a window but
            // not raise one. Focusing from here needs an activation protocol.
            Some(Target::Window(i)) => self.focus_window(i),
            // The close button on a chip. The compositor asks the window to
            // close rather than killing it, so unsaved work still gets its
            // dialog.
            Some(Target::WindowClose(i)) => self.close_window(i),
            Some(Target::Clock) => {
                // A calendar, not Settings. Clicking a clock is a question
                // about what day it is; setting the time zone is a different
                // question, and it is a button inside the panel this opens.
                self.toggle_calendar(qh);
            }
            Some(Target::Volume) => {
                sys::toggle_mute();
                self.stats.refresh_volume_now();
                self.sig.clear();
            }
            Some(Target::Net) => {
                // Same reasoning as the clock: clicking the network chip is a
                // question about the network, not a request for the front page
                // of Settings.
                self.page = settings::Page::Network;
                self.toggle_settings(qh);
            }
            None => {}
        }
        if assistant_scrolled {
            self.draw_assistant(qh);
        }
        // Nothing repainted the assistant for a pointer that only moved, so its
        // buttons did not light under it. Now they do, and they ease.
        if self.assistant.is_some()
            && self.assistant_hover != assistant_was
            && assistant_click.is_none()
        {
            self.soft[PANEL_ASSISTANT] = true;
            self.draw_assistant(qh);
        }
        if let Some(hit) = assistant_click {
            match hit {
                assistant::Hit::Close => {
                    self.toggle_assistant(qh);
                    self.draw(qh);
                }
                assistant::Hit::Send => {
                    self.assistant_state.submit();
                    self.draw_assistant(qh);
                }
                // The only place a destructive action is allowed through: a
                // person put the pointer on it and pressed.
                assistant::Hit::Do => {
                    self.assistant_state.confirm();
                    self.draw_assistant(qh);
                }
                assistant::Hit::Dont => {
                    self.assistant_state.dismiss();
                    self.draw_assistant(qh);
                }
            }
            return;
        }
        if let Some(hit) = settings_click {
            self.settings_click(hit, qh);
            // A toggle flipping, a page changing, an accent chosen: the panel
            // crossfades to what it has become.
            self.soft[PANEL_SETTINGS] = true;
            self.draw_settings(qh);
            self.draw(qh);
            return;
        }
        if let Some(hit) = menu_click {
            self.menu_click(hit, qh);
            self.draw(qh);
            return;
        }

        // Repaint what the pointer actually changed, and nothing else.
        //
        // A click is exempt: it can change anything -- opening the menu from
        // the bar button arrives here with the menu's own hover untouched,
        // and gating that repaint on hover alone would leave the new surface
        // blank. Clicks are rare; motion is not, and motion is what this is
        // for. The bar gates itself on the same question inside `draw`.
        let acted =
            clicked.is_some() || middle_closed.is_some() || toast_click.is_some();
        if self.settings_hover != settings_was {
            self.soft[PANEL_SETTINGS] = true;
        }
        if acted || self.settings_hover != settings_was {
            self.draw_settings(qh);
        }
        // The centre and the calendar work out what is under the pointer when
        // they paint, and nothing painted them for a pointer that only moved, so
        // their highlights lagged until something else repainted. Hit-tested here
        // against what each last drew, and repainted -- with a fade -- when it
        // changes.
        if self.centre.is_some() && self.centre_ready {
            let over = self
                .centre_geom
                .as_ref()
                .and_then(|g| self.centre_cursor.and_then(|(x, y)| g.hit(x, y)));
            if over != self.centre_drawn {
                self.soft[PANEL_CENTRE] = true;
                self.draw_centre(qh);
            }
        }
        if self.cal.is_some() && self.cal_ready {
            let over = self.cal_cursor.and_then(|(x, y)| calendar::hit(x, y));
            if over != self.cal_drawn {
                self.soft[PANEL_CAL] = true;
                self.draw_calendar(qh);
            }
        }
        let mut scrolled = false;
        if menu_wheel != 0 && menu::Mode::of(&self.query, self.menu_all).is_list() {
            let total = apps::filter(&self.apps, &self.query).len();
            let most = total.saturating_sub(self.geom.rows());
            let next = (self.scroll as i64 + menu_wheel as i64).clamp(0, most as i64) as usize;
            if next != self.scroll {
                self.scroll = next;
                // The row under the pointer is a different row now.
                self.menu_hover = self.menu_hover_now();
                scrolled = true;
            }
        }
        if acted || scrolled || self.menu_hover != menu_was || self.menu_press != press_was {
            self.draw_menu(qh);
        }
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
        // The lock screen answers before anything else, and nothing falls
        // through past it. Every branch below reaches the session -- opening
        // the menu, switching workspace, launching -- and while the screen is
        // locked none of that may run, whatever surface the compositor thinks
        // has focus.
        if self.lock.is_some() {
            match event.keysym {
                Keysym::Return | Keysym::KP_Enter => self.submit_password(),
                // Space opens an open screen as well: it is the other key a
                // person reaches for on a screen with a button on it.
                Keysym::space if self.lock_ui.open => self.submit_password(),
                Keysym::BackSpace => self.lock_ui.backspace(),
                // Escape clears what has been typed. It does not close
                // anything: there is nothing here to close.
                Keysym::Escape => self.lock_ui.clear(),
                _ => {
                    if let Some(s) = event.utf8.as_deref() {
                        for c in s.chars() {
                            self.lock_ui.push(c);
                        }
                    }
                }
            }
            self.draw_lock(qh);
            return;
        }

        // The assistant is typed into, so it answers before anything else
        // while it is up.
        if self.assistant.is_some() {
            match event.keysym {
                Keysym::Escape => {
                    self.toggle_assistant(qh);
                    self.draw(qh);
                    return;
                }
                Keysym::Return | Keysym::KP_Enter => {
                    self.assistant_state.submit();
                    self.draw_assistant(qh);
                    return;
                }
                Keysym::BackSpace => {
                    self.assistant_state.input.pop();
                    self.draw_assistant(qh);
                    return;
                }
                _ => {
                    // Only what actually produced text: arrows and function
                    // keys carry no utf8 and would otherwise be typed in as
                    // nothing, or worse, as control characters.
                    if let Some(t) = event.utf8.as_deref() {
                        if !t.is_empty() && !t.chars().any(|c| c.is_control()) {
                            self.assistant_state.input.push_str(t);
                            self.draw_assistant(qh);
                        }
                    }
                    return;
                }
            }
        }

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
        let mode = menu::Mode::of(&self.query, self.menu_all);
        let hits_len = apps::filter(&self.apps, &self.query).len();
        let g = self.geom;
        let pins_n = self.menu_pins.len().min(g.pins());
        let rec_n = self.recents.len().min(g.recents());

        match event.keysym {
            Keysym::Escape => {
                // One step back at a time: the text first, then the full list,
                // and only then the menu.
                if !self.query.is_empty() {
                    self.query.clear();
                    self.sel = 0;
                    self.scroll = 0;
                } else if self.menu_all {
                    self.menu_all = false;
                    self.sel = 0;
                    self.scroll = 0;
                } else {
                    self.toggle_menu(qh);
                    self.draw(qh);
                    return;
                }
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
            // Tab goes between the home page and the full list.
            Keysym::Tab => {
                if self.query.is_empty() {
                    self.menu_all = !self.menu_all;
                    self.sel = 0;
                    self.scroll = 0;
                }
            }
            Keysym::Down
            | Keysym::Up
            | Keysym::Left
            | Keysym::Right
            | Keysym::Page_Down
            | Keysym::Page_Up
            | Keysym::Home
            | Keysym::End => {
                self.menu_kbd = true;
                if mode == menu::Mode::Home {
                    let (dx, dy) = match event.keysym {
                        Keysym::Down => (0, 1),
                        Keysym::Up => (0, -1),
                        Keysym::Left => (-1, 0),
                        Keysym::Right => (1, 0),
                        _ => (0, 0),
                    };
                    self.sel = menu::home_step(
                        self.sel,
                        dx,
                        dy,
                        pins_n,
                        g.cols(),
                        rec_n,
                        g.rec_cols(),
                    );
                } else if hits_len > 0 {
                    let rows = g.rows();
                    self.sel = match event.keysym {
                        Keysym::Down => (self.sel + 1).min(hits_len - 1),
                        Keysym::Up => self.sel.saturating_sub(1),
                        Keysym::Page_Down => (self.sel + rows).min(hits_len - 1),
                        Keysym::Page_Up => self.sel.saturating_sub(rows),
                        Keysym::Home => 0,
                        Keysym::End => hits_len - 1,
                        _ => self.sel,
                    };
                    self.scroll_to_sel();
                }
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
        qh: &QueueHandle<Self>,
        _kb: &wl_keyboard::WlKeyboard,
        _serial: u32,
        mods: Modifiers,
        _raw: RawModifiers,
        _layout: u32,
    ) {
        // The one thing the shell has ever needed from this: Caps Lock, on the
        // lock screen. Nothing else here reads modifier state -- the
        // compositor owns the shortcuts and sends the shell the result.
        if self.lock.is_some() && self.lock_ui.caps != mods.caps_lock {
            self.lock_ui.caps = mods.caps_lock;
            self.draw_lock(qh);
        }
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

impl SessionLockHandler for Shell {
    /// The compositor granted the lock. Now there is something to draw on.
    fn locked(&mut self, _c: &Connection, qh: &QueueHandle<Self>, session_lock: SessionLock) {
        // One surface per output. There is one screen today, but a second one
        // left uncovered would be a lock screen with the desktop next to it.
        let outputs: Vec<_> = self.output_state.outputs().collect();
        if outputs.is_empty() {
            eprintln!("[shell] locked with no outputs to cover");
        }
        for output in outputs {
            let surface = self.compositor.create_surface(qh);
            // Kept, all of them. The first is the one drawn on, which matches
            // the single screen this runs on; a second output is covered but
            // blank, because drawing on both wants per-output geometry that
            // nothing else in the shell has yet. Covered is the half that
            // matters, and it is the half that needs the handle held.
            self.lock_surfaces
                .push(session_lock.create_lock_surface(surface, &output, qh));
        }
        self.lock = Some(session_lock);
    }

    /// The lock ended without us asking, or was refused outright.
    ///
    /// Not treated as an error to recover from. If the compositor says the
    /// session is no longer locked then it is not, and the honest thing is to
    /// drop everything and go back to being a bar.
    fn finished(&mut self, _c: &Connection, qh: &QueueHandle<Self>, _l: SessionLock) {
        self.lock = None;
        self.lock_surfaces.clear();
        self.lock_ui = lock::State::default();
        self.lock_bg = None;
        self.lock_drawn = false;
        self.lock_sig.clear();
        // And paint the bar again. The lock surface was the only thing asking
        // for frames while it was up, and it has just gone -- without this the
        // shell would sit still until something else happened to wake it.
        self.draw(qh);
    }

    fn configure(
        &mut self,
        _c: &Connection,
        qh: &QueueHandle<Self>,
        surface: SessionLockSurface,
        configure: SessionLockSurfaceConfigure,
        _serial: u32,
    ) {
        let (w, h) = configure.new_size;
        if w == 0 || h == 0 {
            return;
        }
        // Only the surface being drawn on decides the size. A configure for a
        // second output would otherwise relayout the first.
        let ours = self
            .lock_surfaces
            .first()
            .is_some_and(|s| s.wl_surface() == surface.wl_surface());
        if !ours {
            return;
        }
        self.lock_size = (w, h);
        self.lock_geom = lock::Geom::for_screen(w as i32, h as i32);
        self.draw_lock(qh);
    }
}

// No delegate macro of its own: this fork routes every protocol through the
// blanket `delegate_dispatch2!(Shell)` at the bottom of the file, which the
// session-lock objects are already covered by.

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

/// What to ask the compositor for, and what to paint in the meantime, when the
/// bar's contents no longer fit the width it was given.
///
/// Two answers rather than one because they are not the same width, and
/// conflating them is what made the bar glitch. A layer surface may only
/// attach a buffer of the size the compositor last configured; asking for a
/// new size does not grant it. The bar used to set its width to what the
/// content wanted and allocate at that width in the same pass, so every time
/// the clock or the CPU reading changed how wide it was -- once a second at
/// worst -- it committed a buffer the compositor had not agreed to.
///
/// So: ask for `want`, and keep painting at `configured` until the configure
/// answering that arrives. One frame of the bar clipped a few pixels short is
/// a far better failure than a band of nothing where the bar should be.
///
/// `asked` is the width a request is already outstanding for, and stops this
/// from asking again on every frame while the answer is in flight; `configure`
/// clears it back to zero.
fn resize(want: u32, configured: u32, asked: u32) -> (Option<u32>, u32) {
    let ask = (want != configured && want != asked).then_some(want);
    (ask, configured)
}

#[cfg(test)]
mod tests {
    use super::{parse_display, parse_list, parse_workspace, resize};

    #[test]
    fn the_display_answer_gives_the_running_mode() {
        assert_eq!(parse_display("output starx-0 mode 1280x800@60.000 at 0,0 size 1280x800\nlayer \"starx-bar\" at 0,740 size 1280x46"), Some((1280, 800)));
        assert_eq!(parse_display("output HDMI-1 mode 3840x2160@59.940 at 0,0 size 1920x1080"), Some((3840, 2160)), "the mode, not the logical size");
        assert_eq!(parse_display("err unknown verb: display"), None);
        assert_eq!(parse_display("output x mode nonsense"), None);
        assert_eq!(parse_display(""), None);
    }

    #[test]
    fn a_list_answer_gives_the_focused_window_and_the_ones_elsewhere() {
        let reply = "window zSrIE6U9oN19A4CS8fI5I6m9leG1DKH8 60 50 700 500 normal foot Terminal\n\
                     window 3D2mtP3wFvE7pRNmRt5LoRzh4RnU3si6 0 0 1280 726 focused foot Terminal\n\
                     window abc 0 0 10 10 workspace-2 firefox Mozilla Firefox\n\
                     window def 0 0 10 10 minimized foot Terminal";
        let (focused, elsewhere) = parse_list(reply);
        assert_eq!(focused, "3D2mtP3wFvE7pRNmRt5LoRzh4RnU3si6");
        assert_eq!(elsewhere.len(), 1);
        assert!(elsewhere.contains("abc"));
    }

    #[test]
    fn no_windows_or_nonsense_is_no_focus() {
        for reply in ["ok none", "", "err unknown verb: list", "window", "window id 1 2 3", "windowy id 1 2 3 4 focused"] {
            let (focused, elsewhere) = parse_list(reply);
            assert!(focused.is_empty() && elsewhere.is_empty(), "{reply:?}");
        }
    }

    #[test]
    fn the_desktop_name_is_the_third_word() {
        assert_eq!(parse_workspace("workspace 1 1 Storm"), Some("Storm".into()));
        assert_eq!(parse_workspace("workspace 2 3"), None, "desktops without names say none");
        assert_eq!(parse_workspace("ok"), None);
    }

    #[test]
    fn a_bar_that_fits_asks_for_nothing() {
        assert_eq!(resize(812, 812, 0), (None, 812));
    }

    #[test]
    fn growing_asks_but_paints_at_the_old_width() {
        // The second half is the whole point: 812 is what was asked for, 600
        // is what may be drawn until the compositor says otherwise.
        assert_eq!(resize(812, 600, 0), (Some(812), 600));
    }

    #[test]
    fn shrinking_works_the_same_way() {
        assert_eq!(resize(600, 812, 0), (Some(600), 812));
    }

    #[test]
    fn it_does_not_ask_twice_for_the_same_width() {
        // A request is already in flight for 812. Asking again every frame
        // would queue a configure per frame for as long as the answer took.
        assert_eq!(resize(812, 600, 812), (None, 600));
    }

    #[test]
    fn a_new_width_overtakes_one_still_in_flight() {
        // The content changed again before the last configure arrived; 900 is
        // now the right question and 812 is a stale one.
        assert_eq!(resize(900, 600, 812), (Some(900), 600));
    }

    #[test]
    fn the_painted_width_is_never_the_wanted_one() {
        // The regression this exists to catch, stated directly.
        for (want, configured) in [(812u32, 600u32), (600, 812), (1, 4000)] {
            let (_, paint) = resize(want, configured, 0);
            assert_eq!(paint, configured, "painted at a width nobody configured");
        }
    }
}
