
use crate::{ErrorCode, FabError};
use fleetd_infra::fs::read_regular;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub const DEFAULT_REUSE_QUALIFY_LANDS: u64 = 20;
pub const DEFAULT_REUSE_RECHECK_FRACTION: f64 = 0.2;
pub const DEFAULT_REUSE_MAX_ROWS: usize = 5_000;
const STEP_REUSE_DIR: &str = "step_reuse";
const STEP_REUSE_STATE: &str = "state.json";

#[derive(Debug)]
pub struct StepError(String);

impl StepError {
    fn refused(msg: impl Into<String>) -> Self { Self(msg.into()) }
}

impl fmt::Display for StepError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "refused: {}", self.0) }
}

impl std::error::Error for StepError {}

impl From<StepError> for FabError {
    fn from(err: StepError) -> Self { FabError::new(ErrorCode::BadRequest, err.0) }
}

pub fn is_sha256_hex(s: &str) -> bool { fleetd_infra::crypto::is_lower_hex(s, 64) }

/// Strip trailing `.b<slot>of<buckets>` suffix from an audit bucket step name.
pub fn scope_label(name: &str) -> &str {
    let Some((prefix, suffix)) = name.rsplit_once(".b").filter(|(p, _)| !p.is_empty()) else { return name };
    let Some((slot, buckets)) = suffix.split_once("of") else { return name };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if digits(slot) && digits(buckets) { prefix } else { name }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservationClass { Mismatch, Red, Match, Other }

impl ObservationClass {
    pub fn as_str(self) -> &'static str {
        match self { Self::Mismatch => "mismatch", Self::Red => "red", Self::Match => "match", Self::Other => "other" }
    }
}

pub fn classify_observation(comparison: &str, rc: i32, eligible: bool) -> ObservationClass {
    if comparison == "MISMATCH" { ObservationClass::Mismatch }
    else if rc != 0 { ObservationClass::Red }
    else if comparison == "match" && eligible { ObservationClass::Match }
    else { ObservationClass::Other }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReuseSettings { pub reuse_enabled: bool, pub qualify_lands: u64, pub recheck_fraction: f64, pub reuse_fuse: bool }

impl Default for ReuseSettings {
    fn default() -> Self {
        Self { reuse_enabled: false, qualify_lands: DEFAULT_REUSE_QUALIFY_LANDS, recheck_fraction: DEFAULT_REUSE_RECHECK_FRACTION, reuse_fuse: true }
    }
}

impl ReuseSettings {
    pub fn from_map(settings: &BTreeMap<String, Value>) -> Result<Self, StepError> {
        let mut out = Self::default();
        if let Some(v) = settings.get("steps.reuse_enabled") {
            out.reuse_enabled = v.as_bool().ok_or_else(|| StepError::refused("steps.reuse_enabled must be boolean"))?;
        }
        if let Some(v) = settings.get("steps.reuse_qualify_lands") {
            out.qualify_lands = v.as_u64().filter(|&n| n >= 1 && !v.is_boolean()).ok_or_else(|| StepError::refused("steps.reuse_qualify_lands must be a positive integer"))?;
        }
        if let Some(v) = settings.get("steps.reuse_recheck_fraction") {
            out.recheck_fraction = v.as_f64().filter(|f| f.is_finite() && (0.0..=1.0).contains(f)).ok_or_else(|| StepError::refused("steps.reuse_recheck_fraction must be in 0.0..=1.0"))?;
        }
        if let Some(v) = settings.get("steps.reuse_fuse") {
            out.reuse_fuse = v.as_bool().ok_or_else(|| StepError::refused("steps.reuse_fuse must be boolean"))?;
        }
        Ok(out)
    }

    pub fn to_json(&self) -> Value {
        json!({ "steps.reuse_enabled": self.reuse_enabled, "steps.reuse_qualify_lands": self.qualify_lands, "steps.reuse_recheck_fraction": self.recheck_fraction, "steps.reuse_fuse": self.reuse_fuse })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReuseScopeRow {
    pub project: String, pub repository: String, pub scope: String, pub label: String,
    pub lands: u64, pub fused: bool, pub fused_job: Option<String>, pub fused_step: Option<String>, pub updated_at: u64,
}
impl ReuseScopeRow { pub fn is_qualified(&self, bar: u64) -> bool { !self.fused && self.lands >= bar } }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetainedStepRecord {
    pub project: String, pub repository: String, pub job: String, pub tip: String, pub tree: String,
    pub effect: String, pub attempt: String, pub fence: u64, pub name: String, pub step_key: String,
    pub scope: Option<String>, pub envelope_json: String, pub envelope_sha256: String,
    pub log_ref: String, pub output_ref: Option<String>, pub finished_at: u64, pub source_clean: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShadowObservationRecord {
    pub project: String, pub repository: String, pub job: String, pub at: u64, pub fence: u64,
    pub role: Option<String>, pub name: String, pub comparison: String, pub rc: i32,
    pub wall_us: Option<i64>, pub execution: String, pub source_job: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct PersistedStepReuseState {
    #[serde(default)]
    scopes: BTreeMap<String, ReuseScopeRow>,
    #[serde(default)]
    results: Vec<RetainedStepRecord>,
    #[serde(default)]
    observations: Vec<ShadowObservationRecord>,
}

pub struct StepReuseStore { root: PathBuf }

impl StepReuseStore {
    pub fn from_state_dir(state_dir: &Path) -> Self { Self { root: state_dir.join(STEP_REUSE_DIR) } }
    fn state_path(&self) -> PathBuf { self.root.join(STEP_REUSE_STATE) }

    /// Fail-closed read of durable state via `fleetd_infra::fs::read_regular` (O_NOFOLLOW + is_file).
    fn load_state(&self) -> Result<PersistedStepReuseState, StepError> {
        match read_regular(&self.state_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| StepError::refused(format!("corrupt step reuse state: {e}"))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(PersistedStepReuseState::default()),
            Err(e) => Err(StepError::refused(format!("step reuse state unreadable (symlink or non-regular file refused): {e}"))),
        }
    }

    pub fn evidence(&self, project: &str, repos: &[String], since: u64, bar: u64, limit: usize) -> Result<Value, StepError> {
        let state = self.load_state()?;
        let repo_set: BTreeSet<&str> = repos.iter().map(String::as_str).collect();
        let mut clean_jobs: BTreeMap<(&str, &str), bool> = BTreeMap::new();
        for rec in state.results.iter().filter(|r| r.project == project && repo_set.contains(r.repository.as_str())) {
            clean_jobs.entry((rec.repository.as_str(), rec.job.as_str())).and_modify(|clean| *clean &= rec.source_clean).or_insert(rec.source_clean);
        }
        let mut obs_filtered: Vec<&ShadowObservationRecord> = state.observations.iter().filter(|o| o.project == project && repo_set.contains(o.repository.as_str()) && o.at >= since).collect();
        obs_filtered.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.fence.cmp(&b.fence)));
        let (mut rows, mut truncated) = (Vec::new(), false);
        for obs in obs_filtered {
            let eligible = obs.source_job.as_deref().is_some_and(|sj| clean_jobs.get(&(obs.repository.as_str(), sj)).copied().unwrap_or(false));
            rows.push(json!({
                "job": obs.job, "at": obs.at, "fence": obs.fence, "role": obs.role, "name": obs.name,
                "label": scope_label(&obs.name), "comparison": obs.comparison,
                "verdict": classify_observation(&obs.comparison, obs.rc, eligible).as_str(),
                "rc": obs.rc, "wall_us": obs.wall_us, "execution": obs.execution,
            }));
            if rows.len() >= limit { truncated = true; break; }
        }
        let mut scopes: Vec<&ReuseScopeRow> = state.scopes.values().filter(|s| s.project == project && repo_set.contains(s.repository.as_str())).collect();
        scopes.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.updated_at.cmp(&b.updated_at)));
        let scopes_json: Vec<Value> = scopes.into_iter().map(|row| json!({
            "scope": row.scope, "label": row.label, "lands": row.lands, "fused": row.fused,
            "fused_job": row.fused_job, "fused_step": row.fused_step, "updated_at": row.updated_at, "active": row.is_qualified(bar),
        })).collect();
        Ok(json!({ "scopes": scopes_json, "observations": rows, "scanned": clean_jobs.len(), "truncated": truncated }))
    }
}
