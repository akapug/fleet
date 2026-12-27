//! placement.keep_no_cores: a free core never stands beside waiting work that fits it. No core is kept for work that is not
//! there: no land reserve, no project floor, no room for a strict pin (a landing's own apart), no more for a start than the
//! lightest runs of its kind use, and running jobs' leasts turn nobody away. What a job is promised is a share: when its node
//! is full, the kernel gives each its part by CPUWeight, which follows its least (NodeRunner::cpu_weight). So nothing has to
//! be stopped or shrunk first when a landing comes: a wide p0 job starts beside the others where it ends soonest.
//!
//! Three kinds of job hold cores of their own as before: an exact ask, one that times itself (quiet, or a kind held whole),
//! and the run of a fixed booking (`fixed_booking`). Memory, disk, the stall bar and the age of a reading are judged as
//! before, and a start the reading does not show counts its whole grant: many starts on one reading never share one free core.
//!
//! Read from the live settings at every pass. Turned on, a loan of the land reserve or of a project floor is asked back of
//! nobody. Turned off, the reserves stand again at the next pass; a job begun meanwhile borrowed nothing, so none stops it.
use super::{admission_terms::Weighed, *};
use crate::reserves::{borrow_of, Kind, KEEP_NONE_KEY};

/// A p0 job that may use at least so many cores starts on a full node (`crowds`), one of them on a node.
const WIDE: u32 = 8;

impl JobEngine {
    pub(super) fn keeps_none(&self, snap: &StoreSnapshot) -> bool {
        self.live_setting(snap, KEEP_NONE_KEY).and_then(Value::as_bool).unwrap_or(false)
    }

    /// Whether `job` holds its cores whatever the setting: an exact ask, a quiet one, or a kind whose grant is held whole.
    pub(super) fn holds_cores(&self, snap: &StoreSnapshot, job: &JobRecord) -> bool {
        job.extra.get("cores_exact").is_some_and(|v| !v.is_null()) || crate::gate_calm::asks_quiet(&job.extra) || self.kind_needs(snap, job).cores == Cores::Whole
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
        let own = threads - f64::from(self.unbooked_capacity(snap, node, job, 0));
        let floor = if past_floor { self.idle_floor_pct(snap, &node.host) / 100.0 * threads } else { 0.0 };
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

    /// The loans on `job`'s record that still have an owner.
    pub(super) fn loans_of(&self, snap: &StoreSnapshot, job: &JobRecord) -> Option<(String, BTreeMap<Kind, u32>, bool)> {
        let (host, mut kinds, least) = borrow_of(&job.extra)?;
        if self.keeps_none(snap) { kinds.retain(|k, _| !matches!(k, Kind::Land | Kind::Project)); }
        (!kinds.is_empty()).then_some((host, kinds, least))
    }

    /// How a wide p0 job of `cores` (least, most) may start on `node`, which reads too busy for it: by what its CPUWeight wins
    /// there. None for an exact or quiet ask, beside another wide p0 or landing, beside a job that holds its cores, and on a
    /// node a game or an interactive user has: that owner lends a part, and nothing goes in there past it.
    pub(super) fn crowds(&self, snap: &StoreSnapshot, node: &NodeRecord, (least, most): (u32, u32), priority: &str, needs: &PlacementNeeds<'_>) -> Option<Weighed> {
        if priority != "p0" || most < WIDE || least >= most || needs.quiet || needs.kind.cores == Cores::Whole || !self.keeps_none(snap) || !self.cpu_share.weight_by_claim { return None; }
        if self.lends_part(snap, &node.host) { return None; }
        let taken = self.live_job_ids(snap).iter(snap).filter(|j| j.assigned_host.as_deref() == Some(node.host.as_str()) && j.job_id != needs.exclude_key && !idle_cap::bound_to_fixed_booking(snap, &node.host, j))
            .any(|j| self.holds_cores(snap, j) || j.max_cores >= WIDE && (j.priority == "p0" || self.lands(j)));
        if taken { None } else { self.weighed(snap, node, needs.exclude_key, least) }
    }

    /// Whether `node` has the memory `job` needs free now, beside what the jobs there still grow to.
    pub(super) fn memory_seats(&self, snap: &StoreSnapshot, node: &NodeRecord, job: &JobRecord, now: u64) -> bool {
        if node.memory_available_bytes == 0 { return true; }
        let booked: u64 = snap.bookings.holding(&node.host, now).filter(|b| !job_draws_booking(b, job)).filter_map(NodeBooking::booked_mem_gb).sum();
        let free = node.memory_available_bytes.saturating_sub(booked.saturating_mul(crate::BYTES_PER_GIB));
        // fail-open-allow: with the claims unread the pin's own admission refuses it; the hold only keeps cores for it.
        self.memory_claims_now(snap, node).is_ok_and(|c| c.check_memory_admission(&node.host, &job.job_id, Self::memory_need_of(job), free, None).is_ok())
    }
}
