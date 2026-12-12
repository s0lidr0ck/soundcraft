//! Plugin thumbnails: one small PNG per plugin, kept in the settings folder's `plugin-thumbnails`
//! folder. The picture is the user's own capture of the plugin's window (or a picture they
//! imported); it never leaves this machine.
//!
//! Every file read here is hostile input: its size and its dimensions are capped before it is
//! decoded, and a picture that fails any check leaves the stored thumbnail as it was.
use std::io::Cursor;
use std::path::{Path, PathBuf};

use image::{ImageReader, Limits, RgbaImage, imageops::FilterType};

/// The largest stored thumbnail; a picture is scaled down to fit, its aspect kept.
pub const MAX_WIDTH: u32 = 320;
pub const MAX_HEIGHT: u32 = 200;
/// The largest file `import` reads, and the largest picture it decodes.
const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_SIDE: u32 = 8192;

/// The folder the thumbnails are kept in.
pub fn folder(settings: &Path) -> PathBuf {
    settings.join("plugin-thumbnails")
}

/// A plugin id as a file name: anything but letters, digits, `.`, `-` and `_` becomes `_`.
pub fn file_name(plugin: &str) -> String {
    let stem: String = plugin.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' }).collect();
    // A Windows device name (`CON`, `COM1`…) is no file name there, whatever follows it.
    let stem = if crate::file_access::is_device_name(&stem) { format!("_{stem}") } else { stem };
    format!("{stem}.png")
}

/// Where `plugin`'s thumbnail is kept.
pub fn path(settings: &Path, plugin: &str) -> PathBuf {
    folder(settings).join(file_name(plugin))
}

/// `plugin`'s thumbnail, when it has one (and the automation read root lets us see it).
pub fn existing(settings: &Path, plugin: &str) -> Option<PathBuf> {
    let p = path(settings, plugin);
    crate::io::file_found(&p).then_some(p)
}

/// The size a `width`×`height` picture is stored at: scaled down to fit, never up.
pub fn fit(width: u32, height: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (0, 0);
    }
    let scale = (f64::from(MAX_WIDTH) / f64::from(width)).min(f64::from(MAX_HEIGHT) / f64::from(height)).min(1.0);
    let side = |v: u32| ((f64::from(v) * scale).round() as u32).max(1);
    (side(width), side(height))
}

/// Reads a PNG (or another format the `image` build reads) for a thumbnail.
pub fn import(file: &Path) -> Result<RgbaImage, String> {
    let bytes = crate::io::read_file_capped(file, MAX_FILE_BYTES).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(format!("`{}` is too large for a thumbnail ({} MB at most)", file.display(), MAX_FILE_BYTES / (1024 * 1024)));
    }
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(|e| format!("`{}` can't be read: {e}", file.display()))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_FILE_BYTES * 8);
    reader.limits(limits);
    let picture = reader.decode().map_err(|e| format!("`{}` is not a picture SoundCraft can read: {e}", file.display()))?;
    Ok(picture.to_rgba8())
}

/// Scales `picture` to fit and writes it as `plugin`'s thumbnail, replacing the old one only once
/// the new file is complete. Returns where it was written.
pub fn store(settings: &Path, plugin: &str, picture: &RgbaImage) -> Result<PathBuf, String> {
    let (w, h) = fit(picture.width(), picture.height());
    if w == 0 {
        return Err("the picture is empty".into());
    }
    let small = if (w, h) == picture.dimensions() { picture.clone() } else { image::imageops::resize(picture, w, h, FilterType::Triangle) };
    let mut png = Vec::new();
    small.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).map_err(|e| format!("the thumbnail can't be made: {e}"))?;
    let target = path(settings, plugin);
    crate::io::make_dir(folder(settings)).map_err(|e| e.to_string())?;
    let part = folder(settings).join(format!("{}.part", file_name(plugin)));
    crate::io::replace_file(&part, &target, &png).map_err(|e| e.to_string())?;
    Ok(target)
}

/// Removes `plugin`'s thumbnail. `Ok(false)` when it had none.
pub fn clear(settings: &Path, plugin: &str) -> Result<bool, String> {
    crate::io::remove_path(path(settings, plugin)).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_is_scaled_down_to_fit_with_its_aspect_kept_and_never_up() {
        for (w, h) in [(1200, 800), (300, 900), (4000, 50), (100, 60)] {
            let (fw, fh) = fit(w, h);
            assert!(fw <= MAX_WIDTH && fh <= MAX_HEIGHT, "{w}x{h} -> {fw}x{fh}");
            assert!(fw <= w && fh <= h, "never scaled up: {w}x{h} -> {fw}x{fh}");
            let (a, b) = (f64::from(w) / f64::from(h), f64::from(fw) / f64::from(fh));
            assert!((a - b).abs() / a < 0.05 || fh == 1 || fw == 1, "aspect kept: {w}x{h} -> {fw}x{fh}");
        }
    }

    #[test]
    fn plugin_ids_make_file_names_that_stay_in_the_folder() {
        for id in ["../../evil", "com.maker/thing", "a:b", "CON"] {
            let p = path(Path::new("settings"), id);
            assert_eq!(p.parent(), Some(folder(Path::new("settings")).as_path()), "{id}");
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            assert!(!crate::file_access::is_device_name(&name), "{id} -> {name}");
        }
    }
}
