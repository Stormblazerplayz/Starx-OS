//! Run Starx on real hardware.
//!
//! The winit backend borrows someone else's window, which is fine for
//! development and useless on a machine that has no desktop yet. This one owns
//! the display: it takes a seat from libseat — which is what grants an ordinary
//! process the GPU and the input devices without running as root — opens the
//! primary DRM device, drives the first connected output at its preferred mode,
//! and reads input straight from libinput.
//!
//! It is the whole difference between an ISO that boots to a console and one
//! that boots to a desktop.

use std::sync::Arc;
use std::time::{Duration, Instant};

use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::allocator::Fourcc;
use smithay::backend::drm::compositor::{DrmCompositor, FrameFlags, PrimaryPlaneElement};
use smithay::backend::drm::exporter::gbm::GbmFramebufferExporter;
use smithay::backend::drm::{DrmDevice, DrmDeviceFd, DrmEvent};
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::libinput::{LibinputInputBackend, LibinputSessionInterface};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::gles::{GlesRenderbuffer, GlesRenderer};
use smithay::backend::renderer::{Bind, ExportMem, Offscreen, Renderer as _};
use smithay::backend::session::libseat::LibSeatSession;
use smithay::backend::session::{Event as SessionEvent, Session as _};
use smithay::backend::udev::{self, UdevBackend, UdevEvent};
use smithay::desktop::utils::send_frames_surface_tree;
use smithay::desktop::layer_map_for_output;
use smithay::output::{Mode as OutputMode, Output, Scale};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{EventLoop, Interest, Mode as CalloopMode, PostAction};
use smithay::reexports::drm::control::{
    connector, crtc, Device as _, Mode as DrmMode, ModeTypeFlags,
};
use smithay::reexports::input::Libinput;
use smithay::reexports::rustix::fs::OFlags;
use smithay::reexports::wayland_server::{Display, ListeningSocket};
use smithay::utils::{DeviceFd, Rectangle, Transform};

use crate::scene_animating;
use crate::{
    apply_actions, build_elements, handle_input, new_session, write_shot, ClientState,
    RenderCache, Starx, StarxElement, GROUND,
};

/// The concrete compositor for a GBM-backed GPU, which is every GPU that
/// matters here — including the virtio and QXL devices a VM presents.
type Compositor =
    DrmCompositor<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, (), DrmDeviceFd>;

/// Which hardware planes a frame may be realized with.
///
/// None of them.
///
/// Assigning an element to an overlay or underlay plane makes the compositor
/// punch a hole in the primary plane -- it clears that rectangle so the
/// plane's own content shows through. On this hardware the plane does not
/// then present it, and the hole is what reaches the screen: a rectangle of
/// the clear colour where the bar should be. Measured through VirtualBox's
/// own framebuffer, 31 frames in 40 had one; with plane scanout off, none in
/// 20 did.
///
/// The cursor plane is no better in kind, only in degree: keeping just that
/// one still left holes in 5 frames of 24. Every plane off is the only
/// setting measured at zero. It costs a composite whenever the pointer
/// moves, since the cursor then lives on the primary plane like everything
/// else.
const PLANES: FrameFlags = FrameFlags::empty();

/// How often a frame may be drawn.
///
/// The event loop waits up to 16ms for something to happen, but `dispatch`
/// returns the moment a client commits -- so with a client that commits in
/// answer to a frame callback, "up to 16ms" is nearer to no wait at all. The
/// loop then rendered again, sent another round of frame callbacks, and the
/// shell answered them: two processes at the top of `top`, drawing a desktop
/// that was not changing.
///
/// Measured on the image of 2026-08-31, with nothing on screen moving: the
/// compositor spent half a core and the shell three fifths of one. Under a
/// moving pointer the compositor reached a whole core, and a compositor with
/// no headroom is a compositor that misses frames -- which is what a
/// flickering desktop is.
///
/// Sixty a second is not a target here, it is a ceiling: nothing on this
/// desktop is drawn faster than the screen shows it, and a frame callback is
/// a client's cue to draw, so handing them out faster than this only asks
/// clients to do work that will never be seen.
/// How long the screen may go without a frame reaching it.
///
/// The backstop under the `dirty` gate in the loop below. Everything that
/// changes the picture is meant to set that flag; if one is ever missed, this
/// bounds the result to a frame this stale rather than a desktop that stops
/// updating.
///
/// Measured from the last frame that was actually *flipped*, not the last one
/// drawn. Timed off drawing, it fires between real changes on a perfectly
/// healthy desktop, and each firing is one more call than there was a
/// submission -- which is the exact thing the gate exists to prevent. Timed off
/// flipping, a desktop that is updating at all never reaches it.
const SETTLE: Duration = Duration::from_secs(2);

const FRAME: Duration = Duration::from_millis(16);

/// Whether to print a frame-rate line each second: STARX_FPS=1.
fn fps_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("STARX_FPS").map(|v| v != "0").unwrap_or(false))
}

// Why this backend waits for the renderer before it flips, and what it cost to
// find out. The fault, and every wrong turn taken at it, is written down here
// so the next person does not walk the same road.
//
// The symptom: on an idle desktop with nothing touching the mouse, the bar was
// absent from 42% of frames -- not damaged, absent, with the wallpaper drawn
// cleanly through where it should have been, and the cursor gone from the same
// frames. Measured through VirtualBox's framebuffer and confirmed against a
// second, independent instrument (Windows `PrintWindow` on the VM's own
// window, which reads what the host is presenting). Seventy paired captures,
// zero disagreements: the screen really did that.
//
// The cause: nothing was drawing it wrong. Those frames were being *shown too
// early*. `RenderFrameResult::needs_sync` is smithay saying it cannot hand the
// render fence to KMS, so nothing downstream waits on our behalf -- and there
// is no GPU in this guest, it rasterises on the CPU with llvmpipe. A page flip
// queued the moment the draw calls are issued scans out whatever the buffer
// held before, which is an old frame. Waiting on the sync point first is the
// whole fix: 0 of 300 frames idle and 0 of 60 under 60Hz pointer motion.
//
// What it was NOT, each of which cost a build and a measurement:
//
//   * The bar leaving the scene. The element count goes 0 -> 2 -> 3 as the
//     desktop and bar come up and never moves again.
//   * The shell under-reporting damage. It damages its whole surface on every
//     redraw.
//   * The damage history being too short. It genuinely is -- smithay pushes one
//     entry per `render_frame` CALL but indexes it by the slot's age, which
//     counts SUBMISSIONS, and this backend was calling 57 times a second while
//     submitting 4. Fixing that ratio (see the gate in the loop below) took the
//     fault from 42% to about 6% and was worth doing for its own sake, but it
//     was never the cause; the last 6% only went when the flip started waiting.
//
// And one thing that must not be tried again: `reset_buffer_ages`, to force a
// full redraw, puts a **black screen** up on this driver. Reproducibly, on two
// separate builds, while still reporting `drawn=4 flipped=4 empty=0`.
// Damaging the whole output by giving the wallpaper a fresh Id each frame does
// work and did mask the fault down to ~6%, but it is a full redraw every frame
// and, with the wait in place, buys nothing. It was removed.

struct Data {
    starx: Starx,
    display: Display<Starx>,
    listener: ListeningSocket,
    output: Output,
    renderer: GlesRenderer,
    compositor: Compositor,
    cache: RenderCache,
    start: Instant,

    /// Kept past startup so the display can be built again when it changes.
    ///
    /// A mode is not a property that can be edited in place: the surface, the
    /// `DrmCompositor` over it and all of its damage tracking are built around
    /// one, so the answer to a new mode is a new set of them.
    drm: DrmDevice,
    gbm: GbmDevice<DrmDeviceFd>,
    /// What the screen is set to now, so an event that changes nothing can be
    /// ignored. udev sends a change for anything about the device, and
    /// rebuilding the pipeline for each would blank the screen every time some
    /// unrelated property was touched.
    mode: DrmMode,

    /// When the last frame was drawn. A flip in flight throttles this loop to
    /// the refresh rate on its own, but only while frames are being flipped:
    /// an unchanged scene renders to an empty frame, queues nothing, and so
    /// arrives back here with nothing to wait for. This is the wait for that
    /// case.
    last_render: Instant,
    /// Frames drawn, flipped and skipped since the last summary, and when
    /// that was. Printed once a second rather than per frame: the question
    /// "is it drawing at all, and is any of it reaching the screen" needs a
    /// rate, and a line per frame is sixty lines a second into the journal --
    /// which is itself enough to change what is being measured.
    drawn: u32,
    flipped: u32,
    empty: u32,
    /// Where a frame's time goes, summed over the second (STARX_FPS=1 prints
    /// the average): building the element list, handing it to the renderer, and
    /// waiting for the software rasteriser to finish what it was handed. On a
    /// machine with no GPU the third is the real cost of a frame, and it is
    /// invisible to anything that only times the first two.
    t_build: Duration,
    t_render: Duration,
    t_wait: Duration,
    last_stat: Instant,
    /// How many elements the last frame was built from, so a change can be
    /// reported. Which of two faults is in play when the bar goes missing --
    /// the element leaving the scene, or the scene being drawn into a buffer
    /// that does not hold the rest of it -- is not something the picture can
    /// answer, and they need opposite fixes. On an idle desktop this should
    /// settle and then never move again.
    last_elements: usize,
    /// When a frame last reached the screen; see [`SETTLE`].
    last_flip: Instant,
    /// When the SETTLE backstop last drew, whether or not anything came of it.
    ///
    /// Without this the backstop spins. It fires when no frame has *flipped*
    /// for SETTLE, and an empty frame does not flip -- so once it starts
    /// firing on a scene with nothing to submit, it fires again on the very
    /// next tick, and keeps firing at the frame rate forever.
    ///
    /// On an ordinary desktop that never happens, and the reason is the clock
    /// in the bar: it redraws every second, which flips, which keeps
    /// `last_flip` fresh. Take the clock away and the spin appears -- which is
    /// exactly what blanking does, since a dark screen hands out no frame
    /// callbacks and the shell stops drawing. Measured on waking: 1841 CPU
    /// ticks in ten seconds against a baseline of 7.
    last_backstop: Instant,
    /// When clients were last told they may draw. Paced separately from
    /// rendering, because they have to keep being told either way.
    last_frames: Instant,
    /// A page flip is in flight. Rendering again before the VBlank arrives
    /// would either be rejected or throw away work that was never shown.
    awaiting_flip: bool,
    /// Cleared when the session is handed to another VT. While false we own
    /// neither the GPU nor the screen, and must not touch either.
    active: bool,
    running: bool,

    /// The connector being driven, kept so its DPMS property can be set.
    conn: connector::Handle,
    /// When somebody last touched the keyboard or the mouse.
    last_input: Instant,
    /// Whether the screen has been switched off.
    ///
    /// Tracked rather than asked, because reading the property back costs an
    /// ioctl per frame to answer a question that only changes when we change
    /// it. Reset on session activate: a VT switch hands the display back in
    /// whatever state the other session left it.
    blanked: bool,
    /// When the idle timer asked for a lock, if it has.
    ///
    /// Cleared by input, alongside the blanking. Without it every frame of an
    /// idle screen would send another request; and the time is kept rather
    /// than a flag so that blanking can wait for the lock and still give up.
    idle_asked: Option<Instant>,
    /// Whether the desktop's first frame has been drawn, which is the moment its
    /// reveal out of black starts. Stamped at construction the clock would have
    /// run for however long the display took to come up -- a second or two on a
    /// slow machine -- and the fade would be over before anybody saw it.
    revealed: bool,

    /// The CRTC being driven, kept so the screen can be asked what it shows.
    crtc: crtc::Handle,
    /// Framebuffers this compositor has seen on that CRTC after its own
    /// flips: the swapchain, a handful at most.
    ///
    /// The scanout check (`check_scanout`) exists because of Starx Lite on
    /// simpledrm. When the desktop is restarted after a crash, the kernel's
    /// text console briefly owns the screen in between, and once in seven
    /// test restarts the new desktop drew and flipped happily while the screen
    /// went on showing the console: nothing on the desktop's side reported a
    /// fault, and nothing would have put it right short of a reboot.
    our_fbs: Vec<smithay::reexports::drm::control::framebuffer::Handle>,
    last_scanout_check: Instant,
    /// Whether the one full commit after startup (see `check_scanout`) has
    /// been made.
    settled_once: bool,
}

/// How often the screen is asked whether it is showing this desktop.
const SCANOUT_CHECK: Duration = Duration::from_secs(3);
/// How long after the first flip to force one full commit.
const SETTLE_ONCE: Duration = Duration::from_secs(2);

/// How long the machine sits untouched before the screen goes off.
///
/// Long enough not to interrupt somebody reading, short enough to be the
/// reason a laptop lid is worth closing. Ten minutes is what most desktops
/// default to and there is no reason to be clever about it.
const BLANK_AFTER: Duration = Duration::from_secs(600);
/// How long the idle timer waits for the screen to lock before blanking it
/// anyway. Long enough for a shell that is working, short enough that a dead
/// one does not leave the panel lit all night.
const LOCK_GRACE: Duration = Duration::from_secs(5);

/// Choose the connector, CRTC and mode to drive.
///
/// A function rather than a stretch of `run`, because the display is now
/// chosen twice: once at startup and again whenever one changes under us. Two
/// copies of this would be two sets of rules for what "the screen" means, and
/// they would drift -- the connector picked at boot and the connector picked
/// after a hotplug have to be the same connector.
fn pick_display(
    drm: &DrmDevice,
) -> Result<(connector::Info, crtc::Handle, DrmMode), Box<dyn std::error::Error>> {
    let resources = drm.resource_handles()?;
    // `true` forces a fresh probe rather than trusting what the kernel last
    // cached for this connector. At startup the distinction does not arise; on
    // a hotplug the cache is the stale thing being asked about.
    let connector = resources
        .connectors()
        .iter()
        .filter_map(|handle| drm.get_connector(*handle, true).ok())
        .find(|c| c.state() == connector::State::Connected)
        .ok_or("no display is connected")?;

    // The preferred mode is the panel's native resolution. Anything else is a
    // scaled guess, so only fall back if the display does not name one.
    let mode = *connector
        .modes()
        .iter()
        .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
        .or_else(|| connector.modes().first())
        .ok_or("the display reports no modes")?;

    // A connector reaches the screen through a CRTC. Prefer whichever one the
    // firmware already wired up, so the mode set is a no-op where possible.
    let crtc = connector
        .current_encoder()
        .and_then(|e| drm.get_encoder(e).ok())
        .and_then(|e| e.crtc())
        .or_else(|| {
            connector
                .encoders()
                .iter()
                .filter_map(|h| drm.get_encoder(*h).ok())
                .flat_map(|e| resources.filter_crtcs(e.possible_crtcs()))
                .next()
        })
        .ok_or("no CRTC is available for this display")?;

    Ok((connector, crtc, mode))
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    // Startup is timed, and the marks are printed rather than kept for a
    // debug build. Two thirds of this function is spent in three calls that
    // print nothing on their own, and the only way anyone found out which of
    // the three it was, was by bisecting the journal against a stopwatch on
    // the host. `journalctl -t starx` now answers it directly.
    //
    // Wall clock, not CPU: the interesting cost here is waiting -- on logind,
    // on a DRM device, on Mesa opening a driver off a compressed squashfs.
    let boot = Instant::now();
    let mark = |what: &str| println!("[starx] {what} at {:?}", boot.elapsed());

    // --- the Wayland side, before anything touches the GPU -----------------
    //
    // First, because nothing here needs a GPU and the shell does not either:
    // it is an ordinary Wayland client, and its first second goes on exec,
    // dynamic linking and its own startup. Creating the socket here and
    // launching it against that lets all of it happen while this thread is
    // taking a seat, opening the DRM device and bringing up llvmpipe -- which
    // is 1.6 seconds on this hardware, and used to be 1.6 seconds with nothing
    // else on the machine to do.
    //
    // The shell cannot see a half-built compositor. Its socket is not
    // serviced until the event loop starts, at the bottom of this function, so
    // the client blocks on its first roundtrip until every global exists.
    let crate::Session {
        display,
        mut state,
        listener,
        output,
    } = new_session()?;
    let dh = display.handle();
    println!("[starx] WAYLAND_DISPLAY={}", state.socket);
    state.spawn_bar();
    mark("shell launched");

    // A seat is the bundle of "this display and these input devices". Asking
    // for one is what lets this run unprivileged; without it the DRM ioctls
    // below need root and the input devices are unreadable.
    let (mut session, session_notifier) = LibSeatSession::new()?;
    let seat_name = session.seat();

    let gpu = udev::primary_gpu(&seat_name)?
        .or_else(|| {
            udev::all_gpus(&seat_name)
                .ok()
                .and_then(|gpus| gpus.into_iter().next())
        })
        .ok_or("no GPU on this seat")?;
    println!("[starx] seat {seat_name}, gpu {}", gpu.display());
    mark("seat taken");

    // Opened through the session rather than directly: on a VT switch the
    // session revokes and restores this fd for us.
    let fd = session.open(
        &gpu,
        OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
    )?;
    let fd = DrmDeviceFd::new(DeviceFd::from(fd));

    mark("gpu opened");

    let (mut drm, drm_notifier) = DrmDevice::new(fd.clone(), true)?;
    mark("drm device up");
    let gbm = GbmDevice::new(fd.clone())?;
    mark("gbm device up");

    let egl = unsafe { EGLDisplay::new(gbm.clone())? };
    let context = EGLContext::new(&egl)?;
    let renderer = unsafe { GlesRenderer::new(context)? };
    mark("renderer up");

    // --- pick a screen -----------------------------------------------------
    let (conn, crtc, mode) = pick_display(&drm)?;
    let (width, height) = mode.size();
    println!(
        "[starx] {:?} {}x{}@{}",
        conn.interface(),
        width,
        height,
        mode.vrefresh()
    );

    let surface = drm.create_surface(crtc, mode, &[conn.handle()])?;

    // --- the output, now that there is a mode to describe ------------------
    let wl_mode = OutputMode {
        size: (width as i32, height as i32).into(),
        // DRM reports whole Hz; Wayland wants millihertz.
        refresh: mode.vrefresh() as i32 * 1000,
    };
    // Normal, unlike the winit path. That backend renders into an EGL window
    // surface whose origin is bottom-left; DrmCompositor hands the renderer a
    // dmabuf that is already the right way up. STARX_TRANSFORM stays as an
    // escape hatch for a panel that is genuinely mounted rotated.
    let transform = match std::env::var("STARX_TRANSFORM").as_deref() {
        Ok("180") => Transform::_180,
        Ok("flipped180") => Transform::Flipped180,
        Ok("flipped") => Transform::Flipped,
        _ => Transform::Normal,
    };
    output.change_current_state(
        Some(wl_mode),
        Some(transform),
        Some(Scale::Integer(1)),
        Some((0, 0).into()),
    );
    output.set_preferred(wl_mode);
    state.space.map_output(&output, (0, 0));
    let _output_global = output.create_global::<Starx>(&dh);

    // The seat keeps these; the input handler fetches them per event, which is
    // what keeps the borrow checker out of the input path entirely.
    state.seat.add_keyboard(Default::default(), 200, 25)?;
    state.seat.add_pointer();
    // Start the pointer somewhere visible rather than in the corner.
    state.pointer_loc = (width as f64 / 2.0, height as f64 / 2.0).into();
    // This backend owns the display, so ending the session means the machine
    // powers off rather than a window closing.
    state.nested = false;
    state.context_id = Some(renderer.context_id());

    // --- the display pipeline ----------------------------------------------
    let allocator = GbmAllocator::new(
        gbm.clone(),
        GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
    );
    let render_formats = renderer.egl_context().dmabuf_render_formats().clone();
    let compositor = DrmCompositor::new(
        &output,
        surface,
        None,
        allocator,
        GbmFramebufferExporter::new(gbm.clone(), None),
        [Fourcc::Abgr8888, Fourcc::Argb8888, Fourcc::Xrgb8888],
        render_formats,
        drm.cursor_size(),
        Some(gbm.clone()),
    )?;

    println!("[starx] output {width}x{height}");
    mark("display configured");
    // No terminal at startup. That was here from when the desktop had nothing
    // else in it and an empty screen looked like a failure to launch; there is
    // a bar, a menu and a settings panel now, so an empty desktop is just an
    // empty desktop. Super+Return, or the first tile in the bar.

    // What this connector can do, so the control socket can answer `mode` and
    // refuse a size the display does not have. Published here as well as in
    // `reconfigure`: without it a session that never sees a hotplug -- which is
    // every session on a VM -- would report an empty list for its whole life.
    let mut state = state;
    state.modes = conn
        .modes()
        .iter()
        .map(|m| {
            let (w, h) = m.size();
            (w, h, m.vrefresh())
        })
        .collect();

    let mut data = Data {
        starx: state,
        display,
        listener,
        output,
        renderer,
        compositor,
        cache: RenderCache::default(),
        start: Instant::now(),
        drm,
        gbm,
        mode,
        last_render: Instant::now(),
        last_flip: Instant::now(),
        last_backstop: Instant::now(),
        last_frames: Instant::now(),
        conn: conn.handle(),
        last_input: Instant::now(),
        blanked: false,
        idle_asked: None,
        revealed: false,
        drawn: 0,
        flipped: 0,
        empty: 0,
        t_build: Duration::ZERO,
        t_render: Duration::ZERO,
        t_wait: Duration::ZERO,
        last_stat: Instant::now(),
        last_elements: 0,
        awaiting_flip: false,
        active: true,
        running: true,
        crtc,
        our_fbs: Vec::new(),
        last_scanout_check: Instant::now(),
        settled_once: false,
    };

    // --- events -------------------------------------------------------------
    let mut event_loop: EventLoop<Data> = EventLoop::try_new()?;
    let handle = event_loop.handle();

    // The GPU tells us when the flip it was given actually reached the screen.
    // Until then there is nothing useful to draw.
    handle.insert_source(drm_notifier, |event, _, data| match event {
        DrmEvent::VBlank(_) => {
            data.awaiting_flip = false;
            if let Err(e) = data.compositor.frame_submitted() {
                eprintln!("[starx] frame_submitted: {e}");
            }
            data.note_scanout();
        }
        DrmEvent::Error(e) => eprintln!("[starx] drm: {e}"),
    })?;

    let mut libinput = Libinput::new_with_udev(LibinputSessionInterface::from(session.clone()));
    libinput
        .udev_assign_seat(&seat_name)
        .map_err(|_| "libinput could not take the seat")?;
    handle.insert_source(LibinputInputBackend::new(libinput), |event, _, data| {
        // Any event at all, before it is looked at: the first keystroke after
        // the screen has gone off should light it up rather than be typed into
        // a dark machine. It is still delivered -- waking is not a mode the
        // desktop is in, so there is no keystroke to swallow.
        data.last_input = Instant::now();
        // Somebody is here, so the next idle period gets to ask for a lock of
        // its own. Not "unlock": input while locked is a password being typed,
        // and the screen stays up until the password is right.
        data.idle_asked = None;
        if data.blanked {
            data.set_blank(false);
        }
        let size = data
            .output
            .current_mode()
            .map(|m| m.size.to_logical(1))
            .unwrap_or_default();
        let keyboard = data.starx.seat.get_keyboard();
        let pointer = data.starx.seat.get_pointer();
        if let (Some(keyboard), Some(pointer)) = (keyboard, pointer) {
            handle_input(&mut data.starx, &keyboard, &pointer, size, event);
        }
    })?;

    // A VT switch takes the GPU away and gives it back. Drawing in between is
    // an error at best and someone else's screen at worst.
    handle.insert_source(session_notifier, |event, _, data| match event {
        SessionEvent::PauseSession => {
            data.active = false;
            data.awaiting_flip = false;
        }
        SessionEvent::ActivateSession => {
            data.active = true;
            data.awaiting_flip = false;
            // The other session left the display in whatever state it liked,
            // and coming back to a VT is somebody being at the machine.
            data.blanked = false;
            data.last_input = Instant::now();
            if let Err(e) = data.compositor.reset_state() {
                eprintln!("[starx] could not restore the display: {e}");
            }
            // A display can change while the session is somebody else's, and
            // the udev event for it arrives when we cannot act on it.
            data.reconfigure();
        }
    })?;

    // A display that changes under us. The kernel notices and udev broadcasts
    // it; until now nothing here was listening, so a screen that changed mode
    // went on being driven at the old one -- which on a VM is what resizing
    // the VM's window looks like from the inside.
    //
    // Filtered by device number rather than acted on blind: a machine with two
    // cards would otherwise rebuild this display every time the other one
    // reported anything.
    let gpu_id = fd.dev_id()?;
    handle.insert_source(
        UdevBackend::new(&seat_name)?,
        move |event, _, data: &mut Data| {
            let id = match event {
                UdevEvent::Changed { device_id } => device_id,
                UdevEvent::Added { device_id, .. } => device_id,
                UdevEvent::Removed { .. } => return,
            };
            if id == gpu_id {
                data.reconfigure();
            }
        },
    )?;

    let poll_fd = data.display.backend().poll_fd().try_clone_to_owned()?;
    handle.insert_source(
        Generic::new(poll_fd, Interest::READ, CalloopMode::Level),
        |_, _, data: &mut Data| {
            if let Err(e) = data.display.dispatch_clients(&mut data.starx) {
                eprintln!("[starx] client dispatch: {e}");
            }
            Ok::<_, std::io::Error>(PostAction::Continue)
        },
    )?;

    // Everything is listening now, so ask once what the screen actually is.
    //
    // The mode was chosen near the top of this function and the udev source
    // that notices it changing was inserted a hundred and sixty lines later.
    // A display change arriving in between fires a uevent with nobody on the
    // other end of it, and there is no second event -- nothing changes again,
    // so the compositor draws the size it picked at startup for the rest of
    // the session. Re-probing here costs one ioctl and closes the window: if
    // the mode is still what it was, `reconfigure` compares and returns.
    //
    // Honesty about what this is and is not. The hole is real and visible in
    // the ordering above; what has *not* been shown is that anything falls
    // into it. `scripts/startup-size-check.py --sweep 4-14` fires a single
    // mode hint at each of eleven delays across startup, one boot apiece, and
    // with this line commented out all eleven still came up correct. The
    // window is about a tenth of a second wide and nothing aimed at it landed.
    //
    // It stays because it is a guard, not a fix for a reproduced fault: one
    // probe, compared before it acts, on a path that runs once per session.
    // The alternative is a class of bug with no second chance -- a display
    // change is not repeated, so one missed is missed for the session -- and
    // the cost of being wrong in this direction is nothing.
    data.reconfigure();

    while data.running {
        if let Err(e) = event_loop.dispatch(Some(data.next_wake()), &mut data) {
            eprintln!("[starx] event loop: {e}");
            break;
        }
        data.tick();
        data.check_scanout();
        // Asked for over the control socket. Taken before the idle check so a
        // `wake` cannot be undone in the same pass by a timeout that has not
        // seen any input.
        if let Some(off) = data.starx.blank_request.take() {
            data.last_input = Instant::now();
            data.set_blank(off);
        }
        // Asked for over the control socket, and taken here for the same
        // reason: only this loop owns a connector to set a mode on.
        if let Some(want) = data.starx.mode_request.take() {
            data.last_input = Instant::now();
            data.set_mode(want);
        }
        data.check_idle();
    }

    Ok(())
}

impl Data {
    /// Turn the screen off, or back on.
    ///
    /// Through the connector's DPMS property, set directly. Smithay 0.7 has no
    /// API for this and there is no need for one: it is a single property with
    /// four documented values, of which two are interesting -- 0 is on and 3 is
    /// off. Standby and suspend are for CRTs.
    ///
    /// The property is looked up by name each time rather than cached. This
    /// runs twice per idle period, not per frame, and a cached handle would
    /// have to be invalidated when the display changes underneath -- which is
    /// exactly the sort of bookkeeping that goes wrong quietly. A failure is
    /// reported and otherwise ignored: a screen that will not switch off is a
    /// disappointment, and a compositor that gives up over one is a fault.
    fn set_blank(&mut self, off: bool) {
        if !self.active {
            return;
        }
        let Ok(props) = self.drm.get_properties(self.conn) else {
            return;
        };
        for (handle, _) in props {
            let Ok(info) = self.drm.get_property(handle) else { continue };
            if info.name().to_str() != Ok("DPMS") {
                continue;
            }
            let value = if off { 3 } else { 0 };
            match self.drm.set_property(self.conn, handle, value) {
                Ok(()) => {
                    self.blanked = off;
                    println!("[starx] screen {}", if off { "off" } else { "on" });
                    // Coming back: the shell was not listening while the screen
                    // was off, so it is told where things stand -- shortly, not
                    // now; see `resync_shell`.
                    if !off {
                        self.starx.resync_at = Some(Instant::now() + Duration::from_millis(250));
                    }
                }
                Err(e) => eprintln!("[starx] could not switch the screen: {e}"),
            }
            // Whatever came of it, this was the property.
            return;
        }
    }

    /// Switch the screen off once the machine has been left alone.
    ///
    /// Called from the loop rather than driven by a timer: the loop already
    /// wakes at least every SETTLE, so a timer would be a second mechanism for
    /// something the existing one answers, and an idle screen is not a deadline
    /// worth being precise about.
    fn check_idle(&mut self) {
        if !self.active {
            return;
        }
        if self.last_input.elapsed() < BLANK_AFTER {
            return;
        }
        // Lock first, then blank. The other order puts the screen out and
        // leaves the desktop underneath it, so the machine looks asleep and
        // wakes straight into the session -- which is exactly the state this
        // is meant to prevent, dressed up to look safe.
        //
        // Asked for once per idle period, not once per frame: `Action::Lock`
        // is a request to the shell, and repeating it every frame while the
        // screen sits idle would be a stream of datagrams to no purpose.
        //
        // Unless there is nothing to ask for. A machine with no password
        // cannot lock -- `Action::Lock` would refuse -- and asking anyway
        // would mean sitting through the grace period below before blanking,
        // every ten minutes, for ever. It still blanks: an unattended screen
        // should go dark whether or not it can be locked. The live image is
        // exactly this case, and it is the common one.
        let can_lock = self.starx.lockable.load(std::sync::atomic::Ordering::Relaxed)
            != crate::LOCKABLE_NO;
        if can_lock && self.starx.lock.is_none() && self.idle_asked.is_none() {
            self.idle_asked = Some(Instant::now());
            self.starx.pending.push(crate::Action::Lock);
        }

        // And *wait* for the lock before blanking, which is the part that is
        // not obvious. Blanking withholds frame callbacks -- deliberately, it
        // is what makes an idle machine cost nothing -- and the shell is a
        // Wayland client asleep in `blocking_dispatch`. The lock request
        // travels over the control socket, which is not a Wayland event and
        // does not wake it; the frame callback is what wakes it, and blanking
        // is what stops those. Blank first and the request is never read: the
        // screen goes dark with the desktop still under it, and the machine
        // wakes straight into the session.
        //
        // The grace period is the other half. A shell that has died, or one
        // the compositor cannot reach, must not leave the screen lit for ever
        // -- that is a panel burning in on an unattended machine. So it blanks
        // anyway after a few seconds, and says so, because a screen that went
        // dark unlocked is worth a line in the journal.
        if can_lock && self.starx.lock.is_none() {
            let waited = self
                .idle_asked
                .map(|t| t.elapsed() >= LOCK_GRACE)
                .unwrap_or(true);
            if !waited {
                return;
            }
            if !self.blanked {
                eprintln!("[starx] idle: the screen would not lock; blanking unlocked");
            }
        }
        if !self.blanked {
            self.set_blank(true);
        }
    }

    /// Drive the screen at the mode it is now, rather than the one it had.
    ///
    /// Reached from a udev change event and from coming back off a VT switch.
    /// Both are "the display may not be what it was"; neither says what
    /// changed, so this re-probes and compares rather than trusting the event.
    fn reconfigure(&mut self) {
        // While the session is paused we own neither the GPU nor the screen.
        // Nothing is lost by skipping: ActivateSession calls this again.
        if !self.active {
            return;
        }

        let (conn, crtc, mode) = match pick_display(&self.drm) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[starx] display changed and no screen came back: {e}");
                return;
            }
        };

        // The connector's own list, published so the control socket can answer
        // what the display can do and refuse what it cannot. Republished on
        // every reconfigure, because a different display has a different list.
        self.starx.modes = conn
            .modes()
            .iter()
            .map(|m| {
                let (w, h) = m.size();
                (w, h, m.vrefresh())
            })
            .collect();

        // The common case by far. udev reports a change for any property of
        // the device, and tearing the pipeline down for each would blank the
        // screen every time something unrelated to size was touched.
        if mode.size() == self.mode.size() && mode.vrefresh() == self.mode.vrefresh() {
            return;
        }

        self.rebuild_at(conn, crtc, mode);
    }

    /// Somebody asked for a resolution. Give them one the display has.
    ///
    /// The nearest match rather than the exact one asked for: the socket has
    /// already refused a size the connector does not list, so what is left is
    /// choosing between the refresh rates a size may come in. Highest wins when
    /// the caller did not say, which is what a person picking "1024 x 768" out
    /// of a list means.
    fn set_mode(&mut self, want: (u16, u16, Option<u32>)) {
        if !self.active {
            eprintln!("[starx] not this session's screen to set");
            return;
        }
        let (conn, crtc, _) = match pick_display(&self.drm) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[starx] cannot set a mode: {e}");
                return;
            }
        };
        let (w, h, hz) = want;
        let mut best: Option<DrmMode> = None;
        for m in conn.modes() {
            if m.size() != (w, h) {
                continue;
            }
            if let Some(hz) = hz {
                if m.vrefresh() != hz {
                    continue;
                }
            }
            if best.map(|b| m.vrefresh() > b.vrefresh()).unwrap_or(true) {
                best = Some(*m);
            }
        }
        let Some(mode) = best else {
            eprintln!("[starx] the display does not offer {w}x{h}");
            return;
        };
        if mode.size() == self.mode.size() && mode.vrefresh() == self.mode.vrefresh() {
            println!("[starx] display is already {w}x{h}");
            return;
        }
        self.rebuild_at(conn, crtc, mode);
    }

    /// Tear the display pipeline down and build it again at `mode`.
    ///
    /// One path for both reasons a mode changes -- a display swapped under us,
    /// and somebody asking for a different resolution -- because they need
    /// exactly the same work done afterwards: a new surface, a new swapchain, a
    /// new compositor, every cached render element thrown away because it was
    /// built against the old size, and the shell and the windows told.
    fn rebuild_at(&mut self, conn: connector::Info, crtc: crtc::Handle, mode: DrmMode) {
        let (w, h) = mode.size();
        let surface = match self.drm.create_surface(crtc, mode, &[conn.handle()]) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[starx] could not set {w}x{h}: {e}");
                return;
            }
        };
        let allocator = GbmAllocator::new(
            self.gbm.clone(),
            GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
        );
        let render_formats = self.renderer.egl_context().dmabuf_render_formats().clone();
        let compositor = match DrmCompositor::new(
            &self.output,
            surface,
            None,
            allocator,
            GbmFramebufferExporter::new(self.gbm.clone(), None),
            [Fourcc::Abgr8888, Fourcc::Argb8888, Fourcc::Xrgb8888],
            render_formats,
            self.drm.cursor_size(),
            Some(self.gbm.clone()),
        ) {
            Ok(c) => c,
            // The old compositor is still in place and still drives the old
            // mode, so a failure here leaves a working screen at the wrong
            // size rather than no screen at all.
            Err(e) => {
                eprintln!("[starx] could not rebuild the display at {w}x{h}: {e}");
                return;
            }
        };

        let wl_mode = OutputMode {
            size: (w as i32, h as i32).into(),
            refresh: mode.vrefresh() as i32 * 1000,
        };
        self.output.change_current_state(Some(wl_mode), None, None, None);
        self.output.set_preferred(wl_mode);

        self.compositor = compositor;
        self.mode = mode;
        // A new swapchain has new framebuffers, and maybe a new CRTC.
        self.crtc = crtc;
        self.our_fbs.clear();
        // Whatever flip was in flight belonged to a surface that no longer
        // exists, and its VBlank is never coming.
        self.awaiting_flip = false;
        // Every cached element was built against the old size.
        self.cache = RenderCache::default();
        self.starx.output_resized();

        println!("[starx] display is now {w}x{h}");
    }

    /// After one of our flips has landed: whatever the CRTC scans out now is
    /// one of ours. Remembered, so `check_scanout` can tell ours from not.
    fn note_scanout(&mut self) {
        let Some(fb) = self.drm.get_crtc(self.crtc).ok().and_then(|c| c.framebuffer()) else {
            return;
        };
        if !self.our_fbs.contains(&fb) {
            self.our_fbs.push(fb);
            if self.our_fbs.len() > 8 {
                self.our_fbs.remove(0);
            }
        }
    }

    /// Make sure the screen is showing this desktop, and put it back if not.
    ///
    /// Two parts, both cheap. Once, two seconds after the first flip, the
    /// next frame is committed in full: a desktop that has just (re)started
    /// may have taken the screen over from the kernel's text console mid-way,
    /// and a commit that only carries what changed would leave the rest of the
    /// console showing. And every few seconds the CRTC is asked which
    /// framebuffer it is scanning out; if it is none of ours, someone else
    /// (the console, restored by the kernel) has the screen, and a full commit
    /// takes it back. Either way it says so, because the alternative was a
    /// machine that looked hung while every log said it was drawing.
    fn check_scanout(&mut self) {
        if !self.active || self.blanked || self.awaiting_flip || self.our_fbs.is_empty() {
            return;
        }
        if !self.settled_once && self.start.elapsed() >= SETTLE_ONCE {
            self.settled_once = true;
            self.force_full_commit("settling after startup");
            return;
        }
        if self.last_scanout_check.elapsed() < SCANOUT_CHECK {
            return;
        }
        self.last_scanout_check = Instant::now();
        let shown = self.drm.get_crtc(self.crtc).ok().and_then(|c| c.framebuffer());
        match shown {
            Some(fb) if self.our_fbs.contains(&fb) => {}
            other => {
                eprintln!(
                    "[starx] the screen is not showing this desktop (scanout {other:?}, ours {:?}); taking it back",
                    self.our_fbs
                );
                self.our_fbs.clear();
                self.force_full_commit("scanout was not ours");
            }
        }
    }

    fn force_full_commit(&mut self, why: &str) {
        match self.compositor.reset_state() {
            Ok(()) => println!("[starx] full commit: {why}"),
            Err(e) => eprintln!("[starx] full commit ({why}) failed: {e}"),
        }
        self.starx.dirty = true;
    }

    /// How long the loop may sleep before something here needs doing.
    ///
    /// The loop used to sleep a fixed 16 ms after every pass. A frame is due
    /// 16 ms after the last one *started*, so a render that took 10 ms was
    /// followed by a sleep that ended 26 ms after the start of it: a 16 ms frame
    /// quietly stretched to 26, which is 38 fps on a machine that could do 60.
    /// Client frame callbacks are paced off the same wake-ups, so everything
    /// the shell and apps animate lost the same amount.
    ///
    /// So while there is a frame to draw, sleep only until it is due. Not while
    /// a flip is outstanding (the VBlank event wakes the loop, and sleeping 1 ms
    /// at a time until then is a spin) and not when idle, where the 16 ms tick
    /// is what keeps an idle desktop at a fifth of a core.
    ///
    /// `STARX_OLD_PACE=1` restores the fixed tick, so the two can be measured
    /// against each other on the same image (`STARX_FPS=1` prints the rate).
    fn next_wake(&self) -> Duration {
        const TICK: Duration = Duration::from_millis(16);
        static OLD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let old = *OLD.get_or_init(|| std::env::var("STARX_OLD_PACE").map(|v| v != "0").unwrap_or(false));
        if old || !self.active || self.blanked || self.awaiting_flip {
            return TICK;
        }
        let frames_in = FRAME.saturating_sub(self.last_frames.elapsed());
        if !(self.starx.dirty || scene_animating(&self.starx)) {
            // Nothing for the compositor to draw, but a client that is
            // animating itself -- a hover easing in the menu, the Alt+Tab
            // highlight -- lives off the frame callbacks, and they go out on
            // `last_frames`' clock. Sleeping a whole tick from *now* put the
            // next ones a tick after whatever woke us (the client's own commit,
            // the flip), 16 ms after a pass that was 8 ms after the callbacks:
            // a 24 to 28 ms rhythm, 37 frames a second, for every animation the
            // shell runs on its own. Sleeping until they are due keeps the
            // rhythm at 16. An idle desktop still wakes once a tick, as before;
            // only *when* in the tick changed.
            return frames_in.max(Duration::from_millis(1)).min(TICK);
        }
        let render_in = FRAME.saturating_sub(self.last_render.elapsed());
        render_in.min(frames_in).max(Duration::from_millis(1)).min(TICK)
    }

    fn tick(&mut self) {
        while let Ok(Some(stream)) = self.listener.accept() {
            if let Err(e) = self
                .display
                .handle()
                .insert_client(stream, Arc::new(ClientState::default()))
            {
                eprintln!("[starx] client rejected: {e}");
            }
        }

        self.starx.prune_closing();
        self.starx.prune_overview();
        apply_actions(&mut self.starx);
        // Before the socket is read as well as after it — see the same pair in
        // main.rs. `list` answers from a cached `reported_focus`, so without
        // this a focus change made by `apply_actions` is invisible to a query
        // answered later in this same pass.
        self.starx.report_focus();
        self.starx.drain_control();
        self.starx.report_focus();
        if self.starx.resync_at.is_some_and(|t| Instant::now() >= t) {
            self.starx.resync_at = None;
            self.starx.resync_shell();
        }
        self.starx.supervise_bar();
        self.starx.reap_children();
        self.starx.space.refresh();
        // The nested loop does this every pass; without it here, every menu
        // ever opened stays in the manager for the life of the session -- and
        // this is the loop the real machine runs.
        self.starx.popups.cleanup();
        layer_map_for_output(&self.output).cleanup();

        if self.starx.quit {
            self.running = false;
            return;
        }

        // Only when there is a reason to.
        //
        // Chiefly a cost measure: this backend used to draw every 16ms whether
        // or not anything had changed, which is 57 renders a second to put 4
        // frames on the screen. Gated, an idle desktop costs 0.22 of a core.
        //
        // It is also not free of consequence to draw for nothing. smithay's
        // OutputDamageTracker pushes one entry onto its damage history per
        // `render_frame` CALL (`old_damage.push_front`, unconditional) but
        // indexes that history by the swapchain slot's age, which counts
        // SUBMISSIONS -- so calling far more often than submitting makes the
        // window of damage a reused buffer is repaired with far too short.
        // That is real, and closing the ratio took the missing-bar rate from
        // 42% to about 6%. It was not the cause of the fault, though; see the
        // note above `struct Data`. The `empty > 0` line in `render` is the
        // tripwire for this regressing.
        let due = self.last_render.elapsed() >= FRAME;
        let settle =
            self.last_flip.elapsed() >= SETTLE && self.last_backstop.elapsed() >= SETTLE;
        let wanted = self.starx.dirty || settle || scene_animating(&self.starx);
        // Unconditionally, on its own clock, and before the gate below:
        // clients must stay free to draw whether or not the compositor has
        // anything to put on the screen. This is the pacing for the desktop.
        // ...and not while the screen is off.
        //
        // A frame callback is a client's cue to draw. With the display dark
        // nothing it draws can be seen, so handing callbacks out anyway asks
        // every client on the machine to keep rendering into buffers that go
        // nowhere -- which is most of what a desktop costs when it is idle, and
        // all of it wasted. Withholding them is the ordinary Wayland contract
        // for a surface that is not visible, not a special case: clients stop
        // on their own and resume when the callbacks do.
        //
        // Measured: with this gate the compositor itself fell from ~136 CPU
        // ticks per 10s to 28 while blank, and the remaining 28 was it servicing
        // commits from clients still being told to draw.
        if self.active && !self.blanked && self.last_frames.elapsed() >= FRAME {
            self.last_frames = Instant::now();
            self.send_frames();
        }
        // Nothing is drawn into a screen that is off.
        //
        // DPMS keeps the picture off a monitor; it does not stop the compositor
        // composing one, and a machine left alone all night would otherwise
        // spend a core on frames nobody is looking at. The dirty flag is
        // deliberately NOT cleared while blanked, so whatever changed in the
        // dark is still owed a frame when the screen comes back.
        //
        // It is also the only way to observe blanking in a VM. VirtualBox's
        // virtual connector accepts the DPMS property and its framebuffer reads
        // the same either way, so "did the screen go off" cannot be
        // photographed here. "Did the compositor stop drawing" can be.
        if self.active && !self.blanked && !self.awaiting_flip && due && wanted {
            // The first frame of the session starts the reveal. Only if it is
            // still the session's own start: a lock cleared before this ever
            // ran has stamped its own.
            if !self.revealed {
                self.revealed = true;
                self.starx.reveal_at = Some(Instant::now());
            }
            self.starx.dirty = false;
            self.last_render = Instant::now();
            self.last_backstop = Instant::now();
            self.render();
        } else if !wanted {
            // A frame nobody wanted is the right moment to hand memory back.
            //
            // Composing allocates in bursts -- a wallpaper is 4 MB at this
            // resolution, a window shadow is generated per size, and closing
            // animations hold a copy of the last frame of a window that is
            // gone. All of it is freed, and glibc keeps every byte of it in
            // its arena against the next request. On a desktop that has just
            // gone quiet there is no next request.
            crate::trim_heap();
        }

        let _ = self.display.flush_clients();
    }

    /// Draw the scene a second time, somewhere it can be read back from.
    ///
    /// Not a copy of what went to the screen: what the DRM compositor puts up
    /// may be spread across several hardware planes -- a cursor plane, an
    /// overlay -- so there is no single buffer holding the picture. The element
    /// list is the one this frame was built from, so rendering it again into an
    /// offscreen buffer gives the same scene through the same renderer.
    ///
    /// Which means a screenshot shows what the frame should look like and not
    /// what the scanout holds. It is drawn with a tracker that has no history,
    /// so every element is redrawn every time -- and a region that the real
    /// frame cleared and then failed to draw into would be filled in here. For
    /// anything about *that*, the picture has to come from outside the guest:
    /// see `scripts/hole-check.py`.
    fn capture(
        &mut self,
        elements: &[StarxElement],
    ) -> Result<(Vec<u8>, u32, u32), Box<dyn std::error::Error>> {
        let size = self.output.current_mode().map(|m| m.size).ok_or("no mode")?;
        let buffer = size.to_logical(1).to_buffer(1, Transform::Normal);
        let mut target: GlesRenderbuffer =
            self.renderer.create_buffer(Fourcc::Abgr8888, buffer)?;
        let mut fb = self.renderer.bind(&mut target)?;
        // A tracker with no history, and age 0 to go with it: this buffer has
        // never held a frame, so "what changed since last time" is the whole
        // scene. The compositor's own tracker must not be touched -- it is
        // describing the screen, and telling it about a frame the screen never
        // saw would leave the next real frame drawing only part of itself.
        let mut tracker = OutputDamageTracker::from_output(&self.output);
        tracker.render_output(&mut self.renderer, &mut fb, 0, elements, GROUND)?;
        let mapping =
            self.renderer
                .copy_framebuffer(&fb, Rectangle::from_size(buffer), Fourcc::Abgr8888)?;
        let rgba = self.renderer.map_texture(&mapping)?.to_vec();
        Ok((rgba, size.w as u32, size.h as u32))
    }

    fn render(&mut self) {
        let output_size = self
            .output
            .current_mode()
            .map(|m| m.size.to_logical(1))
            .unwrap_or_default();

        let built = Instant::now();
        let elements = build_elements(
            &mut self.renderer,
            &self.starx,
            &self.output,
            output_size,
            &mut self.cache,
        );
        self.t_build += built.elapsed();

        // A screenshot asked for over the control socket, taken from the
        // frame that is about to go up rather than from one already gone.
        if let Some(path) = self.starx.shot_request.take() {
            match self.capture(&elements) {
                // An offscreen buffer, which comes back the right way
                // up -- unlike the default framebuffer the nested
                // backend reads.
                Ok((rgba, w, h)) => write_shot(&path, rgba, w, h, false),
                Err(e) => eprintln!("[starx] screenshot failed: {e}"),
            }
        }

        if elements.len() != self.last_elements {
            eprintln!(
                "[starx] elements {} -> {}",
                self.last_elements,
                elements.len()
            );
            self.last_elements = elements.len();
        }

        self.drawn += 1;
        let rendering = Instant::now();
        let rendered = self
            .compositor
            .render_frame(&mut self.renderer, &elements, GROUND, PLANES);
        self.t_render += rendering.elapsed();
        match rendered {
            // An empty frame means nothing changed, so there is nothing to
            // flip — this is what keeps an idle desktop off the CPU.
            Ok(frame) if !frame.is_empty => {
                // Wait for the drawing to actually be in the buffer before
                // asking KMS to scan it out.
                //
                // `needs_sync` is smithay saying it cannot hand the fence to
                // KMS, so nothing downstream will wait on our behalf. There is
                // no GPU here -- this guest renders with llvmpipe on the CPU --
                // so a page flip issued the instant the draw calls are queued
                // shows whatever the buffer held *before*, which is an old
                // frame: measured through two independent instruments, 3% of
                // frames arrived carrying neither the bar nor the cursor,
                // pixel-identical to each other, on a build where every frame
                // is drawn in full and the compositor's own capture of the
                // same scene was correct every time. Nothing was drawing them
                // wrong; they were being shown too early.
                if frame.needs_sync() {
                    if let PrimaryPlaneElement::Swapchain(ref element) = frame.primary_element {
                        let waiting = Instant::now();
                        if let Err(e) = element.sync.wait() {
                            eprintln!("[starx] waiting on the frame: {e}");
                        }
                        self.t_wait += waiting.elapsed();
                    }
                }
                match self.compositor.queue_frame(()) {
                    Ok(()) => {
                        self.awaiting_flip = true;
                        self.last_flip = Instant::now();
                        self.flipped += 1;
                    }
                    Err(e) => eprintln!("[starx] queue_frame: {e}"),
                }
            }
            Ok(_) => self.empty += 1,
            Err(e) => eprintln!("[starx] render: {e}"),
        }

        if self.last_stat.elapsed() >= Duration::from_secs(1) {
            // Only when a frame was drawn and thrown away.
            //
            // A tripwire, not a running commentary. With the gate above, every
            // call should produce a frame worth flipping, so a healthy desktop
            // is silent here. Empty frames mean the backend is drawing when
            // nothing changed -- which is not just wasted work: each one costs
            // the next reused buffer part of the damage window it needed, and
            // that is what put the bar on only two frames in three. If these
            // lines come back, that is the regression.
            if self.empty > 0 {
                eprintln!(
                    "[starx] drew {} frames in a second and flipped {}: {} came \
                     out empty, which shortens the damage history",
                    self.drawn, self.flipped, self.empty
                );
            }
            // Opt-in frame rate (STARX_FPS=1), one line a second while anything
            // is moving and silent on an idle desktop. "Flipped" is what the
            // screen was actually given, so it is the number a person sees.
            if self.flipped > 0 && fps_log() {
                let per = |d: Duration| d.as_secs_f64() * 1000.0 / self.drawn.max(1) as f64;
                eprintln!(
                    "[starx] fps: flipped {} drawn {} empty {} | per frame: build {:.1} ms, render {:.1} ms, wait {:.1} ms",
                    self.flipped,
                    self.drawn,
                    self.empty,
                    per(self.t_build),
                    per(self.t_render),
                    per(self.t_wait)
                );
            }
            self.drawn = 0;
            self.flipped = 0;
            self.empty = 0;
            self.t_build = Duration::ZERO;
            self.t_render = Duration::ZERO;
            self.t_wait = Duration::ZERO;
            self.last_stat = Instant::now();
        }

    }

    /// Tell every client it may draw again.
    ///
    /// Deliberately not part of `render`. These callbacks drive a client's own
    /// animation and the shell's clock, and the shell only asks the compositor
    /// for anything *in response to one* -- so a backend that sends them only
    /// when it draws will not draw, because nothing asked it to, because it
    /// sent no callback. Leaving this inside `render` once that became
    /// conditional halved the bar's redraw rate and left the swapchain holding
    /// frames old enough to predate the bar: it was missing from 42% of them.
    fn send_frames(&mut self) {
        let output = self.output.clone();
        let elapsed = self.start.elapsed();
        for window in self.starx.space.elements() {
            window.send_frame(&output, elapsed, None, |_, _| Some(output.clone()));
        }
        // And the layer surfaces, which live in the layer map rather than the
        // Space. Leaving them out freezes the bar after its first frame.
        for layer in layer_map_for_output(&self.output).layers() {
            layer.send_frame(&output, elapsed, None, |_, _| Some(output.clone()));
        }
        // And the lock screen, which is in neither the Space nor the layer
        // map. Left out it paints one frame and freezes -- the same fault the
        // bar had, and worse here: while locked the lock surface is the only
        // thing the shell draws, so its frame callback is the only thing
        // waking the shell at all. The clock would stop and a correct password
        // would never be read.
        if let Some(lock) = self.starx.lock.as_ref() {
            for surface in &lock.surfaces {
                send_frames_surface_tree(
                    surface.wl_surface(),
                    &output,
                    elapsed,
                    None,
                    |_, _| Some(output.clone()),
                );
            }
        }
    }
}
