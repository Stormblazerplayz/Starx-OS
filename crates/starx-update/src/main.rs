//! starx-update -- live updates for Starx.
//!
//! An update is a signed bundle of files. It is checked, staged and applied at
//! the lowest priority the machine has, and it replaces files in single atomic
//! steps: nothing is restarted, stopped or paused. A part that cannot be swapped
//! under a running program (the kernel, the desktop's core) takes effect the next
//! time it starts on its own; nothing is ever forced.
//!
//!   starx-update keygen KEYFILE                      make a signing key (kept secret by whoever publishes); prints the public key
//!   starx-update pubkey KEYFILE                      print a key file's public key
//!   starx-update pack --key KEYFILE --name N --version V --from DIR -o OUT
//!                     [--note TEXT] [--created TEXT] [--delete PATH]...
//!                                                    make a bundle from the files under DIR (paths relative to /)
//!   starx-update inspect BUNDLE [--pubfile FILE]     check the signature and show what a bundle holds
//!   starx-update apply BUNDLE [--pubfile F] [--root /] [--state DIR] [--rate BYTES/S]
//!   starx-update rollback [--root /] [--state DIR]   undo the last applied bundle
//!   starx-update recover [--root /] [--state DIR]    put back the files of an interrupted update
//!   starx-update status [--state DIR]
//!   starx-update daemon [--root /] [--state DIR] [--pubfile F] [--incoming DIR] [--interval-ms N] [--rate B/S]
//!                                                    watch the incoming folder and apply what arrives, quietly

mod bundle;
mod daemon;
mod ed25519;
mod engine;
mod manifest;
mod sha2;
mod sha_consts;
#[cfg(test)]
mod testutil;

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{hex, sha256, unhex};

const DEFAULT_STATE: &str = "/var/lib/starx-update";
const DEFAULT_PUBFILE: &str = "/etc/starx/update.pub";
const DEFAULT_RATE: u64 = 12_000_000;

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn args_all(args: &[String], name: &str) -> Vec<String> {
    args.iter().enumerate().filter(|(_, a)| a.as_str() == name).filter_map(|(i, _)| args.get(i + 1).cloned()).collect()
}

fn read_seed(p: &Path) -> Result<[u8; 32], String> {
    let t = fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
    unhex(t.trim()).and_then(|v| v.try_into().ok()).ok_or_else(|| format!("{}: not a key file (64 hex characters)", p.display()))
}

fn fingerprint(pk: &[u8; 32]) -> String {
    hex(&sha256(pk)[..8])
}

fn keygen(file: &Path) -> Result<(), String> {
    if file.exists() {
        return Err(format!("{} already exists; a signing key is never overwritten", file.display()));
    }
    let mut seed = [0u8; 32];
    fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut seed)).map_err(|e| format!("no randomness: {e}"))?;
    use std::os::unix::fs::OpenOptionsExt;
    use std::io::Write;
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(file).map_err(|e| format!("{}: {e}", file.display()))?;
    f.write_all(format!("{}\n", hex(&seed)).as_bytes()).map_err(|e| e.to_string())?;
    f.sync_all().map_err(|e| e.to_string())?;
    let pk = ed25519::public_key(&seed);
    println!("signing key written to {} (keep it secret; it is never printed)", file.display());
    println!("public key  {}", hex(&pk));
    println!("fingerprint {}", fingerprint(&pk));
    Ok(())
}

/// ELF and scripts are executable; everything else is not.
fn mode_for(p: &Path) -> u32 {
    let mut head = [0u8; 4];
    if let Ok(mut f) = fs::File::open(p) {
        if f.read(&mut head).unwrap_or(0) >= 2 && (head == [0x7f, b'E', b'L', b'F'] || head[..2] == *b"#!") {
            return 0o755;
        }
    }
    0o644
}

fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<(), String> {
    let mut entries: Vec<_> = fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let p = e.path();
        let ft = e.file_type().map_err(|e| e.to_string())?;
        if ft.is_dir() {
            walk(&p, base, out)?;
        } else if ft.is_file() {
            let rel = p.strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/");
            out.push((rel, p));
        } else {
            return Err(format!("{}: only regular files and folders can be in a bundle", p.display()));
        }
    }
    Ok(())
}

fn pack(args: &[String]) -> Result<(), String> {
    let key = arg(args, "--key").ok_or("--key KEYFILE")?;
    let name = arg(args, "--name").ok_or("--name NAME")?;
    let version: u64 = arg(args, "--version").ok_or("--version N")?.parse().map_err(|_| "--version is a whole number")?;
    let from = arg(args, "--from");
    let out = arg(args, "-o").ok_or("-o OUT")?;
    let seed = read_seed(Path::new(&key))?;
    let mut files = Vec::new();
    if let Some(from) = &from {
        let mut found = Vec::new();
        walk(Path::new(from), Path::new(from), &mut found)?;
        for (rel, src) in found {
            let mode = mode_for(&src);
            files.push(bundle::PackFile { path: rel, mode, source: src });
        }
    }
    let deletes = args_all(args, "--delete");
    if files.is_empty() && deletes.is_empty() {
        return Err("nothing to put in the bundle (--from DIR and/or --delete PATH)".into());
    }
    let created = arg(args, "--created").unwrap_or_default();
    let note = arg(args, "--note").unwrap_or_default();
    let m = bundle::pack(&seed, &name, version, &created, &note, &files, &deletes, Path::new(&out))?;
    println!("{out}: {} version {}, {} entries, {} bytes of files, signed by {}", m.name, m.version, m.entries.len(), m.payload_size(), fingerprint(&ed25519::public_key(&seed)));
    Ok(())
}

fn engine_from(args: &[String]) -> Result<engine::Engine, String> {
    let pubfile = PathBuf::from(arg(args, "--pubfile").unwrap_or_else(|| DEFAULT_PUBFILE.into()));
    let pubkey = daemon::read_pubkey(&pubfile).unwrap_or([0u8; 32]);
    Ok(engine::Engine {
        root: PathBuf::from(arg(args, "--root").unwrap_or_else(|| "/".into())),
        state_dir: PathBuf::from(arg(args, "--state").unwrap_or_else(|| DEFAULT_STATE.into())),
        pubkey,
        throttle_bps: arg(args, "--rate").and_then(|r| r.parse().ok()).unwrap_or(DEFAULT_RATE),
        fail_after_files: None,
    })
}

fn run(args: &[String]) -> Result<(), String> {
    let cmd = args.get(1).map(|s| s.as_str()).unwrap_or("");
    match cmd {
        "keygen" => keygen(Path::new(args.get(2).ok_or("keygen KEYFILE")?)),
        "pubkey" => {
            let pk = ed25519::public_key(&read_seed(Path::new(args.get(2).ok_or("pubkey KEYFILE")?))?);
            println!("{}", hex(&pk));
            Ok(())
        }
        "pack" => pack(args),
        "inspect" => {
            let file = args.get(2).ok_or("inspect BUNDLE")?;
            let pubfile = arg(args, "--pubfile").unwrap_or_else(|| DEFAULT_PUBFILE.into());
            let pk = daemon::read_pubkey(Path::new(&pubfile))?;
            let b = bundle::open(Path::new(file), &pk)?;
            println!("signature ok (key {})", fingerprint(&pk));
            print!("{}", b.manifest.to_text());
            for a in engine::actions_for(&b.manifest) {
                println!("after: {a:?}");
            }
            Ok(())
        }
        "apply" => {
            let file = args.get(2).ok_or("apply BUNDLE")?;
            let e = engine_from(args)?;
            let b = bundle::open(Path::new(file), &e.pubkey)?;
            let out = e.apply_bundle(&b)?;
            println!("applied {} (version {}, {} files); after: {:?}", out.name, out.version, out.files, out.actions);
            Ok(())
        }
        "rollback" => {
            let e = engine_from(args)?;
            println!("rolled back {}", e.rollback_last()?);
            Ok(())
        }
        "recover" => {
            let e = engine_from(args)?;
            match e.recover()? {
                Some(n) => println!("put back the files of the interrupted update {n}"),
                None => println!("nothing was interrupted"),
            }
            Ok(())
        }
        "status" => {
            let e = engine_from(args)?;
            print!("{}", e.status_text()?);
            Ok(())
        }
        "daemon" => {
            let e = engine_from(args)?;
            let state = e.state_dir.clone();
            let incoming = arg(args, "--incoming").map(PathBuf::from).unwrap_or_else(|| state.join("incoming"));
            let interval = Duration::from_millis(arg(args, "--interval-ms").and_then(|v| v.parse().ok()).unwrap_or(2000));
            let uid_dir = arg(args, "--runtime-dir").unwrap_or_else(|| "/run/user/1000".into());
            daemon::run(daemon::Config {
                engine: e,
                incoming,
                pubfile: PathBuf::from(arg(args, "--pubfile").unwrap_or_else(|| DEFAULT_PUBFILE.into())),
                interval,
                log: Some(PathBuf::from(arg(args, "--log").unwrap_or_else(|| "/var/log/starx-update.log".into()))),
                runtime_dir: PathBuf::from(uid_dir),
                argv: args.to_vec(),
                max_bundle: arg(args, "--max-bytes").and_then(|v| v.parse().ok()).unwrap_or(1 << 30),
            })
        }
        _ => Err("usage: starx-update keygen|pubkey|pack|inspect|apply|rollback|recover|status|daemon (see the top of main.rs)".into()),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Err(e) = run(&args) {
        eprintln!("starx-update: {e}");
        std::process::exit(1);
    }
}
