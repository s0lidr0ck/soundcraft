//! The MIDI Editor's piano roll by keyboard: a note takes egui's focus, the keys act on it wherever the pointer is, and
//! assistive technology reads the notes and what an edit did to them.
use egui::accesskit::{Live, Role};
use egui::{Event, Key, Modifiers, vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use serde_json::json;
use soundcraft_midi::Note;
use soundcraft_ui_egui::{Services, SoundApp};

const STEP: i64 = soundcraft_time::TICKS_PER_QUARTER;

/// An editor on a clip holding a note at each of `pitches`, a beat apart. The pointer is never over the window.
fn harness(pitches: &[u8]) -> (Harness<'static, SoundApp>, u64) {
    let mut app = SoundApp::new(soundcraft_engine::demo::demo_engine(), None, Services::default());
    app.ui.show_midi_editor = true;
    let clip = app.run("midi.new_clip", json!({"track": "Keys", "start": 0, "length": 480_000})).unwrap()["clip"].as_u64().unwrap();
    for (i, pitch) in pitches.iter().enumerate() {
        let start = STEP * i64::try_from(i).unwrap();
        app.run("midi.note_add", json!({"clip": clip, "pitch": pitch, "start_ticks": start, "length_ticks": STEP / 2})).unwrap();
    }
    app.run("edit.select", json!({"clips": [clip]})).unwrap();
    let mut h =
        Harness::builder().with_context_setup(soundcraft_ui_egui::framework::install_headless).with_size(vec2(1600.0, 1000.0)).build_ui_state(
            |ui, app: &mut SoundApp| {
                app.logic(&ui.ctx().clone());
                app.ui(ui);
            },
            app,
        );
    h.run_steps(4);
    (h, clip)
}

fn press_with(h: &mut Harness<'_, SoundApp>, key: Key, modifiers: Modifiers) {
    for pressed in [true, false] {
        h.event_modifiers(Event::Key { key, physical_key: None, pressed, repeat: false, modifiers }, modifiers);
        h.run_steps(2);
    }
}

fn press(h: &mut Harness<'_, SoundApp>, key: Key) {
    press_with(h, key, Modifiers::NONE);
}

fn notes(h: &Harness<'_, SoundApp>, clip: u64) -> Vec<Note> {
    match h.state().engine.session().find_clip(soundcraft_model::ClipId(clip)).map(|(_, c)| c.content.clone()) {
        Some(soundcraft_model::ClipContent::Midi { sequence }) => sequence.notes,
        _ => Vec::new(),
    }
}

/// The published notes: each one's name and whether it is selected.
fn published(h: &Harness<'_, SoundApp>) -> Vec<(String, bool)> {
    h.query_all_by_role(Role::ListBoxOption)
        .map(|n| (n.accesskit_node().label().unwrap_or_default(), n.accesskit_node().is_selected() == Some(true)))
        .filter(|(name, _)| name.contains("velocity"))
        .collect()
}

/// The name of the note that has the focus.
fn focused(h: &Harness<'_, SoundApp>) -> Option<String> {
    h.query_all_by_role(Role::ListBoxOption).find(|n| n.accesskit_node().is_focused()).and_then(|n| n.accesskit_node().label())
}

/// Reach the roll with Tab alone.
fn tab_to_roll(h: &mut Harness<'_, SoundApp>) {
    for _ in 0..400 {
        press(h, Key::Tab);
        if focused(h).is_some_and(|name| name.contains("velocity")) {
            return;
        }
    }
    panic!("Tab never reached a note");
}

/// Give the current note the focus as assistive technology would.
fn focus_roll(h: &mut Harness<'_, SoundApp>) {
    let first = published(h).first().expect("a published note").0.clone();
    h.get_by_role_and_label(Role::ListBoxOption, &first).focus();
    h.run_steps(2);
    assert!(focused(h).is_some(), "the note took no focus");
}

#[test]
fn tab_reaches_a_note_the_keys_edit_it_and_tab_leaves_it() {
    let (mut h, clip) = harness(&[60, 64, 67]);
    tab_to_roll(&mut h);
    let before = notes(&h, clip);
    assert!(published(&h).iter().all(|(_, selected)| !selected), "reaching the roll selects nothing");
    press_with(&mut h, Key::ArrowRight, Modifiers::COMMAND);
    press(&mut h, Key::ArrowUp);
    let after = notes(&h, clip);
    assert_eq!(after[1].pitch, before[1].pitch + 1, "Up transposes the second note");
    assert_eq!((after[0], after[2]), (before[0], before[2]), "and no other");
    assert!(focused(&h).unwrap().starts_with(&soundcraft_midi::note_name(after[1].pitch)), "the focus names the note's new pitch");
    press(&mut h, Key::Tab);
    assert!(focused(&h).is_none(), "the roll is no keyboard trap");
}

/// Keys that arrive one a frame, as a held arrow sends them, never take the focus out while it goes from note to note.
#[test]
fn a_held_arrow_keeps_the_focus_in_the_roll() {
    let (mut h, clip) = harness(&[60, 72, 64, 67]);
    focus_roll(&mut h);
    let mut key = |key, modifiers| {
        // `event_modifiers` would put frames without a key between these.
        h.event(Event::Key { key, physical_key: None, pressed: true, repeat: true, modifiers });
        h.step();
        assert!(focused(&h).is_some(), "{key:?} took the focus out of the roll");
    };
    for _ in 0..40 {
        key(Key::ArrowRight, Modifiers::NONE);
    }
    for _ in 0..3 {
        key(Key::ArrowLeft, Modifiers::COMMAND);
        key(Key::ArrowUp, Modifiers::NONE);
    }
    assert_eq!(notes(&h, clip).last().map(|n| n.pitch), Some(60), "the held arrow moved the first note past the others");
}

/// With nothing selected the keys edit the focused note, so it has to stay the same note whatever changes the others.
#[test]
fn the_focus_stays_with_its_note_through_undo_and_outside_edits() {
    let (mut h, clip) = harness(&[60, 72, 64]);
    focus_roll(&mut h);
    let on = |h: &Harness<'_, SoundApp>, pitch: u8, after: &str| {
        let name = focused(h).unwrap_or_default();
        assert!(name.starts_with(&format!("{},", soundcraft_midi::note_name(pitch))), "after {after} the focus is on {name}");
    };
    // A note added before it.
    h.state_mut().run("midi.note_add", json!({"clip": clip, "pitch": 40, "start_ticks": 0, "length_ticks": STEP / 4})).unwrap();
    h.run_steps(2);
    on(&h, 60, "an added note");
    // It moved past the others, and Undo brought it back.
    let at = notes(&h, clip).iter().position(|n| n.pitch == 60).unwrap();
    h.state_mut().run("midi.notes_move", json!({"clip": clip, "indices": [at], "ticks": STEP * 5, "semitones": 1})).unwrap();
    h.run_steps(2);
    on(&h, 61, "a move");
    press_with(&mut h, Key::Z, Modifiers::COMMAND);
    on(&h, 60, "Undo");
    h.state_mut().midi.selected.clear();
    press(&mut h, Key::Delete);
    let mut left: Vec<u8> = notes(&h, clip).iter().map(|n| n.pitch).collect();
    left.sort_unstable();
    assert_eq!(left, [40, 64, 72], "Delete took the focused note");
}

#[test]
fn a_held_delete_takes_one_note_and_the_next_one_is_scrolled_to() {
    let (mut h, clip) = harness(&[10, 120, 118]);
    focus_roll(&mut h);
    for _ in 0..5 {
        h.event(Event::Key { key: Key::Delete, physical_key: None, pressed: true, repeat: true, modifiers: Modifiers::NONE });
        h.step();
    }
    h.run_steps(2);
    let left: Vec<u8> = notes(&h, clip).iter().map(|n| n.pitch).collect();
    assert_eq!(left, [120, 118]);
    focused_note_is_in_view(&h);
}

/// Screen readers find the notes inside their list, and may put the focus on any of them.
#[test]
fn the_notes_are_in_a_list_and_any_of_them_takes_the_focus() {
    let (mut h, clip) = harness(&[60, 64, 67]);
    let list = h.query_all_by_role(Role::ListBox).find(|n| n.accesskit_node().label().is_some_and(|l| l.starts_with("Notes, "))).expect("the list");
    let inside = list.children_recursive().filter(|n| n.accesskit_node().role() == Role::ListBoxOption).count();
    assert_eq!(inside, notes(&h, clip).len(), "the notes are not inside the list");
    let last = published(&h).last().unwrap().0.clone();
    h.get_by_role_and_label(Role::ListBoxOption, &last).focus();
    h.run_steps(2);
    assert_eq!(focused(&h), Some(last));
    // Places count from zero, up to one less than the list's size.
    let list = h.query_all_by_role(Role::ListBox).find(|n| n.accesskit_node().label().is_some_and(|l| l.starts_with("Notes, "))).expect("the list");
    let places: Vec<_> = h
        .query_all_by_role(Role::ListBoxOption)
        .filter(|n| n.accesskit_node().label().is_some_and(|l| l.contains("velocity")))
        .map(|n| n.accesskit_node().data().position_in_set())
        .collect();
    assert_eq!(places, (0..list.accesskit_node().data().size_of_set().unwrap()).map(Some).collect::<Vec<_>>());
    press_with(&mut h, Key::Tab, Modifiers::SHIFT);
    assert!(focused(&h).is_none(), "Shift+Tab leaves the roll");
}

/// Moving past a neighbour re-sorts the notes: the focus and the next key stay with the moved note.
#[test]
fn the_focus_follows_a_note_moved_past_another() {
    let (mut h, clip) = harness(&[60, 72]);
    focus_roll(&mut h);
    while notes(&h, clip)[0].pitch == 60 {
        press(&mut h, Key::ArrowRight);
        assert!(focused(&h).unwrap().starts_with(&soundcraft_midi::note_name(60)), "the focus left the moved note");
    }
    press(&mut h, Key::ArrowDown);
    let pitches: Vec<u8> = notes(&h, clip).iter().map(|n| n.pitch).collect();
    assert_eq!(pitches, [72, 59], "Down edits the moved note");
}

/// Of several notes moved past another, the focus stays on the one it was on.
#[test]
fn the_focus_keeps_its_note_among_several_moved_past_another() {
    let (mut h, clip) = harness(&[60, 72, 64]);
    focus_roll(&mut h);
    press_with(&mut h, Key::Home, Modifiers::NONE);
    press_with(&mut h, Key::ArrowRight, Modifiers::COMMAND | Modifiers::SHIFT);
    while notes(&h, clip)[2].pitch == 64 {
        press(&mut h, Key::ArrowRight);
        assert!(focused(&h).unwrap().starts_with(&soundcraft_midi::note_name(72)), "the focus left its note: {:?}", focused(&h));
    }
}

#[test]
fn shift_extends_the_selection_and_delete_leaves_the_focus_on_a_note_left() {
    let (mut h, clip) = harness(&[60, 62, 64, 65]);
    focus_roll(&mut h);
    press_with(&mut h, Key::ArrowRight, Modifiers::COMMAND);
    press_with(&mut h, Key::ArrowRight, Modifiers::COMMAND | Modifiers::SHIFT);
    let selected: Vec<bool> = published(&h).iter().map(|(_, s)| *s).collect();
    assert_eq!(selected, [false, true, true, false], "the second and third notes are selected");
    press(&mut h, Key::Delete);
    let pitches: Vec<u8> = notes(&h, clip).iter().map(|n| n.pitch).collect();
    assert_eq!(pitches, [60, 65]);
    assert!(focused(&h).unwrap().starts_with(&soundcraft_midi::note_name(65)), "the note after the deleted ones has the focus");
    // The last note deleted leaves the roll itself focused, not nothing.
    press_with(&mut h, Key::A, Modifiers::COMMAND);
    press(&mut h, Key::Delete);
    assert!(notes(&h, clip).is_empty());
    assert!(h.query_all_by_role(Role::Canvas).any(|n| n.accesskit_node().is_focused()), "the empty roll has the focus");
}

/// From a note that is only focused, Shift selects it along with the one it goes to.
#[test]
fn shift_with_nothing_selected_takes_the_focused_note_along() {
    let (mut h, clip) = harness(&[60, 62, 64]);
    focus_roll(&mut h);
    press_with(&mut h, Key::ArrowRight, Modifiers::COMMAND | Modifiers::SHIFT);
    press(&mut h, Key::Delete);
    let pitches: Vec<u8> = notes(&h, clip).iter().map(|n| n.pitch).collect();
    assert_eq!(pitches, [64]);
}

/// Home and End go past notes, and Shift takes those along too.
#[test]
fn shift_with_home_and_end_selects_every_note_on_the_way() {
    let selected = |h: &Harness<'_, SoundApp>| -> Vec<bool> { published(h).iter().map(|(_, s)| *s).collect() };
    let (mut h, _) = harness(&[60, 62, 64, 65]);
    focus_roll(&mut h);
    press_with(&mut h, Key::ArrowRight, Modifiers::COMMAND);
    press_with(&mut h, Key::End, Modifiers::SHIFT);
    assert_eq!(selected(&h), [false, true, true, true]);
    press_with(&mut h, Key::ArrowLeft, Modifiers::COMMAND);
    press_with(&mut h, Key::Home, Modifiers::SHIFT);
    assert_eq!(selected(&h), [true, true, true, false]);
}

/// Notes can trade places when they are moved together: at one start and pitch the shorter is first.
#[test]
fn the_focus_keeps_its_note_when_the_ones_changed_with_it_trade_places() {
    let long = |h: &Harness<'_, SoundApp>, clip: u64| notes(h, clip).iter().position(|n| n.length == STEP).unwrap();
    for by_key in [true, false] {
        let (mut h, clip) = harness(&[]);
        for (pitch, length) in [(1, STEP), (2, STEP / 4)] {
            h.state_mut().run("midi.note_add", json!({"clip": clip, "pitch": pitch, "start_ticks": 0, "length_ticks": length})).unwrap();
        }
        h.state_mut().midi.selected.clear();
        h.run_steps(2);
        focus_roll(&mut h);
        let name = focused(&h).unwrap();
        assert_eq!(long(&h, clip), 0, "the focus starts on the long note, the lower one: {name}");
        if by_key {
            press_with(&mut h, Key::A, Modifiers::COMMAND);
            press_with(&mut h, Key::ArrowDown, Modifiers::SHIFT);
        } else {
            h.state_mut().run("midi.notes_move", json!({"clip": clip, "indices": [0, 1], "ticks": 0, "semitones": -12})).unwrap();
            h.run_steps(2);
        }
        assert_eq!(long(&h, clip), 1, "they traded places");
        let length = |name: &str| name.split("length ").nth(1).unwrap().split(',').next().unwrap().to_owned();
        assert_eq!(length(&focused(&h).unwrap()), length(&name), "by key: {by_key}");
    }
    // Quantize puts a high note and the low one just after it on one beat, the low one first.
    let (mut h, clip) = harness(&[]);
    for (pitch, start) in [(64, STEP - 25), (60, STEP - 20)] {
        h.state_mut().run("midi.note_add", json!({"clip": clip, "pitch": pitch, "start_ticks": start, "length_ticks": STEP / 2})).unwrap();
    }
    h.state_mut().midi.selected.clear();
    h.run_steps(2);
    focus_roll(&mut h);
    let name = focused(&h).unwrap();
    h.state_mut().run("event.quantize", json!({"clips": [clip], "grid": "1/4"})).unwrap();
    h.run_steps(2);
    assert_eq!(notes(&h, clip).iter().map(|n| (n.pitch, n.start)).collect::<Vec<_>>(), [(60, STEP), (64, STEP)]);
    assert_eq!(focused(&h).unwrap().split(',').next(), name.split(',').next(), "after Quantize");
    // Transpose takes the first note to the pitch the second one had.
    let (mut h, clip) = harness(&[60, 61]);
    focus_roll(&mut h);
    press_with(&mut h, Key::ArrowRight, Modifiers::COMMAND);
    h.state_mut().midi.selected.clear();
    h.run_steps(2);
    let name = focused(&h).unwrap();
    h.state_mut().run("event.transpose", json!({"clips": [clip], "semitones": 1})).unwrap();
    h.run_steps(2);
    assert_eq!(notes(&h, clip).iter().map(|n| n.pitch).collect::<Vec<_>>(), [61, 62]);
    assert_eq!(focused(&h).unwrap().split(", ").nth(1), name.split(", ").nth(1), "after Transpose");
}

/// A focused note that is scrolled away isn't said to be somewhere outside the roll.
#[test]
fn a_focused_note_scrolled_out_of_the_roll_has_no_place_on_screen() {
    let (mut h, _) = harness(&[10, 120]);
    focus_roll(&mut h);
    let placed = |h: &Harness<'_, SoundApp>| {
        h.query_all_by_role(Role::ListBoxOption).find(|n| n.accesskit_node().is_focused()).unwrap().accesskit_node().data().bounds().is_some()
    };
    assert!(placed(&h));
    h.state_mut().midi.scroll = 0.0;
    h.run_steps(2);
    assert!(!placed(&h));
}

/// Copy, Cut and Duplicate are the notes' while the roll has the focus, also with the pointer elsewhere.
#[test]
fn the_edit_keys_act_on_the_notes_from_a_focused_note() {
    let (mut h, clip) = harness(&[60, 64, 67]);
    // How many notes a paste brings, taken back again.
    let copied = |h: &mut Harness<'_, SoundApp>| {
        let before = notes(h, clip).len();
        h.state_mut().run("midi.notes_paste", json!({"clip": clip, "at_ticks": STEP * 4})).unwrap();
        let brought = notes(h, clip).len() - before;
        h.state_mut().run("edit.undo", json!({})).unwrap();
        h.run_steps(2);
        brought
    };
    focus_roll(&mut h);
    press_with(&mut h, Key::C, Modifiers::COMMAND);
    assert_eq!(copied(&mut h), 1, "with none selected, Copy takes the focused note");
    press_with(&mut h, Key::A, Modifiers::COMMAND);
    press_with(&mut h, Key::C, Modifiers::COMMAND);
    assert_eq!(copied(&mut h), 3);
    press_with(&mut h, Key::A, Modifiers::COMMAND);
    press_with(&mut h, Key::D, Modifiers::COMMAND);
    assert_eq!(notes(&h, clip).len(), 6, "Duplicate adds a copy of each");
}

/// With no note selected, Cut takes the focused note, not the clip it is in.
#[test]
fn cut_from_a_focused_note_leaves_the_clip() {
    let (mut h, clip) = harness(&[60, 64, 67]);
    focus_roll(&mut h);
    press_with(&mut h, Key::X, Modifiers::COMMAND);
    let left: Vec<u8> = notes(&h, clip).iter().map(|n| n.pitch).collect();
    assert_eq!(left, [64, 67]);
    assert!(focused(&h).is_some(), "the focus goes to a note that is left");
    // Once the last note is gone there is nothing to cut, and the clip still isn't it.
    for left in [1, 0, 0] {
        press_with(&mut h, Key::X, Modifiers::COMMAND);
        assert!(h.state().engine.session().find_clip(soundcraft_model::ClipId(clip)).is_some(), "Cut took the clip");
        assert_eq!(notes(&h, clip).len(), left);
        assert!(!h.state().ui.status.contains("indices"), "{}", h.state().ui.status);
    }
    press_with(&mut h, Key::Z, Modifiers::COMMAND);
    assert_eq!(notes(&h, clip).len(), 1, "one Undo brings one note back");
}

/// The menu opened by key is for the focused note when none is selected, and only for that one.
#[test]
fn the_note_menu_opened_by_key_is_for_the_focused_note() {
    let (mut h, clip) = harness(&[60, 64, 67]);
    focus_roll(&mut h);
    press_with(&mut h, Key::F10, Modifiers::SHIFT);
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, "Delete").click();
    h.run_steps(4);
    let left: Vec<u8> = notes(&h, clip).iter().map(|n| n.pitch).collect();
    assert_eq!(left, [64, 67]);
}

/// Clear from a focused note stays inside the open clip: other clips selected in the tracks are not what the user is on.
#[test]
fn clear_from_a_focused_note_leaves_the_other_selected_clips() {
    let (mut h, clip) = harness(&[60, 64]);
    let count = |h: &Harness<'_, SoundApp>| h.state().engine.session().tracks.iter().map(|t| t.clips().len()).sum::<usize>();
    let all: Vec<u64> = h.state().engine.session().tracks.iter().flat_map(|t| t.clips()).map(|c| c.id.0).filter(|id| *id != clip).collect();
    h.state_mut().run("edit.select", json!({"clips": std::iter::once(clip).chain(all).collect::<Vec<_>>()})).unwrap();
    h.run_steps(2);
    let before = count(&h);
    focus_roll(&mut h);
    press_with(&mut h, Key::B, Modifiers::COMMAND);
    assert!(count(&h) + 1 >= before, "{} of {before} clips are left", count(&h));
}

/// A key given to a command runs that command from the roll, too.
#[test]
fn a_key_given_to_a_command_is_not_the_notes() {
    let (mut h, clip) = harness(&[60, 64]);
    h.state_mut().run("ui.shortcut", json!({"command": "window.shortcuts", "shortcut": "Cmd+D"})).unwrap();
    focus_roll(&mut h);
    press_with(&mut h, Key::D, Modifiers::COMMAND);
    assert_eq!(notes(&h, clip).len(), 2);
    assert!(h.state().ui.show_shortcuts, "the command ran");
}

/// Moved shortcuts act on the notes from a focused note as they do with the pointer on the roll, and the keys they had
/// before do nothing.
#[test]
fn moved_edit_keys_act_on_the_notes_from_a_focused_note() {
    let (mut h, clip) = harness(&[60, 64, 67]);
    let all = h.state().engine.session().tracks.iter().map(|t| t.clips().len()).sum::<usize>();
    for (command, keys) in [("edit.duplicate", json!("Cmd+K")), ("edit.cut", json!("Cmd+J")), ("edit.select_all", json!(null))] {
        h.state_mut().run("ui.shortcut", json!({"command": command, "shortcut": keys})).unwrap();
    }
    focus_roll(&mut h);
    for key in [Key::A, Key::D, Key::X] {
        press_with(&mut h, key, Modifiers::COMMAND);
        assert_eq!(notes(&h, clip).len(), 3, "{key:?} is no longer the shortcut");
        assert!(h.state().midi.selected.len() < 2, "{key:?} selected notes");
    }
    press_with(&mut h, Key::K, Modifiers::COMMAND);
    assert_eq!(notes(&h, clip).len(), 4, "Duplicate copies the focused note");
    press_with(&mut h, Key::J, Modifiers::COMMAND);
    assert_eq!(notes(&h, clip).len(), 3, "Cut takes one note");
    assert_eq!(h.state().engine.session().tracks.iter().map(|t| t.clips().len()).sum::<usize>(), all, "no clip was touched");
}

#[test]
fn an_edit_by_key_is_announced() {
    let (mut h, _) = harness(&[60, 64]);
    focus_roll(&mut h);
    let said = |h: &Harness<'_, SoundApp>| -> Vec<String> {
        h.root().children_recursive().filter(|n| n.accesskit_node().live() == Live::Polite).filter_map(|n| n.accesskit_node().label()).collect()
    };
    press(&mut h, Key::ArrowUp);
    let name = focused(&h).unwrap();
    assert!(said(&h).contains(&name), "the moved note was not announced: {:?}", said(&h));
}

/// Space plays and Undo works from a focused note, as from a fret or a step.
#[test]
fn space_and_undo_reach_the_session_from_a_focused_note() {
    let (mut h, clip) = harness(&[60, 64]);
    focus_roll(&mut h);
    let before = notes(&h, clip);
    press(&mut h, Key::ArrowUp);
    assert_ne!(notes(&h, clip), before);
    press_with(&mut h, Key::Z, Modifiers::COMMAND);
    assert_eq!(notes(&h, clip), before, "Undo took the move back");
    assert!(focused(&h).is_some(), "the focus stays in the roll");
    press(&mut h, Key::Space);
    assert!(h.state().is_playing(), "Space plays");
}

/// A note off the rows in view is scrolled to when the focus reaches it.
#[test]
fn a_focused_note_is_scrolled_into_view() {
    let (mut h, _) = harness(&[10, 120]);
    focus_roll(&mut h);
    for key in [Key::End, Key::Home] {
        press(&mut h, key);
        focused_note_is_in_view(&h);
    }
}

fn focused_note_is_in_view(h: &Harness<'_, SoundApp>) {
    let roll = h.query_all_by_role(Role::Canvas).find(|n| n.accesskit_node().label().is_some_and(|l| l.contains("MIDI Editor"))).unwrap().rect();
    let note = h.query_all_by_role(Role::ListBoxOption).find(|n| n.accesskit_node().is_focused()).unwrap().rect();
    assert!(roll.y_range().contains(note.center().y), "the note at {note:?} is outside the roll {roll:?}");
}

/// A long clip publishes a bounded number of notes, and stepping still goes through all of them.
#[test]
fn a_long_clip_publishes_only_the_notes_near_the_current_one() {
    let (mut h, clip) = harness(&[60; 600]);
    let first = published(&h);
    assert!(first.len() < notes(&h, clip).len(), "every note was published");
    focus_roll(&mut h);
    press(&mut h, Key::End);
    assert_ne!(published(&h).last(), first.last(), "the published notes did not follow the focus");
    assert!(published(&h).last().unwrap().1, "the last note is published and selected");
}

/// The editor stays on its clip while an audio clip is selected in the Edit window. With the keyboard in the roll, a
/// chord is not for the audio clip.
#[test]
fn chords_in_the_roll_leave_the_clip_selected_in_the_edit_window_alone() {
    for key in [Key::X, Key::D] {
        let (mut h, _) = harness(&[60, 64]);
        let app = h.state_mut();
        app.run("midi.follow_track", json!({"on": false})).unwrap();
        app.run("track.new", json!({"name": "Take", "format": "mono"})).unwrap();
        let tone = json!({"process": "signal_generator", "tracks": ["Take"], "params": {"freq": 440.0}, "start": 0, "end": 48_000});
        app.run("audiosuite.process", tone).unwrap();
        let takes =
            |h: &Harness<'_, SoundApp>| h.state().engine.session().track_by_name("Take").unwrap().clips().iter().map(|c| c.start).collect::<Vec<_>>();
        let audio = app.engine.session().track_by_name("Take").unwrap().clips()[0].id;
        app.run("edit.select", json!({"clips": [audio]})).unwrap();
        h.run_steps(2);
        focus_roll(&mut h);
        press_with(&mut h, Key::A, Modifiers::COMMAND);
        let before = takes(&h);
        press_with(&mut h, key, Modifiers::COMMAND);
        assert_eq!(takes(&h), before, "{key:?} reached the audio clip");
    }
}

fn said(h: &Harness<'_, SoundApp>) -> Vec<String> {
    h.root().children_recursive().filter(|n| n.accesskit_node().live() == Live::Polite).filter_map(|n| n.accesskit_node().label()).collect()
}

/// A melody can be written without the pointer: each Enter adds a note after the last one, and the arrows place it.
#[test]
fn enter_adds_a_note_after_the_focused_one_and_the_next_keys_edit_it() {
    let (mut h, clip) = harness(&[]);
    // The empty roll is the Tab stop: only its focus makes Enter write.
    for _ in 0..400 {
        press(&mut h, Key::Tab);
        if h.query_all_by_role(Role::Canvas)
            .any(|n| n.accesskit_node().is_focused() && n.accesskit_node().label().is_some_and(|l| l.contains("MIDI Editor")))
        {
            break;
        }
    }
    press(&mut h, Key::Enter);
    assert_eq!(notes(&h, clip).len(), 1, "Enter wrote the first note");
    press(&mut h, Key::Enter);
    press(&mut h, Key::ArrowUp);
    let now = notes(&h, clip);
    assert_eq!(now.len(), 2);
    assert!(now[1].start >= now[0].start + now[0].length, "the second note comes after the first");
    assert_eq!(now[1].pitch, now[0].pitch + 1, "Up moved the added note only");
    assert!(focused(&h).unwrap().starts_with(&soundcraft_midi::note_name(now[1].pitch)));
    press_with(&mut h, Key::Z, Modifiers::COMMAND);
    press_with(&mut h, Key::Z, Modifiers::COMMAND);
    assert_eq!(notes(&h, clip), now[..1], "Undo takes the move back, then the note");
}

/// An added note never lands on another of its pitch, and none is added past the clip's end, where it would be silent.
#[test]
fn an_added_note_goes_to_the_first_gap_and_stays_in_the_clip() {
    let (mut h, clip) = harness(&[60, 60, 64]);
    focus_roll(&mut h);
    let mut count = notes(&h, clip).len();
    loop {
        press(&mut h, Key::Enter);
        let now = notes(&h, clip);
        if now.len() == count {
            break;
        }
        count = now.len();
        assert!(count < 1000, "Enter never stopped at the clip's end");
    }
    let of_pitch: Vec<Note> = notes(&h, clip).into_iter().filter(|n| n.pitch == 60).collect();
    assert!(of_pitch.len() > 2, "Enter added notes");
    assert!(of_pitch.windows(2).all(|w| w[0].start + w[0].length <= w[1].start), "notes of one pitch overlap: {of_pitch:?}");
    let s = h.state().engine.session();
    let c = s.find_clip(soundcraft_model::ClipId(clip)).unwrap().1;
    let len = s.tempo.samples_to_ticks(c.end(), s.sample_rate) - s.tempo.samples_to_ticks(c.start, s.sample_rate);
    assert!(of_pitch.last().unwrap().start < len, "a note was added past the clip's end");
    assert!(said(&h).iter().any(|w| w.contains("No room")), "the full clip said nothing: {:?}", said(&h));
}

#[test]
fn a_held_enter_adds_one_note() {
    let (mut h, clip) = harness(&[60]);
    focus_roll(&mut h);
    for repeat in [false, true, true] {
        h.event(Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat, modifiers: Modifiers::NONE });
        h.step();
    }
    assert_eq!(notes(&h, clip).len(), 2);
}

#[test]
fn page_up_and_page_down_change_the_velocity_of_the_edited_notes() {
    let (mut h, clip) = harness(&[60, 64, 67]);
    let vels = |h: &Harness<'_, SoundApp>| -> Vec<u8> { notes(h, clip).iter().map(|n| n.velocity).collect() };
    focus_roll(&mut h);
    let before = notes(&h, clip);
    press(&mut h, Key::PageUp);
    let now = vels(&h);
    assert!(now[0] > before[0].velocity && now[1..] == [before[1].velocity, before[2].velocity], "only the focused note got louder: {now:?}");
    assert!(notes(&h, clip).iter().zip(&before).all(|(a, b)| (a.pitch, a.start) == (b.pitch, b.start)), "Page Up moved a note");
    let name = focused(&h).unwrap();
    assert!(said(&h).contains(&name), "the new velocity was not announced: {:?}", said(&h));
    press_with(&mut h, Key::A, Modifiers::COMMAND);
    press(&mut h, Key::PageDown);
    assert!(vels(&h).iter().zip(&now).all(|(a, b)| a < b), "all the selected notes got quieter");
}

/// At the top nothing changes, so there is nothing for Undo to take back but the last real change.
#[test]
fn a_velocity_at_its_limit_adds_no_undo_step() {
    let (mut h, clip) = harness(&[60]);
    focus_roll(&mut h);
    let mut last = notes(&h, clip);
    loop {
        press(&mut h, Key::PageUp);
        let now = notes(&h, clip);
        if now == last {
            break;
        }
        last = now;
    }
    press_with(&mut h, Key::Z, Modifiers::COMMAND);
    assert_ne!(notes(&h, clip), last, "Undo took back a press that did nothing");
}

/// Notes stored out of order, as an older session may hold them, are sorted by a change of velocity. The focus goes
/// along with its note, so the next press changes the same one.
#[test]
fn the_focus_keeps_its_note_when_a_velocity_change_sorts_the_notes() {
    let (mut h, clip) = harness(&[60, 64]);
    let id = soundcraft_model::ClipId(clip);
    if let Some(soundcraft_model::ClipContent::Midi { sequence }) = h.state_mut().engine.session_mut().find_clip_mut(id).map(|c| &mut c.content) {
        sequence.notes.reverse();
    }
    h.run_steps(2);
    focus_roll(&mut h);
    press(&mut h, Key::Home);
    // With a selection the focus would follow that.
    h.state_mut().midi.selected.clear();
    let before = notes(&h, clip);
    for _ in 0..2 {
        press(&mut h, Key::PageUp);
    }
    let now = notes(&h, clip);
    let velocity = |all: &[Note], pitch: u8| all.iter().find(|n| n.pitch == pitch).unwrap().velocity;
    assert!(now[0].start < now[1].start, "the notes were sorted");
    assert!(velocity(&now, 64) > velocity(&before, 64) + 5, "both presses went to the focused note");
    assert_eq!(velocity(&now, 60), velocity(&before, 60), "and none to the other");
}

/// Enter and the velocity keys follow the same rule as the edit keys: given to a command, they leave the notes alone.
#[test]
fn note_keys_given_to_a_command_leave_the_notes_alone() {
    for (keys, key) in [("Enter", Key::Enter), ("PageUp", Key::PageUp), ("PageDown", Key::PageDown)] {
        let (mut h, clip) = harness(&[60, 64]);
        h.state_mut().run("ui.shortcut", json!({"command": "window.shortcuts", "shortcut": keys})).unwrap();
        focus_roll(&mut h);
        let before = notes(&h, clip);
        press(&mut h, key);
        assert_eq!(notes(&h, clip), before, "{keys}");
    }
}

/// Keys the person gave to a command change no note, and the roll stays on its note. As with every focused control, a
/// plain key or one that moves the focus doesn't run its command from there.
#[test]
fn keys_given_to_a_command_do_not_move_through_the_notes() {
    let none = Modifiers::NONE;
    for (keys, key, modifiers) in
        [("End", Key::End, none), ("Up", Key::ArrowUp, none), ("Delete", Key::Delete, none), ("Cmd+Right", Key::ArrowRight, Modifiers::COMMAND)]
    {
        let (mut h, clip) = harness(&[60, 64, 67]);
        focus_roll(&mut h);
        let (before, unchanged) = (published(&h), notes(&h, clip));
        h.state_mut().run("ui.shortcut", json!({"command": "window.shortcuts", "shortcut": keys})).unwrap();
        press_with(&mut h, key, modifiers);
        assert_eq!(published(&h), before, "{keys}");
        assert_eq!(notes(&h, clip), unchanged, "{keys} changed the notes");
        assert!(!h.state().ui.show_shortcuts, "{keys} ran its command from a focused note");
    }
}
