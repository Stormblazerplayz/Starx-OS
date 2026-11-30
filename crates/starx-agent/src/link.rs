//! The event loop: one thread that owns the Orbit link, the web proxy's
//! sockets and every channel, driven by poll(2).
//!
//! Requests (MSG frames with an `op`) are handed to short-lived worker
//! threads so a slow `exec` or a page load never stalls the proxy; their
//! answers come back over a channel and a wake-up pipe. Everything that
//! touches the link's byte stream happens on this one thread, so frames from
//! different sources can never interleave.

use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crate::frame::{self, Decoder};
use crate::json::Json;
use crate::proxy::{self, Request};
use crate::sys::{self, PollFd, POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT};
use crate::Ctx;

pub const WINDOW: u32 = 256 * 1024;
/// Stop reading proxy clients while this much is already queued for the link.
const LINK_HIGH_WATER: usize = 1024 * 1024;
const MAX_CLIENTS: usize = 64;
const MAX_INFLIGHT: usize = 16;
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_MSG_ASSEMBLY: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug)]
pub enum LinkMode {
    Device(String),
    Stdio,
    Tcp(u16),
}

pub enum Outgoing {
    Reply(Json, Result<Json, String>),
}

/// What keeps the link's descriptors open (dropped = closed).
enum Keep {
    Device(#[allow(dead_code)] OwnedFd),
    Stdio,
    Tcp(#[allow(dead_code)] TcpStream),
}

struct LinkIo {
    rfd: i32,
    wfd: i32,
    keep: Keep,
}

#[derive(PartialEq, Debug)]
enum State {
    Head,
    Opening,
    Open,
}

struct Client {
    sock: TcpStream,
    chan: u32,
    state: State,
    /// Plain http: the response head still has to be rewritten.
    http: bool,
    resp_done: bool,
    resp_buf: Vec<u8>,
    since: Instant,
    head: Vec<u8>,
    to_host: Vec<u8>,
    send_credit: u32,
    to_client: Vec<u8>,
    to_client_pos: usize,
    uncredited: u32,
    client_eof: bool,
    eof_sent: bool,
    host_eof: bool,
    shut_wr: bool,
    close_after_flush: bool,
    /// The socket reported a full hang-up: it is no longer polled.
    hup: bool,
    target: String,
}

impl Client {
    fn new(sock: TcpStream) -> Client {
        Client {
            sock,
            chan: 0,
            state: State::Head,
            http: false,
            resp_done: true,
            resp_buf: Vec::new(),
            since: Instant::now(),
            head: Vec::new(),
            to_host: Vec::new(),
            send_credit: WINDOW,
            to_client: Vec::new(),
            to_client_pos: 0,
            uncredited: 0,
            client_eof: false,
            eof_sent: false,
            host_eof: false,
            shut_wr: false,
            close_after_flush: false,
            hup: false,
            target: String::new(),
        }
    }

    fn pending_out(&self) -> usize {
        self.to_client.len() - self.to_client_pos
    }

    fn queue_to_client(&mut self, data: &[u8]) {
        if self.to_client_pos == self.to_client.len() {
            self.to_client.clear();
            self.to_client_pos = 0;
        }
        self.to_client.extend_from_slice(data);
    }

    /// Host bytes for the browser; plain-http responses get their head fixed.
    fn take_from_host(&mut self, data: &[u8]) {
        if !self.http || self.resp_done {
            self.queue_to_client(data);
            return;
        }
        self.resp_buf.extend_from_slice(data);
        loop {
            match proxy::head_end(&self.resp_buf) {
                Some(end) => {
                    let code = proxy::status_code(&self.resp_buf[..end]);
                    if matches!(code, Some(c) if (100..200).contains(&c) && c != 101) {
                        // Interim response (100 Continue): pass it on as-is
                        // and keep looking for the real one.
                        let interim: Vec<u8> = self.resp_buf.drain(..end).collect();
                        self.queue_to_client(&interim);
                        continue;
                    }
                    let fixed = proxy::rewrite_response_head(&self.resp_buf[..end]);
                    let rest = self.resp_buf.split_off(end);
                    self.queue_to_client(&fixed);
                    self.queue_to_client(&rest);
                    self.resp_buf = Vec::new();
                    self.resp_done = true;
                    return;
                }
                None if self.resp_buf.len() > 64 * 1024 => {
                    // Not HTTP after all, or a giant head: stop interfering.
                    let all = std::mem::take(&mut self.resp_buf);
                    self.queue_to_client(&all);
                    self.resp_done = true;
                    return;
                }
                None => return,
            }
        }
    }

    fn flush_resp_buf(&mut self) {
        if !self.resp_buf.is_empty() {
            let all = std::mem::take(&mut self.resp_buf);
            self.queue_to_client(&all);
        }
        self.resp_done = true;
    }
}

/// `127.0.0.1:port`, `localhost:port`, `[::1]:port`.
pub fn is_loopback_target(target: &str) -> bool {
    let host = target.rsplit_once(':').map(|(h, _)| h).unwrap_or(target);
    host == "localhost" || host == "[::1]" || host.starts_with("127.")
}

/// Starx Full's proxy carries web traffic only (`--proxy-only`): the port has to be 80 or 443.
pub fn is_web_port(target: &str) -> bool {
    matches!(target.rsplit_once(':').map(|(_, p)| p), Some("80") | Some("443"))
}

fn bind_proxy(port: u16, say_failure: bool) -> Option<TcpListener> {
    match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => {
            let _ = l.set_nonblocking(true);
            crate::log(&format!("web proxy on 127.0.0.1:{port}"));
            Some(l)
        }
        Err(e) => {
            if say_failure {
                crate::log(&format!("web proxy cannot listen on 127.0.0.1:{port} yet ({e}); retrying every 2 s"));
            }
            None
        }
    }
}

#[derive(Clone, Copy)]
enum Tag {
    Link,
    LinkListener,
    ProxyListener,
    Wake,
    Client(usize),
}

pub struct Reactor {
    ctx: Arc<Ctx>,
    mode: LinkMode,
    link: Option<LinkIo>,
    link_listener: Option<TcpListener>,
    next_link_try: Instant,
    link_fail_logged: bool,
    out: Vec<u8>,
    out_pos: usize,
    dec: Decoder,
    parts: Vec<u8>,
    proxy: Option<TcpListener>,
    clients: Vec<Option<Client>>,
    by_chan: HashMap<u32, usize>,
    next_chan: u32,
    recently_closed: VecDeque<u32>,
    tx: mpsc::Sender<Outgoing>,
    rx: mpsc::Receiver<Outgoing>,
    wake_r: i32,
    wake_w: i32,
    inflight: Arc<AtomicUsize>,
    skipped_reported: u64,
    seen_targets: HashMap<String, Instant>,
}

impl Reactor {
    pub fn new(ctx: Arc<Ctx>, mode: LinkMode, proxy_port: u16) -> Result<Reactor, String> {
        let (tx, rx) = mpsc::channel();
        let (wake_r, wake_w) = sys::pipe().map_err(|e| format!("pipe: {e}"))?;
        let proxy = if proxy_port != 0 { bind_proxy(proxy_port, true) } else { None };
        let link_listener = match &mode {
            LinkMode::Tcp(port) => {
                let l = TcpListener::bind(("127.0.0.1", *port)).map_err(|e| format!("link listen on {port}: {e}"))?;
                let _ = l.set_nonblocking(true);
                crate::log(&format!("waiting for the host end on tcp 127.0.0.1:{port}"));
                Some(l)
            }
            _ => None,
        };
        Ok(Reactor {
            ctx,
            mode,
            link: None,
            link_listener,
            next_link_try: Instant::now(),
            link_fail_logged: false,
            out: Vec::new(),
            out_pos: 0,
            dec: Decoder::new(),
            parts: Vec::new(),
            proxy,
            clients: Vec::new(),
            by_chan: HashMap::new(),
            next_chan: 1,
            recently_closed: VecDeque::new(),
            tx,
            rx,
            wake_r,
            wake_w,
            inflight: Arc::new(AtomicUsize::new(0)),
            skipped_reported: 0,
            seen_targets: HashMap::new(),
        })
    }

    // ------------------------------------------------------------ link

    fn try_link_up(&mut self) {
        if self.link.is_some() || Instant::now() < self.next_link_try {
            return;
        }
        match self.mode.clone() {
            LinkMode::Stdio => {
                let _ = sys::set_nonblocking(0, true);
                let _ = sys::set_nonblocking(1, true);
                self.link = Some(LinkIo { rfd: 0, wfd: 1, keep: Keep::Stdio });
                self.link_came_up();
            }
            LinkMode::Device(path) => match sys::open_rw(&path) {
                Ok(fd) => {
                    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
                    match sys::make_raw(fd) {
                        Ok(true) => crate::log(&format!("Orbit link on {path} (raw mode)")),
                        Ok(false) => crate::log(&format!("Orbit link on {path} (not a terminal)")),
                        Err(e) => crate::log(&format!("Orbit link on {path}: could not set raw mode: {e}")),
                    }
                    self.link = Some(LinkIo { rfd: fd, wfd: fd, keep: Keep::Device(owned) });
                    self.link_fail_logged = false;
                    self.link_came_up();
                }
                Err(e) => {
                    if !self.link_fail_logged {
                        crate::log(&format!("cannot open the Orbit link {path}: {e}; retrying every 2 s"));
                        self.link_fail_logged = true;
                    }
                    self.next_link_try = Instant::now() + Duration::from_secs(2);
                }
            },
            LinkMode::Tcp(_) => {} // accepted from the listener
        }
    }

    fn link_came_up(&mut self) {
        self.dec = Decoder::new();
        self.parts.clear();
        self.out.clear();
        self.out_pos = 0;
        self.ctx.msgpart.store(false, Ordering::Relaxed);
        let hello = crate::ops::hello(&self.ctx);
        self.send_json(&hello);
    }

    fn link_down(&mut self, why: &str) {
        if self.link.is_none() {
            return;
        }
        crate::log(&format!("Orbit link down: {why}"));
        if let Some(l) = self.link.take() {
            if let Keep::Stdio = l.keep {
                crate::log("stdin closed; exiting");
                std::process::exit(0);
            }
        }
        self.out.clear();
        self.out_pos = 0;
        // Every channel lived on that link; their browsers have to retry.
        let slots: Vec<usize> = self.by_chan.values().copied().collect();
        for s in slots {
            self.drop_client(s, false);
        }
        self.next_link_try = Instant::now() + Duration::from_secs(1);
    }

    fn out_len(&self) -> usize {
        self.out.len() - self.out_pos
    }

    fn send_frame(&mut self, kind: u8, chan: u32, payload: &[u8]) {
        if self.link.is_none() {
            return;
        }
        if self.out_pos > 0 && self.out_pos == self.out.len() {
            self.out.clear();
            self.out_pos = 0;
        }
        frame::encode(kind, chan, payload, &mut self.out);
    }

    fn send_json(&mut self, v: &Json) {
        let text = v.to_string();
        let bytes = text.as_bytes();
        if bytes.len() <= frame::MAX_PAYLOAD {
            self.send_frame(frame::MSG, 0, bytes);
            return;
        }
        if self.ctx.msgpart.load(Ordering::Relaxed) {
            let mut chunks = bytes.chunks(frame::MAX_PAYLOAD).peekable();
            while let Some(c) = chunks.next() {
                let kind = if chunks.peek().is_some() { frame::MSGPART } else { frame::MSG };
                self.send_frame(kind, 0, c);
            }
            return;
        }
        // Too big and the host cannot reassemble: say so instead.
        let mut err = Json::obj();
        if let Some(id) = v.get("id") {
            err.set("id", id.clone());
        }
        err.set("ok", false);
        err.set(
            "error",
            format!(
                "reply was {} bytes, more than one Orbit link frame holds (65536); ask for less (max_bytes / max_chars / offset)",
                bytes.len()
            ),
        );
        let t = err.to_string();
        self.send_frame(frame::MSG, 0, t.as_bytes());
    }

    fn flush_link(&mut self) {
        let Some(l) = self.link.as_ref() else { return };
        let wfd = l.wfd;
        while self.out_pos < self.out.len() {
            let end = (self.out_pos + 256 * 1024).min(self.out.len());
            match sys::write_fd(wfd, &self.out[self.out_pos..end]) {
                Ok(0) => break,
                Ok(n) => self.out_pos += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => break,
                Err(e) => {
                    self.link_down(&format!("write: {e}"));
                    return;
                }
            }
        }
        if self.out_pos == self.out.len() {
            self.out.clear();
            self.out_pos = 0;
            if self.out.capacity() > 2 * 1024 * 1024 {
                self.out.shrink_to(64 * 1024);
            }
        }
    }

    fn read_link(&mut self) {
        let Some(l) = self.link.as_ref() else { return };
        let rfd = l.rfd;
        let mut buf = [0u8; 65536];
        // Bounded so one busy direction cannot starve everything else.
        for _ in 0..8 {
            match sys::read_fd(rfd, &mut buf) {
                Ok(0) => {
                    self.link_down("end of stream");
                    return;
                }
                Ok(n) => {
                    self.dec.feed(&buf[..n]);
                    while let Some(f) = self.dec.next() {
                        self.on_frame(f);
                        if self.link.is_none() {
                            return;
                        }
                    }
                    if self.dec.skipped > self.skipped_reported {
                        crate::log(&format!(
                            "Orbit link: skipped {} bytes that were not frames",
                            self.dec.skipped - self.skipped_reported
                        ));
                        self.skipped_reported = self.dec.skipped;
                    }
                    if n < buf.len() {
                        return;
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => return,
                Err(e) => {
                    self.link_down(&format!("read: {e}"));
                    return;
                }
            }
        }
    }

    // ------------------------------------------------------------ frames

    fn on_frame(&mut self, f: frame::Frame) {
        match f.kind {
            frame::MSGPART => {
                if self.parts.len() + f.payload.len() > MAX_MSG_ASSEMBLY {
                    crate::log("Orbit link: a split message grew past 16 MiB; dropped");
                    self.parts.clear();
                } else {
                    self.parts.extend_from_slice(&f.payload);
                }
            }
            frame::MSG => {
                if self.parts.is_empty() {
                    self.on_msg(&f.payload);
                } else {
                    let mut p = std::mem::take(&mut self.parts);
                    p.extend_from_slice(&f.payload);
                    // Pieces that do not make a message with this ending were
                    // probably junk taken for a frame while resyncing; the
                    // last frame may still be a whole message on its own.
                    if Json::parse_bytes(&p).is_err() && Json::parse_bytes(&f.payload).is_ok() {
                        crate::log("Orbit link: dropped split-message pieces that did not fit together");
                        self.on_msg(&f.payload);
                    } else {
                        self.on_msg(&p);
                    }
                }
            }
            frame::OPENED => self.on_opened(f.chan),
            frame::REFUSED => self.on_refused(f.chan, &String::from_utf8_lossy(&f.payload)),
            frame::DATA => self.on_data(f.chan, &f.payload),
            frame::EOF => self.on_eof(f.chan),
            frame::CLOSE => {
                if let Some(&slot) = self.by_chan.get(&f.chan) {
                    self.drop_client(slot, false);
                }
            }
            frame::CREDIT => {
                if f.payload.len() >= 4 {
                    let n = u32::from_le_bytes([f.payload[0], f.payload[1], f.payload[2], f.payload[3]]);
                    if let Some(&slot) = self.by_chan.get(&f.chan) {
                        if let Some(c) = self.clients[slot].as_mut() {
                            c.send_credit = c.send_credit.saturating_add(n).min(64 * 1024 * 1024);
                        }
                        self.pump_to_host(slot);
                    }
                }
            }
            frame::OPEN => {
                // Channels are opened by the guest only.
                self.send_frame(frame::CLOSE, f.chan, b"");
            }
            _ => {}
        }
    }

    fn on_msg(&mut self, payload: &[u8]) {
        let v = match Json::parse_bytes(payload) {
            Ok(v @ Json::Obj(_)) => v,
            Ok(_) => {
                let e = Json::obj().with("event", "error").with("error", "a message must be a JSON object");
                self.send_json(&e);
                return;
            }
            Err(e) => {
                let e = Json::obj().with("event", "error").with("error", format!("bad JSON: {e}"));
                self.send_json(&e);
                return;
            }
        };
        let id = v.get("id").cloned().unwrap_or(Json::Null);
        let Some(op) = v.str_arg("op").map(|s| s.to_string()) else {
            if v.get("event").is_some() || v.get("ok").is_some() {
                return; // the host's own events and replies need no answer
            }
            self.reply(id, Err("missing \"op\"".into()));
            return;
        };
        if op == "hello" {
            if let Some(Json::Arr(fs)) = v.get("features") {
                let mp = fs.iter().any(|f| f.as_str() == Some("msgpart"));
                self.ctx.msgpart.store(mp, Ordering::Relaxed);
            }
            let hello = crate::ops::hello(&self.ctx);
            self.send_json(&hello);
            if !id.is_null() {
                let mut r = hello.clone();
                if let Json::Obj(items) = &mut r {
                    items.retain(|(k, _)| k != "event");
                }
                self.reply(id, Ok(r));
            }
            return;
        }
        if self.ctx.cfg.proxy_only {
            // Starx Full: the host gives this machine the web and nothing else. Only the handshake above is answered.
            self.reply(id, Err(format!("{op} refused: this agent runs the web proxy only")));
            return;
        }
        if self.inflight.load(Ordering::SeqCst) >= MAX_INFLIGHT {
            self.reply(id, Err(format!("busy: {MAX_INFLIGHT} requests already running; try again shortly")));
            return;
        }
        self.inflight.fetch_add(1, Ordering::SeqCst);
        let ctx = self.ctx.clone();
        let tx = self.tx.clone();
        let wake = self.wake_w;
        let inflight = self.inflight.clone();
        let id2 = id.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("op-{op}"))
            .stack_size(1024 * 1024)
            .spawn(move || {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::ops::handle(&ctx, &op, &v)));
                let r = match r {
                    Ok(r) => r,
                    Err(p) => {
                        let what = p
                            .downcast_ref::<&str>()
                            .map(|s| s.to_string())
                            .or_else(|| p.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "unknown".into());
                        crate::log(&format!("op {op} panicked: {what}"));
                        Err(format!("internal error in {op}: {what}"))
                    }
                };
                inflight.fetch_sub(1, Ordering::SeqCst);
                let _ = tx.send(Outgoing::Reply(id2, r));
                let _ = sys::write_fd(wake, b"!");
            });
        if let Err(e) = spawned {
            self.inflight.fetch_sub(1, Ordering::SeqCst);
            self.reply(id, Err(format!("could not start a worker: {e}")));
        }
    }

    fn reply(&mut self, id: Json, r: Result<Json, String>) {
        let mut out = Json::obj().with("id", id);
        match r {
            Ok(Json::Obj(fields)) => {
                out.set("ok", true);
                for (k, v) in fields {
                    if k != "id" && k != "ok" {
                        out.set(&k, v);
                    }
                }
            }
            Ok(other) => {
                out.set("ok", true);
                if !other.is_null() {
                    out.set("result", other);
                }
            }
            Err(e) => {
                out.set("ok", false);
                out.set("error", e);
            }
        }
        self.send_json(&out);
    }

    fn drain_results(&mut self) {
        let mut b = [0u8; 256];
        while let Ok(n) = sys::read_fd(self.wake_r, &mut b) {
            if n < b.len() {
                break;
            }
        }
        while let Ok(Outgoing::Reply(id, r)) = self.rx.try_recv() {
            self.reply(id, r);
        }
    }

    // ------------------------------------------------------------ channels

    fn on_opened(&mut self, chan: u32) {
        let Some(&slot) = self.by_chan.get(&chan) else {
            self.answer_unknown(chan);
            return;
        };
        let Some(c) = self.clients[slot].as_mut() else { return };
        if c.state != State::Opening {
            return;
        }
        c.state = State::Open;
        if !c.http {
            c.queue_to_client(b"HTTP/1.1 200 Connection Established\r\n\r\n");
        }
        self.pump_to_host(slot);
        self.write_client(slot);
    }

    fn on_refused(&mut self, chan: u32, why: &str) {
        let Some(slot) = self.by_chan.remove(&chan) else { return };
        let Some(c) = self.clients[slot].as_mut() else { return };
        let why = if why.trim().is_empty() { "refused by the host" } else { why.trim() };
        crate::log(&format!("proxy: {} refused: {why}", c.target));
        c.chan = 0;
        let body = format!("could not reach {}: {why}", c.target);
        c.to_client.clear();
        c.to_client_pos = 0;
        c.queue_to_client(&proxy::error_response(502, "Bad Gateway", &body));
        c.close_after_flush = true;
        c.state = State::Head;
        self.write_client(slot);
    }

    fn on_data(&mut self, chan: u32, data: &[u8]) {
        let Some(&slot) = self.by_chan.get(&chan) else {
            self.answer_unknown(chan);
            return;
        };
        let Some(c) = self.clients[slot].as_mut() else { return };
        if c.host_eof {
            return;
        }
        c.uncredited = c.uncredited.saturating_add(data.len() as u32);
        c.take_from_host(data);
        // The host may not have more than one window in flight; a peer that
        // ignores that would make this buffer grow without bound.
        if c.pending_out() > 2 * WINDOW as usize + 128 * 1024 {
            crate::log(&format!("proxy: channel {chan} overran its credit; closing it"));
            self.drop_client(slot, true);
            return;
        }
        self.write_client(slot);
    }

    fn on_eof(&mut self, chan: u32) {
        let Some(&slot) = self.by_chan.get(&chan) else { return };
        if let Some(c) = self.clients[slot].as_mut() {
            c.host_eof = true;
            if c.http && !c.resp_done {
                c.flush_resp_buf();
            }
        }
        self.write_client(slot);
    }

    fn answer_unknown(&mut self, chan: u32) {
        if chan == 0 || self.recently_closed.contains(&chan) {
            return;
        }
        self.remember_closed(chan);
        self.send_frame(frame::CLOSE, chan, b"");
    }

    fn remember_closed(&mut self, chan: u32) {
        self.recently_closed.push_back(chan);
        while self.recently_closed.len() > 512 {
            self.recently_closed.pop_front();
        }
    }

    fn alloc_chan(&mut self) -> u32 {
        loop {
            let c = self.next_chan;
            self.next_chan = self.next_chan.wrapping_add(1).max(1);
            if !self.by_chan.contains_key(&c) {
                return c;
            }
        }
    }

    /// Forget a client. `tell_host`: send CLOSE for its channel (not when
    /// the host is the one who closed it).
    fn drop_client(&mut self, slot: usize, tell_host: bool) {
        let Some(mut c) = self.clients[slot].take() else { return };
        if c.chan != 0 {
            self.by_chan.remove(&c.chan);
            self.remember_closed(c.chan);
            if tell_host {
                self.send_frame(frame::CLOSE, c.chan, b"");
            }
        }
        // One last try at whatever was still queued for the browser.
        if c.pending_out() > 0 {
            let _ = c.sock.write(&c.to_client[c.to_client_pos..]);
        }
        let _ = c.sock.shutdown(Shutdown::Both);
    }

    fn pump_to_host(&mut self, slot: usize) {
        let link_up = self.link.is_some();
        let mut frames: Vec<(u8, Vec<u8>)> = Vec::new();
        let chan;
        {
            let Some(c) = self.clients[slot].as_mut() else { return };
            if c.state != State::Open || !link_up {
                return;
            }
            chan = c.chan;
            while !c.to_host.is_empty() && c.send_credit > 0 {
                let n = c.to_host.len().min(frame::MAX_PAYLOAD).min(c.send_credit as usize);
                let piece: Vec<u8> = c.to_host.drain(..n).collect();
                c.send_credit -= n as u32;
                frames.push((frame::DATA, piece));
            }
            if c.to_host.is_empty() && c.client_eof && !c.eof_sent {
                c.eof_sent = true;
                frames.push((frame::EOF, Vec::new()));
            }
            if c.to_host.capacity() > 128 * 1024 && c.to_host.is_empty() {
                c.to_host = Vec::new();
            }
        }
        for (k, p) in frames {
            self.send_frame(k, chan, &p);
        }
        self.maybe_finished(slot);
    }

    fn write_client(&mut self, slot: usize) {
        let mut credit: Option<(u32, u32)> = None;
        let mut fail = false;
        {
            let Some(c) = self.clients[slot].as_mut() else { return };
            while c.pending_out() > 0 {
                match c.sock.write(&c.to_client[c.to_client_pos..]) {
                    Ok(0) => {
                        fail = true;
                        break;
                    }
                    Ok(n) => c.to_client_pos += n,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => {
                        fail = true;
                        break;
                    }
                }
            }
            if !fail {
                let pending = c.pending_out() + c.resp_buf.len();
                if pending == 0 {
                    c.to_client.clear();
                    c.to_client_pos = 0;
                    if c.to_client.capacity() > 128 * 1024 {
                        c.to_client = Vec::new();
                    }
                }
                if c.chan != 0
                    && c.uncredited > 0
                    && (pending == 0 || (c.uncredited >= 64 * 1024 && pending < 128 * 1024))
                {
                    credit = Some((c.chan, c.uncredited));
                    c.uncredited = 0;
                }
                if pending == 0 && c.host_eof && !c.shut_wr {
                    let _ = c.sock.shutdown(Shutdown::Write);
                    c.shut_wr = true;
                    // From here the browser only has to close its side; if
                    // it never does, the idle check below collects it.
                    c.since = Instant::now();
                }
            }
        }
        if fail {
            self.drop_client(slot, true);
            return;
        }
        if let Some((chan, n)) = credit {
            self.send_frame(frame::CREDIT, chan, &n.to_le_bytes());
        }
        let close_now = self.clients[slot]
            .as_ref()
            .map(|c| c.close_after_flush && c.pending_out() == 0)
            .unwrap_or(false);
        if close_now {
            self.drop_client(slot, true);
            return;
        }
        self.maybe_finished(slot);
    }

    fn maybe_finished(&mut self, slot: usize) {
        let done = match self.clients[slot].as_ref() {
            // A socket that hung up completely cannot take an answer, so it
            // is finished as soon as its last bytes went to the host.
            Some(c) => {
                c.state == State::Open
                    && c.eof_sent
                    && (c.hup || (c.host_eof && c.shut_wr && c.pending_out() == 0))
            }
            None => false,
        };
        if done {
            self.drop_client(slot, true);
        }
    }

    fn accept_clients(&mut self) {
        loop {
            let Some(l) = self.proxy.as_ref() else { return };
            match l.accept() {
                Ok((sock, _)) => {
                    let _ = sock.set_nonblocking(true);
                    let _ = sock.set_nodelay(true);
                    let live = self.clients.iter().filter(|c| c.is_some()).count();
                    let mut c = Client::new(sock);
                    if live >= MAX_CLIENTS {
                        c.queue_to_client(&proxy::error_response(503, "Service Unavailable", "too many connections"));
                        c.close_after_flush = true;
                    }
                    let slot = match self.clients.iter().position(|c| c.is_none()) {
                        Some(i) => i,
                        None => {
                            self.clients.push(None);
                            self.clients.len() - 1
                        }
                    };
                    self.clients[slot] = Some(c);
                    if live >= MAX_CLIENTS {
                        self.write_client(slot);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    crate::log(&format!("proxy accept: {e}"));
                    return;
                }
            }
        }
    }

    fn read_client(&mut self, slot: usize) {
        let state = match self.clients[slot].as_ref() {
            Some(c) => (c.state == State::Head && !c.close_after_flush, c.state == State::Open),
            None => return,
        };
        if state.0 {
            self.read_head(slot);
        } else if state.1 {
            self.read_body(slot);
        }
    }

    fn read_head(&mut self, slot: usize) {
        let mut buf = [0u8; 8192];
        let parsed;
        {
            let Some(c) = self.clients[slot].as_mut() else { return };
            match c.sock.read(&mut buf) {
                Ok(0) => {
                    self.drop_client(slot, false);
                    return;
                }
                Ok(n) => c.head.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => return,
                Err(_) => {
                    self.drop_client(slot, false);
                    return;
                }
            }
            match proxy::head_end(&c.head) {
                Some(end) => {
                    let rest = c.head.split_off(end);
                    parsed = Some((proxy::parse_request(&c.head), rest));
                }
                None if c.head.len() > proxy::MAX_HEAD => {
                    c.queue_to_client(&proxy::error_response(431, "Request Header Fields Too Large", "request head too large"));
                    c.close_after_flush = true;
                    parsed = None;
                }
                None => return,
            }
        }
        let Some((req, rest)) = parsed else {
            self.write_client(slot);
            return;
        };
        let link_up = self.link.is_some();
        let channels = self.by_chan.len();
        let (target, first) = match req {
            Err((code, msg)) => {
                self.respond_and_close(slot, code, &msg);
                return;
            }
            Ok(Request::Local { path }) => {
                let body = format!(
                    "starx-agent web proxy. Orbit link {}; {} channel(s) open. (asked for {path})",
                    if link_up { "up" } else { "down" },
                    channels
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                if let Some(c) = self.clients[slot].as_mut() {
                    c.queue_to_client(resp.as_bytes());
                    c.close_after_flush = true;
                }
                self.write_client(slot);
                return;
            }
            Ok(Request::Connect { target }) => (target, None),
            Ok(Request::Http { target, head }) => (target, Some(head)),
        };
        if !link_up {
            self.respond_and_close(slot, 503, "the Orbit link to the host is down, so there is no internet right now");
            return;
        }
        if self.ctx.cfg.offline && !is_loopback_target(&target) {
            self.log_destination(&target, " - refused, offline mode");
            self.respond_and_close(slot, 502, &format!("offline mode: {target} is not reached (starx.offline)"));
            return;
        }
        if self.ctx.cfg.proxy_only && !is_web_port(&target) {
            self.log_destination(&target, " - refused, proxy-only mode carries web ports only");
            self.respond_and_close(slot, 403, &format!("proxy-only mode carries web ports (80 and 443) only: {target} is not reached"));
            return;
        }
        self.log_destination(&target, "");
        let chan = self.alloc_chan();
        {
            let Some(c) = self.clients[slot].as_mut() else { return };
            c.chan = chan;
            c.state = State::Opening;
            c.since = Instant::now();
            c.http = first.is_some();
            c.resp_done = !c.http;
            c.target = target.clone();
            if let Some(h) = first {
                c.to_host = h;
            }
            c.to_host.extend_from_slice(&rest);
            c.head = Vec::new();
        }
        self.by_chan.insert(chan, slot);
        self.send_frame(frame::OPEN, chan, target.as_bytes());
    }

    /// Say where the proxy goes: each place once per 10 minutes, so the log
    /// shows every destination without one line per connection.
    fn log_destination(&mut self, target: &str, extra: &str) {
        let now = Instant::now();
        if self.seen_targets.len() > 512 {
            self.seen_targets.clear();
        }
        let fresh = match self.seen_targets.get(target) {
            Some(t) => now.duration_since(*t) > Duration::from_secs(600),
            None => true,
        };
        if fresh {
            self.seen_targets.insert(target.to_string(), now);
            crate::log(&format!("proxy: {target}{extra}"));
        }
    }

    fn respond_and_close(&mut self, slot: usize, code: u16, msg: &str) {
        if let Some(c) = self.clients[slot].as_mut() {
            c.queue_to_client(&proxy::error_response(code, proxy::reason_for(code), msg));
            c.close_after_flush = true;
        }
        self.write_client(slot);
    }

    fn read_body(&mut self, slot: usize) {
        let mut buf = [0u8; 65536];
        {
            let Some(c) = self.clients[slot].as_mut() else { return };
            if c.client_eof || c.send_credit == 0 || !c.to_host.is_empty() {
                return;
            }
            let want = (c.send_credit as usize).min(buf.len());
            match c.sock.read(&mut buf[..want]) {
                Ok(0) => c.client_eof = true,
                Ok(n) => c.to_host.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => return,
                Err(_) => {
                    self.drop_client(slot, true);
                    return;
                }
            }
        }
        self.pump_to_host(slot);
    }

    /// The socket hung up completely (both directions). Whatever it had
    /// already sent is still taken, then it is treated as closed for reading
    /// and dropped from the poll set (a hung-up socket reports HUP forever).
    fn on_hangup(&mut self, slot: usize) {
        let open = matches!(self.clients[slot].as_ref().map(|c| &c.state), Some(State::Open));
        if !open {
            self.drop_client(slot, true);
            return;
        }
        {
            let Some(c) = self.clients[slot].as_mut() else { return };
            let mut buf = [0u8; 16384];
            while !c.client_eof && c.to_host.len() < 1024 * 1024 {
                match c.sock.read(&mut buf) {
                    Ok(0) => c.client_eof = true,
                    Ok(n) => c.to_host.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            c.client_eof = true;
            c.hup = true;
        }
        self.pump_to_host(slot);
        self.write_client(slot);
    }

    fn timeouts(&mut self) {
        let now = Instant::now();
        for slot in 0..self.clients.len() {
            let (expired_head, expired_open, idle_done) = match self.clients[slot].as_ref() {
                Some(c) => (
                    c.state == State::Head && !c.close_after_flush && now.duration_since(c.since) > HEAD_TIMEOUT,
                    c.state == State::Opening && now.duration_since(c.since) > OPEN_TIMEOUT,
                    c.state == State::Open && c.shut_wr && now.duration_since(c.since) > HEAD_TIMEOUT,
                ),
                None => continue,
            };
            if idle_done {
                self.drop_client(slot, true);
            } else if expired_head {
                self.drop_client(slot, false);
            } else if expired_open {
                let chan = self.clients[slot].as_ref().map(|c| c.chan).unwrap_or(0);
                if chan != 0 {
                    self.by_chan.remove(&chan);
                    self.remember_closed(chan);
                    self.send_frame(frame::CLOSE, chan, b"");
                }
                if let Some(c) = self.clients[slot].as_mut() {
                    c.chan = 0;
                    c.state = State::Head;
                }
                self.respond_and_close(slot, 504, "the host did not open the connection in 30 s");
            }
        }
    }

    // ------------------------------------------------------------ loop

    pub fn run(mut self) -> ! {
        let mut fds: Vec<PollFd> = Vec::with_capacity(64);
        let mut tags: Vec<Tag> = Vec::with_capacity(64);
        let mut last_tick = Instant::now();
        let mut proxy_retry = Instant::now();
        loop {
            self.try_link_up();
            if let (Some(l), None) = (self.link_listener.as_ref(), self.link.as_ref()) {
                if let Ok((s, _)) = l.accept() {
                    let _ = s.set_nonblocking(true);
                    let _ = s.set_nodelay(true);
                    let fd = s.as_raw_fd();
                    crate::log("host end connected over tcp");
                    self.link = Some(LinkIo { rfd: fd, wfd: fd, keep: Keep::Tcp(s) });
                    self.link_came_up();
                }
            }
            self.flush_link();

            fds.clear();
            tags.clear();
            if let Some(l) = self.link.as_ref() {
                if l.rfd == l.wfd {
                    let ev = POLLIN | if self.out_len() > 0 { POLLOUT } else { 0 };
                    fds.push(PollFd { fd: l.rfd, events: ev, revents: 0 });
                    tags.push(Tag::Link);
                } else {
                    fds.push(PollFd { fd: l.rfd, events: POLLIN, revents: 0 });
                    tags.push(Tag::Link);
                    if self.out_len() > 0 {
                        fds.push(PollFd { fd: l.wfd, events: POLLOUT, revents: 0 });
                        tags.push(Tag::Link);
                    }
                }
            } else if let Some(l) = self.link_listener.as_ref() {
                fds.push(PollFd { fd: l.as_raw_fd(), events: POLLIN, revents: 0 });
                tags.push(Tag::LinkListener);
            }
            if let Some(p) = self.proxy.as_ref() {
                fds.push(PollFd { fd: p.as_raw_fd(), events: POLLIN, revents: 0 });
                tags.push(Tag::ProxyListener);
            }
            fds.push(PollFd { fd: self.wake_r, events: POLLIN, revents: 0 });
            tags.push(Tag::Wake);
            let link_room = self.out_len() < LINK_HIGH_WATER;
            for (slot, c) in self.clients.iter().enumerate() {
                let Some(c) = c else { continue };
                if c.hup {
                    continue;
                }
                let mut ev = 0;
                match c.state {
                    State::Head if !c.close_after_flush => ev |= POLLIN,
                    State::Open if !c.client_eof && c.send_credit > 0 && c.to_host.is_empty() && link_room => {
                        ev |= POLLIN
                    }
                    _ => {}
                }
                if c.pending_out() > 0 {
                    ev |= POLLOUT;
                }
                fds.push(PollFd { fd: c.sock.as_raw_fd(), events: ev, revents: 0 });
                tags.push(Tag::Client(slot));
            }

            let timeout = if self.link.is_none() && !matches!(self.mode, LinkMode::Tcp(_)) { 500 } else { 1000 };
            if let Err(e) = sys::poll_fds(&mut fds, timeout) {
                crate::log(&format!("poll: {e}"));
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }

            let mut accept_now = false;
            for i in 0..fds.len() {
                let re = fds[i].revents;
                if re == 0 {
                    continue;
                }
                match tags[i] {
                    Tag::Link => {
                        if re & (POLLIN | POLLHUP | POLLERR) != 0 {
                            self.read_link();
                        }
                        if re & POLLNVAL != 0 {
                            self.link_down("descriptor became invalid");
                        }
                        if re & POLLOUT != 0 {
                            self.flush_link();
                        }
                    }
                    Tag::LinkListener => {} // accepted at the top of the loop
                    // After the client events below: a slot freed by one of
                    // them must not be reused while its old events are still
                    // being handed out.
                    Tag::ProxyListener => accept_now = true,
                    Tag::Wake => self.drain_results(),
                    Tag::Client(slot) => {
                        if re & (POLLERR | POLLNVAL) != 0 {
                            // Reset or broken: nothing more can be sent either way.
                            self.drop_client(slot, true);
                            continue;
                        }
                        if re & POLLOUT != 0 {
                            self.write_client(slot);
                        }
                        if re & POLLIN != 0 {
                            self.read_client(slot);
                        } else if re & POLLHUP != 0 {
                            self.on_hangup(slot);
                        }
                    }
                }
            }
            if accept_now {
                self.accept_clients();
            }
            self.drain_results();
            if last_tick.elapsed() >= Duration::from_millis(500) {
                last_tick = Instant::now();
                self.timeouts();
                if self.proxy.is_none() && self.ctx.cfg.proxy_port != 0 && proxy_retry.elapsed() >= Duration::from_secs(2) {
                    proxy_retry = Instant::now();
                    self.proxy = bind_proxy(self.ctx.cfg.proxy_port, false);
                }
            }
            // Give back memory a burst of clients left behind.
            while matches!(self.clients.last(), Some(None)) {
                self.clients.pop();
            }
        }
    }
}
