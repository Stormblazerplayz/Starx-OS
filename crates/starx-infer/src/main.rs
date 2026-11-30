//! Starx's own language model runtime.
//!
//! Starx runs a model on the machine, and until now it ran it through
//! llama.cpp's server: a third-party runtime, its shared libraries, and its
//! CPU backends, all shipped inside the image. This replaces that with code
//! that belongs to the project — a GGUF reader, the quantised arithmetic, the
//! llama forward pass, the tokeniser, and enough HTTP to answer the assistant
//! panel.
//!
//! It reads the same file, binds the same port, speaks the same two shapes,
//! and answers 503 the same way while the weights are loading, so nothing on
//! the desktop side had to change.
//!
//! Two things about it are worth knowing before reading further.
//!
//! **The dot products exist twice**, scalar and AVX2, chosen at runtime — the
//! binary cannot be built for AVX2 because it has to boot on whatever a VM
//! presents. The two produce identical bits, which is checkable rather than
//! hoped for because the accumulator is an integer. See `quant.rs`.
//!
//! **The key/value cache is kept between requests** and whatever prefix a new
//! prompt shares with the last is not recomputed. The panel resends the whole
//! conversation every turn — a briefing of a few hundred tokens, then
//! everything said since — and prompt tokens cost a forward pass each, so
//! without this the fifth question re-reads the first four before it can begin
//! answering. See `Loaded::cached`.
//!
//! Neither is a micro-optimisation: between them and a threading threshold
//! that was making more threads *slower*, this went from four times llama.cpp's
//! time per token to about twice it, and a follow-up question from three
//! seconds of prompt to a tenth of one. `scripts/infer-check.py` is what says
//! any of that is still the same arithmetic.
//!
//! Two modes:
//!
//!     starx-infer --model M --host 127.0.0.1 --port 8080     # serve
//!     starx-infer --model M --prompt "..." --temp 0          # one answer
//!
//! The second exists so the runtime can be measured and compared without a
//! socket in the way. `scripts/infer-check.py` uses it to check this against
//! llama.cpp token for token.

mod chat;
mod gguf;
mod json;
mod model;
mod pool;
mod quant;
mod serve;
mod token;

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

struct Args {
    model: PathBuf,
    host: String,
    port: u16,
    ctx: usize,
    threads: usize,
    max: usize,
    prompt: Option<String>,
    temp: Option<f32>,
    seed: u64,
}

const USAGE: &str = "\
starx-infer — Starx's language model runtime

    --model PATH       the GGUF file to run (required)
    --host ADDR        default 127.0.0.1
    --port N           default 8080
    --ctx-size N       default 512, capped at what the model was trained for
    --threads N        default: the number of CPUs, at most 4
    --predict N        most tokens in one answer, default 512
    --prompt TEXT      answer once on stdout and exit, instead of serving
    --temp F           sampling temperature; 0 is greedy
    --seed N           default 0, which picks one from the clock
";

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        model: PathBuf::new(),
        host: "127.0.0.1".into(),
        port: 8080,
        // 512, not 2048. Measured on tiny12.gguf: the cache is 40 MB at
        // 2048 and 10 MB at 512, and the whole guest is 400 MB. A short
        // desktop question fits. Pass --ctx-size to raise it.
        ctx: 512,
        // Inference will use every thread it is given and the compositor has
        // to keep drawing. The service file nices this below the desktop; the
        // cap is the other half of that, for anyone running it by hand.
        threads: std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .min(4),
        max: 512,
        prompt: None,
        temp: None,
        seed: 0,
    };

    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| -> Result<String, String> {
            it.next().ok_or(format!("{name} needs a value"))
        };
        match arg.as_str() {
            "--model" | "-m" => a.model = PathBuf::from(value("--model")?),
            "--host" => a.host = value("--host")?,
            "--port" => a.port = value("--port")?.parse().map_err(|_| "--port")?,
            "--ctx-size" | "-c" => a.ctx = value("--ctx-size")?.parse().map_err(|_| "--ctx-size")?,
            "--threads" | "-t" => {
                a.threads = value("--threads")?.parse::<usize>().map_err(|_| "--threads")?.max(1)
            }
            "--predict" | "-n" => a.max = value("--predict")?.parse().map_err(|_| "--predict")?,
            "--prompt" | "-p" => a.prompt = Some(value("--prompt")?),
            "--temp" => a.temp = Some(value("--temp")?.parse().map_err(|_| "--temp")?),
            "--seed" => a.seed = value("--seed")?.parse().map_err(|_| "--seed")?,
            "--help" | "-h" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            // Accepted and ignored, so a unit file written for llama-server
            // still starts this. They describe things that are either not
            // configurable here (there is no web UI) or not applicable (there
            // is no GPU offload).
            "--no-webui" | "--no-warmup" => {}
            "--n-gpu-layers" | "-ngl" => {
                let _ = value("--n-gpu-layers")?;
            }
            other => return Err(format!("unknown option {other}\n\n{USAGE}")),
        }
    }

    if a.model.as_os_str().is_empty() {
        return Err(format!("--model is required\n\n{USAGE}"));
    }
    Ok(a)
}

fn seed_from_clock() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x2545F4914F6CDD1D)
}

/// Read the weights and build the model.
///
/// The `Gguf` is leaked on purpose. It owns the mmap that every weight in the
/// model points into, so it has to outlive the model; the model lives until
/// the process exits, so the only thing a destructor would do is unmap memory
/// on the way out of `main`. Leaking it is what lets `Model` be `'static` and
/// live in the shared state without a self-referential struct or a second
/// layer of reference counting around every tensor.
fn load(path: &std::path::Path, threads: usize, ctx: usize) -> Result<serve::Loaded, String> {
    let g: &'static gguf::Gguf = Box::leak(Box::new(gguf::Gguf::open(path)?));
    let tok = token::Tokenizer::load(g)?;
    let model = model::Model::load(g, threads, ctx)?;

    if tok.len() != model.config.vocab {
        return Err(format!(
            "the tokeniser has {} tokens and the output layer has {}",
            tok.len(),
            model.config.vocab
        ));
    }

    Ok(serve::Loaded {
        model,
        tok,
        cached: Vec::new(),
    })
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };

    let seed = if args.seed == 0 { seed_from_clock() } else { args.seed };

    // One answer on stdout, for measuring and for comparing against another
    // runtime. No socket, no 503, no waiting.
    if let Some(text) = args.prompt {
        let mut loaded = match load(&args.model, args.threads, args.ctx) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        };
        let mut sampler = chat::Sampler::new(seed);
        if let Some(t) = args.temp {
            sampler.temperature = t;
        }
        // Greedy by default here, unlike the server: this mode exists to be
        // compared against another runtime, and a comparison of two samplers'
        // luck says nothing about whether the arithmetic agrees.
        if args.temp.is_none() {
            sampler.temperature = 0.0;
            sampler.repeat_penalty = 1.0;
        }

        let out = std::io::stdout();
        serve::generate(&mut loaded, &text, Vec::new(), args.max, &mut sampler, |piece| {
            use std::io::Write;
            let mut o = out.lock();
            o.write_all(piece.as_bytes()).is_ok() && o.flush().is_ok()
        });
        println!();
        return;
    }

    // Bind before loading, so the panel gets 503 rather than a refused
    // connection during the seconds the weights take to read. The panel
    // already turns that status into "still loading the model".
    let listener = match TcpListener::bind((args.host.as_str(), args.port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot bind {}:{}: {e}", args.host, args.port);
            std::process::exit(1);
        }
    };
    eprintln!("[starx-infer] listening on {}:{}", args.host, args.port);

    let model_id = args
        .model
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("model")
        .to_string();
    let engine = Arc::new(serve::Engine {
        state: Mutex::new(Ok(None)),
        seed: AtomicU64::new(seed),
        default_max: args.max,
        model_id,
    });

    {
        let engine = Arc::clone(&engine);
        let path = args.model.clone();
        let (threads, ctx) = (args.threads, args.ctx);
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let result = load(&path, threads, ctx);
            let mut g = engine.state.lock().unwrap();
            *g = match result {
                Ok(l) => {
                    eprintln!(
                        "[starx-infer] {} loaded in {:.2}s: {} layers, {} channels, {} context, {threads} threads",
                        path.display(),
                        started.elapsed().as_secs_f64(),
                        l.model.config.layers,
                        l.model.config.dim,
                        l.model.config.ctx,
                    );
                    Ok(Some(l))
                }
                Err(e) => {
                    // Not fatal to the process. The server keeps answering,
                    // with the reason, which reaches the panel and the
                    // journal; exiting would leave `systemctl status` as the
                    // only place the message existed.
                    eprintln!("[starx-infer] cannot load {}: {e}", path.display());
                    Err(e)
                }
            };
        });
    }

    serve::serve(listener, engine);
}
