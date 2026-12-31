
use super::{booking_notice, JobEngine, SubmitRequest, LOCAL_MAX_CORES};
use crate::grant_release::GrantReleasePolicy;
use crate::probe::SensorPaths;
use crate::requirements::{self, Evidence};
use crate::store::{JobRecord, NodeHold, NodeRecord, NodeStatus, StoreSnapshot};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;

/// Job extra key recording the one-line slower note when an unasked minimum was clamped.
pub(super) const SMALL_BOX_CORES_NOTE_KEY: &str = "small_box_cores_note";

/// Job extra key: what a job that named no cores was told of `local_bound`.
pub(super) const LOCAL_BOUND_NOTE_KEY: &str = "local_max_cores_note";

/// What a pin to this computer may ask while other boxes take jobs (`JobEngine::local_bound`).
pub(super) struct LocalBound { host: String, pub(super) cores: u32 }

impl LocalBound {
    fn of(cores: u32) -> String { format!("{cores} {}", if cores == 1 { "core" } else { "cores" }) }

    fn way_on(&self) -> String {
        format!("To use more, run it on a box: leave out --host {}. If it needs a service (a model server, a database), start that inside the job: --input PATH brings its files, and the job reaches it at 127.0.0.1. The setting {LOCAL_MAX_CORES} widens this (0: no bound)", self.host)
    }

    pub(super) fn note(&self) -> String {
        format!("this job names no cores and gets at most {}: {} is the computer the agents run on, and this fab has other boxes. {}", Self::of(self.cores), self.host, self.way_on())
    }

    fn refusal(&self, asked: u32) -> String {
        format!("a job pinned to {} gets at most {}, and this one asks {asked}: {0} is the computer the agents run on, and this fab has other boxes. {}", self.host, Self::of(self.cores), self.way_on())
    }
}

pub(super) fn small_box_note(extra: &BTreeMap<String, Value>) -> Option<String> {
    extra
        .get(SMALL_BOX_CORES_NOTE_KEY)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The local host's real usable core count: `cpuset.cpus.effective` under `local_cgroup_root` when
/// readable, else `isolation::effective_cpus()`, else `std::thread::available_parallelism()`, at
/// least 1. Never inflated past what `LocalProcessExecutor::effective_cpu_set` can actually reserve.
pub(crate) fn local_host_cores(local_cgroup_root: Option<&Path>) -> u32 {
    if let Some(cg_root) = local_cgroup_root
        .filter(|p| fleetd_infra::isolation::is_cgroup2_dir(p).unwrap_or(false))
    {
        let eff_path = cg_root.join("cpuset.cpus.effective");
        if let Ok(bytes) = fleetd_infra::fs::read_regular(&eff_path) {
            if let Ok(raw) = String::from_utf8(bytes) {
                if let Ok(cpus) = fleetd_infra::isolation::parse_cpu_list(&raw) {
                    if !cpus.is_empty() {
                        return u32::try_from(cpus.len()).unwrap_or(u32::MAX);
                    }
                }
            }
        }
    }
    if let Ok(cpus) = fleetd_infra::isolation::effective_cpus() {
        if !cpus.is_empty() {
            return u32::try_from(cpus.len()).unwrap_or(u32::MAX);
        }
    }
    std::thread::available_parallelism()
        .map(|n| u32::try_from(n.get()).unwrap_or(u32::MAX))
        .unwrap_or(1)
        .max(1)
}

impl JobEngine {
    /// The word that stands for this computer (crate::this_computer), when `node` is it.
    pub(super) fn chosen(&self, snap: &StoreSnapshot, node: &NodeRecord) -> Option<crate::this_computer::Choice> {
        let value = self.live_setting(snap, crate::this_computer::SETTING).filter(|_| self.local_for_bound(node))?;
        crate::this_computer::parse(value).ok().flatten()
    }

    /// `node` with the threads its jobs may have: on this computer no more than the word that stands gives them.
    pub(super) fn as_shared<'a>(&self, snap: &StoreSnapshot, node: &'a NodeRecord) -> Cow<'a, NodeRecord> {
        match self.chosen(snap, node).and_then(|c| c.jobs) {
            Some(j) if node.total_cores == 0 || node.total_cores > j.threads => Cow::Owned(NodeRecord { total_cores: j.threads, ..node.clone() }),
            _ => Cow::Borrowed(node),
        }
    }

    /// Why this computer starts no job now, by the word that stands for it; None on every other one.
    pub(super) fn kept_for_agents(&self, snap: &StoreSnapshot, node: &NodeRecord, needs: &super::PlacementNeeds<'_>) -> Option<String> {
        let c = self.chosen(snap, node)?;
        let Some(j) = &c.jobs else { return crate::this_computer::takes_none(&c, needs.finish.map_or("", |f| f.project), false) };
        let live: Vec<String> = self.live_job_ids(snap).iter(snap)
            .filter(|l| l.assigned_host.as_deref() == Some(node.host.as_str()) && l.job_id != needs.exclude_key).map(|l| l.job_id.clone()).collect();
        crate::this_computer::waits(j, &live, needs.mem_need.max(needs.mem_ask), crate::this_computer::free_now())
    }

    // A registered row without an executor can still be this computer: LocalProcessExecutor handles its configured host.
    fn local_for_bound(&self, node: &NodeRecord) -> bool {
        Self::node_is_local_cfg(&self.config, node)
            || (node.executor.is_none() && self.config.local_executor_host.as_deref() == Some(node.host.as_str()))
    }

    /// The bound of a submit that names this computer itself (its host, or a local-process executor) while another box
    /// can take jobs; None where nothing is bounded: no such pin, no other box, a fab whose own default is this
    /// computer, or LOCAL_MAX_CORES 0.
    pub(super) fn local_bound(&self, snap: &StoreSnapshot, req: &SubmitRequest) -> Option<LocalBound> {
        let host = req.pin_host.as_deref().filter(|h| match snap.nodes.get(*h) {
            Some(n) => self.local_for_bound(n),
            None => *h == "local",
        }).or_else(|| req.extra.get("executor").and_then(Value::as_str).filter(|e| Self::is_executor_local_cfg(&self.config, e)))?;
        if crate::daemon::default_executor_is_local(&self.config)
            || Self::configured_default_executor(&self.config).is_some_and(|e| Self::is_executor_local_cfg(&self.config, e)) { return None; }
        let cores = match self.live_setting(snap, LOCAL_MAX_CORES).and_then(Value::as_u64) {
            Some(0) => return None,
            Some(n) => u32::try_from(n).unwrap_or(u32::MAX),
            None => crate::DEFAULT_LOCAL_MAX_CORES,
        };
        self.another_box(snap).then(|| LocalBound { host: host.to_owned(), cores })
    }

    /// Whether a box other than this computer can take jobs: up, placed on by itself, and neither a light node nor a
    /// visited computer. A hold or a booking ends, so it takes no box away.
    fn another_box(&self, snap: &StoreSnapshot) -> bool {
        let visits = crate::visit::rows(&self.config).0;
        snap.nodes.values().any(|n| !self.local_for_bound(n)
            && self.config.effective_scheduler_host() != Some(n.host.as_str())
            && n.status == NodeStatus::Online && !crate::probe::unreachable(n)
            && Self::node_auto_place(n) && self.executor.handles_node(n)
            && crate::light_node::profile(n).is_none() && !crate::visit::visited(&visits, n))
    }

    /// Why a submit that names more cores than its `local_bound` is refused, or None.
    pub(super) fn over_local_bound(&self, snap: &StoreSnapshot, req: &SubmitRequest) -> Option<(String, Value)> {
        let asked = req.min_cores.max(req.max_cores)?;
        let bound = self.local_bound(snap, req).filter(|b| asked > b.cores)?;
        Some((bound.refusal(asked), json!({ "reason": "local_max_cores", "host": bound.host, "max_cores": bound.cores, "asked": asked, "setting": LOCAL_MAX_CORES })))
    }

    /// Largest `total_cores` among candidate boxes of this installation for `req` (ignoring live
    /// load, claims, and holds so a box that is only busy now changes nothing). Returns `None` if
    /// no candidate box exists or any candidate has unknown core count (`total_cores == 0`).
    pub(super) fn installation_max_cores(&self, snap: &StoreSnapshot, req: &SubmitRequest) -> Option<u32> {
        let executor = req.extra.get("executor").and_then(Value::as_str);
        let local_fallback = (snap.nodes.is_empty()
            && self.allows_local_fallback(executor)
            && req.pin_host.is_none())
        .then(|| self.synthetic_local_node());
        let mut largest = 0u32;
        let mut saw_any = false;
        for node in snap.nodes.values().chain(local_fallback.iter()) {
            let matched = req.pin_host.as_deref() == Some(node.host.as_str())
                || (Self::node_auto_place(node) && Self::node_matches_executor(&self.config, node, executor));
            if !matched {
                continue;
            }
            if self.chosen(snap, node).is_some_and(|c| c.jobs.is_none()) {
                continue;
            }
            saw_any = true;
            let node = self.as_shared(snap, node);
            if node.total_cores == 0 {
                return None;
            }
            largest = largest.max(node.total_cores);
        }
        (saw_any && largest > 0).then_some(largest)
    }

    /// True when this installation has only local-process execution (no remote executor configured),
    /// so no larger remote node can join later to satisfy an impossible named core minimum.
    pub(super) fn is_local_only_installation(&self, snap: &StoreSnapshot, req: &SubmitRequest) -> bool {
        if Self::has_non_local_executor_cfg(&self.config) {
            return false;
        }
        let executor = req.extra.get("executor").and_then(Value::as_str);
        if snap.nodes.is_empty() {
            return self.allows_local_fallback(executor)
                && req.pin_host.is_none()
                && crate::daemon::default_executor_is_local(&self.config);
        }
        let mut saw_any = false;
        for node in snap.nodes.values() {
            let matched = req.pin_host.as_deref() == Some(node.host.as_str())
                || (Self::node_auto_place(node) && Self::node_matches_executor(&self.config, node, executor));
            if !matched {
                continue;
            }
            saw_any = true;
            if !self.is_local_process_node(node) {
                return false;
            }
        }
        saw_any
    }

    /// Why a strict pin's node (or a local-only installation) could never start this ask, by thread count alone, or None.
    pub(super) fn unplaceable_cores(
        &self,
        snap: &StoreSnapshot,
        req: &SubmitRequest,
        min_cores: u32,
        max_cores: u32,
        strict: bool,
    ) -> Option<(String, Value)> {
        if !self.config.refuse_unplaceable {
            return None;
        }
        if let Some(node) = req
            .pin_host
            .as_deref()
            .filter(|_| strict)
            .and_then(|h| snap.nodes.get(h))
            .filter(|n| !self.chosen(snap, n).is_some_and(|c| c.jobs.is_none()))
        {
            let node = &*self.as_shared(snap, node);
            if Self::too_small(node, min_cores) {
                let (host, threads) = (node.host.as_str(), node.total_cores);
                let words = format!("{host} has {threads} threads, under this job's least {min_cores} cores (ask {min_cores}:{max_cores}): a strict pin to it can never start. Ask at most {threads} cores (--cores N, or MIN:MAX with MIN at most {threads}) or pin another node");
                return Some((words, json!({ "host": host, "total_cores": threads, "min_cores": min_cores, "max_cores": max_cores })));
            }
        }
        if self.is_local_only_installation(snap, req) {
            if let Some(threads) = self.installation_max_cores(snap, req).filter(|&c| c < min_cores) {
                let words = format!("local has {threads} threads, under this job's least {min_cores} cores (ask {min_cores}:{max_cores}): this machine can never start it. Ask at most {threads} cores (--cores N, or MIN:MAX with MIN at most {threads})");
                return Some((words, json!({ "host": "local", "total_cores": threads, "min_cores": min_cores, "max_cores": max_cores })));
            }
        }
        None
    }

    /// Resolve `(min_cores, max_cores)` for a submit/preview, clamping an unasked minimum down to
    /// the largest box of the installation when no box has that many cores in all. A named
    /// `--cores` from a person is never clamped, and a larger box that is only busy now changes nothing.
    pub(super) fn effective_submit_core_bounds(
        &self,
        snap: &StoreSnapshot,
        policy: &GrantReleasePolicy,
        req: &SubmitRequest,
        unasked: Option<u32>,
    ) -> (u32, u32, Option<String>) {
        let (mut min_cores, mut max_cores) = self.submit_core_bounds(policy, req, unasked);
        // A minimum alone still inherits a maximum. An exact job takes that maximum as its minimum too.
        // over_local_bound checks the original request, so a stated ask above the bound is still refused.
        if let Some(local) = req.max_cores.is_none().then(|| self.local_bound(snap, req)).flatten() {
            max_cores = max_cores.min(local.cores);
            min_cores = min_cores.min(local.cores);
        }
        let mut note = None;
        if req.min_cores.is_none() && req.max_cores.is_none() {
            if let Some(largest) = self.installation_max_cores(snap, req).filter(|&c| c < min_cores) {
                let wanted = min_cores;
                min_cores = largest;
                note = Some(format!("runs on {largest} of {wanted} cores, slower"));
            }
        }
        (min_cores, max_cores, note)
    }

    /// Plain-English description of a live node hold naming its holder, end wall-clock time (`booking_notice::said`),
    /// and reason so a strictly pinned job that waits on a held box tells the caller until when it is held.
    pub(super) fn format_hold_until(hold: &NodeHold) -> String {
        let who = if hold.holder.is_empty() { String::new() } else { format!(" by {}", hold.holder) };
        let until = match hold.expires_ms {
            Some(exp) if exp / 1000 < crate::node_drain::NO_END_S => format!("until {}", booking_notice::said(exp / 1000)),
            _ => "with no end set".to_owned(),
        };
        let why = hold.reason.trim();
        if why.is_empty() {
            format!("held{who} {until}")
        } else {
            format!("held{who} {until} ({why})")
        }
    }

    /// Overflow volume total bytes for static feasibility checks (`WORK_DISK_KEY`), when probed.
    fn node_overflow_total(n: &NodeRecord) -> Option<u64> {
        let w = n.extra.get(crate::probe::WORK_DISK_KEY)?;
        w.get("size_bytes").or_else(|| w.get("avail_bytes")).and_then(Value::as_u64).filter(|&b| b > 0)
    }

    /// Whether a volume of `n` could hold `ask`. Judge scratch only after a probe has answered with a measured
    /// hot-disk total (`probe::SLOT_NOW_KEY` present and not `DISK_UNREAD_KEY`): after a `fabd` restart before
    /// the first probe, `disk_total_bytes` is only the inventory's old `disk_free_gb` (`daemon.rs:1635, 1722`),
    /// and unknown is never "no". Likewise, a hot store in memory stands beside an overflow volume whose reading
    /// one probe answer may lack (`probe.rs` drops it then): unread is no evidence that it is too small.
    fn scratch_may_fit(n: &NodeRecord, ask: u64) -> bool {
        if ask == 0 {
            return true;
        }
        let probed_hot = n.disk_total_bytes > 0
            && n.extra.contains_key(crate::probe::SLOT_NOW_KEY)
            && !n.extra.get(crate::probe::DISK_UNREAD_KEY).and_then(Value::as_bool).unwrap_or(false);
        if !probed_hot {
            return true;
        }
        ask <= n.disk_total_bytes
            || Self::node_overflow_total(n).map_or_else(|| crate::node_gc::memory_backed(n), |ov| ask <= ov)
    }

    /// Whether `n` can statically ever take a job by host selection, auto-place, and executor wiring
    /// (ignoring transient availability such as holds, bookings, load, or offline/down status).
    /// `require_wired` checks `self.executor.handles_node(n)` (true for `preview_placement`, false for
    /// `unplaceable_submit` so runtime-unwired executor checks still surface `no_executor_for_host` / `QueueBlocked`).
    fn node_static_eligible(
        &self,
        n: &NodeRecord,
        pin: Option<&str>,
        excluded: &[String],
        hard: bool,
        req_exec: Option<&str>,
        require_wired: bool,
    ) -> bool {
        !excluded.contains(&n.host)
            && pin.is_none_or(|p| !hard || p == n.host)
            && (pin == Some(n.host.as_str()) || Self::node_auto_place(n))
            && ((pin == Some(n.host.as_str()) && req_exec.is_none())
                || Self::node_matches_executor(&self.config, n, req_exec))
            && (!require_wired || self.executor.handles_node(n))
    }

    /// Whether `n` can statically ever satisfy the cores, RAM, scratch, and requirements ceilings
    /// (shared predicate for both `preview_placement` and `submit_job_with_gate_auth`).
    #[allow(clippy::too_many_arguments)]
    fn node_static_fits(
        &self,
        n: &NodeRecord,
        pin: Option<&str>,
        excluded: &[String],
        min_cores: u32,
        mem_need: u64,
        scratch_ask: u64,
        requires: &[String],
        hard: bool,
        req_exec: Option<&str>,
        require_wired: bool,
    ) -> bool {
        self.node_static_eligible(n, pin, excluded, hard, req_exec, require_wired)
            && (n.total_cores == 0 || n.total_cores >= min_cores)
            && (n.memory_total_bytes == 0 || mem_need <= n.memory_total_bytes)
            && Self::scratch_may_fit(n, scratch_ask)
            && requires.iter().all(|r| requirements::evidence(n, r) != Evidence::Unsupported)
    }

    /// Share alarm candidates: preview's static ceilings and wiring, not free cores, live bookings or holds.
    fn share_options<'a>(&'a self, snap: &'a StoreSnapshot, job: &'a JobRecord) -> impl Iterator<Item = &'a NodeRecord> {
        let exec = job.extra.get("executor").and_then(Value::as_str);
        let requires = requirements::recorded(&job.extra);
        let memory = Self::memory_need_of(job);
        let below_floor = self.floor_kept_off(snap, job);
        snap.nodes.values().filter(move |n| {
            !below_floor.contains(&n.host) && self.node_static_fits(
                n, job.pin_host.as_deref(), &job.exclude_hosts, job.min_cores, memory, job.scratch_bytes, &requires, false, exec, true,
            )
        })
    }

    /// Only a choice of hosts can age a share alarm. The caller already rules out binding pins.
    pub(crate) fn has_share_options(&self, snap: &StoreSnapshot, job: &JobRecord) -> bool {
        self.share_options(snap, job).nth(1).is_some()
    }

    /// For both drain and wait attribution, a light host that never takes the job is not an alternative.
    pub(super) fn exclusion_options<'a>(&'a self, snap: &'a StoreSnapshot, job: &'a JobRecord) -> impl Iterator<Item = &'a NodeRecord> {
        let needs = std::cell::LazyCell::new(|| super::PlacementNeeds {
            kind: self.kind_needs(snap, job), job_kind: job.extra.get("kind").and_then(Value::as_str),
            ..super::PlacementNeeds::from_scratch(0, false)
        });
        self.share_options(snap, job).filter(move |n| crate::light_node::profile(n).is_none()
            || !Self::light_never(n, &needs, job.max_cores, Self::effective_land_priority(job), &job.priority))
    }

    /// The one host a waiting job is bound to, by a hard pin or by exclusions that leave no other: the one a drain holds.
    pub(super) fn drain_host<'a>(&'a self, snap: &'a StoreSnapshot, job: &'a JobRecord) -> Option<&'a str> {
        if let Some(pin) = job.pin_host.as_deref().filter(|_| self.pin_hard(job.strict, &job.extra)) {
            return Some(pin);
        }
        // Placement stops at pinned_host_excluded even for a wish. It cannot use another box.
        if job.exclude_hosts.is_empty() || job.pin_host.as_ref().is_some_and(|h| job.exclude_hosts.contains(h)) { return None; }
        let mut choices = self.exclusion_options(snap, job);
        let only = choices.next()?;
        choices.next().is_none().then_some(only.host.as_str())
    }

    /// Shared `any_possible` predicate: true when at least one configured (or synthetic local) node
    /// can statically satisfy `req` regardless of current load, holds, or offline/down status.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn any_possible_node(
        &self,
        snap: &StoreSnapshot,
        req: &SubmitRequest,
        min_cores: u32,
        mem_need: u64,
        scratch_ask: u64,
        requires: &[String],
        hard: bool,
        req_exec: Option<&str>,
    ) -> bool {
        let local = (snap.nodes.is_empty() && self.allows_local_fallback(req_exec) && req.pin_host.is_none())
            .then(|| self.synthetic_local_node());
        snap.nodes
            .values()
            .chain(local.iter())
            .any(|n| self.node_static_fits(n, req.pin_host.as_deref(), &req.exclude_hosts, min_cores, mem_need, scratch_ask, requires, hard, req_exec, true))
    }

    /// Submit-time static unsatisfiability check built on the same `any_possible` rules as `preview_placement`.
    /// Returns `Some((words, details))` when no node can ever start `req` (missing/excluded/mismatched pin,
    /// empty eligible set, or cores/memory/scratch ceilings exceeding every eligible node). A strict pin to a
    /// known held or down/offline box is NOT refused here: it queues and reports when the hold ends.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn unplaceable_submit(
        &self,
        snap: &StoreSnapshot,
        req: &SubmitRequest,
        min_cores: u32,
        max_cores: u32,
        mem_need: u64,
        scratch_ask: u64,
        requires: &[String],
        hard: bool,
    ) -> Option<(String, Value)> {
        if !self.config.refuse_unplaceable {
            return None;
        }
        let req_exec = req.extra.get("executor").and_then(Value::as_str).filter(|s| !s.is_empty());
        // A wish for a node that is only full waits its patience and moves; a name no node has can never come, so waiting
        // for it is for nothing, and a typo ran elsewhere after that wait. Before the first node is known, nothing is refused.
        if let Some(host) = req.pin_host.as_deref().filter(|h| !snap.nodes.is_empty() && !snap.nodes.contains_key(*h) && !(hard && req.exclude_hosts.iter().any(|x| x == h))) {
            let mut known: Vec<&str> = snap.nodes.keys().map(String::as_str).collect();
            known.sort_unstable();
            let listed = known.join(", ");
            let words = format!(
                "pinned_host_not_found: host '{host}' is not in fabd's node inventory (known: {listed}); pin a known node or drop --node"
            );
            return Some((words, json!({ "reason": "pinned_host_not_found", "host": host, "known": known })));
        }
        // An exclusion never yields, so a wish for that node waits for ever as a hard pin does.
        if let Some(host) = req.pin_host.as_deref().filter(|host| req.exclude_hosts.iter().any(|h| h == host)) {
            let words = format!(
                "pinned_host_excluded: host '{host}' is both pinned and in exclude_hosts (--exclude-host, FAB_EXCLUDE_HOSTS); drop it from exclude_hosts or pin another node"
            );
            return Some((words, json!({ "reason": "pinned_host_excluded", "host": host })));
        }
        if let Some(host) = req.pin_host.as_deref().filter(|_| hard) {
            if let Some(node) = snap.nodes.get(host) {
                if let Some(exec_id) = req_exec {
                    if !Self::node_matches_executor(&self.config, node, Some(exec_id)) {
                        if let Some(os) = crate::visit::rows(&self.config).0.get(host).map(|v| v.os()) {
                            let words = format!("no node offers os={os}; the computer {host} is registered but refused: {}", crate::visit::another_kind(host));
                            return Some((words, json!({ "reason": "visit_refused", "host": host })));
                        }
                        let words = format!(
                            "pinned_host_executor_mismatch: host '{host}' does not belong to executor '{exec_id}'"
                        );
                        return Some((words, json!({ "reason": "pinned_host_executor_mismatch", "host": host, "executor": exec_id })));
                    }
                }
            }
        }
        // Boot-time empty inventory or a remote executor with zero registered nodes yet (e.g. only a migrated local
        // row while default_executor is fab-nodes): let jobs queue until nodes register instead of refusing.
        let has_matching_pool = snap.nodes.values().any(|n| {
            (req.pin_host.as_deref() == Some(n.host.as_str()) || Self::node_auto_place(n))
                && ((req.pin_host.as_deref() == Some(n.host.as_str()) && req_exec.is_none())
                    || Self::node_matches_executor(&self.config, n, req_exec))
        });
        if !has_matching_pool {
            return None;
        }
        let eligible: Vec<&NodeRecord> = snap
            .nodes
            .values()
            .filter(|n| self.node_static_eligible(n, req.pin_host.as_deref(), &req.exclude_hosts, hard, req_exec, false))
            .collect();
        if eligible.is_empty() {
            let excluded = if req.exclude_hosts.is_empty() {
                String::new()
            } else {
                format!(" (exclude_hosts: {})", req.exclude_hosts.join(", "))
            };
            let words = format!(
                "no_eligible_nodes: no configured node can take this job{excluded}; drop an --exclude-host or adjust executor"
            );
            return Some((words, json!({ "reason": "no_eligible_nodes", "exclude_hosts": req.exclude_hosts })));
        }
        // This computer's own record states no memory, so a wall around it (a container) is read here, as it stands now.
        // Only what was asked for: a job that names no memory carries a guess (its kind's memory_gb), and runs.
        let asked = Self::extract_u64_extra(&req.extra, "memory_bytes", "memory_bytes").unwrap_or(0);
        // What the word for this computer (crate::this_computer) never lets start here is refused at once, unless another may take it.
        let never_here = |n: &NodeRecord| self.chosen(snap, n).and_then(|c| match &c.jobs {
            Some(j) => crate::this_computer::too_big(j, asked, &req.project),
            None => crate::this_computer::takes_none(&c, &req.project, hard && req.pin_host.is_some()),
        });
        if let Some(words) = eligible.iter().find_map(|n| never_here(n)) {
            if eligible.iter().all(|n| never_here(n).is_some() || (asked > 0 && n.memory_total_bytes > 0 && asked > n.memory_total_bytes)) {
                return Some((words, json!({ "reason": "this_computer", "setting": crate::this_computer::SETTING, "memory_need_bytes": asked })));
            }
        }
        let shared: Vec<Cow<'_, NodeRecord>> = eligible.iter().filter(|n| never_here(n).is_none()).map(|n| self.as_shared(snap, n)).collect();
        let eligible: Vec<&NodeRecord> = shared.iter().map(|n| &**n).collect();
        if asked > 0 {
            let here = |n: &NodeRecord| n.host == "local" || n.executor.as_deref() == Some("local");
            if let Some(left) = super::box_memory::wall(&SensorPaths::default()).map(|w| w.left).filter(|&left| asked > left) {
                if eligible.iter().all(|n| here(n) || (n.memory_total_bytes > 0 && asked > n.memory_total_bytes)) {
                    let words = super::box_memory::too_big(asked, left, &req.project);
                    return Some((words, json!({ "reason": "memory_bytes", "memory_need_bytes": asked, "max_node_memory_bytes": left })));
                }
            }
        }
        if eligible.iter().any(|n| self.node_static_fits(n, req.pin_host.as_deref(), &req.exclude_hosts, min_cores, mem_need, scratch_ask, requires, hard, req_exec, false)) {
            return None;
        }
        if !eligible.iter().any(|n| n.total_cores == 0 || n.total_cores >= min_cores) {
            let widest = eligible.iter().map(|n| n.total_cores).max().unwrap_or(0);
            let mut known: Vec<&NodeRecord> = eligible.to_vec();
            known.sort_unstable_by(|a, b| a.host.cmp(&b.host));
            let each = known
                .iter()
                .map(|n| format!("{} has {} threads", n.host, n.total_cores))
                .collect::<Vec<_>>()
                .join(", ");
            let words = format!(
                "no box has {min_cores} threads (ask {min_cores}:{max_cores}; {each}, largest has {widest}): this job can never start. Ask at most {widest} cores (--cores N, or MIN:MAX with MIN at most {widest})"
            );
            return Some((words, json!({ "reason": "insufficient_cores", "max_node_cores": widest, "min_cores": min_cores, "max_cores": max_cores, "boxes": known.iter().map(|n| (n.host.as_str(), n.total_cores)).collect::<Vec<_>>() })));
        }
        if mem_need > 0 && !eligible.iter().any(|n| n.memory_total_bytes == 0 || mem_need <= n.memory_total_bytes) {
            let max_mem = eligible.iter().map(|n| n.memory_total_bytes).max().unwrap_or(0);
            let need_gib = mem_need.div_ceil(crate::BYTES_PER_GIB);
            let max_gib = max_mem / crate::BYTES_PER_GIB;
            let words = format!(
                "memory_bytes unsatisfiable: job needs {need_gib} GiB RAM, above every eligible node's total RAM (largest eligible node has {max_gib} GiB); lower --memory-gb or widen eligible nodes"
            );
            return Some((words, json!({ "reason": "memory_bytes", "memory_need_bytes": mem_need, "max_node_memory_bytes": max_mem })));
        }
        if scratch_ask > 0
            && !eligible.iter().any(|n| Self::scratch_may_fit(n, scratch_ask))
        {
            let max_disk = eligible
                .iter()
                .map(|n| n.disk_total_bytes.max(Self::node_overflow_total(n).unwrap_or(0)))
                .max()
                .unwrap_or(0);
            let ask_gib = scratch_ask.div_ceil(crate::BYTES_PER_GIB);
            let max_gib = max_disk / crate::BYTES_PER_GIB;
            let words = format!(
                "scratch_bytes unsatisfiable: job asks for {ask_gib} GiB scratch, above every eligible node's total disk (largest eligible node has {max_gib} GiB); lower --scratch-gb or widen eligible nodes"
            );
            return Some((words, json!({ "reason": "scratch_bytes", "scratch_ask_bytes": scratch_ask, "max_node_disk_bytes": max_disk })));
        }
        let words = format!(
            "no single eligible node satisfies all of this job's static resource and requirement ceilings together (cores {min_cores}:{max_cores}); relax one constraint"
        );
        Some((words, json!({ "reason": "no_eligible_nodes", "min_cores": min_cores, "max_cores": max_cores, "memory_need_bytes": mem_need, "scratch_ask_bytes": scratch_ask })))
    }

    /// One warning line for a queued strict pin targeting a known held or down/offline box: never refuses
    /// (land-expert rooms pin on purpose), and tells the caller until when the box is held.
    pub(super) fn pin_wait_note(&self, snap: &StoreSnapshot, req: &SubmitRequest, hard: bool, job: &JobRecord, now: u64) -> Option<String> {
        let host = req.pin_host.as_deref().filter(|_| hard)?;
        let node = snap.nodes.get(host)?;
        let (canary, land) = (crate::node_drain::canary_of(job), self.job_class(job) != "bulk");
        let reserves = crate::reserves::Policy::read(&snap.settings, &self.config.extra);
        for hold in crate::node_drain::holds_on(snap, host, now) {
            let game_reserve = reserves.lend && reserves.is_game_hold(hold);
            if !game_reserve && crate::node_drain::fences(hold, canary, land, now) {
                return Some(format!("strict pin to {host} queued: {}", Self::format_hold_until(hold)));
            }
        }
        if node.status != NodeStatus::Online || crate::probe::unreachable(node) {
            let status = if node.status != NodeStatus::Online { Self::status_word(node) } else { "unreachable".to_owned() };
            let seen = if node.last_seen_ms > 0 {
                format!(" (last seen {})", booking_notice::said(node.last_seen_ms / 1000))
            } else {
                String::new()
            };
            return Some(format!("strict pin to {host} queued: {status}{seen}"));
        }
        None
    }
}
