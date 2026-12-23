//! Stereo tracks that an AAF stores as two joined mono channels. Both are imported as mono tracks first,
//! left then right. [`join`] makes one stereo track of them, whose clips play two-channel sources that
//! [`Joins::complete`] puts together from the mono ones once those are read.
use super::bad;
use crate::Result;
use soundcraft_model::{ChannelFormat, Clip, ClipContent, FileFormat, Session, Source, SourceAudio, SourceId, Track, TrackId};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// Where a channel of a joined source comes from: a mono source, after this many samples of silence.
type Channel = Option<(SourceId, i64)>;

/// A two-channel source to put together. A side that has no audio is silent.
struct Joined {
    id: SourceId,
    name: String,
    channels: [Channel; 2],
    frames: usize,
}

/// The sources that [`join`] gave to clips and that aren't in the session yet.
pub(super) struct Joins(Vec<Joined>);

/// What a stereo clip plays on its left and right: a source and the offset in it.
type Sides = [Option<(SourceId, i64)>; 2];

/// Makes one stereo track of each of these tracks and the one after it, its right channel. Where that
/// isn't possible the two stay mono, panned left and right, and a warning says so: recordings that stay
/// where they are, or that are missing, can't be joined, one clip can't have a level for each side, and the mono and joined
/// sources together have to fit in an import's memory. `held` is what a mono source takes of it: less
/// than its length when it plays from disk, and what is joined from it then does too.
pub(super) fn join(session: &mut Session, lefts: &[TrackId], held: impl Fn(&Source) -> Option<u64>, warnings: &mut Vec<String>) -> Joins {
    let mut joins: Vec<Joined> = Vec::new();
    let mut known: HashMap<([Option<SourceId>; 2], i64), (SourceId, [i64; 2])> = HashMap::new();
    // One with a location stays where it is, or isn't there.
    let here = |s: &&Source| s.channels == 1 && s.media_identity.is_none() && s.reference.location.is_none();
    let mono: HashMap<_, _> = session.sources.iter().filter(here).map(|s| (s.id, s.frames)).collect();
    let limit = crate::io::MAX_IMPORT_SAMPLES as u64;
    let on_disk: HashSet<_> = session.sources.iter().filter(|s| held(s).is_some_and(|n| n < s.frames)).map(|s| s.id).collect();
    // Without a total the import is over its limit, and is refused for that later.
    let mut samples = session.sources.iter().try_fold(0u64, |sum, s| sum.checked_add(held(s)?)).unwrap_or(limit);
    let mut apart = 0usize;
    for left in lefts {
        let Some(at) = session.tracks.iter().position(|t| t.id == *left).filter(|at| at + 1 < session.tracks.len()) else { continue };
        let right = session.tracks.remove(at + 1);
        let clips = matched(&session.tracks[at], &right, &mono).and_then(|clips| {
            let (new, clips) = sourced(session, clips, &mono, &known)?;
            let cost = |j: &Joined| match j.channels.iter().flatten().any(|(id, _)| on_disk.contains(id)) {
                true => super::disk_cost(j.frames as u64, 2),
                false => (j.frames as u64).checked_mul(2),
            };
            let total = new.iter().try_fold(samples, |sum, (_, j)| sum.checked_add(cost(j)?))?;
            samples = Some(total).filter(|n| *n <= limit)?;
            for (key, joined) in new {
                known.insert(key, (joined.id, joined.delays()));
                joins.push(joined);
            }
            Some(clips)
        });
        let track = &mut session.tracks[at];
        match clips {
            Some(clips) => {
                let mono = std::mem::replace(track, Track::new(track.id, &track.name, track.kind, ChannelFormat::Stereo, track.color));
                track.mixer.volume_db = mono.mixer.volume_db;
                track.automation = mono.automation;
                if let Some(playlist) = track.playlist_mut() {
                    playlist.clips = clips;
                }
            }
            None => {
                apart += 1;
                let mut right = right;
                right.name = format!("{}.R", track.name);
                right.mixer.pan = vec![1.0];
                track.name = format!("{}.L", track.name);
                track.mixer.pan = vec![-1.0];
                session.tracks.insert(at + 1, right);
            }
        }
    }
    if apart > 0 {
        warnings.push(format!(
            "Stereo tracks whose two channels can't be joined are imported as two mono tracks, panned left and right ({apart} occurrences)"
        ));
    }
    Joins(joins)
}

/// The clips of both tracks in order, each with what it plays on either side, or `None` when they
/// don't fit in one track.
fn matched(left: &Track, right: &Track, mono: &HashMap<SourceId, u64>) -> Option<Vec<(Clip, Sides)>> {
    let plays = |c: &Clip| match c.content {
        ClipContent::Audio { source, offset, .. } if mono.contains_key(&source) => Some((source, offset)),
        _ => None,
    };
    let (mut lefts, mut rights) = (left.clips().iter().peekable(), right.clips().iter().peekable());
    let mut out: Vec<(Clip, Sides)> = Vec::new();
    loop {
        let start = [lefts.peek(), rights.peek()].into_iter().flatten().map(|c| c.start).min();
        let Some(start) = start else { return Some(out) };
        let (clip, sides) = match (lefts.next_if(|c| c.start == start), rights.next_if(|c| c.start == start)) {
            (Some(l), Some(r)) => {
                let level = |c: &Clip| (c.muted, c.gain_db, c.gain_env.clone(), c.fade_in, c.fade_out.shape);
                // Only rounding at the end of a source makes one side a sample shorter.
                if level(l) != level(r) || l.length.abs_diff(r.length) > 1 || l.fade_out.len.abs_diff(r.fade_out.len) > 1 {
                    return None;
                }
                let mut clip = if l.length < r.length { r.clone() } else { l.clone() };
                clip.name = joined_name(&l.name, &r.name);
                (clip, [Some(plays(l)?), Some(plays(r)?)])
            }
            (Some(l), None) => (l.clone(), [Some(plays(l)?), None]),
            (None, Some(r)) => (r.clone(), [None, Some(plays(r)?)]),
            (None, None) => return None,
        };
        // Clips of a track overlap only while one fades into the other.
        if let Some((before, _)) = out.last()
            && clip.start < before.end()
            && (clip.start < before.end() - before.fade_out.len || clip.start + clip.fade_in.len < before.end())
        {
            return None;
        }
        out.push((clip, sides));
    }
}

/// Two mono sources, or one and silence, and how much later the right one is read.
type Key = ([Option<SourceId>; 2], i64);

/// Points the clips at their joined sources, and returns those that aren't `known` yet.
fn sourced(
    session: &mut Session,
    clips: Vec<(Clip, Sides)>,
    mono: &HashMap<SourceId, u64>,
    known: &HashMap<Key, (SourceId, [i64; 2])>,
) -> Option<(Vec<(Key, Joined)>, Vec<Clip>)> {
    let mut new: Vec<(Key, Joined)> = Vec::new();
    let mut found = HashMap::new();
    let mut out = Vec::with_capacity(clips.len());
    for (mut clip, sides) in clips {
        let offsets = sides.map(|s| s.map(|s| s.1));
        let late = if let [Some(l), Some(r)] = offsets { r.checked_sub(l)? } else { 0 };
        let key = (sides.map(|s| s.map(|s| s.0)), late);
        let (id, delays) = match known.get(&key).or_else(|| found.get(&key)) {
            Some(&known) => known,
            None => {
                // The side that is read later in its source has more before it, so the other one waits.
                let delays = [late.max(0), late.checked_neg()?.max(0)];
                let ends = sides.iter().zip(delays).filter_map(|(side, delay)| side.map(|(id, _)| (id, delay)));
                let ends = ends.map(|(id, delay)| mono.get(&id).and_then(|frames| i64::try_from(*frames).ok()?.checked_add(delay)));
                let frames = usize::try_from(ends.collect::<Option<Vec<_>>>()?.into_iter().max()?).ok()?;
                let id = SourceId(session.alloc());
                let name = |side: Option<SourceId>| side.and_then(|id| session.source(id)).map(|s| s.name.as_str());
                let name = match (name(key.0[0]), name(key.0[1])) {
                    (Some(l), Some(r)) => joined_name(l, r),
                    (l, r) => l.or(r)?.to_owned(),
                };
                let channels = [0, 1].map(|i| key.0[i].map(|id| (id, delays[i])));
                new.push((key, Joined { id, name, channels, frames }));
                found.insert(key, (id, delays));
                (id, delays)
            }
        };
        let at = offsets.iter().zip(delays).find_map(|(offset, delay)| offset.map(|o| o + delay))?;
        if let ClipContent::Audio { source, offset, .. } = &mut clip.content {
            (*source, *offset) = (id, at);
        }
        out.push(clip);
    }
    Some((new, out))
}

/// The name of a stereo file whose channels are in these two: `Keys.wav` for `Keys.L.wav` and
/// `Keys.R.wav`. Other names keep the left one.
fn joined_name(left: &str, right: &str) -> String {
    let alike = left.char_indices().zip(right.chars()).take_while(|((_, l), r)| l == r).last().map_or(0, |((at, c), _)| at + c.len_utf8());
    let side = |name: &str| name.get(alike..).and_then(|rest| Some((rest.chars().next()?, rest.get(1..)?.to_owned())));
    match (side(left), side(right)) {
        (Some((l, end)), Some((r, other))) if end == other && matches!((l, r), ('L', 'R') | ('l', 'r') | ('1', '2')) => {
            let stem = left[..alike].trim_end_matches(['.', '_', '-', ' ']);
            if stem.is_empty() || stem.len() == alike || !(end.is_empty() || end.starts_with('.')) { left.into() } else { format!("{stem}{end}") }
        }
        _ => left.into(),
    }
}

impl Joined {
    /// The two channels as one recording. It is made in memory when both are there; otherwise it plays
    /// from their files until a save writes it.
    fn audio(&self, session: &Session, rate: u32) -> Result<Arc<SourceAudio>> {
        let mut channels = Vec::with_capacity(2);
        for channel in self.channels {
            channels.push(match channel {
                Some((id, delay)) => {
                    let audio = session.pool.get(id).ok_or_else(|| bad("decoded media missing"))?;
                    let delay = usize::try_from(delay).map_err(|_| bad("decoded media has another length"))?;
                    if delay.checked_add(soundcraft_mix::source_frames(audio)).is_none_or(|end| end > self.frames) {
                        return Err(bad("decoded media has another length"));
                    }
                    Some((Arc::clone(audio), delay))
                }
                None => None,
            });
        }
        #[cfg(any(unix, windows))]
        if channels.iter().flatten().any(|(audio, _)| soundcraft_mix::streamed(audio).is_some()) {
            let channels = channels.into_iter().map(|c| c.map(|(audio, delay)| (audio, delay as u64))).collect();
            return soundcraft_mix::open_streamed_channels(rate, self.frames as u64, channels).map_err(|why| bad(format!("{}: {why}", self.name)));
        }
        let mut buffer = craft_audio::AudioBuffer::new(rate, 2, self.frames);
        for (out, channel) in buffer.channels.iter_mut().zip(channels) {
            let Some((audio, delay)) = channel else { continue };
            if let Some(read) = audio.buffer.channels.first() {
                out.iter_mut().skip(delay).zip(read).for_each(|(out, v)| *out = *v);
            }
        }
        Ok(Arc::new(SourceAudio::new(buffer)))
    }

    fn delays(&self) -> [i64; 2] {
        self.channels.map(|c| c.map_or(0, |c| c.1))
    }
}

impl Joins {
    /// Puts the joined sources together from the mono ones, which must be decoded, and lets go of
    /// those that no clip uses any more.
    pub(super) fn complete(self, session: &mut Session) -> Result<()> {
        let clips = session.tracks.iter().flat_map(|t| t.clips());
        let kept: HashSet<_> = clips.filter_map(|c| if let ClipContent::Audio { source, .. } = c.content { Some(source) } else { None }).collect();
        let mut uses: HashMap<SourceId, usize> = HashMap::new();
        for (id, _) in self.0.iter().flat_map(|j| j.channels).flatten() {
            *uses.entry(id).or_default() += 1;
        }
        let rate = session.sample_rate.hz();
        for joined in self.0 {
            let audio = joined.audio(session, rate)?;
            session.pool.insert(joined.id, audio);
            session.sources.push(Source {
                id: joined.id,
                name: joined.name,
                path: String::new(),
                channels: 2,
                frames: joined.frames as u64,
                sample_rate: rate,
                format: FileFormat::Wav,
                media_identity: None,
                original_media_identity: None,
                reference: Default::default(),
                time_reference: 0,
                unsaved: true,
            });
            for (id, _) in joined.channels.into_iter().flatten() {
                let left = uses.get_mut(&id).map_or(0, |n| {
                    *n -= 1;
                    *n
                });
                if left == 0 && !kept.contains(&id) {
                    session.pool.remove(id);
                    session.sources.retain(|s| s.id != id);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Channels at another rate than the song's are converted before they are joined, also when the other
    /// one plays from disk.
    #[cfg(any(unix, windows))]
    #[test]
    fn channels_at_another_rate_are_converted_and_joined() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, rate: u32, value: i16| {
            let frames = rate / 4;
            let mut wav = craft_audio::pcm_wav_header(frames * 2, 1, rate, 16);
            wav.extend((0..frames).flat_map(|_| value.to_le_bytes()));
            std::fs::write(dir.path().join(format!("{name}.wav")), wav).unwrap();
        };
        for (name, value) in [("Keys.L", 8_000), ("Keys.R", -8_000), ("Bass", 0)] {
            write(name, 48_000, value);
        }
        let song = dir.path().join("Song.aaf");
        std::fs::write(&song, include_bytes!("../../tests/fixtures/stereo-linked.aaf")).unwrap();
        let mut e = crate::Engine::default();
        let p = e.execute("file.preview_aaf", &json!({"path": song, "media_dir": dir.path()})).unwrap();
        // The fixture's descriptors say 48 kHz, so the plan is what changes to the other rate.
        let mut plan = p["plan"].clone();
        for (name, value, long) in [("Keys.R", -8_000, true), ("Keys.L", 8_000, true), ("Keys.L", 8_000, false)] {
            let _long = long.then(|| crate::io::StreamThreshold::set(1));
            write(name, 96_000, value);
            let source = plan["sources"].as_array_mut().unwrap().iter_mut().find(|s| s["name"] == format!("{name}.wav")).unwrap();
            (source["sample_rate"], source["frames"]) = (json!(96_000), json!(24_000));
            let mut e = crate::Engine::default();
            e.execute("file.import_aaf", &json!({"plan": plan, "media_dir": dir.path(), "selected": [0, 1]})).unwrap();
            let s = e.session();
            assert_eq!((s.sample_rate.hz(), s.tracks[0].channels()), (48_000, 2));
            let clip = &s.tracks[0].clips()[0];
            let audio = s.pool.get(clip.source().unwrap()).unwrap();
            let frames = soundcraft_mix::source_frames(audio);
            assert!((12_000..13_000).contains(&frames), "a quarter of a second at 48 kHz, plus what one side waits");
            let heard = soundcraft_mix::source_span(audio, clip.source_offset() as usize + 1_000, 1).unwrap();
            assert!(heard[0][0] > 0.2 && heard[1][0] < -0.2, "{name} {long}: {heard:?}");
        }
    }

    /// Recordings that play from disk are joined there too, not in memory, and a save writes the stereo
    /// file.
    #[cfg(any(unix, windows))]
    #[test]
    fn recordings_that_play_from_disk_are_joined_on_disk() {
        use serde_json::json;
        let _long = crate::io::StreamThreshold::set(1);
        let dir = tempfile::tempdir().unwrap();
        for (name, step) in [("Keys.L", 1i16), ("Keys.R", -1), ("Bass", 0)] {
            let mut wav = craft_audio::pcm_wav_header(24_000, 1, 48_000, 16);
            wav.extend((0..12_000i16).flat_map(|n| (n * step).to_le_bytes()));
            std::fs::write(dir.path().join(format!("{name}.wav")), wav).unwrap();
        }
        let song = dir.path().join("Song.aaf");
        std::fs::write(&song, include_bytes!("../../tests/fixtures/stereo-linked.aaf")).unwrap();
        let mut e = crate::Engine::default();
        let p = e.execute("file.preview_aaf", &json!({"path": song, "media_dir": dir.path()})).unwrap();
        e.execute("file.import_aaf", &json!({"plan": p["plan"], "media_dir": dir.path(), "selected": [0, 1]})).unwrap();
        let heard = |e: &crate::Engine| {
            let s = e.session();
            assert!(s.sources.iter().all(|src| soundcraft_mix::streamed(s.pool.get(src.id).unwrap()).is_some()), "all play from disk");
            let keys = &s.tracks[0];
            assert_eq!(keys.channels(), 2);
            let clip = &keys.clips()[0];
            soundcraft_mix::source_span(s.pool.get(clip.source().unwrap()).unwrap(), clip.source_offset() as usize, 1000).unwrap()
        };
        let joined = heard(&e);
        assert!(joined[0][500] > 0.0 && joined[1][500] < 0.0, "{} {}", joined[0][500], joined[1][500]);
        let session = json!({"path": dir.path().join("Saved.scraft")});
        e.execute("session.save", &session).unwrap();
        for name in ["Keys.L", "Keys.R", "Bass"] {
            std::fs::remove_file(dir.path().join(format!("{name}.wav"))).unwrap();
        }
        let mut reopened = crate::Engine::default();
        reopened.execute("session.open", &session).unwrap();
        assert!(heard(&e) == joined && heard(&reopened) == joined);
    }

    /// Until a save copies it, a joined track plays from two files: a bounce can't replace either.
    #[cfg(any(unix, windows))]
    #[test]
    fn a_bounce_replaces_neither_file_of_a_joined_track() {
        use serde_json::json;
        let _long = crate::io::StreamThreshold::set(1);
        let dir = tempfile::tempdir().unwrap();
        for (name, step) in [("Keys.L", 1i16), ("Keys.R", -1), ("Bass", 0)] {
            let mut wav = craft_audio::pcm_wav_header(24_000, 1, 48_000, 16);
            wav.extend((0..12_000i16).flat_map(|n| (n * step).to_le_bytes()));
            std::fs::write(dir.path().join(format!("{name}.wav")), wav).unwrap();
        }
        let song = dir.path().join("Song.aaf");
        std::fs::write(&song, include_bytes!("../../tests/fixtures/stereo-linked.aaf")).unwrap();
        let mut e = crate::Engine::default();
        let p = e.execute("file.preview_aaf", &json!({"path": song, "media_dir": dir.path()})).unwrap();
        e.execute("file.import_aaf", &json!({"plan": p["plan"], "media_dir": dir.path(), "selected": [0]})).unwrap();
        for name in ["Keys.L.wav", "Keys.R.wav"] {
            let path = dir.path().join(name);
            let original = std::fs::read(&path).unwrap();
            let bounced = e.execute("file.bounce_mix", &json!({"path": path, "start": 0, "end": 1024, "replace": true}));
            assert!(bounced.unwrap_err().to_string().contains("not used by session media"), "{name}");
            assert!(std::fs::read(&path).unwrap() == original, "{name}");
        }
    }

    #[test]
    fn a_joined_file_is_named_after_both_channels() {
        for (left, right, want) in [
            ("Keys.L.wav", "Keys.R.wav", "Keys.wav"),
            ("Keys_1", "Keys_2", "Keys"),
            ("Keys.L", "Keys.L", "Keys.L"),
            ("Hall", "Harp", "Hall"),
            ("Take 1 of 3.wav", "Take 2 of 3.wav", "Take 1 of 3.wav"),
            ("L.wav", "R.wav", "L.wav"),
            ("Ü.L", "Ü.R", "Ü"),
        ] {
            assert_eq!(joined_name(left, right), want);
        }
    }
}
