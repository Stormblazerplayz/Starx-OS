//! starx-splash -- the Starx boot, shutdown and restart animation.
//!
//!   starx-splash --boot  [--fb /dev/fb0] [--card /dev/dri/card0] [--max SECS]
//!                                  draw it on the screen until the desktop takes over
//!   starx-splash --outro [--fb /dev/fb0] [--card /dev/dri/card0]
//!                                  the shutdown / restart version (one pass, then dark)
//!   starx-splash --sheet OUT.png [--size 1280x800] [--times 0,0.3,...] [--outro] [--cols 3]
//!                                  a contact sheet of frames, to look at
//!   starx-splash --frame T OUT.png [--size 1280x800] [--outro]
//!                                  one frame, full size
//!   starx-splash --bench [--size 1280x800]
//!                                  how long a frame takes to draw
//!
//! It must never be the reason a machine does not boot: every failure here is a
//! quiet exit with a line in the kernel log, and it gives up by itself after a
//! minute.

mod glyphs;
mod png;
mod scene;
mod screen;

use std::fs::File;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use scene::{Mode, Scene};

static STOP: AtomicBool = AtomicBool::new(false);
static KMSG: OnceLock<Option<File>> = OnceLock::new();

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signals() {
    for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGUSR1] {
        let handler: extern "C" fn(libc::c_int) = on_signal;
        unsafe { libc::signal(s, handler as libc::sighandler_t) };
    }
}

/// Open the kernel log now and keep it: this process can outlive the root it
/// was started in (the boot stage switches roots), after which a path like
/// /dev/kmsg no longer reaches it, but a descriptor still does.
fn open_kmsg() {
    let _ = KMSG.get_or_init(|| std::fs::OpenOptions::new().write(true).open("/dev/kmsg").ok());
}

/// A line for the log: stderr (the serial console, when there is one) and the
/// kernel's own log, which `dmesg` shows later with a timestamp since boot.
pub(crate) fn klog(msg: &str) {
    use std::io::Write;
    eprintln!("[splash] {msg}");
    if let Some(Some(mut f)) = KMSG.get().map(|o| o.as_ref()) {
        let _ = f.write_all(format!("starx-splash: {msg}\n").as_bytes());
    }
}

fn cpu_seconds() -> f64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn parse_size(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// Draw on the screen: the boot animation until the desktop takes the screen
/// (or `--max` seconds, a minute by default), or the outro once.
fn run_screen(args: &[String], mode: Mode) -> Result<(), String> {
    open_kmsg();
    // a panic in here would otherwise vanish with the console: say it in the kernel log
    std::panic::set_hook(Box::new(|info| klog(&format!("panic: {info}"))));
    let fb_path = arg_value(args, "--fb").unwrap_or_else(|| "/dev/fb0".to_string());
    let card = arg_value(args, "--card");
    let max: f32 = arg_value(args, "--max").and_then(|s| s.parse().ok()).unwrap_or(60.0);
    let fps: f32 = arg_value(args, "--fps").and_then(|s| s.parse::<f32>().ok()).unwrap_or(30.0).clamp(5.0, 120.0);
    // the machine is busy booting: take what is left, not what is wanted
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 5) };

    let mut screen = screen::Screen::open(&fb_path, card.as_deref())?;
    let mut scene = Scene::new(screen.width, screen.height);
    if !scene.is_drawable() {
        return Err(format!("{}x{} is too small to draw on", screen.width, screen.height));
    }
    install_signals();

    // the first frame covers the whole screen
    let r = scene.render(0.0, mode);
    screen.blit(scene.pixels(), screen.width, r);
    screen.present();
    klog(&format!("{} {}x{} ({}), {:?} at {fps} fps; {}", screen.path, screen.width, screen.height, screen.layout(), mode, screen.describe()));
    if mode == Mode::Boot && !screen.can_watch() {
        klog("cannot tell when the desktop takes the screen: it ends at the time limit");
    }

    let limit = match mode {
        Mode::Boot => max,
        Mode::Outro => scene::OUTRO_SECS,
    };
    let period = Duration::from_secs_f32(1.0 / fps);
    let t0 = Instant::now();
    let mut next = t0;
    let (mut frames, mut late, mut gone) = (0u32, 0u32, 0u32);
    let ended = loop {
        if STOP.load(Ordering::SeqCst) {
            break "told to stop";
        }
        let t = t0.elapsed().as_secs_f32();
        if t >= limit {
            if mode == Mode::Outro {
                // the last frame of the outro is dark, and stays up until the machine is gone
                let r = scene.render(scene::OUTRO_SECS, mode);
                screen.blit(scene.pixels(), screen.width, r);
                screen.present();
                break "the outro is over";
            }
            break "time limit";
        }
        let r = scene.render(t, mode);
        screen.blit(scene.pixels(), screen.width, r);
        screen.present();
        frames += 1;
        // every few frames: is the picture on the screen still the one we started with?
        if mode == Mode::Boot && frames % 3 == 0 {
            if screen.still_ours() {
                gone = 0;
            } else {
                gone += 1;
                if gone >= 2 {
                    break "the desktop has the screen";
                }
            }
        }
        next += period;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            late += 1;
            if now - next > period * 4 {
                next = now;
            }
        }
    };
    klog(&format!(
        "{frames} frames in {:.1} s ({late} late), cpu {:.2} s: {ended}; {} rows refused{}",
        t0.elapsed().as_secs_f32(),
        cpu_seconds(),
        screen.write_errors,
        screen.first_error.as_ref().map(|e| format!(" (first: {e})")).unwrap_or_default()
    ));
    Ok(())
}

fn write_png(path: &str, w: u32, h: u32, rgba: &[u8]) -> Result<(), String> {
    let bytes = png::encode_rgb_from_rgba(w, h, rgba);
    std::fs::write(path, bytes).map_err(|e| format!("{path}: {e}"))
}

fn sheet(args: &[String], out: &str) -> Result<(), String> {
    let (w, h) = arg_value(args, "--size").and_then(|s| parse_size(&s)).unwrap_or((1280, 800));
    let mode = if args.iter().any(|a| a == "--outro") { Mode::Outro } else { Mode::Boot };
    let times: Vec<f32> = match arg_value(args, "--times") {
        Some(s) => s.split(',').filter_map(|t| t.trim().parse().ok()).collect(),
        None => match mode {
            Mode::Boot => vec![0.0, 0.06, 0.12, 0.2, 0.3, 0.42, 0.55, 1.0, 2.2],
            Mode::Outro => vec![0.0, 0.15, 0.3, 0.5, 0.7, 0.9, 1.05, 1.2, 1.3],
        },
    };
    if times.is_empty() {
        return Err("no times".into());
    }
    let cols: usize = arg_value(args, "--cols").and_then(|c| c.parse().ok()).unwrap_or(3);
    let mut thumbs = Vec::new();
    for (i, &t) in times.iter().enumerate() {
        // each thumbnail is a real frame at half size (not a shrunk full frame: averaging an
        // ordered dither makes streaks that are not in the picture)
        let mut s = Scene::new(w / 2, h / 2);
        s.render(t, mode);
        println!("frame {} = t {:.2} s", i + 1, t);
        thumbs.push((w / 2, h / 2, s.pixels().to_vec()));
    }
    let (tw, th) = (thumbs[0].0 as usize, thumbs[0].1 as usize);
    let rows = (thumbs.len() + cols - 1) / cols;
    let gap = 6usize;
    let (sw, sh) = (cols * tw + (cols + 1) * gap, rows * th + (rows + 1) * gap);
    let mut sheet = vec![255u8; sw * sh * 4];
    for px in sheet.chunks_exact_mut(4) {
        px.copy_from_slice(&[40, 44, 56, 255]);
    }
    for (i, (_, _, px)) in thumbs.iter().enumerate() {
        let (cx, cy) = (gap + (i % cols) * (tw + gap), gap + (i / cols) * (th + gap));
        for y in 0..th {
            let src = &px[y * tw * 4..(y + 1) * tw * 4];
            let dst = ((cy + y) * sw + cx) * 4;
            sheet[dst..dst + tw * 4].copy_from_slice(src);
        }
    }
    write_png(out, sw as u32, sh as u32, &sheet)?;
    println!("{out}: {sw}x{sh}, {} frames", thumbs.len());
    Ok(())
}

fn frame(args: &[String]) -> Result<(), String> {
    let i = args.iter().position(|a| a == "--frame").ok_or("no --frame")?;
    let t: f32 = args.get(i + 1).and_then(|s| s.parse().ok()).ok_or("--frame needs a time")?;
    let out = args.get(i + 2).ok_or("--frame needs a file name")?;
    let (w, h) = arg_value(args, "--size").and_then(|s| parse_size(&s)).unwrap_or((1280, 800));
    let mode = if args.iter().any(|a| a == "--outro") { Mode::Outro } else { Mode::Boot };
    let mut s = Scene::new(w, h);
    s.render(t, mode);
    write_png(out, w, h, s.pixels())?;
    println!("{out}: {w}x{h} at t {t:.2} s");
    Ok(())
}

fn bench(args: &[String]) {
    let (w, h) = arg_value(args, "--size").and_then(|s| parse_size(&s)).unwrap_or((1280, 800));
    let t0 = Instant::now();
    let mut s = Scene::new(w, h);
    println!("scene {w}x{h} built in {:.1} ms", t0.elapsed().as_secs_f64() * 1e3);
    let mut full = Vec::new();
    let mut logo = Vec::new();
    for i in 0..200 {
        let t = 2.0 + i as f32 / 30.0;
        let t0 = Instant::now();
        let r = s.render(t, Mode::Boot);
        let ms = t0.elapsed().as_secs_f64() * 1e3;
        if r.w == w {
            full.push(ms)
        } else {
            logo.push(ms)
        }
    }
    let avg = |v: &[f64]| if v.is_empty() { 0.0 } else { v.iter().sum::<f64>() / v.len() as f64 };
    println!("logo-region frames: {} avg {:.2} ms; whole-screen frames: {} avg {:.2} ms", logo.len(), avg(&logo), full.len(), avg(&full));
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let result = if let Some(i) = args.iter().position(|a| a == "--sheet") {
        match args.get(i + 1) {
            Some(out) => sheet(&args, out),
            None => Err("--sheet needs a file name".into()),
        }
    } else if args.iter().any(|a| a == "--frame") {
        frame(&args)
    } else if args.iter().any(|a| a == "--bench") {
        bench(&args);
        Ok(())
    } else if args.iter().any(|a| a == "--boot") {
        run_screen(&args, Mode::Boot)
    } else if args.iter().any(|a| a == "--outro") {
        run_screen(&args, Mode::Outro)
    } else {
        Err("usage: starx-splash --boot | --outro | --sheet OUT.png | --frame T OUT.png | --bench".into())
    };
    if let Err(e) = result {
        open_kmsg();
        klog(&format!("not drawn: {e}"));
        std::process::exit(2);
    }
}
