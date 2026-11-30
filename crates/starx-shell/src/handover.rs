//! The worker's half of a seamless change of shell version. The other half is
//! `keeper.rs`; read the top of that file first.
//!
//! The shell that draws the bar is started by a keeper, which holds the strip of
//! screen the bar reserves and can start a second shell beside the first. This
//! module is what the shell does about that:
//!
//!   * tell the keeper when the bar has been drawn (`ready`), when it is in the
//!     middle of something a person is using (`busy` / `idle`), and how much
//!     room the bar wants (`zone`);
//!   * answer `retire` -- "a newer shell is up, may you go?" -- with `retired`
//!     and then really go, or with `refused` if a menu, a lock screen or a
//!     notification is on screen;
//!   * answer `take` -- "you are the shell now" -- by announcing itself to the
//!     compositor and claiming the notification service;
//!   * go away if the keeper does.
//!
//! The link is one local stream socket, one short line per message, and a
//! thread of its own so none of it waits for a frame.
//!
//! It also keeps the two things a person would notice losing in the change in
//! files the next shell reads: the notification history and the assistant's
//! conversation. Everything else the shell shows is read from disk when it is
//! needed, or is momentary.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::io::FromRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// The environment variable that carries the keeper's end of the link.
pub const FD_VAR: &str = "STARX_KEEPER_FD";
/// Set when this shell was started to replace another: it must not announce
/// itself to the compositor, or take the notification service, until told.
pub const TAKEOVER_VAR: &str = "STARX_KEEPER_TAKEOVER";
/// "1" when the keeper holds the strip the bar reserves, so the bar must not
/// claim it as well.
pub const ZONE_VAR: &str = "STARX_KEEPER_ZONE";

type TakeFn = Box<dyn Fn() + Send + Sync>;

struct Link {
    out: Mutex<UnixStream>,
    ready: AtomicBool,
    busy: AtomicBool,
    take: OnceLock<TakeFn>,
    takeover: bool,
    zone_held: bool,
}

static LINK: OnceLock<Link> = OnceLock::new();

/// Whether this shell runs under a keeper.
pub fn under_keeper() -> bool {
    LINK.get().is_some()
}

/// Whether this shell was started to replace another and has not yet been
/// handed the desktop.
pub fn is_takeover() -> bool {
    LINK.get().is_some_and(|l| l.takeover)
}

/// Whether the keeper holds the reserved strip, so that this shell's bar must
/// ask for none.
pub fn zone_by_keeper() -> bool {
    LINK.get().is_some_and(|l| l.zone_held)
}

/// Join the keeper, if there is one. Called before anything else is set up so
/// the keeper's wait for `ready` starts counting a shell that exists.
pub fn start() -> bool {
    let Some(fd) = std::env::var(FD_VAR).ok().and_then(|v| v.parse::<i32>().ok()) else {
        return false;
    };
    // The apps this shell starts must not inherit the link: the keeper learns
    // that its shell has gone by the other end closing, and a launched program
    // holding a copy would keep it open for as long as the program ran.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags < 0 {
            return false;
        }
        libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
    }
    let sock = unsafe { UnixStream::from_raw_fd(fd) };
    let reader = match sock.try_clone() {
        Ok(r) => r,
        Err(_) => return false,
    };
    let _ = sock.set_write_timeout(Some(Duration::from_millis(500)));
    let takeover = std::env::var(TAKEOVER_VAR).map(|v| v == "1").unwrap_or(false);
    let zone_held = std::env::var(ZONE_VAR).map(|v| v == "1").unwrap_or(false);
    let link = Link {
        out: Mutex::new(sock),
        ready: AtomicBool::new(false),
        busy: AtomicBool::new(false),
        take: OnceLock::new(),
        takeover,
        zone_held,
    };
    if LINK.set(link).is_err() {
        return false;
    }
    // Not for the programs this shell starts to inherit.
    for v in [FD_VAR, TAKEOVER_VAR, ZONE_VAR] {
        std::env::remove_var(v);
    }
    let _ = std::thread::Builder::new().name("starx-keeper-link".into()).spawn(move || listen(reader));
    true
}

fn send(line: &str) {
    if let Some(l) = LINK.get() {
        if let Ok(mut out) = l.out.lock() {
            let _ = out.write_all(format!("{line}\n").as_bytes());
        }
    }
}

/// What to do when told `take`: announce to the compositor, claim the service.
pub fn on_take(f: impl Fn() + Send + Sync + 'static) {
    if let Some(l) = LINK.get() {
        let _ = l.take.set(Box::new(f));
    }
}

/// The bar has been drawn. Said once.
pub fn ready() {
    if let Some(l) = LINK.get() {
        if !l.ready.swap(true, Ordering::SeqCst) {
            send("ready");
        }
    }
}

/// Whether something a person is using is up. Said when it changes.
pub fn busy(now: bool) {
    if let Some(l) = LINK.get() {
        if l.busy.swap(now, Ordering::SeqCst) != now {
            send(if now { "busy" } else { "idle" });
        }
    }
}

/// How much room the bar reserves and how far from the edge it floats, so the
/// keeper can hold exactly that strip.
pub fn zone(exclusive: i32, margin: i32) {
    send(&format!("zone {exclusive} {margin}"));
}

fn listen(sock: UnixStream) {
    let mut lines = BufReader::new(sock).lines();
    while let Some(Ok(line)) = lines.next() {
        match line.trim() {
            "retire" => {
                let l = LINK.get().expect("link");
                // The flag is read here, on this thread, from what the main
                // thread last said. A person who opens a menu in the few
                // milliseconds between that and this has the menu shut with
                // the shell -- which is why the keeper only asks when the
                // other shell is already on screen, and the new one opens it
                // again from the next click.
                if l.busy.load(Ordering::SeqCst) {
                    send("refused");
                } else {
                    send("retired");
                    // Let the answer leave before the process does.
                    std::thread::sleep(Duration::from_millis(20));
                    std::process::exit(0);
                }
            }
            "take" => {
                if let Some(f) = LINK.get().and_then(|l| l.take.get()) {
                    f();
                }
                send("taken");
            }
            _ => {}
        }
    }
    // The keeper has gone (the desktop is restarting, or ending). A shell with
    // nobody to answer to would be a second bar on the next desktop.
    std::process::exit(0);
}

// ------------------------------------------------------------ the two files

fn runtime_file(name: &str) -> Option<PathBuf> {
    let dir = std::env::var("XDG_RUNTIME_DIR").ok().filter(|d| !d.is_empty())?;
    Some(PathBuf::from(dir).join(name))
}

pub fn history_path() -> Option<PathBuf> {
    runtime_file("starx-shell.history")
}

pub fn chat_path() -> Option<PathBuf> {
    runtime_file("starx-shell.chat")
}

/// One field of a line: backslash, tab, newline and carriage return escaped, so
/// a line is always one record and a record is always one line.
pub fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '\t' => o.push_str("\\t"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            c => o.push(c),
        }
    }
    o
}

pub fn unesc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            o.push(c);
            continue;
        }
        match it.next() {
            Some('t') => o.push('\t'),
            Some('n') => o.push('\n'),
            Some('r') => o.push('\r'),
            Some('\\') => o.push('\\'),
            Some(other) => {
                o.push('\\');
                o.push(other);
            }
            None => o.push('\\'),
        }
    }
    o
}

/// A notification as it is written to the history file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    pub id: u32,
    pub at: u64,
    pub app: String,
    pub summary: String,
    pub body: String,
}

const HISTORY_HEAD: &str = "starx-shell-history 1";

pub fn history_text(items: &[Saved]) -> String {
    let mut t = String::from(HISTORY_HEAD);
    t.push('\n');
    for i in items {
        t.push_str(&format!("{}\t{}\t{}\t{}\t{}\n", i.id, i.at, esc(&i.app), esc(&i.summary), esc(&i.body)));
    }
    t
}

/// Anything that is not a well-formed record is skipped rather than failing the
/// lot: a half-written file is a short history, not a shell that will not start.
pub fn parse_history(text: &str) -> Vec<Saved> {
    let mut lines = text.lines();
    if lines.next() != Some(HISTORY_HEAD) {
        return Vec::new();
    }
    lines
        .filter_map(|l| {
            let mut f = l.splitn(5, '\t');
            Some(Saved {
                id: f.next()?.parse().ok()?,
                at: f.next()?.parse().ok()?,
                app: unesc(f.next()?),
                summary: unesc(f.next()?),
                body: unesc(f.next()?),
            })
        })
        .collect()
}

const CHAT_HEAD: &str = "starx-shell-chat 1";

/// The conversation as lines: `me` or `ai`, a tab, the text.
pub fn chat_text(turns: &[(bool, String)]) -> String {
    let mut t = String::from(CHAT_HEAD);
    t.push('\n');
    for (mine, text) in turns {
        t.push_str(&format!("{}\t{}\n", if *mine { "me" } else { "ai" }, esc(text)));
    }
    t
}

pub fn parse_chat(text: &str) -> Vec<(bool, String)> {
    let mut lines = text.lines();
    if lines.next() != Some(CHAT_HEAD) {
        return Vec::new();
    }
    lines
        .filter_map(|l| {
            let (who, rest) = l.split_once('\t')?;
            match who {
                "me" => Some((true, unesc(rest))),
                "ai" => Some((false, unesc(rest))),
                _ => None,
            }
        })
        .collect()
}

/// Write a file in one step: a half-written file is never what the next shell
/// reads.
pub fn write_atomic(path: &std::path::Path, text: &str) {
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_field_survives_every_awkward_character() {
        for s in ["", "plain", "a\tb", "line1\nline2\r\n", "back\\slash", "\\t is not a tab", "ends with \\", "ünï ✓ 🙂", "\\\\n"] {
            assert_eq!(unesc(&esc(s)), s, "{s:?}");
            assert!(!esc(s).contains('\n') && !esc(s).contains('\t') && !esc(s).contains('\r'), "{s:?}");
        }
    }

    #[test]
    fn the_history_round_trips() {
        let items = vec![
            Saved { id: 1, at: 1_790_000_000, app: "Firefox".into(), summary: "Download finished".into(), body: "report.pdf\nin Downloads".into() },
            Saved { id: u32::MAX - 3, at: 1_790_000_005, app: "Starx".into(), summary: "tab\tin summary".into(), body: String::new() },
        ];
        assert_eq!(parse_history(&history_text(&items)), items);
    }

    #[test]
    fn a_damaged_history_gives_what_can_be_read_and_never_fails() {
        let good = history_text(&[Saved { id: 7, at: 9, app: "a".into(), summary: "b".into(), body: "c".into() }]);
        let mut cut = good.clone();
        cut.push_str("8\tnot-a-number\tx\ty\tz\n");
        cut.push_str("9\t10\tonly three fields\n");
        cut.push_str("garbage\n");
        assert_eq!(parse_history(&cut).len(), 1);
        assert!(parse_history("").is_empty());
        assert!(parse_history("some other file\n1\t2\ta\tb\tc\n").is_empty(), "the header is checked");
    }

    #[test]
    fn the_conversation_round_trips_in_order() {
        let turns = vec![(true, "what time is it?".to_string()), (false, "Half past nine.\nAnything else?".to_string()), (true, "no".to_string())];
        assert_eq!(parse_chat(&chat_text(&turns)), turns);
        assert!(parse_chat("starx-shell-chat 1\nxx\tbad speaker\nme\tok\n") == vec![(true, "ok".to_string())]);
    }

    #[test]
    fn a_shell_without_a_keeper_says_nothing() {
        // none of these may panic or block when there is no link
        assert!(!under_keeper());
        ready();
        busy(true);
        zone(78, 14);
    }
}
