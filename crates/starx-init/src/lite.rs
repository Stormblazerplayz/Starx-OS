//! Starx Lite, stage two: PID 1.
//!
//! Starx Lite does not run systemd. On a 1 GB machine whose whole job is one
//! desktop, a browser and a guest agent, a service manager that brings
//! journald, logind, networkd, resolved and a dbus system bus with it costs
//! more memory than the desktop does. What this machine actually needs from
//! PID 1 is short, and it is all here:
//!
//!   * the pseudo-filesystems, a hostname, loopback, the timezone;
//!   * compressed swap in RAM (zram), so a busy browser bends instead of
//!     being killed;
//!   * a handful of services, started in order and restarted when they die:
//!     udevd (libinput needs its device database), seatd (hands the screen
//!     and input devices to the desktop without making it root), the session
//!     bus, the desktop itself, Firefox, and starx-agent on the Orbit link;
//!   * their output, kept in /var/log/starx-lite with a size cap;
//!   * a clean shutdown that ends with a write to port 0xF4, which is how
//!     orbitvm learns the machine is off.
//!
//! `poweroff`, `reboot` and `halt` are this same binary under another name;
//! they signal PID 1 (see main.rs).

use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::console::{self, say};
use crate::sys::{self, Cmdline, User};

const LOG_DIR: &str = "/var/log/starx-lite";
/// Per log file. When a log passes this it is moved to `<name>.log.1` and a
/// new one begins, so each service costs at most twice this on disk.
const LOG_MAX: u64 = 1 << 20;
const RUN_DIR: &str = "/run/starx-lite";
const PROFILE_TEMPLATE: &str = "/usr/share/starx-lite/firefox-profile";
/// Where Orbit's Firefox profile lives (relative to the session user's home).
pub const FIREFOX_PROFILE: &str = ".local/share/starx-lite/firefox";
const MARIONETTE_PORT: u16 = 2828;

#[derive(PartialEq, Clone, Copy, Debug)]
enum Restart {
    /// Whatever happened, start it again (after a back-off).
    Always,
    /// Again if it crashed or failed; left stopped if it exited cleanly --
    /// someone closing Firefox on purpose should not see it come back.
    OnFailure,
}

struct Service {
    name: &'static str,
    argv: Vec<String>,
    user: Option<User>,
    env: Vec<(String, String)>,
    cwd: String,
    restart: Restart,
    /// Run on this terminal, as its controlling tty, instead of logging.
    tty: Option<String>,
    /// Paths that must exist before it may start.
    needs: Vec<String>,
    /// Find the desktop's Wayland socket and hand it over as WAYLAND_DISPLAY;
    /// the service waits until there is one.
    wayland: bool,
    /// Lower is less likely to be chosen by the OOM killer.
    oom_score_adj: i32,
    /// A step to run (as root, in this process) right before each start.
    prepare: Option<fn(&Service)>,

    enabled: bool,
    pid: Option<i32>,
    started: Instant,
    failures: u32,
    next_start: Instant,
    /// When this service began waiting on `needs`, to say so once.
    waiting_since: Option<Instant>,
    log_rd: Option<OwnedFd>,
    log_wr: Option<OwnedFd>,
    log_partial: Vec<u8>,
}

impl Service {
    fn new(name: &'static str, argv: &[&str]) -> Service {
        Service {
            name,
            argv: argv.iter().map(|s| s.to_string()).collect(),
            user: None,
            env: Vec::new(),
            cwd: "/".into(),
            restart: Restart::Always,
            tty: None,
            needs: Vec::new(),
            wayland: false,
            oom_score_adj: 0,
            prepare: None,
            enabled: true,
            pid: None,
            started: Instant::now(),
            failures: 0,
            next_start: Instant::now(),
            waiting_since: None,
            log_rd: None,
            log_wr: None,
            log_partial: Vec::new(),
        }
    }
}

struct Init {
    services: Vec<Service>,
    debug: bool,
    boot: Instant,
    sigfd: OwnedFd,
    /// When the data disk is next trimmed (None: never).
    next_trim: Option<Instant>,
    trim_busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Play the Starx animation while shutting down or restarting
    /// (`starx.splash=1` and the program is in the image).
    outro: bool,
}

/// The animation program, in the image.
const SPLASH: &str = "/usr/bin/starx-splash";

/// With the animation on, the desktop does not take the screen before the
/// machine has been up this long (seconds), so the animation has had a moment
/// of its own on it. Measured: without this the desktop starts about 0.6 s into
/// a fast boot, and the animation, which starts at about 0.35 s, gets 0.3 s.
const SPLASH_HOLD_UPTIME: f64 = 0.75;

fn hold_for_splash() {
    for _ in 0..100 {
        let up = std::fs::read_to_string("/proc/uptime").ok().and_then(|s| s.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()));
        match up {
            Some(u) if u < SPLASH_HOLD_UPTIME => std::thread::sleep(Duration::from_millis(10)),
            _ => return,
        }
    }
}

/// First trim this long after boot (`starx.trim=<seconds>`, 0 = never), then
/// once a day.
const TRIM_FIRST: Duration = Duration::from_secs(300);
const TRIM_EVERY: Duration = Duration::from_secs(24 * 3600);

pub fn run(cmd: &Cmdline) -> ! {
    reopen_console();
    // The animation owns the screen: no text on it (the serial line still gets every line).
    if cmd.get("starx.splash") == Some("1") && std::path::Path::new(SPLASH).exists() {
        console::screen_off();
    }
    // First, while descriptor 9 can only be the one stage one left us.
    sys::hold_link_raw(false);
    let boot = Instant::now();
    let sigfd = take_signals();
    // Ctrl+Alt+Del becomes a SIGINT to us -- a clean reboot -- instead of the
    // kernel resetting the machine on the spot.
    unsafe { libc::reboot(libc::LINUX_REBOOT_CMD_CAD_OFF) };

    let version = std::fs::read_to_string("/etc/starx-lite/VERSION")
        .map(|v| v.trim().to_string())
        .unwrap_or_else(|_| "Starx Lite".into());
    say(&format!("{version}: init running"));

    system_setup(cmd);
    let user = match sys::lookup_user("orbit") {
        Some(u) => u,
        None => {
            say("WARNING: there is no user 'orbit' in /etc/passwd; the desktop runs as root");
            User { name: "root".into(), uid: 0, gid: 0, home: "/root".into(), shell: "/bin/bash".into(), groups: vec![0] }
        }
    };
    session_setup(cmd, &user);

    let mut init = Init {
        services: build_services(cmd, &user),
        debug: cmd.flag("starx.debug"),
        boot,
        sigfd,
        next_trim: match cmd.get("starx.trim").map(|v| v.parse::<u64>()) {
            Some(Ok(0)) => None,
            Some(Ok(s)) => Some(boot + Duration::from_secs(s)),
            _ => Some(boot + TRIM_FIRST),
        },
        trim_busy: Default::default(),
        outro: cmd.get("starx.splash") == Some("1") && std::path::Path::new(SPLASH).exists(),
    };
    let _ = sys::mkdir_p(LOG_DIR, 0o755);

    // udev first, and its coldplug finished, before anything that reads its
    // database: libinput ignores a device udev has not processed yet.
    init.start_named("udevd");
    udev_coldplug();
    say(&format!("devices ready ({} ms since init started)", boot.elapsed().as_millis()));

    init.main_loop();
}

// ------------------------------------------------------------------ setup

/// stdin, stdout and stderr on /dev/console. Inherited from the initramfs
/// they point at a node in a filesystem that is gone; reopen them on the real
/// /dev.
fn reopen_console() {
    let path = sys::cstr("/dev/console");
    unsafe {
        let fd = libc::open(path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
        if fd >= 0 {
            for target in 0..3 {
                libc::dup2(fd, target);
            }
            if fd > 2 {
                libc::close(fd);
            }
        }
    }
}

/// Block the signals PID 1 acts on and read them from a signalfd instead, so
/// they arrive in the main loop rather than in a handler.
fn take_signals() -> OwnedFd {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGCHLD, libc::SIGTERM, libc::SIGINT, libc::SIGUSR1, libc::SIGUSR2, libc::SIGPWR, libc::SIGHUP] {
            libc::sigaddset(&mut set, s);
        }
        libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        let fd = libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
        if fd < 0 {
            say(&format!("FATAL: signalfd: {}", std::io::Error::last_os_error()));
            sys::power_off(0xE2);
        }
        OwnedFd::from_raw_fd(fd)
    }
}

fn system_setup(cmd: &Cmdline) {
    let nosuid = libc::MS_NOSUID;
    let mounts: [(&str, &str, &str, libc::c_ulong, &str); 5] = [
        ("devpts", "/dev/pts", "devpts", nosuid | libc::MS_NOEXEC, "gid=5,mode=620,ptmxmode=666"),
        ("tmpfs", "/dev/shm", "tmpfs", nosuid | libc::MS_NODEV, "mode=1777"),
        ("tmpfs", "/run", "tmpfs", nosuid | libc::MS_NODEV, "mode=0755,size=64m"),
        // In RAM, but bounded: anything big belongs in $HOME, which is on disk.
        ("tmpfs", "/tmp", "tmpfs", nosuid | libc::MS_NODEV, "mode=1777,size=256m"),
        ("cgroup2", "/sys/fs/cgroup", "cgroup2", nosuid | libc::MS_NODEV | libc::MS_NOEXEC, ""),
    ];
    for (src, target, fs, flags, opts) in mounts {
        if sys::is_mountpoint(target) {
            continue;
        }
        let _ = sys::mkdir_p(target, 0o755);
        let data = if opts.is_empty() { None } else { Some(opts) };
        if let Err(e) = sys::mount(src, target, fs, flags, data) {
            // cgroup2 is a convenience; say so and carry on.
            say(&format!("could not mount {target} ({fs}): {e}"));
        }
    }
    let _ = sys::mkdir_p(RUN_DIR, 0o755);
    // devtmpfs makes device nodes and nothing else; these links are what
    // `<(...)` in a shell and /dev/stdin in a script rely on.
    for (link, to) in [
        ("/dev/fd", "/proc/self/fd"),
        ("/dev/stdin", "/proc/self/fd/0"),
        ("/dev/stdout", "/proc/self/fd/1"),
        ("/dev/stderr", "/proc/self/fd/2"),
        ("/dev/core", "/proc/kcore"),
    ] {
        if std::fs::symlink_metadata(link).is_err() {
            let _ = sys::symlink(to, link);
        }
    }

    let hostname = std::fs::read_to_string("/etc/hostname")
        .map(|h| h.trim().to_string())
        .ok()
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "orbit".into());
    if let Err(e) = sys::sethostname(&hostname) {
        say(&format!("could not set the hostname: {e}"));
    }
    if let Err(e) = sys::loopback_up() {
        say(&format!("WARNING: loopback is not up ({e}); the browser's proxy will be unreachable"));
    }

    // The clock: the CMOS RTC holds UTC (orbitvm), and the kernel has already
    // read it. The zone comes from the host as starx.tz=<Area/City>.
    // When the host could not name its zone it sends starx.tzoffset=<minutes
    // east of UTC> instead; a whole number of hours has an Etc/GMT zone (whose
    // sign is the POSIX one, the opposite of what people write).
    let zone_ok = |t: &str| !t.contains("..") && std::path::Path::new(&format!("/usr/share/zoneinfo/{t}")).is_file();
    let from_offset = cmd
        .get("starx.tzoffset")
        .and_then(|m| m.parse::<i32>().ok())
        .filter(|m| m % 60 == 0 && m.abs() <= 14 * 60)
        .map(|m| match -m / 60 {
            0 => "UTC".to_string(),
            h => format!("Etc/GMT{h:+}"),
        })
        .filter(|t| zone_ok(t));
    let tz = cmd
        .get("starx.tz")
        .filter(|t| zone_ok(t))
        .map(str::to_string)
        .or(from_offset)
        .unwrap_or_else(|| "UTC".into());
    let tz = tz.as_str();
    let _ = sys::symlink(&format!("/usr/share/zoneinfo/{tz}"), &format!("{RUN_DIR}/localtime"));
    let _ = sys::write(&format!("{RUN_DIR}/timezone"), &format!("{tz}\n"));

    // dbus refuses to start without a machine id. One per machine, kept on
    // the data disk through the overlay.
    let mid = std::fs::read_to_string("/etc/machine-id").unwrap_or_default();
    if mid.trim().len() != 32 {
        let _ = sys::write("/etc/machine-id", &format!("{}\n", sys::random_hex16()));
    }

    for (knob, value) in [
        // zram is fast to swap to, so lean on it rather than drop file cache.
        ("/proc/sys/vm/swappiness", "100"),
        // One page at a time: read-ahead from a RAM disk only wastes it.
        ("/proc/sys/vm/page-cluster", "0"),
        // Firefox and GTK watch a lot of files.
        ("/proc/sys/fs/inotify/max_user_watches", "65536"),
    ] {
        let _ = sys::write_knob(knob, value);
    }

    zram_swap(cmd);
}

/// Compressed swap in RAM. `starx.zram=<MB>` sets the size (default 512, 0
/// for none). The size is how much uncompressed memory it can hold; at the
/// usual 3:1 a full device costs about a third of that in real RAM.
fn zram_swap(cmd: &Cmdline) {
    let mb: u64 = cmd.get("starx.zram").and_then(|v| v.parse().ok()).unwrap_or(512);
    if mb == 0 {
        return;
    }
    if !std::path::Path::new("/sys/block/zram0").exists() {
        say("no zram device; running without swap");
        return;
    }
    // Set the algorithm before the size: it cannot change afterwards.
    if sys::write_knob("/sys/block/zram0/comp_algorithm", "zstd").is_err() {
        say("zram: zstd not available, using the kernel's default compressor");
    }
    if let Err(e) = sys::write_knob("/sys/block/zram0/disksize", &format!("{mb}M")) {
        say(&format!("zram: could not size the device: {e}"));
        return;
    }
    if let Err(e) = mkswap("/dev/zram0", mb << 20) {
        say(&format!("zram: mkswap failed: {e}"));
        return;
    }
    let dev = sys::cstr("/dev/zram0");
    const SWAP_FLAG_PREFER: libc::c_int = 0x8000;
    let rc = unsafe { libc::swapon(dev.as_ptr(), SWAP_FLAG_PREFER | 100) };
    if rc == 0 {
        say(&format!("zram swap on: {mb} MB, zstd"));
    } else {
        say(&format!("zram: swapon failed: {}", std::io::Error::last_os_error()));
    }
}

/// Write a version-1 swap header: the same bytes mkswap(8) writes, so swapon
/// accepts it -- boot code, then the header at 1024, then the signature in
/// the last ten bytes of the first page.
fn mkswap(dev: &str, bytes: u64) -> std::io::Result<()> {
    const PAGE: usize = 4096;
    let pages = bytes / PAGE as u64;
    let mut page = vec![0u8; PAGE];
    page[1024..1028].copy_from_slice(&1u32.to_le_bytes()); // version
    page[1028..1032].copy_from_slice(&((pages - 1) as u32).to_le_bytes()); // last_page
    // nr_badpages = 0, then a UUID at 1036 and a label at 1052.
    let uuid = sys::random_hex16();
    for i in 0..16 {
        page[1036 + i] = u8::from_str_radix(&uuid[i * 2..i * 2 + 2], 16).unwrap_or(0);
    }
    page[1052..1052 + 9].copy_from_slice(b"orbitswap");
    page[PAGE - 10..].copy_from_slice(b"SWAPSPACE2");
    let mut f = std::fs::OpenOptions::new().write(true).open(dev)?;
    f.write_all(&page)?;
    f.sync_all()
}

/// The session user's runtime directory and home.
fn session_setup(cmd: &Cmdline, user: &User) {
    let runtime = format!("/run/user/{}", user.uid);
    // The parent first and open: made implicitly by the line below it would
    // get 0700 too, and the user could not reach its own runtime directory --
    // which is exactly how the session bus failed to start on the first boot.
    let _ = sys::mkdir_p("/run/user", 0o755);
    let _ = sys::chmod("/run/user", 0o755);
    let _ = sys::mkdir_p(&runtime, 0o700);
    let _ = sys::chown(&runtime, user.uid, user.gid);
    let _ = sys::chmod(&runtime, 0o700);

    // A home on a brand-new data disk is empty. Give it the skeleton once.
    let home = &user.home;
    let first = !std::path::Path::new(home).exists();
    let _ = sys::mkdir_p(home, 0o750);
    if first {
        say(&format!("first boot for {}: making {home}", user.name));
        let _ = copy_tree("/etc/skel", home, user);
        for d in ["Downloads", "Documents", "Pictures", ".config", ".cache", ".local/share"] {
            let p = format!("{home}/{d}");
            let _ = sys::mkdir_p(&p, 0o755);
            chown_path_under(home, &p, user);
        }
    }
    let _ = sys::chown(home, user.uid, user.gid);

    // What the rest of the machine (starx-agent, a person in a shell) needs to
    // find the session, in one place.
    let desktops = cmd.get("starx.desktops").unwrap_or("").to_string();
    let _ = sys::write(
        &format!("{RUN_DIR}/session"),
        &format!(
            "user={}\nuid={}\nhome={home}\nruntime_dir={runtime}\ndesktops={desktops}\nfirefox_profile={home}/{FIREFOX_PROFILE}\nmarionette_port={MARIONETTE_PORT}\nproxy=http://127.0.0.1:3128\n",
            user.name, user.uid
        ),
    );
    let _ = sys::write(
        &format!("{RUN_DIR}/desktops"),
        &desktops.split(',').filter(|d| !d.is_empty()).map(|d| format!("{d}\n")).collect::<String>(),
    );
}

fn copy_tree(from: &str, to: &str, user: &User) -> std::io::Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let src = entry.path();
        let dst = format!("{to}/{}", entry.file_name().to_string_lossy());
        let ft = entry.file_type()?;
        if ft.is_dir() {
            let _ = sys::mkdir_p(&dst, 0o755);
            copy_tree(&src.to_string_lossy(), &dst, user)?;
        } else if ft.is_file() {
            std::fs::copy(&src, &dst)?;
        } else if ft.is_symlink() {
            let target = std::fs::read_link(&src)?;
            let _ = std::os::unix::fs::symlink(target, &dst);
        }
        let d = sys::cstr(&dst);
        unsafe { libc::lchown(d.as_ptr(), user.uid, user.gid) };
    }
    Ok(())
}

/// chown every directory from `home` (exclusive) down to `path`.
fn chown_path_under(home: &str, path: &str, user: &User) {
    let mut p = std::path::PathBuf::from(path);
    while p.to_string_lossy().len() > home.len() {
        let _ = sys::chown(&p.to_string_lossy(), user.uid, user.gid);
        if !p.pop() {
            break;
        }
    }
}

fn udev_coldplug() {
    // udevd makes its control socket when it is ready to take events.
    if !sys::wait_for_path("/run/udev/control", Duration::from_secs(5)) {
        say("udevd did not come up; input devices may be missing");
        return;
    }
    for args in [
        &["trigger", "--type=subsystems", "--action=add"][..],
        &["trigger", "--type=devices", "--action=add"][..],
        &["settle", "--timeout=15"][..],
    ] {
        match Command::new("/usr/bin/udevadm")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(s) if s.success() => {}
            Ok(s) => say(&format!("udevadm {}: {s}", args.join(" "))),
            Err(e) => say(&format!("udevadm {}: {e}", args.join(" "))),
        }
    }
}

// --------------------------------------------------------------- services

fn session_env(user: &User, cmd: &Cmdline) -> Vec<(String, String)> {
    let runtime = format!("/run/user/{}", user.uid);
    let mut env: Vec<(String, String)> = vec![
        ("HOME".into(), user.home.clone()),
        ("USER".into(), user.name.clone()),
        ("LOGNAME".into(), user.name.clone()),
        ("SHELL".into(), user.shell.clone()),
        ("PATH".into(), "/usr/local/bin:/usr/bin:/bin:/usr/local/sbin:/usr/sbin:/sbin".into()),
        ("LANG".into(), "C.UTF-8".into()),
        ("XDG_RUNTIME_DIR".into(), runtime.clone()),
        ("DBUS_SESSION_BUS_ADDRESS".into(), format!("unix:path={runtime}/bus")),
        ("XDG_SESSION_TYPE".into(), "wayland".into()),
        ("XDG_CURRENT_DESKTOP".into(), "Starx".into()),
        ("XDG_SEAT".into(), "seat0".into()),
        // seatd, not logind: there is no logind here.
        ("LIBSEAT_BACKEND".into(), "seatd".into()),
        ("XKB_DEFAULT_LAYOUT".into(), "us".into()),
        ("STARX_LITE".into(), "1".into()),
        // Everything that speaks HTTP reaches the internet through
        // starx-agent's proxy; there is no other way out of this machine.
        ("http_proxy".into(), "http://127.0.0.1:3128".into()),
        ("https_proxy".into(), "http://127.0.0.1:3128".into()),
        ("HTTP_PROXY".into(), "http://127.0.0.1:3128".into()),
        ("HTTPS_PROXY".into(), "http://127.0.0.1:3128".into()),
        ("no_proxy".into(), "localhost,127.0.0.1,::1".into()),
        ("NO_PROXY".into(), "localhost,127.0.0.1,::1".into()),
    ];
    if let Some(d) = cmd.get("starx.desktops").filter(|d| !d.is_empty()) {
        env.push(("STARX_DESKTOPS".into(), d.to_string()));
    }
    if let Some(a) = cmd.get("starx.anim") {
        env.push(("STARX_ANIM".into(), a.to_string()));
    }
    // starx.rounded=0 turns the rounded-corner shader off (software rendering pays for it on every frame)
    if let Some(r) = cmd.get("starx.rounded") {
        env.push(("STARX_ROUNDED".into(), r.to_string()));
    }
    // starx.fps=1: the compositor writes a line a second, while anything is moving, saying how
    // many frames it drew and flipped and where the time of a frame went. For measuring; silent
    // otherwise.
    if let Some(f) = cmd.get("starx.fps") {
        env.push(("STARX_FPS".into(), f.to_string()));
    }
    env
}

fn build_services(cmd: &Cmdline, user: &User) -> Vec<Service> {
    let runtime = format!("/run/user/{}", user.uid);
    let senv = session_env(user, cmd);
    let mut list = Vec::new();

    let mut udevd = Service::new("udevd", &["/usr/lib/systemd/systemd-udevd"]);
    udevd.oom_score_adj = -900;
    udevd.enabled = false; // started by hand in run(), before the loop
    list.push(udevd);

    // seatd hands the DRM device and the input devices to the desktop, so the
    // desktop does not have to be root. The socket is group `video`, which
    // the session user is in.
    let mut seatd = Service::new("seatd", &["/usr/sbin/seatd", "-g", "video"]);
    seatd.oom_score_adj = -900;
    list.push(seatd);

    let mut bus = Service::new(
        "dbus",
        &[
            "/usr/bin/dbus-daemon",
            "--session",
            "--nofork",
            "--nopidfile",
            &format!("--address=unix:path={runtime}/bus"),
        ],
    );
    bus.user = Some(user.clone());
    bus.env = senv.clone();
    bus.oom_score_adj = -500;
    list.push(bus);

    let mut desktop = Service::new("desktop", &["/usr/bin/starx-compositor", "--drm"]);
    desktop.user = Some(user.clone());
    desktop.env = senv.clone();
    desktop.cwd = user.home.clone();
    desktop.needs = vec!["/run/seatd.sock".into(), format!("{runtime}/bus")];
    desktop.oom_score_adj = -500;
    list.push(desktop);

    // Firefox does not start with the machine: it starts when somebody opens it (the bar's icon, or a bot's browser.* / ui.launch via
    // starx-agent), and the bar shows its icon glowing while it runs. starx.autobrowser=1 brings the old behaviour back.
    if std::path::Path::new("/opt/firefox/firefox").exists() && cmd.flag("starx.autobrowser") && !cmd.flag("starx.nobrowser") {
        let profile = format!("{}/{FIREFOX_PROFILE}", user.home);
        let mut ff = Service::new(
            "firefox",
            &["/opt/firefox/firefox", "--marionette", "--profile", &profile],
        );
        ff.user = Some(user.clone());
        ff.env = senv.clone();
        ff.env.extend([
            ("MOZ_ENABLE_WAYLAND".into(), "1".into()),
            ("GDK_BACKEND".into(), "wayland".into()),
            ("GTK_THEME".into(), "Adwaita:dark".into()),
            ("MOZ_CRASHREPORTER_DISABLE".into(), "1".into()),
            ("MOZ_CRASHREPORTER".into(), "0".into()),
            // A release Firefox ignores services.settings.server (user.js
            // points it at an inert data: URL) unless this is set, and keeps
            // retrying firefox.settings.services.mozilla.com instead --
            // measured: 110 attempts in its first 150 s on this machine.
            ("MOZ_REMOTE_SETTINGS_DEVTOOLS".into(), "1".into()),
        ]);
        ff.cwd = user.home.clone();
        ff.wayland = true;
        ff.restart = Restart::OnFailure;
        ff.prepare = Some(prepare_firefox_profile);
        list.push(ff);
    }

    // starx.noagent=1 leaves the Orbit link idle: for tests that must not
    // reach anything outside the machine.
    if std::path::Path::new("/usr/bin/starx-agent").exists() && !cmd.flag("starx.noagent") {
        let mut agent = Service::new("starx-agent", &["/usr/bin/starx-agent"]);
        agent.env = senv.clone();
        agent.env.retain(|(k, _)| !k.to_lowercase().ends_with("_proxy"));
        agent.env.push(("HOME".into(), "/root".into()));
        agent.needs = vec!["/dev/hvc0".into()];
        agent.oom_score_adj = -900;
        list.push(agent);
    }

    // Live updates (starx.update=1): a signed bundle left in the session user's
    // incoming folder is checked and put in place without stopping or pausing
    // anything, at the lowest priority the machine has. Off unless asked for, and
    // only where the image carries the program and the key that bundles must be
    // signed with (the bots' machines have neither). See crates/starx-update.
    if cmd.flag("starx.update") && std::path::Path::new(UPDATE).exists() && std::path::Path::new(UPDATE_KEY).exists() {
        let incoming = format!("{}/.local/state/starx-update/incoming", user.home);
        let mut upd = Service::new(
            "starx-update",
            &[UPDATE, "daemon", "--state", UPDATE_STATE, "--incoming", &incoming, "--runtime-dir", &runtime, "--pubfile", UPDATE_KEY, "--log", "/var/log/starx-update.log"],
        );
        upd.env = vec![("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()), ("HOME".into(), "/root".into()), ("LANG".into(), "C.UTF-8".into())];
        // The first to go if memory runs short: an update can wait, a desktop cannot.
        upd.oom_score_adj = 300;
        upd.prepare = Some(prepare_update);
        list.push(upd);
    }

    // A root shell on the serial line, for tests and for looking around. Off
    // unless asked for: COM1 is the boot log, not a login.
    if cmd.flag("starx.shell") {
        let mut sh = Service::new("serial-shell", &["/bin/bash", "-l"]);
        sh.tty = Some(cmd.get("starx.shelltty").unwrap_or("/dev/ttyS0").to_string());
        sh.cwd = "/root".into();
        sh.env = vec![
            ("HOME".into(), "/root".into()),
            ("USER".into(), "root".into()),
            ("PATH".into(), "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()),
            ("TERM".into(), "vt100".into()),
            ("LANG".into(), "C.UTF-8".into()),
            ("XDG_RUNTIME_DIR".into(), runtime.clone()),
        ];
        list.push(sh);
    }
    list
}

/// The update service: its program, the public key bundles are checked against
/// (in the image, where a bundle cannot replace it), and where it keeps what it
/// needs to undo an update.
const UPDATE: &str = "/usr/bin/starx-update";
const UPDATE_KEY: &str = "/etc/starx/update.pub";
const UPDATE_STATE: &str = "/var/lib/starx-update";

/// Before each start: the folder bundles are left in belongs to the session
/// user, because that is who the Orbit link and a person's own tools write as;
/// the service, which is root, copies a bundle out before it trusts it.
fn prepare_update(svc: &Service) {
    let _ = sys::mkdir_p("/var/log", 0o755);
    let _ = sys::mkdir_p(UPDATE_STATE, 0o700);
    let Some(i) = svc.argv.iter().position(|a| a == "--incoming") else { return };
    let Some(dir) = svc.argv.get(i + 1) else { return };
    let Some(user) = sys::lookup_user("orbit") else { return };
    let _ = sys::mkdir_p(dir, 0o755);
    chown_path_under(&user.home, dir, &user);
}

/// Orbit's Firefox profile: made from the template the first time, and its
/// user.js re-laid on every start, so the settings this machine depends on
/// (one content process, the proxy, Marionette, no telemetry) cannot drift.
fn prepare_firefox_profile(svc: &Service) {
    let Some(user) = &svc.user else { return };
    let profile = format!("{}/{FIREFOX_PROFILE}", user.home);
    let fresh = !std::path::Path::new(&profile).exists();
    let _ = sys::mkdir_p(&profile, 0o700);
    chown_path_under(&user.home, &profile, user);
    if fresh {
        let _ = copy_tree(PROFILE_TEMPLATE, &profile, user);
    } else if let Ok(js) = std::fs::read(format!("{PROFILE_TEMPLATE}/user.js")) {
        let dst = format!("{profile}/user.js");
        if std::fs::read(&dst).ok().as_deref() != Some(&js[..]) {
            let _ = std::fs::write(&dst, js);
            let _ = sys::chown(&dst, user.uid, user.gid);
        }
    }
    // A Firefox killed with the machine leaves its lock behind and then
    // refuses the profile at the next start ("already running").
    for lock in ["lock", ".parentlock"] {
        let _ = std::fs::remove_file(format!("{profile}/{lock}"));
    }
}

/// The desktop's Wayland socket, if it has made one.
fn find_wayland(runtime: &str) -> Option<String> {
    use std::os::unix::fs::FileTypeExt;
    let mut names: Vec<String> = std::fs::read_dir(runtime)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_socket()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("starx-") && !n.ends_with("-ctl"))
        .collect();
    names.sort();
    names.into_iter().next()
}

impl Init {
    fn start_named(&mut self, name: &str) {
        if let Some(i) = self.services.iter().position(|s| s.name == name) {
            self.services[i].enabled = true;
            self.spawn(i);
        }
    }

    fn spawn(&mut self, i: usize) {
        if self.outro && self.services[i].name == "desktop" {
            hold_for_splash();
        }
        let debug = self.debug;
        let svc = &mut self.services[i];
        if let Some(prep) = svc.prepare {
            prep(svc);
        }
        let mut c = Command::new(&svc.argv[0]);
        c.args(&svc.argv[1..]).env_clear().current_dir(&svc.cwd);
        for (k, v) in &svc.env {
            c.env(k, v);
        }
        if svc.wayland {
            let runtime = svc
                .env
                .iter()
                .find(|(k, _)| k == "XDG_RUNTIME_DIR")
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            if let Some(name) = find_wayland(&runtime) {
                c.env("WAYLAND_DISPLAY", name);
            }
        }

        if let Some(tty) = &svc.tty {
            let open = |p: &str| std::fs::OpenOptions::new().read(true).write(true).open(p);
            match (open(tty), open(tty), open(tty)) {
                (Ok(a), Ok(b), Ok(d)) => {
                    c.stdin(Stdio::from(a)).stdout(Stdio::from(b)).stderr(Stdio::from(d));
                }
                _ => {
                    say(&format!("{}: cannot open {tty}", svc.name));
                    svc.enabled = false;
                    return;
                }
            }
        } else {
            if svc.log_wr.is_none() {
                match make_pipe() {
                    Ok((r, w)) => {
                        svc.log_rd = Some(r);
                        svc.log_wr = Some(w);
                    }
                    Err(e) => say(&format!("{}: no log pipe: {e}", svc.name)),
                }
            }
            c.stdin(Stdio::null());
            match svc.log_wr.as_ref().and_then(|w| w.try_clone().ok()) {
                Some(w) => {
                    let w2 = w.try_clone().ok();
                    c.stdout(Stdio::from(w));
                    match w2 {
                        Some(w2) => c.stderr(Stdio::from(w2)),
                        None => c.stderr(Stdio::null()),
                    };
                }
                None => {
                    c.stdout(Stdio::null()).stderr(Stdio::null());
                }
            }
        }

        // Worked out here rather than in the child: after fork the child
        // should only make system calls.
        let ids: Option<(Vec<libc::gid_t>, libc::gid_t, libc::uid_t)> = svc
            .user
            .as_ref()
            .map(|u| (u.groups.iter().map(|g| *g as libc::gid_t).collect(), u.gid, u.uid));
        let with_tty = svc.tty.is_some();
        unsafe {
            c.pre_exec(move || {
                // Signals blocked in PID 1 stay blocked across fork and exec
                // unless undone here, and a child that can never receive
                // SIGTERM cannot be shut down.
                let mut empty: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut empty);
                libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
                // Its own session and process group, so stopping it reaches
                // everything it started.
                libc::setsid();
                if with_tty {
                    libc::ioctl(0, libc::TIOCSCTTY as _, 1);
                }
                if let Some((groups, gid, uid)) = &ids {
                    if libc::setgroups(groups.len() as _, groups.as_ptr()) != 0
                        || libc::setgid(*gid) != 0
                        || libc::setuid(*uid) != 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }

        match c.spawn() {
            Ok(child) => {
                let pid = child.id() as i32;
                // The Child handle is dropped without waiting: PID 1 reaps
                // everything itself, from SIGCHLD.
                std::mem::forget(child);
                svc.pid = Some(pid);
                svc.started = Instant::now();
                svc.waiting_since = None;
                if svc.oom_score_adj != 0 {
                    let _ = sys::write_knob(&format!("/proc/{pid}/oom_score_adj"), &svc.oom_score_adj.to_string());
                }
                let line = format!("started {} (pid {pid})", svc.name);
                if debug || svc.failures > 0 || svc.name == "desktop" {
                    say(&line);
                }
                log_line(svc.name, &line);
            }
            Err(e) => {
                say(&format!("could not start {}: {e}", svc.name));
                svc.failures += 1;
                svc.next_start = Instant::now() + backoff(svc.failures);
            }
        }
    }

    fn main_loop(&mut self) -> ! {
        let mut session_noted = false;
        loop {
            let now = Instant::now();
            // Start whatever is due and ready.
            let mut wake: Option<Duration> = None;
            for i in 0..self.services.len() {
                let s = &mut self.services[i];
                if !s.enabled || s.pid.is_some() {
                    continue;
                }
                if s.next_start > now {
                    let left = s.next_start - now;
                    wake = Some(wake.map_or(left, |w| w.min(left)));
                    continue;
                }
                let runtime = s.env.iter().find(|(k, _)| k == "XDG_RUNTIME_DIR").map(|(_, v)| v.clone());
                let missing = s.needs.iter().find(|p| !std::path::Path::new(p).exists()).cloned().or_else(|| {
                    if s.wayland && find_wayland(runtime.as_deref().unwrap_or("")).is_none() {
                        Some("the desktop's Wayland socket".into())
                    } else {
                        None
                    }
                });
                if let Some(what) = missing {
                    let since = *s.waiting_since.get_or_insert(now);
                    if now - since > Duration::from_secs(30) {
                        say(&format!("{} is still waiting for {what}", s.name));
                        s.waiting_since = Some(now);
                    }
                    let poll = Duration::from_millis(100);
                    wake = Some(wake.map_or(poll, |w| w.min(poll)));
                    continue;
                }
                self.spawn(i);
            }

            if !session_noted {
                if let Some(d) = self.services.iter().find(|s| s.name == "desktop") {
                    let runtime = d.env.iter().find(|(k, _)| k == "XDG_RUNTIME_DIR").map(|(_, v)| v.clone()).unwrap_or_default();
                    if let Some(sock) = find_wayland(&runtime) {
                        session_noted = true;
                        console::screen_off();
                        let mut session = std::fs::read_to_string(format!("{RUN_DIR}/session")).unwrap_or_default();
                        session.push_str(&format!("wayland_display={sock}\ncontrol_socket={runtime}/{sock}-ctl\n"));
                        let _ = sys::write(&format!("{RUN_DIR}/session"), &session);
                        say(&format!(
                            "desktop is up on {sock} ({:.1} s after init started)",
                            self.boot.elapsed().as_secs_f32()
                        ));
                    }
                }
            }

            if let Some(at) = self.next_trim {
                if at <= now {
                    self.next_trim = Some(now + TRIM_EVERY);
                    start_trim(&self.trim_busy);
                } else {
                    let left = at - now;
                    wake = Some(wake.map_or(left, |w| w.min(left)));
                }
            }

            // Wait for a signal, some output, or the next start that is due.
            let mut fds = vec![libc::pollfd { fd: self.sigfd.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
            let mut owners = vec![usize::MAX];
            for (i, s) in self.services.iter().enumerate() {
                if let Some(r) = &s.log_rd {
                    fds.push(libc::pollfd { fd: r.as_raw_fd(), events: libc::POLLIN, revents: 0 });
                    owners.push(i);
                }
            }
            let timeout = wake.map_or(-1, |w| w.as_millis().clamp(1, 60_000) as i32);
            let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
            if n <= 0 {
                continue;
            }
            for (k, pfd) in fds.iter().enumerate() {
                if pfd.revents == 0 {
                    continue;
                }
                if owners[k] == usize::MAX {
                    self.read_signals();
                } else {
                    self.read_log(owners[k]);
                }
            }
        }
    }

    fn read_signals(&mut self) {
        loop {
            let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
            let n = unsafe {
                libc::read(
                    self.sigfd.as_raw_fd(),
                    &mut info as *mut _ as *mut libc::c_void,
                    std::mem::size_of::<libc::signalfd_siginfo>(),
                )
            };
            if n != std::mem::size_of::<libc::signalfd_siginfo>() as isize {
                return;
            }
            match info.ssi_signo as i32 {
                libc::SIGCHLD => self.reap(),
                libc::SIGUSR2 | libc::SIGPWR | libc::SIGUSR1 => self.shutdown(false),
                libc::SIGTERM | libc::SIGINT => self.shutdown(true),
                libc::SIGHUP => say("SIGHUP: nothing to reload"),
                _ => {}
            }
        }
    }

    fn reap(&mut self) {
        loop {
            let mut status = 0;
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid <= 0 {
                return;
            }
            let Some(i) = self.services.iter().position(|s| s.pid == Some(pid)) else {
                continue; // an orphan, reaped by having waited on it
            };
            let svc = &mut self.services[i];
            svc.pid = None;
            let ran = svc.started.elapsed();
            let how = describe(status);
            let clean = libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0;
            if ran > Duration::from_secs(60) {
                svc.failures = 0;
            }
            let restart = match svc.restart {
                Restart::Always => true,
                Restart::OnFailure => !clean,
            };
            if restart {
                svc.failures += 1;
                let delay = backoff(svc.failures);
                svc.next_start = Instant::now() + delay;
                let line = format!("{} {how} after {:.1} s; starting it again in {} s", svc.name, ran.as_secs_f32(), delay.as_secs());
                say(&line);
                log_line(svc.name, &line);
            } else {
                svc.enabled = false;
                let line = format!("{} {how}; not restarting it", svc.name);
                say(&line);
                log_line(svc.name, &line);
            }
        }
    }

    fn read_log(&mut self, i: usize) {
        let debug = self.debug;
        let svc = &mut self.services[i];
        let Some(fd) = &svc.log_rd else { return };
        let mut buf = [0u8; 8192];
        loop {
            let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n <= 0 {
                break;
            }
            svc.log_partial.extend_from_slice(&buf[..n as usize]);
        }
        // Whole lines only; a partial one waits for the rest, unless it has
        // grown absurd, in which case it is a line.
        while let Some(nl) = svc.log_partial.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = svc.log_partial.drain(..=nl).collect();
            let text = String::from_utf8_lossy(&line[..line.len() - 1]).into_owned();
            log_line(svc.name, &text);
            if debug {
                println!("[{}] {text}", svc.name);
            }
        }
        if svc.log_partial.len() > 16384 {
            let text = String::from_utf8_lossy(&svc.log_partial).into_owned();
            svc.log_partial.clear();
            log_line(svc.name, &text);
        }
    }

    /// Stop everything and turn the machine off (or restart it).
    fn shutdown(&mut self, reboot: bool) -> ! {
        say(if reboot { "restarting" } else { "powering off" });

        // The animation, if this machine has it: the desktop goes first, so the
        // screen is free for it, then the animation plays while the rest of the
        // machine is stopped. It is waited for below, before anything is killed
        // that is not a service, and it ends by itself after OUTRO_SECS.
        let mut outro = None;
        if self.outro {
            if let Some(d) = self.services.iter_mut().find(|s| s.name == "desktop") {
                if let Some(pid) = d.pid {
                    unsafe {
                        libc::kill(-pid, libc::SIGTERM);
                        libc::kill(pid, libc::SIGTERM);
                    }
                    let deadline = Instant::now() + Duration::from_millis(2500);
                    while Instant::now() < deadline {
                        let r = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
                        if r == pid || r == -1 {
                            d.pid = None;
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
            match Command::new(SPLASH).arg("--outro").stdin(Stdio::null()).stdout(Stdio::null()).spawn() {
                Ok(c) => outro = Some(c),
                Err(e) => say(&format!("shutdown animation not started: {e}")),
            }
        }

        // Services in the reverse of the order they started, each with its
        // whole process group, then a grace period.
        for s in self.services.iter().rev() {
            if let Some(pid) = s.pid {
                unsafe { libc::kill(-pid, libc::SIGTERM) };
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && self.services.iter().any(|s| s.pid.is_some()) {
            let mut status = 0;
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid > 0 {
                for s in self.services.iter_mut() {
                    if s.pid == Some(pid) {
                        s.pid = None;
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        // Let the animation finish before the sweep below would end it.
        if let Some(mut c) = outro {
            let deadline = Instant::now() + Duration::from_millis(2500);
            loop {
                match c.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                    _ => {
                        let _ = c.kill();
                        let _ = c.wait();
                        break;
                    }
                }
            }
        }

        // Whatever is left, everywhere.
        unsafe { libc::kill(-1, libc::SIGTERM) };
        std::thread::sleep(Duration::from_millis(500));
        unsafe { libc::kill(-1, libc::SIGKILL) };
        while unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } > 0 {}

        let z = sys::cstr("/dev/zram0");
        unsafe {
            libc::swapoff(z.as_ptr());
            libc::sync();
        }
        let _ = sys::umount("/home", libc::MNT_DETACH);
        // The data disk read-only, so a power-off right after this cannot
        // leave it needing its journal replayed. The overlay above it may
        // keep it busy; a sync is the fallback and has already happened.
        let _ = sys::mount("", "/data", "", libc::MS_REMOUNT | libc::MS_RDONLY, None);
        unsafe { libc::sync() };
        say(&format!("{} after {:.0} s up", if reboot { "rebooting" } else { "off" }, self.boot.elapsed().as_secs_f32()));
        if reboot {
            sys::reboot()
        } else {
            sys::power_off(0)
        }
    }
}

/// Tell the data disk which blocks are free (FITRIM, what `fstrim` does).
/// orbitvm turns discarded blocks into holes in the sparse disk file, so
/// without this a file deleted inside the machine keeps its space on the
/// host for good. On a thread: the first trim of a big disk can take a
/// while, and PID 1 must keep reaping and restarting meanwhile.
fn start_trim(busy: &std::sync::Arc<std::sync::atomic::AtomicBool>) {
    use std::sync::atomic::Ordering;
    if busy.swap(true, Ordering::SeqCst) {
        return;
    }
    let flag = busy.clone();
    let spawned = std::thread::Builder::new().name("trim".into()).spawn(move || {
        let line = match trim("/data") {
            // ext4 forgets what it trimmed at each mount, so the first trim
            // after boot covers every free block, not just newly freed ones.
            Ok(Some(bytes)) => format!("trimmed /data: {} MB of free space passed to the disk", bytes >> 20),
            Ok(None) => "trim skipped: /data is not on the data disk (changes are in memory)".into(),
            Err(e) => format!("trim of /data failed: {e}"),
        };
        log_line("trim", &line);
        flag.store(false, Ordering::SeqCst);
    });
    if spawned.is_err() {
        busy.store(false, Ordering::SeqCst);
    }
}

/// Bytes trimmed, or None when `path` is not an ext4 filesystem.
fn trim(path: &str) -> std::io::Result<Option<u64>> {
    const EXT4_SUPER_MAGIC: i64 = 0xEF53;
    // _IOWR('X', 121, struct fstrim_range)
    const FITRIM: libc::c_ulong = 0xC018_5879;
    #[repr(C)]
    struct FstrimRange {
        start: u64,
        len: u64,
        minlen: u64,
    }
    let c = sys::cstr(path);
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if st.f_type as i64 != EXT4_SUPER_MAGIC {
        return Ok(None);
    }
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut range = FstrimRange { start: 0, len: u64::MAX, minlen: 0 };
    if unsafe { libc::ioctl(fd.as_raw_fd(), FITRIM as _, &mut range) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // The kernel writes back how much it trimmed in `len`.
    Ok(Some(range.len))
}

fn backoff(failures: u32) -> Duration {
    Duration::from_secs(1u64 << failures.saturating_sub(1).min(5)).min(Duration::from_secs(30))
}

fn describe(status: i32) -> String {
    if libc::WIFEXITED(status) {
        format!("exited with {}", libc::WEXITSTATUS(status))
    } else if libc::WIFSIGNALED(status) {
        format!("was killed by signal {}", libc::WTERMSIG(status))
    } else {
        format!("stopped (status {status:#x})")
    }
}

fn make_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    unsafe {
        let fl = libc::fcntl(fds[0], libc::F_GETFL);
        libc::fcntl(fds[0], libc::F_SETFL, fl | libc::O_NONBLOCK);
        Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
    }
}

/// One line into `<LOG_DIR>/<name>.log`, stamped with seconds since boot.
fn log_line(name: &str, text: &str) {
    let path = format!("{LOG_DIR}/{name}.log");
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > LOG_MAX {
            let _ = std::fs::rename(&path, format!("{path}.1"));
        }
    }
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "[{:>6}.{:03}] {text}", ts.tv_sec, ts.tv_nsec / 1_000_000);
    }
}
