//! MIDI input devices: opening them, following hotplug, and turning what is played during a
//! record pass into MIDI clips.

use super::{Range, Samples, SoundApp, TrackId, json};
use soundcraft_engine::io::{MidiLeft, MidiPass, MidiRecordInput, MidiRecording, MidiTakeEvent, MidiTakePart};
use soundcraft_playback::midi::{MidiInputs, RecordedMidi};

impl SoundApp {
    /// Whether a MIDI input port is open.
    pub(crate) fn midi_connected(&self) -> bool {
        self.midi_inputs.as_ref().is_some_and(|m| m.feed().connected() > 0)
    }

    /// Hand the MIDI inputs to a (new) audio engine.
    pub(crate) fn attach_midi(&self, player: &soundcraft_playback::Player) {
        if let Some(m) = &self.midi_inputs {
            // A pass the old engine never confirmed is not this one's to answer: it starts idle.
            m.feed().forgive_passes();
            player.set_midi(std::sync::Arc::clone(m.feed()));
        }
    }

    /// Whether the audio engine still owes the confirmation of an earlier record pass
    /// ([`Self::await_midi_capture`] gave up on it): a pass that records MIDI waits for it
    /// (`MidiFeed::pass_owed` says why).
    pub(crate) fn midi_pass_pending(&self) -> bool {
        self.midi_inputs.as_ref().is_some_and(|m| m.feed().pass_owed())
    }

    /// A record pass starts: whatever was played before is not part of it. `start` is where the
    /// transport starts for it, `None` when it is running already.
    pub(crate) fn begin_midi_take(&mut self, start: Option<Samples>) {
        if let Some(m) = &self.midi_inputs {
            m.feed().take_recorded(&mut self.midi_take);
            m.feed().take_recorded_lost();
        }
        self.midi_take.clear();
        self.midi_take_lost = 0;
        self.midi_take_inputs = soundcraft_engine::io::midi_record_inputs(&self.engine);
        self.midi_take_changes = MidiTakeChanges::default();
        track_sounding(&mut self.midi_take_changes.sounding, self.engine.session(), 0);
        // From here on what is played belongs to the pass, also what the audio engine takes in
        // before it hears of the pass or has started the transport for it.
        if let Some(m) = &self.midi_inputs {
            match start {
                Some(at) => m.feed().begin_pass_from(at),
                None => m.feed().begin_pass(),
            }
        }
    }

    /// The record pass whose MIDI take was just begun from stop does not start after all.
    pub(crate) fn cancel_midi_take(&self) {
        if let Some(m) = &self.midi_inputs {
            m.feed().cancel_pass();
        }
    }

    /// A record pass is about to be stopped: its number on the MIDI feed, when there is MIDI to
    /// wait for. The audio engine is told to stop recording with it
    /// (`Player::end_recording`) and answers for that pass alone ([`Self::await_midi_capture`]).
    ///
    /// That is decided by what the pass set out to record, not by the devices connected now: a
    /// pass whose last device was unplugged before Stop still has its notes on the way to the
    /// take, and the engine still has to say it is done with it before another pass starts.
    pub(crate) fn end_midi_pass(&self) -> Option<u64> {
        let feed = self.midi_inputs.as_ref()?.feed();
        let tracks = self.midi_take_inputs.len() + self.midi_take_changes.spans.len();
        midi_pass_waits(self.player.is_some(), tracks).then(|| feed.end_pass())
    }

    /// After the audio engine was told to stop recording: wait until it has written down the MIDI
    /// played up to the stop of `pass`, so that a note pressed just before Stop is in the clip.
    /// That takes one audio callback (milliseconds). An audio device that has stopped calling
    /// back never answers; the wait gives up after a tenth of a second and the take is built
    /// from what is there. False when it gave up: the take may lack its last notes. The answer
    /// to an earlier pass that comes in late does not count for this one.
    pub(crate) fn await_midi_capture(&self, pass: Option<u64>) -> bool {
        let (Some(pass), Some(m)) = (pass, &self.midi_inputs) else { return true };
        #[cfg(not(target_arch = "wasm32"))]
        {
            let start = std::time::Instant::now();
            while !m.feed().captured(pass) && start.elapsed() < std::time::Duration::from_millis(100) {
                if let Some(p) = &self.player {
                    p.send_waiting();
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            m.feed().captured(pass)
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (pass, m);
            true
        }
    }

    /// Where the playhead the player heard stood when the audio engine confirmed the end of `pass`
    /// ([`Self::await_midi_capture`]): the stop position that goes with the take it wrote, with
    /// the render position of the same moment.
    /// `None` when it did not confirm, or there was no MIDI to wait for.
    pub(crate) fn midi_pass_stopped_at(&self, pass: Option<u64>) -> Option<PassStop> {
        let (feed, pass) = (self.midi_inputs.as_ref()?.feed(), pass?);
        Some(PassStop { heard: feed.stopped_at(pass)?, rendered: feed.stopped_rendered_at(pass)? })
    }

    /// After the command `id`: a track it put in or out of record (or gave another input) during a
    /// pass starts or ends its MIDI take now, not at the next frame.
    pub(crate) fn follow_midi_record_command(&mut self, id: &str) {
        if self.engine.transport.recording && !id.starts_with("transport.") {
            self.follow_midi_record_changes(false);
        }
    }

    /// During a record pass, follow the MIDI and instrument tracks put in or taken out of record,
    /// or given another MIDI input, since the last look: a track put in record records from now;
    /// one taken out ends its take now; one given another input ends its take now and records
    /// again once it is taken out of record and put back. (Audio tracks cannot change during a
    /// pass: the commands refuse it.) Runs after every command during a pass, so a change counts
    /// from when it was made, and every frame, before the transport requests.
    ///
    /// The moment of a change is where the player hears the playhead now, as the entries of the
    /// take are placed, and the take first collects what the audio engine wrote down so far, so
    /// that everything played before the change comes before it in the take.
    ///
    /// `to_player`: the frame's look, right before the player gets the session as it is now.
    /// Only then does the take follow which tracks play their input, and through which input: the
    /// player plays what it got, not the changes made in between. A track taken out of record and
    /// put back in before the next frame went on sounding its held keys.
    pub(crate) fn follow_midi_record_changes(&mut self, to_player: bool) {
        if !self.engine.transport.recording {
            return;
        }
        self.collect_midi_take();
        let looped = self.midi_pass_loop();
        let (pos, lag) = match &self.player {
            Some(p) => (p.position(), p.heard_lag(self.engine.session().sample_rate.hz())),
            None => (self.engine.transport.position, 0),
        };
        let changes = &mut self.midi_take_changes;
        // The playhead going back in a loop pass: the loop went round. The take marks a round
        // only with the next entry it writes, so it may not have the mark yet. (A move of the
        // transport ends the pass, so it is never the reason.)
        if looped.is_some() && changes.playhead.is_some_and(|before| pos < before) {
            changes.rounds = changes.rounds.saturating_add(1);
        }
        changes.playhead = Some(pos);
        let (heard, wraps) = heard_at(pos, lag, looped, changes.rounds, self.record_start);
        let live = soundcraft_engine::io::midi_record_inputs(&self.engine);
        let now = MidiTakePoint { at: heard, entry: self.midi_take.len(), wraps };
        if to_player {
            track_sounding(&mut changes.sounding, self.engine.session(), now.entry);
        }
        changes.input_ended.retain(|t| live.iter().any(|l| l.track == *t));
        // Whether the take from `input` goes on: false ends it here. The filter and Input Quantize
        // stay as they were when the take started.
        let goes_on = |input: &MidiRecordInput, ended: &mut Vec<TrackId>| match live.iter().find(|l| l.track == input.track) {
            Some(now) if now.route == input.route => true,
            Some(_) => {
                ended.push(input.track);
                false
            }
            None => false,
        };
        let mut ended_from_start = Vec::new();
        self.midi_take_inputs.retain(|input| {
            let on = goes_on(input, &mut changes.input_ended);
            if !on {
                if let Some(w) = &self.autosaver {
                    w.midi_left(input.track, MidiLeft { at: now.at, entry: now.entry, wraps: now.wraps });
                }
                ended_from_start.push(MidiTakeSpan { input: input.clone(), from: None, to: Some(now), sounding: 0, heard: Vec::new() });
            }
            on
        });
        for span in changes.spans.iter_mut().filter(|s| s.to.is_none()) {
            if !goes_on(&span.input, &mut changes.input_ended) {
                span.to = Some(now);
            }
        }
        changes.spans.extend(ended_from_start);
        for input in live {
            let track = input.track;
            let recording =
                self.midi_take_inputs.iter().any(|i| i.track == track) || changes.spans.iter().any(|s| s.input.track == track && s.to.is_none());
            if !recording && !changes.input_ended.contains(&track) {
                let (sounding, heard) =
                    changes.sounding.iter().find(|s| s.track == track).map_or((now.entry, Vec::new()), |s| (s.since, s.inputs.clone()));
                changes.spans.push(MidiTakeSpan { input, from: Some(now), to: None, sounding, heard });
            }
        }
    }

    /// Turn the MIDI played during the pass into clips on the MIDI and instrument tracks that
    /// were recording it: those record-enabled when it started, over the whole pass, and those
    /// whose take started or ended during it ([`Self::follow_midi_record_changes`]), over their
    /// part of it, each part a clip of its own (in a loop pass, the parts of one track are one
    /// clip over the loop). These are the tracks the end of the pass waited for
    /// ([`Self::end_midi_pass`]). The pass is one undo step. `with_audio`: audio takes of this
    /// pass already made its undo step. `confirmed`: the audio engine said it had written down everything
    /// played up to the stop ([`Self::await_midi_capture`]). `pass`: whether it was a loop pass,
    /// and where that stopped inside the loop; keys still down end there. `limit`: the punch-out,
    /// past which a pass in a line keeps nothing ([`span_keeping_captured`]). Returns how many
    /// clips, and what to tell the user when the take is not complete.
    pub(crate) fn finish_midi_take(
        &mut self,
        range: Range,
        limit: Option<Samples>,
        with_audio: bool,
        confirmed: bool,
        pass: MidiPass,
    ) -> (usize, Option<String>) {
        let Some(m) = &self.midi_inputs else { return (0, None) };
        let feed = m.feed();
        let known = self.midi_take.len();
        feed.take_recorded(&mut self.midi_take);
        // Events the audio thread could not hand over (this thread fell behind).
        let uncollected = self.midi_take_lost.saturating_add(u64::from(feed.take_recorded_lost()));
        self.midi_take_lost = 0;
        let events: Vec<MidiTakeEvent> = self.midi_take.drain(..).map(|e| take_event(&e)).collect();
        let devices = device_names(m);
        let pass = pass_with_known_stop(pass, uncollected);
        // Stopped before the audio engine had started the transport: there is no take, and the
        // keys pressed meanwhile make no clip over what the range holds.
        let events = if feed.stopped_before_it_ran() { Vec::new() } else { events };
        let range = span_keeping_captured(range, pass, limit, &events);
        let inputs = std::mem::take(&mut self.midi_take_inputs);
        let kept_for_recovery = !inputs.is_empty();
        let take = soundcraft_engine::io::add_midi_recording_from(&mut self.engine, range, pass, &events, &devices, &inputs, with_audio);
        let (mut clips, mut gaps) = (take.clips.len(), take.gaps);
        let spans = std::mem::take(&mut self.midi_take_changes).spans;
        match pass {
            // A pass in a line: each span over its own stretch of the timeline, a clip of its own.
            MidiPass::Linear => {
                for span in spans {
                    let from = span.from.map_or(range.start, |p| p.at.max(range.start).min(range.end));
                    let part = Range::new(from, span.to.map_or(range.end, |p| p.at.max(from).min(range.end)));
                    let same_pass = with_audio || clips > 0;
                    // A span that started during the pass: a key held into it is recorded from
                    // its start only when the track was sounding it then.
                    let held;
                    let events = match span.from {
                        Some(start) => {
                            held = [heard_before(&events, &span, &devices), events.get(start.entry..).unwrap_or_default().to_vec()].concat();
                            &held[..]
                        }
                        None => &events[..],
                    };
                    let input = [span.input];
                    let take = soundcraft_engine::io::add_midi_recording_from(&mut self.engine, part, pass, events, &devices, &input, same_pass);
                    clips += take.clips.len();
                    gaps = gaps.max(take.gaps);
                }
            }
            // A loop pass goes round the same stretch: a span keeps the entries played while it
            // was recording, and the marks of the rounds up to its end. A span that ended during
            // the pass ends the keys still down there, in the round it ended in. The spans of one
            // track are one clip over the loop.
            MidiPass::Loop { marked, .. } => {
                let kept: Vec<Vec<MidiTakeEvent>> = spans.iter().map(|span| loop_span_events(&events, span, &devices)).collect();
                let parts: Vec<MidiTakePart<'_>> = spans
                    .iter()
                    .zip(&kept)
                    .map(|(span, events)| MidiTakePart {
                        input: &span.input,
                        pass: match span.to {
                            Some(end) => pass_with_known_stop(MidiPass::Loop { stopped: Some(end.at), marked }, uncollected),
                            None => pass,
                        },
                        events,
                    })
                    .collect();
                let same_pass = with_audio || clips > 0;
                let take = soundcraft_engine::io::add_midi_recording_parts(&mut self.engine, range, &parts, &devices, same_pass);
                clips += take.clips.len();
                gaps = gaps.max(take.gaps);
            }
        }
        if let Some(w) = &self.autosaver {
            // What was played since the last frame, too: until the clips are autosaved its file is all there is.
            let stopped = match pass {
                // Not known where: the keys still down were held to the end of the loop.
                MidiPass::Loop { stopped, .. } => stopped.unwrap_or(range.end),
                MidiPass::Linear => range.end,
            };
            if kept_for_recovery {
                w.midi_state(uncollected, matches!(pass, MidiPass::Loop { .. }).then_some(range));
                w.midi_played(events.get(known..).unwrap_or_default().to_vec(), stopped);
            }
            w.midi_placed();
        }
        (clips, midi_take_problem(gaps, uncollected, confirmed))
    }

    /// Keep what is played in the pass that just started beside the autosave, where a recovery
    /// finds it after a crash: until Stop it is in no clip.
    pub(crate) fn autosave_midi_take(&mut self, pass: Option<Samples>) {
        let looped = loop_of_pass(pass, self.punch, self.record_start, self.play_loop);
        self.midi_playhead = PassPlayhead { looped, loop_recording: pass.is_some(), told: (0, looped), ..PassPlayhead::default() };
        let (Some(w), Some(m)) = (&self.autosaver, &self.midi_inputs) else { return };
        if self.autosave_dir.is_none() || self.midi_take_inputs.is_empty() {
            return;
        }
        w.begin_midi(MidiRecording {
            start: self.record_start.saturating_sub(self.record_heard_lag).max(0),
            punch: self.punch,
            looped,
            devices: device_names(m),
            inputs: self.midi_take_inputs.clone(),
        });
    }

    /// Open the MIDI inputs once, hand them to the audio engine, and keep following devices that
    /// are plugged in or removed. Collects what is played while recording.
    pub(crate) fn service_midi(&mut self, now: f64) {
        let Some(p) = &self.player else { return };
        match &mut self.midi_inputs {
            None => {
                let m = MidiInputs::open(self.ui.midi_inputs_off.clone());
                p.set_midi(std::sync::Arc::clone(m.feed()));
                self.midi_inputs = Some(m);
                self.midi_scan_at = now;
            }
            Some(m) => {
                if (now - self.midi_scan_at).abs() >= 2.0 {
                    self.midi_scan_at = now;
                    m.rescan();
                }
            }
        }
        if self.engine.transport.recording {
            self.collect_midi_take();
        }
    }

    /// Collect into the take what the audio engine wrote down of the current pass so far.
    fn collect_midi_take(&mut self) {
        let Some(m) = &self.midi_inputs else { return };
        let known = self.midi_take.len();
        self.midi_playhead.goes_round(self.play_loop);
        let position = || self.player.as_ref().map_or(self.engine.transport.position, |p| p.position());
        let playhead = self.midi_playhead.collect(&mut self.midi_take, |take| m.feed().take_recorded(take), position);
        // A recovery places the tracks in record since the pass started. Once the last of them is
        // taken out, nothing more is theirs, and their take ends there.
        self.midi_take_lost = self.midi_take_lost.saturating_add(u64::from(m.feed().take_recorded_lost()));
        if let Some(w) = self.autosaver.as_ref().filter(|_| !self.midi_take_inputs.is_empty()) {
            let state = (self.midi_take_lost, self.midi_playhead.looped);
            if std::mem::replace(&mut self.midi_playhead.told, state) != state {
                w.midi_state(state.0, state.1);
            }
            w.midi_played(self.midi_take.iter().skip(known).map(take_event).collect(), playhead);
        }
        // A take longer than the engine keeps: say so instead of growing without end.
        let most = soundcraft_engine::io::MAX_MIDI_TAKE_EVENTS;
        if self.midi_take.len() > most {
            self.midi_take_lost = self.midi_take_lost.saturating_add((self.midi_take.len() - most) as u64);
            self.midi_take.truncate(most);
        }
    }

    /// The loop the current record pass goes round: the loop of loop recording, or the loop that
    /// was playing when recording was punched in.
    pub(crate) fn midi_pass_loop(&self) -> Option<Range> {
        self.take_plan.as_ref().map_or(self.play_loop, |plan| loop_of_pass(plan.pass, plan.punch, plan.start, self.play_loop))
    }

    /// Use or ignore a MIDI input port. Remembered in the UI prefs.
    pub fn set_midi_input_enabled(&mut self, name: &str, on: bool) {
        if let Some(m) = &mut self.midi_inputs {
            m.set_enabled(name, on);
            self.ui.midi_inputs_off = m.disabled().to_vec();
        }
        // The session's own record of the devices in use follows the switch. The engine's command
        // directly: `setup.midi_input_devices` in the app comes back here.
        let _ = self.engine.execute("setup.midi_input_devices", &json!({ if on { "enable" } else { "disable" }: [name] }));
    }

    /// `setup.midi_input_devices` in the app: switches the named devices as the Playback Engine's
    /// switches do (kept in the prefs, so a device switched off stays off when it is plugged in
    /// again), and replies with the session's list and the devices' state. Without MIDI input
    /// (`applied: false`) only the session's list changes, as headless.
    pub(crate) fn midi_input_devices_command(&mut self, p: &serde_json::Value) -> Result<serde_json::Value, String> {
        for (key, on) in [("enable", true), ("disable", false)] {
            let names: Vec<String> = p
                .get(key)
                .and_then(serde_json::Value::as_array)
                .map(|a| a.iter().filter_map(|n| n.as_str()).take(64).map(str::to_string).collect())
                .unwrap_or_default();
            for name in names.iter().filter(|n| !n.trim().is_empty()) {
                self.set_midi_input_enabled(name, on);
            }
        }
        let mut out = self.engine.execute("setup.midi_input_devices", &json!({})).map_err(|e| e.to_string())?;
        out["applied"] = json!(self.midi_inputs.is_some());
        out["ports"] = json!(
            self.midi_inputs.as_ref().map(|m| m
                .ports()
                .iter()
                .map(|p| json!({"name": p.name, "enabled": p.enabled, "open": p.open}))
                .collect::<Vec<_>>())
        );
        Ok(out)
    }
}

/// The MIDI takes of a record pass that start or end during it.
#[derive(Default)]
pub(crate) struct MidiTakeChanges {
    spans: Vec<MidiTakeSpan>,
    /// Tracks whose take ended when their input changed: they stay out of this pass until they
    /// are taken out of record and put back.
    input_ended: Vec<TrackId>,
    /// Where the playhead stood at the last look.
    playhead: Option<Samples>,
    /// How often the playhead went round the loop of a loop pass since it started.
    rounds: u32,
    /// The MIDI and instrument tracks that play their input now (in record or input
    /// monitoring), as the player was last given the session.
    sounding: Vec<Sounding>,
}

/// A MIDI or instrument track that plays its input ([`MidiTakeChanges::sounding`]).
struct Sounding {
    track: TrackId,
    /// The first entry of the take since which it does.
    since: usize,
    /// The inputs it played through since then, each from the first entry it took.
    inputs: Vec<(usize, soundcraft_model::Route)>,
}

/// A MIDI take of one track over part of a record pass, from its input.
struct MidiTakeSpan {
    /// The track with the input, recording filter and Input Quantize it had when the take started.
    input: MidiRecordInput,
    /// Where it started; `None`: with the pass.
    from: Option<MidiTakePoint>,
    /// Where it ended; `None`: with the pass.
    to: Option<MidiTakePoint>,
    /// For a span that started during the pass: the first entry of the take since which the
    /// track played its input without a break up to `from`. A key pressed from there and still
    /// down at `from` sounds there and is recorded from it; one pressed before does not.
    sounding: usize,
    /// The inputs the track played through from `sounding` up to `from`, each from the first entry
    /// it took: a key one of them did not take did not sound, or stopped sounding.
    heard: Vec<(usize, soundcraft_model::Route)>,
}

/// A moment of a record pass: where the player heard the playhead, how many entries the take
/// held, and how often a loop pass had gone round.
#[derive(Clone, Copy)]
struct MidiTakePoint {
    at: Samples,
    entry: usize,
    wraps: u32,
}

/// Where the player hears the playhead at `pos` with `lag` of output latency, as the entries of
/// a take are placed, and how often it heard the loop go round, when the playhead went round it
/// `rounds` times since the pass started at `started`. Just after the playhead went round, the
/// player still hears a round before: as many rounds back as the latency reaches behind the loop
/// start, and not further back than the rounds counted. A position no round back reaches is in
/// the pre-roll, or was not heard in the pass yet: then it counts as where the pass started, or
/// as the loop start for a pass punched in later in the loop.
fn heard_at(pos: Samples, lag: Samples, looped: Option<Range>, rounds: u32, started: Samples) -> (Samples, u32) {
    let at = pos.saturating_sub(lag.max(0));
    match looped {
        Some(l) if !l.is_empty() && at < l.start => {
            let len = l.len();
            let behind = u32::try_from(l.start.saturating_sub(at).saturating_add(len - 1) / len).unwrap_or(u32::MAX);
            match behind.min(rounds) {
                0 => (at.max(started.min(l.start)), rounds),
                back => (at.saturating_add(i64::from(back).saturating_mul(len)).max(l.start), rounds - back),
            }
        }
        _ => (at, rounds),
    }
}

/// Follow which MIDI and instrument tracks of `session` play their input now, as the mixer
/// decides it ([`soundcraft_mix::midi_thru`]), and through which input, in `sounding`: a track
/// that starts to is listed from `entry`, one that stops is dropped (its notes ended then), and
/// one given another input notes it from `entry` (the mixer lets go of the keys it does not take).
fn track_sounding(sounding: &mut Vec<Sounding>, session: &soundcraft_model::Session, entry: usize) {
    let plays = |t: &soundcraft_model::Track| t.kind.is_midi() && soundcraft_mix::midi_thru(t);
    sounding.retain(|s| session.track(s.track).is_some_and(plays));
    for t in session.tracks.iter().filter(|t| plays(t)) {
        match sounding.iter_mut().find(|s| s.track == t.id) {
            Some(s) => {
                if s.inputs.last().is_none_or(|(_, input)| *input != t.mixer.input) {
                    s.inputs.push((entry, t.mixer.input.clone()));
                }
            }
            None => sounding.push(Sounding { track: t.id, since: entry, inputs: vec![(entry, t.mixer.input.clone())] }),
        }
    }
}

/// The entries of the take from where `span`'s track went on sounding its input
/// ([`MidiTakeSpan::sounding`]) up to the start of `span`, without the keys pressed there that an
/// input the track played through from then on did not take, as the mixer goes by them: such a
/// key did not sound through the track, or stopped sounding when the input changed. `devices`
/// names the devices of the entries.
fn heard_before(events: &[MidiTakeEvent], span: &MidiTakeSpan, devices: &[String]) -> Vec<MidiTakeEvent> {
    let end = span.from.map_or(0, |p| p.entry).min(events.len());
    let begin = span.sounding.min(end);
    events[begin..end]
        .iter()
        .enumerate()
        .filter(|(i, e)| {
            if e.status & 0xF0 != 0x90 || e.data2 & 0x7F == 0 || matches!(e.status, MidiTakeEvent::WRAP | MidiTakeEvent::LOST) {
                return true;
            }
            let at = begin + i;
            let device = devices.get(usize::from(e.device)).map(String::as_str);
            // Each input up to the next change; those that ended before the key was pressed do not count.
            span.heard
                .iter()
                .enumerate()
                .filter(|(k, _)| span.heard.get(k + 1).is_none_or(|(next, _)| *next > at))
                .all(|(_, (_, input))| soundcraft_model::MidiInput::of(input).accepts(device, e.status & 0x0F))
        })
        .map(|(_, e)| *e)
        .collect()
}

/// The entries of a loop pass that belong to `span`: those written while it recorded, and the
/// marks of lost input and of the rounds before its end. A key the track was sounding when the
/// span started and still down then is pressed again there, in the round it started in. When
/// the loop went round before the span ended and the take has no mark for it yet (it marks a
/// round with the next entry), the marks it lacks are added, so the keys still down end in the
/// round the span ended in.
fn loop_span_events(events: &[MidiTakeEvent], span: &MidiTakeSpan, devices: &[String]) -> Vec<MidiTakeEvent> {
    let wrap = |at| MidiTakeEvent { at, device: u8::MAX, status: MidiTakeEvent::WRAP, data1: 0, data2: 0 };
    let (from, to) = (span.from.map_or(0, |p| p.entry), span.to.map_or(usize::MAX, |p| p.entry));
    let marker = |e: &MidiTakeEvent| matches!(e.status, MidiTakeEvent::WRAP | MidiTakeEvent::LOST);
    let mut kept: Vec<MidiTakeEvent> =
        events.iter().enumerate().filter(|(i, e)| (from..to).contains(i) || (*i < to && marker(e))).map(|(_, e)| *e).collect();
    if let Some(start) = span.from {
        let before = events.get(..start.entry).unwrap_or(events);
        let held = keys_down(&heard_before(events, span, devices));
        if !held.is_empty() {
            // After the marks of the rounds up to the start: those the take had then, and those
            // it wrote after it, or added here when it wrote none.
            let mut at = before.iter().filter(|e| marker(e)).count();
            let marked = before.iter().filter(|e| e.status == MidiTakeEvent::WRAP).count();
            let mut owed = usize::try_from(start.wraps).unwrap_or(usize::MAX).saturating_sub(marked);
            while owed > 0 && at < kept.len() {
                owed -= usize::from(kept[at].status == MidiTakeEvent::WRAP);
                at += 1;
            }
            if owed > 0 {
                kept.extend(std::iter::repeat_n(wrap(start.at), owed));
                at = kept.len();
            }
            kept.splice(at..at, held.into_iter().map(|e| MidiTakeEvent { at: start.at, ..e }));
        }
    }
    if let Some(end) = span.to {
        let marked = kept.iter().filter(|e| e.status == MidiTakeEvent::WRAP).count();
        let missing = usize::try_from(end.wraps).unwrap_or(usize::MAX).saturating_sub(marked);
        kept.extend(std::iter::repeat_n(wrap(end.at), missing));
    }
    kept
}

/// The keys still down after `events`, as the entries that pressed them. Lost input ends the
/// keys of its device.
fn keys_down(events: &[MidiTakeEvent]) -> Vec<MidiTakeEvent> {
    let key = |e: &MidiTakeEvent| (e.device, e.status & 0x0F, e.data1 & 0x7F);
    let mut down: Vec<MidiTakeEvent> = Vec::new();
    for e in events {
        if e.status == MidiTakeEvent::LOST {
            down.retain(|d| e.device != u8::MAX && e.device != d.device);
        } else if matches!(e.status & 0xF0, 0x80 | 0x90) {
            down.retain(|d| key(d) != key(e));
            if e.status & 0xF0 == 0x90 && e.data2 & 0x7F > 0 {
                down.push(*e);
            }
        }
    }
    down
}

/// Where the playhead of a record pass is, said in the same round of its loop as the newest entry of
/// the take: a recovery ends the keys still down there.
#[derive(Default)]
pub(crate) struct PassPlayhead {
    /// The loop the pass goes round.
    looped: Option<Range>,
    /// That is the one of loop recording: a new start of playback doesn't change it.
    loop_recording: bool,
    /// The events lost and the loop, as the autosave was last told.
    told: (u64, Option<Range>),
    last: Option<Samples>,
    /// The playhead went round and the take has no mark of it yet: that comes with the next entry.
    ahead: bool,
}

impl PassPlayhead {
    /// Playback goes round `playing` now: a pass that isn't loop recording goes with it, as at Stop ([`loop_of_pass`]).
    fn goes_round(&mut self, playing: Option<Range>) {
        if !self.loop_recording {
            self.looped = playing;
        }
    }

    /// Take what the audio engine wrote down (`drain`), then read where the playhead is (`position`).
    /// The engine puts the mark of a new round in the take after the playhead went round, so a position
    /// read before the entries could be one of the round before. One in a round the take has no mark of
    /// says nothing about the newest entry's round, except that this was played to its end.
    fn collect(&mut self, take: &mut Vec<RecordedMidi>, drain: impl FnOnce(&mut Vec<RecordedMidi>), position: impl FnOnce() -> Samples) -> Samples {
        let known = take.len();
        drain(take);
        let now = position();
        if take.iter().skip(known).any(RecordedMidi::is_wrap) {
            self.ahead = false;
        } else if self.last.is_some_and(|last| now < last) {
            self.ahead = true;
        }
        self.last = Some(now);
        self.looped.filter(|_| self.ahead).map_or(now, |l| l.end)
    }

    /// The playhead was moved: where it goes on, even further back, is no new round, and the engine puts
    /// no mark in the take any more for one it went round before.
    pub(crate) fn located(&mut self) {
        self.last = None;
        self.ahead = false;
    }
}

/// Whether the end of a record pass waits for the audio engine's answer: there is an engine
/// (without one nothing takes MIDI in), and `tracks` MIDI or instrument tracks recorded during
/// the pass, from its start or from when they were put in record. How many devices are connected at Stop does not count.
fn midi_pass_waits(engine: bool, tracks: usize) -> bool {
    engine && tracks > 0
}

/// `pass` without the stop position of a loop pass when `uncollected` recorded entries never
/// reached the take. One of them may be the mark of the loop going round: the stop position
/// would then be read in the wrong round, and a key held to the stop would end early. Without
/// it the keys still down are held to the end of the loop.
fn pass_with_known_stop(pass: MidiPass, uncollected: u64) -> MidiPass {
    match pass {
        MidiPass::Loop { marked, .. } if uncollected > 0 => MidiPass::Loop { stopped: None, marked },
        pass => pass,
    }
}

/// What the audio engine wrote down, as the engine crate takes it.
fn take_event(e: &RecordedMidi) -> MidiTakeEvent {
    let status = if e.is_lost() {
        MidiTakeEvent::LOST
    } else if e.is_wrap() {
        MidiTakeEvent::WRAP
    } else {
        e.status
    };
    MidiTakeEvent { at: e.at, device: e.port, status, data1: e.data1, data2: e.data2 }
}

/// The names of the MIDI devices by port.
fn device_names(m: &MidiInputs) -> Vec<String> {
    (0..soundcraft_mix::MAX_MIDI_PORTS).map(|i| u8::try_from(i).ok().and_then(|i| m.feed().ports().name(i)).unwrap_or_default().to_string()).collect()
}

/// The loop a record pass goes round: with loop recording it is `pass` samples long and starts at the
/// punch-in, after the pre-roll, or without one where the pass `started`. A pass punched in while a
/// loop was playing goes on round that one (`playing`).
pub(crate) fn loop_of_pass(pass: Option<Samples>, punch: Option<Range>, started: Samples, playing: Option<Range>) -> Option<Range> {
    let looped = pass.map(|len| {
        let start = punch.map_or(started, |range| range.start);
        Range::new(start, start.saturating_add(len))
    });
    looped.or(playing)
}

/// Where the MIDI of a record pass goes and how the pass ran over that range. `looped` is the
/// loop the pass recorded over: the loop of loop recording, or the loop that was playing when
/// recording was punched in (the playhead goes on round it, so the take is a loop take though
/// the audio is laid out in a line). `stopped` is where the audio engine said the pass stopped,
/// with its confirmation: the heard position, and the render position (how far the transport
/// had got) at that moment. Playback may have gone on since, so `stopped_at`, read later, can be
/// further on; it is used when the engine gave no answer. Otherwise the pass ran in a line, over
/// the punch range or from where it started to where it stopped (an event recorded at the stop
/// position is still kept: [`span_keeping_captured`]).
pub(crate) fn midi_take_span(
    looped: Option<Range>,
    punch: Option<Range>,
    started: Samples,
    stopped_at: Samples,
    stopped: Option<PassStop>,
) -> (Range, MidiPass) {
    match looped {
        Some(l) => (l, MidiPass::Loop { stopped: stopped.map(|s| s.heard), marked: true }),
        // A punch stopped before its end (Stop, or Record pressed again) replaces only what it
        // ran over: the take ends at the stop, so the notes after it stay and a key held at the
        // stop ends there. One stopped before the punch began keeps nothing. One whose transport
        // had reached the punch-out ran to its end and covers the whole range, though the heard
        // position is still an output latency short of it.
        None => match punch {
            Some(p) => {
                let end = match stopped {
                    Some(s) if s.rendered >= p.end => p.end,
                    Some(s) => s.heard,
                    None => stopped_at,
                };
                (Range::new(p.start, end.min(p.end).max(p.start)), MidiPass::Linear)
            }
            // `started` is a heard position too: the pass runs from there to the heard stop.
            None => (Range::new(started, stopped.map_or(stopped_at, |s| s.heard).max(started)), MidiPass::Linear),
        },
    }
}

/// `range`, the span of a pass in a line, made to keep what the pass captured. Its end, the
/// confirmed stop, is exclusive, and the heard position it was read at can be the position of the
/// last event recorded (the output latency grew in between): the range then ends just after the
/// last event, never past `limit` (the punch-out). Events before the stop leave the end where it
/// was. An empty range (stopped at or before the punch-in) grows only for an event at its start:
/// what was played before it stays out. A loop take covers its loop.
pub(crate) fn span_keeping_captured(range: Range, pass: MidiPass, limit: Option<Samples>, events: &[MidiTakeEvent]) -> Range {
    if pass != MidiPass::Linear {
        return range;
    }
    let limit = limit.unwrap_or(Samples::MAX);
    let last = events.iter().filter(|e| e.status != MidiTakeEvent::WRAP && e.at >= range.start && e.at < limit).map(|e| e.at.saturating_add(1)).max();
    Range::new(range.start, last.map_or(range.end, |l| l.max(range.end)))
}

/// Where the audio engine said a record pass stopped, when it confirmed the pass: the playhead
/// the player heard, and the render position, how far the transport had got
/// (`MidiFeed::stopped_at`, `MidiFeed::stopped_rendered_at`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PassStop {
    pub heard: Samples,
    pub rendered: Samples,
}

/// Where a record pass that plays on in a line stopped, from the audio engine's position
/// (`None`: no engine) and the UI's copy of it, which is a frame behind: the later of the two.
/// (A pass that recorded MIDI gets its stop position from the audio engine's confirmation
/// instead when it came: `SoundApp::midi_pass_stopped_at`.)
pub(crate) fn pass_stop(engine: Option<Samples>, ui: Samples) -> Samples {
    engine.map_or(ui, |at| at.max(ui))
}

/// What to tell the user about a MIDI take that is not complete: input was dropped at `gaps`
/// places, `uncollected` recorded events never reached this thread, or the audio engine did not
/// confirm the end of the pass (`confirmed` false). `None` for a complete take.
pub(super) fn midi_take_problem(gaps: usize, uncollected: u64, confirmed: bool) -> Option<String> {
    let mut problems = Vec::new();
    if gaps > 0 || uncollected > 0 {
        log::warn!("MIDI recording: input was dropped at {gaps} place(s); {uncollected} recorded event(s) were not collected");
        problems.push(crate::localization::text("MIDI input was dropped during the take: it is incomplete, and notes held at that point end there"));
    }
    if !confirmed {
        log::warn!("MIDI recording: the audio engine did not confirm the end of the pass; the last notes may be missing");
        problems.push(crate::localization::text(
            "The audio engine did not answer when the pass ended: the last MIDI notes played may be missing from the take",
        ));
    }
    (!problems.is_empty()).then(|| problems.join("; "))
}

#[cfg(test)]
mod tests {
    use super::{
        MidiPass, MidiTakeEvent, PassPlayhead, PassStop, Range, RecordedMidi, Samples, heard_at, midi_pass_waits, midi_take_problem, midi_take_span,
        pass_stop, pass_with_known_stop, span_keeping_captured,
    };

    #[test]
    fn a_change_during_a_pass_is_placed_where_the_player_hears_it() {
        // The playhead at 96 000 with 4 800 samples of output latency: what is played now is
        // stamped at 91 200, and so is a track put in or out of record now.
        assert_eq!(heard_at(96_000, 4_800, None, 0, 0), (91_200, 0));
        // In a loop the player still hears the round before, just after the playhead went round.
        let l = Range::new(0, 96_000);
        assert_eq!(heard_at(1_000, 4_800, Some(l), 1, 0), (92_200, 0));
        assert_eq!(heard_at(50_000, 0, Some(l), 2, 0), (50_000, 2));
        // A loop pass from stop: nothing of it was heard yet.
        assert_eq!(heard_at(1_000, 4_800, Some(Range::new(500, 96_000)), 0, 500), (500, 0));
    }

    #[test]
    fn an_output_latency_longer_than_the_loop_goes_back_as_many_rounds_as_it_covers() {
        // Loop 0..2 400, the playhead at 1 000 in its fourth round, 6 000 samples of latency:
        // the player hears 2 200 of the first round.
        let l = Some(Range::new(0, 2_400));
        assert_eq!(heard_at(1_000, 6_000, l, 3, 0), (2_200, 0));
        // Fewer rounds gone than the latency covers: the pass was not heard yet.
        assert_eq!(heard_at(1_000, 6_000, l, 2, 0), (0, 0));
        assert_eq!(heard_at(1_000, 480, l, 2, 0), (520, 2));
    }

    /// The loop goes round while the take is collected, or with a key held and nothing played: the
    /// playhead noted with the take is never one of another round than its newest entry.
    #[test]
    fn the_playhead_noted_with_a_loop_take_is_of_the_round_of_its_newest_entry() {
        let on_loop = Range { start: 48_000, end: 96_000 };
        let entry = |at, status| RecordedMidi { at, port: 0, status, data1: 60, data2: 100 };
        let playhead = std::cell::Cell::new(95_000);
        let mut noted = PassPlayhead { looped: Some(on_loop), ..PassPlayhead::default() };
        let mut take = Vec::new();
        assert_eq!(noted.collect(&mut take, |t| t.push(entry(90_000, 0x90)), || playhead.get()), 95_000);
        // Round it goes, and a key is pressed there, just as the entries are read.
        let round = |t: &mut Vec<RecordedMidi>| {
            playhead.set(50_000);
            t.extend([entry(on_loop.end, RecordedMidi::WRAP), entry(49_000, 0x90)]);
        };
        assert_eq!(noted.collect(&mut take, round, || playhead.get()), 50_000);
        // Round again with the key held and nothing new, for as long as that lasts.
        for at in [48_500, 70_000] {
            assert_eq!(noted.collect(&mut take, |_| (), || at), on_loop.end, "the round of that key was played to its end");
        }
        let release = |t: &mut Vec<RecordedMidi>| t.extend([entry(on_loop.end, RecordedMidi::WRAP), entry(71_000, 0x80)]);
        assert_eq!(noted.collect(&mut take, release, || 72_000), 72_000);
        // The user goes back inside the loop, and once more just after it went round.
        for back in [55_000, 60_000] {
            noted.located();
            for at in [back, back + 1_000] {
                assert_eq!(noted.collect(&mut take, |_| (), || at), at, "a jump is no round");
            }
            assert_eq!(noted.collect(&mut take, |_| (), || 48_500), on_loop.end);
        }
    }

    #[test]
    fn the_stop_of_a_loop_pass_is_not_used_when_entries_of_the_take_went_missing() {
        let pass = MidiPass::Loop { stopped: Some(24_000), marked: true };
        assert_eq!(pass_with_known_stop(pass, 0), pass, "a whole take keeps its stop");
        // One entry never arrived: it may be the mark of a round, so the round of the stop is
        // not known.
        assert_eq!(pass_with_known_stop(pass, 1), MidiPass::Loop { stopped: None, marked: true });
        assert_eq!(pass_with_known_stop(MidiPass::Linear, 3), MidiPass::Linear);
    }

    /// A confirmed stop: heard at `heard`, with the transport rendered to `rendered`.
    fn stop(heard: Samples, rendered: Samples) -> Option<PassStop> {
        Some(PassStop { heard, rendered })
    }

    #[test]
    fn a_pass_punched_in_while_a_loop_plays_is_a_loop_take_over_that_loop() {
        // The loop 0..96 000 plays; Record at 72 000, Stop at 24 000 in the next round. In a
        // line from 72 000 to 24 000 nothing played would be inside the range.
        let l = Range::new(0, 96_000);
        assert_eq!(midi_take_span(Some(l), None, 72_000, 24_000, stop(24_000, 24_480)), (l, MidiPass::Loop { stopped: Some(24_000), marked: true }));
        // The audio engine did not say where it stopped: still that loop.
        assert_eq!(midi_take_span(Some(l), None, 72_000, 24_000, None), (l, MidiPass::Loop { stopped: None, marked: true }));
        // No loop: the punch range, or from the start of the pass to its stop.
        let punch = Range::new(10, 20);
        assert_eq!(midi_take_span(None, Some(punch), 0, 50, None), (punch, MidiPass::Linear));
        assert_eq!(midi_take_span(None, None, 5, 50, None), (Range::new(5, 50), MidiPass::Linear));
    }

    #[test]
    fn a_pass_without_a_punch_ends_where_the_audio_engine_said_it_stopped() {
        // Record pressed again at 40 while playback goes on: by the time the capture is
        // confirmed the playhead is at 50, but the pass stopped at 40.
        assert_eq!(midi_take_span(None, None, 5, 50, stop(40, 45)), (Range::new(5, 40), MidiPass::Linear));
        // Never before its start.
        assert!(midi_take_span(None, None, 5, 50, stop(3, 8)).0.is_empty());
    }

    #[test]
    fn a_punch_stopped_early_spans_the_punch_in_to_the_stop() {
        let punch = Range::new(10, 20);
        assert_eq!(midi_take_span(None, Some(punch), 0, 15, None), (Range::new(10, 15), MidiPass::Linear));
        assert!(midi_take_span(None, Some(punch), 0, 5, None).0.is_empty(), "stopped in the pre-roll: nothing");
    }

    #[test]
    fn a_punch_stopped_early_ends_where_the_audio_engine_said_it_stopped() {
        // Record pressed again at 12 while playback goes on: by the time the capture is
        // confirmed the playhead is at 15, but the pass stopped at 12.
        let punch = Range::new(10, 20);
        assert_eq!(midi_take_span(None, Some(punch), 0, 15, stop(12, 12)), (Range::new(10, 12), MidiPass::Linear));
        // Past the punch-out (post-roll): the whole punch range.
        assert_eq!(midi_take_span(None, Some(punch), 0, 25, stop(23, 23)), (punch, MidiPass::Linear));
        assert!(midi_take_span(None, Some(punch), 0, 15, stop(5, 5)).0.is_empty(), "stopped in the pre-roll: nothing");
    }

    #[test]
    fn a_punch_that_reaches_its_punch_out_ends_at_the_punch_out() {
        // Punch 96 000..384 000 with 480 samples of output latency: the transport stops at the
        // punch-out, and the audio engine confirms the heard position, 383 520.
        let punch = Range::new(96_000, 384_000);
        assert_eq!(midi_take_span(None, Some(punch), 0, 384_000, stop(383_520, 384_000)), (punch, MidiPass::Linear));
        // A transport stopped just short of it is an early stop and ends where it was heard.
        assert_eq!(midi_take_span(None, Some(punch), 0, 384_000, stop(383_519, 383_999)), (Range::new(96_000, 383_519), MidiPass::Linear));
        assert_eq!(midi_take_span(None, Some(punch), 0, 300_000, stop(200_000, 200_480)), (Range::new(96_000, 200_000), MidiPass::Linear));
    }

    #[test]
    fn a_punch_stopped_before_its_end_is_not_taken_for_a_finished_one() {
        // 96 000..98 400, shorter than the 4 800 samples of output latency: Stop with the render
        // at 96 960. The heard stop is held at the punch-in (nothing was heard before it).
        let short = Range::new(96_000, 98_400);
        assert!(midi_take_span(None, Some(short), 0, 96_960, stop(96_000, 96_960)).0.is_empty());
        // Half speed: the capture confirms 383 600 with half the lag, the render at 383 840. Stop
        // puts the speed back first; the full-speed lag does not turn that into a finished punch.
        let punch = Range::new(96_000, 384_000);
        assert_eq!(midi_take_span(None, Some(punch), 0, 383_840, stop(383_600, 383_840)).0, Range::new(96_000, 383_600));
    }

    /// A recorded key at `at` (a note-on of middle C).
    fn note_on(at: Samples) -> MidiTakeEvent {
        MidiTakeEvent { at, device: 0, status: 0x90, data1: 60, data2: 100 }
    }

    #[test]
    fn a_take_keeps_the_notes_captured_at_its_confirmed_stop() {
        // A key pressed at 848; the output latency grew before Record was pressed again, so the
        // audio engine confirmed the stop at 848 as well. The take ends just after that note.
        let events = [note_on(848)];
        let line = midi_take_span(None, None, 0, 2_048, stop(848, 2_048)).0;
        assert_eq!(span_keeping_captured(line, MidiPass::Linear, None, &events), Range::new(0, 849));
        let punch = Range::new(500, 4_000);
        let early = midi_take_span(None, Some(punch), 0, 2_048, stop(848, 2_048)).0;
        assert_eq!(span_keeping_captured(early, MidiPass::Linear, Some(punch.end), &events), Range::new(500, 849));
        // Notes before the stop leave the early-stop boundary where the audio engine put it.
        assert_eq!(span_keeping_captured(early, MidiPass::Linear, Some(punch.end), &[note_on(700)]), early);
        // Never past the punch-out: what was played in the post-roll stays out.
        assert_eq!(span_keeping_captured(punch, MidiPass::Linear, Some(punch.end), &[note_on(4_000)]), punch);
        // A take that is still empty (stopped in the pre-roll) stays empty.
        let none = midi_take_span(None, Some(punch), 0, 2_048, stop(300, 400)).0;
        assert!(span_keeping_captured(none, MidiPass::Linear, Some(punch.end), &[note_on(200)]).is_empty());
        // A key pressed right at the punch-in, with the stop confirmed at that same position: the
        // take is the one sample of that note, not nothing. One just before the punch-in stays out.
        let late = Range::new(896, 4_000);
        let at_in = midi_take_span(None, Some(late), 0, 2_048, stop(896, 2_048)).0;
        assert!(at_in.is_empty());
        assert_eq!(span_keeping_captured(at_in, MidiPass::Linear, Some(late.end), &[note_on(896)]), Range::new(896, 897));
        assert!(span_keeping_captured(at_in, MidiPass::Linear, Some(late.end), &[note_on(895)]).is_empty());
        // A loop take covers its loop whatever was played.
        let l = Range::new(0, 96_000);
        let looped = MidiPass::Loop { stopped: Some(848), marked: true };
        assert_eq!(span_keeping_captured(l, looped, None, &[note_on(96_000)]), l);
    }

    /// Notes on an instrument track as (start, end) in samples, at 120 bpm and 48 kHz (25 samples
    /// a tick), per clip.
    fn midi_notes(app: &super::SoundApp) -> Vec<(i64, i64)> {
        let s = app.engine.session();
        s.tracks[0]
            .clips()
            .iter()
            .flat_map(|c| match &c.content {
                soundcraft_model::ClipContent::Midi { sequence } => {
                    sequence.notes.iter().map(|n| (c.range().start + n.start * 25, c.range().start + (n.start + n.length) * 25)).collect()
                }
                _ => Vec::new(),
            })
            .collect()
    }

    /// A MIDI punch over existing notes, stopped (or punched out) before the punch-out point:
    /// only the part from the punch-in to the stop is replaced. The notes after the stop stay, and
    /// a key still held at the stop ends there.
    #[test]
    fn a_midi_punch_stopped_early_keeps_the_notes_after_the_stop() {
        use soundcraft_playback::midi::{MidiInputs, RecordedMidi};
        let play = |app: &mut super::SoundApp, seconds: f32| app.handle_transport(seconds);
        let key = |app: &mut super::SoundApp, at: i64, on: bool| {
            let status = if on { 0x90 } else { 0x80 };
            app.midi_take.push(RecordedMidi { at, port: 0, status, data1: 60, data2: if on { 100 } else { 0 } });
        };
        for punch_out in [false, true] {
            let mut app = super::SoundApp::new(soundcraft_engine::Engine::default(), None, crate::Services::default());
            app.run("track.new", serde_json::json!({"name": "Keys", "kind": "instrument", "format": "mono"})).unwrap();
            app.run("mix.record_arm", serde_json::json!({"value": true})).unwrap();
            app.midi_inputs = Some(MidiInputs::with_port_names(Vec::new(), vec!["Keys".to_string()]));
            // The existing part: a short note every second over 0..10 s.
            app.run("transport.record", serde_json::json!({})).unwrap();
            play(&mut app, 0.0);
            for k in 0..10 {
                key(&mut app, 24_000 + 48_000 * k, true);
                key(&mut app, 26_400 + 48_000 * k, false);
            }
            play(&mut app, 10.0);
            app.run("transport.stop", serde_json::json!({})).unwrap();
            play(&mut app, 0.0);
            let before = midi_notes(&app);
            // Punch 2..8 s; a note at 2.7 s, a key held from 3.5 s, and the pass ends at about 4 s.
            let punch = Range::new(96_000, 384_000);
            app.run("edit.select", serde_json::json!({"start": punch.start, "end": punch.end})).unwrap();
            app.run("transport.record", serde_json::json!({})).unwrap();
            play(&mut app, 0.0);
            key(&mut app, 130_000, true);
            key(&mut app, 132_400, false);
            key(&mut app, 168_000, true);
            play(&mut app, 2.0);
            let stopped = app.engine.transport.position;
            assert!(stopped > 168_000 && stopped < punch.end, "the pass ends inside the punch");
            let end = if punch_out { "transport.record" } else { "transport.stop" };
            app.run(end, serde_json::json!({})).unwrap();
            play(&mut app, 0.0);
            assert!(!app.engine.transport.recording, "{end}: the pass ended");
            let after = midi_notes(&app);
            let kept: Vec<_> = before.iter().filter(|n| n.0 < punch.start || n.0 >= stopped).collect();
            assert!(kept.iter().all(|n| after.contains(n)), "{end}: the notes outside punch-in..stop stay: {after:?}");
            assert!(after.iter().any(|n| n.0 >= punch.start && n.0 < stopped), "{end}: the new notes are in");
            let held = after.iter().find(|n| n.0 >= 168_000 && n.0 < stopped).expect("the held key");
            assert!(held.1 <= stopped, "{end}: the held key ends at the stop, not at the punch-out: {held:?}");
            let clip_end = app.engine.session().tracks[0].clips().iter().map(|c| c.range().end).filter(|e| *e > punch.start && *e <= punch.end).min();
            assert_eq!(clip_end, Some(stopped), "{end}: the new clip ends at the stop");
        }
    }

    /// A key pressed at the very position where the pass stopped was played during the pass: the
    /// take keeps it, though the stop is the exclusive end of its range.
    #[test]
    fn a_key_pressed_at_the_stop_position_is_kept() {
        use soundcraft_playback::midi::{MidiInputs, RecordedMidi};
        for punch in [None, Some(Range::new(96_000, 384_000))] {
            let mut app = super::SoundApp::new(soundcraft_engine::Engine::default(), None, crate::Services::default());
            app.run("track.new", serde_json::json!({"name": "Keys", "kind": "instrument", "format": "mono"})).unwrap();
            app.run("mix.record_arm", serde_json::json!({"value": true})).unwrap();
            app.midi_inputs = Some(MidiInputs::with_port_names(Vec::new(), vec!["Keys".to_string()]));
            if let Some(p) = punch {
                app.run("edit.select", serde_json::json!({"start": p.start, "end": p.end})).unwrap();
            }
            app.run("transport.record", serde_json::json!({})).unwrap();
            app.handle_transport(0.0);
            app.handle_transport(3.0);
            let stopped = app.engine.transport.position;
            assert!(punch.is_none_or(|p| stopped > p.start && stopped < p.end), "the pass ends inside the punch");
            app.midi_take.push(RecordedMidi { at: stopped, port: 0, status: 0x90, data1: 60, data2: 100 });
            app.run("transport.stop", serde_json::json!({})).unwrap();
            app.handle_transport(0.0);
            let notes = midi_notes(&app);
            // A press in the last tick of the take starts a tick earlier, where the clip still plays it.
            assert!(notes.iter().any(|n| n.0 >= stopped - 25 && n.0 <= stopped), "{punch:?}: the key at the stop is kept: {notes:?}");
        }
    }

    #[test]
    fn a_pass_in_a_line_ends_at_the_later_of_the_engines_position_and_the_uis() {
        assert_eq!(pass_stop(Some(1_000), 95_000), 95_000);
        assert_eq!(pass_stop(Some(96_000), 95_000), 96_000);
        assert_eq!(pass_stop(None, 7), 7, "without an engine the UI's is all there is");
    }

    #[test]
    fn a_pass_waits_for_the_engine_whatever_is_connected_when_it_stops() {
        // The last device was unplugged before Stop: the pass still recorded MIDI tracks.
        assert!(midi_pass_waits(true, 1));
        assert!(!midi_pass_waits(true, 0), "no MIDI track was recorded");
        assert!(!midi_pass_waits(false, 2), "no engine takes MIDI in");
    }

    #[test]
    fn a_take_whose_end_was_not_confirmed_is_reported_as_incomplete() {
        assert_eq!(midi_take_problem(0, 0, true), None, "a complete take has nothing to report");
        // The audio engine never answered: no loss was counted, but the last notes may be missing.
        let unconfirmed = midi_take_problem(0, 0, false).unwrap();
        assert!(unconfirmed.contains("did not answer") && unconfirmed.contains("may be missing"), "{unconfirmed}");
        let dropped = midi_take_problem(1, 0, true).unwrap();
        assert!(dropped.contains("was dropped") && !dropped.contains("did not answer"), "{dropped}");
        assert!(midi_take_problem(0, 3, true).is_some());
        let both = midi_take_problem(2, 0, false).unwrap();
        assert!(both.contains("was dropped") && both.contains("did not answer"), "{both}");
    }

    /// An app with instrument tracks named `names` on one MIDI device, recording from 0.
    fn recording(names: &[&str]) -> super::SoundApp {
        let mut app = super::SoundApp::new(soundcraft_engine::Engine::default(), None, crate::Services::default());
        for n in names {
            app.run("track.new", serde_json::json!({"name": n, "kind": "instrument", "format": "mono"})).unwrap();
        }
        app.midi_inputs = Some(soundcraft_playback::midi::MidiInputs::with_port_names(Vec::new(), vec!["Keys".to_string()]));
        app
    }

    fn arm(app: &mut super::SoundApp, track: usize, on: bool) {
        let id = app.engine.session().tracks[track].id.0;
        app.run("mix.record_arm", serde_json::json!({"tracks": [id], "value": on})).unwrap();
    }

    /// A short note on MIDI channel `channel` (0-based) at `at`.
    fn note(app: &mut super::SoundApp, at: i64, channel: u8) {
        use soundcraft_playback::midi::RecordedMidi;
        app.midi_take.push(RecordedMidi { at, port: 0, status: 0x90 | channel, data1: 60, data2: 100 });
        app.midi_take.push(RecordedMidi { at: at + 2_400, port: 0, status: 0x80 | channel, data1: 60, data2: 0 });
    }

    /// Plays on to `to`, a frame at a time.
    fn play_to(app: &mut super::SoundApp, to: i64) {
        while app.engine.transport.position < to {
            let left = (to - app.engine.transport.position) as f32 / 48_000.0;
            app.handle_transport(left.min(1.0 / 60.0));
        }
    }

    /// Each clip of a track as (start, end, note starts in samples at 120 bpm and 48 kHz).
    fn clips(app: &super::SoundApp, track: usize) -> Vec<(i64, i64, Vec<i64>)> {
        let s = app.engine.session();
        s.tracks[track]
            .clips()
            .iter()
            .map(|c| {
                let notes = match &c.content {
                    soundcraft_model::ClipContent::Midi { sequence } => sequence.notes.iter().map(|n| c.range().start + n.start * 25).collect(),
                    _ => Vec::new(),
                };
                (c.range().start, c.range().end, notes)
            })
            .collect()
    }

    fn press_stop(app: &mut super::SoundApp) {
        app.run("transport.stop", serde_json::json!({})).unwrap();
        app.handle_transport(0.0);
    }

    /// A MIDI track put in record during a pass records from that moment, and one taken out ends
    /// its take there: each gets what was played while it was in record, and nothing else. The
    /// pass is one undo step.
    #[test]
    fn midi_tracks_put_in_or_out_of_record_during_a_pass_record_while_they_are_in() {
        let mut app = recording(&["A", "B"]);
        arm(&mut app, 0, true);
        app.run("transport.record", serde_json::json!({})).unwrap();
        app.handle_transport(0.0);
        note(&mut app, 24_000, 0);
        play_to(&mut app, 48_000);
        let switched = app.engine.transport.position;
        arm(&mut app, 1, true);
        arm(&mut app, 0, false);
        note(&mut app, 72_000, 0);
        play_to(&mut app, 120_000);
        press_stop(&mut app);
        let (a, b) = (clips(&app, 0), clips(&app, 1));
        assert_eq!(a.len(), 1, "{a:?}");
        assert!(a[0].1 <= switched + 1_000 && a[0].2 == [24_000], "A ends when it was taken out: {a:?}");
        assert_eq!(b.len(), 1, "{b:?}");
        assert!(b[0].0 >= switched && b[0].0 <= switched + 1_000 && b[0].2 == [72_000], "B records from when it was put in: {b:?}");
        assert!(app.ui.status.contains('2'), "{}", app.ui.status);
        app.run("edit.undo", serde_json::json!({})).unwrap();
        assert!(clips(&app, 0).is_empty() && clips(&app, 1).is_empty(), "one undo removes the pass");
    }

    /// Changing a recording MIDI track's input during a pass ends its take there: what was played
    /// on either input after that is not recorded (until it is put in record again).
    #[test]
    fn a_midi_input_changed_during_a_pass_ends_the_take_there() {
        let mut app = recording(&["A"]);
        let id = app.engine.session().tracks[0].id.0;
        app.run("track.input", serde_json::json!({"tracks": [id], "input": "MIDI:1:Keys"})).unwrap();
        arm(&mut app, 0, true);
        app.run("transport.record", serde_json::json!({})).unwrap();
        app.handle_transport(0.0);
        note(&mut app, 24_000, 0);
        play_to(&mut app, 48_000);
        let changed = app.engine.transport.position;
        app.run("track.input", serde_json::json!({"tracks": [id], "input": "MIDI:2:Keys"})).unwrap();
        note(&mut app, 72_000, 1);
        note(&mut app, 96_000, 0);
        play_to(&mut app, 120_000);
        assert!(app.engine.transport.recording, "the pass goes on");
        // Taken out and put back in record: it records again, from the new input.
        arm(&mut app, 0, false);
        app.handle_transport(0.0);
        arm(&mut app, 0, true);
        let again = app.engine.transport.position;
        note(&mut app, 144_000, 1);
        play_to(&mut app, 168_000);
        press_stop(&mut app);
        let a = clips(&app, 0);
        assert_eq!(a.len(), 2, "{a:?}");
        assert!(a[0].1 <= changed + 1_000 && a[0].2 == [24_000], "the take ends at the change: {a:?}");
        assert!(a[1].0 >= again && a[1].2 == [144_000], "back in record, the new input: {a:?}");
    }

    /// In a loop pass a MIDI track put in record keeps what was played from then on, round the
    /// loop, and not what was played before.
    #[test]
    fn a_midi_track_put_in_record_during_a_loop_pass_keeps_what_followed() {
        let mut app = recording(&["A", "B"]);
        arm(&mut app, 0, true);
        app.run("options.loop_record", serde_json::json!({"value": true})).unwrap();
        app.run("edit.select", serde_json::json!({"start": 0, "end": 96_000})).unwrap();
        app.run("transport.record", serde_json::json!({})).unwrap();
        app.handle_transport(0.0);
        note(&mut app, 24_000, 0);
        play_to(&mut app, 48_000);
        arm(&mut app, 1, true);
        app.handle_transport(0.0);
        note(&mut app, 72_000, 0);
        play_to(&mut app, 90_000);
        press_stop(&mut app);
        let (a, b) = (clips(&app, 0), clips(&app, 1));
        assert!(a.iter().any(|c| c.2.contains(&24_000) && c.2.contains(&72_000)), "A has both: {a:?}");
        assert!(b.iter().any(|c| c.2 == [72_000]), "B has only the note after it was put in record: {b:?}");
    }

    /// The notes of each clip of a track as (start, end) in samples at 120 bpm and 48 kHz.
    fn note_spans(app: &super::SoundApp, track: usize) -> Vec<Vec<(i64, i64)>> {
        let s = app.engine.session();
        s.tracks[track]
            .clips()
            .iter()
            .map(|c| match &c.content {
                soundcraft_model::ClipContent::Midi { sequence } => {
                    sequence.notes.iter().map(|n| (c.range().start + n.start * 25, c.range().start + (n.start + n.length) * 25)).collect()
                }
                _ => Vec::new(),
            })
            .collect()
    }

    /// One entry the audio engine wrote into the take.
    fn entry(app: &mut super::SoundApp, at: i64, status: u8, data1: u8) {
        use soundcraft_playback::midi::RecordedMidi;
        app.midi_take.push(RecordedMidi { at, port: 0, status, data1, data2: if status & 0xF0 == 0x90 { 100 } else { 0 } });
    }

    /// Plays round the loop 0..96 000 into its next round, up to `to`.
    fn play_round_to(app: &mut super::SoundApp, to: i64) {
        play_to(app, 95_000);
        while app.engine.transport.position >= to {
            app.handle_transport(1.0 / 60.0);
        }
        play_to(app, to);
    }

    /// Loop recording over 0..96 000 with track A in record.
    fn loop_pass(app: &mut super::SoundApp) {
        arm(app, 0, true);
        app.run("options.loop_record", serde_json::json!({"value": true})).unwrap();
        app.run("edit.select", serde_json::json!({"start": 0, "end": 96_000})).unwrap();
        app.run("transport.record", serde_json::json!({})).unwrap();
        app.handle_transport(0.0);
    }

    /// A key still down when its track is taken out of record during a loop pass ends there, in
    /// that round: its release in a later round is not part of the take, and neither are the
    /// later rounds.
    #[test]
    fn a_key_held_when_its_track_leaves_record_in_a_loop_pass_ends_there() {
        let mut app = recording(&["A"]);
        loop_pass(&mut app);
        entry(&mut app, 24_000, 0x90, 60);
        play_to(&mut app, 48_000);
        let out = app.engine.transport.position;
        arm(&mut app, 0, false);
        app.handle_transport(0.0);
        entry(&mut app, 96_000, soundcraft_playback::midi::RecordedMidi::WRAP, 0);
        entry(&mut app, 60_000, 0x80, 60);
        play_round_to(&mut app, 72_000);
        press_stop(&mut app);
        assert_eq!(note_spans(&app, 0), [vec![(24_000, out)]]);

        // Held across the loop end with nothing else played, and taken out in the next round:
        // from the start of the loop to there, and to the end of the loop.
        let mut app = recording(&["A"]);
        loop_pass(&mut app);
        entry(&mut app, 60_000, 0x90, 60);
        play_round_to(&mut app, 24_000);
        let out = app.engine.transport.position;
        arm(&mut app, 0, false);
        app.handle_transport(0.0);
        play_to(&mut app, 48_000);
        press_stop(&mut app);
        assert_eq!(note_spans(&app, 0), [vec![(0, out), (60_000, 96_000)]]);
    }

    /// A track taken out of record and put back during one loop pass keeps what it played in
    /// both stretches: one clip over the loop, not the second stretch alone.
    #[test]
    fn a_track_out_and_back_in_record_during_a_loop_pass_keeps_both_stretches() {
        let mut app = recording(&["A"]);
        loop_pass(&mut app);
        note(&mut app, 12_000, 0);
        play_to(&mut app, 24_000);
        arm(&mut app, 0, false);
        app.handle_transport(0.0);
        play_to(&mut app, 48_000);
        arm(&mut app, 0, true);
        app.handle_transport(0.0);
        note(&mut app, 60_000, 0);
        play_to(&mut app, 90_000);
        press_stop(&mut app);
        assert_eq!(clips(&app, 0), [(0, 96_000, vec![12_000, 60_000])]);
        assert!(app.ui.status.contains('1'), "one clip: {}", app.ui.status);
    }

    /// Moving the transport during a pass ends it there: a track put in record during the pass
    /// keeps what it played up to the jump, like one in record from the start, in a line and
    /// in a loop. The jump back is not a round of the loop.
    #[test]
    fn a_jump_during_a_pass_ends_the_take_of_a_track_put_in_record_during_it() {
        for looped in [false, true] {
            let mut app = recording(&["A", "B"]);
            if looped {
                loop_pass(&mut app);
            } else {
                arm(&mut app, 0, true);
                app.run("transport.record", serde_json::json!({})).unwrap();
                app.handle_transport(0.0);
            }
            play_to(&mut app, 24_000);
            arm(&mut app, 1, true);
            app.handle_transport(0.0);
            note(&mut app, 30_000, 0);
            entry(&mut app, 60_000, 0x90, 64);
            play_to(&mut app, 72_000);
            let jump = app.engine.transport.position;
            app.run("transport.locate", serde_json::json!({"at": 6_000})).unwrap();
            app.handle_transport(0.0);
            play_to(&mut app, 48_000);
            press_stop(&mut app);
            // Without an audio engine nothing says where a loop pass stopped: a key still down is
            // held to the end of the loop.
            let end = if looped { 96_000 } else { jump };
            for track in [0, 1] {
                assert_eq!(note_spans(&app, track), [vec![(30_000, 32_400), (60_000, end)]], "track {track}, looped: {looped}");
            }
        }
    }

    /// Loop recording over 48 000..144 000 after a second of pre-roll, with track A in record.
    fn loop_pass_with_pre_roll(app: &mut super::SoundApp) {
        arm(app, 0, true);
        app.run("options.loop_record", serde_json::json!({"value": true})).unwrap();
        app.run("edit.select", serde_json::json!({"start": 48_000, "end": 144_000})).unwrap();
        let e = &mut app.engine.session_mut().edit;
        (e.pre_post_roll, e.pre_roll, e.post_roll) = (true, 48_000, 0);
        app.run("transport.record", serde_json::json!({})).unwrap();
        app.handle_transport(0.0);
    }

    /// With a pre-roll the loop still starts at the selection. A key played and released in the
    /// pre-roll, or held when its track is taken out of record there, leaves no note; one still
    /// held when the loop starts is recorded from its start.
    #[test]
    fn a_track_put_in_or_out_of_record_in_the_pre_roll_of_a_loop_pass() {
        let mut app = recording(&["A", "B"]);
        let id = app.engine.session().tracks[1].id.0;
        app.run("mix.input_monitor", serde_json::json!({"tracks": [id], "value": true})).unwrap();
        loop_pass_with_pre_roll(&mut app);
        entry(&mut app, 6_000, 0x90, 60);
        entry(&mut app, 7_000, 0x90, 64);
        play_to(&mut app, 12_000);
        arm(&mut app, 0, false);
        arm(&mut app, 1, true);
        app.handle_transport(0.0);
        entry(&mut app, 24_000, 0x80, 60);
        entry(&mut app, 72_000, 0x80, 64);
        play_to(&mut app, 96_000);
        press_stop(&mut app);
        assert!(clips(&app, 0).is_empty(), "A left before the loop: {:?}", clips(&app, 0));
        assert_eq!(note_spans(&app, 1), [vec![(48_000, 72_000)]]);
        assert_eq!(clips(&app, 1)[0].1, 144_000, "the clip is the loop");
    }

    /// A take records with the filter and the Input Quantize there were when it started, also one
    /// that started during the pass, whatever is set later.
    #[test]
    fn a_track_put_in_record_during_a_pass_takes_the_quantize_of_that_moment() {
        for looped in [false, true] {
            let mut app = recording(&["A", "B"]);
            if looped {
                loop_pass(&mut app);
            } else {
                arm(&mut app, 0, true);
                app.run("transport.record", serde_json::json!({})).unwrap();
                app.handle_transport(0.0);
            }
            play_to(&mut app, 12_000);
            app.run("event.input_quantize", serde_json::json!({"enabled": true, "grid": "1/4"})).unwrap();
            arm(&mut app, 1, true);
            app.handle_transport(0.0);
            app.run("event.input_quantize", serde_json::json!({"enabled": false})).unwrap();
            note(&mut app, 50_000, 0);
            play_to(&mut app, 90_000);
            press_stop(&mut app);
            let start = |track: usize| note_spans(&app, track)[0][0].0;
            assert_eq!(start(0), 50_000, "A was in record before it was switched on");
            assert!((start(1) - 48_000).abs() < 25, "B goes to the grid: {}", start(1));
            let clip = app.engine.session().tracks[1].clips()[0].id.0;
            assert!(app.engine.session().midi_originals.contains_key(&clip), "the notes as played are kept");
        }
    }

    /// A key held while its track is taken out of record and put back in is not recorded from
    /// there: taking the track out of record ended its note, and the key sounds no more. With
    /// input monitoring on, the note went on sounding, and is recorded from there.
    #[test]
    fn a_key_held_through_a_record_disable_and_enable_is_recorded_from_there_only_if_it_sounded() {
        for monitored in [false, true] {
            let mut app = recording(&["A"]);
            let id = app.engine.session().tracks[0].id.0;
            app.run("mix.input_monitor", serde_json::json!({"tracks": [id], "value": monitored})).unwrap();
            arm(&mut app, 0, true);
            app.run("transport.record", serde_json::json!({})).unwrap();
            app.handle_transport(0.0);
            entry(&mut app, 24_000, 0x90, 60);
            play_to(&mut app, 48_000);
            let out = app.engine.transport.position;
            arm(&mut app, 0, false);
            app.handle_transport(0.0);
            play_to(&mut app, 60_000);
            arm(&mut app, 0, true);
            app.handle_transport(0.0);
            let again = app.engine.transport.position;
            entry(&mut app, 80_000, 0x80, 60);
            play_to(&mut app, 96_000);
            press_stop(&mut app);
            let first = vec![(24_000, out)];
            let want = if monitored { vec![first, vec![(again, 80_000)]] } else { vec![first] };
            assert_eq!(note_spans(&app, 0), want, "monitored: {monitored}");
        }
    }

    /// In a loop pass too, a key held through a record disable and enable is recorded from there
    /// only when the track went on sounding it (input monitoring on), also when the loop went
    /// round in between.
    #[test]
    fn a_key_held_through_a_record_disable_and_enable_in_a_loop_pass_goes_by_whether_it_sounded() {
        for monitored in [false, true] {
            let mut app = recording(&["A"]);
            let id = app.engine.session().tracks[0].id.0;
            app.run("mix.input_monitor", serde_json::json!({"tracks": [id], "value": monitored})).unwrap();
            loop_pass(&mut app);
            entry(&mut app, 24_000, 0x90, 60);
            play_to(&mut app, 36_000);
            let out = app.engine.transport.position;
            arm(&mut app, 0, false);
            app.handle_transport(0.0);
            play_to(&mut app, 48_000);
            arm(&mut app, 0, true);
            let again = app.engine.transport.position;
            entry(&mut app, 60_000, 0x80, 60);
            play_to(&mut app, 90_000);
            press_stop(&mut app);
            let want = if monitored { vec![(24_000, out), (again, 60_000)] } else { vec![(24_000, out)] };
            assert_eq!(note_spans(&app, 0), [want], "monitored: {monitored}");
        }
        // Pressed in the first round, taken out of record and put back in the next round before
        // anything else was played (the take has no mark of that round yet), released after.
        let mut app = recording(&["A"]);
        let id = app.engine.session().tracks[0].id.0;
        app.run("mix.input_monitor", serde_json::json!({"tracks": [id], "value": true})).unwrap();
        loop_pass(&mut app);
        entry(&mut app, 60_000, 0x90, 60);
        play_to(&mut app, 72_000);
        let out = app.engine.transport.position;
        arm(&mut app, 0, false);
        app.handle_transport(0.0);
        play_round_to(&mut app, 12_000);
        arm(&mut app, 0, true);
        let again = app.engine.transport.position;
        entry(&mut app, 96_000, soundcraft_playback::midi::RecordedMidi::WRAP, 0);
        entry(&mut app, 24_000, 0x80, 60);
        play_to(&mut app, 48_000);
        press_stop(&mut app);
        assert_eq!(note_spans(&app, 0), [vec![(again, 24_000), (60_000, out)]]);
    }

    /// A track taken out of record and put back in before the next frame: the player never heard
    /// it out of record (it gets the session once a frame), so a key held through both commands
    /// went on sounding and is recorded on from there, as with input monitoring on.
    #[test]
    fn a_key_held_through_a_record_disable_and_enable_in_one_frame_is_recorded_on() {
        let mut app = recording(&["A"]);
        arm(&mut app, 0, true);
        app.run("transport.record", serde_json::json!({})).unwrap();
        app.handle_transport(0.0);
        entry(&mut app, 24_000, 0x90, 60);
        play_to(&mut app, 48_000);
        let out = app.engine.transport.position;
        arm(&mut app, 0, false);
        arm(&mut app, 0, true);
        app.handle_transport(0.0);
        entry(&mut app, 80_000, 0x80, 60);
        play_to(&mut app, 96_000);
        press_stop(&mut app);
        assert_eq!(note_spans(&app, 0), [vec![(24_000, out)], vec![(out, 80_000)]]);
    }

    /// A key held into a track's take goes by the input the track listened to: a key on another
    /// channel did not sound through it before its input was changed to that channel, and is not
    /// recorded from where it was put in record, in the same frame as the change or later. A key
    /// the new input also takes went on sounding, and is.
    #[test]
    fn a_key_held_into_a_take_counts_only_if_the_tracks_input_then_took_it() {
        for (key, input, frame, sounded) in [
            (0x91, "MIDI:2:Keys", true, false),
            (0x91, "MIDI:2:Keys", false, false),
            (0x90, "MIDI:*:Keys", true, true),
            (0x90, "MIDI:*:Keys", false, true),
        ] {
            let mut app = recording(&["A", "B"]);
            let id = app.engine.session().tracks[0].id.0;
            app.run("track.input", serde_json::json!({"tracks": [id], "input": "MIDI:1:Keys"})).unwrap();
            app.run("mix.input_monitor", serde_json::json!({"tracks": [id], "value": true})).unwrap();
            arm(&mut app, 1, true);
            app.run("transport.record", serde_json::json!({})).unwrap();
            app.handle_transport(0.0);
            entry(&mut app, 24_000, key, 60);
            play_to(&mut app, 48_000);
            app.run("track.input", serde_json::json!({"tracks": [id], "input": input})).unwrap();
            if frame {
                app.handle_transport(0.0);
            }
            arm(&mut app, 0, true);
            let armed = app.engine.transport.position;
            app.handle_transport(0.0);
            entry(&mut app, 80_000, key & 0x0F | 0x80, 60);
            play_to(&mut app, 96_000);
            press_stop(&mut app);
            let want = if sounded { vec![vec![(armed, 80_000)]] } else { Vec::new() };
            assert_eq!(note_spans(&app, 0), want, "key {key:#x}, input {input}, frame between: {frame}");
        }
    }

    /// A track put in record during a pass records from when it was put in, not from the next
    /// frame: a short note played right after it is part of the take.
    #[test]
    fn a_track_put_in_record_records_from_the_command_not_the_next_frame() {
        let mut app = recording(&["A", "B"]);
        arm(&mut app, 0, true);
        app.run("transport.record", serde_json::json!({})).unwrap();
        app.handle_transport(0.0);
        play_to(&mut app, 48_000);
        let armed = app.engine.transport.position;
        arm(&mut app, 1, true);
        entry(&mut app, armed + 100, 0x90, 60);
        entry(&mut app, armed + 300, 0x80, 60);
        play_to(&mut app, 96_000);
        press_stop(&mut app);
        assert_eq!(note_spans(&app, 1), [vec![(armed + 100, armed + 300)]]);
    }

    /// An audio track keeps its record enable through the pass: the command refuses the change.
    #[test]
    fn an_audio_tracks_record_enable_does_not_change_during_a_pass() {
        let mut app = recording(&["A"]);
        app.run("track.new", serde_json::json!({"name": "Mic", "format": "mono"})).unwrap();
        arm(&mut app, 0, true);
        app.run("transport.record", serde_json::json!({})).unwrap();
        app.handle_transport(0.0);
        let mic = app.engine.session().tracks[1].id.0;
        assert!(app.run("mix.record_arm", serde_json::json!({"tracks": [mic], "value": true})).is_err());
        assert!(!app.engine.session().tracks[1].mixer.record_arm);
        assert!(app.ui.status.contains("while recording"), "{}", app.ui.status);
    }
}
