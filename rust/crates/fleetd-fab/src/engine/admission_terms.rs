//! The memory and hot-disk operands placement judges one job on one node by, read once for the live refusals
//! (`JobEngine::evaluate_node_with_needs`) and, under placement.charge_model shadow, for admission::decide, which judges
//! them beside the live verdict on the same snapshot and records where the two disagree (admission::ShadowLedger,
//! `fab status --json` admission_shadow). It changes no placement, and under live decide is never called.

use super::*;
use crate::admission::{self, BlockerKind, ChargeModel, CpuCharge, CpuTerms, DiskTerms, EvidenceSource, MemTerms, Resource, ShadowLedger, UnseenGrant};
use crate::store::AttemptRecord;

/// What the cores judgment read on a remote node (evaluate_node_cpu), for admission::decide: the raw busy reading when
/// fresh, the room its admission rule leaves by that reading before the unshown starts come off it, the claim capacity,
/// and the memory booking, reserve and clock the memory and disk judgments go on with.
pub(super) struct CpuSeen {
    pub(super) busy: Option<f64>,
    /// The rule counted every grant whole (no fresh reading, a stall, placement.admit_by_measured off).
    pub(super) counted_whole: bool,
    pub(super) room_seen: f64,
    pub(super) schedulable: u32,
    pub(super) booked_mem_gb: u64,
    pub(super) booked_mem_resident: u64,
    pub(super) is_reserve: bool,
    pub(super) now: u64,
}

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

#[cfg(test)]
thread_local! {
    /// The last decision this thread recorded: placement runs on the caller's thread, so a test reads its own.
    static LAST_DECISION: std::cell::RefCell<Option<admission::AdmissionDecision>> = const { std::cell::RefCell::new(None) };
}

impl JobEngine {
    /// Which model places (placement.charge_model, live from the settings over the fabd policy). Unified is not built: the
    /// decision places nothing yet, so it reads as live, as does any value but shadow.
    pub(super) fn charge_model(&self, snap: &StoreSnapshot) -> ChargeModel {
        match self.live_setting(snap, admission::CHARGE_MODEL).and_then(Value::as_str).map_or(ChargeModel::Live, ChargeModel::parse) {
            ChargeModel::Shadow => ChargeModel::Shadow,
            ChargeModel::Live | ChargeModel::Unified => ChargeModel::Live,
        }
    }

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
            Some(p) => (crate::light_node::charge(p, needs.mem_need.max(needs.mem_ask)), Some(p.memory_floor_bytes)),
            None => (needs.mem_need, None),
        };
        Some(MemOperands { slice_budget, base_avail, effective_avail, need, floor })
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
        let land_reserve = if is_reserve { LandDiskReserve::default() } else { self.land_disk_reserve_on(&node.host, node.disk_total_bytes, disk_keep) };
        let effective_disk_reserve = land_reserve.bytes.saturating_sub(reserve_disk_claims);
        let base_required = needs.scratch_need.saturating_add(live_disk_claims).saturating_add(disk_keep);
        DiskOperands {
            disk_free, disk_mb, dp, min_free_gb, expected_disk_gb, floor_mb, disk_keep, ask_mb,
            live_disk_claims, reserve_disk_claims, disk_claimers, land_reserve, effective_disk_reserve,
            base_required, required: base_required.saturating_add(effective_disk_reserve),
        }
    }

    /// Judge cores, memory and disk with admission::decide on the operands live judged, and record it beside the live
    /// verdict (`live_admitted`: no cores, memory or disk refusal fired). `needs` are the any-node needs; `cpu` is None on
    /// a node whose cores judgment read nothing for it (a local-process node).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_charge_shadow(&self, store: &dyn FabStore, node: &NodeRecord, needs: &PlacementNeeds<'_>, min_cores: u32, cpu: Option<&CpuSeen>,
        mem: Option<&MemOperands>, disk_unread: bool, disk: Option<&DiskOperands>, pin_hold: Option<&PinHold>, now: u64, live_admitted: bool) {
        let snap = store.snapshot();
        let host = node.host.as_str();
        let (gate_min, policy) = (self.gate_minimum(snap), self.grant_policy(snap));
        let live = self.live_job_ids(snap);
        let grants: Vec<(&JobRecord, u32, Option<&AttemptRecord>)> = live.iter(snap)
            .filter(|j| j.assigned_host.as_deref() == Some(host) && j.job_id != needs.exclude_key)
            .map(|j| (j, self.guaranteed_of(snap, j, gate_min, &policy), j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a))))
            .collect();
        let cpu_terms = cpu.map(|seen| CpuTerms {
            charge: CpuCharge::from_live_grants(node, seen.busy, grants.iter().copied()), min_cores, room_seen: seen.room_seen,
            schedulable: seen.schedulable, grants_counted: seen.counted_whole,
        });
        // The learned leg: each grant the reading did not see start (CpuCharge's own coverage), elastic ones with their
        // kind's p75 used cores.
        let learned_terms = cpu.zip(cpu_terms.as_ref()).and_then(|(seen, terms)| {
            if seen.counted_whole || seen.busy.is_none() { return None; }
            let unseen: Vec<UnseenGrant> = grants.iter().filter_map(|&(j, least, attempt)| {
                let one = CpuCharge::from_live_grants(node, seen.busy, [(j, least, attempt)]).grants;
                (one.gross() > 0 && one.covered() == 0).then(|| UnseenGrant {
                    width: j.allocated_cores, guaranteed: least,
                    // A land gate can have a floor below its allocation without being elastic.
                    kind_p75: self.elastic_least(j, &policy).filter(|&floor| floor < j.allocated_cores)
                        .and_then(|_| self.kind_used_p75(snap, &Self::kind_key(j), now)),
                })
            }).collect();
            terms.with_learned(&unseen)
        });
        // memory_claims is held only to read it, never while another lock is taken.
        let mem_terms = self.memory_claims.lock().ok().map(|c| Self::mem_terms(&c, host, needs, mem));
        let disk_terms = self.disk_terms(snap, node, needs, disk_unread, disk, pin_hold);
        // The running jobs' expected ends (running_ends, release_wait_s's forecast), read only when a blocker asks.
        let ends = std::cell::OnceCell::new();
        let ends = || ends.get_or_init(|| {
            let speed = self.node_speed_now(snap, node, now);
            self.running_ends(snap, host, needs.exclude_key, speed, now as f64 / 1000.0).into_iter()
                .map(|(left, j)| (now.saturating_add((left * 1000.0).ceil() as u64), j)).collect::<Vec<_>>()
        });
        let release_at = |resource: Resource, kind: BlockerKind, deficit: u64| -> Option<u64> {
            let frees: Vec<(u64, u64)> = match (resource, kind) {
                (Resource::Cpu, BlockerKind::Short) => ends().iter().map(|(at, j)| (*at, u64::from(j.allocated_cores) * 1000)).collect(),
                (Resource::Cpu, BlockerKind::GuaranteeBroken) => ends().iter().map(|(at, j)| (*at, u64::from(self.guaranteed_of(snap, j, gate_min, &policy)) * 1000)).collect(),
                (Resource::Memory, BlockerKind::Short | BlockerKind::Ceiling) => {
                    let ends = ends();
                    let c = self.memory_claims.lock().ok()?;
                    let light = mem.is_some_and(|m| m.floor.is_some());
                    ends.iter().map(|(at, j)| {
                        let (free_side, slice_side) = c.admission_release(host, &j.job_id, light);
                        (*at, if kind == BlockerKind::Short { free_side } else { slice_side })
                    }).collect()
                }
                (Resource::Disk, BlockerKind::Short) if disk.is_some_and(|d| d.dp.disk_claims) => {
                    let slots = self.slot_now_on(snap, host);
                    ends().iter().map(|(at, j)| (*at, self.charged_disk(snap, j, slots.as_ref(), now).unpaid)).collect()
                }
                _ => return None,
            };
            admission::release_at(deficit, frees)
        };
        let decision = admission::decide(needs.exclude_key, host, snap.audit_seq, cpu_terms.as_ref(), mem_terms.as_ref(), disk_terms.as_ref(), &release_at);
        let learned = learned_terms.map(|t| admission::decide(needs.exclude_key, host, snap.audit_seq, Some(&t), mem_terms.as_ref(), disk_terms.as_ref(), &release_at));
        #[cfg(test)]
        LAST_DECISION.with(|l| *l.borrow_mut() = Some(decision.clone()));
        self.with_charge_ledger(snap, |ledger| ledger.record(live_admitted, &decision));
        if let Some(l) = learned {
            if let Ok(mut ledger) = self.charge_shadow_learned.lock() {
                ledger.get_or_insert_with(|| self.new_shadow_ledger(snap)).record(decision.admit(), &l);
            }
        }
    }

    fn new_shadow_ledger(&self, snap: &StoreSnapshot) -> ShadowLedger {
        let examples = self.live_setting(snap, admission::SHADOW_EXAMPLES_PER_CLASS)
            .and_then(|v| admission::shadow_example_limit(v).ok()).unwrap_or(admission::DEFAULT_SHADOW_EXAMPLES);
        ShadowLedger::new(examples)
    }

    fn with_charge_ledger(&self, snap: &StoreSnapshot, record: impl FnOnce(&mut ShadowLedger)) {
        if let Ok(mut ledger) = self.charge_shadow.lock() {
            record(ledger.get_or_insert_with(|| self.new_shadow_ledger(snap)));
        }
    }

    /// The same CPUWeight credit for node_loaded and the shadow calm bar. A quiet ask needs idle cores.
    pub(super) fn yielding_burst(&self, snap: &StoreSnapshot, node: &NodeRecord, needs: &PlacementNeeds<'_>, whole: bool, busy: Option<f64>, now: u64) -> BurstBack {
        busy.filter(|_| !needs.quiet && (!whole || self.cpu_share.weight_by_claim)).map_or(BurstBack::default(), |b| {
            self.burst_given_back(snap, &node.host, crate::probe::idle_window_covered_at_ms(node), b, needs.exclude_key, now)
        })
    }

    /// A refusal here precedes the resource decision. Count only a change to this bar, not a hypothetical start.
    pub(super) fn shadow_runq_refusal(&self, snap: &StoreSnapshot, node: &NodeRecord, needs: &PlacementNeeds<'_>,
        (raw, live, bound): (f64, f64, f64), now: u64) {
        // busy_per_thread may have fallen back to load average, which is not a sampled busy window.
        if !node.measured_idle_pct.is_some_and(f64::is_finite) { return; }
        let threads = f64::from(node.total_cores.max(1));
        let burst = self.yielding_burst(snap, node, needs, true, Some(raw * threads), now).cores;
        // A gate hold can already have reclaimed the very same burst. Compare two readings from raw, never add credits.
        let net = (raw - burst / threads).max(0.0);
        if net <= bound {
            self.with_charge_ledger(snap, |ledger| ledger.record_runq_burst(|| json!({
                "job": needs.exclude_key, "node": node.host, "snapshot_seq": snap.audit_seq,
                "raw": raw, "live": live, "net": net, "bound": bound, "burst_cores": burst, "waited_s": needs.calm_waited_s,
            })));
        }
    }

    /// The p75 of the cores `key`'s own kind used over its recent runs (fresh_used_runs), once it has
    /// placement.learned_claim_runs of them; no family fallback.
    fn kind_used_p75(&self, snap: &StoreSnapshot, key: &KindKey, now: u64) -> Option<f64> {
        let least = snap.settings.get("placement.learned_claim_runs").and_then(Value::as_u64)
            .unwrap_or(self.config.book_policy.learned_claim_runs as u64).max(1) as usize;
        let mut used: Vec<f64> = self.fresh_used_runs(snap, key, now).into_iter().filter(|(s, _)| s.kind.as_deref() == Some(key.kind.as_str())).map(|r| r.1).collect();
        if used.len() < least { return None; }
        used.sort_by(f64::total_cmp);
        Some(used[((0.75 * used.len() as f64).ceil() as usize).saturating_sub(1)])
    }

    /// The memory terms admission::decide reads: NodeRunnerClaims::admission_terms' own answer on the operands live
    /// compared; with no RAM reading, only the job's need. The evidence is the need's source, in the order the refusal
    /// names it (compiler_use::need_words); a light node's charge past what the job asked or learned is its profile's prior.
    fn mem_terms(claims: &NodeRunnerClaims, host: &str, needs: &PlacementNeeds<'_>, mem: Option<&MemOperands>) -> MemTerms {
        let need = mem.map_or(needs.mem_need, |m| m.need);
        let source = if need > needs.mem_need.max(needs.mem_ask) { EvidenceSource::Prior }
            else if needs.mem_need <= needs.mem_ask { EvidenceSource::Declared }
            else if needs.mem_family.is_some() { EvidenceSource::Prior }
            else { EvidenceSource::Learned };
        match mem {
            Some(m) => {
                let (c, floor, free_need, over_slice) = claims.admission_terms(host, needs.exclude_key, m.need, m.slice_budget, m.floor);
                MemTerms { need, source, live_free: Some(m.effective_avail), floor, free_need, over_slice, claims_whole: c.whole_bytes, slice_budget: m.slice_budget }
            }
            None => MemTerms { need, source, live_free: None, floor: 0, free_need: 0, over_slice: false, claims_whole: 0, slice_budget: None },
        }
    }

    /// The hot-disk terms admission::decide reads. The job's claim is what placement charges it here (PlacementNeeds:
    /// its need over the warm slot it would lease, else its need from nothing), the evidence in the order the refusal names
    /// it: a warm slot, the unseen floor (node.expected_disk_gb), its ask, its family's prior, its kind's learned figure.
    /// A warm slot of the job's repo its next lease on `node` would take, as the book last saw it kept, when the charge
    /// does not net it (no warm terms for its kind: ScratchBook::scratch_need_on answered none) is `warm_beside`.
    fn disk_terms(&self, snap: &StoreSnapshot, node: &NodeRecord, needs: &PlacementNeeds<'_>, unread: bool, disk: Option<&DiskOperands>, pin_hold: Option<&PinHold>) -> Option<DiskTerms> {
        let host = node.host.as_str();
        let on_host = needs.on_host(host);
        let warm = needs.warm_on(host);
        let unpaid = on_host.scratch_need;
        let source = if warm.is_some() { EvidenceSource::WarmReuse }
            else if on_host.scratch_unseen && unpaid > on_host.scratch_ask { EvidenceSource::Prior }
            else if unpaid <= on_host.scratch_ask { EvidenceSource::Declared }
            else if on_host.scratch_family.is_some() { EvidenceSource::Prior }
            else { EvidenceSource::Learned };
        let claim = DiskClaim { claim: needs.scratch_need.max(unpaid), high_water: None, slot_now: warm.map(|w| w.held), unpaid };
        let pin_hold = match (disk, pin_hold) {
            (Some(d), Some(h)) if d.dp.disk_claims && h.disk > 0 && unpaid > 0 => h.disk,
            _ => 0,
        };
        Some(DiskTerms {
            claim, source, slot: warm.map(|w| format!("slot {}", w.slot)), free: disk.map(|d| d.disk_free), unread,
            others: disk.map_or(0, |d| d.live_disk_claims), keep: disk.map_or(0, |d| d.disk_keep),
            placement_floor: disk.map_or(0, |d| d.floor_mb.saturating_mul(compiler_use::MIB)),
            reserve: disk.map_or(0, |d| d.effective_disk_reserve), pin_hold,
            warm_beside: if warm.is_some() { None } else { self.warm_slot_beside(snap, node, needs.exclude_key) },
        })
    }

    fn warm_slot_beside(&self, snap: &StoreSnapshot, node: &NodeRecord, job_id: &str) -> Option<(u64, u64)> {
        let job = snap.jobs.get(job_id)?;
        let CargoTarget::Warm { slot_max_gb, .. } = CargoTarget::for_job(job) else { return None };
        let key = Self::slot_key(job);
        let slot = *self.next_slots(snap, job_id, &key, &node.host, node_runner::warm_slots_on(&self.config, slot_max_gb, node.disk_total_bytes))?.first()?;
        let held = self.scratch_book.lock().ok()?.kept_slot_bytes(&key.project, &key.repo, &node.host, slot)?;
        Some((slot, held))
    }

    /// `fab status --json` admission_shadow: the model placing now and the shadow ledger, None before one records.
    pub(crate) fn charge_shadow_doc(&self, snap: &StoreSnapshot) -> Value {
        let ledger = self.charge_shadow.lock().ok().and_then(|g| g.as_ref().map(ShadowLedger::doc));
        // Its "live" side is the decision as measured, its "decision" side the same with unseen elastic grants at their
        // kind's p75: live_refuses_decision_admits counts the refusals that learned figure would turn into admits.
        let learned = self.charge_shadow_learned.lock().ok().and_then(|g| g.as_ref().map(ShadowLedger::doc));
        json!({ "model": self.charge_model(snap), "ledger": ledger, "learned_cpu": learned })
    }
}

#[cfg(test)]
mod tests {
    use super::super::active_job_index_tests::{make_node, test_config, MemStore, NoopExecutor};
    use super::*;

    const GIB: u64 = crate::BYTES_PER_GIB;
    type Store = Arc<Mutex<Box<dyn FabStore>>>;

    fn engine_with(tag: &str, settings: &[(&str, Value)], node: NodeRecord) -> (JobEngine, Store) {
        let mut snap = StoreSnapshot::new("dom", 1, "inst".to_owned());
        for (k, v) in settings { snap.settings.insert((*k).to_owned(), v.clone()); }
        snap.nodes.insert(node.host.clone(), node);
        let store: Store = Arc::new(Mutex::new(Box::new(MemStore::new(snap, Arc::new(AtomicBool::new(false))))));
        (JobEngine::new(test_config(&format!("charge-shadow-{tag}")), Arc::clone(&store), Arc::new(NoopExecutor)), store)
    }

    /// Live's verdict for job_a on node-a, asking `cores`, `mem` bytes of RAM and `scratch` of hot disk: Ok, or the refusal's reason.
    fn judge(engine: &JobEngine, store: &Store, cores: u32, mem: u64, scratch: u64) -> Result<(), String> {
        let guard = store.lock().unwrap();
        let node = guard.snapshot().nodes["node-a"].clone();
        let needs = PlacementNeeds { exclude_key: "job_a", mem_ask: mem, mem_need: mem, ..PlacementNeeds::from_scratch(scratch, false) };
        engine.evaluate_node_with_needs(guard.as_ref(), &node, "root", cores, cores, false, crate::DEFAULT_JOB_PRIORITY, needs).map(|_| ()).map_err(|b| b.reason)
    }

    /// An 8-thread node with a fresh idle reading: the cores judgment goes by the reading.
    fn read_node() -> NodeRecord {
        NodeRecord { measured_idle_pct: Some(100.0), measured_at_ms: Some(now_ms()), ..make_node("node-a", 8) }
    }

    fn doc(engine: &JobEngine, store: &Store) -> Value { engine.charge_shadow_doc(store.lock().unwrap().snapshot()) }

    #[test]
    fn learned_shadow_discounts_unseen_elastic_work_but_not_a_land_gate_above_its_floor() {
        use super::super::active_job_index_tests::make_job;
        for land in [false, true] {
            let node = NodeRecord { total_cores: 32, ..read_node() };
            let (engine, store) = engine_with("learned-gate", &[(admission::CHARGE_MODEL, json!("shadow")),
                ("placement.learned_claim_runs", json!(4))], node);
            let mut job = make_job("running", "p", "root", JobState::Running, Some("node-a"), 24);
            job.min_cores = 2;
            job.land_priority = land;
            let key = JobEngine::kind_key(&job);
            {
                let mut guard = store.lock().unwrap();
                let snap = guard.snapshot_mut();
                for used in [2.0, 3.0, 4.0, 24.0] {
                    snap.wall_samples.push(WallSample { host: "node-a".into(), project: key.project.clone(), repo: key.repo.clone(),
                        actual_ms: 1000, expected_ms: None, finished_ms: now_ms(), kind: Some(key.kind.clone()), family: key.family.clone(),
                        cores: Some(24), used_cores: Some(used), memory_bytes: None });
                }
                snap.jobs.insert(job.job_id.clone(), job);
            }
            engine.mark_active_jobs_dirty();
            // Both grants are unseen. Only the elastic job can give back width: 24 + 12 exceeds 32, p75 4 + 12 fits.
            let _ = judge(&engine, &store, 12, GIB, GIB);
            assert_eq!(kinds(&last_decision()), [(Resource::Cpu, BlockerKind::Short)]);
            let d = doc(&engine, &store);
            if land {
                assert!(d["learned_cpu"].is_null(), "a gate floor below its allocation is not elasticity: {d}");
            } else {
                assert_eq!(d["learned_cpu"]["counts"]["live_refuses_decision_admits"], 1, "{d}");
            }
        }
    }

    #[test]
    fn runq_shadow_sees_yielding_bursts_without_starting_the_gate() {
        use super::super::active_job_index_tests::make_job;
        for (model, quiet, idle, rate, crosses) in [
            ("live", false, Some(0.0), 6, false),
            ("shadow", true, Some(0.0), 6, false),
            ("shadow", false, None, 6, false), // load average is not a measured CPU window
            ("shadow", false, Some(0.0), 3, false), // one burst core leaves seven busy of eight
            ("shadow", false, Some(0.0), 6, true), // four burst cores leave four busy
        ] {
            let node = NodeRecord { measured_idle_pct: idle, measured_load_1m: Some(8.0), ..read_node() };
            let (engine, store) = engine_with("runq", &[(admission::CHARGE_MODEL, json!(model)),
                (admission::SHADOW_EXAMPLES_PER_CLASS, json!(1))], node);
            let job = make_job("bulk", "p", "root", JobState::Running, Some("node-a"), 2);
            store.lock().unwrap().snapshot_mut().jobs.insert(job.job_id.clone(), job);
            let now = now_ms() as f64 / 1000.0;
            for elapsed in [0u64, 20, 39] {
                engine.record_job_cpu_sample("bulk", now - 40.0 + elapsed as f64, elapsed * rate * 1_000_000, None).unwrap();
            }
            for _ in 0..2 {
                let needs = PlacementNeeds { exclude_key: "gate", quiet, ..PlacementNeeds::from_scratch(0, false) };
                let g = store.lock().unwrap();
                let p = engine.place_among(g.as_ref(), "root", 2, 2, None, false, &[], false, "p0", needs);
                assert!(matches!(&p.decision, PlacementDecision::Blocked(b) if b.reason.contains("placement.gate_max_runq_per_core")), "{:?}", p.decision);
            }
            let d = doc(&engine, &store);
            let runq = &d["ledger"]["runq_burst"];
            if crosses {
                assert_eq!(runq["count"], 2, "{d}");
                assert_eq!(runq["examples"].as_array().unwrap().len(), 1);
                let e = &runq["examples"][0];
                assert_eq!((&e["job"], &e["node"]), (&json!("gate"), &json!("node-a")));
                assert_eq!((e["live"].as_f64(), e["net"].as_f64()), (Some(1.0), Some(0.5)));
                assert_eq!(d["ledger"]["counts"], json!({}), "passing one bar is not an admission");
            } else {
                assert!(d["ledger"].is_null(), "{model} quiet={quiet} idle={idle:?} rate={rate}: {d}");
            }
        }
    }

    #[test]
    fn shadow_agrees_with_live_on_a_plain_admit_and_a_plain_memory_and_cpu_refusal() {
        let (engine, store) = engine_with("agree", &[(admission::CHARGE_MODEL, json!("shadow"))], read_node());
        judge(&engine, &store, 1, GIB, GIB).expect("a core, 1 GiB of RAM and disk fit an idle node with 48 GiB and 90 GiB free");
        let refused = judge(&engine, &store, 1, 60 * GIB, GIB).expect_err("60 GiB of RAM does not fit 48 GiB free");
        assert!(refused.starts_with("memory_admission: node-a has 49152 MB free, under this job's 60 GB"), "{refused}");
        let cores = judge(&engine, &store, 16, GIB, GIB).expect_err("16 cores do not fit 8 threads");
        assert!(cores.contains("16"), "{cores}");
        let d = doc(&engine, &store);
        assert_eq!(d["model"], json!("shadow"), "{d}");
        assert_eq!(d["ledger"]["agreed"], json!(3), "all three verdicts agree: {d}");
        assert_eq!(d["ledger"]["counts"], json!({}), "{d}");
    }

    #[test]
    fn charge_model_live_records_nothing_and_never_decides() {
        for settings in [vec![], vec![(admission::CHARGE_MODEL, json!("live"))], vec![(admission::CHARGE_MODEL, json!("unified"))]] {
            let (engine, store) = engine_with("live", &settings, read_node());
            let before = admission::decide_calls();
            judge(&engine, &store, 1, GIB, GIB).expect("fits");
            judge(&engine, &store, 1, 60 * GIB, GIB).expect_err("refused");
            judge(&engine, &store, 16, GIB, GIB).expect_err("refused on cores");
            assert_eq!(admission::decide_calls(), before, "decide ran under {settings:?}");
            let d = doc(&engine, &store);
            assert_eq!((&d["model"], &d["ledger"], &d["learned_cpu"]), (&json!("live"), &Value::Null, &Value::Null), "{d}");
        }
    }

    #[test]
    fn an_oversize_stored_shadow_limit_falls_back_to_the_default() {
        let settings = [(admission::CHARGE_MODEL, json!("shadow")), (admission::SHADOW_EXAMPLES_PER_CLASS, json!(u64::MAX))];
        let (engine, store) = engine_with("stored-bound", &settings, read_node());
        judge(&engine, &store, 1, GIB, GIB).expect("live admits");
        assert_eq!(doc(&engine, &store)["ledger"]["examples_per_class"], json!(8));
    }

    #[test]
    fn the_ledger_bounds_examples_per_class() {
        // No hot-disk reading: live admits on disk, the decision names the missing evidence.
        let node = NodeRecord { disk_total_bytes: 0, disk_used_bytes: 0, ..read_node() };
        let settings = [(admission::CHARGE_MODEL, json!("shadow")), (admission::SHADOW_EXAMPLES_PER_CLASS, json!(1))];
        let (engine, store) = engine_with("bound", &settings, node);
        for _ in 0..3 { judge(&engine, &store, 1, GIB, 5 * GIB).expect("live admits a node with no disk reading"); }
        let d = doc(&engine, &store);
        let class = "live_admits_decision_blocks.disk";
        assert_eq!((&d["ledger"]["counts"][class], &d["ledger"]["examples_per_class"]), (&json!(3), &json!(1)), "{d}");
        let kept = d["ledger"]["examples"][class].as_array().expect("examples");
        assert_eq!(kept.len(), 1, "{d}");
        assert_eq!(kept[0]["blockers"][0]["kind"], json!("evidence_missing"), "{d}");
        assert_eq!(kept[0]["disk"]["charge"]["unpaid"], json!(5 * GIB), "{d}");
    }

    fn last_decision() -> admission::AdmissionDecision { LAST_DECISION.with(|l| l.borrow().clone()).expect("a recorded decision") }

    fn kinds(d: &admission::AdmissionDecision) -> Vec<(Resource, BlockerKind)> { d.blockers().iter().map(|b| (b.resource, b.kind)).collect() }

    #[test]
    fn a_memory_refusal_still_judges_the_disk() {
        let (engine, store) = engine_with("both", &[(admission::CHARGE_MODEL, json!("shadow"))], read_node());
        let refused = judge(&engine, &store, 1, 60 * GIB, 95 * GIB).expect_err("live stops at memory");
        assert!(refused.starts_with("memory_admission:"), "{refused}");
        let d = last_decision();
        // The default land disk reserve is broken too: every blocker is kept.
        assert_eq!(kinds(&d), vec![(Resource::Memory, BlockerKind::Short), (Resource::Disk, BlockerKind::Short), (Resource::Disk, BlockerKind::GuaranteeBroken)], "{d:?}");
        assert_eq!(d.blockers()[1].have, 90 * GIB, "the disk read live would have read: {d:?}");
    }

    #[test]
    fn a_prior_charged_beside_the_repos_warm_slot_shows_the_slot() {
        // A cargo-test family prior charged while another kind of the repo kept warm slot 0 on node-a at 20 GiB.
        let node = NodeRecord { disk_used_bytes: 70 * GIB, ..read_node() };
        let (engine, store) = engine_with("warm", &[(admission::CHARGE_MODEL, json!("shadow"))], node);
        {
            let mut guard = store.lock().unwrap();
            let mut job = super::super::active_job_index_tests::make_job("job_a", "p", "root", JobState::Accepted, None, 1);
            job.repo = "r".to_owned();
            job.extra.insert("compiler_use".to_owned(), json!("rust"));
            guard.snapshot_mut().jobs.insert("job_a".to_owned(), job);
        }
        engine.scratch_book.lock().unwrap().learn(
            KindKey { project: "p".to_owned(), repo: "r".to_owned(), kind: "other".to_owned(), family: None },
            compiler_use::Sample { job_id: "job_b".to_owned(), memory_bytes: None, memory_sampled: false, scratch_bytes: Some(21 * GIB),
                compiler_use: None, scratch_target: Some(compiler_use::ScratchTarget::LeasedSlot), unmetered: false,
                slot_use: Some(compiler_use::SlotUse { host: "node-a".to_owned(), index: 0, room_bytes: Some(GIB), lease_bytes: Some(19 * GIB),
                    exit_bytes: Some(20 * GIB), kept: true, at_ms: now_ms() }),
                host: "node-a".to_owned(), land: false });
        let guard = store.lock().unwrap();
        let node = guard.snapshot().nodes["node-a"].clone();
        let prior = 24020 << 20;
        let needs = PlacementNeeds { exclude_key: "job_a", scratch_ask: 0, scratch_need: prior, scratch_family: Some("cargo test"), ..PlacementNeeds::from_scratch(prior, false) };
        let refused = engine.evaluate_node_with_needs(guard.as_ref(), &node, "root", 1, 1, false, crate::DEFAULT_JOB_PRIORITY, needs).err().expect("live refuses 30 GiB free").reason;
        assert!(refused.starts_with("disk_blocked:"), "{refused}");
        let d = last_decision();
        assert_eq!(kinds(&d), vec![(Resource::Disk, BlockerKind::Short), (Resource::Disk, BlockerKind::GuaranteeBroken)], "{d:?}");
        let disk = d.disk.as_ref().expect("a disk charge");
        assert_eq!((disk.charge.evidence.source, disk.charge.covered(), disk.charge.unpaid()), (EvidenceSource::Prior, 0, prior), "{d:?}");
        assert_eq!(disk.claim.map(|c| c.2), Some(Some(20 * GIB)), "the uncounted slot sits beside the claim");
        assert_eq!(disk.charge.evidence.slot_or_attempt.as_deref(), Some("slot 0 kept 21474836480 bytes, not counted"), "{d:?}");
    }
}
