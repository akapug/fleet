
use super::*;
use std::collections::BTreeMap;

const NEW_PID: i32 = 2444;

/// `me` as a fleetd leaves it that is replaced while the pane host opens the new window: the old process ended, the record
/// still the old run's, the intent as it stood at that moment with its writer gone, and the queue that fired it.
fn cut_while_opening(tag: &str) -> (Env, PathBuf) {
    let env = Env::new(tag, "", true, true, json!({}));
    let seats = env.root.join("_global/fleetd-front/seats");
    let record = fs::read(seats.join("me.json")).unwrap();
    let left: Arc<Mutex<Option<(PathBuf, Value)>>> = Arc::default();
    let (into, dir) = (Arc::clone(&left), seats.clone());
    env.host.seen.lock().unwrap().on_start = Some(Box::new(move || {
        let intent = fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().ends_with(crate::wake::relaunch::PENDING)).expect("an intent stands while the window opens");
        *into.lock().unwrap() = Some((intent.clone(), serde_json::from_slice(&fs::read(&intent).unwrap()).unwrap()));
    }));
    let (rc, text) = env.relaunch(&["--now", "probe"]);
    assert_eq!((rc, starts(&env)), (0, 1), "{text}");
    let (intent, mut doc) = left.lock().unwrap().take().unwrap();
    assert!(!intent.exists(), "a relaunch that ends takes its intent with it");
    doc["resident"] = json!({"pid": 2_147_480_000_i64, "born": 1});
    fs::write(&intent, doc.to_string()).unwrap();
    fs::write(seats.join("me.json"), record).unwrap();
    let args = vec!["me".to_owned(), "--no-first-turn".to_owned()];
    crate::relaunchqueue::write(&seats, "me", &crate::relaunchqueue::record("me", &args, "me", "2026-12-25T23:36:25Z", "pane-1", "/exit", &BTreeMap::from([(OLD_PID, None)]), false)).unwrap();
    *env.census.lock().unwrap() = Census::default();
    let mut seen = env.host.seen.lock().unwrap();
    seen.on_start = None;
    seen.events.clear();
    drop(seen);
    (env, intent)
}

fn starts(env: &Env) -> usize { env.events().iter().filter(|e| e.starts_with("start")).count() }

/// One look of the next fleetd's seat waker, in its order.
fn look(env: &Env) -> Vec<String> {
    let mut said = env.duty.lost_relaunches_as_kernel();
    said.extend(env.duty.queued_relaunches_as_kernel());
    said
}

fn window_comes_up(env: &Env) {
    let proc = env.root.join("proc").join(NEW_PID.to_string());
    fs::create_dir_all(&proc).unwrap();
    fs::write(proc.join("stat"), format!("{NEW_PID} (devin) S 1 {}70 0 0", "0 ".repeat(17))).unwrap();
    let mut census = env.census.lock().unwrap();
    census.rows.push(Row {
        pid: NEW_PID, ppid: 1, starttime: 70, comm: "devin".into(), kind: Kind::Vendor, cli: "vendor",
        seat: Some("me".into()), home: None, session: None, session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None,
        cwd: None, pane: Some("pane-new".into()), leader: Some(NEW_PID), parent_pid: None, headless: false, child: false,
    });
    census.by_seat.insert("me".into(), vec![NEW_PID]);
}

// danger: refusal: a recovered window never enrolled and its unread asks stayed silent.
#[test]
fn firstline_recovered_opening_joins_once_with_its_own_session() {
    let (env, _) = cut_while_opening("opening-join");
    let keys = env.root.join("_global/keys");
    fs::create_dir_all(&keys).unwrap();
    fs::write(keys.join("me.json"), "{}").unwrap();
    let joined = Arc::new(Mutex::new(Vec::new()));
    let seen = joined.clone();
    env.duty.bind_start_join(Arc::new(move |seat, start, dir| {
        assert_eq!(seat, "me");
        assert_eq!(dir, keys);
        assert!(start.minted.is_none());
        seen.lock().unwrap().push(start.session.clone());
        Ok(())
    }));
    look(&env);
    assert!(joined.lock().unwrap().is_empty());
    window_comes_up(&env);
    let said = look(&env);
    look(&env);
    assert_eq!(*joined.lock().unwrap(), vec![Some(SID.to_owned())], "{said:?}");
    assert_eq!(starts(&env), 0);
}

// danger: refusal: after a prove-first restart the old window's waiter suppresses the new window's boot line.
#[test]
fn recovered_opening_only_its_own_waiter_covers_the_turn() {
    for new_waiter in [false, true] {
        let (env, intent) = cut_while_opening(&format!("opening-overlap-{new_waiter}"));
        let mut doc: Value = serde_json::from_slice(&fs::read(&intent).unwrap()).unwrap();
        doc["opening"]["before"] = json!([[OLD_PID, 50]]);
        doc["opening"]["typed_turn"] = json!("boot");
        fs::write(&intent, doc.to_string()).unwrap();
        window_comes_up(&env);
        let old = env.root.join("proc").join(OLD_PID.to_string());
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("stat"), format!("{OLD_PID} (devin) S 1 {}50 0 0", "0 ".repeat(17))).unwrap();
        let mut census = env.census.lock().unwrap();
        let mut prior = census.rows[0].clone();
        prior.pid = OLD_PID;
        prior.starttime = 50;
        prior.pane = Some("pane-1".into());
        prior.leader = Some(LEADER);
        census.rows.push(prior);
        census.by_seat.get_mut("me").unwrap().push(OLD_PID);
        // The old main can re-arm after the new one starts. Only ancestry distinguishes them in this tick.
        census.waiters.insert("me".into(), if new_waiter { vec![3001, 3002] } else { vec![3001] });
        census.waiter_lineage.insert(3001, crate::census::WaiterLineage { starttime: 71, main: Some((OLD_PID, 50)) });
        if new_waiter {
            census.waiter_lineage.insert(3002, crate::census::WaiterLineage { starttime: 71, main: Some((NEW_PID, 70)) });
        }
        drop(census);
        let said = look(&env);
        let expected = if new_waiter { "first turn not typed into pane pane-new: not owed" } else { "first turn: typed into pane pane-new once" };
        assert!(said.iter().any(|l| l.contains("ITS OLD WINDOW STILL STANDS") && l.contains(expected)), "{said:?}");
        assert_eq!(starts(&env), 0);
    }
}

// danger: stuck: two programs of one agent run on one conversation
#[test]
fn a_restart_cut_while_its_window_opens_never_opens_a_second_one() {
    let (env, intent) = cut_while_opening("opening-comes");
    let said = look(&env);
    assert_eq!(starts(&env), 0, "its window may still come up: {said:?}");
    for words in [&["seat", "relaunch", "me", "--now", "again"][..], &["seat", "resume", "me", "--no-first-turn"]] {
        let (rc, text) = env.words(words);
        assert!(rc == 1 && starts(&env) == 0 && text.contains("fleetd was replaced while its new window opened"), "{words:?}: {text}");
    }
    window_comes_up(&env);
    let said = look(&env);
    let record = env.duty.register().get_map("me").unwrap().unwrap();
    assert_eq!((starts(&env), record["handle"].as_str(), record["session_pid"].as_i64(), record["session"].as_str()), (0, Some("pane-new"), Some(i64::from(NEW_PID)), Some(SID)), "{said:?}");
    assert_eq!(said.iter().filter(|l| l.contains("its new window had opened (handle=pane-new, pid 2444)")).count(), 1, "{said:?}");
    assert!(!intent.exists() && !env.queued(), "nothing is left to start it again");
    look(&env);
    assert_eq!(starts(&env), 0);

    for (armed, says) in [(false, "first turn: typed into pane pane-new once"), (true, "first turn not typed into pane pane-new: not owed")] {
        let (env, intent) = cut_while_opening(&format!("opening-turn-{armed}"));
        let mut doc: Value = serde_json::from_slice(&fs::read(&intent).unwrap()).unwrap();
        doc["opening"]["typed_turn"] = json!("boot");
        fs::write(&intent, doc.to_string()).unwrap();
        window_comes_up(&env);
        let now = doc["opening"]["at"].as_f64().unwrap();
        let beacons = env.root.join("_global/.state/beacons");
        fs::create_dir_all(&beacons).unwrap();
        fs::write(beacons.join("me.3001.json"), json!({"ended": now, "ended_how": "once"}).to_string()).unwrap();
        if armed { env.census.lock().unwrap().waiters.insert("me".into(), vec![3002]); }
        let said = look(&env);
        assert!(said.iter().any(|l| l.contains(says)), "a waiter armed: {armed}: {said:?}");
    }

    // It never comes up: the seat is started once, after the bound.
    let (env, intent) = cut_while_opening("opening-lost");
    look(&env);
    assert_eq!(starts(&env), 0);
    let mut doc: Value = serde_json::from_slice(&fs::read(&intent).unwrap()).unwrap();
    doc["opening"]["at"] = json!(doc["opening"]["at"].as_f64().unwrap() - 61.0);
    fs::write(&intent, doc.to_string()).unwrap();
    let said = look(&env);
    assert!(starts(&env) == 1 && said.iter().any(|l| l.contains("did not show within 60 s")), "{said:?}");
    look(&env);
    assert_eq!(starts(&env), 1, "once");
    assert!(!intent.exists() && !env.queued());
}
