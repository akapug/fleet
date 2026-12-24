//! `fab release follow` tick, warm SIGHUP handover vs cold restart fallback,
//! `--front-down`, `--break-glass` and `fab release nightly`.

use crate::{append_jsonl_line, door, read_jsonl_lines, units, validate_sha, CommandOutput, ExitCode, ReleaseError, ReleaseSettings};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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
}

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
            lock_yield_retry_limit: Self::DEFAULT_LOCK_YIELD_RETRY_LIMIT,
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

fn short12(s: &str) -> &str { &s[..s.char_indices().nth(12).map_or(s.len(), |(i, _)| i)] }

pub fn live_release_sha(estate_root: &Path, channel: door::Channel, settings: &door::DoorSettings) -> Option<String> {
    door::read_link_sha(&channel.front_link(estate_root, settings)).or_else(|| door::read_link_sha(&channel.current_link(estate_root, settings)))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FollowAction {
    Status,
    Run { timer: bool, front_down: Option<String>, preconditions: Option<HandoverPreconditions>, probes: Vec<HandoverProbe> },
    BreakGlass(BreakGlassRequest),
    HandRollback { target_sha: String, actor: String, reason: String },
    CanaryCheck {
        channel: door::Channel, current_sha: String, rollback_target_sha: String,
        incarnation: String, flip_ts: u64, readings: Vec<crate::canary::ReleaseHealth>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NightlyAction { Status, Run { dry_run: bool }, InstallTimer { path_input: units::UnitPathInput } }

fn env_home_dir(vars: &[&str], fallback_sub: &str) -> Option<std::path::PathBuf> {
    vars.iter().find_map(|k| std::env::var_os(k).filter(|v| !v.is_empty()).map(std::path::PathBuf::from))
        .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|h| std::path::PathBuf::from(h).join(fallback_sub)))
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
                let why = format!("front-down recovery flipped to {target_sha}");
                record_last_decision(settings.fab_home.as_deref(), now_secs, "follow", &why, Some(&target_sha), Some(&target_sha));
                return Ok(CommandOutput::ok(why, Some(serde_json::json!({ "outcome": serde_json::to_value(&outcome)?, "gates": serde_json::to_value(&gates)? }))));
            }
            let Some(target_sha) = door::read_link_sha(&door::Channel::Prod.current_link(estate_root, &settings.door)) else {
                record_last_decision(settings.fab_home.as_deref(), now_secs, "none", &format!("no release is live on {} (neither front nor current selects one)", estate_root.display()), None, None);
                return Ok(CommandOutput::with_exit(ExitCode::Ok, "follow: no active current release", "", Some(serde_json::json!({ "timer": timer, "noop": true }))));
            };
            let arrival = read_arrival_at(estate_root, &target_sha, settings);
            match read_follow_enabled_and_pause(settings.fab_home.as_deref()) {
                Ok((true, _)) => {}
                Ok((false, pause)) => {
                    let lag = crate::releaselag::evaluate_lag_with_pause(&crate::releaselag::LagInput {
                        live: target_sha.clone(), arrival_at: arrival, newest_at: None, now: now_secs as i64,
                        facts: crate::releaselag::FollowFact::None { candidate: None, live: Some(target_sha.clone()), why: Some("release.follow_enabled is off".to_owned()) },
                        behind: None,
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
            let release_lag = crate::releaselag::evaluate_lag(&crate::releaselag::LagInput {
                live: target_sha.clone(), arrival_at: arrival, newest_at: None, now: now_secs as i64,
                facts: crate::releaselag::FollowFact::None { candidate: Some(target_sha.clone()), live: Some(target_sha.clone()), why: Some("follow run completed".to_owned()) },
                behind: None,
            }, &settings.lag);
            record_last_decision(settings.fab_home.as_deref(), now_secs, "none", "follow run completed", Some(&target_sha), Some(&target_sha));
            Ok(CommandOutput::ok(format!("follow run sha={target_sha} strategy={strategy:?}"), Some(serde_json::json!({ "timer": timer, "sha": target_sha, "strategy": strategy, "poll_outcome": poll_outcome, "release_lag": release_lag }))))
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

