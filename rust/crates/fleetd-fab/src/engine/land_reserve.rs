//! The cores `fab.land_reserve` keeps on a node for landing work, and a booking beside them.
use super::{job_draws_booking, FabError, JobEngine};
use crate::store::{JobRecord, NodeRecord, StoreSnapshot};

impl JobEngine {
    /// The cores kept on `host` for landing work now (a live config.set, else what fabd started with).
    pub(super) fn land_reserve_on(&self, snap: &StoreSnapshot, host: &str) -> u32 {
        if self.keeps_none(snap) { 0 } else { self.config.land_reserve_cores_for(&snap.settings, host) }
    }

    /// (what `host`'s land reserve holds past what its owners already use of it, the cores that work holds there),
    /// `exclude` aside. A reserve holds only what its owner does not use, as a project's floor does: the owner's claims are
    /// charged beside it, so holding it whole counted them twice. `whole` charges those claims whole (admission by claims,
    /// a grant's grow room), else each one's guaranteed width.
    pub(super) fn land_reserve_unused(&self, snap: &StoreSnapshot, host: &str, exclude: &str, whole: bool) -> (u32, u32) {
        let (gate_min, policy) = (self.gate_minimum(snap), self.grant_policy(snap));
        let live = self.live_job_ids(snap);
        let (held, guaranteed) = live.iter(snap)
            .filter(|j| j.assigned_host.as_deref() == Some(host) && j.job_id != exclude && self.job_takes_land_reserve(j))
            .fold((0u32, 0u32), |(held, guaranteed), j| (held.saturating_add(j.allocated_cores), guaranteed.saturating_add(self.guaranteed_of(snap, j, gate_min, &policy))));
        (self.land_reserve_on(snap, host).saturating_sub(if whole { held } else { guaranteed }), held)
    }

    /// The node's threads its own work keeps, whoever asks: the inventory's and the scheduler's.
    fn own_threads(&self, node: &NodeRecord) -> u32 {
        let sched = if self.config.effective_scheduler_host() == Some(node.host.as_str()) { self.config.effective_scheduler_reserve() } else { 0 };
        Self::node_reserve_threads(node).saturating_add(sched)
    }

    /// The node's threads its own work keeps now: the scheduler's plus the part of the inventory's disk-load guard
    /// (`reserve.threads`) not lent while the node's I/O stall reads calm (same rule as admission and `reserve_yield_round`).
    pub(super) fn own_threads_held(&self, snap: &StoreSnapshot, node: &NodeRecord, policy: &crate::reserves::Policy) -> u32 {
        let sched = if self.config.effective_scheduler_host() == Some(node.host.as_str()) { self.config.effective_scheduler_reserve().min(node.total_cores) } else { 0 };
        let node_reserve = Self::node_reserve_threads(node).min(node.total_cores);
        let stall_bar = self.stall_bar(snap);
        let disk_calm = node.io_pressure_full_pct.is_some_and(|p| p.is_finite() && p <= stall_bar);
        let threads_lent = if disk_calm { crate::reserves::lendable(node_reserve, 0.0, policy.share(crate::reserves::Kind::Threads)) } else { 0 };
        node_reserve.saturating_sub(threads_lent).saturating_add(sched).min(node.total_cores)
    }

    /// Claim capacity after inventory, scheduler and land reserves (`land`: what the land reserve holds there against work
    /// that is not its owner's), before bookings and running jobs. The cores of the job's own booking come before the land
    /// reserve, as in admission.
    pub(super) fn unbooked_capacity(&self, snap: &StoreSnapshot, node: &NodeRecord, job: &JobRecord, land: u32) -> u32 {
        let land = if self.job_takes_land_reserve(job) { 0 } else {
            let own: u64 = snap.bookings.holding(&node.host, crate::now_ms()).filter(|b| job_draws_booking(b, job)).filter_map(crate::store::NodeBooking::booked_cores).sum();
            land.min(node.total_cores.saturating_sub(u32::try_from(own).unwrap_or(u32::MAX)))
        };
        let policy = self.reserves_policy(snap);
        node.total_cores.saturating_sub(self.own_threads_held(snap, node, &policy).max(land))
    }

    /// Refuses a booking of `cores` for fab's own jobs that the cores kept for landing work leave no room for.
    pub(super) fn booking_beside_land(&self, snap: &StoreSnapshot, node: &NodeRecord, cores: u32) -> Result<(), FabError> {
        let land = self.land_reserve_on(snap, &node.host);
        let most = node.total_cores.saturating_sub(self.own_threads(node).max(land));
        if land == 0 || node.total_cores == 0 || cores <= most { return Ok(()); }
        Err(FabError::bad_request(format!("--cores {cores} on {} does not fit beside the {land} of its {} cores kept for landing work (fab.land_reserve): book {most} or fewer, or say --started for a run outside fab that uses them now", node.host, node.total_cores)))
    }
}
