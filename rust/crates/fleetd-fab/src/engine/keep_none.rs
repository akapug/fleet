//! A free core never stands beside waiting work that fits it. No core is kept for work that is not
//! there: no land reserve, no project floor, no room for a strict pin (a landing's own apart), no more for a start than the
//! lightest runs of its kind use, and running jobs' leasts turn nobody away. What a job is promised is a share: when its node
//! is full, the kernel gives each its part by CPUWeight, which follows its least (NodeRunner::cpu_weight). So nothing has to
//! be stopped or shrunk first when a landing comes: a wide p0 job starts beside the others where it ends soonest, and while
//! it waits it keeps no cores either (`wins_its_cores`; reserves::LAND_HOLD_MAX_S stays for a p0 that needs them free).
//!
//! Three kinds of job hold cores of their own as before: an exact ask, one that times itself (quiet, or a kind held whole),
//! and the run of a fixed booking (`fixed_booking`). Memory, disk, the stall bar and the age of a reading are judged as
//! before, and a start the reading does not show counts its whole grant: many starts on one reading never share one free core.
use super::{admission_terms::Weighed, *};

/// A p0 job that may use at least so many cores starts on a full node (`crowds`); beside another of its own project only
/// where that one needs fewer.
const WIDE: u32 = 8;

impl JobEngine {
    /// Whether `job` holds its cores: an exact ask, a quiet one, or a kind whose grant is held whole.
    pub(super) fn holds_cores(&self, snap: &StoreSnapshot, job: &JobRecord) -> bool {
        job.extra.get("cores_exact").is_some_and(|v| !v.is_null()) || crate::gate_calm::asks_quiet(&job.extra) || self.kind_needs(snap, job).cores == Cores::Whole
    }

    /// A pin, a wish as well, is judged on its node by its room alone and never let in there by weight: it keeps cores
    /// as before.
    pub(super) fn wins_its_cores(&self, snap: &StoreSnapshot, job: &JobRecord) -> bool {
        self.wide_p0(&job.priority, (job.min_cores, job.max_cores)) && !self.holds_cores(snap, job) && job.pin_host.is_none()
    }

    fn wide_p0(&self, priority: &str, (least, most): (u32, u32)) -> bool {
        priority == "p0" && most >= WIDE && least < most && self.cpu_share.weight_by_claim
    }

    /// Whether `host` lends fab a part only, its owner a game or an interactive user: every least there still counts.
    pub(super) fn lends_part(&self, snap: &StoreSnapshot, host: &str) -> bool {
        let reserves = self.reserves_policy(snap);
        snap.nodes.get(host).is_some_and(|n| crate::light_node::profile(n).is_some()) || crate::node_drain::holds_on(snap, host, now_ms()).any(|h| reserves.is_game_hold(h))
    }

    /// Whether the ends of fab's own jobs on `node` would leave `job` its `least` cores: all but what work outside fab
    /// uses, others' bookings and wants, and what admission leaves idle (`past_floor`). A job with no fresh reading gives
    /// back its grant. False where fab has a part only: what its owner uses is no end of ours.
    pub(super) fn ends_seat(&self, snap: &StoreSnapshot, node: &NodeRecord, job: &JobRecord, least: u32, past_floor: bool, now: u64) -> bool {
        if self.lends_part(snap, &node.host) { return false; }
        let threads = f64::from(node.total_cores);
        let own = threads - f64::from(self.unbooked_capacity(snap, node));
        let floor = if past_floor { self.idle_floor_pct(snap) / 100.0 * threads } else { 0.0 };
        let outside = Self::idle_net_of_ended(snap, node).filter(|_| self.admit_by_measured(snap)).map_or(0.0, |idle| {
            let Ok(samples) = self.cpu_samples.lock() else { return threads };
            let at = crate::probe::idle_window_covered_at_ms(node);
            let ours: f64 = self.live_job_ids(snap).iter(snap).filter(|j| j.assigned_host.as_deref() == Some(node.host.as_str()) && at.is_none_or(|at| !Self::uncovered_start(snap, j, at)))
                .map(|j| samples.get(&j.job_id).filter(|s| self.read_lately(s, now)).and_then(|s| grant_release::window_rate(grant_release::node_readings(s))).unwrap_or(f64::from(j.allocated_cores))).sum();
            (100.0 - idle) / 100.0 * threads - ours
        });
        let booked: u64 = snap.bookings.holding(&node.host, now).filter(|b| !job_draws_booking(b, job)).filter_map(NodeBooking::booked_cores).sum();
        let others = outside.max(booked as f64 + f64::from(self.wanted_cores(&node.host, now)));
        let more = if past_floor { self.live_or(snap, OVERCOMMIT_MAX, self.config.admit_overcommit_max).max(1.0) } else { 1.0 };
        (threads - own.max(floor) - others) * more + 1e-9 >= f64::from(least)
    }

    /// Whether `job` is a landing's own work.
    pub(super) fn lands(&self, job: &JobRecord) -> bool { job.land_priority || self.job_class(job) != "bulk" }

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

    /// Claim capacity after the inventory and scheduler reserves, before bookings and running jobs.
    pub(super) fn unbooked_capacity(&self, snap: &StoreSnapshot, node: &NodeRecord) -> u32 {
        node.total_cores.saturating_sub(self.own_threads_held(snap, node, &self.reserves_policy(snap)))
    }

    /// How a wide p0 job of `cores` (least, most) may start on `node`, which reads too busy for it: on what stands idle there,
    /// or on its CPUWeight's part of the cores fab's jobs have there, whichever is more, whatever the reading does not show yet
    /// and admission leaves idle. None where its part, or then that of a p0 job or landing already there, is under that job's
    /// least (the kernel's weights end at 10,000, a least of 10 cores), for an exact or quiet ask, beside a job of its own project as wide and urgent (two parts of one landing), beside a
    /// job that holds its cores, and on a node a game or an interactive user has: that owner lends a part, and nothing goes in
    /// there past it.
    pub(super) fn crowds(&self, snap: &StoreSnapshot, node: &NodeRecord, (least, most): (u32, u32), priority: &str, needs: &PlacementNeeds<'_>) -> Option<Weighed> {
        if !self.wide_p0(priority, (least, most)) || needs.quiet || needs.kind.cores == Cores::Whole { return None; }
        if self.lends_part(snap, &node.host) { return None; }
        let taken = self.live_job_ids(snap).iter(snap).filter(|j| j.assigned_host.as_deref() == Some(node.host.as_str()) && j.job_id != needs.exclude_key && !idle_cap::bound_to_fixed_booking(snap, &node.host, j))
            .any(|j| self.holds_cores(snap, j) || j.min_cores >= WIDE && (j.priority == "p0" || self.lands(j)) && needs.finish.is_none_or(|f| f.project == j.project));
        if taken { return None; }
        let w = self.weighed(snap, node, needs.exclude_key, least)?;
        let threads = f64::from(node.total_cores);
        let busy = (100.0 - Self::idle_net_of_ended(snap, node)?) / 100.0 * threads;
        let at = crate::probe::idle_window_covered_at_ms(node);
        let starting = self.uncovered_cores(snap, &node.host, at, needs.exclude_key) + self.ramping_on(snap, &node.host, at, needs.exclude_key).iter().map(|r| r.cores).sum::<f64>();
        let ours = (w.cpus - (busy - self.fab_busy_on_host(snap, &node.host, at, |_| false)).max(0.0)).max(0.0);
        let weights = (w.mine + w.others) as f64;
        if ours + 1e-9 < w.tightest * weights { return None; }
        let part = ours * w.mine as f64 / weights;
        let share = part.max(w.cpus - busy - starting);
        let wins = share + self.idle_floor_pct(snap) / 100.0 * threads + busy + starting - w.cpus;
        Some(Weighed { share, wins: wins.max(0.0), ..w })
    }

    /// Whether `node` has the memory `job` needs free now, beside what the jobs there still grow to.
    pub(super) fn memory_seats(&self, snap: &StoreSnapshot, node: &NodeRecord, job: &JobRecord, now: u64) -> bool {
        if node.memory_available_bytes == 0 { return true; }
        let free = node.memory_available_bytes
            .saturating_sub(Self::booked_memory(snap, node, snap.bookings.holding(&node.host, now).filter(|b| !job_draws_booking(b, job)), true).unheld(node));
        // fail-open-allow: with the claims unread the pin's own admission refuses it; the hold only keeps cores for it.
        self.memory_claims_now(snap, node).is_ok_and(|c| c.check_memory_admission(&node.host, &job.job_id, Self::memory_need_of(job), free, None).is_ok())
    }
}
