//! Finish estimates and holds used only when choosing among nodes.

use super::*;

/// The most a warm node's expected finish may pass the soonest one's and still be chosen (warm_places), live; 0: off.
pub(crate) const WARM_KIND_EXTRA_MAX_S: &str = "placement.warm_kind_extra_max_s";
pub(crate) const DEFAULT_WARM_KIND_EXTRA_MAX_S: u64 = 120;
/// How long after a kind's run on a node it still counts as warm there.
const WARM_KIND_AGE_MS: u64 = 3_600_000;

impl JobEngine {
    /// A release is waited for once: the cores the holders before it wait for there (promised_on) go to them, so it
    /// waits until its least is free beside them, on what is left after them. And a job holds once: its node and its
    /// end (`FinishHold`) are fixed when the hold is made, later rounds only keep it or give it up, and once it is
    /// spent the job starts where it can. `urgency` is the job's dispatch_urgency.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_hold(&self, snap: &StoreSnapshot, f: &FinishOf<'_>, lean: FamilyLean, full: &[(String, u32, u32, f64)], pick: &str, here_s: f64,
        min_cores: u32, needs: PlacementNeeds<'_>, urgency: (bool, usize), now: u64) -> Option<(String, FinishHold)> {
        let bound = snap.settings.get("placement.finish_wait_max_s").and_then(Value::as_u64).unwrap_or(self.config.finish_wait_max_s);
        if bound == 0 { return None; }
        let bound = bound.max((here_s / 4.0) as u64);
        let prior = snap.jobs.get(needs.exclude_key).and_then(FinishHold::of);
        if prior.as_ref().is_some_and(|h| h.until_ms <= now) { return None; }
        let limit_ms = now.saturating_add(bound.saturating_mul(1000)).min(prior.as_ref().map_or(u64::MAX, |h| h.until_ms));
        let mut best: Option<(f64, f64, &str, u32, u32)> = None;
        for (host, free, cap, speed) in full.iter().filter(|(host, ..)| prior.as_ref().is_none_or(|h| h.host == *host)) {
            let promised = self.promised_on(snap, host, needs.exclude_key, urgency, now);
            let Some((wait, freed)) = self.release_wait_s(snap, host, *free, min_cores.saturating_add(promised), *speed, needs.exclude_key, now as f64 / 1000.0) else { continue };
            if now.saturating_add((wait * 1000.0).round() as u64) > limit_ms { continue; }
            let cores = (freed - promised).min(*cap);
            let Some(there) = self.finish_wall_s(snap, f, lean, host, cores, *speed).map(|(w, _)| w + wait) else { continue };
            if there < here_s && best.is_none_or(|b| there < b.0) {
                best = Some((there, wait, host.as_str(), cores, promised));
            }
        }
        best.map(|(there, wait, host, cores, promised)| (format!(
            "finish_hold: holding for {host}: expected finish there in {} s ({} s until its running jobs free {cores} cores{}) against {} s on {pick} now; waited {} s, and holds at most {bound} s (placement.finish_wait_max_s, or a quarter of the run on {pick})",
            there.ceil(), wait.ceil(), if promised > 0 { format!(" beside the {promised} promised to jobs holding before it") } else { String::new() }, here_s.ceil(), needs.waited_s,
        ), prior.unwrap_or_else(|| FinishHold { host: host.to_owned(), since_ms: now, until_ms: limit_ms.min(now.saturating_add((wait.ceil() * 1000.0) as u64)) })))
    }

    /// The nodes among `finishes` (host, expected seconds) where this job builds warm and ends at most a bounded time
    /// after `soonest`: its kind ran there in the last hour (the wall samples) and a warm slot of its repo is surely
    /// free there (`PlacementNeeds::warm_on`). The bound is placement.warm_kind_extra_max_s (0: off), and at most half
    /// the spread of the kind's own kept walls: a kind whose runs all take alike has no cold build to avoid. Expected
    /// walls mix warm and cold runs of every slot, so without this 4 in 10 repeats left the node that held them.
    pub(super) fn warm_places(&self, snap: &StoreSnapshot, f: &FinishOf<'_>, needs: PlacementNeeds<'_>, finishes: &[(&str, f64)], soonest: f64, now: u64) -> BTreeSet<String> {
        let max = self.live_setting(snap, WARM_KIND_EXTRA_MAX_S).and_then(Value::as_u64).unwrap_or(DEFAULT_WARM_KIND_EXTRA_MAX_S);
        let Some(runs) = f.kind.filter(|_| max > 0).map(|kind| snap.wall_samples.of_kind(f.project, f.repo, kind)) else { return BTreeSet::new() };
        let (least, most) = runs.iter().fold((u64::MAX, 0), |(lo, hi), r| (lo.min(r.actual_ms), hi.max(r.actual_ms)));
        let extra = (most.saturating_sub(least) as f64 / 2000.0).min(max as f64);
        finishes.iter().filter(|&&(host, s)| s <= soonest + extra && needs.warm_on(host).is_some_and(|w| w.sure())
            && runs.on_node(host).any(|r| r.finished_ms.saturating_add(WARM_KIND_AGE_MS) >= now))
            .map(|&(host, _)| host.to_owned()).collect()
    }

    /// The placement note's name for the walls an expected finish read (finish_pool).
    pub(super) fn finish_pool_note(&self, snap: &StoreSnapshot, f: &FinishOf<'_>) -> String {
        match self.finish_pool(snap, f) {
            Some((WallPool::Kind(_), n)) => format!("its kind ({n} runs)"),
            Some((WallPool::Family(family), n)) => format!("its family `{family}`, its kind having {n} of placement.finish_runs_min {}", self.finish_runs_min(snap)),
            None => "no pool".to_owned(),
        }
    }

    /// Carried and executed rounds can have the same kind and tree. Price sharing a full node at the
    /// median of the long rounds only when they recur on that node. Mixing hosts or families could
    /// manufacture a spread on a cold host. Use the same grant and scaling as its ordinary median.
    pub(super) fn crowded_wall(&self, snap: &StoreSnapshot, f: &FinishOf<'_>, lean: FamilyLean, host: &str, cores: u32, middle: f64) -> Option<f64> {
        let runs = snap.wall_samples.of_kind(f.project, f.repo, f.kind?);
        let mut count = 0_usize;
        let mut long = Vec::new();
        for (_, wall, from, used) in self.finish_runs(runs.on_node(host)) {
            count += 1;
            let seconds = wall * Self::lean_ratio(lean, used, from, cores);
            if seconds > 10.0 * middle { long.push(seconds); }
        }
        (count >= self.finish_runs_min(snap) && long.len() >= count.div_ceil(4).max(2)).then(|| Self::median(long))
    }
}

#[cfg(test)]
mod tests {
    use super::{active_job_index_tests::{make_node, test_config, MemStore, NoopExecutor}, *};

    /// danger: reached-people: a person waits 15 minutes for a build that takes seconds on the node where its kind just ran.
    #[test]
    fn a_repeat_goes_where_its_kind_ran_warm_and_only_for_a_bounded_time_more() {
        let now = now_ms();
        let mut snap = StoreSnapshot::new("dom", 1, "inst".into());
        for host in ["quick", "warm"] { snap.nodes.insert(host.into(), make_node(host, 16)); }
        // The warm node's usual run is 50 s longer; the kind's kept walls spread from 4 s to 900 s.
        for (host, secs) in [("quick", 100), ("quick", 100), ("quick", 100), ("warm", 4), ("warm", 150), ("warm", 900)] {
            snap.wall_samples.push(serde_json::from_value::<WallSample>(json!({ "host": host, "project": "p", "repo": "r", "kind": "k", "actual_ms": secs * 1000, "finished_ms": now, "cores": 4 })).unwrap());
        }
        let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore::new(snap, Arc::new(AtomicBool::new(false))))));
        let engine = JobEngine::new(test_config("warm-place"), Arc::clone(&store), Arc::new(NoopExecutor));
        let slot = BTreeMap::from([("warm".to_owned(), WarmNeed { need: 0, slot: 0, held: 1 })]);
        let none = BTreeMap::new();
        let on = |held: &BTreeMap<String, WarmNeed>, max: u64, land: bool, priority: &str| {
            let mut guard = store.lock().unwrap();
            guard.snapshot_mut().settings.insert(WARM_KIND_EXTRA_MAX_S.into(), json!(max));
            let finish = FinishOf { project: "p", repo: "r", kind: Some("k"), family: None, tests: None, follow: false, wall_s: None, bound: false, retry: false };
            let needs = PlacementNeeds { finish: Some(finish), scratch_by_host: Some(held), ..PlacementNeeds::from_scratch(0, false) };
            match engine.place_among(&**guard, "a", 4, 4, None, false, &[], land, priority, needs).decision {
                PlacementDecision::Selected { host, .. } => host,
                PlacementDecision::Blocked(b) => b.reason,
            }
        };
        assert_eq!((on(&slot, 120, false, "p0"), on(&slot, 120, true, "normal")), ("quick".to_owned(), "quick".to_owned()), "urgent work takes the soonest finish");
        assert_eq!(on(&slot, 120, false, "normal"), "warm");
        assert_eq!(on(&slot, 0, false, "normal"), "quick", "off: the earliest expected finish");
        assert_eq!(on(&slot, 10, false, "normal"), "quick", "50 s more is past the bound");
        assert_eq!(on(&none, 120, false, "normal"), "quick", "no warm slot of the repo is free there: cleaned or leased");
    }
}
