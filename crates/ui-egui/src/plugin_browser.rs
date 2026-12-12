//! The Plugin Browser: every plugin the engine can insert, as a grid of cards on an Instruments and an Effects tab,
//! searched and narrowed by filter chips, with the user's favorite and hidden marks. It shows `plugins.list` and changes
//! marks through `plugins.set_favorite` / `plugins.set_hidden`, so the window and an agent see the same state. The list
//! is read when the window opens, when a filter changes and after a mark, never every frame.
//!
//! A card shows a tile coloured by the plugin's category with the category named on it, a format badge, a favorite
//! star, and the name and maker underneath. Below the grid, the highlighted plugin's presets: choosing one inserts the
//! plugin with it loaded. Opened from an insert slot, the browser inserts into that slot. Click highlights a card, double-click inserts it on the selected track, and its menu
//! inserts, opens the editor of the copy on the selected track, marks and hides.
//!
//! Keyboard: the search field has focus when the window opens. Down or Enter moves into the grid, which is one Tab stop
//! (the highlighted card); the arrow keys move egui's focus from card to card, Enter inserts on the selected track, F
//! marks a favorite, H hides, and Escape returns to the search. Results and engine warnings go to a live region.

use crate::SoundApp;
use crate::theme::{Tokens, bold, regular};
use egui::text::{LayoutJob, TextWrapping};
use egui::{Color32, Key, Rect, Sense, Ui, Vec2, pos2, vec2};
use serde_json::{Value, json};
use std::sync::Arc;

/// What the list is narrowed to. Turned into `plugins.list` parameters by [`Filters::params`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filters {
    pub search: String,
    /// `effect` or `instrument`: the tab. Both when `None`, which the window shows as the Instruments tab.
    pub kind: Option<String>,
    /// A category id (`eq`, `reverb`, ...); every category when `None`.
    pub category: Option<String>,
    /// One vendor; every vendor when `None`.
    pub vendor: Option<String>,
    pub favorites: bool,
    /// List only the plugins inserted lately, newest first.
    pub recent: bool,
    /// List only the hidden plugins.
    pub hidden: bool,
}

impl Filters {
    /// The `plugins.list` parameters for these filters.
    pub fn params(&self) -> Value {
        let mut p = serde_json::Map::new();
        let search = self.search.trim();
        if !search.is_empty() {
            p.insert("search".into(), json!(search));
        }
        for (key, value) in [("kind", &self.kind), ("category", &self.category), ("vendor", &self.vendor)] {
            if let Some(v) = value {
                p.insert(key.into(), json!(v));
            }
        }
        for (key, on) in [("favorites", self.favorites), ("recent", self.recent), ("hidden", self.hidden)] {
            if on {
                p.insert(key.into(), json!(true));
            }
        }
        Value::Object(p)
    }

    /// The tab shown: Effects only when the list is narrowed to effects.
    fn instruments(&self) -> bool {
        self.kind.as_deref() != Some("effect")
    }
}

/// One plugin as `plugins.list` gave it.
#[derive(Debug, Clone, PartialEq)]
struct Row {
    id: String,
    name: String,
    vendor: String,
    format: String,
    kind: String,
    category: String,
    favorite: bool,
    hidden: bool,
    /// The accessible name and the hover text, made once per read rather than every frame.
    spoken: String,
    details: String,
}

impl Row {
    fn from_value(v: &Value) -> Option<Self> {
        let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
        let id = v["id"].as_str()?.to_string();
        let mut row = Self {
            id,
            name: s("name"),
            vendor: s("vendor"),
            format: s("format"),
            kind: s("kind"),
            category: s("category"),
            favorite: v["favorite"] == true,
            hidden: v["hidden"] == true,
            spoken: String::new(),
            details: String::new(),
        };
        row.spoken = row.spoken();
        row.details = crate::localized_format!(
            "{name} · {vendor} · {format} · {category}",
            name = row.name,
            vendor = row.vendor,
            format = crate::localization::text(format_label(&row.format)),
            category = crate::localization::text(category_label(&row.category))
        );
        Some(row)
    }

    /// The row's accessible name: the plugin name first, as on screen, then its details and marks.
    fn spoken(&self) -> String {
        let mut name = crate::localized_format!(
            "{name}, {vendor}, {format}, {category}",
            name = self.name,
            vendor = self.vendor,
            format = crate::localization::text(format_label(&self.format)),
            category = crate::localization::text(category_label(&self.category))
        );
        if self.favorite {
            name.push_str(", ");
            name.push_str(crate::localization::text("favorite"));
        }
        if self.hidden {
            name.push_str(", ");
            name.push_str(crate::localization::text("hidden"));
        }
        name
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Focus {
    Search,
    Row(String),
}

/// The window's state: filters, the last list read and where the keyboard is. Not saved.
#[derive(Debug, Clone, Default)]
pub struct PluginBrowser {
    pub filters: Filters,
    /// Shared with each frame's drawing, so a frame copies no rows.
    rows: Arc<Vec<Row>>,
    /// Whether the CLAP and VST3 hosts had scanned when the list was read.
    scanned: bool,
    /// The filters `rows` were read with; `None` until the first read.
    listed: Option<Filters>,
    /// Read the list again on the next frame (a mark changed, or the window opened).
    stale: bool,
    /// Whether every mark shown is in the user's settings file.
    saved: bool,
    reads: u64,
    /// The highlighted plugin's id: the list's one Tab stop, and what Enter inserts.
    pub highlighted: Option<String>,
    /// Focus to give on the next frame.
    focus: Option<Focus>,
    /// The row that had focus last frame, so Escape can go back to the search.
    focused_row: Option<String>,
    /// The last result or warning, shown in the window's live region.
    pub note: String,
    /// The next read asks the hosts to scan.
    scan_next: bool,
    /// Large cards rather than small ones.
    pub large: bool,
    /// The categories and vendors the tab's plugins have, for the chips, and the tab they were read for.
    chips: Arc<Chips>,
    /// Plugins the hosts' scans could not load (path and reason), as the last read gave them.
    failures: Arc<Vec<(String, String)>>,
    /// Cards per row in the last frame's grid, so Up and Down move a row.
    columns: usize,
    /// The slot the browser was opened for: what is picked goes there rather than to the selected track's first free
    /// insert.
    pub target: Option<Target>,
}

/// A slot the browser inserts into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Insert(soundcraft_model::TrackId, usize),
    Instrument(soundcraft_model::TrackId),
}

/// The chip lists for one tab.
#[derive(Debug, Clone, Default, PartialEq)]
struct Chips {
    kind: Option<String>,
    categories: Vec<String>,
    vendors: Vec<String>,
}

impl PluginBrowser {
    /// The browser was opened from a slot: what is picked goes into it, and the tab follows the slot.
    pub fn open_for(&mut self, target: Target) {
        self.target = Some(target);
        let kind = if matches!(target, Target::Instrument(_)) { "instrument" } else { "effect" };
        self.filters.kind = Some(kind.into());
        self.opened();
    }

    /// The window was opened: read the list afresh and put the keyboard in the search field.
    pub fn opened(&mut self) {
        self.stale = true;
        self.focus = Some(Focus::Search);
    }

    /// Scan for plugins (hosts that haven't scanned yet scan now) and list what they found. Where the hosts
    /// can't scan (the web build), says so instead.
    pub fn scan(&mut self) {
        if SCAN_AVAILABLE {
            self.scan_next = true;
            self.stale = true;
        } else {
            self.note = crate::localization::text(SCAN_UNAVAILABLE).to_string();
        }
    }

    /// The ids of the rows listed now.
    pub fn row_ids(&self) -> Vec<egui::Id> {
        self.rows.iter().map(|r| row_id(&r.id)).collect()
    }

    /// How many times the window has read `plugins.list`.
    pub fn lists_read(&self) -> u64 {
        self.reads
    }
}

/// Whether the CLAP and VST3 hosts can scan here: not in the web build, where they are stubs.
const SCAN_AVAILABLE: bool = !cfg!(target_arch = "wasm32");
const SCAN_UNAVAILABLE: &str = "Scanning for CLAP and VST3 plugins isn't available in this version of SoundCraft.";

/// The search field's id.
pub fn search_id() -> egui::Id {
    egui::Id::unique("soundcraft-plugin-browser-search")
}

/// A plugin row's id, by plugin id.
pub fn row_id(plugin: &str) -> egui::Id {
    egui::Id::unique(("soundcraft-plugin-browser-row", plugin))
}

/// A category's chip text, by its catalog id.
fn category_label(category: &str) -> &'static str {
    match category {
        "eq" => "EQ",
        "dynamics" => "Dynamics",
        "pitch_shift" => "Pitch",
        "reverb" => "Reverb",
        "delay" => "Delay",
        "modulation" => "Modulation",
        "harmonic" => "Harmonic",
        "dither" => "Dither",
        "instrument" => "Instrument",
        _ => "Other",
    }
}

/// The categories in chip order (and the order their tints are picked in).
const CATEGORIES: [&str; 10] = ["eq", "dynamics", "reverb", "delay", "modulation", "harmonic", "pitch_shift", "dither", "instrument", "other"];

/// A card's format badge.
fn badge_label(format: &str) -> &'static str {
    match format {
        "builtin" => "Built-in",
        "clap" => "CLAP",
        "vst3" => "VST3",
        "au" => "AU",
        _ => "Other",
    }
}

fn format_label(format: &str) -> &'static str {
    match format {
        "builtin" => "Built-in",
        "clap" => "CLAP",
        "vst3" => "VST3",
        "au" => "Audio Unit",
        _ => "Other",
    }
}

/// Run a command and put any warning the engine queued meanwhile in the status line and the window.
fn run_noted(app: &mut SoundApp, id: &str, params: Value) -> (Result<Value, String>, Vec<String>) {
    let before = app.engine.messages_total();
    let r = app.run(id, params);
    let warnings: Vec<String> = app.engine.messages_since(before).to_vec();
    if let Some(last) = warnings.last() {
        app.ui.status.clone_from(last);
        app.plugin_browser.note = warnings.join(" ");
    }
    (r, warnings)
}

/// Read the list when the filters changed or it went stale.
fn refresh(app: &mut SoundApp) {
    let b = &app.plugin_browser;
    if !b.stale && b.listed.as_ref() == Some(&b.filters) {
        return;
    }
    // The chips list what the whole tab has, whatever else narrows the cards: read when the tab changes or a mark did.
    if b.stale || b.chips.kind != b.filters.kind {
        let kind = b.filters.kind.clone();
        let params = kind.as_ref().map_or_else(|| json!({}), |k| json!({"kind": k}));
        app.plugin_browser.reads += 1;
        if let Ok(v) = app.run("plugins.list", params) {
            let all = v["plugins"].as_array().cloned().unwrap_or_default();
            let mut categories: Vec<String> =
                CATEGORIES.iter().filter(|c| all.iter().any(|p| p["category"] == **c)).map(|c| (*c).to_string()).collect();
            if categories.len() < 2 {
                // One category (every instrument) narrows nothing.
                categories.clear();
            }
            let mut vendors: Vec<String> = all.iter().filter_map(|p| p["vendor"].as_str()).filter(|v| !v.is_empty()).map(str::to_string).collect();
            vendors.sort_by_cached_key(|v| v.to_lowercase());
            vendors.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
            app.plugin_browser.chips = Arc::new(Chips { kind, categories, vendors });
        }
    }
    let b = &app.plugin_browser;
    let filters = b.filters.clone();
    let scan = std::mem::take(&mut app.plugin_browser.scan_next);
    app.plugin_browser.stale = false;
    app.plugin_browser.listed = Some(filters.clone());
    app.plugin_browser.reads += 1;
    let mut params = filters.params();
    if scan {
        params["scan"] = json!(true);
    }
    match run_noted(app, "plugins.list", params).0 {
        Ok(v) => {
            let b = &mut app.plugin_browser;
            b.rows = Arc::new(v["plugins"].as_array().map(|a| a.iter().filter_map(Row::from_value).collect()).unwrap_or_default());
            b.saved = v["saved"] == true;
            // The same check the insert menus make: a host that never scanned lists nothing yet.
            b.scanned = soundcraft_clap_host::cached().is_some() && soundcraft_vst3_host::cached().is_some();
            if scan {
                b.note = crate::localized_format!("Scan finished: {count} plugins listed", count = b.rows.len());
            }
            b.failures = Arc::new(
                v["failures"]
                    .as_array()
                    .map(|a| {
                        a.iter().map(|f| (f["path"].as_str().unwrap_or_default().to_string(), f["reason"].as_str().unwrap_or_default().to_string())).collect()
                    })
                    .unwrap_or_default(),
            );
            if b.highlighted.as_ref().is_some_and(|h| !b.rows.iter().any(|r| &r.id == h)) {
                b.highlighted = None;
            }
        }
        Err(e) => {
            app.plugin_browser.rows = Arc::default();
            app.plugin_browser.note = e;
        }
    }
}

/// Insert the plugin on the selected track: an effect in its first free insert, an instrument as an instrument
/// track's instrument. The result, or why not, goes to the live region and the status line.
fn insert(app: &mut SoundApp, row: &Row) {
    let _ = insert_to(app, row);
}

/// [`insert`], returning where the plugin went (the track, and the insert slot for an effect).
fn insert_to(app: &mut SoundApp, row: &Row) -> Option<(u64, Option<u64>)> {
    let instrument = row.kind == "instrument";
    let command = if instrument { "mix.instrument" } else { "mix.insert" };
    let params = match (app.plugin_browser.target, instrument) {
        (Some(Target::Insert(t, slot)), false) => json!({"plugin": row.id, "track": t.0, "slot": slot}),
        (Some(Target::Instrument(t)), true) => json!({"plugin": row.id, "track": t.0}),
        (Some(_), _) => {
            let why = if instrument { "an instrument goes in an instrument slot" } else { "an effect goes in an insert slot" };
            app.plugin_browser.note = crate::localized_format!("{plugin} not inserted: {why}", plugin = row.name, why = crate::localization::text(why));
            return None;
        }
        (None, _) => json!({"plugin": row.id}),
    };
    let mut placed = None;
    match run_noted(app, command, params).0 {
        Ok(v) => {
            let track = v["track"]
                .as_u64()
                .map(soundcraft_model::TrackId)
                .or_else(|| app.engine.target_tracks().first().copied())
                .and_then(|t| app.engine.session().track(t).map(|t| t.name.clone()))
                .unwrap_or_default();
            let note = crate::localized_format!("{plugin} inserted on {track}", plugin = row.name, track = track);
            app.ui.status.clone_from(&note);
            app.plugin_browser.note = note;
            placed = v["track"].as_u64().or_else(|| app.engine.target_tracks().first().map(|t| t.0)).map(|t| (t, v["slot"].as_u64()));
            // The slot is filled: the next pick goes to the selected track again.
            app.plugin_browser.target = None;
        }
        Err(e) => {
            app.plugin_browser.note =
                crate::localized_format!("{plugin} not inserted: {e}", plugin = row.name, e = crate::localization::error_text(&e));
        }
    }
    placed
}

/// Toggle a mark and read the list again.
fn mark(app: &mut SoundApp, row: &Row, command: &str) {
    let (result, warnings) = run_noted(app, command, json!({"plugin": row.id}));
    // Announced from what the engine did, not the row as last listed: an agent may have changed the mark since.
    let (saved, now) = match result {
        Ok(v) => (v["saved"] == true, v[if command == "plugins.set_favorite" { "favorite" } else { "hidden" }] == true),
        Err(e) => {
            app.plugin_browser.note = crate::localization::error_text(&e);
            return;
        }
    };
    let b = &mut app.plugin_browser;
    let done = match (command, now) {
        ("plugins.set_favorite", true) => crate::localized_format!("{plugin} is a favorite", plugin = row.name),
        ("plugins.set_favorite", false) => crate::localized_format!("{plugin} is no longer a favorite", plugin = row.name),
        (_, true) => crate::localized_format!("{plugin} hidden", plugin = row.name),
        _ => crate::localized_format!("{plugin} shown", plugin = row.name),
    };
    // An unsaved mark says so in the same announcement, with the engine's reason, so neither hides the other.
    b.note = match (saved, warnings.is_empty()) {
        (true, _) => done,
        (false, true) => crate::localized_format!("{done} for this session only", done = done),
        (false, false) => crate::localized_format!("{done} for this session only: {reason}", done = done, reason = warnings.join(" ")),
    };
    // A plugin that leaves the list hands the highlight to its neighbour.
    let at = b.rows.iter().position(|r| r.id == row.id);
    b.stale = true;
    refresh(app);
    let b = &mut app.plugin_browser;
    if !b.rows.iter().any(|r| r.id == row.id) {
        let next = at.and_then(|i| b.rows.get(i).or_else(|| b.rows.last())).map(|r| r.id.clone());
        b.highlighted.clone_from(&next);
        b.focus = Some(next.map_or(Focus::Search, Focus::Row));
    } else if b.focused_row.as_deref() == Some(row.id.as_str()) {
        b.focus = Some(Focus::Row(row.id.clone()));
    }
}

/// The tabs, the search field, the chips, the live region, the grid and the failures line.
pub(crate) fn show(app: &mut SoundApp, ui: &mut Ui) {
    egui::Frame::NONE.inner_margin(egui::Margin::symmetric(8, 6)).show(ui, |ui| body(app, ui));
}

/// Space between cards.
const GAP: f32 = 8.0;
/// The picture area of a small card, and of a large one.
const SMALL: Vec2 = vec2(132.0, 96.0);
const LARGE: Vec2 = vec2(200.0, 140.0);
/// The name and vendor lines under the picture.
const CAPTION: f32 = 32.0;

fn picture_size(large: bool) -> Vec2 {
    if large { LARGE } else { SMALL }
}

fn card_size(large: bool) -> Vec2 {
    picture_size(large) + vec2(0.0, CAPTION)
}

fn body(app: &mut SoundApp, ui: &mut Ui) {
    if app.plugin_browser.filters.kind.is_none() {
        app.plugin_browser.filters.kind = Some("instrument".into());
    }
    refresh(app);
    let t = Tokens::current();
    let mut filters = app.plugin_browser.filters.clone();
    let focus = app.plugin_browser.focus.take();
    ui.spacing_mut().item_spacing = vec2(6.0, 6.0);

    // The tabs, the card size and the scan.
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        for (instruments, label) in [(true, "Instruments"), (false, "Effects")] {
            let on = filters.instruments() == instruments;
            if tab(ui, crate::localization::text(label), on) && !on {
                filters.kind = Some(if instruments { "instrument" } else { "effect" }.into());
                // A category of one tab means nothing on the other.
                filters.category = None;
                filters.vendor = None;
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            // Hosts scan once per run, when first asked; this asks now. It can take a while: every plugin is loaded.
            if SCAN_AVAILABLE && ui.button(crate::localization::text("Scan for Plugins")).clicked() {
                app.plugin_browser.scan();
            }
            let large = &mut app.plugin_browser.large;
            if chip(ui, &t, crate::localization::text("Large Cards"), *large) {
                *large = !*large;
            }
        });
    });

    let search = egui::TextEdit::singleline(&mut filters.search)
        .id(search_id())
        .hint_text(crate::localization::text("Search name, vendor or category"))
        .desired_width(f32::INFINITY);
    let search = crate::widgets::named_text_field(ui.add(search), crate::localization::text("Search plugins"));
    if focus == Some(Focus::Search) {
        search.request_focus();
    }
    let (down, enter) = ui.input(|i| (i.key_pressed(Key::ArrowDown), i.key_pressed(Key::Enter)));
    let mut wanted = None;
    // Down, or Enter (which ends the edit), moves into the grid; only Enter on a card inserts.
    if (search.has_focus() && down) || (search.lost_focus() && enter) {
        wanted = app.plugin_browser.highlighted.clone().or_else(|| app.plugin_browser.rows.first().map(|r| r.id.clone()));
    }

    chips(ui, &t, &mut filters, &app.plugin_browser.chips);
    app.plugin_browser.filters = filters;

    // The live region: results and warnings are read out when they change.
    let note = ui.label(egui::RichText::new(app.plugin_browser.note.as_str()).color(t.text_dim).font(regular(11.0)));
    ui.ctx().accesskit_node_builder(note.id, |node| node.set_live(egui::accesskit::Live::Polite));
    let dim = |text: &str| egui::RichText::new(crate::localization::text(text)).color(t.text_dim).font(regular(11.0));
    if !app.plugin_browser.saved {
        ui.label(dim("Favorites and hidden plugins are kept for this run only."));
    }
    if !SCAN_AVAILABLE {
        ui.label(dim(SCAN_UNAVAILABLE));
    } else if !app.plugin_browser.scanned {
        ui.label(dim("No CLAP or VST3 scan has run yet, so only plugins already found are listed. Scan for Plugins finds the rest."));
    }

    let rows = Arc::clone(&app.plugin_browser.rows);
    let failures = Arc::clone(&app.plugin_browser.failures);
    let footer = if failures.is_empty() { 0.0 } else { 22.0 };
    if rows.is_empty() {
        ui.label(egui::RichText::new(crate::localization::text("No plugins match.")).color(t.text_dim));
    }
    let on_track = on_selected_track(app);
    let pending = match focus {
        Some(Focus::Row(id)) => Some(id),
        _ => None,
    };
    let grid = Grid {
        rows: &rows,
        large: app.plugin_browser.large,
        highlighted_at: app.plugin_browser.highlighted.as_ref().and_then(|h| rows.iter().position(|r| &r.id == h)),
        pending_at: pending.as_ref().and_then(|p| rows.iter().position(|r| &r.id == p)),
        on_track: &on_track,
        hidden_listed: app.plugin_browser.filters.hidden,
    };
    let height = (ui.available_height() - footer).max(0.0);
    let out = grid.show(ui, &t, height);
    app.plugin_browser.columns = out.columns;
    if out.pending_unseen && app.plugin_browser.focus.is_none() {
        app.plugin_browser.focus = pending.map(Focus::Row);
    }
    failures_line(ui, &t, &failures);

    let mut focused_row = out.focused;
    if let Some(id) = wanted {
        app.plugin_browser.highlighted = Some(id.clone());
        app.plugin_browser.focus = Some(Focus::Row(id));
    }
    let escaped = ui.input(|i| i.key_pressed(Key::Escape));
    if escaped && (focused_row.is_some() || app.plugin_browser.focused_row.is_some()) {
        app.plugin_browser.focus = Some(Focus::Search);
        focused_row = None;
    }
    app.plugin_browser.focused_row = focused_row;
    if let Some((i, a)) = out.action {
        act(app, &rows, i, a);
    }
}

/// What a card's click, keys or menu asked for.
fn act(app: &mut SoundApp, rows: &[Row], i: usize, a: CardAction) {
    let row = &rows[i];
    match a {
        CardAction::Highlight => {
            app.plugin_browser.highlighted = Some(row.id.clone());
            app.plugin_browser.focus = Some(Focus::Row(row.id.clone()));
        }
        CardAction::Move(step) => {
            let to = i.saturating_add_signed(step).min(rows.len() - 1);
            let id = rows[to].id.clone();
            app.plugin_browser.highlighted = Some(id.clone());
            app.plugin_browser.focus = Some(Focus::Row(id));
        }
        CardAction::Insert => {
            app.plugin_browser.highlighted = Some(row.id.clone());
            insert(app, row);
        }
        CardAction::OpenEditor => open_editor(app, row),
        CardAction::Favorite => mark(app, row, "plugins.set_favorite"),
        CardAction::Hide => mark(app, row, "plugins.set_hidden"),
    }
}

/// The slots on the selected track (the one inserts go to) and the plugin in each: the instrument, then the inserts.
fn on_selected_track(app: &SoundApp) -> Vec<(usize, String)> {
    let Some(track) = app.engine.target_tracks().first().and_then(|t| app.engine.session().track(*t)) else { return Vec::new() };
    let instrument = track.instrument.iter().map(|i| (soundcraft_mix::INSTRUMENT_SLOT, i.plugin.clone()));
    instrument.chain(track.mixer.inserts.iter().enumerate().filter_map(|(slot, i)| i.as_ref().map(|i| (slot, i.plugin.clone())))).collect()
}

/// Open the editor of the plugin's copy on the selected track: its own editor where it has one, else its plugin window.
fn open_editor(app: &mut SoundApp, row: &Row) {
    let Some(track) = app.engine.target_tracks().first().copied() else { return };
    let Some((slot, _)) = on_selected_track(app).into_iter().find(|(_, p)| *p == row.id) else { return };
    if slot == soundcraft_mix::INSTRUMENT_SLOT {
        if !app.ui.plugin_windows.contains(&(track, slot)) {
            app.ui.plugin_windows.push((track, slot));
        }
    } else {
        app.pending_open = Some((track, slot));
    }
}

/// A tab: an accessible radio button with an accent bar under the one shown.
fn tab(ui: &mut Ui, label: &str, on: bool) -> bool {
    let t = Tokens::current();
    let galley = ui.painter().layout_no_wrap(label.to_string(), bold(12.0), t.text);
    let (r, resp) = ui.allocate_exact_size(vec2(galley.size().x + 28.0, 26.0), Sense::click());
    let fill = if on {
        t.row_selected
    } else if resp.hovered() {
        t.button_hi
    } else {
        t.panel_bg2
    };
    ui.painter().rect_filled(r, 3.0, fill);
    if on {
        ui.painter().line_segment([r.left_bottom() + vec2(3.0, -1.0), r.right_bottom() + vec2(-3.0, -1.0)], egui::Stroke::new(2.0, t.accent));
    }
    if resp.has_focus() {
        ui.painter().rect_stroke(r.shrink(1.0), 3.0, egui::Stroke::new(1.5, t.accent), egui::StrokeKind::Inside);
    }
    ui.painter().galley(r.center() - galley.size() / 2.0, galley, if on { t.text } else { t.text_dim });
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, on, label));
    resp.clicked()
}

/// A filter chip: an accessible toggle button.
fn chip(ui: &mut Ui, t: &Tokens, label: &str, on: bool) -> bool {
    let text = if on { t.text_dark } else { t.text };
    let galley = ui.painter().layout_no_wrap(label.to_string(), regular(11.5), text);
    let (r, resp) = ui.allocate_exact_size(galley.size() + vec2(16.0, 8.0), Sense::click());
    let fill = if on {
        t.accent
    } else if resp.hovered() {
        t.button_hi
    } else {
        t.panel_bg2
    };
    let edge = if on { t.accent } else { t.border };
    ui.painter().rect(r, 10.0, fill, egui::Stroke::new(1.0, edge), egui::StrokeKind::Inside);
    if resp.has_focus() {
        ui.painter().rect_stroke(r.expand(2.0), 12.0, egui::Stroke::new(1.5, t.accent), egui::StrokeKind::Outside);
    }
    ui.painter().galley(r.center() - galley.size() / 2.0, galley, text);
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, on, label));
    resp.clicked()
}

/// Favorites, Recent, the categories the tab's plugins have, the vendor menu and Hidden.
fn chips(ui: &mut Ui, t: &Tokens, f: &mut Filters, chips: &Chips) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
        if chip(ui, t, crate::localization::text("★ Favorites"), f.favorites) {
            f.favorites = !f.favorites;
        }
        if chip(ui, t, crate::localization::text("Recent"), f.recent) {
            f.recent = !f.recent;
        }
        let active = f.category.clone();
        for c in chips.categories.iter().chain(active.iter().filter(|a| !chips.categories.contains(a))) {
            let on = f.category.as_ref() == Some(c);
            if chip(ui, t, crate::localization::text(category_label(c)), on) {
                f.category = if on { None } else { Some(c.clone()) };
            }
        }
        let label = match &f.vendor {
            Some(v) => crate::localized_format!("{vendor} ⏷", vendor = v),
            None => crate::localization::text("Vendor ⏷").to_string(),
        };
        ui.menu_button(label, |ui| {
            if ui.radio(f.vendor.is_none(), crate::localization::text("All Vendors")).clicked() {
                f.vendor = None;
                ui.close();
            }
            egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                for v in &chips.vendors {
                    let on = f.vendor.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(v));
                    if ui.radio(on, v).clicked() {
                        f.vendor = Some(v.clone());
                        ui.close();
                    }
                }
            });
        });
        if chip(ui, t, crate::localization::text("Hidden"), f.hidden) {
            f.hidden = !f.hidden;
        }
    });
}

/// "n plugins couldn't be loaded", opening a list of each one's path and reason.
fn failures_line(ui: &mut Ui, t: &Tokens, failures: &[(String, String)]) {
    if failures.is_empty() {
        return;
    }
    let text = crate::localized_format!("{count} plugins couldn't be loaded by the scan", count = failures.len());
    let link = ui.link(egui::RichText::new(text).font(regular(11.0)));
    egui::Popup::from_toggle_button_response(&link).show(|ui| {
        egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
            for (path, reason) in failures {
                ui.label(egui::RichText::new(format!("{path}: {reason}")).color(t.text));
            }
        });
    });
}

#[derive(Clone, Copy)]
enum CardAction {
    Highlight,
    Move(isize),
    Insert,
    OpenEditor,
    Favorite,
    Hide,
}

/// One frame's grid: the cards in rows, only the rows in view built.
struct Grid<'a> {
    rows: &'a [Row],
    large: bool,
    highlighted_at: Option<usize>,
    /// The card focus goes to this frame.
    pending_at: Option<usize>,
    on_track: &'a [(usize, String)],
    hidden_listed: bool,
}

struct GridOut {
    action: Option<(usize, CardAction)>,
    focused: Option<String>,
    pending_unseen: bool,
    columns: usize,
}

impl Grid<'_> {
    fn show(&self, ui: &mut Ui, t: &Tokens, height: f32) -> GridOut {
        let size = card_size(self.large);
        let width = ui.available_width();
        let columns = (((width + GAP) / (size.x + GAP)).floor() as usize).max(1);
        let lines = self.rows.len().div_ceil(columns);
        // The width left after the columns is shared out between them.
        let spare = (width - columns as f32 * size.x - (columns as f32 - 1.0) * GAP).max(0.0) / columns as f32;
        let style = CardStyle::new(t);
        let mut out = GridOut { action: None, focused: None, pending_unseen: false, columns };
        let builder = egui::UiBuilder::new().id_salt("soundcraft-plugin-browser-list").sense(Sense::hover());
        let list = ui.scope_builder(builder, |ui| {
            ui.spacing_mut().item_spacing = vec2(GAP + spare, GAP);
            egui::ScrollArea::vertical().auto_shrink([false, false]).max_height(height).show_rows(ui, size.y, lines, |ui, range| {
                // The grid's one Tab stop: the highlighted card when it is wholly in view, else the first card that is.
                // `show_rows` lays out a row or so past each edge, so being in `range` isn't enough.
                let line_top = |line: usize| ui.max_rect().top() + (line as f32 - range.start as f32) * (size.y + GAP);
                let clip = ui.clip_rect();
                let in_view = |i: &usize| {
                    let top = line_top(i / columns);
                    top >= clip.top() - 0.5 && top + size.y <= clip.bottom() + 0.5
                };
                let cards = range.start * columns..(range.end * columns).min(self.rows.len());
                let stop = self.highlighted_at.filter(|i| cards.contains(i) && in_view(i)).or_else(|| cards.clone().find(in_view)).unwrap_or(cards.start);
                if let Some(at) = self.pending_at.filter(|i| !cards.contains(i)) {
                    // Focus is going to a card out of view: bring it into view and focus it next frame.
                    ui.scroll_to_rect(Rect::from_min_size(pos2(ui.max_rect().left(), line_top(at / columns)), vec2(1.0, size.y)), None);
                    out.pending_unseen = true;
                }
                for line in range {
                    ui.horizontal(|ui| {
                        ui.add_space(spare / 2.0);
                        for i in (line * columns..(line + 1) * columns).filter(|i| *i < self.rows.len()) {
                            let row = &self.rows[i];
                            let state = CardState {
                                is_stop: i == stop,
                                highlighted: self.highlighted_at == Some(i),
                                take_focus: self.pending_at == Some(i),
                                on_track: self.on_track.iter().any(|(_, p)| *p == row.id),
                                hidden_listed: self.hidden_listed,
                            };
                            if let Some(a) = card(ui, &style, row, self.large, state, columns) {
                                out.action = Some((i, a));
                            }
                            if ui.memory(|m| m.has_focus(row_id(&row.id))) {
                                out.focused = Some(row.id.clone());
                            }
                        }
                    });
                }
            });
        });
        list.response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ListBox, true, crate::localization::text("Plugins")));
        out
    }
}

/// The colours cards are drawn in, worked out once a frame.
struct CardStyle {
    accent: Color32,
    text: Color32,
    dim: Color32,
    border: Color32,
    tile: Color32,
    badge: Color32,
}

impl CardStyle {
    fn new(t: &Tokens) -> Self {
        Self {
            accent: t.accent,
            text: t.text,
            dim: t.text_dim,
            border: t.border,
            tile: t.panel_bg2,
            badge: t.window_bg.gamma_multiply(0.85),
        }
    }

    /// A tile's fill: a strong hue per category, so a category reads at a glance, set a little into the theme's
    /// panel colour so it sits in either theme.
    fn tint(&self, category: &str) -> Color32 {
        let i = CATEGORIES.iter().position(|c| *c == category).unwrap_or(CATEGORIES.len() - 1);
        let hue = (i as f32 * 0.137 + 0.58).fract();
        let colour: Color32 = egui::ecolor::Hsva::new(hue, 0.7, 0.72, 1.0).into();
        self.tile.lerp_to_gamma(colour, 0.8)
    }
}

#[derive(Clone, Copy)]
struct CardState {
    is_stop: bool,
    highlighted: bool,
    take_focus: bool,
    on_track: bool,
    hidden_listed: bool,
}

/// Text cut to `rows` lines of `width`, with an ellipsis.
fn fitted(ui: &Ui, text: &str, font: egui::FontId, colour: Color32, width: f32, rows: usize, centred: bool) -> Arc<egui::Galley> {
    let mut job = LayoutJob::simple(text.to_string(), font, colour, width);
    job.wrap = TextWrapping { max_width: width, max_rows: rows, break_anywhere: rows == 1, overflow_character: Some('…') };
    if centred {
        job.halign = egui::Align::Center;
    }
    ui.painter().layout_job(job)
}

/// One card: the tinted tile with the name and vendor, the format badge, the star, and the name and vendor underneath.
/// The card is focusable only when it is the grid's Tab stop; keys act on the card that has focus.
fn card(ui: &mut Ui, c: &CardStyle, row: &Row, large: bool, s: CardState, columns: usize) -> Option<CardAction> {
    let mut action = None;
    let (rect, _) = ui.allocate_exact_size(card_size(large), Sense::hover());
    let sense = if s.is_stop { Sense::click() } else { Sense::CLICK };
    let resp = ui.interact(rect, row_id(&row.id), sense);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ListBoxOption, true, &row.spoken));
    // A list option is selected or not; egui's `WidgetInfo::selected` would say toggled instead.
    ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.clear_toggled();
        node.set_selected(s.highlighted);
    });
    if s.take_focus {
        resp.request_focus();
    }
    // However focus arrived (arrow keys, Tab, a click), the card it is on is brought into view.
    if s.take_focus || resp.gained_focus() {
        resp.scroll_to_me(None);
    }
    let picture = Rect::from_min_size(rect.min, picture_size(large));
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(picture, 4.0, c.tint(&row.category));
        // The category, named on its colour, so the colour is never the only cue.
        let category = p.layout_no_wrap(crate::localization::text(category_label(&row.category)).to_string(), bold(9.5), c.text);
        let cr = Rect::from_min_size(picture.min + vec2(5.0, 5.0), category.size() + vec2(8.0, 4.0));
        p.rect_filled(cr, 3.0, c.badge);
        p.galley(cr.min + vec2(4.0, 2.0), category, c.text);
        let edge = if s.highlighted || resp.hovered() { c.accent } else { c.border };
        p.rect_stroke(picture, 4.0, egui::Stroke::new(1.0, edge), egui::StrokeKind::Inside);
        if s.highlighted {
            p.rect_stroke(picture.expand(2.0), 5.0, egui::Stroke::new(2.0, c.accent), egui::StrokeKind::Outside);
        }
        if resp.has_focus() {
            p.rect_stroke(picture.shrink(3.0), 3.0, egui::Stroke::new(1.5, c.text), egui::StrokeKind::Inside);
        }
        // The format badge, bottom left of the picture.
        let badge = p.layout_no_wrap(crate::localization::text(badge_label(&row.format)).to_string(), bold(9.0), c.text);
        let br = Rect::from_min_size(pos2(picture.min.x + 5.0, picture.max.y - badge.size().y - 9.0), badge.size() + vec2(8.0, 4.0));
        p.rect_filled(br, 3.0, c.badge);
        p.galley(br.min + vec2(4.0, 2.0), badge, c.text);
        if s.hidden_listed && row.hidden {
            let mark = p.layout_no_wrap(crate::localization::text("Hidden").to_string(), bold(9.0), c.text);
            let mr = Rect::from_min_size(pos2(picture.max.x - mark.size().x - 13.0, picture.max.y - mark.size().y - 9.0), mark.size() + vec2(8.0, 4.0));
            p.rect_filled(mr, 3.0, c.badge);
            p.galley(mr.min + vec2(4.0, 2.0), mark, c.text);
        }
        // The name and vendor under the picture.
        let w = rect.width();
        let name_colour = c.text;
        let name = fitted(ui, &row.name, bold(11.5), name_colour, w, 1, false);
        let vendor = fitted(ui, &row.vendor, regular(10.5), c.dim, w, 1, false);
        let y = picture.max.y + 3.0;
        let name_h = name.size().y;
        p.galley(pos2(rect.min.x, y), name, name_colour);
        p.galley(pos2(rect.min.x, y + name_h + 1.0), vendor, c.dim);
    }

    // The star, over the card (after it, so it takes its own clicks). A pointer convenience: F does the same from the
    // keyboard, and the card's name says the mark.
    let star_rect = Rect::from_min_size(pos2(picture.max.x - 24.0, picture.min.y + 3.0), vec2(21.0, 21.0));
    let star = ui.interact(star_rect, row_id(&row.id).with("star"), Sense::CLICK);
    let star_label = crate::localized_format!("Favorite {plugin}", plugin = row.name);
    star.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, row.favorite, &star_label));
    if ui.is_rect_visible(star_rect) && (row.favorite || resp.hovered() || star.hovered() || s.highlighted) {
        let colour = if row.favorite { c.accent } else { c.text };
        ui.painter().text(star_rect.center(), egui::Align2::CENTER_CENTER, if row.favorite { "★" } else { "☆" }, regular(15.0), colour);
    }
    if star.clicked() {
        action = Some(CardAction::Favorite);
    }

    let step = columns as isize;
    if resp.double_clicked() {
        action = Some(CardAction::Insert);
    } else if resp.has_focus() {
        let keys = ui.input(|i| {
            [Key::ArrowRight, Key::ArrowLeft, Key::ArrowDown, Key::ArrowUp, Key::Enter, Key::F, Key::H].map(|k| i.key_pressed(k))
        });
        action = match keys {
            [true, ..] => Some(CardAction::Move(1)),
            [_, true, ..] => Some(CardAction::Move(-1)),
            [_, _, true, ..] => Some(CardAction::Move(step)),
            [_, _, _, true, ..] => Some(CardAction::Move(-step)),
            [.., true, _, _] => Some(CardAction::Insert),
            [.., true, _] => Some(CardAction::Favorite),
            [.., true] => Some(CardAction::Hide),
            _ => action,
        };
    }
    if action.is_none() && resp.clicked() {
        action = Some(CardAction::Highlight);
    }
    let resp = resp.on_hover_text(&row.details);
    resp.context_menu(|ui| {
        if ui.button(crate::localization::text("Insert on Selected Track")).clicked() {
            action = Some(CardAction::Insert);
        }
        if s.on_track && ui.button(crate::localization::text("Open Editor")).clicked() {
            action = Some(CardAction::OpenEditor);
        }
        let fav = if row.favorite { "Remove from Favorites" } else { "Add to Favorites" };
        if ui.button(crate::localization::text(fav)).clicked() {
            action = Some(CardAction::Favorite);
        }
        let hide = if row.hidden { "Show Plugin" } else { "Hide Plugin" };
        if ui.button(crate::localization::text(hide)).clicked() {
            action = Some(CardAction::Hide);
        }
    });
    action
}

#[cfg(test)]
mod tests {
    use super::Filters;
    use serde_json::json;

    #[test]
    fn card_text_and_marks_stay_readable_in_both_themes() {
        for dark in [true, false] {
            let t = if dark { crate::theme::Tokens::DARK } else { crate::theme::Tokens::LIGHT };
            let style = super::CardStyle::new(&t);
            for category in super::CATEGORIES {
                let tile = style.tint(category);
                assert!(contrast(t.text, tile) >= 4.5, "dark {dark}: {category} tile text {:.2}", contrast(t.text, tile));
            }
            // The highlight outline and the focus ring are control colours: 3:1 against what they sit on.
            assert!(contrast(t.accent, t.panel_bg) >= 3.0, "dark {dark}: outline {:.2}", contrast(t.accent, t.panel_bg));
        }
    }

    fn contrast(a: egui::Color32, b: egui::Color32) -> f32 {
        let l = |c: egui::Color32| {
            let lin = |v: u8| {
                let v = f32::from(v) / 255.0;
                if v <= 0.040_45 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
        };
        let (x, y) = (l(a), l(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    #[test]
    fn filters_become_list_parameters_and_empty_ones_are_left_out() {
        assert_eq!(Filters::default().params(), json!({}), "no filter lists everything");
        let f = Filters {
            search: "  reverb ".into(),
            kind: Some("effect".into()),
            category: Some("reverb".into()),
            vendor: Some("SoundCraft".into()),
            favorites: true,
            recent: true,
            hidden: true,
        };
        assert_eq!(
            f.params(),
            json!({"search": "reverb", "kind": "effect", "category": "reverb", "vendor": "SoundCraft", "favorites": true, "recent": true, "hidden": true})
        );
        let blank = Filters { search: "   ".into(), ..Filters::default() };
        assert_eq!(blank.params(), json!({}), "a blank search doesn't narrow the list");
    }
}
