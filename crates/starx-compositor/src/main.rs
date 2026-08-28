//! starx-compositor — a Wayland desktop.
//!
//! Real programs connect over a socket and hand it windows. Starx positions
//! them, routes input, and composites them every frame.
//!
//! Controls:
//!   Super + Return    new terminal
//!   Super + Q         close focused window
//!   Super + drag      move a window
//!   click             focus and raise
//!
//! Runs nested in a window under WSLg for development; the same code moves to
//! DRM/KMS on real hardware by swapping the backend.

use std::collections::HashMap;
use std::os::unix::io::OwnedFd;
use std::os::unix::net::UnixDatagram;
use std::sync::Arc;

use smithay::backend::input::{
    AbsolutePositionEvent, Event, InputBackend, InputEvent, KeyState, KeyboardKeyEvent,
    PointerButtonEvent, PointerMotionEvent,
};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::texture::TextureRenderElement;
use smithay::backend::renderer::element::utils::RescaleRenderElement;
use smithay::backend::renderer::element::{AsRenderElements, Id, Kind};
use smithay::backend::renderer::{ExportMem, ImportMem, Renderer};
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::ContextId;
use smithay::backend::renderer::utils::on_commit_buffer_handler;
use smithay::backend::renderer::Color32F;
use smithay::backend::winit::{self, WinitEvent};
use smithay::desktop::{layer_map_for_output, LayerSurface, Space, Window, WindowSurfaceType};
use smithay::input::keyboard::{FilterResult, KeyboardHandle};
use smithay::input::pointer::{ButtonEvent, MotionEvent, PointerHandle};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::protocol::{wl_buffer, wl_output, wl_seat};
use smithay::reexports::calloop;
use smithay::reexports::wayland_server::{Client, Display, ListeningSocket};
use smithay::utils::{Logical, Point, Rectangle, Scale as UtilScale, Serial, Size, Transform, SERIAL_COUNTER};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    with_states, CompositorClientState, CompositorHandler, CompositorState,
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
use smithay::wayland::shell::wlr_layer::{
    Layer as WlrLayer, LayerSurface as WlrLayerSurface, LayerSurfaceData, WlrLayerShellHandler,
    WlrLayerShellState,
};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
    XdgToplevelSurfaceData,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::{
    delegate_compositor, delegate_data_device, delegate_foreign_toplevel_list,
    delegate_layer_shell, delegate_output, delegate_seat, delegate_shm, delegate_xdg_shell,
};

mod anim;
mod drm;
mod shadow;
mod wallpaper;

// One element type for the whole frame. The damage tracker takes a single
// slice, and we need windows and the wallpaper in the same list so we control
// z-order — first element is topmost, so the wallpaper goes last.
smithay::backend::renderer::element::render_elements! {
    StarxElement<=GlesRenderer>;
    // Every window and layer surface, each wrapped so it can be scaled about
    // its own centre while it appears.
    Surface = RescaleRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>,
    // A window that has already been destroyed, drawn from the last texture it
    // committed while it shrinks away.
    Ghost = RescaleRenderElement<TextureRenderElement<GlesTexture>>,
    Wallpaper = TextureRenderElement<GlesTexture>,
}

/// Socket basename. The actual name is chosen at bind time from the first free
/// slot — a crashed run leaves its socket file behind, and hardcoding one name
/// means the next start fails with AlreadyInUse.
const SOCKET_BASE: &str = "starx";

/// DESIGN.md ground, #04120F.
const GROUND: Color32F = Color32F::new(0.016, 0.071, 0.059, 1.0);

const TERMINAL: &str = "foot";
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
        // Each of these is a toolkit that would otherwise choose for itself.
        .env("GDK_BACKEND", "wayland")
        .env("QT_QPA_PLATFORM", "wayland")
        .env("SDL_VIDEODRIVER", "wayland")
        .env("CLUTTER_BACKEND", "wayland")
        .env("MOZ_ENABLE_WAYLAND", "1");
}

fn ctl_path(socket: &str) -> std::path::PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    std::path::Path::new(&dir).join(format!("{socket}-ctl"))
}

/// linux/input-event-codes.h
const BTN_RIGHT: u32 = 0x111;

// X11 keysyms — stable values, safer than guessing at constant paths.
const SYM_RETURN: u32 = 0xff0d;
const SYM_TAB: u32 = 0xff09;
const SYM_LEFT: u32 = 0xff51;
const SYM_UP: u32 = 0xff52;
const SYM_RIGHT: u32 = 0xff53;
const SYM_DOWN: u32 = 0xff54;
/// XK_1 .. XK_5 are contiguous.
const SYM_1: u32 = 0x0031;
const SYM_Q: u32 = 0x0071;
const SYM_F: u32 = 0x0066;
const SYM_I: u32 = 0x0069;
const SYM_Q_UPPER: u32 = 0x0051;

/// The window's entry in the published toplevel list, so the shell can show it.
struct Published {
    handle: ForeignToplevelHandle,
    /// Last title we announced; re-sending an unchanged title every commit
    /// would wake the shell for nothing.
    title: std::cell::RefCell<String>,
}

/// Stable render-element ids for a window's shadow: unfocused, then focused.
///
/// They live in the window's UserDataMap so they survive across frames — a
/// fresh Id each frame would make the damage tracker treat the shadow as new
/// and redraw the whole output every time.
///
/// Two of them, because the focused shadow carries an accent ring and so is a
/// different texture. Reusing one Id would leave the tracker seeing an
/// unchanged element and skipping the repaint, so the ring would not appear
/// until something else forced damage.
struct ShadowId(Id, Id);

/// Deferred so shortcut handling doesn't have to borrow state twice.
enum Action {
    Spawn,
    CloseFocused,
    ToggleMaximize,
    /// Cycle focus to the next window.
    CycleWindows,
    /// Snap the focused window to a half, or fill / restore it.
    Snap(Snap),
    /// Ask the shell to run its i-th launcher. The compositor deliberately does
    /// not know the launcher list — the shell owns it — so this is forwarded
    /// rather than duplicated.
    LaunchNth(usize),
    /// Ask the shell to open its settings panel. Same division of labour: the
    /// shell owns the panel, the compositor owns the key that summons it.
    OpenSettings,
    /// End the session. What that means depends on the backend, which is why
    /// the shell asks for it rather than deciding.
    Quit,
}

/// Where a snap puts the focused window.
#[derive(Clone, Copy)]
enum Snap {
    Left,
    Right,
    Fill,
    Restore,
}

/// What a Super+drag is doing to the window under the cursor.
#[derive(Clone)]
enum Drag {
    /// Cursor offset within the window.
    Move(Window, Point<f64, Logical>),
    /// Window, its size when the drag started, and where the cursor started.
    Resize(Window, (i32, i32), Point<f64, Logical>),
}

struct Starx {
    compositor_state: CompositorState,
    xdg_shell_state: XdgShellState,
    shm_state: ShmState,
    seat_state: SeatState<Self>,
    data_device_state: DataDeviceState,
    _output_manager_state: OutputManagerState,
    layer_shell_state: WlrLayerShellState,
    foreign_toplevel_list: ForeignToplevelListState,
    seat: Seat<Self>,

    socket: String,
    /// The shell process, so it can be supervised.
    bar: Option<std::process::Child>,
    bar_restarts: u32,
    ctl: Option<UnixDatagram>,
    /// Address the shell bound, learned from its first message.
    shell_addr: Option<std::os::unix::net::SocketAddr>,
    /// Last focus we reported, so we only send on change.
    reported_focus: String,
    space: Space<Window>,
    output: Output,
    pointer_loc: Point<f64, Logical>,
    drag: Option<Drag>,
    pending: Vec<Action>,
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
    /// Keep a window's last frame so it can be drawn on its way out.
    ///
    /// Silently does nothing if the texture cannot be had — a window that was
    /// never rendered has none, and a close that simply does not animate is
    /// better than one that panics.
    fn remember_for_closing(&mut self, window: &Window) {
        // Everything here comes from the copy taken while rendering, nothing
        // from the window itself. A toplevel is destroyed because the client
        // went away, and its surface goes with it — element_location still
        // answers, but geometry() is all zeroes by this point, which is how the
        // first version of this silently skipped every close it was written for.
        let Some((texture, loc, size, offset)) = window
            .user_data()
            .get::<anim::WinAnim>()
            .and_then(|a| a.last_frame())
        else {
            return;
        };

        if size.w <= 0 || size.h <= 0 {
            return;
        }

        self.closing.push(anim::Ghost {
            texture,
            id: Id::new(),
            loc,
            size,
            offset,
            born: std::time::Instant::now(),
        });
    }

    /// Drop the ghosts whose animation has finished.
    fn prune_closing(&mut self) {
        self.closing.retain(|g| g.alive());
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

    /// Is the point claimed by a shell surface above the windows?
    fn layer_claims(&self, point: Point<f64, Logical>) -> bool {
        let map = layer_map_for_output(&self.output);
        [WlrLayer::Overlay, WlrLayer::Top]
            .iter()
            .any(|l| map.layer_under(*l, point).is_some())
    }

    /// The surface under a point, shell layers included: overlay and top above
    /// the windows, bottom and background beneath them.
    fn surface_under(&self, point: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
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
        self.space
            .elements()
            .find(|w| {
                w.user_data()
                    .get::<Published>()
                    .map(|p| p.handle.identifier() == id)
                    .unwrap_or(false)
            })
            .cloned()
    }

    /// Drain any pending shell commands. Called once per frame.
    fn drain_control(&mut self) {
        // Read everything pending first: acting on a command needs &mut self,
        // which cannot coexist with the borrow on self.ctl.
        let mut msgs: Vec<(String, Option<std::os::unix::net::SocketAddr>)> = Vec::new();
        let mut peer = None;
        if let Some(ctl) = self.ctl.as_ref() {
            let mut buf = [0u8; 256];
            // WouldBlock is the normal empty case, not a failure.
            while let Ok((n, addr)) = ctl.recv_from(&mut buf) {
                if n == 0 {
                    break;
                }
                let msg = String::from_utf8_lossy(&buf[..n]).trim().to_string();
                // Only "hello" registers a return address. Taking it from any
                // datagram meant that anything sending a command also became
                // the shell as far as focus updates were concerned.
                if msg.starts_with("hello") && addr.as_pathname().is_some() {
                    peer = Some(addr);
                    continue;
                }
                msgs.push((msg, None));
            }
        }
        if peer.is_some() {
            self.shell_addr = peer;
        }

        for (msg, _) in msgs {
            // Verbs that address the session rather than a window.
            if msg == "settings" {
                self.pending.push(Action::OpenSettings);
                continue;
            }
            if msg == "quit" {
                self.pending.push(Action::Quit);
                continue;
            }
            // The same thing Super+Return does. Useful on its own, and the only
            // way to get a window onto the screen from a script.
            if msg == "spawn" {
                self.pending.push(Action::Spawn);
                continue;
            }
            // What Super+Q does: ask the focused window to close.
            if msg == "close" {
                self.pending.push(Action::CloseFocused);
                continue;
            }
            let Some((verb, id)) = msg.split_once(' ') else { continue };

            let Some(window) = self.window_by_id(id) else { continue };
            match verb {
                "focus" => {
                    self.space.raise_element(&window, true);
                    if let (Some(kb), Some(surface)) =
                        (self.seat.get_keyboard(), window.wl_surface())
                    {
                        let sf = surface.into_owned();
                        kb.set_focus(self, Some(sf), SERIAL_COUNTER.next_serial());
                    }
                }
                "close" => {
                    if let Some(t) = window.toplevel() {
                        t.send_close();
                    }
                }
                _ => {}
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
            Ok(_) => {
                self.spawned += 1;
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
            }
            return;
        }

        // Windows need to hear about commits to track their own buffer state.
        if let Some(window) = self
            .space
            .elements()
            .find(|w| w.wl_surface().map(|s| *s == *surface).unwrap_or(false))
            .cloned()
        {
            window.on_commit();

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
        self.drag = Some(Drag::Move(window, self.pointer_loc - loc.to_f64()));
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
        // The area the bar has not reserved, which is what maximised means here.
        let zone = layer_map_for_output(&self.output).non_exclusive_zone();
        surface.with_pending_state(|state| {
            state.states.set(xdg_toplevel::State::Maximized);
            state.size = Some(zone.size);
        });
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
        surface.send_pending_configure();
    }

    /// Fullscreen is maximise without the bar's reservation.
    fn fullscreen_request(
        &mut self,
        surface: ToplevelSurface,
        _output: Option<wl_output::WlOutput>,
    ) {
        let Some(window) = self.window_for(&surface) else { return };
        let size = self
            .output
            .current_mode()
            .map(|m| m.size.to_logical(1))
            .unwrap_or_default();
        surface.with_pending_state(|state| {
            state.states.set(xdg_toplevel::State::Fullscreen);
            state.size = Some(size);
        });
        surface.send_pending_configure();
        self.space.map_element(window, (0, 0), true);
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        surface.with_pending_state(|state| {
            state.states.unset(xdg_toplevel::State::Fullscreen);
            state.size = None;
        });
        surface.send_pending_configure();
    }

    fn new_popup(&mut self, _surface: PopupSurface, _positioner: PositionerState) {}
    fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {}
    fn reposition_request(
        &mut self,
        _surface: PopupSurface,
        _positioner: PositionerState,
        _token: u32,
    ) {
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

    fn focus_changed(&mut self, _seat: &Seat<Self>, _focused: Option<&WlSurface>) {}
    fn cursor_image(
        &mut self,
        _seat: &Seat<Self>,
        _image: smithay::input::pointer::CursorImageStatus,
    ) {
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
        if let Some(l) = gone {
            map.unmap_layer(&l);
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
}

impl DataDeviceHandler for Starx {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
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
delegate_output!(Starx);
delegate_layer_shell!(Starx);
delegate_foreign_toplevel_list!(Starx);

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
fn wallpaper_snapshot(path: &str, w: i32, h: i32) -> Result<(), Box<dyn std::error::Error>> {
    let argb = wallpaper::generate(w, h);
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

/// What a frame is made of, and the textures worth keeping between frames.
///
/// The wallpaper is uploaded once — it never changes, and a stable Id is what
/// keeps damage tracking from treating it as new work every frame. Shadows are
/// identical for identical window sizes, and windows rarely resize.
struct RenderCache {
    wallpaper: Option<(GlesTexture, i32, i32)>,
    wallpaper_id: Id,
    shadows: HashMap<(i32, i32, bool), GlesTexture>,
}

impl Default for RenderCache {
    fn default() -> Self {
        Self {
            wallpaper: None,
            // Allocated once, deliberately: a fresh Id every frame would make
            // the damage tracker treat the wallpaper as new work every time.
            wallpaper_id: Id::new(),
            shadows: HashMap::new(),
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

fn build_elements(
    renderer: &mut GlesRenderer,
    state: &Starx,
    output: &Output,
    output_size: Size<i32, Logical>,
    cache: &mut RenderCache,
) -> Vec<StarxElement> {
    let mut elements: Vec<StarxElement> = Vec::new();
    let scale = UtilScale::from(1.0);
    let now = std::time::Instant::now();

    let focus_surface = state.seat.get_keyboard().and_then(|k| k.current_focus());
    // A window being dragged has its position rewritten every frame. Easing
    // toward that would just lag the pointer, so it is exempted.
    let dragging = state.drag.as_ref().map(|d| match d {
        Drag::Move(w, _) => w.clone(),
        Drag::Resize(w, _, _) => w.clone(),
    });

    let map = layer_map_for_output(output);

    // Front to back, which is the order a render element list is read in.
    // Overlay and Top sit above every window; Bottom and Background below.
    let layer_elements = |elements: &mut Vec<StarxElement>,
                              renderer: &mut GlesRenderer,
                              which: WlrLayer| {
        for layer in map.layers_on(which) {
            let geo = map.layer_geometry(layer).unwrap_or_default();
            let els = layer.render_elements::<WaylandSurfaceRenderElement<GlesRenderer>>(
                renderer,
                geo.loc.to_physical(1),
                scale,
                1.0,
            );
            for e in els {
                elements.push(StarxElement::Surface(RescaleRenderElement::from_element(
                    e,
                    (0, 0).into(),
                    1.0,
                )));
            }
        }
    };

    layer_elements(&mut elements, renderer, WlrLayer::Overlay);
    layer_elements(&mut elements, renderer, WlrLayer::Top);

    // --- windows, topmost first --------------------------------------------
    // Collected first so the shadow pass below can reuse the same animation
    // frame rather than recomputing it and risking a different answer.
    let mut shadows: Vec<(GlesTexture, Id, i32, i32, i32, i32, f32)> = Vec::new();

    for window in state.space.elements().rev() {
        let Some(loc) = state.space.element_location(window) else { continue };
        let focused = window
            .wl_surface()
            .zip(focus_surface.as_ref())
            .map(|(s, f)| *s == *f)
            .unwrap_or(false);
        let settle = dragging.as_ref() == Some(window);

        let anim = window.user_data().get_or_insert(anim::WinAnim::default);
        let f = anim.frame(now, loc, focused, settle);

        let at = loc + f.offset;
        let geometry = window.geometry();
        let geo = geometry.size;
        // render_elements wants the origin of the surface tree, which is not
        // where the window appears: a client drawing its own decorations keeps
        // invisible margin outside its geometry, and geometry().loc is how far
        // in the visible part starts. The Space stores the visible position, so
        // the margin has to come back off before drawing — leaving it on drew
        // every window a couple of dozen pixels high.
        let surface_at = at - geometry.loc;

        // Scale about the window's own centre, so it grows in place rather
        // than out of its top-left corner.
        let origin = Point::from((at.x + geo.w / 2, at.y + geo.h / 2)).to_physical(1);

        // Keep hold of what this window is drawn from, for when it closes.
        if let Some(surface) = window.wl_surface() {
            let ctx = renderer.context_id();
            if let Some(t) = smithay::backend::renderer::utils::with_renderer_surface_state(
                &surface,
                |st| st.texture::<GlesTexture>(ctx).cloned(),
            )
            .flatten()
            {
                anim.remember(t, at, geo, geometry.loc);
            }
        }

        let els = window.render_elements::<WaylandSurfaceRenderElement<GlesRenderer>>(
            renderer,
            surface_at.to_physical(1),
            scale,
            f.alpha,
        );
        for e in els {
            elements.push(StarxElement::Surface(RescaleRenderElement::from_element(
                e, origin, f.scale,
            )));
        }

        if geo.w <= 0 || geo.h <= 0 {
            continue;
        }

        // The shadow is generated per size and focus state, so a crossfade
        // between the two needs both drawn, the incoming one over the other.
        let ids = window
            .user_data()
            .get_or_insert(|| ShadowId(Id::new(), Id::new()));
        for (want_focus, id) in [(false, ids.0.clone()), (true, ids.1.clone())] {
            let weight = if want_focus { f.focus } else { 1.0 - f.focus };
            if weight <= 0.004 {
                continue;
            }
            let key = (geo.w, geo.h, want_focus);
            let tex = match cache.shadows.get(&key) {
                Some(t) => t.clone(),
                None => {
                    let (buf, tw, th) = shadow::generate(geo.w, geo.h, want_focus);
                    match renderer.import_memory(&buf, Fourcc::Argb8888, (tw, th).into(), false) {
                        Ok(t) => {
                            cache.shadows.insert(key, t.clone());
                            t
                        }
                        Err(e) => {
                            eprintln!("[starx] shadow upload failed: {e:?}");
                            continue;
                        }
                    }
                }
            };
            shadows.push((tex, id, at.x, at.y, geo.w, geo.h, weight * f.alpha));
        }
    }

    // --- windows on their way out ------------------------------------------
    // Above the shadows and below the living windows: a closing window should
    // pass behind anything still open, not in front of it.
    for ghost in &state.closing {
        let f = ghost.frame(now);
        let origin = Point::from((
            ghost.loc.x + ghost.size.w / 2,
            ghost.loc.y + ghost.size.h / 2,
        ))
        .to_physical(1);
        let e = TextureRenderElement::from_static_texture(
            ghost.id.clone(),
            renderer.context_id(),
            ((ghost.loc.x - ghost.offset.x) as f64, (ghost.loc.y - ghost.offset.y) as f64),
            ghost.texture.clone(),
            1,
            Transform::Normal,
            Some(f.alpha),
            None,
            None,
            None,
            Kind::Unspecified,
        );
        elements.push(StarxElement::Ghost(RescaleRenderElement::from_element(
            e, origin, f.scale,
        )));
    }

    // --- shadows: under every window ---------------------------------------
    for (tex, id, x, y, w, h, alpha) in shadows {
        elements.push(StarxElement::Wallpaper(
            TextureRenderElement::from_static_texture(
                id,
                renderer.context_id(),
                ((x - shadow::PAD) as f64, (y - shadow::PAD) as f64),
                tex,
                1,
                Transform::Normal,
                Some(alpha),
                None,
                Some((w + shadow::PAD * 2, h + shadow::PAD * 2).into()),
                None,
                Kind::Unspecified,
            ),
        ));
    }

    layer_elements(&mut elements, renderer, WlrLayer::Bottom);
    layer_elements(&mut elements, renderer, WlrLayer::Background);
    drop(map);

    // --- wallpaper: bottom ---------------------------------------
    let need_wp = cache
        .wallpaper
        .as_ref()
        .map(|(_, w, h)| *w != output_size.w || *h != output_size.h)
        .unwrap_or(true);
    if need_wp {
        let buf = wallpaper::generate(output_size.w, output_size.h);
        match renderer.import_memory(
            &buf,
            Fourcc::Argb8888,
            (output_size.w, output_size.h).into(),
            false,
        ) {
            Ok(t) => cache.wallpaper = Some((t, output_size.w, output_size.h)),
            Err(e) => eprintln!("[starx] wallpaper upload failed: {e:?}"),
        }
    }
    if let Some((tex, ww, wh)) = cache.wallpaper.clone() {
        elements.push(StarxElement::Wallpaper(
            TextureRenderElement::from_static_texture(
                cache.wallpaper_id.clone(),
                renderer.context_id(),
                (0.0, 0.0),
                tex,
                1,
                Transform::Normal,
                Some(1.0),
                None,
                Some((ww, wh).into()),
                None,
                Kind::Unspecified,
            ),
        ));
    }

    elements
}

/// Whether anything on screen is still moving, and so needs another frame.
///
/// Damage tracking alone cannot answer this: an animation changes what the next
/// frame should contain before anything has told the compositor that the
/// current one is stale.
fn scene_animating(state: &Starx) -> bool {
    let now = std::time::Instant::now();
    if !state.closing.is_empty() {
        return true;
    }
    let focus_surface = state.seat.get_keyboard().and_then(|k| k.current_focus());
    state.space.elements().any(|window| {
        let Some(loc) = state.space.element_location(window) else { return false };
        let Some(anim) = window.user_data().get::<anim::WinAnim>() else { return false };
        let focused = window
            .wl_surface()
            .zip(focus_surface.as_ref())
            .map(|(s, f)| *s == *f)
            .unwrap_or(false);
        // Read-only: pass the location it already has, so this cannot start an
        // animation merely by asking whether one is running.
        anim.peek(now, loc, focused).animating()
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

    let state = Starx {
        compositor_state: CompositorState::new::<Starx>(&dh),
        xdg_shell_state: XdgShellState::new::<Starx>(&dh),
        shm_state: ShmState::new::<Starx>(&dh, vec![]),
        seat_state,
        data_device_state: DataDeviceState::new::<Starx>(&dh),
        _output_manager_state: OutputManagerState::new_with_xdg_output::<Starx>(&dh),
        layer_shell_state: WlrLayerShellState::new::<Starx>(&dh),
        foreign_toplevel_list: ForeignToplevelListState::new::<Starx>(&dh),
        seat,
        socket: socket.clone(),
        bar: None,
        bar_restarts: 0,
        ctl: {
            let path = ctl_path(&socket);
            let _ = std::fs::remove_file(&path);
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
        shell_addr: None,
        reported_focus: String::new(),
        space: Space::default(),
        output: output.clone(),
        pointer_loc: (0.0, 0.0).into(),
        drag: None,
        pending: Vec::new(),
        spawned: 0,
        quit: false,
        closing: Vec::new(),
        context_id: None,
        nested: true,
    };

    Ok(Session { display, state, listener, output })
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
                    if pressed && modifiers.alt && handle.modified_sym().raw() == SYM_TAB {
                        state.pending.push(Action::CycleWindows);
                        return FilterResult::Intercept(());
                    }
                    if pressed && modifiers.logo {
                        match handle.modified_sym().raw() {
                            SYM_RETURN => {
                                state.pending.push(Action::Spawn);
                                return FilterResult::Intercept(());
                            }
                            SYM_Q => {
                                state.pending.push(Action::CloseFocused);
                                return FilterResult::Intercept(());
                            }
                            // Shift+Super+Q: leave Starx entirely, as
                            // opposed to Super+Q which closes a window.
                            SYM_Q_UPPER => {
                                state.pending.push(Action::Quit);
                                return FilterResult::Intercept(());
                                }
                                SYM_I => {
                                state.pending.push(Action::OpenSettings);
                                return FilterResult::Intercept(());
                            }
                            SYM_F => {
                                state.pending.push(Action::ToggleMaximize);
                                return FilterResult::Intercept(());
                            }
                            SYM_LEFT => {
                                state.pending.push(Action::Snap(Snap::Left));
                                return FilterResult::Intercept(());
                            }
                            SYM_RIGHT => {
                                state.pending.push(Action::Snap(Snap::Right));
                                return FilterResult::Intercept(());
                            }
                            SYM_UP => {
                                state.pending.push(Action::Snap(Snap::Fill));
                                return FilterResult::Intercept(());
                            }
                            SYM_DOWN => {
                                state.pending.push(Action::Snap(Snap::Restore));
                                return FilterResult::Intercept(());
                            }
                            sym @ SYM_1..=0x0035 => {
                                state.pending
                                    .push(Action::LaunchNth((sym - SYM_1) as usize));
                                return FilterResult::Intercept(());
                            }
                            _ => {}
                        }
                    }
                    FilterResult::Forward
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
                Some(Drag::Move(window, offset)) => {
                    let pos = ((loc.x - offset.x) as i32, (loc.y - offset.y) as i32);
                    state.space.map_element(window, pos, true);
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

            let under = state.surface_under(loc);

            pointer.motion(
                state,
                under,
                &MotionEvent {
                    location: loc,
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time_msec(),
                },
            );
            pointer.frame(state);
        }

        InputEvent::PointerButton { event } => {
            let serial = SERIAL_COUNTER.next_serial();
            let button_state = event.state();
            let loc = state.pointer_loc;

            if button_state == smithay::backend::input::ButtonState::Pressed {
                let modifiers_logo = keyboard.modifier_state().logo;

                // Shell surfaces sit above the windows: a click they
                // claim must not focus or drag a window underneath. The
                // pointer focus set by motion already routes the button.
                if state.layer_claims(loc) {
                    return;
                }


                if let Some((window, wloc)) = state.window_under(loc) {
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
                            _ => Drag::Move(window, loc - wloc.to_f64()),
                        });
                    }
                }
            } else {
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
                Some(Drag::Move(window, offset)) => {
                    let pos = ((loc.x - offset.x) as i32, (loc.y - offset.y) as i32);
                    state.space.map_element(window, pos, true);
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

            let under = state.surface_under(loc);
            pointer.motion(
                state,
                under,
                &MotionEvent {
                    location: loc,
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time_msec(),
                },
            );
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
            Action::CycleWindows => {
                // elements() runs bottom to top, so raising the bottom-most
                // window brings the least recently raised one forward —
                // repeat and you cycle the whole stack.
                //
                // Bound to a local first: in an `if let`, the temporary
                // holding the iterator's borrow of state.space lives for the
                // whole body and collides with raise_element.
                let next = state.space.elements().next().cloned();
                if let Some(next) = next {
                    state.space.raise_element(&next, true);
                    let kb = state.seat.get_keyboard();
                    let surface = next.wl_surface().map(|s| s.into_owned());
                    if let (Some(kb), Some(sf)) = (kb, surface) {
                        kb.set_focus(state, Some(sf), SERIAL_COUNTER.next_serial());
                    }
                }
            }
            Action::Quit => {
                if state.nested {
                    // A window inside someone else's compositor: closing it is
                    // all that ending the session can mean.
                    state.quit = true;
                } else {
                    // Real hardware. systemctl first, because that is what is
                    // running on the ISO.
                    for (cmd, args) in
                        [("systemctl", &["poweroff"][..]), ("poweroff", &[])]
                    {
                        if std::process::Command::new(cmd).args(args).spawn().is_ok() {
                            break;
                        }
                    }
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

                    let (loc, size) = match dir {
                        Snap::Left => (zone.loc, Some((half, zone.size.h))),
                        Snap::Right => (
                            (zone.loc.x + half, zone.loc.y).into(),
                            Some((zone.size.w - half, zone.size.h)),
                        ),
                        Snap::Fill => (zone.loc, Some((zone.size.w, zone.size.h))),
                        // Restore hands sizing back to the client and leaves
                        // it where it is; only the size constraint lifts.
                        Snap::Restore => (
                            state.space.element_location(&window).unwrap_or(zone.loc),
                            None,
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
                        toplevel.send_pending_configure();
                    }
                    state.space.map_element(window, loc, true);
                }
            }
            Action::ToggleMaximize => {
                if let Some(window) = state.focused_window() {
                    if let Some(toplevel) = window.toplevel() {
                        let maximized = toplevel.with_pending_state(|s| {
                            let on = s.states.contains(xdg_toplevel::State::Maximized);
                            if on {
                                s.states.unset(xdg_toplevel::State::Maximized);
                                s.size = None;
                            } else {
                                s.states.set(xdg_toplevel::State::Maximized);
                                // The area the shell bar has not reserved.
                                let zone =
                                    layer_map_for_output(&state.output).non_exclusive_zone();
                                s.size = Some(zone.size);
                            }
                            !on
                        });
                        toplevel.send_pending_configure();
                        if maximized {
                            let loc =
                                layer_map_for_output(&state.output).non_exclusive_zone().loc;
                            state.space.map_element(window, loc, true);
                        }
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
        return wallpaper_snapshot(&path, w, h);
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

        state.prune_closing();
        state.drain_control();
        state.report_focus();
        state.supervise_bar();
        let mut presented = false;
        state.space.refresh();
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

            if let Some((path, after)) = shot.as_ref() {
                shot_frame += 1;
                if shot_frame >= *after {
                    let region = Rectangle::from_size(
                        backend_size.to_logical(1).to_buffer(1, Transform::Normal),
                    );
                    match renderer
                        .copy_framebuffer(&framebuffer, region, Fourcc::Abgr8888)
                        .and_then(|m| renderer.map_texture(&m).map(|d| d.to_vec()))
                    {
                        Ok(rgba) => {
                            let (w, h) = (backend_size.w as u32, backend_size.h as u32);
                            // The readback comes out bottom-up, so writing rows
                            // straight to a PNG yields a vertical mirror of what
                            // is on screen — which once made a broken display
                            // look correct. Flip so the file matches the glass.
                            let stride = (w * 4) as usize;
                            let mut rgba: Vec<u8> = rgba
                                .chunks_exact(stride)
                                .rev()
                                .flat_map(|row| row.iter().copied())
                                .collect();
                            rgba.truncate(stride * h as usize);
                            if let Ok(f) = std::fs::File::create(path) {
                                let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w, h);
                                enc.set_color(png::ColorType::Rgba);
                                enc.set_depth(png::BitDepth::Eight);
                                if let Ok(mut wr) = enc.write_header() {
                                    let _ = wr.write_image_data(&rgba);
                                }
                                println!("[starx] wrote {path} ({w}x{h})");
                            }
                        }
                        Err(e) => eprintln!("[starx] screenshot failed: {e:?}"),
                    }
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

        }

        if presented {
            backend.submit(None)?;
        }

        // Outside the frame gate: a client's request is answered as soon as it
        // arrives, whether or not this pass draws anything. Serving clients
        // only when a frame is due is what made a protocol round trip cost a
        // frame in each direction.
        if let Some(stream) = listener.accept()? {
            clients.push(
                display
                    .handle()
                    .insert_client(stream, Arc::new(ClientState::default()))?,
            );
        }
        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;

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
