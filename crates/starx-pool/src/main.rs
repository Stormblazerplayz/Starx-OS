//! `starx-pool`: what the machine's memory adds up to, and whether a model fits.
//!
//!     starx-pool                      the pool, in words
//!     starx-pool --explain            and why each graphics adapter is or is not counted
//!     starx-pool --json               the same, for a program
//!     starx-pool fit MODEL.gguf       does it fit; where does each part go
//!     starx-pool clients              what each process holds on a graphics card
//!     starx-pool capture              the files it read, to look at on another machine
//!     starx-pool selftest             the arithmetic against what llama.cpp logged
//!
//! `--dump FILE` reads a capture instead of the running system, `--root DIR` a
//! directory standing in for `/`. Nothing here opens a graphics device.

use std::path::Path;
use std::process::ExitCode;

use starx_pool::fit::{self, ModelParts};
use starx_pool::fsx::{Fs, MemFs, RealFs, Recording};
use starx_pool::json::J;
use starx_pool::pool::{snapshot, Options};
use starx_pool::{devices, gguf, report, selftest};

const USAGE: &str = "\
starx-pool -- what the machine's memory adds up to

    starx-pool [--explain] [--json] [--no-gpu]
    starx-pool fit MODEL.gguf [--ctx N] [--engine infer|llama] [--json]
    starx-pool clients [PID ...]
    starx-pool capture
    starx-pool selftest

    --dump FILE    read a capture made by `starx-pool capture`, not this machine
    --root DIR     read DIR as if it were /
    --no-gpu       leave the graphics adapters out

Exit status: 0 fine (and, for fit, it fits), 3 it does not fit, 2 usage or error.
";

#[derive(Default)]
struct Args {
    json: bool,
    explain: bool,
    no_gpu: bool,
    root: Option<String>,
    dump: Option<String>,
    ctx: Option<u64>,
    engine: Option<String>,
    rest: Vec<String>,
}

fn parse(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args::default();
    while let Some(x) = it.next() {
        let mut val = |what: &str| it.next().ok_or_else(|| format!("{x} needs {what}"));
        match x.as_str() {
            "--json" => a.json = true,
            "--explain" => a.explain = true,
            "--no-gpu" => a.no_gpu = true,
            "--root" => a.root = Some(val("a directory")?),
            "--dump" => a.dump = Some(val("a file")?),
            "--ctx" | "--ctx-size" => a.ctx = Some(val("a number")?.parse().map_err(|_| "--ctx needs a number".to_string())?),
            "--engine" => a.engine = Some(val("infer or llama")?),
            "-h" | "--help" => return Err(String::new()),
            s if s.starts_with("--") => return Err(format!("unknown option {s}")),
            _ => a.rest.push(x),
        }
    }
    Ok(a)
}

fn open(a: &Args) -> Result<Box<dyn Fs>, String> {
    if let Some(f) = &a.dump {
        let text = std::fs::read_to_string(f).map_err(|e| format!("{f}: {e}"))?;
        return Ok(Box::new(MemFs::from_dump(&text).map_err(|e| format!("{f}: {e}"))?));
    }
    Ok(match &a.root {
        Some(r) => Box::new(RealFs::rooted(r)),
        None => Box::new(RealFs::new()),
    })
}

fn out(a: &Args, text: String, json: J) {
    if a.json {
        print!("{}", json.pretty());
    } else {
        print!("{text}");
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let first = args.next();
    // The subcommand is the first word that is not an option.
    let (cmd, rest): (String, Vec<String>) = match first {
        Some(f) if !f.starts_with('-') => (f, args.collect()),
        Some(f) => ("pool".to_string(), std::iter::once(f).chain(args).collect()),
        None => ("pool".to_string(), Vec::new()),
    };
    let a = match parse(rest.into_iter()) {
        Ok(a) => a,
        Err(e) if e.is_empty() => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("starx-pool: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(&cmd, &a) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("starx-pool: {e}");
            ExitCode::from(2)
        }
    }
}

fn run(cmd: &str, a: &Args) -> Result<u8, String> {
    let opt = Options { gpu: !a.no_gpu, ..Options::default() };
    match cmd {
        "pool" => {
            let fs = open(a)?;
            let p = snapshot(fs.as_ref(), &opt)?;
            out(a, report::pool_text(&p, a.explain), report::pool_json(&p));
            Ok(0)
        }
        "capture" => {
            let real = RealFs::new();
            let rec = Recording::new(&real);
            snapshot(&rec, &Options::default())?;
            print!("{}", rec.dump());
            Ok(0)
        }
        "clients" => {
            let fs = open(a)?;
            let pids: Vec<u32> = if a.rest.is_empty() {
                fs.list("/proc").iter().filter_map(|n| n.parse().ok()).collect()
            } else {
                a.rest.iter().filter_map(|n| n.parse().ok()).collect()
            };
            let mut rows = Vec::new();
            let mut js = Vec::new();
            for pid in pids {
                for c in devices::clients(fs.as_ref(), pid) {
                    let comm = fs.read(&format!("/proc/{pid}/comm")).unwrap_or_default().trim().to_string();
                    let regions: Vec<String> =
                        c.regions.iter().map(|(r, total, resident)| format!("{r}: {} resident of {} asked", report_bytes(*resident), report_bytes(*total))).collect();
                    rows.push(format!("{:>7}  {:<16} {:<8} {}\n", pid, comm, c.driver, regions.join(", ")));
                    js.push(
                        J::obj().with("pid", pid).with("comm", comm.as_str()).with("driver", c.driver.as_str()).with(
                            "regions",
                            J::Arr(
                                c.regions
                                    .iter()
                                    .map(|(r, total, res)| J::obj().with("region", r.as_str()).with("total", *total).with("resident", *res))
                                    .collect(),
                            ),
                        ),
                    );
                }
            }
            let text = if rows.is_empty() { "no process holds a graphics client (or none is readable by this user)\n".to_string() } else { rows.concat() };
            out(a, text, J::obj().with("clients", J::Arr(js)));
            Ok(0)
        }
        "fit" => {
            let path = a.rest.first().ok_or("fit needs a model: starx-pool fit MODEL.gguf")?;
            let g = gguf::read(Path::new(path))?;
            let name = Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let fs = open(a)?;
            let pool = snapshot(fs.as_ref(), &opt)?;
            let engine = a.engine.as_deref();
            let mut text = String::new();
            let mut js = J::obj();
            let mut fits = true;
            if engine != Some("llama") {
                match fit::infer_memory(&g, a.ctx.unwrap_or(512)) {
                    Ok(m) => {
                        text.push_str(&report::infer_text(&name, &m, &pool));
                        js = js.with("starx_infer", report::infer_json(&name, &m, &pool));
                        fits &= m.total() <= pool.ram_usable_here();
                    }
                    Err(e) => {
                        text.push_str(&format!("starx-infer cannot size this model: {e}\n"));
                        js = js.with("starx_infer", J::obj().with("error", e.as_str()));
                        if engine == Some("infer") {
                            fits = false;
                        }
                    }
                }
            }
            if engine != Some("infer") {
                let ctx = a.ctx.unwrap_or(4096);
                let m = ModelParts::from_gguf(&g, &name)?;
                let (p, v) = fit::plan(&m, ctx, &pool);
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str("a llama.cpp-style runtime would place it like this:\n");
                text.push_str(&report::placement_text(&m, ctx, &p, &v));
                js = js.with("placement", report::placement_json(&m, ctx, &p, &v));
                if engine == Some("llama") {
                    fits &= v.fits;
                }
            }
            out(a, text, js);
            Ok(if fits { 0 } else { 3 })
        }
        "selftest" => {
            let checks = selftest::run();
            let mut bad = 0;
            let mut js = Vec::new();
            let mut text = String::new();
            for c in &checks {
                if !c.ok {
                    bad += 1;
                }
                text.push_str(&format!("{}  {}   ({})\n", if c.ok { "PASS" } else { "FAIL" }, c.name, c.detail));
                js.push(J::obj().with("check", c.name.as_str()).with("ok", c.ok).with("detail", c.detail.as_str()));
            }
            text.push_str(&format!("{} checks, {} failed\n", checks.len(), bad));
            out(a, text, J::obj().with("checks", J::Arr(js)).with("failed", bad as u64));
            Ok(if bad == 0 { 0 } else { 1 })
        }
        other => Err(format!("unknown command {other:?}\n\n{USAGE}")),
    }
}

fn report_bytes(b: u64) -> String {
    starx_pool::fmt_bytes(b)
}
