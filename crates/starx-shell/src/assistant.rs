//! The assistant panel, and the client that talks to the model behind it.
//!
//! Starx runs its own model on the machine rather than calling out to a
//! service. So this speaks plain HTTP to a loopback address and deliberately
//! has no TLS: there is nothing to encrypt when both ends are the same
//! computer, and pulling in a TLS stack for it would be the largest dependency
//! in the shell by an order of magnitude.
//!
//! What answers, today, is Tiny 1.2 — on the image, served by `starx-infer`
//! on 127.0.0.1:8080 as `starx-model.service`. Thunderhead remains optional
//! later; swapping weights is a file in `/usr/share/starx/models` and the
//! `model =` line in the config, and none of this code.
//!
//! Two request shapes are understood, because the model that answers will
//! change more than once before it settles:
//!
//!   ollama  POST /api/chat, one JSON object per line
//!   openai  POST /v1/chat/completions, server-sent events
//!
//! Between them they cover llama.cpp's server, Ollama, vLLM and most things
//! written by hand, so the desktop does not have to be rebuilt to try another
//! runtime.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

use tiny_skia::{Color, Pixmap, Rect};

use crate::act::{self, Act};
use crate::render::{fill, round_rect, solid};
use crate::settings::Theme;
use crate::text::Text;

pub const W: f32 = 620.0;
pub const H: f32 = 460.0;
const PAD: f32 = 18.0;
const INPUT_H: f32 = 40.0;

/// Which request shape the server behind the endpoint expects.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Api {
    Ollama,
    OpenAi,
}

impl Api {
    fn parse(s: &str) -> Self {
        match s.trim() {
            "openai" => Api::OpenAi,
            _ => Api::Ollama,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Api::Ollama => "ollama",
            Api::OpenAi => "openai",
        }
    }
}

/// Where the model is and how to ask it.
///
/// Read from `~/.config/starx/assistant` so the runtime can be swapped without
/// rebuilding the desktop — which matters while the model it is meant to run is
/// still being trained.
#[derive(Clone, Debug)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub model: String,
    pub api: Api,
}

impl Default for Config {
    fn default() -> Self {
        // Match what the ISO writes into ~/.config/starx/assistant so a
        // first-run desktop without that file still talks to starx-infer.
        Self {
            host: "127.0.0.1".into(),
            port: 8080,
            model: "tiny12".into(),
            api: Api::OpenAi,
        }
    }
}

fn config_path() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{}/.config", std::env::var("HOME").unwrap_or_default()));
    PathBuf::from(base).join("starx/assistant")
}

impl Config {
    pub fn load() -> Self {
        let mut cfg = Config::default();
        let Ok(text) = std::fs::read_to_string(config_path()) else {
            // Nothing there yet: write the defaults out, so there is a file to
            // edit and its keys are discoverable without reading this source.
            // A configurable thing whose configuration only exists once you
            // have guessed the format is not configurable.
            cfg.save();
            return cfg;
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else { continue };
            let value = value.trim();
            match key.trim() {
                "host" => cfg.host = value.to_string(),
                "port" => cfg.port = value.parse().unwrap_or(cfg.port),
                "model" => cfg.model = value.to_string(),
                "api" => cfg.api = Api::parse(value),
                _ => {}
            }
        }
        cfg
    }

    pub fn save(&self) {
        let path = config_path();
        let Some(dir) = path.parent() else { return };
        let _ = std::fs::create_dir_all(dir);
        let body = format!(
            "# Where the assistant looks for a model.\n\
             host = {}\nport = {}\nmodel = {}\napi = {}\n",
            self.host,
            self.port,
            self.model,
            self.api.as_str()
        );
        let _ = std::fs::write(path, body);
    }

    fn address(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// One line of the conversation.
#[derive(Clone, Debug)]
pub struct Turn {
    pub mine: bool,
    pub text: String,
}

/// What a running request sends back.
///
/// `Debug` so a test that gets the wrong sequence can print what it did get.
/// A failure that says "never got the answer through" and nothing else is a
/// failure somebody has to reproduce by hand.
#[derive(Debug)]
pub enum Piece {
    /// More text for the answer in progress.
    Token(String),
    /// The answer again, with the action lines taken out of it.
    ///
    /// Sent once the model has stopped, because an action line only becomes
    /// separable when the line is complete — mid-stream it is indistinguishable
    /// from a sentence that happens to start with the same two characters.
    Prose(String),
    /// One action was carried out, or refused, with the words to show for it.
    Acted { said: String, good: bool },
    /// This one destroys something. It waits for the person to agree.
    Confirm(Act),
    /// What is happening, for the line under the conversation.
    ///
    /// Only used before any text arrives. The panel already says "thinking"
    /// from the moment a question is sent, and while the model is being loaded
    /// off a compressed squashfs that is not what is happening — the first
    /// question of a session can sit there for many seconds and "thinking" is
    /// a worse explanation than the truth.
    Status(String),
    /// The answer is complete.
    Done,
    /// It did not work, in words worth showing the user.
    Failed(String),
}

/// The panel's state: what has been said, and what is being typed.
pub struct Assistant {
    pub config: Config,
    pub turns: Vec<Turn>,
    pub input: String,
    /// The answer being streamed in, if one is.
    pub pending: Option<String>,
    pub status: String,
    rx: Option<Receiver<Piece>>,
    /// How many lines back the reader has scrolled. Zero means the bottom,
    /// which is where new text appears.
    pub scroll: usize,
    /// What it has done, most recent last, with whether it worked.
    pub trail: Vec<(String, bool)>,
    /// The one action that is waiting for a person to agree to it.
    pub waiting: Option<Act>,
    /// Screen size, so a click it asks for lands somewhere that exists.
    pub screen: (i32, i32),
}

impl Default for Assistant {
    fn default() -> Self {
        let config = Config::load();
        Self {
            status: format!("{} at {}", config.model, config.address()),
            config,
            turns: Vec::new(),
            input: String::new(),
            pending: None,
            rx: None,
            scroll: 0,
            trail: Vec::new(),
            waiting: None,
            screen: (1280, 800),
        }
    }
}

impl Assistant {
    pub fn busy(&self) -> bool {
        self.rx.is_some()
    }

    /// Send what has been typed.
    pub fn submit(&mut self) {
        let prompt = self.input.trim().to_string();
        if prompt.is_empty() || self.busy() {
            return;
        }
        self.input.clear();
        self.turns.push(Turn { mine: true, text: prompt });
        self.pending = Some(String::new());
        self.status = "thinking".into();
        self.waiting = None;
        // Back to the bottom. Someone who scrolled up to reread something and
        // then asked a question wants to see the answer, not the place they
        // were reading.
        self.scroll = 0;

        let (tx, rx) = channel();
        self.rx = Some(rx);

        let config = self.config.clone();
        let history: Vec<Turn> = self.turns.clone();
        let screen = self.screen;
        // On its own thread: the shell draws on this one, and a model that
        // takes ten seconds to answer must not stop the clock ticking. The
        // acting happens on this thread too, for the same reason — a datagram
        // to a compositor that has stopped answering costs half a second, and
        // half a second is a visible stutter in a bar with a clock in it.
        let _ = std::thread::Builder::new()
            .name("starx-assistant".into())
            .spawn(move || ask(&config, &history, screen, tx));
    }

    /// Do the thing that was waiting for a person, now that one has agreed.
    pub fn confirm(&mut self) {
        let Some(act) = self.waiting.take() else { return };
        if self.busy() {
            return;
        }
        self.status = "doing it".into();
        let (tx, rx) = channel();
        self.rx = Some(rx);
        let screen = self.screen;
        let _ = std::thread::Builder::new()
            .name("starx-act".into())
            .spawn(move || {
                perform(&[act], screen, &tx, true);
                let _ = tx.send(Piece::Done);
            });
    }

    /// Refuse the thing that was waiting.
    pub fn dismiss(&mut self) {
        if let Some(act) = self.waiting.take() {
            self.trail.push((format!("did not {}", act.describe()), true));
        }
    }

    /// Take whatever the model has sent since the last frame.
    ///
    /// Returns true if anything changed, so the caller knows to redraw.
    pub fn poll(&mut self) -> bool {
        let Some(rx) = self.rx.as_ref() else { return false };
        let mut changed = false;
        loop {
            match rx.try_recv() {
                Ok(Piece::Token(t)) => {
                    self.pending.get_or_insert_with(String::new).push_str(&t);
                    changed = true;
                }
                Ok(Piece::Prose(text)) => {
                    self.pending = Some(text);
                    changed = true;
                }
                Ok(Piece::Acted { said, good }) => {
                    self.trail.push((said, good));
                    changed = true;
                }
                Ok(Piece::Confirm(act)) => {
                    self.waiting = Some(act);
                    changed = true;
                }
                Ok(Piece::Status(what)) => {
                    self.status = what;
                    changed = true;
                }
                Ok(Piece::Done) => {
                    // Nothing to add when the run was a confirmed action
                    // rather than an answer: an empty bubble in the
                    // conversation is a bug that looks like a model fault.
                    if let Some(answer) = self.pending.take() {
                        if !answer.trim().is_empty() {
                            self.turns.push(Turn { mine: false, text: answer });
                        }
                    }
                    self.status = format!("{} at {}", self.config.model, self.config.address());
                    self.rx = None;
                    return true;
                }
                Ok(Piece::Failed(why)) => {
                    self.pending = None;
                    self.status = why;
                    self.rx = None;
                    return true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return changed,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    // The thread died without saying why.
                    // Nothing to add when the run was a confirmed action
                    // rather than an answer: an empty bubble in the
                    // conversation is a bug that looks like a model fault.
                    if let Some(answer) = self.pending.take() {
                        if !answer.trim().is_empty() {
                            self.turns.push(Turn { mine: false, text: answer });
                        }
                    }
                    self.rx = None;
                    return true;
                }
            }
        }
    }
}

/// Recent turns the model is shown. The panel keeps the whole conversation.
///
/// Four is the last exchange and the one before it. A base model copies
/// whatever is in front of it, and a long history is mostly its own earlier
/// answers.
const MODEL_TURNS: usize = 4;
/// Characters of one turn worth resending. A runaway answer used to come
/// back in full on the next question, which is how a loop becomes the prompt.
const MODEL_CHARS: usize = 240;

fn for_model(text: &str) -> String {
    let mut n = 0;
    for (i, _) in text.char_indices() {
        if n == MODEL_CHARS {
            let mut s = text[..i].to_string();
            s.push('…');
            return s;
        }
        n += 1;
    }
    text.to_string()
}

/// Turn the conversation into a JSON messages array.
///
/// The briefing goes in front as a system message, and is rebuilt for every
/// request rather than kept in the history: half of it is what is on screen,
/// and what is on screen is only true for a moment. Only the recent turns
/// are included; see [`MODEL_TURNS`].
fn messages(history: &[Turn], briefing: &str) -> String {
    // Start on something the person said when the cut would land on an
    // answer, so the model is not handed a reply with no question.
    let mut start = history.len().saturating_sub(MODEL_TURNS);
    if start > 0 && !history[start].mine {
        start -= 1;
    }
    let mut out = format!("[{{\"role\":\"system\",\"content\":\"{}\"}}", escape(briefing));
    for t in &history[start..] {
        out.push(',');
        out.push_str(&format!(
            "{{\"role\":\"{}\",\"content\":\"{}\"}}",
            if t.mine { "user" } else { "assistant" },
            escape(&for_model(&t.text))
        ));
    }
    out.push(']');
    out
}

/// JSON string escaping, by hand.
///
/// The shell has no JSON library and this is the only place it would be used.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Pull one string field out of a JSON object, unescaping as it goes.
///
/// Deliberately not a parser: the answers this reads have exactly one field
/// worth having, and the alternative is a dependency that pulls in a derive
/// macro and a proc-macro compile for it.
fn field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let at = json.find(&needle)? + needle.len();
    let rest = json[at..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let mut chars = rest.strip_prefix('"')?.chars();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if let Some(c) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                        out.push(c);
                    }
                }
                Some(other) => out.push(other),
                None => break,
            },
            c => out.push(c),
        }
    }
    None
}

/// Where an answer has to stop, as a JSON array ready to drop into a body.
///
/// Tiny 1.2 — the model Starx ships — is a base model. Its pretraining text
/// contained the "### Instruction:/### Response:" shape and its chat template
/// emits that shape, but it was never fine-tuned to answer in it, so nothing
/// teaches it that a reply ends. Left alone it writes the next heading and
/// keeps going, inventing both halves of a conversation until it hits the
/// token limit: asked for the capital of France it produced the question back
/// four times under "### Response 1:" through "### Response 4:".
///
/// Every one of those runaways begins a line with "### ", which is the cheapest
/// thing to stop on and catches the numbered ones that a literal
/// "### Response:" would miss. The cost is that an answer wanting a markdown
/// heading loses it there — the panel does not render headings, so that is a
/// trade worth making.
/// Four hashes on the delimiter, not one: the content has `"###` in it, and a
/// raw string opened with `r#"` ends at the first quote followed by a hash, so
/// the one-hash form does not compile. Any count above three works; four is the
/// smallest that does.
const STOP: &str = r####"["\n### ","### Instruction:","### System:"]"####;

/// What to show for a status line that is not 200.
///
/// Passed through as it arrived: an unrecognised refusal is more useful in the
/// words the server chose than in a guess at what it meant.
///
/// 503 used to be translated here, into "still loading the model — ask again
/// in a moment". It is not, because it no longer reaches here: the model is
/// started when the panel opens rather than at boot, so a 503 is the normal
/// first answer and asking the person to repeat themselves was the wrong
/// response to it. `connect` returns `Wait::Loading` and `ask` waits. If the
/// wait runs out, the message says so in its own words.
fn refusal(status: &str) -> String {
    status.trim().to_string()
}

/// The endpoint and the request body for one question.
///
/// Separate from `ask` so it can be checked without a socket: everything below
/// this point in `ask` needs a server on the other end, and a malformed body is
/// exactly the kind of fault that shows up there as a model that says nothing.
fn request(config: &Config, history: &[Turn], briefing: &str) -> (&'static str, String) {
    match config.api {
        // The two shapes put the stop list in different places: ollama nests
        // sampling under "options", the OpenAI one takes "stop" at the top.
        Api::Ollama => (
            "/api/chat",
            format!(
                "{{\"model\":\"{}\",\"stream\":true,\"options\":{{\"stop\":{}}},\"messages\":{}}}",
                escape(&config.model),
                STOP,
                messages(history, briefing)
            ),
        ),
        Api::OpenAi => (
            "/v1/chat/completions",
            format!(
                "{{\"model\":\"{}\",\"stream\":true,\"stop\":{},\"messages\":{}}}",
                escape(&config.model),
                STOP,
                messages(history, briefing)
            ),
        ),
    }
}

/// Ask the model, streaming the answer back a piece at a time.
/// Why one attempt at reaching the model did not produce an answer.
///
/// Split from a plain error string because the caller has to decide whether
/// waiting would help, and "connection refused" and "503" are the two cases
/// where it would. Everything else is `Stop`.
enum Wait {
    /// Nothing is listening on the port yet.
    Listening,
    /// Something is listening and says it is not ready.
    Loading,
    /// It will not get better by asking again.
    Stop(String),
}

/// One attempt: connect, send the question, and read as far as the status line.
///
/// Returns the reader positioned just after the status line, so the caller can
/// go straight on to the headers and the body. Kept separate from `ask` so
/// that retrying is a loop around one function rather than a goto.
fn connect(config: &Config, path: &str, body: &str) -> Result<BufReader<TcpStream>, Wait> {
    let mut stream = match TcpStream::connect(config.address()) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            return Err(Wait::Listening)
        }
        Err(e) => return Err(Wait::Stop(format!("no model at {}: {e}", config.address()))),
    };
    // Long enough for a slow first token on a model running on the CPU, short
    // enough that a wedged server does not hang the panel forever.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));

    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        config.host,
        body.len()
    );
    if let Err(e) = stream.write_all(request.as_bytes()) {
        return Err(Wait::Stop(format!("could not send: {e}")));
    }

    let mut reader = BufReader::new(stream);
    let mut status = String::new();
    if reader.read_line(&mut status).is_err() {
        return Err(Wait::Stop("no answer".into()));
    }
    if status.contains(" 503") {
        return Err(Wait::Loading);
    }
    if !status.contains(" 200") {
        return Err(Wait::Stop(refusal(&status)));
    }
    Ok(reader)
}

fn ask(config: &Config, history: &[Turn], screen: (i32, i32), tx: Sender<Piece>) {
    // Both of these touch the world — one scans the applications directory,
    // the other asks the compositor what is on screen — which is why they
    // happen here and not on the thread that draws.
    let apps = crate::apps::scan();
    let briefing = act::briefing(act::Desk::open().as_ref(), &apps);

    let (path, body) = request(config, history, &briefing);

    // Wait for the model rather than telling the person to ask again.
    //
    // The model is no longer loaded at boot — it holds 126 MB for a panel most
    // sessions never open — so the shell starts it when the panel opens. That
    // is the right trade for memory and it moved the cost onto whoever types
    // quickly: the server binds its port before the weights are read and
    // answers 503 until they are, and the panel used to relay that as "still
    // loading the model — ask again in a moment". Asking a person to repeat
    // themselves because the machine was not ready is a poor way to meet them.
    //
    // So it waits here instead, on the thread that was already doing the
    // waiting. Two budgets, because the two failures mean different things:
    // a refused connection means nothing is listening yet, and if no model is
    // installed at all that is the answer and it should come quickly; a 503
    // means a server is there and reading weights off a compressed squashfs,
    // which is slow and worth waiting out.
    const NOT_LISTENING: Duration = Duration::from_secs(15);
    const STILL_LOADING: Duration = Duration::from_secs(120);
    let began = std::time::Instant::now();

    // Saying so is also how this notices it has been abandoned.
    //
    // The panel can be closed while this thread is waiting, and then there is
    // nobody to answer: `send` fails once the receiver is dropped, which is
    // the only liveness signal an `mpsc::Sender` offers. So the status goes
    // out on the first attempt and every eighth after it -- about three
    // seconds apart, often enough to notice a closed panel and rarely enough
    // not to drive a redraw every time round.
    let mut ticks: u32 = 0;
    let mut reader = loop {
        let waiting_for = match connect(config, &path, &body) {
            Ok(r) => break r,
            Err(Wait::Listening) if began.elapsed() < NOT_LISTENING => "starting the model",
            Err(Wait::Loading) if began.elapsed() < STILL_LOADING => "loading the model",
            Err(Wait::Listening) => {
                let _ = tx.send(Piece::Failed(format!(
                    "no model answering on {}",
                    config.address()
                )));
                return;
            }
            Err(Wait::Loading) => {
                let _ = tx.send(Piece::Failed(
                    "the model is taking longer than usual to load".into(),
                ));
                return;
            }
            Err(Wait::Stop(why)) => {
                let _ = tx.send(Piece::Failed(why));
                return;
            }
        };
        if ticks % 8 == 0 && tx.send(Piece::Status(waiting_for.into())).is_err() {
            // The panel is gone. Nothing to wait for.
            return;
        }
        ticks += 1;
        std::thread::sleep(Duration::from_millis(400));
    };
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) if line.trim().is_empty() => break,
            Ok(_) => continue,
            Err(_) => break,
        }
    }

    // The body. Both shapes are one JSON object per line; the OpenAI one wraps
    // each in "data: " and ends with a line that is not JSON at all.
    //
    // Kept as well as forwarded: the panel shows the tokens as they arrive,
    // and the actions can only be read out of the finished answer.
    let mut answer = String::new();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let payload = line.strip_prefix("data:").unwrap_or(line).trim();
                if payload == "[DONE]" {
                    break;
                }
                let piece = match config.api {
                    // Ollama nests the text under "message"; taking "content"
                    // directly finds the same string without walking the object.
                    Api::Ollama => field(payload, "content"),
                    Api::OpenAi => field(payload, "content"),
                };
                if let Some(text) = piece {
                    if !text.is_empty() {
                        answer.push_str(&text);
                        if tx.send(Piece::Token(text)).is_err() {
                            return;
                        }
                    }
                }
                if payload.contains("\"done\":true") || payload.contains("\"finish_reason\":\"stop\"")
                {
                    break;
                }
            }
            Err(e) => {
                let _ = tx.send(Piece::Failed(format!("stopped: {e}")));
                return;
            }
        }
    }

    let (prose, acts, clipped) = act::parse(&answer);
    if !acts.is_empty() {
        let _ = tx.send(Piece::Prose(prose));
    }
    if clipped {
        let _ = tx.send(Piece::Acted {
            said: format!("stopped after {} things in one answer", act::MAX_ACTS),
            good: false,
        });
    }
    perform(&acts, screen, &tx, false);

    let _ = tx.send(Piece::Done);
}

/// Carry out what was asked, in order, stopping at the first thing that needs
/// a person.
///
/// Stopping matters: the actions after a confirmation were written on the
/// assumption it had happened. Doing them anyway is how "close this and open
/// that instead" becomes "open that instead", with the original still there
/// and two windows where one was meant.
/// `agreed` is set only on the path a person clicked, which is the one place a
/// destructive action is allowed through.
fn perform(acts: &[Act], screen: (i32, i32), tx: &Sender<Piece>, agreed: bool) {
    let Some(desk) = act::Desk::open() else {
        if !acts.is_empty() {
            let _ = tx.send(Piece::Acted {
                said: "no desktop to act on".into(),
                good: false,
            });
        }
        return;
    };
    let apps = crate::apps::scan();
    let world = act::World { desk: &desk, apps: &apps, screen };

    for a in acts {
        if a.destructive() && !agreed {
            let _ = tx.send(Piece::Confirm(a.clone()));
            return;
        }
        let done = act::run(a, &world);
        let _ = tx.send(Piece::Acted { said: done.said, good: done.good });
    }
}

/// What can be clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Close,
    Send,
    /// Agree to the action that is waiting.
    Do,
    /// Refuse it.
    Dont,
}

fn close_rect() -> Rect {
    Rect::from_xywh(W - 30.0, 16.0, 20.0, 20.0).unwrap()
}

fn send_rect() -> Rect {
    Rect::from_xywh(W - PAD - 70.0, H - PAD - INPUT_H, 70.0, INPUT_H).unwrap()
}

/// The row above the input, where an action waits for an answer.
fn confirm_top() -> f32 {
    H - PAD - INPUT_H - 40.0
}

fn do_rect() -> Rect {
    Rect::from_xywh(W - PAD - 130.0, confirm_top(), 60.0, 26.0).unwrap()
}

fn dont_rect() -> Rect {
    Rect::from_xywh(W - PAD - 62.0, confirm_top(), 62.0, 26.0).unwrap()
}

/// `waiting` because the two buttons only exist while something is waiting,
/// and a click landing on where they would have been is not a click on them.
pub fn hit(x: f64, y: f64, waiting: bool) -> Option<Hit> {
    let (x, y) = (x as f32, y as f32);
    let inside = |r: Rect| x >= r.left() && x <= r.right() && y >= r.top() && y <= r.bottom();
    if inside(close_rect()) {
        return Some(Hit::Close);
    }
    if inside(send_rect()) {
        return Some(Hit::Send);
    }
    if waiting {
        if inside(do_rect()) {
            return Some(Hit::Do);
        }
        if inside(dont_rect()) {
            return Some(Hit::Dont);
        }
    }
    None
}

fn fg() -> Color {
    Color::from_rgba8(236, 240, 250, 255)
}

fn dim() -> Color {
    Color::from_rgba8(236, 240, 250, 140)
}

/// Break text into lines that fit, on word boundaries where possible.
fn wrap(text: &Text, s: &str, px: f32, max: f32) -> Vec<String> {
    let mut out = Vec::new();
    for paragraph in s.split('\n') {
        let mut line = String::new();
        for word in paragraph.split_whitespace() {
            let candidate = if line.is_empty() {
                word.to_string()
            } else {
                format!("{line} {word}")
            };
            if text.width(&candidate, px, false) <= max || line.is_empty() {
                line = candidate;
            } else {
                out.push(std::mem::take(&mut line));
                line = word.to_string();
            }
        }
        out.push(line);
    }
    out
}

pub fn draw(
    pm: &mut Pixmap,
    text: &mut Text,
    state: &Assistant,
    theme: &Theme,
    hover: Option<Hit>,
    backdrop: Option<crate::glass::Backdrop>,
) {
    pm.fill(Color::TRANSPARENT);
    let accent = theme.accent_color();

    if let Some(p) = round_rect(Rect::from_xywh(0.0, 0.0, W, H).unwrap(), 16.0) {
        // Glass, at the same weight as Settings — the two are the same kind of
        // panel and reading as a pair is most of the point. See src/glass.rs.
        crate::render::pane(pm, &p, backdrop.as_ref(), (18, 19, 28), 244, 212);
        crate::render::edge(pm, &p, 0.0, H);
    }

    text.draw(&mut pm.as_mut(), "Assistant", PAD, 29.0, 15.0, true, fg());
    text.draw(&mut pm.as_mut(), &state.status, PAD + 100.0, 29.0, 11.0, false, dim());

    let c = close_rect();
    if hover == Some(Hit::Close) {
        if let Some(p) = round_rect(c, 6.0) {
            fill(pm, &p, &solid(Color::from_rgba8(244, 63, 94, 200)));
        }
    }
    text.draw(&mut pm.as_mut(), "x", c.left() + 8.0, c.top() + 16.0, 13.0, false, fg());

    // --- the conversation ---------------------------------------------------
    //
    // Drawn from the bottom up, so the newest text is the text that survives
    // when there is more than fits. A transcript that scrolls the wrong way is
    // worse than one that is simply short.
    let body_top = 50.0;
    let body_bottom = H - PAD - INPUT_H - 12.0;
    let max_w = W - PAD * 2.0 - 16.0;

    let mut lines: Vec<(bool, String)> = Vec::new();
    for turn in &state.turns {
        for l in wrap(text, &turn.text, 12.5, max_w) {
            lines.push((turn.mine, l));
        }
        lines.push((turn.mine, String::new()));
    }
    if let Some(partial) = state.pending.as_ref() {
        for l in wrap(text, partial, 12.5, max_w) {
            lines.push((false, l));
        }
    }

    let line_h = 18.0;
    let room = ((body_bottom - body_top) / line_h).floor().max(1.0) as usize;
    // How far back the reader has scrolled, in lines, clamped to what there is
    // to scroll through. Clamped here rather than where the wheel is read
    // because this is the only place that knows how many lines the text
    // wrapped to -- which depends on the panel's width and the font.
    let back = state.scroll.min(lines.len().saturating_sub(room));
    let end = lines.len() - back;
    let start = end.saturating_sub(room);
    for (i, (mine, line)) in lines[start..end].iter().enumerate() {
        if line.is_empty() {
            continue;
        }
        let y = body_top + 12.0 + i as f32 * line_h;
        let colour = if *mine { accent } else { fg() };
        text.draw(&mut pm.as_mut(), line, PAD, y, 12.5, *mine, colour);
    }

    if lines.is_empty() {
        text.draw(
            &mut pm.as_mut(),
            "Ask it something.",
            PAD,
            body_top + 12.0,
            12.5,
            false,
            dim(),
        );
    }

    // --- what it did --------------------------------------------------------
    //
    // Above the input rather than mixed into the conversation, because these
    // are not things anybody said. They are things that happened to the
    // machine, and a person skimming for "what did it just do to my desktop"
    // should find them in one place.
    let mut y = confirm_top() - 10.0;
    for (said, good) in state.trail.iter().rev().take(3) {
        let colour = if *good { dim() } else { Color::from_rgba8(255, 170, 120, 220) };
        text.draw(&mut pm.as_mut(), &format!("· {said}"), PAD, y, 11.5, false, colour);
        y -= 16.0;
    }

    // --- what it wants to do ------------------------------------------------
    if let Some(act) = state.waiting.as_ref() {
        text.draw(
            &mut pm.as_mut(),
            &format!("It wants to {}", act.describe()),
            PAD,
            confirm_top() + 18.0,
            12.5,
            false,
            fg(),
        );
        for (rect, label, is) in [
            (do_rect(), "Do it", Hit::Do),
            (dont_rect(), "No", Hit::Dont),
        ] {
            if let Some(p) = round_rect(rect, 8.0) {
                let bg = if hover == Some(is) {
                    accent
                } else {
                    Color::from_rgba8(255, 255, 255, 26)
                };
                fill(pm, &p, &solid(bg));
            }
            let lw = text.width(label, 11.5, true);
            text.draw(
                &mut pm.as_mut(),
                label,
                rect.left() + (rect.width() - lw) / 2.0,
                rect.top() + 17.0,
                11.5,
                true,
                fg(),
            );
        }
    }

    // --- what is being typed ------------------------------------------------
    let field_w = W - PAD * 2.0 - 78.0;
    if let Some(p) = Rect::from_xywh(PAD, H - PAD - INPUT_H, field_w, INPUT_H)
        .and_then(|r| round_rect(r, 10.0))
    {
        fill(pm, &p, &solid(Color::from_rgba8(255, 255, 255, 16)));
    }

    let shown = if state.input.is_empty() && !state.busy() {
        "Message".to_string()
    } else {
        // Only the tail fits once the line is long, and the tail is where the
        // cursor is.
        let mut s = state.input.clone();
        while text.width(&s, 12.5, false) > field_w - 24.0 && !s.is_empty() {
            s.remove(0);
        }
        s
    };
    let typing_colour = if state.input.is_empty() { dim() } else { fg() };
    text.draw(
        &mut pm.as_mut(),
        &shown,
        PAD + 12.0,
        H - PAD - INPUT_H / 2.0 + 4.0,
        12.5,
        false,
        typing_colour,
    );

    let s = send_rect();
    let can_send = !state.input.trim().is_empty() && !state.busy();
    if let Some(p) = round_rect(s, 10.0) {
        let bg = if !can_send {
            Color::from_rgba8(255, 255, 255, 12)
        } else if hover == Some(Hit::Send) {
            accent
        } else {
            Color::from_rgba8(255, 255, 255, 26)
        };
        fill(pm, &p, &solid(bg));
    }
    let label = if state.busy() { "..." } else { "Send" };
    let lw = text.width(label, 12.5, true);
    text.draw(
        &mut pm.as_mut(),
        label,
        s.left() + (s.width() - lw) / 2.0,
        s.top() + INPUT_H / 2.0 + 4.0,
        12.5,
        true,
        if can_send { fg() } else { dim() },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(api: Api) -> Config {
        Config { host: "127.0.0.1".into(), port: 8080, model: "tiny12".into(), api }
    }

    /// Both request shapes carry the stop list, in the place their own API
    /// puts it.
    ///
    /// The model Starx ships is a base model: without these it does not stop
    /// at the end of an answer, it writes the next heading and keeps going
    /// until it runs out of tokens. The two shapes disagree about where the
    /// list lives -- top level for OpenAI, under "options" for ollama -- so
    /// getting it right for one of them says nothing about the other, and the
    /// symptom either way is a panel full of invented dialogue rather than an
    /// error.
    #[test]
    fn both_shapes_send_the_stop_list() {
        let history = [Turn { mine: true, text: "hello".into() }];

        let (path, body) = request(&cfg(Api::OpenAi), &history, "b");
        assert_eq!(path, "/v1/chat/completions");
        assert!(body.contains(&format!("\"stop\":{STOP}")), "openai body: {body}");

        let (path, body) = request(&cfg(Api::Ollama), &history, "b");
        assert_eq!(path, "/api/chat");
        assert!(body.contains(&format!("\"options\":{{\"stop\":{STOP}}}")), "ollama body: {body}");
    }

    /// The stop list is the JSON it claims to be, and stops on the thing that
    /// actually goes wrong.
    ///
    /// It is a hand-written literal inside a raw string with hashes in it,
    /// which is a good way to end up shipping a body the server rejects as
    /// malformed -- and a rejected body reads, from the panel, exactly like a
    /// model with nothing to say.
    #[test]
    fn the_stop_list_is_wellformed_json() {
        assert!(STOP.starts_with('[') && STOP.ends_with(']'), "not an array: {STOP}");
        assert_eq!(STOP.matches('"').count() % 2, 0, "unbalanced quotes: {STOP}");
        // The escape has to survive as two characters, backslash then n. Were
        // it a real newline the JSON would not parse at all.
        assert!(STOP.contains("\\n### "), "no newline-anchored heading stop: {STOP}");
        assert!(!STOP.contains('\n'), "a literal newline would break the body: {STOP}");
    }

    /// A 503 is waited out, not handed back to the person to retry.
    ///
    /// Against a real socket, because the whole point of the change is what
    /// happens across a connection: the model is started when the panel opens,
    /// so the first question of a session routinely arrives while the weights
    /// are still being read, and the server says 503 until they are. The panel
    /// used to relay that as "ask again in a moment".
    ///
    /// The fake server refuses twice and then answers, which is the shape of
    /// the real thing. The assertion is that `ask` got through without the
    /// caller doing anything, and said what it was waiting for while it did.
    #[test]
    fn a_loading_model_is_waited_for() {
        use std::io::Read;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
        let port = listener.local_addr().unwrap().port();

        let server = std::thread::spawn(move || {
            for attempt in 0..3 {
                let (mut sock, _) = listener.accept().expect("a connection");
                // Read the request far enough that the client's write does not
                // block on a full buffer; the content is not what is under
                // test here.
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf);
                let reply: &[u8] = if attempt < 2 {
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n"
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n\
                      data: {\"choices\":[{\"delta\":{\"content\":\"Paris\"}}]}\n\n\
                      data: [DONE]\n\n"
                };
                let _ = sock.write_all(reply);
            }
        });

        let config = Config {
            host: "127.0.0.1".into(),
            port,
            model: "test".into(),
            api: Api::OpenAi,
        };
        let (tx, rx) = channel();
        let history = vec![Turn { mine: true, text: "capital of France?".into() }];
        ask(&config, &history, (1280, 800), tx);
        server.join().expect("the fake server");

        let pieces: Vec<Piece> = rx.try_iter().collect();
        let said_waiting = pieces
            .iter()
            .any(|p| matches!(p, Piece::Status(s) if s.contains("loading")));
        let answered = pieces
            .iter()
            .any(|p| matches!(p, Piece::Token(t) if t.contains("Paris")));
        let gave_up = pieces.iter().any(|p| matches!(p, Piece::Failed(_)));

        assert!(said_waiting, "never said it was waiting: {pieces:?}");
        assert!(answered, "never got the answer through: {pieces:?}");
        assert!(!gave_up, "handed a refusal back instead of waiting: {pieces:?}");
    }

    /// A refusal survives intact, in the server's own words.
    ///
    /// This used to assert that a 503 was rewritten as "still loading the
    /// model — ask again in a moment". It is not rewritten any more because
    /// it does not arrive here: the model starts when the panel opens, so a
    /// 503 is the ordinary first answer and `ask` waits it out rather than
    /// asking the person to type their question again.
    ///
    /// Everything else is passed through unchanged, which is the other half of
    /// the same idea: a refusal nobody anticipated is worth more in the words
    /// the server chose than in a friendlier sentence that invents a cause.
    #[test]
    fn a_refusal_says_what_it_can() {
        assert_eq!(
            refusal("HTTP/1.1 404 Not Found\r\n"),
            "HTTP/1.1 404 Not Found"
        );
        assert_eq!(
            refusal("HTTP/1.1 500 Internal Server Error\r\n"),
            "HTTP/1.1 500 Internal Server Error"
        );
    }

    /// Older turns stay on screen and are not sent again.
    #[test]
    fn the_model_only_sees_the_recent_turns() {
        let history: Vec<Turn> = (0..8)
            .map(|i| Turn { mine: i % 2 == 0, text: format!("turn{i}") })
            .collect();
        let body = messages(&history, "brief");
        assert!(body.contains("brief"), "{body}");
        assert!(body.contains("turn7"), "{body}");
        assert!(!body.contains("turn0"), "old turn was sent: {body}");
        assert!(!body.contains("turn1"), "old turn was sent: {body}");
    }

    /// A long earlier answer is cut before it is sent back as the prompt.
    #[test]
    fn a_long_turn_is_shortened_for_the_model() {
        let history = [Turn { mine: true, text: "a".repeat(500) }];
        let body = messages(&history, "b");
        assert!(body.contains("…"), "{body}");
        assert!(body.matches('a').count() <= MODEL_CHARS, "{body}");
    }

    /// A body is one JSON object with balanced braces.
    ///
    /// `request` builds it by string formatting, and the ollama shape nests an
    /// object inside the object -- which is the point where a missing brace
    /// stops being visible by eye.
    #[test]
    fn a_body_is_balanced() {
        let history = [Turn { mine: true, text: "hello".into() }];
        for api in [Api::OpenAi, Api::Ollama] {
            let (_, body) = request(&cfg(api), &history, "b");
            let mut depth = 0i32;
            let mut in_str = false;
            let mut esc = false;
            for c in body.chars() {
                match c {
                    _ if esc => esc = false,
                    '\\' if in_str => esc = true,
                    '"' => in_str = !in_str,
                    '{' if !in_str => depth += 1,
                    '}' if !in_str => depth -= 1,
                    _ => {}
                }
                assert!(depth >= 0, "closed too many braces: {body}");
            }
            assert_eq!(depth, 0, "unbalanced: {body}");
            assert!(!in_str, "unterminated string: {body}");
        }
    }
}
