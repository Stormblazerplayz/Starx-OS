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
    })
}

/// Every application worth showing, sorted by name.
///
/// Earlier directories win on filename collision, so a user's own entry
/// overrides the system one — the freedesktop precedence rule.
pub fn scan() -> Vec<App> {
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
            if let Some(app) = parse(&path) {
                apps.push(app);
            }
        }
    }

    apps.sort_by(|a, b| a.key.cmp(&b.key));
    apps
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
