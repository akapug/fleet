//! Post-flip canary: `release-health.json`, settle CPU check, 2 consecutive disjoint
//! post-settle readings, confound holds, conditional `rollback --expected-front`,
//! idempotent `notice_key`, SHA-scoped rollback hold, 15m fork-rate watch, & serving-setting canary.

use crate::{append_jsonl_line, atomic_write_file, door, read_jsonl_lines, validate_sha, ReleaseError, ReleaseSettings};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::read_regular;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::{fs, io, path::Path};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanarySettings {
    pub health_filename: String, pub notice_ledger_filename: String,
    pub canary_window_secs: u64, pub max_health_age_secs: u64,
    pub settle_window_secs: u64, pub settle_cap_secs: u64,
    pub required_consecutive_samples: usize, pub max_p95_latency_ms: f64,
    pub max_error_rate: f64, pub max_settle_cpu_pct: f64,
    pub confound_host_load_threshold: f64, pub confound_load_step: f64,
    pub confound_hold_secs: u64, pub hard_multiple: f64,
    pub pass_confirm_secs: u64, pub latency_history: usize,
    pub latency_quantile: f64, pub latency_margin: f64, pub latency_cap_x: f64,
    #[serde(default = "CanarySettings::def_rb_hold")] pub rollback_hold_filename: String,
    #[serde(default = "CanarySettings::def_fork_watch")] pub fork_watch_filename: String,
    #[serde(default = "CanarySettings::def_fork_secs")] pub post_flip_fork_watch_secs: u64,
    #[serde(default = "CanarySettings::def_fork_max")] pub max_post_flip_forks_per_sec: f64,
    #[serde(default = "CanarySettings::def_set_file")] pub setting_canary_filename: String,
    #[serde(default = "CanarySettings::def_set_audit")] pub setting_audit_filename: String,
}

impl CanarySettings {
    pub const DEFAULT_HEALTH_FILENAME: &'static str = "release-health.json";
    pub const DEFAULT_NOTICE_LEDGER_FILENAME: &'static str = "canary-notices.jsonl";
    pub const DEFAULT_CANARY_WINDOW_SECS: u64 = 600;
    pub const DEFAULT_MAX_HEALTH_AGE_SECS: u64 = 120;
    pub const DEFAULT_SETTLE_WINDOW_SECS: u64 = 120;
    pub const DEFAULT_SETTLE_CAP_SECS: u64 = 900;
    pub const DEFAULT_REQUIRED_CONSECUTIVE_SAMPLES: usize = 2;
    pub const DEFAULT_MAX_P95_LATENCY_MS: f64 = 500.0;
    pub const DEFAULT_MAX_ERROR_RATE: f64 = 0.05;
    pub const DEFAULT_MAX_SETTLE_CPU_PCT: f64 = 90.0;
    pub const DEFAULT_CONFOUND_HOST_LOAD_THRESHOLD: f64 = 1.25;
    pub const DEFAULT_CONFOUND_LOAD_STEP: f64 = 2.0;
    pub const DEFAULT_CONFOUND_HOLD_SECS: u64 = 1800;
    pub const DEFAULT_HARD_MULTIPLE: f64 = 3.0;
    pub const DEFAULT_PASS_CONFIRM_SECS: u64 = 180;
    pub const DEFAULT_LATENCY_HISTORY: usize = 20;
    pub const DEFAULT_LATENCY_QUANTILE: f64 = 0.9;
    pub const DEFAULT_LATENCY_MARGIN: f64 = 1.0;
    pub const DEFAULT_LATENCY_CAP_X: f64 = 4.0;
    pub const DEFAULT_ROLLBACK_HOLD_FILENAME: &'static str = "rollback-hold.json";
    pub const DEFAULT_FORK_WATCH_FILENAME: &'static str = "fork-watch.json";
    pub const DEFAULT_POST_FLIP_FORK_WATCH_SECS: u64 = 900;
    pub const DEFAULT_MAX_POST_FLIP_FORKS_PER_SEC: f64 = 200.0;
    pub const DEFAULT_SETTING_CANARY_FILENAME: &'static str = "setting-canary.json";
    pub const DEFAULT_SETTING_AUDIT_FILENAME: &'static str = "setting-canary-audit.jsonl";
    fn def_rb_hold() -> String { Self::DEFAULT_ROLLBACK_HOLD_FILENAME.to_owned() }
    fn def_fork_watch() -> String { Self::DEFAULT_FORK_WATCH_FILENAME.to_owned() }
    fn def_fork_secs() -> u64 { Self::DEFAULT_POST_FLIP_FORK_WATCH_SECS }
    fn def_fork_max() -> f64 { Self::DEFAULT_MAX_POST_FLIP_FORKS_PER_SEC }
    fn def_set_file() -> String { Self::DEFAULT_SETTING_CANARY_FILENAME.to_owned() }
    fn def_set_audit() -> String { Self::DEFAULT_SETTING_AUDIT_FILENAME.to_owned() }
}

impl Default for CanarySettings {
    fn default() -> Self {
        Self {
            health_filename: Self::DEFAULT_HEALTH_FILENAME.to_owned(), notice_ledger_filename: Self::DEFAULT_NOTICE_LEDGER_FILENAME.to_owned(),
            canary_window_secs: Self::DEFAULT_CANARY_WINDOW_SECS, max_health_age_secs: Self::DEFAULT_MAX_HEALTH_AGE_SECS,
            settle_window_secs: Self::DEFAULT_SETTLE_WINDOW_SECS, settle_cap_secs: Self::DEFAULT_SETTLE_CAP_SECS,
            required_consecutive_samples: Self::DEFAULT_REQUIRED_CONSECUTIVE_SAMPLES, max_p95_latency_ms: Self::DEFAULT_MAX_P95_LATENCY_MS,
            max_error_rate: Self::DEFAULT_MAX_ERROR_RATE, max_settle_cpu_pct: Self::DEFAULT_MAX_SETTLE_CPU_PCT,
            confound_host_load_threshold: Self::DEFAULT_CONFOUND_HOST_LOAD_THRESHOLD, confound_load_step: Self::DEFAULT_CONFOUND_LOAD_STEP,
            confound_hold_secs: Self::DEFAULT_CONFOUND_HOLD_SECS, hard_multiple: Self::DEFAULT_HARD_MULTIPLE,
            pass_confirm_secs: Self::DEFAULT_PASS_CONFIRM_SECS, latency_history: Self::DEFAULT_LATENCY_HISTORY,
            latency_quantile: Self::DEFAULT_LATENCY_QUANTILE, latency_margin: Self::DEFAULT_LATENCY_MARGIN, latency_cap_x: Self::DEFAULT_LATENCY_CAP_X,
            rollback_hold_filename: Self::DEFAULT_ROLLBACK_HOLD_FILENAME.to_owned(), fork_watch_filename: Self::DEFAULT_FORK_WATCH_FILENAME.to_owned(),
            post_flip_fork_watch_secs: Self::DEFAULT_POST_FLIP_FORK_WATCH_SECS, max_post_flip_forks_per_sec: Self::DEFAULT_MAX_POST_FLIP_FORKS_PER_SEC,
            setting_canary_filename: Self::DEFAULT_SETTING_CANARY_FILENAME.to_owned(), setting_audit_filename: Self::DEFAULT_SETTING_AUDIT_FILENAME.to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReleaseHealth {
    pub producer_sha: String, pub incarnation: String, pub observed_at: u64,
    pub sample_window_start: u64, pub sample_window_end: u64,
    pub p95_latency_ms: f64, pub error_rate: f64, pub cpu_pct: f64, pub host_load_ratio: f64,
    #[serde(default)] pub external_confound: Option<String>,
    #[serde(default, flatten)] pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HealthVerdict { Healthy, Degraded { reasons: Vec<String> }, Unknown { reason: String }, ConfoundHold { reason: String } }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CanaryDecision {
    Healthy, Unknown { reason: String }, ConfoundHold { reason: String },
    Observing { consecutive_degraded: usize },
    RollbackHeld { target_sha: String, reason: String },
    TriggerRollback { reasons: Vec<String> },
}

pub fn read_release_health(estate_root: &Path, settings: &CanarySettings) -> Option<ReleaseHealth> {
    serde_json::from_slice(&read_regular(&estate_root.join(&settings.health_filename)).ok()?).ok()
}

fn is_latency_bar(bar: &str) -> bool { bar == "hook p99" || (bar.starts_with("console page p95 (") && bar.ends_with(')')) }

fn fabd_error_classes(h: &ReleaseHealth) -> Vec<String> {
    h.extra.get("fabd_errors").and_then(serde_json::Value::as_array)
        .map(|items| items.iter().filter_map(serde_json::Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn health_bars(h: &ReleaseHealth) -> Vec<(&str, &str)> {
    h.extra.get("bars").and_then(serde_json::Value::as_object)
        .map(|obj| obj.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.as_str(), s))).collect())
        .unwrap_or_default()
}

fn check_identity_and_freshness(h: &ReleaseHealth, expected_sha: &str, expected_incarnation: &str, eval_now: u64, settings: &CanarySettings) -> Result<(), String> {
    let age = eval_now.saturating_sub(h.observed_at);
    if age > settings.max_health_age_secs { return Err(format!("stale_health(age={age}s>max={}s)", settings.max_health_age_secs)); }
    if h.producer_sha != expected_sha { return Err(format!("producer_sha_mismatch(got={},expected={expected_sha})", h.producer_sha)); }
    if h.incarnation != expected_incarnation { return Err(format!("incarnation_mismatch(got={},expected={expected_incarnation})", h.incarnation)); }
    if h.sample_window_end <= h.sample_window_start { return Err("invalid_sample_window".to_owned()); }
    Ok(())
}

fn check_warmup(h: &ReleaseHealth, flip_ts: u64, settings: &CanarySettings) -> Result<(), String> {
    let settle_cutoff = flip_ts.saturating_add(settings.settle_window_secs);
    if h.sample_window_start < settle_cutoff { return Err(format!("pre_settle(window_start={}<cutoff={settle_cutoff})", h.sample_window_start)); }
    if h.extra.get("front_settled").and_then(serde_json::Value::as_bool) == Some(false) { return Err("front_not_settled".to_owned()); }
    Ok(())
}

fn check_confound(h: &ReleaseHealth, settings: &CanarySettings) -> Result<(), String> {
    if let Some(c) = h.external_confound.as_deref().filter(|s| !s.trim().is_empty()) { return Err(format!("external_confound:{c}")); }
    if h.host_load_ratio >= settings.confound_host_load_threshold {
        return Err(format!("host_load_confound({:.2}>={:.2})", h.host_load_ratio, settings.confound_host_load_threshold));
    }
    Ok(())
}

fn metric_degradations(h: &ReleaseHealth, settings: &CanarySettings) -> Vec<String> {
    let mut reasons = Vec::new();
    if h.p95_latency_ms > settings.max_p95_latency_ms { reasons.push(format!("p95_latency_ms={:.1}>{:.1}", h.p95_latency_ms, settings.max_p95_latency_ms)); }
    if h.error_rate > settings.max_error_rate { reasons.push(format!("error_rate={:.4}>{:.4}", h.error_rate, settings.max_error_rate)); }
    if h.cpu_pct > settings.max_settle_cpu_pct { reasons.push(format!("cpu_pct={:.1}>{:.1}", h.cpu_pct, settings.max_settle_cpu_pct)); }
    for (bar, status) in health_bars(h) {
        if status == "broken" && is_latency_bar(bar) { reasons.push(format!("health bar met then broken: {bar}")); }
    }
    reasons
}

pub fn evaluate_reading(health: Option<&ReleaseHealth>, expected_sha: &str, expected_incarnation: &str, flip_ts: u64, now_secs: u64, settings: &CanarySettings) -> HealthVerdict {
    let Some(h) = health else { return HealthVerdict::Unknown { reason: "missing_or_unreadable_health".to_owned() }; };
    if let Err(reason) = check_identity_and_freshness(h, expected_sha, expected_incarnation, now_secs, settings) { return HealthVerdict::Unknown { reason }; }
    let fabd_errors = fabd_error_classes(h);
    if !fabd_errors.is_empty() {
        return HealthVerdict::Degraded { reasons: fabd_errors.into_iter().map(|cls| format!("fabd error class: {cls}")).collect() };
    }
    if let Err(reason) = check_warmup(h, flip_ts, settings) { return HealthVerdict::Unknown { reason }; }
    if let Err(reason) = check_confound(h, settings) { return HealthVerdict::ConfoundHold { reason }; }
    let mut reasons = metric_degradations(h, settings);
    for (bar, status) in health_bars(h) {
        if status == "broken" && !is_latency_bar(bar) { reasons.push(format!("health bar met then broken: {bar}")); }
    }
    if reasons.is_empty() { HealthVerdict::Healthy } else { HealthVerdict::Degraded { reasons } }
}

pub fn evaluate_canary_window(readings: &[ReleaseHealth], expected_sha: &str, expected_incarnation: &str, flip_ts: u64, now_secs: u64, settings: &CanarySettings) -> CanaryDecision {
    let Some(latest) = readings.last() else { return CanaryDecision::Unknown { reason: "no_readings".to_owned() }; };
    let latest_age = now_secs.saturating_sub(latest.observed_at);
    if latest_age > settings.max_health_age_secs {
        return CanaryDecision::Unknown { reason: format!("stale_health(age={latest_age}s>max={}s)", settings.max_health_age_secs) };
    }
    let (mut consecutive_degraded, mut last_degraded_end, mut last_reasons) = (0usize, None::<u64>, Vec::<String>::new());
    let (mut pending_bars, mut saw_healthy, mut last_unknown) = (BTreeMap::<String, u64>::new(), false, None::<String>);
    for (idx, reading) in readings.iter().enumerate() {
        let is_latest = idx + 1 == readings.len();
        let eval_now = if is_latest { now_secs } else { reading.observed_at.min(now_secs) };
        let historical_stale = !is_latest && (reading.observed_at > now_secs || reading.observed_at.saturating_sub(reading.sample_window_end) > settings.max_health_age_secs);
        let reset_err = if historical_stale { Some("stale_historical_reading".to_owned()) }
            else { check_identity_and_freshness(reading, expected_sha, expected_incarnation, eval_now, settings).err() };
        if let Some(reason) = reset_err {
            consecutive_degraded = 0; last_degraded_end = None; pending_bars.clear(); last_unknown = Some(reason);
            continue;
        }
        let fabd_errors = fabd_error_classes(reading);
        if !fabd_errors.is_empty() {
            return CanaryDecision::TriggerRollback { reasons: fabd_errors.into_iter().map(|cls| format!("fabd error class: {cls}")).collect() };
        }
        if let Err(reason) = check_warmup(reading, flip_ts, settings) {
            consecutive_degraded = 0; last_degraded_end = None; pending_bars.clear(); last_unknown = Some(reason);
            continue;
        }
        if let Err(reason) = check_confound(reading, settings) { return CanaryDecision::ConfoundHold { reason }; }
        let metric_reasons = metric_degradations(reading, settings);
        if !metric_reasons.is_empty() {
            if last_degraded_end.is_none_or(|prev_end| reading.sample_window_start >= prev_end) {
                consecutive_degraded += 1;
                last_degraded_end = Some(reading.sample_window_end);
                last_reasons = metric_reasons.clone();
            } else {
                last_degraded_end = Some(last_degraded_end.unwrap_or(0).max(reading.sample_window_end));
            }
            if consecutive_degraded >= settings.required_consecutive_samples { return CanaryDecision::TriggerRollback { reasons: last_reasons }; }
        } else {
            consecutive_degraded = 0; last_degraded_end = None;
        }
        let broken_bars: BTreeSet<&str> = health_bars(reading).into_iter()
            .filter_map(|(bar, status)| (status == "broken" && !is_latency_bar(bar)).then_some(bar)).collect();
        pending_bars.retain(|bar, _| broken_bars.contains(bar.as_str()));
        for bar in &broken_bars {
            if settings.pass_confirm_secs == 0 { return CanaryDecision::TriggerRollback { reasons: vec![format!("health bar met then broken: {bar}")] }; }
            match pending_bars.get(*bar).copied() {
                Some(first_at) if reading.observed_at >= first_at => {
                    if reading.observed_at - first_at >= settings.pass_confirm_secs {
                        return CanaryDecision::TriggerRollback { reasons: vec![format!("health bar met then broken: {bar}")] };
                    }
                }
                Some(_) => { pending_bars.remove(*bar); }
                None => { pending_bars.insert((*bar).to_owned(), reading.observed_at); }
            }
        }
        if metric_reasons.is_empty() && broken_bars.is_empty() { saw_healthy = true; }
    }
    let observing = consecutive_degraded.max(usize::from(!pending_bars.is_empty()));
    if observing > 0 { CanaryDecision::Observing { consecutive_degraded: observing } }
    else if saw_healthy { CanaryDecision::Healthy }
    else { CanaryDecision::Unknown { reason: last_unknown.unwrap_or_else(|| "no_post_settle_readings".to_owned()) } }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanaryNotice {
    pub notice_key: String, pub ts: u64, pub channel: door::Channel,
    pub from_sha: String, pub to_sha: String, pub incarnation: String, pub reasons: Vec<String>,
    #[serde(default, flatten)] pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum NoticeOutcome { Emitted(CanaryNotice), Duplicate { notice_key: String } }

pub fn compute_notice_key(channel: door::Channel, from_sha: &str, to_sha: &str, incarnation: &str) -> String {
    sha256_hex(format!("canary-notice-v1:{}:{from_sha}:{to_sha}:{incarnation}", channel.as_str()).as_bytes())
}

pub fn record_notice_idempotent(estate_root: &Path, notice: CanaryNotice, settings: &CanarySettings) -> Result<NoticeOutcome, ReleaseError> {
    let path = estate_root.join(&settings.notice_ledger_filename);
    let existing: Vec<CanaryNotice> = read_jsonl_lines(&path)?;
    if existing.iter().any(|n| n.notice_key == notice.notice_key) { return Ok(NoticeOutcome::Duplicate { notice_key: notice.notice_key }); }
    append_jsonl_line(&path, &notice)?;
    Ok(NoticeOutcome::Emitted(notice))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanaryActionOutcome {
    pub decision: CanaryDecision, pub rollback_performed: bool, pub notice: Option<NoticeOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub scoreboard: Option<crate::follow::ScoreboardRekeyOutcome>,
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_and_act(
    estate_root: &Path, channel: door::Channel, current_sha: &str, rollback_target_sha: &str,
    incarnation: &str, flip_ts: u64, readings: &[ReleaseHealth], settings: &ReleaseSettings, now_secs: u64,
) -> Result<CanaryActionOutcome, ReleaseError> {
    evaluate_and_act_with_scoreboard(
        estate_root, channel, current_sha, rollback_target_sha, incarnation, flip_ts, readings, settings, now_secs,
        |sha| crate::follow::default_scoreboard_trigger(estate_root, sha),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_and_act_with_scoreboard<F: FnOnce(&str) -> Result<String, String>>(
    estate_root: &Path, channel: door::Channel, current_sha: &str, rollback_target_sha: &str,
    incarnation: &str, flip_ts: u64, readings: &[ReleaseHealth], settings: &ReleaseSettings, now_secs: u64,
    trigger: F,
) -> Result<CanaryActionOutcome, ReleaseError> {
    let decision = evaluate_canary_window(readings, current_sha, incarnation, flip_ts, now_secs, &settings.canary);
    match &decision {
        CanaryDecision::TriggerRollback { reasons } => {
            if let Some(hold) = active_rollback_hold(estate_root, channel, settings, now_secs)? {
                return Ok(CanaryActionOutcome {
                    decision: CanaryDecision::RollbackHeld { target_sha: hold.target_sha, reason: hold.reason },
                    rollback_performed: false, notice: None, scoreboard: None,
                });
            }
            door::rollback(estate_root, channel, rollback_target_sha, Some(current_sha), settings, now_secs)?;
            let notice = CanaryNotice {
                notice_key: compute_notice_key(channel, current_sha, rollback_target_sha, incarnation),
                ts: now_secs, channel, from_sha: current_sha.to_owned(), to_sha: rollback_target_sha.to_owned(),
                incarnation: incarnation.to_owned(), reasons: reasons.clone(), extra: BTreeMap::new(),
            };
            let notice_outcome = record_notice_idempotent(estate_root, notice, &settings.canary)?;
            let scoreboard = crate::follow::trigger_scoreboard_on_flip(
                estate_root, channel, &crate::follow::PostFlipAction::RolledBack { previous: rollback_target_sha.to_owned() }, settings, trigger,
            );
            Ok(CanaryActionOutcome { decision, rollback_performed: true, notice: Some(notice_outcome), scoreboard })
        }
        _ => Ok(CanaryActionOutcome { decision, rollback_performed: false, notice: None, scoreboard: None }),
    }
}

fn read_json_opt<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, ReleaseError> {
    match read_regular(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(ReleaseError::Io(err)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackHold {
    pub channel: door::Channel, pub target_sha: String,
    #[serde(default)] pub bound_op_id: Option<String>,
    pub reason: String, pub set_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")] pub expires_at: Option<u64>,
    #[serde(default, flatten)] pub extra: BTreeMap<String, serde_json::Value>,
}

pub fn set_rollback_hold(
    estate_root: &Path, channel: door::Channel, target_sha: Option<&str>, reason: &str,
    expires_at: Option<u64>, settings: &ReleaseSettings, now_secs: u64,
) -> Result<RollbackHold, ReleaseError> {
    let sha = target_sha.map(str::trim).filter(|s| !s.is_empty())
        .ok_or_else(|| ReleaseError::Usage("rollback hold must explicitly name the current live release SHA (--release SHA)".to_owned()))?;
    validate_sha(sha, settings.sha_hex_len)?;
    if reason.trim().is_empty() { return Err(ReleaseError::Usage("rollback hold requires a non-empty --reason".to_owned())); }
    let live = door::read_link_sha(&channel.current_link(estate_root, &settings.door))
        .ok_or_else(|| ReleaseError::Blocked(format!("rollback hold refused: no live release on channel {}", channel.as_str())))?;
    if live != sha { return Err(ReleaseError::Blocked(format!("rollback hold refused: requested SHA {sha} does not match live release {live}"))); }
    let hold = RollbackHold {
        channel, target_sha: sha.to_owned(), bound_op_id: door::latest_flip_op_id(estate_root, channel, &settings.door)?,
        reason: reason.to_owned(), set_at: now_secs, expires_at, extra: BTreeMap::new(),
    };
    atomic_write_file(&estate_root.join(&settings.canary.rollback_hold_filename), &serde_json::to_vec_pretty(&hold)?)?;
    Ok(hold)
}

pub fn clear_rollback_hold(estate_root: &Path, settings: &CanarySettings) -> Result<bool, ReleaseError> {
    match fs::remove_file(estate_root.join(&settings.rollback_hold_filename)) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(ReleaseError::Io(err)),
    }
}

pub fn active_rollback_hold(estate_root: &Path, channel: door::Channel, settings: &ReleaseSettings, now_secs: u64) -> Result<Option<RollbackHold>, ReleaseError> {
    let Some(hold) = read_json_opt::<RollbackHold>(&estate_root.join(&settings.canary.rollback_hold_filename))? else { return Ok(None); };
    if hold.channel != channel || validate_sha(&hold.target_sha, settings.sha_hex_len).is_err() { return Ok(None); }
    if door::read_link_sha(&channel.current_link(estate_root, &settings.door)).as_deref() != Some(hold.target_sha.as_str()) { return Ok(None); }
    if let Some(ref bound) = hold.bound_op_id {
        if door::latest_flip_op_id(estate_root, channel, &settings.door)?.as_deref() != Some(bound.as_str()) { return Ok(None); }
    }
    if hold.expires_at.is_some_and(|exp| now_secs >= exp) { return Ok(None); }
    Ok(Some(hold))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForkRateWatch { pub channel: door::Channel, pub sha: String, pub started_at: u64, pub watch_until: u64, pub max_forks_per_sec: f64 }

pub fn arm_fork_watch(estate_root: &Path, channel: door::Channel, sha: &str, settings: &CanarySettings, now_secs: u64) -> Result<ForkRateWatch, ReleaseError> {
    let watch = ForkRateWatch {
        channel, sha: sha.to_owned(), started_at: now_secs,
        watch_until: now_secs.saturating_add(settings.post_flip_fork_watch_secs), max_forks_per_sec: settings.max_post_flip_forks_per_sec,
    };
    atomic_write_file(&estate_root.join(&settings.fork_watch_filename), &serde_json::to_vec_pretty(&watch)?)?;
    Ok(watch)
}

pub fn check_fork_watch(estate_root: &Path, channel: door::Channel, forks_per_sec: Option<f64>, settings: &CanarySettings, now_secs: u64) -> Result<serde_json::Value, ReleaseError> {
    let Some(watch) = read_json_opt::<ForkRateWatch>(&estate_root.join(&settings.fork_watch_filename))? else {
        return Ok(serde_json::json!({ "status": "none", "channel": channel.as_str() }));
    };
    if watch.channel != channel { return Ok(serde_json::json!({ "status": "none", "channel": channel.as_str() })); }
    if now_secs > watch.watch_until { return Ok(serde_json::json!({ "status": "settled", "watch": watch })); }
    if let Some(rate) = forks_per_sec.filter(|&r| r > watch.max_forks_per_sec) {
        return Err(ReleaseError::Blocked(format!("fork-rate bar breached for {} during 15m watch: {:.1}/s > {:.1}/s", watch.sha, rate, watch.max_forks_per_sec)));
    }
    Ok(serde_json::json!({ "status": "watching", "watch": watch, "forks_per_sec": forks_per_sec }))
}

const SERVING_CANARY_KEYS: &[&str] = &[
    "fleetd.rust_native_ops", "fleetd.rust_native_ops_pilots", "fleetd.rust_native_hook_events",
    "fleetd.rust_core", "fleetd.hooks_alone", "fleetd.shadow_tap", "fleetd.shadow_tap_ops",
    "fleetd.shadow_tap_queue", "fleetd.shadow_tap_queue_bytes", "console.write_routes",
];
const SETTING_ROLLBACK_MARKER: &str = "[release-canary-rollback]";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SettingCanaryState { Watching, SettledGreen, RolledBack }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingCanaryArm {
    pub intent_id: String, pub key: String, pub previous_value: serde_json::Value, pub new_value: serde_json::Value,
    pub actor: String, pub because: String, pub release_sha: String, pub incarnation: String,
    pub opened_at: u64, pub deadline: u64, pub state: SettingCanaryState, pub consecutive_degraded: usize,
    #[serde(skip_serializing_if = "Option::is_none")] pub last_degraded_end: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")] pub settled_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")] pub rollback_summary: Option<String>,
    #[serde(default)] pub reasons: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
pub fn open_setting_canary(
    estate_root: &Path, key: &str, previous_value: serde_json::Value, new_value: serde_json::Value,
    actor: &str, because: &str, release_sha: Option<&str>, incarnation: &str, settings: &ReleaseSettings, now_secs: u64,
) -> Result<SettingCanaryArm, ReleaseError> {
    if !SERVING_CANARY_KEYS.contains(&key) { return Err(ReleaseError::Usage(format!("{key} is not a canary-guarded serving setting"))); }
    if because.contains(SETTING_ROLLBACK_MARKER) { return Err(ReleaseError::Blocked("setting canary does not re-arm on its own rollback write".to_owned())); }
    if previous_value == new_value { return Err(ReleaseError::Usage(format!("setting canary requires a value change for {key}"))); }
    if actor.trim().is_empty() || because.trim().is_empty() || incarnation.trim().is_empty() {
        return Err(ReleaseError::Usage("setting-canary-open requires non-empty --actor, --reason, and --incarnation".to_owned()));
    }
    let sha = match release_sha {
        Some(s) => s.to_owned(),
        None => door::read_link_sha(&door::Channel::Prod.current_link(estate_root, &settings.door))
            .ok_or_else(|| ReleaseError::Blocked("setting-canary-open requires a live release or explicit --release SHA".to_owned()))?,
    };
    validate_sha(&sha, settings.sha_hex_len)?;
    let arm = SettingCanaryArm {
        intent_id: sha256_hex(format!("{now_secs}:{key}:{new_value}:{sha}").as_bytes())[..16].to_owned(),
        key: key.to_owned(), previous_value, new_value, actor: actor.to_owned(), because: because.to_owned(),
        release_sha: sha, incarnation: incarnation.to_owned(), opened_at: now_secs,
        deadline: now_secs.saturating_add(settings.canary.canary_window_secs), state: SettingCanaryState::Watching,
        consecutive_degraded: 0, last_degraded_end: None, settled_at: None, rollback_summary: None, reasons: Vec::new(),
    };
    atomic_write_file(&estate_root.join(&settings.canary.setting_canary_filename), &serde_json::to_vec_pretty(&arm)?)?;
    append_jsonl_line(&estate_root.join(&settings.canary.setting_audit_filename), &arm)?;
    Ok(arm)
}

fn revert_setting_in_file(path: &Path, key: &str, prior: &serde_json::Value) -> Result<(), ReleaseError> {
    let mut obj = match read_json_opt::<serde_json::Value>(path)? {
        Some(v) => v.as_object().cloned().ok_or_else(|| ReleaseError::Usage("settings file must be a JSON object".to_owned()))?,
        None => serde_json::Map::new(),
    };
    obj.insert(key.to_owned(), prior.clone());
    atomic_write_file(path, &serde_json::to_vec_pretty(&serde_json::Value::Object(obj))?)
}

pub fn tick_setting_canary(estate_root: &Path, settings_file: Option<&Path>, settings: &ReleaseSettings, now_secs: u64) -> Result<(SettingCanaryArm, String), ReleaseError> {
    let state_path = estate_root.join(&settings.canary.setting_canary_filename);
    let mut arm: SettingCanaryArm = read_json_opt(&state_path)?.ok_or_else(|| ReleaseError::NotFound("no active serving-setting canary arm".to_owned()))?;
    if arm.state != SettingCanaryState::Watching {
        let msg = arm.rollback_summary.clone().unwrap_or_else(|| format!("setting canary for {} already {:?}", arm.key, arm.state));
        return Ok((arm, msg));
    }
    let health: Option<ReleaseHealth> = read_json_opt(&estate_root.join(&settings.canary.health_filename))?;
    let eval_cfg = CanarySettings { settle_window_secs: 0, ..settings.canary.clone() };
    let msg = match evaluate_reading(health.as_ref(), &arm.release_sha, &arm.incarnation, arm.opened_at, now_secs, &eval_cfg) {
        HealthVerdict::Degraded { reasons } => {
            let h = health.as_ref().expect("degraded reading must exist");
            if arm.last_degraded_end.is_none_or(|prev| h.sample_window_start >= prev) {
                arm.consecutive_degraded += 1; arm.last_degraded_end = Some(h.sample_window_end); arm.reasons = reasons;
            } else {
                arm.last_degraded_end = Some(arm.last_degraded_end.unwrap_or(0).max(h.sample_window_end));
            }
            if arm.consecutive_degraded >= settings.canary.required_consecutive_samples {
                let target = settings_file.map(Path::to_path_buf).unwrap_or_else(|| estate_root.join("settings.json"));
                revert_setting_in_file(&target, &arm.key, &arm.previous_value)?;
                let summary = format!("{SETTING_ROLLBACK_MARKER} reverted {} from {} back to {} ({})", arm.key, arm.new_value, arm.previous_value, arm.reasons.join("; "));
                arm.state = SettingCanaryState::RolledBack; arm.settled_at = Some(now_secs); arm.rollback_summary = Some(summary.clone());
                append_jsonl_line(&estate_root.join(&settings.canary.setting_audit_filename), &arm)?;
                summary
            } else {
                format!("setting canary observing {} ({}/{})", arm.key, arm.consecutive_degraded, settings.canary.required_consecutive_samples)
            }
        }
        HealthVerdict::Healthy => {
            arm.consecutive_degraded = 0; arm.last_degraded_end = None;
            if now_secs >= arm.deadline {
                arm.state = SettingCanaryState::SettledGreen; arm.settled_at = Some(now_secs);
                append_jsonl_line(&estate_root.join(&settings.canary.setting_audit_filename), &arm)?;
                format!("setting canary settled green for {} = {} (prior value {} recorded)", arm.key, arm.new_value, arm.previous_value)
            } else { format!("setting canary watching {} (healthy; deadline={})", arm.key, arm.deadline) }
        }
        HealthVerdict::ConfoundHold { reason } | HealthVerdict::Unknown { reason } => {
            arm.consecutive_degraded = 0; arm.last_degraded_end = None;
            format!("setting canary holding {}: {reason}", arm.key)
        }
    };
    atomic_write_file(&state_path, &serde_json::to_vec_pretty(&arm)?)?;
    Ok((arm, msg))
}

pub fn setting_canary_status(estate_root: &Path, settings: &CanarySettings) -> Result<serde_json::Value, ReleaseError> {
    let active: Option<SettingCanaryArm> = read_json_opt(&estate_root.join(&settings.setting_canary_filename))?;
    let audit: Vec<SettingCanaryArm> = read_jsonl_lines(&estate_root.join(&settings.setting_audit_filename))?;
    Ok(serde_json::json!({ "active": active, "audit": audit }))
}
