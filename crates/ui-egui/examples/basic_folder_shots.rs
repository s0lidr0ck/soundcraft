use egui::accesskit::Role;
use egui_kittest::kittest::Queryable;
use serde_json::json;
use soundcraft_ui_egui::{Services, SoundApp, theme::ThemeMode};

fn main() {
    for (name, theme) in [("dark", ThemeMode::Dark), ("light", ThemeMode::Light)] {
        let mut app = SoundApp::new(soundcraft_engine::demo::demo_engine(), None, Services::default());
        app.ui.theme = theme;
        app.dialogs.open_for_command(&app.engine, "track.new");
        let mut h = egui_kittest::Harness::builder()
            .with_context_setup(soundcraft_ui_egui::framework::install_headless)
            .with_size(egui::vec2(1200.0, 720.0))
            .with_pixels_per_point(2.0)
            .wgpu()
            .build_ui_state(
                |ui, app: &mut SoundApp| {
                    app.logic(&ui.ctx().clone());
                    app.ui(ui);
                },
                app,
            );
        h.input_mut().max_texture_side = Some(8192);
        h.run_steps(8);
        h.get_by_value("Audio Track").click();
        h.run_steps(20);
        h.render().unwrap().save(format!("shots/{name}-1-list.png")).unwrap();
        h.get_by_role_and_label(Role::Button, "Basic Folder Track").click();
        h.run_steps(20);
        h.render().unwrap().save(format!("shots/{name}-2-chosen.png")).unwrap();
        h.get_by_role_and_label(Role::Button, "Create").click();
        h.run_steps(20);
        let e = &mut h.state_mut().engine;
        let folder = e.session().edit.selected_tracks[0];
        let members: Vec<u64> = e.session().tracks.iter().filter(|t| t.id != folder && t.folder.is_none()).take(3).map(|t| t.id.0).collect();
        e.execute("track.move_to_folder", &json!({"folder": folder.0, "tracks": members})).unwrap();
        h.run_steps(20);
        h.render().unwrap().save(format!("shots/{name}-3-made.png")).unwrap();
    }
    for (cmd, p) in [
        ("mix.volume", json!({"db": -6})),
        ("mix.pan", json!({"pan": 0.5})),
        ("mix.insert", json!({"slot": 0, "plugin": "plate_reverb"})),
        ("mix.send", json!({"bus": "Reverb", "level_db": -6})),
        ("mix.send_new_track", json!({})),
        ("track.input", json!({"input": "In 1"})),
        ("track.output", json!({"output": "none"})),
        ("track.record", json!({"value": true})),
        ("track.freeze", json!({})),
        ("track.duplicate", json!({})),
        ("track.delete", json!({})),
    ] {
        let mut e = soundcraft_engine::demo::demo_engine();
        let id = e.execute("track.new", &json!({"kind": "basic_folder"})).unwrap()["tracks"][0].clone();
        let mut p = p;
        p["tracks"] = json!([id]);
        p["track"] = id;
        println!("PROBE {cmd}: {:?}", e.execute(cmd, &p).map(|v| v.to_string()).map_err(|e| e.to_string()));
    }
}
