//! Cores promised and not used, that no job in the queue may wait for: the idle floor of a running job, and the room kept for a
//! strict pin that cannot start yet.
//!
//! A floor that stands idle counts in admission by its use. The grant and its CPU weight stay what they are:
//! whoever has the floor gets it back by weight the moment it runs.
//!
//! A pin waiting past its patience has what it starts on kept for it. That emptied the fastest box from under
//! everybody. So the hold names the moment it gets firm, node.pin_backfill_s after the patience, and a job that is
//! over by then starts in the kept room: the pin waits for nobody longer than it did for them.
use super::{grant_release, now_ms, GrantReleasePolicy, JobEngine};
use crate::store::{JobRecord, JobState, StoreSnapshot};
use serde_json::Value;

/// placement.idle_floor_after_s: how long a job runs before its floor may count by its use. 0: never, as before.
pub(crate) const AFTER_S: &str = "placement.idle_floor_after_s";
const DEFAULT_AFTER_S: u64 = 300;
/// node.pin_backfill_s: how long after node.pin_patience_s jobs that end in time still pass a waiting strict pin. 0: none do.
pub(crate) const PIN_BACKFILL_S: &str = "node.pin_backfill_s";
const DEFAULT_PIN_BACKFILL_S: u64 = 240;

impl JobEngine {
    /// In how many seconds the hold of `pin`, which has waited `waited_ms`, gets firm: at once for p0 and land work.
    pub(super) fn pin_firm_in_s(&self, snap: &StoreSnapshot, pin: &JobRecord, waited_ms: u64, patience_ms: u64) -> u64 {
        if pin.priority == "p0" || pin.land_priority || self.job_class(pin) != "bulk" { return 0; }
        let backfill = self.live_setting(snap, PIN_BACKFILL_S).and_then(Value::as_u64).unwrap_or(DEFAULT_PIN_BACKFILL_S);
        (backfill.saturating_mul(1000).saturating_add(patience_ms)).saturating_sub(waited_ms) / 1000
    }

    /// What of `held`, the cores promised to a running job, admission counts: the most it used in any reading of its busy
    /// window plus placement.learned_claim_margin_cores, at least one core. All of it for p0 and land work, a gate, a timed or
    /// exact ask, a size somebody set, and a job whose use is not read whole.
    pub(super) fn floor_in_use(&self, snap: &StoreSnapshot, job: &JobRecord, held: u32, policy: &GrantReleasePolicy) -> u32 {
        let count = |key: &str, default: u64| self.live_setting(snap, key).and_then(Value::as_u64).unwrap_or(default);
        let after = count(AFTER_S, DEFAULT_AFTER_S);
        if after == 0 || held <= 1 || job.state != JobState::Running || job.priority == "p0" || job.land_priority || Self::declared_gate(policy, &job.extra) { return held; }
        if self.elastic_least(self.kind_needs(snap, job), job, policy).is_none() { return held; }
        let (Ok(states), Ok(samples)) = (self.grant_states.lock(), self.cpu_samples.lock()) else { return held };
        let (Some(state), Some(read)) = (states.get(&job.job_id), samples.get(&job.job_id)) else { return held };
        let (Some(since), Some(last)) = (state.running_since_s, read.last()) else { return held };
        let now = now_ms() as f64 / 1000.0;
        if state.grant_by.is_some() || !grant_release::metered(state) || now - since < after as f64 || !(0.0..=policy.learned_claim_fresh_s).contains(&(now - last.when_s)) { return held; }
        // The readings kept reach back one busy window; a hole in them, or a window not full yet, says nothing.
        let read = grant_release::node_readings(read);
        if read.first().is_none_or(|first| last.when_s - first.when_s < after.min(policy.busy_window_s) as f64) { return held; }
        let margin = count(super::LEARNED_CLAIM_MARGIN_CORES, super::DEFAULT_LEARNED_CLAIM_MARGIN_CORES) as f64;
        grant_release::peak_rate(read).map_or(held, |peak| held.min((peak + margin).ceil().max(1.0) as u32))
    }
}
