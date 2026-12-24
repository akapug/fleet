use super::*;

const DONE: &str = "a1111111111111111";
const EDITS: &str = "a2222222222222222";
const WAITS: &str = "a3333333333333333";
const JOB: &str = "job_0123456789abcdef01234567";

fn now() -> f64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() }

fn helpers(env: &Env) -> PathBuf { env.root.join("cfg/projects/p").join(SID).join("subagents") }

fn row(kind: &str, content: Value) -> String { row_at(now(), kind, content) }

/// A record of after the restart: its stamp holds whole seconds, so it is dated two on.
fn later(kind: &str, content: Value) -> String { row_at(now() + 2.0, kind, content) }

fn row_at(at: f64, kind: &str, content: Value) -> String {
    tline(json!({"type": kind, "timestamp": crate::record::epoch_ts(at).unwrap(), "cwd": "/work/seat", "message": {"role": kind, "content": content}}))
}

fn add(env: &Env, id: &str, text: &str) {
    use std::io::Write as _;
    let path = helpers(env).join(format!("agent-{id}.jsonl"));
    fs::OpenOptions::new().create(true).append(true).open(path).unwrap().write_all(text.as_bytes()).unwrap();
}

fn meta(env: &Env, id: &str, what: &str, finished: bool) {
    let mut doc = json!({"agentType": "builder", "description": what, "model": "claude-sonnet-5-6", "spawnDepth": 1});
    if finished { doc["finished"] = json!(true); }
    fs::write(helpers(env).join(format!("agent-{id}.meta.json")), doc.to_string()).unwrap();
}

/// A busy lead with its three helpers, as Claude Code's own files show them.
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
fn time_is_up(env: &Env) {
    let path = env.root.join("_global/fleetd-front/seats/me.helpers.json");
    let Ok(bytes) = fs::read(&path) else { return };
    let mut doc: Value = serde_json::from_slice(&bytes).unwrap();
    doc["until"] = json!(1.0);
    fs::write(&path, doc.to_string()).unwrap();
}

fn typed(env: &Env) -> bool { env.events().iter().any(|e| e == "send \"/exit\" enter=true") }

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

    // The wait and then the time to commit pass; the lead's own turn never ended, and Claude Code holds the exit to its end.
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
fn told(env: &mut Env) -> Arc<Mutex<Vec<(String, String)>>> {
    let path = env.root.join("_global/settings.json");
    let mut settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    settings["seats.integrator_seat"] = json!("operator");
    fs::write(&path, settings.to_string()).unwrap();
    let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let into = Arc::clone(&told);
    env.duty.seat_tell = Some(Arc::new(move |to: &str, text: &str, _key: &str| { into.lock().unwrap().push((to.to_owned(), text.to_owned())); Ok(()) }));
    told
}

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
    let (rc, text) = env.words_as(&lead, &["seat", "relaunch", "me", "--now", "it must move"], None, Duration::from_secs(60));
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
    let (rc, text) = env.relaunch(&["--no-drain"]);
    assert_eq!(rc, 0, "{text} {:?}", env.events());
    let line = first_turn(&env);
    for id in [DONE, EDITS, WAITS] { assert!(line.contains(id), "{id}: {line}"); }
    assert!(text.contains("3 helper(s) before = 0 finished + 0 continued + 0 restarted, lost 0; 3 not back yet"), "{text}");
}

// danger: stuck: a second exit lands in the first one's dialog, or in the box of the session that comes after it
#[test]
fn a_restart_asked_again_joins_the_exit_already_typed() {
    let env = lead("door-again", 0.0, 0.0);
    assert_eq!(env.relaunch(&[]).0, 0);
    env.tick();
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
    let (rc, text) = env.relaunch(&["--no-drain"]);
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
    let path = env.root.join("_global/settings.json");
    let mut settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    settings["seats.restart_helpers_back_s"] = json!(0);
    fs::write(&path, settings.to_string()).unwrap();
    env.exit();
    let (rc, text) = env.relaunch(&[]);
    assert_eq!(rc, 0, "{text}");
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
    let key = crate::harnessver::ENABLED_KEY;
    let why = format!("stale binary: it runs 2.1.337. It is asked to relaunch at its idle ({key})");
    let ask = |tag: &str| {
        let env = lead(tag, 900.0, 120.0);
        let (rc, text) = env.duty.relaunch_by_kernel("me", &["--why".to_owned(), why.clone()]);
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
    let (rc, text) = env.relaunch(&["--no-drain"]);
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

// danger: lost-data: helpers are cut by a stop whose asker never heard that they ran
#[test]
fn a_stop_or_close_over_running_helpers_is_refused_once_with_the_command_that_goes_on() {
    for (verb, words, on) in [
        ("stop", &["seat", "stop", "me"][..], "fleet seat stop me --force"),
        ("close", &["seat", "close", "me", "--because", "set down"][..], "fleet seat close me --because 'set down' --force"),
    ] {
        let built = |tag: &str| { let mut env = lead(&format!("{verb}-{tag}"), 900.0, 120.0); closing(&mut env); env };
        let env = built("held");
        let (rc, text) = env.words(words);
        assert!(rc == 1 && [DONE, EDITS, WAITS].iter().all(|id| text.contains(id)) && text.contains(on), "{text}");
        assert!(env.events().is_empty() && env.old_alive(), "{:?}", env.events());
        let (rc, text) = env.words(&[words, &["--force"]].concat());
        assert!(rc == 0 && !env.old_alive(), "{text} {:?}", env.events());
        let (_, at) = env.seat(&["where", "me"]);
        assert!(at.contains("stopped with 3 helper(s)"), "{at}");

        let env = built("owner");
        let owner = json!({"name": "owner", "capabilities": ["seats.manage"]});
        let (rc, text) = env.words_as(&owner, words, None, Duration::from_secs(60));
        assert!(rc == 0 && !env.old_alive() && text.contains(EDITS), "{text} {:?}", env.events());
    }
}
