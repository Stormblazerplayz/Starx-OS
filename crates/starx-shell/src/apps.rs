//! Installed applications, from freedesktop `.desktop` entries.
//!
//! This is how every Linux desktop discovers what is installed: programs drop a
//! small ini file into a known directory. Reading them means the menu shows
//! whatever is actually on the machine rather than a list hardcoded in Starx.

use std::collections::HashSet;

/// One launchable application.
#[derive(Clone)]
pub struct App {
    pub name: String,
    /// Argv, already stripped of the field codes `.desktop` allows.
    pub argv: Vec<String>,
    /// Wants to run inside a terminal emulator.
    pub terminal: bool,
    /// Lowercased name, kept for searching without reallocating per keystroke.
    pub key: String,
    /// The Icon= key verbatim: a theme name, or a path. Resolving it is the
    /// icon cache's job, and it is deliberately not done here — scanning
    /// happens on every menu open, and resolving walks the icon theme.
    pub icon: String,
}

fn dirs() -> Vec<std::path::PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    [
        format!("{home}/.local/share/applications"),
        format!("{home}/.local/prefix/usr/share/applications"),
        "/usr/local/share/applications".to_string(),
        "/usr/share/applications".to_string(),
    ]
    .into_iter()
    .map(std::path::PathBuf::from)
    .collect()
}

/// Strip the field codes a `.desktop` Exec may contain (`%U`, `%f`, ...).
///
/// They are placeholders for files or URLs being opened; launching with none
/// means they must simply be dropped, or the program receives a literal "%U".
fn parse_exec(exec: &str) -> Vec<String> {
    exec.split_whitespace()
        .filter(|t| !(t.starts_with('%') && t.len() == 2))
        .map(|t| t.trim_matches('"').to_string())
        .collect()
}

fn parse(path: &std::path::Path) -> Option<App> {
    let text = std::fs::read_to_string(path).ok()?;

    let mut in_entry = false;
    let (mut name, mut exec, mut terminal, mut hidden, mut is_app) =
        (None::<String>, None::<String>, false, false, false);
    let mut icon = String::new();

    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            // Only the main section; actions and other groups are ignored.
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            // Exact keys only: `Name[de]` and friends are translations.
            "Name" if name.is_none() => name = Some(v.to_string()),
            "Exec" if exec.is_none() => exec = Some(v.to_string()),
            "Icon" if icon.is_empty() => icon = v.to_string(),
            "Terminal" => terminal = v.eq_ignore_ascii_case("true"),
            "NoDisplay" | "Hidden" => hidden |= v.eq_ignore_ascii_case("true"),
            "Type" => is_app = v == "Application",
            _ => {}
        }
    }

    if hidden || !is_app {
        return None;
    }
    let name = name?;
    let argv = parse_exec(&exec?);
    if argv.is_empty() {
        return None;
    }

    Some(App {
        key: name.to_lowercase(),
        name,
        argv,
        terminal,
        icon,
    })
}

/// Every application worth showing, sorted by name.
///
/// Earlier directories win on filename collision, so a user's own entry
/// overrides the system one — the freedesktop precedence rule.
pub fn scan() -> Vec<App> {
    // Starx's own settings, which have no .desktop file because they are not a
    // program. Listed first so it is findable the way everything else is.
    let mut out = vec![App {
        name: "Settings".to_string(),
        argv: vec![crate::settings::MENU_ENTRY.to_string()],
        terminal: false,
        key: "settings".to_string(),
        icon: String::new(),
    }];

    let mut seen = HashSet::new();
    let mut apps = Vec::new();

    for dir in dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let path = e.path();
            if path.extension().and_then(|s| s.to_str()) != Some("desktop") {
                continue;
            }
            let Some(file) = path.file_name().and_then(|s| s.to_str()) else { continue };
            if !seen.insert(file.to_string()) {
                continue;
            }
            if let Some(mut app) = parse(&path) {
                if hidden_helper(&app.name) {
                    continue;
                }
                app.name = polish(&app.name);
                app.key = app.name.to_lowercase();
                apps.push(app);
            }
        }
    }

    apps.sort_by(|a, b| a.key.cmp(&b.key));
    // Settings stays at the top rather than sorting into the S's: it is part of
    // Starx, not something that happens to be installed.
    out.extend(apps);
    out
}

/// Apps whose name contains `query`, case-insensitively.
///
/// Prefix matches sort first: typing "fi" should offer Firefox before anything
/// that merely contains "fi" in the middle.
pub fn filter<'a>(apps: &'a [App], query: &str) -> Vec<&'a App> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return apps.iter().collect();
    }
    let mut hits: Vec<&App> = apps.iter().filter(|a| a.key.contains(&q)).collect();
    hits.sort_by_key(|a| !a.key.starts_with(&q));
    hits
}

/// A window's name as a desktop should show it.
///
/// Programs are free to title their windows after themselves, and several do —
/// "foot" is a terminal, not a label anyone wants on their screen. Titling the
/// ones Starx launches is the real fix; this catches the rest, including
/// anything started from a shell prompt.
pub fn display_name(app_id: &str, title: &str) -> String {
    // The trailing segment of a reverse-DNS app id: org.gnome.Epiphany -> epiphany.
    let key = app_id.rsplit('.').next().unwrap_or(app_id).to_lowercase();

    let friendly = match key.as_str() {
        "foot" | "alacritty" | "kitty" | "xterm" | "urxvt" | "wezterm" => Some("Terminal"),
        "pcmanfm" | "nautilus" | "thunar" | "nemo" => Some("Files"),
        "galculator" | "gnome-calculator" | "kcalc" => Some("Calculator"),
        "mousepad" | "gedit" | "gnome-text-editor" | "kate" => Some("Text Editor"),
        _ => None,
    };

    match friendly {
        // A terminal's title is usually the running command, which is worth
        // keeping when it says something; "foot" is not.
        Some(name) if title.is_empty() || title.eq_ignore_ascii_case(&key) => name.to_string(),
        Some(name) if title.eq_ignore_ascii_case(name) => name.to_string(),
        Some(name) => format!("{name} — {title}"),
        None if title.is_empty() => app_id.to_string(),
        None => title.to_string(),
    }
}

/// Entries that exist to be launched by something else, not by a person.
///
/// foot ships three desktop files — the terminal, and a client and a server for
/// its daemon mode. Two of them in a menu are just noise.
fn hidden_helper(name: &str) -> bool {
    let n = name.to_lowercase();
    n.ends_with(" server") || n.ends_with(" client") || n.ends_with(" (daemon)")
}

/// A menu label, rather than a program name.
///
/// Packages name their desktop entries after their binaries often enough that
/// a menu built straight from them reads like a directory listing. Only the
/// cases that actually come up are renamed; everything else is left alone,
/// because guessing at names is how you end up mislabelling someone's app.
fn polish(name: &str) -> String {
    match name.to_lowercase().as_str() {
        "foot" => "Terminal".to_string(),
        "pcmanfm" | "file manager pcmanfm" => "Files".to_string(),
        "galculator" => "Calculator".to_string(),
        "mousepad" => "Text Editor".to_string(),
        "epiphany" | "gnome web" => "Web".to_string(),
        _ => name.to_string(),
    }
}
