//! `browser.*` ops: Firefox driven over Marionette.
//!
//! The agent keeps one Marionette session. Before every op it checks which
//! tab is actually showing and follows it, so a tab the page opened itself
//! (a `target=_blank` link) or one a person clicked to is the one the next
//! op acts on. `browser.read` numbers every link, field and button; the
//! numbers stay valid until the next read or navigation, because the agent
//! remembers the element behind each one (a WebDriver element reference).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::json::{str_json_len, Json};
use crate::marionette::{element_id, element_ref, Marionette, MnError};
use crate::ui::Session;
use crate::Ctx;

const READ_JS: &str = include_str!("read.js");
/// At most this many elements are numbered per read (a busy front page has
/// 2000 or so); past it the rest of the page is still read as text.
const MAX_ITEMS: usize = 4000;

#[derive(Clone, Debug)]
struct Elem {
    kind: String,  // link / field / button
    ftype: String, // for fields: text, checkbox, select, ...
    id: String,    // WebDriver element reference
}

#[derive(Default)]
pub struct Browser {
    mn: Option<Marionette>,
    handle: String,
    elems: Vec<Elem>,
    /// A read happened since the last navigation (so an empty `elems`
    /// means the page has nothing to act on, not that nobody looked).
    read_done: bool,
}

pub type Shared = Mutex<Browser>;

pub fn new_shared() -> Shared {
    Mutex::new(Browser::default())
}

const DIALOG_OPEN: &str = "the page has a dialog open; answer it first with browser.dialog (accept true/false)";

fn err(e: MnError) -> String {
    if e.is_conn() {
        return format!("lost the connection to Firefox ({}); try again", e.message);
    }
    let m = e.message.lines().next().unwrap_or("").to_string();
    match e.error.as_str() {
        "stale element reference" => "that element is no longer on the page; call browser.read again".into(),
        "no such window" => "that tab was closed".into(),
        // handle() adds the dialog's text.
        "unexpected alert open" => DIALOG_OPEN.to_string(),
        "timeout" => format!("Firefox timed out: {m}"),
        _ => {
            if m.is_empty() {
                e.error
            } else {
                format!("{}: {m}", e.error)
            }
        }
    }
}

/// Is anything listening on the Marionette port? Read from /proc so the
/// check never opens a connection Marionette would have to deal with.
pub fn port_listening(port: u16) -> bool {
    let want = format!(":{:04X}", port);
    for f in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(t) = std::fs::read_to_string(f) else { continue };
        for line in t.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() > 3 && cols[1].ends_with(&want) && cols[3] == "0A" {
                return true;
            }
        }
    }
    false
}

pub fn marionette_listening(ctx: &Ctx) -> bool {
    port_listening(ctx.cfg.marionette_port)
}

fn firefox_bin(ctx: &Ctx) -> Option<String> {
    if let Some(f) = &ctx.cfg.firefox {
        return Some(f.clone());
    }
    for c in ["/opt/firefox/firefox", "/usr/lib/firefox/firefox", "/usr/bin/firefox", "/usr/local/bin/firefox"] {
        if std::path::Path::new(c).is_file() {
            return Some(c.to_string());
        }
    }
    None
}

/// `/run/starx-lite/session`, written by Starx Lite's init: key=value lines
/// (user, uid, home, runtime_dir, desktops, firefox_profile,
/// marionette_port, proxy). Absent on other systems.
pub fn lite_session() -> Option<Vec<(String, String)>> {
    let text = std::fs::read_to_string("/run/starx-lite/session").ok()?;
    Some(
        text.lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            .collect(),
    )
}

fn lite_get(key: &str) -> Option<String> {
    lite_session()?.into_iter().find(|(k, _)| k == key).map(|(_, v)| v).filter(|v| !v.is_empty())
}

/// The profile of the running Firefox, from its command line.
fn running_profile() -> Option<String> {
    for pid in crate::ops::pids_named(&["firefox", "firefox-bin"]) {
        let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else { continue };
        let args: Vec<String> = raw.split(|b| *b == 0).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
        for (i, a) in args.iter().enumerate() {
            if a == "--profile" || a == "-profile" {
                if let Some(p) = args.get(i + 1) {
                    return Some(p.clone());
                }
            }
        }
    }
    None
}

/// The agent's own profile, used where Starx Lite's init does not provide one.
fn own_profile(home: &str) -> String {
    format!("{home}/.local/share/starx-agent/firefox-profile")
}

fn profile_dir(ctx: &Ctx) -> String {
    lite_get("firefox_profile")
        .or_else(running_profile)
        .unwrap_or_else(|| own_profile(ctx.ident.home()))
}

/// Whether Firefox's Terms of Use have been agreed to in this profile.
///
/// Agreeing is Storm's to do, once, by clicking Continue on Firefox's
/// welcome screen; nothing in Starx Lite accepts, pre-answers or skips it.
/// Until it is done the browser ops say so instead of driving a Firefox that
/// is waiting on that question. Firefox records the answer in prefs.js as
/// `termsofuse.acceptedVersion` (accepted when >= `termsofuse.minimumVersion`,
/// 4 in Firefox 155).
pub fn terms_accepted(prefs_js: &str) -> bool {
    let pref_int = |name: &str| -> Option<i64> {
        let key = format!("user_pref(\"{name}\",");
        prefs_js.lines().find_map(|l| {
            let rest = l.trim().strip_prefix(&key)?;
            rest.trim().trim_end_matches(';').trim().trim_end_matches(')').trim().parse().ok()
        })
    };
    let accepted = pref_int("termsofuse.acceptedVersion").unwrap_or(0);
    let minimum = pref_int("termsofuse.minimumVersion").unwrap_or(4).max(1);
    accepted >= minimum
}

fn check_terms(ctx: &Ctx) -> Result<(), String> {
    if std::env::var("STARX_AGENT_TEST_SKIP_TERMS_CHECK").is_ok() {
        return Ok(()); // the offline test harness only; never set on the machine
    }
    let prefs = std::fs::read_to_string(format!("{}/prefs.js", profile_dir(ctx))).unwrap_or_default();
    if terms_accepted(&prefs) {
        return Ok(());
    }
    Err("Firefox is waiting for its Terms of Use to be accepted (Storm needs to click Continue once on Firefox's welcome screen); the browser ops start working after that".into())
}

fn user_js(ctx: &Ctx, home: &str) -> String {
    let mut prefs: Vec<(&str, String)> = vec![
        ("marionette.port", ctx.cfg.marionette_port.to_string()),
        // Not Marionette's automation preference set: in Firefox 155 it sets
        // termsofuse.bypassNotification and skips the first-run welcome,
        // i.e. it would skip the Terms of Use for whoever is at the machine.
        ("remote.prefs.recommended", "false".into()),
        ("termsofuse.bypassNotification", "false".into()),
        ("focusmanager.testmode", "true".into()),
        ("dom.max_script_run_time", "0".into()),
        ("browser.shell.checkDefaultBrowser", "false".into()),
        ("datareporting.policy.dataSubmissionEnabled", "false".into()),
        ("datareporting.healthreport.uploadEnabled", "false".into()),
        ("toolkit.telemetry.enabled", "false".into()),
        ("toolkit.telemetry.unified", "false".into()),
        ("toolkit.telemetry.reportingpolicy.firstRun", "false".into()),
        ("app.update.auto", "false".into()),
        ("app.shield.optoutstudies.enabled", "false".into()),
        ("browser.discovery.enabled", "false".into()),
        ("extensions.pocket.enabled", "false".into()),
        ("browser.tabs.warnOnClose", "false".into()),
        ("browser.warnOnQuit", "false".into()),
        ("browser.sessionstore.resume_from_crash", "false".into()),
        ("browser.sessionhistory.max_total_viewers", "0".into()),
        // One guest, 1 GB of RAM, no GPU: keep Firefox small and software-drawn.
        ("fission.autostart", "false".into()),
        ("dom.ipc.processCount", "2".into()),
        ("dom.ipc.processPrelaunch.enabled", "false".into()),
        ("browser.cache.memory.capacity", "16384".into()),
        ("browser.tabs.unloadOnLowMemory", "true".into()),
        ("browser.ml.enable", "false".into()),
        ("browser.ml.chat.enabled", "false".into()),
        ("layers.acceleration.disabled", "true".into()),
        ("gfx.webrender.software", "true".into()),
        ("media.autoplay.default", "5".into()),
        ("browser.newtabpage.activity-stream.feeds.topsites", "false".into()),
        ("browser.newtabpage.activity-stream.feeds.section.topstories", "false".into()),
        ("browser.newtabpage.activity-stream.showSponsored", "false".into()),
        ("browser.newtabpage.activity-stream.showSponsoredTopSites", "false".into()),
        ("network.captive-portal-service.enabled", "false".into()),
        ("network.connectivity-service.enabled", "false".into()),
        // Password-save prompts would sit in front of every login a bot does.
        ("signon.rememberSignons", "false".into()),
        ("browser.translations.automaticallyPopup", "false".into()),
        ("browser.download.folderList", "2".into()),
        ("browser.download.useDownloadDir", "true".into()),
        ("browser.download.dir", format!("\"{}/Downloads\"", home.replace('\\', "\\\\").replace('"', "\\\""))),
    ];
    if std::env::var("STARX_AGENT_TEST_FIREFOX_AUTOMATION").is_ok() {
        // Offline test harness only (a throwaway headless Firefox in a
        // network namespace): Firefox's stock automation mode, the way every
        // WebDriver test run uses it. Never set on the machine.
        prefs.retain(|(k, _)| *k != "remote.prefs.recommended" && *k != "termsofuse.bypassNotification");
    }
    if ctx.cfg.proxy_port != 0 {
        // The guest has no network card: everything goes through the agent.
        prefs.extend([
            ("network.proxy.type", "1".to_string()),
            ("network.proxy.http", "\"127.0.0.1\"".into()),
            ("network.proxy.http_port", ctx.cfg.proxy_port.to_string()),
            ("network.proxy.ssl", "\"127.0.0.1\"".into()),
            ("network.proxy.ssl_port", ctx.cfg.proxy_port.to_string()),
            ("network.proxy.share_proxy_settings", "true".into()),
            ("network.proxy.no_proxies_on", "\"\"".into()),
            ("network.proxy.allow_hijacking_localhost", "false".into()),
            ("network.proxy.socks_remote_dns", "true".into()),
            ("network.trr.mode", "5".into()),
            ("network.dns.disablePrefetch", "true".into()),
            ("network.prefetch-next", "false".into()),
            ("network.http.speculative-parallel-limit", "0".into()),
        ]);
    }
    let mut s = String::from(
        "// Written by starx-agent every time it starts Firefox; edits here are overwritten.\n",
    );
    for (k, v) in prefs {
        s.push_str(&format!("user_pref(\"{k}\", {v});\n"));
    }
    s
}

/// Start Firefox on the desktop with remote control on. Returns (pid,
/// already_running).
///
/// On Starx Lite this is exactly what its init runs (`--marionette
/// --profile <the profile it keeps>`, settings and all), so a Firefox started
/// here is the same Firefox. Elsewhere the agent keeps a profile of its own
/// with the proxy and remote-control settings.
pub fn launch_firefox(ctx: &Ctx, s: &Session, url: Option<&str>) -> Result<(u32, bool), String> {
    let running = crate::ops::pids_named(&["firefox", "firefox-bin"]);
    if let Some(&pid) = running.first() {
        return Ok((pid as u32, true));
    }
    let bin = firefox_bin(ctx).ok_or("Firefox is not installed (looked in /opt/firefox)")?;
    let ident = crate::ui::session_identity(s, ctx);
    // Files below are created as the desktop user, from this thread only.
    ident.enter_fs()?;
    let home = ident.home().to_string();
    let base = format!("{home}/.local/share/starx-agent");
    let _ = std::fs::create_dir_all(&base);
    let profile = match lite_get("firefox_profile") {
        Some(p) => {
            if !std::path::Path::new(&p).exists() {
                std::fs::create_dir_all(&p).map_err(|e| format!("{p}: {e}"))?;
                let _ = std::fs::copy("/usr/share/starx-lite/firefox-profile/user.js", format!("{p}/user.js"));
            }
            p
        }
        None => {
            let p = own_profile(&home);
            std::fs::create_dir_all(&p).map_err(|e| format!("{p}: {e}"))?;
            std::fs::write(format!("{p}/user.js"), user_js(ctx, &home)).map_err(|e| format!("{p}/user.js: {e}"))?;
            p
        }
    };
    let _ = std::fs::create_dir_all(format!("{home}/Downloads"));
    // Nothing is running, so a lock left in the profile is from a Firefox
    // that died with the machine; it would refuse to start ("already running").
    for lock in ["lock", ".parentlock"] {
        let _ = std::fs::remove_file(format!("{profile}/{lock}"));
    }
    let log = std::fs::File::create(format!("{base}/firefox.log")).ok();
    let mut argv = vec![bin, "--marionette".to_string(), "--profile".into(), profile];
    if let Some(u) = url {
        argv.push(normalize_url(u)?);
    }
    let mut env = vec![("MOZ_CRASHREPORTER_DISABLE".to_string(), "1".to_string())];
    if std::env::var("STARX_AGENT_FIREFOX_HEADLESS").is_ok() {
        env.push(("MOZ_HEADLESS".into(), "1".into()));
    }
    let pid = crate::ui::spawn_on_desktop(ctx, s, &argv, &env, log)?;
    crate::log(&format!("started Firefox (pid {pid})"));
    Ok((pid, false))
}

pub fn normalize_url(u: &str) -> Result<String, String> {
    let u = u.trim();
    if u.is_empty() {
        return Err("empty url".into());
    }
    let lower = u.to_ascii_lowercase();
    if lower.contains("://") || ["about:", "data:", "file:", "view-source:", "javascript:"].iter().any(|p| lower.starts_with(p)) {
        if lower.starts_with("javascript:") {
            return Err("javascript: URLs are not opened".into());
        }
        return Ok(u.to_string());
    }
    if u.contains(char::is_whitespace) || !(u.contains('.') || lower.starts_with("localhost")) {
        return Err(format!("\"{u}\" is not a web address; give a full URL like https://example.com"));
    }
    let host = lower.split(['/', ':', '?', '#']).next().unwrap_or("");
    let local = host == "localhost" || host.starts_with("127.") || host.ends_with(".localhost");
    Ok(format!("{}{u}", if local { "http://" } else { "https://" }))
}

impl Browser {
    /// The page changed: the numbers from the last read mean nothing now.
    fn forget(&mut self) {
        self.elems.clear();
        self.read_done = false;
    }

    fn cmd(&mut self, name: &str, params: Json, secs: u64) -> Result<Json, MnError> {
        let Some(m) = self.mn.as_mut() else {
            return Err(MnError::conn("not connected"));
        };
        let t = Instant::now();
        let r = m.cmd(name, params, Duration::from_secs(secs));
        if crate::debug() {
            match &r {
                Ok(_) => crate::log(&format!("marionette {name}: ok in {} ms", t.elapsed().as_millis())),
                Err(e) => crate::log(&format!("marionette {name}: {e} after {} ms", t.elapsed().as_millis())),
            }
        }
        if let Err(e) = &r {
            if e.is_conn() {
                self.mn = None;
                self.forget();
            }
        }
        r
    }

    fn script(&mut self, body: &str, args: Vec<Json>, secs: u64) -> Result<Json, MnError> {
        let p = Json::obj()
            .with("script", body)
            .with("args", Json::Arr(args))
            .with("sandbox", "starx-agent")
            .with("newSandbox", false);
        self.cmd("WebDriver:ExecuteScript", p, secs).map(|v| v.get("value").cloned().unwrap_or(v))
    }

    /// Connect (starting Firefox if it is not running) and open a session.
    fn ensure(&mut self, ctx: &Ctx) -> Result<(), String> {
        if self.mn.is_some() {
            return Ok(());
        }
        let port = ctx.cfg.marionette_port;
        if !port_listening(port) {
            let running = !crate::ops::pids_named(&["firefox", "firefox-bin"]).is_empty();
            if running {
                // Maybe it is still starting; give it a little while.
                let t = Instant::now();
                while !port_listening(port) && t.elapsed() < Duration::from_secs(20) {
                    std::thread::sleep(Duration::from_millis(250));
                }
                if !port_listening(port) {
                    return Err("Firefox is running without remote control (not started by the agent). Close it, then try again: the agent starts it with remote control on.".into());
                }
            } else {
                let s = crate::ui::session().ok_or(
                    "Firefox is not running and the Starx desktop is not up to start it on",
                )?;
                // Started from a helper thread: launching changes that
                // thread's file identity, which must not leak into this one.
                let r = std::thread::scope(|sc| {
                    sc.spawn(|| launch_firefox(ctx, &s, None))
                        .join()
                        .unwrap_or_else(|_| Err("launch thread panicked".into()))
                });
                r?;
                let t = Instant::now();
                while !port_listening(port) && t.elapsed() < Duration::from_secs(90) {
                    std::thread::sleep(Duration::from_millis(300));
                }
                if !port_listening(port) {
                    return Err("started Firefox, but its remote control did not come up within 90 s".into());
                }
            }
        }
        let mut m = Marionette::connect(port, Duration::from_secs(5)).map_err(err)?;
        let caps = Json::obj()
            .with("pageLoadStrategy", "normal")
            // Dialogs stay up until a model answers them (browser.dialog): a
            // confirm() that was dismissed behind its back would be a choice
            // made for it.
            .with("unhandledPromptBehavior", "ignore")
            .with("timeouts", Json::obj().with("implicit", 0).with("pageLoad", 45000).with("script", 30000));
        let r = m.cmd("WebDriver:NewSession", caps, Duration::from_secs(30));
        let r = match r {
            Ok(r) => r,
            Err(e) if e.error == "session not created" => return Err(format!("Firefox refused a session: {}", e.message)),
            Err(e) => return Err(err(e)),
        };
        let _ = r;
        self.mn = Some(m);
        self.forget();
        self.handle = self
            .cmd("WebDriver:GetWindowHandle", Json::obj(), 10)
            .ok()
            .and_then(|v| v.get("value").and_then(|x| x.as_str()).map(|s| s.to_string()))
            .unwrap_or_default();
        crate::log("connected to Firefox (Marionette)");
        Ok(())
    }

    fn handles(&mut self) -> Result<Vec<String>, String> {
        let v = self.cmd("WebDriver:GetWindowHandles", Json::obj(), 10).map_err(err)?;
        let arr = v.as_arr().cloned().or_else(|| v.get("value").and_then(|x| x.as_arr()).cloned()).unwrap_or_default();
        Ok(arr.iter().filter_map(|h| h.as_str().map(|s| s.to_string())).collect())
    }

    fn switch(&mut self, handle: &str, focus: bool) -> Result<(), MnError> {
        self.cmd("WebDriver:SwitchToWindow", Json::obj().with("handle", handle).with("focus", focus), 10)?;
        if self.handle != handle {
            self.forget();
        }
        self.handle = handle.to_string();
        Ok(())
    }

    fn visibility(&mut self) -> Result<String, MnError> {
        self.script("return document.visibilityState", vec![], 10)
            .map(|v| v.as_str().unwrap_or("").to_string())
    }

    /// Make the session's tab the one on screen (see the module comment).
    fn follow_visible_tab(&mut self) -> Result<(), String> {
        match self.visibility() {
            Ok(v) if v == "visible" => return Ok(()),
            Err(e) if e.is_conn() => return Err(err(e)),
            // A dialog is up in this tab: it is the one that matters now.
            Err(e) if e.error == "unexpected alert open" => return Ok(()),
            _ => {}
        }
        let original = self.handle.clone();
        let handles = self.handles()?;
        for h in &handles {
            if self.switch(h, false).is_err() {
                continue;
            }
            if matches!(self.visibility().as_deref(), Ok("visible")) {
                return Ok(());
            }
        }
        // Nothing reports visible (window hidden): stay where we were.
        if handles.contains(&original) {
            let _ = self.switch(&original, false);
        } else if let Some(h) = handles.first() {
            let _ = self.switch(h, false);
        }
        Ok(())
    }

    /// After a click: if it opened a tab (target=_blank, window.open), go
    /// to it and show it -- the click's result is there. True if it did.
    fn follow_new_tab(&mut self, before: &[String]) -> bool {
        for attempt in 0..2 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(250));
            }
            let Ok(now) = self.handles() else { return false };
            if let Some(h) = now.iter().rev().find(|h| !before.contains(h)).cloned() {
                // Firefox already put the new tab in front; just follow it.
                if self.switch(&h, false).is_ok() {
                    self.settle();
                    return true;
                }
            }
        }
        false
    }

    fn where_now(&mut self) -> Json {
        let url = self
            .cmd("WebDriver:GetCurrentURL", Json::obj(), 10)
            .ok()
            .map(|v| v.get("value").cloned().unwrap_or(v))
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        let title = self
            .cmd("WebDriver:GetTitle", Json::obj(), 10)
            .ok()
            .map(|v| v.get("value").cloned().unwrap_or(v))
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        Json::obj().with("url", url).with("title", title)
    }

    /// After a click or a submit: let a navigation it caused finish.
    fn settle(&mut self) {
        std::thread::sleep(Duration::from_millis(300));
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(20) {
            match self.script("return document.readyState", vec![], 10) {
                Ok(v) if v.as_str() == Some("complete") => return,
                Err(e) if e.is_conn() || e.error == "unexpected alert open" => return,
                _ => std::thread::sleep(Duration::from_millis(250)),
            }
        }
    }

    /// The text of a dialog (alert / confirm / prompt) the page has open.
    fn dialog_text(&mut self) -> Option<String> {
        match self.cmd("WebDriver:GetAlertText", Json::obj(), 10) {
            Ok(v) => Some(v.get("value").cloned().unwrap_or(v).as_str().unwrap_or("").to_string()),
            Err(_) => None,
        }
    }

    /// Put an open dialog's text on a reply, so the model knows to answer it.
    fn note_dialog(&mut self, r: &mut Json) {
        if let Some(t) = self.dialog_text() {
            r.set("dialog", t);
            r.set("note", "the page opened a dialog; answer it with browser.dialog (accept true/false)");
        }
    }

    fn elem(&self, n: i64) -> Result<Elem, String> {
        if self.elems.is_empty() {
            if self.read_done {
                return Err("the last browser.read found no links, fields or buttons on this page".into());
            }
            return Err("no numbered elements yet: call browser.read first (numbers reset after navigation)".into());
        }
        if n < 1 || n as usize > self.elems.len() {
            return Err(format!("there is no element {n}; the last read numbered 1..{}", self.elems.len()));
        }
        Ok(self.elems[n as usize - 1].clone())
    }
}

fn n_arg(a: &Json) -> Result<i64, String> {
    a.num_arg("n").map(|n| n as i64).ok_or_else(|| "needs \"n\" (a number from browser.read)".to_string())
}

pub fn handle(ctx: &Ctx, op: &str, a: &Json) -> Result<Json, String> {
    let mut b = ctx.browser.lock().unwrap_or_else(|p| p.into_inner());
    let retry_ok = matches!(op, "browser.open" | "browser.read" | "browser.tabs" | "browser.scroll");
    let first = run(&mut b, ctx, op, a);
    match first {
        Err(e) if retry_ok && e.starts_with("lost the connection") => {
            // Firefox restarted or the session dropped: once more, fresh.
            b.mn = None;
            run(&mut b, ctx, op, a)
        }
        Err(e) if e == DIALOG_OPEN => match b.dialog_text() {
            Some(t) => Err(format!(
                "the page has a dialog open saying \"{t}\"; answer it first with browser.dialog (accept true/false)"
            )),
            None => Err(e),
        },
        r => r,
    }
}

fn run(b: &mut Browser, ctx: &Ctx, op: &str, a: &Json) -> Result<Json, String> {
    b.ensure(ctx)?;
    check_terms(ctx)?;
    match op {
        "browser.open" => {
            let url = normalize_url(a.str_arg("url").ok_or("browser.open needs \"url\"")?)?;
            if a.bool_arg("new_tab").unwrap_or(false) {
                let r = b
                    .cmd("WebDriver:NewWindow", Json::obj().with("type", "tab").with("focus", true), 15)
                    .map_err(err)?;
                let h = r.str_arg("handle").map(|s| s.to_string()).ok_or("Firefox did not open a tab")?;
                b.switch(&h, true).map_err(err)?;
            } else {
                b.follow_visible_tab()?;
            }
            b.forget();
            let mut note = None;
            match b.cmd("WebDriver:Navigate", Json::obj().with("url", url.clone()), 60) {
                Ok(_) => {}
                Err(e) if e.error == "timeout" => note = Some("the page was still loading after 45 s; what has loaded is readable"),
                Err(e) if e.message.contains("about:neterror") || e.message.contains("Reached error page") => {
                    return Err(format!("could not load {url}: {}", neterror_reason(&e.message)));
                }
                Err(e) => return Err(err(e)),
            }
            let mut r = b.where_now();
            if let Some(n) = note {
                r.set("note", n);
            }
            b.note_dialog(&mut r);
            Ok(r)
        }
        "browser.read" => read(b, ctx, a),
        "browser.screenshot" => {
            // The page as Firefox draws it (not the screen): the visible part,
            // the whole page (`full`), or one element (`n`). PNG, base64.
            b.follow_visible_tab()?;
            let mut p = Json::obj().with("hash", false).with("full", a.bool_arg("full").unwrap_or(false));
            if let Some(n) = a.num_arg("n") {
                let e = b.elem(n as i64)?;
                p.set("id", e.id.clone());
                p.set("full", false);
            }
            let v = b.cmd("WebDriver:TakeScreenshot", p, 60).map_err(err)?;
            let png = v.get("value").cloned().unwrap_or(v);
            let png = png.as_str().ok_or("Firefox returned no picture")?.to_string();
            if png.len() + 200 > ctx.budget() {
                return Err(format!(
                    "the picture is {} KB, more than one reply can carry here; ask for an element (n) or turn on split messages (msgpart)",
                    png.len() / 1024
                ));
            }
            let mut r = b.where_now();
            r.set("png_b64", png);
            Ok(r)
        }
        "browser.dialog" => {
            let Some(text) = b.dialog_text() else {
                return Err("no dialog is open".into());
            };
            if let Some(t) = a.str_arg("text") {
                b.cmd("WebDriver:SendAlertText", Json::obj().with("text", t), 10).map_err(err)?;
            }
            let accept = a.bool_arg("accept").unwrap_or(true);
            let cmd = if accept { "WebDriver:AcceptAlert" } else { "WebDriver:DismissAlert" };
            b.cmd(cmd, Json::obj(), 10).map_err(err)?;
            b.settle();
            let mut r = b.where_now();
            r.set("answered", text);
            r.set("accepted", accept);
            b.note_dialog(&mut r);
            Ok(r)
        }
        "browser.click" => {
            let n = n_arg(a)?;
            b.follow_visible_tab()?;
            let e = b.elem(n)?;
            let before = b.handle.clone();
            let tabs_before = b.handles().unwrap_or_default();
            let mut via = "click";
            match b.cmd("WebDriver:ElementClick", Json::obj().with("id", e.id.clone()), 60) {
                Ok(_) => {}
                Err(x) if x.error == "element click intercepted" || x.error == "element not interactable" => {
                    // Covered by an overlay or not clickable the WebDriver
                    // way: ask the element itself.
                    b.script(
                        "const e = arguments[0]; e.scrollIntoView({block: 'center'}); e.click(); return true;",
                        vec![element_ref(&e.id)],
                        30,
                    )
                    .map_err(err)?;
                    via = "script";
                }
                Err(x) => return Err(err(x)),
            }
            b.settle();
            let opened = b.follow_new_tab(&tabs_before);
            if !opened {
                b.follow_visible_tab()?;
            }
            let mut r = b.where_now();
            if b.handle != before {
                r.set("new_tab", true);
            }
            if via != "click" {
                r.set("via", via);
            }
            b.note_dialog(&mut r);
            Ok(r)
        }
        "browser.type" => type_into(b, a),
        "browser.back" | "browser.forward" | "browser.reload" => {
            b.follow_visible_tab()?;
            let cmd = match op {
                "browser.back" => "WebDriver:Back",
                "browser.forward" => "WebDriver:Forward",
                _ => "WebDriver:Refresh",
            };
            b.forget();
            match b.cmd(cmd, Json::obj(), 60) {
                Ok(_) => {}
                Err(e) if e.error == "timeout" => {}
                Err(e) if e.message.contains("about:neterror") => {
                    return Err(format!("the page could not load: {}", neterror_reason(&e.message)))
                }
                Err(e) => return Err(err(e)),
            }
            let mut r = b.where_now();
            b.note_dialog(&mut r);
            Ok(r)
        }
        "browser.scroll" => {
            b.follow_visible_tab()?;
            let js = "const a = arguments[0]; const se = document.scrollingElement || document.documentElement;\n\
                      if (a.to === 'top') window.scrollTo(0, 0);\n\
                      else if (a.to === 'bottom') window.scrollTo(0, se.scrollHeight);\n\
                      else if (a.el) a.el.scrollIntoView({block: 'center'});\n\
                      else window.scrollBy(0, a.dy || 0);\n\
                      return {y: Math.round(window.scrollY), height: se.scrollHeight, viewport: window.innerHeight};";
            let mut args = Json::obj();
            if let Some(to) = a.str_arg("to") {
                if to != "top" && to != "bottom" {
                    return Err("\"to\" is top or bottom".into());
                }
                args.set("to", to);
            } else if let Some(n) = a.num_arg("n") {
                let e = b.elem(n as i64)?;
                args.set("el", element_ref(&e.id));
            } else {
                let dy = a.num_arg("dy").ok_or("browser.scroll needs \"dy\" (pixels, + is down) or \"to\" (top/bottom)")?;
                args.set("dy", dy);
            }
            let v = b.script(js, vec![args], 15).map_err(err)?;
            Ok(Json::obj()
                .with("y", v.get("y").cloned().unwrap_or(Json::Null))
                .with("height", v.get("height").cloned().unwrap_or(Json::Null))
                .with("viewport", v.get("viewport").cloned().unwrap_or(Json::Null)))
        }
        "browser.tabs" => {
            b.follow_visible_tab()?;
            let current = b.handle.clone();
            let handles = b.handles()?;
            let mut tabs = Vec::new();
            for (i, h) in handles.iter().enumerate() {
                if b.switch(h, false).is_err() {
                    continue;
                }
                let w = b.where_now();
                tabs.push(
                    Json::obj()
                        .with("n", i + 1)
                        .with("title", w.get("title").cloned().unwrap_or(Json::Null))
                        .with("url", w.get("url").cloned().unwrap_or(Json::Null))
                        .with("active", *h == current),
                );
            }
            let _ = b.switch(&current, false);
            Ok(Json::obj().with("tabs", Json::Arr(tabs)))
        }
        "browser.tab" | "browser.close_tab" => {
            let n = n_arg(a)?;
            let handles = b.handles()?;
            if n < 1 || n as usize > handles.len() {
                return Err(format!("there is no tab {n}; there are {}", handles.len()));
            }
            let h = handles[n as usize - 1].clone();
            if op == "browser.tab" {
                b.switch(&h, true).map_err(err)?;
                b.forget();
                return Ok(b.where_now());
            }
            if handles.len() == 1 {
                return Err("that is the last tab; open another one first (closing it would close Firefox)".into());
            }
            b.switch(&h, false).map_err(err)?;
            let left = b.cmd("WebDriver:CloseWindow", Json::obj(), 15).map_err(err)?;
            let left: Vec<String> = left
                .as_arr()
                .map(|a| a.iter().filter_map(|h| h.as_str().map(|s| s.to_string())).collect())
                .unwrap_or_default();
            b.forget();
            if let Some(first) = left.first() {
                b.handle = first.clone();
                let _ = b.switch(first, false);
            }
            b.follow_visible_tab()?;
            let mut r = b.where_now();
            r.set("tabs_left", left.len());
            Ok(r)
        }
        _ => Err(format!("unknown op \"{op}\"")),
    }
}

fn neterror_reason(msg: &str) -> String {
    // "Reached error page: about:neterror?e=dnsNotFound&u=https%3A//x/&c=..."
    if let Some(i) = msg.find("e=") {
        let code: String = msg[i + 2..].chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
        let plain = match code.as_str() {
            "dnsNotFound" => "the server name was not found",
            "connectionFailure" => "the connection was refused",
            "netTimeout" => "the connection timed out",
            "proxyConnectFailure" => "the agent's web proxy refused the connection",
            "proxyResolveFailure" => "the web proxy could not be reached",
            "nssFailure2" | "nssBadCert" => "a secure connection could not be made",
            "netOffline" => "the browser is offline",
            "unknownProtocolFound" => "that kind of address is not supported",
            "malformedURI" => "the address is not valid",
            "blockedByPolicy" => "blocked by policy",
            _ => "",
        };
        if !code.is_empty() {
            return if plain.is_empty() { code } else { format!("{plain} ({code})") };
        }
    }
    msg.lines().next().unwrap_or(msg).to_string()
}

fn type_into(b: &mut Browser, a: &Json) -> Result<Json, String> {
    let n = n_arg(a)?;
    let text = a.str_arg("text").ok_or("browser.type needs \"text\"")?.to_string();
    let submit = a.bool_arg("submit").unwrap_or(false);
    let clear = a.bool_arg("clear").unwrap_or(true);
    b.follow_visible_tab()?;
    let e = b.elem(n)?;
    if e.kind != "field" {
        return Err(format!("element {n} is a {}, not a field; use browser.click", e.kind));
    }
    let er = element_ref(&e.id);
    let mut via = "keys";
    match e.ftype.as_str() {
        "select" | "multiselect" => {
            let js = "const s = arguments[0], want = String(arguments[1]).trim().toLowerCase();\n\
                      let hit = null;\n\
                      for (const o of s.options) { if (o.text.trim().toLowerCase() === want || o.value.toLowerCase() === want) { hit = o; break; } }\n\
                      if (!hit) for (const o of s.options) { if (o.text.trim().toLowerCase().includes(want)) { hit = o; break; } }\n\
                      if (!hit) return null;\n\
                      s.value = hit.value; hit.selected = true;\n\
                      s.dispatchEvent(new Event('input', {bubbles: true}));\n\
                      s.dispatchEvent(new Event('change', {bubbles: true}));\n\
                      return hit.text;";
            let v = b.script(js, vec![er.clone(), Json::from(text.clone())], 15).map_err(err)?;
            if v.is_null() {
                return Err(format!("element {n} has no option matching \"{text}\""));
            }
            via = "select";
        }
        "checkbox" | "radio" => {
            let want = matches!(text.trim().to_ascii_lowercase().as_str(), "true" | "on" | "yes" | "checked" | "1" | "x");
            let is = b
                .script("return !!arguments[0].checked", vec![er.clone()], 10)
                .map_err(err)?
                .as_bool()
                .unwrap_or(false);
            if is != want {
                if let Err(x) = b.cmd("WebDriver:ElementClick", Json::obj().with("id", e.id.clone()), 30) {
                    if x.error == "element click intercepted" || x.error == "element not interactable" {
                        b.script("arguments[0].click()", vec![er.clone()], 10).map_err(err)?;
                    } else {
                        return Err(err(x));
                    }
                }
            }
            via = "click";
        }
        _ => {
            if clear {
                let _ = b.cmd("WebDriver:ElementClear", Json::obj().with("id", e.id.clone()), 15);
            }
            match b.cmd("WebDriver:ElementSendKeys", Json::obj().with("id", e.id.clone()).with("text", text.clone()), 30) {
                Ok(_) => {}
                Err(x) if x.error == "element not interactable" || x.error == "element click intercepted" => {
                    let js = "const e = arguments[0], t = arguments[1], clear = arguments[2];\n\
                              e.focus();\n\
                              if (e.isContentEditable && !('value' in e)) { if (clear) e.textContent = ''; e.textContent += t; }\n\
                              else { const proto = Object.getPrototypeOf(e); const d = Object.getOwnPropertyDescriptor(proto, 'value');\n\
                                     const v = (clear ? '' : e.value) + t; if (d && d.set) d.set.call(e, v); else e.value = v; }\n\
                              e.dispatchEvent(new Event('input', {bubbles: true}));\n\
                              e.dispatchEvent(new Event('change', {bubbles: true}));\n\
                              return true;";
                    b.script(js, vec![er.clone(), Json::from(text.clone()), Json::Bool(clear)], 15).map_err(err)?;
                    via = "script";
                }
                Err(x) => return Err(err(x)),
            }
        }
    }
    let before = b.handle.clone();
    if submit {
        // Enter in the field, the way a person submits a form.
        let enter = Json::obj().with("id", e.id.clone()).with("text", "\u{E007}");
        if b.cmd("WebDriver:ElementSendKeys", enter, 60).is_err() {
            b.script(
                "const e = arguments[0]; if (e.form) { if (e.form.requestSubmit) e.form.requestSubmit(); else e.form.submit(); } return true;",
                vec![er.clone()],
                30,
            )
            .map_err(err)?;
        }
        b.settle();
        b.follow_visible_tab()?;
    }
    let mut r = b.where_now();
    if !submit {
        if let Ok(v) = b.script(
            "const e = arguments[0]; if (e.type === 'password') return '(hidden)'; return ('value' in e) ? String(e.value) : e.innerText;",
            vec![er],
            10,
        ) {
            r.set("value", v);
        }
    }
    if b.handle != before {
        r.set("new_tab", true);
    }
    if via == "script" {
        r.set("via", via);
    }
    b.note_dialog(&mut r);
    Ok(r)
}

fn char_slice(s: &str, start: usize, max: usize) -> (String, usize) {
    let total = s.chars().count();
    let st = start.min(total);
    (s.chars().skip(st).take(max).collect(), total)
}

fn read(b: &mut Browser, ctx: &Ctx, a: &Json) -> Result<Json, String> {
    let max_chars = a.num_arg("max_chars").map(|n| n as usize).unwrap_or(20000).clamp(200, 400_000);
    let start = a.num_arg("start").map(|n| n.max(0.0) as usize).unwrap_or(0);
    let scope = match a.str_arg("scope") {
        Some("page") => "page",
        _ => "auto",
    };
    b.follow_visible_tab()?;
    let opts = Json::obj().with("max_items", MAX_ITEMS).with("scope", scope);
    let v = match b.script(READ_JS, vec![opts.clone()], 40) {
        Ok(v) => v,
        Err(e) if e.error == "javascript error" && e.message.contains("sandbox") => {
            // Fallback for an engine without named sandboxes.
            let p = Json::obj().with("script", READ_JS).with("args", Json::Arr(vec![opts]));
            b.cmd("WebDriver:ExecuteScript", p, 40).map(|v| v.get("value").cloned().unwrap_or(v)).map_err(err)?
        }
        Err(e) => return Err(err(e)),
    };
    let title = v.str_arg("title").unwrap_or("").to_string();
    let url = v.str_arg("url").unwrap_or("").to_string();
    let full_text = v.str_arg("text").unwrap_or("").to_string();
    let items = v.get("items").and_then(|x| x.as_arr()).cloned().unwrap_or_default();

    // Remember every element, listed or not: a marker in the text can be
    // acted on even when the list had to be cut short.
    b.forget();
    let mut links = Vec::new();
    let mut fields = Vec::new();
    let mut buttons = Vec::new();
    for (i, it) in items.iter().enumerate() {
        let n = i + 1;
        let kind = it.str_arg("kind").unwrap_or("").to_string();
        let id = it.get("el").and_then(element_id).unwrap_or_default();
        let ftype = it.str_arg("ftype").unwrap_or("").to_string();
        b.elems.push(Elem { kind: kind.clone(), ftype: ftype.clone(), id });
        let mut o = Json::obj().with("n", n);
        match kind.as_str() {
            "link" => {
                o.set("text", it.str_arg("text").unwrap_or(""));
                let href = it.str_arg("href").unwrap_or("");
                let href = if href.chars().count() > 300 { format!("{}\u{2026}", href.chars().take(299).collect::<String>()) } else { href.to_string() };
                o.set("href", href);
                if it.get("disabled").is_some() {
                    o.set("disabled", true);
                }
                links.push(o);
            }
            "field" => {
                o.set("kind", ftype);
                o.set("label", it.str_arg("label").unwrap_or(""));
                o.set("value", it.get("value").cloned().unwrap_or(Json::from("")));
                if let Some(opts) = it.get("options") {
                    o.set("options", opts.clone());
                }
                for k in ["disabled", "required"] {
                    if it.get(k).is_some() {
                        o.set(k, true);
                    }
                }
                fields.push(o);
            }
            _ => {
                o.set("text", it.str_arg("text").unwrap_or(""));
                if let Some(s) = it.get("state") {
                    o.set("state", s.clone());
                }
                if it.get("disabled").is_some() {
                    o.set("disabled", true);
                }
                buttons.push(o);
            }
        }
    }
    b.read_done = true;
    let (links_total, fields_total, buttons_total) = (links.len(), fields.len(), buttons.len());

    // Fit: text first (up to max_chars), then fields, buttons and links in
    // the space that leaves in one reply.
    let budget = ctx.budget().min(max_chars * 3 + 64 * 1024);
    let mut text_max = max_chars;
    for _ in 0..12 {
        let (text, total) = char_slice(&full_text, start, text_max);
        let shown_end = start.min(total) + text.chars().count();
        let mut used = str_json_len(&text) + title.len() + url.len() + 600;
        let take = |list: &Vec<Json>, cap: usize, used: &mut usize| -> Vec<Json> {
            let mut out = Vec::new();
            for o in list.iter().take(cap) {
                let l = o.to_string().len() + 1;
                if *used + l > budget {
                    break;
                }
                *used += l;
                out.push(o.clone());
            }
            out
        };
        let f = take(&fields, 300, &mut used);
        let bt = take(&buttons, 400, &mut used);
        let l = take(&links, 1500, &mut used);
        let r = Json::obj()
            .with("url", url.clone())
            .with("title", title.clone())
            .with("text", text)
            .with("text_start", start.min(total))
            .with("text_total", total)
            .with("more_text", shown_end < total)
            .with("scope", v.get("scope").cloned().unwrap_or(Json::Null))
            .with("links", Json::Arr(l.clone()))
            .with("fields", Json::Arr(f.clone()))
            .with("buttons", Json::Arr(bt.clone()))
            .with(
                "counts",
                Json::obj()
                    .with("links", links_total)
                    .with("fields", fields_total)
                    .with("buttons", buttons_total)
                    .with("listed_links", l.len())
                    .with("listed_fields", f.len())
                    .with("listed_buttons", bt.len())
                    .with("capped", items.len() >= MAX_ITEMS),
            )
            .with("scroll", v.get("scroll").cloned().unwrap_or(Json::Null))
            .with("frames", v.get("frames").cloned().unwrap_or(Json::from(0)));
        if r.to_string().len() + 64 <= ctx.budget() || text_max <= 200 {
            return Ok(r);
        }
        text_max = text_max * 3 / 4;
    }
    Err("the page did not fit in one reply even when cut down; use max_chars".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_normalized() {
        assert_eq!(normalize_url("example.com").unwrap(), "https://example.com");
        assert_eq!(normalize_url("  https://x.org/a  ").unwrap(), "https://x.org/a");
        assert_eq!(normalize_url("localhost:8000/x").unwrap(), "http://localhost:8000/x");
        assert_eq!(normalize_url("127.0.0.1:9/").unwrap(), "http://127.0.0.1:9/");
        assert_eq!(normalize_url("about:blank").unwrap(), "about:blank");
        assert!(normalize_url("cats and dogs").is_err());
        assert!(normalize_url("javascript:alert(1)").is_err());
        assert!(normalize_url("").is_err());
    }

    #[test]
    fn terms_of_use_acceptance_is_read_from_prefs() {
        assert!(!terms_accepted(""));
        assert!(!terms_accepted("user_pref(\"termsofuse.bypassNotification\", true);\n"));
        assert!(!terms_accepted("user_pref(\"termsofuse.acceptedVersion\", 2);\n"));
        assert!(terms_accepted("user_pref(\"browser.x\", 1);\nuser_pref(\"termsofuse.acceptedVersion\", 4);\n"));
        assert!(!terms_accepted(
            "user_pref(\"termsofuse.acceptedVersion\", 4);\nuser_pref(\"termsofuse.minimumVersion\", 5);\n"
        ));
    }

    #[test]
    fn neterror_codes_become_plain_words() {
        let m = "Reached error page: about:neterror?e=dnsNotFound&u=https%3A//nope.invalid/&c=UTF-8";
        assert_eq!(neterror_reason(m), "the server name was not found (dnsNotFound)");
        assert_eq!(neterror_reason("something else"), "something else");
    }

    #[test]
    fn char_slices_count_characters() {
        assert_eq!(char_slice("héllo wörld", 2, 3), ("llo".to_string(), 11));
        assert_eq!(char_slice("abc", 10, 3), (String::new(), 3));
    }
}
