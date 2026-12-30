//! Post-flip canary: settle CPU check, 2 consecutive disjoint
//! post-settle readings, confound holds, SHA-scoped rollback hold.

use crate::{atomic_write_file, door, validate_sha, ReleaseError, ReleaseSettings};
use fleetd_infra::fs::read_regular;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::{fs, io, path::Path};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanarySettings {
    pub canary_window_secs: u64, pub max_health_age_secs: u64,
    pub settle_window_secs: u64, pub settle_cap_secs: u64,
    pub required_consecutive_samples: usize, pub max_p95_latency_ms: f64,
    pub max_error_rate: f64, pub max_settle_cpu_pct: f64,
    pub confound_host_load_threshold: f64, pub confound_load_step: f64,
    pub confound_hold_secs: u64, pub hard_multiple: f64,
    pub pass_confirm_secs: u64, pub latency_history: usize,
    pub latency_quantile: f64, pub latency_margin: f64, pub latency_cap_x: f64,
    #[serde(default = "CanarySettings::def_rb_hold")] pub rollback_hold_filename: String,
}

impl CanarySettings {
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
    fn def_rb_hold() -> String { Self::DEFAULT_ROLLBACK_HOLD_FILENAME.to_owned() }
}

impl Default for CanarySettings {
    fn default() -> Self {
        Self {
            canary_window_secs: Self::DEFAULT_CANARY_WINDOW_SECS, max_health_age_secs: Self::DEFAULT_MAX_HEALTH_AGE_SECS,
            settle_window_secs: Self::DEFAULT_SETTLE_WINDOW_SECS, settle_cap_secs: Self::DEFAULT_SETTLE_CAP_SECS,
            required_consecutive_samples: Self::DEFAULT_REQUIRED_CONSECUTIVE_SAMPLES, max_p95_latency_ms: Self::DEFAULT_MAX_P95_LATENCY_MS,
            max_error_rate: Self::DEFAULT_MAX_ERROR_RATE, max_settle_cpu_pct: Self::DEFAULT_MAX_SETTLE_CPU_PCT,
            confound_host_load_threshold: Self::DEFAULT_CONFOUND_HOST_LOAD_THRESHOLD, confound_load_step: Self::DEFAULT_CONFOUND_LOAD_STEP,
            confound_hold_secs: Self::DEFAULT_CONFOUND_HOLD_SECS, hard_multiple: Self::DEFAULT_HARD_MULTIPLE,
            pass_confirm_secs: Self::DEFAULT_PASS_CONFIRM_SECS, latency_history: Self::DEFAULT_LATENCY_HISTORY,
            latency_quantile: Self::DEFAULT_LATENCY_QUANTILE, latency_margin: Self::DEFAULT_LATENCY_MARGIN, latency_cap_x: Self::DEFAULT_LATENCY_CAP_X,
            rollback_hold_filename: Self::DEFAULT_ROLLBACK_HOLD_FILENAME.to_owned(),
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
pub enum CanaryDecision {
    Healthy, Unknown { reason: String }, ConfoundHold { reason: String },
    Observing { consecutive_degraded: usize },
    TriggerRollback { reasons: Vec<String> },
}

fn is_latency_bar(bar: &str) -> bool { bar == "hook p99" || (bar.starts_with("console page p95 (") && bar.ends_with(')')) }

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
