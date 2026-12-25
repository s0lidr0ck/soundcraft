//! Opens the long files of a session several at a time. One played from disk is read from start
//! to end when its waveform overview isn't kept yet, which is mostly work for the processor.

use super::overviews::Overviews;
use super::{Arc, Path, PathBuf, Result, SourceAudio};
use crate::file_access;
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread::{Builder, Scope};
use std::time::Duration;

/// The most files read at once. Each holds a part of its file in memory.
const MOST: usize = 4;
/// How often the wait for a file looks whether to go on.
const LOOK: Duration = Duration::from_millis(50);

/// A long file of a session.
pub(super) struct LongFile {
    /// Its [`super::file_key`].
    pub key: PathBuf,
    pub path: PathBuf,
}

/// How the files are opened, as [`super::session::stream_file`] would.
#[derive(Clone, Copy)]
pub(super) struct HowToOpen<'a> {
    pub rate: u32,
    pub min_samples: u64,
    pub overviews: Option<&'a Overviews>,
}

/// The files being opened by other threads.
pub(super) struct ReadAhead {
    waiting: HashSet<PathBuf>,
    opened: Receiver<(PathBuf, Option<Arc<SourceAudio>>)>,
}

impl ReadAhead {
    /// Starts opening `files`, until `stop` says to give up. A single file, or a computer with one
    /// core, gains nothing from it: then none are.
    pub(super) fn start<'s, 'e>(
        scope: &'s Scope<'s, 'e>,
        files: &'e [LongFile],
        how: HowToOpen<'e>,
        next: &'e AtomicUsize,
        stop: &'e (dyn Fn() -> bool + Sync),
    ) -> ReadAhead {
        let (tx, opened) = channel();
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        let threads = cores.min(MOST).min(files.len());
        let roots = file_access::current();
        let turns = soundcraft_mix::ReadTurns::default();
        let mut started = 0;
        for _ in 0..if threads > 1 { threads } else { 0 } {
            let (tx, roots, turns) = (tx.clone(), roots.clone(), turns.clone());
            let work = move || {
                while let Some(file) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                    // One that fails is opened again by whoever waits for it, who says why.
                    let audio = file_access::confine(roots.as_ref(), || open(&file.path, how, &turns, stop)).ok().flatten();
                    if stop() || tx.send((file.key.clone(), audio)).is_err() {
                        return;
                    }
                }
            };
            started += usize::from(Builder::new().name("soundcraft-open".into()).spawn_scoped(scope, work).is_ok());
        }
        let waiting = if started > 0 { files.iter().map(|f| f.key.clone()).collect() } else { HashSet::new() };
        ReadAhead { waiting, opened }
    }

    /// Waits until the file `key` is opened, if it is one of them, and hands every file opened so
    /// far to `keep`. `check` is asked now and then whether to go on waiting.
    pub(super) fn wait_for(&mut self, key: &Path, mut keep: impl FnMut(PathBuf, Arc<SourceAudio>), check: impl Fn() -> Result<()>) -> Result<()> {
        while self.waiting.contains(key) {
            check()?;
            match self.opened.recv_timeout(LOOK) {
                Ok((key, audio)) => {
                    self.waiting.remove(&key);
                    if let Some(audio) = audio {
                        keep(key, audio);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => self.waiting.clear(),
            }
        }
        Ok(())
    }
}

fn open(
    path: &Path,
    how: HowToOpen<'_>,
    turns: &soundcraft_mix::ReadTurns,
    stop: &dyn Fn() -> bool,
) -> std::result::Result<Option<Arc<SourceAudio>>, String> {
    let store = how.overviews.map(|o| o.file_of(path));
    let store = store.as_ref().map(|s| s as &dyn soundcraft_mix::OverviewStore);
    soundcraft_mix::open_streamed_in_turns(path, how.rate, how.min_samples, store, turns, stop)
}
