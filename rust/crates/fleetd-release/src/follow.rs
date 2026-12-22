//! `fab release follow` tick, warm SIGHUP handover vs cold restart fallback,
//! `--front-down`, `--break-glass`, release-gate wall bars, inner-merge coverage,
//! scoreboard re-key, and `fab release nightly`.

use crate::{append_jsonl_line, atomic_write_file, door, read_jsonl_lines, units, validate_sha, CommandOutput, ExitCode, ReleaseError, ReleaseSettings};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FollowSettings {
    pub handover_poll_timeout_secs: u64, pub handover_poll_interval_ms: u64,
    pub break_glass_default_ttl_secs: u64, pub break_glass_min_ttl_secs: u64,
    pub break_glass_max_ttl_secs: u64, pub break_glass_lock_wait_secs: u64,
    pub min_interval_secs: u64, pub timeout_secs: u64, pub nightly_needed: usize,
    pub front_down_min_failures: usize, pub front_ready_budget_secs: u64,
    pub break_glass_ledger_filename: String, pub ready_file_rel: String, pub front_unit: String,
    pub nightly_unit_base: String, pub nightly_calendar: String, pub nightly_exec_start: String,
    pub lock_yield_retry_limit: usize,
    #[serde(default = "default_gate_hook_p99_bar_ms")] pub gate_hook_p99_bar_ms: f64,
    #[serde(default = "default_gate_min_core_speed")] pub gate_min_core_speed: f64,
    #[serde(default = "default_gate_publish_share_bar")] pub gate_publish_share_bar: f64,
    #[serde(default = "default_gate_publish_mean_bar_ms")] pub gate_publish_mean_bar_ms: f64,
}

fn default_gate_hook_p99_bar_ms() -> f64 { FollowSettings::DEFAULT_GATE_HOOK_P99_BAR_MS }
fn default_gate_min_core_speed() -> f64 { FollowSettings::DEFAULT_GATE_MIN_CORE_SPEED }
fn default_gate_publish_share_bar() -> f64 { FollowSettings::DEFAULT_GATE_PUBLISH_SHARE_BAR }
fn default_gate_publish_mean_bar_ms() -> f64 { FollowSettings::DEFAULT_GATE_PUBLISH_MEAN_BAR_MS }

impl FollowSettings {
    pub const DEFAULT_HANDOVER_POLL_TIMEOUT_SECS: u64 = 150;
    pub const DEFAULT_HANDOVER_POLL_INTERVAL_MS: u64 = 500;
    pub const DEFAULT_BREAK_GLASS_DEFAULT_TTL_SECS: u64 = 7200;
    pub const DEFAULT_BREAK_GLASS_MIN_TTL_SECS: u64 = 60;
    pub const DEFAULT_BREAK_GLASS_MAX_TTL_SECS: u64 = 604_800;
    pub const DEFAULT_BREAK_GLASS_LOCK_WAIT_SECS: u64 = 300;
    pub const DEFAULT_MIN_INTERVAL_SECS: u64 = 1800;
    pub const DEFAULT_TIMEOUT_SECS: u64 = 7200;
    pub const DEFAULT_NIGHTLY_NEEDED: usize = 1;
    pub const DEFAULT_FRONT_DOWN_MIN_FAILURES: usize = 2;
    pub const DEFAULT_FRONT_READY_BUDGET_SECS: u64 = 45;
    pub const DEFAULT_BREAK_GLASS_LEDGER_FILENAME: &'static str = "break-glass.jsonl";
    pub const DEFAULT_READY_FILE_REL: &'static str = "run/ready.json";
    /// The resident the follow's handover probe reads.
    pub const DEFAULT_FRONT_UNIT: &'static str = "fleet-fleetd-current.service";
    pub const DEFAULT_NIGHTLY_UNIT_BASE: &'static str = "fleet-release-nightly";
    pub const DEFAULT_NIGHTLY_CALENDAR: &'static str = "*-*-* 03:15:00";
    pub const DEFAULT_NIGHTLY_EXEC_START: &'static str = "/usr/local/bin/fab release nightly run";
    pub const DEFAULT_LOCK_YIELD_RETRY_LIMIT: usize = 5;
    pub const DEFAULT_GATE_HOOK_P99_BAR_MS: f64 = 1000.0;
    pub const DEFAULT_GATE_MIN_CORE_SPEED: f64 = 0.1;
    pub const DEFAULT_GATE_PUBLISH_SHARE_BAR: f64 = 0.4;
    pub const DEFAULT_GATE_PUBLISH_MEAN_BAR_MS: f64 = 25.0;
}

impl Default for FollowSettings {
    fn default() -> Self {
        Self {
            handover_poll_timeout_secs: Self::DEFAULT_HANDOVER_POLL_TIMEOUT_SECS, handover_poll_interval_ms: Self::DEFAULT_HANDOVER_POLL_INTERVAL_MS,
            break_glass_default_ttl_secs: Self::DEFAULT_BREAK_GLASS_DEFAULT_TTL_SECS, break_glass_min_ttl_secs: Self::DEFAULT_BREAK_GLASS_MIN_TTL_SECS,
            break_glass_max_ttl_secs: Self::DEFAULT_BREAK_GLASS_MAX_TTL_SECS, break_glass_lock_wait_secs: Self::DEFAULT_BREAK_GLASS_LOCK_WAIT_SECS,
            min_interval_secs: Self::DEFAULT_MIN_INTERVAL_SECS, timeout_secs: Self::DEFAULT_TIMEOUT_SECS, nightly_needed: Self::DEFAULT_NIGHTLY_NEEDED,
            front_down_min_failures: Self::DEFAULT_FRONT_DOWN_MIN_FAILURES, front_ready_budget_secs: Self::DEFAULT_FRONT_READY_BUDGET_SECS,
            break_glass_ledger_filename: Self::DEFAULT_BREAK_GLASS_LEDGER_FILENAME.to_owned(), ready_file_rel: Self::DEFAULT_READY_FILE_REL.to_owned(),
            front_unit: Self::DEFAULT_FRONT_UNIT.to_owned(), nightly_unit_base: Self::DEFAULT_NIGHTLY_UNIT_BASE.to_owned(),
            nightly_calendar: Self::DEFAULT_NIGHTLY_CALENDAR.to_owned(), nightly_exec_start: Self::DEFAULT_NIGHTLY_EXEC_START.to_owned(),
            lock_yield_retry_limit: Self::DEFAULT_LOCK_YIELD_RETRY_LIMIT, gate_hook_p99_bar_ms: Self::DEFAULT_GATE_HOOK_P99_BAR_MS,
            gate_min_core_speed: Self::DEFAULT_GATE_MIN_CORE_SPEED, gate_publish_share_bar: Self::DEFAULT_GATE_PUBLISH_SHARE_BAR,
            gate_publish_mean_bar_ms: Self::DEFAULT_GATE_PUBLISH_MEAN_BAR_MS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoverPreconditions { pub handover_supported: bool, pub ready_pid: Option<u32>, pub active_main_pid: Option<u32>, pub daemon_reload_ok: bool }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HandoverStrategy { WarmSighup { pid: u32 }, ColdRestart { reason: String, no_block: bool } }

pub fn decide_handover(pre: &HandoverPreconditions) -> HandoverStrategy {
    let cold = |reason: String| HandoverStrategy::ColdRestart { reason, no_block: true };
    if !pre.handover_supported { return cold("handover_not_supported".to_owned()); }
    if !pre.daemon_reload_ok { return cold("daemon_reload_failed".to_owned()); }
    match (pre.ready_pid, pre.active_main_pid) {
        (Some(rpid), Some(mpid)) if rpid == mpid && rpid > 0 => HandoverStrategy::WarmSighup { pid: rpid },
        (None, _) => cold("missing_ready_pid".to_owned()),
        (_, None) => cold("missing_active_main_pid".to_owned()),
        (Some(rpid), Some(mpid)) => cold(format!("pid_mismatch(ready={rpid},active_main={mpid})")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoverProbe { pub elapsed_secs: u64, pub ready_sha: Option<String>, pub ready_flag: bool, pub proc_cwd: Option<String> }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HandoverPollOutcome { WarmCompleted { elapsed_secs: u64 }, FallbackColdRestart { reason: String, no_block: bool } }

pub fn evaluate_handover_polls(probes: &[HandoverProbe], expected_sha: &str, expected_release_realpath: &str, settings: &FollowSettings) -> HandoverPollOutcome {
    for probe in probes {
        if probe.elapsed_secs > settings.handover_poll_timeout_secs {
            return HandoverPollOutcome::FallbackColdRestart { reason: format!("handover_timeout_after_{}s", settings.handover_poll_timeout_secs), no_block: true };
        }
        if probe.ready_flag && probe.ready_sha.as_deref() == Some(expected_sha) && probe.proc_cwd.as_deref() == Some(expected_release_realpath) {
            return HandoverPollOutcome::WarmCompleted { elapsed_secs: probe.elapsed_secs };
        }
    }
    HandoverPollOutcome::FallbackColdRestart { reason: "handover_not_confirmed".to_owned(), no_block: true }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestHandoverProbe { pub elapsed_secs: u64, pub active_main_pid: Option<u32>, pub ready_pid: Option<u32>, pub ready_sha: Option<String>, pub ready_flag: bool, pub proc_cwd: Option<String>, pub proc_exe: Option<String> }

fn normalize_digest_unit(text: &str) -> String {
    text.lines().map(|line| {
        let Some((lhs, rhs)) = line.split_once('=') else { return line.to_owned(); };
        if lhs != "ExecStart" { return line.to_owned(); }
        let mut parts: Vec<String> = rhs.split_whitespace().map(str::to_owned).collect();
        if let Some(first) = parts.first_mut() {
            let mut segs: Vec<&str> = first.split('/').collect();
            for i in 1..segs.len().saturating_sub(1) {
                if segs[i - 1] == "rust" && segs[i].len() == 64 && segs[i].bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) { segs[i] = "<digest>"; }
            }
            *first = segs.join("/");
        }
        format!("{lhs}={}", parts.join(" "))
    }).collect::<Vec<_>>().join("\n")
}

pub fn is_digest_only_unit_diff(was: &str, now: &str) -> bool {
    was != now && units::describe_unit_text_diff(was, now).starts_with("ExecStart; its binary rust/") && normalize_digest_unit(was) == normalize_digest_unit(now)
}

/// Judge digest-only warm handover polls: accepts readiness only from a NEW active MainPID (`!= old_main_pid`) matching `ready.json` PID, selected SHA, release `cwd`, and selected `exe`.
pub fn evaluate_digest_handover_polls(probes: &[DigestHandoverProbe], old_main_pid: u32, expected_sha: &str, expected_release_realpath: &str, expected_exe_realpath: &str, settings: &FollowSettings) -> HandoverPollOutcome {
    for probe in probes {
        if probe.elapsed_secs > settings.handover_poll_timeout_secs { return HandoverPollOutcome::FallbackColdRestart { reason: format!("handover_timeout_after_{}s", settings.handover_poll_timeout_secs), no_block: true }; }
        let new_pid = probe.active_main_pid.filter(|&pid| pid > 0 && pid != old_main_pid && probe.ready_pid == Some(pid));
        if new_pid.is_some() && probe.ready_flag && probe.ready_sha.as_deref() == Some(expected_sha) && probe.proc_cwd.as_deref() == Some(expected_release_realpath) && probe.proc_exe.as_deref() == Some(expected_exe_realpath) {
            return HandoverPollOutcome::WarmCompleted { elapsed_secs: probe.elapsed_secs };
        }
    }
    HandoverPollOutcome::FallbackColdRestart { reason: "handover_not_confirmed".to_owned(), no_block: true }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BreakGlassRequest {
    pub sha: String, pub actor: String, pub reason: String, pub ttl_secs: Option<u64>,
    /// What proved `actor` ([`admit_break_glass`]); each of its rows carries it.
    #[serde(default)] pub proof: Option<String>,
}

impl BreakGlassRequest {
    pub(crate) fn proof_extra(&self) -> BTreeMap<String, serde_json::Value> {
        self.proof.iter().map(|p| ("proof".to_owned(), serde_json::json!(p))).collect()
    }
}

/// Take the caller `proof` names as `req`'s actor, when the fleet's settings (`global`) name them the integrator
/// (`seats.integrator_seat`) or an owner (`chat.owner_names`). Err: why not. The one admission of both release doors.
pub fn admit_break_glass(global: &Path, req: &mut BreakGlassRequest, proof: Option<&fleetd_infra::breakglass::Proof>) -> Result<(), String> {
    let proof = proof.ok_or("the caller carries no proved identity, and break glass takes no name on trust")?;
    let setting = |key: &str| crate::release_follower::fleet_setting(global, key).unwrap_or_default();
    let owners: Vec<String> = setting("chat.owner_names").as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default();
    let integrator = setting("seats.integrator_seat");
    if let Some(denied) = fleetd_infra::breakglass::admit(&proof.caller, integrator.as_str().unwrap_or(""), &owners, "break glass deploys a commit past the follower's waits") {
        return Err(denied);
    }
    req.actor = proof.name_for(&req.actor)?;
    req.proof = Some(proof.by.clone());
    Ok(())
}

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
    append_jsonl_line(&ledger_path, &mk_entry(BreakGlassPhase::Intent, None, "admitted".to_owned(), req.proof_extra()))?;
    let gates = crate::probes::run_pre_flip_gates(estate_root, door::Channel::Prod, &req.sha, settings);
    match door::atomic_flip(estate_root, door::Channel::Prod, &req.sha, &gates, true, settings, now_secs) {
        Ok(outcome) => {
            let done = mk_entry(BreakGlassPhase::Outcome, Some(true), format!("flipped via {}", outcome.op_id), gate_extra(req, &gates));
            append_jsonl_line(&ledger_path, &done)?;
            Ok(done)
        }
        Err(err) => {
            let _ = append_jsonl_line(&ledger_path, &mk_entry(BreakGlassPhase::Outcome, Some(false), err.to_string(), gate_extra(req, &gates)));
            Err(err)
        }
    }
}

fn gate_extra(req: &BreakGlassRequest, gates: &door::PreFlipGateReport) -> BTreeMap<String, serde_json::Value> {
    let mut extra = req.proof_extra();
    extra.insert("gates".to_owned(), serde_json::to_value(gates).unwrap_or(serde_json::Value::Null));
    extra
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReleaseGateVerdict { Pass, Red, Unknown }

/// A declared core speed as fab writes FAB_CORE_SPEED, else 1.0: the one reader of it (fleetd_infra::time::core_speed).
pub use fleetd_infra::time::core_speed as parse_core_speed;

const GATE_CALL_FAILURES: [&str; 5] = ["denied_without_rule", "let_through", "unanswered", "transport_failed", "unjudged"];
fn gate_int(map: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<i64> { map.get(key)?.as_i64() }
fn gate_number(val: &serde_json::Value) -> Option<f64> { val.as_f64().filter(|n| n.is_finite()) }

fn gate_verdict_matches(report: &serde_json::Value, job_passed: bool, settings: &FollowSettings) -> bool {
    let Some(obj) = report.as_object() else { return false; };
    if obj.get("ran").and_then(serde_json::Value::as_bool) != Some(true) || obj.get("pass").and_then(serde_json::Value::as_bool) != Some(job_passed) { return false; }
    let (Some(counts), Some(clauses)) = (obj.get("counts").and_then(serde_json::Value::as_object), obj.get("clauses").and_then(serde_json::Value::as_object)) else { return false; };
    let (Some(calls), Some(verbs), Some(ref_denies)) = (gate_int(counts, "calls"), gate_int(counts, "verbs"), gate_int(counts, "reference_denies")) else { return false; };
    if calls < 1 || verbs < 1 || ref_denies < 1 { return false; }
    let mut call_fail_ok = [false; 5];
    for (idx, key) in GATE_CALL_FAILURES.iter().enumerate() {
        let Some(v) = gate_int(counts, key).filter(|v| (0..=calls).contains(v)) else { return false; };
        call_fail_ok[idx] = v == 0;
    }
    let Some(verbs_failed) = gate_int(counts, "verbs_failed_or_late").filter(|v| (0..=verbs).contains(v)) else { return false; };
    let (Some(p99), Some(bar)) = (counts.get("hook_p99_ms").and_then(gate_number), counts.get("hook_p99_bar_ms").and_then(gate_number)) else { return false; };
    if p99 < 0.0 || bar != settings.gate_hook_p99_bar_ms { return false; }
    let speed = match counts.get("core_speed") { None => 1.0, Some(v) => match gate_number(v) { Some(s) => s, None => return false } };
    if speed < settings.gate_min_core_speed { return false; }
    let Some(publish) = counts.get("chat_delivery_publish").and_then(serde_json::Value::as_object) else { return false; };
    let (Some(pub_calls), Some(share), Some(mean_ms)) = (gate_int(publish, "calls"), publish.get("share").and_then(gate_number), publish.get("mean_ms").and_then(gate_number)) else { return false; };
    if pub_calls < 1 || share < 0.0 || mean_ms < 0.0 { return false; }
    let Some(fds) = counts.get("front_fds").and_then(serde_json::Value::as_object) else { return false; };
    let (Some(peak), Some(limit), Some(samples)) = (gate_int(fds, "peak"), gate_int(fds, "limit"), gate_int(fds, "samples")) else { return false; };
    if peak < 1 || limit < 1 || samples < 1 { return false; }
    let expected: [(&str, bool); 9] = [
        (GATE_CALL_FAILURES[0], call_fail_ok[0]), (GATE_CALL_FAILURES[1], call_fail_ok[1]),
        (GATE_CALL_FAILURES[2], call_fail_ok[2]), (GATE_CALL_FAILURES[3], call_fail_ok[3]), (GATE_CALL_FAILURES[4], call_fail_ok[4]),
        ("hook_p99", p99 < settings.gate_hook_p99_bar_ms / speed), ("verbs", verbs_failed == 0),
        ("chat_delivery_publish", share < settings.gate_publish_share_bar && mean_ms < settings.gate_publish_mean_bar_ms / speed),
        ("front_fds", i128::from(peak) * 2 < i128::from(limit)),
    ];
    clauses.len() == expected.len() && expected.iter().all(|(k, v)| clauses.get(*k).and_then(serde_json::Value::as_bool) == Some(*v)) && expected.iter().all(|(_, v)| *v) == job_passed
}

pub fn judge_release_gate_report(report: &serde_json::Value, job_passed: bool, settings: &FollowSettings) -> ReleaseGateVerdict {
    if !gate_verdict_matches(report, job_passed, settings) { ReleaseGateVerdict::Unknown }
    else if job_passed { ReleaseGateVerdict::Pass } else { ReleaseGateVerdict::Red }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandStepVerdict {
    pub base: String, pub tree: String, pub green: bool,
    #[serde(default)] pub left_count: usize, #[serde(default)] pub left_names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FollowWalkStep {
    pub before: String, pub after: String, pub tree: String,
    pub keeper_green: Option<bool>, pub land_verdict: Option<LandStepVerdict>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FollowWalkResult {
    pub selected: Option<String>, pub selected_base: Option<String>,
    pub unverdicted: Option<String>, pub tip_why: Option<String>, pub covered_inner: Vec<String>,
}

fn short12(s: &str) -> &str { &s[..s.char_indices().nth(12).map_or(s.len(), |(i, _)| i)] }

pub fn judged_over(step: &FollowWalkStep, before: &str) -> Result<(), String> {
    let short = short12(&step.after);
    let Some(v) = &step.land_verdict else { return Err(format!("{short} records no land verdict of its own")); };
    if !(v.green && v.base == before && v.tree == step.tree) {
        return Err(format!("{short} land verdict does not cover {}", short12(before)));
    }
    Ok(())
}

fn usable_land_verdict(step: &FollowWalkStep, before: &str) -> Result<(), String> {
    judged_over(step, before)?;
    let short = short12(&step.after);
    let v = step.land_verdict.as_ref().expect("judged_over requires land_verdict");
    let named: BTreeSet<&str> = v.left_names.iter().map(String::as_str).filter(|s| !s.is_empty()).collect();
    if v.left_count > 0 && named.len() != v.left_count {
        let how = if named.is_empty() { ", naming none".to_owned() } else { format!(", naming {}", named.len()) };
        return Err(format!("land {short}'s rung left {} module(s) to the keeper{how}", v.left_count));
    }
    Ok(())
}

fn find_train_tip(steps: &[FollowWalkStep], at: usize, before: &str) -> Option<usize> {
    if steps[at].land_verdict.is_some() { return None; }
    for (j, cand) in steps.iter().enumerate().skip(at + 1) {
        if cand.land_verdict.is_some() { return judged_over(cand, before).is_ok().then_some(j); }
        if cand.keeper_green.is_some() { return None; }
    }
    None
}

pub fn walk_follow_chain(steps: &[FollowWalkStep], tried: &BTreeSet<String>) -> FollowWalkResult {
    let (mut inner, mut over, mut covered_inner) = (BTreeSet::new(), BTreeMap::<String, String>::new(), Vec::new());
    let (mut selected, mut selected_base, mut unverdicted, mut tip_why) = (None, None, None, None);
    for (at, step) in steps.iter().enumerate() {
        if inner.contains(&step.after) { continue; }
        let before = over.get(&step.after).map(String::as_str).unwrap_or(&step.before);
        let short = short12(&step.after);
        if let Some(kg) = step.keeper_green {
            if kg {
                if !tried.contains(&step.after) { selected = Some(step.after.clone()); selected_base = Some(before.to_owned()); }
            } else { tip_why = Some(format!("{short} held by keeper")); break; }
            continue;
        }
        if let Some(tip) = find_train_tip(steps, at, before) {
            for s in &steps[at..tip] { if inner.insert(s.after.clone()) { covered_inner.push(s.after.clone()); } }
            over.insert(steps[tip].after.clone(), before.to_owned());
            continue;
        }
        match usable_land_verdict(step, before) {
            Ok(()) => { if !tried.contains(&step.after) { selected = Some(step.after.clone()); selected_base = Some(before.to_owned()); } }
            Err(why) => { if step.land_verdict.is_none() { unverdicted = Some(step.after.clone()); } tip_why = Some(why); break; }
        }
    }
    FollowWalkResult { selected, selected_base, unverdicted, tip_why, covered_inner }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PostFlipAction { FollowOk { candidate: String }, RolledBack { previous: String }, NoFlip }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScoreboardRekeyOutcome {
    Triggered { sha: String, state: String },
    SkippedNotLive { target_sha: String, live_sha: Option<String> },
    FailedOpen { sha: String, error: String },
}

pub fn live_release_sha(estate_root: &Path, channel: door::Channel, settings: &door::DoorSettings) -> Option<String> {
    door::read_link_sha(&channel.front_link(estate_root, settings)).or_else(|| door::read_link_sha(&channel.current_link(estate_root, settings)))
}

pub fn default_scoreboard_trigger(estate_root: &Path, sha: &str) -> Result<String, String> {
    let bytes = serde_json::to_vec(&serde_json::json!({ "sha": sha })).map_err(|e| e.to_string())?;
    atomic_write_file(&estate_root.join("scoreboard-target.json"), &bytes).map_err(|e| e.to_string())?;
    Ok("recorded".to_owned())
}

pub fn trigger_scoreboard_on_flip<F: FnOnce(&str) -> Result<String, String>>(
    estate_root: &Path, channel: door::Channel, action: &PostFlipAction, settings: &ReleaseSettings, trigger: F,
) -> Option<ScoreboardRekeyOutcome> {
    let target = match action {
        PostFlipAction::FollowOk { candidate } => candidate.as_str(),
        PostFlipAction::RolledBack { previous } => previous.as_str(),
        PostFlipAction::NoFlip => return None,
    };
    let live = live_release_sha(estate_root, channel, &settings.door);
    if live.as_deref() != Some(target) { return Some(ScoreboardRekeyOutcome::SkippedNotLive { target_sha: target.to_owned(), live_sha: live }); }
    Some(match trigger(target) {
        Ok(state) => ScoreboardRekeyOutcome::Triggered { sha: target.to_owned(), state },
        Err(error) => ScoreboardRekeyOutcome::FailedOpen { sha: target.to_owned(), error },
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FollowAction {
    Status,
    Run { timer: bool, front_down: Option<String>, preconditions: Option<HandoverPreconditions>, probes: Vec<HandoverProbe> },
    BreakGlass(BreakGlassRequest),
    JudgeGate { report: serde_json::Value, job_passed: bool },
    HandRollback { target_sha: String, actor: String, reason: String, proof: String },
    SelectCandidate { steps: Vec<FollowWalkStep>, tried: BTreeSet<String> },
    CanaryCheck {
        channel: door::Channel, current_sha: String, rollback_target_sha: String,
        incarnation: String, flip_ts: u64, readings: Vec<crate::canary::ReleaseHealth>,
    },
    DigestHandover {
        unit_was: String, unit_now: String, old_main_pid: u32, target_sha: String,
        release_realpath: String, exe_realpath: String, preconditions: HandoverPreconditions, probes: Vec<DigestHandoverProbe>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NightlyAction { Status, Run { dry_run: bool }, InstallTimer { path_input: units::UnitPathInput } }

fn env_home_dir(vars: &[&str], fallback_sub: &str) -> Option<std::path::PathBuf> {
    vars.iter().find_map(|k| std::env::var_os(k).filter(|v| !v.is_empty()).map(std::path::PathBuf::from))
        .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|h| std::path::PathBuf::from(h).join(fallback_sub)))
}

fn keeper_record_for(estate_root: &Path, settings: &ReleaseSettings, live: &str) -> Option<crate::releaselag::KeeperRecord> {
    let fab = settings.fab_home.as_deref().map(std::path::Path::to_path_buf).or_else(fleetd_infra::fabhome::fab_home);
    crate::releaselag::keeper_record_for(fab.as_deref(), crate::releaselag::home_repo(estate_root, live, &settings.door).as_deref())
}

fn read_follow_enabled_and_pause(fab_home: Option<&Path>) -> Result<(bool, Option<crate::releaselag::DeclaredPause>), String> {
    let Some(fab) = fab_home.map(Path::to_path_buf).or_else(fleetd_infra::fabhome::fab_home) else { return Ok((true, None)); };
    let settings_path = fab.join("_global/settings.json");
    let raw = match fleetd_infra::fs::read_regular(&settings_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((true, None)),
        Err(e) => return Err(format!("read {}: {e}", settings_path.display())),
    };
    let doc: serde_json::Value = serde_json::from_slice(&raw).map_err(|e| format!("parse {}: {e}", settings_path.display()))?;
    if doc.get(crate::releaselag::FOLLOW_ENABLED_KEY).and_then(serde_json::Value::as_bool).unwrap_or(true) { return Ok((true, None)); }
    let mut ledgers = vec![fab.join("_global/settings-changes.jsonl")];
    if let Some(p) = env_home_dir(&["FLEET_HOME", "MELD_HOME"], ".fleet").map(|f| f.join("_global/settings-changes.jsonl")).filter(|p| *p != ledgers[0]) { ledgers.push(p); }
    let refs: Vec<&Path> = ledgers.iter().map(std::path::PathBuf::as_path).collect();
    Ok((false, crate::releaselag::read_declared_follow_pause(&refs)?))
}

pub(crate) fn write_last_decision(fab_home: Option<&Path>, subdir: &str, row: &serde_json::Value) {
    let Some(fab) = fab_home.map(Path::to_path_buf).or_else(fleetd_infra::fabhome::fab_home) else { return };
    let dir = fab.join("_global/.state").join(subdir);
    if std::fs::create_dir_all(&dir).is_ok() {
        let body = fleetd_infra::pyjson::dumps_value(row, Some(1), true);
        let _ = fleetd_infra::fs::replace_atomic(&dir.join("last-decision.json"), body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
    }
}

fn record_last_decision(fab_home: Option<&Path>, now_secs: u64, action: &str, why: &str, live: Option<&str>, candidate: Option<&str>) {
    let at = fleetd_infra::time::UtcTimestamp::from_unix_parts(now_secs as i64, 0).map(fleetd_infra::time::UtcTimestamp::format_utc_seconds).unwrap_or_default();
    fn short(s: Option<&str>) -> Option<&str> { s.filter(|v| !v.is_empty()).map(short12) }
    write_last_decision(fab_home, "release-follow", &serde_json::json!({
        "action": action, "at": at, "candidate": short(candidate), "epoch": now_secs,
        "live": short(live), "verdict": "unknown", "verdict_age_s": null, "verdict_why": "", "why": why,
    }));
}

/// When the live release arrived: the oldest `ts` in the estate journal that names it, falling back to the release's own `artifact-manifest.json` `minted_at`.
fn read_arrival_at(estate_root: &Path, target_sha: &str, settings: &ReleaseSettings) -> Option<i64> {
    // An unreadable journal must not hide the manifest clock: both are door-stamped arrival evidence.
    let journal = door::read_journal(&estate_root.join(&settings.door.journal_filename)).unwrap_or_default();
    // `recovered` rows carry the recovery clock, not the arrival clock: never age from them.
    let mut arrival: Option<i64> = journal.iter()
        .filter(|e| e.to_sha == target_sha && !e.recovered && e.ts > 0)
        .map(|e| i64::try_from(e.ts).unwrap_or(i64::MAX))
        .min();
    let manifest = estate_root.join(&settings.door.releases_dir).join(target_sha).join(&settings.door.manifest_filename);
    if let Ok(bytes) = fleetd_infra::fs::read_regular(&manifest) {
        if let Ok(m) = serde_json::from_slice::<door::ArtifactManifest>(&bytes) {
            let minted = i64::try_from(m.minted_at).unwrap_or(i64::MAX);
            arrival = Some(arrival.map_or(minted, |a| a.min(minted)));
        }
    }
    arrival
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
        FollowAction::Run { timer, front_down, preconditions, probes } => {
            if estate_root.join(&settings.door.journal_filename).exists() {
                let _ = door::recover_journal(estate_root, &settings.door, now_secs);
            }
            if let Some(target_sha) = front_down {
                validate_sha(&target_sha, settings.sha_hex_len)?;
                let gates = crate::probes::run_pre_flip_gates(estate_root, door::Channel::Prod, &target_sha, settings);
                let outcome = door::atomic_flip(estate_root, door::Channel::Prod, &target_sha, &gates, true, settings, now_secs)?;
                let scoreboard = trigger_scoreboard_on_flip(estate_root, door::Channel::Prod, &PostFlipAction::FollowOk { candidate: target_sha.clone() }, settings, |sha| default_scoreboard_trigger(estate_root, sha));
                let why = format!("front-down recovery flipped to {target_sha}");
                record_last_decision(settings.fab_home.as_deref(), now_secs, "follow", &why, Some(&target_sha), Some(&target_sha));
                return Ok(CommandOutput::ok(why, Some(serde_json::json!({ "outcome": serde_json::to_value(&outcome)?, "gates": serde_json::to_value(&gates)?, "scoreboard": scoreboard }))));
            }
            let Some(target_sha) = door::read_link_sha(&door::Channel::Prod.current_link(estate_root, &settings.door)) else {
                record_last_decision(settings.fab_home.as_deref(), now_secs, "none", &format!("no release is live on {} (neither front nor current selects one)", estate_root.display()), None, None);
                return Ok(CommandOutput::with_exit(ExitCode::Ok, "follow: no active current release", "", Some(serde_json::json!({ "timer": timer, "noop": true }))));
            };
            match read_follow_enabled_and_pause(settings.fab_home.as_deref()) {
                Ok((true, _)) => {}
                Ok((false, pause)) => {
                    let lag = crate::releaselag::evaluate_lag_with_pause(&crate::releaselag::LagInput {
                        live: target_sha.clone(), arrival_at: None, newest_at: None, now: now_secs as i64,
                        facts: crate::releaselag::FollowFact::None { candidate: None, live: Some(target_sha.clone()), why: Some("release.follow_enabled is off".to_owned()) },
                        keeper_lock_began: None, keeper_record: keeper_record_for(estate_root, settings, &target_sha), decided_at: None, behind: None,
                    }, &settings.lag, false, pause.as_ref());
                    let held = lag.state == crate::releaselag::LagState::Held;
                    let msg = if held { lag.held_line.clone().unwrap_or_default() } else { format!("release stuck: {}", lag.reason.as_deref().unwrap_or("release.follow_enabled is off")) };
                    record_last_decision(settings.fab_home.as_deref(), now_secs, "none", lag.reason.as_deref().unwrap_or(&msg), Some(&target_sha), None);
                    return Ok(CommandOutput::ok(msg, Some(serde_json::json!({ "timer": timer, "sha": target_sha, "paused": held, "page": lag.should_page(), "held_line": lag.held_line, "release_lag": lag }))));
                }
                Err(why) => return Err(ReleaseError::Blocked(why)),
            }
            let release_dir = door::Channel::Prod.releases_root(estate_root, &settings.door).join(&target_sha);
            let realpath = release_dir.canonicalize().unwrap_or(release_dir).display().to_string();
            let pre = preconditions.unwrap_or(HandoverPreconditions { handover_supported: false, ready_pid: None, active_main_pid: None, daemon_reload_ok: false });
            let strategy = decide_handover(&pre);
            let poll_outcome = match &strategy {
                HandoverStrategy::WarmSighup { .. } => Some(evaluate_handover_polls(&probes, &target_sha, &realpath, &settings.follow)),
                HandoverStrategy::ColdRestart { .. } => None,
            };
            let arrival = read_arrival_at(estate_root, &target_sha, settings);
            let release_lag = crate::releaselag::evaluate_lag(&crate::releaselag::LagInput {
                live: target_sha.clone(), arrival_at: arrival, newest_at: None, now: now_secs as i64,
                facts: crate::releaselag::FollowFact::None { candidate: Some(target_sha.clone()), live: Some(target_sha.clone()), why: Some("follow run completed".to_owned()) },
                keeper_lock_began: None, keeper_record: keeper_record_for(estate_root, settings, &target_sha), decided_at: i64::try_from(now_secs).ok(), behind: None,
            }, &settings.lag);
            record_last_decision(settings.fab_home.as_deref(), now_secs, "none", "follow run completed", Some(&target_sha), Some(&target_sha));
            Ok(CommandOutput::ok(format!("follow run sha={target_sha} strategy={strategy:?}"), Some(serde_json::json!({ "timer": timer, "sha": target_sha, "strategy": strategy, "poll_outcome": poll_outcome, "release_lag": release_lag }))))
        }
        FollowAction::BreakGlass(req) => {
            let entry = execute_break_glass(estate_root, &req, settings, now_secs)?;
            let _ = trigger_scoreboard_on_flip(estate_root, door::Channel::Prod, &PostFlipAction::FollowOk { candidate: entry.sha.clone() }, settings, |sha| default_scoreboard_trigger(estate_root, sha));
            Ok(CommandOutput::ok(format!("break-glass applied sha={} actor={}", entry.sha, entry.actor), Some(serde_json::to_value(&entry)?)))
        }
        FollowAction::SelectCandidate { steps, tried } => {
            let walked = walk_follow_chain(&steps, &tried);
            Ok(CommandOutput::ok(format!("follow select: selected={}", walked.selected.as_deref().unwrap_or("<none>")), Some(serde_json::to_value(&walked)?)))
        }
        FollowAction::JudgeGate { report, job_passed } => {
            let verdict = judge_release_gate_report(&report, job_passed, &settings.follow);
            let node_core_speed = fleetd_infra::time::node_core_speed();
            let exit = match verdict { ReleaseGateVerdict::Pass => ExitCode::Ok, ReleaseGateVerdict::Red => ExitCode::Blocked, ReleaseGateVerdict::Unknown => ExitCode::Err };
            Ok(CommandOutput::with_exit(exit, format!("release gate verdict={verdict:?} node_core_speed={node_core_speed}"), "", Some(serde_json::json!({ "verdict": verdict, "node_core_speed": node_core_speed }))))
        }
        FollowAction::HandRollback { target_sha, actor, reason, proof } => {
            let outcome = door::hand_rollback(estate_root, door::Channel::Prod, &target_sha, &actor, &reason, &proof, settings, now_secs)?;
            Ok(CommandOutput::ok(format!("hand-rolled back production -> {} (actor={actor})", outcome.to_sha), Some(serde_json::to_value(&outcome)?)))
        }
        FollowAction::CanaryCheck { channel, current_sha, rollback_target_sha, incarnation, flip_ts, readings } => {
            let outcome = crate::canary::evaluate_and_act_with_scoreboard(
                estate_root, channel, &current_sha, &rollback_target_sha, &incarnation, flip_ts, &readings, settings, now_secs,
                |sha| default_scoreboard_trigger(estate_root, sha),
            )?;
            Ok(CommandOutput::ok(format!("canary check: decision={:?} rollback={}", outcome.decision, outcome.rollback_performed), Some(serde_json::to_value(&outcome)?)))
        }
        FollowAction::DigestHandover { unit_was, unit_now, old_main_pid, target_sha, release_realpath, exe_realpath, preconditions, probes } => {
            let digest_only = is_digest_only_unit_diff(&unit_was, &unit_now);
            let strategy = if digest_only { decide_handover(&preconditions) } else { HandoverStrategy::ColdRestart { reason: "unit_change_not_digest_only".to_owned(), no_block: true } };
            let live_probes = if probes.is_empty() && matches!(strategy, HandoverStrategy::WarmSighup { .. }) {
                crate::probes::probe_digest_handover_once(estate_root, Path::new("/proc"), &settings.follow.front_unit, 0, &settings.follow, &crate::probes::LinuxUnitInspector::default()).map(|p| vec![p]).unwrap_or_default()
            } else { probes };
            let poll_outcome = matches!(strategy, HandoverStrategy::WarmSighup { .. }).then(|| evaluate_digest_handover_polls(&live_probes, old_main_pid, &target_sha, &release_realpath, &exe_realpath, &settings.follow));
            Ok(CommandOutput::ok(format!("digest handover digest_only={digest_only} strategy={strategy:?}"), Some(serde_json::json!({ "digest_only": digest_only, "strategy": strategy, "poll_outcome": poll_outcome }))))
        }
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else { return false; };
    if !meta.is_file() { return false; }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    { true }
}

fn resolve_nightly_exec_start(estate_root: &Path, path_input: &units::UnitPathInput, settings: &ReleaseSettings) -> Result<String, ReleaseError> {
    if settings.follow.nightly_exec_start != FollowSettings::DEFAULT_NIGHTLY_EXEC_START {
        return Ok(settings.follow.nightly_exec_start.clone());
    }
    let search_path = units::unit_path(path_input, &settings.units)?;
    for dir in search_path.split(':') {
        let cand = Path::new(dir).join("fab");
        if is_executable_file(&cand) { return Ok(format!("{} release nightly run", cand.display())); }
    }
    let estate_fab = estate_root.join("bin").join("fab");
    if is_executable_file(&estate_fab) && !estate_fab.to_string_lossy().contains(['\n', '\r', '\0']) {
        return Ok(format!("{} release nightly run", estate_fab.display()));
    }
    Ok(FollowSettings::DEFAULT_NIGHTLY_EXEC_START.to_owned())
}

pub fn run_nightly_action(estate_root: &Path, action: NightlyAction, settings: &ReleaseSettings, now_secs: u64) -> Result<CommandOutput, ReleaseError> {
    match action {
        NightlyAction::Status => {
            crate::nightly::answer_to_output(crate::nightly::serve_nightly_status(settings, &crate::argv::NightlyOptions::default(), now_secs))
        }
        NightlyAction::Run { dry_run } => {
            let opts = crate::argv::NightlyOptions { dry_run, ..Default::default() };
            crate::nightly::answer_to_output(crate::nightly::serve_nightly_run(settings, &opts, now_secs))
        }
        NightlyAction::InstallTimer { path_input } => {
            let scope = units::effective_estate_scope(door::Channel::Prod, settings.door.estate_scope.as_deref())?;
            let base_name = units::scoped_unit_name(scope.as_deref(), &settings.follow.nightly_unit_base)?;
            let exec_start = resolve_nightly_exec_start(estate_root, &path_input, settings)?;
            let spec = units::TimerUnitSpec {
                base_name, description: "Fleet nightly release check".to_owned(),
                exec_start, on_calendar: settings.follow.nightly_calendar.clone(),
                persistent: true, slice_policy: units::SlicePolicy::fleet_default(&settings.units), path_input, path_exists_trigger: None,
            };
            let bundle = units::render_timer_units(&spec, &settings.units)?;
            Ok(CommandOutput::ok(format!("rendered {} + {}", bundle.service_name, bundle.timer_name), Some(serde_json::to_value(&bundle)?)))
        }
    }
}

#[cfg(test)]
mod panic_audit_tests {
    use super::*;

    #[test]
    fn judged_over_and_walk_follow_chain_non_ascii_sha_do_not_panic() {
        let step = FollowWalkStep {
            before: "bbbbbbbbbbbé".into(),
            after: "aaaaaaaaaaaé".into(),
            tree: "t".into(),
            keeper_green: None,
            land_verdict: None,
        };
        assert!(judged_over(&step, "bbbbbbbbbbbé").is_err());
        let res = walk_follow_chain(&[step], &BTreeSet::new());
        assert!(res.tip_why.is_some());
    }
}
