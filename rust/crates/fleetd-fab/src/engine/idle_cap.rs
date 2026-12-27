//! The cap of a job that may not burst follows what its node leaves idle.

use super::{node_runner, JobEngine, JobState};
use crate::grant_release;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// `job.cap_idle_floor_pct`: the share of a node's open CPUs a followed cap leaves idle. 100 is the fixed cap.
pub const CAP_IDLE_FLOOR_PCT: &str = "job.cap_idle_floor_pct";
pub const DEFAULT_CAP_IDLE_FLOOR_PCT: f64 = 10.0;
/// A cap in use to this share is one that binds.
const BINDS: f64 = 0.8;

/// Open-pool spare CPUs past `floor_pct` of the open pool (`total_cores - unopen`), subtracting dead/fixed `unopen` CPUs
/// conservatively from the node's host-wide idle reading so idle held CPUs never read as spare open capacity.
fn open_room(idle_pct: f64, total_cores: u32, unopen: u32, floor_pct: f64) -> f64 {
    let cpus = total_cores.saturating_sub(unopen);
    if cpus == 0 || floor_pct >= 100.0 { return 0.0; }
    let idle_open = (idle_pct / 100.0 * f64::from(total_cores) - f64::from(unopen)).max(0.0);
    idle_open - floor_pct / 100.0 * f64::from(cpus)
}

/// The cap to set, or None to leave `cap`: straight to `base` when no spare room (`share <= 0.0`) or `base >= cpus`;
/// downward moves apply at once without a deadband; upward moves skip moves under a tenth or 2 CPUs.
fn followed(cap: u32, base: u32, cpus: u32, used: f64, share: f64) -> Option<u32> {
    if share <= 0.0 || base >= cpus { return (cap > base).then_some(base); }
    if cap == base && used < BINDS * f64::from(cap) { return None; }
    let want = ((used + share).max(0.0) as u32).min(cpus).max(base);
    if want < cap { return Some(want); }
    (want > cap && want - cap >= (cap / 10).max(2)).then_some(want)
}

pub(super) fn bound_to_fixed_booking(snap: &super::StoreSnapshot, host: &str, job: &crate::store::JobRecord) -> bool {
    let Some(bid) = job.extra.get(super::BOOKING_KEY).and_then(Value::as_str) else { return false };
    snap.bookings.on(host).iter().any(|b| (b.book_id() == Some(bid) || b.key() == bid) && b.is_fixed())
        || job.extra.get("strict_reason").and_then(Value::as_str) == Some("its booking's fixed cores are there")
}

impl JobEngine {
    /// One pass over the running jobs capped only by weight (`land`, `p0` while `job.cpu_burst` is on). Node calls run
    /// outside the store lock and serialize per job under `one_move`.
    pub(super) fn idle_cap_round(&self) {
        let per_core = self.config.extra.get("job.cpu_quota_percent_per_core").and_then(Value::as_u64).unwrap_or(node_runner::DEFAULT_CPU_QUOTA_PERCENT_PER_CORE);
        if per_core == 0 { return; }
        // (job, attempt, node, cores held, cap, base, open node CPUs, use, force_base), and each node's open spare.
        let mut work = Vec::new();
        let mut spare = BTreeMap::new();
        {
            let Ok(guard) = self.store.lock() else { return };
            let (snap, now) = (guard.snapshot(), super::now_ms());
            let floor = self.live_setting(snap, CAP_IDLE_FLOOR_PCT).and_then(Value::as_f64).unwrap_or(DEFAULT_CAP_IDLE_FLOOR_PCT);
            let policy = self.grant_policy(snap);
            let (Ok(samples), Ok(mut caps)) = (self.cpu_samples.lock(), self.idle_caps.lock()) else { return };
            let live = self.live_job_ids(snap);
            let mut live_atts = (!caps.is_empty()).then(BTreeSet::new);
            for job in live.iter(snap).filter(|j| j.state == JobState::Running) {
                let Some(att) = job.current_attempt_id.as_deref() else { continue };
                if let Some(ref mut set) = live_atts { set.insert(att); }
                let Some(host) = job.assigned_host.as_deref() else { continue };
                let lent_cap = caps.get(att).copied();
                let claim = self.cpu_claim(snap, job, &policy);
                if !self.cpu_share.capped_by_weight(&claim) || Self::held_for_gate(job, att) || bound_to_fixed_booking(snap, host, job) { continue; }
                let base = u32::try_from((u64::from(job.allocated_cores.max(claim.most.unwrap_or(0)).max(1)) * per_core).div_ceil(100)).unwrap_or(u32::MAX);
                let cap = lent_cap.unwrap_or(base);
                let node = snap.nodes.get(host).filter(|n| crate::light_node::profile(n).is_none());
                let idle = node.and_then(|n| Self::reading_age(&self.config, n, now).ok().and(Self::idle_net_of_ended(snap, n)));
                let used = samples.get(&job.job_id).filter(|s| self.read_lately(s, now)).and_then(|s| grant_release::latest_rate(s));
                let (Some(node), Some(idle), Some(used)) = (node, idle, used) else {
                    if lent_cap.is_some() {
                        work.push((job.job_id.clone(), att.to_owned(), host.to_owned(), job.allocated_cores, cap, base, 0, 0.0, true));
                    }
                    continue;
                };
                let unopen = super::shut_cpus(snap, node).0
                    .saturating_add(super::live_fixed_booking_cpus(snap, node, now))
                    .min(node.total_cores);
                let cpus = node.total_cores.saturating_sub(unopen);
                if base >= cpus {
                    if lent_cap.is_some() {
                        work.push((job.job_id.clone(), att.to_owned(), host.to_owned(), job.allocated_cores, cap, base, cpus, used, true));
                    }
                    continue;
                }
                if cap == base && used < BINDS * f64::from(cap) { continue; }
                let room = spare.entry(host.to_owned()).or_insert((open_room(idle, node.total_cores, unopen, floor), 0u32));
                room.1 += 1;
                work.push((job.job_id.clone(), att.to_owned(), host.to_owned(), job.allocated_cores, cap, base, cpus, used, false));
            }
            if let Some(set) = live_atts { caps.retain(|att, _| set.contains(att.as_str())); }
        }
        for (job, att, host, cores, cap, base, cpus, used, force_base) in work {
            let (want, room) = if force_base {
                ((cap > base).then_some(base), 0.0)
            } else {
                let (room, jobs) = spare[&host];
                (followed(cap, base, cpus, used, room / f64::from(jobs)), room)
            };
            let Some(want) = want else { continue };
            let _moving = self.one_move(&job);
            let still_matches = self.store.lock().ok().zip(self.idle_caps.lock().ok()).is_some_and(|(g, caps)| {
                g.snapshot().jobs.get(&job).is_some_and(|j| {
                    j.state == JobState::Running
                        && j.current_attempt_id.as_deref() == Some(att.as_str())
                        && j.assigned_host.as_deref() == Some(host.as_str())
                        && !Self::held_for_gate(j, &att)
                        && j.allocated_cores == cores
                        && caps.get(&att).copied().unwrap_or(base) == cap
                })
            });
            if !still_matches { continue; }
            let target = (want != base).then_some(want);
            match self.executor.cap_attempt(&att, cores, target) {
                Ok(()) => {
                    if target.is_none() {
                        eprintln!("fabd: cap: {job} on {host} returns to base quota, was {cap} CPUs");
                    } else {
                        eprintln!("fabd: cap: {job} on {host} may use {want} CPUs, was {cap} (it uses {used:.1}; {room:.0} of the node's idle ones past the floor)");
                    }
                    if let (Ok(g), Ok(mut caps)) = (self.store.lock(), self.idle_caps.lock()) {
                        let live = g.snapshot().jobs.get(&job).is_some_and(|j| {
                            j.state == JobState::Running && j.current_attempt_id.as_deref() == Some(att.as_str()) && j.allocated_cores == cores
                        });
                        if target.is_none() || !live { caps.remove(&att); } else { caps.insert(att, want); }
                    }
                }
                Err(e) => eprintln!("fabd: cap: {job} on {host} keeps {cap} CPUs: {}", e.message),
            }
        }
    }

    /// Drop any lent idle caps on `host` back to base immediately when a neighbour is dispatched there.
    /// Must be called without `self.store` held.
    pub(super) fn drop_idle_caps_on_host(&self, host: &str, exclude_job: &str) {
        if self.idle_caps.lock().is_ok_and(|c| c.is_empty()) { return; }
        let lent: Vec<(String, String, u32, u32)> = {
            let (Ok(g), Ok(caps)) = (self.store.lock(), self.idle_caps.lock()) else { return };
            if caps.is_empty() { return; }
            let snap = g.snapshot();
            self.live_job_ids(snap).iter(snap)
                .filter(|j| j.state == JobState::Running && j.assigned_host.as_deref() == Some(host) && j.job_id != exclude_job)
                .filter_map(|j| {
                    let att = j.current_attempt_id.as_deref()?;
                    let cap = caps.get(att).copied()?;
                    Some((j.job_id.clone(), att.to_owned(), j.allocated_cores, cap))
                })
                .collect()
        };
        for (job, att, cores, cap) in lent {
            let _moving = self.one_move(&job);
            let still_lent = self.store.lock().ok().zip(self.idle_caps.lock().ok()).is_some_and(|(g, caps)| {
                caps.contains_key(&att) && g.snapshot().jobs.get(&job).is_some_and(|j| {
                    j.state == JobState::Running
                        && j.current_attempt_id.as_deref() == Some(att.as_str())
                        && j.assigned_host.as_deref() == Some(host)
                        && !Self::held_for_gate(j, &att)
                        && j.allocated_cores == cores
                })
            });
            if !still_lent { continue; }
            match self.executor.cap_attempt(&att, cores, None) {
                Ok(()) => {
                    eprintln!("fabd: cap: {job} on {host} returns to base quota, was {cap} CPUs (neighbour {exclude_job} dispatched)");
                    if let Ok(mut caps) = self.idle_caps.lock() { caps.remove(&att); }
                }
                Err(e) => eprintln!("fabd: cap: {job} on {host} keeps {cap} CPUs on neighbour dispatch: {}", e.message),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{followed, open_room};

    #[test]
    fn a_cap_that_binds_follows_the_idle_cpus_and_returns_when_they_go() {
        assert_eq!(followed(25, 25, 128, 24.5, 66.0), Some(90), "78 idle of 128, a floor of 12");
        assert_eq!(followed(25, 25, 128, 12.0, 66.0), None, "a cap that does not bind stays");
        assert_eq!(followed(80, 25, 128, 79.9, -6.4), Some(25), "no spare room: straight to base without deadband");
        assert_eq!(followed(80, 25, 128, 79.0, 0.0), Some(25), "zero spare room (e.g. floor=0 at idle=0%): straight to base");
        assert_eq!(followed(80, 25, 128, 70.0, 4.0), Some(74), "shrink ignores upward deadband");
        assert_eq!(followed(80, 25, 20, 15.0, 10.0), Some(25), "base >= open cpus returns to base");
        assert_eq!(followed(79, 25, 128, 78.0, 2.0), None, "a small upward move is not worth a call");
        assert!(open_room(50.0, 128, 64, 10.0) <= 0.0, "64 idle shut/fixed + 64 open busy has no open spare");
        assert!(open_room(0.0, 128, 0, 0.0) <= 0.0, "floor=0 at idle=0% has no spare");
        assert!(open_room(100.0, 128, 0, 100.0) <= 0.0, "floor=100 always has no spare");
    }
}
