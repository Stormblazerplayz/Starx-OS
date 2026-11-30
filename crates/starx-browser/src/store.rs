//! What the browser remembers between runs.
//!
//! Two plain text files under `~/.local/share/starx-browser`, one line each.
//! Not a database: history and bookmarks are a few thousand lines at most, they
//! are read once at startup, and a format you can open in a text editor and fix
//! by hand is worth more here than one that needs a tool.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Strip what would break the file format.
///
/// These files are one record per line, tab-separated, and a page chooses its
/// own title. A title containing a tab or a newline is not a corrupt file by
/// accident -- it is a page writing whatever rows it likes into your history.
fn one_line(text: &str) -> String {
    text.replace(['\t', '\n', '\r'], " ")
}

/// Replace a file in one step.
///
/// Writing in place truncates first, so an interrupted write -- or a second
/// browser window saving at the same moment -- leaves a half-file. Writing
/// beside it and renaming means a reader sees either the old file or the new
/// one, never part of both.
fn write_atomically(path: &Path, body: &str) {
    let Some(dir) = path.parent() else { return };
    let _ = std::fs::create_dir_all(dir);
    let tmp = path.with_extension("tmp");
    match std::fs::File::create(&tmp) {
        Ok(mut f) => {
            if f.write_all(body.as_bytes()).is_err() {
                let _ = std::fs::remove_file(&tmp);
                return;
            }
            let _ = f.sync_all();
            let _ = std::fs::rename(&tmp, path);
        }
        Err(_) => {}
    }
}

fn data_dir() -> PathBuf {
    let base = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{}/.local/share", std::env::var("HOME").unwrap_or_default()));
    PathBuf::from(base).join("starx-browser")
}

/// Where a page has been, and what it was called.
///
/// Kept as visit counts rather than a log: the address bar wants "the places
/// you go", and a list of every visit answers a different question. It also
/// stops a site you opened once from crowding out one you use daily.
pub struct History {
    /// url -> (title, visits)
    entries: HashMap<String, (String, u32)>,
    path: PathBuf,
}

impl History {
    pub fn load() -> Self {
        let path = data_dir().join("history");
        let mut entries = HashMap::new();
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                // count \t url \t title
                let mut parts = line.splitn(3, '\t');
                let (Some(count), Some(url)) = (parts.next(), parts.next()) else { continue };
                let title = parts.next().unwrap_or("").to_string();
                let count: u32 = count.parse().unwrap_or(1);
                entries.insert(url.to_string(), (title, count));
            }
        }
        Self { entries, path }
    }

    /// Note a title for somewhere already visited, without counting a visit.
    ///
    /// A page can change its title many times while it loads, and each one used
    /// to count as another visit and rewrite the whole file from the UI thread.
    pub fn retitle(&mut self, url: &str, title: &str) {
        if url.is_empty() || title.is_empty() {
            return;
        }
        let Some(e) = self.entries.get_mut(url) else { return };
        if e.0 == title {
            return;
        }
        e.0 = title.to_string();
        self.save();
    }

    pub fn record(&mut self, url: &str, title: &str) {
        // about:blank is where a new tab starts; it is not somewhere you went.
        if url.is_empty() || url.starts_with("about:") {
            return;
        }
        let e = self.entries.entry(url.to_string()).or_insert((String::new(), 0));
        e.1 += 1;
        if !title.is_empty() {
            e.0 = title.to_string();
        }
        self.save();
    }

    fn save(&self) {
        // Written whole each time: the file is small, and a rename is the only
        // way to be sure a reader never sees half of it.
        let mut out = String::new();
        for (url, (title, count)) in &self.entries {
            out.push_str(&format!("{count}\t{}\t{}\n", one_line(url), one_line(title)));
        }
        write_atomically(&self.path, &out);
    }

    /// Addresses matching what has been typed, most visited first.
    pub fn matches(&self, query: &str, limit: usize) -> Vec<(String, String)> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        let mut hits: Vec<(&String, &(String, u32))> = self
            .entries
            .iter()
            .filter(|(url, (title, _))| {
                url.to_lowercase().contains(&q) || title.to_lowercase().contains(&q)
            })
            .collect();
        // Visits first, then alphabetically, so the order is stable between
        // runs rather than following the hash map.
        hits.sort_by(|a, b| b.1 .1.cmp(&a.1 .1).then_with(|| a.0.cmp(b.0)));
        hits.into_iter()
            .take(limit)
            .map(|(url, (title, _))| (url.clone(), title.clone()))
            .collect()
    }
}

/// Pages kept on purpose.
pub struct Bookmarks {
    entries: Vec<(String, String)>,
    path: PathBuf,
}

impl Bookmarks {
    pub fn load() -> Self {
        let path = data_dir().join("bookmarks");
        let mut entries = Vec::new();
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                let mut parts = line.splitn(2, '\t');
                if let Some(url) = parts.next() {
                    if url.is_empty() {
                        continue;
                    }
                    entries.push((url.to_string(), parts.next().unwrap_or("").to_string()));
                }
            }
        }
        Self { entries, path }
    }

    pub fn contains(&self, url: &str) -> bool {
        self.entries.iter().any(|(u, _)| u == url)
    }

    /// Add, or remove if it is already there. Returns whether it is now saved.
    pub fn toggle(&mut self, url: &str, title: &str) -> bool {
        if url.is_empty() || url.starts_with("about:") {
            return false;
        }
        let saved = if let Some(i) = self.entries.iter().position(|(u, _)| u == url) {
            self.entries.remove(i);
            false
        } else {
            self.entries.push((url.to_string(), title.to_string()));
            true
        };
        self.save();
        saved
    }

    pub fn all(&self) -> &[(String, String)] {
        &self.entries
    }

    fn save(&self) {
        let mut out = String::new();
        for (url, title) in &self.entries {
            out.push_str(&format!("{}\t{}\n", one_line(url), one_line(title)));
        }
        write_atomically(&self.path, &out);
    }
}

/// Where downloads go.
///
/// ~/Downloads if it exists, the home directory otherwise — inventing a folder
/// the user did not ask for is worse than putting the file somewhere obvious.
pub fn download_dir() -> PathBuf {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()));
    let downloads = home.join("Downloads");
    if downloads.is_dir() {
        downloads
    } else {
        home
    }
}

/// A name that will not overwrite something already there.
pub fn unique_path(dir: &std::path::Path, name: &str) -> PathBuf {
    // A server-supplied filename is not to be trusted with path separators,
    // Windows separators, or the special names that would walk out of `dir`.
    let name = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .trim();
    let name = if name.is_empty() || name == "." || name == ".." {
        "download"
    } else {
        name
    };
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) => (s.to_string(), format!(".{e}")),
        None => (name.to_string(), String::new()),
    };
    for n in 1..1000 {
        let candidate = dir.join(format!("{stem} ({n}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    first
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn unique_path_strips_separators_and_dotdot() {
        let dir = std::env::temp_dir().join("starx-browser-unique-path-test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let p = unique_path(&dir, "../../etc/passwd");
        assert_eq!(p, dir.join("passwd"));

        let p = unique_path(&dir, r"..\\..\\evil");
        assert_eq!(p.file_name().unwrap(), "evil");

        let p = unique_path(&dir, "..");
        assert_eq!(p, dir.join("download"));

        let p = unique_path(&dir, "");
        assert_eq!(p, dir.join("download"));

        // Collision: invent a second name rather than overwrite.
        fs::write(dir.join("report.pdf"), b"x").unwrap();
        let p = unique_path(&dir, "report.pdf");
        assert_eq!(p, dir.join("report (1).pdf"));

        let _ = fs::remove_dir_all(&dir);
    }
}
