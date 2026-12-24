//! A door that starts, stops or rests a seat holds on a fact that did not read, and leaves no stopped seat with
//! nothing coming. [`Env`]'s devin seat `me` on its host double, or a fixture pane host's own script; no live seat,
//! pane or record is touched.

use super::*;
use crate::census::{Source, SourceState};

fn unread_census() -> Census {
    let mut census = Census::default();
    census.sources.insert(Source::Environ, SourceState::Unreadable("fixture: one environ did not read".into()));
    census
}

fn records(env: &Env) -> PathBuf {
    env.root.join("_global/fleetd-front/seats")
}

fn started(env: &Env) -> usize {
    env.events().iter().filter(|e| e.starts_with("start")).count()
}

// danger: lost-data: a second process of one agent writes into its session
/// A start is refused while whether the seat's process runs is UNKNOWN, as a relaunch is: a walk that did not read whole is
/// no proof that nothing runs.
#[test]
fn a_start_beside_a_process_set_that_did_not_read_is_refused() {
    let env = stopped("start-unread");
    *env.census.lock().unwrap() = unread_census();
    let (rc, text) = env.words(&["seat", "resume", "me", "--no-first-turn"]);
    assert_eq!((rc, started(&env)), (1, 0), "{text}");
    assert!(text.contains("UNKNOWN") && text.contains("No session was started"), "{text}");
}

// danger: lost-data: a second process of one agent writes into its session
/// One start of a seat at a time: a start asked while a relaunch (or another start) of it runs starts nothing, and a start
/// holds the seat until it is recorded.
#[test]
fn a_start_during_a_relaunch_of_the_seat_starts_no_second_process() {
    let env = stopped("start-held");
    let held = env.duty.hold_relaunch("me", "another hand").unwrap();
    let (rc, text) = env.words(&["seat", "resume", "me", "--no-first-turn"]);
    assert_eq!((rc, started(&env)), (1, 0), "{text}");
    assert!(text.contains("another hand"), "{text}");
    drop(held);
    let (relaunching, saw) = (Arc::clone(&env.duty.relaunching), Arc::new(Mutex::new(None)));
    let into = Arc::clone(&saw);
    env.host.seen.lock().unwrap().on_start = Some(Box::new(move || *into.lock().unwrap() = Some(relaunching.lock().unwrap().contains_key("me"))));
    let (rc, text) = env.words(&["seat", "resume", "me", "--no-first-turn"]);
    assert_eq!((rc, *saw.lock().unwrap()), (0, Some(true)), "{text}");
    assert!(env.duty.relaunching.lock().unwrap().is_empty(), "the seat is free again");
}

// danger: stuck: the agent stays down and nothing starts it
/// A relaunch that ended the old process and whose start the pane host then refused leaves the seat queued, and says it
/// is stopped: the seat waker's look starts it once the host takes it.
#[test]
fn a_relaunch_whose_start_fails_after_its_stop_is_queued_and_comes_back() {
    let env = Env::new("start-refused", "", false, true, json!({}));
    env.host.seen.lock().unwrap().refuse_start = true;
    let (rc, text) = env.relaunch(&["--no-drain", "--no-first-turn"]);
    assert_eq!((rc, env.events()), (1, vec!["stop pane-1".to_owned(), "refused start".to_owned()]), "{text}");
    assert!(text.contains("host start failed") && text.contains("its old process ended") && text.contains("queued"), "{text}");
    assert!(crate::relaunchqueue::read(&records(&env), "me").is_some(), "a stopped seat with nothing coming: {text}");
    *env.census.lock().unwrap() = Census::default();
    let said = env.duty.queued_relaunches_as_kernel();
    assert!(crate::relaunchqueue::read(&records(&env), "me").is_some(), "a start refused again stays queued: {said:?}");
    env.host.seen.lock().unwrap().refuse_start = false;
    let said = env.duty.queued_relaunches_as_kernel();
    assert_eq!(started(&env), 1, "{said:?} {:?}", env.events());
    assert!(crate::relaunchqueue::read(&records(&env), "me").is_none(), "{said:?}");
}

// danger: revert: a seat somebody set down is started again
/// A relaunch of a seat that was already down queues nothing when its start fails: its asker reads the refusal, and no stop
/// of fleet's took the seat down.
#[test]
fn a_failed_start_of_a_seat_that_ran_nothing_queues_nothing() {
    let env = stopped("start-refused-down");
    env.host.seen.lock().unwrap().refuse_start = true;
    let (rc, text) = env.relaunch(&["--no-drain", "--no-first-turn"]);
    assert_eq!(rc, 1, "{text}");
    assert!(crate::relaunchqueue::read(&records(&env), "me").is_none(), "{text}");
}

// danger: lost-data: a running agent is closed and its turn is lost
/// `fleet seat close` without `--force` holds on a program that did not read, and writes no rest; a seat proven down closes.
#[test]
fn a_close_whose_seat_did_not_read_down_writes_nothing() {
    let env = Env::new("close-unread", "", true, false, json!({}));
    *env.census.lock().unwrap() = unread_census();
    let (rc, text) = env.seat(&["close", "me", "--because", "set down"]);
    let rest = crate::wake::read::rest_record(&env.root.join("_global"), "me");
    assert!(rc == 1 && matches!(rest, crate::wake::Reader::Absent), "{rc} {text} {rest:?}");
    assert!(text.contains("nothing was written or closed"), "{text}");
    assert!(env.events().is_empty(), "{:?}", env.events());
}

// danger: false-green: a turn that runs is said to have ended
/// A rest whose seat's processes did not read whole never says plainly that the seat was at rest.
#[test]
fn a_rest_says_when_whether_a_turn_runs_did_not_read() {
    let env = Env::new("rest-unread", "", true, false, json!({}));
    *env.census.lock().unwrap() = unread_census();
    let (rc, text) = env.seat(&["rest", "me", "--because", "set down"]);
    assert_eq!(rc, 0, "{text}");
    assert!(text.contains("UNKNOWN"), "{text}");
}

// danger: stuck: an agent that nobody can wake
/// `fleet seat supervise --apply SEAT` settles the waiters of the seats it was asked about: another T3 seat's waiter runs on,
/// and one whose record does not read is kept. A seat that is gone still loses its waiter.
#[test]
fn supervising_one_seat_leaves_another_t3_seats_waiter_armed() {
    use std::os::unix::fs::PermissionsExt;
    let root_exe = |env: &Env| {
        let exe = env.root.join("fake-fleet");
        fs::write(&exe, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        exe
    };
    let env = Env::new("t3-waiters", "", true, false, json!({"seats.t3_send_timeout_s": 1.0, "seats.host_timeout_s": 1.0}));
    let settings = env.root.join("_global/settings.json");
    let mut words: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    let exe = root_exe(&env);
    (words["seats.t3_exe"], words["seats.t3_fleet_exe"]) = (json!(exe), json!(exe));
    fs::write(&settings, words.to_string()).unwrap();
    for seat in ["ta", "tb"] {
        fs::write(records(&env).join(format!("{seat}.json")), json!({"seat": seat, "harness": "vendor-cli", "cli": "pi", "pane_host": "t3",
            "handle": format!("tid-{seat}"), "t3_thread_id": format!("tid-{seat}")}).to_string()).unwrap();
    }
    let armed = || env.duty.t3_waiters.lock().unwrap().keys().cloned().collect::<Vec<_>>();
    let said = env.duty.reconcile_t3_waiters(&["ta".into(), "tb".into()]);
    assert_eq!(armed(), ["ta", "tb"], "{said:?}");
    env.duty.reconcile_t3_waiters(&["ta".into()]);
    assert_eq!(armed(), ["ta", "tb"], "naming ta took tb's waiter");
    fs::write(records(&env).join("tb.json"), "{not a record").unwrap();
    env.duty.reconcile_t3_waiters(&["ta".into(), "tb".into()]);
    assert_eq!(armed(), ["ta", "tb"], "an unread record is no seat gone");
    fs::remove_file(records(&env).join("tb.json")).unwrap();
    env.duty.reconcile_t3_waiters(&["ta".into()]);
    assert_eq!(armed(), ["ta"], "a seat that is gone keeps no waiter");
}

// danger: false-green: a pass that looked at nobody says all is well
/// A register whose folder does not read is no empty fleet: the pass refuses, where it answered rc 0 with nothing done.
#[test]
fn supervise_over_a_register_that_did_not_read_is_refused() {
    let env = Env::new("register-unread", "", true, false, json!({}));
    let dir = records(&env);
    fs::remove_dir_all(&dir).unwrap();
    fs::write(&dir, "not a folder").unwrap();
    let (rc, text) = env.seat(&["supervise", "--boot"]);
    assert_eq!(rc, 1, "{text}");
    assert!(text.contains("the register did not read"), "{text}");
}

// danger: lost-data: a line typed into a running turn or a bare shell
/// `fleet seat supervise --continue` reads the turn it types into: a seat whose hooks read a turn running gets no line.
#[test]
fn supervise_continue_types_nothing_into_a_running_turn() {
    use std::os::unix::fs::PermissionsExt;
    for (tag, running) in [("continue-mid", true), ("continue-ended", false)] {
        let mut env = Env::new(tag, "", true, false, json!({"fleetd.request_spawn": false, "seats.pane_host": "orca"}));
        let global = env.root.join("_global");
        let (exe, log) = (env.root.join("orca"), env.root.join("orca.log"));
        let (listed, screen) = (env.root.join("listed"), env.root.join("screen"));
        fs::write(&listed, json!({"ok": true, "result": {"terminals": [{"handle": "pane-1", "connected": true}]}}).to_string()).unwrap();
        fs::write(&screen, json!({"ok": true, "result": {"terminal": {"tail": ["ready"], "draft": "", "source": "screen"}}}).to_string()).unwrap();
        fs::write(&exe, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$2\" = list ]; then cat '{}'; else cat '{}'; fi\n", log.display(), listed.display(), screen.display())).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        let settings = global.join("settings.json");
        let mut words: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        (words["seats.orca_exe"], words["seats.orca_user_data"]) = (json!(exe), json!(env.root.join("no-orca")));
        fs::write(&settings, words.to_string()).unwrap();
        env.duty.register().update_map("me", |record| { record.insert("pane_host".into(), json!("orca")); true }).unwrap();
        env.duty.host_fn = None;
        turn_ended(&env);
        if running {
            let now = crate::record::now_epoch();
            fs::write(global.join(".state/reflex-state").join(SID).join("counters.json"),
                json!({"call-at": now, "turn-opened-at": now, "turn-ended-at": now - 20.0, "opened": "running"}).to_string()).unwrap();
        }
        let (rc, text) = env.seat(&["supervise", "me", "--continue"]);
        let log = fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(rc, 0, "{tag}: {text}");
        assert_eq!(log.contains("Continue where you left off."), !running, "{tag}: {text}\n{log}");
    }
}

// danger: stuck: the agent stays down and nothing starts it
/// A queued relaunch that did not read stays queued: its exit may already be typed, so dropping it leaves the seat down.
#[test]
fn a_queue_that_did_not_read_is_kept() {
    let env = stopped("queue-unread");
    let path = crate::relaunchqueue::path(&records(&env), "me");
    fs::create_dir_all(&path).unwrap();
    let said = env.duty.queued_relaunches_as_kernel();
    assert!(said.iter().any(|s| s.contains("did not read") && s.contains("stays")), "{said:?}");
    fs::remove_dir(&path).unwrap();
    fs::write(&path, "{torn").unwrap();
    let said = env.duty.queued_relaunches_as_kernel();
    assert!(said.iter().any(|s| s.contains("an unreadable queued relaunch was removed")) && !path.exists(), "{said:?}");
}

// danger: stuck: the agent stays down and nothing starts it
/// A `--now --session X` whose new process never proves itself comes back on its recorded session: its old process has ended,
/// so the unproven pane is closed and the relaunch is queued without the move, which would open and close a pane each look.
#[test]
fn a_session_move_that_proves_nothing_after_its_stop_is_queued_onto_the_recorded_session() {
    let env = Env::new("fold-unproven", "", true, false, json!({}));
    let (rc, text) = env.relaunch(&["--now", "move it", "--session", OTHER, "--no-first-turn"]);
    let ev = env.events();
    assert!(rc == 1 && !env.old_alive() && started(&env) == 1 && ev.last().is_some_and(|e| e == "stop pane-new"), "{rc} {text} {ev:?}");
    assert!(text.contains("its old process ended first") && text.contains("queued"), "{text}");
    let doc = crate::relaunchqueue::read(&records(&env), "me").unwrap_or_else(|| panic!("a stopped seat with nothing coming: {text}"));
    assert_eq!(doc["args"], json!(["me", "--now", "move it", "--no-first-turn"]), "{doc:?}");
    *env.census.lock().unwrap() = Census::default();
    let said = env.duty.queued_relaunches_as_kernel();
    let line = env.host.seen.lock().unwrap().starts.last().map(|s| s.line.clone()).unwrap_or_default();
    assert!(started(&env) == 2 && line.contains(SID) && !line.contains(OTHER), "{said:?} {line}");
    assert!(crate::relaunchqueue::read(&records(&env), "me").is_none(), "{said:?}");
}
