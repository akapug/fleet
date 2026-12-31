//! Choose a node with the supplied exclusions in force.

use super::*;

mod finish;

pub(crate) use finish::WARM_KIND_EXTRA_MAX_S;

impl JobEngine {
    /// One placement with every exclusion in `exclude_hosts` binding.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn place_among(&self, store: &dyn FabStore, actor: &str, min_cores: u32, max_cores: u32, pin_host: Option<&str>, strict: bool, exclude_hosts: &[String], land_priority: bool, priority: &str, needs: PlacementNeeds<'_>) -> Placement {
        let snapshot = store.snapshot();
        let nodes = &snapshot.nodes;
        let patience_ms = self.pin_patience_ms(snapshot);
        let drain = self.pin_drain(snapshot);
        let aged = drain.is_some() && strict && pin_host.is_some() && needs.pin_waited_ms >= patience_ms;
        let needs = if aged { PlacementNeeds { pin: PinSide::Aged, ..needs } } else { needs };
        let requirement_blocker = |node: &NodeRecord| {
            let req = needs.requires.iter().find(|r| requirements::evidence(node, r) != Evidence::Supported)?;
            let unread = if requirements::evidence(node, req) == Evidence::Unknown { format!(" (no reading of {} yet)", requirements::kind(req)) } else { String::new() };
            Some(QueueBlocker::bare(format!("node_requirement_unmet: {req}{unread}"), Some(node.host.clone()), min_cores))
        };
        // Carry the measured reason into the job note: a stalled pin may have plenty of room.
        let mut pin_fallback = None;
        // A wish for an overflow node that may sleep is no booking and no hard pin: it ranks with the other nodes until the
        // job has waited as long as wakes that node (node_power::sleeps_first).
        let policy = &self.config.node_lifecycle;
        let g = self.config.fleet_global_dir();
        let draws_there = |h: &str| snapshot.bookings.live_on(h, now_ms()).any(|b| draws_booking_in(g, b, actor, needs.booking));
        let wished = pin_host.filter(|h| !strict && !exclude_hosts.iter().any(|x| x == h)).and_then(|h| nodes.get(h)).filter(|n| !draws_there(&n.host))
            .and_then(|n| Some((n.host.as_str(), crate::node_power::sleeps_first(n, policy, needs.waited_s)?)));
        // A wish for a node that lacks what the job requires buys no wait: it is dropped at the first pass.
        let dropped = pin_host.filter(|h| !strict && !exclude_hosts.iter().any(|x| x == h)).and_then(|h| nodes.get(h))
            .and_then(|n| requirements::lacked(n, needs.requires));
        if let Some((host, after)) = wished.filter(|_| dropped.is_none()) {
            pin_fallback = Some(kept_to_sleep_words(host, after));
        } else if let Some(host) = pin_host.filter(|_| dropped.is_none()) {
            if exclude_hosts.iter().any(|h| h == host) {
                return Placement::blocked(QueueBlocker::bare("pinned_host_excluded", Some(host.to_owned()), min_cores));
            }
            let Some(node) = nodes.get(host) else {
                return Placement::blocked(QueueBlocker::bare("pinned_host_not_found", Some(host.to_owned()), min_cores));
            };
            let pinned = match needs.executor {
                Some(req_exec) if !req_exec.is_empty() && !Self::node_matches_executor(&self.config, node, Some(req_exec)) => Err(QueueBlocker::bare(
                    format!("pinned_host_executor_mismatch: host '{}' does not belong to executor '{req_exec}'", node.host),
                    Some(host.to_owned()),
                    min_cores,
                )),
                _ => match requirement_blocker(node) {
                    Some(blocker) => Err(blocker),
                    None => self.evaluate_node_with_needs(store, node, actor, min_cores, max_cores, land_priority, priority, needs),
                },
            };
            let pin_stall = match &pinned {
                Ok(_) if self.preferred_pin_respects_calm(snapshot) && !self.is_local_process_node(node) => {
                    let stall_bar = self.stall_bar(snapshot);
                    let gate = priority == "p0" && needs.land_work;
                    let io_bar = self.io_bar(snapshot, priority, &needs);
                    let stalls = node_stalls(node, io_bar, stall_bar);
                    (!stalls.is_empty()).then(|| format!("{host} is stalled ({}, full avg60) past {}: a {} pin {} (placement.preferred_pin_respects_calm)",
                        stalls.join(" and "),
                        stall_words(io_bar, stall_bar, gate),
                        if strict { "strict" } else { "preferred" },
                        if strict { "waits for it to calm" } else { "ranks with the calm nodes instead" }))
                }
                _ => None,
            };
            match pinned {
                Ok(fit) if pin_stall.is_none() => return self.ungated_placement(snapshot, host.to_owned(), fit, priority, &needs),
                Ok(_) if strict => return Placement::blocked(QueueBlocker::bare(pin_stall.unwrap_or_default(), Some(host.to_owned()), min_cores)),
                Ok(_) => pin_fallback = pin_stall,
                Err(mut blocker) if strict || needs.pin_waited_ms < patience_ms => {
                    if blocker.cores_short && blocker.available_cores < min_cores {
                        blocker.claims_short.push(Short { host: host.to_owned(), cores: (min_cores - blocker.available_cores).max(blocker.deficit), reclaim: blocker.reclaim, reclaim_uncovered_only: blocker.reclaim_uncovered_only, run_s: None });
                    }
                    return Placement::blocked(blocker);
                }
                Err(_) => pin_fallback = Some(format!("{host} had no room")),
            }
        }

        let mut refusals: Vec<QueueBlocker> = Vec::new();
        let mut stall_blocker: Option<QueueBlocker> = None;

        if nodes.is_empty()
            && self.allows_local_fallback(needs.executor)
            && pin_host.is_none()
            && !exclude_hosts.iter().any(|h| h == "local")
        {
            let local_node = self.synthetic_local_node();
            if let Some(blocker) = requirement_blocker(&local_node) { return Placement::blocked(blocker); }
            return match self.evaluate_node_with_needs(store, &local_node, actor, min_cores, max_cores, land_priority, priority, needs) {
                Ok(fit) => self.ungated_placement(snapshot, local_node.host, fit, priority, &needs),
                Err(blocker) => Placement::blocked(blocker),
            };
        }

        let (now, stall_bar) = (now_ms(), self.stall_bar(store.snapshot()));
        let floor_speeds = self.floor_speeds(snapshot, now);
        let floor_speed = |n: &NodeRecord| FloorSpeed::of(&floor_speeds, n);
        // Every job with a known family ranks by its expected finish (JobEngine::expected_wall_s), learned from its kind's
        // walls, else its family's; with too few, its lean (placement.family.<family>.prefer) decides.
        let rank_all = self.rank_by_finish_all(snapshot);
        let finish = needs.finish.filter(|f| rank_all || f.follow);
        let lean = finish.map_or(FamilyLean::Any, |f| self.family_lean(snapshot, &f, rank_all));
        let learn = finish.filter(|_| rank_all);
        // Wave 2 D (crate::reserves): land work (a LAND, the keeper, a land-authority gate, a push proof; not mere p0
        // priority, whose own floor holds as any caller's does) holds one speed floor, the job's own --min-core-speed or
        // else placement.land.min_core_speed. A land gate (land work that declared its wall, below) holds it whatever its
        // finish estimate, hard at p0; other land work always holds a floor of its own, and holds the fallback only when it
        // has no finish estimate on any node it may use: with one, its wall decides (below). A soft floor relaxes after placement.land.floor_patience_s. Any other job keeps
        // its own floor, as own_floor_terms says.
        let land = needs.land_work || land_priority;
        let reserves = self.reserves_policy(snapshot);
        let own_floor = needs.min_core_speed_milli.filter(|&f| f > 0);
        let estimate = land && learn.is_some_and(|f| nodes.values()
            .filter(|n| !exclude_hosts.iter().any(|h| h == &n.host) && Self::node_auto_place(n) && !Self::too_small(n, min_cores))
            .any(|n| {
                self.finish_wall_s(snapshot, &f, lean, &n.host, max_cores.min(n.total_cores).max(1), floor_speed(n).wall_speed()).is_some()
            }));
        let declared_wall = needs.finish.is_some_and(|f| f.bound);
        let land_gate = land && declared_wall;
        let p0_land_gate_floor = land_gate && (land_priority || priority == "p0");
        let floor_milli = if land {
            own_floor.or((land_gate || !estimate).then_some(reserves.land_floor_milli)).filter(|&f| f > 0 && reserves.land_patience_s > 0)
        } else { own_floor };
        let gcfg = crate::gate_calm::effective_config(&self.config.gate_calm, &snapshot.settings);
        // Placement only. A qualification's arbitrary key must not grant land custody, preemption or I/O privileges.
        let exact_p0 = gcfg.exact_p0(priority, min_cores, max_cores);
        let (floor_hard, floor_patience_s, patience_key) = if land { (p0_land_gate_floor, reserves.land_patience_s, crate::reserves::LAND_PATIENCE_KEY) }
            else { self.own_floor_terms(priority, declared_wall || exact_p0, needs.floor_hard, &reserves) };
        let finish_aware = p0_land_gate_floor && own_floor.is_none() && reserves.land_finish_aware && learn.is_some();
        let hard_floor = Self::hard_floor_milli(land, p0_land_gate_floor, finish_aware, own_floor, floor_hard, &reserves, floor_patience_s);
        debug_assert_eq!(hard_floor, floor_milli.filter(|_| (floor_hard && !finish_aware) || floor_patience_s == 0), "hard_floor_milli drifted from place_among's floor terms");
        let skipped_by = |n: &NodeRecord| self.skipped_by(n, exclude_hosts, needs.executor);
        let could_ever_take = |n: &NodeRecord| hard_floor.is_none_or(|fl| Self::meets_floor(&floor_speeds, n, fl))
            && self.could_ever_take(n, exclude_hosts, min_cores, max_cores, land_priority, priority, &needs);
        // Whether a node can take the job soon: none down, unreachable, quarantined, booked whole by another or under a live
        // hold (a wall's wait target below, and a finish-aware floor's node at the floor).
        let takes_soon = |n: &NodeRecord| self.takes_soon(snapshot, n, (actor, needs.booking), needs.drain_canary, land, min_cores, now);
        let kept_to_sleep: BTreeMap<&str, f64> = nodes.values().filter(|n| skipped_by(n).is_none() && !draws_there(&n.host)).filter_map(|n| {
            let able = nodes.values().filter(|e| could_ever_take(e) && takes_soon(e));
            Some((n.host.as_str(), crate::node_power::kept_to_sleep(n, policy, needs.waited_s, needs.mem_need, able)?))
        }).collect();
        let kept = |n: &NodeRecord| kept_to_sleep.contains_key(n.host.as_str());
        // placement.gate_max_runq_per_core (crate::gate_calm): a land gate (land work naming a speed floor of its own)
        // skips a node past the runq bound until its patience ends, then places as any job with a note.
        let p0_land_gate = priority == "p0" && needs.land_work;
        // placement.gate_io_pressure_max_pct (crate::gate_calm): a p0 land gate reads I/O stall against its own, higher
        // bar, and a kind that hardly writes its own (write_rate::LIGHT_IO_MAX_PCT); memory and every other job keep
        // placement.admit_io_pressure_max_pct.
        let io_bar = self.io_bar(snapshot, priority, &needs);
        let bar_words = stall_words(io_bar, stall_bar, p0_land_gate);
        let io_settle_ms = self.live_setting(snapshot, "placement.io_settle_s").and_then(Value::as_u64).unwrap_or(DEFAULT_IO_SETTLE_S).saturating_mul(1000);
        // A quiet ask has its own bar (placement.timing_max_load_per_thread), gate or no gate.
        let gate_bar = if needs.quiet { Some(gcfg.timing_max_load_per_thread) } else { gcfg.gate_max_runq_per_core };
        let runq_set = if exact_p0 { gate_bar } else { needs.kind.load_bar(gate_bar, own_floor.is_some() || declared_wall) };
        let runq_lapsed = runq_set.filter(|_| needs.calm_waited_s >= gcfg.timing_patience_s);
        let runq = runq_set.filter(|_| runq_lapsed.is_none());
        let (mut short_of, mut hold_blocker, mut runq_read) = (Vec::<Short>::new(), None::<QueueBlocker>, BTreeMap::<String, f64>::new());
        let confined = strict && pin_host.is_some() || drain.is_some() && !exclude_hosts.is_empty()
            && snapshot.jobs.get(needs.exclude_key).is_some_and(|j| self.drain_host(snapshot, j).is_some());
        let mut pin_drains: BTreeMap<String, PinHold> = BTreeMap::new();
        if let Some(drain) = drain.filter(|_| !confined) {
            let tier = |land: bool, p: &str| (u8::from(!land), crate::priority_rank(p));
            let mine = tier(land_priority || needs.land_work, priority);
            let live = self.live_job_ids(snapshot);
            for j in live.iter(snapshot) {
                if j.job_id == needs.exclude_key || j.state != JobState::Accepted || j.assigned_host.is_some() { continue; }
                if !self.lands(j) { continue; }
                let waited = now.saturating_sub(j.queued_ms);
                if j.queued_ms == 0 || waited < drain.patience_ms || drain.ended(waited) { continue; }
                if tier(j.land_priority || self.job_class(j) != "bulk", &j.priority) > mine { continue; }
                let Some(h) = self.drain_host(snapshot, j) else { continue };
                if !nodes.get(h).is_some_and(|n| self.pin_can_drain(store, n, j, now)) { continue; }
                let hold = pin_drains.entry(h.to_owned()).or_insert_with(|| PinHold { job: j.job_id.clone(), waited_s: waited / 1000, patience_s: drain.patience_ms / 1000, pins: 0, cores: 0, disk: 0, asks: Vec::new(), firm_in_s: u64::MAX });
                hold.firm_in_s = hold.firm_in_s.min(self.pin_firm_in_s(snapshot, j, waited, drain.patience_ms));
                hold.pins += 1;
                hold.cores = hold.cores.saturating_add(j.min_cores.max(1));
                let takes_booking = snapshot.bookings.on(h).iter().any(|b| job_draws_booking_in(g, b, j));
                hold.asks.push(PinAsk { cores: j.min_cores.max(1), takes_land: self.serves_first(j), takes_booking });
                hold.disk = hold.disk.saturating_add(self.scratch_need_on(snapshot, j, h));
            }
        }
        let calm_hold = if priority == "p0" || needs.quiet || (strict && pin_host.is_some()) { None }
            else {
                let turn = land.then(|| self.turn_of(land_priority, priority, needs.turn));
                self.calm_hold(store, nodes, &gcfg, &reserves, stall_bar, turn, needs.exclude_key, now)
            };
        let soft_floor = floor_milli.filter(|_| !floor_hard && floor_patience_s > 0);
        let relax_now = soft_floor.filter(|_| needs.waited_s < floor_patience_s).and_then(|fl| {
            (!nodes.values().any(|n| could_ever_take(n) && floor_speed(n).milli >= fl)).then(|| FLOOR_UNMET.to_owned())
        });
        let floor_relaxed = soft_floor.is_some() && (needs.waited_s >= floor_patience_s || relax_now.is_some());
        let relaxed_floor = floor_milli.filter(|_| floor_relaxed);
        let active_floor = (!floor_relaxed).then_some(floor_milli).flatten();
        let floor_holds = active_floor.is_some() && !floor_hard && floor_patience_s > 0;
        // When a soft floor gives way, to the minute (up), so a waiting job's words stay the same from pass to pass.
        let gives_way = if floor_holds {
            let at = (now / 1000 + floor_patience_s.saturating_sub(needs.waited_s).min(86_400)).div_ceil(60) * 60;
            format!(", which holds until {}Z ({patience_key} {floor_patience_s})", &fleetd_infra::time::epoch_ts(at as i64)[11..16])
        } else { String::new() };
        let wall_at = |n: &NodeRecord, f: &FinishOf<'_>| {
            self.finish_wall_s(snapshot, f, lean, &n.host, max_cores.min(n.total_cores).max(1), floor_speed(n).wall_speed()).map(|(s, _)| s)
        };
        let fastest = relaxed_floor.filter(|_| land && relax_now.is_none()).zip(learn).and_then(|(fl, f)| nodes.values()
            .filter(|n| could_ever_take(n) && !kept(n) && floor_speed(n).milli >= fl && !Self::too_small(n, min_cores)
                && self.node_unusable(store.snapshot(), n, (actor, needs.booking), needs.drain_canary, land, min_cores, now).is_none())
            .filter_map(|n| wall_at(n, &f).map(|wall| (wall, n.host.as_str(), fl, f)))
            .min_by(|a, b| a.0.total_cmp(&b.0)));
        let waits_out = |n: &NodeRecord| fastest.as_ref().filter(|(_, _, fl, _)| floor_speed(n).milli < *fl).and_then(|(there, host, fl, f)| {
            let loss = (wall_at(n, f)? - there).max(0.0).ceil() as u64;
            (needs.waited_s < loss.min(gcfg.timing_patience_s)).then(|| format!(
                "{} would finish it {loss} s later than {host}: the floor {} holds until it has waited that long, at most placement.timing_patience_s {}; waited {} s",
                n.host, f64::from(*fl) / 1000.0, gcfg.timing_patience_s, needs.waited_s))
        });
        // A calm peer is worth waiting for only if it could take the job: not one with fewer threads than its least, nor a
        // light node whose profile refuses it, that lends nothing, or whose user has every thread back.
        let calm_for_it = |n: &NodeRecord| !Self::too_small(n, min_cores) && crate::light_node::profile(n).is_none_or(|p| reserves.lend
            && !Self::light_never(n, &needs, max_cores, land_priority, priority)
            && crate::light_node::owner_wakes(&p, n, now, self.config.reading_max_age_ms).is_none());
        let allowed_node = |n: &NodeRecord| skipped_by(n).is_none() && active_floor.is_none_or(|fl| floor_speed(n).milli >= fl);
        let calm_hosts: Vec<String> = nodes.values()
            .filter(|n| allowed_node(n) && !kept(n) && calm_for_it(n) && self.node_unusable(store.snapshot(), n, (actor, needs.booking), needs.drain_canary, land, min_cores, now).is_none()
                && requirements::supports(n, needs.requires)
                && (n.io_pressure_full_pct.is_some() || n.memory_pressure_full_pct.is_some()) && node_stalls(n, io_bar, stall_bar).is_empty())
            .map(|n| n.host.clone()).collect();

        struct Candidate { host: String, fit: NodeFit, rate: f64, work: f64, static_work: f64, load_milli: u64, spill_lpc: f64, lpc_hundredths: f64, can_sleep: bool, meets_floor: bool, finish_s: Option<f64>, by_class: Option<usize> }
        // Nodes full now whose expected release the job may hold for (finish_hold): host, free, grant cap, speed.
        let mut full: Vec<(String, u32, u32, f64)> = Vec::new();
        let mut eligible: Vec<Candidate> = Vec::new();
        let mut crowded: BTreeMap<String, admission_terms::Weighed> = BTreeMap::new();
        let mut unmet = None;
        // Every node a requirement refused, for the pass-over table; the reason still leads with the first (`unmet`).
        let mut unmet_all: Vec<QueueBlocker> = Vec::new();
        // A first-pass land start has no waited_on. Keep one short cause per skipped host
        // for its note, never a synthetic blocker: pass-overs also drive booking yields.
        let mut filtered = Vec::new();
        // A finish-aware floor (placement.land.floor_finish_aware, finish_aware above) reads the nodes at the floor first, so
        // a node under it is judged only once every node at the floor has said whether it can start the gate now: one that
        // can keeps the floor (no candidate under it), else the node under it takes the gate when its learned walls finish it
        // sooner than the soonest node at the floor would (its expected wait, then its run). The wait is the queue's own
        // estimate (release_wait_s, after the cores promised to holders before it), else placement.land.floor_wait_estimate_s
        // or the gate's own wait so far, whichever is longer.
        let aware = learn.filter(|_| finish_aware).zip(active_floor);
        let order: Vec<&NodeRecord> = match aware {
            Some((_, fl)) => {
                let (at, under): (Vec<&NodeRecord>, Vec<&NodeRecord>) = nodes.values().partition(|n| Self::meets_floor(&floor_speeds, n, fl));
                at.into_iter().chain(under).collect()
            }
            None => nodes.values().collect(),
        };
        // The soonest node at the floor (host, expected wait, run there, whether the queue estimated the wait), and how many
        // nodes at the floor could take the gate soon at all; once, at the first node under the floor.
        type FloorEta = (Option<(String, f64, f64, bool)>, usize);
        let mut floor_eta: Option<FloorEta> = None;
        let mut by_finish_words: BTreeMap<String, String> = BTreeMap::new();
        for node in order {
            if let Some(rule) = skipped_by(node) {
                if land { filtered.push(format!("{}: {rule}", node.host)); }
                continue;
            }
            if let Some(blocker) = requirement_blocker(node) { unmet_all.push(blocker.clone()); unmet.get_or_insert(blocker); continue; }
            if let Some(after) = kept_to_sleep.get(node.host.as_str()) {
                refusals.push(QueueBlocker::bare(kept_to_sleep_words(&node.host, *after), Some(node.host.clone()), min_cores));
                continue;
            }
            if let Some(fl) = active_floor {
                if !Self::meets_floor(&floor_speeds, node, fl) {
                    let spd = floor_speed(node);
                    let measured = spd.factor.map_or(String::new(), |f| format!(" (declared {} x measured {f:.2}, {FLOOR_READS_MEASURED})", f64::from(spd.catalog.unwrap_or(1000)) / 1000.0));
                    let under = format!("{} core speed {} is under the floor {}{measured}{gives_way}", node.host, f64::from(spd.milli) / 1000.0, fl as f64 / 1000.0);
                    // A finish-aware floor: no node at the floor can start the gate now (no eligible one meets it; a node
                    // under it judged before this one may be), so this node takes it when it finishes the gate sooner than
                    // the soonest node at the floor would, and the ranking below picks among those by finish.
                    let judged = aware.filter(|_| !eligible.iter().any(|c| c.meets_floor)).and_then(|(f, _)| {
                        let mine = wall_at(node, &f)?;
                        let (eta, usable) = floor_eta.get_or_insert_with(|| {
                            let urgency = self.dispatch_urgency(land_priority, priority);
                            let at_floor: Vec<&NodeRecord> = nodes.values().filter(|n| Self::meets_floor(&floor_speeds, n, fl) && could_ever_take(n) && !kept(n) && takes_soon(n)).collect();
                            let best = at_floor.iter().filter_map(|n| {
                                let run = wall_at(n, &f)?;
                                let promised = self.promised_on(snapshot, &n.host, needs.exclude_key, urgency, now);
                                let need = min_cores.saturating_add(promised);
                                // A run-queue veto precedes the claim check, so these hosts never enter `full`.
                                // Forecast only: enough jobs must end both to clear the busy bar and to fit the gate.
                                // Do not give a busy host credit for free cores or make it admissible now.
                                let release = full.iter().find(|(h, ..)| *h == n.host).map(|(_, free, _, speed)| (*free, need, *speed))
                                    .or_else(|| {
                                        let excess: f64 = *runq_read.get(&n.host)? - runq?;
                                        let calm = (excess * f64::from(n.total_cores)).ceil() as u32;
                                        (excess > 0.0).then(|| (0, need.max(calm), floor_speed(n).wall_speed()))
                                    });
                                let queued = release.and_then(|(free, required, speed)| {
                                    self.release_wait_s(snapshot, &n.host, free, required, speed, needs.exclude_key, now as f64 / 1000.0)
                                }).map(|(w, _)| w);
                                let wait = queued.map_or_else(|| (reserves.land_floor_wait_s.max(needs.waited_s)) as f64,
                                    |w| w.max(needs.waited_s as f64));
                                Some((n.host.clone(), wait, run, queued.is_some()))
                            }).min_by(|a, b| (a.1 + a.2).total_cmp(&(b.1 + b.2)));
                            (best, at_floor.len())
                        }).clone();
                        // No node at the floor can take it soon at all (each down, held, drained or too small): the floor
                        // would hold it for nothing, so this node takes it at its finish.
                        let eta = eta.or_else(|| (usable == 0).then(|| ("no node at the floor that can take it soon".to_owned(), f64::INFINITY, 0.0, false)))?;
                        Some((mine, eta))
                    });
                    match judged {
                        Some((mine, (host, wait, _, _))) if wait.is_infinite() => {
                            by_finish_words.insert(node.host.clone(), format!(
                                "floor {} gave way by finish ({}): {} finishes it in {} s, and there is {host}",
                                fl as f64 / 1000.0, crate::reserves::LAND_FINISH_AWARE_KEY, node.host, mine.ceil()));
                        }
                        Some((mine, (host, wait, run, queued))) => {
                            let wait_words = if queued { "its running jobs' expected ends".to_owned() } else {
                                format!("no estimate of its release: {} {}, or the {} s waited", crate::reserves::LAND_FLOOR_WAIT_KEY, reserves.land_floor_wait_s, needs.waited_s)
                            };
                            let at_floor = format!("{host} at the floor in {} s ({} s wait, {wait_words}, + {} s run)", (wait + run).ceil(), wait.ceil(), run.ceil());
                            if mine < wait + run {
                                by_finish_words.insert(node.host.clone(), format!(
                                    "floor {} gave way by finish ({}): {} finishes it in {} s, sooner than {at_floor}",
                                    fl as f64 / 1000.0, crate::reserves::LAND_FINISH_AWARE_KEY, node.host, mine.ceil()));
                            } else {
                                refusals.push(QueueBlocker::bare(format!("{under}, and finishes it in {} s, no sooner than {at_floor}: the floor holds ({})",
                                    mine.ceil(), crate::reserves::LAND_FINISH_AWARE_KEY), Some(node.host.clone()), min_cores));
                                continue;
                            }
                        }
                        None => {
                            refusals.push(QueueBlocker::bare(under, Some(node.host.clone()), min_cores));
                            continue;
                        }
                    }
                }
            }
            if let Some(why) = waits_out(node) { refusals.push(QueueBlocker::bare(why, Some(node.host.clone()), min_cores)); continue; }
            let needs = pin_drains.get(&node.host).filter(|h| !self.ends_within(snapshot, node, &needs, min_cores, h.firm_in_s, now)).map_or(needs, |h| PlacementNeeds { pin: PinSide::Beside(h), ..needs });
            if let Some(keep) = calm_hold.as_ref().filter(|k| k.host == node.host) {
                refusals.push(QueueBlocker::bare(keep.words.clone(), Some(node.host.clone()), min_cores));
                continue;
            }
            if runq.or(runq_lapsed).is_some() {
                if let Some(b) = self.node_unusable(store.snapshot(), node, (actor, needs.booking), needs.drain_canary, land, min_cores, now) {
                    refusals.push(b);
                    continue;
                }
            }
            let read = if needs.quiet { Self::quiet_per_thread(&self.config, node, now) } else { Self::busy_per_thread(&self.config, node, now) };
            if let (Some(bound), Some(raw)) = (runq.or(runq_lapsed), read.filter(|_| !Self::too_small(node, min_cores))) {
                // A quiet ask reads the node as it runs now: what land work gets back there later still runs beside the job.
                let per_thread = if needs.quiet { raw } else { self.gate_runq_net(snapshot, node, raw, needs.land_work) };
                runq_read.insert(node.host.clone(), per_thread);
                if runq.is_some() && per_thread > bound {
                    let words = if !exact_p0 && needs.kind.load_bar_from_kind(gate_bar, own_floor.is_some() || declared_wall) {
                        format!("{} runs {per_thread:.2} busy cores per thread, past {bound}, its kind's bar (job.kinds load_max)", node.host)
                    } else if needs.quiet {
                        crate::gate_calm::quiet_refusal(&node.host, per_thread, bound)
                    } else {
                        crate::gate_calm::runq_refusal(&node.host, per_thread, bound)
                    };
                    refusals.push(QueueBlocker::bare(words, Some(node.host.clone()), min_cores));
                    continue;
                }
            }
            let stalls = if self.is_local_process_node(node) { Vec::new() } else { node_stalls(node, io_bar, stall_bar) };
            if floor_holds && calm_hosts.is_empty() && !stalls.is_empty() {
                let scope_words = match node.stall_source.as_deref() { Some("fab") => "in fab's own slices", Some("host") => "node-wide, past placement.host_io_pressure_max_pct", _ => "node-wide" };
                let fl = active_floor.unwrap_or(0) as f64 / 1000.0;
                let b = QueueBlocker::bare(format!("{} is stalled ({}, full avg60 {}) past {} while the floor {} holds slower nodes out: it waits for a node to calm, at most {patience_key}", node.host, stalls.join(" and "), scope_words, bar_words, fl), Some(node.host.clone()), min_cores);
                stall_blocker.get_or_insert(b.clone());
                refusals.push(b);
                continue;
            }
            if !calm_hosts.is_empty() && !stalls.is_empty() {
                let scope_words = match node.stall_source.as_deref() { Some("fab") => "in fab's own slices", Some("host") => "node-wide, past placement.host_io_pressure_max_pct", _ => "node-wide" };
                let b = QueueBlocker::bare(format!("{} is stalled ({}, full avg60 {}) past {} while {} reads calm: work started there waits on the stall", node.host, stalls.join(" and "), scope_words, bar_words, calm_hosts.join(", ")), Some(node.host.clone()), min_cores);
                stall_blocker.get_or_insert(b.clone());
                refusals.push(b);
                continue;
            }
            let io_settle_cap_ms = io_settle_ms.saturating_mul(2);
            if io_settle_ms > 0 && stalls.is_empty() && !self.is_local_process_node(node) {
                if let Some(io) = node.io_pressure_full_pct.filter(|p| p.is_finite() && *p > io_bar / 2.0) {
                    let others: Vec<&str> = calm_hosts.iter().map(String::as_str).filter(|h| *h != node.host).collect();
                    let started = self.newest_start_ms(snapshot, &node.host, needs.exclude_key, now);
                    if let Some(at) = started.filter(|at| !others.is_empty() && now.saturating_sub(*at) < io_settle_ms
                            && needs.waited_s < io_settle_cap_ms / 1000) {
                        let b = QueueBlocker::bare(format!(
                            "{} reads I/O {} (past half of {bar_words}) and started a job {} s ago: one start per placement.io_settle_s {} s lets its reading show that start while {} reads calm",
                            node.host, format_stall_pct(io), now.saturating_sub(at) / 1000, io_settle_ms / 1000, others.join(", "),
                        ), Some(node.host.clone()), min_cores);
                        stall_blocker.get_or_insert(b.clone());
                        refusals.push(b);
                        continue;
                    }
                }
            }
            let mut verdict = self.evaluate_node_with_needs(store, node, actor, min_cores, max_cores, land_priority, priority, needs);
            // Too busy for a wide p0 job, it may still end soonest there, on its share.
            if let (Some(f), Some(w)) = (learn, verdict.as_ref().err().filter(|b| b.reason.starts_with("node_loaded")).and_then(|_| self.crowds(snapshot, node, (min_cores, max_cores), priority, &needs))) {
                if let Ok(fit) = self.evaluate_node_with_needs(store, node, actor, min_cores, max_cores, land_priority, priority, PlacementNeeds { crowds: Some(w), ..needs }) {
                    if self.finish_wall_s(snapshot, &f, lean, &node.host, fit.cores, self.node_speed_now(snapshot, node, now)).is_some() {
                        crowded.insert(node.host.clone(), w);
                        verdict = Ok(fit);
                    }
                }
            }
            match verdict {
                Ok(fit) => {
                    let cores = fit.cores;
                    let fresh = Self::reading_age(&self.config, node, now).is_ok();
                    let declared_milli = node.catalog_speed_milli.filter(|&c| c > 0).unwrap_or(1000);
                    let from_wall = self
                        .measured_speed_now(store.snapshot(), &node.host, now)
                        .map(|m| (f64::from(declared_milli) * m.factor).round().clamp(1.0, f64::from(u32::MAX)) as u32);
                    let measured = from_wall.or(node.measured_speed_milli.filter(|_| fresh));
                    let effective_milli = measured.or(node.catalog_speed_milli).unwrap_or(1000).max(1);
                    let io_pace = (1.0 - node.io_pressure_full_pct.unwrap_or(0.0).clamp(0.0, 100.0) / 100.0).max(0.01);
                    let mem_pace = (1.0 - node.memory_pressure_full_pct.unwrap_or(0.0).clamp(0.0, 100.0) / 100.0).max(0.01);
                    let pace = io_pace * mem_pace;
                    let work = f64::from(cores) * (f64::from(effective_milli) / 1000.0) * pace;
                    let static_work = node.catalog_speed_milli.filter(|&c| c > 0)
                        .map_or(0.0, |c| f64::from(cores) * (f64::from(c) / 1000.0) * pace);
                    let load_milli = node.measured_load_1m.filter(|_| fresh)
                        .map_or(u64::MAX, |l| (l.max(0.0) * 1000.0) as u64);
                    let (used, _) = self.used_cores_on_host_live(store.snapshot(), &node.host);
                    let eff_load = f64::from(used).max(node.measured_load_1m.filter(|_| fresh).unwrap_or(0.0).max(0.0));
                    let lpc_hundredths = eff_load * 100.0 / f64::from(node.total_cores.max(1));
                    let speed_arg = f64::from(effective_milli) / 1000.0 * pace;
                    let (finish_s, by_class) = match learn.and_then(|f| self.finish_wall_s(snapshot, &f, lean, &node.host, cores, speed_arg)) {
                        Some((s, c)) => (Some(s), c),
                        None => (None, None),
                    };
                    eligible.push(Candidate {
                        host: node.host.clone(), fit, rate: f64::from(effective_milli) * pace, work, static_work, load_milli,
                        spill_lpc: Self::node_spill_lpc(node), lpc_hundredths,
                        can_sleep: crate::node_power::can_autosleep(node, &self.config.node_lifecycle),
                        meets_floor: relaxed_floor.or(aware.map(|(_, fl)| fl)).is_none_or(|fl| floor_speed(node).milli >= fl), finish_s, by_class,
                    });
                }
                Err(blocker) => {
                    if blocker.cores_short && blocker.available_cores < min_cores && !Self::too_small(node, min_cores) {
                        let free = blocker.available_cores;
                        let speed = self.node_speed_now(store.snapshot(), node, now);
                        let mut run_s = None;
                        if blocker.finish_capacity >= min_cores {
                            full.push((node.host.clone(), free, blocker.finish_capacity, speed));
                            run_s = learn.and_then(|f| self.finish_wall_s(snapshot, &f, lean, &node.host, blocker.finish_capacity, speed)).map(|w| w.0.ceil() as u64);
                        }
                        short_of.push(Short { host: node.host.clone(), cores: (min_cores - free).max(blocker.deficit), reclaim: blocker.reclaim, reclaim_uncovered_only: blocker.reclaim_uncovered_only, run_s });
                    }
                    if blocker.reason.contains(KEPT_FOR_PIN) { hold_blocker.get_or_insert_with(|| blocker.clone()); }
                    refusals.push(blocker);
                }
            }
        }

        // On a full node it slows the others: only where no node with room ends it as soon.
        let roomy: Vec<Option<f64>> = eligible.iter().filter(|c| !crowded.contains_key(&c.host)).map(|c| c.finish_s).collect();
        if !roomy.is_empty() {
            let best = roomy.into_iter().flatten().min_by(f64::total_cmp);
            eligible.retain(|c| !crowded.contains_key(&c.host) || c.finish_s.zip(best).is_some_and(|(there, here)| there <= here));
        }
        let grant_debt = || refusals.iter().flat_map(|b| b.grant_debt.iter().cloned()).collect();
        let ever_wall_hosts = |f: &FinishOf<'_>| -> Vec<(f64, &str)> {
            nodes.values().filter(|n| could_ever_take(n) && (f.retry || takes_soon(n))).filter_map(|n| {
                let cap = max_cores.min(n.total_cores);
                let speed = self.node_speed_now(snapshot, n, now);
                self.finish_wall_s(snapshot, f, lean, &n.host, cap, speed).map(|(s, _)| (s, n.host.as_str()))
            }).collect()
        };

        if eligible.is_empty() {
            if let Some((f, wall)) = learn.filter(|f| f.bound && f.retry).and_then(|f| f.wall_s.filter(|&w| w > 0).map(|w| (f, w as f64))) {
                let ever_all = ever_wall_hosts(&f);
                let fastest = ever_all.iter().copied().min_by(|a, b| a.0.total_cmp(&b.0));
                if let Some((soonest, host)) = fastest.filter(|(s, _)| *s > wall) {
                    return Placement::blocked(QueueBlocker::bare(format!(
                        "{NO_VERDICT}: a retry with {wall} s left of its declared wall; its expected finish on {host} at full capacity is {} s, and no node it may use could finish it in time",
                        soonest.ceil()),
                        None, min_cores));
                }
            }
            let mut blocker = stall_blocker.or(hold_blocker).or(refusals.last().cloned()).or(unmet)
                .unwrap_or_else(|| QueueBlocker::bare("no_eligible_nodes", pin_host.map(str::to_owned), min_cores));
            let mut pass_overs: Vec<(Option<String>, String, u32)> = refusals.iter().chain(&unmet_all).map(QueueBlocker::pass_over).collect();
            let lead = blocker.pass_over();
            if !pass_overs.iter().any(|p| p.0 == lead.0 && p.1 == lead.1) { pass_overs.insert(0, lead); }
            blocker.pass_overs = pass_overs;
            blocker.reason = every_node_reason(&blocker.reason, &refusals);
            blocker.grant_debt = grant_debt();
            blocker.claims_short = short_of;
            blocker.other_refusals = refusals;
            return Placement::blocked(blocker);
        }

        let mut keep = |c: &Candidate, rule: &str, stays: bool| {
            if land && !stays { filtered.push(format!("{}: {rule}", c.host)); }
            stays
        };
        let mut ranked: Vec<&Candidate> = if eligible.iter().any(|c| c.meets_floor) {
            eligible.iter().filter(|c| keep(c, "floor", c.meets_floor)).collect()
        } else {
            eligible.iter().collect()
        };
        // A primary that would miss the wall cannot keep back a free overflow node that meets it.
        // If none meets it, keep the spill ranking for the wait decision below.
        let mut missed_wall = None;
        if let Some(wall) = learn.and_then(|f| f.wall_s).filter(|&w| w > 0).map(|w| w as f64) {
            let meets = |c: &&Candidate| c.finish_s.is_none_or(|s| s <= wall);
            if ranked.iter().any(meets) {
                ranked.retain(|c| keep(c, "wall", meets(c)));
            } else {
                missed_wall = Some(wall);
            }
        }
        let open: Vec<&Candidate> = ranked.iter().copied().filter(|c| {
            c.spill_lpc <= 0.0 || !ranked.iter().any(|p| p.spill_lpc < c.spill_lpc && p.lpc_hundredths < c.spill_lpc
                && !c.finish_s.zip(p.finish_s).is_some_and(|(there, here)| there < here * (1.0 - SPILL_FINISH_GAIN)))
        }).collect();
        let kept_back: Vec<(String, f64)> = ranked.iter().filter(|c| !open.is_empty() && !open.iter().any(|o| o.host == c.host))
            .filter_map(|c| Some((c.host.clone(), c.finish_s?))).collect();
        // The fit tier (crate::light_node::FitTier, placement.fit_tier.*): a small job that a light node finishes within its
        // wall goes there while bigger work waits, so the build nodes stay free for it; with none waiting it ranks by finish.
        let tier = crate::light_node::FitTier::read(&snapshot.settings, &self.config.extra);
        let mut fit_note = None;
        if tier.small(max_cores, crate::light_node::known_need(needs.mem_need, needs.mem_family)) && learn.is_some() {
            let light: Vec<(&str, Option<f64>)> = ranked.iter()
                .filter(|c| nodes.get(&c.host).and_then(crate::light_node::profile).is_some())
                .map(|c| (c.host.as_str(), c.finish_s)).collect();
            if !light.is_empty() {
                let live = self.live_job_ids(snapshot);
                let bigger = live.iter(snapshot).filter(|j| j.state == JobState::Accepted && j.assigned_host.is_none() && j.job_id != needs.exclude_key
                    && !tier.small(j.max_cores, crate::light_node::known_need(j.extra.get("memory_need_bytes").and_then(Value::as_u64).unwrap_or(0), Self::memory_prior_of(&j.extra)))).count();
                if let Some((host, s)) = tier.choose(true, bigger, learn.and_then(|f| f.wall_s), &light) {
                    fit_note = Some(format!(
                        "fit tier: a small job (ask {max_cores} cores, placement.fit_tier.small_cores_max {}) went to light node {host}, which finishes it in {} s within placement.fit_tier.small_wall_s_max {}, so the build nodes stay free for the {bigger} bigger job(s) waiting",
                        tier.small_cores_max, s.ceil(), tier.small_wall_s_max));
                    let pick = host.to_owned();
                    ranked.retain(|c| keep(c, "fit", c.host == pick));
                }
            }
        }
        let open: Vec<&Candidate> = if fit_note.is_some() { ranked.clone() } else { open };
        // Only count spill when its subset is actually used (fit supersedes it).
        if land && !open.is_empty() && open.len() < ranked.len() {
            let retained: BTreeSet<_> = open.iter().map(|c| &c.host).collect();
            for c in &ranked { keep(c, "spill", retained.contains(&c.host)); }
        }
        let mut pool: Vec<&Candidate> = if open.is_empty() { ranked } else { open };

        let margin = snapshot.settings.get("placement.rank_tie_margin")
            .and_then(Value::as_f64)
            .filter(|f| f.is_finite() && (0.0..1.0).contains(f))
            .unwrap_or(self.config.rank_tie_margin);
        if let (Some(wall), Some(f)) = (missed_wall, learn) {
            let soonest = pool.iter().filter_map(|c| c.finish_s.map(|s| (s, c.host.as_str()))).min_by(|a, b| a.0.total_cmp(&b.0));
            let wall_hosts: Vec<(f64, &str)> = full.iter()
                .filter(|(h, ..)| f.retry || nodes.get(h).is_some_and(takes_soon))
                .filter_map(|(h, _, cap, speed)| self.finish_wall_s(snapshot, &f, lean, h, *cap, *speed).map(|(s, _)| (s, h.as_str())))
                .filter(|(s, _)| *s <= wall)
                .collect();
            let could = wall_hosts.iter().copied().min_by(|a, b| a.0.total_cmp(&b.0));
            if let (Some((here, pick)), Some((there, host))) = (soonest, could) {
                let mut blocker = QueueBlocker::bare(format!(
                    "finish_over_wall: expected finish on {pick} in {} s passes the job's {wall} s wall; {host}, full now, finishes it in {} s: waiting for it rather than a cut",
                    here.ceil(), there.ceil()), Some(host.to_owned()), min_cores);
                blocker.grant_debt = grant_debt();
                blocker.claims_short = short_of.into_iter().filter(|s| wall_hosts.iter().any(|(_, wh)| *wh == s.host.as_str())).collect();
                return Placement::blocked(blocker);
            }
            // Wave 2 D: land work never starts where it would be cut while any node it may use could finish it within the wall
            // at that node's whole capacity; it waits for one. Only a wall no node could ever meet lets it start on the
            // soonest. Wave 2 E: so does a job whose caller declared its wall, so a caller states the time it has rather than
            // a speed floor; and a retry of one that no node could finish in the wall it has left gets no attempt at all (case
            // 12: a gate retried from a cold compile with 10 min left of its driver's 2400 s, then cancelled): NO_VERDICT at
            // once.
            if land || f.bound {
                let ever_hosts: Vec<(f64, &str)> = ever_wall_hosts(&f).into_iter().filter(|(s, _)| *s <= wall).collect();
                let ever = ever_hosts.iter().copied().min_by(|a, b| a.0.total_cmp(&b.0));
                if let (Some((here, pick)), Some((there, host))) = (soonest, ever) {
                    let kind_words = if land { "this land job's" } else { "the job's declared" };
                    let mut blocker = QueueBlocker::bare(format!(
                        "finish_over_wall: expected finish on {pick} in {} s passes {kind_words} {wall} s wall; {host} finishes it in {} s once it has room: waiting for it rather than a cut",
                        here.ceil(), there.ceil()), Some(host.to_owned()), min_cores);
                    blocker.grant_debt = grant_debt();
                    blocker.claims_short = short_of.into_iter().filter(|s| ever_hosts.iter().any(|(_, eh)| *eh == s.host.as_str())).collect();
                    return Placement::blocked(blocker);
                }
                if let (true, true, None, Some((here, pick))) = (f.bound, f.retry, ever, soonest) {
                    return Placement::blocked(QueueBlocker::bare(format!(
                        "{NO_VERDICT}: a retry with {wall} s left of its declared wall; its expected finish on {pick} is {} s, and no node it may use could finish it in time", here.ceil()),
                        None, min_cores));
                }
            }
        }
        let by_finish = learn.is_some() && pool.iter().all(|c| c.finish_s.is_some());
        // Only compare starts that can happen now, after the floor, spill and deadline decisions. Keep
        // the original earliest finish for finish_hold: a higher ranking cost must never buy a wait.
        let mut long_runs = BTreeMap::new();
        if let Some(f) = learn.filter(|_| by_finish && pool.len() > 1 && !crowded.is_empty()) {
            for c in pool.iter().filter(|c| crowded.contains_key(&c.host)) {
                if let Some(s) = c.finish_s.and_then(|m| self.crowded_wall(snapshot, &f, lean, &c.host, c.fit.cores, m)) {
                    long_runs.insert(c.host.as_str(), s);
                }
            }
        }
        let rank_finish = |c: &Candidate| long_runs.get(c.host.as_str()).copied().or(c.finish_s);
        let mut hold_pick = if long_runs.is_empty() { None } else {
            pool.iter().copied().filter_map(|c| Some((c.finish_s?, c))).min_by(|a, b| a.0.total_cmp(&b.0)).map(|(_, c)| c)
        };
        // Keep the two earliest estimates from the actual ranking pool, not `eligible`: floor, spill,
        // write headroom and wall filters can already have ruled out a nominally faster node.
        let mut earliest = None;
        let mut next = None;
        let mut finish_cutoff = None;
        let mut warm_note = None;
        if by_finish {
            let soonest_except = |skip: Option<&str>| pool.iter().copied()
                .filter(|c| Some(c.host.as_str()) != skip).filter_map(|c| Some((rank_finish(c)?, c)))
                .min_by(|a, b| a.0.total_cmp(&b.0));
            earliest = soonest_except(None);
            let (soonest, first) = earliest.expect("non-empty pool with learned walls");
            next = soonest_except(Some(&first.host));
            // Someone waits for an urgent job. Neither warmth nor work rank may buy a later finish.
            let urgent = land_priority || priority == "p0";
            let cutoff = if urgent { soonest } else { soonest * (1.0 + margin.max(0.0)) + 1e-9 };
            finish_cutoff = Some(cutoff);
            let finishes: Vec<(&str, f64)> = pool.iter().filter_map(|c| Some((c.host.as_str(), rank_finish(c)?)))
                .filter(|&(_, s)| !urgent || s <= cutoff).collect();
            let warm = learn.map_or_else(BTreeSet::new, |f| self.warm_places(snapshot, &f, needs, &finishes, soonest, now));
            if warm.is_empty() {
                pool.retain(|c| rank_finish(c).is_some_and(|s| s <= cutoff));
            } else {
                pool.retain(|c| warm.contains(&c.host));
                // A hold for a full node is still judged against the soonest start: the warm choice buys no wait.
                hold_pick = hold_pick.or(Some(first));
                warm_note = Some(format!("warm: kept to {}, where its kind ran in the last hour and a slot of its repo is free (placement.warm_kind_extra_max_s)",
                    warm.into_iter().collect::<Vec<_>>().join(", ")));
            }
        } else if lean == FamilyLean::Fast {
            let fastest = pool.iter().map(|c| c.rate).fold(0.0, f64::max);
            let cutoff = fastest * (1.0 - margin.max(0.0));
            pool.retain(|c| keep(c, "fast", c.rate >= cutoff));
        }
        let work_rank = |a: &&Candidate, b: &&Candidate| a.work.total_cmp(&b.work)
            .then_with(|| b.load_milli.cmp(&a.load_milli))
            .then_with(|| b.host.cmp(&a.host));
        let best = pool.iter().copied().max_by(work_rank).expect("non-empty pool");

        let mut near_second = None;
        let (pick, note) = if margin > 0.0 && best.work > 0.0 {
            let floor = best.work * (1.0 - margin);
            let pack = self.pack_first(snapshot);
            let choose = |sleepable_last: bool, skip: Option<&str>| pool.iter().copied()
                .filter(|c| c.work >= floor && Some(c.host.as_str()) != skip).max_by(|a, b| {
                let packed = if pack {
                    b.spill_lpc.total_cmp(&a.spill_lpc)
                        .then_with(|| if sleepable_last { b.can_sleep.cmp(&a.can_sleep) } else { std::cmp::Ordering::Equal })
                        .then_with(|| a.lpc_hundredths.total_cmp(&b.lpc_hundredths))
                } else { std::cmp::Ordering::Equal };
                packed.then_with(|| a.static_work.total_cmp(&b.static_work))
                    .then_with(|| b.spill_lpc.total_cmp(&a.spill_lpc))
                    .then_with(|| a.work.total_cmp(&b.work))
                    .then_with(|| b.load_milli.cmp(&a.load_milli))
                    .then_with(|| b.host.cmp(&a.host))
            });
            let busier = choose(false, None).unwrap_or(best);
            let pick = choose(true, None).unwrap_or(best);
            if !by_finish && pool.len() > 1 { near_second = choose(true, Some(&pick.host)); }
            let packed = pack && (pick.spill_lpc < best.spill_lpc || (pick.spill_lpc == best.spill_lpc && pick.lpc_hundredths > best.lpc_hundredths));
            let note = if pick.host != busier.host {
                Some(format!(
                    "near-tie: {}'s work {:.3} and {}'s {:.3} are within placement.rank_tie_margin {} of {}'s {:.3}; {} stays free to sleep (class {}, {:.0}% used; {} {:.0}% used)",
                    pick.host, pick.work, busier.host, busier.work, margin, best.host, best.work, busier.host, busier.spill_lpc, busier.lpc_hundredths, pick.host, pick.lpc_hundredths
                ))
            } else if pick.host == best.host {
                None
            } else if packed {
                Some(format!(
                    "near-tie: {}'s work {:.3} is within placement.rank_tie_margin {} of {}'s {:.3}; placement.pack_first fills {} (class {}, {:.0}% used) before {} (class {}, {:.0}% used)",
                    pick.host, pick.work, margin, best.host, best.work, pick.host, pick.spill_lpc, pick.lpc_hundredths, best.host, best.spill_lpc, best.lpc_hundredths
                ))
            } else {
                Some(format!(
                    "near-tie: {}'s work {:.3} is within placement.rank_tie_margin {} of {}'s {:.3}; at the declared core speeds {} does {:.3} to {:.3}",
                    pick.host, pick.work, margin, best.host, best.work, pick.host, pick.static_work, best.static_work
                ))
            };
            (pick, note)
        } else {
            (best, None)
        };
        // A quiet ask's reason is its calm record's own (`CalmResult::why_not_quiet`).
        let lapse = runq_lapsed.filter(|_| !needs.quiet).zip(runq_read.get(&pick.host).copied()).filter(|(bound, read)| read > bound).map(|(bound, read)|
            format!("{} at {read:.2} busy cores per thread, past placement.gate_max_runq_per_core {bound}: a calm node not required after {}s (placement.timing_patience_s)",
                pick.host, needs.waited_s));
        let under_floor = relaxed_floor.filter(|_| !pick.meets_floor).map(|fl| {
            let declared = nodes.get(&pick.host).map(&floor_speed).filter(|s| s.factor.is_some() || s.catalog.is_some()).map_or_else(|| "an undeclared speed".to_owned(), |s| s.words());
            let how = relax_now.clone().unwrap_or_else(|| format!("relaxed after {}s ({patience_key} {floor_patience_s})", needs.waited_s));
            format!("floor {} {how}: {} at {declared}", f64::from(fl) / 1000.0, pick.host)
        });
        let under_floor = under_floor.or_else(|| by_finish_words.get(&pick.host).cloned());
        let second_finish = earliest.filter(|(_, c)| c.host != pick.host).or(next);
        let finish_note = rank_finish(pick).filter(|_| by_finish).map(|s| {
            let runner = second_finish.map_or_else(|| "none".to_owned(), |(t, c)| {
                let mut text = format!("{} in {} s", c.host, t.ceil());
                if t < s && warm_note.is_none() {
                    text.push_str(&format!("; finish tie within placement.rank_tie_margin {margin}: work rank chose {} (work {:.3} vs {:.3}, declared {:.3} vs {:.3})",
                        pick.host, pick.work, c.work, pick.static_work, c.static_work));
                }
                text
            });
            let class_words = pick.by_class.and_then(|_| nodes.get(&pick.host)).map_or(String::new(),
                |n| format!("node class {}, ", self.node_class(snapshot, n).words()));
            let pool_words = pick.by_class.map_or_else(
                || learn.map_or_else(|| "?".to_owned(), |f| self.finish_pool_note(snapshot, &f)),
                |n| format!("its kind ({n} runs)"),
            );
            let mut text = format!("expected finish on {} in {} s ({class_words}learned walls of {pool_words}, lean {lean:?}); runner-up {runner}", pick.host, s.ceil());
            for (host, seconds) in &long_runs {
                text.push_str(&format!("; full node {host} ranked by its long runs ({} s)", seconds.ceil()));
            }
            text
        });
        // A node full now may hold the job for its release (finish_hold).
        let immediate = hold_pick.unwrap_or(pick);
        if let Some((why, hold)) = learn.zip(immediate.finish_s).filter(|_| fit_note.is_none()).and_then(|(f, here)| self.finish_hold(snapshot, &f, lean, &full, &immediate.host, here, min_cores, needs, self.dispatch_urgency(land_priority, priority), now)) {
            let mut blocker = QueueBlocker::bare(why, Some(immediate.host.clone()), min_cores);
            blocker.grant_debt = grant_debt();
            blocker.claims_short = short_of.into_iter().filter(|s| s.host == hold.host).collect();
            blocker.finish_hold = Some(hold);
            return Placement::blocked(blocker);
        }
        let pin_note = pin_host.zip(pin_fallback).filter(|(pin, _)| *pin != pick.host).map(|(pin, why)| {
            format!("ran on {}, not {pin} as asked, because {why} (waited {} s, node.pin_patience_s {}); {}",
                pick.host, needs.pin_waited_ms / 1000, patience_ms / 1000, hold_it_there(pin))
        }).or_else(|| pin_host.zip(dropped).map(|(pin, lacks)| format!("ran on {}, not {pin} as asked: {pin} lacks {lacks}, which the job requires and no wait brings", pick.host)));
        // Every node refused here that its expected finish on the cores it would get there (cores_there) puts before the pick,
        // and the rule that refused it: a job that
        // starts at once keeps no waited_on, so without this its record shows a slower node and never why.
        let sooner: Vec<String> = learn.zip(rank_finish(pick)).map_or_else(Vec::new, |(f, here)| refusals.iter().filter_map(|b| {
            let (host, rule, short) = b.pass_over();
            let node = nodes.get(&host?)?;
            // Beside a pin's hold the short is the node's own, not the hold's alone.
            let beside = b.reason.contains(BESIDE_PIN);
            let short = if beside { min_cores.saturating_sub(b.available_cores) } else { short };
            let free = (b.cores_short || beside).then_some(b.available_cores);
            let cores = self.cores_there(snapshot, node, needs.exclude_key, free, (min_cores, max_cores), land_priority || priority == "p0");
            let (there, _) = self.finish_wall_s(snapshot, &f, lean, &node.host, cores, self.node_speed_now(snapshot, node, now))?;
            let words = if short > 0 { format!(" ({short} cores short)") } else { String::new() };
            (there < here).then(|| format!("{} in {} s on {cores} cores: {rule}{words}", node.host, there.ceil()))
        }).collect());
        let kept_back = (!kept_back.is_empty() && !kept_back.iter().any(|(h, _)| *h == pick.host)).then(|| format!("overflow kept back (not {:.0}% sooner): {}", SPILL_FINISH_GAIN * 100.0,
            kept_back.iter().map(|(h, s)| format!("{h} in {} s", s.ceil())).collect::<Vec<_>>().join(", ")));
        let sooner = (!sooner.is_empty()).then(|| format!("sooner but refused: {}", sooner.join(", ")));
        let refused = (land && (!refusals.is_empty() || !unmet_all.is_empty())).then(|| {
            let reasons: Vec<_> = refusals.iter().chain(&unmet_all).filter_map(|b| {
                let (host, rule, _) = b.pass_over();
                Some(format!("{}: {rule}", host?))
            }).collect();
            format!("refused [{}]", reasons.join(", "))
        });
        let filters = (!filtered.is_empty()).then(|| format!("filtered [{}]", filtered.join(", ")));
        let crowd_note = crowded.get(&pick.host).map(|w| format!("let in on a full node by its CPUWeight: {} of {} there, {:.1} of its {} cores, CPU pressure {}", w.mine, w.mine + w.others, w.share, w.cpus,
            nodes.get(&pick.host).and_then(|n| n.cpu_pressure_some_pct).map_or("unread".to_owned(), |p| format!("{p:.0}%"))));
        let note = [crowd_note, fit_note, pin_note, warm_note, finish_note, sooner, kept_back, note, lapse, under_floor, refused, filters].into_iter().flatten().reduce(|a, b| format!("{a}; {b}"));
        // The calm gate's outcome on the node it chose: applied only on a fresh sample it judged (never on a missing one).
        let calm = runq_set.map(|bound| {
            let node = nodes.get(&pick.host);
            let sample = runq_read.get(&pick.host).copied().zip(node.and_then(|n| Self::reading_age(&self.config, n, now).ok()));
            let io = node.filter(|n| Self::reading_age(&self.config, n, now).is_ok()).and_then(|n| n.io_pressure_full_pct);
            let judged = crate::gate_calm::CalmResult::judged(&pick.host, bound, io_bar, runq_lapsed.is_some(), sample, io, needs.calm_waited_s, gcfg.timing_patience_s);
            if needs.quiet { crate::gate_calm::CalmResult { gate: crate::gate_calm::TIMING_LOAD_KEY, ..judged } } else { judged }
        });
        // Reuse the note's runner before the finish cutoff. Without learned walls, look inside
        // the same packing band first, then at the remaining work ranks. Never re-run admission.
        let second = if by_finish {
            second_finish.map(|(t, c)| {
                let why = if finish_cutoff.is_some_and(|cut| t <= cut) { "finish_tie" } else { "finish" };
                (c, Some(t.ceil() as u64), why)
            })
        } else if let Some(c) = near_second {
            Some((c, None, "work_tie"))
        } else {
            pool.iter().copied().filter(|c| c.host != pick.host).max_by(work_rank).map(|c| (c, None, "work"))
        };
        let mut placement = Placement::selected(pick.host.clone(), pick.fit.clone(), note, calm);
        placement.runner_up = second.map(|(c, finish_s, why)| RunnerUp {
            host: c.host.clone(), cores: c.fit.cores, full: crowded.contains_key(&c.host), finish_s, why,
        });
        placement
    }

    /// placement.preferred_pin_respects_calm, live from the settings store over the fabd policy (default true).
    fn preferred_pin_respects_calm(&self, snap: &StoreSnapshot) -> bool {
        const KEY: &str = "placement.preferred_pin_respects_calm";
        snap.settings.get(KEY).or_else(|| self.config.extra.get(KEY)).and_then(Value::as_bool).unwrap_or(true)
    }

    /// placement.pack_first, live from the settings store over the fabd policy (wave 3: a near-tie packs, see place_among).
    fn pack_first(&self, snap: &StoreSnapshot) -> bool {
        snap.settings.get("placement.pack_first").and_then(Value::as_bool).unwrap_or(self.config.pack_first)
    }

    /// When the newest live job on `host` (other than `exclude_key`) started: its attempt's start, or `now` for one
    /// dispatched with no attempt yet.
    fn newest_start_ms(&self, snap: &StoreSnapshot, host: &str, exclude_key: &str, now: u64) -> Option<u64> {
        let live = self.live_job_ids(snap);
        live.iter(snap)
            .filter(|j| j.assigned_host.as_deref() == Some(host) && j.job_id != exclude_key
                && matches!(j.state, JobState::Dispatched | JobState::Running))
            .filter_map(|j| match j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a)) {
                Some(a) => Some(a.started_ms),
                None => (j.state == JobState::Dispatched).then_some(now),
            })
            .max()
    }

    /// A pin's or the local fallback's placement, which passes no calm gate: a quiet ask so placed is recorded unmeasured,
    /// with its bars and what its node read.
    fn ungated_placement(&self, snap: &StoreSnapshot, host: String, fit: NodeFit, priority: &str, needs: &PlacementNeeds<'_>) -> Placement {
        let calm = needs.quiet.then(|| {
            let bound = crate::gate_calm::effective_config(&self.config.gate_calm, &snap.settings).timing_max_load_per_thread;
            let node = snap.nodes.get(&host);
            let age = node.and_then(|n| Self::reading_age(&self.config, n, now_ms()).ok());
            let sample = node.and_then(|n| Self::quiet_per_thread(&self.config, n, now_ms())).zip(age);
            let io = node.filter(|_| age.is_some()).and_then(|n| n.io_pressure_full_pct);
            let io_bar = self.io_bar(snap, priority, needs);
            crate::gate_calm::CalmResult {
                gate: crate::gate_calm::TIMING_LOAD_KEY, outcome: "unmeasured", patience_s: None,
                ..crate::gate_calm::CalmResult::judged(&host, bound, io_bar, false, sample, io, needs.calm_waited_s, 0)
            }
        });
        Placement::selected(host, fit, None, calm)
    }
}
