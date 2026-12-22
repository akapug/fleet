//! One admission decision per (job, node, snapshot): what admitting a job on a node charges in cores, memory and disk, the evidence each charge rests on, and every blocker (all of them, not only the first veto), with release forecasts.

mod cpu;

use crate::engine::DiskClaim;
use serde::Serialize;
use serde_json::{json, Value};

/// The setting that selects which model places (`live` | `shadow` | `unified`); default `live`.
pub(crate) const CHARGE_MODEL: &str = "placement.charge_model";
/// The setting bounding how many example decisions the shadow ledger keeps per disagreement class; default 8.
pub(crate) const SHADOW_EXAMPLES_PER_CLASS: &str = "placement.charge_shadow_examples";
/// How many example decisions the shadow ledger keeps per disagreement class when the setting names none.
pub(crate) const DEFAULT_SHADOW_EXAMPLES: usize = 8;

/// Match shipped_fab.json at policy load, config.set and when reading an older stored setting.
pub(crate) fn shadow_example_limit(value: &Value) -> Result<usize, String> {
    const MAX: usize = 1000;
    value.as_u64().and_then(|n| usize::try_from(n).ok()).filter(|&n| n <= MAX)
        .ok_or_else(|| format!("{SHADOW_EXAMPLES_PER_CLASS} must be a whole number from 0 to {MAX}"))
}

/// Which model places a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ChargeModel {
    /// The existing per-resource paths place; no decision is computed.
    #[default]
    Live,
    /// The existing paths place; a decision is computed beside them and compared.
    Shadow,
    /// The decision places.
    Unified,
}

impl ChargeModel {
    /// The model a setting value names; an unknown or empty value is `Live`, the rollback.
    pub(crate) fn parse(value: &str) -> Self {
        match value.trim() {
            "shadow" => Self::Shadow,
            "unified" => Self::Unified,
            _ => Self::Live,
        }
    }
}

/// Where a charge's figure came from. `Unknown` is missing evidence, which is never treated as free.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EvidenceSource {
    /// A reading of this job or slot taken now (a probe, a meter sample, a cgroup read).
    Measured,
    /// A warm slot the job will reuse, at the size the node last reported it.
    WarmReuse,
    /// The kind's learned figure (p90 of its own runs).
    Learned,
    /// What the job asked for.
    Declared,
    /// A family or default prior; never a sample.
    Prior,
    /// No evidence: the whole gross is unpaid.
    Unknown,
}

/// What a charge rests on, and for how long that evidence holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Evidence {
    pub source: EvidenceSource,
    /// Until when (epoch ms) the evidence covers the charge; `None` is unknown coverage, distinct from zero.
    pub covered_through_ms: Option<u64>,
    /// The one slot or attempt the evidence was compared for; `None` at host level or across mixed attempts.
    pub slot_or_attempt: Option<String>,
}

impl Evidence {
    pub(crate) fn unknown() -> Self {
        Self { source: EvidenceSource::Unknown, covered_through_ms: None, slot_or_attempt: None }
    }
}

/// One resource's charge, in the resource's unit (bytes, or cores x 1000 for CPU). `gross = covered + unpaid` always holds
/// (built only through [`Charge::new`]); `guaranteed_min` is a constraint the admission must keep, never added to gross.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Charge {
    gross: u64,
    covered: u64,
    unpaid: u64,
    guaranteed_min: u64,
    pub evidence: Evidence,
}

impl Charge {
    /// A charge of `gross` of which `covered` is already held; unknown evidence pays nothing (all of gross is unpaid).
    pub(crate) fn new(gross: u64, covered: u64, guaranteed_min: u64, evidence: Evidence) -> Self {
        let covered = if evidence.source == EvidenceSource::Unknown { 0 } else { covered.min(gross) };
        Self { gross, covered, unpaid: gross - covered, guaranteed_min, evidence }
    }
    // gross and covered: read by the tests and the joint replay; unified placement (not built) is their first live reader.
    #[allow(dead_code)]
    pub(crate) fn gross(&self) -> u64 { self.gross }
    #[allow(dead_code)]
    pub(crate) fn covered(&self) -> u64 { self.covered }
    pub(crate) fn unpaid(&self) -> u64 { self.unpaid }
    pub(crate) fn guaranteed_min(&self) -> u64 { self.guaranteed_min }
}

/// The CPU side: grant widths as a charge (never utilization), and the host's busy reading kept apart.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct CpuCharge {
    pub grants: Charge,
    /// The host's busy cores as read, never rounded or inferred; `None` when no reading stands.
    pub busy_cores: Option<f64>,
}

/// The memory side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct MemCharge {
    pub charge: Charge,
}

/// The disk side, with the hot-disk claim it was judged from when one exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct DiskCharge {
    pub charge: Charge,
    /// The claim as `disk_claim_of` judged it: claim, high water, slot now, unpaid (bytes).
    pub claim: Option<(u64, Option<u64>, Option<u64>, u64)>,
}

/// Which resource a blocker is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Resource { Cpu, Memory, Disk }

/// Why a resource blocks; the alarm and capacity read these, never reason text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BlockerKind {
    /// The unpaid charge exceeds what the node has free now.
    Short,
    /// A guaranteed minimum (a reserve, a floor) would be broken.
    GuaranteeBroken,
    /// The evidence needed to judge it is missing; missing evidence is never free.
    EvidenceMissing,
    /// The node's own ceiling (a slice MemoryMax, a target cap) refuses it whatever frees.
    Ceiling,
}

/// One reason the job cannot be admitted on the node now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Blocker {
    pub resource: Resource,
    pub kind: BlockerKind,
    pub need: u64,
    pub have: u64,
    /// When (epoch ms) enough is forecast to free, if a release is known.
    pub release_at_ms: Option<u64>,
}

/// What admitting one job on one node charges, on one snapshot, with every blocker.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct AdmissionDecision {
    pub job: String,
    pub node: String,
    pub snapshot_seq: u64,
    pub cpu: Option<CpuCharge>,
    pub mem: Option<MemCharge>,
    pub disk: Option<DiskCharge>,
    blockers: Vec<Blocker>,
}

impl AdmissionDecision {
    pub(crate) fn new(job: &str, node: &str, snapshot_seq: u64) -> Self {
        Self { job: job.to_owned(), node: node.to_owned(), snapshot_seq, cpu: None, mem: None, disk: None, blockers: Vec::new() }
    }
    /// Records a blocker; every one is kept, even after the first veto.
    pub(crate) fn block(&mut self, blocker: Blocker) { self.blockers.push(blocker); }
    pub(crate) fn blockers(&self) -> &[Blocker] { &self.blockers }
    /// Admitted exactly when nothing blocks: derived, so it can never disagree with the blockers.
    pub(crate) fn admit(&self) -> bool { self.blockers.is_empty() }
    /// The earliest time every blocker is forecast to clear; `None` when admitted now or when any blocker has no forecast.
    #[allow(dead_code)] // unified placement (not built) holds a refused job until then
    pub(crate) fn clears_at_ms(&self) -> Option<u64> {
        if self.blockers.is_empty() { return None; }
        self.blockers.iter().map(|b| b.release_at_ms).collect::<Option<Vec<_>>>()?.into_iter().max()
    }
}

/// The cores operands one live admission judged a job on a node by: the grants beside it as a charge
/// (`CpuCharge::from_live_grants`), the job's least, and the live path's own figures: the room its admission rule leaves
/// from the busy reading before the starts that reading does not show (placement.admit_overcommit_max and the idle floor
/// applied as live applies them), and the node's claim capacity.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CpuTerms {
    pub charge: CpuCharge,
    pub min_cores: u32,
    /// Cores the live rule admits by the reading, before the unshown starts are taken off it.
    pub room_seen: f64,
    pub schedulable: u32,
    /// The live rule counted every grant whole (no fresh reading, a stall, or placement.admit_by_measured off): `room_seen`
    /// already has the grants taken off it.
    pub grants_counted: bool,
}

/// One running grant the busy reading did not see start, as the learned leg reads it: its width and guaranteed least in
/// cores, and the p75 of the cores its own kind's recent runs used (no family fallback), when it is elastic and its kind
/// has runs enough.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct UnseenGrant { pub width: u32, pub guaranteed: u32, pub kind_p75: Option<f64> }

impl CpuTerms {
    /// The same terms with the unseen elastic grants charged at their kind's p75 used cores, clamped to their guaranteed
    /// least and their width, as Learned evidence: the cores the reading does not show yet, by what such runs use, never in
    /// place of the reading itself. None when no unseen grant has a learned figure, or when the grants were already counted
    /// whole (they would be taken off twice).
    pub(crate) fn with_learned(&self, unseen: &[UnseenGrant]) -> Option<CpuTerms> {
        if self.grants_counted || self.charge.busy_cores.is_none() || unseen.iter().all(|u| u.kind_p75.is_none()) { return None; }
        let learned_unpaid: u64 = unseen.iter().map(|u| {
            let (least, width) = (u64::from(u.guaranteed) * 1000, u64::from(u.width) * 1000);
            u.kind_p75.map_or(width, |p| (((p * 1000.0).ceil().max(0.0)) as u64).clamp(least.min(width), width))
        }).sum();
        let g = &self.charge.grants;
        let unpaid = learned_unpaid.min(g.unpaid());
        let evidence = Evidence { source: EvidenceSource::Learned, covered_through_ms: g.evidence.covered_through_ms, slot_or_attempt: None };
        let grants = Charge::new(g.gross(), g.gross() - unpaid, g.guaranteed_min(), evidence);
        Some(CpuTerms { charge: CpuCharge { grants, busy_cores: self.charge.busy_cores }, ..self.clone() })
    }
}

/// The memory operands one live admission judged a job on a node by: the job's charge there and where it came from, and
/// `NodeRunnerClaims::admission_terms`' own answer on the free reading live admission compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MemTerms {
    pub need: u64,
    pub source: EvidenceSource,
    /// The node's free RAM after bookings, as live admission compares it; `None` when the node reported no RAM.
    pub live_free: Option<u64>,
    /// The free-RAM floor the admission keeps (a light node's own, else placement's).
    pub floor: u64,
    /// The free RAM the job needs there: its need + the rest of the claims beside it + the floor.
    pub free_need: u64,
    /// Its whole need with the claims' whole would pass the compute slice's MemoryMax.
    pub over_slice: bool,
    /// The whole of the claims beside it, and the compute slice's MemoryMax.
    pub claims_whole: u64,
    pub slice_budget: Option<u64>,
}

/// The hot-disk operands one live admission judged a job on a node by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiskTerms {
    /// The job's claim on this node: `claim` its need from nothing, `slot_now` what the warm slot it is judged over held,
    /// `unpaid` what placement charges (the need over that slot, else the whole claim).
    pub claim: DiskClaim,
    pub source: EvidenceSource,
    /// The warm slot the evidence was compared for, when one was.
    pub slot: Option<String>,
    /// The hot disk's free bytes as the node's last probe read them; `None` when none were read.
    pub free: Option<u64>,
    /// The last probe answered without reading the hot disk: live refuses the node whatever the job needs.
    pub unread: bool,
    /// What the other live jobs on the node are charged (their `DiskClaim::unpaid`, placement.disk_claims).
    pub others: u64,
    /// node.min_free_gb + storage.admission_reserve_bytes.
    pub keep: u64,
    /// The placement floor: node.min_free_gb + node.expected_disk_gb.
    pub placement_floor: u64,
    /// What is left of the land disk reserve after the reserve's own claims (0 for work that takes the reserve).
    pub reserve: u64,
    /// A strict pin's hot disk held on the node beside this job (0 when none applies).
    pub pin_hold: u64,
    /// A warm slot of the job's repo on this node that its next lease would take, `(index, bytes it kept at its last exit)`,
    /// which the charge does not net (its kind has no warm terms to net it by): evidence the charge leaves uncounted.
    pub warm_beside: Option<(u64, u64)>,
}

fn evidence(source: EvidenceSource, slot_or_attempt: Option<String>) -> Evidence {
    Evidence { source, covered_through_ms: None, slot_or_attempt }
}

#[cfg(test)]
thread_local! {
    /// How many decisions this thread computed: placement runs on the caller's thread, so a test reads its own.
    static DECIDE_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn decide_calls() -> u64 { DECIDE_CALLS.with(std::cell::Cell::get) }

/// When enough is forecast to free: the first end (epoch ms) at which `releases` (each a running job's forecast end and
/// what that end frees), taken in end order, have freed `deficit`; `None` when they never do.
pub(crate) fn release_at(deficit: u64, mut releases: Vec<(u64, u64)>) -> Option<u64> {
    releases.sort_unstable();
    let mut freed = 0u64;
    releases.into_iter().find_map(|(at, frees)| { freed = freed.saturating_add(frees); (freed >= deficit).then_some(at) })
}

/// One admission decision for `job` on `node` at `snapshot_seq`, composed from the operands the live paths judged
/// (`CpuTerms`, `MemTerms`, `DiskTerms`; a side that is None is not judged). Every blocker is kept. `release_at` forecasts
/// when a blocker's deficit frees (its resource, its kind and the amount short, in the resource's unit) from the running
/// jobs' expected ends; it is asked only for a deficit those ends can free, and a blocker it has no forecast for keeps None.
pub(crate) fn decide(job: &str, node: &str, snapshot_seq: u64, cpu: Option<&CpuTerms>, mem: Option<&MemTerms>, disk: Option<&DiskTerms>,
    release_at: &dyn Fn(Resource, BlockerKind, u64) -> Option<u64>) -> AdmissionDecision {
    #[cfg(test)]
    DECIDE_CALLS.with(|c| c.set(c.get() + 1));
    let mut d = AdmissionDecision::new(job, node, snapshot_seq);
    let block = |d: &mut AdmissionDecision, resource: Resource, kind: BlockerKind, need: u64, have: u64, forecast: bool| {
        let release_at_ms = if forecast && have < need { release_at(resource, kind, need - have) } else { None };
        d.block(Blocker { resource, kind, need, have, release_at_ms });
    };
    if let Some(c) = cpu {
        let least = u64::from(c.min_cores) * 1000;
        let g = &c.charge.grants;
        match c.charge.busy_cores {
            None => block(&mut d, Resource::Cpu, BlockerKind::EvidenceMissing, least, 0, false),
            Some(_) => {
                // The grants the reading does not cover take their whole width beside this job's least, unless the rule
                // already took every grant off the room.
                let need = if c.grants_counted { least } else { g.unpaid().saturating_add(least) };
                let have = ((c.room_seen + 1e-9).floor().max(0.0) * 1000.0) as u64;
                if need > have { block(&mut d, Resource::Cpu, BlockerKind::Short, need, have, true); }
            }
        }
        let guaranteed = g.guaranteed_min().saturating_add(least);
        let capacity = u64::from(c.schedulable) * 1000;
        if guaranteed > capacity { block(&mut d, Resource::Cpu, BlockerKind::GuaranteeBroken, guaranteed, capacity, true); }
        d.cpu = Some(c.charge.clone());
    }
    if let Some(m) = mem {
        d.mem = Some(MemCharge { charge: Charge::new(m.need, 0, m.floor, evidence(m.source, None)) });
        match m.live_free {
            None => if m.need > 0 { block(&mut d, Resource::Memory, BlockerKind::EvidenceMissing, m.need, 0, false) },
            Some(free) => {
                if free < m.free_need { block(&mut d, Resource::Memory, BlockerKind::Short, m.free_need, free, true); }
                if m.over_slice {
                    block(&mut d, Resource::Memory, BlockerKind::Ceiling, m.need.saturating_add(m.claims_whole), m.slice_budget.unwrap_or(0), true);
                }
            }
        }
    }
    if let Some(k) = disk {
        let gross = k.claim.claim.max(k.claim.unpaid);
        // A prior is never a sample: nothing it names is covered, whatever slot it was placed over.
        let covered = if k.source == EvidenceSource::Prior { 0 } else { gross - k.claim.unpaid };
        // A warm slot of its repo the charge leaves uncounted is named beside it, never credited.
        let beside = k.warm_beside.filter(|_| k.source != EvidenceSource::WarmReuse);
        let slot = beside.map(|(s, held)| format!("slot {s} kept {held} bytes, not counted")).or_else(|| k.slot.clone());
        let charge = Charge::new(gross, covered, k.keep, evidence(k.source, slot));
        let unpaid = charge.unpaid();
        let slot_now = k.claim.slot_now.or(beside.map(|(_, held)| held));
        d.disk = Some(DiskCharge { charge, claim: Some((k.claim.claim, k.claim.high_water, slot_now, k.claim.unpaid)) });
        match k.free {
            None => if k.unread || unpaid > 0 { block(&mut d, Resource::Disk, BlockerKind::EvidenceMissing, unpaid, 0, false) },
            Some(free) => {
                let beside = unpaid.saturating_add(k.others).saturating_add(k.keep);
                let short = beside.max(k.placement_floor);
                // A release of the claims beside it lowers `beside`; it never lifts the placement floor.
                if free < short { block(&mut d, Resource::Disk, BlockerKind::Short, short, free, k.placement_floor <= free); }
                let guarded = beside.saturating_add(k.reserve);
                if k.reserve > 0 && free < guarded { block(&mut d, Resource::Disk, BlockerKind::GuaranteeBroken, guarded, free, false); }
                let pinned = guarded.saturating_add(k.pin_hold);
                if k.pin_hold > 0 && free < pinned { block(&mut d, Resource::Disk, BlockerKind::GuaranteeBroken, pinned, free, false); }
            }
        }
    }
    d
}

/// One disagreement class between the live path and the decision: which resource, and which way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Disagreement {
    /// The live path admitted; the decision would block (named resource).
    LiveAdmitsDecisionBlocks(Resource),
    /// The live path refused; the decision would admit.
    LiveRefusesDecisionAdmits,
}

/// Shadow mode's record: counts per disagreement class and at most `examples_per_class` example decisions per class.
/// Recording is O(1) amortized and is never called under `ChargeModel::Live`.
#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct ShadowLedger {
    pub agreed: u64,
    pub counts: std::collections::BTreeMap<Disagreement, u64>,
    pub examples: std::collections::BTreeMap<Disagreement, Vec<AdmissionDecision>>,
    examples_per_class: usize,
    // This earlier bar can disagree before any resource decision is made. Never count it as an admit.
    runq_burst_count: u64,
    runq_burst_examples: Vec<Value>,
}

impl ShadowLedger {
    pub(crate) fn record_runq_burst(&mut self, example: impl FnOnce() -> Value) {
        self.runq_burst_count += 1;
        if self.runq_burst_examples.len() < self.examples_per_class { self.runq_burst_examples.push(example()); }
    }

    pub(crate) fn new(examples_per_class: usize) -> Self { Self { examples_per_class, ..Self::default() } }

    /// Compare one job, node and snapshot. A live admit can disagree on several resources;
    /// count each once even when both a shortfall and a guarantee block the same resource.
    pub(crate) fn record(&mut self, live_admitted: bool, decision: &AdmissionDecision) {
        if live_admitted == decision.admit() {
            self.agreed += 1;
        } else if !live_admitted {
            self.record_class(Disagreement::LiveRefusesDecisionAdmits, decision);
        } else {
            for resource in [Resource::Cpu, Resource::Memory, Resource::Disk] {
                if decision.blockers().iter().any(|b| b.resource == resource) {
                    self.record_class(Disagreement::LiveAdmitsDecisionBlocks(resource), decision);
                }
            }
        }
    }

    fn record_class(&mut self, class: Disagreement, decision: &AdmissionDecision) {
        *self.counts.entry(class).or_default() += 1;
        let kept = self.examples.entry(class).or_default();
        if kept.len() < self.examples_per_class { kept.push(decision.clone()); }
    }

    /// The ledger as `fab status --json` shows it (admission_shadow). Its maps are keyed by class name: a class that names a
    /// resource serializes as an object, which is no JSON object key.
    pub(crate) fn doc(&self) -> Value {
        fn name(class: &Disagreement) -> String {
            match class {
                Disagreement::LiveAdmitsDecisionBlocks(r) => format!("live_admits_decision_blocks.{}", match r {
                    Resource::Cpu => "cpu", Resource::Memory => "memory", Resource::Disk => "disk",
                }),
                Disagreement::LiveRefusesDecisionAdmits => "live_refuses_decision_admits".to_owned(),
            }
        }
        let counts: serde_json::Map<String, Value> = self.counts.iter().map(|(c, n)| (name(c), json!(n))).collect();
        let examples: serde_json::Map<String, Value> = self.examples.iter().map(|(c, d)| (name(c), json!(d))).collect();
        json!({ "agreed": self.agreed, "examples_per_class": self.examples_per_class, "counts": counts, "examples": examples,
            "runq_burst": { "count": self.runq_burst_count, "examples": self.runq_burst_examples } })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    /// A memory refusal in the shape live records it: "memory_admission: node-a has 3000 MB free, under this job's 8 GB
    /// + the 8 GB free-RAM floor".
    fn mem_short() -> MemTerms {
        MemTerms { need: 8 * GIB, source: EvidenceSource::Learned, live_free: Some(3000 << 20), floor: 8 * GIB, free_need: 16 * GIB,
            over_slice: false, claims_whole: 0, slice_budget: None }
    }

    fn disk_short(source: EvidenceSource) -> DiskTerms {
        DiskTerms { claim: DiskClaim { claim: 30 * GIB, high_water: None, slot_now: None, unpaid: 30 * GIB }, source, slot: None,
            free: Some(84 * GIB), unread: false, others: 727 * GIB / 10, keep: 11 * GIB, placement_floor: 42 * GIB, reserve: 0, pin_hold: 0,
            warm_beside: None }
    }

    fn no_release(_: Resource, _: BlockerKind, _: u64) -> Option<u64> { None }

    #[test]
    fn a_disk_and_a_memory_refusal_on_one_node_are_both_blockers() {
        let d = decide("job_a", "node-a", 9, None, Some(&mem_short()), Some(&disk_short(EvidenceSource::Learned)), &no_release);
        assert!(!d.admit());
        let kinds: Vec<_> = d.blockers().iter().map(|b| (b.resource, b.kind)).collect();
        assert_eq!(kinds, vec![(Resource::Memory, BlockerKind::Short), (Resource::Disk, BlockerKind::Short)], "live stops at memory; the decision keeps both");
        assert_eq!((d.blockers()[0].need, d.blockers()[0].have), (16 * GIB, 3000 << 20));
        assert_eq!((d.blockers()[1].need, d.blockers()[1].have), (30 * GIB + 727 * GIB / 10 + 11 * GIB, 84 * GIB));
        let mem = d.mem.as_ref().expect("a memory charge");
        assert_eq!((mem.charge.gross(), mem.charge.covered(), mem.charge.guaranteed_min()), (8 * GIB, 0, 8 * GIB));
        let fits = MemTerms { live_free: Some(40 * GIB), ..mem_short() };
        let roomy = DiskTerms { free: Some(500 * GIB), ..disk_short(EvidenceSource::Learned) };
        assert!(decide("job_a", "node-a", 9, None, Some(&fits), Some(&roomy), &no_release).admit());
    }

    #[test]
    fn a_prior_charged_beside_an_uncounted_warm_slot_names_the_slot() {
        // Today's waits: a 24020 MB family prior charged while the repo's warm slot on the node held 20 GB.
        let k = DiskTerms { warm_beside: Some((1, 20 * GIB)), free: Some(40 * GIB), others: 0,
            claim: DiskClaim { claim: 24020 << 20, high_water: None, slot_now: None, unpaid: 24020 << 20 }, ..disk_short(EvidenceSource::Prior) };
        let d = decide("job_a", "node-a", 9, None, None, Some(&k), &no_release);
        assert_eq!(d.blockers().iter().map(|b| (b.resource, b.kind)).collect::<Vec<_>>(), vec![(Resource::Disk, BlockerKind::Short)]);
        let disk = d.disk.as_ref().expect("a disk charge");
        assert_eq!((disk.charge.evidence.source, disk.charge.covered()), (EvidenceSource::Prior, 0), "the prior stays a prior");
        assert_eq!(disk.charge.evidence.slot_or_attempt.as_deref(), Some("slot 1 kept 21474836480 bytes, not counted"), "{d:?}");
        assert_eq!(disk.claim.map(|c| c.2), Some(Some(20 * GIB)), "the slot it leaves uncounted sits beside the claim");
    }

    #[test]
    fn grants_counted_whole_are_not_charged_twice() {
        let charge = CpuCharge { grants: Charge::new(6000, 0, 2000, Evidence::unknown()), busy_cores: Some(3.0) };
        let whole = CpuTerms { charge: charge.clone(), min_cores: 2, room_seen: 2.0, schedulable: 8, grants_counted: true };
        assert!(decide("job_a", "node-a", 9, Some(&whole), None, None, &no_release).admit(), "the room already has the 6 granted cores off it");
        let seen = CpuTerms { grants_counted: false, ..whole };
        let d = decide("job_a", "node-a", 9, Some(&seen), None, None, &no_release);
        assert_eq!((d.blockers()[0].kind, d.blockers()[0].need, d.blockers()[0].have), (BlockerKind::Short, 8000, 2000), "uncovered grants beside the reading");
    }

    #[test]
    fn the_learned_leg_charges_unseen_elastic_grants_at_their_kinds_p75_only() {
        let charge = CpuCharge { grants: Charge::new(16_000, 4_000, 6_000, ev(EvidenceSource::Measured)), busy_cores: Some(20.0) };
        let terms = CpuTerms { charge, min_cores: 4, room_seen: 14.0, schedulable: 32, grants_counted: false };
        // Two unseen grants (12 cores unpaid): an elastic 8 whose kind used p75 2.3 (least 2), and a whole 4 with no figure.
        let unseen = [UnseenGrant { width: 8, guaranteed: 2, kind_p75: Some(2.3) }, UnseenGrant { width: 4, guaranteed: 4, kind_p75: None }];
        let learned = terms.with_learned(&unseen).expect("a learned figure");
        let g = &learned.charge.grants;
        assert_eq!((g.gross(), g.unpaid(), g.guaranteed_min(), g.evidence.source), (16_000, 2_300 + 4_000, 6_000, EvidenceSource::Learned));
        assert_eq!(learned.charge.busy_cores, Some(20.0), "the reading stands");
        let base = decide("job_a", "node-a", 9, Some(&terms), None, None, &no_release);
        let with = decide("job_a", "node-a", 9, Some(&learned), None, None, &no_release);
        assert_eq!((base.admit(), with.admit()), (false, true), "12 unseen + 4 > 14 free, 6.3 + 4 fits: a changed decision");
        let low = [UnseenGrant { kind_p75: Some(0.4), ..unseen[0] }, unseen[1]];
        assert_eq!(terms.with_learned(&low).expect("learned").charge.grants.unpaid(), 2_000 + 4_000, "never under its least");
        assert_eq!(terms.with_learned(&[unseen[1]]), None, "no learned figure, no learned leg");
        assert_eq!(CpuTerms { grants_counted: true, ..terms.clone() }.with_learned(&unseen), None, "grants counted whole are never taken off twice");
    }

    #[test]
    fn a_node_with_free_cores_and_a_short_disk_blocks_on_its_disk() {
        let charge = CpuCharge { grants: Charge::new(0, 0, 0, ev(EvidenceSource::Measured)), busy_cores: Some(28.0) };
        let cpu = CpuTerms { charge, min_cores: 4, room_seen: 100.0, schedulable: 128, grants_counted: false };
        let disk = DiskTerms { claim: DiskClaim { claim: 24340 << 20, high_water: None, slot_now: None, unpaid: 24340 << 20 },
            free: Some(51795 << 20), others: 32479 << 20, keep: 9 * GIB, placement_floor: 40 * GIB, ..disk_short(EvidenceSource::Prior) };
        let d = decide("job_a", "node-c", 9, Some(&cpu), None, Some(&disk), &no_release);
        assert_eq!(d.blockers().iter().map(|b| (b.resource, b.kind)).collect::<Vec<_>>(), vec![(Resource::Disk, BlockerKind::Short)]);
    }

    #[test]
    fn prior_evidence_is_never_covered() {
        let mut k = disk_short(EvidenceSource::Prior);
        k.claim = DiskClaim { claim: 40 * GIB, high_water: None, slot_now: Some(25 * GIB), unpaid: 15 * GIB };
        let d = decide("job_a", "node-a", 9, None, None, Some(&k), &no_release);
        let c = &d.disk.as_ref().expect("a disk charge").charge;
        assert_eq!((c.gross(), c.covered(), c.unpaid()), (40 * GIB, 0, 40 * GIB), "a prior is never a sample");
        assert_eq!(d.disk.as_ref().unwrap().claim, Some((40 * GIB, None, Some(25 * GIB), 15 * GIB)), "the claim is kept as judged");
        k.source = EvidenceSource::WarmReuse;
        let d = decide("job_a", "node-a", 9, None, None, Some(&k), &no_release);
        let c = &d.disk.as_ref().unwrap().charge;
        assert_eq!((c.gross(), c.covered(), c.unpaid()), (40 * GIB, 25 * GIB, 15 * GIB), "a warm slot covers what it holds");
    }

    #[test]
    fn reserves_are_guarantees_and_forecasts_come_only_from_running_ends() {
        let ends = |r: Resource, k: BlockerKind, deficit: u64| (r == Resource::Disk && k == BlockerKind::Short).then(|| release_at(deficit, vec![(9_000, 10 * GIB), (5_000, 25 * GIB)])).flatten();
        let d = decide("job_a", "node-a", 9, None, None, Some(&disk_short(EvidenceSource::Learned)), &ends);
        assert_eq!(d.blockers()[0].release_at_ms, Some(9_000), "29.7 GiB short frees once both claims beside it end");
        let reserved = DiskTerms { free: Some(150 * GIB), reserve: 48 * GIB, ..disk_short(EvidenceSource::Learned) };
        let d = decide("job_a", "node-a", 9, None, None, Some(&reserved), &ends);
        let kinds: Vec<_> = d.blockers().iter().map(|b| (b.kind, b.release_at_ms)).collect();
        assert_eq!(kinds, vec![(BlockerKind::GuaranteeBroken, None)], "the land reserve is a guarantee, with no invented release");
        let floored = DiskTerms { free: Some(30 * GIB), others: 0, claim: DiskClaim { claim: GIB, high_water: None, slot_now: None, unpaid: GIB }, ..disk_short(EvidenceSource::Declared) };
        let d = decide("job_a", "node-a", 9, None, None, Some(&floored), &ends);
        assert_eq!((d.blockers()[0].need, d.blockers()[0].release_at_ms), (42 * GIB, None), "a release of claims never lifts the placement floor");
        let unread = DiskTerms { free: None, unread: true, ..disk_short(EvidenceSource::Learned) };
        assert_eq!(decide("job_a", "node-a", 9, None, None, Some(&unread), &ends).blockers()[0].kind, BlockerKind::EvidenceMissing);
        assert_eq!(release_at(30, vec![(7, 10), (3, 10)]), None);
    }

    fn ev(source: EvidenceSource) -> Evidence { Evidence { source, covered_through_ms: Some(1), slot_or_attempt: None } }

    #[test]
    fn gross_is_always_covered_plus_unpaid_and_unknown_evidence_pays_nothing() {
        let c = Charge::new(100, 30, 10, ev(EvidenceSource::Measured));
        assert_eq!((c.gross(), c.covered(), c.unpaid(), c.guaranteed_min()), (100, 30, 70, 10));
        let over = Charge::new(100, 500, 0, ev(EvidenceSource::WarmReuse));
        assert_eq!((over.covered(), over.unpaid()), (100, 0));
        let unknown = Charge::new(100, 90, 0, Evidence::unknown());
        assert_eq!((unknown.covered(), unknown.unpaid()), (0, 100), "missing evidence is never free");
    }

    #[test]
    fn admit_is_derived_from_blockers_and_every_blocker_is_kept() {
        let mut d = AdmissionDecision::new("job_a", "nodea", 7);
        assert!(d.admit());
        assert_eq!(d.clears_at_ms(), None);
        d.block(Blocker { resource: Resource::Disk, kind: BlockerKind::Short, need: 50, have: 10, release_at_ms: Some(2_000) });
        d.block(Blocker { resource: Resource::Cpu, kind: BlockerKind::Short, need: 8, have: 2, release_at_ms: Some(5_000) });
        assert!(!d.admit());
        assert_eq!(d.blockers().len(), 2);
        assert_eq!(d.clears_at_ms(), Some(5_000));
        d.block(Blocker { resource: Resource::Memory, kind: BlockerKind::EvidenceMissing, need: 1, have: 0, release_at_ms: None });
        assert_eq!(d.clears_at_ms(), None, "a blocker with no forecast leaves no clear time");
    }

    #[test]
    fn charge_model_parses_and_anything_else_is_live() {
        assert_eq!(ChargeModel::parse("shadow"), ChargeModel::Shadow);
        assert_eq!(ChargeModel::parse(" unified "), ChargeModel::Unified);
        assert_eq!(ChargeModel::parse("live"), ChargeModel::Live);
        assert_eq!(ChargeModel::parse("bogus"), ChargeModel::Live);
        assert_eq!(ChargeModel::default(), ChargeModel::Live);
    }

    #[test]
    fn shadow_ledger_counts_classes_and_bounds_examples() {
        let mut l = ShadowLedger::new(1);
        let ok = AdmissionDecision::new("a", "nodea", 1);
        let mut blocked = AdmissionDecision::new("b", "nodea", 1);
        blocked.block(Blocker { resource: Resource::Disk, kind: BlockerKind::Short, need: 2, have: 1, release_at_ms: None });
        l.record(true, &ok);
        l.record(false, &blocked);
        l.record(false, &ok);
        l.record(false, &ok);
        l.record(true, &blocked);
        assert_eq!(l.agreed, 2);
        assert_eq!(l.counts[&Disagreement::LiveRefusesDecisionAdmits], 2);
        assert_eq!(l.counts[&Disagreement::LiveAdmitsDecisionBlocks(Resource::Disk)], 1);
        assert_eq!(l.examples[&Disagreement::LiveRefusesDecisionAdmits].len(), 1, "examples are bounded per class");
    }
}
