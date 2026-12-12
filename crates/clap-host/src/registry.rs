//! The process-wide CLAP registry: scan cache, leaked `PluginInfo`s, instantiation.

use crate::ffi::{Bundle, Instance, RawParam};
use crate::plugin::ClapPlugin;
use crate::scan as paths;
use crate::{ClapDescriptor, ClapError, parse_id};
use clap_sys::ext::params::{CLAP_PARAM_IS_ENUM, CLAP_PARAM_IS_HIDDEN, CLAP_PARAM_IS_READONLY, CLAP_PARAM_IS_STEPPED};
use soundcraft_dsp::{ParamInfo, Plugin, PluginInfo, Taper, Unit};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::SystemTime;

/// Most labels read for an enum parameter.
const MAX_CHOICES: f64 = 128.0;

#[derive(Default)]
struct Registry {
    scanned: Option<Vec<ClapDescriptor>>,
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
    files: HashMap<PathBuf, (Option<SystemTime>, Vec<ClapDescriptor>)>,
    /// Files the scans couldn't load: modified time and reason.
    failures: HashMap<PathBuf, (Option<SystemTime>, String)>,
}

fn registry() -> &'static Mutex<Registry> {
    static R: OnceLock<Mutex<Registry>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(Registry::default()))
}

/// Descriptors of every plugin in one `.clap` file or bundle.
pub fn load_bundle(path: &Path) -> Result<Vec<ClapDescriptor>, ClapError> {
    let b = Bundle::load(path)?;
    Ok(b.descriptors()
        .into_iter()
        .map(|d| ClapDescriptor {
            id: format!("{}{}", crate::ID_PREFIX, d.id),
            category: paths::category_from_features(&d.features),
            is_instrument: paths::is_instrument(&d.features),
            plugin_id: d.id,
            name: d.name,
            vendor: d.vendor,
            version: d.version,
            description: d.description,
            features: d.features,
            path: path.to_path_buf(),
        })
        .collect())
}

/// Scans `dirs` (uncached). Unloadable files are logged and skipped; the first plugin with a
/// given id wins.
pub fn scan_paths(dirs: &[PathBuf]) -> Vec<ClapDescriptor> {
    let mut out: Vec<ClapDescriptor> = Vec::new();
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

fn ensure_scanned(r: &mut Registry) -> &Vec<ClapDescriptor> {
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
fn merged(files: &HashMap<PathBuf, (Option<SystemTime>, Vec<ClapDescriptor>)>) -> Vec<ClapDescriptor> {
    let mut paths: Vec<&PathBuf> = files.keys().collect();
    paths.sort();
    let mut out: Vec<ClapDescriptor> = Vec::new();
    for d in paths.into_iter().flat_map(|p| files[p].1.iter()) {
        if !out.iter().any(|o| o.id == d.id) {
            out.push(d.clone());
        }
    }
    out.sort_by_key(|d| d.name.to_lowercase());
    out
}

/// Scans for new and changed files only, reading nothing already known and unchanged (everything on the first scan).
pub fn scan_new() -> Vec<ClapDescriptor> {
    let mut r = registry().lock().unwrap_or_else(PoisonError::into_inner);
    let known = r.scanned.is_some();
    scan_into(&mut r, known);
    r.scanned.clone().unwrap_or_default()
}

/// Reads one file again, whatever its modified time. Returns how many plugins it holds, or why it failed.
pub fn rescan_file(path: &Path) -> Result<usize, ClapError> {
    let mut r = registry().lock().unwrap_or_else(PoisonError::into_inner);
    ensure_scanned(&mut r);
    let stamp = modified(path);
    let result = load_bundle(path);
    record_rescan(&mut r, path, stamp, &result);
    result.map(|ds| ds.len())
}

/// Keeps what reading one file again found. Its plugins may start again: an earlier failure to start is forgotten.
fn record_rescan(r: &mut Registry, path: &Path, stamp: Option<SystemTime>, result: &Result<Vec<ClapDescriptor>, ClapError>) {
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

pub fn scan() -> Vec<ClapDescriptor> {
    let mut r = registry().lock().unwrap_or_else(PoisonError::into_inner);
    ensure_scanned(&mut r).clone()
}

pub fn cached() -> Option<Vec<ClapDescriptor>> {
    registry().lock().unwrap_or_else(PoisonError::into_inner).scanned.clone()
}

pub fn rescan() -> Vec<ClapDescriptor> {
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

fn param_info(inst: &Instance, p: &RawParam) -> ParamInfo {
    let stepped = p.flags & CLAP_PARAM_IS_STEPPED != 0;
    let is_enum = p.flags & CLAP_PARAM_IS_ENUM != 0;
    let (mut unit, mut choices): (Unit, &'static [&'static str]) = (Unit::None, &[]);
    if stepped && p.min == 0.0 && p.max == 1.0 && !is_enum {
        unit = Unit::Toggle;
    } else if stepped && p.min == 0.0 && p.max >= 1.0 && p.max <= MAX_CHOICES {
        let labels: Vec<&'static str> =
            (0..=p.max as u32).map(|i| leak(inst.value_text(p.id, f64::from(i)).unwrap_or_else(|| i.to_string()))).collect();
        unit = Unit::Choice;
        choices = Box::leak(labels.into_boxed_slice());
    }
    let name = match (p.module.is_empty(), p.name.is_empty()) {
        (_, true) => format!("Param {}", p.id),
        (true, false) => p.name.clone(),
        (false, false) => format!("{}/{}", p.module, p.name),
    };
    ParamInfo {
        id: leak(p.id.to_string()),
        name: leak(name),
        min: p.min as f32,
        max: p.max as f32,
        default: p.default as f32,
        unit,
        taper: Taper::Linear,
        choices,
    }
}

/// Builds and leaks the `PluginInfo` for one plugin type. Called at most once per id (cached).
fn build_info(d: &ClapDescriptor, inst: &Instance) -> &'static PluginInfo {
    let params: Vec<ParamInfo> =
        inst.params().iter().filter(|p| p.flags & (CLAP_PARAM_IS_HIDDEN | CLAP_PARAM_IS_READONLY) == 0).map(|p| param_info(inst, p)).collect();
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
fn instantiate_raw(id: &str) -> Result<(Instance, &'static PluginInfo), ClapError> {
    let plugin_id = parse_id(id).ok_or_else(|| ClapError::NotFound(id.to_string()))?;
    let desc = {
        let mut r = registry().lock().unwrap_or_else(PoisonError::into_inner);
        if r.failed.contains(id) {
            return Err(ClapError::Instantiate(plugin_id.to_string(), "failed before".into()));
        }
        ensure_scanned(&mut r).iter().find(|d| d.id == id).cloned().ok_or_else(|| ClapError::NotFound(id.to_string()))?
    };
    let made = Bundle::load(&desc.path).and_then(|b| b.instantiate(plugin_id));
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

pub fn instantiate(id: &str) -> Result<Box<dyn Plugin>, ClapError> {
    let (inst, info) = instantiate_raw(id)?;
    let mut p = ClapPlugin::new(inst, info);
    p.prepare(48_000.0, 1024, 2);
    Ok(Box::new(p))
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
    // Instantiate once to learn the parameters (CLAP exposes them only on an instance).
    instantiate_raw(id).ok().map(|(_, info)| info)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_a_file_again_lets_its_plugins_start_again() {
        let path = PathBuf::from("Fixed.clap");
        let d = ClapDescriptor {
            id: "clap:fixed".into(),
            plugin_id: "x".into(),
            description: String::new(),
            features: Vec::new(),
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
