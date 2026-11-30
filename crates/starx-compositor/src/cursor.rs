//! The mouse pointer.
//!
//! A compositor draws its own cursor — nothing else will. Starx had no cursor
//! element at all, which cost nothing under a nested session (the host draws
//! its own pointer over the window) and meant no visible pointer whatsoever on
//! real hardware and in a VM.
//!
//! Drawn from a bitmap rather than loaded from an X cursor theme. A theme is a
//! pile of files that may or may not be installed, in a format that needs a
//! parser, to produce one small arrow; and a pointer that fails to appear
//! because a theme was missing would be the same bug over again.

/// The classic arrow, one character per pixel.
///
/// `o` is the outline, `*` the fill, `.` transparent. The outline matters more
/// than it looks: a white arrow alone disappears over a white page, and a black
/// one disappears over a dark desktop.
const ARROW: &[&str] = &[
    "o...........",
    "oo..........",
    "o*o.........",
    "o**o........",
    "o***o.......",
    "o****o......",
    "o*****o.....",
    "o******o....",
    "o*******o...",
    "o********o..",
    "o*********o.",
    "o******oooo.",
    "o***o**o....",
    "o**o.o**o...",
    "oo*o..o**o..",
    "o.o...o**o..",
    "......o**o..",
    ".......ooo..",
];

/// How many screen pixels one bitmap pixel becomes.
///
/// The bitmap is 12x18, which is the size cursors were when screens were 800
/// pixels wide. Doubling puts it at 24x36, which is what everything else uses
/// now.
const SCALE: i32 = 2;

/// Where the point of the arrow is, in the drawn image.
///
/// The hotspot is the pixel the pointer actually points at. It is the top-left
/// of this bitmap, so it stays at the origin whatever the scale.
pub const HOTSPOT: (i32, i32) = (0, 0);

/// Build the pointer as premultiplied BGRA, the same layout the shadows use.
pub fn generate() -> (Vec<u8>, i32, i32) {
    let bw = ARROW.iter().map(|r| r.len()).max().unwrap_or(0) as i32;
    let bh = ARROW.len() as i32;
    let (w, h) = (bw * SCALE, bh * SCALE);

    let mut buf = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        let row = ARROW[(y / SCALE) as usize].as_bytes();
        for x in 0..w {
            let i = (x / SCALE) as usize;
            let c = if i < row.len() { row[i] } else { b'.' };
            // Premultiplied, so an opaque white stays 255 across the board and
            // a transparent pixel is four zeroes rather than white-with-no-alpha
            // (which fringes pale when the texture is filtered).
            let (b, g, r, a) = match c {
                b'*' => (255u8, 255u8, 255u8, 255u8),
                b'o' => (0, 0, 0, 255),
                _ => (0, 0, 0, 0),
            };
            buf.push(b);
            buf.push(g);
            buf.push(r);
            buf.push(a);
        }
    }
    (buf, w, h)
}
