//! The HTTP end: enough of a server to answer the assistant panel.
//!
//! The panel already existed and already spoke two shapes — the
//! OpenAI-compatible one and Ollama's — so both are implemented here and
//! neither end had to change to swap the runtime underneath. See
//! `crates/starx-shell/src/assistant.rs` for the other side.
//!
//! Two behaviours are deliberate copies of what the panel was written
//! against:
//!
//!   * **503 while the weights are loading.** The socket is bound before the
//!     model is read, so a person who opens the panel the instant the desktop
//!     appears gets "still loading the model — ask again in a moment" instead
//!     of a connection refused. The panel already translates that status.
//!   * **`Connection: close`.** The panel reads lines until the stream ends.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::chat::{self, Sampler, Stop};
use crate::json::{self, Json};
use crate::model::{Model, BATCH};
use crate::token::{Tokenizer, Utf8Stream};

pub struct Loaded {
    pub model: Model<'static>,
    pub tok: Tokenizer,
    /// Every token currently in the model's key/value cache, in order.
    ///
    /// The panel resends the whole conversation on every turn — the briefing,
    /// then each thing said since — so turn five used to re-read turns one to
    /// four from the beginning, one forward pass per token, before it could
    /// answer anything. The cache still held all of it.
    ///
    /// Keeping the token ids beside the cache is what makes that reusable: if
    /// a new prompt begins with the same tokens, the entries the cache holds
    /// for those positions are the ones it would have computed again.
    ///
    /// Generated tokens go in here too, because the panel quotes the model's
    /// own answer back in the next turn's history, so they are part of the
    /// next prefix.
    pub cached: Vec<u32>,
}

pub struct Engine {
    /// `None` until the weights are read. The error, if it failed.
    pub state: Mutex<Result<Option<Loaded>, String>>,
    pub seed: AtomicU64,
    pub default_max: usize,
    /// OpenAI/Ollama model id reported in listings and chat responses.
    ///
    /// Taken from the GGUF filename stem (`tiny12.gguf` -> `tiny12`) so the
    /// ship path and the wire name stay one source of truth instead of a
    /// second hardcode that drifts when the weights change.
    pub model_id: String,
}

/// Which wire shape a request came in as.
#[derive(Clone, Copy, PartialEq)]
enum Shape {
    OpenAi,
    Ollama,
}

pub fn serve(listener: TcpListener, engine: Arc<Engine>) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let engine = Arc::clone(&engine);
        // A thread per connection. The panel opens one at a time and the
        // generation lock serialises them anyway; this exists so that a client
        // that connects and says nothing cannot block the next one.
        std::thread::spawn(move || {
            if let Err(e) = handle(stream, &engine) {
                // Not an error worth a line in the journal for every closed
                // tab: a client hanging up mid-answer is normal.
                if e.kind() != std::io::ErrorKind::BrokenPipe {
                    eprintln!("[starx-infer] connection: {e}");
                }
            }
        });
    }
}

fn status(s: &mut TcpStream, code: &str, ctype: &str, body: &str) -> std::io::Result<()> {
    write!(
        s,
        "HTTP/1.1 {code}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn handle(mut stream: TcpStream, engine: &Engine) -> std::io::Result<()> {
    stream.set_nodelay(true).ok();

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();

    let mut len = 0usize;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 {
            break;
        }
        if h == "\r\n" || h == "\n" {
            break;
        }
        if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
            len = v.trim().parse().unwrap_or(0);
        }
        // A header block with no end is a client that will not be answered
        // anyway, and an unbounded read here is a way to exhaust memory from
        // outside. Loopback or not, the bound costs one comparison.
        if h.len() > 8192 {
            return status(&mut stream, "431 Request Header Fields Too Large", "text/plain", "");
        }
    }

    // 16 MiB. A chat history large enough to reach this is far past the 2048
    // tokens the model can hold anyway.
    if len > 16 << 20 {
        return status(&mut stream, "413 Payload Too Large", "text/plain", "too large\n");
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;

    let shape = match path.split('?').next().unwrap_or("") {
        "/v1/chat/completions" => Shape::OpenAi,
        "/api/chat" => Shape::Ollama,
        "/health" | "/" => {
            let g = engine.state.lock().unwrap();
            return match &*g {
                Ok(Some(_)) => status(&mut stream, "200 OK", "application/json", "{\"status\":\"ok\"}"),
                Ok(None) => status(
                    &mut stream,
                    "503 Service Unavailable",
                    "application/json",
                    "{\"status\":\"loading\"}",
                ),
                Err(e) => status(
                    &mut stream,
                    "500 Internal Server Error",
                    "application/json",
                    &format!("{{\"error\":\"{}\"}}", json::escape(e)),
                ),
            };
        }
        "/v1/models" | "/api/tags" => {
            let body = format!(
                "{{\"object\":\"list\",\"data\":[{{\"id\":\"{}\",\"object\":\"model\"}}]}}",
                json::escape(&engine.model_id)
            );
            return status(&mut stream, "200 OK", "application/json", &body);
        }
        _ => return status(&mut stream, "404 Not Found", "text/plain", "no such endpoint\n"),
    };

    if method != "POST" {
        return status(&mut stream, "405 Method Not Allowed", "text/plain", "POST\n");
    }

    let req = match json::parse(&body) {
        Ok(j) => j,
        Err(e) => {
            return status(
                &mut stream,
                "400 Bad Request",
                "application/json",
                &format!("{{\"error\":\"{}\"}}", json::escape(&e)),
            )
        }
    };

    // Take the lock before answering, so "loading" and "ready" cannot change
    // underneath the reply.
    let mut guard = engine.state.lock().unwrap();
    let loaded = match &mut *guard {
        Ok(Some(l)) => l,
        Ok(None) => {
            return status(
                &mut stream,
                "503 Service Unavailable",
                "application/json",
                "{\"error\":\"loading the model\"}",
            )
        }
        Err(e) => {
            return status(
                &mut stream,
                "500 Internal Server Error",
                "application/json",
                &format!("{{\"error\":\"{}\"}}", json::escape(e)),
            )
        }
    };

    answer(&mut stream, loaded, engine, &req, shape)
}

/// Read the stop list out of the request.
///
/// The two shapes put it in different places — top level for OpenAI, under
/// `options` for Ollama — which is the same split the panel has on its side.
fn stops(req: &Json, shape: Shape) -> Vec<String> {
    let node = match shape {
        Shape::OpenAi => req.get("stop"),
        Shape::Ollama => req.get("options").and_then(|o| o.get("stop")),
    };
    match node {
        Some(Json::Arr(a)) => a.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
        Some(Json::Str(s)) => vec![s.clone()],
        _ => Vec::new(),
    }
}

/// Sampling seed from the request, if the client asked for one.
///
/// OpenAI puts `seed` at the top level; Ollama nests it under `options`. The
/// panel does not send one today, but `scripts/infer-check.py` does, and so
/// does anyone reproducing an answer: ignoring it made temperature > 0
/// unreproducible against llama-server even when both sides were given the
/// same number.
fn request_seed(req: &Json, shape: Shape) -> Option<u64> {
    let node = match shape {
        Shape::OpenAi => req.get("seed"),
        Shape::Ollama => req.get("options").and_then(|o| o.get("seed")),
    };
    node.and_then(|v| v.as_f64()).map(|n| n as u64)
}

fn request_temperature(req: &Json, shape: Shape) -> Option<f32> {
    let node = match shape {
        Shape::OpenAi => req.get("temperature"),
        Shape::Ollama => req
            .get("temperature")
            .or_else(|| req.get("options").and_then(|o| o.get("temperature"))),
    };
    node.and_then(|v| v.as_f64()).map(|n| n as f32)
}

fn request_top_p(req: &Json, shape: Shape) -> Option<f32> {
    let node = match shape {
        Shape::OpenAi => req.get("top_p"),
        Shape::Ollama => req
            .get("top_p")
            .or_else(|| req.get("options").and_then(|o| o.get("top_p"))),
    };
    node.and_then(|v| v.as_f64()).map(|n| n as f32)
}

/// How many tokens the client will accept in the answer.
///
/// OpenAI puts `max_tokens` at the top level. Ollama puts `num_predict` under
/// `options` — the same split already handled for stop, seed, temperature and
/// top_p. Ignoring the Ollama field made a short-answer request run all the
/// way to the server `--predict` default.
fn request_max(req: &Json, shape: Shape) -> Option<usize> {
    let node = match shape {
        Shape::OpenAi => req.get("max_tokens"),
        Shape::Ollama => req
            .get("options")
            .and_then(|o| o.get("num_predict"))
            .or_else(|| req.get("options").and_then(|o| o.get("max_tokens")))
            .or_else(|| req.get("num_predict"))
            .or_else(|| req.get("max_tokens")),
    };
    node.and_then(|v| v.as_f64()).map(|n| {
        if n < 0.0 {
            // Ollama: -1 = no limit, -2 = fill the context. Generation is
            // already capped by the model's context length.
            usize::MAX / 4
        } else {
            n as usize
        }
    })
}

fn answer(
    stream: &mut TcpStream,
    loaded: &mut Loaded,
    engine: &Engine,
    req: &Json,
    shape: Shape,
) -> std::io::Result<()> {
    let empty: Vec<Json> = Vec::new();
    let messages = req
        .get("messages")
        .and_then(|m| m.as_arr())
        .map(|a| a.to_vec())
        .unwrap_or(empty);
    let text = chat::prompt(&messages);

    let streaming = req
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let seed = request_seed(req, shape)
        .unwrap_or_else(|| engine.seed.fetch_add(0x9e3779b9, Ordering::Relaxed));
    let mut sampler = Sampler::new(seed);
    if let Some(t) = request_temperature(req, shape) {
        sampler.temperature = t;
    }
    if let Some(p) = request_top_p(req, shape) {
        sampler.top_p = p;
    }
    let max = request_max(req, shape).unwrap_or(engine.default_max);

    if streaming {
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
            if shape == Shape::OpenAi {
                "text/event-stream"
            } else {
                "application/x-ndjson"
            }
        )?;
        stream.flush()?;
    }

    let mut whole = String::new();
    let mut failed = None;

    let sent = generate(
        loaded,
        &text,
        stops(req, shape),
        max,
        &mut sampler,
        |piece| {
            whole.push_str(piece);
            if !streaming {
                return true;
            }
            let line = match shape {
                Shape::OpenAi => format!(
                    "data: {{\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{}\"}},\"finish_reason\":null}}]}}\n\n",
                    json::escape(piece)
                ),
                Shape::Ollama => format!(
                    "{{\"model\":\"{}\",\"message\":{{\"role\":\"assistant\",\"content\":\"{}\"}},\"done\":false}}\n",
                    json::escape(&engine.model_id),
                    json::escape(piece)
                ),
            };
            // A write that fails is the panel closing mid-answer. Stop
            // generating: there is no one to give the rest to, and continuing
            // holds the lock against the next question.
            match stream.write_all(line.as_bytes()).and_then(|_| stream.flush()) {
                Ok(()) => true,
                Err(e) => {
                    failed = Some(e);
                    false
                }
            }
        },
    );

    if let Some(e) = failed {
        return Err(e);
    }

    if streaming {
        let tail = match shape {
            // Same reason the non-streaming body already reports. Hardcoding
            // "stop" here used to lie when the length cap was what ended it.
            Shape::OpenAi => format!(
                "data: {{\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"{}\"}}]}}\n\ndata: [DONE]\n\n",
                sent.reason
            ),
            Shape::Ollama => format!(
                "{{\"model\":\"{}\",\"message\":{{\"role\":\"assistant\",\"content\":\"\"}},\"done\":true,\"done_reason\":\"{}\"}}\n",
                json::escape(&engine.model_id),
                sent.reason
            ),
        };
        stream.write_all(tail.as_bytes())?;
        return stream.flush();
    }

    let body = match shape {
        Shape::OpenAi => format!(
            "{{\"object\":\"chat.completion\",\"model\":\"{}\",\"choices\":[{{\"index\":0,\"message\":{{\"role\":\"assistant\",\"content\":\"{}\"}},\"finish_reason\":\"{}\"}}],\"usage\":{{\"prompt_tokens\":{},\"completion_tokens\":{}}}}}",
            json::escape(&engine.model_id),
            json::escape(&whole),
            sent.reason,
            sent.prompt,
            sent.produced
        ),
        Shape::Ollama => format!(
            "{{\"model\":\"{}\",\"message\":{{\"role\":\"assistant\",\"content\":\"{}\"}},\"done\":true,\"done_reason\":\"{}\"}}",
            json::escape(&engine.model_id),
            json::escape(&whole),
            sent.reason
        ),
    };
    status(stream, "200 OK", "application/json", &body)
}

pub struct Produced {
    pub prompt: usize,
    pub produced: usize,
    pub reason: &'static str,
}

/// Run the model and hand each piece of text to `emit`, which returns false to
/// give up.
pub fn generate(
    loaded: &mut Loaded,
    prompt: &str,
    stop_list: Vec<String>,
    max: usize,
    sampler: &mut Sampler,
    mut emit: impl FnMut(&str) -> bool,
) -> Produced {
    let ctx = loaded.model.config.ctx;
    let mut ids = loaded.tok.encode(prompt);

    // Room for an answer. Past the context length the oldest turns go first,
    // which loses the system message before it loses the question just asked —
    // the other way round would drop the question.
    let want = max.min(ctx.saturating_sub(1)).max(1);
    let room = ctx.saturating_sub(want).max(1);
    if ids.len() > room {
        ids.drain(..ids.len() - room);
    }
    if ids.is_empty() {
        ids.push(loaded.tok.eos);
    }

    let started = Instant::now();

    // How much of this prompt the cache already holds.
    //
    // The keys and values at position `i` are a function of the token at `i`
    // and every token before it, so if two prompts agree up to `i` the cache
    // entries for that stretch are identical and re-computing them produces
    // the same numbers. Which makes the shared prefix free.
    //
    // Capped one short of the end because the last token is not just cached,
    // it is *asked*: its logits are what the first generated token is sampled
    // from. Forwarding at least one token also means an identical repeat
    // question still answers rather than falling through with no logits at
    // all.
    let reuse = loaded
        .cached
        .iter()
        .zip(ids.iter())
        .take_while(|(a, b)| a == b)
        .count()
        .min(ids.len() - 1);

    // Nothing in common: start again, so a stale tail cannot be read as
    // context. Anything else keeps the cache, and the positions below `reuse`
    // are left exactly as they were.
    if reuse == 0 {
        loaded.model.reset();
    }

    // The rest of the prompt, in batches. Only the last token needs logits —
    // the output projection is a quarter of the arithmetic and every other
    // token's successor is already known.
    //
    // In batches rather than one at a time because a prompt token costs a
    // whole pass over the weights, and passing sixteen tokens through a weight
    // matrix while it is in cache costs barely more than passing one. See
    // `Model::forward_batch`; the arithmetic is identical either way, which is
    // what makes it a safe thing to do to a prompt whose answer is expected to
    // be reproducible.
    let last = ids.len() - 1;
    let mut logits: Vec<f32> = Vec::new();
    let mut at = reuse;
    while at < ids.len() {
        let n = BATCH.min(ids.len() - at);
        let l = loaded.model.forward_batch(&ids[at..at + n], at, at + n == ids.len());
        if at + n == ids.len() {
            logits = l.to_vec();
        }
        at += n;
    }
    debug_assert!(!logits.is_empty() || last == 0);
    let read = started.elapsed();
    // What the cache holds now. Truncated rather than replaced so that the
    // generated tokens can be appended as they are produced.
    loaded.cached.truncate(reuse);
    loaded.cached.extend_from_slice(&ids[reuse..]);

    let mut stop = Stop::new(stop_list);
    let mut utf8 = Utf8Stream::default();
    let mut recent: Vec<u32> = ids.clone();
    // The position the *next* generated token will occupy.
    let mut pos = ids.len();
    let mut produced = 0usize;
    let mut reason = "length";

    let generating = Instant::now();
    while produced < want {
        let next = sampler.pick(&mut logits, &recent);

        // A base model was never taught that a reply ends, so this is rarely
        // what stops it — the textual stop list below usually gets there
        // first. It still has to be handled: nothing downstream can print a
        // control token, and sampling one and continuing would emit a run of
        // empty pieces until the length cap.
        if next == loaded.tok.eos || loaded.tok.is_control(next) {
            reason = "stop";
            break;
        }

        let text = utf8.push(loaded.tok.bytes_of(next));
        recent.push(next);
        produced += 1;

        if !text.is_empty() {
            let (out, hit) = stop.push(&text);
            if !out.is_empty() && !emit(&out) {
                reason = "abort";
                break;
            }
            if hit {
                reason = "stop";
                break;
            }
        }

        // The cache holds `ctx` positions and this token is about to take one.
        if pos + 1 >= ctx {
            break;
        }
        logits = loaded.model.forward(next, pos, true).to_vec();
        // Written down as it goes in, so the next turn — which will quote this
        // answer back as part of the conversation — finds it already there.
        loaded.cached.push(next);
        pos += 1;
    }

    // Whatever the stop buffer was still holding is ordinary text after all —
    // unless the reader has gone, in which case there is no one to hand it to.
    if reason != "abort" {
        let rest = stop.flush();
        if !rest.is_empty() {
            emit(&rest);
        }
    }

    let took = generating.elapsed().as_secs_f64();
    eprintln!(
        "[starx-infer] {} prompt in {:.2}s, {produced} generated in {:.2}s ({:.1} tok/s)",
        ids.len(),
        read.as_secs_f64(),
        took,
        produced as f64 / took.max(1e-9)
    );

    Produced {
        prompt: ids.len(),
        produced,
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Json {
        json::parse(s.as_bytes()).expect("json")
    }

    #[test]
    fn openai_reads_max_tokens() {
        let req = parse(r#"{"max_tokens":48}"#);
        assert_eq!(request_max(&req, Shape::OpenAi), Some(48));
        // Ollama's field name is ignored on the OpenAI shape.
        let req = parse(r#"{"options":{"num_predict":12}}"#);
        assert_eq!(request_max(&req, Shape::OpenAi), None);
    }

    #[test]
    fn ollama_reads_num_predict_under_options() {
        let req = parse(r#"{"options":{"num_predict":24}}"#);
        assert_eq!(request_max(&req, Shape::Ollama), Some(24));
        // Also accept the OpenAI name under options, and top-level fallbacks,
        // the way temperature already does for mixed clients.
        let req = parse(r#"{"options":{"max_tokens":16}}"#);
        assert_eq!(request_max(&req, Shape::Ollama), Some(16));
        let req = parse(r#"{"max_tokens":8}"#);
        assert_eq!(request_max(&req, Shape::Ollama), Some(8));
    }

    #[test]
    fn ollama_negative_num_predict_means_no_client_cap() {
        let req = parse(r#"{"options":{"num_predict":-1}}"#);
        assert_eq!(request_max(&req, Shape::Ollama), Some(usize::MAX / 4));
        let req = parse(r#"{"options":{"num_predict":-2}}"#);
        assert_eq!(request_max(&req, Shape::Ollama), Some(usize::MAX / 4));
    }
}
