//! The settings panel.
//!
//! A floating overlay, like the application menu, rather than a real window:
//! the shell speaks layer-shell and nothing else, and a panel that cannot be
//! buried under a window is the right shape for this anyway.
//!
//! Two rules hold everything here together. Nothing is displayed that was not
//! read from the running system — the same reason the bar has no battery
//! indicator. And nothing is offered as a control unless changing it actually
//! does something; a settings panel full of switches that do nothing is worse
//! than one with four that work.

use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use tiny_skia::{Color, Pixmap, Rect};

use crate::render::{fill, round_rect, solid};
use crate::sys::SystemInfo;
use crate::text::Text;

/// Marks the built-in menu entry. Not a path, and deliberately not one: it
/// must never resolve to something on disk that could be executed instead.
pub const MENU_ENTRY: &str = "starx:settings";

pub const W: f32 = 560.0;
pub const H: f32 = 400.0;

const NAV_W: f32 = 148.0;
const PAD: f32 = 14.0;
const ROW_H: f32 = 36.0;
const TITLE_H: f32 = 44.0;

/// Two columns of fields fit across the content area; one column of short
/// values next to a lot of empty space did not read as denser, only emptier.
const COL_W: f32 = 194.0;
const FIELD_H: f32 = 46.0;

fn fg() -> Color {
    Color::from_rgba8(236, 240, 250, 255)
}
fn dim() -> Color {
    Color::from_rgba8(130, 138, 162, 255)
}

/// The sections down the left-hand side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    About,
    Display,
    Sound,
    Network,
    Keyboard,
    DateTime,
    Appearance,
    /// Honest package lanes: apt, Flatpak, and Wine Win32 limits.
    Apps,
}

impl Page {
    pub const ALL: [Page; 8] = [
        Page::About,
        Page::Display,
        Page::Sound,
        Page::Network,
        Page::Keyboard,
        Page::DateTime,
        Page::Appearance,
        Page::Apps,
    ];

    fn label(self) -> &'static str {
        match self {
            Page::About => "About",
            Page::Display => "Display",
            Page::Sound => "Sound",
            Page::Network => "Network",
            Page::Keyboard => "Keyboard",
            Page::DateTime => "Date & time",
            Page::Appearance => "Appearance",
            Page::Apps => "Apps",
        }
    }
}

// --------------------------------------------------------------- system state
//
// Sound and the clock are read by running the tools that own them rather than
// by parsing their state files: both are moving targets, and both already ship
// a command whose output is a stable interface.
//
// Everything here is cached. Drawing happens every frame, and spawning two
// processes per frame is exactly the kind of thing that made this desktop feel
// slow before.

fn run_out(cmd: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(cmd).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).to_string())
}

fn run_ok(cmd: &str, args: &[&str]) -> bool {
    std::process::Command::new(cmd)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// What the speakers are doing.
#[derive(Clone)]
pub struct Sound {
    pub volume: u8,
    pub muted: bool,
    pub device: String,
    /// False when there is no sound server at all, which is worth saying out
    /// loud rather than drawing a slider that cannot move.
    pub present: bool,
}

impl Default for Sound {
    fn default() -> Self {
        Self { volume: 0, muted: false, device: String::new(), present: false }
    }
}

fn read_sound() -> Sound {
    // wpctl first: WirePlumber is what actually manages the graph here, and it
    // answers even when the PulseAudio shim has not finished starting.
    if let Some(v) = run_out("wpctl", &["get-volume", "@DEFAULT_AUDIO_SINK@"]) {
        let muted = v.contains("MUTED");
        let volume = v
            .split_whitespace()
            .find_map(|w| w.parse::<f32>().ok())
            .map(|f| (f * 100.0).round().clamp(0.0, 100.0) as u8)
            .unwrap_or(0);
        let device = run_out("wpctl", &["inspect", "@DEFAULT_AUDIO_SINK@"])
            .and_then(|t| {
                t.lines()
                    .find(|l| l.contains("node.description"))
                    .and_then(|l| l.split('=').nth(1))
                    .map(|d| d.trim().trim_matches('"').to_string())
            })
            .unwrap_or_else(|| "Default output".to_string());
        return Sound { volume, muted, device, present: true };
    }

    if let Some(v) = run_out("pactl", &["get-sink-volume", "@DEFAULT_SINK@"]) {
        let volume = v
            .split('/')
            .find_map(|part| part.trim().strip_suffix('%'))
            .and_then(|n| n.trim().parse::<u8>().ok())
            .unwrap_or(0);
        let muted = run_out("pactl", &["get-sink-mute", "@DEFAULT_SINK@"])
            .map(|m| m.contains("yes"))
            .unwrap_or(false);
        let device = run_out("pactl", &["get-default-sink"])
            .map(|d| d.trim().to_string())
            .unwrap_or_else(|| "Default output".to_string());
        return Sound { volume, muted, device, present: true };
    }

    Sound::default()
}

pub fn set_volume(pct: u8) {
    let arg = format!("{}%", pct.min(100));
    if run_ok("wpctl", &["set-volume", "@DEFAULT_AUDIO_SINK@", &arg]) {
        return;
    }
    run_ok("pactl", &["set-sink-volume", "@DEFAULT_SINK@", &arg]);
}

pub fn toggle_mute() {
    if run_ok("wpctl", &["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"]) {
        return;
    }
    run_ok("pactl", &["set-sink-mute", "@DEFAULT_SINK@", "toggle"]);
}

/// The clock, as the system understands it.
#[derive(Clone, Default)]
pub struct Clock {
    pub zone: String,
    pub ntp: bool,
    pub synced: bool,
}

/// Somewhere to start from. A full zone list is over 400 entries and needs
/// scrolling, a search field and a keyboard; these cover the machine this is
/// built on and the obvious neighbours, and anything else is one
/// `timedatectl set-timezone` away in a terminal.
pub const ZONES: [&str; 6] = [
    "UTC",
    "America/New_York",
    "America/Chicago",
    "America/Denver",
    "America/Los_Angeles",
    "Europe/London",
];

fn read_clock() -> Clock {
    let Some(out) = run_out("timedatectl", &["show"]) else { return Clock::default() };
    let get = |key: &str| {
        out.lines()
            .find_map(|l| l.strip_prefix(key))
            .map(|v| v.trim().to_string())
            .unwrap_or_default()
    };
    Clock {
        zone: get("Timezone="),
        ntp: get("NTP=") == "yes",
        synced: get("NTPSynchronized=") == "yes",
    }
}

/// Both of these need root, and the desktop account is not root. It has
/// passwordless sudo, so -n either works at once or fails at once -- never a
/// password prompt on a terminal nobody is looking at.
pub fn set_ntp(on: bool) {
    let v = if on { "true" } else { "false" };
    if run_ok("timedatectl", &["set-ntp", v]) {
        return;
    }
    run_ok("sudo", &["-n", "timedatectl", "set-ntp", v]);
}

pub fn set_zone(zone: &str) {
    if run_ok("timedatectl", &["set-timezone", zone]) {
        return;
    }
    run_ok("sudo", &["-n", "timedatectl", "set-timezone", zone]);
}

struct Live {
    sound: Sound,
    clock: Clock,
    taken: std::time::Instant,
}

fn live() -> std::sync::MutexGuard<'static, Option<Live>> {
    static LIVE: std::sync::OnceLock<std::sync::Mutex<Option<Live>>> =
        std::sync::OnceLock::new();
    LIVE.get_or_init(|| std::sync::Mutex::new(None)).lock().unwrap_or_else(|e| e.into_inner())
}

/// The current sound and clock state, re-read at most once a second.
fn current() -> (Sound, Clock) {
    let mut guard = live();
    let stale = guard
        .as_ref()
        .map(|l| l.taken.elapsed() > std::time::Duration::from_secs(1))
        .unwrap_or(true);
    if stale {
        *guard = Some(Live {
            sound: read_sound(),
            clock: read_clock(),
            taken: std::time::Instant::now(),
        });
    }
    let l = guard.as_ref().expect("just filled");
    (l.sound.clone(), l.clock.clone())
}

/// Whether network time is currently on, for a caller about to toggle it.
pub fn network_time_on() -> bool {
    current().1.ntp
}

/// Drop the cache so the next draw shows what an action just changed, rather
/// than up to a second of the old value.
pub fn invalidate() {
    *live() = None;
}

/// The accents on offer. Six, because a colour picker is a lot of interface
/// for a choice that only needs to look right.
pub const ACCENTS: [(&str, u32); 6] = [
    ("Cyan", 0x22d3ee),
    ("Blue", 0x3b82f6),
    ("Indigo", 0x6366f1),
    ("Violet", 0x8b5cf6),
    ("Magenta", 0xd946ef),
    ("Rose", 0xf43f5e),
];

/// What the user has chosen, and where it is kept.
///
/// Written to disk on every change rather than at exit: a compositor that is
/// killed rather than closed is the normal case here, and a preference that
/// does not survive that is not a preference.
#[derive(Clone, Copy)]
pub struct Theme {
    pub accent: u32,
    pub clock24: bool,
    /// Which wallpaper, counted from zero, as an index into `WALLPAPERS`.
    ///
    /// The compositor is what actually draws it, so this is what the shell
    /// last asked for rather than what is on screen. It is sent again at
    /// startup, which is what makes the two agree.
    pub wallpaper: usize,
    /// Notifications go to the centre without appearing on screen.
    ///
    /// Suppressed, not dropped: a notification you were not interrupted by is
    /// still one you may want to read. A switch that threw them away would be
    /// one nobody could safely leave on.
    pub dnd: bool,
}

impl Default for Theme {
    fn default() -> Self {
        Self { accent: 0x3b82f6, clock24: false, wallpaper: 0, dnd: false }
    }
}

fn config_path() -> Option<std::path::PathBuf> {
    let dir = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{}/.config", std::env::var("HOME").unwrap_or_default()));
    Some(std::path::PathBuf::from(dir).join("starx").join("settings"))
}

impl Theme {
    /// What the current wallpaper is called, as it appears on the panel.
    pub fn wallpaper_name(&self) -> &'static str {
        WALLPAPERS.get(self.wallpaper).map(|w| w.0).unwrap_or("Capsules")
    }

    /// The same name as the compositor spells it, for the config file and for
    /// the control socket.
    pub fn wallpaper_key(&self) -> String {
        self.wallpaper_name().to_lowercase()
    }

    pub fn load() -> Self {
        let mut t = Theme::default();
        let Some(p) = config_path() else { return t };
        let Ok(text) = std::fs::read_to_string(p) else { return t };
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            match k.trim() {
                "accent" => {
                    if let Ok(n) = u32::from_str_radix(v.trim().trim_start_matches("0x"), 16) {
                        t.accent = n;
                    }
                }
                "clock24" => t.clock24 = v.trim() == "true",
                "dnd" => t.dnd = v.trim() == "true",
                // By name, not by number: the order of the list is a layout
                // decision, and a saved 3 that silently became a different
                // wallpaper because one was inserted is the kind of thing
                // nobody would think to look for.
                "wallpaper" => {
                    let want = v.trim();
                    if let Some(i) =
                        WALLPAPERS.iter().position(|w| w.0.eq_ignore_ascii_case(want))
                    {
                        t.wallpaper = i;
                    }
                }
                _ => {}
            }
        }
        t
    }

    pub fn save(&self) {
        let Some(p) = config_path() else { return };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(
            &p,
            format!(
                "accent=0x{:06x}\nclock24={}\nwallpaper={}\ndnd={}\n",
                self.accent,
                self.clock24,
                self.wallpaper_key(),
                self.dnd,
            ),
        );
    }

    pub fn accent_color(&self) -> Color {
        Color::from_rgba8(
            (self.accent >> 16) as u8,
            (self.accent >> 8) as u8,
            self.accent as u8,
            255,
        )
    }

    /// The name of the chosen accent, if it is one of the six on offer.
    fn accent_name(&self) -> Option<&'static str> {
        ACCENTS.iter().find(|(_, rgb)| *rgb == self.accent).map(|(n, _)| *n)
    }
}

// ------------------------------------------------------------ small readers

fn read_trim(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn read_num(path: &str) -> Option<i64> {
    read_trim(path)?.parse().ok()
}

/// The last component of a symlink's target — how sysfs names the driver
/// bound to a device, and the only place that name appears.
fn link_name(path: &str) -> Option<String> {
    std::fs::read_link(path)
        .ok()?
        .file_name()?
        .to_str()
        .map(str::to_string)
}

fn exists(path: &str) -> bool {
    std::path::Path::new(path).exists()
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

fn capitalise(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

// ------------------------------------------------------------------ network

/// One network interface, as the kernel describes it.
struct Link {
    name: String,
    kind: &'static str,
    mac: Option<String>,
    mtu: Option<i64>,
    speed: Option<i64>,
    operstate: String,
    carrier: bool,
    v4: Option<String>,
    v6: Option<String>,
    rx: u64,
    tx: u64,
}

impl Link {
    fn read(name: &str) -> Link {
        let base = format!("/sys/class/net/{name}");
        let kind = if name == "lo" {
            "loopback"
        } else if exists(&format!("{base}/wireless")) || exists(&format!("{base}/phy80211")) {
            "wireless"
        } else if exists(&format!("{base}/device")) {
            "wired"
        } else {
            // No backing device at all: a bridge, a tunnel, or a veth end.
            "virtual"
        };
        let (v4, v6) = addresses(name);
        Link {
            name: name.to_string(),
            kind,
            mac: read_trim(&format!("{base}/address")),
            mtu: read_num(&format!("{base}/mtu")),
            // Only real hardware answers this. virtio and every virtual link
            // fail the ioctl, which surfaces as a read error rather than a
            // number, so a missing speed is normal and not worth reporting.
            speed: read_num(&format!("{base}/speed")).filter(|s| *s > 0),
            operstate: read_trim(&format!("{base}/operstate"))
                .unwrap_or_else(|| "unknown".into()),
            carrier: read_num(&format!("{base}/carrier")) == Some(1),
            v4,
            v6,
            rx: read_num(&format!("{base}/statistics/rx_bytes")).unwrap_or(0) as u64,
            tx: read_num(&format!("{base}/statistics/tx_bytes")).unwrap_or(0) as u64,
        }
    }

    fn state(&self) -> String {
        let base = match (self.operstate.as_str(), self.carrier) {
            ("up", _) => "Up".to_string(),
            // Carrier without operstate up means the cable is in but the
            // interface was never brought up — a different fault from an
            // unplugged one, and the two look identical if both say "Down".
            ("down", true) => "Down, cable in".to_string(),
            ("down", false) => "Down".to_string(),
            (other, _) => capitalise(other),
        };
        match self.speed {
            Some(m) if m >= 1000 => format!("{base}, {} Gb/s", m / 1000),
            Some(m) => format!("{base}, {m} Mb/s"),
            None => base,
        }
    }
}

/// The addresses the kernel has actually assigned to `dev`.
///
/// getifaddrs rather than a file, because /sys carries no addresses at all,
/// and the connected-UDP-socket trick the bar uses for "my IP" cannot say
/// which interface an address belongs to or how wide its subnet is. The
/// difference matters here: an interface that is up with no address is
/// waiting for DHCP, which reads as "connected" from a socket's point of view.
fn addresses(dev: &str) -> (Option<String>, Option<String>) {
    let (mut v4, mut v6) = (None, None);
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return (None, None);
        }
        let mut cur = head;
        while !cur.is_null() {
            let ifa = &*cur;
            cur = ifa.ifa_next;
            if ifa.ifa_name.is_null() || ifa.ifa_addr.is_null() {
                continue;
            }
            if std::ffi::CStr::from_ptr(ifa.ifa_name).to_bytes() != dev.as_bytes() {
                continue;
            }
            match (*ifa.ifa_addr).sa_family as i32 {
                libc::AF_INET if v4.is_none() => {
                    let sa =
                        std::ptr::read_unaligned(ifa.ifa_addr as *const libc::sockaddr_in);
                    // s_addr holds the address in network order, so its bytes
                    // are already in the order they are written in.
                    let ip = std::net::Ipv4Addr::from(sa.sin_addr.s_addr.to_ne_bytes());
                    let prefix = if ifa.ifa_netmask.is_null() {
                        None
                    } else {
                        let m = std::ptr::read_unaligned(
                            ifa.ifa_netmask as *const libc::sockaddr_in,
                        );
                        Some(m.sin_addr.s_addr.count_ones())
                    };
                    v4 = Some(match prefix {
                        Some(p) => format!("{ip}/{p}"),
                        None => ip.to_string(),
                    });
                }
                libc::AF_INET6 if v6.is_none() => {
                    let sa =
                        std::ptr::read_unaligned(ifa.ifa_addr as *const libc::sockaddr_in6);
                    let ip = std::net::Ipv6Addr::from(sa.sin6_addr.s6_addr);
                    // Every interface has a link-local address whether or not
                    // it is configured, so showing one is not evidence of
                    // anything and would make an unconfigured link look fine.
                    if !ip.is_loopback() && (ip.segments()[0] & 0xffc0) != 0xfe80 {
                        v6 = Some(ip.to_string());
                    }
                }
                _ => {}
            }
        }
        libc::freeifaddrs(head);
    }
    (v4, v6)
}

/// The interface and gateway carrying the default route.
///
/// /proc/net/route writes each address as a little-endian hex word, so the
/// gateway 172.24.48.1 appears as 013018AC and has to be taken apart byte by
/// byte rather than parsed as a number. Lowest metric wins, which is the same
/// rule the kernel itself applies when more than one default route exists.
fn default_route() -> Option<(String, String)> {
    let text = std::fs::read_to_string("/proc/net/route").ok()?;
    let mut best: Option<(i64, String, String)> = None;
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 8 || f[1] != "00000000" {
            continue;
        }
        let Ok(gw) = u32::from_str_radix(f[2], 16) else { continue };
        let metric = f[6].parse::<i64>().unwrap_or(0);
        // A default route with no gateway is on-link: everything is a
        // neighbour. Rare outside point-to-point links, but not an error.
        let gw = if gw == 0 {
            "on-link".to_string()
        } else {
            std::net::Ipv4Addr::from(gw.to_le_bytes()).to_string()
        };
        if best.as_ref().is_none_or(|(m, _, _)| metric < *m) {
            best = Some((metric, f[0].to_string(), gw));
        }
    }
    best.map(|(_, dev, gw)| (dev, gw))
}

/// The DNS servers actually being queried, and where that was learned.
///
/// systemd-resolved puts its own stub, 127.0.0.53, in /etc/resolv.conf, so
/// reading that file names the resolver rather than the servers it forwards
/// to — which is useless for telling a working network from a broken one. The
/// upstream list only exists in the file resolved manages under /run.
fn nameservers() -> (Vec<String>, String, Option<String>) {
    const MANAGED: &str = "/run/systemd/resolve/resolv.conf";
    let parse = |path: &str| -> (Vec<String>, Option<String>) {
        let Ok(text) = std::fs::read_to_string(path) else {
            return (Vec::new(), None);
        };
        let mut servers = Vec::new();
        let mut domain = None;
        for line in text.lines() {
            let line = line.trim();
            if let Some(v) = line.strip_prefix("nameserver ") {
                servers.push(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("search ") {
                // resolved writes a bare "." when there is no search domain.
                let v = v.trim().trim_end_matches('.');
                if !v.is_empty() && domain.is_none() {
                    domain = Some(v.to_string());
                }
            }
        }
        (servers, domain)
    };

    let (servers, domain) = parse(MANAGED);
    if !servers.is_empty() {
        return (servers, "systemd-resolved".into(), domain);
    }
    let (servers, domain) = parse("/etc/resolv.conf");
    let source = if servers.iter().any(|s| s == "127.0.0.53") {
        // The stub answers, but nothing here can say what it forwards to.
        "the systemd-resolved stub".into()
    } else {
        "/etc/resolv.conf".into()
    };
    (servers, source, domain)
}

/// The connection as a whole: the link the traffic leaves by, and the rest.
struct Net {
    link: Option<Link>,
    gateway: Option<String>,
    /// Whether `link` is the one carrying the default route, as opposed to
    /// the best guess made when there is no default route at all.
    routed: bool,
    others: Vec<String>,
    dns: Vec<String>,
    dns_source: String,
    domain: Option<String>,
    host: String,
}

impl Net {
    fn read() -> Net {
        let route = default_route();
        let mut names: Vec<String> = std::fs::read_dir("/sys/class/net")
            .map(|d| {
                d.flatten()
                    .filter_map(|e| e.file_name().to_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        names.sort();

        // With no default route there is still something worth showing: the
        // interface that would carry one if it came up. A page that says only
        // "not connected" cannot tell a missing cable from a missing address.
        let chosen = route
            .as_ref()
            .map(|(dev, _)| dev.clone())
            .or_else(|| {
                names
                    .iter()
                    .find(|n| {
                        *n != "lo"
                            && read_trim(&format!("/sys/class/net/{n}/operstate"))
                                .as_deref()
                                == Some("up")
                    })
                    .cloned()
            })
            .or_else(|| names.iter().find(|n| *n != "lo").cloned());

        let others = names
            .iter()
            .filter(|n| *n != "lo" && Some(*n) != chosen.as_ref())
            .map(|n| {
                let state = read_trim(&format!("/sys/class/net/{n}/operstate"))
                    .unwrap_or_else(|| "unknown".into());
                format!("{n} ({state})")
            })
            .collect();

        let (dns, dns_source, domain) = nameservers();
        Net {
            link: chosen.as_deref().map(Link::read),
            routed: route.is_some(),
            gateway: route.map(|(_, gw)| gw),
            others,
            dns,
            dns_source,
            domain,
            host: read_trim("/proc/sys/kernel/hostname").unwrap_or_else(|| "unknown".into()),
        }
    }
}

// ------------------------------------------------------------------ display

/// A DRM connector: one output, as the kernel exposes it.
struct Output {
    connector: String,
    status: String,
    modes: Vec<String>,
    driver: Option<String>,
    monitor: Option<String>,
    size_mm: Option<(u32, u32)>,
    /// Width, height and refresh of the display's own preferred timing.
    preferred: Option<(u32, u32, f32)>,
}

/// What the monitor says about itself.
///
/// The kernel publishes EDID as raw bytes and nothing else — sysfs has no
/// attribute for refresh rate anywhere — so the rate has to be computed from
/// the first detailed timing descriptor: pixel clock divided by the pixels a
/// whole frame spans, blanking included. Everything here is bounds-checked
/// against a short read, because a display that is mid-hotplug returns one.
fn parse_edid(b: &[u8]) -> (Option<String>, Option<(u32, u32)>, Option<(u32, u32, f32)>) {
    const MAGIC: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];
    if b.len() < 128 || b[0..8] != MAGIC {
        return (None, None, None);
    }
    // Bytes 21 and 22 are the screen size in centimetres. Zero means the
    // display declined to say, which is what every virtual output does.
    let size = match (b[21], b[22]) {
        (0, _) | (_, 0) => None,
        (w, h) => Some((w as u32 * 10, h as u32 * 10)),
    };

    let (mut name, mut preferred) = (None, None);
    for start in (54..126).step_by(18) {
        let d = &b[start..start + 18];
        if d[0] == 0 && d[1] == 0 && d[2] == 0 {
            // A zero pixel clock marks a text descriptor; 0xfc is the name.
            if d[3] == 0xfc && name.is_none() {
                let text: String = d[5..18]
                    .iter()
                    .take_while(|c| **c != 0x0a)
                    .map(|c| *c as char)
                    .filter(|c| c.is_ascii_graphic() || *c == ' ')
                    .collect();
                if !text.trim().is_empty() {
                    name = Some(text.trim().to_string());
                }
            }
            continue;
        }
        if preferred.is_some() {
            continue;
        }
        let pclk = (d[0] as u32 | (d[1] as u32) << 8) * 10_000;
        let hact = d[2] as u32 | ((d[4] as u32 & 0xf0) << 4);
        let hbl = d[3] as u32 | ((d[4] as u32 & 0x0f) << 8);
        let vact = d[5] as u32 | ((d[7] as u32 & 0xf0) << 4);
        let vbl = d[6] as u32 | ((d[7] as u32 & 0x0f) << 8);
        let total = (hact + hbl) as u64 * (vact + vbl) as u64;
        if pclk > 0 && total > 0 && hact > 0 && vact > 0 {
            preferred = Some((hact, vact, pclk as f32 / total as f32));
        }
    }
    (name, size, preferred)
}

/// Every connected output the kernel knows about.
fn outputs() -> Vec<Output> {
    let Ok(dir) = std::fs::read_dir("/sys/class/drm") else {
        return Vec::new();
    };
    let mut out: Vec<Output> = Vec::new();
    for e in dir.flatten() {
        let Some(entry) = e.file_name().to_str().map(str::to_string) else { continue };
        // Connectors are named card<N>-<connector>; the bare card<N> entries
        // are the devices they hang off, and "version" is not a card at all.
        let Some((card, connector)) = entry.split_once('-') else { continue };
        let base = format!("/sys/class/drm/{entry}");
        let status = read_trim(&format!("{base}/status")).unwrap_or_else(|| "unknown".into());
        if status != "connected" {
            continue;
        }
        let modes = std::fs::read_to_string(format!("{base}/modes"))
            .map(|t| t.lines().map(str::to_string).collect())
            .unwrap_or_default();
        let (monitor, size_mm, preferred) =
            parse_edid(&std::fs::read(format!("{base}/edid")).unwrap_or_default());
        out.push(Output {
            connector: connector.to_string(),
            status,
            modes,
            driver: link_name(&format!("/sys/class/drm/{card}/device/driver")),
            monitor,
            size_mm,
            preferred,
        });
    }
    // An output with no mode list is connected but not driving anything; the
    // one the desktop is on always has modes, so it goes first.
    out.sort_by_key(|o| (o.modes.is_empty(), o.connector.clone()));
    out
}

/// Whether the compositor on the other end of the socket is Starx.
///
/// No Wayland protocol asks a compositor its name, so the evidence has to be
/// circumstantial: Starx opens a control socket beside its display socket and
/// nothing else does. Printing "Starx" unconditionally would have been a
/// guess, and it is wrong exactly when it matters — running the shell under
/// somebody else's compositor to compare them.
fn compositor_name() -> &'static str {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    match std::env::var("WAYLAND_DISPLAY") {
        Ok(d) if exists(&format!("{dir}/{d}-ctl")) => "Starx",
        Ok(_) => "another Wayland compositor",
        Err(_) => "none",
    }
}

/// Free space on the root filesystem, in GB.
fn storage() -> Option<(f32, f32)> {
    let path = std::ffi::CString::new("/").ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut s) } != 0 {
        return None;
    }
    let unit = if s.f_frsize > 0 { s.f_frsize } else { s.f_bsize } as f64;
    let gb = |blocks: u64| (blocks as f64 * unit / 1024.0 / 1024.0 / 1024.0) as f32;
    // f_bavail rather than f_bfree: the difference is the reserve only root
    // may use, which is not free space from where the desktop is standing.
    Some((gb(s.f_bavail as u64), gb(s.f_blocks as u64)))
}

// ----------------------------------------------------------------- readings

/// Everything the pages report, read together and kept for a moment.
///
/// `draw` runs on every pointer motion over the panel, so without an expiry
/// here, dragging the cursor across it would walk the whole of /sys and call
/// getifaddrs once per motion event. Two seconds is short enough that the
/// byte counters visibly move while the page is open.
struct Readings {
    at: Instant,
    net: Net,
    outputs: Vec<Output>,
    storage: Option<(f32, f32)>,
}

const FRESH: Duration = Duration::from_secs(2);

impl Readings {
    fn read() -> Readings {
        Readings {
            at: Instant::now(),
            net: Net::read(),
            outputs: outputs(),
            storage: storage(),
        }
    }
}

fn readings() -> MutexGuard<'static, Readings> {
    static CACHE: OnceLock<Mutex<Readings>> = OnceLock::new();
    let mut guard = CACHE
        .get_or_init(|| Mutex::new(Readings::read()))
        .lock()
        // A poisoned lock here means a previous draw panicked; the readings
        // are still valid bytes, and refusing to draw the panel would be a
        // worse answer than showing them.
        .unwrap_or_else(|e| e.into_inner());
    if guard.at.elapsed() >= FRESH {
        *guard = Readings::read();
    }
    guard
}

/// What a click landed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Nav(usize),
    Accent(usize),
    Wallpaper(usize),
    ClockFormat,
    /// Set the volume to this percentage. Carries the value because it comes
    /// from where along the slider the click landed.
    Volume(u8),
    Mute,
    Ntp,
    Zone(usize),
    /// Drive the screen at the i-th resolution the Display page offers.
    Mode(usize),
    Close,
}

/// How many resolutions the Display page offers.
///
/// Six, because a connector commonly lists a dozen and most of them are the
/// same size at a different refresh rate. Two rows of three fit under the grid
/// without crowding the notes off the bottom of the panel.
const MODES_SHOWN: usize = 6;

fn mode_rect(i: usize) -> Rect {
    Rect::from_xywh(
        NAV_W + PAD + (i % 3) as f32 * 126.0,
        TITLE_H + 206.0 + (i / 3) as f32 * 30.0,
        120.0,
        26.0,
    )
    .unwrap()
}

/// The resolutions the Display page offers, in the order it draws them.
///
/// Deduplicated on size: the kernel lists one entry per refresh rate, and a
/// menu offering 1280x800 three times looks broken rather than thorough. The
/// compositor picks the fastest rate for a size it is given, so the rate is not
/// a choice this panel has to make.
fn offered(modes: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in modes {
        if out.len() == MODES_SHOWN {
            break;
        }
        if !out.iter().any(|s| s == m) {
            out.push(m.clone());
        }
    }
    out
}

/// The same list, for the click handler.
///
/// One list for the drawing and for the hit test, the rule every panel here
/// follows: a chip can never be drawn somewhere the click handler is not
/// looking, and never offered where nothing is drawn.
pub fn display_modes() -> Vec<String> {
    let r = readings();
    offered(r.outputs.first().map(|o| o.modes.as_slice()).unwrap_or(&[]))
}

fn nav_rect(i: usize) -> Rect {
    Rect::from_xywh(PAD * 0.5, TITLE_H + i as f32 * ROW_H, NAV_W - PAD, ROW_H - 4.0).unwrap()
}

fn close_rect() -> Rect {
    Rect::from_xywh(W - 34.0, 12.0, 22.0, 22.0).unwrap()
}

/// The wallpapers the compositor draws: what to call one, and the two colours
/// a swatch of it runs between.
///
/// Kept in step with `wallpaper::Style` in the compositor by hand, for the same
/// reason the keyboard table is: neither crate depends on the other. The
/// compositor spells them in lower case and this list is what a person reads,
/// so the two differ by exactly that and nothing else.
///
/// The colours are not guessed. They are the palette's cyan and magenta put
/// through the same hue rotation the style applies, so a swatch carries the
/// wallpaper's own colours rather than an impression of them.
pub const WALLPAPERS: [(&str, u32, u32); 7] = [
    ("Capsules", 0x0EA5E9, 0xD946EF),
    ("Tide", 0x00BB4E, 0x3973FF),
    ("Ember", 0x7680FF, 0xFF4081),
    ("Plain", 0x1E1F28, 0x1E1F28),
    ("Aurora", 0x4CEFA5, 0x4573EF),
    ("Mesh", 0x2ECACE, 0x6F5CEC),
    ("Ridge", 0x1E1F28, 0x4FB0A0),
];

/// Four to a row.
///
/// There were four wallpapers and one row, at a pitch that fits six across the
/// panel's content column -- so the seventh would have gone off the right edge
/// and been unclickable while still being drawn. Wrapping is the arithmetic
/// changed rather than appended to, the same way the start menu's corner
/// controls were.
const WALLPAPERS_PER_ROW: usize = 4;

fn wallpaper_rect(i: usize) -> Rect {
    let (col, row) = (i % WALLPAPERS_PER_ROW, i / WALLPAPERS_PER_ROW);
    let x = NAV_W + PAD + col as f32 * 64.0;
    let y = TITLE_H + 184.0 + row as f32 * 42.0;
    Rect::from_xywh(x, y, 56.0, 34.0).unwrap()
}

fn accent_rect(i: usize) -> Rect {
    let x = NAV_W + PAD + i as f32 * 40.0;
    Rect::from_xywh(x, TITLE_H + 34.0, 30.0, 30.0).unwrap()
}

fn slider_rect() -> Rect {
    Rect::from_xywh(NAV_W + PAD, TITLE_H + 44.0, 300.0, 10.0).unwrap()
}

fn mute_rect() -> Rect {
    Rect::from_xywh(NAV_W + PAD, TITLE_H + 74.0, 96.0, 30.0).unwrap()
}

fn ntp_rect() -> Rect {
    Rect::from_xywh(NAV_W + PAD, TITLE_H + 40.0, 132.0, 30.0).unwrap()
}

fn zone_rect(i: usize) -> Rect {
    Rect::from_xywh(NAV_W + PAD, TITLE_H + 104.0 + i as f32 * 28.0, 240.0, 26.0).unwrap()
}

fn clock_rect() -> Rect {
    Rect::from_xywh(NAV_W + PAD, TITLE_H + 118.0, 120.0, 30.0).unwrap()
}

fn inside(r: &Rect, x: f32, y: f32) -> bool {
    x >= r.left() && x <= r.right() && y >= r.top() && y <= r.bottom()
}

/// Hit test in panel-local coordinates.
pub fn hit(x: f64, y: f64, page: Page) -> Option<Hit> {
    let (x, y) = (x as f32, y as f32);
    if inside(&close_rect(), x, y) {
        return Some(Hit::Close);
    }
    for i in 0..Page::ALL.len() {
        if inside(&nav_rect(i), x, y) {
            return Some(Hit::Nav(i));
        }
    }
    if page == Page::Sound {
        let sl = slider_rect();
        // A band taller than the drawn track, because a 10px target is a test
        // of aim rather than a control.
        if x >= sl.left() && x <= sl.right() && y >= sl.top() - 10.0 && y <= sl.bottom() + 10.0 {
            let pct = ((x - sl.left()) / sl.width() * 100.0).clamp(0.0, 100.0);
            return Some(Hit::Volume(pct.round() as u8));
        }
        if inside(&mute_rect(), x, y) {
            return Some(Hit::Mute);
        }
    }
    if page == Page::Display {
        for i in 0..display_modes().len() {
            if inside(&mode_rect(i), x, y) {
                return Some(Hit::Mode(i));
            }
        }
    }
    if page == Page::DateTime {
        if inside(&ntp_rect(), x, y) {
            return Some(Hit::Ntp);
        }
        for i in 0..ZONES.len() {
            if inside(&zone_rect(i), x, y) {
                return Some(Hit::Zone(i));
            }
        }
    }
    if page == Page::Appearance {
        for i in 0..ACCENTS.len() {
            if inside(&accent_rect(i), x, y) {
                return Some(Hit::Accent(i));
            }
        }
        for i in 0..WALLPAPERS.len() {
            if inside(&wallpaper_rect(i), x, y) {
                return Some(Hit::Wallpaper(i));
            }
        }
        if inside(&clock_rect(), x, y) {
            return Some(Hit::ClockFormat);
        }
    }
    None
}

// ------------------------------------------------------------------- layout

/// Cut `s` to `max` pixels, on a character boundary so a multi-byte value
/// cannot panic. Values here are read from the system and can be any length —
/// a driver name or a hostname running into the next column looks like a bug.
fn fit(text: &Text, s: &str, px: f32, max: f32) -> String {
    if text.width(s, px, false) <= max {
        return s.to_string();
    }
    let ell = text.width("\u{2026}", px, false);
    let mut out = String::new();
    let mut w = 0.0;
    let mut buf = [0u8; 4];
    for c in s.chars() {
        let cw = text.width(c.encode_utf8(&mut buf), px, false);
        if w + cw + ell > max {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('\u{2026}');
    out
}

/// One label/value pair, the unit every page is built from.
fn field(pm: &mut Pixmap, text: &mut Text, x: f32, y: f32, label: &str, value: &str, w: f32) {
    let value = fit(text, value, 13.0, w);
    text.draw(&mut pm.as_mut(), label, x, y, 11.5, false, dim());
    text.draw(&mut pm.as_mut(), &value, x, y + 17.0, 13.0, false, fg());
}

/// Fields in two columns, filling left to right. Returns the y below the
/// last row, so the small print underneath does not have to be positioned by
/// counting rows by hand.
fn grid(pm: &mut Pixmap, text: &mut Text, x: f32, y: f32, fields: &[(&str, String)]) -> f32 {
    for (i, (label, value)) in fields.iter().enumerate() {
        let cx = x + (i % 2) as f32 * COL_W;
        let cy = y + (i / 2) as f32 * FIELD_H;
        field(pm, text, cx, cy, label, value, COL_W - 10.0);
    }
    y + ((fields.len() + 1) / 2) as f32 * FIELD_H
}

/// The small print under a page: where the numbers above came from, and what
/// the page deliberately does not offer.
fn note(pm: &mut Pixmap, text: &mut Text, x: f32, y: f32, lines: &[String]) {
    for (i, line) in lines.iter().enumerate() {
        let line = fit(text, line, 11.5, W - x - PAD);
        text.draw(&mut pm.as_mut(), &line, x, y + i as f32 * 15.0, 11.5, false, dim());
    }
}

pub fn draw(
    pm: &mut Pixmap,
    text: &mut Text,
    page: Page,
    info: &SystemInfo,
    theme: &Theme,
    display: &str,
    hover: Option<Hit>,
    backdrop: Option<crate::glass::Backdrop>,
) {
    pm.fill(Color::TRANSPARENT);
    let accent = theme.accent_color();

    if let Some(p) = round_rect(Rect::from_xywh(0.0, 0.0, W, H).unwrap(), 16.0) {
        // Glass. Heavier than the bar: this is a page of settings, and the
        // rows have to read as rows. See src/glass.rs.
        crate::render::pane(pm, &p, backdrop.as_ref(), (18, 19, 28), 244, 212);
        crate::render::edge(pm, &p, 0.0, H);
    }

    text.draw(&mut pm.as_mut(), "Settings", PAD, 29.0, 15.0, true, fg());

    // Close.
    let c = close_rect();
    if hover == Some(Hit::Close) {
        if let Some(p) = round_rect(c, 6.0) {
            fill(pm, &p, &solid(Color::from_rgba8(244, 63, 94, 200)));
        }
    }
    text.draw(&mut pm.as_mut(), "x", c.left() + 8.0, c.top() + 16.0, 13.0, false, fg());

    // Nav.
    for (i, p) in Page::ALL.iter().enumerate() {
        let r = nav_rect(i);
        let selected = *p == page;
        if selected || hover == Some(Hit::Nav(i)) {
            let alpha = if selected { 30 } else { 14 };
            if let Some(path) = round_rect(r, 9.0) {
                fill(pm, &path, &solid(Color::from_rgba8(255, 255, 255, alpha)));
            }
        }
        if selected {
            // A bar in the accent, so the current page reads at a glance.
            if let Some(path) =
                Rect::from_xywh(r.left(), r.top() + 7.0, 3.0, r.height() - 14.0)
                    .and_then(|b| round_rect(b, 1.5))
            {
                fill(pm, &path, &solid(accent));
            }
        }
        let colour = if selected { fg() } else { dim() };
        text.draw(
            &mut pm.as_mut(),
            p.label(),
            r.left() + 14.0,
            r.top() + 21.0,
            13.0,
            selected,
            colour,
        );
    }

    let x = NAV_W + PAD;
    let y = TITLE_H + 12.0;
    let full = W - x - PAD;

    match page {
        Page::About => {
            let r = readings();
            let mut rows: Vec<(&str, String)> = vec![
                ("Operating system", info.os.clone()),
                ("Kernel", info.kernel.clone()),
                ("Processor", format!("{} ({} cores)", info.cpu, info.cores)),
                ("Memory", format!("{:.1} GB", info.mem_total_gb)),
            ];
            if let Some((free, total)) = r.storage {
                rows.push(("Storage", format!("{free:.1} GB free of {total:.1} GB")));
            }
            rows.push(("Uptime", info.uptime.clone()));

            // One column here, not two: the processor model and the OS name
            // are long enough that halving the width would truncate both.
            let mut y = y;
            for (label, value) in &rows {
                field(pm, text, x, y, label, value, full);
                y += FIELD_H;
            }
        }
        Page::Display => {
            let r = readings();
            let out = r.outputs.first();
            // The compositor's own current mode is the authority; the kernel
            // can only be asked what the display supports, not what is being
            // scanned out to it right now.
            let mode = match (display, out.and_then(|o| o.modes.first())) {
                ("unknown", Some(m)) => m.clone(),
                (d, _) => d.to_string(),
            };

            let mut rows: Vec<(&str, String)> =
                vec![("Resolution", mode), ("Compositor", compositor_name().into())];
            let mut notes: Vec<String> = Vec::new();

            match out {
                Some(o) => {
                    rows.push(("Output", format!("{} ({})", o.connector, o.status)));
                    rows.push((
                        "Graphics driver",
                        o.driver.clone().unwrap_or_else(|| "unknown".into()),
                    ));
                    rows.push((
                        "Display timing",
                        match o.preferred {
                            Some((w, h, hz)) => format!("{w} x {h} at {hz:.1} Hz"),
                            None => "not reported by the display".into(),
                        },
                    ));
                    rows.push((
                        "Panel size",
                        match o.size_mm {
                            Some((mw, mh)) => {
                                let px = o.preferred.map(|(w, _, _)| w as f32);
                                match px {
                                    Some(px) if mw > 0 => format!(
                                        "{mw} x {mh} mm ({:.0} dpi)",
                                        px / (mw as f32 / 25.4)
                                    ),
                                    _ => format!("{mw} x {mh} mm"),
                                }
                            }
                            None => "not reported by the display".into(),
                        },
                    ));
                    if let Some(name) = &o.monitor {
                        rows.push(("Monitor", name.clone()));
                    }
                    rows.push(("Wayland display", info.compositor.clone()));
                }
                None => {
                    rows.push(("Wayland display", info.compositor.clone()));
                    notes.push("No DRM connector is readable from this session, so".into());
                    notes.push("the resolution above is what the compositor reports.".into());
                }
            }

            let y = grid(pm, text, x, y, &rows);

            // The resolutions, as things you can press.
            //
            // This page said "switching mode needs a verb the compositor does
            // not have yet" for as long as it existed, which made the list
            // under it a catalogue of what the panel declined to offer. The
            // verb is `mode`, and these send it.
            let offered = offered(out.map(|o| o.modes.as_slice()).unwrap_or(&[]));
            if offered.is_empty() {
                notes.push("No connector to ask, so no resolution to offer.".into());
            } else {
                text.draw(&mut pm.as_mut(), "Resolution", x, y + 8.0, 11.5, false, dim());
                let now = display.split(" at ").next().unwrap_or(display).replace(' ', "");
                for (i, m) in offered.iter().enumerate() {
                    let r = mode_rect(i);
                    let here = *m == now;
                    if let Some(p) = round_rect(r, 8.0) {
                        let bg = if here {
                            let mut c = accent;
                            c.set_alpha(0.30);
                            c
                        } else if hover == Some(Hit::Mode(i)) {
                            Color::from_rgba8(255, 255, 255, 26)
                        } else {
                            Color::from_rgba8(255, 255, 255, 14)
                        };
                        fill(pm, &p, &solid(bg));
                    }
                    let tw = text.width(m, 12.0, here);
                    text.draw(
                        &mut pm.as_mut(),
                        m,
                        r.left() + (r.width() - tw) / 2.0,
                        r.top() + 17.5,
                        12.0,
                        here,
                        if here { fg() } else { dim() },
                    );
                }
                let more = out.map(|o| o.modes.len()).unwrap_or(0);
                if more > offered.len() {
                    notes.push(format!(
                        "{} more the display supports are not offered here.",
                        more - offered.len()
                    ));
                }
            }
            // Below the chips, whatever row they ended on.
            let rows_used = offered.len().div_ceil(3).max(1) as f32;
            notes.truncate(3);
            note(pm, text, x, TITLE_H + 206.0 + rows_used * 30.0 + 10.0, &notes);
        }
        Page::Keyboard => {
            // What the compositor does with the keyboard, written down where
            // somebody using the desktop can find it. Every one of these was
            // discoverable only by reading the source, which is a strange
            // thing to require of a person who wants to close a window.
            //
            // Kept in step with the list at the top of the compositor by hand;
            // there is no shared table because the compositor cannot depend on
            // the shell and neither should own the other's documentation.
            //
            // Twelve rows is what the panel holds: a thirteenth starts a
            // seventh grid row and pushes the small print off the bottom
            // edge. The pairs below share a row for that reason, not because
            // they are the same thing.
            let rows: Vec<(&str, String)> = vec![
                ("New terminal", "Super + Return".into()),
                ("Close the window", "Super + Q".into()),
                ("Maximise or restore", "Super + F".into()),
                ("Snap, fill or restore", "Super + arrows".into()),
                ("Move a window", "Super + drag".into()),
                ("Next or previous window", "Alt (+ Shift) + Tab".into()),
                ("Run a bar launcher", "Super + 1 to 5".into()),
                ("Go to a workspace", "Ctrl + Super + 1 to 4".into()),
                ("The workspace either side", "Ctrl + Super + arrows".into()),
                ("Send the window there", "Shift + Super + arrows".into()),
                ("Notifications, island", "Super + N, Super + D".into()),
                ("Assistant, settings, lock", "Super + A, I, L".into()),
            ];
            let y = grid(pm, text, x, y, &rows);
            note(
                pm,
                text,
                x,
                y + 4.0,
                &[
                    "Shift + Super + Q leaves Starx entirely.".into(),
                    "Clicking a window focuses it; middle-click closes it.".into(),
                    // Three lines rather than two: on one line with the
                    // sentence above it, this ran off the panel and was cut
                    // at "in the ...".
                    "Super + N opens notifications; volume is in Settings > Sound.".into(),
                ],
            );
        }
        Page::Network => {
            let r = readings();
            let net = &r.net;
            let dns = match net.dns.split_first() {
                Some((first, rest)) if !rest.is_empty() => {
                    format!("{first} and {} more", rest.len())
                }
                Some((first, _)) => first.clone(),
                None => "none configured".into(),
            };

            let mut rows: Vec<(&str, String)> = Vec::new();
            let mut notes: Vec<String> = Vec::new();
            match &net.link {
                Some(l) => {
                    rows.push(("Interface", format!("{} ({})", l.name, l.kind)));
                    rows.push(("State", l.state()));
                    rows.push((
                        "IPv4 address",
                        l.v4.clone().unwrap_or_else(|| "none assigned".into()),
                    ));
                    rows.push((
                        "Gateway",
                        net.gateway.clone().unwrap_or_else(|| "no default route".into()),
                    ));
                    rows.push(("Name server", dns));
                    rows.push(("Host name", net.host.clone()));
                    rows.push((
                        "Hardware address",
                        l.mac.clone().unwrap_or_else(|| "unknown".into()),
                    ));
                    rows.push((
                        "Traffic",
                        format!("{} in / {} out", human(l.rx), human(l.tx)),
                    ));

                    if !net.routed {
                        notes.push(
                            "No default route: nothing beyond this link is reachable.".into(),
                        );
                    }
                    if let Some(v6) = &l.v6 {
                        notes.push(format!("IPv6 {v6}"));
                    }
                    if let Some(mtu) = l.mtu {
                        notes.push(match &net.domain {
                            Some(d) => format!("MTU {mtu}, search domain {d}"),
                            None => format!("MTU {mtu}"),
                        });
                    }
                }
                None => {
                    rows.push(("Interfaces", "none found".into()));
                    rows.push(("Host name", net.host.clone()));
                    notes.push("The kernel lists no network interface at all.".into());
                }
            }
            if !net.others.is_empty() {
                notes.push(format!("Other links: {}", net.others.join(", ")));
            }
            notes.push(format!("Name servers from {}.", net.dns_source));

            let y = grid(pm, text, x, y, &rows);
            // Four lines is what fits under a four-row grid; the ones that
            // survive the cut are the ones pushed first, which are the ones
            // that say something is wrong.
            notes.truncate(4);
            note(pm, text, x, y + 14.0, &notes);
        }
        Page::Sound => {
            let (sound, _) = current();
            if !sound.present {
                note(
                    pm,
                    text,
                    x,
                    y + 8.0,
                    &[
                        "No sound server is running.".to_string(),
                        "The top bar no longer shows a volume chip; this page".to_string(),
                        "is where volume lives when audio is available.".to_string(),
                        "PipeWire starts with the desktop session; if this".to_string(),
                        // Not `systemctl status starx-audio`. That unit does
                        // not exist -- the compositor starts the sound stack
                        // itself, inside its session, because WirePlumber
                        // needs the session bus a system unit does not get.
                        // The advice used to name it, and it answered with
                        // silence about something that had never run.
                        "persists, look at: journalctl -t starx".to_string(),
                    ],
                );
            } else {
                let shown = if sound.muted {
                    "Muted".to_string()
                } else {
                    format!("{}%", sound.volume)
                };
                text.draw(&mut pm.as_mut(), &format!("Volume - {shown}"), x, y + 8.0, 11.5, false, dim());

                let sl = slider_rect();
                if let Some(p) = round_rect(sl, 5.0) {
                    fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 22)));
                }
                let filled = sl.width() * (sound.volume as f32 / 100.0);
                if filled > 1.0 {
                    if let Some(r) = Rect::from_xywh(sl.left(), sl.top(), filled, sl.height()) {
                        if let Some(p) = round_rect(r, 5.0) {
                            // Muted still shows the level, just greyed: the
                            // number does not change when you mute, and drawing
                            // it as zero would say it did.
                            let c = if sound.muted {
                                Color::from_rgba8(255, 255, 255, 60)
                            } else {
                                accent
                            };
                            fill(pm, &p, &solid(c));
                        }
                    }
                }
                // The handle, so it reads as something you can move.
                let hx = sl.left() + filled;
                if let Some(r) = Rect::from_xywh(hx - 6.0, sl.top() - 5.0, 12.0, 20.0) {
                    if let Some(p) = round_rect(r, 6.0) {
                        fill(pm, &p, &solid(Color::from_rgba8(236, 240, 250, 235)));
                    }
                }

                let m = mute_rect();
                let hot = hover == Some(Hit::Mute);
                if let Some(p) = round_rect(m, 9.0) {
                    let a = if hot { 26 } else { 16 };
                    fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, a)));
                }
                let label = if sound.muted { "Unmute" } else { "Mute" };
                text.draw(&mut pm.as_mut(), label, m.left() + 14.0, m.top() + 20.0, 13.0, false, fg());

                grid(
                    pm,
                    text,
                    x,
                    TITLE_H + 124.0,
                    &[("Output", fit(text, &sound.device, 12.5, 320.0))],
                );
            }
        }

        Page::DateTime => {
            let (_, clock) = current();
            let zone = if clock.zone.is_empty() { "unknown".to_string() } else { clock.zone.clone() };

            text.draw(&mut pm.as_mut(), "Network time", x, y + 8.0, 11.5, false, dim());
            let r = ntp_rect();
            let hot = hover == Some(Hit::Ntp);
            if let Some(p) = round_rect(r, 9.0) {
                let a = if hot { 26 } else { 16 };
                fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, a)));
            }
            let label = if clock.ntp { "On" } else { "Off" };
            text.draw(&mut pm.as_mut(), label, r.left() + 14.0, r.top() + 20.0, 13.0, false, fg());
            let state = if clock.ntp && clock.synced {
                "Clock is synchronised."
            } else if clock.ntp {
                "Synchronising."
            } else {
                "The clock is set by hand."
            };
            text.draw(&mut pm.as_mut(), state, r.right() + 14.0, r.top() + 20.0, 11.5, false, dim());

            text.draw(&mut pm.as_mut(), &format!("Time zone - {zone}"), x, TITLE_H + 94.0, 11.5, false, dim());
            for (i, z) in ZONES.iter().enumerate() {
                let zr = zone_rect(i);
                let chosen = *z == zone;
                if chosen || hover == Some(Hit::Zone(i)) {
                    if let Some(p) = round_rect(zr, 7.0) {
                        let a = if chosen { 30 } else { 14 };
                        fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, a)));
                    }
                }
                let c = if chosen { fg() } else { dim() };
                text.draw(&mut pm.as_mut(), z, zr.left() + 12.0, zr.top() + 18.0, 12.5, false, c);
            }
        }


        Page::Apps => {
            // Honest lanes — not a fake storefront.
            let apt = crate::store::apt_sample(8);
            let flatpak = crate::store::flatpak_sample(6);
            let wine = crate::store::wine_status();
            let mut yy = y;
            text.draw(&mut pm.as_mut(), "System packages (apt)", x, yy + 8.0, 12.0, true, fg());
            yy += 28.0;
            if apt.is_empty() {
                note(pm, text, x, yy, &["No dpkg/apt inventory readable.".into()]);
                yy += 40.0;
            } else {
                for line in &apt {
                    text.draw(&mut pm.as_mut(), line, x, yy + 14.0, 12.0, false, dim());
                    yy += 22.0;
                }
                yy += 10.0;
            }
            text.draw(&mut pm.as_mut(), "Flatpak", x, yy + 8.0, 12.0, true, fg());
            yy += 28.0;
            if flatpak.is_empty() {
                note(
                    pm,
                    text,
                    x,
                    yy,
                    &[
                        "Flatpak is not installed, or no apps are listed.".into(),
                        "Install stub: Settings cannot download packages yet.".into(),
                    ],
                );
                yy += 52.0;
            } else {
                for line in &flatpak {
                    text.draw(&mut pm.as_mut(), line, x, yy + 14.0, 12.0, false, dim());
                    yy += 22.0;
                }
                yy += 10.0;
            }
            text.draw(&mut pm.as_mut(), "Windows apps (Wine)", x, yy + 8.0, 12.0, true, fg());
            yy += 28.0;
            note(pm, text, x, yy, &wine);
        }

        Page::Appearance => {
            // Named as well as ringed: the ring says which swatch is chosen,
            // and "Custom" is the only way an accent hand-edited into the
            // config file shows up as deliberate rather than as nothing.
            let name = theme.accent_name().unwrap_or("Custom");
            let label = format!("Accent - {name}");
            text.draw(&mut pm.as_mut(), &label, x, y + 8.0, 11.5, false, dim());
            for (i, (_, rgb)) in ACCENTS.iter().enumerate() {
                let r = accent_rect(i);
                let col =
                    Color::from_rgba8((rgb >> 16) as u8, (rgb >> 8) as u8, *rgb as u8, 255);
                if let Some(p) = round_rect(r, 8.0) {
                    fill(pm, &p, &solid(col));
                }
                let chosen = *rgb == theme.accent;
                if chosen || hover == Some(Hit::Accent(i)) {
                    // A ring rather than a tick: it does not cover the colour
                    // being chosen.
                    let ring = Rect::from_xywh(
                        r.left() - 3.0,
                        r.top() - 3.0,
                        r.width() + 6.0,
                        r.height() + 6.0,
                    )
                    .and_then(|rr| round_rect(rr, 11.0));
                    if let Some(p) = ring {
                        let a = if chosen { 220 } else { 90 };
                        pm.stroke_path(
                            &p,
                            &solid(Color::from_rgba8(255, 255, 255, a)),
                            &tiny_skia::Stroke { width: 1.6, ..Default::default() },
                            tiny_skia::Transform::identity(),
                            None,
                        );
                    }
                }
            }

            text.draw(&mut pm.as_mut(), "Clock", x, TITLE_H + 104.0, 11.5, false, dim());
            let r = clock_rect();
            let bg = if hover == Some(Hit::ClockFormat) { 26 } else { 16 };
            if let Some(p) = round_rect(r, 9.0) {
                fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, bg)));
            }
            let label = if theme.clock24 { "24-hour" } else { "12-hour" };
            text.draw(&mut pm.as_mut(), label, r.left() + 14.0, r.top() + 20.0, 13.0, false, fg());
            text.draw(
                &mut pm.as_mut(),
                "The bar reads this on every tick.",
                r.right() + 14.0,
                r.top() + 20.0,
                11.5,
                false,
                dim(),
            );

            // Wallpapers. Wider than the accent swatches and filled with a
            // gradient rather than a colour, because that is what the wallpaper
            // is -- a flat chip would say nothing about which one this is.
            let wp = WALLPAPERS.get(theme.wallpaper).map(|w| w.0).unwrap_or("Capsules");
            let label = format!("Wallpaper - {wp}");
            text.draw(&mut pm.as_mut(), &label, x, TITLE_H + 170.0, 11.5, false, dim());
            for (i, (_, from, to)) in WALLPAPERS.iter().enumerate() {
                let r = wallpaper_rect(i);
                if let Some(p) = round_rect(r, 8.0) {
                    fill(pm, &p, &crate::render::gradient(r, *from, *to));
                    // A hairline on every swatch, for the sake of the one that
                    // is the bare ground: charcoal on a charcoal panel is an
                    // empty slot rather than a choice. The three that carry a
                    // gradient do not need it and are not hurt by it.
                    pm.stroke_path(
                        &p,
                        &solid(Color::from_rgba8(255, 255, 255, 34)),
                        &tiny_skia::Stroke { width: 1.0, ..Default::default() },
                        tiny_skia::Transform::identity(),
                        None,
                    );
                }
                let chosen = i == theme.wallpaper;
                if chosen || hover == Some(Hit::Wallpaper(i)) {
                    let ring = Rect::from_xywh(
                        r.left() - 3.0,
                        r.top() - 3.0,
                        r.width() + 6.0,
                        r.height() + 6.0,
                    )
                    .and_then(|rr| round_rect(rr, 11.0));
                    if let Some(p) = ring {
                        let a = if chosen { 220 } else { 90 };
                        pm.stroke_path(
                            &p,
                            &solid(Color::from_rgba8(255, 255, 255, a)),
                            &tiny_skia::Stroke { width: 1.6, ..Default::default() },
                            tiny_skia::Transform::identity(),
                            None,
                        );
                    }
                }
            }

            // The real path, not the usual one: XDG_CONFIG_HOME moves it, and
            // naming a file the settings are not in is worse than naming none.
            let path = config_path()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| "nowhere - no HOME is set".into());
            note(
                pm,
                text,
                x,
                TITLE_H + 240.0,
                &[
                    "All three take effect the moment they are clicked,".to_string(),
                    format!("and are saved to {path}."),
                ],
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Page;

    /// Every page reaches the sidebar.
    ///
    /// A page that exists but is not in `ALL` cannot be clicked, and nothing
    /// says so -- it simply is not there. The match below has no wildcard, so
    /// adding a variant stops this compiling until somebody looks at it, and
    /// the count then fails until the variant is in the list as well.
    #[test]
    fn the_sidebar_lists_every_page() {
        for page in Page::ALL {
            match page {
                Page::About
                | Page::Display
                | Page::Sound
                | Page::Network
                | Page::Keyboard
                | Page::DateTime
                | Page::Appearance
                | Page::Apps => {}
            }
            assert!(!page.label().is_empty(), "a page with no name in the nav");
        }
        assert_eq!(Page::ALL.len(), 8, "a page was added but not listed");
    }

    /// Two pages with the same name would be indistinguishable in the nav.
    #[test]
    fn page_names_are_distinct() {
        let mut seen: Vec<&str> = Page::ALL.iter().map(|p| p.label()).collect();
        seen.sort_unstable();
        let before = seen.len();
        seen.dedup();
        assert_eq!(before, seen.len(), "two pages share a name");
    }

    /// The wallpaper list is a hand-kept mirror of the compositor's, and a
    /// swatch that sends a name nothing answers to is a control that does
    /// nothing. This cannot see across the crate boundary -- neither half
    /// depends on the other -- so it checks what it can: that no two swatches
    /// claim the same wallpaper, that every one has a name, and that the name
    /// the compositor is sent is the panel's own name in lower case.
    #[test]
    fn every_wallpaper_has_its_own_name() {
        use super::{Theme, WALLPAPERS};
        let mut seen: Vec<&str> = WALLPAPERS.iter().map(|w| w.0).collect();
        seen.sort_unstable();
        let before = seen.len();
        seen.dedup();
        assert_eq!(before, seen.len(), "two wallpapers share a name");
        for (i, (name, _, _)) in WALLPAPERS.iter().enumerate() {
            assert!(!name.is_empty(), "a wallpaper with no name");
            let t = Theme { wallpaper: i, ..Theme::default() };
            assert_eq!(t.wallpaper_name(), *name);
            assert_eq!(t.wallpaper_key(), name.to_lowercase());
        }
    }

    /// An index past the end is not a panic and not a blank: a config file can
    /// name a wallpaper that no longer exists, and the panel still has to draw
    /// something and the compositor still has to be sent something it knows.
    #[test]
    fn a_wallpaper_that_is_gone_falls_back() {
        use super::Theme;
        let t = Theme { wallpaper: 99, ..Theme::default() };
        assert_eq!(t.wallpaper_name(), "Capsules");
        assert_eq!(t.wallpaper_key(), "capsules");
    }
}
