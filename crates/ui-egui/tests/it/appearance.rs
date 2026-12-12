use egui::accesskit::Role;
use egui::{Event, Modifiers, PointerButton, Pos2, Vec2, pos2, vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use soundcraft_ui_egui::{Services, SoundApp};

const WINDOW_PX: Vec2 = vec2(1600.0, 1000.0);

fn frame(h: &mut Harness<'_, SoundApp>, px: Pos2, pressed: Option<bool>) {
    let zoom = h.ctx.zoom_factor();
    h.set_size(WINDOW_PX / zoom);
    let pos = (px.to_vec2() / zoom).to_pos2();
    h.input_mut().events.push(Event::PointerMoved(pos));
    if let Some(pressed) = pressed {
        h.input_mut().events.push(Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE });
    }
    h.step();
}

#[test]
fn interface_scale_slider_follows_the_pointer() {
    let mut app = SoundApp::new(soundcraft_engine::demo::demo_engine(), None, Services::default());
    app.extra.show_ui_customization = true;
    let mut h = Harness::builder()
        .with_context_setup(soundcraft_ui_egui::framework::install_headless)
        .with_size(WINDOW_PX)
        .with_pixels_per_point(1.0)
        .build_ui_state(
            |ui, app: &mut SoundApp| {
                let ctx = ui.ctx().clone();
                app.logic(&ctx);
                app.ui(ui);
            },
            app,
        );
    h.run_steps(6);
    let rail = h.get_by_role(Role::Slider).rect();
    let start = pos2(rail.left() + rail.width() / 3.0, rail.center().y);
    let end = pos2(rail.right() + 40.0, rail.center().y);
    frame(&mut h, start, Some(true));
    let mut scales = vec![];
    for i in 1..=20 {
        frame(&mut h, start.lerp(end, i as f32 / 20.0), None);
        scales.push(h.state().extra.ui_scale);
    }
    assert!(scales.windows(2).all(|w| w[0] <= w[1]), "{scales:?}");
    frame(&mut h, end, Some(false));
    frame(&mut h, end, None);
    assert_eq!(h.state().extra.ui_scale, 1.5);
    assert_eq!(h.ctx.zoom_factor(), 1.5);
}

#[test]
fn a_color_typed_in_the_customization_window_changes_the_look() {
    use craft_theme::{ColorToken, Mode};
    let mut app = SoundApp::new(soundcraft_engine::demo::demo_engine(), None, Services::default());
    app.extra.show_ui_customization = true;
    let mut h = Harness::builder()
        .with_context_setup(soundcraft_ui_egui::framework::install_headless)
        .with_size(WINDOW_PX)
        .with_pixels_per_point(1.0)
        .build_ui_state(
            |ui, app: &mut SoundApp| {
                let ctx = ui.ctx().clone();
                app.logic(&ctx);
                app.ui(ui);
            },
            app,
        );
    h.run_steps(4);
    // The sidebar picks the section by keyboard as by pointer.
    h.get_by_label("Edit window").focus();
    h.key_press(egui::Key::Enter);
    h.run_steps(2);
    let field = h.get_by_label("Track lanes, hex color");
    field.focus();
    h.run_steps(1);
    h.key_press_modifiers(Modifiers::COMMAND, egui::Key::A);
    h.get_by_label("Track lanes, hex color").type_text("#203040");
    h.key_press(egui::Key::Enter);
    h.run_steps(3);
    let lanes = h.state().ui.custom_look.color(Mode::Dark, ColorToken::SurfaceLane);
    assert_eq!(lanes, Some(egui::Color32::from_rgb(0x20, 0x30, 0x40)));
    // Custom is said in words, not by color alone.
    h.get_by_label("Custom");
    h.get_by_role_and_label(Role::Button, "Reset section").click();
    h.run_steps(3);
    assert_eq!(h.state().ui.custom_look, Default::default(), "Reset section clears the section's colors");
}
