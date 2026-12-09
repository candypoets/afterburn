//! Native Miro REST API v2 exporter module.
//!
//! Converts Afterburn maps (selection, current page, or whole map) into editable Miro boards:
//! - Pages become titled `freeform` Miro frames laid out side-by-side.
//! - Simple text cards collapse into single editable Miro shapes with formatted HTML content.
//! - Complex containers emit background shapes and recursively preserve nested cards, shapes, and text.
//! - Lines and open/unfilled vector arrows become native Miro connectors snapped to their target cards.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use figcraft_color::{Color, Paint};
use figcraft_doc::{Document, Node, NodeId, NodeKind, StrokeCap, TextAlignH, TextAlignV, TextData};
use figcraft_geom::{Point, Rect};
use serde_json::{Value, json};

use crate::http::{HttpRequest, HttpResponse};
use crate::{ExportContext, ExportResult, ExportScope, ExportTarget, FieldKind, FieldSpec, MapExporter};

/// Default Miro REST API v2 base URL.
pub const MIRO_API_BASE: &str = "https://api.miro.com/v2";
/// Environment variable consulted when the token field is left empty.
pub const MIRO_TOKEN_ENV: &str = "MIRO_ACCESS_TOKEN";

/// Padding added around a page's content inside its Miro frame.
const FRAME_PAD: f64 = 64.0;
/// Horizontal gap between consecutive page frames in WholeMap exports.
const FRAME_GAP: f64 = 240.0;
/// Maximum distance (in Afterburn document px) between a connector endpoint and a shape edge to snap.
const SNAP_TOLERANCE: f64 = 80.0;
/// Maximum recursion depth when traversing a document subtree.
const MAX_DEPTH: usize = 64;
/// Maximum HTTP 429 retries per request.
const MAX_RATE_LIMIT_RETRIES: u32 = 4;

/// Built-in Miro exporter module.
#[derive(Clone, Copy, Debug, Default)]
pub struct MiroExporter;

impl MapExporter for MiroExporter {
    fn id(&self) -> &'static str {
        "miro"
    }

    fn name(&self) -> &'static str {
        "Miro"
    }

    fn summary(&self) -> &'static str {
        "Export cards, frames, shapes, text, and connectors to an editable Miro board via REST API v2."
    }

    fn supported_scopes(&self) -> &'static [ExportScope] {
        &ExportScope::ALL
    }

    fn fields(&self) -> Vec<FieldSpec> {
        vec![
            FieldSpec {
                key: "access_token",
                label: "Access token",
                placeholder: "Miro OAuth token (or set MIRO_ACCESS_TOKEN)",
                help: "Requires the boards:write scope in your Miro developer app.",
                kind: FieldKind::Secret,
                default: Value::String(String::new()),
                required: true,
                persisted: true,
                env_fallback: Some(MIRO_TOKEN_ENV),
            },
            FieldSpec {
                key: "board_id",
                label: "Board URL or ID",
                placeholder: "Leave blank to create a new board",
                help: "Paste a Miro board URL (https://miro.com/app/board/…/) or ID to append to an existing board.",
                kind: FieldKind::Text,
                default: Value::String(String::new()),
                required: false,
                persisted: true,
                env_fallback: None,
            },
            FieldSpec {
                key: "board_name",
                label: "New board name",
                placeholder: "Defaults to the map name",
                help: "Used only when creating a new board (Board URL or ID left blank).",
                kind: FieldKind::Text,
                default: Value::String(String::new()),
                required: false,
                persisted: false,
                env_fallback: None,
            },
            FieldSpec {
                key: "wrap_in_frames",
                label: "Wrap each page in a Miro frame",
                placeholder: "",
                help: "Creates a titled Miro frame per exported page so you can navigate pages in Miro's frame list.",
                kind: FieldKind::Boolean,
                default: Value::Bool(true),
                required: false,
                persisted: true,
                env_fallback: None,
            },
            FieldSpec {
                key: "include_connectors",
                label: "Export arrows & lines as connectors",
                placeholder: "",
                help: "Snaps Afterburn lines and arrow vectors to their connected shapes in Miro.",
                kind: FieldKind::Boolean,
                default: Value::Bool(true),
                required: false,
                persisted: true,
                env_fallback: None,
            },
            FieldSpec {
                key: "connector_style",
                label: "Connector routing",
                placeholder: "",
                help: "Line routing style used for exported Miro connectors.",
                kind: FieldKind::Select(vec!["elbowed".into(), "straight".into(), "curved".into()]),
                default: Value::String("elbowed".into()),
                required: false,
                persisted: true,
                env_fallback: None,
            },
        ]
    }

    fn validate(&self, target: &ExportTarget, config: &BTreeMap<String, Value>) -> Result<(), String> {
        let options = MiroOptions::from_config(self, target, config)?;
        let plan = plan_board(target, &options)?;
        if plan.total_items() == 0 {
            return Err(match target.scope {
                ExportScope::Selection => "No exportable cards, shapes, or text in the current selection.".into(),
                ExportScope::CurrentPage => "This page has no exportable content.".into(),
                ExportScope::WholeMap => "This map has no exportable pages or content.".into(),
            });
        }
        Ok(())
    }

    fn export(&self, target: &ExportTarget, config: &BTreeMap<String, Value>, ctx: &ExportContext<'_>) -> Result<ExportResult, String> {
        let options = MiroOptions::from_config(self, target, config)?;
        ctx.check_cancelled()?;
        ctx.progress("Planning Miro board layout…", 0, 1);
        let plan = plan_board(target, &options)?;
        if plan.total_items() == 0 {
            return Err("Nothing to export to Miro.".into());
        }
        execute_plan(&plan, &options, MIRO_API_BASE, ctx)
    }
}

/// Resolved options for a Miro export run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MiroOptions {
    pub access_token: String,
    pub board_id: Option<String>,
    pub board_name: String,
    pub wrap_in_frames: bool,
    pub include_connectors: bool,
    pub connector_style: String,
}

impl MiroOptions {
    pub fn from_config(exporter: &MiroExporter, target: &ExportTarget, config: &BTreeMap<String, Value>) -> Result<Self, String> {
        let fields = exporter.fields();
        let field = |key: &str| fields.iter().find(|f| f.key == key);

        let access_token = field("access_token").map(|f| f.resolve_str(config)).unwrap_or_default();
        if access_token.is_empty() {
            return Err(format!("Enter a Miro access token (or set the {MIRO_TOKEN_ENV} environment variable)."));
        }

        let raw_board = field("board_id").map(|f| f.resolve_str(config)).unwrap_or_default();
        let board_id = if raw_board.is_empty() { None } else { Some(parse_board_id(&raw_board)?) };

        let custom_name = field("board_name").map(|f| f.resolve_str(config)).unwrap_or_default();
        let board_name = if !custom_name.is_empty() {
            custom_name
        } else if !target.doc.name.trim().is_empty() {
            target.doc.name.trim().to_string()
        } else {
            "Afterburn Map".to_string()
        };

        let wrap_in_frames = field("wrap_in_frames").is_none_or(|f| f.resolve_bool(config));
        let include_connectors = field("include_connectors").is_none_or(|f| f.resolve_bool(config));
        let connector_style = field("connector_style").map(|f| f.resolve_str(config)).unwrap_or_else(|| "elbowed".into());
        let connector_style = match connector_style.as_str() {
            "straight" | "curved" | "elbowed" => connector_style,
            _ => "elbowed".into(),
        };

        Ok(Self { access_token, board_id, board_name, wrap_in_frames, include_connectors, connector_style })
    }
}

/// Extract a Miro board ID from either a raw ID (`uXjVO...=`) or a full Miro board URL
/// (`https://miro.com/app/board/uXjVO...=/`).
pub fn parse_board_id(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Board ID is empty.".into());
    }
    let candidate = if let Some(after) = trimmed.split("/board/").nth(1) {
        after.split(['/', '?', '#']).next().unwrap_or("")
    } else {
        trimmed.split(['?', '#']).next().unwrap_or("")
    };
    let candidate = candidate.trim_matches('/');
    if candidate.is_empty()
        || candidate.contains("..")
        || !candidate.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '=' | '%'))
    {
        return Err(format!("Could not recognize `{trimmed}` as a Miro board ID or board URL."));
    }
    Ok(candidate.to_string())
}

/// A planned Miro frame (one per exported page when `wrap_in_frames` is enabled).
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedFrame {
    pub title: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub fill_color: Option<String>,
}

/// A planned Miro shape widget (cards, boxes, ellipses, polygons, container backgrounds).
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedShape {
    pub source_id: NodeId,
    pub parent_frame: Option<usize>,
    pub shape: &'static str,
    pub content_html: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub fill_color: Option<String>,
    pub fill_opacity: Option<f32>,
    pub border_color: Option<String>,
    pub border_width: Option<f64>,
    pub border_opacity: Option<f32>,
    pub border_style: &'static str,
    pub text_color: Option<String>,
    pub font_size: Option<u32>,
    pub text_align: &'static str,
    pub text_align_vertical: &'static str,
}

/// A planned standalone Miro text widget.
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedText {
    pub source_id: NodeId,
    pub parent_frame: Option<usize>,
    pub content_html: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub color: Option<String>,
    pub font_size: u32,
    pub text_align: &'static str,
}

/// A planned Miro connector between two exported shapes (`start_shape` and `end_shape` index into
/// [`MiroPlan::shapes`]).
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedConnector {
    pub source_id: NodeId,
    pub start_shape: usize,
    pub end_shape: usize,
    pub start_snap: &'static str,
    pub end_snap: &'static str,
    pub routing: String,
    pub stroke_color: String,
    pub stroke_width: f64,
    pub stroke_style: &'static str,
    pub start_cap: &'static str,
    pub end_cap: &'static str,
}

/// Complete, pure export plan ready to be pushed to Miro REST API v2.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MiroPlan {
    pub board_name: String,
    pub frames: Vec<PlannedFrame>,
    pub shapes: Vec<PlannedShape>,
    pub texts: Vec<PlannedText>,
    pub connectors: Vec<PlannedConnector>,
    pub warnings: Vec<String>,
}

impl MiroPlan {
    pub fn total_items(&self) -> usize {
        self.frames.len() + self.shapes.len() + self.texts.len() + self.connectors.len()
    }
}

/// Intermediate per-page items before final Miro frame/board coordinate projection.
struct RawShape {
    source_id: NodeId,
    world_rect: Rect,
    shape: &'static str,
    content_html: String,
    fill_color: Option<String>,
    fill_opacity: Option<f32>,
    border_color: Option<String>,
    border_width: Option<f64>,
    border_opacity: Option<f32>,
    border_style: &'static str,
    text_color: Option<String>,
    font_size: Option<u32>,
    text_align: &'static str,
    text_align_vertical: &'static str,
}

struct RawText {
    source_id: NodeId,
    world_rect: Rect,
    content_html: String,
    color: Option<String>,
    font_size: u32,
    text_align: &'static str,
}

struct RawConnector {
    source_id: NodeId,
    start: Point,
    end: Point,
    stroke_color: String,
    stroke_width: f64,
    stroke_style: &'static str,
    start_cap: &'static str,
    end_cap: &'static str,
}

struct PageDraft {
    title: String,
    background: Option<String>,
    shapes: Vec<RawShape>,
    texts: Vec<RawText>,
    connectors: Vec<RawConnector>,
    bounds: Rect,
}

/// Convert an [`ExportTarget`] into a deterministic [`MiroPlan`] without performing network I/O.
pub fn plan_board(target: &ExportTarget, options: &MiroOptions) -> Result<MiroPlan, String> {
    let page_ids = target.pages();
    if page_ids.is_empty() {
        return Err("No pages are available to export.".into());
    }

    let mut drafts = Vec::new();
    let mut unattached_connectors = 0usize;

    for page_id in page_ids {
        let Some(page) = target.doc.node(page_id) else { continue };
        let roots = match target.scope {
            ExportScope::Selection => prune_nested_roots(&target.doc, &target.selection),
            ExportScope::CurrentPage | ExportScope::WholeMap => page.children.clone(),
        };
        if roots.is_empty() {
            continue;
        }

        let mut shapes = Vec::new();
        let mut texts = Vec::new();
        let mut connectors = Vec::new();
        let mut visited = HashSet::new();
        for root in roots {
            collect_node(&target.doc, root, 0, &mut visited, &mut shapes, &mut texts, &mut connectors);
        }

        let Some(bounds) = compute_content_bounds(&shapes, &texts) else { continue };
        let title = match target.scope {
            ExportScope::Selection => {
                if page.name.trim().is_empty() {
                    "Selection".into()
                } else {
                    format!("{} (Selection)", page.name.trim())
                }
            }
            ExportScope::CurrentPage | ExportScope::WholeMap => {
                if page.name.trim().is_empty() {
                    "Untitled page".into()
                } else {
                    page.name.trim().to_string()
                }
            }
        };
        let background = match &page.kind {
            NodeKind::Page { background, .. } => Some(hex_rgb(*background)),
            _ => None,
        };
        drafts.push(PageDraft { title, background, shapes, texts, connectors, bounds });
    }

    let mut plan = MiroPlan { board_name: options.board_name.clone(), ..MiroPlan::default() };
    if drafts.is_empty() {
        return Ok(plan);
    }

    let use_frames = options.wrap_in_frames || drafts.len() > 1;

    // Compute horizontal layout of page frames centered around x = 0.
    let frame_sizes: Vec<(f64, f64)> = drafts
        .iter()
        .map(|d| {
            let w = (d.bounds.width().max(1.0) + 2.0 * FRAME_PAD).max(240.0);
            let h = (d.bounds.height().max(1.0) + 2.0 * FRAME_PAD).max(160.0);
            (round2(w), round2(h))
        })
        .collect();
    let total_width: f64 = frame_sizes.iter().map(|(w, _)| *w).sum::<f64>() + FRAME_GAP * frame_sizes.len().saturating_sub(1) as f64;
    let mut cursor_x = -total_width / 2.0;

    for (draft, (fw, fh)) in drafts.into_iter().zip(frame_sizes) {
        let frame_idx = if use_frames {
            let fx = round2(cursor_x + fw / 2.0);
            cursor_x += fw + FRAME_GAP;
            let idx = plan.frames.len();
            plan.frames.push(PlannedFrame { title: draft.title, x: fx, y: 0.0, width: fw, height: fh, fill_color: draft.background });
            Some(idx)
        } else {
            None
        };

        let page_center_x = (draft.bounds.x0 + draft.bounds.x1) / 2.0;
        let page_center_y = (draft.bounds.y0 + draft.bounds.y1) / 2.0;
        let project = |r: Rect| -> (f64, f64) {
            let cx = (r.x0 + r.x1) / 2.0;
            let cy = (r.y0 + r.y1) / 2.0;
            if frame_idx.is_some() {
                // Miro child items inside a frame are positioned relative to the frame's top-left corner.
                (round2(cx - draft.bounds.x0 + FRAME_PAD), round2(cy - draft.bounds.y0 + FRAME_PAD))
            } else {
                // Board-level items are centered around the board origin (0, 0).
                (round2(cx - page_center_x), round2(cy - page_center_y))
            }
        };

        let shape_start_index = plan.shapes.len();
        let mut page_shape_rects: Vec<(usize, Rect)> = Vec::with_capacity(draft.shapes.len());

        for raw in draft.shapes {
            let (x, y) = project(raw.world_rect);
            let width = round2(raw.world_rect.width().max(8.0));
            let height = round2(raw.world_rect.height().max(8.0));
            let global_idx = plan.shapes.len();
            page_shape_rects.push((global_idx, raw.world_rect));
            plan.shapes.push(PlannedShape {
                source_id: raw.source_id,
                parent_frame: frame_idx,
                shape: raw.shape,
                content_html: raw.content_html,
                x,
                y,
                width,
                height,
                fill_color: raw.fill_color,
                fill_opacity: raw.fill_opacity,
                border_color: raw.border_color,
                border_width: raw.border_width,
                border_opacity: raw.border_opacity,
                border_style: raw.border_style,
                text_color: raw.text_color,
                font_size: raw.font_size,
                text_align: raw.text_align,
                text_align_vertical: raw.text_align_vertical,
            });
        }

        for raw in draft.texts {
            let (x, y) = project(raw.world_rect);
            let width = round2(raw.world_rect.width().max(24.0));
            plan.texts.push(PlannedText {
                source_id: raw.source_id,
                parent_frame: frame_idx,
                content_html: raw.content_html,
                x,
                y,
                width,
                color: raw.color,
                font_size: raw.font_size,
                text_align: raw.text_align,
            });
        }

        if options.include_connectors && plan.shapes.len() > shape_start_index {
            for conn in draft.connectors {
                let start_hit = snap_point_to_shape(conn.start, &page_shape_rects);
                let end_hit = snap_point_to_shape(conn.end, &page_shape_rects);
                match (start_hit, end_hit) {
                    (Some((s_idx, s_snap)), Some((e_idx, e_snap))) if s_idx != e_idx => {
                        plan.connectors.push(PlannedConnector {
                            source_id: conn.source_id,
                            start_shape: s_idx,
                            end_shape: e_idx,
                            start_snap: s_snap,
                            end_snap: e_snap,
                            routing: options.connector_style.clone(),
                            stroke_color: conn.stroke_color,
                            stroke_width: conn.stroke_width,
                            stroke_style: conn.stroke_style,
                            start_cap: conn.start_cap,
                            end_cap: conn.end_cap,
                        });
                    }
                    _ => {
                        unattached_connectors += 1;
                    }
                }
            }
        }
    }

    if unattached_connectors > 0 {
        plan.warnings.push(format!(
            "Skipped {unattached_connectors} line/arrow layer(s) that did not connect two distinct shapes."
        ));
    }

    Ok(plan)
}

/// Remove any selected node that is already a descendant of another selected node, preserving order.
fn prune_nested_roots(doc: &Document, selection: &[NodeId]) -> Vec<NodeId> {
    let mut out = Vec::new();
    for &id in selection {
        if doc.node(id).is_none() || out.contains(&id) {
            continue;
        }
        let nested = selection.iter().any(|&other| other != id && doc.is_ancestor(other, id));
        if !nested {
            out.push(id);
        }
    }
    out
}

fn is_visible(node: &Node) -> bool {
    node.visible && node.opacity.is_finite() && node.opacity > 0.0 && !matches!(node.kind, NodeKind::Section { contents_hidden: true })
}

fn is_connector_vector(node: &Node) -> bool {
    matches!(
        &node.kind,
        NodeKind::Vector { network }
            if network.regions.is_empty() || !node.fills.iter().any(|p| p.visible && p.opacity > 0.0)
    )
}

fn is_page_backdrop(node: &Node) -> bool {
    let lower = node.name.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "page bounds" | "page background" | "background")
}

fn collect_node(
    doc: &Document,
    id: NodeId,
    depth: usize,
    visited: &mut HashSet<NodeId>,
    shapes: &mut Vec<RawShape>,
    texts: &mut Vec<RawText>,
    connectors: &mut Vec<RawConnector>,
) {
    if depth > MAX_DEPTH || !visited.insert(id) {
        return;
    }
    let Some(node) = doc.node(id) else { return };
    if !is_visible(node) || matches!(node.kind, NodeKind::Slice | NodeKind::Page { .. }) {
        return;
    }

    if matches!(node.kind, NodeKind::Line) || is_connector_vector(node) {
        if let Some(conn) = extract_connector(doc, node) {
            connectors.push(conn);
        }
        return;
    }

    if let NodeKind::Text(text) = &node.kind {
        if let Some(raw) = build_raw_text(doc, node, text) {
            texts.push(raw);
        }
        return;
    }

    // Check whether this container is a simple card (a styled box whose visible descendants are
    // only text + unstyled layout wrappers). Collapsing it produces one clean editable Miro shape.
    let is_visual_box = !matches!(node.kind, NodeKind::Group) && (has_visible_fill(node) || has_visible_stroke(node));
    if is_visual_box
        && !node.children.is_empty()
        && !is_page_backdrop(node)
        && is_simple_text_card(doc, node, 0)
        && let Some(shape) = build_collapsed_card(doc, node)
    {
        shapes.push(shape);
        mark_subtree_visited(doc, node, visited, 0);
        return;
    }

    // Emit the container's own shape if it has visible styling (and isn't a page backdrop).
    let emit_self = !is_page_backdrop(node)
        && match &node.kind {
            NodeKind::Group => false,
            NodeKind::Frame | NodeKind::Section { .. } | NodeKind::Component { .. } | NodeKind::ComponentSet { .. } | NodeKind::Instance { .. } => {
                has_visible_fill(node) || has_visible_stroke(node)
            }
            NodeKind::Rectangle
            | NodeKind::Ellipse { .. }
            | NodeKind::Polygon { .. }
            | NodeKind::Star { .. }
            | NodeKind::Vector { .. }
            | NodeKind::BooleanOp { .. } => true,
            NodeKind::Page { .. } | NodeKind::Line | NodeKind::Text(_) | NodeKind::Slice => false,
        };

    if emit_self && let Some(shape) = build_raw_shape(doc, node, String::new(), None) {
        shapes.push(shape);
    }

    for &child in &node.children {
        collect_node(doc, child, depth + 1, visited, shapes, texts, connectors);
    }
}

fn mark_subtree_visited(doc: &Document, node: &Node, visited: &mut HashSet<NodeId>, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    for &child in &node.children {
        if visited.insert(child)
            && let Some(c) = doc.node(child)
        {
            mark_subtree_visited(doc, c, visited, depth + 1);
        }
    }
}

/// True when `node` contains at least one visible non-empty text descendant and no nested styled
/// shapes, arrows, or sub-cards.
fn is_simple_text_card(doc: &Document, node: &Node, depth: usize) -> bool {
    if depth > 8 {
        return false;
    }
    let mut found_text = false;
    for &cid in &node.children {
        let Some(child) = doc.node(cid) else { continue };
        if !is_visible(child) || matches!(child.kind, NodeKind::Slice) {
            continue;
        }
        match &child.kind {
            NodeKind::Text(t) => {
                if !t.characters.trim().is_empty() {
                    found_text = true;
                }
            }
            NodeKind::Frame | NodeKind::Group | NodeKind::Instance { .. } | NodeKind::Component { .. } => {
                // Only allow unstyled layout wrappers inside a simple card.
                if has_visible_fill(child) || has_visible_stroke(child) {
                    return false;
                }
                if !is_simple_text_card(doc, child, depth + 1) {
                    return false;
                }
                found_text = true;
            }
            _ => return false,
        }
    }
    found_text
}

fn build_collapsed_card(doc: &Document, node: &Node) -> Option<RawShape> {
    let mut text_nodes: Vec<(&Node, &TextData, f64, f64)> = Vec::new();
    collect_card_texts(doc, node, 0, &mut text_nodes);
    if text_nodes.is_empty() {
        return None;
    }
    // Reading order: top-to-bottom, then left-to-right.
    text_nodes.sort_by(|a, b| a.2.total_cmp(&b.2).then_with(|| a.3.total_cmp(&b.3)));

    let first_text = text_nodes.first().copied();
    let mut html_parts = Vec::with_capacity(text_nodes.len());
    for (i, (_, data, _, _)) in text_nodes.iter().enumerate() {
        let bold = data.style.weight() >= 600 || (i == 0 && text_nodes.len() > 1 && data.style.font_size >= 13.0);
        let italic = data.style.italic();
        html_parts.push(text_to_miro_html(&data.characters, bold, italic));
    }
    let content_html = html_parts.join("");
    build_raw_shape(doc, node, content_html, first_text.map(|(n, d, _, _)| (n, d)))
}

fn collect_card_texts<'a>(doc: &'a Document, node: &'a Node, depth: usize, out: &mut Vec<(&'a Node, &'a TextData, f64, f64)>) {
    if depth > 8 {
        return;
    }
    for &cid in &node.children {
        let Some(child) = doc.node(cid) else { continue };
        if !is_visible(child) {
            continue;
        }
        match &child.kind {
            NodeKind::Text(t) if !t.characters.trim().is_empty() => {
                let (y, x) = doc.world_bounds(cid).map_or((0.0, 0.0), |r| (r.y0, r.x0));
                out.push((child, t, y, x));
            }
            _ => collect_card_texts(doc, child, depth + 1, out),
        }
    }
}

fn build_raw_shape(doc: &Document, node: &Node, content_html: String, primary_text: Option<(&Node, &TextData)>) -> Option<RawShape> {
    let world_rect = valid_world_rect(doc, node.id)?;
    let fill = first_visible_color(&node.fills);
    let stroke = first_visible_color(&node.strokes);

    let fill_color = fill.map(hex_rgb);
    let fill_opacity = fill.map(|c| clamp_opacity(c.a * node.opacity));
    let border_color = stroke.map(hex_rgb);
    let border_opacity = stroke.map(|c| clamp_opacity(c.a * node.opacity));
    let border_width = stroke.map(|_| node.stroke.weight.clamp(1.0, 24.0));
    let border_style = stroke_dash_style(&node.stroke.dashes);

    let (text_color, font_size, text_align, text_align_vertical) = match primary_text {
        Some((tn, td)) => {
            let color = td
                .style
                .fills
                .as_deref()
                .and_then(first_visible_color)
                .or_else(|| first_visible_color(&tn.fills))
                .map(hex_rgb);
            let size = clamp_font_size(td.style.font_size);
            (color, Some(size), miro_align_h(td.align_h), miro_align_v(td.align_v))
        }
        None => (None, None, "left", "top"),
    };

    Some(RawShape {
        source_id: node.id,
        world_rect,
        shape: miro_shape_kind(node),
        content_html,
        fill_color,
        fill_opacity,
        border_color,
        border_width,
        border_opacity,
        border_style,
        text_color,
        font_size,
        text_align,
        text_align_vertical,
    })
}

fn build_raw_text(doc: &Document, node: &Node, text: &TextData) -> Option<RawText> {
    if text.characters.trim().is_empty() {
        return None;
    }
    let world_rect = valid_world_rect(doc, node.id)?;
    let color = text
        .style
        .fills
        .as_deref()
        .and_then(first_visible_color)
        .or_else(|| first_visible_color(&node.fills))
        .map(hex_rgb);
    let content_html = text_to_miro_html(&text.characters, text.style.weight() >= 600, text.style.italic());
    Some(RawText {
        source_id: node.id,
        world_rect,
        content_html,
        color,
        font_size: clamp_font_size(text.style.font_size),
        text_align: miro_align_h(text.align_h),
    })
}

fn extract_connector(doc: &Document, node: &Node) -> Option<RawConnector> {
    let tf = doc.world_transform(node.id);
    let (start, end, start_cap, end_cap) = match &node.kind {
        NodeKind::Line => {
            let a = tf * Point::new(0.0, 0.0);
            let b = tf * Point::new(node.width, 0.0);
            (a, b, node.stroke.cap_start, node.stroke.cap_end)
        }
        NodeKind::Vector { network } => {
            let first = network.vertices.first()?;
            let last = network.vertices.last()?;
            if network.vertices.len() < 2 {
                return None;
            }
            // Prefer open-chain endpoints (degree 1 vertices) when available.
            let mut degree = vec![0usize; network.vertices.len()];
            for seg in &network.segments {
                if let Some(d) = degree.get_mut(seg.a) {
                    *d += 1;
                }
                if let Some(d) = degree.get_mut(seg.b) {
                    *d += 1;
                }
            }
            let endpoints: Vec<usize> = degree.iter().enumerate().filter_map(|(i, &d)| (d == 1).then_some(i)).collect();
            let (v_start, v_end) = if endpoints.len() >= 2 {
                let s = network.vertices.get(endpoints[0]).unwrap_or(first);
                let e = network.vertices.get(endpoints[endpoints.len() - 1]).unwrap_or(last);
                (s, e)
            } else {
                (first, last)
            };
            let a = tf * v_start.point();
            let b = tf * v_end.point();
            let cap_a = v_start.cap.unwrap_or(node.stroke.cap_start);
            let cap_b = v_end.cap.unwrap_or(node.stroke.cap_end);
            (a, b, cap_a, cap_b)
        }
        _ => return None,
    };

    if !(start.x.is_finite() && start.y.is_finite() && end.x.is_finite() && end.y.is_finite()) {
        return None;
    }

    let stroke_color = first_visible_color(&node.strokes).map(hex_rgb).unwrap_or_else(|| "#555555".into());
    let stroke_width = node.stroke.weight.clamp(1.0, 24.0);
    let stroke_style = stroke_dash_style(&node.stroke.dashes);

    Some(RawConnector {
        source_id: node.id,
        start,
        end,
        stroke_color,
        stroke_width,
        stroke_style,
        start_cap: miro_stroke_cap(start_cap),
        end_cap: miro_stroke_cap(end_cap),
    })
}

/// Find the closest shape to `point` within [`SNAP_TOLERANCE`] and compute which edge it touches.
fn snap_point_to_shape(point: Point, shapes: &[(usize, Rect)]) -> Option<(usize, &'static str)> {
    let mut best: Option<(usize, f64, f64, Rect)> = None;
    for &(idx, rect) in shapes {
        let dist = distance_to_rect(point, rect);
        if dist > SNAP_TOLERANCE {
            continue;
        }
        let area = rect.width().max(0.0) * rect.height().max(0.0);
        let better = match best {
            None => true,
            Some((_, best_dist, best_area, _)) => dist + 1.0 < best_dist || ((dist - best_dist).abs() <= 1.0 && area < best_area),
        };
        if better {
            best = Some((idx, dist, area, rect));
        }
    }
    best.map(|(idx, _, _, rect)| (idx, snap_side(point, rect)))
}

fn distance_to_rect(p: Point, r: Rect) -> f64 {
    let dx = if p.x < r.x0 {
        r.x0 - p.x
    } else if p.x > r.x1 {
        p.x - r.x1
    } else {
        0.0
    };
    let dy = if p.y < r.y0 {
        r.y0 - p.y
    } else if p.y > r.y1 {
        p.y - r.y1
    } else {
        0.0
    };
    dx.hypot(dy)
}

fn snap_side(p: Point, r: Rect) -> &'static str {
    let d_left = (p.x - r.x0).abs();
    let d_right = (p.x - r.x1).abs();
    let d_top = (p.y - r.y0).abs();
    let d_bottom = (p.y - r.y1).abs();
    let min = d_left.min(d_right).min(d_top).min(d_bottom);
    if (min - d_left).abs() < 1e-6 {
        "left"
    } else if (min - d_right).abs() < 1e-6 {
        "right"
    } else if (min - d_top).abs() < 1e-6 {
        "top"
    } else {
        "bottom"
    }
}

fn compute_content_bounds(shapes: &[RawShape], texts: &[RawText]) -> Option<Rect> {
    let mut bounds: Option<Rect> = None;
    for r in shapes.iter().map(|s| s.world_rect).chain(texts.iter().map(|t| t.world_rect)) {
        bounds = Some(match bounds {
            Some(acc) => acc.union(r),
            None => r,
        });
    }
    bounds
}

fn valid_world_rect(doc: &Document, id: NodeId) -> Option<Rect> {
    let r = doc.world_bounds(id)?;
    if [r.x0, r.y0, r.x1, r.y1].iter().all(|v| v.is_finite()) { Some(r) } else { None }
}

fn has_visible_fill(node: &Node) -> bool {
    node.fills.iter().any(|p| p.visible && p.opacity > 0.0)
}

fn has_visible_stroke(node: &Node) -> bool {
    node.stroke.weight > 0.0 && node.strokes.iter().any(|p| p.visible && p.opacity > 0.0)
}

fn first_visible_color(paints: &[Paint]) -> Option<Color> {
    paints.iter().rev().find(|p| p.visible && p.opacity > 0.0).map(Paint::preview_color)
}

fn hex_rgb(color: Color) -> String {
    format!("#{}", color.to_hex())
}

fn clamp_opacity(v: f32) -> f32 {
    if v.is_finite() { v.clamp(0.0, 1.0) } else { 1.0 }
}

fn clamp_font_size(size: f64) -> u32 {
    if size.is_finite() { (size.round() as i64).clamp(10, 288) as u32 } else { 14 }
}

fn round2(v: f64) -> f64 {
    if v.is_finite() { (v * 100.0).round() / 100.0 } else { 0.0 }
}

fn miro_shape_kind(node: &Node) -> &'static str {
    match &node.kind {
        NodeKind::Ellipse { .. } => "circle",
        NodeKind::Polygon { count } => match count {
            3 => "triangle",
            4 => "rhombus",
            5 => "pentagon",
            6 => "hexagon",
            8 => "octagon",
            _ => "rectangle",
        },
        NodeKind::Star { .. } => "star",
        _ => {
            if node.corners.radii.iter().any(|&r| r >= 2.0) {
                "round_rectangle"
            } else {
                "rectangle"
            }
        }
    }
}

fn stroke_dash_style(dashes: &[f64]) -> &'static str {
    match dashes.first().copied() {
        None => "normal",
        Some(d) if d <= 3.0 => "dotted",
        Some(_) => "dashed",
    }
}

fn miro_stroke_cap(cap: StrokeCap) -> &'static str {
    match cap {
        StrokeCap::None | StrokeCap::Round | StrokeCap::Square => "none",
        StrokeCap::LineArrow => "stealth",
        StrokeCap::TriangleArrow => "filled_triangle",
        StrokeCap::ReversedTriangle => "triangle",
        StrokeCap::CircleFilled => "filled_oval",
        StrokeCap::DiamondFilled => "filled_diamond",
    }
}

fn miro_align_h(align: TextAlignH) -> &'static str {
    match align {
        TextAlignH::Left | TextAlignH::Justified => "left",
        TextAlignH::Center => "center",
        TextAlignH::Right => "right",
    }
}

fn miro_align_v(align: TextAlignV) -> &'static str {
    match align {
        TextAlignV::Top => "top",
        TextAlignV::Middle => "middle",
        TextAlignV::Bottom => "bottom",
    }
}

/// Convert plain text into Miro's safe HTML subset (`<p>`, `<strong>`, `<em>`).
pub fn text_to_miro_html(text: &str, bold: bool, italic: bool) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let escaped = escape_html(line);
        out.push_str("<p>");
        if bold {
            out.push_str("<strong>");
        }
        if italic {
            out.push_str("<em>");
        }
        out.push_str(&escaped);
        if italic {
            out.push_str("</em>");
        }
        if bold {
            out.push_str("</strong>");
        }
        out.push_str("</p>");
    }
    if out.is_empty() {
        out.push_str("<p></p>");
    }
    out
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Execute `plan` against the Miro REST API v2 at `api_base`.
pub fn execute_plan(plan: &MiroPlan, options: &MiroOptions, api_base: &str, ctx: &ExportContext<'_>) -> Result<ExportResult, String> {
    let base = api_base.trim_end_matches('/');
    let total_steps = 1 + plan.total_items();
    let mut done = 0usize;

    // 1. Resolve or create target board.
    ctx.check_cancelled()?;
    let (board_id, view_link) = match &options.board_id {
        Some(existing) => {
            ctx.progress("Checking target Miro board…", done, total_steps);
            let url = format!("{base}/boards/{existing}");
            let reply = miro_request(ctx, HttpRequest::get_json(url, &options.access_token))?;
            let id = reply["id"].as_str().unwrap_or(existing).to_string();
            let link = reply["viewLink"].as_str().map(str::to_string).unwrap_or_else(|| format!("https://miro.com/app/board/{id}/"));
            (id, link)
        }
        None => {
            ctx.progress("Creating Miro board…", done, total_steps);
            let payload = json!({
                "name": plan.board_name,
                "description": "Exported from Afterburn",
            });
            let url = format!("{base}/boards");
            let reply = miro_request(ctx, HttpRequest::post_json(url, &options.access_token, payload.to_string()))?;
            let id = reply["id"].as_str().ok_or_else(|| "Miro did not return a board ID.".to_string())?.to_string();
            let link = reply["viewLink"].as_str().map(str::to_string).unwrap_or_else(|| format!("https://miro.com/app/board/{id}/"));
            (id, link)
        }
    };
    done += 1;

    let mut warnings = plan.warnings.clone();

    // 2. Create frames.
    let mut frame_ids: Vec<String> = Vec::with_capacity(plan.frames.len());
    for (i, frame) in plan.frames.iter().enumerate() {
        ctx.check_cancelled()?;
        ctx.progress(format!("Creating frame {}/{}…", i + 1, plan.frames.len()), done, total_steps);
        let payload = frame_payload(frame);
        let url = format!("{base}/boards/{board_id}/frames");
        let reply = miro_request(ctx, HttpRequest::post_json(url, &options.access_token, payload.to_string()))?;
        let id = reply["id"].as_str().ok_or_else(|| format!("Miro did not return an ID for frame '{}'.", frame.title))?.to_string();
        frame_ids.push(id);
        done += 1;
    }

    // 3. Create shapes.
    let mut shape_ids: Vec<Option<String>> = vec![None; plan.shapes.len()];
    let mut created_shapes = 0usize;
    for (i, shape) in plan.shapes.iter().enumerate() {
        ctx.check_cancelled()?;
        ctx.progress(format!("Creating shapes ({}/{})…", i + 1, plan.shapes.len()), done, total_steps);
        let parent_id = shape.parent_frame.and_then(|fi| frame_ids.get(fi)).map(String::as_str);
        let payload = shape_payload(shape, parent_id);
        let url = format!("{base}/boards/{board_id}/shapes");
        let reply = miro_request(ctx, HttpRequest::post_json(url, &options.access_token, payload.to_string()))?;
        if let Some(id) = reply["id"].as_str() {
            if let Some(slot) = shape_ids.get_mut(i) {
                *slot = Some(id.to_string());
            }
            created_shapes += 1;
        } else {
            warnings.push(format!("Miro did not return an item ID for shape node {}.", shape.source_id));
        }
        done += 1;
    }

    // 4. Create standalone text items.
    let mut created_texts = 0usize;
    for (i, text) in plan.texts.iter().enumerate() {
        ctx.check_cancelled()?;
        ctx.progress(format!("Creating text ({}/{})…", i + 1, plan.texts.len()), done, total_steps);
        let parent_id = text.parent_frame.and_then(|fi| frame_ids.get(fi)).map(String::as_str);
        let payload = text_payload(text, parent_id);
        let url = format!("{base}/boards/{board_id}/texts");
        let _ = miro_request(ctx, HttpRequest::post_json(url, &options.access_token, payload.to_string()))?;
        created_texts += 1;
        done += 1;
    }

    // 5. Create connectors.
    let mut created_connectors = 0usize;
    for (i, conn) in plan.connectors.iter().enumerate() {
        ctx.check_cancelled()?;
        ctx.progress(format!("Creating connectors ({}/{})…", i + 1, plan.connectors.len()), done, total_steps);
        let start_id = shape_ids.get(conn.start_shape).and_then(|s| s.as_deref());
        let end_id = shape_ids.get(conn.end_shape).and_then(|s| s.as_deref());
        let (Some(start_id), Some(end_id)) = (start_id, end_id) else {
            warnings.push(format!("Skipped connector {} because one of its target shapes failed to create.", conn.source_id));
            done += 1;
            continue;
        };
        let payload = connector_payload(conn, start_id, end_id);
        let url = format!("{base}/boards/{board_id}/connectors");
        match miro_request(ctx, HttpRequest::post_json(url, &options.access_token, payload.to_string())) {
            Ok(_) => created_connectors += 1,
            Err(err) => warnings.push(format!("Could not create connector {}: {err}", conn.source_id)),
        }
        done += 1;
    }

    ctx.progress("Finished exporting to Miro.", total_steps, total_steps);

    let mut counts = Vec::new();
    if !frame_ids.is_empty() {
        counts.push(("Frames".into(), frame_ids.len()));
    }
    if created_shapes > 0 {
        counts.push(("Shapes".into(), created_shapes));
    }
    if created_texts > 0 {
        counts.push(("Text items".into(), created_texts));
    }
    if created_connectors > 0 {
        counts.push(("Connectors".into(), created_connectors));
    }

    let summary = format!(
        "Exported to Miro: {} frame(s), {} shape(s), {} text item(s), {} connector(s).",
        frame_ids.len(),
        created_shapes,
        created_texts,
        created_connectors
    );
    Ok(ExportResult { summary, url: Some(view_link), counts, warnings })
}

pub fn frame_payload(frame: &PlannedFrame) -> Value {
    let mut style = serde_json::Map::new();
    if let Some(fill) = &frame.fill_color {
        style.insert("fillColor".into(), json!(fill));
    }
    let mut body = json!({
        "data": {
            "title": frame.title,
            "format": "custom",
            "type": "freeform",
        },
        "position": {
            "x": frame.x,
            "y": frame.y,
            "origin": "center",
        },
        "geometry": {
            "width": frame.width,
            "height": frame.height,
        },
    });
    if !style.is_empty() {
        body["style"] = Value::Object(style);
    }
    body
}

pub fn shape_payload(shape: &PlannedShape, parent_frame_id: Option<&str>) -> Value {
    let mut style = serde_json::Map::new();
    if let Some(fill) = &shape.fill_color {
        style.insert("fillColor".into(), json!(fill));
        if let Some(opacity) = shape.fill_opacity {
            style.insert("fillOpacity".into(), json!(format!("{opacity:.2}")));
        }
    } else {
        style.insert("fillOpacity".into(), json!("0.0"));
    }
    if let Some(border) = &shape.border_color {
        style.insert("borderColor".into(), json!(border));
        style.insert("borderStyle".into(), json!(shape.border_style));
        if let Some(w) = shape.border_width {
            style.insert("borderWidth".into(), json!(format!("{w:.1}")));
        }
        if let Some(opacity) = shape.border_opacity {
            style.insert("borderOpacity".into(), json!(format!("{opacity:.2}")));
        }
    } else {
        style.insert("borderOpacity".into(), json!("0.0"));
    }
    if let Some(color) = &shape.text_color {
        style.insert("color".into(), json!(color));
    }
    if let Some(size) = shape.font_size {
        style.insert("fontSize".into(), json!(size.to_string()));
    }
    style.insert("textAlign".into(), json!(shape.text_align));
    style.insert("textAlignVertical".into(), json!(shape.text_align_vertical));

    let mut data = json!({ "shape": shape.shape });
    if !shape.content_html.is_empty() {
        data["content"] = json!(shape.content_html);
    }

    let mut body = json!({
        "data": data,
        "style": Value::Object(style),
        "position": {
            "x": shape.x,
            "y": shape.y,
            "origin": "center",
        },
        "geometry": {
            "width": shape.width,
            "height": shape.height,
        },
    });
    if let Some(pid) = parent_frame_id {
        body["parent"] = json!({ "id": pid });
    }
    body
}

pub fn text_payload(text: &PlannedText, parent_frame_id: Option<&str>) -> Value {
    let mut style = serde_json::Map::new();
    if let Some(color) = &text.color {
        style.insert("color".into(), json!(color));
    }
    style.insert("fontSize".into(), json!(text.font_size.to_string()));
    style.insert("textAlign".into(), json!(text.text_align));

    let mut body = json!({
        "data": {
            "content": text.content_html,
        },
        "style": Value::Object(style),
        "position": {
            "x": text.x,
            "y": text.y,
            "origin": "center",
        },
        "geometry": {
            "width": text.width,
        },
    });
    if let Some(pid) = parent_frame_id {
        body["parent"] = json!({ "id": pid });
    }
    body
}

pub fn connector_payload(conn: &PlannedConnector, start_id: &str, end_id: &str) -> Value {
    json!({
        "shape": conn.routing,
        "startItem": {
            "id": start_id,
            "snapTo": conn.start_snap,
        },
        "endItem": {
            "id": end_id,
            "snapTo": conn.end_snap,
        },
        "style": {
            "strokeColor": conn.stroke_color,
            "strokeWidth": format!("{:.1}", conn.stroke_width),
            "strokeStyle": conn.stroke_style,
            "startStrokeCap": conn.start_cap,
            "endStrokeCap": conn.end_cap,
        },
    })
}

fn miro_request(ctx: &ExportContext<'_>, req: HttpRequest) -> Result<Value, String> {
    for attempt in 0..=MAX_RATE_LIMIT_RETRIES {
        ctx.check_cancelled()?;
        let resp = ctx.http.send(&req)?;
        if resp.is_success() {
            if resp.body.trim().is_empty() {
                return Ok(json!({}));
            }
            return serde_json::from_str(&resp.body).map_err(|e| format!("Miro returned invalid JSON: {e}"));
        }
        if resp.status == 429 && attempt < MAX_RATE_LIMIT_RETRIES {
            let wait_secs = resp.header("retry-after").and_then(|v| v.parse::<u64>().ok()).unwrap_or(1 << attempt).clamp(1, 10);
            std::thread::sleep(Duration::from_secs(wait_secs));
            continue;
        }
        return Err(describe_miro_error(&resp));
    }
    Err("Miro rate limit exceeded. Please wait a moment and try again.".into())
}

fn describe_miro_error(resp: &HttpResponse) -> String {
    let detail = serde_json::from_str::<Value>(&resp.body)
        .ok()
        .and_then(|v| v["message"].as_str().or_else(|| v["error"].as_str()).map(str::to_string))
        .filter(|s| !s.trim().is_empty());
    match resp.status {
        401 => "Miro rejected the access token (401 Unauthorized). Check that your token is valid and not expired.".into(),
        403 => "Miro denied access (403 Forbidden). Ensure your token has the boards:write scope.".into(),
        404 => "Miro board not found (404). Check the board ID or URL.".into(),
        429 => "Miro rate limit reached (429 Too Many Requests). Try again shortly.".into(),
        code => match detail {
            Some(msg) => format!("Miro API error ({code}): {msg}"),
            None => format!("Miro API error ({code})."),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    use crate::http::HttpClient;
    use figcraft_doc::{Corners, Node, NodeKind, StrokeProps, TextData, VectorNetwork};
    use figcraft_geom::Affine;

    fn sample_map() -> (Document, NodeId, NodeId, NodeId, NodeId) {
        let mut doc = Document::new("Checkout Flow");
        let page1 = doc.pages[0];
        if let Some(p) = doc.node_mut(page1) {
            p.name = "Overview".into();
        }

        // Card A: rounded frame with title + body text (should collapse into 1 Miro shape)
        let card_a = doc.alloc_id();
        let mut na = Node::new(card_a, NodeKind::Frame, "Cart Card", 240.0, 120.0);
        na.transform = Affine::translate((100.0, 100.0));
        na.corners = Corners { radii: [8.0; 4], smoothing: 0.0 };
        na.fills = vec![Paint::solid(Color::from_rgb8_const(0xFF, 0xF8, 0xE7))];
        na.strokes = vec![Paint::solid(Color::from_rgb8_const(0xD9, 0x7A, 0x06))];
        na.stroke = StrokeProps { weight: 2.0, ..Default::default() };
        doc.insert(na, page1, None).unwrap();

        let title_a = doc.alloc_id();
        let mut ta = Node::new(title_a, NodeKind::Text(TextData { characters: "Cart".into(), ..Default::default() }), "Title", 200.0, 24.0);
        ta.transform = Affine::translate((16.0, 16.0));
        doc.insert(ta, card_a, None).unwrap();

        let body_a = doc.alloc_id();
        let mut ba = Node::new(
            body_a,
            NodeKind::Text(TextData { characters: "Validates <items> & totals".into(), ..Default::default() }),
            "Body",
            200.0,
            40.0,
        );
        ba.transform = Affine::translate((16.0, 48.0));
        doc.insert(ba, card_a, None).unwrap();

        // Card B: simple rectangle
        let card_b = doc.alloc_id();
        let mut nb = Node::new(card_b, NodeKind::Rectangle, "Payment", 200.0, 100.0);
        nb.transform = Affine::translate((460.0, 110.0));
        nb.fills = vec![Paint::solid(Color::from_rgb8_const(0xE8, 0xF4, 0xFD))];
        doc.insert(nb, page1, None).unwrap();

        // Arrow vector from Card A right edge (340, 160) to Card B left edge (460, 160)
        let arrow = doc.alloc_id();
        let mut net = VectorNetwork::from_points(&[Point::new(0.0, 0.0), Point::new(120.0, 0.0)], false);
        net.vertices[1].cap = Some(StrokeCap::TriangleArrow);
        let mut na_arrow = Node::new(arrow, NodeKind::Vector { network: net }, "Arrow", 120.0, 1.0);
        na_arrow.transform = Affine::translate((340.0, 160.0));
        na_arrow.fills.clear();
        na_arrow.strokes = vec![Paint::solid(Color::from_rgb8_const(0x22, 0x22, 0x22))];
        na_arrow.stroke = StrokeProps { weight: 2.0, dashes: vec![6.0, 4.0], ..Default::default() };
        doc.insert(na_arrow, page1, None).unwrap();

        // Standalone note text on page 1
        let note = doc.alloc_id();
        let mut nn = Node::new(note, NodeKind::Text(TextData { characters: "Page caption".into(), ..Default::default() }), "Caption", 160.0, 20.0);
        nn.transform = Affine::translate((100.0, 260.0));
        doc.insert(nn, page1, None).unwrap();

        // Second page for WholeMap testing
        let page2 = doc.add_page("Billing Detail");
        let card_c = doc.alloc_id();
        let mut nc = Node::new(card_c, NodeKind::Ellipse { start: 0.0, sweep: std::f64::consts::TAU, inner: 0.0 }, "Webhook", 140.0, 140.0);
        nc.transform = Affine::translate((50.0, 50.0));
        doc.insert(nc, page2, None).unwrap();

        (doc, page1, page2, card_a, card_b)
    }

    fn base_options() -> MiroOptions {
        MiroOptions {
            access_token: "test-token".into(),
            board_id: None,
            board_name: "Checkout Flow".into(),
            wrap_in_frames: true,
            include_connectors: true,
            connector_style: "elbowed".into(),
        }
    }

    #[test]
    fn parses_board_ids_and_urls() {
        assert_eq!(parse_board_id("uXjVOabc123=").unwrap(), "uXjVOabc123=");
        assert_eq!(parse_board_id("https://miro.com/app/board/uXjVOabc123=/").unwrap(), "uXjVOabc123=");
        assert_eq!(parse_board_id("https://miro.com/app/board/uXjVOabc123=/?moveToWidget=999").unwrap(), "uXjVOabc123=");
        assert!(parse_board_id("").is_err());
        assert!(parse_board_id("https://miro.com/app/board/../etc/passwd").is_err());
    }

    #[test]
    fn plans_current_page_with_collapsed_card_text_and_snapped_connector() {
        let (doc, page1, _, card_a, card_b) = sample_map();
        let target = ExportTarget { doc, active_page: page1, selection: Vec::new(), scope: ExportScope::CurrentPage };
        let plan = plan_board(&target, &base_options()).unwrap();

        assert_eq!(plan.frames.len(), 1);
        assert_eq!(plan.frames[0].title, "Overview");
        assert_eq!(plan.shapes.len(), 2);
        assert_eq!(plan.texts.len(), 1, "card texts collapsed into shape; standalone caption kept");
        assert_eq!(plan.connectors.len(), 1);

        let shape_a = &plan.shapes[0];
        assert_eq!(shape_a.source_id, card_a);
        assert_eq!(shape_a.shape, "round_rectangle");
        assert!(shape_a.content_html.contains("Cart"));
        assert!(shape_a.content_html.contains("Validates &lt;items&gt; &amp; totals"));
        assert_eq!(shape_a.fill_color.as_deref(), Some("#FFF8E7"));
        assert_eq!(shape_a.border_color.as_deref(), Some("#D97A06"));
        assert_eq!(shape_a.parent_frame, Some(0));

        let conn = &plan.connectors[0];
        assert_eq!(plan.shapes[conn.start_shape].source_id, card_a);
        assert_eq!(plan.shapes[conn.end_shape].source_id, card_b);
        assert_eq!(conn.start_snap, "right");
        assert_eq!(conn.end_snap, "left");
        assert_eq!(conn.end_cap, "filled_triangle");
        assert_eq!(conn.stroke_style, "dashed");
    }

    #[test]
    fn plans_whole_map_as_side_by_side_frames() {
        let (doc, page1, _, _, _) = sample_map();
        let target = ExportTarget { doc, active_page: page1, selection: Vec::new(), scope: ExportScope::WholeMap };
        let plan = plan_board(&target, &base_options()).unwrap();

        assert_eq!(plan.frames.len(), 2);
        assert_eq!(plan.frames[0].title, "Overview");
        assert_eq!(plan.frames[1].title, "Billing Detail");
        assert!(plan.frames[0].x < plan.frames[1].x, "second page frame sits to the right of the first");
        assert_eq!(plan.shapes.last().unwrap().shape, "circle");
        assert_eq!(plan.shapes.last().unwrap().parent_frame, Some(1));
    }

    #[test]
    fn plans_selection_without_frame_centered_at_origin() {
        let (doc, page1, _, card_a, _) = sample_map();
        let mut opts = base_options();
        opts.wrap_in_frames = false;
        let target = ExportTarget { doc, active_page: page1, selection: vec![card_a], scope: ExportScope::Selection };
        let plan = plan_board(&target, &opts).unwrap();

        assert!(plan.frames.is_empty());
        assert_eq!(plan.shapes.len(), 1);
        assert_eq!(plan.shapes[0].parent_frame, None);
        assert_eq!((plan.shapes[0].x, plan.shapes[0].y), (0.0, 0.0));
    }

    struct MockHttp {
        requests: Mutex<Vec<HttpRequest>>,
        next_id: Mutex<u64>,
        status: u16,
    }

    impl MockHttp {
        fn new() -> Self {
            Self { requests: Mutex::new(Vec::new()), next_id: Mutex::new(100), status: 201 }
        }

        fn with_status(status: u16) -> Self {
            Self { requests: Mutex::new(Vec::new()), next_id: Mutex::new(100), status }
        }
    }

    impl HttpClient for MockHttp {
        fn send(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
            self.requests.lock().unwrap().push(req.clone());
            if self.status >= 400 {
                return Ok(HttpResponse { status: self.status, headers: BTreeMap::new(), body: json!({"message": "nope"}).to_string() });
            }
            let mut id = self.next_id.lock().unwrap();
            *id += 1;
            let body = if req.url.ends_with("/boards") || req.method == "GET" {
                json!({"id": "uXjVMock=", "viewLink": "https://miro.com/app/board/uXjVMock=/"}).to_string()
            } else {
                json!({"id": format!("item_{}", *id)}).to_string()
            };
            Ok(HttpResponse { status: self.status, headers: BTreeMap::new(), body })
        }
    }

    #[test]
    fn executes_plan_against_miro_v2_endpoints_in_order() {
        let (doc, page1, _, _, _) = sample_map();
        let target = ExportTarget { doc, active_page: page1, selection: Vec::new(), scope: ExportScope::CurrentPage };
        let opts = base_options();
        let plan = plan_board(&target, &opts).unwrap();

        let http = MockHttp::new();
        let cancel = AtomicBool::new(false);
        let progress_calls = Mutex::new(0usize);
        let ctx = ExportContext {
            http: &http,
            cancel: &cancel,
            on_progress: &|_| {
                *progress_calls.lock().unwrap() += 1;
            },
        };
        let result = execute_plan(&plan, &opts, MIRO_API_BASE, &ctx).unwrap();
        assert_eq!(result.url.as_deref(), Some("https://miro.com/app/board/uXjVMock=/"));
        assert!(*progress_calls.lock().unwrap() >= 5);

        let reqs = http.requests.lock().unwrap();
        let urls: Vec<&str> = reqs.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "https://api.miro.com/v2/boards",
                "https://api.miro.com/v2/boards/uXjVMock=/frames",
                "https://api.miro.com/v2/boards/uXjVMock=/shapes",
                "https://api.miro.com/v2/boards/uXjVMock=/shapes",
                "https://api.miro.com/v2/boards/uXjVMock=/texts",
                "https://api.miro.com/v2/boards/uXjVMock=/connectors",
            ]
        );
        // Verify connector links the two created shape IDs (item_103 -> item_104).
        let conn_body: Value = serde_json::from_str(reqs[5].body.as_deref().unwrap()).unwrap();
        assert_eq!(conn_body["startItem"]["id"], "item_103");
        assert_eq!(conn_body["endItem"]["id"], "item_104");
        assert_eq!(conn_body["startItem"]["snapTo"], "right");
        assert_eq!(conn_body["endItem"]["snapTo"], "left");
        // Verify shape is parented to created frame (item_102).
        let shape_body: Value = serde_json::from_str(reqs[2].body.as_deref().unwrap()).unwrap();
        assert_eq!(shape_body["parent"]["id"], "item_102");
    }

    #[test]
    fn targets_existing_board_and_reports_auth_errors_cleanly() {
        let (doc, page1, _, _, _) = sample_map();
        let target = ExportTarget { doc, active_page: page1, selection: Vec::new(), scope: ExportScope::CurrentPage };
        let mut opts = base_options();
        opts.board_id = Some("uXjVExisting=".into());
        let plan = plan_board(&target, &opts).unwrap();

        let http_ok = MockHttp::new();
        let cancel = AtomicBool::new(false);
        let ctx_ok = ExportContext { http: &http_ok, cancel: &cancel, on_progress: &|_| {} };
        execute_plan(&plan, &opts, MIRO_API_BASE, &ctx_ok).unwrap();
        assert_eq!(http_ok.requests.lock().unwrap()[0].method, "GET");
        assert_eq!(http_ok.requests.lock().unwrap()[0].url, "https://api.miro.com/v2/boards/uXjVExisting=");

        let http_401 = MockHttp::with_status(401);
        let ctx_401 = ExportContext { http: &http_401, cancel: &cancel, on_progress: &|_| {} };
        let err = execute_plan(&plan, &opts, MIRO_API_BASE, &ctx_401).unwrap_err();
        assert!(err.contains("401 Unauthorized"));

        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        let err = execute_plan(&plan, &opts, MIRO_API_BASE, &ctx_ok).unwrap_err();
        assert!(err.contains("cancelled"));
    }

    #[test]
    fn registry_contains_builtin_miro_exporter() {
        let reg = crate::Registry::builtin();
        let miro = reg.get("miro").unwrap();
        assert_eq!(miro.name(), "Miro");
        assert!(!miro.fields().is_empty());
    }
}
