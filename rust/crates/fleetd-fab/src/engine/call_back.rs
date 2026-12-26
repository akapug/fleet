//! What the land reserve's owner can have back on a node before the jobs there end.
use super::JobEngine;
use crate::reserves::{borrow_of, Kind, Policy, YIELD_KEY};
use crate::store::{JobState, StoreSnapshot};
use std::collections::BTreeMap;

/// From a stop or a shrink due to its cores free: the grant round comes after each dispatch pass, and an attempt
/// ended 0.3 s after its stop in the middle, 1.3 s in nine of ten.
const TAKEN_BACK_S: f64 = 5.0;

impl JobEngine {
    /// Each running loan of `host`'s land reserve: its job, in how many seconds its cores are free once a job asks for them,
    /// and how many: the whole grant of one the reserve may stop, else what it holds above its least.
    pub(super) fn land_loans_back(&self, snap: &StoreSnapshot, policy: &Policy, host: &str, now: u64) -> BTreeMap<String, (f64, u32)> {
        if !policy.lend || policy.call_back_gain >= 1.0 { return BTreeMap::new(); }
        let cap_s = policy.age_cap_s(Kind::Land, self.live_setting(snap, "placement.preempt_max_age_s").and_then(serde_json::Value::as_u64).unwrap_or(super::DEFAULT_PREEMPT_MAX_AGE_S));
        let live = self.live_job_ids(snap);
        live.iter(snap).filter(|j| j.state == JobState::Running && j.assigned_host.as_deref() == Some(host)).filter_map(|j| {
            let (on, kinds, least) = borrow_of(&j.extra)?;
            let lent = *kinds.get(&Kind::Land).filter(|_| on == host)?;
            let age_ms = now.saturating_sub(snap.attempts.get(j.current_attempt_id.as_ref()?)?.started_ms);
            let own = self.own_floor_cores(snap, policy, host, j);
            let (wait_s, cores) = if least && own == 0 && self.restartable(snap, j) && cap_s.is_none_or(|cap| age_ms <= cap * 1000) {
                let going = j.extra.get(YIELD_KEY).is_some_and(|y| y.get("attempt").and_then(serde_json::Value::as_str) == j.current_attempt_id.as_deref());
                (if going { 0.0 } else { policy.spared_ms(Kind::Land, age_ms) as f64 / 1000.0 }, j.allocated_cores)
            } else {
                (0.0, lent.min(j.allocated_cores.saturating_sub(j.min_cores.max(own))))
            };
            (cores > 0).then(|| (j.job_id.clone(), (wait_s + TAKEN_BACK_S, cores)))
        }).collect()
    }
}
