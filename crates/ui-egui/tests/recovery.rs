//! Unsaved work outlives a crash or an exit without Quit and is offered at the next launch.
use egui::vec2;
use egui_kittest::{Harness, kittest::Queryable};
use serde_json::json;
use soundcraft_engine::autosave::leftovers;
use soundcraft_ui_egui::{ControlRequest, GraphicsRestartSave, Services, SessionHandover, SoundApp};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

#[path = "../../clap-host/tests/common/mod.rs"]
mod clap_fixture;

/// One test at a time: a child process another test starts (fontconfig's `fc-match`) holds copies
/// of this process's open files until it execs, so a released autosave lock can still look taken.
fn one_at_a_time() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("soundcraft-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Autosaves are written in the background.
fn eventually(done: impl Fn() -> bool) -> bool {
    for _ in 0..300 {
        if done() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    done()
}

fn autosaved(root: &Path) -> String {
    let folders = std::fs::read_dir(root).into_iter().flatten().flatten();
    folders.map(|d| std::fs::read_to_string(d.path().join("session.scraft")).unwrap_or_default()).collect()
}

fn launch(root: &Path) -> SoundApp {
    let mut app = SoundApp::new(soundcraft_engine::Engine::default(), None, Services::default());
    app.autosave_dir = Some(root.to_path_buf());
    app.leftovers = leftovers(root);
    app
}

fn window(root: &Path) -> Harness<'static, SoundApp> {
    Harness::builder().with_context_setup(soundcraft_ui_egui::framework::install_headless).with_size(vec2(1600.0, 1000.0)).build_ui_state(
        |ui, app: &mut SoundApp| {
            app.logic(&ui.ctx().clone());
            app.ui(ui);
        },
        launch(root),
    )
}

#[test]
fn an_exit_without_quit_offers_unsaved_changes_at_the_next_launch() {
    let _one = one_at_a_time();
    let dir = folder("recovery-quit");
    let root = dir.join("Autosave");
    let path = dir.join("Song.scraft");
    let mut first = launch(&root);
    first.run("session.save_as", json!({"path": path})).unwrap();
    // Leftovers are offered only when newer than their session file; on filesystems with coarse
    // timestamps (tmpfs) the save and the autosave right after it can share one mtime (#579).
    let then = std::time::SystemTime::now() - std::time::Duration::from_secs(1);
    std::fs::File::options().write(true).open(&path).unwrap().set_modified(then).unwrap();
    first.run("track.new", json!({"name": "Vocal"})).unwrap();
    first.close_autosave();
    drop(first);

    let mut h =
        Harness::builder().with_context_setup(soundcraft_ui_egui::framework::install_headless).with_size(vec2(1600.0, 1000.0)).build_ui_state(
            |ui, app: &mut SoundApp| {
                app.logic(&ui.ctx().clone());
                app.ui(ui);
            },
            launch(&root),
        );
    h.run_steps(3);
    h.get_by_label("Recover").click();
    h.run_steps(3);
    let e = &h.state().engine;
    assert!(e.session().track_by_name("Vocal").is_some() && e.is_dirty());
    assert_eq!(e.path, Some(path.to_string_lossy().into_owned()));
    assert!(leftovers(&root).is_empty());
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    h.state_mut().run("session.save", json!({})).unwrap();
    assert!(eventually(|| std::fs::read_dir(&root).unwrap().count() == 0));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_change_is_autosaved_within_a_second() {
    let _one = one_at_a_time();
    let dir = folder("recovery-changes");
    let root = dir.join("Autosave");
    let mut h =
        Harness::builder().with_context_setup(soundcraft_ui_egui::framework::install_headless).with_size(vec2(1600.0, 1000.0)).build_ui_state(
            |ui, app: &mut SoundApp| {
                app.logic(&ui.ctx().clone());
                app.ui(ui);
            },
            launch(&root),
        );
    for name in ["Vocal", "Bass"] {
        h.state_mut().run("track.new", json!({"name": name})).unwrap();
        h.run_steps(1);
        assert!(eventually(|| autosaved(&root).contains(name)), "{name}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn recovering_keeps_the_unsaved_work_it_replaces() {
    let _one = one_at_a_time();
    let dir = folder("recovery-replace");
    let root = dir.join("Autosave");
    let mut first = launch(&root);
    first.run("track.new", json!({"name": "Vocal"})).unwrap();
    first.close_autosave();
    let left = leftovers(&root);
    assert_eq!((left.len(), left[0].name.as_str(), left[0].origin.as_deref()), (1, "Untitled", None));
    let mut next = launch(&root);
    next.run("track.new", json!({"name": "Drums"})).unwrap();
    next.recover(&left[0]);
    assert!(next.engine.session().track_by_name("Vocal").is_some() && next.engine.path.is_none());
    let kept = leftovers(&root);
    assert_eq!(kept.len(), 1);
    let mut third = launch(&root);
    third.recover(&kept[0]);
    assert!(third.engine.session().track_by_name("Drums").is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

/// An agent recovers and discards in the window what the question at launch offers.
#[test]
fn the_recovery_commands_do_what_the_question_does() {
    let _one = one_at_a_time();
    let dir = folder("recovery-commands");
    let root = dir.join("Autosave");
    for name in ["Vocal", "Bass"] {
        let mut app = launch(&root);
        app.run("track.new", json!({"name": name})).unwrap();
        app.close_autosave();
    }
    let mut app = launch(&root);
    app.engine.recovery.folder = Some(root.clone());
    let found = app.run("session.recovery.list", json!({})).unwrap()["found"].clone();
    assert_eq!((found.as_array().unwrap().len(), app.leftovers.len()), (2, 2));
    let opened = app.run("session.recovery.open", json!({"dir": found[0]["dir"]})).unwrap();
    assert!(opened["removed"] == true && app.engine.is_dirty() && app.engine.session().tracks.len() == 1, "{opened}");
    assert_eq!(app.leftovers.len(), 1);
    app.run("session.recovery.discard", json!({"dir": found[1]["dir"]})).unwrap();
    assert!(app.leftovers.is_empty() && leftovers(&root).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn recovered_work_that_could_not_be_autosaved_says_so_and_stays() {
    let _one = one_at_a_time();
    let dir = folder("recovery-unwritten");
    let root = dir.join("Autosave");
    let mut first = launch(&root);
    first.run("track.new", json!({"name": "Vocal"})).unwrap();
    first.close_autosave();
    let blocked = dir.join("blocked");
    std::fs::write(&blocked, "").unwrap();
    let mut app = launch(&blocked);
    app.engine.recovery.folder = Some(root.clone());
    let left = leftovers(&root);
    let opened = app.run("session.recovery.open", json!({"dir": left[0].dir})).unwrap();
    assert!(app.engine.session().track_by_name("Vocal").is_some());
    let why = opened["autosave_error"].as_str().unwrap();
    assert!(opened["removed"] == false && app.ui.status.contains(why), "{opened} {}", app.ui.status);
    assert_eq!(leftovers(&root).len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn discarding_work_another_soundcraft_is_recovering_says_that() {
    let _one = one_at_a_time();
    let dir = folder("recovery-held");
    let root = dir.join("Autosave");
    let mut first = launch(&root);
    first.run("track.new", json!({"name": "Vocal"})).unwrap();
    first.close_autosave();
    let app = launch(&root);
    let left = app.leftovers[0].clone();
    let held = soundcraft_engine::autosave::claim(&left).unwrap();
    let mut h =
        Harness::builder().with_context_setup(soundcraft_ui_egui::framework::install_headless).with_size(vec2(1600.0, 1000.0)).build_ui_state(
            |ui, app: &mut SoundApp| {
                app.logic(&ui.ctx().clone());
                app.ui(ui);
            },
            app,
        );
    h.run_steps(3);
    h.get_by_label("Discard").click();
    h.run_steps(3);
    assert!(h.state().ui.status.contains("Another SoundCraft is using"), "{}", h.state().ui.status);
    drop(held);
    assert_eq!(leftovers(&root).len(), 1, "nothing was deleted");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn closing_the_session_or_quitting_drops_its_autosave() {
    let _one = one_at_a_time();
    let dir = folder("recovery-close");
    let root = dir.join("Autosave");
    for end in ["session.close", "app.quit"] {
        let mut first = launch(&root);
        first.run("track.new", json!({"name": "Vocal"})).unwrap();
        first.close_autosave();
        let mut next = launch(&root);
        let left = next.leftovers[0].clone();
        next.recover(&left);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1, "{end}");
        if end == "session.close" {
            // A script or agent that closes without `replace` keeps the session and its autosave (#3446).
            next.run(end, json!({})).unwrap_err();
            assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1, "{end} was refused");
        }
        next.run(end, json!({"replace": true})).unwrap();
        next.close_autosave();
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0, "{end}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A script isn't asked to save, so its quit leaves unsaved work for the next launch, however it is
/// sent, unless it says to discard it. With nothing unsaved nothing is left behind.
#[test]
fn a_quit_sent_by_a_script_keeps_unsaved_work() {
    let _one = one_at_a_time();
    let dir = folder("recovery-script-quit");
    let root = dir.join("Autosave");
    let command = |params| ("engine.execute", json!({"command": "app.quit", "params": params}));
    for ((method, params), edited, kept) in [
        (("app.quit", json!({})), true, true),
        (("app.quit", json!({"discard": true})), true, false),
        (("app.quit", json!({})), false, false),
        (command(json!({})), true, true),
        (command(json!({"discard": true})), true, false),
        (command(json!({})), false, false),
    ] {
        let mut app = launch(&root);
        if edited {
            app.run("track.new", json!({"name": "Vocal"})).unwrap();
        }
        let (tx, rx) = std::sync::mpsc::channel();
        app = app.with_control(rx);
        let (request, reply) = ControlRequest::new(method, params.clone());
        tx.send(request).unwrap();
        soundcraft_ui_egui::control::drain(&mut app, &egui::Context::default());
        let reply = reply.recv().unwrap();
        assert!(app.quit_requested, "{method} {params}");
        app.close_autosave();
        drop(app);
        let left = leftovers(&root);
        assert_eq!((left.len(), &reply["result"]["unsaved_work_kept"]), (usize::from(kept), &json!(kept)), "{method} {params}, edited: {edited}");
        if let Some(left) = left.first() {
            let mut next = launch(&root);
            next.recover(left);
            assert!(next.engine.session().track_by_name("Vocal").is_some());
            next.run("app.quit", json!({})).unwrap();
            next.close_autosave();
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A take still recording is kept whatever the request says, and the reply says so.
#[test]
fn the_reply_to_a_quit_counts_a_take_still_recording() {
    let _one = one_at_a_time();
    let dir = folder("recovery-script-quit-recording");
    let root = dir.join("Autosave");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = launch(&root).with_control(rx);
    app.run("track.new", json!({"name": "Vocal"})).unwrap();
    app.engine.transport.recording = true;
    let (request, reply) = ControlRequest::new("app.quit", json!({"discard": true}));
    tx.send(request).unwrap();
    soundcraft_ui_egui::control::drain(&mut app, &egui::Context::default());
    app.close_autosave();
    drop(app);
    assert_eq!(leftovers(&root).len(), 1, "the next launch offers it");
    assert_eq!(reply.recv().unwrap()["result"]["unsaved_work_kept"], true);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An autosave that can't be written keeps nothing, and the reply to a script's quit says so.
#[test]
fn the_reply_to_a_quit_says_when_the_work_couldnt_be_kept() {
    let _one = one_at_a_time();
    let dir = folder("recovery-script-quit-unwritable");
    let root = dir.join("Autosave");
    std::fs::write(&root, b"in the way").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = launch(&root).with_control(rx);
    app.run("track.new", json!({"name": "Vocal"})).unwrap();
    let (request, reply) = ControlRequest::new("app.quit", json!({}));
    tx.send(request).unwrap();
    soundcraft_ui_egui::control::drain(&mut app, &egui::Context::default());
    app.close_autosave();
    drop(app);
    assert!(leftovers(&root).is_empty());
    assert_eq!(reply.recv().unwrap()["result"]["unsaved_work_kept"], false);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn quitting_while_recording_keeps_the_take_for_the_next_launch() {
    let _one = one_at_a_time();
    let dir = folder("recovery-recording");
    let root = dir.join("Autosave");
    let mut app = launch(&root);
    app.run("track.new", json!({"name": "Vocal"})).unwrap();
    app.engine.transport.recording = true;
    assert!(app.run("app.quit", json!({})).is_err(), "Quit waits for the take");
    app.quit_requested = true;
    app.close_autosave();
    assert!(!app.engine.transport.recording);
    assert_eq!(leftovers(&root).len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_graphics_restart_autosaves_unsaved_changes_without_closing_the_session() {
    let _one = one_at_a_time();
    let dir = folder("recovery-graphics");
    let root = dir.join("Autosave");
    let mut app = launch(&root);
    assert_eq!(app.prepare_graphics_restart(), GraphicsRestartSave::NoChanges);
    app.run("track.new", json!({"name": "Vocal"})).unwrap();
    assert_eq!(app.prepare_graphics_restart(), GraphicsRestartSave::Written);
    assert!(autosaved(&root).contains("Vocal"));
    assert!(app.engine.session().track_by_name("Vocal").is_some() && app.engine.is_dirty());
    app.close_autosave();
    assert_eq!(leftovers(&root).len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// What a replacement process opens is asked of the session, not of the window that was lost, so
/// failed attempts to reopen the window in between don't lose it.
#[test]
fn a_replacement_process_gets_the_unsaved_work_or_the_saved_session() {
    let _one = one_at_a_time();
    let dir = folder("recovery-handover");
    let root = dir.join("Autosave");
    let file = dir.join("Song.scraft");
    let mut app = launch(&root);
    app.run("track.new", json!({"name": "Vocal"})).unwrap();
    app.run("session.save_as", json!({"path": file})).unwrap();
    assert_eq!(app.prepare_graphics_restart(), GraphicsRestartSave::NoChanges);
    assert_eq!(app.hand_over_session(), Some(SessionHandover::Open(app.engine.path.clone().unwrap().into())));

    // Only an autosave newer than the session file is offered, and here both land on one tick of the clock.
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(10))
        .unwrap();
    app.run("track.new", json!({"name": "Bass"})).unwrap();
    app.prepare_graphics_restart();
    let Some(SessionHandover::Recover(kept)) = app.hand_over_session() else { panic!("unsaved work is recovered") };
    let left = leftovers(&root);
    assert!(left.iter().any(|l| l.dir == kept), "the replacement process can recover it: {left:?}");
    drop(app);
    let mut next = launch(&root);
    assert!(next.recover(&left[0]));
    assert!(next.engine.session().track_by_name("Bass").is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Without an autosave of the newest changes a replacement process would open older work.
#[test]
fn unsaved_work_that_cannot_be_autosaved_is_not_handed_over() {
    let _one = one_at_a_time();
    let dir = folder("recovery-unkept");
    let root = dir.join("Autosave");
    let mut app = launch(&root);
    app.run("track.new", json!({"name": "Vocal"})).unwrap();
    app.run("session.save_as", json!({"path": dir.join("Song.scraft")})).unwrap();
    app.run("track.new", json!({"name": "Bass"})).unwrap();
    std::fs::write(&root, "a file where the folder goes").unwrap();
    assert_eq!(app.prepare_graphics_restart(), GraphicsRestartSave::Failed);
    assert_eq!(app.hand_over_session(), None);
    assert!(app.engine.is_dirty() && app.engine.session().track_by_name("Bass").is_some(), "the session stays open");

    let copy = app.save_unkept_session(&dir).expect("a copy elsewhere");
    let mut next = launch(&dir.join("Other"));
    next.run("session.open", json!({"path": copy})).unwrap();
    assert!(next.engine.session().track_by_name("Bass").is_some());

    // An older autosave doesn't stand in for the newest changes.
    std::fs::remove_file(&root).unwrap();
    assert_eq!(app.prepare_graphics_restart(), GraphicsRestartSave::Written);
    let kept = std::fs::read_dir(&root).unwrap().flatten().next().unwrap().path().join("session.scraft");
    std::fs::remove_file(&kept).unwrap();
    std::fs::create_dir(&kept).unwrap();
    app.run("track.new", json!({"name": "Keys"})).unwrap();
    assert_eq!(app.hand_over_session(), None);
    std::fs::remove_dir(&kept).unwrap();
    assert!(matches!(app.hand_over_session(), Some(SessionHandover::Recover(_))), "it is once the autosave works again");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_panic_in_a_frame_autosaves_and_the_app_carries_on() {
    let _one = one_at_a_time();
    let dir = folder("recovery-panic");
    let root = dir.join("Autosave");
    let mut app = launch(&root);
    app.run("track.new", json!({"name": "Vocal"})).unwrap();
    app.guarded(|_| std::panic::panic_any("a bug in a frame"));
    assert!(app.ui.status.contains("autosaved"), "{}", app.ui.status);
    app.guarded(|app| {
        app.run("track.new", json!({"name": "Bass"})).unwrap();
    });
    assert!(app.engine.session().track_by_name("Bass").is_some());
    drop(app);
    let left = leftovers(&root);
    let mut next = launch(&root);
    next.recover(&left[0]);
    assert!(next.engine.session().track_by_name("Vocal").is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Recovering a session loads its plugins again, so the one that was running at the crash is named first.
#[test]
fn the_plugin_that_was_running_at_a_crash_is_named_before_recovery_is_offered() {
    use soundcraft_dsp::plugin_activity::{Action, Note};
    let _one = one_at_a_time();
    let dir = folder("recovery-plugin");
    let root = dir.join("Autosave");
    let mut first = launch(&root);
    first.run("track.new", json!({"name": "Vocal"})).unwrap();
    first.close_autosave();
    drop(first);

    let mut app = launch(&root);
    assert!(!app.leftovers.is_empty());
    let note = Note { plugin: "Bad Reverb".into(), format: "VST3".into(), action: Action::OpenWindow };
    app.engine.plugin_crashes = vec![note.clone()];
    let second = Note { plugin: "Bad Delay".into(), format: "CLAP".into(), action: Action::SetUp };
    app.plugin_crash_notices = vec![note, second];
    // A session given at launch or dropped on the window may hold the same plugin.
    let song = dir.join("Song.scraft");
    let mut other = SoundApp::new(soundcraft_engine::Engine::default(), None, Services::default());
    other.run("session.save_as", json!({"path": song})).unwrap();
    soundcraft_ui_egui::dialogs::open_path(&mut app, &song);
    let mut h =
        Harness::builder().with_context_setup(soundcraft_ui_egui::framework::install_headless).with_size(vec2(1600.0, 1000.0)).build_ui_state(
            |ui, app: &mut SoundApp| {
                app.logic(&ui.ctx().clone());
                app.ui(ui);
            },
            app,
        );
    h.run_steps(3);
    assert!(h.query_by_label_contains("Bad Reverb").is_some() && h.query_by_label("Recover").is_none());
    h.key_press(egui::Key::Escape);
    h.run_steps(3);
    assert!(h.query_by_label_contains("Bad Reverb").is_none(), "Escape closes a notice");
    assert!(h.query_by_label_contains("Bad Delay").is_some() && h.query_by_label("Recover").is_none(), "and only that one");
    assert_eq!(h.state().engine.path, None, "nothing is opened before every notice was seen");
    // An agent's click, whose folders don't hold the session: the person gave it at launch.
    let elsewhere = folder("recovery-plugin-agent");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let roots = soundcraft_engine::file_access::AutomationRoots::new(&[elsewhere.as_path()], &[]).unwrap();
    soundcraft_engine::file_access::confine(roots.as_ref(), || {
        h.get_by_label("OK").click();
        h.run_steps(3);
    });
    let _ = std::fs::remove_dir_all(&elsewhere);
    assert!(h.query_by_label_contains("Bad Delay").is_none() && h.query_by_label("Recover").is_some());
    assert_eq!(h.state().engine.path, Some(song.to_string_lossy().into_owned()));
    let told = h.state_mut().run("plugins.last_crash", json!({})).unwrap();
    assert_eq!(
        told["plugins"],
        json!([{"plugin": "Bad Reverb", "format": "VST3", "action": "open_window", "switched_off": false}]),
        "still told to automation"
    );
    drop(h);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The session that held the crashed plugin opens again with that plugin switched off, by name, and keeps its settings.
#[test]
fn a_session_opens_with_the_crashed_plugin_switched_off_and_its_settings_kept() {
    use soundcraft_dsp::plugin_activity::{Action, Note, hold, is_held};
    const GAIN: &str = "clap:org.soundcraft.test.gain";
    let _one = one_at_a_time();
    clap_fixture::fixture_dir();
    let dir = folder("recovery-held");
    let song = dir.join("Song.scraft");
    let state: Vec<u8> = [0.25_f64, 0.0].into_iter().flat_map(f64::to_le_bytes).collect();
    let kept = |app: &SoundApp| app.engine.session().tracks[0].mixer.inserts[0].as_ref().and_then(soundcraft_model::Insert::state_bytes);
    let mut first = launch(&dir.join("Autosave"));
    first.run("track.new", json!({"name": "Vocal"})).unwrap();
    let mut insert = soundcraft_model::Insert::new(GAIN);
    insert.set_state_bytes(&state);
    first.engine.session_mut().tracks[0].mixer.inserts[0] = Some(insert);
    first.run("session.save_as", json!({"path": song})).unwrap();
    drop(first);

    let note = Note { plugin: "Fixture Gain".into(), format: "CLAP".into(), action: Action::RestoreState };
    hold(std::slice::from_ref(&note));
    let player = soundcraft_playback::Player::new(soundcraft_engine::Engine::default().session_arc());
    let mut app = SoundApp::new(soundcraft_engine::Engine::default(), Some(player), Services::default());
    app.engine.plugin_crashes = vec![note.clone()];
    app.plugin_crash_notices = vec![note];
    app.run("session.open", json!({"path": song})).unwrap();
    app.run("window.mix", json!({})).unwrap();
    let mut h =
        Harness::builder().with_context_setup(soundcraft_ui_egui::framework::install_headless).with_size(vec2(1600.0, 1000.0)).build_ui_state(
            |ui, app: &mut SoundApp| {
                app.logic(&ui.ctx().clone());
                app.ui(ui);
            },
            app,
        );
    h.run_steps(3);
    assert!(h.state().player().unwrap().capture_states().is_empty(), "not loaded");
    let slot = |h: &Harness<'_, SoundApp>| h.get_by_label("Insert A for Vocal").value().unwrap_or_default();
    assert!(slot(&h).contains("Fixture Gain") && slot(&h).contains("switched off"), "{}", slot(&h));
    let id = h.state().engine.session().tracks[0].id.0;
    let refused = h.state_mut().run("window.plugin", json!({"track": id, "slot": 0})).unwrap_err();
    assert!(refused.contains("Fixture Gain") && refused.contains("switched off"), "{refused}");
    for (command, at) in [("automation.set_point", json!({"at": 0})), ("automation.write_range", json!({"start": 0, "end": 100}))] {
        let mut point = json!({"track": id, "param": "plugin:a:Gain", "value": 1.0});
        point.as_object_mut().unwrap().extend(at.as_object().unwrap().clone());
        let refused = h.state_mut().run(command, point).unwrap_err();
        assert!(refused.contains("plugins.load_again"), "a value its range isn't known for: {refused}");
    }
    let bounce = json!({"path": dir.join("Mix.wav"), "end": 4800, "replace": true});
    assert_eq!(h.state_mut().run("file.bounce_mix", bounce.clone()).unwrap()["left_out"], json!(["Fixture Gain"]));
    h.state_mut().run("session.save", json!({})).unwrap();
    let mut again = launch(&dir.join("Autosave"));
    again.run("session.open", json!({"path": song})).unwrap();
    assert_eq!(kept(&again), Some(state.clone()), "saved without the plugin, with its settings");

    h.get_by_label("Load It Anyway").click();
    h.run_steps(3);
    assert!(!is_held("CLAP", "Fixture Gain") && h.state().plugin_crash_notices.is_empty());
    assert_eq!(h.state().player().unwrap().capture_states().first().map(|(_, _, s)| s.clone()), Some(state));
    assert!(!slot(&h).contains("switched off"));
    assert!(h.state_mut().run("file.bounce_mix", bounce).unwrap().get("left_out").is_none());
    assert!(h.state_mut().run("plugins.load_again", json!({"plugin": "Fixture Gain", "format": "CLAP"})).is_err());
    drop(h);
    let _ = std::fs::remove_dir_all(&dir);
}

/// After a crash during playback nothing is known about which plugin it was: the session waits for the answer, opens with
/// all of them off and their settings kept, and they come back alone or together.
#[test]
fn after_a_crash_during_playback_the_session_can_open_with_every_installed_plugin_off() {
    use soundcraft_dsp::plugin_activity::{all_held, finish, hold_all, start, take_previous};
    const GAIN: &str = "clap:org.soundcraft.test.gain";
    const SYNTH: &str = "clap:org.soundcraft.test.synth";
    let _one = one_at_a_time();
    clap_fixture::fixture_dir();
    let dir = folder("recovery-playing");
    let song = dir.join("Night Drive.scraft");
    let notes = dir.join("notes");
    let state: Vec<u8> = [0.25_f64, 0.0].into_iter().flat_map(f64::to_le_bytes).collect();
    let mut first = launch(&dir.join("Autosave"));
    first.run("track.new", json!({"name": "Vocal"})).unwrap();
    first.run("track.new", json!({"kind": "instrument", "name": "Keys"})).unwrap();
    let mut insert = soundcraft_model::Insert::new(GAIN);
    insert.set_state_bytes(&state);
    first.engine.session_mut().tracks[0].mixer.inserts[0] = Some(insert);
    first.engine.session_mut().tracks[1].instrument = Some(soundcraft_model::Insert::new(SYNTH));
    first.run("session.save_as", json!({"path": song})).unwrap();
    drop(first);
    let window = |app: SoundApp| {
        Harness::builder().with_context_setup(soundcraft_ui_egui::framework::install_headless).with_size(vec2(1600.0, 1000.0)).build_ui_state(
            |ui, app: &mut SoundApp| {
                app.logic(&ui.ctx().clone());
                app.ui(ui);
            },
            app,
        )
    };
    let crashed = || {
        hold_all();
        let player = soundcraft_playback::Player::new(soundcraft_engine::Engine::default().session_arc());
        let mut app = SoundApp::new(soundcraft_engine::Engine::default(), Some(player), Services::default());
        app.playback_crash = Some("Night Drive".to_owned());
        soundcraft_ui_egui::dialogs::open_path(&mut app, &song);
        app.run("window.mix", json!({})).unwrap();
        let mut h = window(app);
        h.run_steps(3);
        h
    };
    let loaded = |h: &Harness<'_, SoundApp>| h.state().player().unwrap().capture_states().len();
    let slot = |h: &Harness<'_, SoundApp>| h.get_by_label("Insert A for Vocal").value().unwrap_or_default();
    let synth_off = |h: &Harness<'_, SoundApp>| h.state().engine.switched_off_plugins().contains(&"Fixture Synth".to_owned());

    let mut h = crashed();
    assert!(h.query_by_label_contains("while “Night Drive” was playing").is_some());
    assert_eq!(h.state().engine.path, None, "the session waits for the answer");
    assert!(h.query_by_label("Turn Plugins On").is_none(), "not next to the question");
    h.key_press(egui::Key::Escape);
    h.run_steps(4);
    assert!(h.state().engine.path.is_some() && h.state().playback_crash.is_none());
    assert!(loaded(&h) == 0 && synth_off(&h));
    assert!(slot(&h).contains("Fixture Gain") && slot(&h).contains("switched off"), "{}", slot(&h));

    // Only what runs through an installed plugin is put on record.
    start(&notes).unwrap();
    h.state_mut().run("transport.play", json!({})).unwrap();
    h.run_steps(2);
    let on_record = || std::fs::read_dir(&notes).unwrap().flatten().map(|f| f.metadata().unwrap().len()).sum::<u64>();
    assert!(h.state().is_playing());
    assert_eq!(on_record(), 0, "SoundCraft's own plugins can't be the cause");
    h.state_mut().run("transport.stop", json!({})).unwrap();
    h.run_steps(2);

    h.state_mut().run("session.save", json!({})).unwrap();
    let mut again = launch(&dir.join("Autosave"));
    again.run("session.open", json!({"path": song})).unwrap();
    let kept = again.engine.session().tracks[0].mixer.inserts[0].as_ref().and_then(soundcraft_model::Insert::state_bytes);
    assert_eq!(kept, Some(state.clone()), "saved while they are off, with their settings");

    h.get_by_label("Insert A for Vocal").click_secondary();
    h.run_steps(3);
    h.get_by_label("Turn On This Plugin").click();
    h.run_steps(4);
    let back = h.state().player().unwrap().capture_states();
    assert_eq!(back.iter().map(|(_, _, s)| s.clone()).collect::<Vec<_>>(), [state], "that one, with its settings");
    assert!(all_held() && synth_off(&h) && h.query_by_label("Turn Plugins On").is_some());

    h.state_mut().run("transport.play", json!({})).unwrap();
    h.run_steps(2);
    assert!(h.state().is_playing() && on_record() > 0, "now one of them could be");
    h.state_mut().run("transport.stop", json!({})).unwrap();
    h.run_steps(3);
    assert_eq!(on_record(), 0);
    finish();
    assert_eq!(take_previous(&notes), soundcraft_dsp::plugin_activity::Previous::default());

    h.get_by_label("Turn Plugins On").click();
    h.run_steps(4);
    assert!(loaded(&h) == 1 && !synth_off(&h));
    assert!(!all_held() && h.query_by_label("Turn Plugins On").is_none());
    drop(h);

    // One at a time: the last one of the session ends it, also when it is bypassed.
    let mut h = crashed();
    h.key_press(egui::Key::Escape);
    h.run_steps(4);
    h.state_mut().engine.session_mut().tracks[0].mixer.inserts[0].as_mut().unwrap().bypass = true;
    let one = h.state_mut().run("plugins.load_again", json!({"plugin": "Fixture Synth", "format": "CLAP"})).unwrap();
    h.run_steps(3);
    assert!(one.get("all").is_none() && all_held() && h.query_by_label("Turn Plugins On").is_some(), "{one}");
    h.get_by_label("Insert A for Vocal").click_secondary();
    h.run_steps(3);
    h.get_by_label("Turn On This Plugin").click();
    h.run_steps(4);
    assert!(!all_held() && h.query_by_label("Turn Plugins On").is_none(), "nothing is off anymore");
    drop(h);

    let mut h = crashed();
    h.get_by_label("Open as Usual").click();
    h.run_steps(4);
    assert!(h.state().engine.path.is_some() && !all_held());
    assert!(loaded(&h) == 1 && !synth_off(&h));
    drop(h);
    let _ = std::fs::remove_dir_all(&dir);
}

/// With an instrument switched off after a crash, Commit asks first, since the new track is silent, and Write to
/// All Enabled leaves the instrument's automation alone: the value it stands at isn't known.
#[test]
fn a_switched_off_instrument_is_not_committed_unasked_nor_written_over() {
    use soundcraft_dsp::plugin_activity::{Action, Note, hold, release};
    const SYNTH: &str = "clap:org.soundcraft.test.synth";
    let _one = one_at_a_time();
    clap_fixture::fixture_dir();
    let dir = folder("recovery-commit");
    std::fs::create_dir_all(&dir).unwrap();
    let mut app = SoundApp::new(soundcraft_engine::Engine::default(), None, Services::default());
    let id = app.run("track.new", json!({"kind": "instrument", "name": "Keys"})).unwrap()["tracks"][0].as_u64().unwrap();
    app.engine.session_mut().tracks[0].instrument = Some(soundcraft_model::Insert::new(SYNTH));
    let clip = app.run("midi.new_clip", json!({"track": id, "start": 0, "end": 48_000})).unwrap()["clip"].clone();
    app.run("midi.note_add", json!({"clip": clip, "pitch": 60, "start_ticks": 0, "length_ticks": 480})).unwrap();
    app.run("automation.set_point", json!({"track": id, "param": "plugin:instrument:Volume", "at": 0, "value": 0.5})).unwrap();
    app.run("automation.set_point", json!({"track": id, "param": "plugin:instrument:Volume", "at": 24_000, "value": 0.7})).unwrap();
    let lane = |app: &SoundApp| {
        let lanes = &app.engine.session().tracks[0].automation;
        lanes.iter().find(|l| matches!(l.param, soundcraft_model::AutoParam::Plugin { .. })).unwrap().clone()
    };
    let before = lane(&app);
    app.run("edit.select", json!({"tracks": [id], "start": 0, "end": 48_000})).unwrap();

    hold(&[Note { plugin: "Fixture Synth".into(), format: "CLAP".into(), action: Action::Load }]);
    for all in ["automation.write_to_all", "edit.automation_trim_to_all", "edit.automation_glide_to_all"] {
        app.ui.status.clear();
        assert_eq!(app.run(all, json!({"start": 1000, "end": 40_000})).unwrap()["left_out"], json!(["Fixture Synth"]), "{all}");
        assert!(app.ui.status.contains("automation of Fixture Synth stays"), "{all}: {}", app.ui.status);
        assert_eq!(lane(&app), before, "{all}");
    }
    let mut h =
        Harness::builder().with_context_setup(soundcraft_ui_egui::framework::install_headless).with_size(vec2(1600.0, 1000.0)).build_ui_state(
            |ui, app: &mut SoundApp| {
                app.logic(&ui.ctx().clone());
                app.ui(ui);
            },
            app,
        );
    let commit = |h: &mut Harness<'_, SoundApp>| {
        h.key_press_modifiers(egui::Modifiers::ALT | egui::Modifiers::SHIFT, egui::Key::C);
        h.run_steps(3);
    };
    let tracks = |h: &Harness<'_, SoundApp>| h.state().engine.session().tracks.len();
    commit(&mut h);
    assert_eq!(tracks(&h), 1, "nothing before the answer");
    let asked = "“Fixture Synth” is switched off because SoundCraft closed unexpectedly while using it. Committing “Keys” gives you a silent track";
    assert!(h.query_by_label_contains(asked).is_some());
    h.key_press(egui::Key::Escape);
    h.run_steps(3);
    assert!(h.query_by_label("Commit Anyway").is_none() && tracks(&h) == 1);
    commit(&mut h);
    h.get_by_label("Commit Anyway").click();
    h.run_steps(3);
    assert_eq!(tracks(&h), 2);
    let without = "Rendered without Fixture Synth, switched off after a crash.";
    assert_eq!(h.state().ui.status, without);
    h.state_mut().run("edit.undo", json!({})).unwrap();
    soundcraft_ui_egui::bounce::start(h.state_mut(), &json!({"path": dir.join("Mix.wav"), "end": 4800, "replace": true}));
    for _ in 0..500 {
        h.run_steps(1);
        if h.state().bounce.is_none() {
            break;
        }
    }
    let status = &h.state().ui.status;
    assert!(status.starts_with(&format!("{without} Bounced ")), "what is missing comes first: {status}");
    assert_eq!(h.state_mut().run("track.commit", json!({"tracks": [id]})).unwrap()["left_out"], json!(["Fixture Synth"]));
    h.state_mut().run("edit.undo", json!({})).unwrap();

    assert!(release("CLAP", "Fixture Synth"));
    h.state_mut().run("edit.select", json!({"tracks": [id], "start": 0, "end": 48_000})).unwrap();
    commit(&mut h);
    assert_eq!(tracks(&h), 2, "nothing to ask with the instrument loaded");
    drop(h);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A session opened while a crash notice is up is the later choice: closing the notice doesn't open the launch file over it.
#[test]
fn a_session_opened_before_the_crash_notice_is_closed_stays_open() {
    let _one = one_at_a_time();
    let dir = folder("recovery-later-choice");
    let mut app = launch(&dir.join("Autosave"));
    app.open_after_crash_notice = vec![dir.join("Launch.scraft")];
    app.run("session.new", json!({})).unwrap();
    assert!(app.open_after_crash_notice.is_empty());
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A switched-off plugin that is bypassed, or on an inactive track, would not be heard anyway: nothing asks or warns.
#[test]
fn a_switched_off_plugin_that_plays_no_part_is_not_missed() {
    use soundcraft_dsp::plugin_activity::{Action, Note, hold, release};
    let _one = one_at_a_time();
    clap_fixture::fixture_dir();
    let dir = folder("recovery-bypassed");
    std::fs::create_dir_all(&dir).unwrap();
    let mut app = SoundApp::new(soundcraft_engine::Engine::default(), None, Services::default());
    let id = app.run("track.new", json!({"name": "Vocal"})).unwrap()["tracks"][0].as_u64().unwrap();
    app.engine.session_mut().tracks[0].mixer.inserts[0] = Some(soundcraft_model::Insert::new("clap:org.soundcraft.test.gain"));
    hold(&[Note { plugin: "Fixture Gain".into(), format: "CLAP".into(), action: Action::Load }]);
    // (bypassed, insert active, track inactive, missed)
    for (bypass, active, inactive, missed) in
        [(false, true, false, true), (true, true, false, false), (false, false, false, false), (false, true, true, false)]
    {
        let track = &mut app.engine.session_mut().tracks[0];
        track.inactive = inactive;
        let insert = track.mixer.inserts[0].as_mut().unwrap();
        (insert.bypass, insert.active) = (bypass, active);
        let case = format!("bypass {bypass}, active {active}, track inactive {inactive}");
        assert_eq!(app.dialogs.open_commit(&app.engine, "track.commit", vec![soundcraft_model::TrackId(id)]), missed, "{case}");
        let reply = app.run("file.bounce_mix", json!({"path": dir.join("Mix.wav"), "end": 4800, "replace": true})).unwrap();
        assert_eq!(reply.get("left_out").is_some(), missed, "{case}");
    }
    release("CLAP", "Fixture Gain");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Trim to Current and Glide to Current leave a switched-off plugin's automation alone, like the All Enabled ones.
#[test]
fn trim_and_glide_to_current_leave_a_switched_off_plugins_automation() {
    use soundcraft_dsp::plugin_activity::{Action, Note, hold, release};
    let _one = one_at_a_time();
    clap_fixture::fixture_dir();
    let mut app = SoundApp::new(soundcraft_engine::Engine::default(), None, Services::default());
    let id = app.run("track.new", json!({"name": "Vocal"})).unwrap()["tracks"][0].as_u64().unwrap();
    // Held before anything asks about the plugin, as at a launch after a crash.
    hold(&[Note { plugin: "Fixture Gain".into(), format: "CLAP".into(), action: Action::Load }]);
    let gain = soundcraft_model::AutoParam::Plugin { slot: 0, param: "1".into() };
    let track = &mut app.engine.session_mut().tracks[0];
    track.mixer.inserts[0] = Some(soundcraft_model::Insert::new("clap:org.soundcraft.test.gain"));
    for (at, value) in [(0, 1.5), (24_000, 1.7)] {
        track.lane_mut(&gain).set_point(at, value);
    }
    app.run("track.view", json!({"track": id, "view": "plugin:a:1"})).unwrap();
    let mut after = Vec::new();
    for current in ["edit.automation_trim_to_current", "edit.automation_glide_to_current"] {
        let before = app.engine.session_arc();
        let _ = app.run(current, json!({"tracks": [id], "start": 1000, "end": 40_000}));
        after.push(app.engine.session().tracks[0].lane(&gain).unwrap().value_at(30_000, -1.0));
        *app.engine.session_mut() = (*before).clone();
    }
    release("CLAP", "Fixture Gain");
    assert_eq!(after, [1.7, 1.7], "after Trim and after Glide");
}

/// A take cut off by a crash that is held over an edit-locked clip isn't on the timeline: the user is asked about it.
#[test]
fn a_recovered_take_held_over_an_edit_locked_clip_is_mentioned() {
    use soundcraft_engine::{autosave::Autosaver, io};
    let _one = one_at_a_time();
    let dir = folder("recovery-locked-take");
    let root = dir.join("Autosave");
    let mut e = soundcraft_engine::Engine::default();
    let new = e.execute("track.new", &json!({"name": "Vocal", "format": "mono"})).unwrap();
    let track = soundcraft_model::TrackId(new["tracks"][0].as_u64().unwrap());
    let folder = root.join(&e.session().name).join("Audio Files");
    std::fs::create_dir_all(&folder).unwrap();
    let wav = |name: &str, frames: usize| {
        let path = folder.join(name);
        let header = craft_audio::wav_float_header(48_000, 1, frames as u64).unwrap();
        std::fs::write(&path, [header, 0.25_f32.to_le_bytes().repeat(frames)].concat()).unwrap();
        path
    };
    io::add_recording(&mut e, 0, vec![(track, wav("Vocal_01.wav", 96_000))], None);
    let clip = e.session().track(track).unwrap().clips()[0].id.0;
    e.execute("clip.edit_lock", &json!({"clips": [clip]})).unwrap();
    // The app dies while a take is recorded over the locked clip.
    let takes = vec![io::Take { track, path: wav("Vocal_02.wav", 24_000), channels: 1 }];
    let w = Autosaver::new(root.clone());
    w.write(e.session_arc(), None, Some(io::Recording { start: 48_000, pass: None, punch: None, rate: 48_000, takes, placed: Vec::new() }));
    drop(w);
    let mut next = launch(&root);
    let left = next.leftovers[0].clone();
    next.recover(&left);
    assert_eq!(next.engine.locked_takes.held.len(), 1, "the take is held");
    assert!(next.dialogs.open.is_some(), "a question asks whether to place it");
    assert!(next.ui.status.contains("not placed"), "the status says so too: {}", next.ui.status);
    drop(next);
    let _ = std::fs::remove_dir_all(&dir);
}

/// What `docs/mcp.md` says: until the recovered work is saved, replacing it keeps its autosave.
#[test]
fn work_recovered_by_a_command_in_the_window_can_be_recovered_again() {
    let _one = one_at_a_time();
    let dir = folder("recovery-again");
    let root = dir.join("Autosave");
    let mut first = launch(&root);
    first.run("track.new", json!({"name": "Vocal"})).unwrap();
    first.close_autosave();
    drop(first);
    let mut app = launch(&root);
    app.engine.recovery.folder = Some(root.clone());
    app.engine.recovery.keeper = soundcraft_engine::recovery::Keeper::Window;
    let left = leftovers(&root);
    let opened = app.run("session.recovery.open", json!({"dir": left[0].dir})).unwrap();
    assert!(opened["removed"] == true && app.engine.is_dirty(), "{opened}");
    app.run("session.new", json!({"replace": true})).unwrap();
    app.close_autosave();
    let found = app.run("session.recovery.list", json!({})).unwrap()["found"].clone();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(found.as_array().unwrap().len(), 1, "{found}");
}

/// Two copies of SoundCraft started after a crash both offer the same work. What one of them
/// recovers or discards, the other no longer offers, and it goes on with the next one.
#[test]
fn work_another_copy_took_is_no_longer_offered() {
    let _one = one_at_a_time();
    let dir = folder("recovery-two-copies");
    let root = dir.join("Autosave");
    for name in ["Vocal", "Bass", "Drums"] {
        let mut crashed = launch(&root);
        crashed.run("track.new", json!({"name": name})).unwrap();
        crashed.close_autosave();
    }
    let mut other = launch(&root);
    let mut h = window(&root);
    h.run_steps(3);
    let offered = h.state().leftovers.clone();
    assert_eq!(offered.len(), 3);
    other.recover(&offered[0]);
    assert!(soundcraft_engine::autosave::discard(&offered[1]));
    let before = h.state().ui.status.clone();
    h.run_steps(3);
    assert_eq!((h.state().leftovers.as_slice(), &h.state().ui.status), (&offered[2..], &before));
    h.get_by_label("Recover").click();
    h.run_steps(3);
    assert!(h.state().engine.is_dirty() && h.query_by_label("Recover").is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Work another copy is still recovering stays on offer, so it isn't lost when that copy crashes
/// halfway.
#[test]
fn work_another_copy_only_started_to_recover_is_still_offered() {
    let _one = one_at_a_time();
    let dir = folder("recovery-halfway");
    let root = dir.join("Autosave");
    let mut crashed = launch(&root);
    crashed.run("track.new", json!({"name": "Vocal"})).unwrap();
    crashed.close_autosave();
    let mut h = window(&root);
    h.run_steps(3);
    let left = h.state().leftovers[0].clone();
    let other = soundcraft_engine::autosave::claim(&left).unwrap();
    for button in ["Recover", "Discard"] {
        h.state_mut().ui.status.clear();
        h.get_by_label(button).click();
        h.run_steps(3);
        assert!(h.state().ui.status.contains("Another SoundCraft") && !h.state().engine.is_dirty(), "{button}");
        assert_eq!(h.state().leftovers, std::slice::from_ref(&left), "{button}");
    }
    // A crash lets go of the work and leaves it as it was.
    drop(other);
    h.get_by_label("Recover").click();
    h.run_steps(3);
    assert!(h.state().engine.session().track_by_name("Vocal").is_some() && h.state().leftovers.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Discard is pressed while the window still shows the first session, which another copy just recovered.
#[test]
fn discard_deletes_only_the_work_it_was_clicked_on() {
    let _one = one_at_a_time();
    let dir = folder("recovery-discard-swapped");
    let root = dir.join("Autosave");
    for name in ["Vocal", "Bass"] {
        let mut crashed = launch(&root);
        crashed.run("track.new", json!({"name": name})).unwrap();
        crashed.close_autosave();
    }
    let mut other = launch(&root);
    let mut h = window(&root);
    h.run_steps(3);
    let offered = h.state().leftovers.clone();
    let pos = h.get_by_label("Discard").rect().center();
    h.hover_at(pos);
    h.run_steps(3);
    other.recover(&offered[0]);
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() });
    }
    h.run_steps(1);
    assert!(offered[1].dir.join("session.scraft").is_file(), "work the window never showed was deleted");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The audio in the only autosave folder under `root`.
fn copied_audio(root: &Path) -> Vec<PathBuf> {
    let folders = std::fs::read_dir(root).into_iter().flatten().flatten().map(|d| d.path().join("Audio Files"));
    folders.flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten().map(|f| f.path())).collect()
}

#[test]
fn recovering_keeps_audio_it_could_not_load() {
    let _one = one_at_a_time();
    for case in ["loaded", "moved", "damaged"] {
        let dir = folder(&format!("recovery-audio-{case}"));
        let mut root = dir.join("Autosave");
        let mut first = launch(&root);
        first.engine = soundcraft_engine::demo::demo_engine();
        first.run("track.new", json!({"name": "Vocal"})).unwrap();
        first.close_autosave();
        drop(first);
        let mut audio = copied_audio(&root);
        assert!(!audio.is_empty());
        match case {
            // One file whose header went bad: its samples are all still there.
            "damaged" => {
                audio.truncate(1);
                let mut bytes = std::fs::read(&audio[0]).unwrap();
                bytes[..4].fill(0);
                std::fs::write(&audio[0], bytes).unwrap();
            }
            // A portable install on a drive that comes back under another letter or mount point.
            "moved" => {
                let now = dir.join("Other drive");
                std::fs::rename(&root, &now).unwrap();
                root = now;
                audio = copied_audio(&root);
            }
            _ => {}
        }

        let mut next = launch(&root);
        let left = next.leftovers[0].clone();
        next.recover(&left);
        let s = next.engine.session();
        assert!(s.track_by_name("Vocal").is_some());
        let unloaded = s.sources.iter().filter(|src| s.pool.get(src.id).is_none()).count();
        assert_eq!((unloaded > 0, next.ui.status.contains("missing")), (case != "loaded", case != "loaded"), "{case}: {}", next.ui.status);
        assert_eq!(audio.iter().all(|f| f.exists()), case != "loaded", "{case}: after recovering");

        // Saved elsewhere and started again, the project still names that audio.
        next.run("session.save_as", json!({"path": dir.join("Song.scraft")})).unwrap();
        next.close_autosave();
        drop(next);
        assert!(leftovers(&root).is_empty(), "{case}: recovered work is not offered again");
        assert_eq!(audio.iter().all(|f| f.exists()), case != "loaded", "{case}: at the next launch");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_window_still_offering_a_recovery_cannot_discard_audio_another_window_kept() {
    let _one = one_at_a_time();
    let dir = folder("recovery-two-windows");
    let root = dir.join("Autosave");
    let mut first = launch(&root);
    first.engine = soundcraft_engine::demo::demo_engine();
    first.run("track.new", json!({"name": "Vocal"})).unwrap();
    first.close_autosave();
    drop(first);
    let audio = copied_audio(&root).remove(0);
    std::fs::write(&audio, b"damaged").unwrap();

    let (mut recovering, offering) = (launch(&root), launch(&root));
    let left = recovering.leftovers[0].clone();
    recovering.recover(&left);
    let mut h =
        Harness::builder().with_context_setup(soundcraft_ui_egui::framework::install_headless).with_size(vec2(1600.0, 1000.0)).build_ui_state(
            |ui, app: &mut SoundApp| {
                app.logic(&ui.ctx().clone());
                app.ui(ui);
            },
            offering,
        );
    h.run_steps(3);
    h.get_by_label("Discard").click();
    h.run_steps(3);
    assert!(h.state().leftovers.is_empty(), "the offer is answered");
    assert!(audio.exists());
    assert!(h.state().ui.status.contains("wasn't discarded"), "{}", h.state().ui.status);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_window_still_offering_a_recovery_cannot_recover_it_again() {
    let _one = one_at_a_time();
    let dir = folder("recovery-twice");
    let root = dir.join("Autosave");
    let mut first = launch(&root);
    first.engine = soundcraft_engine::demo::demo_engine();
    first.run("track.new", json!({"name": "Vocal"})).unwrap();
    first.close_autosave();
    drop(first);
    std::fs::write(copied_audio(&root).remove(0), b"damaged").unwrap();

    let (mut recovering, mut offering) = (launch(&root), launch(&root));
    offering.run("track.new", json!({"name": "Mine"})).unwrap();
    let left = recovering.leftovers[0].clone();
    recovering.recover(&left);
    offering.recover(&left);
    assert!(offering.ui.status.contains("Couldn't recover"), "{}", offering.ui.status);
    let s = offering.engine.session();
    assert!(s.track_by_name("Mine").is_some() && s.track_by_name("Vocal").is_none(), "the open session stays");
    let _ = std::fs::remove_dir_all(&dir);
}
