//! `fab release follow`: status, break glass and the hand rollback of the door's own estate. The pass that puts releases
//! live is `release_follower`.

use crate::{append_jsonl_line, door, read_jsonl_lines, validate_sha, CommandOutput, ReleaseError, ReleaseSettings};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FollowSettings {
    pub break_glass_default_ttl_secs: u64, pub break_glass_min_ttl_secs: u64,
    pub break_glass_max_ttl_secs: u64, pub break_glass_lock_wait_secs: u64,
    pub break_glass_ledger_filename: String,
}

impl FollowSettings {
    pub const DEFAULT_BREAK_GLASS_DEFAULT_TTL_SECS: u64 = 7200;
    pub const DEFAULT_BREAK_GLASS_MIN_TTL_SECS: u64 = 60;
    pub const DEFAULT_BREAK_GLASS_MAX_TTL_SECS: u64 = 604_800;
    pub const DEFAULT_BREAK_GLASS_LOCK_WAIT_SECS: u64 = 300;
    pub const DEFAULT_BREAK_GLASS_LEDGER_FILENAME: &'static str = "break-glass.jsonl";
    /// The front's unit: `release.follow.front_unit`'s default.
    pub const DEFAULT_FRONT_UNIT: &'static str = "fleet-fleetd-current.service";
}

impl Default for FollowSettings {
    fn default() -> Self {
        Self {
            break_glass_default_ttl_secs: Self::DEFAULT_BREAK_GLASS_DEFAULT_TTL_SECS, break_glass_min_ttl_secs: Self::DEFAULT_BREAK_GLASS_MIN_TTL_SECS,
            break_glass_max_ttl_secs: Self::DEFAULT_BREAK_GLASS_MAX_TTL_SECS, break_glass_lock_wait_secs: Self::DEFAULT_BREAK_GLASS_LOCK_WAIT_SECS,
            break_glass_ledger_filename: Self::DEFAULT_BREAK_GLASS_LEDGER_FILENAME.to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BreakGlassRequest { pub sha: String, pub actor: String, pub reason: String, pub ttl_secs: Option<u64> }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BreakGlassPhase { Intent, Outcome }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BreakGlassLedgerEntry {
    pub ts: u64, pub phase: BreakGlassPhase, pub sha: String, pub actor: String, pub reason: String,
    pub ttl_secs: u64, pub expires_at: u64, pub succeeded: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub detail: Option<String>,
    #[serde(default, flatten)] pub extra: BTreeMap<String, serde_json::Value>,
}

/// Why break glass refuses a name typed on a command line: the owner's counts only with his signed-in press behind it, which
/// records through [`crate::release_follower::record_break_glass`] itself. None for every other name. His names are
/// `chat.owner_names`, else the login, and always the word `owner` (fleetd_seats::wake::rest reads them the same way).
pub fn typed_owner(global: &Path, actor: &str) -> Option<String> {
    let typed = actor.trim().trim_start_matches('@').to_lowercase();
    let set = crate::release_follower::fleet_setting(global, "chat.owner_names");
    let mut names: Vec<String> = set.as_ref().and_then(serde_json::Value::as_array).into_iter().flatten()
        .filter_map(|v| v.as_str()).map(|n| n.trim().to_lowercase()).filter(|n| !n.is_empty()).collect();
    if names.is_empty() { names.extend(["LOGNAME", "USER"].iter().find_map(|k| std::env::var(k).ok()).map(|n| n.to_lowercase())); }
    (typed == "owner" || names.contains(&typed)).then(|| format!(
        "break glass refused, nothing recorded: {} is the owner's name, and a typed one proves nobody. He presses Break glass on the console's Landed page, signed in", actor.trim()))
}

pub fn execute_break_glass(estate_root: &Path, req: &BreakGlassRequest, settings: &ReleaseSettings, now_secs: u64) -> Result<BreakGlassLedgerEntry, ReleaseError> {
    validate_sha(&req.sha, settings.sha_hex_len)?;
    if req.actor.trim().is_empty() { return Err(ReleaseError::Usage("break-glass requires non-empty actor".to_owned())); }
    if req.reason.trim().is_empty() { return Err(ReleaseError::Usage("break-glass requires non-empty reason".to_owned())); }
    let ttl = req.ttl_secs.unwrap_or(settings.follow.break_glass_default_ttl_secs);
    if ttl == 0 || ttl > settings.follow.break_glass_max_ttl_secs {
        return Err(ReleaseError::Blocked(format!("break-glass ttl {ttl}s outside 1..={}s", settings.follow.break_glass_max_ttl_secs)));
    }
    let (ledger_path, expires_at) = (estate_root.join(&settings.follow.break_glass_ledger_filename), now_secs.saturating_add(ttl));
    let mk_entry = |phase, succeeded, detail, extra| BreakGlassLedgerEntry {
        ts: now_secs, phase, sha: req.sha.clone(), actor: req.actor.clone(), reason: req.reason.clone(),
        ttl_secs: ttl, expires_at, succeeded, detail: Some(detail), extra,
    };
    append_jsonl_line(&ledger_path, &mk_entry(BreakGlassPhase::Intent, None, "admitted".to_owned(), BTreeMap::new()))?;
    let gates = crate::probes::run_pre_flip_gates(estate_root, door::Channel::Prod, &req.sha, settings);
    match door::atomic_flip(estate_root, door::Channel::Prod, &req.sha, &gates, true, settings, now_secs) {
        Ok(outcome) => {
            let done = mk_entry(BreakGlassPhase::Outcome, Some(true), format!("flipped via {}", outcome.op_id), gate_extra(&gates));
            append_jsonl_line(&ledger_path, &done)?;
            Ok(done)
        }
        Err(err) => {
            let _ = append_jsonl_line(&ledger_path, &mk_entry(BreakGlassPhase::Outcome, Some(false), err.to_string(), gate_extra(&gates)));
            Err(err)
        }
    }
}

fn gate_extra(gates: &door::PreFlipGateReport) -> BTreeMap<String, serde_json::Value> {
    BTreeMap::from([("gates".to_owned(), serde_json::to_value(gates).unwrap_or(serde_json::Value::Null))])
}

pub fn live_release_sha(estate_root: &Path, channel: door::Channel, settings: &door::DoorSettings) -> Option<String> {
    door::read_link_sha(&channel.front_link(estate_root, settings)).or_else(|| door::read_link_sha(&channel.current_link(estate_root, settings)))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FollowAction {
    Status,
    BreakGlass(BreakGlassRequest),
    HandRollback { target_sha: String, actor: String, reason: String },
    CanaryCheck {
        channel: door::Channel, current_sha: String, rollback_target_sha: String,
        incarnation: String, flip_ts: u64, readings: Vec<crate::canary::ReleaseHealth>,
    },
}

pub(crate) fn write_last_decision(fab_home: Option<&Path>, subdir: &str, row: &serde_json::Value) {
    let Some(fab) = fab_home.map(Path::to_path_buf).or_else(fleetd_infra::fabhome::fab_home) else { return };
    let dir = fab.join("_global/.state").join(subdir);
    if std::fs::create_dir_all(&dir).is_ok() {
        let body = fleetd_infra::pyjson::dumps_value(row, Some(1), true);
        let _ = fleetd_infra::fs::replace_atomic(&dir.join("last-decision.json"), body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
    }
}

pub fn run_follow_action(estate_root: &Path, action: FollowAction, settings: &ReleaseSettings, now_secs: u64) -> Result<CommandOutput, ReleaseError> {
    match action {
        FollowAction::Status => {
            let current = door::read_link_sha(&door::Channel::Prod.current_link(estate_root, &settings.door));
            let front = door::read_link_sha(&door::Channel::Prod.front_link(estate_root, &settings.door));
            let ledger: Vec<BreakGlassLedgerEntry> = read_jsonl_lines(&estate_root.join(&settings.follow.break_glass_ledger_filename))?;
            Ok(CommandOutput::ok(
                format!("follow status: current={} front={} break_glass_entries={}", current.as_deref().unwrap_or("<none>"), front.as_deref().unwrap_or("<none>"), ledger.len()),
                Some(serde_json::json!({ "current": current, "front": front, "break_glass_entries": ledger.len() })),
            ))
        }
        FollowAction::BreakGlass(req) => {
            let entry = execute_break_glass(estate_root, &req, settings, now_secs)?;
            Ok(CommandOutput::ok(format!("break-glass applied sha={} actor={}", entry.sha, entry.actor), Some(serde_json::to_value(&entry)?)))
        }
        FollowAction::HandRollback { target_sha, actor, reason } => {
            let outcome = door::hand_rollback(estate_root, door::Channel::Prod, &target_sha, &actor, &reason, settings, now_secs)?;
            Ok(CommandOutput::ok(format!("hand-rolled back production -> {} (actor={actor}){}", outcome.to_sha, door::RESTART_OWED), Some(serde_json::to_value(&outcome)?)))
        }
        FollowAction::CanaryCheck { channel, current_sha, rollback_target_sha, incarnation, flip_ts, readings } => {
            let outcome = crate::canary::evaluate_and_act(
                estate_root, channel, &current_sha, &rollback_target_sha, &incarnation, flip_ts, &readings, settings, now_secs,
            )?;
            Ok(CommandOutput::ok(format!("canary check: decision={:?} rollback={}", outcome.decision, outcome.rollback_performed), Some(serde_json::to_value(&outcome)?)))
        }
    }
}
