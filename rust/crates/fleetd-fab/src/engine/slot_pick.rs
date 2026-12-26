//! Which warm slot a job's lease will take, as far as placement can say it before the runner does (node_runner _ct_order).

use super::*;

/// Whether a job is charged by the slots its lease will choose among, not by the lowest free ones (fabd.json
/// policy, or a live config.set).
pub(crate) const SLOT_PICK_WARM: &str = "placement.slot_pick_warm";

/// The slots of `free` the next lease takes one of, as the runner orders them: those holding at least `pct` percent of the
/// fullest. (It takes a smaller one only when that holds `pct` percent of the units this kind of build uses and more of them
/// than each of these, so the run writes less there than it is charged for here.) None unless one is left for it once every of the `ahead` jobs whose slot is not read yet took one of them too.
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
        let on = self.live_setting(snap, SLOT_PICK_WARM).and_then(Value::as_bool).unwrap_or(true);
        (on && node_runner::slots_go_closest_first(&self.config)).then(|| node_runner::slot_closest_min_pct(&self.config))
    }
}

/// The need of a job that finds no slot surely left for it, because the repo's slots on the node are leased or the
/// jobs that started just before may take what is idle: such a job gets one of them warm nearly always (it waits
/// for one up to job.target_slot_wait_max_s), and the smallest of those the runner picks among is what it is
/// charged over. One that is not read yet is backed by a margin its node keeps (`unsure_gave_up`, kept_for_one);
/// its lease, or its reading in a room of its own, then says what it is charged.
pub(super) fn likely_warm(terms: Option<compiler_use::SlotTerms>, slots: &crate::probe::SlotNow, repo_key: &str, pct: u64, ask: u64, cold: u64) -> Option<WarmNeed> {
    let ours = |name: &str| name.strip_prefix(repo_key).is_some_and(|rest| rest.is_empty() || rest.strip_prefix('.').is_some_and(|n| n.parse::<u64>().is_ok()));
    let idle = slots.idle.iter().flatten().filter(|(name, _)| ours(name)).map(|(_, &bytes)| bytes);
    let held: Vec<u64> = idle.chain(slots.held.iter().filter(|(name, _)| ours(name)).filter_map(|(_, attempt)| slots.slots.get(attempt).copied())).filter(|&b| b > 0).collect();
    let most = *held.iter().max()?;
    let held = held.into_iter().filter(|&b| u128::from(b) * 100 >= u128::from(most) * u128::from(pct)).min()?;
    Some(WarmNeed { need: terms?.need(ask, cold, held, held), slot: compiler_use::ANY_SLOT, held }).filter(|w| w.need < cold)
}

/// What a job placed on `likely_warm` was charged less than a cold build, until its lease or its room is read.
pub(super) fn unsure_gave_up(job: &JobRecord, leased: bool) -> u64 {
    let read = job.extra.get("disk_reading").and_then(|r| r.get("attempt")).and_then(Value::as_str);
    let net = job.extra.get("scratch_slot_net").filter(|n| n["slot"] == json!(compiler_use::ANY_SLOT));
    if leased || (read.is_some() && read == job.current_attempt_id.as_deref()) { return 0; }
    net.map_or(0, |n| n["cold_bytes"].as_u64().unwrap_or(0).saturating_sub(n["need_bytes"].as_u64().unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    use super::{active_job_index_tests::*, *};

    /// danger: lost-data: a node whose free space every job counts on fills, and every job on it fails.
    #[test]
    fn a_job_charged_over_a_slot_it_may_not_get_is_backed_until_it_is_read() {
        let mut job = make_job("next", "p", "builder", JobState::Running, Some("n"), 1);
        job.current_attempt_id = Some("att".into());
        JobEngine::claim_scratch_on(&mut job, "n", &BTreeMap::from([("n".to_owned(), WarmNeed { need: 4, slot: compiler_use::ANY_SLOT, held: 20 })]));
        job.extra.get_mut("scratch_slot_net").unwrap()["cold_bytes"] = json!(24);
        assert_eq!((unsure_gave_up(&job, false), unsure_gave_up(&job, true)), (20, 0));
        job.extra.insert("disk_reading".into(), json!({ "attempt": "att" }));
        assert_eq!(unsure_gave_up(&job, false), 0, "its own reading says what it holds");
    }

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
            let idle = compiler_use::IdleSlots { at_ms: 1, bytes: idle.iter().copied().collect(), ..Default::default() };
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
            ..Default::default()
        };
        let free: Vec<u64> = (0..8).collect();
        assert_eq!(surely_warm(&free, 0, &idle, 50), Some(vec![1, 2, 3, 4]), "first job sees most=20G, so 5G slots are excluded");
        assert_eq!(surely_warm(&free, 1, &idle, 50), Some(vec![1, 2, 3, 4, 5, 6, 7]), "after J1 takes 20G, most drops to 10G and _ct_order admits 5G slots");
        assert_eq!(surely_warm(&free, 3, &idle, 50), Some(vec![1, 2, 3, 4, 5, 6, 7]), "fourth job still has a warm slot left and may pick a 5G slot");
        assert_eq!(surely_warm(&free, 4, &idle, 50), None, "all 4 top-warm slots could be taken ahead of the fifth job");
    }
}
