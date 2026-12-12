//! The process-wide VST3 registry: scan cache, leaked `PluginInfo`s, instantiation.

use crate::ffi::{Bundle, Instance, PARAM_BYPASS, PARAM_HIDDEN, PARAM_READ_ONLY, RawParam};
use crate::plugin::Vst3Plugin;
use crate::scan as paths;
use crate::{AUDIO_MODULE_CLASS, Vst3Descriptor, Vst3Error, parse_id};
use soundcraft_dsp::{ParamInfo, Plugin, PluginInfo, Taper, Unit};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::SystemTime;

/// Most labels read for a stepped parameter (more steps are shown as a plain range).
const MAX_CHOICES: i32 = 128;

#[derive(Default)]
struct Registry {
    scanned: Option<Vec<Vst3Descriptor>>,
    /// Folders added with `add_search_dir`.
    extra_dirs: Vec<PathBuf>,
    /// The folders the user added (`set_search_dirs`), kept apart so setting them never drops the others.
    user_dirs: Vec<PathBuf>,
    /// One leaked `PluginInfo` per plugin type that was actually instantiated (bounded by the
    /// number of distinct installed plugins).
    infos: HashMap<String, &'static PluginInfo>,
    /// Ids that failed to instantiate (not retried every UI frame).
    failed: HashSet<String>,
    /// Each file the last scan read, with its modified time and the plugins in it, so a scan for new plugins reads
    /// only files that are new or changed.
    files: HashMap<PathBuf, (Option<SystemTime>, Vec<Vst3Descriptor>)>,
    /// Files the scans couldn't load: modified time and reason.
    failures: HashMap<PathBuf, (Option<SystemTime>, String)>,
}

fn registry() -> &'static Mutex<Registry> {
    static R: OnceLock<Mutex<Registry>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(Registry::default()))
}

/// Descriptors of every audio module class in one `.vst3`.
pub fn load_bundle(path: &Path) -> Result<Vec<Vst3Descriptor>, Vst3Error> {
    let b = Bundle::load(path)?;
    Ok(b.classes()
        .into_iter()
        .filter(|c| c.category == AUDIO_MODULE_CLASS)
        .map(|c| {
            let subs = paths::split_sub_categories(&c.sub_categories);
            let class_id = crate::ffi::hex(&c.cid);
            Vst3Descriptor {
                id: format!("{}{class_id}", crate::ID_PREFIX),
                category: paths::category_from_sub_categories(&subs),
                is_instrument: paths::is_instrument(&subs),
                class_id,
                name: if c.name.is_empty() { "VST3 plugin".to_string() } else { c.name },
                vendor: c.vendor,
                version: c.version,
                sdk_version: c.sdk_version,
                sub_categories: subs,
                path: path.to_path_buf(),
            }
        })
        .collect())
}

/// Scans `dirs` (uncached). Unloadable files are logged and skipped; the first plugin with a
/// given id wins.
pub fn scan_paths(dirs: &[PathBuf]) -> Vec<Vst3Descriptor> {
    let mut out: Vec<Vst3Descriptor> = Vec::new();
    for path in paths::find_bundles(dirs) {
        match load_bundle(&path) {
            Ok(ds) => {
                for d in ds {
                    if !out.iter().any(|o| o.id == d.id) {
                        out.push(d);
                    }
                }
            }
            Err(e) => log::warn!("{e}"),
        }
    }
    out.sort_by_key(|d| d.name.to_lowercase());
    out
}

/// Bumped each time the cached list changes: a scan, a rescan or an added folder.
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn changed() {
    GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

pub fn generation() -> u64 {
    GENERATION.load(std::sync::atomic::Ordering::Relaxed)
}

fn ensure_scanned(r: &mut Registry) -> &Vec<Vst3Descriptor> {
    if r.scanned.is_none() {
        scan_into(r, false);
    }
    r.scanned.get_or_insert_with(Vec::new)
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Scans the standard folders and the added ones into the registry. With `keep_known` a file read before whose
/// modified time hasn't changed is not read again (nor is one that failed before and hasn't changed).
fn scan_into(r: &mut Registry, keep_known: bool) {
    let mut dirs = paths::default_search_paths();
    dirs.extend(added(r));
    let (mut files, mut failures) = (HashMap::new(), HashMap::new());
    for path in paths::find_bundles(&dirs) {
        let stamp = modified(&path);
        if keep_known && stamp.is_some() {
            if let Some((s, ds)) = r.files.get(&path).filter(|(s, _)| *s == stamp) {
                files.insert(path, (*s, ds.clone()));
                continue;
            }
            if let Some(f) = r.failures.get(&path).filter(|(s, _)| *s == stamp) {
                failures.insert(path, f.clone());
                continue;
            }
        }
        match load_bundle(&path) {
            Ok(ds) => {
                files.insert(path, (stamp, ds));
            }
            Err(e) => {
                log::warn!("{e}");
                failures.insert(path, (stamp, e.to_string()));
            }
        }
    }
    (r.files, r.failures) = (files, failures);
    r.scanned = Some(merged(&r.files));
    changed();
}

/// One list from the files' plugins: the first file (by path) with a given id wins, sorted by name.
fn merged(files: &HashMap<PathBuf, (Option<SystemTime>, Vec<Vst3Descriptor>)>) -> Vec<Vst3Descriptor> {
    let mut paths: Vec<&PathBuf> = files.keys().collect();
    paths.sort();
    let mut out: Vec<Vst3Descriptor> = Vec::new();
    for d in paths.into_iter().flat_map(|p| files[p].1.iter()) {
        if !out.iter().any(|o| o.id == d.id) {
            out.push(d.clone());
        }
    }
    out.sort_by_key(|d| d.name.to_lowercase());
    out
}

/// Scans for new and changed files only, reading nothing already known and unchanged (everything on the first scan).
pub fn scan_new() -> Vec<Vst3Descriptor> {
    let mut r = registry().lock().unwrap_or_else(PoisonError::into_inner);
    let known = r.scanned.is_some();
    scan_into(&mut r, known);
    r.scanned.clone().unwrap_or_default()
}

/// Reads one file again, whatever its modified time. Returns how many plugins it holds, or why it failed.
pub fn rescan_file(path: &Path) -> Result<usize, Vst3Error> {
    let mut r = registry().lock().unwrap_or_else(PoisonError::into_inner);
    ensure_scanned(&mut r);
    let stamp = modified(path);
    let result = load_bundle(path);
    record_rescan(&mut r, path, stamp, &result);
    result.map(|ds| ds.len())
}

/// Keeps what reading one file again found. Its plugins may start again: an earlier failure to start is forgotten.
fn record_rescan(r: &mut Registry, path: &Path, stamp: Option<SystemTime>, result: &Result<Vec<Vst3Descriptor>, Vst3Error>) {
    let before: Vec<String> = r.files.get(path).map(|(_, ds)| ds.iter().map(|d| d.id.clone()).collect()).unwrap_or_default();
    for id in before.iter().chain(result.iter().flatten().map(|d| &d.id)) {
        r.failed.remove(id);
    }
    match result {
        Ok(ds) => {
            r.failures.remove(path);
            r.files.insert(path.to_path_buf(), (stamp, ds.clone()));
        }
        Err(e) => {
            r.files.remove(path);
            r.failures.insert(path.to_path_buf(), (stamp, e.to_string()));
        }
    }
    r.scanned = Some(merged(&r.files));
    changed();
}

/// Sets the folders searched on top of the standard ones. When they change after a scan, the new ones are scanned
/// and plugins only in removed ones leave the list.
pub fn set_search_dirs(dirs: Vec<PathBuf>) {
    let mut r = registry().lock().unwrap_or_else(PoisonError::into_inner);
    if r.user_dirs == dirs {
        return;
    }
    r.user_dirs = dirs;
    if r.scanned.is_some() {
        scan_into(&mut r, true);
    }
}

/// The standard folders, then the added ones.
pub fn search_dirs() -> (Vec<PathBuf>, Vec<PathBuf>) {
    let r = registry().lock().unwrap_or_else(PoisonError::into_inner);
    (paths::default_search_paths(), added(&r))
}

/// The added folders: `add_search_dir`'s, then the user's, each once.
fn added(r: &Registry) -> Vec<PathBuf> {
    let mut dirs = r.extra_dirs.clone();
    for d in &r.user_dirs {
        if !dirs.contains(d) {
            dirs.push(d.clone());
        }
    }
    dirs
}

/// The files the scans couldn't load, with the reason, by path.
pub fn scan_failures() -> Vec<(PathBuf, String)> {
    let r = registry().lock().unwrap_or_else(PoisonError::into_inner);
    let mut out: Vec<(PathBuf, String)> = r.failures.iter().map(|(p, (_, why))| (p.clone(), why.clone())).collect();
    out.sort();
    out
}

pub fn scan() -> Vec<Vst3Descriptor> {
    let mut r = registry().lock().unwrap_or_else(PoisonError::into_inner);
    ensure_scanned(&mut r).clone()
}

pub fn cached() -> Option<Vec<Vst3Descriptor>> {
    registry().lock().unwrap_or_else(PoisonError::into_inner).scanned.clone()
}

pub fn rescan() -> Vec<Vst3Descriptor> {
    let mut r = registry().lock().unwrap_or_else(PoisonError::into_inner);
    r.scanned = None;
    r.failed.clear();
    ensure_scanned(&mut r).clone()
}

pub fn add_search_dir(dir: &Path) -> usize {
    let mut r = registry().lock().unwrap_or_else(PoisonError::into_inner);
    if !r.extra_dirs.iter().any(|d| d == dir) {
        r.extra_dirs.push(dir.to_path_buf());
    }
    let found = scan_paths(&[dir.to_path_buf()]);
    let n = found.len();
    changed();
    let list = r.scanned.get_or_insert_with(Vec::new);
    for d in found {
        if !list.iter().any(|o| o.id == d.id) {
            list.push(d);
        }
    }
    n
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// Maps a VST3 unit label to a SoundCraft display unit.
pub(crate) fn unit_from_label(units: &str) -> Unit {
    match units.trim().to_ascii_lowercase().as_str() {
        "db" => Unit::Db,
        "hz" => Unit::Hz,
        "ms" => Unit::Ms,
        "%" => Unit::Percent,
        "s" | "sec" | "secs" | "seconds" => Unit::Seconds,
        "st" | "semi" | "semitones" => Unit::Semitones,
        "ct" | "cent" | "cents" => Unit::Cents,
        _ => Unit::None,
    }
}

fn param_info(inst: &Instance, p: &RawParam) -> ParamInfo {
    let name = if p.title.is_empty() { format!("Param {}", p.id) } else { p.title.clone() };
    let base = ParamInfo {
        id: leak(p.id.to_string()),
        name: leak(name),
        min: 0.0,
        max: 1.0,
        default: 0.0,
        unit: Unit::None,
        taper: Taper::Linear,
        choices: &[],
    };
    if p.step_count == 1 {
        return ParamInfo { unit: Unit::Toggle, default: p.default_normalized.round() as f32, ..base };
    }
    if (2..=MAX_CHOICES).contains(&p.step_count) {
        let steps = f64::from(p.step_count);
        let labels: Vec<&'static str> =
            (0..=p.step_count).map(|i| leak(inst.value_text(p.id, f64::from(i) / steps).unwrap_or_else(|| i.to_string()))).collect();
        return ParamInfo {
            max: p.step_count as f32,
            default: (p.default_normalized * steps).round() as f32,
            unit: Unit::Choice,
            choices: Box::leak(labels.into_boxed_slice()),
            ..base
        };
    }
    // Continuous (or too many steps for a menu): plain range from the controller.
    let unit = unit_from_label(&p.units);
    match (inst.to_plain(p.id, 0.0), inst.to_plain(p.id, 1.0)) {
        (Some(lo), Some(hi)) if hi > lo && (lo as f32).is_finite() && (hi as f32).is_finite() && (hi as f32) > (lo as f32) => {
            let default = inst.to_plain(p.id, p.default_normalized).map_or(lo, |d| d.clamp(lo, hi));
            // A logarithmic plugin mapping (frequency knobs) shows its geometric mean at mid travel.
            let taper = match inst.to_plain(p.id, 0.5) {
                Some(mid)
                    if lo > 0.0
                        && ((mid - (lo * hi).sqrt()).abs() <= 0.01 * (lo * hi).sqrt())
                        && (mid - (lo + hi) / 2.0).abs() > 0.01 * (hi - lo) =>
                {
                    Taper::Log
                }
                _ => Taper::Linear,
            };
            ParamInfo { min: lo as f32, max: hi as f32, default: default as f32, unit, taper, ..base }
        }
        _ => ParamInfo { default: p.default_normalized as f32, unit, ..base },
    }
}

/// Builds and leaks the `PluginInfo` for one plugin type. Called at most once per id (cached).
fn build_info(d: &Vst3Descriptor, inst: &Instance) -> &'static PluginInfo {
    let params: Vec<ParamInfo> =
        inst.params().iter().filter(|p| p.flags & (PARAM_HIDDEN | PARAM_READ_ONLY | PARAM_BYPASS) == 0).map(|p| param_info(inst, p)).collect();
    let short: String = d.name.chars().take(8).collect();
    Box::leak(Box::new(PluginInfo {
        id: leak(d.id.clone()),
        name: leak(d.name.clone()),
        short_name: leak(short),
        category: d.category,
        params: Box::leak(params.into_boxed_slice()),
        is_instrument: d.is_instrument,
        audiosuite: false,
    }))
}

/// Finds the descriptor, loads its binary and creates an instance plus its (cached) info.
fn instantiate_raw(id: &str) -> Result<(Instance, &'static PluginInfo), Vst3Error> {
    let cid = parse_id(id).ok_or_else(|| Vst3Error::NotFound(id.to_string()))?;
    let desc = {
        let mut r = registry().lock().unwrap_or_else(PoisonError::into_inner);
        if r.failed.contains(id) {
            return Err(Vst3Error::Instantiate(id.to_string(), "failed before".into()));
        }
        ensure_scanned(&mut r).iter().find(|d| d.id == id).cloned().ok_or_else(|| Vst3Error::NotFound(id.to_string()))?
    };
    let made = Bundle::load(&desc.path).and_then(|b| b.instantiate(&cid));
    let mut r = registry().lock().unwrap_or_else(PoisonError::into_inner);
    match made {
        Ok(inst) => {
            let info = match r.infos.get(id) {
                Some(i) => *i,
                None => {
                    let i = build_info(&desc, &inst);
                    r.infos.insert(id.to_string(), i);
                    i
                }
            };
            Ok((inst, info))
        }
        Err(e) => {
            r.failed.insert(id.to_string());
            Err(e)
        }
    }
}

pub fn instantiate(id: &str) -> Result<Box<dyn Plugin>, Vst3Error> {
    Ok(Box::new(instantiate_plugin(id)?))
}

pub fn instantiate_plugin(id: &str) -> Result<Vst3Plugin, Vst3Error> {
    let (inst, info) = instantiate_raw(id)?;
    let mut p = Vst3Plugin::new(inst, info);
    p.prepare(48_000.0, 1024, 2);
    Ok(p)
}

pub fn plugin_info(id: &str) -> Option<&'static PluginInfo> {
    parse_id(id)?;
    {
        let r = registry().lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(i) = r.infos.get(id) {
            return Some(*i);
        }
        if r.failed.contains(id) {
            return None;
        }
    }
    // Instantiate once to learn the parameters (VST3 exposes them only on a live controller).
    instantiate_raw(id).ok().map(|(_, info)| info)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_labels_map() {
        assert_eq!(unit_from_label("dB"), Unit::Db);
        assert_eq!(unit_from_label(" Hz "), Unit::Hz);
        assert_eq!(unit_from_label("%"), Unit::Percent);
        assert_eq!(unit_from_label("ms"), Unit::Ms);
        assert_eq!(unit_from_label("sec"), Unit::Seconds);
        assert_eq!(unit_from_label("cents"), Unit::Cents);
        assert_eq!(unit_from_label("st"), Unit::Semitones);
        assert_eq!(unit_from_label("furlongs"), Unit::None);
    }

    #[test]
    fn reading_a_file_again_lets_its_plugins_start_again() {
        let path = PathBuf::from("Fixed.vst3");
        let d = Vst3Descriptor {
            id: "vst3:fixed".into(),
            class_id: "X".into(),
            sdk_version: String::new(),
            sub_categories: Vec::new(),
            name: "Fixed".into(),
            vendor: String::new(),
            version: String::new(),
            category: soundcraft_dsp::Category::Other,
            is_instrument: false,
            path: path.clone(),
        };
        let mut r = Registry::default();
        r.files.insert(path.clone(), (None, vec![d.clone()]));
        r.failed.insert(d.id.clone());
        record_rescan(&mut r, &path, None, &Ok(vec![d.clone()]));
        assert!(!r.failed.contains(&d.id), "a working copy read again is tried again, not refused as failed before");
    }
}
