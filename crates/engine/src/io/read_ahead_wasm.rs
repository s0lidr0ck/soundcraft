//! The browser plays nothing from disk and has no threads to read with: no file is opened ahead.

use super::overviews::Overviews;
use super::{Arc, Path, PathBuf, Result, SourceAudio};
use std::sync::atomic::AtomicUsize;

pub(super) struct LongFile {
    pub key: PathBuf,
    pub path: PathBuf,
}

pub(super) struct HowToOpen<'a> {
    pub rate: u32,
    pub min_samples: u64,
    pub overviews: Option<&'a Overviews>,
}

pub(super) struct ReadAhead;

impl ReadAhead {
    pub(super) fn start<'s, 'e>(
        _: &'s std::thread::Scope<'s, 'e>,
        _: &'e [LongFile],
        _: HowToOpen<'e>,
        _: &'e AtomicUsize,
        _: &'e (dyn Fn() -> bool + Sync),
    ) -> ReadAhead {
        ReadAhead
    }

    pub(super) fn wait_for(&mut self, _: &Path, _: impl FnMut(PathBuf, Arc<SourceAudio>), _: impl Fn() -> Result<()>) -> Result<()> {
        Ok(())
    }
}
