//! The screen, through the kernel's framebuffer device.
//!
//! Why not a DRM buffer of our own: the kernel only lets the DRM *master* tell
//! the driver which rectangle changed, and the desktop (which gets the device
//! through seatd) has to be master. A splash that kept master would be in the
//! desktop's way; one that let go could no longer update the screen (measured:
//! DIRTYFB answers EACCES). The framebuffer device (/dev/fb0, the kernel's own
//! emulation on top of the DRM driver) needs no master: a write to it is
//! flushed to the screen by the kernel, and it keeps working, harmlessly, after
//! the desktop has replaced what is on the screen.
//!
//! The DRM device is still opened, but only to *ask*: which buffer is on the
//! screen now. That answer needs no master either. When it is not the one that
//! was there when we began, the desktop has the screen and this process is
//! finished. The last picture stayed up the whole time: no black gap.
//!
//! This process may outlive the switch_root of the boot stage that started
//! it, after which paths no longer mean what they did. Everything is therefore
//! opened at the start and used by descriptor.

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::FileExt;

use drm::control::{connector, crtc, framebuffer, Device as ControlDevice};
use drm::Device;

use crate::scene::Region;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct FbBitfield {
    offset: u32,
    length: u32,
    msb_right: u32,
}

/// struct fb_var_screeninfo (linux/fb.h), 160 bytes
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct FbVar {
    xres: u32,
    yres: u32,
    xres_virtual: u32,
    yres_virtual: u32,
    xoffset: u32,
    yoffset: u32,
    bits_per_pixel: u32,
    grayscale: u32,
    red: FbBitfield,
    green: FbBitfield,
    blue: FbBitfield,
    transp: FbBitfield,
    nonstd: u32,
    activate: u32,
    height: u32,
    width: u32,
    accel_flags: u32,
    pixclock: u32,
    left_margin: u32,
    right_margin: u32,
    upper_margin: u32,
    lower_margin: u32,
    hsync_len: u32,
    vsync_len: u32,
    sync: u32,
    vmode: u32,
    rotate: u32,
    colorspace: u32,
    reserved: [u32; 4],
}

/// struct fb_fix_screeninfo (linux/fb.h), 80 bytes
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct FbFix {
    id: [u8; 16],
    smem_start: u64,
    smem_len: u32,
    kind: u32,
    type_aux: u32,
    visual: u32,
    xpanstep: u16,
    ypanstep: u16,
    ywrapstep: u16,
    line_length: u32,
    mmio_start: u64,
    mmio_len: u32,
    accel: u32,
    capabilities: u16,
    reserved: [u16; 2],
}

const _: () = assert!(std::mem::size_of::<FbVar>() == 160);
const _: () = assert!(std::mem::size_of::<FbFix>() == 80);

const FBIOGET_VSCREENINFO: u32 = 0x4600;
const FBIOGET_FSCREENINFO: u32 = 0x4602;

struct Card(File);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl Device for Card {}
impl ControlDevice for Card {}

/// What is needed to ask the display controller which buffer is on the screen.
struct Watch {
    card: Card,
    crtc: crtc::Handle,
    at_start: Option<framebuffer::Handle>,
}

pub struct Screen {
    fb: File,
    pub width: u32,
    pub height: u32,
    line: usize,
    /// byte position of red, green and blue within a 4-byte pixel
    pos: [usize; 3],
    row: Vec<u8>,
    watch: Option<Watch>,
    pub path: String,
    /// rows the kernel refused, and the first reason
    pub write_errors: u32,
    pub first_error: Option<String>,
    last_fb: Option<framebuffer::Handle>,
    /// the framebuffer mapped into this process; the kernel notices which pages
    /// were touched and flushes exactly those (plain write() calls were seen to
    /// reach the screen only in part)
    map: Option<*mut u8>,
    /// the terminal, kept open in graphics mode
    _console: Option<File>,
}

/// RGBA (opaque) to the framebuffer's 4-byte pixel, `pos` = where red, green, blue go.
pub fn convert_row(src: &[u8], dst: &mut [u8], pos: [usize; 3]) {
    for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
        d[pos[0]] = s[0];
        d[pos[1]] = s[1];
        d[pos[2]] = s[2];
        // the fourth byte is padding (or alpha, which must then be opaque)
        let pad = 6 - pos[0] - pos[1] - pos[2];
        d[pad] = 255;
    }
}

fn ioctl_get<T>(fd: &File, req: u32, out: &mut T) -> Result<(), String> {
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), req as _, out as *mut T) };
    if r == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().to_string())
    }
}

/// The crtc the first connected screen is on, and its mode size.
fn find_crtc(card: &Card) -> Result<(crtc::Handle, (u32, u32)), String> {
    let res = card.resource_handles().map_err(|e| format!("resources: {e}"))?;
    for &c in res.connectors() {
        let Ok(info) = card.get_connector(c, false) else { continue };
        if info.modes().is_empty() || !matches!(info.state(), connector::State::Connected | connector::State::Unknown) {
            continue;
        }
        let mut crtc_h = None;
        if let Some(e) = info.current_encoder() {
            if let Ok(enc) = card.get_encoder(e) {
                crtc_h = enc.crtc();
            }
        }
        if crtc_h.is_none() {
            for &e in info.encoders() {
                if let Ok(enc) = card.get_encoder(e) {
                    if let Some(&c) = res.filter_crtcs(enc.possible_crtcs()).first() {
                        crtc_h = Some(c);
                        break;
                    }
                }
            }
        }
        if let Some(h) = crtc_h {
            let (w, hh) = info.modes()[0].size();
            return Ok((h, (w as u32, hh as u32)));
        }
    }
    Err("no connected screen".into())
}

/// Clear the text console and hide its cursor, before the first frame, so its
/// boot text and cursor are not drawn over the picture. Best effort.
///
/// Not the graphics mode a desktop uses: measured here, putting the terminal in
/// graphics mode and then exiting makes the kernel repaint the console, black,
/// over whatever is on the screen at that moment, which is the black gap this
/// program exists to avoid.
fn quiet_console() -> Option<File> {
    use std::io::Write;
    let _ = std::fs::write("/sys/class/graphics/fbcon/cursor_blink", "0");
    let mut t = std::fs::OpenOptions::new().write(true).open("/dev/tty0").ok()?;
    t.write_all(b"\x1b[2J\x1b[H\x1b[?25l").ok()?;
    Some(t)
}

impl Screen {
    pub fn open(fb_path: &str, card_hint: Option<&str>) -> Result<Screen, String> {
        let fb = std::fs::OpenOptions::new().read(true).write(true).open(fb_path).map_err(|e| format!("{fb_path}: {e}"))?;
        let mut var = FbVar::default();
        let mut fix = FbFix::default();
        ioctl_get(&fb, FBIOGET_VSCREENINFO, &mut var).map_err(|e| format!("FBIOGET_VSCREENINFO: {e}"))?;
        ioctl_get(&fb, FBIOGET_FSCREENINFO, &mut fix).map_err(|e| format!("FBIOGET_FSCREENINFO: {e}"))?;
        if var.bits_per_pixel != 32 {
            return Err(format!("{} bits per pixel (only 32 is drawn)", var.bits_per_pixel));
        }
        let offs = [var.red.offset, var.green.offset, var.blue.offset];
        if offs.iter().any(|o| o % 8 != 0 || *o > 24) || offs[0] == offs[1] || offs[1] == offs[2] || offs[0] == offs[2] {
            return Err(format!("pixel layout {offs:?} is not understood"));
        }
        let pos = [(offs[0] / 8) as usize, (offs[1] / 8) as usize, (offs[2] / 8) as usize];
        let line = fix.line_length as usize;
        if line < var.xres as usize * 4 {
            return Err(format!("line length {line} is shorter than {} pixels", var.xres));
        }

        // the display controller, only to ask which buffer is on the screen
        let mut watch = None;
        let candidates: Vec<String> = match card_hint {
            Some(h) => vec![h.to_string()],
            None => (0..4).map(|i| format!("/dev/dri/card{i}")).collect(),
        };
        for p in candidates {
            let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(&p) else { continue };
            let card = Card(f);
            // The first process to open a DRM device is made its master. We only ever ask
            // questions here, and the desktop (through seatd) must be able to become
            // master the moment it starts: let go at once.
            let _ = card.release_master_lock();
            if let Ok((c, (w, h))) = find_crtc(&card) {
                if (w, h) == (var.xres, var.yres) {
                    let at_start = card.get_crtc(c).ok().and_then(|i| i.framebuffer());
                    watch = Some(Watch { card, crtc: c, at_start });
                    break;
                }
            }
        }

        let console = quiet_console();
        let last_fb = watch.as_ref().and_then(|w| w.at_start);
        let need = line * var.yres as usize;
        let map = if fix.smem_len as usize >= need && need > 0 {
            let p = unsafe {
                libc::mmap(std::ptr::null_mut(), fix.smem_len as usize, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fb.as_raw_fd(), 0)
            };
            if p == libc::MAP_FAILED {
                None
            } else {
                Some(p as *mut u8)
            }
        } else {
            None
        };
        Ok(Screen {
            fb,
            width: var.xres,
            height: var.yres,
            line,
            pos,
            row: Vec::new(),
            watch,
            path: fb_path.to_string(),
            write_errors: 0,
            first_error: None,
            last_fb,
            map,
            _console: console,
        })
    }

    /// The line length and the pixel layout, for the log.
    pub fn layout(&self) -> String {
        format!(
            "line {} bytes, rgb at byte {:?}, {}, console {}",
            self.line,
            self.pos,
            if self.map.is_some() { "mapped" } else { "written with pwrite" },
            if self._console.is_some() { "cleared" } else { "left as it was" }
        )
    }

    /// Can this screen tell when the desktop has taken over?
    pub fn can_watch(&self) -> bool {
        self.watch.as_ref().map_or(false, |w| w.at_start.is_some())
    }

    /// Write a rectangle of an RGBA frame (opaque, `src_w` pixels wide).
    pub fn blit(&mut self, src: &[u8], src_w: u32, r: Region) {
        if r.w == 0 || r.h == 0 {
            return;
        }
        let w = (r.w.min(self.width.saturating_sub(r.x))) as usize;
        self.row.resize(w * 4, 0);
        for y in r.y..(r.y + r.h).min(self.height) {
            let s = &src[(y as usize * src_w as usize + r.x as usize) * 4..][..w * 4];
            if let Some(base) = self.map {
                // straight into the mapped framebuffer
                let dst = unsafe { std::slice::from_raw_parts_mut(base.add(y as usize * self.line + r.x as usize * 4), w * 4) };
                convert_row(s, dst, self.pos);
                continue;
            }
            convert_row(s, &mut self.row, self.pos);
            // pwrite: the kernel flushes it to the screen; a failed row is a row not drawn
            if let Err(e) = self.fb.write_all_at(&self.row, (y as usize * self.line + r.x as usize * 4) as u64) {
                self.write_errors += 1;
                if self.first_error.is_none() {
                    self.first_error = Some(format!("row {y} ({} bytes at x {}): {e}", self.row.len(), r.x));
                }
            }
        }
    }

    /// Ask the kernel to put what was just written on the screen now, not at its
    /// next deferred-io tick (50 ms or more): fsync on the framebuffer runs the
    /// pending flush at once.
    pub fn present(&self) {
        if self.map.is_some() {
            let _ = self.fb.sync_all();
        }
    }

    /// Is the picture on the screen still the one we began with? With no way
    /// to ask, always yes (the time limit ends it). A change is logged once.
    pub fn still_ours(&mut self) -> bool {
        let Some(w) = &self.watch else { return true };
        let Some(start) = w.at_start else { return true };
        match w.card.get_crtc(w.crtc) {
            Ok(info) => {
                let now = info.framebuffer();
                if now != self.last_fb {
                    crate::klog(&format!("the buffer on the screen changed: {:?} -> {:?} (it was {:?} at the start)", self.last_fb, now, Some(start)));
                    self.last_fb = now;
                }
                now == Some(start)
            }
            Err(_) => true,
        }
    }

    pub fn describe(&self) -> String {
        match &self.watch {
            Some(w) => match w.card.get_crtc(w.crtc) {
                Ok(i) => format!("crtc fb {:?}, at start {:?}", i.framebuffer(), w.at_start),
                Err(e) => format!("get_crtc: {e}"),
            },
            None => "no display controller to ask".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pixel_is_written_in_the_order_the_framebuffer_wants() {
        let src = [10u8, 20, 30, 255, 40, 50, 60, 255];
        // XRGB8888 on a little-endian machine: blue, green, red, pad
        let mut dst = [0u8; 8];
        convert_row(&src, &mut dst, [2, 1, 0]);
        assert_eq!(dst, [30, 20, 10, 255, 60, 50, 40, 255]);
        // the other usual layout: red, green, blue, pad
        convert_row(&src, &mut dst, [0, 1, 2]);
        assert_eq!(dst, [10, 20, 30, 255, 40, 50, 60, 255]);
        // an unusual one: pad first
        convert_row(&src, &mut dst, [1, 2, 3]);
        assert_eq!(dst, [255, 10, 20, 30, 255, 40, 50, 60]);
    }
}
