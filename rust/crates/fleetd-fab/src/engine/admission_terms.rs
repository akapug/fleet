//! The memory and hot-disk operands placement judges one job on one node by (`JobEngine::evaluate_node_with_needs`), and
//! the CPUWeight credit its cores judgment takes.

use super::*;

/// What live memory admission compares on one node: the compute slice's MemoryMax budget, the free reading before
/// (`base_avail`) and after bookings (`effective_avail`), and the job's charge and free-RAM floor there (a light node's own).
pub(super) struct MemOperands {
    pub(super) slice_budget: Option<u64>,
    pub(super) base_avail: u64,
    pub(super) effective_avail: u64,
    pub(super) need: u64,
    pub(super) floor: Option<u64>,
}

/// What live hot-disk admission compares on one node, with the policy and the land reserve it was read under.
pub(super) struct DiskOperands {
    pub(super) disk_free: u64,
    pub(super) disk_mb: u64,
    pub(super) dp: compiler_use::DiskClaimPolicy,
    pub(super) min_free_gb: u64,
    pub(super) expected_disk_gb: u64,
    /// The placement floor this job is held to (node.min_free_gb + node.expected_disk_gb), 0 for a measured need
    /// (PlacementNeeds::meets_floor_on).
    pub(super) floor_mb: u64,
    pub(super) disk_keep: u64,
    pub(super) ask_mb: u64,
    pub(super) live_disk_claims: u64,
    pub(super) reserve_disk_claims: u64,
    pub(super) disk_claimers: usize,
    pub(super) land_reserve: LandDiskReserve,
    pub(super) effective_disk_reserve: u64,
    pub(super) base_required: u64,
    pub(super) required: u64,
}

impl JobEngine {
    /// The memory operands of `needs` on `node`; None when the node reported no RAM (live then admits on memory).
    pub(super) fn mem_operands(&self, node: &NodeRecord, light: Option<&crate::light_node::Profile>, needs: &PlacementNeeds<'_>, booked_mem_gb: u64, booked_mem_resident: u64) -> Option<MemOperands> {
        if node.memory_total_bytes == 0 && node.memory_available_bytes == 0 { return None; }
        let reserve_ram = node.reserve().effective().1;
        let slice_budget = node.memory_slice_max_bytes.or_else(|| {
            node_runner::memory_budget_bytes(node.memory_total_bytes, self.config.compute_memory_percent, reserve_ram)
        });
        let base_avail = if node.memory_available_bytes > 0 { node.memory_available_bytes } else { node.memory_total_bytes };
        let booked_unheld = booked_mem_gb.saturating_mul(crate::BYTES_PER_GIB).saturating_sub(booked_mem_resident);
        let effective_avail = if node.memory_available_bytes > 0 { base_avail.saturating_sub(booked_unheld) }
            else { base_avail.saturating_sub(booked_mem_gb.saturating_mul(crate::BYTES_PER_GIB)) };
        // A light node charges each job crate::light_node::charge (its known need, else job_memory_gb_max) and keeps its own
        // floor.
        let (need, floor) = match light {
            Some(p) => (crate::light_node::charge(p, crate::light_node::known_need(needs.mem_need, needs.mem_family).max(needs.mem_ask)), Some(p.memory_floor_bytes)),
            None => (needs.mem_need, None),
        };
        Some(MemOperands { slice_budget, base_avail, effective_avail, need, floor })
    }

    /// The jobs on `node` that count for the next RAM tmp by the memory they have shown (`crate::job_tmp::Shown`).
    pub(super) fn shown_memory(&self, snap: &StoreSnapshot, node: &NodeRecord, now: u64) -> crate::job_tmp::Shown {
        use crate::job_tmp::{Shown, DEFAULT_SHOWN_PCT, DEFAULT_SHOWN_S, SHOWN_PCT, SHOWN_S};
        let n = |key: &str, default: u64| self.live_setting(snap, key).and_then(Value::as_u64).unwrap_or(default);
        let (after_ms, pct) = (n(SHOWN_S, DEFAULT_SHOWN_S).saturating_mul(1000), n(SHOWN_PCT, DEFAULT_SHOWN_PCT));
        if after_ms == 0 { return Shown::default(); }
        // fail-open-allow: a poisoned book knows no kind's peak; each job then counts its whole claim, as a young one does.
        let Ok(book) = self.scratch_book.lock() else { return Shown::default() };
        let hosts: Vec<&str> = snap.nodes.keys().map(String::as_str).collect();
        let peaks = self.live_job_ids(snap).iter(snap)
            .filter(|j| j.state == JobState::Running && j.assigned_host.as_deref() == Some(node.host.as_str()))
            .filter(|j| j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a)).is_some_and(|a| a.started_ms > 0 && now.saturating_sub(a.started_ms) >= after_ms))
            .map(|j| (j.job_id.clone(), book.memory_peak_on(&Self::kind_key(j), &hosts).map_or(0, |(_, peak)| peak))).collect();
        Shown { pct, peaks }
    }

    /// The hot-disk operands of `needs` (as `node` sees them, PlacementNeeds::on_host) on a node that reported its hot disk.
    pub(super) fn disk_operands(&self, store: &dyn FabStore, node: &NodeRecord, needs: &PlacementNeeds<'_>, is_reserve: bool, now: u64) -> DiskOperands {
        let disk_free = node.disk_total_bytes.saturating_sub(node.disk_used_bytes);
        let disk_mb = disk_free / compiler_use::MIB;
        let dp = self.disk_policy.lock().map(|g| g.clone()).unwrap_or_else(|_| self.config.disk_policy.clone());
        let (min_free_gb, expected_disk_gb) = (self.config.node_min_free_gb, dp.expected_disk_gb);
        let floor_mb = if needs.meets_floor_on(&node.host) { min_free_gb.saturating_add(expected_disk_gb).saturating_mul(1024) } else { 0 };
        let disk_keep = min_free_gb.saturating_mul(crate::BYTES_PER_GIB).saturating_add(dp.admission_reserve_bytes);
        let ask_mb = needs.scratch_need.saturating_add(disk_keep).div_ceil(compiler_use::MIB);
        // The hot store's claims only: a room spilled onto the overflow volume is charged there (ScratchVolume), and the
        // overflow is judged after the hot verdict refuses (evaluate_node_with_needs, overflow_spill).
        let (live_disk_claims, reserve_disk_claims, disk_claimers) = self.disk_claims_summary(store, &node.host, needs.exclude_key, now, ScratchVolume::Hot);
        // Only work that does not take the reserve is held back by it (land_disk_reserve_on sizes it).
        let land_reserve = if is_reserve { LandDiskReserve::default() } else { self.land_disk_reserve_on(store.snapshot(), &node.host, node.disk_total_bytes, disk_keep) };
        let effective_disk_reserve = land_reserve.bytes.saturating_sub(reserve_disk_claims);
        let base_required = needs.scratch_need.saturating_add(live_disk_claims).saturating_add(disk_keep);
        DiskOperands {
            disk_free, disk_mb, dp, min_free_gb, expected_disk_gb, floor_mb, disk_keep, ask_mb,
            live_disk_claims, reserve_disk_claims, disk_claimers, land_reserve, effective_disk_reserve,
            base_required, required: base_required.saturating_add(effective_disk_reserve),
        }
    }

    /// The CPUWeight credit node_loaded takes.
    pub(super) fn yielding_burst(&self, snap: &StoreSnapshot, node: &NodeRecord, needs: &PlacementNeeds<'_>, whole: bool, busy: Option<f64>, now: u64) -> BurstBack {
        busy.filter(|_| !needs.quiet && (!whole || self.cpu_share.weight_by_claim)).map_or(BurstBack::default(), |b| {
            self.burst_given_back(snap, &node.host, crate::probe::idle_window_covered_at_ms(node), b, needs.exclude_key, now)
        })
    }
}
