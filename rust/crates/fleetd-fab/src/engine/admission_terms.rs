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

/// A p0 job's part of a full node (`JobEngine::weighed`): the cores in use it wins from the jobs there, and its share of the node's
/// `cpus` by its weight, `mine`, against theirs together, `others`. `tightest`: the most a p0 job or landing, it or one there,
/// needs at least for each unit of its weight.
#[derive(Debug, Clone, Copy)]
pub(super) struct Weighed { pub(super) tightest: f64, pub(super) wins: f64, pub(super) share: f64, pub(super) cpus: f64, pub(super) mine: u64, pub(super) others: u64 }

impl JobEngine {
    /// Use the same slice for admission and for the running job's hard ceiling.
    pub(super) fn slice_budget(&self, node: &NodeRecord) -> Option<u64> {
        node.memory_slice_max_bytes.or_else(|| {
            node_runner::memory_budget_bytes(node.memory_total_bytes, self.config.compute_memory_percent, node.reserve().effective().1)
        })
    }

    /// The memory operands of `needs` on `node`; None when the node reported no RAM (live then admits on memory).
    pub(super) fn mem_operands(&self, node: &NodeRecord, light: Option<&crate::light_node::Profile>, needs: &PlacementNeeds<'_>, booked: &booked_memory::BookedMemory) -> Option<MemOperands> {
        if node.memory_total_bytes == 0 && node.memory_available_bytes == 0 { return None; }
        let slice_budget = self.slice_budget(node);
        let base_avail = if node.memory_available_bytes > 0 { node.memory_available_bytes } else { node.memory_total_bytes };
        let effective_avail = base_avail.saturating_sub(booked.unheld(node));
        // A light node charges each job crate::light_node::charge (its known need, else job_memory_gb_max) and keeps its own
        // floor.
        let (need, floor) = match light {
            Some(p) => (crate::light_node::charge(p, crate::light_node::known_need(needs.mem_need, needs.mem_family).max(needs.mem_ask)), Some(p.memory_floor_bytes)),
            None => (needs.mem_need, crate::lent::memory_floor(&self.config, node)),
        };
        Some(MemOperands { slice_budget, base_avail, effective_avail, need, floor })
    }

    /// The jobs on `node` that count for the next RAM tmp by the memory they have shown (`crate::job_tmp::Shown`).
    pub(super) fn shown_memory(&self, snap: &StoreSnapshot, node: &NodeRecord, now: u64) -> crate::job_tmp::Shown {
        use crate::job_tmp::{Shown, KIND_PCT, MEASURED_RUNS, SHOWN_PCT, SHOWN_S};
        // fail-open-allow: a poisoned book knows no kind's peak; each job then counts its whole claim, as a young one does.
        let Ok(book) = self.scratch_book.lock() else { return Shown::default() };
        let hosts: Vec<&str> = snap.nodes.keys().map(String::as_str).collect();
        let mut shown = Shown { pct: SHOWN_PCT, ..Shown::default() };
        for j in self.live_job_ids(snap).iter(snap).filter(|j| j.assigned_host.as_deref() == Some(node.host.as_str())) {
            let kind = book.memory_peak_on(&Self::kind_key(j), &hosts);
            let ran_long = j.state == JobState::Running
                && j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a)).is_some_and(|a| a.started_ms > 0 && now.saturating_sub(a.started_ms) >= SHOWN_S * 1000);
            if ran_long {
                shown.peaks.insert(j.job_id.clone(), kind.map_or(0, |(_, peak)| peak));
            } else if let Some((_, peak)) = kind.filter(|&(runs, _)| runs >= MEASURED_RUNS) {
                shown.kinds.insert(j.job_id.clone(), (peak / 100).saturating_mul(KIND_PCT));
            }
        }
        shown
    }

    /// The hot-disk operands of `needs` (as `node` sees them, PlacementNeeds::on_host) on a node that reported its hot disk.
    pub(super) fn disk_operands(&self, store: &dyn FabStore, node: &NodeRecord, needs: &PlacementNeeds<'_>, is_reserve: bool, now: u64) -> DiskOperands {
        let disk_free = node.disk_total_bytes.saturating_sub(node.disk_used_bytes);
        let disk_mb = disk_free / compiler_use::MIB;
        let dp = self.disk_policy.lock().map(|g| g.clone()).unwrap_or_else(|_| self.config.disk_policy.clone());
        let (min_free_gb, expected_disk_gb) = crate::lent::disk_bars(node, self.config.node_min_free_gb, dp.expected_disk_gb);
        // The need of a kind nothing has measured is only the room it is given, and this node gives less.
        let scratch_need = if needs.meets_floor_on(&node.host) && expected_disk_gb < dp.expected_disk_gb { needs.scratch_need.min(expected_disk_gb.saturating_mul(crate::BYTES_PER_GIB)).max(needs.scratch_ask) } else { needs.scratch_need };
        let floor_mb = if needs.meets_floor_on(&node.host) { min_free_gb.saturating_add(expected_disk_gb).saturating_mul(1024) } else { 0 };
        let disk_keep = min_free_gb.saturating_mul(crate::BYTES_PER_GIB).saturating_add(dp.admission_reserve_bytes);
        let ask_mb = scratch_need.saturating_add(disk_keep).div_ceil(compiler_use::MIB);
        // The hot store's claims only: a room spilled onto the overflow volume is charged there (ScratchVolume), and the
        // overflow is judged after the hot verdict refuses (evaluate_node_with_needs, overflow_spill).
        let (live_disk_claims, reserve_disk_claims, disk_claimers) = self.disk_claims_summary(store, &node.host, needs.exclude_key, now, ScratchVolume::Hot);
        // Only work that does not take the reserve is held back by it (land_disk_reserve_on sizes it).
        let land_reserve = if is_reserve { LandDiskReserve::default() } else { self.land_disk_reserve_on(store.snapshot(), &node.host, node.disk_total_bytes, disk_keep) };
        let effective_disk_reserve = land_reserve.bytes.saturating_sub(reserve_disk_claims);
        let base_required = scratch_need.saturating_add(live_disk_claims).saturating_add(disk_keep);
        DiskOperands {
            disk_free, disk_mb, dp, min_free_gb, expected_disk_gb, floor_mb, disk_keep, ask_mb,
            live_disk_claims, reserve_disk_claims, disk_claimers, land_reserve, effective_disk_reserve,
            base_required, required: base_required.saturating_add(effective_disk_reserve),
        }
    }

    /// The cores a job of `least` to `most` would get on `node` were it let in now: the `free` ones (None: what the node's
    /// reading leaves idle past its reserve), and for work weighted above normal (`outweighs`) also what its CPUWeight wins
    /// from fab's jobs there; never under its least, which it starts with.
    pub(super) fn cores_there(&self, snap: &StoreSnapshot, node: &NodeRecord, exclude_key: &str, free: Option<u32>, (least, most): (u32, u32), outweighs: bool) -> u32 {
        let cpus = f64::from(node.total_cores.saturating_sub(Self::node_reserve_threads(node)));
        let mut cores = free.map_or_else(|| node.measured_idle_pct.map_or(0.0, |idle| cpus - (100.0 - idle) / 100.0 * f64::from(node.total_cores)), f64::from);
        if outweighs { cores += self.weighed(snap, node, exclude_key, least).map_or(0.0, |w| w.wins); }
        (cores.max(0.0) as u32).max(least).min(most).min(node.total_cores).max(1)
    }

    /// What a p0 job of `least` cores gets on `node` when it is full, by the CPUWeight each scope there is started with.
    /// A job without a fresh reading counts as using nothing, so less is won; None while no job there has one.
    pub(super) fn weighed(&self, snap: &StoreSnapshot, node: &NodeRecord, exclude_key: &str, least: u32) -> Option<Weighed> {
        let samples = self.cpu_samples.lock().ok()?;
        let policy = self.grant_policy(snap);
        let now = now_ms();
        let apart = fixed_booking::live_fixed_booking_cpus(snap, node, now);
        let cpus = f64::from(node.total_cores.saturating_sub(Self::node_reserve_threads(node)).saturating_sub(apart));
        let mine = self.cpu_share.weight(least, &CpuClaim::of_class("p0"));
        let (mut used, mut others, mut read, mut tightest) = (0.0, 0u64, false, f64::from(least) / mine as f64);
        for job in self.live_job_ids(snap).iter(snap).filter(|j| j.assigned_host.as_deref() == Some(node.host.as_str()) && j.job_id != exclude_key && !idle_cap::bound_to_fixed_booking(snap, &node.host, j)) {
            if let Some(rate) = samples.get(&job.job_id).filter(|s| self.read_lately(s, now)).and_then(|s| grant_release::latest_rate(s)) {
                used += rate.min(f64::from(job.allocated_cores));
                read = true;
            }
            let weight = self.cpu_share.weight(job.allocated_cores, &self.cpu_claim(snap, job, &policy));
            others += weight;
            if job.priority == "p0" || self.lands(job) { tightest = tightest.max(f64::from(job.min_cores.min(job.allocated_cores)) / weight as f64); }
        }
        let share = cpus * mine as f64 / (mine + others) as f64;
        read.then(|| Weighed { tightest, wins: (used - (cpus - share)).max(0.0), share, cpus, mine, others })
    }

    /// The CPUWeight credit node_loaded takes.
    pub(super) fn yielding_burst(&self, snap: &StoreSnapshot, node: &NodeRecord, needs: &PlacementNeeds<'_>, whole: bool, busy: Option<f64>, now: u64) -> BurstBack {
        busy.filter(|_| !needs.quiet && (!whole || self.cpu_share.weight_by_claim)).map_or(BurstBack::default(), |b| {
            self.burst_given_back(snap, &node.host, crate::probe::idle_window_covered_at_ms(node), b, needs.exclude_key, now)
        })
    }
}
