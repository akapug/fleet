//! Where the Cargo target of a job goes whose room placement put on its node's overflow volume.

use serde_json::{json, Value};

use crate::compiler_use::{self, WarmNeed};

/// The longest a spilled land gate's run waits for a warm target slot when none is free, in place on the hot store or on
/// the overflow volume (fabd.json policy, or a live config.set): past it the gate builds cold in its room, saying so.
/// Stamped on the attempt at placement (SpillTarget), so a rebuilt request reads the wait its placement said.
pub const SPILL_WARM_WAIT_S: &str = "placement.spill_warm_wait_s";
/// placement.spill_warm_wait_s as fabd ships it.
pub const DEFAULT_SPILL_WARM_WAIT_S: u64 = 300;
/// Whether a spilled job that is not land work may take a warm target slot standing idle (SpillTarget::Idle; fabd.json
/// policy, or a live config.set). Off, it builds cold in its room.
pub const SPILL_IDLE_WARM: &str = "placement.spill_idle_warm";
/// placement.spill_idle_warm as fabd ships it.
pub const DEFAULT_SPILL_IDLE_WARM: bool = true;
/// Whether a spilled job whose arm takes no slot of the hot store counts as holding none (JobEngine::next_slots; fabd.json
/// policy, or a live config.set). Ships off: it counts as one not read yet for as long as it runs.
pub const SPILL_FREES_SLOT: &str = "placement.spill_frees_slot";

/// What the hot store refused a spilled job on, in bytes, kept beside its volume (SCRATCH_VOLUME_KEY `refused`): its need
/// there, over a warm slot when one was credited, the free space, what running jobs claimed, and the land reserve and keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HotRefused { pub(super) need: u64, pub(super) free: u64, pub(super) claimed: u64, pub(super) reserve: u64, pub(super) keep: u64 }

impl HotRefused {
    pub(super) fn keep_on(self, job: &mut crate::store::JobRecord) {
        let Self { need, free, claimed, reserve, keep } = self;
        if let Some(doc) = job.extra.get_mut(super::SCRATCH_VOLUME_KEY) {
            doc["refused"] = json!({ "need_bytes": need, "free_bytes": free, "claimed_bytes": claimed, "reserve_bytes": reserve, "keep_bytes": keep });
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpillTarget {
    /// Not a warm target, or not land work with placement.spill_idle_warm off: it builds in its room on the overflow volume (a
    /// stamp from before this arm too).
    Cold,
    /// Not land work: a warm slot of its repo that stands idle, else cold in its room at once. In place on the hot store only
    /// a slot holding at least `held` bytes (0: none there), its growth or refill from that `hot_bytes`, charged to the hot
    /// store; else one already on the overflow volume.
    Idle { hot_bytes: u64, held: u64 },
    /// Land work whose repo has a warm slot holding bytes on the hot store, and the hot store holds the slot's growth beside
    /// its keep and claims: it leases a slot in place there (`hot_bytes`, the larger of its growth and its refill to full from
    /// the `held` bytes placement read in it, charged to the hot store; the runner takes no slot holding less), else a
    /// slot on the overflow volume, waiting up to `wait_s` (placement.spill_warm_wait_s) for either, then cold.
    InPlace { hot_bytes: u64, wait_s: u64, held: u64 },
    /// Land work with no slot it can grow in place on the hot store: a warm slot on the overflow volume, leased or made up
    /// to the same cap (job.target_slots_max), waiting up to `wait_s` for one, then cold.
    Overflow { wait_s: u64 },
}

impl SpillTarget {
    pub(super) fn doc(self) -> Value {
        match self {
            Self::Cold => json!({ "target": "cold" }),
            Self::Idle { hot_bytes, held } => json!({ "target": "idle", "hot_bytes": hot_bytes, "held": held }),
            Self::InPlace { hot_bytes, wait_s, held } => json!({ "target": "in_place", "hot_bytes": hot_bytes, "wait_s": wait_s, "held": held }),
            Self::Overflow { wait_s } => json!({ "target": "overflow", "wait_s": wait_s }),
        }
    }

    /// The stamp's arm; a stamp with none (placed before the arms) is Cold, as it ran then.
    pub(super) fn read(tag: &Value) -> Self {
        let n = |k: &str| tag.get(k).and_then(Value::as_u64).unwrap_or(0);
        match tag.get("target").and_then(Value::as_str) {
            Some("in_place") => Self::InPlace { hot_bytes: n("hot_bytes"), wait_s: n("wait_s"), held: n("held") },
            Some("overflow") => Self::Overflow { wait_s: n("wait_s") },
            Some("idle") => Self::Idle { hot_bytes: n("hot_bytes"), held: n("held") },
            _ => Self::Cold,
        }
    }

    /// Whether an attempt placed so may hold a warm slot of the hot store. `elsewhere`: its target was read, and is
    /// no hot slot. A land gate may still be waiting for one; an ordinary job takes one at once or never.
    pub(super) fn may_hold_hot_slot(self, elsewhere: bool) -> bool {
        match self {
            Self::Cold | Self::Overflow { .. } => false,
            Self::Idle { held, .. } => held > 0 && !elsewhere,
            Self::InPlace { .. } => true,
        }
    }

    /// The runner's word for a warm arm (node_runner INTERNAL_SPILL_TARGET_ENV): `in_place <wait s> <held bytes>` (the
    /// runner leases in place only a slot holding at least that much under its lock), `overflow <wait s>` or `idle <held bytes>`.
    pub(super) fn runner_word(self) -> Option<String> {
        match self {
            Self::Cold => None,
            Self::InPlace { wait_s, held, .. } => Some(format!("in_place {wait_s} {held}")),
            Self::Overflow { wait_s } => Some(format!("overflow {wait_s}")),
            Self::Idle { held, .. } => Some(format!("idle {held}")),
        }
    }

    /// The placement note's words for the arm a spilled Rust job's warm target takes (`slot`: the hot slot it was judged
    /// over, scratch_by_host).
    pub(super) fn words(self, slot: Option<WarmNeed>) -> String {
        let wait = |w: u64| format!("with none free it waits up to placement.spill_warm_wait_s {w} s, then builds cold in its room");
        match self {
            Self::Cold => format!("its Cargo target builds cold in its room there: {SPILL_IDLE_WARM} is off, so only land work keeps a warm target when its room spills"),
            Self::Idle { hot_bytes, held } => {
                let hot = if held > 0 {
                    format!("in place on the hot store when it holds at least {} MB (its {} MB growth charged there), else ", held / compiler_use::MIB, hot_bytes.div_ceil(compiler_use::MIB))
                } else { String::new() };
                format!("its Cargo target: an idle warm slot of its repo, {hot}on the overflow volume; with none idle it builds cold in its room at once ({SPILL_IDLE_WARM})")
            }
            Self::InPlace { hot_bytes, wait_s, .. } => format!(
                "its Cargo target: a warm slot of its repo leased in place on the hot store{} (its {} MB growth charged there), else a warm slot of its repo on the overflow volume; {}",
                slot.map(|w| format!(" (slot {} held {} MB at its last exit)", w.slot, w.held / compiler_use::MIB)).unwrap_or_default(),
                hot_bytes.div_ceil(compiler_use::MIB), wait(wait_s)),
            Self::Overflow { wait_s } => format!(
                "its Cargo target: a warm slot of its repo on the overflow volume, leased or made up to job.target_slots_max (no slot of its repo it can grow in place on the hot store); {}",
                wait(wait_s)),
        }
    }
}

impl super::JobEngine {
    /// What each idle warm slot of `job`'s repo on `host`'s hot store holds, as its probe read them, least first; None
    /// when it read none beside its free space.
    pub(super) fn idle_folders(snap: &crate::store::StoreSnapshot, job: &crate::store::JobRecord, host: &str) -> Option<Vec<u64>> {
        let super::CargoTarget::Warm { repo_key, .. } = super::CargoTarget::for_job(job) else { return None };
        let idle = crate::probe::SlotNow::of(snap.nodes.get(host)?)?.idle?;
        let mut held: Vec<u64> = idle.iter().filter(|(name, &b)| b > 0 && name.strip_prefix(repo_key.as_str()).is_some_and(|n| n.starts_with('.'))).map(|(_, &b)| b).collect();
        held.sort_unstable();
        Some(held)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_spilled_job_in_its_own_room_hides_no_warm_slot_from_the_next() {
        use crate::engine::{active_job_index_tests::*, *};
        let next = make_job("next", "p", "builder", JobState::Accepted, None, 1);
        let slots = |spill: SpillTarget, read: Option<&str>, on: bool| {
            let mut snap = StoreSnapshot::new("dom", 1, "inst".into());
            snap.settings.insert(SPILL_FREES_SLOT.into(), json!(on));
            let mut other = make_job("other", "p", "builder", JobState::Running, Some("n"), 1);
            other.extra.insert("compiler_use".into(), json!("rust"));
            let att = other.current_attempt_id.get_or_insert_with(|| "att-other".into()).clone();
            ScratchVolume::stamp(&mut other, &att, Some(spill));
            if let Some(kind) = read {
                let obs = DiskObservation { target_kind: kind.into(), ..DiskObservation::default() };
                other.extra.insert("disk_reading".into(), json!(DiskReading { attempt: att, at_ms: 1, received_ms: Some(1), obs, before: None }));
            }
            snap.jobs.insert(other.job_id.clone(), other);
            let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore::new(snap, Arc::new(AtomicBool::new(false))))));
            let engine = JobEngine::new(test_config("spill-holds-no-slot"), Arc::clone(&store), Arc::new(NoopExecutor));
            let guard = store.lock().unwrap();
            engine.next_slots(guard.snapshot(), "next", &JobEngine::slot_key(&next), "n", 1, None)
        };
        let (idle, in_place) = (SpillTarget::Idle { hot_bytes: 1, held: 1 }, SpillTarget::InPlace { hot_bytes: 1, wait_s: 1, held: 1 });
        for (spill, read) in [(SpillTarget::Cold, None), (SpillTarget::Overflow { wait_s: 1 }, None), (SpillTarget::Idle { hot_bytes: 0, held: 0 }, None), (idle, Some("room"))] {
            assert_eq!(slots(spill, read, true), Some(vec![0]), "{spill:?} holds no slot of the hot store");
            assert_eq!(slots(spill, read, false), None, "{spill:?} counted as before with the setting off");
        }
        // One that may have leased there, or waits to, still counts.
        for (spill, read) in [(idle, None), (in_place, None), (in_place, Some("room"))] { assert_eq!(slots(spill, read, true), None, "{spill:?} {read:?}"); }
    }
}
