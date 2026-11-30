//! Starx Lite, stage one: the initramfs.
//!
//! The kernel runs this as /init out of initrd.img. Its whole job is to build
//! the real root and step into it:
//!
//!   1. find the system disk (/dev/vda) and mount its squashfs read-only;
//!   2. get the data disk (/dev/vdb) ready -- and if, and only if, its first
//!      MiB is all zeros, it is a brand-new disk and gets an ext4 filesystem
//!      labelled `orbit-data`. A disk with anything at all on it is never
//!      formatted;
//!   3. stack an overlay over the image with its writable layer on the data
//!      disk, so that changes to the system persist and do not sit in RAM;
//!   4. put /home on the data disk, carry /dev /proc /sys across, and
//!      switch_root to /sbin/init -- which is this same program again, as
//!      stage two (lite.rs).
//!
//! No busybox and no shell: one static binary, so there is nothing here to
//! keep in step with the image.

use std::process::{Command, Stdio};
use std::time::Duration;

use crate::console::{banner, say};
use crate::sys::{self, Cmdline};

const SYSTEM_MNT: &str = "/mnt/system";
const DATA_MNT: &str = "/mnt/data";
const NEWROOT: &str = "/newroot";
/// The label a data disk gets when this code formats it.
pub const DATA_LABEL: &str = "orbit-data";

/// Where the writable layer ended up, and why.
enum Upper {
    Disk { dev: String, fresh: bool },
    Ram { reason: String },
}

pub fn run(cmd: &Cmdline) -> ! {
    // The animation owns the screen: no text on it (the serial line still gets every line).
    if cmd.get("starx.splash") == Some("1") && std::path::Path::new("/splash").exists() {
        crate::console::screen_off();
    }
    banner("Starx Lite", "starting");

    for (src, target, fs) in [("sysfs", "/sys", "sysfs"), ("devtmpfs", "/dev", "devtmpfs")] {
        let _ = sys::mkdir_p(target, 0o755);
        if !sys::is_mountpoint(target) {
            if let Err(e) = sys::mount(src, target, fs, libc::MS_NOSUID, None) {
                say(&format!("could not mount {target}: {e}"));
            }
        }
    }
    // Before anything slow: orbitvm's first hello comes 1 s into the boot.
    sys::hold_link_raw(true);
    start_splash(cmd);

    // ---- the system image ---------------------------------------------------
    let system_dev = cmd
        .get("starx.system")
        .or_else(|| cmd.get("root").filter(|r| r.starts_with("/dev/")))
        .unwrap_or("/dev/vda")
        .to_string();
    if !sys::wait_for_block(&system_dev, Duration::from_secs(20)) {
        fatal(cmd, &format!("the system disk {system_dev} never appeared"));
    }
    let _ = sys::mkdir_p(SYSTEM_MNT, 0o755);
    if let Err(e) = sys::mount(&system_dev, SYSTEM_MNT, "squashfs", libc::MS_RDONLY, None) {
        fatal(cmd, &format!("could not mount the system image on {system_dev}: {e}"));
    }
    let version = std::fs::read_to_string(format!("{SYSTEM_MNT}/etc/starx-lite/VERSION"))
        .map(|v| v.trim().to_string())
        .unwrap_or_else(|_| "Starx Lite (unknown version)".into());
    say(&format!("system image: {version} on {system_dev}"));

    // ---- the data disk ------------------------------------------------------
    let _ = sys::mkdir_p(DATA_MNT, 0o755);
    let data_spec = cmd.get("starx.data").unwrap_or("/dev/vdb").to_string();
    let upper = if matches!(data_spec.as_str(), "none" | "ram" | "off") {
        Upper::Ram { reason: format!("starx.data={data_spec}") }
    } else if !sys::wait_for_block(&data_spec, Duration::from_secs(10)) {
        Upper::Ram { reason: format!("no data disk at {data_spec}") }
    } else {
        prepare_data(&data_spec)
    };

    if let Upper::Ram { reason } = &upper {
        say(&format!("WARNING: {reason} -- changes this session are kept in memory and lost at power-off"));
        if let Err(e) = sys::mount("tmpfs", DATA_MNT, "tmpfs", libc::MS_NOSUID | libc::MS_NODEV, Some("mode=0755,size=40%")) {
            fatal(cmd, &format!("could not make even a memory-backed writable layer: {e}"));
        }
    }

    // The layout of the data disk. `system/` is the overlay's writable layer --
    // every change to the system lands there -- and `home/` is people's files,
    // kept apart so that resetting the system never touches them.
    for d in ["system", "home"] {
        let _ = sys::mkdir_p(&format!("{DATA_MNT}/{d}"), 0o755);
    }
    if cmd.get("starx.reset") == Some("system") {
        reset_system_layer();
    }
    for d in ["system/upper", "system/work"] {
        let _ = sys::mkdir_p(&format!("{DATA_MNT}/{d}"), 0o755);
    }
    let _ = sys::write(&format!("{DATA_MNT}/system/image-version"), &format!("{version}\n"));

    // ---- the root -----------------------------------------------------------
    let _ = sys::mkdir_p(NEWROOT, 0o755);
    let opts = format!(
        "lowerdir={SYSTEM_MNT},upperdir={DATA_MNT}/system/upper,workdir={DATA_MNT}/system/work"
    );
    let upper = match sys::mount("overlay", NEWROOT, "overlay", 0, Some(&opts)) {
        Ok(()) => upper,
        Err(e) => {
            // A disk overlayfs will not take as an upper layer is a reason to
            // boot without persistence, not a reason not to boot.
            let Upper::Disk { dev, .. } = &upper else {
                fatal(cmd, &format!("could not stack the root overlay: {e}"));
            };
            say(&format!("WARNING: {dev} is not usable as the writable layer ({e}); using memory"));
            let _ = sys::umount(DATA_MNT, libc::MNT_DETACH);
            if let Err(e) = sys::mount("tmpfs", DATA_MNT, "tmpfs", libc::MS_NOSUID | libc::MS_NODEV, Some("mode=0755,size=40%")) {
                fatal(cmd, &format!("no writable layer at all: {e}"));
            }
            for d in ["system/upper", "system/work", "home"] {
                let _ = sys::mkdir_p(&format!("{DATA_MNT}/{d}"), 0o755);
            }
            if let Err(e) = sys::mount("overlay", NEWROOT, "overlay", 0, Some(&opts)) {
                fatal(cmd, &format!("could not stack the root overlay: {e}"));
            }
            Upper::Ram { reason: format!("{dev} refused as an overlay upper layer") }
        }
    };

    // /run first, so stage two can be told how this went.
    let run = format!("{NEWROOT}/run");
    let _ = sys::mkdir_p(&run, 0o755);
    let _ = sys::mount("tmpfs", &run, "tmpfs", libc::MS_NOSUID | libc::MS_NODEV, Some("mode=0755,size=64m"));
    let _ = sys::mkdir_p(&format!("{run}/starx-lite"), 0o755);
    let (kind, dev, fresh, reason) = match &upper {
        Upper::Disk { dev, fresh } => ("disk", dev.as_str(), *fresh, String::new()),
        Upper::Ram { reason } => ("ram", "", false, reason.clone()),
    };
    let _ = sys::write(
        &format!("{run}/starx-lite/boot"),
        &format!(
            "version={version}\nsystem={system_dev}\ndata={kind}\ndata_dev={dev}\nfresh={}\nreason={reason}\n",
            if fresh { "yes" } else { "no" }
        ),
    );

    // The data disk itself, at /data, and the homes on it at /home.
    let data_at = format!("{NEWROOT}/data");
    let _ = sys::mkdir_p(&data_at, 0o755);
    if let Err(e) = sys::move_mount(DATA_MNT, &data_at) {
        fatal(cmd, &format!("could not move the data disk into place: {e}"));
    }
    let home_at = format!("{NEWROOT}/home");
    let _ = sys::mkdir_p(&home_at, 0o755);
    if let Err(e) = sys::bind(&format!("{data_at}/home"), &home_at) {
        say(&format!("WARNING: /home is not on the data disk: {e}"));
    }

    // The read-only image stays visible, for comparing what shipped with
    // what changed.
    let ro_at = format!("{run}/starx-lite/system");
    let _ = sys::mkdir_p(&ro_at, 0o755);
    let _ = sys::move_mount(SYSTEM_MNT, &ro_at);

    for d in ["dev", "proc", "sys"] {
        let to = format!("{NEWROOT}/{d}");
        let _ = sys::mkdir_p(&to, 0o755);
        if let Err(e) = sys::move_mount(&format!("/{d}"), &to) {
            say(&format!("could not carry /{d} across: {e}"));
        }
    }

    let init = cmd.get("init").unwrap_or("/sbin/init").to_string();
    switch_root(&init);
}

/// The boot animation: the Starx logo, drawn straight onto the screen from the
/// first second. Only when the command line says `starx.splash=1` (a machine
/// for the bots does not get it) and this initramfs carries /splash.
///
/// It is a child of this process, outlives the switch_root, and ends by itself
/// when the desktop has the screen (or after a minute). Never waited for:
/// starting it must cost nothing here, and a failure is one line in the log,
/// not a machine that does not boot.
fn start_splash(cmd: &Cmdline) {
    if cmd.get("starx.splash") != Some("1") || !std::path::Path::new("/splash").exists() {
        return;
    }
    match Command::new("/splash").arg("--boot").stdin(Stdio::null()).stdout(Stdio::null()).spawn() {
        Ok(child) => say(&format!("boot animation started (pid {})", child.id())),
        Err(e) => say(&format!("boot animation not started: {e}")),
    }
}

/// The data disk: format it if it is brand new, then mount it.
fn prepare_data(dev: &str) -> Upper {
    let head = match sys::read_at(dev, 0, 1 << 20) {
        Ok(h) if h.len() == 1 << 20 => h,
        Ok(h) => return Upper::Ram { reason: format!("{dev} is too small ({} bytes)", h.len()) },
        Err(e) => return Upper::Ram { reason: format!("could not read {dev}: {e}") },
    };
    let fresh = head.iter().all(|&b| b == 0);
    if fresh {
        say(&format!("{dev} is empty (first MiB all zeros): formatting it as ext4 '{DATA_LABEL}'"));
        if let Err(e) = mkfs(dev) {
            return Upper::Ram { reason: format!("could not format {dev}: {e}") };
        }
    } else if !is_ext(&head) {
        // The rule this whole branch exists for: something is on this disk,
        // and it is not ours to judge what. Leave it exactly as it is.
        return Upper::Ram {
            reason: format!("{dev} has data on it that is not an ext filesystem; it was left untouched"),
        };
    }

    let flags = libc::MS_NOATIME | libc::MS_NOSUID | libc::MS_NODEV;
    if let Err(e) = sys::mount(dev, DATA_MNT, "ext4", flags, Some("errors=remount-ro")) {
        say(&format!("{dev} would not mount ({e}); checking it"));
        let _ = fsck(dev);
        if let Err(e) = sys::mount(dev, DATA_MNT, "ext4", flags, Some("errors=remount-ro")) {
            return Upper::Ram { reason: format!("{dev} would not mount even after a check: {e}") };
        }
    }
    let label = label_of(dev);
    if label != DATA_LABEL {
        say(&format!("note: {dev} is labelled '{label}', not '{DATA_LABEL}'; using it anyway"));
    }
    say(&format!("data disk {dev} mounted{}", if fresh { " (new)" } else { "" }));
    Upper::Disk { dev: dev.to_string(), fresh }
}

/// ext2/3/4 superblock magic: 0xEF53 at byte 1080 (superblock at 1024, s_magic
/// at 0x38), little-endian.
fn is_ext(head: &[u8]) -> bool {
    head.len() > 1081 && head[1080] == 0x53 && head[1081] == 0xEF
}

fn label_of(dev: &str) -> String {
    sys::read_at(dev, 1144, 16)
        .map(|b| String::from_utf8_lossy(&b).trim_end_matches('\0').to_string())
        .unwrap_or_default()
}

/// Run one of the image's own programs before there is a root to run it
/// from: through the image's dynamic loader, with the image's libraries.
/// The loader is named by its real path, because /lib64/ld-linux-x86-64.so.2
/// is an absolute symlink that would resolve against the initramfs.
fn image_tool(prog: &str) -> Command {
    let mut c = Command::new(format!("{SYSTEM_MNT}/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2"));
    c.arg("--library-path")
        .arg(format!("{SYSTEM_MNT}/usr/lib/x86_64-linux-gnu"))
        .arg(format!("{SYSTEM_MNT}{prog}"))
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin")
        .env("MKE2FS_CONFIG", format!("{SYSTEM_MNT}/etc/mke2fs.conf"));
    c
}

fn mkfs(dev: &str) -> Result<(), String> {
    // -i 65536: one inode per 64 KiB rather than per 16 KiB; a 60 GB disk
    //    still gets ~1M inodes and a quarter of the inode tables.
    // -J size=64: a 64 MiB journal, not the default 256 MiB for this size.
    // -m 0: no blocks held back for root; there is one user and it is Orbit.
    // assume_storage_prezeroed: the disk is a fresh sparse file that reads as
    //    zeros (we just checked the head), so mke2fs and the kernel need not
    //    write the inode tables and journal out -- which would otherwise
    //    allocate a gigabyte of the sparse file for nothing.
    let base = ["-t", "ext4", "-L", DATA_LABEL, "-F", "-q", "-m", "0", "-i", "65536", "-J", "size=64"];
    let attempts: [&[&str]; 2] = [
        &["-E", "lazy_itable_init=1,lazy_journal_init=1,assume_storage_prezeroed=1"],
        &["-E", "lazy_itable_init=1,lazy_journal_init=1"],
    ];
    let mut last = String::new();
    for extra in attempts {
        let out = image_tool("/usr/sbin/mke2fs")
            .args(base)
            .args(extra)
            .arg(dev)
            .output()
            .map_err(|e| format!("mke2fs would not run: {e}"))?;
        if out.status.success() {
            let head = sys::read_at(dev, 0, 2048).map_err(|e| e.to_string())?;
            return if is_ext(&head) { Ok(()) } else { Err("mke2fs succeeded but wrote no ext superblock".into()) };
        }
        last = format!(
            "mke2fs exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        say(&last);
    }
    Err(last)
}

fn fsck(dev: &str) -> Result<(), String> {
    let out = image_tool("/usr/sbin/e2fsck")
        .args(["-y", dev])
        .output()
        .map_err(|e| format!("e2fsck would not run: {e}"))?;
    // e2fsck: 0 clean, 1 fixed, 2 fixed and wants a reboot (not for an
    // unmounted disk), 4+ left problems.
    match out.status.code() {
        Some(0..=2) => Ok(()),
        c => Err(format!("e2fsck exited {c:?}")),
    }
}

/// `starx.reset=system`: start the system layer over, keeping the old one
/// beside it rather than deleting it. Homes are not touched.
fn reset_system_layer() {
    let stamp = sys::unix_time();
    for d in ["upper", "work"] {
        let from = format!("{DATA_MNT}/system/{d}");
        if std::path::Path::new(&from).exists() {
            let to = format!("{DATA_MNT}/system/{d}.reset-{stamp}");
            match std::fs::rename(&from, &to) {
                Ok(()) => say(&format!("starx.reset=system: kept the old layer as system/{d}.reset-{stamp}")),
                Err(e) => say(&format!("starx.reset=system: could not move system/{d} aside: {e}")),
            }
        }
    }
}

/// Step into the new root and exec its init.
///
/// The initramfs is the kernel's rootfs and cannot be unmounted, so the root
/// is moved over it instead -- and the few files it held are deleted first,
/// because a ramfs keeps every byte of them in memory for the life of the
/// machine otherwise.
fn switch_root(init: &str) -> ! {
    for f in ["/init", "/etc/starx-lite-initrd"] {
        let _ = std::fs::remove_file(f);
    }
    if let Err(e) = std::env::set_current_dir(NEWROOT) {
        say(&format!("FATAL: cannot enter the new root: {e}"));
        sys::power_off(0xE1);
    }
    if let Err(e) = sys::move_mount(".", "/") {
        say(&format!("FATAL: cannot move the new root over /: {e}"));
        sys::power_off(0xE1);
    }
    let dot = sys::cstr(".");
    unsafe {
        if libc::chroot(dot.as_ptr()) != 0 {
            say(&format!("FATAL: chroot: {}", std::io::Error::last_os_error()));
            sys::power_off(0xE1);
        }
    }
    let _ = std::env::set_current_dir("/");

    let prog = sys::cstr(init);
    let argv = [prog.as_ptr(), std::ptr::null()];
    let env_strs = [sys::cstr("PATH=/usr/sbin:/usr/bin:/sbin:/bin"), sys::cstr("TERM=linux"), sys::cstr("HOME=/")];
    let envp = [env_strs[0].as_ptr(), env_strs[1].as_ptr(), env_strs[2].as_ptr(), std::ptr::null()];
    unsafe { libc::execve(prog.as_ptr(), argv.as_ptr(), envp.as_ptr()) };
    say(&format!("FATAL: could not start {init}: {}", std::io::Error::last_os_error()));
    sys::power_off(0xE1);
}

/// Boot cannot continue. Say why where someone will see it, then stop the
/// machine with a code orbitvm reports (0xE1 = "early boot failed").
///
/// With starx.shell=1 and the image mounted, a rescue shell from the image is
/// offered on the console first.
fn fatal(cmd: &Cmdline, why: &str) -> ! {
    say(&format!("BOOT FAILED: {why}"));
    if cmd.flag("starx.shell") && std::path::Path::new(&format!("{SYSTEM_MNT}/usr/bin/bash")).exists() {
        say("starx.shell=1: rescue shell from the system image (exit to power off)");
        let _ = image_tool("/usr/bin/bash")
            .arg("-i")
            .env("PS1", "rescue# ")
            .status();
    } else {
        say("powering off in 10 seconds");
        std::thread::sleep(Duration::from_secs(10));
    }
    sys::power_off(0xE1);
}
