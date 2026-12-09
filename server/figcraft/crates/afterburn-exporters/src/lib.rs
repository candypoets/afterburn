//! Pluggable map exporter modules for Afterburn.
//!
//! Each module implements [`MapExporter`]: it declares its supported scopes and configuration
//! fields, validates user inputs, and converts a [`figcraft_doc::Document`] snapshot into an
//! external destination (such as a Miro board via REST API v2).
//!
//! Adding a new exporter module requires implementing [`MapExporter`] and registering it in
//! [`Registry::builtin`] (or registering it dynamically with [`Registry::register`]).

pub mod http;
pub mod miro;
pub mod miro_clipboard;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use figcraft_doc::{Document, NodeId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::http::HttpClient;

/// Which part of an Afterburn map is being exported.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExportScope {
    Selection,
    #[default]
    CurrentPage,
    WholeMap,
}

impl ExportScope {
    pub const ALL: [ExportScope; 3] = [ExportScope::Selection, ExportScope::CurrentPage, ExportScope::WholeMap];

    pub fn label(self) -> &'static str {
        match self {
            ExportScope::Selection => "Selection",
            ExportScope::CurrentPage => "Current page",
            ExportScope::WholeMap => "Whole map",
        }
    }
}

/// The input control kind for an exporter's configuration field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldKind {
    Text,
    /// Masked text input (for API tokens / secrets).
    Secret,
    Boolean,
    Select(Vec<String>),
}

/// One configuration field declared by an exporter module.
///
/// The UI builds the module's form directly from these specs and persists values marked
/// [`FieldSpec::persisted`] under `Prefs::exporter_settings[exporter.id()]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldSpec {
    pub key: &'static str,
    pub label: &'static str,
    pub placeholder: &'static str,
    pub help: &'static str,
    pub kind: FieldKind,
    pub default: Value,
    pub required: bool,
    pub persisted: bool,
    /// Optional environment variable consulted when the field is blank (e.g. `MIRO_ACCESS_TOKEN`).
    pub env_fallback: Option<&'static str>,
}

impl FieldSpec {
    /// Resolve this field's effective string value from `config`, falling back to `env_fallback`
    /// (when configured) and then to `default`.
    pub fn resolve_str(&self, config: &BTreeMap<String, Value>) -> String {
        if let Some(value) = config.get(self.key).and_then(Value::as_str)
            && !value.trim().is_empty()
        {
            return value.trim().to_string();
        }
        if let Some(var) = self.env_fallback
            && let Ok(env_val) = std::env::var(var)
            && !env_val.trim().is_empty()
        {
            return env_val.trim().to_string();
        }
        self.default.as_str().unwrap_or_default().to_string()
    }

    /// Resolve this field's effective boolean value from `config`, falling back to `default`.
    pub fn resolve_bool(&self, config: &BTreeMap<String, Value>) -> bool {
        config.get(self.key).and_then(Value::as_bool).unwrap_or_else(|| self.default.as_bool().unwrap_or(false))
    }
}

/// The document snapshot and selection handed to an exporter.
#[derive(Clone, Debug)]
pub struct ExportTarget {
    pub doc: Document,
    pub active_page: NodeId,
    pub selection: Vec<NodeId>,
    pub scope: ExportScope,
}

impl ExportTarget {
    /// Resolve which pages are in scope (skipping dividers and hidden pages).
    pub fn pages(&self) -> Vec<NodeId> {
        match self.scope {
            ExportScope::Selection | ExportScope::CurrentPage => {
                if self.doc.node(self.active_page).is_some_and(|n| n.is_page()) {
                    vec![self.active_page]
                } else {
                    Vec::new()
                }
            }
            ExportScope::WholeMap => self
                .doc
                .pages
                .iter()
                .copied()
                .filter(|id| !self.doc.is_divider(*id) && self.doc.node(*id).is_some_and(|n| n.is_page() && n.visible))
                .collect(),
        }
    }
}

/// Live progress reported by a running export.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExportProgress {
    pub phase: String,
    pub completed: usize,
    pub total: usize,
}

impl ExportProgress {
    pub fn new(phase: impl Into<String>, completed: usize, total: usize) -> Self {
        Self { phase: phase.into(), completed, total }
    }

    pub fn fraction(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            (self.completed.min(self.total) as f32) / (self.total as f32)
        }
    }
}

/// Summary returned when an export finishes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExportResult {
    pub summary: String,
    /// Optional destination URL (e.g. Miro board `viewLink`) to open in a browser.
    pub url: Option<String>,
    /// Named counters shown in the completion sheet (e.g. `("Frames", 2)`).
    pub counts: Vec<(String, usize)>,
    /// Non-fatal warnings collected during conversion or upload.
    pub warnings: Vec<String>,
}

/// Runtime context passed into [`MapExporter::export`].
pub struct ExportContext<'a> {
    pub http: &'a dyn HttpClient,
    pub cancel: &'a AtomicBool,
    pub on_progress: &'a dyn Fn(ExportProgress),
}

impl<'a> ExportContext<'a> {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn check_cancelled(&self) -> Result<(), String> {
        if self.cancelled() { Err("Export cancelled.".into()) } else { Ok(()) }
    }

    pub fn progress(&self, phase: impl Into<String>, completed: usize, total: usize) {
        (self.on_progress)(ExportProgress::new(phase, completed, total));
    }
}

/// A pluggable map exporter module.
pub trait MapExporter: Send + Sync {
    /// Stable identifier (e.g. `"miro"`), used for settings storage and actions.
    fn id(&self) -> &'static str;
    /// Short human-readable name shown in menus and tabs (e.g. `"Miro"`).
    fn name(&self) -> &'static str;
    /// One-line description of what this module exports.
    fn summary(&self) -> &'static str;
    /// Scopes this module accepts.
    fn supported_scopes(&self) -> &'static [ExportScope] {
        &ExportScope::ALL
    }
    /// Configuration fields rendered in the export dialog.
    fn fields(&self) -> Vec<FieldSpec>;
    /// Check that `target` and `config` are ready to export before spawning a background job.
    fn validate(&self, target: &ExportTarget, config: &BTreeMap<String, Value>) -> Result<(), String>;
    /// Execute the export (runs on a background worker thread).
    fn export(&self, target: &ExportTarget, config: &BTreeMap<String, Value>, ctx: &ExportContext<'_>) -> Result<ExportResult, String>;
}

/// Registry of available map exporter modules.
#[derive(Clone, Default)]
pub struct Registry {
    exporters: Vec<Arc<dyn MapExporter>>,
}

impl Registry {
    /// A registry populated with Afterburn's built-in exporter modules.
    pub fn builtin() -> Self {
        let mut reg = Self::default();
        reg.register(Arc::new(miro::MiroExporter));
        reg
    }

    /// Register an exporter module, replacing any existing module with the same [`MapExporter::id`].
    pub fn register(&mut self, exporter: Arc<dyn MapExporter>) {
        if let Some(slot) = self.exporters.iter_mut().find(|e| e.id() == exporter.id()) {
            *slot = exporter;
        } else {
            self.exporters.push(exporter);
        }
    }

    /// All registered exporter modules in registration order.
    pub fn list(&self) -> &[Arc<dyn MapExporter>] {
        &self.exporters
    }

    /// Look up a registered exporter module by id.
    pub fn get(&self, id: &str) -> Option<Arc<dyn MapExporter>> {
        self.exporters.iter().find(|e| e.id() == id).cloned()
    }
}

/// Build the initial form values for `exporter`, merging persisted `saved` settings onto defaults.
pub fn initial_config(exporter: &dyn MapExporter, saved: Option<&BTreeMap<String, Value>>) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for field in exporter.fields() {
        let value = saved.and_then(|map| map.get(field.key)).cloned().unwrap_or_else(|| field.default.clone());
        out.insert(field.key.to_string(), value);
    }
    out
}

/// Extract only the fields marked [`FieldSpec::persisted`] from `values` for saving in preferences.
pub fn persistable_config(exporter: &dyn MapExporter, values: &BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for field in exporter.fields() {
        if !field.persisted {
            continue;
        }
        if let Some(value) = values.get(field.key) {
            if value.as_str().is_some_and(|s| s.trim().is_empty()) {
                continue;
            }
            out.insert(field.key.to_string(), value.clone());
        }
    }
    out
}
