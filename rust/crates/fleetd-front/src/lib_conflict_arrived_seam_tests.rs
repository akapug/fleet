use std::path::Path;

#[test]
fn dispatch_slot_budget_uses_the_planner_limit_and_fails_closed() {
    let root = std::env::temp_dir().join(format!("g5-front-dispatch-slots-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("settings.json"), r#"{"subagent_cap.by_family":["a=4","b=-1","c=0"]}"#).unwrap();
    let tasks = fleetd_tasks::Tasks::open(&root);
    assert!(tasks.slot_budget("a").unwrap_err().contains("not bound"));
    let planner = std::sync::Arc::new(fleetd_planner::Planner::new(&root));
    tasks.with_slot_budget_reader(super::slot_budget_reader(&planner));
    assert_eq!(tasks.slot_budget("a"), Ok(4));
    assert_eq!(tasks.slot_budget("c"), Ok(0));
    assert!(tasks.slot_budget("b").unwrap_err().contains("no numbered slots"));
    assert!(tasks.slot_budget("absent").unwrap_err().contains("did not read"));
    drop(planner);
    assert!(tasks.slot_budget("a").unwrap_err().contains("stopped"));
    std::fs::remove_dir_all(root).unwrap();
}

/// A fleet home for lane-fill: `settings` over its task and slot folders.
fn lane_estate(tag: &str, mut settings: serde_json::Value) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("g5-front-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for d in ["fab", "slots", "seats", "chat", ".state/rulehost"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    settings["tasks.fab_home"] = serde_json::json!(root.join("fab"));
    settings["planner.slots_dir"] = serde_json::json!(root.join("slots"));
    std::fs::write(root.join("settings.json"), settings.to_string()).unwrap();
    root
}

fn lane_seat(root: &Path, seat: &str, family: &str, project: &str) {
    std::fs::write(root.join(format!("seats/{seat}.json")), serde_json::json!({"v": 1, "seat": seat, "harness": "vendor-cli",
        "directory": format!("/home/op/dev/{project}"), "family": family, "project": project, "pane_host": "fleet-panes",
        "imported_from": "roster", "minted": "2026-11-20T10:00:00Z", "updated": "2026-12-02T23:00:00Z"}).to_string()).unwrap();
    let path = root.join("chat/.roster.json");
    let mut roster: serde_json::Value = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| serde_json::json!({}));
    roster[seat] = serde_json::json!({});
    std::fs::write(path, roster.to_string()).unwrap();
}

/// native-only: test setup writes rows to the ledger for the test to read back
fn lane_rows(root: &Path, rows: &[serde_json::Value]) {
    let bounds = fleetd_tasks::settings::Settings::from_values(&serde_json::Map::new()).unwrap().ledger;
    let mut ledger = fleetd_tasks::ledger::Ledger::open(root.join("follow.jsonl"), bounds).unwrap();
    let _held = ledger.lock().unwrap();
    for row in rows {
        ledger.append(row.as_object().unwrap()).unwrap();
    }
}

// danger: money: lane-fill and the spawn door counted apart: one read a seat full while the other had free places, or
// lane-fill read the family word where the door read the measured ceiling.
// danger: refusal: without a waiting ceiling of 1, lane-fill keeps starting helpers on a full local card.
#[test]
fn lane_fill_counts_the_places_the_spawn_door_counts_and_an_unread_count_is_no_place() {
    use serde_json::{json, Value};
    let now = fleetd_infra::time::now_epoch();
    let door = fleetd_hooks::chains::door_taken(10, 12, Some(4), Some("counted"), &std::collections::BTreeMap::new());
    // seat, its word, the published count (with its age in seconds), then cap, running, free and under.
    let cases = [
        ("uncounted", 4, None, json!([4, null, null, false])),
        ("room", 4, Some((10.0, json!({"running": 1}))), json!([4, 1, 3, true])),
        ("full", 4, Some((5.0, json!({"running": 4}))), json!([4, 4, 0, false])),
        ("one-parked", 4, Some((3.0, json!({"running": 4, "waiting": 1}))), json!([4, 3, 1, true])),
        ("stale", 4, Some((420.0, json!({"running": 3}))), json!([4, null, null, false])),
        ("away", 4, None, json!([1, 0, 1, true])),
        ("away-busy", 4, None, json!([1, 1, 0, false])),
        ("measured", 16, Some((5.0, json!({"running": 2}))), json!([2, 2, 0, false])),
        ("counted", 10, Some((35.0, json!({"running": 12, "waiting": 4, "helpers": 5, "effective": 10,
            "subagents": {"session_id": "s", "transcript_path": "/nowhere/s.jsonl"}}))), json!([10, door, 10 - door, true])),
    ];
    let caps: Vec<String> = cases.iter().map(|c| format!("{}={}", if c.0 == "measured" { "claude" } else { c.0 }, c.1)).collect();
    let root = lane_estate("onecount", json!({"subagent_cap.by_family": caps}));
    std::fs::write(root.join(".state/rulehost/seat-facts.json"), json!({"at": now, "max_age_s": 600.0,
        "seats": {"measured": {"lanes_ceiling": 2, "ceiling_source": "mode claude SIP"}}}).to_string()).unwrap();
    std::fs::create_dir_all(root.join("remote-seat/gates")).unwrap();
    for seat in ["away", "away-busy"] {
        std::fs::write(root.join(format!("remote-seat/gates/{seat}.json")), "{}").unwrap();
    }
    let _turn = fleetd_infra::fs::LockGuard::try_exclusive(&root.join("remote-seat/gates/away-busy.turns")).unwrap();
    for (seat, _, memo, _) in &cases {
        // A measured ceiling binds under the family's word, as a proxy seat carries it.
        lane_seat(&root, seat, if *seat == "measured" { "claude" } else { seat }, "proj-a");
        if let Some((age, count)) = memo {
            let mut memo = count.clone();
            (memo["v"], memo["seat"], memo["at"]) = (json!(1), json!(seat), json!(now - age));
            std::fs::write(fleetd_planner::reading::memo_path(&root.join("slots"), seat), memo.to_string()).unwrap();
        }
    }
    let tasks = fleetd_tasks::Tasks::open(&root);
    let planner_lock: std::sync::OnceLock<std::sync::Arc<fleetd_planner::Planner>> = std::sync::OnceLock::new();
    let unbound = super::lanefill_read_seat(&root, "room", now, &planner_lock, &tasks, None, 8, true);
    assert_eq!((&unbound["cap"], &unbound["under"]), (&Value::Null, &json!(false)), "{unbound}");
    let planner = std::sync::Arc::new(fleetd_planner::Planner::with(&root, fleetd_planner::board::Sources {
        helpers: Some(std::sync::Arc::new(|seat: &str| Ok(if seat == "counted" { 5 } else { 0 }))),
        ..Default::default()
    }));
    let _ = planner_lock.set(std::sync::Arc::clone(&planner));
    for (seat, _, _, want) in &cases {
        let got = super::lanefill_read_seat(&root, seat, now, &planner_lock, &tasks, None, 8, true);
        assert_eq!(&json!([got["cap"], got["running"], got["free"], got["under"]]), want, "{seat}: {got}");
        if want[2] == 0 {
            let free = || super::seat_lanes(&root, seat, now, &planner, &planner.resident().held(), true)
                .map(|l| l.free.unwrap()).map_err(|(_, why)| why);
            let launched = super::launch_on_a_taken_lane(&root, seat, "task/99", now, 120.0, free, || Ok("pane-bad".into()));
            assert_eq!(launched, Err(fleetd_tasks::resident::lanefill::NO_LANE.to_owned()), "{seat}");
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn lane_fill_hands_out_only_rows_that_can_start_own_rows_first() {
    use serde_json::json;
    let now = 1_800_000_000.0;
    let mut settings = json!({"subagent_cap.by_family": ["gemini-agy=4", "ghost=4"], "chat.owner_names": ["quinn"],
        "runnext.move_seats": ["alpha-gemini"]});
    let root = lane_estate("offer", settings.clone());
    lane_seat(&root, "alpha-gemini", "gemini-agy", "alpha");
    let row = |n: u32, more: serde_json::Value| {
        let mut row = json!({"id": format!("task/{n}"), "kind": "task", "state": "open", "owner": "alpha-gemini",
            "priority": "P0", "created": 100.0, "project": "alpha", "criteria": ["the probe reads green"]});
        for (k, v) in more.as_object().unwrap() {
            row[k] = v.clone();
        }
        row
    };
    lane_rows(&root, &[
        // Prose holds nothing: a park is the typed blocker field.
        row(1, json!({"priority": "P1", "next": "parked behind the rollout"})),
        row(2, json!({"operation_blockers": [{"operation": "dispatch", "scope": {"task": "task/2"}, "state": "blocked", "why": "waits on the rollout"}]})),
        row(3, json!({"labels": ["waits:owner"]})),
        row(4, json!({"next": "waiting on quinn to choose plan"})),
        row(5, json!({"standdown": {"by": "lead", "reason": "provider hold", "until": now + 3600.0}})),
        row(6, json!({"criteria": []})),
        row(7, json!({"next": "BLOCKED: waiting on node"})),
        row(8, json!({"state": "done"})),
        row(9, json!({"project": "beta", "labels": ["lend"]})),
    ]);
    for seat in ["alpha-gemini", "ghost"] {
        std::fs::write(fleetd_planner::reading::memo_path(&root.join("slots"), seat),
            json!({"v": 1, "seat": seat, "at": now - 5.0, "running": 1}).to_string()).unwrap();
    }
    let tasks = fleetd_tasks::Tasks::open(&root);
    let read = |seat: &str| {
        let planner_lock = std::sync::OnceLock::new();
        let _ = planner_lock.set(std::sync::Arc::new(fleetd_planner::Planner::with(&root, fleetd_planner::board::Sources {
            helpers: Some(std::sync::Arc::new(|_: &str| Ok(0))),
            ..Default::default()
        })));
        super::lanefill_read_seat(&root, seat, now, &planner_lock, &tasks, None, 8, true)
    };
    let got = read("alpha-gemini");
    assert_eq!((&got["rows"], &got["startable"]), (&json!(["task/1"]), &json!(["task/1"])), "{got}");
    let why = got["why"].as_str().unwrap_or("");
    assert!(why.contains("waits on the rollout") && why.contains("task/3") && why.contains("task/4"), "{got}");
    lane_rows(&root, &[row(1, json!({"comments": [{"at": now - 60.0, "by": "alpha-gemini", "text": "building it"}]}))]);
    let lock = std::sync::OnceLock::from(std::sync::Arc::new(fleetd_planner::Planner::with(&root, fleetd_planner::board::Sources {
        helpers: Some(std::sync::Arc::new(|_: &str| Ok(0))),
        ..Default::default()
    })));
    let own = super::lanefill_read_seat(&root, "alpha-gemini", now, &lock, &tasks, None, 8, false);
    assert_eq!((&own["startable"], &read("alpha-gemini")["startable"]), (&json!([]), &json!(["task/1"])), "{own}");
    // A ghost seat has no record, so which rows can start does not read: none is handed out, and it says so.
    let ghost = read("ghost");
    assert_eq!(ghost["startable_unread"], json!(true), "{ghost}");

    let moves = |comments: serde_json::Value| {
        lane_rows(&root, &[row(1, json!({"priority": "P1", "next": "parked behind the rollout", "comments": comments}))]);
        let got = read("alpha-gemini");
        got["revs"]["task/1"].as_str().unwrap_or_else(|| panic!("{got}")).split_once('/').unwrap().0.to_owned()
    };
    let own = json!({"at": 1.0, "by": "Alpha-Gemini", "text": "nothing started"});
    let start = moves(json!([]));
    assert_eq!(moves(json!([own])), start, "a seat's own comment made its row startable again");
    assert_ne!(moves(json!([own, {"at": 2.0, "by": "a-lead", "text": "use beta"}])), start, "somebody else's comment");

    lane_rows(&root, &[row(1, json!({"priority": "P1"}))]);
    settings["runnext.lend_projects"] = json!(["beta=gemini:1"]);
    settings["tasks.fab_home"] = json!(root.join("fab"));
    settings["planner.slots_dir"] = json!(root.join("slots"));
    std::fs::write(root.join("settings.json"), settings.to_string()).unwrap();
    let got = read("alpha-gemini");
    assert_eq!((&got["rows"], &got["startable"]), (&json!(["task/1", "task/9"]), &json!(["task/1", "task/9"])), "{got}");
    lane_rows(&root, &[row(9, json!({"project": "beta", "labels": ["lend"]})), row(10, json!({"project": "beta", "labels": ["lend"]}))]);
    let lend = |word: &str| {
        std::fs::write(root.join("settings.json"), json!({"subagent_cap.by_family": ["gemini-agy=4"], "runnext.move_seats": ["alpha-gemini"],
            "runnext.lend_projects": [word], "tasks.fab_home": root.join("fab"), "planner.slots_dir": root.join("slots")}).to_string()).unwrap();
        let got = read("alpha-gemini");
        (got["startable"].to_string(), got["why"].as_str().unwrap_or("").to_owned())
    };
    let (startable, why) = lend("gamma=gemini:1");
    assert!(!startable.contains("task/9") && why.contains("task/9, task/10 (beta has no loan for gemini-agy)"), "{startable} {why}");
    let (startable, why) = lend("beta=gemini:1");
    assert!(startable.contains("task/9") && startable.contains("task/10") && !why.contains("left:"), "{startable} {why}");
    let take = serde_json::Map::from_iter([("tool_use_id".to_owned(), json!("loan-9"))]);
    fleetd_hooks::spawnreserve::reserve_with_rows(&fleetd_hooks::hubcost::trap_root(&root), 4, || Some(0), &take, Some("alpha-gemini"),
        &["task/9".to_owned()], Some("lane-fill"), 3600.0, now).unwrap();
    let (startable, why) = lend("beta=gemini:1");
    assert!(!startable.contains("task/10") && why.contains("task/10 (loan full, beta gemini 1 of 1)"), "{startable} {why}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn lanefill_and_bones_exclude_future_hour_live_and_task_waits_and_admit_after() {
    use serde_json::json;
    let ts = |s: &str| fleetd_tasks::clock::parse_stamp(s).unwrap();
    let before = ts("2026-12-30T13:30:00Z");
    let after_19 = ts("2026-12-30T19:01:00Z");
    let settings = json!({"subagent_cap.by_family": ["gemini-agy=4"], "runnext.move_seats": ["alpha-gemini"]});
    let root = lane_estate("waits17505", settings);
    lane_seat(&root, "alpha-gemini", "gemini-agy", "alpha");
    let sha = "d".repeat(40);
    let mk = |n: u32, more: serde_json::Value| {
        let mut row = json!({"id": format!("task/{n}"), "kind": "task", "state": "open", "owner": "alpha-gemini",
            "priority": "P1", "created": ts("2026-12-30T12:00:00Z"), "project": "alpha", "criteria": ["done"], "next": "act"});
        for (k, v) in more.as_object().unwrap() { row[k] = v.clone(); }
        row
    };
    lane_rows(&root, &[
        mk(1, json!({"after": ["at:2026-12-30T14:00:00Z"]})),
        mk(2, json!({"next": "not before 2026-12-30T19:00Z: upgrade"})),
        mk(3, json!({"after": [format!("live:{sha}")]})),
        mk(4, json!({"after": ["task/99"]})),
        mk(5, json!({"waits_for": "task/25014 disk cut", "due": ts("2026-12-30T14:00:00Z")})),
    ]);
    let tasks = fleetd_tasks::Tasks::open(&root);
    let read_at = |at: f64| {
        std::fs::write(fleetd_planner::reading::memo_path(&root.join("slots"), "alpha-gemini"),
            json!({"v": 1, "seat": "alpha-gemini", "at": at - 5.0, "running": 1}).to_string()).unwrap();
        let lock = std::sync::OnceLock::from(std::sync::Arc::new(fleetd_planner::Planner::with(&root, fleetd_planner::board::Sources {
            helpers: Some(std::sync::Arc::new(|_: &str| Ok(0))),
            ..Default::default()
        })));
        super::lanefill_read_seat(&root, "alpha-gemini", at, &lock, &tasks, None, 8, true)
    };

    let s_before = read_at(before);
    assert_eq!(s_before["rows"], json!([]), "before hour rows must be empty: {s_before}");
    assert_eq!(s_before["startable"], json!([]), "before hour startable must be empty: {s_before}");
    let mut bones_before = fleetd_bones::lane_passes::LaneFillState::default();
    bones_before.apply(before, &s_before);
    assert!(!bones_before.seats.contains_key("alpha-gemini"), "bones line must not offer waiting rows before their hour");
    assert!(fleetd_tasks::resident::lanefill::startable_now(&root, &s_before).is_err(), "filler note must offer no waiting row before its hour");

    let s_after = read_at(after_19);
    assert_eq!(s_after["startable"], json!(["task/1", "task/2", "task/5"]), "after hour timed waits must be startable: {s_after}");
    let mut bones_after = fleetd_bones::lane_passes::LaneFillState::default();
    bones_after.apply(after_19, &s_after);
    assert_eq!(bones_after.seats["alpha-gemini"].startable.as_deref(), Some(&["task/1".to_owned(), "task/2".to_owned(), "task/5".to_owned()][..]));
    assert_eq!(fleetd_tasks::resident::lanefill::startable_now(&root, &s_after).unwrap(), vec!["task/1", "task/2", "task/5"]);

    // Once live:SHA and task/99 have after_freed stamped, they are admitted too.
    lane_rows(&root, &[
        mk(3, json!({"after": [format!("live:{sha}")], "after_freed": after_19 - 5.0})),
        mk(4, json!({"after": ["task/99"], "after_freed": after_19 - 5.0})),
    ]);
    let s_freed = read_at(after_19);
    assert_eq!(s_freed["startable"], json!(["task/1", "task/2", "task/3", "task/4", "task/5"]), "freed live/task waits must be startable: {s_freed}");
    let _ = std::fs::remove_dir_all(&root);
}

// danger: lost-data: a start slower than the reservation time deleted a newer start's reservation.
// danger: money: two asks at one moment both got the last place, so a seat ran more helpers than its account carries.
/// ONE PLACE, ONE GRANT: a place is reserved in one step on the one count before the start. Of two asks in one moment one
/// is granted; the helper seen while its start still runs is not counted beside its reservation; a refused start gives
/// the place back at once, and one whose front died gives it back after the time a start may take.
#[test]
fn a_place_is_reserved_before_the_start_and_given_back_by_a_failed_or_a_dead_one() {
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    let now = fleetd_infra::time::now_epoch();
    let root = std::env::temp_dir().join(format!("g5-front-reserve-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let slots = root.join("slots");
    for d in [&slots, &root.join("seats"), &root.join("chat")] { std::fs::create_dir_all(d).unwrap(); }
    std::fs::write(root.join("settings.json"), json!({"planner.slots_dir": slots, "subagent_cap.by_family": ["seat-n=4"]}).to_string()).unwrap();
    std::fs::write(root.join("chat/.roster.json"), r#"{"seat-n": {}}"#).unwrap();
    std::fs::write(root.join("seats/seat-n.json"), json!({"v": 1, "seat": "seat-n", "harness": "vendor-cli", "directory": "/home/op/dev/proj-a",
        "family": "seat-n", "project": "proj-a", "pane_host": "fleet-panes", "imported_from": "roster",
        "minted": "2026-11-20T10:00:00Z", "updated": "2026-12-02T23:00:00Z"}).to_string()).unwrap();
    // The published count: two of the seat's own, none of fleet's. Its panes are read anew at every ask.
    std::fs::write(slots.join("stopguard-slots-seat-n.json"), json!({"v": 1, "seat": "seat-n", "at": now, "running": 2, "waiting": 0}).to_string()).unwrap();
    let panes: Arc<Mutex<Vec<String>>> = Arc::default();
    let (seen, book) = (Arc::clone(&panes), root.clone());
    let planner = fleetd_planner::Planner::with(&root, fleetd_planner::board::Sources {
        helpers: Some(Arc::new(move |seat: &str| {
            let rows = seen.lock().unwrap().clone();
            let starting = super::starting_rows(&book, seat, 120.0);
            Ok(rows.iter().filter(|row| !starting(row)).count() as i64)
        })),
        ..Default::default()
    });
    let free = |at: f64| super::seat_lanes(&root, "seat-n", at, &planner, &planner.resident().held(), true).map(|l| l.free.unwrap()).map_err(|(_, why)| why);
    let ask = |row: &str, at: f64, run: &dyn Fn() -> Result<String, String>| super::launch_on_a_taken_lane(&root, "seat-n", row, at, 120.0, || free(at), run);
    let runs = |row: &str| { panes.lock().unwrap().push(row.to_owned()); Ok(format!("pane-{row}")) };
    let lost = || Err(fleetd_tasks::resident::lanefill::NO_LANE.to_owned());

    // Two places free. The first helper runs before its start returned: it holds one place, not two.
    let first = ask("task/1", now, &|| { let ran = runs("task/1"); assert_eq!(free(now), Ok(2), "its reservation counts it"); ran });
    assert_eq!((first, free(now)), (Ok("pane-task/1".to_owned()), Ok(1)), "the running helper took its reservation over");

    // One place free: a refused start gives it back at once.
    // The agent's own spawn reads the same book while that start holds the last place, and gets none.
    let agent = || {
        let spawn = serde_json::Map::from_iter([("tool_use_id".to_owned(), json!("toolu_agent"))]);
        fleetd_hooks::spawnreserve::reserve(&fleetd_hooks::hubcost::trap_root(&root), 4, || Some(3), &spawn, Some("seat-n"), 120.0, now)
    };
    let refused = ask("task/2", now, &|| { assert_eq!(agent(), Ok(None), "the agent's spawn in the same look"); Err("no room".to_owned()) });
    assert_eq!(refused, Err("no room".to_owned()));
    // Two asks in one moment, over a published count that knows of neither: one grant.
    let gate = std::sync::Barrier::new(2);
    let got: Vec<_> = std::thread::scope(|s| {
        let asks: Vec<_> = ["task/3", "task/4"].into_iter().map(|row| {
            let (gate, ask, runs) = (&gate, &ask, &runs);
            s.spawn(move || { gate.wait(); ask(row, now, &|| { std::thread::park_timeout(std::time::Duration::from_millis(50)); runs(row) }) })
        }).collect();
        asks.into_iter().map(|t| t.join().unwrap()).collect()
    });
    assert_eq!((got.iter().filter(|g| g.is_ok()).count(), got.iter().filter(|g| **g == lost()).count()), (1, 1), "{got:?}");

    // A helper ends, and the front dies inside the next start: the place is held for the time a start may take, then free.
    panes.lock().unwrap().pop();
    let dead = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ask("task/5", now, &|| panic!("planted: the front dies here"))));
    assert!(dead.is_err());
    assert_eq!(ask("task/6", now + 60.0, &|| panic!("held by the dead start")), lost());
    assert_eq!(ask("task/6", now + 121.0, &|| runs("task/6")), Ok("pane-task/6".to_owned()));

    // A start that returns after its time ran out releases only its own reservation, never a newer start's of that row.
    let now = now + 1000.0;
    let gates = [std::sync::Barrier::new(2), std::sync::Barrier::new(2), std::sync::Barrier::new(2)];
    let [reserved, first_done, checked] = &gates;
    let take = |at: f64, run: &dyn Fn()| super::launch_on_a_taken_lane(&root, "seat-n", "task/9", at, 120.0, || Ok(2), || {
        run();
        Ok("pane-9".into())
    });
    let (busy, third) = std::thread::scope(|s| {
        let second = s.spawn(move || {
            reserved.wait();
            take(now + 121.0, &|| { first_done.wait(); checked.wait(); })
        });
        assert!(take(now, &|| { reserved.wait(); first_done.wait(); }).is_ok());
        let busy = fleetd_hooks::spawnreserve::busy_row(&fleetd_hooks::hubcost::trap_root(&root), &["task/9".to_owned()], 120.0, now + 122.0).unwrap();
        let third = take(now + 122.0, &|| {});
        checked.wait();
        assert!(second.join().unwrap().is_ok());
        (busy, third)
    });
    assert!(busy.is_some(), "the late start deleted the newer start's reservation");
    assert!(third.as_ref().is_err_and(|e| e.contains("already worked by")), "{third:?}");
    let _ = std::fs::remove_dir_all(&root);
}

// danger: money: while one agent's start is in flight, another seat on its login must not take the same last place.
#[test]
fn door_b_on_counts_only_unpublished_sibling_starts_against_the_login() {
    use serde_json::json;
    let now = fleetd_infra::time::now_epoch();
    let root = std::env::temp_dir().join(format!("g5-doorb-login-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("fleetd-front/seats")).unwrap();
    std::fs::create_dir_all(root.join(".state")).unwrap();
    let put = |path: &str, doc: serde_json::Value| std::fs::write(root.join(path), doc.to_string()).unwrap();
    put("settings.json", json!({"subagent_cap.family_lanes": ["claude=2:override=owner"], "capacity.door_b.mode": "on"}));
    for seat in ["seat-a", "seat-b"] {
        put(&format!("fleetd-front/seats/{seat}.json"), json!({"seat":seat, "family":"claude", "project":"fleet"}));
        put(&format!(".state/stopguard-slots-{seat}.json"), json!({"v":1, "seat":seat, "at":now - 5.0,
            "running": if seat == "seat-b" { 1 } else { 0 }, "helpers":0}));
    }
    let planner = fleetd_planner::Planner::with(&root, fleetd_planner::board::Sources {
        helpers: Some(std::sync::Arc::new(|_| Ok(0))), ..Default::default()
    });
    let rec = json!({"id":"task/1", "project":"fleet", "title":"Normal work", "labels":[]});
    let (tx, _rx) = std::sync::mpsc::sync_channel(1);
    let ask = || super::launch_with_door_b(&root, "seat-a", "task/1", now, 120.0, &planner, Some(&rec), None, &tx,
        || panic!("legacy door"), || Ok("synthetic".to_owned()));
    let book = fleetd_hooks::hubcost::trap_root(&root);
    let hold = |id: &str, at| {
        let call = serde_json::Map::from_iter([("tool_use_id".to_owned(), json!(id))]);
        assert!(matches!(fleetd_hooks::spawnreserve::reserve_with_rows(&book, 2, || Some(0), &call, Some("seat-b"),
            &[id.to_owned()], Some("lane-fill"), 120.0, at).unwrap(), fleetd_hooks::spawnreserve::ReserveRowResult::Reserved(_)));
    };
    hold("task/2", now - 10.0);
    assert_eq!(ask(), Ok("synthetic".to_owned()), "the sibling memo already counts the older take");
    hold("task/3", now);
    assert_eq!(ask(), Err(fleetd_tasks::resident::lanefill::NO_LANE.to_owned()), "the newer take fills the login");
    std::fs::remove_dir_all(root).unwrap();
}

// danger: money: a second try must respect a shared login cap after try 1 launches (1-lane login refuses; 2-lane login admits).
#[test]
fn second_try_respects_shared_login_cap_after_first_try_launches() {
    use serde_json::json;
    let now = fleetd_infra::time::now_epoch();
    let run = |tag: &str, settings_doc: serde_json::Value, live_helpers: i64, sibling_take: bool| -> Result<String, String> {
        let root = std::env::temp_dir().join(format!("g5-second-login-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["fleetd-front/seats", ".state"] { std::fs::create_dir_all(root.join(dir)).unwrap(); }
        std::fs::write(root.join("settings.json"), settings_doc.to_string()).unwrap();
        for seat in ["seat-a", "seat-b"] {
            std::fs::write(root.join(format!("fleetd-front/seats/{seat}.json")), json!({"seat": seat, "family": "claude", "project": "fleet"}).to_string()).unwrap();
            std::fs::write(root.join(format!(".state/stopguard-slots-{seat}.json")), json!({"v": 1, "seat": seat, "at": now - 5.0, "running": 0, "helpers": 0}).to_string()).unwrap();
        }
        let planner = fleetd_planner::Planner::with(&root, fleetd_planner::board::Sources {
            helpers: Some(std::sync::Arc::new(move |s: &str| Ok(if s == "seat-a" { live_helpers } else { 0 }))),
            ..Default::default()
        });
        let held = planner.resident().held();
        if sibling_take {
            let book = fleetd_hooks::hubcost::trap_root(&root);
            let call = serde_json::Map::from_iter([("tool_use_id".to_owned(), json!("sib-take"))]);
            assert!(matches!(
                fleetd_hooks::spawnreserve::reserve_with_rows(&book, 2, || Some(0), &call, Some("seat-b"), &["task/99".to_owned()], Some("lane-fill"), 120.0, now).unwrap(),
                fleetd_hooks::spawnreserve::ReserveRowResult::Reserved(_)
            ));
        }
        let got = super::launch_second_try_on_login(&root, "seat-a", "task/17", now, 120.0, &planner, &held, || Ok("pane-b".to_owned()));
        let _ = std::fs::remove_dir_all(&root);
        got
    };
    // 1-lane shared login, try 1 already running (live_helpers = 1): try 2 must be refused.
    assert_eq!(
        run("cap1", json!({"subagent_cap.family_lanes": ["claude=1:override=owner"]}), 1, false),
        Err(fleetd_tasks::resident::lanefill::NO_LANE.to_owned()),
        "1-lane shared login with try 1 running must refuse try 2"
    );
    // 2-lane shared login, try 1 already running (live_helpers = 1): try 2 allowed unless a sibling holds the 2nd lane.
    assert_eq!(
        run("cap2", json!({"subagent_cap.family_lanes": ["claude=2:override=owner"]}), 1, false),
        Ok("pane-b".to_owned()),
        "2-lane shared login with try 1 running must admit try 2"
    );
    assert_eq!(
        run("cap2-sib", json!({"subagent_cap.family_lanes": ["claude=2:override=owner"]}), 1, true),
        Err(fleetd_tasks::resident::lanefill::NO_LANE.to_owned()),
        "sibling in-flight take consumes the 2nd shared login lane"
    );
    // No shared login cap: try 2 allowed even when seat own cap is full.
    assert_eq!(
        run("nologin", json!({"subagent_cap.by_family": ["seat-a=1"]}), 1, false),
        Ok("pane-b".to_owned()),
        "seat with no shared login cap admits try 2 on its card"
    );
}

// danger: stuck: with door B on, an unsure pool reading made the present count the limit, so every start was refused, and a row
// another take works counted as a failed launch.
#[test]
fn door_b_on_starts_up_to_todays_limit_and_skips_a_busy_row() {
    let now = fleetd_infra::time::now_epoch();
    let root = std::env::temp_dir().join(format!("g5-doorb-on-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("fleetd-front/seats")).unwrap();
    std::fs::create_dir_all(root.join(".state")).unwrap();
    let put = |path: &str, doc: serde_json::Value| std::fs::write(root.join(path), doc.to_string()).unwrap();
    put("fleetd-front/seats/seat-s.json", serde_json::json!({"seat": "seat-s", "family": "claude", "project": "fleet"}));
    put("settings.json", serde_json::json!({"subagent_cap.by_family": ["seat-s=2"], "capacity.door_b.mode": "on"}));
    let running = |n: i64| put(".state/stopguard-slots-seat-s.json", serde_json::json!({"v": 1, "seat": "seat-s", "at": now, "running": n, "helpers": 0}));
    running(0);
    let planner = fleetd_planner::Planner::with(&root, fleetd_planner::board::Sources {
        helpers: Some(std::sync::Arc::new(|_| Ok(0))),
        ..Default::default()
    });
    let rec = serde_json::json!({"id": "task/1", "project": "fleet", "title": "Normal work", "labels": []});
    let (tx, _rx) = std::sync::mpsc::sync_channel(1);
    let ask = |row: &str| super::launch_with_door_b(&root, "seat-s", row, now, 120.0, &planner, Some(&rec), None, &tx,
        || panic!("Mode::On never reads the legacy free callback"), || Ok("pane-1".to_owned()));
    // Another take holds task/9 in the one book both doors write.
    let book = fleetd_hooks::hubcost::trap_root(&root);
    let held = serde_json::Map::from_iter([("tool_use_id".to_owned(), serde_json::json!("pre-held-9"))]);
    fleetd_hooks::spawnreserve::reserve_with_rows(&book, 1, || Some(0), &held, Some("seat-s"), &["task/9".to_owned()], Some("lane-fill"), 120.0, now).unwrap();
    let busy = ask("task/9").unwrap_err();
    assert!(fleetd_tasks::resident::lanefill::is_row_skip_refusal(&busy), "{busy}");
    let _ = fleetd_hooks::spawnreserve::release(&book, "pre-held-9");
    // No pool was measured: the word of 2 stands, one is running, so one more starts and the next does not.
    running(1);
    assert_eq!(ask("task/1"), Ok("pane-1".to_owned()));
    running(2);
    assert_eq!(ask("task/1"), Err(fleetd_tasks::resident::lanefill::NO_LANE.to_owned()));
    let _ = std::fs::remove_dir_all(&root);
}

// danger: money: a change of money or deletion lands and nobody of another family ever reads it.
#[test]
fn a_first_rank_change_nobody_read_starts_one_reader_of_another_family() {
    use fleetd_tasks::resident::lanefill::{Ledger, Nudge};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    let root = std::env::temp_dir().join(format!("g5-front-reading-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (land, repo, global) = (root.join(fleetd_land::desk::DIR), root.join("repo"), root.join("_global"));
    std::fs::create_dir_all(&land).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(land.join("toy.json"), serde_json::json!({"unread": {"repo": repo, "main": "main", "since_ms": 0,
        "first": [{"money": ["pay.rs"]}], "last": [], "families": [["devin", "devin"], ["neon", "gemini"]], "wide": 9,
        "hold_ms": 600_000, "due_ms": 1, "at_once": 50, "fill_ms": 60_000}}).to_string()).unwrap();
    let record = fleetd_land::unread_book::of(&fleetd_land::desk::log_of(&root, "toy"));
    let id = "a".repeat(40);
    let change = serde_json::json!({"commit": {"id": id, "parents": [], "came_ms": 1000, "seat": "devin-x", "subject": "pay", "written": 1, "files": [["pay.rs", 3]]}});
    std::fs::write(&record, format!("{change}\n")).unwrap();

    let started: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let alive = Arc::new(AtomicBool::new(true));
    let (log, lives) = (Arc::clone(&started), Arc::clone(&alive));
    let nudge = Nudge {
        ledger: Ledger::under(&global), waker: None, tell: Arc::new(|_, _, _| Ok(())), lead: Arc::new(|_| Ok(None)),
        launch: Some(Arc::new(move |seat: &str, row: &str, _: Option<&str>| {
            log.lock().unwrap().push((seat.to_owned(), row.to_owned()));
            Ok("pane-1".to_owned())
        })),
        alive: Some(Arc::new(move |_| lives.load(Ordering::SeqCst))),
        hold: Some(Arc::new(|_, _| Ok(None))),
        worked: None, brought: None, helpers: None, active_helpers: None, lane_state: None, passed_over: None,
    };
    let (home, checkout) = (root.clone(), repo.clone());
    let asked = move |seat: &str, at: &std::path::Path, readers: &str| {
        let row = format!("toy={}", serde_json::json!({"url": checkout, "readers": readers}));
        super::reading_owed(&home, &["toy".to_owned()], &[row], &["devin".to_owned(), "gemini".to_owned()], seat, at, true, 5000).unwrap()
    };
    // From another project's checkout: read where the landing lets the estate read, never where its team alone may.
    assert_eq!(asked("neon-b", &root, "fleet")[0].changes.len(), 1);
    assert!(asked("neon-b", &root, "team").is_empty());
    let own = repo.clone();
    let owed: fleetd_tasks::resident::lanefill::ReadingOwed = Arc::new(move |seat: &str| Ok(asked(seat, &own, "team")));
    let samples = ["devin-a", "neon-b"].into_iter()
        .map(|seat| (seat.to_owned(), serde_json::json!({"headless_helpers": true, "cap": 4, "running": 0, "free": 4, "helpers": 0})))
        .collect();
    let look = |now: f64| nudge.reading(&owed, &samples, &Default::default(), now, 300.0);

    let first = look(1_800_000_000.0);
    assert_eq!(*started.lock().unwrap(), [("neon-b".to_owned(), "unread/toy".to_owned())], "{first:?}");
    assert_eq!(first.said["neon-b"], "reading: 1 first-rank changes of toy for neon-b");
    let second = look(1_800_000_300.0);
    assert_eq!(started.lock().unwrap().len(), 1, "{second:?}");

    let verdict = serde_json::json!({"verdict": {"at_ms": 2000, "by": "neon-b", "tip": id, "word": "clean", "saw": []}});
    std::fs::write(&record, format!("{change}\n{verdict}\n")).unwrap();
    alive.store(false, Ordering::SeqCst);
    let read = look(1_800_100_000.0);
    assert_eq!(started.lock().unwrap().len(), 1, "{read:?}");
    assert_eq!(read.said["neon-b"], "reading: no first-rank change is owed to neon-b");

    let ready = vec!["task/901".to_owned(), "task/902".to_owned()];
    let mut seats = fleetd_bones::lane_passes::LaneFillState::default();
    seats.seats.insert("neon-b".to_owned(), fleetd_bones::lane_passes::LaneFillRow {
        since: 0.0, at: 0.0, rows: ready.clone(), queued_n: ready.len(), owed_at: None, answer_s: 0.0,
        cap: Some(4), running: Some(0), alive: Some(0), helpers: 0, why: None, queued_set: None,
        headless_helpers: true, free: Some(1), headless_per_look: 1,
        startable: Some(ready.clone()), revs: Default::default(), headless_fail_stop: 0, far: None,
    });
    let tight = [
        ("devin-a".to_owned(), serde_json::json!({"headless_helpers": true, "cap": 4, "running": 0, "free": 4, "helpers": 0})),
        ("neon-b".to_owned(), serde_json::json!({"headless_helpers": true, "cap": 4, "running": 0, "free": 1, "helpers": 0})),
    ].into_iter().collect();
    let owed_change = |id: &str, came_ms: u64| serde_json::json!({"commit": {"id": id, "parents": [], "came_ms": came_ms,
        "seat": "devin-x", "subject": "pay", "written": 1, "files": [["pay.rs", 3]]}});
    let look_tight = |now: f64| nudge.reading(&owed, &tight, &seats, now, 300.0);

    // Not yet due (came 4999, due_ms 1, asked at 5000): its own ready rows do not hold the reader back.
    std::fs::write(&record, format!("{}\n", owed_change(&"b".repeat(40), 4999))).unwrap();
    let early = look_tight(1_800_200_000.0);
    assert_eq!(early.said["neon-b"], "reading: 1 first-rank changes of toy for neon-b", "{early:?}");
    assert_eq!(started.lock().unwrap().len(), 2, "{early:?}");

    // And with no free place at all, still nothing starts.
    let full = [("neon-b".to_owned(), serde_json::json!({"headless_helpers": true, "cap": 4, "running": 4, "free": 0, "helpers": 0}))]
        .into_iter().collect();
    let full_look = nudge.reading(&owed, &full, &seats, 1_800_200_600.0, 300.0);
    assert!(full_look.said["neon-b"].contains("no place of neon-b is free"), "{full_look:?}");
    assert_eq!(started.lock().unwrap().len(), 2, "{full_look:?}");

    let (home, row) = (root.clone(), format!("toy={}", serde_json::json!({"url": repo, "readers": "team"})));
    let own = repo.clone();
    let ordered: fleetd_tasks::resident::lanefill::ReadingOwed = Arc::new(move |seat: &str|
        super::reading_owed(&home, &["toy".to_owned()], std::slice::from_ref(&row), &["gemini".to_owned(), "devin".to_owned()], seat, &own, true, 5000));
    for (sign, neon_free, reader, now) in [("c", 4, "neon-b", 1_800_300_000.0), ("d", 0, "devin-a", 1_800_400_000.0)] {
        let change = serde_json::json!({"commit": {"id": sign.repeat(40), "parents": [], "came_ms": 1000, "seat": "ann", "subject": "pay", "written": 1, "files": [["pay.rs", 3]]}});
        std::fs::write(&record, format!("{change}\n")).unwrap();
        let free = |n: i64| serde_json::json!({"headless_helpers": true, "cap": 4, "running": 4 - n, "free": n, "helpers": 0});
        let samples = [("devin-a".to_owned(), free(4)), ("neon-b".to_owned(), free(neon_free))].into_iter().collect();
        let got = nudge.reading(&ordered, &samples, &Default::default(), now, 300.0);
        assert_eq!(started.lock().unwrap().last().unwrap().0, reader, "{got:?}");
    }
    assert_eq!(started.lock().unwrap().len(), 4);
    let _ = std::fs::remove_dir_all(&root);
}

// danger: stuck: helpers pile onto a hub that is already over its bars.
/// Lane-fill's extra helpers wait on readings already held: a reading that holds answers whatever else did not read, and
/// with none that holds, one that did not read is an error, never room.
#[test]
fn lanefill_hold_reads_the_held_stack_and_answers_a_hold_over_an_unread() {
    use fleetd_bones::stack_pass::look;
    let root = std::env::temp_dir().join(format!("g5-front-lanefill-hold-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let now = 1_800_000_000.0;
    assert!(super::lanefill_hold(&root, "seat-l", now, None, None).is_err(), "nothing bound is not room");
    let held = look::Held::default();
    let roots = look::Roots { proc: root.join("proc"), sys: root.join("sys") };
    let cpus = roots.sys.join("devices/system/cpu");
    std::fs::create_dir_all(&roots.proc).unwrap();
    std::fs::create_dir_all(&cpus).unwrap();
    std::fs::write(roots.proc.join("loadavg"), "1.0 18.0 1.0 1/100 1\n").unwrap();
    std::fs::write(cpus.join("online"), "0-1\n").unwrap();
    let settings = look::LookSettings::load(&root).unwrap();
    let got = look::sample(&roots, &settings, None);
    fleetd_bones::clock::hold(&held).absorb(now, settings, got);
    let why = super::lanefill_hold(&root, "seat-l", now, Some(&held), None).unwrap().expect("load 9.0 a core is pressure");
    assert!(why.contains("load5 per core 9.00"), "{why}");
    let _ = std::fs::remove_dir_all(&root);
}

fn test_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

/// native-only: test reads both native and routed records to compare token counts
/// The same over both records: the native rows and the routed ones.
fn read_tokens_for_records_at(
    tag: &str,
    now: f64,
    task_rows: &[serde_json::Value],
    routed_rows: &[serde_json::Value],
) -> (fleetd_bones::stack_pass::TokenSeat, fleetd_bones::stack_pass::LayerRow) {
    use fleetd_bones::stack_pass::{tokens_row, NeedsSettings};
    use fleetd_seats::census::{Census, Kind, Row, Source, SourceState};
    use serde_json::json;
    use std::sync::Arc;

    let root = std::env::temp_dir().join(format!(
        "fleet-front-tokens-reroute-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = std::fs::remove_dir_all(&root);
    let global = root.join("_global");
    let state_root = root.join("state");
    let proc_root = root.join("proc");
    std::fs::create_dir_all(global.join(".state")).unwrap();
    std::fs::create_dir_all(global.join("seats")).unwrap();
    std::fs::create_dir_all(state_root.join("seats")).unwrap();
    std::fs::create_dir_all(&proc_root).unwrap();
    std::fs::write(global.join(".state/autoswitch.log"), "ok\n").unwrap();

    let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
        .with_global_dir(global.clone());
    let mut rec = json!({
        "v": 2,
        "seat": "seat-a",
        "harness": "codex-native",
        "config_home": "/fixture/acct-a",
    })
    .as_object()
    .cloned()
    .unwrap();
    fleetd_seats::record::put_map(&register, "seat-a", &mut rec).unwrap();
    std::fs::write(
        global.join(".state/wall-door.json"),
        json!({"seat-a": {"since": now - 910.0, "rest_at": now - 900.0, "until": now + 7200.0, "resumed": null, "released": null}}).to_string(),
    ).unwrap();

    let mut census = Census::default();
    census.sources.insert(Source::ProcListing, SourceState::Read);
    census.sources.insert(Source::Environ, SourceState::Read);
    census.rows.push(Row {
        pid: 5001,
        ppid: 1,
        starttime: 12345,
        comm: "codex".into(),
        kind: Kind::Codex,
        cli: "codex",
        seat: Some("seat-a".into()),
        home: Some("/fixture/acct-a".into()),
        session: None,
        session_via: None,
        attribution: "env",
        family_env: None,
        session_shared: false,
        harness_pid: None,
        cwd: None,
        pane: None,
        leader: None,
        parent_pid: None,
        headless: false,
        child: false,
    });
    census.by_seat.insert("seat-a".into(), vec![5001]);

    let seats = fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
        proc_root,
        Arc::new(move |_| census.clone()),
        Arc::new(|| Ok(Vec::new())),
    );

    let lines = |rows: &[serde_json::Value]| rows.iter().map(|row| format!("{row}\n")).collect::<String>();
    std::fs::write(global.join("follow.jsonl"), lines(task_rows)).unwrap();
    std::fs::create_dir_all(root.join("fab/_global")).unwrap();
    std::fs::write(root.join("fab/_global/tasks.jsonl"), lines(routed_rows)).unwrap();
    std::fs::write(global.join("settings.json"), json!({"tasks.fab_home": root.join("fab").to_str().unwrap()}).to_string()).unwrap();

    let planner = fleetd_planner::Planner::new(&global);
    let tasks = fleetd_tasks::Tasks::open(&global);
    let settings_duty = Arc::new(fleetd_store::SettingsDuty::with_homes(&global, None));
    let setting = super::residentpasses::Setting::from_duty(settings_duty);

    let reading = super::read_tokens_reading(&global, &seats.stack_seats().unwrap(), &planner, &tasks, &setting, now).expect("tokens reading");
    let judged = tokens_row(&reading, &NeedsSettings::default(), now);
    let seat = reading
        .seats
        .into_iter()
        .find(|s| s.seat == "seat-a")
        .expect("seat-a in tokens reading");
    let _ = std::fs::remove_dir_all(&root);
    (seat, judged)
}

// danger: lost-data: a wall with no stated end that reads as over strands the work behind it, and one login read as
// another takes a walled account for a roomy one.
#[test]
fn a_login_and_a_wall_are_read_as_their_own_and_nothing_else() {
    use fleetd_bones::stack_pass::{PoolState, Read};
    use fleetd_planner::{pools::Pool, settings::Settings};
    use serde_json::json;
    let s = Settings::empty();
    let bind = |rows: &[serde_json::Value], home: Option<&str>| super::token_binding_with_memo(rows, home, None, &s, &mut Default::default());
    let codex = |home: &str| json!({"cli": "codex", "home": home});
    assert_eq!(bind(&[codex("/fixture/second")], Some("/fixture/first")), Read::Known(super::TokenBinding::Account("second".to_owned())),
        "the running process beats the config home");
    for (rows, what) in [
        (vec![codex("/fixture/second"), codex("/fixture/first")], "two logins spending at once"),
        (vec![json!({})], "a process that names nothing"),
        (vec![json!({"cli": "claude", "provider": "proxy", "home": "/fixture/opaque"})], "a proxy home is no login"),
    ] {
        assert!(matches!(bind(&rows, None), Read::Unread(_)), "{what}");
    }

    let pool = |family: &str, member: &str, left: Option<f64>| Pool { family: family.into(), members: vec![member.into()],
        quota_known: true, remaining_pct: left, ..Pool::default() };
    let read = |account: &str, family: Option<&str>, pools: Vec<Pool>| super::token_pool_from_account(
        &Read::Known(account.to_owned()), family, None, &Ok(pools), &s, 1_000.0, None);
    let room = Read::Known(PoolState::Room);
    let (with_room, spent) = (pool("codex", "second", Some(42.0)), Pool { spent: true, ..pool("codex", "first", Some(0.0)) });
    assert_eq!(read("second", Some("codex"), vec![spent.clone(), with_room.clone()]), room, "another account's wall");
    assert!(matches!(read("second", Some("codex"), vec![spent]), Read::Unread(_)), "no pool of this account");
    assert!(matches!(read("second", Some("codex"), vec![with_room.clone(), with_room]), Read::Unread(_)), "two pools claim it");
    let login = "fixture@example.invalid";
    let mut folded = pool("claude", "opaque", Some(30.0));
    folded.room.insert("member_logins".into(), json!({(fleetd_planner::credhomes::login_digest(login)): "opaque"}));
    assert_eq!(read(login, Some("claude"), vec![folded.clone()]), room, "a folded login by its digest");
    assert!(matches!(read(login, Some("codex"), vec![folded]), Read::Unread(_)), "another family's login");

    // What proves a wall: never a missing number, never a floor under accounts that did not read.
    let mut p = Pool { measured_at: Some(100.0), reset_h: Some(1.0), ..pool("codex", "second", None) };
    let of = |p: &Pool| read("second", Some("codex"), vec![p.clone()]);
    assert!(matches!(of(&p), Read::Unread(_)));
    p.past_reset_unread.push(("other".into(), None));
    (p.remaining_pct, p.spent) = (Some(0.0), true);
    assert!(matches!(of(&p), Read::Unread(_)));
    p.past_reset_unread.clear();
    assert_eq!(of(&p), Read::Known(PoolState::Walled { since: None, until: Some(4_600.0) }));
    // A stated end counts only while it is ahead of now.
    p.reset_h = None;
    for (stated, until) in [(940.0, None), (1_000.0, None), (4_600.0, Some(4_600.0))] {
        p.room.insert("walled_until".into(), json!(stated));
        assert_eq!(super::pool_state_of(&p, 1_000.0), Read::Known(PoolState::Walled { since: None, until }), "{stated}");
    }

    let custom = Settings::from_doc(json!({"bones.seathealth.look_s": 120}).as_object().cloned().unwrap());
    let pools = Ok(vec![pool("codex", "second", Some(42.0))]);
    let walled = |until: Option<f64>| Read::Known(PoolState::Walled { since: Some(30.0), until });
    for (door, cfg, want) in [
        (json!({"since": 30.0, "until": 900.0, "resume_at": 930.0}), &s, room.clone()),
        (json!({"since": 30.0, "until": 939.0}), &s, room.clone()),
        (json!({"since": 30.0, "resume_at": 970.0}), &s, walled(Some(970.0))),
        (json!({"since": 30.0}), &s, walled(None)),
        (json!({"since": 30.0, "resume_at": 910.0}), &custom, walled(Some(910.0))),
        (json!({"since": 30.0, "resume_at": 879.0}), &custom, room.clone()),
    ] {
        let got = super::token_pool_from_account(&Read::Known("second".to_owned()), Some("codex"), door.as_object(), &pools, cfg, 1_000.0, None);
        assert_eq!(got, want, "{door}");
    }
}

/// Work on a walled seat counts as moved only on positive proof that another seat holds it now.
#[test]
fn a_walled_seats_work_is_moved_only_when_another_seat_holds_it() {
    use fleetd_bones::stack_pass::{LayerState, Read};
    use serde_json::{json, Value};
    let now = test_now();
    let future = now + 3600.0;
    let row = |more: Value| {
        let mut row = json!({"id": "task/1", "kind": "task", "state": "open", "ev": "add", "at": 1_796_000_000.0,
            "by": "lead", "owner": "seat-a"});
        for (k, v) in more.as_object().unwrap() {
            row[k] = v.clone();
        }
        row
    };
    let placed = |state: &str, seat: &str, until: Value| json!({"state": state, "seat": seat, "until": until});
    let held_by = |refs: Value, placed: Value| row(json!({"refs": refs, "placed": placed}));
    let moved = |state: &str| held_by(json!(["claimed:seat-b"]), placed(state, "seat-b", json!(future)));
    let claim = |by: &str, owner: &str, holder: &str| row(json!({"ev": "claim", "by": by, "owner": owner, "refs": [format!("claimed:{holder}")]}));
    let standdown = |until: f64| row(json!({"ev": "standdown", "standdown": {"reason": "waiting on hardware", "until": until}}));
    let released = |refs: Value| held_by(refs, json!({"seat": "seat-b", "until": future, "state": "released", "released": now - 10.0}));
    // None: the reading is unread, never "moved".
    let (stays, gone, unread) = (Some(false), Some(true), None::<bool>);
    let mut cases = vec![
        ("held only", vec![row(json!({"placed": {"state": "held", "seat": "seat-b"}})), row(json!({"id": "task/2", "placed": {"state": "held", "seat": null}}))], false, stays),
        ("placed and picked elsewhere", vec![moved("placed"), moved("picked")], true, gone),
        ("one moved, one unplaced", vec![moved("placed"), row(json!({"id": "task/2"}))], true, stays),
        ("placed on itself", vec![held_by(json!(["claimed:seat-a"]), placed("placed", "seat-a", json!(future)))], true, stays),
        ("own claim, any case", vec![claim("Seat-A", "Seat-A", "seat-a")], true, stays),
        ("another's claim", vec![claim("seat-b", "seat-a", "seat-b")], true, gone),
        ("claimed from another", vec![claim("seat-a", "lead", "seat-a")], true, stays),
        ("stood down", vec![standdown(future)], false, stays),
        ("stand-down over", vec![standdown(now - 60.0)], true, stays),
        ("blank claim", vec![row(json!({"refs": ["claimed:   "]}))], true, unread),
        ("blank seat", vec![held_by(json!(["claimed:   "]), placed("picked", "   ", json!(future)))], true, unread),
        ("no claim ref", vec![row(json!({"placed": placed("placed", "seat-b", json!(future))}))], true, unread),
        ("claim ref of a third", vec![held_by(json!(["claimed:seat-c"]), placed("picked", "seat-b", json!(future)))], true, unread),
        ("no until", vec![held_by(json!(["claimed:seat-b"]), placed("placed", "seat-b", Value::Null))], true, unread),
        ("until now", vec![held_by(json!(["claimed:seat-b"]), placed("placed", "seat-b", json!(now)))], true, unread),
        ("released", vec![released(json!([]))], true, unread),
        ("released, ref left", vec![released(json!(["claimed:seat-b"]))], true, unread),
    ];
    cases.push(("routed rows alone", Vec::new(), true, stays));
    for (tag, rows, work, rerouted) in cases {
        let routed = [json!({"id": "proj/71", "status": "in_progress", "owner": "seat-a", "priority": "P0", "title": "routed"})];
        let routed = if rows.is_empty() { &routed[..] } else { &[] };
        let (seat, judged) = read_tokens_for_records_at(&tag.replace([' ', ','], "-"), now, &rows, routed);
        assert_eq!(seat.has_work, Read::Known(work), "{tag}: {seat:?}");
        match rerouted {
            Some(want) => assert_eq!(seat.rerouted, Read::Known(want), "{tag}: {seat:?}"),
            None => assert!(matches!(seat.rerouted, Read::Unread(_)), "{tag}: {seat:?}"),
        }
        let state = match (work, rerouted) {
            (_, None) => LayerState::Unmeasured,
            (true, Some(false)) => LayerState::Broken,
            _ => LayerState::Ok,
        };
        assert_eq!(judged.state, state, "{tag}: {judged:?}");
    }
}

fn write_tokens_pool_fixture(
    root: &Path,
    now: f64,
    alpha_email: &str,
    max_email: &str,
    with_agy_usage: bool,
) {
    use serde_json::json;

    let global = root.join("_global");
    std::fs::create_dir_all(global.join(".state")).unwrap();
    std::fs::create_dir_all(global.join("seats")).unwrap();
    std::fs::create_dir_all(root.join("state/seats")).unwrap();
    std::fs::create_dir_all(root.join("proc")).unwrap();
    std::fs::write(global.join(".state/autoswitch.log"), "ok\n").unwrap();

    let alpha_key = format!("m-{}", fleetd_planner::credhomes::login_digest(alpha_email));
    let max_key = format!("m-{}", fleetd_planner::credhomes::login_digest(max_email));
    let codex_digest = fleetd_planner::credhomes::login_digest("codex-member@example.invalid");

    let even_pace = json!({
        "ts": now,
        "fresh_until": now + 3600.0,
        "pools": [
            {
                "name": "alpha-claude-team",
                "family": "anthropic",
                "scope": "detail",
                "homed": true,
                "project": "project-alpha",
                "state": "AHEAD",
                "quota_known": true,
                "remaining_pct": 17.0,
                "capacity_pct": 100.0,
                "ts": now,
                "members": ["a…@example.invalid"],
                "member_logins": {},
                "unit_basis": {"window_h": 168.0, "sizes": [[alpha_key, 1.0]]},
                "fold": {
                    "room": {"pct": 17.0, "of_pct": 100.0, "unread": []},
                    "accounts": [{"key": alpha_key, "label": "a…@example.invalid"}],
                    "next_reset": {"at": now + 86400.0}
                }
            },
            {
                "name": "claude max pool",
                "family": "anthropic",
                "scope": "shared",
                "state": "ON PACE",
                "quota_known": true,
                "remaining_pct": 40.0,
                "capacity_pct": 100.0,
                "ts": now,
                "members": ["m…@example.invalid"],
                "member_logins": {},
                "unit_basis": {"window_h": 168.0, "sizes": [[max_key, 1.0]]},
                "fold": {
                    "room": {"pct": 40.0, "of_pct": 100.0, "unread": []},
                    "accounts": [{"key": max_key, "label": "m…@example.invalid"}],
                    "next_reset": {"at": now + 86400.0}
                }
            },
            {
                "name": "codex free",
                "family": "codex",
                "scope": "detail",
                "state": "UNKNOWN",
                "quota_known": false,
                "why": "quota UNKNOWN",
                "ts": now,
                "members": ["f…@example.invalid"],
                "member_logins": {}
            },
            {
                "name": "codex pool",
                "family": "codex",
                "scope": "shared",
                "state": "AHEAD",
                "quota_known": true,
                "remaining_pct": 63.4,
                "capacity_pct": 100.0,
                "ts": now,
                "members": ["c…@example.invalid"],
                "member_logins": {(codex_digest): "opaque-codex-member"},
                "fold": {
                    "room": {"pct": 63.4, "of_pct": 100.0, "unread": []},
                    "accounts": [{"key": "opaque-codex-member", "label": "c…@example.invalid"}],
                    "next_reset": {"at": now + 86400.0}
                }
            },
            {
                "name": "devin pool, Devin's status API reads plan Pro",
                "family": "devin",
                "scope": "shared",
                "meter": "paid",
                "meter_models": ["swe-2-1-medium", "swe-2-flash"],
                "drawn_by": ["other-devin-paid"],
                "state": "UNKNOWN",
                "quota_known": true,
                "remaining_pct": 0.0,
                "capacity_pct": 100.0,
                "walled_until": now + 86400.0,
                "ts": now,
                "members": ["devin 81f91c4d"],
                "member_logins": {},
                "fold": {
                    "room": {"pct": 0.0, "of_pct": 100.0, "unread": []},
                    "accounts": [{"key": "81f91c4d", "label": "devin 81f91c4d"}],
                    "next_reset": {"at": now + 86400.0}
                }
            },
            {
                "name": "devin pool, Devin's status API reads plan Pro (free-limit meter)",
                "family": "devin",
                "scope": "shared",
                "meter": "free",
                "meter_models": ["swe-2-1-medium", "swe-2-flash"],
                "drawn_by": ["other-devin-free"],
                "state": "ON PACE",
                "quota_known": true,
                "remaining_pct": 100.0,
                "capacity_pct": 100.0,
                "ts": now,
                "members": ["devin 81f91c4d free-limit"],
                "member_logins": {},
                "fold": {
                    "room": {"pct": 100.0, "of_pct": 100.0, "unread": []},
                    "accounts": [{"key": "81f91c4d:free-limit", "label": "devin 81f91c4d free-limit"}],
                    "next_reset": {"at": now + 86400.0}
                }
            },
            {
                "name": "deepseek pool",
                "family": "deepseek",
                "scope": "shared",
                "state": "UNKNOWN",
                "quota_known": false,
                "why": "pane host status unavailable",
                "ts": now,
                "members": []
            }
        ]
    });
    std::fs::write(global.join(".state/even-pace.json"), even_pace.to_string()).unwrap();

    if with_agy_usage {
        let agy_usage = json!({
            "v": 1,
            "source": "orca",
            "active_account_id": "22222222-2222-2222-2222-222222222222",
            "at": now - 30.0,
            "bucket": "gemini-weekly",
            "accounts": [
                {
                    "name": "acct1",
                    "account_id": "11111111-1111-1111-1111-111111111111",
                    "ambient": false,
                    "group": "Gemini Models",
                    "read_at": now - 30.0,
                    "remaining": 0.0,
                    "resets_at": now + 86400.0
                },
                {
                    "name": "acct2",
                    "account_id": "22222222-2222-2222-2222-222222222222",
                    "ambient": true,
                    "group": "Gemini Models",
                    "read_at": now - 30.0,
                    "remaining": 0.67,
                    "resets_at": now + 400000.0
                }
            ]
        });
        std::fs::write(global.join(".state/agy-usage.json"), agy_usage.to_string()).unwrap();
    }
}

fn make_census_row(
    pid: i32,
    seat: &str,
    kind: fleetd_seats::census::Kind,
    cli: &'static str,
    home: Option<String>,
) -> fleetd_seats::census::Row {
    fleetd_seats::census::Row {
        pid,
        ppid: 1,
        starttime: 12345 + pid as u64,
        comm: cli.into(),
        kind,
        cli,
        seat: Some(seat.into()),
        home,
        session: None,
        session_via: None,
        attribution: "env",
        family_env: None,
        session_shared: false,
        harness_pid: None,
        cwd: None,
        pane: None,
        leader: None,
        parent_pid: None,
        headless: false,
        child: false,
    }
}

#[test]
fn each_seat_is_read_from_the_meter_of_the_login_it_spends() {
    use fleetd_bones::stack_pass::{PoolState, Read};
    use fleetd_seats::census::{Census, Kind, Source, SourceState};
    use serde_json::json;
    use std::sync::Arc;

    let now = test_now();
    let root = std::env::temp_dir().join(format!("fleet-front-tokens-meters-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (alpha, max) = ("alpha-fixture@example.invalid", "max-fixture@example.invalid");
    write_tokens_pool_fixture(&root, now, alpha, max, true);
    let (global, state_root) = (root.join("_global"), root.join("state"));
    let home = |name: &str, body: serde_json::Value| {
        let dir = root.join("homes").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".claude.json"), body.to_string()).unwrap();
        dir.to_string_lossy().into_owned()
    };
    let login = |email: &str| json!({"oauthAccount": {"emailAddress": email}});
    let alpha_home = home("alpha", login(alpha));
    // A proxy home that carries a Claude login all the same: a proxy seat spends at its provider.
    let proxy = home("proxy", login(alpha));
    std::fs::create_dir_all(global.join("token-board")).unwrap();
    std::fs::write(global.join("token-board/tier-table.json"), json!({"meters": [
        {"match": {"seat": "local-free"}, "tier": "always-on", "why": "local", "source": "owner"},
        {"match": {"seat": "local-parked"}, "tier": "always-on", "why": "local", "source": "owner"},
    ]}).to_string()).unwrap();
    std::fs::write(global.join(".state/wall-door.json"),
        json!({"local-parked": {"since": now - 60.0, "resumed": null, "released": null}}).to_string()).unwrap();
    std::fs::write(global.join(".state/usage-stated.jsonl"), format!("{}\n", json!({"v": 1, "family": "codex",
        "account": "stated-wall", "window": "weekly", "used_pct": 100.0, "resets_at": now + 3600.0, "read_at": now - 60.0,
        "source": "programmatic", "by": "vendorread", "seats": ["stated-wall"]}))).unwrap();

    let native = |home: &str| json!({"family": "claude", "harness": "claude-native", "config_home": home});
    let proxied = |family: &str| json!({"family": family, "harness": "claude-proxy", "config_home": proxy});
    let devin = |model: &str| json!({"family": "devin", "harness": "vendor-cli", "cli": "devin", "model": model,
        // A pool name left from before a model switch must not hide the wall of the meter it draws now.
        "pool": "devin pool, Devin's status API reads plan Pro (free-limit meter)", "config_home": "/fixture/devin-cli/config"});
    let (claude_seat, vendor) = ("claude", "vendor");
    let seats: Vec<(&str, serde_json::Value, &'static str, Option<String>)> = vec![
        ("alpha-native", native(&alpha_home), claude_seat, Some(alpha_home.clone())),
        ("max-native", native(&home("max", login(max))), claude_seat, Some(home("max", login(max)))),
        ("no-login", native(&home("bare", json!({}))), claude_seat, Some(home("bare", json!({})))),
        ("outsider", native(&home("out", login("nobody@example.invalid"))), claude_seat, Some(home("out", login("nobody@example.invalid")))),
        ("proxy-codex", proxied("codex"), claude_seat, Some(proxy.clone())),
        ("proxy-deepseek", proxied("deepseek"), claude_seat, Some(proxy.clone())),
        ("proxy-savant", proxied("savant"), claude_seat, Some(proxy.clone())),
        ("proxy-unknown", json!({"harness": "claude-proxy", "config_home": proxy}), claude_seat, Some(proxy.clone())),
        ("stated-wall", proxied("codex"), claude_seat, Some(proxy.clone())),
        ("local-free", proxied("qwen4"), claude_seat, Some(proxy.clone())),
        ("local-parked", proxied("qwen4"), claude_seat, Some(proxy.clone())),
        ("devin-free", devin("devin/swe-2-flash"), vendor, None),
        ("devin-paid", devin("devin/deepseek-v4.1-flash-1214"), vendor, None),
        ("seat-agy", json!({"family": "gemini-agy", "harness": "vendor-cli", "model": "gemini-4-neon-high",
            "agent_cmd": "/usr/local/bin/agy --model gemini-4-neon-high"}), vendor, None),
        ("broken-record", native(&alpha_home), claude_seat, Some(alpha_home.clone())),
    ];
    let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats")).with_global_dir(global.clone());
    let mut census = Census::default();
    census.sources.insert(Source::ProcListing, SourceState::Read);
    census.sources.insert(Source::Environ, SourceState::Read);
    let mut running = |pid: i32, seat: &str, cli: &'static str, home: Option<String>| {
        let kind = if cli == "claude" { Kind::Anthropic } else { Kind::Vendor };
        let mut row = make_census_row(pid, seat, kind, cli, home);
        row.family_env = (seat == "no-login").then(|| "claude".into());
        census.rows.push(row);
        census.by_seat.insert(seat.into(), vec![pid]);
    };
    for (i, (seat, record, kind, home)) in seats.iter().enumerate() {
        let mut rec = record.as_object().cloned().unwrap();
        rec.insert("v".into(), json!(2));
        rec.insert("seat".into(), json!(seat));
        fleetd_seats::record::put_map(&register, seat, &mut rec).unwrap();
        running(6000 + i as i32, seat, kind, home.clone());
    }
    // A process the register never named is no seat; a registered seat whose record does not read stays judged.
    running(6999, "stray", claude_seat, Some(alpha_home.clone()));
    let broken = state_root.join("seats/broken-record.json");
    std::fs::remove_file(&broken).unwrap();
    std::fs::create_dir(&broken).unwrap();

    let duty = fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
        root.join("proc"),
        Arc::new(move |_| census.clone()),
        Arc::new(|| Ok(Vec::new())),
    );
    let tasks = fleetd_tasks::Tasks::open(&global);
    let setting = super::residentpasses::Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::with_homes(&global, None)));
    let read = || super::read_tokens_reading(&global, &duty.stack_seats().unwrap(), &fleetd_planner::Planner::new(&global), &tasks, &setting, now).unwrap();
    let reading = read();
    let seat = |name: &str| reading.seats.iter().find(|s| s.seat == name).unwrap_or_else(|| panic!("{name}: {:?}", reading.seats));

    let room = Read::Known(PoolState::Room);
    let walled = |since, until| Read::Known(PoolState::Walled { since, until });
    for (name, account) in [("alpha-native", alpha), ("max-native", max), ("seat-agy", "acct2")] {
        assert_eq!(seat(name).account, Read::Known(fleetd_planner::credhomes::login_digest(account)), "{:?}", seat(name));
    }
    for (name, pool) in [
        ("alpha-native", room.clone()),
        ("max-native", room.clone()),
        ("seat-agy", room.clone()),
        ("proxy-codex", room.clone()),
        ("devin-free", room.clone()),
        ("local-free", room.clone()),
        ("stated-wall", walled(None, Some(now + 3600.0))),
        ("local-parked", walled(Some(now - 60.0), None)),
    ] {
        assert_eq!(seat(name).pool, pool, "{:?}", seat(name));
    }
    assert!(matches!(seat("devin-paid").pool, Read::Known(PoolState::Walled { since: None, until: Some(u) }) if (u - now - 86400.0).abs() < 60.0),
        "{:?}", seat("devin-paid"));
    for name in ["outsider", "proxy-deepseek", "proxy-savant"] {
        assert!(matches!(seat(name).pool, Read::Unread(_)), "{:?}", seat(name));
    }
    for name in ["no-login", "proxy-unknown"] {
        assert!(matches!(seat(name).account, Read::Unread(_)), "{:?}", seat(name));
    }
    assert!(reading.seats.iter().all(|s| s.seat != "stray"), "{:?}", reading.seats);
    seat("broken-record");

    // With no record of the agy accounts its room is unread, never room.
    std::fs::remove_file(global.join(".state/agy-usage.json")).unwrap();
    let agy = read().seats.into_iter().find(|s| s.seat == "seat-agy").unwrap();
    assert!(matches!(agy.pool, Read::Unread(_)) || matches!(agy.account, Read::Unread(_)), "{agy:?}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn comms_reads_a_deaf_seat_as_deaf_and_only_a_standing_wall_exempts() {
    use fleetd_bones::stack_pass::{comms_row, LayerState, NeedsSettings, Read};
    use fleetd_seats::census::{Census, Kind, Source, SourceState};
    use serde_json::json;
    use std::sync::Arc;

    let now = 1_797_200_000.0;
    let root = std::env::temp_dir().join(format!("fleet-front-comms-l7-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (global, state_root, proc_root) = (root.join("_global"), root.join("state"), root.join("proc"));
    let chat_dir = global.join("chat");
    for d in [global.join("seats"), global.join(".state"), state_root.join("seats"), chat_dir.clone(), proc_root.clone()] {
        std::fs::create_dir_all(d).unwrap();
    }
    let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
        .with_global_dir(global.clone());
    for (seat, harness) in [("healthy-seat", "vendor-cli"), ("rest-seat", "claude"), ("deaf-seat", "claude"), ("broken-seat", "claude")] {
        let mut rec = json!({"v": 2, "seat": seat, "harness": harness, "ts": "2026-12-10T00:00:00Z"}).as_object().cloned().unwrap();
        fleetd_seats::record::put_map(&register, seat, &mut rec).unwrap();
    }
    // A registered seat whose record no longer reads is still judged; only a process nobody registered is skipped.
    let broken = state_root.join("seats/broken-seat.json");
    std::fs::remove_file(&broken).unwrap();
    std::fs::create_dir(&broken).unwrap();
    fleetd_seats::wake::rest::mark(&global, "rest-seat", "owner paused", "owner", "owner", Some(now + 3600.0), now).unwrap();

    let mut census = Census::default();
    census.sources.insert(Source::ProcListing, SourceState::Read);
    census.sources.insert(Source::Environ, SourceState::Read);
    for (pid, seat) in [(6001, "healthy-seat"), (6002, "rest-seat"), (6003, "deaf-seat"), (6004, "stray-demo"), (6005, "broken-seat")] {
        let row = make_census_row(pid, seat, Kind::Codex, "codex", Some("/fixture/acct".into()));
        // The beacon reader keeps a held census only while its processes stand in /proc.
        let dir = proc_root.join(pid.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("stat"), format!("{pid} (codex) S 1 {pid} {pid} {} {}\n", ["0"; 15].join(" "), row.starttime)).unwrap();
        census.rows.push(row);
        census.by_seat.insert(seat.into(), vec![pid]);
    }
    let seats = Arc::new(
        fleetd_seats::SeatsDuty::new(&global, &state_root, Some(chat_dir.clone())).with_runtime(
            proc_root.clone(),
            Arc::new(move |_| census.clone()),
            Arc::new(|| Ok(Vec::new())),
        ),
    );
    let census_reads = Arc::new(fleetd_chat::beaconcensus::SeatsReads::new(Arc::clone(&seats), &global, &state_root, &proc_root));
    let chat = Arc::new(
        fleetd_chat::ChatDuty::new(&chat_dir, &global)
            .with_settings_root(&global)
            .with_census(Arc::clone(&census_reads) as Arc<dyn fleetd_chat::beaconcensus::SeatSide>, &proc_root),
    );
    chat.store().ensure_dirs().unwrap();
    let roster: serde_json::Map<_, _> = ["healthy-seat", "rest-seat", "deaf-seat", "peer-seat"].into_iter()
        .map(|s| (s.to_owned(), json!({"last_seen": 1_797_150_000.0}))).collect();
    std::fs::write(chat_dir.join(".roster.json"), serde_json::to_vec(&roster).unwrap()).unwrap();
    // Old rows that are owed by nobody: service notices, a seen mention and a closed meld.
    let say = |id: &str, from: &str, text: &str| format!("{}\n", json!({"id": id, "from": from, "ts": "2026-12-10T00:00:00Z", "text": text}));
    std::fs::write(chat.store().room_path("main"), [
        say("svc-1", "bones", "@healthy-seat [ACT] service notice"),
        say("seen-plain", "peer-seat", "@healthy-seat thanks for the update"),
        say("meld-done", "peer-seat", "@healthy-seat MELD OUTCOME: AGREED | BAR: green | FINDINGS: none | TIP: design | NEXT: none [DONE]"),
    ].concat()).unwrap();

    let beacons = chat.beacon_reader(Arc::clone(&census_reads));
    let got = super::read_comms_seats(&seats.stack_seats().unwrap(), &seats, &beacons, &chat, now).expect("read_comms_seats");
    let seat = |name: &str| got.iter().find(|s| s.seat == name).unwrap_or_else(|| panic!("{name}: {got:?}")).clone();
    assert!(got.iter().all(|s| s.seat != "stray-demo"), "{got:?}");
    seat("broken-seat");
    let (healthy, resting, deaf) = (seat("healthy-seat"), seat("rest-seat"), seat("deaf-seat"));
    assert_eq!(healthy.owed, Read::Known(None), "{healthy:?}");
    assert_eq!(resting.wake, Read::Known("RESTING".into()), "{resting:?}");
    assert_eq!(deaf.wake, Read::Known("DEAF".into()), "{deaf:?}");
    assert_eq!(deaf.in_a_turn, Read::Known(false), "{deaf:?}");
    assert!(matches!(resting.in_a_turn, Read::Unread(_)), "{resting:?}");
    let judged = |seats: &[_]| comms_row(seats, &NeedsSettings::default(), now).state;
    assert_eq!(judged(&[healthy.clone(), resting.clone()]), LayerState::Ok);
    assert_eq!(judged(&[healthy, resting, deaf]), LayerState::Broken);

    for (entry, until) in [
        (json!({"until": now + 60.0, "resumed": null, "released": null}), Some(now + 60.0)),
        (json!({"until": now + 604_800.0, "resumed": now - 3600.0, "released": null}), Some(now - 3600.0)),
        (json!({"until": now - 600.0, "resumed": now - 595.0, "released": null}), Some(now - 600.0)),
        (json!({"until": now + 86_400.0, "resumed": null, "released": now - 10.0}), None),
    ] {
        std::fs::write(global.join(".state/wall-door.json"), json!({"healthy-seat": entry}).to_string()).unwrap();
        let got = super::read_comms_seats(&seats.stack_seats().unwrap(), &seats, &beacons, &chat, now).unwrap();
        assert_eq!(got.iter().find(|s| s.seat == "healthy-seat").unwrap().walled_until, until, "{entry}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn bound_hook_compact_captures_manifest_for_claude_seat_by_default_in_custom_state_root() {
    use fleetd_infra::duty::{Call as DutyCall, Roster};
    use std::time::{Duration, Instant};

    struct EmptyRoster;
    impl Roster for EmptyRoster {
        fn known(&self, _name: &str) -> Option<bool> {
            None
        }
    }

    let root = std::env::temp_dir().join(format!(
        "fleet-front-bound-compact-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = std::fs::remove_dir_all(&root);
    let global = root.join("fleet/_global");
    let state_root = root.join("custom-state");
    let chat_dir = global.join("chat");
    std::fs::create_dir_all(state_root.join("seats")).unwrap();
    std::fs::create_dir_all(&chat_dir).unwrap();
    std::fs::write(
        state_root.join("seats/heron.json"),
        serde_json::json!({"seat": "heron", "harness": "claude-native"}).to_string(),
    )
    .unwrap();
    let session = "s-front-default-compact";
    let transcript = root.join(format!("{session}.jsonl"));
    let line = serde_json::json!({
        "type": "user",
        "turnOrigin": "human",
        "origin": {"kind": "human"},
        "promptSource": "typed",
        "sessionId": session,
        "promptId": "p1",
        "uuid": "u1",
        "timestamp": "2026-12-06T08:00:00.000Z",
        "isSidechain": false,
        "message": {"role": "user", "content": "front bound compact owner directive"}
    });
    std::fs::write(&transcript, format!("{line}\n")).unwrap();

    let duties = super::duties_at_kernel_if(&global, &state_root, &chat_dir, false).unwrap();
    let seats = duties
        .iter()
        .find(|d| d.number() == 2)
        .expect("seats duty (duty 2) composed");
    let payload = serde_json::json!({
        "hook_event_name": "PreCompact",
        "session_id": session,
        "transcript_path": transcript.to_string_lossy(),
        "cwd": root.to_string_lossy(),
        "trigger": "auto"
    });
    let req = serde_json::json!({
        "words": ["handoff", "check", "--hook-json"],
        "stdin": payload.to_string(),
        "cwd": root.to_string_lossy()
    });
    let caller = serde_json::json!({"name": "heron", "session_id": session});
    let ans = seats
        .call(&DutyCall {
            op: "cli.run",
            request: req.as_object().unwrap(),
            caller: Some(&caller),
            roster: &EmptyRoster,
            deadline: Instant::now() + Duration::from_secs(30),
        })
        .expect("handoff check --hook-json answers");
    let lines = ans
        .get("lines")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let manifest_path = global
        .join(".state/powercompact")
        .join(format!("{session}.manifest.json"));
    let manifest = std::fs::read_to_string(&manifest_path).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        lines.contains("[fleet power-compact steering]"),
        "bound hook_compact must return power-compact steering for a Claude seat in custom state_root without optin-seats.json; got lines={lines:?}, ans={ans}"
    );
    assert!(
        manifest.contains("front bound compact owner directive"),
        "bound hook_compact must settle a manifest for a Claude seat in custom state_root without optin-seats.json; manifest={manifest:?}"
    );
}

/// `fleet seat helpers`' reader, exercised through the one the front binds (`super::helper_lines`, the closure
/// `seats_duty` hands to `with_helper_lines`) over a real config home: Claude keeps the transcript at
/// `projects/<project-slug>/<session>.jsonl`, so a seat whose session lives in a project folder lists its running
/// helpers. A seat whose config home holds no transcript at all is UNKNOWN, never a confident zero.
#[test]
fn the_bound_helper_lines_reader_finds_the_transcript_under_its_project_folder() {
    let root = std::env::temp_dir().join(format!("fleet-helper-lines-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (global, home) = (root.join("fleet/_global"), root.join("home"));
    std::fs::create_dir_all(global.join(".state")).unwrap();
    let session = format!("helper-lines-{}", std::process::id());
    let project = home.join("projects/-work-checkout-a");
    let subs = project.join(&session).join("subagents");
    std::fs::create_dir_all(&subs).unwrap();
    std::fs::write(project.join(format!("{session}.jsonl")), "{}\n").unwrap();
    let stamp = fleetd_infra::time::UtcTimestamp::now().expect("the clock reads").format_utc_seconds();
    std::fs::write(subs.join("agent-worker.jsonl"), format!("{}\n", serde_json::json!({
        "type": "assistant", "timestamp": stamp,
        "message": {"stop_reason": "tool_use", "content": [
            {"type": "tool_use", "id": "c1", "name": "Bash", "input": {"description": "check the log", "command": "tail -f out.log"}}]}})))
        .unwrap();

    let reader = super::helper_lines(&global);
    let record = |s: &str| serde_json::json!({"session": s, "config_home": home.to_string_lossy()}).as_object().unwrap().clone();
    let none = std::path::Path::new("/proc");
    let lines = reader(&record(&session), &[], none).expect("the transcript is under a project folder, so the walk reads");
    assert_eq!(lines.len(), 1, "the running helper of {session} must be listed, not walked past: {lines:?}");
    assert_eq!(lines[0]["act"], serde_json::json!("check the log"), "{lines:?}");

    // The same reader on a config home that holds no transcript: UNKNOWN, never an empty list read as zero.
    let why = reader(&record(&format!("no-such-{session}")), &[], none).expect_err("a seat with no transcript is UNKNOWN, never a confident zero");
    assert!(why.contains("no session transcript"), "{why}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn overdue_task_owner_ignores_unowned_placeholder_and_gone_seats() {
    use fleetd_store::settings::off_census::{CensusReading, CensusRow, Judged};
    use std::sync::Arc;
    let root = std::env::temp_dir().join(format!("fleet-overdue-owner-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let chat_dir = root.join("chat");
    std::fs::create_dir_all(&chat_dir).unwrap();
    std::fs::create_dir_all(root.join("seats")).unwrap();
    std::fs::write(
        root.join("settings.json"),
        r#"{"seats.integrator_seat":"fallback-lead"}"#,
    )
    .unwrap();
    // Roster holds live-seat only; gone-seat is absent from both .roster.json and seats/.
    std::fs::write(
        chat_dir.join(".roster.json"),
        serde_json::json!({"live-seat": {}}).to_string(),
    )
    .unwrap();
    let bounds = fleetd_tasks::settings::Settings::from_values(&serde_json::Map::new())
        .unwrap()
        .ledger;
    let mut ledger = fleetd_tasks::ledger::Ledger::open(root.join("follow.jsonl"), bounds).unwrap();
    let _held = ledger.lock().unwrap();
    for (id, owner) in [
        ("task/101", "UNOWNED"),
        ("task/102", "-"),
        ("task/103", "gone-seat"),
        ("task/104", "live-seat"),
        ("task/105", ""),
    ] {
        let row = serde_json::json!({
            "id": id,
            "kind": "task",
            "state": "open",
            "title": format!("flip {id}"),
            "owner": owner,
            "priority": "P2",
            "created": 100.0,
            "project": "fleet",
        });
        ledger.append(row.as_object().unwrap()).unwrap();
    }
    drop(_held);
    let tasks = Arc::new(fleetd_tasks::Tasks::open(&root));
    let chat = Arc::new(fleetd_chat::ChatDuty::new(&chat_dir, &root).with_settings_root(&root));
    let seats = Arc::new(fleetd_seats::SeatsDuty::new(&root, &root, Some(chat_dir.clone())));
    let owner = super::overdue_task_owner(&tasks, &chat, &seats);

    assert_eq!(owner("task/104").as_deref(), Some("live-seat"), "live roster seat must be kept");
    assert_eq!(owner("task/101"), None, "UNOWNED placeholder must fall through");
    assert_eq!(owner("task/102"), None, "dash placeholder must fall through");
    assert_eq!(owner("task/103"), None, "gone seat not on roster must fall through");
    assert_eq!(owner("task/105"), None, "empty native owner (union UNOWNED) must fall through");

    // End-to-end through readiness::Meter: UNOWNED and gone-seat fall through to fallback-lead.
    let setting = super::residentpasses::Setting::from_duty(Arc::new(fleetd_store::SettingsDuty::new(&root)));
    let meter = super::readiness::Meter::new(&root, &root, None, setting, super::readiness::Sample::default())
        .with_task_owner(owner);
    let census = CensusReading {
        switches: 3,
        off: 3,
        judged: Judged::BuildsFleet,
        readiness: vec![],
        live: vec![],
        overdue: vec![
            CensusRow {
                product: "fleet".into(),
                key: "demo.unowned".into(),
                why: "deliberate since 2026-12-19 (task/101)".into(),
                flip_row: "task/101".into(),
                due: "2026-12-19".into(),
            },
            CensusRow {
                product: "fleet".into(),
                key: "demo.gone".into(),
                why: "deliberate since 2026-12-19 (task/103)".into(),
                flip_row: "task/103".into(),
                due: "2026-12-19".into(),
            },
            CensusRow {
                product: "fleet".into(),
                key: "demo.live".into(),
                why: "deliberate since 2026-12-19 (task/104)".into(),
                flip_row: "task/104".into(),
                due: "2026-12-19".into(),
            },
        ],
        engine: vec![],
        source: "test".into(),
        tree: "test".into(),
    };
    let reading = meter.read(&census, 1_798_588_800.0);
    let author_of = |subj: &str| {
        reading
            .breaches
            .values()
            .find(|p| p.subject == subj)
            .and_then(|p| p.author.as_deref())
            .map(str::to_owned)
    };
    assert_eq!(author_of("overdue: fleet demo.unowned").as_deref(), Some("fallback-lead"));
    assert_eq!(author_of("overdue: fleet demo.gone").as_deref(), Some("fallback-lead"));
    assert_eq!(author_of("overdue: fleet demo.live").as_deref(), Some("live-seat"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn engine_off_names_no_engine_switch_and_a_file_that_still_names_one_reads() {
    let root = std::env::temp_dir().join(format!(
        "fleet-front-engine-off-17510-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = std::fs::remove_dir_all(&root);
    let land = root.join(fleetd_land::lands::FOLDER);
    let state = root.join(".state");
    std::fs::create_dir_all(&land).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        root.join("settings.json"),
        r#"{"land.next.projects": ["alpha={\"trunk\":\"main\"}", "beta={\"trunk\":\"main\"}", "gamma={\"trunk\":\"main\"}"]}"#,
    )
    .unwrap();
    for proj in ["alpha", "beta", "gamma"] {
        std::fs::write(
            land.join(format!("{proj}.json")),
            r#"{"engine": {"behind": {"cores": 12}}, "door": {"check_ms": 60000}, "rooms": {"runner": "rooms"}}"#,
        )
        .unwrap();
    }
    // Seed legacy per-project timestamps from 2 days ago to ensure migration keeps earliest `since`.
    let now = 1_798_600_000.0;
    let earlier = (now as i64) - 2 * 86_400;
    let legacy_dates = serde_json::json!({
        "rows": {
            "alpha behind.apart_ms": earlier,
            "alpha rooms.follow": earlier,
            "beta rooms.follow": earlier + 3600,
            "gamma rooms.prewarm": earlier,
        }
    });
    std::fs::write(state.join("engine-off-dates.json"), legacy_dates.to_string()).unwrap();

    let setting = super::residentpasses::Setting::from_duty(std::sync::Arc::new(fleetd_store::SettingsDuty::with_homes(&root, None)));
    let rows = super::engine_off(&root, &setting, now);
    assert!(rows.is_empty(), "the engine names no default-off switch: {rows:?}");

    // A settings file that still names a retired switch, and an off.json that still names one, read as before
    // and never stop the engine: the census still names nothing.
    std::fs::write(
        land.join("alpha.json"),
        r#"{"engine": {"behind": {"cores": 12}}, "rooms": {"runner": "rooms", "follow": {"lowest": 1, "highest": 2}, "prewarm": true}}"#,
    )
    .unwrap();
    std::fs::write(
        land.join("off.json"),
        r#"{"rooms.follow": "rooms pinned 1 per box", "rooms.prewarm": "off to avoid idle core burn"}"#,
    )
    .unwrap();
    let after = super::engine_off(&root, &setting, now);
    assert!(after.is_empty(), "a file that still names rooms.follow or rooms.prewarm reads and names no switch: {after:?}");

    let _ = std::fs::remove_dir_all(&root);
}
