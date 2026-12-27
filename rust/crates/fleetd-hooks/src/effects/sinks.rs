
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use fleetd_infra::fs::{read_no_follow, replace_atomic, replace_unsynced, LockGuard, ReplaceOptions};
use fleetd_infra::json;
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{
    ensure_parent, io_err, with_suffix, Applied, EffectsConfig, Receipt, Sink, SinkError,
    ValidatedEffect,
};

// ---------------------------------------------------------------------------
// Persisted state records (all carry flattened `extra` for unknown-field parity)
// ---------------------------------------------------------------------------

/// The sensor staging record's shipped byte cap: 4 MiB holds months of admitted readings at the live rate, and no
/// reader folds the file — it is the record a sensor is reviewed on.
const SENSOR_LOG_DEFAULT_MAX_BYTES: u64 = 4 << 20;
/// The fewest whole lines a sensor-log trim keeps.
const SENSOR_LOG_MIN_LINES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeatJoinRecord {
    pub seat: String,
    pub session: String,
    pub joined_at: String,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionBindingRecord {
    pub seat: String,
    pub session: String,
    pub bound_at: String,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CounterFileRecord {
    #[serde(default)]
    pub counters: BTreeMap<String, i64>,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScopeNoteEntry {
    pub agent: Option<String>,
    pub steer: String,
    pub marked_at: String,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScopeNotesRecord {
    #[serde(default)]
    pub entries: Vec<ScopeNoteEntry>,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HubcostPendingRecord {
    pub tool_use_id: String,
    pub keys: Value,
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub root: Option<String>,
    pub bg: bool,
    pub recorded_at: String,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct ReceiptLedgerRow {
    receipt: String,
    op: String,
    at: String,
    #[serde(default, flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionStateKey {
    pub rule: String,
    pub session: String,
    pub agent: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionStateSnapshot {
    pub version: i64,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SessionStateRecord {
    #[serde(default)]
    version: i64,
    #[serde(default)]
    state: Value,
}

#[derive(Debug, Clone)]
struct SessionStateEntry {
    version: i64,
    value: Value,
    bytes: usize,
    calls: VecDeque<String>,
}

struct SessionStateInner {
    entries: HashMap<SessionStateKey, SessionStateEntry>,
    order: VecDeque<SessionStateKey>,
    total_bytes: usize,
}

impl SessionStateInner {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
        }
    }

    fn touch(&mut self, key: &SessionStateKey) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
    }

    fn evict(&mut self, keep: &SessionStateKey, max_sessions: usize, max_total_bytes: usize) {
        while self.entries.len() > max_sessions || self.total_bytes > max_total_bytes {
            let Some(oldest) = self.order.front().cloned() else {
                break;
            };
            let victim = if &oldest == keep {
                if self.entries.len() <= 1 {
                    break;
                }
                match self.order.get(1).cloned() {
                    Some(k) => {
                        self.order.remove(1);
                        k
                    }
                    None => break,
                }
            } else {
                self.order.pop_front().expect("front exists")
            };
            if let Some(removed) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }
    }
}

/// Real production effect sink carrying out all declared effect ops under `LockGuard` + atomic writes.
pub struct FleetEffectSink {
    state_root: PathBuf,
    config: EffectsConfig,
    session_state: Mutex<SessionStateInner>,
    /// The chat duty's boundary, which spends a delivery pass's cursor moves (`crate::chatdelivery`).
    chat: Option<crate::chatdelivery::ChatSeam>,
    /// SessionStart's join and boundary (`crate::sessionstart`): the front's seam, and the global dir and settings the
    /// boundary's records are named under.
    session_start: Option<SessionStartSink>,
    /// The global dir the interrupt notes live under (`<global>/.state/interrupt-notes`, duty 2's file), which the hooks
    /// state root is not.
    notes_root: Option<PathBuf>,
    /// Live settings view for runtime settings (`hub_cost.call_file_age_s`) when wired by the chain host.
    live_settings: Option<Arc<crate::facts::LiveSettings>>,
}

struct SessionStartSink {
    seam: Option<crate::sessionstart::SessionStartSeams>,
    global_dir: PathBuf,
    settings: BTreeMap<String, Value>,
    daemon_home: Option<String>,
}

/// A session's counters file. A free function, so the state census sees the counter ops write what the refocus fact reads.
fn session_counters_path(state_root: &Path, session: &str) -> PathBuf {
    state_root
        .join(".state")
        .join("counters")
        .join(format!("{}.json", safe_segment(session)))
}

impl FleetEffectSink {
    pub fn new(state_root: impl Into<PathBuf>, config: EffectsConfig) -> Self {
        Self {
            state_root: state_root.into(),
            config,
            session_state: Mutex::new(SessionStateInner::new()),
            chat: None,
            session_start: None,
            notes_root: None,
            live_settings: None,
        }
    }

    /// Bind the chain host's live settings view so settle honors runtime `hub_cost.call_file_age_s` updates.
    pub(crate) fn with_live_settings(mut self, live_settings: Arc<crate::facts::LiveSettings>) -> Self {
        self.live_settings = Some(live_settings);
        self
    }

    fn hubcost_call_file_age_s(&self) -> f64 {
        if let Some(live) = self.live_settings.as_ref() {
            return crate::hubcost::call_file_age_s(&live.current());
        }
        if let Some(ss) = self.session_start.as_ref() {
            return crate::hubcost::call_file_age_s(&ss.settings);
        }
        crate::hubcost::CALL_FILE_AGE_S
    }

    /// Settle SessionStart's writes: the join through `seam` (none: a `sessionstart_join` effect fails, and nothing is
    /// joined), the boundary's records under `global_dir` as `settings` name them.
    /// Bind the global dir `consume_note` claims interrupt notes under.
    pub fn with_notes_root(mut self, global_dir: &Path) -> Self {
        self.notes_root = Some(global_dir.to_path_buf());
        self
    }

    pub fn with_session_start(
        mut self,
        seam: Option<crate::sessionstart::SessionStartSeams>,
        global_dir: &Path,
        settings: &BTreeMap<String, Value>,
        daemon_home: Option<&str>,
    ) -> Self {
        self.session_start = Some(SessionStartSink {
            seam,
            global_dir: global_dir.to_path_buf(),
            settings: settings.clone(),
            daemon_home: daemon_home.map(str::to_owned),
        });
        self
    }

    fn apply_sessionstart_join(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let seam = self
            .session_start
            .as_ref()
            .and_then(|s| s.seam.as_ref())
            .ok_or_else(|| SinkError::Conflict("sessionstart_join: no SessionStart seam is wired".into()))?;
        crate::sessionstart::settle_join(seam, &effect.args).map_err(SinkError::Conflict)
    }

    fn apply_sessionstart_boundary(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let at = self
            .session_start
            .as_ref()
            .ok_or_else(|| SinkError::Conflict("sessionstart_boundary: no global dir is wired".into()))?;
        let chat_dir = at.seam.as_ref().map(|s| s.0.chat_dir());
        let resume_receipt_global = at.seam.as_ref().and_then(|s| s.0.resume_receipt_global());
        crate::sessionstart::settle_boundary(
            &at.global_dir,
            &at.settings,
            at.daemon_home.as_deref(),
            chat_dir.as_deref(),
            resume_receipt_global,
            &effect.args,
        ).map_err(SinkError::Conflict)
    }

    /// Spend chat delivery moves through `chat` (none: a `chat_delivery_spend` effect fails, and its rows stay owed).
    pub fn with_chat(mut self, chat: Option<crate::chatdelivery::ChatSeam>) -> Self {
        self.chat = chat;
        self
    }

    pub fn state_root(&self) -> &Path {
        &self.state_root
    }

    /// Read current bounded in-memory per-session state for `(rule, session, agent)`.
    pub fn read_session_state(&self, key: &SessionStateKey) -> SessionStateSnapshot {
        let mut guard = self.session_state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.entries.get(key).cloned() {
            guard.touch(key);
            SessionStateSnapshot {
                version: entry.version,
                value: entry.value,
            }
        } else {
            SessionStateSnapshot {
                version: 0,
                value: Value::Null,
            }
        }
    }

    /// Read a session's counter value (`0` if absent).
    pub fn read_counter(&self, session: &str, counter: &str) -> Result<i64, String> {
        let path = session_counters_path(&self.state_root, session);
        let bytes = match fleetd_infra::fs::read_regular(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(io_err(err)),
        };
        let rec: CounterFileRecord = json::decode(&bytes).map_err(io_err)?;
        Ok(rec.counters.get(counter).copied().unwrap_or(0))
    }

    fn receipts_path(&self) -> PathBuf {
        self.state_root.join(".state").join("effect-receipts.jsonl")
    }

    fn receipts_lock(&self) -> PathBuf {
        with_suffix(&self.receipts_path(), ".lock")
    }

    fn has_receipt(&self, key: &str) -> Result<bool, SinkError> {
        let path = self.receipts_path();
        let bytes = match fleetd_infra::fs::read_regular(&path) {
            Ok(b) => b,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(SinkError::Transient(io_err(err))),
        };
        for line in bytes.split(|b| *b == b'\n') {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            if let Ok(row) = json::decode::<ReceiptLedgerRow>(line) {
                if row.receipt == key {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn record_receipt(&self, receipt: &Receipt, op: &str) -> Result<(), SinkError> {
        let row = ReceiptLedgerRow {
            receipt: receipt.key(),
            op: op.to_string(),
            at: now_rfc3339(),
            extra: BTreeMap::new(),
        };
        let path = self.receipts_path();
        append_jsonl_raw(&path, &row, &self.config).map_err(SinkError::Transient)
    }

    fn apply_consume_note(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let (seat, ids) = (req_str(&effect.args, "seat")?, req_str_list(&effect.args, "ids")?);
        let root = self.notes_root.as_deref()
            .ok_or_else(|| SinkError::Conflict("consume_note: no global dir is bound for interrupt notes".into()))?;
        match fleetd_seats::notes::claim(root, seat, &ids) {
            Ok(()) | Err(fleetd_seats::notes::Unclaimed::Missing(_)) => Ok(()),
            Err(fleetd_seats::notes::Unclaimed::Io(w)) => Err(SinkError::Transient(format!("interrupt note store: {w}"))),
        }
    }

    fn apply_join_seat(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let seat = req_str(&effect.args, "seat")?;
        let session = req_str(&effect.args, "session")?;
        let path = self
            .state_root
            .join(".state")
            .join("seat-joins")
            .join(format!("{}.json", safe_segment(seat)));
        let _guard = self
            .config
            .acquire_lock(&with_suffix(&path, ".lock"))
            .map_err(SinkError::Transient)?;
        match fleetd_infra::fs::read_regular(&path) {
            Ok(bytes) => {
                let existing: SeatJoinRecord = json::decode(&bytes).map_err(|e| {
                    SinkError::Transient(format!("corrupt seat-join record {}: {e}", path.display()))
                })?;
                if existing.session != session {
                    return Err(SinkError::Conflict(format!(
                        "seat {seat:?} already joined session {:?}",
                        existing.session
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(SinkError::Transient(io_err(err))),
        }
        let rec = SeatJoinRecord {
            seat: seat.to_string(),
            session: session.to_string(),
            joined_at: now_rfc3339(),
            extra: BTreeMap::new(),
        };
        write_json_atomic(&path, &rec, &self.config).map_err(SinkError::Transient)
    }

    fn apply_record_event(
        &self,
        receipt: &Receipt,
        effect: &ValidatedEffect,
    ) -> Result<(), SinkError> {
        let name = req_str(&effect.args, "name")?;
        let path = self.state_root.join(".state").join("hook-events.jsonl");
        let mut row = Map::new();
        row.insert("ts".into(), Value::String(now_rfc3339()));
        if let Some((kind, detail)) = crate::hooktext::parse_over_budget_event(name) {
            row.insert(
                "name".into(),
                Value::String(crate::hooktext::OVER_BUDGET_EVENT.to_string()),
            );
            row.insert("kind".into(), Value::String(kind.to_string()));
            row.insert("detail".into(), Value::String(detail.to_string()));
        } else {
            row.insert("name".into(), Value::String(name.to_string()));
        }
        row.insert("receipt".into(), Value::String(receipt.key()));
        append_jsonl_locked(&path, &Value::Object(row), &self.config).map_err(SinkError::Transient)
    }

    fn apply_bind_session(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let seat = req_str(&effect.args, "seat")?;
        let session = req_str(&effect.args, "session")?;
        let path = self
            .state_root
            .join(".state")
            .join("session-bindings")
            .join(format!("{}.json", safe_segment(seat)));
        let _guard = self
            .config
            .acquire_lock(&with_suffix(&path, ".lock"))
            .map_err(SinkError::Transient)?;
        let rec = SessionBindingRecord {
            seat: seat.to_string(),
            session: session.to_string(),
            bound_at: now_rfc3339(),
            extra: BTreeMap::new(),
        };
        write_json_atomic(&path, &rec, &self.config).map_err(SinkError::Transient)
    }

    fn apply_set_counter(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let counter = req_str(&effect.args, "counter")?;
        let session = req_str(&effect.args, "session")?;
        let expect = req_i64(&effect.args, "expect")?;
        let value = req_i64(&effect.args, "value")?;
        let path = session_counters_path(&self.state_root, session);
        let _guard = self
            .config
            .acquire_lock(&with_suffix(&path, ".lock"))
            .map_err(SinkError::Transient)?;
        let mut rec = match fleetd_infra::fs::read_regular(&path) {
            Ok(bytes) => json::decode::<CounterFileRecord>(&bytes)
                .map_err(|e| SinkError::Transient(io_err(e)))?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => CounterFileRecord {
                counters: BTreeMap::new(),
                extra: BTreeMap::new(),
            },
            Err(err) => return Err(SinkError::Transient(io_err(err))),
        };
        let current = rec.counters.get(counter).copied().unwrap_or(0);
        if current != expect {
            return Err(SinkError::Conflict(format!(
                "counter {counter:?} for session {session:?} is {current}, expected {expect}"
            )));
        }
        rec.counters.insert(counter.to_string(), value);
        write_json_unsynced(&path, &rec, &self.config).map_err(SinkError::Transient)?;
        if let Ok(val) = serde_json::to_value(&rec) {
            crate::facts::seat::cache_json_written(&path, val);
        }
        Ok(())
    }

    fn apply_reset_counter(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let counter = req_str(&effect.args, "counter")?;
        let session = req_str(&effect.args, "session")?;
        let path = session_counters_path(&self.state_root, session);
        let _guard = self
            .config
            .acquire_lock(&with_suffix(&path, ".lock"))
            .map_err(SinkError::Transient)?;
        let mut rec = match fleetd_infra::fs::read_regular(&path) {
            Ok(bytes) => json::decode::<CounterFileRecord>(&bytes)
                .map_err(|e| SinkError::Transient(io_err(e)))?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => CounterFileRecord {
                counters: BTreeMap::new(),
                extra: BTreeMap::new(),
            },
            Err(err) => return Err(SinkError::Transient(io_err(err))),
        };
        rec.counters.insert(counter.to_string(), 0);
        write_json_unsynced(&path, &rec, &self.config).map_err(SinkError::Transient)?;
        if let Ok(val) = serde_json::to_value(&rec) {
            crate::facts::seat::cache_json_written(&path, val);
        }
        Ok(())
    }

    fn apply_mark_scope_note(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let session = req_str(&effect.args, "session")?;
        let agent = opt_str(&effect.args, "agent");
        let steer = req_str(&effect.args, "steer")?;
        let path = self
            .state_root
            .join(".state")
            .join("scope-notes")
            .join(format!("{}.json", safe_segment(session)));
        let _guard = self
            .config
            .acquire_lock(&with_suffix(&path, ".lock"))
            .map_err(SinkError::Transient)?;
        let mut rec = match fleetd_infra::fs::read_regular(&path) {
            Ok(bytes) => json::decode::<ScopeNotesRecord>(&bytes)
                .map_err(|e| SinkError::Transient(io_err(e)))?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => ScopeNotesRecord {
                entries: Vec::new(),
                extra: BTreeMap::new(),
            },
            Err(err) => return Err(SinkError::Transient(io_err(err))),
        };
        if !rec
            .entries
            .iter()
            .any(|e| e.agent == agent && e.steer == steer)
        {
            rec.entries.push(ScopeNoteEntry {
                agent,
                steer: steer.to_string(),
                marked_at: now_rfc3339(),
                extra: BTreeMap::new(),
            });
            write_json_unsynced(&path, &rec, &self.config).map_err(SinkError::Transient)?;
            if let Ok(val) = serde_json::to_value(&rec) {
                crate::facts::seat::cache_json_written(&path, val);
            }
            if let Some(global_dir) = &self.notes_root {
                crate::door_index::note_said(global_dir, steer);
            }
        }
        Ok(())
    }

    fn apply_offer_drop(
        &self,
        receipt: &Receipt,
        effect: &ValidatedEffect,
    ) -> Result<(), SinkError> {
        let seat = req_str(&effect.args, "seat")?;
        let path = self.state_root.join(".state").join("drop-offers.jsonl");
        let mut row = Map::new();
        row.insert("seat".into(), Value::String(seat.to_string()));
        row.insert("offered_at".into(), Value::String(now_rfc3339()));
        row.insert("receipt".into(), Value::String(receipt.key()));
        append_jsonl_locked(&path, &Value::Object(row), &self.config).map_err(SinkError::Transient)
    }

    fn apply_set_state(&self, receipt: &Receipt, effect: &ValidatedEffect) -> Result<Applied, SinkError> {
        let rule = req_str(&effect.args, "rule")?;
        if rule.starts_with('.')
            || rule.contains("..")
            || !rule
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(SinkError::Conflict(format!("set_state: unsafe rule id {rule:?}")));
        }
        let session = opt_str(&effect.args, "session").unwrap_or_default();
        let agent = opt_str(&effect.args, "agent")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let expect = req_i64(&effect.args, "expect")?;
        let value = effect.args.get("value").cloned().unwrap_or(Value::Null);
        let serialized_len = serde_json::to_vec(&value).map_err(|e| SinkError::Transient(io_err(e)))?.len();
        if serialized_len > self.config.max_entry_bytes {
            return Err(SinkError::Conflict(format!("set_state entry size {serialized_len} exceeds max_entry_bytes {}", self.config.max_entry_bytes)));
        }
        let sid = if session.is_empty() { "anon" } else { session.as_str() };
        let raw = if agent.is_empty() { sid.to_string() } else { format!("{sid}__{agent}") };
        let safe: String = raw
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
            .collect();
        let path = self.state_root.join("session-state").join(rule).join(format!("{safe}.json"));
        let key = SessionStateKey { rule: rule.to_string(), session, agent };
        let mut guard = self.session_state.lock().unwrap_or_else(|e| e.into_inner());
        let current_version = if let Some(existing) = guard.entries.get(&key) {
            if existing.calls.iter().any(|c| c == &receipt.call_id) {
                return Ok(Applied::Already);
            }
            existing.version
        } else {
            match fleetd_infra::fs::read_regular(&path) {
                Ok(bytes) => json::decode::<SessionStateRecord>(&bytes).map_or(0, |r| r.version),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
                Err(err) => return Err(SinkError::Transient(io_err(err))),
            }
        };
        if current_version != expect {
            return Err(SinkError::Conflict(format!("set_state version is {current_version}, expected {expect}")));
        }
        let next_version = expect.saturating_add(1);
        let doc = serde_json::to_vec(&SessionStateRecord {
            version: next_version,
            state: value.clone(),
        })
        .map_err(|e| SinkError::Transient(io_err(e)))?;
        ensure_parent(&path).map_err(SinkError::Transient)?;
        replace_atomic(&path, &doc, self.config.replace_options())
            .map_err(|e| SinkError::Transient(io_err(e)))?;
        crate::facts::seat::cache_json_written(&path, serde_json::json!({ "version": next_version, "state": value.clone() }));
        let mut calls = guard.entries.get(&key).map(|e| e.calls.clone()).unwrap_or_default();
        calls.push_back(receipt.call_id.clone());
        while calls.len() > self.config.dedup_ring_capacity.max(1) { calls.pop_front(); }
        if let Some(old) = guard.entries.remove(&key) { guard.total_bytes = guard.total_bytes.saturating_sub(old.bytes); }
        guard.entries.insert(key.clone(), SessionStateEntry { version: next_version, value, bytes: serialized_len, calls });
        guard.total_bytes += serialized_len;
        guard.touch(&key);
        guard.evict(&key, self.config.max_sessions.max(1), self.config.max_total_bytes.max(self.config.max_entry_bytes));
        Ok(Applied::Now)
    }

    fn apply_hubcost_trap(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        write_hubcost_trap(effect, self.config.script_mode)
    }

    fn apply_hubcost_pend(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let tool_use_id = req_str(&effect.args, "tool_use_id")?;
        let path = self.state_root.join(".state/hubcost/pending").join(format!("{}.json", safe_segment(tool_use_id)));
        let rec = HubcostPendingRecord {
            tool_use_id: tool_use_id.to_string(),
            keys: effect.args.get("keys").cloned().unwrap_or(Value::Null),
            command: opt_str(&effect.args, "command"),
            cwd: opt_str(&effect.args, "cwd"),
            root: opt_str(&effect.args, "root"),
            bg: effect.args.get("bg").and_then(Value::as_bool).unwrap_or(false),
            recorded_at: now_rfc3339(),
            extra: ["hub_only", "walk"].into_iter().filter_map(|k| effect.args.get(k).map(|v| (k.to_owned(), v.clone()))).collect(),
        };
        write_json_unsynced(&path, &rec, &self.config).map_err(SinkError::Transient)
    }

    fn settle_one_hubcost(&self, raw_id: &str) -> Result<(), SinkError> {
        let id = safe_segment(raw_id);
        let pending_path = self.state_root.join(".state/hubcost/pending").join(format!("{id}.json"));
        let traps = self.state_root.join(".state/hub-cost");
        let trap_path = traps.join(&id);
        let stop_path = traps.join(format!("{id}.stop"));
        if stop_path.exists() {
            return Ok(());
        }
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        let max_age_s = self.hubcost_call_file_age_s();
        if let Some(said) = crate::hubcost::watch::read_trap(&trap_path) {
            let cgroup_root = Path::new(crate::hubcost::watch::CGROUP_ROOT);
            let live = said
                .cgroup
                .as_deref()
                .is_some_and(|c| c.contains("/fleet-call-") && crate::hubcost::watch::cgroup_has_members(cgroup_root, c));
            if live {
                return Ok(());
            }
            if !said.done {
                if crate::hubcost::watch::call_age(&self.state_root, &id, &pending_path, now) < max_age_s {
                    return Ok(());
                }
            } else {
                let keys = crate::hubcost::read_call_keys(&self.state_root, &id);
                if !keys.is_empty() && (said.cpu.is_some() || said.wall.is_some()) {
                    crate::hubcost::book::append_native_row(&self.state_root, &keys, said.cpu, said.wall, None, now)
                        .map_err(|e| SinkError::Transient(io_err(e)))?;
                }
            }
        } else {
            let is_bg = read_no_follow(&pending_path, 64 * 1024, false)
                .ok()
                .and_then(|(bytes, _)| serde_json::from_slice::<HubcostPendingRecord>(&bytes).ok())
                .is_some_and(|rec| rec.bg);
            if is_bg && crate::hubcost::watch::call_age(&self.state_root, &id, &pending_path, now) < max_age_s {
                return Ok(());
            }
        }
        match fs::remove_file(&pending_path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(SinkError::Transient(io_err(err))),
        }
        for path in [
            trap_path,
            traps.join(format!("{id}.k")),
            traps.join("scripts").join(format!("{id}.sh")),
        ] {
            let _ = fs::remove_file(path);
        }
        Ok(())
    }

    fn apply_hubcost_settle(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let pending_dir = self.state_root.join(".state/hubcost/pending");
        if let Some(tool_use_id) = opt_str(&effect.args, "tool_use_id") {
            self.settle_one_hubcost(&tool_use_id)?;
        } else if pending_dir.exists() {
            for entry in fs::read_dir(&pending_dir).map_err(|e| SinkError::Transient(io_err(e)))? {
                let path = entry.map_err(|e| SinkError::Transient(io_err(e)))?.path();
                if let Some(id) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".json")) {
                    self.settle_one_hubcost(id)?;
                } else {
                    let _ = fs::remove_file(path);
                }
            }
        }
        Ok(())
    }

    fn apply_touch_seen(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let path = PathBuf::from(req_str(&effect.args, "path")?);
        ensure_parent(&path).map_err(SinkError::Transient)?;
        let file = fleetd_infra::fs::open_no_follow(
            &path,
            OpenOptions::new()
                .create(true)
                .write(true)
                .mode(self.config.file_mode),
            true,
        )
        .map_err(|e| SinkError::Transient(io_err(e)))?;
        if !file
            .metadata()
            .map_err(|e| SinkError::Transient(io_err(e)))?
            .is_file()
        {
            return Err(SinkError::Transient(
                "touch_seen target is not a regular file".to_string(),
            ));
        }
        file.set_modified(SystemTime::now())
            .map_err(|e| SinkError::Transient(io_err(e)))
    }

    fn apply_chat_delivery_publish(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        static WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let path = PathBuf::from(req_str(&effect.args, "path")?);
        let mut entry = effect.args.get("entry").cloned().unwrap_or(Value::Null);
        let _guard = WRITE_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner());
        if let Some(obj) = entry.as_object_mut() {
            let harness = obj.get("harness").and_then(Value::as_str).map(str::to_string);
            let incoming = obj.get("settles").and_then(Value::as_array).cloned();
            if let (Some(harness), Some(incoming)) = (harness, incoming) {
                let mut marks: Vec<Value> = match crate::facts::seat::read_json_cached(&path) {
                    Ok(Some(doc)) => match &*doc {
                        Value::Object(old)
                            if old.get("harness").and_then(Value::as_str) == Some(harness.as_str()) =>
                        {
                            old.get("settles")
                                .and_then(Value::as_array)
                                .map(|a| a.iter().filter(|m| m.as_array().is_some_and(|x| x.len() == 2)).cloned().collect())
                                .unwrap_or_default()
                        }
                        _ => Vec::new(),
                    },
                    _ => Vec::new(),
                };
                marks.extend(incoming);
                let keep = crate::chatdelivery::SETTLES_KEPT;
                if marks.len() > keep {
                    marks.drain(..marks.len() - keep);
                }
                obj.insert("settles".into(), Value::Array(marks));
            }
        }
        let bytes = serde_json::to_vec(&entry).map_err(|e| SinkError::Transient(io_err(e)))?;
        crate::settle::atomic_write_no_sync(&path, &bytes, self.config.file_mode).map_err(|e| SinkError::Transient(io_err(e)))?;
        crate::facts::seat::cache_json_written(&path, entry);
        Ok(())
    }

    /// `boundary._spend`'s work, settled with the answer it belongs to: the cursor moves of the pass that said its line.
    /// Each move re-reads its cursor and never writes over one that moved, so a replay is a no-op.
    fn apply_chat_delivery_spend(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let moves = effect.args.get("moves").and_then(Value::as_array).cloned().unwrap_or_default();
        let seam = self.chat.as_ref().ok_or_else(|| SinkError::Transient("no chat boundary is wired in".into()))?;
        seam.0.spend(&moves).map_err(SinkError::Transient)
    }

    fn apply_helper_row_comments_seen(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let at = self.estate("helper_row_comments_seen")?;
        let session = req_str(&effect.args, "session")?;
        let helper_agent = req_str(&effect.args, "helper_agent")?;
        let row_id = req_str(&effect.args, "row_id")?;
        if session.is_empty() || helper_agent.is_empty() || row_id.is_empty() {
            return Err(SinkError::Conflict(
                "helper_row_comments_seen: session, helper_agent, and row_id must be non-empty".into(),
            ));
        }
        let watermark = effect
            .args
            .get("watermark")
            .and_then(Value::as_f64)
            .filter(|t| t.is_finite())
            .ok_or_else(|| SinkError::Conflict("helper_row_comments_seen: watermark must be a finite number".into()))?;
        let seen: Vec<String> = effect
            .args
            .get("seen")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        let only_if_absent = effect.args.get("only_if_absent").and_then(Value::as_bool).unwrap_or(false);
        crate::chatdelivery::commit_helper_row_seen(
            &at.global_dir,
            crate::chatdelivery::HelperRowKey { session, helper_agent, row_id },
            watermark,
            seen,
            only_if_absent,
            self.config.file_mode,
        )
        .map_err(SinkError::Transient)
    }

    fn apply_memory_stamp_write(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        use std::os::unix::fs::MetadataExt;
        let path = Path::new(req_str(&effect.args, "path")?);
        let expect = effect
            .args
            .get("expect")
            .and_then(Value::as_str)
            .ok_or_else(|| SinkError::Conflict("memory_stamp_write: expect names no text the rule read".into()))?;
        let text = req_str(&effect.args, "text")?;
        let refuse = |why: &str| SinkError::Conflict(format!("memory_stamp_write {}: {why}", path.display()));
        let name = path.file_name().and_then(|n| n.to_str()).filter(|n| n.ends_with(".md"));
        let folder = path.parent().filter(|_| path.is_absolute() && name.is_some());
        let Some(folder) = folder else { return Err(refuse("not an .md file named by an absolute path")) };
        let real = fs::canonicalize(folder).map_err(|e| refuse(&format!("its folder will not resolve: {e}")))?;
        if real != folder {
            return Err(refuse("its folder is not its real path"));
        }
        let base = |p: Option<&Path>| p.and_then(Path::file_name).and_then(|n| n.to_str()).unwrap_or("").to_string();
        let slug = folder.parent();
        if base(Some(folder)) != "memory" || base(slug).is_empty() || base(slug.and_then(Path::parent)) != "projects" {
            return Err(refuse("not in a <claude home>/projects/<slug>/memory folder"));
        }
        let meta = fs::symlink_metadata(path).map_err(|e| refuse(&format!("the file will not stat: {e}")))?;
        if !meta.file_type().is_file() {
            return Err(refuse("not a regular file (a link is never written through)"));
        }
        // Read through the last component without following it: a link swapped in since the stat is refused, not read.
        let now = fleetd_infra::fs::read_regular(path).map_err(|e| refuse(&format!("the file will not read as it stood: {e}")))?;
        if now == text.as_bytes() {
            return Ok(());
        }
        if now != expect.as_bytes() {
            return Err(refuse("the file moved since the rule read it"));
        }
        replace_atomic(path, text.as_bytes(), ReplaceOptions { mode: meta.mode() & 0o7777 })
            .map_err(|e| refuse(&format!("the rewrite failed: {e}")))
    }

    /// The global dir and settings the estate's own records are named under (wired with SessionStart's).
    fn estate(&self, op: &str) -> Result<&SessionStartSink, SinkError> {
        self.session_start.as_ref().ok_or_else(|| SinkError::Conflict(format!("{op}: no global dir is wired")))
    }

    fn apply_stopreply_latch(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let path = PathBuf::from(req_str(&effect.args, "path")?);
        let folder = self.state_root.join("stopreply");
        let name = path.file_name().and_then(|n| n.to_str()).filter(|n| !n.starts_with('.'));
        if path.parent() != Some(folder.as_path()) || name.is_none() {
            return Err(SinkError::Conflict(format!("stopreply_latch: {} is no reply latch", path.display())));
        }
        fs::create_dir_all(&folder).map_err(|e| SinkError::Transient(e.to_string()))?;
        let digest = req_str(&effect.args, "digest")?;
        replace_atomic(&path, digest.as_bytes(), ReplaceOptions { mode: 0o644 })
            .map_err(|e| SinkError::Transient(format!("{e:?}")))
    }

    /// The estate's wired chat directory: the chat seam's own dir, else SessionStart's seam dir, else
    /// `<global_dir>/<fleetd.chat_dir>` (relative normal components only). Fails closed when unwired.
    fn wired_chat_dir(&self, op: &str) -> Result<PathBuf, SinkError> {
        if let Some(chat) = self.chat.as_ref() {
            return Ok(chat.0.chat_dir().to_path_buf());
        }
        let at = self.estate(op)?;
        if let Some(seam) = at.seam.as_ref() {
            return Ok(seam.0.chat_dir());
        }
        let rel = at.settings.get("fleetd.chat_dir").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).unwrap_or("chat");
        let rel_path = Path::new(rel);
        if rel_path.is_absolute() || rel_path.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
            return Err(SinkError::Conflict(format!("{op}: invalid fleetd.chat_dir {rel:?}")));
        }
        let (_, state_root) = fleetd_chat::store::resolve_store_paths(&at.global_dir, None);
        Ok(state_root.join(rel_path))
    }

    fn apply_beacon_latch(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        use std::path::Component;
        let path = PathBuf::from(req_str(&effect.args, "path")?);
        let marker = format!(".{}.", crate::facts::lane_stop::BEACON_LATCH);
        let bad_comp = path.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir));
        let name = path.file_name().and_then(|n| n.to_str()).filter(|n| !n.starts_with('.') && n.contains(&marker) && !n.ends_with(".arm"));
        let reject = || SinkError::Conflict(format!("beacon_latch: {} is no beacon latch", path.display()));
        let Some(name) = name.filter(|_| !bad_comp) else { return Err(reject()); };
        let chat_dir = fs::canonicalize(self.wired_chat_dir("beacon_latch")?).map_err(|_| reject())?;
        let parent = path.parent().and_then(|p| fs::canonicalize(p).ok()).ok_or_else(reject)?;
        if !chat_dir.is_dir() || parent != chat_dir {
            return Err(reject());
        }
        let latch = chat_dir.join(name);
        let arm = chat_dir.join(format!("{name}.arm"));
        for (at, text) in [(&latch, req_str(&effect.args, "state")?), (&arm, req_str(&effect.args, "epoch")?)] {
            replace_atomic(at, text.as_bytes(), ReplaceOptions { mode: 0o644 }).map_err(|e| SinkError::Transient(format!("{e:?}")))?;
        }
        Ok(())
    }

    fn apply_inbox_latch(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        use std::path::Component;
        let path = PathBuf::from(req_str(&effect.args, "path")?);
        let marker = format!(".{}.", fleetd_chat::stopread::INBOX_LATCH);
        let reject = || SinkError::Conflict(format!("inbox_latch: {} is no inbox latch", path.display()));
        if path.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir)) {
            return Err(reject());
        }
        let name = path.file_name().and_then(|n| n.to_str()).filter(|n| !n.starts_with('.') && n.contains(&marker)).ok_or_else(reject)?;
        let chat_dir = fs::canonicalize(self.wired_chat_dir("inbox_latch")?).map_err(|_| reject())?;
        let parent = path.parent().and_then(|p| fs::canonicalize(p).ok()).ok_or_else(reject)?;
        if !chat_dir.is_dir() || parent != chat_dir {
            return Err(reject());
        }
        let ids: Vec<Value> = effect.args.get("ids").and_then(Value::as_array).cloned().unwrap_or_default();
        let doc = format!("{}\n", fleetd_infra::pyjson::dumps_spaced(&fleetd_infra::pyjson::PyJson::from(&serde_json::json!({ "ids": ids }))));
        replace_atomic(&chat_dir.join(name), doc.as_bytes(), ReplaceOptions { mode: 0o644 }).map_err(|e| SinkError::Transient(format!("{e:?}")))?;
        let session = effect.args.get("session").and_then(Value::as_str).filter(|s| !s.is_empty());
        let (Some(session), Some(whole)) = (session, effect.args.get("whole").and_then(Value::as_object)) else { return Ok(()) };
        let seat = req_str(&effect.args, "seat")?;
        let store = fleetd_chat::store::ChatStore::new(&chat_dir, self.estate("inbox_latch")?.global_dir.clone());
        for (room, shown) in whole {
            let printed: Vec<_> = shown.as_array().into_iter().flatten().filter_map(Value::as_str)
                .map(|id| fleetd_chat::delivery::Printed { index: 0, id: Some(id.to_string()), text: None, partial: false }).collect();
            if printed.is_empty() { continue; }
            let tokens = fleetd_chat::delivery::shown_tokens(&store, room, &printed).map_err(|e| SinkError::Transient(format!("inbox_latch tokens {room}: {e}")))?;
            if !tokens.is_empty() {
                fleetd_chat::delivery::cross_shown_via(&store, room, seat, Some(session), &tokens, "inbox").map_err(|e| SinkError::Transient(format!("inbox_latch cross {room}: {e}")))?;
            }
        }
        Ok(())
    }

    fn apply_sensorgate_log(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let at = self.estate("sensorgate_log")?;
        let name = at
            .settings
            .get("sensors.log_file")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains(".."))
            .unwrap_or("sensor-guidance.jsonl");
        let dir = at.global_dir.join(".state");
        fs::create_dir_all(&dir).map_err(|e| SinkError::Transient(e.to_string()))?;
        let row = effect.args.get("row").unwrap_or(&Value::Null);
        let line = format!("{}\n", fleetd_infra::pyjson::dumps_spaced(&fleetd_infra::pyjson::PyJson::from(row)));
        // The append and the trim share `<log>.lock`, so a trim's rename never loses a row another writer appended.
        let path = dir.join(name);
        let lock = path.with_file_name(format!("{}.lock", name));
        let _held = LockGuard::exclusive_until(&lock, Instant::now() + Duration::from_secs(5), Duration::from_millis(5))
            .map_err(|e| SinkError::Transient(e.to_string()))?;
        let mut file = fleetd_infra::fs::open_no_follow(&path, OpenOptions::new().append(true).create(true).mode(0o600), false)
            .map_err(|e| SinkError::Transient(e.to_string()))?;
        file.write_all(line.as_bytes()).map_err(|e| SinkError::Transient(e.to_string()))?;
        // Gate-2 memory: the staging record is a review log, not state a reader folds — past `sensors.log_max_bytes` it
        // keeps its newest whole lines, never fewer than SENSOR_LOG_MIN_LINES.
        let max_bytes = at
            .settings
            .get("sensors.log_max_bytes")
            .or_else(|| crate::facts::catalog_default("sensors.log_max_bytes"))
            .and_then(Value::as_u64)
            .unwrap_or(SENSOR_LOG_DEFAULT_MAX_BYTES);
        let _ = fleetd_infra::fs::trim_jsonl_tail(&path, max_bytes, SENSOR_LOG_MIN_LINES);
        Ok(())
    }

    fn apply_keep_goal_cursor(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        use fleetd_infra::pyjson::PyJson;
        const ORDER: &[&str] = &["dev", "ino", "offset", "goal", "ended", "cleared", "met"];
        let at = self.estate("keep_goal_cursor")?;
        let session = req_str(&effect.args, "session")?;
        let cursor = effect.args.get("cursor").ok_or_else(|| SinkError::Conflict("keep_goal_cursor: no cursor".into()))?;
        let doc = match cursor.as_object() {
            Some(map) => {
                let mut keys: Vec<&str> = ORDER.iter().copied().filter(|k| map.contains_key(*k)).collect();
                keys.extend(map.keys().map(String::as_str).filter(|k| !ORDER.contains(k)));
                PyJson::Object(keys.into_iter().map(|k| (k.to_string(), PyJson::from(&map[k]))).collect())
            }
            None => PyJson::from(cursor),
        };
        let dir = crate::settle::session_dir(&at.global_dir, session);
        fs::create_dir_all(&dir).map_err(|e| SinkError::Transient(e.to_string()))?;
        let text = format!("{}\n", fleetd_infra::pyjson::dumps_indented(&doc, 2));
        let goal_path = dir.join("refocus_goal.json");
        replace_atomic(&goal_path, text.as_bytes(), ReplaceOptions { mode: 0o644 })
            .map_err(|e| SinkError::Transient(format!("{e:?}")))?;
        crate::facts::seat::cache_json_written(&goal_path, cursor.clone());
        Ok(())
    }

    fn apply_consume_nag(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        use std::os::unix::fs::MetadataExt;
        let at = self.estate("consume_nag")?;
        let session = req_str(&effect.args, "session")?;
        let int = |k: &str| effect.args.get(k).and_then(Value::as_i64).ok_or_else(|| SinkError::Conflict(format!("consume_nag: no {k}")));
        let (dev, ino, size, mtime_ns) = (int("dev")?, int("ino")?, int("size")?, int("mtime_ns")?);
        let path = crate::settle::session_dir(&at.global_dir, session).join("precompact-nag.txt");
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(SinkError::Transient(e.to_string())),
        };
        let stamp = meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec());
        // The stamp reaches the sink through the rule's JS number (f64): past 2^53 it keeps only the f64 grid (a
        // nanosecond stamp is ~1.8e18, ulp 256), so mtime compares on that grid while dev, ino and size stay exact.
        // Two stamps in one f64 bucket differ by under a microsecond; the file identity fields still pin the nag.
        let stamp_live = mtime_ns == stamp || (mtime_ns as f64) == (stamp as f64);
        if (meta.dev() as i64, meta.ino() as i64, meta.len() as i64) != (dev, ino, size) || !stamp_live {
            return Ok(());
        }
        match fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(SinkError::Transient(e.to_string())),
            _ => Ok(()),
        }
    }

    fn apply_commit_skill_receipt(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let at = self.estate("commit_skill_receipt")?;
        let session = req_str(&effect.args, "session")?;
        let identity = req_str(&effect.args, "identity")?;
        if session.is_empty() || identity.is_empty() {
            return Err(SinkError::Conflict("commit_skill_receipt: no session or identity".into()));
        }
        let skills: Vec<Value> = effect.args.get("skills").and_then(Value::as_array).into_iter().flatten().filter(|v| v.is_string()).cloned().collect();
        let dir = crate::settle::session_dir(&at.global_dir, session);
        let path = dir.join("skill-carry-receipt.json");
        let mut delivered = match fleetd_infra::fs::read_regular(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()) {
            Some(Value::Object(map)) => map,
            _ => Map::new(),
        };
        delivered.insert(identity.to_string(), Value::Array(skills));
        fs::create_dir_all(&dir).map_err(|e| SinkError::Transient(e.to_string()))?;
        let text = format!("{}\n", fleetd_infra::pyjson::dumps_spaced(&fleetd_infra::pyjson::PyJson::from(&Value::Object(delivered))));
        replace_atomic(&path, text.as_bytes(), ReplaceOptions { mode: 0o600 })
            .map_err(|e| SinkError::Transient(format!("{e:?}")))
    }

    fn apply_saecho_sweep(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let chat_dir = Path::new(req_str(&effect.args, "chat_dir")?);
        let estate = self.session_start.as_ref();
        let store = self.chat.as_ref().map(|seam| {
            let state_root = seam
                .0
                .state_root()
                .or_else(|| estate.map(|s| s.global_dir.as_path()))
                .unwrap_or(chat_dir);
            let mut s = fleetd_chat::store::ChatStore::new(chat_dir, state_root);
            if let Some(est) = estate {
                s = s.with_settings_root(&est.global_dir);
            }
            s
        });
        crate::settle::lifecycle::saecho_sweep_with_store(
            chat_dir,
            req_str(&effect.args, "agent_id")?,
            effect.args.get("session_id").and_then(Value::as_str).unwrap_or(""),
            opt_str(&effect.args, "transcript_path").as_deref(),
            opt_str(&effect.args, "agent_transcript_path").as_deref(),
            req_str(&effect.args, "seat")?,
            store.as_ref(),
            estate.map(|s| &s.settings),
        )
        .map_err(SinkError::Transient)
    }

    fn apply_directives_bind(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let at = self.estate("directives_bind")?;
        let seat = req_str(&effect.args, "seat")?;
        let session = req_str(&effect.args, "session")?;
        let home = opt_str(&effect.args, "home");
        let home_ref = home.as_deref().or(at.daemon_home.as_deref());
        crate::settle::directives::bind(&at.global_dir, &at.settings, seat, session, home_ref)
            .map(|_| ())
            .map_err(SinkError::Transient)
    }

    fn apply_hooktext_teach(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let at = self.estate("hooktext_teach")?;
        let session = req_str(&effect.args, "session")?;
        let kind = req_str(&effect.args, "kind")?;
        let home = opt_str(&effect.args, "home");
        let home_ref = home.as_deref().or(at.daemon_home.as_deref());
        let live = self.live_settings.as_ref().map(|l| l.current());
        let settings = live.as_deref().unwrap_or(&at.settings);
        crate::hooktext::teach(&at.global_dir, settings, home_ref, session, kind);
        Ok(())
    }

    fn apply_mood_blocker_write(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let at = self.estate("mood_blocker_write")?;
        let seat = req_str(&effect.args, "seat")?;
        let blocker = req_str(&effect.args, "blocker")?;
        if !fleetd_seats::record::valid_name(seat) {
            return Err(SinkError::Conflict(format!("mood_blocker_write: invalid seat {seat:?}")));
        }
        let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
        let live = self.live_settings.as_ref().map(|l| l.current());
        let src = live.as_deref().unwrap_or(&at.settings);
        let mut settings = serde_json::Map::new();
        for (k, v) in src {
            settings.insert(k.clone(), v.clone());
        }
        let knobs = fleetd_seats::mood::Knobs::read(&settings);
        fleetd_seats::mood::record_blocker(&at.global_dir.join(".state"), seat, blocker, &knobs, now)
            .map_err(SinkError::Transient)
    }

    fn apply_keeper_nag_mark(&self, effect: &ValidatedEffect) -> Result<(), SinkError> {
        let at = self.estate("keeper_nag_mark")?;
        let seat = req_str(&effect.args, "seat")?;
        if !fleetd_seats::record::valid_name(seat) {
            return Err(SinkError::Conflict(format!("keeper_nag_mark: invalid seat {seat:?}")));
        }
        let session = req_str(&effect.args, "session")?;
        let count = req_i64(&effect.args, "count")?;
        let dir = at.global_dir.join(".state").join("helpers");
        fs::create_dir_all(&dir).map_err(|e| SinkError::Transient(io_err(e)))?;
        let path = dir.join(format!("{seat}.nag.json"));
        let mut doc = Map::new();
        doc.insert(session.to_string(), Value::from(count));
        let body = format!("{}\n", Value::Object(doc));
        replace_atomic(&path, body.as_bytes(), ReplaceOptions { mode: 0o600 })
            .map_err(|e| SinkError::Transient(io_err(e)))
    }
}

impl FleetEffectSink {
    /// One effect's write, by its op.
    fn dispatch(&self, receipt: &Receipt, effect: &ValidatedEffect) -> Result<(), SinkError> {
        match effect.op.as_str() {
            "consume_note" => self.apply_consume_note(effect)?,
            "join_seat" => self.apply_join_seat(effect)?,
            "record_event" => self.apply_record_event(receipt, effect)?,
            "bind_session" => self.apply_bind_session(effect)?,
            "set_counter" => self.apply_set_counter(effect)?,
            "reset_counter" => self.apply_reset_counter(effect)?,
            "mark_scope_note" => self.apply_mark_scope_note(effect)?,
            "offer_drop" => self.apply_offer_drop(receipt, effect)?,
            "hubcost_trap" => self.apply_hubcost_trap(effect)?,
            "hubcost_pend" => self.apply_hubcost_pend(effect)?,
            "hubcost_settle" => self.apply_hubcost_settle(effect)?,
            "touch_seen" => self.apply_touch_seen(effect)?,
            "chat_delivery_publish" => self.apply_chat_delivery_publish(effect)?,
            "chat_delivery_spend" => self.apply_chat_delivery_spend(effect)?,
            "helper_row_comments_seen" => self.apply_helper_row_comments_seen(effect)?,
            "saecho_sweep" => self.apply_saecho_sweep(effect)?,
            "subagent_tombstone" => crate::settle::lifecycle::subagent_tombstone(Path::new(req_str(&effect.args, "chat_dir")?), req_str(&effect.args, "session")?, req_str(&effect.args, "agent")?).map_err(SinkError::Transient)?,
            "sessionstart_join" => self.apply_sessionstart_join(effect)?,
            "sessionstart_boundary" => self.apply_sessionstart_boundary(effect)?,
            "memory_stamp_write" => self.apply_memory_stamp_write(effect)?,
            "stopreply_latch" => self.apply_stopreply_latch(effect)?,
            "directives_bind" => self.apply_directives_bind(effect)?,
            "hooktext_teach" => self.apply_hooktext_teach(effect)?,
            "keeper_nag_mark" => self.apply_keeper_nag_mark(effect)?,
            "beacon_latch" => self.apply_beacon_latch(effect)?,
            "inbox_latch" => self.apply_inbox_latch(effect)?,
            "sensorgate_log" => self.apply_sensorgate_log(effect)?,
            "keep_goal_cursor" => self.apply_keep_goal_cursor(effect)?,
            "consume_nag" => self.apply_consume_nag(effect)?,
            "editcheck_spend" => {
                let at = self.estate("editcheck_spend")?;
                crate::editcheck::spend(
                    &at.global_dir,
                    req_str(&effect.args, "session")?,
                    req_str(&effect.args, "offset")?,
                    effect.args.get("held").unwrap_or(&Value::Null),
                );
            }
            "editcheck_hint_spend" => {
                let at = self.estate("editcheck_hint_spend")?;
                crate::editcheck::spend_hint(
                    &at.global_dir,
                    req_str(&effect.args, "session")?,
                    req_str(&effect.args, "offset")?,
                    effect.args.get("told").unwrap_or(&Value::Null),
                );
            }
            "editcheck_forget" => {
                crate::editcheck::forget_verdict(
                    req_str(&effect.args, "command")?,
                    Path::new(req_str(&effect.args, "path")?),
                    req_str(&effect.args, "sha256")?,
                );
            }
            "commit_skill_receipt" => self.apply_commit_skill_receipt(effect)?,
            "mood_blocker_write" => self.apply_mood_blocker_write(effect)?,
            "mood_ask_mark" => crate::facts::mood::mark_asked(
                Path::new(req_str(&effect.args, "state_dir")?),
                req_str(&effect.args, "seat")?,
                effect.args.get("now").unwrap_or(&Value::Null),
            )
            .map_err(SinkError::Transient)?,
            "prompt_census_record" => crate::settle::prompt::record_prompt_census(&self.state_root, req_str(&effect.args, "text")?),
            "turn_door" => {
                let at = self.estate("turn_door")?;
                crate::settle::turn_door::apply(&at.global_dir, &at.settings, effect).map_err(SinkError::Transient)?
            }
            // The spawn door's lane reservation, dropped once its answer has left (crate::spawnreserve).
            "spawn_reservation" => crate::spawnreserve::release(&self.state_root, req_str(&effect.args, "id")?)
                .map_err(SinkError::Transient)?,
            // An op no sink performs is refused, never filed as done: a stand-in row with a receipt would read as an effect
            // that ran.
            op => return Err(SinkError::Conflict(format!("no sink performs {op}"))),
        }
        Ok(())
    }
}

impl Sink for FleetEffectSink {
    /// A claim, or a journaled effect a start replays: once per `(call_id, index)` through the receipts ledger.
    fn apply(&self, receipt: &Receipt, effect: &ValidatedEffect) -> Result<Applied, SinkError> {
        if effect.op == "set_state" {
            return self.apply_set_state(receipt, effect);
        }
        let _ledger_guard = self
            .config
            .acquire_lock(&self.receipts_lock())
            .map_err(SinkError::Transient)?;
        let key = receipt.key();
        if self.has_receipt(&key)? {
            return Ok(Applied::Already);
        }
        self.dispatch(receipt, effect)?;
        self.record_receipt(receipt, &effect.op)?;
        Ok(Applied::Now)
    }

    /// A settled answer's after-effect: written, no receipt kept (the duty settles each call once).
    fn settle(&self, receipt: &Receipt, effect: &ValidatedEffect) -> Result<Applied, SinkError> {
        if effect.op == "set_state" {
            return self.apply_set_state(receipt, effect);
        }
        self.dispatch(receipt, effect)?;
        Ok(Applied::Now)
    }
}

/// Write a `hubcost_trap` wrapper script to `<folder>/scripts/<name>` with `mode`.
/// `rules/hub_cost.ts` emits `script` as `<folder>/scripts/<id>.sh`; bare `<name>.sh` is also accepted.
pub(crate) fn write_hubcost_trap(effect: &ValidatedEffect, mode: u32) -> Result<(), SinkError> {
    let scripts_dir = PathBuf::from(req_str(&effect.args, "folder")?).join("scripts");
    let (script, text) = (req_str(&effect.args, "script")?, req_str(&effect.args, "text")?);
    let sp = Path::new(script);
    let raw = (sp.parent() == Some(scripts_dir.as_path())).then(|| sp.file_name().and_then(|n| n.to_str())).flatten()
        .or_else(|| (!script.contains('/')).then_some(script));
    let Some(name) = raw.filter(|n| !n.is_empty() && !n.starts_with('.') && !n.contains("..")
        && n.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))) else {
        return Err(SinkError::Conflict(format!("hubcost_trap: unsafe script path {script:?}")));
    };
    fs::create_dir_all(&scripts_dir).map_err(|e| SinkError::Transient(io_err(e)))?;
    replace_unsynced(&scripts_dir.join(name), text.as_bytes(), ReplaceOptions { mode }).map_err(|e| SinkError::Transient(io_err(e)))
}

fn req_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, SinkError> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| SinkError::Conflict(format!("missing or empty string arg {key:?}")))
}

fn opt_str(args: &Map<String, Value>, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_string)
}

fn req_i64(args: &Map<String, Value>, key: &str) -> Result<i64, SinkError> {
    args.get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| SinkError::Conflict(format!("missing integer arg {key:?}")))
}

fn req_str_list(args: &Map<String, Value>, key: &str) -> Result<Vec<String>, SinkError> {
    let arr = args
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| SinkError::Conflict(format!("missing array arg {key:?}")))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| SinkError::Conflict(format!("invalid string item in {key:?}")))?;
        out.push(s.to_string());
    }
    Ok(out)
}

fn write_json_atomic<T: Serialize>(
    path: &Path,
    value: &T,
    config: &EffectsConfig,
) -> Result<(), String> {
    ensure_parent(path)?;
    let mut bytes = serde_json::to_vec_pretty(value).map_err(io_err)?;
    bytes.push(b'\n');
    replace_atomic(path, &bytes, config.replace_options()).map_err(io_err)
}

fn write_json_unsynced<T: Serialize>(
    path: &Path,
    value: &T,
    config: &EffectsConfig,
) -> Result<(), String> {
    ensure_parent(path)?;
    let mut bytes = serde_json::to_vec_pretty(value).map_err(io_err)?;
    bytes.push(b'\n');
    replace_unsynced(path, &bytes, config.replace_options()).map_err(io_err)
}

fn append_jsonl_locked<T: Serialize>(
    path: &Path,
    value: &T,
    config: &EffectsConfig,
) -> Result<(), String> {
    ensure_parent(path)?;
    let _guard = config.acquire_lock(&with_suffix(path, ".lock"))?;
    append_jsonl_raw(path, value, config)
}

fn append_jsonl_raw<T: Serialize>(
    path: &Path,
    value: &T,
    config: &EffectsConfig,
) -> Result<(), String> {
    ensure_parent(path)?;
    let mut bytes = serde_json::to_vec(value).map_err(io_err)?;
    bytes.push(b'\n');
    let mut file = fleetd_infra::fs::open_no_follow(
        path,
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(config.file_mode),
        false,
    )
    .map_err(io_err)?;
    if !file.metadata().map_err(io_err)?.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    file.write_all(&bytes).map_err(io_err)?;
    file.sync_all().map_err(io_err)
}

fn safe_segment(raw: &str) -> String {
    let out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = out.trim_matches('.');
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_string()
    }
}

fn now_rfc3339() -> String {
    UtcTimestamp::now()
        .map(|ts| ts.format_utc_seconds())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

#[cfg(test)]
mod failopen_wave4_tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn scratch_dir(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("failopen-w4-sinks-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fx(v: Value) -> ValidatedEffect {
        ValidatedEffect::from_value(&v).unwrap()
    }

    fn rcpt(id: &str) -> Receipt {
        Receipt {
            call_id: id.to_string(),
            index: 0,
        }
    }

    #[test]
    fn read_counter_refuses_symlink_and_dangling_symlink() {
        let root = scratch_dir("read-counter");
        let sink = FleetEffectSink::new(&root, EffectsConfig::default());
        let counters_dir = root.join(".state").join("counters");
        fs::create_dir_all(&counters_dir).unwrap();

        let decoy = root.join("decoy-counter.json");
        fs::write(&decoy, serde_json::to_vec(&json!({"counters": {"turns": 7}})).unwrap()).unwrap();
        symlink(&decoy, counters_dir.join("s-sym.json")).unwrap();
        assert!(
            sink.read_counter("s-sym", "turns").is_err(),
            "read_counter must refuse symlinked counter file"
        );

        symlink(root.join("missing-counter.json"), counters_dir.join("s-dangling.json")).unwrap();
        assert!(
            sink.read_counter("s-dangling", "turns").is_err(),
            "read_counter must refuse dangling symlink instead of returning 0"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn join_seat_refuses_symlink_dangling_and_corrupt_record() {
        let root = scratch_dir("join-seat");
        let sink = FleetEffectSink::new(&root, EffectsConfig::default());
        let joins_dir = root.join(".state").join("seat-joins");
        fs::create_dir_all(&joins_dir).unwrap();

        let decoy = root.join("decoy-join.json");
        fs::write(
            &decoy,
            serde_json::to_vec(&json!({"seat": "s1", "session": "other", "joined_at": "2026-01-01T00:00:00Z"})).unwrap(),
        )
        .unwrap();
        symlink(&decoy, joins_dir.join("s1.json")).unwrap();
        let err = sink
            .apply(&rcpt("c-sym"), &fx(json!({"op": "join_seat", "args": {"seat": "s1", "session": "mine"}})))
            .expect_err("join_seat must refuse symlinked join record");
        assert!(matches!(err, SinkError::Transient(_)), "expected Transient on symlink, got {err:?}");

        symlink(root.join("no-such-join.json"), joins_dir.join("s2.json")).unwrap();
        let err = sink
            .apply(&rcpt("c-dang"), &fx(json!({"op": "join_seat", "args": {"seat": "s2", "session": "mine"}})))
            .expect_err("join_seat must refuse dangling symlink instead of failing open");
        assert!(matches!(err, SinkError::Transient(_)), "expected Transient on dangling symlink, got {err:?}");

        fs::write(joins_dir.join("s3.json"), b"{corrupt").unwrap();
        let err = sink
            .apply(&rcpt("c-bad"), &fx(json!({"op": "join_seat", "args": {"seat": "s3", "session": "mine"}})))
            .expect_err("join_seat must refuse corrupt JSON instead of overwriting");
        assert!(matches!(err, SinkError::Transient(_)), "expected Transient on corrupt JSON, got {err:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn counters_scope_notes_and_receipts_refuse_symlink_and_corrupt() {
        let root = scratch_dir("counters-notes-receipts");
        let sink = FleetEffectSink::new(&root, EffectsConfig::default());
        let counters_dir = root.join(".state").join("counters");
        let notes_dir = root.join(".state").join("scope-notes");
        fs::create_dir_all(&counters_dir).unwrap();
        fs::create_dir_all(&notes_dir).unwrap();

        let decoy = root.join("decoy.json");
        fs::write(&decoy, serde_json::to_vec(&json!({"counters": {"k": 0}})).unwrap()).unwrap();
        symlink(&decoy, counters_dir.join("sym.json")).unwrap();
        assert!(matches!(
            sink.apply(&rcpt("c1"), &fx(json!({"op": "set_counter", "args": {"counter": "k", "session": "sym", "expect": 0, "value": 1}}))),
            Err(SinkError::Transient(_))
        ), "set_counter must refuse symlink");

        fs::write(counters_dir.join("corrupt.json"), b"{bad").unwrap();
        assert!(matches!(
            sink.apply(&rcpt("c2"), &fx(json!({"op": "set_counter", "args": {"counter": "k", "session": "corrupt", "expect": 0, "value": 1}}))),
            Err(SinkError::Transient(_))
        ), "set_counter must refuse corrupt counter file");
        assert!(matches!(
            sink.apply(&rcpt("c3"), &fx(json!({"op": "reset_counter", "args": {"counter": "k", "session": "corrupt"}}))),
            Err(SinkError::Transient(_))
        ), "reset_counter must refuse corrupt counter file");

        fs::write(notes_dir.join("corrupt.json"), b"{bad").unwrap();
        assert!(matches!(
            sink.apply(&rcpt("c4"), &fx(json!({"op": "mark_scope_note", "args": {"session": "corrupt", "agent": null, "steer": "s"}}))),
            Err(SinkError::Transient(_))
        ), "mark_scope_note must refuse corrupt scope-notes file");

        let decoy_receipts = root.join("decoy-receipts.jsonl");
        fs::write(&decoy_receipts, b"").unwrap();
        symlink(&decoy_receipts, root.join(".state").join("effect-receipts.jsonl")).unwrap();
        assert!(
            sink.has_receipt("c1:0").is_err(),
            "has_receipt must refuse symlinked receipts ledger"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn touch_seen_and_record_event_refuse_symlink() {
        let root = scratch_dir("touch-append");
        let sink = FleetEffectSink::new(&root, EffectsConfig::default());
        fs::create_dir_all(root.join(".state")).unwrap();

        let victim_seen = root.join("victim-seen");
        fs::write(&victim_seen, b"keep").unwrap();
        let link_seen = root.join("seen-link");
        symlink(&victim_seen, &link_seen).unwrap();
        assert!(matches!(
            sink.apply(&rcpt("c-touch"), &fx(json!({"op": "touch_seen", "args": {"path": link_seen.to_str().unwrap()}}))),
            Err(SinkError::Transient(_))
        ), "touch_seen must refuse symlinked path");

        let victim_events = root.join("victim-events.jsonl");
        fs::write(&victim_events, b"SENTINEL\n").unwrap();
        symlink(&victim_events, root.join(".state").join("hook-events.jsonl")).unwrap();
        assert!(matches!(
            sink.apply(&rcpt("c-ev"), &fx(json!({"op": "record_event", "args": {"name": "ping"}}))),
            Err(SinkError::Transient(_))
        ), "record_event must refuse symlinked hook-events.jsonl");
        assert_eq!(fs::read(&victim_events).unwrap(), b"SENTINEL\n", "decoy events file must remain untouched");
        let _ = fs::remove_dir_all(&root);
    }
}
