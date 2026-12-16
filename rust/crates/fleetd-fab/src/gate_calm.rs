//! The calm-node gate land gates and quiet asks pass (gen3 fleet-rebuild aa1a191ba5 + b23289e144 + 8e73e57bd3; 12-09
//! 02:56Z: both fast nodes carried 2-core bookings and ordinary work, the land driver logged 546 CORE_BLOCKED lines, and
//! gates started on busy nodes came back red and went green alone). What was the gate floor's file: the fab placement
//! rebuild (wave 2 C+D, 12-14) moved land work's first call on cores to the land reserve (crate::reserves) and deleted
//! the floor, the p0 hold and its preempt; the calm gate stays.
//!
//! `placement.gate_max_runq_per_core` (default 0.7, null off): a land gate (land work that declares its wall or names a
//! core-speed floor, as every gen5 gate, pre-gate and regeneration does: scripts/land's --wall-min since wave 3; a rung or
//! keeper with neither of its own is not one) never starts on a
//! node whose measured busy cores per thread are past this, and waits for one as a core-blocked ask, at most
//! `placement.timing_patience_s` (300), then places as any job does with a note that says so. 12-08 17:00Z to 12-09
//! 03:00Z, of the gate-sized push proofs (grant 8 or more) the 9 started at 0.7 or more per thread failed 7 times, the 169
//! under it 46 times (26-28 % in every band under 0.7).
//!
//! `placement.gate_calm_hold` (default true): while a land gate waits for a calm node, the node it could start on soonest
//! takes no new ordinary start until it reads within the bar, for at most that patience. Gen3 did this for p0 gates
//! (`placement.p0_gate_outranks`, gatefloor.hold_target: "so its load can fall"); wave 2 D (12-14) replaced that hold by the
//! land reserve, which gives a gate back cores, while this bar judges the whole node. 12-16 09:46Z: four finished changes
//! waited behind one gate while every fast node read 0.94 to 0.98, refilled with tests as fast as they ended. Now any land
//! gate, as tickets are normal; one node, the oldest gate's; land, p0 and strictly pinned work still start there.
//!
//! `placement.gate_io_pressure_max_pct` (default 5, the shared bar): a p0 land gate reads I/O stall (full avg60, the scope
//! `placement.stall_psi_scope` names) against this bar instead of `placement.admit_io_pressure_max_pct`, which every
//! other job and every memory reading keep (gen3 5d103f7fe5 + 62a258e0c9 set one bar for all work). 12-10 02:00Z a p0 gate
//! sat unplaced past 4 minutes while the two fast nodes read 5.5-8 % in fab's own slices and the next node 35-46 %. The
//! default does not widen admission: a gate red from a timing assert under load costs a whole regate, and 12-10 00:10-03:48Z
//! 14 of 19 failed gates were such flakes. Raise it only with a measured red rate for gates placed in the band it admits.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// gen3 fabd/defaults.json `placement.gate_max_runq_per_core` (null turns it off).
pub const DEFAULT_GATE_MAX_RUNQ_PER_CORE: Option<f64> = Some(0.7);
/// gen3 fabd/defaults.json `placement.timing_patience_s`: how long a land gate waits for a calm node.
pub const DEFAULT_TIMING_PATIENCE_S: u64 = 300;
/// `placement.gate_io_pressure_max_pct`: a p0 land gate's I/O stall bar (full avg60 %), by default the shared 5. From gen3
/// fabd's own records 12-07 to 12-10 (attempt readings and job results): the two core-speed 0.5+ nodes read p90 6.0 % and
/// p95 8.9 % while 1,202 p0 land-gate attempts ran, so 10 would admit 96 % of their readings; but the gates' red rate by the
/// placed node's reading was 37 % at 0-1 % (947 gates), 37 % at 1-3 (132) and 38 % at 3-5 (95), and only 4 gates were
/// placed past 5. Nothing measures whether a gate placed at 5-10 % reds more, so the default admits no more than ordinary
/// work does; the key lets a measured window try a higher bar with one `config.set`.
pub const DEFAULT_GATE_IO_PRESSURE_MAX_PCT: f64 = 5.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GateCalmConfig {
    /// Exact p0 qualifications share the calm-node test, not land identity or its reserves.
    pub p0_is_gate_class: bool,
    pub gate_max_runq_per_core: Option<f64>,
    pub timing_patience_s: u64,
    pub gate_io_pressure_max_pct: f64,
    pub gate_calm_hold: bool,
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
            gate_io_pressure_max_pct: DEFAULT_GATE_IO_PRESSURE_MAX_PCT,
            gate_calm_hold: true,
        }
    }
}

/// Apply one `placement.p0_is_gate_class`, `placement.gate_max_runq_per_core`,
/// `placement.timing_patience_s` or `placement.gate_io_pressure_max_pct` (gen3 gatefloor.validate); `Ok(true)` when
/// handled. A bad value refuses.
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
        "placement.gate_io_pressure_max_pct" => {
            cfg.gate_io_pressure_max_pct = v.as_f64().filter(|f| f.is_finite() && (0.0..=100.0).contains(f))
                .ok_or_else(|| format!("policy.{k} must be a percent from 0 to 100"))?;
        }
        CALM_HOLD_KEY => {
            cfg.gate_calm_hold = v.as_bool().ok_or_else(|| format!("policy.{k} must be true or false"))?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// Whether the node a waiting land gate could start on soonest takes no new ordinary start until it reads calm.
pub const CALM_HOLD_KEY: &str = "placement.gate_calm_hold";

/// The refusal of ordinary work on the node kept for a waiting land gate.
pub fn calm_hold_refusal(host: &str, gate: &str, waited_s: u64, per_thread: f64, bound: f64, patience_s: u64) -> String {
    format!("{host} runs {per_thread:.2} busy cores per thread and is let calm to {bound} for land gate {gate}, waiting {waited_s} s of at most {patience_s} ({CALM_HOLD_KEY})")
}

/// The hello feature of a fabd that takes a submit's `placement.quiet` (`fab test --quiet-node`) and records the calm
/// gate's outcome (go/fabclient `PlacementQuiet`: a client strips `placement.quiet` for a fabd that does not name it).
pub const PLACEMENT_QUIET_FEATURE: &str = "placement-quiet/1";
/// The job and attempt field holding the calm gate's outcome (`CalmResult::doc`).
pub const CALM_KEY: &str = "placement_calm";

/// Whether a submit asked a calm node: `placement.quiet` true, kept on the job as `placement_quiet`.
pub fn asks_quiet(extra: &BTreeMap<String, Value>) -> bool {
    extra.get("placement_quiet").or_else(|| extra.get("placement").and_then(|p| p.get("quiet"))).and_then(Value::as_bool).unwrap_or(false)
}

/// The calm gate's outcome on the node a placement chose (gen3 34a4e3b27d `--quiet-node`; gen5's gate is
/// `placement.gate_max_runq_per_core` for `placement.timing_patience_s`, beside the I/O stall bar every admission holds).
/// `applied`: the gate judged a fresh sample of the chosen node within its bound, and that reading carried the node's I/O
/// stall (a node read with no I/O figure proves no calm disk). `lapsed`: the job waited past its
/// patience and placed as any job does. `unmeasured`: the chosen node had no fresh sample, or the placement did not pass
/// the gate (a pin, the local fallback); a missing reading is never `applied`.
#[derive(Debug, Clone, PartialEq)]
pub struct CalmResult {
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
            outcome, host: host.to_owned(), bound_load_per_thread: Some(bound), bound_io_pressure_pct: Some(io_bar),
            sample_load_per_thread: load_read.map(|s| s.0), sample_age_ms: load_read.map(|s| s.1), sample_io_pressure_pct: io_read,
            waited_s, patience_s: Some(patience_s),
        }
    }

    /// A quiet ask placed without the gate (a pin, the local fallback).
    pub fn ungated(host: &str, waited_s: u64) -> Self {
        Self {
            outcome: "unmeasured", host: host.to_owned(), bound_load_per_thread: None, bound_io_pressure_pct: None,
            sample_load_per_thread: None, sample_age_ms: None, sample_io_pressure_pct: None, waited_s, patience_s: None,
        }
    }

    /// The record kept on the job and the attempt, bound to `attempt_id` (null until an attempt starts).
    pub fn doc(&self, attempt_id: Option<&str>) -> Value {
        serde_json::json!({
            "gate": "placement.gate_max_runq_per_core", "outcome": self.outcome, "host": self.host, "attempt_id": attempt_id,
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
    matches!(k, "placement.p0_is_gate_class" | "placement.gate_max_runq_per_core" | "placement.timing_patience_s" | "placement.gate_io_pressure_max_pct" | CALM_HOLD_KEY)
}

/// The configured gate with any live `config.set` override of a key it reads laid over it.
pub fn effective_config(base: &GateCalmConfig, runtime: &BTreeMap<String, Value>) -> GateCalmConfig {
    let mut cfg = base.clone();
    for (k, v) in runtime.iter().filter(|(k, _)| live_key(k)) {
        let _ = apply_policy_entry(&mut cfg, k, v);
    }
    cfg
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
