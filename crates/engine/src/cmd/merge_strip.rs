//! The mixer strip of the track that Merge into Stereo makes: what the two mono tracks have in common.

use serde::Serialize;
use soundcraft_model::{AutoParam, AutomationLane, AutomationMode, SendSlot, SurroundPan, Track};

/// What the two tracks had set differently, so that the new track starts with its default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Fresh {
    Level,
    Pan,
    Mute,
    Solo,
    Polarity,
    Trim,
    Vca,
    Sends,
    Timebase,
    Automation,
    Inactive,
}

/// The lane of `param`; an empty one changes nothing, so it counts as none.
fn lane<'a>(t: &'a Track, param: &AutoParam) -> Option<&'a AutomationLane> {
    t.automation.iter().find(|lane| lane.param == *param && !lane.points.is_empty())
}

/// The surround position of a stereo track whose sides stand at `left` and `right`: the mixer puts them one step to each
/// side of it, with half of its LFE send each. `None` when no stereo track can stand like that.
fn between(left: SurroundPan, right: SurroundPan) -> Option<SurroundPan> {
    let near = |a: f32, b: f32| (a - b).abs() < 1e-3;
    let x = left.x + right.x;
    let fits = near((x - 1.0).clamp(-1.0, 1.0), left.x) && near((x + 1.0).clamp(-1.0, 1.0), right.x);
    let lfe_db = if left.lfe_db > -143.9 { left.lfe_db + 6.0206 } else { -144.0 };
    (fits && lfe_db < 12.01 && SurroundPan { x: right.x, ..left } == right).then_some(SurroundPan { x, lfe_db, ..left })
}

/// [`between`] for positions that may not be set: `Ok(None)` when neither is, `Err` when the two don't go together.
fn joined(left: Option<SurroundPan>, right: Option<SurroundPan>) -> Result<Option<SurroundPan>, ()> {
    match (left, right) {
        (None, None) => Ok(None),
        (Some(left), Some(right)) => between(left, right).map(Some).ok_or(()),
        _ => Err(()),
    }
}

/// Sets up the stereo track `new`. What the mono tracks `left` and `right` share, automation included, it keeps; each
/// side keeps its own pan. Plug-ins stay on the mono tracks: two mono ones don't make a stereo one. Returns what differed.
pub(super) fn join(new: &mut Track, left: &Track, right: &Track) -> Vec<Fresh> {
    let mut fresh = Vec::new();
    let mut lanes = Vec::new();
    // Whether both have the same `value` and the same automation of `params`, which is then kept.
    let mut same = |what: Fresh, value: bool, params: &[AutoParam]| {
        let kept = value && params.iter().all(|p| lane(left, p) == lane(right, p));
        if kept {
            lanes.extend(params.iter().filter_map(|p| lane(left, p)).cloned());
        } else if !fresh.contains(&what) {
            fresh.push(what);
        }
        kept
    };
    let (l, r) = (&left.mixer, &right.mixer);
    // Where both tracks play their volume automation, as they do in every mode but Off and Write, the fader isn't heard
    // and may differ. A mute button is heard under its automation too.
    let plays_volume = |mode: AutomationMode| mode.reads() && mode != AutomationMode::Write;
    let automated = [left, right].iter().all(|t| plays_volume(t.mixer.automation_mode) && lane(t, &AutoParam::Volume).is_some());
    if same(Fresh::Level, l.volume_db == r.volume_db || automated, &[AutoParam::Volume]) {
        new.mixer.volume_db = l.volume_db;
    }
    if same(Fresh::Mute, l.mute == r.mute, &[AutoParam::Mute]) {
        new.mixer.mute = l.mute;
    }
    if same(Fresh::Solo, (l.solo, l.solo_safe) == (r.solo, r.solo_safe), &[]) {
        (new.mixer.solo, new.mixer.solo_safe) = (l.solo, l.solo_safe);
    }
    if same(Fresh::Polarity, l.phase_invert == r.phase_invert, &[]) {
        new.mixer.phase_invert = l.phase_invert;
    }
    if same(Fresh::Trim, l.trim_db == r.trim_db, &[super::track_more::trim_param()]) {
        new.mixer.trim_db = l.trim_db;
    }
    if same(Fresh::Vca, l.vca == r.vca, &[]) {
        new.mixer.vca = l.vca;
    }
    if same(Fresh::Inactive, left.inactive == right.inactive, &[]) {
        new.inactive = left.inactive;
    }
    let place = joined(l.surround, r.surround);
    new.mixer.surround = place.unwrap_or_default();
    let placed = new.mixer.surround.is_some();
    // A send of a stereo track puts its sides hard left and right, whatever its own pan says. Following the track's pan
    // only means something when the track has a surround position.
    let plain = |send: &SendSlot| SendSlot { pan: 0.0, surround: None, follow_main_pan: send.follow_main_pan || !placed, ..send.clone() };
    for i in 0..l.sends.len().max(r.sends.len()) {
        let sends = [l, r].map(|m| m.sends.get(i).and_then(Option::as_ref));
        let [a, b] = sends.map(|send| send.map(plain));
        if a.is_none() && b.is_none() {
            continue;
        }
        let [left_at, right_at] = sends.map(|send| send.and_then(|send| send.surround));
        let at = joined(left_at, right_at);
        let slot = u8::try_from(i).unwrap_or(u8::MAX);
        if same(Fresh::Sends, a == b && at.is_ok(), &[AutoParam::SendLevel(slot), AutoParam::SendMute(slot)])
            && let Some(mut send) = a
        {
            if new.mixer.sends.len() <= i {
                new.mixer.sends.resize(i + 1, None);
            }
            send.surround = at.unwrap_or_default();
            new.mixer.sends[i] = Some(send);
        }
    }
    if same(Fresh::Timebase, (left.ticks_timebase, &left.elastic) == (right.ticks_timebase, &right.elastic), &[]) {
        new.ticks_timebase = left.ticks_timebase;
        new.elastic.clone_from(&left.elastic);
    }
    if l.automation_mode == r.automation_mode {
        new.mixer.automation_mode = l.automation_mode;
    } else if (l.automation_mode.reads() != r.automation_mode.reads()
        && [left, right].iter().any(|t| t.automation.iter().any(|lane| !lane.points.is_empty())))
        || (plays_volume(l.automation_mode) != plays_volume(r.automation_mode) && [left, right].iter().any(|t| lane(t, &AutoParam::Volume).is_some()))
    {
        // Only one of them played its automation, so the new track can't sound like both.
        fresh.push(Fresh::Automation);
    }
    // Two tracks nobody has panned are the two sides of a stereo recording: hard left and right, as the new track is.
    let pan = AutoParam::Pan(0);
    let centered = |t: &Track| t.mixer.pan.first().is_none_or(|p| *p == 0.0) && lane(t, &pan).is_none();
    if !(centered(left) && centered(right)) {
        new.mixer.pan = [l, r].map(|m| m.pan.first().copied().unwrap_or(0.0)).to_vec();
        for (panner, side) in [(0, left), (1, right)] {
            lanes.extend(lane(side, &pan).map(|lane| AutomationLane { param: AutoParam::Pan(panner), ..lane.clone() }));
        }
    }
    if place.is_err() {
        fresh.push(Fresh::Pan);
    }
    new.automation = lanes;
    fresh
}
