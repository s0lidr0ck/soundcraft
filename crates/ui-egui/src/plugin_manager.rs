//! The Plugin Manager: looking after the plugins installed, not using them in a session. Formats are switched on and
//! off, folders added to the scan, scans run (new files only, everything, or one plugin's file), and every plugin is
//! listed in a sortable table with its status and a Hide tick, with the files the scans couldn't load underneath.
//!
//! Everything here goes through `plugins.*` commands (`plugins.list`, `plugins.settings`, `plugins.set_format`,
//! `plugins.add_folder`, `plugins.remove_folder`, `plugins.scan`, `plugins.set_hidden`, `plugins.mark_seen`), so the
//! CLI and an agent can do the same. The list is read when the window opens, when the search changes and after a
//! change, never every frame.

use crate::SoundApp;
use crate::theme::{Tokens, bold, regular};
use egui::{Ui, vec2};
use serde_json::{Value, json};
use std::sync::Arc;

/// One plugin as `plugins.list` gave it.
#[derive(Debug, Clone, PartialEq)]
struct Row {
    id: String,
    name: String,
    vendor: String,
    format: String,
    category: String,
    version: String,
    /// `new`, `scanned` or `disabled`.
    status: String,
    hidden: bool,
    /// The plugin's file, for a one-plugin scan; none for built-in plugins and Audio Units.
    path: Option<String>,
    /// Lower-cased name, maker and category, for the search.
    haystack: String,
}

impl Row {
    fn from_value(v: &Value) -> Option<Self> {
        let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
        let id = v["id"].as_str()?.to_string();
        let (name, vendor, category) = (s("name"), s("vendor"), s("category"));
        let haystack = format!("{name}\n{vendor}\n{}", category_label(&category)).to_lowercase();
        Some(Self {
            id,
            name,
            vendor,
            format: s("format"),
            category,
            version: s("version"),
            status: s("status"),
            hidden: v["hidden"] == true,
            path: v["path"].as_str().map(str::to_string),
            haystack,
        })
    }
}

/// A table column, for sorting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Column {
    Format,
    Maker,
    Name,
    Category,
    Version,
    /// New plugins first, by default.
    #[default]
    Status,
}

impl Column {
    const ALL: [Self; 6] = [Self::Format, Self::Maker, Self::Name, Self::Category, Self::Version, Self::Status];

    fn label(self) -> &'static str {
        match self {
            Self::Format => "Format",
            Self::Maker => "Maker",
            Self::Name => "Name",
            Self::Category => "Category",
            Self::Version => "Version",
            Self::Status => "Status",
        }
    }

    fn key(self, r: &Row) -> String {
        match self {
            Self::Format => format_label(&r.format).to_string(),
            Self::Maker => r.vendor.to_lowercase(),
            Self::Name => r.name.to_lowercase(),
            Self::Category => category_label(&r.category).to_string(),
            Self::Version => r.version.clone(),
            Self::Status => r.status.clone(),
        }
    }
}

/// One format's switch and folders, as `plugins.settings` gave them.
#[derive(Debug, Clone, PartialEq)]
struct FormatSettings {
    format: String,
    on: bool,
    standard: Vec<String>,
    folders: Vec<String>,
}

/// The window's state. Not saved.
#[derive(Debug, Clone, Default)]
pub struct PluginManager {
    /// The search over the table.
    pub search: String,
    pub sort: Column,
    pub descending: bool,
    rows: Arc<Vec<Row>>,
    /// Every plugin known, hidden and switched-off ones too.
    total: usize,
    formats: Arc<Vec<FormatSettings>>,
    failures: Arc<Vec<(String, String, String)>>,
    /// Plugins that were new when the window opened: they keep the marker while it stays open, though they are
    /// marked seen.
    new_here: std::collections::BTreeSet<String>,
    stale: bool,
    /// Mark the new plugins seen after the next read.
    opening: bool,
    saved: bool,
    /// The folder typed to add, and its format.
    folder: String,
    folder_format: String,
    /// The last result or warning, shown in the window's live region.
    pub note: String,
    reads: u64,
}

impl PluginManager {
    /// The window was opened: read everything afresh.
    pub fn opened(&mut self) {
        self.stale = true;
        self.opening = true;
        self.new_here.clear();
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
    egui::Id::unique("soundcraft-plugin-manager-search")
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

fn status_label(status: &str) -> &'static str {
    match status {
        "new" => "New",
        "disabled" => "Format off",
        _ => "Scanned",
    }
}

/// Run a command and put any warning the engine queued meanwhile in the status line and the window.
fn run_noted(app: &mut SoundApp, id: &str, params: Value) -> Result<Value, String> {
    let before = app.engine.messages_total();
    let r = app.run(id, params);
    let warnings: Vec<String> = app.engine.messages_since(before).to_vec();
    if let Some(last) = warnings.last() {
        app.ui.status.clone_from(last);
        app.plugin_manager.note = warnings.join(" ");
    }
    if let Err(e) = &r {
        app.plugin_manager.note = crate::localization::error_text(e);
    }
    r
}

/// Read the list and the settings when something changed.
fn refresh(app: &mut SoundApp) {
    if !app.plugin_manager.stale {
        return;
    }
    app.plugin_manager.stale = false;
    app.plugin_manager.reads += 1;
    if let Ok(v) = run_noted(app, "plugins.list", json!({"all": true})) {
        let m = &mut app.plugin_manager;
        m.rows = Arc::new(v["plugins"].as_array().map(|a| a.iter().filter_map(Row::from_value).collect()).unwrap_or_default());
        m.total = v["total"].as_u64().unwrap_or_default() as usize;
        m.saved = v["saved"] == true;
        m.failures = Arc::new(
            v["failures"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|f| {
                            let s = |k: &str| f[k].as_str().unwrap_or_default().to_string();
                            (s("format"), s("path"), s("reason"))
                        })
                        .collect()
                })
                .unwrap_or_default(),
        );
    }
    if let Ok(v) = run_noted(app, "plugins.settings", json!({})) {
        let strings = |v: &Value| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        app.plugin_manager.formats = Arc::new(
            v["formats"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|f| FormatSettings {
                            format: f["format"].as_str().unwrap_or_default().to_string(),
                            on: f["on"] == true,
                            standard: strings(&f["standard"]),
                            folders: strings(&f["folders"]),
                        })
                        .collect()
                })
                .unwrap_or_default(),
        );
    }
    let m = &mut app.plugin_manager;
    m.new_here.extend(m.rows.iter().filter(|r| r.status == "new").map(|r| r.id.clone()));
    if std::mem::take(&mut m.opening) && !m.new_here.is_empty() {
        // Shown once: the marker stays while the window is open and is gone next time.
        let ids: Vec<String> = m.new_here.iter().cloned().collect();
        let _ = run_noted(app, "plugins.mark_seen", json!({"plugins": ids}));
    }
}

/// The window's contents.
pub(crate) fn show(app: &mut SoundApp, ui: &mut Ui) {
    egui::Frame::NONE.inner_margin(egui::Margin::symmetric(8, 6)).show(ui, |ui| body(app, ui));
}

/// What the window asked for this frame, done once it is drawn.
enum Ask {
    Format(String, bool),
    AddFolder(String, String),
    RemoveFolder(String, String),
    Scan(Value),
    Hide(String, bool),
    Sort(Column),
}

fn body(app: &mut SoundApp, ui: &mut Ui) {
    refresh(app);
    let t = Tokens::current();
    let mut asks: Vec<Ask> = Vec::new();
    let dim = |text: &str| egui::RichText::new(crate::localization::text(text)).color(t.text_dim).font(regular(11.0));
    ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
    let formats = Arc::clone(&app.plugin_manager.formats);

    // Formats and scanning.
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(crate::localization::text("Formats")).font(bold(12.0)).color(t.text));
        for f in formats.iter().filter(|f| f.format != "au" || cfg!(target_os = "macos")) {
            let mut on = f.on;
            if crate::widgets::checkbox(ui, &mut on, crate::localization::text(format_label(&f.format))).changed() {
                asks.push(Ask::Format(f.format.clone(), on));
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if SCAN_AVAILABLE {
                if ui
                    .button(crate::localization::text("Rescan All"))
                    .on_hover_text(crate::localization::text("Read every plugin file again"))
                    .clicked()
                {
                    asks.push(Ask::Scan(json!({"mode": "all"})));
                }
                if ui
                    .button(crate::localization::text("Scan for New Plugins"))
                    .on_hover_text(crate::localization::text("Read only plugin files that are new or changed"))
                    .clicked()
                {
                    asks.push(Ask::Scan(json!({"mode": "new"})));
                }
            }
        });
    });
    if !SCAN_AVAILABLE {
        ui.label(dim(SCAN_UNAVAILABLE));
    }

    // Folders: the standard ones, then those the user added, per format.
    egui::CollapsingHeader::new(crate::localization::text("Folders")).id_salt("soundcraft-plugin-manager-folders").default_open(false).show(
        ui,
        |ui| {
            for f in formats.iter().filter(|f| matches!(f.format.as_str(), "clap" | "vst3")) {
                ui.label(egui::RichText::new(crate::localization::text(format_label(&f.format))).font(bold(11.5)).color(t.text));
                for path in &f.standard {
                    ui.label(egui::RichText::new(crate::localized_format!("{path} (standard)", path = path)).color(t.text_dim).font(regular(11.0)));
                }
                for path in &f.folders {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(path).color(t.text).font(regular(11.0)));
                        let remove = crate::localized_format!("Remove {path}", path = path);
                        if ui.small_button(crate::localization::text("Remove")).on_hover_text(&remove).clicked() {
                            asks.push(Ask::RemoveFolder(f.format.clone(), path.clone()));
                        }
                    });
                }
            }
            ui.horizontal(|ui| {
                let m = &mut app.plugin_manager;
                if m.folder_format.is_empty() {
                    m.folder_format = "vst3".into();
                }
                egui::ComboBox::from_id_salt("soundcraft-plugin-manager-folder-format")
                    .selected_text(crate::localization::text(format_label(&m.folder_format)))
                    .show_ui(ui, |ui| {
                        for f in ["clap", "vst3"] {
                            ui.selectable_value(&mut m.folder_format, f.to_string(), crate::localization::text(format_label(f)));
                        }
                    });
                let field = egui::TextEdit::singleline(&mut m.folder).hint_text(crate::localization::text("Folder to scan")).desired_width(260.0);
                crate::widgets::named_text_field(ui.add(field), crate::localization::text("Folder to scan"));
                if ui.add_enabled(!m.folder.trim().is_empty(), egui::Button::new(crate::localization::text("Add Folder"))).clicked() {
                    asks.push(Ask::AddFolder(m.folder_format.clone(), m.folder.trim().to_string()));
                }
            });
        },
    );

    // Search and count.
    let rows = Arc::clone(&app.plugin_manager.rows);
    let needle = app.plugin_manager.search.trim().to_lowercase();
    let mut shown: Vec<&Row> = rows.iter().filter(|r| needle.is_empty() || r.haystack.contains(&needle)).collect();
    let (sort, descending) = (app.plugin_manager.sort, app.plugin_manager.descending);
    shown.sort_by_cached_key(|r| (sort.key(r), r.name.to_lowercase(), r.id.clone()));
    if descending {
        shown.reverse();
    }
    ui.horizontal(|ui| {
        let field = egui::TextEdit::singleline(&mut app.plugin_manager.search)
            .id(search_id())
            .hint_text(crate::localization::text("Search name, maker or category"))
            .desired_width((ui.available_width() - 150.0).max(120.0));
        crate::widgets::named_text_field(ui.add(field), crate::localization::text("Search plugins"));
        let count = crate::localized_format!("{shown} of {total} plugins", shown = shown.len(), total = app.plugin_manager.total);
        ui.label(egui::RichText::new(count).color(t.text_dim).font(regular(11.0)));
    });

    // The live region: results and warnings are read out when they change.
    let note = ui.label(egui::RichText::new(app.plugin_manager.note.as_str()).color(t.text_dim).font(regular(11.0)));
    ui.ctx().accesskit_node_builder(note.id, |node| node.set_live(egui::accesskit::Live::Polite));
    if !app.plugin_manager.saved {
        ui.label(dim("Plugin settings are kept for this run only."));
    }

    let failures = Arc::clone(&app.plugin_manager.failures);
    // The header row and the failures line stay in the window under the table's scrolled rows.
    let footer = if failures.is_empty() { 34.0 } else { 64.0 };
    let new_here = app.plugin_manager.new_here.clone();
    let height = (ui.available_height() - footer).max(80.0);
    table(ui, &t, &TableView { shown: &shown, new_here: &new_here, sort, descending }, height, &mut asks);
    failures_list(ui, &t, &failures);

    for ask in asks {
        act(app, ask);
    }
}

/// The sortable table: a header of sort buttons, then one row per plugin, only the rows in view built.
struct TableView<'a> {
    shown: &'a [&'a Row],
    new_here: &'a std::collections::BTreeSet<String>,
    sort: Column,
    descending: bool,
}

fn table(ui: &mut Ui, t: &Tokens, view: &TableView<'_>, height: f32, asks: &mut Vec<Ask>) {
    let TableView { shown, new_here, sort, descending } = *view;
    let widths = [64.0, 110.0, 0.0, 84.0, 64.0, 84.0, 40.0, 64.0];
    let builder = egui_extras::TableBuilder::new(ui)
        .id_salt("soundcraft-plugin-manager-table")
        .striped(true)
        .auto_shrink([false, false])
        .max_scroll_height(height)
        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
        .columns(egui_extras::Column::exact(widths[0]), 1)
        .column(egui_extras::Column::initial(widths[1]).resizable(true).clip(true))
        .column(egui_extras::Column::remainder().at_least(140.0).clip(true))
        .columns(egui_extras::Column::exact(widths[3]), 1)
        .columns(egui_extras::Column::exact(widths[4]), 1)
        .columns(egui_extras::Column::exact(widths[5]), 1)
        .columns(egui_extras::Column::exact(widths[6]), 1)
        .columns(egui_extras::Column::exact(widths[7]), 1);
    builder
        .header(24.0, |mut header| {
            for c in Column::ALL {
                header.col(|ui| {
                    let arrow = match (c == sort, descending) {
                        (true, false) => " ▲",
                        (true, true) => " ▼",
                        _ => "",
                    };
                    let label = format!("{}{arrow}", crate::localization::text(c.label()));
                    let resp = ui.add(egui::Button::new(egui::RichText::new(label).font(bold(11.5)).color(t.text)).frame(false));
                    let spoken = if c == sort {
                        let order = if descending { "sorted descending" } else { "sorted ascending" };
                        crate::localized_format!(
                            "{column}, {order}",
                            column = crate::localization::text(c.label()),
                            order = crate::localization::text(order)
                        )
                    } else {
                        crate::localized_format!("Sort by {column}", column = crate::localization::text(c.label()))
                    };
                    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &spoken));
                    if resp.clicked() {
                        asks.push(Ask::Sort(c));
                    }
                });
            }
            header.col(|ui| {
                ui.label(egui::RichText::new(crate::localization::text("Hide")).font(bold(11.5)).color(t.text));
            });
            header.col(|_| {});
        })
        .body(|body| {
            body.rows(22.0, shown.len(), |mut row| {
                let r = shown[row.index()];
                let text = |s: &str| egui::RichText::new(s).font(regular(11.5)).color(t.text);
                row.col(|ui| {
                    ui.label(text(crate::localization::text(format_label(&r.format))));
                });
                row.col(|ui| {
                    ui.label(text(&r.vendor));
                });
                row.col(|ui| {
                    ui.label(egui::RichText::new(&r.name).font(bold(11.5)).color(t.text));
                    if new_here.contains(&r.id) {
                        let badge = ui.label(
                            egui::RichText::new(crate::localization::text("NEW")).font(bold(9.5)).color(t.text_dark).background_color(t.accent),
                        );
                        badge.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, crate::localization::text("new")));
                    }
                });
                row.col(|ui| {
                    ui.label(text(crate::localization::text(category_label(&r.category))));
                });
                row.col(|ui| {
                    ui.label(text(&r.version));
                });
                row.col(|ui| {
                    let status = if new_here.contains(&r.id) && r.status != "disabled" { "new" } else { r.status.as_str() };
                    let colour = if status == "disabled" { t.text_dim } else { t.text };
                    ui.label(egui::RichText::new(crate::localization::text(status_label(status))).font(regular(11.5)).color(colour));
                });
                row.col(|ui| {
                    let mut hidden = r.hidden;
                    let name = crate::localized_format!("Hide {plugin}", plugin = r.name);
                    let resp = ui.checkbox(&mut hidden, "");
                    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, hidden, &name));
                    if resp.changed() {
                        asks.push(Ask::Hide(r.id.clone(), hidden));
                    }
                });
                row.col(|ui| {
                    if SCAN_AVAILABLE && r.path.is_some() {
                        let name = crate::localized_format!("Rescan {plugin}", plugin = r.name);
                        let resp = ui.small_button(crate::localization::text("Rescan"));
                        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &name));
                        if resp.clicked() {
                            asks.push(Ask::Scan(json!({"plugin": r.id})));
                        }
                    }
                });
            });
        });
}

/// The files the scans couldn't load, with each one's path and reason.
fn failures_list(ui: &mut Ui, t: &Tokens, failures: &[(String, String, String)]) {
    if failures.is_empty() {
        return;
    }
    let title = crate::localized_format!("Plugin files the scans couldn't load: {count}", count = failures.len());
    egui::CollapsingHeader::new(title).id_salt("soundcraft-plugin-manager-failures").show(ui, |ui| {
        egui::ScrollArea::vertical().max_height(160.0).show(ui, |ui| {
            for (format, path, reason) in failures {
                ui.label(
                    egui::RichText::new(format!("{} · {path}: {reason}", crate::localization::text(format_label(format))))
                        .color(t.text)
                        .font(regular(11.0)),
                );
            }
        });
    });
}

fn act(app: &mut SoundApp, ask: Ask) {
    let m = &mut app.plugin_manager;
    if !matches!(ask, Ask::Sort(_)) {
        m.note.clear();
    }
    let result = match ask {
        Ask::Sort(c) => {
            if m.sort == c {
                m.descending = !m.descending;
            } else {
                (m.sort, m.descending) = (c, false);
            }
            return;
        }
        Ask::Format(format, on) => run_noted(app, "plugins.set_format", json!({"format": format, "on": on})).map(|v| {
            let state = if v["on"] == true { "on" } else { "off" };
            crate::localized_format!(
                "{format} switched {state}",
                format = crate::localization::text(format_label(&format)),
                state = crate::localization::text(state)
            )
        }),
        Ask::AddFolder(format, path) => run_noted(app, "plugins.add_folder", json!({"format": format, "path": path})).map(|_| {
            app.plugin_manager.folder.clear();
            crate::localized_format!("{path} added", path = path)
        }),
        Ask::RemoveFolder(format, path) => run_noted(app, "plugins.remove_folder", json!({"format": format, "path": path}))
            .map(|_| crate::localized_format!("{path} removed", path = path)),
        Ask::Scan(params) => run_noted(app, "plugins.scan", params).map(|v| {
            let (n, failed) = (v["scanned"].as_u64().unwrap_or_default(), v["failures"].as_u64().unwrap_or_default());
            crate::localized_format!("Scan finished: {count} plugins, {failed} files couldn't be loaded", count = n, failed = failed)
        }),
        Ask::Hide(plugin, hidden) => run_noted(app, "plugins.set_hidden", json!({"plugin": plugin, "value": hidden})).map(|v| {
            let name = app.plugin_manager.rows.iter().find(|r| r.id == plugin).map_or(plugin.clone(), |r| r.name.clone());
            if v["hidden"] == true {
                crate::localized_format!("{plugin} hidden", plugin = name)
            } else {
                crate::localized_format!("{plugin} shown", plugin = name)
            }
        }),
    };
    if let Ok(done) = result {
        // A warning the engine gave (an unsaved change) stays beside the result.
        let m = &mut app.plugin_manager;
        m.note = if m.note.is_empty() || m.note == done { done } else { format!("{done}. {}", m.note) };
    }
    app.plugin_manager.stale = true;
}
