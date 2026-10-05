//! starx-init — PID 1 for Starx.
//!
//! The kernel boots, then executes exactly one program and hands it the keys.
//! This is that program. Two rules govern everything here:
//!
//!   1. If this process exits, the kernel panics. So `main` never returns.
//!   2. Every orphaned process on the system gets re-parented to us, and we are
//!      responsible for reaping it. Skip that and the process table fills with
//!      zombies until nothing can fork.
//!
//! It plays three parts, chosen at startup:
//!
//!   * **Starx Lite, stage one** (`early.rs`): /init in Starx Lite's
//!     initrd.img, when the kernel command line says `starx.lite=1`. Mounts
//!     the system image, readies the data disk, builds the root and
//!     switch_roots into it.
//!   * **Starx Lite, stage two** (`lite.rs`): /sbin/init in the Starx Lite
//!     image. PID 1 for the running machine -- services, logs, swap,
//!     shutdown.
//!   * **The M1 demo** (the rest of this file): mount, report memory, run a
//!     shell. What `scripts/build.sh` boots, and unchanged.
//!
//! Run under the name `poweroff`, `reboot` or `halt` it asks PID 1 to do that.

use std::ffi::CString;
use std::io::{self, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::ptr;

mod console;
mod early;
mod lite;
mod sys;

const BANNER: &str = r#"
 ____   _
/ ___| | |_   __ _  _ __  __  __
\___ \ | __| / _` || '__| \ \/ /
 ___) || |_ | (_| || |     >  <
|____/  \__| \__,_||_|    /_/\_\
"#;

fn main() {
    let argv0 = std::env::args().next().unwrap_or_default();
    let called = argv0.rsplit('/').next().unwrap_or("").to_string();
    let arg1 = std::env::args().nth(1).unwrap_or_default();
    match (called.as_str(), arg1.as_str()) {
        ("poweroff", _) | ("halt", _) | (_, "poweroff") | (_, "halt") => ask_init(libc::SIGUSR2, "power off"),
        ("reboot", _) | (_, "reboot") => ask_init(libc::SIGTERM, "restart"),
        _ => {}
    }

    if std::process::id() == 1 {
        // The command line decides which part this is, and /proc has to be
        // there to read it. Mounted here, and taken down again for the demo
        // so its own mount table reads exactly as it always has.
        let _ = std::fs::create_dir_all("/proc");
        let mounted = sys::mount("proc", "/proc", "proc", libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, None).is_ok();
        let cmd = sys::Cmdline::read();
        if cmd.flag("starx.lite") {
            if std::path::Path::new("/etc/starx-lite-initrd").exists() {
                early::run(&cmd);
            }
            lite::run(&cmd);
        }
        if mounted {
            let _ = sys::umount("/proc", 0);
        }
    }
    demo();
}

/// `poweroff` / `reboot`: PID 1 does the work, on a signal.
fn ask_init(sig: libc::c_int, what: &str) -> ! {
    if unsafe { libc::kill(1, sig) } != 0 {
        eprintln!("cannot ask init to {what}: {}", io::Error::last_os_error());
        std::process::exit(1);
    }
    std::process::exit(0);
}

/// The M1 demo: PID 1 in about a hundred lines.
fn demo() -> ! {
    // Unbuffered from here on — if we crash mid-boot we want the output that
    // got us there, not an empty buffer.
    println!("{BANNER}");
    println!("  starx-init v{} — pid {}", env!("CARGO_PKG_VERSION"), std::process::id());
    println!();
    let _ = io::stdout().flush();

    mount_pseudo_filesystems();
    report_memory();

    println!("\n[init] starting shell — Ctrl+A then X to quit QEMU\n");
    let _ = io::stdout().flush();

    let mut shell = spawn_shell();

    // The forever loop. Reap anything that dies; respawn the shell if it was
    // the shell. `main` must not return.
    loop {
        let mut status: libc::c_int = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, 0) };

        match pid {
            -1 => {
                // ECHILD means nothing left to wait on — which shouldn't happen
                // while the shell lives, but don't spin the CPU if it does.
                unsafe { libc::sleep(1) };
            }
            p if p == shell.id() as i32 => {
                println!("\n[init] shell exited — respawning");
                let _ = io::stdout().flush();
                shell = spawn_shell();
            }
            _ => {
                // An orphan we inherited. Reaped simply by having waited on it.
            }
        }
    }
}

/// Mount the kernel's virtual filesystems.
///
/// These look like directories but aren't stored anywhere — they're live windows
/// into kernel state. `/proc` exposes processes and memory, `/sys` exposes
/// devices, and `/dev` is where device nodes appear. Almost nothing works before
/// these exist.
fn mount_pseudo_filesystems() {
    let mounts = [
        ("proc", "/proc", "proc"),
        ("sysfs", "/sys", "sysfs"),
        ("devtmpfs", "/dev", "devtmpfs"),
        ("devpts", "/dev/pts", "devpts"),
        ("tmpfs", "/run", "tmpfs"),
        ("tmpfs", "/tmp", "tmpfs"),
    ];

    for (source, target, fstype) in mounts {
        // /dev/pts has to come after /dev, and can't be created until it exists.
        let _ = std::fs::create_dir_all(target);

        let c_source = CString::new(source).unwrap();
        let c_target = CString::new(target).unwrap();
        let c_fstype = CString::new(fstype).unwrap();

        let rc = unsafe {
            libc::mount(
                c_source.as_ptr(),
                c_target.as_ptr(),
                c_fstype.as_ptr(),
                0,
                ptr::null(),
            )
        };

        if rc == 0 {
            println!("[init] mounted {target:<10} ({fstype})");
        } else {
            println!(
                "[init] FAILED  {target:<10} ({fstype}): {}",
                io::Error::last_os_error()
            );
        }
    }
    let _ = io::stdout().flush();
}

/// Print RAM usage, straight from the kernel.
///
/// This is the number the whole project is aimed at. Windows 11 idles around
/// 4-6 GB; this should read in the tens of megabytes.
fn report_memory() {
    let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") else {
        println!("[init] /proc/meminfo unreadable — is /proc mounted?");
        return;
    };

    let field = |name: &str| -> Option<u64> {
        meminfo
            .lines()
            .find(|l| l.starts_with(name))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    };

    // MemAvailable is the honest figure: free memory plus everything the kernel
    // would hand back under pressure. MemFree alone understates it badly.
    if let (Some(total), Some(available)) = (field("MemTotal:"), field("MemAvailable:")) {
        let used_mb = (total.saturating_sub(available)) as f64 / 1024.0;
        let total_mb = total as f64 / 1024.0;
        println!();
        println!("[init] memory: {used_mb:.1} MB used of {total_mb:.0} MB");
    }
    let _ = io::stdout().flush();
}

/// Start an interactive shell on the console.
///
/// `setsid` makes the shell a session leader and `TIOCSCTTY` gives it the
/// console as its controlling terminal. Without both, job control is broken —
/// no Ctrl+C, no background jobs.
fn spawn_shell() -> Child {
    let mut cmd = Command::new("/bin/sh");
    cmd.env("PATH", "/bin:/sbin:/usr/bin:/usr/sbin")
        .env("TERM", "linux")
        .env("HOME", "/root")
        .env("PS1", r"starx:\w# ");

    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY, 0);
            Ok(())
        });
    }

    cmd.spawn().expect("[init] FATAL: could not start /bin/sh")
}
