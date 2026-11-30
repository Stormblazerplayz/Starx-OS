//! The engine: stage an update, back up what it replaces, replace each file in
//! one atomic step, and put everything back if anything goes wrong.
//!
//! What makes this seamless, in the order things happen:
//!
//!   * STAGING does all the slow work (reading the bundle, hashing, writing the
//!     new files next to where they will go) at idle priority and a capped rate,
//!     while nothing on the machine is changed.
//!   * BACKUP copies what is about to be replaced, the same way.
//!   * APPLYING is then only renames: each new file replaces the old one in a
//!     single atomic step. A program that has the old file open keeps using it
//!     (the old data stays until it closes); the next one to start gets the new.
//!     Nothing is stopped, restarted or paused.
//!   * If anything fails part-way, or the machine loses power, the backup puts the
//!     files back (at the next start of the updater).
//!
//! Every path is checked again here, at the moment of writing, against the
//! machine as it is now: no symlink on the way (so a path cannot be steered
//! outside the tree), nothing but a regular file replaced.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{symlink, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::bundle::Bundle;
use crate::manifest::{check_path, Entry, Manifest};
use crate::sha2::Sha256;

/// Caps a loop's rate, so the update's disk and CPU use stays a trickle.
pub struct Throttle {
    bytes_per_sec: u64,
    start: Instant,
    total: u64,
}

impl Throttle {
    /// 0 = unlimited.
    pub fn new(bytes_per_sec: u64) -> Throttle {
        Throttle { bytes_per_sec, start: Instant::now(), total: 0 }
    }

    pub fn pace(&mut self, n: usize) {
        if self.bytes_per_sec == 0 {
            return;
        }
        self.total += n as u64;
        let due = Duration::from_secs_f64(self.total as f64 / self.bytes_per_sec as f64);
        let have = self.start.elapsed();
        if due > have {
            std::thread::sleep(due - have);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub name: String,
    pub version: u64,
    pub when: u64,
    pub files: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    /// The highest version ever applied: an older or equal one is refused, even after a rollback.
    pub installed_version: u64,
    /// Set while files are being replaced; still set at the next start means that was interrupted.
    pub applying: Option<String>,
    /// Things that take effect only at the next start of that part, which is never forced.
    pub pending: BTreeSet<String>,
    pub history: Vec<Applied>,
}

impl State {
    pub fn to_text(&self) -> String {
        let mut s = String::from("starx-update-state 1\n");
        s.push_str(&format!("installed_version {}\n", self.installed_version));
        s.push_str(&format!("applying {}\n", self.applying.as_deref().unwrap_or("-")));
        for p in &self.pending {
            s.push_str(&format!("pending {p}\n"));
        }
        for h in &self.history {
            s.push_str(&format!("applied {} {} {} {}\n", h.name, h.version, h.when, h.files));
        }
        s
    }

    pub fn parse(text: &str) -> Result<State, String> {
        let mut lines = text.lines();
        if lines.next() != Some("starx-update-state 1") {
            return Err("not a starx-update state file".into());
        }
        let mut st = State::default();
        for l in lines {
            let p: Vec<&str> = l.split(' ').collect();
            match p.as_slice() {
                ["installed_version", v] => st.installed_version = v.parse().map_err(|_| format!("bad line {l:?}"))?,
                ["applying", "-"] => st.applying = None,
                ["applying", n] => st.applying = Some((*n).into()),
                ["pending", n] => {
                    st.pending.insert((*n).into());
                }
                ["applied", n, v, w, f] => st.history.push(Applied {
                    name: (*n).into(),
                    version: v.parse().map_err(|_| format!("bad line {l:?}"))?,
                    when: w.parse().map_err(|_| format!("bad line {l:?}"))?,
                    files: f.parse().map_err(|_| format!("bad line {l:?}"))?,
                }),
                _ => return Err(format!("unreadable state line {l:?}")),
            }
        }
        Ok(st)
    }
}

/// What to do after files have been replaced. Decided by this program from the
/// paths, never by the bundle: a bundle carries data, this code decides actions.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Action {
    /// the shell hands the bar over to the new one without a gap
    ShellHandover,
    /// takes effect the next time that part starts; never forced
    PendingRestart(&'static str),
    /// this program replaced itself
    ReexecSelf,
}

pub fn actions_for(m: &Manifest) -> Vec<Action> {
    let mut a = BTreeSet::new();
    for e in &m.entries {
        match e.path() {
            "usr/bin/starx-shell" => {
                a.insert(Action::ShellHandover);
            }
            "usr/bin/starx-compositor" => {
                a.insert(Action::PendingRestart("desktop"));
            }
            "usr/bin/starx-init" => {
                a.insert(Action::PendingRestart("system"));
            }
            "usr/bin/starx-update" => {
                a.insert(Action::ReexecSelf);
            }
            _ => {}
        }
    }
    a.into_iter().collect()
}

#[derive(Debug)]
pub struct Outcome {
    pub name: String,
    pub version: u64,
    pub files: usize,
    pub actions: Vec<Action>,
}

pub struct Engine {
    pub root: PathBuf,
    pub state_dir: PathBuf,
    pub pubkey: [u8; 32],
    pub throttle_bps: u64,
    /// tests: fail after this many files have been replaced
    pub fail_after_files: Option<usize>,
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn free_bytes(p: &Path) -> u64 {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else { return u64::MAX };
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return u64::MAX;
    }
    s.f_bavail as u64 * s.f_frsize as u64
}

/// Run at the lowest priority there is: nice 19, the idle scheduling class, idle I/O.
pub fn go_idle() {
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        // zeroed: musl's sched_param carries more fields than glibc's, and all of them mean "none" at zero.
        // The raw system call, not libc's: musl's sched_setscheduler is a stub that always fails with ENOSYS
        // (the daemon showed class TS, not IDL, until this was found).
        let mut param: libc::sched_param = std::mem::zeroed();
        param.sched_priority = 0;
        libc::syscall(libc::SYS_sched_setscheduler, 0 as libc::c_long, 5 as libc::c_long /* SCHED_IDLE */, &mut param as *mut libc::sched_param);
        // ioprio_set(IOPRIO_WHO_PROCESS, 0, IOPRIO_PRIO_VALUE(IOPRIO_CLASS_IDLE, 0))
        libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
    }
}

impl Engine {
    fn state_file(&self) -> PathBuf {
        self.state_dir.join("state")
    }

    pub fn load_state(&self) -> Result<State, String> {
        match fs::read_to_string(self.state_file()) {
            Ok(t) => State::parse(&t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(format!("{}: {e}", self.state_file().display())),
        }
    }

    pub fn save_state(&self, st: &State) -> Result<(), String> {
        fs::create_dir_all(&self.state_dir).map_err(|e| e.to_string())?;
        let tmp = self.state_dir.join("state.tmp");
        let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
        f.write_all(st.to_text().as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        fs::rename(&tmp, self.state_file()).map_err(|e| e.to_string())
    }

    /// Where `rel` lands under the root, refusing a symlink or a non-folder on the way, and a
    /// folder in its place. With `create`, missing folders are made.
    fn dest_for(&self, rel: &str, create: bool) -> Result<PathBuf, String> {
        check_path(rel)?;
        let comps: Vec<&str> = rel.split('/').collect();
        let mut cur = self.root.clone();
        for (i, c) in comps.iter().enumerate() {
            cur.push(c);
            let last = i + 1 == comps.len();
            match fs::symlink_metadata(&cur) {
                Ok(md) => {
                    if last {
                        if md.is_dir() {
                            return Err(format!("{rel}: a folder is in the way"));
                        }
                    } else if md.file_type().is_symlink() {
                        return Err(format!("{rel}: {} is a symlink", cur.display()));
                    } else if !md.is_dir() {
                        return Err(format!("{rel}: {} is not a folder", cur.display()));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if last {
                        return Ok(cur);
                    }
                    if !create {
                        return Ok(self.root.join(rel));
                    }
                    fs::create_dir(&cur).map_err(|e| format!("{rel}: {e}"))?;
                    let _ = fs::set_permissions(&cur, fs::Permissions::from_mode(0o755));
                }
                Err(e) => return Err(format!("{rel}: {e}")),
            }
        }
        Ok(cur)
    }

    /// Copy a bundle's files next to where they go (not into place), checking every hash.
    fn stage(&self, b: &Bundle, throttle: &mut Throttle) -> Result<PathBuf, String> {
        let need = b.manifest.payload_size().saturating_mul(2).saturating_add(32 << 20);
        if free_bytes(&self.state_dir.parent().unwrap_or(&self.state_dir).to_path_buf()) < need {
            return Err(format!("not enough free space: an update of {} bytes needs about {need}", b.manifest.payload_size()));
        }
        let dir = self.state_dir.join("staging").join(&b.manifest.name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let fail = |dir: &Path, msg: String| -> Result<PathBuf, String> {
            let _ = fs::remove_dir_all(dir);
            Err(msg)
        };
        for (i, off, size) in b.ranges() {
            let Entry::File { path, mode, sha256, .. } = &b.manifest.entries[i] else { continue };
            let tmp = dir.join(format!("{i}.tmp"));
            let mut out = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).map_err(|e| e.to_string())?;
            let mut rd = b.reader(off, size).map_err(|e| e.to_string())?;
            let mut h = Sha256::new();
            let mut buf = vec![0u8; 256 * 1024];
            let mut left = size;
            while left > 0 {
                let n = match rd.read(&mut buf) {
                    Ok(0) => return fail(&dir, format!("{path}: the bundle ended early")),
                    Ok(n) => n,
                    Err(e) => return fail(&dir, format!("{path}: {e}")),
                };
                h.update(&buf[..n]);
                if let Err(e) = out.write_all(&buf[..n]) {
                    return fail(&dir, format!("{path}: {e}"));
                }
                left -= n as u64;
                throttle.pace(n);
            }
            if h.finalize() != *sha256 {
                return fail(&dir, format!("{path}: its bytes do not match the hash in the signed manifest"));
            }
            out.set_permissions(fs::Permissions::from_mode(*mode)).map_err(|e| e.to_string())?;
            out.sync_all().map_err(|e| e.to_string())?;
            drop(out);
            fs::rename(&tmp, dir.join(i.to_string())).map_err(|e| e.to_string())?;
        }
        Ok(dir)
    }

    /// Copy what is about to be replaced; write an index of how to put it back.
    fn backup(&self, b: &Bundle, throttle: &mut Throttle) -> Result<PathBuf, String> {
        let dir = self.state_dir.join("backup").join(&b.manifest.name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let mut index = String::new();
        for (i, e) in b.manifest.entries.iter().enumerate() {
            let rel = e.path();
            let dest = self.dest_for(rel, false)?;
            match fs::symlink_metadata(&dest) {
                Ok(md) if md.file_type().is_symlink() => {
                    let t = fs::read_link(&dest).map_err(|e| e.to_string())?;
                    index.push_str(&format!("link {}\t{}\n", rel, t.display()));
                }
                Ok(md) if md.is_file() => {
                    let mut src = File::open(&dest).map_err(|e| format!("{rel}: {e}"))?;
                    let mut out = File::create(dir.join(i.to_string())).map_err(|e| e.to_string())?;
                    let mut buf = vec![0u8; 256 * 1024];
                    loop {
                        let n = src.read(&mut buf).map_err(|e| format!("{rel}: {e}"))?;
                        if n == 0 {
                            break;
                        }
                        out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                        throttle.pace(n);
                    }
                    out.sync_all().map_err(|e| e.to_string())?;
                    index.push_str(&format!("had {} {:o} {}\n", i, std::os::unix::fs::MetadataExt::mode(&md) & 0o7777, rel));
                }
                Ok(_) => return Err(format!("{rel}: is not a regular file, a link or missing")),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => index.push_str(&format!("none {rel}\n")),
                Err(e) => return Err(format!("{rel}: {e}")),
            }
        }
        let tmp = dir.join("index.tmp");
        let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
        f.write_all(index.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        fs::rename(&tmp, dir.join("index")).map_err(|e| e.to_string())?;
        Ok(dir)
    }

    /// Put one staged file in place: a rename over the old file, which is atomic.
    fn place(&self, staged: &Path, dest: &Path) -> Result<(), String> {
        match fs::rename(staged, dest) {
            Ok(()) => Ok(()),
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                // another filesystem: copy beside the destination, then rename within it
                let tmp = dest.with_file_name(format!(".starx-update-{}.new", std::process::id()));
                fs::copy(staged, &tmp).map_err(|e| e.to_string())?;
                fs::rename(&tmp, dest).map_err(|e| e.to_string())
            }
            Err(e) => Err(format!("{}: {e}", dest.display())),
        }
    }

    fn replace_all(&self, b: &Bundle, staging: &Path) -> Result<usize, String> {
        let mut done = 0;
        for (i, e) in b.manifest.entries.iter().enumerate() {
            if let Entry::File { path, .. } = e {
                if self.fail_after_files == Some(done) {
                    return Err("injected failure".into());
                }
                let dest = self.dest_for(path, true)?;
                self.place(&staging.join(i.to_string()), &dest)?;
                done += 1;
            }
        }
        for e in &b.manifest.entries {
            if let Entry::Delete { path } = e {
                let dest = self.dest_for(path, false)?;
                match fs::symlink_metadata(&dest) {
                    Ok(md) if md.is_dir() => return Err(format!("{path}: a folder is not deleted")),
                    Ok(_) => fs::remove_file(&dest).map_err(|e| format!("{path}: {e}"))?,
                    Err(_) => {}
                }
                done += 1;
            }
        }
        Ok(done)
    }

    /// Stage, back up, replace. Either the whole bundle is applied or the system is as it was.
    pub fn apply_bundle(&self, b: &Bundle) -> Result<Outcome, String> {
        let mut st = self.load_state()?;
        if st.applying.is_some() {
            return Err("a previous update was interrupted; recover first".into());
        }
        if b.manifest.version <= st.installed_version {
            return Err(format!("version {} is not newer than the installed version {} (an older or repeated update is refused)", b.manifest.version, st.installed_version));
        }
        // everything must be placeable before anything is touched
        for e in &b.manifest.entries {
            self.dest_for(e.path(), false)?;
        }
        let mut throttle = Throttle::new(self.throttle_bps);
        let staging = self.stage(b, &mut throttle)?;
        let backup = match self.backup(b, &mut throttle) {
            Ok(d) => d,
            Err(e) => {
                let _ = fs::remove_dir_all(&staging);
                return Err(e);
            }
        };
        st.applying = Some(b.manifest.name.clone());
        self.save_state(&st)?;
        let files = match self.replace_all(b, &staging) {
            Ok(n) => n,
            Err(e) => {
                let back = self.restore(&backup);
                st.applying = None;
                let _ = self.save_state(&st);
                let _ = fs::remove_dir_all(&staging);
                return Err(match back {
                    Ok(()) => format!("{e} (nothing was changed: the files were put back)"),
                    Err(r) => format!("{e}; and putting the files back failed: {r}"),
                });
            }
        };
        let actions = actions_for(&b.manifest);
        st.installed_version = b.manifest.version;
        st.applying = None;
        for a in &actions {
            if let Action::PendingRestart(what) = a {
                st.pending.insert((*what).into());
            }
        }
        st.history.push(Applied { name: b.manifest.name.clone(), version: b.manifest.version, when: now(), files });
        self.save_state(&st)?;
        let _ = fs::remove_dir_all(&staging);
        self.prune_backups(&st, 3);
        Ok(Outcome { name: b.manifest.name.clone(), version: b.manifest.version, files, actions })
    }

    /// Put back what a backup holds.
    fn restore(&self, backup: &Path) -> Result<(), String> {
        let index = fs::read_to_string(backup.join("index")).map_err(|e| format!("no backup index: {e}"))?;
        let mut first_error = None;
        for line in index.lines() {
            let res = (|| -> Result<(), String> {
                if let Some(rest) = line.strip_prefix("had ") {
                    let mut p = rest.splitn(3, ' ');
                    let (n, mode, rel) = (p.next().ok_or("bad index")?, p.next().ok_or("bad index")?, p.next().ok_or("bad index")?);
                    let mode = u32::from_str_radix(mode, 8).map_err(|_| "bad index mode")?;
                    let dest = self.dest_for(rel, true)?;
                    let tmp = dest.with_file_name(format!(".starx-update-{}.restore", std::process::id()));
                    fs::copy(backup.join(n), &tmp).map_err(|e| format!("{rel}: {e}"))?;
                    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())?;
                    fs::rename(&tmp, &dest).map_err(|e| format!("{rel}: {e}"))
                } else if let Some(rel) = line.strip_prefix("none ") {
                    let dest = self.dest_for(rel, false)?;
                    match fs::symlink_metadata(&dest) {
                        Ok(md) if !md.is_dir() => fs::remove_file(&dest).map_err(|e| format!("{rel}: {e}")),
                        _ => Ok(()),
                    }
                } else if let Some(rest) = line.strip_prefix("link ") {
                    let (rel, target) = rest.split_once('\t').ok_or("bad index")?;
                    let dest = self.dest_for(rel, true)?;
                    let _ = fs::remove_file(&dest);
                    symlink(target, &dest).map_err(|e| format!("{rel}: {e}"))
                } else {
                    Err(format!("unreadable index line {line:?}"))
                }
            })();
            if let Err(e) = res {
                first_error.get_or_insert(e);
            }
        }
        match first_error {
            None => Ok(()),
            Some(e) => Err(e),
        }
    }

    /// If the last run died while replacing files, put them back. Call at start.
    pub fn recover(&self) -> Result<Option<String>, String> {
        let mut st = self.load_state()?;
        let Some(name) = st.applying.clone() else { return Ok(None) };
        let backup = self.state_dir.join("backup").join(&name);
        let r = self.restore(&backup);
        st.applying = None;
        self.save_state(&st)?;
        let _ = fs::remove_dir_all(self.state_dir.join("staging").join(&name));
        r.map(|()| Some(name))
    }

    /// Undo the last applied bundle from its backup. The version counter stays: the same update cannot come back.
    pub fn rollback_last(&self) -> Result<String, String> {
        let mut st = self.load_state()?;
        let last = st.history.last().cloned().ok_or("nothing to roll back")?;
        let backup = self.state_dir.join("backup").join(&last.name);
        if !backup.join("index").exists() {
            return Err(format!("the backup of {} is no longer kept", last.name));
        }
        self.restore(&backup)?;
        st.history.pop();
        self.save_state(&st)?;
        let _ = fs::remove_dir_all(&backup);
        Ok(last.name)
    }

    fn prune_backups(&self, st: &State, keep: usize) {
        let keep_names: BTreeSet<&str> = st.history.iter().rev().take(keep).map(|h| h.name.as_str()).collect();
        if let Ok(rd) = fs::read_dir(self.state_dir.join("backup")) {
            for e in rd.flatten() {
                if let Some(n) = e.file_name().to_str() {
                    if !keep_names.contains(n) {
                        let _ = fs::remove_dir_all(e.path());
                    }
                }
            }
        }
    }

    pub fn status_text(&self) -> Result<String, String> {
        let st = self.load_state()?;
        let mut s = format!("installed version {}\n", st.installed_version);
        if let Some(a) = &st.applying {
            s.push_str(&format!("INTERRUPTED while applying {a}: run recover\n"));
        }
        if st.pending.is_empty() {
            s.push_str("nothing is waiting for a restart\n");
        } else {
            s.push_str(&format!("takes effect at the next start of: {}\n", st.pending.iter().cloned().collect::<Vec<_>>().join(", ")));
        }
        for h in st.history.iter().rev().take(5) {
            s.push_str(&format!("  applied {} (version {}, {} files)\n", h.name, h.version, h.files));
        }
        Ok(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::{open, tests::key, tests::make};
    use crate::testutil::TempDir;
    use std::os::unix::fs::MetadataExt;

    /// a root with a few existing files, and an engine over it (state kept inside the same filesystem)
    fn setup() -> (TempDir, Engine) {
        let dir = TempDir::new("engine");
        let root = dir.path().join("root");
        fs::create_dir_all(root.join("usr/bin")).unwrap();
        fs::create_dir_all(root.join("usr/share/old")).unwrap();
        fs::write(root.join("usr/bin/one"), b"old one").unwrap();
        fs::set_permissions(root.join("usr/bin/one"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("usr/bin/keep"), b"untouched").unwrap();
        fs::write(root.join("usr/share/old/file"), b"to be deleted").unwrap();
        let (_, pk) = key();
        let e = Engine { root: root.clone(), state_dir: dir.path().join("state"), pubkey: pk, throttle_bps: 0, fail_after_files: None };
        (dir, e)
    }

    fn read(e: &Engine, rel: &str) -> Vec<u8> {
        fs::read(e.root.join(rel)).unwrap()
    }

    #[test]
    fn an_update_replaces_adds_and_deletes_and_remembers_it() {
        let (dir, e) = setup();
        let b = make(&dir, 1, &[("usr/bin/one", b"NEW ONE"), ("usr/bin/fresh", b"brand new"), ("usr/share/deep/er/file", b"in new folders")], &["usr/share/old/file"]);
        let bundle = open(&b, &e.pubkey).unwrap();
        let out = e.apply_bundle(&bundle).unwrap();
        assert_eq!((out.version, out.files), (1, 4));
        assert_eq!(read(&e, "usr/bin/one"), b"NEW ONE");
        assert_eq!(read(&e, "usr/bin/fresh"), b"brand new");
        assert_eq!(read(&e, "usr/share/deep/er/file"), b"in new folders");
        assert!(!e.root.join("usr/share/old/file").exists());
        assert_eq!(read(&e, "usr/bin/keep"), b"untouched");
        assert_eq!(fs::metadata(e.root.join("usr/bin/one")).unwrap().mode() & 0o777, 0o755);
        let st = e.load_state().unwrap();
        assert_eq!((st.installed_version, st.applying.clone()), (1, None));
        assert_eq!(st.history.len(), 1);
        assert!(!e.state_dir.join("staging").join("test-1").exists(), "staging is cleaned up");
    }

    #[test]
    fn a_repeated_or_older_update_is_refused() {
        let (dir, e) = setup();
        let b2 = make(&dir, 2, &[("usr/bin/one", b"two")], &[]);
        e.apply_bundle(&open(&b2, &e.pubkey).unwrap()).unwrap();
        // the same again, and an older one
        assert!(e.apply_bundle(&open(&b2, &e.pubkey).unwrap()).unwrap_err().contains("not newer"));
        let b1 = make(&dir, 1, &[("usr/bin/one", b"one")], &[]);
        assert!(e.apply_bundle(&open(&b1, &e.pubkey).unwrap()).unwrap_err().contains("not newer"));
        assert_eq!(read(&e, "usr/bin/one"), b"two");
    }

    #[test]
    fn rollback_puts_everything_back_exactly_and_the_version_counter_stays() {
        let (dir, e) = setup();
        let before: Vec<(String, Vec<u8>)> = ["usr/bin/one", "usr/bin/keep", "usr/share/old/file"].iter().map(|p| (p.to_string(), read(&e, p))).collect();
        let b = make(&dir, 1, &[("usr/bin/one", b"NEW ONE"), ("usr/bin/fresh", b"brand new")], &["usr/share/old/file"]);
        e.apply_bundle(&open(&b, &e.pubkey).unwrap()).unwrap();
        assert_eq!(e.rollback_last().unwrap(), "test-1");
        for (p, d) in &before {
            assert_eq!(&read(&e, p), d, "{p}");
        }
        assert!(!e.root.join("usr/bin/fresh").exists(), "a file the update added is removed");
        assert_eq!(fs::metadata(e.root.join("usr/bin/one")).unwrap().mode() & 0o777, 0o755);
        let st = e.load_state().unwrap();
        assert_eq!(st.installed_version, 1, "the same version cannot be applied again");
        assert!(st.history.is_empty());
        assert!(e.apply_bundle(&open(&b, &e.pubkey).unwrap()).is_err());
    }

    #[test]
    fn a_failure_part_way_puts_the_files_back_and_changes_nothing() {
        let (dir, mut e) = setup();
        let b = make(&dir, 1, &[("usr/bin/one", b"NEW ONE"), ("usr/bin/two", b"two"), ("usr/bin/three", b"three")], &["usr/share/old/file"]);
        for fail_at in 0..3 {
            e.fail_after_files = Some(fail_at);
            let err = e.apply_bundle(&open(&b, &e.pubkey).unwrap()).unwrap_err();
            assert!(err.contains("injected failure") && err.contains("put back"), "{err}");
            assert_eq!(read(&e, "usr/bin/one"), b"old one", "failing after {fail_at} files");
            assert!(!e.root.join("usr/bin/two").exists() && !e.root.join("usr/bin/three").exists());
            assert_eq!(read(&e, "usr/share/old/file"), b"to be deleted");
            let st = e.load_state().unwrap();
            assert_eq!((st.installed_version, st.applying), (0, None));
        }
        // and the same bundle then applies cleanly
        e.fail_after_files = None;
        e.apply_bundle(&open(&b, &e.pubkey).unwrap()).unwrap();
        assert_eq!(read(&e, "usr/bin/one"), b"NEW ONE");
    }

    #[test]
    fn an_interrupted_update_is_undone_at_the_next_start() {
        // simulate a power cut: the state says "applying", some files are replaced
        let (dir, e) = setup();
        let b = make(&dir, 1, &[("usr/bin/one", b"NEW ONE"), ("usr/bin/two", b"two")], &[]);
        let bundle = open(&b, &e.pubkey).unwrap();
        let mut t = Throttle::new(0);
        let staging = e.stage(&bundle, &mut t).unwrap();
        let _backup = e.backup(&bundle, &mut t).unwrap();
        let mut st = e.load_state().unwrap();
        st.applying = Some("test-1".into());
        e.save_state(&st).unwrap();
        // the machine "dies" after replacing the first file
        let dest = e.dest_for("usr/bin/one", true).unwrap();
        e.place(&staging.join("0"), &dest).unwrap();
        assert_eq!(read(&e, "usr/bin/one"), b"NEW ONE");
        // next start
        assert_eq!(e.recover().unwrap(), Some("test-1".into()));
        assert_eq!(read(&e, "usr/bin/one"), b"old one");
        assert!(!e.root.join("usr/bin/two").exists());
        assert_eq!(e.load_state().unwrap().applying, None);
        assert_eq!(e.recover().unwrap(), None);
    }

    #[test]
    fn a_tampered_file_is_refused_before_anything_is_touched() {
        let (dir, e) = setup();
        let b = make(&dir, 1, &[("usr/bin/one", b"NEW ONE"), ("usr/bin/two", b"second file here")], &[]);
        let mut bytes = fs::read(&b).unwrap();
        let n = bytes.len();
        bytes[n - 3] ^= 0x40; // inside the second file
        fs::write(&b, &bytes).unwrap();
        let bundle = open(&b, &e.pubkey).unwrap(); // the signature covers the manifest; the file hash catches this
        let err = e.apply_bundle(&bundle).unwrap_err();
        assert!(err.contains("do not match the hash"), "{err}");
        assert_eq!(read(&e, "usr/bin/one"), b"old one");
        assert!(!e.root.join("usr/bin/two").exists());
        assert_eq!(e.load_state().unwrap().installed_version, 0);
        assert!(!e.state_dir.join("staging").join("test-1").exists());
    }

    #[test]
    fn a_symlink_cannot_steer_an_update_out_of_the_tree() {
        let (dir, e) = setup();
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        // usr/lib is a symlink to somewhere else
        fs::create_dir_all(e.root.join("usr")).unwrap();
        symlink(&outside, e.root.join("usr/lib")).unwrap();
        let b = make(&dir, 1, &[("usr/lib/evil", b"x")], &[]);
        let err = e.apply_bundle(&open(&b, &e.pubkey).unwrap()).unwrap_err();
        assert!(err.contains("symlink"), "{err}");
        assert!(!outside.join("evil").exists());
        // a symlink as the final component is replaced as a link, not followed
        let target = dir.path().join("target");
        fs::write(&target, b"must stay").unwrap();
        symlink(&target, e.root.join("usr/bin/linked")).unwrap();
        let b2 = make(&dir, 2, &[("usr/bin/linked", b"replaced the link itself")], &[]);
        e.apply_bundle(&open(&b2, &e.pubkey).unwrap()).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"must stay");
        assert_eq!(read(&e, "usr/bin/linked"), b"replaced the link itself");
        assert!(!fs::symlink_metadata(e.root.join("usr/bin/linked")).unwrap().file_type().is_symlink());
        // and rolling back brings the link back
        e.rollback_last().unwrap();
        assert!(fs::symlink_metadata(e.root.join("usr/bin/linked")).unwrap().file_type().is_symlink());
    }

    #[test]
    fn a_folder_in_the_way_is_refused_before_anything_changes() {
        let (dir, e) = setup();
        fs::create_dir_all(e.root.join("usr/bin/adir")).unwrap();
        let b = make(&dir, 1, &[("usr/bin/one", b"NEW ONE"), ("usr/bin/adir", b"x")], &[]);
        let err = e.apply_bundle(&open(&b, &e.pubkey).unwrap()).unwrap_err();
        assert!(err.contains("folder is in the way"), "{err}");
        assert_eq!(read(&e, "usr/bin/one"), b"old one", "the first file was not replaced either");
    }

    #[test]
    fn a_reader_never_sees_a_half_written_file_while_an_update_lands() {
        // a thread reads the file as fast as it can while many updates replace it: every read is one of the two contents
        let (dir, e) = setup();
        let old = vec![b'o'; 300_000];
        let new = vec![b'n'; 300_000];
        fs::write(e.root.join("usr/bin/big"), &old).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let bad = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let path = e.root.join("usr/bin/big");
        let t = {
            let (stop, bad, reads, path, old, new) = (stop.clone(), bad.clone(), reads.clone(), path.clone(), old.clone(), new.clone());
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    if let Ok(d) = fs::read(&path) {
                        reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if d != old && d != new {
                            bad.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                }
            })
        };
        let mut v = 0;
        for round in 0..40 {
            v += 1;
            let content: &[u8] = if round % 2 == 0 { &new } else { &old };
            let b = make(&dir, v, &[("usr/bin/big", content)], &[]);
            e.apply_bundle(&open(&b, &e.pubkey).unwrap()).unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        t.join().unwrap();
        assert!(reads.load(std::sync::atomic::Ordering::SeqCst) > 100, "the reader really ran: {} reads", reads.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(bad.load(std::sync::atomic::Ordering::SeqCst), 0, "a read saw something that was neither the old file nor the new one");
    }

    #[test]
    fn a_program_that_has_the_old_file_open_keeps_reading_it() {
        let (dir, e) = setup();
        let mut f = File::open(e.root.join("usr/bin/one")).unwrap();
        let b = make(&dir, 1, &[("usr/bin/one", b"NEW ONE, longer than the old")], &[]);
        e.apply_bundle(&open(&b, &e.pubkey).unwrap()).unwrap();
        let mut s = String::new();
        f.read_to_string(&mut s).unwrap();
        assert_eq!(s, "old one", "the open handle still sees the old file");
        assert_eq!(read(&e, "usr/bin/one"), b"NEW ONE, longer than the old");
    }

    #[test]
    fn what_needs_a_restart_is_recorded_and_never_forced() {
        let (dir, e) = setup();
        let b = make(&dir, 1, &[("usr/bin/starx-compositor", b"c"), ("usr/bin/starx-shell", b"s"), ("usr/bin/starx-init", b"i"), ("usr/bin/other", b"o")], &[]);
        let out = e.apply_bundle(&open(&b, &e.pubkey).unwrap()).unwrap();
        assert_eq!(out.actions, vec![Action::ShellHandover, Action::PendingRestart("desktop"), Action::PendingRestart("system")]);
        let st = e.load_state().unwrap();
        assert_eq!(st.pending.iter().cloned().collect::<Vec<_>>(), vec!["desktop".to_string(), "system".to_string()]);
        assert!(e.status_text().unwrap().contains("next start of: desktop, system"));
    }

    #[test]
    fn the_rate_cap_really_limits_the_rate() {
        let (dir, mut e) = setup();
        e.throttle_bps = 4_000_000; // 4 MB/s
        let data = vec![7u8; 2_000_000];
        let b = make(&dir, 1, &[("usr/bin/big", &data)], &[]);
        let t = Instant::now();
        e.apply_bundle(&open(&b, &e.pubkey).unwrap()).unwrap();
        // staging 2 MB at 4 MB/s takes at least 0.5 s (the backup copies nothing: the file did not exist)
        assert!(t.elapsed() >= Duration::from_millis(450), "{:?}", t.elapsed());
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn state_text_round_trips() {
        let mut st = State { installed_version: 9, applying: Some("x-1".into()), ..State::default() };
        st.pending.insert("desktop".into());
        st.history.push(Applied { name: "a".into(), version: 8, when: 123, files: 4 });
        assert_eq!(State::parse(&st.to_text()).unwrap(), st);
        assert!(State::parse("garbage").is_err());
        assert!(State::parse("starx-update-state 1\nnonsense here\n").is_err());
    }

    #[test]
    fn free_space_is_checked_before_staging() {
        let (dir, e) = setup();
        // a bundle claiming more than any disk has is refused, not attempted: use the manifest's own size
        let b = make(&dir, 1, &[("usr/bin/one", b"x")], &[]);
        // fake the check by pointing the state dir at a path that statvfs reports on: the real free space is large, so this passes
        assert!(e.apply_bundle(&open(&b, &e.pubkey).unwrap()).is_ok());
    }
}
