//! Plugin thumbnails in the UI: `ui.plugin_thumbnail` captures a plugin's open editor window and
//! keeps it as the plugin's picture (through the engine's `plugins.set_thumbnail`), and the grids
//! draw the kept pictures. The pictures are the user's own grabs of their own plugins, kept in the
//! settings folder on this machine only.
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use soundcraft_model::TrackId;

use crate::SoundApp;

/// `ui.plugin_thumbnail {track?, slot}`: captures the open editor of the plugin in that insert slot
/// (`slot: "instrument"` for the track's instrument; `track` defaults to the selected one) and keeps
/// it as the plugin's thumbnail. → `{plugin, thumbnail: path}`.
pub(crate) fn command(app: &mut SoundApp, p: &Value) -> Result<Value, String> {
    const ID: &str = "ui.plugin_thumbnail";
    let track = match p.get("track").and_then(Value::as_u64) {
        Some(t) => TrackId(t),
        None => *app.engine.target_tracks().first().ok_or(format!("{ID}: `track` required (no track is selected)"))?,
    };
    let slot = match p.get("slot") {
        Some(Value::String(s)) if s == "instrument" => soundcraft_mix::INSTRUMENT_SLOT,
        Some(v) => v.as_u64().and_then(|s| usize::try_from(s).ok()).ok_or(format!("{ID}: `slot` must be a slot number or \"instrument\""))?,
        None => return Err(format!("{ID}: `slot` required")),
    };
    let t = app.engine.session().track(track).ok_or_else(|| format!("{ID}: no track {}", track.0))?;
    let plugin = if slot == soundcraft_mix::INSTRUMENT_SLOT {
        t.instrument.as_ref().map(|i| i.plugin.clone())
    } else {
        t.mixer.inserts.get(slot).cloned().flatten().map(|i| i.plugin)
    }
    .ok_or_else(|| format!("{ID}: that slot on {} has no plugin", t.name))?;
    let player = app.player.as_ref().ok_or(format!("{ID}: the audio engine is off, so no plugin window is open"))?;
    let shot = player.capture_editor(track, slot).map_err(|e| format!("{ID}: {e}"))?;
    let picture =
        image::RgbaImage::from_raw(shot.width, shot.height, shot.rgba).ok_or_else(|| format!("{ID}: the plugin's window gave a broken picture"))?;
    if blank(&picture) {
        // A window that hasn't drawn yet reads as one colour: saying so beats keeping an empty tile.
        return Err(format!("{ID}: the plugin's window shows no picture yet; try again once it has drawn"));
    }
    let dir = app.engine.settings_dir().map(Path::to_path_buf).ok_or(format!("{ID}: there is no settings folder to keep thumbnails in"))?;
    // Handed to the engine's command as a file, which it reads, scales and keeps; removed after.
    let folder = soundcraft_engine::plugin_thumbnails::folder(&dir);
    std::fs::create_dir_all(&folder).map_err(|e| format!("{ID}: {}: {e}", folder.display()))?;
    let grab = folder.join(format!(".capture-{}.png", std::process::id()));
    picture.save_with_format(&grab, image::ImageFormat::Png).map_err(|e| format!("{ID}: {}: {e}", grab.display()))?;
    let stored = app.run("plugins.set_thumbnail", json!({"plugin": plugin, "file": grab.display().to_string()}));
    let _ = std::fs::remove_file(&grab);
    let v = stored?;
    app.ui.status =
        crate::localized_format!("Thumbnail kept for {plugin}", plugin = crate::mix_window::plugin_info(&plugin).map_or(plugin.as_str(), |i| i.name));
    Ok(v)
}

/// One colour from edge to edge: nothing drawn.
fn blank(picture: &image::RgbaImage) -> bool {
    let mut px = picture.pixels();
    let Some(first) = px.next() else { return true };
    px.all(|p| p == first)
}

/// The kept thumbnails as textures, loaded once each after the plugin list is read again.
#[derive(Clone, Default)]
pub struct Thumbs {
    textures: HashMap<PathBuf, Option<egui::TextureHandle>>,
}

impl std::fmt::Debug for Thumbs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Thumbs").field("loaded", &self.textures.len()).finish()
    }
}

impl Thumbs {
    /// Drops every texture, so pictures replaced or removed meanwhile are read again.
    pub(crate) fn clear(&mut self) {
        self.textures.clear();
    }

    /// The texture for the picture at `path`, read the first time it is asked for; `None` when it
    /// can't be read (the tile is drawn without it).
    pub(crate) fn get(&mut self, ctx: &egui::Context, path: &Path) -> Option<egui::TextureHandle> {
        self.textures
            .entry(path.to_path_buf())
            .or_insert_with(|| {
                let picture = image::open(path).ok()?.to_rgba8();
                let size = [picture.width() as usize, picture.height() as usize];
                let color = egui::ColorImage::from_rgba_unmultiplied(size, picture.as_raw());
                Some(ctx.load_texture(format!("plugin-thumbnail:{}", path.display()), color, egui::TextureOptions::LINEAR))
            })
            .clone()
    }
}

/// Paints `tex` over `rect`, filling it (cropped to keep its aspect) with rounded corners.
pub(crate) fn paint(painter: &egui::Painter, rect: egui::Rect, tex: &egui::TextureHandle, rounding: f32) {
    let [w, h] = tex.size();
    if w == 0 || h == 0 {
        return;
    }
    let (img, area) = (w as f32 / h as f32, rect.width() / rect.height().max(1.0));
    // Crop the picture's longer side so it covers the tile without stretching.
    let uv = if img > area {
        let keep = area / img;
        egui::Rect::from_min_max(egui::pos2((1.0 - keep) / 2.0, 0.0), egui::pos2((1.0 + keep) / 2.0, 1.0))
    } else {
        let keep = img / area;
        egui::Rect::from_min_max(egui::pos2(0.0, (1.0 - keep) / 2.0), egui::pos2(1.0, (1.0 + keep) / 2.0))
    };
    painter.add(egui::epaint::RectShape::filled(rect, rounding, egui::Color32::WHITE).with_texture(tex.id(), uv));
}
