//! Destination end of a cross-fleet room post (gen3 `fleetd/roomrelay.py` + `fleetd/relayjournal.py`):
//! this resident drains its fab outbox (`room.pull` / `room.ack`) and writes each post itself as the
//! `room-relay` VERIFY subsystem signed by the resident's machine key, carrying the sender fabd
//! authenticated in the signed `foreign` field (no `origin`, `dm`, or `next`).
//!
//! Each pulled post is durably committed to `<state_root>/relay-journal.json` (fsynced atomic replace
//! under the chat store's lock family, keyed by `(domain_id, project, consumer)`) BEFORE any room
//! append. A lost ack is retried from the journal without writing a duplicate; a revoked/absent pull
//! finalizes only an already-written row and never starts a new write; an `EXPIRED` final ack stays
//! `UNKNOWN`, never dropped.

use crate::address::broadcast_token;
use crate::duty::ChatDuty;
use crate::error::ChatError;
use crate::post::keyed_id;
pub use crate::relay_wire::{call_fabd, FabCall, Transport};
use crate::store::{slug, ChatStore, DM_PREFIX};
use crate::types::ChatRow;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::duty::{Call, Refusal};
use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, ReplaceOptions};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Subsystem label a relayed row is written under (gen3 `roomrelay.SENDER`); VERIFY class.
pub const SENDER: &str = "room-relay";
/// Relay settings file under the state root (gen3 `roomrelay.SETTINGS_FILE`).
pub const SETTINGS_FILE: &str = "relay.json";
const JOURNAL_FILE: &str = "relay-journal.json";
const JOURNAL_LOCK: &str = "relay-journal";
const DEFAULT_POLL_S: u64 = 10;
const DEFAULT_TIMEOUT_S: u64 = 20;
const DEFAULT_WAKE_MAX: usize = 3;
const WHY_MAX: usize = 200;
const PENDING: &str = "PENDING";
const UNKNOWN: &str = "UNKNOWN";

/// Relay settings read from `<state_root>/relay.json` (gen3 `roomrelay.settings`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelaySettings {
    pub client_root: Option<String>,
    pub project: Option<String>,
    pub poll_s: u64,
    pub timeout_s: u64,
    pub wake_max: usize,
}

fn read_json_opt(path: &Path, bad: impl FnOnce(serde_json::Error) -> ChatError) -> Result<Option<Value>, ChatError> {
    match read_regular(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(bad),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ChatError::Io(e)),
    }
}

fn field_or_null(v: &Value, k: &str) -> Value { v.get(k).cloned().unwrap_or(Value::Null) }

/// Read `<root>/relay.json`: absent is all defaults; unknown keys fail with `InvalidInput`.
pub fn settings_of(root: &Path) -> Result<RelaySettings, ChatError> {
    let doc = read_json_opt(&root.join(SETTINGS_FILE), |e| ChatError::InvalidInput(format!("{SETTINGS_FILE}: {e}")))?
        .unwrap_or_else(|| Value::Object(Default::default()));
    let obj = doc.as_object().ok_or_else(|| ChatError::InvalidInput(format!("{SETTINGS_FILE}: not a JSON object")))?;
    const KNOWN: [&str; 5] = ["client_root", "project", "poll_s", "timeout_s", "wake_max"];
    if let Some(unknown) = obj.keys().filter(|k| !KNOWN.contains(&k.as_str())).min() {
        return Err(ChatError::InvalidInput(format!("{SETTINGS_FILE}: unknown setting {unknown}")));
    }
    let text = |k: &str| match obj.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
        Some(_) => Err(ChatError::InvalidInput(format!("{SETTINGS_FILE}: {k} must be a string"))),
    };
    let num = |k: &str, def: u64| match obj.get(k) {
        None | Some(Value::Null) => Ok(def),
        Some(v) => v.as_u64().ok_or_else(|| ChatError::InvalidInput(format!("{SETTINGS_FILE}: {k} must be a non-negative integer"))),
    };
    Ok(RelaySettings {
        client_root: text("client_root")?,
        project: text("project")?,
        poll_s: num("poll_s", DEFAULT_POLL_S)?,
        timeout_s: num("timeout_s", DEFAULT_TIMEOUT_S)?,
        wake_max: usize::try_from(num("wake_max", DEFAULT_WAKE_MAX as u64)?).unwrap_or(usize::MAX),
    })
}

/// This fleet's own fab binding from `<client_root>/fabd-client.json` only (gen3 `_binding`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Binding {
    pub socket: Option<PathBuf>,
    pub identity: Option<PathBuf>,
    pub gateway: Option<Value>,
    pub project: Option<String>,
    pub repo: Option<String>,
}

/// Load `<client_root>/fabd-client.json`: a gateway door, or a socket with a proved identity.
pub fn binding(client_root: &str) -> Result<Binding, ChatError> {
    let root = PathBuf::from(expand_tilde(client_root));
    let doc = read_json_opt(&root.join("fabd-client.json"), |e| ChatError::InvalidInput(format!("fabd-client.json: {e}")))?
        .ok_or_else(|| unsupported_door(client_root))?;
    let text = |k: &str| doc.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    if let Some(gateway) = doc.get("gateway").filter(|g| g.is_object()) {
        let mut door = gateway.clone();
        for name in ["identity", "known_hosts"] {
            if let Some(rel) = door.get(name).and_then(Value::as_str) { door[name] = json!(root.join(rel)); }
        }
        return Ok(Binding { gateway: Some(door), project: text("project"), repo: text("repo"), ..Default::default() });
    }
    match (text("socket"), text("identity")) {
        (Some(socket), Some(identity)) => Ok(Binding {
            socket: Some(PathBuf::from(expand_tilde(&socket))),
            identity: Some(root.join(identity)),
            project: text("project"),
            repo: text("repo"),
            ..Default::default()
        }),
        _ => Err(unsupported_door(client_root)),
    }
}

fn unsupported_door(client_root: &str) -> ChatError {
    ChatError::InvalidInput(format!("{client_root}/fabd-client.json binds no gateway or proved socket"))
}

fn expand_tilde(raw: &str) -> String {
    raw.strip_prefix("~/").and_then(|rest| std::env::var("HOME").ok().map(|h| format!("{h}/{rest}"))).unwrap_or_else(|| raw.to_string())
}

/// Whether a relayed post must wake nobody (gen3 `quiet`): a broadcast, or > `wake_max` distinct mentions.
pub fn quiet(text: &str, wake_max: usize) -> bool { broadcast_token(text) || mention_tokens(text) > wake_max }

fn mention_tokens(text: &str) -> usize {
    let cs: Vec<char> = text.chars().collect();
    let (mut seen, mut i) = (BTreeSet::new(), 0);
    while i < cs.len() {
        let edge = i == 0 || !(cs[i - 1].is_alphanumeric() || matches!(cs[i - 1], '_' | '@'));
        if cs[i] == '@' && edge && cs.get(i + 1).is_some_and(char::is_ascii_alphanumeric) {
            let mut j = i + 1;
            while j < cs.len() && (cs[j].is_ascii_alphanumeric() || matches!(cs[j], '.' | '_' | '-')) { j += 1; }
            seen.insert(cs[i + 1..j].iter().collect::<String>());
            i = j;
        } else {
            i += 1;
        }
    }
    seen.len()
}

/// Signed `foreign` payload for a relayed post (gen3 `foreign_of`).
pub fn foreign_of(one: &Value, domain_id: &str) -> Value {
    let sender = field_or_null(one, "sender");
    json!({
        "fleet": field_or_null(&sender, "fleet"), "name": field_or_null(&sender, "name"), "principal": field_or_null(&sender, "principal"),
        "op": field_or_null(one, "op"), "grant": field_or_null(one, "grant"),
        "fab": domain_id, "payload_hash": field_or_null(one, "payload_hash"),
    })
}

/// Write one pulled post as a signed `room-relay` row, or return a drop reason (gen3 `write`).
pub fn write(
    store: &ChatStore,
    one: &Value,
    domain_id: &str,
    wake_max: usize,
    wake: Option<&crate::wait::WakePlane>,
) -> Result<(Option<ChatRow>, Option<&'static str>), ChatError> {
    let Some(room) = one.get("room").and_then(Value::as_str).filter(|r| slug(r) == *r && !r.starts_with(DM_PREFIX)) else {
        return Ok((None, Some("not a room")));
    };
    if !store.room_path(room).exists() { return Ok((None, Some("room absent"))); }
    let Some(text) = one.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) else {
        return Ok((None, Some("no text")));
    };
    let seed = crate::machinekey::ensure(&store.global_dir)?;
    let mut row = ChatRow::new(crate::store::now_ts(), SENDER, text);
    row.id = Some(keyed_id(SENDER, &op_of(one)?));
    row.foreign = Some(foreign_of(one, domain_id));
    if quiet(text, wake_max) { row.extra.insert("ambient".into(), json!(true)); }
    crate::store::sign_row(&mut row, &seed)?;

    let lock = store.room_lock(room)?;
    if let Some(prior) = row
        .id
        .as_deref()
        .map(|id| crate::span_index::find_last_by_id(store, room, id))
        .transpose()?
        .flatten()
    {
        if !same_payload(&prior, &row) {
            return Err(ChatError::KeyReused(format!(
                "chat.post: operation key for row {} was already used with other words; nothing was written",
                row.id.as_deref().unwrap_or_default()
            )));
        }
        open_no_follow(&store.room_path(room), OpenOptions::new().write(true), false)?.sync_data()?;
        return Ok((Some(prior), None));
    }
    store.append_row_locked(room, &mut row, true)?;
    drop(lock);
    if let Some(plane) = wake { plane.notify_room(room); }
    crate::rotate::queue(store, room);
    Ok((Some(row), None))
}

const KEYED_FIELDS: [&str; 10] = ["from", "text", "dm", "ambient", "next", "origin", "foreign", "tagged", "closes", "meld_marker"];
fn same_payload(a: &ChatRow, b: &ChatRow) -> bool {
    let (va, vb) = (serde_json::to_value(a).unwrap_or(Value::Null), serde_json::to_value(b).unwrap_or(Value::Null));
    KEYED_FIELDS.iter().all(|f| field_or_null(&va, f) == field_or_null(&vb, f))
}

/// Exact already-written row for `one`, or `None` (gen3 `written`): only derived `ambient` may differ.
pub fn written(store: &ChatStore, one: &Value, domain_id: &str) -> Result<Option<ChatRow>, ChatError> {
    let Some(room) = one.get("room").and_then(Value::as_str).filter(|r| slug(r) == *r) else { return Ok(None); };
    let wanted = keyed_id(SENDER, &op_of(one)?);
    let Some(row) = crate::span_index::find_last_by_id(store, room, &wanted)? else { return Ok(None); };
    let v = serde_json::to_value(&row).unwrap_or(Value::Null);
    let exact = field_or_null(&v, "from") == json!(SENDER)
        && field_or_null(&v, "text") == field_or_null(one, "text")
        && field_or_null(&v, "foreign") == foreign_of(one, domain_id)
        && ["dm", "origin", "next"].iter().all(|f| field_or_null(&v, f).is_null());
    Ok(exact.then_some(row))
}

fn op_of(one: &Value) -> Result<String, ChatError> {
    one.get("op").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
        .ok_or_else(|| ChatError::InvalidInput("room.pull post without its operation id".into()))
}

/// One drain: pull, journal-before-append, write, ack (gen3 `roomrelay.drain`).
pub fn drain(
    store: &ChatStore,
    root: &Path,
    wake: Option<&crate::wait::WakePlane>,
    call: &FabCall<'_>,
) -> Result<Value, ChatError> {
    let conf = settings_of(root)?;
    let Some(client_root) = conf.client_root.as_deref() else {
        return Ok(json!({"drained": false, "why": format!("no client_root in {SETTINGS_FILE}")}));
    };
    let binding = binding(client_root)?;
    let (project, timeout) = (conf.project.clone().or_else(|| binding.project.clone()), Duration::from_secs(conf.timeout_s));
    let (mut pulled, mut written_n, mut dropped, mut acked, mut errors, mut more) = (0usize, 0usize, 0usize, 0usize, Vec::new(), true);
    let mut record_err = |op: &str, why: &str| errors.push(json!({"op": op, "why": truncate(why)}));
    while more {
        let got = call(&binding, &json!({"op": "room.pull", "project": project}), timeout)
            .map_err(|e| ChatError::UnknownStorage(truncate(&e.to_string())))?;
        let posts: Vec<Value> = got.get("posts").and_then(Value::as_array).cloned().unwrap_or_default();
        more = got.get("more").is_some_and(|v| crate::render::truthy(Some(v)));
        pulled += posts.len();
        let mut journal = Journal::open(store, &got)?;
        let (domain, ack_project) = (got.get("domain_id").and_then(Value::as_str).unwrap_or_default(), field_or_null(&got, "project"));
        let active: BTreeSet<String> = posts.iter().map(op_of).collect::<Result<_, _>>()?;
        let mut blocked = BTreeSet::new();
        for one in &posts {
            let op = op_of(one)?;
            match journal.add(one) {
                Ok(()) => {}
                Err(e @ ChatError::InvalidInput(_)) => { blocked.insert(op.clone()); record_err(&op, &e.to_string()); more = false; }
                Err(e) => return Err(e),
            }
        }
        for one in journal.pending()? {
            let op = op_of(&one)?;
            if blocked.contains(&op) { continue; }
            let (row, drop) = if active.contains(&op) {
                match write(store, &one, domain, conf.wake_max, wake) {
                    Ok(pair) => pair,
                    Err(e @ ChatError::KeyReused(_)) => match written(store, &one, domain)? {
                        Some(row) => (Some(row), None),
                        None => { record_err(&op, &e.to_string()); more = false; continue; }
                    },
                    Err(e) => return Err(e),
                }
            } else {
                match written(store, &one, domain)? {
                    Some(row) => (Some(row), None),
                    None => { journal.unknown(&op)?; record_err(&op, "outcome unconfirmed; no new room write"); continue; }
                }
            };
            let mut ack = json!({"op": "room.ack", "project": ack_project, "post": op, "payload_hash": field_or_null(&one, "payload_hash")});
            match &row {
                Some(r) => { ack["row_id"] = json!(r.id); written_n += 1; }
                None => { ack["drop"] = json!(drop); dropped += 1; }
            }
            match call(&binding, &ack, timeout) {
                Ok(_) => { journal.forget(&op)?; acked += 1; }
                Err(e) => {
                    if matches!(&e, Transport::Refused { code, .. } if code == "EXPIRED") { journal.unknown(&op)?; }
                    record_err(&op, &e.to_string());
                    more = false;
                }
            }
        }
        if posts.is_empty() { break; }
    }
    Ok(json!({"drained": true, "pulled": pulled, "written": written_n, "dropped": dropped, "acked": acked, "errors": errors}))
}

pub(crate) fn truncate(text: &str) -> String { text.chars().take(WHY_MAX).collect() }

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Delivery { scope: String, op: String, body: Value, state: String }

/// Destination-owned retry journal (gen3 `fleetd/relayjournal.py`).
pub struct Journal<'a> { store: &'a ChatStore, path: PathBuf, scope: String }

impl<'a> Journal<'a> {
    pub fn open(store: &'a ChatStore, reply: &Value) -> Result<Journal<'a>, ChatError> {
        let field = |f: &str| reply.get(f).and_then(Value::as_str).filter(|s| !s.is_empty());
        let (Some(domain), Some(project), Some(consumer)) = (field("domain_id"), field("project"), field("consumer")) else {
            return Err(ChatError::InvalidInput("room.pull omitted authenticated journal scope".into()));
        };
        let digest = sha256_hex(serde_json::to_string(&json!([domain, project, consumer]))?.as_bytes());
        Ok(Journal { store, path: store.global_dir.join(JOURNAL_FILE), scope: digest })
    }

    pub fn add(&mut self, one: &Value) -> Result<(), ChatError> {
        let (op, body) = (op_of(one)?, canonical(one));
        self.under_lock(|rows| {
            match rows.iter_mut().find(|d| d.scope == self.scope && d.op == op) {
                Some(held) if canonical(&held.body) != body => {
                    return Err(ChatError::InvalidInput("relay delivery changed under its operation id".into()));
                }
                Some(held) => held.state = PENDING.into(),
                None => rows.push(Delivery { scope: self.scope.clone(), op, body: one.clone(), state: PENDING.into() }),
            }
            Ok(())
        })
    }

    pub fn pending(&self) -> Result<Vec<Value>, ChatError> {
        Ok(load(&self.path)?.into_iter().filter(|d| d.scope == self.scope && d.state == PENDING).map(|d| d.body).collect())
    }

    pub fn forget(&mut self, op: &str) -> Result<(), ChatError> {
        self.under_lock(|rows| { rows.retain(|d| !(d.scope == self.scope && d.op == op)); Ok(()) })
    }

    pub fn unknown(&mut self, op: &str) -> Result<(), ChatError> {
        self.under_lock(|rows| {
            for d in rows.iter_mut().filter(|d| d.state == PENDING && d.op == op) { d.state = UNKNOWN.into(); }
            Ok(())
        })
    }

    fn under_lock(&self, change: impl FnOnce(&mut Vec<Delivery>) -> Result<(), ChatError>) -> Result<(), ChatError> {
        let _lock = self.store.named_lock(JOURNAL_LOCK)?;
        let mut rows = load(&self.path)?;
        change(&mut rows)?;
        if let Some(parent) = self.path.parent() { std::fs::create_dir_all(parent)?; }
        let bytes = serde_json::to_vec(&json!({"deliveries": rows}))?;
        replace_atomic(&self.path, &bytes, ReplaceOptions { mode: 0o600 })
            .map_err(|e| ChatError::UnknownStorage(format!("relay journal: {e}")))
    }
}

fn load(path: &Path) -> Result<Vec<Delivery>, ChatError> {
    let Some(doc) = read_json_opt(path, |e| ChatError::UnknownStorage(format!("relay journal is unreadable: {e}")))? else {
        return Ok(Vec::new());
    };
    serde_json::from_value(doc.get("deliveries").cloned().unwrap_or_else(|| json!([])))
        .map_err(|e| ChatError::UnknownStorage(format!("relay journal is not a delivery record: {e}")))
}

fn canonical(one: &Value) -> String { serde_json::to_string(&crate::store::canonicalize_value(one)).unwrap_or_default() }

impl ChatDuty {
    /// `room.relay` (gen3 `roomrelay.build`): one drain now, for a holder of `seats.manage`.
    pub(crate) fn op_room_relay(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if !crate::duty_ops::caller_has_capability(call, "seats.manage") {
            return Err(Refusal::with("capability_not_held", "room.relay needs seats.manage"));
        }
        drain(&self.store, &self.root, Some(&self.wake), &call_fabd).map_err(relay_unavailable)
    }
}

fn relay_unavailable(e: ChatError) -> Refusal {
    let class = match &e {
        ChatError::InvalidInput(_) | ChatError::Json(_) => "ValueError",
        ChatError::Io(_) => "OSError",
        ChatError::BadKey(_) | ChatError::SigningRequired(_) => "BadKey",
        _ => "Error",
    };
    Refusal::with("relay_unavailable", format!("{class}: {}", truncate(&e.to_string())))
}
