//! Closed host effect table, validation, direct CAS claim & after-effect executor, and real effect sinks.
//!
//! A rule never writes directly. Its verdict carries `effects: [{op, args}]` from the closed
//! [`DECLARED_EFFECTS`] table. `Phase::Claim` ops execute synchronously via
//! [`EffectExecutor::commit_claims`] (direct compare-and-swap before the answer is published);
//! `Phase::After` ops execute in order via [`EffectExecutor::apply_after`] once the answer has
//! left, backed durably by `crate::settle::afterfx`.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use fleetd_infra::fs::{LockGuard, ReplaceOptions};
use fleetd_infra::time::Deadline;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::host::{Effect as HostEffect, Fault, RuleAnswer, RuleVerdict};

/// Default lock acquisition timeout for sink locks.
pub const DEFAULT_LOCK_TIMEOUT_MS: u64 = 5_000;
/// Default poll interval while waiting for a contested lock.
pub const DEFAULT_LOCK_POLL_MS: u64 = 10;
/// Default file mode for state files.
pub const DEFAULT_FILE_MODE: u32 = 0o600;
/// Default executable script mode for `hubcost_trap` wrapper scripts.
pub const DEFAULT_SCRIPT_MODE: u32 = 0o700;
/// Default per-session state LRU cap (`angle_wait.MAX_SESSIONS`).
pub const DEFAULT_MAX_SESSIONS: usize = 256;
/// Default max serialized bytes for one `set_state` entry.
pub const DEFAULT_MAX_ENTRY_BYTES: usize = 16 << 10;
/// Default max serialized bytes across all `set_state` entries.
pub const DEFAULT_MAX_TOTAL_BYTES: usize = 1 << 20;
/// Default per-key `call_id` dedup ring capacity.
pub const DEFAULT_DEDUP_RING_CAPACITY: usize = 256;
/// Prefix of a rule's `CannotDecide` reason naming a fact it could not read (`not_moved:<cause>`). It answers for that
/// rule alone, never the whole call ([`crate::deferral`]).
pub const NOT_MOVED_PREFIX: &str = "not_moved:";

/// Configuration for effect sinks (zero hardcoded limits).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectsConfig {
    pub lock_timeout_ms: u64,
    pub lock_poll_ms: u64,
    pub file_mode: u32,
    pub script_mode: u32,
    pub max_sessions: usize,
    pub max_entry_bytes: usize,
    pub max_total_bytes: usize,
    pub dedup_ring_capacity: usize,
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
            max_sessions: DEFAULT_MAX_SESSIONS,
            max_entry_bytes: DEFAULT_MAX_ENTRY_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            dedup_ring_capacity: DEFAULT_DEDUP_RING_CAPACITY,
            extra: BTreeMap::new(),
        }
    }
}

impl EffectsConfig {
    fn lock_deadline(&self) -> Result<Deadline, String> {
        Deadline::after(Duration::from_millis(self.lock_timeout_ms))
            .ok_or_else(|| "lock deadline overflow".to_string())
    }

    fn lock_poll(&self) -> Duration {
        Duration::from_millis(self.lock_poll_ms.max(1))
    }

    pub(crate) fn acquire_lock(&self, path: &Path) -> Result<LockGuard, String> {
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
    /// Non-empty UTF-8 string, or not given at all: an effect written before the argument was named still runs.
    TextOrAbsent,
    /// UTF-8 string or JSON null.
    TextOrNull,
    /// Whole integer (`i64`).
    Int,
    /// Non-empty array of non-empty strings.
    Texts,
    /// Boolean.
    Bool,
    /// Boolean, or not given at all (false): an effect written before the argument was named still runs.
    BoolOrAbsent,
    /// Arbitrary JSON value.
    Json,
}

/// When a declared effect runs relative to publishing the hook answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Inside `commit_claims`, directly via CAS before publishing the answer.
    Claim,
    /// After the answer is published, settled once via `settle::afterfx` and `apply_after`.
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
    OpSpec { op: "set_counter", phase: Phase::After, args: &[("counter", Arg::Text), ("session", Arg::Text), ("expect", Arg::Int), ("value", Arg::Int)] },
    OpSpec { op: "reset_counter", phase: Phase::After, args: &[("counter", Arg::Text), ("session", Arg::Text)] },
    OpSpec { op: "consume_note", phase: Phase::After, args: &[("seat", Arg::Text), ("ids", Arg::Texts)] },
    OpSpec { op: "mark_scope_note", phase: Phase::After, args: &[("session", Arg::Text), ("agent", Arg::TextOrNull), ("steer", Arg::Text)] },
    OpSpec { op: "offer_drop", phase: Phase::After, args: &[("seat", Arg::Text)] },
    OpSpec { op: "set_state", phase: Phase::After, args: &[("rule", Arg::Text), ("session", Arg::TextOrNull), ("agent", Arg::TextOrNull), ("expect", Arg::Int), ("value", Arg::Json)] },
    OpSpec { op: "owed_told", phase: Phase::After, args: &[("seat", Arg::Text), ("ids", Arg::Texts)] },
    OpSpec { op: "owed_refresh", phase: Phase::After, args: &[("seat", Arg::Text)] },
    OpSpec { op: "hubcost_trap", phase: Phase::After, args: &[("folder", Arg::Text), ("script", Arg::Text), ("text", Arg::Text)] },
    OpSpec { op: "hubcost_pend", phase: Phase::After, args: &[("tool_use_id", Arg::Text), ("keys", Arg::Json), ("command", Arg::TextOrNull), ("cwd", Arg::TextOrNull), ("root", Arg::TextOrNull), ("bg", Arg::Bool), ("hub_only", Arg::BoolOrAbsent), ("walk", Arg::BoolOrAbsent)] },
    OpSpec { op: "hubcost_settle", phase: Phase::After, args: &[("tool_use_id", Arg::TextOrNull)] },
    OpSpec { op: "touch_seen", phase: Phase::After, args: &[("path", Arg::Text)] },
    OpSpec { op: "chat_delivery_publish", phase: Phase::After, args: &[("path", Arg::Text), ("entry", Arg::Json)] },
    OpSpec { op: "chat_delivery_spend", phase: Phase::After, args: &[("moves", Arg::Json)] },
    OpSpec { op: "helper_row_comments_seen", phase: Phase::After, args: &[("session", Arg::Text), ("helper_agent", Arg::Text), ("row_id", Arg::Text), ("watermark", Arg::Json), ("seen", Arg::Json), ("only_if_absent", Arg::Bool)] },
    OpSpec { op: "saecho_sweep", phase: Phase::After, args: &[("agent_id", Arg::Text), ("chat_dir", Arg::Text), ("session_id", Arg::Json), ("transcript_path", Arg::TextOrNull), ("agent_transcript_path", Arg::TextOrNull), ("seat", Arg::Text)] },
    OpSpec { op: "subagent_tombstone", phase: Phase::After, args: &[("agent", Arg::Text), ("chat_dir", Arg::Text), ("session", Arg::Text)] },
    OpSpec { op: "stopreply_latch", phase: Phase::After, args: &[("path", Arg::Text), ("digest", Arg::Text), ("trigger", Arg::TextOrAbsent), ("counted", Arg::BoolOrAbsent)] },
    OpSpec { op: "hooktext_teach", phase: Phase::After, args: &[("session", Arg::Text), ("kind", Arg::Text), ("home", Arg::TextOrNull)] },
    OpSpec { op: "mood_ask_mark", phase: Phase::After, args: &[("state_dir", Arg::Text), ("seat", Arg::Text), ("now", Arg::Json)] },
    OpSpec { op: "mood_blocker_write", phase: Phase::After, args: &[("seat", Arg::Text), ("blocker", Arg::Text)] },
    OpSpec { op: "beacon_latch", phase: Phase::After, args: &[("path", Arg::Text), ("state", Arg::Text), ("epoch", Arg::Text)] },
    OpSpec { op: "inbox_latch", phase: Phase::After, args: &[("path", Arg::Text), ("ids", Arg::Json), ("seat", Arg::Text), ("session", Arg::TextOrNull), ("whole", Arg::Json)] },
    OpSpec { op: "sensorgate_log", phase: Phase::After, args: &[("row", Arg::Json)] },
    OpSpec { op: "sessionstart_join", phase: Phase::After, args: &[("seat", Arg::Text), ("session", Arg::Text), ("request", Arg::Json)] },
    OpSpec { op: "sessionstart_boundary", phase: Phase::After, args: &[("session", Arg::Text), ("source", Arg::TextOrNull), ("pane", Arg::TextOrNull), ("epoch", Arg::Json), ("resume", Arg::Json)] },
    OpSpec { op: "keep_goal_cursor", phase: Phase::After, args: &[("session", Arg::Text), ("cursor", Arg::Json)] },
    OpSpec { op: "consume_nag", phase: Phase::After, args: &[("session", Arg::Text), ("dev", Arg::Int), ("ino", Arg::Int), ("size", Arg::Int), ("mtime_ns", Arg::Int)] },
    OpSpec { op: "commit_skill_receipt", phase: Phase::After, args: &[("session", Arg::Text), ("identity", Arg::Text), ("skills", Arg::Texts)] },
    OpSpec { op: "intent_append", phase: Phase::After, args: &[("text", Arg::Text), ("session", Arg::TextOrNull)] },
    OpSpec { op: "friction_record", phase: Phase::After, args: &[("guard", Arg::Text), ("reason", Arg::Text), ("session", Arg::TextOrNull), ("facts", Arg::Json), ("kind", Arg::TextOrAbsent)] },
    OpSpec { op: "spawn_reservation", phase: Phase::After, args: &[("id", Arg::Text)] },
    OpSpec { op: "keeper_nag_mark", phase: Phase::After, args: &[("seat", Arg::Text), ("session", Arg::Text), ("count", Arg::Int)] },
    // A pane send's custody: the text a seat typed and left for a later Enter, and the submit that drops it (`draft` is
    // the box an Enter rests on, else null). The chain writes both with its verdict (crate::panecustody::commit).
    OpSpec { op: "panecustody_record", phase: Phase::After, args: &[("seat", Arg::Text), ("pane", Arg::Text), ("text", Arg::Text)] },
    OpSpec { op: "panecustody_spend", phase: Phase::After, args: &[("seat", Arg::Text), ("pane", Arg::Text), ("draft", Arg::TextOrNull)] },
    // The typed record's row for a send a seat is let make, written by the same chain step (crate::panecustody::typed).
    // `text` null is a send whose words the shell has yet to expand.
    OpSpec { op: "panetyped_record", phase: Phase::After, args: &[("via", Arg::Text), ("to", Arg::TextOrNull), ("text", Arg::TextOrNull)] },
    OpSpec { op: "swallow_log", phase: Phase::After, args: &[("where", Arg::Text), ("exc", Arg::Text), ("msg", Arg::Text)] },
    // An edit-check finding shown on an answer: the settlement moves the session's delivered cursor past it.
    OpSpec { op: "editcheck_spend", phase: Phase::After, args: &[("session", Arg::Text), ("offset", Arg::Text), ("held", Arg::Json)] },
    // An edit-check advisory hint shown (or suppressed) on an answer: moves the hint cursor, records dedup/turn state, and bumps hints_told.
    OpSpec { op: "editcheck_hint_spend", phase: Phase::After, args: &[("session", Arg::Text), ("offset", Arg::Text), ("told", Arg::Json)] },
    OpSpec { op: "editcheck_forget", phase: Phase::After, args: &[("command", Arg::Text), ("path", Arg::Text), ("sha256", Arg::Text)] },
    OpSpec { op: "saiddone_record", phase: Phase::After, args: &[("seat", Arg::Text), ("rows", Arg::Json), ("state", Arg::Json)] },
    OpSpec { op: "whisper_after", phase: Phase::After, args: &[("rendered", Arg::Json)] },
    // Pinned always-on rules delivered at SessionStart for a headless helper or agy subagent: stamps seen-state after
    // `sessionstart_boundary` so a later opening `agy:PreInvocation` wake does not deliver the same rules twice.
    OpSpec { op: "session_pinned", phase: Phase::After, args: &[("session", Arg::Text), ("digest", Arg::Text)] },
    OpSpec { op: "memory_stamp_write", phase: Phase::Claim, args: &[("path", Arg::Text), ("expect", Arg::TextOrNull), ("text", Arg::Text)] },
    // PreCompact's capture and a carried fold's consumption, written once the answer has left (crate::powercompact).
    OpSpec { op: "powercompact_precompact", phase: Phase::After, args: &[("capture", Arg::Json)] },
    OpSpec { op: "powercompact_consume", phase: Phase::After, args: &[("session", Arg::Text), ("key", Arg::Text), ("holder", Arg::Text)] },
    // A SessionStart(compact) fold's score row, written as its one terminal row once the answer reached the seat.
    OpSpec { op: "powercompact_score", phase: Phase::After, args: &[("row", Arg::Json), ("transcript", Arg::Text)] },
    OpSpec { op: "powercompact_incident", phase: Phase::After, args: &[("session", Arg::Text), ("epoch", Arg::Text), ("attempt", Arg::Text), ("witness_sha", Arg::Text), ("seat", Arg::Text)] },
    OpSpec { op: "answer_held", phase: Phase::After, args: &[("file", Arg::Text), ("said", Arg::Json)] },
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
        }
    }
}

impl std::error::Error for EffectError {}

/// One validated effect ready for execution.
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
            if matches!(*kind, Arg::BoolOrAbsent | Arg::TextOrAbsent) && !args.contains_key(*name) {
                continue;
            }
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
        (Arg::Text | Arg::TextOrAbsent, Value::String(s)) => !s.is_empty(),
        (Arg::TextOrNull, Value::String(_) | Value::Null) => true,
        (Arg::Int, Value::Number(n)) => n.is_i64(),
        (Arg::Texts, Value::Array(items)) => {
            !items.is_empty()
                && items
                    .iter()
                    .all(|item| item.as_str().is_some_and(|s| !s.is_empty()))
        }
        (Arg::Bool | Arg::BoolOrAbsent, Value::Bool(_)) => true,
        (Arg::Json, _) => true,
        _ => false,
    }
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitError {
    Claimed { index: usize, why: String },
    Unresolved { index: usize, why: String },
    Invalid(String),
}

impl fmt::Display for CommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Claimed { index, why } => write!(f, "claim #{index} conflicted: {why}"),
            Self::Unresolved { index, why } => write!(f, "claim #{index} unresolved: {why}"),
            Self::Invalid(why) => write!(f, "invalid commit: {why}"),
        }
    }
}

impl std::error::Error for CommitError {}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ran {
    pub applied: u64,
    pub already: u64,
    pub failed: u64,
    pub conflicts: u64,
}

/// Direct effects executor: runs `Phase::Claim` effects synchronously via CAS before publishing the answer,
/// and `Phase::After` effects once the answer has left (backed durably by `crate::settle::afterfx`).
pub struct EffectExecutor {
    sink: Arc<dyn Sink>,
}

impl EffectExecutor {
    pub fn new(sink: Arc<dyn Sink>) -> Self {
        Self { sink }
    }

    /// Run `Phase::Claim` effects directly before publishing the hook answer.
    /// Rejects an empty `call_id` or more than one claim in a single batch.
    pub fn commit_claims(
        &self,
        call_id: &str,
        effects: &[ValidatedEffect],
    ) -> Result<usize, CommitError> {
        if call_id.is_empty() {
            return Err(CommitError::Invalid(
                "commit requires a non-empty call_id".into(),
            ));
        }
        let claims = claims_of(effects)?;
        for &at in &claims {
            let receipt = Receipt {
                call_id: call_id.to_string(),
                index: at,
            };
            match self.sink.apply(&receipt, &effects[at]) {
                Ok(_) => {
                    let _ = self.sink.acknowledge(&receipt, &effects[at]);
                }
                Err(SinkError::Conflict(why)) => {
                    return Err(CommitError::Claimed { index: at, why });
                }
                Err(SinkError::Transient(why)) => {
                    return Err(CommitError::Unresolved { index: at, why });
                }
            }
        }
        Ok(claims.len())
    }

    /// Apply one answered call's `Phase::After` effects in order, once its answer has left (`crate::settle`), through
    /// the sink's [`Sink::settle`]: durable crash replay is owned by `crate::settle::afterfx`. `effects` is the call's
    /// whole batch, so `index` is the batch's: claims (committed before the answer) and any effect `skip` names
    /// (`crate::settle::owns`) are skipped. A transient failure stops the call's remaining effects.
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
        Ok(ran)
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

fn io_err(err: impl fmt::Display) -> String {
    err.to_string()
}
