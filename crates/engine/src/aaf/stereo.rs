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
/// where they are can't be joined, one clip can't have a level for each side, and the joined sources
/// may have at most `limit` samples.
pub(super) fn join(session: &mut Session, lefts: &[TrackId], limit: u64, warnings: &mut Vec<String>) -> Joins {
    let mut joins: Vec<Joined> = Vec::new();
    let mut known: HashMap<([Option<SourceId>; 2], i64), (SourceId, [i64; 2])> = HashMap::new();
    let mono: HashMap<_, _> = session.sources.iter().filter(|s| s.channels == 1 && s.media_identity.is_none()).map(|s| (s.id, s.frames)).collect();
    let (mut samples, mut apart) = (0u64, 0usize);
    for left in lefts {
        let Some(at) = session.tracks.iter().position(|t| t.id == *left).filter(|at| at + 1 < session.tracks.len()) else { continue };
        let right = session.tracks.remove(at + 1);
        let clips = matched(&session.tracks[at], &right, &mono).and_then(|clips| {
            let (new, clips) = sourced(session, clips, &mono, &known)?;
            let total = new.iter().try_fold(samples, |sum, (_, j)| (j.frames as u64).checked_mul(2).and_then(|n| sum.checked_add(n)))?;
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
            let mut buffer = craft_audio::AudioBuffer::new(rate, 2, joined.frames);
            for (out, channel) in buffer.channels.iter_mut().zip(joined.channels) {
                let Some((id, delay)) = channel else { continue };
                let audio = session.pool.get(id).ok_or_else(|| bad("decoded media missing"))?;
                let read = audio.buffer.channels.first();
                let place = read.and_then(|read| Some((read, usize::try_from(delay).ok()?)));
                let place = place.and_then(|(read, at)| Some((read, out.get_mut(at..at.checked_add(read.len())?)?)));
                let (read, out) = place.ok_or_else(|| bad("decoded media has another length"))?;
                out.copy_from_slice(read);
            }
            session.pool.insert(joined.id, Arc::new(SourceAudio::new(buffer)));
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
