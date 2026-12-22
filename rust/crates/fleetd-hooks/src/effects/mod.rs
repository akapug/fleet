//! Effects journal, closed effect table, validation, WAL-backed executor, and real effect sinks.
//!
//! A rule never writes directly. Its verdict carries `effects: [{op, args}]` from the closed
//! [`DECLARED_EFFECTS`] table. `Phase::Claim` ops execute inside [`EffectExecutor::commit`] after
//! the `intent` row is durable and BEFORE the answer is published; `Phase::After` ops execute in
//! order via [`EffectExecutor::run`] after publication and are crash-idempotent on `(call_id, index)`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fleetd_infra::fs::{replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::json;
use fleetd_infra::time::{Deadline, UtcTimestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::host::{Effect as HostEffect, Fault, RuleAnswer, RuleVerdict};

/// Default lock acquisition timeout for journal and sink locks.
pub const DEFAULT_LOCK_TIMEOUT_MS: u64 = 5_000;
/// Default poll interval while waiting for a contested lock.
pub const DEFAULT_LOCK_POLL_MS: u64 = 10;
/// Default file mode for journal and state files.
pub const DEFAULT_FILE_MODE: u32 = 0o600;
/// Default executable script mode for `hubcost_trap` wrapper scripts.
pub const DEFAULT_SCRIPT_MODE: u32 = 0o700;
/// Default minimum journal size before compaction runs.
pub const DEFAULT_COMPACT_MIN_BYTES: u64 = 64 << 10;
/// Default retention window for terminal journal calls (seconds).
pub const DEFAULT_RETAIN_SECS: f64 = 3_600.0;
/// Setting: seconds a finished call stays in the journal, the window a retry of its call id can still find its recorded answer in.
pub const RETENTION_KEY: &str = "fleetd.effects_journal_retention_s";
/// The least retention honoured whatever [`RETENTION_KEY`] says: past every retry a call can make of its own id.
pub const RETRY_HORIZON_SECS: f64 = 600.0;
/// Setting: the journal size, in bytes, below which no run compacts it (a rewrite would cost more than the read).
pub const COMPACT_MIN_BYTES_KEY: &str = "fleetd.effects_journal_compact_min_bytes";
/// Default per-session state LRU cap (`angle_wait.MAX_SESSIONS`).
pub const DEFAULT_MAX_SESSIONS: usize = 256;
/// Default max serialized bytes for one `set_state` entry.
pub const DEFAULT_MAX_ENTRY_BYTES: usize = 16 << 10;
/// Default max serialized bytes across all `set_state` entries.
pub const DEFAULT_MAX_TOTAL_BYTES: usize = 1 << 20;
/// Default per-key `call_id` dedup ring capacity.
pub const DEFAULT_DEDUP_RING_CAPACITY: usize = 256;
/// Default header probe length for reading compaction generation rows.
pub const DEFAULT_GENERATION_PROBE_BYTES: usize = 256;
/// Prefix of a rule's `CannotDecide` reason naming a fact it could not read (`not_moved:<cause>`). It answers for that
/// rule alone, never the whole call ([`crate::deferral`]).
pub const NOT_MOVED_PREFIX: &str = "not_moved:";

const GENERATION_REC: &str = "generation";

/// Configuration for the effects journal and sinks (zero hardcoded limits).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectsConfig {
    pub lock_timeout_ms: u64,
    pub lock_poll_ms: u64,
    pub file_mode: u32,
    pub script_mode: u32,
    pub compact_min_bytes: u64,
    pub retain_secs: f64,
    pub max_sessions: usize,
    pub max_entry_bytes: usize,
    pub max_total_bytes: usize,
    pub dedup_ring_capacity: usize,
    pub generation_probe_bytes: usize,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for EffectsConfig {
    fn default() -> Self {
        Self {
            lock_timeout_ms: DEFAULT_LOCK_TIMEOUT_MS,
            lock_poll_ms: DEFAULT_LOCK_POLL_MS,
            file_mode: DEFAULT_FILE_MODE,
            script_mode: DEFAULT_SCRIPT_MODE,
            compact_min_bytes: DEFAULT_COMPACT_MIN_BYTES,
            retain_secs: DEFAULT_RETAIN_SECS,
            max_sessions: DEFAULT_MAX_SESSIONS,
            max_entry_bytes: DEFAULT_MAX_ENTRY_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            dedup_ring_capacity: DEFAULT_DEDUP_RING_CAPACITY,
            generation_probe_bytes: DEFAULT_GENERATION_PROBE_BYTES,
            extra: BTreeMap::new(),
        }
    }
}

impl EffectsConfig {
    /// The journal bounds from the caller's settings lookup: [`RETENTION_KEY`] (seconds, never under [`RETRY_HORIZON_SECS`]) and [`COMPACT_MIN_BYTES_KEY`].
    pub fn with_settings(self, lookup: &dyn Fn(&str) -> Option<Value>) -> Self {
        let retain_secs = match lookup(RETENTION_KEY).and_then(|v| v.as_f64()) {
            Some(secs) if secs.is_finite() && secs > 0.0 => secs.max(RETRY_HORIZON_SECS),
            _ => self.retain_secs,
        };
        let compact_min_bytes = match lookup(COMPACT_MIN_BYTES_KEY).and_then(|v| v.as_u64()) {
            Some(bytes) if bytes > 0 => bytes,
            _ => self.compact_min_bytes,
        };
        Self { retain_secs, compact_min_bytes, ..self }
    }

    fn lock_deadline(&self) -> Result<Deadline, String> {
        Deadline::after(Duration::from_millis(self.lock_timeout_ms))
            .ok_or_else(|| "lock deadline overflow".to_string())
    }

    fn lock_poll(&self) -> Duration {
        Duration::from_millis(self.lock_poll_ms.max(1))
    }

    fn acquire_lock(&self, path: &Path) -> Result<LockGuard, String> {
        ensure_parent(path)?;
        let deadline = self.lock_deadline()?;
        LockGuard::exclusive_until(path, deadline.instant(), self.lock_poll()).map_err(io_err)
    }

    fn replace_options(&self) -> ReplaceOptions {
        ReplaceOptions {
            mode: self.file_mode,
        }
    }
}

/// Argument schema kind for one declared effect parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arg {
    /// Non-empty UTF-8 string.
    Text,
    /// UTF-8 string or JSON null.
    TextOrNull,
    /// Whole integer (`i64`).
    Int,
    /// Non-empty array of non-empty strings.
    Texts,
    /// Boolean.
    Bool,
    /// Arbitrary JSON value.
    Json,
}

/// When a declared effect runs relative to publishing the hook answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Inside `commit`, after the durable `intent` row and before publishing the answer.
    Claim,
    /// After the answer is committed/published, retried in order until done or terminal conflict.
    After,
}

/// One op in the closed [`DECLARED_EFFECTS`] table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpSpec {
    pub op: &'static str,
    pub phase: Phase,
    pub args: &'static [(&'static str, Arg)],
}

pub const DECLARED_EFFECTS: &[OpSpec] = &[
    OpSpec { op: "record_event", phase: Phase::After, args: &[("name", Arg::Text)] },
    OpSpec { op: "bind_session", phase: Phase::After, args: &[("seat", Arg::Text), ("session", Arg::Text)] },
    OpSpec { op: "set_counter", phase: Phase::After, args: &[("counter", Arg::Text), ("session", Arg::Text), ("expect", Arg::Int), ("value", Arg::Int)] },
    OpSpec { op: "reset_counter", phase: Phase::After, args: &[("counter", Arg::Text), ("session", Arg::Text)] },
    OpSpec { op: "consume_note", phase: Phase::After, args: &[("seat", Arg::Text), ("ids", Arg::Texts)] },
    OpSpec { op: "join_seat", phase: Phase::Claim, args: &[("seat", Arg::Text), ("session", Arg::Text)] },
    OpSpec { op: "mark_scope_note", phase: Phase::After, args: &[("session", Arg::Text), ("agent", Arg::TextOrNull), ("steer", Arg::Text)] },
    OpSpec { op: "offer_drop", phase: Phase::After, args: &[("seat", Arg::Text)] },
    OpSpec { op: "set_state", phase: Phase::After, args: &[("rule", Arg::Text), ("session", Arg::TextOrNull), ("agent", Arg::TextOrNull), ("expect", Arg::Int), ("value", Arg::Json)] },
    OpSpec { op: "owed_told", phase: Phase::After, args: &[("seat", Arg::Text), ("ids", Arg::Texts)] },
    OpSpec { op: "owed_refresh", phase: Phase::After, args: &[("seat", Arg::Text)] },
    OpSpec { op: "hubcost_trap", phase: Phase::After, args: &[("folder", Arg::Text), ("script", Arg::Text), ("text", Arg::Text)] },
    OpSpec { op: "hubcost_pend", phase: Phase::After, args: &[("tool_use_id", Arg::Text), ("keys", Arg::Json), ("command", Arg::TextOrNull), ("cwd", Arg::TextOrNull), ("root", Arg::TextOrNull), ("bg", Arg::Bool)] },
    OpSpec { op: "hubcost_settle", phase: Phase::After, args: &[("tool_use_id", Arg::TextOrNull)] },
    OpSpec { op: "touch_seen", phase: Phase::After, args: &[("path", Arg::Text)] },
    OpSpec { op: "chat_delivery_publish", phase: Phase::After, args: &[("path", Arg::Text), ("entry", Arg::Json)] },
    OpSpec { op: "chat_delivery_spend", phase: Phase::After, args: &[("moves", Arg::Json)] },
    OpSpec { op: "saecho_sweep", phase: Phase::After, args: &[("agent_id", Arg::Text), ("chat_dir", Arg::Text), ("session_id", Arg::Json), ("transcript_path", Arg::TextOrNull), ("agent_transcript_path", Arg::TextOrNull), ("seat", Arg::Text)] },
    OpSpec { op: "subagent_tombstone", phase: Phase::After, args: &[("agent", Arg::Text), ("chat_dir", Arg::Text), ("session", Arg::Text)] },
    OpSpec { op: "stopreply_latch", phase: Phase::After, args: &[("path", Arg::Text), ("digest", Arg::Text)] },
    OpSpec { op: "turn_close", phase: Phase::After, args: &[("session", Arg::Json), ("at", Arg::Json), ("failure", Arg::Json)] },
    OpSpec { op: "clear_tools", phase: Phase::After, args: &[("session", Arg::Json), ("at", Arg::Json)] },
    OpSpec { op: "tool_open", phase: Phase::After, args: &[("session", Arg::Json), ("tool", Arg::Text), ("tool_id", Arg::Text), ("at", Arg::Json)] },
    OpSpec { op: "tool_close", phase: Phase::After, args: &[("session", Arg::Json), ("tool", Arg::Text), ("tool_id", Arg::Text)] },
    OpSpec { op: "turn_open", phase: Phase::After, args: &[("payload", Arg::Json), ("at", Arg::Json)] },
    OpSpec { op: "post_record", phase: Phase::After, args: &[("payload", Arg::Json), ("at", Arg::Json), ("home", Arg::TextOrNull)] },
    OpSpec { op: "directives_bind", phase: Phase::After, args: &[("seat", Arg::Text), ("session", Arg::Text), ("home", Arg::TextOrNull)] },
    OpSpec { op: "hooktext_teach", phase: Phase::After, args: &[("session", Arg::Text), ("kind", Arg::Text), ("home", Arg::TextOrNull)] },
    OpSpec { op: "refocus_turns", phase: Phase::After, args: &[("session", Arg::Text), ("turns", Arg::Int)] },
    OpSpec { op: "mood_ask_mark", phase: Phase::After, args: &[("state_dir", Arg::Text), ("seat", Arg::Text), ("now", Arg::Json)] },
    OpSpec { op: "mood_blocker_write", phase: Phase::After, args: &[("seat", Arg::Text), ("blocker", Arg::Text)] },
    OpSpec { op: "stoppaused_latch", phase: Phase::After, args: &[("path", Arg::Text), ("mark", Arg::Text)] },
    OpSpec { op: "beacon_latch", phase: Phase::After, args: &[("path", Arg::Text), ("state", Arg::Text), ("epoch", Arg::Text)] },
    OpSpec { op: "mood_latch", phase: Phase::After, args: &[("path", Arg::Text), ("epoch", Arg::Text)] },
    OpSpec { op: "inbox_latch", phase: Phase::After, args: &[("path", Arg::Text), ("ids", Arg::Json), ("seat", Arg::Text), ("session", Arg::TextOrNull), ("whole", Arg::Json)] },
    OpSpec { op: "held_latch", phase: Phase::After, args: &[("path", Arg::Text), ("kept", Arg::Texts)] },
    OpSpec { op: "sensorgate_log", phase: Phase::After, args: &[("row", Arg::Json)] },
    OpSpec { op: "pk_event", phase: Phase::After, args: &[("verb", Arg::Text), ("target", Arg::Text), ("summary", Arg::Text), ("actor", Arg::TextOrNull)] },
    OpSpec { op: "stopreads_line", phase: Phase::After, args: &[("line", Arg::Text)] },
    OpSpec { op: "sessionstart_join", phase: Phase::After, args: &[("seat", Arg::Text), ("session", Arg::Text), ("request", Arg::Json)] },
    OpSpec { op: "sessionstart_boundary", phase: Phase::After, args: &[("session", Arg::Text), ("source", Arg::TextOrNull), ("pane", Arg::TextOrNull), ("epoch", Arg::Json), ("resume", Arg::Json)] },
    OpSpec { op: "keep_goal_cursor", phase: Phase::After, args: &[("session", Arg::Text), ("cursor", Arg::Json)] },
    OpSpec { op: "consume_nag", phase: Phase::After, args: &[("session", Arg::Text), ("dev", Arg::Int), ("ino", Arg::Int), ("size", Arg::Int), ("mtime_ns", Arg::Int)] },
    OpSpec { op: "commit_skill_receipt", phase: Phase::After, args: &[("session", Arg::Text), ("identity", Arg::Text), ("skills", Arg::Texts)] },
    OpSpec { op: "sensor_log", phase: Phase::After, args: &[("row", Arg::Json)] },
    OpSpec { op: "intent_append", phase: Phase::After, args: &[("text", Arg::Text), ("session", Arg::TextOrNull)] },
    OpSpec { op: "friction_record", phase: Phase::After, args: &[("guard", Arg::Text), ("reason", Arg::Text), ("session", Arg::TextOrNull), ("facts", Arg::Json)] },
    OpSpec { op: "spawn_reservation", phase: Phase::After, args: &[("id", Arg::Text)] },
    OpSpec { op: "compactend_nag", phase: Phase::After, args: &[("session", Arg::Text), ("text", Arg::Text)] },
    OpSpec { op: "reflex_latch", phase: Phase::After, args: &[("session", Arg::Text), ("latch", Arg::Json)] },
    OpSpec { op: "greeted_mark", phase: Phase::After, args: &[("day", Arg::Text), ("ts", Arg::Text)] },
    OpSpec { op: "prompt_census_record", phase: Phase::After, args: &[("text", Arg::Text)] },
    OpSpec { op: "keeper_nag_mark", phase: Phase::After, args: &[("seat", Arg::Text), ("session", Arg::Text), ("count", Arg::Int)] },
    OpSpec { op: "panecustody_record", phase: Phase::After, args: &[("seat", Arg::Text), ("pane", Arg::Text), ("text", Arg::TextOrNull), ("now", Arg::Json)] },
    OpSpec { op: "ownerask_publish", phase: Phase::After, args: &[("seat", Arg::Text), ("doc", Arg::Json)] },
    OpSpec { op: "inject_seen_save", phase: Phase::After, args: &[("session", Arg::Text), ("state", Arg::Json), ("home", Arg::TextOrNull)] },
    OpSpec { op: "keeper_state_write", phase: Phase::After, args: &[("seat", Arg::Text), ("state", Arg::Json)] },
    OpSpec { op: "keeper_result_write", phase: Phase::After, args: &[("path", Arg::Text), ("body", Arg::Text)] },
    OpSpec { op: "seatlive_memo_write", phase: Phase::After, args: &[("state_dir", Arg::Text), ("seat", Arg::Text), ("doc", Arg::Json)] },
    OpSpec { op: "seatlive_mood_write", phase: Phase::After, args: &[("state_dir", Arg::Text), ("seat", Arg::Text), ("doc", Arg::Json)] },
    OpSpec { op: "tail_snapshot_write", phase: Phase::After, args: &[("path", Arg::Text), ("doc", Arg::Json)] },
    OpSpec { op: "replyresolve_snapshot_write", phase: Phase::After, args: &[("path", Arg::Text), ("doc", Arg::Json)] },
    OpSpec { op: "firelog_append", phase: Phase::After, args: &[("seat", Arg::Text), ("line", Arg::Text), ("home", Arg::TextOrNull)] },
    OpSpec { op: "swallow_log", phase: Phase::After, args: &[("where", Arg::Text), ("exc", Arg::Text), ("msg", Arg::Text)] },
    OpSpec { op: "endturn_hint_spend", phase: Phase::After, args: &[("session", Arg::Text), ("id", Arg::Text), ("tool", Arg::Text)] },
    // An edit-check finding shown on an answer: the settlement moves the session's delivered cursor past it.
    OpSpec { op: "editcheck_spend", phase: Phase::After, args: &[("session", Arg::Text), ("offset", Arg::Text)] },
    OpSpec { op: "saiddone_record", phase: Phase::After, args: &[("seat", Arg::Text), ("rows", Arg::Json), ("state", Arg::Json)] },
    OpSpec { op: "whisper_after", phase: Phase::After, args: &[("rendered", Arg::Json)] },
    OpSpec { op: "memory_stamp_write", phase: Phase::Claim, args: &[("path", Arg::Text), ("expect", Arg::TextOrNull), ("text", Arg::Text)] },
    // PreCompact's capture and a carried fold's consumption, written once the answer has left (crate::powercompact).
    OpSpec { op: "powercompact_precompact", phase: Phase::After, args: &[("capture", Arg::Json)] },
    OpSpec { op: "powercompact_consume", phase: Phase::After, args: &[("session", Arg::Text), ("key", Arg::Text), ("holder", Arg::Text)] },
    // A SessionStart(compact) fold's score row, written as its one terminal row once the answer reached the seat.
    OpSpec { op: "powercompact_score", phase: Phase::After, args: &[("row", Arg::Json), ("transcript", Arg::Text)] },
    OpSpec { op: "powercompact_incident", phase: Phase::After, args: &[("session", Arg::Text), ("epoch", Arg::Text), ("attempt", Arg::Text), ("witness_sha", Arg::Text), ("seat", Arg::Text)] },
    OpSpec { op: "powercompact_rules", phase: Phase::After, args: &[("session", Arg::Text), ("rules", Arg::Json), ("generation", Arg::Int), ("first_turn", Arg::Json)] },
    OpSpec { op: "turn_door", phase: Phase::After, args: &[("chat_dir", Arg::Text), ("latch", Arg::Text), ("cursor", Arg::Json), ("verb", Arg::Text), ("message", Arg::Json), ("seat", Arg::Text), ("session", Arg::Text)] },
];

/// Look up a declared effect op in the closed table.
pub fn spec(op: &str) -> Option<&'static OpSpec> {
    DECLARED_EFFECTS.iter().find(|entry| entry.op == op)
}

/// Return any op names in `ops` that are absent from [`DECLARED_EFFECTS`].
pub fn undeclared(ops: &[String]) -> Vec<&str> {
    ops.iter()
        .filter(|op| spec(op).is_none())
        .map(String::as_str)
        .collect()
}

/// Typed validation error for undeclared effect ops or malformed arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectError {
    NotObject,
    UnknownEffectKey(String),
    MissingOp,
    UndeclaredOp(String),
    ArgsNotObject(String),
    UnknownArg { op: String, arg: String },
    MissingArg { op: String, arg: String },
    InvalidArgType { op: String, arg: String, expected: Arg },
    UndeclaredByRule { op: String },
}

impl fmt::Display for EffectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotObject => f.write_str("effect must be an {op, args} object"),
            Self::UnknownEffectKey(key) => write!(f, "effect has unknown key {key:?}"),
            Self::MissingOp => f.write_str("effect op must be a string"),
            Self::UndeclaredOp(op) => write!(f, "{op:?} is not a declared host effect op"),
            Self::ArgsNotObject(op) => write!(f, "{op}.args must be a JSON object"),
            Self::UnknownArg { op, arg } => write!(f, "{op}.args has unknown key {arg:?}"),
            Self::MissingArg { op, arg } => write!(f, "{op}.args is missing required key {arg:?}"),
            Self::InvalidArgType { op, arg, expected } => {
                write!(f, "{op}.args.{arg} does not match expected type {expected:?}")
            }
            Self::UndeclaredByRule { op } => {
                write!(f, "rule emitted effect {op:?} not declared in its descriptor")
            }
        }
    }
}

impl std::error::Error for EffectError {}

/// One validated effect ready for journaling and execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValidatedEffect {
    pub op: String,
    pub args: Map<String, Value>,
}

impl ValidatedEffect {
    pub fn phase(&self) -> Phase {
        spec(&self.op).map_or(Phase::After, |s| s.phase)
    }

    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("op".into(), Value::String(self.op.clone()));
        map.insert("args".into(), Value::Object(self.args.clone()));
        Value::Object(map)
    }

    /// Validate a JSON `{op, args}` value against [`DECLARED_EFFECTS`].
    pub fn from_value(value: &Value) -> Result<Self, EffectError> {
        let map = value.as_object().ok_or(EffectError::NotObject)?;
        for key in map.keys() {
            if key != "op" && key != "args" {
                return Err(EffectError::UnknownEffectKey(key.clone()));
            }
        }
        let op = map
            .get("op")
            .and_then(Value::as_str)
            .ok_or(EffectError::MissingOp)?;
        let args = map
            .get("args")
            .and_then(Value::as_object)
            .ok_or_else(|| EffectError::ArgsNotObject(op.to_string()))?;
        Self::validate_parts(op, args)
    }

    /// Validate a host [`HostEffect`] against [`DECLARED_EFFECTS`].
    pub fn from_host_effect(effect: &HostEffect) -> Result<Self, EffectError> {
        let args = effect
            .args
            .as_object()
            .ok_or_else(|| EffectError::ArgsNotObject(effect.op.clone()))?;
        Self::validate_parts(&effect.op, args)
    }

    fn validate_parts(op: &str, args: &Map<String, Value>) -> Result<Self, EffectError> {
        let op_spec = spec(op).ok_or_else(|| EffectError::UndeclaredOp(op.to_string()))?;
        for key in args.keys() {
            if !op_spec.args.iter().any(|(name, _)| name == key) {
                return Err(EffectError::UnknownArg {
                    op: op.to_string(),
                    arg: key.clone(),
                });
            }
        }
        for (name, kind) in op_spec.args {
            let val = args.get(*name).ok_or_else(|| EffectError::MissingArg {
                op: op.to_string(),
                arg: (*name).to_string(),
            })?;
            if !arg_matches(*kind, val) {
                return Err(EffectError::InvalidArgType {
                    op: op.to_string(),
                    arg: (*name).to_string(),
                    expected: *kind,
                });
            }
        }
        Ok(Self {
            op: op.to_string(),
            args: args.clone(),
        })
    }
}

fn arg_matches(kind: Arg, val: &Value) -> bool {
    match (kind, val) {
        (Arg::Text, Value::String(s)) => !s.is_empty(),
        (Arg::TextOrNull, Value::String(_) | Value::Null) => true,
        (Arg::Int, Value::Number(n)) => n.is_i64(),
        (Arg::Texts, Value::Array(items)) => {
            !items.is_empty()
                && items
                    .iter()
                    .all(|item| item.as_str().is_some_and(|s| !s.is_empty()))
        }
        (Arg::Bool, Value::Bool(_)) => true,
        (Arg::Json, _) => true,
        _ => false,
    }
}

/// Validate a rule's emitted effects against both [`DECLARED_EFFECTS`] and `descriptor_effects`.
pub fn validate_for_rule(
    effects: &[HostEffect],
    descriptor_effects: &[String],
) -> Result<Vec<ValidatedEffect>, EffectError> {
    let mut out = Vec::with_capacity(effects.len());
    for effect in effects {
        let validated = ValidatedEffect::from_host_effect(effect)?;
        if !descriptor_effects.iter().any(|name| name == &validated.op) {
            return Err(EffectError::UndeclaredByRule { op: validated.op });
        }
        out.push(validated);
    }
    Ok(out)
}

/// Whether a verdict is a rule's deferral (`not_moved:` reason).
pub fn is_not_moved(verdict: &RuleVerdict) -> bool {
    matches!(
        verdict,
        RuleVerdict::CannotDecide {
            fault: Fault::Rule,
            why
        } if why.starts_with(NOT_MOVED_PREFIX)
    )
}

/// Assemble a call's committable effect batch in chain order. A rule that could not decide (a deferral included)
/// commits nothing; every other rule's effects stand, as its verdict does.
pub fn batch_of(answers: &[RuleAnswer]) -> Result<Vec<ValidatedEffect>, EffectError> {
    let mut effects = Vec::new();
    for answer in answers {
        if matches!(answer.verdict, RuleVerdict::CannotDecide { .. }) {
            continue;
        }
        for effect in &answer.effects {
            effects.push(ValidatedEffect::from_host_effect(effect)?);
        }
    }
    Ok(effects)
}

/// Idempotency key for one effect inside a call's batch.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Receipt {
    pub call_id: String,
    pub index: usize,
}

impl Receipt {
    pub fn key(&self) -> String {
        format!("{}#{}", self.call_id, self.index)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    Now,
    Already,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SinkError {
    Transient(String),
    Conflict(String),
}

impl fmt::Display for SinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transient(why) => write!(f, "transient sink error: {why}"),
            Self::Conflict(why) => write!(f, "sink conflict: {why}"),
        }
    }
}

impl std::error::Error for SinkError {}

/// Sink contract: `apply` must be idempotent on `(call_id, index)`.
pub trait Sink: Send + Sync {
    fn apply(&self, receipt: &Receipt, effect: &ValidatedEffect) -> Result<Applied, SinkError>;

    /// One settled answer's `Phase::After` effect, applied once its answer has left ([`EffectExecutor::apply_after`]).
    fn settle(&self, receipt: &Receipt, effect: &ValidatedEffect) -> Result<Applied, SinkError> {
        self.apply(receipt, effect)
    }

    fn acknowledge(&self, _receipt: &Receipt, _effect: &ValidatedEffect) -> Result<(), SinkError> {
        Ok(())
    }
}

/// A committed batch as held in the journal.
#[derive(Debug, Clone, PartialEq)]
pub struct Committed {
    pub call_id: String,
    pub answer: Value,
    pub effects: Vec<ValidatedEffect>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Commit {
    Fresh(Committed),
    Recorded(Committed),
}

impl Commit {
    pub fn committed(&self) -> &Committed {
        match self {
            Self::Fresh(batch) | Self::Recorded(batch) => batch,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitError {
    Claimed { index: usize, why: String },
    Unresolved { index: usize, why: String },
    Invalid(String),
    Io(String),
}

impl fmt::Display for CommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Claimed { index, why } => write!(f, "claim #{index} conflicted: {why}"),
            Self::Unresolved { index, why } => write!(f, "claim #{index} unresolved: {why}"),
            Self::Invalid(why) => write!(f, "invalid commit: {why}"),
            Self::Io(why) => write!(f, "journal io error: {why}"),
        }
    }
}

impl std::error::Error for CommitError {}

/// Per-effect execution state reconstructed from the WAL journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Queued,
    Done,
    Failing { attempts: u64, last: String },
    Conflict(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attempt {
    Intent,
    Committed,
    Aborted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Intent,
    Committed,
    Aborted,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    pub batches: u64,
    pub done: u64,
    pub queued: u64,
    pub failures: u64,
    pub conflicts: u64,
    pub intents: u64,
    pub aborted: u64,
    pub torn: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resolved {
    pub committed: u64,
    pub aborted: u64,
    pub unresolved: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Compacted {
    pub dropped: u64,
    pub kept: u64,
    pub stamped: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ran {
    pub applied: u64,
    pub already: u64,
    pub failed: u64,
    pub conflicts: u64,
}

/// Persisted WAL journal row (preserves unknown fields across round-trips).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalRow {
    rec: String,
    #[serde(default)]
    call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    answer: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effects: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    why: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gen: Option<u64>,
    #[serde(default, flatten)]
    extra: BTreeMap<String, Value>,
}

impl JournalRow {
    fn new(rec: &str, call_id: &str) -> Self {
        Self {
            rec: rec.to_string(),
            call_id: call_id.to_string(),
            at: None,
            answer: None,
            effects: None,
            index: None,
            why: None,
            gen: None,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Default)]
struct Seen {
    offset: u64,
    ident: Option<(u64, u64)>,
    gen: u64,
    calls: BTreeMap<String, (Committed, Status)>,
    aborts: BTreeMap<String, String>,
    order: Vec<String>,
    states: BTreeMap<(String, usize), State>,
    failures: u64,
    torn: u64,
}

impl Seen {
    /// One committed call's effects with their states; none for a call not committed.
    fn effects_of(&self, call_id: &str) -> Vec<(Receipt, ValidatedEffect, State)> {
        let Some((batch, Status::Committed)) = self.calls.get(call_id) else {
            return Vec::new();
        };
        let state = |index: usize| self.states.get(&(call_id.to_string(), index)).cloned();
        batch
            .effects
            .iter()
            .enumerate()
            .map(|(index, effect)| {
                let receipt = Receipt { call_id: call_id.to_string(), index };
                (receipt, effect.clone(), state(index).unwrap_or(State::Queued))
            })
            .collect()
    }

    /// Take every whole line of `bytes` (read from `offset` on) and stand past the last one; a torn line is counted.
    fn take_lines(&mut self, bytes: &[u8]) {
        let whole = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |at| at + 1);
        for line in bytes[..whole].split(|b| *b == b'\n') {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            match json::decode::<JournalRow>(line) {
                Ok(row) => self.take(&row),
                Err(_) => self.torn += 1,
            }
        }
        self.offset += whole as u64;
    }

    fn take(&mut self, row: &JournalRow) {
        if row.rec == GENERATION_REC {
            if let Some(g) = row.gen {
                self.gen = self.gen.max(g);
            }
            return;
        }
        if row.call_id.is_empty() {
            self.torn += 1;
            return;
        }
        let status = match row.rec.as_str() {
            "batch" => Some(Status::Committed),
            "intent" => Some(Status::Intent),
            _ => None,
        };
        if let Some(status) = status {
            let parsed = row
                .effects
                .as_ref()
                .map(|items| {
                    items
                        .iter()
                        .map(ValidatedEffect::from_value)
                        .collect::<Result<Vec<_>, _>>()
                });
            let (Some(Ok(effects)), Some(answer)) = (parsed, row.answer.as_ref()) else {
                self.torn += 1;
                return;
            };
            if self
                .calls
                .get(&row.call_id)
                .is_some_and(|(_, held)| *held != Status::Aborted)
            {
                return;
            }
            if let Some((old, _)) = self.calls.get(&row.call_id) {
                for index in 0..old.effects.len() {
                    self.states.remove(&(row.call_id.clone(), index));
                }
            } else {
                self.order.push(row.call_id.clone());
            }
            for index in 0..effects.len() {
                self.states
                    .insert((row.call_id.clone(), index), State::Queued);
            }
            let batch = Committed {
                call_id: row.call_id.clone(),
                answer: answer.clone(),
                effects,
            };
            self.calls.insert(row.call_id.clone(), (batch, status));
            return;
        }
        if row.rec == "committed" || row.rec == "aborted" {
            if let Some((_, held)) = self.calls.get_mut(&row.call_id) {
                if *held == Status::Intent {
                    *held = if row.rec == "committed" {
                        Status::Committed
                    } else {
                        Status::Aborted
                    };
                    if row.rec == "aborted" {
                        self.aborts
                            .insert(row.call_id.clone(), row.why.clone().unwrap_or_default());
                    }
                }
            }
            return;
        }
        let Some(index) = row.index else {
            return;
        };
        let why = row.why.clone().unwrap_or_default();
        if row.rec == "failed" {
            self.failures += 1;
        }
        let Some(state) = self.states.get_mut(&(row.call_id.clone(), index)) else {
            return;
        };
        *state = match (row.rec.as_str(), &*state) {
            (_, State::Done) | ("done", _) => State::Done,
            ("conflict", _) => State::Conflict(why),
            ("failed", State::Failing { attempts, .. }) => State::Failing {
                attempts: attempts + 1,
                last: why,
            },
            ("failed", _) => State::Failing {
                attempts: 1,
                last: why,
            },
            (_, existing) => existing.clone(),
        };
    }
}

/// WAL-backed effects executor using `fleetd_infra::fs::LockGuard` and atomic writes.
pub struct EffectExecutor {
    path: PathBuf,
    append_lock: PathBuf,
    commit_lock: PathBuf,
    sink: Arc<dyn Sink>,
    config: EffectsConfig,
    seen: Mutex<Seen>,
    compacted: AtomicU64,
    read: AtomicU64,
}

impl EffectExecutor {
    pub fn open(
        journal: impl Into<PathBuf>,
        sink: Arc<dyn Sink>,
        config: EffectsConfig,
    ) -> Self {
        let path = journal.into();
        let append_lock = with_suffix(&path, ".lock");
        let commit_lock = with_suffix(&path, ".commit.lock");
        Self {
            path,
            append_lock,
            commit_lock,
            sink,
            config,
            seen: Mutex::new(Seen::default()),
            compacted: AtomicU64::new(0),
            read: AtomicU64::new(0),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn config(&self) -> &EffectsConfig {
        &self.config
    }

    /// Bytes this executor has read from its journal since it opened: every refresh's tail and generation probe, every
    /// compaction's whole read, and each append's one-byte look at the file's end. A settle's cost is this delta.
    pub fn bytes_read(&self) -> u64 {
        self.read.load(Ordering::Relaxed)
    }

    /// Calls the in-memory index holds, as of the last refresh (a settle walks no more than these).
    pub fn held_calls(&self) -> usize {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).calls.len()
    }

    fn now_epoch() -> f64 {
        UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64)
    }

    fn append(&self, row: &JournalRow) -> Result<(), String> {
        let _guard = self.config.acquire_lock(&self.append_lock)?;
        let mut line = serde_json::to_vec(row).map_err(io_err)?;
        line.push(b'\n');
        ensure_parent(&self.path)?;
        let created = match fs::symlink_metadata(&self.path) {
            Ok(_) => false,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
            Err(err) => return Err(io_err(err)),
        };
        let mut opts = OpenOptions::new();
        opts.create(true)
            .read(true)
            .append(true)
            .mode(self.config.file_mode);
        let mut file = fleetd_infra::fs::open_no_follow(&self.path, &mut opts, true)
            .map_err(io_err)?;
        let meta = file.metadata().map_err(io_err)?;
        if !meta.is_file() {
            return Err("effect journal is not a regular file".to_owned());
        }
        let len = meta.len();
        if len > 0 {
            let mut last = [0u8; 1];
            file.seek(SeekFrom::Start(len - 1)).map_err(io_err)?;
            file.read_exact(&mut last).map_err(io_err)?;
            self.read.fetch_add(1, Ordering::Relaxed);
            if last[0] != b'\n' {
                line.insert(0, b'\n');
            }
        }
        file.write_all(&line).map_err(io_err)?;
        file.sync_all().map_err(io_err)?;
        if created {
            sync_parent_dir(&self.path)?;
        }
        Ok(())
    }

    fn generation_of(&self, file: &mut File) -> Result<u64, String> {
        let probe = self.config.generation_probe_bytes.max(64);
        let mut head = vec![0u8; probe];
        file.seek(SeekFrom::Start(0)).map_err(io_err)?;
        let mut got = 0;
        while got < head.len() {
            match file.read(&mut head[got..]).map_err(io_err)? {
                0 => break,
                n => got += n,
            }
        }
        self.read.fetch_add(got as u64, Ordering::Relaxed);
        let Some(end) = head[..got].iter().position(|b| *b == b'\n') else {
            return Ok(0);
        };
        let parsed: Option<JournalRow> = json::decode(&head[..end]).ok();
        Ok(parsed
            .filter(|r| r.rec == GENERATION_REC)
            .and_then(|r| r.gen)
            .unwrap_or(0))
    }

    fn refresh(&self) -> Result<std::sync::MutexGuard<'_, Seen>, String> {
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        let mut file = match fleetd_infra::fs::open_no_follow(
            &self.path,
            OpenOptions::new().read(true),
            true,
        ) {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(seen),
            Err(err) => return Err(io_err(err)),
        };
        let meta = file.metadata().map_err(io_err)?;
        if !meta.is_file() {
            return Err("effect journal is not a regular file".to_owned());
        }
        let ident = (meta.dev(), meta.ino());
        let gen = self.generation_of(&mut file)?;
        let replaced = seen.ident.is_some_and(|held| held != ident)
            || seen.gen != gen
            || meta.len() < seen.offset;
        if replaced {
            *seen = Seen::default();
        }
        seen.ident = Some(ident);
        seen.gen = gen;
        file.seek(SeekFrom::Start(seen.offset)).map_err(io_err)?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail).map_err(io_err)?;
        self.read.fetch_add(tail.len() as u64, Ordering::Relaxed);
        seen.take_lines(&tail);
        Ok(seen)
    }

    /// Return the committed batch for `call_id`, if already committed.
    pub fn recorded(&self, call_id: &str) -> Result<Option<Committed>, String> {
        let seen = self.refresh()?;
        Ok(seen
            .calls
            .get(call_id)
            .filter(|(_, status)| *status == Status::Committed)
            .map(|(batch, _)| batch.clone()))
    }

    /// Return the latest attempt status of `call_id`.
    pub fn attempt(&self, call_id: &str) -> Result<Option<Attempt>, String> {
        let seen = self.refresh()?;
        Ok(seen.calls.get(call_id).map(|(_, status)| match status {
            Status::Intent => Attempt::Intent,
            Status::Committed => Attempt::Committed,
            Status::Aborted => Attempt::Aborted,
        }))
    }

    /// Resume a prior committed or unsettled-intent call before re-evaluating rules.
    pub fn resume(&self, call_id: &str) -> Result<Option<Commit>, CommitError> {
        if call_id.is_empty() {
            return Ok(None);
        }
        let _guard = self
            .config
            .acquire_lock(&self.commit_lock)
            .map_err(CommitError::Io)?;
        let held = self
            .refresh()
            .map_err(CommitError::Io)?
            .calls
            .get(call_id)
            .cloned();
        match held {
            Some((batch, Status::Committed)) => Ok(Some(Commit::Recorded(batch))),
            Some((batch, Status::Intent)) => {
                self.settle(batch).map(|b| Some(Commit::Recorded(b)))
            }
            Some((_, Status::Aborted)) | None => Ok(None),
        }
    }

    /// Commit `answer` and ordered `effects` under `call_id` before publishing `answer`.
    /// Runs any `Phase::Claim` effect inside the commit after the `intent` row is durable.
    pub fn commit(
        &self,
        call_id: &str,
        answer: &Value,
        effects: &[ValidatedEffect],
    ) -> Result<Commit, CommitError> {
        if call_id.is_empty() {
            return Err(CommitError::Invalid(
                "commit requires a non-empty call_id".into(),
            ));
        }
        let claims = claims_of(effects)?;
        let _guard = self
            .config
            .acquire_lock(&self.commit_lock)
            .map_err(CommitError::Io)?;
        let held = self
            .refresh()
            .map_err(CommitError::Io)?
            .calls
            .get(call_id)
            .cloned();
        match held {
            Some((batch, Status::Committed)) => return Ok(Commit::Recorded(batch)),
            Some((batch, Status::Intent)) => return self.settle(batch).map(Commit::Recorded),
            Some((_, Status::Aborted)) | None => {}
        }
        let rec_name = if claims.is_empty() { "batch" } else { "intent" };
        let mut row = JournalRow::new(rec_name, call_id);
        row.at = Some(Self::now_epoch());
        row.answer = Some(answer.clone());
        row.effects = Some(effects.iter().map(ValidatedEffect::to_value).collect());
        self.append(&row).map_err(CommitError::Io)?;
        let batch = Committed {
            call_id: call_id.to_string(),
            answer: answer.clone(),
            effects: effects.to_vec(),
        };
        if claims.is_empty() {
            return Ok(Commit::Fresh(batch));
        }
        self.settle(batch).map(Commit::Fresh)
    }

    fn settle(&self, batch: Committed) -> Result<Committed, CommitError> {
        let claims = claims_of(&batch.effects)?;
        for at in &claims {
            let receipt = Receipt {
                call_id: batch.call_id.clone(),
                index: *at,
            };
            match self.sink.apply(&receipt, &batch.effects[*at]) {
                Ok(_) => {}
                Err(SinkError::Conflict(why)) => {
                    let mut aborted = JournalRow::new("aborted", &batch.call_id);
                    aborted.at = Some(Self::now_epoch());
                    aborted.why = Some(why.clone());
                    self.append(&aborted).map_err(CommitError::Io)?;
                    return Err(CommitError::Claimed { index: *at, why });
                }
                Err(SinkError::Transient(why)) => {
                    return Err(CommitError::Unresolved { index: *at, why });
                }
            }
            let mut done = JournalRow::new("done", &batch.call_id);
            done.index = Some(*at);
            self.append(&done).map_err(CommitError::Io)?;
        }
        let mut committed = JournalRow::new("committed", &batch.call_id);
        committed.at = Some(Self::now_epoch());
        self.append(&committed).map_err(CommitError::Io)?;
        for at in claims {
            let _ = self.sink.acknowledge(
                &Receipt {
                    call_id: batch.call_id.clone(),
                    index: at,
                },
                &batch.effects[at],
            );
        }
        Ok(batch)
    }

    /// Settle all unsettled `Intent` rows found in the journal (restart recovery).
    pub fn resolve(&self) -> Result<Resolved, String> {
        let _guard = self.config.acquire_lock(&self.commit_lock)?;
        let open: Vec<Committed> = {
            let seen = self.refresh()?;
            seen.calls
                .values()
                .filter(|(_, status)| *status == Status::Intent)
                .map(|(batch, _)| batch.clone())
                .collect()
        };
        let mut resolved = Resolved::default();
        for batch in open {
            match self.settle(batch) {
                Ok(_) => resolved.committed += 1,
                Err(CommitError::Claimed { .. }) => resolved.aborted += 1,
                Err(CommitError::Unresolved { .. }) => resolved.unresolved += 1,
                Err(err) => return Err(err.to_string()),
            }
        }
        Ok(resolved)
    }

    /// Record one effect's state transition (`done`, `failed`, `conflict`).
    pub fn mark(
        &self,
        call_id: &str,
        index: usize,
        rec: &str,
        why: Option<&str>,
    ) -> Result<(), String> {
        let mut row = JournalRow::new(rec, call_id);
        row.index = Some(index);
        row.why = why.map(str::to_string);
        self.append(&row)
    }

    /// Return all effects of all committed batches and their states in journal order.
    pub fn states(&self) -> Result<Vec<(Receipt, ValidatedEffect, State)>, String> {
        let seen = self.refresh()?;
        Ok(seen.order.iter().flat_map(|call_id| seen.effects_of(call_id)).collect())
    }

    /// Return only queued or failing effects of committed batches.
    pub fn pending(&self) -> Result<Vec<(Receipt, ValidatedEffect, State)>, String> {
        Ok(self
            .states()?
            .into_iter()
            .filter(|(_, _, state)| matches!(state, State::Queued | State::Failing { .. }))
            .collect())
    }

    /// Run queued/failing `Phase::After` effects in order, idempotently on `(call_id, index)`: one call's (`Some`, a settle, which reads that call alone) or every committed call's (`None`, the start).
    pub fn run(&self, call_id: Option<&str>) -> Result<Ran, String> {
        let mut ran = Ran::default();
        let mut halted: BTreeSet<String> = BTreeSet::new();
        let owed = match call_id {
            Some(id) => self.refresh()?.effects_of(id),
            None => self.states()?,
        };
        for (receipt, effect, state) in owed {
            if halted.contains(&receipt.call_id) {
                continue;
            }
            if matches!(state, State::Done | State::Conflict(_)) {
                continue;
            }
            match self.sink.apply(&receipt, &effect) {
                Ok(applied) => {
                    self.mark(&receipt.call_id, receipt.index, "done", None)?;
                    match applied {
                        Applied::Now => ran.applied += 1,
                        Applied::Already => ran.already += 1,
                    }
                }
                Err(SinkError::Transient(why)) => {
                    self.mark(&receipt.call_id, receipt.index, "failed", Some(&why))?;
                    ran.failed += 1;
                    halted.insert(receipt.call_id);
                }
                Err(SinkError::Conflict(why)) => {
                    self.mark(&receipt.call_id, receipt.index, "conflict", Some(&why))?;
                    ran.conflicts += 1;
                }
            }
        }
        if let Some(now) = self.compact_due().then(UtcTimestamp::now).flatten() {
            self.compact(now)?;
        }
        Ok(ran)
    }

    /// Apply one answered call's `Phase::After` effects in order, once its answer has left (crate::settle), through the sink's [`Sink::settle`]: the duty settles a call once, so no receipt ledger stands behind them.
    pub fn apply_after(
        &self,
        call_id: &str,
        effects: &[ValidatedEffect],
        skip: &dyn Fn(&ValidatedEffect) -> bool,
    ) -> Result<Ran, String> {
        let mut ran = Ran::default();
        for (index, effect) in effects.iter().enumerate() {
            if effect.phase() != Phase::After || skip(effect) {
                continue;
            }
            let receipt = Receipt { call_id: call_id.to_string(), index };
            match self.sink.settle(&receipt, effect) {
                Ok(Applied::Now) => ran.applied += 1,
                Ok(Applied::Already) => ran.already += 1,
                Err(SinkError::Transient(_)) => {
                    ran.failed += 1;
                    break;
                }
                Err(SinkError::Conflict(_)) => ran.conflicts += 1,
            }
        }
        if let Some(now) = self.compact_due().then(UtcTimestamp::now).flatten() {
            self.compact(now)?;
        }
        Ok(ran)
    }

    /// Summary counts of batches, effects, intents, aborts, failures, conflicts, and torn lines.
    pub fn counts(&self) -> Result<Counts, String> {
        let mut counts = {
            let seen = self.refresh()?;
            let mut c = Counts {
                failures: seen.failures,
                torn: seen.torn,
                ..Counts::default()
            };
            for (_, status) in seen.calls.values() {
                match status {
                    Status::Committed => c.batches += 1,
                    Status::Intent => c.intents += 1,
                    Status::Aborted => c.aborted += 1,
                }
            }
            c
        };
        for (_, _, state) in self.states()? {
            match state {
                State::Done => counts.done += 1,
                State::Queued | State::Failing { .. } => counts.queued += 1,
                State::Conflict(_) => counts.conflicts += 1,
            }
        }
        Ok(counts)
    }

    /// Whether compaction is warranted based on configured minimum bytes and last compacted size.
    pub fn compact_due(&self) -> bool {
        let len = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        len >= self
            .config
            .compact_min_bytes
            .max(2 * self.compacted.load(Ordering::Relaxed))
    }

    /// Atomically compact terminal calls older than `config.retain_secs` as of `now`.
    pub fn compact(&self, now: UtcTimestamp) -> Result<Option<Compacted>, String> {
        let now_s = now.as_unix_f64();
        let len = match fs::symlink_metadata(&self.path) {
            Ok(meta) => meta.len(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(io_err(err)),
        };
        let _commit_guard = match LockGuard::try_exclusive(&self.commit_lock) {
            Ok(guard) => guard,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            Err(err) => return Err(io_err(err)),
        };
        let _append_guard = self.config.acquire_lock(&self.append_lock)?;
        let raw = fleetd_infra::fs::read_regular(&self.path).map_err(io_err)?;
        self.read.fetch_add(raw.len() as u64, Ordering::Relaxed);
        let whole = raw
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |at| at + 1);
        let mut rows: Vec<(String, &[u8], Option<JournalRow>)> = Vec::new();
        let mut seen = Seen::default();
        let mut gen = 0u64;
        let mut terminal: BTreeMap<String, (Option<f64>, usize)> = BTreeMap::new();
        for line in raw[..whole].split(|b| *b == b'\n') {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let Ok(row) = json::decode::<JournalRow>(line) else {
                continue;
            };
            if row.rec == GENERATION_REC {
                gen = gen.max(row.gen.unwrap_or(0));
                continue;
            }
            if row.call_id.is_empty() {
                continue;
            }
            let call_id = row.call_id.clone();
            let before = seen.calls.get(&call_id).map(|(_, s)| *s);
            seen.take(&row);
            let after = seen.calls.get(&call_id).map(|(_, s)| *s);
            let made_terminal = matches!(
                (row.rec.as_str(), before, after),
                ("batch", None | Some(Status::Aborted), Some(Status::Committed))
                    | ("committed", Some(Status::Intent), Some(Status::Committed))
                    | ("aborted", Some(Status::Intent), Some(Status::Aborted))
            );
            if row.rec == "intent"
                && matches!(before, None | Some(Status::Aborted))
                && after == Some(Status::Intent)
            {
                terminal.remove(&call_id);
            }
            if made_terminal {
                terminal.insert(call_id.clone(), (row.at, rows.len()));
            }
            rows.push((call_id, line, made_terminal.then_some(row)));
        }
        let mut dropped = BTreeSet::new();
        let mut stamp = BTreeSet::new();
        for (call_id, (batch, status)) in &seen.calls {
            let done = match status {
                Status::Committed => (0..batch.effects.len()).all(|idx| {
                    matches!(
                        seen.states.get(&(call_id.clone(), idx)),
                        Some(State::Done | State::Conflict(_))
                    )
                }),
                Status::Aborted => true,
                Status::Intent => false,
            };
            if !done {
                continue;
            }
            match terminal.get(call_id) {
                Some((Some(at), _)) if now_s - *at >= self.config.retain_secs => {
                    dropped.insert(call_id.clone());
                }
                Some((None, idx)) => {
                    stamp.insert(*idx);
                }
                _ => {}
            }
        }
        if dropped.is_empty() && stamp.is_empty() {
            self.compacted.store(len, Ordering::Relaxed);
            return Ok(None);
        }
        let mut header = JournalRow::new(GENERATION_REC, "");
        header.gen = Some(gen + 1);
        let mut out = serde_json::to_vec(&header).map_err(io_err)?;
        out.push(b'\n');
        let mut kept = BTreeSet::new();
        for (idx, (call_id, line, row)) in rows.iter().enumerate() {
            if dropped.contains(call_id) {
                continue;
            }
            kept.insert(call_id.clone());
            if stamp.contains(&idx) {
                if let Some(mut r) = row.clone() {
                    r.at = Some(now_s);
                    out.extend_from_slice(&serde_json::to_vec(&r).map_err(io_err)?);
                }
            } else {
                out.extend_from_slice(line);
            }
            out.push(b'\n');
        }
        replace_atomic(&self.path, &out, self.config.replace_options()).map_err(io_err)?;
        // The index the next refresh would rebuild is the one just written: take it from `out` and stand at its end, so
        // a compaction costs no re-read of the file it wrote (the append lock held, nothing landed past it).
        let mut fresh = Seen::default();
        fresh.take_lines(&out);
        fresh.ident = fs::metadata(&self.path).ok().map(|m| (m.dev(), m.ino()));
        *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = fresh;
        self.compacted.store(out.len() as u64, Ordering::Relaxed);
        Ok(Some(Compacted {
            dropped: dropped.len() as u64,
            kept: kept.len() as u64,
            stamped: stamp.len() as u64,
            bytes_before: len,
            bytes_after: out.len() as u64,
        }))
    }
}

fn claims_of(effects: &[ValidatedEffect]) -> Result<Vec<usize>, CommitError> {
    let claims: Vec<usize> = effects
        .iter()
        .enumerate()
        .filter_map(|(idx, effect)| (effect.phase() == Phase::Claim).then_some(idx))
        .collect();
    if claims.len() > 1 {
        return Err(CommitError::Invalid(format!(
            "{} claim effects in one batch cannot be taken atomically",
            claims.len()
        )));
    }
    Ok(claims)
}


pub mod sinks;
pub use sinks::*;

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn ensure_parent(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(io_err)?;
    }
    Ok(())
}

fn sync_parent_dir(path: &Path) -> Result<(), String> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fleetd_infra::fs::sync_dir(dir).map_err(io_err)
}

fn io_err(err: impl fmt::Display) -> String {
    err.to_string()
}

#[cfg(test)]
mod persistence_audit11_teeth {
    use super::*;
    use std::os::unix::fs::symlink;

    struct DummySink;
    impl Sink for DummySink {
        fn apply(&self, _receipt: &Receipt, _effect: &ValidatedEffect) -> Result<Applied, SinkError> {
            Ok(Applied::Now)
        }
    }

    #[test]
    fn append_refuses_symlinked_journal() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("audit11-effects-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"SENTINEL").unwrap();
        let journal = dir.join("effects.jsonl");
        symlink(&victim, &journal).unwrap();

        let exec = EffectExecutor::open(&journal, Arc::new(DummySink), EffectsConfig::default());
        assert!(exec.append(&JournalRow::new("intent", "c1")).is_err(), "EffectExecutor::append must refuse symlinked journal");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "SENTINEL");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_and_compact_refuse_symlinked_and_dangling_journal() {
        let dir = std::env::temp_dir().join(format!("failopen-w4-effects-rc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let decoy = dir.join("decoy.jsonl");
        let mut row = JournalRow::new("batch", "c1");
        row.at = Some(1.0);
        row.answer = Some(serde_json::json!({"decision": "allow"}));
        row.effects = Some(Vec::new());
        let mut line = serde_json::to_vec(&row).unwrap();
        line.push(b'\n');
        fs::write(&decoy, &line).unwrap();

        let journal = dir.join("effects.jsonl");
        symlink(&decoy, &journal).unwrap();
        let exec = EffectExecutor::open(&journal, Arc::new(DummySink), EffectsConfig::default());
        assert!(
            exec.recorded("c1").is_err(),
            "EffectExecutor::refresh must refuse symlinked journal"
        );
        let future = UtcTimestamp::from_unix_parts(9_999_999_999, 0).unwrap();
        assert!(
            exec.compact(future).is_err(),
            "EffectExecutor::compact must refuse symlinked journal"
        );
        assert_eq!(fs::read(&decoy).unwrap(), line, "decoy journal must remain untouched");

        let dangling = dir.join("dangling.jsonl");
        symlink(dir.join("absent.jsonl"), &dangling).unwrap();
        let exec_dangling = EffectExecutor::open(&dangling, Arc::new(DummySink), EffectsConfig::default());
        assert!(
            exec_dangling.recorded("c1").is_err(),
            "EffectExecutor::refresh must refuse dangling symlink journal instead of failing open as absent"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_parent_dir_refuses_symlinked_directory() {
        let dir = std::env::temp_dir().join(format!("failopen-w4-effects-syncdir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let real = dir.join("real");
        fs::create_dir_all(&real).unwrap();
        let link = dir.join("link");
        symlink(&real, &link).unwrap();

        assert!(
            sync_parent_dir(&link.join("effects.jsonl")).is_err(),
            "sync_parent_dir must refuse symlinked parent directory"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
