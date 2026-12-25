//! Transport commands. They update the session's stopped playhead and queue requests for the
//! host's audio engine (which may be absent when headless).
use super::{CommandSpec, always, bad, bool_or, f64_or, position_param};

use crate::io::OverEditLocked;
use crate::{Engine, Result, TransportRequest, cmd};
use serde_json::{Value, json};
use soundcraft_time::{MAX_POSITION, TempoMap, TimeFormat};

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(noundo "transport.play", "Play", [], Some("Space"), "{from?: position}", always, |e, p| {
            if let Some(at) = position_param(e, "transport.play", p, "from")? {
                e.transport_requests.push(TransportRequest::PlayFrom(at.max(0)));
            } else {
                e.transport_requests.push(TransportRequest::Play);
            }
            Ok(json!({}))
        }),
        cmd!(noundo "transport.stop", "Stop", [], Some("Space"), "{}", always, |e, _| { e.transport_requests.push(TransportRequest::Stop); Ok(json!({})) }),
        cmd!(noundo "transport.toggle", "Play/Stop", [], Some("Space"), "{}", always, |e, _| { e.transport_requests.push(TransportRequest::TogglePlay); Ok(json!({})) }),
        cmd!(noundo "transport.record", "Record", [], Some("Cmd+Space"), "{over_edit_locked?: \"keep\"|\"place\"|\"ask\"} — what the pass does with an audio take that would change an edit-locked clip: keep (default) holds it off the timeline (its file stays in the Clip List; see transport.held_takes), place cuts the clip around the take (the pieces stay edit-locked), ask holds it and the window asks at the end of the pass. The call that starts the pass chooses: during a pass the choice is kept and the param only checked; a call queued behind a Stop starts the next pass with its own choice. A MIDI take is recorded into an edit-locked MIDI clip whatever the choice: the clip keeps its place and lock, and its notes over the recorded range give way, as does any other clip over that range (one laid over the locked clip), which is cut around the take. A clip with both locks counts as edit-locked; a time-locked clip that is not edit-locked is always cut around the take. Returns the choice in effect for the pass the call starts or ends", always, |e, p| record(e, p, "transport.record", TransportRequest::Record)),
        cmd!(noundo "transport.cancel_take", "Cancel Record Take", [], Some("Cmd+."), "{} — while recording, stops and discards the take (Loop Record: every pass); otherwise stops", always, |e, _| { e.transport_requests.push(TransportRequest::CancelTake); Ok(json!({})) }),
        cmd!(query "transport.held_takes", "Held Takes", [], None, "{} — the takes the last record pass held because they would change an edit-locked clip: track, start, end, kind (audio: a MIDI take is never held) and the edit-locked clips they cover. They are held until the next record pass ends or the session is replaced; while held, a take's file stays in the Clip List through Undo and Redo; Undo or Redo that takes a take's track away lets that take go", always, held_takes),
        cmd!(
            "transport.place_held_takes",
            "Place Held Takes",
            [],
            None,
            "{} — places the held takes (transport.held_takes), each on the playlist it was recorded on, cutting the edit-locked clips they cover; the pieces stay edit-locked. One undo step. A take is placed whole or not at all; one whose playlist Delete Unused Playlists moved still goes to that playlist, and one whose playlist it deleted goes back to it when Undo brings it back. Returns how many clips were placed (`placed`), how many takes were left out because their track, playlist or file is no longer in the session (`left_out`), and how many of the clips placed cut a locked clip (`cut`)",
            has_held_takes,
            place_held
        ),
        cmd!(noundo "transport.pause", "Pause", [], None, "{}", always, |e, _| { e.transport_requests.push(TransportRequest::Pause); Ok(json!({})) }),
        // The Record buttons: from stop they arm (Record Ready); `transport.record` records now.
        cmd!(noundo "transport.record_ready", "Record Ready", [], None, "{over_edit_locked?: \"keep\"|\"place\"|\"ask\"} — from stop, arms or disarms the transport (Play starts the pass, with this choice over edit-locked clips); while playing or recording, as transport.record", always, |e, p| record(e, p, "transport.record_ready", TransportRequest::RecordReady)),
        cmd!(noundo "transport.half_speed", "Half-Speed Playback", [], Some("Shift+Space"), "{}", always, |e, _| { e.transport_requests.push(TransportRequest::HalfSpeed); Ok(json!({})) }),
        cmd!(noundo "transport.play_selection", "Play Edit", ["Edit", "Selection"], Some("Alt+["), "{}", always, |e, _| { e.transport_requests.push(TransportRequest::PlaySelection); Ok(json!({})) }),
        cmd!(noundo "transport.rtz", "Return to Zero", [], Some("Home"), "{}", always, |e, _| return_to_zero(e)),
        cmd!(noundo "transport.go_to_end", "Go to End", [], Some("End"), "{}", always, |e, _| { let end = e.session().content_end(); move_to(e, end, TransportRequest::GoToEnd(end)) }),
        cmd!(noundo "transport.rewind", "Rewind", [], None, "{seconds?: number} (default: previous bar in Bars|Beats, 16 frames in Feet+Frames, 1 nominal second aligned to a frame in Timecode, otherwise 1 second)", always, |e, p| step(e, p, false)),
        cmd!(noundo "transport.fast_forward", "Fast Forward", [], None, "{seconds?: number} (default: next bar in Bars|Beats, 16 frames in Feet+Frames, 1 nominal second aligned to a frame in Timecode, otherwise 1 second)", always, |e, p| step(e, p, true)),
        cmd!(noundo "transport.locate", "Locate", [], None, "{at: position, cue?: bool} — a locate during a record pass ends the pass there and the transport plays on from `at`. With cue, the move is a move of the edit selection (as Tab's): during a pass the transport stays put and recording goes on, and the selection applies after Stop; otherwise it is a locate", always, |e, p| {
            let at = position_param(e, "transport.locate", p, "at")?.ok_or_else(|| bad("transport.locate", "`at` required"))?.max(0);
            if bool_or(p, "cue", false) { move_to(e, at, TransportRequest::Cue(at)) } else { locate(e, at) }
        }),
        cmd!(noundo "transport.status", "Transport Status", [], None, "{}", always, |e, _| Ok(json!(e.transport))),
    ]
}

/// `transport.record` and `transport.record_ready` (`id`), which `request` stands for.
fn record(e: &mut Engine, p: &Value, id: &str, request: fn(OverEditLocked) -> TransportRequest) -> Result<Value> {
    let over = match p.get("over_edit_locked") {
        None => OverEditLocked::default(),
        Some(v) => v.as_str().and_then(OverEditLocked::parse).ok_or_else(|| bad(id, "`over_edit_locked` must be \"keep\", \"place\" or \"ask\""))?,
    };
    // The call that starts the pass chooses; one that ends it (a punch-out) keeps that choice. The
    // request carries the choice, and the host gives it to the pass when the request starts one: a
    // Stop queued before it ends the running pass first, with that pass's choice.
    let (running, choice) = pass_after_queue(e);
    if !running && !e.transport.recording {
        e.over_edit_locked = over;
    }
    e.transport_requests.push(request(over));
    Ok(json!({"over_edit_locked": if running { choice } else { over }.name()}))
}

/// Whether a record pass runs once the host has taken the requests queued so far, and the choice
/// over edit-locked clips it then has. A Stop, a Pause, Play/Stop, a session reset and whatever moves
/// the transport or starts it over (a locate, Play Edit, Half-Speed) end a pass; a Record ends one or
/// starts one with its own choice. A Record Ready does that too while the transport plays; from stop
/// it arms it with its choice, or disarms it, and the next Play starts the pass.
fn pass_after_queue(e: &Engine) -> (bool, OverEditLocked) {
    let (mut running, mut choice) = (e.transport.recording, e.over_edit_locked);
    let (mut playing, mut ready) = (e.transport.playing, e.transport.record_ready);
    for r in &e.transport_requests {
        match r {
            TransportRequest::Record(over) | TransportRequest::RecordInto(_, over) if !running => {
                (running, choice, playing, ready) = (true, *over, true, false);
            }
            TransportRequest::RecordReady(over) if !running && playing => (running, choice) = (true, *over),
            TransportRequest::RecordReady(over) if !running => {
                ready = !ready;
                if ready {
                    choice = *over;
                }
            }
            // Punched out: the transport plays on.
            TransportRequest::Record(_) | TransportRequest::RecordInto(..) | TransportRequest::RecordReady(_) => running = false,
            TransportRequest::Play | TransportRequest::TogglePlay | TransportRequest::PlayFrom(_) | TransportRequest::PlayRange(_)
                if ready && !playing =>
            {
                (running, playing, ready) = (true, true, false);
            }
            TransportRequest::TogglePlay => (running, playing) = (false, !playing),
            TransportRequest::Stop | TransportRequest::Pause | TransportRequest::ResetSession | TransportRequest::CancelTake => {
                (running, playing, ready) = (false, false, false);
            }
            TransportRequest::Locate(_) | TransportRequest::Step(_) | TransportRequest::GoToEnd(_) | TransportRequest::ReturnToZero => {
                running = false;
            }
            TransportRequest::PlayFrom(_) | TransportRequest::PlaySelection | TransportRequest::PlayRange(_) | TransportRequest::HalfSpeed => {
                (running, playing, ready) = (false, true, false);
            }
            // Play leaves a running pass alone, and so does a Cue: it applies after Stop.
            TransportRequest::Play => playing = true,
            TransportRequest::Cue(_) | TransportRequest::Scrub(_) | TransportRequest::AllNotesOff | TransportRequest::Audition { .. } => {}
        }
    }
    (running, choice)
}

fn held_takes(e: &mut Engine, _: &Value) -> Result<Value> {
    let takes: Vec<Value> = e
        .locked_takes
        .held
        .iter()
        .map(|h| {
            let kind = if h.clip.source().is_some() { "audio" } else { "midi" };
            json!({"track": h.track.0, "start": h.clip.start, "end": h.clip.end(), "kind": kind, "edit_locked": h.locked})
        })
        .collect();
    Ok(json!({"takes": takes}))
}

fn has_held_takes(e: &Engine) -> std::result::Result<(), String> {
    if e.locked_takes.held.is_empty() { Err("no take is held".into()) } else { Ok(()) }
}

fn place_held(e: &mut Engine, _: &Value) -> Result<Value> {
    if e.locked_takes.held.is_empty() {
        return Err(bad("transport.place_held_takes", "no take is held"));
    }
    let done = crate::io::place_held_takes(e);
    Ok(json!({"placed": done.clips.len(), "left_out": done.left_out, "cut": done.cut}))
}

fn step(e: &mut Engine, params: &Value, forward: bool) -> Result<Value> {
    let session = e.session();
    let counter = params.get("seconds").is_none().then_some(session.edit.main_counter);
    let stopped_step = counter.is_some() && !e.transport.playing;
    // An explicit duration still starts at the stopped insertion.
    let position = if counter.is_none() && !e.transport.playing { session.edit.selection.start } else { e.counter_position() };
    let sr = session.sample_rate;
    let rate = session.frame_rate;
    let at = match counter {
        Some(TimeFormat::BarsBeats) => adjacent_bar(session, position.clamp(0, MAX_POSITION), forward),
        Some(TimeFormat::FeetFrames) => {
            // One foot is 16 frames. Preserve the sample offset up to the last sample
            // of the target frame, which can be shorter at fractional rates.
            let position = position.clamp(0, MAX_POSITION);
            let frame = rate.frames_at(position, sr);
            let offset = position - rate.samples_at_frame(frame, sr);
            let target = if forward { frame + 16 } else { frame - 16 };
            let at = (rate.samples_at_frame(target, sr) + offset).min(rate.samples_at_frame(target + 1, sr) - 1);
            if at > MAX_POSITION { position } else { at.max(0) }
        }
        Some(TimeFormat::Timecode) => {
            // Count a nominal second of frames, not a second of wall time. The
            // timecode of sample zero may itself be partway through a frame.
            let position = position.clamp(0, MAX_POSITION);
            let frame = rate.frames_at(position.saturating_add(session.timecode_start), sr);
            let target = if forward { frame + rate.nominal() } else { frame - rate.nominal() };
            let at = rate.samples_at_frame(target, sr).saturating_sub(session.timecode_start);
            if at > MAX_POSITION { position } else { at.max(0) }
        }
        _ => {
            let distance = sr.samples(f64_or(params, "seconds", 1.0).clamp(0.0, 86_400.0));
            if forward { position + distance } else { (position - distance).max(0) }
        }
    };
    let result = move_to(e, at, TransportRequest::Step(at))?;
    // A stopped locate can move the playhead while retaining a containing selection.
    // Only continue that step until a new edit or transport action chooses an origin.
    e.stopped_step_revision = (stopped_step && !e.session().edit.selection.is_empty()).then_some(e.revision);
    Ok(result)
}

fn adjacent_bar(session: &soundcraft_model::Session, position: i64, forward: bool) -> i64 {
    let tempo = &session.tempo;
    let rate = session.sample_rate;
    // As for the musical grid, correct the inverse in sample space: a bar can round to this
    // sample even when the fractional tick is still before it.
    let mut tick = tempo.samples_to_ticks_f(position, rate).floor() as i64;
    if tempo.tick_to_samples(tick, rate) > position {
        tick -= 1;
    } else if tempo.tick_to_samples(tick + 1, rate) <= position {
        tick += 1;
    }
    let bar = bar_start(tempo, tick);
    let start = tempo.tick_to_samples(bar, rate);
    if forward {
        let end = bar + tempo.meter_at_tick(bar).ticks_per_bar();
        // A meter from a saved map may start before the current bar would otherwise end.
        let next_meter = tempo.meters().iter().find(|meter| meter.tick > bar);
        let target = tempo.tick_to_samples(next_meter.map_or(end, |meter| end.min(meter.tick)), rate);
        if target <= MAX_POSITION { target } else { position }
    } else if start < position {
        start
    } else if bar > 0 {
        tempo.tick_to_samples(bar_start(tempo, bar - 1), rate)
    } else {
        0
    }
}

fn bar_start(tempo: &TempoMap, tick: i64) -> i64 {
    // Beat and tick within the bar stay meaningful even if a renumbered display label saturates.
    let beat = tempo.bar_beat_at_tick(tick);
    tick - (beat.beat - 1) * tempo.meter_at_tick(tick).ticks_per_beat() - beat.tick
}

fn locate(e: &mut Engine, at: i64) -> Result<Value> {
    move_to(e, at, TransportRequest::Locate(at))
}

/// Return to Zero. A Record queued before it reads the edit selection only when the host starts
/// its pass: it keeps the selection it was asked with. The selection itself moves now, in order
/// with the commands before and after (and into Restore Last Selection).
fn return_to_zero(e: &mut Engine) -> Result<Value> {
    let asked = e.session().edit.selection;
    for r in &mut e.transport_requests {
        if let TransportRequest::Record(over) = *r {
            *r = TransportRequest::RecordInto(asked, over);
        }
    }
    move_to(e, 0, TransportRequest::ReturnToZero)
}

/// Move the stopped playhead (and an insertion that does not contain it) to `at`, and queue `request` for the host.
fn move_to(e: &mut Engine, at: i64, request: TransportRequest) -> Result<Value> {
    let s = e.session_mut();
    s.edit.playhead = at;
    if s.edit.selection.is_empty() || !s.edit.selection.contains(at) {
        s.edit.selection = soundcraft_time::Range::point(at);
    }
    e.transport_requests.push(request);
    Ok(json!({"at": at}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use soundcraft_time::{FrameRate, Range};

    fn assert_step(e: &mut Engine, from: i64, command: &str, params: Value, to: i64) {
        e.execute("transport.locate", &json!({"at": from})).unwrap();
        assert_step_with_selection(e, command, params, to, Range::point(to));
    }

    fn assert_step_with_selection(e: &mut Engine, command: &str, params: Value, to: i64, selection: Range) {
        e.transport_requests.clear();
        assert_eq!(e.execute(command, &params).unwrap()["at"], to, "{command}");
        assert_eq!(e.session().edit.playhead, to);
        assert_eq!(e.session().edit.selection, selection);
        assert!(matches!(e.transport_requests.as_slice(), [TransportRequest::Step(at)] if *at == to));
    }

    fn quarter_bar_selection() -> Engine {
        let mut e = Engine::default();
        e.session_mut().tempo.set_meter(0, 1, 4).unwrap();
        e.execute("view.main_counter", &json!({"format": "bars_beats"})).unwrap();
        e.execute("transport.locate", &json!({"at": 24_000})).unwrap();
        e.execute("edit.select", &json!({"start": 0, "end": 36_000})).unwrap();
        e.transport.position = 30_000;
        e
    }

    #[test]
    fn stopped_bar_steps_continue_from_the_last_locate_inside_the_selection() {
        let mut e = quarter_bar_selection();
        let selection = Range::new(0, 36_000);
        assert_step_with_selection(&mut e, "transport.fast_forward", json!({}), 24_000, selection);
        e.execute("transport.status", &json!({})).unwrap();
        assert_step_with_selection(&mut e, "transport.fast_forward", json!({}), 48_000, Range::point(48_000));

        let mut e = quarter_bar_selection();
        assert_step_with_selection(&mut e, "transport.fast_forward", json!({}), 24_000, selection);
        assert_step_with_selection(&mut e, "transport.rewind", json!({}), 0, selection);
    }

    #[test]
    fn a_new_edit_or_play_request_resets_the_stopped_bar_step_origin() {
        let mut e = quarter_bar_selection();
        let selection = Range::new(0, 36_000);
        assert_step_with_selection(&mut e, "transport.fast_forward", json!({}), 24_000, selection);
        e.execute("edit.select", &json!({"start": 0, "end": 36_000})).unwrap();
        assert_step_with_selection(&mut e, "transport.fast_forward", json!({}), 24_000, selection);
        e.execute("transport.play", &json!({})).unwrap();
        assert_step_with_selection(&mut e, "transport.fast_forward", json!({}), 24_000, selection);
    }

    #[test]
    fn playing_bar_steps_and_seconds_steps_use_their_existing_origins() {
        let mut e = quarter_bar_selection();
        let selection = Range::new(0, 36_000);
        assert_step_with_selection(&mut e, "transport.fast_forward", json!({}), 24_000, selection);
        assert_step_with_selection(&mut e, "transport.fast_forward", json!({"seconds": 0.25}), 12_000, selection);
        assert_step_with_selection(&mut e, "transport.fast_forward", json!({}), 24_000, selection);
        e.execute("view.main_counter", &json!({"format": "samples"})).unwrap();
        assert_step_with_selection(&mut e, "transport.fast_forward", json!({}), 48_000, Range::point(48_000));

        let mut e = quarter_bar_selection();
        e.transport.playing = true;
        assert_step_with_selection(&mut e, "transport.fast_forward", json!({}), 48_000, Range::point(48_000));
    }

    #[test]
    fn implicit_bars_beats_steps_follow_tempo_and_meter_boundaries() {
        let mut e = Engine::default();
        e.execute("view.main_counter", &json!({"format": "bars_beats"})).unwrap();
        let tempo = &mut e.session_mut().tempo;
        tempo.set_tempo(3_840, 60.0).unwrap();
        tempo.set_meter(7_680, 3, 4).unwrap();

        for (from, previous, next) in [
            (0, 0, 96_000),
            (95_999, 0, 96_000),
            (96_000, 0, 288_000),
            (96_001, 96_000, 288_000),
            (288_000, 96_000, 432_000),
            (300_000, 288_000, 432_000),
            (432_000, 288_000, 576_000),
        ] {
            assert_step(&mut e, from, "transport.rewind", json!({}), previous);
            assert_step(&mut e, from, "transport.fast_forward", json!({}), next);
        }
    }

    #[test]
    fn an_exact_bar_sample_can_be_rounded_down_from_a_fractional_position() {
        let mut e = Engine::default();
        e.execute("session.new", &json!({"sample_rate": 8_000})).unwrap();
        e.execute("view.main_counter", &json!({"format": "bars_beats"})).unwrap();
        let tempo = &mut e.session_mut().tempo;
        tempo.set_tempo(0, 999.0).unwrap();
        tempo.set_meter(0, 1, 64).unwrap();

        // A 1/64 bar is 1/16 of a quarter note, or about 30.030 samples here.
        assert_step(&mut e, 299, "transport.fast_forward", json!({}), 300);
        assert_step(&mut e, 300, "transport.fast_forward", json!({}), 330);
        assert_step(&mut e, 300, "transport.rewind", json!({}), 270);
        assert_step(&mut e, 301, "transport.rewind", json!({}), 300);
    }

    #[test]
    fn implicit_bar_steps_stay_in_the_legal_timeline() {
        let mut e = Engine::default();
        e.execute("view.main_counter", &json!({"format": "bars_beats"})).unwrap();
        let last_bar = MAX_POSITION / 96_000 * 96_000;
        assert_step(&mut e, last_bar - 1, "transport.fast_forward", json!({}), last_bar);
        assert_step(&mut e, last_bar, "transport.fast_forward", json!({}), last_bar);
        assert_step(&mut e, MAX_POSITION, "transport.rewind", json!({}), last_bar);
        assert_step(&mut e, MAX_POSITION, "transport.fast_forward", json!({}), MAX_POSITION);
    }

    #[test]
    fn counters_show_a_stopped_step_inside_a_selection_until_the_origin_changes() {
        let mut e = Engine::default();
        e.execute("view.main_counter", &json!({"format": "feet_frames"})).unwrap();
        e.session_mut().frame_rate = FrameRate::Fps24;
        let select = json!({"start": 0, "end": 36_000});
        e.execute("edit.select", &select).unwrap();
        e.execute("transport.fast_forward", &json!({})).unwrap();
        assert_eq!(e.session().edit.selection, Range::new(0, 36_000));
        assert_eq!(e.counter_position(), 32_000);

        e.execute("edit.select", &select).unwrap();
        assert_eq!(e.counter_position(), 0);
        e.execute("transport.fast_forward", &json!({"seconds": 0.25})).unwrap();
        assert_eq!(e.session().edit.playhead, 12_000);
        assert_eq!(e.counter_position(), 0);
        e.transport.playing = true;
        e.transport.position = 15_000;
        assert_eq!(e.counter_position(), 15_000);
    }

    #[test]
    fn feet_frames_moves_a_foot_from_the_current_offset() {
        let mut e = Engine::default();
        e.execute("view.main_counter", &json!({"format": "feet_frames"})).unwrap();
        e.session_mut().frame_rate = FrameRate::Fps24;
        for from in [64_000, 65_234, 96_000] {
            assert_step(&mut e, from, "transport.rewind", json!({}), from - 32_000);
            assert_step(&mut e, from, "transport.fast_forward", json!({}), from + 32_000);
        }
        assert_step(&mut e, 1_234, "transport.rewind", json!({}), 0);

        // At 29.97 fps a foot is 25,625.6 samples. Three steps must reach
        // frame 48, not three times the rounded length of the first foot.
        e.session_mut().frame_rate = FrameRate::Fps29_97;
        let selection = Range::new(0, 60_000);
        e.execute("edit.select", &json!({"start": 0, "end": 60_000})).unwrap();
        assert_step_with_selection(&mut e, "transport.fast_forward", json!({}), 25_626, selection);
        assert_step_with_selection(&mut e, "transport.fast_forward", json!({}), 51_252, selection);
        assert_step_with_selection(&mut e, "transport.fast_forward", json!({}), 76_877, Range::point(76_877));
        // The last sample of frame 1 must stay in frame 17, which is a sample shorter.
        assert_step(&mut e, 3_203, "transport.fast_forward", json!({}), 28_828);
        assert_step(&mut e, 76_877, "transport.rewind", json!({}), 51_252);
    }

    #[test]
    fn timecode_steps_a_nominal_second_on_the_session_frame_grid() {
        let mut e = Engine::default();
        e.execute("view.main_counter", &json!({"format": "timecode"})).unwrap();
        e.session_mut().frame_rate = FrameRate::Fps29_97Drop;
        e.session_mut().timecode_start = 321;
        // Sample 96,000 is inside frame 60. Frames 30 and 90 begin at
        // absolute samples 48,048 and 144,144, before removing the start offset.
        assert_step(&mut e, 96_000, "transport.rewind", json!({}), 48_048 - 321);
        assert_step(&mut e, 96_000, "transport.fast_forward", json!({}), 144_144 - 321);
        assert_step(&mut e, 96_000, "transport.fast_forward", json!({"seconds": 1}), 144_000);
        assert_step(&mut e, 1_234, "transport.rewind", json!({}), 0);
        e.transport.playing = true;
        e.transport.position = 96_000;
        assert_step_with_selection(&mut e, "transport.fast_forward", json!({}), 144_144 - 321, Range::point(144_144 - 321));
    }

    #[test]
    fn explicit_seconds_and_other_counters_keep_their_steps() {
        let mut e = Engine::default();
        for format in ["bars_beats", "feet_frames", "timecode"] {
            e.execute("view.main_counter", &json!({"format": format})).unwrap();
            assert_step(&mut e, 96_000, "transport.rewind", json!({"seconds": 0.5}), 72_000);
            assert_step(&mut e, 96_000, "transport.fast_forward", json!({"seconds": 1}), 144_000);
        }

        for format in ["min_secs", "timecode", "samples"] {
            e.execute("view.main_counter", &json!({"format": format})).unwrap();
            assert_step(&mut e, 96_000, "transport.rewind", json!({}), 48_000);
            assert_step(&mut e, 96_000, "transport.fast_forward", json!({}), 144_000);
        }
    }
}
