use super::external_offset_label;
use crate::{SoundApp, localization::text};
use craft_ui::patterns::form_dialogs::{DialogFields, FieldValue, Param, ParamKind};
use egui::{Event, Key, Modifiers};
use serde_json::{Value, json};
use soundcraft_engine::Engine;
use soundcraft_model::BitDepthSetting;
use soundcraft_time::{FrameRate, TimeFormat};
use std::sync::{Arc, Mutex};

/// The form's field for the session start, which the received position can fill.
const START: &str = "start";
/// The form's field for what the clips do when the session start changes.
const KEEP: &str = "keep";

/// A pending edit, drawn by the shared setup form. Incoming MIDI refreshes the readout without overwriting typed values.
#[derive(Debug, Clone)]
pub struct SessionSetup {
    pub(super) start: String,
    pub frame_rate: String,
    bit_depth: String,
    external: String,
    freewheel_frames: u8,
    freewheel: String,
    keep: String,
    /// The start and the external offset the form opened with: one nobody changed is not sent, since its label cannot
    /// carry a part of a frame.
    opened: (String, String),
    has_tracks: bool,
    received: Arc<Mutex<Received>>,
}

/// The timecode coming in, as the form's readout shows it.
#[derive(Debug, Default, Clone)]
struct Received {
    position: Option<String>,
    warning: Option<String>,
}

impl SessionSetup {
    pub(super) fn new(engine: &Engine) -> Self {
        let session = engine.session();
        let start = session.format_position(0, TimeFormat::Timecode);
        let external = external_offset_label(session);
        Self {
            start: start.clone(),
            frame_rate: session.frame_rate.label().to_owned(),
            bit_depth: match session.bit_depth {
                BitDepthSetting::Int16 => "16",
                BitDepthSetting::Float32 => "32f",
                _ => "24",
            }
            .into(),
            external: external.clone(),
            freewheel_frames: engine.mtc_freewheel_frames(),
            freewheel: engine.mtc_freewheel_mode().into(),
            keep: String::new(),
            opened: (start, external),
            has_tracks: !session.tracks.is_empty(),
            received: Arc::default(),
        }
    }

    /// Takes the timecode that has come in since the last pass, and asks for another pass while the readout can change.
    pub(super) fn refresh(&self, app: &SoundApp, ctx: &egui::Context) {
        let position = app.midi_inputs.as_ref().and_then(|m| m.feed().mtc_input_status().0).map(|p| p.label());
        if let Ok(mut received) = self.received.lock() {
            *received = Received { position, warning: app.mtc_rate_warning() };
        }
        if app.mtc_online {
            ctx.request_repaint_after(std::time::Duration::from_millis(33));
        }
    }

    /// The form's rows.
    pub(super) fn params(&self) -> Vec<Param> {
        let options = |of: &[(&str, &str)]| of.iter().map(|(id, label)| ((*id).to_owned(), text(label).to_owned().into())).collect();
        let rates = FrameRate::ALL.iter().map(|r| (r.label().to_owned(), text(r.label()).to_owned().into())).collect();
        let freewheel = options(&[("none", "None"), ("frames", "Frames"), ("jam_sync", "Jam Sync")]);
        vec![
            self.received_row(),
            self.start_row(),
            Param::new("external", text("External Timecode Offset").to_owned(), ParamKind::text(self.external.clone())),
            Param::new("freewheel", text("Freewheel").to_owned(), ParamKind::radio(freewheel, Some(self.freewheel.clone()))),
            Param::new("freewheel_frames", text("Freewheel (frames)").to_owned(), ParamKind::int(Some(4), Some(40), self.freewheel_frames.into()))
                .visible_when("freewheel", "frames"),
            Param::new("frame_rate", text("Timecode Rate").to_owned(), ParamKind::choice(rates, Some(self.frame_rate.clone()))),
            Param::new(
                "bit_depth",
                text("Bit Depth").to_owned(),
                ParamKind::choice(options(&[("16", "16"), ("24", "24"), ("32f", "32f")]), Some(self.bit_depth.clone())),
            ),
        ]
    }

    /// The incoming position, and a button that puts it into Session Start.
    fn received_row(&self) -> Param {
        let received = self.received.clone();
        Param::custom("received", "", move |ui, fields, _| {
            let now = received.lock().map(|r| r.clone()).unwrap_or_default();
            ui.horizontal(|ui| {
                ui.label(text("Received timecode"));
                ui.monospace(now.position.as_deref().unwrap_or(text("No timecode received")));
                if let Some(warning) = &now.warning {
                    ui.label(warning);
                }
                let take = ui.add_enabled(now.position.is_some(), egui::Button::new(text("Use received position")));
                if take.clicked()
                    && let Some(position) = &now.position
                {
                    fields.set(START, FieldValue::Text(position.clone()));
                }
                take
            })
            .inner
        })
        .full_width()
    }

    /// The session start, where "=" takes the incoming position.
    fn start_row(&self) -> Param {
        let received = self.received.clone();
        Param::custom(START, text("Session Start").to_owned(), move |ui, fields, _| {
            let mut start = fields.text(START).unwrap_or_default().to_owned();
            let id = ui.make_persistent_id("session_start_label");
            let capture = ui.memory(|m| m.has_focus(id))
                && ui.input_mut(|input| {
                    let pressed = input.consume_key(Modifiers::NONE, Key::Equals);
                    if pressed {
                        input.events.retain(|event| !matches!(event, Event::Text(t) if t == "="));
                    }
                    pressed
                });
            let edit = ui.add(egui::TextEdit::singleline(&mut start).id(id));
            // The form names the row, not a field drawn in it.
            ui.ctx().accesskit_node_builder(edit.id, |node| node.set_label(text("Session Start")));
            let taken = received.lock().ok().filter(|_| capture).and_then(|r| r.position.clone());
            if taken.is_some() || edit.changed() {
                fields.set(START, FieldValue::Text(taken.unwrap_or(start)));
            }
            edit
        })
        .opens_with(self.start.clone())
    }

    /// Adds the choice of what the clips do to `rows` while the start in `values` is a new one and there are tracks.
    /// Returns why OK has to wait: until one is chosen.
    pub(super) fn ask_about_clips(&self, values: &DialogFields, rows: &mut Vec<Param>) -> Option<String> {
        if !self.has_tracks || values.text(START).is_none_or(|start| start == self.opened.0) {
            return None;
        }
        let kinds = [("relative", "Keep clips' distance from the session start"), ("timecode", "Keep clips at their timecode")]
            .map(|(id, label)| (id.to_owned(), text(label).to_owned().into()));
        let at = rows.len().min(2);
        rows.insert(at, Param::new(KEEP, text("When changing the session start").to_owned(), ParamKind::radio(kinds.into(), None)));
        values.text(KEEP).is_none_or(str::is_empty).then(|| text("Choose what the clips do when the session start changes.").to_owned())
    }

    /// The pending values as the form's fields.
    pub(super) fn fields(&self) -> DialogFields {
        DialogFields::from_pairs([
            (START, FieldValue::Text(self.start.clone())),
            (KEEP, FieldValue::Text(self.keep.clone())),
            ("external", FieldValue::Text(self.external.clone())),
            ("freewheel", FieldValue::Text(self.freewheel.clone())),
            ("freewheel_frames", FieldValue::Int(self.freewheel_frames.into())),
            ("frame_rate", FieldValue::Text(self.frame_rate.clone())),
            ("bit_depth", FieldValue::Text(self.bit_depth.clone())),
        ])
    }

    /// Takes the form's `fields` into the pending values.
    pub(super) fn store(&mut self, fields: &DialogFields) {
        for (key, into) in [
            (START, &mut self.start),
            (KEEP, &mut self.keep),
            ("external", &mut self.external),
            ("freewheel", &mut self.freewheel),
            ("frame_rate", &mut self.frame_rate),
            ("bit_depth", &mut self.bit_depth),
        ] {
            if let Some(value) = fields.text(key) {
                value.clone_into(into);
            }
        }
        if let Some(frames) = fields.int("freewheel_frames").and_then(|n| u8::try_from(n).ok()) {
            self.freewheel_frames = frames;
        }
    }

    /// The parameters OK sends to `setup.session`.
    pub(super) fn command_params(&self) -> Value {
        let mut params = json!({
            "frame_rate": self.frame_rate, "bit_depth": self.bit_depth,
            "freewheel_frames": self.freewheel_frames, "freewheel": self.freewheel,
        });
        if self.start != self.opened.0 {
            params["start_timecode"] = json!(self.start);
            // Without a new start the form doesn't show the choice: one made before the start was put back is not sent.
            if !self.keep.is_empty() {
                params["keep"] = json!(self.keep);
            }
        }
        if self.external != self.opened.1 {
            params["external_offset_timecode"] = json!(self.external);
        }
        params
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new timecode rate moves the start a little, and the clips with it if "timecode" were still sent.
    #[test]
    fn a_choice_for_the_clips_goes_with_the_new_start_it_was_made_for() {
        let mut engine = Engine::new(soundcraft_engine::demo::demo_session());
        engine.execute("setup.session", &json!({"start_timecode":"01:00:00:00"})).unwrap();
        let mut setup = SessionSetup::new(&engine);
        let clips = |e: &Engine| e.session().tracks.iter().flat_map(|t| t.clips()).map(|c| c.start).collect::<Vec<_>>();
        let (before, start) = (clips(&engine), engine.session().timecode_start);
        setup.keep = "timecode".into();
        setup.frame_rate = FrameRate::Fps23_976.label().into();
        engine.execute("setup.session", &setup.command_params()).unwrap();
        assert_ne!(engine.session().timecode_start, start);
        assert_eq!(clips(&engine), before);

        let mut setup = SessionSetup::new(&engine);
        setup.keep = "timecode".into();
        setup.start = "00:30:00:00".into();
        engine.execute("setup.session", &setup.command_params()).unwrap();
        assert_ne!(clips(&engine), before);
    }
}
