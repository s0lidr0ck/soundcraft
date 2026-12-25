//! Crash-recovery copies of open sessions, one folder each, written in the background, and the
//! recovery of the ones left behind with unsaved work.

use crate::io::{
    MidiLeft, MidiRecording, MidiTakeEvent, Recording, followed_from, name_part, open_session_linked, sanitize_name, take_file, take_header,
    take_name, take_part,
};
use crate::{Engine, EngineError, Result};
use craft_audio::{BitDepth, EncodeOptions};
use folder::Folder;
use soundcraft_model::{Session, Source, SourceAudio, SourceId, TrackId};
use soundcraft_time::{MAX_POSITION, Samples};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime};

use midi_log::MidiLog;

const SESSION: &str = "session.scraft";
const ORIGIN: &str = "origin";
/// The length of the session file `ORIGIN` names, as it was when the folder was written.
const ORIGIN_LEN: &str = "origin-length";
/// The [`Anchor`]s of the snapshot in the folder and the one written before it.
const LINKS: &str = "links";
const LOCK: &str = "lock";
/// In a folder [`retire`] kept: it is never offered or deleted again.
const KEPT: &str = "kept";
/// The plan of a recording still running when the folder was written.
const RECORDING: &str = "recording.json";
/// The key in [`RECORDING`] that marks a plan a Stop the user asked for kept.
const STOPPED_PLAN: &str = "stopped";
/// The folders that recording's session has recorded into since it started: saving the session
/// somewhere else meanwhile leaves the running takes where they were begun.
const TAKE_FOLDERS: &str = "take-folders.json";
/// While changes keep coming, the newest is written at most this often.
const INTERVAL: Duration = Duration::from_secs(1);
const STOPPED: &str = "the autosave thread stopped";

/// Writes autosaves on a thread of its own, so the UI never waits on the disk.
pub struct Autosaver {
    jobs: Option<Sender<Job>>,
    thread: Option<std::thread::JoinHandle<()>>,
    failure: Arc<Mutex<Option<String>>>,
    kept: Arc<Mutex<Option<PathBuf>>>,
}

enum Job {
    Write(Arc<Session>, Option<String>, Option<(Recording, bool)>),
    MidiPass(Box<MidiRecording>),
    Midi(Vec<MidiTakeEvent>, Samples),
    MidiLeft(TrackId, MidiLeft),
    MidiState(u64, Option<soundcraft_time::Range>),
    MidiPlaced,
    /// Done with the session's folder: keep it for the next launch, or delete it.
    Close(bool),
    Flush(Sender<std::result::Result<(), String>>),
}

impl Autosaver {
    /// A writer for autosave folders under `root`.
    pub fn new(root: PathBuf) -> Autosaver {
        let (tx, rx) = channel();
        let failure = Arc::new(Mutex::new(None));
        let kept = Arc::new(Mutex::new(None));
        let writer = Writer {
            root,
            failure: Arc::clone(&failure),
            kept: Arc::clone(&kept),
            folder: None,
            pending: None,
            again: false,
            take_folders: Vec::new(),
            midi: Vec::new(),
            midi_passes: 0,
            midi_held: 0,
            midi_stale: Vec::new(),
            last: None,
            written: Ok(()),
        };
        let thread = std::thread::Builder::new().name("soundcraft-autosave".into()).spawn(move || writer.run(&rx));
        if let Err(e) = &thread {
            report(&failure, format!("{STOPPED}: {e}"));
        }
        Autosaver { jobs: Some(tx), thread: thread.ok(), failure, kept }
    }

    /// Autosave `session`, opened from the session file `origin`, soon, with the plan of the
    /// recording running in it.
    pub fn write(&self, session: Arc<Session>, origin: Option<String>, recording: Option<Recording>) {
        self.write_plan(session, origin, recording, false);
    }

    /// [`Self::write`], saying whether `recording` is a plan a Stop the user asked for kept (a take
    /// Stop couldn't read): recovery then places it by the Stop's rule, not as a take cut off.
    pub fn write_plan(&self, session: Arc<Session>, origin: Option<String>, recording: Option<Recording>, stopped: bool) {
        self.send(Job::Write(session, origin, recording.map(|r| (r, stopped))));
    }

    /// A pass that records MIDI started. Until it stops its notes are in no clip, so they are kept
    /// beside the autosave, for a recovery to place.
    pub fn begin_midi(&self, plan: MidiRecording) {
        self.send(Job::MidiPass(Box::new(plan)));
    }

    /// What Stop would go by besides the events of that pass: how many of them `lost` the way here so far, and
    /// the loop it goes round now. The next [`Self::midi_played`] writes it down.
    pub fn midi_state(&self, lost: u64, looped: Option<soundcraft_time::Range>) {
        self.send(Job::MidiState(lost, looped));
    }

    /// What was played in that pass since the last call, and where the playhead is.
    pub fn midi_played(&self, events: Vec<MidiTakeEvent>, playhead: Samples) {
        self.send(Job::Midi(events, playhead));
    }

    /// `track` left record during that pass: a recovery ends its take there.
    pub fn midi_left(&self, track: TrackId, left: MidiLeft) {
        self.send(Job::MidiLeft(track, left));
    }

    /// That pass stopped and its clips are in the session: the next [`Self::write`] holds them.
    pub fn midi_placed(&self) {
        self.send(Job::MidiPlaced);
    }

    /// Done with the open session's folder: keep it for the next launch, or delete it.
    pub fn close(&self, keep: bool) {
        self.send(Job::Close(keep));
    }

    /// Wait until everything handed over so far is done. A failure returned here isn't reported
    /// again by `failure`.
    pub fn flush(&self) -> Result<()> {
        self.wait_for_flush(None)
    }

    /// Like [`Self::flush`], but gives up after `limit` when the writer hasn't answered, a disk
    /// that stalls instead of failing: the write goes on in the background, and its failure, if
    /// any, is reported by `failure` as for any write nobody waited for.
    pub fn flush_within(&self, limit: Duration) -> Result<()> {
        self.wait_for_flush(Some(limit))
    }

    fn wait_for_flush(&self, limit: Option<Duration>) -> Result<()> {
        let (tx, rx) = channel();
        self.send(Job::Flush(tx));
        let done = match answer_within(&rx, limit) {
            Ok(done) => done,
            Err(timed_out) => return Err(EngineError::Io(timed_out)),
        };
        if done.is_err() {
            self.failure();
        }
        done.map_err(EngineError::Io)
    }

    /// The newest failure since the last call, unless a later write made it good.
    pub fn failure(&self) -> Option<String> {
        self.failure.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    /// The folder the last closed session was kept in for the next launch, if it was kept. `flush`
    /// first, so the close has happened.
    pub fn kept(&self) -> Option<PathBuf> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn send(&self, job: Job) {
        if self.jobs.as_ref().is_none_or(|tx| tx.send(job).is_err()) {
            report(&self.failure, STOPPED.into());
        }
    }
}

/// The writer's answer to a flush, waiting at most `limit` for it (for ever without one). A
/// writer that is gone answers with a failure; one that is too slow gives the text for the status
/// as the `Err`.
fn answer_within(
    rx: &Receiver<std::result::Result<(), String>>,
    limit: Option<Duration>,
) -> std::result::Result<std::result::Result<(), String>, String> {
    let Some(limit) = limit else { return Ok(rx.recv().unwrap_or_else(|_| Err(STOPPED.into()))) };
    match rx.recv_timeout(limit) {
        Ok(done) => Ok(done),
        Err(RecvTimeoutError::Timeout) => Err(format!("the autosave didn't finish within {} s", limit.as_secs().max(1))),
        Err(RecvTimeoutError::Disconnected) => Ok(Err(STOPPED.into())),
    }
}

impl Drop for Autosaver {
    /// What was handed over is written, and an open folder stays for the next launch.
    fn drop(&mut self) {
        drop(self.jobs.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The writer thread.
struct Writer {
    root: PathBuf,
    failure: Arc<Mutex<Option<String>>>,
    /// See [`Autosaver::kept`].
    kept: Arc<Mutex<Option<PathBuf>>>,
    /// The open session's folder.
    folder: Option<Autosave>,
    /// The newest session not written yet.
    pending: Option<(Arc<Session>, Option<String>, Option<(Recording, bool)>)>,
    /// `pending` was tried already and no folder could be made for it.
    again: bool,
    /// Where the takes of the recording still running can be (see [`TAKE_FOLDERS`]).
    take_folders: Vec<PathBuf>,
    /// The MIDI of the running record pass, after that of stopped ones whose clips are in no written
    /// session yet.
    midi: Vec<MidiLog>,
    /// How many passes there were: each is known by its number.
    midi_passes: u64,
    /// The newest pass whose clips the session handed over last holds, with those of all before it.
    midi_held: u64,
    /// Passes the written session holds, whose files couldn't be removed yet.
    midi_stale: Vec<u64>,
    last: Option<Instant>,
    /// How the newest write into the open folder went, for `Flush`.
    written: std::result::Result<(), String>,
}

impl Writer {
    fn run(mut self, jobs: &Receiver<Job>) {
        loop {
            let session = match (&self.pending, self.last) {
                (None, _) => Duration::MAX,
                (Some(_), last) => last.map_or(Duration::ZERO, |t| INTERVAL.saturating_sub(t.elapsed())),
            };
            // MIDI that couldn't be written is tried again, though nothing else may come after Stop.
            let midi = self.folder.as_ref().and_then(|_| self.midi.iter().filter_map(MidiLog::retry_in).min()).unwrap_or(Duration::MAX);
            match jobs.recv_timeout(session.min(midi)) {
                Ok(Job::Write(session, origin, recording)) => {
                    // Noted for every change handed over, as only the newest of them is written.
                    if recording.is_some() {
                        let folder = take_folder(&self.root, &session.name, origin.as_deref());
                        if !self.take_folders.contains(&folder) {
                            self.take_folders.push(folder);
                        }
                    }
                    self.pending = Some((session, origin, recording));
                    self.again = false;
                    for m in self.midi.iter_mut().filter(|m| m.placed) {
                        m.ended = true;
                        self.midi_held = self.midi_held.max(m.number);
                    }
                }
                Ok(Job::MidiPass(plan)) => {
                    // The clips of the pass before may still wait to be written. If that fails its
                    // file stays, beside the one of this pass: it is all a crash would leave of them.
                    if !self.midi.is_empty() {
                        self.write_pending();
                    }
                    self.midi_passes = self.midi_passes.saturating_add(1);
                    self.midi.push(MidiLog::new(self.midi_passes, *plan));
                }
                Ok(Job::MidiState(lost, looped)) => {
                    if let Some(m) = self.midi.last_mut().filter(|m| !m.placed) {
                        m.set_state(lost, looped);
                    }
                }
                Ok(Job::Midi(events, playhead)) => {
                    if let Some(m) = self.midi.last_mut().filter(|m| !m.placed) {
                        m.add(&events, playhead);
                    }
                    self.write_midi();
                }
                Ok(Job::MidiLeft(track, left)) => {
                    if let Some(m) = self.midi.last_mut().filter(|m| !m.placed) {
                        m.left.push((track, left));
                    }
                    self.write_midi();
                }
                Ok(Job::MidiPlaced) => {
                    self.midi.iter_mut().filter(|m| !m.placed).for_each(MidiLog::place);
                    self.write_midi();
                }
                Ok(Job::Flush(reply)) => {
                    self.write_pending();
                    let midi = self.midi.iter().find_map(|m| m.failed.clone()).map_or(Ok(()), Err);
                    let _ = reply.send(self.written.clone().and(midi));
                }
                Ok(Job::Close(keep)) => {
                    if keep {
                        self.write_pending();
                    }
                    self.pending = None;
                    self.take_folders.clear();
                    self.written = Ok(());
                    self.midi_stale.clear();
                    self.midi.retain(|m| !m.placed);
                    self.midi.iter_mut().for_each(MidiLog::left_folder);
                    let folder = self.folder.take();
                    *self.kept.lock().unwrap_or_else(PoisonError::into_inner) = folder.as_ref().filter(|_| keep).map(|a| a.dir.clone());
                    if let Some(a) = folder.filter(|_| !keep) {
                        a.discard();
                    }
                }
                Err(RecvTimeoutError::Timeout) if midi < session => self.write_midi(),
                Err(RecvTimeoutError::Timeout) => self.write_pending(),
                Err(RecvTimeoutError::Disconnected) => {
                    self.write_pending();
                    return;
                }
            }
        }
    }

    fn write_pending(&mut self) {
        let Some((session, origin, recording)) = self.pending.take() else { return };
        self.last = Some(Instant::now());
        // This write goes over the last one: how that went no longer matters.
        self.failure.lock().unwrap_or_else(PoisonError::into_inner).take();
        let again = std::mem::take(&mut self.again);
        let written = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
            if self.folder.is_none() {
                self.folder = Some(Autosave::create(&self.root, &session.name)?);
            }
            let Some(a) = &mut self.folder else { return Ok(()) };
            // Before the plan, so a crash in between never leaves a plan without its folders.
            if let Some((r, _)) = &recording {
                // (JSON holds no name that isn't UTF-8: a folder left out costs its takes, not the autosave)
                let folders: Vec<&PathBuf> = self.take_folders.iter().filter(|d| d.to_str().is_some()).collect();
                let folders = serde_json::to_string(&folders).map_err(|err| EngineError::Io(err.to_string()))?;
                if let Err(err) = write_atomically(&a.dir.join(TAKE_FOLDERS), folders.as_bytes()) {
                    // With a take that only the new list would lead recovery to, the last
                    // autosave stays as it is: it can still place that take. Otherwise the
                    // failure is only reported, as the plan must not wait on a list it doesn't
                    // use (a take in a Media Folder is found without one).
                    let found = named_take_folders(&a.dir, &session.name, origin.as_deref());
                    if r.takes.iter().any(|t| !take_file(&t.path).1 && !t.path.parent().is_some_and(|d| found.iter().any(|f| f == d))) {
                        return Err(err);
                    }
                    report(&self.failure, err.to_string());
                }
            }
            a.midi = self.midi_held;
            a.write(&session, origin.as_deref(), recording.as_ref().map(|(r, stopped)| (r, *stopped)))?;
            // Only now, and only when no plan is left on disk: until then it still needs them.
            if recording.is_none() && !a.recording {
                self.take_folders.clear();
            }
            Ok(())
        }));
        self.written = match written {
            Ok(written) => written.map_err(|e| e.to_string()),
            Err(_) => Err("internal error (see the log)".into()),
        };
        if self.written.is_err() && self.folder.as_ref().is_some_and(|a| !a.dir.is_dir()) {
            // Someone deleted the folder: the next write makes another, which gets all of the MIDI.
            self.folder = None;
            self.midi.iter_mut().for_each(MidiLog::left_folder);
        }
        if let Err(e) = &self.written {
            // Tried again every second, a failure is said once.
            if !again {
                report(&self.failure, e.clone());
            }
            // Without a folder nothing is kept, and what is being recorded can't be recovered without the
            // session it goes into. No other change may come before Stop, so this one is tried until both are there.
            let pass = recording.is_some() || !self.midi.is_empty();
            if self.folder.is_none() || pass {
                self.pending = Some((session, origin, recording));
                self.again = true;
            }
        } else if let Some(a) = &self.folder {
            self.midi_stale.extend(self.midi.iter().filter(|m| m.ended).map(|m| m.number));
            self.midi.retain(|m| !m.ended);
            // A file that can't be removed now is tried again after the next write. Until then
            // recovery passes over it, as the snapshot says it holds that pass.
            self.midi_stale.retain(|&number| match midi_log::remove(&a.dir, number) {
                Err(err) => {
                    log::warn!("{err}");
                    true
                }
                Ok(()) => false,
            });
        }
        self.write_midi();
    }

    /// Bring the MIDI that is in no written session up to date in the open folder; without a folder
    /// yet it waits for the first autosave to make one.
    fn write_midi(&mut self) {
        let Some(a) = &self.folder else { return };
        for m in &mut self.midi {
            let before = m.failed.clone();
            if let Err(e) = m.write(&a.dir) {
                // It is tried again every second: the same failure is said once.
                let e = e.to_string();
                if before.as_ref() != Some(&e) {
                    report(&self.failure, e);
                }
            }
        }
    }
}

fn report(failure: &Mutex<Option<String>>, e: String) {
    log::warn!("autosave failed: {e}");
    *failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(e);
}

/// Make the folder `dir`, which must not exist yet, and take its lock. Nothing stays of one whose
/// lock couldn't be taken.
fn lock_new_folder(dir: &Path) -> std::io::Result<std::fs::File> {
    // Not recursive, so a folder that already exists is reported and the next name tried.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    let lock = std::fs::File::create(dir.join(LOCK)).and_then(|lock| lock.try_lock().map_err(std::io::Error::from).map(|()| lock));
    if lock.is_err() {
        let _ = std::fs::remove_dir_all(dir);
    } else if !dir.join(LOCK).is_file() {
        // Another SoundCraft took it for an empty leftover and deleted it before it was locked.
        return Err(std::io::ErrorKind::NotFound.into());
    }
    lock
}

/// The session file the relative media paths of a snapshot are taken from (`None`: the snapshot
/// holds none) and the one it was saved to, with the length and hash of the snapshot it was written
/// for. The snapshot and the origin are replaced one after the other, and a crash between them
/// leaves one beside the other's generation: the folder keeps the anchor of the snapshot before the
/// newest too, and recovery takes the one that matches the snapshot it finds.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Anchor {
    len: u64,
    hash: u64,
    from: Option<String>,
    /// The session file it was saved to, empty for none. Missing from anchors written before it
    /// was kept.
    #[serde(default)]
    saved_to: Option<String>,
    /// The newest MIDI pass whose clips that snapshot holds, with those of all before it: what is
    /// left of their files ([`midi_log`]) is not placed again.
    #[serde(default)]
    midi: u64,
}

/// The length and FNV-1a hash of bytes given in pieces: what tells one snapshot from another.
struct Stamp {
    len: u64,
    hash: u64,
}

impl Stamp {
    fn new() -> Self {
        Stamp { len: 0, hash: 0xcbf2_9ce4_8422_2325 }
    }

    fn add(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.hash = (self.hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
        self.len = self.len.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
    }

    /// The stamp of the session file `file`, read a block at a time up to the size limit; `None`
    /// when it can't be read.
    fn of_file(file: &Path) -> Option<Stamp> {
        use std::io::Read as _;
        let mut read = std::fs::File::open(file).ok()?.take(crate::io::session_limit());
        let (mut stamp, mut block) = (Stamp::new(), vec![0; 1 << 16]);
        loop {
            match read.read(&mut block) {
                Ok(0) => return Some(stamp),
                Ok(n) => stamp.add(block.get(..n)?),
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
    }

    fn anchor(self, from: Option<String>, saved_to: &str, midi: u64) -> Anchor {
        Anchor { len: self.len, hash: self.hash, from, saved_to: Some(saved_to.to_owned()), midi }
    }
}

/// The session files of the snapshot in `dir`, as its [`Anchor`] names them: the one its relative
/// paths are taken from (none for a snapshot holding none, or one whose anchor is missing or
/// unreadable, so its paths are never taken from another snapshot's folder), and the one it was
/// saved to (`origin` where no anchor says). A folder written before anchors had a file of their
/// own names the session it came from. With them, the newest MIDI pass whose clips the snapshot
/// holds (0: none is known).
fn snapshot_links(dir: &Path, origin: Option<&str>) -> (Option<PathBuf>, Option<PathBuf>, u64) {
    let origin = origin.map(PathBuf::from);
    let anchors = match std::fs::read_to_string(dir.join(LINKS)) {
        Ok(anchors) => anchors,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return (origin.clone(), origin, 0),
        Err(_) => return (None, origin, 0),
    };
    let anchor = Stamp::of_file(&dir.join(SESSION)).and_then(|stamp| {
        let anchors: Vec<Anchor> = serde_json::from_str(&anchors).ok()?;
        anchors.into_iter().find(|a| (a.len, a.hash) == (stamp.len, stamp.hash))
    });
    let Some(anchor) = anchor else { return (None, origin, 0) };
    // Automation roots, when in force, hold for these files as for the origin (see `unheld`). The number
    // stays: without it, recovery would place a take the snapshot already has once more.
    let readable = |file: &PathBuf| crate::file_access::check_read(file).is_ok();
    let saved_to = anchor.saved_to.map_or(origin, |to| Some(PathBuf::from(to)).filter(|to| !to.as_os_str().is_empty() && readable(to)));
    (anchor.from.map(PathBuf::from).filter(readable), saved_to, anchor.midi)
}

/// With no session file, a recovery's folder is all the next autosave has to follow a network share
/// from. When a full path in `s` opens from `saved_to` and not from `links` (Undo past a Save As to
/// a share), the folder of `saved_to` becomes the session's, and what is relative to `links` is made
/// full. Nothing changes unless every linked file and movie that opens from `links` would still open:
/// the song's own audio, on the share of `links`, is copied by the next autosave when its full path
/// no longer opens, so it doesn't stop the change. Unless it was missing: there is nothing to copy, and
/// it could never be found again once its drive is back.
fn follow_from_saved_to(s: &mut Session, links: &Path, saved_to: &Path) {
    let Some(folder) = saved_to.parent() else { return };
    let (mut full, mut needed) = (Vec::new(), false);
    let sources = s.sources.iter().map(|src| (&src.path, !crate::io::linked(src) && s.pool.get(src.id).is_some()));
    for (path, copied) in sources.chain(s.videos.iter().map(|v| (&v.path, false))) {
        let here = crate::io::stored_path(path, links);
        let whole = match &here {
            _ if Path::new(path).is_absolute() => path.clone(),
            Ok(found) => match found.to_str() {
                Some(found) => found.to_owned(),
                None => return,
            },
            // Left relative, it would name a file in the other folder.
            Err(_) => return,
        };
        let there = crate::io::stored_path(&whole, saved_to).is_ok();
        if here.is_ok() && !there && !copied {
            return;
        }
        needed |= here.is_err() && there;
        full.push(whole);
    }
    if needed {
        let paths = s.sources.iter_mut().map(|src| &mut src.path).chain(s.videos.iter_mut().map(|v| &mut v.path));
        paths.zip(full).for_each(|(path, whole)| *path = whole);
        s.folder = Some(folder.to_path_buf());
    }
}

/// The path to store for an audio file that stays where it is: its full path `file` when that
/// opens (and is valid Unicode, so it names the file). A folder above the file can have a name that
/// a stored path may not (`AUX`); then the path from `base`, the session's folder, is kept when it
/// opens, as stored (`stored`) or worked out from `file`: it is how the song's own files are named.
/// `None` when there is none, and the audio has to be copied.
fn reference_path(stored: &str, file: &Path, base: Option<&Path>, opens: impl Fn(&str) -> bool) -> Option<String> {
    if let Some(full) = file.to_str().filter(|full| opens(full)) {
        return Some(full.to_owned());
    }
    let short =
        base.and_then(|b| file.strip_prefix(b).ok()).and_then(|rest| rest.components().map(|c| c.as_os_str().to_str()).collect::<Option<Vec<_>>>());
    [Some(stored.to_owned()), short.map(|parts| parts.join("/"))].into_iter().flatten().find(|path| opens(path))
}

/// An open session's autosave folder, locked while the session is open so a later launch can tell
/// it from one a crash left behind.
struct Autosave {
    dir: PathBuf,
    lock: std::fs::File,
    copies: BTreeMap<SourceId, (Weak<SourceAudio>, String)>,
    next: u64,
    /// A recording's plan is in the folder.
    recording: bool,
    /// The anchor of the snapshot in the folder.
    anchor: Option<Anchor>,
    /// The newest MIDI pass whose clips the session to write holds (see [`Anchor`]).
    midi: u64,
}

impl Autosave {
    /// A new folder under `root` for the session called `name`. Two sessions started within the
    /// same millisecond get folders of their own, never a shared one.
    fn create(root: &Path, name: &str) -> Result<Autosave> {
        let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_millis();
        let base = format!("{} {stamp}-{}", sanitize_name(name), std::process::id());
        let mut n = 1;
        let mut collisions = 0;
        loop {
            create_folder(root).map_err(|err| io_error(root, err))?;
            let dir = root.join(if n == 1 { base.clone() } else { format!("{base}-{n}") });
            n += 1;
            match lock_new_folder(&dir) {
                Ok(lock) => return Ok(Autosave { dir, lock, copies: BTreeMap::new(), next: 1, recording: false, anchor: None, midi: 0 }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                // Another SoundCraft looking for leftovers held the new lock, or deleted the
                // still empty folder: take another one.
                Err(err) if collisions < 20 && matches!(err.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::NotFound) => {
                    collisions += 1;
                }
                Err(err) => return Err(io_error(&dir, err)),
            }
        }
    }

    /// Makes the sources of `s` that play `audio` links to its original, when that can no longer be
    /// read ([`crate::io::links_to_unreadable`]); `session` has them as they were before this write.
    fn link_unreadable(s: &mut Session, session: &Session, audio: &Arc<SourceAudio>) -> bool {
        let Some(st) = soundcraft_mix::streamed(audio) else { return false };
        let plays = |src: &soundcraft_model::Source| session.pool.get(src.id).is_some_and(|a| Arc::ptr_eq(a, audio));
        let sources: Vec<_> = session.sources.iter().filter(|src| plays(src)).collect();
        let Some(links) = crate::io::links_to_unreadable(&sources, &st) else { return false };
        for link in links {
            if let Some(src) = s.sources.iter_mut().find(|src| src.id == link.id) {
                *src = link;
            }
        }
        true
    }

    /// Write `session`, opened from the session file `origin`, and the plan of the `recording`
    /// running in it. Audio saved with it is referenced where it is; audio that exists only in
    /// memory is copied, once per recording or render.
    /// With the plan, whether a Stop the user asked for kept it ([`Autosaver::write_plan`]).
    fn write(&mut self, session: &Session, origin: Option<&str>, recording: Option<(&Recording, bool)>) -> Result<()> {
        // Relative paths mean the folder this state of the session was saved in, which isn't the one of
        // `origin` when Undo went back past a Save As.
        // The anchor is text: a folder whose name isn't valid Unicode can't be named by it, so
        // nothing is kept relative to it and the audio is copied.
        let links = session.folder.as_ref().and_then(|f| std::path::absolute(f.join(SESSION)).ok()).or_else(|| origin.map(PathBuf::from));
        let links = links.filter(|l| l.to_str().is_some());
        let base = links.as_deref().and_then(Path::parent).and_then(|p| std::path::absolute(p).ok());
        let audio_dir = self.dir.join("Audio Files");
        let mut s = session.clone();
        // Recovery opens the stored paths from the session file `links` names, and a full path also
        // from the one being saved to.
        let home = links.clone().unwrap_or_else(|| self.dir.join(SESSION));
        let opens = |path: &str| crate::io::stored_path(path, followed_from(path, &home, origin.map(Path::new))).is_ok();
        let mut copies = BTreeMap::new();
        // Copies made in this write, by the audio they hold: sources sharing one decoded buffer
        // (a session may name one file under many ids) share one file.
        let mut written: BTreeMap<*const SourceAudio, String> = BTreeMap::new();
        // Copies still to make, written once the size is checked; their numbers are taken then too.
        let (mut fresh, mut next) = (Vec::new(), self.next);
        for src in &mut s.sources {
            let file = if Path::new(&src.path).is_absolute() { Some(PathBuf::from(&src.path)) } else { base.as_ref().map(|b| b.join(&src.path)) };
            let audio = s.pool.get(src.id);
            // (a take at another rate that plays from its file is converted again on recovery)
            let plays_from = |f: &Path| {
                audio.and_then(|a| soundcraft_mix::streamed(a)).is_some_and(|take| take.converted() && crate::io::same_path(take.path(), f))
            };
            if let Some(f) = &file
                && (crate::io::linked(src) || audio.is_none() || (!src.unsaved || plays_from(f)) && f.is_file())
            {
                if let Some(path) = reference_path(&src.path, f, base.as_deref(), opens) {
                    src.path = path;
                    continue;
                }
                // Nothing to copy, or no path that opens: the path is kept for the report of the
                // media that can't be found.
                if crate::io::linked(src) || audio.is_none() {
                    if let Some(path) = f.to_str() {
                        src.path = path.to_owned();
                    }
                    continue;
                }
            }
            let Some(audio) = audio.filter(|_| !crate::io::linked(src)) else { continue };
            let name = match self.copies.get(&src.id) {
                Some((copy, name)) if copy.upgrade().is_some_and(|a| Arc::ptr_eq(&a, audio)) => name.clone(),
                _ if written.contains_key(&Arc::as_ptr(audio)) => written.get(&Arc::as_ptr(audio)).cloned().unwrap_or_default(),
                _ => {
                    let name = format!("{} {}.wav", sanitize_name(&src.name), next);
                    next += 1;
                    fresh.push((name.clone(), Arc::clone(audio)));
                    name
                }
            };
            src.path = audio_dir.join(&name).to_string_lossy().into_owned();
            src.unsaved = true;
            // The copy isn't the file this was the digest of.
            src.reference.digest = None;
            written.insert(Arc::as_ptr(audio), name.clone());
            copies.insert(src.id, (Arc::downgrade(audio), name));
        }
        let mut text = s.to_json().map_err(|err| EngineError::Io(err.to_string()))?;
        // An autosave too large to recover is not written, nor its new copies: the last autosave
        // stays as it was, and the failure is reported (#892).
        crate::io::session_size("the autosave", text.len() as u64, true)?;
        #[cfg(not(target_arch = "wasm32"))]
        let rate = s.sample_rate.hz();
        let copy = |name: &str, audio: &Arc<SourceAudio>| -> Result<()> {
            // An import still played from its original can be larger than memory: a block at a time.
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(st) = soundcraft_mix::streamed(audio) {
                let path = audio_dir.join(name);
                let f = create_folder(&audio_dir).and_then(|()| std::fs::File::create(&path)).map_err(|err| io_error(&path, err))?;
                crate::io::write_streamed(f, &st, rate, None).map_err(|err| EngineError::Io(format!("{}: {err}", path.display())))?;
                crate::io::note_autosaved(audio, path);
                return Ok(());
            }
            let opts = EncodeOptions::new(craft_audio::EncodeFormat::Wav).with_bit_depth(BitDepth::Float32);
            let audio = soundcraft_mix::whole(audio).map_err(EngineError::Io)?;
            let bytes = craft_audio::encode(&audio.buffer, &opts).map_err(|err| EngineError::Io(err.to_string()))?;
            create_folder(&audio_dir).and_then(|()| write_synced(&audio_dir.join(name), &bytes)).map_err(|err| io_error(&audio_dir, err))
        };
        // A copy that fails ends the autosave, except of an import whose original went away before it
        // was copied, which must not cost the rest of the session its autosave: it is kept as a link
        // to that original.
        let (mut linked, mut copied) = (false, Ok(()));
        for (name, audio) in &fresh {
            let Err(err) = copy(name, audio) else { continue };
            if Self::link_unreadable(&mut s, session, audio) {
                log::warn!("autosave without a copy of {name}: {err}");
                let _ = std::fs::remove_file(audio_dir.join(name));
                copies.retain(|_, (_, copy)| copy != name);
                linked = true;
            } else {
                copied = Err(err);
                break;
            }
        }
        if linked && copied.is_ok() {
            // A link names the original in full, so the text can be longer than the one checked above.
            let written = s.to_json().map_err(|err| EngineError::Io(err.to_string()));
            copied = written.and_then(|new| crate::io::session_size("the autosave", new.len() as u64, true).map(|_| text = new));
        }
        let origin_len = origin.and_then(|o| std::fs::metadata(o).ok()).map(|m| m.len().to_string()).unwrap_or_default();
        // The anchor of this snapshot goes down before it, beside that of the one it replaces: a
        // crash from here on leaves a snapshot with an anchor either way.
        let mut stamp = Stamp::new();
        stamp.add(text.as_bytes());
        let anchor = stamp.anchor(links.and_then(|l| l.into_os_string().into_string().ok()), origin.unwrap_or_default(), self.midi);
        // (A snapshot of the same bytes as the one before it is that snapshot under the new anchor.)
        let anchors: Vec<_> = self.anchor.iter().filter(|a| (a.len, a.hash) != (anchor.len, anchor.hash)).chain([&anchor]).collect();
        let anchors = serde_json::to_string(&anchors).map_err(|err| EngineError::Io(err.to_string()))?;
        let saved = copied
            .and_then(|()| write_atomically(&self.dir.join(LINKS), anchors.as_bytes()))
            .and_then(|()| write_atomically(&self.dir.join(ORIGIN_LEN), origin_len.as_bytes()))
            .and_then(|()| write_atomically(&self.dir.join(ORIGIN), origin.unwrap_or_default().as_bytes()))
            .and_then(|()| write_atomically(&self.dir.join(SESSION), text.as_bytes()));
        if saved.is_err() {
            // The copies of a failed autosave are tracked nowhere, so no later cleanup would find
            // them: remove them now (a streamed source that no longer decodes fails here).
            for (name, _) in &fresh {
                let _ = std::fs::remove_file(audio_dir.join(name));
            }
            return saved;
        }
        self.next = next;
        self.anchor = Some(anchor);
        for (_, name) in std::mem::replace(&mut self.copies, copies).into_values() {
            if !self.copies.values().any(|(_, kept)| *kept == name) {
                let _ = std::fs::remove_file(audio_dir.join(name));
            }
        }
        if let Some((r, stopped)) = recording {
            let mut plan = serde_json::to_value(r).map_err(|err| EngineError::Io(err.to_string()))?;
            if stopped && let Some(fields) = plan.as_object_mut() {
                fields.insert(STOPPED_PLAN.into(), true.into());
            }
            let plan = plan.to_string();
            write_atomically(&self.dir.join(RECORDING), plan.as_bytes())?;
            self.recording = true;
        } else if self.recording {
            // A plan that couldn't be removed is still there for recovery: it stays tracked, so
            // the folders it needs are kept and the next write tries again.
            match std::fs::remove_file(self.dir.join(RECORDING)) {
                Ok(()) => self.recording = false,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => self.recording = false,
                Err(err) => log::warn!("{}: {err}", self.dir.join(RECORDING).display()),
            }
        }
        Ok(())
    }

    /// Delete the folder: the session closed with nothing left to recover.
    fn discard(self) {
        // (as a claim does: nobody can take the work for a leftover while it goes)
        Claim { dir: self.dir, lock: self.lock }.discard();
    }
}

/// Unsaved work left behind in an autosave folder.
#[derive(Debug, Clone, PartialEq)]
pub struct Leftover {
    pub dir: PathBuf,
    /// The session's name.
    pub name: String,
    /// The session file it was autosaved from, if it had one.
    pub origin: Option<String>,
    pub saved: SystemTime,
    /// A recording was still running in it.
    pub recording: bool,
}

impl Leftover {
    /// Its session is no longer there: another SoundCraft recovered or discarded it since it was
    /// found. When that can't be told, it counts as still there.
    pub fn gone(&self) -> bool {
        matches!(self.dir.join(SESSION).try_exists(), Ok(false))
    }
}

/// Leftover autosaves under `root`, newest first: folders no open session holds, but for empty ones and those whose
/// session file is at least as new and holds the same work, which are deleted. The autosave of a recording always stays.
pub fn leftovers(root: &Path) -> Vec<Leftover> {
    let mut out = Vec::new();
    for dir in std::fs::read_dir(root).into_iter().flatten().flatten().map(|d| d.path()) {
        match unheld(&dir) {
            None => {}
            Some(Some((left, false))) => out.push(left),
            // Newer doesn't tell: a sync tool can move its time (#925), and another copy can have saved its own work.
            Some(Some((left, true))) if !left.origin.as_ref().is_some_and(|o| saved_in(Path::new(o), &dir)) => out.push(left),
            Some(Some((left, true))) => {
                discard(&left);
            }
            Some(None) => remove_empty(&dir),
        }
    }
    out.sort_by_key(|l| std::cmp::Reverse(l.saved));
    out
}

/// Delete the folders under `root` that no open session holds and that hold no session: a crash
/// during a first autosave leaves one, and so does a discard that couldn't delete everything.
pub(crate) fn sweep(root: &Path) {
    for dir in std::fs::read_dir(root).into_iter().flatten().flatten().map(|d| d.path()) {
        if std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) && matches!(unheld(&dir), Some(None)) {
            remove_empty(&dir);
        }
    }
}

/// Delete the autosave folder `dir`, unless it is in use or holds a session by now.
fn remove_empty(dir: &Path) {
    if let Some(claim) = Claim::take(dir)
        && !dir.join(SESSION).exists()
    {
        claim.discard();
    }
}

/// Every leftover autosave under `root`, newest first, and whether the session file it came from
/// is newer. Unlike [`leftovers`], it deletes nothing, and it fails when `root` can't be read.
pub fn find(root: &Path) -> std::result::Result<Vec<(Leftover, bool)>, String> {
    crate::file_access::check_read(root)?;
    let dirs = match std::fs::read_dir(root) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(format!("{}: {err}", root.display())),
        dirs => dirs.into_iter().flatten().flatten().map(|d| d.path()),
    };
    // With automation roots in force, a link here may lead out of them.
    let within = |dir: &PathBuf| crate::file_access::check_read(dir).is_ok() && crate::file_access::check_write(dir).is_ok();
    let mut out: Vec<_> = dirs.filter(within).filter_map(|dir| unheld(&dir).flatten()).collect();
    out.sort_by_key(|(l, _)| std::cmp::Reverse(l.saved));
    Ok(out)
}

/// What the autosave folder `dir` holds, and whether the session file it came from is at least as
/// new (and no recording was running). `None`: not an autosave folder, or an open session
/// holds it. `Some(None)`: it holds no session.
fn unheld(dir: &Path) -> Option<Option<(Leftover, bool)>> {
    // The autosaver makes real folders and writes plain files: a link to a folder, or a folder with a
    // link (or a pipe, which would block) in place of a file, isn't its work, and is left alone.
    if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    let plain = |name: &str| std::fs::symlink_metadata(dir.join(name)).map_or(true, |m| m.is_file());
    if ![LOCK, ORIGIN, ORIGIN_LEN, LINKS, SESSION, RECORDING, TAKE_FOLDERS, KEPT].into_iter().all(plain) || !midi_log::all_plain(dir) {
        return None;
    }
    let lock = std::fs::OpenOptions::new().write(true).open(dir.join(LOCK)).ok()?;
    lock.try_lock().ok()?;
    if is_kept(dir) {
        return None;
    }
    // Automation roots, when in force, keep the session file named here from being looked up
    // outside them: anyone may have written the folder.
    let origin = std::fs::read_to_string(dir.join(ORIGIN)).ok().filter(|o| !o.is_empty() && crate::file_access::check_read(o).is_ok());
    let origin_saved = origin.as_ref().and_then(|o| std::fs::metadata(o).and_then(|m| m.modified()).ok());
    let saved = std::fs::metadata(dir.join(SESSION)).and_then(|m| m.modified());
    let recording = dir.join(RECORDING).is_file();
    #[cfg(not(target_arch = "wasm32"))]
    drop(lock);
    let Ok(saved) = saved else { return Some(None) };
    let newer = !recording && origin_saved.is_some_and(|o| saved <= o);
    let name = saved_name(&dir.join(SESSION)).unwrap_or_else(|| dir.file_name().unwrap_or_default().to_string_lossy().into_owned());
    Some(Some((Leftover { dir: dir.to_owned(), name, origin, saved, recording }, newer)))
}

/// Whether the session file `origin` holds the work autosaved in `dir`, its audio included. Only how the two name their
/// audio files may differ. `false` when that can't be told.
fn saved_in(origin: &Path, dir: &Path) -> bool {
    let read = |file: &Path| crate::io::read_session_text(file).ok().and_then(|text| Session::from_json(&text).ok());
    let Some((mut ours, theirs)) = read(&dir.join(SESSION)).zip(read(origin)) else { return false };
    let Some(home) = origin.parent().and_then(|p| std::path::absolute(p).ok()) else { return false };
    if ours.sources.len() != theirs.sources.len() {
        return false;
    }
    let mut copies = Vec::new();
    for (a, b) in ours.sources.iter_mut().zip(&theirs.sources) {
        if a.unsaved {
            // A save writes such audio into the session's folder. A path to anywhere else, which could be on another
            // computer, isn't looked up.
            let beside = Path::new(&b.path).components().all(|c| matches!(c, std::path::Component::Normal(_)));
            if b.unsaved || !beside {
                return false;
            }
            copies.push((PathBuf::from(&a.path), home.join(&b.path)));
            a.unsaved = false;
            a.format = b.format;
            a.reference.clone_from(&b.reference);
        } else if home.join(&a.path) != home.join(&b.path) {
            return false;
        }
        a.path.clone_from(&b.path);
    }
    // Where the view was isn't work. The audio comes last, as it can be gigabytes.
    crate::dirty::same_document(&theirs, &ours) && copies.iter().all(|(a, b)| same_file(a, b))
}

/// Whether two files hold the same bytes, read a block at a time.
fn same_file(a: &Path, b: &Path) -> bool {
    use std::io::Read as _;
    let len = |p: &Path| {
        crate::file_access::check_read(p).ok().and_then(|()| std::fs::metadata(p).ok()).filter(std::fs::Metadata::is_file).map(|m| m.len())
    };
    if len(a).is_none() || len(a) != len(b) {
        return false;
    }
    let (Ok(a), Ok(b)) = (std::fs::File::open(a), std::fs::File::open(b)) else { return false };
    let (mut x, mut y) = (Vec::new(), Vec::new());
    loop {
        x.clear();
        y.clear();
        let read = (&a).take(1 << 16).read_to_end(&mut x).and_then(|_| (&b).take(1 << 16).read_to_end(&mut y));
        if read.is_err() || x != y {
            return false;
        }
        if x.is_empty() {
            return true;
        }
    }
}

/// The name of the session saved in `file`, read without keeping the rest of it; `None` when the
/// file is missing, not a session, or too large to open (#892).
fn saved_name(file: &Path) -> Option<String> {
    use std::io::Read as _;
    #[derive(serde::Deserialize)]
    struct Named {
        name: String,
    }
    let read = open_plain(file)?;
    if read.metadata().ok()?.len() > crate::io::session_limit() {
        return None;
    }
    let read = read.take(crate::io::session_limit());
    serde_json::from_reader::<_, Named>(std::io::BufReader::new(read)).ok().map(|n| n.name)
}

/// Open `file` to read, unless it is a link or was swapped for another file since it was checked:
/// with automation roots in force, a link may lead out of them.
#[cfg(any(unix, windows))]
fn open_plain(file: &Path) -> Option<std::fs::File> {
    let opened = crate::io::open_read(file).ok()?;
    // Looked at again after the open: what the name leads to now is the file that was opened.
    let plain = std::fs::symlink_metadata(file).is_ok_and(|m| m.is_file()) && crate::file_access::check_read(file).is_ok();
    let same = same_file::Handle::from_file(opened.try_clone().ok()?).ok()? == same_file::Handle::from_path(file).ok()?;
    (plain && same).then_some(opened)
}

#[cfg(not(any(unix, windows)))]
fn open_plain(file: &Path) -> Option<std::fs::File> {
    std::fs::File::open(file).ok()
}

/// Open `left` as an unsaved version of the session it came from, with the takes of a recording
/// that never finished placed with every loop pass they reached (by the Stop's rule for a plan a
/// Stop kept). Save writes it back to the session's file only
/// when that file is strictly older than the autosave and still the length recorded with it; when
/// it may have been saved since (or its length can't be told), the recovery has no file and Save
/// asks where. Returns the media that couldn't be loaded.
pub fn recover(e: &mut Engine, left: &Leftover) -> Result<Vec<String>> {
    recover_with_status(e, left, &claim(left)?).map(|(missing, _)| missing)
}

/// Why a recovery keeps the plan of a recording: a take in a Media Folder couldn't be placed, and
/// a later recovery may still place it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanKept {
    /// Its Media Folder isn't connected (or its drive went away while the take was read).
    Away,
    /// Its folder is there but isn't one of the listed Media Folders.
    NotListed,
    /// The Media Catalog is off, so no Media Folder is in use.
    CatalogOff,
    /// The file of the MIDI that was being recorded is there but couldn't be read.
    MidiUnread,
}

/// What [`recover_reporting`] couldn't bring back.
#[derive(Debug, Default)]
pub struct Recovered {
    /// The media that couldn't be loaded and the takes that couldn't be placed.
    pub missing: Vec<String>,
    /// Why a later recovery from the same autosave may still place what this one couldn't.
    pub keep_plan: Option<PlanKept>,
    /// What went wrong with each file of recorded MIDI of which some or all isn't in the session.
    pub midi_unread: Vec<String>,
    /// In how many places the MIDI that was placed lacks input that was dropped as it was
    /// recorded ([`crate::io::MidiTake::gaps`]).
    pub midi_gaps: usize,
}

/// Like [`recover`], also reporting whether a skipped managed take still needs
/// the original plan, and why. Its mount point can exist even while its drive is away, and the
/// drive can go between repairing a take and reading it to place it.
///
/// `held` is the [`claim`] on `left`. Hold it until [`retire`], so that no other SoundCraft recovers it too.
pub fn recover_with_status(e: &mut Engine, left: &Leftover, held: &Claim) -> Result<(Vec<String>, Option<PlanKept>)> {
    recover_reporting(e, left, held).map(|mut r| {
        r.missing.append(&mut r.midi_unread);
        (r.missing, r.keep_plan)
    })
}

/// Like [`recover_with_status`], telling recorded MIDI that is lost or incomplete apart from
/// missing audio.
pub fn recover_reporting(e: &mut Engine, left: &Leftover, held: &Claim) -> Result<Recovered> {
    if held.dir != left.dir {
        return Err(gone());
    }
    restore(e, left)
}

/// [`recover_reporting`] with the claim on `left` checked.
fn restore(e: &mut Engine, left: &Leftover) -> Result<Recovered> {
    let mut r = Engine::default();
    #[cfg(any(unix, windows))]
    {
        r.set_media_catalog(e.media_catalog.clone());
        r.catalog_index = e.catalog_index.clone();
        r.defer_catalog = e.defer_catalog;
    }
    let session = left.dir.join(SESSION);
    // The snapshot's own anchor, not the origin: a crash between replacing the two can leave the
    // origin of a later write beside this snapshot. A session file saved since the autosave still
    // counts for its share: the user saves to it.
    let (links, saved_to, midi_held) = snapshot_links(&left.dir, left.origin.as_deref());
    let mut missing = open_session_linked(&mut r, &session, links.as_deref().unwrap_or(&session), saved_to.as_deref(), true)?;
    let mut s = r.session().clone();
    let mut keep_plan = None;
    let mut stopped = false;
    let unfinished = unfinished_takes(e, left, links.as_deref().unwrap_or(&session), &s, &mut missing, &mut keep_plan, &mut stopped);
    // A session file saved since this autosave (one kept to place a take again) holds newer work:
    // the recovery gets no file, so saving it asks where instead of replacing that work.
    let origin_len = std::fs::read_to_string(left.dir.join(ORIGIN_LEN)).ok().and_then(|l| l.trim().parse().ok());
    let origin = left.origin.clone().filter(|o| !saved_since(Path::new(o), left.saved, origin_len));
    // Undo past a Save As leaves the links in the folder saved in before: then no path is made one of the original's.
    let linked_from = links.as_deref().and_then(Path::parent);
    if let Some(home) = origin.as_deref().and_then(|o| Path::new(o).parent()).filter(|home| linked_from == Some(*home)) {
        for src in s.sources.iter_mut().filter(|src| !src.unsaved && !crate::io::linked(src)) {
            // A folder saved in before can lie inside this one: its audio keeps its full path, so
            // the next save copies it in.
            if let Ok(rel) = Path::new(&src.path).strip_prefix(home)
                && rel.starts_with("Audio Files")
            {
                src.path = rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
            }
        }
    }
    // The paths still relative now are from the folder of the session file they were stored for:
    // saving takes them from there, not from the autosave's folder.
    if let Some(home) = linked_from {
        s.folder = Some(home.to_path_buf());
    }
    if origin.is_none()
        && let (Some(links), Some(saved_to)) = (&links, &saved_to)
    {
        follow_from_saved_to(&mut s, links, saved_to);
    }
    e.replace_session(Session::default());
    *e.session_mut() = s;
    e.renew_state_generations();
    e.path = origin;
    let mut with_audio = false;
    if let Some((plan, takes, placed)) = unfinished {
        let (clips, unread) = crate::io::place_recording_reporting(e, &plan, takes, &placed, stopped);
        with_audio = !clips.is_empty();
        // A take repaired in a Media Folder whose drive went away before it could be read is
        // placed by recovering again from the plan, once the drive is back.
        for unread in unread {
            if unread.managed {
                keep_plan.get_or_insert(PlanKept::Away);
            }
            log::warn!("recovery skipped the take {}", unread.error);
            missing.push(unread.error);
        }
    }
    // Each pass goes over the ones before it, as it was recorded. The plan of the audio is as old as
    // the snapshot, so its takes are of the oldest pass that is in neither.
    let (mut midi_unread, mut midi_gaps) = (Vec::new(), 0);
    for pass in midi_log::read_passes(&left.dir, midi_held) {
        // A pass that couldn't be read is still the one the audio is of.
        let same_pass = std::mem::take(&mut with_audio);
        if let Some((plan, events, playhead)) = pass.take {
            let lost = pass.lost > 0;
            midi_gaps += crate::io::place_midi_recording(e, &plan, &events, playhead, lost, same_pass).gaps + usize::from(lost);
        }
        if let Some(loss) = pass.loss {
            // Read again later, the file may give more of it; what is damaged in one that was read never will.
            if loss.retry {
                keep_plan.get_or_insert(PlanKept::MidiUnread);
            }
            log::warn!("recovery couldn't read all of the recorded MIDI: {}", loss.error);
            midi_unread.push(loss.error);
        }
    }
    Ok(Recovered { missing, keep_plan, midi_unread, midi_gaps })
}

/// `file` may hold work newer than an autosave written at `time`, when it was `len` bytes long:
/// unless it is strictly older than the autosave and still that long. A tie counts as newer, as
/// coarse filesystem timestamps can give a later save the autosave's own; so does a file whose
/// time can't be read, and one whose length then is unknown (`None`: not recorded or not
/// readable), so the recovery never takes a file it can't tell is the one the autosave came from.
fn saved_since(file: &Path, time: SystemTime, len: Option<u64>) -> bool {
    let Ok(meta) = std::fs::metadata(file) else { return true };
    !meta.modified().is_ok_and(|m| m < time) || len != Some(meta.len())
}

/// The takes of the recording `left` holds the plan of, repaired, minus those already in `s`
/// (a relative path in `s` is from `links`, the session file it was opened by).
/// A take that filled its first file goes on in the next ones ([`take_part`]): all of them are
/// taken, in order, up to the first that holds nothing. A file already in `s` (Stop placed it
/// before a later one couldn't be read) isn't repaired; when a later file of its take is taken,
/// so is it, and it is returned with the files already placed: it only holds its place in the
/// take, for the files after it to go where they were recorded. So does one after the last file taken,
/// for the take's length. A take file the plan names that
/// isn't a take SoundCraft recorded, in a folder it records into (for `e`, in its Media
/// Folders), is left untouched and added to `skipped`, and ends its take there. So does a Media
/// Folder that isn't available while its take's next part is looked for ([`next_part`]). For a
/// Media Folder take, `keep_plan` says why a later recovery may still place it ([`why_kept`]); it
/// stays empty when none can. When the plan's start lies beyond ±[`MAX_POSITION`], none of its
/// takes is placed: each is added to `skipped`, its file untouched, and `None` is returned.
/// `stopped` is set from the same read of the plan: whether a Stop the user asked for kept it.
fn unfinished_takes(
    e: &Engine,
    left: &Leftover,
    links: &Path,
    s: &Session,
    skipped: &mut Vec<String>,
    keep_plan: &mut Option<PlanKept>,
    stopped: &mut bool,
) -> Option<(Recording, Vec<(soundcraft_model::TrackId, PathBuf)>, Vec<(PathBuf, i64)>)> {
    // The plan and its mark come from one read: a second read that failed would otherwise place a
    // plan a Stop kept by the cut-off rule.
    let (plan, plan_stopped) = unfinished_plan(left)?;
    *stopped = plan_stopped;
    // A start off the timeline is a damaged plan: placing the takes at the nearest end instead
    // would overwrite what is there, so they are left where they are and reported.
    if !(-MAX_POSITION..=MAX_POSITION).contains(&plan.start) {
        for t in &plan.takes {
            let err = format!("{}: the recording's start {} is outside the timeline", t.path.display(), plan.start);
            log::warn!("recovery skipped the take {err}");
            skipped.push(err);
        }
        return None;
    }
    // How long a source with audio in the session is: of a file that was cut off since, as long as it was,
    // so that the rest of the take goes where it was recorded.
    let len = |src: &Source| s.pool.get(src.id).map(|audio| i64::try_from(crate::io::frames_to_save(src, audio)).unwrap_or(i64::MAX));
    // A path still relative is from the session file the recovery opened it by.
    let file = |src: &Source| std::fs::canonicalize(crate::io::stored_path(&src.path, links).unwrap_or_else(|_| PathBuf::from(&src.path))).ok();
    let known: Vec<(PathBuf, i64)> = s.sources.iter().filter_map(|src| len(src).zip(file(src))).map(|(len, file)| (file, len)).collect();
    let (folders, media) = (take_folders(left), media_folders(e));
    // How long the part of a take recorded at `path` is, if Stop placed it, unless that was undone or
    // the session has no audio for it. Its source may play from another file by now. After an Undo the
    // id can be another source's, even one of the same name: an import, say. A part that isn't at
    // `path` any more got its name in a Media Folder, so its source plays that recording.
    let stopped = |path: &Path| {
        plan.placed.iter().filter(|(done, _)| done == path).find_map(|(_, id)| {
            let source = s.sources.iter().find(|src| src.id == *id && src.name == take_name(path))?;
            (take_file(path).0 == path || crate::io::plays_take(source, path)).then(|| len(source)).flatten()
        })
    };
    let (mut takes, mut placed) = (Vec::new(), Vec::new());
    for t in &plan.takes {
        // With automation roots in force, a plan anyone may have written names nothing outside
        // them, not even to look it up.
        if let (Err(why), Err(_)) = (crate::file_access::check_read(&t.path), crate::file_access::check_write(&t.path)) {
            skipped.push(why);
            continue;
        }
        let mut path = t.path.clone();
        // This take's files already in `s`, since the last one taken.
        let mut known_run = Vec::new();
        let first = takes.len();
        for n in 2.. {
            let (file, in_media) = take_file(&path);
            let here = || std::fs::canonicalize(&file).ok().and_then(|file| known.iter().find(|(known, _)| *known == file).map(|(_, len)| *len));
            if let Some(len) = stopped(&path).or_else(here) {
                known_run.push((path.clone(), len));
            } else {
                let folders = if in_media { &media } else { &folders };
                match repair_take(&path, &file, folders, t.channels, plan.rate) {
                    Ok(frames) if frames > 0 => {
                        for done in known_run.drain(..) {
                            takes.push((t.track, done.0.clone()));
                            placed.push(done);
                        }
                        takes.push((t.track, path.clone()));
                    }
                    Ok(_) => break,
                    Err(err) => {
                        if in_media && keep_plan.is_none() && (drive_away(e, &file) || !deleted_from_connected_folder(&path, &file, &err)) {
                            *keep_plan = why_kept(e, &file, &media, &err);
                        }
                        log::warn!("recovery skipped the take {}: {err}", path.display());
                        skipped.push(format!("{}: {err}", path.display()));
                        break;
                    }
                }
            }
            let next = take_part(&t.path, n);
            // A part Stop placed is known, also when its file and the one before it are gone.
            let found = if stopped(&next).is_some() { Ok(true) } else { next_part(&next, &path, in_media) };
            match found {
                Ok(true) => path = next,
                Ok(false) => break,
                // The rest of a take in a Media Folder that went away is recovered again from the plan.
                Err(err) => {
                    keep_plan.get_or_insert(PlanKept::Away);
                    log::warn!("recovery skipped the take {}: {err}", next.display());
                    skipped.push(format!("{}: {err}", next.display()));
                    break;
                }
            }
        }
        // The take is as long as with those after the last one taken: a loop's last pass is kept by it.
        if takes.len() > first {
            for done in known_run {
                takes.push((t.track, done.0.clone()));
                placed.push(done);
            }
        }
    }
    Some((plan, takes, placed))
}

/// Why the take at `file` in a Media Folder couldn't be repaired (with `err`), though it may be
/// later: the Media Catalog is off, its folder is there but not one of `media` (the connected
/// Media Folders in use), or its folder isn't connected. `None` when no later recovery can
/// repair it: its folder is connected and listed, and the file is there but isn't usable (not a
/// regular file, or not a take SoundCraft recorded, such as one cut short before its header was
/// whole), so keeping the plan would only ask again at every launch.
fn why_kept(e: &Engine, file: &Path, media: &[PathBuf], err: &std::io::Error) -> Option<PlanKept> {
    #[cfg(any(unix, windows))]
    {
        if !e.media_catalog.enabled {
            return Some(PlanKept::CatalogOff);
        }
        if drive_away(e, file) {
            return Some(PlanKept::Away);
        }
        if file.parent().and_then(|d| std::fs::canonicalize(d).ok()).is_some_and(|d| !media.contains(&d)) {
            return Some(PlanKept::NotListed);
        }
        if err.kind() == std::io::ErrorKind::InvalidData {
            return None;
        }
    }
    let _ = (e, file, media, err);
    Some(PlanKept::Away)
}

/// Whether the take at `file` was recorded into a Media Folder whose drive is away, though a folder
/// may be left at its path, with other files in it.
fn drive_away(e: &Engine, file: &Path) -> bool {
    #[cfg(any(unix, windows))]
    if file.parent().is_some_and(|folder| e.media_catalog.drive_away(folder)) {
        return true;
    }
    let _ = (e, file);
    false
}

/// `err`, from repairing the take recorded at `path` (at `file` then), is that it isn't there while
/// its folder is connected and holds other files: the file was deleted, and no later recovery will
/// find it ([`crate::io::deleted_from_connected_folder`], which Stop asks too, so it doesn't keep
/// a plan for a take that recovery would give up).
fn deleted_from_connected_folder(path: &Path, file: &Path, err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::NotFound && crate::io::deleted_from_connected_folder(path, file)
}

#[cfg(test)]
thread_local! {
    /// A test's Media Folder and where to move it while recovery looks for the next part of a
    /// take, once: as a drive that goes away for that moment and is back before placement.
    static AWAY_FOR_NEXT_PART: std::cell::RefCell<Option<(PathBuf, PathBuf, bool)>> = const { std::cell::RefCell::new(None) };
}

/// Whether the take whose file before it is `previous` goes on in `part`. In a Media Folder
/// (`managed`), the take ends where a part isn't found only while `previous` still is: when it
/// isn't either, or the folder can't be looked in, the folder isn't available, which is an error.
fn next_part(part: &Path, previous: &Path, managed: bool) -> std::io::Result<bool> {
    #[cfg(test)]
    if let Some((folder, away, reconnect)) = AWAY_FOR_NEXT_PART.take() {
        std::fs::rename(&folder, &away).expect("the test moves its Media Folder away");
        let mut reconnected = false;
        let found = find_next_part(part, previous, managed, |path| {
            let found = take_file(path).0.try_exists();
            if reconnect && !reconnected {
                std::fs::rename(&away, &folder).expect("the test reconnects after the first lookup");
                reconnected = true;
            }
            found
        });
        if !reconnected {
            std::fs::rename(&away, &folder).expect("the test moves its Media Folder back");
        }
        return found;
    }
    find_next_part(part, previous, managed, |path| take_file(path).0.try_exists())
}

/// [`next_part`].
fn find_next_part(part: &Path, previous: &Path, managed: bool, mut exists: impl FnMut(&Path) -> std::io::Result<bool>) -> std::io::Result<bool> {
    let found = exists(part);
    if !managed {
        return Ok(found.unwrap_or(false));
    }
    if found? {
        return Ok(true);
    }
    let unavailable = || std::io::Error::new(std::io::ErrorKind::NotFound, "its Media Folder isn't available");
    if !exists(previous)? {
        return Err(unavailable());
    }

    // The first miss may have happened during an outage that ended before the previous file
    // was checked. Recheck the next part while the previous file is visible.
    if exists(part)? {
        return Ok(true);
    }
    if !exists(previous)? {
        return Err(unavailable());
    }
    Ok(false)
}

/// The plan of the recording that never finished in `left`, and whether a Stop the user asked for
/// kept it (a take Stop couldn't read) rather than a crash cutting the pass off.
fn unfinished_plan(left: &Leftover) -> Option<(Recording, bool)> {
    let plan: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(left.dir.join(RECORDING)).ok()?).ok()?;
    let stopped = plan.get(STOPPED_PLAN).and_then(serde_json::Value::as_bool).unwrap_or(false);
    Some((serde_json::from_value(plan).ok()?, stopped))
}

/// The Media Folders `e` has in use that are connected.
fn media_folders(e: &Engine) -> Vec<PathBuf> {
    #[cfg(any(unix, windows))]
    if e.media_catalog.enabled {
        return e.media_catalog.folders.iter().filter_map(|d| std::fs::canonicalize(d).ok()).collect();
    }
    let _ = e;
    Vec::new()
}

/// The folder a recording started in the session called `name` writes its takes into: the `Audio
/// Files` next to the session file `origin`, or, never saved, the one in its folder under the
/// autosave root.
fn take_folder(root: &Path, name: &str, origin: Option<&str>) -> PathBuf {
    origin.and_then(|o| Path::new(o).parent()).map_or_else(|| root.join(sanitize_name(name)), Path::to_path_buf).join("Audio Files")
}

/// The folders the autosave folder `dir`, of the session called `name` saved at `origin`, leads
/// recovery to for the takes of a recording: where that session would record now, and those its
/// list ([`TAKE_FOLDERS`]) names. A session never saved had its folder under the autosave root
/// without the `_` in front of a device's name (`AUX`) before [`sanitize_name`] put it there.
fn named_take_folders(dir: &Path, name: &str, origin: Option<&str>) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> =
        std::fs::read_to_string(dir.join(TAKE_FOLDERS)).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
    // Takes only ever go into a folder of this name: a damaged list opens no other to recovery.
    folders.retain(|d| d.file_name().is_some_and(|name| name == "Audio Files"));
    if let Some(root) = dir.parent() {
        folders.push(take_folder(root, name, None));
        folders.push(take_folder(root, name, origin));
        folders.push(root.join(name_part(name)).join("Audio Files"));
    }
    folders
}

/// The folders the takes of `left`'s recording can be in: where its session would record now, and
/// everywhere it has recorded into since that recording started.
fn take_folders(left: &Leftover) -> Vec<PathBuf> {
    // Automation roots, when in force, hold for the folders of the list as for the origin (see `unheld`).
    let folders = named_take_folders(&left.dir, &left.name, left.origin.as_deref()).into_iter();
    folders.filter(|d| crate::file_access::check_read(d).is_ok()).filter_map(|d| std::fs::canonicalize(d).ok()).collect()
}

/// Make the header of the take recorded at `path`, which is at `file` now, cover all the audio in
/// it, and cut the file to whole frames, dropping a partial last frame; returns its frames. The
/// recorder rewrites the header only every second, so a crash leaves up to a second uncovered.
/// Only a regular file in one of `folders` that starts with the header the recorder writes is
/// touched.
fn repair_take(path: &Path, file: &Path, folders: &[PathBuf], channels: usize, rate: u32) -> std::io::Result<u64> {
    let refuse = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, why.to_string());
    crate::file_access::check_write(file).map_err(|why| refuse(&why))?;
    if !std::fs::symlink_metadata(file)?.file_type().is_file() {
        return Err(refuse("not a regular file"));
    }
    let folder = file.parent().and_then(|d| std::fs::canonicalize(d).ok());
    if !folder.is_some_and(|d| folders.contains(&d)) {
        return Err(refuse("not in a folder SoundCraft records into"));
    }
    // A WAV header holds no more channels than this: the plan is damaged.
    let channels = u16::try_from(channels).map_err(|_| refuse("not a take SoundCraft recorded"))?;
    let header = |frames| take_header(path, rate, channels, frames);
    let block = u64::from(channels.max(1)) * 4;
    let expected = header(0)?;
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(file)?;
    let mut head = vec![0u8; expected.len()];
    // A file cut short before its header was whole is no take; a read that failed (its drive went
    // away) says nothing about the file, so it stays a failure a later recovery may get past.
    match std::io::Read::read_exact(&mut f, &mut head) {
        Ok(()) if is_take_header(&head, block, header) => {}
        Ok(()) => return Err(refuse("not a take SoundCraft recorded")),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Err(refuse("not a take SoundCraft recorded")),
        Err(e) => return Err(e),
    }
    let audio = f.metadata()?.len().saturating_sub(expected.len() as u64);
    let frames = audio / block;
    std::io::Seek::rewind(&mut f)?;
    f.write_all(&header(frames)?)?;
    // Without the start of a frame it ends in.
    f.set_len(expected.len() as u64 + frames * block)?;
    f.sync_all()?;
    Ok(frames)
}

/// The same for a take at Stop, recorded at `path` and at `file` now, which reads as `frames` long:
/// only when the file holds more than its header says, because the last header couldn't be written.
pub(crate) fn cover_take(path: &Path, file: &Path, frames: u64, channels: usize, rate: u32) -> std::io::Result<()> {
    use std::io::Read as _;
    let first = take_header(path, rate, u16::try_from(channels).unwrap_or(u16::MAX), 0)?;
    let mut head = Vec::new();
    std::fs::File::open(file)?.take(first.len() as u64).read_to_end(&mut head)?;
    // The header a take starts with says 0 frames, but reads as one for all the audio after it. A
    // Media Folder goes by what it says.
    let frames = if head == first { 0 } else { frames };
    let audio = std::fs::metadata(file)?.len().saturating_sub(first.len() as u64);
    if audio / (channels.max(1) as u64).saturating_mul(4) <= frames {
        return Ok(());
    }
    let folder: Vec<PathBuf> = file.parent().and_then(|d| std::fs::canonicalize(d).ok()).into_iter().collect();
    repair_take(path, file, &folder, channels, rate).map(drop)
}

/// `head` is a header the recorder writes for a take whose frames are `block` bytes (`header`
/// makes the one for a frame count): exactly the one for the frame count its data chunk claims,
/// RIFF or RF64. The recorder rewrites only the sizes and frame counts as the take grows, so a
/// WAV with anything else in the header (its own metadata in the reserved chunk, another chunk,
/// another format) isn't a take.
fn is_take_header(head: &[u8], block: u64, header: impl Fn(u64) -> std::io::Result<Vec<u8>>) -> bool {
    let data_len = match head.get(..4) {
        Some(b"RIFF") => {
            head.len().checked_sub(4).and_then(|at| head.get(at..)).and_then(|b| b.try_into().ok()).map(u32::from_le_bytes).map(u64::from)
        }
        Some(b"RF64") => head.get(28..36).and_then(|b| b.try_into().ok()).map(u64::from_le_bytes),
        _ => None,
    };
    data_len.filter(|n| block > 0 && n % block == 0).and_then(|n| header(n / block).ok()).is_some_and(|written| written == head)
}

/// Delete a leftover autosave; `false` when some of it is still there, or another SoundCraft is
/// recovering it.
pub fn discard(left: &Leftover) -> bool {
    claim(left).is_ok_and(Claim::discard)
}

/// A leftover autosave held by this process, so no other one opens or deletes it.
pub struct Claim {
    dir: PathBuf,
    lock: std::fs::File,
}

/// Take `left` for as long as the claim lives; an error when it is gone or taken.
pub fn claim(left: &Leftover) -> Result<Claim> {
    // (`Claim::discard` deletes the session first)
    let claim = Claim::take(&left.dir).filter(|c| c.dir.join(SESSION).is_file());
    claim.ok_or_else(gone)
}

fn gone() -> EngineError {
    EngineError::Io("this unsaved work is gone, or another SoundCraft is recovering it".into())
}

impl Claim {
    fn take(dir: &Path) -> Option<Claim> {
        // A link to a folder is no autosave: clearing it would delete the files of the other folder.
        if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
            return None;
        }
        let lock = std::fs::OpenOptions::new().write(true).open(dir.join(LOCK)).ok()?;
        lock.try_lock().ok()?;
        // Looked at only now: whoever had it before may have kept it.
        (!is_kept(dir)).then(|| Claim { dir: dir.to_owned(), lock })
    }

    /// Delete the autosave; `false` when some of it is still there: with its session it is offered
    /// again, without it a later cleanup ([`sweep`]) tries again. The folder an agent's session made in
    /// its write root goes with the last one in it.
    pub fn discard(self) -> bool {
        let Claim { dir, lock } = self;
        if let Some(folder) = Folder::open(&dir, &lock) {
            // Without its session no other process recovers the folder once the lock is released. A session
            // that can't be deleted keeps the audio it plays.
            if folder.remove(SESSION) && folder.clear() {
                // Its lock file goes last, and while it is still held: a new session waiting for the lock of
                // this folder then finds the file gone and takes another folder, instead of writing into
                // this one. While anything else is left it stays, as a folder without one is nobody's autosave.
                folder.remove(LOCK);
            }
        }
        // Windows needs it released before the folder can go, which it does only when empty.
        drop(lock);
        let _ = std::fs::remove_dir(&dir);
        if let Some(root) = dir.parent() {
            remove_if_unused(root);
        }
        !dir.exists()
    }
}

/// Emptying a claimed autosave folder.
mod folder {
    use super::LOCK;
    use std::fs::File;
    use std::path::Path;

    /// A claimed autosave folder while it is emptied. It is the folder its lock file is in, and stays that
    /// one until this is dropped, whatever its path leads to by then.
    pub(super) struct Folder(imp::Folder);

    impl Folder {
        /// The folder at `dir`; `None` when that isn't the one `lock` was taken in.
        pub(super) fn open(dir: &Path, lock: &File) -> Option<Folder> {
            imp::Folder::open(dir, lock).map(Folder)
        }

        /// Delete the file `name`; `false` when it is still there.
        pub(super) fn remove(&self, name: &str) -> bool {
            self.0.remove(name)
        }

        /// Delete all that is in the folder but its lock file; `false` when some of it is still there.
        pub(super) fn clear(&self) -> bool {
            self.0.clear()
        }
    }

    /// Everything goes through the opened folder, never through a path.
    #[cfg(unix)]
    mod imp {
        use super::{File, LOCK, Path};
        use crate::file_access;
        use rustix::fs::{AtFlags, CWD, Dir, Mode, OFlags, fstat, openat, statat, unlinkat};
        use rustix::io::Errno;
        use std::ffi::CStr;
        use std::os::fd::{AsFd, OwnedFd};

        pub(super) struct Folder(OwnedFd);

        impl Folder {
            pub(super) fn open(dir: &Path, lock: &File) -> Option<Folder> {
                let folder = open_within_roots(dir)?;
                let (held, found) = (fstat(lock).ok()?, statat(&folder, LOCK, AtFlags::SYMLINK_NOFOLLOW).ok()?);
                (held.st_dev == found.st_dev && held.st_ino == found.st_ino).then_some(Folder(folder))
            }

            pub(super) fn remove(&self, name: &str) -> bool {
                matches!(unlinkat(&self.0, name, AtFlags::empty()), Ok(()) | Err(Errno::NOENT))
            }

            pub(super) fn clear(&self) -> bool {
                clear(&self.0, Some(LOCK))
            }
        }

        /// Open `dir`; with automation roots in force, only one inside them, going down from the root
        /// without following a link.
        fn open_within_roots(dir: &Path) -> Option<OwnedFd> {
            let Some(roots) = file_access::current().filter(|r| !r.is_local()) else {
                return openat(CWD, dir, FOLDER, Mode::empty()).ok();
            };
            let real = std::fs::canonicalize(dir).ok()?;
            file_access::check_write_canonical(&real).ok()?;
            // (the outermost root: one inside another could be replaced)
            let root = roots.write_folders().filter(|r| real.starts_with(r)).min_by_key(|r| r.components().count())?;
            let mut folder = openat(CWD, root, FOLDER, Mode::empty()).ok()?;
            for name in real.strip_prefix(root).ok()? {
                folder = openat(&folder, name, FOLDER, Mode::empty()).ok()?;
            }
            Some(folder)
        }

        // (a link is not opened, and neither is anything that isn't a folder)
        const FOLDER: OFlags = OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

        fn clear(folder: impl AsFd, keep: Option<&str>) -> bool {
            // All names first: deleting while the folder is read may skip some.
            let Ok(names) =
                Dir::read_from(&folder).and_then(|entries| entries.map(|e| Ok(e?.file_name().to_owned())).collect::<Result<Vec<_>, Errno>>())
            else {
                return false;
            };
            let mut cleared = true;
            for name in names {
                if name.as_bytes() == b"." || name.as_bytes() == b".." || keep.is_some_and(|k| k.as_bytes() == name.as_bytes()) {
                    continue;
                }
                cleared &= remove_entry(&folder, &name);
            }
            cleared
        }

        /// Delete `name` in `folder`, with all that is in it when it is a folder. A link is deleted, not followed.
        fn remove_entry(folder: impl AsFd, name: &CStr) -> bool {
            let gone = match openat(&folder, name, FOLDER, Mode::empty()) {
                Ok(inner) => {
                    clear(&inner, None);
                    unlinkat(&folder, name, AtFlags::REMOVEDIR)
                }
                // (an empty folder goes even when it can't be opened)
                Err(_) => unlinkat(&folder, name, AtFlags::empty()).or_else(|_| unlinkat(&folder, name, AtFlags::REMOVEDIR)),
            };
            matches!(gone, Ok(()) | Err(Errno::NOENT))
        }
    }

    /// Everything goes by path, which on Windows keeps leading to the same folder while a file in it is held.
    #[cfg(not(unix))]
    mod imp {
        use super::{File, LOCK, Path};
        use std::path::PathBuf;

        pub(super) struct Folder {
            dir: PathBuf,
            #[cfg(windows)]
            held: Held,
        }

        impl Folder {
            #[cfg(windows)]
            pub(super) fn open(dir: &Path, lock: &File) -> Option<Folder> {
                // The path without links: the folders in it are the ones `held` keeps. The way to the
                // folder may have one (a person's folders can be on another drive), the folder is none.
                let name = std::fs::canonicalize(dir.parent()?).ok()?.join(dir.file_name()?);
                let dir = std::fs::canonicalize(dir).ok().filter(|real| *real == name)?;
                let held = Held::new(&dir)?;
                let same = held.is_in(&dir) && is_at(lock, &dir.join(LOCK)) && held.is_in(&dir);
                (same && crate::file_access::check_write_canonical(&dir).is_ok()).then_some(Folder { dir, held })
            }

            /// The browser has no other program that could change `dir`.
            #[cfg(not(windows))]
            pub(super) fn open(dir: &Path, _: &File) -> Option<Folder> {
                Some(Folder { dir: dir.to_owned() })
            }

            pub(super) fn remove(&self, name: &str) -> bool {
                let path = self.dir.join(name);
                let _ = std::fs::remove_file(&path);
                matches!(std::fs::symlink_metadata(&path), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
            }

            pub(super) fn clear(&self) -> bool {
                let Ok(entries) = std::fs::read_dir(&self.dir) else { return false };
                let mut cleared = true;
                for entry in entries {
                    let Ok(entry) = entry else { return false };
                    if entry.file_name() == LOCK || self.keeps(&entry.file_name()) {
                        continue;
                    }
                    let path = entry.path();
                    // (a link is deleted, not followed; Windows deletes one to a folder as a folder)
                    let gone = match entry.file_type() {
                        Ok(t) if t.is_dir() => std::fs::remove_dir_all(&path),
                        _ => std::fs::remove_file(&path).or_else(|_| std::fs::remove_dir(&path)),
                    };
                    cleared &= gone.is_ok();
                }
                cleared
            }

            #[cfg(windows)]
            fn keeps(&self, name: &std::ffi::OsStr) -> bool {
                self.held.name == *name
            }

            #[cfg(not(windows))]
            fn keeps(&self, _: &std::ffi::OsStr) -> bool {
                false
            }
        }

        /// A file of our own in the folder. Nobody else can delete it, so the folder is never empty, and
        /// Windows neither renames it nor turns it into a link. The file goes when it is closed.
        #[cfg(windows)]
        struct Held {
            name: std::ffi::OsString,
            file: File,
        }

        #[cfg(windows)]
        impl Held {
            fn new(dir: &Path) -> Option<Held> {
                use std::os::windows::fs::OpenOptionsExt;
                const DELETE: u32 = 0x0001_0000;
                const FILE_SHARE_READ: u32 = 0x1;
                const FILE_SHARE_WRITE: u32 = 0x2;
                const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
                // A power cut can leave one behind, which `clear` then deletes: take the next name.
                (0..100).find_map(|n| {
                    let name = std::ffi::OsString::from(format!("clearing-{}-{n}", std::process::id()));
                    // (no FILE_SHARE_DELETE: that is what keeps it)
                    let file = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .access_mode(DELETE)
                        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
                        .open(dir.join(&name))
                        .ok()?;
                    Some(Held { name, file })
                })
            }

            /// The file is in `dir`, with no link on the way.
            fn is_in(&self, dir: &Path) -> bool {
                let path = dir.join(&self.name);
                is_at(&self.file, &path) && std::fs::canonicalize(&path).is_ok_and(|real| real == path) && is_at(&self.file, &path)
            }
        }

        #[cfg(windows)]
        fn is_at(file: &File, path: &Path) -> bool {
            use same_file::Handle;
            let held = file.try_clone().and_then(Handle::from_file);
            // (compared while both are open)
            matches!((held, Handle::from_path(path)), (Ok(held), Ok(found)) if held == found)
        }
    }
}

/// Done with the leftover autosave `claim` holds, now recovered as `session` and autosaved again:
/// delete it, unless it holds audio that `session` names but couldn't load. That may be the only
/// copy, so the folder is marked as kept for good: nothing recovers or deletes it any more.
///
/// The error is the folder when it couldn't be marked: a later launch may offer or delete it.
pub fn retire(claim: Claim, session: &Session) -> std::result::Result<(), PathBuf> {
    let audio = claim.dir.join("Audio Files");
    // By name: the folder may have moved since (a portable install on another drive letter, or on
    // a system that separates folders the other way).
    let kept = session.sources.iter().filter(|src| session.pool.get(src.id).is_none()).any(|src| {
        let name = src.path.rsplit(['/', '\\']).next().filter(|name| !name.is_empty());
        name.is_some_and(|name| audio.join(name).try_exists().unwrap_or(true))
    });
    if !kept {
        claim.discard();
        return Ok(());
    }
    log::warn!("kept {}: it holds audio the recovery couldn't load", audio.display());
    // Either of the two protects the folder, so one that fails (a lock file another program has
    // open) doesn't cost the audio.
    let mut marked = false;
    for done in [write_synced(&claim.dir.join(KEPT), b""), std::fs::remove_file(claim.dir.join(LOCK))] {
        match done {
            Ok(()) => marked = true,
            Err(err) => log::warn!("{}: {err}", claim.dir.display()),
        }
    }
    if marked { Ok(()) } else { Err(claim.dir) }
}

/// Whether [`retire`] kept the folder `dir`, or it can't be told not to have.
fn is_kept(dir: &Path) -> bool {
    dir.join(KEPT).try_exists().unwrap_or(true) || !dir.join(LOCK).try_exists().unwrap_or(false)
}

/// Whether `left` was recovered since it was listed (in another window), and is kept for the audio
/// that couldn't be loaded.
pub fn was_kept(left: &Leftover) -> bool {
    left.dir.exists() && is_kept(&left.dir)
}

/// The autosave folder of a session confined to automation roots, in one of its write roots.
pub const AGENT_FOLDER: &str = "SoundCraft Autosave";

/// Delete the [`AGENT_FOLDER`] `root` when nothing is in it; any other autosave folder stays.
pub(crate) fn remove_if_unused(root: &Path) {
    if root.file_name().is_some_and(|n| n == AGENT_FOLDER) {
        // (fails, as it should, while anything is in it)
        let _ = std::fs::remove_dir(root);
    }
}

/// Folders inside the autosave folder are read this deep for what they mention.
#[cfg(not(target_arch = "wasm32"))]
const IMPORT_DEPTH: usize = 4;

/// How long a converted import must have been unused before it is removed. A SoundCraft from
/// before the marks doesn't hold them, so one still open may need a file only its Undo knows of.
#[cfg(not(target_arch = "wasm32"))]
const UNUSED_FOR: std::time::Duration = std::time::Duration::from_secs(14 * 24 * 60 * 60);

/// The most of that wait the time between two starts counts for. Where the clock was far wrong at
/// one start and right at the next, the jump is not the whole wait.
#[cfg(not(target_arch = "wasm32"))]
const MOST_AT_ONCE: std::time::Duration = std::time::Duration::from_secs(5 * 24 * 60 * 60);

/// What a mark says while its import is unused. Only a whole line counts, so one cut short is never
/// read as another time.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy)]
pub(crate) struct Unused {
    /// The seconds waited.
    waited: u64,
    /// The last start that found it unused, in seconds since 1970.
    seen: u64,
}

/// Opens the mark of a converted import to lock it and note in it how long it is unused.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn open_mark(mark: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new().read(true).write(true).open(mark)
}

/// Notes in a mark held here how long its import is unused, or that it is needed.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn set_unused(mut mark: &std::fs::File, unused: Option<Unused>) -> std::io::Result<()> {
    use std::io::{Seek as _, Write as _};
    if mark.metadata()?.len() > 0 {
        mark.set_len(0)?;
    } else if unused.is_none() {
        return Ok(());
    }
    mark.rewind()?;
    if let Some(Unused { waited, seen }) = unused {
        mark.write_all(format!("unused for {waited} seconds, seen at {seen}\n").as_bytes())?;
    }
    mark.sync_all()
}

#[cfg(not(target_arch = "wasm32"))]
fn unused(mut mark: &std::fs::File) -> Option<Unused> {
    use std::io::{Read as _, Seek as _};
    let mut text = String::new();
    mark.rewind().ok()?;
    mark.take(128).read_to_string(&mut text).ok()?;
    let (waited, seen) = text.strip_prefix("unused for ")?.strip_suffix('\n')?.split_once(" seconds, seen at ")?;
    Some(Unused { waited: waited.parse().ok()?, seen: seen.parse().ok()? })
}

/// The folder of a converted import that may be unused: its mark is held here, so no other
/// process takes it up meanwhile.
#[cfg(not(target_arch = "wasm32"))]
struct UnusedImport {
    dir: PathBuf,
    /// The folder's name, unlike any other: whatever needs its file mentions it.
    name: String,
    mark: PathBuf,
    lock: std::fs::File,
}

/// Removes the converted imports of sessions never saved under the autosave folder `root` that
/// nothing can need any more: no running SoundCraft holds them and nothing in `root` mentions
/// them, now and at every start for at least [`UNUSED_FOR`]. When anything there can't be read, none
/// is removed. Returns how many were.
#[cfg(not(target_arch = "wasm32"))]
pub fn remove_unused_imports(root: &Path) -> usize {
    // (with a clock before 1970 nothing has been unused for long)
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    remove_imports_unused_at(root, now.as_secs())
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn remove_imports_unused_at(root: &Path, now: u64) -> usize {
    let mut unused = free_imports(root);
    if let Err(e) = drop_mentioned(root, &mut unused, 0) {
        log::info!("{}: unused converted imports are kept for now: {e}", root.display());
        unused.iter().for_each(needed);
        return 0;
    }
    unused.iter().filter(|u| waited(u, now) && remove_import(u)).count()
}

/// The wait for an import that something may need starts again once nothing does.
#[cfg(not(target_arch = "wasm32"))]
fn needed(u: &UnusedImport) {
    if let Err(e) = set_unused(&u.lock, None) {
        log::warn!("{}: {e}", u.mark.display());
    }
}

/// Whether the unused import has been so for long enough. The wait starts at the first start that
/// finds it unused, and again when the clock was set back. A removal cut short had its wait.
#[cfg(not(target_arch = "wasm32"))]
fn waited(u: &UnusedImport, now: u64) -> bool {
    if u.mark.ends_with(crate::io::IMPORT_GOING) {
        return true;
    }
    let waited = match unused(&u.lock) {
        Some(last) if last.seen <= now => last.waited.saturating_add((now - last.seen).min(MOST_AT_ONCE.as_secs())),
        _ => 0,
    };
    if waited >= UNUSED_FOR.as_secs() {
        return true;
    }
    if let Err(e) = set_unused(&u.lock, Some(Unused { waited, seen: now })) {
        log::warn!("{}: {e}", u.mark.display());
    }
    false
}

/// The marked imports in the media folders in `root` whose marks are free.
#[cfg(not(target_arch = "wasm32"))]
fn free_imports(root: &Path) -> Vec<UnusedImport> {
    // (links are never followed)
    let folders = |dir: &Path| {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        entries.filter(|d| d.file_type().is_ok_and(|t| t.is_dir())).map(|d| d.path()).collect::<Vec<_>>()
    };
    let media = folders(root).into_iter().map(|d| d.join("Audio Files")).filter(|m| std::fs::symlink_metadata(m).is_ok_and(|m| m.is_dir()));
    let mut out = Vec::new();
    for dir in media.flat_map(|m| folders(&m)) {
        let Some(name) = dir.file_name().filter(|n| crate::io::is_import_folder(n)).and_then(|n| n.to_str()) else { continue };
        // One whose removal was cut short is taken up again.
        for mark in [crate::io::IMPORT_MARK, crate::io::IMPORT_GOING].map(|m| dir.join(m)) {
            if !std::fs::symlink_metadata(&mark).is_ok_and(|m| m.is_file()) {
                continue;
            }
            if let Ok(lock) = open_mark(&mark)
                && lock.try_lock().is_ok()
            {
                out.push(UnusedImport { dir: dir.clone(), name: name.to_ascii_lowercase(), mark, lock });
                break;
            }
        }
    }
    out
}

/// Drops from `unused` every import mentioned in a file under `dir`, whatever kind of file it is.
/// An error when something there can't be read, or a session or recording plan is damaged: what it
/// needs is not known then.
#[cfg(not(target_arch = "wasm32"))]
fn drop_mentioned(dir: &Path, unused: &mut Vec<UnusedImport>, depth: usize) -> std::io::Result<()> {
    let refuse = |path: &Path, why: &str| std::io::Error::other(format!("{}: {why}", path.display()));
    if unused.is_empty() {
        return Ok(());
    }
    if depth > IMPORT_DEPTH {
        return Err(refuse(dir, "too many folders"));
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let (path, kind) = (entry.path(), entry.file_type()?);
        if kind.is_dir() {
            if entry.file_name() != "Audio Files" {
                drop_mentioned(&path, unused, depth + 1)?;
            }
            continue;
        }
        if !kind.is_file() || entry.metadata()?.len() > crate::io::session_limit() {
            return Err(refuse(&path, "not a file that can be read"));
        }
        let mut bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            // Windows refuses to read a lock an open session holds; there is nothing in one.
            Err(_) if entry.file_name() == LOCK => continue,
            Err(e) => return Err(e),
        };
        let is_json = path.extension().is_some_and(|x| x.eq_ignore_ascii_case("scraft") || x.eq_ignore_ascii_case("json"));
        if is_json && serde_json::from_slice::<serde::de::IgnoredAny>(&bytes).is_err() {
            return Err(refuse(&path, "damaged"));
        }
        bytes.make_ascii_lowercase();
        let text = String::from_utf8_lossy(&bytes);
        unused.retain(|u| {
            let mentioned = text.contains(&u.name);
            if mentioned {
                needed(u);
            }
            !mentioned
        });
    }
    Ok(())
}

/// Deletes the import and its folder. False when it is needed after all, or can't be deleted now.
#[cfg(not(target_arch = "wasm32"))]
fn remove_import(u: &UnusedImport) -> bool {
    // Only what the import put there: with anything else in it, saved there by the user, say, the
    // folder stays as it is.
    let Ok(entries) = std::fs::read_dir(&u.dir).and_then(Iterator::collect::<std::io::Result<Vec<_>>>) else { return false };
    let mut files: Vec<_> = entries.into_iter().filter(|f| f.path() != u.mark).collect();
    let file = files.pop();
    let is_audio = |f: &std::fs::DirEntry| f.file_type().is_ok_and(|t| t.is_file()) && f.path().extension().is_some_and(|x| x == "wav");
    if !files.is_empty() || !file.as_ref().is_none_or(is_audio) {
        return false;
    }
    // Fails when the mark was taken off since: something relies on the file.
    let going = u.dir.join(crate::io::IMPORT_GOING);
    if std::fs::rename(&u.mark, &going).is_err() {
        return false;
    }
    // (open in another program, say: the next start tries again)
    if let Some(file) = file
        && let Err(e) = std::fs::remove_file(file.path())
    {
        log::warn!("{}: {e}", file.path().display());
        return false;
    }
    let _ = std::fs::remove_file(&going);
    let _ = std::fs::remove_dir(&u.dir);
    true
}

/// Create `dir` and its missing parents under the autosave root. On Unix every folder made here is
/// owner-only (`0o700`): autosaves and the takes of a session never saved are unsaved work, and
/// with the default mode other accounts on the machine could read them. A folder that already
/// exists keeps its mode.
pub fn create_folder(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// A new folder directly in `parent`, named `{prefix}-` and 32 random hex digits. It is made
/// exclusively (it is created by this call or the call fails), so a folder or link another account
/// put there first is never used, and the name cannot be guessed ahead. On Unix it is owner-only
/// (`0o700`); on other systems it has the mode `parent` gives it.
pub fn create_unique_folder(parent: &Path, prefix: &str) -> std::io::Result<PathBuf> {
    use std::hash::{BuildHasher, Hasher};
    // One plain name: a prefix like `../x` would make a sibling of `parent`, not a child.
    let mut parts = Path::new(prefix).components();
    if !matches!((parts.next(), parts.next()), (Some(std::path::Component::Normal(_)), None)) || prefix.contains(['/', '\\']) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the folder prefix must be a single name"));
    }
    for _ in 0..16 {
        let random = |_| std::collections::hash_map::RandomState::new().build_hasher().finish();
        let dir = parent.join(format!("{prefix}-{:016x}{:016x}", random(0), random(1)));
        // Only Unix sets a mode on the builder, so elsewhere it is never mutated.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "no unused folder name"))
}

fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = std::fs::File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    write_synced(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path)).map_err(|err| {
        let _ = std::fs::remove_file(&tmp);
        io_error(path, err)
    })?;
    // The renames of files that belong together reach the disk in the order they were made, also
    // when the power goes. (Not every filesystem can do it, and Windows has no such call.)
    #[cfg(unix)]
    if let Some(Err(err)) = path.parent().map(|dir| std::fs::File::open(dir).and_then(|d| d.sync_all())) {
        log::debug!("{}: {err}", path.display());
    }
    Ok(())
}

fn io_error(path: &Path, err: std::io::Error) -> EngineError {
    EngineError::Io(format!("{}: {err}", path.display()))
}

mod midi_log {
    //! The MIDI of a record pass, written into the autosave folder while it is played. The notes only
    //! become clips when the pass stops, so until then this file is all a crash would leave of them.
    //!
    //! One JSON value per line, appended as they come in: the [`MidiRecording`], then a
    //! `[at, device, status, data1, data2]` for each event, a `[track, {..}]` for each track that left
    //! record, a `{"lost", "looped"}` when either changed, before the events of the same write, and a bare number for
    //! the playhead. A crash can cut the last line short; everything before it still counts.
    //!
    //! Each pass has a file of its own, by its number, until a session with its clips is written.

    use super::{io_error, open_plain, write_atomically};
    use crate::io::{MAX_MIDI_TAKE_EVENTS, MidiLeft, MidiRecording, MidiTakeEvent};
    use crate::{EngineError, Result};
    use soundcraft_model::TrackId;
    use soundcraft_time::{MAX_POSITION, Range, Samples};
    use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    /// A pass's file is this, its number and [`FILE_END`].
    const FILE: &str = "midi-recording-";
    const FILE_END: &str = ".jsonl";
    /// While nothing is played, the playhead is written this often.
    const PLAYHEAD: Duration = Duration::from_millis(100);
    /// What was written reaches the disk itself, for a power cut, at most this often.
    const SYNC: Duration = Duration::from_secs(1);
    /// One more event than a take keeps: placing the take tells from it that it was cut.
    const MOST: usize = MAX_MIDI_TAKE_EVENTS + 1;
    /// After a failed write, the next one is tried this much later.
    const RETRY: Duration = Duration::from_secs(1);

    /// A line after the first.
    #[derive(serde::Serialize, serde::Deserialize)]
    #[serde(untagged)]
    enum Line {
        Event(Samples, u8, u8, u8, u8),
        Left(TrackId, MidiLeft),
        Playhead(Samples),
        /// [`super::Autosaver::midi_state`].
        State {
            lost: u64,
            looped: Option<Range>,
        },
    }

    fn file(dir: &Path, number: u64) -> PathBuf {
        dir.join(format!("{FILE}{number}{FILE_END}"))
    }

    /// The MIDI of a record pass, for the writer thread.
    pub(super) struct MidiLog {
        pub(super) number: u64,
        plan: MidiRecording,
        /// Events that never reached this thread. Their number says nothing of where they were.
        lost: u64,
        /// `lost` or the loop in `plan` isn't what the file says.
        changed: bool,
        events: Vec<MidiTakeEvent>,
        playhead: Samples,
        /// The tracks that left record during the pass.
        pub(super) left: Vec<(TrackId, MidiLeft)>,
        /// How many of `events` and of `left` are in the open folder, and how long that makes the file; `None`
        /// before the file is started there.
        written: Option<(usize, usize, u64)>,
        last: Option<Instant>,
        synced: Option<Instant>,
        /// Why the last write failed.
        pub(super) failed: Option<String>,
        /// The pass stopped and its clips are in the session.
        pub(super) placed: bool,
        /// The session with those clips is the next one to write: the file goes once it is.
        pub(super) ended: bool,
    }

    impl MidiLog {
        pub(super) fn new(number: u64, plan: MidiRecording) -> MidiLog {
            MidiLog {
                number,
                playhead: plan.start,
                plan,
                lost: 0,
                changed: false,
                events: Vec::new(),
                left: Vec::new(),
                written: None,
                last: None,
                synced: None,
                failed: None,
                placed: false,
                ended: false,
            }
        }

        pub(super) fn add(&mut self, events: &[MidiTakeEvent], playhead: Samples) {
            let room = MOST.saturating_sub(self.events.len());
            self.events.extend(events.iter().take(room));
            self.playhead = playhead;
        }

        pub(super) fn set_state(&mut self, lost: u64, looped: Option<Range>) {
            self.changed |= (self.lost, self.plan.looped) != (lost, looped);
            (self.lost, self.plan.looped) = (lost, looped);
        }

        /// The pass stopped: the next write takes in where, and leaves nothing of it off the disk itself.
        pub(super) fn place(&mut self) {
            self.placed = true;
            (self.last, self.synced) = (None, None);
        }

        /// How long until a write that failed is tried again (`None`: none failed).
        pub(super) fn retry_in(&self) -> Option<Duration> {
            self.failed.as_ref().map(|_| self.last.map_or(Duration::ZERO, |t| RETRY.saturating_sub(t.elapsed())))
        }

        /// The folder it was written into is gone: the next one gets all of it.
        pub(super) fn left_folder(&mut self) {
            self.written = None;
            self.failed = None;
        }

        /// Bring the file in `dir` up to date. After a failure (a full disk) it is tried again
        /// every [`RETRY`], and what is in the file already stays.
        pub(super) fn write(&mut self, dir: &Path) -> Result<()> {
            let (events, left, len) = self.written.unwrap_or_default();
            let new = self.events.get(events..).unwrap_or_default();
            let left = self.left.get(left..).unwrap_or_default();
            let since = self.last.map(|t| t.elapsed());
            // A stopped pass is done after one more write that worked.
            let up_to_date = if self.placed { since.is_some() && self.failed.is_none() } else { since.is_some_and(|t| t < PLAYHEAD) };
            let idle = self.written.is_some() && new.is_empty() && left.is_empty() && !self.changed && up_to_date;
            if idle || (self.failed.is_some() && since.is_some_and(|t| t < RETRY)) {
                return Ok(());
            }
            let mut text = String::new();
            let mut line = |l: serde_json::Result<String>| l.map(|l| text.extend([l.as_str(), "\n"]));
            let mut lines = || -> serde_json::Result<()> {
                if self.written.is_none() {
                    line(serde_json::to_string(&self.plan))?;
                }
                if self.changed || (self.written.is_none() && self.lost > 0) {
                    line(serde_json::to_string(&Line::State { lost: self.lost, looped: self.plan.looped }))?;
                }
                for e in new {
                    line(serde_json::to_string(&Line::Event(e.at, e.device, e.status, e.data1, e.data2)))?;
                }
                for (track, left) in left {
                    line(serde_json::to_string(&Line::Left(*track, *left)))?;
                }
                line(serde_json::to_string(&Line::Playhead(self.playhead)))
            };
            lines().map_err(|e| EngineError::Io(e.to_string()))?;
            let path = file(dir, self.number);
            let sync = self.synced.is_none_or(|t| t.elapsed() >= SYNC);
            let written = match self.written {
                Some(_) => append(&path, len, text.as_bytes(), sync).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        self.written = None;
                    }
                    io_error(&path, e)
                }),
                None => write_atomically(&path, text.as_bytes()),
            };
            self.failed = written.as_ref().err().map(ToString::to_string);
            if written.is_ok() {
                if sync || self.written.is_none() {
                    self.synced = Some(Instant::now());
                }
                self.written = Some((self.events.len(), self.left.len(), len.saturating_add(text.len() as u64)));
                self.changed = false;
            }
            self.last = Some(Instant::now());
            written
        }
    }

    /// Add `text` to the file, of which the first `len` bytes are good: a write that failed may
    /// have left half a line after them. With `sync` all of it is on the disk before this returns.
    fn append(path: &Path, len: u64, text: &[u8], sync: bool) -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).open(path)?;
        f.set_len(len)?;
        f.seek(SeekFrom::Start(len))?;
        f.write_all(text)?;
        if sync { f.sync_data() } else { Ok(()) }
    }

    /// Delete the file of the pass `number`, if there is one.
    pub(super) fn remove(dir: &Path, number: u64) -> Result<()> {
        let path = file(dir, number);
        match std::fs::remove_file(&path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(io_error(&path, err)),
            _ => Ok(()),
        }
    }

    /// What each pass was recording, what was played, and where the playhead got to.
    pub(super) type Take = (MidiRecording, Vec<MidiTakeEvent>, Samples);

    /// A pass as far as its file could be read.
    pub(super) struct Pass {
        pub(super) take: Option<Take>,
        /// How many events of it were lost while it was recorded, with no mark among the events.
        pub(super) lost: u64,
        /// Why that isn't all the file holds. A last line that a crash cut short is no loss.
        pub(super) loss: Option<Loss>,
    }

    pub(super) struct Loss {
        pub(super) error: String,
        /// The file couldn't be read now, which says nothing about what is in it.
        pub(super) retry: bool,
    }

    /// The numbers of the passes with a file in the autosave folder `dir`.
    fn numbers(dir: &Path) -> impl Iterator<Item = u64> {
        let number = |f: std::fs::DirEntry| f.file_name().to_str()?.strip_prefix(FILE)?.strip_suffix(FILE_END)?.parse().ok();
        std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(number)
    }

    /// No pass in `dir` has a link, or anything else that isn't a plain file, in place of its file.
    pub(super) fn all_plain(dir: &Path) -> bool {
        numbers(dir).all(|n| std::fs::symlink_metadata(file(dir, n)).map_or(true, |m| m.is_file()))
    }

    /// The MIDI passes after the pass `held` in the autosave folder `dir`, oldest first.
    pub(super) fn read_passes(dir: &Path, held: u64) -> Vec<Pass> {
        let number = |f: std::fs::DirEntry| f.file_name().to_str()?.strip_prefix(FILE)?.strip_suffix(FILE_END)?.parse::<u64>().ok();
        let listed = std::fs::read_dir(dir).and_then(Iterator::collect::<std::io::Result<Vec<_>>>);
        let files = match listed {
            Ok(files) => files,
            Err(err) => return vec![Pass { take: None, lost: 0, loss: Some(unread(dir, &err)) }],
        };
        let mut passes: Vec<u64> = files.into_iter().filter_map(number).filter(|&n| n > held).collect();
        passes.sort_unstable();
        passes.into_iter().map(|n| read_pass(&file(dir, n))).collect()
    }

    #[cfg(test)]
    pub(super) fn read(dir: &Path, held: u64) -> Vec<Take> {
        read_passes(dir, held).into_iter().filter_map(|p| p.take).collect()
    }

    fn unread(path: &Path, err: &std::io::Error) -> Loss {
        Loss { error: format!("{}: {err}", path.display()), retry: true }
    }

    fn read_pass(path: &Path) -> Pass {
        let damaged = |what: &str| Some(Loss { error: format!("{}: {what}", path.display()), retry: false });
        let Some(file) = open_plain(path) else {
            let why = std::fs::File::open(path).err().map_or_else(|| "it isn't a plain file".into(), |err| err.to_string());
            // (it may be readable later: nothing is known about what it holds)
            return Pass { take: None, lost: 0, loss: Some(Loss { error: format!("{}: {why}", path.display()), retry: true }) };
        };
        let mut file = BufReader::new(file);
        let mut loss = None;
        // A last line without its end was cut short, and may still read as a (wrong) number. After a power cut there can
        // be zeros where the last lines belong: those are lost.
        let mut next_line = |loss: &mut Option<Loss>| {
            let mut line = Vec::new();
            match file.read_until(b'\n', &mut line) {
                Ok(_) => {
                    let text = String::from_utf8_lossy(&line);
                    if matches!(text, std::borrow::Cow::Owned(_)) {
                        *loss = damaged("there are bytes in it that aren't text");
                    }
                    let line = text.into_owned();
                    if line.contains('\0') {
                        *loss = damaged("there are zeros in it");
                    }
                    line.ends_with('\n').then_some(line)
                }
                Err(err) => {
                    *loss = Some(unread(path, &err));
                    None
                }
            }
        };
        let Some(mut plan) = next_line(&mut loss).and_then(|l| serde_json::from_str::<MidiRecording>(&l).ok()) else {
            let mut loss = loss.or_else(|| damaged("it doesn't say what was being recorded"));
            // Without it nothing says where the notes go, but they are there: the file isn't thrown away.
            if next_line(&mut None).is_some()
                && let Some(loss) = &mut loss
            {
                loss.retry = true;
            }
            return Pass { take: None, lost: 0, loss };
        };
        let on_timeline = |at: &Samples| (-MAX_POSITION..=MAX_POSITION).contains(at);
        if ![Some(plan.start), plan.punch.map(|r| r.start), plan.punch.map(|r| r.end), plan.looped.map(|r| r.start), plan.looped.map(|r| r.end)]
            .iter()
            .flatten()
            .all(on_timeline)
        {
            return Pass { take: None, lost: 0, loss: damaged("the take is outside the timeline") };
        }
        let (mut events, mut playhead, mut lost) = (Vec::new(), plan.start, 0);
        while let Some(line) = next_line(&mut loss) {
            match serde_json::from_str::<Line>(&line) {
                // (no more than this is written, and placing the take tells that it was cut)
                Ok(Line::Event(..)) if events.len() >= MOST => break,
                Ok(Line::Event(at, device, status, data1, data2)) if on_timeline(&at) => {
                    // The next round: the playhead noted before it says nothing about this one.
                    if let (MidiTakeEvent::WRAP, Some(l)) = (status, plan.looped) {
                        playhead = l.start;
                    }
                    events.push(MidiTakeEvent { at, device, status, data1, data2 });
                }
                Ok(Line::Left(track, left)) if on_timeline(&left.at) => {
                    for input in plan.inputs.iter_mut().filter(|i| i.track == track && i.left.is_none()) {
                        input.left = Some(left);
                    }
                }
                Ok(Line::Playhead(at)) if on_timeline(&at) => playhead = at,
                Ok(Line::State { lost: now, looped }) if looped.is_none_or(|l| on_timeline(&l.start) && on_timeline(&l.end)) => {
                    (lost, plan.looped) = (now, looped);
                }
                // What comes after it was recorded as well.
                _ => loss = damaged("a line in it is damaged"),
            }
        }
        Pass { take: Some((plan, events, playhead)), lost, loss }
    }
}

#[cfg(test)]
mod tests_folder;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::open_session;
    use craft_audio::AudioBuffer;

    #[test]
    fn unique_folders_are_new_and_owner_only() {
        let parent = std::env::temp_dir().join(format!("soundcraft-unique-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        std::fs::create_dir_all(&parent).unwrap();
        let (a, b) = (create_unique_folder(&parent, "T").unwrap(), create_unique_folder(&parent, "T").unwrap());
        assert_ne!(a, b);
        assert!(a.is_dir() && a.parent() == Some(parent.as_path()));
        assert_eq!(a.file_name().unwrap().len(), "T-".len() + 32);
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&a).unwrap().permissions()) & 0o777, 0o700);
        assert!(create_unique_folder(&parent.join("missing"), "T").is_err(), "no parents are made");
        for bad in ["../outside", "a/b", "a\\b", "..", ".", "", "/abs"] {
            assert!(create_unique_folder(&parent, bad).is_err(), "{bad:?} is not a single name");
        }
        let _ = std::fs::remove_dir_all(&parent);
    }

    use serde_json::json;
    use soundcraft_model::{ChannelFormat, Clip, FileFormat, TrackKind};

    /// Recovery loads document edits without re-enabling live inputs from an autosave.
    #[test]
    fn recovered_live_input_states_start_disabled() {
        let root = folder("live-input-recovery");
        let mut e = Engine::default();
        e.execute("track.new", &json!({})).unwrap();
        let track = e.session().tracks[0].id;
        e.execute("mix.record_arm", &json!({"tracks": [track.0], "value": true})).unwrap();
        e.execute("mix.input_monitor", &json!({"tracks": [track.0], "value": true})).unwrap();
        e.execute("mix.volume", &json!({"tracks": [track.0], "db": -6.0})).unwrap();
        let mut autosave = Autosave::create(&root, "Live inputs").unwrap();
        autosave.write(e.session(), None, None).unwrap();
        drop(autosave);
        let mut recovered = Engine::default();
        recover(&mut recovered, &leftovers(&root)[0]).unwrap();
        let mixer = &recovered.session().track(track).unwrap().mixer;
        assert!(!mixer.record_arm && !mixer.input_monitor);
        assert_eq!(mixer.volume_db, -6.0);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The session open before, or another one recovered, can have the same plugin in the same slot of the same track.
    #[test]
    fn a_recovered_session_gives_each_of_its_plugin_slots_a_generation_not_seen_before() {
        let root = folder("plugin-slot-recovery");
        let mut e = Engine::default();
        e.execute("track.new", &json!({"kind": "instrument", "name": "Keys"})).unwrap();
        e.execute("mix.instrument", &json!({"track": "Keys", "plugin": "sampler"})).unwrap();
        e.execute("mix.insert", &json!({"track": "Keys", "plugin": "gain", "slot": 2})).unwrap();
        let track = e.session().tracks[0].id;
        let mut autosave = Autosave::create(&root, "Plugins").unwrap();
        autosave.write(e.session(), None, None).unwrap();
        drop(autosave);
        let left = leftovers(&root);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..3 {
            for slot in [2, soundcraft_mix::INSTRUMENT_SLOT] {
                assert!(seen.insert((slot, e.state_generation(track, slot))), "slot {slot} goes on with the last session's instance");
            }
            recover(&mut e, &left[0]).unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("soundcraft-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// Moves a saved session file's mtime a second into the past. Filesystems with coarse
    /// timestamps (tmpfs) can give it and an autosave written right after it the same mtime,
    /// and `leftovers` only offers autosaves strictly newer than the file they came from.
    fn backdate(path: &Path) {
        let then = SystemTime::now() - Duration::from_secs(1);
        std::fs::File::options().write(true).open(path).unwrap().set_modified(then).unwrap();
    }

    fn record(e: &mut Engine, level: f32) {
        let before = e.session_arc();
        let s = e.session_mut();
        let t = match s.tracks.first() {
            Some(t) => t.id,
            None => s.add_track(TrackKind::Audio, ChannelFormat::Mono, None),
        };
        let src =
            crate::io::add_source(s, "Audio 1_01", AudioBuffer { sample_rate: 48_000, channels: vec![vec![level; 4_800]] }, None, FileFormat::Wav);
        let id = s.new_clip_id();
        crate::edit::place_clip(s, t, Clip::audio(id, "Audio 1_01", src, 0, 0, 4_800));
        e.push_undo("Record", before);
    }

    fn levels(e: &Engine) -> Vec<f32> {
        let s = e.session();
        s.sources.iter().map(|src| s.pool.get(src.id).map_or(f32::NAN, |a| a.buffer.channels[0][0])).collect()
    }

    #[test]
    fn saved_audio_is_referenced_and_takes_are_copied_once() {
        let dir = folder("autosave-copies");
        let path = dir.join("Song/Song.scraft");
        let mut e = Engine::default();
        record(&mut e, 0.5);
        crate::io::save_session(&mut e, &path.to_string_lossy()).unwrap();
        backdate(&path);
        record(&mut e, -0.25);
        let mut a = Autosave::create(&dir.join("Autosave"), "Song").unwrap();
        a.write(e.session(), e.path.as_deref(), None).unwrap();
        a.write(e.session(), e.path.as_deref(), None).unwrap();
        assert_eq!(std::fs::read_dir(a.dir.join("Audio Files")).unwrap().count(), 1);
        drop(a);
        let left = leftovers(&dir.join("Autosave"));
        let mut r = Engine::default();
        assert_eq!(recover(&mut r, &left[0]).unwrap(), Vec::<String>::new());
        let paths: Vec<_> = r.session().sources.iter().map(|s| (s.path.starts_with("Audio Files/"), s.unsaved)).collect();
        assert_eq!(paths, [(true, false), (false, true)]);
        assert_eq!(levels(&r), [0.5, -0.25]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Undo past a Save As goes back to a session whose paths mean the folder saved in before. A file
    /// of the same name in the new folder holds other audio, so it isn't the one to recover.
    #[test]
    fn a_session_undone_past_a_save_as_recovers_its_own_audio() {
        let dir = Gone(folder("autosave-undone-save-as"));
        let mut e = Engine::default();
        record(&mut e, 0.5);
        record(&mut e, -0.25);
        crate::io::save_session(&mut e, &dir.0.join("First/Song.scraft").to_string_lossy()).unwrap();
        let before = e.session_arc();
        e.session_mut().sources.remove(0);
        e.push_undo("Clear Unused", before);
        let second = dir.0.join("Second/Song.scraft");
        crate::io::save_session(&mut e, &second.to_string_lossy()).unwrap();
        backdate(&second);
        e.undo();
        assert_eq!(levels(&e), [0.5, -0.25]);

        let mut a = Autosave::create(&dir.0.join("Autosave"), "Song").unwrap();
        a.write(e.session(), e.path.as_deref(), None).unwrap();
        drop(a);
        let mut r = Engine::default();
        assert_eq!(recover(&mut r, &leftovers(&dir.0.join("Autosave"))[0]).unwrap(), Vec::<String>::new());
        assert_eq!(levels(&r), [0.5, -0.25]);
    }

    /// A folder saved in before can be one that full paths aren't followed into (a network share other
    /// than the origin's; here a reserved device name). Its audio comes back all the same.
    #[test]
    fn a_session_undone_to_a_folder_full_paths_are_refused_for_keeps_its_audio() {
        let dir = Gone(folder("autosave-undone-refused"));
        let mut e = Engine::default();
        record(&mut e, 0.5);
        crate::io::save_session(&mut e, &dir.0.join("COM0/Song.scraft").to_string_lossy()).unwrap();
        let before = e.session_arc();
        e.session_mut().comments = "an edit".into();
        e.push_undo("Edit", before);
        let second = dir.0.join("Second/Song.scraft");
        crate::io::save_session(&mut e, &second.to_string_lossy()).unwrap();
        backdate(&second);
        e.undo();

        let mut a = Autosave::create(&dir.0.join("Autosave"), "Song").unwrap();
        a.write(e.session(), e.path.as_deref(), None).unwrap();
        drop(a);
        let left = leftovers(&dir.0.join("Autosave")).remove(0);
        let mut r = Engine::default();
        assert_eq!(recover(&mut r, &left).unwrap(), Vec::<String>::new());
        assert_eq!(levels(&r), [0.5]);
        // Saved again, the audio is in the new session's own folder.
        let third = dir.0.join("Third/Song.scraft");
        crate::io::save_session(&mut r, &third.to_string_lossy()).unwrap();
        std::fs::remove_dir_all(dir.0.join("COM0")).unwrap();
        let mut again = Engine::default();
        assert_eq!(crate::io::open_session(&mut again, &third).unwrap(), Vec::<String>::new());
        assert_eq!(levels(&again), [0.5]);
    }

    /// Undo past a Save As to a network share leaves the folder on this computer, while links and
    /// movies are still on the share. Recovery refuses them only where the session file saved to
    /// would too: Windows follows that share, the other systems open no share path. (The share
    /// here doesn't exist.)
    #[test]
    fn recovery_after_an_undo_past_save_as_follows_the_share_saved_to() {
        let dir = Gone(folder("autosave-undone-share-link"));
        let mut e = Engine::default();
        record(&mut e, 0.5);
        crate::io::save_session(&mut e, &dir.0.join("Old/Song.scraft").to_string_lossy()).unwrap();
        let src = &mut e.session_mut().sources[0];
        src.path = r"\\localhost\soundcraft-no-share\linked.wav".into();
        src.reference.external = true;
        let id = SourceId(e.session_mut().alloc());
        e.session_mut().videos.push(soundcraft_model::VideoSource {
            id,
            name: "movie".into(),
            path: r"\\localhost\soundcraft-no-share\movie.mov".into(),
            width: 0,
            height: 0,
            frame_rate: 0.0,
            duration: 0.0,
            codec: String::new(),
            offline: None,
        });
        let saved_to = r"\\localhost\soundcraft-no-share\Song.scraft";
        e.path = Some(saved_to.into());

        let mut a = Autosave::create(&dir.0.join("Autosave"), "Song").unwrap();
        a.write(e.session(), e.path.as_deref(), None).unwrap();
        drop(a);
        let mut r = Engine::default();
        let missing = recover(&mut r, &leftovers(&dir.0.join("Autosave"))[0]).unwrap();
        assert_eq!(missing.len(), 2, "{missing:?}");
        let refused = missing.iter().any(|m| m.contains("another computer"));
        let there = crate::io::stored_path(r"\\localhost\soundcraft-no-share\movie.mov", Path::new(saved_to));
        assert_eq!(refused, there.is_err(), "{missing:?}");

        // The session file can't be checked, so the recovery has none: another crash before it is
        // saved must still follow the share.
        assert_eq!(r.path, None);
        let mut a = Autosave::create(&dir.0.join("Again"), "Song").unwrap();
        a.write(r.session(), None, None).unwrap();
        drop(a);
        let mut again = Engine::default();
        let missing = recover(&mut again, &leftovers(&dir.0.join("Again"))[0]).unwrap();
        assert_eq!(missing.len(), 2, "{missing:?}");
        assert_eq!(missing.iter().any(|m| m.contains("another computer")), there.is_err(), "{missing:?}");
    }

    /// The song's own audio on the share saved to before goes along to the new share as a copy, so a link there
    /// is followed. Audio that was missing can't be copied: it is only found again from the folder it has.
    /// (Only Windows opens a path on a share.)
    #[cfg(windows)]
    #[test]
    fn missing_audio_keeps_the_folder_it_is_found_from() {
        for missing in [false, true] {
            let mut e = Engine::default();
            record(&mut e, 0.5);
            record(&mut e, -0.25);
            let s = e.session_mut();
            s.sources[0].path = r"\\localhost\old\Audio Files\take.wav".into();
            s.sources[1].path = r"\\localhost\new\linked.wav".into();
            s.sources[1].reference.external = true;
            if missing {
                s.pool.remove(s.sources[0].id);
            }
            let old = Path::new(r"\\localhost\old");
            s.folder = Some(old.to_path_buf());
            follow_from_saved_to(s, &old.join("Song.scraft"), Path::new(r"\\localhost\new\Song.scraft"));
            assert_eq!(s.folder.as_deref() == Some(old), missing);
        }
    }

    /// A write stopped between replacing the origin and the snapshot leaves the later origin beside
    /// the earlier snapshot, which is still recovered by the session files it was written for.
    #[test]
    fn an_interrupted_write_keeps_the_snapshots_session_files() {
        let dir = Gone(folder("autosave-interrupted-session-files"));
        let file = |name: &str| dir.0.join(name).join("Song.scraft").to_string_lossy().into_owned();
        let (first, later) = (file("First"), file("Later"));
        let mut e = Engine::default();
        record(&mut e, 0.5);
        let mut a = Autosave::create(&dir.0.join("Autosave"), "Song").unwrap();
        a.write(e.session(), Some(&first), None).unwrap();
        let snapshot = std::fs::read(a.dir.join(SESSION)).unwrap();
        e.session_mut().comments = "an edit".into();
        a.write(e.session(), Some(&later), None).unwrap();
        std::fs::write(a.dir.join(SESSION), &snapshot).unwrap();
        let (links, saved_to, _) = snapshot_links(&a.dir, Some(&later));
        assert_eq!((links, saved_to), (Some(PathBuf::from(&first)), Some(PathBuf::from(&first))));
    }

    /// The folder saved in before can lie inside the new one. The recovered session, saved again,
    /// has its audio in its own `Audio Files`, so the old folder can go.
    #[test]
    fn a_session_undone_past_a_save_as_to_the_folder_above_keeps_its_audio() {
        let dir = Gone(folder("autosave-undone-to-above"));
        let old = dir.0.join("Film/Old");
        let above = dir.0.join("Film/Song.scraft");
        let mut e = Engine::default();
        record(&mut e, 0.5);
        crate::io::save_session(&mut e, &old.join("Song.scraft").to_string_lossy()).unwrap();
        let before = e.session_arc();
        e.session_mut().comments = "an edit".into();
        e.push_undo("Edit", before);
        crate::io::save_session(&mut e, &above.to_string_lossy()).unwrap();
        backdate(&above);
        e.undo();

        let mut a = Autosave::create(&dir.0.join("Autosave"), "Song").unwrap();
        a.write(e.session(), e.path.as_deref(), None).unwrap();
        drop(a);
        let left = leftovers(&dir.0.join("Autosave")).remove(0);
        let mut r = Engine::default();
        recover(&mut r, &left).unwrap();
        crate::io::save_session(&mut r, &above.to_string_lossy()).unwrap();

        std::fs::remove_dir_all(&old).unwrap();
        let mut again = Engine::default();
        assert_eq!(open_session(&mut again, &above).unwrap(), Vec::<String>::new());
        assert_eq!(levels(&again), [0.5]);
    }

    /// Audio away on a drive during a crash is found again once the drive is back, also after the
    /// recovered session was saved.
    #[test]
    fn a_recovered_session_saved_while_audio_is_missing_still_names_it() {
        let dir = Gone(folder("autosave-missing-saved"));
        let path = dir.0.join("Song/Song.scraft");
        let mut e = Engine::default();
        record(&mut e, 0.5);
        crate::io::save_session(&mut e, &path.to_string_lossy()).unwrap();
        backdate(&path);
        record(&mut e, -0.25);
        e.session_mut().sources[1].name = "Audio 1_02".into();
        let mut a = Autosave::create(&dir.0.join("Autosave"), "Song").unwrap();
        a.write(e.session(), e.path.as_deref(), None).unwrap();
        drop(a);
        let (audio, away) = (dir.0.join("Song/Audio Files"), dir.0.join("Away"));
        std::fs::rename(&audio, &away).unwrap();

        let left = leftovers(&dir.0.join("Autosave")).remove(0);
        let mut r = Engine::default();
        assert_eq!(recover(&mut r, &left).unwrap().len(), 1, "the saved take is away");
        crate::io::save_session(&mut r, &path.to_string_lossy()).unwrap();
        assert!(discard(&left));
        for f in std::fs::read_dir(&away).unwrap().flatten() {
            std::fs::rename(f.path(), audio.join(f.file_name())).unwrap();
        }
        let mut again = Engine::default();
        assert_eq!(open_session(&mut again, &path).unwrap(), Vec::<String>::new());
        assert_eq!(levels(&again), [0.5, -0.25]);
    }

    /// A long take at another rate than the session's plays from its file, so the autosave names that
    /// file instead of holding a copy; recovery converts it again, and it is still to be saved.
    #[test]
    fn a_take_playing_from_a_file_at_another_rate_is_referenced() {
        let dir = folder("autosave-other-rate");
        let path = dir.join("Song/Audio Files/Vox_01.wav");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let recorded = AudioBuffer { sample_rate: 44_100, channels: vec![(0..90_000).map(|i| (i % 331) as f32 / 400.0).collect()] };
        let opts = EncodeOptions::new(craft_audio::EncodeFormat::Wav).with_bit_depth(BitDepth::Float32);
        std::fs::write(&path, craft_audio::encode(&recorded, &opts).unwrap()).unwrap();
        let mut e = Engine::default();
        let song = dir.join("Song/Song.scraft").to_string_lossy().into_owned();
        crate::io::save_session(&mut e, &song).unwrap();
        backdate(Path::new(&song));
        let _threshold = crate::io::StreamThreshold::set(1);
        let track = e.execute("track.new", &json!({"format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap();
        let plan = crate::io::Recording { start: 0, pass: None, punch: None, rate: 44_100, takes: Vec::new(), placed: Vec::new() };
        crate::io::place_recording(&mut e, &plan, vec![(soundcraft_model::TrackId(track), path.clone())]);
        let src = e.session().sources[0].clone();
        assert!(src.unsaved);
        let audio = Arc::clone(e.session().pool.get(src.id).unwrap());
        let mut a = Autosave::create(&dir.join("Autosave"), "Song").unwrap();
        a.write(e.session(), e.path.as_deref(), None).unwrap();
        assert!(!a.dir.join("Audio Files").exists(), "the take was copied");
        drop(a);
        let mut r = Engine::default();
        assert_eq!(recover(&mut r, &leftovers(&dir.join("Autosave"))[0]).unwrap(), Vec::<String>::new());
        let src = r.session().sources[0].clone();
        assert!(src.unsaved);
        let recovered = r.session().pool.get(src.id).and_then(|a| soundcraft_mix::streamed(a));
        assert!(recovered.is_some_and(|take| take.converted()), "the recovered take was read into memory");
        let (back, played) = (r.session().pool.get(src.id).unwrap(), soundcraft_mix::whole(&audio).unwrap());
        assert!(soundcraft_mix::whole(back).unwrap().buffer.channels == played.buffer.channels);
        assert_eq!(crate::io::save_session(&mut r, &song).unwrap(), 1);
        assert!(!r.session().sources[0].unsaved);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The app goes away while a save is still writing such a take in the background, or before the
    /// session file is written: the take is recovered as it was, and the next save finds the copy.
    #[test]
    fn a_take_at_another_rate_survives_a_save_cut_off() {
        for finished in [false, true] {
            let dir = folder(if finished { "other-rate-copied" } else { "other-rate-cut" });
            let path = dir.join("Song/Audio Files/Vox_01.wav");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let recorded = AudioBuffer { sample_rate: 44_100, channels: vec![(0..90_000).map(|i| (i % 331) as f32 / 400.0).collect()] };
            let opts = EncodeOptions::new(craft_audio::EncodeFormat::Wav).with_bit_depth(BitDepth::Float32);
            std::fs::write(&path, craft_audio::encode(&recorded, &opts).unwrap()).unwrap();
            let raw = std::fs::read(&path).unwrap();
            let mut e = Engine::default();
            let song = dir.join("Song/Song.scraft").to_string_lossy().into_owned();
            crate::io::save_session(&mut e, &song).unwrap();
            backdate(Path::new(&song));
            let _threshold = crate::io::StreamThreshold::set(1);
            let track = e.execute("track.new", &json!({"format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap();
            let plan = crate::io::Recording { start: 0, pass: None, punch: None, rate: 44_100, takes: Vec::new(), placed: Vec::new() };
            crate::io::place_recording(&mut e, &plan, vec![(soundcraft_model::TrackId(track), path.clone())]);
            let played = soundcraft_mix::whole(e.session().pool.get(e.session().sources[0].id).unwrap()).unwrap();
            let mut a = Autosave::create(&dir.join("Autosave"), "Song").unwrap();
            a.write(e.session(), e.path.as_deref(), None).unwrap();
            let ahead = crate::cmd::save_ahead(&e, "session.save", &json!({}), 0, &[]).unwrap();
            if finished {
                ahead.run().unwrap();
            } else {
                // What a crash leaves of the file being written.
                std::fs::write(dir.join("Song/Audio Files/Vox_01_01.wav"), &raw[..raw.len() / 3]).unwrap();
            }
            drop((ahead, a, e));
            assert!(std::fs::read(&path).unwrap() == raw, "the recording itself is left alone");
            let mut r = Engine::default();
            assert_eq!(recover(&mut r, &leftovers(&dir.join("Autosave"))[0]).unwrap(), Vec::<String>::new());
            assert_eq!(crate::io::save_session(&mut r, &song).unwrap(), usize::from(!finished));
            let mut back = Engine::default();
            assert_eq!(crate::io::open_session(&mut back, &song).unwrap(), Vec::<String>::new());
            for e in [&r, &back] {
                let audio = soundcraft_mix::whole(e.session().pool.get(e.session().sources[0].id).unwrap()).unwrap();
                assert!(audio.buffer.channels == played.buffer.channels);
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Recovering again from an autosave whose session was saved since (one kept to place a take
    /// later) doesn't take that session's file, so a Save can't replace the newer work in it.
    #[test]
    fn a_recovery_of_a_session_saved_since_gets_no_file() {
        let dir = Gone(folder("autosave-saved-since"));
        let path = dir.0.join("Song/Song.scraft");
        let mut e = Engine::default();
        record(&mut e, 0.5);
        crate::io::save_session(&mut e, &path.to_string_lossy()).unwrap();
        backdate(&path);
        record(&mut e, -0.25);
        let mut a = Autosave::create(&dir.0.join("Autosave"), "Song").unwrap();
        a.write(e.session(), e.path.as_deref(), None).unwrap();
        drop(a);
        let left = leftovers(&dir.0.join("Autosave")).remove(0);
        let mut first = Engine::default();
        recover(&mut first, &left).unwrap();
        assert_eq!(first.path, left.origin, "the session's own file, before it's saved again");

        std::fs::File::options().write(true).open(&path).unwrap().set_modified(left.saved + Duration::from_secs(2)).unwrap();
        let mut again = Engine::default();
        recover(&mut again, &left).unwrap();
        assert_eq!(again.path, None);
        assert_eq!(levels(&again), [0.5, -0.25], "with all its audio");
    }

    /// A save the filesystem stamps with the autosave's own time (coarse timestamps), or one that
    /// changed the file's length, still counts as saved since: Save asks where.
    #[test]
    fn a_recovery_of_a_session_saved_in_the_autosaves_tick_gets_no_file() {
        let dir = Gone(folder("autosave-saved-same-tick"));
        let path = dir.0.join("Song/Song.scraft");
        let mut e = Engine::default();
        record(&mut e, 0.5);
        crate::io::save_session(&mut e, &path.to_string_lossy()).unwrap();
        backdate(&path);
        record(&mut e, -0.25);
        let mut a = Autosave::create(&dir.0.join("Autosave"), "Song").unwrap();
        a.write(e.session(), e.path.as_deref(), None).unwrap();
        drop(a);
        let left = leftovers(&dir.0.join("Autosave")).remove(0);
        let set_time = |t: SystemTime| std::fs::File::options().write(true).open(&path).unwrap().set_modified(t).unwrap();

        set_time(left.saved);
        let mut tie = Engine::default();
        recover(&mut tie, &left).unwrap();
        assert_eq!(tie.path, None, "a save in the autosave's own tick");

        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b" ").unwrap();
        set_time(left.saved - Duration::from_secs(1));
        let mut longer = Engine::default();
        recover(&mut longer, &left).unwrap();
        assert_eq!(longer.path, None, "a save that changed the file, stamped before the autosave");
    }

    /// An autosave whose record of the session file's length is missing or unreadable can't show
    /// that file is the one it came from: the recovery gets no file, and the file is left as it is.
    #[test]
    fn a_recovery_without_a_readable_origin_length_gets_no_file() {
        let dir = Gone(folder("autosave-no-origin-length"));
        let path = dir.0.join("Song/Song.scraft");
        let mut e = Engine::default();
        record(&mut e, 0.5);
        crate::io::save_session(&mut e, &path.to_string_lossy()).unwrap();
        backdate(&path);
        record(&mut e, -0.25);
        let mut a = Autosave::create(&dir.0.join("Autosave"), "Song").unwrap();
        a.write(e.session(), e.path.as_deref(), None).unwrap();
        drop(a);
        let left = leftovers(&dir.0.join("Autosave")).remove(0);
        let before = std::fs::read(&path).unwrap();
        let mut known = Engine::default();
        recover(&mut known, &left).unwrap();
        assert_eq!(known.path, left.origin, "with its length recorded, the session's own file");

        for written in [None, Some("not a length"), Some("")] {
            let record = left.dir.join(ORIGIN_LEN);
            match written {
                None => std::fs::remove_file(&record).unwrap(),
                Some(text) => std::fs::write(&record, text).unwrap(),
            }
            let mut r = Engine::default();
            recover(&mut r, &left).unwrap();
            assert_eq!(r.path, None, "{written:?}");
            assert_eq!(levels(&r), [0.5, -0.25], "{written:?}: with all its audio");
            assert!(r.execute("session.save", &json!({})).is_err(), "{written:?}: Save asks where");
            assert_eq!(std::fs::read(&path).unwrap(), before, "{written:?}: the session file is left as it was");
        }
    }

    #[test]
    fn linked_audio_is_neither_copied_nor_lost() {
        let dir = folder("autosave-linked");
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("linked.wav");
        let audio = AudioBuffer { sample_rate: 48_000, channels: vec![vec![0.5; 4_800]] };
        std::fs::write(&wav, craft_audio::encode(&audio, &EncodeOptions::default()).unwrap()).unwrap();
        let mut e = Engine::default();
        e.execute("file.import_audio", &json!({"path": wav, "link": true})).unwrap();
        let mut a = Autosave::create(&dir.join("Autosave"), "Song").unwrap();
        a.write(e.session(), None, None).unwrap();
        assert!(!a.dir.join("Audio Files").exists());
        drop(a);
        let mut r = Engine::default();
        assert_eq!(recover(&mut r, &leftovers(&dir.join("Autosave"))[0]).unwrap(), Vec::<String>::new());
        assert_eq!(r.session().sources, e.session().sources);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn recovered_link_in_the_session_folder_survives_save_and_reopen() {
        let dir = folder("autosave-link-home");
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("linked.wav");
        let song = dir.join("Song.scraft");
        let audio = AudioBuffer { sample_rate: 48_000, channels: vec![vec![0.5; 4_800]] };
        std::fs::write(&wav, craft_audio::encode(&audio, &EncodeOptions::default()).unwrap()).unwrap();
        let mut e = Engine::default();
        e.execute("file.import_audio", &json!({"path":wav,"link":true})).unwrap();
        e.execute("session.save", &json!({"path":song})).unwrap();
        backdate(&song);
        let mut a = Autosave::create(&dir.join("Autosave"), "Song").unwrap();
        a.write(e.session(), e.path.as_deref(), None).unwrap();
        drop(a);
        let mut r = Engine::default();
        assert!(recover(&mut r, &leftovers(&dir.join("Autosave"))[0]).unwrap().is_empty());
        r.execute("session.save", &json!({})).unwrap();
        let mut opened = Engine::default();
        assert_eq!(opened.execute("session.open", &json!({"path":song})).unwrap()["missing"], json!([]));
        assert_eq!(Path::new(&opened.session().sources[0].path), wav);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn recovered_bounce_preserves_the_original_relative_recording() {
        use serde_json::json;
        use soundcraft_model::FileFormat;

        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("Project");
        let dir = project.join("Audio Files");
        std::fs::create_dir_all(&dir).unwrap();
        let origin = project.join("Song.scraft");
        let take = dir.join("Take.wav");
        let audio = AudioBuffer { sample_rate: 48_000, channels: vec![vec![0.5; 4_800]] };
        let original = craft_audio::encode(&audio, &EncodeOptions::default()).unwrap();
        std::fs::write(&take, &original).unwrap();
        let mut e = Engine::default();
        e.session_mut().folder = Some(project);
        crate::io::add_source(e.session_mut(), "Take", audio, Some("Audio Files/Take.wav"), FileFormat::Wav);
        e.session_mut().sources[0].unsaved = false;
        let mut autosave = Autosave::create(&root.path().join("Autosave"), "Song").unwrap();
        std::fs::write(&origin, e.session().to_json().unwrap()).unwrap();
        autosave.write(e.session(), origin.to_str(), None).unwrap();
        let dir = autosave.dir.clone();
        drop(autosave);
        let mut recovered = Engine::default();
        let left = Leftover { dir, name: "Song".into(), origin: origin.to_str().map(str::to_owned), saved: SystemTime::now(), recording: false };
        assert!(recover(&mut recovered, &left).unwrap().is_empty());
        assert_eq!(recovered.session().sources[0].path, "Audio Files/Take.wav");
        let source = &recovered.session().sources[0];
        assert!(!crate::io::linked(source));
        assert!(soundcraft_mix::streamed(recovered.session().pool.get(source.id).unwrap()).is_none());
        let args = |path: &Path| json!({"path": path, "start": 0, "end": 1024, "replace": true});
        let error = recovered.execute("file.bounce_mix", &args(&take)).unwrap_err();
        assert!(error.to_string().contains("used by session media"), "{error}");
        assert_eq!(std::fs::read(&take).unwrap(), original);
        recovered.execute("file.bounce_mix", &args(&root.path().join("Mix.wav"))).unwrap();
    }

    #[test]
    fn sources_sharing_one_buffer_share_one_copy() {
        let dir = folder("autosave-aliases");
        let mut e = Engine::default();
        record(&mut e, 0.5);
        // Nine more source ids over the same decoded audio, as a session file may declare.
        let s = e.session_mut();
        let (src, audio) = (s.sources[0].clone(), s.pool.get(s.sources[0].id).cloned().unwrap());
        for _ in 0..9 {
            let id = SourceId(s.alloc());
            s.sources.push(soundcraft_model::Source { id, ..src.clone() });
            s.pool.insert(id, audio.clone());
        }
        let mut a = Autosave::create(&dir.join("Autosave"), "Song").unwrap();
        a.write(e.session(), None, None).unwrap();
        assert_eq!(std::fs::read_dir(a.dir.join("Audio Files")).unwrap().count(), 1, "one file for the ten ids");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_take_recorded_after_undo_gets_its_own_copy() {
        let dir = folder("autosave-undo");
        let mut e = Engine::default();
        record(&mut e, 0.5);
        let mut a = Autosave::create(&dir, "Untitled").unwrap();
        a.write(e.session(), None, None).unwrap();
        e.execute("edit.undo", &json!({})).unwrap();
        record(&mut e, -0.25);
        a.write(e.session(), None, None).unwrap();
        drop(a);
        let mut r = Engine::default();
        recover(&mut r, &leftovers(&dir)[0]).unwrap();
        assert_eq!(levels(&r), [-0.25]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Windows can't make a folder with a device's name; elsewhere a song may be in one.
    #[cfg(not(windows))]
    #[test]
    fn a_session_in_a_folder_named_like_a_device_is_recovered_with_its_audio() {
        let dir = folder("autosave-device-folder");
        let root = dir.join("Autosave");
        std::fs::create_dir_all(dir.join("AUX")).unwrap();
        let path = dir.join("AUX/Song.scraft").to_string_lossy().into_owned();
        let mut e = Engine::default();
        record(&mut e, 0.5);
        crate::io::save_session(&mut e, &path).unwrap();
        backdate(Path::new(&path));
        e.session_mut().name = "Changed".into();
        let mut a = Autosave::create(&root, "Song").unwrap();
        a.write(e.session(), Some(&path), None).unwrap();
        drop(a);
        let mut r = Engine::default();
        assert_eq!(recover(&mut r, &leftovers(&root)[0]).unwrap(), Vec::<String>::new());
        assert_eq!(levels(&r), [0.5]);
        // A take placed since the last save has its full path: it is kept by its path from the
        // song's folder, not copied, as it is already in the song's `Audio Files`.
        let take = dir.join("AUX/Audio Files").join(Path::new(&e.session().sources[0].path).file_name().unwrap());
        e.session_mut().sources[0].path = take.to_string_lossy().into_owned();
        let root = dir.join("Placed");
        let mut a = Autosave::create(&root, "Song").unwrap();
        a.write(e.session(), Some(&path), None).unwrap();
        assert!(!a.dir.join("Audio Files").exists(), "no copy of audio the song holds");
        drop(a);
        let mut r = Engine::default();
        assert_eq!(recover(&mut r, &leftovers(&root)[0]).unwrap(), Vec::<String>::new());
        assert_eq!(levels(&r), [0.5]);
        // Never saved, playing a file there: nothing to be relative to.
        e.session_mut().folder = None;
        let root = dir.join("Unsaved");
        let mut a = Autosave::create(&root, "Song").unwrap();
        a.write(e.session(), None, None).unwrap();
        drop(a);
        let mut r = Engine::default();
        assert_eq!(recover(&mut r, &leftovers(&root)[0]).unwrap(), Vec::<String>::new());
        assert_eq!(levels(&r), [0.5]);
        // A song in a folder whose name isn't valid Unicode (where the file system takes one), with
        // no session file: no anchor can name the folder, so its audio is copied, not kept relative.
        let odd = dir.join(<std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(b"odd-\xff".to_vec()));
        if std::fs::create_dir_all(odd.join("Audio Files")).is_ok() {
            let name = take.file_name().unwrap();
            std::fs::copy(&take, odd.join("Audio Files").join(name)).unwrap();
            e.session_mut().sources[0].path = Path::new("Audio Files").join(name).to_string_lossy().into_owned();
            e.session_mut().folder = Some(odd);
            let root = dir.join("Odd");
            let mut a = Autosave::create(&root, "Song").unwrap();
            a.write(e.session(), None, None).unwrap();
            assert!(a.dir.join("Audio Files").is_dir(), "the audio is copied");
            drop(a);
            let mut r = Engine::default();
            assert_eq!(recover(&mut r, &leftovers(&root)[0]).unwrap(), Vec::<String>::new());
            assert_eq!(levels(&r), [0.5]);
        }
        // A take the recovery placed from a kept plan, in the song's own folder: it is autosaved
        // by its path from the song's folder, which still tells the plan it is placed.
        {
            use crate::io::Take;
            let mut t = Engine::default();
            let track =
                soundcraft_model::TrackId(t.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap());
            let song = dir.join("AUX/Vox.scraft").to_string_lossy().into_owned();
            crate::io::save_session(&mut t, &song).unwrap();
            backdate(Path::new(&song));
            let file = dir.join("AUX/Audio Files/Vox_01.wav");
            let audio: Vec<u8> = (0..480).flat_map(|i| (i as f32 / 1000.0).to_le_bytes()).collect();
            std::fs::write(&file, [craft_audio::wav_float_header(48_000, 1, 100).unwrap(), audio].concat()).unwrap();
            let plan = Recording {
                start: 48_000,
                pass: None,
                punch: None,
                rate: 48_000,
                takes: vec![Take { track, path: file, channels: 1 }],
                placed: Vec::new(),
            };
            let root = dir.join("Plan");
            let mut a = Autosave::create(&root, "Vox").unwrap();
            a.write(t.session(), Some(&song), Some((&plan, false))).unwrap();
            drop(a);
            let mut placed = Engine::default();
            recover(&mut placed, &leftovers(&root)[0]).unwrap();
            assert_eq!(placed.session().sources.len(), 1);
            let root = dir.join("PlanAgain");
            let mut a = Autosave::create(&root, "Vox").unwrap();
            a.write(placed.session(), placed.path.as_deref(), Some((&plan, false))).unwrap();
            drop(a);
            let mut again = Engine::default();
            recover(&mut again, &leftovers(&root)[0]).unwrap();
            assert_eq!(again.session().sources.len(), 1, "placed once");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A link in such a folder is autosaved as it was stored, relative to the session: saving the
    /// recovered session must not take it from the autosave's folder. Nor must a second autosave
    /// of a recovery that got no file, or one whose origin was replaced and snapshot not.
    #[cfg(not(windows))]
    #[test]
    fn a_link_beside_a_session_in_a_folder_named_like_a_device_survives_recovery_and_save() {
        let dir = Gone(folder("autosave-device-link"));
        let home = dir.0.join("AUX");
        std::fs::create_dir_all(home.join("Audio Files")).unwrap();
        let audio = AudioBuffer { sample_rate: 48_000, channels: vec![vec![0.5; 4_800]] };
        let take = dir.0.join("Take.wav");
        std::fs::write(&take, craft_audio::encode(&audio, &EncodeOptions::default()).unwrap()).unwrap();
        std::fs::copy(&take, home.join("Audio Files/Take.wav")).unwrap();
        let song = home.join("Song.scraft").to_string_lossy().into_owned();
        let mut e = Engine::default();
        e.execute("file.import_audio", &json!({"path": take, "link": true})).unwrap();
        // As a session moved into the folder keeps it: linking a file there is refused.
        e.session_mut().sources[0].path = "Audio Files/Take.wav".into();
        e.session_mut().folder = Some(home.clone());
        e.execute("session.save", &json!({"path": song})).unwrap();
        backdate(Path::new(&song));
        let root = dir.0.join("Autosave");
        let mut a = Autosave::create(&root, "Song").unwrap();
        a.write(e.session(), Some(&song), None).unwrap();
        drop(a);
        let mut r = Engine::default();
        assert!(recover(&mut r, &leftovers(&root)[0]).unwrap().is_empty());
        r.execute("session.save", &json!({})).unwrap();
        let mut opened = Engine::default();
        assert_eq!(opened.execute("session.open", &json!({"path": song})).unwrap()["missing"], json!([]));
        assert_eq!(opened.session().sources[0].path, "Audio Files/Take.wav");

        // When the session file was saved again before Recover, the recovery has no file; the
        // autosave written right after it must still find the link from the folder it came from.
        backdate(Path::new(&song));
        let mut a = Autosave::create(&dir.0.join("First"), "Song").unwrap();
        a.write(e.session(), Some(&song), None).unwrap();
        drop(a);
        let left = leftovers(&dir.0.join("First")).remove(0);
        std::fs::File::options().write(true).open(&song).unwrap().set_modified(left.saved + Duration::from_secs(2)).unwrap();
        let mut first = Engine::default();
        assert!(recover(&mut first, &left).unwrap().is_empty());
        assert_eq!(first.path, None);
        let mut a = Autosave::create(&dir.0.join("Second"), "Song").unwrap();
        a.write(first.session(), first.path.as_deref(), None).unwrap();
        drop(a);
        let mut second = Engine::default();
        assert!(recover(&mut second, &leftovers(&dir.0.join("Second")).remove(0)).unwrap().is_empty());
        assert!(second.session().pool.get(second.session().sources[0].id).is_some());

        // Replacing the origin and the snapshot are two writes: a crash between them leaves the
        // new origin beside the old snapshot, whose relative paths are from the old one.
        backdate(Path::new(&song));
        let mut a = Autosave::create(&dir.0.join("Interrupted"), "Song").unwrap();
        a.write(e.session(), Some(&song), None).unwrap();
        let snapshot = std::fs::read(a.dir.join(SESSION)).unwrap();
        let elsewhere = dir.0.join("Elsewhere/Song.scraft").to_string_lossy().into_owned();
        // As Save As leaves the session: in its new folder.
        let mut moved = e.session().clone();
        moved.folder = Path::new(&elsewhere).parent().map(Path::to_path_buf);
        a.write(&moved, Some(&elsewhere), None).unwrap();
        assert_ne!(std::fs::read(a.dir.join(SESSION)).unwrap(), snapshot);
        std::fs::write(a.dir.join(SESSION), &snapshot).unwrap();
        drop(a);
        let mut third = Engine::default();
        assert!(recover(&mut third, &leftovers(&dir.0.join("Interrupted")).remove(0)).unwrap().is_empty());
        assert!(third.session().pool.get(third.session().sources[0].id).is_some());

        // A folder written before anchors had a file of their own names its session as the origin.
        let mut a = Autosave::create(&dir.0.join("Older"), "Song").unwrap();
        a.write(e.session(), Some(&song), None).unwrap();
        std::fs::remove_file(a.dir.join(LINKS)).unwrap();
        drop(a);
        let mut older = Engine::default();
        assert!(recover(&mut older, &leftovers(&dir.0.join("Older")).remove(0)).unwrap().is_empty());
        assert!(older.session().pool.get(older.session().sources[0].id).is_some());
    }

    #[test]
    fn the_writer_saves_the_newest_change_and_drops_the_folder_when_done() {
        let root = folder("autosave-writer");
        let w = Autosaver::new(root.clone());
        let mut e = Engine::default();
        for _ in 0..5 {
            record(&mut e, 0.5);
            w.write(e.session_arc(), None, None);
        }
        w.flush().unwrap();
        let file = std::fs::read_dir(&root).unwrap().flatten().map(|d| d.path().join(SESSION)).collect::<Vec<_>>();
        let mut r = Engine::default();
        open_session(&mut r, &file[0]).unwrap();
        assert_eq!((file.len(), r.session().sources.len()), (1, 5));
        w.close(false);
        w.flush().unwrap();
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        record(&mut e, 0.5);
        w.write(e.session_arc(), None, None);
        drop(w);
        let mut r = Engine::default();
        recover(&mut r, &leftovers(&root)[0]).unwrap();
        assert_eq!(r.session().sources.len(), 6);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_flush_gives_up_on_a_writer_that_never_answers() {
        let (tx, rx) = channel();
        let started = Instant::now();
        let gave_up = answer_within(&rx, Some(Duration::from_millis(50))).unwrap_err();
        assert!(gave_up.contains("didn't finish"), "{gave_up}");
        assert!(started.elapsed() < Duration::from_secs(30), "it did not wait for ever");
        tx.send(Ok(())).unwrap();
        assert_eq!(answer_within(&rx, Some(Duration::from_secs(30))), Ok(Ok(())), "an answer in time is the answer");
        drop(tx);
        assert_eq!(answer_within(&rx, Some(Duration::from_secs(30))), Ok(Err(STOPPED.into())), "a writer that is gone is a failure");
    }

    #[test]
    fn a_flush_within_a_limit_returns_the_write_that_finished() {
        let root = folder("autosave-flush-within");
        let w = Autosaver::new(root.clone());
        let mut e = Engine::default();
        record(&mut e, 0.5);
        w.write(e.session_arc(), None, None);
        w.flush_within(Duration::from_secs(60)).unwrap();
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_flush_that_succeeds_drops_the_failure_of_an_older_write() {
        let dir = folder("autosave-superseded");
        let root = dir.join("Autosave");
        let mut e = Engine::default();
        record(&mut e, 0.5);
        // A file where the folder goes: the first write fails.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&root, b"a file where the folder goes").unwrap();
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, None);
        assert!(w.flush().is_err(), "the write fails");
        assert_eq!(w.failure(), None, "a failure flush returned isn't reported again");
        // The older write fails in the background; the next one, flushed, succeeds.
        w.write(e.session_arc(), None, None);
        let (tx, rx) = channel();
        w.send(Job::Flush(tx));
        assert!(rx.recv().unwrap().is_err());
        std::fs::remove_file(&root).unwrap();
        w.write(e.session_arc(), None, None);
        w.flush().unwrap();
        assert_eq!(w.failure(), None, "the write that succeeded made the older failure good");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Autosaves are unsaved work: on Unix the folders the autosaver makes are owner-only, and an
    /// autosave root that already exists keeps its mode.
    #[cfg(unix)]
    #[test]
    fn the_autosaver_makes_owner_only_folders() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let base = folder("autosave-modes");
        let mut e = Engine::default();
        record(&mut e, 0.5);
        // A root that doesn't exist yet is made with the first autosave, owner-only like the
        // session's folder and the audio copied into it.
        let new = base.join("Autosave");
        let w = Autosaver::new(new.clone());
        w.write(e.session_arc(), None, None);
        w.flush().unwrap();
        let session = std::fs::read_dir(&new).unwrap().flatten().map(|d| d.path()).next().unwrap();
        assert_eq!((mode(&new), mode(&session), mode(&session.join("Audio Files"))), (0o700, 0o700, 0o700));
        w.close(false);
        w.flush().unwrap();
        // A root that already exists keeps its mode; the folders made inside it are owner-only.
        let old = base.join("old");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o755)).unwrap();
        let w = Autosaver::new(old.clone());
        w.write(e.session_arc(), None, None);
        w.flush().unwrap();
        let session = std::fs::read_dir(&old).unwrap().flatten().map(|d| d.path()).next().unwrap();
        assert_eq!((mode(&old), mode(&session)), (0o755, 0o700));
        // A session never saved records its takes into `<name>/Audio Files` under the root. Both
        // are made owner-only, and so is `Audio Files` in a take folder an earlier version left.
        let takes = old.join("Untitled").join("Audio Files");
        create_folder(&takes).unwrap();
        assert_eq!((mode(&old.join("Untitled")), mode(&takes)), (0o700, 0o700));
        let earlier = old.join("Earlier");
        std::fs::create_dir_all(&earlier).unwrap();
        std::fs::set_permissions(&earlier, std::fs::Permissions::from_mode(0o755)).unwrap();
        create_folder(&earlier.join("Audio Files")).unwrap();
        assert_eq!((mode(&earlier), mode(&earlier.join("Audio Files"))), (0o755, 0o700));
        w.close(false);
        w.flush().unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    fn take_header(channels: u16, rate: u32, frames: u64) -> std::io::Result<Vec<u8>> {
        crate::io::take_header(Path::new("Vox_01.wav"), rate, channels, frames)
    }

    /// A link in the autosave folder to a folder elsewhere is not offered, and what it leads to is not deleted, by
    /// Discard or at a start.
    #[cfg(unix)]
    #[test]
    fn a_link_in_the_autosave_folder_leaves_the_other_folder_alone() {
        let mut kept = Vec::new();
        for outdated in [false, true] {
            let dir = Gone(folder(&format!("autosave-link-{outdated}")));
            let (root, elsewhere) = (dir.0.join("Autosave"), dir.0.join("Elsewhere"));
            std::fs::create_dir_all(&root).unwrap();
            let song = dir.0.join("Song.scraft");
            std::fs::write(&song, "").unwrap();
            let mut e = Engine::default();
            record(&mut e, 0.5);
            let mut a = Autosave::create(&elsewhere, "Song").unwrap();
            a.write(e.session(), song.to_str().filter(|_| outdated), None).unwrap();
            let real = a.dir.clone();
            drop(a);
            if outdated {
                backdate(&real.join(SESSION));
            }
            let mut left = find(&elsewhere).unwrap().remove(0).0;
            std::os::unix::fs::symlink(&real, root.join("Song 1")).unwrap();
            assert!(leftovers(&root).is_empty() && find(&root).unwrap().is_empty());
            // It can become a link after it was offered.
            left.dir = root.join("Song 1");
            assert!(!discard(&left));
            kept.push(std::fs::read_dir(real.join("Audio Files")).map_or(0, Iterator::count));
        }
        assert_eq!(kept, [1, 1], "files left in the other folder: after Discard, and after a start with an outdated one");
    }

    #[test]
    fn a_take_still_recording_at_a_crash_is_placed_on_recovery() {
        use crate::io::Take;
        let dir = folder("autosave-take");
        let root = dir.join("Autosave");
        let mut e = Engine::default();
        let track =
            soundcraft_model::TrackId(e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap());
        let take = root.join(sanitize_name(&e.session().name)).join("Audio Files/Vox_01.wav");
        std::fs::create_dir_all(take.parent().unwrap()).unwrap();
        let audio: Vec<u8> = (0..480).flat_map(|i| (i as f32 / 1000.0).to_le_bytes()).collect();
        std::fs::write(&take, [craft_audio::wav_float_header(48_000, 1, 100).unwrap(), audio].concat()).unwrap();
        let plan = Recording {
            start: 48_000,
            pass: None,
            punch: None,
            rate: 48_000,
            takes: vec![Take { track, path: take, channels: 1 }],
            placed: Vec::new(),
        };
        let clips = |e: &Engine| e.session().track(track).unwrap().clips().iter().map(|c| (c.start, c.length)).collect::<Vec<_>>();
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(plan.clone()));
        drop(w);
        let left = leftovers(&root);
        assert!(left[0].recording);
        let mut r = Engine::default();
        recover(&mut r, &left[0]).unwrap();
        assert_eq!(clips(&r), [(48_000, 480)], "all of the take, its last second included");
        assert!(discard(&left[0]));
        let w = Autosaver::new(root.clone());
        w.write(r.session_arc(), None, Some(plan));
        drop(w);
        let mut again = Engine::default();
        recover(&mut again, &leftovers(&root)[0]).unwrap();
        assert_eq!((clips(&again), again.session().sources.len()), (vec![(48_000, 480)], 1), "placed once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A crash in a version that recorded a session named AUX into a folder called AUX. Windows can't
    /// make that folder.
    #[cfg(not(windows))]
    #[test]
    fn a_take_in_a_folder_named_like_a_device_is_placed_on_recovery() {
        let dir = folder("autosave-device-take");
        let root = dir.join("Autosave");
        let mut e = Engine::default();
        e.execute("session.new", &json!({"name": "AUX"})).unwrap();
        let track = e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap();
        let track = soundcraft_model::TrackId(track);
        let take = root.join("AUX/Audio Files/Vox_01.wav");
        std::fs::create_dir_all(take.parent().unwrap()).unwrap();
        std::fs::write(&take, [craft_audio::wav_float_header(48_000, 1, 480).unwrap(), vec![0; 480 * 4]].concat()).unwrap();
        let takes = vec![crate::io::Take { track, path: take, channels: 1 }];
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(Recording { start: 0, pass: None, punch: None, rate: 48_000, takes, placed: Vec::new() }));
        drop(w);
        let mut r = Engine::default();
        recover(&mut r, &leftovers(&root)[0]).unwrap();
        assert_eq!(r.session().track(track).unwrap().clips().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A crash early in the first pass of a loop recording is no choice to discard the take:
    /// recovery places the partial pass from the loop start, however short it is.
    #[test]
    fn a_loop_take_cut_off_early_in_its_first_pass_is_placed_on_recovery() {
        use crate::io::Take;
        let dir = folder("autosave-loop-take");
        let root = dir.join("Autosave");
        let mut e = Engine::default();
        let track =
            soundcraft_model::TrackId(e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap());
        let take = root.join(sanitize_name(&e.session().name)).join("Audio Files/Vox_01.wav");
        std::fs::create_dir_all(take.parent().unwrap()).unwrap();
        // 480 samples of a 4,800-sample loop, a tenth of the first pass.
        let audio: Vec<u8> = (0..480).flat_map(|i| (i as f32 / 1000.0).to_le_bytes()).collect();
        std::fs::write(&take, [craft_audio::wav_float_header(48_000, 1, 480).unwrap(), audio].concat()).unwrap();
        let plan = Recording {
            start: 48_000,
            pass: Some(4_800),
            punch: Some(soundcraft_time::Range::new(48_000, 52_800)),
            rate: 48_000,
            takes: vec![Take { track, path: take, channels: 1 }],
            placed: Vec::new(),
        };
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(plan.clone()));
        drop(w);
        let left = leftovers(&root);
        let mut r = Engine::default();
        recover(&mut r, &left[0]).unwrap();
        let clips: Vec<_> = r.session().track(track).unwrap().clips().iter().map(|c| (c.start, c.length)).collect();
        assert_eq!(clips, [(48_000, 480)], "the partial first pass is placed");
        discard(&left[0]);
        // The same plan kept by a Stop the user asked for (its take couldn't be read then) keeps
        // the Stop's rule: a first pass stopped before its middle is not placed.
        let w = Autosaver::new(root.clone());
        w.write_plan(e.session_arc(), None, Some(plan), true);
        drop(w);
        let mut stopped = Engine::default();
        recover(&mut stopped, &leftovers(&root)[0]).unwrap();
        assert!(stopped.session().track(track).unwrap().clips().is_empty(), "a Stop's plan keeps the Stop's rule");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Saving the session, or saving it somewhere else, while it records leaves the running take in
    /// the folder it was started in: a crash then must not leave it out.
    #[test]
    fn a_take_still_recording_when_its_session_was_saved_elsewhere_is_placed_on_recovery() {
        use crate::io::Take;
        // `None` is a session never saved; `flush` writes each step, else only the newest is.
        for (from, flush) in [(None, true), (None, false), (Some("First"), true), (Some("First"), false)] {
            let dir = Gone(folder("autosave-take-saved-elsewhere"));
            let root = dir.0.join("Autosave");
            let file = |folder: &str| dir.0.join(folder).join("Song.scraft").to_string_lossy().into_owned();
            let mut e = Engine::default();
            let track =
                soundcraft_model::TrackId(e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap());
            let origin = from.map(file);
            let take = take_folder(&root, &e.session().name, origin.as_deref()).join("Vox_01.wav");
            std::fs::create_dir_all(take.parent().unwrap()).unwrap();
            std::fs::write(&take, [take_header(1, 48_000, 100).unwrap(), vec![0; 480 * 4]].concat()).unwrap();
            let plan = Recording {
                start: 48_000,
                pass: None,
                punch: None,
                rate: 48_000,
                takes: vec![Take { track, path: take, channels: 1 }],
                placed: Vec::new(),
            };
            let w = Autosaver::new(root.clone());
            w.write(e.session_arc(), origin, Some(plan.clone()));
            for to in ["Second", "Third"] {
                if flush {
                    w.flush().unwrap();
                }
                std::fs::create_dir_all(dir.0.join(to)).unwrap();
                e.session_mut().name = format!("Song {to}");
                w.write(e.session_arc(), Some(file(to)), Some(plan.clone()));
            }
            drop(w);
            let mut r = Engine::default();
            let skipped = recover(&mut r, &leftovers(&root)[0]).unwrap();
            let clips: Vec<_> = r.session().track(track).unwrap().clips().iter().map(|c| (c.start, c.length)).collect();
            assert_eq!(clips, [(48_000, 480)], "from {from:?}, each step written: {flush}: {skipped:?}");
        }
    }

    #[test]
    fn midi_still_recording_at_a_crash_is_placed_on_recovery() {
        let dir = folder("autosave-midi");
        let root = dir.join("Autosave");
        let mut e = Engine::default();
        let track = soundcraft_model::TrackId(
            e.execute("track.new", &json!({"name": "Keys", "kind": "instrument", "format": "stereo"})).unwrap()["tracks"][0].as_u64().unwrap(),
        );
        e.execute("mix.record_arm", &json!({"tracks": [track.0], "value": true})).unwrap();
        let notes = |e: &Engine| -> Vec<(Samples, Samples, Vec<u8>)> {
            let clips = e.session().track(track).unwrap().clips();
            clips
                .iter()
                .map(|c| match &c.content {
                    soundcraft_model::ClipContent::Midi { sequence, .. } => (c.start, c.length, sequence.notes.iter().map(|n| n.pitch).collect()),
                    _ => (c.start, c.length, Vec::new()),
                })
                .collect()
        };
        let key = |at, status, pitch| MidiTakeEvent { at, device: 0, status, data1: pitch, data2: 100 };
        let pass =
            |punch| MidiRecording { start: 1_000, punch, looped: None, devices: vec!["Keys".into()], inputs: crate::io::midi_record_inputs(&e) };
        let plan = Recording { start: 1_000, pass: None, punch: None, rate: 0, takes: Vec::new(), placed: Vec::new() };
        let recovered = |root: &Path| {
            let left = leftovers(root);
            let mut r = Engine::default();
            recover(&mut r, &left[0]).unwrap();
            (r, left)
        };

        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(plan.clone()));
        w.begin_midi(pass(None));
        w.midi_played(vec![key(2_000, 0x90, 60), key(9_000, 0x80, 60)], 9_500);
        w.flush().unwrap();
        // The session's folder is given up during the pass (a save): the next one has it all.
        w.close(false);
        w.write(e.session_arc(), None, Some(plan.clone()));
        w.midi_played(vec![key(12_000, 0x90, 64)], 20_000);
        drop(w);
        let (r, left) = recovered(&root);
        assert_eq!(notes(&r), [(1_000, 19_000, vec![60, 64])], "up to where the playhead was");

        // The crash cut the last line short.
        let log = left[0].dir.join("midi-recording-1.jsonl");
        let whole = std::fs::read(&log).unwrap();
        let cut = whole.iter().take(whole.len() - 3).copied().collect::<Vec<_>>();
        std::fs::write(&log, cut).unwrap();
        assert_eq!(notes(&recovered(&root).0)[0].2, [60, 64], "a cut line loses only itself");
        discard(&left[0]);

        // A punch that didn't reach its end leaves what comes after alone.
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(plan));
        w.begin_midi(pass(Some(soundcraft_time::Range::new(4_000, 90_000))));
        w.midi_played(vec![key(5_000, 0x90, 60)], 20_000);
        w.flush().unwrap();
        // Stop: the clips are in the session, and recovery must not add the notes again.
        let (stopped, _) = {
            let left = Leftover { dir: std::fs::read_dir(&root).unwrap().flatten().next().unwrap().path(), ..left[0].clone() };
            let mut r = Engine::default();
            restore(&mut r, &left).unwrap();
            (r, left)
        };
        assert_eq!(notes(&stopped), [(4_000, 16_000, vec![60])]);
        w.midi_placed();
        w.write(e.session_arc(), None, None);
        drop(w);
        assert!(notes(&recovered(&root).0).is_empty(), "the notes of a pass that stopped are the session's");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The notes of a crashed take go to the grid Input Quantize had when it started, as Stop would have
    /// moved them, and Restore Performance knows them as played.
    #[test]
    fn midi_recovered_after_a_crash_is_input_quantized_as_stop_does() {
        let dir = folder("autosave-midi-quantized");
        let root = dir.join("Autosave");
        let mut e = Engine::default();
        let track = e.execute("track.new", &json!({"name": "Keys", "kind": "instrument", "format": "stereo"})).unwrap()["tracks"][0].clone();
        e.execute("mix.record_arm", &json!({"tracks": [track], "value": true})).unwrap();
        e.execute("event.input_quantize", &json!({"enabled": true, "grid": "1/4"})).unwrap();
        let inputs = crate::io::midi_record_inputs(&e);
        // Off since: the take goes by what was on when it started.
        e.execute("event.input_quantize", &json!({"enabled": false})).unwrap();
        let key = |at, status| MidiTakeEvent { at, device: 0, status, data1: 60, data2: 100 };
        let events = [key(25_000, 0x90), key(30_000, 0x80), key(47_000, 0x90), key(60_000, 0x80)];
        let devices = vec!["Keys".to_string()];

        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(Recording { start: 0, pass: None, punch: None, rate: 0, takes: Vec::new(), placed: Vec::new() }));
        w.begin_midi(MidiRecording { start: 0, punch: None, looped: None, devices: devices.clone(), inputs: inputs.clone() });
        w.midi_played(events.to_vec(), 96_000);
        drop(w);
        let mut recovered = Engine::default();
        recover(&mut recovered, &leftovers(&root)[0]).unwrap();

        crate::io::add_midi_recording_from(
            &mut e,
            soundcraft_time::Range::new(0, 96_000),
            crate::io::MidiPass::Linear,
            &events,
            &devices,
            &inputs,
            false,
        );
        let take = |e: &Engine| {
            let notes = e.session().all_clips().find_map(|c| match &c.content {
                soundcraft_model::ClipContent::Midi { sequence, .. } => Some(sequence.notes.clone()),
                _ => None,
            });
            (notes.unwrap(), e.session().midi_originals.values().map(|s| s.notes.clone()).collect::<Vec<_>>())
        };
        assert!(!take(&e).1.is_empty(), "the notes were off the grid");
        assert_eq!(take(&recovered), take(&e));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Notes already in the file survive a write that fails, and so does the file of the pass before.
    #[test]
    fn a_failed_write_keeps_the_midi_already_saved() {
        let dir = folder("autosave-midi-failed");
        std::fs::create_dir_all(&dir).unwrap();
        let plan = |start| MidiRecording { start, punch: None, looped: None, devices: Vec::new(), inputs: Vec::new() };
        let note = |at| MidiTakeEvent { at, device: 0, status: 0x90, data1: 60, data2: 100 };
        let saved = || -> Vec<_> {
            midi_log::read(&dir, 0).iter().map(|(plan, events, _)| (plan.start, events.iter().map(|e| e.at).collect::<Vec<_>>())).collect()
        };
        let mut first = MidiLog::new(1, plan(1));
        first.add(&[note(10)], 20);
        first.write(&dir).unwrap();
        // The disk filled up in the middle of a line.
        let log = dir.join("midi-recording-1.jsonl");
        std::fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(b"[30,0,14").unwrap();
        first.add(&[note(30)], 40);
        first.write(&dir).unwrap();
        assert_eq!(saved(), [(1, vec![10, 30])]);

        // The next pass can't write its file: a folder is where it is made.
        let blocked = dir.join("midi-recording-2.tmp");
        std::fs::create_dir(&blocked).unwrap();
        let mut second = MidiLog::new(2, plan(2));
        second.add(&[note(50)], 60);
        assert!(second.write(&dir).is_err());
        assert_eq!(saved(), [(1, vec![10, 30])], "the pass before is still there");
        assert!(second.write(&dir).is_ok(), "not tried again at once");
        std::fs::remove_dir(&blocked).unwrap();
        std::thread::sleep(Duration::from_millis(1_100));
        second.write(&dir).unwrap();
        assert_eq!(saved(), [(1, vec![10, 30]), (2, vec![50])]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The MIDI of stopped passes comes back once, whatever becomes of its files: the pass before is
    /// kept when a new one starts while its clips can't be saved, and a file that can't be removed
    /// doesn't bring back a take the user has since deleted.
    #[test]
    fn stopped_midi_passes_are_recovered_only_while_their_clips_are_unsaved() {
        let dir = Gone(folder("autosave-midi-passes"));
        let root = dir.0.join("Autosave");
        let mut e = Engine::default();
        let track = e.execute("track.new", &json!({"name": "Keys", "kind": "instrument", "format": "stereo"})).unwrap()["tracks"][0].clone();
        e.execute("mix.record_arm", &json!({"tracks": [track], "value": true})).unwrap();
        let inputs = crate::io::midi_record_inputs(&e);
        let pass = |start| MidiRecording { start, punch: None, looped: None, devices: vec!["Keys".into()], inputs: inputs.clone() };
        let note = |at| vec![MidiTakeEvent { at, device: 0, status: 0x90, data1: 60, data2: 100 }];
        let plan = Recording { start: 0, pass: None, punch: None, rate: 0, takes: Vec::new(), placed: Vec::new() };
        let folder = || std::fs::read_dir(&root).unwrap().flatten().next().unwrap().path();
        let starts = || -> Vec<Samples> {
            let left = Leftover { dir: folder(), name: "Song".into(), origin: None, saved: SystemTime::now(), recording: true };
            let mut r = Engine::default();
            restore(&mut r, &left).unwrap();
            r.session().all_clips().map(|c| c.start).collect()
        };
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(plan.clone()));
        w.begin_midi(pass(1_000));
        w.midi_played(note(2_000), 3_000);
        w.flush().unwrap();

        // Stop, but the session with the clips can't be saved: a folder is where it is made.
        let session = folder().join(SESSION).with_extension("tmp");
        std::fs::create_dir(&session).unwrap();
        w.midi_placed();
        e.session_mut().name = "With the clips".into();
        w.write(e.session_arc(), None, Some(plan.clone()));
        w.begin_midi(pass(50_000));
        w.midi_played(note(51_000), 52_000);
        assert!(w.flush().is_err());
        assert_eq!(starts(), [1_000, 50_000], "the pass before is still there");

        // It can be again, but the files of the passes can't be removed. (The session has no clips:
        // the user deleted the takes.)
        std::fs::remove_dir(&session).unwrap();
        let first = folder().join("midi-recording-1.jsonl");
        let text = std::fs::read(&first).unwrap();
        std::fs::remove_file(&first).unwrap();
        std::fs::create_dir_all(first.join("in the way")).unwrap();
        w.midi_placed();
        w.write(e.session_arc(), None, None);
        w.flush().unwrap();
        assert!(first.exists(), "it could not be removed");
        std::fs::remove_dir_all(&first).unwrap();
        std::fs::write(&first, text).unwrap();
        assert!(starts().is_empty(), "the session has those passes");
        e.session_mut().name = "Changed".into();
        w.write(e.session_arc(), None, None);
        w.flush().unwrap();
        assert!(!first.exists(), "removed with the next write");
        drop(w);
    }

    /// No autosave folder could be made when Record was pressed (the drive was away). Nothing changes in
    /// the session until Stop, and still the notes are kept as soon as it can be made.
    #[test]
    fn midi_is_kept_once_a_folder_can_be_made() {
        let dir = Gone(folder("autosave-midi-late-folder"));
        let root = dir.0.join("Autosave");
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::write(&root, "in the way").unwrap();
        let e = Engine::default();
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(Recording { start: 0, pass: None, punch: None, rate: 0, takes: Vec::new(), placed: Vec::new() }));
        w.begin_midi(MidiRecording { start: 0, punch: None, looped: None, devices: Vec::new(), inputs: Vec::new() });
        w.midi_played(vec![MidiTakeEvent { at: 10, device: 0, status: 0x90, data1: 60, data2: 100 }], 20);
        assert!(w.flush().is_err());
        std::thread::sleep(INTERVAL + Duration::from_millis(300));
        assert_eq!(w.failure(), None, "said once, not with every try");
        std::fs::remove_file(&root).unwrap();
        let kept = || {
            let folder = std::fs::read_dir(&root).ok()?.flatten().next()?.path();
            Some(midi_log::read(&folder, 0).first()?.1.len())
        };
        let started = Instant::now();
        while kept() != Some(1) {
            assert!(started.elapsed() < Duration::from_secs(20), "the notes were never written");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The session holds the clips of the take that stopped, and the file with its notes couldn't be removed. Recover
    /// places only the take after it, also when automation roots hide the session file, and also when what was
    /// recovered is recovered once more.
    #[test]
    fn a_take_the_session_has_is_recovered_once_behind_automation_roots() {
        let dir = Gone(folder("autosave-midi-roots"));
        let (work, outside) = (dir.0.join("work"), dir.0.join("outside"));
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let root = work.join(AGENT_FOLDER);
        let mut e = Engine::default();
        // (audio saved with the song: the autosave names the session file its path is from)
        record(&mut e, 0.5);
        let track = e.execute("track.new", &json!({"name": "Keys", "kind": "instrument", "format": "stereo"})).unwrap()["tracks"][0].clone();
        e.execute("mix.record_arm", &json!({"tracks": [track], "value": true})).unwrap();
        let song = outside.join("Song.scraft");
        e.execute("session.save", &json!({"path": song})).unwrap();
        let origin = Some(song.to_string_lossy().into_owned());
        let inputs = crate::io::midi_record_inputs(&e);
        let pass = |start| MidiRecording { start, punch: None, looped: None, devices: vec!["Keys".into()], inputs: inputs.clone() };
        let note = |at| vec![MidiTakeEvent { at, device: 0, status: 0x90, data1: 60, data2: 100 }];
        let plan = Recording { start: 0, pass: None, punch: None, rate: 0, takes: Vec::new(), placed: Vec::new() };

        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), origin.clone(), Some(plan.clone()));
        w.begin_midi(pass(1_000));
        w.midi_played(note(2_000), 3_000);
        w.flush().unwrap();
        let open = std::fs::read_dir(&root).unwrap().flatten().next().unwrap().path();
        let first = open.join("midi-recording-1.jsonl");
        let kept = std::fs::read(&first).unwrap();
        crate::io::place_midi_recording(&mut e, &pass(1_000), &note(2_000), 3_000, false, false);
        // Moved, so that the take placed again doesn't just land on itself.
        let moved = e.session().all_clips().find(|c| matches!(c.content, soundcraft_model::ClipContent::Midi { .. })).unwrap().id;
        e.session_mut().find_clip_mut(moved).unwrap().start = 20_000;
        w.midi_placed();
        w.write(e.session_arc(), origin, Some(plan));
        w.begin_midi(pass(50_000));
        w.midi_played(note(51_000), 52_000);
        drop(w);
        std::fs::write(&first, kept).unwrap();

        let takes = |e: &Engine| -> Vec<Samples> {
            let midi = |c: &&soundcraft_model::Clip| matches!(c.content, soundcraft_model::ClipContent::Midi { .. });
            e.session().all_clips().filter(midi).map(|c| c.start).collect()
        };
        let roots = crate::file_access::AutomationRoots::new(&[&work], &[&work]).unwrap();
        crate::file_access::confine(roots.as_ref(), || {
            for round in 1..=2 {
                let found = Engine::default().execute("session.recovery.list", &json!({})).unwrap()["found"].as_array().unwrap().clone();
                assert_eq!(found.len(), round, "the song's audio is outside the roots, so its autosave stays");
                for left in found {
                    let mut e = Engine::default();
                    e.recovery.keeper = crate::recovery::Keeper::Commands;
                    e.execute("session.recovery.open", &json!({"dir": left["dir"]})).unwrap();
                    assert_eq!(takes(&e), [20_000, 50_000], "round {round}");
                }
            }
        });
    }

    /// Someone may put a link where the notes of a take go: nothing is read through it.
    #[cfg(unix)]
    #[test]
    fn a_folder_with_a_link_for_a_midi_take_is_not_offered() {
        let dir = Gone(folder("autosave-midi-link"));
        let root = dir.0.join("Autosave");
        let mut e = Engine::default();
        record(&mut e, 0.5);
        let mut a = Autosave::create(&root, "Song").unwrap();
        a.write(e.session(), None, None).unwrap();
        let link = a.dir.join("midi-recording-7.jsonl");
        drop(a);
        assert_eq!(find(&root).unwrap().len(), 1);
        std::fs::write(dir.0.join("other"), "").unwrap();
        std::os::unix::fs::symlink(dir.0.join("other"), link).unwrap();
        assert!(find(&root).unwrap().is_empty());
    }

    /// The autosave folder is deleted while MIDI is recorded: the next one gets all of the take.
    #[cfg(unix)]
    #[test]
    fn midi_goes_on_in_a_new_folder_when_the_old_one_was_deleted() {
        let dir = Gone(folder("autosave-midi-deleted"));
        let root = dir.0.join("Autosave");
        let mut e = Engine::default();
        let track = e.execute("track.new", &json!({"name": "Keys", "kind": "instrument", "format": "stereo"})).unwrap()["tracks"][0].clone();
        e.execute("mix.record_arm", &json!({"tracks": [track], "value": true})).unwrap();
        let note = |at| vec![MidiTakeEvent { at, device: 0, status: 0x90, data1: 60, data2: 100 }];
        let plan = Recording { start: 0, pass: None, punch: None, rate: 0, takes: Vec::new(), placed: Vec::new() };
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(plan.clone()));
        let inputs = crate::io::midi_record_inputs(&e);
        w.begin_midi(MidiRecording { start: 0, punch: None, looped: None, devices: vec!["Keys".into()], inputs });
        w.midi_played(note(1_000), 2_000);
        w.flush().unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        w.write(e.session_arc(), None, Some(plan.clone()));
        assert!(w.flush().is_err());
        w.write(e.session_arc(), None, Some(plan));
        w.midi_played(note(3_000), 4_000);
        w.flush().unwrap();
        drop(w);
        let mut r = Engine::default();
        recover(&mut r, &leftovers(&root)[0]).unwrap();
        let notes = |c: &soundcraft_model::Clip| match &c.content {
            soundcraft_model::ClipContent::Midi { sequence, .. } => sequence.notes.len(),
            _ => 0,
        };
        assert_eq!(r.session().all_clips().map(notes).collect::<Vec<_>>(), [2]);
    }

    /// Where a pass stopped is written down however soon that is after the last write, so that a key held
    /// to Stop comes back whole while the clips can't be saved. When that write fails it is tried again
    /// though nothing else happens in the session, and after it worked the file is left alone.
    #[test]
    fn the_stop_of_a_midi_pass_is_in_its_file() {
        let dir = Gone(folder("autosave-midi-stop"));
        let root = dir.0.join("Autosave");
        let e = Engine::default();
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(Recording { start: 0, pass: None, punch: None, rate: 0, takes: Vec::new(), placed: Vec::new() }));
        w.begin_midi(MidiRecording { start: 0, punch: None, looped: None, devices: Vec::new(), inputs: Vec::new() });
        w.flush().unwrap();
        let folder = std::fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
        let (file, away) = (folder.join("midi-recording-1.jsonl"), dir.0.join("away"));
        w.midi_played(vec![MidiTakeEvent { at: 10, device: 0, status: 0x90, data1: 60, data2: 100 }], 20);
        w.flush().unwrap();
        // The file can't be written at that moment.
        std::fs::rename(&file, &away).unwrap();
        std::fs::create_dir(&file).unwrap();
        w.midi_played(Vec::new(), 4_000);
        w.midi_placed();
        assert!(w.flush().is_err());
        std::fs::remove_dir(&file).unwrap();
        std::fs::rename(&away, &file).unwrap();
        let started = Instant::now();
        while midi_log::read(&folder, 0)[0].2 != 4_000 {
            assert!(started.elapsed() < Duration::from_secs(20), "where the pass stopped was never written");
            std::thread::sleep(Duration::from_millis(20));
        }
        w.flush().unwrap();
        let written = std::fs::read(&file).unwrap();
        w.midi_placed();
        std::thread::sleep(Duration::from_millis(200));
        w.midi_placed();
        w.flush().unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), written, "a stopped pass is written once");
    }

    /// The loop went round and the crash cut off the playhead after it: the key still down ends with
    /// the round it was heard in, not where the playhead was a round ago.
    #[test]
    fn a_playhead_of_the_round_before_does_not_end_a_held_key() {
        let dir = Gone(folder("autosave-midi-round"));
        std::fs::create_dir_all(&dir.0).unwrap();
        let looped = Some(soundcraft_time::Range::new(48_000, 96_000));
        let mut log = MidiLog::new(1, MidiRecording { start: 48_000, punch: None, looped, devices: Vec::new(), inputs: Vec::new() });
        log.add(&[MidiTakeEvent { at: 90_000, device: 0, status: 0x90, data1: 60, data2: 100 }], 94_000);
        log.write(&dir.0).unwrap();
        log.add(&[MidiTakeEvent { at: 96_000, device: 255, status: MidiTakeEvent::WRAP, data1: 0, data2: 0 }], 54_000);
        log.write(&dir.0).unwrap();
        let playhead = || midi_log::read(&dir.0, 0)[0].2;
        assert_eq!(playhead(), 54_000);
        let file = dir.0.join("midi-recording-1.jsonl");
        let text = std::fs::read(&file).unwrap();
        std::fs::write(&file, &text[..text.len() - 2]).unwrap();
        assert_eq!(playhead(), 48_000, "no further than the start of the round");
    }

    /// A pass whose file can't be read now is not passed over in silence: the others are placed,
    /// the autosave is kept, and recovering again brings it back.
    #[test]
    fn a_midi_pass_that_cant_be_read_is_reported_and_can_be_recovered_later() {
        let dir = Gone(folder("autosave-midi-unread"));
        let (root, left) = midi_passes(&dir.0, &[&[key(1_000, 0x90), key(2_000, 0x80)], &[key(1_000, 0x90), key(2_000, 0x80)]]);
        let (log, aside) = (left.dir.join("midi-recording-1.jsonl"), dir.0.join("aside"));
        std::fs::rename(&log, &aside).unwrap();
        // (no file can be read here, whoever runs the test)
        std::fs::create_dir(&log).unwrap();
        let mut e = Engine::default();
        let got = recover_reporting(&mut e, &left, &claim(&left).unwrap()).unwrap();
        assert_eq!(e.session().all_clips().count(), 1, "the other pass is placed");
        assert_eq!((got.keep_plan, got.midi_unread.len(), got.missing.len()), (Some(PlanKept::MidiUnread), 1, 0));

        std::fs::remove_dir(&log).unwrap();
        std::fs::rename(&aside, &log).unwrap();
        let mut e = Engine::default();
        let got = recover_reporting(&mut e, &leftovers(&root)[0], &claim(&leftovers(&root)[0]).unwrap()).unwrap();
        assert_eq!(e.session().all_clips().count(), 2);
        assert!(got.keep_plan.is_none() && got.midi_unread.is_empty(), "{got:?}");
    }

    /// A line cut short by the crash is no loss, a damaged one before the end is: what comes
    /// before it is placed and the rest is reported, but trying again wouldn't help.
    #[test]
    fn recovery_tells_a_damaged_midi_file_from_one_cut_short() {
        let dir = Gone(folder("autosave-midi-damaged"));
        let (_, left) = midi_passes(&dir.0, &[&[key(1_000, 0x90), key(2_000, 0x80)]]);
        let log = left.dir.join("midi-recording-1.jsonl");
        let whole = std::fs::read_to_string(&log).unwrap();
        let later = "[52000,0,144,62,100]\n[53000,0,128,62,0]\n";
        for (tail, unread, notes) in [("[3000,0,14", 0, 1), ("\0\0\0\0", 1, 1), (&format!("[3000,0,14\n{later}"), 1, 2)] {
            std::fs::write(&log, format!("{whole}{tail}")).unwrap();
            let mut e = Engine::default();
            let got = recover_reporting(&mut e, &left, &claim(&left).unwrap()).unwrap();
            let clips: Vec<_> = e.session().all_clips().collect();
            let soundcraft_model::ClipContent::Midi { sequence } = &clips[0].content else { panic!("a MIDI clip") };
            assert_eq!((clips.len(), sequence.notes.len()), (1, notes), "{tail:?}");
            assert_eq!((got.midi_unread.len(), got.keep_plan), (unread, None), "{tail:?}");
        }
    }

    /// Damage that isn't even text costs its own line only. With the first line gone nothing says which tracks the
    /// notes are for, so the file stays, unless there is nothing after it.
    #[test]
    fn recovery_keeps_the_midi_around_damaged_bytes() {
        let dir = Gone(folder("autosave-midi-bytes"));
        let (_, left) = midi_passes(&dir.0, &[&[key(1_000, 0x90), key(2_000, 0x80)]]);
        let log = left.dir.join("midi-recording-1.jsonl");
        let whole = std::fs::read(&log).unwrap();
        let first = whole.iter().position(|&b| b == b'\n').unwrap() + 1;
        let bad = b"[3000,\xff\xfe\n";
        let later = b"[52000,0,144,62,100]\n[53000,0,128,62,0]\n";
        let unread = Some(PlanKept::MidiUnread);
        for (bytes, notes, kept) in
            [([&whole[..], bad, later].concat(), 2, None), ([&bad[..], &whole[first..]].concat(), 0, unread), (whole[..first / 2].to_vec(), 0, None)]
        {
            std::fs::write(&log, bytes).unwrap();
            let mut e = Engine::default();
            let got = recover_reporting(&mut e, &left, &claim(&left).unwrap()).unwrap();
            assert_eq!((played(&e).len(), got.midi_unread.len(), got.keep_plan), (notes, 1, kept));
        }
    }

    /// The folder can be made as Record is pressed, but the session in it can't be written yet (a full disk).
    /// The MIDI beside it is of no use without the session, or with an older one that hasn't got its track, so that
    /// one is tried again.
    #[test]
    fn a_session_that_could_not_be_written_is_tried_again_while_midi_is_recorded() {
        for older in [false, true] {
            midi_beside_an_unwritten_session(older);
        }
    }

    fn midi_beside_an_unwritten_session(older: bool) {
        let dir = Gone(folder("autosave-midi-no-session"));
        let root = dir.0.join("Autosave");
        let mut e = Engine::default();
        let id = e.execute("track.new", &json!({"name": "Keys", "kind": "instrument"})).unwrap()["tracks"][0].as_u64().unwrap();
        e.execute("mix.record_arm", &json!({"tracks": [id], "value": true})).unwrap();
        let plan = Recording { start: 0, pass: None, punch: None, rate: 0, takes: Vec::new(), placed: Vec::new() };
        let mut w = Writer {
            root: root.clone(),
            failure: Arc::default(),
            folder: None,
            kept: Arc::default(),
            pending: Some((e.session_arc(), None, Some((plan, false)))),
            again: false,
            take_folders: Vec::new(),
            midi: Vec::new(),
            midi_passes: 1,
            midi_held: 0,
            midi_stale: Vec::new(),
            last: None,
            written: Ok(()),
        };
        if older {
            let newer = w.pending.replace((Engine::default().session_arc(), None, None));
            w.write_pending();
            assert!(w.written.is_ok());
            w.pending = newer;
        }
        {
            let _full = crate::io::SessionLimit::set(1);
            w.write_pending();
        }
        assert!(w.folder.is_some() && w.written.is_err());
        let inputs = crate::io::midi_record_inputs(&e);
        let mut log = MidiLog::new(1, MidiRecording { start: 0, punch: None, looped: None, devices: Vec::new(), inputs });
        log.add(&[key(1_000, 0x90)], 2_000);
        w.midi.push(log);
        // (what the writer does a second later)
        w.write_pending();
        w.write_midi();
        drop(w);
        let mut back = Engine::default();
        recover(&mut back, leftovers(&root).first().expect("nothing to recover")).unwrap();
        assert_eq!(back.session().all_clips().count(), 1, "an older session in the folder: {older}");
    }

    /// Input that was dropped while recording is told after a recovery too, as Stop tells it.
    #[test]
    fn recovery_reports_a_gap_in_the_recorded_midi() {
        for lost in [false, true] {
            let dir = Gone(folder("autosave-midi-gap"));
            let mut events = vec![key(1_000, 0x90), key(2_000, 0x80)];
            if lost {
                events.insert(1, key(1_500, MidiTakeEvent::LOST));
            }
            let (_, left) = midi_passes(&dir.0, &[&events]);
            let got = recover_reporting(&mut Engine::default(), &left, &claim(&left).unwrap()).unwrap();
            assert_eq!(got.midi_gaps > 0, lost);
            assert!(got.keep_plan.is_none() && got.midi_unread.is_empty(), "{got:?}");
        }
    }

    /// The newest events were dropped and nothing came after them, so there is no mark of it in the take: only
    /// the count tells. What was dropped may be the loop going round, so the key still down is held to its end.
    #[test]
    fn recovery_reports_events_lost_at_the_end_of_the_recorded_midi() {
        let on_loop = soundcraft_time::Range::new(0, 96_000);
        for (lost, end) in [(0, 50_000), (3, 96_000)] {
            let dir = Gone(folder("autosave-midi-lost-tail"));
            let (w, left, plan) = midi_autosave(&dir.0);
            w.begin_midi(MidiRecording { looped: Some(on_loop), ..plan });
            w.midi_played(vec![key(1_000, 0x90)], 50_000);
            w.midi_state(lost, Some(on_loop));
            w.midi_played(Vec::new(), 50_000);
            w.flush().unwrap();
            let mut e = Engine::default();
            drop(w);
            let left = left();
            let got = recover_reporting(&mut e, &left, &claim(&left).unwrap()).unwrap();
            assert_eq!((got.midi_gaps > 0, played(&e)), (lost > 0, vec![(0, 96_000, 1_000, end)]));
        }
    }

    /// Playing on from somewhere else ends the loop the pass went round. What was played there is past the
    /// loop, and comes back where it was played, as Stop places it.
    #[test]
    fn recovery_goes_by_the_loop_the_pass_went_round_last() {
        let dir = Gone(folder("autosave-midi-loop-left"));
        let (w, left, plan) = midi_autosave(&dir.0);
        w.begin_midi(MidiRecording { looped: Some(soundcraft_time::Range::new(0, 48_000)), ..plan });
        w.midi_played(Vec::new(), 20_000);
        w.midi_state(0, None);
        w.midi_played(vec![key(60_000, 0x90), key(72_000, 0x80)], 96_000);
        w.flush().unwrap();
        drop(w);
        let mut e = Engine::default();
        recover(&mut e, &left()).unwrap();
        assert_eq!(played(&e), [(0, 96_000, 60_000, 72_000)]);
    }

    /// An open autosave in `dir` of a session with an instrument track in record, what a recovery would find
    /// there, and a MIDI pass from the start of the timeline.
    fn midi_autosave(dir: &Path) -> (Autosaver, impl Fn() -> Leftover, MidiRecording) {
        let root = dir.join("Autosave");
        let mut e = Engine::default();
        let id = e.execute("track.new", &json!({"name": "Keys", "kind": "instrument"})).unwrap()["tracks"][0].as_u64().unwrap();
        e.execute("mix.record_arm", &json!({"tracks": [id], "value": true})).unwrap();
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(Recording { start: 0, pass: None, punch: None, rate: 0, takes: Vec::new(), placed: Vec::new() }));
        w.flush().unwrap();
        let inputs = crate::io::midi_record_inputs(&e);
        // (`leftovers` leaves out the folder `w` still holds)
        let left = move || {
            let dir = std::fs::read_dir(&root).unwrap().flatten().map(|d| d.path()).find(|d| d.join("recording.json").is_file()).unwrap();
            Leftover { dir, name: "Untitled".into(), origin: None, saved: SystemTime::now(), recording: true }
        };
        (w, left, MidiRecording { start: 0, punch: None, looped: None, devices: Vec::new(), inputs })
    }

    /// The MIDI clips and notes of `e`: where each clip starts and ends, and each note in it, in samples.
    fn played(e: &Engine) -> Vec<(i64, i64, i64, i64)> {
        let s = e.session();
        let at =
            |clip: &soundcraft_model::Clip, tick| s.tempo.tick_to_samples(s.tempo.samples_to_ticks(clip.start, s.sample_rate) + tick, s.sample_rate);
        let notes = s.all_clips().flat_map(|c| match &c.content {
            soundcraft_model::ClipContent::Midi { sequence } => {
                sequence.notes.iter().map(|n| (c.start, c.end(), at(c, n.start), at(c, n.end()))).collect::<Vec<_>>()
            }
            _ => Vec::new(),
        });
        notes.collect()
    }

    fn key(at: i64, status: u8) -> MidiTakeEvent {
        MidiTakeEvent { at, device: 0, status, data1: 60, data2: 100 }
    }

    /// An autosave in `dir`, left by a crash, with a file for each of `passes`, one after another
    /// on the timeline: its folder and what a recovery finds there.
    fn midi_passes(dir: &Path, passes: &[&[MidiTakeEvent]]) -> (PathBuf, Leftover) {
        let root = dir.join("Autosave");
        let mut e = Engine::default();
        let id = e.execute("track.new", &json!({"name": "Keys", "kind": "instrument"})).unwrap()["tracks"][0].as_u64().unwrap();
        e.execute("mix.record_arm", &json!({"tracks": [id], "value": true})).unwrap();
        let inputs = crate::io::midi_record_inputs(&e);
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(Recording { start: 0, pass: None, punch: None, rate: 0, takes: Vec::new(), placed: Vec::new() }));
        w.flush().unwrap();
        drop(w);
        let left = leftovers(&root).remove(0);
        for (n, events) in (1_u32..).zip(passes) {
            let start = i64::from(n) * 48_000;
            let events: Vec<_> = events.iter().map(|e| MidiTakeEvent { at: start + e.at, ..*e }).collect();
            let plan = MidiRecording { start, punch: None, looped: None, devices: vec!["Keys".into()], inputs: inputs.clone() };
            let mut log = MidiLog::new(u64::from(n), plan);
            log.add(&events, start + 10_000);
            log.write(&left.dir).unwrap();
        }
        (root, left)
    }

    /// Recording again right after Stop, before the autosave has the clips of the pass before.
    #[test]
    fn a_new_midi_pass_waits_for_the_clips_of_the_one_before() {
        let dir = folder("autosave-midi-again");
        let root = dir.join("Autosave");
        let mut e = Engine::default();
        e.execute("track.new", &json!({"name": "Keys", "kind": "instrument", "format": "stereo"})).unwrap();
        let pass = |start| MidiRecording { start, punch: None, looped: None, devices: Vec::new(), inputs: Vec::new() };
        let plan = Recording { start: 0, pass: None, punch: None, rate: 0, takes: Vec::new(), placed: Vec::new() };
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(plan.clone()));
        w.begin_midi(pass(1));
        w.flush().unwrap();
        w.midi_placed();
        e.session_mut().name = "With the clips".into();
        w.write(e.session_arc(), None, Some(plan));
        w.begin_midi(pass(2));
        w.midi_played(Vec::new(), 10);
        let file = || std::fs::read_dir(&root).unwrap().flatten().next().unwrap().path();
        let started = Instant::now();
        while !midi_log::read(&file(), 0).iter().any(|(plan, ..)| plan.start == 2) {
            assert!(started.elapsed() < Duration::from_secs(20), "the second pass was never written");
            std::thread::yield_now();
        }
        let session = std::fs::read_to_string(file().join(SESSION)).unwrap();
        assert!(session.contains("With the clips"), "the second pass replaced the first before its clips were saved");
        drop(w);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A change that couldn't be written leaves the last autosave whole: its plan still finds its
    /// take, though that recording has stopped and another one started somewhere else since.
    #[test]
    fn a_failed_write_after_stop_keeps_the_folders_of_the_plan_before_it() {
        use crate::io::Take;
        let dir = Gone(folder("autosave-take-failed-write"));
        let root = dir.0.join("Autosave");
        let file = |folder: &str| dir.0.join(folder).join("Song.scraft").to_string_lossy().into_owned();
        let mut e = Engine::default();
        let track =
            soundcraft_model::TrackId(e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap());
        let plan = |folder: &str| {
            let path = dir.0.join(folder).join("Audio Files/Vox_01.wav");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, [take_header(1, 48_000, 100).unwrap(), vec![0; 480 * 4]].concat()).unwrap();
            Recording { start: 48_000, pass: None, punch: None, rate: 48_000, takes: vec![Take { track, path, channels: 1 }], placed: Vec::new() }
        };
        let first = plan("First");
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), Some(file("First")), Some(first.clone()));
        w.write(e.session_arc(), Some(file("Second")), Some(first));
        w.flush().unwrap();
        let folder = std::fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
        std::fs::create_dir(folder.join(SESSION).with_extension("tmp")).unwrap();
        w.write(e.session_arc(), Some(file("Second")), None);
        w.write(e.session_arc(), Some(file("Second")), Some(plan("Second")));
        assert!(w.flush().is_err());
        drop(w);
        let mut r = Engine::default();
        let skipped = recover(&mut r, &leftovers(&root)[0]).unwrap();
        assert_eq!(r.session().track(track).unwrap().clips().len(), 1, "{skipped:?}");
    }

    /// A plan that Stop couldn't remove is still on disk, so the folders it needs stay listed when
    /// the next recording starts elsewhere.
    #[test]
    fn a_plan_that_stop_couldnt_remove_keeps_its_folders() {
        use crate::io::Take;
        let dir = Gone(folder("autosave-take-plan-stays"));
        let root = dir.0.join("Autosave");
        let file = |folder: &str| dir.0.join(folder).join("Song.scraft").to_string_lossy().into_owned();
        let mut e = Engine::default();
        let track =
            soundcraft_model::TrackId(e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap());
        let plan = |folder: &str| Recording {
            start: 0,
            pass: None,
            punch: None,
            rate: 48_000,
            takes: vec![Take { track, path: dir.0.join(folder).join("Audio Files/Vox_01.wav"), channels: 1 }],
            placed: Vec::new(),
        };
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), Some(file("First")), Some(plan("First")));
        w.flush().unwrap();
        // The plan can't be removed: a folder stands where the file was.
        let folder = std::fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
        std::fs::remove_file(folder.join(RECORDING)).unwrap();
        std::fs::create_dir_all(folder.join(RECORDING).join("held")).unwrap();
        w.write(e.session_arc(), Some(file("First")), None);
        w.flush().unwrap();
        w.write(e.session_arc(), Some(file("Second")), Some(plan("Second")));
        let _ = w.flush();
        drop(w);
        let listed: Vec<PathBuf> = serde_json::from_str(&std::fs::read_to_string(folder.join(TAKE_FOLDERS)).unwrap()).unwrap();
        assert!(listed.contains(&dir.0.join("First").join("Audio Files")), "{listed:?}");
    }

    /// With a list that can't be written, the plan goes on to disk only while recovery finds its
    /// take without it: saved somewhere else, the autosave stays as it was.
    #[test]
    fn a_folder_list_that_cant_be_written_keeps_the_autosave_that_finds_the_take() {
        use crate::io::Take;
        let dir = Gone(folder("autosave-take-list-stale"));
        let root = dir.0.join("Autosave");
        let file = |folder: &str| dir.0.join(folder).join("Song.scraft").to_string_lossy().into_owned();
        let mut e = Engine::default();
        let track =
            soundcraft_model::TrackId(e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap());
        let plan = |folder: &str| {
            let path = dir.0.join(folder).join("Audio Files/Vox_01.wav");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, [take_header(1, 48_000, 100).unwrap(), vec![0; 480 * 4]].concat()).unwrap();
            Recording { start: 48_000, pass: None, punch: None, rate: 48_000, takes: vec![Take { track, path, channels: 1 }], placed: Vec::new() }
        };
        let w = Autosaver::new(root.clone());
        // An earlier recording leaves its list behind.
        w.write(e.session_arc(), Some(file("First")), Some(plan("First")));
        w.write(e.session_arc(), Some(file("First")), None);
        w.flush().unwrap();
        let folder = std::fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
        std::fs::create_dir(folder.join(TAKE_FOLDERS).with_extension("tmp")).unwrap();
        let second = plan("Second");
        w.write(e.session_arc(), Some(file("Second")), Some(second.clone()));
        w.flush().unwrap();
        w.write(e.session_arc(), Some(file("Third")), Some(second));
        assert!(w.flush().is_err());
        drop(w);
        let mut r = Engine::default();
        let skipped = recover(&mut r, &leftovers(&root)[0]).unwrap();
        assert_eq!(r.session().track(track).unwrap().clips().len(), 1, "{skipped:?}");
    }

    /// The folder list is no use to a take in a Media Folder, so a list that can't be written
    /// doesn't keep its plan from the disk (it is reported).
    #[test]
    fn a_folder_list_that_cant_be_written_doesnt_stop_the_plan() {
        let dir = Gone(folder("autosave-take-list-fails"));
        let root = dir.0.join("Autosave");
        let mut e = Engine::default();
        e.execute("track.new", &json!({"name": "Vox"})).unwrap();
        let plan = Recording { start: 0, pass: None, punch: None, rate: 48_000, takes: Vec::new(), placed: Vec::new() };
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(plan.clone()));
        w.flush().unwrap();
        let folder = std::fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
        std::fs::remove_file(folder.join(RECORDING)).unwrap();
        std::fs::create_dir(folder.join(TAKE_FOLDERS).with_extension("tmp")).unwrap();
        w.write(e.session_arc(), None, Some(plan));
        w.flush().unwrap();
        assert!(folder.join(RECORDING).is_file(), "the plan is written");
        assert!(w.failure().is_some(), "the list's failure is reported");
    }

    /// A folder whose name isn't UTF-8 can't be listed, but the work itself is still autosaved.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_that_isnt_utf8_doesnt_stop_the_autosave_of_a_recording() {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = Gone(folder("autosave-not-utf8"));
        let root = dir.0.join(std::ffi::OsStr::from_bytes(b"Auto\xffsave"));
        let mut e = Engine::default();
        e.execute("track.new", &json!({"name": "Vox"})).unwrap();
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(Recording { start: 0, pass: None, punch: None, rate: 48_000, takes: Vec::new(), placed: Vec::new() }));
        w.flush().unwrap();
        drop(w);
        let mut r = Engine::default();
        recover(&mut r, &leftovers(&root)[0]).unwrap();
        assert!(r.session().track_by_name("Vox").is_some());
    }

    /// A take that went on in more files before the crash is placed whole: the full files as they
    /// are, the last one repaired, end to end.
    #[test]
    fn a_take_in_several_files_at_a_crash_is_placed_whole_on_recovery() {
        use crate::io::Take;
        let dir = folder("autosave-take-files");
        let root = dir.join("Autosave");
        let mut e = Engine::default();
        let track =
            soundcraft_model::TrackId(e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap());
        e.session_mut().timecode_start = 100_000;
        let take = root.join(sanitize_name(&e.session().name)).join("Audio Files/Vox_01.wav");
        std::fs::create_dir_all(take.parent().unwrap()).unwrap();
        let audio = |n: usize| (0..n).flat_map(|i| (i as f32 / 1000.0).to_le_bytes()).collect::<Vec<u8>>();
        std::fs::write(&take, [take_header(1, 48_000, 300).unwrap(), audio(300)].concat()).unwrap();
        std::fs::write(take_part(&take, 2), [take_header(1, 48_000, 300).unwrap(), audio(300)].concat()).unwrap();
        std::fs::write(take_part(&take, 3), [take_header(1, 48_000, 100).unwrap(), audio(250)].concat()).unwrap();
        let plan = Recording {
            start: 48_000,
            pass: None,
            punch: None,
            rate: 48_000,
            takes: vec![Take { track, path: take, channels: 1 }],
            placed: Vec::new(),
        };
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(plan));
        drop(w);
        let mut r = Engine::default();
        recover(&mut r, &leftovers(&root)[0]).unwrap();
        let clips: Vec<_> = r.session().track(track).unwrap().clips().iter().map(|c| (c.name.clone(), c.start, c.length)).collect();
        assert_eq!(clips, [("Vox_01".into(), 48_000, 300), ("Vox_01-2".into(), 48_300, 300), ("Vox_01-3".into(), 48_600, 250)]);
        let stamps: Vec<_> = r.session().sources.iter().map(|src| src.time_reference).collect();
        assert_eq!(stamps, [148_000, 148_300, 148_600], "counted from the start of the recovered session");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Stop on a punch that starts in a take's second file, then an interruption before the
    /// finished session is autosaved: the autosave still holds the pass as unfinished, and
    /// recovering it still places the punch from the second file. Stop must not have removed the
    /// first, pre-roll-only file, where recovery starts the take.
    #[test]
    fn a_punch_in_a_later_file_survives_stop_then_recovery_from_the_unfinished_pass() {
        use crate::io::Take;
        let dir = folder("autosave-punch-part");
        let root = dir.join("Autosave");
        let mut e = Engine::default();
        let track =
            soundcraft_model::TrackId(e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap());
        let take = root.join(sanitize_name(&e.session().name)).join("Audio Files/Vox_01.wav");
        std::fs::create_dir_all(take.parent().unwrap()).unwrap();
        let audio = |n: usize| (0..n).flat_map(|i| (i as f32 / 1000.0).to_le_bytes()).collect::<Vec<u8>>();
        std::fs::write(&take, [take_header(1, 48_000, 300).unwrap(), audio(300)].concat()).unwrap();
        std::fs::write(take_part(&take, 2), [take_header(1, 48_000, 300).unwrap(), audio(300)].concat()).unwrap();
        let plan = Recording {
            start: 48_000,
            pass: None,
            punch: Some(soundcraft_time::Range::new(48_400, 48_550)),
            rate: 48_000,
            takes: vec![Take { track, path: take.clone(), channels: 1 }],
            placed: Vec::new(),
        };
        // The autosave as the pass was under way, with its plan.
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(plan.clone()));
        drop(w);
        // Stop places the punch; the session it gives is never autosaved.
        let placed = crate::io::finish_recording(&mut e, &plan, vec![(track, take.clone()), (track, take_part(&take, 2))]);
        assert_eq!(placed.clips.len(), 1);
        let mut r = Engine::default();
        recover(&mut r, &leftovers(&root)[0]).unwrap();
        let clips: Vec<_> = r.session().track(track).unwrap().clips().iter().map(|c| (c.name.clone(), c.start, c.length)).collect();
        assert_eq!(clips, [("Vox_01-2".into(), 48_400, 150)], "the punch is recovered from the second file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A take recorded into a Media Folder, repaired by recovery, that then can't be read to be
    /// placed keeps the plan and is reported; recovering again once it can be read places it once.
    #[test]
    fn a_media_folder_take_that_cant_be_read_after_repair_keeps_its_plan() {
        use crate::io::{FAIL_TAKE_READS, Take};
        let dir = folder("autosave-managed-unread");
        let _gone = Gone(dir.clone());
        let (media, root) = (dir.join("Stage"), dir.join("Autosave"));
        std::fs::create_dir_all(&media).unwrap();
        let engine = || {
            let mut e = Engine::default();
            e.execute("media.configure", &json!({"enabled": true, "folders": [media], "record_to": media})).unwrap();
            e
        };
        let mut e = engine();
        let track =
            soundcraft_model::TrackId(e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap());
        let take = crate::io::take_into(&media, Path::new("Vox_01.wav"));
        let audio: Vec<f32> = (0..1_000).map(|i| i as f32 / 1_000.0).collect();
        // The last second of the take isn't in its header yet.
        let header = crate::io::take_header(&take, 48_000, 1, 400).unwrap();
        std::fs::write(&take, [header, audio.iter().flat_map(|v| v.to_le_bytes()).collect()].concat()).unwrap();
        let plan =
            Recording { start: 120, pass: None, punch: None, rate: 48_000, takes: vec![Take { track, path: take, channels: 1 }], placed: Vec::new() };
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(plan));
        drop(w);
        let left = leftovers(&root).remove(0);
        let clips = |e: &Engine| e.session().track(track).unwrap().clips().iter().map(|c| (c.start, c.length)).collect::<Vec<_>>();

        let mut failed = engine();
        FAIL_TAKE_READS.set(true);
        let recovered = recover_with_status(&mut failed, &left, &claim(&left).unwrap());
        FAIL_TAKE_READS.set(false);
        let (missing, keep_plan) = recovered.unwrap();
        assert!(keep_plan.is_some(), "the plan is kept to place the take later");
        assert!(missing.len() == 1 && missing[0].contains("injected read failure"), "{missing:?}");
        assert!(failed.session().sources.is_empty() && clips(&failed).is_empty());

        let mut retried = engine();
        assert_eq!(recover_with_status(&mut retried, &left, &claim(&left).unwrap()).unwrap(), (Vec::<String>::new(), None));
        assert_eq!(clips(&retried), [(120, 1_000)], "placed once, where it was recorded");
        let s = retried.session();
        assert_eq!(s.sources.len(), 1);
        assert_eq!(s.pool.get(s.sources[0].id).unwrap().buffer.channels[0], audio);
    }

    /// A Media Folder that is away while recovery looks for a take's second part, and back by
    /// placement, isn't the end of the take: the plan is kept and the part reported. Recovering
    /// again, with the first part already placed in its Media Folder, places each part once, and
    /// that take, which really ends, gives up the plan.
    #[test]
    fn a_media_folder_away_while_looking_for_a_later_part_keeps_the_plan() {
        recover_split_take_across_an_outage(false);
    }

    #[test]
    fn a_media_folder_reconnecting_between_part_checks_recovers_both_parts() {
        recover_split_take_across_an_outage(true);
    }

    fn recover_split_take_across_an_outage(reconnect: bool) {
        use crate::io::Take;
        let dir = folder(if reconnect { "autosave-managed-part-reconnect" } else { "autosave-managed-part-away" });
        let _gone = Gone(dir.clone());
        let (media, away, root) = (dir.join("Stage"), dir.join("Unmounted"), dir.join("Autosave"));
        std::fs::create_dir_all(&media).unwrap();
        let engine = || {
            let mut e = Engine::default();
            e.execute("media.configure", &json!({"enabled": true, "folders": [media], "record_to": media})).unwrap();
            e
        };
        let mut e = engine();
        let track =
            soundcraft_model::TrackId(e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap());
        let take = crate::io::take_into(&media, Path::new("Vox_01.wav"));
        let audio: Vec<f32> = (0..1_600).map(|i| i as f32 / 1_600.0).collect();
        for (path, part) in [(take.clone(), &audio[..1_200]), (take_part(&take, 2), &audio[1_200..])] {
            let header = crate::io::take_header(&path, 48_000, 1, part.len() as u64).unwrap();
            std::fs::write(&path, [header, part.iter().flat_map(|v| v.to_le_bytes()).collect()].concat()).unwrap();
        }
        let plan =
            Recording { start: 120, pass: None, punch: None, rate: 48_000, takes: vec![Take { track, path: take, channels: 1 }], placed: Vec::new() };
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(plan));
        drop(w);
        let left = leftovers(&root).remove(0);
        let clips = |e: &Engine| e.session().track(track).unwrap().clips().iter().map(|c| (c.start, c.length)).collect::<Vec<_>>();

        let mut first = engine();
        AWAY_FOR_NEXT_PART.set(Some((media.clone(), away.clone(), reconnect)));
        let recovered = recover_with_status(&mut first, &left, &claim(&left).unwrap());
        AWAY_FOR_NEXT_PART.set(None);
        let (missing, keep_plan) = recovered.unwrap();
        assert!(media.is_dir() && !away.exists());

        let retried = if reconnect {
            assert!(keep_plan.is_none() && missing.is_empty(), "both parts were available after reconnect: {missing:?}");
            first
        } else {
            assert!(keep_plan.is_some(), "the rest of the take is recovered later");
            assert!(missing.len() == 1 && missing[0].contains("isn't available"), "{missing:?}");
            assert_eq!(clips(&first), [(120, 1_200)]);
            let mut retried = engine();
            assert_eq!(
                recover_with_status(&mut retried, &left, &claim(&left).unwrap()).unwrap(),
                (Vec::<String>::new(), None),
                "the take ends after its second part"
            );
            retried
        };
        assert_eq!(clips(&retried), [(120, 1_200), (1_320, 400)], "each part once, where it was recorded");
        let s = retried.session();
        let heard: Vec<f32> = s.sources.iter().flat_map(|src| s.pool.get(src.id).unwrap().buffer.channels[0].clone()).collect();
        assert_eq!(heard, audio);
        let files: Vec<String> = std::fs::read_dir(&media).unwrap().flatten().map(|f| f.file_name().to_string_lossy().into_owned()).collect();
        let waves: Vec<&String> = files.iter().filter(|f| f.ends_with(".wav")).collect();
        assert!(waves.len() == 2 && waves.iter().all(|f| !f.starts_with('.')), "one published file per part: {files:?}");
    }

    /// The files of a take recorded into a Media Folder, as the recorder closes them: `parts`
    /// frames each, from `audio`, the first named after `name`. Returns the take's first file.
    fn managed_take(media: &Path, name: &str, audio: &[f32], parts: &[usize]) -> PathBuf {
        let take = crate::io::take_into(media, Path::new(name));
        let mut from = 0;
        for (n, len) in parts.iter().enumerate() {
            let path = if n == 0 { take.clone() } else { take_part(&take, n + 1) };
            let header = crate::io::take_header(&path, 48_000, 1, *len as u64).unwrap();
            std::fs::write(&path, [header, audio[from..from + len].iter().flat_map(|v| v.to_le_bytes()).collect()].concat()).unwrap();
            from += len;
        }
        take
    }

    /// Stop that can't read the second part of a take in a Media Folder (its drive went away for
    /// that moment) places what it could and keeps the plan of that take alone; the autosave
    /// after it holds that plan, and recovering it places the rest once, where it was recorded,
    /// without placing again what Stop placed.
    #[test]
    fn a_media_folder_take_stop_cant_read_keeps_its_plan_for_recovery() {
        use crate::io::Take;
        let dir = folder("autosave-managed-stop-unread");
        let _gone = Gone(dir.clone());
        let (media, root) = (dir.join("Stage"), dir.join("Autosave"));
        std::fs::create_dir_all(&media).unwrap();
        let engine = || {
            let mut e = Engine::default();
            e.execute("media.configure", &json!({"enabled": true, "folders": [media], "record_to": media})).unwrap();
            e
        };
        let mut e = engine();
        let mut track = |name: &str| {
            soundcraft_model::TrackId(e.execute("track.new", &json!({"name": name, "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap())
        };
        let (vox, gtr) = (track("Vox"), track("Gtr"));
        let voice: Vec<f32> = (0..1_600).map(|i| i as f32 / 1_600.0).collect();
        let guitar: Vec<f32> = (0..500).map(|i| -(i as f32) / 500.0).collect();
        let (vox_take, gtr_take) = (managed_take(&media, "Vox_01.wav", &voice, &[1_200, 400]), managed_take(&media, "Gtr_01.wav", &guitar, &[500]));
        let plan = Recording {
            start: 120,
            pass: None,
            punch: None,
            rate: 48_000,
            takes: vec![Take { track: vox, path: vox_take.clone(), channels: 1 }, Take { track: gtr, path: gtr_take.clone(), channels: 1 }],
            placed: Vec::new(),
        };
        let clips = |e: &Engine, t| e.session().track(t).unwrap().clips().iter().map(|c| (c.start, c.length)).collect::<Vec<_>>();

        // The second part can't be read at Stop, though it is there: its folder is connected and
        // holds other files, so a missing file would be one deleted, which recovery gives up.
        let part = take_part(&vox_take, 2);
        let takes = vec![(vox, vox_take.clone()), (vox, part.clone()), (gtr, gtr_take.clone())];
        // (with the hyphen: the first part's own name is `Vox_01-`, then an id that can start with a 2)
        crate::io::FAIL_TAKE_READ_OF.set(Some("Vox_01-2-".into()));
        let (placed, kept) = crate::io::finish_recording_keeping(&mut e, &plan, takes);
        crate::io::FAIL_TAKE_READ_OF.set(None);
        assert_eq!(placed.clips.len(), 2);
        assert_eq!((clips(&e, vox), clips(&e, gtr)), (vec![(120, 1_200)], vec![(120, 500)]));
        let kept_plan = kept.as_ref().unwrap();
        assert_eq!((&kept_plan.takes[..], kept_plan.start), (&plan.takes[..1], 120), "only the take Stop couldn't finish");

        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, kept);
        drop(w);
        let left = leftovers(&root).remove(0);
        assert!(left.recording, "the autosave after Stop holds the plan");
        let mut r = engine();
        assert_eq!(recover_with_status(&mut r, &left, &claim(&left).unwrap()).unwrap(), (Vec::<String>::new(), None));
        assert_eq!(clips(&r, vox), [(120, 1_200), (1_320, 400)], "the rest of the take, where it was recorded");
        assert_eq!(clips(&r, gtr), [(120, 500)], "what Stop placed isn't placed again");
        let s = r.session();
        assert_eq!(s.sources.len(), 3);
        let rest = s.sources.iter().find(|src| src.name == "Vox_01-2").unwrap();
        assert_eq!(s.pool.get(rest.id).unwrap().buffer.channels[0], voice[1_200..]);
        let files: Vec<String> = std::fs::read_dir(&media).unwrap().flatten().map(|f| f.file_name().to_string_lossy().into_owned()).collect();
        let waves: Vec<&String> = files.iter().filter(|f| f.ends_with(".wav")).collect();
        assert!(waves.len() == 3 && waves.iter().all(|f| !f.starts_with('.')), "each part published once: {files:?}");
    }

    /// A take whose file is gone from a Media Folder that is connected and holds other files was
    /// deleted: recovery gives it up, so Stop keeps no plan for it and doesn't promise one. In an
    /// empty folder, which may be the mount point of a drive that is away, the plan is kept.
    #[test]
    fn a_media_folder_take_deleted_from_a_connected_folder_keeps_no_plan() {
        use crate::io::Take;
        for other in [true, false] {
            let dir = folder(&format!("autosave-managed-stop-deleted-{other}"));
            let _gone = Gone(dir.clone());
            let media = dir.join("Stage");
            std::fs::create_dir_all(&media).unwrap();
            let mut e = Engine::default();
            e.execute("media.configure", &json!({"enabled": true, "folders": [media], "record_to": media})).unwrap();
            let mut track = |name: &str| {
                soundcraft_model::TrackId(e.execute("track.new", &json!({"name": name, "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap())
            };
            let (vox, gtr) = (track("Vox"), track("Gtr"));
            let audio: Vec<f32> = (0..500).map(|i| i as f32 / 500.0).collect();
            // The first take's file isn't there; the second's is, when there is one.
            let missing = crate::io::take_into(&media, Path::new("Vox_01.wav"));
            let mut takes = vec![(vox, missing.clone())];
            let mut plan_takes = vec![Take { track: vox, path: missing, channels: 1 }];
            if other {
                let present = managed_take(&media, "Gtr_01.wav", &audio, &[500]);
                takes.push((gtr, present.clone()));
                plan_takes.push(Take { track: gtr, path: present, channels: 1 });
            }
            let plan = Recording { start: 120, pass: None, punch: None, rate: 48_000, takes: plan_takes, placed: Vec::new() };
            let (placed, kept) = crate::io::finish_recording_keeping(&mut e, &plan, takes);
            assert_eq!(placed.clips.len(), usize::from(other), "other file: {other}");
            assert_eq!(placed.load_errors.len(), 1, "the missing file is reported: {:?}", placed.load_errors);
            let kept_plan = Some(Recording { takes: vec![plan.takes[0].clone()], ..plan.clone() });
            assert_eq!(kept, if other { None } else { kept_plan }, "other file: {other}");
        }
    }

    /// A take of several files recorded into a Media Folder, stopped as the drive goes away before
    /// its second file is read. What Stop placed stays as it is, and recovering the plan it keeps
    /// places the rest, once: also when the first file couldn't get its name in the folder (its
    /// audio is kept with the session, not linked), and when loop recording split it into passes,
    /// wherever in a pass that file ended, and once that file itself is gone while its audio is
    /// still kept with the session.
    #[test]
    fn a_take_stop_placed_part_of_is_recovered_from_where_it_ended() {
        use crate::io::{REFUSE_PUBLICATION, Take};
        for (refused, gone, pass, first, starts) in [
            (true, false, None, 1_200, vec![120, 1_320]),
            (true, true, None, 1_200, vec![120, 1_320]),
            (false, false, Some(800), 1_200, vec![120, 120, 520, 120]),
            (true, false, Some(800), 1_200, vec![120, 120, 520, 120]),
            (true, true, Some(800), 1_200, vec![120, 120, 520, 120]),
            // A pass that has only just begun is kept too, and the first pass can be the one cut.
            (true, false, Some(800), 1_650, vec![120, 120, 120, 170]),
            (true, false, Some(2_400), 1_200, vec![120, 1_320]),
        ] {
            let dir = folder(&format!("autosave-managed-stop-part-{refused}-{gone}-{pass:?}-{first}").replace(['(', ')'], "-"));
            let _gone = Gone(dir.clone());
            let (media, root) = (dir.join("Stage"), dir.join("Autosave"));
            std::fs::create_dir_all(&media).unwrap();
            let engine = || {
                let mut e = Engine::default();
                e.execute("media.configure", &json!({"enabled": true, "folders": [media], "record_to": media})).unwrap();
                e
            };
            let mut e = engine();
            let made = e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap();
            let track = soundcraft_model::TrackId(made["tracks"][0].as_u64().unwrap());
            let audio: Vec<f32> = (0..2_400).map(|i| (i + 1) as f32 / 2_400.0).collect();
            let take = managed_take(&media, "Vox 1.5_01.wav", &audio, &[first, 2_400 - first]);
            let takes = vec![Take { track, path: take.clone(), channels: 1 }];
            let plan = Recording { start: 120, pass, punch: None, rate: 48_000, takes, placed: Vec::new() };

            let part = take_part(&take, 2);
            crate::io::FAIL_TAKE_READ_OF.set(Some(if refused {
                part.file_name().unwrap().to_string_lossy().into_owned()
            } else {
                "_01-2-".to_owned()
            }));
            REFUSE_PUBLICATION.set(refused);
            let (placed, kept) = crate::io::finish_recording_keeping(&mut e, &plan, vec![(track, take.clone()), (track, part.clone())]);
            REFUSE_PUBLICATION.set(false);
            crate::io::FAIL_TAKE_READ_OF.set(None);
            assert!(!placed.clips.is_empty());
            // What each clip on any playlist plays, and where.
            let heard = |e: &Engine| {
                let s = e.session();
                let clips = s.track(track).unwrap().playlists.iter().flat_map(|p| &p.clips);
                let mut heard: Vec<(i64, Vec<f32>)> = clips
                    .map(|c| {
                        let from = c.source_offset() as usize;
                        let source = &s.pool.get(c.source().unwrap()).unwrap().buffer.channels[0];
                        (c.start, source[from..from + c.length as usize].to_vec())
                    })
                    .collect();
                heard.sort_by(|a, b| a.1[0].total_cmp(&b.1[0]));
                heard
            };
            let before = heard(&e);

            let w = Autosaver::new(root.clone());
            w.write(e.session_arc(), None, kept);
            drop(w);
            if gone {
                std::fs::remove_file(&take).unwrap();
            }
            let left = leftovers(&root).remove(0);
            assert!(left.recording, "refused {refused}, pass {pass:?}: the plan of the rest is kept");
            let mut r = engine();
            assert_eq!(recover_with_status(&mut r, &left, &claim(&left).unwrap()).unwrap(), (Vec::<String>::new(), None));
            let after = heard(&r);
            assert_eq!(after[..before.len()], before[..], "what Stop placed isn't placed again");
            assert_eq!(after.iter().flat_map(|(_, a)| a.clone()).collect::<Vec<_>>(), audio, "the whole take, once");
            // Each file's clips are where the take put them: one after another, or from the start of the loop.
            assert_eq!(after.iter().map(|(at, _)| *at).collect::<Vec<_>>(), starts);
            let playlists = r.session().track(track).unwrap().playlists.iter().map(|p| p.clips.len()).collect::<Vec<_>>();
            assert_eq!(playlists, if pass.is_some() { vec![1; starts.len()] } else { vec![2] }, "passes stay apart, with no empty playlist");
        }
    }

    /// What Stop placed is only left alone while the session still has it: undone, or with its
    /// audio lost from the autosave, it is recovered with the rest.
    #[test]
    fn a_placed_part_the_session_no_longer_has_is_recovered_too() {
        use crate::io::{REFUSE_PUBLICATION, Take};
        for undone in [true, false] {
            let dir = folder(&format!("autosave-managed-stop-part-gone-{undone}"));
            let _gone = Gone(dir.clone());
            let (media, root) = (dir.join("Stage"), dir.join("Autosave"));
            std::fs::create_dir_all(&media).unwrap();
            let engine = || {
                let mut e = Engine::default();
                e.execute("media.configure", &json!({"enabled": true, "folders": [media], "record_to": media})).unwrap();
                e
            };
            let mut e = engine();
            let made = e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap();
            let track = soundcraft_model::TrackId(made["tracks"][0].as_u64().unwrap());
            let audio: Vec<f32> = (0..2_400).map(|i| (i + 1) as f32 / 2_400.0).collect();
            let take = managed_take(&media, "Vox_01.wav", &audio, &[1_200, 1_200]);
            let takes = vec![Take { track, path: take.clone(), channels: 1 }];
            let plan = Recording { start: 120, pass: None, punch: None, rate: 48_000, takes, placed: Vec::new() };
            let part = take_part(&take, 2);
            crate::io::FAIL_TAKE_READ_OF.set(Some(part.file_name().unwrap().to_string_lossy().into_owned()));
            REFUSE_PUBLICATION.set(true);
            let (_, kept) = crate::io::finish_recording_keeping(&mut e, &plan, vec![(track, take), (track, part.clone())]);
            REFUSE_PUBLICATION.set(false);
            crate::io::FAIL_TAKE_READ_OF.set(None);
            if undone {
                // Another file can get the ids the undone recording had.
                e.execute("edit.undo", &json!({})).unwrap();
                let other = dir.join("Other.wav");
                std::fs::write(&other, take_header(1, 48_000, 500).unwrap()).unwrap();
                std::fs::OpenOptions::new().append(true).open(&other).unwrap().write_all(&[0; 2_000]).unwrap();
                e.execute("file.import_audio", &json!({"path": other})).unwrap();
            }
            let w = Autosaver::new(root.clone());
            w.write(e.session_arc(), None, kept);
            drop(w);
            let left = leftovers(&root).remove(0);
            if !undone {
                std::fs::remove_dir_all(left.dir.join("Audio Files")).unwrap();
            }
            let mut r = engine();
            let (missing, keep) = recover_with_status(&mut r, &left, &claim(&left).unwrap()).unwrap();
            assert_eq!((missing.len(), keep), (usize::from(!undone), None));
            let s = r.session();
            let heard: Vec<(i64, f32)> = s
                .track(track)
                .unwrap()
                .clips()
                .iter()
                .map(|c| (c.start, s.pool.get(c.source().unwrap()).unwrap().buffer.channels[0][c.source_offset() as usize]))
                .collect();
            assert_eq!(heard, [(120, audio[0]), (1_320, audio[1_200])], "undone: {undone}");
        }
    }

    /// The part of a loop take Stop placed was undone and something else recorded there: the take
    /// comes back whole beside it.
    #[test]
    fn a_recovered_loop_take_leaves_what_replaced_its_undone_part() {
        use crate::io::Take;
        let dir = folder("autosave-managed-stop-part-replaced");
        let _gone = Gone(dir.clone());
        let (media, root) = (dir.join("Stage"), dir.join("Autosave"));
        std::fs::create_dir_all(&media).unwrap();
        let engine = || {
            let mut e = Engine::default();
            e.execute("media.configure", &json!({"enabled": true, "folders": [media], "record_to": media})).unwrap();
            e
        };
        let mut e = engine();
        let made = e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap();
        let track = soundcraft_model::TrackId(made["tracks"][0].as_u64().unwrap());
        let audio = vec![0.5; 2_400];
        let take = managed_take(&media, "Vox_01.wav", &audio, &[1_200, 1_200]);
        let takes = vec![Take { track, path: take.clone(), channels: 1 }];
        let plan = Recording { start: 120, pass: Some(2_400), punch: None, rate: 48_000, takes, placed: Vec::new() };
        let part = take_part(&take, 2);
        crate::io::FAIL_TAKE_READ_OF.set(Some("_01-2-".into()));
        let (_, kept) = crate::io::finish_recording_keeping(&mut e, &plan, vec![(track, take), (track, part.clone())]);
        crate::io::FAIL_TAKE_READ_OF.set(None);
        e.execute("edit.undo", &json!({})).unwrap();
        let other = managed_take(&media, "Other_01.wav", &[0.25; 600], &[600]);
        crate::io::add_recording(&mut e, 300, vec![(track, other)], None);
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, kept);
        drop(w);
        let mut r = engine();
        recover(&mut r, &leftovers(&root).remove(0)).unwrap();
        let playlists = &r.session().track(track).unwrap().playlists;
        let clips = playlists.iter().map(|p| p.clips.iter().map(|c| (c.start, c.length)).collect::<Vec<_>>()).collect::<Vec<_>>();
        assert_eq!(clips, [vec![(300, 600)], vec![(120, 1_200), (1_320, 1_200)]]);
    }

    /// A take in a Media Folder a punch keeps nothing of isn't one Stop couldn't read: its plan
    /// isn't kept and its file is removed, as is a healthy take's plan.
    #[test]
    fn a_media_folder_take_left_out_by_the_punch_keeps_no_plan() {
        use crate::io::Take;
        let dir = folder("autosave-managed-stop-punch");
        let _gone = Gone(dir.clone());
        let media = dir.join("Stage");
        std::fs::create_dir_all(&media).unwrap();
        let mut e = Engine::default();
        e.execute("media.configure", &json!({"enabled": true, "folders": [media], "record_to": media})).unwrap();
        let vox =
            soundcraft_model::TrackId(e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap());
        let audio: Vec<f32> = (0..1_000).map(|i| i as f32 / 1_000.0).collect();
        for punch in [Some(soundcraft_time::Range::new(5_000, 6_000)), None] {
            let take = managed_take(&media, "Vox_01.wav", &audio, &[1_000]);
            let plan = Recording {
                start: 120,
                pass: None,
                punch,
                rate: 48_000,
                takes: vec![Take { track: vox, path: take.clone(), channels: 1 }],
                placed: Vec::new(),
            };
            let (placed, kept) = crate::io::finish_recording_keeping(&mut e, &plan, vec![(vox, take.clone())]);
            assert_eq!((placed.clips.len(), kept), (usize::from(punch.is_none()), None), "{punch:?}");
            assert!(!take.exists(), "{punch:?}: removed or published");
        }
    }

    /// A take recovery finds already published in its Media Folder, which can't be linked there
    /// again, is read from its published name and kept like unsaved audio.
    #[test]
    fn a_published_take_that_cant_be_linked_again_is_read_where_it_is() {
        use crate::io::{REFUSE_PUBLICATION, Take};
        let dir = folder("autosave-managed-unlinked");
        let _gone = Gone(dir.clone());
        let (media, root) = (dir.join("Stage"), dir.join("Autosave"));
        std::fs::create_dir_all(&media).unwrap();
        let engine = || {
            let mut e = Engine::default();
            e.execute("media.configure", &json!({"enabled": true, "folders": [media], "record_to": media})).unwrap();
            e
        };
        let mut e = engine();
        let track =
            soundcraft_model::TrackId(e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap());
        let audio: Vec<f32> = (0..1_000).map(|i| i as f32 / 1_000.0).collect();
        let take = managed_take(&media, "Vox_01.wav", &audio, &[1_000]);
        let plan = Recording {
            start: 120,
            pass: None,
            punch: None,
            rate: 48_000,
            takes: vec![Take { track, path: take.clone(), channels: 1 }],
            placed: Vec::new(),
        };
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(plan));
        drop(w);
        let left = leftovers(&root).remove(0);
        // A first recovery publishes the take.
        assert_eq!(recover_with_status(&mut engine(), &left, &claim(&left).unwrap()).unwrap(), (Vec::<String>::new(), None));
        assert!(!take.exists());

        let mut r = engine();
        REFUSE_PUBLICATION.set(true);
        let recovered = recover_with_status(&mut r, &left, &claim(&left).unwrap());
        REFUSE_PUBLICATION.set(false);
        assert_eq!(recovered.unwrap(), (Vec::<String>::new(), None));
        let clips: Vec<_> = r.session().track(track).unwrap().clips().iter().map(|c| (c.start, c.length)).collect();
        assert_eq!(clips, [(120, 1_000)]);
        let s = r.session();
        let src = &s.sources[0];
        let published = crate::io::take_file(&take).0;
        assert!(src.unsaved && Path::new(&src.path) == published && published != take, "{}", src.path);
        assert_eq!(s.pool.get(src.id).unwrap().buffer.channels[0], audio);
    }

    /// A take's parts after an empty one, or one that isn't a take, are not recovered: the take
    /// ends there, as where they go depends on what it holds.
    #[test]
    fn recovery_stops_a_take_at_a_part_that_holds_nothing() {
        use crate::io::Take;
        for (case, second) in [("empty", take_header(1, 48_000, 0).unwrap()), ("not a take", b"not audio".repeat(8))] {
            let dir = folder(&format!("autosave-take-stops-{}", case.replace(' ', "-")));
            let root = dir.join("Autosave");
            let mut e = Engine::default();
            let track =
                soundcraft_model::TrackId(e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap());
            let take = root.join(sanitize_name(&e.session().name)).join("Audio Files/Vox_01.wav");
            std::fs::create_dir_all(take.parent().unwrap()).unwrap();
            let audio = |n: usize| (0..n).flat_map(|i| (i as f32 / 1000.0).to_le_bytes()).collect::<Vec<u8>>();
            std::fs::write(&take, [take_header(1, 48_000, 300).unwrap(), audio(300)].concat()).unwrap();
            std::fs::write(take_part(&take, 2), &second).unwrap();
            std::fs::write(take_part(&take, 3), [take_header(1, 48_000, 200).unwrap(), audio(200)].concat()).unwrap();
            let plan = Recording {
                start: 0,
                pass: None,
                punch: None,
                rate: 48_000,
                takes: vec![Take { track, path: take, channels: 1 }],
                placed: Vec::new(),
            };
            let w = Autosaver::new(root.clone());
            w.write(e.session_arc(), None, Some(plan));
            drop(w);
            let mut r = Engine::default();
            recover(&mut r, &leftovers(&root)[0]).unwrap();
            let clips: Vec<_> = r.session().track(track).unwrap().clips().iter().map(|c| c.name.clone()).collect();
            assert_eq!(clips, ["Vox_01"], "part 2 {case}: part 3 isn't placed");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn recovery_never_writes_a_file_that_isnt_a_take_in_a_take_folder() {
        use crate::io::Take;
        let dir = folder("autosave-hostile-take");
        let root = dir.join("Autosave");
        let mut e = Engine::default();
        let track =
            soundcraft_model::TrackId(e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap()["tracks"][0].as_u64().unwrap());
        let takes = root.join(sanitize_name(&e.session().name)).join("Audio Files");
        std::fs::create_dir_all(&takes).unwrap();
        let wav = [craft_audio::wav_float_header(48_000, 1, 0).unwrap(), vec![0; 4_000]].concat();
        let text = b"not audio at all, but long enough to be mistaken for a header if nobody looked at it ......".repeat(4);
        // another app's WAV with its own metadata where the recorder reserves room, chunk sizes unchanged
        let mut tagged = wav.clone();
        tagged[12..48].copy_from_slice(b"LIST\x1c\0\0\0INFOISFT\x10\0\0\0another recorder");
        let files = [
            (takes.join("notes.wav"), text.clone()),
            (dir.join("Elsewhere/Vox_01.wav"), wav.clone()),
            (takes.join("../Vox_02.wav"), wav.clone()),
            (takes.join("Vox_04.wav"), tagged),
        ];
        for (path, bytes) in &files {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        // Only the symlink case below adds to it, and symlinks are a Unix-only part of the test.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut paths: Vec<PathBuf> = files.iter().map(|(p, _)| p.clone()).collect();
        #[cfg(unix)]
        {
            let link = takes.join("Vox_03.wav");
            std::os::unix::fs::symlink(&files[1].0, &link).unwrap();
            paths.push(link);
        }
        let plan = Recording {
            start: 0,
            pass: None,
            punch: None,
            rate: 48_000,
            takes: paths.iter().map(|p| Take { track, path: p.clone(), channels: 1 }).collect(),
            placed: Vec::new(),
        };
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(plan));
        drop(w);
        let mut r = Engine::default();
        let skipped = recover(&mut r, &leftovers(&root)[0]).unwrap();
        assert_eq!(skipped.len(), paths.len(), "{skipped:?}");
        assert!(r.session().sources.is_empty());
        for (path, bytes) in &files {
            assert_eq!(&std::fs::read(path).unwrap(), bytes, "{} untouched", path.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A test folder, removed when the test ends, passed or not.
    struct Gone(PathBuf);

    impl Drop for Gone {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn an_autosave_too_large_to_open_writes_nothing_and_keeps_the_last() {
        // #892, with the limit lowered for this test: a refused autosave makes no audio copies
        // and keeps the last autosave and its copies as they were.
        let dir = Gone(folder("autosave-too-large"));
        let mut e = Engine::default();
        record(&mut e, 0.5);
        let mut a = Autosave::create(&dir.0.join("Autosave"), "Song").unwrap();
        a.write(e.session(), None, None).unwrap();
        let state = |a: &Autosave| {
            let mut files: Vec<String> =
                std::fs::read_dir(a.dir.join("Audio Files")).unwrap().map(|f| f.unwrap().file_name().to_string_lossy().into_owned()).collect();
            files.sort();
            let copies: Vec<(SourceId, String)> = a.copies.iter().map(|(id, (_, name))| (*id, name.clone())).collect();
            (files, copies, a.next, std::fs::read_to_string(a.dir.join(SESSION)).unwrap())
        };
        let before = state(&a);
        record(&mut e, 0.25);
        {
            let _limit = crate::io::SessionLimit::set(before.3.len() as u64);
            for _ in 0..2 {
                let err = a.write(e.session(), None, None).unwrap_err().to_string();
                assert!(err.starts_with("the autosave is too large to save"), "{err}");
                assert!(state(&a) == before);
            }
            // The writer thread reports it as it reports any failed autosave.
            let failure = Arc::new(Mutex::new(None));
            let pending = Some((e.session_arc(), None, None));
            let mut w = Writer {
                root: dir.0.join("Writer"),
                failure: Arc::clone(&failure),
                kept: Arc::default(),
                folder: None,
                pending,
                again: false,
                take_folders: Vec::new(),
                midi: Vec::new(),
                midi_passes: 0,
                midi_held: 0,
                midi_stale: Vec::new(),
                last: None,
                written: Ok(()),
            };
            w.write_pending();
            let reported = failure.lock().unwrap().take().unwrap_or_default();
            assert!(reported.starts_with("the autosave is too large to save"), "{reported}");
        }
        a.write(e.session(), None, None).unwrap();
        let after = state(&a);
        assert_eq!((after.0.len(), after.1.len()), (2, 2));
        assert!(after.0.contains(&before.0[0]));
    }

    #[test]
    fn an_autosave_that_grows_too_large_with_a_link_leaves_nothing() {
        // An import whose original is gone is linked by its full path and digest, after the size check.
        let dir = Gone(folder("autosave-link-too-large"));
        let far = dir.0.join("a folder with a long name ".repeat(4).trim());
        std::fs::create_dir_all(&far).unwrap();
        let wav = far.join("long.wav");
        let tone = AudioBuffer { sample_rate: 48_000, channels: vec![vec![0.2; 200_000]] };
        std::fs::write(&wav, craft_audio::encode(&tone, &EncodeOptions::new(craft_audio::EncodeFormat::Wav)).unwrap()).unwrap();
        let _threshold = crate::io::StreamThreshold::set(10_000);
        let mut e = Engine::default();
        e.execute("file.import_audio", &json!({"path": wav.to_string_lossy()})).unwrap();
        record(&mut e, 0.5);
        std::fs::write(&wav, b"gone").unwrap();
        let write = |name: &str| {
            let mut a = Autosave::create(&dir.0.join(name), "Song").unwrap();
            let done = a.write(e.session(), None, None);
            let copies = std::fs::read_dir(a.dir.join("Audio Files")).map_or(0, Iterator::count);
            (done, copies, std::fs::metadata(a.dir.join(SESSION)).map(|m| m.len()).ok())
        };
        let (done, copies, linked) = write("Autosave");
        done.unwrap();
        assert_eq!(copies, 1, "the take is copied and the lost import linked");
        // Well under the link's own length, so only the size with the link is too large.
        let _limit = crate::io::SessionLimit::set(linked.unwrap() - 40);
        let (done, copies, session) = write("Limited");
        assert!(done.unwrap_err().to_string().starts_with("the autosave is too large to save"));
        assert_eq!((copies, session), (0, None));
    }

    #[test]
    fn a_leftover_is_named_from_its_session_without_reading_a_huge_one() {
        // #892: the name is read on its own, and an autosave too large to open is not read.
        let dir = Gone(folder("autosave-names"));
        std::fs::create_dir_all(&dir.0).unwrap();
        let file = dir.0.join(SESSION);
        let s = Session { name: "Song".into(), ..Session::default() };
        std::fs::write(&file, s.to_json().unwrap()).unwrap();
        assert_eq!(saved_name(&file).as_deref(), Some("Song"));
        std::fs::write(&file, r#"{"name": 5}"#).unwrap();
        assert_eq!(saved_name(&file), None);
        std::fs::File::create(&file).unwrap().set_len(crate::io::MAX_SESSION_BYTES + 1).unwrap();
        assert_eq!(saved_name(&file), None);
        assert_eq!(saved_name(&dir.0.join("none")), None);
    }

    #[test]
    fn a_take_header_is_one_the_recorder_writes_for_its_frames() {
        let header = |frames| take_header(2, 48_000, frames).unwrap();
        let is_take_header = |head: &[u8], channels: u16, rate| {
            super::is_take_header(head, u64::from(channels) * 4, |n| crate::io::take_header(Path::new("Vox_01.wav"), rate, channels, n))
        };
        for frames in [0, 1, 48_000, 1 << 31] {
            assert!(is_take_header(&header(frames), 2, 48_000), "{frames} frames");
        }
        assert!(header(1 << 31).starts_with(b"RF64"));
        assert!(!is_take_header(&header(10), 1, 48_000));
        assert!(!is_take_header(&header(10), 2, 44_100));
        let mut odd = header(10);
        let at = odd.len() - 4;
        odd[at..].copy_from_slice(&79u32.to_le_bytes());
        assert!(!is_take_header(&odd, 2, 48_000), "a data size that isn't whole frames");
        let mut fact = header(10);
        let at = fact.len() - 12;
        fact[at..at + 4].copy_from_slice(&11u32.to_le_bytes());
        assert!(!is_take_header(&fact, 2, 48_000), "a frame count the data doesn't hold");
    }

    #[test]
    fn sessions_started_together_get_folders_of_their_own() {
        // #579: the folder name has millisecond resolution, so two sessions created back to back
        // shared one folder and the second overwrote the first's unsaved work.
        let dir = folder("autosave-unique");
        let root = dir.join("Autosave");
        let made: Vec<Autosave> = (0..20).map(|_| Autosave::create(&root, "Song").unwrap()).collect();
        let mut dirs: Vec<&PathBuf> = made.iter().map(|a| &a.dir).collect();
        dirs.sort();
        dirs.dedup();
        assert_eq!(dirs.len(), made.len());
        drop(made);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Windows can't make a folder whose name up to its first dot is a device's, whatever follows.
    #[test]
    fn a_session_named_like_a_device_gets_a_folder_windows_can_make() {
        let dir = folder("autosave-device-names");
        for name in ["Aux.L", "AUX", "Aux.", "NUL.v2", "com1.mix"] {
            let made = Autosave::create(&dir, name).unwrap();
            let folder = made.dir.file_name().unwrap().to_str().unwrap();
            assert_eq!(craft_docpath::classify(folder), craft_docpath::PathKind::Local, "{folder}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsaved_work_is_offered_once_its_session_closes() {
        let dir = folder("autosave-leftovers");
        let path = dir.join("Song.scraft").to_string_lossy().into_owned();
        let root = dir.join("Autosave");
        std::fs::create_dir_all(&dir).unwrap();
        let mut e = Engine::default();
        crate::io::save_session(&mut e, &path).unwrap();
        backdate(Path::new(&path));
        record(&mut e, 0.5);
        let mut a = Autosave::create(&root, "Song").unwrap();
        a.write(e.session(), e.path.as_deref(), None).unwrap();
        assert!(leftovers(&root).is_empty());
        drop(a);
        let left = leftovers(&root);
        assert_eq!((left.len(), left[0].name.as_str(), left[0].origin.as_deref()), (1, "Song", Some(path.as_str())));
        let mut r = Engine::default();
        recover(&mut r, &left[0]).unwrap();
        assert!(r.is_dirty());
        r.execute("session.save", &json!({})).unwrap();
        assert!(leftovers(&root).is_empty());
        assert!(!left[0].dir.exists());
        let mut reopened = Engine::default();
        open_session(&mut reopened, &path).unwrap();
        assert_eq!(levels(&reopened), [0.5]);
        Autosave::create(&root, "Song").unwrap().discard();
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The undone part of a take has its name in the Media Folder; another file imported since got the
    /// name and the id its source had. The take is still recovered whole.
    #[test]
    fn an_undone_part_is_recovered_though_another_file_has_its_name() {
        let dir = folder("autosave-managed-same-name");
        let _gone = Gone(dir.clone());
        let (media, root) = (dir.join("Stage"), dir.join("Autosave"));
        std::fs::create_dir_all(&media).unwrap();
        let engine = || {
            let mut e = Engine::default();
            e.execute("media.configure", &json!({"enabled": true, "folders": [media], "record_to": media})).unwrap();
            e
        };
        let mut e = engine();
        let made = e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap();
        let track = soundcraft_model::TrackId(made["tracks"][0].as_u64().unwrap());
        let audio: Vec<f32> = (0..2_400).map(|i| (i + 1) as f32 / 2_400.0).collect();
        let take = managed_take(&media, "Vox_01.wav", &audio, &[1_200, 1_200]);
        let plan = json!({"start": 120, "pass": null, "punch": null, "rate": 48_000, "takes": [{"track": track, "path": take, "channels": 1}]});
        let plan: Recording = serde_json::from_value(plan).unwrap();
        let part = take_part(&take, 2);
        crate::io::FAIL_TAKE_READ_OF.set(Some("_01-2-".into()));
        let (_, kept) = crate::io::finish_recording_keeping(&mut e, &plan, vec![(track, take.clone()), (track, part.clone())]);
        crate::io::FAIL_TAKE_READ_OF.set(None);
        assert!(kept.is_some() && !take.exists(), "published, and the plan of the rest is kept");
        e.execute("edit.undo", &json!({})).unwrap();
        let other = dir.join("Vox_01.wav");
        std::fs::write(&other, [take_header(1, 48_000, 500).unwrap(), vec![0; 2_000]].concat()).unwrap();
        e.execute("file.import_audio", &json!({"path": other})).unwrap();
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, kept);
        drop(w);
        let mut r = engine();
        recover(&mut r, &leftovers(&root).remove(0)).unwrap();
        let clips: Vec<_> = r.session().track(track).unwrap().clips().iter().map(|c| (c.start, c.length)).collect();
        assert_eq!(clips, [(120, 1_200), (1_320, 1_200)]);
    }

    /// Stop places two files of a take that couldn't get their names in the Media Folder, and can't
    /// read the third. The third is recovered also when the files of the others are gone.
    #[test]
    fn a_take_goes_on_after_every_part_kept_with_the_session() {
        use crate::io::{REFUSE_PUBLICATION, Take};
        for gone in [&[0][..], &[1], &[0, 1]] {
            let dir = folder(&format!("autosave-managed-three-parts-{}", gone.iter().sum::<usize>() + gone.len()));
            let _gone = Gone(dir.clone());
            let (media, root) = (dir.join("Stage"), dir.join("Autosave"));
            std::fs::create_dir_all(&media).unwrap();
            let engine = || {
                let mut e = Engine::default();
                e.execute("media.configure", &json!({"enabled": true, "folders": [media], "record_to": media})).unwrap();
                e
            };
            let mut e = engine();
            let made = e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap();
            let track = soundcraft_model::TrackId(made["tracks"][0].as_u64().unwrap());
            let take = managed_take(&media, "Vox_01.wav", &[0.5; 3_000], &[1_000; 3]);
            let files = [take.clone(), take_part(&take, 2), take_part(&take, 3)];
            let takes = vec![Take { track, path: take, channels: 1 }];
            let plan = Recording { start: 120, pass: None, punch: None, rate: 48_000, takes, placed: Vec::new() };
            crate::io::FAIL_TAKE_READ_OF.set(Some("_01-3-".into()));
            REFUSE_PUBLICATION.set(true);
            let (_, kept) = crate::io::finish_recording_keeping(&mut e, &plan, files.iter().map(|f| (track, f.clone())).collect());
            REFUSE_PUBLICATION.set(false);
            crate::io::FAIL_TAKE_READ_OF.set(None);
            let w = Autosaver::new(root.clone());
            w.write(e.session_arc(), None, kept);
            drop(w);
            gone.iter().for_each(|n| std::fs::remove_file(&files[*n]).unwrap());
            let mut r = engine();
            let status = recover_with_status(&mut r, &leftovers(&root).remove(0), &claim(&leftovers(&root).remove(0)).unwrap()).unwrap();
            let clips: Vec<_> = r.session().track(track).unwrap().clips().iter().map(|c| (c.start, c.length)).collect();
            assert_eq!((clips, status), (vec![(120, 1_000), (1_120, 1_000), (2_120, 1_000)], (Vec::new(), None)), "gone: {gone:?}");
        }
    }

    /// The copy an autosave kept of a placed part was cut off, and the file it came from is gone: the
    /// rest of the take still goes where it was recorded.
    #[test]
    fn the_rest_of_a_take_stays_in_time_after_a_part_that_was_cut_off() {
        use crate::io::{REFUSE_PUBLICATION, Take};
        let dir = folder("autosave-managed-part-cut-off");
        let _gone = Gone(dir.clone());
        let (media, root) = (dir.join("Stage"), dir.join("Autosave"));
        std::fs::create_dir_all(&media).unwrap();
        let engine = || {
            let mut e = Engine::default();
            e.execute("media.configure", &json!({"enabled": true, "folders": [media], "record_to": media})).unwrap();
            e
        };
        let mut e = engine();
        let made = e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap();
        let track = soundcraft_model::TrackId(made["tracks"][0].as_u64().unwrap());
        let take = managed_take(&media, "Vox_01.wav", &[0.5; 2_400], &[1_200, 1_200]);
        let takes = vec![Take { track, path: take.clone(), channels: 1 }];
        let plan = Recording { start: 120, pass: None, punch: None, rate: 48_000, takes, placed: Vec::new() };
        let part = take_part(&take, 2);
        crate::io::FAIL_TAKE_READ_OF.set(Some("_01-2-".into()));
        REFUSE_PUBLICATION.set(true);
        let (_, kept) = crate::io::finish_recording_keeping(&mut e, &plan, vec![(track, take.clone()), (track, part.clone())]);
        REFUSE_PUBLICATION.set(false);
        crate::io::FAIL_TAKE_READ_OF.set(None);
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, kept);
        drop(w);
        std::fs::remove_file(&take).unwrap();
        let left = leftovers(&root).remove(0);
        let copy = std::fs::read_dir(left.dir.join("Audio Files")).unwrap().next().unwrap().unwrap().path();
        let whole = std::fs::read(&copy).unwrap();
        std::fs::write(&copy, &whole[..whole.len() - 600 * 4]).unwrap();
        let mut r = engine();
        let (missing, _) = recover_with_status(&mut r, &left, &claim(&left).unwrap()).unwrap();
        assert!(missing.len() == 1 && missing[0].contains("shorter"), "{missing:?}");
        let clips: Vec<_> = r.session().track(track).unwrap().clips().iter().map(|c| (c.start, c.length)).collect();
        assert_eq!(clips, [(120, 1_200), (1_320, 1_200)]);
    }

    /// Of a loop take only the second file is still in the session. The first comes back with every
    /// pass in it, also the one that goes on in the second file and has only a short part here.
    #[test]
    fn a_loop_take_followed_by_a_known_part_keeps_its_last_pass() {
        use crate::io::Take;
        let dir = folder("autosave-managed-known-after");
        let _gone = Gone(dir.clone());
        let (media, root) = (dir.join("Stage"), dir.join("Autosave"));
        std::fs::create_dir_all(&media).unwrap();
        let engine = || {
            let mut e = Engine::default();
            e.execute("media.configure", &json!({"enabled": true, "folders": [media], "record_to": media})).unwrap();
            e
        };
        let mut e = engine();
        let made = e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap();
        let track = soundcraft_model::TrackId(made["tracks"][0].as_u64().unwrap());
        let take = managed_take(&media, "Vox_01.wav", &[0.5; 2_400], &[1_200, 1_200]);
        let takes = vec![Take { track, path: take.clone(), channels: 1 }];
        let plan = Recording { start: 120, pass: Some(800), punch: None, rate: 48_000, takes, placed: Vec::new() };
        crate::io::finish_recording(&mut e, &plan, vec![(track, take.clone()), (track, take_part(&take, 2))]);
        let s = e.session_mut();
        let gone = s.sources.remove(0).id;
        for p in &mut s.track_mut(track).unwrap().playlists {
            p.clips.retain(|c| c.source() != Some(gone));
        }
        let known: Vec<_> = s.sources.iter().map(|src| src.id).collect();
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(plan));
        drop(w);
        let mut r = engine();
        assert_eq!(
            recover_with_status(&mut r, &leftovers(&root).remove(0), &claim(&leftovers(&root).remove(0)).unwrap()).unwrap(),
            (Vec::<String>::new(), None)
        );
        let playlists = &r.session().track(track).unwrap().playlists;
        let back = playlists.iter().flat_map(|p| &p.clips).filter(|c| c.source().is_some_and(|id| !known.contains(&id)));
        assert_eq!(back.map(|c| c.length).sum::<i64>(), 1_200);
    }

    /// The file of a placed part was cut off, and the copy an autosave kept of it is whole: the rest of the take
    /// goes where it was recorded.
    #[test]
    fn the_rest_of_a_take_stays_in_time_after_a_file_that_was_cut_off() {
        use crate::io::{REFUSE_PUBLICATION, Take};
        let dir = folder("autosave-managed-file-cut-off");
        let _gone = Gone(dir.clone());
        let (media, root) = (dir.join("Stage"), dir.join("Autosave"));
        std::fs::create_dir_all(&media).unwrap();
        let engine = || {
            let mut e = Engine::default();
            e.execute("media.configure", &json!({"enabled": true, "folders": [media], "record_to": media})).unwrap();
            e
        };
        let mut e = engine();
        let made = e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap();
        let track = soundcraft_model::TrackId(made["tracks"][0].as_u64().unwrap());
        let take = managed_take(&media, "Vox_01.wav", &[0.5; 2_400], &[1_200, 1_200]);
        let takes = vec![Take { track, path: take.clone(), channels: 1 }];
        let plan = Recording { start: 120, pass: None, punch: None, rate: 48_000, takes, placed: Vec::new() };
        let part = take_part(&take, 2);
        crate::io::FAIL_TAKE_READ_OF.set(Some("_01-2-".into()));
        REFUSE_PUBLICATION.set(true);
        let (_, kept) = crate::io::finish_recording_keeping(&mut e, &plan, vec![(track, take.clone()), (track, part.clone())]);
        REFUSE_PUBLICATION.set(false);
        crate::io::FAIL_TAKE_READ_OF.set(None);
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, kept);
        drop(w);
        let whole = std::fs::read(&take).unwrap();
        std::fs::write(&take, &whole[..whole.len() - 600 * 4]).unwrap();
        let left = leftovers(&root).remove(0);
        let mut r = engine();
        let st = recover_with_status(&mut r, &left, &claim(&left).unwrap()).unwrap();
        let clips: Vec<_> = r.session().track(track).unwrap().clips().iter().map(|c| (c.start, c.length)).collect();
        assert_eq!((clips, st), (vec![(120, 1_200), (1_320, 1_200)], (Vec::new(), None)));
    }

    /// The same after importing a linked file of that name from another folder: only the take's own recording
    /// counts as its part.
    #[test]
    fn an_undone_part_is_recovered_though_a_linked_file_has_its_name() {
        let dir = folder("autosave-managed-same-name-linked");
        let _gone = Gone(dir.clone());
        let (media, root, second) = (dir.join("Stage"), dir.join("Autosave"), dir.join("Second"));
        std::fs::create_dir_all(&second).unwrap();
        std::fs::create_dir_all(&media).unwrap();
        let engine = || {
            let mut e = Engine::default();
            e.execute("media.configure", &json!({"enabled": true, "folders": [media, second], "record_to": media})).unwrap();
            e
        };
        let mut e = engine();
        let made = e.execute("track.new", &json!({"name": "Vox", "format": "mono"})).unwrap();
        let track = soundcraft_model::TrackId(made["tracks"][0].as_u64().unwrap());
        let audio: Vec<f32> = (0..2_400).map(|i| (i + 1) as f32 / 2_400.0).collect();
        let take = managed_take(&media, "Vox_01.wav", &audio, &[1_200, 1_200]);
        let plan = json!({"start": 120, "pass": null, "punch": null, "rate": 48_000, "takes": [{"track": track, "path": take, "channels": 1}]});
        let plan: Recording = serde_json::from_value(plan).unwrap();
        let part = take_part(&take, 2);
        crate::io::FAIL_TAKE_READ_OF.set(Some("_01-2-".into()));
        let (_, kept) = crate::io::finish_recording_keeping(&mut e, &plan, vec![(track, take.clone()), (track, part.clone())]);
        crate::io::FAIL_TAKE_READ_OF.set(None);
        assert!(kept.is_some() && !take.exists(), "published, and the plan of the rest is kept");
        e.execute("edit.undo", &json!({})).unwrap();
        let other = second.join("Vox_01.wav");
        std::fs::write(
            &other,
            craft_audio::encode(&craft_audio::AudioBuffer { sample_rate: 48_000, channels: vec![vec![0.25; 500]] }, &EncodeOptions::default())
                .unwrap(),
        )
        .unwrap();
        e.execute("file.import_audio", &json!({"path": other, "link": true})).unwrap();
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, kept);
        drop(w);
        let mut r = engine();
        recover(&mut r, &leftovers(&root).remove(0)).unwrap();
        let clips: Vec<_> = r.session().track(track).unwrap().clips().iter().map(|c| (c.start, c.length)).collect();
        assert_eq!(clips, [(120, 1_200), (1_320, 1_200)]);
    }

    /// Audio and MIDI of one pass are one undo step after Recover too, also over an earlier clip.
    #[test]
    fn a_recovered_pass_of_audio_and_midi_is_one_undo_step() {
        use crate::io::Take;
        let dir = Gone(folder("autosave-one-step"));
        let root = dir.0.join("Autosave");
        let mut e = Engine::default();
        let new = |e: &mut Engine, p| soundcraft_model::TrackId(e.execute("track.new", &p).unwrap()["tracks"][0].as_u64().unwrap());
        let vox = new(&mut e, json!({"name": "Vox", "format": "mono"}));
        let keys = new(&mut e, json!({"name": "Keys", "kind": "instrument", "format": "stereo"}));
        e.execute("mix.record_arm", &json!({"tracks": [keys.0], "value": true})).unwrap();
        let audio = take_folder(&root, &e.session().name, None);
        std::fs::create_dir_all(&audio).unwrap();
        let plan = |name: &str, frames: usize| {
            let path = audio.join(name);
            std::fs::write(&path, [take_header(1, 48_000, frames as u64).unwrap(), vec![0; frames * 4]].concat()).unwrap();
            Recording { start: 0, pass: None, punch: None, rate: 48_000, takes: vec![Take { track: vox, path, channels: 1 }], placed: Vec::new() }
        };
        let first = plan("Vox_01.wav", 240);
        crate::io::place_recording(&mut e, &first, vec![(vox, first.takes[0].path.clone())]);
        let w = Autosaver::new(root.clone());
        w.write(e.session_arc(), None, Some(plan("Vox_02.wav", 480)));
        let inputs = crate::io::midi_record_inputs(&e);
        w.begin_midi(MidiRecording { start: 0, punch: None, looped: None, devices: vec!["Keys".into()], inputs });
        w.midi_played(vec![MidiTakeEvent { at: 100, device: 0, status: 0x90, data1: 60, data2: 100 }], 480);
        drop(w);
        let mut r = Engine::default();
        recover(&mut r, &leftovers(&root)[0]).unwrap();
        let lengths = |r: &Engine, t| r.session().track(t).unwrap().clips().iter().map(|c| c.length).collect::<Vec<_>>();
        assert_eq!((lengths(&r, vox), lengths(&r, keys)), (vec![480], vec![480]));
        r.execute("edit.undo", &json!({})).unwrap();
        assert_eq!((lengths(&r, vox), lengths(&r, keys)), (vec![240], vec![]), "after one Undo");
    }

    /// Another program may hold a file of it open (on Windows), or its folder may be read-only.
    #[cfg(any(unix, windows))]
    #[test]
    fn a_discard_that_could_not_delete_everything_is_finished_by_a_later_cleanup() {
        let root = folder("autosave-half-discarded");
        let mut e = Engine::default();
        record(&mut e, 0.5);
        let mut a = Autosave::create(&root, "Song").unwrap();
        a.write(e.session(), None, None).unwrap();
        let held = a.dir.join("Held");
        std::fs::create_dir(&held).unwrap();
        let file = held.join("take.wav");
        std::fs::write(&file, "audio").unwrap();
        #[cfg(windows)]
        let block = {
            use std::os::windows::fs::OpenOptionsExt as _;
            std::fs::OpenOptions::new().read(true).share_mode(0).open(&file).unwrap()
        };
        #[cfg(unix)]
        let mode = |bits| std::fs::set_permissions(&held, std::os::unix::fs::PermissionsExt::from_mode(bits)).unwrap();
        #[cfg(unix)]
        {
            mode(0o500);
            if std::fs::write(held.join("try"), "").is_ok() {
                // The administrator may delete anything.
                std::fs::remove_dir_all(&root).unwrap();
                return;
            }
        }
        drop(a);
        let left = leftovers(&root);
        assert!(!discard(&left[0]));
        assert!(file.exists());
        assert!(leftovers(&root).is_empty(), "discarded work is not offered again");
        assert!(file.exists());
        #[cfg(windows)]
        drop(block);
        #[cfg(unix)]
        mode(0o700);
        sweep(&root);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A recovery that couldn't load the audio of an autosave keeps it, even when the lock file
    /// can't be removed and the project, saved again, is newer than the autosave.
    #[test]
    fn audio_a_recovery_could_not_load_is_kept_when_the_lock_file_stays() {
        let dir = Gone(folder("autosave-kept"));
        let (root, path) = (dir.0.join("Autosave"), dir.0.join("Song.scraft"));
        std::fs::create_dir_all(&dir.0).unwrap();
        let mut e = Engine::default();
        crate::io::save_session(&mut e, &path.to_string_lossy()).unwrap();
        backdate(&path);
        record(&mut e, 0.5);
        let mut a = Autosave::create(&root, "Song").unwrap();
        a.write(e.session(), e.path.as_deref(), None).unwrap();
        drop(a);
        let left = leftovers(&root).remove(0);
        let take = std::fs::read_dir(left.dir.join("Audio Files")).unwrap().next().unwrap().unwrap().path();
        std::fs::write(&take, b"damaged").unwrap();
        let mut r = Engine::default();
        assert_eq!(recover(&mut r, &left).unwrap().len(), 1);
        retire(claim(&left).unwrap(), r.session()).unwrap();
        std::fs::write(left.dir.join(LOCK), b"").unwrap();
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(left.saved + Duration::from_secs(2)).unwrap();
        assert!(leftovers(&root).is_empty(), "not offered again");
        assert!(take.exists());
    }

    /// A folder in the autosave root that is only a link to another one is no autosave: what the link
    /// leads to is neither offered nor deleted, however much it looks like one.
    #[cfg(any(unix, windows))]
    #[test]
    fn a_link_to_a_folder_is_never_offered_or_cleared() {
        let dir = Gone(folder("autosave-link"));
        let (root, elsewhere) = (dir.0.join("Autosave"), dir.0.join("Elsewhere"));
        std::fs::create_dir_all(&root).unwrap();
        let mut e = Engine::default();
        record(&mut e, 0.5);
        let mut a = Autosave::create(&elsewhere, "Song").unwrap();
        a.write(e.session(), None, None).unwrap();
        drop(a);
        let real = leftovers(&elsewhere).remove(0);
        let link = root.join("Song 1");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real.dir, &link).unwrap();
        #[cfg(windows)]
        if std::os::windows::fs::symlink_dir(&real.dir, &link).is_err() {
            return; // (Windows lets only administrators and developer mode make links)
        }
        let linked = Leftover { dir: link, ..real.clone() };
        let files = || std::fs::read_dir(real.dir.join("Audio Files")).map_or(0, Iterator::count);
        let before = files();
        assert!(before > 0);
        let _ = discard(&linked);
        assert_eq!(files(), before, "the other folder keeps its files");
        assert!(leftovers(&root).is_empty(), "not offered");
        assert!(claim(&linked).is_err());
        // Without its session it is an autosave to clean up.
        std::fs::remove_file(real.dir.join(SESSION)).unwrap();
        leftovers(&root);
        assert_eq!(files(), before, "the other folder keeps its files");
    }

    /// When nothing can be written to the kept folder, the caller hears about it.
    #[cfg(unix)]
    #[test]
    fn a_kept_folder_that_could_not_be_marked_is_reported() {
        for blocked in [false, true] {
            let root = Gone(folder("autosave-unmarked"));
            let mut e = Engine::default();
            record(&mut e, 0.5);
            let mut a = Autosave::create(&root.0, "Song").unwrap();
            a.write(e.session(), None, None).unwrap();
            drop(a);
            let left = leftovers(&root.0).remove(0);
            let mut s = e.session().clone();
            s.pool = Default::default();
            s.sources[0].path = "Take 1.wav".into();
            std::fs::write(left.dir.join("Audio Files/Take 1.wav"), b"damaged").unwrap();
            let held = claim(&left).unwrap();
            if blocked {
                // Stand-ins for a drive that takes no more changes: neither can be written or removed.
                std::os::unix::fs::symlink(root.0.join("missing/file"), left.dir.join(KEPT)).unwrap();
                std::fs::remove_file(left.dir.join(LOCK)).unwrap();
                std::fs::create_dir_all(left.dir.join(LOCK).join("busy")).unwrap();
            }
            assert_eq!(retire(held, &s), if blocked { Err(left.dir.clone()) } else { Ok(()) });
        }
    }

    /// Two windows list the same work. Only one recovers it, whether it is still at it, deleted the
    /// folder, or kept it for audio it couldn't load.
    #[test]
    fn work_two_windows_list_is_recovered_once() {
        for damaged in [false, true] {
            let root = Gone(folder("autosave-once"));
            let mut e = Engine::default();
            record(&mut e, 0.5);
            let mut a = Autosave::create(&root.0, "Song").unwrap();
            a.write(e.session(), None, None).unwrap();
            drop(a);
            let (left, stale) = (leftovers(&root.0).remove(0), leftovers(&root.0).remove(0));
            if damaged {
                let take = std::fs::read_dir(left.dir.join("Audio Files")).unwrap().next().unwrap().unwrap().path();
                std::fs::write(&take, b"damaged").unwrap();
            }
            let held = claim(&left).unwrap();
            assert!(claim(&stale).is_err() && leftovers(&root.0).is_empty());
            assert!(!discard(&stale) && !was_kept(&stale));
            let mut r = Engine::default();
            assert_eq!(recover_with_status(&mut r, &left, &held).unwrap().0.len(), usize::from(damaged));
            retire(held, r.session()).unwrap();
            assert_eq!(left.dir.exists(), damaged);
            assert!(claim(&stale).is_err());
            let mut second = Engine::default();
            second.execute("track.new", &json!({"name": "Mine"})).unwrap();
            assert!(recover(&mut second, &stale).is_err());
            assert!(second.session().track_by_name("Mine").is_some(), "the open session stays");
            assert!(!discard(&stale));
            assert_eq!(was_kept(&stale), damaged);
            assert_eq!(left.dir.exists(), damaged);
        }
    }

    /// An autosave written on one system can be recovered on another, from a portable drive.
    #[test]
    fn audio_named_with_either_folder_separator_is_kept() {
        for path in [r"E:\Portable\Autosave\Song 1\Audio Files\Take 1.wav", "/Volumes/Portable/Autosave/Song 1/Audio Files/Take 1.wav"] {
            let root = Gone(folder("autosave-kept-separators"));
            let mut e = Engine::default();
            record(&mut e, 0.5);
            let mut a = Autosave::create(&root.0, "Song").unwrap();
            a.write(e.session(), None, None).unwrap();
            drop(a);
            let left = leftovers(&root.0).remove(0);
            let take = left.dir.join("Audio Files/Take 1.wav");
            std::fs::write(&take, b"damaged").unwrap();
            let mut s = e.session().clone();
            s.pool = Default::default();
            s.sources[0].path = path.into();
            retire(claim(&left).unwrap(), &s).unwrap();
            assert!(take.exists(), "{path}");
        }
    }

    /// A take recorded after that Undo is a file in the new folder, and one of the same name is in the old one.
    #[test]
    fn a_take_recorded_after_the_undo_stays_itself() {
        let dir = Gone(folder("autosave-undone-then-recorded"));
        let mut e = Engine::default();
        record(&mut e, 0.5);
        let first = dir.0.join("First/Song.scraft");
        crate::io::save_session(&mut e, &first.to_string_lossy()).unwrap();
        let before = e.session_arc();
        e.session_mut().comments = "an edit".into();
        e.push_undo("Edit", before);
        let second = dir.0.join("Second/Song.scraft");
        crate::io::save_session(&mut e, &second.to_string_lossy()).unwrap();
        backdate(&second);
        e.undo();
        // The take, as Stop places it: its full path in the new folder.
        let wav = |level: f32| {
            let audio = AudioBuffer { sample_rate: 48_000, channels: vec![vec![level; 4_800]] };
            craft_audio::encode(&audio, &EncodeOptions::new(craft_audio::EncodeFormat::Wav).with_bit_depth(BitDepth::Float32)).unwrap()
        };
        std::fs::write(dir.0.join("First/Audio Files/Vox_01.wav"), wav(0.75)).unwrap();
        let take = dir.0.join("Second/Audio Files/Vox_01.wav");
        std::fs::write(&take, wav(-0.25)).unwrap();
        record(&mut e, -0.25);
        let src = &mut e.session_mut().sources[1];
        (src.path, src.unsaved) = (take.to_string_lossy().into_owned(), false);

        for round in 0..3 {
            let root = dir.0.join(format!("Autosave {round}"));
            let mut a = Autosave::create(&root, "Song").unwrap();
            a.write(e.session(), e.path.as_deref(), None).unwrap();
            drop(a);
            let mut r = Engine::default();
            assert_eq!(recover(&mut r, &leftovers(&root)[0]).unwrap(), Vec::<String>::new());
            assert_eq!(levels(&r), [0.5, -0.25], "recovery {round}");
            e = r;
        }
    }

    #[test]
    fn an_origin_only_touched_is_offered_and_one_saved_since_is_not() {
        let dir = Gone(folder("autosave-touched-or-saved"));
        let path = dir.0.join("Song.scraft");
        let root = dir.0.join("Autosave");
        std::fs::create_dir_all(&dir.0).unwrap();
        let mut e = Engine::default();
        record(&mut e, 0.5);
        crate::io::save_session(&mut e, &path.to_string_lossy()).unwrap();
        let mut a = Autosave::create(&root, "Song").unwrap();
        record(&mut e, -0.25);
        a.write(e.session(), e.path.as_deref(), None).unwrap();
        backdate(&a.dir.join(SESSION));
        let recorded = a.dir.join(ORIGIN_LEN);
        drop(a);
        // A sync tool only moved the file's time.
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(SystemTime::now()).unwrap();
        assert_eq!(leftovers(&root).len(), 1, "only the time of the session file moved");
        // Without the length nothing says that the file was saved since.
        let len = std::fs::read(&recorded).unwrap();
        std::fs::remove_file(&recorded).unwrap();
        assert_eq!(leftovers(&root).len(), 1, "the length isn't known");
        std::fs::write(&recorded, len).unwrap();
        // Now what was autosaved is saved. Only the view moved in between.
        let edit = &mut e.session_mut().edit;
        (edit.selection, edit.zoom.scroll) = (soundcraft_time::Range::new(100, 200), edit.zoom.scroll + 4_800);
        crate::io::save_session(&mut e, &path.to_string_lossy()).unwrap();
        assert!(leftovers(&root).is_empty(), "the session file was saved since");
    }

    /// Another copy saved the same session after this one's last autosave, and then this one crashed.
    #[test]
    fn work_another_copy_did_not_save_is_offered() {
        // The other copy did something else, or a take of its own that only sounds different.
        for own_take in [false, true] {
            let dir = Gone(folder("autosave-saved-by-another"));
            let path = dir.0.join("Song/Song.scraft");
            let root = dir.0.join("Autosave");
            let mut e = Engine::default();
            record(&mut e, 0.5);
            crate::io::save_session(&mut e, &path.to_string_lossy()).unwrap();
            let mut other = Engine::default();
            open_session(&mut other, &path).unwrap();
            record(&mut e, -0.25);
            let mut a = Autosave::create(&root, "Song").unwrap();
            a.write(e.session(), e.path.as_deref(), None).unwrap();
            backdate(&a.dir.join(SESSION));
            drop(a);
            if own_take {
                record(&mut other, 0.75);
            } else {
                other.execute("track.new", &json!({"count": 1, "format": "mono"})).unwrap();
            }
            crate::io::save_session(&mut other, &path.to_string_lossy()).unwrap();
            let theirs = std::fs::read(&path).unwrap();
            let left = leftovers(&root);
            assert_eq!(left.len(), 1, "own take: {own_take}");
            let mut r = Engine::default();
            recover(&mut r, &left[0]).unwrap();
            assert_eq!(levels(&r), [0.5, -0.25]);
            assert!(r.execute("session.save", &json!({})).is_err(), "Save asks where");
            assert_eq!(std::fs::read(&path).unwrap(), theirs);
        }
    }
}
