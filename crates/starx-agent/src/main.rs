//! starx-agent: the Starx Lite guest agent.
//!
//! It owns the Orbit link (`/dev/hvc0`, contract section 3): answers the
//! host's requests (run commands as the `orbit` user, read and write files,
//! drive the desktop and Firefox) and carries the guest's web traffic -- an
//! HTTP proxy on 127.0.0.1:3128 whose every upstream connection is a channel
//! on the link, because the guest has no network card.

mod b64;
mod browser;
mod frame;
mod json;
mod link;
mod marionette;
mod ops;
mod proxy;
mod selftest;
mod sys;
mod ui;
mod users;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub struct Config {
    pub proxy_port: u16,
    pub marionette_port: u16,
    pub firefox: Option<String>,
    /// The proxy reaches loopback addresses only (tests): `--offline`,
    /// STARX_AGENT_OFFLINE=1, or `starx.offline=1` on the kernel command line.
    pub offline: bool,
    /// Only the web proxy runs: every control operation (exec, files, screen, input) is refused with an error. Starx Full runs this
    /// way: the host gives it web access and must not have control of it. `--proxy-only`, STARX_AGENT_PROXY_ONLY=1, or
    /// `starx.proxyonly=1` on the kernel command line.
    pub proxy_only: bool,
}

/// `starx.offline=1` (or `starx.offline`) on the kernel command line.
pub fn offline_from_cmdline() -> bool {
    std::fs::read_to_string("/proc/cmdline")
        .map(|c| c.split_whitespace().any(|w| w == "starx.offline" || w == "starx.offline=1"))
        .unwrap_or(false)
}

/// `starx.proxyonly=1` (or `starx.proxyonly`) on the kernel command line.
pub fn proxy_only_from_cmdline() -> bool {
    std::fs::read_to_string("/proc/cmdline")
        .map(|c| c.split_whitespace().any(|w| w == "starx.proxyonly" || w == "starx.proxyonly=1"))
        .unwrap_or(false)
}

pub struct Ctx {
    pub ident: users::Identity,
    pub cfg: Config,
    /// The host said it can reassemble replies split over several frames.
    pub msgpart: AtomicBool,
    pub browser: browser::Shared,
}

impl Ctx {
    /// The largest reply (serialized JSON) an op may produce right now.
    pub fn budget(&self) -> usize {
        if self.msgpart.load(Ordering::Relaxed) {
            8 * 1024 * 1024
        } else {
            frame::MAX_PAYLOAD - 160
        }
    }
}

/// STARX_AGENT_DEBUG=1: also log every Firefox command with its timing.
pub fn debug() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("STARX_AGENT_DEBUG").map(|v| v != "0").unwrap_or(false))
}

/// One short line on stderr. A line identical to the previous one within a
/// minute is counted instead of repeated (Firefox retrying a refused host
/// every few seconds would otherwise fill the journal).
pub fn log(msg: &str) {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static LAST: Mutex<Option<(String, Instant, u32)>> = Mutex::new(None);
    let mut g = LAST.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((last, at, n)) = g.as_mut() {
        if last == msg && at.elapsed() < Duration::from_secs(60) {
            *n += 1;
            return;
        }
        if *n > 0 {
            eprintln!("starx-agent: (previous line repeated {n} more times)");
        }
    }
    eprintln!("starx-agent: {msg}");
    *g = Some((msg.to_string(), Instant::now(), 0));
}

const USAGE: &str = "\
starx-agent - the Starx Lite guest agent (Orbit link, ops, web proxy)

usage:
  starx-agent [options]          run the agent (normally as root, at boot)
  starx-agent firefox [URL]      start Firefox the agent's way (remote control
                                 on, the agent's profile and proxy) - for the
                                 desktop's Firefox launcher
  starx-agent selftest           check that requests really run as the user
  starx-agent --version

options:
  --link PATH            the Orbit link device (default /dev/hvc0)
  --stdio                frames on stdin/stdout instead (tests)
  --tcp PORT             wait for the host end on 127.0.0.1:PORT (tests)
  --proxy-port N         web proxy port on 127.0.0.1 (default 3128, 0 = off)
  --marionette-port N    Firefox remote control port (default 2828)
  --firefox PATH         the Firefox binary (default /opt/firefox/firefox)
  --user NAME            who requests run as (default orbit; only used when
                         the agent runs as root - it never runs them as root)
  --offline              the proxy reaches loopback addresses only (tests;
                         also STARX_AGENT_OFFLINE=1 or starx.offline=1 on the
                         kernel command line)
  --proxy-only           only the web proxy runs: every control operation is
                         refused (Starx Full; also STARX_AGENT_PROXY_ONLY=1 or
                         starx.proxyonly=1 on the kernel command line)
";

fn main() {
    // Freshly created files: owner read/write, others read.
    sys::set_umask(0o022);
    let args: Vec<String> = std::env::args().collect();
    if sys::pid() == 1 {
        selftest::init_main();
    }
    let mut mode = link::LinkMode::Device("/dev/hvc0".into());
    let mut cfg = Config {
        proxy_port: 3128,
        marionette_port: 2828,
        firefox: None,
        offline: offline_from_cmdline() || std::env::var("STARX_AGENT_OFFLINE").map(|v| v != "0").unwrap_or(false),
        proxy_only: proxy_only_from_cmdline() || std::env::var("STARX_AGENT_PROXY_ONLY").map(|v| v != "0").unwrap_or(false),
    };
    let mut user = "orbit".to_string();
    let mut sub: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();
    let mut i = 1;
    let need = |i: usize| -> String {
        args.get(i + 1).cloned().unwrap_or_else(|| {
            eprintln!("{} needs a value\n\n{USAGE}", args[i]);
            std::process::exit(2);
        })
    };
    let port = |s: String, what: &str| -> u16 {
        s.parse().unwrap_or_else(|_| {
            eprintln!("{what}: not a port number: {s}");
            std::process::exit(2);
        })
    };
    while i < args.len() {
        match args[i].as_str() {
            "--link" => {
                mode = link::LinkMode::Device(need(i));
                i += 1;
            }
            "--stdio" => mode = link::LinkMode::Stdio,
            "--offline" => cfg.offline = true,
            "--proxy-only" => cfg.proxy_only = true,
            "--tcp" => {
                mode = link::LinkMode::Tcp(port(need(i), "--tcp"));
                i += 1;
            }
            "--proxy-port" => {
                cfg.proxy_port = port(need(i), "--proxy-port");
                i += 1;
            }
            "--marionette-port" => {
                cfg.marionette_port = port(need(i), "--marionette-port");
                i += 1;
            }
            "--firefox" => {
                cfg.firefox = Some(need(i));
                i += 1;
            }
            "--user" => {
                user = need(i);
                i += 1;
            }
            "--version" | "-V" => {
                println!("starx-agent {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--help" | "-h" => {
                print!("{USAGE}");
                return;
            }
            a if sub.is_none() && !a.starts_with('-') => sub = Some(a.to_string()),
            a if sub.is_some() => rest.push(a.to_string()),
            a => {
                eprintln!("unknown option {a}\n\n{USAGE}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    if let Ok(f) = std::env::var("STARX_FIREFOX") {
        cfg.firefox.get_or_insert(f);
    }

    // A missing user does not stop the agent: the link and the proxy are
    // useful on their own, and a broken image should still be reachable.
    // Running and file requests are refused instead (never done as root).
    let ident = users::Identity::resolve(&user);
    if let Err(e) = ident.usable() {
        log(&format!("WARNING: {e}; exec and file requests will be refused"));
    }
    let ctx = Arc::new(Ctx { ident, cfg, msgpart: AtomicBool::new(false), browser: browser::new_shared() });

    match sub.as_deref() {
        None => {}
        Some("firefox") => {
            let Some(s) = ui::session() else {
                eprintln!("the Starx desktop is not running");
                std::process::exit(1);
            };
            match browser::launch_firefox(&ctx, &s, rest.first().map(|s| s.as_str())) {
                Ok((pid, already)) => {
                    if already {
                        println!("Firefox is already running (pid {pid})");
                    } else {
                        println!("started Firefox (pid {pid})");
                    }
                    return;
                }
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        Some("selftest") => std::process::exit(selftest::run(&ctx)),
        Some(other) => {
            eprintln!("unknown command {other}\n\n{USAGE}");
            std::process::exit(2);
        }
    }

    log(&format!(
        "starx-agent {} starting; requests run as {}{}{}",
        env!("CARGO_PKG_VERSION"),
        ctx.ident.name(),
        if ctx.cfg.offline { "; OFFLINE: the proxy reaches loopback addresses only" } else { "" },
        if ctx.cfg.proxy_only { "; PROXY ONLY: control operations are refused" } else { "" }
    ));
    if sys::is_root() {
        match sys::loopback_up() {
            Ok(true) => log("brought the loopback interface (127.0.0.1) up"),
            Ok(false) => {}
            Err(e) => log(&format!("could not check the loopback interface: {e}")),
        }
    }
    let proxy_port = ctx.cfg.proxy_port;
    let reactor = match link::Reactor::new(ctx, mode, proxy_port) {
        Ok(r) => r,
        Err(e) => {
            log(&e);
            std::process::exit(1);
        }
    };
    reactor.run();
}
