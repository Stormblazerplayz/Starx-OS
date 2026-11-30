//! Honest app inventory for Settings > Apps.
//!
//! Not a software store. Reports what is already on the machine and states
//! clearly what install stubs cannot do yet.

use std::process::Command;

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).output().ok()?;
    if !out.status.success() && out.stdout.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn apt_sample(limit: usize) -> Vec<String> {
    let raw = match run("dpkg-query", &["-W", "-f=${Package}\n"]) {
        Some(s) => s,
        None => return Vec::new(),
    };
    let mut names: Vec<String> = raw
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    names.sort();
    let interesting = [
        "firefox", "chromium", "libreoffice", "gimp", "vlc", "code", "thunderbird",
        "nautilus", "thunar", "gedit", "mousepad", "kitty", "alacritty",
    ];
    let mut out = Vec::new();
    for key in interesting {
        if let Some(n) = names.iter().find(|n| {
            n.as_str() == key || n.starts_with(&(key.to_string() + "-"))
        }) {
            if !out.contains(n) {
                out.push(n.clone());
            }
        }
        if out.len() >= limit {
            return out;
        }
    }
    for n in names {
        if out.len() >= limit {
            break;
        }
        if !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

pub fn flatpak_sample(limit: usize) -> Vec<String> {
    let raw = match run("flatpak", &["list", "--app", "--columns=application,name"]) {
        Some(s) => s,
        None => return Vec::new(),
    };
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("Application"))
        .take(limit)
        .map(|l| {
            let parts: Vec<&str> = l.split_whitespace().collect();
            if parts.len() >= 2 {
                format!("{} — {}", parts[0], parts[1..].join(" "))
            } else {
                l.to_string()
            }
        })
        .collect()
}

pub fn wine_status() -> Vec<String> {
    let wine = run("wine", &["--version"]).or_else(|| run("wine64", &["--version"]));
    match wine {
        Some(v) => vec![
            format!("Wine available: {}", v.lines().next().unwrap_or("yes").trim()),
            "Win32 lane: .exe launch is best-effort via Wine.".into(),
            "Not Windows: no DirectX/kernel drivers; many installers fail.".into(),
            "Install stub: dropping an .exe here does not auto-install yet.".into(),
        ],
        None => vec![
            "Wine is not installed.".into(),
            "Win32 lane unavailable until wine/wine64 is on PATH.".into(),
            "Starx will not pretend Windows apps install like native packages.".into(),
        ],
    }
}
