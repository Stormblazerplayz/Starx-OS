//! The filesystem the pool reads, as a trait.
//!
//! Everything the pool knows about a machine comes out of /proc and /sys, and
//! the interesting machines -- a laptop with a discrete card, a Ryzen with an
//! iGPU *and* an Arc, a VM with an emulated adapter -- are never the one the
//! tests run on. So every reader takes an `Fs`: the real one for the running
//! system, a rooted one for a tree copied off another machine, and an
//! in-memory one for tests and for replaying a capture.
//!
//! `Recording` wraps any `Fs` and remembers everything the readers asked for
//! and what came back. `starx-pool capture` is that wrapper around a normal
//! snapshot, so a capture holds exactly the files the probe looked at -- no
//! more, which is why it is small, and no less, which is why it replays to the
//! same answer.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

pub trait Fs {
    /// A file's contents, or `None` if it is missing or unreadable. sysfs
    /// attributes fail with EIO or EACCES as often as they are absent, and the
    /// pool treats both the same: not known.
    fn read(&self, path: &str) -> Option<String>;
    /// Names inside a directory, sorted. Empty if it is not one.
    fn list(&self, path: &str) -> Vec<String>;
    /// The last component of where a symlink points: `driver` -> `amdgpu`.
    fn link_name(&self, path: &str) -> Option<String>;
    fn exists(&self, path: &str) -> bool;
}

// ------------------------------------------------------------------ the real one

pub struct RealFs {
    root: PathBuf,
}

impl RealFs {
    pub fn new() -> RealFs {
        RealFs { root: PathBuf::from("/") }
    }

    /// A directory standing in for `/`, e.g. a tree unpacked from another machine.
    pub fn rooted(root: impl Into<PathBuf>) -> RealFs {
        RealFs { root: root.into() }
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }
}

impl Default for RealFs {
    fn default() -> RealFs {
        RealFs::new()
    }
}

impl Fs for RealFs {
    fn read(&self, path: &str) -> Option<String> {
        use std::io::Read;
        let f = std::fs::File::open(self.at(path)).ok()?;
        // An attribute is a few bytes. The cap is for a path that turns out to
        // be a log or a device node: read a megabyte of it, not all of it.
        let mut s = String::new();
        f.take(1 << 20).read_to_string(&mut s).ok()?;
        Some(s)
    }

    fn list(&self, path: &str) -> Vec<String> {
        let mut v: Vec<String> = match std::fs::read_dir(self.at(path)) {
            Ok(rd) => rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect(),
            Err(_) => Vec::new(),
        };
        v.sort();
        v
    }

    fn link_name(&self, path: &str) -> Option<String> {
        let t = std::fs::read_link(self.at(path)).ok()?;
        t.file_name().map(|n| n.to_string_lossy().into_owned())
    }

    fn exists(&self, path: &str) -> bool {
        self.at(path).exists()
    }
}

// ----------------------------------------------------------------- the in-memory one

/// Files, links and directory listings held in memory.
///
/// A listing that was recorded is returned as recorded. One that was not is
/// worked out from the paths: the names one level below it.
#[derive(Default, Clone)]
pub struct MemFs {
    files: BTreeMap<String, String>,
    links: BTreeMap<String, String>,
    lists: BTreeMap<String, Vec<String>>,
}

impl MemFs {
    pub fn new() -> MemFs {
        MemFs::default()
    }

    pub fn file(mut self, path: &str, content: &str) -> MemFs {
        self.files.insert(path.to_string(), content.to_string());
        self
    }

    pub fn link(mut self, path: &str, target_name: &str) -> MemFs {
        self.links.insert(path.to_string(), target_name.to_string());
        self
    }

    pub fn dir(mut self, path: &str, names: &[&str]) -> MemFs {
        self.lists.insert(path.to_string(), names.iter().map(|s| s.to_string()).collect());
        self
    }

    /// Everything in `other` as well; where both have a path, `other` wins.
    pub fn merge(mut self, other: MemFs) -> MemFs {
        self.files.extend(other.files);
        self.links.extend(other.links);
        self.lists.extend(other.lists);
        self
    }

    /// Parse the text `Recording::dump` writes:
    ///
    /// ```text
    /// @file /proc/meminfo
    /// MemTotal:  1014336 kB
    /// @end
    /// @link /sys/class/drm/card0/device/driver simple-framebuffer
    /// @list /sys/class/drm
    /// card0
    /// @end
    /// ```
    pub fn from_dump(text: &str) -> Result<MemFs, String> {
        let mut m = MemFs::new();
        let mut lines = text.lines().enumerate();
        while let Some((n, line)) = lines.next() {
            if line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            let (kind, rest) = line.split_once(' ').unwrap_or((line, ""));
            match kind {
                "@link" => {
                    let (path, name) = rest
                        .split_once(' ')
                        .ok_or_else(|| format!("line {}: @link needs a path and a name", n + 1))?;
                    m.links.insert(path.to_string(), name.to_string());
                }
                "@file" | "@list" => {
                    let mut body = String::new();
                    let mut closed = false;
                    for (_, l) in lines.by_ref() {
                        if l == "@end" {
                            closed = true;
                            break;
                        }
                        body.push_str(l);
                        body.push('\n');
                    }
                    if !closed {
                        return Err(format!("line {}: {} {} has no @end", n + 1, kind, rest));
                    }
                    if kind == "@file" {
                        m.files.insert(rest.to_string(), body);
                    } else {
                        let names: Vec<String> = body.lines().map(|s| s.to_string()).collect();
                        m.lists.insert(rest.to_string(), names);
                    }
                }
                _ => return Err(format!("line {}: unknown entry {:?}", n + 1, kind)),
            }
        }
        Ok(m)
    }
}

fn trim_dir(path: &str) -> &str {
    let p = path.trim_end_matches('/');
    if p.is_empty() {
        "/"
    } else {
        p
    }
}

impl Fs for MemFs {
    fn read(&self, path: &str) -> Option<String> {
        self.files.get(path).cloned()
    }

    fn list(&self, path: &str) -> Vec<String> {
        let dir = trim_dir(path);
        if let Some(v) = self.lists.get(dir) {
            return v.clone();
        }
        let prefix = if dir == "/" { "/".to_string() } else { format!("{dir}/") };
        let mut names = BTreeSet::new();
        for k in self.files.keys().chain(self.links.keys()) {
            if let Some(rest) = k.strip_prefix(&prefix) {
                if let Some(first) = rest.split('/').next() {
                    if !first.is_empty() {
                        names.insert(first.to_string());
                    }
                }
            }
        }
        names.into_iter().collect()
    }

    fn link_name(&self, path: &str) -> Option<String> {
        self.links.get(path).cloned()
    }

    fn exists(&self, path: &str) -> bool {
        let dir = trim_dir(path);
        if self.files.contains_key(dir) || self.links.contains_key(dir) || self.lists.contains_key(dir) {
            return true;
        }
        let prefix = format!("{dir}/");
        self.files.keys().chain(self.links.keys()).any(|k| k.starts_with(&prefix))
    }
}

// ---------------------------------------------------------------------- recording

#[derive(Default)]
struct Seen {
    files: BTreeMap<String, String>,
    links: BTreeMap<String, String>,
    lists: BTreeMap<String, Vec<String>>,
}

/// Remembers what the readers saw.
pub struct Recording<'a> {
    inner: &'a dyn Fs,
    seen: RefCell<Seen>,
}

impl<'a> Recording<'a> {
    pub fn new(inner: &'a dyn Fs) -> Recording<'a> {
        Recording { inner, seen: RefCell::new(Seen::default()) }
    }

    /// Everything that was read, in the text `MemFs::from_dump` takes back.
    pub fn dump(&self) -> String {
        let s = self.seen.borrow();
        let mut out = String::new();
        out.push_str("# starx-pool capture: the files the pool read, and what they said\n");
        for (p, c) in &s.files {
            out.push_str("@file ");
            out.push_str(p);
            out.push('\n');
            out.push_str(c);
            if !c.is_empty() && !c.ends_with('\n') {
                out.push('\n');
            }
            out.push_str("@end\n");
        }
        for (p, n) in &s.links {
            out.push_str(&format!("@link {p} {n}\n"));
        }
        for (p, names) in &s.lists {
            out.push_str("@list ");
            out.push_str(p);
            out.push('\n');
            for n in names {
                out.push_str(n);
                out.push('\n');
            }
            out.push_str("@end\n");
        }
        out
    }
}

impl Fs for Recording<'_> {
    fn read(&self, path: &str) -> Option<String> {
        let r = self.inner.read(path);
        if let Some(c) = &r {
            self.seen.borrow_mut().files.insert(path.to_string(), c.clone());
        }
        r
    }

    fn list(&self, path: &str) -> Vec<String> {
        let r = self.inner.list(path);
        if !r.is_empty() {
            self.seen.borrow_mut().lists.insert(trim_dir(path).to_string(), r.clone());
        }
        r
    }

    fn link_name(&self, path: &str) -> Option<String> {
        let r = self.inner.link_name(path);
        if let Some(n) = &r {
            self.seen.borrow_mut().links.insert(path.to_string(), n.clone());
        }
        r
    }

    fn exists(&self, path: &str) -> bool {
        self.inner.exists(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_memfs_lists_the_names_one_level_down_and_only_once() {
        let m = MemFs::new()
            .file("/sys/class/drm/card0/device/vendor", "0x1002\n")
            .file("/sys/class/drm/card0/device/device", "0x73bf\n")
            .file("/sys/class/drm/card1/device/vendor", "0x8086\n")
            .link("/sys/class/drm/card0/device/driver", "amdgpu");
        assert_eq!(m.list("/sys/class/drm"), vec!["card0", "card1"]);
        assert_eq!(m.list("/sys/class/drm/card0/device"), vec!["device", "driver", "vendor"]);
        assert_eq!(m.list("/sys/class/drm/nothing"), Vec::<String>::new());
        assert!(m.exists("/sys/class/drm/card0"));
        assert!(!m.exists("/sys/class/drm/card9"));
        assert_eq!(m.link_name("/sys/class/drm/card0/device/driver").as_deref(), Some("amdgpu"));
    }

    #[test]
    fn a_capture_replays_to_what_was_read() {
        let real = MemFs::new()
            .file("/proc/meminfo", "MemTotal:  1014336 kB\nMemAvailable:  883048 kB\n")
            .file("/sys/class/drm/card0/device/vendor", "0x1af4\n")
            .link("/sys/class/drm/card0/device/driver", "virtio_gpu")
            .dir("/sys/class/drm", &["card0", "card0-Virtual-1", "version"]);
        let rec = Recording::new(&real);
        assert!(rec.read("/proc/meminfo").is_some());
        assert!(rec.read("/proc/not-there").is_none());
        assert_eq!(rec.list("/sys/class/drm").len(), 3);
        assert_eq!(rec.link_name("/sys/class/drm/card0/device/driver").as_deref(), Some("virtio_gpu"));
        let dump = rec.dump();
        assert!(!dump.contains("not-there"), "a file that was not there is not recorded");
        let back = MemFs::from_dump(&dump).unwrap();
        assert_eq!(back.read("/proc/meminfo"), real.read("/proc/meminfo"));
        assert_eq!(back.list("/sys/class/drm"), vec!["card0", "card0-Virtual-1", "version"]);
        assert_eq!(back.link_name("/sys/class/drm/card0/device/driver").as_deref(), Some("virtio_gpu"));
        assert!(back.read("/proc/not-there").is_none());
    }

    #[test]
    fn a_dump_with_no_end_is_refused_rather_than_half_read() {
        let e = MemFs::from_dump("@file /proc/meminfo\nMemTotal: 1 kB\n").err().unwrap();
        assert!(e.contains("no @end"), "{e}");
        assert!(MemFs::from_dump("@bogus x\n").is_err());
    }

    #[test]
    fn a_rooted_realfs_reads_below_its_root() {
        let dir = std::env::temp_dir().join(format!("starx-pool-fsx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("proc")).unwrap();
        std::fs::write(dir.join("proc/meminfo"), "MemTotal: 5 kB\n").unwrap();
        let fs = RealFs::rooted(&dir);
        assert_eq!(fs.read("/proc/meminfo").as_deref(), Some("MemTotal: 5 kB\n"));
        assert_eq!(fs.list("/proc"), vec!["meminfo"]);
        assert!(fs.read("/proc/nothing").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
