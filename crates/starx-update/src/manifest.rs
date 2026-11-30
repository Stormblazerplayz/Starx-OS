//! What an update says it contains, and the rules about what it may touch.
//!
//! A bundle is signed as a whole through its manifest, and the manifest holds
//! the SHA-256 of every file, so one signature covers every byte. The manifest
//! is plain text, one entry per line, parsed strictly: anything unexpected is a
//! refusal, because a lenient parser is where a hostile update would live.
//!
//! The signature is the owner's proof; the path rules below are a second wall.
//! A signed bundle can only write under the places an update is for (programs,
//! libraries, themes, Starx's own configuration), never the accounts, the
//! password files, the setuid helpers, the kernel's modules or the updater's
//! own key.

use crate::sha2::{hex, unhex};

pub const MAGIC: &[u8; 9] = b"STARXUP1\n";
/// Mixed into what is signed, so a signature made for another purpose can never pass as an update.
pub const SIG_CONTEXT: &[u8] = b"starx-update-v1\0";
pub const MAX_MANIFEST: usize = 1 << 20;
pub const MAX_ENTRIES: usize = 50_000;
pub const MAX_FILE: u64 = 1 << 31;
pub const MAX_TOTAL: u64 = 4 << 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    File { path: String, mode: u32, size: u64, sha256: [u8; 32] },
    Delete { path: String },
}

impl Entry {
    pub fn path(&self) -> &str {
        match self {
            Entry::File { path, .. } | Entry::Delete { path } => path,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub name: String,
    pub version: u64,
    pub created: String,
    pub note: String,
    pub entries: Vec<Entry>,
}

/// Where an update may write.
const ALLOWED: &[&str] = &["usr/", "opt/", "etc/starx/", "etc/xdg/", "etc/fonts/"];

/// What an update may never touch, even under an allowed place.
const DENIED_PREFIXES: &[&str] = &[
    "usr/sbin/",            // the system's own tools and the setuid helpers live here
    "usr/lib/modules/",     // kernel modules (the kernel is not updated from inside)
    "usr/lib/firmware/",
    "usr/lib/sudo/",
    "usr/lib/polkit-1/",
    "usr/lib/dbus-1.0/",
    "usr/lib/openssh/",
    "usr/lib/systemd/",
    "usr/share/polkit-1/",
    "etc/starx/update.pub", // the key an update is checked against: only a person replaces it
];

const DENIED_EXACT: &[&str] = &[
    "usr/bin/sudo",
    "usr/bin/su",
    "usr/bin/passwd",
    "usr/bin/mount",
    "usr/bin/umount",
    "usr/bin/chsh",
    "usr/bin/chfn",
    "usr/bin/newgrp",
    "usr/bin/gpasswd",
    "usr/bin/pkexec",
    "usr/bin/ssh-agent",
];

/// Is this a place an update may write? `Ok` or the reason.
pub fn check_path(p: &str) -> Result<(), String> {
    if p.is_empty() || p.len() > 1024 {
        return Err("empty or too long".into());
    }
    if p.starts_with('/') {
        return Err("absolute".into());
    }
    if p.ends_with('/') {
        return Err("ends with a slash".into());
    }
    for c in p.split('/') {
        if c.is_empty() {
            return Err("an empty component".into());
        }
        if c == "." || c == ".." {
            return Err("a . or .. component".into());
        }
        if c.len() > 255 {
            return Err("a component over 255 bytes".into());
        }
        if c.chars().any(|ch| (ch as u32) < 0x20 || ch as u32 == 0x7f || ch == '\\') {
            return Err("a control character or backslash".into());
        }
    }
    if !ALLOWED.iter().any(|a| p.starts_with(a)) {
        return Err(format!("not under a place updates are for ({})", ALLOWED.join(", ")));
    }
    if DENIED_PREFIXES.iter().any(|d| p.starts_with(d)) || DENIED_EXACT.contains(&p) {
        return Err("a path updates never touch".into());
    }
    Ok(())
}

fn check_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 64 && n.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

fn one_line(s: &str, max: usize) -> Result<(), String> {
    if s.len() > max || s.chars().any(|c| (c as u32) < 0x20 && c != '\t' || c as u32 == 0x7f) {
        return Err(format!("not a plain line of at most {max} bytes"));
    }
    Ok(())
}

impl Manifest {
    pub fn to_text(&self) -> String {
        let mut s = String::from("starx-update 1\n");
        s.push_str(&format!("name {}\nversion {}\n", self.name, self.version));
        if !self.created.is_empty() {
            s.push_str(&format!("created {}\n", self.created));
        }
        if !self.note.is_empty() {
            s.push_str(&format!("note {}\n", self.note));
        }
        for e in &self.entries {
            match e {
                Entry::File { path, mode, size, sha256 } => s.push_str(&format!("file {} {:o} {} {}\n", size, mode, hex(sha256), path)),
                Entry::Delete { path } => s.push_str(&format!("delete {}\n", path)),
            }
        }
        s
    }

    /// Strict: every irregularity is an error.
    pub fn parse(bytes: &[u8]) -> Result<Manifest, String> {
        if bytes.len() > MAX_MANIFEST {
            return Err("the manifest is over 1 MiB".into());
        }
        let text = std::str::from_utf8(bytes).map_err(|_| "the manifest is not UTF-8".to_string())?;
        if text.contains('\0') || text.contains('\r') {
            return Err("the manifest has a NUL or a carriage return".into());
        }
        if !text.ends_with('\n') {
            return Err("the manifest does not end with a newline".into());
        }
        let mut lines = text[..text.len() - 1].split('\n');
        if lines.next() != Some("starx-update 1") {
            return Err("not a version 1 manifest".into());
        }
        let mut m = Manifest { name: String::new(), version: 0, created: String::new(), note: String::new(), entries: Vec::new() };
        let (mut have_name, mut have_version, mut have_created, mut have_note, mut in_entries) = (false, false, false, false, false);
        let mut total = 0u64;
        for (n, line) in lines.enumerate() {
            let at = n + 2;
            let (key, rest) = line.split_once(' ').ok_or_else(|| format!("line {at}: no value"))?;
            match key {
                "name" | "version" | "created" | "note" if in_entries => return Err(format!("line {at}: {key} after the file entries")),
                "name" => {
                    if have_name || !check_name(rest) {
                        return Err(format!("line {at}: bad or repeated name"));
                    }
                    m.name = rest.into();
                    have_name = true;
                }
                "version" => {
                    if have_version {
                        return Err(format!("line {at}: repeated version"));
                    }
                    m.version = rest.parse::<u64>().map_err(|_| format!("line {at}: bad version"))?;
                    if m.version == 0 {
                        return Err(format!("line {at}: version 0"));
                    }
                    have_version = true;
                }
                "created" => {
                    if have_created {
                        return Err(format!("line {at}: repeated created"));
                    }
                    one_line(rest, 64).map_err(|e| format!("line {at}: created {e}"))?;
                    m.created = rest.into();
                    have_created = true;
                }
                "note" => {
                    if have_note {
                        return Err(format!("line {at}: repeated note"));
                    }
                    one_line(rest, 400).map_err(|e| format!("line {at}: note {e}"))?;
                    m.note = rest.into();
                    have_note = true;
                }
                "file" => {
                    in_entries = true;
                    let mut p = rest.splitn(4, ' ');
                    let (size, mode, sha, path) = (p.next(), p.next(), p.next(), p.next());
                    let (Some(size), Some(mode), Some(sha), Some(path)) = (size, mode, sha, path) else {
                        return Err(format!("line {at}: a file line is: size mode sha256 path"));
                    };
                    let size = size.parse::<u64>().map_err(|_| format!("line {at}: bad size"))?;
                    if size > MAX_FILE {
                        return Err(format!("line {at}: a file over 2 GiB"));
                    }
                    total += size;
                    if total > MAX_TOTAL {
                        return Err(format!("line {at}: over 4 GiB in all"));
                    }
                    let mode = u32::from_str_radix(mode, 8).map_err(|_| format!("line {at}: bad mode"))?;
                    if mode & !0o777 != 0 || mode & 0o7000 != 0 {
                        return Err(format!("line {at}: a mode with setuid, setgid or sticky bits"));
                    }
                    if mode & 0o022 != 0 {
                        return Err(format!("line {at}: a group- or world-writable file"));
                    }
                    if mode & 0o400 == 0 {
                        return Err(format!("line {at}: a file the owner cannot read"));
                    }
                    let sha: [u8; 32] = unhex(sha).and_then(|v| v.try_into().ok()).ok_or_else(|| format!("line {at}: bad sha256"))?;
                    check_path(path).map_err(|e| format!("line {at}: {path}: {e}"))?;
                    m.entries.push(Entry::File { path: path.into(), mode, size, sha256: sha });
                }
                "delete" => {
                    in_entries = true;
                    check_path(rest).map_err(|e| format!("line {at}: {rest}: {e}"))?;
                    m.entries.push(Entry::Delete { path: rest.into() });
                }
                other => return Err(format!("line {at}: unknown key {other:?}")),
            }
            if m.entries.len() > MAX_ENTRIES {
                return Err("too many entries".into());
            }
        }
        if !have_name || !have_version {
            return Err("a manifest needs a name and a version".into());
        }
        // no path twice, and no path that is both a file and a folder of another
        let mut paths: Vec<&str> = m.entries.iter().map(|e| e.path()).collect();
        paths.sort_unstable();
        for w in paths.windows(2) {
            if w[0] == w[1] {
                return Err(format!("{} is listed twice", w[0]));
            }
            if w[1].starts_with(w[0]) && w[1].as_bytes().get(w[0].len()) == Some(&b'/') {
                return Err(format!("{} is both a file and a folder of {}", w[0], w[1]));
            }
        }
        Ok(m)
    }

    pub fn payload_size(&self) -> u64 {
        self.entries.iter().map(|e| if let Entry::File { size, .. } = e { *size } else { 0 }).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0000000000000000000000000000000000000000000000000000000000000001";

    fn manifest(extra: &str) -> Vec<u8> {
        format!("starx-update 1\nname test-1\nversion 3\ncreated 2026-10-11\nnote hello world\nfile 12 755 {SHA} usr/bin/thing\n{extra}").into_bytes()
    }

    #[test]
    fn a_good_manifest_round_trips_through_text() {
        let m = Manifest::parse(&manifest("delete usr/share/old/file\n")).unwrap();
        assert_eq!((m.name.as_str(), m.version, m.note.as_str()), ("test-1", 3, "hello world"));
        assert_eq!(m.entries.len(), 2);
        assert_eq!(Manifest::parse(m.to_text().as_bytes()).unwrap(), m);
        assert_eq!(m.payload_size(), 12);
    }

    #[test]
    fn paths_are_checked_one_rule_at_a_time() {
        for (p, ok) in [
            ("usr/bin/starx-shell", true),
            ("usr/share/starx-files/themes/Starx/gtk-3.0/gtk-dark.css", true),
            ("opt/firefox/firefox", true),
            ("etc/starx/pool.conf", true),
            ("etc/starx/update.pub", false),
            ("etc/passwd", false),
            ("etc/shadow", false),
            ("etc/sudoers.d/orbit", false),
            ("home/orbit/.bashrc", false),
            ("boot/vmlinuz", false),
            ("/usr/bin/x", false),
            ("usr/bin/../../etc/passwd", false),
            ("usr/./bin/x", false),
            ("usr//bin/x", false),
            ("usr/bin/x/", false),
            ("usr/bin/a\\b", false),
            ("usr/bin/a\u{1}b", false),
            ("usr/sbin/init", false),
            ("usr/bin/sudo", false),
            ("usr/lib/modules/6.12/kernel.ko", false),
            ("var/lib/starx-update/state", false),
            ("", false),
        ] {
            assert_eq!(check_path(p).is_ok(), ok, "{p:?}: {:?}", check_path(p));
        }
        assert!(check_path(&format!("usr/{}", "a".repeat(300))).is_err(), "a component over 255 bytes");
        assert!(check_path(&format!("usr/{}", "a/".repeat(600))).is_err(), "over 1024 bytes");
        // the reasons are part of the contract too: each wall is its own, so taking one away is noticed
        // even when another would have turned the path back anyway
        assert_eq!(check_path("/usr/bin/x").unwrap_err(), "absolute");
        assert_eq!(check_path("usr/bin/").unwrap_err(), "ends with a slash");
        assert_eq!(check_path("usr//bin/x").unwrap_err(), "an empty component");
        assert_eq!(check_path("usr/../etc/x").unwrap_err(), "a . or .. component");
    }

    #[test]
    fn the_parser_refuses_every_irregularity() {
        let bad: Vec<(&str, Vec<u8>)> = vec![
            ("no header", b"name x\nversion 1\n".to_vec()),
            ("wrong header", b"starx-update 2\nname x\nversion 1\n".to_vec()),
            ("no newline at the end", b"starx-update 1\nname x\nversion 1".to_vec()),
            ("carriage return", b"starx-update 1\r\nname x\nversion 1\n".to_vec()),
            ("NUL", b"starx-update 1\nname x\0\nversion 1\n".to_vec()),
            ("version 0", b"starx-update 1\nname x\nversion 0\n".to_vec()),
            ("no version", b"starx-update 1\nname x\n".to_vec()),
            ("no name", b"starx-update 1\nversion 1\n".to_vec()),
            ("bad name", b"starx-update 1\nname a b\nversion 1\n".to_vec()),
            ("empty name", b"starx-update 1\nname \nversion 1\n".to_vec()),
            ("repeated name", b"starx-update 1\nname x\nname y\nversion 1\n".to_vec()),
            ("unknown key", b"starx-update 1\nname x\nversion 1\nfoo bar\n".to_vec()),
            ("header after entries", format!("starx-update 1\nname x\nfile 1 644 {SHA} usr/a\nversion 1\n").into_bytes()),
            ("setuid mode", format!("starx-update 1\nname x\nversion 1\nfile 1 4755 {SHA} usr/bin/a\n").into_bytes()),
            ("sticky mode", format!("starx-update 1\nname x\nversion 1\nfile 1 1755 {SHA} usr/bin/a\n").into_bytes()),
            ("world-writable", format!("starx-update 1\nname x\nversion 1\nfile 1 666 {SHA} usr/bin/a\n").into_bytes()),
            ("unreadable", format!("starx-update 1\nname x\nversion 1\nfile 1 000 {SHA} usr/bin/a\n").into_bytes()),
            ("short sha", b"starx-update 1\nname x\nversion 1\nfile 1 644 abcd usr/bin/a\n".to_vec()),
            ("bad size", format!("starx-update 1\nname x\nversion 1\nfile -1 644 {SHA} usr/bin/a\n").into_bytes()),
            ("huge file", format!("starx-update 1\nname x\nversion 1\nfile 4000000000 644 {SHA} usr/bin/a\n").into_bytes()),
            ("missing field", format!("starx-update 1\nname x\nversion 1\nfile 1 644 {SHA}\n").into_bytes()),
            ("path escape", format!("starx-update 1\nname x\nversion 1\nfile 1 644 {SHA} usr/../etc/passwd\n").into_bytes()),
            ("outside the allowed places", format!("starx-update 1\nname x\nversion 1\nfile 1 644 {SHA} etc/passwd\n").into_bytes()),
            ("the same path twice", format!("starx-update 1\nname x\nversion 1\nfile 1 644 {SHA} usr/a\ndelete usr/a\n").into_bytes()),
            ("file and folder", format!("starx-update 1\nname x\nversion 1\nfile 1 644 {SHA} usr/a\nfile 1 644 {SHA} usr/a/b\n").into_bytes()),
            ("not UTF-8", vec![0x73, 0x74, 0xff, 0x0a]),
        ];
        for (what, b) in bad {
            assert!(Manifest::parse(&b).is_err(), "{what} was accepted");
        }
        // a file path that merely shares a prefix with another is fine
        assert!(Manifest::parse(format!("starx-update 1\nname x\nversion 1\nfile 1 644 {SHA} usr/a\nfile 1 644 {SHA} usr/ab\n").as_bytes()).is_ok());
    }

    #[test]
    fn size_limits_hold() {
        let mut big = String::from("starx-update 1\nname x\nversion 1\n");
        for i in 0..3 {
            big.push_str(&format!("file 2000000000 644 {SHA} usr/f{i}\n"));
        }
        assert!(Manifest::parse(big.as_bytes()).is_err(), "over 4 GiB in all");
        let long = format!("starx-update 1\nname x\nversion 1\nnote {}\n", "n".repeat(500));
        assert!(Manifest::parse(long.as_bytes()).is_err(), "a note over 400 bytes");
        assert!(Manifest::parse(&vec![b'a'; MAX_MANIFEST + 1]).is_err());
    }
}
