//! Real system readings and the clock.
//!
//! Everything here comes from the kernel. Nothing is invented — a bar that
//! displays a number it did not measure is worse than one that omits it.

use std::fmt::Write as _;

/// CPU busy/total jiffies, for differencing between samples.
#[derive(Clone, Copy, Default)]
struct CpuSample {
    busy: u64,
    total: u64,
}

fn read_cpu() -> Option<CpuSample> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let line = stat.lines().next()?;
    let mut fields = line.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let vals: Vec<u64> = fields.filter_map(|v| v.parse().ok()).collect();
    if vals.len() < 4 {
        return None;
    }
    let total: u64 = vals.iter().sum();
    // Fields 3 and 4 are idle and iowait; everything else is work.
    let idle = vals[3] + vals.get(4).copied().unwrap_or(0);
    Some(CpuSample { busy: total.saturating_sub(idle), total })
}

/// How the machine is connected, as far as the kernel will say without asking
/// a daemon.
///
/// Read from `/sys/class/net` and `/proc/net/wireless`, so it needs no
/// NetworkManager, no D-Bus and no process per poll. The bar had nothing about
/// the network on it at all, which on a machine whose whole point is that it
/// installs real software is the one reading you most want at a glance.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Link {
    /// Nothing is up. Not "no cable" and not "no signal": those are different
    /// facts and the bar does not know which, so it says the one it does know.
    #[default]
    Offline,
    Wired,
    /// Wireless, with signal in bars from 0 to 3.
    ///
    /// `None` when an interface is associated but `/proc/net/wireless` will
    /// not say how well -- which happens on some drivers and on every
    /// `mac80211_hwsim` radio. Drawn as connected with the strength unstated,
    /// because inventing three bars is exactly the thing this file will not
    /// do.
    Wireless { bars: Option<u8> },
}

/// The bars a link quality is worth.
///
/// `/proc/net/wireless` reports quality out of a driver-defined maximum which
/// is 70 on every mac80211 driver. Kept as a function so the arithmetic can be
/// checked without a radio.
pub fn bars_for(quality: f32, max: f32) -> u8 {
    if max <= 0.0 {
        return 0;
    }
    let f = (quality / max).clamp(0.0, 1.0);
    // Ceiling above zero: a link that is up and weak is one bar, never none.
    // Zero bars is reserved for a quality genuinely reported as zero, which
    // reads as "associated and going nowhere" -- a real state, and a different
    // one from "faint".
    if f <= 0.0 {
        0
    } else {
        ((f * 3.0).ceil() as u8).clamp(1, 3)
    }
}

/// The interfaces the kernel has, filtered to ones that are real hardware.
///
/// `lo` is skipped, and so is every bridge, veth and tunnel: they have no
/// `device` symlink, because they are not devices. Without that filter a
/// machine running containers reports itself online through `docker0` while
/// its actual network is unplugged.
fn links() -> Vec<Link> {
    let mut out = Vec::new();
    let Ok(dir) = std::fs::read_dir("/sys/class/net") else {
        return out;
    };
    let quality = wireless_quality();
    for e in dir.flatten() {
        let path = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if name == "lo" || !path.join("device").exists() {
            continue;
        }
        let up = std::fs::read_to_string(path.join("operstate"))
            .map(|s| s.trim() == "up")
            .unwrap_or(false);
        if !up {
            continue;
        }
        if path.join("wireless").exists() || path.join("phy80211").exists() {
            out.push(Link::Wireless {
                bars: quality.iter().find(|(n, _)| *n == name).map(|(_, q)| *q),
            });
        } else {
            out.push(Link::Wired);
        }
    }
    out
}

/// Signal per wireless interface, in bars.
fn wireless_quality() -> Vec<(String, u8)> {
    let Ok(text) = std::fs::read_to_string("/proc/net/wireless") else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| {
            // "  wlan0: 0000   70.  -40.  -256 ..." -- the name, then status,
            // then quality. The trailing dots mean "updated", and parse() will
            // not have them.
            let (name, rest) = l.split_once(':')?;
            let q: f32 = rest.split_whitespace().nth(1)?.trim_end_matches('.').parse().ok()?;
            Some((name.trim().to_string(), bars_for(q, 70.0)))
        })
        .collect()
}

/// What to show when there is more than one.
///
/// Wired wins over wireless: when both are up, the cable is the connection in
/// use, and a bar showing three wifi bars beside a plugged-in machine is
/// telling you about a radio you are not using.
pub fn strongest(links: &[Link]) -> Link {
    if links.contains(&Link::Wired) {
        return Link::Wired;
    }
    links
        .iter()
        .filter(|l| matches!(l, Link::Wireless { .. }))
        .copied()
        // The best of them, with an unknown strength counting as better than a
        // measured weak one: it is associated, and the alternative is telling
        // somebody they have one bar when nothing measured one bar.
        .max_by_key(|l| match l {
            Link::Wireless { bars: None } => 4,
            Link::Wireless { bars: Some(b) } => *b,
            _ => 0,
        })
        .unwrap_or(Link::Offline)
}

pub struct Stats {
    pub cpu_pct: f32,
    pub mem_used_gb: f32,
    pub mem_total_gb: f32,
    /// Loudness as a percentage, and whether it is muted.
    ///
    /// None when there is no sound server to ask — the bar then shows no volume
    /// at all, which is the honest answer on a machine with no audio, and what
    /// a development session outside the image sees.
    pub volume: Option<u8>,
    pub muted: bool,
    /// How the machine is connected. Read from /sys every refresh.
    pub link: Link,
    prev: CpuSample,
    /// Volume is read by asking WirePlumber, which means a process per poll.
    /// Once a second is fine for a number that only a person changes; the CPU
    /// figure next to it is read from /proc and can be cheap.
    last_volume: Option<std::time::Instant>,
    /// What the last read found: `None` before there has been one, `Some(None)`
    /// when there is no sound server, and the figures when there is.
    ///
    /// Read on a thread of its own and left here, because waiting for a child
    /// process on the thread that paints is a frame skipped every second -- the
    /// clock's own tick, in every animation the shell has ever run. The shell
    /// asks for the volume from inside `draw`, and `wpctl` takes as long as
    /// WirePlumber takes to answer, which on a busy machine is not short.
    volume_slot: std::sync::Arc<std::sync::Mutex<Option<Option<(u8, bool)>>>>,
    volume_busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Stats {
    pub fn new() -> Self {
        Self {
            cpu_pct: 0.0,
            mem_used_gb: 0.0,
            mem_total_gb: 0.0,
            volume: None,
            muted: false,
            link: Link::Offline,
            prev: read_cpu().unwrap_or_default(),
            last_volume: None,
            volume_slot: Default::default(),
            volume_busy: Default::default(),
        }
    }

    pub fn refresh(&mut self) {
        if let Some(now) = read_cpu() {
            let dt = now.total.saturating_sub(self.prev.total);
            let db = now.busy.saturating_sub(self.prev.busy);
            if dt > 0 {
                self.cpu_pct = (db as f32 / dt as f32 * 100.0).clamp(0.0, 100.0);
            }
            self.prev = now;
        }

        if let Ok(mi) = std::fs::read_to_string("/proc/meminfo") {
            let field = |name: &str| -> Option<f32> {
                mi.lines()
                    .find(|l| l.starts_with(name))?
                    .split_whitespace()
                    .nth(1)?
                    .parse::<f32>()
                    .ok()
                    .map(|kb| kb / 1024.0 / 1024.0)
            };
            // MemAvailable is the honest figure — MemFree alone ignores
            // reclaimable cache and badly overstates usage.
            if let (Some(total), Some(avail)) = (field("MemTotal:"), field("MemAvailable:")) {
                self.mem_total_gb = total;
                self.mem_used_gb = (total - avail).max(0.0);
            }
        }

        // Two small reads of /sys and one of /proc. Unlike volume this needs
        // no process, so it can be done at the same rate as the load figure
        // rather than on a timer of its own.
        self.link = strongest(&links());
    }

    /// Load as a fraction, for a meter rather than a sentence.
    pub fn cpu_frac(&self) -> f32 {
        (self.cpu_pct / 100.0).clamp(0.0, 1.0)
    }

    /// Memory in use as a fraction of what there is.
    ///
    /// The bar used to say "RAM 2.5G", which is a number you cannot act on
    /// without knowing the second one. A fraction is the thing being asked
    /// about; the gigabytes stay beside it for when the fraction is not
    /// enough.
    pub fn mem_frac(&self) -> f32 {
        if self.mem_total_gb > 0.0 {
            (self.mem_used_gb / self.mem_total_gb).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// Just the number. The meter beside it says which reading it is, so the
    /// word in front was costing thirty pixels to repeat what a colour
    /// already said.
    pub fn cpu_value(&self) -> String {
        let mut s = String::new();
        let _ = write!(s, "{:.0}%", self.cpu_pct);
        s
    }

    pub fn mem_value(&self) -> String {
        let mut s = String::new();
        let _ = write!(s, "{:.1}G", self.mem_used_gb);
        s
    }

    pub fn volume_label(&self) -> Option<String> {
        let v = self.volume?;
        Some(if self.muted {
            "Muted".to_string()
        } else {
            format!("Vol {v}%")
        })
    }

    /// Read the volume now, and wait for the answer.
    ///
    /// For the moment after a person has changed it: the label has to say what
    /// they just did, and that is worth the few milliseconds. The once-a-second
    /// poll must not do this -- see `refresh_volume`.
    pub fn refresh_volume_now(&mut self) {
        let read = read_volume();
        match read {
            Some((v, muted)) => {
                self.volume = Some(v);
                self.muted = muted;
            }
            None => self.volume = None,
        }
        // Left where the poll will find it too, so a read that was already in
        // flight does not put the old number back a moment later.
        if let Ok(mut g) = self.volume_slot.lock() {
            *g = Some(read);
        }
        self.last_volume = Some(std::time::Instant::now());
    }

    /// Pick up the volume the last read found, and start the next read if it is
    /// due -- at most once a second, and never waiting for it.
    pub fn refresh_volume(&mut self) {
        use std::sync::atomic::Ordering;
        let found = self.volume_slot.lock().map(|g| *g).unwrap_or(None);
        match found {
            Some(Some((v, muted))) => {
                self.volume = Some(v);
                self.muted = muted;
            }
            Some(None) => self.volume = None,
            None => {}
        }

        let due = self
            .last_volume
            .is_none_or(|t| t.elapsed() >= std::time::Duration::from_millis(900));
        if !due || self.volume_busy.swap(true, Ordering::AcqRel) {
            return;
        }
        self.last_volume = Some(std::time::Instant::now());
        let (slot, busy) = (self.volume_slot.clone(), self.volume_busy.clone());
        let spawned = std::thread::Builder::new().name("volume".into()).spawn(move || {
            let read = read_volume();
            if let Ok(mut g) = slot.lock() {
                *g = Some(read);
            }
            busy.store(false, Ordering::Release);
        });
        if spawned.is_err() {
            // No thread to be had: try again next time rather than never.
            self.volume_busy.store(false, Ordering::Release);
        }
    }
}

/// Ask WirePlumber what the default sink is set to.
///
/// `wpctl` prints "Volume: 0.65", with " [MUTED]" appended when it is muted.
fn read_volume() -> Option<(u8, bool)> {
    let out = std::process::Command::new("wpctl")
        .args(["get-volume", "@DEFAULT_AUDIO_SINK@"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let after = text.split("Volume:").nth(1)?;
    let number = after.split_whitespace().next()?;
    let fraction: f32 = number.parse().ok()?;
    Some((
        (fraction * 100.0).round().clamp(0.0, 150.0) as u8,
        text.contains("MUTED"),
    ))
}

/// Change the volume by a step, or toggle mute.
///
/// Fire and forget: the number shown comes from the next poll rather than from
/// what was asked for, so what the bar reports is always what the sound server
/// actually did.
pub fn nudge_volume(delta: i32) {
    let arg = if delta >= 0 {
        format!("{}%+", delta)
    } else {
        format!("{}%-", -delta)
    };
    let _ = std::process::Command::new("wpctl")
        .args(["set-volume", "-l", "1.5", "@DEFAULT_AUDIO_SINK@", &arg])
        .status();
}

pub fn toggle_mute() {
    let _ = std::process::Command::new("wpctl")
        .args(["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"])
        .status();
}

/// Local time as `("HH:MM:SS", "Wed 10 Sep")`.
///
/// `localtime_r` rather than plain `SystemTime`, so the displayed time is the
/// machine's timezone and not UTC.
///
/// The date was `2026/09/10`, which is the one part of it nobody reads: the
/// year is not in question, and the number of the month is a thing you have to
/// convert. The day of the week is what a person actually glances at a clock
/// for once they know the time, and it costs nothing to show -- the chip is
/// sized by the time above it, which is bold and half again as large, so the
/// date has room to spare either way.
pub fn clock(hour24: bool) -> (String, String) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);

    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs, &mut tm) };

    let mut time = String::new();
    if hour24 {
        let _ = write!(time, "{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec);
    } else {
        // 0 and 12 both display as 12; the rest wrap.
        let h = match tm.tm_hour % 12 {
            0 => 12,
            h => h,
        };
        let suffix = if tm.tm_hour < 12 { "AM" } else { "PM" };
        let _ = write!(time, "{}:{:02}:{:02} {}", h, tm.tm_min, tm.tm_sec, suffix);
    }
    // Indexed rather than matched, and clamped rather than trusted: these come
    // out of libc and an out-of-range value should cost a blank word, not a
    // panic in the thing that draws the screen.
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let day = DAYS.get(tm.tm_wday.clamp(0, 6) as usize).copied().unwrap_or("");
    let mon = MONTHS.get(tm.tm_mon.clamp(0, 11) as usize).copied().unwrap_or("");
    let mut date = String::new();
    let _ = write!(date, "{day} {} {mon}", tm.tm_mday);
    (time, date)
}

/// Expand a leading `~/` against $HOME.
pub fn expand(exec: &str) -> String {
    match exec.strip_prefix("~/") {
        Some(rest) => match std::env::var("HOME") {
            Ok(home) => format!("{home}/{rest}"),
            Err(_) => exec.to_string(),
        },
        None => exec.to_string(),
    }
}

/// Resolve the first runnable candidate, if any.
///
/// Launchers list alternatives rather than one binary: a browser might be a
/// tarball under ~/.local/opt, or Firefox on PATH, or Epiphany. The bar dims a
/// launcher only when *none* of them resolve — a tile that looks active but
/// silently does nothing is worse than one that says it cannot.
pub fn resolve(candidates: &[&str]) -> Option<String> {
    for c in candidates {
        let full = expand(c);
        if full.contains('/') {
            if std::path::Path::new(&full).exists() {
                return Some(full);
            }
            continue;
        }
        if let Ok(path) = std::env::var("PATH") {
            if let Some(hit) = std::env::split_paths(&path)
                .map(|d| d.join(&full))
                .find(|p| p.exists())
            {
                return Some(hit.to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// Pin a child to Starx, and take away every way of not using it.
///
/// The shell inherits WAYLAND_DISPLAY from the compositor, so children would
/// find Starx anyway — but under WSLg they also inherit DISPLAY=:0, an X
/// server that is a window on Windows. Every toolkit falls back to it on its
/// own if Wayland does not work out, and the app then opens outside the
/// compositor entirely: Starx launches a browser and appears to lose it.
///
/// Removing the fallback rather than deprioritising it means a Wayland
/// failure shows up as a failure, not as a window on another desktop.
pub fn wayland_only(cmd: &mut std::process::Command) {
    cmd.env_remove("DISPLAY")
        .env("XDG_SESSION_TYPE", "wayland")
        // Each of these is a toolkit that would otherwise choose for itself.
        .env("GDK_BACKEND", "wayland")
        .env("QT_QPA_PLATFORM", "wayland")
        .env("SDL_VIDEODRIVER", "wayland")
        .env("CLUTTER_BACKEND", "wayland")
        .env("MOZ_ENABLE_WAYLAND", "1");
}

/// `systemd-run`, but only once it has been watched doing the job.
///
/// Creating a scope in the *system* manager is a privileged operation, and the
/// shell runs as `starx`: it goes through polkit, and polkit with no agent to
/// ask denies it. So "the binary exists" is not the question -- the question
/// is whether this user, on this machine, can actually make a scope. Asked by
/// making one around `/bin/true`, once, and remembered.
///
/// Getting this wrong in the optimistic direction breaks every launcher in the
/// bar: `systemd-run` would start, fail, and exit, and the program would
/// simply never appear. Getting it wrong the other way costs an application
/// counting against the desktop's budget, which is a slower desktop and not a
/// broken one.
fn escape_hatch() -> Option<&'static str> {
    static WORKS: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    WORKS
        .get_or_init(|| {
            if !std::path::Path::new("/run/systemd/system").is_dir() {
                return None;
            }
            let run = resolve(&["systemd-run"])?;
            let ok = std::process::Command::new(&run)
                .args(["--scope", "--quiet", "--collect", "--slice=app.slice", "--", "/bin/true"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                eprintln!(
                    "[shell] cannot put applications in their own cgroup; they \
                     will count against the desktop's memory budget"
                );
                return None;
            }
            Some(run)
        })
        .as_deref()
}

/// Launch an application outside the desktop's memory budget.
///
/// `starx.service` is held to `MemoryHigh=150M`, and a cgroup is inherited: a
/// browser started from the bar would land inside that budget and spend its
/// life being reclaimed, along with the compositor sharing it. The budget is
/// for the desktop -- the compositor, the shell, the panels -- and not for
/// whatever the person decided to open.
///
/// `systemd-run --scope` puts the child in a transient scope of its own,
/// under `app.slice`, which has no such limit. `--collect` so the scope is
/// cleaned up when the program exits rather than lingering as a failed unit,
/// and `--quiet` because it otherwise prints the scope name to the journal on
/// every launch.
///
/// Falls back to launching in place. `systemd-run` needs a system running
/// under systemd, and Starx also runs nested inside other desktops and under
/// WSL, where it does not exist -- there the budget does not exist either, so
/// there is nothing to escape.
pub fn detach(cmd: std::process::Command) -> std::process::Command {
    let Some(run) = escape_hatch() else { return cmd };

    let mut wrapped = std::process::Command::new(run);
    wrapped.args(["--scope", "--quiet", "--collect", "--slice=app.slice", "--"]);
    wrapped.arg(cmd.get_program());
    wrapped.args(cmd.get_args());
    // The environment was assembled by the caller and is the whole reason the
    // program will find the compositor; carry it across rather than trusting
    // systemd-run to inherit it.
    for (k, v) in cmd.get_envs() {
        match v {
            Some(v) => {
                wrapped.env(k, v);
            }
            None => {
                wrapped.env_remove(k);
            }
        }
    }
    wrapped
}

// -------------------------------------------------------------- system info

/// What the Settings panel reports. Every field is read from the running
/// system — there is no place here for a number nobody measured.
pub struct SystemInfo {
    pub os: String,
    pub kernel: String,
    pub cpu: String,
    pub cores: usize,
    pub mem_total_gb: f32,
    pub uptime: String,
    pub compositor: String,
}

// No network fields here. The Settings panel's own Network page reads the
// link, its state, address, gateway, name servers, hardware address and
// traffic counters from the running system, which is strictly more than these
// three ever carried -- and it computed the address a second, different way.
// Two answers to "what is my IP" is one more than a settings panel should
// have.

fn first_value(path: &str, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix(key) {
            return Some(v.trim().trim_matches('"').to_string());
        }
    }
    None
}



fn uptime() -> String {
    let Ok(text) = std::fs::read_to_string("/proc/uptime") else {
        return "unknown".into();
    };
    let secs = text
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0) as u64;
    let (d, h, m) = (secs / 86400, (secs % 86400) / 3600, (secs % 3600) / 60);
    if d > 0 {
        format!("{d}d {h}h {m}m")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m")
    }
}

impl SystemInfo {
    pub fn read() -> Self {
        let mem_total_gb = first_value("/proc/meminfo", "MemTotal:")
            .and_then(|v| v.split_whitespace().next()?.parse::<f32>().ok())
            .map(|kb| kb / 1024.0 / 1024.0)
            .unwrap_or(0.0);

        Self {
            os: first_value("/etc/os-release", "PRETTY_NAME=")
                .unwrap_or_else(|| "unknown".into()),
            kernel: std::fs::read_to_string("/proc/sys/kernel/osrelease")
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "unknown".into()),
            cpu: first_value("/proc/cpuinfo", "model name\t:")
                .or_else(|| first_value("/proc/cpuinfo", "model name :"))
                .unwrap_or_else(|| "unknown".into()),
            cores: std::fs::read_to_string("/proc/cpuinfo")
                .map(|s| s.matches("processor").count())
                .unwrap_or(0),
            mem_total_gb,
            uptime: uptime(),
            compositor: std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "none".into()),
        }
    }
}

// ------------------------------------------------------------------- session

/// "Good morning", "Good afternoon" or "Good evening", by the machine's own
/// local hour. Small, and the one place the menu says something to a person
/// rather than listing something at them.
pub fn greeting() -> &'static str {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs, &mut tm) };
    match tm.tm_hour {
        5..=11 => "Good morning",
        12..=17 => "Good afternoon",
        _ => "Good evening",
    }
}

/// The account this session belongs to, for the menu header.
pub fn user_name() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "user".into())
}

pub fn home() -> String {
    std::env::var("HOME").unwrap_or_else(|_| "/root".into())
}

/// The standard folders, filtered to the ones that exist. Offering a shortcut
/// to a directory that is not there is the same mistake as a switch that does
/// nothing.
pub fn places() -> Vec<(String, String)> {
    let home = home();
    let mut out: Vec<(String, String)> =
        ["Documents", "Pictures", "Music", "Downloads"]
            .iter()
            .map(|dir| (dir.to_string(), format!("{home}/{dir}")))
            .filter(|(_, path)| std::path::Path::new(path).is_dir())
            .take(3)
            .collect();

    // Home always exists, and a card with nothing in it reads as broken rather
    // than as empty. It goes first when there is room, last when there is not.
    if out.len() < 3 {
        out.insert(0, ("Home".to_string(), home));
    }
    out
}

/// A file the user touched recently, and how long ago.
pub struct Recent {
    pub name: String,
    pub path: String,
    pub ago: String,
}

fn ago(secs: u64) -> String {
    match secs {
        s if s < 90 => "just now".to_string(),
        s if s < 3600 => format!("{} minute(s) ago", s / 60),
        s if s < 86400 => format!("{} hour(s) ago", s / 3600),
        s => format!("{} day(s) ago", s / 86400),
    }
}

/// The most recently modified files across the usual folders.
///
/// Read from the filesystem rather than from a recently-used database: nothing
/// on this system writes one yet, and a list that is empty because the
/// bookkeeping is missing looks identical to a list that is honestly empty.
pub fn recent_files(limit: usize) -> Vec<Recent> {
    let home = home();
    let mut found: Vec<(std::time::SystemTime, String, String)> = Vec::new();

    for dir in ["Documents", "Downloads", "Pictures", "Desktop", ""] {
        let path = if dir.is_empty() { home.clone() } else { format!("{home}/{dir}") };
        let Ok(entries) = std::fs::read_dir(&path) else { continue };
        for e in entries.flatten() {
            let Ok(meta) = e.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let Some(name) = e.file_name().to_str().map(str::to_string) else { continue };
            // Dotfiles are configuration, not documents.
            if name.starts_with('.') {
                continue;
            }
            let Ok(modified) = meta.modified() else { continue };
            found.push((modified, name, e.path().to_string_lossy().into_owned()));
        }
    }

    found.sort_by(|a, b| b.0.cmp(&a.0));
    let now = std::time::SystemTime::now();
    found
        .into_iter()
        .take(limit)
        .map(|(t, name, path)| Recent {
            name,
            path,
            ago: ago(now.duration_since(t).map(|d| d.as_secs()).unwrap_or(0)),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{bars_for, strongest, Link};

    /// A link that is up is never drawn as no signal at all, however faint.
    ///
    /// Zero bars and offline look nearly the same on a 30px chip, and the
    /// difference between them is the difference between "move nearer the
    /// router" and "the wifi is off".
    #[test]
    fn a_faint_link_is_one_bar_not_none() {
        assert_eq!(bars_for(1.0, 70.0), 1);
        assert_eq!(bars_for(0.4, 70.0), 1);
        // And nothing measured is still nothing.
        assert_eq!(bars_for(0.0, 70.0), 0);
    }

    /// The scale reaches its top, and cannot exceed it.
    #[test]
    fn full_signal_is_three_bars() {
        assert_eq!(bars_for(70.0, 70.0), 3);
        // Some drivers report above their own maximum.
        assert_eq!(bars_for(94.0, 70.0), 3);
    }

    /// Every quality in range lands on a bar count that exists.
    #[test]
    fn the_scale_is_covered_and_rises() {
        let mut last = 0;
        for q in 0..=70 {
            let b = bars_for(q as f32, 70.0);
            assert!(b <= 3, "{q} gave {b}");
            assert!(b >= last, "{q} went backwards: {last} then {b}");
            last = b;
        }
        assert_eq!(last, 3);
    }

    /// A driver that will not say how many bars does not divide by zero.
    #[test]
    fn a_zero_maximum_is_not_a_signal() {
        assert_eq!(bars_for(50.0, 0.0), 0);
    }

    /// With a cable in, the bar talks about the cable.
    #[test]
    fn wired_wins() {
        let both = [Link::Wireless { bars: Some(3) }, Link::Wired];
        assert_eq!(strongest(&both), Link::Wired);
    }

    /// Two radios, and it reports the one you would rather be on.
    #[test]
    fn the_better_radio_is_the_one_shown() {
        let two = [Link::Wireless { bars: Some(1) }, Link::Wireless { bars: Some(3) }];
        assert_eq!(strongest(&two), Link::Wireless { bars: Some(3) });
    }

    /// Associated but unmeasured beats measured and weak: it is a link that
    /// works, and one bar would be a number nothing reported.
    #[test]
    fn unknown_strength_outranks_a_weak_one() {
        let two = [Link::Wireless { bars: Some(1) }, Link::Wireless { bars: None }];
        assert_eq!(strongest(&two), Link::Wireless { bars: None });
    }

    /// Nothing up is offline, and an empty machine does not panic.
    #[test]
    fn nothing_up_is_offline() {
        assert_eq!(strongest(&[]), Link::Offline);
    }
}
