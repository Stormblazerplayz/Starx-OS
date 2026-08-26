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
use std::sync::Arc;

use smithay::backend::input::{
    AbsolutePositionEvent, Event, InputEvent, KeyState, KeyboardKeyEvent, PointerButtonEvent,
};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::texture::TextureRenderElement;
use smithay::backend::renderer::element::{Id, Kind};
use smithay::backend::renderer::{ImportMem, Renderer};
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::utils::on_commit_buffer_handler;
use smithay::backend::renderer::Color32F;
use smithay::backend::winit::{self, WinitEvent};
use smithay::desktop::space::SpaceRenderElements;
use smithay::desktop::{Space, Window, WindowSurfaceType};
use smithay::input::keyboard::FilterResult;
use smithay::input::pointer::{ButtonEvent, MotionEvent};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::protocol::{wl_buffer, wl_seat};
use smithay::reexports::wayland_server::{Client, Display, ListeningSocket};
use smithay::reexports::winit::platform::pump_events::PumpStatus;
use smithay::utils::{Point, Logical, Serial, Transform, SERIAL_COUNTER};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    CompositorClientState, CompositorHandler, CompositorState,
};
use smithay::wayland::output::{OutputHandler, OutputManagerState};
// Brings Window::wl_surface() into scope.
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::selection::data_device::{
    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
};
use smithay::wayland::selection::SelectionHandler;
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::{
    delegate_compositor, delegate_data_device, delegate_output, delegate_seat, delegate_shm,
    delegate_xdg_shell,
};

mod dock;
mod shadow;
mod wallpaper;

// One element type for the whole frame. The damage tracker takes a single
// slice, and we need windows and the wallpaper in the same list so we control
// z-order — first element is topmost, so the wallpaper goes last.
smithay::backend::renderer::element::render_elements! {
    StarxElement<=GlesRenderer>;
    Space = SpaceRenderElements<GlesRenderer, WaylandSurfaceRenderElement<GlesRenderer>>,
    Wallpaper = TextureRenderElement<GlesTexture>,
}

/// Socket basename. The actual name is chosen at bind time from the first free
/// slot — a crashed run leaves its socket file behind, and hardcoding one name
/// means the next start fails with AlreadyInUse.
const SOCKET_BASE: &str = "starx";

/// DESIGN.md ground, #04120F.
const GROUND: Color32F = Color32F::new(0.016, 0.071, 0.059, 1.0);

const TERMINAL: &str = "foot";

/// linux/input-event-codes.h
const BTN_RIGHT: u32 = 0x111;

// X11 keysyms — stable values, safer than guessing at constant paths.
const SYM_RETURN: u32 = 0xff0d;
const SYM_Q: u32 = 0x0071;
const SYM_F: u32 = 0x0066;

/// Stable render-element id for a window's shadow.
///
/// Lives in the window's UserDataMap so it survives across frames — a fresh Id
/// each frame would make the damage tracker treat the shadow as new and redraw
/// the whole output every time.
struct ShadowId(Id);

/// Deferred so shortcut handling doesn't have to borrow state twice.
enum Action {
    Spawn,
    CloseFocused,
    ToggleMaximize,
    /// Launch dock::ITEMS[i].
    LaunchApp(usize),
    /// Focus and raise the i-th window in open order.
    FocusWindow(usize),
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
    seat: Seat<Self>,

    socket: String,
    space: Space<Window>,
    /// Windows in the order they opened — the dock's tile order.
    order: Vec<Window>,
    pointer_loc: Point<f64, Logical>,
    drag: Option<Drag>,
    pending: Vec<Action>,
    spawned: usize,
}

impl Starx {
    fn window_under(&self, point: Point<f64, Logical>) -> Option<(Window, Point<i32, Logical>)> {
        self.space
            .element_under(point)
            .map(|(w, loc)| (w.clone(), loc))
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

    fn spawn_terminal(&mut self) {
        self.spawn(TERMINAL);
    }

    /// Spawn a client against our socket. A missing binary is reported and
    /// otherwise ignored — an uninstalled launcher should not be fatal.
    fn spawn(&mut self, exec: &str) {
        match std::process::Command::new(exec)
            .env("WAYLAND_DISPLAY", &self.socket)
            .spawn()
        {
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

        // Windows need to hear about commits to track their own buffer state.
        if let Some(window) = self
            .space
            .elements()
            .find(|w| w.wl_surface().map(|s| *s == *surface).unwrap_or(false))
            .cloned()
        {
            window.on_commit();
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
        self.space.map_element(window.clone(), pos, true);
        self.order.push(window.clone());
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
            self.order.retain(|w| w != &window);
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

#[derive(Default)]
struct ClientState {
    compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _id: ClientId) {}
    fn disconnected(&self, _id: ClientId, _reason: DisconnectReason) {}
}

// -------------------------------------------------------------------- main

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if let Ok(filter) = tracing_subscriber::EnvFilter::try_from_default_env() {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    let mut display: Display<Starx> = Display::new()?;
    let dh = display.handle();

    let listener = ListeningSocket::bind_auto(SOCKET_BASE, 1..32)?;
    let socket = listener
        .socket_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| SOCKET_BASE.to_string());

    let mut seat_state = SeatState::new();
    let seat = seat_state.new_wl_seat(&dh, "starx");

    let mut state = Starx {
        compositor_state: CompositorState::new::<Starx>(&dh),
        xdg_shell_state: XdgShellState::new::<Starx>(&dh),
        shm_state: ShmState::new::<Starx>(&dh, vec![]),
        seat_state,
        data_device_state: DataDeviceState::new::<Starx>(&dh),
        _output_manager_state: OutputManagerState::new_with_xdg_output::<Starx>(&dh),
        seat,
        socket: socket.clone(),
        space: Space::default(),
        order: Vec::new(),
        pointer_loc: (0.0, 0.0).into(),
        drag: None,
        pending: Vec::new(),
        spawned: 0,
    };

    let (mut backend, mut winit_evt) = winit::init::<GlesRenderer>()?;

    let keyboard = state.seat.add_keyboard(Default::default(), 200, 25)?;
    let pointer = state.seat.add_pointer();

    // Clients refuse to map a window if no monitor is advertised.
    let output = Output::new(
        "starx-0".to_string(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "Starx".into(),
            model: "Virtual".into(),
        },
    );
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
    output.change_current_state(
        Some(mode),
        Some(Transform::Flipped180),
        Some(Scale::Integer(1)),
        Some((0, 0).into()),
    );
    output.set_preferred(mode);
    state.space.map_output(&output, (0, 0));

    // Uploaded once. Regenerating per frame would be pointless — it never
    // changes — and a stable Id keeps damage tracking from redrawing every frame.
    let wallpaper_id = Id::new();
    let dock_id = Id::new();
    let mut wallpaper: Option<(GlesTexture, i32, i32)> = None;
    let mut dock_tex: Option<(GlesTexture, i32, i32)> = None;
    // Cheap change-detector: regenerate the dock only when what it shows moves.
    let mut dock_sig = String::new();

    // Shadows are identical for identical window sizes, and windows rarely
    // resize, so generate on miss and keep them.
    let mut shadow_cache: HashMap<(i32, i32), GlesTexture> = HashMap::new();

    let mut damage_tracker = OutputDamageTracker::from_output(&output);

    println!("[starx] WAYLAND_DISPLAY={socket}  output {}x{}", mode.size.w, mode.size.h);
    println!(
        "[starx] Super+Return new terminal | Super+Q close | Super+F maximize\n\
         [starx] Super+left-drag move | Super+right-drag resize | click to focus"
    );
    state.spawn_terminal();

    let mut clients = Vec::new();
    let start = std::time::Instant::now();

    loop {
        let now = || start.elapsed().as_millis() as u32;

        let status = winit_evt.dispatch_new_events(|event| match event {
            WinitEvent::Resized { size, .. } => {
                let mode = Mode { size, refresh: 60_000 };
                output.change_current_state(Some(mode), None, None, None);
                output.set_preferred(mode);
            }

            WinitEvent::Input(InputEvent::Keyboard { event }) => {
                let serial = SERIAL_COUNTER.next_serial();
                let time = event.time_msec();
                let pressed = event.state() == KeyState::Pressed;

                keyboard.input::<(), _>(
                    &mut state,
                    event.key_code(),
                    event.state(),
                    serial,
                    time,
                    |state, modifiers, handle| {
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
                                SYM_F => {
                                    state.pending.push(Action::ToggleMaximize);
                                    return FilterResult::Intercept(());
                                }
                                _ => {}
                            }
                        }
                        FilterResult::Forward
                    },
                );
            }

            WinitEvent::Input(InputEvent::PointerMotionAbsolute { event }) => {
                // window_size() is physical; position_transformed wants logical.
                let size = backend.window_size().to_logical(1);
                let loc = event.position_transformed(size);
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

                let under = state.window_under(loc).and_then(|(w, wloc)| {
                    w.surface_under(loc - wloc.to_f64(), WindowSurfaceType::ALL)
                        .map(|(s, sloc)| (s, (wloc + sloc).to_f64()))
                });

                pointer.motion(
                    &mut state,
                    under,
                    &MotionEvent {
                        location: loc,
                        serial: SERIAL_COUNTER.next_serial(),
                        time: event.time_msec(),
                    },
                );
                pointer.frame(&mut state);
            }

            WinitEvent::Input(InputEvent::PointerButton { event }) => {
                let serial = SERIAL_COUNTER.next_serial();
                let button_state = event.state();
                let loc = state.pointer_loc;

                if button_state == smithay::backend::input::ButtonState::Pressed {
                    let modifiers_logo = keyboard.modifier_state().logo;

                    // The dock is composited above everything, so it must also
                    // claim clicks before any window does.
                    let osz = backend.window_size().to_logical(1);
                    let n = state.order.len();
                    let dw = dock::width(n);
                    let dx = ((osz.w - dw) / 2).max(0);
                    let dy = osz.h - dock::EDGE_GAP - dock::H;
                    if let Some(t) = dock::hit(loc.x - dx as f64, loc.y - dy as f64, n) {
                        state.pending.push(match t {
                            dock::Target::Launch(i) => Action::LaunchApp(i),
                            dock::Target::Window(i) => Action::FocusWindow(i),
                        });
                        return;
                    }

                    if let Some((window, wloc)) = state.window_under(loc) {
                        state.space.raise_element(&window, true);
                        if let Some(surface) = window.wl_surface() {
                            keyboard.set_focus(&mut state, Some(surface.into_owned()), serial);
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
                    &mut state,
                    &ButtonEvent {
                        button: event.button_code(),
                        state: button_state,
                        serial,
                        time: event.time_msec(),
                    },
                );
                pointer.frame(&mut state);
            }

            _ => {}
        });

        if let PumpStatus::Exit(_) = status {
            return Ok(());
        }

        // Shortcuts, run outside the keyboard closure to avoid double borrows.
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
                Action::LaunchApp(i) => {
                    if let Some(item) = dock::ITEMS.get(i) {
                        state.spawn(item.exec);
                    }
                }
                Action::FocusWindow(i) => {
                    if let Some(window) = state.order.get(i).cloned() {
                        state.space.raise_element(&window, true);
                        if let (Some(kb), Some(surface)) =
                            (state.seat.get_keyboard(), window.wl_surface())
                        {
                            let sf = surface.into_owned();
                            kb.set_focus(&mut state, Some(sf), SERIAL_COUNTER.next_serial());
                        }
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
                                    s.size = Some(mode.size.to_logical(1));
                                }
                                !on
                            });
                            toplevel.send_pending_configure();
                            if maximized {
                                state.space.map_element(window, (0, 0), true);
                            }
                        }
                    }
                }
            }
        }

        state.space.refresh();

        {
            let output_size = backend.window_size().to_logical(1);
            let (renderer, mut framebuffer) = backend.bind()?;

            let mut elements: Vec<StarxElement> = state
                .space
                .render_elements_for_output(renderer, &output, 1.0)
                .map(|v| v.into_iter().map(StarxElement::Space).collect())
                .unwrap_or_default();

            // Below the windows, above the wallpaper.
            for window in state.space.elements() {
                let Some(loc) = state.space.element_location(window) else { continue };
                let geo = window.geometry().size;
                if geo.w <= 0 || geo.h <= 0 {
                    continue;
                }

                let tex = match shadow_cache.get(&(geo.w, geo.h)) {
                    Some(t) => t.clone(),
                    None => {
                        let (buf, tw, th) = shadow::generate(geo.w, geo.h);
                        match renderer.import_memory(
                            &buf,
                            Fourcc::Argb8888,
                            (tw, th).into(),
                            false,
                        ) {
                            Ok(t) => {
                                shadow_cache.insert((geo.w, geo.h), t.clone());
                                t
                            }
                            Err(e) => {
                                eprintln!("[starx] shadow upload failed: {e:?}");
                                continue;
                            }
                        }
                    }
                };

                let id = window
                    .user_data()
                    .get_or_insert(|| ShadowId(Id::new()))
                    .0
                    .clone();

                elements.push(StarxElement::Wallpaper(
                    TextureRenderElement::from_static_texture(
                        id,
                        renderer.context_id(),
                        ((loc.x - shadow::PAD) as f64, (loc.y - shadow::PAD) as f64),
                        tex,
                        1,
                        Transform::Normal,
                        Some(1.0),
                        None,
                        Some((geo.w + shadow::PAD * 2, geo.h + shadow::PAD * 2).into()),
                        None,
                        Kind::Unspecified,
                    ),
                ));
            }

            // --- dock: topmost -------------------------------------------
            let focus = state.seat.get_keyboard().and_then(|k| k.current_focus());
            let win_flags: Vec<bool> = state
                .order
                .iter()
                .map(|w| {
                    w.wl_surface()
                        .zip(focus.as_ref())
                        .map(|(s, f)| *s == *f)
                        .unwrap_or(false)
                })
                .collect();
            let (clock, date) = dock::now();

            let sig = format!("{}|{:?}|{}|{}", win_flags.len(), win_flags, clock, date);
            if sig != dock_sig || dock_tex.is_none() {
                let ds = dock::State { windows: win_flags.clone(), clock, date };
                let (buf, dw, dh) = dock::generate(&ds);
                match renderer.import_memory(&buf, Fourcc::Argb8888, (dw, dh).into(), false) {
                    Ok(t) => {
                        dock_tex = Some((t, dw, dh));
                        dock_sig = sig;
                    }
                    Err(e) => eprintln!("[starx] dock upload failed: {e:?}"),
                }
            }
            if let Some((tex, dw, dh)) = dock_tex.clone() {
                let dx = ((output_size.w - dw) / 2).max(0);
                let dy = output_size.h - dock::EDGE_GAP - dh;
                elements.insert(
                    0,
                    StarxElement::Wallpaper(TextureRenderElement::from_static_texture(
                        dock_id.clone(),
                        renderer.context_id(),
                        (dx as f64, dy as f64),
                        tex,
                        1,
                        Transform::Normal,
                        Some(1.0),
                        None,
                        Some((dw, dh).into()),
                        None,
                        Kind::Unspecified,
                    )),
                );
            }

            // --- wallpaper: bottom ---------------------------------------
            let need_wp = wallpaper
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
                    Ok(t) => wallpaper = Some((t, output_size.w, output_size.h)),
                    Err(e) => eprintln!("[starx] wallpaper upload failed: {e:?}"),
                }
            }
            if let Some((tex, ww, wh)) = wallpaper.clone() {
                elements.push(StarxElement::Wallpaper(
                    TextureRenderElement::from_static_texture(
                        wallpaper_id.clone(),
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

            damage_tracker.render_output(renderer, &mut framebuffer, 0, &elements, GROUND)?;

            // Let every window draw its next frame. Skip this and clients render
            // once then freeze.
            let t = now();
            for window in state.space.elements() {
                window.send_frame(&output, std::time::Duration::from_millis(t as u64), None, |_, _| {
                    Some(output.clone())
                });
            }

            if let Some(stream) = listener.accept()? {
                clients.push(
                    display
                        .handle()
                        .insert_client(stream, Arc::new(ClientState::default()))?,
                );
            }

            display.dispatch_clients(&mut state)?;
            display.flush_clients()?;
        }

        backend.submit(None)?;
    }
}
