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

pub struct Stats {
    pub cpu_pct: f32,
    pub mem_used_gb: f32,
    pub mem_total_gb: f32,
    prev: CpuSample,
}

impl Stats {
    pub fn new() -> Self {
        Self {
            cpu_pct: 0.0,
            mem_used_gb: 0.0,
            mem_total_gb: 0.0,
            prev: read_cpu().unwrap_or_default(),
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
    }

    pub fn cpu_label(&self) -> String {
        let mut s = String::new();
        let _ = write!(s, "CPU {:.0}%", self.cpu_pct);
        s
    }

    pub fn mem_label(&self) -> String {
        let mut s = String::new();
        let _ = write!(s, "RAM {:.1}G", self.mem_used_gb);
        s
    }
}

/// Local time as `("HH:MM:SS", "YYYY/MM/DD")`.
///
/// `localtime_r` rather than plain `SystemTime`, so the displayed time is the
/// machine's timezone and not UTC.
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
    let mut date = String::new();
    let _ = write!(date, "{:04}/{:02}/{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday);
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
    pub ip: String,
    pub gateway_dev: String,
    pub dns: String,
}

fn first_value(path: &str, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix(key) {
            return Some(v.trim().trim_matches('"').to_string());
        }
    }
    None
}

/// The address this machine would actually use to reach the internet.
///
/// A UDP socket that is connected but never written sends no packets; the
/// kernel still picks a route and binds a local address, which is the honest
/// answer to "what is my IP" without shelling out to ip(8).
fn primary_ip() -> String {
    use std::net::UdpSocket;
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("1.1.1.1:80")?;
            s.local_addr()
        })
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "not connected".into())
}

/// The interface carrying the default route, from the kernel's own table.
fn default_dev() -> String {
    let Ok(text) = std::fs::read_to_string("/proc/net/route") else {
        return "unknown".into();
    };
    for line in text.lines().skip(1) {
        let mut f = line.split_whitespace();
        let (Some(dev), Some(dest)) = (f.next(), f.next()) else { continue };
        // Destination 00000000 is the default route.
        if dest == "00000000" {
            return dev.to_string();
        }
    }
    "none".into()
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
            ip: primary_ip(),
            gateway_dev: default_dev(),
            dns: first_value("/etc/resolv.conf", "nameserver")
                .unwrap_or_else(|| "none configured".into()),
        }
    }
}

// ------------------------------------------------------------------- session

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
