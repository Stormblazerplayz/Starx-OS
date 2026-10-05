//! The guest ops of contract section 3 that are not about the desktop or the
//! browser: exec, files, sysinfo, power, and the hello event.
//!
//! Every op runs on its own worker thread and returns either the reply's
//! fields (a JSON object) or an error string; `link.rs` adds `id` and `ok`.

use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::json::{str_json_len, Json};
use crate::sys::{self, PollFd, POLLERR, POLLHUP, POLLIN, POLLOUT};
use crate::users::Identity;
use crate::Ctx;

pub const STREAM_CAP: usize = 256 * 1024;
pub const READ_CAP: usize = 4 * 1024 * 1024;

pub fn handle(ctx: &Ctx, op: &str, a: &Json) -> Result<Json, String> {
    match op {
        "exec" => exec(ctx, a),
        "read_file" => read_file(ctx, a),
        "write_file" => write_file(ctx, a),
        "list_dir" => list_dir(ctx, a),
        "sysinfo" => sysinfo(ctx),
        "power.shutdown" => power(false),
        "power.reboot" => power(true),
        "ping" => Ok(Json::obj().with("pong", true)),
        "ops" => Ok(Json::obj().with("ops", Json::Arr(OPS.iter().map(|s| Json::from(*s)).collect()))),
        o if o.starts_with("ui.") || o.starts_with("clipboard.") => crate::ui::handle(ctx, o, a),
        o if o.starts_with("browser.") => crate::browser::handle(ctx, o, a),
        _ => Err(format!("unknown op \"{op}\"; send {{\"op\":\"ops\"}} for the list")),
    }
}

pub const OPS: &[&str] = &[
    "hello", "ping", "ops", "exec", "read_file", "write_file", "list_dir", "sysinfo",
    "ui.desktop", "ui.desktops", "ui.windows", "ui.focus", "ui.close", "ui.launch",
    "clipboard.get", "clipboard.set",
    "browser.open", "browser.read", "browser.click", "browser.type", "browser.back", "browser.forward",
    "browser.reload", "browser.scroll", "browser.tabs", "browser.tab", "browser.close_tab", "browser.dialog", "browser.screenshot",
    "power.shutdown", "power.reboot",
];

// ---------------------------------------------------------------- hello

pub fn os_name() -> String {
    let text = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    for key in ["PRETTY_NAME=", "NAME="] {
        for line in text.lines() {
            if let Some(v) = line.strip_prefix(key) {
                let v = v.trim().trim_matches('"').trim_matches('\'');
                if !v.is_empty() {
                    return v.to_string();
                }
            }
        }
    }
    "Linux".into()
}

/// Bot names from the kernel command line, `starx.desktops=Groky,Bot2`.
pub fn desktops_from_cmdline(cmdline: &str) -> Vec<String> {
    for word in cmdline.split_whitespace() {
        if let Some(v) = word.strip_prefix("starx.desktops=") {
            return v
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
    }
    Vec::new()
}

/// The screen size: what the display driver reports, else the contract default.
pub fn screen_size() -> (u32, u32) {
    if let Ok(dir) = std::fs::read_dir("/sys/class/drm") {
        for e in dir.flatten() {
            let p = e.path().join("modes");
            if let Ok(m) = std::fs::read_to_string(&p) {
                if let Some((w, h)) = m.lines().next().and_then(|l| l.split_once('x')) {
                    if let (Ok(w), Ok(h)) = (w.trim().parse(), h.trim().parse()) {
                        return (w, h);
                    }
                }
            }
        }
    }
    if let Ok(s) = std::fs::read_to_string("/sys/class/graphics/fb0/virtual_size") {
        if let Some((w, h)) = s.trim().split_once(',') {
            if let (Ok(w), Ok(h)) = (w.parse(), h.parse()) {
                return (w, h);
            }
        }
    }
    (1280, 800)
}

pub fn hello(ctx: &Ctx) -> Json {
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let (w, h) = screen_size();
    let desktops: Vec<Json> = desktops_from_cmdline(&cmdline).into_iter().map(Json::from).collect();
    Json::obj()
        .with("event", "hello")
        .with("agent", "starx-agent")
        .with("version", env!("CARGO_PKG_VERSION"))
        .with("build", option_env!("STARX_AGENT_BUILD").unwrap_or("dev"))
        .with("os", os_name())
        .with("screen", Json::obj().with("w", w).with("h", h))
        .with("desktops", Json::Arr(desktops))
        .with("user", ctx.ident.name())
        .with("proxy", if ctx.cfg.proxy_port != 0 { Json::from(format!("127.0.0.1:{}", ctx.cfg.proxy_port)) } else { Json::Null })
        .with("features", Json::Arr(vec![Json::from("msgpart")]))
        .with("offline", ctx.cfg.offline)
}

// ---------------------------------------------------------------- output fitting

/// Shorten `s` so it takes at most `max_json` bytes as a JSON string, keeping
/// its beginning and its end (the end of a command's output is usually the
/// part that says what went wrong) with a note of what was cut between them.
pub fn cut_middle(s: &str, max_json: usize) -> (String, bool) {
    if str_json_len(s) <= max_json {
        return (s.to_string(), false);
    }
    let cost = |c: char| str_json_len(c.encode_utf8(&mut [0u8; 4])) - 2;
    let note_room = 64;
    let room = max_json.saturating_sub(2 + note_room);
    let half = room / 2;
    let mut head_end = 0;
    let mut used = 0;
    for (i, c) in s.char_indices() {
        let k = cost(c);
        if used + k > half {
            break;
        }
        used += k;
        head_end = i + c.len_utf8();
    }
    let mut tail_start = s.len();
    let mut used_t = 0;
    for (i, c) in s.char_indices().rev() {
        if i < head_end {
            break;
        }
        let k = cost(c);
        if used_t + k > room - used {
            break;
        }
        used_t += k;
        tail_start = i;
    }
    let cut = tail_start.saturating_sub(head_end);
    (format!("{}\n...[{cut} bytes cut]...\n{}", &s[..head_end], &s[tail_start..]), true)
}

/// Keeps the first and last part of a stream that may be any length.
struct Capture {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: u64,
    cap: usize,
}

impl Capture {
    fn new(cap: usize) -> Capture {
        Capture { head: Vec::new(), tail: VecDeque::new(), total: 0, cap }
    }

    fn push(&mut self, data: &[u8]) {
        self.total += data.len() as u64;
        for &b in data {
            if self.head.len() < self.cap / 2 {
                self.head.push(b);
            } else {
                if self.tail.len() >= self.cap - self.cap / 2 {
                    self.tail.pop_front();
                }
                self.tail.push_back(b);
            }
        }
    }

    fn text(&self) -> (String, bool) {
        let kept = self.head.len() + self.tail.len();
        let mut bytes = self.head.clone();
        let cut = self.total as usize > kept;
        if cut {
            bytes.extend_from_slice(format!("\n...[{} bytes cut]...\n", self.total as usize - kept).as_bytes());
        }
        bytes.extend(self.tail.iter());
        (String::from_utf8_lossy(&bytes).into_owned(), cut)
    }
}

// ---------------------------------------------------------------- exec

fn base_env(ctx: &Ctx, home: &str, user: &str, shell: &str) -> Vec<(String, String)> {
    let mut env = vec![
        ("HOME".to_string(), home.to_string()),
        ("USER".into(), user.to_string()),
        ("LOGNAME".into(), user.to_string()),
        ("SHELL".into(), if shell.is_empty() { "/bin/sh".into() } else { shell.to_string() }),
        ("PATH".into(), "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()),
        ("LANG".into(), "C.UTF-8".into()),
        ("TERM".into(), "dumb".into()),
        ("PAGER".into(), "cat".into()),
        ("GIT_PAGER".into(), "cat".into()),
        ("DEBIAN_FRONTEND".into(), "noninteractive".into()),
    ];
    if ctx.cfg.proxy_port != 0 {
        let p = format!("http://127.0.0.1:{}", ctx.cfg.proxy_port);
        for k in ["http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY"] {
            env.push((k.into(), p.clone()));
        }
        env.push(("no_proxy".into(), "localhost,127.0.0.1,::1".into()));
        env.push(("NO_PROXY".into(), "localhost,127.0.0.1,::1".into()));
    }
    // Same user as the desktop session: GUI programs started from exec land
    // on the Starx desktop.
    if let Some(s) = crate::ui::session() {
        if Some(s.uid) == ctx.ident.uid() || ctx.ident.uid().is_none() {
            env.push(("XDG_RUNTIME_DIR".into(), s.runtime_dir.clone()));
            env.push(("WAYLAND_DISPLAY".into(), s.wayland.clone()));
            env.push(("XDG_SESSION_TYPE".into(), "wayland".into()));
            env.push(("GDK_BACKEND".into(), "wayland".into()));
            env.push(("QT_QPA_PLATFORM".into(), "wayland".into()));
            env.push(("MOZ_ENABLE_WAYLAND".into(), "1".into()));
            env.push(("GTK_THEME".into(), "Adwaita:dark".into()));
            let bus = format!("{}/bus", s.runtime_dir);
            if std::path::Path::new(&bus).exists() {
                env.push(("DBUS_SESSION_BUS_ADDRESS".into(), format!("unix:path={bus}")));
            }
        }
    }
    env
}

/// Set the child up to run as the request identity, in a session of its own.
pub fn as_identity(cmd: &mut Command, ident: &Identity, cwd: &str) -> Result<(), String> {
    match ident {
        Identity::Drop(u) => {
            let groups = u.groups.clone();
            let (uid, gid) = (u.uid, u.gid);
            let dir = crate::users::cstring(cwd).ok_or("bad cwd")?;
            unsafe {
                cmd.pre_exec(move || sys::child_become(uid, gid, &groups, Some(&dir)));
            }
        }
        Identity::Same { .. } => {
            cmd.current_dir(cwd);
            unsafe {
                cmd.pre_exec(sys::child_setsid);
            }
        }
        Identity::Missing(why) => return Err(format!("refused: {why}")),
    }
    Ok(())
}

fn exec(ctx: &Ctx, a: &Json) -> Result<Json, String> {
    let cmd = a.str_arg("cmd").ok_or("exec needs \"cmd\" (a shell command line)")?;
    let timeout = a.num_arg("timeout_s").unwrap_or(30.0).clamp(0.1, 600.0);
    let stdin = a.str_arg("stdin").map(|s| s.as_bytes().to_vec());
    let cwd = a.str_arg("cwd").map(|c| ctx.ident.path(c)).unwrap_or_else(|| ctx.ident.home().to_string());
    if !std::path::Path::new(&cwd).is_dir() {
        return Err(format!("cwd {cwd} is not a directory"));
    }
    let (home, user, shell) = match &ctx.ident {
        Identity::Drop(u) => (u.home.clone(), u.name.clone(), u.shell.clone()),
        Identity::Same { name, home } => (home.clone(), name.clone(), String::new()),
        Identity::Missing(why) => return Err(format!("refused: {why}")),
    };

    let mut c = Command::new("/bin/sh");
    c.arg("-c").arg(cmd);
    c.env_clear();
    c.envs(base_env(ctx, &home, &user, &shell));
    c.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
    c.stdout(Stdio::piped());
    c.stderr(Stdio::piped());
    as_identity(&mut c, &ctx.ident, &cwd)?;

    let started = Instant::now();
    let child = c.spawn().map_err(|e| format!("could not start /bin/sh: {e}"))?;
    let r = run_child(child, stdin.unwrap_or_default(), timeout, STREAM_CAP)?;
    let code = r.code;
    let timed_out = r.timed_out;
    let (so, cut1) = r.out.text();
    let (se, cut2) = r.err.text();
    // Fit both streams into what one reply can carry.
    let room = ctx.budget().saturating_sub(400);
    let (so_len, se_len) = (str_json_len(&so), str_json_len(&se));
    let (so_max, se_max) = if so_len + se_len <= room {
        (so_len, se_len)
    } else if so_len < room / 2 {
        (so_len, room - so_len)
    } else if se_len < room / 2 {
        (room - se_len, se_len)
    } else {
        (room / 2, room / 2)
    };
    let (so, cut3) = cut_middle(&so, so_max);
    let (se, cut4) = cut_middle(&se, se_max);
    Ok(Json::obj()
        .with("code", code)
        .with("stdout", so)
        .with("stderr", se)
        .with("timed_out", timed_out)
        .with("truncated", cut1 || cut2 || cut3 || cut4)
        .with("ms", started.elapsed().as_millis() as u64)
        .with("user", ctx.ident.name()))
}

pub struct RunResult {
    pub code: i32,
    out: Capture,
    err: Capture,
    pub timed_out: bool,
}

impl RunResult {
    pub fn stdout(&self) -> String {
        self.out.text().0
    }
    pub fn stderr(&self) -> String {
        self.err.text().0
    }
}

/// Feed `stdin` to a spawned child, collect its output (each stream capped
/// at `cap`, head and tail kept), and enforce the timeout by killing its
/// whole process group (the child must have called setsid).
pub fn run_child(mut child: std::process::Child, stdin: Vec<u8>, timeout: f64, cap: usize) -> Result<RunResult, String> {
    let started = Instant::now();
    let pid = child.id() as i32;
    let out = child.stdout.take().map(std::os::fd::OwnedFd::from);
    let err = child.stderr.take().map(std::os::fd::OwnedFd::from);
    let inp = child.stdin.take().map(std::os::fd::OwnedFd::from);
    use std::os::fd::AsRawFd;
    let mut fds: Vec<(i32, u8)> = Vec::new(); // (fd, 0=out 1=err 2=in)
    let mut keep = Vec::new();
    for (p, k) in [(out, 0u8), (err, 1), (inp, 2)] {
        if let Some(p) = p {
            let _ = sys::set_nonblocking(p.as_raw_fd(), true);
            fds.push((p.as_raw_fd(), k));
            keep.push(p);
        }
    }
    let mut cap_out = Capture::new(cap);
    let mut cap_err = Capture::new(cap);
    let stdin_data = stdin;
    let mut stdin_pos = 0usize;
    let deadline = started + Duration::from_secs_f64(timeout);
    let mut timed_out = false;
    let mut status = None;
    let mut exited_at: Option<Instant> = None;
    let mut term_sent: Option<Instant> = None;
    let mut buf = vec![0u8; 65536];

    loop {
        if status.is_none() {
            if let Ok(Some(s)) = child.try_wait() {
                status = Some(s);
                exited_at = Some(Instant::now());
            }
        }
        if status.is_some() && fds.iter().all(|(_, k)| *k == 2) {
            break;
        }
        let now = Instant::now();
        // After the shell exits, give its pipes a moment to drain; anything
        // it left running in the background keeps them open forever.
        if let Some(t) = exited_at {
            if fds.iter().all(|(_, k)| *k == 2) || now.duration_since(t) > Duration::from_millis(300) {
                break;
            }
        }
        if status.is_none() && now >= deadline {
            match term_sent {
                None => {
                    timed_out = true;
                    sys::kill_group(pid, sys::SIGTERM);
                    term_sent = Some(now);
                }
                Some(t) if now.duration_since(t) > Duration::from_secs(2) => {
                    sys::kill_group(pid, sys::SIGKILL);
                    sys::kill_pid(pid, sys::SIGKILL);
                }
                _ => {}
            }
        }
        if fds.is_empty() {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        let mut pfds: Vec<PollFd> = fds
            .iter()
            .map(|(fd, k)| PollFd { fd: *fd, events: if *k == 2 { POLLOUT } else { POLLIN }, revents: 0 })
            .collect();
        let _ = sys::poll_fds(&mut pfds, 50);
        let mut closed = Vec::new();
        for (i, p) in pfds.iter().enumerate() {
            if p.revents == 0 {
                continue;
            }
            let (fd, k) = fds[i];
            if k == 2 {
                if p.revents & (POLLERR | POLLHUP) != 0 {
                    closed.push(fd);
                    continue;
                }
                match sys::write_fd(fd, &stdin_data[stdin_pos..(stdin_pos + 65536).min(stdin_data.len())]) {
                    Ok(n) => stdin_pos += n,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => closed.push(fd),
                }
                if stdin_pos >= stdin_data.len() {
                    closed.push(fd);
                }
                continue;
            }
            loop {
                match sys::read_fd(fd, &mut buf) {
                    Ok(0) => {
                        closed.push(fd);
                        break;
                    }
                    Ok(n) => {
                        if k == 0 {
                            cap_out.push(&buf[..n])
                        } else {
                            cap_err.push(&buf[..n])
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        closed.push(fd);
                        break;
                    }
                }
            }
        }
        for fd in closed {
            fds.retain(|(f, _)| *f != fd);
            keep.retain(|p| p.as_raw_fd() != fd);
        }
    }
    drop(keep);
    let status = match status {
        Some(s) => s,
        None => child.wait().map_err(|e| format!("wait: {e}"))?,
    };
    let code = match (status.code(), status.signal()) {
        (Some(c), _) => c,
        (None, Some(sig)) => 128 + sig,
        _ => -1,
    };
    Ok(RunResult { code, out: cap_out, err: cap_err, timed_out })
}

// ---------------------------------------------------------------- files

fn read_file(ctx: &Ctx, a: &Json) -> Result<Json, String> {
    let path = ctx.ident.path(a.str_arg("path").ok_or("read_file needs \"path\"")?);
    let max = a.num_arg("max_bytes").map(|n| n.max(0.0) as usize).unwrap_or(READ_CAP).min(READ_CAP);
    let offset = a.num_arg("offset").map(|n| n.max(0.0) as u64).unwrap_or(0);
    // base64 grows data by 4/3; leave room for the other fields.
    let fits = ctx.budget().saturating_sub(300) / 4 * 3;
    let want = max.min(fits);
    ctx.ident.enter_fs()?;
    let meta = std::fs::metadata(&path).map_err(|e| format!("{path}: {e}"))?;
    if meta.is_dir() {
        return Err(format!("{path} is a directory (use list_dir)"));
    }
    // A pipe or a terminal could keep this request waiting forever.
    if !meta.is_file() {
        return Err(format!("{path} is not a regular file (a device, pipe or socket); use exec to read it"));
    }
    let mut f = std::fs::File::open(&path).map_err(|e| format!("{path}: {e}"))?;
    if offset > 0 {
        f.seek(SeekFrom::Start(offset)).map_err(|e| format!("{path}: seek: {e}"))?;
    }
    let mut data = Vec::with_capacity(want.min(1 << 20));
    let mut eof = false;
    let mut chunk = vec![0u8; 65536];
    while data.len() < want {
        let n = (want - data.len()).min(chunk.len());
        match f.read(&mut chunk[..n]) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(k) => data.extend_from_slice(&chunk[..k]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("{path}: {e}")),
        }
    }
    let size = if meta.len() > 0 { meta.len() } else { offset + data.len() as u64 };
    if !eof && meta.len() > 0 && offset + data.len() as u64 >= meta.len() {
        eof = true;
    }
    let mut r = Json::obj()
        .with("data_b64", crate::b64::encode(&data))
        .with("size", size)
        .with("offset", offset)
        .with("read", data.len())
        .with("eof", eof)
        .with("truncated", !eof);
    if !eof && data.len() < max {
        r.set("note", "cut to fit one Orbit link message; read the rest with offset");
    }
    Ok(r)
}

fn write_file(ctx: &Ctx, a: &Json) -> Result<Json, String> {
    let path = ctx.ident.path(a.str_arg("path").ok_or("write_file needs \"path\"")?);
    let data = crate::b64::decode(a.str_arg("data_b64").ok_or("write_file needs \"data_b64\"")?)?;
    let append = a.bool_arg("append").unwrap_or(false);
    ctx.ident.enter_fs()?;
    // Missing folders are made (as the user): "write notes/today.txt" means
    // that, and the orbit runtime found callers expect it. mkdirs:false opts out.
    if a.bool_arg("mkdirs").unwrap_or(true) {
        if let Some(parent) = std::path::Path::new(&path).parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
    }
    if let Ok(m) = std::fs::metadata(&path) {
        if !m.is_file() {
            return Err(format!("{path} exists and is not a regular file"));
        }
    }
    let mut o = std::fs::OpenOptions::new();
    o.create(true).mode(0o644);
    if append {
        o.append(true);
    } else {
        o.write(true).truncate(true);
    }
    let mut f = o.open(&path).map_err(|e| format!("{path}: {e}"))?;
    f.write_all(&data).map_err(|e| format!("{path}: {e}"))?;
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    Ok(Json::obj().with("written", data.len()).with("size", size).with("path", path))
}

fn list_dir(ctx: &Ctx, a: &Json) -> Result<Json, String> {
    let path = ctx.ident.path(a.str_arg("path").ok_or("list_dir needs \"path\"")?);
    ctx.ident.enter_fs()?;
    let rd = std::fs::read_dir(&path).map_err(|e| format!("{path}: {e}"))?;
    let mut rows: Vec<(String, &'static str, u64, i64)> = Vec::new();
    let mut more = false;
    for e in rd.flatten() {
        // A folder with a million files must not cost a million rows.
        if rows.len() >= 20000 {
            more = true;
            break;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        let (kind, size, mtime) = match e.path().symlink_metadata() {
            Ok(m) => {
                let ft = m.file_type();
                let k = if ft.is_symlink() {
                    "link"
                } else if ft.is_dir() {
                    "dir"
                } else if ft.is_file() {
                    "file"
                } else {
                    "other"
                };
                (k, m.len(), m.mtime())
            }
            Err(_) => ("other", 0, 0),
        };
        rows.push((name, kind, size, mtime));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let total = rows.len();
    let mut used = 200;
    let room = ctx.budget().saturating_sub(300);
    let mut entries = Vec::new();
    for (name, kind, size, mtime) in rows {
        let e = Json::obj().with("name", name).with("type", kind).with("size", size).with("mtime", mtime);
        let l = e.to_string().len() + 1;
        if used + l > room {
            break;
        }
        used += l;
        entries.push(e);
    }
    let shown = entries.len();
    let mut r = Json::obj()
        .with("path", path)
        .with("entries", Json::Arr(entries))
        .with("total", total)
        .with("truncated", shown < total || more);
    if more {
        r.set("note", "more than 20000 entries; only the first 20000 found were sorted and counted");
    }
    Ok(r)
}

// ---------------------------------------------------------------- sysinfo

fn meminfo() -> (u64, u64) {
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let mut total = 0;
    let mut avail = 0;
    for line in text.lines() {
        let num = || line.split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(0);
        if line.starts_with("MemTotal:") {
            total = num();
        } else if line.starts_with("MemAvailable:") {
            avail = num();
        }
    }
    (total, avail)
}

/// Every running process whose name is `name` (or `name-bin`).
pub fn pids_named(names: &[&str]) -> Vec<i32> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir("/proc") {
        for e in rd.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else { continue };
            if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
                let comm = comm.trim();
                if names.iter().any(|n| comm == *n) {
                    out.push(pid);
                }
            }
        }
    }
    out
}

pub fn own_rss_kb() -> u64 {
    let text = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    text.lines()
        .find(|l| l.starts_with("VmRSS:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

fn sysinfo(ctx: &Ctx) -> Result<Json, String> {
    let uptime: f64 = std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse().ok()))
        .unwrap_or(0.0);
    let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let mut lw = load.split_whitespace().map(|v| v.parse::<f64>().unwrap_or(0.0));
    let (l1, l5, l15) = (lw.next().unwrap_or(0.0), lw.next().unwrap_or(0.0), lw.next().unwrap_or(0.0));
    let (mt, ma) = meminfo();
    let (dt, davail, _dfree) = sys::disk_space("/").unwrap_or((0, 0, 0));
    let firefox = !pids_named(&["firefox", "firefox-bin"]).is_empty();
    let session = crate::ui::session();
    Ok(Json::obj()
        .with("uptime_s", (uptime * 10.0).round() / 10.0)
        .with("mem_total_kb", mt)
        .with("mem_avail_kb", ma)
        .with("load1", l1)
        .with("load5", l5)
        .with("load15", l15)
        .with("disk_total_kb", dt / 1024)
        .with("disk_used_kb", dt.saturating_sub(davail) / 1024)
        .with("disk_avail_kb", davail / 1024)
        .with("firefox", firefox)
        .with("marionette", crate::browser::marionette_listening(ctx))
        .with("desktop_session", session.is_some())
        .with("agent_rss_kb", own_rss_kb())
        .with("user", ctx.ident.name()))
}

// ---------------------------------------------------------------- power

fn power(reboot: bool) -> Result<Json, String> {
    if !sys::is_root() {
        return Err("power ops need the agent to run as root".into());
    }
    std::thread::spawn(move || {
        // Let the reply reach the host first.
        std::thread::sleep(Duration::from_millis(400));
        crate::log(if reboot { "rebooting on request" } else { "powering off on request" });
        if sys::pid() == 1 {
            // The test init: nothing else to stop.
            sys::sync_disks();
            if reboot {
                let _ = sys::hard_restart();
            } else {
                let _ = sys::debug_exit(0);
            }
        }
        let init = std::fs::read_to_string("/proc/1/comm").unwrap_or_default();
        let asked = if init.trim() == "starx-init" || std::path::Path::new("/run/starx-lite").is_dir() {
            // Starx Lite's init stops every service, syncs and powers off
            // through orbitvm's exit port itself.
            sys::signal_init(if reboot { sys::SIGTERM } else { sys::SIGUSR2 }).is_ok()
        } else if std::path::Path::new("/run/systemd/system").exists() {
            let verb = if reboot { "reboot" } else { "poweroff" };
            Command::new("systemctl").arg("--no-block").arg(verb).status().map(|s| s.success()).unwrap_or(false)
        } else {
            let verb = if reboot { "/sbin/reboot" } else { "/sbin/poweroff" };
            Command::new(verb).status().map(|s| s.success()).unwrap_or(false)
        };
        if asked {
            // A clean shutdown that has not finished in a minute is stuck.
            std::thread::sleep(Duration::from_secs(60));
            crate::log("clean shutdown did not finish in 60 s; forcing it");
        }
        sys::sync_disks();
        let r = if reboot { sys::hard_restart() } else { sys::hard_power_off() };
        if let Err(e) = r {
            crate::log(&format!("reboot(2) failed: {e}"));
            if !reboot {
                let _ = sys::debug_exit(0);
            }
        }
    });
    Ok(Json::obj().with("note", if reboot { "rebooting" } else { "powering off" }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_middle_respects_the_limit_and_keeps_both_ends() {
        let s: String = (0..10000).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
        let (c, cut) = cut_middle(&s, 1000);
        assert!(cut);
        assert!(str_json_len(&c) <= 1000, "{}", str_json_len(&c));
        assert!(c.starts_with("abc"));
        assert!(c.ends_with(&s[s.len() - 20..]));
        assert!(c.contains("bytes cut"));
        let (c, cut) = cut_middle("short", 100);
        assert_eq!((c.as_str(), cut), ("short", false));
        // Multi-byte and escaped characters are counted at their JSON size.
        let s = "é\n\u{1}".repeat(3000);
        let (c, _) = cut_middle(&s, 500);
        assert!(str_json_len(&c) <= 500);
    }

    #[test]
    fn capture_keeps_head_and_tail() {
        let mut c = Capture::new(10);
        c.push(b"0123456789abcdefghij");
        let (t, cut) = c.text();
        assert!(cut);
        assert!(t.starts_with("01234"));
        assert!(t.ends_with("fghij"));
        assert!(t.contains("[10 bytes cut]"));
        let mut c = Capture::new(100);
        c.push(b"hello");
        assert_eq!(c.text(), ("hello".to_string(), false));
    }

    #[test]
    fn desktops_come_from_the_command_line() {
        assert_eq!(
            desktops_from_cmdline("console=ttyS0 starx.desktops=Groky,Bot2, quiet"),
            vec!["Groky".to_string(), "Bot2".to_string()]
        );
        assert!(desktops_from_cmdline("quiet").is_empty());
    }
}
