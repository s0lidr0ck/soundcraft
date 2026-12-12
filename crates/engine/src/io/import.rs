use super::render::sanitize_name;
use super::{
    Arc, AudioBuffer, ChannelFormat, Clip, Engine, EngineError, FileFormat, OsStr, Path, PathBuf, Result, Samples, Session, Source, SourceAudio,
    SourceId, TrackId, TrackKind, Value, file_found, file_key, json, read_file, stored_path,
};

/// Largest import we accept (samples per channel × channels), ~4 GiB of f32.
pub(crate) const MAX_IMPORT_SAMPLES: usize = 1 << 30;

#[cfg(test)]
thread_local! {
    static TEST_IMPORT_LIMIT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// The most samples an import may decode into memory: [`MAX_IMPORT_SAMPLES`], or less in a test.
fn import_limit() -> usize {
    #[cfg(test)]
    if let Some(n) = TEST_IMPORT_LIMIT.with(std::cell::Cell::get) {
        return n;
    }
    MAX_IMPORT_SAMPLES
}

/// Lowers this thread's [`import_limit`] until dropped, so a test can import a "long" file of a few seconds.
#[cfg(test)]
pub(crate) struct ImportLimit;

#[cfg(test)]
impl ImportLimit {
    pub(crate) fn set(samples: usize) -> ImportLimit {
        TEST_IMPORT_LIMIT.with(|l| l.set(Some(samples)));
        ImportLimit
    }
}

#[cfg(test)]
impl Drop for ImportLimit {
    fn drop(&mut self) {
        TEST_IMPORT_LIMIT.with(|l| l.set(None));
    }
}

/// The most a file's audio may grow when converted to the session rate. Sessions run at 8 kHz to
/// 768 kHz (96×); past this a file is lying about its rate, and converting a few kilobytes would
/// otherwise allocate and filter hundreds of megabytes.
const MAX_RATE_EXPANSION: u32 = 128;

/// Why [`at_rate`] refused a conversion.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RateError {
    /// The converted audio would hold more samples than the limit.
    TooLarge,
    /// The file's rate is so far below the session's that converting would grow it past [`MAX_RATE_EXPANSION`].
    Ratio { from: u32, to: u32 },
}

impl RateError {
    /// The refusal as a sentence: `size` says what a size refusal means to the caller.
    pub(crate) fn message(&self, size: &str) -> String {
        match self {
            RateError::TooLarge => size.to_string(),
            RateError::Ratio { from, to } => {
                format!("its {from} Hz sample rate is too low to convert to the session's {to} Hz (at most {MAX_RATE_EXPANSION}-fold)")
            }
        }
    }
}

/// `buf` converted to `rate`, unless it would then hold more than `limit` samples, or grow more
/// than [`MAX_RATE_EXPANSION`]-fold: a file with a tiny sample rate grows by orders of magnitude.
pub(crate) fn at_rate(mut buf: AudioBuffer, rate: u32, limit: usize) -> std::result::Result<AudioBuffer, RateError> {
    let from = buf.sample_rate.max(1);
    // widened integers: dividing first would truncate 128.86-fold down to 128
    if u64::from(rate) > u64::from(from) * u64::from(MAX_RATE_EXPANSION) {
        return Err(RateError::Ratio { from, to: rate });
    }
    if buf.frames() as f64 * buf.num_channels() as f64 * f64::from(rate) / f64::from(from) > limit as f64 {
        return Err(RateError::TooLarge);
    }
    if from != rate {
        buf.channels = soundcraft_dsp::offline::resample(&buf.channels, from, rate);
        buf.sample_rate = rate;
    }
    Ok(buf)
}

/// A relative `Audio Files/` path no other source in `s` already uses.
fn unique_audio_rel(s: &Session, stem: &str) -> String {
    let stem = sanitize_name(stem);
    let (plain, prefix) = (format!("Audio Files/{stem}.wav"), format!("Audio Files/{stem}-"));
    let used: std::collections::HashSet<u64> = s
        .sources
        .iter()
        .filter_map(|src| {
            if src.path == plain {
                return Some(1);
            }
            let n = src.path.strip_prefix(&prefix)?.strip_suffix(".wav")?;
            n.parse().ok().filter(|i: &u64| *i > 1 && i.to_string() == n)
        })
        .collect();
    match (1..).find(|i| !used.contains(i)) {
        Some(n) if n > 1 => format!("{prefix}{n}.wav"),
        _ => plain,
    }
}

/// Register decoded audio as a new source. Resamples to the session rate if needed.
pub fn add_source(s: &mut Session, name: &str, mut buf: AudioBuffer, path: Option<&str>, format: FileFormat) -> SourceId {
    let sr = s.sample_rate.hz();
    if buf.sample_rate != sr && buf.sample_rate > 0 {
        buf.channels = soundcraft_dsp::offline::resample(&buf.channels, buf.sample_rate, sr);
        buf.sample_rate = sr;
    }
    add_source_audio(s, name, Arc::new(SourceAudio::new(buf)), path, format)
}

/// Register audio already at the session rate, with its peaks built, as a new source.
fn add_source_audio(s: &mut Session, name: &str, audio: Arc<SourceAudio>, path: Option<&str>, format: FileFormat) -> SourceId {
    let id = SourceId(s.alloc());
    let stem = Path::new(name).file_stem().and_then(OsStr::to_str).unwrap_or(name).to_string();
    let stored = match path {
        Some(p) => p.to_string(),
        None => unique_audio_rel(s, &stem),
    };
    s.sources.push(Source {
        id,
        name: stem.clone(),
        path: stored,
        channels: audio.buffer.num_channels(),
        // (a file played from disk holds no samples in memory: its length comes from the file)
        frames: soundcraft_mix::source_frames(&audio) as u64,
        sample_rate: s.sample_rate.hz(),
        format,
        media_identity: None,
        original_media_identity: None,
        reference: Default::default(),
        time_reference: 0,
        unsaved: true,
    });
    s.pool.insert(id, audio);
    id
}

/// A BWF time stamp (samples at the file's rate) at the session's rate, as the audio is resampled.
fn stamp_at_rate(stamp: u64, file_rate: u32, session_rate: u32) -> u64 {
    if file_rate == 0 || file_rate == session_rate {
        return stamp;
    }
    let (from, to) = (u128::from(file_rate), u128::from(session_rate));
    u64::try_from((u128::from(stamp) * to + from / 2) / from).unwrap_or(u64::MAX)
}

/// An audio file decoded, resampled to a session rate and given its waveform peaks: everything an
/// import costs except placing the clip. Making one needs no engine, so the app makes it on a
/// worker thread ([`decode_import`]) and hands it over with [`Engine::offer_import`] before it
/// runs `file.import_audio`, which then only places the clip (issue #597).
#[derive(Debug, Clone)]
pub struct DecodedImport {
    pub(crate) key: PathBuf,
    pub(crate) rate: u32,
    info: craft_audio::AudioInfo,
    pub(crate) audio: Arc<SourceAudio>,
    /// The file the audio was converted into when it was too long to hold in memory
    /// ([`LargeImport`]); the source plays that file from disk.
    converted: Option<PathBuf>,
}

impl DecodedImport {
    /// Frames at the session rate it was decoded for.
    pub fn frames(&self) -> usize {
        soundcraft_mix::source_frames(&self.audio)
    }
}

/// Where an import too long to hold in memory is converted to (issue #675): a WAV file in a
/// session's `Audio Files` folder, written a block at a time and then played from disk, as a long
/// take is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LargeImport {
    /// The folder the file is written into.
    pub dir: PathBuf,
    /// The sample format it is written in: the session's bit depth.
    pub bit_depth: craft_audio::BitDepth,
    /// The folder holds a never-saved session's media, which is unsaved work: it is made
    /// owner-only, as the autosaves and takes are.
    pub owner_only: bool,
}

impl LargeImport {
    /// The `Audio Files` folder of `e`'s session, at its bit depth. A session never saved has no
    /// folder of its own: it uses `unsaved_dir` (the folder the app records such a session's takes
    /// into), and with none there is nowhere to convert to.
    pub fn for_session(e: &Engine, unsaved_dir: Option<&Path>) -> Option<LargeImport> {
        let (dir, owner_only) = match e.path.as_deref().and_then(|p| Path::new(p).parent()) {
            Some(d) => (d.to_path_buf(), false),
            None => (unsaved_dir?.to_path_buf(), true),
        };
        let bit_depth = match e.session().bit_depth {
            soundcraft_model::BitDepthSetting::Int16 => craft_audio::BitDepth::Int16,
            soundcraft_model::BitDepthSetting::Int24 => craft_audio::BitDepth::Int24,
            soundcraft_model::BitDepthSetting::Float32 => craft_audio::BitDepth::Float32,
        };
        Some(LargeImport { dir: dir.join("Audio Files"), bit_depth, owner_only })
    }
}

/// Reads and decodes the audio file at `path` for a session at `rate`. Thread-safe and slow (the
/// whole file is read, decoded, resampled and given peaks): run it off the UI thread. A file too
/// long to hold in memory is refused; [`decode_import_into`] converts one instead.
pub fn decode_import(path: &str, rate: u32) -> Result<DecodedImport> {
    decode_import_into(path, rate, None)
}

/// [`decode_import`], except that a file whose audio would not fit in memory at `rate` is decoded
/// a block at a time into a WAV file in `large`'s folder, and played from there. Short files are
/// decoded into memory exactly as [`decode_import`] does.
pub fn decode_import_into(path: &str, rate: u32, large: Option<&LargeImport>) -> Result<DecodedImport> {
    let name = Path::new(path).file_name().and_then(OsStr::to_str).unwrap_or("Audio");
    let key = file_key(Path::new(path));
    if let Some(large) = large
        && too_long_to_hold(Path::new(path), rate)
    {
        let (info, audio, file) = convert_large(Path::new(path), name, rate, large)?;
        return Ok(DecodedImport { key, rate, info, audio, converted: Some(file) });
    }
    let bytes = read_file(path)?;
    match (decode_in_memory(name, &bytes, rate), large) {
        (Ok((info, audio)), _) => Ok(DecodedImport { key, rate, info, audio, converted: None }),
        // Its length was not known before decoding: convert it after all.
        (Err(Decoded::TooLarge(_)), Some(large)) => {
            drop(bytes);
            let (info, audio, file) = convert_large(Path::new(path), name, rate, large)?;
            Ok(DecodedImport { key, rate, info, audio, converted: Some(file) })
        }
        (Err(e), _) => Err(e.into()),
    }
}

/// Why an in-memory decode failed: the audio is longer than [`import_limit`], or anything else.
enum Decoded {
    TooLarge(String),
    Failed(EngineError),
}

impl From<Decoded> for EngineError {
    fn from(d: Decoded) -> EngineError {
        match d {
            Decoded::TooLarge(why) => EngineError::Io(why),
            Decoded::Failed(e) => e,
        }
    }
}

fn decode_import_bytes(name: &str, bytes: &[u8], rate: u32) -> Result<(craft_audio::AudioInfo, Arc<SourceAudio>)> {
    decode_in_memory(name, bytes, rate).map_err(EngineError::from)
}

fn decode_in_memory(name: &str, bytes: &[u8], rate: u32) -> std::result::Result<(craft_audio::AudioInfo, Arc<SourceAudio>), Decoded> {
    let ext = Path::new(name).extension().and_then(OsStr::to_str).map(str::to_ascii_lowercase);
    let limit = import_limit();
    let opts = craft_audio::DecodeOptions::default().with_max_samples(limit as u64);
    let (info, buf) = craft_audio::decode_with(bytes, ext.as_deref(), &opts).map_err(|err| match err {
        craft_audio::AudioError::TooLarge(_) => Decoded::TooLarge(format!("{name}: {err}")),
        _ => Decoded::Failed(EngineError::Io(format!("{name}: {err}"))),
    })?;
    let buf = at_rate(buf, rate, limit).map_err(|e| {
        let why = format!("{name}: {}", e.message("file is too large to import"));
        if e == RateError::TooLarge { Decoded::TooLarge(why) } else { Decoded::Failed(EngineError::Io(why)) }
    })?;
    if buf.frames() == 0 {
        return Err(Decoded::Failed(EngineError::Io(format!("{name}: no audio"))));
    }
    Ok((info, Arc::new(SourceAudio::new(buf))))
}

/// The browser has no files to convert into: imports there decode into memory, as before.
#[cfg(target_arch = "wasm32")]
fn too_long_to_hold(_: &Path, _: u32) -> bool {
    false
}

#[cfg(target_arch = "wasm32")]
fn convert_large(_: &Path, name: &str, _: u32, _: &LargeImport) -> Result<(craft_audio::AudioInfo, Arc<SourceAudio>, PathBuf)> {
    Err(EngineError::Io(format!("{name}: file is too large to import in the browser")))
}

/// Whether the file at `path` says, before any decoding, that its audio at `rate` holds more
/// samples than an import may decode into memory. A file whose length is not known says no.
#[cfg(not(target_arch = "wasm32"))]
fn too_long_to_hold(path: &Path, rate: u32) -> bool {
    let Ok(file) = super::open_read(path) else { return false };
    let ext = path.extension().and_then(OsStr::to_str).map(str::to_ascii_lowercase);
    let Ok(dec) = craft_audio::Decoder::open(Arc::new(file), ext.as_deref(), &craft_audio::DecodeOptions::default()) else { return false };
    let info = dec.info();
    if !dec.length_known() || info.sample_rate == 0 {
        return false;
    }
    let samples = info.frames as f64 * f64::from(info.channels.max(1)) * f64::from(rate) / f64::from(info.sample_rate);
    samples > import_limit() as f64
}

/// A new file in `dir` named after `stem`, never one that exists already.
#[cfg(not(target_arch = "wasm32"))]
fn new_wav(dir: &Path, stem: &str) -> Result<(PathBuf, super::OpenFile)> {
    let stem = sanitize_name(stem);
    for n in 1..=10_000u32 {
        let path = if n == 1 { dir.join(format!("{stem}.wav")) } else { dir.join(format!("{stem}-{n}.wav")) };
        if let Some(f) = super::create_new_file(&path)? {
            return Ok((path, f));
        }
    }
    Err(EngineError::Io(format!("{}: too many files named {stem}", dir.display())))
}

/// Decodes the file at `path` a block at a time, converts it to `rate` and writes it as a WAV
/// file in `large.dir`, never holding more than a few blocks of it; then opens that file to play
/// from disk. A failure removes the part written.
#[cfg(not(target_arch = "wasm32"))]
fn convert_large(path: &Path, name: &str, rate: u32, large: &LargeImport) -> Result<(craft_audio::AudioInfo, Arc<SourceAudio>, PathBuf)> {
    use std::io::Write;
    let io = |e: String| EngineError::Io(format!("{name}: {e}"));
    let file = super::open_read(path)?;
    let ext = path.extension().and_then(OsStr::to_str).map(str::to_ascii_lowercase);
    let mut dec =
        craft_audio::Decoder::open(Arc::new(file), ext.as_deref(), &craft_audio::DecodeOptions::default()).map_err(|e| io(e.to_string()))?;
    let info = dec.info().clone();
    let channels = usize::from(info.channels);
    if channels == 0 || info.sample_rate == 0 {
        return Err(io("no audio".into()));
    }
    if u64::from(rate) > u64::from(info.sample_rate) * u64::from(MAX_RATE_EXPANSION) {
        return Err(io(RateError::Ratio { from: info.sample_rate, to: rate }.message("")));
    }
    if large.owner_only {
        super::make_private_dir(&large.dir)?
    } else {
        super::make_dir(&large.dir)?
    }
    let stem = Path::new(name).file_stem().and_then(OsStr::to_str).unwrap_or(name);
    let (out, f) = new_wav(&large.dir, stem)?;
    let written = (|| -> std::result::Result<u64, String> {
        let opts = craft_audio::EncodeOptions::new(craft_audio::EncodeFormat::Wav).with_bit_depth(large.bit_depth).with_dither(false);
        let mut enc = craft_audio::FileEncoder::new(std::io::BufWriter::new(f), &opts, rate, info.channels).map_err(|e| e.to_string())?;
        let mut rs = soundcraft_dsp::offline::StreamResampler::new(channels, info.sample_rate, rate);
        let mut frames = 0u64;
        let mut put =
            |enc: &mut craft_audio::FileEncoder<std::io::BufWriter<super::OpenFile>>, block: Vec<Vec<f32>>| -> std::result::Result<(), String> {
                let n = block.first().map_or(0, Vec::len);
                if n > 0 {
                    enc.write(&block, n).map_err(|e| e.to_string())?;
                    frames = frames.saturating_add(n as u64);
                }
                Ok(())
            };
        while let Some(b) = dec.next_block().map_err(|e| e.to_string())? {
            // A block with another channel count is concealed as silence, as a whole-file decode does.
            let block = if b.channels.len() == channels { b.channels } else { vec![vec![0.0; b.frames()]; channels] };
            put(&mut enc, rs.push(&block))?;
        }
        put(&mut enc, rs.finish())?;
        let mut w = enc.finish().map_err(|e| e.to_string())?;
        w.flush().map_err(|e| e.to_string())?;
        w.get_ref().sync_all().map_err(|e| e.to_string())?;
        Ok(frames)
    })();
    let opened = match written {
        Ok(0) => Err("no audio".to_string()),
        Ok(_) => {
            soundcraft_mix::open_streamed(&out, rate, 0).and_then(|a| a.ok_or_else(|| "the converted file cannot be played from disk".to_string()))
        }
        Err(e) => Err(e),
    };
    match opened {
        Ok(audio) => Ok((info, audio, out)),
        Err(e) => {
            super::remove_written(&out);
            Err(io(e))
        }
    }
}

/// Decode and place an audio file. With no target track, a new track of matching width is made.
pub fn import_audio_bytes(e: &mut Engine, name: &str, bytes: &[u8], path: Option<&str>, target: Option<TrackId>, at: Samples) -> Result<Value> {
    let (info, audio) = decode_import_bytes(name, bytes, e.session().sample_rate.hz())?;
    place_import(e, name, &info, audio, path, target, at)
}

/// Place audio from [`decode_import`] (made for this session's rate) as `import_audio_bytes` does.
/// Audio converted to a file ([`LargeImport`]) plays from that file, which is the session's own:
/// its source names it, as a WAV file saving does not have to write again.
pub(crate) fn place_decoded(e: &mut Engine, name: &str, d: DecodedImport, path: Option<&str>, target: Option<TrackId>, at: Samples) -> Result<Value> {
    let Some(file) = d.converted else { return place_import(e, name, &d.info, d.audio, path, target, at) };
    let r = match place_import(e, name, &d.info, d.audio, Some(&file.to_string_lossy()), target, at) {
        Ok(r) => r,
        // Nothing plays the file: don't leave it in the session's folder.
        Err(err) => {
            super::remove_written(&file);
            return Err(err);
        }
    };
    if let Some(src) = r.get("source").and_then(Value::as_u64).and_then(|id| e.session_mut().sources.iter_mut().find(|x| x.id.0 == id)) {
        src.format = FileFormat::Wav;
        src.unsaved = false;
    }
    Ok(r)
}

fn place_import(
    e: &mut Engine,
    name: &str,
    info: &craft_audio::AudioInfo,
    audio: Arc<SourceAudio>,
    path: Option<&str>,
    target: Option<TrackId>,
    at: Samples,
) -> Result<Value> {
    let channels = audio.buffer.channels.len();
    let file_rate = info.sample_rate;
    let s = e.session_mut();
    let session_rate = s.sample_rate.hz();
    // An explicit non-audio target cannot play the clip: refuse it before registering
    // the source, like `clip.place_source` does.
    if let Some(t) = target
        && !s.track(t).is_some_and(|tr| tr.kind == TrackKind::Audio)
    {
        return Err(EngineError::BadParams("file.import_audio".into(), "audio files go on audio tracks".into()));
    }
    let src = add_source_audio(s, name, audio, path, FileFormat::of(info));
    if let (Some(bwf), Some(sx)) = (info.bwf.as_ref(), s.sources.last_mut()) {
        sx.time_reference = stamp_at_rate(bwf.time_reference, file_rate, session_rate);
    }
    let frames = s.source(src).map_or(0, |x| i64::try_from(x.frames).unwrap_or(0));
    let track = match target {
        Some(t) => t,
        None => {
            let stem = Path::new(name).file_stem().and_then(OsStr::to_str).unwrap_or("Audio").to_string();
            let t = s.add_track(TrackKind::Audio, ChannelFormat::for_channels(channels), Some(&stem));
            crate::no_input::assign_first_input(s, t)
        }
    };
    let cid = s.new_clip_id();
    let stem = s.source(src).map(|x| x.name.clone()).unwrap_or_default();
    crate::edit::place_clip(s, track, Clip::audio(cid, stem, src, 0, at, frames));
    Ok(json!({"track": track, "clip": cid, "source": src, "frames": frames, "channels": channels}))
}

/// Loads an audio file's bytes into an instrument track's Sampler as one undo step ("Load
/// Sampler Sample"): for files that have no path, such as one dropped into the browser. The same
/// checks as `mix.sampler_load`; not journaled, since the bytes can be large.
pub fn load_sampler_bytes(e: &mut Engine, track: TrackId, name: &str, bytes: &[u8]) -> Result<Value> {
    let before = e.session_arc();
    let r = crate::cmd::sampler::attach(e, track, name, bytes, None, Vec::new())?;
    e.push_undo("Load Sampler Sample", before);
    Ok(r)
}

/// Resolve each movie referenced by the session file `session` ([`stored_path`]): keep the
/// resolved path when its file exists, else look for a file of the same name next to the session
/// (moved projects) and relink. A movie whose stored path is refused, or resolves to a file that
/// is not there, and has no such copy is marked offline. Returns the movies still missing.
pub fn relink_videos(s: &mut Session, session: &Path) -> Vec<String> {
    let session_dir = session.parent().unwrap_or(Path::new(""));
    let mut missing = Vec::new();
    for v in &mut s.videos {
        v.offline = None;
        let p = stored_path(&v.path, session);
        // The UI opens `path` as it is: keep the checked path, not one relative to the working
        // directory.
        if let Ok(found) = &p
            && file_found(found)
        {
            v.path = found.to_string_lossy().into_owned();
            continue;
        }
        let name = Path::new(&v.path).file_name().map(PathBuf::from).unwrap_or_default();
        let near = [session_dir.join(&name), session_dir.join("Video Files").join(&name)]
            .into_iter()
            .find(|c| !name.as_os_str().is_empty() && file_found(c));
        match (near, p) {
            (Some(c), _) => v.path = c.to_string_lossy().into_owned(),
            // The movie is gone: mark it offline, so the Video track never opens the stored
            // string (which the working directory would resolve). The string itself is kept as
            // stored, so saving does not swap a path relative to the session for this folder's.
            (None, Ok(p)) => {
                missing.push(format!("{} (video)", p.display()));
                v.offline = Some("file not found".into());
            }
            (None, Err(why)) => {
                missing.push(format!("{} (video): {why}", v.path));
                v.offline = Some(why);
            }
        }
    }
    missing
}

#[cfg(test)]
mod rate_tests {
    use super::*;

    #[test]
    fn a_tiny_sample_rate_is_refused_before_it_is_converted() {
        let buf = |rate| AudioBuffer { sample_rate: rate, channels: vec![vec![0.5; 100]; 2] };
        assert!(at_rate(buf(1), 48_000, 1_000_000).is_err());
        let ok = at_rate(buf(8_000), 48_000, 1_000_000).unwrap();
        assert_eq!((ok.sample_rate, ok.frames()), (48_000, 600));
    }

    #[test]
    fn an_extreme_rate_expansion_is_refused_whatever_the_sample_budget() {
        let buf = |rate| AudioBuffer { sample_rate: rate, channels: vec![vec![0.5; 100]; 2] };
        // 100 frames at 300 Hz would fit the budget as 128 000 samples, but grow 640-fold.
        assert_eq!(at_rate(buf(300), 192_000, usize::MAX).unwrap_err(), RateError::Ratio { from: 300, to: 192_000 });
        assert!(at_rate(buf(1_500), 192_000, usize::MAX).is_ok(), "128-fold is the supported extreme");
        assert!(at_rate(buf(8_000), 768_000, usize::MAX).is_ok(), "the slowest file at the fastest session");
        // 128.86-fold: integer division would truncate it to 128 and let it through
        assert_eq!(at_rate(buf(1_490), 192_000, usize::MAX).unwrap_err(), RateError::Ratio { from: 1_490, to: 192_000 });
        // a short file that is only over the sample budget is a size refusal, not a rate one
        assert_eq!(at_rate(buf(48_000), 48_000, 10).unwrap_err(), RateError::TooLarge);
        assert!(RateError::Ratio { from: 300, to: 192_000 }.message("big").contains("300 Hz"));
    }
}
