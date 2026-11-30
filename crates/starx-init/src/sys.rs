//! Thin wrappers over the system calls the Starx Lite stages make.
//!
//! Everything here returns `io::Result` and says nothing on its own; the
//! callers decide what a failure means, because the same failed mount is fatal
//! in one place (the system image) and merely worth a line in another (a
//! second /dev/pts).

use std::ffi::CString;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

pub fn cstr<P: AsRef<Path>>(p: P) -> CString {
    CString::new(p.as_ref().as_os_str().as_bytes()).unwrap_or_else(|_| CString::new("?").unwrap())
}

fn check(rc: libc::c_int) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn mount(
    src: &str,
    target: &str,
    fstype: &str,
    flags: libc::c_ulong,
    data: Option<&str>,
) -> io::Result<()> {
    let s = cstr(src);
    let t = cstr(target);
    let f = cstr(fstype);
    let d = data.map(cstr);
    check(unsafe {
        libc::mount(
            s.as_ptr(),
            t.as_ptr(),
            if fstype.is_empty() { std::ptr::null() } else { f.as_ptr() },
            flags,
            d.as_ref()
                .map_or(std::ptr::null(), |d| d.as_ptr() as *const libc::c_void),
        )
    })
}

pub fn move_mount(from: &str, to: &str) -> io::Result<()> {
    mount(from, to, "", libc::MS_MOVE, None)
}

pub fn bind(from: &str, to: &str) -> io::Result<()> {
    mount(from, to, "", libc::MS_BIND, None)
}

pub fn umount(target: &str, flags: libc::c_int) -> io::Result<()> {
    let t = cstr(target);
    check(unsafe { libc::umount2(t.as_ptr(), flags) })
}

/// Is something mounted exactly here? Read from the kernel's own table rather
/// than inferred from device numbers, which a bind mount of the same
/// filesystem would fool.
pub fn is_mountpoint(path: &str) -> bool {
    std::fs::read_to_string("/proc/self/mounts")
        .map(|t| t.lines().any(|l| l.split_whitespace().nth(1) == Some(path)))
        .unwrap_or(false)
}

pub fn mkdir_p(path: &str, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(mode).create(path)
}

pub fn chown(path: &str, uid: u32, gid: u32) -> io::Result<()> {
    let p = cstr(path);
    check(unsafe { libc::chown(p.as_ptr(), uid, gid) })
}

pub fn chmod(path: &str, mode: u32) -> io::Result<()> {
    let p = cstr(path);
    check(unsafe { libc::chmod(p.as_ptr(), mode as libc::mode_t) })
}

pub fn symlink(target: &str, link: &str) -> io::Result<()> {
    let _ = std::fs::remove_file(link);
    std::os::unix::fs::symlink(target, link)
}

pub fn write(path: &str, contents: &str) -> io::Result<()> {
    std::fs::write(path, contents)
}

/// Write to a file under /proc or /sys. These take one write and reject
/// truncation, so `fs::write` (which opens with O_TRUNC) is the wrong tool.
pub fn write_knob(path: &str, value: &str) -> io::Result<()> {
    let mut f = std::fs::OpenOptions::new().write(true).open(path)?;
    f.write_all(value.as_bytes())
}

pub fn is_block(path: &str) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(path).map(|m| m.file_type().is_block_device()).unwrap_or(false)
}

/// Wait for a device node to appear. devtmpfs creates nodes as drivers probe,
/// and built-in virtio drivers have normally probed before init runs -- but
/// "normally" is not a boot path, so poll rather than assume.
pub fn wait_for_block(path: &str, limit: Duration) -> bool {
    let start = Instant::now();
    loop {
        if is_block(path) {
            return true;
        }
        if start.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn wait_for_path(path: &str, limit: Duration) -> bool {
    let start = Instant::now();
    loop {
        if Path::new(path).exists() {
            return true;
        }
        if start.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Read `len` bytes at `offset` from a file or device.
pub fn read_at(path: &str, offset: u64, len: usize) -> io::Result<Vec<u8>> {
    use std::io::{Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len];
    let mut got = 0;
    while got < len {
        let n = f.read(&mut buf[got..])?;
        if n == 0 {
            break;
        }
        got += n;
    }
    buf.truncate(got);
    Ok(buf)
}

pub fn sethostname(name: &str) -> io::Result<()> {
    check(unsafe { libc::sethostname(name.as_ptr() as *const libc::c_char, name.len()) })
}

/// Bring the loopback interface up. The kernel gives `lo` 127.0.0.1/8 and ::1
/// by itself the moment it goes up, so this is the whole of "networking" on a
/// machine whose only network is a proxy on loopback.
pub fn loopback_up() -> io::Result<()> {
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut req: libc::ifreq = std::mem::zeroed();
        for (i, b) in b"lo\0".iter().enumerate() {
            req.ifr_name[i] = *b as libc::c_char;
        }
        let rc = libc::ioctl(fd, libc::SIOCGIFFLAGS as _, &mut req);
        if rc < 0 {
            let e = io::Error::last_os_error();
            libc::close(fd);
            return Err(e);
        }
        req.ifr_ifru.ifru_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
        let rc = libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &req);
        let e = io::Error::last_os_error();
        libc::close(fd);
        if rc < 0 {
            return Err(e);
        }
    }
    Ok(())
}

/// The descriptor PID 1 keeps the Orbit link on, in both stages.
pub const LINK_FD: libc::c_int = 9;
pub const LINK_DEV: &str = "/dev/hvc0";

/// Keep the Orbit link (`/dev/hvc0`) open in raw mode for the life of the
/// machine, on `LINK_FD`.
///
/// orbitvm sends hello frames every 2 s until starx-agent answers. The
/// virtio console holds them until something opens hvc0, and the first open
/// runs them through the terminal line discipline as it stands -- echo on --
/// before the agent's own switch to raw mode, so the host got its own JSON
/// back as garbage frames (`link: bad frame length ...`). hvc also resets the
/// line settings at every last close, so each agent restart reopened the same
/// window. Opened here, before the first hello and never closed, the line is
/// raw from the start and stays raw; the agent's opens share this terminal.
///
/// `exec_safe`: the descriptor survives exec (stage one hands it to stage
/// two); stage two marks it close-on-exec so no service inherits it.
pub fn hold_link_raw(exec_safe: bool) -> bool {
    unsafe {
        let held = libc::fcntl(LINK_FD, libc::F_GETFD) >= 0 && libc::isatty(LINK_FD) == 1;
        if !held {
            let path = cstr(LINK_DEV);
            let fd = libc::open(path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK);
            if fd < 0 {
                return false;
            }
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut t) == 0 {
                libc::cfmakeraw(&mut t);
                libc::tcsetattr(fd, libc::TCSANOW, &t);
            }
            if fd != LINK_FD {
                libc::dup2(fd, LINK_FD);
                libc::close(fd);
            }
        }
        libc::fcntl(LINK_FD, libc::F_SETFD, if exec_safe { 0 } else { libc::FD_CLOEXEC });
    }
    true
}

/// Write one byte to an I/O port. PID 1 runs as root with CAP_SYS_RAWIO, which
/// is what ioperm(2) asks for.
pub fn outb(port: u16, value: u8) -> io::Result<()> {
    let rc = unsafe { libc::syscall(libc::SYS_ioperm, port as libc::c_ulong, 1 as libc::c_ulong, 1 as libc::c_int) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe {
        std::arch::asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags));
    }
    Ok(())
}

/// The machine's off switch. orbitvm exits with whatever byte lands on port
/// 0xF4 (its debug-exit device); if that write does nothing -- a different
/// VMM, or real hardware -- fall back to the kernel's own power-off, and then
/// to halting, because PID 1 must never return.
pub fn power_off(code: u8) -> ! {
    unsafe { libc::sync() };
    let _ = outb(0xF4, code);
    unsafe {
        libc::reboot(libc::RB_POWER_OFF);
        libc::reboot(libc::RB_HALT_SYSTEM);
    }
    loop {
        unsafe { libc::pause() };
    }
}

pub fn reboot() -> ! {
    unsafe {
        libc::sync();
        libc::reboot(libc::RB_AUTOBOOT);
    }
    power_off(1)
}

/// The kernel command line, as `key[=value]` words.
pub struct Cmdline {
    words: Vec<(String, Option<String>)>,
}

impl Cmdline {
    pub fn read() -> Cmdline {
        let text = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
        Cmdline::parse(&text)
    }

    pub fn parse(text: &str) -> Cmdline {
        let words = text
            .split_whitespace()
            .map(|w| match w.split_once('=') {
                Some((k, v)) => (k.to_string(), Some(v.trim_matches('"').to_string())),
                None => (w.to_string(), None),
            })
            .collect();
        Cmdline { words }
    }

    /// The last value given for `key` (the kernel's own rule: later wins).
    pub fn get(&self, key: &str) -> Option<&str> {
        self.words
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .and_then(|(_, v)| v.as_deref())
    }

    /// `key=1`, `key=yes`, `key=on`, `key=true`, or a bare `key`.
    pub fn flag(&self, key: &str) -> bool {
        match self.words.iter().rev().find(|(k, _)| k == key) {
            Some((_, None)) => true,
            Some((_, Some(v))) => matches!(v.as_str(), "1" | "yes" | "on" | "true" | "y"),
            None => false,
        }
    }
}

/// Look a user up in /etc/passwd and /etc/group. No NSS: on this machine the
/// files are the whole truth, and a static binary has no NSS to ask anyway.
#[derive(Clone, Debug)]
pub struct User {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: String,
    pub shell: String,
    pub groups: Vec<u32>,
}

pub fn lookup_user(name: &str) -> Option<User> {
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    let line = passwd.lines().find(|l| l.split(':').next() == Some(name))?;
    let f: Vec<&str> = line.split(':').collect();
    if f.len() < 7 {
        return None;
    }
    let uid = f[2].parse().ok()?;
    let gid = f[3].parse().ok()?;
    let mut groups = vec![gid];
    if let Ok(group) = std::fs::read_to_string("/etc/group") {
        for l in group.lines() {
            let g: Vec<&str> = l.split(':').collect();
            if g.len() >= 4 && g[3].split(',').any(|m| m == name) {
                if let Ok(id) = g[2].parse::<u32>() {
                    if !groups.contains(&id) {
                        groups.push(id);
                    }
                }
            }
        }
    }
    Some(User {
        name: name.to_string(),
        uid,
        gid,
        home: f[5].to_string(),
        shell: f[6].to_string(),
        groups,
    })
}

/// Seconds since the epoch, for names that must not collide.
pub fn unix_time() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Sixteen random bytes as hex, for /etc/machine-id.
pub fn random_hex16() -> String {
    let mut buf = [0u8; 16];
    let n = unsafe { libc::getrandom(buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
    if n != buf.len() as isize {
        // getrandom cannot fail this way once the CRNG is up; if it somehow
        // did, mix the clock in rather than write all zeros.
        let t = unix_time() ^ (std::process::id() as u64) << 32;
        buf[..8].copy_from_slice(&t.to_le_bytes());
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}
