//! The keeper: what makes a new version of the shell take over from the old one
//! with nothing on screen moving.
//!
//! `starx-shell` is started once, by the compositor, and that process never
//! draws the bar. It does three things:
//!
//!   1. Holds the strip of screen the bar reserves. Windows stop above the bar
//!      because a layer surface claims an exclusive zone; if the bar itself
//!      owned that claim, two bars side by side would claim it twice and every
//!      maximised window would jump for as long as both existed. So the claim
//!      lives here, on a one-pixel surface that is never visible and never
//!      takes a click, and the bars that come and go ask for none.
//!   2. Starts the shell that draws the bar (a worker: this same program with
//!      `--worker`) and starts it again if it dies.
//!   3. On `SIGUSR1`, which the updater sends after it has put a new
//!      `starx-shell` on disk: waits until nothing is open that a person is
//!      using, starts a second worker from the new file *beside* the first,
//!      waits for it to say it has drawn the bar, asks the first to retire,
//!      and tells the second it is now the shell. Between the second drawing
//!      its bar and the first going, there are two identical bars at the same
//!      place; after, there is one. No window moves, nothing flashes, no
//!      click is lost.
//!
//! The decisions are in [`Machine`], which knows nothing about processes or
//! sockets and is tested as plain logic; the rest of this file is the glue.
//!
//! The keeper itself is never replaced by an update -- a running program cannot
//! be -- and so it is kept small and rarely changed. A new keeper arrives with
//! the next start of the desktop, and nothing is lost by waiting for it.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_dispatch2, delegate_registry,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shell::{
        wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_output, wl_shm, wl_surface},
    Connection, QueueHandle,
};

use crate::handover::{FD_VAR, TAKEOVER_VAR, ZONE_VAR};

/// How long a new worker may take to draw the bar before it is given up on.
const START_LIMIT: Duration = Duration::from_secs(20);
/// How long the old worker may take to answer `retire`.
const RETIRE_LIMIT: Duration = Duration::from_secs(3);
/// The new bar is on screen at the compositor's next frame after it says it has
/// drawn; the old one is asked to go a little later than that.
const SETTLE: Duration = Duration::from_millis(160);
/// After a refusal, a failure or a timeout, how long before trying again.
const RETRY_AFTER_REFUSAL: Duration = Duration::from_secs(2);
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(60);
/// A worker that dies this often is not going to stay up; the keeper stops
/// and the compositor's own supervision takes over.
const DEATHS_ALLOWED: usize = 5;
const DEATH_WINDOW: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------- the logic

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// One worker, nothing in progress.
    Steady,
    /// A second worker has been started and has not yet drawn the bar.
    Starting { since: Instant, ready_at: Option<Instant> },
    /// The second has drawn; the first has been asked to retire.
    Retiring { since: Instant },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Do {
    SpawnNext,
    SendRetire,
    /// Make the second worker the shell, and tell it so.
    Promote,
    KillNext,
    RespawnCurrent,
    GiveUp,
    Log(String),
}

#[derive(Debug)]
pub struct Machine {
    pub phase: Phase,
    want: bool,
    cur_busy: bool,
    retry_not_before: Option<Instant>,
    deaths: VecDeque<Instant>,
}

impl Machine {
    pub fn new() -> Machine {
        Machine { phase: Phase::Steady, want: false, cur_busy: false, retry_not_before: None, deaths: VecDeque::new() }
    }

    #[cfg(test)]
    pub fn wanted(&self) -> bool {
        self.want
    }

    /// Something should be started now, if conditions allow.
    fn maybe_start(&mut self, now: Instant) -> Vec<Do> {
        if !self.want || self.cur_busy || self.phase != Phase::Steady {
            return vec![];
        }
        if self.retry_not_before.is_some_and(|t| now < t) {
            return vec![];
        }
        self.phase = Phase::Starting { since: now, ready_at: None };
        vec![Do::Log("starting the new shell beside the old".into()), Do::SpawnNext]
    }

    /// The updater has put a new shell on disk.
    pub fn want_handover(&mut self, now: Instant) -> Vec<Do> {
        self.want = true;
        self.retry_not_before = None;
        self.maybe_start(now)
    }

    /// The current worker said it is, or is no longer, in the middle of something.
    pub fn busy(&mut self, busy: bool, now: Instant) -> Vec<Do> {
        self.cur_busy = busy;
        self.maybe_start(now)
    }

    /// The second worker has drawn the bar.
    pub fn next_ready(&mut self, now: Instant) -> Vec<Do> {
        if let Phase::Starting { since, ready_at: None } = self.phase {
            self.phase = Phase::Starting { since, ready_at: Some(now) };
        }
        vec![]
    }

    /// The first worker agreed to go.
    pub fn retired(&mut self) -> Vec<Do> {
        if let Phase::Retiring { .. } = self.phase {
            self.phase = Phase::Steady;
            self.want = false;
            self.cur_busy = false;
            self.retry_not_before = None;
            return vec![Do::Promote, Do::Log("the new shell is now the shell".into())];
        }
        vec![]
    }

    /// The first worker declined: something is open.
    pub fn refused(&mut self, now: Instant) -> Vec<Do> {
        if let Phase::Retiring { .. } = self.phase {
            self.phase = Phase::Steady;
            self.cur_busy = true;
            self.retry_not_before = Some(now + RETRY_AFTER_REFUSAL);
            return vec![Do::KillNext, Do::Log("something was open; the old shell stays for now".into())];
        }
        vec![]
    }

    /// The second worker ended before it took over.
    pub fn next_died(&mut self, now: Instant) -> Vec<Do> {
        match self.phase {
            Phase::Starting { .. } | Phase::Retiring { .. } => {
                self.phase = Phase::Steady;
                self.retry_not_before = Some(now + RETRY_AFTER_FAILURE);
                vec![Do::Log("the new shell ended before it took over; the old shell stays".into())]
            }
            Phase::Steady => vec![],
        }
    }

    /// The shell that has the desktop ended.
    pub fn current_died(&mut self, now: Instant) -> Vec<Do> {
        self.deaths.push_back(now);
        while self.deaths.front().is_some_and(|t| now.duration_since(*t) > DEATH_WINDOW) {
            self.deaths.pop_front();
        }
        if self.deaths.len() >= DEATHS_ALLOWED {
            return vec![Do::Log("the shell keeps ending; giving up".into()), Do::GiveUp];
        }
        match self.phase {
            // The second is up and drawn: it is the shell now.
            Phase::Starting { ready_at: Some(_), .. } | Phase::Retiring { .. } => {
                self.phase = Phase::Steady;
                self.want = false;
                self.cur_busy = false;
                vec![Do::Log("the shell ended during a change; the new one takes over".into()), Do::Promote]
            }
            Phase::Starting { ready_at: None, .. } => {
                self.phase = Phase::Steady;
                self.cur_busy = false;
                vec![Do::Log("the shell ended; starting it again".into()), Do::KillNext, Do::RespawnCurrent]
            }
            Phase::Steady => {
                self.cur_busy = false;
                vec![Do::Log("the shell ended; starting it again".into()), Do::RespawnCurrent]
            }
        }
    }

    /// Time passes: the settle delay, and the limits.
    pub fn tick(&mut self, now: Instant) -> Vec<Do> {
        match self.phase {
            Phase::Starting { ready_at: Some(r), .. } if now.duration_since(r) >= SETTLE => {
                self.phase = Phase::Retiring { since: now };
                vec![Do::SendRetire]
            }
            Phase::Starting { since, .. } if now.duration_since(since) >= START_LIMIT => {
                self.phase = Phase::Steady;
                self.retry_not_before = Some(now + RETRY_AFTER_FAILURE);
                vec![Do::KillNext, Do::Log("the new shell did not appear in time; the old shell stays".into())]
            }
            Phase::Retiring { since } if now.duration_since(since) >= RETIRE_LIMIT => {
                self.phase = Phase::Steady;
                self.retry_not_before = Some(now + RETRY_AFTER_FAILURE);
                vec![Do::KillNext, Do::Log("the old shell did not answer; it stays".into())]
            }
            Phase::Steady => self.maybe_start(now),
            _ => vec![],
        }
    }
}

// --------------------------------------------------------------- the glue

static WAKE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(sig: libc::c_int) {
    let fd = WAKE.load(Ordering::SeqCst);
    if fd >= 0 {
        let b = sig as u8;
        unsafe { libc::write(fd, &b as *const u8 as *const libc::c_void, 1) };
    }
}

/// One worker process and the link to it.
struct Worker {
    child: Child,
    sock: UnixStream,
    inbox: Vec<u8>,
    gone: bool,
}

impl Worker {
    fn spawn(exe: &Path, takeover: bool, zone_held: bool) -> std::io::Result<Worker> {
        let (mine, theirs) = UnixStream::pair()?;
        let their_fd = theirs.as_raw_fd();
        let mut cmd = Command::new(exe);
        cmd.arg("--worker").env(FD_VAR, their_fd.to_string()).env(ZONE_VAR, if zone_held { "1" } else { "0" });
        if takeover {
            cmd.env(TAKEOVER_VAR, "1");
        } else {
            cmd.env_remove(TAKEOVER_VAR);
        }
        // The pair is made close-on-exec; the worker's end must survive the exec.
        unsafe {
            cmd.pre_exec(move || {
                let flags = libc::fcntl(their_fd, libc::F_GETFD);
                libc::fcntl(their_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        drop(theirs);
        mine.set_nonblocking(true)?;
        Ok(Worker { child, sock: mine, inbox: Vec::new(), gone: false })
    }

    fn send(&mut self, line: &str) {
        // Short lines into a socket nobody is stuck reading: it does not block.
        let _ = self.sock.write_all(format!("{line}\n").as_bytes());
    }

    /// Whole lines that have arrived. Marks the worker gone when the link closes.
    fn lines(&mut self) -> Vec<String> {
        let mut buf = [0u8; 512];
        loop {
            match self.sock.read(&mut buf) {
                Ok(0) => {
                    self.gone = true;
                    break;
                }
                Ok(n) => self.inbox.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.gone = true;
                    break;
                }
            }
        }
        let mut out = Vec::new();
        while let Some(i) = self.inbox.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.inbox.drain(..=i).collect();
            out.push(String::from_utf8_lossy(&line).trim().to_string());
        }
        out
    }

    fn ended(&mut self) -> bool {
        self.gone || matches!(self.child.try_wait(), Ok(Some(_)))
    }

    /// Wait for a worker that is on its way out; stop it if it is not.
    fn reap(&mut self) {
        for _ in 0..50 {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// The address a worker listens on for the compositor, to be cleaned up when it ends.
    fn forget_socket(&self) {
        if let Some(p) = worker_socket_path(self.child.id()) {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// The one-pixel surface that holds the reserved strip.
struct Zone {
    registry_state: RegistryState,
    output_state: OutputState,
    shm: Shm,
    pool: SlotPool,
    layer: Option<LayerSurface>,
    configured: bool,
    drawn: bool,
    failed: bool,
}

impl Zone {
    fn on_configured(&mut self) {
        if self.drawn {
            return;
        }
        let Some(layer) = self.layer.as_ref() else { return };
        if let Ok((buffer, canvas)) = self.pool.create_buffer(1, 1, 4, wl_shm::Format::Argb8888) {
            canvas.fill(0);
            let surface = layer.wl_surface();
            surface.damage_buffer(0, 0, 1, 1);
            if buffer.attach_to(surface).is_ok() {
                layer.commit();
                self.drawn = true;
            }
        }
    }

    /// `zone <exclusive> <margin>` from a worker: hold that strip.
    fn hold(&mut self, line: &str) {
        let mut it = line.split_whitespace().skip(1);
        let (Some(Ok(excl)), Some(Ok(margin))) = (it.next().map(str::parse::<i32>), it.next().map(str::parse::<i32>)) else { return };
        if !(0..=2000).contains(&excl) || !(0..=2000).contains(&margin) {
            return;
        }
        let Some(layer) = self.layer.as_ref() else { return };
        layer.set_margin(0, 0, margin, 0);
        layer.set_exclusive_zone(excl);
        layer.commit();
    }
}

impl CompositorHandler for Zone {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: i32) {}
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for Zone {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for Zone {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.failed = true;
    }
    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface, _: LayerSurfaceConfigure, _: u32) {
        self.configured = true;
        self.on_configured();
    }
}

impl ShmHandler for Zone {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for Zone {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}

delegate_registry!(Zone);
delegate_dispatch2!(Zone);

fn log(msg: &str) {
    eprintln!("[keeper] {msg}");
}

/// Whether this process should act as the keeper: it is when it was not asked to
/// be a worker, and nobody turned the keeper off.
pub fn wanted(args: &[String]) -> bool {
    !args.iter().any(|a| a == "--worker") && std::env::var("STARX_SHELL_KEEPER").map(|v| v != "0").unwrap_or(true)
}

fn pidfile() -> Option<PathBuf> {
    std::env::var("XDG_RUNTIME_DIR").ok().filter(|d| !d.is_empty()).map(|d| PathBuf::from(d).join("starx-shell.handover"))
}

/// Where a worker listens for the compositor. Per process under a keeper, so
/// that a second worker can exist beside the first without taking its address.
pub fn worker_socket_path(pid: u32) -> Option<PathBuf> {
    let display = std::env::var("WAYLAND_DISPLAY").ok()?;
    let dir = std::env::var("XDG_RUNTIME_DIR").ok()?;
    Some(PathBuf::from(dir).join(format!("{display}-shell.{pid}")))
}

/// The keeper's whole state while it runs.
struct Keeper {
    exe: PathBuf,
    zone_held: bool,
    cur: Worker,
    next: Option<Worker>,
    machine: Machine,
    exit: Option<i32>,
}

impl Keeper {
    /// Do what the machine decided. Promotion happens here, in the same pass as
    /// the message that caused it, so a worker that has just retired is never
    /// mistaken for one that died.
    fn apply(&mut self, todo: Vec<Do>, now: Instant) {
        for what in todo {
            match what {
                Do::Log(m) => log(&m),
                Do::SpawnNext => match Worker::spawn(&self.exe, true, self.zone_held) {
                    Ok(w) => self.next = Some(w),
                    Err(e) => {
                        log(&format!("cannot start the new shell: {e}"));
                        let more = self.machine.next_died(now);
                        self.apply(more, now);
                    }
                },
                Do::SendRetire => self.cur.send("retire"),
                Do::KillNext => {
                    if let Some(mut n) = self.next.take() {
                        n.kill();
                        n.forget_socket();
                    }
                }
                Do::Promote => match self.next.take() {
                    Some(mut n) => {
                        n.send("take");
                        let mut old = std::mem::replace(&mut self.cur, n);
                        old.reap();
                        old.forget_socket();
                    }
                    None => self.respawn(),
                },
                Do::RespawnCurrent => self.respawn(),
                Do::GiveUp => self.exit = Some(1),
            }
        }
    }

    fn respawn(&mut self) {
        self.cur.reap();
        self.cur.forget_socket();
        match Worker::spawn(&self.exe, false, self.zone_held) {
            Ok(w) => self.cur = w,
            Err(e) => {
                log(&format!("cannot start the shell: {e}"));
                self.exit = Some(1);
            }
        }
    }
}

/// Run as the keeper. Returns the process's exit status.
pub fn run(_args: &[String]) -> i32 {
    // Where to start workers from: this very file, by the path it has now, so
    // that after an update the same path names the new version.
    let exe = match std::env::current_exe() {
        Ok(p) => PathBuf::from(p.to_string_lossy().trim_end_matches(" (deleted)").to_string()),
        Err(e) => {
            log(&format!("cannot tell where this program is: {e}"));
            return 1;
        }
    };

    // Signals arrive through a pipe the loop also waits on.
    let mut pipe = [0 as RawFd; 2];
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        log("no pipe for signals");
        return 1;
    }
    WAKE.store(pipe[1], Ordering::SeqCst);
    for s in [libc::SIGUSR1, libc::SIGCHLD, libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let h: extern "C" fn(libc::c_int) = on_signal;
        unsafe { libc::signal(s, h as libc::sighandler_t) };
    }

    // The reserved strip.
    let conn = match Connection::connect_to_env() {
        Ok(c) => c,
        Err(e) => {
            log(&format!("no Wayland display: {e}"));
            return 1;
        }
    };
    let (globals, mut queue) = match registry_queue_init(&conn) {
        Ok(x) => x,
        Err(e) => {
            log(&format!("no registry: {e}"));
            return 1;
        }
    };
    let qh = queue.handle();
    let (compositor, layer_shell, shm) = match (CompositorState::bind(&globals, &qh), LayerShell::bind(&globals, &qh), Shm::bind(&globals, &qh)) {
        (Ok(c), Ok(l), Ok(s)) => (c, l, s),
        _ => {
            log("the compositor lacks what holding the strip needs; the shell keeps its own claim");
            return run_without_zone(&exe, pipe);
        }
    };
    let Ok(pool) = SlotPool::new(4096, &shm) else {
        log("no shared memory");
        return 1;
    };
    let surface = compositor.create_surface(&qh);
    let layer = layer_shell.create_layer_surface(&qh, surface, Layer::Top, Some("starx-bar-zone"), None);
    // Exactly what the bar used to ask for: anchored to the bottom edge alone,
    // lifted by its margin, claiming its height and the margin.
    let excl = crate::render::H as i32 + crate::MARGIN;
    layer.set_anchor(Anchor::BOTTOM);
    layer.set_margin(0, 0, crate::MARGIN, 0);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer.set_size(1, 1);
    layer.set_exclusive_zone(excl);
    // It takes no clicks: an empty input region.
    if let Ok(region) = Region::new(&compositor) {
        layer.wl_surface().set_input_region(Some(region.wl_region()));
    }
    layer.commit();

    let mut zone = Zone {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        shm,
        pool,
        layer: Some(layer),
        configured: false,
        drawn: false,
        failed: false,
    };

    // Wait for the strip to be held before the first bar appears, so there is
    // no moment when the bar is up and nothing is reserved.
    let t0 = Instant::now();
    while !zone.drawn && !zone.failed && t0.elapsed() < Duration::from_secs(3) {
        if queue.roundtrip(&mut zone).is_err() {
            break;
        }
        if !zone.drawn {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let zone_held = zone.drawn && !zone.failed;
    log(&if zone_held { format!("holding the bar's strip ({excl} px)") } else { "could not hold the bar's strip; the shell keeps its own claim".to_string() });

    let me = std::process::id();
    let pid_path = pidfile();
    if let Some(p) = &pid_path {
        crate::handover::write_atomic(p, &format!("{me}\n"));
    }

    let cur = match Worker::spawn(&exe, false, zone_held) {
        Ok(w) => w,
        Err(e) => {
            log(&format!("cannot start the shell: {e}"));
            return 1;
        }
    };
    let mut k = Keeper { exe, zone_held, cur, next: None, machine: Machine::new(), exit: None };

    'main: loop {
        // Wayland: anything queued, then flush, then wait on everything at once.
        if queue.dispatch_pending(&mut zone).is_err() || zone.failed {
            log("the compositor closed the connection; ending");
            k.exit = Some(1);
            break;
        }
        if conn.flush().is_err() {
            log("the compositor went away; ending");
            k.exit = Some(1);
            break;
        }
        let guard = queue.prepare_read();
        let mut fds: Vec<libc::pollfd> = Vec::new();
        let wl_index = guard.as_ref().map(|g| {
            fds.push(libc::pollfd { fd: g.connection_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 });
            fds.len() - 1
        });
        fds.push(libc::pollfd { fd: pipe[0], events: libc::POLLIN, revents: 0 });
        fds.push(libc::pollfd { fd: k.cur.sock.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        if let Some(n) = k.next.as_ref() {
            fds.push(libc::pollfd { fd: n.sock.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }
        // Events already waiting in the queue are handled first, without waiting.
        let timeout = if guard.is_none() { 0 } else { 200 };
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        match (guard, wl_index) {
            (Some(g), Some(i)) if fds[i].revents & libc::POLLIN != 0 => {
                if g.read().is_err() {
                    log("the compositor went away; ending");
                    k.exit = Some(1);
                    break 'main;
                }
            }
            (Some(g), _) => drop(g),
            _ => {}
        }

        let now = Instant::now();
        let mut todo: Vec<Do> = Vec::new();

        // Signals.
        let mut buf = [0u8; 64];
        let n = unsafe { libc::read(pipe[0], buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n > 0 {
            for &b in &buf[..n as usize] {
                match b as i32 {
                    s if s == libc::SIGUSR1 => {
                        log("an update of the shell is waiting");
                        todo.extend(k.machine.want_handover(now));
                    }
                    s if s == libc::SIGTERM || s == libc::SIGINT || s == libc::SIGHUP => {
                        k.exit = Some(0);
                        break 'main;
                    }
                    _ => {}
                }
            }
        }

        // What the workers say.
        for line in k.cur.lines() {
            match line.split_whitespace().next().unwrap_or("") {
                "busy" => todo.extend(k.machine.busy(true, now)),
                "idle" => todo.extend(k.machine.busy(false, now)),
                "refused" => todo.extend(k.machine.refused(now)),
                "retired" => todo.extend(k.machine.retired()),
                "zone" => zone.hold(&line),
                _ => {}
            }
        }
        if let Some(n) = k.next.as_mut() {
            for line in n.lines() {
                match line.split_whitespace().next().unwrap_or("") {
                    "ready" => todo.extend(k.machine.next_ready(now)),
                    "zone" => zone.hold(&line),
                    _ => {}
                }
            }
        }
        k.apply(todo, now);
        if k.exit.is_some() {
            break;
        }

        // Who has ended. After the messages, so a worker that said `retired`
        // and then left is already out of the way.
        let mut todo: Vec<Do> = Vec::new();
        if k.next.as_mut().is_some_and(|n| n.ended()) {
            if let Some(mut n) = k.next.take() {
                n.reap();
                n.forget_socket();
                todo.extend(k.machine.next_died(now));
            }
        }
        if k.cur.ended() {
            todo.extend(k.machine.current_died(now));
        }
        todo.extend(k.machine.tick(now));
        k.apply(todo, now);
        if k.exit.is_some() {
            break;
        }
    }

    // Ending: the workers end when their link closes, but do not wait for that.
    if let Some(mut n) = k.next.take() {
        n.kill();
        n.forget_socket();
    }
    k.cur.kill();
    k.cur.forget_socket();
    if let Some(p) = &pid_path {
        if std::fs::read_to_string(p).ok().and_then(|t| t.trim().parse::<u32>().ok()) == Some(me) {
            let _ = std::fs::remove_file(p);
        }
    }
    k.exit.unwrap_or(0)
}

/// Without the pieces to hold the strip, the keeper is only a supervisor: it
/// starts the shell and starts it again, and a change of version waits for the
/// next start of the desktop.
fn run_without_zone(exe: &Path, pipe: [RawFd; 2]) -> i32 {
    let mut cur = match Worker::spawn(exe, false, false) {
        Ok(w) => w,
        Err(e) => {
            log(&format!("cannot start the shell: {e}"));
            return 1;
        }
    };
    let mut deaths: VecDeque<Instant> = VecDeque::new();
    loop {
        let mut fds = [libc::pollfd { fd: pipe[0], events: libc::POLLIN, revents: 0 }];
        unsafe { libc::poll(fds.as_mut_ptr(), 1, 500) };
        let mut buf = [0u8; 64];
        let n = unsafe { libc::read(pipe[0], buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n > 0 && buf[..n as usize].iter().any(|b| matches!(*b as i32, libc::SIGTERM | libc::SIGINT | libc::SIGHUP)) {
            cur.kill();
            return 0;
        }
        let _ = cur.lines();
        if cur.ended() {
            let now = Instant::now();
            deaths.push_back(now);
            while deaths.front().is_some_and(|t| now.duration_since(*t) > DEATH_WINDOW) {
                deaths.pop_front();
            }
            if deaths.len() >= DEATHS_ALLOWED {
                return 1;
            }
            cur.reap();
            cur.forget_socket();
            match Worker::spawn(exe, false, false) {
                Ok(w) => cur = w,
                Err(_) => return 1,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(ms: u64, base: Instant) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn a_change_waits_for_a_quiet_moment_then_starts() {
        let b = Instant::now();
        let mut m = Machine::new();
        assert_eq!(m.busy(true, b), vec![]);
        assert_eq!(m.want_handover(t(10, b)), vec![], "busy: nothing starts");
        let acts = m.busy(false, t(5000, b));
        assert!(acts.contains(&Do::SpawnNext), "{acts:?}");
        assert!(matches!(m.phase, Phase::Starting { .. }));
    }

    #[test]
    fn the_whole_change_in_order() {
        let b = Instant::now();
        let mut m = Machine::new();
        assert!(m.want_handover(b).contains(&Do::SpawnNext));
        // a second request while one is under way starts nothing more
        assert_eq!(m.want_handover(t(5, b)), vec![]);
        // not asked to retire until the new bar has had a moment to be shown
        assert_eq!(m.next_ready(t(300, b)), vec![]);
        assert_eq!(m.tick(t(300 + 50, b)), vec![]);
        assert_eq!(m.tick(t(300 + 170, b)), vec![Do::SendRetire]);
        let done = m.retired();
        assert!(done.contains(&Do::Promote));
        assert_eq!(m.phase, Phase::Steady);
        assert!(!m.wanted(), "the request is satisfied");
        assert_eq!(m.tick(t(5000, b)), vec![], "and nothing more is started");
    }

    #[test]
    fn a_refusal_keeps_the_old_shell_and_tries_again_later() {
        let b = Instant::now();
        let mut m = Machine::new();
        m.want_handover(b);
        m.next_ready(t(100, b));
        assert_eq!(m.tick(t(300, b)), vec![Do::SendRetire]);
        let acts = m.refused(t(310, b));
        assert!(acts.contains(&Do::KillNext), "{acts:?}");
        assert!(m.wanted());
        // it said it is busy, so nothing starts until it says it is idle
        assert_eq!(m.tick(t(60_000, b)), vec![]);
        assert_eq!(m.busy(false, t(60_000, b)), vec![Do::Log("starting the new shell beside the old".into()), Do::SpawnNext]);
    }

    #[test]
    fn a_new_shell_that_never_appears_is_given_up_on() {
        let b = Instant::now();
        let mut m = Machine::new();
        m.want_handover(b);
        assert_eq!(m.tick(t(19_000, b)), vec![]);
        let acts = m.tick(t(20_100, b));
        assert!(acts.contains(&Do::KillNext), "{acts:?}");
        assert_eq!(m.phase, Phase::Steady);
        // and not again at once
        assert_eq!(m.tick(t(25_000, b)), vec![]);
        assert!(m.tick(t(82_000, b)).contains(&Do::SpawnNext));
    }

    #[test]
    fn an_old_shell_that_does_not_answer_stays() {
        let b = Instant::now();
        let mut m = Machine::new();
        m.want_handover(b);
        m.next_ready(t(10, b));
        assert_eq!(m.tick(t(200, b)), vec![Do::SendRetire]);
        assert_eq!(m.tick(t(2000, b)), vec![]);
        assert!(m.tick(t(3300, b)).contains(&Do::KillNext));
        assert_eq!(m.phase, Phase::Steady);
    }

    #[test]
    fn a_new_shell_that_dies_before_taking_over_changes_nothing() {
        let b = Instant::now();
        let mut m = Machine::new();
        m.want_handover(b);
        let acts = m.next_died(t(500, b));
        assert_eq!(m.phase, Phase::Steady);
        assert!(!acts.contains(&Do::Promote) && !acts.contains(&Do::RespawnCurrent));
        assert!(m.wanted(), "still to be done, later");
        // later, not at once: a new shell that cannot start would otherwise be started again every pass
        assert_eq!(m.tick(t(1_000, b)), vec![], "no immediate second attempt");
        assert_eq!(m.tick(t(30_000, b)), vec![]);
        assert!(m.tick(t(61_000, b)).contains(&Do::SpawnNext), "and one a minute on");
    }

    #[test]
    fn if_the_old_shell_ends_during_the_change_the_new_one_is_the_shell() {
        let b = Instant::now();
        let mut m = Machine::new();
        m.want_handover(b);
        m.next_ready(t(100, b));
        assert!(m.current_died(t(150, b)).contains(&Do::Promote));
        assert_eq!(m.phase, Phase::Steady);
        // before the new one is ready, it is simply started again from scratch
        let mut m = Machine::new();
        m.want_handover(b);
        let acts = m.current_died(t(150, b));
        assert!(acts.contains(&Do::RespawnCurrent) && acts.contains(&Do::KillNext), "{acts:?}");
    }

    #[test]
    fn a_shell_that_keeps_dying_ends_the_keeper() {
        let b = Instant::now();
        let mut m = Machine::new();
        for i in 0..4 {
            assert!(m.current_died(t(i * 1000, b)).contains(&Do::RespawnCurrent), "death {i}");
        }
        assert!(m.current_died(t(4000, b)).contains(&Do::GiveUp));
        // spread out over time it is not a loop
        let mut m = Machine::new();
        for i in 0..10 {
            assert!(m.current_died(t(i * 61_000, b)).contains(&Do::RespawnCurrent), "slow death {i}");
        }
    }

    #[test]
    fn a_retired_shell_leaving_is_not_a_death() {
        // `retired` is acted on before the ending is looked at, so by the time
        // the old one has gone the machine is steady and the worker that is
        // checked is the new one: the machine is never told about the old
        // one's exit at all. What this pins is the machine's half: after
        // `retired` a death is an ordinary death of the current shell.
        let b = Instant::now();
        let mut m = Machine::new();
        m.want_handover(b);
        m.next_ready(t(10, b));
        m.tick(t(200, b));
        assert!(m.retired().contains(&Do::Promote));
        assert_eq!(m.current_died(t(400, b)), vec![Do::Log("the shell ended; starting it again".into()), Do::RespawnCurrent]);
    }

    #[test]
    fn the_keeper_is_off_for_a_worker() {
        assert!(wanted(&["starx-shell".into()]));
        assert!(!wanted(&["starx-shell".into(), "--worker".into()]));
    }
}
