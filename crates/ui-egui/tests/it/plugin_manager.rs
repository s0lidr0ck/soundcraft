//! The Plugin Manager: what it reads, when, and where its results and warnings go.
use egui::vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use serde_json::json;
use soundcraft_ui_egui::{Services, SoundApp, plugin_manager};

fn harness(app: SoundApp) -> Harness<'static, SoundApp> {
    let mut h =
        Harness::builder().with_context_setup(soundcraft_ui_egui::framework::install_headless).with_size(vec2(1600.0, 1000.0)).build_ui_state(
            |ui, app: &mut SoundApp| {
                let ctx = ui.ctx().clone();
                app.logic(&ctx);
                app.ui(ui);
            },
            app,
        );
    h.run_steps(3);
    h
}

fn opened(engine: soundcraft_engine::Engine) -> Harness<'static, SoundApp> {
    let mut h = harness(SoundApp::new(engine, None, Services::default()));
    h.state_mut().run("window.plugins", json!({})).unwrap();
    h.run_steps(4);
    h
}

#[test]
fn it_opens_with_the_search_focused_and_reads_the_list_once() {
    let mut h = opened(soundcraft_engine::Engine::default());
    assert_eq!(h.ctx.memory(|m| m.focused()), Some(plugin_manager::search_id()));
    let before = h.state().plugin_manager.lists_read();
    assert!(before > 0);
    h.run_steps(20);
    assert_eq!(h.state().plugin_manager.lists_read(), before, "an idle window doesn't ask the engine again");
}

#[test]
fn engine_warnings_show_in_the_window_and_the_status_line() {
    let dir = std::env::temp_dir().join(format!("sc-plugin-manager-warn-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("plugins.json"), b"{ not json").unwrap();
    let mut engine = soundcraft_engine::Engine::default();
    engine.set_settings_dir(&dir);
    let h = opened(engine);
    assert!(h.state().ui.status.contains("plugin favorites not read"), "{}", h.state().ui.status);
    assert!(h.state().plugin_manager.note.contains("plugin favorites not read"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hiding_a_plugin_puts_the_result_in_the_status_line_too() {
    let mut h = opened(soundcraft_engine::Engine::default());
    h.state_mut().ui.status = "an older result".into();
    let name = soundcraft_dsp::plugins().iter().find(|p| !p.is_instrument).unwrap().name;
    // The one row the search leaves, so it is drawn.
    h.state_mut().plugin_manager.search = name.to_string();
    h.run_steps(3);
    h.get_by_role_and_label(egui::accesskit::Role::CheckBox, &format!("Hide {name}")).click();
    h.run_steps(4);
    let note = h.state().plugin_manager.note.clone();
    assert!(note.starts_with(&format!("{name} hidden")), "{note}");
    assert_eq!(h.state().ui.status, note, "the status line has the result, not an older one");
}

#[test]
fn reopening_by_docking_reads_the_list_again() {
    let mut h = opened(soundcraft_engine::Engine::default());
    h.state_mut().run("ui.dock", json!({"operation": "close", "panel": "plugins"})).unwrap();
    h.run_steps(3);
    assert!(!h.state().ui.show_plugins);
    let before = h.state().plugin_manager.lists_read();
    h.state_mut().run("ui.dock", json!({"operation": "open", "panel": "plugins"})).unwrap();
    h.run_steps(4);
    assert!(h.state().plugin_manager.lists_read() > before, "marks changed while it was closed are read");
}

#[test]
fn a_search_announces_how_many_match() {
    let mut h = opened(soundcraft_engine::Engine::default());
    h.event(egui::Event::Text("zzzzqq".into()));
    h.run_steps(3);
    assert!(h.state().plugin_manager.note.contains("No plugins match"), "{}", h.state().plugin_manager.note);
    let name = soundcraft_dsp::plugins().iter().find(|p| !p.is_instrument).unwrap().name;
    for _ in 0..6 {
        h.key_press(egui::Key::Backspace);
    }
    h.event(egui::Event::Text(name.into()));
    h.run_steps(3);
    assert!(
        h.state().plugin_manager.note.contains("match") && !h.state().plugin_manager.note.contains("No plugins"),
        "{}",
        h.state().plugin_manager.note
    );
}
