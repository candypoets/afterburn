//! Read-only map navigation. The caller owns shortcut/text-focus and overlay routing.
//! Search state belongs to the egui context; no document or composer state is used for it.

use std::collections::HashSet;

use egui::{Id, Key, Modifiers};
use figcraft_doc::{Document, Node, NodeId, NodeKind};

use crate::{FigApp, page_tree};

#[derive(Clone, Default)]
struct State {
    open: bool,
    document: Option<u64>,
    query: String,
    selected: Option<NodeId>,
    focus: bool,
}

fn state_id() -> Id {
    Id::new("map_navigation_search")
}

fn input_id() -> Id {
    state_id().with("query")
}

fn state(ctx: &egui::Context) -> State {
    ctx.data(|data| data.get_temp::<State>(state_id())).unwrap_or_default()
}

/// Whether the map search overlay currently owns keyboard routing.
pub fn search_open(ctx: &egui::Context) -> bool {
    state(ctx).open
}

/// Close search, returning whether it consumed the cancellation. Does not clear selection.
/// Route Escape here before dispatching `map.selectNone`.
pub fn close_search(ctx: &egui::Context) -> bool {
    let mut search = state(ctx);
    if !search.open {
        return false;
    }
    search.open = false;
    search.focus = false;
    ctx.data_mut(|data| data.insert_temp(state_id(), search));
    ctx.memory_mut(|memory| memory.surrender_focus(input_id()));
    ctx.request_repaint();
    true
}

fn visible(node: &Node) -> bool {
    node.visible && node.opacity.is_finite() && node.opacity > 0.0 && !matches!(node.kind, NodeKind::Section { contents_hidden: true })
}

fn connector_vector(node: &Node) -> bool {
    matches!(
        &node.kind,
        NodeKind::Vector { network }
            if network.regions.is_empty() || !node.fills.iter().any(|paint| paint.visible && paint.opacity > 0.0)
    )
}

fn decoration(node: &Node) -> bool {
    let name = node.name.trim().to_ascii_lowercase();
    matches!(name.as_str(), "page bounds" | "page background" | "background" | "decoration" | "divider" | "separator")
        || matches!(node.kind, NodeKind::Line | NodeKind::Slice)
        || connector_vector(node)
}

/// Visible descendants in reading order, with cycle protection for imported documents.
fn content_nodes(doc: &Document, root: NodeId) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(node) = doc.node(id) else { continue };
        if !visible(node) || decoration(node) {
            continue;
        }
        out.push(id);
        stack.extend(node.children.iter().rev().copied());
    }
    reading_order(doc, &mut out);
    out
}

fn reading_order(doc: &Document, ids: &mut [NodeId]) {
    // Stable sort: coincident layers retain their document order. Non-finite imported positions
    // sort last, rather than entering a partial float comparison.
    ids.sort_by_cached_key(|id| {
        let bounds = doc.world_bounds(*id);
        let coord = |value: f64| if value.is_finite() { value } else { f64::MAX };
        bounds.map(|rect| (Ordered(coord(rect.y0)), Ordered(coord(rect.x0)))).unwrap_or((Ordered(f64::MAX), Ordered(f64::MAX)))
    });
}

#[derive(Clone, Copy)]
struct Ordered(f64);

impl PartialEq for Ordered {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Ordered {}
impl PartialOrd for Ordered {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Ordered {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

fn has_content(doc: &Document, id: NodeId) -> bool {
    content_nodes(doc, id).iter().any(|id| {
        doc.node(*id).is_some_and(|node| {
            node.kind.text().is_some_and(|text| !text.characters.trim().is_empty())
                || node.plugin_data.contains_key(crate::new_page::DETAIL_PAGE_KEY)
                || node.plugin_data.contains_key("afterburn.video")
                || node.fills.iter().any(|p| p.visible && p.opacity > 0.0 && matches!(p.kind, figcraft_color::PaintKind::Image { .. }))
        })
    })
}

fn container(node: &Node) -> bool {
    matches!(node.kind, NodeKind::Frame | NodeKind::Group | NodeKind::Component { .. } | NodeKind::Instance { .. })
}

fn box_area(doc: &Document, id: NodeId) -> f64 {
    doc.world_bounds(id)
        .map(|b| (b.x1 - b.x0).max(0.0) * (b.y1 - b.y0).max(0.0))
        .filter(|area| area.is_finite())
        .unwrap_or(f64::MAX)
}

/// Prefer the smallest bounding box containing `point` so a large enclosing container,
/// connector group, or misplaced background frame never swallows clicks on a smaller box
/// visually inside it. Equal-area ties prefer the later (topmost) candidate.
fn smallest_at(doc: &Document, candidates: impl IntoIterator<Item = NodeId>, point: figcraft_geom::Point) -> Option<NodeId> {
    let mut best: Option<(NodeId, f64)> = None;
    for id in candidates {
        if !doc.world_bounds(id).is_some_and(|b| b.contains(point)) {
            continue;
        }
        let area = box_area(doc, id);
        if best.is_none_or(|(_, best_area)| area <= best_area) {
            best = Some((id, area));
        }
    }
    best.map(|(id, _)| id)
}

fn shape_box(doc: &Document, id: NodeId, node: &Node) -> bool {
    if !matches!(node.kind, NodeKind::Rectangle | NodeKind::Ellipse { .. } | NodeKind::Polygon { .. } | NodeKind::Star { .. }) {
        return false;
    }
    if !visible(node) || decoration(node) || node.is_mask {
        return false;
    }
    let has_fill = node.fills.iter().any(|p| p.visible && p.opacity > 0.0);
    let has_stroke = node.strokes.iter().any(|p| p.visible && p.opacity > 0.0) && node.stroke.weight > 0.0;
    if !has_fill && !has_stroke {
        return false;
    }
    // Skip stroke-less white/opaque text-mask rectangles (e.g. lifeline label masks) so clicks hit
    // the text label directly instead of the backing mask.
    let lower = node.name.trim().to_ascii_lowercase();
    if !has_stroke && (lower.contains("mask") || lower.ends_with(" bar") || lower == "accent" || lower == "bar") {
        return false;
    }
    let Some(b) = doc.world_bounds(id) else { return false };
    let w = (b.x1 - b.x0).max(0.0);
    let h = (b.y1 - b.y0).max(0.0);
    if w < 16.0 || h < 16.0 {
        return false;
    }
    // If this rectangle covers >= 80% of its immediate container parent (e.g. a card's own
    // background fill rect inside a card Frame), let the parent Frame represent the box instead.
    if let Some(pid) = node.parent
        && let Some(pn) = doc.node(pid)
        && container(pn)
        && let Some(pb) = doc.world_bounds(pid)
    {
        let p_area = (pb.x1 - pb.x0).max(0.0) * (pb.y1 - pb.y0).max(0.0);
        if p_area > 0.0 && (w * h) >= p_area * 0.80 {
            return false;
        }
    }
    true
}

/// Collect every visible, non-decoration container box, flat visual shape box (e.g. a rectangle
/// panel, table cell, or diagram box inside a flat sheet), and text leaf containing `point`
/// anywhere under `page` in paint order, respecting `clip: true` ancestors and descending through
/// `Section`s as well as nested `Frame`/`Group` containers.
fn collect_boxes_at(doc: &Document, id: NodeId, point: figcraft_geom::Point, boxes: &mut Vec<NodeId>, leaves: &mut Vec<NodeId>, seen: &mut HashSet<NodeId>) {
    if !seen.insert(id) {
        return;
    }
    let Some(node) = doc.node(id) else { return };
    if !visible(node) || decoration(node) {
        return;
    }
    if !node.is_page() {
        let inside = doc.world_bounds(id).is_some_and(|b| b.contains(point));
        if node.kind.is_frame_like() && node.clip && !inside {
            return;
        }
        if inside {
            if (container(node) || node.plugin_data.contains_key(crate::new_page::DETAIL_PAGE_KEY)) && has_content(doc, id) {
                boxes.push(id);
            } else if shape_box(doc, id, node) {
                boxes.push(id);
            } else if node.kind.text().is_some_and(|t| !t.characters.trim().is_empty()) {
                leaves.push(id);
            }
        }
    }
    for &child in &node.children {
        collect_boxes_at(doc, child, point, boxes, leaves, seen);
    }
}

/// Whether `outer`'s world bounds substantially contain `inner`'s world bounds.
fn visually_contains(doc: &Document, outer: NodeId, inner: NodeId) -> bool {
    let (Some(a), Some(b)) = (doc.world_bounds(outer), doc.world_bounds(inner)) else { return false };
    let tol = 4.0;
    b.x0 >= a.x0 - tol && b.y0 >= a.y0 - tol && b.x1 <= a.x1 + tol && b.y1 <= a.y1 + tol
}

/// The boxes under `point`, ordered from outermost card container down to the innermost matching
/// box/text. Searches across the entire page tree so a smaller child box (whether a nested Frame
/// or a flat Rectangle panel/cell/actor box inside a sheet Frame) is always reachable directly,
/// even when nested inside a board/zone/Section or overlapped in Z-order by a larger frame.
pub(crate) fn boxes_at(doc: &Document, page: NodeId, point: figcraft_geom::Point) -> Vec<NodeId> {
    let Some(_) = doc.node(page).filter(|node| node.is_page() && visible(node)) else { return Vec::new() };
    let mut boxes = Vec::new();
    let mut leaves = Vec::new();
    let mut seen = HashSet::new();
    collect_boxes_at(doc, page, point, &mut boxes, &mut leaves, &mut seen);

    // Pick the smallest containing box (container or flat shape box) anywhere on the page
    // (equal-area ties prefer the later / topmost node in paint order). Fall back to bare text
    // cards on the page.
    let best = smallest_at(doc, boxes.iter().copied(), point).or_else(|| {
        let page_cards = cards(doc, page);
        smallest_at(doc, page_cards, point)
    });
    let Some(best) = best else { return Vec::new() };

    // Build ancestor chain from the outermost container card down to `best`.
    let mut chain = vec![best];
    let mut cur = best;
    while let Some(pid) = doc.node(cur).and_then(|n| n.parent) {
        if pid == page {
            break;
        }
        if let Some(pn) = doc.node(pid)
            && visible(pn)
            && !decoration(pn)
            && container(pn)
        {
            chain.push(pid);
        }
        cur = pid;
    }
    chain.reverse();

    // Append the smallest containing text leaf inside `best` (either a structural descendant of
    // `best` or a sibling text visually inside a flat Rectangle box `best`) so double-click and
    // Cmd/Ctrl+click can still target the exact text element inside the box.
    let best_parent = doc.node(best).and_then(|n| n.parent);
    if let Some(leaf) = smallest_at(
        doc,
        leaves.into_iter().filter(|&lid| {
            lid != best
                && (doc.is_ancestor(best, lid)
                    || (doc.node(lid).and_then(|n| n.parent) == best_parent && visually_contains(doc, best, lid)))
        }),
        point,
    ) {
        chain.push(leaf);
    }
    chain
}

/// The box a click on `chain` selects:
/// - `deep` (Cmd/Ctrl+click): the innermost element (`chain.last()`).
/// - Normal click: immediately selects the deepest visual box (container Frame/Group or flat
///   Rectangle box) under the pointer so child boxes inside board/zone/sheet frames are selectable
///   on the first click. When a standalone text leaf sits directly on a large flat multi-element
///   sheet frame (no small card/box around it), selects that text block directly instead of the
///   whole sheet.
pub(crate) fn click_target(doc: &Document, chain: &[NodeId], selection: &[NodeId], deep: bool) -> Option<NodeId> {
    if deep {
        return chain.last().copied();
    }
    let deepest_box = chain.iter().rev().copied().find(|id| {
        doc.node(*id)
            .is_some_and(|n| container(n) || n.plugin_data.contains_key(crate::new_page::DETAIL_PAGE_KEY) || shape_box(doc, *id, n))
    });
    if let Some(leaf) = chain.last().copied()
        && Some(leaf) != deepest_box
    {
        // If already drilled into a deeper leaf (e.g. text inside a card), clicking a sibling text
        // keeps the user at that leaf depth.
        if let Some(leaf_parent) = doc.node(leaf).and_then(|n| n.parent)
            && selection.iter().any(|s| doc.node(*s).and_then(|n| n.parent) == Some(leaf_parent))
        {
            return Some(leaf);
        }
        // If the only enclosing box is a huge flat sheet/board frame (many direct children and
        // far larger than the clicked text), select the text block directly on the first click.
        if let Some(b_id) = deepest_box
            && let Some(b_node) = doc.node(b_id)
            && container(b_node)
            && b_node.children.len() >= 10
        {
            let b_area = box_area(doc, b_id);
            let l_area = box_area(doc, leaf);
            if l_area > 0.0 && b_area > l_area * 8.0 {
                return Some(leaf);
            }
        }
    }
    deepest_box.or_else(|| chain.first().copied())
}

/// The box one level inside `current` along `chain`: what a double-click selects.
pub(crate) fn inner(chain: &[NodeId], current: NodeId) -> Option<NodeId> {
    let at = chain.iter().position(|id| *id == current)?;
    chain.get(at + 1).copied()
}

/// Meaningful visible cards on a page, top-to-bottom then left-to-right. A content container
/// is one card, not a separate stop for every label inside it. Sections are layout containers;
/// bare text is a card except for conventional page headings/footers. Locked content is readable.
pub fn cards(doc: &Document, page: NodeId) -> Vec<NodeId> {
    let Some(root) = doc.node(page).filter(|node| node.is_page() && visible(node)) else { return Vec::new() };
    let mut stack: Vec<_> = root.children.iter().rev().copied().collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(node) = doc.node(id) else { continue };
        if !visible(node) || decoration(node) {
            continue;
        }
        let container = container(node);
        let page_label = matches!(node.name.trim().to_ascii_lowercase().as_str(), "title" | "page title" | "lede" | "foot" | "footer" | "eyebrow");
        let linked = node.plugin_data.contains_key(crate::new_page::DETAIL_PAGE_KEY);
        if (container || linked || (node.kind.text().is_some() && !page_label)) && has_content(doc, id) {
            out.push(id);
        } else {
            stack.extend(node.children.iter().rev().copied());
        }
    }
    reading_order(doc, &mut out);
    out
}

/// Shared pointer/F8 marquee semantics: intersect readable cards, including locked cards and
/// cards inside sections. Shift toggles against the selection captured before the gesture.
pub(crate) fn box_selection(doc: &Document, page: NodeId, rect: figcraft_geom::Rect, base: &[NodeId], toggle: bool) -> Vec<NodeId> {
    if ![rect.x0, rect.y0, rect.x1, rect.y1].iter().all(|value| value.is_finite()) {
        return Vec::new();
    }
    cards(doc, page)
        .into_iter()
        .filter(|id| {
            let hit = doc.world_bounds(*id).is_some_and(|b| {
                [b.x0, b.y0, b.x1, b.y1].iter().all(|value| value.is_finite())
                    && b.x0 <= rect.x1
                    && b.x1 >= rect.x0
                    && b.y0 <= rect.y1
                    && b.y1 >= rect.y0
            });
            if toggle { hit != base.contains(id) } else { hit }
        })
        .collect()
}

/// Mirrors the actual row order in page_tree::show, including its first-level stack order.
fn pages(doc: &Document) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for root in page_tree::roots(doc) {
        if !seen.insert(root) {
            continue;
        }
        if openable(doc, root) {
            out.push(root);
        }
        let mut stack = page_tree::children(doc, root);
        while let Some(page) = stack.pop() {
            if !seen.insert(page) {
                continue;
            }
            if openable(doc, page) {
                out.push(page);
            }
            stack.extend(page_tree::children(doc, page).into_iter().rev());
        }
    }
    out
}

fn openable(doc: &Document, page: NodeId) -> bool {
    doc.pages.contains(&page) && !doc.is_divider(page) && doc.node(page).is_some_and(|node| node.is_page() && visible(node))
}

fn adjacent(ids: &[NodeId], current: Option<NodeId>, forward: bool, wrap: bool) -> Option<NodeId> {
    let Some(index) = current.and_then(|id| ids.iter().position(|candidate| *candidate == id)) else {
        return if forward { ids.first() } else { ids.last() }.copied();
    };
    if forward {
        ids.get(index + 1).or_else(|| if wrap { ids.first() } else { None }).copied()
    } else {
        index.checked_sub(1).and_then(|index| ids.get(index)).or_else(|| if wrap { ids.last() } else { None }).copied()
    }
}

fn selected_cards(doc: &Document, page: NodeId, selection: &[NodeId]) -> Vec<NodeId> {
    cards(doc, page).into_iter().filter(|card| selection.iter().any(|id| card == id || doc.is_ancestor(*card, *id))).collect()
}

fn detail_of(doc: &Document, page: NodeId, card: NodeId) -> Option<NodeId> {
    let linked = doc.node(card)?.plugin_data.get(crate::new_page::DETAIL_PAGE_KEY).and_then(|value| value.parse::<u64>().ok()).map(NodeId);
    linked
        .filter(|id| openable(doc, *id))
        .or_else(|| page_tree::children(doc, page).into_iter().find(|child| page_tree::source(doc, *child) == Some(card) && openable(doc, *child)))
}

pub(crate) fn detail(doc: &Document, page: NodeId, selection: &[NodeId]) -> Option<NodeId> {
    if let [card] = selection
        && let Some(target) = detail_of(doc, page, *card)
    {
        return Some(target);
    }
    let selected = selected_cards(doc, page, selection);
    // Enter is unambiguous only for one selected card.
    let [card] = selected.as_slice() else { return None };
    detail_of(doc, page, *card)
}

fn page_label(doc: &Document, page: NodeId) -> String {
    page_tree::path(doc, page).iter().filter_map(|id| doc.node(*id).map(|node| node.name.as_str())).collect::<Vec<_>>().join(" / ")
}

fn card_text(doc: &Document, card: NodeId) -> String {
    let direct: Vec<&str> = content_nodes(doc, card)
        .iter()
        .filter_map(|id| doc.node(*id)?.kind.text().map(|text| text.characters.trim()))
        .filter(|text| !text.is_empty())
        .collect();
    if !direct.is_empty() {
        return direct.join("\n");
    }
    // Flat shape box (e.g. Rectangle panel / actor box on a flat sheet): gather visible sibling
    // text layers visually enclosed within this box's bounds.
    if let Some(node) = doc.node(card)
        && shape_box(doc, card, node)
        && let Some(parent_id) = node.parent
        && let Some(parent) = doc.node(parent_id)
    {
        return parent
            .children
            .iter()
            .filter(|&&cid| cid != card && visually_contains(doc, card, cid))
            .filter_map(|&cid| doc.node(cid)?.kind.text().map(|text| text.characters.trim()))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
    }
    String::new()
}

/// Bare numeric card IDs for the clipboard (`40175124086785`, or comma-separated for multi-select)
/// and the matching toast (`Copied card ID 40175124086785` or `Copied 3 card IDs`).
pub(crate) fn copy_card_ids(doc: &Document, page: NodeId, selection: &[NodeId]) -> Option<(String, String)> {
    let cards = selected_cards(doc, page, selection);
    let ids: Vec<NodeId> = if cards.is_empty() { selection.to_vec() } else { cards };
    if ids.is_empty() {
        return None;
    }
    let text = ids.iter().map(|id| id.0.to_string()).collect::<Vec<_>>().join(", ");
    let toast = match ids.as_slice() {
        [one] => format!("Copied card ID {}", one.0),
        many => format!("Copied {} card IDs", many.len()),
    };
    Some((text, toast))
}

fn copy_text(doc: &Document, page: NodeId, selection: &[NodeId]) -> String {
    selected_cards(doc, page, selection)
        .iter()
        .filter_map(|card| {
            let node = doc.node(*card)?;
            let text = card_text(doc, *card);
            let mut block = format!("{}\nMap: {}\nPage: {}\nCard: {}", node.name.trim(), doc.name, page_label(doc, page), card.0);
            // Sources are usually text layers, already included below. Preserve explicit source
            // metadata too, without leaking unrelated plugin state into the clipboard.
            for (key, value) in &node.plugin_data {
                if matches!(
                    key.as_str(),
                    "source" | "context" | "afterburn.source" | "afterburn.source_path" | "afterburn.source_url" | "afterburn.context"
                ) && !value.trim().is_empty()
                {
                    block.push_str(&format!("\n{key}: {value}"));
                }
            }
            if !text.is_empty() && text != node.name.trim() {
                block.push_str("\n\n");
                block.push_str(&text);
            }
            Some(block)
        })
        .collect::<Vec<_>>()
        .join("\n\n---\n\n")
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SearchResult {
    page: NodeId,
    card: NodeId,
    name: String,
    path: String,
    preview: String,
}

fn search(doc: &Document, query: &str) -> Vec<SearchResult> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    pages(doc)
        .into_iter()
        .flat_map(|page| {
            let query = &query;
            cards(doc, page).into_iter().filter_map(move |card| {
                let node = doc.node(card)?;
                let text = card_text(doc, card);
                let matched = node.name.to_lowercase().contains(query) || text.to_lowercase().contains(query);
                matched.then(|| SearchResult {
                    page,
                    card,
                    name: node.name.clone(),
                    path: page_label(doc, page),
                    preview: text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(180).collect(),
                })
            })
        })
        .collect()
}

fn open_result(app: &mut FigApp, result: &SearchResult) -> bool {
    let valid = app.session.doc().is_ok_and(|doc| openable(doc, result.page) && cards(doc, result.page).contains(&result.card));
    if !valid {
        return false;
    }
    if app.session.page().ok() != Some(result.page) && app.run("page.select", serde_json::json!({"id": result.page.0})).is_none() {
        return false;
    }
    app.session.set_selection(vec![result.card]);
    true
}

/// Open map search with `query` already typed (the Actions palette's "Search this map for …").
/// Like `map.search`, does nothing without an open map; returns whether search opened.
pub fn open_search(app: &mut FigApp, ctx: &egui::Context, query: &str) -> bool {
    if app.session.ds().is_err() {
        return false;
    }
    run(app, ctx, "map.search");
    let mut search = state(ctx);
    if !search.open {
        return false;
    }
    search.query = query.trim().to_string();
    search.selected = None;
    ctx.data_mut(|data| data.insert_temp(state_id(), search));
    true
}

/// Dispatch the map navigation slice. `true` means the ID is owned, even if there is no
/// available target (for example Parent page on a root). Focus policy belongs to the caller.
pub fn run(app: &mut FigApp, ctx: &egui::Context, id: &str) -> bool {
    match id {
        "map.search" => {
            let document = app.session.ds().ok().map(|ds| ds.uid);
            if document.is_none() {
                return true;
            }
            let mut search = state(ctx);
            if search.document != document {
                search = State::default();
            }
            search.document = document;
            search.open = true;
            search.focus = true;
            ctx.data_mut(|data| data.insert_temp(state_id(), search));
        }
        "map.pageTree" => {
            app.page_tree.open = !app.page_tree.open;
            app.page_tree.just_opened = app.page_tree.open;
        }
        "map.selectNone" => app.session.set_selection(Vec::new()),
        "map.selectAll" | "map.nextCard" | "map.previousCard" => {
            if let (Ok(doc), Ok(page)) = (app.session.doc(), app.session.page()) {
                let available = cards(doc, page);
                let selected = selected_cards(doc, page, &app.session.selection());
                let ids = if id == "map.selectAll" {
                    available
                } else {
                    let forward = id == "map.nextCard";
                    let anchor = if forward { selected.last() } else { selected.first() }.copied();
                    adjacent(&available, anchor, forward, true).into_iter().collect()
                };
                app.session.set_selection(ids);
            }
        }
        "map.previousPage" | "map.nextPage" | "map.openDetail" | "map.parentPage" => {
            let target = app.session.doc().ok().and_then(|doc| {
                let page = app.session.page().ok()?;
                match id {
                    "map.openDetail" => detail(doc, page, &app.session.selection()),
                    "map.parentPage" => page_tree::parent(doc, page).filter(|id| openable(doc, *id)),
                    _ => adjacent(&pages(doc), Some(page), id == "map.nextPage", false),
                }
            });
            if let Some(page) = target {
                app.run("page.select", serde_json::json!({"id": page.0}));
            }
        }
        "map.copy" => {
            if let (Ok(doc), Ok(page)) = (app.session.doc(), app.session.page()) {
                let text = copy_text(doc, page, &app.session.selection());
                if !text.is_empty() {
                    crate::egui_copy_text(ctx, &text);
                }
            }
        }
        "map.copyCardId" => {
            let copied = app
                .session
                .doc()
                .ok()
                .zip(app.session.page().ok())
                .and_then(|(doc, page)| copy_card_ids(doc, page, &app.session.selection()));
            if let Some((text, toast)) = copied {
                crate::egui_copy_text(ctx, &text);
                app.toast(toast);
            }
        }
        _ => return false,
    }
    ctx.request_repaint();
    true
}

/// Render search once per frame. The parent must suppress canvas shortcuts while it is open,
/// and give it priority over canvas selection clearing when routing Escape.
pub fn show(app: &mut FigApp, ctx: &egui::Context) {
    let mut state = state(ctx);
    if !state.open {
        return;
    }
    if state.document != app.session.ds().ok().map(|ds| ds.uid) {
        close_search(ctx);
        return;
    }
    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
        close_search(ctx);
        return;
    }
    // Consume these before TextEdit gets them: otherwise it handles Enter/vertical arrows
    // as field editing and the highlighted result never moves or opens.
    let down = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowDown));
    let up = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowUp));
    let enter = ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));
    let tokens = crate::theme::Tokens::get(ctx);
    let mut close = false;
    let mut pick = None;
    let just_opened = state.focus;
    let area = egui::Area::new(state_id().with("overlay"))
        .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 90.0))
        .order(egui::Order::Foreground)
        .constrain(true)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).fill(tokens.panel).show(ui, |ui| {
                ui.set_width(480.0);
                ui.horizontal(|ui| {
                    ui.heading("Search this map");
                    close = ui.button("Close").clicked();
                });
                let input = ui
                    .add(egui::TextEdit::singleline(&mut state.query).id(input_id()).hint_text("Card names and text…").desired_width(f32::INFINITY));
                if state.focus {
                    input.request_focus();
                    state.focus = false;
                }
                if input.changed() {
                    state.selected = None;
                }
                let results = app.session.doc().map(|doc| search(doc, &state.query)).unwrap_or_default();
                if !results.iter().any(|result| Some(result.card) == state.selected) {
                    state.selected = results.first().map(|result| result.card);
                }
                let ids: Vec<_> = results.iter().map(|result| result.card).collect();
                let mut moved = false;
                for (pressed, forward) in [(down, true), (up, false)] {
                    if pressed {
                        state.selected = adjacent(&ids, state.selected, forward, true);
                        moved = true;
                    }
                }
                if enter {
                    pick = results.iter().find(|result| Some(result.card) == state.selected).cloned();
                }
                if state.query.trim().is_empty() {
                    ui.label("Search card names and text across this map’s pages.");
                } else if results.is_empty() {
                    ui.label("No matching cards.");
                } else {
                    ui.label(format!("{} matching cards · ↑/↓ to choose · Enter to open", results.len()));
                }
                egui::ScrollArea::vertical()
                    .id_salt(state_id().with("results"))
                    .max_height((ctx.content_rect().height() - 240.0).clamp(100.0, 360.0))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for result in &results {
                            ui.push_id((result.page.0, result.card.0), |ui| {
                                let selected = state.selected == Some(result.card);
                                let label = format!("{}\n{}\n{}", result.name, result.path, result.preview);
                                let response = ui.selectable_label(selected, label);
                                if selected && moved {
                                    response.scroll_to_me(Some(egui::Align::Center));
                                }
                                if response.clicked() {
                                    state.selected = Some(result.card);
                                    pick = Some(result.clone());
                                }
                            });
                        }
                    });
            });
        });
    let outside = !just_opened && ctx.input(|input| input.pointer.any_pressed()) && !area.response.contains_pointer();
    ctx.data_mut(|data| data.insert_temp(state_id(), state));
    if let Some(result) = pick {
        close |= open_result(app, &result);
    }
    if close || outside {
        close_search(ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use figcraft_doc::TextData;
    use figcraft_engine::Session;

    fn app() -> FigApp {
        FigApp::new(Session::new(), Box::new(crate::NoServices))
    }

    fn card(doc: &mut Document, page: NodeId, name: &str, text: &str, x: f64, y: f64) -> NodeId {
        let card = doc.create(page, NodeKind::Frame, name, x, y, 180.0, 100.0).unwrap();
        doc.create(card, NodeKind::Text(TextData::new(text)), "body", 8.0, 8.0, 160.0, 80.0).unwrap();
        card
    }

    fn subpage(doc: &mut Document, parent: NodeId, name: &str) -> NodeId {
        let child = doc.add_page(name);
        doc.node_mut(child).unwrap().plugin_data.insert(page_tree::PARENT_KEY.into(), parent.0.to_string());
        child
    }

    #[test]
    fn cards_skip_decoration_and_hidden_subtrees_and_use_reading_order() {
        let mut doc = Document::new("Map");
        let page = doc.pages[0];
        doc.create(page, NodeKind::Rectangle, "Page bounds", 0.0, 0.0, 900.0, 900.0).unwrap();
        doc.create(page, NodeKind::Line, "Connector", 0.0, 0.0, 100.0, 1.0).unwrap();
        doc.create(page, NodeKind::Text(TextData::new("Heading")), "title", 0.0, 0.0, 100.0, 30.0).unwrap();
        doc.create(page, NodeKind::Frame, "Empty decoration", 0.0, 0.0, 100.0, 30.0).unwrap();
        let bottom = card(&mut doc, page, "Bottom", "Read last", 0.0, 300.0);
        let right = card(&mut doc, page, "Right", "Read second", 250.0, 100.0);
        let left = card(&mut doc, page, "Left", "Read first", 0.0, 100.0);
        doc.node_mut(left).unwrap().locked = true;
        let hidden = card(&mut doc, page, "Hidden", "Do not select", 0.0, 50.0);
        doc.node_mut(hidden).unwrap().visible = false;
        let transparent = card(&mut doc, page, "Transparent", "Do not select", 0.0, 60.0);
        doc.node_mut(transparent).unwrap().opacity = 0.0;
        let section = doc.create(page, NodeKind::Section { contents_hidden: true }, "Collapsed", 0.0, 0.0, 300.0, 300.0).unwrap();
        card(&mut doc, section, "In collapsed section", "Hidden too", 0.0, 0.0);
        assert_eq!(cards(&doc, page), vec![left, right, bottom]);
        assert!(cards(&doc, left).is_empty());
    }

    #[test]
    fn section_contents_are_cards_and_equal_positions_keep_document_order() {
        let mut doc = Document::new("Map");
        let page = doc.pages[0];
        let section = doc.create(page, NodeKind::Section { contents_hidden: false }, "Layout", 200.0, 100.0, 300.0, 300.0).unwrap();
        let first = card(&mut doc, section, "First", "A", 0.0, 0.0);
        let second = card(&mut doc, section, "Second", "B", 0.0, 0.0);
        assert_eq!(cards(&doc, page), vec![first, second]);
    }

    #[test]
    fn page_order_matches_visible_tree_and_omits_dividers() {
        let mut doc = Document::new("Map");
        let root = doc.pages[0];
        let a = subpage(&mut doc, root, "A");
        let b = subpage(&mut doc, root, "B");
        let b1 = subpage(&mut doc, b, "B1");
        let b2 = subpage(&mut doc, b, "B2");
        doc.add_page("- Divider");
        let next_root = doc.add_page("Next root");
        assert_eq!(pages(&doc), vec![root, b, b1, b2, a, next_root]);
        assert_eq!(adjacent(&pages(&doc), Some(root), false, false), None);
        assert_eq!(adjacent(&pages(&doc), Some(next_root), true, false), None);
    }

    #[test]
    fn card_traversal_wraps_and_empty_lists_are_safe() {
        let ids = [NodeId(1), NodeId(2), NodeId(3)];
        assert_eq!(adjacent(&ids, None, true, true), Some(ids[0]));
        assert_eq!(adjacent(&ids, None, false, true), Some(ids[2]));
        assert_eq!(adjacent(&ids, Some(ids[2]), true, true), Some(ids[0]));
        assert_eq!(adjacent(&ids, Some(ids[0]), false, true), Some(ids[2]));
        assert_eq!(adjacent(&[], None, false, true), None);
    }

    #[test]
    fn search_matches_names_and_visible_unicode_text_across_pages() {
        let mut doc = Document::new("Map");
        let page = doc.pages[0];
        let named = card(&mut doc, page, "Résumé", "First body", 0.0, 0.0);
        let child = subpage(&mut doc, page, "Detail");
        let textual = card(&mut doc, child, "Other", "A RÉSUMÉ in the body", 0.0, 0.0);
        let hidden = card(&mut doc, child, "Résumé hidden", "RÉSUMÉ", 0.0, 0.0);
        doc.node_mut(hidden).unwrap().visible = false;
        let results = search(&doc, "  résumé  ");
        assert_eq!(results.iter().map(|result| (result.page, result.card)).collect::<Vec<_>>(), vec![(page, named), (child, textual)]);
        assert!(results[1].path.ends_with(" / Detail"));
        assert!(search(&doc, " ").is_empty());
        assert!(search(&doc, "missing").is_empty());
    }

    #[test]
    fn copy_deduplicates_card_and_descendant_and_preserves_source_context() {
        let mut doc = Document::new("Example map");
        let page = doc.pages[0];
        let first = card(&mut doc, page, "Evidence", "Readable body", 0.0, 0.0);
        let child = doc.node(first).unwrap().children[0];
        doc.node_mut(first).unwrap().plugin_data.insert("afterburn.source".into(), "src/example.rs:12".into());
        let hidden = doc.create(first, NodeKind::Text(TextData::new("Hidden body")), "hidden", 0.0, 0.0, 80.0, 20.0).unwrap();
        doc.node_mut(hidden).unwrap().visible = false;
        let text = copy_text(&doc, page, &[child, first, child]);
        assert_eq!(text.matches("Readable body").count(), 1);
        assert!(text.contains("Map: Example map"));
        assert!(text.contains(&format!("Page: {}", doc.node(page).unwrap().name)));
        assert!(text.contains("afterburn.source: src/example.rs:12"));
        assert!(!text.contains("Hidden body"));
        assert!(copy_text(&doc, page, &[]).is_empty());
    }

    #[test]
    fn selection_dispatch_clears_directly_and_does_not_edit_document_or_composer() {
        let mut app = app();
        let ctx = egui::Context::default();
        let page = app.session.page().unwrap();
        let first = card(app.session.doc_mut().unwrap(), page, "First", "A", 0.0, 0.0);
        let second = card(app.session.doc_mut().unwrap(), page, "Second", "B", 250.0, 0.0);
        app.compose.input = "Unsent comment".into();
        let before = app.session.doc().unwrap().clone();
        assert!(run(&mut app, &ctx, "map.selectAll"));
        assert_eq!(app.session.selection(), vec![first, second]);
        run(&mut app, &ctx, "map.nextCard");
        assert_eq!(app.session.selection(), vec![first]);
        run(&mut app, &ctx, "map.previousCard");
        assert_eq!(app.session.selection(), vec![second]);
        run(&mut app, &ctx, "map.selectNone");
        assert!(app.session.selection().is_empty());
        assert_eq!(app.compose.input, "Unsent comment");
        assert_eq!(app.session.doc().unwrap(), &before);
        assert!(!run(&mut app, &ctx, "map.unowned"));
    }

    #[test]
    fn clicks_select_nested_boxes_immediately_and_double_click_reaches_inner_text() {
        let mut app = app();
        let page = app.session.page().unwrap();
        let doc = app.session.doc_mut().unwrap();
        let outer = doc.create(page, NodeKind::Frame, "Outer", 0.0, 0.0, 400.0, 300.0).unwrap();
        doc.create(outer, NodeKind::Text(TextData::new("Outer title")), "title", 10.0, 10.0, 200.0, 20.0).unwrap();
        let left = card(doc, outer, "Left", "Left body", 20.0, 60.0);
        let right = card(doc, outer, "Right", "Right body", 210.0, 60.0);
        let doc = app.session.doc().unwrap();
        let in_left = figcraft_geom::Point::new(100.0, 140.0);
        let chain = boxes_at(doc, page, in_left);
        assert_eq!(chain[..2], [outer, left]);
        let left_body = chain[2];
        assert_eq!(doc.node(left_body).unwrap().name, "body");
        // Clicking directly on a nested child box selects it immediately on the first click.
        assert_eq!(click_target(doc, &chain, &[], false), Some(left));
        // Double-click from the box steps into its text leaf.
        assert_eq!(inner(&chain, left), Some(left_body));
        assert_eq!(inner(&chain, left_body), None);
        // Clicking the outer container's own header/margin selects the outer container immediately.
        let in_outer_margin = boxes_at(doc, page, figcraft_geom::Point::new(50.0, 20.0));
        assert_eq!(click_target(doc, &in_outer_margin, &[], false), Some(outer));
        // Clicking a neighbouring child box selects it directly.
        let in_right = boxes_at(doc, page, figcraft_geom::Point::new(300.0, 140.0));
        assert_eq!(click_target(doc, &in_right, &[left], false), Some(right));
        // Cmd/Ctrl+click goes straight to the innermost leaf.
        assert_eq!(click_target(doc, &chain, &[], true), Some(left_body));
        // Clicking another card selects it directly.
        let other = card(app.session.doc_mut().unwrap(), page, "Other", "Elsewhere", 600.0, 0.0);
        let doc = app.session.doc().unwrap();
        let elsewhere = boxes_at(doc, page, figcraft_geom::Point::new(650.0, 50.0));
        assert_eq!(click_target(doc, &elsewhere, &[left], false), Some(other));
    }

    #[test]
    fn detail_and_parent_dispatch_use_page_metadata_and_ignore_invalid_links() {
        let mut app = app();
        let ctx = egui::Context::default();
        let page = app.session.page().unwrap();
        let card = card(app.session.doc_mut().unwrap(), page, "Source", "Read me", 0.0, 0.0);
        let child = subpage(app.session.doc_mut().unwrap(), page, "Detail");
        app.session.doc_mut().unwrap().node_mut(card).unwrap().plugin_data.insert(crate::new_page::DETAIL_PAGE_KEY.into(), child.0.to_string());
        app.session.set_selection(vec![card]);
        let before = app.session.doc().unwrap().clone();
        run(&mut app, &ctx, "map.openDetail");
        assert_eq!(app.session.page().unwrap(), child);
        run(&mut app, &ctx, "map.parentPage");
        assert_eq!(app.session.page().unwrap(), page);
        run(&mut app, &ctx, "map.previousPage");
        assert_eq!(app.session.page().unwrap(), page);
        run(&mut app, &ctx, "map.nextPage");
        assert_eq!(app.session.page().unwrap(), child);
        assert_eq!(app.session.doc().unwrap(), &before);
        let doc = app.session.doc_mut().unwrap();
        doc.node_mut(card).unwrap().plugin_data.insert(crate::new_page::DETAIL_PAGE_KEY.into(), card.0.to_string());
        assert_eq!(detail(doc, page, &[card]), None);
        doc.node_mut(child).unwrap().plugin_data.insert(page_tree::SOURCE_KEY.into(), card.0.to_string());
        assert_eq!(detail(doc, page, &[card]), Some(child));
    }

    #[test]
    fn opening_search_result_switches_page_before_selecting_and_rejects_stale_results() {
        let mut app = app();
        let root = app.session.page().unwrap();
        let child = subpage(app.session.doc_mut().unwrap(), root, "Elsewhere");
        let card = card(app.session.doc_mut().unwrap(), child, "Needle", "Body", 0.0, 0.0);
        let result = search(app.session.doc().unwrap(), "needle").remove(0);
        let before = app.session.doc().unwrap().clone();
        assert!(open_result(&mut app, &result));
        assert_eq!(app.session.page().unwrap(), child);
        assert_eq!(app.session.selection(), vec![card]);
        assert_eq!(app.session.doc().unwrap(), &before);
        app.session.doc_mut().unwrap().remove(card).unwrap();
        assert!(!open_result(&mut app, &result));
    }

    #[test]
    fn open_search_prefills_the_query() {
        let mut app = app();
        let ctx = egui::Context::default();
        run(&mut app, &ctx, "map.search");
        let mut search = state(&ctx);
        search.query = "older".into();
        ctx.data_mut(|data| data.insert_temp(state_id(), search));
        close_search(&ctx);
        assert!(open_search(&mut app, &ctx, "  retry button "));
        assert!(search_open(&ctx));
        assert_eq!(state(&ctx).query, "retry button");
        assert!(state(&ctx).focus);
    }

    #[test]
    fn search_cancel_preserves_selection_and_query_but_document_switch_closes_it() {
        let mut app = app();
        let ctx = egui::Context::default();
        let page = app.session.page().unwrap();
        let card = card(app.session.doc_mut().unwrap(), page, "Card", "Body", 0.0, 0.0);
        app.session.set_selection(vec![card]);
        assert!(!close_search(&ctx));
        run(&mut app, &ctx, "map.search");
        assert!(search_open(&ctx));
        let mut search = state(&ctx);
        search.query = "retained query".into();
        ctx.data_mut(|data| data.insert_temp(state_id(), search));
        assert!(close_search(&ctx));
        assert!(!close_search(&ctx));
        assert_eq!(app.session.selection(), vec![card]);
        run(&mut app, &ctx, "map.search");
        assert_eq!(state(&ctx).query, "retained query");
        app.session.ds_mut().unwrap().uid += 1;
        show(&mut app, &ctx);
        assert!(!search_open(&ctx));
        run(&mut app, &ctx, "map.search");
        assert!(state(&ctx).query.is_empty());
    }

    #[test]
    fn page_tree_dispatch_toggles_existing_state() {
        let mut app = app();
        let ctx = egui::Context::default();
        run(&mut app, &ctx, "map.pageTree");
        assert!(app.page_tree.open && app.page_tree.just_opened);
        run(&mut app, &ctx, "map.pageTree");
        assert!(!app.page_tree.open && !app.page_tree.just_opened);
    }

    #[test]
    fn search_keyboard_chooses_and_opens_a_result_while_query_has_focus() {
        let mut app = app();
        let ctx = egui::Context::default();
        let page = app.session.page().unwrap();
        let first = card(app.session.doc_mut().unwrap(), page, "Match one", "First", 0.0, 0.0);
        let child = subpage(app.session.doc_mut().unwrap(), page, "Detail");
        let second = card(app.session.doc_mut().unwrap(), child, "Match two", "Second", 0.0, 0.0);
        run(&mut app, &ctx, "map.search");
        let mut search = state(&ctx);
        search.query = "match".into();
        ctx.data_mut(|data| data.insert_temp(state_id(), search));

        let frame = |app: &mut FigApp, key: Option<Key>| {
            let events = key
                .map(|key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE })
                .into_iter()
                .collect();
            let mut output = ctx.run_ui(egui::RawInput { events, ..Default::default() }, |ui| show(app, ui.ctx()));
            output.textures_delta.clear();
        };
        frame(&mut app, None);
        assert_eq!(state(&ctx).selected, Some(first));
        assert!(ctx.memory(|memory| memory.has_focus(input_id())));
        frame(&mut app, Some(Key::ArrowDown));
        assert_eq!(state(&ctx).selected, Some(second));
        frame(&mut app, Some(Key::Enter));
        assert_eq!(app.session.page().unwrap(), child);
        assert_eq!(app.session.selection(), vec![second]);
        assert!(!search_open(&ctx));
    }

    #[test]
    fn copy_dispatch_outputs_readable_text_without_mutating_the_document() {
        let mut app = app();
        let ctx = egui::Context::default();
        let page = app.session.page().unwrap();
        let card = card(app.session.doc_mut().unwrap(), page, "Card", "Copied content", 0.0, 0.0);
        app.session.set_selection(vec![card]);
        let before = app.session.doc().unwrap().clone();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            assert!(run(&mut app, ui.ctx(), "map.copy"));
        });
        output.textures_delta.clear();
        assert!(output.platform_output.commands.iter().any(|command| {
            matches!(command, egui::OutputCommand::CopyText(text) if text.contains("Copied content") && text.contains("Map:") && text.contains("Page:"))
        }));
        assert_eq!(app.session.doc().unwrap(), &before);
    }

    #[test]
    fn copy_card_id_copies_bare_numeric_ids_and_shows_single_and_multi_toasts() {
        let mut app = app();
        let ctx = egui::Context::default();
        let page = app.session.page().unwrap();
        let c1 = card(app.session.doc_mut().unwrap(), page, "One", "First", 0.0, 0.0);
        let c2 = card(app.session.doc_mut().unwrap(), page, "Two", "Second", 220.0, 0.0);
        let c3 = card(app.session.doc_mut().unwrap(), page, "Three", "Third", 440.0, 0.0);

        // Single card selected: bare numeric ID + "Copied card ID <id>"
        app.session.set_selection(vec![c1]);
        let before = app.session.doc().unwrap().clone();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            assert!(run(&mut app, ui.ctx(), "map.copyCardId"));
        });
        output.textures_delta.clear();
        let expected_single = c1.0.to_string();
        assert!(output.platform_output.commands.iter().any(|command| {
            matches!(command, egui::OutputCommand::CopyText(text) if text == &expected_single)
        }));
        assert_eq!(app.ui.toast.as_ref().map(|(msg, _)| msg.as_str()), Some(format!("Copied card ID {}", c1.0).as_str()));
        assert_eq!(app.session.doc().unwrap(), &before);

        // Multi-select: comma-separated bare IDs + "Copied 3 card IDs"
        app.session.set_selection(vec![c1, c2, c3]);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            assert!(run(&mut app, ui.ctx(), "map.copyCardId"));
        });
        output.textures_delta.clear();
        let expected_multi = format!("{}, {}, {}", c1.0, c2.0, c3.0);
        assert!(output.platform_output.commands.iter().any(|command| {
            matches!(command, egui::OutputCommand::CopyText(text) if text == &expected_multi)
        }));
        assert_eq!(app.ui.toast.as_ref().map(|(msg, _)| msg.as_str()), Some("Copied 3 card IDs"));
    }

    #[test]
    fn connectors_and_larger_overlapping_frames_do_not_block_clicks_on_smaller_boxes() {
        let mut doc = Document::new("Map");
        let page = doc.pages[0];

        // 1) Smaller card placed beneath both a bent connector VECTOR and a larger overlapping
        //    connector-label FRAME in Z-order.
        let key_mgr = card(&mut doc, page, "Svc KeyMgr", "KeyManager", 100.0, 100.0);
        let connector = doc
            .create(page, NodeKind::Vector { network: Default::default() }, "W->KM", 0.0, 0.0, 500.0, 400.0)
            .unwrap();
        let connector_group = doc.create(page, NodeKind::Frame, "Connector group", 50.0, 50.0, 500.0, 400.0).unwrap();
        doc.create(connector_group, NodeKind::Text(TextData::new("gRPC")), "edge label", 10.0, 10.0, 40.0, 16.0).unwrap();

        assert!(!cards(&doc, page).contains(&connector));
        let on_key_mgr = figcraft_geom::Point::new(150.0, 140.0);
        assert_eq!(boxes_at(&doc, page, on_key_mgr).first().copied(), Some(key_mgr));
        // Clicking the surrounding area outside KeyManager still hits the larger frame.
        assert_eq!(boxes_at(&doc, page, figcraft_geom::Point::new(450.0, 350.0)).first().copied(), Some(connector_group));

        // 2) Inside a parent card, a larger sibling overlay placed later in children (higher Z-order)
        //    must not swallow clicks on a smaller sub-box underneath it.
        let outer = doc.create(page, NodeKind::Frame, "Outer", 700.0, 0.0, 400.0, 300.0).unwrap();
        let sub = card(&mut doc, outer, "Sub", "Sub body", 20.0, 20.0);
        let overlay = doc.create(outer, NodeKind::Frame, "Overlay", 10.0, 10.0, 360.0, 260.0).unwrap();
        doc.create(overlay, NodeKind::Text(TextData::new("Overlay label")), "label", 260.0, 220.0, 80.0, 20.0).unwrap();
        let on_sub = figcraft_geom::Point::new(760.0, 60.0);
        let chain = boxes_at(&doc, page, on_sub);
        assert_eq!(chain[..2], [outer, sub]);

        // 3) Equal-area overlapping siblings still pick the later (topmost) one.
        let lower = card(&mut doc, page, "Lower", "First", 1200.0, 0.0);
        let upper = card(&mut doc, page, "Upper", "Second", 1200.0, 0.0);
        assert_ne!(lower, upper);
        assert_eq!(boxes_at(&doc, page, figcraft_geom::Point::new(1250.0, 50.0)).first().copied(), Some(upper));

        // 4) A smaller child card inside a large Board frame overlapped by a medium sibling frame
        //    must STILL be selected directly on the first click (never swallowed by either Board
        //    or the medium sibling overlay).
        let board = doc.create(page, NodeKind::Frame, "Board", 0.0, 600.0, 1400.0, 800.0).unwrap();
        let section = doc.create(board, NodeKind::Section { contents_hidden: false }, "Zone", 20.0, 20.0, 600.0, 400.0).unwrap();
        let inner_card = card(&mut doc, section, "InnerCard", "Inside section", 40.0, 40.0);
        let medium_overlay = doc.create(page, NodeKind::Frame, "MediumOverlay", 0.0, 600.0, 700.0, 500.0).unwrap();
        doc.create(medium_overlay, NodeKind::Text(TextData::new("Overlay")), "ol", 500.0, 450.0, 80.0, 20.0).unwrap();
        let on_inner = figcraft_geom::Point::new(120.0, 700.0);
        let inner_chain = boxes_at(&doc, page, on_inner);
        assert_eq!(click_target(&doc, &inner_chain, &[], false), Some(inner_card));

        // 5) A video card with no text child is still immediately selectable.
        let video_card = doc.create(page, NodeKind::Frame, "Clip", 1600.0, 0.0, 240.0, 135.0).unwrap();
        doc.node_mut(video_card).unwrap().plugin_data.insert("afterburn.video".into(), "{\"file\":\"a.mp4\"}".into());
        let on_video = boxes_at(&doc, page, figcraft_geom::Point::new(1700.0, 60.0));
        assert_eq!(click_target(&doc, &on_video, &[], false), Some(video_card));

        // 6) Flat sheet layout (Confluence Draft pattern): a giant Page Sheet Frame holding flat
        //    Rectangle panels, diagram frames, actor boxes, table cells, and standalone Text
        //    paragraphs as direct siblings. Clicking any sub-box or standalone paragraph selects
        //    it directly instead of trapping the user on the giant Page Sheet Frame.
        let sheet = doc.create(page, NodeKind::Frame, "Confluence Page Sheet", 0.0, 2000.0, 1560.0, 5000.0).unwrap();
        let panel_bg = doc.create(sheet, NodeKind::Rectangle, "Panel 002 BG", 60.0, 100.0, 1060.0, 93.0).unwrap();
        doc.node_mut(panel_bg).unwrap().fills = vec![figcraft_color::Paint::solid(figcraft_color::Color::from_hex("#DEEBFF").unwrap())];
        let panel_bar = doc.create(sheet, NodeKind::Rectangle, "Panel 002 Bar", 60.0, 100.0, 4.0, 93.0).unwrap();
        doc.node_mut(panel_bar).unwrap().fills = vec![figcraft_color::Paint::solid(figcraft_color::Color::from_hex("#0052CC").unwrap())];
        let panel_body = doc.create(sheet, NodeKind::Text(TextData::new("Why this page")), "Panel 002 Body", 80.0, 120.0, 900.0, 40.0).unwrap();
        let para = doc.create(sheet, NodeKind::Text(TextData::new("Standalone paragraph")), "P 004", 60.0, 300.0, 1060.0, 60.0).unwrap();
        let diag_frame = doc.create(sheet, NodeKind::Rectangle, "D1L Frame", 60.0, 500.0, 712.0, 626.0).unwrap();
        doc.node_mut(diag_frame).unwrap().fills = vec![figcraft_color::Paint::solid(figcraft_color::Color::WHITE)];
        let actor_box = doc.create(sheet, NodeKind::Rectangle, "D1L Actor 0", 80.0, 550.0, 136.0, 58.0).unwrap();
        doc.node_mut(actor_box).unwrap().fills = vec![figcraft_color::Paint::solid(figcraft_color::Color::from_hex("#EAE6FF").unwrap())];
        let actor_txt = doc.create(sheet, NodeKind::Text(TextData::new("Key Manager")), "D1L ActorT 0", 85.0, 565.0, 126.0, 14.0).unwrap();
        // Add a few more siblings so `sheet` is a realistic multi-item sheet (>= 10 children).
        for k in 0..5 {
            let _ = doc.create(sheet, NodeKind::Text(TextData::new("Row")), &format!("Row {k}"), 60.0, 1200.0 + f64::from(k) * 30.0, 200.0, 20.0);
        }

        // Click inside Actor box -> selects actor_box immediately (not sheet or diag_frame);
        // double-click / Cmd+click reaches actor_txt!
        let on_actor = boxes_at(&doc, page, figcraft_geom::Point::new(140.0, 2572.0));
        assert_eq!(click_target(&doc, &on_actor, &[], false), Some(actor_box));
        assert_eq!(inner(&on_actor, actor_box), Some(actor_txt));
        assert_eq!(click_target(&doc, &on_actor, &[], true), Some(actor_txt));

        // Click empty area of D1L Frame -> selects diag_frame immediately.
        let on_diag = boxes_at(&doc, page, figcraft_geom::Point::new(500.0, 2900.0));
        assert_eq!(click_target(&doc, &on_diag, &[], false), Some(diag_frame));

        // Click inside Panel 002 (on its body text) -> selects panel_bg immediately (not sheet or thin 4px panel_bar).
        let on_panel = boxes_at(&doc, page, figcraft_geom::Point::new(200.0, 2140.0));
        assert_eq!(click_target(&doc, &on_panel, &[], false), Some(panel_bg));
        assert_eq!(inner(&on_panel, panel_bg), Some(panel_body));

        // Click standalone paragraph on the giant sheet -> selects para immediately (not the 5000px sheet).
        let on_para = boxes_at(&doc, page, figcraft_geom::Point::new(200.0, 2320.0));
        assert_eq!(click_target(&doc, &on_para, &[], false), Some(para));

        // Click empty sheet margin -> selects sheet.
        let on_margin = boxes_at(&doc, page, figcraft_geom::Point::new(1400.0, 2100.0));
        assert_eq!(click_target(&doc, &on_margin, &[], false), Some(sheet));
    }
}
