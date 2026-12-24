
use crate::store::{StoreSnapshot, WallSample};
use crate::FabConfig;
use std::collections::BTreeMap;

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

fn declared(snap: &StoreSnapshot, host: &str) -> f64 {
    snap.nodes.get(host).and_then(|n| n.catalog_speed_milli).filter(|&c| c > 0).map_or(1.0, |c| f64::from(c) / 1000.0)
}

/// Each node's comparisons summed at `at`: (weight x comparison, weight, how many). Every weight halves at the same rate, so
/// the sums at a later moment are these faded by the time since, with no run read again.
#[derive(Debug, Clone)]
pub(crate) struct SpeedSums {
    at: u64,
    /// The newest run they hold: a comparison is never faded from before it was seen.
    newest: u64,
    policy: SpeedPolicy,
    declared: Vec<(String, Option<u32>)>,
    sums: BTreeMap<String, (f64, f64, u32)>,
}

impl SpeedSums {
    /// These sums at `now`, or None when another policy, another node list or a moment before their runs asks.
    pub(crate) fn faded(&self, snap: &StoreSnapshot, now: u64, policy: &SpeedPolicy) -> Option<Self> {
        if *policy != self.policy || self.at < self.newest || now < self.at
            || !snap.nodes.iter().map(|(h, n)| (h, n.catalog_speed_milli)).eq(self.declared.iter().map(|(h, c)| (h, *c))) { return None; }
        let fade = 0.5f64.powf((now - self.at) as f64 / policy.half_life_ms as f64);
        let sums = self.sums.iter().map(|(h, (pull, w, n))| (h.clone(), (pull * fade, w * fade, *n))).collect();
        Some(Self { at: now, sums, declared: self.declared.clone(), ..*self })
    }

    pub(crate) fn of(snap: &StoreSnapshot, now: u64, policy: &SpeedPolicy) -> Self {
        let weight = |seen: u64| 0.5f64.powf(now.saturating_sub(seen) as f64 / policy.half_life_ms as f64);
        let mut sums: BTreeMap<String, (f64, f64, u32)> = BTreeMap::new();
        let mut newest = 0;
        let mut add = |host: &str, seen: u64, comparison: f64| {
            let (total, w) = (sums.entry(host.to_owned()).or_insert((0.0, 0.0, 0)), weight(seen));
            total.0 += w * comparison;
            total.1 += w;
            total.2 += 1;
            newest = newest.max(seen);
        };
        for s in snap.wall_samples.iter().filter(|s| s.actual_ms > 0 && snap.nodes.contains_key(&s.host)) {
            if let Some(expected) = s.expected_ms.filter(|&e| e > 0) {
                add(&s.host, s.finished_ms, (expected as f64 / s.actual_ms as f64).ln());
            }
        }
        for kind in snap.wall_samples.kinds() {
            // host -> (log of its median wall at core speed 1.0, its newest run)
            let logs: BTreeMap<&str, (f64, u64)> = kind.by_node().filter(|(host, _)| snap.nodes.contains_key(*host))
                .filter_map(|(host, runs)| {
                    let kept: Vec<&WallSample> = runs.filter(|s| s.actual_ms > 0 && s.expected_ms.is_none_or(|e| e == 0)).take(policy.runs_kept).collect();
                    let seen = kept.iter().map(|s| s.finished_ms).max()?;
                    let wall = median(kept.iter().map(|s| s.actual_ms as f64).collect());
                    Some((host, ((wall * declared(snap, host)).ln(), seen)))
                })
                .collect();
            if logs.len() < 2 || median(logs.values().map(|(l, _)| *l).collect()).exp() < policy.min_wall_ms as f64 {
                continue;
            }
            for (host, (own, seen)) in &logs {
                let others = median(logs.iter().filter(|(h, _)| *h != host).map(|(_, (l, _))| *l).collect());
                add(host, *seen, others - own);
            }
        }
        Self { at: now, newest, policy: *policy, declared: snap.nodes.iter().map(|(h, n)| (h.clone(), n.catalog_speed_milli)).collect(), sums }
    }
}

/// Every node with at least one comparison at `now` (ms), by host. Empty when the half-life is 0. Read off the sums of the
/// last finished run (RunHistory::speed_sums), so a placement pass reads no run for it.
pub fn measured_speeds(snap: &StoreSnapshot, now: u64, policy: &SpeedPolicy) -> BTreeMap<String, MeasuredSpeed> {
    if policy.half_life_ms == 0 {
        return BTreeMap::new();
    }
    snap.wall_samples.speed_sums(snap, now, policy).sums.into_iter()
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
