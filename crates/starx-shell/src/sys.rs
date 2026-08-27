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
pub fn clock() -> (String, String) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);

    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs, &mut tm) };

    let mut time = String::new();
    let _ = write!(time, "{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec);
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
