//! Reusable interchange plan -> SoundCraft session. No processes, UI, or filesystem access.
//! Readers supply rational seconds. Endpoints are rounded independently (nearest, ties away
//! from zero), so adjacent edits share exactly the same boundary without cumulative drift.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
pub mod aaf;

use craft_aaf::model::{CMarker, Gain, ticks_to_units, units_to_ticks};
use craft_aaf::time::Tick;
use serde::{Deserialize, Serialize};
use soundcraft_model::{
    ChannelFormat, Clip, ClipId, Fade, FadeShape, MAX_COMMENT_CHARS, MAX_NAME_CHARS, MarkerId, MarkerKind, MemoryLocation, Session, Source, SourceId,
    Track, TrackId, TrackKind,
};
use soundcraft_time::{FrameRate, MAX_POSITION, SampleRate};
use std::collections::HashMap;

#[derive(Debug, thiserror::Error)]
#[error("interchange: {0}")]
pub struct ImportError(pub String);
type Result<T> = std::result::Result<T, ImportError>;
fn invalid(s: &str) -> ImportError {
    ImportError(s.into())
}

/// Rational seconds [numerator, denominator]. Both must be nonnegative, denominator > 0.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Rational(pub i64, pub i64);
impl Rational {
    pub fn samples(self, hz: u32) -> Result<i64> {
        if self.0 < 0 || self.1 <= 0 {
            return Err(invalid("negative time or invalid denominator"));
        }
        let n = i128::from(self.0) * i128::from(hz);
        let d = i128::from(self.1);
        let v = (n + d / 2) / d;
        if v > i128::from(MAX_POSITION) {
            return Err(invalid("time exceeds SoundCraft limit"));
        }
        i64::try_from(v).map_err(|_| invalid("time overflow"))
    }
    /// The nearest time in the units of an [`ImportGain`] line.
    pub fn ticks(self) -> i64 {
        units_to_ticks(self.0, self.1, 1).0
    }
    fn sum(self, other: Self, sign: i128) -> Result<Self> {
        if self.1 <= 0 || other.1 <= 0 {
            return Err(invalid("negative time or invalid denominator"));
        }
        let (n, d) = (i128::from(self.0), i128::from(self.1));
        let (on, od) = (i128::from(other.0), i128::from(other.1));
        // Both products are below 2^126.
        let (n, d) = (n * od + sign * on * d, d * od);
        let (mut divisor, mut rest) = (n.unsigned_abs(), d.unsigned_abs());
        while rest != 0 {
            (divisor, rest) = (rest, divisor % rest);
        }
        let reduced = |v: i128| i128::try_from(divisor).ok().and_then(|by| v.checked_div(by)).and_then(|v| i64::try_from(v).ok());
        reduced(n).zip(reduced(d)).map(|(n, d)| Self(n, d)).ok_or_else(|| invalid("time overflow"))
    }
    fn plus(self, other: Self) -> Result<Self> {
        self.sum(other, 1)
    }
    fn minus(self, other: Self) -> Result<Self> {
        self.sum(other, -1)
    }
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub schema_version: u32,
    pub name: String,
    pub sample_rate: u32,
    pub timecode_start: Rational,
    pub frame_rate: Option<TimecodeRate>,
    pub sources: Vec<Media>,
    pub tracks: Vec<ImportTrack>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub markers: Vec<ImportMarker>,
    pub warnings: Vec<String>,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimecodeRate {
    pub rate: Rational,
    pub drop: bool,
}
impl Plan {
    /// Makes two mono tracks of each stereo one that has its channels in sources of their own, left then
    /// right, both with its volume and pan. Returns the places of the left ones.
    pub fn split_stereo(&mut self) -> Vec<usize> {
        let mut lefts = Vec::new();
        for mut t in std::mem::take(&mut self.tracks) {
            let right = t.right.take().map(|clips| ImportTrack {
                name: t.name.clone(),
                channels: t.channels,
                clips,
                gain: t.gain.clone(),
                pan: t.pan.clone(),
                right: None,
            });
            if right.is_some() {
                lefts.push(self.tracks.len());
            }
            self.tracks.push(t);
            self.tracks.extend(right);
        }
        lefts
    }
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Media {
    /// The file package and source slot of an MXF recording, which is linked and may be offline.
    /// `path` is then only where to look first, and may be empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_reference: Option<soundcraft_model::MediaIdentity>,
    pub key: String,
    pub name: String,
    pub path: String,
    pub channels: u16,
    pub frames: u64,
    pub sample_rate: u32,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportTrack {
    pub name: String,
    pub channels: u16,
    pub clips: Vec<ImportClip>,
    /// The track's own volume, which [`build_session`] leaves to the host. A line's times count from
    /// the composition's start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gain: Option<ImportGain>,
    /// The track's own pan, from 0 (left) to 1 (right), also left to the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pan: Option<ImportGain>,
    /// The right channel of a stereo track whose channels are in mono sources of their own. `clips` is
    /// the left one then, and [`Plan::split_stereo`] gives each a track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right: Option<Vec<ImportClip>>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportClip {
    pub name: String,
    pub source: String,
    pub start: Rational,
    pub end: Rational,
    pub offset: Rational,
    /// Its gain, which [`build_session`] leaves to the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gain: Option<ImportGain>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fade_in: Option<ImportFade>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fade_out: Option<ImportFade>,
}
impl ImportClip {
    /// Where the clip begins and ends with its fades, which reach past `start` and `end`.
    pub fn extent(&self) -> Result<(Rational, Rational)> {
        let first = self.fade_in.as_ref().map_or(Ok(self.start), |f| self.start.minus(f.before))?;
        let last = self.fade_out.as_ref().map_or(Ok(self.end), |f| self.end.plus(f.after))?;
        Ok((first, last))
    }
}
/// A clip's gain, in amplitude.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportGain {
    Level(f64),
    /// Points that join by straight lines, or each hold until the next.
    Line {
        linear: bool,
        /// Times from the clip's `start` in 1/254016000000 s, and amplitudes.
        points: Vec<(i64, f64)>,
    },
}
impl From<Gain> for ImportGain {
    fn from(gain: Gain) -> Self {
        match gain {
            Gain::Constant(level) => ImportGain::Level(level),
            Gain::Varying { linear, points } => ImportGain::Line { linear, points: points.into_iter().map(|(at, level)| (at.0, level)).collect() },
        }
    }
}
impl From<ImportGain> for Gain {
    fn from(gain: ImportGain) -> Self {
        match gain {
            ImportGain::Level(level) => Gain::Constant(level),
            ImportGain::Line { linear, points } => {
                Gain::Varying { linear, points: points.into_iter().map(|(at, level)| (Tick(at), level)).collect() }
            }
        }
    }
}
/// A fade over a clip's `start` or `end`, to or from its neighbour there or silence.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportFade {
    /// How long before that point it begins.
    pub before: Rational,
    /// How long after it, it ends.
    pub after: Rational,
    pub shape: FadeShape,
}
/// A marker, with times from the composition's start in 1/254016000000 s.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportMarker {
    pub start: i64,
    pub duration: i64,
    pub name: String,
    pub comment: String,
    /// Whether it has a color, which a memory location doesn't take over.
    pub colored: bool,
}
impl From<&CMarker> for ImportMarker {
    fn from(m: &CMarker) -> Self {
        Self { start: m.start.0, duration: m.duration.0, name: m.name.clone(), comment: m.comment.clone(), colored: m.color.is_some() }
    }
}

/// Markers as memory locations, in the composition's own time. An editor writes a point as an event
/// of no length or one frame; a longer one is a stored selection. The reader doesn't give the marker
/// track's own rate, so the frame is the composition's (`rate`), or the slowest there is when it has
/// no picture rate.
pub fn marker_locations(markers: &[ImportMarker], rate: Option<Rational>, hz: u32) -> Vec<MemoryLocation> {
    let picture = rate.filter(|r| r.0 > 0 && r.1 > 0 && r.0 / r.1 < 1000);
    let frame = picture.map_or_else(|| units_to_ticks(1001, 24_000, 1), |r| units_to_ticks(1, r.0, r.1)).0;
    let text = |s: &str, most: usize| s.chars().take(most).collect::<String>();
    let samples = |ticks: i64| ticks_to_units(Tick(ticks), i64::from(hz), 1).0;
    let markers = markers.iter().enumerate().map(|(i, m)| {
        let start = samples(m.start);
        // The reader rounds a frame to ticks, so allow for that.
        let point = m.duration <= frame.saturating_add(1);
        // A note with no name of its own arrives as the name, however long.
        let note = if m.comment.is_empty() && m.name.chars().nth(MAX_NAME_CHARS).is_some() { &m.name } else { &m.comment };
        MemoryLocation {
            id: MarkerId(0),
            number: 0,
            name: if m.name.trim().is_empty() { format!("Marker {}", i + 1) } else { text(&m.name, MAX_NAME_CHARS) },
            kind: if point { MarkerKind::Marker } else { MarkerKind::Selection },
            start,
            end: if point { start } else { samples(m.start.saturating_add(m.duration)).max(start) },
            comments: text(note, MAX_COMMENT_CHARS),
            color: None,
            ruler: 1,
            track: None,
        }
    });
    markers.collect()
}
/// Notices for what [`marker_locations`] leaves out of these: colors, and text past the session's
/// limits.
pub fn marker_losses(markers: &[ImportMarker]) -> Vec<String> {
    let over = |s: &str, most: usize| s.chars().nth(most).is_some();
    let long = |m: &&ImportMarker| {
        // A long name with no comment is kept whole as the comment.
        let name = if m.comment.is_empty() { MAX_COMMENT_CHARS } else { MAX_NAME_CHARS };
        over(&m.name, name) || over(&m.comment, MAX_COMMENT_CHARS)
    };
    let (colors, cut) = (markers.iter().filter(|m| m.colored).count(), markers.iter().filter(long).count());
    let mut losses = Vec::new();
    if colors > 0 {
        losses.push(format!("Marker colors are not imported ({colors} occurrences)"));
    }
    if cut > 0 {
        losses.push(format!("Marker names or comments longer than the session allows were shortened ({cut} occurrences)"));
    }
    losses
}
#[derive(Debug, Serialize)]
pub struct HandleReport {
    pub clip: String,
    pub before: i64,
    pub after: i64,
}
#[derive(Debug, Serialize)]
pub struct Report {
    pub warnings: Vec<String>,
    pub handles: Vec<HandleReport>,
}
pub struct Imported {
    pub session: Session,
    pub report: Report,
}

fn layout(channels: u16) -> Result<ChannelFormat> {
    match channels {
        1 => Ok(ChannelFormat::Mono),
        2 => Ok(ChannelFormat::Stereo),
        _ => Err(invalid("only mono/stereo supported")),
    }
}
fn name(s: &str) -> Result<()> {
    if s.chars().count() > soundcraft_model::MAX_NAME_CHARS || s.is_empty() {
        return Err(invalid("name empty or too long for SoundCraft"));
    }
    Ok(())
}
fn frame_rate(tc: &TimecodeRate) -> Result<FrameRate> {
    let Rational(n, d) = tc.rate;
    if n <= 0 || d <= 0 {
        return Err(invalid("invalid frame rate"));
    }
    FrameRate::ALL
        .into_iter()
        .find(|r| {
            let (rn, rd) = r.rational();
            i128::from(n) * i128::from(rd) == i128::from(rn) * i128::from(d) && r.is_drop() == tc.drop
        })
        .ok_or_else(|| invalid("unsupported frame rate/drop combination"))
}
/// Build transactionally, all but the clips' gain, which the host sets in its own terms; the session's
/// markers are placed in the composition's time and unnumbered. On any error no partial session is returned. The caller must verify
/// media bytes against the metadata before using the plan; see the CLI for a bounded probe.
pub fn build_session(plan: Plan) -> Result<Imported> {
    if plan.schema_version != 1 {
        return Err(invalid("unsupported interchange schema"));
    }
    if plan.sources.len() > 100_000 || plan.tracks.len() > 100_000 || plan.tracks.iter().map(|t| t.clips.len()).sum::<usize>() > 100_000 {
        return Err(invalid("too many sources/tracks/clips"));
    }
    name(&plan.name)?;
    let sr = SampleRate::new(plan.sample_rate).map_err(|e| ImportError(e.to_string()))?;
    let mut s = Session::new(&plan.name, sr);
    s.timecode_start = plan.timecode_start.samples(sr.hz())?;
    if let Some(tc) = &plan.frame_rate {
        s.frame_rate = frame_rate(tc)?;
    }
    let mut ids = HashMap::new();
    for m in &plan.sources {
        name(&m.name)?;
        layout(m.channels)?;
        if m.sample_rate != sr.hz() || m.frames == 0 || m.frames > MAX_POSITION as u64 || (m.path.is_empty() && m.file_reference.is_none()) {
            return Err(invalid("invalid media metadata or mixed sample rates (resampling unsupported)"));
        }
        let id = SourceId(s.alloc());
        if ids.insert(m.key.as_str(), (id, m.frames, m.channels)).is_some() {
            return Err(invalid("duplicate source key"));
        }
        s.sources.push(Source {
            id,
            name: m.name.clone(),
            path: m.path.clone(),
            channels: m.channels,
            frames: m.frames,
            sample_rate: m.sample_rate,
            format: if m.file_reference.is_some() { soundcraft_model::FileFormat::Mxf } else { soundcraft_model::FileFormat::Wav },
            media_identity: m.file_reference.clone(),
            original_media_identity: None,
            reference: Default::default(),
            time_reference: 0,
            unsaved: false,
        });
    }
    let mut report = Report { warnings: plan.warnings.clone(), handles: Vec::new() };
    for t in &plan.tracks {
        name(&t.name)?;
        if t.right.is_some() {
            return Err(invalid("the channels of a stereo track are not split"));
        }
        let track_id = TrackId(s.alloc());
        // Construct directly: add_track intentionally renames duplicates, interchange must not.
        let mut track = Track::new(track_id, &t.name, TrackKind::Audio, layout(t.channels)?, s.next_track_color());
        // Where the last clip ends, and where its fade-out begins.
        let (mut previous_end, mut previous_fade) = (0, 0);
        for c in &t.clips {
            name(&c.name)?;
            let (source, frames, channels) = ids.get(c.source.as_str()).ok_or_else(|| invalid("unknown source key"))?;
            if *channels != t.channels {
                return Err(invalid("clip/track layout mismatch"));
            }
            // Every edge is rounded on its own, so two clips that meet in a fade share both its edges.
            let (first, last) = c.extent()?;
            let (start, mut end) = (first.samples(sr.hz())?, last.samples(sr.hz())?);
            let faded_in = c.fade_in.as_ref().map_or(Ok(start), |f| c.start.plus(f.after)?.samples(sr.hz()))?;
            let faded_out = c.fade_out.as_ref().map_or(Ok(end), |f| c.end.minus(f.before)?.samples(sr.hz()))?;
            if end <= start || !(start..=end).contains(&faded_in) || !(faded_in..=end).contains(&faded_out) {
                return Err(invalid("zero/negative duration or fades longer than the clip"));
            }
            // Clips overlap only while one fades out and the other in.
            if start < previous_end && (start < previous_fade || faded_in < previous_end) {
                return Err(invalid("overlapping/out-of-order clips"));
            }
            let mut length = end - start;
            let from = c.fade_in.as_ref().map_or(Ok(c.offset), |f| c.offset.minus(f.before))?;
            let mut offset = from.samples(sr.hz())?;
            let mut source_end = offset.checked_add(length).ok_or_else(|| invalid("source window overflow"))?;
            // Rounding alone can put the window a sample past a source its exact end still fits. It moves
            // back then, or is shortened where there is no audio before it.
            let over = source_end - *frames as i64;
            if over > 0 && from.plus(last.minus(first)?)?.samples(sr.hz())? <= *frames as i64 {
                let back = over.min(offset);
                offset -= back;
                length -= over - back;
                end = start + length;
                source_end = *frames as i64;
                if length <= 0 {
                    return Err(invalid("clip extends beyond source; refusing truncated handles"));
                }
            }
            if source_end > *frames as i64 {
                return Err(invalid("clip extends beyond source; refusing truncated handles"));
            }
            let mut clip = Clip::audio(ClipId(s.alloc()), &c.name, *source, offset, start, length);
            let fade = |len: i64, of: &Option<ImportFade>| of.as_ref().map(|f| Fade { len, shape: f.shape, curvature: 0.0 });
            clip.fade_in = fade((faded_in - start).min(length), &c.fade_in).unwrap_or_default();
            clip.fade_out = fade((end - faded_out).max(0), &c.fade_out).unwrap_or_default();
            track.playlist_mut().ok_or_else(|| invalid("missing playlist"))?.clips.push(clip);
            report.handles.push(HandleReport { clip: c.name.clone(), before: offset, after: *frames as i64 - source_end });
            (previous_end, previous_fade) = (end, faded_out.min(end));
        }
        s.tracks.push(track);
    }
    s.markers = marker_locations(&plan.markers, plan.frame_rate.as_ref().map(|r| r.rate), sr.hz());
    report.warnings.extend(marker_losses(&plan.markers));
    s.comments = "Imported by soundcraft-interchange schema v1; see accompanying import report for limitations.".into();
    Ok(Imported { session: s, report })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    fn plan() -> Plan {
        Plan {
            schema_version: 1,
            name: "Test".into(),
            sample_rate: 48000,
            timecode_start: Rational(3600, 1),
            frame_rate: Some(TimecodeRate { rate: Rational(25, 1), drop: false }),
            markers: vec![],
            warnings: vec![],
            sources: vec![Media {
                file_reference: None,
                key: "s".into(),
                name: "src".into(),
                path: "a.wav".into(),
                channels: 1,
                frames: 480000,
                sample_rate: 48000,
            }],
            tracks: vec![ImportTrack {
                name: "DX".into(),
                channels: 1,
                clips: vec![ImportClip {
                    name: "cut".into(),
                    source: "s".into(),
                    start: Rational(1, 1),
                    end: Rational(3, 1),
                    offset: Rational(2, 1),
                    gain: None,
                    fade_in: None,
                    fade_out: None,
                }],
                gain: None,
                pan: None,
                right: None,
            }],
        }
    }
    #[test]
    fn positions_offsets_handles_and_roundtrip() {
        let result = build_session(plan()).unwrap();
        let c = &result.session.tracks[0].clips()[0];
        assert_eq!((c.start, c.length, c.source_offset()), (48000, 96000, 96000));
        assert_eq!((result.report.handles[0].before, result.report.handles[0].after), (96000, 288000));
        assert_eq!(result.session.timecode_start, 172800000);
        let back = Session::from_json(&result.session.to_json().unwrap()).unwrap();
        assert_eq!(back.tracks[0].clips()[0], *c);
    }
    fn fade(before: Rational, after: Rational) -> Option<ImportFade> {
        Some(ImportFade { before, after, shape: FadeShape::Linear })
    }
    /// Two clips that meet at 3 s in a fade from 2.9 s to 3.2 s.
    fn crossfade() -> Plan {
        let mut p = plan();
        let first = p.tracks[0].clips[0].clone();
        p.tracks[0].clips.push(ImportClip { start: Rational(3, 1), end: Rational(5, 1), offset: Rational(6, 1), ..first });
        p.tracks[0].clips[0].fade_out = fade(Rational(1, 10), Rational(1, 5));
        p.tracks[0].clips[1].fade_in = fade(Rational(1, 10), Rational(1, 5));
        p
    }
    #[test]
    fn clips_reach_past_their_cut_for_the_fade_between_them() {
        let s = build_session(crossfade()).unwrap().session;
        let [a, b] = s.tracks[0].clips() else { panic!("two clips") };
        assert_eq!((a.start, a.end(), a.source_offset(), a.fade_out.len), (48_000, 153_600, 96_000, 14_400));
        assert_eq!((b.start, b.end(), b.source_offset(), b.fade_in.len), (139_200, 240_000, 283_200, 14_400));
        assert_eq!((a.fade_in.len, b.fade_out.len, b.fade_in.shape), (0, 0, FadeShape::Linear));
    }
    #[test]
    fn overlaps_without_a_fade_on_both_sides_and_fades_that_do_not_fit_are_refused() {
        for side in 0..2 {
            let mut p = crossfade();
            let clip = &mut p.tracks[0].clips[side];
            // The same reach with no fade over the overlap.
            if side == 0 {
                (clip.end, clip.fade_out) = (Rational(16, 5), None);
            } else {
                (clip.start, clip.fade_in) = (Rational(29, 10), None);
            }
            assert!(build_session(p).is_err(), "clip {side}");
        }
        let mut p = plan();
        p.tracks[0].clips[0].fade_in = fade(Rational(0, 1), Rational(3, 1));
        assert!(build_session(p).is_err(), "longer than the clip");
        let mut p = plan();
        p.tracks[0].clips[0].fade_in = fade(Rational(0, 1), Rational(3, 2));
        p.tracks[0].clips[0].fade_out = fade(Rational(1, 1), Rational(0, 1));
        assert!(build_session(p).is_err(), "they overlap");
        let mut p = plan();
        p.tracks[0].clips[0].fade_in = fade(Rational(2, 1), Rational(0, 1));
        assert!(build_session(p).is_err(), "begins before the composition");
        let mut p = plan();
        p.tracks[0].clips[0].fade_out = fade(Rational(0, 1), Rational(7, 1));
        assert!(build_session(p).is_err(), "runs past the source");
    }
    #[test]
    fn a_window_that_only_rounding_puts_past_its_source_still_fits() {
        // Edges in tenths of a sample, against a source of four samples.
        let window = |start: i64, end: i64, offset: i64| {
            let mut p = plan();
            let tenths = |n: i64| Rational(n, 480_000);
            let clip = &mut p.tracks[0].clips[0];
            (clip.start, clip.end, clip.offset) = (tenths(start), tenths(end), tenths(offset));
            p.sources[0].frames = 4;
            build_session(p).map(|built| {
                let c = &built.session.tracks[0].clips()[0];
                (c.length, c.source_offset())
            })
        };
        assert_eq!(window(14, 26, 25).unwrap(), (2, 2), "3 to 5 moves back");
        assert_eq!(window(4, 45, 0).unwrap(), (4, 0), "0 to 5 has nothing to move back to");
        assert!(window(4, 50, 0).is_err(), "its exact end is past the source too");
    }
    #[test]
    fn neighbours_share_both_edges_of_a_fade_that_falls_between_samples() {
        let frames = |n: i64| Rational(n * 1001, 30_000);
        for cut in 60..160 {
            let mut p = crossfade();
            let clips = &mut p.tracks[0].clips;
            (clips[0].start, clips[0].end, clips[0].offset) = (frames(0), frames(cut), frames(7));
            (clips[1].start, clips[1].end, clips[1].offset) = (frames(cut), frames(cut + 40), frames(31));
            (clips[0].fade_out, clips[1].fade_in) = (fade(frames(3), frames(4)), fade(frames(3), frames(4)));
            let s = build_session(p).unwrap().session;
            let [a, b] = s.tracks[0].clips() else { panic!("two clips") };
            assert_eq!((a.end() - a.fade_out.len, a.end()), (b.start, b.start + b.fade_in.len), "cut at frame {cut}");
        }
    }
    #[test]
    fn adjacent_fractional_frame_boundaries_never_drift() {
        for n in 1..10000 {
            let a = Rational(n * 1001, 24000).samples(48000).unwrap();
            let b = Rational((n + 1) * 1001, 24000).samples(48000).unwrap();
            assert_eq!(b - a, 2002);
        }
        assert_eq!(Rational(1, 96000).samples(48000).unwrap(), 1);
    }
    #[test]
    fn fractional_sample_boundaries_use_absolute_endpoints() {
        let mut p = plan();
        p.sample_rate = 44100;
        p.sources[0].sample_rate = 44100;
        p.sources[0].frames = 4410000;
        p.tracks[0].clips = (0..1000)
            .map(|n| ImportClip {
                name: "frame".into(),
                source: "s".into(),
                start: Rational(n * 1001, 24000),
                end: Rational((n + 1) * 1001, 24000),
                offset: Rational(n * 1001, 24000),
                gain: None,
                fade_in: None,
                fade_out: None,
            })
            .collect();
        let s = build_session(p).unwrap().session;
        let clips = s.tracks[0].clips();
        for pair in clips.windows(2) {
            assert_eq!(pair[0].end(), pair[1].start);
        }
        assert_eq!(clips[999].end(), 1839338);
        assert_eq!(clips.iter().map(|c| c.length).sum::<i64>(), 1839338);
    }
    #[test]
    fn invalid_windows_and_metadata_are_rejected() {
        let mut p = plan();
        p.tracks[0].clips[0].offset = Rational(9, 1);
        assert!(build_session(p).is_err());
        let mut p = plan();
        p.sources[0].sample_rate = 44100;
        assert!(build_session(p).is_err());
        assert!(Rational(1, 0).samples(48000).is_err());
        assert!(Rational(i64::MAX, 1).samples(48000).is_err());
        assert!(Rational(-1, 1).samples(48000).is_err());
    }
    #[test]
    fn stereo_names_and_order_are_preserved() {
        let mut p = plan();
        p.sources[0].channels = 2;
        p.tracks[0].channels = 2;
        p.tracks.push(ImportTrack { name: "DX".into(), channels: 1, clips: vec![], gain: None, pan: None, right: None });
        let s = build_session(p).unwrap().session;
        assert_eq!(s.tracks.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), vec!["DX", "DX"]);
        assert_eq!(s.tracks[0].channels(), 2);
    }
}
