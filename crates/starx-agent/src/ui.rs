//! Desktop ops (`ui.*`, `clipboard.*`) through the Starx compositor's control
//! socket: a unix datagram socket at `$XDG_RUNTIME_DIR/starx-N-ctl` that takes
//! one text verb per datagram and answers whoever sent it (see
//! `crates/starx-compositor/src/main.rs`, `fn control`, and
//! `scripts/starxctl.py`). The verbs used here: `list`, `workspace [n]`,
//! `focus <id>`, `close <id>`.
//!
//! Programs (`ui.launch`) and the clipboard tools run as the user the
//! desktop runs as -- the owner of the control socket -- with the same
//! Wayland environment the compositor gives its own children.

use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::json::Json;
use crate::users::{self, Identity};
use crate::Ctx;

/// Workspaces on a compositor too old to have the `desktops` verb.
pub const DEFAULT_DESKTOPS: usize = 4;

static CTL_LOCK: Mutex<()> = Mutex::new(());
static SEQ: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Debug)]
pub struct Session {
    pub ctl: PathBuf,
    pub runtime_dir: String,
    pub wayland: String,
    pub uid: u32,
    pub gid: u32,
}

fn runtime_dirs() -> Vec<String> {
    let mut v = Vec::new();
    if let Ok(d) = std::env::var("STARX_RUNTIME_DIR") {
        v.push(d);
    }
    v.push("/run/starx".into());
    if let Ok(rd) = std::fs::read_dir("/run/user") {
        for e in rd.flatten() {
            v.push(e.path().to_string_lossy().into_owned());
        }
    }
    if let Ok(d) = std::env::var("XDG_RUNTIME_DIR") {
        v.push(d);
    }
    v.push("/tmp".into());
    v
}

/// The running desktop, found by its control socket (newest wins: a
/// compositor that was killed leaves its socket file behind).
pub fn session() -> Option<Session> {
    let mut best: Option<(i64, PathBuf, u32, u32)> = None;
    for dir in runtime_dirs() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !(name.starts_with("starx-") && name.ends_with("-ctl")) {
                continue;
            }
            let Ok(m) = e.metadata() else { continue };
            if !m.file_type().is_socket() {
                continue;
            }
            let mt = m.mtime();
            if best.as_ref().map(|b| mt > b.0).unwrap_or(true) {
                best = Some((mt, e.path(), m.uid(), m.gid()));
            }
        }
    }
    let (_, ctl, uid, gid) = best?;
    let runtime_dir = ctl.parent()?.to_string_lossy().into_owned();
    let wayland = ctl.file_name()?.to_string_lossy().trim_end_matches("-ctl").to_string();
    Some(Session { ctl, runtime_dir, wayland, uid, gid })
}

fn no_desktop() -> String {
    "the Starx desktop is not running (no compositor control socket found)".into()
}

/// Send one verb, return the compositor's answer. `retry`: safe to resend
/// (questions); actions are sent once so they never happen twice.
pub fn ctl(verb: &str, retry: bool) -> Result<String, String> {
    let s = session().ok_or_else(no_desktop)?;
    let _g = CTL_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let me = format!(
        "{}/starx-agent-{}-{}",
        s.runtime_dir,
        crate::sys::pid(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let _ = std::fs::remove_file(&me);
    let sock = UnixDatagram::bind(&me).map_err(|e| format!("control socket: bind {me}: {e}"))?;
    struct Unlink(String);
    impl Drop for Unlink {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _unlink = Unlink(me.clone());
    // The compositor answers by sending to this file; it runs as the desktop
    // user, so that user has to be allowed to write to it (and nobody else).
    if crate::sys::is_root() {
        let _ = std::os::unix::fs::chown(&me, Some(s.uid), Some(s.gid));
    }
    let _ = std::fs::set_permissions(&me, std::fs::Permissions::from_mode(0o600));
    let tries = if retry { 3 } else { 1 };
    let wait = if retry { Duration::from_millis(1200) } else { Duration::from_secs(4) };
    let _ = sock.set_read_timeout(Some(wait));
    let mut buf = vec![0u8; 65536];
    for _ in 0..tries {
        sock.send_to(verb.as_bytes(), &s.ctl)
            .map_err(|e| format!("could not reach the desktop's control socket {}: {e}", s.ctl.display()))?;
        match sock.recv(&mut buf) {
            Ok(n) => {
                let reply = String::from_utf8_lossy(&buf[..n]).trim().to_string();
                if let Some(e) = reply.strip_prefix("err ") {
                    return Err(match e {
                        "locked" => "the screen is locked".to_string(),
                        other => format!("desktop: {other}"),
                    });
                }
                return Ok(reply);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => continue,
            Err(e) => return Err(format!("control socket: {e}")),
        }
    }
    Err(format!("the desktop did not answer \"{verb}\""))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Win {
    pub id: String,
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
    pub state: String,
    pub app_id: String,
    pub title: String,
}

/// `window <id> <x> <y> <w> <h> <state> <app_id> <title...>` per line.
pub fn parse_list(text: &str) -> Vec<Win> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("window ") else { continue };
        let mut parts = rest.splitn(7, ' ');
        let id = parts.next().unwrap_or("").to_string();
        let mut num = || parts.next().and_then(|v| v.parse::<i64>().ok());
        let (Some(x), Some(y), Some(w), Some(h)) = (num(), num(), num(), num()) else { continue };
        let state = parts.next().unwrap_or("").to_string();
        let rest = parts.next().unwrap_or("");
        let (app, title) = rest.split_once(' ').unwrap_or((rest, ""));
        out.push(Win {
            id,
            x,
            y,
            w,
            h,
            state,
            app_id: if app == "-" { String::new() } else { app.to_string() },
            title: title.to_string(),
        });
    }
    out
}

/// `workspace <n> <mask> [<name>]` -> n.
pub fn parse_workspace(text: &str) -> Option<u32> {
    let mut it = text.split_whitespace();
    if it.next()? != "workspace" {
        return None;
    }
    it.next()?.parse().ok()
}

/// `desktops Groky Lumen Nova` -> the names, in order (numbers when the
/// session named none).
pub fn parse_desktops(text: &str) -> Option<Vec<String>> {
    let rest = text.trim().strip_prefix("desktops")?;
    let names: Vec<String> = rest.split_whitespace().map(|s| s.to_string()).collect();
    (!names.is_empty()).then_some(names)
}

/// The desktops (Starx workspaces) by name. Starx Lite names one per bot;
/// an older compositor without the `desktops` verb has four, numbered.
pub fn desktops() -> Result<Vec<String>, String> {
    match ctl("desktops", true) {
        Ok(r) => Ok(parse_desktops(&r).unwrap_or_else(|| (1..=DEFAULT_DESKTOPS).map(|i| i.to_string()).collect())),
        Err(e) if e.contains("unknown verb") => Ok((1..=DEFAULT_DESKTOPS).map(|i| i.to_string()).collect()),
        Err(e) => Err(e),
    }
}

/// A desktop argument (1-based number or a desktop's name) -> its number.
pub fn desktop_arg(v: &Json, names: &[String]) -> Result<usize, String> {
    let list = || format!("1..{} or one of: {}", names.len(), names.join(", "));
    match v {
        Json::Num(n) if n.fract() == 0.0 && *n >= 1.0 && (*n as usize) <= names.len() => Ok(*n as usize),
        Json::Str(s) => {
            let s = s.trim();
            if let Ok(n) = s.parse::<usize>() {
                if (1..=names.len()).contains(&n) {
                    return Ok(n);
                }
            }
            names
                .iter()
                .position(|d| d.eq_ignore_ascii_case(s))
                .map(|i| i + 1)
                .ok_or_else(|| format!("there is no desktop \"{s}\"; use {}", list()))
        }
        _ => Err(format!("there is no desktop {}; use {}", v.to_string(), list())),
    }
}

pub fn windows() -> Result<(Vec<Win>, u32), String> {
    let list = ctl("list", true)?;
    let cur = parse_workspace(&ctl("workspace", true)?).unwrap_or(0);
    Ok((parse_list(&list), cur))
}

fn win_json(w: &Win, current: u32, names: &[String]) -> Json {
    let desktop = w
        .state
        .strip_prefix("workspace-")
        .and_then(|n| n.parse::<u32>().ok())
        .unwrap_or(current);
    let name = names.get((desktop as usize).wrapping_sub(1)).cloned();
    Json::obj()
        .with("id", w.id.clone())
        .with("app_id", w.app_id.clone())
        .with("title", w.title.clone())
        .with("desktop", desktop)
        .with("desktop_name", name)
        .with("focused", w.state == "focused")
        .with("minimized", w.state == "minimized")
        .with("x", w.x)
        .with("y", w.y)
        .with("w", w.w)
        .with("h", w.h)
}

pub fn handle(ctx: &Ctx, op: &str, a: &Json) -> Result<Json, String> {
    match op {
        "ui.desktop" => {
            let names = desktops()?;
            let v = a.get("n").or_else(|| a.get("name")).ok_or("ui.desktop needs \"n\" (1-based number or a desktop's name)")?;
            let n = desktop_arg(v, &names)?;
            ctl(&format!("workspace {n}"), false)?;
            Ok(Json::obj().with("n", n).with("name", names[n - 1].clone()))
        }
        "ui.desktops" => {
            let names = desktops()?;
            let cur = parse_workspace(&ctl("workspace", true)?).unwrap_or(0);
            Ok(Json::obj()
                .with("desktops", Json::Arr(names.iter().enumerate().map(|(i, d)| Json::obj().with("n", i + 1).with("name", d.clone())).collect()))
                .with("current", cur))
        }
        "ui.windows" => {
            let (wins, cur) = windows()?;
            let names = desktops().unwrap_or_default();
            Ok(Json::obj()
                .with("windows", Json::Arr(wins.iter().map(|w| win_json(w, cur, &names)).collect()))
                .with("desktop", cur))
        }
        "ui.focus" | "ui.close" => {
            let id = id_arg(a)?;
            let verb = if op == "ui.focus" { "focus" } else { "close" };
            ctl(&format!("{verb} {id}"), false)?;
            Ok(Json::obj())
        }
        "ui.launch" => launch(ctx, a),
        "clipboard.get" => clipboard_get(),
        "clipboard.set" => clipboard_set(a),
        _ => Err(format!("unknown op \"{op}\"")),
    }
}

/// The window to act on. The contract names this argument `id`, which is
/// also the request id; a request cannot carry both, so it is taken as
/// `window` (or `window_id`), and only falls back to a *string* `id` (request
/// ids are numbers in practice, window ids are strings).
fn id_arg(a: &Json) -> Result<String, String> {
    let pick = ["window", "window_id", "win"].iter().find_map(|k| a.get(k)).or_else(|| match a.get("id") {
        Some(v @ Json::Str(_)) => Some(v),
        _ => None,
    });
    let id = match pick {
        Some(Json::Str(s)) => s.clone(),
        Some(Json::Num(n)) => format!("{}", *n as i64),
        _ => return Err("needs \"window\" (a window id from ui.windows)".into()),
    };
    if id.is_empty() || id.contains(char::is_whitespace) {
        return Err("bad window id".into());
    }
    Ok(id)
}

// ---------------------------------------------------------------- programs

/// The identity programs on the desktop run as: the desktop's own user.
pub fn session_identity(s: &Session, ctx: &Ctx) -> Identity {
    if crate::sys::is_root() && s.uid != 0 {
        if let Some(u) = users::lookup_uid(s.uid) {
            return Identity::Drop(u);
        }
    }
    ctx.ident.clone()
}

/// The environment the compositor gives its own children (starx_client_env).
pub fn client_env(s: &Session, ident: &Identity, ctx: &Ctx) -> Vec<(String, String)> {
    let home = ident.home().to_string();
    let mut env = vec![
        ("HOME".to_string(), home),
        ("USER".into(), ident.name().to_string()),
        ("LOGNAME".into(), ident.name().to_string()),
        ("PATH".into(), "/usr/local/bin:/usr/bin:/bin:/opt/firefox".into()),
        ("LANG".into(), "C.UTF-8".into()),
        ("XDG_RUNTIME_DIR".into(), s.runtime_dir.clone()),
        ("WAYLAND_DISPLAY".into(), s.wayland.clone()),
        ("XDG_SESSION_TYPE".into(), "wayland".into()),
        ("GTK_THEME".into(), "Adwaita:dark".into()),
        ("GDK_BACKEND".into(), "wayland".into()),
        ("QT_QPA_PLATFORM".into(), "wayland".into()),
        ("SDL_VIDEODRIVER".into(), "wayland".into()),
        ("CLUTTER_BACKEND".into(), "wayland".into()),
        ("MOZ_ENABLE_WAYLAND".into(), "1".into()),
    ];
    let bus = format!("{}/bus", s.runtime_dir);
    if std::path::Path::new(&bus).exists() {
        env.push(("DBUS_SESSION_BUS_ADDRESS".into(), format!("unix:path={bus}")));
    }
    if ctx.cfg.proxy_port != 0 {
        let p = format!("http://127.0.0.1:{}", ctx.cfg.proxy_port);
        env.push(("http_proxy".into(), p.clone()));
        env.push(("https_proxy".into(), p));
        env.push(("no_proxy".into(), "localhost,127.0.0.1,::1".into()));
    }
    env
}

pub fn which(name: &str) -> Option<String> {
    if name.contains('/') {
        return std::path::Path::new(name).is_file().then(|| name.to_string());
    }
    for dir in ["/usr/local/bin", "/usr/bin", "/bin", "/usr/local/sbin", "/usr/sbin", "/sbin", "/opt/firefox"] {
        let p = format!("{dir}/{name}");
        if std::path::Path::new(&p).is_file() {
            return Some(p);
        }
    }
    None
}

/// Start a program on the desktop, detached; a thread reaps it when it ends.
pub fn spawn_on_desktop(
    ctx: &Ctx,
    s: &Session,
    argv: &[String],
    extra_env: &[(String, String)],
    log: Option<std::fs::File>,
) -> Result<u32, String> {
    let ident = session_identity(s, ctx);
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..]);
    c.env_clear();
    c.envs(client_env(s, &ident, ctx));
    c.envs(extra_env.iter().cloned());
    c.stdin(Stdio::null());
    match log {
        Some(f) => {
            let f2 = f.try_clone().map_err(|e| e.to_string())?;
            c.stdout(Stdio::from(f));
            c.stderr(Stdio::from(f2));
        }
        None => {
            c.stdout(Stdio::null());
            c.stderr(Stdio::null());
        }
    }
    let home = ident.home().to_string();
    let cwd = if std::path::Path::new(&home).is_dir() { home } else { "/".into() };
    crate::ops::as_identity(&mut c, &ident, &cwd)?;
    let mut child = c.spawn().map_err(|e| format!("could not start {}: {e}", argv[0]))?;
    let pid = child.id();
    let name = argv[0].clone();
    let _ = std::thread::Builder::new()
        .name("reap".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            let st = child.wait();
            crate::log(&format!("{name} (pid {pid}) ended: {st:?}"));
        });
    Ok(pid)
}

fn launch(ctx: &Ctx, a: &Json) -> Result<Json, String> {
    let app = a.str_arg("app").ok_or("ui.launch needs \"app\" (firefox, terminal or files)")?.trim().to_string();
    let s = session().ok_or_else(no_desktop)?;
    if let Some(v) = a.get("desktop").filter(|v| !v.is_null()) {
        let names = desktops()?;
        let n = desktop_arg(v, &names)?;
        ctl(&format!("workspace {n}"), false)?;
    }
    let before: Vec<String> = windows().map(|(w, _)| w.into_iter().map(|w| w.id).collect()).unwrap_or_default();
    let (pid, app_ids, already): (u32, Vec<&str>, bool) = match app.to_ascii_lowercase().as_str() {
        "firefox" | "browser" | "web" => {
            // On a helper thread: launching takes on the desktop user's file
            // identity for that thread, which must not stick to this one.
            let url = a.str_arg("url");
            let (pid, already) = std::thread::scope(|sc| {
                sc.spawn(|| crate::browser::launch_firefox(ctx, &s, url))
                    .join()
                    .unwrap_or_else(|_| Err("launch thread panicked".into()))
            })?;
            (pid, vec!["firefox"], already)
        }
        "terminal" | "foot" => {
            let mut argv = None;
            for (bin, args) in [("foot", vec!["-T", "Terminal"]), ("alacritty", vec![]), ("kitty", vec![]), ("xterm", vec![])] {
                if let Some(p) = which(bin) {
                    let mut v = vec![p];
                    v.extend(args.iter().map(|s| s.to_string()));
                    argv = Some(v);
                    break;
                }
            }
            let argv = argv.ok_or("no terminal program is installed (foot)")?;
            (spawn_on_desktop(ctx, &s, &argv, &[], None)?, vec!["foot", "Alacritty", "kitty", "xterm"], false)
        }
        "files" | "file manager" | "pcmanfm" => {
            let ident = session_identity(&s, ctx);
            let local = format!("{}/.local/prefix/usr/bin/pcmanfm", ident.home());
            let bin = which("pcmanfm")
                .or_else(|| std::path::Path::new(&local).is_file().then_some(local))
                .or_else(|| which("nautilus"))
                .or_else(|| which("thunar"))
                .ok_or("no file manager is installed (pcmanfm)")?;
            let mut argv = vec![bin];
            if let Some(p) = a.str_arg("path") {
                argv.push(ident.path(p));
            }
            (spawn_on_desktop(ctx, &s, &argv, &[], None)?, vec!["pcmanfm", "org.gnome.Nautilus", "thunar"], false)
        }
        other => {
            // Any other installed program by name, without a shell.
            if other.is_empty() || !other.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b)) {
                return Err(format!("unknown app \"{app}\"; use firefox, terminal or files"));
            }
            let bin = which(other).ok_or_else(|| format!("no program called \"{app}\" is installed"))?;
            let mut argv = vec![bin];
            if let Some(Json::Arr(args)) = a.get("args") {
                argv.extend(args.iter().filter_map(|v| v.as_str().map(|s| s.to_string())));
            }
            (spawn_on_desktop(ctx, &s, &argv, &[], None)?, vec![], false)
        }
    };
    // Wait (briefly) for its window, so the caller gets an id to act on.
    let mut window = Json::Null;
    // Firefox can take a while to map on one CPU; for programs we cannot
    // recognise by app id, any new window will do and the wait is short.
    let wait = if already { 2 } else if app_ids.is_empty() { 3 } else { 12 };
    let deadline = Instant::now() + Duration::from_secs(wait);
    while Instant::now() < deadline {
        if let Ok((wins, cur)) = windows() {
            let new = wins.iter().find(|w| {
                (already || !before.contains(&w.id)) && (app_ids.is_empty() || app_ids.iter().any(|a| w.app_id.eq_ignore_ascii_case(a)))
            });
            if let Some(w) = new {
                if already {
                    let _ = ctl(&format!("focus {}", w.id), false);
                }
                window = win_json(w, cur, &desktops().unwrap_or_default());
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    Ok(Json::obj().with("pid", pid).with("window", window).with("already_running", already))
}

// ---------------------------------------------------------------- clipboard

fn clip_tool(name: &str) -> Result<String, String> {
    which(name).ok_or_else(|| format!("the clipboard needs {name} (package wl-clipboard), which is not installed"))
}

fn clipboard_cmd(s: &Session, bin: &str, args: &[&str]) -> Result<Command, String> {
    // The ctx-free variant of spawn_on_desktop's setup.
    let mut c = Command::new(bin);
    c.args(args);
    c.env_clear();
    c.env("PATH", "/usr/local/bin:/usr/bin:/bin");
    c.env("XDG_RUNTIME_DIR", &s.runtime_dir);
    c.env("WAYLAND_DISPLAY", &s.wayland);
    let ident = if crate::sys::is_root() && s.uid != 0 {
        users::lookup_uid(s.uid).map(Identity::Drop)
    } else {
        None
    };
    match ident {
        Some(id) => {
            c.env("HOME", id.home());
            crate::ops::as_identity(&mut c, &id, "/")?;
        }
        None => unsafe {
            use std::os::unix::process::CommandExt;
            c.pre_exec(crate::sys::child_setsid);
        },
    }
    Ok(c)
}

/// The compositor's own clipboard verbs, if it has them (`clipboard` ->
/// "clipboard\n<text>", `clipboard set <text>` -> "ok"). None: it does not,
/// use wl-clipboard.
fn compositor_clipboard(verb: &str) -> Option<Result<String, String>> {
    match ctl(verb, verb == "clipboard") {
        Ok(r) => Some(Ok(r)),
        Err(e) if e.contains("unknown verb") => None,
        Err(e) if e.contains("not running") => Some(Err(e)),
        Err(e) if e.contains("locked") => Some(Err(e)),
        Err(_) => None,
    }
}

fn clipboard_get() -> Result<Json, String> {
    if let Some(r) = compositor_clipboard("clipboard") {
        let r = r?;
        if let Some(rest) = r.strip_prefix("clipboard") {
            let text = rest.strip_prefix('\n').unwrap_or(rest.trim_start());
            return Ok(Json::obj().with("text", text).with("truncated", false));
        }
    }
    let s = session().ok_or_else(no_desktop)?;
    let bin = clip_tool("wl-paste")?;
    let mut c = clipboard_cmd(&s, &bin, &["--no-newline"])?;
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = c.spawn().map_err(|e| format!("wl-paste: {e}"))?;
    let r = crate::ops::run_child(child, Vec::new(), 5.0, 1024 * 1024)?;
    if r.timed_out {
        return Err("wl-paste did not answer in 5 s".into());
    }
    if r.code != 0 {
        let err = r.stderr();
        // "Nothing is copied" is an empty clipboard, not a failure.
        if err.to_ascii_lowercase().contains("nothing is copied") || err.contains("No selection") {
            return Ok(Json::obj().with("text", ""));
        }
        return Err(format!("wl-paste failed: {}", err.trim()));
    }
    let (text, cut) = crate::ops::cut_middle(&r.stdout(), 60000);
    Ok(Json::obj().with("text", text).with("truncated", cut))
}

fn clipboard_set(a: &Json) -> Result<Json, String> {
    let text = a.str_arg("text").ok_or("clipboard.set needs \"text\"")?;
    // The control socket takes datagrams of up to 4 KiB.
    if text.len() < 3500 {
        if let Some(r) = compositor_clipboard(&format!("clipboard set {text}")) {
            r?;
            return Ok(Json::obj().with("text", text));
        }
    }
    let s = session().ok_or_else(no_desktop)?;
    let bin = clip_tool("wl-copy")?;
    let mut c = clipboard_cmd(&s, &bin, &[])?;
    // wl-copy forks a server that holds the selection; it must not keep a
    // pipe of ours open.
    c.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    let child = c.spawn().map_err(|e| format!("wl-copy: {e}"))?;
    let r = crate::ops::run_child(child, text.as_bytes().to_vec(), 5.0, 4096)?;
    if r.timed_out || r.code != 0 {
        return Err(format!("wl-copy failed (exit {})", r.code));
    }
    Ok(Json::obj().with("text", text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_compositor_window_list() {
        let text = "window 7f3a 10 20 800 600 focused firefox Starx — Firefox Private Browsing\n\
                    window ab 0 0 640 480 workspace-3 foot Terminal\n\
                    window cd 0 0 300 200 minimized - \n\
                    garbage line\n";
        let w = parse_list(text);
        assert_eq!(w.len(), 3);
        assert_eq!(w[0].id, "7f3a");
        assert_eq!((w[0].x, w[0].y, w[0].w, w[0].h), (10, 20, 800, 600));
        assert_eq!(w[0].app_id, "firefox");
        assert_eq!(w[0].title, "Starx — Firefox Private Browsing");
        assert_eq!(w[1].state, "workspace-3");
        assert_eq!(w[2].app_id, "");
        assert_eq!(w[2].title, "");
        assert!(parse_list("ok none").is_empty());
        let names: Vec<String> = ["Ace", "Nova", "Pebble", "Lumen"].iter().map(|s| s.to_string()).collect();
        let j = win_json(&w[1], 1, &names);
        assert_eq!(j.get("desktop"), Some(&Json::Num(3.0)));
        assert_eq!(j.str_arg("desktop_name"), Some("Pebble"));
        let j = win_json(&w[0], 2, &[]);
        assert_eq!(j.get("desktop"), Some(&Json::Num(2.0)));
        assert_eq!(j.get("desktop_name"), Some(&Json::Null));
        assert_eq!(j.get("focused"), Some(&Json::Bool(true)));
    }

    #[test]
    fn parses_workspace_answers() {
        assert_eq!(parse_workspace("workspace 2 1011"), Some(2));
        assert_eq!(parse_workspace("workspace 2 1011 Nova"), Some(2));
        assert_eq!(parse_workspace("ok workspace 3"), None);
        assert_eq!(parse_workspace("nonsense"), None);
        assert_eq!(parse_desktops("desktops Ace Nova").unwrap(), vec!["Ace".to_string(), "Nova".to_string()]);
        assert!(parse_desktops("err unknown verb: desktops").is_none());
    }

    #[test]
    fn desktop_args_take_numbers_or_names() {
        let names: Vec<String> = ["Ace", "Nova", "Pebble"].iter().map(|s| s.to_string()).collect();
        assert_eq!(desktop_arg(&Json::Num(2.0), &names), Ok(2));
        assert_eq!(desktop_arg(&Json::from("nova"), &names), Ok(2));
        assert_eq!(desktop_arg(&Json::from("3"), &names), Ok(3));
        assert!(desktop_arg(&Json::Num(4.0), &names).is_err());
        assert!(desktop_arg(&Json::Num(0.0), &names).is_err());
        assert!(desktop_arg(&Json::from("Groky"), &names).unwrap_err().contains("Ace, Nova, Pebble"));
    }
}
