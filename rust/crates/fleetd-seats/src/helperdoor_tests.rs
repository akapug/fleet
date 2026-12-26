use super::*;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

const T0: f64 = 1_797_998_000.0;
const KNOBS: Knobs = Knobs { wait_s: 900.0, cut_s: 120.0, back_s: 1800.0 };
const ASK: Ask<'static> = Ask { by: "lead", work: None, at_once: false, drain: false };
const HELPER: &str = "a5555555555555555";

struct Seat { root: PathBuf, dir: PathBuf }

impl Seat {
    fn new() -> Seat {
        static N: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!("helperdoor-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("subagents");
        std::fs::create_dir_all(&dir).unwrap();
        Seat { root, dir }
    }
    fn dirs(&self) -> Vec<PathBuf> { vec![self.dir.clone()] }
    fn meta(&self, id: &str, extra: Value) {
        let mut doc = json!({"agentType": "builder", "description": "a lane", "model": "m-1"});
        for (k, v) in extra.as_object().unwrap() { doc[k] = v.clone(); }
        std::fs::write(self.dir.join(format!("agent-{id}.meta.json")), doc.to_string()).unwrap();
    }
    fn wrote(&self, id: &str, kind: &str, content: Value, at: f64) {
        use std::io::Write as _;
        let line = json!({"type": kind, "timestamp": crate::record::epoch_ts(at).unwrap(), "message": {"content": content}});
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join(format!("agent-{id}.jsonl"))).unwrap();
        writeln!(f, "{line}").unwrap();
    }
    fn running(&self, id: &str) {
        self.meta(id, json!({}));
        self.wrote(id, "user", json!("THE BRIEF"), T0 - 50.0);
    }
    fn open(&self, now: f64) -> Door { open(&self.root, "s", "sid", &self.dirs(), T0 - 100.0, ASK, KNOBS, now, None).unwrap() }
    fn queue(&self) {
        let doc = crate::relaunchqueue::record("s", &["s".into()], "lead", "t", "p", "/exit", &std::collections::BTreeMap::new(), false);
        crate::relaunchqueue::write(&self.root, "s", &doc).unwrap();
    }
}

impl Drop for Seat { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.root); } }

#[test]
fn from_the_ask_on_no_new_helper_starts_and_the_refusal_names_the_end() {
    let s = Seat::new();
    s.running(HELPER);
    let ask = |tool: &str| refusal(&s.root, "s", tool, T0 + 5.0, KNOBS);
    assert_eq!(ask("Agent"), None, "no restart is asked");
    s.open(T0);
    assert_eq!(ask("Agent"), None, "an ask that queued nothing holds nothing");
    s.queue();
    let why = ask("Agent").expect("refused");
    assert!(why.contains("restarted (asked by lead") && why.contains(&clock(T0 + 1020.0)), "{why}");
    assert!(ask("Task").is_some() && ask("Workflow").is_some());
    assert_eq!(ask("Bash"), None);
    crate::relaunchqueue::remove(&s.root, "s");
    assert_eq!(ask("Agent"), None, "a dropped restart holds nothing");
}

/// A helper seen inside a call of no answer yet, with the restart of its seat asked.
fn inside_a_call() -> Seat {
    let s = Seat::new();
    s.running(HELPER);
    s.wrote(HELPER, "assistant", json!([{"type": "tool_use", "id": "call-1", "name": "Bash", "input": {"command": "sleep 5"}}]), T0 - 40.0);
    s.open(T0);
    s.queue();
    s
}

#[test]
fn a_helper_is_told_once_only_when_its_time_is_up_and_then_counts_as_cut() {
    let s = inside_a_call();
    let look = |now: f64| step(&s.root, "s", &s.dirs(), true, KNOBS, now, None).unwrap();
    assert!(matches!(look(T0 + 10.0), Step::Waits(_)));
    assert_eq!(tell(&s.root, "s", HELPER, T0 + 11.0), None, "it may still end by itself");
    assert!(matches!(look(T0 + 901.0), Step::Waits(w) if w.contains("commit")));
    let said = tell(&s.root, "s", HELPER, T0 + 902.0).expect("told");
    assert!(said.contains("Commit") && said.contains("two-line note"), "{said}");
    assert_eq!(tell(&s.root, "s", HELPER, T0 + 903.0), None, "once");
    assert_eq!(tell(&s.root, "s", "a-stranger", T0 + 903.0), None);
    // It stopped because it was told, and its call never got an answer: it is continued, not finished.
    s.meta(HELPER, json!({"finished": true}));
    assert_eq!(look(T0 + 910.0), Step::Due, "none runs any more");
    let door = stopped(&s.root, "s", "sid", &s.dirs(), 0.0, T0 + 920.0).unwrap();
    assert_eq!(door.helpers[0].fate, Fate::Cut, "{door:?}");
    let turn = first_turn(&door, &s.root).expect("a list");
    assert!(turn.contains("You were inside this call, its outcome is unknown") && turn.contains("Bash:"), "{turn}");
}

/// A helper that was told of the restart and then went on, answered its call and ended with its note is listed with that note
/// and its last finished call, and never as cut inside a call of unknown outcome. One cut where it stood stays so.
#[test]
fn a_told_helper_that_ended_with_its_note_is_listed_with_it_and_never_as_cut_inside_a_call() {
    let s = inside_a_call();
    step(&s.root, "s", &s.dirs(), true, KNOBS, T0 + 901.0, None).unwrap(); // its time is up, so it may be told
    assert!(tell(&s.root, "s", HELPER, T0 + 902.0).is_some());
    // It answered its call, and ended with its note of what is done and the very next step.
    s.wrote(HELPER, "user", json!([{"type": "tool_result", "tool_use_id": "call-1", "content": "ok"}]), T0 - 30.0);
    s.wrote(HELPER, "assistant", json!([{"type": "text", "text": "done; next: the suite"}]), T0 - 20.0);
    s.meta(HELPER, json!({"finished": true}));
    let door = stopped(&s.root, "s", "sid", &s.dirs(), 0.0, T0 + 920.0).unwrap();
    assert_eq!(door.helpers[0].fate, Fate::Finished, "{door:?}");
    let turn = first_turn(&door, &s.root).unwrap();
    assert!(!turn.contains("You were inside this call") && turn.contains("This restart cut none"), "{turn}");
    assert!(turn.contains("done; next: the suite") && turn.contains("Bash:") && turn.contains(HELPER), "{turn}");
}

#[test]
fn asking_again_keeps_the_clock_and_both_bounds_end_the_wait() {
    let s = Seat::new();
    s.running(HELPER);
    s.open(T0);
    s.queue();
    assert_eq!(s.open(T0 + 600.0).until, T0 + 900.0);
    let look = |now: f64| step(&s.root, "s", &s.dirs(), false, KNOBS, now, None).unwrap();
    assert!(matches!(look(T0 + 899.0), Step::Waits(_)));
    assert!(matches!(look(T0 + 900.0), Step::Waits(_)));
    assert!(matches!(look(T0 + 1019.0), Step::Waits(_)));
    // A compaction or a fold in place moves its process to another session: the same ask goes on, and who was told.
    assert!(tell(&s.root, "s", HELPER, T0 + 950.0).is_some());
    let dirs = vec![s.root.join("new/subagents"), s.root.join("sid/subagents")];
    std::fs::create_dir_all(s.root.join("sid")).unwrap();
    std::fs::rename(&s.dir, &dirs[1]).unwrap();
    let door = open(&s.root, "s", "new", &dirs, T0 - 100.0, ASK, KNOBS, T0 + 960.0, None).unwrap();
    assert_eq!((door.session.as_str(), door.asked_at, door.until, door.helpers[0].told_at), ("new", T0, T0 + 1020.0, Some(T0 + 950.0)));
    let look = |now: f64| step(&s.root, "s", &dirs, false, KNOBS, now, None).unwrap();
    assert!(matches!(look(T0 + 1019.0), Step::Waits(_)));
    assert_eq!(look(T0 + 1020.0), Step::Due);
}

/// A node's drain has no queue: it asks at each of its looks, and its clock is the first one's.
#[test]
fn a_drain_that_asks_again_keeps_its_clock_and_holds_new_helpers() {
    let s = Seat::new();
    s.running(HELPER);
    let ask = |now: f64| open(&s.root, "s", "sid", &s.dirs(), T0 - 100.0, Ask { drain: true, ..ASK }, KNOBS, now, None).unwrap();
    ask(T0);
    assert_eq!(ask(T0 + 500.0).until, T0 + 900.0);
    assert!(refusal(&s.root, "s", "Agent", T0 + 510.0, KNOBS).is_some());
    assert!(refusal(&s.root, "s", "Agent", T0 + 500.0 + DRAIN_ASK_S + 1.0, KNOBS).is_none(), "a drain that stopped asking holds nothing");
}

#[test]
fn work_nobody_can_be_told_of_is_waited_for_by_the_first_bound_and_named() {
    let s = Seat::new();
    let shells = crate::relaunchqueue::shells_in("live background work (agent a lane; shell a long build)");
    assert_eq!(shells.as_deref(), Some("a long build"));
    open(&s.root, "s", "sid", &s.dirs(), T0 - 100.0, Ask { work: shells.as_deref(), ..ASK }, KNOBS, T0, None).unwrap();
    s.queue();
    let look = |now: f64| step(&s.root, "s", &s.dirs(), true, KNOBS, now, None).unwrap();
    assert!(matches!(look(T0 + 899.0), Step::Waits(_)));
    assert_eq!(look(T0 + 900.0), Step::Due);
    let door = stopped(&s.root, "s", "sid", &s.dirs(), 0.0, T0 + 901.0).unwrap();
    assert!(first_turn(&door, &s.root).expect("named").contains("a long build"));
}

#[test]
fn an_earlier_process_leaves_no_ghost_and_a_helpers_own_helper_is_continued_by_it() {
    let s = Seat::new();
    s.meta("aghost", json!({}));
    s.wrote("aghost", "user", json!("old"), T0 - 5000.0);
    s.running(HELPER);
    s.running("achild");
    s.meta("achild", json!({"parentAgentId": HELPER, "spawnDepth": 2}));
    let door = ending(None, "s", "sid", &s.dirs(), T0 - 100.0, T0);
    assert_eq!(door.helpers.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(), [HELPER, "achild"]);
    let turn = first_turn(&door, &s.root).unwrap();
    assert_eq!(turn.matches("SendMessage({").count(), 1, "{turn}");
    assert!(turn.contains("Your own helper achild"), "{turn}");
    assert!(!path(&s.root, "s").exists(), "a reading writes nothing");
}

// danger: stuck: a seat's restart waits for helpers that ended days ago
#[test]
fn a_helper_that_was_interrupted_has_ended_wherever_its_transcript_was_left() {
    let s = Seat::new();
    let stop = json!([{"type": "text", "text": "[Request interrupted by user]"}]);
    s.running(HELPER);
    s.wrote(HELPER, "user", stop.clone(), T0 - 40.0);
    assert_eq!(living(&s.dirs(), T0 - 100.0, None), Reading::default());
    // Continued since, it runs.
    s.wrote(HELPER, "user", json!("go on"), T0 - 30.0);
    assert_eq!(living(&s.dirs(), T0 - 100.0, None).helpers.len(), 1);
    let project = s.root.join("project");
    for sid in ["first", "now"] {
        std::fs::create_dir_all(project.join(sid).join("subagents")).unwrap();
        std::fs::write(project.join(format!("{sid}.jsonl")), "{}\n").unwrap();
    }
    let own = vec![project.join("now/subagents")];
    std::fs::copy(s.dir.join(format!("agent-{HELPER}.meta.json")), own[0].join(format!("agent-{HELPER}.meta.json"))).unwrap();
    std::fs::rename(s.dir.join(format!("agent-{HELPER}.jsonl")), project.join(format!("first/subagents/agent-{HELPER}.jsonl"))).unwrap();
    let found = living(&own, T0 - 100.0, None);
    assert_eq!((found.helpers.len(), found.helpers[0].brief.as_str()), (1, "THE BRIEF"), "it runs, and is read where it was left");
    let far = Seat { root: s.root.join("far"), dir: project.join("first/subagents") };
    far.wrote(HELPER, "user", stop, T0 - 20.0);
    assert_eq!(living(&own, T0 - 100.0, None), Reading::default());
    // A cold-file cleaner packs both that session and the helper: it is still found, and still ended.
    for plain in [project.join("first.jsonl"), far.dir.join(format!("agent-{HELPER}.jsonl"))] {
        let bytes = std::fs::read(&plain).unwrap();
        let head = (u32::try_from(bytes.len()).unwrap() << 3 | 1).to_le_bytes();
        std::fs::write(plain.with_extension("jsonl.zst"), [&[0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x38], &head[..3], bytes.as_slice()].concat()).unwrap();
        std::fs::remove_file(&plain).unwrap();
    }
    assert_eq!(living(&own, T0 - 100.0, None), Reading::default(), "a packed transcript read as none");
}

#[test]
fn a_helper_that_did_not_come_back_is_carried_into_the_next_restart() {
    let s = Seat::new();
    s.running(HELPER);
    stopped(&s.root, "s", "sid", &s.dirs(), T0 - 100.0, T0).unwrap();
    started(&s.root, "s", KNOBS, T0 + 5.0).unwrap();
    assert_eq!(count(&s.root, "s", &s.dirs(), T0 + 10.0).unwrap(), None);
    assert_eq!(counting(&s.root), ["s"]);
    let next = ending(read(&s.root, "s"), "s", "sid", &s.dirs(), T0 + 5.0, T0 + 20.0);
    assert_eq!(next.helpers.iter().map(|h| (h.id.as_str(), h.fate)).collect::<Vec<_>>(), [(HELPER, Fate::Cut)]);
}

/// Only a helper still owed is carried into the next restart.
#[test]
fn an_earlier_stops_helper_that_ended_since_or_is_of_another_conversation_is_let_go() {
    let cut_at_t0 = || {
        let s = Seat::new();
        s.running(HELPER);
        stopped(&s.root, "s", "sid", &s.dirs(), T0 - 100.0, T0).unwrap();
        s
    };
    let ids = |door: Door| door.helpers.into_iter().map(|h| h.id).collect::<Vec<_>>();
    let ask = |s: &Seat, dirs: &[PathBuf]| ids(open(&s.root, "s", "sid", dirs, T0 + 50.0, ASK, KNOBS, T0 + 60.0, None).unwrap());

    // Still owed, started or not: its files stand here and it wrote nothing since the stop.
    let s = cut_at_t0();
    assert_eq!(ask(&s, &s.dirs()), [HELPER]);
    // The conversation the seat is on now holds nothing of it: a message to its id would find no transcript.
    let s = cut_at_t0();
    let other = s.root.join("other/subagents");
    std::fs::create_dir_all(&other).unwrap();
    assert!(ask(&s, &[other]).is_empty(), "a helper of a conversation left behind");
    // The one the process left in place is still looked in.
    let s = cut_at_t0();
    std::fs::create_dir_all(s.root.join("other/subagents")).unwrap();
    assert_eq!(ask(&s, &[s.root.join("other/subagents"), s.dir.clone()]), [HELPER]);
    // It was continued after the stop and has ended since, whether or not the count saw it.
    for begun in [false, true] {
        let s = cut_at_t0();
        if begun { started(&s.root, "s", KNOBS, T0 + 5.0).unwrap(); }
        s.wrote(HELPER, "assistant", json!([{"type": "text", "text": "done"}]), T0 + 20.0);
        s.meta(HELPER, json!({"finished": true}));
        assert!(ask(&s, &s.dirs()).is_empty(), "ended since the stop, started={begun}");
    }
}

// danger: lost-data: a helper cut in the previous session is stranded across a second restart and silently dropped on the third.
#[test]
fn carried_cut_helper_reaches_new_session_on_second_restart_and_survives_third() {
    let s = Seat::new();
    s.running(HELPER);
    stopped(&s.root, "s", "s1", &s.dirs(), T0 - 100.0, T0).unwrap();
    started(&s.root, "s", KNOBS, T0 + 5.0).unwrap();

    // Seat moved to s2 with s1 as session_prev (`dirs = [s2, s1]`); Restart #2 runs before HELPER is continued.
    let s2 = s.root.join("s2/subagents");
    std::fs::create_dir_all(&s2).unwrap();
    let moved = vec![s2.clone(), s.dir.clone()];
    let d2 = stopped(&s.root, "s", "s2", &moved, T0 + 5.0, T0 + 60.0).unwrap();
    assert_eq!(d2.helpers.iter().map(|h| (h.id.as_str(), h.fate)).collect::<Vec<_>>(), [(HELPER, Fate::Cut)]);
    assert!(continues_in(&s2, HELPER), "stopped() must carry earlier-cut owed helper files into the new session folder");

    // Restart #3 runs after s2's own start (`session_prev_at < started_at`, so `dirs = [s2]` alone).
    started(&s.root, "s", KNOBS, T0 + 65.0).unwrap();
    let d3 = open(&s.root, "s", "s2", std::slice::from_ref(&s2), T0 + 65.0, ASK, KNOBS, T0 + 120.0, None).unwrap();
    assert_eq!(d3.helpers.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(), [HELPER]);
}

// danger: lost-data: an expired intervening Wait/Cut restart ask must not silently drop a helper cut by an earlier stop.
#[test]
fn carried_cut_helper_survives_an_abandoned_intervening_wait_ask() {
    let s = Seat::new();
    s.running(HELPER);
    stopped(&s.root, "s", "sid", &s.dirs(), T0 - 100.0, T0).unwrap();
    started(&s.root, "s", KNOBS, T0 + 5.0).unwrap();

    // A drain opens a Wait door carrying HELPER, then expires without stopping the process.
    let drain = Ask { by: "drain", work: None, at_once: false, drain: true };
    let d2 = open(&s.root, "s", "sid", &s.dirs(), T0 + 5.0, drain, KNOBS, T0 + 60.0, None).unwrap();
    assert_eq!(d2.phase, Phase::Wait);
    assert_eq!(d2.helpers.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(), [HELPER]);

    // After DRAIN_ASK_S (600 s), the drain ask no longer stands; the next ask must still carry HELPER.
    let d3 = open(&s.root, "s", "sid", &s.dirs(), T0 + 5.0, ASK, KNOBS, T0 + 700.0, None).unwrap();
    assert_eq!(d3.helpers.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(), [HELPER]);
}

// danger: stuck: a finished workflow child from an earlier stop must be let go, not re-named on every later restart.
#[test]
fn finished_workflow_child_from_earlier_stop_is_let_go() {
    let s = Seat::new();
    let wf_dir = s.dir.join("workflows/wf1");
    std::fs::create_dir_all(&wf_dir).unwrap();
    let child_id = "wf1/a1";
    let write_wf = |kind: &str, content: Value, at: f64| {
        use std::io::Write as _;
        let line = json!({"type": kind, "timestamp": crate::record::epoch_ts(at).unwrap(), "message": {"content": content}});
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(wf_dir.join("agent-a1.jsonl")).unwrap();
        writeln!(f, "{line}").unwrap();
    };
    std::fs::write(wf_dir.join("agent-a1.meta.json"), json!({"agentType": "builder"}).to_string()).unwrap();
    write_wf("user", json!("WF BRIEF"), T0 - 50.0);

    // Seed an earlier Stopped+Started door where wf1/a1 was cut at T0.
    let mut d = Door::asked(None, "s", "sid", &s.dirs(), "lead", T0 - 100.0, T0, false);
    d.phase = Phase::Started;
    d.started_at = Some(T0 + 5.0);
    d.until = T0 + 1805.0;
    d.helpers.push(Helper {
        id: child_id.into(), what: "wf child".into(), kind: "builder".into(), model: "m-1".into(),
        parent: None, brief: "WF BRIEF".into(), folder: None, lane: None, last_act: None,
        calls: Vec::new(), job: None, note: None, told_at: None, runs: Runs::Working, fate: Fate::Cut,
    });
    crate::wake::write_atomic_json(&path(&s.root, "s"), &serde_json::to_value(&d).unwrap()).unwrap();

    // Before it writes again, it stays owed.
    assert!(owed(&s.dirs(), child_id, T0 + 5.0));
    // After it continues and finishes past T0 + 5, owed() must let it go.
    write_wf("assistant", json!([{"type": "text", "text": "done"}]), T0 + 20.0);
    std::fs::write(wf_dir.join("agent-a1.meta.json"), json!({"agentType": "builder", "finished": true}).to_string()).unwrap();
    let next = open(&s.root, "s", "sid", &s.dirs(), T0 + 5.0, ASK, KNOBS, T0 + 60.0, None).unwrap();
    assert!(next.helpers.is_empty(), "finished workflow child must be let go: {:?}", next.helpers);
}

// danger: lost-data: a helper that runs is read as nobody, and its seat's process ends over it
#[test]
fn what_does_not_read_is_unknown_and_only_what_is_missing_is_nobody() {
    let since = T0 - 100.0;
    let s = Seat::new();
    assert_eq!(living(&[s.root.join("never/subagents")], since, None), Reading::default(), "a session that started none has no folder");

    // A tool's result is one line, of any length.
    s.running(HELPER);
    s.wrote(HELPER, "user", json!([{"type": "tool_result", "tool_use_id": "t1", "content": "x".repeat(300 * 1024)}]), T0 - 10.0);
    let found = living(&s.dirs(), since, None);
    assert_eq!((found.helpers.len(), found.unread.len()), (1, 0), "{:?}", found.unread);
    // Just started: its transcript holds nothing yet.
    s.meta("abegun", json!({}));
    std::fs::write(s.dir.join("agent-abegun.jsonl"), "").unwrap();
    assert_eq!(living(&s.dirs(), 0.0, None).helpers.len(), 2);
    s.meta("abegun", json!({"finished": true}));

    // Its meta is torn: unknown while its transcript is this process's, an earlier process's otherwise.
    std::fs::write(s.dir.join(format!("agent-{HELPER}.meta.json")), "{\"agentType\": \"buil").unwrap();
    let found = living(&s.dirs(), since, None);
    assert!(found.helpers.is_empty() && found.unknown().is_some_and(|why| why.contains(HELPER)), "{found:?}");
    assert_eq!(living(&s.dirs(), T0, None), Reading::default());

    // It holds the restart past both bounds, and one known before counts on as running.
    s.meta(HELPER, json!({}));
    s.open(T0);
    s.queue();
    std::fs::write(s.dir.join(format!("agent-{HELPER}.meta.json")), "").unwrap();
    let look = |now: f64| step(&s.root, "s", &s.dirs(), false, KNOBS, now, None).unwrap();
    assert!(matches!(look(T0 + 900.0), Step::Waits(_)));
    assert!(matches!(look(T0 + 1021.0), Step::Unread(why) if why.contains(HELPER)));
    assert_eq!(read(&s.root, "s").unwrap().helpers[0].fate, Fate::Running);
    assert!(refusal(&s.root, "s", "Agent", T0 + 1022.0, KNOBS).is_some_and(|why| why.contains("not before their files read")));

    // No whole record within the bound: read no further, and unknown.
    s.meta(HELPER, json!({}));
    let transcript = s.dir.join(format!("agent-{HELPER}.jsonl"));
    std::fs::OpenOptions::new().write(true).open(&transcript).unwrap().set_len(TAIL_MAX + 1024 * 1024).unwrap();
    assert!(living(&s.dirs(), since, None).unknown().is_some_and(|why| why.contains("no whole record")));

    // The folder is there and does not read.
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&s.dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    let mut dir = s.dir.clone();
    if std::fs::read_dir(&dir).is_ok() {
        // This user reads every folder: a file where the folder belongs answers as one that does not open.
        dir = s.root.join("no-folder");
        std::fs::write(&dir, "").unwrap();
    }
    let found = living(&[dir.clone()], since, None);
    std::fs::set_permissions(&s.dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(found.unknown().is_some_and(|why| why.contains(&*dir.to_string_lossy())), "{found:?}");
}

/// A fold in place leaves the running helpers' files under the session the process left, where the new one finds none.
#[test]
fn a_folded_seats_helpers_are_carried_beside_its_new_session() {
    let s = Seat::new();
    s.running(HELPER);
    let dirs = vec![s.root.join("new/subagents"), s.dir.clone()];
    // What it wrote after the fold stands under the new session, with no meta.
    let after = json!({"type": "assistant", "timestamp": crate::record::epoch_ts(T0 - 5.0).unwrap(), "message": {"content": [{"type": "tool_use", "id": "t9", "name": "Bash", "input": {"command": "after the fold"}}]}});
    std::fs::create_dir_all(&dirs[0]).unwrap();
    std::fs::write(dirs[0].join(format!("agent-{HELPER}.jsonl")), format!("{after}\n")).unwrap();
    let running = living(&dirs, T0 - 10.0, None).helpers;
    assert_eq!((running.len(), running[0].brief.as_str(), running[0].calls.len()), (1, "THE BRIEF", 1));
    assert!(running[0].last_act.as_ref().is_some_and(|a| a.contains("after the fold")));
    let door = stopped(&s.root, "s", "new", &dirs, T0 - 100.0, T0).unwrap();
    assert_eq!(door.helpers.iter().map(|h| (h.id.as_str(), h.fate)).collect::<Vec<_>>(), [(HELPER, Fate::Cut)]);
    for end in ["jsonl", "meta.json"] { assert!(dirs[0].join(format!("agent-{HELPER}.{end}")).is_file(), "{end}"); }
    let whole = std::fs::read_to_string(dirs[0].join(format!("agent-{HELPER}.jsonl"))).unwrap();
    assert!(whole.find("THE BRIEF") < whole.find("after the fold") && whole.lines().count() == 2, "{whole}");
    // Asked again it joins nothing twice; a session that was given the metas alone gets the transcript too.
    carry(&dirs, T0 - 100.0).unwrap();
    assert_eq!(std::fs::read_to_string(dirs[0].join(format!("agent-{HELPER}.jsonl"))).unwrap(), whole);
    std::fs::write(dirs[0].join(format!("agent-{HELPER}.jsonl")), format!("{after}\n")).unwrap();
    carry(&dirs, T0 - 100.0).unwrap();
    assert_eq!(std::fs::read_to_string(dirs[0].join(format!("agent-{HELPER}.jsonl"))).unwrap(), whole);
    // The new session's copy is the one that goes on: finished there, it is no ghost of the folder it left.
    std::fs::write(dirs[0].join(format!("agent-{HELPER}.meta.json")), json!({"finished": true}).to_string()).unwrap();
    assert_eq!(living(&dirs, T0 - 100.0, None), Reading::default());
}

#[test]
fn a_copied_session_is_brought_the_helper_files_it_lacks_and_nothing_else() {
    let s = Seat::new();
    let (old, new) = (s.root.join("p/old/subagents"), s.root.join("p/new/subagents"));
    for dir in [&old, &new] { std::fs::create_dir_all(dir).unwrap(); }
    let put = |dir: &Path, name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
    put(&old, "agent-a1.jsonl", "{\"whole\":1}\n");
    put(&old, "agent-a1.meta.json", "{}");
    put(&old, "agent-a2.jsonl", "{\"old\":1}\n");
    put(&new, "agent-a2.jsonl", "{\"went on\":1}\n");
    put(&old, "agent-a3.jsonl", "{\"torn\":");
    put(&old, "notes.txt", "x");
    put(&s.root, "secret", "s\n");
    std::os::unix::fs::symlink(s.root.join("secret"), old.join("agent-a4.jsonl")).unwrap();
    assert!(!copy_ended(&old, &new), "a meta is still to come");
    let listed = |dir: &Path| {
        let mut all: Vec<(String, String)> = std::fs::read_dir(dir).unwrap().flatten().map(|e| (e.file_name().into_string().unwrap(), std::fs::read_to_string(e.path()).unwrap())).collect();
        all.sort();
        all
    };
    let was = listed(&old);
    let done = bring(&old, &new).unwrap();
    assert_eq!(done.files, ["agent-a1.jsonl", "agent-a1.meta.json"], "{done:?}");
    assert!(done.left.len() == 2 && done.left[0].contains("agent-a3") && done.left[1].contains("agent-a4"), "{done:?}");
    let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    assert_eq!(listed(&new), [pair("agent-a1.jsonl", "{\"whole\":1}\n"), pair("agent-a1.meta.json", "{}"), pair("agent-a2.jsonl", "{\"went on\":1}\n")]);
    assert_eq!(listed(&old), was, "the session it was copied from is only read");
    assert!(copy_ended(&old, &new) && continues_in(&new, "a1") && !continues_in(&new, "a2"));
    // A file brought is its own: what the helper writes on goes into the new one alone.
    std::fs::OpenOptions::new().append(true).open(new.join("agent-a1.jsonl")).and_then(|mut f| std::io::Write::write_all(&mut f, b"{}\n")).unwrap();
    assert_eq!(listed(&old), was);

    // A way out of the project's folder, and the same session through a linked project folder, are refused whole.
    assert!(bring(&old, &s.root.join("p/../out/../subagents")).is_err() && bring(&old, &s.root.join("p/../subagents")).is_err());
    assert!(!s.root.join("subagents/agent-a1.jsonl").exists());
    std::os::unix::fs::symlink(s.root.join("p"), s.root.join("same")).unwrap();
    assert!(bring(&old, &s.root.join("same/old/subagents")).is_err());

    // Another project's session, and a folder that is a link, are refused whole.
    let far = s.root.join("q/far/subagents");
    std::fs::create_dir_all(&far).unwrap();
    assert!(bring(&old, &far).is_err());
    std::fs::create_dir_all(s.root.join("p/linked")).unwrap();
    std::os::unix::fs::symlink(&far, s.root.join("p/linked/subagents")).unwrap();
    assert!(bring(&old, &s.root.join("p/linked/subagents")).is_err() && bring(&s.root.join("p/linked/subagents"), &new).is_err());
    assert!(listed(&far).is_empty());
}

#[test]
fn the_folders_are_the_sessions_own_and_the_one_this_process_left() {
    let s = Seat::new();
    let home = s.root.join("cfg");
    std::fs::create_dir_all(home.join("projects/p")).unwrap();
    for sid in ["new", "old"] { std::fs::write(home.join(format!("projects/p/{sid}.jsonl")), "{}\n").unwrap(); }
    let record = |at: f64| json!({"config_home": home, "session": "new", "session_prev": "old", "session_prev_at": at}).as_object().cloned().unwrap();
    let named = |at: f64| folders(&record(at), "new", T0).unwrap().iter().map(|d| d.parent().unwrap().file_name().unwrap().to_str().unwrap().to_owned()).collect::<Vec<_>>();
    assert_eq!(named(T0 + 1.0), ["new", "old"]);
    assert_eq!(named(T0 - 1.0), ["new"], "left by an earlier process, whose helpers were counted then");
}

/// danger: stuck: helperdoor::living re-reads all .meta.json and 256 KiB transcript tails uncached on every call (4.4 GB / 733 MB per call in lane-fill-nudge)
#[test]
fn living_caches_settled_helper_metas_and_tails_across_calls() {
    use std::io::Write;
    let s = Seat::new();
    let sub = s.root.join("p/sess/subagents");
    std::fs::create_dir_all(&sub).unwrap();
    let pad = "p".repeat(3800);
    let mut filler = String::with_capacity(280_000);
    for _ in 0..72 {
        filler.push_str(&json!({"type": "progress", "timestamp": "2026-12-20T00:00:00Z", "pad": pad}).to_string());
        filler.push('\n');
    }
    for i in 0..24 {
        let id = format!("old{i:02}");
        std::fs::write(sub.join(format!("agent-{id}.meta.json")), json!({"description": format!("old {i}")}).to_string()).unwrap();
        let u = json!({"type": "user", "timestamp": "2026-12-20T00:00:00Z", "message": {"content": "old brief"}});
        let a = json!({"type": "assistant", "timestamp": "2026-12-20T00:00:10Z", "message": {"content": [{"type": "text", "text": "done"}]}});
        std::fs::write(sub.join(format!("agent-{id}.jsonl")), format!("{u}\n{filler}{a}\n")).unwrap();
    }
    let live_path = sub.join("agent-live01.jsonl");
    std::fs::write(sub.join("agent-live01.meta.json"), json!({"description": "work task/24093"}).to_string()).unwrap();
    let lu = json!({"type": "user", "timestamp": "2026-12-24T00:00:00Z", "message": {"content": "work task/24093 now"}});
    let la = json!({"type": "assistant", "timestamp": "2026-12-24T00:05:00Z", "message": {"content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}}]}});
    std::fs::write(&live_path, format!("{lu}\n{filler}{la}\n")).unwrap();

    let since = fleetd_infra::time::UtcTimestamp::parse_iso_utc("2026-12-24T00:00:00Z").unwrap().as_unix_f64();
    let lp = live_path.clone();
    let census: SubagentCensus = std::sync::Arc::new(move |_| Ok(vec![("live01".into(), lp.clone(), HelperVerdict::Runs(Runs::Working))]));
    let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(10));

    let first = living(std::slice::from_ref(&sub), since, Some(&census));
    assert!(first.unread.is_empty(), "unread: {:?}", first.unread);
    assert_eq!(first.helpers.len(), 1);
    assert_eq!(first.helpers[0].id, "live01");
    assert!(first.helpers[0].brief.contains("task/24093"));

    let mark = fleetd_infra::proc::thread_read_mark();
    for _ in 0..5 {
        let again = living(std::slice::from_ref(&sub), since, Some(&census));
        assert!(again.unread.is_empty());
        assert_eq!(again.helpers.len(), 1);
        assert_eq!(again.helpers[0].id, "live01");
    }
    let delta = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
    assert!(delta < 128 * 1024, "5 repeat living() calls over 25 settled 280 KiB helpers must hit cache (< 128 KiB, got {delta} B)");

    // Invalidation: appending a newer record past `since` to an old transcript must be detected immediately.
    let mut f = std::fs::OpenOptions::new().append(true).open(sub.join("agent-old00.jsonl")).unwrap();
    writeln!(f, "{}", json!({"type": "assistant", "timestamp": "2026-12-24T00:06:00Z", "message": {"content": [{"type": "text", "text": "resumed"}]}})).unwrap();
    drop(f);
    let after = living(std::slice::from_ref(&sub), since, Some(&census));
    assert!(after.unread.iter().any(|u| u.contains("old00")), "cache must invalidate on append: {:?}", after.unread);
    assert!(fleetd_infra::heap::registered().iter().any(|r| r.owner == "seats.helperdoor.digest"), "digest cache must register in heap census");
}

// THE CENSUS (`every_place_that_ends_an_agents_process_is_named_with_how_it_meets_the_door`) moved to
// `fleetd-source-checks/tests/helperdoor_ends.rs` so cross-crate process-stop edits are checked in the fast `"source"` part.

/// The message a restart gives the one helper whose transcript is `transcript`, cut where it stands.
fn told_of(transcript: &str) -> String {
    let s = Seat::new();
    s.meta(HELPER, json!({}));
    std::fs::write(s.dir.join(format!("agent-{HELPER}.jsonl")), transcript).unwrap();
    let door = stopped(&s.root, "s", "sid", &s.dirs(), 0.0, T0 + 920.0).unwrap();
    assert_eq!(door.helpers.len(), 1, "{door:?}");
    first_turn(&door, &s.root).expect("a list")
}

const LONG_CALL: &str = r##"{"type":"user","timestamp":"2026-12-25T05:04:21.000Z","message":{"content":"THE BRIEF"}}
{"type":"assistant","timestamp":"2026-12-25T05:04:25.000Z","message":{"content":[{"type":"tool_use","id":"t1","name":"REPL","input":{"code":"const r = await $`bash /tmp/ticks.sh long-call`.timeout(2400000).nothrow();"}}]}}
{"type":"user","timestamp":"2026-12-25T05:04:25.000Z","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"(dispatched #12)"}]}}
"##;
const JOB_LATE: &str = r##"{"type":"user","timestamp":"2026-12-25T05:04:21.000Z","message":{"content":"THE BRIEF"}}
{"type":"assistant","timestamp":"2026-12-25T05:04:25.000Z","message":{"content":[{"type":"tool_use","id":"t1","name":"REPL","input":{"code":"const r = await $`cd /tmp/w && sleep 560`.timeout(590000);"}}]}}
{"type":"user","timestamp":"2026-12-25T05:04:25.000Z","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"(dispatched #9)"}]}}
{"type":"attachment","timestamp":"2026-12-25T05:13:45.000Z","attachment":{"type":"poll_events","envelopes":["<event nonce=\"x\" kind=\"repl-eval\" at=\"2026-12-25T05:13:45Z\" eval=\"9\" status=\"settled\">\n<result>{ e: 0 }</result>\n</event>"]}}
{"type":"assistant","timestamp":"2026-12-25T05:13:45.000Z","message":{"content":[{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"sleep 560"}}]}}
{"type":"user","timestamp":"2026-12-25T05:13:45.000Z","message":{"content":[{"type":"tool_result","tool_use_id":"t2","content":""}]}}
{"type":"assistant","timestamp":"2026-12-25T05:18:48.000Z","message":{"content":[{"type":"tool_use","id":"t4","name":"REPL","input":{"code":"const r3 = await $`cd /tmp/w && fab test --repo . --detach -- sleep 240`;"}}]}}
{"type":"user","timestamp":"2026-12-25T05:18:48.000Z","message":{"content":[{"type":"tool_result","tool_use_id":"t4","content":"(dispatched #23)"}]}}
{"type":"assistant","timestamp":"2026-12-25T05:18:48.000Z","message":{"content":[{"type":"tool_use","id":"t5","name":"Poll","input":{}}]}}
{"type":"user","timestamp":"2026-12-25T05:18:49.000Z","message":{"content":[{"type":"tool_result","tool_use_id":"t5","content":"<system>nonces: x</system>\n<event nonce=\"x\" kind=\"repl-eval\" at=\"2026-12-25T05:13:45Z\" eval=\"23\" status=\"settled\">\n<result>{ e: 0 }</result>\n</event>"}]}}
{"type":"api-request-blob","message":{"content":[{"type":"tool_use","id":"t4","name":"REPL","input":{"code":"const r3 = await $`cd /tmp/w && fab test --repo . --detach -- sleep 240`;"}}]}}
{"type":"api-request-blob","message":{"content":[{"type":"tool_result","tool_use_id":"t4","content":"(dispatched #23)"}]}}
{"type":"assistant","timestamp":"2026-12-25T05:18:50.000Z","message":{"content":[{"type":"tool_use","id":"t6","name":"REPL","input":{"code":"const r4 = await $`cd /tmp/w && fab job wait job_0123456789abcdef`.nothrow().timeout(600000);"}}]}}
{"type":"user","timestamp":"2026-12-25T05:18:50.000Z","message":{"content":[{"type":"tool_result","tool_use_id":"t6","content":"(dispatched #24)"}]}}
{"type":"assistant","timestamp":"2026-12-25T05:18:50.000Z","message":{"content":[{"type":"tool_use","id":"t7","name":"Poll","input":{}}]}}
"##;

// danger: lost-data: a helper that is not told runs its call a second time.
#[test]
fn a_helper_cut_inside_a_dispatched_script_is_told_of_that_script() {
    let said = told_of(LONG_CALL);
    assert!(said.contains("check what it did before you run it again: REPL: const r = await $`bash /tmp/ticks.sh long-call`"), "{said}");
}

// danger: lost-data: a helper that is not told runs its call a second time.
#[test]
fn a_helper_cut_in_a_poll_is_told_of_the_script_that_runs_not_of_the_poll() {
    let said = told_of(JOB_LATE);
    assert!(said.contains("inside this call") && said.contains("fab job wait job_0123456789abcdef") && !said.contains("Poll:"), "{said}");
    assert!(!said.contains("sleep 560") && !said.contains("sleep 240"), "an ended script is not named: {said}");
}

// danger: lost-data: a helper that is not told runs its call a second time.
#[test]
fn several_open_scripts_are_each_named_newest_last_and_a_told_end_closes_one() {
    let script = |id: &str, n: u8| format!("{}\n{}\n",
        json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": "REPL", "input": {"code": format!("run-{n}")}}]}}),
        json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": format!("(dispatched #{n})")}]}}));
    let both = format!("{LONG_CALL}{}{}", script("a", 13), script("b", 14));
    let said = told_of(&both);
    assert!(said.contains("inside these 3 calls") && said.find("long-call") < said.find("run-13") && said.find("run-13") < said.find("run-14"), "{said}");
    let lost = json!({"type": "attachment", "attachment": {"type": "poll_events", "envelopes": ["<event nonce=\"x\" kind=\"repl-eval\" eval=\"13\" status=\"lost\">gone</event>"]}});
    let said = told_of(&format!("{both}{lost}\n"));
    assert!(said.contains("inside these 2 calls") && !said.contains("run-13"), "{said}");
}

#[test]
fn a_transcript_that_did_not_read_is_said_so_and_never_read_as_no_call() {
    let s = Seat::new();
    s.running(HELPER);
    let mut door = stopped(&s.root, "s", "sid", &s.dirs(), 0.0, T0 + 920.0).unwrap();
    door.unread = vec![format!("the transcript of {HELPER} did not read")];
    let said = first_turn(&door, &s.root).unwrap();
    assert!(said.contains("Your transcript did not read, so what you were running is not known"), "{said}");
}

/// danger: stuck: helperdoor::in_pane and seat-wake/census count callers read 8 MiB CALLS_BYTES per active helper on every poll
#[test]
fn in_pane_counts_active_large_helpers_without_reading_calls_window() {
    let s = Seat::new();
    let home = s.root.join("cfg");
    let proj = home.join("projects/p");
    let sub = proj.join("sid/subagents");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(proj.join("sid.jsonl"), "{}\n").unwrap();
    let since = T0 - 100.0;
    let rec = json!({
        "seat": "s", "handle": "pane-1", "program": "claude",
        "config_home": home, "session": "sid", "started_at": since,
    });
    std::fs::write(s.root.join("s.json"), rec.to_string()).unwrap();
    let pad = "x".repeat(4000);
    let filler_line = format!("{}\n", json!({"type": "progress", "timestamp": crate::record::epoch_ts(T0 - 40.0).unwrap(), "pad": pad}));
    let filler = filler_line.repeat(2400); // ~9.7 MiB > CALLS_BYTES (8 MiB)
    let u = json!({"type": "user", "timestamp": crate::record::epoch_ts(T0 - 50.0).unwrap(), "message": {"content": "work task/24093"}});
    let a = json!({"type": "assistant", "timestamp": crate::record::epoch_ts(T0 - 10.0).unwrap(), "cwd": s.root, "message": {"content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "echo hi"}}]}});
    let mut rows = Vec::new();
    for i in 0..5 {
        let id = format!("act{i:02}");
        std::fs::write(sub.join(format!("agent-{id}.meta.json")), json!({"description": format!("helper {i}")}).to_string()).unwrap();
        let p = sub.join(format!("agent-{id}.jsonl"));
        std::fs::write(&p, format!("{u}\n{filler}{a}\n")).unwrap();
        rows.push((id, p, HelperVerdict::Runs(Runs::Working)));
    }
    let census: SubagentCensus = std::sync::Arc::new(move |_| Ok(rows.clone()));
    // Active helpers are unsettled (mtime within 2s), matching live seat-wake / /seats polls.
    let mark = fleetd_infra::proc::thread_read_mark();
    for _ in 0..5 {
        let got = in_pane(&s.root, "pane-1", Some(&census)).unwrap();
        assert_eq!(got, Some(("s".to_owned(), 5)));
    }
    let delta = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
    assert!(delta < 4 * 1024 * 1024, "5 active count polls over 5x 9.7 MiB helpers must not read 8 MiB CALLS_BYTES (< 4 MiB, got {delta} B)");
}

/// danger: false-green: living_summary and living_brief must agree with living on counts, unread, brief, folder, and lane without reading CALLS_BYTES
#[test]
fn living_summary_and_brief_match_living_without_calls_window() {
    let s = Seat::new();
    let pad = "p".repeat(4000);
    let filler = format!("{}\n", json!({"type": "progress", "timestamp": crate::record::epoch_ts(T0 - 40.0).unwrap(), "pad": pad})).repeat(1000); // ~4 MiB: > TAIL_BYTES (256 KiB), < CALLS_BYTES (8 MiB)
    let u = json!({"type": "user", "timestamp": crate::record::epoch_ts(T0 - 50.0).unwrap(), "message": {"content": "work task/24093"}});
    let open_repl = json!({"type": "assistant", "timestamp": crate::record::epoch_ts(T0 - 45.0).unwrap(), "message": {"content": [{"type": "tool_use", "id": "r1", "name": "REPL", "input": {"code": "long-job"}}]}});
    let disp = json!({"type": "user", "timestamp": crate::record::epoch_ts(T0 - 44.0).unwrap(), "message": {"content": [{"type": "tool_result", "tool_use_id": "r1", "content": "(dispatched #7)"}]}});
    let tail_rec = json!({"type": "assistant", "timestamp": crate::record::epoch_ts(T0 - 5.0).unwrap(), "cwd": s.root, "message": {"content": [{"type": "text", "text": "nearly done"}]}});
    s.meta("a1", json!({"description": "build slice"}));
    std::fs::write(s.dir.join("agent-a1.jsonl"), format!("{u}\n{open_repl}\n{disp}\n{filler}{tail_rec}\n")).unwrap();
    // Torn meta must produce identical unread across summary, brief, and full.
    std::fs::write(s.dir.join("agent-a2.meta.json"), "{torn").unwrap();
    std::fs::write(s.dir.join("agent-a2.jsonl"), format!("{tail_rec}\n")).unwrap();

    let mark = fleetd_infra::proc::thread_read_mark();
    let sum = living_summary(&s.dirs(), T0 - 100.0, None);
    let brf = living_brief(&s.dirs(), T0 - 100.0, None);
    let delta = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
    assert!(delta < 1024 * 1024, "summary+brief over 9.7 MiB helper must stay under 1 MiB (got {delta} B)");

    let full = living(&s.dirs(), T0 - 100.0, None);
    assert_eq!((sum.helpers.len(), brf.helpers.len(), full.helpers.len()), (1, 1, 1));
    assert_eq!(sum.unread, full.unread);
    assert_eq!(brf.unread, full.unread);
    assert_eq!((sum.helpers[0].id.as_str(), sum.helpers[0].what.as_str()), (full.helpers[0].id.as_str(), full.helpers[0].what.as_str()));
    assert_eq!(brf.helpers[0].brief, full.helpers[0].brief);
    assert_eq!(brf.helpers[0].folder, full.helpers[0].folder);
    assert_eq!(brf.helpers[0].lane, full.helpers[0].lane);
    assert_eq!(brf.helpers[0].note, full.helpers[0].note);
    assert!(brf.helpers[0].calls.is_empty(), "brief skips CALLS_BYTES open calls");
    assert!(full.helpers[0].calls.iter().any(|c| c.contains("long-job")), "full keeps CALLS_BYTES open calls: {:?}", full.helpers[0].calls);
}
