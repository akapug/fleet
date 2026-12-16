//! A node's measured core speed: gen3 fabd/executors.py `NodeRunner.measured_speeds` over gen5's completed-job walls.
//!
//! Evidence is the same work timed on two or more nodes: one group per project, repo and kind identity (`kind_id`, gen3
//! kinduse kind_of, the key gen3's resourceuse.Book.shared_commands groups by), each node's median of its newest
//! placement.finish_runs_kept walls times its declared core speed (1.0 when it declares none), that work's wall at core
//! speed 1.0. A node's comparison is the log of the other nodes' median of that figure over its own: 0 when it runs as
//! its catalog says. A group whose median figure is under placement.measured_speed_min_wall_s is left out (its wall is
//! the launch, not the cores). A wall a job declared it expected (`expected_wall_ms`, a gen5 submit field) is a
//! comparison of its own, ln(expected / actual). Each comparison weighs 0.5 per placement.measured_speed_half_life_s
//! since the node's newest run of that work, and the declared speed is the prior, worth placement.measured_speed_prior
//! comparisons at 0: the factor is exp(sum(weight x comparison) / (sum(weight) + prior)), bounded to
//! [placement.measured_speed_factor_min, placement.measured_speed_factor_max], so it is never zero and it returns to the
//! declared speed as its evidence ages. A half-life of 0 turns it off: placement reads the catalog.
//!
//! 12-11: gen5 weighed every sample in a one-hour window alike and kept them in memory only, so a slow run counted in
//! full until it fell out of the window, and every restart read every node at its declared speed. The walls now live in
//! the store (sqlite_store's gen5_wall_samples table) and age by the half-life.

use crate::store::{StoreSnapshot, WallSample};
use crate::FabConfig;
use std::collections::BTreeMap;

/// What the estimator reads of the config: gen3's placement.measured_speed_* and finish_runs_kept.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpeedPolicy {
    pub half_life_ms: u64,
    pub prior: f64,
    pub factor_min: f64,
    pub factor_max: f64,
    pub min_wall_ms: u64,
    pub runs_kept: usize,
}

impl SpeedPolicy {
    pub fn of(config: &FabConfig) -> Self {
        Self {
            half_life_ms: config.measured_speed_half_life_s.saturating_mul(1000),
            prior: config.measured_speed_prior,
            factor_min: config.measured_speed_factor_min,
            factor_max: config.measured_speed_factor_max,
            min_wall_ms: config.measured_speed_min_wall_s.saturating_mul(1000),
            runs_kept: config.finish_runs_kept.max(1),
        }
    }
}

/// One node's measured speed: the factor on its declared core speed, how many comparisons made it and their weight.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeasuredSpeed {
    pub factor: f64,
    pub comparisons: u32,
    pub weight: f64,
}

impl MeasuredSpeed {
    /// The node's wall against its declared speed (1.0: as declared; 2.0: twice as long), what node.list shows as
    /// measured_wall_ratio.
    pub fn wall_ratio(&self) -> f64 {
        1.0 / self.factor
    }
}

/// statistics.median: the middle value, or the mean of the two middle ones. `values` is non-empty.
fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    let n = values.len();
    if n % 2 == 1 { values[n / 2] } else { (values[n / 2 - 1] + values[n / 2]) / 2.0 }
}

/// Every node with at least one comparison at `now` (ms), by host. Empty when the half-life is 0.
pub fn measured_speeds(snap: &StoreSnapshot, now: u64, policy: &SpeedPolicy) -> BTreeMap<String, MeasuredSpeed> {
    if policy.half_life_ms == 0 {
        return BTreeMap::new();
    }
    let declared = |host: &str| {
        snap.nodes.get(host).and_then(|n| n.catalog_speed_milli).filter(|&c| c > 0).map_or(1.0, |c| f64::from(c) / 1000.0)
    };
    let weight = |seen: u64| 0.5f64.powf(now.saturating_sub(seen) as f64 / policy.half_life_ms as f64);
    let mut sums: BTreeMap<String, (f64, f64, u32)> = BTreeMap::new();
    let mut add = |host: &str, w: f64, comparison: f64| {
        let total = sums.entry(host.to_owned()).or_insert((0.0, 0.0, 0));
        total.0 += w * comparison;
        total.1 += w;
        total.2 += 1;
    };
    // (project, repo, kind) -> host -> its walls, oldest first.
    let mut groups: BTreeMap<(&str, &str, &str), BTreeMap<&str, Vec<&WallSample>>> = BTreeMap::new();
    for s in snap.wall_samples.iter().filter(|s| s.actual_ms > 0 && snap.nodes.contains_key(&s.host)) {
        if let Some(expected) = s.expected_ms.filter(|&e| e > 0) {
            add(&s.host, weight(s.finished_ms), (expected as f64 / s.actual_ms as f64).ln());
            continue;
        }
        let Some(kind) = s.kind.as_deref() else { continue };
        groups.entry((&s.project, &s.repo, kind)).or_default().entry(&s.host).or_default().push(s);
    }
    for nodes in groups.values().filter(|nodes| nodes.len() >= 2) {
        // host -> (log of its median wall at core speed 1.0, its newest run)
        let logs: BTreeMap<&str, (f64, u64)> = nodes
            .iter()
            .map(|(host, runs)| {
                let kept = &runs[runs.len().saturating_sub(policy.runs_kept)..];
                let wall = median(kept.iter().map(|s| s.actual_ms as f64).collect());
                (*host, ((wall * declared(host)).ln(), kept.iter().map(|s| s.finished_ms).max().unwrap_or(0)))
            })
            .collect();
        if median(logs.values().map(|(l, _)| *l).collect()).exp() < policy.min_wall_ms as f64 {
            continue;
        }
        for (host, (own, seen)) in &logs {
            let others = median(logs.iter().filter(|(h, _)| *h != host).map(|(_, (l, _))| *l).collect());
            add(host, weight(*seen), others - own);
        }
    }
    sums.into_iter()
        .map(|(host, (pull, w, comparisons))| {
            let factor = (pull / (w + policy.prior)).exp().clamp(policy.factor_min, policy.factor_max);
            (host, MeasuredSpeed { factor, comparisons, weight: w })
        })
        .collect()
}

/// `host`'s measured speed at `now`, or None (no comparison, or the half-life is 0).
pub fn measured_speed(snap: &StoreSnapshot, host: &str, now: u64, policy: &SpeedPolicy) -> Option<MeasuredSpeed> {
    measured_speeds(snap, now, policy).remove(host).filter(|m| m.factor.is_finite() && m.factor > 0.0)
}
