//! The few C library calls std does not wrap, declared by hand (x86-64 Linux,
//! musl or glibc; the layouts used here are the same in both).
#![allow(non_camel_case_types, dead_code)]

use std::ffi::CString;
use std::io;
use std::os::raw::{c_char, c_int, c_long, c_ulong, c_void};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PollFd {
    pub fd: c_int,
    pub events: i16,
    pub revents: i16,
}

pub const POLLIN: i16 = 0x001;
pub const POLLOUT: i16 = 0x004;
pub const POLLERR: i16 = 0x008;
pub const POLLHUP: i16 = 0x010;
pub const POLLNVAL: i16 = 0x020;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Termios {
    pub c_iflag: u32,
    pub c_oflag: u32,
    pub c_cflag: u32,
    pub c_lflag: u32,
    pub c_line: u8,
    pub c_cc: [u8; 32],
    pub c_ispeed: u32,
    pub c_ospeed: u32,
}

const IXON: u32 = 0o2000;
const IXANY: u32 = 0o4000;
const IXOFF: u32 = 0o10000;
const VTIME: usize = 5;
const VMIN: usize = 6;
const TCSANOW: c_int = 0;

pub const O_RDWR: c_int = 2;
pub const O_NOCTTY: c_int = 0o400;
pub const O_NONBLOCK: c_int = 0o4000;
pub const O_CLOEXEC: c_int = 0o2000000;
const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;

pub const SIGTERM: c_int = 15;
pub const SIGKILL: c_int = 9;

// x86-64 system call numbers. Raw calls are used where the per-thread
// behaviour of the kernel is wanted (the C library would apply setgroups and
// friends to every thread of the process).
const SYS_SETUID: c_long = 105;
const SYS_SETGID: c_long = 106;
const SYS_SETRESUID: c_long = 117;
const SYS_SETRESGID: c_long = 119;
const SYS_SETGROUPS: c_long = 116;
const SYS_SETFSUID: c_long = 122;
const SYS_SETFSGID: c_long = 123;
const SYS_SETSID: c_long = 112;
const SYS_CHDIR: c_long = 80;

const LINUX_REBOOT_CMD_POWER_OFF: c_int = 0x4321FEDCu32 as c_int;
const LINUX_REBOOT_CMD_RESTART: c_int = 0x01234567;

extern "C" {
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn tcgetattr(fd: c_int, t: *mut Termios) -> c_int;
    fn tcsetattr(fd: c_int, act: c_int, t: *const Termios) -> c_int;
    fn cfmakeraw(t: *mut Termios);
    fn syscall(n: c_long, ...) -> c_long;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn statvfs(path: *const c_char, buf: *mut c_void) -> c_int;
    fn geteuid() -> u32;
    fn getpid() -> c_int;
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
    fn close(fd: c_int) -> c_int;
    fn pipe2(fds: *mut c_int, flags: c_int) -> c_int;
    fn sync();
    fn reboot(cmd: c_int) -> c_int;
    fn ioperm(from: c_ulong, num: c_ulong, on: c_int) -> c_int;
    fn mount(
        src: *const c_char,
        target: *const c_char,
        fstype: *const c_char,
        flags: c_ulong,
        data: *const c_void,
    ) -> c_int;
    fn umask(mask: u32) -> u32;
    fn socket(domain: c_int, ty: c_int, proto: c_int) -> c_int;
    fn ioctl(fd: c_int, req: c_ulong, ...) -> c_int;
}

/// struct ifreq: the interface name, then a union whose first member we use
/// is the flags short. 40 bytes on x86-64.
#[repr(C)]
struct IfReq {
    name: [u8; 16],
    flags: i16,
    _pad: [u8; 22],
}

/// Bring the loopback interface up if it is down. The guest has no network
/// card and possibly nothing else that would do it, and 127.0.0.1 is where
/// the proxy, Marionette and Firefox meet. Returns true if it was down.
pub fn loopback_up() -> io::Result<bool> {
    const AF_INET: c_int = 2;
    const SOCK_DGRAM: c_int = 2;
    const SIOCGIFFLAGS: c_ulong = 0x8913;
    const SIOCSIFFLAGS: c_ulong = 0x8914;
    const IFF_UP: i16 = 0x1;
    const IFF_RUNNING: i16 = 0x40;
    unsafe {
        let fd = cvt(socket(AF_INET, SOCK_DGRAM | O_CLOEXEC, 0))?;
        let mut req = IfReq { name: [0; 16], flags: 0, _pad: [0; 22] };
        req.name[..2].copy_from_slice(b"lo");
        let r = (|| {
            cvt(ioctl(fd, SIOCGIFFLAGS, &mut req as *mut IfReq))?;
            if req.flags & IFF_UP != 0 {
                return Ok(false);
            }
            req.flags |= IFF_UP | IFF_RUNNING;
            cvt(ioctl(fd, SIOCSIFFLAGS, &mut req as *mut IfReq))?;
            Ok(true)
        })();
        close(fd);
        r
    }
}

/// Ask PID 1 for something with a signal (Starx Lite's init: SIGUSR2 powers
/// off, SIGTERM reboots).
pub fn signal_init(sig: c_int) -> io::Result<()> {
    unsafe { cvt(kill(1, sig)).map(|_| ()) }
}
pub const SIGUSR2: c_int = 12;

fn cvt(r: c_int) -> io::Result<c_int> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

pub fn poll_fds(fds: &mut [PollFd], timeout_ms: i32) -> io::Result<usize> {
    loop {
        let r = unsafe { poll(fds.as_mut_ptr(), fds.len() as c_ulong, timeout_ms) };
        if r >= 0 {
            return Ok(r as usize);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

pub fn set_nonblocking(fd: c_int, on: bool) -> io::Result<()> {
    unsafe {
        let fl = cvt(fcntl(fd, F_GETFL))?;
        let nf = if on { fl | O_NONBLOCK } else { fl & !O_NONBLOCK };
        if nf != fl {
            cvt(fcntl(fd, F_SETFL, nf))?;
        }
    }
    Ok(())
}

/// Put a terminal into raw 8-bit mode: no echo, no line editing, no signals,
/// no CR/LF translation and no XON/XOFF, so every byte passes through as-is.
/// Returns false (and leaves it alone) when `fd` is not a terminal.
pub fn make_raw(fd: c_int) -> io::Result<bool> {
    unsafe {
        let mut t: Termios = std::mem::zeroed();
        if tcgetattr(fd, &mut t) != 0 {
            let e = io::Error::last_os_error();
            // ENOTTY: a pipe or socket, nothing to do.
            if e.raw_os_error() == Some(25) {
                return Ok(false);
            }
            return Err(e);
        }
        cfmakeraw(&mut t);
        t.c_iflag &= !(IXON | IXOFF | IXANY);
        t.c_cc[VMIN] = 1;
        t.c_cc[VTIME] = 0;
        cvt(tcsetattr(fd, TCSANOW, &t))?;
    }
    Ok(true)
}

pub fn open_rw(path: &str) -> io::Result<c_int> {
    let c = CString::new(path).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    unsafe { cvt(open(c.as_ptr(), O_RDWR | O_NOCTTY | O_NONBLOCK | O_CLOEXEC)) }
}

pub fn read_fd(fd: c_int, buf: &mut [u8]) -> io::Result<usize> {
    let r = unsafe { read(fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r as usize)
    }
}

pub fn write_fd(fd: c_int, buf: &[u8]) -> io::Result<usize> {
    let r = unsafe { write(fd, buf.as_ptr() as *const c_void, buf.len()) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r as usize)
    }
}

pub fn close_fd(fd: c_int) {
    unsafe {
        close(fd);
    }
}

/// A pipe whose two ends are close-on-exec and non-blocking.
pub fn pipe() -> io::Result<(c_int, c_int)> {
    let mut fds = [0 as c_int; 2];
    unsafe { cvt(pipe2(fds.as_mut_ptr(), O_CLOEXEC | O_NONBLOCK))? };
    Ok((fds[0], fds[1]))
}

pub fn is_root() -> bool {
    unsafe { geteuid() == 0 }
}

pub fn pid() -> i32 {
    unsafe { getpid() }
}

pub fn kill_group(pgid: i32, sig: c_int) {
    if pgid > 1 {
        unsafe {
            kill(-pgid, sig);
        }
    }
}

pub fn kill_pid(pid: i32, sig: c_int) {
    if pid > 1 {
        unsafe {
            kill(pid, sig);
        }
    }
}

/// (total, available-to-unprivileged, free) bytes of the filesystem at `path`.
pub fn disk_space(path: &str) -> io::Result<(u64, u64, u64)> {
    let c = CString::new(path).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // struct statvfs starts with: unsigned long f_bsize, f_frsize;
    // fsblkcnt_t f_blocks, f_bfree, f_bavail -- all 8 bytes here. The buffer
    // is far larger than the struct in either C library.
    let mut buf = [0u64; 32];
    unsafe { cvt(statvfs(c.as_ptr(), buf.as_mut_ptr() as *mut c_void))? };
    let frsize = if buf[1] != 0 { buf[1] } else { buf[0] };
    Ok((buf[2] * frsize, buf[4] * frsize, buf[3] * frsize))
}

// ------------------------------------------------------------ credentials

/// Called in the child between fork and exec: start a new session (so a
/// timeout can kill the whole process group) and become `uid`/`gid` with
/// exactly `groups`. Only raw system calls, no allocation: the parent has
/// other threads, and the child must not touch locks they might have held.
pub fn child_become(uid: u32, gid: u32, groups: &[u32], cwd: Option<&CString>) -> io::Result<()> {
    unsafe {
        if syscall(SYS_SETSID) < 0 {
            return Err(io::Error::last_os_error());
        }
        if syscall(SYS_SETGROUPS, groups.len() as c_long, groups.as_ptr()) < 0 {
            return Err(io::Error::last_os_error());
        }
        if syscall(SYS_SETRESGID, gid as c_long, gid as c_long, gid as c_long) < 0 {
            return Err(io::Error::last_os_error());
        }
        if syscall(SYS_SETRESUID, uid as c_long, uid as c_long, uid as c_long) < 0 {
            return Err(io::Error::last_os_error());
        }
        // Belt and braces: getting back to root must now be impossible.
        if uid != 0 && syscall(SYS_SETUID, 0 as c_long) == 0 {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        if let Some(dir) = cwd {
            if syscall(SYS_CHDIR, dir.as_ptr()) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

/// Just the new session, for children that keep the agent's identity.
pub fn child_setsid() -> io::Result<()> {
    unsafe {
        if syscall(SYS_SETSID) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Make file access on the *calling thread only* be checked as `uid`/`gid`
/// with `groups`. The kernel keeps these per thread; the agent runs every
/// request on its own short-lived thread, so the main thread stays root.
pub fn thread_fs_identity(uid: u32, gid: u32, groups: &[u32]) -> io::Result<()> {
    unsafe {
        if syscall(SYS_SETGROUPS, groups.len() as c_long, groups.as_ptr()) < 0 {
            return Err(io::Error::last_os_error());
        }
        syscall(SYS_SETFSGID, gid as c_long);
        syscall(SYS_SETFSUID, uid as c_long);
        // setfs*id do not report errors; ask what they are now (an invalid
        // id changes nothing and returns the current one).
        let now_u = syscall(SYS_SETFSUID, -1 as c_long) as u32;
        let now_g = syscall(SYS_SETFSGID, -1 as c_long) as u32;
        if now_u != uid || now_g != gid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("could not take file identity {uid}:{gid} (have {now_u}:{now_g})"),
            ));
        }
    }
    Ok(())
}

pub fn set_umask(mask: u32) {
    unsafe {
        umask(mask);
    }
}

// ------------------------------------------------------------ power

pub fn sync_disks() {
    unsafe { sync() }
}

pub fn hard_power_off() -> io::Result<()> {
    unsafe { cvt(reboot(LINUX_REBOOT_CMD_POWER_OFF)).map(|_| ()) }
}

pub fn hard_restart() -> io::Result<()> {
    unsafe { cvt(reboot(LINUX_REBOOT_CMD_RESTART)).map(|_| ()) }
}

/// orbitvm's debug exit: any byte written to port 0xF4 ends the VM with that
/// code. Needs root (ioperm).
pub fn debug_exit(code: u8) -> io::Result<()> {
    unsafe {
        cvt(ioperm(0xF4, 1, 1))?;
        std::arch::asm!("out dx, al", in("dx") 0xF4u16, in("al") code, options(nomem, nostack));
    }
    Ok(())
}

pub fn mount_fs(src: &str, target: &str, fstype: &str, flags: u64, data: &str) -> io::Result<()> {
    let s = CString::new(src).unwrap_or_default();
    let t = CString::new(target).unwrap_or_default();
    let f = CString::new(fstype).unwrap_or_default();
    let d = CString::new(data).unwrap_or_default();
    unsafe {
        cvt(mount(
            s.as_ptr(),
            t.as_ptr(),
            f.as_ptr(),
            flags as c_ulong,
            if data.is_empty() { std::ptr::null() } else { d.as_ptr() as *const c_void },
        ))
        .map(|_| ())
    }
}
