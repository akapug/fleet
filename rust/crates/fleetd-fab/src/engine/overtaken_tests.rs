//! A waiting job is cancelled once its lane or main moved past its commit, and no other job is.
use super::active_job_index_tests::{make_job, make_node, test_config, MemStore, NoopExecutor};
use super::overtaken::{lane_head_spec, validate, OVERTAKEN_AFTER};
use super::*;

const MIN: u64 = 60_000;

struct Rig { engine: JobEngine, store: Arc<Mutex<Box<dyn FabStore>>> }

fn rig(tag: &str, jobs: Vec<JobRecord>) -> Rig {
    let mut snap = StoreSnapshot::new("dom", 1, "inst".into());
    snap.audit_head_hash = crate::store::ZERO_HASH.to_owned();
    let mut node = make_node("n", 16);
    // Room for a kind no run has measured: a submit here is placed at once.
    (node.disk_total_bytes, node.memory_total_bytes, node.memory_available_bytes) = (4_096 * crate::BYTES_PER_GIB, 512 * crate::BYTES_PER_GIB, 500 * crate::BYTES_PER_GIB);
    snap.nodes.insert("n".into(), node);
    for job in jobs { snap.jobs.insert(job.job_id.clone(), job); }
    let store: Arc<Mutex<Box<dyn FabStore>>> = Arc::new(Mutex::new(Box::new(MemStore::new(snap, Arc::default()))));
    let mut engine = JobEngine::new(test_config(tag), Arc::clone(&store), Arc::new(NoopExecutor));
    engine.started_at_ms = 1_000;
    Rig { engine, store }
}

impl Rig {
    fn job(&self, id: &str) -> Option<JobRecord> { self.store.lock().unwrap().snapshot().jobs.get(id).cloned() }
    fn submit(&self, lane_head: Value) -> String {
        let mut req: SubmitRequest = serde_json::from_value(json!({ "project": "p", "repo": "r", "command": ["true"], "min_cores": 2, "max_cores": 2, "kind": "TEST",
            "scratch_bytes": 1u64 << 30, "memory_need_bytes": 8u64 << 30, "lane_head": lane_head })).unwrap();
        req.workdir = Some(std::env::temp_dir().to_string_lossy().into_owned());
        self.engine.submit_job("alice", req).unwrap()["job"].as_str().unwrap().to_owned()
    }
}

/// A source store: `base`, then `one` and `two` on a lane, `again` (the lane rebuilt on base) and `main`, which merged `one`.
struct Commits { bare: PathBuf, base: String, one: String, two: String, again: String, main: String }

fn commits(tag: &str) -> Commits {
    let bare = std::env::temp_dir().join(format!("fabd-overtaken-{tag}-{}.git", std::process::id()));
    let _ = fs::remove_dir_all(&bare);
    let git = |args: &[&str]| {
        let out = Command::new("git").arg("--git-dir").arg(&bare).args(["-c", "user.name=t", "-c", "user.email=t@example.com"]).args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null").stdin(Stdio::null()).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q", "--bare"]);
    let tree = git(&["hash-object", "-t", "tree", "-w", "--stdin"]);
    let commit = |name: &str, parents: &[&str]| {
        let mut args = vec!["commit-tree", tree.as_str(), "-m", name];
        for p in parents { args.extend(["-p", p]); }
        git(&args)
    };
    let base = commit("base", &[]);
    let one = commit("one", &[&base]);
    let (two, again, main) = (commit("two", &[&one]), commit("again", &[&base]), commit("main", &[&base, &one]));
    Commits { bare, base, one, two, again, main }
}

impl Drop for Commits { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.bare); } }

impl Commits {
    /// A background job that has waited `min` minutes at `tip`, sent when its lane stood at `head` and main at `base`.
    fn waits(&self, id: &str, min: u64, tip: &str, head: &str) -> JobRecord {
        let mut j = make_job(id, "p", "alice", JobState::Accepted, None, 2);
        (j.created_ms, j.queued_ms) = (now_ms() - min * MIN, now_ms() - min * MIN);
        j.priority = "background".into();
        j.extra.insert("kind".into(), json!("TEST"));
        j.extra.insert("tip".into(), json!(tip));
        j.extra.insert("source_bare_dir".into(), json!(self.bare));
        j.extra.insert("lane_head".into(), json!({ "lane": "lane/x", "head": head, "trunk": self.base }));
        j
    }
}

fn look(r: &Rig) -> BTreeSet<String> { r.engine.stop_overtaken(now_ms()).into_iter().collect() }
fn set(ids: &[&str]) -> BTreeSet<String> { ids.iter().map(|s| (*s).to_owned()).collect() }

#[test]
fn a_waiting_job_is_cancelled_when_its_lane_moved_past_its_commit() {
    let c = commits("lane");
    let newest = c.waits("newest", 1, &c.two, &c.two);
    let r = rig("overtaken-lane", vec![c.waits("old", 71, &c.one, &c.one), c.waits("young", 59, &c.one, &c.one), newest]);
    assert_eq!(look(&r), set(&["old"]));
    let old = r.job("old").unwrap();
    assert_eq!((old.state, old.finished_ms.is_some()), (JobState::Cancelled, true));
    assert_eq!(old.extra["reason"], json!(format!("overtaken by {} on lane/x after 71 min; send it again if you still need it (--no-supersede keeps it in line)", &c.two[..12])));
    for id in ["young", "newest"] { assert_eq!(r.job(id).unwrap().state, JobState::Accepted, "{id}"); }
}

#[test]
fn a_head_that_does_not_hold_the_waiting_commit_overtakes_nothing() {
    let c = commits("rebuilt");
    let r = rig("overtaken-apart", vec![c.waits("one", 71, &c.one, &c.one), c.waits("newest", 1, &c.again, &c.again)]);
    assert_eq!(look(&r), set(&[]), "two tips under one lane name, neither the other's ancestor");
    let r = rig("overtaken-older", vec![c.waits("ahead", 71, &c.two, &c.two), c.waits("behind", 1, &c.one, &c.one)]);
    assert_eq!(look(&r), set(&[]), "the lane's newest word is a commit the waiting job holds");
    let r = rig("overtaken-unheld", vec![c.waits("old", 71, &c.one, &c.one), c.waits("newest", 1, &c.one, &"f".repeat(40))]);
    assert_eq!(look(&r), set(&[]), "a head the store lacks proves nothing");
}

#[test]
fn a_waiting_job_is_cancelled_when_main_holds_its_commit() {
    let c = commits("main");
    let mut other = c.waits("other", 1, &c.two, &c.two);
    other.extra.insert("lane_head".into(), json!({ "lane": "lane/y", "head": c.two, "trunk": c.main }));
    let r = rig("overtaken-main", vec![c.waits("landed", 200, &c.one, &c.one), c.waits("not-landed", 200, &c.again, &c.again), other]);
    // Two lanes of two seats: neither waiting job is the other's newer head.
    r.store.lock().unwrap().snapshot_mut().jobs.get_mut("not-landed").unwrap().extra.get_mut("lane_head").unwrap()["lane"] = json!("lane/z");
    assert_eq!(look(&r), set(&["landed"]));
    let why = r.job("landed").unwrap().extra["reason"].as_str().unwrap().to_owned();
    assert!(why.starts_with(&format!("overtaken by {} on main, where its commit {} landed, after 200 min; send it again", &c.main[..12], &c.one[..12])), "{why}");
}

#[test]
fn a_landed_commits_test_stands_while_a_client_waits_for_it_or_it_proves_main() {
    let c = commits("landed-spared");
    let landed = |id: &str, key: &str, v: Value| { let mut j = c.waits(id, 200, &c.one, &c.one); j.extra.insert(key.into(), v); j };
    let mut newest = c.waits("newest", 1, &c.two, &c.two);
    newest.extra.insert("lane_head".into(), json!({ "lane": "lane/y", "head": c.two, "trunk": c.main }));
    let mut mutant = c.waits("mutant", 200, &c.one, &c.one);
    mutant.command = vec!["bash".into(), "-c".into(), "run-mutation f.rs".into()];
    let word = json!("fabc-1");
    let r = rig("overtaken-landed-spared", vec![landed("nobody", "idempotency_key", word.clone()), landed("followed", "idempotency_key", word.clone()),
        landed("left-now", "idempotency_key", word), landed("left-long-ago", "custody", json!("attached")), landed("attached", "custody", json!("attached")),
        landed("keeper", "idempotency_key", json!("keeper-probe-1")), landed("bisect", "idempotency_key", json!("Bisect-1")), mutant, newest]);
    let (now, hour) = (now_ms(), 60 * MIN);
    r.engine.followers.lock().unwrap().extend([("followed".into(), (1, None)), ("left-now".into(), (0, Some(now))),
        ("attached".into(), (1, None)), ("left-long-ago".into(), (0, Some(now - hour)))]);
    assert_eq!(look(&r), set(&["nobody", "left-long-ago"]));
    // Nor does its own lane end a run somebody waits for: a seat sends its red run, waits, then sends the green one.
    let r = rig("overtaken-lane-followed", vec![c.waits("red", 71, &c.one, &c.one), c.waits("nobody", 71, &c.one, &c.one), c.waits("green", 1, &c.two, &c.two)]);
    r.engine.followers.lock().unwrap().insert("red".into(), (1, None));
    assert_eq!(look(&r), set(&["nobody"]));
}

/// A fabd that just started knows no follower: a detached job somebody waits for (`fab job wait`) looks like one nobody does.
#[test]
fn a_fresh_fabd_judges_no_job_until_its_clients_are_back() {
    let c = commits("fresh");
    let start = now_ms();
    let mut r = rig("overtaken-fresh", vec![c.waits("followed", 71, &c.one, &c.one), c.waits("nobody", 71, &c.one, &c.one), c.waits("newest", 1, &c.two, &c.two)]);
    r.engine.started_at_ms = start;
    assert_eq!(r.engine.stop_overtaken(start + MIN / 4), Vec::<String>::new(), "the first look");
    r.engine.followers.lock().unwrap().insert("followed".into(), (1, None));
    assert_eq!(r.engine.stop_overtaken(start + 5 * MIN - 1), Vec::<String>::new());
    assert_eq!(r.engine.stop_overtaken(start + 5 * MIN), ["nobody"], "its client came back; the other had none");
}

#[test]
fn another_seats_submit_on_a_branch_of_the_same_name_overtakes_nothing() {
    let c = commits("seats");
    let by = |id: &str, min: u64, sha: &str, seat: &str| { let mut j = c.waits(id, min, sha, sha); if !seat.is_empty() { j.extra.insert("serves".into(), json!({ "seat": seat })); } j };
    let gone = |tag: &str, jobs: Vec<JobRecord>| look(&rig(tag, jobs));
    assert_eq!(gone("overtaken-two-seats", vec![by("ana", 71, &c.one, "ana"), by("ben", 71, &c.one, "ben"), by("unnamed", 71, &c.one, ""), by("newest", 1, &c.two, "ben")]),
        set(&["ben", "unnamed"]), "ana's branch did not move");
    assert_eq!(gone("overtaken-no-seat", vec![by("ana", 71, &c.one, "ana"), by("newest", 1, &c.two, "")]), set(&["ana"]), "a submit that names no seat may be hers");
    // Ben's later word does not hide that ana's own branch moved.
    assert_eq!(gone("overtaken-hidden", vec![by("ana", 71, &c.one, "ana"), by("hers", 2, &c.two, "ana"), by("bens", 1, &c.one, "ben")]), set(&["ana"]));
}

#[test]
fn a_test_of_main_from_a_fresh_lane_outlives_the_lanes_first_commit() {
    let c = commits("baseline");
    let sent = |id: &str, trunk: &str| { let mut j = c.waits(id, 200, &c.one, &c.one); j.extra.get_mut("lane_head").unwrap()["trunk"] = json!(trunk); j };
    let followed = |jobs: Vec<JobRecord>| {
        let r = rig("overtaken-baseline", jobs);
        r.engine.followers.lock().unwrap().extend([("at-main".into(), (1, None)), ("behind-main".into(), (1, None))]);
        look(&r)
    };
    let newest = c.waits("newest", 1, &c.two, &c.two);
    assert_eq!(followed(vec![sent("at-main", &c.one), sent("behind-main", &c.main), sent("landed-before", &c.main), sent("landed-since", &c.base), newest.clone()]),
        set(&["landed-since"]), "main held the others when they were sent, so each tests main, whoever waits");
    // Main's head is not in the store yet: whether this is a test of main is not known.
    assert_eq!(followed(vec![sent("unknown", &"f".repeat(40)), newest]), set(&[]));
}

#[test]
fn a_mutation_or_a_bisect_outlives_its_lanes_next_commit() {
    let c = commits("proofs");
    let runs = |id: &str, words: &[&str]| { let mut j = c.waits(id, 200, &c.one, &c.one); j.command = words.iter().map(|w| (*w).to_owned()).collect(); j };
    let mut by_env = runs("env", &["cargo", "test"]);
    by_env.env.insert("MUT".into(), "1".into());
    let r = rig("overtaken-proofs", vec![runs("plain", &["cargo", "test"]), runs("env-word", &["env", "MUT=1", "t.sh"]), runs("off", &["bash", "-c", "MUT= t.sh"]),
        runs("mutant", &["bash", "-c", "echo MUTANT a"]), runs("mutated", &["t.py", "--mutate"]), runs("bisect", &["git", "bisect", "run"]), by_env, c.waits("newest", 1, &c.two, &c.two)]);
    assert_eq!(look(&r), set(&["plain"]));
}

#[test]
fn a_job_on_mains_newest_head_is_not_overtaken_by_it() {
    let c = commits("main-head");
    let mut at_main = c.waits("at-main", 200, &c.main, &c.main);
    at_main.extra.insert("lane_head".into(), json!({ "lane": "lane/new", "head": c.main, "trunk": c.main }));
    let r = rig("overtaken-main-head", vec![at_main]);
    assert_eq!(look(&r), set(&[]));
}

#[test]
fn only_an_unstarted_background_job_any_node_may_take_is_overtaken() {
    let c = commits("spared");
    let old = |id: &str, with: &dyn Fn(&mut JobRecord)| { let mut j = c.waits(id, 300, &c.one, &c.one); with(&mut j); j };
    let word = |k: &'static str, v: Value| move |j: &mut JobRecord| { j.extra.insert(k.into(), v.clone()); };
    let spared = vec![
        old("normal", &|j| j.priority = "normal".into()), old("p0", &|j| j.priority = "p0".into()),
        old("pinned", &|j| j.pin_host = Some("n".into())), old("strict", &|j| j.strict = true),
        old("ran-before", &|j| j.attempt_count = 1), old("displaced", &|j| j.displaced_by = Some("m".into())),
        old("land-class", &|j| j.land_priority = true), old("land", &word("kind", json!("LAND"))),
        old("gate", &word("gate", json!({ "name": "g" }))), old("exact", &word("cores_exact", json!("a bench"))),
        old("pair", &word("pair_key", json!("k"))), old("keeper", &word("idempotency_key", json!("keeper-probe-1"))),
        old("dirty", &word("tip", json!(c.two))), old("no-lane", &|j| { j.extra.remove("lane_head"); }),
        old("another-project", &|j| j.project = "q".into()), old("another-caller", &|j| j.submitted_by = "bob".into()),
        old("another-lane", &word("lane_head", json!({ "lane": "lane/other", "head": c.one }))),
    ];
    let mut running = make_job("running", "p", "alice", JobState::Running, Some("n"), 2);
    running.priority = "background".into();
    running.extra = c.waits("x", 300, &c.one, &c.one).extra;
    let ids: Vec<String> = spared.iter().map(|j| j.job_id.clone()).collect();
    let mut jobs = spared;
    jobs.extend([running, c.waits("old", 300, &c.one, &c.one), c.waits("newest", 1, &c.two, &c.two)]);
    let r = rig("overtaken-spared", jobs);
    assert_eq!(look(&r), set(&["old"]), "the control goes and nothing else");
    for id in ids { assert_eq!(r.job(&id).unwrap().state, JobState::Accepted, "{id}"); }
    assert_eq!(r.job("running").unwrap().state, JobState::Running);
}

#[test]
fn the_setting_moves_the_wait_and_turns_it_off() {
    let c = commits("setting");
    for (value, gone) in [(json!(0), vec![]), (json!(90), vec!["old"]), (json!(121), vec![])] {
        let r = rig("overtaken-setting", vec![c.waits("old", 120, &c.one, &c.one), c.waits("newest", 1, &c.two, &c.two)]);
        r.store.lock().unwrap().snapshot_mut().settings.insert(OVERTAKEN_AFTER.into(), value.clone());
        assert_eq!(look(&r), set(&gone), "{value}");
    }
    assert!(validate(OVERTAKEN_AFTER, &json!(0)).unwrap().is_ok() && validate(OVERTAKEN_AFTER, &json!("60")).unwrap().is_err() && validate("job.kinds", &json!(1)).is_none());
}

#[test]
fn a_submit_that_ended_before_the_next_look_still_moves_its_lane() {
    let c = commits("ended");
    let mut old = c.waits("old", 71, &c.one, &c.one);
    old.repo = "r".into(); // the rig's submits name it
    let r = rig("overtaken-ended", vec![old]);
    let id = r.submit(json!({ "lane": "lane/x", "head": c.two }));
    assert_eq!(r.job(&id).unwrap().extra["lane_head"]["head"], json!(c.two), "the job keeps what its caller said");
    r.engine.join_attempts();
    assert!(r.job(&id).unwrap().state.is_terminal());
    assert_eq!(look(&r), set(&["old"]));
    assert_eq!(r.engine.stop_overtaken(now_ms()), Vec::<String>::new(), "one look a minute");
}

#[test]
fn a_lane_head_names_a_lane_and_whole_commit_ids() {
    let sha = "a".repeat(40);
    assert_eq!(lane_head_spec(&json!({ "lane": "lane/x", "head": sha, "trunk": null, "more": 1 })).unwrap(), json!({ "lane": "lane/x", "head": sha }));
    for bad in [json!("lane/x"), json!({ "head": sha }), json!({ "lane": "", "head": sha }), json!({ "lane": "a\nb", "head": sha }),
        json!({ "lane": "x".repeat(513), "head": sha }), json!({ "lane": "x", "head": "--all" }), json!({ "lane": "x", "head": &sha[..12] }), json!({ "lane": "x", "head": sha, "trunk": "main" })] {
        assert!(lane_head_spec(&bad).is_err(), "{bad}");
    }
}
