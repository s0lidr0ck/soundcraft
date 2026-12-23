//! The levels of a plan's edits and tracks. A plan keeps them as the AAF has them; the session's clips
//! and tracks get them here, as gain lines and automation.
use super::bad;
use super::level::{Levels, Line, Notes, TrackLevel, TrackNotes};
use super::stereo::{self, Joins};
use crate::Result;
use craft_aaf::model::{Gain, TrackMix};
use craft_aaf::time::Tick;
use soundcraft_interchange::{ImportClip, ImportError, ImportGain, Imported, Plan, build_session};
use soundcraft_model::{Fade, FadeShape};
use std::collections::{HashMap, HashSet};

/// An edit's gain, taken from the plan.
struct Gained {
    gain: f64,
    linear: bool,
    /// The gain line, whose times count from the edit's cut point.
    points: Vec<(Tick, f64)>,
    /// Where in that line the edit begins: before the cut point when it fades in over it.
    begins: Tick,
    /// The edit's length with its fades, before rounding.
    exact: Tick,
}
impl Gained {
    fn take(clip: &mut ImportClip) -> std::result::Result<Self, ImportError> {
        let (first, last) = clip.extent()?;
        let begins = Tick(-clip.fade_in.as_ref().map_or(0, |f| f.before.ticks()));
        let exact = Tick(last.ticks().saturating_sub(first.ticks()));
        let (gain, linear, points) = match clip.gain.take() {
            None => (1.0, true, Vec::new()),
            Some(ImportGain::Level(gain)) => (gain, true, Vec::new()),
            Some(ImportGain::Line { linear, points }) => (1.0, linear, points.into_iter().map(|(at, gain)| (Tick(at), gain)).collect()),
        };
        Ok(Self { gain, linear, points, begins, exact })
    }
}

/// Builds a plan's session with its clips' gain and its tracks' volume and pan, and notes what was
/// approximated in its warnings. The stereo tracks it joins get their sources from the [`Joins`], once
/// the others are read.
pub(super) fn build(mut plan: Plan) -> Result<(Imported, Joins)> {
    let lefts: HashSet<_> = plan.split_stereo().into_iter().collect();
    let failed = |e: ImportError| bad(e.to_string());
    let gains = plan.tracks.iter_mut().map(|t| t.clips.iter_mut().map(Gained::take).collect::<std::result::Result<Vec<_>, _>>());
    let gains = gains.collect::<std::result::Result<Vec<_>, _>>().map_err(failed)?;
    let mixes: Vec<_> = plan.tracks.iter_mut().map(|t| TrackMix::new(t.gain.take().map(Gain::from), t.pan.take().map(Gain::from))).collect();
    let rates: Vec<_> = plan.sources.iter().map(|s| s.sample_rate).collect();
    let missing: HashSet<_> = plan.sources.iter().filter(|m| m.missing && m.file_reference.is_none()).map(|m| m.path.clone()).collect();
    let mut built = build_session(plan).map_err(failed)?;
    for src in built.session.sources.iter_mut().filter(|s| missing.contains(&s.path)) {
        src.reference.location = Some(Err(format!("{}: file not found", src.path)));
    }
    let rate = built.session.sample_rate.hz();
    let converted: HashSet<_> = built.session.sources.iter().zip(rates).filter(|(_, from)| *from != rate).map(|(s, _)| s.id).collect();
    let mut notes = Notes::default();
    let mut equal_power = 0usize;
    // One for the plan, which comes from the caller, so that its bound on points covers all of it.
    let mut levels = Levels::default();
    let (mut faders, mut track_notes) = (Levels::fader(), TrackNotes::default());
    let ends: Vec<_> = built.session.tracks.iter().map(|t| t.clips().iter().map(|c| c.end()).max().unwrap_or(0)).collect();
    // What the notes say of the clips of the stereo track's left channel, by their start.
    let mut left = HashMap::new();
    for (i, ((track, gains), mix)) in built.session.tracks.iter_mut().zip(&gains).zip(&mixes).enumerate() {
        // Both channels of a stereo track have its level, and a note says so once.
        let is_right = i.checked_sub(1).is_some_and(|before| lefts.contains(&before));
        let is_left = lefts.contains(&i);
        if !is_right {
            left.clear();
        }
        let name = track.name.clone();
        // Where the longer channel ends, as both have the same lines.
        let pair = i - usize::from(is_right)..=i + usize::from(is_left);
        let end = ends.get(pair).into_iter().flatten().copied().max().unwrap_or(0);
        let track_level =
            TrackLevel::new(&mut faders, mix, is_left || is_right || track.channels() != 1, end, rate).map_err(|e| bad(format!("{name}: {e}")))?;
        let mut previous_end = 0;
        for (clip, gained) in track.playlist_mut().ok_or_else(|| bad("missing playlist"))?.clips.iter_mut().zip(gains) {
            let curved = |fade: &Fade| usize::from(fade.len > 0 && fade.shape == FadeShape::EqualPower);
            // Two clips that overlap share the transition between them.
            if !is_right || !left.contains_key(&clip.start) {
                equal_power += curved(&clip.fade_out) + if clip.start < previous_end { 0 } else { curved(&clip.fade_in) };
            }
            previous_end = clip.end();
            let line = Line { begins: gained.begins, linear: gained.linear, points: &gained.points };
            let mut level = levels.level(gained.gain, Some(&line), gained.exact, clip.length, rate).map_err(|e| bad(format!("{name}: {e}")))?;
            track_level.lift(&mut level);
            let said = (level.kept, level.limited);
            if !is_right || left.get(&clip.start) != Some(&said) {
                notes.add(&level);
            }
            if is_left {
                left.insert(clip.start, said);
            }
            level.set(clip);
        }
        if !is_right {
            track_notes.add(&track_level);
        }
        track_level.set(track);
    }
    let warnings = &mut built.report.warnings;
    if equal_power > 0 {
        warnings.push(format!("Sound transitions become equal-power fades ({equal_power} occurrences)"));
    }
    notes.warn_lines(warnings);
    notes.warn_limited(warnings);
    track_notes.warn(warnings);
    let lefts: Vec<_> = built.session.tracks.iter().enumerate().filter(|(i, _)| lefts.contains(i)).map(|(_, t)| t.id).collect();
    let joins = stereo::join(&mut built.session, &lefts, |s| super::held_cost(s, converted.contains(&s.id)), warnings);
    Ok((built, joins))
}
