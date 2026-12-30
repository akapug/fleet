//! What placement learns from finished runs, and what a restart keeps of it.

use super::active_job_index_tests::{make_job, make_node, test_config, MemStore, NoopExecutor};
use super::*;

const MINUTE: u64 = 60_000;
type Store = Arc<Mutex<Box<dyn FabStore>>>;

/// One 32-thread node read idle just now, and a kind placed within the p90 of its runs' use plus the learned margin.
fn engine_with(tag: &str, settings: &[(&str, Value)]) -> (JobEngine, Store) {
    let mut snap = StoreSnapshot::new("dom", 1, "inst".to_owned());
    for (k, v) in [(LEARNED_CLAIMS, json!(true)), (LEARNED_CLAIM_PRIOR_RUNS, json!(3))]
        .iter().chain(settings) { snap.settings.insert((*k).to_owned(), v.clone()); }
    snap.nodes.insert("node-a".into(), NodeRecord { measured_idle_pct: Some(100.0), measured_at_ms: Some(now_ms()), ..make_node("node-a", 32) });
    let store: Store = Arc::new(Mutex::new(Box::new(MemStore::new(snap, Arc::new(AtomicBool::new(false))))));
    (JobEngine::new(test_config(&format!("learned-history-{tag}")), Arc::clone(&store), Arc::new(NoopExecutor)), store)
}

fn ran(key: &KindKey, kind: &str, ago_ms: u64, used: f64) -> WallSample {
    WallSample { host: "node-a".into(), project: key.project.clone(), repo: key.repo.clone(), actual_ms: MINUTE, expected_ms: None,
        finished_ms: now_ms() - ago_ms, kind: Some(kind.to_owned()), family: key.family.clone(), cores: Some(8), used_cores: Some(used), memory_bytes: None }
}

/// What a job waited on is on its record while it waits, so a restart and a cancel keep it.
///
/// danger: lost-data: a cancelled or overtaken job's waits are read from nowhere else.
#[test]
fn a_job_that_never_started_says_what_it_waited_on_across_a_restart() {
    let (engine, store) = engine_with("waits", &[(crate::pass_overs::NOTE_S, json!(0))]);
    let mut full = make_job("full", "p", "root", JobState::Running, Some("node-a"), 32);
    full.extra.insert("cores_exact".into(), json!("it holds them"));
    for job in [full, make_job("waits", "p", "root", JobState::Accepted, None, 4)] {
        store.lock().unwrap().snapshot_mut().jobs.insert(job.job_id.clone(), job);
    }
    engine.mark_active_jobs_dirty();
    engine.dispatch_queued().unwrap();
    let waits = |of: &JobRecord| of.extra.get(crate::pass_overs::WAITED_ON_KEY).and_then(|w| w[0]["wait_s"].as_u64());
    {
        let mut guard = store.lock().unwrap();
        let job = guard.snapshot_mut().jobs.get_mut("waits").unwrap();
        assert_eq!(waits(job), Some(0), "{:?}", job.extra);
        for w in job.extra.get_mut(crate::pass_overs::WAITED_ON_KEY).unwrap().as_array_mut().unwrap() { w["wait_s"] = json!(500); }
    }
    let engine = JobEngine::new(test_config("learned-history-waits-again"), Arc::clone(&store), Arc::new(NoopExecutor));
    engine.dispatch_queued().unwrap();
    let ended = engine.cancel_job("waits").unwrap();
    assert_eq!(ended.state, JobState::Cancelled);
    assert!(waits(&ended).is_some_and(|s| s >= 500), "{:?}", ended.extra);
    assert!(crate::pass_overs::beside_room_s(&ended.extra[crate::pass_overs::WAITED_ON_KEY]) >= 500, "32 cores held, all read idle: {:?}", ended.extra);
}

fn seat_job(max: u32) -> JobRecord {
    let mut job = make_job("running", "p", "root", JobState::Running, Some("node-a"), max);
    job.min_cores = 1;
    job
}

/// Forty kinds end a run every 5 s for 3 h beside one kind that ran three times 2 h ago: fab still knows that kind's width.
/// The newest 512 runs of everything were the last 43 minutes.
#[test]
fn a_kind_seen_three_times_two_hours_ago_is_still_known_behind_three_hours_of_forty_kinds() {
    let (engine, store) = engine_with("rare", &[(LEARNED_CLAIM_PRIOR_RUNS, json!(0))]);
    let key = JobEngine::kind_key(&seat_job(8));
    let mut guard = store.lock().unwrap();
    for s in 0..2160u64 {
        let ago = 180 * MINUTE - s * 5000;
        if (720..723).contains(&s) { JobEngine::record_wall_sample(guard.snapshot_mut(), ran(&key, &key.kind, ago, 1.6), &engine.config); }
        JobEngine::record_wall_sample(guard.snapshot_mut(), ran(&key, &format!("other-{}", s % 40), ago, 3.0), &engine.config);
    }
    let known = engine.learned_width(guard.snapshot(), &key, 8, now_ms());
    // ceil(p90 1.6) + LEARNED_CLAIM_MARGIN_CORES (1, the constant that replaced placement.learned_claim_margin_cores):
    // the width a seat places within, 3, not the bare p90 of 2.
    assert_eq!(known.as_ref().map(|k| k.0), Some(3), "{known:?} from {} runs kept", guard.snapshot().wall_samples.iter().count());
}

/// The runs a placement reads do not grow with the runs kept: ten times the history, the same count.
#[test]
fn a_placement_reads_no_more_runs_from_ten_times_the_history() {
    let read = |runs: u64| {
        let (engine, store) = engine_with(&format!("cost-{runs}"), &[]);
        let req: SubmitRequest = serde_json::from_value(json!({ "project": "p", "repo": "r", "argv": ["cargo", "test"], "min_cores": 1, "max_cores": 8 })).unwrap();
        let key = JobEngine::submit_kind(&req);
        assert!(key.family.is_some());
        {
            let mut guard = store.lock().unwrap();
            for host in ["node-b", "node-c"] {
                guard.snapshot_mut().nodes.insert(host.into(), NodeRecord { measured_idle_pct: Some(100.0), ..make_node(host, 32) });
            }
            let keep = crate::run_history::Keep::of(&engine.config, guard.snapshot());
            for i in 0..runs {
                let host = ["node-a", "node-b", "node-c"][(i % 3) as usize];
                // Every fourth run is the job's own kind, the rest one-off kinds of its family.
                let kind = if i % 4 == 0 { key.kind.clone() } else { format!("one-off-{i}") };
                // Kept as a finished run is, without working the nodes' speeds out anew after each: that takes longer than a reading is good for.
                guard.snapshot_mut().wall_samples.record(WallSample { host: host.into(), ..ran(&key, &kind, (runs - i) * 1000, 2.0) }, &keep);
            }
            let kept = guard.snapshot().wall_samples.iter().count() as u64;
            assert!(kept > runs / 2, "{kept} of {runs} kept");
        }
        // Every node is read just before it is asked for, however long the lines above took.
        let place = || {
            for node in store.lock().unwrap().snapshot_mut().nodes.values_mut() { node.measured_at_ms = Some(now_ms()); }
            let placed = engine.preview_placement("root", &req, &[], 0);
            assert!(placed.is_ok(), "{placed:?}");
        };
        // The first placement after a run works the nodes' speeds out; every one after it reads them.
        place();
        let counter = Arc::clone(&store.lock().unwrap().snapshot().wall_samples.read);
        counter.store(0, Ordering::Relaxed);
        place();
        counter.load(Ordering::Relaxed)
    };
    let (few, many) = (read(600), read(6000));
    assert!(few > 0, "the placement read its kind's runs");
    assert_eq!(few, many, "runs read at 600 and 6,000 finished runs");
}
