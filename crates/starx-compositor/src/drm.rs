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
use smithay::backend::drm::compositor::{DrmCompositor, FrameFlags};
use smithay::backend::drm::exporter::gbm::GbmFramebufferExporter;
use smithay::backend::drm::{DrmDevice, DrmDeviceFd, DrmEvent};
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::libinput::{LibinputInputBackend, LibinputSessionInterface};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::Renderer as _;
use smithay::backend::session::libseat::LibSeatSession;
use smithay::backend::session::{Event as SessionEvent, Session as _};
use smithay::backend::udev;
use smithay::desktop::layer_map_for_output;
use smithay::output::{Mode as OutputMode, Output, Scale};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{EventLoop, Interest, Mode as CalloopMode, PostAction};
use smithay::reexports::drm::control::{connector, Device as _, ModeTypeFlags};
use smithay::reexports::input::Libinput;
use smithay::reexports::rustix::fs::OFlags;
use smithay::reexports::wayland_server::{Display, ListeningSocket};
use smithay::utils::{DeviceFd, Transform};

use crate::{
    apply_actions, build_elements, handle_input, new_session, ClientState, RenderCache, Starx,
    GROUND,
};

/// The concrete compositor for a GBM-backed GPU, which is every GPU that
/// matters here — including the virtio and QXL devices a VM presents.
type Compositor =
    DrmCompositor<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, (), DrmDeviceFd>;

struct Data {
    starx: Starx,
    display: Display<Starx>,
    listener: ListeningSocket,
    output: Output,
    renderer: GlesRenderer,
    compositor: Compositor,
    cache: RenderCache,
    start: Instant,

    /// A page flip is in flight. Rendering again before the VBlank arrives
    /// would either be rejected or throw away work that was never shown.
    awaiting_flip: bool,
    /// Cleared when the session is handed to another VT. While false we own
    /// neither the GPU nor the screen, and must not touch either.
    active: bool,
    running: bool,
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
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

    // Opened through the session rather than directly: on a VT switch the
    // session revokes and restores this fd for us.
    let fd = session.open(
        &gpu,
        OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
    )?;
    let fd = DrmDeviceFd::new(DeviceFd::from(fd));

    let (mut drm, drm_notifier) = DrmDevice::new(fd.clone(), true)?;
    let gbm = GbmDevice::new(fd.clone())?;

    let egl = unsafe { EGLDisplay::new(gbm.clone())? };
    let context = EGLContext::new(&egl)?;
    let renderer = unsafe { GlesRenderer::new(context)? };

    // --- pick a screen -----------------------------------------------------
    let resources = drm.resource_handles()?;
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

    let (width, height) = mode.size();
    println!(
        "[starx] {:?} {}x{}@{}",
        connector.interface(),
        width,
        height,
        mode.vrefresh()
    );

    let surface = drm.create_surface(crtc, mode, &[connector.handle()])?;

    // --- the Wayland side --------------------------------------------------
    let crate::Session {
        display,
        mut state,
        listener,
        output,
    } = new_session()?;
    let dh = display.handle();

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

    println!(
        "[starx] WAYLAND_DISPLAY={}  output {}x{}",
        state.socket, width, height
    );
    state.spawn_bar();
    // No terminal at startup. That was here from when the desktop had nothing
    // else in it and an empty screen looked like a failure to launch; there is
    // a bar, a menu and a settings panel now, so an empty desktop is just an
    // empty desktop. Super+Return, or the first tile in the bar.

    let mut data = Data {
        starx: state,
        display,
        listener,
        output,
        renderer,
        compositor,
        cache: RenderCache::default(),
        start: Instant::now(),
        awaiting_flip: false,
        active: true,
        running: true,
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
        }
        DrmEvent::Error(e) => eprintln!("[starx] drm: {e}"),
    })?;

    let mut libinput = Libinput::new_with_udev(LibinputSessionInterface::from(session.clone()));
    libinput
        .udev_assign_seat(&seat_name)
        .map_err(|_| "libinput could not take the seat")?;
    handle.insert_source(LibinputInputBackend::new(libinput), |event, _, data| {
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
            if let Err(e) = data.compositor.reset_state() {
                eprintln!("[starx] could not restore the display: {e}");
            }
        }
    })?;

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

    while data.running {
        if let Err(e) = event_loop.dispatch(Some(Duration::from_millis(16)), &mut data) {
            eprintln!("[starx] event loop: {e}");
            break;
        }
        data.tick();
    }

    Ok(())
}

impl Data {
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
        apply_actions(&mut self.starx);
        self.starx.drain_control();
        self.starx.report_focus();
        self.starx.supervise_bar();
        self.starx.space.refresh();
        layer_map_for_output(&self.output).cleanup();

        if self.starx.quit {
            self.running = false;
            return;
        }

        if self.active && !self.awaiting_flip {
            self.render();
        }

        let _ = self.display.flush_clients();
    }

    fn render(&mut self) {
        let output_size = self
            .output
            .current_mode()
            .map(|m| m.size.to_logical(1))
            .unwrap_or_default();

        let elements = build_elements(
            &mut self.renderer,
            &self.starx,
            &self.output,
            output_size,
            &mut self.cache,
        );

        match self
            .compositor
            .render_frame(&mut self.renderer, &elements, GROUND, FrameFlags::DEFAULT)
        {
            // An empty frame means nothing changed, so there is nothing to
            // flip — this is what keeps an idle desktop off the CPU.
            Ok(frame) if !frame.is_empty => match self.compositor.queue_frame(()) {
                Ok(()) => self.awaiting_flip = true,
                Err(e) => eprintln!("[starx] queue_frame: {e}"),
            },
            Ok(_) => {}
            Err(e) => eprintln!("[starx] render: {e}"),
        }

        // Frame callbacks go out either way: they are what drives a client's
        // own animation, and the shell's clock stops ticking without them.
        let output = self.output.clone();
        let elapsed = self.start.elapsed();
        for window in self.starx.space.elements() {
            window.send_frame(&output, elapsed, None, |_, _| Some(output.clone()));
        }
        // And the layer surfaces, which live in the layer map rather than the
        // Space. Leaving them out freezes the bar after its first frame.
        for layer in layer_map_for_output(&output).layers() {
            layer.send_frame(&output, elapsed, None, |_, _| Some(output.clone()));
        }
    }
}
