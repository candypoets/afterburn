//! Worktree/branch document authority for the node's multiplexed transport.
//!
//! Callers serialize access to this manager and deliver every returned `Outgoing` using the
//! connection's joined peer id. Git and agents never write the live design: they use these
//! methods. `tick` polls disk and debounces saves; inactive branches are retained in Git's
//! worktree-local cache and cannot write the currently checked-out branch's file.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use base64::Engine as _;
use figcraft_collab::merge::{self, Side};
use figcraft_collab::{
    Change, ClientMsg, Hello, Limits, Outgoing, Presence, Resume, Server, ServerMsg, SessionState,
};
use figcraft_doc::{Document, ExportFormat, NodeId};
use figcraft_engine::inspect::InspectMode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{Error, Result};

pub const DESIGN_PATH: &str = ".afterburn/map.figcraft";
const SAVE_DELAY: Duration = Duration::from_millis(500);
const CACHE_VERSION_V1: u32 = 1;
const CACHE_VERSION: u32 = 2;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMetadata {
    pub id: String,
    pub worktree: PathBuf,
    pub branch: String,
    pub seq: u64,
    pub dirty: bool,
    pub active: bool,
    pub sync_prepared: bool,
    pub merge_ready: bool,
}

/// In a merge, `branch` is the live authority; `main` is the incoming disk/Git version.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MergePick {
    pub key: String,
    pub side: Side,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MergeConflict {
    pub key: String,
    pub branch: Vec<Change>,
    pub main: Vec<Change>,
}

#[derive(Clone, Debug)]
pub struct MergeOutcome {
    pub outgoing: Vec<Outgoing>,
    pub conflicts: Vec<MergeConflict>,
}

#[derive(Clone, Debug)]
pub struct SessionUpdate {
    pub session: String,
    pub outgoing: Vec<Outgoing>,
    pub error: Option<String>,
    pub metadata: SessionMetadata,
}

#[derive(Clone)]
struct Connected {
    hello: Hello,
    presence: Option<Presence>,
    ack: Option<u64>,
}

#[derive(Clone)]
struct LiveSession {
    id: String,
    worktree: PathBuf,
    branch: String,
    cache: PathBuf,
    server: Server,
    peers: BTreeMap<u32, Connected>,
    spotlight: Option<u32>,
    /// Exact bytes last read or saved. Also the three-way merge base for outside changes.
    disk: Option<Vec<u8>>,
    /// Whether `disk` changed since last written to its binary sidecar.
    disk_dirty: bool,
    /// The missing-file baseline is stable, including its initial page id.
    initial: Document,
    /// Pre-encoded `.figcraft` bytes of `initial`, so `persist()` never re-compresses it.
    initial_bytes: std::sync::Arc<Vec<u8>>,
    dirty: bool,
    edited: Instant,
    /// Durable save/reload gate. Contains the precise design being committed.
    frozen: Option<Vec<u8>>,
    /// Whether `frozen` changed since last written to its binary sidecar.
    frozen_dirty: bool,
    merge_ready: bool,
}

#[derive(Serialize, Deserialize)]
struct Cache {
    version: u32,
    worktree: PathBuf,
    branch: String,
    authority: SessionState,
    /// Legacy v1 inline bytes (omitted in v2; stored in `{id}.disk.bin`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disk: Option<Vec<u8>>,
    /// Legacy v1 inline bytes (omitted in v2; stored in `{id}.initial.bin`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    initial: Vec<u8>,
    #[serde(default)]
    has_disk: bool,
    dirty: bool,
    /// Legacy v1 inline bytes (omitted in v2; stored in `{id}.frozen.bin`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frozen: Option<Vec<u8>>,
    #[serde(default)]
    has_frozen: bool,
    #[serde(default)]
    merge_ready: bool,
}

#[derive(Default)]
pub struct NodeDocuments {
    sessions: BTreeMap<String, LiveSession>,
}

impl NodeDocuments {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open(&mut self, path: impl AsRef<Path>) -> Result<SessionMetadata> {
        let (worktree, branch, cache_dir) = identity(path.as_ref())?;
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        worktree.hash(&mut hash);
        branch.hash(&mut hash);
        let id = format!("{:016x}", hash.finish());
        if let Some(s) = self.sessions.get(&id) {
            if s.worktree != worktree || s.branch != branch {
                return Err(Error::new("document session identity collision"));
            }
            return Ok(s.metadata_active(true));
        }
        let cache = cache_dir.join(format!("{id}.json"));
        let mut s = match read_optional(&cache)? {
            Some(bytes) => {
                let mut saved: Cache = serde_json::from_slice(&bytes)?;
                if (saved.version != CACHE_VERSION && saved.version != CACHE_VERSION_V1)
                    || saved.worktree != worktree
                    || saved.branch != branch
                {
                    return Err(Error::new("document cache identity/version mismatch"));
                }
                if let Some(next) = read_next_client(&cache)? {
                    saved.authority.next_client = saved.authority.next_client.max(next);
                }
                let (initial_bytes, disk, frozen, needs_sidecar_sync) =
                    if saved.version == CACHE_VERSION_V1 {
                        (saved.initial, saved.disk, saved.frozen, true)
                    } else {
                        let initial_bytes = read_optional(&sidecar_path(&cache, "initial.bin"))?
                            .ok_or_else(|| Error::new("document cache missing initial sidecar"))?;
                        let disk = if saved.has_disk {
                            read_optional(&sidecar_path(&cache, "disk.bin"))?
                        } else {
                            None
                        };
                        let frozen = if saved.has_frozen {
                            read_optional(&sidecar_path(&cache, "frozen.bin"))?
                        } else {
                            None
                        };
                        (initial_bytes, disk, frozen, false)
                    };
                let initial = decode(&initial_bytes)?;
                LiveSession {
                    id: id.clone(),
                    worktree,
                    branch,
                    cache,
                    server: Server::restore(saved.authority, "", Limits::default())
                        .map_err(collab_error)?,
                    peers: BTreeMap::new(),
                    spotlight: None,
                    disk,
                    disk_dirty: needs_sidecar_sync,
                    initial,
                    initial_bytes: std::sync::Arc::new(initial_bytes),
                    dirty: saved.dirty,
                    edited: Instant::now(),
                    frozen,
                    frozen_dirty: needs_sidecar_sync,
                    merge_ready: saved.merge_ready,
                }
            }
            None => {
                migrate_legacy_file(&worktree)?;
                let disk = read_optional(&worktree.join(DESIGN_PATH))?;
                let doc = match &disk {
                    Some(bytes) => decode(bytes)?,
                    None => Document::new("Afterburn"),
                };
                let initial_bytes = match &disk {
                    Some(bytes) => std::sync::Arc::new(bytes.clone()),
                    None => std::sync::Arc::new(encode(&doc)?),
                };
                LiveSession {
                    id: id.clone(),
                    worktree,
                    branch,
                    cache,
                    server: Server::new(doc.clone(), "", Limits::default()),
                    peers: BTreeMap::new(),
                    spotlight: None,
                    dirty: disk.is_none(),
                    disk_dirty: disk.is_some(),
                    disk,
                    initial: doc,
                    initial_bytes,
                    edited: Instant::now(),
                    frozen: None,
                    frozen_dirty: false,
                    merge_ready: false,
                }
            }
        };
        // Conflicts are surfaced by tick/resolve_disk. Opening must still permit inspection of
        // the preserved live document and recovery of an interrupted Sync.
        if s.frozen.is_none() {
            match s.refresh(&[]) {
                Ok(_) => {}
                Err(_) => { /* Keep the cache intact; tick reports the exact error. */ }
            }
        }
        s.persist()?;
        let metadata = s.metadata_active(true);
        self.sessions.insert(id, s);
        Ok(metadata)
    }

    pub fn metadata(&self, session: &str) -> Result<SessionMetadata> {
        Ok(self.get(session)?.metadata())
    }

    pub fn sessions(&self) -> Vec<SessionMetadata> {
        self.sessions.values().map(LiveSession::metadata).collect()
    }

    pub fn document(&self, session: &str) -> Result<Document> {
        Ok(self.get(session)?.server.document().clone())
    }

    #[allow(dead_code)]
    pub fn inspect(&self, session: &str, node: Option<NodeId>, depth: usize) -> Result<Value> {
        self.inspect_mode(session, node, &[], depth, InspectMode::Full)
    }

    pub fn inspect_mode(
        &self,
        session: &str,
        node: Option<NodeId>,
        ids: &[NodeId],
        depth: usize,
        mode: InspectMode,
    ) -> Result<Value> {
        let doc = self.get(session)?.server.document();
        let depth = depth.min(128);
        if !ids.is_empty() {
            let mut nodes = Vec::with_capacity(ids.len());
            for &id in ids {
                if !doc.contains(id) {
                    return Err(Error::new(format!("unknown node {id}")));
                }
                nodes.push(figcraft_engine::inspect::node_json_mode(doc, id, depth, mode));
            }
            return Ok(json!({"nodes": nodes}));
        }
        match node {
            Some(id) if !doc.contains(id) => Err(Error::new(format!("unknown node {id}"))),
            Some(id) => Ok(figcraft_engine::inspect::node_json_mode(doc, id, depth, mode)),
            None => Ok(json!({
                "name": doc.name,
                "pages": doc
                    .pages
                    .iter()
                    .map(|id| figcraft_engine::inspect::node_json_mode(doc, *id, depth, mode))
                    .collect::<Vec<_>>()
            })),
        }
    }

    pub fn find_nodes(&self, session: &str, query: &Value) -> Result<Value> {
        let doc = self.get(session)?.server.document();
        Ok(figcraft_engine::inspect::find_nodes(doc, query))
    }

    pub fn lint(
        &self,
        session: &str,
        root: Option<NodeId>,
        page: Option<NodeId>,
        max_issues: usize,
    ) -> Result<Value> {
        let s = self.get(session)?;
        let doc = s.server.document();
        let target = root
            .or(page)
            .or_else(|| doc.pages.first().copied())
            .ok_or_else(|| Error::new("document has no pages"))?;
        if !doc.contains(target) {
            return Err(Error::new(format!("unknown node {target}")));
        }
        let max_issues = max_issues.clamp(1, 200);
        let mut out = figcraft_engine::cmd::agent_draw::lint_subtree(doc, target, max_issues);
        let existing = out["issues"].as_array().map_or(0, Vec::len);
        let catalog_issues = crate::node_ui_sdk::lint_catalog_conformance(
            doc,
            target,
            &s.worktree,
            existing,
            max_issues,
        );
        if !catalog_issues.is_empty() {
            if let Some(arr) = out["issues"].as_array_mut() {
                arr.extend(catalog_issues);
                out["issueCount"] = json!(arr.len());
            }
        }
        Ok(out)
    }

    pub fn join(&mut self, session: &str, mut hello: Hello) -> Result<(u32, Vec<Outgoing>)> {
        // Node sessions have no owner link or secret. Never retain caller-supplied tokens.
        if !hello.token.is_empty() {
            return Err(Error::new("node sessions do not use tokens"));
        }
        hello.file = session.to_string();
        let s = self
            .sessions
            .get_mut(session)
            .ok_or_else(|| unknown(session))?;
        let (peer, mut outgoing) = s.server.join(hello.clone()).map_err(refused)?;
        // Core Welcome lists peers; also hydrate cursors already present before this join.
        for (id, connected) in &s.peers {
            if *id != peer {
                if let Some(presence) = &connected.presence {
                    outgoing.push(Outgoing::To(
                        peer,
                        ServerMsg::Presence {
                            client_id: *id,
                            presence: presence.clone(),
                        },
                    ));
                }
            }
        }
        s.peers.insert(
            peer,
            Connected {
                hello,
                presence: None,
                ack: None,
            },
        );
        // Connected peers are ephemeral; persist only the monotonic next_client counter in a
        // tiny sidecar instead of cloning and rewriting the full document cache on every join.
        s.persist_next_client(peer.saturating_add(1))?;
        Ok((peer, outgoing))
    }

    pub fn receive(&mut self, session: &str, peer: u32, msg: ClientMsg) -> Result<Vec<Outgoing>> {
        // Cursors and acknowledgements are ephemeral. Do not serialize the document cache
        // (or copy its saved ZIP) for every pointer movement.
        if !matches!(&msg, ClientMsg::Changes { .. }) {
            let s = self
                .sessions
                .get_mut(session)
                .ok_or_else(|| unknown(session))?;
            s.track_presence(peer, &msg);
            return Ok(s.server.receive(peer, msg));
        }
        let mut s = self.get(session)?.clone();
        let before = s.server.seq();
        let outgoing = s.server.receive(peer, msg);
        if s.server.seq() != before {
            s.changed();
        }
        // Persist issued/processed batch ids even for rejections, so reconnect remains correct.
        self.commit(s)?;
        Ok(outgoing)
    }

    pub fn leave(&mut self, session: &str, peer: u32) -> Result<Vec<Outgoing>> {
        let s = self
            .sessions
            .get_mut(session)
            .ok_or_else(|| unknown(session))?;
        s.peers.remove(&peer);
        if s.spotlight == Some(peer) {
            s.spotlight = None;
        }
        Ok(s.server.leave(peer))
    }

    /// Each RPC executes on an isolated engine copy of the latest authority. Use command.batch
    /// for selection/clipboard state across steps. The resulting property diff is one batch.
    pub fn execute(
        &mut self,
        session: &str,
        command: &str,
        params: &Value,
    ) -> Result<(Value, Vec<Outgoing>)> {
        validate_command(command, params, 0)?;
        let mut s = self.get(session)?.clone();
        // Layers an edit generated change only through edit.apply.
        if let Some(reason) = crate::node_edit::locked(s.server.document(), command, params) {
            return Err(Error::new(reason));
        }
        let resolved = resolve_code_params(&s.worktree, command, params, 0)?;
        let author = s.internal_peer()?;
        let mut doc = s.server.document().clone();
        doc.set_client_id(author);
        let mut engine = figcraft_engine::Session::with_document(doc);
        let result = engine.execute(command, &resolved).map_err(collab_error)?;
        let changes =
            figcraft_collab::diff(s.server.replica(), engine.doc().map_err(collab_error)?)
                .map_err(collab_error)?
                .changes;
        let outgoing = s.submit(author, changes)?;
        s.server.leave(author);
        self.commit(s)?;
        Ok((result, outgoing))
    }

    /// A node-authored edit: `edit` runs engine commands on an isolated copy of the latest
    /// authority, and the resulting property diff is one batch, as in [`Self::execute`]. The
    /// commands are the node's own, so they skip the RPC allowlist (`media.add` places an image).
    pub fn edit(
        &mut self,
        session: &str,
        edit: impl FnOnce(&mut figcraft_engine::Session) -> Result<Value>,
    ) -> Result<(Value, Vec<Outgoing>)> {
        let mut s = self.get(session)?.clone();
        let author = s.internal_peer()?;
        let mut doc = s.server.document().clone();
        doc.set_client_id(author);
        let mut engine = figcraft_engine::Session::with_document(doc);
        let result = edit(&mut engine)?;
        let changes =
            figcraft_collab::diff(s.server.replica(), engine.doc().map_err(collab_error)?)
                .map_err(collab_error)?
                .changes;
        let outgoing = s.submit(author, changes)?;
        s.server.leave(author);
        self.commit(s)?;
        Ok((result, outgoing))
    }

    /// Trusted full-document import. Retains IDs, session identity, peers and ordering; clients
    /// receive a normal Changes batch. Do not expose this as a client-authored Changes bypass.
    pub fn replace(&mut self, session: &str, document: Document) -> Result<Vec<Outgoing>> {
        let mut s = self.get(session)?.clone();
        let outgoing = s.apply_document(&document)?;
        self.commit(s)?;
        Ok(outgoing)
    }

    /// Resolve the current disk change against the last observed disk baseline. Unresolved
    /// conflicts leave both disk and live authority untouched, and prevent autosaving.
    pub fn resolve_disk(&mut self, session: &str, picks: &[MergePick]) -> Result<MergeOutcome> {
        let mut s = self.get(session)?.clone();
        s.ensure_active()?;
        if s.frozen.is_some() {
            return Err(Error::new("Sync has frozen disk reloads"));
        }
        let outcome = s.refresh(picks)?;
        if outcome.conflicts.is_empty() {
            self.commit(s)?;
        }
        Ok(outcome)
    }

    /// Persist the live cache and gate FIRST, then write the exact frozen snapshot. Edits keep
    /// flowing through the authority while the gate blocks autosave/reload (including restart).
    /// The caller keeps this gate through Git commit verification; finish also serves abort.
    /// The bytes are Git's frozen blob: the worktree must match it exactly, including ZIP metadata.
    pub fn prepare_sync_bytes(&mut self, session: &str, bytes: &[u8]) -> Result<Vec<Outgoing>> {
        decode(bytes)?;
        let mut s = self.get(session)?.clone();
        s.ensure_active()?;
        if s.frozen.is_some() {
            return Err(Error::new("a Sync is already prepared for this session"));
        }
        if read_optional(&s.worktree.join(DESIGN_PATH))? != s.disk {
            return Err(Error::new(
                "design changed on disk before Sync; resolve_disk and retry",
            ));
        }
        s.frozen = Some(bytes.to_vec());
        s.frozen_dirty = true;
        s.merge_ready = false;
        self.commit(s)?;
        let s = self.get(session)?;
        // If writing fails the durable gate remains, so callers can safely finish/abort it.
        s.write_design(bytes)?;
        Ok(Vec::new())
    }

    /// The immutable prepared blob. Use this for staging, never the mutable worktree file.
    pub fn prepared_bytes(&self, session: &str) -> Result<Vec<u8>> {
        self.get(session)?
            .frozen
            .clone()
            .ok_or_else(|| Error::new("no prepared document snapshot"))
    }

    pub fn finish_sync(&mut self, session: &str) -> Result<Vec<Outgoing>> {
        self.finish_sync_with_picks(session, &[])
    }

    /// Explicit recovery if an outside writer changed the frozen file during a Sync.
    pub fn finish_sync_with_picks(
        &mut self,
        session: &str,
        picks: &[MergePick],
    ) -> Result<Vec<Outgoing>> {
        let mut s = self.get(session)?.clone();
        s.ensure_active()?;
        let Some(frozen) = s.frozen.clone() else {
            return self.save(session);
        };
        let actual = read_optional(&s.worktree.join(DESIGN_PATH))?;
        let mut outgoing = Vec::new();
        // A failed prepare may not have written its frozen snapshot. Preserve that original
        // baseline too; otherwise an abort would mistake old disk for new edits.
        if actual != Some(frozen.clone()) && actual != s.disk {
            let incoming = actual.as_ref().ok_or_else(|| {
                Error::new("design removed during Sync; restore it before finishing")
            })?;
            let outcome = s.merge_document(&decode(&frozen)?, &decode(incoming)?, picks)?;
            require_resolved(&outcome)?;
            outgoing.extend(outcome.outgoing);
        }
        let bytes = encode(s.server.document())?;
        s.write_design(&bytes)?;
        s.disk = Some(bytes);
        s.disk_dirty = true;
        s.frozen = None;
        s.frozen_dirty = true;
        s.merge_ready = false;
        s.dirty = false;
        self.commit(s)?;
        Ok(outgoing)
    }

    /// Git may temporarily leave a binary conflict in map.figcraft. While its gate is held,
    /// merge the explicit committed documents with live edits, never that transient disk file.
    /// `base` is HEAD before Git merge; `incoming` is the resolved committed design merge.
    /// The accepted result becomes the frozen commit target; later live edits remain drift.
    pub fn prepare_merge(
        &mut self,
        session: &str,
        base: &Document,
        incoming: &Document,
        picks: &[MergePick],
    ) -> Result<MergeOutcome> {
        let mut s = self.get(session)?.clone();
        s.ensure_active()?;
        if s.frozen.is_none() {
            return Err(Error::new(
                "prepare_merge requires a prepared save/reload gate",
            ));
        }
        let outcome = s.merge_document(base, incoming, picks)?;
        if !outcome.conflicts.is_empty() {
            s.merge_ready = false;
            self.commit(s)?;
            return Ok(outcome);
        }
        let bytes = encode(s.server.document())?;
        // The original gate is already durable. On a write/cache failure it still protects
        // the old authority, and finish_sync can merge the new disk against its original base.
        s.write_design(&bytes)?;
        s.frozen = Some(bytes);
        s.frozen_dirty = true;
        s.merge_ready = true;
        self.commit(s)?;
        Ok(outcome)
    }

    /// Controlled cancellation after Git restored HEAD. That restore is not an outside edit:
    /// do not merge it against the prepared merge target and thereby undo accepted live work.
    /// The transport must only call this for an explicit abort/cancel, not commit success.
    pub fn abort_prepared(&mut self, session: &str) -> Result<Vec<Outgoing>> {
        let mut s = self.get(session)?.clone();
        s.ensure_active()?;
        if s.frozen.is_none() {
            return Err(Error::new("no prepared save/reload gate to abort"));
        }
        let bytes = encode(s.server.document())?;
        s.write_design(&bytes)?;
        s.disk = Some(bytes);
        s.disk_dirty = true;
        s.frozen = None;
        s.frozen_dirty = true;
        s.merge_ready = false;
        s.dirty = false;
        self.commit(s)?;
        Ok(Vec::new())
    }

    pub fn save(&mut self, session: &str) -> Result<Vec<Outgoing>> {
        let mut s = self.get(session)?.clone();
        s.ensure_active()?;
        if s.frozen.is_some() {
            return Err(Error::new(
                "Sync has frozen saves until commit verification",
            ));
        }
        let outcome = s.refresh(&[])?;
        require_resolved(&outcome)?;
        s.save_live()?;
        self.commit(s)?;
        Ok(outcome.outgoing)
    }

    /// Run regularly (e.g. every 100 ms). Errors/conflicts are session-local: a damaged file or
    /// inactive branch must not prevent another worktree's saves or broadcasts.
    pub fn tick(&mut self) -> Vec<SessionUpdate> {
        let ids: Vec<_> = self.sessions.keys().cloned().collect();
        let mut updates = Vec::new();
        for id in ids {
            let (active, frozen, needs_save, disk_changed) = {
                let Some(s) = self.sessions.get(&id) else {
                    continue;
                };
                let active = s.active();
                let frozen = s.frozen.is_some();
                if !active || frozen {
                    (active, frozen, false, false)
                } else {
                    let needs_save = s.dirty && s.edited.elapsed() >= SAVE_DELAY;
                    let disk_changed = match read_optional(&s.worktree.join(DESIGN_PATH)) {
                        Ok(actual) => actual != s.disk,
                        Err(_) => true,
                    };
                    (active, frozen, needs_save, disk_changed)
                }
            };
            let result = if !active || frozen || (!needs_save && !disk_changed) {
                Ok(Vec::new())
            } else {
                (|| -> Result<Vec<Outgoing>> {
                    let mut s = self.get(&id)?.clone();
                    let old_disk = s.disk.clone();
                    let outcome = s.refresh(&[])?;
                    require_resolved(&outcome)?;
                    let save = s.dirty && s.edited.elapsed() >= SAVE_DELAY;
                    if save {
                        s.save_live()?;
                    }
                    if save || s.disk != old_disk || !outcome.outgoing.is_empty() {
                        self.commit(s)?;
                    }
                    Ok(outcome.outgoing)
                })()
            };
            if let Some(s) = self.sessions.get(&id) {
                let (outgoing, error) = match result {
                    Ok(outgoing) => (outgoing, None),
                    Err(error) => (Vec::new(), Some(error.to_string())),
                };
                updates.push(SessionUpdate {
                    session: id,
                    outgoing,
                    error,
                    metadata: s.metadata_active(active),
                });
            }
        }
        updates
    }

    fn get(&self, id: &str) -> Result<&LiveSession> {
        self.sessions.get(id).ok_or_else(|| unknown(id))
    }

    fn commit(&mut self, mut s: LiveSession) -> Result<()> {
        s.persist()?;
        self.sessions.insert(s.id.clone(), s);
        Ok(())
    }
}

impl LiveSession {
    fn track_presence(&mut self, peer: u32, msg: &ClientMsg) {
        if let Some(connected) = self.peers.get_mut(&peer) {
            match msg {
                ClientMsg::Presence(p) => connected.presence = Some(p.clone()),
                ClientMsg::Ack { seq } => connected.ack = Some(*seq),
                ClientMsg::Signal(signal) => {
                    if let Some(signal) = signal.clone().clean() {
                        if signal.kind == figcraft_collab::Signal::SPOTLIGHT {
                            if signal.on() {
                                self.spotlight = Some(peer);
                            } else if self.spotlight == Some(peer) {
                                self.spotlight = None;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn metadata(&self) -> SessionMetadata {
        self.metadata_active(self.active())
    }

    fn metadata_active(&self, active: bool) -> SessionMetadata {
        SessionMetadata {
            id: self.id.clone(),
            worktree: self.worktree.clone(),
            branch: self.branch.clone(),
            seq: self.server.seq(),
            dirty: self.dirty,
            active,
            sync_prepared: self.frozen.is_some(),
            merge_ready: self.merge_ready,
        }
    }

    fn active(&self) -> bool {
        // Fast path: read `<git_dir>/HEAD` directly instead of spawning `git.exe` on every tick.
        if let Some(branch) = self
            .cache
            .parent()
            .and_then(Path::parent)
            .and_then(read_head_branch)
        {
            return branch == self.branch;
        }
        current_branch(&self.worktree).is_ok_and(|b| b == self.branch)
    }

    fn ensure_active(&self) -> Result<()> {
        if self.active() {
            Ok(())
        } else {
            Err(Error::new(
                "worktree changed branch; open its current branch session before writing",
            ))
        }
    }

    fn changed(&mut self) {
        self.dirty = true;
        self.edited = Instant::now();
    }

    fn persist(&mut self) -> Result<()> {
        if let Some(parent) = self.cache.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let initial_path = sidecar_path(&self.cache, "initial.bin");
        if !initial_path.is_file() {
            atomic_write(&initial_path, &self.initial_bytes)?;
        }
        if self.disk_dirty {
            let disk_path = sidecar_path(&self.cache, "disk.bin");
            match &self.disk {
                Some(bytes) => atomic_write(&disk_path, bytes)?,
                None => {
                    let _ = std::fs::remove_file(&disk_path);
                }
            }
            self.disk_dirty = false;
        }
        if self.frozen_dirty {
            let frozen_path = sidecar_path(&self.cache, "frozen.bin");
            match &self.frozen {
                Some(bytes) => atomic_write(&frozen_path, bytes)?,
                None => {
                    let _ = std::fs::remove_file(&frozen_path);
                }
            }
            self.frozen_dirty = false;
        }
        let saved = Cache {
            version: CACHE_VERSION,
            worktree: self.worktree.clone(),
            branch: self.branch.clone(),
            authority: self.server.state().map_err(collab_error)?,
            disk: None,
            initial: Vec::new(),
            has_disk: self.disk.is_some(),
            dirty: self.dirty,
            frozen: None,
            has_frozen: self.frozen.is_some(),
            merge_ready: self.merge_ready,
        };
        atomic_write(&self.cache, &serde_json::to_vec(&saved)?)
    }

    fn persist_next_client(&self, next: u32) -> Result<()> {
        let path = next_client_path(&self.cache);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let current = read_next_client(&self.cache)?.unwrap_or(0);
        if next <= current {
            return Ok(());
        }
        std::fs::write(&path, next.to_string().as_bytes())?;
        Ok(())
    }

    fn write_design(&self, bytes: &[u8]) -> Result<()> {
        let path = self.worktree.join(DESIGN_PATH);
        self.ensure_active()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        self.ensure_active()?;
        atomic_write(&path, bytes)
    }

    fn save_live(&mut self) -> Result<()> {
        let bytes = encode(self.server.document())?;
        // Refuse to clobber an outside writer that raced with refresh/serialization.
        if read_optional(&self.worktree.join(DESIGN_PATH))? != self.disk {
            return Err(Error::new(
                "design changed on disk during save; retry to merge it",
            ));
        }
        self.write_design(&bytes)?;
        self.disk = Some(bytes);
        self.disk_dirty = true;
        self.dirty = false;
        Ok(())
    }

    fn refresh(&mut self, picks: &[MergePick]) -> Result<MergeOutcome> {
        if self.frozen.is_some() {
            return Ok(empty_outcome());
        }
        self.ensure_active()?;
        let actual = read_optional(&self.worktree.join(DESIGN_PATH))?;
        if actual == self.disk {
            return Ok(empty_outcome());
        }
        let incoming = actual.as_ref().ok_or_else(|| {
            Error::new("design was removed on disk; refusing to overwrite live edits")
        })?;
        let base = match &self.disk {
            Some(bytes) => decode(bytes)?,
            None => self.initial.clone(),
        };
        let incoming_doc = decode(incoming)?;
        let outcome = self.merge_document(&base, &incoming_doc, picks)?;
        if outcome.conflicts.is_empty() {
            self.disk = actual;
            self.disk_dirty = true;
            self.dirty = !figcraft_collab::diff(
                &figcraft_collab::Replica::new(incoming_doc),
                self.server.document(),
            )
            .map_err(collab_error)?
            .changes
            .is_empty();
        }
        Ok(outcome)
    }

    fn merge_document(
        &mut self,
        base: &Document,
        incoming: &Document,
        picks: &[MergePick],
    ) -> Result<MergeOutcome> {
        let plan = merge::plan(base, self.server.document(), incoming).map_err(collab_error)?;
        let mut choices = BTreeMap::new();
        for pick in picks {
            if !plan.conflicts.iter().any(|c| c.key.to_string() == pick.key) {
                return Err(Error::new(format!("unknown merge conflict {}", pick.key)));
            }
            if choices.insert(pick.key.clone(), pick.side).is_some() {
                return Err(Error::new(format!(
                    "duplicate merge resolution {}",
                    pick.key
                )));
            }
        }
        let choose = |key: &merge::Key| choices.get(&key.to_string()).copied();
        let conflicts = plan
            .unresolved(&choose)
            .iter()
            .map(|c| MergeConflict {
                key: c.key.to_string(),
                branch: c.branch.iter().map(|i| plan.branch[*i].clone()).collect(),
                main: c.main.iter().map(|i| plan.main[*i].clone()).collect(),
            })
            .collect::<Vec<_>>();
        if !conflicts.is_empty() {
            return Ok(MergeOutcome {
                outgoing: Vec::new(),
                conflicts,
            });
        }
        let (mut merged, _) = plan
            .merge(self.server.document(), Side::Main, &choose)
            .map_err(collab_error)?;
        figcraft_engine::normalize(&mut merged, self.server.document());
        Ok(MergeOutcome {
            outgoing: self.apply_document(&merged)?,
            conflicts: Vec::new(),
        })
    }

    fn internal_peer(&mut self) -> Result<u32> {
        self.server
            .join(Hello {
                protocol: figcraft_collab::message::PROTOCOL,
                file: self.id.clone(),
                token: String::new(),
                name: "Afterburn node".into(),
                color: "#6677cc".into(),
                client_version: "afterburn-node/1".into(),
                resume: None,
            })
            .map(|(id, _)| id)
            .map_err(refused)
    }

    fn submit(&mut self, author: u32, changes: Vec<Change>) -> Result<Vec<Outgoing>> {
        if changes.is_empty() {
            return Ok(Vec::new());
        }
        let outgoing = self.server.receive(
            author,
            ClientMsg::Changes {
                base_seq: self.server.seq(),
                batch_id: 1,
                changes,
            },
        );
        for out in &outgoing {
            if let Outgoing::To(
                _,
                ServerMsg::Reject { reason, .. } | ServerMsg::Refused { reason },
            ) = out
            {
                return Err(Error::new(reason.clone()));
            }
        }
        self.changed();
        Ok(outgoing)
    }

    fn apply_document(&mut self, document: &Document) -> Result<Vec<Outgoing>> {
        let changes = figcraft_collab::diff(self.server.replica(), document)
            .map_err(collab_error)?
            .changes;
        if changes.is_empty() {
            return Ok(Vec::new());
        }
        // Imported Git IDs may belong to earlier/other authorities. Reserve them as restorable
        // objects on a *candidate* core state, then let Server validate the complete diff as one
        // ordered batch. No remapping (Git merge bases and agent node references stay stable).
        // Restoring preserves the session id, log and sequence. Rehydrate connected peers below.
        let mut state = self.server.state().map_err(collab_error)?;
        for change in &changes {
            match change {
                Change::Create { id, .. } if !self.server.document().contains(*id) => {
                    state.deleted.insert(*id);
                }
                Change::Put { entry, .. } => {
                    state.removed.insert(entry.clone());
                }
                _ => {}
            }
        }
        state.next_client = state
            .next_client
            .max(document.highest_id_space().saturating_add(1));
        let session_id = state.session;
        self.server = Server::restore(state, "", Limits::default()).map_err(collab_error)?;
        for (id, connected) in &self.peers {
            let mut hello = connected.hello.clone();
            hello.resume = Some(Resume {
                session: session_id,
                client_id: *id,
                seq: self.server.seq(),
            });
            let (resumed, _) = self.server.join(hello).map_err(refused)?;
            if resumed != *id {
                return Err(Error::new("could not restore authority peer"));
            }
            if let Some(presence) = &connected.presence {
                self.server
                    .receive(*id, ClientMsg::Presence(presence.clone()));
            }
            if let Some(seq) = connected.ack {
                self.server.receive(*id, ClientMsg::Ack { seq });
            }
        }
        if let Some(peer) = self.spotlight {
            self.server.receive(
                peer,
                ClientMsg::Signal(figcraft_collab::Signal::spotlight(true)),
            );
        }
        let author = self.internal_peer()?;
        let outgoing = self.submit(author, changes)?;
        self.server.leave(author);
        Ok(outgoing)
    }
}

fn empty_outcome() -> MergeOutcome {
    MergeOutcome {
        outgoing: Vec::new(),
        conflicts: Vec::new(),
    }
}
fn unknown(id: &str) -> Error {
    Error::new(format!("unknown document session {id}"))
}
fn collab_error(error: impl std::fmt::Display) -> Error {
    Error::new(error.to_string())
}
fn refused(msg: ServerMsg) -> Error {
    match msg {
        ServerMsg::Refused { reason } => Error::new(reason),
        _ => Error::new("collaboration join refused"),
    }
}
fn encode(doc: &Document) -> Result<Vec<u8>> {
    figcraft_format::save_bytes(doc, None).map_err(collab_error)
}
fn decode(bytes: &[u8]) -> Result<Document> {
    figcraft_format::load_bytes(bytes)
        .map(|(mut doc, _)| {
            crate::node_git::migrate_legacy_keys(&mut doc);
            doc
        })
        .map_err(collab_error)
}

/// A worktree whose map is still at the pre-rename path (`.mindmap/map.figcraft`) and has none at
/// [`DESIGN_PATH`]: write the map there with its plugin keys renamed, then remove the old file
/// (and its folder once empty). Git sees the move; the next commit carries it.
fn migrate_legacy_file(worktree: &Path) -> Result<()> {
    let design = worktree.join(DESIGN_PATH);
    let legacy = worktree.join(crate::node_git::LEGACY_DESIGN_PATH);
    if design.exists() || !legacy.is_file() {
        return Ok(());
    }
    let doc = decode(&std::fs::read(&legacy)?)?;
    if let Some(parent) = design.parent() {
        std::fs::create_dir_all(parent)?;
    }
    atomic_write(&design, &encode(&doc)?)?;
    std::fs::remove_file(&legacy)?;
    if let Some(folder) = legacy.parent() {
        let _ = std::fs::remove_dir(folder);
    }
    Ok(())
}
fn require_resolved(outcome: &MergeOutcome) -> Result<()> {
    if outcome.conflicts.is_empty() {
        Ok(())
    } else {
        Err(Error::new(format!(
            "design merge conflicts: {}",
            serde_json::to_string(&outcome.conflicts)?
        )))
    }
}
fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Staging file + fsync + atomic rename from FigCraft; then fsync the containing directory.
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    figcraft_format::write_file_atomic(path, bytes)?;
    // Windows `FlushFileBuffers` (`sync_all`) requires write access; `File::open` is read-only
    // and fails with ERROR_ACCESS_DENIED (os error 5).
    #[cfg(windows)]
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .sync_all()?;
    #[cfg(not(windows))]
    std::fs::File::open(path)?.sync_all()?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn git(path: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .output()?;
    if !output.status.success() {
        // Git stderr can contain remote URLs; report the operation without credential-bearing output.
        return Err(Error::new(format!(
            "git {} failed in worktree",
            args.first().copied().unwrap_or("command")
        )));
    }
    Ok(String::from_utf8(output.stdout)
        .map_err(collab_error)?
        .trim_end_matches(['\r', '\n'])
        .to_string())
}
fn read_head_branch(git_dir: &Path) -> Option<String> {
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let line = head.trim();
    if let Some(branch) = line.strip_prefix("ref: refs/heads/") {
        if !branch.is_empty() {
            return Some(branch.to_owned());
        }
    } else if line.len() >= 40 && line.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(format!("detached:{line}"));
    }
    None
}

fn current_branch(path: &Path) -> Result<String> {
    match git(path, &["symbolic-ref", "--quiet", "--short", "HEAD"]) {
        Ok(branch) => Ok(branch),
        Err(_) => Ok(format!(
            "detached:{}",
            git(path, &["rev-parse", "--verify", "HEAD"])?
        )),
    }
}
fn next_client_path(cache: &Path) -> PathBuf {
    let mut name = cache.as_os_str().to_os_string();
    name.push(".next_client");
    PathBuf::from(name)
}

fn read_next_client(cache: &Path) -> Result<Option<u32>> {
    match read_optional(&next_client_path(cache))? {
        Some(bytes) => Ok(std::str::from_utf8(&bytes)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())),
        None => Ok(None),
    }
}

fn identity(path: &Path) -> Result<(PathBuf, String, PathBuf)> {
    let path = path.canonicalize()?;
    let dir = if path.is_file() {
        path.parent()
            .ok_or_else(|| Error::new("missing worktree parent"))?
    } else {
        &path
    };
    if let Ok(out) = git(
        dir,
        &[
            "rev-parse",
            "--show-toplevel",
            "--absolute-git-dir",
            "--symbolic-full-name",
            "HEAD",
        ],
    ) {
        let mut lines = out.lines();
        if let (Some(top), Some(git_dir), Some(head_ref)) =
            (lines.next(), lines.next(), lines.next())
        {
            let worktree = PathBuf::from(top).canonicalize()?;
            let branch = if let Some(short) = head_ref.strip_prefix("refs/heads/") {
                short.to_owned()
            } else {
                current_branch(&worktree)?
            };
            return Ok((
                worktree,
                branch,
                PathBuf::from(git_dir).join("afterburn-node"),
            ));
        }
    }
    // Unborn repository (no commits yet): resolve worktree and git-dir without `HEAD`.
    let out = git(dir, &["rev-parse", "--show-toplevel", "--absolute-git-dir"])?;
    let mut lines = out.lines();
    let worktree = PathBuf::from(
        lines
            .next()
            .ok_or_else(|| Error::new("git rev-parse missing worktree"))?,
    )
    .canonicalize()?;
    let git_dir = PathBuf::from(
        lines
            .next()
            .ok_or_else(|| Error::new("git rev-parse missing git dir"))?,
    );
    let branch = current_branch(&worktree)?;
    Ok((worktree, branch, git_dir.join("afterburn-node")))
}

/// FigCraft's own comment feature: threads, the Comment tool and the comments view. Afterburn
/// never exposes it. Remarks are cards on the canvas, and the human's comments reach agents as
/// prompts through `send` ([`crate::comments`]), which shares no code with these commands.
pub fn figcraft_comment_command(command: &str) -> bool {
    command.starts_with("comment.") || matches!(command, "tool.comment" | "view.comments")
}

/// Keep command execution in-memory, including nested batches. File/network/plugin commands
/// belong to other node APIs; an RPC must never let engine file.save bypass this authority.
fn validate_command(command: &str, params: &Value, depth: usize) -> Result<()> {
    if depth > 32 {
        return Err(Error::new("command batch nesting exceeds 32"));
    }
    if command == "command.batch" {
        let commands = params
            .get("commands")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::new("batch requires commands"))?;
        for step in commands {
            let id = step
                .get("command")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::new("batch step requires command"))?;
            validate_command(id, step.get("params").unwrap_or(&Value::Null), depth + 1)?;
        }
        return Ok(());
    }
    if figcraft_comment_command(command) {
        return Err(Error::new(format!(
            "command {command} is disabled in Afterburn: FigCraft comments are off. Answer on the canvas with cards"
        )));
    }
    let family = command.split('.').next().unwrap_or("");
    let allowed = matches!(
        family,
        "node"
            | "tree"
            | "code"
            | "text"
            | "shape"
            | "frame"
            | "page"
            | "select"
            | "object"
            | "layout"
            | "arrange"
            | "style"
            | "variable"
            | "component"
            | "instance"
            | "vector"
            | "section"
            | "boolean"
            | "constraint"
            | "stroke"
            | "fill"
            | "effect"
            | "grid"
            | "guide"
            | "image"
    ) || matches!(
        command,
        "svg.insert"
            | "edit.delete"
            | "edit.duplicate"
            | "edit.copy"
            | "edit.cut"
            | "edit.paste"
            | "edit.copyProperties"
            | "edit.pasteProperties"
            | "edit.pasteHere"
    );
    if !allowed
        || matches!(
            command,
            "image.place" | "variable.import" | "variable.export" | "component.playground"
        )
        || command.ends_with(".export")
        || command.ends_with(".import")
    {
        return Err(Error::new(format!(
            "command {command} is not a node document command"
        )));
    }
    Ok(())
}

/// Resolve `file` (+ optional `lines: [start, end]`) inside `code.create` or `type: "code"`
/// nodes of `tree.create` / `command.batch` by reading directly from `worktree` (sandboxed inside
/// the worktree root so agents never burn tokens copying source code into tool arguments).
fn resolve_code_params(worktree: &Path, command: &str, params: &Value, depth: usize) -> Result<Value> {
    if depth > 32 {
        return Ok(params.clone());
    }
    match command {
        "code.create" => {
            let mut out = params.clone();
            resolve_code_node(worktree, &mut out)?;
            Ok(out)
        }
        "tree.create" => {
            let mut out = params.clone();
            if let Some(nodes) = out.get_mut("nodes").and_then(Value::as_array_mut) {
                resolve_tree_code_nodes(worktree, nodes, 0)?;
            }
            Ok(out)
        }
        "command.batch" => {
            let mut out = params.clone();
            if let Some(steps) = out.get_mut("commands").and_then(Value::as_array_mut) {
                for step in steps {
                    let sub_cmd = step
                        .get("command")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    if matches!(sub_cmd.as_str(), "code.create" | "tree.create" | "command.batch") {
                        let sub_params = step.get("params").cloned().unwrap_or_else(|| json!({}));
                        let resolved = resolve_code_params(worktree, &sub_cmd, &sub_params, depth + 1)?;
                        step["params"] = resolved;
                    }
                }
            }
            Ok(out)
        }
        _ => Ok(params.clone()),
    }
}

fn resolve_tree_code_nodes(worktree: &Path, nodes: &mut [Value], depth: usize) -> Result<()> {
    if depth > 64 {
        return Ok(());
    }
    for node in nodes {
        let is_code = node
            .get("type")
            .and_then(Value::as_str)
            .map(|t| t.eq_ignore_ascii_case("code") || t.eq_ignore_ascii_case("codeblock"))
            .unwrap_or(false);
        if is_code {
            resolve_code_node(worktree, node)?;
        }
        if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
            resolve_tree_code_nodes(worktree, children, depth + 1)?;
        }
    }
    Ok(())
}

fn parse_file_and_lines(file_spec: &str, lines_val: Option<&Value>) -> (String, Option<(usize, usize)>) {
    if let Some(arr) = lines_val.and_then(Value::as_array) {
        if let (Some(a), Some(b)) = (arr.first().and_then(Value::as_u64), arr.get(1).and_then(Value::as_u64)) {
            let start = (a as usize).max(1);
            let end = (b as usize).max(start);
            return (file_spec.to_string(), Some((start, end)));
        }
    }
    // Support `"contracts/Vault.sol:12-40"` shorthand.
    if let Some((path_part, range_part)) = file_spec.rsplit_once(':') {
        if let Some((a, b)) = range_part.split_once('-') {
            if let (Ok(start), Ok(end)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>()) {
                let s = start.max(1);
                let e = end.max(s);
                return (path_part.to_string(), Some((s, e)));
            }
        } else if let Ok(line) = range_part.trim().parse::<usize>() {
            let s = line.max(1);
            return (path_part.to_string(), Some((s, s)));
        }
    }
    (file_spec.to_string(), None)
}

fn resolve_code_node(worktree: &Path, node: &mut Value) -> Result<()> {
    let Some(obj) = node.as_object_mut() else {
        return Ok(());
    };
    let has_code = obj
        .get("code")
        .or_else(|| obj.get("text"))
        .and_then(Value::as_str)
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    if has_code {
        return Ok(());
    }
    let Some(file_raw) = obj.get("file").and_then(Value::as_str).map(str::to_owned) else {
        return Ok(());
    };
    let (rel_path, range) = parse_file_and_lines(&file_raw, obj.get("lines"));
    let candidate = if Path::new(&rel_path).is_absolute() {
        PathBuf::from(&rel_path)
    } else {
        worktree.join(&rel_path)
    };
    let canonical = candidate
        .canonicalize()
        .map_err(|e| Error::new(format!("code block file {rel_path:?}: {e}")))?;
    let root = worktree.canonicalize().unwrap_or_else(|_| worktree.to_path_buf());
    if !canonical.starts_with(&root) {
        return Err(Error::new(format!(
            "code block file {rel_path:?} must be inside the worktree"
        )));
    }
    let meta = std::fs::metadata(&canonical)?;
    if meta.len() > 2 * 1024 * 1024 {
        return Err(Error::new(format!(
            "code block file {rel_path:?} exceeds 2 MiB; pass `lines: [start, end]` or use a smaller file"
        )));
    }
    let contents = std::fs::read_to_string(&canonical)
        .map_err(|e| Error::new(format!("cannot read {rel_path:?} as UTF-8: {e}")))?;
    let all_lines: Vec<&str> = contents.lines().collect();
    let (start_line, end_line) = match range {
        Some((s, e)) => (s.max(1), e.min(all_lines.len()).min(s.saturating_add(249))),
        None => (1, all_lines.len().min(200)),
    };
    if all_lines.is_empty() || start_line > all_lines.len() {
        return Err(Error::new(format!(
            "code block file {rel_path:?} has {} lines (requested start {start_line})",
            all_lines.len()
        )));
    }
    let snippet = all_lines[(start_line - 1)..end_line].join("\n");
    obj.insert("code".into(), json!(snippet));
    if !obj.contains_key("startLine") {
        obj.insert("startLine".into(), json!(start_line));
    }
    if !obj.contains_key("title") {
        obj.insert("title".into(), json!(format!("{rel_path}:{start_line}-{end_line}")));
    }
    Ok(())
}

fn sidecar_path(cache: &Path, suffix: &str) -> PathBuf {
    let mut path = cache.as_os_str().to_os_string();
    path.push(".");
    path.push(suffix);
    PathBuf::from(path)
}

/// Render layers (or a page, or a `[x, y, w, h]` region) of a copy of the live design.
/// Nothing is written to disk and no session is edited.
/// Supports `max_size` clamping, `rect` region crop, and `png | jpg | webp` encoding.
pub fn render(
    doc: Document,
    ids: &[u64],
    page: Option<u64>,
    scale: f64,
    max_size: Option<u32>,
    rect: Option<[f64; 4]>,
    format: Option<&str>,
) -> Result<Value> {
    let target_page = match page {
        Some(p) => {
            let pid = NodeId(p);
            if !doc.contains(pid) {
                return Err(Error::new(format!("unknown page {p}")));
            }
            pid
        }
        None => doc
            .pages
            .first()
            .copied()
            .ok_or_else(|| Error::new("document has no pages"))?,
    };
    let export_format = match format.unwrap_or("png").trim().to_ascii_lowercase().as_str() {
        "png" => ExportFormat::Png,
        "jpg" | "jpeg" => ExportFormat::Jpg,
        "webp" => ExportFormat::Webp,
        other => {
            return Err(Error::new(format!(
                "unsupported render format {other:?}; use png, jpg or webp"
            )));
        }
    };
    let requested_scale = if scale.is_finite() {
        scale.clamp(0.05, 4.0)
    } else {
        1.0
    };
    let node_ids: Vec<NodeId> = ids.iter().copied().map(NodeId).collect();
    for &id in &node_ids {
        if !doc.contains(id) {
            return Err(Error::new(format!("unknown node {id}")));
        }
    }

    let area = if let Some([x, y, w, h]) = rect {
        if ![x, y, w, h].iter().all(|v| v.is_finite()) || w <= 0.0 || h <= 0.0 {
            return Err(Error::new("`rect` must be [x, y, w, h] with positive finite w, h"));
        }
        figcraft_geom::Rect::new(x, y, x + w, y + h)
    } else if !node_ids.is_empty() {
        node_ids
            .iter()
            .filter_map(|id| figcraft_render::raster_bounds(&doc, *id).or_else(|| doc.world_bounds(*id)))
            .reduce(|a, b| a.union(b))
            .ok_or_else(|| Error::new("selected layers have no renderable bounds"))?
    } else {
        let children = doc
            .node(target_page)
            .map(|p| p.children.clone())
            .unwrap_or_default();
        children
            .iter()
            .filter_map(|id| figcraft_render::raster_bounds(&doc, *id).or_else(|| doc.world_bounds(*id)))
            .reduce(|a, b| a.union(b))
            .ok_or_else(|| Error::new("page has no renderable layers"))?
    };

    let mut used_scale = requested_scale;
    if let Some(max_side) = max_size.filter(|&m| m > 0) {
        let longest = area.width().max(area.height()).max(1.0);
        let max_scale = f64::from(max_side) / longest;
        if max_scale.is_finite() && max_scale > 0.0 {
            used_scale = used_scale.min(max_scale).max(0.05);
        }
    }

    let pix = if node_ids.is_empty() {
        let width = (area.width() * used_scale - 1e-6).ceil().clamp(1.0, 16_384.0) as u32;
        let height = (area.height() * used_scale - 1e-6).ceil().clamp(1.0, 16_384.0) as u32;
        let view = figcraft_render::View {
            origin: (area.x0, area.y0),
            scale: used_scale,
            width,
            height,
        };
        figcraft_render::render_view(
            &doc,
            target_page,
            &view,
            &figcraft_render::Options::default(),
        )
        .ok_or_else(|| Error::new("render failed (empty or too large)"))?
    } else {
        figcraft_render::render_area(&doc, &node_ids, area, used_scale)
            .ok_or_else(|| Error::new("render failed (empty or too large)"))?
    };

    let bytes = figcraft_render::encode_export(&pix, export_format, doc.color_profile)
        .map_err(Error::new)?;
    Ok(json!({
        "format": export_format.ext(),
        "width": pix.width(),
        "height": pix.height(),
        "scale": (used_scale * 1000.0).round() / 1000.0,
        "data": base64::engine::general_purpose::STANDARD.encode(&bytes),
    }))
}

#[cfg(test)]
#[path = "node_documents/tests.rs"]
mod tests;
