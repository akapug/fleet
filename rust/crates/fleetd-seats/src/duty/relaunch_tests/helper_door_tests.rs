use super::*;

const DONE: &str = "a1111111111111111";
const EDITS: &str = "a2222222222222222";
const WAITS: &str = "a3333333333333333";
const JOB: &str = "job_0123456789abcdef01234567";

fn now() -> f64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() }

fn helpers(env: &Env) -> PathBuf { env.root.join("cfg/projects/p").join(SID).join("subagents") }

/// A seat's own record as it stands on disk.
fn seat_record(env: &Env, seat: &str) -> Value {
    serde_json::from_slice(&fs::read(env.root.join(format!("_global/fleetd-front/seats/{seat}.json"))).unwrap()).unwrap()
}

fn row(kind: &str, content: Value) -> String { row_at(now(), kind, content) }

/// A record of after the restart: its stamp holds whole seconds, so it is dated two on.
fn later(kind: &str, content: Value) -> String { row_at(now() + 2.0, kind, content) }

fn row_at(at: f64, kind: &str, content: Value) -> String {
    tline(json!({"type": kind, "timestamp": crate::record::epoch_ts(at).unwrap(), "cwd": "/work/seat", "message": {"role": kind, "content": content}}))
}

// writes: fleet's own
fn add(env: &Env, id: &str, text: &str) {
    use std::io::Write as _;
    let path = helpers(env).join(format!("agent-{id}.jsonl"));
    fs::OpenOptions::new().create(true).append(true).open(path).unwrap().write_all(text.as_bytes()).unwrap();
}

// writes: fleet's own
fn meta(env: &Env, id: &str, what: &str, finished: bool) {
    let mut doc = json!({"agentType": "builder", "description": what, "model": "claude-sonnet-5-6", "spawnDepth": 1});
    if finished { doc["finished"] = json!(true); }
    fs::write(helpers(env).join(format!("agent-{id}.meta.json")), doc.to_string()).unwrap();
}

/// A busy lead with its three helpers, as Claude Code's own files show them.
// writes: fleet's own
fn lead(tag: &str, wait_s: f64, cut_s: f64) -> Env {
    let env = Env::claude(tag, &(quiet_session() + &agent_running()));
    let path = env.root.join("_global/settings.json");
    let mut settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    settings["seats.restart_helpers_wait_s"] = json!(wait_s);
    settings["seats.restart_helpers_cut_s"] = json!(cut_s);
    fs::write(&path, settings.to_string()).unwrap();
    fs::create_dir_all(helpers(&env)).unwrap();
    for (id, what, call) in [
        (DONE, "read the log", json!({"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "/work/log"}})),
        (EDITS, "cure the parser", json!({"type": "tool_use", "id": "t2", "name": "Edit", "input": {"file_path": "/work/parser.rs", "old_string": "a", "new_string": "b"}})),
        (WAITS, "green the suite", json!({"type": "tool_use", "id": "t3", "name": "Bash", "input": {"command": format!("fab job wait {JOB}")}})),
    ] {
        meta(&env, id, what, false);
        add(&env, id, &(row("user", json!(format!("BRIEF of {what}"))) + &row("assistant", json!([call]))));
    }
    env
}

fn first_turn(env: &Env) -> String {
    env.host.seen.lock().unwrap().starts.last().map(|s| s.line.clone()).unwrap_or_default()
}

/// The bound the door runs has passed: its record's own clock is set back, so no test waits.
// writes: fleet's own
fn time_is_up(env: &Env) {
    let path = env.root.join("_global/fleetd-front/seats/me.helpers.json");
    let Ok(bytes) = fs::read(&path) else { return };
    let mut doc: Value = serde_json::from_slice(&bytes).unwrap();
    doc["until"] = json!(now() - 1.0);
    fs::write(&path, doc.to_string()).unwrap();
}

fn typed(env: &Env) -> bool { env.events().iter().any(|e| e == "send \"/exit\" enter=true") }

// danger: lost-data: a timed-out second typer reads or changes the first typer's unfinished line.
#[test]
fn pane_turn_timeout_holds_a_line_without_reading_the_box() {
    let env = Env::claude("turn-timeout-line", &quiet_session());
    let handle = "turn-timeout-line";
    let _owner = crate::host::pane_turn(handle);
    let result = crate::host::Gated::new(&env.host, None, 0.0).with_harness(Some("claude-native"))
        .type_into("me", handle, "second line", &mut |_| {});
    assert!(matches!(result, crate::host::Typed::Held { .. }), "{result:?}");
    assert_eq!(env.host.seen.lock().unwrap().draft_calls, 0);
    assert!(!env.events().iter().any(|e| e.starts_with("send ")));
}

// danger: refusal: a relaunch that outwaits a wake must remain owed, not be dropped or typed into that wake.
#[test]
fn pane_turn_timeout_queues_the_press_and_the_next_look_types_once() {
    let env = Env::claude("turn-timeout-press", &quiet_session());
    fs::create_dir_all(helpers(&env)).unwrap();
    let handle = "turn-timeout-press";
    env.host.seen.lock().unwrap().pane = Some(Pane { handle: handle.into(), alive: true, leader: Some(i64::from(LEADER)), ..Pane::default() });
    env.census.lock().unwrap().rows[0].pane = Some(handle.into());
    let owner = crate::host::pane_turn(handle);
    let (rc, text) = env.relaunch(&["--force"]);
    assert!(rc == 0 && env.queued() && !typed(&env), "{text} {:?}", env.events());
    assert_eq!(env.host.seen.lock().unwrap().draft_calls, 0);
    assert_eq!(queue_doc(&env)[crate::relaunchqueue::TURN_END], true);
    drop(owner);
    let said = env.tick();
    assert_eq!(env.events().iter().filter(|e| *e == "send \"/exit\" enter=true").count(), 1, "{said:?} {:?}", env.events());
}

// danger: lost-data: a helper started after /exit is cut with the old process.
#[test]
fn a_quiet_seat_admits_no_helpers_once_exit_was_typed() {
    let env = Env::claude("exit-pauses", &quiet_session());
    fs::create_dir_all(helpers(&env)).unwrap();
    let (rc, text) = env.relaunch(&[]);
    assert!(rc == 0 && typed(&env), "{text} {:?}", env.events());
    assert!(new_helper_refused(&env), "exit sent but the door still admits helpers: {:?}", queue_doc(&env));
}

// danger: lost-data: without a durable queue, typing /exit leaves a seat down.
#[test]
fn no_exit_without_a_restart_record() {
    let env = Env::claude("queue-unwritable", &quiet_session());
    let queue = env.root.join("_global/fleetd-front/seats/me.relaunch.queued");
    fs::create_dir_all(&queue).unwrap();
    let (rc, text) = env.relaunch(&[]);
    assert!(rc != 0 && text.contains("queued record did not write") && !typed(&env), "{text} {:?}", env.events());
    fs::remove_dir(&queue).unwrap();
    env.host.seen.lock().unwrap().refuse_text = Some("/exit".into());
    let (rc, text) = env.relaunch(&[]);
    assert!(rc != 0 && !env.queued() && !typed(&env), "{text} {:?}", env.events());
}

// danger: reached-people: the relaunch log says its turn has not ended when only its helpers hold it
#[test]
fn a_queued_relaunch_whose_turn_holds_on_helpers_says_the_helpers_not_its_turn() {
    let env = lead("door-holds", 900.0, 120.0);
    let (rc, text) = env.relaunch(&[]);
    assert_eq!(rc, 0, "{text}");
    assert!(env.queued() && !typed(&env), "helpers run, so nothing is typed yet: {text} {:?}", env.events());
    // The look holds the queue on its helpers: the hold leads with the helpers, never opens on the blanket turn phrase.
    let said = env.tick();
    let log = fs::read_to_string(env.root.join("_global/fleetd-front/seats/me.relaunch.log")).unwrap();
    assert!(said.iter().any(|s| s.contains("helper(s) of it run")), "{said:?}");
    let hold = log.lines().find(|l| l.contains("its queued relaunch waits")).unwrap_or_default();
    let reason = hold.split_once(": ").map(|(_, r)| r).unwrap_or_default();
    assert!(!reason.starts_with("its turn has not ended"), "the hold leads with the helpers, not the turn: {hold}");
    assert!(reason.contains("helper(s) of it run"), "{hold}");
}

/// The seat's own turn, as its hooks date it: it runs, or it ended a second ago.
// writes: fleet's own
fn own_turn(env: &Env, runs: bool) {
    let dir = env.root.join("_global/.state/reflex-state").join(SID);
    fs::create_dir_all(&dir).unwrap();
    let mut doc = json!({"call-edges": 2, "turn-opened-at": now() - 60.0, "call-at": now() - 2.0});
    if !runs { doc["turn-ended-at"] = json!(now() - 1.0); }
    fs::write(dir.join("counters.json"), doc.to_string()).unwrap();
}

fn queue_doc(env: &Env) -> Value { serde_json::from_slice(&fs::read(env.root.join("_global/fleetd-front/seats/me.relaunch.queued")).unwrap()).unwrap() }

fn new_helper_refused(env: &Env) -> bool {
    let knobs = crate::helperdoor::Knobs { wait_s: 900.0, cut_s: 120.0, back_s: 1800.0 };
    crate::helperdoor::refusal(&env.root.join("_global/fleetd-front/seats"), "me", "Agent", now(), knobs).is_some()
}

// danger: lost-data: the restart's exit is typed into a running turn, which cuts it or loses the exit
#[test]
fn a_lead_that_is_never_idle_works_on_till_its_end_and_no_exit_goes_into_its_turn() {
    let env = lead("never-idle", 900.0, 120.0);
    own_turn(&env, true);
    let (rc, text) = env.relaunch(&[]);
    assert!(rc == 0 && text.contains("it restarts by ") && text.contains(" PT at the latest"), "{text}");
    env.tick();
    assert!(!new_helper_refused(&env), "it fills its places while it waits");
    time_is_up(&env);
    env.tick();
    assert!(new_helper_refused(&env) && !typed(&env) && queue_doc(&env).get("ends_turn").is_none(), "the last stretch: {:?}", env.events());
    for _ in 0..2 {
        time_is_up(&env);
        env.tick();
        assert!(!typed(&env), "no exit goes into a running turn: {:?}", env.events());
    }
    assert_eq!(queue_doc(&env)["ends_turn"], true, "its hook ends the turn at the next tool call");
    // As Claude Code leaves it then: the call's answer, no reply after it, and the hook's word.
    own_turn(&env, false);
    env.transcript(&(quiet_session() + &later("user", json!([{"type": "tool_result", "tool_use_id": "t9", "content": "ok"}]))
        + &tline(json!({"type": "attachment", "timestamp": crate::record::epoch_ts(now() + 2.0).unwrap(), "attachment": {"type": "hook_stopped_continuation", "hookEvent": "PostToolUse"}}))));
    let said = env.tick();
    assert!(typed(&env), "{said:?} {:?}", env.events());
    env.screen(EXIT_DIALOG);
    env.tick();
    env.exit();
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("queued relaunch fired")), "{said:?}");
    let line = first_turn(&env);
    assert!([DONE, EDITS, WAITS].iter().all(|id| line.contains(id)), "each helper is continued: {line}");
}

// danger: reached-people: a restart that cannot come waits for ever, and the seat keeps its places empty for it
#[test]
fn an_asked_restart_that_did_not_come_by_its_end_is_called_off_once() {
    let mut env = lead("past-its-end", 900.0, 120.0);
    let told = told(&mut env);
    let ask = |env: &Env, who: &str| env.words_as(&json!({"name": who, "capabilities": ["seats.manage"]}), &["seat", "relaunch", "me"], None, Duration::from_secs(60));
    let past = |env: &Env| redo(env, "me.helpers.json", |door| (door["phase"], door["until"]) = (json!("cut"), json!(now() - 121.0)));
    own_turn(&env, true);
    assert_eq!(ask(&env, "lead").0, 0);
    past(&env);
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("called off by fleet")) && !env.queued() && !door_open(&env, "me") && !typed(&env), "{said:?} {:?}", env.events());
    assert!(!new_helper_refused(&env) && env.old_alive());
    for _ in 0..2 { assert!(env.tick().is_empty()); }
    let heard = told.lock().unwrap().clone();
    assert!(heard.len() == 2 && heard[0].0 == "me" && heard[0].1.contains("go on working") && heard[1].0 == "lead", "{heard:?}");

    // As it stood from 2:34 PM on: the exit typed and lost, the word taken back, the door gone.
    assert_eq!(ask(&env, "me").0, 0);
    redo(&env, "me.relaunch.queued", |q| (q["taken_back"], q["typed_at"], q["typed_again"]) = (json!(now() - 3000.0), json!(now() - 3600.0), json!(true)));
    fs::remove_file(env.root.join("_global/fleetd-front/seats/me.helpers.json")).unwrap();
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("called off by fleet")) && !env.queued() && !typed(&env), "{said:?} {:?}", env.events());

    // The owner's press is taken back by him alone.
    assert_eq!(ask(&env, "owner").0, 0);
    past(&env);
    env.tick();
    assert!(env.queued() && !typed(&env), "{:?}", env.events());
}

/// RED ON MAIN: the relaunch of a lead whose helpers never all end waited for ever and typed nothing, and its start named
/// none of them.
#[test]
fn a_busy_lead_restarts_within_its_bounds_and_no_helper_is_lost() {
    let env = lead("door", 900.0, 120.0);
    let (rc, text) = env.relaunch(&[]);
    assert_eq!(rc, 0, "{text}");
    assert!(env.queued() && !typed(&env), "helpers run, so nothing is typed yet: {text} {:?}", env.events());

    // One ends by itself inside the wait.
    add(&env, DONE, &row("assistant", json!([{"type": "text", "text": "the log is clean"}])));
    meta(&env, DONE, "read the log", true);
    env.tick();
    assert!(!typed(&env), "two still run and their time is not up: {:?}", env.events());

    // The wait and then the time to commit pass; no hook dates a turn of the lead.
    for _ in 0..2 {
        time_is_up(&env);
        env.tick();
    }
    assert!(typed(&env), "past its bounds the restart comes: {:?}", env.events());
    env.screen(EXIT_DIALOG);
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("confirmed on \"Exit and stop tasks\"")), "{said:?}");
    env.exit();
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("queued relaunch fired")), "{said:?} {:?}", env.events());

    let line = first_turn(&env);
    for id in [EDITS, WAITS] {
        assert!(line.contains("SendMessage(") && line.contains(id), "its first turn names the call that continues {id}: {line}");
    }
    assert!(line.contains("Read your files again before you edit") && line.contains("/work/parser.rs") && line.contains(JOB), "the cut call and the job are named: {line}");
    assert!(line.contains(&format!("read the log ({DONE})")), "the one that finished is named as finished: {line}");
    let (_, at) = env.seat(&["where", "me"]);
    assert!(at.contains("3 helper(s) before = 1 finished + 0 continued + 0 restarted") && at.contains("2 not back yet"), "{at}");

    // The lead continues one by its id and starts the other again under its old id.
    add(&env, EDITS, &later("user", json!("continue")));
    let fresh = "a4444444444444444";
    meta(&env, fresh, "green the suite, again", false);
    add(&env, fresh, &later("user", json!(format!("You go on for {WAITS}: green the suite"))));
    let said = env.tick();
    let count = "3 helper(s) before = 1 finished + 1 continued + 1 restarted, lost 0";
    assert!(said.iter().any(|s| s.contains(count)), "{said:?}");
    let (_, at) = env.seat(&["where", "me"]);
    assert!(at.contains(count), "{at}");
    let log = fs::read_to_string(env.root.join("_global/fleetd-front/seats/me.relaunch.log")).unwrap();
    assert!(log.contains(count), "{log}");
    assert!(env.tick().is_empty(), "the count is said once");
}

/// Change the JSON file `name` of the seat records.
// writes: fleet's own
fn redo(env: &Env, name: &str, change: impl FnOnce(&mut Value)) {
    let path = env.root.join("_global/fleetd-front/seats").join(name);
    let mut doc: Value = fs::read(&path).map_or(json!({}), |b| serde_json::from_slice(&b).unwrap());
    change(&mut doc);
    fs::write(&path, doc.to_string()).unwrap();
}

fn door_open(env: &Env, seat: &str) -> bool { env.root.join(format!("_global/fleetd-front/seats/{seat}.helpers.json")).exists() }

// danger: stuck: a restart asked before the door was built waits for ever, and the seat never leaves its old version
#[test]
fn a_queued_ask_without_a_door_opens_one_at_the_next_look() {
    let env = lead("door-older", 900.0, 120.0);
    let (_, plan) = env.relaunch(&["--dry-run"]);
    assert!(plan.contains("900 s to end by themselves") && plan.contains("120 s to commit") && !door_open(&env, "me"), "{plan}");
    env.relaunch(&[]);
    fs::remove_file(env.root.join("_global/fleetd-front/seats/me.helpers.json")).unwrap();
    env.tick();
    assert!(door_open(&env, "me") && !typed(&env), "{:?}", env.events());
    for _ in 0..2 {
        time_is_up(&env);
        env.tick();
    }
    assert!(typed(&env), "{:?}", env.events());
}

fn orca_ask() -> String { format!("orca roll: me runs on the old Orca daemon 1.4.312 while 1.4.316 is current; it is relaunched at its idle onto the current one ({})", crate::orcaroll::ENABLED_KEY) }

fn version_ask() -> String { format!("stale binary: it runs 2.1.354. It is asked to relaunch at its idle ({})", crate::harnessver::ENABLED_KEY) }

/// One helper that was briefed and has not ended.
fn one_helper(env: &Env) {
    fs::create_dir_all(helpers(env)).unwrap();
    meta(env, EDITS, "cure the parser", false);
    add(env, EDITS, &row("user", json!("BRIEF of cure the parser")));
}

// danger: lost-data: a new Claude Code or Orca version cuts a seat's running helpers in the middle of their work
#[test]
fn a_version_alone_never_cuts_a_helper_and_says_once_a_day_that_it_waits() {
    never_cuts("door-version", &version_ask());
    never_cuts("door-orca", &orca_ask());
}

// writes: fleet's own
fn never_cuts(tag: &str, why: &str) {
    let mut env = Env::claude(tag, &quiet_session());
    one_helper(&env);
    version_days(&mut env, 0.0);
    let told = told(&mut env);
    let (rc, text) = env.relaunch(&["--why", why]);
    assert!(rc == 0 && text.contains("its lead is told from day 0"), "{text}");
    for _ in 0..3 {
        time_is_up(&env);
        env.tick();
    }
    let (_, status) = env.seat(&["status", "me"]);
    assert!(env.queued() && !door_open(&env, "me") && !typed(&env) && status.contains("its lead is told from day 0"), "{status} {:?}", env.events());
    assert_eq!(told.lock().unwrap().iter().map(|(to, _)| to.clone()).collect::<Vec<_>>(), ["me", "operator"], "once a day each");
    // Days later nothing is cut either.
    redo(&env, "me.relaunch.queued", |q| (q["queued_at"], q["said_at"]) = (json!(now() - 4.0 * 86_400.0), json!(1.0)));
    for _ in 0..3 {
        time_is_up(&env);
        env.tick();
    }
    assert!(!door_open(&env, "me") && !typed(&env), "{:?}", env.events());
    assert!(told.lock().unwrap().iter().any(|(to, text)| to == "operator" && text.contains("still runs its old version")), "{:?}", told.lock().unwrap());
    // The first quiet moment: the helper has ended and so has the turn.
    meta(&env, EDITS, "cure the parser", true);
    let file = fs::OpenOptions::new().write(true).open(helpers(&env).join(format!("agent-{EDITS}.jsonl"))).unwrap();
    file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600)).unwrap();
    turn_ended(&env);
    let said = env.tick();
    assert!(typed(&env), "{said:?} {:?}", env.events());
}

fn version_days(env: &mut Env, days: f64) {
    env.duty.timings.version_restart_days = Some(days);
}

/// What was said, and to whom.
type Told = Arc<Mutex<Vec<(String, String)>>>;

/// Ask for a version with a helper running, date the ask `age_s` back, and give the looks every bound there is.
fn aged_ask(tag: &str, age_s: f64, days: Option<f64>) -> (Env, Told) {
    let armed = launched("toolu_cron", "CronCreate", json!({"cron": "7 * * * *", "prompt": "the hourly check", "recurring": true}), json!({"id": "c1"}));
    let mut env = Env::claude(tag, &(quiet_session() + &armed));
    one_helper(&env);
    if let Some(days) = days { version_days(&mut env, days); }
    let told = told(&mut env);
    assert_eq!(env.relaunch(&["--why", &version_ask()]).0, 0);
    redo(&env, "me.relaunch.queued", |q| q["queued_at"] = json!(now() - age_s));
    for _ in 0..3 {
        time_is_up(&env);
        env.tick();
    }
    (env, told)
}

// danger: stuck: a busy lead is never without a helper, so its restart for a newer version never comes
#[test]
fn a_version_ask_older_than_its_days_takes_the_ordinary_door_and_the_cut_helper_is_continued() {
    let (env, told) = aged_ask("door-aged", 86_400.0 + 60.0, None);
    assert!(typed(&env), "{:?}", env.events());
    let opened = told.lock().unwrap().iter().filter(|(to, text)| to == "operator" && text.contains("restart door is open now")).count();
    assert_eq!(opened, 1, "{:?}", told.lock().unwrap());
    env.screen(EXIT_DIALOG);
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("confirmed on \"Exit and stop tasks\"")), "{said:?} {:?}", env.events());
    env.exit();
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("queued relaunch fired")), "{said:?} {:?}", env.events());
    let line = first_turn(&env);
    assert!(line.contains("SendMessage(") && line.contains(EDITS), "the cut helper is on the list to be continued: {line}");
    assert!(line.contains("CronCreate") && line.contains("the hourly check"), "its timers are named with their calls: {line}");

    for (tag, age_s, days) in [("door-young", 3600.0, None), ("door-never", 400.0 * 86_400.0, Some(0.0))] {
        let (env, _) = aged_ask(tag, age_s, days);
        assert!(env.queued() && !typed(&env) && !door_open(&env, "me"), "{tag}: {:?}", env.events());
    }
}

// danger: stuck: a queued version ask dropped for a rest is asked again as a new one, and its days never run out
#[test]
fn a_version_ask_made_again_counts_from_the_rules_first_ask_of_the_process() {
    let env = Env::claude("door-since", &quiet_session());
    one_helper(&env);
    env.relaunch(&["--why", &version_ask()]);
    let pid: Value = serde_json::from_slice::<Value>(&fs::read(env.root.join("_global/fleetd-front/seats/me.relaunch.queued")).unwrap()).unwrap()["pids"][0][0].clone();
    fs::remove_file(env.root.join("_global/fleetd-front/seats/me.relaunch.queued")).unwrap();
    let state = env.duty.fleet_global().join(".state");
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join(crate::harnessver::RECORD), json!({"v": 1, "readings": {}, "seats": {"me": {"pid": pid, "since": now() - 2.0 * 86_400.0}}}).to_string()).unwrap();
    env.relaunch(&["--why", &version_ask()]);
    env.tick();
    assert!(door_open(&env, "me"), "{:?}", env.events());
}

// danger: lost-data: the version ask ages while the exit question is up, before a late helper has had its grace.
#[test]
fn version_boundary_a_day_is_not_a_helpers_grace() {
    let env = Env::claude("door-aged-dialog", &quiet_session());
    assert_eq!(env.relaunch(&["--why", &version_ask()]).0, 0);
    assert!(typed(&env));
    one_helper(&env);
    let first = now() - 86_460.0;
    redo(&env, "me.relaunch.queued", |q| q["queued_at"] = json!(first));
    env.screen(EXIT_DIALOG);
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("Esc backed it out")), "{said:?} {:?}", env.events());
    let q = crate::relaunchqueue::read(&env.root.join("_global/fleetd-front/seats"), "me").unwrap();
    assert!(q["queued_at"].as_f64().unwrap() < now() - 86_400.0, "a fresh grace must not give the ask another day");
    env.screen("\u{276f} \n");
    let exits = || env.events().iter().filter(|e| e.contains("/exit")).count();
    env.tick();
    assert_eq!(exits(), 1, "still within the helper wait");
    time_is_up(&env);
    env.tick();
    assert_eq!(exits(), 1, "still within the commit window");
    time_is_up(&env);
    env.tick();
    assert_eq!(exits(), 2, "the helper got both windows, not another day");
    env.screen(EXIT_DIALOG);
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("confirmed on")), "{said:?}");
    env.exit();
    env.tick();
    assert!(first_turn(&env).contains(EDITS));
}

// danger: lost-data: a helper first seen at the dialog inherits another helper's expired cut on the next look.
#[test]
fn version_boundary_a_late_helper_does_not_inherit_an_expired_cut() {
    let (env, _) = aged_ask("door-late-cut", 86_460.0, None);
    assert!(typed(&env));
    meta(&env, WAITS, "a delayed brief", false);
    add(&env, WAITS, &row("user", json!("BRIEF of a delayed brief")));
    env.screen(EXIT_DIALOG);
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("Esc backed it out")), "{said:?}");
    env.screen("\u{276f} \n");
    env.tick();
    assert_eq!(env.events().iter().filter(|e| e.contains("/exit")).count(), 1, "{:?}", env.events());
    for _ in 0..2 {
        time_is_up(&env);
        env.tick();
    }
    assert_eq!(env.events().iter().filter(|e| e.contains("/exit")).count(), 2, "repeated reads of the same helpers must not keep extending the wait");
    env.screen(EXIT_DIALOG);
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("confirmed on")), "{said:?}");
    env.exit();
    env.tick();
    let line = first_turn(&env);
    assert!(line.contains(EDITS) && line.contains(WAITS), "{line}");
}

// danger: stuck: a declined first exit leaves a queue whose age begins again on every look.
#[test]
fn version_boundary_a_declined_first_exit_keeps_its_age() {
    let env = Env::claude("door-declined-age", &quiet_session());
    assert_eq!(env.relaunch(&["--why", &version_ask()]).0, 0);
    assert!(typed(&env));
    env.screen("\u{276f} \n");
    // A typed record written before this repair has only the time of typing.
    redo(&env, "me.relaunch.queued", |q| {
        q.as_object_mut().unwrap().remove("queued_at");
        q["typed_at"] = json!(now() - 86_460.0);
    });
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("waits again")), "{said:?}");
    let q = crate::relaunchqueue::read(&env.root.join("_global/fleetd-front/seats"), "me").unwrap();
    assert!(q.get("queued_at").and_then(Value::as_f64).is_some_and(|t| t < now() - 86_400.0), "lost the original ask: {q:?}");
}

// danger: lost-data: the exit question of a version-only restart is answered Exit over a living helper
// danger: stuck: a restart whose exit was declined can be neither called off nor asked again
#[test]
fn a_version_alone_answers_stay_over_a_helper_and_can_then_be_called_off() {
    let why = version_ask();
    let env = Env::claude("door-stay", &quiet_session());
    assert_eq!(env.relaunch(&["--why", why.as_str()]).0, 0);
    assert!(typed(&env), "quiet, so it goes at once: {:?}", env.events());
    let (rc, text) = env.relaunch(&["--call-off", "too soon"]);
    assert!(rc == 1 && text.contains("too late"), "its exit is on its way: {text}");
    // A helper began between the look and the exit; the queue even says forced, as one of the old code does.
    one_helper(&env);
    redo(&env, "me.relaunch.queued", |q| q["forced"] = json!(true));
    env.screen(EXIT_DIALOG);
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("Esc backed it out")), "{said:?} {:?}", env.events());
    let (rc, text) = env.relaunch(&["--call-off", "not now"]);
    assert!(rc == 0 && !env.queued(), "{text}");

    // Declined by another hand: the look finds no question and a living process, and the ask waits again.
    let env = Env::claude("door-reverted", &quiet_session());
    assert_eq!(env.relaunch(&["--why", why.as_str()]).0, 0);
    env.screen("\u{276f} \n");
    redo(&env, "me.relaunch.queued", |q| q["typed_at"] = json!(1.0));
    let said = env.tick();
    assert!(env.queued() && said.iter().any(|s| s.contains("waits again")), "{said:?}");

    // Answered Stay by another hand: no question stands, and the process lives.
    let env = Env::claude("door-declined", &quiet_session());
    assert_eq!(env.relaunch(&["--why", why.as_str()]).0, 0);
    one_helper(&env);
    env.screen("\u{276f} \n");
    redo(&env, "me.relaunch.queued", |q| q["typed_at"] = json!(1.0));
    let (rc, text) = env.relaunch(&["--call-off", "not now"]);
    assert!(rc == 0 && !env.queued(), "{text}");
}

// danger: stuck: a file nobody was ever briefed in counts as a helper that runs, for days
/// They had no end marker and were written after the process began, so both rules that drop a helper let them
/// through.
#[test]
fn a_transcript_nobody_was_briefed_in_is_no_helper() {
    let env = Env::claude("door-stub", &quiet_session());
    fs::create_dir_all(helpers(&env)).unwrap();
    meta(&env, DONE, "splice", false);
    let at = crate::record::epoch_ts(now() - 7200.0).unwrap();
    add(&env, DONE, &(tline(json!({"type": "system", "subtype": "compact_boundary", "timestamp": at})) + &tline(json!({"type": "attachment", "timestamp": at}))));
    let (rc, text) = env.relaunch(&[]);
    assert!(rc == 0 && typed(&env), "{text} {:?}", env.events());
}

// danger: stuck: two leads restart together, or one that never comes back holds every other for ever
#[test]
fn leads_and_experts_restart_one_at_a_time_and_a_lost_one_holds_no_other_for_ever() {
    let held = |tag: &str| {
        let env = lead(tag, 900.0, 120.0);
        redo(&env, "me.json", |r| r["role"] = json!("lead"));
        redo(&env, "boss.json", |r| *r = json!({"seat": "boss", "role": "expert", "harness": "claude-native"}));
        redo(&env, "boss.relaunch.queued", |q| *q = json!({"seat": "boss"}));
        boss(&env, "wait", now() + 900.0);
        let (rc, text) = env.relaunch(&[]);
        assert!(rc == 0 && text.contains("the restart of boss goes first") && !door_open(&env, "me"), "{text}");
        env
    };
    // The other's queue names a process that runs, or a look drops it as no relaunch of anything.
    fn boss(env: &Env, phase: &str, until: f64) {
        redo(env, "boss.helpers.json", |d| *d = json!({"seat": "boss", "session": "b", "by": "x", "phase": phase, "asked_at": now(), "until": until, "since": 0.0, "started_at": null, "work": null, "helpers": []}));
        let mine = env.root.join("_global/fleetd-front/seats/me.relaunch.queued");
        let pids = fs::read(&mine).map_or(Value::Null, |b| serde_json::from_slice::<Value>(&b).unwrap()["pids"].clone());
        redo(env, "boss.relaunch.queued", |q| *q = json!({"seat": "boss", "args": ["boss"], "pids": pids}));
    }
    let env = held("door-leads");
    for (phase, until) in [("wait", now() + 900.0), ("stopped", now()), ("started", now() + 900.0)] {
        boss(&env, phase, until);
        env.tick();
        assert!(!door_open(&env, "me") && !typed(&env), "{phase}: {:?}", env.events());
    }
    // It is back and counted: the next one's door opens.
    boss(&env, "done", now());
    env.tick();
    assert!(door_open(&env, "me") && !typed(&env), "{:?}", env.events());

    // One that never comes back holds the others for seats.restart_helpers_back_s (1800 s) past its bound, and no longer.
    for phase in ["wait", "cut", "stopped", "started"] {
        let env = held(&format!("door-lost-{phase}"));
        boss(&env, phase, now() - if phase == "started" { 1.0 } else { 1801.0 });
        env.tick();
        assert!(door_open(&env, "me"), "{phase}: {:?}", env.events());
    }
}

// danger: stuck: the exit opens a dialog in a pane too narrow to read, and the seat sits at it deaf
/// The two holds joined: the door's time, or `--force`, ends the wait for helpers, never the check that what the
/// exit opens can be read. Red with both sides as they stood: the time that was up dropped the narrow pane's hold
/// with the helpers'.
#[test]
fn a_time_that_is_up_types_no_exit_into_a_pane_too_narrow_to_read() {
    for words in [&[][..], &["--force"]] {
        let env = lead("door-narrow", 900.0, 120.0);
        env.host.seen.lock().unwrap().narrow = Some(Narrow::Stays);
        let (rc, text) = env.relaunch(words);
        assert!(rc == 0 && text.contains("too narrow to read"), "{words:?}: {text}");
        for _ in 0..3 {
            time_is_up(&env);
            env.tick();
        }
        let (_, status) = env.seat(&["status", "me"]);
        assert!(env.queued() && !typed(&env) && status.contains("too narrow to read"), "{words:?}: {status} {:?}", env.events());
        // The pane reads again: the time that is up holds, and the exit is typed.
        env.host.seen.lock().unwrap().narrow = None;
        env.tick();
        assert!(typed(&env), "{words:?}: {:?}", env.events());
    }
}

/// `env` with an integrator for its lead, and what is told to seats.
// writes: fleet's own
fn told(env: &mut Env) -> Told {
    let path = env.root.join("_global/settings.json");
    let mut settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    settings["seats.integrator_seat"] = json!("operator");
    fs::write(&path, settings.to_string()).unwrap();
    let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let into = Arc::clone(&told);
    env.duty.seat_tell = Some(Arc::new(move |to: &str, text: &str, _key: &str| { into.lock().unwrap().push((to.to_owned(), text.to_owned())); Ok(()) }));
    told
}

// writes: fleet's own
fn torn(env: &Env, id: &str) -> (PathBuf, Vec<u8>) {
    let path = helpers(env).join(format!("agent-{id}.meta.json"));
    let whole = fs::read(&path).unwrap();
    fs::write(&path, "{\"agentType\": \"buil").unwrap();
    (path, whole)
}

// danger: lost-data: a helper whose files do not read is cut with its seat, untold and on no list
#[test]
fn a_count_that_does_not_read_never_becomes_force() {
    let mut env = lead("door-unread", 900.0, 120.0);
    let told = told(&mut env);
    let (path, whole) = torn(&env, EDITS);
    // This one runs, and its last record is one long tool result.
    add(&env, WAITS, &row("user", json!([{"type": "tool_result", "tool_use_id": "t9", "content": "x".repeat(300 * 1024)}])));
    let (rc, text) = env.relaunch(&["--force"]);
    assert_eq!(rc, 0, "{text}");
    assert!(env.queued() && !typed(&env) && text.contains(EDITS), "{text} {:?}", env.events());
    for _ in 0..3 {
        time_is_up(&env);
        env.tick();
    }
    assert!(env.queued() && !typed(&env), "its time is up over an unknown count: {:?}", env.events());
    let (_, status) = env.seat(&["status", "me"]);
    assert!(status.contains("did not read") && status.contains(EDITS), "{status}");
    let said = told.lock().unwrap().clone();
    assert!(said.len() == 1 && said[0].0 == "operator" && said[0].1.contains(EDITS), "the lead is told once: {said:?}");

    // It reads again: every helper is known, their time is up, and the exit is typed.
    fs::write(&path, whole).unwrap();
    time_is_up(&env);
    env.tick();
    assert!(typed(&env), "{:?}", env.events());
    let door = fs::read_to_string(env.root.join("_global/fleetd-front/seats/me.helpers.json")).unwrap();
    for id in [DONE, EDITS, WAITS] { assert!(door.contains(id), "{id}: {door}"); }
}

/// Only an explicit `--now` of the owner or the seat's lead goes past an unknown count, and the record says so.
#[test]
fn a_now_past_an_unknown_count_is_the_owners_or_the_leads_and_is_on_record() {
    let mut env = lead("door-unread-now", 900.0, 120.0);
    told(&mut env);
    torn(&env, EDITS);
    env.host.exits = true;
    let built = env.host.clone();
    env.duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(built.clone()) as Box<dyn PaneHost>)));
    for words in [&["--now", "it is slow"][..], &["--no-drain"]] {
        let (rc, text) = env.relaunch(words);
        assert!(rc == 1 && text.contains(EDITS) && text.contains("from the owner or the seat's lead"), "{words:?}: {text}");
    }
    assert!(env.events().is_empty() && env.old_alive(), "{:?}", env.events());
    let lead = json!({"name": "operator", "capabilities": ["seats.manage"]});
    let (rc, text) = env.words_as(&lead, &["seat", "relaunch", "me", "--now", "it must move", "--force"], None, Duration::from_secs(60));
    assert_eq!(rc, 0, "{text} {:?}", env.events());
    let log = fs::read_to_string(env.root.join("_global/fleetd-front/seats/me.relaunch.log")).unwrap();
    assert!(log.contains("--now by operator goes past a count of its helpers that did not read"), "{log}");
    let (_, at) = env.seat(&["where", "me"]);
    assert!(at.contains("did not read") && at.contains(EDITS), "{at}");
    let line = first_turn(&env);
    assert!(line.contains(DONE) && line.contains("Who else ran when it ended is not known"), "{line}");
}

/// `--now` waits for no helper and loses none: the list is made as its process ends.
#[test]
fn a_now_relaunch_names_every_helper_it_cut() {
    let mut env = lead("door-now", 900.0, 120.0);
    env.host.closes = true;
    let built = env.host.clone();
    env.duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(built.clone()) as Box<dyn PaneHost>)));
    let (rc, text) = env.relaunch(&["--no-drain", "--force"]);
    assert_eq!(rc, 0, "{text} {:?}", env.events());
    let line = first_turn(&env);
    for id in [DONE, EDITS, WAITS] { assert!(line.contains(id), "{id}: {line}"); }
    assert!(text.contains("3 helper(s) before = 0 finished + 0 continued + 0 restarted, lost 0; 3 not back yet"), "{text}");
}

// danger: lost-data: a continued helper starts a test again, which cancels the one in flight
#[test]
fn a_cut_helper_is_told_the_fab_jobs_of_its_lane() {
    let mut env = lead("door-jobs", 900.0, 120.0);
    env.host.closes = true;
    let built = env.host.clone();
    env.duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(built.clone()) as Box<dyn PaneHost>)));
    let (tree, bin) = (env.root.join("tree"), env.root.join("bin"));
    fs::create_dir_all(tree.join(".git")).unwrap();
    fs::create_dir_all(&bin).unwrap();
    fs::write(tree.join(".git/HEAD"), "ref: refs/heads/lane/mine\n").unwrap();
    add(&env, EDITS, &row("assistant", json!([{"type": "tool_use", "id": "t4", "name": "Read", "input": {"file_path": tree.join("a.rs")}}])));
    let job = |rid: i64, id: &str, lane: &str, state: &str, ago: Option<f64>| json!({"rid": rid, "id": id, "state": state,
        "serves": {"lane": lane}, "tree": "abcdef0123456789", "tests_of": "cargo test -p x, by name : --lib",
        "argv": ["sh", "-c", "RAW-WORDS"], "created_ms": (now() - 60.0) * 1000.0, "finished_ms": ago.map(|s| (now() - s) * 1000.0)});
    let rows = json!([job(5, "job_running", "lane/mine", "RUNNING", None), job(4, "job_ended", "lane/mine", "SUCCEEDED", Some(30.0)),
        job(3, "job_other", "lane/theirs", "RUNNING", None), job(2, "job_old", "lane/mine", "FAILED", Some(1200.0))]);
    fs::write(bin.join("rows"), rows.to_string()).unwrap();
    fs::write(bin.join("fab"), format!("#!/bin/sh\ncase \"$*\" in *--before*) echo '[]';; *) cat '{}';; esac\n", bin.join("rows").display())).unwrap();
    fs::set_permissions(bin.join("fab"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    env.duty.program_path = Some(bin.into_os_string());
    let (rc, text) = env.relaunch(&["--no-drain", "--force"]);
    assert_eq!(rc, 0, "{text} {:?}", env.events());
    let line = first_turn(&env);
    let call = line.lines().find(|l| l.contains("SendMessage") && l.contains(EDITS)).unwrap_or_default();
    assert!(call.contains("job_running RUNNING tree abcdef012345: cargo test -p x, by name : --lib")
        && call.contains("job_ended SUCCEEDED") && call.contains("Do not start these again: run `fab job wait JOB`"), "{line}");
    assert!(!["job_other", "job_old", "RAW-WORDS"].iter().any(|w| line.contains(w)), "{line}");
}

// danger: stuck: a second exit lands in the first one's dialog, or in the box of the session that comes after it
#[test]
fn a_restart_asked_again_joins_the_exit_already_typed() {
    let env = lead("door-again", 900.0, 120.0);
    assert_eq!(env.relaunch(&[]).0, 0);
    for _ in 0..2 {
        time_is_up(&env);
        env.tick();
    }
    let exits = |env: &Env| env.events().iter().filter(|e| e.contains("/exit")).count();
    assert_eq!(exits(&env), 1, "{:?}", env.events());
    env.screen(EXIT_DIALOG);
    for words in [&[][..], &["--force"], &["--keep-rest"]] {
        let (rc, text) = env.relaunch(words);
        assert!(rc == 0 && text.contains("joins it: nothing more was typed"), "{words:?}: {text}");
    }
    assert_eq!(exits(&env), 1, "{:?}", env.events());
    // The first one's queue goes on where it was, and starts the seat with the last ask's words.
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("confirmed on \"Exit and stop tasks\"")), "{said:?}");
    env.exit();
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("queued relaunch fired")), "{said:?} {:?}", env.events());
    assert_eq!(exits(&env), 1);
}

// danger: lost-data: a restart that was called off ends its seat's process, and the work in it, all the same
/// The look and the call-off cross: one that comes while the look has read the queue is refused, never answered "called off"
/// and then written back or typed.
#[test]
fn a_called_off_restart_never_fires() {
    let mut env = lead("calloff-crossed", 900.0, 120.0);
    type Answer = Arc<Mutex<Option<(i32, String)>>>;
    let (meanwhile, armed): (Answer, _) = (Arc::default(), Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let (into, on, built, duty) = (Arc::clone(&meanwhile), Arc::clone(&armed), env.duty.host_fn.clone().unwrap(), env.duty.sibling());
    env.duty.host_fn = Some(Arc::new(move |name| {
        if on.swap(false, Ordering::Relaxed) {
            let (ans, _) = duty.relaunch_as_kernel("lead", &["me".to_owned(), "--call-off".to_owned(), "not now".to_owned()]);
            *into.lock().unwrap() = Some((ans.rc, ans.lines.into_iter().chain(ans.notes).collect()));
        }
        built(name)
    }));
    assert_eq!(env.relaunch(&[]).0, 0);
    time_is_up(&env);
    env.tick();
    armed.store(true, Ordering::Relaxed);
    time_is_up(&env);
    env.tick();
    let (rc, text) = meanwhile.lock().unwrap().take().expect("the look asked for its pane");
    assert!(rc == 1 && text.contains("being worked on now") && env.queued() && typed(&env), "{rc} {text} {:?}", env.events());
    let (rc, text) = env.relaunch(&["--call-off", "not now"]);
    assert!(rc == 1 && text.contains("too late: /exit is typed") && env.queued(), "{text}");

    let mut env = lead("calloff", 900.0, 120.0);
    let told = told(&mut env);
    assert_eq!(env.relaunch(&[]).0, 0);
    env.tick();
    let (rc, text) = env.relaunch(&["--call-off", "not now"]);
    assert!(rc == 0 && text.contains("lead asked it at") && text.contains("still waited for: ") && text.contains("helper(s) of it run"), "{text}");
    let seats = env.root.join("_global/fleetd-front/seats");
    assert!(!env.queued() && !seats.join("me.helpers.json").exists(), "the seat may start helpers again");
    assert!(fs::read_to_string(seats.join("me.relaunch.log")).unwrap().contains("called off by lead: not now"));
    let said = told.lock().unwrap().clone();
    assert!(said.iter().any(|(to, text)| to == "me" && text.contains("called off by lead")), "{said:?}");
    for id in [DONE, EDITS, WAITS] { meta(&env, id, "ended", true); }
    env.transcript(&quiet_session());
    for _ in 0..3 { env.tick(); }
    assert!(!env.queued() && !typed(&env) && env.old_alive(), "{:?}", env.events());
    let (rc, text) = env.relaunch(&["--call-off", "again"]);
    assert!(rc == 0 && text.contains("no relaunch of me is queued"), "{text}");
}

// danger: stuck: a seat whose process has ended loses the queue that brings it back, and stays down
#[test]
fn a_call_off_over_a_process_that_does_not_read_keeps_the_queue() {
    let env = lead("calloff-unread", 900.0, 120.0);
    assert_eq!(env.relaunch(&[]).0, 0);
    let stat = env.host.old_proc.join("stat");
    fs::remove_file(&stat).unwrap();
    fs::create_dir(&stat).unwrap();
    let (rc, text) = env.relaunch(&["--call-off", "not now"]);
    assert!(rc == 1 && text.contains("still runs is UNKNOWN") && env.queued(), "{text}");
    env.exit();
    let (rc, text) = env.relaunch(&["--call-off", "not now"]);
    assert!(rc == 1 && text.contains("too late: me's process has ended") && env.queued(), "{text}");
}

// danger: revert: somebody's restart is dropped by a person who never saw it
#[test]
fn a_call_off_drops_only_the_press_it_names() {
    let mut env = lead("calloff-whose", 900.0, 120.0);
    told(&mut env);
    let queue = env.root.join("_global/fleetd-front/seats/me.relaunch.queued");
    let doc = || serde_json::from_slice::<Value>(&fs::read(&queue).unwrap()).unwrap();
    let ask = |who: &str, words: &[&str]| env.words_as(&json!({"name": who, "capabilities": ["seats.manage"]}), &[&["seat", "relaunch", "me"], words].concat(), None, Duration::from_secs(60));
    assert_eq!(ask("lead", &[]).0, 0);
    // The press "lead" last saw, some time ago.
    let (mut seen, old) = (doc(), "2026-12-23T08:57:00Z");
    seen["at"] = json!(old);
    fs::write(&queue, seen.to_string()).unwrap();
    assert_eq!(ask("operator", &[]).0, 0);
    for words in [&["--call-off", "not now"][..], &["--call-off", "not now", "--asked-at", old]] {
        let (rc, text) = ask("lead", words);
        assert!(rc == 1 && text.contains("by operator") && doc()["by"] == "operator", "{words:?}: {text}");
    }
    let at = doc()["at"].as_str().unwrap().to_owned();
    let (rc, text) = ask("lead", &["--call-off", "not now", "--asked-at", &at]);
    assert!(rc == 0 && text.contains("operator asked it at") && !env.queued(), "{text}");

    // The owner's press stays his, also when another asks after him.
    assert_eq!(ask("owner", &[]).0, 0);
    assert_eq!(ask("lead", &[]).0, 0);
    let at = doc()["at"].as_str().unwrap().to_owned();
    let (rc, text) = ask("lead", &["--call-off", "not now", "--asked-at", &at]);
    assert!(rc == 1 && text.contains("only owner takes it back") && env.queued(), "{text}");
    assert_eq!(ask("owner", &["--call-off", "not now"]).0, 0);
    assert!(!env.queued() && !typed(&env), "{:?}", env.events());
}

// danger: lost-data: a helper begun while its seat was being stopped is cut and named to nobody
#[test]
fn the_first_turn_carries_the_list_as_the_stop_left_it() {
    const BEGUN: &str = "a5555555555555555";
    let mut env = lead("door-gap", 900.0, 120.0);
    env.host.closes = true;
    let dir = helpers(&env);
    env.host.seen.lock().unwrap().at_place = Some(Box::new(move || {
        fs::write(dir.join(format!("agent-{BEGUN}.meta.json")), json!({"description": "begun in between", "model": "m-1"}).to_string()).unwrap();
        fs::write(dir.join(format!("agent-{BEGUN}.jsonl")), row("user", json!("BRIEF of begun in between"))).unwrap();
        fs::write(dir.join(format!("agent-{DONE}.meta.json")), json!({"description": "read the log", "finished": true}).to_string()).unwrap();
    }));
    let built = env.host.clone();
    env.duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(built.clone()) as Box<dyn PaneHost>)));
    let (rc, text) = env.relaunch(&["--no-drain", "--force"]);
    assert_eq!(rc, 0, "{text} {:?}", env.events());
    let line = first_turn(&env);
    let calls: Vec<bool> = [BEGUN, EDITS, WAITS, DONE].iter().map(|id| line.contains(&format!("\"to\":\"{id}\""))).collect();
    assert_eq!(calls, [true, true, true, false], "it names whom the stop cut, and nobody who ended by itself: {line}");
    assert_eq!(line.matches("This restart cut").count(), 1, "one list: {line}");
}

/// A process that died with no relaunch asked: the start that brings the seat back reads the same list.
#[test]
fn a_crash_leaves_the_list_and_the_next_start_carries_it() {
    let env = lead("door-crash", 900.0, 120.0);
    let runs = env.census.lock().unwrap().clone();
    env.exit();
    let (rc, text) = env.relaunch(&[]);
    assert_eq!(rc, 0, "{text} {:?}", env.events());
    let line = first_turn(&env);
    for id in [DONE, EDITS, WAITS] { assert!(line.contains(id), "{id}: {line}"); }

    // fleetd died with that start in and not said: the next look counts from the start the seat's record names.
    let path = env.root.join("_global/fleetd-front/seats/me.helpers.json");
    let mut door: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    (door["phase"], door["started_at"], door["until"]) = (json!("stopped"), Value::Null, json!(now() - 60.0));
    fs::write(&path, door.to_string()).unwrap();
    env.tick();
    assert!(env.seat(&["where", "me"]).1.contains("stopped with 3 helper(s)"), "no process of it runs");
    *env.census.lock().unwrap() = runs;
    env.tick();
    let (_, at) = env.seat(&["where", "me"]);
    assert!(at.contains("3 helper(s) before") && at.contains("3 not back yet"), "{at}");
}

/// A helper that nobody continued is counted lost, by name.
#[test]
fn a_helper_that_never_came_back_is_counted_lost_by_name() {
    let env = lead("door-lost", 900.0, 120.0);
    env.exit();
    let (rc, text) = env.relaunch(&[]);
    assert_eq!(rc, 0, "{text}");
    time_is_up(&env);
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("lost 3: ") && s.contains(&format!("cure the parser ({EDITS})"))), "{said:?}");
}

// danger: lost-data: the seat is not told on which branch its saved files are
/// The home's refresh (crate::desk) on this door's paths: none for a relaunch called off, one before the start that comes,
/// and a start the host then refuses hands its line on, since the next one finds the home current.
#[test]
fn the_home_moves_once_and_the_start_that_comes_says_so() {
    let env = lead("door-home", 900.0, 120.0);
    let path = env.root.join("_global/settings.json");
    let mut settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    settings["seats.launch_stale_behind_max"] = json!(2);
    fs::write(&path, settings.to_string()).unwrap();
    let home = desk_release_tests::behind(&env);
    let at = || desk_release_tests::git(&home, &["rev-parse", "HEAD"]);
    let was = at();
    assert_eq!(env.relaunch(&[]).0, 0);
    let (rc, text) = env.relaunch(&["--call-off", "not now"]);
    assert!(rc == 0 && !env.queued() && at() == was, "{text}");

    assert_eq!(env.relaunch(&[]).0, 0);
    for _ in 0..2 {
        time_is_up(&env);
        env.tick();
    }
    env.screen(EXIT_DIALOG);
    env.tick();
    assert!(typed(&env) && at() == was, "not under a process that runs: {:?}", env.events());
    env.host.seen.lock().unwrap().refuse_start = true;
    env.exit();
    for _ in 0..2 { env.tick(); }
    assert_eq!((env.queued(), at()), (true, desk_release_tests::git(&env.root.join("trunk"), &["rev-parse", "main"])), "{:?}", env.events());
    env.host.seen.lock().unwrap().refuse_start = false;
    let said = env.tick();
    let (line, log) = (first_turn(&env), fs::read_to_string(env.root.join("_global/fleetd-front/seats/me.relaunch.log")).unwrap());
    let moved = "and now stands on it";
    assert_eq!((env.host.seen.lock().unwrap().starts.len(), line.matches(moved).count(), log.matches(moved).count()), (1, 1, 1), "{said:?} {line}\n{log}");
    assert!(line.contains("SendMessage(") && line.contains(EDITS), "beside its list of helpers: {line}");
}

/// `env` over its bare host, whose pane's end ends the process.
fn closing(env: &mut Env) {
    (env.host.closes, env.host.exits) = (true, true);
    let built = env.host.clone();
    env.duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(built.clone()) as Box<dyn PaneHost>)));
}

// danger: revert: a restart that a setting took back ends its seat's process all the same
#[test]
fn a_restart_the_stale_version_rule_queued_asks_its_rule_again() {
    asks_its_rule_again("rule", crate::harnessver::ENABLED_KEY, &version_ask());
    asks_its_rule_again("orca-rule", crate::orcaroll::ENABLED_KEY, &orca_ask());
}

// writes: fleet's own
fn asks_its_rule_again(name: &str, key: &str, why: &str) {
    let ask = |tag: &str| {
        let env = lead(&format!("{name}-{tag}"), 900.0, 120.0);
        let (rc, text) = env.duty.relaunch_by_kernel("me", &["--why".to_owned(), why.to_owned()]);
        assert!(rc == Some(0) && env.queued(), "{text}");
        env
    };
    let set = |env: &Env, to: Value| {
        let path = env.root.join("_global/settings.json");
        let mut settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        settings[key] = to;
        fs::write(&path, settings.to_string()).unwrap();
    };
    let env = ask("rule-off");
    set(&env, json!(false));
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("its queued relaunch was dropped") && s.contains(key)), "{said:?}");
    assert!(!env.queued() && !typed(&env) && env.old_alive(), "{:?}", env.events());
    // One that a person asked is no restart of that rule.
    assert_eq!(env.relaunch(&[]).0, 0);
    env.tick();
    assert!(env.queued(), "a person's ask stands");

    // A rule takes its own ask back by when it was made, once its reason is gone.
    let env = ask("rule-calls-off");
    let queue = crate::relaunchqueue::read(&env.root.join("_global/fleetd-front/seats"), "me").unwrap();
    let call_off = |at: &str| env.duty.relaunch_by_kernel("me", &["--call-off".to_owned(), "no reason left".to_owned(), "--asked-at".to_owned(), at.to_owned()]);
    let (rc, text) = call_off("2026-01-01T00:00:00Z");
    assert!(rc != Some(0) && env.queued(), "a later ask is not taken back: {text}");
    let (rc, text) = call_off(queue["at"].as_str().unwrap());
    assert!(rc == Some(0) && !env.queued() && env.old_alive(), "{text}");

    let env = ask("rule-on");
    set(&env, json!(true));
    env.tick();
    assert!(env.queued(), "on, it stands");

    let env = ask("rule-unread");
    set(&env, json!("perhaps"));
    for _ in 0..2 {
        time_is_up(&env);
        env.tick();
    }
    let (_, status) = env.seat(&["status", "me"]);
    assert!(env.queued() && !typed(&env) && status.contains("UNKNOWN") && status.contains(key), "{status} {:?}", env.events());
}

// danger: lost-data: the seat waits for a helper that ended with nobody told
/// The restart that waits for nobody opens the door before it ends the process: a helper that ran at the ask and finished
/// while the process ended is named as finished. And the wall switch, which nobody can wait for, goes past a count that does
/// not read, on record.
#[test]
fn a_now_restart_says_what_became_of_each_helper_that_ran_at_the_ask() {
    let mut env = lead("door-now-open", 900.0, 120.0);
    closing(&mut env);
    let dir = helpers(&env);
    env.host.seen.lock().unwrap().at_end = Some(Box::new(move || {
        for id in [DONE, EDITS, WAITS] { fs::write(dir.join(format!("agent-{id}.meta.json")), json!({"description": "it ended", "finished": true}).to_string()).unwrap(); }
    }));
    let (rc, text) = env.relaunch(&["--no-drain", "--force"]);
    assert_eq!(rc, 0, "{text} {:?}", env.events());
    let line = first_turn(&env);
    for id in [DONE, EDITS, WAITS] { assert!(line.contains("Finished by themselves before it") && line.contains(id) && !line.contains(&format!("\"to\":\"{id}\"")), "{id}: {line}"); }

    let mut env = lead("door-now-wall", 900.0, 120.0);
    closing(&mut env);
    torn(&env, EDITS);
    let (ans, _) = env.duty.relaunch_as_kernel("fleet-autoswitch", &["me".to_owned(), "--now".to_owned(), "its account is walled".to_owned()]);
    assert_eq!(ans.rc, 0, "{:?} {:?}", ans.lines, ans.notes);
    let line = first_turn(&env);
    assert!(line.contains(DONE) && line.contains("Who else ran when it ended is not known"), "{line}");
}

// danger: lost-data: helpers are cut by a stop, close, or relaunch (--now / --no-drain) whose asker never heard that they ran
#[test]
fn a_stop_or_close_over_running_helpers_is_refused_once_with_the_command_that_goes_on() {
    for (verb, words, on, wall_passes) in [
        ("stop", &["seat", "stop", "me"][..], "fleet seat stop me --force", false),
        ("close", &["seat", "close", "me", "--because", "set down"][..], "fleet seat close me --because 'set down' --force", false),
        ("relaunch-now", &["seat", "relaunch", "me", "--now", "move it"][..], "fleet seat relaunch me --now 'move it' --force", true),
        ("relaunch-no-drain", &["seat", "relaunch", "me", "--no-drain"][..], "fleet seat relaunch me --no-drain --force", true),
    ] {
        let built = |tag: &str| { let mut env = lead(&format!("{verb}-{tag}"), 900.0, 120.0); closing(&mut env); env };
        let env = built("held");
        let (rc, text) = env.words(words);
        assert!(rc == 1 && [DONE, EDITS, WAITS].iter().all(|id| text.contains(id)) && text.contains(on), "{verb}: {text}");
        assert!(env.events().is_empty() && env.old_alive(), "{verb}: {:?}", env.events());
        let (rc, text) = env.words(&[words, &["--force"]].concat());
        assert!(rc == 0 && !env.old_alive(), "{verb}: {text} {:?}", env.events());
        let (_, at) = env.seat(&["where", "me"]);
        if wall_passes {
            assert!(at.contains("3 helper(s) before"), "{verb}: {at}");
        } else {
            assert!(at.contains("stopped with 3 helper(s)"), "{verb}: {at}");
        }

        let env = built("owner");
        let owner = json!({"name": "owner", "capabilities": ["seats.manage"]});
        let (rc, text) = env.words_as(&owner, words, None, Duration::from_secs(60));
        assert!(rc == 0 && !env.old_alive() && text.contains(EDITS), "{verb} owner: {text} {:?}", env.events());

        if wall_passes {
            let env = built("wall");
            let wall = json!({"name": crate::helperdoor::WALL_SWITCH, "capabilities": ["seats.manage"]});
            let (rc, text) = env.words_as(&wall, words, None, Duration::from_secs(60));
            assert!(rc == 0 && !env.old_alive() && text.contains(EDITS), "{verb} wall: {text} {:?}", env.events());
        }
    }
}

/// The seat's process as its own session's and home's, between its turns: what a park and a node's wire bind to.
fn bound(env: &Env) {
    let cfg = env.root.join("cfg").to_string_lossy().into_owned();
    let mut census = env.census.lock().unwrap();
    census.rows[0].session = Some(SID.to_owned());
    census.rows[0].home = Some(cfg);
}

/// DONE ends by itself while the process is being ended, as its own files say.
fn finishes(dir: &std::path::Path) { fs::write(dir.join(format!("agent-{DONE}.meta.json")), json!({"description": "read the log", "finished": true}).to_string()).unwrap(); }

/// The next start names the two that were cut with their calls, and the one that finished as finished.
fn names_each(env: &Env) {
    let line = first_turn(env);
    for id in [EDITS, WAITS] { assert!(line.contains(&format!("\"to\":\"{id}\"")), "{id}: {line} {:?}", env.events()); }
    assert!(line.contains(&format!("Finished by themselves before it: read the log ({DONE})")) && !line.contains(&format!("\"to\":\"{DONE}\"")), "{line}");
}

fn drain_me(env: &Env) -> fleetd_infra::duty::CliAnswer {
    let caller = json!({"name": "operator", "capabilities": ["seats.manage"]});
    let request = serde_json::Map::new();
    let call = Call { op: WORDS_OP, request: &request, caller: Some(&caller), roster: &NoRoster, deadline: Instant::now() + Duration::from_secs(60) };
    env.duty.fleet(Some(&call), &["drain".to_owned(), "--seat".to_owned(), "me".to_owned()])
}

// danger: lost-data: a whole-fleet drain cuts a lead's helpers and no start names them
#[test]
fn a_fleet_drain_leaves_the_list_the_next_start_carries() {
    let mut env = lead("door-drain", 900.0, 120.0);
    closing(&mut env);
    env.transcript(&quiet_session());
    let answer = drain_me(&env);
    finishes(&helpers(&env));
    assert!(typed(&env) && !env.old_alive(), "{:?} {:?} {:?}", answer.lines, answer.notes, env.events());
    env.exit();
    assert_eq!(env.seat(&["rest", "me", "--end"]).0, 0);
    let (rc, text) = env.seat(&["resume", "me"]);
    assert_eq!(rc, 0, "{text}");
    names_each(&env);
}

// danger: stuck: a whole-fleet drain types /exit into a seat with background work and sits at the exit dialog until exit UNVERIFIED
#[test]
fn a_fleet_drain_answers_the_exit_dialog_within_its_bound_with_helpers_listed() {
    let env = lead("door-drain-dialog", 900.0, 120.0);
    env.transcript(&quiet_session());
    let (dir, census) = (helpers(&env), Arc::clone(&env.census));
    {
        let mut seen = env.host.seen.lock().unwrap();
        seen.dialog_on_exit = Some(EXIT_DIALOG.to_owned());
        seen.at_end = Some(Box::new(move || {
            finishes(&dir);
            *census.lock().unwrap() = Census::default();
        }));
    }
    let answer = drain_me(&env);
    assert_eq!(answer.rc, 0, "{:?} {:?} {:?}", answer.lines, answer.notes, env.events());
    assert!(typed(&env) && env.events().iter().any(|e| e == "send \"\\r\" enter=false") && !env.old_alive(), "{:?}", env.events());
    assert_eq!(env.seat(&["rest", "me", "--end"]).0, 0);
    let (rc, text) = env.seat(&["resume", "me"]);
    assert_eq!(rc, 0, "{text}");
    names_each(&env);
}

/// Its reset is three hours ahead of the real clock the park reads: a fixed one had passed for an hour of every day.
fn walled() -> String {
    let at = (now() as u64 + 3 * 3600) % 86_400;
    let (h, m) = (at / 3600, at % 3600 / 60);
    let (h12, half) = (if h % 12 == 0 { 12 } else { h % 12 }, if h < 12 { "am" } else { "pm" });
    format!("\u{23bf} You've hit your session limit \u{b7} resets {h12}:{m:02}{half} (UTC)\n\u{276f} ")
}

// danger: lost-data: a wall park stops a lead's pane and its wake names no helper
#[test]
fn a_wall_park_that_stops_the_pane_leaves_the_list_the_wake_carries() {
    let mut env = lead("door-park", 900.0, 120.0);
    closing(&mut env);
    env.transcript(&quiet_session());
    bound(&env);
    // A park stops the pane only of a seat proven between turns: its helpers have written nothing for a while.
    let quiet = std::time::SystemTime::now() - Duration::from_secs(3600);
    for entry in fs::read_dir(helpers(&env)).unwrap() {
        fs::File::options().write(true).open(entry.unwrap().path()).unwrap().set_modified(quiet).unwrap();
    }
    // Its hooks saw its turn end, which alone lets a park stop its pane.
    let hooks = env.root.join("_global/.state/reflex-state").join(SID);
    fs::create_dir_all(&hooks).unwrap();
    fs::write(hooks.join("counters.json"), json!({"call-at": now() - 3600.0, "turn-opened-at": now() - 3605.0, "turn-ended-at": now() - 3590.0}).to_string()).unwrap();
    // The park's own facts read the pane through the headless host, which proves it alive against a real process.
    let panes = env.root.join("_global/fleetd-front/panes");
    fs::create_dir_all(&panes).unwrap();
    let stat = fs::read_to_string("/proc/self/stat").unwrap();
    let start: u64 = stat.rsplit_once(") ").unwrap().1.split(' ').nth(19).unwrap().parse().unwrap();
    let banner = walled();
    fs::write(panes.join("pane-1.log"), &banner).unwrap();
    fs::write(panes.join("pane-1.json"), json!({"handle": "pane-1", "pid": std::process::id(), "start": start, "log": panes.join("pane-1.log")}).to_string()).unwrap();
    let record = env.root.join("_global/fleetd-front/seats/me.json");
    let mut doc: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    doc["pane_host"] = json!("headless");
    fs::write(&record, doc.to_string()).unwrap();
    env.panes.lock().unwrap().push(PaneInfo { handle: "pane-1".to_owned(), alive: true, leader: Some(LEADER), title: None });
    let path = env.root.join("_global/settings.json");
    let mut settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    env.duty.timings.pane_list_max_age_s = Some(0.0);
    settings["bones.seathealth.wall_door"] = json!(true);
    settings["bones.seathealth.wall_door_min_s"] = json!(0);
    settings["bones.seathealth.wall_door_stop_min_s"] = json!(0);
    settings["seats.integrator_seat"] = json!("operator");
    fs::write(&path, settings.to_string()).unwrap();
    let chat = env.root.join("chat");
    fs::create_dir_all(&chat).unwrap();
    env.duty.chat_dir = Some(chat);
    env.screen(&banner);
    let (dir, census) = (helpers(&env), Arc::clone(&env.census));
    env.host.seen.lock().unwrap().at_end = Some(Box::new(move || {
        finishes(&dir);
        *census.lock().unwrap() = Census::default();
    }));
    let (rc, text) = env.seat(&["park", "me"]);
    assert!(rc == 0 && !env.old_alive(), "{text} {:?}", env.events());
    env.exit();
    assert_eq!(env.seat(&["unpark", "me"]).0, 0);
    let (rc, text) = env.relaunch(&[]);
    assert_eq!(rc, 0, "{text}");
    names_each(&env);
}

// danger: lost-data: a node's own relaunch cuts its seat's helpers and names none
#[test]
fn a_nodes_own_relaunch_names_each_helper_and_never_says_none_over_what_does_not_read() {
    let wire = |env: &Env| {
        let cwd = env.root.join("repo").to_string_lossy().into_owned();
        env.words(&["seat", "relaunch", "me", "--node-local", "--node", "n1", "--node-session", SID, "--node-cwd", &cwd, "--no-drain", "--force"])
    };
    let node = |tag: &str| {
        let mut env = lead(tag, 900.0, 120.0);
        closing(&mut env);
        env.transcript(&quiet_session());
        bound(&env);
        env
    };
    let env = node("door-node");
    let dir = helpers(&env);
    env.host.seen.lock().unwrap().at_end = Some(Box::new(move || finishes(&dir)));
    let (_, text) = wire(&env);
    assert!(!env.old_alive(), "{text} {:?}", env.events());
    names_each(&env);

    let env = node("door-node-unread");
    torn(&env, EDITS);
    let (rc, text) = wire(&env);
    assert!(rc == 1 && text.contains(EDITS) && text.contains("did not read") && env.old_alive(), "{text} {:?}", env.events());
}

// danger: stuck: an ordinary node-local relaunch injects --no-drain and refuses running helpers with no wait
#[test]
fn an_ordinary_node_relaunch_waits_for_helpers_through_the_helper_door() {
    let wire = |env: &Env, who: &str, extra: &[&str]| {
        let cwd = env.root.join("repo").to_string_lossy().into_owned();
        let mut words = vec!["seat", "relaunch", "me", "--node-local", "--node", "n1", "--node-session", SID, "--node-cwd", &cwd];
        words.extend_from_slice(extra);
        let caller = json!({"name": who, "capabilities": ["seats.manage"]});
        env.words_as(&caller, &words, None, Duration::from_secs(60))
    };
    let node = |tag: &str, wait_s: f64, cut_s: f64| {
        let mut env = lead(tag, wait_s, cut_s);
        env.duty.timings.relaunch_drain_s = Some(0.5);
        closing(&mut env);
        env.transcript(&quiet_session());
        bound(&env);
        turn_ended(&env);
        env
    };
    let watch = |seats_dir: PathBuf, check: Box<dyn Fn(&std::path::Path) -> bool + Send>| {
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (done_bg, saw_bg) = (Arc::clone(&done), Arc::clone(&saw));
        let handle = std::thread::spawn(move || {
            let mut waiter = fleetd_infra::wait::Waiter::new(4096).expect("waiter");
            waiter.watch_dir(&seats_dir).expect("watch seats dir");
            let until = Instant::now() + Duration::from_secs(15);
            while !done_bg.load(Ordering::Relaxed) {
                if check(&seats_dir) {
                    saw_bg.store(true, Ordering::Relaxed);
                    return;
                }
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() { return; }
                let _ = waiter.wait(Some(left));
            }
        });
        (done, saw, handle)
    };

    // 1. Explicit --now or --no-drain without --force still refuses immediately with no wait and no door opened.
    for extra in [&["--no-drain"][..], &["--now", "move it"]] {
        let env = node("door-node-explicit-refuse", 900.0, 120.0);
        let (rc, text) = wire(&env, "lead", extra);
        assert!(rc == 1 && [DONE, EDITS, WAITS].iter().all(|id| text.contains(id)) && text.contains("--force"), "{extra:?}: {text}");
        assert!(env.old_alive() && !door_open(&env, "me"), "{extra:?}: {:?}", env.events());
    }

    // 2. Ordinary restart opens the door, refuses new spawns, and proceeds cleanly as soon as helpers finish.
    let env = node("door-node-wait-finish", 900.0, 120.0);
    let dir = helpers(&env);
    let (done, saw, bg) = watch(env.root.join("_global/fleetd-front/seats"), Box::new(move |seats_dir| {
        let knobs = crate::helperdoor::Knobs { wait_s: 900.0, cut_s: 120.0, back_s: 1800.0 };
        if crate::helperdoor::refusal(seats_dir, "me", "Agent", now(), knobs).is_none() { return false; }
        for id in [DONE, EDITS, WAITS] {
            let _ = fs::write(dir.join(format!("agent-{id}.meta.json")), json!({"description": "ended", "finished": true}).to_string());
        }
        true
    }));
    let (_, text) = wire(&env, "lead", &[]);
    done.store(true, Ordering::Relaxed);
    let _ = fs::write(env.root.join("_global/fleetd-front/seats/.wake"), b"");
    let _ = bg.join();
    assert!(saw.load(Ordering::Relaxed) && !env.old_alive(), "{text} {:?}", env.events());
    let line = first_turn(&env);
    for id in [DONE, EDITS, WAITS] {
        assert!(line.contains("Finished by themselves before it") && line.contains(id) && !line.contains(&format!("\"to\":\"{id}\"")), "{id}: {line}");
    }

    let expire_door = |seats_dir: &std::path::Path| {
        let path = seats_dir.join("me.helpers.json");
        let Ok(bytes) = fs::read(&path) else { return };
        let Ok(mut doc) = serde_json::from_slice::<Value>(&bytes) else { return };
        if doc.get("until").and_then(Value::as_f64).is_some_and(|u| u > now() - 0.5) {
            doc["until"] = json!(now() - 1.0);
            let tmp = path.with_extension("tmp");
            let _ = fs::write(&tmp, doc.to_string()).and_then(|()| fs::rename(&tmp, &path));
        }
    };

    // 3. Helpers outliving wait_s + cut_s are told to commit in Phase::Cut, then cut (cut_due) and named on restart.
    let env = node("door-node-wait-cut", 900.0, 120.0);
    let quiet = std::time::SystemTime::now() - Duration::from_secs(600);
    for entry in fs::read_dir(helpers(&env)).unwrap() {
        fs::File::options().write(true).open(entry.unwrap().path()).unwrap().set_modified(quiet).unwrap();
    }
    let (done, saw, bg) = watch(env.root.join("_global/fleetd-front/seats"), Box::new(move |seats_dir| {
        let Some(d) = crate::helperdoor::read(seats_dir, "me") else { return false; };
        if d.phase == crate::helperdoor::Phase::Cut {
            let told = crate::helperdoor::tell(seats_dir, "me", EDITS, now()).as_deref().is_some_and(|n| n.contains("Commit"));
            expire_door(seats_dir);
            return told;
        }
        expire_door(seats_dir);
        false
    }));
    let dir = helpers(&env);
    env.host.seen.lock().unwrap().at_end = Some(Box::new(move || finishes(&dir)));
    let (_, text) = wire(&env, "lead", &[]);
    done.store(true, Ordering::Relaxed);
    let _ = fs::write(env.root.join("_global/fleetd-front/seats/.wake"), b"");
    let _ = bg.join();
    assert!(saw.load(Ordering::Relaxed) && !env.old_alive(), "{text} {:?}", env.events());
    names_each(&env);

    // 4. Unreadable helper count past the door's bound still refuses and leaves no door open.
    let env = node("door-node-wait-unread", 900.0, 120.0);
    torn(&env, EDITS);
    let (done, _, bg) = watch(env.root.join("_global/fleetd-front/seats"), Box::new(move |seats_dir| {
        expire_door(seats_dir);
        false
    }));
    let (rc, text) = wire(&env, "lead", &[]);
    done.store(true, Ordering::Relaxed);
    let _ = fs::write(env.root.join("_global/fleetd-front/seats/.wake"), b"");
    let _ = bg.join();
    assert!(rc == 1 && text.contains(EDITS) && text.contains("did not read") && env.old_alive() && !door_open(&env, "me"), "{text} {:?}", env.events());

    // 5. Owner, --force, and WALL_SWITCH skip the 900s helper wait and proceed at once.
    for (tag, who, extra) in [("owner", "owner", &[][..]), ("force", "lead", &["--force"][..]), ("wall", crate::helperdoor::WALL_SWITCH, &[][..])] {
        let env = node(&format!("door-node-skip-{tag}"), 900.0, 120.0);
        let dir = helpers(&env);
        env.host.seen.lock().unwrap().at_end = Some(Box::new(move || finishes(&dir)));
        let (_, text) = wire(&env, who, extra);
        assert!(!env.old_alive(), "{tag}: {text} {:?}", env.events());
        names_each(&env);
    }
}

// danger: stuck: a lead whose own turn ended while helpers run is reported "its turn has not ended" instead of waiting for N helpers
#[test]
fn relaunch_log_and_status_say_waits_for_helpers_when_only_helpers_run_and_turn_not_ended_only_mid_turn() {
    let env = lead("orca-14848", 900.0, 120.0);
    let hooks_dir = env.root.join("_global/.state/reflex-state").join(SID);
    fs::create_dir_all(&hooks_dir).unwrap();
    let write_hooks = |opened: f64, call: f64, ended: f64, helper_call: f64| {
        fs::write(
            hooks_dir.join("counters.json"),
            json!({
                "turn-opened-at": opened,
                "call-at": call,
                "turn-ended-at": ended,
                "helper-call-at": helper_call,
            })
            .to_string(),
        )
        .unwrap();
    };
    let log_text = || fs::read_to_string(env.root.join("_global/fleetd-front/seats/me.relaunch.log")).unwrap_or_default();

    // Seat's own turn ended 20s ago; a helper called a tool 3s ago and subagent transcripts are fresh.
    let t = now();
    write_hooks(t - 60.0, t - 40.0, t - 20.0, t - 3.0);
    // Main transcript ends cleanly too (no mid-turn tool_use after turn-ended-at); pane footer shows running helpers.
    env.transcript(&(quiet_session() + &tline(json!({"type": "system", "subtype": "turn_duration", "timestamp": crate::record::epoch_ts(t - 20.0).unwrap()}))));
    env.screen("  \u{23f5}\u{23f5} bypass permissions on \u{b7} 3 background tasks\n  \u{25cf} main\n  \u{25ef} builder  Running tests \u{b7} \u{2193} 195.5k tokens");

    let (rc, text) = env.relaunch(&[]);
    assert_eq!(rc, 0, "{text}");
    assert!(env.queued() && !typed(&env), "{text} {:?}", env.events());

    // 3 helpers running, own turn over -> log & status say "waits for 3 helpers", NOT "its turn has not ended".
    let said = env.tick();
    let (_, status) = env.seat(&["status", "me"]);
    let log = log_text();
    assert!(said.iter().any(|s| s.contains("waits for 3 helpers")), "{said:?}");
    assert!(log.contains("waits for 3 helpers") && !log.contains("its turn has not ended"), "log:\n{log}");
    assert!(status.contains("waits for 3 helpers") && !status.contains("its turn has not ended"), "status:\n{status}");

    // Pane token counter ticking does not spam the log on every tick.
    env.screen("  \u{23f5}\u{23f5} bypass permissions on \u{b7} 3 background tasks\n  \u{25cf} main\n  \u{25ef} builder  Running tests \u{b7} \u{2193} 201.2k tokens");
    assert!(env.tick().is_empty(), "token counter drift must not rewrite held status");

    // 2 helpers left -> "waits for 2 helpers".
    meta(&env, DONE, "read the log", true);
    let said = env.tick();
    let (_, status) = env.seat(&["status", "me"]);
    assert!(said.iter().any(|s| s.contains("waits for 2 helpers")), "{said:?}");
    assert!(status.contains("waits for 2 helpers") && !status.contains("its turn has not ended"), "{status}");

    // 1 helper left, and past 600 s -> STILL "waits for 1 helper", never "its turn has not ended within 600s".
    meta(&env, EDITS, "cure the parser", true);
    redo(&env, "me.relaunch.queued", |q| q["queued_at"] = json!(now() - 700.0));
    let said = env.tick();
    let (_, status) = env.seat(&["status", "me"]);
    assert!(said.iter().any(|s| s.contains("waits for 1 helper")), "{said:?}");
    assert!(status.contains("waits for 1 helper") && !status.contains("its turn has not ended"), "{status}");

    // Now the seat's OWN turn genuinely opens -> BOTH log and status say "its turn has not ended".
    let t2 = now();
    write_hooks(t2 - 2.0, t2 - 1.0, t2 - 30.0, t2 - 3.0);
    let said = env.tick();
    let (_, status) = env.seat(&["status", "me"]);
    let log = log_text();
    assert!(said.iter().any(|s| s.contains("its turn has not ended")), "{said:?}");
    assert!(status.contains("its turn has not ended"), "{status}");
    assert!(log.contains("its turn has not ended"), "{log}");

    // Own turn ends again and the last helper finishes (even with fresh helper-call-at and fresh subagent mtime < 300s)
    // -> types /exit at once instead of waiting 300s for seats.working_write_s.
    let t3 = now();
    write_hooks(t3 - 10.0, t3 - 5.0, t3 - 2.0, t3 - 1.0);
    meta(&env, WAITS, "green the suite", true);
    env.screen("\u{276f} \n");
    let said = env.tick();
    assert!(typed(&env), "last helper ended and own turn ended -> must type /exit immediately: {said:?} {:?}", env.events());
}

// danger: stuck: a restart without helpers waits past the first turn end
#[test]
fn a_restart_without_helpers_goes_at_the_first_turn_end() {
    // 1. Claude Code seat with no running helpers (including one that just finished 2s ago, hot helper-call-at):
    //    nothing goes into the running turn; /exit is typed at its end, its dialog confirmed, and it restarts once the process ends.
    let env = Env::claude("no-helpers-claude", &quiet_session());
    fs::create_dir_all(helpers(&env)).unwrap();
    meta(&env, DONE, "just finished", true);
    add(&env, DONE, &row("assistant", json!([{"type": "text", "text": "done"}])));
    let hooks_dir = env.root.join("_global/.state/reflex-state").join(SID);
    fs::create_dir_all(&hooks_dir).unwrap();
    let t = now();
    fs::write(
        hooks_dir.join("counters.json"),
        json!({"turn-opened-at": t - 5.0, "call-at": t - 2.0, "turn-ended-at": t - 10.0, "helper-call-at": t - 1.0}).to_string(),
    )
    .unwrap();
    for words in [&[][..], &["--force"]] {
        let (rc, text) = env.relaunch(words);
        assert!(rc == 0 && text.contains("queued") && !typed(&env), "an exit cuts the turn it is typed into: {text} {:?}", env.events());
    }
    own_turn(&env, false);
    env.tick();
    assert!(typed(&env), "without helpers it goes at the first turn end: {:?}", env.events());
    env.screen(EXIT_DIALOG);
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("confirmed on \"Exit and stop tasks\"")), "{said:?}");
    env.exit();
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("queued relaunch fired")), "{said:?}");
    assert!(!env.queued(), "queue clears once restarted");

    // 2. Vendor seat without helpers, mid-turn: queued to turn end and fires at the first turn end.
    let env = Env::new("no-helpers-vendor", "", true, false, json!({}));
    let (rc, text) = env.relaunch(&[]);
    assert_eq!(rc, 0, "{text}");
    assert!(env.events().is_empty() && env.queued(), "mid-turn vendor waits: {text}");
    turn_ended(&env);
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("fired at its turn end")), "{said:?} {:?}", env.events());
    assert!(!env.queued());
}

// danger: reached-people: a mid-turn version-only relaunch says "asked for its version alone..., so its turn has not ended" and prints the version clause twice
#[test]
fn version_only_mid_turn_hold_does_not_blame_version_or_duplicate_until() {
    let mut env = Env::claude("version-mid-turn", &(quiet_session() + &agent_running()));
    one_helper(&env);
    version_days(&mut env, 0.0);
    let (rc, text) = env.relaunch(&["--why", &version_ask()]);
    assert_eq!(rc, 0, "{text}");
    // Age past 600 s while its own turn is open.
    redo(&env, "me.relaunch.queued", |q| q["queued_at"] = json!(now() - 700.0));
    let said = env.tick();
    let line = said.iter().find(|s| s.contains("its queued relaunch waits")).unwrap_or_else(|| panic!("{said:?}"));
    let reason = line.split_once("its queued relaunch waits: ").map(|(_, r)| r).unwrap_or(line);
    assert!(reason.starts_with("its turn has not ended"), "version-only mid-turn hold must open with turn phrase: {reason}");
    assert!(!reason.contains(", so its turn has not ended"), "must not blame version ask for open turn: {reason}");
    assert_eq!(reason.matches("asked for its version alone").count(), 1, "must not duplicate version clause: {reason}");
}

// danger: stuck: promise_step takes the word back at cut_end + 5s before queued_turn_end can type /exit, aborting the restart and releasing held chat rows
#[test]
fn promise_counts_from_later_of_quiet_turn_and_helper_door_end() {
    use crate::relaunchqueue as q;
    let env = lead("promise-after-cut", 900.0, 120.0);
    let records = env.root.join("_global/fleetd-front/seats");
    let (rc, text) = env.relaunch(&[]);
    assert_eq!(rc, 0, "{text}");
    assert!(env.queued() && !typed(&env), "{text}");

    // Move the helper door to Phase::Cut whose cut wait ended 5s ago (T = now - 5), with quiet_at 16 min ago (960s > 600s).
    let t_cut_end = now() - 5.0;
    redo(&env, "me.relaunch.queued", |doc| {
        doc[q::QUIET_AT] = json!(t_cut_end - 960.0);
        doc[q::QUEUED_AT] = json!(t_cut_end - 1020.0);
    });
    redo(&env, "me.helpers.json", |door| {
        door["phase"] = json!("cut");
        door["until"] = json!(t_cut_end);
    });

    // At T + 5s: the word MUST still stand (not taken back) and queued_turn_end MUST type /exit immediately!
    let said = env.tick();
    assert!(
        !said.iter().any(|s| s.contains("took back its word")),
        "at T+5s past cut end, promise must count from max(quiet_at, door_end), not take back: {said:?}"
    );
    assert!(q::promised(&records, "me"), "word must still stand while /exit waits for dialog/exit");
    assert!(typed(&env), "queued_turn_end must type /exit at T+5s instead of promise_step aborting it: {said:?} {:?}", env.events());

    // While /exit waits for the exit dialog (still < 600s after T), the word STILL stands so ordinary chat stays held.
    let said2 = env.tick();
    assert!(!said2.iter().any(|s| s.contains("took back its word")), "word stays standing after /exit typed: {said2:?}");
    assert!(q::promised(&records, "me"), "promised stays true while exit dialog / turn end finishes");

    // Only if stuck past 600 s AFTER door_end does promise_step finally take back the word.
    redo(&env, "me.helpers.json", |door| {
        door["until"] = json!(now() - 605.0);
    });
    let said3 = env.tick();
    assert!(said3.iter().any(|s| s.contains("took back its word")), "overdue past door_end + bound takes back: {said3:?}");
    assert!(!q::promised(&records, "me"));
}

// writes: fleet's own
fn devin_fixture(tag: &str, initial: i64, settings: Value) -> (Env, rusqlite::Connection, Arc<std::sync::atomic::AtomicI64>) {
    let mut env = Env::new(tag, "", true, false, settings);
    let data = env.root.join("data");
    fs::create_dir_all(data.join("devin/cli/session_locks")).unwrap();
    fs::write(data.join("devin/cli/session_locks").join(format!("{SID}.lock")), OLD_PID.to_string()).unwrap();
    let con = rusqlite::Connection::open(data.join(crate::devinstore::STORE)).unwrap();
    con.execute_batch(
        "create table sessions (id text, main_chain_id integer, working_directory text);
         create table message_nodes (session_id text, node_id integer, parent_node_id integer, chat_message text, created_at integer);",
    )
    .unwrap();
    con.execute("insert into sessions values (?1, 1, '')", [SID]).unwrap();
    let at = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64() as i64 - 60;
    con.execute(
        "insert into message_nodes values (?1, 1, null, ?2, ?3)",
        rusqlite::params![SID, json!({"role": "assistant", "content": "x"}).to_string(), at],
    )
    .unwrap();
    let rec_path = env.root.join("_global/fleetd-front/seats/me.json");
    let mut rec: Value = serde_json::from_slice(&fs::read(&rec_path).unwrap()).unwrap();
    rec["agent_cmd"] = json!(format!("env XDG_DATA_HOME={} devin", data.display()));
    fs::write(&rec_path, rec.to_string()).unwrap();
    let helpers = Arc::new(std::sync::atomic::AtomicI64::new(initial));
    let count = Arc::clone(&helpers);
    env.duty.devin_subagents = Some(Arc::new(move |_: &std::path::Path, _: &str, _: Option<f64>| {
        u64::try_from(count.load(Ordering::SeqCst)).map_err(|_| "sessions.db did not read".to_owned())
    }));
    (env, con, helpers)
}

// danger: lost-data: an over-limit restart leaves the fresh seat unable to identify unfinished work.
#[test]
fn outgrown_devin_names_only_unfinished_helpers_on_the_fresh_turn() {
    let (mut env, con, helpers) = devin_fixture("devin-outgrown-door", 3, json!({
        "seat.devin_resume_max_nodes": 1, "seats.restart_helpers_wait_s": 900, "seats.restart_helpers_cut_s": 120
    }));
    con.execute("insert into message_nodes values (?1, 2, 1, '{}', 0)", [SID]).unwrap();
    let folder = env.root.join("lane");
    fs::create_dir_all(folder.join(".git")).unwrap();
    fs::write(folder.join(".git/HEAD"), "ref: refs/heads/lane/toy").unwrap();
    let brief = crate::devinlive::Brief { agent: EDITS.into(), title: "Repair drain".into(), task: format!("PRIVATE TASK {} {JOB}", folder.display()) };
    let live = Arc::clone(&helpers);
    let incomplete = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let partial = Arc::clone(&incomplete);
    env.duty.helper_lines = Some(Arc::new(move |record, pids, _| {
        use crate::helperdoor::devin_line;
        assert_eq!(record["session"], SID);
        assert!(pids.contains(&OLD_PID));
        if partial.load(Ordering::SeqCst) { return Ok(Vec::new()); }
        let mut rows = vec![devin_line(SID, EDITS, Some(&brief)), devin_line(SID, WAITS, None)];
        if live.load(Ordering::SeqCst) == 3 { rows.insert(0, devin_line(SID, DONE, None)); }
        Ok(rows)
    }));
    let seats = env.root.join("_global/fleetd-front/seats");
    let knobs = crate::helperdoor::Knobs { wait_s: 900.0, cut_s: 120.0, back_s: 1800.0 };
    let (rc, text) = env.relaunch(&[]);
    assert!(rc == 0 && env.queued() && env.old_alive() && door_open(&env, "me"), "{rc} {text}");
    assert!(crate::helperdoor::refusal(&seats, "me", crate::seathooks::DEVIN_SPAWN, now(), knobs).is_some());
    // An empty list contradicting the live count, or losing the named reader, proves no finish.
    incomplete.store(true, Ordering::SeqCst);
    for missing in [false, true] {
        let saved = missing.then(|| env.duty.helper_lines.take().unwrap());
        env.tick();
        let door = crate::helperdoor::read(&seats, "me").unwrap();
        assert!(!door.unread.is_empty() && door.helpers.len() == 3 && door.helpers.iter().all(|h| h.fate == crate::helperdoor::Fate::Running), "{door:?}");
        if saved.is_some() { env.duty.helper_lines = saved; }
    }
    incomplete.store(false, Ordering::SeqCst);
    helpers.store(2, Ordering::SeqCst);
    env.tick();
    assert!(env.queued() && env.old_alive());
    time_is_up(&env);
    env.tick();
    assert!(env.queued() && env.old_alive());
    time_is_up(&env);
    let said = env.tick();
    assert!(!env.queued() && !env.old_alive(), "{said:?}");
    let line = first_turn(&env);
    assert!(line.contains("You are starting fresh as seat me") && !line.contains(&format!("-r {SID}")), "{line}");
    for word in ["2 of your 3 helper(s)", "1 finished", EDITS, WAITS, "Repair drain", folder.to_str().unwrap(), JOB, SID] {
        assert!(line.contains(word), "missing {word}: {line}");
    }
    let (unfinished, finished) = line.split_once("Check outcomes separately").unwrap();
    assert!(!unfinished.contains(DONE) && finished.contains(DONE) && !finished.contains(EDITS) && !finished.contains(WAITS), "{line}");
    for word in ["PRIVATE TASK", "send_message", "invoke_subagent", "devin-helper-"] {
        assert!(!line.contains(word), "unexpected {word}: {line}");
    }
}

// danger: lost-data: a helper stopped reporting before the fresh start but its parent got only a partial note.
#[test]
fn outgrown_devin_checks_the_missing_result_even_when_none_were_cut() {
    let (mut env, con, helpers) = devin_fixture("devin-one-ended", 1, json!({"seat.devin_resume_max_nodes": 1}));
    con.execute("insert into message_nodes values (?1, 2, 1, '{}', 0)", [SID]).unwrap();
    let live = Arc::clone(&helpers);
    env.duty.helper_lines = Some(Arc::new(move |_, _, _| {
        Ok(if live.load(Ordering::SeqCst) == 1 { vec![crate::helperdoor::devin_line(SID, DONE, None)] } else { Vec::new() })
    }));
    let (rc, text) = env.relaunch(&[]);
    assert!(rc == 0 && env.queued() && env.old_alive(), "{rc} {text}");
    helpers.store(0, Ordering::SeqCst);
    let said = env.tick();
    assert!(!env.queued() && !env.old_alive(), "{said:?}");
    let line = first_turn(&env);
    for word in ["You are starting fresh as seat me", "cut none", DONE, SID, "no longer observed running", "does not prove a final result", "recover the brief"] {
        assert!(line.contains(word), "missing {word}: {line}");
    }
    assert!(!line.contains("each cut helper") && !line.contains("resume="), "{line}");
}

// danger: stuck: a busy Devin or agy seat's queued restart never opens the helper door, lets new helpers spawn, and waits without bound
#[test]
fn a_busy_devin_seat_restarts_through_the_helper_door_and_counts_helpers() {
    let (mut env, _con, helpers) = devin_fixture(
        "devin-door",
        3,
        json!({"seats.restart_helpers_wait_s": 900.0, "seats.restart_helpers_cut_s": 120.0, "seats.integrator_seat": "lead-a"}),
    );
    let seat_told = told(&mut env);
    let seats = env.root.join("_global/fleetd-front/seats");
    let knobs = crate::helperdoor::Knobs { wait_s: 900.0, cut_s: 120.0, back_s: 1800.0 };

    let (rc, text) = env.relaunch(&["--why", "memory bound: 23194 message nodes over 20000 (seat.devin_resume_max_nodes)"]);
    assert!(rc == 0 && env.queued() && env.old_alive() && door_open(&env, "me"), "{rc} {text}");
    assert!(crate::helperdoor::refusal(&seats, "me", crate::seathooks::DEVIN_SPAWN, now(), knobs).is_some());

    helpers.store(2, Ordering::SeqCst);
    env.tick();
    assert!(env.old_alive() && env.queued());

    time_is_up(&env);
    env.tick();
    assert!(env.old_alive() && env.queued());
    assert!(crate::helperdoor::tell(&seats, "me", "devin-sub-1", now()).as_deref().is_some_and(|n| n.contains("Commit")));
    assert!(crate::helperdoor::tell(&seats, "me", "devin-sub-1", now()).is_none());
    assert!(seat_told.lock().unwrap().iter().any(|(to, msg)| to == "me" && msg.contains("commit")));

    time_is_up(&env);
    let said_fire = env.tick();
    assert!(said_fire.iter().any(|s| s.contains("fired at its turn end")) && !env.queued() && !env.old_alive(), "{said_fire:?}");
    let line = first_turn(&env);
    assert!(line.contains("2 of your 3 helper(s)") && line.contains("1 finished") && !line.contains("SendMessage("), "{line}");

    helpers.store(0, Ordering::SeqCst);
    let new_pid = OLD_PID + 1;
    let new_proc = env.root.join("proc").join(new_pid.to_string());
    fs::create_dir_all(&new_proc).unwrap();
    let mut stat = vec!["S".to_owned(), "1".to_owned()];
    stat.extend((0..17).map(|_| "0".to_owned()));
    stat.extend(["60".to_owned(), "0".to_owned(), "0".to_owned()]);
    fs::write(new_proc.join("stat"), format!("{new_pid} (devin) {}", stat.join(" "))).unwrap();
    fs::write(env.root.join("data/devin/cli/session_locks").join(format!("{SID}.lock")), new_pid.to_string()).unwrap();
    {
        let mut c = env.census.lock().unwrap();
        c.rows.clear();
        c.by_seat.clear();
        c.by_seat.insert("me".into(), vec![new_pid]);
    }
    let said_count = env.tick();
    assert!(
        said_count.iter().any(|s| s.contains("3 helper(s) before") && s.contains("1 finished") && s.contains("2 cut") && s.contains("0 running after")),
        "{said_count:?}"
    );
    assert!(env.tick().is_empty());
}

// danger: stuck: a busy agy seat's queued restart never opens the helper door or refuses new invoke_subagent spawns
#[test]
fn a_busy_agy_seat_opens_the_helper_door_and_refuses_new_helpers() {
    for fresh in [false, true] { agy_door_arm(fresh); }
}

/// A seat of agy whose turn has ended, holding its conversation by the lock that names it: the env and that lock.
// writes: fleet's own
fn agy_seat(tag: &str) -> (Env, PathBuf) {
    let env = Env::new(tag, "", true, true, json!({"seats.restart_helpers_wait_s": 900.0, "seats.restart_helpers_cut_s": 120.0}));
    let agy_home = env.root.join("agy-home/.gemini/antigravity-cli");
    fs::create_dir_all(agy_home.join("presence")).unwrap();
    let transcript = agy_home.join("brain").join(SID).join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    fs::write(&transcript, "{}\n").unwrap();
    let lock_file = agy_home.join("presence").join(format!("{SID}.lock"));
    fs::write(&lock_file, "").unwrap();
    let fd_dir = env.root.join("proc").join(OLD_PID.to_string()).join("fd");
    fs::create_dir_all(&fd_dir).unwrap();
    std::os::unix::fs::symlink(&lock_file, fd_dir.join("3")).unwrap();
    let rec_path = env.root.join("_global/fleetd-front/seats/me.json");
    let mut rec: Value = serde_json::from_slice(&fs::read(&rec_path).unwrap()).unwrap();
    rec["cli"] = json!("agy");
    rec["agent_cmd"] = json!("agy");
    rec["config_home"] = json!(agy_home.to_string_lossy());
    fs::write(&rec_path, rec.to_string()).unwrap();
    turn_ended(&env);
    (env, lock_file)
}

// writes: fleet's own
fn agy_door_arm(fresh: bool) {
    use std::sync::atomic::AtomicI64;
    let (mut env, lock_file) = agy_seat("agy-door");

    let helpers = Arc::new(AtomicI64::new(2));
    let (count_hc, count_live) = (Arc::clone(&helpers), Arc::clone(&helpers));
    env.duty.helper_census = Some(crate::atrest::HelperCensus {
        claude_rows: Arc::new(|_| Ok(Vec::new())),
        devin_sessions: Arc::new(|_, _, _| Ok(Default::default())),
        seat_helpers: Arc::new(move |_, _, _| usize::try_from(count_hc.load(Ordering::SeqCst)).map_err(|_| "unread".to_owned())),
    });
    env.duty.live_subagents = Some(Arc::new(move |_, _, _| u64::try_from(count_live.load(Ordering::SeqCst)).map_err(|_| "unread".to_owned())));
    // The toy agy record: two children the parent's process left unfinished; their last record is from before any start.
    let age = Arc::new(AtomicI64::new(5));
    let aged = Arc::clone(&age);
    env.duty.helper_lines = Some(Arc::new(move |_, _, _| Ok(["one", "two"].iter().map(|n| json!({
        "id": format!("agy-child-{n}"), "label": format!("Build {n}"), "age_s": aged.load(Ordering::SeqCst),
        "brief": format!("/brain/agy-child-{n}/transcript.jsonl"), "folder": "/room",
    })).collect())));
    let seats = env.root.join("_global/fleetd-front/seats");
    let knobs = crate::helperdoor::Knobs { wait_s: 900.0, cut_s: 120.0, back_s: 1800.0 };

    let mut ask = vec!["--why", "memory bound: 12000 MB over 10000 MB (seats.memory_ceiling_mb)"];
    if fresh { ask.push("--fresh"); }
    let (rc, text) = env.relaunch(&ask);
    assert!(rc == 0 && env.queued() && env.old_alive() && door_open(&env, "me"), "{rc} {text}");
    assert!(crate::helperdoor::refusal(&seats, "me", "Agent", now(), knobs).is_some());

    time_is_up(&env);
    env.tick();
    assert!(env.old_alive() && env.queued());
    assert!(crate::helperdoor::tell(&seats, "me", "agy-child-conv-1", now()).as_deref().is_some_and(|n| n.contains("Commit")));
    assert!(crate::helperdoor::tell(&seats, "me", "agy-child-conv-1", now()).is_none());

    time_is_up(&env);
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("fired at its turn end")) && !env.queued() && !env.old_alive(), "{said:?}");
    let line = first_turn(&env);
    for word in ["[agy-child-one]", "[agy-child-two]", "Build one", "send_message", "invoke_subagent", "/brain/agy-child-two/transcript.jsonl"] {
        assert!(line.contains(word), "fresh={fresh} {word}: {line}");
    }

    // The new process holds the conversation; neither child has written since.
    age.store(10_000, Ordering::SeqCst);
    let new_proc = env.root.join("proc").join((OLD_PID + 1).to_string());
    fs::create_dir_all(new_proc.join("fd")).unwrap();
    std::os::unix::fs::symlink(&lock_file, new_proc.join("fd/3")).unwrap();
    let mut stat = vec!["S".to_owned(), "1".to_owned()];
    stat.extend((0..17).map(|_| "0".to_owned()));
    stat.extend(["60".to_owned(), "0".to_owned(), "0".to_owned()]);
    fs::write(new_proc.join("stat"), format!("{} (agy) {}", OLD_PID + 1, stat.join(" "))).unwrap();
    {
        let mut c = env.census.lock().unwrap();
        c.rows.clear();
        c.by_seat.clear();
        c.by_seat.insert("me".into(), vec![OLD_PID + 1]);
    }
    let said = env.tick();
    assert!(said.iter().any(|s| s.contains("2 cut") && s.contains("0 running after")), "fresh={fresh}: {said:?}");
}

// danger: lost-data: an agy helper that works is ended because another only waits, or a restart for memory stands idle while its helpers only wait for a job
#[test]
fn a_restart_does_not_wait_for_helpers_that_only_wait_for_a_fab_job() {
    for (tag, job_only, call, at_once) in [
        ("both-wait", [true, true], "cd /room && fab test -- bash -c 'cargo test'", true),
        ("one-works", [true, false], "fab job wait job_0123456789abcdef01234567", false),
        ("call-works", [true, true], "fab test -- true && git push", false),
        ("cancels", [true, true], "fab test --cancel-on-exit -- true", false),
    ] {
        let (mut env, _lock) = agy_seat(tag);
        env.duty.helper_census = Some(crate::atrest::HelperCensus {
            claude_rows: Arc::new(|_| Ok(Vec::new())),
            devin_sessions: Arc::new(|_, _, _| Ok(Default::default())),
            seat_helpers: Arc::new(|_, _, _| Ok(2)),
        });
        env.duty.live_subagents = Some(Arc::new(|_, _, _| Ok(2)));
        env.duty.helper_lines = Some(Arc::new(move |_, _, _| Ok(["one", "two"].iter().zip(job_only).map(|(n, job_only)| json!({
            "id": format!("agy-child-{n}"), "label": format!("Build {n}"), "job_only": job_only,
            "brief": format!("/brain/agy-child-{n}/transcript.jsonl"), "folder": "/room",
        })).collect())));
        process(&env, 890, OLD_PID, OLD_PID, &["bash", "/g/.state/hooks/.state/hub-cost/scripts/call_9f3a01.sh", call], "pipe:[1]");
        let (rc, text) = env.relaunch(&["--why", "memory bound: 12000 MB over 10000 MB (seats.memory_ceiling_mb)"]);
        if !at_once {
            env.tick();
            assert!(rc == 0 && env.queued() && env.old_alive(), "{tag}: {rc} {text}");
            continue;
        }
        assert!(rc == 0 && !env.queued() && !env.old_alive(), "{tag}: {rc} {text}");
        let line = first_turn(&env);
        for word in ["[agy-child-one]", "[agy-child-two]", "send_message", "fab job wait"] {
            assert!(line.contains(word), "{tag} {word}: {line}");
        }
    }
}

// danger: lost-data: a Claude Code helper that works is ended because another only waits, or a restart for memory stands idle while its helpers only wait for a job
#[test]
fn a_restart_does_not_wait_for_claude_helpers_that_only_wait_for_a_fab_job() {
    let answer = |id: &str| row("user", json!([{"type": "tool_result", "tool_use_id": id, "content": "ok"}]));
    let bash = |id: &str, cmd: &str| row("assistant", json!([{"type": "tool_use", "id": id, "name": "Bash", "input": {"command": cmd}}]));
    let dispatched = |code: &str| row("assistant", json!([{"type": "tool_use", "id": "s1", "name": "REPL", "input": {"code": code}}]))
        + &row("user", json!([{"type": "tool_result", "tool_use_id": "s1", "content": "(dispatched #1)"}]));
    let poll = || row("assistant", json!([{"type": "tool_use", "id": "p1", "name": "Poll", "input": {}}]));
    let shell = |cmd: &str| launched("w2", "Bash", json!({"command": cmd, "run_in_background": true}), json!({"backgroundTaskId": "bsh1"}))
        + &tline(json!({"type": "assistant", "timestamp": crate::record::epoch_ts(now()).unwrap(), "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "I wait."}]}}));
    let script = "const r = await $`cd ${W}; fab test -p x 2>&1 | tail -30`.nothrow().timeout(600000); r.output";
    let command = "cd /room && fab test -- bash -c 'cargo test' 2>&1 | tail -40";
    let cargo = "cargo build";
    for (tag, one, two, beside, at_once) in [
        ("cl-both", bash("w1", command), dispatched(script) + &poll(), None, true),
        ("cl-shell", bash("w1", command), shell("fab job wait job_0123456789abcdef01234567"), None, true),
        ("cl-thinks", bash("w1", command), dispatched(script), None, false),
        ("cl-more", bash("w1", command), dispatched("await $`fab test`; await edit('a', 'b', 'c')") + &poll(), None, false),
        ("cl-hidden", bash("w1", command), dispatched("await $`fab test ${await write('a', 'b')}`") + &poll(), None, false),
        ("cl-tail", bash("w1", command), dispatched("const r = await $`fab test`; r.output, cleanUp()") + &poll(), None, false),
        ("cl-chain", bash("w1", command), bash("w3", "fab test -- true && git push"), None, false),
        ("cl-edits", row("assistant", json!([{"type": "tool_use", "id": "w4", "name": "Edit", "input": {"file_path": "/work/x"}}])), bash("w3", command), None, false),
        ("cl-server", bash("w1", command), shell("npm run dev"), None, false),
        ("cl-lead", bash("w1", command), bash("w3", command), Some(cargo), false),
    ] {
        let env = lead(tag, 900.0, 120.0);
        meta(&env, DONE, "read the log", true);
        add(&env, EDITS, &(answer("t2") + &one));
        add(&env, WAITS, &(answer("t3") + &two));
        // As Claude Code runs a call: its own shell over the hub-cost script, which is given the whole command.
        for (pid, cmd) in [(890, command), (892, beside.unwrap_or(command))] {
            let path = format!("/g/.state/hooks/.state/hub-cost/scripts/toolu_{pid}.sh");
            let outer = format!("source /h/shell-snapshots/snapshot-bash-x.sh && eval 'bash {path} ...'");
            process(&env, pid, OLD_PID, OLD_PID, &["/bin/bash", "-c", &outer], "pipe:[1]");
            process(&env, pid + 1, pid, OLD_PID, &["bash", &path, cmd], "pipe:[1]");
        }
        let (rc, text) = env.relaunch(&[]);
        assert_eq!(rc, 0, "{tag}: {text}");
        if !at_once {
            env.tick();
            assert!(env.queued() && !typed(&env), "{tag}: {text} {:?}", env.events());
            continue;
        }
        assert!(typed(&env), "{tag}: {text} {:?}", env.events());
        env.screen(EXIT_DIALOG);
        env.tick();
        env.exit();
        let said = env.tick();
        assert!(said.iter().any(|s| s.contains("queued relaunch fired")), "{tag}: {said:?} {:?}", env.events());
        let line = first_turn(&env);
        for id in [EDITS, WAITS] {
            let call = line.lines().find(|l| l.contains("SendMessage(") && l.contains(id)).unwrap_or_default();
            assert!(call.contains("You only waited on a fab job: run `fab job wait JOB`") && call.contains("about 10 minutes"), "{tag} {id}: {line}");
        }
    }
}

// danger: lost-data: a version-only ask on a vendor seat cuts helpers, or an unreadable helper count is treated as 0
#[test]
fn a_vendor_version_only_ask_cuts_no_helper_and_unread_is_never_none() {
    let (mut env, _c1, helpers) = devin_fixture("devin-ver-only", 2, json!({}));
    env.duty.timings.version_restart_days = Some(0.0);
    let (rc, text) = env.relaunch(&["--why", &version_ask()]);
    assert!(rc == 0 && env.queued() && !door_open(&env, "me") && env.old_alive(), "{rc} {text}");
    for _ in 0..3 { env.tick(); }
    assert!(env.queued() && !door_open(&env, "me") && env.old_alive());
    helpers.store(0, Ordering::SeqCst);
    assert!(env.tick().iter().any(|s| s.contains("fired at its turn end")));

    let (mut env, _c2, _) = devin_fixture("devin-unread", -1, json!({"seats.restart_helpers_wait_s": 900.0, "seats.restart_helpers_cut_s": 120.0}));
    let lead_told = told(&mut env);
    let (rc, text) = env.relaunch(&["--why", "memory bound: 23194 message nodes over 20000 (seat.devin_resume_max_nodes)"]);
    assert!(rc == 0 && env.queued() && door_open(&env, "me") && env.old_alive(), "{rc} {text}");
    for _ in 0..3 {
        time_is_up(&env);
        env.tick();
    }
    assert!(env.queued() && env.old_alive());
    assert_eq!(lead_told.lock().unwrap().iter().filter(|(to, t)| to == "operator" && t.contains("waits past its bounds")).count(), 1);

    let (env, _c3, _) = devin_fixture("devin-prequeued", 2, json!({"seats.restart_helpers_wait_s": 900.0, "seats.restart_helpers_cut_s": 120.0}));
    assert_eq!(env.relaunch(&["--why", "memory bound: 23194 message nodes over 20000 (seat.devin_resume_max_nodes)"]).0, 0);
    fs::remove_file(env.root.join("_global/fleetd-front/seats/me.helpers.json")).unwrap();
    env.tick();
    assert!(door_open(&env, "me") && env.old_alive());
    for _ in 0..2 {
        time_is_up(&env);
        env.tick();
    }
    assert!(!env.queued() && !env.old_alive());
}

/// The owed rows on a fixture seat, and the rows its chat was asked for.
/// A row asked of the chat: (to whom, the words, the key).
type Asked = Vec<(String, String, String)>;

/// The owed rows that stand on a fixture seat.
fn owed(env: &Env) -> serde_json::Map<String, Value> {
    super::super::cuts::read(&env.root.join("_global/fleetd-front/seats"))
}

/// A stop asked of a seat that owes its opener one row: `seats.integrator_seat`, the last name in the paging order,
/// answers when no record names an opener (`crate::lead::candidates`).
// writes: fleet's own
fn paging_order(env: &mut Env) {
    let settings = env.root.join("_global/settings.json");
    let mut doc: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    doc["seats.integrator_seat"] = json!("tester");
    fs::write(&settings, doc.to_string()).unwrap();
}

// writes: fleet's own
fn opener_as(env: &mut Env, asked_by: &str, words: &[&str]) {
    paging_order(env);
    // The opener is a seat, so a record of its own stands: the lookup that tells a seat from a kernel name finds one,
    // and the start that proves the opener reads it. `me` already has one, and writing it again would overwrite the
    // fixture seat's own record; the record it stands on carries the worktree and the session the relaunch reads, so
    // one of the opener's does too.
    if asked_by != "me" {
        let dir = env.root.join("_global/fleetd-front/seats");
        fs::create_dir_all(&dir).unwrap();
        let mine: Value = fs::read(dir.join("me.json")).map(|b| serde_json::from_slice(&b).unwrap()).unwrap_or_default();
        let seat = json!({"seat": asked_by, "harness": "claude", "worktree": mine["worktree"], "session": mine["session"]});
        fs::write(dir.join(format!("{asked_by}.json")), seat.to_string()).unwrap();
    }
    let caller = json!({"name": asked_by, "capabilities": ["seats.manage"]});
    let (rc, text) = env.words_as(&caller, words, None, Duration::from_secs(60));
    assert_eq!(rc, 0, "the start that proves its opener: {text}");
    if asked_by != "me" {
        assert_eq!(seat_record(env, "me").get(crate::record::OPENED_BY), Some(&json!(asked_by)), "the record names the opener its start proved: {}", seat_record(env, "me"));
    }
}

/// The seat's process goes and the census knows nothing of it: the boot pass's own case, a power outage bringing the
/// pre-boot live set back.
// writes: fleet's own
fn down(env: &mut Env) {
    if env.host.old_proc.exists() { fs::remove_dir_all(&env.host.old_proc).unwrap(); }
    *env.census.lock().unwrap() = Census::default();
}

/// Where a fixture seat's owed rows stand.
fn owed_dir(env: &Env) -> PathBuf { env.root.join("_global/fleetd-front/seats") }

#[test]
fn a_stop_with_helpers_owed_its_opener_one_row_once() {
    let tell = |env: &mut Env, first_fails: bool| {
        let sent = Arc::new(Mutex::new(Asked::new()));
        let held = Arc::clone(&sent);
        env.duty.seat_tell = Some(Arc::new(move |to, body, key| {
            let mut sent = held.lock().unwrap();
            sent.push((to.to_owned(), body.to_owned(), key.to_owned()));
            if first_fails && sent.len() == 1 { Err("chat unavailable".into()) } else { Ok(()) }
        }));
        Arc::clone(&sent)
    };
    let asked = |sent: &Arc<Mutex<Asked>>| sent.lock().unwrap().clone();

    // A stop over running helpers: one row, once, to whoever opened it. Nothing writes `opened_by` here by hand: the
    // start that brings the seat up is asked by `clover`, a seat, and its record carries the opener from there.
    let mut env = lead("cuts-told", 900.0, 120.0);
    closing(&mut env);
    opener_as(&mut env, "clover", &["seat", "relaunch", "me", "--no-drain", "--force"]);
    let sent = tell(&mut env, false);
    let (rc, text) = env.words_as(&json!({"name": "clover", "capabilities": ["seats.manage"]}), &["seat", "stop", "me", "--force"], None, Duration::from_secs(60));
    assert!(rc == 0 && !env.old_alive(), "{text:?}");
    let rows = owed(&env);
    let sent = asked(&sent);
    assert_eq!(sent.len(), 1, "one row, once: {sent:?}");
    let (to, body, key) = &sent[0];
    // The record carries the opener the start proved, and the row goes to THAT seat, not to `tester` of the paging
    // order. `opened_by` standing beside the paging order's own name is what makes this specific: a row sent to `tester`
    // here is the answer before the cure.
    assert_eq!(seat_record(&env, "me").get(crate::record::OPENED_BY), Some(&json!("clover")), "the record names its opener: {}", seat_record(&env, "me"));
    assert!(to == "clover" && body.contains("me") && body.contains("Wake it: `fleet seat relaunch me`")
        && [DONE, EDITS, WAITS].iter().all(|id| body.contains(id)) && key.starts_with("seat-stop-me-"), "{to}: {body} ({key})");
    assert!(rows.is_empty(), "the row went, so none is owed: {rows:?}");
    // A seat's restart of ITSELF keeps the opener it has; an opener whose record is gone is passed over, and the paging
    // order's name, `tester`, answers.
    for (opener, record, want) in [("clover", true, "clover"), ("gone", false, "tester")] {
        let mut again = lead("cuts-self", 900.0, 120.0);
        closing(&mut again);
        let path = owed_dir(&again).join("me.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        doc[crate::record::OPENED_BY] = json!(opener);
        fs::write(&path, doc.to_string()).unwrap();
        if record { fs::write(owed_dir(&again).join(format!("{opener}.json")), json!({"seat": opener, "harness": "claude"}).to_string()).unwrap(); }
        opener_as(&mut again, "me", &["seat", "relaunch", "me", "--no-drain", "--force"]);
        assert_eq!(seat_record(&again, "me").get(crate::record::OPENED_BY), Some(&json!(opener)), "a restart of itself keeps the opener");
        let sent = tell(&mut again, false);
        let (rc, text) = again.words(&["seat", "stop", "me", "--force"]);
        assert!(rc == 0, "{text:?}");
        let sent = asked(&sent);
        assert_eq!(sent.len(), 1, "one row for {opener}: {sent:?}");
        assert_eq!(sent[0].0, want, "who is told for {opener}: {sent:?}");
    }
    // A BOOT RESUME of a STOPPED seat keeps the opener a hand proved. The boot pass runs as `seat-wake`, a name that is
    // spelled like a seat (valid_name passes it) and has no record of its own, so the lookup is what tells it apart and
    // the opener stands.
    let mut boot = lead("cuts-boot", 900.0, 120.0);
    closing(&mut boot);
    // A seat that reads down is resumed by a seat, which proves the opener, and then goes: the outage the boot pass
    // brings back. Its own answer is carried into the message, so a resume that published nothing reads as a failure.
    down(&mut boot);
    opener_as(&mut boot, "clover", &["seat", "resume", "me", "--no-first-turn"]);
    down(&mut boot);
    let boot_res = boot.duty.boot_resume_as_kernel("me").expect("the boot pass brings the seat back");
    assert_eq!(seat_record(&boot, "me").get(crate::record::OPENED_BY), Some(&json!("clover")), "a boot resume of a stopped seat keeps the opener: boot={boot_res:?} record={}", seat_record(&boot, "me"));
    // The same stop again on a quiet seat owes nothing.
    let mut quiet = lead("cuts-quiet", 900.0, 120.0);
    closing(&mut quiet);
    paging_order(&mut quiet);
    let sent = tell(&mut quiet, false);
    let dir = quiet.root.join("cfg/projects/p").join(SID).join("subagents");
    for id in [DONE, EDITS, WAITS] { fs::write(dir.join(format!("agent-{id}.meta.json")), json!({"finished": true}).to_string()).unwrap(); }
    let (rc, text) = quiet.words(&["seat", "stop", "me", "--force"]);
    assert!(rc == 0, "{text:?}");
    let rows = owed(&quiet);
    let sent = asked(&sent);
    assert!(sent.is_empty() && rows.is_empty(), "a quiet agent gives none: {sent:?} {rows:?}");

    // A chat that refuses once: the row is kept and sent on the very next pass.
    let mut env = lead("cuts-retry", 900.0, 120.0);
    closing(&mut env);
    paging_order(&mut env);
    let sent = tell(&mut env, true);
    let (rc, text) = env.words(&["seat", "stop", "me", "--force"]);
    assert!(rc == 0, "{text:?}");
    let rows = owed(&env);
    assert_eq!(rows.len(), 1, "the refused row is kept: {rows:?}");
    assert_eq!(asked(&sent).len(), 1);
    super::super::cuts::deliver(&owed_dir(&env), &owed_dir(&env), env.duty.seat_tell.as_ref()).unwrap();
    let rows = owed(&env);
    let sent = asked(&sent);
    assert!(rows.is_empty() && sent.len() == 2, "sent on the next pass: {rows:?} {sent:?}");
    assert_eq!(sent[0], sent[1], "the same row, not another");
}
