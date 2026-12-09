//! Built-in UI-SDK reference catalog (A2UI v1.0 schema + multi-platform component heuristics
//! + MIT UX/app-interface/chart guidelines). Supports optional repo overrides at
//! `<worktree>/.afterburn/ui-catalog.json`.

use figcraft_doc::{Document, NodeId, NodeKind};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const BUILTIN_CATALOG: &str = include_str!("../assets/ui-sdk/catalog.json");
const UX_GUIDELINES_CSV: &str = include_str!("../assets/ui-sdk/guidelines/ux-guidelines.csv");
const APP_INTERFACE_CSV: &str = include_str!("../assets/ui-sdk/guidelines/app-interface.csv");
const CHARTS_CSV: &str = include_str!("../assets/ui-sdk/guidelines/charts.csv");

const STACK_SHADCN_CSV: &str = include_str!("../assets/ui-sdk/stacks/shadcn.csv");
const STACK_SWIFTUI_CSV: &str = include_str!("../assets/ui-sdk/stacks/swiftui.csv");
const STACK_COMPOSE_CSV: &str = include_str!("../assets/ui-sdk/stacks/jetpack-compose.csv");
const STACK_FLUTTER_CSV: &str = include_str!("../assets/ui-sdk/stacks/flutter.csv");
const STACK_RN_CSV: &str = include_str!("../assets/ui-sdk/stacks/react-native.csv");
const STACK_TAILWIND_CSV: &str = include_str!("../assets/ui-sdk/stacks/html-tailwind.csv");

#[derive(Debug, Clone)]
struct Guideline {
    source: String,
    origin_bonus: i32,
    category: String,
    title: String,
    platform: String,
    description: String,
    do_rule: String,
    dont_rule: String,
    severity: String,
    keywords: String,
}

/// Summary of a repository's `.afterburn/ui-catalog.json` for prompt context injection.
#[derive(Debug, Clone)]
pub struct RepoCatalogSummary {
    pub catalog_id: String,
    pub component_count: usize,
    pub instructions: Option<String>,
}

/// Load `<worktree>/.afterburn/ui-catalog.json` if present and valid JSON.
pub fn load_repo_catalog(worktree: &Path) -> Option<Value> {
    let path = worktree.join(".afterburn").join("ui-catalog.json");
    let raw = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str::<Value>(&raw).ok()
}

/// Summarize `<worktree>/.afterburn/ui-catalog.json` for `node_context::render`.
pub fn summarize_repo_catalog(worktree: &Path) -> Option<RepoCatalogSummary> {
    let parsed = load_repo_catalog(worktree)?;
    let catalog_id = parsed["catalogId"]
        .as_str()
        .or_else(|| parsed["title"].as_str())
        .unwrap_or("repo.ui-catalog")
        .trim()
        .to_string();
    let component_count = parsed
        .get("components")
        .and_then(Value::as_object)
        .map(|m| {
            m.values()
                .filter(|spec| !is_not_used(spec))
                .count()
        })
        .unwrap_or(0);
    let instructions = parsed["instructions"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    Some(RepoCatalogSummary {
        catalog_id,
        component_count,
        instructions,
    })
}

/// Return true if a catalog component entry marks itself as not used in this repo.
/// Supports explicit `"status": "not-used"` (top-level or nested under any repo-specific object
/// such as `"eisledger": {"status": "not-used"}`), as well as descriptions starting with `"Not used"`.
pub fn is_not_used(spec: &Value) -> bool {
    if let Some(st) = spec.get("status").and_then(Value::as_str) {
        if st.eq_ignore_ascii_case("not-used") || st.eq_ignore_ascii_case("not_used") {
            return true;
        }
    }
    if let Some(obj) = spec.as_object() {
        for v in obj.values() {
            if let Some(sub) = v.as_object() {
                if let Some(st) = sub.get("status").and_then(Value::as_str) {
                    if st.eq_ignore_ascii_case("not-used") || st.eq_ignore_ascii_case("not_used") {
                        return true;
                    }
                }
            }
        }
    }
    if let Some(desc) = spec.get("description").and_then(Value::as_str) {
        let d = desc.trim().to_ascii_lowercase();
        if d.starts_with("not used") {
            return true;
        }
    }
    false
}

/// Query the bundled UI-SDK catalog + UX guidelines (plus optional `.afterburn/ui-catalog.json`
/// in `worktree`) for idiomatic components and rules matching a task, platform, or stack.
pub fn lookup(args: &Value, worktree: Option<&Path>) -> Value {
    let query = args["query"].as_str().unwrap_or("").trim();
    let platform = args["platform"]
        .as_str()
        .map(normalize_platform)
        .filter(|p| !p.is_empty());
    let category = args["category"]
        .as_str()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let stack = args["stack"]
        .as_str()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let limit = args["limit"].as_u64().unwrap_or(6).clamp(1, 20) as usize;
    let include_guidelines = args["includeGuidelines"].as_bool().unwrap_or(true);

    let tokens = tokenize(query);

    let mut catalogs: Vec<(&str, Value)> = Vec::new();
    let mut repo_catalog_loaded = false;
    let mut repo_catalog_ref: Option<Value> = None;
    if let Some(wt) = worktree {
        if let Some(parsed) = load_repo_catalog(wt) {
            repo_catalog_loaded = true;
            repo_catalog_ref = Some(parsed.clone());
            catalogs.push(("repo", parsed));
        }
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(BUILTIN_CATALOG) {
        catalogs.push(("builtin", parsed));
    }

    // Collect every known stack key across loaded catalogs + built-in stack CSVs so we can warn
    // cleanly when the caller asks for an unknown stack key instead of silently returning the whole map.
    let mut known_stacks: HashSet<String> = [
        "shadcn",
        "radix",
        "react",
        "nextjs",
        "swiftui",
        "jetpack-compose",
        "compose",
        "flutter",
        "react-native",
        "rn",
        "html-tailwind",
        "tailwind",
        "html",
        "egui",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    for (_, cat) in &catalogs {
        if let Some(comps) = cat.get("components").and_then(Value::as_object) {
            for spec in comps.values() {
                if let Some(sm) = spec.get("stackMapping").and_then(Value::as_object) {
                    for k in sm.keys() {
                        known_stacks.insert(k.to_ascii_lowercase());
                    }
                }
            }
        }
    }

    let stack_warning: Option<String> = stack.as_ref().and_then(|st| {
        if known_stacks.contains(st) {
            None
        } else {
            let mut list: Vec<&str> = known_stacks.iter().map(String::as_str).collect();
            list.sort_unstable();
            Some(format!(
                "unknown stack \"{st}\"; no stackMapping or stack guidelines matched. Known stacks: {}",
                list.join(", ")
            ))
        }
    });

    let mut seen = HashSet::new();
    let mut scored_components: Vec<(i32, String, Value)> = Vec::new();

    for (origin, catalog) in &catalogs {
        let Some(components) = catalog.get("components").and_then(Value::as_object) else {
            continue;
        };
        for (name, spec) in components {
            if !seen.insert(name.to_ascii_lowercase()) {
                continue;
            }
            if let Some(cat_filter) = &category {
                let comp_cat = spec["category"]
                    .as_str()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if comp_cat != *cat_filter {
                    continue;
                }
            }
            if let Some(plat_filter) = &platform {
                if let Some(plats) = spec["platforms"].as_array() {
                    let supports = plats.iter().any(|p| {
                        p.as_str()
                            .map(|s| s.eq_ignore_ascii_case(plat_filter))
                            .unwrap_or(false)
                    });
                    if !supports {
                        continue;
                    }
                }
            }

            let score = score_component(
                name,
                spec,
                &tokens,
                platform.as_deref(),
                stack.as_deref(),
                *origin == "repo",
            );
            if tokens.is_empty() || score > 0 {
                scored_components.push((
                    score,
                    name.clone(),
                    format_component(name, spec, platform.as_deref(), stack.as_deref(), *origin),
                ));
            }
        }
    }

    scored_components.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let components_out: Vec<Value> = scored_components
        .into_iter()
        .take(limit)
        .map(|(_, _, v)| v)
        .collect();

    let guidelines_out = if include_guidelines {
        search_guidelines(
            &tokens,
            platform.as_deref(),
            stack.as_deref(),
            repo_catalog_ref.as_ref(),
            limit.min(6),
        )
    } else {
        Vec::new()
    };

    let mut out = json!({
        "catalogId": repo_catalog_ref
            .as_ref()
            .and_then(|c| c["catalogId"].as_str())
            .unwrap_or("afterburn.ui-sdk.v1"),
        "schema": "a2ui-v1.0",
        "repoCatalogLoaded": repo_catalog_loaded,
        "query": query,
        "platform": platform,
        "stack": stack,
        "tagConvention": {
            "pluginData": {
                "afterburn.ui_component": "<ComponentName>",
                "afterburn.ui_platform": platform.as_deref().unwrap_or("<web|desktop|ios|android>")
            }
        },
        "components": components_out,
        "guidelines": guidelines_out,
    });
    if let Some(warn) = stack_warning {
        out["stackWarning"] = json!(warn);
    }
    out
}

/// Catalog conformance lint appended to `session.lint` when `<worktree>/.afterburn/ui-catalog.json`
/// exists. Does nothing if the repo has no `.afterburn/ui-catalog.json`.
///
/// Emits:
/// - `unknown_ui_component`: frame tagged `afterburn.ui_component` names a component not in the
///   merged catalog (repo + builtin).
/// - `not_used_ui_component`: frame tagged `afterburn.ui_component` names a repo entry marked
///   `"status": "not-used"` (or description starting with `"Not used"`).
/// - `untagged_ui_component`: direct child frame of a screen container (a frame tagged
///   `afterburn.ui_screen` or any page whose `pluginData["afterburn.ui_catalog_enforce"] == "true"`)
///   that looks like a UI block (non-trivial frame with children/text) and has no
///   `afterburn.ui_component` tag.
pub fn lint_catalog_conformance(
    doc: &Document,
    root: NodeId,
    worktree: &Path,
    existing_count: usize,
    max_issues: usize,
) -> Vec<Value> {
    let Some(repo_cat) = load_repo_catalog(worktree) else {
        return Vec::new();
    };
    if existing_count >= max_issues {
        return Vec::new();
    }

    // Build merged component index (repo overrides builtin by lowercase name).
    let mut known: HashMap<String, (String, bool, String)> = HashMap::new(); // lc -> (canonical, not_used, note)
    if let Ok(builtin) = serde_json::from_str::<Value>(BUILTIN_CATALOG) {
        if let Some(comps) = builtin.get("components").and_then(Value::as_object) {
            for (name, _) in comps {
                known.insert(name.to_ascii_lowercase(), (name.clone(), false, String::new()));
            }
        }
    }
    if let Some(comps) = repo_cat.get("components").and_then(Value::as_object) {
        for (name, spec) in comps {
            let not_used = is_not_used(spec);
            let note = spec["whenToUse"]
                .as_str()
                .or_else(|| spec["description"].as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            known.insert(name.to_ascii_lowercase(), (name.clone(), not_used, note));
        }
    }

    // Determine whether the enclosing page opted into `afterburn.ui_catalog_enforce = "true"`.
    let page_enforced = enclosing_page(doc, root)
        .and_then(|pid| doc.node(pid))
        .is_some_and(|p| is_truthy_plugin(p.plugin_data.get("afterburn.ui_catalog_enforce")));

    let mut issues: Vec<Value> = Vec::new();
    let remaining = max_issues.saturating_sub(existing_count);

    // DFS with `in_ui_screen` tracking whether an ancestor is tagged `afterburn.ui_screen` or
    // the page opted in via `afterburn.ui_catalog_enforce`.
    let mut stack: Vec<(NodeId, bool, bool)> = vec![(root, page_enforced, false)];
    let mut seen = HashSet::new();

    while let Some((id, in_screen, ancestor_tagged)) = stack.pop() {
        if issues.len() >= remaining {
            break;
        }
        if !seen.insert(id) {
            continue;
        }
        let Some(n) = doc.node(id) else { continue };
        if !n.visible || n.opacity <= 0.0 {
            continue;
        }

        let is_screen = is_truthy_plugin(n.plugin_data.get("afterburn.ui_screen"));
        let tag = n
            .plugin_data
            .get("afterburn.ui_component")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());

        if let Some(comp_name) = tag {
            let key = comp_name.to_ascii_lowercase();
            match known.get(&key) {
                None => {
                    issues.push(json!({
                        "kind": "unknown_ui_component",
                        "id": id,
                        "component": comp_name,
                        "detail": format!(
                            "frame \"{}\" is tagged afterburn.ui_component=\"{}\" which is not in the repo or builtin UI catalog",
                            n.name, comp_name
                        )
                    }));
                }
                Some((_, true, note)) => {
                    let suffix = if note.is_empty() {
                        String::new()
                    } else {
                        format!(" ({note})")
                    };
                    issues.push(json!({
                        "kind": "not_used_ui_component",
                        "id": id,
                        "component": comp_name,
                        "detail": format!(
                            "frame \"{}\" uses \"{}\" which is marked not-used in .afterburn/ui-catalog.json{}",
                            n.name, comp_name, suffix
                        )
                    }));
                }
                Some((_, false, _)) => {}
            }
        } else if in_screen
            && !is_screen
            && !ancestor_tagged
            && !n.is_page()
            && matches!(n.kind, NodeKind::Frame)
            && !n.children.is_empty()
            && doc
                .world_bounds(id)
                .is_some_and(|b| b.width() >= 24.0 && b.height() >= 20.0)
        {
            // Only flag top-level untagged frames inside a screen container (not internal layout
            // sub-frames of an already-tagged component, and not when a descendant is tagged).
            if !has_tagged_descendant(doc, id) {
                issues.push(json!({
                    "kind": "untagged_ui_component",
                    "id": id,
                    "detail": format!(
                        "UI screen frame \"{}\" has no afterburn.ui_component tag; tag it with a catalog component from lookup_ui",
                        n.name
                    )
                }));
            }
        }

        let next_in_screen = in_screen || is_screen;
        let next_ancestor_tagged = ancestor_tagged || tag.is_some();
        for &c in n.children.iter().rev() {
            stack.push((c, next_in_screen, next_ancestor_tagged));
        }
    }

    issues
}

fn enclosing_page(doc: &Document, id: NodeId) -> Option<NodeId> {
    let mut cur = Some(id);
    let mut steps = 0;
    while let Some(nid) = cur {
        if doc.pages.contains(&nid) {
            return Some(nid);
        }
        cur = doc.node(nid)?.parent;
        steps += 1;
        if steps > 64 {
            break;
        }
    }
    None
}

fn is_truthy_plugin(val: Option<&String>) -> bool {
    match val.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("true" | "1" | "yes") => true,
        Some(s) if !s.is_empty() && s != "false" && s != "0" && s != "no" => true,
        _ => false,
    }
}

fn has_tagged_descendant(doc: &Document, root: NodeId) -> bool {
    let mut stack: Vec<NodeId> = doc
        .node(root)
        .map(|n| n.children.clone())
        .unwrap_or_default();
    let mut seen = 0usize;
    while let Some(id) = stack.pop() {
        seen += 1;
        if seen > 256 {
            break;
        }
        let Some(n) = doc.node(id) else { continue };
        if n.plugin_data
            .get("afterburn.ui_component")
            .is_some_and(|s| !s.trim().is_empty())
            || is_truthy_plugin(n.plugin_data.get("afterburn.ui_screen"))
        {
            return true;
        }
        for &c in &n.children {
            stack.push(c);
        }
    }
    false
}

fn normalize_platform(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "web" | "browser" | "pwa" => "web".into(),
        "desktop" | "macos" | "mac" | "windows" | "win" | "linux" | "egui" => "desktop".into(),
        "ios" | "iphone" | "ipad" | "ipados" | "swiftui" => "ios".into(),
        "android" | "compose" | "jetpack-compose" => "android".into(),
        "mobile" => "ios".into(),
        other => other.into(),
    }
}

fn tokenize(s: &str) -> Vec<String> {
    s.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| t.len() >= 2)
        .map(String::from)
        .collect()
}

fn score_component(
    name: &str,
    spec: &Value,
    tokens: &[String],
    platform: Option<&str>,
    stack: Option<&str>,
    is_repo: bool,
) -> i32 {
    let mut score = if is_repo { 15 } else { 0 };
    if let Some(st) = stack {
        if lookup_stack_key(spec, st).is_some() {
            score += 4;
        }
    }
    if tokens.is_empty() {
        return score + 1;
    }

    let name_lc = name.to_ascii_lowercase();
    let aliases_lc: Vec<String> = spec["aliases"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let cat_lc = spec["category"].as_str().unwrap_or("").to_ascii_lowercase();
    let when_lc = spec["whenToUse"].as_str().unwrap_or("").to_ascii_lowercase();
    let desc_lc = spec["description"].as_str().unwrap_or("").to_ascii_lowercase();
    let avoid_lc = spec["avoidWhen"].as_str().unwrap_or("").to_ascii_lowercase();
    let idiom_lc = platform
        .and_then(|p| {
            spec.get("platformIdioms")
                .and_then(|m| m.get(p))
                .and_then(Value::as_str)
        })
        .unwrap_or("")
        .to_ascii_lowercase();

    let mut matched_any = false;
    for tok in tokens {
        let mut tscore = 0;
        if name_lc == *tok {
            tscore += 40;
        } else if name_lc.contains(tok) {
            tscore += 22;
        }
        if aliases_lc.iter().any(|a| a == tok) {
            tscore += 32;
        } else if aliases_lc.iter().any(|a| a.contains(tok)) {
            tscore += 18;
        }
        if cat_lc.contains(tok) {
            tscore += 12;
        }
        if when_lc.contains(tok) {
            tscore += 10;
        }
        if desc_lc.contains(tok) {
            tscore += 8;
        }
        if idiom_lc.contains(tok) {
            tscore += 6;
        }
        if avoid_lc.contains(tok) {
            tscore += 2;
        }
        if tscore > 0 {
            matched_any = true;
            score += tscore;
        }
    }

    if matched_any { score } else { 0 }
}

fn lookup_stack_key<'a>(spec: &'a Value, stack: &str) -> Option<&'a Value> {
    let map = spec.get("stackMapping")?.as_object()?;
    if let Some(v) = map.get(stack) {
        return Some(v);
    }
    map.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(stack))
        .map(|(_, v)| v)
}

fn format_component(
    name: &str,
    spec: &Value,
    platform: Option<&str>,
    stack: Option<&str>,
    origin: &str,
) -> Value {
    let idiom = match platform {
        Some(p) => spec
            .get("platformIdioms")
            .and_then(|m| m.get(p))
            .cloned()
            .unwrap_or(Value::Null),
        None => spec.get("platformIdioms").cloned().unwrap_or(Value::Null),
    };
    let (stack_mapping, stack_note) = match stack {
        Some(st) => match lookup_stack_key(spec, st) {
            Some(v) => (v.clone(), None),
            None => (
                Value::Null,
                Some(format!("no stackMapping entry for stack \"{st}\"")),
            ),
        },
        None => (
            spec.get("stackMapping").cloned().unwrap_or(Value::Null),
            None,
        ),
    };

    let mut obj = json!({
        "name": name,
        "origin": origin,
        "category": spec["category"],
        "aliases": spec["aliases"],
        "platforms": spec["platforms"],
        "description": spec["description"],
        "whenToUse": spec["whenToUse"],
        "avoidWhen": spec["avoidWhen"],
        "variants": spec["variants"],
        "platformIdiom": idiom,
        "stackMapping": stack_mapping,
        "drawHint": spec["drawHint"],
    });
    if is_not_used(spec) {
        obj["status"] = json!("not-used");
    } else if let Some(st) = spec.get("status").and_then(Value::as_str) {
        obj["status"] = json!(st);
    }
    if let Some(note) = stack_note {
        obj["stackNote"] = json!(note);
    }
    obj
}

fn search_guidelines(
    tokens: &[String],
    platform: Option<&str>,
    stack: Option<&str>,
    repo_catalog: Option<&Value>,
    limit: usize,
) -> Vec<Value> {
    let mut all = Vec::new();
    if let Some(cat) = repo_catalog {
        load_repo_guidelines(cat, &mut all);
    }
    load_ux_guidelines(&mut all);
    load_app_interface(&mut all);
    load_charts(&mut all);
    if let Some(st) = stack {
        load_stack_guidelines(st, &mut all);
    }

    let mut scored: Vec<(i32, Guideline)> = Vec::new();
    for g in all {
        if let Some(p) = platform {
            if !platform_matches(&g.platform, p) {
                continue;
            }
        }
        let score = score_guideline(&g, tokens);
        if (tokens.is_empty() && (g.origin_bonus > 0
            || g.severity.eq_ignore_ascii_case("critical")
            || g.severity.eq_ignore_ascii_case("high")))
            || score > 0
        {
            scored.push((score, g));
        }
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.title.cmp(&b.1.title)));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, g)| {
            json!({
                "source": g.source,
                "category": g.category,
                "title": g.title,
                "platform": g.platform,
                "severity": g.severity,
                "description": g.description,
                "do": g.do_rule,
                "dont": g.dont_rule,
            })
        })
        .collect()
}

fn load_repo_guidelines(catalog: &Value, out: &mut Vec<Guideline>) {
    let Some(arr) = catalog.get("guidelines").and_then(Value::as_array) else {
        return;
    };
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let title = obj
            .get("title")
            .or_else(|| obj.get("issue"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let description = obj
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if title.is_empty() && description.is_empty() {
            continue;
        }
        let keywords = match obj.get("keywords") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
            _ => String::new(),
        };
        out.push(Guideline {
            source: obj
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("repo")
                .to_string(),
            origin_bonus: 25,
            category: obj
                .get("category")
                .and_then(Value::as_str)
                .unwrap_or("Repo")
                .to_string(),
            title,
            platform: obj
                .get("platform")
                .and_then(Value::as_str)
                .unwrap_or("All")
                .to_string(),
            description,
            do_rule: obj
                .get("do")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            dont_rule: obj
                .get("dont")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            severity: obj
                .get("severity")
                .and_then(Value::as_str)
                .unwrap_or("High")
                .to_string(),
            keywords,
        });
    }
}

fn platform_matches(csv_platform: &str, filter: &str) -> bool {
    let p = csv_platform.to_ascii_lowercase();
    if p.is_empty() || p == "all" {
        return true;
    }
    match filter {
        "web" => p.contains("web"),
        "ios" => p.contains("ios") || p.contains("mobile"),
        "android" => p.contains("android") || p.contains("mobile"),
        "desktop" => p.contains("desktop") || p.contains("web"),
        other => p.contains(other),
    }
}

fn score_guideline(g: &Guideline, tokens: &[String]) -> i32 {
    let base = g.origin_bonus
        + match g.severity.to_ascii_lowercase().as_str() {
            "critical" => 6,
            "high" => 3,
            _ => 1,
        };
    if tokens.is_empty() {
        return base;
    }
    let hay_title = g.title.to_ascii_lowercase();
    let hay_cat = g.category.to_ascii_lowercase();
    let hay_kw = g.keywords.to_ascii_lowercase();
    let hay_desc = g.description.to_ascii_lowercase();
    let hay_do = g.do_rule.to_ascii_lowercase();
    let hay_dont = g.dont_rule.to_ascii_lowercase();

    let mut matched = false;
    let mut score = base;
    for tok in tokens {
        let mut s = 0;
        if hay_title.contains(tok) {
            s += 14;
        }
        if hay_cat.contains(tok) {
            s += 10;
        }
        if hay_kw.contains(tok) {
            s += 10;
        }
        if hay_desc.contains(tok) {
            s += 6;
        }
        if hay_do.contains(tok) || hay_dont.contains(tok) {
            s += 4;
        }
        if s > 0 {
            matched = true;
            score += s;
        }
    }
    if matched { score } else { 0 }
}

fn load_ux_guidelines(out: &mut Vec<Guideline>) {
    // No,Category,Issue,Platform,Description,Do,Don't,Code Example Good,Code Example Bad,Severity
    for row in parse_csv(UX_GUIDELINES_CSV).into_iter().skip(1) {
        if row.len() < 10 {
            continue;
        }
        out.push(Guideline {
            source: "ux-guidelines".into(),
            origin_bonus: 0,
            category: row[1].clone(),
            title: row[2].clone(),
            platform: row[3].clone(),
            description: row[4].clone(),
            do_rule: row[5].clone(),
            dont_rule: row[6].clone(),
            severity: row[9].clone(),
            keywords: String::new(),
        });
    }
}

fn load_app_interface(out: &mut Vec<Guideline>) {
    // No,Category,Issue,Keywords,Platform,Description,Do,Don't,Code Example Good,Code Example Bad,Severity
    for row in parse_csv(APP_INTERFACE_CSV).into_iter().skip(1) {
        if row.len() < 11 {
            continue;
        }
        out.push(Guideline {
            source: "app-interface".into(),
            origin_bonus: 0,
            category: row[1].clone(),
            title: row[2].clone(),
            keywords: row[3].clone(),
            platform: row[4].clone(),
            description: row[5].clone(),
            do_rule: row[6].clone(),
            dont_rule: row[7].clone(),
            severity: row[10].clone(),
        });
    }
}

fn load_stack_guidelines(stack: &str, out: &mut Vec<Guideline>) {
    let (name, csv) = match stack {
        "shadcn" | "radix" | "react" | "nextjs" => ("stack:shadcn", STACK_SHADCN_CSV),
        "swiftui" | "ios" => ("stack:swiftui", STACK_SWIFTUI_CSV),
        "jetpack-compose" | "compose" | "android" => ("stack:jetpack-compose", STACK_COMPOSE_CSV),
        "flutter" => ("stack:flutter", STACK_FLUTTER_CSV),
        "react-native" | "rn" => ("stack:react-native", STACK_RN_CSV),
        "html-tailwind" | "tailwind" | "html" => ("stack:html-tailwind", STACK_TAILWIND_CSV),
        _ => return,
    };
    // No,Category,Guideline,Description,Do,Don't,Code Good,Code Bad,Severity,...
    for row in parse_csv(csv).into_iter().skip(1) {
        if row.len() < 9 {
            continue;
        }
        out.push(Guideline {
            source: name.into(),
            origin_bonus: 0,
            category: row[1].clone(),
            title: row[2].clone(),
            platform: "All".into(),
            description: row[3].clone(),
            do_rule: row[4].clone(),
            dont_rule: row[5].clone(),
            severity: row[8].clone(),
            keywords: format!("{} {}", stack, row[1]),
        });
    }
}

fn load_charts(out: &mut Vec<Guideline>) {
    // No,Data Type,Keywords,Best Chart Type,Secondary Options,Color Guidance,Accessibility Notes,Library Recommendation,Interactive Level
    for row in parse_csv(CHARTS_CSV).into_iter().skip(1) {
        if row.len() < 7 {
            continue;
        }
        out.push(Guideline {
            source: "charts".into(),
            origin_bonus: 0,
            category: "Chart".into(),
            title: format!("{} -> {}", row[1], row[3]),
            keywords: format!("chart graph plot {} {}", row[1], row[2]),
            platform: "All".into(),
            description: format!("Best chart: {}. Alternatives: {}.", row[3], row[4]),
            do_rule: row[5].clone(),
            dont_rule: row[6].clone(),
            severity: "Medium".into(),
        });
    }
}

/// Minimal RFC 4180 CSV parser (handles quoted fields and doubled quotes without extra crates).
fn parse_csv(input: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut chars = input.chars().peekable();
    let mut in_quotes = false;

    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
        } else {
            match c {
                '"' => in_quotes = true,
                ',' => {
                    row.push(std::mem::take(&mut field));
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    row.push(std::mem::take(&mut field));
                    if !row.iter().all(String::is_empty) {
                        rows.push(std::mem::take(&mut row));
                    } else {
                        row.clear();
                    }
                }
                '\n' => {
                    row.push(std::mem::take(&mut field));
                    if !row.iter().all(String::is_empty) {
                        rows.push(std::mem::take(&mut row));
                    } else {
                        row.clear();
                    }
                }
                _ => field.push(c),
            }
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use figcraft_engine::Session;

    fn temp_worktree(tag: &str, catalog_json: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "afterburn_ui_sdk_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let ab = dir.join(".afterburn");
        std::fs::create_dir_all(&ab).unwrap();
        std::fs::write(ab.join("ui-catalog.json"), catalog_json).unwrap();
        dir
    }

    #[test]
    fn finds_bottom_sheet_for_mobile_actions() {
        let out = lookup(&json!({"platform": "ios", "query": "bottom sheet actions"}), None);
        let comps = out["components"].as_array().unwrap();
        assert!(!comps.is_empty());
        assert_eq!(comps[0]["name"], "BottomSheet");
        assert!(comps[0]["platformIdiom"]
            .as_str()
            .unwrap()
            .contains("presentationDetents"));
    }

    #[test]
    fn filters_out_desktop_only_components_on_ios() {
        let out = lookup(&json!({"platform": "ios", "query": "table"}), None);
        let comps = out["components"].as_array().unwrap();
        assert!(comps.iter().all(|c| c["name"] != "DataTable"));
    }

    #[test]
    fn returns_stack_mapping_and_touch_guidelines() {
        let out = lookup(
            &json!({"platform": "android", "stack": "jetpack-compose", "query": "touch button"}),
            None,
        );
        let comps = out["components"].as_array().unwrap();
        assert_eq!(comps[0]["name"], "Button");
        assert!(comps[0]["stackMapping"].as_str().unwrap().contains("Button"));
        let guides = out["guidelines"].as_array().unwrap();
        assert!(guides
            .iter()
            .any(|g| g["title"].as_str().unwrap_or("").contains("Touch")));
    }

    #[test]
    fn merges_repo_catalog_override_and_custom_stack() {
        let dir = temp_worktree(
            "override",
            r#"{
              "catalogId": "vault.v1",
              "instructions": "Use plain words.",
              "components": {
                "MetricRibbon": {
                  "category": "data-display",
                  "platforms": ["web"],
                  "description": "Custom KPI strip",
                  "whenToUse": "Show live trading metrics",
                  "stackMapping": {"vault": "vault_ui.py:100"}
                }
              }
            }"#,
        );

        let out = lookup(
            &json!({"platform": "web", "stack": "vault", "query": "trading metrics"}),
            Some(&dir),
        );
        assert_eq!(out["repoCatalogLoaded"], true);
        assert_eq!(out["catalogId"], "vault.v1");
        assert!(out.get("stackWarning").is_none());
        assert_eq!(out["components"][0]["name"], "MetricRibbon");
        assert_eq!(out["components"][0]["origin"], "repo");
        assert_eq!(out["components"][0]["stackMapping"], "vault_ui.py:100");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_stack_returns_null_and_warning_instead_of_full_map() {
        let out = lookup(
            &json!({"platform": "web", "stack": "nonexistent-ui", "query": "button"}),
            None,
        );
        assert!(out["stackWarning"]
            .as_str()
            .unwrap_or("")
            .contains("nonexistent-ui"));
        assert_eq!(out["components"][0]["name"], "Button");
        assert!(out["components"][0]["stackMapping"].is_null());
        assert!(out["components"][0]["stackNote"]
            .as_str()
            .unwrap_or("")
            .contains("nonexistent-ui"));
    }

    #[test]
    fn repo_guidelines_merge_and_rank_above_builtin() {
        let dir = temp_worktree(
            "guidelines",
            r#"{
              "catalogId": "vault.v1",
              "components": {},
              "guidelines": [
                {
                  "category": "Wording",
                  "title": "Plain client wording",
                  "platform": "Web",
                  "keywords": ["wording", "jargon", "copy", "navigation"],
                  "description": "Use plain English for company owners.",
                  "do": "Say 'your books' and 'Money in / Money out'.",
                  "dont": "Never show Odoo or raw enum keys.",
                  "severity": "High"
                }
              ]
            }"#,
        );

        let out = lookup(
            &json!({"platform": "web", "query": "wording copy navigation"}),
            Some(&dir),
        );
        let guides = out["guidelines"].as_array().unwrap();
        assert!(!guides.is_empty());
        assert_eq!(guides[0]["title"], "Plain client wording");
        assert_eq!(guides[0]["source"], "repo");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_stack_specific_guidelines_for_burn() {
        let out = lookup(
            &json!({"platform": "ios", "stack": "swiftui", "query": "state view", "limit": 6}),
            None,
        );
        let guides = out["guidelines"].as_array().unwrap();
        assert!(guides.iter().any(|g| g["source"] == "stack:swiftui"));
    }

    #[test]
    fn lint_catalog_conformance_flags_unknown_not_used_and_untagged_only_in_ui_screens() {
        let dir = temp_worktree(
            "lint",
            r#"{
              "catalogId": "vault.v1",
              "components": {
                "PageHero": {"category": "layout", "platforms": ["web"], "description": "Built."},
                "Modal": {"category": "overlay", "platforms": ["web"], "status": "not-used", "description": "Not used in the vault.", "whenToUse": "Use Disclosure instead."},
                "Toast": {"category": "feedback", "platforms": ["web"], "description": "Not used in the vault."}
              }
            }"#,
        );

        let mut s = Session::new();
        let page = s.page().unwrap();

        // Architecture diagram frame (NOT inside afterburn.ui_screen) -> must NOT be flagged as untagged.
        let arch = s
            .execute(
                "node.create",
                &json!({"type": "frame", "parent": page, "name": "ArchBox", "x": 0, "y": 0, "width": 200, "height": 100}),
            )
            .unwrap()["id"]
            .as_u64()
            .unwrap();
        s.execute(
            "node.create",
            &json!({"type": "text", "parent": arch, "name": "ArchLabel", "text": "Service", "x": 8, "y": 8}),
        )
        .unwrap();

        // UI screen container tagged afterburn.ui_screen = "true".
        let screen = s
            .execute(
                "node.create",
                &json!({
                    "type": "frame", "parent": page, "name": "OverviewScreen",
                    "x": 0, "y": 200, "width": 800, "height": 600,
                    "props": {"pluginData": {"afterburn.ui_screen": "true"}}
                }),
            )
            .unwrap()["id"]
            .as_u64()
            .unwrap();

        // Valid component -> no issue.
        s.execute(
            "node.create",
            &json!({
                "type": "frame", "parent": screen, "name": "Hero",
                "x": 0, "y": 0, "width": 600, "height": 100,
                "props": {"pluginData": {"afterburn.ui_component": "PageHero"}}
            }),
        )
        .unwrap();

        // Unknown component -> unknown_ui_component.
        s.execute(
            "node.create",
            &json!({
                "type": "frame", "parent": screen, "name": "MysteryWidget",
                "x": 0, "y": 120, "width": 200, "height": 60,
                "props": {"pluginData": {"afterburn.ui_component": "FloatingCarousel"}}
            }),
        )
        .unwrap();

        // Explicitly not-used component -> not_used_ui_component.
        s.execute(
            "node.create",
            &json!({
                "type": "frame", "parent": screen, "name": "BadModal",
                "x": 0, "y": 200, "width": 300, "height": 150,
                "props": {"pluginData": {"afterburn.ui_component": "Modal"}}
            }),
        )
        .unwrap();

        // Description-based "Not used" component -> not_used_ui_component.
        s.execute(
            "node.create",
            &json!({
                "type": "frame", "parent": screen, "name": "BadToast",
                "x": 0, "y": 370, "width": 200, "height": 40,
                "props": {"pluginData": {"afterburn.ui_component": "Toast"}}
            }),
        )
        .unwrap();

        // Untagged frame inside screen with a text child -> untagged_ui_component.
        let untagged = s
            .execute(
                "node.create",
                &json!({"type": "frame", "parent": screen, "name": "MysteryBlock", "x": 0, "y": 430, "width": 300, "height": 80}),
            )
            .unwrap()["id"]
            .as_u64()
            .unwrap();
        s.execute(
            "node.create",
            &json!({"type": "text", "parent": untagged, "name": "T", "text": "Hello", "x": 8, "y": 8}),
        )
        .unwrap();

        let issues = lint_catalog_conformance(s.doc().unwrap(), page, &dir, 0, 50);
        let kinds: Vec<&str> = issues.iter().filter_map(|i| i["kind"].as_str()).collect();
        assert!(kinds.contains(&"unknown_ui_component"), "{issues:?}");
        assert_eq!(
            kinds.iter().filter(|&&k| k == "not_used_ui_component").count(),
            2,
            "{issues:?}"
        );
        assert_eq!(
            kinds.iter().filter(|&&k| k == "untagged_ui_component").count(),
            1,
            "ArchBox must not be flagged, only MysteryBlock: {issues:?}"
        );
        assert!(issues
            .iter()
            .find(|i| i["kind"] == "untagged_ui_component")
            .unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("MysteryBlock"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
