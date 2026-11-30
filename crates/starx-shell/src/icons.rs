//! Application icons, as the applications themselves ship them.
//!
//! The alternative was drawing a lookalike of every logo, which is both a lot
//! of work and somebody else's trademark. Programs already ship their own
//! artwork; a desktop's job is to find it.
//!
//! Three places have to be searched, because software arrives three ways here:
//! an icon theme for anything installed from a package, `/usr/share/pixmaps`
//! for older packages that never moved, and the application's own directory for
//! the ones installed from a tarball — which on this machine is Firefox and VS
//! Code, the two whose icons are most recognisable and so most worth getting
//! right.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use tiny_skia::{FilterQuality, Pixmap, PixmapPaint, Rect, Transform};

/// Sizes to look for, best first.
///
/// Bigger than needed and scaled down beats smaller and scaled up: these are
/// drawn at around 30px, and a 48px source downsamples cleanly while a 16px
/// one turns to mush.
const SIZES: [&str; 8] = ["64x64", "48x48", "96x96", "128x128", "256x256", "32x32", "24x24", "16x16"];

fn icon_dirs() -> Vec<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    [
        format!("{home}/.local/share/icons"),
        format!("{home}/.icons"),
        "/usr/local/share/icons".to_string(),
        "/usr/share/icons".to_string(),
    ]
    .into_iter()
    .map(PathBuf::from)
    .filter(|p| p.is_dir())
    .collect()
}

/// Themes to search, in order. Whatever else is installed comes after the two
/// that are always there, so a machine with a custom theme still resolves.
fn themes(dir: &Path) -> Vec<String> {
    let mut out = vec!["hicolor".to_string(), "Adwaita".to_string()];
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if let Some(n) = e.file_name().to_str() {
                if !out.iter().any(|t| t == n) {
                    out.push(n.to_string());
                }
            }
        }
    }
    out
}

/// Find the file for an icon name, or a path if that is what was given.
pub fn resolve(name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }

    // A .desktop Icon= may be an absolute path, and our own launcher list uses
    // paths for the tarball installs. Expand ~ the same way exec entries do.
    if name.starts_with('/') || name.starts_with("~/") {
        let p = PathBuf::from(crate::sys::expand(name));
        return p.is_file().then_some(p);
    }

    for dir in icon_dirs() {
        for theme in themes(&dir) {
            for size in SIZES {
                // Two layouts are in the wild: size/apps and apps/size.
                for rel in [
                    format!("{theme}/{size}/apps/{name}.png"),
                    format!("{theme}/apps/{size}/{name}.png"),
                ] {
                    let p = dir.join(rel);
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
        }
    }

    for p in [
        format!("/usr/share/pixmaps/{name}.png"),
        format!("/usr/share/icons/{name}.png"),
    ] {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }

    None
}

/// Decode a PNG into a pixmap tiny-skia can draw.
fn load(path: &Path) -> Option<Pixmap> {
    let file = std::fs::File::open(path).ok()?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    // Icon themes are full of palette PNGs — foot and gvim on this machine, and
    // most of hicolor. Expanding them to 8-bit colour here means the match
    // below only has to know about two layouts instead of five.
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;

    let (w, h) = (info.width, info.height);
    let mut pm = Pixmap::new(w, h)?;
    let dst = pm.pixels_mut();

    // PNG carries straight alpha; tiny-skia works premultiplied. Converting
    // here rather than at draw time means it happens once per icon.
    match info.color_type {
        png::ColorType::Rgba => {
            for (i, px) in buf.chunks_exact(4).take(dst.len()).enumerate() {
                dst[i] = tiny_skia::PremultipliedColorU8::from_rgba(
                    (px[0] as u16 * px[3] as u16 / 255) as u8,
                    (px[1] as u16 * px[3] as u16 / 255) as u8,
                    (px[2] as u16 * px[3] as u16 / 255) as u8,
                    px[3],
                )?;
            }
        }
        png::ColorType::Rgb => {
            for (i, px) in buf.chunks_exact(3).take(dst.len()).enumerate() {
                dst[i] = tiny_skia::PremultipliedColorU8::from_rgba(px[0], px[1], px[2], 255)?;
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for (i, px) in buf.chunks_exact(2).take(dst.len()).enumerate() {
                let v = (px[0] as u16 * px[1] as u16 / 255) as u8;
                dst[i] = tiny_skia::PremultipliedColorU8::from_rgba(v, v, v, px[1])?;
            }
        }
        png::ColorType::Grayscale => {
            for (i, px) in buf.chunks_exact(1).take(dst.len()).enumerate() {
                dst[i] = tiny_skia::PremultipliedColorU8::from_rgba(px[0], px[0], px[0], 255)?;
            }
        }
        // Indexed is expanded by the transformation above, so nothing reaches
        // here in practice.
        png::ColorType::Indexed => return None,
    }
    Some(pm)
}

/// Icons already found and decoded.
///
/// The miss is cached too: resolving walks a few dozen directories, and an
/// application with no icon would otherwise pay that on every single frame the
/// menu is open.
#[derive(Default)]
pub struct Icons {
    cache: HashMap<String, Option<Pixmap>>,
}

impl Icons {
    /// The first of these names that resolves to an icon.
    pub fn get(&mut self, names: &[&str]) -> Option<&Pixmap> {
        let key = names.join("\u{1}");
        if !self.cache.contains_key(&key) {
            let found = names
                .iter()
                .filter(|n| !n.is_empty())
                .find_map(|n| resolve(n))
                .and_then(|p| load(&p));
            self.cache.insert(key.clone(), found);
        }
        self.cache.get(&key).and_then(|o| o.as_ref())
    }

    /// Draw an icon to fit `r`, centred, preserving its aspect ratio.
    pub fn draw(&mut self, pm: &mut Pixmap, r: Rect, names: &[&str]) -> bool {
        self.draw_alpha(pm, r, names, 1.0)
    }

    /// The same, at a given opacity. For anything that is fading in or out: an
    /// icon cannot be faded after the fact, because by then it is pixels.
    pub fn draw_alpha(&mut self, pm: &mut Pixmap, r: Rect, names: &[&str], alpha: f32) -> bool {
        let Some(icon) = self.get(names) else { return false };
        if alpha <= 0.004 {
            return true;
        }
        let (iw, ih) = (icon.width() as f32, icon.height() as f32);
        if iw <= 0.0 || ih <= 0.0 {
            return false;
        }
        let scale = (r.width() / iw).min(r.height() / ih);
        let (dw, dh) = (iw * scale, ih * scale);
        let (dx, dy) = (r.left() + (r.width() - dw) / 2.0, r.top() + (r.height() - dh) / 2.0);

        pm.draw_pixmap(
            0,
            0,
            icon.as_ref(),
            &PixmapPaint {
                quality: FilterQuality::Bilinear,
                opacity: alpha.clamp(0.0, 1.0),
                ..Default::default()
            },
            // Scale first, then place: draw_pixmap's integer position is in
            // destination space, so the translation has to be part of the
            // transform to land on a fractional centre.
            Transform::from_scale(scale, scale).post_translate(dx, dy),
            None,
        );
        true
    }
}
