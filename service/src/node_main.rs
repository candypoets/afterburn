//! The per-machine Afterburn node. Repositories own designs; this process owns live sessions.

mod agent;
mod agent_tools;
mod comments;
mod config;
mod error;
mod herdr;
mod mcp;
mod node;
mod node_brief;
mod node_context;
mod node_documents;
mod node_edit;
mod node_git;
mod node_herdr;
mod node_media;
mod node_migration;
mod node_models;
mod node_ui_sdk;
mod workspace;

use crate::error::{Error, Result};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;

fn main() {
    if let Err(error) = run() {
        eprintln!("afterburn-node: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    figcraft_text::scan_system_fonts_on_demand();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let address = option(&args, "--bind")
        .or_else(|| option(&args, "--address"))
        .or_else(|| std::env::var("AFTERBURN_NODE").ok())
        .unwrap_or_else(|| "127.0.0.1:47822".into());
    match args.first().map(String::as_str).unwrap_or("help") {
        "serve" => node::serve(&address),
        "migrate" => {
            let records = option(&args, "--records")
                .ok_or_else(|| Error::new("migrate needs --records PATH"))?;
            node_migration::migrate(&address, std::path::Path::new(&records))
        }
        "request" => {
            let input = args
                .get(1)
                .ok_or_else(|| Error::new("request needs one JSON object"))?;
            let result = request(&address, serde_json::from_str(input)?)?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            if result["ok"] == false {
                return Err(Error::new("node rejected the request"));
            }
            Ok(())
        }
        "mcp" => mcp_proxy(&address, option(&args, "--path").as_deref()),
        "build-info" => {
            println!(
                "{}",
                json!({"build_id":afterburn_build::BUILD_ID,"version":afterburn_build::VERSION,"protocol":node::PROTOCOL})
            );
            Ok(())
        }
        "--version" | "version" => {
            println!(
                "afterburn-node {} protocol {} build {}",
                env!("CARGO_PKG_VERSION"),
                node::PROTOCOL,
                afterburn_build::BUILD_ID
            );
            Ok(())
        }
        "help" | "--help" | "-h" => {
            println!("afterburn-node serve [--bind 127.0.0.1:47822]\nafterburn-node request '<JSON>' [--address HOST:PORT]\nafterburn-node mcp [--path WORKTREE] [--address HOST:PORT]\n\nOne node per machine; remote clients use one SSH tunnel to its loopback socket.\nRequest methods: hello, host.status, host.ensure, workspaces, workspace.create, workspace.focus, open, init, send, diff, sync, sync_status, sync.prepare, sync.finish, session.inspect, session.command, session.save, media.add, media.read, media.frames, media.probe, edit.apply, merge.plan, merge.apply.\nHerdr installation requires host.ensure with install_herdr:true. Designs live in .afterburn/map.figcraft; no owner link or server key is needed.");
            Ok(())
        }
        command => Err(Error::new(format!("unknown command {command:?}"))),
    }
}

fn option(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|p| p[0] == flag).map(|p| p[1].clone())
}

/// A record belongs to the agent that makes it: Herdr gives every pane's processes its pane and
/// workspace ids, so the node can cancel the record when that agent exits.
fn record_owner(request: &mut Value, env: impl Fn(&str) -> Option<String>) {
    if request["method"] != "record" {
        return;
    }
    for (field, key) in [
        ("pane", "HERDR_PANE_ID"),
        ("workspace", "HERDR_WORKSPACE_ID"),
    ] {
        if request[field].as_str().is_none_or(|v| v.trim().is_empty()) {
            if let Some(value) = env(key).filter(|v| !v.trim().is_empty()) {
                request[field] = json!(value);
            }
        }
    }
}

fn request(address: &str, mut request: Value) -> Result<Value> {
    record_owner(&mut request, |key| std::env::var(key).ok());
    request["id"] = json!(1);
    request["version"] = json!(node::PROTOCOL);
    let mut stream = TcpStream::connect(address)?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(180)))?;
    serde_json::to_writer(&mut stream, &request)?;
    stream.write_all(b"\n")?;
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        let n = (&mut reader)
            .take(node::MAX_FRAME as u64 + 1)
            .read_line(&mut line)?;
        if n == 0 || n > node::MAX_FRAME {
            return Err(Error::new("node closed connection or exceeded frame limit"));
        }
        let reply: Value = serde_json::from_str(&line)?;
        if reply.get("id") == Some(&json!(1)) {
            return Ok(reply);
        }
    }
}

/// Shape a node reply the way FigCraft's own MCP does: reads return the node itself, commands
/// return their result, and a screenshot returns an image. Uses compact JSON (no pretty-printing)
/// to minimise agent token consumption.
fn tool_result(tool: &str, reply: &Value) -> Result<Value> {
    if reply["ok"] != true {
        return Ok(
            json!({"content":[{"type":"text","text":serde_json::to_string(reply)?}],"isError":true}),
        );
    }
    if tool == "video_frames" {
        if let Some(data) = reply["data"].as_str() {
            let about = json!({"seconds": reply["seconds"], "columns": reply["columns"], "order": reply["order"]});
            return Ok(json!({"content":[
                {"type":"image","data":data,"mimeType":"image/png"},
                {"type":"text","text":serde_json::to_string(&about)?}
            ]}));
        }
    }
    if tool == "screenshot" {
        if let Some(data) = reply["data"].as_str() {
            let mime = match reply["format"].as_str().unwrap_or("png") {
                "jpg" | "jpeg" => "image/jpeg",
                "webp" => "image/webp",
                _ => "image/png",
            };
            let info = json!({
                "width": reply["width"],
                "height": reply["height"],
                "scale": reply["scale"],
                "format": reply["format"],
            });
            return Ok(json!({"content":[
                {"type":"image","data":data,"mimeType":mime},
                {"type":"text","text":serde_json::to_string(&info)?}
            ]}));
        }
    }
    let body = match tool {
        "inspect_document" | "get_node" => &reply["document"],
        "run_command" | "create_node" | "set_properties" | "batch" | "draw" | "patch_nodes"
        | "insert_svg" | "create_code_block" => &reply["result"],
        _ => reply,
    };
    Ok(json!({"content":[{"type":"text","text":serde_json::to_string(body)?}]}))
}

/// Persistent TCP client for the MCP proxy: avoids opening two TCP connections and running
/// `open` (plus `git rev-parse`) on every single tool call. Reconnects and re-opens the worktree
/// only when the connection drops or the node reports a stale session / branch change.
struct PersistentClient {
    address: String,
    path: String,
    conn: Option<(BufReader<TcpStream>, TcpStream)>,
    session: Option<Value>,
    next_id: u64,
}

impl PersistentClient {
    fn new(address: &str, path: String) -> Self {
        Self {
            address: address.to_owned(),
            path,
            conn: None,
            session: None,
            next_id: 0,
        }
    }

    fn connect(&mut self) -> Result<()> {
        if self.conn.is_some() {
            return Ok(());
        }
        let stream = TcpStream::connect(&self.address)?;
        let _ = stream.set_nodelay(true);
        stream.set_read_timeout(Some(std::time::Duration::from_secs(180)))?;
        let writer = stream.try_clone()?;
        self.conn = Some((BufReader::new(stream), writer));
        Ok(())
    }

    fn send_raw(&mut self, mut req: Value) -> Result<Value> {
        self.connect()?;
        self.next_id = self.next_id.saturating_add(1);
        let req_id = self.next_id;
        record_owner(&mut req, |key| std::env::var(key).ok());
        req["id"] = json!(req_id);
        req["version"] = json!(node::PROTOCOL);
        let outcome: Result<Value> = (|| {
            let (reader, writer) = self
                .conn
                .as_mut()
                .ok_or_else(|| Error::new("node connection unavailable"))?;
            serde_json::to_writer(&mut *writer, &req)?;
            writer.write_all(b"\n")?;
            writer.flush()?;
            loop {
                let mut line = String::new();
                let n = reader
                    .take(node::MAX_FRAME as u64 + 1)
                    .read_line(&mut line)?;
                if n == 0 || n > node::MAX_FRAME {
                    return Err(Error::new("node closed connection or exceeded frame limit"));
                }
                let reply: Value = serde_json::from_str(&line)?;
                if reply.get("id") == Some(&json!(req_id)) {
                    return Ok(reply);
                }
            }
        })();
        if outcome.is_err() {
            self.conn = None;
        }
        outcome
    }

    fn ensure_open(&mut self) -> Result<Value> {
        if let Some(session) = &self.session {
            return Ok(session.clone());
        }
        let opened = self.send_raw(json!({"method":"open","path":self.path}))?;
        if opened["ok"] != true {
            return Err(Error::new(
                opened["error"]
                    .as_str()
                    .unwrap_or("cannot open worktree"),
            ));
        }
        self.session = Some(opened["session"].clone());
        Ok(opened["session"].clone())
    }

    /// Execute one MCP tool request. Only idempotent read calls retry after a dropped connection
    /// or branch/session invalidation; mutating calls never double-execute.
    fn call(&mut self, mut req: Value, idempotent: bool) -> Value {
        let session = match self.ensure_open() {
            Ok(s) => s,
            Err(e) => return json!({"ok":false,"error":e.to_string()}),
        };
        req["session"] = session;
        let first = self.send_raw(req.clone());
        match first {
            Ok(reply) => {
                let stale = reply["ok"] != true
                    && reply["error"].as_str().is_some_and(|e| {
                        e.contains("unknown document session")
                            || e.contains("worktree changed branch")
                    });
                if stale {
                    self.session = None;
                    if let Ok(fresh) = self.ensure_open() {
                        req["session"] = fresh;
                        // Branch/session error happened before any mutation ran, so retrying once
                        // against the fresh session is safe.
                        return self.send_raw(req).unwrap_or_else(|e| {
                            json!({"ok":false,"error":format!("{e}; command outcome may be unknown, inspect before retrying")})
                        });
                    }
                }
                reply
            }
            Err(first_err) => {
                self.conn = None;
                self.session = None;
                if idempotent {
                    if let Ok(fresh) = self.ensure_open() {
                        req["session"] = fresh;
                        return self
                            .send_raw(req)
                            .unwrap_or_else(|e| json!({"ok":false,"error":e.to_string()}));
                    }
                }
                json!({"ok":false,"error":format!("{first_err}; command outcome may be unknown, inspect before retrying")})
            }
        }
    }
}

/// Small stdio MCP adapter for agents. Commands always execute inside the node's live session.
/// Without `--path` it opens the folder it runs in: the agent's worktree, so one user-scoped MCP
/// entry serves every worktree.
fn mcp_proxy(address: &str, path: Option<&str>) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let path = path.map_or_else(|| cwd.to_string_lossy().into_owned(), str::to_owned);
    let worktree_path = std::path::PathBuf::from(&path);
    let mut client = PersistentClient::new(address, path);
    client.ensure_open()?;
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.len() > node::MAX_FRAME {
            return Err(Error::new("MCP request too large"));
        }
        let value: Value = serde_json::from_str(&line)?;
        let Some(id) = value.get("id") else { continue };
        let result = match value["method"].as_str().unwrap_or("") {
            "initialize" => {
                json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"afterburn-node","version":env!("CARGO_PKG_VERSION")}})
            }
            "ping" => json!({}),
            "tools/list" => json!({"tools":[
                {"name":"draw","description":"Build a nested diagram/UI subtree in ONE undo step (tree.create): pass reusable styles, shorthand keys (w,h,r,pad,size,weight,font,align,color,bg,strokeW,dashed), nested children (including first-class `type: \"code\"` syntax-highlighted auto-formatted code blocks with Solidity/Rust/TS/JS/Python/Go/SQL/JSON/YAML/TOML/Bash/Proto/Diff and `file`+`lines` worktree pull), named refs, auto-routed edges [{from,to,routing?,label?,arrow?,color?,dashed?}], and optional lint:true","inputSchema":{"type":"object","properties":{"parent":{"type":"integer"},"styles":{"type":"object"},"nodes":{"type":"array","items":{"type":"object"}},"edges":{"type":"array","items":{"type":"object"}},"lint":{"type":"boolean"},"select":{"type":"boolean"},"label":{"type":"string"}},"required":["nodes"]}},
                {"name":"create_code_block","description":"Create a syntax-highlighted, auto-formatted code block card (code.create): supports Solidity, Rust, TS/JS, Python, Go, SQL, JSON, YAML, TOML, Bash, Proto, Diff. Pass inline `code` OR pull directly from the worktree with `file` + `lines: [start, end]` (zero code tokens). Auto-prettifies by default (`format: true`), supports `lineNumbers`, `startLine`, `highlightLines`, `title`, `theme` (dark|light|auto)","inputSchema":{"type":"object","properties":{"code":{"type":"string"},"file":{"type":"string"},"lines":{"type":"array","items":{"type":"integer"}},"lang":{"type":"string"},"title":{"type":"string"},"parent":{"type":"integer"},"x":{"type":"number"},"y":{"type":"number"},"width":{"type":"number"},"fontSize":{"type":"number"},"fontFamily":{"type":"string"},"theme":{"type":"string","enum":["dark","light","auto"]},"lineNumbers":{"type":"boolean"},"startLine":{"type":"integer"},"highlightLines":{"type":"array","items":{"type":"integer"}},"format":{"type":"boolean"},"tabWidth":{"type":"integer"},"header":{"type":"boolean"},"name":{"type":"string"}}}},
                {"name":"batch","description":"Run several FigCraft commands as ONE atomic undo step (command.batch). Later steps can reference earlier results with {\"$step\": n} (0-based; optional \"field\")","inputSchema":{"type":"object","properties":{"commands":{"type":"array","items":{"type":"object","properties":{"command":{"type":"string"},"params":{"type":"object"}},"required":["command"]}},"label":{"type":"string"}},"required":["commands"]}},
                {"name":"patch_nodes","description":"Update properties on many distinct layers in ONE undo step (node.patch): patches is [{id, ...props/shorthands}]","inputSchema":{"type":"object","properties":{"patches":{"type":"array","items":{"type":"object"}},"label":{"type":"string"}},"required":["patches"]}},
                {"name":"insert_svg","description":"Insert an inline SVG string directly onto the canvas (svg.insert) with optional x, y, width, height, name","inputSchema":{"type":"object","properties":{"svg":{"type":"string"},"parent":{"type":"integer"},"x":{"type":"number"},"y":{"type":"number"},"width":{"type":"number"},"height":{"type":"number"},"name":{"type":"string"}},"required":["svg"]}},
                {"name":"lint_page","description":"Fast geometry & visual lint of a page or subtree (text_overflow, child_clipped, z_occluded, sibling_overlap, connector_crosses_text, low_contrast) without taking a screenshot","inputSchema":{"type":"object","properties":{"page":{"type":"integer"},"root":{"type":"integer"},"maxIssues":{"type":"integer"}}}},
                {"name":"find_nodes","description":"Search layers by name, text substring, type, pluginKey/pluginValue, or world bounds [x,y,w,h]","inputSchema":{"type":"object","properties":{"page":{"type":"integer"},"name":{"type":"string"},"text":{"type":"string"},"type":{"type":"string"},"pluginKey":{"type":"string"},"pluginValue":{"type":"string"},"bounds":{"type":"array","items":{"type":"number"}},"limit":{"type":"integer"},"mode":{"type":"string","enum":["outline","layout","full"]}}}},
                {"name":"inspect_document","description":"Read the authoritative live design; use mode 'outline' (smallest), 'layout' (default, compact), or 'full'","inputSchema":{"type":"object","properties":{"depth":{"type":"integer"},"mode":{"type":"string","enum":["outline","layout","full"]}}}},
                {"name":"get_node","description":"Read one layer (`id`) or several layers (`ids`) and their children; use mode 'outline', 'layout' (default), or 'full'","inputSchema":{"type":"object","properties":{"id":{"type":"integer"},"ids":{"type":"array","items":{"type":"integer"}},"depth":{"type":"integer"},"mode":{"type":"string","enum":["outline","layout","full"]}}}},
                {"name":"create_node","description":"Create a single layer (node.create): type, parent, name, x, y, width, height, text, path, props. Prefer `draw` for multi-node trees","inputSchema":{"type":"object","properties":{"type":{"type":"string"},"parent":{"type":"integer"},"name":{"type":"string"},"x":{"type":"number"},"y":{"type":"number"},"width":{"type":"number"},"height":{"type":"number"},"text":{"type":"string"},"path":{"type":"string"},"index":{"type":"integer"},"props":{"type":"object"}},"required":["type"]}},
                {"name":"set_properties","description":"Set identical properties on one or more layers (node.set): ids and a props object. Use `patch_nodes` for distinct per-layer edits","inputSchema":{"type":"object","properties":{"ids":{"type":"array","items":{"type":"integer"}},"props":{"type":"object"}},"required":["ids","props"]}},
                {"name":"screenshot","description":"Render layers, a page, or a page region `rect` [x,y,w,h] as PNG/JPG/WebP clamped to `maxSize` (default 1400 px); nothing is written","inputSchema":{"type":"object","properties":{"ids":{"type":"array","items":{"type":"integer"}},"page":{"type":"integer"},"scale":{"type":"number"},"maxSize":{"type":"integer"},"rect":{"type":"array","items":{"type":"number"}},"format":{"type":"string","enum":["png","jpg","webp"]}}}},
                {"name":"run_command","description":"Execute one FigCraft command in the live worktree session","inputSchema":{"type":"object","properties":{"command":{"type":"string"},"params":{"type":"object"}},"required":["command"]}},
                {"name":"list_commands","description":"Discover FigCraft commands and parameter schemas","inputSchema":{"type":"object","properties":{"filter":{"type":"string"}}}},
                {"name":"add_video","description":"Put a video clip on the canvas (media.add): source is the clip's absolute path on the node's machine; parent is the page or card id; x, y are relative to it. The card shows the first frame; the app plays the clip in place. Screenshots show the first frame only","inputSchema":{"type":"object","properties":{"source":{"type":"string"},"parent":{"type":"integer"},"x":{"type":"number"},"y":{"type":"number"},"width":{"type":"number"},"name":{"type":"string"}},"required":["source","parent"]}},
                {"name":"apply_edit","description":"Video editing (edit.apply): send a whole cut list {name, width?, height?, fps?, target_seconds?, clips:[{id, source, in, out, title?, crossfade?}], voice?:[{id, source, at, text?}], captions?:[{text, at, until, voice?}], music?:{source, gain_db?}}; sources are files in the worktree, times in seconds. The node checks it, renders it with ffmpeg and redraws the edit's frame (the playable take and a timeline picture); a refused edit lists every reason. parent, x, y are needed the first time only. Never move timeline layers: they are locked","inputSchema":{"type":"object","properties":{"edit":{"type":"object"},"parent":{"type":"integer"},"x":{"type":"number"},"y":{"type":"number"}},"required":["edit"]}},
                {"name":"video_frames","description":"Look at a video (media.frames): a contact sheet of its frames at the given times in seconds, or count frames evenly spread (default 6). node is a video card's id (an edit's take, or a clip card); file is a clip's file name","inputSchema":{"type":"object","properties":{"node":{"type":"integer"},"file":{"type":"string"},"times":{"type":"array","items":{"type":"number"}},"count":{"type":"integer"}}}},
                {"name":"video_probe","description":"Measure a video you cannot hear (media.probe): length, whether it has sound, loudness in LUFS, seconds of silence and of black picture","inputSchema":{"type":"object","properties":{"node":{"type":"integer"},"file":{"type":"string"}}}},
                {"name":"lookup_ui","description":"Query Afterburn's bundled UI-SDK (A2UI v1.0 component catalog + multi-platform UX/accessibility/chart guidelines, merged with optional repo `.afterburn/ui-catalog.json`) to pick idiomatic components for web, desktop, iOS, or Android screens before calling `draw`","inputSchema":{"type":"object","properties":{"query":{"type":"string","description":"Task, screen element, or component intent (e.g. 'select from 20 items', 'mobile actions', 'navigation', 'kpi trend chart')"},"platform":{"type":"string","enum":["web","desktop","ios","android","mobile"]},"category":{"type":"string","enum":["navigation","action","input","data-display","overlay","feedback","layout"]},"stack":{"type":"string","description":"Optional target UI stack (e.g. shadcn, swiftui, jetpack-compose, flutter, react-native, egui)"},"limit":{"type":"integer"},"includeGuidelines":{"type":"boolean"}}}},
                {"name":"node_request","description":"Call node diff, sync.prepare, sync.finish, merge or other worktree APIs","inputSchema":{"type":"object","properties":{"request":{"type":"object"}},"required":["request"]}}
            ]}),
            "tools/call" => {
                let args = &value["params"]["arguments"];
                let tool = value["params"]["name"].as_str().unwrap_or("");
                let idempotent = matches!(
                    tool,
                    "inspect_document"
                        | "get_node"
                        | "find_nodes"
                        | "lint_page"
                        | "list_commands"
                        | "screenshot"
                        | "video_frames"
                        | "video_probe"
                        | "lookup_ui"
                );
                if tool == "lookup_ui" {
                    let out = node_ui_sdk::lookup(args, Some(worktree_path.as_path()));
                    let reply = json!({"ok": true, "result": out});
                    tool_result(tool, &reply)?
                } else {
                let req = match tool {
                    "inspect_document" => json!({
                        "method":"session.inspect",
                        "depth":args["depth"],
                        "mode":args["mode"].as_str().unwrap_or("layout"),
                    }),
                    "get_node" => json!({
                        "method":"session.inspect",
                        "node":args["id"],
                        "ids":args["ids"],
                        "depth":args["depth"],
                        "mode":args["mode"].as_str().unwrap_or("layout"),
                    }),
                    "find_nodes" => {
                        let mut r = if args.is_object() { args.clone() } else { json!({}) };
                        r["method"] = json!("session.find");
                        r
                    }
                    "lint_page" => json!({
                        "method":"session.lint",
                        "page":args["page"],
                        "root":args["root"],
                        "maxIssues":args["maxIssues"],
                    }),
                    "draw" => json!({
                        "method":"session.command",
                        "command":"tree.create",
                        "params":args,
                    }),
                    "create_code_block" => json!({
                        "method":"session.command",
                        "command":"code.create",
                        "params":args,
                    }),
                    "batch" => json!({
                        "method":"session.command",
                        "command":"command.batch",
                        "params":args,
                    }),
                    "patch_nodes" => json!({
                        "method":"session.command",
                        "command":"node.patch",
                        "params":args,
                    }),
                    "insert_svg" => json!({
                        "method":"session.command",
                        "command":"svg.insert",
                        "params":args,
                    }),
                    "run_command" => {
                        json!({"method":"session.command","command":args["command"],"params":args["params"]})
                    }
                    "list_commands" => json!({"method":"session.commands","filter":args["filter"]}),
                    "create_node" => {
                        let mut params = args.clone();
                        if params.get("select").is_none() {
                            params["select"] = json!(false);
                        }
                        json!({"method":"session.command","command":"node.create","params":params})
                    }
                    "set_properties" => {
                        let mut params = args["props"].clone();
                        if !params.is_object() {
                            params = json!({});
                        }
                        params["ids"] = args["ids"].clone();
                        json!({"method":"session.command","command":"node.set","params":params})
                    }
                    "screenshot" => json!({
                        "method":"session.render",
                        "ids":args["ids"],
                        "page":args["page"],
                        "scale":args["scale"],
                        "maxSize":args.get("maxSize").cloned().unwrap_or_else(|| json!(1400)),
                        "rect":args["rect"],
                        "format":args["format"],
                    }),
                    "apply_edit" | "video_frames" | "video_probe" => {
                        let mut request = args.clone();
                        if !request.is_object() {
                            request = json!({});
                        }
                        request["method"] = json!(match tool {
                            "apply_edit" => "edit.apply",
                            "video_frames" => "media.frames",
                            _ => "media.probe",
                        });
                        request
                    }
                    "add_video" => {
                        let mut request = args.clone();
                        if !request.is_object() {
                            request = json!({});
                        }
                        request["method"] = json!("media.add");
                        request
                    }
                    "node_request" => args["request"].clone(),
                    _ => json!({"method":"unknown"}),
                };
                let reply = client.call(req, idempotent);
                tool_result(tool, &reply)?
                }
            }
            _ => {
                println!(
                    "{}",
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"unknown method"}})
                );
                continue;
            }
        };
        println!("{}", json!({"jsonrpc":"2.0","id":id,"result":result}));
        std::io::stdout().flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod record_owner_tests {
    use super::*;

    #[test]
    fn a_record_carries_the_pane_and_workspace_of_the_agent_that_sends_it() {
        let env = |key: &str| match key {
            "HERDR_PANE_ID" => Some("wX:p2".to_owned()),
            "HERDR_WORKSPACE_ID" => Some("wX".to_owned()),
            _ => None,
        };
        let mut record = json!({"method":"record","request":"r"});
        record_owner(&mut record, env);
        assert_eq!(
            (record["pane"].as_str(), record["workspace"].as_str()),
            (Some("wX:p2"), Some("wX"))
        );
        let mut named = json!({"method":"record","pane":"w1:p1"});
        record_owner(&mut named, env);
        assert_eq!(named["pane"], "w1:p1", "an explicit pane wins");
        let mut diff = json!({"method":"diff"});
        record_owner(&mut diff, env);
        assert!(diff.get("pane").is_none());
    }
}
