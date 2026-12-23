//! The gain of a plan's edits. A plan keeps it as the AAF has it; the session's clips get it here, in
//! the form a clip's gain line has.
use super::bad;
use super::level::{Levels, Line, Notes};
use crate::Result;
use craft_aaf::time::Tick;
use soundcraft_interchange::{ImportClip, ImportError, ImportGain, Imported, Plan, build_session};
use soundcraft_model::{Fade, FadeShape};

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

/// Builds a plan's session with its clips' gain, and notes what was approximated in its warnings.
pub(super) fn build(mut plan: Plan) -> Result<Imported> {
    let failed = |e: ImportError| bad(e.to_string());
    let gains = plan.tracks.iter_mut().map(|t| t.clips.iter_mut().map(Gained::take).collect::<std::result::Result<Vec<_>, _>>());
    let gains = gains.collect::<std::result::Result<Vec<_>, _>>().map_err(failed)?;
    let mut built = build_session(plan).map_err(failed)?;
    let rate = built.session.sample_rate.hz();
    let mut notes = Notes::default();
    let mut equal_power = 0usize;
    // One for the plan, which comes from the caller, so that its bound on points covers all of it.
    let mut levels = Levels::default();
    for (track, gains) in built.session.tracks.iter_mut().zip(&gains) {
        let name = track.name.clone();
        let mut previous_end = 0;
        for (clip, gained) in track.playlist_mut().ok_or_else(|| bad("missing playlist"))?.clips.iter_mut().zip(gains) {
            let curved = |fade: &Fade| usize::from(fade.len > 0 && fade.shape == FadeShape::EqualPower);
            // Two clips that overlap share the transition between them.
            equal_power += curved(&clip.fade_out) + if clip.start < previous_end { 0 } else { curved(&clip.fade_in) };
            previous_end = clip.end();
            let line = Line { begins: gained.begins, linear: gained.linear, points: &gained.points };
            let level = levels.level(gained.gain, Some(&line), gained.exact, clip.length, rate).map_err(|e| bad(format!("{name}: {e}")))?;
            notes.add(&level);
            level.set(clip);
        }
    }
    let warnings = &mut built.report.warnings;
    if equal_power > 0 {
        warnings.push(format!("Sound transitions become equal-power fades ({equal_power} occurrences)"));
    }
    notes.warn_lines(warnings);
    notes.warn_limited(warnings);
    Ok(built)
}
