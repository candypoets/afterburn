//! Zero-login native Miro clipboard exporter (`miro-data-v1`).
//!
//! Converts an Afterburn [`ExportTarget`] (selection, current page, or whole map) into an HTML
//! clipboard fragment embedding Miro's native `miro-data-v1` payload (ASCII-escaped JSON, byte
//! shifted by `+59` mod 256, Base64-encoded inside `<span data-meta="<--(miro-data-v1)...(/miro-data-v1)-->"></span>`).
//! Pasting into any Miro board with `⌘V` / `Ctrl+V` creates editable native Miro frames, shapes,
//! and text objects with zero OAuth, API keys, or Miro admin approval.

use serde_json::{Value, json};

use crate::miro::{MiroOptions, MiroPlan, PlannedFrame, PlannedShape, PlannedText, plan_board};
use crate::{ExportScope, ExportTarget};

/// Byte offset applied to each ASCII byte of the Miro clipboard JSON before Base64 encoding.
const MIRO_BYTE_SHIFT: u8 = 59;
const MARKER_START: &str = "<--(miro-data-v1)";
const MARKER_END: &str = "(/miro-data-v1)-->";

/// Ready-to-copy Miro clipboard payload produced from an Afterburn map selection, page, or document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MiroClipboardPayload {
    /// HTML fragment containing the `<span data-meta="...">` `miro-data-v1` payload.
    /// Pass directly to `arboard::Clipboard::set_html` (which adds platform wrappers like Windows `CF_HTML`).
    pub html: String,
    /// Human-readable plain-text fallback placed alongside the HTML clipboard flavor.
    pub plain_text: String,
    pub frames: usize,
    pub shapes: usize,
    pub texts: usize,
}

impl MiroClipboardPayload {
    /// Total number of non-frame content objects (shapes + texts) in the payload.
    pub fn content_items(&self) -> usize {
        self.shapes + self.texts
    }
}

/// Build a native Miro clipboard payload from `target` without any network I/O or login.
///
/// - [`ExportScope::Selection`] pastes directly onto the board (`wrap_in_frames = false`) so
///   selected card(s) drop cleanly wherever the user pastes.
/// - [`ExportScope::CurrentPage`] and [`ExportScope::WholeMap`] wrap each exported page in a
///   titled native Miro frame (`wrap_in_frames = true`).
pub fn build_clipboard_payload(target: &ExportTarget) -> Result<MiroClipboardPayload, String> {
    let wrap_in_frames = target.scope != ExportScope::Selection;
    let board_name = if target.doc.name.trim().is_empty() {
        "Afterburn Map".to_string()
    } else {
        target.doc.name.trim().to_string()
    };
    let options = MiroOptions {
        access_token: String::new(),
        board_id: None,
        board_name,
        wrap_in_frames,
        include_connectors: false,
        connector_style: "elbowed".to_string(),
    };
    let plan = plan_board(target, &options)?;
    if plan.frames.is_empty() && plan.shapes.is_empty() && plan.texts.is_empty() {
        return Err(match target.scope {
            ExportScope::Selection => "No exportable cards, shapes, or text in the current selection.".into(),
            ExportScope::CurrentPage => "This page has no exportable content.".into(),
            ExportScope::WholeMap => "This map has no exportable pages or content.".into(),
        });
    }
    Ok(encode_plan(&plan))
}

/// Encode a [`MiroPlan`] into a [`MiroClipboardPayload`].
pub fn encode_plan(plan: &MiroPlan) -> MiroClipboardPayload {
    let mut objects = Vec::with_capacity(plan.frames.len() + plan.shapes.len() + plan.texts.len());
    let mut next_id = 0usize;

    for frame in &plan.frames {
        objects.push(build_frame_object(next_id, frame));
        next_id += 1;
    }
    for shape in &plan.shapes {
        objects.push(build_shape_object(next_id, shape));
        next_id += 1;
    }
    for text in &plan.texts {
        objects.push(build_text_object(next_id, text));
        next_id += 1;
    }

    let payload = json!({
        "isProtected": false,
        "boardId": "",
        "version": 2,
        "host": "miro.com",
        "asPortalAmount": 0,
        "copierType": "COPY",
        "data": {
            "meta": {},
            "objects": objects,
        }
    });

    let encoded = encode_miro_json(&payload);
    let plain_text = build_plain_fallback(plan);
    let alt_div = escape_html_text(&plain_text);
    let html = format!("<span data-meta=\"{MARKER_START}{encoded}{MARKER_END}\"></span><div>{alt_div}</div>");

    MiroClipboardPayload {
        html,
        plain_text,
        frames: plan.frames.len(),
        shapes: plan.shapes.len(),
        texts: plan.texts.len(),
    }
}

/// Decode a `miro-data-v1` HTML clipboard fragment back into its raw JSON [`Value`].
pub fn decode_clipboard_html(html: &str) -> Result<Value, String> {
    let start = html
        .find(MARKER_START)
        .ok_or_else(|| "Clipboard HTML does not contain a miro-data-v1 payload.".to_string())?
        + MARKER_START.len();
    let rest = &html[start..];
    let end = rest
        .find(MARKER_END)
        .ok_or_else(|| "Clipboard HTML is missing the closing miro-data-v1 marker.".to_string())?;
    let b64 = rest[..end].trim();
    let shifted = base64_decode(b64)?;
    let ascii: Vec<u8> = shifted.into_iter().map(|b| b.wrapping_sub(MIRO_BYTE_SHIFT)).collect();
    let json_str = String::from_utf8(ascii).map_err(|e| format!("Decoded Miro payload is not valid UTF-8: {e}"))?;
    serde_json::from_str(&json_str).map_err(|e| format!("Decoded Miro payload is not valid JSON: {e}"))
}

fn initial_id(index: usize) -> String {
    format!("{}", 1_000_000_000_000_000_001u64 + index as u64)
}

fn build_frame_object(index: usize, frame: &PlannedFrame) -> Value {
    let bg = frame.fill_color.as_deref().and_then(parse_hex_rgb).unwrap_or(0xFF_F4_E6);
    let style = json!({
        "fs": 14,
        "tc": 6_052_956,
        "ta": "l",
        "ff": 5,
        "ss": 4,
        "sc": 16_777_215,
        "bc": bg,
        "fo": 1,
        "fd": 0,
    })
    .to_string();

    json!({
        "id": index,
        "type": 14,
        "initialId": initial_id(index),
        "widgetData": {
            "type": "frame",
            "json": {
                "type": 12,
                "prevFrameIndex": -1,
                "x": frame.x,
                "y": frame.y,
                "width": frame.width,
                "height": frame.height,
                "size": { "width": frame.width, "height": frame.height },
                "style": style,
                "text": frame.title,
                "boardId": "",
                "isClusteringContainer": false,
                "speakerNotes": Value::Null,
                "coldStartType": Value::Null,
                "_parent": Value::Null,
                "_position": {
                    "offsetPx": { "x": frame.x, "y": frame.y },
                    "schema": "canvasOffsetPx",
                },
                "rotation": { "rotation": 0 },
                "scale": { "scale": 1 },
                "relativeRotation": 0,
                "relativeScale": 1,
            }
        }
    })
}

fn build_shape_object(index: usize, shape: &PlannedShape) -> Value {
    let st = miro_shape_code(shape.shape);
    let bc: i64 = shape.fill_color.as_deref().and_then(parse_hex_rgb).map(i64::from).unwrap_or(-1);
    let bo = shape.fill_opacity.unwrap_or(1.0);
    let (brc, brw, bro) = match shape.border_color.as_deref().and_then(parse_hex_rgb) {
        Some(rgb) => (i64::from(rgb), shape.border_width.unwrap_or(1.0).round().clamp(1.0, 24.0), shape.border_opacity.unwrap_or(1.0)),
        None => (-1, 0.0, 1.0),
    };
    let brs = match shape.border_style {
        "dotted" => 0,
        "dashed" => 1,
        _ => 2,
    };
    let tc = shape.text_color.as_deref().and_then(parse_hex_rgb).unwrap_or(0x1A_1A_1A);
    let fs = shape.font_size.unwrap_or(14).clamp(10, 288);
    let ta = miro_align_h_code(shape.text_align);
    let tav = miro_align_v_code(shape.text_align_vertical);
    let brr = if st == 7 { 10 } else { 0 };

    let style = json!({
        "st": st,
        "ss": 2,
        "sc": 1_710_618,
        "bc": bc,
        "bo": bo,
        "brc": brc,
        "brw": brw,
        "bro": bro,
        "brs": brs,
        "ffn": "Noto Sans",
        "tc": tc,
        "tsc": 1,
        "ta": ta,
        "tav": tav,
        "fs": fs,
        "b": 0,
        "i": 0,
        "u": 0,
        "s": 0,
        "bsc": 1,
        "VER": 2.1,
        "hl": "",
        "brr": brr,
    })
    .to_string();

    let (parent, position) = parent_and_position(shape.parent_frame, shape.x, shape.y);
    let text = if shape.content_html.is_empty() { "<p></p>".to_string() } else { shape.content_html.clone() };

    json!({
        "id": index,
        "type": 14,
        "initialId": initial_id(index),
        "widgetData": {
            "type": "shape",
            "json": {
                "shape": st.to_string(),
                "_parent": parent,
                "_position": position,
                "size": { "width": shape.width, "height": shape.height },
                "scale": { "scale": 1 },
                "relativeScale": 1,
                "rotation": { "rotation": 0 },
                "relativeRotation": 0,
                "text": text,
                "style": style,
            }
        }
    })
}

fn build_text_object(index: usize, text: &PlannedText) -> Value {
    let tc = text.color.as_deref().and_then(parse_hex_rgb).unwrap_or(0x1A_1A_1A);
    let ta = miro_align_h_code(text.text_align);
    let scale = ((f64::from(text.font_size) / 14.0).clamp(0.7, 8.0) * 1000.0).round() / 1000.0;
    let unscaled_w = (((text.width / scale).max(40.0)) * 100.0).round() / 100.0;

    let style = json!({
        "st": 14,
        "bc": -1,
        "bo": 1,
        "bsc": 0,
        "ta": ta,
        "tc": tc,
        "tsc": 1,
        "ffn": "Noto Sans",
        "p": 0,
        "b": 0,
        "u": 0,
        "i": 0,
        "s": 0,
        "fw": 1,
        "brc": 16_777_215,
        "bro": 1,
        "brw": 0,
        "brs": 2,
        "hl": "",
    })
    .to_string();

    let (parent, position) = parent_and_position(text.parent_frame, text.x, text.y);

    json!({
        "id": index,
        "type": 14,
        "initialId": initial_id(index),
        "widgetData": {
            "type": "text",
            "json": {
                "_parent": parent,
                "_position": position,
                "size": { "width": unscaled_w, "height": 20 },
                "scale": { "scale": scale },
                "relativeScale": scale,
                "rotation": { "rotation": 0 },
                "relativeRotation": 0,
                "text": text.content_html,
                "style": style,
            }
        }
    })
}

fn parent_and_position(parent_frame: Option<usize>, x: f64, y: f64) -> (Value, Value) {
    match parent_frame {
        Some(frame_idx) => (
            json!({ "index": frame_idx }),
            json!({
                "offsetPx": { "x": x, "y": y },
                "schema": "parentOffsetPx",
                "containerType": "FRAME",
            }),
        ),
        None => (
            Value::Null,
            json!({
                "offsetPx": { "x": x, "y": y },
                "schema": "canvasOffsetPx",
            }),
        ),
    }
}

fn miro_shape_code(kind: &str) -> u32 {
    match kind {
        "rectangle" => 3,
        "circle" => 4,
        "rhombus" => 5,
        "triangle" => 6,
        "round_rectangle" => 7,
        "star" => 11,
        "pentagon" => 15,
        "hexagon" => 16,
        "octagon" => 17,
        _ => 7,
    }
}

fn miro_align_h_code(align: &str) -> &'static str {
    match align {
        "center" => "c",
        "right" => "r",
        _ => "l",
    }
}

fn miro_align_v_code(align: &str) -> &'static str {
    match align {
        "middle" => "m",
        "bottom" => "b",
        _ => "t",
    }
}

fn parse_hex_rgb(hex: &str) -> Option<u32> {
    let s = hex.trim().trim_start_matches('#');
    if s.len() < 6 {
        return None;
    }
    u32::from_str_radix(&s[..6], 16).ok()
}

fn build_plain_fallback(plan: &MiroPlan) -> String {
    let mut lines = Vec::new();
    for frame in &plan.frames {
        if !frame.title.trim().is_empty() {
            lines.push(frame.title.trim().to_string());
        }
    }
    for shape in &plan.shapes {
        let stripped = strip_html_tags(&shape.content_html);
        if !stripped.is_empty() {
            lines.push(stripped);
        }
    }
    for text in &plan.texts {
        let stripped = strip_html_tags(&text.content_html);
        if !stripped.is_empty() {
            lines.push(stripped);
        }
    }
    if lines.is_empty() {
        plan.board_name.clone()
    } else {
        lines.join("\n")
    }
}

fn strip_html_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                if !out.ends_with(' ') && !out.is_empty() {
                    out.push(' ');
                }
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn escape_html_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' => out.push_str("<br/>"),
            _ => out.push(ch),
        }
    }
    out
}

/// Serialize `value` to pure 7-bit ASCII JSON (escaping non-ASCII code points as `\uXXXX` /
/// surrogate pairs), shift every byte by `+59` mod 256, and Base64-encode.
fn encode_miro_json(value: &Value) -> String {
    let raw = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string());
    let ascii = escape_json_to_ascii(&raw);
    let shifted: Vec<u8> = ascii.into_iter().map(|b| b.wrapping_add(MIRO_BYTE_SHIFT)).collect();
    base64_encode(&shifted)
}

/// Convert any non-ASCII Unicode characters in an already-valid JSON string into `\uXXXX` escapes
/// (using UTF-16 surrogate pairs for code points > `U+FFFF`). Miro's clipboard decoder operates on
/// single-byte Latin-1 code units after `atob`, so pure ASCII JSON is required for Unicode safety.
fn escape_json_to_ascii(json: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(json.len());
    for ch in json.chars() {
        if ch.is_ascii() {
            out.push(ch as u8);
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                let esc = format!("\\u{unit:04x}");
                out.extend_from_slice(esc.as_bytes());
            }
        }
    }
    out
}

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 { u32::from(chunk[1]) } else { 0 };
        let b2 = if chunk.len() > 2 { u32::from(chunk[2]) } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(B64_TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(B64_TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity((input.len() / 4) * 3);
    let mut buf = [0u8; 4];
    let mut len = 0usize;
    let mut pad = 0usize;

    for byte in input.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            buf[len] = 0;
            len += 1;
            pad += 1;
        } else {
            let val = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return Err(format!("Invalid Base64 byte: 0x{byte:02x}")),
            };
            buf[len] = val;
            len += 1;
        }
        if len == 4 {
            let triple = (u32::from(buf[0]) << 18) | (u32::from(buf[1]) << 12) | (u32::from(buf[2]) << 6) | u32::from(buf[3]);
            out.push(((triple >> 16) & 0xFF) as u8);
            if pad < 2 {
                out.push(((triple >> 8) & 0xFF) as u8);
            }
            if pad < 1 {
                out.push((triple & 0xFF) as u8);
            }
            len = 0;
            pad = 0;
        }
    }
    if len != 0 {
        return Err("Truncated Base64 input.".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use figcraft_color::{Color, Paint};
    use figcraft_doc::{Document, Node, NodeId, NodeKind, TextData, TextStyle};
    use figcraft_geom::Affine;

    fn solid(r: u8, g: u8, b: u8) -> Paint {
        Paint::solid(Color::from_rgba8(r, g, b, 255))
    }

    fn sample_doc() -> (Document, NodeId, NodeId, NodeId) {
        let mut doc = Document::new("Afterburn Map");
        let page = doc.pages[0];
        if let Some(p) = doc.node_mut(page) {
            p.name = "Right-click export".into();
        }

        let cid = doc.alloc_id();
        let mut card = Node::new(cid, NodeKind::Frame, "Compliance & freeze", 280.0, 140.0);
        card.transform = Affine::translate((120.0, 80.0));
        card.corners.radii = [8.0; 4];
        card.fills = vec![solid(0xFF, 0xFA, 0xF2)];
        card.strokes = vec![solid(0xFF, 0x5A, 0x1F)];
        card.stroke.weight = 2.0;
        let card_id = doc.insert(card, page, None).unwrap();

        let lid = doc.alloc_id();
        let mut label = Node::new(
            lid,
            NodeKind::Text(TextData {
                characters: "Compliance · ⌘V — ready".into(),
                style: TextStyle { font_size: 15.0, ..TextStyle::default() },
                ..TextData::default()
            }),
            "title",
            240.0,
            24.0,
        );
        label.transform = Affine::translate((14.0, 14.0));
        label.fills = vec![solid(0x0B, 0x0B, 0x0D)];
        doc.insert(label, card_id, None).unwrap();

        let sid = doc.alloc_id();
        let mut standalone = Node::new(
            sid,
            NodeKind::Text(TextData {
                characters: "Section — Overview 🚀".into(),
                style: TextStyle { font_size: 28.0, ..TextStyle::default() },
                ..TextData::default()
            }),
            "heading",
            320.0,
            36.0,
        );
        standalone.transform = Affine::translate((120.0, 20.0));
        standalone.fills = vec![solid(0x0B, 0x0B, 0x0D)];
        let text_id = doc.insert(standalone, page, None).unwrap();

        (doc, page, card_id, text_id)
    }

    #[test]
    fn page_clipboard_payload_round_trips_with_unicode_and_frame_parenting() {
        let (doc, page, _, _) = sample_doc();
        let target = ExportTarget { doc, active_page: page, selection: Vec::new(), scope: ExportScope::CurrentPage };
        let payload = build_clipboard_payload(&target).unwrap();

        assert_eq!(payload.frames, 1);
        assert_eq!(payload.shapes, 1);
        assert_eq!(payload.texts, 1);
        assert!(payload.html.contains("<--(miro-data-v1)"));
        assert!(payload.html.contains("(/miro-data-v1)-->"));

        let decoded = decode_clipboard_html(&payload.html).unwrap();
        assert_eq!(decoded["version"], 2);
        assert_eq!(decoded["copierType"], "COPY");
        let objects = decoded["data"]["objects"].as_array().unwrap();
        assert_eq!(objects.len(), 3);

        // Object 0: frame
        assert_eq!(objects[0]["widgetData"]["type"], "frame");
        assert_eq!(objects[0]["widgetData"]["json"]["text"], "Right-click export");
        assert!(objects[0]["widgetData"]["json"]["_parent"].is_null());

        // Object 1: shape parented to frame 0 with preserved Unicode text and Afterburn colors
        assert_eq!(objects[1]["widgetData"]["type"], "shape");
        assert_eq!(objects[1]["widgetData"]["json"]["shape"], "7");
        assert_eq!(objects[1]["widgetData"]["json"]["_parent"]["index"], 0);
        assert_eq!(objects[1]["widgetData"]["json"]["_position"]["schema"], "parentOffsetPx");
        assert!(objects[1]["widgetData"]["json"]["text"].as_str().unwrap().contains("Compliance · ⌘V — ready"));
        let style: Value = serde_json::from_str(objects[1]["widgetData"]["json"]["style"].as_str().unwrap()).unwrap();
        assert_eq!(style["bc"], 0xFF_FA_F2);
        assert_eq!(style["brc"], 0xFF_5A_1F);
        assert_eq!(style["brr"], 10);

        // Object 2: standalone text with astral emoji preserved via UTF-16 surrogate escapes
        assert_eq!(objects[2]["widgetData"]["type"], "text");
        assert_eq!(objects[2]["widgetData"]["json"]["_parent"]["index"], 0);
        assert!(objects[2]["widgetData"]["json"]["text"].as_str().unwrap().contains("Section — Overview 🚀"));
    }

    #[test]
    fn selection_clipboard_payload_omits_wrapper_frame_and_uses_canvas_offset() {
        let (doc, page, card_id, _) = sample_doc();
        let target = ExportTarget { doc, active_page: page, selection: vec![card_id], scope: ExportScope::Selection };
        let payload = build_clipboard_payload(&target).unwrap();

        assert_eq!(payload.frames, 0);
        assert_eq!(payload.shapes, 1);
        assert_eq!(payload.texts, 0);

        let decoded = decode_clipboard_html(&payload.html).unwrap();
        let objects = decoded["data"]["objects"].as_array().unwrap();
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0]["widgetData"]["type"], "shape");
        assert!(objects[0]["widgetData"]["json"]["_parent"].is_null());
        assert_eq!(objects[0]["widgetData"]["json"]["_position"]["schema"], "canvasOffsetPx");
    }

    #[test]
    fn empty_page_returns_clear_error() {
        let doc = Document::new("Empty");
        let page = doc.pages[0];
        let target = ExportTarget { doc, active_page: page, selection: Vec::new(), scope: ExportScope::CurrentPage };
        let err = build_clipboard_payload(&target).unwrap_err();
        assert!(err.contains("no exportable content"));
    }
}
