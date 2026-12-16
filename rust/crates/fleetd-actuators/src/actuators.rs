//! `actuators`: `ActuatorEngine` (`compare_and_act` optimistic revision check, reversibility A/B/C
//! where C restricts to `propose`, circuit breaker + noun gates, sampling), `learn_actuator`
//! idempotent settle + `undo`, `actuator_review` verdict parser (`acted_ok`/`acted_harmful`/`unknown`),
//! `alive_toggles` (`actuators=off` dominates `actuators.learn=on`), `digest`, `door` single-use
//! token, and `console_actuators` fold.

use crate::{arg_val, atomic_write, ensure_dir_0700, CommandResult, Duty14Context};
use fleetd_infra::crypto::{
    ed25519_verify, hex_decode_lower, hex_encode, random_bytes, sha256_hex,
};
use fleetd_infra::fs::{read_regular, LockGuard};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reversibility {
    /// Fully reversible (auto-undo supported).
    ClassA,
    /// Partially reversible / compensatable.
    ClassB,
    /// Irreversible: ALWAYS restricted to `AutonomyLevel::Propose`.
    ClassC,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutonomyLevel {
    Propose,
    ActAndNotify,
    ActIntoDigest,
    ActAndLog,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    Proposed,
    Executed,
    Undone,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    ActedOk,
    ActedHarmful,
    Unknown,
}

/// Alive toggles with hard dominance invariant:
/// `actuators=off` ALWAYS dominates `actuators.learn=on`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AliveToggles {
    pub actuators: bool,
    pub actuators_learn: bool,
    #[serde(default)]
    pub noun_enabled: BTreeMap<String, bool>,
}

impl Default for AliveToggles {
    fn default() -> Self {
        Self {
            actuators: true,
            actuators_learn: true,
            noun_enabled: BTreeMap::new(),
        }
    }
}

fn shadow_no_actuators() -> bool {
    std::env::var("FLEETD_SHADOW_NO_ACTUATORS").as_deref() == Ok("1")
}

impl AliveToggles {
    pub fn effective_actuators(&self) -> bool {
        !shadow_no_actuators() && self.actuators
    }

    /// Dominance rule: when `actuators` is off (or FLEETD_SHADOW_NO_ACTUATORS=1), `actuators.learn` is effectively off too.
    pub fn effective_learn(&self) -> bool {
        self.effective_actuators() && self.actuators_learn
    }

    pub fn effective_noun(&self, noun: &str) -> bool {
        if !self.effective_actuators() {
            return false;
        }
        self.noun_enabled.get(noun).copied().unwrap_or(true)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NounGate {
    pub noun: String,
    pub configured_level: AutonomyLevel,
    /// Deterministic sampling percentage 0..=100.
    pub sample_pct: u8,
    pub breaker_threshold: u32,
    pub cooldown_secs: u64,
}

impl Default for NounGate {
    fn default() -> Self {
        Self {
            noun: "default".to_string(),
            configured_level: AutonomyLevel::ActAndLog,
            sample_pct: 100,
            breaker_threshold: 3,
            cooldown_secs: 300,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BreakerState {
    pub consecutive_harmful: u32,
    pub open_until_ts: u64,
}

impl BreakerState {
    pub fn is_open(&self, now: u64) -> bool {
        self.open_until_ts > now
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ActionRecord {
    pub action_id: String,
    pub noun: String,
    pub target_id: String,
    /// Who asked for this act. `undo` is authorized only for this actor (judge: `undo_authorized`,
    /// `name == receipt_actor`); there is no anonymous act.
    #[serde(default)]
    pub actor: String,
    /// Whether the deterministic sampler drew this act for review. Sampling chooses a REVIEWER; it
    /// never decides whether the act executes (judge: `sample_act` assigns, it does not gate).
    #[serde(default)]
    pub sample_drawn: Option<bool>,
    pub expected_rev: u64,
    pub new_rev: u64,
    pub reversibility: Reversibility,
    pub configured_level: AutonomyLevel,
    pub effective_level: AutonomyLevel,
    pub status: ActionStatus,
    pub payload: Value,
    #[serde(default)]
    pub inverse_payload: Option<Value>,
    pub ts: u64,
    #[serde(default)]
    pub undone_ts: Option<u64>,
    #[serde(default)]
    pub undone_by: Option<String>,
    #[serde(default)]
    pub digest_emitted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LearnerRecord {
    pub action_id: String,
    pub noun: String,
    pub verdict: ReviewVerdict,
    pub ts: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DoorTokenRecord {
    pub token_hash: String,
    pub scope: String,
    pub expires_ts: u64,
    pub used: bool,
    pub used_ts: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ActuatorState {
    toggles: AliveToggles,
    revisions: BTreeMap<String, u64>,
    gates: BTreeMap<String, NounGate>,
    breakers: BTreeMap<String, BreakerState>,
    actions: BTreeMap<String, ActionRecord>,
    settled: BTreeMap<String, LearnerRecord>,
    door_tokens: BTreeMap<String, DoorTokenRecord>,
    digest_watermark_ts: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActuatorError {
    Disabled(String),
    BreakerOpen {
        noun: String,
        open_until_ts: u64,
    },
    RevisionConflict {
        target_id: String,
        expected: u64,
        actual: u64,
    },
    NotFound(String),
    CannotUndo(String),
    DoorInvalid(String),
    Storage(String),
}

impl std::fmt::Display for ActuatorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled(m) => write!(f, "actuator disabled: {m}"),
            Self::BreakerOpen {
                noun,
                open_until_ts,
            } => {
                write!(
                    f,
                    "circuit breaker open for noun '{noun}' until {open_until_ts}"
                )
            }
            Self::RevisionConflict {
                target_id,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "revision conflict on '{target_id}': expected {expected}, actual {actual}"
                )
            }
            Self::NotFound(m) => write!(f, "not found: {m}"),
            Self::CannotUndo(m) => write!(f, "cannot undo: {m}"),
            Self::DoorInvalid(m) => write!(f, "door token invalid: {m}"),
            Self::Storage(m) => write!(f, "storage error: {m}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ActuatorEngine {
    dir: PathBuf,
}

impl ActuatorEngine {
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, ActuatorError> {
        let dir = dir.into();
        ensure_dir_0700(&dir).map_err(|e| ActuatorError::Storage(e.to_string()))?;
        Ok(Self { dir })
    }

    fn state_path(&self) -> PathBuf {
        self.dir.join("actuators-state.json")
    }

    fn lock_path(&self) -> PathBuf {
        self.dir.join("actuators.lock")
    }

    fn with_state_mut<T, F>(&self, f: F) -> Result<T, ActuatorError>
    where
        F: FnOnce(&mut ActuatorState) -> Result<T, ActuatorError>,
    {
        let _lock = LockGuard::exclusive_until(
            &self.lock_path(),
            Instant::now() + Duration::from_secs(30),
            Duration::from_millis(5),
        )
        .map_err(|e| ActuatorError::Storage(format!("lock actuators state: {e}")))?;

        let mut state = self.load_state_unlocked()?;
        let res = f(&mut state)?;
        let bytes = serde_json::to_vec_pretty(&state)
            .map_err(|e| ActuatorError::Storage(format!("serialize state: {e}")))?;
        atomic_write(&self.state_path(), &bytes, true)
            .map_err(|e| ActuatorError::Storage(format!("write state: {e}")))?;
        Ok(res)
    }

    fn load_state_unlocked(&self) -> Result<ActuatorState, ActuatorError> {
        let path = self.state_path();
        let bytes = match read_regular(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ActuatorState::default());
            }
            Err(e) => return Err(ActuatorError::Storage(e.to_string())),
        };
        serde_json::from_slice(&bytes)
            .map_err(|e| ActuatorError::Storage(format!("parse actuators state: {e}")))
    }

    pub fn toggles(&self) -> Result<AliveToggles, ActuatorError> {
        Ok(self.load_state_unlocked()?.toggles)
    }

    pub fn set_toggles(
        &self,
        actuators: Option<bool>,
        actuators_learn: Option<bool>,
    ) -> Result<AliveToggles, ActuatorError> {
        self.with_state_mut(|st| {
            if let Some(v) = actuators {
                st.toggles.actuators = v;
            }
            if let Some(v) = actuators_learn {
                st.toggles.actuators_learn = v;
            }
            Ok(st.toggles.clone())
        })
    }

    pub fn set_noun_gate(&self, gate: NounGate) -> Result<(), ActuatorError> {
        self.with_state_mut(|st| {
            st.gates.insert(gate.noun.clone(), gate);
            Ok(())
        })
    }

    pub fn current_revision(&self, target_id: &str) -> Result<u64, ActuatorError> {
        Ok(self
            .load_state_unlocked()?
            .revisions
            .get(target_id)
            .copied()
            .unwrap_or(0))
    }

    /// Core optimistic compare-and-act execution with reversibility, breaker, noun gate, and sampling.
    ///
    /// `actor` is stamped on the receipt and is the only name `undo` accepts. Sampling draws a
    /// REVIEWER (recorded on the receipt); it never changes whether or at what level the act runs.
    #[allow(clippy::too_many_arguments)]
    pub fn compare_and_act(
        &self,
        noun: &str,
        target_id: &str,
        expected_rev: u64,
        reversibility: Reversibility,
        payload: Value,
        inverse_payload: Option<Value>,
        actor: &str,
        ts: u64,
    ) -> Result<ActionRecord, ActuatorError> {
        if actor.trim().is_empty() {
            return Err(ActuatorError::Storage(
                "compare_and_act: an actor is required; a missing actor is never attributed"
                    .to_string(),
            ));
        }
        self.with_state_mut(|st| {
            if !st.toggles.effective_actuators() {
                return Err(ActuatorError::Disabled(
                    "global actuators toggle is off".to_string(),
                ));
            }
            if !st.toggles.effective_noun(noun) {
                return Err(ActuatorError::Disabled(format!(
                    "noun '{noun}' is disabled"
                )));
            }
            if let Some(breaker) = st.breakers.get(noun) {
                if breaker.is_open(ts) {
                    return Err(ActuatorError::BreakerOpen {
                        noun: noun.to_string(),
                        open_until_ts: breaker.open_until_ts,
                    });
                }
            }

            let actual_rev = st.revisions.get(target_id).copied().unwrap_or(0);
            if actual_rev != expected_rev {
                return Err(ActuatorError::RevisionConflict {
                    target_id: target_id.to_string(),
                    expected: expected_rev,
                    actual: actual_rev,
                });
            }

            let gate = st.gates.get(noun).cloned().unwrap_or_else(|| NounGate {
                noun: noun.to_string(),
                ..NounGate::default()
            });

            // Deterministic draw. This selects an act for REVIEW; it does not decide execution
            // (judge: `sample_act` draws a reviewer assignment, never the act's level).
            let sample_bucket = deterministic_bucket(noun, target_id, expected_rev);
            let sampled_in = sample_bucket < gate.sample_pct;

            // Only reversibility gates the level here. Class C is ALWAYS Propose.
            let effective_level = if reversibility == Reversibility::ClassC {
                AutonomyLevel::Propose
            } else {
                gate.configured_level
            };

            let (status, new_rev) = match effective_level {
                AutonomyLevel::Propose => (ActionStatus::Proposed, actual_rev),
                AutonomyLevel::ActAndNotify
                | AutonomyLevel::ActIntoDigest
                | AutonomyLevel::ActAndLog => {
                    let next = actual_rev + 1;
                    st.revisions.insert(target_id.to_string(), next);
                    (ActionStatus::Executed, next)
                }
            };

            let id_seed = format!(
                "{ts}:{noun}:{target_id}:{expected_rev}:{}",
                st.actions.len()
            );
            let action_id = format!("act_{}", &sha256_hex(id_seed.as_bytes())[..12]);
            let record = ActionRecord {
                action_id: action_id.clone(),
                noun: noun.to_string(),
                target_id: target_id.to_string(),
                actor: actor.to_string(),
                sample_drawn: Some(sampled_in),
                expected_rev,
                new_rev,
                reversibility,
                configured_level: gate.configured_level,
                effective_level,
                status,
                payload,
                inverse_payload,
                ts,
                undone_ts: None,
                undone_by: None,
                digest_emitted: false,
            };
            st.actions.insert(action_id, record.clone());
            Ok(record)
        })
    }

    /// `learn_actuator`: idempotent settlement of an action's review verdict.
    /// Respects toggle dominance (`actuators=off` disables learning even when `actuators.learn=on`).
    pub fn settle_outcome(
        &self,
        action_id: &str,
        verdict: ReviewVerdict,
        ts: u64,
    ) -> Result<(LearnerRecord, bool), ActuatorError> {
        self.with_state_mut(|st| {
            if !st.toggles.effective_learn() {
                return Err(ActuatorError::Disabled(
                    "actuators.learn is effectively off (dominated by actuators toggle)"
                        .to_string(),
                ));
            }
            // Idempotent: if already settled, return existing record without mutating breaker.
            if let Some(existing) = st.settled.get(action_id) {
                return Ok((existing.clone(), false));
            }
            let action = st
                .actions
                .get(action_id)
                .ok_or_else(|| ActuatorError::NotFound(format!("action {action_id}")))?
                .clone();

            let gate = st
                .gates
                .get(&action.noun)
                .cloned()
                .unwrap_or_else(|| NounGate {
                    noun: action.noun.clone(),
                    ..NounGate::default()
                });
            let breaker = st.breakers.entry(action.noun.clone()).or_default();
            match verdict {
                ReviewVerdict::ActedHarmful => {
                    breaker.consecutive_harmful += 1;
                    if breaker.consecutive_harmful >= gate.breaker_threshold {
                        breaker.open_until_ts = ts + gate.cooldown_secs;
                    }
                }
                ReviewVerdict::ActedOk => {
                    breaker.consecutive_harmful = 0;
                    breaker.open_until_ts = 0;
                }
                ReviewVerdict::Unknown => {}
            }

            let rec = LearnerRecord {
                action_id: action_id.to_string(),
                noun: action.noun,
                verdict,
                ts,
            };
            st.settled.insert(action_id.to_string(), rec.clone());
            Ok((rec, true))
        })
    }

    /// Undo a previously executed ClassA or ClassB action.
    ///
    /// The actor must match the receipt's actor (judge: `undo_authorized`, `name == receipt_actor`).
    /// The judge's other half, `seatauth.has_capability(..., "identity.add")`, lets a capability
    /// holder undo another actor's work; this crate has no capability concept yet, so that half is
    /// NOT ported here and this rule is the stricter one. A missing actor is a refusal, never an
    /// attribution.
    pub fn undo(
        &self,
        action_id: &str,
        actor: &str,
        ts: u64,
    ) -> Result<ActionRecord, ActuatorError> {
        if actor.trim().is_empty() {
            return Err(ActuatorError::CannotUndo(
                "undo needs an explicit actor (--actor); a missing actor is never attributed to \
                 \"owner\""
                    .to_string(),
            ));
        }
        self.with_state_mut(|st| {
            let action = st
                .actions
                .get_mut(action_id)
                .ok_or_else(|| ActuatorError::NotFound(format!("action {action_id}")))?;
            if actor != action.actor {
                return Err(ActuatorError::CannotUndo(format!(
                    "undo of {action_id} is authorized only for its actor '{}'; '{actor}' is not it \
                     and this crate has no identity.add capability to override (capability half not \
                     yet ported)",
                    action.actor
                )));
            }
            if action.reversibility == Reversibility::ClassC {
                return Err(ActuatorError::CannotUndo(
                    "ClassC actions are irreversible".to_string(),
                ));
            }
            if action.status == ActionStatus::Proposed {
                return Err(ActuatorError::CannotUndo(
                    "action was only proposed, not executed".to_string(),
                ));
            }
            if action.status == ActionStatus::Undone {
                // Idempotent undo returns already-undone record.
                return Ok(action.clone());
            }
            action.status = ActionStatus::Undone;
            action.undone_ts = Some(ts);
            action.undone_by = Some(actor.to_string());
            let target_id = action.target_id.clone();
            let restored_rev = action.expected_rev;
            let updated = action.clone();
            st.revisions.insert(target_id, restored_rev);
            Ok(updated)
        })
    }

    /// Build digest of `ActIntoDigest` executed actions not yet emitted, advancing watermark.
    pub fn emit_digest(&self, ts: u64) -> Result<Value, ActuatorError> {
        self.with_state_mut(|st| {
            let mut items = Vec::new();
            for action in st.actions.values_mut() {
                if action.effective_level == AutonomyLevel::ActIntoDigest
                    && action.status == ActionStatus::Executed
                    && !action.digest_emitted
                {
                    action.digest_emitted = true;
                    items.push(action.clone());
                }
            }
            let prev_watermark = st.digest_watermark_ts;
            st.digest_watermark_ts = ts;
            Ok(json!({
                "since_ts": prev_watermark,
                "until_ts": ts,
                "count": items.len(),
                "items": items,
            }))
        })
    }

    /// Issue a single-use door capability token (stored hashed via SHA-256).
    pub fn issue_door_token(
        &self,
        scope: &str,
        ttl_secs: u64,
        ts: u64,
    ) -> Result<String, ActuatorError> {
        let expires_ts = ts.checked_add(ttl_secs).ok_or_else(|| {
            ActuatorError::DoorInvalid("expiration is outside the supported clock range".to_string())
        })?;
        let raw = random_bytes::<24>().map_err(|e| ActuatorError::Storage(e.to_string()))?;
        let token = format!("door_{}", hex_encode(&raw));
        let token_hash = sha256_hex(token.as_bytes());
        self.with_state_mut(|st| {
            st.door_tokens.insert(
                token_hash.clone(),
                DoorTokenRecord {
                    token_hash,
                    scope: scope.to_string(),
                    expires_ts,
                    used: false,
                    used_ts: None,
                },
            );
            Ok(())
        })?;
        Ok(token)
    }

    /// Consume a single-use door token. Fails on unknown, expired, or already-used tokens.
    pub fn consume_door_token(
        &self,
        token: &str,
        expected_scope: &str,
        ts: u64,
    ) -> Result<DoorTokenRecord, ActuatorError> {
        let token_hash = sha256_hex(token.as_bytes());
        self.with_state_mut(|st| {
            let rec = st
                .door_tokens
                .get_mut(&token_hash)
                .ok_or_else(|| ActuatorError::DoorInvalid("unknown door token".to_string()))?;
            if rec.used {
                return Err(ActuatorError::DoorInvalid(
                    "door token already used".to_string(),
                ));
            }
            if ts > rec.expires_ts {
                return Err(ActuatorError::DoorInvalid("door token expired".to_string()));
            }
            if rec.scope != expected_scope && rec.scope != "*" {
                return Err(ActuatorError::DoorInvalid(format!(
                    "door token scope mismatch: expected '{}', got '{}'",
                    expected_scope, rec.scope
                )));
            }
            rec.used = true;
            rec.used_ts = Some(ts);
            Ok(rec.clone())
        })
    }
}

fn deterministic_bucket(noun: &str, target_id: &str, rev: u64) -> u8 {
    let digest = fleetd_infra::crypto::blake3_hash(format!("{noun}:{target_id}:{rev}").as_bytes());
    digest[0] % 100
}

// ---------------------------------------------------------------------------
// `actuator_review`: verdict parser + optional Ed25519 signature verification
// ---------------------------------------------------------------------------

/// Parse a review message into `acted_ok`, `acted_harmful`, or `unknown`.
pub fn parse_verdict(text: &str) -> ReviewVerdict {
    let lower = text.to_ascii_lowercase();
    let tokens: BTreeSet<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty())
        .collect();

    if tokens.contains("acted_harmful") || tokens.contains("harmful") || tokens.contains("rollback")
    {
        return ReviewVerdict::ActedHarmful;
    }
    if tokens.contains("acted_ok") || tokens.contains("approved") || tokens.contains("lgtm") {
        return ReviewVerdict::ActedOk;
    }
    ReviewVerdict::Unknown
}

/// Verify an Ed25519-signed review DM (`public_key_hex`, `sig_hex`, `message`) and parse verdict.
pub fn parse_signed_review(
    public_key_hex: &str,
    sig_hex: &str,
    message: &str,
) -> Result<ReviewVerdict, String> {
    let pk_bytes: [u8; 32] = hex_decode_lower(public_key_hex)
        .and_then(|v| v.try_into().ok())
        .ok_or_else(|| "invalid ed25519 public key hex".to_string())?;
    let sig_bytes: [u8; 64] = hex_decode_lower(sig_hex)
        .and_then(|v| v.try_into().ok())
        .ok_or_else(|| "invalid ed25519 signature hex".to_string())?;
    if !ed25519_verify(&pk_bytes, message.as_bytes(), &sig_bytes) {
        return Err("ed25519 review signature verification failed".to_string());
    }
    Ok(parse_verdict(message))
}

// ---------------------------------------------------------------------------
// `console_actuators` fold
// ---------------------------------------------------------------------------

pub fn console_actuators(dir: &Path) -> Result<Value, String> {
    let engine = ActuatorEngine::open(dir).map_err(|e| e.to_string())?;
    let st = engine.load_state_unlocked().map_err(|e| e.to_string())?;
    let mut ok_count = 0usize;
    let mut harmful_count = 0usize;
    for l in st.settled.values() {
        match l.verdict {
            ReviewVerdict::ActedOk => ok_count += 1,
            ReviewVerdict::ActedHarmful => harmful_count += 1,
            ReviewVerdict::Unknown => {}
        }
    }
    let pending_digest = st
        .actions
        .values()
        .filter(|a| {
            a.effective_level == AutonomyLevel::ActIntoDigest
                && a.status == ActionStatus::Executed
                && !a.digest_emitted
        })
        .count();
    Ok(json!({
        "toggles": {
            "actuators": st.toggles.actuators,
            "actuators_learn": st.toggles.actuators_learn,
            "effective_actuators": st.toggles.effective_actuators(),
            "effective_learn": st.toggles.effective_learn(),
        },
        "total_actions": st.actions.len(),
        "settled_ok": ok_count,
        "settled_harmful": harmful_count,
        "pending_digest": pending_digest,
        "breakers": st.breakers,
    }))
}

// ---------------------------------------------------------------------------
// CLI dispatch (`actuators`, `undo`, `digest`, `toggle`, `door`)
// ---------------------------------------------------------------------------

pub fn dispatch(verb: &str, args: &[&str], ctx: &Duty14Context) -> CommandResult {
    let engine = match ActuatorEngine::open(ctx.state_root.join("actuators")) {
        Ok(e) => e,
        Err(e) => return CommandResult::fail(1, e.to_string()),
    };
    let ts = ctx.now();

    match verb {
        "toggle" => {
            let actuators = arg_val(args, "--actuators").map(|v| v == "on" || v == "true");
            let learn = arg_val(args, "--learn").map(|v| v == "on" || v == "true");
            match engine.set_toggles(actuators, learn) {
                Ok(t) => CommandResult::ok_json(json!({
                    "actuators": t.actuators,
                    "actuators_learn": t.actuators_learn,
                    "effective_actuators": t.effective_actuators(),
                    "effective_learn": t.effective_learn(),
                })),
                Err(e) => CommandResult::fail(1, e.to_string()),
            }
        }
        "undo" => {
            let Some(action_id) = arg_val(args, "--id").or_else(|| args.first().copied()) else {
                return CommandResult::fail(2, "usage: undo <action_id> --actor <who>");
            };
            // No "owner" default: a missing actor is a refusal naming what is needed, never an
            // attribution. The receipt's actor is the only name authorized.
            let Some(actor) = arg_val(args, "--actor") else {
                return CommandResult::fail(
                    2,
                    "undo: --actor <who> is required; it must name the receipt's actor (this crate \
                     has no identity.add capability to override another actor's undo)",
                );
            };
            match engine.undo(action_id, actor, ts) {
                Ok(a) => CommandResult::ok_json(serde_json::to_value(a).unwrap_or(Value::Null)),
                Err(e) => CommandResult::fail(1, e.to_string()),
            }
        }
        "digest" => match engine.emit_digest(ts) {
            Ok(v) => CommandResult::ok_json(v),
            Err(e) => CommandResult::fail(1, e.to_string()),
        },
        "door" => match args.first().copied().unwrap_or("issue") {
            "issue" => {
                let scope = arg_val(args, "--scope").unwrap_or("*");
                let ttl: u64 = arg_val(args, "--ttl")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(300);
                match engine.issue_door_token(scope, ttl, ts) {
                    Ok(tok) => CommandResult::ok_json(
                        json!({"token": tok, "scope": scope, "ttl_secs": ttl}),
                    ),
                    Err(e) => CommandResult::fail(1, e.to_string()),
                }
            }
            "consume" => {
                let Some(tok) = arg_val(args, "--token").or_else(|| args.get(1).copied()) else {
                    return CommandResult::fail(2, "usage: door consume <token>");
                };
                let scope = arg_val(args, "--scope").unwrap_or("*");
                match engine.consume_door_token(tok, scope, ts) {
                    Ok(rec) => {
                        CommandResult::ok_json(serde_json::to_value(rec).unwrap_or(Value::Null))
                    }
                    Err(e) => CommandResult::fail(1, e.to_string()),
                }
            }
            other => CommandResult::fail(2, format!("unknown door subcommand: {other}")),
        },
        // gen3 actuator_verbs.py's default arm: `fleet actuators` lists the config, remedies, assignments and
        // sampling rate over the same console report, and reads nothing it does not print.
        "actuators" if args.iter().all(|a| matches!(*a, "--json" | "status" | "console")) => {
            match console_actuators(&ctx.state_root.join("actuators")) {
                Ok(v) => CommandResult::ok_json(v),
                Err(e) => CommandResult::fail(1, e),
            }
        }
        "actuators" => match args.first().copied().unwrap_or("status") {
            "status" | "console" => match console_actuators(&ctx.state_root.join("actuators")) {
                Ok(v) => CommandResult::ok_json(v),
                Err(e) => CommandResult::fail(1, e),
            },
            "act" => {
                let noun = arg_val(args, "--noun").unwrap_or("default");
                let target = arg_val(args, "--target").unwrap_or("item");
                let rev: u64 = arg_val(args, "--rev")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let rev_class = match arg_val(args, "--class").unwrap_or("a") {
                    "b" | "B" => Reversibility::ClassB,
                    "c" | "C" => Reversibility::ClassC,
                    _ => Reversibility::ClassA,
                };
                let payload = arg_val(args, "--payload")
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_else(|| json!({}));
                // Every act records its actor; without one there is no honest attribution.
                let Some(actor) = arg_val(args, "--actor") else {
                    return CommandResult::fail(2, "actuators act: --actor <who> is required");
                };
                match engine.compare_and_act(noun, target, rev, rev_class, payload, None, actor, ts)
                {
                    Ok(rec) => {
                        CommandResult::ok_json(serde_json::to_value(rec).unwrap_or(Value::Null))
                    }
                    Err(e) => CommandResult::fail(1, e.to_string()),
                }
            }
            "review" => {
                let text = arg_val(args, "--text").unwrap_or(&ctx.stdin);
                let verdict = parse_verdict(text);
                if let Some(action_id) = arg_val(args, "--id") {
                    match engine.settle_outcome(action_id, verdict, ts) {
                        Ok((rec, newly)) => CommandResult::ok_json(json!({
                            "settled": rec,
                            "newly_settled": newly,
                        })),
                        Err(e) => CommandResult::fail(1, e.to_string()),
                    }
                } else {
                    CommandResult::ok_json(json!({"verdict": verdict}))
                }
            }
            other => CommandResult::fail(2, format!("unknown actuators subcommand: {other}")),
        },
        other => CommandResult::fail(2, format!("unknown actuator verb: {other}")),
    }
}

#[cfg(test)]
mod shadow_env_tests {
    use super::*;

    #[test]
    fn bare_actuators_answers_the_console_report_as_gen3s_default_arm() {
        let dir = std::env::temp_dir().join(format!("g5-actuators-bare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("actuators")).unwrap();
        let ctx = Duty14Context::new(&dir, &dir).with_now(100);
        for args in [vec![], vec!["--json"], vec!["status"]] {
            let got = dispatch("actuators", &args, &ctx);
            assert_eq!(got.exit_code, 0, "fleet actuators {args:?}: {got:?}");
            let doc = got.data.expect("the report is JSON");
            assert!(doc.get("toggles").is_some() && doc.get("total_actions").is_some() && doc.get("breakers").is_some(), "{doc}");
        }
    }

    #[test]
    fn shadow_no_actuators_env_forces_all_toggles_off() {
        if std::env::var("RUN_SHADOW_ENV_CHILD").as_deref() == Ok("1") {
            let t = AliveToggles::default();
            assert!(!t.effective_actuators(), "FLEETD_SHADOW_NO_ACTUATORS=1 must force effective_actuators() false");
            assert!(!t.effective_learn(), "FLEETD_SHADOW_NO_ACTUATORS=1 must force effective_learn() false");
            assert!(!t.effective_noun("seat"), "FLEETD_SHADOW_NO_ACTUATORS=1 must force effective_noun() false");
            return;
        }
        let exe = std::env::current_exe().expect("current_exe");
        let out = std::process::Command::new(exe)
            .args(["--exact", "actuators::shadow_env_tests::shadow_no_actuators_env_forces_all_toggles_off", "--nocapture"])
            .env("RUN_SHADOW_ENV_CHILD", "1")
            .env("FLEETD_SHADOW_NO_ACTUATORS", "1")
            .output()
            .expect("spawn child test");
        assert!(
            out.status.success(),
            "child test failed under FLEETD_SHADOW_NO_ACTUATORS=1:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }
}
