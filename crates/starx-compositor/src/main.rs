//! starx-compositor — a Wayland desktop.
//!
//! Real programs connect over a socket and hand it windows. Starx positions
//! them, routes input, and composites them every frame.
//!
//! Controls:
//!   Super + Return              new terminal
//!   Super + Q                   close focused window
//!   Shift + Super + Q           leave Starx
//!   Super + F                   maximise or restore
//!   Super + arrows              snap left / right, fill, restore
//!   Super + 1..5                run the shell's first five launchers
//!   Super + A                   assistant
//!   Super + D                   Dynamic Island (punch-hole)
//!   Super + I                   settings
//!   Super + drag                move a window; let go at an edge or corner
//!                               to snap it to that half or quarter
//!   Ctrl + Super + 1..4         go to a workspace
//!   Ctrl + Super + left/right   the workspace either side
//!   Shift + Super + left/right  send the focused window there
//!   Alt + Tab                   next window
//!   Shift + Alt + Tab           the one before it
//!   volume keys                 louder, quieter, mute
//!   Print                       screenshot
//!   click                       focus and raise
//!
//! Runs nested in a window under WSLg for development; the same code moves to
//! DRM/KMS on real hardware by swapping the backend.

use std::collections::HashMap;
use std::os::unix::io::OwnedFd;
use std::os::unix::net::UnixDatagram;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use smithay::backend::input::{
    AbsolutePositionEvent, Axis, AxisSource, Event, InputBackend, InputEvent, KeyState,
    KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::surface::{
    render_elements_from_surface_tree, WaylandSurfaceRenderElement,
};
use smithay::backend::renderer::element::texture::TextureRenderElement;
use smithay::backend::renderer::element::{AsRenderElements, Id, Kind};
use smithay::backend::renderer::{ExportMem, ImportMem, Renderer, Texture};
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::ContextId;
use smithay::backend::renderer::utils::on_commit_buffer_handler;
use smithay::backend::renderer::Color32F;
use smithay::backend::winit::{self, WinitEvent};
use smithay::desktop::{
    find_popup_root_surface, get_popup_toplevel_coords, layer_map_for_output, LayerSurface,
    PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab, PopupUngrabStrategy, Space,
    Window, WindowSurfaceType,
};
use smithay::input::keyboard::{
    FilterResult, KeyboardHandle, KeysymHandle, ModifiersState,
};
use smithay::input::pointer::{
    AxisFrame, ButtonEvent, CursorImageAttributes, CursorImageStatus, Focus, MotionEvent,
    PointerHandle,
};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::{DisplayHandle, Resource};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::protocol::{wl_buffer, wl_output, wl_seat};
use smithay::reexports::calloop;
use smithay::reexports::wayland_server::{Client, Display, ListeningSocket};
use smithay::utils::{
    IsAlive, Logical, Point, Rectangle, Scale as UtilScale, Serial, Size, Transform,
    SERIAL_COUNTER,
};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    with_states, BufferAssignment, CompositorClientState, CompositorHandler, CompositorState,
    SurfaceAttributes,
};
use smithay::wayland::foreign_toplevel_list::{
    ForeignToplevelHandle, ForeignToplevelListHandler, ForeignToplevelListState,
};
use smithay::wayland::output::{OutputHandler, OutputManagerState};
// Brings Window::wl_surface() into scope.
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::selection::data_device::{
    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
};
use smithay::wayland::selection::SelectionHandler;
use smithay::wayland::session_lock::{
    LockSurface, SessionLockHandler, SessionLockManagerState, SessionLocker,
};
use smithay::wayland::shell::wlr_layer::{
    KeyboardInteractivity, Layer as WlrLayer, LayerSurface as WlrLayerSurface, LayerSurfaceData,
    WlrLayerShellHandler, WlrLayerShellState,
};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgPopupSurfaceData, XdgShellHandler,
    XdgShellState, XdgToplevelSurfaceData,
};
use smithay::wayland::selection::data_device::{
    request_data_device_client_selection, set_data_device_focus, set_data_device_selection,
};
use smithay::wayland::selection::{SelectionSource, SelectionTarget};
use smithay::wayland::selection::primary_selection::{
    set_primary_focus, PrimarySelectionHandler, PrimarySelectionState,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::{
    delegate_compositor, delegate_data_device, delegate_foreign_toplevel_list,
    delegate_layer_shell, delegate_output, delegate_primary_selection, delegate_seat,
    delegate_session_lock, delegate_shm, delegate_xdg_shell,
};

mod anim;
mod auth;
mod cursor;
mod drm;
mod overview;
mod rounded;
mod shadow;
mod text;
mod warp;
// The wallpaper lives in its own crate rather than here.
//
// It is arithmetic over a byte buffer with no dependencies at all, and the
// shell needs the same picture: to draw frosted glass under the bar it has to
// know what is behind the bar, and the only way to know that without asking
// the compositor for pixels is to generate the same image.
use starx_wallpaper as wallpaper;

// One element type for the whole frame. The damage tracker takes a single
// slice, and we need windows and the wallpaper in the same list so we control
// z-order — first element is topmost, so the wallpaper goes last.
smithay::backend::renderer::element::render_elements! {
    StarxElement<=GlesRenderer>;
    // Every window and animated layer surface, each wrapped so it can be moved
    // and stretched onto the rectangle it is being drawn in. See warp.rs.
    Surface = crate::warp::Warp<WaylandSurfaceRenderElement<GlesRenderer>>,
    // A surface that is not being scaled, handed over exactly as it came.
    // Wrapping one in a warp of 1.0 is not free: the wrapper rounds the
    // damage it forwards outwards into a new rectangle, and a damage rect
    // that does not line up with the geometry the element is drawn within
    // leaves the difference cleared and never painted.
    Plain = WaylandSurfaceRenderElement<GlesRenderer>,
    // A window drawn through the rounded-corner shader. On unless
    // STARX_ROUNDED=0; see rounded.rs for why this is a wrapper element
    // rather than a frame-wide override.
    Round = crate::rounded::Rounded<crate::warp::Warp<WaylandSurfaceRenderElement<GlesRenderer>>>,
    // A window that has already gone, drawn from the last texture it
    // committed while it leaves. Its corners are cut the same way a live
    // window's are -- a ghost with square corners pops at the instant it is
    // handed over from the window it was -- so it is a texture element inside
    // the same corner shader. (Without the shader it is a plain `Texture`
    // below; the macro derives a From impl per inner type, so there cannot be
    // a second variant of that one.)
    GhostRound = crate::rounded::Rounded<TextureRenderElement<GlesTexture>>,
    // Anything drawn straight from a texture: the wallpaper, the shadow under
    // each window, and the mouse pointer. One variant because the element macro
    // derives a From impl per inner type, and these all share one.
    Texture = TextureRenderElement<GlesTexture>,
}

/// Socket basename. The actual name is chosen at bind time from the first free
/// slot — a crashed run leaves its socket file behind, and hardcoding one name
/// means the next start fails with AlreadyInUse.
const SOCKET_BASE: &str = "starx";

/// What the control socket accepts, in the order a person would try them.
///
/// Kept next to the dispatcher that answers them so the two are read together;
/// a list of verbs that has drifted from the code is worse than none, because
/// it is believed.
const VERBS: &str = "spawn                 open a terminal
list                  every window: id, x, y, w, h, state, app_id, title;
                      state is focused, normal, minimized or workspace-N
blank | wake          switch the screen off, or back on
display               the screen's mode and size, and every layer on it;
                      a desktop drawn smaller than its screen shows here
focus <id>            raise it and give it the keyboard
close [<id>]          ask it to close; no id means the focused window
settings | assistant  open a shell panel
overview              whether the overview is up, and where each window
                      went; `overview on|off|toggle` moves it, and
                      `overview sel <n>` then `overview pick` chooses one
pointer <x> <y>       put the pointer there
click [left|right|middle]  press and release where the pointer is
drag <x1> <y1> <x2> <y2>  carry a window from one point to another;
                      letting go against an edge snaps it there
axis <h> <v>          scroll, in wheel clicks
key 50+38             press keycodes as a chord (evdev code + 8);
                      the desktop's own shortcuts fire, as from a keyboard
hold 64 / release 64  the two halves of a keystroke, separately, for
                      gestures that last while a key is down
mode [<w>x<h>[@<hz>]]  what the display can do, or drive it at one of them
switcher              whether an Alt+Tab is in progress, and where it is
centre                open the notification centre (Super+N)
island                toggle the punch-hole Dynamic Island (Super+D)
workspace [<n>|<name>|next|prev]  which one is on screen (and its
                      name, if desktops are named), or go to one
desktops              every workspace's name, in order
send <n>|<name>|next|prev  put the focused window on another workspace
type <text>           type text, in whatever layout the keyboard has
clipboard             what is copied: `clipboard` then the text on the
                      next line (empty when nothing is)
clipboard set <text>  copy text, as if a window had; Ctrl+V pastes it
screenshot <path>     write the next frame there
wallpaper [<n>|<name>]  which one is on, or put another one on
help                  this list
lock                  put the lock screen up
locked                yes or no
unlock <password>     try it; the answer goes to the shell, not here
unlock-open           open the lock screen of an account with no password
suspend             sleep; the session survives it
restart               reboot the machine
quit                  end the session";

/// DESIGN.md ground, #04120F.
const GROUND: Color32F = Color32F::new(0.016, 0.071, 0.059, 1.0);

const TERMINAL: &str = "foot";

/// The screenshot tool, on PATH in the image.
const SCREENSHOT: &str = "starx-screenshot";
/// What the terminal should call its window. Left to itself, foot titles the
/// window "foot", which is a program name leaking into a desktop that has no
/// business showing it. -T is understood by every terminal in the launcher's
/// candidate list.
const TERMINAL_TITLE: &[&str] = &["-T", "Terminal"];

/// Starx own shell bar, built into the same target directory.
const BAR: &str = "starx-shell";

/// Control socket the shell uses to act on windows.
///
/// ext-foreign-toplevel-list can name a window but deliberately cannot raise
/// one, and Smithay does not implement the wlr management protocol that can.
/// Both halves of Starx are ours, so a private datagram socket carries the few
/// verbs the shell needs. It is replaced the moment a standard protocol is
/// available.
/// Point a child at Starx, and take away every way of not using it.
///
/// Setting WAYLAND_DISPLAY is not enough. Under WSLg the environment also
/// advertises an X server — DISPLAY=:0, which is a window on Windows — and
/// every toolkit falls back to it on its own if the Wayland connection does
/// not work out. The app then opens *outside* the compositor, which looks
/// like Starx launching something and losing it.
///
/// So the fallback is removed rather than merely deprioritised: with no
/// DISPLAY, a Wayland failure is a visible failure instead of a window on
/// someone else's desktop.
fn starx_client_env(cmd: &mut std::process::Command, socket: &str) {
    cmd.env("WAYLAND_DISPLAY", socket)
        .env_remove("DISPLAY")
        .env("XDG_SESSION_TYPE", "wayland")
        // Dark, because the desktop is.
        //
        // Left alone, every GTK application came up in stock light Adwaita:
        // white sheets of grey widgets on a charcoal desktop, which is the
        // first thing seen after opening Files and reads as unfinished long
        // before anyone can say why.
        //
        // The polite way to express this is `gtk-application-prefer-dark-theme`
        // in /etc/gtk-3.0/settings.ini, and that was tried first and does not
        // work here: measured on the image, pcmanfm's file pane came back
        // (246, 245, 244) with the settings file present and (52, 52, 52) with
        // GTK_THEME set. The blunt instrument is the one that works.
        //
        // It costs the ability of an application to pick its own theme, which
        // is a real loss and a small one on an image whose entire application
        // set is four GTK programs. The settings file stays as well, for
        // anything that does read it.
        .env("GTK_THEME", "Adwaita:dark")
        // Each of these is a toolkit that would otherwise choose for itself.
        .env("GDK_BACKEND", "wayland")
        .env("QT_QPA_PLATFORM", "wayland")
        .env("SDL_VIDEODRIVER", "wayland")
        .env("CLUTTER_BACKEND", "wayland")
        .env("MOZ_ENABLE_WAYLAND", "1");
}

/// One datagram off the control socket, as the verb should see it.
///
/// Trimmed for every verb but `type`, whose payload is text and has to
/// arrive exactly as it was sent. A trailing newline there is the Return
/// that submits the line, not padding: trimming it made the desktop type a
/// command in full and then leave it sitting at the prompt, with the socket
/// answering "ok typed 22" as though the whole thing had gone through.
/// Which workspace a `workspace` or `send` argument asks for, counted from
/// zero, given where we are now.
///
/// A seam of its own because this is where the off-by-one lives: the keys, the
/// socket and the bar all count workspaces from one, the array counts from
/// zero, and `prev` on the first one has to wrap rather than underflow.
fn target(arg: &str, current: usize, count: usize) -> Option<usize> {
    match arg {
        "next" => Some((current + 1) % count),
        "prev" => Some((current + count - 1) % count),
        _ => match arg.parse::<usize>() {
            Ok(n) if (1..=count).contains(&n) => Some(n - 1),
            _ => None,
        },
    }
}

/// `target`, plus a desktop's name (case-insensitive) when the session named
/// its desktops: `workspace Lumen` is what a bot means by "my desktop".
fn target_named(arg: &str, current: usize) -> Option<usize> {
    target(arg, current, workspaces()).or_else(|| {
        desktop_names().iter().position(|n| n.eq_ignore_ascii_case(arg))
    })
}

fn incoming(raw: &str) -> &str {
    if raw.starts_with("type ") || raw.starts_with("clipboard set ") { raw } else { raw.trim() }
}

/// Text formats offered when the desktop itself holds the clipboard, and the
/// order a window's offer is read in. GTK and Firefox ask for the first; the
/// last three are what X11-era programs under Xwayland know.
const CLIP_MIMES: [&str; 5] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "TEXT", "STRING"];
/// The most `clipboard` answers with: one datagram, well inside what the
/// agent reads (64 KiB).
const CLIP_MAX: usize = 60_000;

fn ctl_path(socket: &str) -> std::path::PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    std::path::Path::new(&dir).join(format!("{socket}-ctl"))
}

/// linux/input-event-codes.h
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
/// The wheel, pressed. Middle-click is how the primary selection is pasted,
/// so a socket that can emulate a pointer but not this one cannot exercise
/// half of what the pointer is for.
const BTN_MIDDLE: u32 = 0x112;

// X11 keysyms — stable values, safer than guessing at constant paths.
const SYM_RETURN: u32 = 0xff0d;
const SYM_TAB: u32 = 0xff09;
/// What xkb sends for Shift+Tab. Not Tab with a flag set: a separate
/// keysym, so a check for SYM_TAB alone never sees the shifted half.
const SYM_ISO_LEFT_TAB: u32 = 0xfe20;
const SYM_LEFT: u32 = 0xff51;
const SYM_UP: u32 = 0xff52;
const SYM_RIGHT: u32 = 0xff53;
const SYM_DOWN: u32 = 0xff54;
/// XK_1 .. XK_5 are contiguous.
const SYM_1: u32 = 0x0031;
const SYM_Q: u32 = 0x0071;
const SYM_F: u32 = 0x0066;
const SYM_I: u32 = 0x0069;
const SYM_A: u32 = 0x0061;
const SYM_N: u32 = 0x006e;
const SYM_D: u32 = 0x0064;
const SYM_W: u32 = 0x0077;
/// How far the wallpaper is dimmed behind the overview.
///
/// Enough that a pale window preview stands off the ground, not so much that
/// the wallpaper stops being visible -- the overview is a step back from the
/// desktop, not a different screen.
const OVERVIEW_DIM: f32 = 0.55;

/// The spring the overview's progress runs on: critically damped, so the
/// windows arrive in their cells without overshooting into each other, and
/// about as fast as the other big gestures (`feel::OVERVIEW`).
const OVERVIEW_SPRING: starx_motion::Spring = starx_motion::Spring::new(0.34, 1.0);

const SYM_ESCAPE: u32 = 0xff1b;
const SYM_SPACE: u32 = 0x0020;

/// The keysyms a modifier key sends: Shift_L through Hyper_R, which X11 makes
/// contiguous.
///
/// Needed because the overview swallows keystrokes, and swallowing a modifier
/// is not the same kind of act as swallowing a letter: a client that never
/// hears Shift come back up believes Shift is still down, and everything typed
/// afterwards means something else.
fn is_modifier_sym(sym: u32) -> bool {
    (0xffe1..=0xffee).contains(&sym)
}
const SYM_Q_UPPER: u32 = 0x0051;

// The keys a keyboard has above the letters. XF86 keysyms, which is what
// libxkbcommon reports for them on every layout -- unlike the letters, these
// do not move around.
const SYM_VOL_DOWN: u32 = 0x1008FF11;
const SYM_VOL_MUTE: u32 = 0x1008FF12;
const SYM_VOL_UP: u32 = 0x1008FF13;
const SYM_PRINT: u32 = 0xFF61;

/// How many workspaces there are.
///
/// Fixed rather than grown and pruned on demand: with a count that moves as
/// windows come and go, the shortcut that reached a workspace a moment ago
/// reaches a different one now, and nothing on screen says it shifted.
///
/// Four, unless the session names its desktops: Starx Lite runs one desktop
/// per bot and passes their names as `STARX_DESKTOPS=Groky,Lumen,...` (from
/// `starx.desktops=` on the kernel command line). Then there are exactly that
/// many, one to nine, each answering to its name as well as its number. Read
/// once at startup, so the count still never moves under a running session.
const DEFAULT_WORKSPACES: usize = 4;
const MAX_WORKSPACES: usize = 9;

/// The desktops' names, if the session gave any. Empty means four unnamed.
fn desktop_names() -> &'static [String] {
    static NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        std::env::var("STARX_DESKTOPS")
            .unwrap_or_default()
            .split(',')
            // The socket's replies are space-separated, so a name carries no
            // whitespace of its own.
            .map(|n| n.split_whitespace().collect::<Vec<_>>().join("_"))
            .filter(|n| !n.is_empty())
            .take(MAX_WORKSPACES)
            .collect()
    })
}

/// How many workspaces this session has.
fn workspaces() -> usize {
    match desktop_names().len() {
        0 => DEFAULT_WORKSPACES,
        n => n,
    }
}

/// What workspace `i` (counted from zero) is called: its bot's name, or its
/// number when the session named none.
fn desktop_name(i: usize) -> String {
    desktop_names().get(i).cloned().unwrap_or_else(|| (i + 1).to_string())
}

/// The window's entry in the published toplevel list, so the shell can show it.
struct Published {
    handle: ForeignToplevelHandle,
    /// Last title we announced; re-sending an unchanged title every commit
    /// would wake the shell for nothing.
    title: std::cell::RefCell<String>,
}

/// An Alt+Tab in progress.
///
/// The order is taken once, when Alt goes down, and held for as long as it is
/// held — because each step raises the window it lands on, and so changes the
/// very order the next step would read. Recomputing it means tabbing twice puts
/// you back where you started, which is not what anyone means by Alt+Tab. Every
/// desktop that has this gesture holds the list still.
struct Switch {
    /// Most recently used first, as it was when the gesture began.
    order: Vec<Window>,
    sel: usize,
}

/// The overview, while it is on screen.
///
/// The tiles are computed once, when it opens, and held: the layout depends on
/// how many windows there are and where they are, and recomputing it per frame
/// would make a window closing underneath rearrange everything mid-gesture.
/// A window that goes away is dropped from the list instead -- see
/// `refresh_overview` -- which leaves a gap rather than reshuffling the rest
/// out from under the pointer.
struct Over {
    tiles: Vec<Tile>,
    sel: usize,
}

/// One window's place in the overview.
struct Tile {
    window: Window,
    /// What a click is tested against: the whole cell, not the preview inside
    /// it, so there is no dead space between two windows.
    cell: Rectangle<i32, Logical>,
    /// The point to scale about, which also does the moving. See overview.rs.
    /// No longer used to draw -- a window is mapped onto its tile's rectangle
    /// now, not scaled about a point -- but kept with the layout it came from.
    #[allow(dead_code)]
    origin: Point<i32, Logical>,
    /// Where the window's top-left really lands, given that integer origin.
    landed: Point<i32, Logical>,
    scale: f64,
    /// The window's size at the moment the overview opened, in logical pixels.
    size: Size<i32, Logical>,
}

impl Tile {
    /// The rectangle the window's preview occupies: the window's own shape,
    /// shrunk, and put where the layout says.
    fn rect(&self) -> anim::Rectf {
        anim::Rectf::new(
            self.landed.x as f32,
            self.landed.y as f32,
            self.size.w as f32 * self.scale as f32,
            self.size.h as f32 * self.scale as f32,
        )
    }
}

/// Stable render-element ids for a window's shadow: for each of the two focus
/// states, eight for the slices a big window's shadow is drawn from and one for
/// the whole texture a small window's is.
///
/// They live in the window's UserDataMap so they survive across frames -- a
/// fresh Id each frame would make the damage tracker treat the shadow as new
/// and redraw the whole output every time.
///
/// Two states, because the focused shadow carries an accent ring and so is a
/// different texture. Reusing one Id would leave the tracker seeing an
/// unchanged element and skipping the repaint, so the ring would not appear
/// until something else forced damage.
struct ShadowId {
    set: [[Id; 9]; 2],
}

impl ShadowId {
    fn new() -> Self {
        Self { set: std::array::from_fn(|_| ids9()) }
    }
}

/// Nine fresh ids: eight slices and a whole.
fn ids9() -> [Id; 9] {
    std::array::from_fn(|_| Id::new())
}

/// Deferred so shortcut handling doesn't have to borrow state twice.
/// What a volume key asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum VolumeStep {
    Up,
    Down,
    Mute,
}

enum Action {
    Spawn,
    CloseFocused,
    ToggleMaximize,
    /// Cycle focus to the next window.
    CycleWindows,
    /// Cycle focus the other way, back to the window you just came from.
    CycleWindowsBack,
    /// Alt has been let go: the switcher comes down and the selection stands.
    EndSwitch,
    /// Show every window on the workspace at once, or put the overview away.
    ToggleOverview,
    /// Move the overview's selection by a cell.
    StepOverview(i32, i32),
    /// Move the overview's selection to the next window in the list, wrapping.
    CycleOverview(bool),
    /// Close the overview. `true` goes to the window under the selection.
    EndOverview(bool),
    /// Snap the focused window to a half, or fill / restore it.
    Snap(Snap),
    /// Ask the shell to run its i-th launcher. The compositor deliberately does
    /// not know the launcher list — the shell owns it — so this is forwarded
    /// rather than duplicated.
    LaunchNth(usize),
    /// Ask the shell to open its settings panel. Same division of labour: the
    /// shell owns the panel, the compositor owns the key that summons it.
    OpenSettings,
    /// Put the lock screen up.
    ///
    /// The compositor does not lock itself: it asks the shell to, and the
    /// shell locks the session through the protocol. That way there is one
    /// path into the locked state -- a client holding the lock -- rather than
    /// a second, internal one that would have to be kept in step with it.
    Lock,
    /// Take a screenshot, with the tool the image already ships.
    ///
    /// Spawned rather than done here even though the compositor is the only
    /// thing that can read the screen: starx-screenshot asks over the control
    /// socket and owns where the file goes and what it is called. Doing it
    /// here would be a second answer to both.
    Screenshot,
    Suspend,
    /// Ask the shell to change the volume, by a percentage or by muting.
    ///
    /// Forwarded rather than done here for the same reason as the launchers:
    /// the shell is what talks to the sound server and what draws the number,
    /// so it should be the one thing that moves it. A compositor that also
    /// set the volume would be a second writer to a value the bar reports.
    Volume(VolumeStep),
    /// Ask the shell to open the assistant. Same division of labour as the
    /// settings panel: the shell owns the window, the compositor owns the key.
    OpenAssistant,
    /// Ask the shell to open the notification centre, for the same reason: the
    /// compositor never sees a notification and has no list to show.
    OpenCentre,
    /// Ask the shell to toggle the punch-hole Dynamic Island.
    OpenIsland,
    /// Turn the machine off and on again. Ignored when nested; see the arm.
    Restart,
    /// Show a workspace, putting the one on screen away.
    Workspace(usize),
    /// Put the focused window on another workspace and stay where you are.
    SendTo(usize),
    /// Give a panel the keyboard now that it has appeared.
    ///
    /// Queued rather than done during the commit that maps it: deciding needs
    /// the surface's own cached state, and reaching into that from inside a
    /// commit is how the compositor was stopped dead once already.
    FocusLayer(LayerSurface),
    /// Ask a window to be no bigger than this.
    ///
    /// Deferred rather than done on the spot: the decision is made while
    /// handling a commit, and sending a configure there means reaching back
    /// into the surface state the commit is already holding.
    Resize(Window, Size<i32, Logical>),
    /// Press and release a mouse button where the pointer is.
    ///
    /// The last of the three a script needs to drive the desktop the way a
    /// person does. Without it the bar, the start menu and every titlebar
    /// button could only be tested by reading the code.
    InjectClick(u32),
    /// Pick a window up at one point and put it down at another, as a
    /// Super+drag does. From x, y to x, y.
    InjectDrag(f64, f64, f64, f64),
    /// Put the pointer here, as a mouse move would.
    ///
    /// Scrolling and clicking both go to whatever the pointer is over, so
    /// driving either from a script means being able to say where it is.
    InjectPointer(f64, f64),
    /// Scroll by this much, horizontally and vertically, as a wheel would.
    ///
    /// Same purpose as InjectKeys: without it there is no way to check from a
    /// script that scrolling reaches an application, and scrolling was silently
    /// unimplemented for the life of the project.
    InjectAxis(f64, f64),
    /// Press these keycodes in order and release them in reverse, as a chord.
    ///
    /// This exists so a script can drive the desktop the way a person does.
    /// Nothing else can: an app can be started and closed from outside, but
    /// until now there was no way to check that a keyboard shortcut inside one
    /// actually does anything, and twice that gap hid a feature that was simply
    /// never reachable.
    InjectKeys(Vec<u32>),
    /// Press these keys, or let them go, without doing the other half.
    ///
    /// `InjectKeys` is a whole keystroke — down and back up — which cannot
    /// express a gesture that lasts while a key is held. Alt+Tab is exactly
    /// that: the switcher is on screen for as long as Alt is down, and a
    /// script with only whole keystrokes can prove the cycling works and
    /// cannot see the card at all.
    InjectKeyEdge(Vec<u32>, bool),
    /// End the session. What that means depends on the backend, which is why
    /// the shell asks for it rather than deciding.
    Quit,
}

/// Where a snap puts the focused window.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Snap {
    Left,
    Right,
    Fill,
    Restore,
    /// A quarter, reached by dragging into a corner. Top, left.
    Quarter(bool, bool),
}

/// What a Super+drag is doing to the window under the cursor.
#[derive(Clone)]
enum Drag {
    /// Cursor offset within the window, and where on screen the drag began.
    ///
    /// The second point exists for drag-to-edge snapping: a Super+*click* that
    /// happens to land near an edge must not rearrange the desktop, so the
    /// release only snaps if the pointer actually travelled.
    Move(Window, Point<f64, Logical>, Point<f64, Logical>),
    /// Window, its size when the drag started, and where the cursor started.
    Resize(Window, (i32, i32), Point<f64, Logical>),
}

/// How close to an edge a drag has to end to snap there.
///
/// Generous, because it is aimed at with a mouse and the pointer is clamped to
/// the last pixel of the output anyway: the gesture people make is "throw it
/// at the side of the screen", not "place it within four pixels".
const SNAP_EDGE: f64 = 28.0;

/// How far the pointer has to have moved for a release to count as a drag.
///
/// Without this, Super+clicking a window while the cursor happened to be near
/// the left edge would half the window — an action nobody asked for, from a
/// gesture that normally does nothing at all.
const SNAP_MOVED: f64 = 20.0;

/// How far along a side edge still counts as its corner.
///
/// Much larger than `SNAP_EDGE`, and asymmetric on purpose: reaching a corner
/// means being *against* the side (within a few pixels, because the pointer is
/// clamped there) and merely *near* the end of it. A square corner box of 16
/// pixels would be nearly impossible to hit with a mouse.
const SNAP_CORNER: f64 = 96.0;

/// Which edge, if any, a drag ended against.
///
/// The order matters and follows what every desktop with this gesture does:
/// the sides are checked first, and a side near its end is a quarter rather
/// than a half. Only the top away from both corners fills the screen — top is
/// where a maximise gesture lives, but the top-left corner means "quarter",
/// not "maximise, and I happened to be at the left".
fn snap_for(at: Point<f64, Logical>, from: Point<f64, Logical>, size: Size<i32, Logical>) -> Option<Snap> {
    let moved = (at.x - from.x).abs().max((at.y - from.y).abs());
    if moved < SNAP_MOVED {
        return None;
    }
    let bottom = (size.h - 1) as f64;
    let right = (size.w - 1) as f64;
    let side = if at.x <= SNAP_EDGE {
        Some(true)
    } else if at.x >= right - SNAP_EDGE {
        Some(false)
    } else {
        None
    };
    if let Some(left) = side {
        if at.y <= SNAP_CORNER {
            return Some(Snap::Quarter(true, left));
        }
        if at.y >= bottom - SNAP_CORNER {
            return Some(Snap::Quarter(false, left));
        }
        return Some(if left { Snap::Left } else { Snap::Right });
    }
    if at.y <= SNAP_EDGE {
        return Some(Snap::Fill);
    }
    None
}

struct Starx {
    compositor_state: CompositorState,
    xdg_shell_state: XdgShellState,
    shm_state: ShmState,
    seat_state: SeatState<Self>,
    data_device_state: DataDeviceState,
    /// Select-to-copy, middle-click-to-paste.
    ///
    /// A separate protocol from the clipboard and a separate buffer: copying
    /// with Ctrl+C must not disturb what is under the middle button, and
    /// selecting text must not overwrite what somebody copied. Terminals lean
    /// on this hard, and its absence reads as the middle button being broken.
    primary_selection_state: PrimarySelectionState,
    _output_manager_state: OutputManagerState,
    layer_shell_state: WlrLayerShellState,
    foreign_toplevel_list: ForeignToplevelListState,
    seat: Seat<Self>,

    socket: String,
    /// The shell process, so it can be supervised.
    bar: Option<std::process::Child>,
    bar_restarts: u32,
    /// Everything else this process started and has not yet seen exit: the
    /// terminals, the browsers, the sound stack. Held so that each can be
    /// reaped when it ends. They used to be dropped on the floor, and a child
    /// that exits without being waited for stays in the process table as a
    /// zombie for the life of its parent -- one for every window ever closed.
    children: Vec<std::process::Child>,
    reaped_at: std::time::Instant,
    ctl: Option<UnixDatagram>,
    /// The socket answers go out on, for everybody but the shell.
    ///
    /// Not `ctl`, because of how a datagram socket is charged: a datagram that
    /// has been sent and not yet read counts against the *sender's* send
    /// buffer, and `ctl` is also what talks to the shell. While the screen is
    /// off the shell gets no frame callbacks and never reads, so everything the
    /// compositor tells it piles up, and after about two hundred kilobytes --
    /// a hundred and sixty Alt+Tab reports with a dozen windows -- `ctl` could
    /// send nothing at all. That included the replies to `starxctl` and to the
    /// agent, so a blanked machine stopped answering its own control socket
    /// until a key or a pointer woke the screen. Replies on a socket of their
    /// own are charged to it instead.
    replies: Option<UnixDatagram>,
    /// When to say everything to the shell again, after the screen has come
    /// back: it missed whatever was sent while it could not listen.
    resync_at: Option<std::time::Instant>,
    /// Address the shell bound, learned from its first message.
    shell_addr: Option<std::os::unix::net::SocketAddr>,
    /// Last focus we reported, so we only send on change.
    reported_focus: String,
    space: Space<Window>,
    /// The Alt+Tab currently being held down, if any. See `Switch`.
    switcher: Option<Switch>,
    /// The overview, if it is up. See `Over` and `overview.rs`.
    over: Option<Over>,
    /// What the pointer should look like. Clients set this when the pointer
    /// enters them -- a text field asks for an I-beam, an edge for a resize
    /// arrow -- and it is the compositor that has to draw the result.
    cursor_status: CursorImageStatus,
    /// Something has changed that the screen has not been shown yet.
    ///
    /// The DRM backend draws only when this is set; see the gate in `drm.rs`
    /// for why an idle redraw is not merely wasted work. Set for client
    /// content by `commit` below -- on a buffer being attached, not on any
    /// commit, because the shell commits on every frame callback to keep its
    /// clock ticking, which would make this always true and mean nothing.
    dirty: bool,
    /// Who had the keyboard before a panel took it, so it can be handed back.
    layer_focus_return: Option<WlSurface>,
    /// Windows that are still open but not on screen.
    ///
    /// They stay out of the Space so nothing draws or focuses them, and keep
    /// their published handle so the bar still lists them -- which is what the
    /// user clicks to bring one back.
    minimized: Vec<Window>,
    /// Windows belonging to a workspace that is not the one on screen.
    ///
    /// The same trick as `minimized`: out of the Space, so nothing draws,
    /// focuses or hit-tests them, but still open and still published, so the
    /// bar keeps listing them and clicking one brings back both the window
    /// and the workspace it is on. `parked[current]` is always empty -- the
    /// current workspace's windows are the ones in the Space.
    ///
    /// Each carries where it was, rather than leaving that to the `Restore`
    /// cell every window already has. That cell is what un-maximising reads,
    /// and writing the position of a maximised window into it -- which is
    /// where a maximised window is, in the corner under the bar -- would mean
    /// a window maximised, moved to another workspace and brought back could
    /// never be un-maximised to anywhere but the corner.
    parked: Vec<Vec<(Window, Point<i32, Logical>)>>,
    /// Which wallpaper is on. Held here rather than in the render cache
    /// because the cache belongs to a backend and the control socket only
    /// reaches state; the cache compares against this and redraws.
    wallpaper: wallpaper::Style,
    /// Which workspace is on screen, counted from zero.
    current: usize,
    /// A screenshot asked for over the control socket, taken on the next frame.
    ///
    /// The --screenshot flag fires on a frame count, which is a poor clock: the
    /// render loop throttles itself when nothing is moving, so the same count
    /// lands at wildly different moments depending on what is on screen. A test
    /// that wants a picture of a particular moment has to be able to say when.
    shot_request: Option<String>,
    /// Needed to tell a client it holds the selection.
    display_handle: DisplayHandle,
    /// The clipboard, when the desktop itself holds it (`clipboard set`).
    clip_text: Option<String>,
    /// What the window holding the clipboard offers it as; empty when no
    /// window does.
    clip_mimes: Vec<String>,
    /// Menus, dropdowns and tooltips. They are not windows and never enter the
    /// Space: each one belongs to the surface that opened it, and is drawn as
    /// part of that window.
    popups: PopupManager,
    output: Output,
    pointer_loc: Point<f64, Logical>,
    drag: Option<Drag>,
    pending: Vec<Action>,
    /// Somebody asked for the screen to go off, or come back on.
    ///
    /// A request rather than a call, because only the DRM backend can do it --
    /// DPMS is a property of a real connector, and there is no such thing to
    /// set when the compositor is a window inside someone else's desktop. The
    /// loop that owns the display takes this and acts on it; the winit loop
    /// leaves it alone, which is the honest behaviour rather than a silent
    /// no-op pretending to have worked.
    blank_request: Option<bool>,

    /// A screen resolution asked for over the control socket, as width and
    /// height in pixels and an optional refresh in Hz.
    ///
    /// A request rather than a call, for the same reason `blank_request` is
    /// one: a mode belongs to a real connector, and there is no such thing to
    /// set when the compositor is a window inside somebody else's desktop. The
    /// loop that owns the display takes this and acts on it; the winit loop
    /// leaves it alone, which is the honest behaviour rather than a no-op
    /// pretending to have worked.
    mode_request: Option<(u16, u16, Option<u32>)>,
    /// What the display says it can do, published by whichever backend knows.
    ///
    /// Empty under winit, where there is no connector to ask and the window's
    /// size is the host's business.
    modes: Vec<(u16, u16, u32)>,

    /// The screen is locked, and by what.
    ///
    /// `Some` from the moment a client asks until it releases the lock, which
    /// is the whole point: the protocol says a compositor must stay locked if
    /// the locking client dies, so this outliving its owner is correct
    /// behaviour and not a leak to be tidied up.
    lock: Option<LockState>,
    lock_state: SessionLockManagerState,
    /// True while a password is being checked.
    ///
    /// One at a time, deliberately. Checking happens on its own thread, and
    /// this socket is reachable by anything running as this user -- so without
    /// a gate, a loop sending `unlock` spawns threads as fast as it can write
    /// datagrams. Shared with the worker, which clears it when it is done.
    unlock_busy: Arc<AtomicBool>,
    /// Whether this account has a password, and so whether the screen can be
    /// locked at all.
    ///
    /// `LOCKABLE_UNKNOWN` until the probe started in `main` answers, then
    /// `LOCKABLE_YES`, `LOCKABLE_NO`, or `LOCKABLE_OPEN` (no password, and the
    /// screen locks without asking for one: see `auth::lock_policy`). Unknown
    /// counts as yes: the probe takes
    /// a couple of seconds and the first lock request is minutes away, so the
    /// only way to see unknown is to press Super+L immediately after login --
    /// and putting the screen up is the safe answer to a question not yet
    /// settled.
    lockable: Arc<AtomicU8>,
    /// Sleep was asked for and the screen is being locked first.
    ///
    /// Holds the moment the request was made, so a shell that never answers
    /// cannot leave the power button doing nothing at all -- see
    /// `apply_actions`, which sleeps anyway once this runs out.
    suspend_at: Option<std::time::Instant>,
    /// Failed attempts, so the delay before the next one can grow.
    ///
    /// Shared rather than owned because the worker reads it to decide how long
    /// to wait and writes the new value back, all off the event loop.
    lock_failures: Arc<AtomicU32>,
    spawned: usize,
    /// Set when the session should end. The loop checks it rather than exiting
    /// from wherever the request arrived, so the frame in progress finishes and
    /// clients are flushed before the socket goes away.
    quit: bool,
    /// Windows that have gone, still being drawn on the way out.
    ///
    /// A destroyed surface has no buffer to render, so a closing animation has
    /// to hold onto something. GlesTexture is refcounted, so keeping a clone of
    /// the last one the surface committed keeps the pixels alive after the
    /// client and its surface are both gone.
    closing: Vec<anim::Ghost>,
    /// How far in the overview is: 0 is the desktop, 1 is the grid.
    ///
    /// On a spring, not a timed curve, so that putting the overview away while
    /// it is still opening turns it around where it is instead of snapping to
    /// the start of a new animation.
    over_p: starx_motion::Chase,
    /// The overview that has just been put away, kept while its windows fly
    /// back to where they were. `over` itself is `None` the instant the
    /// overview closes -- everything that asks "is it up?" for input should
    /// get the answer no -- so the picture has to be held somewhere else.
    over_ghost: Option<Over>,
    /// Where each window's chip is in the bar, as the shell last told us, by
    /// the id the toplevel list gave it. A minimised window flies there and a
    /// restored one comes out of it. Screen coordinates, logical pixels.
    chips: HashMap<String, anim::Rectf>,
    /// When the desktop was last uncovered -- the session starting, or the lock
    /// screen being cleared -- so it can come up out of black instead of
    /// appearing between one frame and the next.
    reveal_at: Option<std::time::Instant>,
    /// When the lock screen went up, so it can fade in over black.
    lock_at: Option<std::time::Instant>,
    /// When the wallpaper last changed, so the old one can fade into the new.
    wallpaper_at: Option<std::time::Instant>,
    /// Which renderer the textures above belong to. Needed to fetch a texture
    /// out of a surface, and only obtainable from the renderer itself, which
    /// the destroy handler does not have.
    context_id: Option<ContextId<GlesTexture>>,
    /// True when Starx is a window inside another compositor. Nested, quitting
    /// means closing that window; on real hardware it means powering the
    /// machine off, and confusing the two would shut down the host.
    nested: bool,
}

impl Starx {
    /// Re-lay the desktop after the output changed size.
    ///
    /// Both backends need this and neither had it. Changing the output's mode
    /// tells clients the screen is a different size, and stops there: the bar
    /// is a layer surface still anchored to a width that no longer exists, a
    /// maximised window is still holding the old screen's dimensions because
    /// nothing has told it otherwise, and the pointer can be sitting outside
    /// the screen it is drawn on.
    ///
    /// The winit backend reached this the ordinary way -- someone drags the
    /// window's corner. The DRM one reaches it when a display changes mode
    /// under us, which on a VM is what resizing the VM's window does.
    pub fn output_resized(&mut self) {
        // Arranging is what recomputes the exclusive zone for the new width;
        // everything below reads the result, so it has to happen first. Scoped
        // because the map is a borrow of the output and the space work below
        // needs one of its own.
        let zone = {
            let mut map = layer_map_for_output(&self.output);
            map.arrange();
            map.non_exclusive_zone()
        };

        // The whole output, which is what fullscreen means and maximised does
        // not: `Managed` covers both, and sizing them the same way would quietly
        // take a fullscreen window out of fullscreen every time the screen
        // changed -- shrunk to the work area and moved down by the bar's
        // reservation, which is precisely the thing fullscreen does not observe.
        let full = self
            .output
            .current_mode()
            .map(|m| m.size.to_logical(1))
            .unwrap_or(zone.size);

        let windows: Vec<Window> = self.space.elements().cloned().collect();
        for window in windows {
            if Managed::get(&window) {
                // It was handed a size once and has no way to find out that the
                // screen it was measured against is gone, so it keeps drawing at
                // the old one -- either short of the edges or off them.
                //
                // Read back from the pending state, which is where
                // fullscreen_request put it, so the two cannot disagree.
                if let Some(toplevel) = window.toplevel() {
                    let fs = toplevel.with_pending_state(|state| {
                        state.states.contains(xdg_toplevel::State::Fullscreen)
                    });
                    let size = if fs { full } else { zone.size };
                    toplevel.with_pending_state(|state| state.size = Some(size));
                    morph(&window);
                    toplevel.send_pending_configure();
                    self.space
                        .map_element(window, if fs { (0, 0).into() } else { zone.loc }, false);
                } else {
                    self.space.map_element(window, zone.loc, false);
                }
                continue;
            }

            // Everything else keeps its size and its place, unless its place is
            // no longer on the screen. Moving windows that are still visible
            // would rearrange somebody's desktop for them.
            let Some(geo) = self.space.element_geometry(&window) else {
                continue;
            };
            let max_x = zone.loc.x + (zone.size.w - geo.size.w).max(0);
            let max_y = zone.loc.y + (zone.size.h - geo.size.h).max(0);
            let x = geo.loc.x.clamp(zone.loc.x, max_x);
            let y = geo.loc.y.clamp(zone.loc.y, max_y);
            if (x, y) != (geo.loc.x, geo.loc.y) {
                self.space.map_element(window, (x, y), false);
            }
        }

        // The pointer is remembered as a coordinate, not as a fraction of the
        // screen, so a screen that just got smaller can leave it outside.
        if let Some(mode) = self.output.current_mode() {
            let w = (mode.size.w as f64 - 1.0).max(0.0);
            let h = (mode.size.h as f64 - 1.0).max(0.0);
            self.pointer_loc.x = self.pointer_loc.x.clamp(0.0, w);
            self.pointer_loc.y = self.pointer_loc.y.clamp(0.0, h);
        }

        self.dirty = true;
    }

    /// Keep a window's last frame so it can be drawn on its way out.
    ///
    /// Silently does nothing if the texture cannot be had — a window that was
    /// never rendered has none, and a close that simply does not animate is
    /// better than one that panics.
    fn remember_for_closing(&mut self, window: &Window) {
        self.leave_behind(window, anim::Leave::Close);
    }

    /// Leave a copy of a window's last picture on screen while it goes: closed,
    /// minimised into the bar, or carried off with its workspace.
    ///
    /// Everything here comes from the copy taken while rendering, nothing from
    /// the window itself. A toplevel is destroyed because the client went away,
    /// and its surface goes with it -- element_location still answers, but
    /// geometry() is all zeroes by this point, which is how the first version
    /// of this silently skipped every close it was written for.
    fn leave_behind(&mut self, window: &Window, kind: anim::Leave) {
        let Some((texture, shown, margin, size)) = window
            .user_data()
            .get::<anim::WinAnim>()
            .and_then(|a| a.leaving())
        else {
            return;
        };

        if size.w <= 0 || size.h <= 0 {
            return;
        }

        let screen_w = self
            .output
            .current_mode()
            .map(|m| m.size.w as f32)
            .unwrap_or(1280.0);
        self.closing.push(anim::Ghost {
            texture,
            id: Id::new(),
            shadow_ids: ids9(),
            size,
            margin,
            motion: anim::Motion { from: shown, born: std::time::Instant::now(), kind, screen_w },
        });
        self.dirty = true;
    }

    /// Take the shell's list of chip rectangles: groups of `id x y w h`.
    ///
    /// Anything that does not parse is skipped rather than fatal -- the shell
    /// and the compositor are restarted independently, and a half-written
    /// message from one must not be able to disturb the other.
    fn set_chips(&mut self, rest: &str) {
        let mut chips = HashMap::new();
        let mut words = rest.split_whitespace();
        while let Some(id) = words.next() {
            let mut n = [0.0_f32; 4];
            let mut ok = true;
            for slot in n.iter_mut() {
                match words.next().and_then(|w| w.parse::<f32>().ok()) {
                    Some(v) if v.is_finite() => *slot = v,
                    _ => ok = false,
                }
            }
            if ok && n[2] > 0.0 && n[3] > 0.0 {
                chips.insert(id.to_string(), anim::Rectf::new(n[0], n[1], n[2], n[3]));
            }
        }
        self.chips = chips;
    }

    /// Where the bar keeps this window, for it to fly into or out of.
    ///
    /// The shell says where every chip is (`chips`), by the id the toplevel
    /// list gave it. A window the shell has not placed -- one that arrived in
    /// the frame before the shell redrew, or a desktop with no shell at all --
    /// goes to the middle of the bottom edge, which is where the bar is.
    fn chip_for(&self, window: &Window) -> anim::Rectf {
        let id = window
            .user_data()
            .get::<Published>()
            .map(|p| p.handle.identifier());
        if let Some(r) = id.and_then(|id| self.chips.get(&id)) {
            return *r;
        }
        let (w, h) = self
            .output
            .current_mode()
            .map(|m| (m.size.w as f32, m.size.h as f32))
            .unwrap_or((1280.0, 800.0));
        anim::Rectf::new(w * 0.5 - 40.0, h - 44.0, 80.0, 28.0)
    }

    /// Drop the ghosts whose animation has finished.
    fn prune_closing(&mut self) {
        self.closing.retain(|g| g.alive());
        // The overview that has finished flying home is no longer worth holding.
        if self.over_ghost.is_some()
            && self.over.is_none()
            && self.over_p.settled(std::time::Instant::now())
        {
            self.over_ghost = None;
            self.dirty = true;
        }
    }

    /// The window backing a toplevel, for the requests that arrive as protocol
    /// objects rather than as input.
    fn window_for(&self, surface: &ToplevelSurface) -> Option<Window> {
        self.space
            .elements()
            .find(|w| w.toplevel().map(|t| t == surface).unwrap_or(false))
            .cloned()
    }

    fn window_under(&self, point: Point<f64, Logical>) -> Option<(Window, Point<i32, Logical>)> {
        self.space
            .element_under(point)
            .map(|(w, loc)| (w.clone(), loc))
    }


    /// The surface under a point, shell layers included: overlay and top above
    /// the windows, bottom and background beneath them.
    fn surface_under(&self, point: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
        // Locked: the lock surface, or nothing.
        //
        // Everything below this looks in the layer map and the window space,
        // and both are full of the session. Without it, moving the mouse over
        // a locked screen sends enter and motion events to whatever window is
        // under the pointer -- a browser, a terminal -- which is input handed
        // to an application the person at the keyboard has not been let near.
        //
        // The same early return as `build_elements`, for the same reason and
        // in the same direction: no lock surface means no target, never a
        // fall-through to the desktop.
        //
        // The location returned is the surface's own, which for a lock surface
        // is the origin: it is given the whole output and placed there.
        if let Some(lock) = self.lock.as_ref() {
            let surface = lock.surfaces.first()?;
            let _ = point;
            return Some((surface.wl_surface().clone(), (0.0, 0.0).into()));
        }

        let map = layer_map_for_output(&self.output);
        let layer_hit = |layers: &[WlrLayer]| {
            layers.iter().find_map(|l| {
                let layer = map.layer_under(*l, point)?;
                let geo = map.layer_geometry(layer)?;
                let (s, loc) = layer.surface_under(point - geo.loc.to_f64(), WindowSurfaceType::ALL)?;
                Some((s, (geo.loc + loc).to_f64()))
            })
        };

        if let Some(hit) = layer_hit(&[WlrLayer::Overlay, WlrLayer::Top]) {
            return Some(hit);
        }
        if let Some((w, wloc)) = self
            .space
            .element_under(point)
            .map(|(w, loc)| (w.clone(), loc))
        {
            if let Some((s, sloc)) = w.surface_under(point - wloc.to_f64(), WindowSurfaceType::ALL) {
                return Some((s, (wloc + sloc).to_f64()));
            }
        }
        layer_hit(&[WlrLayer::Bottom, WlrLayer::Background])
    }

    fn focused_window(&self) -> Option<Window> {
        let surface = self.seat.get_keyboard()?.current_focus()?;
        self.space
            .elements()
            .find(|w| {
                w.wl_surface()
                    .map(|s| *s == surface)
                    .unwrap_or(false)
            })
            .cloned()
    }

    /// Find the window whose published handle carries `id`.
    fn window_by_id(&self, id: &str) -> Option<Window> {
        let matches = |w: &&Window| {
            w.user_data()
                .get::<Published>()
                .map(|p| p.handle.identifier() == id)
                .unwrap_or(false)
        };
        // Minimised windows are searched too: the whole point of the bar chip
        // is to bring one back, and it is not in the Space to be found.
        self.space
            .elements()
            .find(matches)
            .or_else(|| self.minimized.iter().find(matches))
            // And windows on the other workspaces, for the same reason: the
            // bar lists every window there is, so every one of them has to be
            // reachable by the id it was listed under.
            .or_else(|| self.parked.iter().flatten().map(|(w, _)| w).find(matches))
            .cloned()
    }

    /// Put a window back on screen, if it was minimised.
    ///
    /// It comes back on the workspace you are looking at, not the one it was
    /// minimised from. A minimised window is off every workspace while it is
    /// down -- it has a chip in the bar and nothing else -- and un-minimising
    /// one only to be told it is somewhere else would be a strange answer to
    /// clicking it.
    fn restore_window(&mut self, window: &Window) -> bool {
        let Some(i) = self.minimized.iter().position(|w| w == window) else {
            return false;
        };
        let window = self.minimized.remove(i);
        let at = window
            .user_data()
            .get::<Restore>()
            .and_then(|r| r.0.get())
            .unwrap_or_else(|| (60, 50).into());
        // It comes out of the chip it went into, not out of nothing.
        let chip = self.chip_for(&window);
        if let Some(a) = window.user_data().get::<anim::WinAnim>() {
            a.arrive_from(std::time::Instant::now(), Some(chip));
        }
        self.space.map_element(window, at, true);
        // The mask counts what is in the Space, and a window coming back out
        // of the bar is one more thing in it.
        self.report_workspace();
        self.dirty = true;
        true
    }

    /// Show a different workspace. Returns whether anything moved.
    fn show_workspace(&mut self, n: usize) -> bool {
        // The overview is a layout of the windows on one workspace, computed
        // when it opened. Carrying it across a switch would leave tiles
        // pointing at windows that are no longer on screen and no tile for the
        // ones that now are.
        if self.over.is_some() {
            self.close_overview(false);
        }

        if n >= workspaces() || n == self.current {
            return false;
        }
        // A drag in progress is dropped rather than carried across.
        //
        // Pointer motion writes the dragged window's position straight into
        // the Space every frame, so a drag still running after the switch
        // would map a window that is now parked -- leaving it in the Space and
        // in parked[] at once, and drawing it twice the next time you came
        // back. Nobody means to drag a window through a workspace switch.
        self.drag = None;

        // Where each window sits is read before it leaves the Space; once it
        // is out there is no location to ask for, and the whole workspace
        // would come back stacked in one corner.
        let leaving: Vec<(Window, Point<i32, Logical>)> = self
            .space
            .elements()
            .cloned()
            .map(|w| {
                let at = self.space.element_location(&w).unwrap_or_else(|| (60, 50).into());
                (w, at)
            })
            .collect();
        // The desktop slides: this workspace's windows leave toward the side
        // the new one is on, and the new one's arrive from it. `dir` is +1 when
        // the destination is to the right.
        let dir = if n > self.current { 1.0 } else { -1.0 };
        let now = std::time::Instant::now();
        for (window, _) in &leaving {
            self.leave_behind(window, anim::Leave::Slide(dir));
            self.space.unmap_elem(window);
        }
        self.parked[self.current] = leaving;
        self.current = n;

        // Mapped back in the order they were parked, which is the order the
        // Space had them in: bottom to top, so the window that was on top is
        // on top again and is the one the keyboard goes to below.
        for (window, at) in std::mem::take(&mut self.parked[n]) {
            if let Some(a) = window.user_data().get::<anim::WinAnim>() {
                a.slide_in(now, dir);
            }
            self.space.map_element(window, at, true);
        }
        self.dirty = true;

        // The keyboard follows the screen. Left alone it stays pointed at a
        // window that is no longer visible, and everything typed after the
        // switch disappears into it.
        let next = self.space.elements().last().cloned();
        if let Some(kb) = self.seat.get_keyboard() {
            let focus = next.and_then(|w| w.wl_surface().map(|s| s.into_owned()));
            kb.set_focus(self, focus, SERIAL_COUNTER.next_serial());
        }
        self.report_workspace();
        true
    }

    /// Move a window to another workspace without going there.
    ///
    /// Following it would leave you looking at the window instead of at the
    /// work you cleared it away from, which is the opposite of what sending it
    /// away asks for. The marks in the bar are what say where it went.
    fn park_window(&mut self, window: &Window, n: usize) -> bool {
        if n >= workspaces() || n == self.current {
            return false;
        }
        let Some(at) = self.space.element_location(window) else {
            return false;
        };
        // Same reason as in show_workspace: a window being dragged out from
        // under the pointer would be written back into the Space by the next
        // motion event.
        let dragged = self.drag.as_ref().map(|d| match d {
            Drag::Move(w, _, _) => w.clone(),
            Drag::Resize(w, _, _) => w.clone(),
        });
        if dragged.as_ref() == Some(window) {
            self.drag = None;
        }
        // Sent off toward the workspace it is going to, so it is visibly
        // somewhere rather than simply gone: the destination is to the right
        // when `n` is greater, and a ghost exits opposite to its `dir`.
        let off = if n > self.current { -1.0 } else { 1.0 };
        self.leave_behind(window, anim::Leave::Slide(off));
        self.space.unmap_elem(window);
        self.parked[n].push((window.clone(), at));

        let next = self.space.elements().last().cloned();
        if let Some(kb) = self.seat.get_keyboard() {
            let focus = next.and_then(|w| w.wl_surface().map(|s| s.into_owned()));
            kb.set_focus(self, focus, SERIAL_COUNTER.next_serial());
        }
        self.report_workspace();
        true
    }

    /// Which workspace a window is parked on, if it is on one at all.
    fn workspace_of(&self, window: &Window) -> Option<usize> {
        (0..workspaces()).find(|&i| self.parked[i].iter().any(|(w, _)| w == window))
    }

    /// Bring a parked window's workspace to the screen, if it is on one.
    fn unpark_window(&mut self, window: &Window) -> bool {
        match self.workspace_of(window) {
            Some(n) => self.show_workspace(n),
            None => false,
        }
    }

    /// One character per workspace: 1 if it holds a window, 0 if it is empty.
    fn workspace_mask(&self) -> String {
        (0..workspaces())
            .map(|i| {
                let held = if i == self.current {
                    self.space.elements().count()
                } else {
                    self.parked[i].len()
                };
                if held > 0 { '1' } else { '0' }
            })
            .collect()
    }

    /// `workspace <n> <mask>`, and then the desktop's name when the session
    /// named its desktops. A third field rather than a new message, so a
    /// reader that takes the first two -- the shell's -- is unchanged.
    fn workspace_report(&self) -> String {
        let mut s = format!("workspace {} {}", self.current + 1, self.workspace_mask());
        if !desktop_names().is_empty() {
            s.push(' ');
            s.push_str(&desktop_name(self.current));
        }
        s
    }

    /// Tell the shell which workspace is on screen and which ones hold windows.
    ///
    /// Pushed for the same reason focus is: the bar cannot see the Space, and a
    /// workspace you switched away from with nothing on screen saying so is
    /// indistinguishable from every window having closed itself.
    fn report_workspace(&mut self) {
        // Which windows are not here goes with it. The bar lists every window
        // there is -- that is what the protocol it reads gives it -- so
        // without this it shows a chip for a window that is not on screen and
        // gives no sign of the difference, and clicking one moves the whole
        // desktop out from under you with no warning.
        //
        // Ids, not a count: the bar has to know which chips, and it has no
        // other way to ask. Sent even when the list is empty, because
        // "nothing is elsewhere" is exactly the state that has to arrive for
        // the dimming to come back off.
        let ids: Vec<String> = self
            .parked
            .iter()
            .flatten()
            .filter_map(|(w, _)| w.user_data().get::<Published>())
            .map(|p| p.handle.identifier())
            .collect();
        let msgs = [
            self.workspace_report(),
            format!("elsewhere {}", ids.join(" ")),
        ];
        if let (Some(ctl), Some(addr)) = (self.ctl.as_ref(), self.shell_addr.as_ref()) {
            if let Some(path) = addr.as_pathname() {
                for msg in &msgs {
                    let _ = ctl.send_to(msg.as_bytes(), path);
                }
            }
        }
    }

    /// Say everything the shell may have missed.
    ///
    /// For the moment after the screen has come back. While it was off the
    /// shell was not drawing, so it was not reading either, and whatever the
    /// compositor sent in the meantime either sat in a queue that may now be
    /// full or was dropped on the floor. It is sent a little *after* the wake
    /// (`resync_at`), once the shell has been given frame callbacks and has had
    /// the chance to empty that queue; sent at the instant of the wake it would
    /// meet a full one.
    fn resync_shell(&mut self) {
        self.reported_focus.clear();
        self.report_workspace();
        self.report_focus();
        self.report_overview();
        // Whether it is up or not: "off" is the message that matters most. The
        // shell keeps drawing the last card it was told about, and the one that
        // would take it down is exactly what was dropped behind the full queue
        // -- found when a machine woken after a flood still showed an Alt+Tab
        // card for a gesture that had ended ten minutes earlier.
        self.report_switcher();
    }

    /// Say one thing to the shell, if it is listening. Best effort by
    /// design: the shell not being there is an ordinary state (it restarts,
    /// and the compositor outlives it), not a failure worth handling.
    fn tell_shell(&self, msg: &str) {
        if let (Some(ctl), Some(addr)) = (self.ctl.as_ref(), self.shell_addr.as_ref()) {
            if let Some(path) = addr.as_pathname() {
                let _ = ctl.send_to(msg.as_bytes(), path);
            }
        }
    }

    /// A socket and address a background thread can answer the shell on.
    ///
    /// `try_clone` gives the thread its own handle rather than a borrow of the
    /// compositor, so nothing it does has to outlive a `&self`. `None` means
    /// the shell has never spoken to us and there is nobody to answer.
    fn shell_reply(&self) -> Option<(UnixDatagram, std::path::PathBuf)> {
        let sock = self.ctl.as_ref()?.try_clone().ok()?;
        let path = self.shell_addr.as_ref()?.as_pathname()?.to_path_buf();
        Some((sock, path))
    }

    /// `clipboard`: the text on the clipboard. Answered here when the desktop
    /// holds it or nobody does; when a window holds it, the window is asked to
    /// write it into a pipe and a thread answers `from` once it has (or after
    /// 3 s), so a slow or hung window never stops the desktop drawing.
    fn clipboard_get(&mut self, from: Option<&std::path::PathBuf>) -> Option<String> {
        if let Some(text) = &self.clip_text {
            return Some(format!("clipboard\n{text}"));
        }
        let Some(mime) = CLIP_MIMES.iter().find(|m| self.clip_mimes.iter().any(|o| o == *m)) else {
            // Nothing copied, or only pictures and files: no text either way.
            return Some("clipboard\n".into());
        };
        let Some(from) = from.cloned() else { return None };
        let Some(sock) = self
            .replies
            .as_ref()
            .or(self.ctl.as_ref())
            .and_then(|c| c.try_clone().ok())
        else {
            return Some("err clipboard: no socket to answer on".into());
        };
        let (rd, wr) = match std::io::pipe() {
            Ok(p) => p,
            Err(e) => return Some(format!("err clipboard: pipe: {e}")),
        };
        let seat = self.seat.clone();
        // Our copy of the write end goes once the request is on its way, so
        // the reader sees the end of the text when the window closes its own.
        if let Err(e) = request_data_device_client_selection(&seat, mime.to_string(), OwnedFd::from(wr)) {
            return Some(format!("err clipboard: {e:?}"));
        }
        let spawned = std::thread::Builder::new().name("starx-clip".into()).spawn(move || {
            let reply = match read_pipe(rd, CLIP_MAX, std::time::Duration::from_secs(3)) {
                Ok(bytes) => format!("clipboard\n{}", String::from_utf8_lossy(&bytes)),
                Err(e) => format!("err clipboard: {e}"),
            };
            let _ = sock.send_to(reply.as_bytes(), &from);
        });
        match spawned {
            Ok(_) => None,
            Err(e) => Some(format!("err clipboard: {e}")),
        }
    }

    /// Note where a window is now, so it can be put back there later.
    fn remember_place(&mut self, window: &Window) {
        if let Some(at) = self.space.element_location(window) {
            window
                .user_data()
                .insert_if_missing(Restore::default);
            if let Some(r) = window.user_data().get::<Restore>() {
                r.0.set(Some(at));
            }
        }
    }

    /// Note the size a window chose for itself, before we take that choice away.
    ///
    /// Only the first time: snapping left, then right, then into a corner is
    /// three sizes forced in a row, and the one worth keeping is the one the
    /// window had before any of them. Overwriting on each would mean dragging a
    /// window off the screen edge gave it back "half the screen" as its idea of
    /// its own size.
    fn remember_size(&mut self, window: &Window) {
        window.user_data().insert_if_missing(Restore::default);
        let Some(r) = window.user_data().get::<Restore>() else { return };
        if r.1.get().is_some() {
            return;
        }
        // What the window is heading for, not what it is showing. Within a
        // single gesture a window can be handed its own size back and then
        // snapped again before it has drawn one frame at either -- reading the
        // geometry there writes down the size it is on its way *out* of, and
        // three snaps in a row would end with "its own size" meaning "half the
        // screen". Pending state is the honest answer; geometry is the fallback
        // for a window nobody has sized yet, which is the common case.
        let heading = window
            .toplevel()
            .and_then(|t| t.with_pending_state(|s| s.size));
        let size = heading.unwrap_or_else(|| window.geometry().size);
        if size.w > 0 && size.h > 0 {
            r.1.set(Some(size));
        }
    }

    /// Give a window back the size it chose for itself, and say what that was.
    ///
    /// `None` when the compositor was not holding it at a size, which is the
    /// ordinary case: dragging a window that is merely sitting there must not
    /// resize it.
    fn unsnap(&mut self, window: &Window) -> Option<Size<i32, Logical>> {
        let was = window.user_data().get::<Restore>().and_then(|r| r.1.take())?;
        let toplevel = window.toplevel()?;
        toplevel.with_pending_state(|st| {
            st.size = Some(was);
            st.states.unset(xdg_toplevel::State::Maximized);
        });
        morph(window);
        toplevel.send_pending_configure();
        Managed::set(window, false);
        Some(was)
    }

    /// Carry the window being dragged to the pointer.
    ///
    /// Both backends deliver motion, and they deliver it differently -- winit
    /// sends an absolute position, libinput a delta -- so this lives here
    /// rather than in either of them: a drag behaviour written into one and not
    /// the other is a difference nobody would find until they ran the real
    /// thing, and this project has already paid for that lesson twice.
    ///
    /// Returns whether there was a move drag to carry.
    fn drag_move_to(&mut self, loc: Point<f64, Logical>) -> bool {
        let Some(Drag::Move(window, offset, from)) = self.drag.clone() else {
            return false;
        };
        // Pull a snapped window off its edge and it comes back to its own size,
        // mid-gesture, under the hand. Without this the only way out of a snap
        // was Super+Down, and dragging a maximised window slid a screen-sized
        // window about instead of picking a normal one up.
        let mut offset = offset;
        if (loc.x - from.x).abs().max((loc.y - from.y).abs()) >= SNAP_MOVED {
            let now = window.geometry().size;
            if let Some(was) = self.unsnap(&window) {
                offset = Self::grab_after_unsnap(was, now, offset);
                self.drag = Some(Drag::Move(window.clone(), offset, from));
            }
        }
        let pos = ((loc.x - offset.x) as i32, (loc.y - offset.y) as i32);
        self.space.map_element(window, pos, true);
        true
    }

    /// Where the cursor should sit inside a window that just shrank under it.
    ///
    /// Keeping the same *fraction* across the width rather than the same number
    /// of pixels: grab a maximised window near its right edge, pull it off the
    /// top, and the pixel offset would put the cursor past the right side of
    /// the restored window, which throws it left with a jerk. The fraction
    /// keeps the hand where it was on the window.
    fn grab_after_unsnap(
        was: Size<i32, Logical>,
        now: Size<i32, Logical>,
        grab: Point<f64, Logical>,
    ) -> Point<f64, Logical> {
        let fx = if now.w > 0 { (grab.x / now.w as f64).clamp(0.0, 1.0) } else { 0.5 };
        (
            (fx * was.w as f64).clamp(0.0, (was.w - 1).max(0) as f64),
            grab.y.clamp(0.0, (was.h - 1).max(0) as f64),
        )
            .into()
    }

    /// Drain any pending shell commands. Called once per frame.
    fn drain_control(&mut self) {
        // Read everything pending first: acting on a command needs &mut self,
        // which cannot coexist with the borrow on self.ctl.
        let mut msgs: Vec<(String, Option<std::path::PathBuf>)> = Vec::new();
        let mut peer = None;
        if let Some(ctl) = self.ctl.as_ref() {
            // Big enough for a sentence. Every other verb fits in a line, but
            // `type` carries whatever is being typed, and a datagram longer
            // than the buffer is not split -- the tail is discarded. 256 bytes
            // would have silently truncated anything worth typing.
            let mut buf = [0u8; 4096];
            // WouldBlock is the normal empty case, not a failure.
            while let Ok((n, addr)) = ctl.recv_from(&mut buf) {
                if n == 0 {
                    break;
                }
                let raw = String::from_utf8_lossy(&buf[..n]);
                // Trimmed for every verb but `type`, whose payload is
                // text and has to arrive exactly as it was sent. A
                // trailing newline there is the Return that submits the
                // line, not padding: trimming it made the desktop type a
                // command in full and then leave it sitting at the prompt,
                // with the socket answering "ok typed 22" as though the
                // whole thing had gone through.
                let msg = incoming(&raw).to_string();
                // Only "hello" registers a return address. Taking it from any
                // datagram meant that anything sending a command also became
                // the shell as far as focus updates were concerned.
                if msg.starts_with("hello") && addr.as_pathname().is_some() {
                    peer = Some(addr);
                    continue;
                }
                msgs.push((msg, addr.as_pathname().map(|p| p.to_path_buf())));
            }
        }
        if peer.is_some() {
            self.shell_addr = peer;
            // Tell it where it is straight away. Everything else on this
            // channel is a change, and a bar that only hears about changes
            // starts with no workspace marks at all and grows them the first
            // time a window opens -- which is a desktop that hides the fact
            // that it has workspaces from anyone who has not opened one yet.
            //
            // And which window has focus, and the rest: a shell that has just
            // taken over from an older one (a change of version while the
            // desktop runs) hears nothing of what was already true, and would
            // show no window as active until focus next moved.
            self.resync_shell();
        }

        // Anything arriving over the control socket changes the picture --
        // switching workspace, moving a window, setting the wallpaper -- and
        // none of it is a client commit or an input event, so nothing else
        // here would mark the screen as needing a frame.
        //
        // Except the chip positions, which are the shell telling us where its
        // bar is and change nothing on the screen. Counting them would make an
        // animating bar cost the compositor a frame per update for no
        // difference in what is drawn -- and an empty frame is not free; see
        // the tripwire in the DRM loop.
        if msgs.iter().any(|(m, _)| !(m == "chips" || m.starts_with("chips "))) {
            self.dirty = true;
        }
        for (msg, from) in msgs {
            // Answer whoever asked, if they left an address. A datagram that
            // goes missing is otherwise indistinguishable from one that was
            // acted on, which makes anything scripted against this socket
            // unreliable in a way that is very hard to see.
            // Reading what a window copied is the one question answered
            // later, from another thread: the window has to be sent the
            // request and write its answer, and this thread is the one that
            // would send it.
            let reply = if msg == "clipboard" && self.lock.is_none() {
                self.clipboard_get(from.as_ref())
            } else {
                Some(self.control(&msg))
            };
            if let (Some(reply), Some(from)) = (reply, from.as_ref()) {
                // To the shell, on the shell's channel; to anybody else, on
                // the socket kept for answers (see `replies`).
                let to_shell = self
                    .shell_addr
                    .as_ref()
                    .and_then(|a| a.as_pathname())
                    .is_some_and(|p| p == from.as_path());
                // The shell does not read its answers to `chips`: they carry
                // nothing, and while it cannot listen they would only fill its
                // queue. Not sent at all.
                let chatter = to_shell && (msg == "chips" || msg.starts_with("chips "));
                let sock = if to_shell { self.ctl.as_ref() } else { self.replies.as_ref().or(self.ctl.as_ref()) };
                if let (Some(sock), false) = (sock, chatter) {
                    let _ = sock.send_to(reply.as_bytes(), from);
                }
            }
        }
    }

    /// Act on one control message, and say what happened.
    ///
    /// The answer is the whole contract for anything driving the desktop from
    /// outside: "ok" means the verb was understood and acted on, "err ..."
    /// means it was not, and a verb that asks a question answers with it. The
    /// blanket "ok" this used to send -- before it had so much as looked at
    /// the message -- could not tell a typo from a working command, which is
    /// tolerable for a script somebody wrote and read, and not tolerable at
    /// all for something choosing its own next move from the reply.
    fn control(&mut self, msg: &str) -> String {
        // While locked, this socket does almost nothing.
        //
        // It can spawn programs, type keystrokes, click, close windows and
        // photograph the screen. Every one of those is a way around a lock
        // screen, and the socket is reachable by anything running as this
        // user -- which, after `sudo -n`, is anything at all. So the list
        // below is what stays available while locked, and it is short on
        // purpose: the attempt to unlock, and questions that reveal nothing.
        //
        // Allowing rather than denying, deliberately. A deny-list quietly
        // grows a hole every time a verb is added; this way a new verb is
        // locked out until somebody thinks about it.
        if self.lock.is_some() {
            // `lock` is on the list because it is already true. It falls
            // through to a handler that sees the lock and answers "ok"
            // without doing anything, which is the honest answer to "make
            // sure the screen is locked" -- where "err locked" reads as a
            // refusal and tells a caller to try something else.
            let allowed = matches!(msg, "help" | "display" | "locked" | "lock" | "unlock-open")
                || msg.starts_with("unlock ");
            if !allowed {
                return "err locked".into();
            }
        }
        // unlock-open -- open the lock screen of an account with no password.
        //
        // Its own verb rather than `unlock ` with nothing after it, for two
        // reasons. Control messages are trimmed on the way in, so an empty
        // password never arrives as one; and a machine with a password must not
        // have any way to say "no password" -- here the answer is a flat no
        // unless the probe found the account has none and the policy is Open.
        // The verdict goes to the shell the same way a checked password's does.
        if msg == "unlock-open" {
            if self.lock.is_none() {
                return "err not locked".into();
            }
            if self.lockable.load(Ordering::Relaxed) != LOCKABLE_OPEN {
                return "err not open".into();
            }
            let Some((sock, path)) = self.shell_reply() else {
                return "err no shell".into();
            };
            let _ = sock.send_to(b"unlock ok", &path);
            return "ok".into();
        }
        // unlock <password> -- check it, on another thread.
        //
        // Not checked here: PAM blocks, and this runs on the thread that draws.
        // A compositor that stops painting for the length of a failed login is
        // one that looks crashed every time somebody mistypes. So the answer
        // below is only "the attempt was accepted for checking"; the verdict
        // arrives at the shell later as its own message.
        if let Some(password) = msg.strip_prefix("unlock ") {
            if self.lock.is_none() {
                return "err not locked".into();
            }
            if self.unlock_busy.swap(true, Ordering::SeqCst) {
                return "err busy".into();
            }
            let Some(reply) = self.shell_reply() else {
                self.unlock_busy.store(false, Ordering::SeqCst);
                return "err no shell".into();
            };
            let (sock, path) = reply;
            let busy = self.unlock_busy.clone();
            let failures = self.lock_failures.clone();
            let mut password = password.to_string();
            let spawned = std::thread::Builder::new()
                .name("starx-auth".into())
                .spawn(move || {
                    // Cleared by dropping, not by the last line of this
                    // closure. If anything in here panics -- and it calls into
                    // a C library through a function pointer resolved at
                    // runtime -- the flag would otherwise stay set for the
                    // life of the compositor, and every later attempt would be
                    // answered "err busy". That is a machine nobody can
                    // unlock, produced by a fault in the code that decides
                    // whether to let them in.
                    let _busy = Busy(busy);
                    // Wait before checking, not after, and wait for a wrong
                    // password before knowing it is wrong. Guessing is then
                    // slow no matter what the answer turns out to be, and the
                    // time taken says nothing about how close a guess was.
                    let n = failures.load(Ordering::Relaxed);
                    if n > 0 {
                        let wait = std::cmp::min(u64::from(n), 8) * 500;
                        std::thread::sleep(std::time::Duration::from_millis(wait));
                    }
                    let ok = auth::verify(&auth::current_user(), &password);
                    // Scrub before anything else can go wrong.
                    unsafe { auth::scrub(password.as_bytes_mut()) };
                    drop(password);
                    if ok {
                        failures.store(0, Ordering::Relaxed);
                    } else {
                        failures.fetch_add(1, Ordering::Relaxed);
                    }
                    // The verdict, and nothing about why. "no" covers a wrong
                    // password, an expired account and a missing libpam alike:
                    // anything more specific is a fact about this machine given
                    // away to whoever is standing at the locked screen.
                    let verdict: &[u8] = if ok { b"unlock ok" } else { b"unlock no" };
                    let _ = sock.send_to(verdict, &path);
                })
                .is_ok();
            if !spawned {
                self.unlock_busy.store(false, Ordering::SeqCst);
                return "err busy".into();
            }
            return "ok".into();
        }
        // locked -- for anything that needs to know, including the checks.
        if msg == "locked" {
            return if self.lock.is_some() { "yes" } else { "no" }.into();
        }
        // lock -- put the screen up. The shell answers by asking for the lock
        // through the protocol, which is what actually changes the state.
        if msg == "lock" {
            if self.lock.is_some() {
                return "ok".into();
            }
            if self.lockable.load(Ordering::Relaxed) == LOCKABLE_NO {
                return "err no password".into();
            }
            self.pending.push(Action::Lock);
            return "ok".into();
        }
        // Verbs that address the session rather than a window.
        if msg == "settings" {
            self.pending.push(Action::OpenSettings);
            return "ok".into();
        }
        if msg == "assistant" {
            self.pending.push(Action::OpenAssistant);
            return "ok".into();
        }
        if msg == "centre" || msg == "center" {
            // Both spellings. The project is written in British English and
            // half the people who would type this are not, and refusing one of
            // them teaches nothing.
            self.pending.push(Action::OpenCentre);
            return "ok".into();
        }
        if msg == "island" {
            self.pending.push(Action::OpenIsland);
            return "ok".into();
        }
        if msg == "quit" {
            self.pending.push(Action::Quit);
            return "ok".into();
        }
        // wallpaper: which one is on, or put another one on.
        if msg == "wallpaper" || msg.starts_with("wallpaper ") {
            let arg = msg["wallpaper".len()..].trim();
            let names: Vec<&str> = wallpaper::STYLES.iter().map(|s| s.name()).collect();
            if !arg.is_empty() {
                match wallpaper::Style::parse(arg) {
                    Some(style) => {
                        // A different one fades in over the old; the same one
                        // (the shell re-sends its choice at every login) does
                        // nothing at all.
                        if style != self.wallpaper {
                            self.wallpaper_at = Some(std::time::Instant::now());
                        }
                        self.wallpaper = style;
                    }
                    // The list in the refusal, not just the count: whoever
                    // typed the wrong name has nowhere else to read the right
                    // one, and `help` only says that names exist.
                    None => {
                        return format!("err no wallpaper {arg}; there is {}", names.join(", "))
                    }
                }
            }
            // Which one, on its own line, so anything reading this can take the
            // first word and stop. The list is underneath for a person.
            return format!(
                "{} {} of {}
{}",
                self.wallpaper.name(),
                self.wallpaper.index() + 1,
                names.len(),
                names.join(" ")
            );
        }
        if msg == "restart" {
            self.pending.push(Action::Restart);
            return "ok".into();
        }
        if msg == "suspend" {
            self.pending.push(Action::Suspend);
            return "ok".into();
        }
        // chips <id> <x> <y> <w> <h> ... -- where the shell put each window's
        // chip in the bar.
        //
        // A whole snapshot, not a change: the list replaces what was there, so
        // a chip that went away does not leave a stale rectangle behind for a
        // window that has the same id later. It is what a window minimises
        // *into*, and what a restored one comes out of; nothing else reads it.
        // Fire-and-forget from the shell's side, and it does not mark the
        // screen dirty (see `drain_control`) -- it is bookkeeping, not a change
        // to what is shown.
        if msg == "chips" || msg.starts_with("chips ") {
            self.set_chips(&msg["chips".len()..]);
            return "ok".into();
        }
        // The same thing Super+Return does. Useful on its own, and the only
        // way to get a window onto the screen from a script.
        if msg == "spawn" {
            self.pending.push(Action::Spawn);
            return "ok".into();
        }
        // list -- what is on screen, one window to a line.
        if msg == "list" {
            return self.window_list();
        }
        // blank / wake -- switch the screen off and on.
        //
        // The same thing the idle timeout does after ten minutes, reachable now
        // so it can be checked without waiting for one. `wake` exists because
        // the alternative for getting the screen back over a serial console is
        // to have a keyboard, and a check driving this machine has neither.
        if msg == "blank" || msg == "wake" {
            self.blank_request = Some(msg == "blank");
            return "ok".into();
        }
        // switcher -- whether an Alt+Tab is in progress, and where it is.
        //
        // The card itself is the shell's, and whether it is on screen is a
        // question for a photograph. This answers the half before that: did the
        // compositor open a switcher at all. Without it, a card that never
        // appears is one symptom for two quite different faults -- a chord that
        // never fired, and a message the shell never drew.
        if msg == "switcher" {
            return match self.switcher.as_ref() {
                None => "switcher off".to_string(),
                Some(sw) => format!("switcher {} of {}", sw.sel, sw.order.len()),
            };
        }
        // overview -- every window at once, and where each one was put.
        //
        // `overview` toggles and answers with the layout; `overview on` and
        // `overview off` say which, for a check that must not depend on what
        // the state was before it asked. `overview sel <n>` moves the
        // selection and `overview pick` goes to it, which together are the
        // whole gesture without a mouse.
        //
        // The answer carries both rectangles per tile. They are different
        // questions: the cell is what a click has to land inside, and the
        // window rect is where that window's pixels actually are -- which is
        // what a screenshot has to be sampled at to say a preview was drawn
        // rather than that the screen changed.
        if matches!(
            msg,
            "overview" | "overview on" | "overview off" | "overview toggle"
        ) {
            // Bare `overview` only asks.
            //
            // It toggled, for about an hour, and that was wrong twice over: a
            // question with a side effect cannot be used to find out what the
            // state is, and a check that asks whether the overview is closed
            // would open it. `switcher` next door is read-only for the same
            // reason. Super+W is still a toggle, because a key is a verb.
            match msg {
                "overview on" if self.over.is_none() => self.open_overview(),
                "overview off" => self.close_overview(false),
                "overview toggle" => self.toggle_overview(),
                _ => {}
            }
            return self.overview_report();
        }
        if let Some(n) = msg.strip_prefix("overview sel ") {
            let Ok(n) = n.trim().parse::<usize>() else {
                return "err want a number".into();
            };
            let Some(over) = self.over.as_mut() else {
                return "err overview off".into();
            };
            if n >= over.tiles.len() {
                return format!("err only {} tiles", over.tiles.len());
            }
            over.sel = n;
            self.dirty = true;
            self.report_overview();
            return self.overview_report();
        }
        if msg == "overview pick" {
            if self.over.is_none() {
                return "err overview off".into();
            }
            self.close_overview(true);
            return "ok".into();
        }
        // mode -- what the display can do, and asking it to do one of them.
        //
        // `mode` on its own lists what the connector reports, current first;
        // `mode 1024x768` or `mode 1024x768@60` asks for one. The Display page
        // in Settings said "switching mode needs a verb the compositor does not
        // have yet" for as long as it existed, which made the page a list of
        // things it declined to offer.
        if msg == "mode" {
            if self.modes.is_empty() {
                return "err mode: no connector to ask (nested?)".into();
            }
            let now = self
                .output
                .current_mode()
                .map(|m| (m.size.w, m.size.h))
                .unwrap_or((0, 0));
            let mut out = String::new();
            for (w, h, hz) in &self.modes {
                let here = (*w as i32, *h as i32) == now;
                out.push_str(&format!(
                    "mode {w}x{h}@{hz}{}
",
                    if here { " current" } else { "" }
                ));
            }
            return out;
        }
        if let Some(want) = msg.strip_prefix("mode ") {
            let (size, hz) = match want.split_once('@') {
                Some((s, r)) => (s, r.trim().parse::<u32>().ok()),
                None => (want, None),
            };
            let Some((w, h)) = size.trim().split_once('x') else {
                return "err mode: want <width>x<height>[@<hz>]".into();
            };
            let (Ok(w), Ok(h)) = (w.trim().parse::<u16>(), h.trim().parse::<u16>()) else {
                return "err mode: want <width>x<height>[@<hz>]".into();
            };
            if w == 0 || h == 0 {
                return "err mode: a screen has to have a size".into();
            }
            // Refused here rather than accepted and dropped by the backend: a
            // caller that asks for a mode the display does not have should be
            // told so, not left watching a screen that never changes. Empty
            // means no connector was ever probed, which is the nested case and
            // is answered separately above.
            if !self.modes.is_empty()
                && !self.modes.iter().any(|(mw, mh, mhz)| {
                    *mw == w && *mh == h && hz.map(|r| r == *mhz).unwrap_or(true)
                })
            {
                return format!("err mode: the display does not offer {w}x{h}");
            }
            self.mode_request = Some((w, h, hz));
            return "ok".into();
        }
        // display -- how big the compositor believes the screen is.
        //
        // Worth a verb of its own because the alternative was unusable. When a
        // desktop turns up drawn at 640x480 inside an 800x600 screen, the one
        // question that separates "the compositor picked the wrong mode" from
        // "the shell did not follow a mode change" is what size the compositor
        // thinks it has -- and the only place that was written down was a
        // println at startup, which reaches the journal unreliably: on one boot
        // `journalctl -t starx` held three lines, on the next it was empty, and
        // the resolution appeared in neither.
        //
        // A running machine can now simply be asked. The bar's own width comes
        // with it, because a compositor at the right size and a shell still
        // drawing the old one look identical from outside and are different
        // faults.
        if msg == "display" {
            let mut out = String::new();
            for output in self.space.outputs() {
                let name = output.name();
                let geo = self.space.output_geometry(output);
                let mode = output.current_mode();
                let (mw, mh) = mode.map_or((0, 0), |m| (m.size.w, m.size.h));
                let hz = mode.map_or(0, |m| m.refresh);
                let (gx, gy, gw, gh) = geo.map_or((0, 0, 0, 0), |g| {
                    (g.loc.x, g.loc.y, g.size.w, g.size.h)
                });
                out.push_str(&format!(
                    "output {name} mode {mw}x{mh}@{}.{:03} at {gx},{gy} size {gw}x{gh}\n",
                    hz / 1000,
                    hz % 1000,
                ));
                let map = smithay::desktop::layer_map_for_output(output);
                for layer in map.layers() {
                    let lg = map.layer_geometry(layer).unwrap_or_default();
                    out.push_str(&format!(
                        "layer {:?} at {},{} size {}x{}\n",
                        layer.namespace(),
                        lg.loc.x,
                        lg.loc.y,
                        lg.size.w,
                        lg.size.h,
                    ));
                }
            }
            if out.is_empty() {
                out.push_str("no outputs\n");
            }
            return out;
        }
        // help -- what this socket accepts.
        //
        // The list lived only in starxctl, which meant anything else speaking
        // this socket had to be told the verbs by a person. A socket that can
        // be asked what it does is one that can be scripted against without
        // reading the source of either end.
        if msg == "help" {
            return VERBS.into();
        }
        // clipboard set <text> -- the desktop holds the clipboard; a paste in
        // any window gets this text.
        if let Some(text) = msg.strip_prefix("clipboard set ") {
            self.clip_text = Some(text.to_string());
            self.clip_mimes.clear();
            let seat = self.seat.clone();
            set_data_device_selection(
                &self.display_handle,
                &seat,
                CLIP_MIMES.iter().map(|m| m.to_string()).collect(),
                (),
            );
            return "ok".into();
        }
        // screenshot <path>: write the next composited frame there.
        if let Some(path) = msg.strip_prefix("screenshot ") {
            self.shot_request = Some(path.trim().to_string());
            return "ok".into();
        }
        // click [right] -- a press and release where the pointer is.
        if msg == "click" || msg == "click left" {
            self.pending.push(Action::InjectClick(BTN_LEFT));
            return "ok".into();
        }
        if msg == "click right" {
            self.pending.push(Action::InjectClick(BTN_RIGHT));
            return "ok".into();
        }
        if msg == "click middle" {
            self.pending.push(Action::InjectClick(BTN_MIDDLE));
            return "ok".into();
        }
        // drag <x1> <y1> <x2> <y2> -- carry a window from one point to another.
        //
        // What a person does with Super held and the left button down, which
        // until now nothing outside the compositor could ask for: `click` is a
        // press and a release with nothing in between, so there was no way to
        // script moving a window, and no way to check that letting go against
        // an edge snaps it there.
        if let Some(rest) = msg.strip_prefix("drag ") {
            let n: Vec<f64> = rest
                .split_whitespace()
                .filter_map(|v| v.parse().ok())
                .collect();
            if n.len() != 4 {
                return "err drag needs x1 y1 x2 y2".into();
            }
            self.pending.push(Action::InjectDrag(n[0], n[1], n[2], n[3]));
            return "ok".into();
        }
        // pointer <x> <y>, in screen coordinates.
        if let Some(rest) = msg.strip_prefix("pointer ") {
            let mut it = rest.split_whitespace();
            let x: f64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
            let y: f64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
            self.pending.push(Action::InjectPointer(x, y));
            return "ok".into();
        }
        // axis <horizontal> <vertical>, in the units a wheel click uses.
        if let Some(rest) = msg.strip_prefix("axis ") {
            let mut it = rest.split_whitespace();
            let h: f64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
            let v: f64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
            self.pending.push(Action::InjectAxis(h, v));
            return "ok".into();
        }
        // key 37+41 -- raw keycodes, as evdev numbers the keys plus 8.
        if let Some(list) = msg.strip_prefix("key ") {
            let codes: Vec<u32> = list.split("+").filter_map(|c| c.trim().parse().ok()).collect();
            if codes.is_empty() {
                return "err key: no keycodes".into();
            }
            self.pending.push(Action::InjectKeys(codes));
            return "ok".into();
        }
        // hold 64 / release 64 -- the two halves of a keystroke, separately,
        // for gestures that last while a key is down.
        for (verb, down) in [("hold ", true), ("release ", false)] {
            if let Some(list) = msg.strip_prefix(verb) {
                let codes: Vec<u32> =
                    list.split('+').filter_map(|c| c.trim().parse().ok()).collect();
                if codes.is_empty() {
                    return format!("err {}: no keycodes", verb.trim());
                }
                self.pending.push(Action::InjectKeyEdge(codes, down));
                return "ok".into();
            }
        }
        // type <text> -- the same keyboard, addressed in characters.
        //
        // Everything after the one space is taken literally, trailing blanks
        // included: deciding that a trailing space was probably accidental is
        // not this socket's business.
        if let Some(text) = msg.strip_prefix("type ") {
            let (chords, missing) = text::chords(text);
            let typed = chords.len();
            for chord in chords {
                self.pending.push(Action::InjectKeys(chord));
            }
            if missing.is_empty() {
                return format!("ok typed {typed}");
            }
            // Said, not swallowed. A caller that asked for an accented word
            // and got the letters without the accents would have no way to
            // know, and the difference matters to whoever reads the result.
            return format!("ok typed {typed} unavailable {missing}");
        }
        // workspace -- which one is on screen, and which ones hold windows.
        if msg == "workspace" {
            return self.workspace_report();
        }
        // desktops -- every workspace by name, in order (numbers when the
        // session named none).
        if msg == "desktops" {
            let names: Vec<String> = (0..workspaces()).map(desktop_name).collect();
            return format!("desktops {}", names.join(" "));
        }
        // workspace <n|name|next|prev> -- go there.
        if let Some(arg) = msg.strip_prefix("workspace ") {
            let Some(n) = target_named(arg.trim(), self.current) else {
                return format!("err workspace: {arg}; 1..{}, a desktop's name, next or prev", workspaces());
            };
            self.show_workspace(n);
            return format!("ok workspace {}", n + 1);
        }
        // send <n|name|next|prev> -- put the focused window on another workspace.
        if let Some(arg) = msg.strip_prefix("send ") {
            let Some(n) = target_named(arg.trim(), self.current) else {
                return format!("err send: {arg}; 1..{}, a desktop's name, next or prev", workspaces());
            };
            let Some(window) = self.focused_window() else {
                return "err send: nothing is focused".into();
            };
            if !self.park_window(&window, n) {
                return format!("err send: not moved to {}", n + 1);
            }
            return format!("ok send {}", n + 1);
        }
        // What Super+Q does: ask the focused window to close.
        if msg == "close" {
            self.pending.push(Action::CloseFocused);
            return "ok".into();
        }
        let Some((verb, id)) = msg.split_once(' ') else {
            return format!("err unknown verb: {msg}; send help for the list");
        };
        if verb != "focus" && verb != "close" {
            return format!("err unknown verb: {verb}; send help for the list");
        }

        let Some(window) = self.window_by_id(id) else {
            return format!("err no window {id}");
        };
        match verb {
            "focus" => {
                self.restore_window(&window);
                // A chip in the bar names a window, not a workspace, so
                // clicking one has to be able to cross to where it lives.
                // Without this the socket answered ok and nothing appeared.
                self.unpark_window(&window);
                self.space.raise_element(&window, true);
                if let (Some(kb), Some(surface)) =
                    (self.seat.get_keyboard(), window.wl_surface())
                {
                    let sf = surface.into_owned();
                    kb.set_focus(self, Some(sf), SERIAL_COUNTER.next_serial());
                }
            }
            _ => {
                if let Some(t) = window.toplevel() {
                    t.send_close();
                }
            }
        }
        "ok".into()
    }

    /// Every window, in the terms something outside the compositor can act on.
    ///
    /// One line each: the id the other verbs take, where it is, how big it is,
    /// what state it is in, and what it calls itself. This is the half that
    /// was missing -- the socket could press keys and move the pointer, but
    /// nothing using it could find out what was on the screen first, so every
    /// script driving this desktop had to be written against a layout somebody
    /// had already looked at by hand.
    fn window_list(&self) -> String {
        let mut out = String::new();
        let mapped: Vec<(Window, bool)> = self
            .space
            .elements()
            .cloned()
            .map(|w| (w, false))
            .chain(self.minimized.iter().cloned().map(|w| (w, true)))
            // Windows on the other workspaces are listed too. They are as open
            // as any other, and something scripting this socket has no other
            // way to find out that a window it opened is still there.
            .chain(self.parked.iter().flatten().map(|(w, _)| (w.clone(), true)))
            .collect();

        for (window, hidden) in mapped {
            let Some(pubd) = window.user_data().get::<Published>() else {
                continue;
            };
            let id = pubd.handle.identifier();
            // A minimised window is not in the Space and so has no place on
            // screen; its own geometry is the size it will come back at.
            let rect = if hidden {
                let size = window.geometry().size;
                (0, 0, size.w, size.h)
            } else {
                match self.space.element_geometry(&window) {
                    Some(r) => (r.loc.x, r.loc.y, r.size.w, r.size.h),
                    None => continue,
                }
            };
            // Which workspace, not just that it is elsewhere: a caller that
            // knows where a window went can go and get it. Bound out here
            // because it is the one state that is not a fixed word.
            let elsewhere = self
                .workspace_of(&window)
                .map(|n| format!("workspace-{}", n + 1));
            let state = if let Some(name) = elsewhere.as_deref() {
                name
            } else if hidden {
                "minimized"
            } else if id == self.reported_focus {
                "focused"
            } else {
                "normal"
            };
            let app_id = window
                .toplevel()
                .and_then(|t| {
                    with_states(t.wl_surface(), |states| {
                        states
                            .data_map
                            .get::<XdgToplevelSurfaceData>()
                            .and_then(|d| d.lock().unwrap().app_id.clone())
                    })
                })
                .unwrap_or_default();
            let title = pubd.title.borrow();
            // Title last, and only one space before it: it is the one field
            // that can contain anything, spaces included.
            out.push_str(&format!(
                "window {id} {} {} {} {} {state} {} {}\n",
                rect.0,
                rect.1,
                rect.2,
                rect.3,
                if app_id.is_empty() { "-" } else { &app_id },
                title,
            ));
        }
        if out.is_empty() {
            return "ok none".into();
        }
        out
    }

    /// One step of Alt+Tab, forward or back.
    ///
    /// The first step in a gesture takes the stack as it stands; every step
    /// after moves through that same list. Raising the selection as you go is
    /// the preview — you see the window you are about to land on, which is what
    /// makes holding Alt down and stepping through worth doing at all.
    ///
    /// `vm-test.py cycle` asserts a round trip rather than an order: which
    /// window comes next is this function's business, but Shift+Alt+Tab putting
    /// back what Alt+Tab took is what a person relies on.
    fn step_switcher(&mut self, forward: bool) {
        if self.switcher.is_none() {
            // Reversed: `elements()` runs bottom to top, and the switcher lists
            // most-recently-used first.
            let order: Vec<Window> = self.space.elements().rev().cloned().collect();
            if order.is_empty() {
                return;
            }
            self.switcher = Some(Switch { order, sel: 0 });
        }

        // A window can close while Alt is held, and the list is a snapshot, so
        // it can name windows that are no longer on screen. Raising one of
        // those does nothing and focusing it hands the keyboard nowhere, so the
        // dead are dropped before the step rather than skipped during it.
        let live: Vec<Window> = {
            let on_screen: Vec<Window> = self.space.elements().cloned().collect();
            let Some(sw) = self.switcher.as_ref() else { return };
            sw.order.iter().filter(|w| on_screen.contains(w)).cloned().collect()
        };
        let Some(sw) = self.switcher.as_mut() else { return };
        if live.is_empty() {
            self.switcher = None;
            self.report_switcher();
            return;
        }
        // Keep the selection on the same window if it survived; otherwise it
        // falls to whatever took its place in the list.
        let was = sw.order.get(sw.sel).cloned();
        sw.order = live;
        sw.sel = was
            .and_then(|w| sw.order.iter().position(|o| *o == w))
            .unwrap_or(0)
            .min(sw.order.len() - 1);

        let n = sw.order.len();
        sw.sel = if forward { (sw.sel + 1) % n } else { (sw.sel + n - 1) % n };
        let next = sw.order[sw.sel].clone();

        self.space.raise_element(&next, true);
        give_keyboard(self, &next);
        self.report_switcher();
    }

    /// Tell the shell what to put on the switcher, or to take it down.
    ///
    /// The compositor sends the titles rather than letting the shell use the
    /// list it already has, because the *order* is the compositor's — it is the
    /// stacking order, held still for the length of the gesture — and a shell
    /// listing the same windows in a different order would highlight the wrong
    /// one. Unit separators between the fields: a title can contain anything,
    /// including tabs and newlines.
    fn report_switcher(&mut self) {
        let msg = match self.switcher.as_ref() {
            None => "switcher off".to_string(),
            Some(sw) => {
                let mut out = format!("switcher {}", sw.sel);
                for w in &sw.order {
                    let title = w
                        .user_data()
                        .get::<Published>()
                        .map(|p| p.title.borrow().clone())
                        .unwrap_or_default();
                    // The application id as well, so the shell can find the
                    // window an icon rather than drawing a row of dots. It is
                    // the same field the `list` verb reports and it comes from
                    // the same place.
                    let app_id = w
                        .toplevel()
                        .and_then(|t| {
                            with_states(t.wl_surface(), |states| {
                                states
                                    .data_map
                                    .get::<XdgToplevelSurfaceData>()
                                    .and_then(|d| d.lock().unwrap().app_id.clone())
                            })
                        })
                        .unwrap_or_default();
                    out.push('\u{1f}');
                    out.push_str(&app_id);
                    out.push('\u{1e}');
                    out.push_str(if title.is_empty() { "Window" } else { &title });
                }
                out
            }
        };
        if let (Some(ctl), Some(addr)) = (self.ctl.as_ref(), self.shell_addr.as_ref()) {
            if let Some(path) = addr.as_pathname() {
                let _ = ctl.send_to(msg.as_bytes(), path);
            }
        }
    }


    // ------------------------------------------------------------- overview
    //
    // Super+W, or `overview` on the socket. See overview.rs for the layout and
    // for why one rescale does both the shrinking and the moving.

    /// Open the overview, or close it if it is already up.
    fn toggle_overview(&mut self) {
        if self.over.is_some() {
            self.close_overview(false);
        } else {
            self.open_overview();
        }
    }

    /// Work out where every window goes and put the overview up.
    ///
    /// The layout is computed once here and held for as long as the overview
    /// is open. Recomputing it per frame would be simpler to write and wrong
    /// to use: a window closing underneath would rearrange every other tile
    /// while the pointer was on its way to one, and you would click whatever
    /// slid into place. See `prune_overview` for what happens instead.
    fn open_overview(&mut self) {
        // Bottom of the stack first, which is the order the windows were
        // opened in. Not most-recently-used, which is right for Alt+Tab and
        // wrong here: the overview is a map, and a map whose landmarks move
        // every time you look at it is not one.
        let wins: Vec<(Window, Point<i32, Logical>, Size<i32, Logical>)> = self
            .space
            .elements()
            .filter_map(|w| {
                let loc = self.space.element_location(w)?;
                let size = w.geometry().size;
                (size.w > 0 && size.h > 0).then(|| (w.clone(), loc, size))
            })
            .collect();
        if wins.is_empty() {
            // An empty grid is a blank screen with the wallpaper dimmed, which
            // looks like a fault. Nothing open means nothing to show.
            self.report_overview();
            return;
        }

        // The work area, not the whole output: the bar keeps its strip, and a
        // preview sliding under it would be half a window with no way to say
        // so.
        let area = layer_map_for_output(&self.output).non_exclusive_zone();
        let cells = overview::cells(wins.len(), area);

        let focus = self.seat.get_keyboard().and_then(|k| k.current_focus());
        let mut sel = 0;
        let mut tiles = Vec::with_capacity(wins.len());
        for (i, ((window, loc, size), cell)) in wins.into_iter().zip(cells).enumerate() {
            if window
                .wl_surface()
                .zip(focus.as_ref())
                .map(|(s, f)| *s == *f)
                .unwrap_or(false)
            {
                // Start on the window you are already in, so Escape and Enter
                // both leave you where you were.
                sel = i;
            }
            let scale = overview::scale_for(size, cell);
            let to = overview::centred(size, cell, scale);
            let (origin, landed) = overview::place(loc, to, scale);
            tiles.push(Tile { window, cell, origin, landed, scale, size });
        }

        self.over = Some(Over { tiles, sel });
        // Fly in. From wherever the last one got to, if it was still closing.
        self.over_ghost = None;
        self.over_p.set(std::time::Instant::now(), 1.0);
        self.dirty = true;
        self.report_overview();
    }

    /// Take the overview down, optionally going to the window under the
    /// selection.
    fn close_overview(&mut self, activate: bool) {
        let Some(over) = self.over.take() else { return };
        self.dirty = true;
        if activate {
            if let Some(tile) = over.tiles.get(over.sel) {
                let w = tile.window.clone();
                // Only if it is still there. A window can close while the
                // overview is up, and raising a window the Space has forgotten
                // does nothing while focusing it hands the keyboard nowhere.
                if self.space.elements().any(|e| *e == w) {
                    self.space.raise_element(&w, true);
                    give_keyboard(self, &w);
                }
            }
        }
        // Everything that asks "is it up?" now hears no, so input goes back to
        // the desktop at once; the picture is kept for the flight home.
        self.over_ghost = Some(over);
        self.over_p.set(std::time::Instant::now(), 0.0);
        self.report_overview();
    }

    /// Drop tiles whose window has gone, and close if none are left.
    ///
    /// A gap rather than a reshuffle. The alternative -- relaying out the
    /// remaining windows -- moves every tile the moment one closes, which is
    /// exactly when somebody is most likely to be moving the pointer towards
    /// one of them.
    fn prune_overview(&mut self) {
        let Some(over) = self.over.as_mut() else { return };
        let live: Vec<Window> = self.space.elements().cloned().collect();
        let before = over.tiles.len();
        over.tiles.retain(|t| live.contains(&t.window));
        if over.tiles.is_empty() {
            // Nothing is left to fly home: every window it held has gone.
            self.over = None;
            self.over_ghost = None;
            self.over_p.jump(std::time::Instant::now(), 0.0);
            self.dirty = true;
            self.report_overview();
            return;
        }
        if over.tiles.len() != before {
            over.sel = over.sel.min(over.tiles.len() - 1);
            self.dirty = true;
        }
    }

    /// Move the selection by one cell.
    fn step_overview(&mut self, dx: i32, dy: i32) {
        self.prune_overview();
        let Some(over) = self.over.as_mut() else { return };
        let next = overview::step(over.tiles.len(), over.sel, dx, dy);
        if next != over.sel {
            over.sel = next;
            self.dirty = true;
            self.report_overview();
        }
    }

    /// Move the selection along the list, wrapping at both ends.
    fn cycle_overview(&mut self, forward: bool) {
        self.prune_overview();
        let Some(over) = self.over.as_mut() else { return };
        let n = over.tiles.len();
        over.sel = if forward {
            (over.sel + 1) % n
        } else {
            (over.sel + n - 1) % n
        };
        self.dirty = true;
        self.report_overview();
    }

    /// Which tile `p` is over, if any.
    fn over_hit(&self, p: Point<f64, Logical>) -> Option<usize> {
        let over = self.over.as_ref()?;
        let cells: Vec<_> = over.tiles.iter().map(|t| t.cell).collect();
        overview::hit(&cells, p)
    }

    /// Put the selection on whatever cell `p` is in. True if it moved.
    fn hover_overview(&mut self, p: Point<f64, Logical>) -> bool {
        let Some(over) = self.over.as_mut() else { return false };
        let cells: Vec<_> = over.tiles.iter().map(|t| t.cell).collect();
        match overview::hit(&cells, p) {
            Some(i) if i != over.sel => {
                over.sel = i;
                self.dirty = true;
                self.report_overview();
                true
            }
            _ => false,
        }
    }

    /// What the overview is showing, for the socket and for a check.
    ///
    /// Both rectangles per tile, because they answer different questions: the
    /// cell is what a click has to land in, and the window rect is where the
    /// pixels of that window actually are -- which is what a screenshot has to
    /// be sampled at to say the preview was drawn.
    fn overview_report(&self) -> String {
        let Some(over) = self.over.as_ref() else {
            return "overview off".into();
        };
        let mut out = format!("overview {} of {}", over.sel, over.tiles.len());
        for (i, t) in over.tiles.iter().enumerate() {
            let w = (t.size.w as f64 * t.scale).round() as i32;
            let h = (t.size.h as f64 * t.scale).round() as i32;
            out.push_str(&format!(
                "\ntile {i} cell {} {} {} {} win {} {} {w} {h}",
                t.cell.loc.x, t.cell.loc.y, t.cell.size.w, t.cell.size.h, t.landed.x, t.landed.y
            ));
        }
        out
    }

    /// Tell the shell the overview opened or closed.
    ///
    /// The shell draws nothing for it -- the previews are the windows
    /// themselves, which only the compositor can draw -- but it does have to
    /// stop doing things that would land on top: a toast appearing over the
    /// overview would be a card floating above a set of previews with no
    /// relation to any of them.
    fn report_overview(&mut self) {
        let msg = match self.over.as_ref() {
            None => "overview off".to_string(),
            Some(o) => format!("overview {} of {}", o.sel, o.tiles.len()),
        };
        if let (Some(ctl), Some(addr)) = (self.ctl.as_ref(), self.shell_addr.as_ref()) {
            if let Some(path) = addr.as_pathname() {
                let _ = ctl.send_to(msg.as_bytes(), path);
            }
        }
    }

    /// Tell the shell which window holds keyboard focus, when it changes.
    ///
    /// Without this the bar can list windows but not show which is active,
    /// which is half a taskbar.
    fn report_focus(&mut self) {
        let focused = self
            .seat
            .get_keyboard()
            .and_then(|k| k.current_focus())
            .and_then(|surface| {
                self.space
                    .elements()
                    .find(|w| w.wl_surface().map(|s| *s == surface).unwrap_or(false))
                    .and_then(|w| w.user_data().get::<Published>())
                    .map(|p| p.handle.identifier())
            })
            .unwrap_or_default();

        if focused == self.reported_focus {
            return;
        }
        self.reported_focus = focused.clone();

        if let (Some(ctl), Some(addr)) = (self.ctl.as_ref(), self.shell_addr.as_ref()) {
            if let Some(path) = addr.as_pathname() {
                let _ = ctl.send_to(format!("focused {focused}").as_bytes(), path);
            }
        }
    }

    fn spawn_terminal(&mut self) {
        self.spawn(TERMINAL, TERMINAL_TITLE);
    }

    /// Restart the shell if it has exited.
    ///
    /// Without this a shell that crashes leaves the desktop with no bar and no
    /// way to get one back. Reaped first so the child does not linger as a
    /// zombie, and rate-limited so a shell that fails at startup cannot become
    /// a spawn loop.
    fn supervise_bar(&mut self) {
        let Some(child) = self.bar.as_mut() else { return };
        match child.try_wait() {
            Ok(Some(status)) => {
                self.bar = None;
                if self.bar_restarts < 5 {
                    self.bar_restarts += 1;
                    eprintln!(
                        "[starx] shell exited ({status}), restarting ({}/5)",
                        self.bar_restarts
                    );
                    self.spawn_bar();
                } else {
                    eprintln!("[starx] shell keeps exiting; not restarting again");
                }
            }
            // Still running, or we cannot tell — either way, leave it alone.
            _ => {}
        }
    }

    /// Start the sound stack, if this image has one.
    ///
    /// From here rather than from a unit of its own, because PipeWire and
    /// WirePlumber need two things that only exist inside this process's
    /// session: the runtime directory the sockets live in, and the session bus
    /// WirePlumber talks to. A separate system unit has neither, which is why
    /// the daemons started, found no bus, and left the desktop with no sink.
    ///
    /// Absent on an image built without audio, and harmless to call twice --
    /// the script itself returns immediately if the socket is already there.
    fn spawn_audio(&mut self) {
        let mut cmd = std::process::Command::new("starx-audio");
        match cmd.spawn() {
            Ok(child) => {
                self.children.push(child);
                println!("[starx] started the sound stack");
            }
            Err(e) => eprintln!("[starx] no sound stack: {e}"),
        }
    }

    /// Collect the children that have ended, at most once a second.
    ///
    /// A `try_wait` per live child is a system call each, and nothing here is
    /// in a hurry: a zombie that lingers a second costs nothing, and a pass of
    /// the event loop that did this every time would pay for it sixty times a
    /// second on a desktop that is doing nothing.
    fn reap_children(&mut self) {
        if self.children.is_empty() || self.reaped_at.elapsed() < std::time::Duration::from_secs(1) {
            return;
        }
        self.reaped_at = std::time::Instant::now();
        self.children.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
    }

    /// Launch the shell. It lives beside us in the same target directory, so
    /// resolve it relative to our own binary rather than trusting PATH.
    fn spawn_bar(&mut self) {
        let sibling = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join(BAR)))
            .filter(|p| p.exists());
        let exec = sibling
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| BAR.to_string());

        let mut cmd = std::process::Command::new(&exec);
        starx_client_env(&mut cmd, &self.socket);
        match cmd.spawn() {
            Ok(child) => {
                println!("[starx] launched {exec}");
                self.bar = Some(child);
                self.spawn_audio();
            }
            Err(e) => eprintln!("[starx] could not launch shell: {e}"),
        }
    }

    /// Spawn a client against our socket. A missing binary is reported and
    /// otherwise ignored — an uninstalled launcher should not be fatal.
    fn spawn(&mut self, exec: &str, args: &[&str]) {
        let mut cmd = std::process::Command::new(exec);
        cmd.args(args);
        starx_client_env(&mut cmd, &self.socket);
        match cmd.spawn() {
            Ok(child) => {
                self.spawned += 1;
                self.children.push(child);
                println!("[starx] launched {exec}");
            }
            Err(e) => println!("[starx] could not launch {exec}: {e}"),
        }
    }
}

// ---------------------------------------------------------------- protocol

impl BufferHandler for Starx {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl CompositorHandler for Starx {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<ClientState>().unwrap().compositor_state
    }

    fn commit(&mut self, surface: &WlSurface) {
        // Read before the handler below, not after: `on_commit_buffer_handler`
        // reaches `RendererSurfaceState::update_buffer`, which does
        // `attrs.buffer.take()`. Afterwards this is always None, the check
        // never fires, and the screen stops updating at all.
        let attached = with_states(surface, |states| {
            let mut guard = states.cached_state.get::<SurfaceAttributes>();
            matches!(guard.current().buffer, Some(BufferAssignment::NewBuffer(_)))
        });
        if attached {
            self.dirty = true;
        }

        on_commit_buffer_handler::<Self>(surface);

        // Shell surfaces: (re)arrange the layer map, and send the initial
        // configure the protocol requires before a client may attach a buffer.
        let layer_hit = {
            let map = layer_map_for_output(&self.output);
            map.layer_for_surface(surface, WindowSurfaceType::TOPLEVEL).cloned()
        };
        if let Some(layer) = layer_hit {
            layer_map_for_output(&self.output).arrange();
            let initial_sent = with_states(surface, |states| {
                states
                    .data_map
                    .get::<LayerSurfaceData>()
                    .map(|d| d.lock().unwrap().initial_configure_sent)
            })
            .unwrap_or(true);
            if !initial_sent {
                layer.layer_surface().send_configure();
                // A panel that asked for the keyboard has to be given it when
                // it appears, not when it is first clicked. Opened from a key
                // or from a script, a panel that waits to be clicked can never
                // be typed into at all -- which is what happened to the
                // assistant, and to the menu search before it.
                self.pending.push(Action::FocusLayer(layer.clone()));
            }
            return;
        }

        // Popups: the manager keeps their positions in step, and the protocol
        // wants a configure before the client may attach a buffer -- the same
        // rule layer surfaces follow above.
        self.popups.commit(surface);
        if let Some(PopupKind::Xdg(popup)) = self.popups.find_popup(surface) {
            let initial_sent = with_states(surface, |states| {
                states
                    .data_map
                    .get::<XdgPopupSurfaceData>()
                    .map(|d| d.lock().unwrap().initial_configure_sent)
            })
            .unwrap_or(true);
            if !initial_sent {
                let _ = popup.send_configure();
            }
        }

        // Windows need to hear about commits to track their own buffer state.
        //
        // Bound to a local first: in an `if let`, the temporary holding the
        // immutable borrow of self.space lives for the whole body, which
        // collides with anything here that needs self mutably.
        let committed = self
            .space
            .elements()
            .find(|w| w.wl_surface().map(|s| *s == *surface).unwrap_or(false))
            .cloned();
        if let Some(window) = committed {
            window.on_commit();

            // Now that it has a size, make sure it fits on the screen.
            self.fit_to_screen(&window);

            // Clients set their title after mapping, and change it as they run
            // (a terminal reports its cwd), so the published entry follows it.
            if let Some(pubd) = window.user_data().get::<Published>() {
                let (title, app_id) = with_states(surface, |states| {
                    let d = states.data_map.get::<XdgToplevelSurfaceData>();
                    match d {
                        Some(d) => {
                            let g = d.lock().unwrap();
                            (g.title.clone().unwrap_or_default(), g.app_id.clone().unwrap_or_default())
                        }
                        None => (String::new(), String::new()),
                    }
                });
                if !title.is_empty() && *pubd.title.borrow() != title {
                    pubd.handle.send_title(&title);
                    pubd.handle.send_app_id(&app_id);
                    pubd.handle.send_done();
                    *pubd.title.borrow_mut() = title;
                }
            }
        }
    }
}

impl Starx {
    /// The Top or Overlay shell surface under a point, if there is one.
    fn layer_under(&self, point: Point<f64, Logical>) -> Option<LayerSurface> {
        let map = layer_map_for_output(&self.output);
        [WlrLayer::Overlay, WlrLayer::Top]
            .iter()
            .find_map(|l| map.layer_under(*l, point).cloned())
    }

    /// Give a panel the keyboard, if it asked for it.
    ///
    /// The shell asks for `Exclusive` on its menu and its settings panel and
    /// implements a whole keyboard interface behind it -- type to search,
    /// arrows to move, Return to launch. None of that could ever run while this
    /// was ignored, and worse, the keystrokes went to the window behind the
    /// menu, so typing a command and pressing Return ran it somewhere else.
    fn focus_layer(
        &mut self,
        layer: &LayerSurface,
        keyboard: &KeyboardHandle<Starx>,
        serial: Serial,
    ) {
        if layer.cached_state().keyboard_interactivity == KeyboardInteractivity::None {
            return;
        }
        let surface = layer.wl_surface().clone();
        if keyboard.current_focus().as_ref() == Some(&surface) {
            return;
        }
        // Remember the window that had it, but only the first time: a menu
        // opening over a menu must not record the menu as the way back.
        if self.layer_focus_return.is_none() {
            if let Some(prev) = keyboard.current_focus() {
                if self.layer_under_surface(&prev).is_none() {
                    self.layer_focus_return = Some(prev);
                }
            }
        }
        keyboard.set_focus(self, Some(surface), serial);
    }

    /// Whether a surface belongs to a shell layer rather than a window.
    fn layer_under_surface(&self, surface: &WlSurface) -> Option<LayerSurface> {
        // Bound to a local: returning straight out of the iterator keeps the
        // map guard alive across the return, which it cannot be.
        let map = layer_map_for_output(&self.output);
        let found = map.layers().find(|l| l.wl_surface() == surface).cloned();
        found
    }

    /// Flip or slide a popup so it lands on the screen.
    ///
    /// A menu opened near the bottom of the display would otherwise be drawn
    /// off the edge. The positioner already knows how the client would like it
    /// adjusted; it only needs to be told what it has to fit inside, in the
    /// coordinates the popup is placed in -- which are relative to the window
    /// that opened it, not to the screen.
    fn unconstrain_popup(&self, popup: &PopupSurface) {
        let Ok(root) = find_popup_root_surface(&PopupKind::Xdg(popup.clone())) else { return };
        let Some(window) = self
            .space
            .elements()
            .find(|w| w.wl_surface().map(|s| *s == root).unwrap_or(false))
            .cloned()
        else {
            return;
        };
        let Some(window_geo) = self.space.element_geometry(&window) else { return };

        let mut target = layer_map_for_output(&self.output).non_exclusive_zone();
        target.loc -= get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
        target.loc -= window_geo.loc;

        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
    }

    /// Keep a window inside the area the bar has not reserved.
    ///
    /// A window is placed before it has said how big it wants to be, so its
    /// first commit is the first chance to check. It matters: a browser asking
    /// for 1100x720 plus a title bar is taller than an 800px screen, and left
    /// alone the bottom of the window simply hangs off the display, taking
    /// whatever lives down there with it.
    fn fit_to_screen(&mut self, window: &Window) {
        let size = window.geometry().size;
        if size.w <= 0 || size.h <= 0 {
            return;
        }
        // A window that asked to be maximised or fullscreen has already been
        // given the size it should have. Capping it to the work area here made
        // fullscreen stop short of the screen edges, which is the one thing
        // fullscreen has to get right.
        if Managed::get(window) {
            return;
        }
        let zone = layer_map_for_output(&self.output).non_exclusive_zone();

        // Too big: ask it to shrink. Queued, not sent from here -- this runs
        // during the window's own commit, and touching its xdg state there took
        // a lock the commit already held, which stopped the compositor dead the
        // moment a window larger than the screen appeared.
        let capped: Size<i32, Logical> =
            (size.w.min(zone.size.w), size.h.min(zone.size.h)).into();
        if capped != size {
            self.pending.push(Action::Resize(window.clone(), capped));
        }

        // Nudge it fully onto the screen, but only the once. Doing this on
        // every commit would drag a window back the moment you moved it past
        // an edge, which is the sort of help nobody asked for.
        if window.user_data().get::<Fitted>().is_none() {
            window.user_data().insert_if_missing(Fitted::default);
            if let Some(loc) = self.space.element_location(window) {
                let x = loc
                    .x
                    .min(zone.loc.x + zone.size.w - capped.w)
                    .max(zone.loc.x);
                let y = loc
                    .y
                    .min(zone.loc.y + zone.size.h - capped.h)
                    .max(zone.loc.y);
                if (x, y) != (loc.x, loc.y) {
                    self.space.map_element(window.clone(), (x, y), false);
                }
            }
        }
    }
}

/// Tell a window's animation that the compositor is about to change its shape
/// on purpose -- a maximise, a snap, a restore -- so the size change that comes
/// back from the client is animated rather than shown at once.
///
/// Without this a window's size would have to be smoothed whenever it changed,
/// including when the client changed it itself, and a terminal re-flowing or a
/// dialog growing to fit its text is not something to slow down. See
/// `anim::MORPH_WINDOW_MS`.
fn morph(window: &Window) {
    window
        .user_data()
        .get_or_insert(anim::WinAnim::default)
        .morph(std::time::Instant::now());
}

/// Marks a window as having been placed on screen once.
#[derive(Default)]
struct Fitted;

/// Whether we have sized this window ourselves.
///
/// Read during commit, so it cannot come from the toplevel: reading xdg state
/// there locks the same mutex the commit is already holding, and the whole
/// compositor stops the moment a window exists. Set from the request handlers
/// instead, which run outside that lock.
#[derive(Default)]
struct Managed(std::cell::Cell<bool>);

impl Managed {
    fn set(window: &Window, yes: bool) {
        window.user_data().insert_if_missing(Managed::default);
        if let Some(m) = window.user_data().get::<Managed>() {
            m.0.set(yes);
        }
    }

    fn get(window: &Window) -> bool {
        window
            .user_data()
            .get::<Managed>()
            .map(|m| m.0.get())
            .unwrap_or(false)
    }
}

/// Where a window sat, and how big it was, before something moved it wholesale.
///
/// Maximising, going fullscreen and minimising all park a window somewhere of
/// our choosing. Without this, coming back out of any of them left it at the
/// top-left corner, because the position it had was never written down.
///
/// The second cell is the size, and it is only set when the *compositor* chose
/// one -- a snap, or a maximise. Un-maximising can hand sizing back to the
/// client and let it remember, but a window dragged off the edge it was snapped
/// to has to come back mid-gesture, under the hand, at a size known right then.
/// So the size a window last chose for itself is written down at the moment it
/// is taken away, and `Some` here means "the compositor is holding this window
/// at a size of its own choosing".
#[derive(Default)]
struct Restore(
    std::cell::Cell<Option<Point<i32, Logical>>>,
    std::cell::Cell<Option<Size<i32, Logical>>>,
);

impl XdgShellHandler for Starx {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        surface.with_pending_state(|state| {
            state.states.set(xdg_toplevel::State::Activated);
        });
        surface.send_configure();

        // Cascade so a second window doesn't land exactly on the first.
        let n = self.space.elements().count() as i32;
        let pos = (60 + (n % 6) * 44, 50 + (n % 6) * 38);

        let window = Window::new_wayland_window(surface);

        // Publish it so the shell can list it. Title and app_id arrive on a
        // later commit, so seed with placeholders and correct them there.
        let handle = self
            .foreign_toplevel_list
            .new_toplevel::<Starx>("", "");
        window.user_data().insert_if_missing(|| Published {
            handle,
            title: std::cell::RefCell::new(String::new()),
        });

        self.space.map_element(window.clone(), pos, true);
        println!("[starx] window mapped at {:?}", pos);
        // The first window on a workspace is what fills in its mark.
        self.report_workspace();

        // Focus it immediately — a new window you have to click before typing
        // feels broken.
        if let (Some(kb), Some(surface)) = (self.seat.get_keyboard(), window.wl_surface()) {
            kb.set_focus(self, Some(surface.into_owned()), SERIAL_COUNTER.next_serial());
        }
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        // Bound to a local first: in an `if let`, the temporary holding the
        // immutable borrow of self.space lives for the whole body, which
        // collides with unmap_elem's mutable borrow.
        let closing = self
            .space
            .elements()
            .find(|w| w.toplevel() == Some(&surface))
            .cloned();
        let closed_here = closing.is_some();

        self.minimized.retain(|w| w.toplevel() != Some(&surface));
        // A window on another workspace can close on its own while you are
        // not looking at it. Left in, it would keep that workspace marked
        // as occupied for the rest of the session.
        let mut parked_closed = false;
        for held in self.parked.iter_mut() {
            let before = held.len();
            held.retain(|(w, _)| w.toplevel() != Some(&surface));
            parked_closed |= held.len() != before;
        }

        if let Some(window) = closing {
            if let Some(pubd) = window.user_data().get::<Published>() {
                pubd.handle.send_closed();
            }
            // Take a copy of the last frame before the window leaves the space:
            // afterwards there is no geometry to place it at and no texture to
            // draw. This is the whole reason a close can be animated at all.
            self.remember_for_closing(&window);
            self.space.unmap_elem(&window);
            println!("[starx] window closed");
        }
        if parked_closed || closed_here {
            self.report_workspace();
        }

        // Hand focus to whatever is left, else the keyboard goes nowhere.
        let next = self.space.elements().last().cloned();
        if let Some(kb) = self.seat.get_keyboard() {
            let target = next.and_then(|w| w.wl_surface().map(|s| s.into_owned()));
            kb.set_focus(self, target, SERIAL_COUNTER.next_serial());
        }
    }

    /// A window asking to be dragged.
    ///
    /// This is what happens when someone drags a titlebar: the client does not
    /// move itself, it asks the compositor to take over the pointer and move it.
    /// Leaving this unimplemented — which it was — meant every titlebar in
    /// Starx was inert, and the only way to move a window was Super+drag, which
    /// nobody would guess.
    fn move_request(&mut self, surface: ToplevelSurface, _seat: wl_seat::WlSeat, _serial: Serial) {
        let Some(window) = self.window_for(&surface) else { return };
        let Some(loc) = self.space.element_location(&window) else { return };
        self.space.raise_element(&window, true);
        // The grab offset, so the window keeps its position under the pointer
        // rather than jumping its corner to the cursor.
        self.drag = Some(Drag::Move(window, self.pointer_loc - loc.to_f64(), self.pointer_loc));
    }

    /// A window asking to be resized, from whichever edge was grabbed.
    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        _seat: wl_seat::WlSeat,
        _serial: Serial,
        _edges: xdg_toplevel::ResizeEdge,
    ) {
        let Some(window) = self.window_for(&surface) else { return };
        let size = window.geometry().size;
        self.space.raise_element(&window, true);
        // Only the bottom-right behaviour, whichever edge was actually grabbed:
        // resizing from the top or left has to move the window as it resizes,
        // and getting that half-right looks worse than being consistent.
        self.drag = Some(Drag::Resize(window, (size.w, size.h), self.pointer_loc));
    }

    /// The maximise button.
    fn maximize_request(&mut self, surface: ToplevelSurface) {
        let Some(window) = self.window_for(&surface) else { return };
        self.remember_place(&window);
        self.remember_size(&window);
        Managed::set(&window, true);
        // The area the bar has not reserved, which is what maximised means here.
        let zone = layer_map_for_output(&self.output).non_exclusive_zone();
        surface.with_pending_state(|state| {
            state.states.set(xdg_toplevel::State::Maximized);
            state.size = Some(zone.size);
        });
        morph(&window);
        surface.send_pending_configure();
        self.space.map_element(window, zone.loc, true);
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        surface.with_pending_state(|state| {
            state.states.unset(xdg_toplevel::State::Maximized);
            // Size back to None hands sizing to the client, which restores
            // whatever it was before it was maximised.
            state.size = None;
        });
        if let Some(window) = self.window_for(&surface) {
            morph(&window);
        }
        surface.send_pending_configure();

        // The size comes back on its own; the position does not. Maximising
        // moved the window to the corner of the work area, and leaving it there
        // is why un-maximising looked like it had only half worked.
        if let Some(window) = self.window_for(&surface) {
            Managed::set(&window, false);
            // Its own size again, so it is no longer one the compositor is
            // holding -- a later drag must not try to "restore" it.
            if let Some(r) = window.user_data().get::<Restore>() {
                r.1.set(None);
            }
            let back = window.user_data().get::<Restore>().and_then(|r| r.0.get());
            if let Some(at) = back {
                self.space.map_element(window, at, true);
            }
        }
    }

    /// Fullscreen is maximise without the bar's reservation.
    fn fullscreen_request(
        &mut self,
        surface: ToplevelSurface,
        _output: Option<wl_output::WlOutput>,
    ) {
        let Some(window) = self.window_for(&surface) else { return };
        self.remember_place(&window);
        self.remember_size(&window);
        Managed::set(&window, true);
        let size = self
            .output
            .current_mode()
            .map(|m| m.size.to_logical(1))
            .unwrap_or_default();
        surface.with_pending_state(|state| {
            state.states.set(xdg_toplevel::State::Fullscreen);
            state.size = Some(size);
        });
        morph(&window);
        surface.send_pending_configure();
        self.space.map_element(window, (0, 0), true);
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        let Some(window) = self.window_for(&surface) else {
            surface.with_pending_state(|state| {
                state.states.unset(xdg_toplevel::State::Fullscreen);
                state.size = None;
            });
            surface.send_pending_configure();
            return;
        };
        // Same two things un-maximising has to put back, for the same reason:
        // fullscreen moved the window to the corner and gave it the screen's
        // size, and neither of those comes back on its own. This was leaving a
        // window that had been fullscreen sitting at the origin, still flagged
        // as compositor-sized -- so the next screen-size change would silently
        // stretch it to the work area.
        let back = window.user_data().get::<Restore>();
        let size = back.and_then(|r| r.1.take());
        let at = back.and_then(|r| r.0.get());
        surface.with_pending_state(|state| {
            state.states.unset(xdg_toplevel::State::Fullscreen);
            state.size = size;
        });
        morph(&window);
        surface.send_pending_configure();
        Managed::set(&window, false);
        if let Some(at) = at {
            self.space.map_element(window, at, true);
        }
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        surface.with_pending_state(|state| {
            state.positioner = positioner;
        });
        self.unconstrain_popup(&surface);
        if let Err(e) = self.popups.track_popup(PopupKind::Xdg(surface)) {
            eprintln!("[starx] could not track a popup: {e}");
        }
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        surface.with_pending_state(|state| {
            state.positioner = positioner;
        });
        self.unconstrain_popup(&surface);
        surface.send_repositioned(token);
    }
    /// A menu asking for the keyboard and pointer until it closes.
    ///
    /// This is what makes a menu behave like one: arrow keys and Escape reach
    /// it, and a click anywhere else dismisses it rather than falling through
    /// to whatever was underneath. Without it a menu draws, and then will not
    /// go away.
    /// The minimise button.
    ///
    /// Left to the trait default this did nothing at all, in every window, in
    /// every application -- the button is drawn by the client, so it looked
    /// like a working control that was simply ignored.
    fn minimize_request(&mut self, surface: ToplevelSurface) {
        let Some(window) = self.window_for(&surface) else { return };
        self.remember_place(&window);
        // Into its chip: leave a picture of it flying there. The picture has
        // to be taken before the window leaves the Space, while there is still
        // a last frame to take it from.
        let chip = self.chip_for(&window);
        self.leave_behind(&window, anim::Leave::Minimise(chip));
        self.space.unmap_elem(&window);
        self.minimized.push(window);
        // A minimised window is on no workspace at all -- it has a chip in the
        // bar and nothing else -- so minimising the last one here empties this
        // workspace, and the mark has to say so rather than wait for the next
        // thing that happens to report.
        self.report_workspace();

        // Hand the keyboard to whatever is left, or it goes nowhere.
        let next = self.space.elements().last().cloned();
        if let Some(kb) = self.seat.get_keyboard() {
            let focus = next.and_then(|w| w.wl_surface().map(|s| s.into_owned()));
            kb.set_focus(self, focus, SERIAL_COUNTER.next_serial());
        }
    }

    fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: Serial) {
        let Some(seat) = Seat::<Self>::from_resource(&seat) else { return };
        let kind = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&kind) else { return };

        let Ok(mut grab) = self.popups.grab_popup(root, kind, &seat, serial) else { return };

        if let Some(keyboard) = seat.get_keyboard() {
            // Someone else already holds the keyboard and it is not this chain
            // of menus: refuse rather than steal it.
            if keyboard.is_grabbed()
                && !(keyboard.has_grab(serial)
                    || keyboard.has_grab(grab.previous_serial().unwrap_or(serial)))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            let focus = grab.current_grab();
            keyboard.set_focus(self, focus, serial);
            keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        }

        if let Some(pointer) = seat.get_pointer() {
            if pointer.is_grabbed()
                && !(pointer.has_grab(serial)
                    || pointer.has_grab(grab.previous_serial().unwrap_or(grab.serial())))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }
    }
}

impl ShmHandler for Starx {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl SeatHandler for Starx {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    /// Follow the keyboard with the clipboard.
    ///
    /// Smithay only ever sends a selection offer to the client holding
    /// data-device focus, and nothing sets that but this. Left unset, copying
    /// appeared to work and pasting never did, which reads like a bug in
    /// whichever app you were pasting into.
    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        let client = focused.and_then(|s| self.display_handle.get_client(s.id()).ok());
        set_data_device_focus(&self.display_handle, seat, client.clone());
        // The same handoff for the primary selection. Without it the middle
        // button pastes whatever the previously focused window had selected,
        // which is worse than pasting nothing.
        set_primary_focus(&self.display_handle, seat, client);
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        self.cursor_status = image;
    }
}

impl WlrLayerShellHandler for Starx {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        _wl_output: Option<wl_output::WlOutput>,
        _layer: WlrLayer,
        namespace: String,
    ) {
        // Single output; a client preference cannot point anywhere else.
        println!("[starx] shell surface: {namespace}");
        let mut map = layer_map_for_output(&self.output);
        if let Err(e) = map.map_layer(&LayerSurface::new(surface, namespace)) {
            eprintln!("[starx] could not map shell surface: {e:?}");
        }
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        let mut map = layer_map_for_output(&self.output);
        let gone = map
            .layers()
            .find(|l| l.layer_surface() == &surface)
            .cloned();
        // Where it was and what it looked like, before it is unmapped: a panel
        // the shell has closed leaves the way it arrived, from the picture it
        // last had, instead of vanishing between two frames.
        let leaving = gone.as_ref().and_then(|l| {
            let style = anim::panel_style(l.namespace())?;
            style.exit?;
            let (texture, shown) = l.user_data().get::<anim::LayerAnim>()?.leaving()?;
            let geo = map.layer_geometry(l)?;
            Some((style, texture, shown, geo.size))
        });
        if let Some(l) = gone {
            map.unmap_layer(&l);
        }
        drop(map);
        if let Some((style, texture, shown, size)) = leaving {
            let screen_w = self
                .output
                .current_mode()
                .map(|m| m.size.w as f32)
                .unwrap_or(1280.0);
            self.closing.push(anim::Ghost {
                texture,
                id: Id::new(),
                shadow_ids: ids9(),
                size,
                margin: (0, 0).into(),
                motion: anim::Motion {
                    from: shown,
                    born: std::time::Instant::now(),
                    kind: anim::Leave::Panel(style),
                    screen_w,
                },
            });
            self.dirty = true;
        }

        // A panel that held the keyboard has to hand it back, or the keyboard
        // goes nowhere for the rest of the session.
        let held = surface.wl_surface().clone();
        if self.seat.get_keyboard().and_then(|k| k.current_focus()) == Some(held) {
            let back = self.layer_focus_return.take();
            if let Some(kb) = self.seat.get_keyboard() {
                let back = back.filter(|s| s.alive());
                kb.set_focus(self, back, SERIAL_COUNTER.next_serial());
            }
        }
    }
}

impl ForeignToplevelListHandler for Starx {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.foreign_toplevel_list
    }
}

impl OutputHandler for Starx {}

impl SelectionHandler for Starx {
    type SelectionUserData = ();

    /// A window copied something (or the clipboard emptied): the desktop no
    /// longer holds it, and `clipboard` reads from that window.
    fn new_selection(&mut self, ty: SelectionTarget, source: Option<SelectionSource>, _seat: Seat<Self>) {
        if ty == SelectionTarget::Clipboard {
            self.clip_text = None;
            self.clip_mimes = source.map(|s| s.mime_types()).unwrap_or_default();
        }
    }

    /// A window is pasting what `clipboard set` put there.
    fn send_selection(&mut self, ty: SelectionTarget, _mime: String, fd: OwnedFd, _seat: Seat<Self>, _: &()) {
        if ty != SelectionTarget::Clipboard {
            return;
        }
        let text = self.clip_text.clone().unwrap_or_default();
        // A thread, because a pipe holds 64 KiB and a window that never reads
        // would otherwise stall the desktop on a long text.
        let _ = std::thread::Builder::new().name("starx-paste".into()).spawn(move || {
            let mut f = std::fs::File::from(fd);
            let _ = std::io::Write::write_all(&mut f, text.as_bytes());
        });
    }
}

/// Everything from a pipe until its writer closes it, at most `max` bytes,
/// or an error once `limit` has passed without the end. Non-blocking with
/// short naps rather than a blocking read: a window that never closes its end
/// must not hold this thread and the pipe for good.
fn read_pipe(rd: std::io::PipeReader, max: usize, limit: std::time::Duration) -> Result<Vec<u8>, String> {
    use smithay::reexports::rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
    use std::io::Read;
    let mut rd = rd;
    let flags = fcntl_getfl(&rd).map_err(|e| format!("fcntl: {e}"))?;
    fcntl_setfl(&rd, flags | OFlags::NONBLOCK).map_err(|e| format!("fcntl: {e}"))?;
    let deadline = std::time::Instant::now() + limit;
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match rd.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                let take = n.min(max - out.len());
                out.extend_from_slice(&buf[..take]);
                if out.len() >= max {
                    return Ok(out);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    return Err("the window holding it did not hand it over".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("read: {e}")),
        }
    }
}

impl DataDeviceHandler for Starx {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

impl PrimarySelectionHandler for Starx {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.primary_selection_state
    }
}

impl ClientDndGrabHandler for Starx {}
impl ServerDndGrabHandler for Starx {
    fn send(&mut self, _mime_type: String, _fd: OwnedFd, _seat: Seat<Self>) {}
}

delegate_compositor!(Starx);
delegate_xdg_shell!(Starx);
delegate_shm!(Starx);
delegate_seat!(Starx);
delegate_data_device!(Starx);
delegate_primary_selection!(Starx);
delegate_output!(Starx);
delegate_layer_shell!(Starx);
delegate_foreign_toplevel_list!(Starx);
delegate_session_lock!(Starx);

/// What is on the screen while it is locked.
///
/// One surface per output. There is one output today, but the protocol is
/// written per-output and a lock that covered only the first screen of two
/// would be a lock with a window next to it.
pub struct LockState {
    surfaces: Vec<LockSurface>,
}

impl SessionLockHandler for Starx {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.lock_state
    }

    /// Confirm at once, because at this point it is already true.
    ///
    /// `SessionLocker::lock()` promises the client that nothing of the session
    /// is visible any more. The first version of this held the confirmation
    /// back until a lock surface existed, reasoning that a promise made before
    /// anything covered the screen would be a lie.
    ///
    /// **It deadlocked, and silently.** The client creates its lock surfaces
    /// in response to `locked`; this was waiting for a lock surface before
    /// sending `locked`. Neither side is wrong on its own and neither times
    /// out: the screen went black, stayed black, and the shell sat in
    /// `blocking_dispatch` with no event to wake it -- so it never read the
    /// verdict on a password either. It looked exactly like a lock screen that
    /// refuses every password, including the correct one.
    ///
    /// The promise is kept by `build_elements`: from the moment `lock` below
    /// is `Some` it draws the lock surfaces and nothing else, and with no
    /// surfaces yet that is a blank frame. So no *further* frame of the
    /// session can reach the screen after this line, which is the guarantee
    /// that matters -- the protocol exists to stop a client drawing over a
    /// desktop it wrongly believes is hidden.
    ///
    /// Being exact about what it does not promise: the frame already scanned
    /// out stays on the monitor until the next flip, so for up to one frame a
    /// photograph would still show the desktop. That is the image that was
    /// there a moment earlier with somebody standing in front of it, and
    /// closing it would mean deferring the confirmation again -- which is the
    /// mechanism that just deadlocked.
    fn lock(&mut self, confirmation: SessionLocker) {
        // The last gate, and the only one on this path. `Action::Lock` and the
        // `lock` verb both check first, but the start menu's Lock entry calls
        // `ext_session_lock_v1` straight from the shell and reaches here
        // without passing either -- which on the live image, where nobody has
        // a password, put up a screen that could never be opened again.
        //
        // Dropping the confirmation is how the protocol says no: `finished`
        // goes to the client, which unbinds and never draws.
        if self.lockable.load(Ordering::Relaxed) == LOCKABLE_NO {
            eprintln!("[starx] refusing to lock: this account has no password");
            drop(confirmation);
            self.tell_shell("no-lock nopassword");
            return;
        }
        // An account with no password: say so before the lock is confirmed, so
        // the shell's first frame is a button and not a password field. The
        // shell asks for `unlock-open` instead of `unlock <password>`, and this
        // is the only side that decides whether that is allowed -- see the verb.
        if self.lockable.load(Ordering::Relaxed) == LOCKABLE_OPEN {
            self.tell_shell("lock-mode open");
        }
        self.lock = Some(LockState { surfaces: Vec::new() });
        // The lock screen comes up out of black, not out of the desktop: there
        // is never a frame of the session under a fade.
        self.lock_at = Some(std::time::Instant::now());
        self.lock_failures.store(0, Ordering::Relaxed);
        // An Alt+Tab in progress ends here rather than surviving the lock.
        // Its card is a list of the windows that are open, which is session
        // information, and while locked the shortcut table is off -- so the Alt
        // key coming up would never be seen and the card would be waiting on
        // the other side of the password.
        if self.switcher.is_some() {
            self.switcher = None;
            self.report_switcher();
        }
        // Nor does the overview, for the same reason and more of it: it is a
        // picture of the contents of every window on the workspace, and the
        // lock screen exists so that picture is not available to whoever is
        // standing there.
        if self.over.is_some() {
            self.close_overview(false);
        }
        // Everything the desktop was doing stops being reachable from here on:
        // the keyboard focus goes with it, so a keystroke cannot land in a
        // terminal that is no longer drawn.
        if let Some(kbd) = self.seat.get_keyboard() {
            kbd.set_focus(self, None, SERIAL_COUNTER.next_serial());
        }
        self.dirty = true;
        eprintln!("[starx] locked");
        confirmation.lock();
    }

    fn unlock(&mut self) {
        self.lock = None;
        self.lock_at = None;
        // The desktop comes back up out of black.
        self.reveal_at = Some(std::time::Instant::now());
        self.dirty = true;
        eprintln!("[starx] unlocked");
        // Give the keyboard back to whatever is on top, the same way a
        // workspace switch does.
        let next = self.space.elements().last().cloned();
        if let Some(kb) = self.seat.get_keyboard() {
            let focus = next.and_then(|w| w.wl_surface().map(|s| s.into_owned()));
            kb.set_focus(self, focus, SERIAL_COUNTER.next_serial());
        }
    }

    fn new_surface(
        &mut self,
        surface: LockSurface,
        _output: smithay::reexports::wayland_server::protocol::wl_output::WlOutput,
    ) {
        let size = self
            .output
            .current_mode()
            .map(|m| m.size.to_logical(1))
            .unwrap_or_default();
        surface.with_pending_state(|state| {
            state.size = Some((size.w as u32, size.h as u32).into());
        });
        surface.send_configure();
        // Give it the keyboard. Nothing else will: `lock` above dropped focus
        // so that a keystroke could not land in a terminal that is no longer
        // drawn, and without this step it stays dropped -- the password would
        // be typed into a session with no focused surface and never reach the
        // lock screen at all. The screen would look right and refuse every
        // password, including the correct one.
        //
        // Only the first surface takes it. With two outputs there are two lock
        // surfaces and only one keyboard, and the one to give it to is the one
        // that arrived first, which is the one the shell draws on.
        if self
            .lock
            .as_ref()
            .is_some_and(|l| l.surfaces.is_empty())
        {
            if let Some(kbd) = self.seat.get_keyboard() {
                let wl = surface.wl_surface().clone();
                kbd.set_focus(self, Some(wl), SERIAL_COUNTER.next_serial());
            }
        }
        if let Some(lock) = self.lock.as_mut() {
            lock.surfaces.push(surface);
        }
        self.dirty = true;
    }
}

#[derive(Default)]
struct ClientState {
    compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _id: ClientId) {}
    fn disconnected(&self, _id: ClientId, _reason: DisconnectReason) {}
}

// -------------------------------------------------------------------- main

/// Write the wallpaper to a PNG and exit.
///
/// The wallpaper only exists inside a running compositor, so this is the only
/// way to review it directly.
fn wallpaper_snapshot(
    path: &str,
    w: i32,
    h: i32,
    style: wallpaper::Style,
) -> Result<(), Box<dyn std::error::Error>> {
    let argb = wallpaper::generate(w, h, style);
    // generate() emits ARGB8888 (B,G,R,A in memory); PNG wants RGBA.
    let mut rgba = Vec::with_capacity(argb.len());
    for px in argb.chunks_exact(4) {
        rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
    }
    let file = std::fs::File::create(path)?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w as u32, h as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()?.write_image_data(&rgba)?;
    println!("[starx] wrote {path} ({w}x{h})");
    Ok(())
}

/// Write a framebuffer readback out as a PNG.
///
/// Shared by both backends, which is the whole reason it is a function. This
/// was inline in the winit loop and had no counterpart at all in the DRM one,
/// so on the only build that runs on real hardware `screenshot` -- the verb,
/// the Print key, and the Screenshot entry in the start menu -- answered ok and
/// wrote nothing. It went unnoticed because every check that reads a picture
/// read it through the hypervisor instead.
///
/// `bottom_up` says which way round the rows arrived, and the two backends do
/// not agree. Reading back the default framebuffer -- what winit renders into
/// -- hands over the bottom row first, so writing rows straight out yields a
/// vertical mirror of what is on screen; that once made a broken display look
/// correct. An offscreen buffer is already the right way up, and flipping it
/// too produced exactly the same mirror in reverse, which the `wallpaper` check
/// caught by reading a pixel that is lavender at the top of this wallpaper and
/// cyan at the bottom.
fn write_shot(path: &str, rgba: Vec<u8>, w: u32, h: u32, bottom_up: bool) {
    let stride = (w * 4) as usize;
    if stride == 0 || rgba.len() < stride * h as usize {
        eprintln!("[starx] screenshot: {} bytes is not {w}x{h}", rgba.len());
        return;
    }
    let mut rgba: Vec<u8> = if bottom_up {
        rgba.chunks_exact(stride).rev().flat_map(|row| row.iter().copied()).collect()
    } else {
        rgba
    };
    rgba.truncate(stride * h as usize);
    let f = match std::fs::File::create(path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("[starx] screenshot: cannot write {path}: {e}");
            return;
        }
    };
    let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    match enc.write_header().and_then(|mut wr| wr.write_image_data(&rgba)) {
        Ok(()) => println!("[starx] wrote {path} ({w}x{h})"),
        Err(e) => eprintln!("[starx] screenshot: {path}: {e}"),
    }
}

/// What a frame is made of, and the textures worth keeping between frames.
///
/// The wallpaper is uploaded once — it never changes, and a stable Id is what
/// keeps damage tracking from treating it as new work every frame. Shadows are
/// identical for identical window sizes, and windows rarely resize.
struct RenderCache {
    /// The texture, the size it was drawn at, and which style it is. All
    /// three have to match what is wanted or it is drawn again.
    wallpaper: Option<(GlesTexture, i32, i32, wallpaper::Style)>,
    wallpaper_id: Id,
    shadows: HashMap<(i32, i32, bool), GlesTexture>,
    /// The built-in pointer, uploaded once.
    cursor: Option<(GlesTexture, i32, i32)>,
    cursor_id: Id,
    /// The rounded-corner shader, compiled on the first frame that wants it.
    ///
    /// `None` means square corners, and that is a legitimate resting state
    /// twice over: STARX_ROUNDED=0 turns the feature off, and a driver that
    /// will not compile the shader gets a desktop rather than an error.
    /// Compiled here rather than at startup because compiling needs the
    /// renderer, and the renderer belongs to whichever backend is running.
    rounded: Option<smithay::backend::renderer::gles::GlesTexProgram>,
    rounded_tried: bool,
    /// Flat black, stretched over the whole screen behind the overview.
    ///
    /// Eight by eight rather than one by one: a 1x1 texture is legal and some
    /// drivers still sample it badly when it is stretched a thousandfold, and
    /// the difference in memory is two hundred and fifty bytes.
    dim: Option<GlesTexture>,
    dim_id: Id,
    /// The same black, as the curtain the desktop comes up out of. Its own id,
    /// because the dim and the curtain can be on screen together and one id on
    /// two elements is a single element to the damage tracker.
    curtain_id: Id,
    /// The wallpaper that was on before the one being faded in, and the id it
    /// was drawn under, for as long as the fade lasts.
    wallpaper_prev: Option<(GlesTexture, Id)>,
    /// The shadow template, unfocused and focused. See `Shade`.
    shadow_tpl: [Option<GlesTexture>; 2],
}

impl Default for RenderCache {
    fn default() -> Self {
        Self {
            wallpaper: None,
            cursor: None,
            cursor_id: Id::new(),
            // Allocated once, deliberately: a fresh Id every frame would make
            // the damage tracker treat the wallpaper as new work every time.
            wallpaper_id: Id::new(),
            shadows: HashMap::new(),
            rounded: None,
            rounded_tried: false,
            dim: None,
            dim_id: Id::new(),
            curtain_id: Id::new(),
            wallpaper_prev: None,
            shadow_tpl: [None, None],
        }
    }
}

/// Build the element list for one frame, back to front.
///
/// Shared by both backends. Winit and DRM differ in how they obtain a
/// framebuffer and how they present it, not in what a frame contains — so this
/// is the part that must not be written twice.
///
/// This builds the list by hand rather than calling space_render_elements,
/// which was the earlier approach. That helper gives one alpha and one scale to
/// the whole scene, and animating a window needs its own: a window that is
/// still appearing is drawn faded and slightly small while its neighbours are
/// not. Building it here also puts the layer surfaces where the layer map says
/// they are — Space::render_elements_for_output positions them at the output
/// origin, which once drew the bar at (0,0) instead of its arranged position.

/// The pointer, as render elements.
///
/// Lifted out of `build_elements` when the lock screen needed one too. A
/// locked screen still has something to click, and two copies of this is how
/// the cursor ends up drawn one way on the desktop and another on the lock
/// screen without anybody deciding that.
fn cursor_elements(
    renderer: &mut GlesRenderer,
    state: &Starx,
    cache: &mut RenderCache,
    scale: UtilScale<f64>,
    plain: bool,
) -> Vec<StarxElement> {
    let mut elements: Vec<StarxElement> = Vec::new();
    // `plain` is the lock screen, and it is not a style choice.
    //
    // A client cursor image is a client surface, of whatever size the client
    // asked for -- the protocol does not cap it -- and the pointer is drawn
    // above everything, lock screen included. So a program already running in
    // the session can set a full-screen "cursor", wait for the screen to lock,
    // and have its own pixels painted over the top of it: a convincing fake
    // password field is a few hundred lines of Wayland client.
    //
    // While locked the pointer is therefore the compositor's own arrow, drawn
    // from `cursor.rs` and owned by nothing that can be talked to.
    let status = if plain {
        &CursorImageStatus::Named(Default::default())
    } else {
        &state.cursor_status
    };
    match status {
        CursorImageStatus::Hidden => {}
        // A client asked for its own image -- an I-beam over text, a resize
        // arrow over an edge. It hands us a surface and the point within it
        // that actually does the pointing.
        CursorImageStatus::Surface(surface) => {
            let hotspot = with_states(surface, |states| {
                states
                    .data_map
                    .get::<Mutex<CursorImageAttributes>>()
                    .map(|a| a.lock().unwrap().hotspot)
                    .unwrap_or_default()
            });
            let at = state.pointer_loc.to_i32_round::<i32>() - hotspot;
            for e in render_elements_from_surface_tree::<_, WaylandSurfaceRenderElement<GlesRenderer>>(
                renderer,
                surface,
                at.to_physical(1),
                scale,
                1.0,
                Kind::Cursor,
            ) {
                elements.push(StarxElement::Surface(crate::warp::Warp::new(
                    e,
                    (0, 0).into(),
                    1.0,
                    1.0,
                    (0, 0).into(),
                )));
            }
        }
        // Everything else -- including every named shape we do not have art
        // for -- gets the arrow. A pointer of roughly the right shape beats no
        // pointer, which is what was drawn before.
        CursorImageStatus::Named(_) => {
            if cache.cursor.is_none() {
                let (buf, w, h) = cursor::generate();
                match renderer.import_memory(&buf, Fourcc::Argb8888, (w, h).into(), false) {
                    Ok(t) => cache.cursor = Some((t, w, h)),
                    Err(e) => eprintln!("[starx] cursor upload failed: {e:?}"),
                }
            }
            if let Some((tex, w, h)) = cache.cursor.clone() {
                let at = state.pointer_loc.to_i32_round::<i32>();
                elements.push(StarxElement::Texture(
                    TextureRenderElement::from_static_texture(
                        cache.cursor_id.clone(),
                        renderer.context_id(),
                        (
                            (at.x - cursor::HOTSPOT.0) as f64,
                            (at.y - cursor::HOTSPOT.1) as f64,
                        ),
                        tex,
                        1,
                        Transform::Normal,
                        Some(1.0),
                        None,
                        Some((w, h).into()),
                        None,
                        Kind::Cursor,
                    ),
                ));
            }
        }
    }
    elements
}

/// How opaque the lock screen is this instant.
///
/// It comes up out of black, never out of the desktop: the lock screen exists
/// so that nothing of the session is visible, and a crossfade from the session
/// would be exactly the frames in which it still was.
fn lock_alpha(state: &Starx, now: std::time::Instant) -> f32 {
    use starx_motion::{feel, progress};
    match state.lock_at {
        Some(at) => feel::ARRIVE.at(progress(at, now, feel::LOCK_IN)),
        None => 1.0,
    }
}

/// How much of a black sheet is still over the desktop, 1 to 0: the session
/// starting, or a lock being cleared. The desktop comes up out of the dark
/// instead of being there between one frame and the next.
fn curtain_alpha(state: &Starx, now: std::time::Instant) -> f32 {
    use starx_motion::{feel, progress};
    match state.reveal_at {
        Some(at) => 1.0 - feel::ARRIVE.at(progress(at, now, feel::REVEAL)),
        None => 0.0,
    }
}

/// The flat black texture the overview's dim and the curtain are both drawn
/// from, made once.
///
/// Eight by eight rather than one by one: a 1x1 texture is legal and some
/// drivers still sample it badly when it is stretched a thousandfold, and the
/// difference in memory is two hundred and fifty bytes.
fn black(renderer: &mut GlesRenderer, cache: &mut RenderCache) -> Option<GlesTexture> {
    if cache.dim.is_none() {
        // ARGB8888, premultiplied: opaque black is zero colour and full alpha,
        // and the element's own alpha does the rest.
        let px: Vec<u8> = std::iter::repeat([0u8, 0, 0, 255]).take(64).flatten().collect();
        match renderer.import_memory(&px, Fourcc::Argb8888, (8, 8).into(), false) {
            Ok(t) => cache.dim = Some(t),
            Err(e) => eprintln!("[starx] black sheet upload failed: {e:?}"),
        }
    }
    cache.dim.clone()
}

/// A shadow to be drawn under a window: whose ids it uses, the size of the
/// window it was made for, the rectangle that window is drawn in now, and how
/// strong.
///
/// A big window's shadow is not a texture of its own. It is drawn in nine
/// slices from one small template -- four corners, four edge strips stretched
/// along their length, and the middle left out -- because a shadow is the same
/// all the way along an edge. The alternative was generating a texture for the
/// window's exact size, which is a million pixels of distance arithmetic for a
/// maximised one, on the thread that draws, every time a window changed size:
/// measured in the VM, a terminal opening stalled the compositor for over a
/// hundred milliseconds twice over, and the window arrived in three frames.
struct Shade {
    ids: [Id; 9],
    focused: bool,
    natural: (i32, i32),
    rect: anim::Rectf,
    alpha: f32,
}

/// The shadow template for one focus state, made the first time it is wanted
/// and then kept.
fn shadow_template(
    renderer: &mut GlesRenderer,
    cache: &mut RenderCache,
    focused: bool,
) -> Option<GlesTexture> {
    let i = focused as usize;
    if cache.shadow_tpl[i].is_none() {
        let buf = shadow::template(focused);
        match renderer.import_memory(
            &buf,
            Fourcc::Argb8888,
            (shadow::TEMPLATE, shadow::TEMPLATE).into(),
            false,
        ) {
            Ok(t) => cache.shadow_tpl[i] = Some(t),
            Err(e) => eprintln!("[starx] shadow template upload failed: {e:?}"),
        }
    }
    cache.shadow_tpl[i].clone()
}

/// Put one shadow into the frame.
fn emit_shadow(
    elements: &mut Vec<StarxElement>,
    renderer: &mut GlesRenderer,
    cache: &mut RenderCache,
    s: &Shade,
) {
    use smithay::utils::Rectangle as Rect;
    let ctx = renderer.context_id();
    if s.alpha <= 0.002 || s.natural.0 <= 0 || s.natural.1 <= 0 {
        return;
    }
    let (sx, sy) = (s.rect.w / s.natural.0 as f32, s.rect.h / s.natural.1 as f32);

    if !shadow::sliceable(s.natural.0, s.natural.1) {
        // A small window: a texture of its own is small too.
        let key = (s.natural.0, s.natural.1, s.focused);
        let tex = match cache.shadows.get(&key) {
            Some(t) => t.clone(),
            None => {
                let (buf, tw, th) = shadow::generate(s.natural.0, s.natural.1, s.focused);
                match renderer.import_memory(&buf, Fourcc::Argb8888, (tw, th).into(), false) {
                    Ok(t) => {
                        cache.shadows.insert(key, t.clone());
                        t
                    }
                    Err(e) => {
                        eprintln!("[starx] shadow upload failed: {e:?}");
                        return;
                    }
                }
            }
        };
        let pad = shadow::PAD as f32;
        elements.push(StarxElement::Texture(TextureRenderElement::from_static_texture(
            s.ids[8].clone(),
            ctx,
            ((s.rect.x - pad * sx) as f64, (s.rect.y - pad * sy) as f64),
            tex,
            1,
            Transform::Normal,
            Some(s.alpha),
            None,
            Some((
                ((s.natural.0 as f32 + pad * 2.0) * sx).round().max(1.0) as i32,
                ((s.natural.1 as f32 + pad * 2.0) * sy).round().max(1.0) as i32,
            )
                .into()),
            None,
            Kind::Unspecified,
        )));
        return;
    }

    let Some(tex) = shadow_template(renderer, cache, s.focused) else { return };
    let c = shadow::SLICE as f32;
    let (t, m) = (shadow::TEMPLATE as f64, shadow::MID as f64);
    let pad = shadow::PAD as f32;
    // How much the template is scaled by: the way the window's own size changed,
    // but never so much that the corners would overlap.
    let sp = ((sx + sy) * 0.5)
        .min(s.rect.w / (2.0 * (c - pad)))
        .min(s.rect.h / (2.0 * (c - pad)))
        .clamp(0.05, 2.0);
    let (ox, oy) = (s.rect.x - pad * sp, s.rect.y - pad * sp);
    let (ow, oh) = (s.rect.w + 2.0 * pad * sp, s.rect.h + 2.0 * pad * sp);
    let cs = c * sp;
    // The cut lines, rounded once, so neighbouring slices meet exactly.
    let xs = [ox, ox + cs, ox + ow - cs, ox + ow].map(|v| v.round() as i32);
    let ys = [oy, oy + cs, oy + oh - cs, oy + oh].map(|v| v.round() as i32);
    let cf = c as f64;
    // (source rectangle in the template, which columns and rows it fills)
    let slices: [((f64, f64, f64, f64), (usize, usize)); 8] = [
        ((0.0, 0.0, cf, cf), (0, 0)),
        ((cf, 0.0, m, cf), (1, 0)),
        ((t - cf, 0.0, cf, cf), (2, 0)),
        ((0.0, cf, cf, m), (0, 1)),
        ((t - cf, cf, cf, m), (2, 1)),
        ((0.0, t - cf, cf, cf), (0, 2)),
        ((cf, t - cf, m, cf), (1, 2)),
        ((t - cf, t - cf, cf, cf), (2, 2)),
    ];
    for (i, ((sx0, sy0, sw, sh), (col, row))) in slices.into_iter().enumerate() {
        let (x0, x1) = (xs[col], xs[col + 1]);
        let (y0, y1) = (ys[row], ys[row + 1]);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        elements.push(StarxElement::Texture(TextureRenderElement::from_static_texture(
            s.ids[i].clone(),
            ctx.clone(),
            (x0 as f64, y0 as f64),
            tex.clone(),
            1,
            Transform::Normal,
            Some(s.alpha),
            Some(Rect::new((sx0, sy0).into(), (sw, sh).into())),
            Some((x1 - x0, y1 - y0).into()),
            None,
            Kind::Unspecified,
        )));
    }
}

fn build_elements(
    renderer: &mut GlesRenderer,
    state: &Starx,
    output: &Output,
    output_size: Size<i32, Logical>,
    cache: &mut RenderCache,
) -> Vec<StarxElement> {
    use starx_motion::{feel, progress};

    let mut elements: Vec<StarxElement> = Vec::new();
    let scale = UtilScale::from(1.0);
    let now = std::time::Instant::now();

    // Locked: the lock surface and nothing else.
    //
    // Returning early is the security boundary of this whole feature, and it
    // is written as an early return rather than as conditions sprinkled
    // through the builder below so that there is exactly one place to read.
    // Nothing after this line can put a window, the bar, the wallpaper or a
    // popup on screen.
    //
    // An empty list when there is no surface yet is deliberate and is the
    // safe direction: the frame comes out as the clear colour, which is a
    // blank screen. The tempting alternative -- fall back to drawing the
    // desktop until the lock screen is ready -- would put the session on
    // display at exactly the moment it is supposed to be hidden.
    if let Some(lock) = state.lock.as_ref() {
        // The pointer first, because this list is read front to back and the
        // first element is the topmost. Pushed after the lock surface it was
        // drawn *behind* an opaque full-screen surface, which is a pointer
        // that does not exist -- and a lock screen with a password field that
        // cannot be aimed at is worse than one with no pointer at all.
        elements.extend(cursor_elements(renderer, state, cache, scale, true));
        let alpha = lock_alpha(state, now);
        for surface in &lock.surfaces {
            let wl = surface.wl_surface();
            for e in render_elements_from_surface_tree::<
                _,
                WaylandSurfaceRenderElement<GlesRenderer>,
            >(renderer, wl, (0, 0), scale, alpha, Kind::Unspecified)
            {
                elements.push(StarxElement::Plain(e));
            }
        }
        return elements;
    }

    // Once per session, and only if anyone asked for it. `rounded_tried`
    // rather than checking `rounded.is_none()`: a driver that refuses the
    // shader would otherwise be asked again every frame, forever.
    if crate::rounded::enabled() && !cache.rounded_tried {
        cache.rounded_tried = true;
        cache.rounded = crate::rounded::program(renderer);
    }

    // The pointer, before anything else: this list is read front to back,
    // so the first element is the topmost.
    elements.extend(cursor_elements(renderer, state, cache, scale, false));

    // The curtain, just under the pointer and over everything else.
    let curtain = curtain_alpha(state, now);
    if curtain > 0.002 {
        if let Some(tex) = black(renderer, cache) {
            elements.push(StarxElement::Texture(TextureRenderElement::from_static_texture(
                cache.curtain_id.clone(),
                renderer.context_id(),
                (0.0, 0.0),
                tex,
                1,
                Transform::Normal,
                Some(curtain),
                None,
                Some((output_size.w, output_size.h).into()),
                None,
                Kind::Unspecified,
            )));
        }
    }

    let focus_surface = state.seat.get_keyboard().and_then(|k| k.current_focus());
    // A window being dragged has its position rewritten every frame. Easing
    // toward that would just lag the pointer, so it is exempted.
    let dragging = state.drag.as_ref().map(|d| match d {
        Drag::Move(w, _, _) => w.clone(),
        Drag::Resize(w, _, _) => w.clone(),
    });

    // The overview: live, or just put away and still flying home. How far in it
    // is comes from a spring, so closing it half-open turns it round in place.
    let overview = state.over.as_ref().or(state.over_ghost.as_ref());
    let over_p = if overview.is_some() { state.over_p.get(now).clamp(0.0, 1.0) } else { 0.0 };
    let screen = (output_size.w as f32, output_size.h as f32);

    let map = layer_map_for_output(output);

    // Front to back, which is the order a render element list is read in.
    // Overlay and Top sit above every window; Bottom and Background below.
    //
    // Most layer surfaces are drawn exactly as they came. The shell's own
    // panels -- the start menu, the calendar, Settings, the toast stack -- are
    // animated here, from the finished picture the shell drew once, so what
    // moves is a texture and the shell never has to redraw a big panel sixty
    // times a second to make one appear. See `anim::panel_style`.
    let layer_elements = |elements: &mut Vec<StarxElement>,
                          renderer: &mut GlesRenderer,
                          which: WlrLayer| {
        for layer in map.layers_on(which) {
            let geo = map.layer_geometry(layer).unwrap_or_default();
            let style = anim::panel_style(layer.namespace());
            let (drawn, alpha, animating) = match style {
                Some(style) => {
                    let la = layer.user_data().get_or_insert(anim::LayerAnim::default);
                    // Keep hold of what it is drawn from, for when it is destroyed.
                    let ctx = renderer.context_id();
                    if let Some(t) = smithay::backend::renderer::utils::with_renderer_surface_state(
                        layer.wl_surface(),
                        |st| st.texture::<GlesTexture>(ctx).cloned(),
                    )
                    .flatten()
                    {
                        la.remember(t);
                    }
                    let live = anim::Rectf::from_logical(geo.loc, geo.size);
                    let (drawn, alpha) = la.frame(now, live, &style);
                    (drawn, alpha, !la.settled(now))
                }
                None => (anim::Rectf::from_logical(geo.loc, geo.size), 1.0, false),
            };
            let els = layer.render_elements::<WaylandSurfaceRenderElement<GlesRenderer>>(
                renderer,
                geo.loc.to_physical(1),
                scale,
                alpha,
            );
            if !animating {
                // At rest, and the common case by far: untouched.
                for e in els {
                    elements.push(StarxElement::Plain(e));
                }
                continue;
            }
            let live = anim::Rectf::from_logical(geo.loc, geo.size);
            let (sx, sy) = (
                drawn.w as f64 / live.w.max(1.0) as f64,
                drawn.h as f64 / live.h.max(1.0) as f64,
            );
            let shift = Point::from((
                (drawn.x - live.x).round() as i32,
                (drawn.y - live.y).round() as i32,
            ));
            for e in els {
                elements.push(StarxElement::Surface(crate::warp::Warp::new(
                    e,
                    geo.loc.to_physical(1),
                    sx,
                    sy,
                    shift,
                )));
            }
        }
    };

    layer_elements(&mut elements, renderer, WlrLayer::Overlay);
    layer_elements(&mut elements, renderer, WlrLayer::Top);

    // --- windows, topmost first --------------------------------------------
    // Collected first so the shadow pass below can reuse the same animation
    // frame rather than recomputing it and risking a different answer.
    let mut shades: Vec<Shade> = Vec::new();
    // Every size a shadow texture is still wanted for this frame.
    let mut keep: std::collections::HashSet<(i32, i32)> = std::collections::HashSet::new();

    for window in state.space.elements().rev() {
        let Some(loc) = state.space.element_location(window) else { continue };
        let focused = window
            .wl_surface()
            .zip(focus_surface.as_ref())
            .map(|(s, f)| *s == *f)
            .unwrap_or(false);
        let geometry = window.geometry();
        let geo = geometry.size;
        keep.insert((geo.w, geo.h));

        // Where this window sits in the overview, if it has a place in it. The
        // layout was computed when it opened -- see `open_overview` -- so this
        // is a lookup, not a decision.
        let tile = overview.and_then(|o| {
            o.tiles
                .iter()
                .position(|t| t.window == *window)
                .map(|i| (i, &o.tiles[i], state.over.is_some() && o.sel == i))
        });

        let live = anim::Rectf::from_logical(loc, geo);
        let anim = window.user_data().get_or_insert(anim::WinAnim::default);
        let cx = anim::Ctx {
            focused,
            dragging: dragging.as_ref() == Some(window),
            screen,
            tile: tile.map(|(_, t, selected)| anim::TileCtx { rect: t.rect(), p: over_p, selected }),
        };
        let f = anim.frame(now, live, &cx);

        // Keep hold of what this window is drawn from, for when it closes or
        // is minimised.
        if let Some(surface) = window.wl_surface() {
            let ctx = renderer.context_id();
            if let Some(t) = smithay::backend::renderer::utils::with_renderer_surface_state(
                &surface,
                |st| st.texture::<GlesTexture>(ctx).cloned(),
            )
            .flatten()
            {
                anim.remember(t, geometry.loc, geo);
            }
        }

        // Nothing committed yet: nothing to draw, and no shadow to cast.
        if geo.w <= 0 || geo.h <= 0 || f.alpha <= 0.0 {
            continue;
        }

        // render_elements wants the origin of the surface tree, which is not
        // where the window appears: a client drawing its own decorations keeps
        // invisible margin outside its geometry, and geometry().loc is how far
        // in the visible part starts. The Space stores the visible position, so
        // the margin has to come back off before drawing -- leaving it on drew
        // every window a couple of dozen pixels high.
        let surface_at = loc - geometry.loc;
        let els = window.render_elements::<WaylandSurfaceRenderElement<GlesRenderer>>(
            renderer,
            surface_at.to_physical(1),
            scale,
            f.alpha,
        );

        // The whole of the window's motion is one mapping: the rectangle it is
        // in (`live`) onto the rectangle it is drawn in (`f.rect`).
        let d = f.rect;
        let (sx, sy) = (d.w as f64 / live.w as f64, d.h as f64 / live.h as f64);
        let origin = Point::<i32, Logical>::from((loc.x, loc.y)).to_physical(1);
        let shift = Point::from(((d.x - live.x).round() as i32, (d.y - live.y).round() as i32));
        // The window's rectangle in the coordinates `draw` will be handed, which
        // means after the warp: the corner shader masks against this, so a
        // rectangle measured before the stretch would put the corners in the
        // wrong place for as long as anything is moving.
        let win = Rectangle::<i32, smithay::utils::Physical>::new(
            Point::from((d.x.round() as i32, d.y.round() as i32)),
            Size::from((d.w.round() as i32, d.h.round() as i32)),
        );
        // The corners shrink with the window, the way the shadow's cut-out
        // does, so a window flying into a small tile is a small window and not
        // a large one with bites out of it.
        let radius = crate::rounded::RADIUS * ((sx * sy).sqrt() as f32).clamp(0.35, 1.25);
        for e in els {
            let warped = crate::warp::Warp::new(e, origin, sx, sy, shift);
            match cache.rounded.as_ref() {
                Some(program) => elements.push(StarxElement::Round(crate::rounded::Rounded::new(
                    warped,
                    program.clone(),
                    radius,
                    win,
                ))),
                None => elements.push(StarxElement::Surface(warped)),
            }
        }

        // Two shadows, one for each focus state, so a crossfade between the two
        // has both drawn, the incoming one over the other.
        let ids = window
            .user_data()
            .get_or_insert(ShadowId::new);
        // A window held in the hand casts a stronger shadow: it is higher.
        let held = 1.0 + 0.45 * f.lift;

        // How much of the picture is the overview's, and how much is the
        // desktop's: during the flight both shadows are drawn and traded.
        let (desk_w, tile_w) = match tile {
            Some(_) => (1.0 - over_p, over_p),
            None => (1.0, 0.0),
        };

        if desk_w > 0.004 {
            for want_focus in [false, true] {
                let weight = if want_focus { f.focus } else { 1.0 - f.focus };
                if weight <= 0.004 {
                    continue;
                }
                shades.push(Shade {
                    ids: ids.set[want_focus as usize].clone(),
                    focused: want_focus,
                    natural: (geo.w, geo.h),
                    rect: d,
                    alpha: (weight * f.alpha * desk_w * held).min(1.0),
                });
            }
        }

        // In the overview the focus ring on a preview *is* the selection, and
        // it is drawn at the preview's own size so it stays a crisp line
        // instead of thinning with the window. Reusing the ring rather than
        // drawing a highlight of its own also means the selected preview is
        // marked the same way the focused window is, which is what it is about
        // to become.
        if let Some((_, t, selected)) = tile {
            let (tw, th) = (t.rect().w.round() as i32, t.rect().h.round() as i32);
            if tile_w > 0.004 && tw > 0 && th > 0 {
                keep.insert((tw, th));
                // The focused ids for the selected one and the unfocused ids
                // for the rest, so moving the selection changes which element
                // each preview is and the damage tracker repaints both the one
                // that lost the ring and the one that gained it.
                shades.push(Shade {
                    ids: ids.set[selected as usize].clone(),
                    focused: selected,
                    natural: (tw, th),
                    rect: d,
                    alpha: (f.alpha * tile_w).min(1.0),
                });
            }
        }
    }

    // --- windows on their way out ------------------------------------------
    // Above the shadows and below the living windows: a closing window should
    // pass behind anything still open, not in front of it.
    for ghost in &state.closing {
        let f = ghost.motion.frame(now);
        if f.alpha <= 0.0 || !f.rect.has_area() || ghost.size.w <= 0 || ghost.size.h <= 0 {
            continue;
        }
        // The picture is the whole buffer, margin and all, so it is stretched
        // by the same factors as the window and placed so that the visible part
        // lands on the rectangle.
        let (sx, sy) = (f.rect.w / ghost.size.w as f32, f.rect.h / ghost.size.h as f32);
        let tex = ghost.texture.size();
        let at = (
            (f.rect.x - ghost.margin.x as f32 * sx) as f64,
            (f.rect.y - ghost.margin.y as f32 * sy) as f64,
        );
        let dst = Size::from((
            (tex.w as f32 * sx).round().max(1.0) as i32,
            (tex.h as f32 * sy).round().max(1.0) as i32,
        ));
        let e = TextureRenderElement::from_static_texture(
            ghost.id.clone(),
            renderer.context_id(),
            at,
            ghost.texture.clone(),
            1,
            Transform::Normal,
            Some(f.alpha),
            None,
            Some(dst),
            None,
            Kind::Unspecified,
        );
        keep.insert((ghost.size.w, ghost.size.h));
        match (ghost.is_panel(), cache.rounded.as_ref()) {
            (false, Some(program)) => {
                let win = Rectangle::<i32, smithay::utils::Physical>::new(
                    Point::from((f.rect.x.round() as i32, f.rect.y.round() as i32)),
                    Size::from((f.rect.w.round() as i32, f.rect.h.round() as i32)),
                );
                let radius = crate::rounded::RADIUS * (sx * sy).sqrt().clamp(0.35, 1.25);
                elements.push(StarxElement::GhostRound(crate::rounded::Rounded::new(
                    e,
                    program.clone(),
                    radius,
                    win,
                )));
            }
            _ => elements.push(StarxElement::Texture(e)),
        }

        // A closing window keeps its shadow for as long as it is there. It used
        // to drop it on the first frame and the window left a shadowless
        // ghost behind it, which reads as the window going flat before it goes.
        if !ghost.is_panel() {
            shades.push(Shade {
                ids: ghost.shadow_ids.clone(),
                focused: true,
                natural: (ghost.size.w, ghost.size.h),
                rect: f.rect,
                alpha: f.alpha * 0.9,
            });
        }
    }

    // Small windows still have a shadow texture of their own, per size, and
    // dragging a resize corner makes one for every size on the way. Kept
    // forever that is a texture per pixel of drag; dropping the ones no window
    // is using any more costs a hash lookup per frame.
    cache.shadows.retain(|(w, h, _), _| keep.contains(&(*w, *h)));

    // --- shadows: under every window ---------------------------------------
    for s in &shades {
        emit_shadow(&mut elements, renderer, cache, s);
    }

    layer_elements(&mut elements, renderer, WlrLayer::Bottom);
    layer_elements(&mut elements, renderer, WlrLayer::Background);
    drop(map);

    // --- the overview's dim sheet: over the wallpaper, under the previews ---
    //
    // Without it the previews float on a bright wallpaper and the overview
    // does not read as a mode you are in -- it reads as the windows having
    // moved. Dimming the ground is what says the desktop has stepped back. It
    // comes up and goes with the same progress the windows fly on.
    //
    // Drawn here rather than by fading the wallpaper texture, because the
    // wallpaper is cached by size and style: fading it would mean a second
    // texture for every style and re-uploading the whole screen on the way in
    // and out of the overview.
    if overview.is_some() && over_p > 0.002 {
        if let Some(tex) = black(renderer, cache) {
            elements.push(StarxElement::Texture(TextureRenderElement::from_static_texture(
                cache.dim_id.clone(),
                renderer.context_id(),
                (0.0, 0.0),
                tex,
                1,
                Transform::Normal,
                Some(OVERVIEW_DIM * over_p),
                None,
                Some((output_size.w, output_size.h).into()),
                None,
                Kind::Unspecified,
            )));
        }
    }

    // --- wallpaper: bottom ---------------------------------------
    let need_wp = cache
        .wallpaper
        .as_ref()
        .map(|(_, w, h, style)| {
            *w != output_size.w || *h != output_size.h || *style != state.wallpaper
        })
        .unwrap_or(true);
    if need_wp {
        let buf = wallpaper::generate(output_size.w, output_size.h, state.wallpaper);
        match renderer.import_memory(
            &buf,
            Fourcc::Argb8888,
            (output_size.w, output_size.h).into(),
            false,
        ) {
            Ok(t) => {
                // The old one goes underneath while the new one comes up over
                // it -- but only when the *style* changed. A resolution change
                // has a different-sized picture to fade from, and the old one
                // would be drawn at the wrong size.
                let changing = state
                    .wallpaper_at
                    .is_some_and(|at| progress(at, now, feel::WALLPAPER) < 1.0);
                if let (true, Some((old, w, h, _))) = (changing, cache.wallpaper.as_ref()) {
                    if *w == output_size.w && *h == output_size.h {
                        cache.wallpaper_prev = Some((old.clone(), cache.wallpaper_id.clone()));
                    }
                }
                // A new id along with the new texture. The id is deliberately
                // stable across frames so the damage tracker does not treat the
                // wallpaper as new work every time -- but that is exactly why
                // swapping the texture under it would change nothing on screen:
                // same id, same geometry, no damage, no redraw. Changing the
                // wallpaper has to look like a new element once, and then go
                // back to being the same one.
                //
                // Only on success. A failed upload leaves the old texture
                // drawn, and giving that a new id every frame would be a full
                // redraw of the whole output for as long as the failure lasts.
                cache.wallpaper_id = Id::new();
                cache.wallpaper = Some((t, output_size.w, output_size.h, state.wallpaper))
            }
            Err(e) => eprintln!("[starx] wallpaper upload failed: {e:?}"),
        }
    }
    // The fade over, the old picture can go.
    let fade = state
        .wallpaper_at
        .map(|at| progress(at, now, feel::WALLPAPER))
        .unwrap_or(1.0);
    if fade >= 1.0 {
        cache.wallpaper_prev = None;
    }
    if let Some((tex, ww, wh, _)) = cache.wallpaper.clone() {
        let fading_in = cache.wallpaper_prev.is_some() && fade < 1.0;
        elements.push(StarxElement::Texture(TextureRenderElement::from_static_texture(
            cache.wallpaper_id.clone(),
            renderer.context_id(),
            (0.0, 0.0),
            tex,
            1,
            Transform::Normal,
            Some(if fading_in { feel::ARRIVE.at(fade) } else { 1.0 }),
            None,
            Some((ww, wh).into()),
            // The wallpaper is generated fully opaque, but its texture has an
            // alpha channel, so the renderer cannot know that. Saying so lets
            // it skip clearing under it and draw it without blending -- and it
            // is the biggest rectangle in every frame. Not while it is fading
            // in: then it is, quite properly, see-through.
            if fading_in { None } else { Some(vec![Rectangle::from_size((ww, wh).into())]) },
            Kind::Unspecified,
        )));
        if let (true, Some((old, id))) = (fading_in, cache.wallpaper_prev.clone()) {
            elements.push(StarxElement::Texture(TextureRenderElement::from_static_texture(
                id,
                renderer.context_id(),
                (0.0, 0.0),
                old,
                1,
                Transform::Normal,
                Some(1.0),
                None,
                Some((ww, wh).into()),
                Some(vec![Rectangle::from_size((ww, wh).into())]),
                Kind::Unspecified,
            )));
        }
    }

    elements
}

// Run the first thing in the list that actually works, and say so if none do.
///
/// Statuses, not spawns. `spawn().is_ok()` only says a process *started*, and
/// `systemctl poweroff` run by the desktop user starts perfectly well and then
/// fails with "Interactive authentication required": there is no logind session
/// on this image -- `loginctl list-sessions` is empty even with PAMName=login --
/// and polkitd is not running, so nothing will authorise it. The old ladder
/// stopped at that first rung because the spawn succeeded, the machine stayed
/// up, and not one line was written down. The shutdown button did nothing, in
/// silence, which is the worst way for anything to fail.
///
/// So: wait for each one, take the first that exits cleanly, and leave a
/// journal line for every rung that did not.
/// Ask glibc to give freed memory back to the kernel.
///
/// Composing is bursty: a wallpaper is four megabytes at this resolution, a
/// shadow is generated per window size, and a window on its way out holds a
/// copy of its last frame. Every one of those is freed properly and none of it
/// leaves the process -- glibc keeps freed chunks in its arena to satisfy the
/// next request, which is exactly right for a program that will make one, and
/// exactly wrong for a desktop that has gone quiet.
///
/// Declared rather than depended on. This crate reaches libc through hand-
/// written externs already (see [`auth`]), and one symbol is not a reason to
/// take a crate. `malloc_trim` is glibc's; on any other libc this is a call
/// that never happens.
///
/// Rate-limited here rather than at each call site: the caller is a frame
/// loop, and a free-list walk per frame would be paying every 16ms for
/// something worth doing every few seconds.
pub(crate) fn trim_heap() {
    #[cfg(target_env = "gnu")]
    {
        extern "C" {
            fn malloc_trim(pad: std::os::raw::c_ulong) -> std::os::raw::c_int;
        }
        use std::time::{Duration, Instant};
        static LAST: Mutex<Option<Instant>> = Mutex::new(None);
        let mut last = match LAST.lock() {
            Ok(l) => l,
            Err(e) => e.into_inner(),
        };
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
            return;
        }
        *last = Some(Instant::now());
        drop(last);
        unsafe { malloc_trim(0) };
    }
}

/// Not asked yet. Treated as `LOCKABLE_YES` -- see the field.
const LOCKABLE_UNKNOWN: u8 = 0;
/// The account has a password, so the screen can be locked.
const LOCKABLE_YES: u8 = 1;
/// It has none, and a lock screen would be one nobody could open.
const LOCKABLE_NO: u8 = 2;
/// It has none, and the screen locks anyway: the open lock screen, which is
/// opened by Enter or a click and asks for no password. See
/// `auth::LockPolicy::Open` for what it is for and what it is not.
const LOCKABLE_OPEN: u8 = 3;

/// Something that changes when a password does.
///
/// Not the contents: this process runs as `starx` and cannot read them. Size
/// and modification time are enough to know the file is no longer the one the
/// last answer came from, and `stat` on it needs only search permission on
/// `/etc`, which everyone has. `None` when it cannot be reached at all, which
/// compares equal to itself and so simply means "no news".
fn shadow_stamp() -> Option<(std::time::SystemTime, u64)> {
    let md = std::fs::metadata("/etc/shadow").ok()?;
    Some((md.modified().ok()?, md.len()))
}

/// Keep track of whether this account has a password, without blocking
/// anything.
///
/// On its own thread because PAM takes a couple of seconds to say "yes it
/// does" -- that answer comes from a failed authentication, and pam_unix makes
/// failures slow on purpose. Two seconds is nothing here and would be a
/// two-second freeze on the thread that draws.
///
/// It keeps watching rather than answering once. `passwd` during a session is
/// an ordinary thing to do, and it is *the* thing somebody does after being
/// told the screen will not lock without one -- an answer cached until the
/// next reboot would make that advice wrong. Re-asking PAM is only worth its
/// two seconds when the file behind the answer has actually changed, so the
/// loop watches `/etc/shadow` and stays asleep until it moves.
fn probe_lockable(flag: Arc<AtomicU8>) {
    let _ = std::thread::Builder::new()
        .name("starx-lockable".into())
        .spawn(move || {
            let user = auth::current_user();
            let mut stamp = shadow_stamp();
            let mut announced = false;
            loop {
                let has = auth::has_password(&user);
                // What to do about an account with no password is a choice,
                // not a fact: the boot line and ~/.config/starx/lock say.
                // Read each time round, so it is as fresh as the password is.
                let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
                let policy = auth::lock_policy(has, &cmdline, auth::lock_setting().as_deref());
                flag.store(
                    match policy {
                        auth::LockPolicy::Password => LOCKABLE_YES,
                        auth::LockPolicy::Open => LOCKABLE_OPEN,
                        auth::LockPolicy::Never => LOCKABLE_NO,
                    },
                    Ordering::Relaxed,
                );
                // Once per spell of not having one, not once every time round.
                if !has && !announced {
                    match policy {
                        auth::LockPolicy::Open => eprintln!(
                            "[starx] {user} has no password: the screen locks, \
                             and opens with Enter or a click"
                        ),
                        _ => eprintln!(
                            "[starx] {user} has no password, so the screen will not \
                             lock; this is normal on the live image"
                        ),
                    }
                } else if has && announced {
                    eprintln!("[starx] {user} has a password now; the screen can lock");
                }
                announced = !has;

                while shadow_stamp() == stamp {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                }
                stamp = shadow_stamp();
            }
        });
}

/// Holds the "a password is being checked" flag, and clears it on the way out.
///
/// A plain store at the end of the worker is a store that a panic skips, and
/// the flag it would have cleared is the one gating every future attempt.
struct Busy(Arc<AtomicBool>);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Put the machine to sleep.
///
/// Its own function because sleeping now happens from two places: the action
/// itself when the screen is already locked, and the pump once a lock asked
/// for by the action has arrived.
fn suspend_now() {
    first_that_works(
        "suspend",
        &[
            ("systemctl", &["suspend"][..]),
            ("sudo", &["-n", "systemctl", "suspend"]),
        ],
    );
}

fn first_that_works(what: &str, ladder: &[(&str, &[&str])]) -> bool {
    for (cmd, args) in ladder {
        match std::process::Command::new(cmd).args(*args).status() {
            Ok(status) if status.success() => return true,
            Ok(status) => eprintln!("[starx] {what}: `{cmd}` exited {status}"),
            Err(e) => eprintln!("[starx] {what}: `{cmd}` would not run: {e}"),
        }
    }
    eprintln!("[starx] {what}: nothing on the list worked; the machine is still up");
    false
}

/// Whether anything on screen is still moving, and so needs another frame.
///
/// Damage tracking alone cannot answer this: an animation changes what the next
/// frame should contain before anything has told the compositor that the
/// current one is stale.
fn scene_animating(state: &Starx) -> bool {
    use starx_motion::{feel, progress};
    let now = std::time::Instant::now();
    // Windows leaving, and the overview flying home.
    if !state.closing.is_empty() || state.over_ghost.is_some() {
        return true;
    }
    if state.over.is_some() && !state.over_p.settled(now) {
        return true;
    }
    // The desktop coming up out of black, the lock screen coming up out of it,
    // and one wallpaper fading into another.
    let running = |at: Option<std::time::Instant>, secs: f32| {
        at.is_some_and(|at| progress(at, now, secs) < 1.0)
    };
    if running(state.reveal_at, feel::REVEAL)
        || (state.lock.is_some() && running(state.lock_at, feel::LOCK_IN))
        || running(state.wallpaper_at, feel::WALLPAPER)
    {
        return true;
    }
    // A shell panel still arriving.
    {
        let map = layer_map_for_output(&state.output);
        for layer in map.layers() {
            let Some(la) = layer.user_data().get::<anim::LayerAnim>() else { continue };
            let geo = map.layer_geometry(layer).unwrap_or_default();
            if la.busy(now, anim::Rectf::from_logical(geo.loc, geo.size)) {
                return true;
            }
        }
    }
    let focus_surface = state.seat.get_keyboard().and_then(|k| k.current_focus());
    state.space.elements().any(|window| {
        let Some(loc) = state.space.element_location(window) else { return false };
        let Some(anim) = window.user_data().get::<anim::WinAnim>() else {
            // Not drawn yet: it is about to be, if it has anything to show.
            return window.geometry().size.w > 0 && window.geometry().size.h > 0;
        };
        let focused = window
            .wl_surface()
            .zip(focus_surface.as_ref())
            .map(|(s, f)| *s == *f)
            .unwrap_or(false);
        // Read-only: asking whether something is moving must not itself start
        // it, which is exactly what `frame` does the first time it sees a window.
        let live = anim::Rectf::from_logical(loc, window.geometry().size);
        anim.busy(now, live, focused)
    })
}

/// Everything a Wayland server needs before it has a screen to draw on.
///
/// Pulled out of main because both backends need exactly this and differ only
/// afterwards, in where the pixels go.
struct Session {
    display: Display<Starx>,
    state: Starx,
    listener: ListeningSocket,
    output: Output,
}

fn new_session() -> Result<Session, Box<dyn std::error::Error>> {
    let display: Display<Starx> = Display::new()?;
    let dh = display.handle();

    // The output exists before the state because layer-shell handlers need it.
    let output = Output::new(
        "starx-0".to_string(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "Starx".into(),
            model: "Virtual".into(),
        },
    );

    let listener = ListeningSocket::bind_auto(SOCKET_BASE, 1..32)?;
    let socket = listener
        .socket_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| SOCKET_BASE.to_string());

    let mut seat_state = SeatState::new();
    let seat = seat_state.new_wl_seat(&dh, "starx");

    // Started now rather than at the first lock request: finding out costs a
    // couple of seconds of PAM, and the first request is minutes away.
    let lockable = Arc::new(AtomicU8::new(LOCKABLE_UNKNOWN));
    probe_lockable(lockable.clone());

    let state = Starx {
        compositor_state: CompositorState::new::<Starx>(&dh),
        xdg_shell_state: XdgShellState::new::<Starx>(&dh),
        shm_state: ShmState::new::<Starx>(&dh, vec![]),
        seat_state,
        data_device_state: DataDeviceState::new::<Starx>(&dh),
        primary_selection_state: PrimarySelectionState::new::<Starx>(&dh),
        _output_manager_state: OutputManagerState::new_with_xdg_output::<Starx>(&dh),
        layer_shell_state: WlrLayerShellState::new::<Starx>(&dh),
        foreign_toplevel_list: ForeignToplevelListState::new::<Starx>(&dh),
        seat,
        socket: socket.clone(),
        bar: None,
        bar_restarts: 0,
        children: Vec::new(),
        reaped_at: std::time::Instant::now(),
        ctl: {
            let path = ctl_path(&socket);
            let _ = std::fs::remove_file(&path);
            eprintln!("[starx] control socket {}", path.display());
            match UnixDatagram::bind(&path) {
                Ok(d) => {
                    // Non-blocking: the render loop polls it, and must never
                    // stall waiting for a shell that may not be running.
                    let _ = d.set_nonblocking(true);
                    Some(d)
                }
                Err(e) => {
                    eprintln!("[starx] control socket unavailable: {e}");
                    None
                }
            }
        },
        replies: UnixDatagram::unbound().ok().inspect(|d| {
            let _ = d.set_nonblocking(true);
        }),
        resync_at: None,
        shell_addr: None,
        reported_focus: String::new(),
        space: Space::default(),
        switcher: None,
        over: None,
        popups: PopupManager::default(),
        cursor_status: CursorImageStatus::default_named(),
        // The first frame has to happen without anything having changed.
        dirty: true,
        layer_focus_return: None,
        minimized: Vec::new(),
        wallpaper: wallpaper::Style::default(),
        parked: vec![Vec::new(); workspaces()],
        current: 0,
        shot_request: None,
        display_handle: dh.clone(),
        clip_text: None,
        clip_mimes: Vec::new(),
        output: output.clone(),
        pointer_loc: (0.0, 0.0).into(),
        drag: None,
        pending: Vec::new(),
        blank_request: None,
        mode_request: None,
        modes: Vec::new(),
        lock: None,
        // The filter decides which clients are allowed to lock the screen.
        // Everything with a socket here was spawned by this compositor, so
        // there is no untrusted client to keep out; the day Starx runs
        // something it did not start, this is where that is expressed.
        lock_state: SessionLockManagerState::new::<Starx, _>(&dh, |_client| true),
        lockable,
        suspend_at: None,
        unlock_busy: Arc::new(AtomicBool::new(false)),
        lock_failures: Arc::new(AtomicU32::new(0)),
        spawned: 0,
        quit: false,
        closing: Vec::new(),
        over_p: starx_motion::Chase::at_rest(
            std::time::Instant::now(),
            0.0,
            OVERVIEW_SPRING,
            starx_motion::feel::EPS_UNIT,
        ),
        over_ghost: None,
        chips: HashMap::new(),
        // The first thing on screen is the desktop coming up out of black.
        reveal_at: Some(std::time::Instant::now()),
        lock_at: None,
        wallpaper_at: None,
        context_id: None,
        nested: true,
    };

    Ok(Session { display, state, listener, output })
}

/// Hand the keyboard to a window that is already where it belongs in the
/// stack. Split out because both directions of Alt+Tab finish this way, and
/// because the surface has to be pulled out before `state` is borrowed again.
fn give_keyboard(state: &mut Starx, window: &Window) {
    let kb = state.seat.get_keyboard();
    let surface = window.wl_surface().map(|s| s.into_owned());
    if let (Some(kb), Some(sf)) = (kb, surface) {
        kb.set_focus(state, Some(sf), SERIAL_COUNTER.next_serial());
    }
}

/// What a key means to the desktop itself, and whether it was taken.
///
/// A function rather than the closure it started as, because two things
/// press keys here: the keyboard, and the `key` verb on the control socket.
/// The socket's injected keys were handed a filter that forwarded
/// everything, so anything driving this desktop from outside could type
/// into a window and could not press a single shortcut the desktop owns --
/// not Super+Q, not Alt+Tab, not a volume key, not Print. A verb documented
/// as "press keycodes as a chord" that cannot reach half of what a keyboard
/// does is worse than one that is not offered at all: it answers ok.
///
/// `pressed` is passed in rather than read from the handle because the
/// handle does not carry it; the caller is the one that knows.
/// Super+L, the shortcut every desktop uses for this.
const SYM_L: u32 = 0x006c;

fn shortcut(
    state: &mut Starx,
    modifiers: &ModifiersState,
    handle: KeysymHandle<'_>,
    pressed: bool,
) -> bool {
    // Nothing the desktop binds works while the screen is locked.
    //
    // Every shortcut below reaches the session: opening a terminal, closing a
    // window, switching workspace, taking a screenshot. Each of those is a way
    // past a lock screen for anyone with a keyboard, so the whole table is off
    // rather than a chosen subset -- a new binding is then locked out by
    // default instead of being one somebody forgot to think about.
    //
    // `false`, not `true`: this says "not handled here", so the keystroke goes
    // on to the focused surface, which while locked is the lock screen. That
    // is how the password gets typed.
    if state.lock.is_some() {
        return false;
    }
    // Super+L locks, and it is checked before anything else so that no other
    // binding can shadow it.
    if pressed && modifiers.logo && handle.modified_sym().raw() == SYM_L {
        state.pending.push(Action::Lock);
        return true;
    }
    // The overview takes the keyboard for as long as it is up.
    //
    // Not by moving Wayland focus -- the previews *are* the client windows and
    // one of them still holds it -- but by answering here and saying the key
    // was handled. Which is why both halves are swallowed: a client handed a
    // release for a press it never saw has a key stuck down, and Escape is
    // exactly the key somebody would find that on.
    //
    // Modifiers pass through, for the same reason they do when an Alt+Tab
    // ends. A modifier a client believes is still held changes the meaning of
    // everything typed after the overview closes.
    if state.over.is_some() && !is_modifier_sym(handle.modified_sym().raw()) {
        if !pressed {
            return true;
        }
        match handle.modified_sym().raw() {
            SYM_ESCAPE => state.pending.push(Action::EndOverview(false)),
            SYM_RETURN | SYM_SPACE => state.pending.push(Action::EndOverview(true)),
            SYM_LEFT => state.pending.push(Action::StepOverview(-1, 0)),
            SYM_RIGHT => state.pending.push(Action::StepOverview(1, 0)),
            SYM_UP => state.pending.push(Action::StepOverview(0, -1)),
            SYM_DOWN => state.pending.push(Action::StepOverview(0, 1)),
            // Tab runs along the list rather than across the grid, and wraps.
            // Arrows are for the picture; Tab is for going round everything
            // without having to know what shape the grid is.
            SYM_TAB => state.pending.push(Action::CycleOverview(true)),
            SYM_ISO_LEFT_TAB => state.pending.push(Action::CycleOverview(false)),
            SYM_W if modifiers.logo => state.pending.push(Action::EndOverview(false)),
            _ => {}
        }
        return true;
    }
    // Letting go of Alt ends an Alt+Tab: the switcher comes down and whatever
    // it landed on keeps the keyboard.
    //
    // Read off the modifier state rather than off the keysym, because Alt can
    // stop being held without the Alt key being the one released -- the other
    // Alt, or a keymap where something else contributes the modifier. Not
    // returning true: a modifier release is a thing clients track, and
    // swallowing it leaves an application believing Alt is still down.
    //
    // Also when the Tab that would open it has been seen and not yet acted on.
    // Actions run once a pass, after the input of that pass has been read, so a
    // chord that arrives whole -- Alt down, Tab, Alt up, as a script sends it or
    // as a stalled machine delivers a quick one -- reaches this line with the
    // switcher still `None`. Asking only `switcher.is_some()` let that release
    // go by, and the card the Tab then opened had nothing left to close it:
    // every such chord left Alt+Tab on the screen until something was clicked.
    // The end is queued behind the cycle, so the same pass opens it, lands on
    // the next window, and closes it again, which is what a quick tap should do.
    let tab_queued = state
        .pending
        .iter()
        .any(|a| matches!(a, Action::CycleWindows | Action::CycleWindowsBack));
    if !pressed && !modifiers.alt && (state.switcher.is_some() || tab_queued) {
        state.pending.push(Action::EndSwitch);
    }
    if pressed && modifiers.alt {
        // Both keysyms, because Shift+Tab is not Tab: xkb resolves it to
        // ISO_Left_Tab, and the direction is read off the modifier rather than
        // off which of the two arrived, so a layout that sends plain Tab with
        // shift held still goes backwards.
        let sym = handle.modified_sym().raw();
        if sym == SYM_TAB || sym == SYM_ISO_LEFT_TAB {
            state.pending.push(if modifiers.shift {
                Action::CycleWindowsBack
            } else {
                Action::CycleWindows
            });
            return true;
        }
        // Nothing is logged for an Alt chord this does not bind. There was a
        // line here while Shift+Alt+Tab was being chased, and it answered the
        // question it was for -- the chord arrives, `modifiers.shift` is set,
        // and the keysym matches, so the branch above fires and the fault was
        // elsewhere. It is gone because it printed for every unbound Alt
        // chord, which on a real desktop is Alt+F4 and Alt+any letter inside
        // an application: a journal full of notes about keys working normally.
    }
    // No modifier: these keys mean one thing and a
    // keyboard that has them expects them to work bare.
    if pressed {
        match handle.modified_sym().raw() {
            SYM_VOL_UP => {
                state.pending.push(Action::Volume(VolumeStep::Up));
                return true;
            }
            SYM_VOL_DOWN => {
                state.pending.push(Action::Volume(VolumeStep::Down));
                return true;
            }
            SYM_VOL_MUTE => {
                state.pending.push(Action::Volume(VolumeStep::Mute));
                return true;
            }
            // The tool the image already ships, rather than a
            // second path-and-timestamp scheme living here.
            SYM_PRINT => {
                state.pending.push(Action::Screenshot);
                return true;
            }
            _ => {}
        }
    }
    // Super held with Ctrl or Shift: the workspace keys.
    // Tested before the plain Super block below, or
    // Ctrl+Super+1 would run the first launcher on its way
    // past -- the digit matches there too.
    if pressed && modifiers.logo && (modifiers.ctrl || modifiers.shift) {
        let sym = handle.modified_sym().raw();
        let step = match sym {
            SYM_RIGHT => Some(1i32),
            SYM_LEFT => Some(-1i32),
            _ => None,
        };
        // Ctrl goes there, Shift sends the window there. Both
        // held means go, because that is the one you can undo.
        if let Some(step) = step {
            let here = state.current as i32;
            let n = (here + step).rem_euclid(workspaces() as i32) as usize;
            state.pending.push(if modifiers.ctrl {
                Action::Workspace(n)
            } else {
                Action::SendTo(n)
            });
            return true;
        }
        if modifiers.ctrl {
            if (SYM_1..SYM_1 + workspaces() as u32).contains(&sym) {
                state.pending
                    .push(Action::Workspace((sym - SYM_1) as usize));
                return true;
            }
        }
    }
    if pressed && modifiers.logo {
        match handle.modified_sym().raw() {
            SYM_RETURN => {
                state.pending.push(Action::Spawn);
                return true;
            }
            SYM_Q => {
                state.pending.push(Action::CloseFocused);
                return true;
            }
            // Shift+Super+Q leaves Starx entirely, as opposed to Super+Q,
            // which closes a window.
            SYM_Q_UPPER => {
                state.pending.push(Action::Quit);
                return true;
            }
            SYM_A => {
                state.pending.push(Action::OpenAssistant);
                return true;
            }
            SYM_N => {
                state.pending.push(Action::OpenCentre);
                return true;
            }
            SYM_D => {
                state.pending.push(Action::OpenIsland);
                return true;
            }
            SYM_W => {
                state.pending.push(Action::ToggleOverview);
                return true;
            }
            SYM_I => {
                state.pending.push(Action::OpenSettings);
                return true;
            }
            SYM_F => {
                state.pending.push(Action::ToggleMaximize);
                return true;
            }
            SYM_LEFT => {
                state.pending.push(Action::Snap(Snap::Left));
                return true;
            }
            SYM_RIGHT => {
                state.pending.push(Action::Snap(Snap::Right));
                return true;
            }
            SYM_UP => {
                state.pending.push(Action::Snap(Snap::Fill));
                return true;
            }
            SYM_DOWN => {
                state.pending.push(Action::Snap(Snap::Restore));
                return true;
            }
            sym @ SYM_1..=0x0035 => {
                state.pending
                    .push(Action::LaunchNth((sym - SYM_1) as usize));
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Route one input event into the compositor.
///
/// Generic over the backend because the two that matter disagree about very
/// little: winit delivers absolute pointer positions, libinput delivers
/// relative ones, and everything downstream of that is identical. Writing it
/// twice would mean every shortcut and every focus rule drifting apart.
fn handle_input<B: InputBackend>(
    state: &mut Starx,
    keyboard: &KeyboardHandle<Starx>,
    pointer: &PointerHandle<Starx>,
    output_size: Size<i32, Logical>,
    event: InputEvent<B>,
) {
    // Every input event, without working out which ones matter. The pointer is
    // drawn by the compositor, so a bare motion changes the picture with no
    // client involved -- and being wrong here costs a frozen screen, which is
    // far worse than one redundant frame.
    state.dirty = true;
    match event {
        InputEvent::Keyboard { event } => {
            let serial = SERIAL_COUNTER.next_serial();
            let time = event.time_msec();
            let pressed = event.state() == KeyState::Pressed;

            keyboard.input::<(), _>(
                state,
                event.key_code(),
                event.state(),
                serial,
                time,
                |state, modifiers, handle| {
                    if shortcut(state, modifiers, handle, pressed) {
                        FilterResult::Intercept(())
                    } else {
                        FilterResult::Forward
                    }
                },
            );
        }

        InputEvent::PointerMotionAbsolute { event } => {
            // window_size() is physical; position_transformed wants logical.
            let loc = event.position_transformed(output_size);
            state.pointer_loc = loc;

            // Dragging takes priority — the window follows, the client sees
            // nothing until the button is released.
            match state.drag.clone() {
                Some(Drag::Move(..)) => {
                    state.drag_move_to(loc);
                    return;
                }
                Some(Drag::Resize(window, (w0, h0), origin)) => {
                    // The client owns its own size: we ask, it configures,
                    // and the new dimensions arrive on its next commit.
                    let w = (w0 as f64 + (loc.x - origin.x)).max(120.0) as i32;
                    let h = (h0 as f64 + (loc.y - origin.y)).max(80.0) as i32;
                    if let Some(toplevel) = window.toplevel() {
                        toplevel.with_pending_state(|s| s.size = Some((w, h).into()));
                        toplevel.send_pending_configure();
                    }
                    return;
                }
                None => {}
            }

            // While the overview is up the pointer picks a preview and does
            // not enter anything.
            //
            // A preview is a window scaled down and moved, so the surface at
            // the cursor's *real* coordinates is a different window from the
            // one being pointed at -- sending the pointer there would enter a
            // window nobody can see, hover a text field in it, and change the
            // cursor shape to an I-beam over a picture. `None` makes the
            // pointer leave whatever it was on, and leave everything alone.
            if state.over.is_some() {
                state.hover_overview(loc);
                pointer.motion(
                    state,
                    None,
                    &MotionEvent {
                        location: loc,
                        serial: SERIAL_COUNTER.next_serial(),
                        time: event.time_msec(),
                    },
                );
                pointer.frame(state);
                return;
            }

            let under = state.surface_under(loc);

            pointer.motion(
                state,
                under.clone(),
                &MotionEvent {
                    location: loc,
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time_msec(),
                },
            );
            // A popup grab that has just ended swallows the motion that ended
            // it and re-sends the OLD position to whatever the pointer enters
            // (Smithay's PopupPointerGrab), so the client believes the pointer
            // is where it was and stays wrong until the pointer moves again.
            // A hand keeps moving and never notices; a single jump followed by
            // a click -- how a bot, or the control pipe, drives the screen --
            // lands on the wrong widget. Seen 2026-10-06: Cancel in a dialog
            // opened from a context menu would not take a click. Say it again.
            if pointer.current_location() != loc {
                pointer.motion(
                    state,
                    under,
                    &MotionEvent {
                        location: loc,
                        serial: SERIAL_COUNTER.next_serial(),
                        time: event.time_msec(),
                    },
                );
            }
            pointer.frame(state);
        }

        // Scrolling. Without this arm no client ever receives wl_pointer.axis,
        // so nothing on the desktop scrolls at all -- not a page, not a list,
        // not a terminal.
        InputEvent::PointerAxis { event } => {
            let mut frame = AxisFrame::new(event.time_msec()).source(event.source());
            for axis in [Axis::Horizontal, Axis::Vertical] {
                // A wheel reports in clicks (v120); a touchpad reports a
                // distance. Either can be missing, and a wheel-only device
                // needs its clicks turned into a distance for clients that do
                // not understand v120.
                let clicks = event.amount_v120(axis);
                let amount = event
                    .amount(axis)
                    .unwrap_or_else(|| clicks.unwrap_or(0.0) * 3.0 / 120.0);
                if amount != 0.0 {
                    frame = frame
                        .relative_direction(axis, event.relative_direction(axis))
                        .value(axis, amount);
                    if let Some(c) = clicks {
                        frame = frame.v120(axis, c as i32);
                    }
                } else if event.source() == AxisSource::Finger {
                    // Fingers lifting off is the end of a scroll, and clients
                    // want to be told so they can stop any kinetic motion.
                    frame = frame.stop(axis);
                }
            }
            pointer.axis(state, frame);
            pointer.frame(state);
        }

        InputEvent::PointerButton { event } => {
            let serial = SERIAL_COUNTER.next_serial();
            let button_state = event.state();
            let loc = state.pointer_loc;

            if button_state == smithay::backend::input::ButtonState::Pressed {
                let modifiers_logo = keyboard.modifier_state().logo;

                // Clicking anything ends an Alt+Tab, the way it does on every
                // desktop that has one -- and, more to the point, the way out
                // of one that got stuck. The gesture ends on the Alt key
                // coming up, and a key-up can be missed: a VT switch away and
                // back eats it, and so does a script that presses Alt over the
                // control socket and never lets go. A switcher nothing can
                // close is a card that stays on the screen for the session.
                if state.switcher.is_some() {
                    state.pending.push(Action::EndSwitch);
                }

                // Shell surfaces sit above the windows: a click they claim
                // must not focus or drag a window underneath. The pointer focus
                // set by motion already routes the button, but the press still
                // has to reach the client -- returning here sent the shell a
                // release with no press before it.
                // A click in the overview picks the preview it landed in.
                //
                // The pointer already has no surface focus -- motion sends it
                // `None` while the overview is up -- so the `pointer.button`
                // at the end of this arm goes nowhere on its own. All this has
                // to do is not focus, raise or start dragging the window that
                // happens to lie under the cursor's real coordinates, which is
                // rarely the one being pointed at.
                if state.over.is_some() {
                    match state.over_hit(loc) {
                        Some(i) => {
                            if let Some(o) = state.over.as_mut() {
                                o.sel = i;
                            }
                            state.pending.push(Action::EndOverview(true));
                        }
                        // The space around the grid closes it and changes
                        // nothing, which is what clicking the background means
                        // everywhere else.
                        None => state.pending.push(Action::EndOverview(false)),
                    }
                } else if let Some(layer) = state.layer_under(loc) {
                    state.focus_layer(&layer, keyboard, serial);
                } else if let Some((window, wloc)) = state.window_under(loc) {
                    state.space.raise_element(&window, true);
                    if let Some(surface) = window.wl_surface() {
                        keyboard.set_focus(state, Some(surface.into_owned()), serial);
                    }
                    if modifiers_logo {
                        // Left drag moves, right drag resizes — the usual
                        // Linux WM convention.
                        let size = window.geometry().size;
                        state.drag = Some(match event.button_code() {
                            BTN_RIGHT => Drag::Resize(window, (size.w, size.h), loc),
                            // From the element location, not the render
                            // location: a client drawing its own decorations
                            // keeps invisible margin outside its geometry, and
                            // mixing the two made such a window jump by that
                            // margin the moment the drag began.
                            _ => Drag::Move(
                                window.clone(),
                                loc - state
                                    .space
                                    .element_location(&window)
                                    .unwrap_or(wloc)
                                    .to_f64(),
                                loc,
                            ),
                        });
                    }
                }
            } else {
                // Letting go against an edge snaps there.
                //
                // The same three arrangements Super+arrows produce, reached
                // with the hand that is already holding the window. Only a
                // move counts: a resize drag that happens to finish at the
                // side of the screen is a resize that finished at the side of
                // the screen.
                if let Some(Drag::Move(_, _, from)) = state.drag.clone() {
                    if let Some(dir) = snap_for(loc, from, output_size) {
                        // The press focused the window being dragged, so the
                        // action's `focused_window()` is this one.
                        state.pending.push(Action::Snap(dir));
                    }
                }
                state.drag = None;
            }

            pointer.button(
                state,
                &ButtonEvent {
                    button: event.button_code(),
                    state: button_state,
                    serial,
                    time: event.time_msec(),
                },
            );
            pointer.frame(state);
        }

        // Relative motion — what a real mouse on libinput actually sends. The
        // pointer position is ours to keep, and it has to stay on the screen:
        // there is no window manager underneath to clamp it.
        InputEvent::PointerMotion { event } => {
            let loc = state.pointer_loc + event.delta();
            let loc = (
                loc.x.clamp(0.0, (output_size.w - 1).max(0) as f64),
                loc.y.clamp(0.0, (output_size.h - 1).max(0) as f64),
            )
                .into();
            state.pointer_loc = loc;

            match state.drag.clone() {
                Some(Drag::Move(..)) => {
                    state.drag_move_to(loc);
                    return;
                }
                Some(Drag::Resize(window, (w0, h0), origin)) => {
                    let w = (w0 as f64 + (loc.x - origin.x)).max(120.0) as i32;
                    let h = (h0 as f64 + (loc.y - origin.y)).max(80.0) as i32;
                    if let Some(toplevel) = window.toplevel() {
                        toplevel.with_pending_state(|s| s.size = Some((w, h).into()));
                        toplevel.send_pending_configure();
                    }
                    return;
                }
                None => {}
            }

            // While the overview is up the pointer picks a preview and does
            // not enter anything.
            //
            // A preview is a window scaled down and moved, so the surface at
            // the cursor's *real* coordinates is a different window from the
            // one being pointed at -- sending the pointer there would enter a
            // window nobody can see, hover a text field in it, and change the
            // cursor shape to an I-beam over a picture. `None` makes the
            // pointer leave whatever it was on, and leave everything alone.
            if state.over.is_some() {
                state.hover_overview(loc);
                pointer.motion(
                    state,
                    None,
                    &MotionEvent {
                        location: loc,
                        serial: SERIAL_COUNTER.next_serial(),
                        time: event.time_msec(),
                    },
                );
                pointer.frame(state);
                return;
            }

            let under = state.surface_under(loc);
            pointer.motion(
                state,
                under.clone(),
                &MotionEvent {
                    location: loc,
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time_msec(),
                },
            );
            // See the absolute-motion arm: an ended popup grab swallows this
            // motion and re-sends the old position.
            if pointer.current_location() != loc {
                pointer.motion(
                    state,
                    under,
                    &MotionEvent {
                        location: loc,
                        serial: SERIAL_COUNTER.next_serial(),
                        time: event.time_msec(),
                    },
                );
            }
            pointer.frame(state);
        }

        _ => {}
    }
}

/// Run the shortcuts queued during input handling.
///
/// Separate from handle_input because they need the whole state mutably, and
/// the keyboard filter closure already holds a borrow of it.
fn apply_actions(state: &mut Starx) {
    // Sleep that was waiting for the screen to be covered.
    //
    // The deadline is the awkward half. If the shell never puts a lock screen
    // up, the machine still has to sleep when the power button says so -- a
    // laptop that stays awake in a bag because a lock failed is a flat battery
    // and possibly a burnt one. So it sleeps anyway, and says plainly in the
    // journal that it went to sleep unlocked.
    if let Some(asked) = state.suspend_at {
        if state.lock.is_some() {
            state.suspend_at = None;
            suspend_now();
        } else if asked.elapsed() >= std::time::Duration::from_secs(3) {
            state.suspend_at = None;
            eprintln!("[starx] the screen would not lock; sleeping unlocked");
            suspend_now();
        }
    }
    for action in std::mem::take(&mut state.pending) {
        match action {
            Action::Spawn => state.spawn_terminal(),
            Action::CloseFocused => {
                if let Some(window) = state.focused_window() {
                    if let Some(toplevel) = window.toplevel() {
                        toplevel.send_close();
                    }
                }
            }
            Action::Workspace(n) => {
                state.show_workspace(n);
            }
            Action::SendTo(n) => {
                if let Some(window) = state.focused_window() {
                    state.park_window(&window, n);
                }
            }
            Action::Resize(window, size) => {
                if let Some(toplevel) = window.toplevel() {
                    let pending = toplevel.with_pending_state(|s| s.size);
                    if pending != Some(size) {
                        toplevel.with_pending_state(|s| s.size = Some(size));
                        morph(&window);
                        toplevel.send_pending_configure();
                    }
                }
            }
            Action::InjectDrag(x1, y1, x2, y2) => {
                // The same state a Super+drag builds, entered without
                // libinput: pick the window up at the first point, move the
                // pointer to the second, and let go through the same edge
                // check a real release runs.
                //
                // What this cannot prove is the wiring in front of it — that
                // the Super modifier and the left button are what start a
                // drag. That part is one branch in `InputEvent::PointerButton`
                // and it is the same branch for every drag; what a check
                // wanted was the arithmetic and the mapping, and this drives
                // exactly those.
                let from: Point<f64, Logical> = (x1, y1).into();
                let to: Point<f64, Logical> = (x2, y2).into();
                state.pointer_loc = from;
                if let Some((window, wloc)) = state.window_under(from) {
                    state.space.raise_element(&window, true);
                    if let (Some(kb), Some(surface)) =
                        (state.seat.get_keyboard(), window.wl_surface())
                    {
                        let serial = SERIAL_COUNTER.next_serial();
                        kb.set_focus(state, Some(surface.into_owned()), serial);
                    }
                    let origin = state
                        .space
                        .element_location(&window)
                        .unwrap_or(wloc)
                        .to_f64();
                    // The same grab offset a real drag keeps, and the same
                    // restore-on-the-way: a window that was snapped comes off
                    // its edge at its own size before it is carried anywhere.
                    let mut grab = from - origin;
                    if (to.x - from.x).abs().max((to.y - from.y).abs()) >= SNAP_MOVED {
                        let now = window.geometry().size;
                        if let Some(was) = state.unsnap(&window) {
                            grab = Starx::grab_after_unsnap(was, now, grab);
                        }
                    }
                    state.pointer_loc = to;
                    state
                        .space
                        .map_element(window.clone(), (to - grab).to_i32_round(), true);
                    let size = state.output.current_mode().map(|m| m.size).unwrap_or_default();
                    let logical: Size<i32, Logical> = (size.w, size.h).into();
                    if let Some(dir) = snap_for(to, from, logical) {
                        state.pending.push(Action::Snap(dir));
                    }
                }
            }
            Action::InjectClick(button) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u32)
                    .unwrap_or(0);
                // Through the same path a real button takes, so that whatever a
                // click is supposed to do -- raise a window, start a drag, open
                // the menu -- happens exactly as it would.
                for (i, pressed) in [(0u32, true), (1, false)] {
                    let state_ = if pressed {
                        smithay::backend::input::ButtonState::Pressed
                    } else {
                        smithay::backend::input::ButtonState::Released
                    };
                    if pressed {
                        if let Some(layer) = state.layer_under(state.pointer_loc) {
                            if let Some(kb) = state.seat.get_keyboard() {
                                let serial = SERIAL_COUNTER.next_serial();
                                state.focus_layer(&layer, &kb, serial);
                            }
                        } else if let Some((window, _)) = state.window_under(state.pointer_loc) {
                            state.space.raise_element(&window, true);
                            if let (Some(kb), Some(surface)) =
                                (state.seat.get_keyboard(), window.wl_surface())
                            {
                                let serial = SERIAL_COUNTER.next_serial();
                                kb.set_focus(state, Some(surface.into_owned()), serial);
                            }
                        }
                    }
                    if let Some(pointer) = state.seat.get_pointer() {
                        let serial = SERIAL_COUNTER.next_serial();
                        pointer.button(
                            state,
                            &ButtonEvent {
                                button,
                                state: state_,
                                serial,
                                time: now + i,
                            },
                        );
                        pointer.frame(state);
                    }
                }
            }
            Action::InjectPointer(x, y) => {
                state.pointer_loc = (x, y).into();
                if let Some(pointer) = state.seat.get_pointer() {
                    let under = state.surface_under(state.pointer_loc);
                    let loc = state.pointer_loc;
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u32)
                        .unwrap_or(0);
                    pointer.motion(
                        state,
                        under,
                        &MotionEvent {
                            location: loc,
                            serial: SERIAL_COUNTER.next_serial(),
                            time: now,
                        },
                    );
                    pointer.frame(state);
                }
            }
            Action::InjectAxis(h, v) => {
                if let Some(pointer) = state.seat.get_pointer() {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u32)
                        .unwrap_or(0);
                    let mut frame = AxisFrame::new(now).source(AxisSource::Wheel);
                    if h != 0.0 {
                        frame = frame.value(Axis::Horizontal, h).v120(
                            Axis::Horizontal,
                            (h / 15.0 * 120.0) as i32,
                        );
                    }
                    if v != 0.0 {
                        frame = frame
                            .value(Axis::Vertical, v)
                            .v120(Axis::Vertical, (v / 15.0 * 120.0) as i32);
                    }
                    pointer.axis(state, frame);
                    pointer.frame(state);
                }
            }
            Action::InjectKeyEdge(codes, down) => {
                // One half of a keystroke. Through the same shortcut filter a
                // whole one goes through, so a chord held down here fires
                // exactly what a chord held down on the keyboard does -- which
                // is the point: the switcher is not a thing a keystroke can
                // reach, only a thing a held key can.
                if let Some(kb) = state.seat.get_keyboard() {
                    let base = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u32)
                        .unwrap_or(0);
                    let st = if down { KeyState::Pressed } else { KeyState::Released };
                    for (i, code) in codes.iter().enumerate() {
                        let serial = SERIAL_COUNTER.next_serial();
                        kb.input::<(), _>(
                            state,
                            (*code).into(),
                            st,
                            serial,
                            base + i as u32,
                            |state, modifiers, handle| {
                                if shortcut(state, modifiers, handle, down) {
                                    FilterResult::Intercept(())
                                } else {
                                    FilterResult::Forward
                                }
                            },
                        );
                    }
                }
            }
            Action::InjectKeys(codes) => {
                if let Some(kb) = state.seat.get_keyboard() {
                    // A made-up but increasing timestamp. Clients only ever
                    // compare these, and there is no real event to copy one
                    // from here.
                    let base = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u32)
                        .unwrap_or(0);
                    for (i, code) in codes.iter().enumerate() {
                        let serial = SERIAL_COUNTER.next_serial();
                        kb.input::<(), _>(
                            state,
                            (*code).into(),
                            KeyState::Pressed,
                            serial,
                            base + i as u32,
                            // Through the same shortcut handling a real key
                            // goes through. Anything it takes is not passed on
                            // to the focused window, exactly as if it had been
                            // pressed on the keyboard.
                            |state, modifiers, handle| {
                                if shortcut(state, modifiers, handle, true) {
                                    FilterResult::Intercept(())
                                } else {
                                    FilterResult::Forward
                                }
                            },
                        );
                    }
                    for (i, code) in codes.iter().enumerate().rev() {
                        let serial = SERIAL_COUNTER.next_serial();
                        kb.input::<(), _>(
                            state,
                            (*code).into(),
                            KeyState::Released,
                            serial,
                            base + codes.len() as u32 + i as u32,
                            |state, modifiers, handle| {
                                if shortcut(state, modifiers, handle, false) {
                                    FilterResult::Intercept(())
                                } else {
                                    FilterResult::Forward
                                }
                            },
                        );
                    }
                }
            }
            Action::CycleWindows => state.step_switcher(true),
            Action::CycleWindowsBack => state.step_switcher(false),
            Action::ToggleOverview => state.toggle_overview(),
            Action::StepOverview(dx, dy) => state.step_overview(dx, dy),
            Action::CycleOverview(fwd) => state.cycle_overview(fwd),
            Action::EndOverview(activate) => state.close_overview(activate),
            Action::EndSwitch => {
                // The selection stands: whatever the last step raised and gave
                // the keyboard to keeps both. Nothing is re-raised here, so
                // letting go of Alt cannot move a window that a client raised
                // in the meantime.
                state.switcher = None;
                state.report_switcher();
            }
            Action::Quit => {
                if state.nested {
                    // A window inside someone else's compositor: closing it is
                    // all that ending the session can mean.
                    state.quit = true;
                } else {
                    // Real hardware. systemctl first, because that is what is
                    // running on the ISO -- then the same thing through sudo,
                    // which this image grants the desktop user, because
                    // unprivileged it is refused outright.
                    first_that_works(
                        "power off",
                        &[
                            ("systemctl", &["poweroff"][..]),
                            ("sudo", &["-n", "systemctl", "poweroff"]),
                            ("sudo", &["-n", "poweroff"]),
                            ("poweroff", &[]),
                        ],
                    );
                }
            }
            Action::Restart => {
                // Nested, this does nothing at all, and says so.
                //
                // Not "end the session instead", which is what Quit does when
                // it is a window: restarting a development machine because
                // somebody clicked a button in a desktop running inside it is
                // not a mistake worth being one keystroke away from.
                if state.nested {
                    println!("[starx] restart ignored: running inside another desktop");
                } else {
                    first_that_works(
                        "restart",
                        &[
                            ("systemctl", &["reboot"][..]),
                            ("sudo", &["-n", "systemctl", "reboot"]),
                            ("sudo", &["-n", "reboot"]),
                            ("reboot", &[]),
                        ],
                    );
                }
            }
            Action::Suspend => {
                // Unlike Quit and Restart this does not end anything: the
                // session stays up and the same compositor is still here on
                // the other side. Suspending takes the GPU away and gives it
                // back, which libseat reports as a session pause and resume --
                // the path a VT switch already uses, and the reason this works
                // at all rather than coming back to a black screen.
                //
                // Ignored when nested, for the reason Restart is: a desktop
                // running as a window inside somebody else's would be putting
                // the machine underneath it to sleep, which is not a thing to
                // be one click away from on a development box.
                if state.nested {
                    println!("[starx] suspend ignored: running inside another desktop");
                } else if state.lock.is_none() {
                    // Lock first. Waking a machine straight into the desktop
                    // is the state the lock screen exists to prevent, and a
                    // lid closed on a train is the case that matters.
                    //
                    // Asked for rather than done: the locked state belongs to
                    // the shell, so this notes the deadline and the loop below
                    // sleeps once the screen is covered.
                    state.suspend_at = Some(std::time::Instant::now());
                    state.pending.push(Action::Lock);
                } else {
                    suspend_now();
                }
            }
            Action::FocusLayer(layer) => {
                if let Some(kb) = state.seat.get_keyboard() {
                    let serial = SERIAL_COUNTER.next_serial();
                    state.focus_layer(&layer, &kb, serial);
                }
            }
            Action::Screenshot => state.spawn(SCREENSHOT, &[]),
            Action::Volume(step) => {
                if let (Some(ctl), Some(addr)) =
                    (state.ctl.as_ref(), state.shell_addr.as_ref())
                {
                    if let Some(path) = addr.as_pathname() {
                        let msg: &[u8] = match step {
                            VolumeStep::Up => b"volume up",
                            VolumeStep::Down => b"volume down",
                            VolumeStep::Mute => b"volume mute",
                        };
                        let _ = ctl.send_to(msg, path);
                    }
                }
            }
            Action::OpenAssistant => {
                if let (Some(ctl), Some(addr)) =
                    (state.ctl.as_ref(), state.shell_addr.as_ref())
                {
                    if let Some(path) = addr.as_pathname() {
                        let _ = ctl.send_to(b"assistant", path);
                    }
                }
            }
            Action::OpenCentre => {
                if let (Some(ctl), Some(addr)) =
                    (state.ctl.as_ref(), state.shell_addr.as_ref())
                {
                    if let Some(path) = addr.as_pathname() {
                        let _ = ctl.send_to(b"centre", path);
                    }
                }
            }
            Action::OpenIsland => {
                if let (Some(ctl), Some(addr)) =
                    (state.ctl.as_ref(), state.shell_addr.as_ref())
                {
                    if let Some(path) = addr.as_pathname() {
                        let _ = ctl.send_to(b"island", path);
                    }
                }
            }
            // Ask the shell to lock. The compositor deliberately has no way to
            // lock itself: the locked state belongs to a client holding the
            // protocol's lock object, and a second internal path into it would
            // be one more thing to keep in step with the first.
            Action::Lock => {
                // A screen locked against a password that does not exist is a
                // screen that stays locked until the machine is restarted.
                if state.lockable.load(Ordering::Relaxed) == LOCKABLE_NO {
                    eprintln!("[starx] not locking: this account has no password");
                    continue;
                }
                let sent = match (state.ctl.as_ref(), state.shell_addr.as_ref()) {
                    (Some(ctl), Some(addr)) => addr
                        .as_pathname()
                        .map(|path| ctl.send_to(b"lock", path).is_ok())
                        .unwrap_or(false),
                    _ => false,
                };
                // Said out loud, because the alternative is a key that does
                // nothing. The shell is what holds the lock; with no shell to
                // ask, there is no way to lock the screen at all, and somebody
                // pressing Super+L and walking away deserves to find that out
                // from the journal rather than from whoever sat down next.
                if !sent {
                    eprintln!("[starx] cannot lock: no shell to ask");
                }
            }
            Action::OpenSettings => {
                if let (Some(ctl), Some(addr)) =
                    (state.ctl.as_ref(), state.shell_addr.as_ref())
                {
                    if let Some(path) = addr.as_pathname() {
                        let _ = ctl.send_to(b"settings", path);
                    }
                }
            }
            Action::LaunchNth(i) => {
                if let (Some(ctl), Some(addr)) =
                    (state.ctl.as_ref(), state.shell_addr.as_ref())
                {
                    if let Some(path) = addr.as_pathname() {
                        let _ = ctl.send_to(format!("launch {i}").as_bytes(), path);
                    }
                }
            }
            Action::Snap(dir) => {
                if let Some(window) = state.focused_window() {
                    // The usable area excludes whatever the bar reserved, so
                    // a snapped window stops above it rather than under it.
                    let zone = layer_map_for_output(&state.output).non_exclusive_zone();
                    let half = zone.size.w / 2;
                    // Before the size is taken away. Restore reads this cell
                    // rather than writing it, so it is skipped there.
                    if !matches!(dir, Snap::Restore) {
                        state.remember_size(&window);
                    }
                    let back = window
                        .user_data()
                        .get::<Restore>()
                        .and_then(|r| r.1.get());

                    let (loc, size) = match dir {
                        Snap::Left => (zone.loc, Some((half, zone.size.h))),
                        Snap::Right => (
                            (zone.loc.x + half, zone.loc.y).into(),
                            Some((zone.size.w - half, zone.size.h)),
                        ),
                        Snap::Fill => (zone.loc, Some((zone.size.w, zone.size.h))),
                        // A quarter. The far half takes the odd pixel, the
                        // same way `Right` does, so two quarters side by side
                        // meet exactly and leave no seam of wallpaper.
                        Snap::Quarter(top, left) => {
                            let tall = zone.size.h / 2;
                            let x = if left { zone.loc.x } else { zone.loc.x + half };
                            let y = if top { zone.loc.y } else { zone.loc.y + tall };
                            let w = if left { half } else { zone.size.w - half };
                            let h = if top { tall } else { zone.size.h - tall };
                            ((x, y).into(), Some((w, h)))
                        }
                        // Restore hands sizing back to the client and leaves
                        // it where it is; only the size constraint lifts.
                        // Restore gives back the size the window chose for
                        // itself and leaves it where it is. Handing sizing to
                        // the client -- `None`, which is what this did -- only
                        // works for one that kept its old size; the ones that
                        // pick a fresh default came back some other size and
                        // there was no way to tell the two cases apart.
                        Snap::Restore => (
                            state.space.element_location(&window).unwrap_or(zone.loc),
                            back.map(|s| (s.w, s.h)),
                        ),
                    };

                    if let Some(toplevel) = window.toplevel() {
                        toplevel.with_pending_state(|st| {
                            st.size = size.map(|(w, h)| (w, h).into());
                            if matches!(dir, Snap::Fill) {
                                st.states.set(xdg_toplevel::State::Maximized);
                            } else {
                                st.states.unset(xdg_toplevel::State::Maximized);
                            }
                        });
                        morph(&window);
                        toplevel.send_pending_configure();
                    }
                    // The window is its own size again, so the cell that says
                    // "the compositor is holding this one" has to be emptied --
                    // otherwise the next drag would 'restore' it a second time.
                    if matches!(dir, Snap::Restore) {
                        if let Some(r) = window.user_data().get::<Restore>() {
                            r.1.set(None);
                        }
                    }
                    // Only a fill is "we sized this one", because that flag
                    // means "re-size it to the whole work area if the screen
                    // changes". A half is compositor-sized too, but re-sizing
                    // it to the whole work area would quietly un-half it.
                    Managed::set(&window, matches!(dir, Snap::Fill));
                    state.space.map_element(window, loc, true);
                }
            }
            Action::ToggleMaximize => {
                if let Some(window) = state.focused_window() {
                    let on = window
                        .toplevel()
                        .map(|t| {
                            t.with_pending_state(|s| {
                                s.states.contains(xdg_toplevel::State::Maximized)
                            })
                        })
                        .unwrap_or(false);
                    if on {
                        // Both halves come back, not just the size. Sending
                        // `None` and leaving the window in the corner -- which
                        // is what this did -- un-maximised the size and left
                        // the position maximised, so a window put up with
                        // Super+Up and taken down again never went home.
                        let cell = window.user_data().get::<Restore>();
                        let size = cell.and_then(|r| r.1.take());
                        let at = cell.and_then(|r| r.0.get());
                        if let Some(toplevel) = window.toplevel() {
                            toplevel.with_pending_state(|s| {
                                s.states.unset(xdg_toplevel::State::Maximized);
                                s.size = size;
                            });
                            morph(&window);
                            toplevel.send_pending_configure();
                        }
                        Managed::set(&window, false);
                        if let Some(at) = at {
                            state.space.map_element(window, at, true);
                        }
                    } else {
                        state.remember_place(&window);
                        state.remember_size(&window);
                        // The area the shell bar has not reserved.
                        let zone = layer_map_for_output(&state.output).non_exclusive_zone();
                        if let Some(toplevel) = window.toplevel() {
                            toplevel.with_pending_state(|s| {
                                s.states.set(xdg_toplevel::State::Maximized);
                                s.size = Some(zone.size);
                            });
                            morph(&window);
                            toplevel.send_pending_configure();
                        }
                        Managed::set(&window, true);
                        state.space.map_element(window, zone.loc, true);
                    }
                }
            }
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    // --screenshot <path> [frames]: run normally, then read the composited
    // framebuffer back and write it out. Without this the compositor cannot be
    // inspected at all except by a human looking at the screen.
    //
    // This one belongs to the winit loop below and does nothing under --drm,
    // which is fine because it exists for ui-test.sh and ui-test.sh runs
    // nested. The socket's `screenshot` verb is the one both backends answer.
    let shot: Option<(String, u32)> = args.iter().position(|a| a == "--screenshot").map(|i| {
        (
            args.get(i + 1).cloned().unwrap_or_else(|| "screen.png".into()),
            args.get(i + 2).and_then(|v| v.parse().ok()).unwrap_or(120),
        )
    });
    if let Some(i) = args.iter().position(|a| a == "--wallpaper-snapshot") {
        let path = args.get(i + 1).cloned().unwrap_or_else(|| "wallpaper.png".into());
        let w = args.get(i + 2).and_then(|v| v.parse().ok()).unwrap_or(1280);
        let h = args.get(i + 3).and_then(|v| v.parse().ok()).unwrap_or(800);
        // A fourth argument names the style. An unknown one is refused rather
        // than quietly drawn as the default: a review of "ember" that was
        // actually a picture of "capsules" is worse than no picture.
        let style = match args.get(i + 4) {
            None => wallpaper::Style::default(),
            Some(name) => match wallpaper::Style::parse(name) {
                Some(style) => style,
                None => {
                    let names: Vec<&str> =
                        wallpaper::STYLES.iter().map(|s| s.name()).collect();
                    eprintln!("[starx] no wallpaper {name}; there is {}", names.join(", "));
                    std::process::exit(2);
                }
            },
        };
        return wallpaper_snapshot(&path, w, h, style);
    }

    if let Ok(filter) = tracing_subscriber::EnvFilter::try_from_default_env() {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    // On the ISO there is no window to render into and no compositor to nest
    // under, so take the display directly.
    if args.iter().any(|a| a == "--drm") {
        return drm::run();
    }

    let Session { mut display, mut state, listener, output } = new_session()?;
    let dh = display.handle();

    let (mut backend, winit_evt) = winit::init::<GlesRenderer>()?;
    // Nested, the host draws a pointer over our window and we draw our own
    // inside it. Hiding the host one leaves exactly one pointer on screen, and
    // means what is tested here is the pointer the real machine gets.
    backend.window().set_cursor_visible(false);
    // Needed to pull a texture out of a surface that is about to be destroyed,
    // and only the renderer can supply it.
    state.context_id = Some(backend.renderer().context_id());

    let keyboard = state.seat.add_keyboard(Default::default(), 200, 25)?;
    let pointer = state.seat.add_pointer();

    // Clients refuse to map a window if no monitor is advertised.
    let _output_global = output.create_global::<Starx>(&dh);
    let mode = Mode {
        size: backend.window_size(),
        refresh: 60_000,
    };
    // Flipped180, not Normal: the winit backend's GL framebuffer is y-inverted
    // (minimal.rs renders with Flipped180 for the same reason). The damage
    // tracker derives its transform from the output, so declaring the flip here
    // un-inverts the whole scene — and logical space then matches what you see,
    // so pointer coordinates need no remapping.
    // Normal. An earlier Flipped180 here was a misdiagnosis: it appeared to fix
    // an inverted scene, but the output transform is a statement about how the
    // display is physically mounted, so it also mirrors layout and input. A
    // screenshot of the composited framebuffer settled it.
    // Flipped180 — a vertical flip — converts the winit/EGL framebuffer's
    // bottom-left origin to Smithay's top-left logical space. Verified against
    // a screenshot, not reasoned about: an earlier attempt to "fix" this by
    // switching to Normal was chasing a separate layer-positioning bug, and the
    // screenshot tool was itself flipped at the time, so it agreed with the
    // mistake. STARX_TRANSFORM stays for re-checking on other backends.
    let out_transform = match std::env::var("STARX_TRANSFORM").as_deref() {
        Ok("normal") => Transform::Normal,
        Ok("180") => Transform::_180,
        Ok("flipped") => Transform::Flipped,
        _ => Transform::Flipped180,
    };
    println!("[starx] transform {out_transform:?}");
    output.change_current_state(
        Some(mode),
        Some(out_transform),
        Some(Scale::Integer(1)),
        Some((0, 0).into()),
    );
    output.set_preferred(mode);
    state.space.map_output(&output, (0, 0));

    let mut cache = RenderCache::default();

    let mut damage_tracker = OutputDamageTracker::from_output(&output);

    println!("[starx] WAYLAND_DISPLAY={}  output {}x{}", state.socket, mode.size.w, mode.size.h);
    println!(
        "[starx] Super+Return new terminal | Super+Q close | Super+F maximize\n\
         [starx] Super+1..5 launch | Super+I settings | Alt+Tab cycle | Super+arrows snap"
    );
    state.spawn_bar();
    // No terminal at startup. That was here from when the desktop had nothing
    // else in it and an empty screen looked like a failure to launch; there is
    // a bar, a menu and a settings panel now, so an empty desktop is just an
    // empty desktop. Super+Return, or the first tile in the bar.

    // Waiting, rather than sleeping.
    //
    // The loop used to end with thread::sleep(remaining budget). An input event
    // arriving one microsecond into that sleep waited the whole of it before
    // anything happened — up to 16ms while active, and up to 50ms once the idle
    // pacing engaged. That is most of a frame added to every click and
    // keystroke after a pause, which is what "laggy" is made of.
    //
    // smithay's winit backend is a calloop EventSource, so the same wait can be
    // done on the sources themselves: until the budget expires, or until
    // something happens, whichever comes first.
    let mut event_loop: calloop::EventLoop<Vec<WinitEvent>> = calloop::EventLoop::try_new()?;
    event_loop
        .handle()
        .insert_source(winit_evt, |event, _, queued: &mut Vec<WinitEvent>| {
            queued.push(event);
        })
        .map_err(|e| format!("winit source: {e}"))?;

    // The Wayland socket too, so a client's request wakes the loop instead of
    // waiting for the next frame. A round trip used to cost a frame each way,
    // which is why a window took a visible moment to appear.
    let display_fd = display.backend().poll_fd().try_clone_to_owned()?;
    event_loop
        .handle()
        .insert_source(
            calloop::generic::Generic::new(
                display_fd,
                calloop::Interest::READ,
                calloop::Mode::Level,
            ),
            |_, _, _| Ok::<_, std::io::Error>(calloop::PostAction::Continue),
        )
        .map_err(|e| format!("wayland source: {e}"))?;

    let mut queued: Vec<WinitEvent> = Vec::new();
    // When the last frame went out, which is what the rate floor is measured
    // from. Input is still handled the moment it arrives; only drawing waits.
    let mut last_render = std::time::Instant::now();
    let mut clients = Vec::new();
    let start = std::time::Instant::now();
    let mut shot_frame: u32 = 0;

    // The loop is not driven by vsync — winit's pump_events returns
    // immediately — so without a budget it spins as fast as the CPU allows,
    // sending frame callbacks every pass and telling every client to redraw at
    // that rate. One display refresh is the correct pace.
    const FRAME: std::time::Duration = std::time::Duration::from_micros(16_666);
    // Damage tracking already skips rendering unchanged frames, but the loop
    // still costs real work every pass: polling events, rebuilding the element
    // list, walking it for damage, flushing clients. At 60Hz that alone burned
    // ~13% of a core on a desktop where nothing was moving. So when nothing has
    // changed for a while, pace down; any damage or input snaps straight back.
    const IDLE_FRAME: std::time::Duration = std::time::Duration::from_millis(50);
    const IDLE_AFTER: u32 = 30;
    let mut idle_frames: u32 = 0;

    loop {
        // Wait on the sources until the next frame is due, or until something
        // arrives — whichever comes first.
        //
        // The timeout is the time remaining until the next frame, not a whole
        // frame. Waiting a whole one each time removed the rate floor the old
        // thread::sleep provided: the shell commits when it receives a frame
        // callback, which wakes the loop, which renders, which sends another
        // callback. That fed back at about a thousand frames a second.
        let floor = if idle_frames > IDLE_AFTER { IDLE_FRAME } else { FRAME };
        let budget = floor.saturating_sub(last_render.elapsed());
        if let Err(e) = event_loop.dispatch(Some(budget), &mut queued) {
            eprintln!("[starx] event loop: {e}");
        }

        let saw_input = !queued.is_empty();
        let now = || start.elapsed().as_millis() as u32;

        for event in queued.drain(..) {
            match event {
                WinitEvent::Resized { size, .. } => {
                    let mode = Mode { size, refresh: 60_000 };
                    output.change_current_state(Some(mode), None, None, None);
                    output.set_preferred(mode);
                    // Telling clients the size changed is not the same as
                    // laying the desktop out at it.
                    state.output_resized();
                }

                // The X on the window Starx runs in. Without this the only way
                // out of a nested session was to kill the process.
                WinitEvent::CloseRequested => state.quit = true,

                WinitEvent::Input(event) => handle_input(
                    &mut state,
                    &keyboard,
                    &pointer,
                    backend.window_size().to_logical(1),
                    event,
                ),

                _ => {}
            }
        }
        if state.quit {
            println!("[starx] shutting down");
            display.flush_clients()?;
            return Ok(());
        }

        // Shortcuts, run outside the keyboard closure to avoid double borrows.
        apply_actions(&mut state);
        // Before the socket is read, not only after it.
        //
        // `list` reports focus from `reported_focus`, a cached value. With
        // this call only after `drain_control`, a focus change made by
        // `apply_actions` in this pass is not visible to a `list` answered in
        // the same pass -- so anything that changes focus and then asks who
        // has it gets the previous answer, and only stops being wrong on the
        // next turn of the loop. It is called after as well, because a verb
        // handled by `drain_control` can change focus too.
        //
        // Cheap to call twice: it compares against the cached value and
        // returns immediately when nothing moved.
        state.report_focus();

        state.prune_closing();
        state.prune_overview();
        state.drain_control();
        state.report_focus();
        state.supervise_bar();
        state.reap_children();
        let mut presented = false;
        state.space.refresh();
        state.popups.cleanup();
        layer_map_for_output(&output).cleanup();

        // Draw at most once per frame interval. Input above is handled the
        // moment it lands; this only paces the drawing, which is what the old
        // sleep did as a side effect of blocking everything.
        if last_render.elapsed() >= floor {
            last_render = std::time::Instant::now();
            let output_size = backend.window_size().to_logical(1);
            let backend_size = backend.window_size();
            // Buffer age tells the damage tracker how stale this buffer is, so
            // it can repaint only what changed since that buffer was last used.
            // Passing 0 means "contents unknown", which forces a full redraw
            // every frame and defeats damage tracking entirely.
            let age = backend.buffer_age().unwrap_or(0);
            let (renderer, mut framebuffer) = backend.bind()?;

            let elements =
                build_elements(renderer, &state, &output, output_size, &mut cache);
            // Damage drives whether we present at all. An idle desktop with
            // nothing moving should cost nothing; presenting 60 identical
            // frames a second is pure waste.
            let result =
                damage_tracker.render_output(renderer, &mut framebuffer, age, &elements, GROUND)?;
            presented = result.damage.is_some();

            // Either a request over the socket, or the frame count the
            // --screenshot flag was given. The flag still ends the run; a
            // request does not, so a test can take several.
            let mut leave_after = false;
            let mut want = state.shot_request.take();
            if want.is_none() {
                if let Some((path, after)) = shot.as_ref() {
                    shot_frame += 1;
                    if shot_frame >= *after {
                        want = Some(path.clone());
                        leave_after = true;
                    }
                }
            }
            if let Some(path) = want {
                {
                    let path = &path;
                    let region = Rectangle::from_size(
                        backend_size.to_logical(1).to_buffer(1, Transform::Normal),
                    );
                    match renderer
                        .copy_framebuffer(&framebuffer, region, Fourcc::Abgr8888)
                        .and_then(|m| renderer.map_texture(&m).map(|d| d.to_vec()))
                    {
                        // The default framebuffer, so bottom-up.
                        Ok(rgba) => write_shot(
                            path,
                            rgba,
                            backend_size.w as u32,
                            backend_size.h as u32,
                            true,
                        ),
                        Err(e) => eprintln!("[starx] screenshot failed: {e:?}"),
                    }
                }
                if leave_after {
                    return Ok(());
                }
            }

            // Frame callbacks go out regardless of whether we presented — they
            // are what drives a client's own animation, and the shell clock
            // stops ticking without them.
            let t = std::time::Duration::from_millis(now() as u64);
            for window in state.space.elements() {
                window.send_frame(&output, t, None, |_, _| Some(output.clone()));
            }
            // Layer surfaces too. They are not in the Space — the layer map
            // holds them — so a loop over space.elements() silently leaves the
            // bar out, and a client with no frame callback simply stops
            // drawing. That is exactly what happened: one frame at startup and
            // then a frozen clock for the rest of the session.
            for layer in layer_map_for_output(&output).layers() {
                layer.send_frame(&output, t, None, |_, _| Some(output.clone()));
            }
            // The lock screen, for the reason drm.rs spells out: it is in
            // neither the Space nor the layer map, and while locked it is the
            // only surface the shell draws on.
            if let Some(lock) = state.lock.as_ref() {
                for surface in &lock.surfaces {
                    smithay::desktop::utils::send_frames_surface_tree(
                        surface.wl_surface(),
                        &output,
                        t,
                        None,
                        |_, _| Some(output.clone()),
                    );
                }
            }

        }

        if presented {
            backend.submit(None)?;
        }

        // Outside the frame gate: a client's request is answered as soon as it
        // arrives, whether or not this pass draws anything. Serving clients
        // only when a frame is due is what made a protocol round trip cost a
        // frame in each direction.
        // None of the three is fatal, and all three used to be: a `?` here
        // ended the session, so one client going away in the wrong instant
        // took the whole desktop with it — the compositor stopped serving
        // Wayland, every other window died of a broken pipe, and the process
        // sat there afterwards holding a control socket it would never read
        // again. That is what "the screenshot verb sometimes does not answer"
        // was. A client that breaks its connection is an ordinary event on a
        // desktop; the answer is to say so and carry on.
        match listener.accept() {
            Ok(Some(stream)) => {
                match display
                    .handle()
                    .insert_client(stream, Arc::new(ClientState::default()))
                {
                    Ok(client) => clients.push(client),
                    Err(e) => eprintln!("[starx] client rejected: {e}"),
                }
            }
            Ok(None) => {}
            Err(e) => eprintln!("[starx] accept: {e}"),
        }
        if let Err(e) = display.dispatch_clients(&mut state) {
            eprintln!("[starx] dispatch: {e}");
        }
        if let Err(e) = display.flush_clients() {
            eprintln!("[starx] flush: {e}");
        }

        // An animation changes what the next frame should contain before
        // anything has marked the current one stale, so damage alone cannot
        // decide this. Asking the scene directly is what stops the idle pacing
        // from cutting an animation to 20fps halfway through.
        idle_frames = if presented || saw_input || scene_animating(&state) {
            0
        } else {
            idle_frames.saturating_add(1)
        };

        // No sleep here any more: the wait happens at the top of the loop, on
        // the event sources, so input cuts it short instead of queueing behind
        // it.
    }
}

#[cfg(test)]
mod tests {
    use super::{incoming, snap_for, target, Logical, Size, Snap, Starx, SNAP_EDGE};

    /// Pulling a maximised window off the top, and where the cursor ends up.
    ///
    /// The window shrinks under the hand, and the hand has to stay on it. Held
    /// at the same pixel offset instead, a grab near the right edge of a
    /// maximised window lands past the right edge of the restored one — so the
    /// window jumps left out from under the cursor at the exact moment the
    /// person is trying to place it.
    #[test]
    fn a_window_restored_mid_drag_stays_under_the_hand() {
        let was: Size<i32, Logical> = (700, 500).into();
        let now: Size<i32, Logical> = (1280, 800).into();

        // Nine tenths of the way across the maximised window.
        let right = Starx::grab_after_unsnap(was, now, (1152.0, 20.0).into());
        assert!(
            right.x < was.w as f64,
            "cursor left hanging off the restored window at {}",
            right.x
        );
        assert!(
            (right.x - 630.0).abs() < 1.0,
            "should stay nine tenths across, got {}",
            right.x
        );

        // And the middle is still the middle.
        let middle = Starx::grab_after_unsnap(was, now, (640.0, 20.0).into());
        assert!(
            (middle.x - 350.0).abs() < 1.0,
            "middle of the window moved to {}",
            middle.x
        );

        // Grabbed low on a tall window: the restored one is shorter, and the
        // cursor has to come up onto it rather than sit below its bottom edge.
        let low = Starx::grab_after_unsnap(was, now, (640.0, 780.0).into());
        assert!(low.y < was.h as f64, "grab left below the window at {}", low.y);
    }

    /// A window nobody has snapped keeps its size when it is dragged.
    ///
    /// Zero is the width of a window that has never been mapped, and dividing
    /// by it is the way this arithmetic goes wrong: the offset has to stay
    /// finite and on the window whatever it is handed.
    #[test]
    fn restoring_a_window_of_no_size_does_not_divide_by_it() {
        let was: Size<i32, Logical> = (0, 0).into();
        let now: Size<i32, Logical> = (0, 0).into();
        let g = Starx::grab_after_unsnap(was, now, (40.0, 40.0).into());
        assert!(g.x.is_finite() && g.y.is_finite(), "not a number: {g:?}");
        assert_eq!((g.x, g.y), (0.0, 0.0));
    }

    /// Throwing a window at a side of the screen.
    ///
    /// The geometry is worth a test on its own because the alternative is a
    /// VM, a mouse and somebody's judgement about whether that looked right —
    /// and the two cases that matter most are the ones where it must do
    /// *nothing*: a drag that ended in open space, and a Super+click that
    /// never moved.
    #[test]
    fn a_window_thrown_at_an_edge_snaps_there() {
        let size = (1280, 800).into();
        let middle = (640.0, 400.0).into();
        let at = |x: f64, y: f64| -> Option<Snap> { snap_for((x, y).into(), middle, size) };

        assert!(matches!(at(2.0, 400.0), Some(Snap::Left)));
        assert!(matches!(at(1279.0, 400.0), Some(Snap::Right)));
        assert!(matches!(at(640.0, 1.0), Some(Snap::Fill)));

        // Open ground is not an edge.
        assert!(at(400.0, 400.0).is_none());
        assert!(at(SNAP_EDGE + 1.0, 400.0).is_none());

        // Corners are quarters, and the side wins them: being hard against
        // the left edge near the top means "top-left quarter", not "maximise,
        // and I happened to be at the left".
        assert_eq!(at(1.0, 1.0), Some(Snap::Quarter(true, true)));
        assert_eq!(at(1278.0, 2.0), Some(Snap::Quarter(true, false)));
        assert_eq!(at(1.0, 798.0), Some(Snap::Quarter(false, true)));
        assert_eq!(at(1278.0, 799.0), Some(Snap::Quarter(false, false)));

        // The middle of the top edge still fills, because a maximise gesture
        // has to survive the corners being given to something else.
        assert_eq!(at(640.0, 1.0), Some(Snap::Fill));

        // And the corner reach is along the side, not a square box. Ninety
        // pixels down the left edge is still the top-left quarter; ninety
        // pixels in from the left along the top is not near a side at all, so
        // it is an ordinary maximise. The two are not symmetric and should not
        // be -- an assertion here that they were is what caught this being
        // written the wrong way round.
        assert_eq!(at(1.0, 90.0), Some(Snap::Quarter(true, true)));
        assert_eq!(at(1.0, 400.0), Some(Snap::Left));
        assert_eq!(at(90.0, 1.0), Some(Snap::Fill));

        // And a press-and-release that went nowhere changes nothing, wherever
        // it happened to be.
        let still = |x: f64, y: f64| snap_for((x, y).into(), (x, y).into(), size);
        assert!(still(0.0, 400.0).is_none());
        assert!(still(1279.0, 0.0).is_none());
    }

    #[test]
    fn a_workspace_is_asked_for_by_the_number_on_it() {
        // The socket counts from one because that is what the keys are
        // labelled and what the bar draws; the array counts from zero.
        assert_eq!(target("1", 0, 4), Some(0));
        assert_eq!(target("4", 0, 4), Some(3));
    }

    #[test]
    fn there_is_no_workspace_zero_and_none_past_the_last() {
        assert_eq!(target("0", 0, 4), None);
        assert_eq!(target("5", 0, 4), None);
        assert_eq!(target("-1", 0, 4), None);
        assert_eq!(target("", 0, 4), None);
        assert_eq!(target("two", 0, 4), None);
    }

    #[test]
    fn next_and_prev_wrap_around() {
        assert_eq!(target("next", 3, 4), Some(0));
        assert_eq!(target("prev", 0, 4), Some(3));
        assert_eq!(target("next", 0, 4), Some(1));
        assert_eq!(target("prev", 3, 4), Some(2));
    }

    #[test]
    fn one_workspace_leaves_you_where_you_are() {
        // Not a configuration anyone can reach today, but prev on a count of
        // one is where an underflow would land, and it would panic.
        assert_eq!(target("prev", 0, 1), Some(0));
        assert_eq!(target("next", 0, 1), Some(0));
    }

    #[test]
    fn a_verb_is_trimmed() {
        assert_eq!(incoming("  focus 3\n"), "focus 3");
        assert_eq!(incoming("list\n"), "list");
    }

    #[test]
    fn typed_text_keeps_its_return() {
        // The failure this exists for: 22 characters of command typed
        // into a terminal and no Return, so nothing ran and the socket
        // said ok.
        assert_eq!(incoming("type touch /tmp/x\n"),
                   "type touch /tmp/x\n");
    }

    #[test]
    fn typed_text_keeps_its_spaces() {
        // Trailing spaces are as much a part of what someone asked to
        // have typed as the letters are.
        assert_eq!(incoming("type a  "), "type a  ");
    }
}
