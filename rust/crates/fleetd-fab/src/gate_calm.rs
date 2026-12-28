//! The calm-node gate land gates and quiet asks pass.
//!
//! `placement.gate_reclaim_lent` (default true) and `placement.gate_reclaim_max_cores` (default 16, 0 off): the
//! node kept for the oldest waiting land gate also takes back, in each grant round, the cores ordinary work running
//! there uses past its claim, so the gate can start while that work runs on (`JobEngine::gate_reclaim_round`). It
//! meets two needs: the use past this bar, and the cores the gate's free-core count found it short there by the
//! reading (its claim wait; that short keeps the node from new ordinary starts too). First what a job uses past its
//! grant (`job.cpu_burst` lets an ordinary scope run on idle cores by its weight alone, with no CPUQuota): its
//! scope is held to its grant x job.cpu_quota_percent_per_core (never under 100 %). Then its grant shrinks toward
//! its claim (its own least, grant_release_floor_cores) and its scope is held there. At most this many cores a
//! round; never a stop, a requeue, a job under its claim, land, p0 or quiet work; no ordinary grant grows on the
//! kept node meanwhile. A held job keeps its cap for the rest of its attempt at whatever grant the grant round
//! gives it, and the round grows it back once the gate has gone; a hold its node does not confirm is an error and
//! takes nothing. Each hold is recorded on the job (`RECLAIM_KEY`, naming the gate) and on the gate
//! (`RECLAIMED_FOR_KEY`); fabd's log says each one (`gate reclaim: HOLD`).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const DEFAULT_GATE_MAX_RUNQ_PER_CORE: Option<f64> = Some(0.7);
/// `placement.gate_reclaim_max_cores`: the most cores of use one grant round takes back on the node kept for a gate. A
/// 16:24 gate's least on a 32-thread node at 0.98 needs 9 to read 0.7; one round's reach is one gate's least.
pub const DEFAULT_GATE_RECLAIM_MAX_CORES: u32 = 16;
/// The job field naming the gate a hold served (`JobEngine::gate_reclaim_round`): the attempt, the gate, the node, the cores
/// it is held to and what that took back of its use.
pub const RECLAIM_KEY: &str = "gate_reclaim";
/// The gate's own record of what was taken back for it: the newest holds, at most `RECLAIMED_FOR_MAX`.
pub const RECLAIMED_FOR_KEY: &str = "gate_reclaimed_for";
pub const RECLAIMED_FOR_MAX: usize = 16;
pub const DEFAULT_TIMING_PATIENCE_S: u64 = 300;
/// The busy cores per thread a quiet ask's node may read (`placement.timing_max_load_per_thread`): the bar it waits
/// under for its patience, and past which its job says it was not quiet.
pub const DEFAULT_TIMING_MAX_LOAD_PER_THREAD: f64 = 0.7;
/// `placement.gate_io_pressure_max_pct`: a p0 land gate's I/O stall bar (full avg60 %), by default the shared 5.
pub const DEFAULT_GATE_IO_PRESSURE_MAX_PCT: f64 = 5.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GateCalmConfig {
    /// Exact p0 qualifications share the calm-node test, not land identity or its reserves.
    pub p0_is_gate_class: bool,
    pub gate_max_runq_per_core: Option<f64>,
    pub timing_patience_s: u64,
    pub timing_max_load_per_thread: f64,
    pub gate_io_pressure_max_pct: f64,
    pub gate_calm_hold: bool,
    pub gate_reclaim_lent: bool,
    pub gate_reclaim_max_cores: u32,
}

impl GateCalmConfig {
    pub(crate) fn exact_p0(&self, priority: &str, min: u32, max: u32) -> bool {
        self.p0_is_gate_class && priority == "p0" && min == max
    }
}

impl Default for GateCalmConfig {
    fn default() -> Self {
        Self {
            p0_is_gate_class: true,
            gate_max_runq_per_core: DEFAULT_GATE_MAX_RUNQ_PER_CORE,
            timing_patience_s: DEFAULT_TIMING_PATIENCE_S,
            timing_max_load_per_thread: DEFAULT_TIMING_MAX_LOAD_PER_THREAD,
            gate_io_pressure_max_pct: DEFAULT_GATE_IO_PRESSURE_MAX_PCT,
            gate_calm_hold: true,
            gate_reclaim_lent: true,
            gate_reclaim_max_cores: DEFAULT_GATE_RECLAIM_MAX_CORES,
        }
    }
}

pub fn apply_policy_entry(cfg: &mut GateCalmConfig, k: &str, v: &Value) -> Result<bool, String> {
    match k {
        "placement.p0_is_gate_class" => {
            cfg.p0_is_gate_class = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?;
        }
        "placement.gate_max_runq_per_core" => {
            cfg.gate_max_runq_per_core = if v.is_null() { None } else {
                Some(v.as_f64().filter(|f| f.is_finite() && *f > 0.0).ok_or_else(|| format!("policy.{k} must be null (off) or a number above 0"))?)
            };
        }
        "placement.timing_patience_s" => {
            cfg.timing_patience_s = v.as_u64().ok_or_else(|| format!("policy.{k} must be a whole number of seconds >= 0"))?;
        }
        TIMING_LOAD_KEY => {
            cfg.timing_max_load_per_thread = v.as_f64().filter(|f| f.is_finite() && *f > 0.0).ok_or_else(|| format!("policy.{k} must be a number above 0"))?;
        }
        "placement.gate_io_pressure_max_pct" => {
            cfg.gate_io_pressure_max_pct = v.as_f64().filter(|f| f.is_finite() && (0.0..=100.0).contains(f))
                .ok_or_else(|| format!("policy.{k} must be a percent from 0 to 100"))?;
        }
        CALM_HOLD_KEY => {
            cfg.gate_calm_hold = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?;
        }
        RECLAIM_LENT_KEY => {
            cfg.gate_reclaim_lent = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?;
        }
        RECLAIM_MAX_KEY => {
            cfg.gate_reclaim_max_cores = v.as_u64().and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| format!("policy.{k} must be a whole number of cores >= 0"))?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// The calm bar's setting, and so the pass-over rule of a gate refused by it (crate::pass_overs::rule_key).
pub const RUNQ_KEY: &str = "placement.gate_max_runq_per_core";
/// The quiet ask's own bar.
pub const TIMING_LOAD_KEY: &str = "placement.timing_max_load_per_thread";
/// Whether the node a waiting land gate is expected to finish on soonest takes no new ordinary start until the gate starts.
pub const CALM_HOLD_KEY: &str = "placement.gate_calm_hold";
/// Whether the node kept for a waiting land gate also takes back what ordinary work there uses past its claim.
pub const RECLAIM_LENT_KEY: &str = "placement.gate_reclaim_lent";
/// The most cores of use one grant round takes back on that node.
pub const RECLAIM_MAX_KEY: &str = "placement.gate_reclaim_max_cores";

/// Why a hold took back cores, as the held job's grant move and the fabd log say it.
pub fn reclaim_words(host: &str, gate: &str, read: f64, bound: f64, used: f64, cores: u32) -> String {
    format!("{host} reads {read:.2} busy cores per thread, past {bound} for land gate {gate}: held to {cores} cores, using {used:.2} ({RECLAIM_LENT_KEY})")
}

/// The refusal of ordinary work on the node kept for a waiting land gate.
pub fn calm_hold_refusal(host: &str, gate: &str, waited_s: u64, per_thread: f64, bound: f64, patience_s: u64) -> String {
    format!("{host} runs {per_thread:.2} busy cores per thread and is let calm to {bound} for land gate {gate}, waiting {waited_s} s of at most {patience_s} ({CALM_HOLD_KEY})")
}
/// The same refusal on a node that reads calm and lacks cores for the gate.
pub fn cores_hold_refusal(host: &str, gate: &str, waited_s: u64, lacks: u32, least: u32, patience_s: u64) -> String {
    format!("{host} is {lacks} cores short of the {least} land gate {gate} needs and keeps what it frees for it, waiting {waited_s} s of at most {patience_s} ({CALM_HOLD_KEY})")
}

/// The same refusal on a node that reads calm with the cores open, where the gate's last pass was refused by `rule`.
pub fn start_hold_refusal(host: &str, gate: &str, waited_s: u64, rule: &str, patience_s: u64) -> String {
    format!("{host} refused land gate {gate} by {rule} and keeps what it frees for it, waiting {waited_s} s of at most {patience_s} ({CALM_HOLD_KEY})")
}

/// The hello feature of a fabd that takes a submit's `placement.quiet` (`fab test --quiet-node`) and records the calm
/// gate's outcome (go/client/internal/fabd `PlacementQuiet`: a client strips `placement.quiet` for a fabd that does not name it).
pub const PLACEMENT_QUIET_FEATURE: &str = "placement-quiet/1";
/// The job and attempt field holding the calm gate's outcome (`CalmResult::doc`).
pub const CALM_KEY: &str = "placement_calm";

/// Whether a submit asked a calm node: `placement.quiet` true, kept on the job as `placement_quiet`. The server alone
/// writes that field (a caller's is dropped), and once the job is placed it says whether the node was quiet
/// (`CalmResult::quiet`), so the field's presence is the ask.
pub fn asks_quiet(extra: &BTreeMap<String, Value>) -> bool {
    extra.contains_key("placement_quiet") || extra.get("placement").and_then(|p| p.get("quiet")).and_then(Value::as_bool).unwrap_or(false)
}

#[derive(Debug, Clone, PartialEq)]
pub struct CalmResult {
    /// The setting whose bar judged: `TIMING_LOAD_KEY` for a quiet ask, `RUNQ_KEY` for a gate that asked none.
    pub gate: &'static str,
    pub outcome: &'static str,
    pub host: String,
    pub bound_load_per_thread: Option<f64>,
    pub bound_io_pressure_pct: Option<f64>,
    pub sample_load_per_thread: Option<f64>,
    pub sample_age_ms: Option<u64>,
    pub sample_io_pressure_pct: Option<f64>,
    pub waited_s: u64,
    pub patience_s: Option<u64>,
}

impl CalmResult {
    /// The gate ran: `sample` is the chosen node's (busy cores per thread, reading age ms) when it had a fresh one.
    #[allow(clippy::too_many_arguments)]
    pub fn judged(host: &str, bound: f64, io_bar: f64, lapsed: bool, sample: Option<(f64, u64)>, io_pct: Option<f64>, waited_s: u64, patience_s: u64) -> Self {
        let load_read = sample.filter(|(read, _)| read.is_finite() && *read >= 0.0);
        let io_read = io_pct.filter(|p| p.is_finite() && *p >= 0.0);
        let bounds_finite = bound.is_finite() && io_bar.is_finite();
        let outcome = if lapsed {
            "lapsed"
        } else if bounds_finite && load_read.is_some_and(|(read, _)| read <= bound) && io_read.is_some_and(|p| p <= io_bar) {
            "applied"
        } else {
            "unmeasured"
        };
        Self {
            gate: RUNQ_KEY, outcome, host: host.to_owned(), bound_load_per_thread: Some(bound), bound_io_pressure_pct: Some(io_bar),
            sample_load_per_thread: load_read.map(|s| s.0), sample_age_ms: load_read.map(|s| s.1), sample_io_pressure_pct: io_read,
            waited_s, patience_s: Some(patience_s),
        }
    }

    /// Whether the job may say it ran quiet: a fresh load and I/O reading of its node, both within their bounds.
    pub fn quiet(&self) -> bool {
        let within = |read: Option<f64>, bound: Option<f64>| read.zip(bound).is_some_and(|(r, b)| r <= b);
        within(self.sample_load_per_thread, self.bound_load_per_thread) && within(self.sample_io_pressure_pct, self.bound_io_pressure_pct)
    }

    /// Whether a quiet ask was judged, not a gate that asked none.
    pub fn asked_quiet(&self) -> bool { self.gate == TIMING_LOAD_KEY }

    /// Why a quiet ask's node was not quiet, for the job's placement note; None when it was, or none was asked.
    pub fn why_not_quiet(&self) -> Option<String> {
        if !self.asked_quiet() || self.quiet() { return None; }
        let mut why = Vec::new();
        match self.sample_load_per_thread.zip(self.bound_load_per_thread) {
            None => why.push("with no fresh load reading".to_owned()),
            Some((read, bound)) if read > bound => why.push(format!("at {read:.2} per thread")),
            Some(_) => {}
        }
        match self.sample_io_pressure_pct.zip(self.bound_io_pressure_pct) {
            None if self.sample_load_per_thread.is_some() => why.push("with no fresh I/O reading".to_owned()),
            Some((read, bound)) if read > bound => why.push(format!("at I/O full {read:.1} % past {bound}")),
            _ => {}
        }
        Some(format!("no quiet node in {} s; {} {}", self.waited_s, self.host, why.join(", ")))
    }

    /// The record kept on the job and the attempt, bound to `attempt_id` (null until an attempt starts).
    pub fn doc(&self, attempt_id: Option<&str>) -> Value {
        serde_json::json!({
            "gate": self.gate, "outcome": self.outcome, "host": self.host, "attempt_id": attempt_id,
            "bound": { "load_per_thread": self.bound_load_per_thread, "io_pressure_pct": self.bound_io_pressure_pct },
            "sample": if self.sample_load_per_thread.is_some() || self.sample_io_pressure_pct.is_some() {
                serde_json::json!({ "load_per_thread": self.sample_load_per_thread, "age_ms": self.sample_age_ms, "io_pressure_pct": self.sample_io_pressure_pct })
            } else { Value::Null },
            "waited_s": self.waited_s, "patience_s": self.patience_s,
        })
    }
}

/// Whether a key is one `apply_policy_entry` reads, so a live `config.set` of it reaches placement (and is judged there).
pub(crate) fn live_key(k: &str) -> bool {
    matches!(k, "placement.p0_is_gate_class" | "placement.gate_max_runq_per_core" | "placement.timing_patience_s" | TIMING_LOAD_KEY | "placement.gate_io_pressure_max_pct" | CALM_HOLD_KEY | RECLAIM_LENT_KEY | RECLAIM_MAX_KEY)
}

/// The configured gate with any live `config.set` override of a key it reads laid over it.
pub fn effective_config(base: &GateCalmConfig, runtime: &BTreeMap<String, Value>) -> GateCalmConfig {
    let mut cfg = base.clone();
    for (k, v) in runtime.iter().filter(|(k, _)| live_key(k)) {
        let _ = apply_policy_entry(&mut cfg, k, v);
    }
    cfg
}

/// The refusal of a quiet ask on a node past `placement.timing_max_load_per_thread`.
pub fn quiet_refusal(host: &str, per_thread: f64, bound: f64) -> String {
    format!("{host} runs {per_thread:.2} busy cores per thread, past {bound} for a quiet node ({TIMING_LOAD_KEY})")
}

/// The refusal of a land gate on a node past `placement.gate_max_runq_per_core`.
pub fn runq_refusal(host: &str, per_thread: f64, bound: f64) -> String {
    format!("{host} runs {per_thread:.2} busy cores per thread, past {bound} for a land gate (placement.gate_max_runq_per_core)")
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn calm_result_non_finite_sample_or_bound_never_claims_applied() {
        let neg_inf = CalmResult::judged("node-a", 0.7, 5.0, false, Some((f64::NEG_INFINITY, 10)), Some(1.0), 0, 300);
        assert_eq!(neg_inf.outcome, "unmeasured");
        assert!(neg_inf.sample_load_per_thread.is_none());

        let nan_sample = CalmResult::judged("node-a", 0.7, 5.0, false, Some((f64::NAN, 10)), Some(1.0), 0, 300);
        assert_eq!(nan_sample.outcome, "unmeasured");
        assert!(nan_sample.sample_load_per_thread.is_none());

        let inf_bound = CalmResult::judged("node-a", f64::INFINITY, 5.0, false, Some((0.2, 10)), Some(1.0), 0, 300);
        assert_eq!(inf_bound.outcome, "unmeasured");
    }
}
