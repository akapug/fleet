//! A job outlives its attempts, and an attempt's own late words (its end, its silence, its withdrawn launch) can arrive
//! after the job moved on. Each test here lets one arrive late or lets one store write fail.
use super::active_job_index_tests::{make_job, make_node, test_config, MemStore};
use super::*;
use crate::store::ZERO_HASH;

type Hook = Mutex<Option<Box<dyn FnOnce() + Send>>>;

/// An executor whose attempts launch and end when the test says so.
#[derive(Default)]
struct Gated {
    hold_prepare: AtomicBool,
    hold_execute: AtomicBool,
    prepared: Mutex<Vec<String>>,
    ended: Mutex<BTreeSet<String>>,
    on_snapshot: Hook,
    on_cancel: Hook,
    cancelled: Mutex<Vec<String>>,
}

impl Gated {
    fn end(&self, attempt: &str) { self.ended.lock().unwrap().insert(attempt.to_owned()); }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..12_000 {
        if done() { return; }
        thread::park_timeout(Duration::from_millis(5));
    }
    panic!("never came: {what}");
}

impl Executor for Gated {
    fn prepare(&self, req: &ExecutionRequest) -> Result<(), FabError> {
        self.prepared.lock().unwrap().push(req.attempt_id.clone());
        until("the launch", || !self.hold_prepare.load(Ordering::SeqCst));
        Ok(())
    }
    fn execute(&self, req: &ExecutionRequest) -> Result<ExecutionOutput, FabError> {
        until("the attempt's end", || !self.hold_execute.load(Ordering::SeqCst) || self.ended.lock().unwrap().contains(&req.attempt_id));
        let cancelled = self.cancelled.lock().unwrap().contains(&req.attempt_id);
        Ok(ExecutionOutput { exit_code: i32::from(cancelled), log_path: String::new(), cancelled, overrun: false, reserved_cpus: Vec::new(), cpu_s: None })
    }
    fn cancel_attempt(&self, attempt: &str) -> Result<bool, FabError> {
        self.cancelled.lock().unwrap().push(attempt.to_owned());
        if let Some(hook) = self.on_cancel.lock().unwrap().take() { hook(); }
        Ok(true)
    }
    fn resize_attempt(&self, _attempt: &str, cores: u32) -> Result<u32, FabError> { Ok(cores) }
    fn observe_attempt(&self, _attempt: &str) -> AttemptSight { AttemptSight::Seen(AttemptObservation::default()) }
    fn capture_attempt_snapshot(&self, _attempt: &str, _cap: usize, _why: &str) -> Option<Vec<u8>> {
        if let Some(hook) = self.on_snapshot.lock().unwrap().take() { hook(); }
        None
    }
}

struct Rig { engine: Arc<JobEngine>, store: Arc<Mutex<Box<dyn FabStore>>>, run: Arc<Gated>, fail_commit: Arc<AtomicBool> }

fn attempt(id: &str, job: &str, state: JobState) -> AttemptRecord {
    AttemptRecord {
        attempt_id: id.into(), job_id: job.into(), attempt_num: 1, host: "n".into(), cores: 2, state, exit_code: None,
        reason: None, log_path: None, started_ms: now_ms(), finished_ms: None, extra: BTreeMap::new(),
    }
}

fn rig(tag: &str, jobs: Vec<JobRecord>) -> Rig { rig_holding(tag, jobs, round_share::LOCK_HOLD_MAX_MS) }

/// A rig whose placement pass holds the store `hold_ms` at most before it lets go.
fn rig_holding(tag: &str, jobs: Vec<JobRecord>, hold_ms: u64) -> Rig {
    let mut snap = StoreSnapshot::new("dom", 1, "inst".into());
    snap.audit_head_hash = ZERO_HASH.to_owned();
    let mut node = make_node("n", 16);
    // Room for a kind no run has measured: each submit here is placed at once.
    (node.disk_total_bytes, node.memory_total_bytes, node.memory_available_bytes) = (4_096 * crate::BYTES_PER_GIB, 512 * crate::BYTES_PER_GIB, 500 * crate::BYTES_PER_GIB);
    snap.nodes.insert("n".into(), node);
    for job in jobs {
        if let Some(att) = &job.current_attempt_id { snap.attempts.insert(att.clone(), attempt(att, &job.job_id, job.state)); }
        snap.jobs.insert(job.job_id.clone(), job);
    }
    let fail_commit = Arc::new(AtomicBool::new(false));
    let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore::new(snap, Arc::clone(&fail_commit)))));
    let run = Arc::new(Gated::default());
    let mut cfg = test_config(tag);
    (cfg.job_silence_s, cfg.lock_hold_max_ms) = (1, hold_ms);
    cfg.client_keep_kinds = Vec::new();
    let mut engine = JobEngine::new(cfg, Arc::clone(&store), Arc::clone(&run) as Arc<dyn Executor>);
    engine.started_at_ms = 1_000;
    Rig { engine: Arc::new(engine), store, run, fail_commit }
}

fn a_workdir() -> Option<String> { Some(std::env::temp_dir().to_string_lossy().into_owned()) }

impl Rig {
    fn job(&self, id: &str) -> Option<JobRecord> { self.store.lock().unwrap().snapshot().jobs.get(id).cloned() }
    fn submit(&self, more: Value) -> Result<String, FabError> {
        let mut req = json!({ "project": "p", "repo": "r", "command": ["true"], "min_cores": 2, "max_cores": 2, "kind": "TEST", "scratch_bytes": 1u64 << 30, "memory_need_bytes": 8u64 << 30 });
        req.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        let mut req: SubmitRequest = serde_json::from_value(req).unwrap();
        req.workdir = a_workdir();
        let answer = self.engine.submit_job("alice", req)?;
        assert!(answer.get("queue.blocker").is_none(), "not placed: {answer}");
        Ok(answer["job"].as_str().unwrap().to_owned())
    }
    /// The jobs whose cores and memory placement still counts.
    fn claimants(&self) -> BTreeSet<String> {
        let _store = self.store.lock().unwrap();
        let memory = self.engine.memory_claims.lock().unwrap().memory_needs.keys().cloned().collect::<BTreeSet<_>>();
        memory.into_iter().chain(self.engine.grant_states.lock().unwrap().keys().cloned()).collect()
    }
    fn running(&self, id: &str) -> String {
        until("the job runs", || self.job(id).is_some_and(|j| j.state == JobState::Running));
        self.job(id).unwrap().current_attempt_id.unwrap()
    }
}

// danger: stuck: cores and memory are held by a job that does not exist, until a restart.
#[test]
fn a_submit_the_store_refused_leaves_no_claim() {
    let r = rig("submit-refused", Vec::new());
    r.fail_commit.store(true, Ordering::SeqCst);
    r.submit(json!({})).expect_err("the store refused the write");
    assert!(r.store.lock().unwrap().snapshot().jobs.is_empty());
    assert_eq!(r.claimants(), BTreeSet::new(), "a job that was never admitted holds memory and cores until a restart");
}

// danger: stuck: cores and memory of a superseded job are held until a restart.
#[test]
fn a_job_superseded_before_its_launch_gives_its_claim_back() {
    let r = rig("superseded", Vec::new());
    r.run.hold_prepare.store(true, Ordering::SeqCst);
    let old = r.submit(json!({ "supersede_key": "branch" })).unwrap();
    until("the first attempt prepares", || r.run.prepared.lock().unwrap().len() == 1);
    let new = r.submit(json!({ "supersede_key": "branch" })).unwrap();
    assert_eq!(r.job(&old).unwrap().state, JobState::Cancelled);
    r.run.hold_prepare.store(false, Ordering::SeqCst);
    until("the newer job ends", || r.job(&new).is_some_and(|j| j.state.is_terminal()));
    r.engine.join_attempts();
    assert_eq!(r.claimants(), BTreeSet::new(), "both jobs are over");
}

#[test]
fn a_job_asked_with_a_work_kind_runs_beside_one_asked_without_it() {
    let r = rig("work-kind-supersede", Vec::new());
    r.run.hold_prepare.store(true, Ordering::SeqCst);
    let plain = r.submit(json!({ "supersede_key": "branch" })).unwrap();
    until("the first attempt prepares", || r.run.prepared.lock().unwrap().len() == 1);
    let card = r.submit(json!({ "supersede_key": "branch", "work_kind_ask": "card" })).unwrap();
    assert_eq!(r.job(&plain).unwrap().state, JobState::Dispatched, "the job asked without the word was cancelled by the one asked with it");
    assert_eq!(r.job(&card).unwrap().state, JobState::Dispatched, "the job asked with the word was cancelled by the one asked without it");
    assert_ne!(r.job(&plain).unwrap().extra.get(crate::job_kinds::WORD_KEY), r.job(&card).unwrap().extra.get(crate::job_kinds::WORD_KEY));
    // Two alike still count once.
    let again = r.submit(json!({ "supersede_key": "branch" })).unwrap();
    assert_eq!(r.job(&plain).unwrap().state, JobState::Cancelled, "the same question asked twice was not superseded");
    assert_ne!(again, plain);
    r.run.hold_prepare.store(false, Ordering::SeqCst);
    r.engine.join_attempts();
}

// Without it: a running job's cores are given to others as if they were free.
#[test]
fn an_attempt_that_ends_late_leaves_its_jobs_next_attempt_its_claim() {
    let r = rig("late-end", Vec::new());
    r.run.hold_execute.store(true, Ordering::SeqCst);
    let id = r.submit(json!({})).unwrap();
    let first = r.running(&id);
    r.engine.set_maintenance("n", true, None).unwrap();
    r.engine.set_maintenance("n", false, None).unwrap();
    r.engine.dispatch_queued().unwrap();
    let second = r.running(&id);
    assert_ne!(first, second);
    r.run.end(&first);
    until("the first attempt ends", || r.store.lock().unwrap().snapshot().attempts[&first].exit_code.is_some());
    assert_eq!(r.job(&id).unwrap().state, JobState::Running);
    assert_eq!(r.claimants(), BTreeSet::from([id]), "its next attempt still runs on its claim");
    r.run.hold_execute.store(false, Ordering::SeqCst);
}

// Without it: a cancelled job runs again.
#[test]
fn maintenance_never_runs_a_job_its_owner_cancelled() {
    let r = rig("maint-cancel", vec![make_job("stopping", "p", "alice", JobState::CancelRequested, Some("n"), 2)]);
    r.engine.set_maintenance("n", true, None).unwrap();
    r.engine.set_maintenance("n", false, None).unwrap();
    r.engine.dispatch_queued().unwrap();
    assert_eq!(r.job("stopping").unwrap().state, JobState::CancelRequested, "a cancelled job went back to the queue");
}

// danger: stuck: a job waits in the queue for ever, never placed again.
#[test]
fn maintenance_charges_its_stop_to_none_of_the_tries() {
    let mut last = make_job("last-try", "p", "alice", JobState::Running, Some("n"), 2);
    last.workdir = a_workdir();
    let max = test_config("tries").max_job_attempts;
    last.attempt_count = max;
    let r = rig("maint-tries", vec![last]);
    r.engine.set_maintenance("n", true, None).unwrap();
    r.engine.set_maintenance("n", false, None).unwrap();
    r.engine.dispatch_queued().unwrap();
    let job = r.job("last-try").unwrap();
    assert_ne!(job.state, JobState::Accepted, "attempt_count {} of {max}: no pass ever places it again", job.attempt_count);
}

// danger: lost-data: the work of a running attempt is stopped for the silence of an earlier one.
#[test]
fn the_silence_stop_of_one_attempt_never_stops_the_next() {
    let r = rig("silence", vec![make_job("quiet", "p", "alice", JobState::Running, Some("n"), 2)]);
    let store = Arc::clone(&r.store);
    // Between the look and the stop the attempt ended and the job started again.
    *r.run.on_snapshot.lock().unwrap() = Some(Box::new(move || {
        let mut guard = store.lock().unwrap();
        let snap = guard.snapshot_mut();
        snap.attempts.insert("next".into(), attempt("next", "quiet", JobState::Running));
        snap.jobs.get_mut("quiet").unwrap().current_attempt_id = Some("next".into());
        guard.commit().unwrap();
    }));
    let now = now_ms();
    assert!(r.engine.silence_sweep(None, now).unwrap().0.is_empty());
    let stopped = r.engine.silence_sweep(None, now + 60_000).unwrap().0;
    assert!(r.run.on_snapshot.lock().unwrap().is_none(), "the first attempt was judged silent");
    let job = r.job("quiet").unwrap();
    assert_eq!((job.state, stopped), (JobState::Running, Vec::<String>::new()), "a stop judged on the first attempt hit the next one");
}

// danger: lost-data: a job is stopped though its caller is back.
#[test]
fn a_client_back_before_its_jobs_stop_keeps_the_job() {
    let lost = |id: &str| {
        let mut j = make_job(id, "p", "alice", JobState::Running, Some("n"), 2);
        j.extra.insert("custody".into(), json!("attached"));
        j
    };
    let r = rig("client-back", vec![lost("a-gone"), lost("b-back")]);
    // Both runs began longer ago than the grace, which a run has whole from its start.
    for id in ["a-gone", "b-back"] {
        let att = r.job(id).unwrap().current_attempt_id.expect("it runs");
        r.store.lock().unwrap().snapshot_mut().attempts.get_mut(&att).unwrap().started_ms = 1_000;
    }
    let engine = Arc::downgrade(&r.engine);
    // While the first job's node answers its stop, the second one's client follows it again.
    *r.run.on_cancel.lock().unwrap() = Some(Box::new(move || {
        engine.upgrade().unwrap().followers.lock().unwrap().insert("b-back".into(), (1, None));
    }));
    assert_eq!(r.engine.reap_client_lost().unwrap(), vec!["a-gone".to_owned()]);
    assert_eq!(r.job("b-back").unwrap().state, JobState::Running);
}

// Without it: a cancelled job is told as failed.
#[test]
fn a_launch_refused_late_leaves_a_cancelled_job_cancelled() {
    let mut job = make_job("gone", "p", "alice", JobState::Cancelled, Some("n"), 2);
    job.extra.insert("isolated_network".into(), json!("none"));
    job.extra.insert("executor".into(), json!("local"));
    let r = rig("late-refusal", vec![job.clone()]);
    let req = r.engine.execution_request(r.store.lock().unwrap().snapshot(), &job, "att-gone".into(), "n".into(), 2, None, LinkBounds::default());
    r.engine.spawn_attempt(req, false);
    r.engine.join_attempts();
    assert_eq!(r.job("gone").unwrap().state, JobState::Cancelled);
}

// danger: lost-data: the verdict of a finished run is lost.
#[test]
fn an_end_the_store_refused_once_is_written_again() {
    let r = rig("end-refused", Vec::new());
    r.run.hold_execute.store(true, Ordering::SeqCst);
    let id = r.submit(json!({})).unwrap();
    let att = r.running(&id);
    r.fail_commit.store(true, Ordering::SeqCst);
    r.run.end(&att);
    r.engine.join_attempts();
    let job = r.job(&id).unwrap();
    assert_eq!(job.state, JobState::Succeeded, "its verdict was lost with the one write, and no thread is left to end it");
    assert_eq!(r.store.lock().unwrap().snapshot().attempts[&att].state, JobState::Succeeded);
    assert_eq!(r.store.lock().unwrap().snapshot().wall_samples.iter().count(), 1, "the run is missing from the finished ones placement learns from");
    assert_eq!(r.claimants(), BTreeSet::new());
}

// danger: stuck: a job that never launched reads as dispatched for ever and holds its cores.
#[test]
fn a_refusal_the_store_refused_once_is_written_again() {
    let mut job = make_job("refused", "p", "alice", JobState::Dispatched, Some("n"), 2);
    job.extra.insert("isolated_network".into(), json!("none"));
    job.extra.insert("executor".into(), json!("local"));
    let r = rig("refusal-refused", vec![job.clone()]);
    let att = job.current_attempt_id.clone().unwrap();
    let req = r.engine.execution_request(r.store.lock().unwrap().snapshot(), &job, att.clone(), "n".into(), 2, None, LinkBounds::default());
    r.fail_commit.store(true, Ordering::SeqCst);
    r.engine.spawn_attempt(req, false);
    r.engine.join_attempts();
    assert_eq!(r.job("refused").unwrap().state, JobState::Failed, "it reads DISPATCHED on its node for ever: no sweep judges a job that never launched");
    assert_eq!(r.store.lock().unwrap().snapshot().attempts[&att].state, JobState::Failed);
    assert_eq!(r.claimants(), BTreeSet::new());
}

// danger: stuck: a command runs that no cancel can stop.
#[test]
fn a_launch_the_store_refused_once_is_written_again() {
    let r = rig("launch-refused", Vec::new());
    r.run.hold_prepare.store(true, Ordering::SeqCst);
    r.run.hold_execute.store(true, Ordering::SeqCst);
    let id = r.submit(json!({})).unwrap();
    until("the attempt prepares", || r.run.prepared.lock().unwrap().len() == 1);
    r.fail_commit.store(true, Ordering::SeqCst);
    r.run.hold_prepare.store(false, Ordering::SeqCst);
    until("the store refused the launch", || !r.fail_commit.load(Ordering::SeqCst));
    let runs = (0..600).any(|_| {
        thread::park_timeout(Duration::from_millis(5));
        r.job(&id).unwrap().state == JobState::Running
    });
    r.engine.cancel_job(&id).unwrap();
    let stopped = r.run.cancelled.lock().unwrap().clone();
    r.run.hold_execute.store(false, Ordering::SeqCst);
    r.engine.join_attempts();
    assert!(runs, "its command runs and the job reads DISPATCHED");
    assert_eq!(stopped.len(), 1, "a cancel stops the command that runs");
}

// danger: stuck: cores and memory of jobs back in the queue are held until a restart.
#[test]
fn a_pass_the_store_refused_between_two_jobs_leaves_no_claim() {
    let waiting = ["first", "second"].map(|id| {
        let mut j = make_job(id, "p", "alice", JobState::Accepted, None, 2);
        j.workdir = a_workdir();
        j.extra.insert("memory_need_bytes".into(), json!(8u64 << 30));
        j
    });
    // The pass lets go of the store after each job, and writes what it placed first.
    let r = rig_holding("pass-refused", waiting.into(), 0);
    r.fail_commit.store(true, Ordering::SeqCst);
    r.engine.dispatch_queued().expect_err("the store refused the first job's placement");
    assert_eq!(["first", "second"].map(|id| r.job(id).unwrap().state), [JobState::Accepted; 2]);
    assert_eq!(r.claimants(), BTreeSet::new(), "a job back in the queue holds no node's memory");
}
