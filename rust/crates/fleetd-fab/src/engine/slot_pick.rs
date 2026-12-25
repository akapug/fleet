//! Which warm slot a job's lease will take, as far as placement can say it before the runner does (node_runner _ct_order).

use super::*;

/// Whether a job is charged by the slots its lease will choose among, not by the lowest free ones (fabd.json
/// policy, or a live config.set).
pub(crate) const SLOT_PICK_WARM: &str = "placement.slot_pick_warm";

/// The slots of `free` the next lease takes one of, as the runner orders them: those holding at least `pct` percent of the
/// fullest. None unless one is left for it once every of the `ahead` jobs whose slot is not read yet took one of them too.
/// Taking the `ahead` fullest slots drops the runner's `most` to the `(ahead + 1)`-th fullest, widening its `>= pct%` group
/// to every slot holding at least `pct` percent of that lower `most`.
pub(super) fn surely_warm(free: &[u64], ahead: usize, idle: &compiler_use::IdleSlots, pct: u64) -> Option<Vec<u64>> {
    let held = |slot: &u64| idle.bytes.get(slot).copied().filter(|&b| b > 0);
    let mut sizes: Vec<u64> = free.iter().filter_map(held).collect();
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    let most = *sizes.first()?;
    let top_warm = sizes.iter().filter(|&&b| u128::from(b) * 100 >= u128::from(most) * u128::from(pct)).count();
    if top_warm <= ahead { return None; }
    let floor_most = sizes[ahead];
    Some(free.iter().copied().filter(|s| held(s).is_some_and(|b| u128::from(b) * 100 >= u128::from(floor_most) * u128::from(pct))).collect())
}

impl JobEngine {
    /// The percent `surely_warm` reads by; None with placement.slot_pick_warm off, or where the runner takes the lowest free
    /// slot whatever it holds (job.target_slot_closest_s 0).
    pub(super) fn warm_pick_pct(&self, snap: &StoreSnapshot) -> Option<u64> {
        let on = self.live_setting(snap, SLOT_PICK_WARM).and_then(Value::as_bool).unwrap_or(false);
        (on && node_runner::slots_go_closest_first(&self.config)).then(|| node_runner::slot_closest_min_pct(&self.config))
    }
}

#[cfg(test)]
mod tests {
    use super::{active_job_index_tests::*, *};

    /// danger: refusal: jobs wait or go to slower nodes for the disk of a cold build beside slots that are warm.
    #[test]
    fn a_free_slot_never_made_takes_no_credit_from_a_job_that_will_get_a_warm_one() {
        // One job of the repo runs on the node, its slot not read yet; the node's idle slots are read, slot 0 never made.
        let slots = |idle: &[(u64, u64)], on: bool| {
            let mut snap = StoreSnapshot::new("dom", 1, "inst".into());
            snap.settings.insert(SLOT_PICK_WARM.into(), json!(on));
            let mut other = make_job("other", "p", "builder", JobState::Running, Some("n"), 1);
            other.extra.insert("compiler_use".into(), json!("rust"));
            snap.jobs.insert(other.job_id.clone(), other);
            let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore::new(snap, Arc::new(AtomicBool::new(false))))));
            let engine = JobEngine::new(test_config("slot-pick"), Arc::clone(&store), Arc::new(NoopExecutor));
            let idle = compiler_use::IdleSlots { at_ms: 1, bytes: idle.iter().copied().collect() };
            let guard = store.lock().unwrap();
            let next = make_job("next", "p", "builder", JobState::Accepted, None, 1);
            engine.next_slots(guard.snapshot(), "next", &JobEngine::slot_key(&next), "n", 5, Some(&idle)).unwrap()
        };
        assert_eq!(slots(&[(1, 20), (2, 3), (4, 10)], true), [1, 4], "one of the two is left, whichever the other job took");
        assert_eq!(slots(&[(1, 20), (2, 3), (4, 10)], false), [0, 1], "as before with the setting off");
        assert_eq!(slots(&[(1, 20), (2, 3)], true), [0, 1], "the other job may take the only warm one");
    }

    /// danger: stuck: every job on a node fails at once when a same-second burst undercharges refill after J1 leases the fullest slot and drops _ct_order's `most` for J2..Jk.
    #[test]
    fn surely_warm_accounts_for_most_dropping_when_earlier_jobs_lease_fullest_slots() {
        let gib = 1u64 << 30;
        let idle = compiler_use::IdleSlots {
            at_ms: 1,
            bytes: [(1, 10 * gib), (2, 10 * gib), (3, 10 * gib), (4, 20 * gib), (5, 5 * gib), (6, 5 * gib), (7, 5 * gib)].into_iter().collect(),
        };
        let free: Vec<u64> = (0..8).collect();
        assert_eq!(surely_warm(&free, 0, &idle, 50), Some(vec![1, 2, 3, 4]), "first job sees most=20G, so 5G slots are excluded");
        assert_eq!(surely_warm(&free, 1, &idle, 50), Some(vec![1, 2, 3, 4, 5, 6, 7]), "after J1 takes 20G, most drops to 10G and _ct_order admits 5G slots");
        assert_eq!(surely_warm(&free, 3, &idle, 50), Some(vec![1, 2, 3, 4, 5, 6, 7]), "fourth job still has a warm slot left and may pick a 5G slot");
        assert_eq!(surely_warm(&free, 4, &idle, 50), None, "all 4 top-warm slots could be taken ahead of the fifth job");
    }
}
