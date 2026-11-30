//! Glyph rasterisation and text measurement.
//!
//! fontdue renders each glyph to an 8-bit coverage mask, which we blend into
//! the pixmap ourselves. That is all the text machinery a bar needs, and it
//! avoids pulling in pango/harfbuzz and their system dependencies — the shell
//! stays installable with nothing but cargo.

use std::collections::HashMap;

use fontdue::{Font, FontSettings};
use tiny_skia::{Color, PixmapMut};

/// Candidate faces, best first. Whichever exists on the system wins; the
/// Windows fallbacks matter because WSL can reach the host's font directory.
const REGULAR: &[&str] = &[
    "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/mnt/c/Windows/Fonts/segoeui.ttf",
];

const BOLD: &[&str] = &[
    "/usr/share/fonts/truetype/ubuntu/Ubuntu-B.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    "/mnt/c/Windows/Fonts/segoeuib.ttf",
];

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    ch: char,
    px: u32,
    bold: bool,
}

pub struct Text {
    regular: Font,
    bold: Option<Font>,
    /// Rasterised glyphs are reused across frames — the clock redraws every
    /// second and its digits never change shape.
    cache: HashMap<Key, (fontdue::Metrics, Vec<u8>)>,
}

fn load(paths: &[&str]) -> Option<Font> {
    for p in paths {
        if let Ok(bytes) = std::fs::read(p) {
            if let Ok(f) = Font::from_bytes(bytes, FontSettings::default()) {
                return Some(f);
            }
        }
    }
    None
}

impl Text {
    pub fn new() -> Option<Self> {
        Some(Self {
            regular: load(REGULAR)?,
            bold: load(BOLD),
            cache: HashMap::new(),
        })
    }

    fn face(&self, bold: bool) -> &Font {
        match (bold, &self.bold) {
            (true, Some(f)) => f,
            _ => &self.regular,
        }
    }

    fn glyph(&mut self, ch: char, px: f32, bold: bool) -> &(fontdue::Metrics, Vec<u8>) {
        let key = Key { ch, px: px.to_bits(), bold };
        if !self.cache.contains_key(&key) {
            let g = self.face(bold).rasterize(ch, px);
            self.cache.insert(key, g);
        }
        &self.cache[&key]
    }

    /// Whether a glyph is already rasterised, so drawing it can borrow it
    /// instead of copying it.
    fn has(&self, ch: char, px: f32, bold: bool) -> bool {
        self.cache.contains_key(&Key { ch, px: px.to_bits(), bold })
    }

    /// Advance width of `s`, in pixels.
    pub fn width(&self, s: &str, px: f32, bold: bool) -> f32 {
        let face = self.face(bold);
        s.chars()
            .map(|c| face.metrics(c, px).advance_width)
            .sum()
    }

    /// Draw `s` with its left edge at `x` and its baseline at `baseline`.
    pub fn draw(
        &mut self,
        pm: &mut PixmapMut,
        s: &str,
        x: f32,
        baseline: f32,
        px: f32,
        bold: bool,
        color: Color,
    ) {
        let (cw, ch) = (pm.width() as i32, pm.height() as i32);
        let (cr, cg, cb, ca) = (
            color.red(),
            color.green(),
            color.blue(),
            color.alpha(),
        );

        let mut pen = x;
        // Collect first: `glyph` borrows self mutably, and we also need the
        // face for advances.
        let plan: Vec<(char, f32)> = s
            .chars()
            .map(|c| {
                let adv = self.face(bold).metrics(c, px).advance_width;
                (c, adv)
            })
            .collect();

        for (c, advance) in plan {
            if c != ' ' {
                // Rasterised on first sight, then only ever borrowed. This used
                // to clone the glyph's bitmap for every character of every
                // string on every frame -- an allocation and a copy per letter --
                // which is most of what drawing text cost, and a panel that is
                // redrawn sixty times a second has a great deal of text.
                if !self.has(c, px, bold) {
                    self.glyph(c, px, bold);
                }
                let (m, bitmap) = &self.cache[&Key { ch: c, px: px.to_bits(), bold }];
                let gx = (pen + m.xmin as f32).round() as i32;
                // fontdue measures ymin up from the baseline; the pixmap's y
                // grows downward, hence the flip.
                let gy = (baseline - m.height as f32 - m.ymin as f32).round() as i32;

                let data = pm.data_mut();
                for row in 0..m.height as i32 {
                    let py = gy + row;
                    if py < 0 || py >= ch {
                        continue;
                    }
                    for col in 0..m.width as i32 {
                        let pxx = gx + col;
                        if pxx < 0 || pxx >= cw {
                            continue;
                        }
                        let cov = bitmap[(row as usize) * m.width + col as usize] as f32 / 255.0;
                        if cov <= 0.004 {
                            continue;
                        }
                        let a = cov * ca;
                        let i = ((py * cw + pxx) * 4) as usize;
                        // tiny_skia pixmaps are premultiplied RGBA8.
                        for (off, sc) in [(0, cr), (1, cg), (2, cb)] {
                            let dst = data[i + off] as f32 / 255.0;
                            data[i + off] = (((sc * a) + dst * (1.0 - a)) * 255.0 + 0.5) as u8;
                        }
                        let dst_a = data[i + 3] as f32 / 255.0;
                        data[i + 3] = ((a + dst_a * (1.0 - a)) * 255.0 + 0.5) as u8;
                    }
                }
            }
            pen += advance;
        }
    }
}
