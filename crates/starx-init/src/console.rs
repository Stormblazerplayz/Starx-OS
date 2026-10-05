//! Saying things at boot.
//!
//! Two places a person might be looking: the serial line (the kernel console,
//! which is where orbitvm and its tests read) and the screen (tty1, which is
//! what shows in Nimbus before the desktop is up). Every line goes to the
//! console; while the screen is still a text console it goes there too.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

static SCREEN: AtomicBool = AtomicBool::new(true);

/// Stop mirroring to tty1. Called once the desktop owns the screen: writing
/// to a VT in graphics mode draws nothing, and is a wasted open per line.
pub fn screen_off() {
    SCREEN.store(false, Ordering::Relaxed);
}

pub fn say(msg: &str) {
    let line = format!("[starx-lite] {msg}\n");
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(line.as_bytes());
    let _ = out.flush();
    drop(out);
    to_screen(&line);
}

/// Raw text to the screen only (the banner, which the serial log gets too but
/// through `raw`).
pub fn to_screen(text: &str) {
    if !SCREEN.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(mut tty) = std::fs::OpenOptions::new().write(true).open("/dev/tty1") {
        // A VT wants CR LF; a bare LF walks down without returning.
        let _ = tty.write_all(text.replace('\n', "\r\n").as_bytes());
    }
}

pub fn raw(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
    drop(out);
    to_screen(text);
}

const STARX: [&str; 5] = [
    r" ____   _",
    r"/ ___| | |_   __ _  _ __  __  __",
    r"\___ \ | __| / _` || '__| \ \/ /",
    r" ___) || |_ | (_| || |     >  <",
    r"|____/  \__| \__,_||_|    /_/\_\",
];
const LITE: [&str; 5] = [
    r" _      _  _",
    r"| |    (_)| |_   ___",
    r"| |    | || __| / _ \",
    r"| |___ | || |_ |  __/",
    r"|_____||_| \__| \___|",
];

pub fn banner(version: &str, what: &str) {
    let mut text = String::from("\n");
    for (l, r) in STARX.iter().zip(LITE.iter()) {
        text.push_str(&format!("  {l:<34}{r}\n"));
    }
    text.push_str(&format!("\n  {version} -- {what}\n\n"));
    raw(&text);
}
