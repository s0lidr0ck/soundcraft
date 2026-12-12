//! The slot panel an empty insert slot opens: the grouping and view it keeps, the slots it refuses, and the hand-off
//! to the full browser.
use crate::plugin_browser::{app, harness, unique_effect};
use egui::Event;
use egui::accesskit::Role;
use egui_kittest::kittest::Queryable;
use serde_json::json;
use soundcraft_ui_egui::plugin_browser::Target;
use soundcraft_ui_egui::plugin_slot::{Group, View};

fn voice(h: &egui_kittest::Harness<'_, soundcraft_ui_egui::SoundApp>) -> soundcraft_model::TrackId {
    h.state().engine.session().tracks.iter().find(|t| t.name == "Voice").unwrap().id
}

#[test]
fn a_filled_slot_is_refused_and_the_panel_stays_closed() {
    let mut h = harness(app(true));
    h.state_mut().run("mix.insert", json!({"plugin": unique_effect().0, "slot": 1})).unwrap();
    let err = h.state_mut().run("ui.plugin_slot", json!({"slot": 1})).unwrap_err();
    assert!(err.contains("not empty"), "{err}");
    assert!(!h.state().ui.show_plugin_slot);
    h.state_mut().run("ui.plugin_slot", json!({"slot": 2})).unwrap();
    h.run_steps(3);
    assert!(h.state().ui.show_plugin_slot, "an empty slot opens it");
    assert_eq!(h.state().plugin_slot.slot, Some((voice(&h), 2)));
}

#[test]
fn group_by_and_the_view_are_kept_through_the_engine() {
    let dir = std::env::temp_dir().join(format!("sc-plugin-slot-view-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut a = app(true);
    a.engine.set_settings_dir(&dir);
    let mut h = harness(a);
    h.state_mut().run("ui.plugin_slot", json!({"slot": 0})).unwrap();
    h.run_steps(4);
    h.get_by_role_and_label(Role::RadioButton, "Maker").click();
    h.run_steps(3);
    h.get_by_role_and_label(Role::RadioButton, "Grid view").click();
    h.run_steps(3);
    assert_eq!((h.state().plugin_slot.group, h.state().plugin_slot.view), (Group::Maker, View::Grid));
    let views = h.state_mut().engine.execute("plugins.settings", &json!({})).unwrap()["views"].clone();
    assert_eq!((views["slot_group"].as_str(), views["slot_view"].as_str()), (Some("maker"), Some("grid")), "the engine keeps them: {views}");
    // Another run of the app opens the panel the same way.
    let mut b = app(true);
    b.engine.set_settings_dir(&dir);
    let mut h = harness(b);
    h.state_mut().run("ui.plugin_slot", json!({"slot": 0})).unwrap();
    h.run_steps(3);
    assert_eq!((h.state().plugin_slot.group, h.state().plugin_slot.view), (Group::Maker, View::Grid));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn full_browser_carries_the_slot_and_the_search() {
    let mut h = harness(app(true));
    h.state_mut().run("ui.plugin_slot", json!({"slot": 3})).unwrap();
    h.run_steps(4);
    h.event(Event::Text("comp".into()));
    h.run_steps(3);
    h.get_by_role_and_label(Role::Button, "Full browser").click();
    h.run_steps(4);
    let s = h.state();
    assert!(s.ui.show_plugin_browser && !s.ui.show_plugin_slot, "the browser takes over from the panel");
    assert_eq!(s.plugin_browser.search, "comp");
    assert_eq!(s.plugin_browser.target, Some(Target::Insert(voice(&h), 3)), "what is picked there still goes in slot D");
}
