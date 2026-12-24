//! The piano roll's keyboard focus and what assistive technology reads of its notes.
//!
//! The roll is one stop in the Tab order: the note the keyboard is on (the roll itself while the clip has no notes).
//! egui's focus moves from note to note, so each one is spoken as it is reached. Only the notes near that one are
//! published, each with its place in the whole clip, so a clip of thousands of notes costs no more than a short one.
use super::{MidiEditorState, ROW_H, Roll, announce};
use crate::SoundApp;
use crate::shortcuts::{Press, adds_note, pressed_for_itself};
use crate::theme::Tokens;
use egui::accesskit::{self, Action};
use egui::{EventFilter, Id, Key, Modifiers, Rect, Sense, Stroke, StrokeKind, Ui};
use serde_json::json;
use soundcraft_midi::{Note, note_name};
use soundcraft_model::{ClipId, Session};
use soundcraft_time::TICKS_PER_QUARTER;
use std::collections::HashMap;

/// How many notes on each side of the current one are published.
const NEARBY: usize = 100;

/// Where the id of the roll's Tab stop is kept.
fn stop_key() -> Id {
    Id::unique("midi_roll_stop")
}

/// Whether the piano roll has the keyboard, which leaves Space, Undo and Redo to the shortcuts.
pub(crate) fn has_keyboard(ctx: &egui::Context) -> bool {
    let stop = ctx.data(|d| d.get_temp::<Id>(stop_key()));
    stop.is_some() && ctx.memory(|m| m.focused()) == stop
}

pub(super) fn roll_id(ui: &Ui, clip: ClipId) -> Id {
    ui.scope_id().with(("roll", clip.0))
}

fn note_id(ui: &Ui, clip: ClipId, index: usize) -> Id {
    ui.scope_id().with(("roll_note", clip.0, index))
}

/// How far one press changes the velocity.
const VELOCITY_STEP: i64 = 5;

/// The arrows edit and step through notes; Tab and Escape leave the roll.
const KEPT_KEYS: EventFilter = EventFilter { horizontal_arrows: true, vertical_arrows: true, tab: false, escape: false };

impl MidiEditorState {
    /// The note the keyboard is on: one of the selected notes when there are any. `None` without notes.
    fn current_note(&mut self, notes: usize) -> Option<usize> {
        if !self.selected.is_empty() && !self.selected.contains(&self.note_cursor) {
            self.note_cursor = self.selected.iter().copied().min().unwrap_or(0);
        }
        self.note_cursor = self.note_cursor.min(notes.checked_sub(1)?);
        Some(self.note_cursor)
    }

    /// The notes a key edits: the selected ones, or the one the keyboard is on when none is selected.
    pub(super) fn edited_notes(&mut self, notes: usize) -> Vec<usize> {
        let current = self.current_note(notes);
        let mut edited = if self.selected.is_empty() { current.into_iter().collect() } else { self.selected.clone() };
        edited.sort_unstable();
        edited
    }

    /// Keep the current note the same note after anything else changed the clip's: Undo, the mouse, a command.
    fn follow_notes(&mut self, notes: &[Note]) {
        if self.seen_notes != notes {
            self.note_cursor = followed(&self.seen_notes, notes, self.note_cursor);
            self.seen_notes = notes.to_vec();
        }
    }
}

/// Where note `at` of `old` is in `new`. A note whose value changed is matched by its place among the changed notes that
/// have in common what the change left alone: Quantize leaves the pitch, Transpose the start. When notes were only removed
/// or added it is the note itself or, if it is gone, the one after it.
fn followed(old: &[Note], new: &[Note], at: usize) -> usize {
    let key = |n: &Note| (n.start, n.pitch, n.length, n.velocity, n.channel, n.release_velocity);
    let Some(note) = old.get(at) else { return at };
    if let Some(i) = (0..new.len()).filter(|&i| new[i] == *note).min_by_key(|i| i.abs_diff(at)) {
        return i;
    }
    // The notes of `a` that `b` does not have, counting equal notes.
    let missing = |a: &[Note], b: &[Note]| -> Vec<usize> {
        let mut left: HashMap<_, usize> = HashMap::new();
        for n in b {
            *left.entry(key(n)).or_default() += 1;
        }
        let gone = |n: &Note| match left.get_mut(&key(n)) {
            Some(count) if *count > 0 => {
                *count -= 1;
                false
            }
            _ => true,
        };
        a.iter().map(gone).enumerate().filter_map(|(i, gone)| gone.then_some(i)).collect()
    };
    let (removed, added) = (missing(old, new), missing(new, old));
    let place = removed.iter().filter(|&&i| i < at).count();
    if removed.len() != added.len() {
        return at - place;
    }
    // Whether the change left `value` alone, by all the changed notes: one of them may have moved to where another was.
    let left_alone = |value: fn(&Note) -> i64| {
        let sorted = |notes: &[Note], changed: &[usize]| -> Vec<i64> {
            let mut values: Vec<i64> = changed.iter().map(|&i| value(&notes[i])).collect();
            values.sort_unstable();
            values
        };
        sorted(old, &removed) == sorted(new, &added)
    };
    let mut kept: Vec<fn(&Note, &Note) -> bool> = Vec::new();
    if left_alone(|n| n.pitch.into()) {
        kept.push(|a, b| alike(a, b) && a.pitch == b.pitch);
    }
    if left_alone(|n| n.start) {
        kept.push(|a, b| alike(a, b) && a.start == b.start);
    }
    kept.push(alike);
    let same_place = |kept: fn(&Note, &Note) -> bool| {
        let of = |notes: &[Note], changed: &[usize]| -> Vec<usize> { changed.iter().copied().filter(|&i| kept(note, &notes[i])).collect() };
        let (before, after) = (of(old, &removed), of(new, &added));
        let place = before.iter().position(|&i| i == at)?;
        (before.len() == after.len()).then(|| after.get(place).copied()).flatten()
    };
    kept.into_iter().find_map(same_place).or_else(|| added.get(place).copied()).unwrap_or(at)
}

/// Whether two notes differ at most in where they are: what moving notes leaves alone. Alike notes that move together
/// stay in order, others may not: at one place the shorter is first.
fn alike(a: &Note, b: &Note) -> bool {
    (a.length, a.velocity, a.channel, a.release_velocity) == (b.length, b.velocity, b.channel, b.release_velocity)
}

/// Settle which widget is the roll's Tab stop this frame, and keep the focus on it when the note it was on moved to
/// another index, was deleted, or gave way to another clip's. Assistive technology may ask for any note published.
pub(super) fn settle(app: &mut SoundApp, ui: &Ui, clip: ClipId, notes: &[Note]) {
    app.midi.follow_notes(notes);
    let mut had = has_keyboard(ui.ctx());
    let assisted = ui.input(|input| input.events.iter().any(|e| matches!(e, egui::Event::AccessKitActionRequest(_))));
    if let Some(current) = app.midi.current_note(notes.len()).filter(|_| assisted) {
        let asked = nearby(current, notes.len()).find_map(|i| {
            let id = note_id(ui, clip, i);
            ui.input(|input| {
                let click = input.has_accesskit_action_request(id, Action::Click);
                (click || input.has_accesskit_action_request(id, Action::Focus)).then_some((i, click))
            })
        });
        if let Some((i, click)) = asked {
            // Reaching a note leaves a selection it is part of alone; a click selects it.
            if click {
                app.midi.selected = vec![i];
            } else if !app.midi.selected.contains(&i) {
                app.midi.selected.clear();
            }
            app.midi.note_cursor = i;
            had = true;
        }
    }
    let stop = app.midi.current_note(notes.len()).map_or_else(|| roll_id(ui, clip), |i| note_id(ui, clip, i));
    ui.data_mut(|d| d.insert_temp(stop_key(), stop));
    if had {
        // With its filter, or an arrow held through the change of note would take the focus out of the roll.
        ui.memory_mut(|m| m.request_focus_with_filter(stop, KEPT_KEYS));
    }
}

/// The notes published while the keyboard is on `current`.
fn nearby(current: usize, notes: usize) -> std::ops::Range<usize> {
    current.saturating_sub(NEARBY)..current.saturating_add(NEARBY + 1).min(notes)
}

/// A note in words: its pitch as the roll's keys name it, where it starts, how long it is and its velocity.
fn note_words(s: &Session, base_tick: i64, n: &Note) -> String {
    let at = s.tempo.bar_beat_at_tick(base_tick.saturating_add(n.start));
    crate::localized_format!(
        "{note}, starts at {bar}|{beat}|{tick}, length {beats}|{ticks}, velocity {velocity}",
        note = note_name(n.pitch),
        bar = at.bar,
        beat = at.beat,
        tick = format!("{:03}", at.tick),
        beats = n.length / TICKS_PER_QUARTER,
        ticks = format!("{:03}", n.length % TICKS_PER_QUARTER),
        velocity = n.velocity
    )
}

/// The keys of the focused roll, for the header and for screen readers. The edits come first: a narrow header cuts the end off.
pub(super) fn key_help(ctx: &egui::Context) -> String {
    let mac = ctx.os().is_mac();
    let key = |k| crate::shortcuts::display_shortcut(k, mac);
    crate::localized_format!(
        "arrows: move · Enter: add a note after it · Page Up / Page Down: velocity · Delete: remove · {left} / {right} / Home / End: go to a note, Shift: select more · {all}: select all",
        left = key("Cmd+Left"),
        right = key("Cmd+Right"),
        all = key("Cmd+A")
    )
}

/// Publish the notes around the current one as the options of a list, and outline the current one while it has the focus.
pub(super) fn show(app: &mut SoundApp, ui: &mut Ui, g: &Roll<'_>, clip: ClipId, base_tick: i64, label: &str) {
    let notes = &g.sequence.notes;
    let Some(current) = app.midi.current_note(notes.len()) else {
        if ui.memory(|m| m.has_focus(roll_id(ui, clip))) {
            outline(ui.painter(), g.roll.shrink(5.0));
        }
        ui.ctx().accesskit_node_builder(roll_id(ui, clip), |node| node.set_description(crate::localization::text("Enter: add a note")));
        return;
    };
    let mut child = ui.new_child(egui::UiBuilder::new().id_salt(("roll_notes", clip.0)).max_rect(g.roll));
    child.shrink_clip_rect(g.roll);
    let list = child.unique_id();
    // Before the node is built: the builder holds the context's lock.
    let keys = key_help(ui.ctx());
    let published = ui.ctx().accesskit_node_builder(list, |node| {
        node.set_role(egui::accesskit::Role::ListBox);
        node.set_label(crate::localized_format!("Notes, {editor}", editor = label));
        node.set_multiselectable();
        node.set_description(keys);
        node.set_size_of_set(notes.len());
    });
    let s = app.engine.session_arc();
    let rect_of = |n: &Note| g.note_rect(n.start, n.length, i32::from(n.pitch));
    if published.is_some() {
        let near = nearby(current, notes.len());
        let mut selected = vec![false; near.len()];
        for i in app.midi.selected.iter().filter_map(|i| i.checked_sub(near.start)) {
            if let Some(on) = selected.get_mut(i) {
                *on = true;
            }
        }
        for (i, on) in near.zip(selected) {
            let n = &notes[i];
            let id = note_id(ui, clip, i);
            ui.ctx().register_accesskit_parent(id, list);
            let words = note_words(&s, base_tick, n);
            ui.ctx().accesskit_node_builder(id, |node| {
                node.set_role(egui::accesskit::Role::ListBoxOption);
                node.set_label(words);
                node.set_selected(on);
                // Counted from zero: the screen reader's side adds the one.
                node.set_position_in_set(i);
                node.add_action(Action::Focus);
                node.add_action(Action::Click);
                set_place(node, rect_of(n), g.roll);
            });
        }
    }
    // The one Tab stop. It takes no pointer input: the roll under it does.
    let n = &notes[current];
    let resp = child.interact(rect_of(n), note_id(ui, clip, current), Sense::focusable_noninteractive());
    // `interact` gave its node the whole rectangle.
    ui.ctx().accesskit_node_builder(resp.id, |node| set_place(node, resp.rect, g.roll));
    // Also when another note took the focused one's place, or its pitch changed.
    let revealed = resp.has_focus().then_some(n.pitch);
    if resp.gained_focus() || (revealed.is_some() && revealed != app.midi.revealed) {
        reveal(&mut app.midi.scroll, g, n.pitch);
        ui.ctx().request_repaint();
    }
    app.midi.revealed = revealed;
    if resp.has_focus() {
        outline(child.painter(), resp.rect);
    }
}

/// Where a note is on screen, for assistive technology: what shows of it, and nowhere when it is scrolled out of `roll`.
fn set_place(node: &mut accesskit::Node, note: Rect, roll: Rect) {
    let seen = note.intersect(roll);
    if seen.is_positive() {
        let (min, max) = (seen.min, seen.max);
        node.set_bounds(accesskit::Rect { x0: min.x.into(), y0: min.y.into(), x1: max.x.into(), y1: max.y.into() });
    } else {
        node.clear_bounds();
    }
}

/// The outline of the focused note, or of the roll while it has none: the fretboard cursor's colour, bold enough to find
/// among many small notes, between dark lines that part it from the notes beside it. The roll is dark in every theme.
fn outline(p: &egui::Painter, r: Rect) {
    let t = Tokens::current();
    p.rect_stroke(r.expand(1.0), 3.0, Stroke::new(4.5, super::ROW_BLACK), StrokeKind::Outside);
    p.rect_stroke(r.expand(2.0), 3.0, Stroke::new(2.5, t.fret_cursor), StrokeKind::Outside);
}

/// Move `scroll` so `pitch`'s row is whole.
fn reveal(scroll: &mut f32, g: &Roll<'_>, pitch: u8) {
    let top = f32::from(127 - pitch.min(127)) * ROW_H;
    *scroll = scroll.min(top).max(top + ROW_H - g.roll.height());
}

/// Which note a key goes to from `current`, and whether Shift was held with it: Cmd (Ctrl) with Left or Right the one
/// before or after, Home and End the first and last.
fn step(ui: &Ui, current: usize, last: usize) -> Option<(usize, bool)> {
    let targets = [
        (Modifiers::COMMAND, Key::ArrowRight, (current + 1).min(last)),
        (Modifiers::COMMAND, Key::ArrowLeft, current.saturating_sub(1)),
        (Modifiers::NONE, Key::Home, 0),
        (Modifiers::NONE, Key::End, last),
    ];
    let mac = ui.ctx().os().is_mac();
    // Shift first: a chord matches with an extra Shift too.
    ui.input_mut(|i| {
        targets.into_iter().find_map(|(mods, key, to)| {
            pressed_for_itself(i, key, mac, |_| true)?;
            [true, false].into_iter().find(|&shift| i.consume_key(if shift { mods | Modifiers::SHIFT } else { mods }, key)).map(|shift| (to, shift))
        })
    })
}

/// The velocity step Page Up or Page Down asks for. Alt with the arrows is taken: Previous and Next Pattern, and the notes' ends.
fn velocity_pressed(ui: &Ui) -> Option<i64> {
    let mac = ui.ctx().os().is_mac();
    ui.input(|i| {
        let press = |key| pressed_for_itself(i, key, mac, |m| m.is_none()).is_some();
        if press(Key::PageUp) { Some(VELOCITY_STEP) } else { press(Key::PageDown).then_some(-VELOCITY_STEP) }
    })
}

/// Whether a key that adds a note was pressed. A held one counts once, or it would fill the clip with notes.
fn add_pressed(ui: &Ui) -> bool {
    let mac = ui.ctx().os().is_mac();
    ui.input(|i| i.events.iter().filter_map(Press::of).any(|(press, repeat)| !repeat && adds_note(press, mac)))
}

/// The first grid line at or after `tick`.
fn grid_line_after(tick: i64, grid: i64) -> i64 {
    let grid = grid.max(1);
    let over = tick.rem_euclid(grid);
    if over == 0 { tick } else { tick.saturating_add(grid - over) }
}

/// The note Enter adds: like the current one, on the first grid line after it where no note of its pitch sounds.
/// `None` when that is past the clip's end.
fn note_after(g: &Roll<'_>, current: &Note) -> Option<Note> {
    let end = |n: &Note| n.start.saturating_add(n.length);
    let mut start = grid_line_after(end(current), g.grid_ticks);
    // In order of their starts, so one pass finds the gap.
    for n in g.sequence.notes.iter().filter(|n| (n.pitch, n.channel) == (current.pitch, current.channel)) {
        if n.start < start.saturating_add(current.length) && end(n) > start {
            start = grid_line_after(end(n), g.grid_ticks);
        }
    }
    let room = g.len_ticks.saturating_sub(start);
    (room > 0).then(|| Note { start, length: current.length.min(room), ..*current })
}

/// The first note of an empty clip: at the insertion point when that is in the clip, else at its start, on the piano key
/// the keyboard chose last.
fn first_note(app: &SoundApp, g: &Roll<'_>, base_tick: i64) -> Note {
    let s = app.engine.session();
    let at = s.tempo.samples_to_ticks(s.edit.selection.start, s.sample_rate).saturating_sub(base_tick);
    let grid = g.grid_ticks.max(1);
    let start = if (0..g.len_ticks).contains(&at) { at - at % grid } else { 0 };
    Note { pitch: app.midi.key.unwrap_or(60), velocity: 100, release_velocity: 64, channel: 0, start, length: grid.min(g.len_ticks - start) }
}

/// Add `note`, go to it and select it.
fn add_note(app: &mut SoundApp, g: &Roll<'_>, clip: ClipId, base_tick: i64, note: Note) {
    let added = app.run_note_edit(
        "midi.note_add",
        json!({"clip": clip.0, "pitch": note.pitch, "start_ticks": note.start, "length_ticks": note.length, "velocity": note.velocity, "channel": note.channel}),
    );
    let at = match added {
        Ok(reply) => reply["index"].as_u64().and_then(|i| usize::try_from(i).ok()).unwrap_or(0),
        Err(e) => return announce(app, e),
    };
    app.midi.seen_notes = super::clip_notes(app.engine.session(), clip).unwrap_or_default().to_vec();
    app.midi.note_cursor = at;
    app.midi.selected = vec![at];
    reveal(&mut app.midi.scroll, g, note.pitch);
    let words = crate::localized_format!("Note added: {note}", note = note_words(app.engine.session(), base_tick, &note));
    announce(app, words);
}

/// Change the velocity of the edited notes by `add`, and say the current one's.
fn change_velocity(app: &mut SoundApp, g: &Roll<'_>, clip: ClipId, base_tick: i64, add: i64) {
    let notes = &g.sequence.notes;
    let edited = app.midi.edited_notes(notes.len());
    // At the end of the range nothing changes: no command, so no empty undo step.
    let changes = |n: &Note| (i64::from(n.velocity) + add).clamp(1, 127) != i64::from(n.velocity);
    if edited.iter().filter_map(|&i| notes.get(i)).any(changes) {
        let reply = match app.run_note_edit("midi.notes_velocity", json!({"clip": clip.0, "indices": edited, "add": add})) {
            Ok(reply) => reply,
            Err(e) => return announce(app, e),
        };
        // Notes stored out of order are sorted by this.
        app.midi.follow_moves(&reply);
        app.midi.seen_notes = super::clip_notes(app.engine.session(), clip).unwrap_or_default().to_vec();
    }
    let Some(n) = app.midi.seen_notes.get(app.midi.note_cursor).copied() else { return };
    let words = note_words(app.engine.session(), base_tick, &n);
    let words =
        if edited.len() > 1 { crate::localized_format!("Velocity changed, notes: {n}. {note}", n = edited.len(), note = words) } else { words };
    announce(app, words);
}

/// The keys of the focused roll: go to a note and select it (with Shift, add it to the selection), select all, add a note,
/// move, change the velocity and delete. An edit is announced, since the note it changed may be spoken only when the focus reaches it.
pub(super) fn keys(app: &mut SoundApp, ui: &Ui, g: &Roll<'_>, clip: ClipId, base_tick: i64) {
    let notes = &g.sequence.notes;
    let Some(current) = app.midi.current_note(notes.len()) else {
        if app.midi.drag.is_none() && add_pressed(ui) {
            add_note(app, g, clip, base_tick, first_note(app, g, base_tick));
        }
        return;
    };
    if let Some((next, extend)) = step(ui, current, notes.len() - 1) {
        if !extend {
            app.midi.selected.clear();
        } else if app.midi.selected.is_empty() {
            app.midi.selected.push(current);
        }
        // Home and End go past other notes, which Shift takes along too.
        for i in if extend { current.min(next)..=current.max(next) } else { next..=next } {
            if !app.midi.selected.contains(&i) {
                app.midi.selected.push(i);
            }
        }
        app.midi.note_cursor = next;
        ui.ctx().request_repaint();
        return;
    }
    if super::select_all_pressed(ui) {
        app.midi.selected = (0..notes.len()).collect();
        announce(app, crate::localized_format!("Notes selected: {n}", n = notes.len()));
        return;
    }
    // A drag held on a note names it by index, which a nudge or a Delete would shift to another note (#2849).
    if app.midi.drag.is_some() {
        return;
    }
    if let Some((ticks, semitones)) = super::nudge_pressed(ui, g.grid_ticks) {
        let edited = app.midi.edited_notes(notes.len());
        // The current one keeps its place among those of the moved notes that are like it.
        let like = |all: &[Note], of: &[usize]| -> Vec<usize> {
            of.iter().copied().filter(|&i| all.get(i).is_some_and(|n| alike(n, &notes[current]))).collect()
        };
        let place = like(notes, &edited).iter().position(|&i| i == current).unwrap_or(0);
        if let Err(e) = super::move_notes(app, clip, &edited, ticks, semitones) {
            announce(app, e);
            return;
        }
        app.midi.seen_notes = super::clip_notes(app.engine.session(), clip).unwrap_or_default().to_vec();
        if let Some(&at) = like(&app.midi.seen_notes, &app.midi.selected).get(place) {
            app.midi.note_cursor = at;
        }
        let words = {
            let s = app.engine.session();
            super::clip_notes(s, clip).and_then(|now| now.get(app.midi.note_cursor)).map(|n| {
                reveal(&mut app.midi.scroll, g, n.pitch);
                note_words(s, base_tick, n)
            })
        };
        if let Some(words) = words {
            let words = if edited.len() > 1 { crate::localized_format!("Notes moved: {n}. {note}", n = edited.len(), note = words) } else { words };
            announce(app, words);
        }
        return;
    }
    if let Some(add) = velocity_pressed(ui) {
        change_velocity(app, g, clip, base_tick, add);
        return;
    }
    if add_pressed(ui) {
        match note_after(g, &notes[current]) {
            Some(note) => add_note(app, g, clip, base_tick, note),
            None => announce(app, crate::localization::text("No room for another note before the clip's end").to_owned()),
        }
        return;
    }
    if super::delete_pressed(ui) {
        let edited = app.midi.edited_notes(notes.len());
        if app.run_note_edit("midi.note_delete", json!({"clip": clip.0, "indices": edited})).is_ok() {
            // The focus goes to the note after the current one (see `followed`).
            app.midi.selected.clear();
            announce(app, crate::localized_format!("Notes deleted: {n}", n = edited.len()));
        }
    }
}
