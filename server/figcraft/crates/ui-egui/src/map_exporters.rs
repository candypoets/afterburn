//! UI glue for pluggable map exporter modules (`afterburn-exporters`).
//!
//! Renders any registered [`afterburn_exporters::MapExporter`] inside Afterburn's Export map
//! dialog, runs exports on a background thread with live progress and cancellation, persists
//! module settings in `Prefs::exporter_settings`, and offers one-click link opening when an
//! exporter returns a destination URL (e.g. a Miro board).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use afterburn_exporters::http::CurlHttpClient;
use afterburn_exporters::{
    ExportContext, ExportProgress, ExportResult, ExportScope, ExportTarget, FieldKind, MapExporter, Registry, initial_config, persistable_config,
};
use figcraft_doc::{Document, NodeId};
use serde_json::Value;

use crate::FigApp;

/// Which destination tab is active inside the Export map dialog.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Destination {
    #[default]
    File,
    Module(String),
}

enum WorkerEvent {
    Progress(ExportProgress),
    Done(Result<ExportResult, String>),
}

struct RunningJob {
    module_id: String,
    module_name: String,
    rx: Receiver<WorkerEvent>,
    cancel: Arc<AtomicBool>,
    progress: ExportProgress,
}

/// UI state for pluggable map exporters, owned by [`FigApp`].
pub struct State {
    pub registry: Registry,
    pub destination: Destination,
    pub scope: ExportScope,
    pub values: BTreeMap<String, BTreeMap<String, Value>>,
    reveal_secrets: BTreeMap<String, bool>,
    job: Option<RunningJob>,
    pub outcome: Option<(String, Result<ExportResult, String>)>,
    pub unsaved_prefs: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            registry: Registry::builtin(),
            destination: Destination::File,
            scope: ExportScope::CurrentPage,
            values: BTreeMap::new(),
            reveal_secrets: BTreeMap::new(),
            job: None,
            outcome: None,
            unsaved_prefs: false,
        }
    }
}

impl State {
    pub fn is_busy(&self) -> bool {
        self.job.is_some()
    }

    /// Cancel an in-flight export job, if one is running.
    pub fn cancel_job(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Relaxed);
        }
    }
}

/// Open the Export map dialog on the File tab (PNG / SVG / PDF).
pub fn open_file(app: &mut FigApp) {
    app.map_exporters.destination = Destination::File;
    app.ui.export_preview = true;
}

/// Open the Export map dialog on the File tab for `page` (selecting `page` first if needed).
pub fn open_file_for_page(app: &mut FigApp, page: NodeId) {
    if app.session.page().ok() != Some(page) {
        app.run("page.select", serde_json::json!({ "id": page.0 }));
    }
    open_file(app);
}

/// Copy the requested scope directly to the OS clipboard in native Miro format (`miro-data-v1`).
///
/// Zero login, zero modal dialog, zero network I/O. Shows an instant toast confirming what was
/// copied and how to paste in Miro (`⌘V` on macOS, `Ctrl+V` elsewhere). Returns `true` on success.
pub fn copy_for_miro(app: &mut FigApp, scope: ExportScope, page_override: Option<NodeId>) -> bool {
    let Ok(ds) = app.session.ds() else {
        app.toast("Open a map before copying for Miro.");
        return false;
    };
    let active_page = page_override.unwrap_or(ds.page);
    let selection = if page_override.is_some_and(|p| p != ds.page) { Vec::new() } else { app.session.selection() };
    let effective_scope = if scope == ExportScope::Selection && selection.is_empty() {
        ExportScope::CurrentPage
    } else {
        scope
    };
    let doc = (*ds.doc).clone();
    let target = ExportTarget { doc: doc.clone(), active_page, selection: selection.clone(), scope: effective_scope };

    let payload = match afterburn_exporters::miro_clipboard::build_clipboard_payload(&target) {
        Ok(payload) => payload,
        Err(err) => {
            app.toast(err);
            return false;
        }
    };

    let html_ok = app.services.clipboard_set_html(&payload.html, &payload.plain_text);
    if !html_ok {
        app.services.clipboard_set_text(&payload.plain_text);
        app.toast("Copied plain-text fallback (HTML clipboard is unavailable on this platform).");
        return false;
    }

    let paste_key = match crate::shortcuts::platform() {
        figcraft_engine::keymap::Platform::Mac => "⌘V",
        figcraft_engine::keymap::Platform::Other => "Ctrl+V",
    };
    let toast = miro_copy_toast(&doc, active_page, &selection, effective_scope, &payload, paste_key);
    app.toast(toast);
    true
}

fn miro_copy_toast(
    doc: &Document,
    active_page: NodeId,
    selection: &[NodeId],
    scope: ExportScope,
    payload: &afterburn_exporters::miro_clipboard::MiroClipboardPayload,
    paste_key: &str,
) -> String {
    let items = payload.content_items();
    let item_word = if items == 1 { "item" } else { "items" };
    match scope {
        ExportScope::Selection => {
            if selection.len() == 1
                && let Some(name) = doc.node(selection[0]).map(|n| n.name.trim()).filter(|n| !n.is_empty())
            {
                format!("Copied \"{name}\" for Miro · Paste with {paste_key}")
            } else {
                let count = selection.len().max(items);
                let word = if count == 1 { "card" } else { "cards" };
                format!("Copied {count} {word} for Miro · Paste with {paste_key}")
            }
        }
        ExportScope::CurrentPage => {
            let page_name = doc.node(active_page).map(|n| n.name.trim()).filter(|n| !n.is_empty()).unwrap_or("page");
            format!("Copied \"{page_name}\" for Miro (1 frame · {items} {item_word}) · Paste with {paste_key}")
        }
        ExportScope::WholeMap => {
            let map_name = if doc.name.trim().is_empty() { "map" } else { doc.name.trim() };
            let frame_word = if payload.frames == 1 { "frame" } else { "frames" };
            format!("Copied \"{map_name}\" for Miro ({} {frame_word} · {items} {item_word}) · Paste with {paste_key}", payload.frames)
        }
    }
}

/// Open the Export map dialog directly on exporter module `module_id` (e.g. `"miro"`).
pub fn open_module(app: &mut FigApp, module_id: &str) {
    let selection = app.session.selection();
    app.map_exporters.scope = if selection.is_empty() { ExportScope::CurrentPage } else { ExportScope::Selection };
    app.map_exporters.destination = Destination::Module(module_id.to_string());
    if app.map_exporters.outcome.as_ref().is_some_and(|(id, _)| id != module_id) {
        app.map_exporters.outcome = None;
    }
    hydrate_values(app, module_id);
    app.ui.export_preview = true;
}

/// Switch the Export map dialog destination while it is already open.
pub fn select_destination(app: &mut FigApp, destination: Destination) {
    if let Destination::Module(id) = &destination {
        let selection = app.session.selection();
        if app.map_exporters.destination == Destination::File {
            app.map_exporters.scope = if selection.is_empty() { ExportScope::CurrentPage } else { ExportScope::Selection };
        }
        hydrate_values(app, id);
    }
    app.map_exporters.destination = destination;
}

fn hydrate_values(app: &mut FigApp, module_id: &str) {
    if app.map_exporters.values.contains_key(module_id) {
        return;
    }
    let Some(exporter) = app.map_exporters.registry.get(module_id) else { return };
    let saved = app.session.prefs.exporter_settings.get(module_id);
    let initial = initial_config(exporter.as_ref(), saved);
    app.map_exporters.values.insert(module_id.to_string(), initial);
}

/// Poll any running exporter job on every frame so progress updates and completion toasts arrive
/// even if the user closes the dialog while an export is running.
pub fn poll(app: &mut FigApp, ctx: &egui::Context) {
    let Some(mut job) = app.map_exporters.job.take() else { return };
    let mut finished: Option<Result<ExportResult, String>> = None;
    let mut saw_event = false;

    loop {
        match job.rx.try_recv() {
            Ok(WorkerEvent::Progress(progress)) => {
                job.progress = progress;
                saw_event = true;
            }
            Ok(WorkerEvent::Done(result)) => {
                finished = Some(result);
                saw_event = true;
                break;
            }
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => {
                finished = Some(Err(format!("{} export stopped unexpectedly.", job.module_name)));
                saw_event = true;
                break;
            }
        }
    }

    match finished {
        Some(result) => {
            let toast = match &result {
                Ok(done) => done.summary.clone(),
                Err(err) => format!("{} export failed: {err}", job.module_name),
            };
            app.map_exporters.outcome = Some((job.module_id, result));
            app.toast(toast);
            ctx.request_repaint();
        }
        None => {
            app.map_exporters.job = Some(job);
            if saw_event {
                ctx.request_repaint();
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }
    }
}

/// Render the active exporter module UI inside the Export map dialog. Returns `true` if the user
/// clicked Close/Cancel.
pub fn show_module_body(
    app: &mut FigApp,
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    module_id: &str,
    doc: &Document,
    page: NodeId,
    selection: &[NodeId],
) -> bool {
    let Some(exporter) = app.map_exporters.registry.get(module_id) else {
        ui.label(format!("Exporter module `{module_id}` is not registered."));
        return ui.button("Close").clicked();
    };
    hydrate_values(app, module_id);

    ui.small(exporter.summary());
    ui.add_space(8.0);

    // Zero-login instant clipboard export for Miro (no OAuth or API token required).
    if module_id == "miro" {
        let mc = crate::map_colors::get();
        let mut copy_now = false;
        egui::Frame::NONE
            .fill(mc.soft)
            .stroke(egui::Stroke::new(1.0, mc.border))
            .corner_radius(egui::CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new("Copy for Miro (no login)").strong().color(mc.ink));
                        ui.small("Copies native editable Miro shapes & frames to your clipboard. Paste with ⌘V / Ctrl+V.");
                    });
                });
                ui.add_space(6.0);
                let btn = egui::Button::new(egui::RichText::new("Copy for Miro").color(mc.on_accent).strong()).fill(mc.accent);
                if ui.add(btn).clicked() {
                    copy_now = true;
                }
            });
        if copy_now {
            let scope = app.map_exporters.scope;
            if copy_for_miro(app, scope, None) {
                return true;
            }
        }
        ui.add_space(8.0);
        ui.separator();
        ui.small("Or push directly via Miro REST API v2 (optional):");
        ui.add_space(4.0);
    }

    // Scope picker.
    let supported = exporter.supported_scopes();
    if app.map_exporters.scope == ExportScope::Selection && selection.is_empty() {
        app.map_exporters.scope = ExportScope::CurrentPage;
    }
    let busy = app.map_exporters.is_busy();
    ui.label("Scope");
    ui.add_enabled_ui(!busy, |ui| {
        ui.horizontal(|ui| {
            for &scope in supported {
                let enabled = scope != ExportScope::Selection || !selection.is_empty();
                ui.add_enabled_ui(enabled, |ui| {
                    ui.selectable_value(&mut app.map_exporters.scope, scope, scope.label());
                });
            }
        });
    });

    let scope_note = match app.map_exporters.scope {
        ExportScope::Selection => format!("{} selected item(s) on this page.", selection.len()),
        ExportScope::CurrentPage => {
            let page_name = doc.node(page).map_or("Page", |n| n.name.as_str());
            format!("Page: {page_name}")
        }
        ExportScope::WholeMap => {
            let pages = doc
                .pages
                .iter()
                .filter(|&&id| !doc.is_divider(id) && doc.node(id).is_some_and(|n| n.is_page() && n.visible))
                .count();
            format!("All {pages} visible page(s) in \"{}\" (one frame per page).", doc.name)
        }
    };
    ui.small(scope_note);
    ui.add_space(8.0);

    // Module-declared configuration fields.
    let fields = exporter.fields();
    let values = app.map_exporters.values.entry(module_id.to_string()).or_default();
    let mut changed = false;

    ui.add_enabled_ui(!busy, |ui| {
        for field in &fields {
            match &field.kind {
                FieldKind::Text => {
                    ui.label(field.label);
                    let mut text = values.get(field.key).and_then(Value::as_str).unwrap_or_default().to_string();
                    let edit = egui::TextEdit::singleline(&mut text).desired_width(340.0).hint_text(field.placeholder);
                    if ui.add(edit).changed() {
                        values.insert(field.key.to_string(), Value::String(text));
                        changed = true;
                    }
                    if !field.help.is_empty() {
                        ui.small(field.help);
                    }
                }
                FieldKind::Secret => {
                    ui.label(field.label);
                    let secret_id = format!("{module_id}:{}", field.key);
                    let shown = app.map_exporters.reveal_secrets.get(&secret_id).copied().unwrap_or(false);
                    let mut text = values.get(field.key).and_then(Value::as_str).unwrap_or_default().to_string();
                    let env_present =
                        text.trim().is_empty() && field.env_fallback.is_some_and(|var| std::env::var(var).is_ok_and(|v| !v.trim().is_empty()));
                    ui.horizontal(|ui| {
                        let edit = egui::TextEdit::singleline(&mut text)
                            .password(!shown)
                            .desired_width(284.0)
                            .hint_text(field.placeholder);
                        if ui.add(edit).changed() {
                            values.insert(field.key.to_string(), Value::String(text));
                            changed = true;
                        }
                        if ui.button(if shown { "Hide" } else { "Show" }).clicked() {
                            app.map_exporters.reveal_secrets.insert(secret_id, !shown);
                        }
                    });
                    if env_present && let Some(var) = field.env_fallback {
                        ui.small(format!("Using {var} from your environment."));
                    } else if !field.help.is_empty() {
                        ui.small(field.help);
                    }
                }
                FieldKind::Boolean => {
                    let mut on = values.get(field.key).and_then(Value::as_bool).unwrap_or_else(|| field.default.as_bool().unwrap_or(false));
                    if ui.checkbox(&mut on, field.label).changed() {
                        values.insert(field.key.to_string(), Value::Bool(on));
                        changed = true;
                    }
                    if !field.help.is_empty() {
                        ui.small(field.help);
                    }
                }
                FieldKind::Select(options) => {
                    ui.label(field.label);
                    let current = values
                        .get(field.key)
                        .and_then(Value::as_str)
                        .or_else(|| field.default.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let mut next = current.clone();
                    egui::ComboBox::from_id_salt(("map_exporter_select", module_id, field.key))
                        .selected_text(&current)
                        .show_ui(ui, |ui| {
                            for opt in options {
                                ui.selectable_value(&mut next, opt.clone(), opt);
                            }
                        });
                    if next != current {
                        values.insert(field.key.to_string(), Value::String(next));
                        changed = true;
                    }
                    if !field.help.is_empty() {
                        ui.small(field.help);
                    }
                }
            }
            ui.add_space(6.0);
        }
    });

    if changed {
        persist_module_settings(app, exporter.as_ref());
    }

    // Running job progress bar.
    if let Some(job) = &app.map_exporters.job
        && job.module_id == module_id
    {
        ui.add_space(4.0);
        let progress = &job.progress;
        ui.add(egui::ProgressBar::new(progress.fraction()).text(progress.phase.as_str()).desired_width(340.0));
        ui.add_space(6.0);
    }

    // Outcome (success card with Open / Copy link, or error message).
    let mut open_url: Option<String> = None;
    let mut copy_url: Option<String> = None;
    if let Some((out_id, outcome)) = &app.map_exporters.outcome
        && out_id == module_id
    {
        ui.add_space(4.0);
        match outcome {
            Ok(done) => {
                ui.colored_label(egui::Color32::from_rgb(0x2A, 0x8F, 0x5B), &done.summary);
                for warning in &done.warnings {
                    ui.small(format!("Note: {warning}"));
                }
                if let Some(url) = &done.url {
                    ui.horizontal(|ui| {
                        if ui.button(format!("Open in {}", exporter.name())).clicked() {
                            open_url = Some(url.clone());
                        }
                        if ui.button("Copy link").clicked() {
                            copy_url = Some(url.clone());
                        }
                    });
                }
            }
            Err(err) => {
                ui.colored_label(egui::Color32::from_rgb(0xC9, 0x3B, 0x2B), err);
            }
        }
        ui.add_space(6.0);
    }

    if let Some(url) = open_url {
        app.services.open_url(&url);
    }
    if let Some(url) = copy_url {
        app.services.clipboard_set_text(&url);
        app.toast("Copied board link.");
    }

    // Action buttons.
    let mut close = false;
    let mut start = false;
    let mut cancel_job = false;
    ui.horizontal(|ui| {
        if busy {
            cancel_job = ui.button("Cancel export").clicked();
            close = ui.button("Hide").clicked();
        } else {
            close = ui.button("Close").clicked();
            start = ui.button(format!("Export to {}…", exporter.name())).clicked();
        }
    });

    if cancel_job {
        app.map_exporters.cancel_job();
    }
    if start {
        start_export(app, ctx, exporter, doc.clone(), page, selection.to_vec());
    }
    close
}

fn persist_module_settings(app: &mut FigApp, exporter: &dyn MapExporter) {
    let Some(values) = app.map_exporters.values.get(exporter.id()) else { return };
    let saved = persistable_config(exporter, values);
    if saved.is_empty() {
        app.session.prefs.exporter_settings.remove(exporter.id());
    } else {
        app.session.prefs.exporter_settings.insert(exporter.id().to_string(), saved);
    }
    app.map_exporters.unsaved_prefs = true;
}

fn start_export(app: &mut FigApp, ctx: &egui::Context, exporter: Arc<dyn MapExporter>, doc: Document, active_page: NodeId, selection: Vec<NodeId>) {
    let module_id = exporter.id().to_string();
    let module_name = exporter.name().to_string();
    let config = app.map_exporters.values.get(&module_id).cloned().unwrap_or_default();
    let target = ExportTarget { doc, active_page, selection, scope: app.map_exporters.scope };

    if let Err(err) = exporter.validate(&target, &config) {
        app.map_exporters.outcome = Some((module_id, Err(err)));
        return;
    }

    persist_module_settings(app, exporter.as_ref());
    app.map_exporters.outcome = None;

    #[cfg(not(target_arch = "wasm32"))]
    {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = cancel.clone();
        let wake = ctx.clone();
        let thread_name = format!("afterburn-export-{module_id}");
        let spawned = std::thread::Builder::new().name(thread_name).spawn(move || {
            let http = CurlHttpClient;
            let progress_tx = tx.clone();
            let progress_wake = wake.clone();
            let on_progress = move |progress: ExportProgress| {
                let _ = progress_tx.send(WorkerEvent::Progress(progress));
                progress_wake.request_repaint();
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let export_ctx = ExportContext { http: &http, cancel: &cancel_worker, on_progress: &on_progress };
                exporter.export(&target, &config, &export_ctx)
            }))
            .unwrap_or_else(|_| Err("The export worker failed unexpectedly.".into()));
            let _ = tx.send(WorkerEvent::Done(result));
            wake.request_repaint();
        });
        match spawned {
            Ok(_) => {
                app.map_exporters.job = Some(RunningJob {
                    module_id,
                    module_name: module_name.clone(),
                    rx,
                    cancel,
                    progress: ExportProgress::new(format!("Starting {module_name} export…"), 0, 1),
                });
                ctx.request_repaint();
            }
            Err(err) => {
                app.map_exporters.outcome = Some((module_id, Err(format!("Could not start export worker: {err}"))));
            }
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (ctx, target, config);
        app.map_exporters.outcome = Some((module_id, Err(format!("{module_name} export requires the desktop app."))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use figcraft_engine::Session;
    use serde_json::json;

    #[test]
    fn open_module_selects_miro_and_hydrates_persisted_settings() {
        let mut session = Session::new();
        session.prefs.exporter_settings.insert("miro".into(), BTreeMap::from([("board_id".into(), json!("uXjVSaved="))]));
        let mut app = FigApp::new(session, Box::new(crate::NoServices));

        open_module(&mut app, "miro");
        assert!(app.ui.export_preview);
        assert_eq!(app.map_exporters.destination, Destination::Module("miro".into()));
        assert_eq!(app.map_exporters.scope, ExportScope::CurrentPage);
        assert_eq!(app.map_exporters.values["miro"]["board_id"], json!("uXjVSaved="));
    }

    #[test]
    fn open_module_defaults_to_selection_when_cards_are_selected() {
        let mut session = Session::new();
        let rect = session.execute("shape.rectangle", &json!({"x": 0, "y": 0, "width": 100, "height": 60})).unwrap();
        let id = NodeId(rect["id"].as_u64().unwrap());
        session.set_selection(vec![id]);
        let mut app = FigApp::new(session, Box::new(crate::NoServices));

        open_module(&mut app, "miro");
        assert_eq!(app.map_exporters.scope, ExportScope::Selection);
    }

    #[test]
    fn poll_receives_progress_and_completion() {
        let mut app = FigApp::new(Session::new(), Box::new(crate::NoServices));
        let ctx = egui::Context::default();
        let (tx, rx) = mpsc::channel();
        app.map_exporters.job = Some(RunningJob {
            module_id: "miro".into(),
            module_name: "Miro".into(),
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: ExportProgress::default(),
        });

        tx.send(WorkerEvent::Progress(ExportProgress::new("Creating shapes…", 2, 4))).unwrap();
        poll(&mut app, &ctx);
        assert!(app.map_exporters.is_busy());
        assert_eq!(app.map_exporters.job.as_ref().unwrap().progress.completed, 2);

        tx.send(WorkerEvent::Done(Ok(ExportResult {
            summary: "Exported to Miro.".into(),
            url: Some("https://miro.com/app/board/test/".into()),
            counts: vec![("Shapes".into(), 2)],
            warnings: Vec::new(),
        })))
        .unwrap();
        poll(&mut app, &ctx);
        assert!(!app.map_exporters.is_busy());
        let (id, res) = app.map_exporters.outcome.as_ref().unwrap();
        assert_eq!(id, "miro");
        assert_eq!(res.as_ref().unwrap().url.as_deref(), Some("https://miro.com/app/board/test/"));
    }

    struct HtmlClipboardSpy {
        html: Arc<std::sync::Mutex<Option<(String, String)>>>,
    }

    impl crate::Services for HtmlClipboardSpy {
        fn clipboard_set_html(&mut self, html: &str, alt_text: &str) -> bool {
            *self.html.lock().unwrap() = Some((html.to_string(), alt_text.to_string()));
            true
        }
    }

    #[test]
    fn copy_for_miro_selection_writes_native_html_without_opening_dialog() {
        let mut session = Session::new();
        let rect = session
            .execute("shape.rectangle", &json!({"name": "Compliance & freeze", "x": 40, "y": 40, "width": 240, "height": 120}))
            .unwrap();
        let card_id = NodeId(rect["id"].as_u64().unwrap());
        session.set_selection(vec![card_id]);

        let captured = Arc::new(std::sync::Mutex::new(None));
        let mut app = FigApp::new(session, Box::new(HtmlClipboardSpy { html: captured.clone() }));

        assert!(copy_for_miro(&mut app, ExportScope::Selection, None));
        assert!(!app.ui.export_preview, "Copy for Miro never opens a modal dialog");
        let (html, _plain) = captured.lock().unwrap().clone().expect("HTML written to clipboard");
        let decoded = afterburn_exporters::miro_clipboard::decode_clipboard_html(&html).expect("valid miro-data-v1 payload");
        let objects = decoded["data"]["objects"].as_array().unwrap();
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0]["widgetData"]["type"], "shape");
        assert!(objects[0]["widgetData"]["json"]["_parent"].is_null());
    }

    #[test]
    fn copy_for_miro_page_override_copies_inactive_tab_page_as_frame() {
        let mut session = Session::new();
        let first_page = session.page().unwrap();
        session.execute("shape.rectangle", &json!({"name": "Card A", "x": 0, "y": 0, "width": 160, "height": 90})).unwrap();
        let second = session.execute("page.add", &json!({"name": "Second Page"})).unwrap();
        let second_page = NodeId(second["id"].as_u64().unwrap());
        session.execute("page.select", &json!({"id": second_page.0})).unwrap();
        session.execute("shape.rectangle", &json!({"name": "Card B", "x": 0, "y": 0, "width": 160, "height": 90})).unwrap();

        let captured = Arc::new(std::sync::Mutex::new(None));
        let mut app = FigApp::new(session, Box::new(HtmlClipboardSpy { html: captured.clone() }));

        // Active page is second_page, but right-clicking first_page tab copies first_page without switching tabs.
        assert!(copy_for_miro(&mut app, ExportScope::CurrentPage, Some(first_page)));
        assert_eq!(app.session.page().unwrap(), second_page, "active tab stays unchanged");
        let (html, _) = captured.lock().unwrap().clone().expect("HTML written to clipboard");
        let decoded = afterburn_exporters::miro_clipboard::decode_clipboard_html(&html).unwrap();
        let objects = decoded["data"]["objects"].as_array().unwrap();
        assert_eq!(objects[0]["widgetData"]["type"], "frame");
        assert_eq!(objects[1]["widgetData"]["type"], "shape");
        assert_eq!(objects[1]["widgetData"]["json"]["_parent"]["index"], 0);
    }
}
