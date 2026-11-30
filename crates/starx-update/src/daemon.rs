//! The service: watches a folder for bundles and applies them, quietly.
//!
//! It runs at the lowest priority the system has, looks at the folder every
//! couple of seconds (a directory listing: nothing), and does the slow work at a
//! capped rate. It never restarts anything: after an update it does only what
//! can be done without interrupting a person: hand the taskbar over to its new
//! version, or note that something takes effect at its next start.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::bundle;
use crate::engine::{go_idle, Action, Engine};
use crate::sha2::unhex;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

pub struct Config {
    pub engine: Engine,
    pub incoming: PathBuf,
    pub pubfile: PathBuf,
    pub interval: Duration,
    pub log: Option<PathBuf>,
    /// where the running shell says it can hand the bar over: `<dir>/starx-shell.handover`, holding its pid
    pub runtime_dir: PathBuf,
    /// this program's own arguments, to start again after it has updated itself
    pub argv: Vec<String>,
    /// the largest bundle that is accepted at all
    pub max_bundle: u64,
}

pub fn log(cfg: &Config, msg: &str) {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let line = format!("{t} {msg}\n");
    print!("[starx-update] {msg}\n");
    if let Some(p) = &cfg.log {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

/// Read the public key from a file holding 64 hex characters.
pub fn read_pubkey(p: &Path) -> Result<[u8; 32], String> {
    let t = fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
    unhex(t.trim()).and_then(|v| v.try_into().ok()).ok_or_else(|| format!("{}: not 64 hex characters", p.display()))
}

/// Ask the running shell to hand the bar over to the new binary without a gap. Only if it
/// says it can: an older shell would be ended by the signal, so it is not sent one.
fn shell_handover(cfg: &Config) -> Result<(), String> {
    let f = cfg.runtime_dir.join("starx-shell.handover");
    let text = fs::read_to_string(&f).map_err(|_| "the running shell does not offer a hand-over".to_string())?;
    let pid: i32 = text.trim().parse().map_err(|_| "the hand-over file is not a process id".to_string())?;
    let exe = fs::read_link(format!("/proc/{pid}/exe")).map_err(|_| format!("process {pid} is gone"))?;
    let name = exe.file_name().and_then(|n| n.to_str()).unwrap_or("").trim_end_matches(" (deleted)").to_string();
    if name != "starx-shell" {
        return Err(format!("process {pid} is {name}, not the shell"));
    }
    if unsafe { libc::kill(pid, libc::SIGUSR1) } != 0 {
        return Err(format!("could not signal process {pid}: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

fn run_actions(cfg: &Config, actions: &[Action]) {
    for a in actions {
        match a {
            Action::ShellHandover => match shell_handover(cfg) {
                Ok(()) => log(cfg, "asked the taskbar to hand over to its new version"),
                Err(e) => {
                    log(cfg, &format!("taskbar: {e}; the new one starts with the next desktop start"));
                    if let Ok(mut st) = cfg.engine.load_state() {
                        st.pending.insert("shell".into());
                        let _ = cfg.engine.save_state(&st);
                    }
                }
            },
            Action::PendingRestart(what) => log(cfg, &format!("{what}: the new version takes effect at its next start (nothing is restarted)")),
            Action::ReexecSelf => {
                log(cfg, "the updater was updated: starting its new version");
                use std::os::unix::process::CommandExt;
                let exe = cfg.argv.first().cloned().unwrap_or_else(|| "/usr/bin/starx-update".into());
                let err = std::process::Command::new(&exe).args(&cfg.argv[1..]).exec();
                log(cfg, &format!("could not start {exe}: {err}"));
            }
        }
    }
}

/// How many finished bundles (and reasons) are kept in `done/` and `rejected/`.
const KEEP_FILED: usize = 5;

/// File a bundle's private copy under `done/` or `rejected/`, with the reason it
/// was refused beside it, and drop the oldest so the folders do not grow.
fn file_away(cfg: &Config, copy: &Path, sub: &str, reason: Option<&str>) {
    let dir = cfg.engine.state_dir.join(sub);
    let _ = fs::create_dir_all(&dir);
    let name = copy.file_name().map(|n| n.to_owned()).unwrap_or_default();
    let dest = dir.join(&name);
    if fs::rename(copy, &dest).is_err() {
        let _ = fs::remove_file(copy);
    }
    if let Some(r) = reason {
        let _ = fs::write(dir.join(format!("{}.reason", name.to_string_lossy())), r);
    }
    prune(&dir, KEEP_FILED);
}

/// Keep the newest `keep` bundles in a folder (and the reasons that go with them).
fn prune(dir: &Path, keep: usize) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut bundles: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .filter(|e| e.path().extension().map_or(false, |x| x == "starxup"))
        .map(|e| (e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH), e.path()))
        .collect();
    bundles.sort();
    while bundles.len() > keep {
        let (_, old) = bundles.remove(0);
        let _ = fs::remove_file(format!("{}.reason", old.display()));
        let _ = fs::remove_file(old);
    }
}

/// Copy a file out of the incoming folder into one only this service can write,
/// and take the original away.
///
/// The incoming folder belongs to the desktop user, because that is who can put
/// a file there; a bundle is signed, so anyone may leave one -- but a file that
/// someone else can still write to is not the file that was checked. Everything
/// after this point reads the copy. The original is opened without following a
/// link and without waiting on a pipe, and it must be an ordinary file of a
/// sane size: a link to a device, or a pipe that never ends, would otherwise
/// hold a root service for as long as it cared to.
fn take_copy(cfg: &Config, original: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let result = (|| -> Result<PathBuf, String> {
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(original)
            .map_err(|e| format!("cannot be opened ({e})"))?;
        let md = f.metadata().map_err(|e| e.to_string())?;
        if !md.file_type().is_file() {
            return Err("is not an ordinary file".into());
        }
        if md.len() > cfg.max_bundle {
            return Err(format!("is {} bytes, more than the {} allowed", md.len(), cfg.max_bundle));
        }
        let work = cfg.engine.state_dir.join("work");
        fs::create_dir_all(&work).map_err(|e| format!("{}: {e}", work.display()))?;
        let _ = fs::set_permissions(&work, std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let name = original.file_name().ok_or("no name")?;
        let dest = work.join(name);
        let mut out = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;
        // One byte more than allowed: a file that grew while it was read is noticed.
        let copied = std::io::copy(&mut std::io::Read::take(&f, cfg.max_bundle + 1), &mut out).map_err(|e| e.to_string())?;
        if copied > cfg.max_bundle {
            let _ = fs::remove_file(&dest);
            return Err("grew past the size allowed while it was being read".into());
        }
        out.sync_all().map_err(|e| e.to_string())?;
        Ok(dest)
    })();
    // Gone from the incoming folder whatever happened: a refused file left there
    // would be looked at again every few seconds for ever.
    let _ = fs::remove_file(original);
    result
}

/// One pass over the incoming folder. Returns how many bundles were looked at.
pub fn scan_once(cfg: &Config) -> usize {
    let Ok(rd) = fs::read_dir(&cfg.incoming) else { return 0 };
    let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().map_or(false, |x| x == "starxup")).collect();
    files.sort();
    for f in &files {
        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("?").to_string();
        let copy = match take_copy(cfg, f) {
            Ok(c) => c,
            Err(e) => {
                log(cfg, &format!("{name}: refused: {e}"));
                let dir = cfg.engine.state_dir.join("rejected");
                let _ = fs::create_dir_all(&dir);
                let _ = fs::write(dir.join(format!("{name}.reason")), &e);
                continue;
            }
        };
        let result = read_pubkey(&cfg.pubfile).and_then(|pk| {
            let b = bundle::open(&copy, &pk)?;
            log(cfg, &format!("{name}: signed by this system's key, version {}, {} entries; applying quietly", b.manifest.version, b.manifest.entries.len()));
            cfg.engine.apply_bundle(&b)
        });
        match result {
            Ok(out) => {
                // The file's name first: that is what the person who sent it (or the publisher script
                // waiting for the answer) knows it by; the bundle's own name is inside it.
                log(cfg, &format!("{name}: applied version {} ({} files), bundle {}", out.version, out.files, out.name));
                file_away(cfg, &copy, "done", None);
                run_actions(cfg, &out.actions);
            }
            Err(e) => {
                log(cfg, &format!("{name}: refused: {e}"));
                file_away(cfg, &copy, "rejected", Some(&e));
            }
        }
        if STOP.load(Ordering::SeqCst) {
            break;
        }
    }
    files.len()
}

pub fn run(cfg: Config) -> ! {
    go_idle();
    for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let h: extern "C" fn(libc::c_int) = on_signal;
        unsafe { libc::signal(s, h as libc::sighandler_t) };
    }
    let _ = fs::create_dir_all(&cfg.incoming);
    match cfg.engine.recover() {
        Ok(Some(n)) => log(&cfg, &format!("an update ({n}) was interrupted last time; its files were put back")),
        Ok(None) => {}
        Err(e) => log(&cfg, &format!("recovery: {e}")),
    }
    log(&cfg, &format!("watching {} (priority: idle)", cfg.incoming.display()));
    while !STOP.load(Ordering::SeqCst) {
        scan_once(&cfg);
        // sleep in small steps so a stop is noticed
        let mut left = cfg.interval;
        while left > Duration::ZERO && !STOP.load(Ordering::SeqCst) {
            let step = left.min(Duration::from_millis(200));
            std::thread::sleep(step);
            left -= step;
        }
    }
    log(&cfg, "stopping");
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::tests::{key, make};
    use crate::testutil::TempDir;

    fn config(dir: &TempDir) -> Config {
        let root = dir.path().join("root");
        fs::create_dir_all(root.join("usr/bin")).unwrap();
        fs::write(root.join("usr/bin/one"), b"old").unwrap();
        let (_, pk) = key();
        fs::write(dir.path().join("update.pub"), crate::sha2::hex(&pk)).unwrap();
        Config {
            engine: Engine { root, state_dir: dir.path().join("state"), pubkey: pk, throttle_bps: 0, fail_after_files: None },
            incoming: dir.path().join("incoming"),
            pubfile: dir.path().join("update.pub"),
            interval: Duration::from_millis(50),
            log: Some(dir.path().join("log")),
            runtime_dir: dir.path().join("run"),
            argv: vec![],
            max_bundle: 1 << 20,
        }
    }

    #[test]
    fn a_link_a_pipe_or_an_oversize_file_is_refused_and_taken_away() {
        let dir = TempDir::new("daemon-odd");
        let mut cfg = config(&dir);
        cfg.max_bundle = 4096;
        fs::create_dir_all(&cfg.incoming).unwrap();
        // a link to something private
        let secret = dir.path().join("secret");
        fs::write(&secret, b"top secret").unwrap();
        std::os::unix::fs::symlink(&secret, cfg.incoming.join("link.starxup")).unwrap();
        // a pipe nobody writes to
        let fifo = cfg.incoming.join("pipe.starxup");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        // too big
        fs::write(cfg.incoming.join("big.starxup"), vec![7u8; 5000]).unwrap();
        assert_eq!(scan_once(&cfg), 3);
        for n in ["link", "pipe", "big"] {
            assert!(fs::symlink_metadata(cfg.incoming.join(format!("{n}.starxup"))).is_err(), "{n} was left in the folder");
            assert!(cfg.engine.state_dir.join(format!("rejected/{n}.starxup.reason")).exists(), "{n} has no reason filed");
        }
        assert_eq!(fs::read(&secret).unwrap(), b"top secret", "what the link pointed at is untouched");
        let why = |n: &str| fs::read_to_string(cfg.engine.state_dir.join(format!("rejected/{n}.starxup.reason"))).unwrap();
        assert!(why("link").contains("cannot be opened"), "{}", why("link"));
        assert!(why("pipe").contains("not an ordinary file"), "{}", why("pipe"));
        assert!(why("big").contains("more than"), "{}", why("big"));
        assert!(!cfg.engine.state_dir.join("work").read_dir().map(|mut d| d.next().is_some()).unwrap_or(false), "no private copy is left over");
    }

    #[test]
    fn what_is_checked_is_a_private_copy_that_the_sender_can_no_longer_change() {
        // the original goes at once; a sender still holding the file open
        // writes to a file nobody reads
        let dir = TempDir::new("daemon-copy");
        let cfg = config(&dir);
        fs::create_dir_all(&cfg.incoming).unwrap();
        let b = make(&dir, 1, &[("usr/bin/one", b"new")], &[]);
        let theirs = cfg.incoming.join("b1.starxup");
        fs::copy(&b, &theirs).unwrap();
        let copy = take_copy(&cfg, &theirs).unwrap();
        assert!(!theirs.exists());
        let before = fs::read(&copy).unwrap();
        // writing to a recreated original (or a held handle) cannot reach the copy
        fs::write(&theirs, b"something else").unwrap();
        assert_eq!(fs::read(&copy).unwrap(), before);
        assert_ne!(copy, theirs);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&copy).unwrap().permissions().mode() & 0o077, 0, "only the service can read it");
    }

    #[test]
    fn only_the_newest_few_are_kept() {
        let dir = TempDir::new("daemon-prune");
        let cfg = config(&dir);
        fs::create_dir_all(&cfg.incoming).unwrap();
        for v in 1..=8u64 {
            let b = make(&dir, v, &[("usr/bin/one", format!("v{v}").as_bytes())], &[]);
            fs::copy(&b, cfg.incoming.join(format!("u{v}.starxup"))).unwrap();
            scan_once(&cfg);
            std::thread::sleep(Duration::from_millis(15));
        }
        let kept = fs::read_dir(cfg.engine.state_dir.join("done")).unwrap().count();
        assert_eq!(kept, KEEP_FILED);
        assert!(cfg.engine.state_dir.join("done/u8.starxup").exists());
        assert!(!cfg.engine.state_dir.join("done/u1.starxup").exists());
    }

    #[test]
    fn a_bundle_dropped_in_the_folder_is_applied_and_filed_away() {
        let dir = TempDir::new("daemon");
        let cfg = config(&dir);
        fs::create_dir_all(&cfg.incoming).unwrap();
        let b = make(&dir, 1, &[("usr/bin/one", b"new")], &[]);
        fs::copy(&b, cfg.incoming.join("b1.starxup")).unwrap();
        assert_eq!(scan_once(&cfg), 1);
        assert_eq!(fs::read(cfg.engine.root.join("usr/bin/one")).unwrap(), b"new");
        assert!(cfg.engine.state_dir.join("done/b1.starxup").exists());
        assert!(!cfg.incoming.join("b1.starxup").exists());
        assert_eq!(scan_once(&cfg), 0, "nothing left to do");
        assert!(fs::read_to_string(dir.path().join("log")).unwrap().contains("applied version 1"));
    }

    #[test]
    fn a_bad_bundle_is_filed_as_rejected_with_the_reason_and_changes_nothing() {
        let dir = TempDir::new("daemon-bad");
        let cfg = config(&dir);
        fs::create_dir_all(&cfg.incoming).unwrap();
        // signed with another key
        let seed = [9u8; 32];
        let src = dir.path().join("s");
        fs::write(&src, b"evil").unwrap();
        let out = cfg.incoming.join("evil.starxup");
        bundle::pack(&seed, "evil-1", 1, "", "", &[bundle::PackFile { path: "usr/bin/one".into(), mode: 0o755, source: src }], &[], &out).unwrap();
        // and one that is just junk
        fs::write(cfg.incoming.join("junk.starxup"), b"not a bundle").unwrap();
        // a part-written upload is not looked at
        fs::write(cfg.incoming.join("half.part"), b"STARXUP1").unwrap();
        assert_eq!(scan_once(&cfg), 2);
        assert_eq!(fs::read(cfg.engine.root.join("usr/bin/one")).unwrap(), b"old");
        let why = fs::read_to_string(cfg.engine.state_dir.join("rejected/evil.starxup.reason")).unwrap();
        assert!(why.contains("signature"), "{why}");
        assert!(cfg.engine.state_dir.join("rejected/junk.starxup").exists());
        assert!(cfg.incoming.join("half.part").exists());
    }

    #[test]
    fn bundles_are_applied_in_name_order_and_an_older_one_is_refused() {
        let dir = TempDir::new("daemon-order");
        let cfg = config(&dir);
        fs::create_dir_all(&cfg.incoming).unwrap();
        for (n, v, data) in [("a2", 2u64, &b"two"[..]), ("a1", 1, &b"one"[..]), ("a3", 3, &b"three"[..])] {
            let b = make(&dir, v, &[("usr/bin/one", data)], &[]);
            fs::copy(&b, cfg.incoming.join(format!("{n}.starxup"))).unwrap();
        }
        scan_once(&cfg);
        // a1 then a2 then a3: each newer than the last
        assert_eq!(fs::read(cfg.engine.root.join("usr/bin/one")).unwrap(), b"three");
        assert_eq!(cfg.engine.load_state().unwrap().installed_version, 3);
        // an older one afterwards
        let b = make(&dir, 1, &[("usr/bin/one", b"downgrade")], &[]);
        fs::copy(&b, cfg.incoming.join("late.starxup")).unwrap();
        scan_once(&cfg);
        assert_eq!(fs::read(cfg.engine.root.join("usr/bin/one")).unwrap(), b"three");
        assert!(cfg.engine.state_dir.join("rejected/late.starxup.reason").exists());
    }

    #[test]
    fn the_hand_over_is_only_asked_of_a_shell_that_offers_it() {
        let dir = TempDir::new("daemon-handover");
        let cfg = config(&dir);
        assert!(shell_handover(&cfg).unwrap_err().contains("does not offer"));
        fs::create_dir_all(&cfg.runtime_dir).unwrap();
        fs::write(cfg.runtime_dir.join("starx-shell.handover"), "not a pid").unwrap();
        assert!(shell_handover(&cfg).is_err());
        // a live process that is not the shell is not signalled
        fs::write(cfg.runtime_dir.join("starx-shell.handover"), std::process::id().to_string()).unwrap();
        assert!(shell_handover(&cfg).unwrap_err().contains("not the shell"));
    }

    #[test]
    fn a_missing_or_malformed_key_file_refuses_every_bundle() {
        let dir = TempDir::new("daemon-key");
        let mut cfg = config(&dir);
        fs::create_dir_all(&cfg.incoming).unwrap();
        let b = make(&dir, 1, &[("usr/bin/one", b"new")], &[]);
        fs::copy(&b, cfg.incoming.join("b1.starxup")).unwrap();
        cfg.pubfile = dir.path().join("nonexistent.pub");
        scan_once(&cfg);
        assert_eq!(fs::read(cfg.engine.root.join("usr/bin/one")).unwrap(), b"old");
        assert!(cfg.engine.state_dir.join("rejected/b1.starxup").exists());
        fs::write(dir.path().join("short.pub"), "abcd").unwrap();
        assert!(read_pubkey(&dir.path().join("short.pub")).is_err());
    }
}
