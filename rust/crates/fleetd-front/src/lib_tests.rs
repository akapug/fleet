use crate::routes::{Serve, Table};
use std::os::unix::fs::DirBuilderExt;

#[test]
fn a_start_of_an_unreadable_row_is_refused_not_taken_as_the_seat_own_project() {
    use fleetd_seats::duty::SeatsDuty;
    let root = std::env::temp_dir().join(format!("g5-front-borrowed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let global = root.join("_global");
    let state_root = root.join("state");
    std::fs::create_dir_all(global.join("seats")).unwrap();
    std::fs::create_dir_all(state_root.join("seats")).unwrap();
    // The seat's own project is `fleet`; the row is of another project, `shop`, with a checkout of its own.
    let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats")).with_global_dir(global.clone());
    let mut seat_rec = serde_json::json!({"v": 2, "seat": "seat-a", "project": "fleet"}).as_object().cloned().unwrap();
    fleetd_seats::record::put_map(&register, "seat-a", &mut seat_rec).unwrap();
    std::fs::write(global.join("registry.json"), serde_json::json!({"projects": {"shop": {"name": "shop", "path": "/srv/shop"}}}).to_string()).unwrap();
    // One row of the seat's own project, and one of another project's.
    let bounds = fleetd_tasks::settings::Settings::from_values(&serde_json::Map::new()).unwrap().ledger;
    let mut ledger = fleetd_tasks::ledger::Ledger::open(global.join("follow.jsonl"), bounds).unwrap();
    let _held = ledger.lock().unwrap();
    for row in [
        serde_json::json!({"id": "task/1", "kind": "task", "state": "open", "owner": "seat-a", "project": "fleet"}),
        serde_json::json!({"id": "task/2", "kind": "task", "state": "open", "owner": "seat-a", "project": "shop"}),
    ] {
        ledger.append(row.as_object().unwrap()).unwrap();
    }
    drop(_held);
    let tasks = fleetd_tasks::Tasks::open(&global);
    let seats = SeatsDuty::new(&global, &state_root, None);
    // A row of the seat's own project still gives Ok(None): it is not borrowed.
    assert_eq!(super::borrowed_helper_project_and_repo(&global, &tasks, &seats, "seat-a", "task/1"), Ok(None));
    // A row of another project is borrowed, with that project's checkout.
    let (proj, repo, may_land) = super::borrowed_helper_project_and_repo(&global, &tasks, &seats, "seat-a", "task/2").unwrap().expect("task/2 is borrowed");
    assert_eq!((proj.as_str(), repo.as_deref(), may_land), ("shop", Some(std::path::Path::new("/srv/shop")), false));
    // An unknown row and a row without a project are refused, naming the row and ending as a launch refusal does.
    let unknown = super::borrowed_helper_project_and_repo(&global, &tasks, &seats, "seat-a", "task/99").unwrap_err();
    assert!(unknown.contains("task/99") && unknown.ends_with(fleetd_tasks::resident::lanefill::ROW_INELIGIBLE_NOT_STARTING), "{unknown}");
    let bounds2 = fleetd_tasks::settings::Settings::from_values(&serde_json::Map::new()).unwrap().ledger;
    let mut ledger2 = fleetd_tasks::ledger::Ledger::open(global.join("follow.jsonl"), bounds2).unwrap();
    let _held2 = ledger2.lock().unwrap();
    ledger2.append(serde_json::json!({"id": "task/3", "kind": "task", "state": "open", "owner": "seat-a"}).as_object().unwrap()).unwrap();
    drop(_held2);
    let no_project = super::borrowed_helper_project_and_repo(&global, &tasks, &seats, "seat-a", "task/3").unwrap_err();
    assert!(no_project.contains("task/3") && no_project.ends_with(fleetd_tasks::resident::lanefill::ROW_INELIGIBLE_NOT_STARTING), "{no_project}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn autoswitch_owner_page_requires_phone_acknowledgement() {
    use super::PhoneOutcome::{Held, NotSent, Sent};
    use fleetd_planner::autoswitch::{Seams, NOT_BOUND};
    use std::{path::Path, sync::Arc};

    let root = Path::new("/nonexistent/autoswitch-owner-page-fixture");
    let seats = Arc::new(fleetd_seats::SeatsDuty::new(root, root, None));
    let title = "Fleet needs attention";
    let body = "Check the fleet's switch status.";
    let unbound = super::AutoswitchSeams::new(Arc::clone(&seats));
    assert_eq!(unbound.page_owner(title, body), Err(NOT_BOUND.into()));

    for (outcome, rc, line, expected) in [
        (Sent, 0, "transport accepted", Ok("paged")),
        (Held, 0, "held for the digest", Err("held by the phone policy")),
        (NotSent, 0, "pushed: contradictory reply", Err("duty 14 did not acknowledge phone delivery")),
        (NotSent, 1, "no transport accepted", Err("duty 14 did not acknowledge phone delivery")),
    ] {
        let push = Arc::new(move |sent_body: &str, kind: &str, source: &str, sent_title: &str| {
            assert_eq!((sent_body, kind, source, sent_title), (body, "storm", "autoswitch", title));
            (super::CliAnswer::out(rc, vec![line.into()]), outcome)
        });
        let bound = super::AutoswitchSeams::new(Arc::clone(&seats)).with_owner_push(push);
        assert_eq!(bound.page_owner(title, body).as_deref().map_err(String::as_str), expected);
    }
}

#[test]
fn the_ledger_marks_duty_exactly_the_ops_the_composed_duties_answer() {
    let root = std::env::temp_dir().join(format!("g5duties{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .unwrap();
    let duties = super::duties(&root).unwrap();
    let mut answered: Vec<&str> = duties.iter().flat_map(|d| d.ops().to_vec()).collect();
    answered.sort();
    let table = Table::ledger();
    let mut marked: Vec<&str> = table
        .iter()
        .filter(|r| r.serve == Serve::Duty)
        .map(|r| r.op.as_str())
        .collect();
    marked.sort();
    assert_eq!(marked, answered);
    for duty in &duties {
        duty.stop();
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// The kernel's escalation seat lookup reads duty 4's one lookup (`escalation::lead`).
#[test]
fn the_lane_slot_lead_is_the_escalation_seat() {
    let home = std::env::temp_dir().join(format!("g5slotlead{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let global = home.join("_global");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::write(global.join("settings.json"), r#"{"tasks.trunk_keeper.escalation_seat": "seat-route"}"#).unwrap();
    // The fleet home and fab home named outright: the runner's own FAB_HOME is not this fleet's.
    let lead = super::escalation_lead_at(home.clone(), home.clone());
    assert_eq!(lead(), Ok(Some("seat-route".to_owned())));
    std::fs::write(global.join("settings.json"), "{}").unwrap();
    assert_eq!(lead(), Ok(None), "no seat named is none, never a guess");
    let _ = std::fs::remove_dir_all(&home);
}

fn temp_global(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let base = std::env::temp_dir().join(format!("{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let global = base.join("_global");
    std::fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
    std::fs::DirBuilder::new().mode(0o700).create(&global).unwrap();
    (base, global)
}

#[test]
fn wall_door_tick_and_compose_do_not_reparse_shipped_settings_catalog() {
    let (wall_base, wall_root) = temp_global("g5walldoor-tick");
    let chat = wall_root.join("chat");
    let bones = fleetd_bones::Bones::start(&wall_root).unwrap();
    let seats = std::sync::Arc::new(super::seats_duty(&wall_root, &wall_root, &chat));
    let shared_duty = std::sync::Arc::new(fleetd_store::SettingsDuty::new(&wall_root));
    let setting = crate::residentpasses::Setting::from_duty(std::sync::Arc::clone(&shared_duty));
    assert_eq!(
        setting.found("fleetd.chat_dir"),
        Some(serde_json::Value::String("chat".to_owned()))
    );
    assert_eq!(setting.found("no.such.setting.key"), None);
    super::mount_wall_door(&bones, &seats, std::sync::Arc::new(|| Ok(Default::default())), &wall_root, &setting, &chat, &wall_root).unwrap();
    drop(setting);
    assert_eq!(
        std::sync::Arc::strong_count(&shared_duty),
        2,
        "WallDoor must hold the shared Arc<SettingsDuty> directly"
    );
    for target in 1..=2 {
        bones.ask("timer:kernel:tick:wall-door").unwrap();
        crate::testwait::until("wall-door tick", || bones.job("timer:kernel:tick:wall-door").is_some_and(|j| j.runs >= target));
    }
    let runs = bones.job("timer:kernel:tick:wall-door").map_or(0, |j| j.runs);
    assert!(runs >= 2, "wall-door tick did not run twice (runs={runs})");
    assert_eq!(
        std::sync::Arc::strong_count(&shared_duty),
        2,
        "WallDoor::run must keep reusing the shared Arc<SettingsDuty> across ticks"
    );
    bones.stop();
    let _ = std::fs::remove_dir_all(&wall_base);
}

#[test]
fn a_red_after_a_settings_write_is_cured_under_the_new_value() {
    let root = std::env::temp_dir().join(format!("g5-duty14-live-settings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let global = root.join("fleet/_global");
    let state_root = global.join("fleetd-front");
    let chat_dir = global.join("chat");
    std::fs::create_dir_all(&state_root).unwrap();
    std::fs::create_dir_all(&chat_dir).unwrap();
    // The landing engine's log of a project whose main is where this checkout's origin is: green once, red since, nobody guilty.
    let git = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&root).args(args).status().unwrap().success());
    git(&["init", "-q"]);
    git(&["remote", "add", "origin", "https://example.test/live.git"]);
    let (green, red) = ("a".repeat(40), "b".repeat(40));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let place = |commit: &str| serde_json::json!({"commit": commit, "tree": commit, "parent": green});
    let landed = |commit: &str| serde_json::json!({"landed": {"change": commit, "author": "", "place": place(commit), "touched": {"paths": [], "parts": []}, "chosen": [], "asked_at_ms": 0, "waited": []}});
    let answered = |commit: &str, answer: &str| serde_json::json!({"answered": {"check": {"test": ["live", "suite", "a::b"]}, "place": place(commit), "answer": answer, "runner": "box", "job": "job_1a2b3c", "started_ms": now, "ended_ms": now, "core_ms": 1}});
    let hunted = serde_json::json!({"hunted": {"test": ["live", "suite", "a::b"], "first_red": red, "end": "no_change"}});
    let events = [landed(&green), answered(&green, "passed"), landed(&red), answered(&red, "failed"), answered(&red, "failed"), hunted];
    let rows: String = events.iter().enumerate().map(|(n, e)| format!("{}\n", serde_json::json!({"seq": n + 1, "at_ms": now, "event": e}))).collect();
    std::fs::create_dir_all(global.join("land")).unwrap();
    std::fs::write(global.join("land/live.jsonl"), rows).unwrap();
    let project = serde_json::json!({"url": "https://example.test/live", "trunk": "main", "secrets": [], "types": [], "test": [], "parts": [], "door_core_ms": 1, "chosen_core_ms": 1});
    let mut settings = serde_json::json!({"fire.cure_red": true, "land.next.projects": [format!("live={project}")]});
    let write = |doc: &serde_json::Value| std::fs::write(global.join("settings.json"), doc.to_string()).unwrap();
    write(&settings);
    let bones = std::sync::Arc::new(fleetd_bones::Bones::start(&global).unwrap());
    let duty = std::sync::Arc::new(fleetd_store::SettingsDuty::with_homes(&global, None));
    let setting = crate::residentpasses::Setting::from_duty(duty);
    super::resident(&bones, &global, &state_root, &chat_dir, &setting).unwrap();

    // The checkout holds no such tip, so a cure that reads the new settings ends in that no, asking no model.
    settings["fire.repo"] = serde_json::json!(root);
    let seat = global.join("seats/local-one");
    std::fs::create_dir_all(&seat).unwrap();
    std::fs::create_dir_all(state_root.join("seats")).unwrap();
    std::fs::write(seat.join("config.yaml"), "port: 9\n").unwrap();
    std::fs::write(state_root.join("seats/local-one.json"), serde_json::json!({"seat": "local-one", "directory": seat}).to_string()).unwrap();
    settings["fire.cure_model"] = serde_json::json!("seat:local-one:qwen4-35b-a3b");
    settings["fire.land_classes"] = serde_json::json!({"add": ["t"], "drop": []});
    write(&settings);
    bones.ask(fleetd_actuators::resident::LAND_RED_SUB).unwrap();

    let home = fleetd_actuators::fire::FireHome::open(global.join("fire")).unwrap();
    let id = fleetd_actuators::resident::land_red_trajectory_id("main: live suite a::b", &red);
    let end = crate::testwait::until("the cure's own end", || {
        let events = home.log_ledger(&id).verify_and_read().unwrap_or_default();
        events.into_iter().find(|e| e.kind == "cure_no" || e.kind == "cure_unready")
    });
    bones.stop();
    let why = end.payload["why"].as_str().unwrap_or_default();
    assert!(end.kind == "cure_no" && why.contains(&format!("the tip {red} is not in")), "{}: {why}", end.kind);
    assert_eq!(end.payload["open"], serde_json::json!(["t"]), "the class a person opened is open to the loop");
    let _ = std::fs::remove_dir_all(&root);
}

/// The bound tick over a real estate: a Grok seat whose page rounds its weekly wait to two days, and the pane host's
/// usage record naming that pool's reset hours earlier.
#[test]
fn the_wall_door_rests_a_seat_until_its_own_pools_metered_reset() {
    let (base, root) = temp_global("g5walldoor-meter");
    let put = |rel: &str, doc: serde_json::Value| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, doc.to_string()).unwrap();
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64().floor();
    let reset = now + 30_000.0;
    put("seats/walled-seat.json", serde_json::json!({"v": 2, "seat": "walled-seat", "harness": "vendor-cli", "cli": "grok", "worktree": "/w", "session": "s-1"}));
    put(".state/reflex-state/s-1/counters.json", serde_json::json!({"call-edges": 2, "turn-ended-at": now - 900.0, "turn-ended-error": "rate_limit",
        "turn-ended-prompt": "p-1", "turn-ended-text": "API Error: 429 You hit your weekly limit. Resets in 2 days"}));
    put(".state/longtail-usage.json", serde_json::json!({"v": 1, "at": now - 60.0, "accounts": {}, "why": null, "families": {
        "grok": {"provider": "grok", "status": "ok", "error": null, "updated_at": now - 60.0, "retry_at": null, "buckets": [],
                 "windows": [{"label": "7d", "used_pct": 100.0, "window_min": 10080, "reset_at": reset}]}}}));
    let chat = root.join("chat");
    let bones = fleetd_bones::Bones::start(&root).unwrap();
    let seats = std::sync::Arc::new(super::seats_duty(&root, &root, &chat));
    let setting = crate::residentpasses::Setting::from_duty(std::sync::Arc::new(fleetd_store::SettingsDuty::new(&root)));
    super::mount_wall_door(&bones, &seats, std::sync::Arc::new(|| Ok(Default::default())), &root, &setting, &chat, &root).unwrap();
    bones.ask("timer:kernel:tick:wall-door").unwrap();
    crate::testwait::until("wall-door tick", || bones.job("timer:kernel:tick:wall-door").is_some_and(|j| j.runs >= 1));
    bones.stop();
    let rest = fleetd_seats::wake::read::rest_record(&root, "walled-seat");
    let fleetd_seats::wake::Reader::Read(rest) = rest else { panic!("the wall door rested it: {rest:?}") };
    assert_eq!(rest.until, Some(reset + 60.0), "the meter's reset and the wall's grace, not the page's two days: {}", rest.because);
    let _ = std::fs::remove_dir_all(&base);
}

/// One claude seat over a real process: its pane a headless one, its turn ended by an API error that dates a wall
/// `wall_s` ahead, and the wall door mounted as the live front mounts it. HOME is the fixture's.
struct WalledSeat {
    base: std::path::PathBuf,
    root: std::path::PathBuf,
    bones: fleetd_bones::Bones,
    child: std::sync::Arc<std::sync::Mutex<std::process::Child>>,
}

const WALLED_SID: &str = "7d0f3a52-1111-4222-8333-94a5b6c7d8e9";

impl Drop for WalledSeat {
    fn drop(&mut self) {
        self.bones.stop();
        let mut child = self.child.lock().unwrap();
        let _ = std::process::Command::new("kill").args(["-9", "--", &format!("-{}", child.id())]).status();
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

impl WalledSeat {
    fn now() -> f64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() }
    fn stamp(at: f64) -> String { fleetd_infra::time::epoch_ts_f64(at) }

    fn put(&self, rel: &str, doc: serde_json::Value) {
        let path = self.root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, doc.to_string()).unwrap();
    }

    fn hooks(&self, doc: serde_json::Value) { self.put(&format!(".state/reflex-state/{WALLED_SID}/counters.json"), doc); }

    /// `runs`: the shell line its process is. `calls`: transcript records after its first reply.
    fn new(tag: &str, runs: &str, calls: &[serde_json::Value]) -> WalledSeat {
        Self::with_seats(tag, runs, calls, live_duty)
    }

    fn with_lanes(
        tag: &str,
        runs: &str,
        calls: &[serde_json::Value],
        seats: &'static (dyn Fn(&std::path::Path) -> fleetd_seats::SeatsDuty + Sync),
    ) -> WalledSeat {
        Self::with_seats(tag, runs, calls, move |root, child, pid, start| {
            seats(root).with_runtime("/proc".into(), live_census(child, pid, start), std::sync::Arc::new(|| Ok(Vec::new())))
        })
    }

    fn with_seats(
        tag: &str,
        runs: &str,
        calls: &[serde_json::Value],
        duty: impl Fn(&std::path::Path, std::sync::Arc<std::sync::Mutex<std::process::Child>>, u32, u64) -> fleetd_seats::SeatsDuty + 'static,
    ) -> WalledSeat {
        use std::os::unix::process::CommandExt;
        let (base, root) = temp_global(&format!("g5wallstop-{tag}"));
        let child = std::process::Command::new("bash").args(["-c", runs]).process_group(0)
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
        let pid = child.id();
        let start = u64::try_from(fleetd_infra::proc::process_starttime(pid).unwrap()).unwrap();
        let child = std::sync::Arc::new(std::sync::Mutex::new(child));
        let seat = WalledSeat { base, bones: fleetd_bones::Bones::start(&root).unwrap(), root: root.clone(), child: std::sync::Arc::clone(&child) };
        let home = root.join("home");
        std::fs::create_dir_all(root.join("tree")).unwrap();
        seat.put("settings.json", serde_json::json!({"seats.pane_host": "headless", "seats.integrator_seat": "operator",
            "seats.relaunch_now_settle_s": 0, "seats.presence_settle_s": 0.1}));
        seat.put("seats/walled-seat.json", serde_json::json!({"v": 2, "seat": "walled-seat", "harness": "claude-native", "worktree": root.join("tree"),
            "session": WALLED_SID, "session_pid": pid, "config_home": home, "pane_host": "headless", "handle": "pane_1"}));
        std::fs::create_dir_all(root.join("panes")).unwrap();
        std::fs::write(root.join("panes/pane_1.log"), "idle\n").unwrap();
        seat.put("panes/pane_1.json", serde_json::json!({"handle": "pane_1", "pid": pid, "start": start, "cwd": root.join("tree"), "log": root.join("panes/pane_1.log")}));
        // Its last reply comes before the wall [`Self::due`] dates: one after it would be the served turn that ends the wall.
        let then = Self::now() - 7200.0;
        let mut lines = vec![
            serde_json::json!({"type": "user", "uuid": "u1", "sessionId": WALLED_SID, "timestamp": Self::stamp(then), "message": {"role": "user", "content": "go on"}}),
            serde_json::json!({"type": "assistant", "uuid": "a1", "parentUuid": "u1", "sessionId": WALLED_SID, "timestamp": Self::stamp(then + 1.0), "message": {"role": "assistant", "content": [{"type": "text", "text": "on it"}]}}),
        ];
        lines.extend(calls.iter().cloned());
        let project = home.join("projects/-tree");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join(format!("{WALLED_SID}.jsonl")), lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        let chat = root.join("chat");
        let mut duty = duty(&root, std::sync::Arc::clone(&child), pid, start);
        duty.timings.relaunch_now_exit_s = Some(8.0);
        duty.timings.relaunch_now_look_s = Some(0.1);
        duty.timings.relaunch_draft_wait_s = Some(0.5);
        duty.timings.wall_continue_retry_s = Some(0);
        duty.timings.wall_cover_after_s = Some(0.0);
        let setting = crate::residentpasses::Setting::from_duty(std::sync::Arc::new(fleetd_store::SettingsDuty::new(&root)));
        super::mount_wall_door(&seat.bones, &std::sync::Arc::new(duty), std::sync::Arc::new(|| Ok(Default::default())), &root, &setting, &chat, &root).unwrap();
        seat
    }

    fn wall(&self) {
        self.hooks(serde_json::json!({"call-edges": 2, "turn-ended-at": Self::now() - 60.0, "turn-ended-error": "rate_limit", "turn-ended-prompt": "p-1",
            "turn-ended-text": "API Error: 429 You hit your weekly limit. Resets in 2 days"}));
    }
}

/// The fixture seat's live process, read from `/proc` as the live front's is.
fn live_census(
    child: std::sync::Arc<std::sync::Mutex<std::process::Child>>,
    pid: u32,
    start: u64,
) -> std::sync::Arc<dyn Fn(&std::path::Path) -> fleetd_seats::census::Census + Send + Sync> {
    std::sync::Arc::new(move |_| {
        let mut census = fleetd_seats::census::Census::default();
        if child.lock().unwrap().try_wait().unwrap().is_none() {
            census.by_seat.insert("walled-seat".into(), vec![pid as i32]);
            census.rows.push(fleetd_seats::census::Row {
                pid: pid as i32, ppid: 1, starttime: start, comm: "claude".into(), kind: fleetd_seats::census::Kind::Anthropic, cli: "claude", seat: Some("walled-seat".into()),
                home: None, attribution: "env", session: Some(WALLED_SID.into()), session_via: Some("harness"), family_env: None, session_shared: false,
                harness_pid: None, cwd: None, pane: Some("pane_1".into()), leader: None, parent_pid: None, headless: false, child: false,
            });
        }
        census
    })
}

/// The fixture seat's own duty: its live process read from `/proc`, as the live front's is.
fn live_duty(
    root: &std::path::Path,
    child: std::sync::Arc<std::sync::Mutex<std::process::Child>>,
    pid: u32,
    start: u64,
) -> fleetd_seats::SeatsDuty {
    super::seats_duty(root, root, &root.join("chat"))
        .with_runtime("/proc".into(), live_census(child, pid, start), std::sync::Arc::new(|| Ok(Vec::new())))
}

impl WalledSeat {

    /// One run of the mounted door's tick.
    fn look(&self) {
        const TICK: &str = "timer:kernel:tick:wall-door";
        let runs = self.bones.job(TICK).map_or(0, |j| j.runs);
        self.bones.ask(TICK).unwrap();
        Self::until(|| self.bones.job(TICK).is_some_and(|j| j.runs > runs));
        assert!(self.bones.job(TICK).is_some_and(|j| j.runs > runs), "the wall door's tick did not run");
    }

    /// Waits for `seen`, at most 40 s; the caller asserts what it waited for.
    fn until(seen: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(40);
        while !seen() && std::time::Instant::now() < deadline { std::thread::park_timeout(std::time::Duration::from_millis(10)); }
    }

    fn runs(&self) -> bool { self.child.lock().unwrap().try_wait().unwrap().is_none() }
    fn entry(&self) -> serde_json::Value {
        let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(self.root.join(".state/wall-door.json")).unwrap()).unwrap();
        doc["walled-seat"].clone()
    }

    /// The door's own rest over a wall that ended a minute ago, its turn still owed.
    fn due(&self) {
        let (at, until) = ((Self::now() - 7000.0).floor(), (Self::now() - 60.0).floor());
        let rest = fleetd_seats::wake::rest::mark(&self.root, "walled-seat", "walled", fleetd_seats::walldoor::BY, "derived", Some(until), at).unwrap();
        self.put(".state/wall-door.json", serde_json::json!({"walled-seat": {"until": until, "since": at - 60.0, "rest_at": rest.at, "resume_at": until,
            "resumed": null, "released": null, "stopped": false, "rerouted": [], "source": "its error"}}));
    }

    /// The lanes a seat's own session carries: one subagent brief naming `branch`, on disk where the memo says.
    fn lanes(&self, branch: &str) {
        let sess = self.root.join("home/projects/-tree/sess");
        std::fs::create_dir_all(sess.join("subagents")).unwrap();
        std::fs::write(
            sess.join("subagents/agent-walllane.jsonl"),
            format!("{}\n", serde_json::json!({"type": "user", "timestamp": WalledSeat::stamp(Self::now() - 600.0),
                "message": {"role": "user", "content": format!("Work on lane {branch} and land it.")}})),
        )
        .unwrap();
        self.put(
            ".state/stopguard-slots-walled-seat.json",
            serde_json::json!({"v": 1, "seat": "walled-seat", "at": Self::now(),
                "subagents": {"transcript_path": sess.join("../sess.jsonl").to_string_lossy(), "session_id": "sess"}}),
        );
    }
}

#[test]
fn a_walled_seat_is_stopped_so_its_own_timer_runs_no_further_turn() {
    // The process is its timer: each beat is a turn it would run into the wall.
    let beats = std::env::temp_dir().join(format!("g5wallstop-beats-{}", std::process::id()));
    let _ = std::fs::remove_file(&beats);
    let e = WalledSeat::new("timer", &format!("while :; do echo turn >> {}; sleep 0.1; done", beats.display()), &[]);
    let ran = || std::fs::read_to_string(&beats).unwrap_or_default().lines().count();
    WalledSeat::until(|| ran() > 0);
    assert!(ran() > 0, "control: its timer runs turns");
    // The page that seat read, its reset a bare Shanghai clock three days ahead.
    let mut seat: serde_json::Value = serde_json::from_slice(&std::fs::read(e.root.join("seats/walled-seat.json")).unwrap()).unwrap();
    seat["provider"] = serde_json::json!("zai");
    e.put("seats/walled-seat.json", seat);
    let three_days = 259_200.0;
    let reset = (WalledSeat::now() + three_days).floor();
    let clock = WalledSeat::stamp(reset + 8.0 * 3600.0).replace('T', " ").replace('Z', "");
    e.hooks(serde_json::json!({"call-edges": 2, "turn-ended-at": WalledSeat::now() - 60.0, "turn-ended-error": "rate_limit", "turn-ended-prompt": "p-1",
        "turn-ended-text": format!("API Error: Request rejected (429) · [1310][Weekly/Monthly Limit Exhausted. Your limit will reset at {clock}][20261219043656538dbc16815e4f7c]")}));
    e.look();
    assert_eq!(e.entry()["resume_at"], serde_json::json!(reset + 60.0), "the page's own date: {}", e.entry());
    assert!(!e.runs(), "a walled seat's process is stopped, and its timer with it: {}", e.entry());
    let _ = std::fs::remove_file(&beats);
    assert_eq!(e.entry()["stopped"], serde_json::json!(true), "{}", e.entry());
}

// danger: reached-people: without this test a walled seat's lanes read as empty, so its in-flight work is never offered to anyone.
#[test]
fn a_walled_seat_has_its_lanes_read_and_posted_for_reroute() {
    let cell: &'static std::sync::OnceLock<fleetd_planner::RunningReader> = Box::leak(Box::new(std::sync::OnceLock::new()));
    let _ = cell.set(std::sync::Arc::new(|_: &serde_json::Value, _: f64| Ok(Default::default())));
    let bound: &'static (dyn Fn(&std::path::Path) -> fleetd_seats::SeatsDuty + Sync) = Box::leak(Box::new(move |root: &std::path::Path| {
        let root = root.to_path_buf();
        super::seats_duty(&root, &root, &root.join("chat"))
            .with_lane_rows(std::sync::Arc::new(move |seat: &str| super::wall_seat_lane_rows(&root, cell, seat)))
    }));
    let e = WalledSeat::with_lanes("walllanes", "exec sleep 600", &[], bound);
    e.lanes("lane/wall-lane-cure-1225");
    e.wall();
    e.look();
    let rerouted = e.entry()["rerouted"].clone();
    assert!(rerouted.as_array().is_some_and(|rows| rows.iter().any(|r| r.as_str().is_some_and(|s| s.contains("lane/wall-lane-cure-1225")))),
        "its lane was read and posted for reroute: {rerouted} (why: {}) entry: {}", e.entry()["lanes_why"], e.entry());
    assert!(e.entry()["lanes_why"].is_null(), "a read ledger names no reason it did not read: {}", e.entry());
}

/// A background shell of the seat still runs at the wall: it is named, nothing is killed, and the door stops the seat on
/// a later tick once the shell has ended.
#[test]
fn a_walled_seat_with_a_running_tool_call_is_not_killed_until_the_call_ends() {
    let at = WalledSeat::stamp(WalledSeat::now() - 6000.0);
    let calls = [
        serde_json::json!({"type": "assistant", "uuid": "a2", "parentUuid": "a1", "sessionId": WALLED_SID, "timestamp": at, "message": {"role": "assistant", "content": [
            {"type": "tool_use", "id": "toolu_bg", "name": "Bash", "input": {"command": "sleep 600", "description": "a long build", "run_in_background": true}}]}}),
        serde_json::json!({"type": "user", "uuid": "u2", "parentUuid": "a2", "sessionId": WALLED_SID, "timestamp": at, "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_bg", "content": "ok"}]}, "toolUseResult": {"backgroundTaskId": "bg1"}}),
    ];
    let e = WalledSeat::new("tool", "bash -c 'sleep 600; : /shell-snapshots/snapshot-x' & wait; exec sleep 600", &calls);
    e.wall();
    e.look();
    assert!(e.runs(), "a seat with a running tool call is not killed: {}", e.entry());
    let said = e.entry()["stop"].as_str().unwrap_or("").to_owned();
    assert!(said.contains("not stopped") && said.contains("a long build"), "what holds it is named: {said}");
    let pid = e.child.lock().unwrap().id();
    let kids = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap();
    for kid in kids.split_whitespace() { let _ = std::process::Command::new("kill").args(["-9", kid]).status(); }
    // Bash reaps the call and becomes the plain sleep: it has no child left.
    let children = || std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap_or_default();
    WalledSeat::until(|| children().trim().is_empty());
    assert!(e.runs() && children().trim().is_empty(), "control: the seat outlives its tool call");
    e.look();
    assert!(!e.runs() && e.entry()["stopped"] == serde_json::json!(true), "the next tick stops it: {}", e.entry());
}

/// It is tried again and is done only when the seat's model answers.
#[test]
fn a_resume_is_not_done_until_the_seat_answers() {
    let e = WalledSeat::new("resume", "exec sleep 600", &[]);
    let now = WalledSeat::now();
    // Busy: a turn opened before the wall's end is still open.
    e.hooks(serde_json::json!({"call-edges": 2, "turn-opened-at": now - 90.0, "turn-ended-at": now - 7000.0}));
    e.due();
    e.look();
    assert!(e.entry()["resumed"].is_null(), "a busy pane took no line: {}", e.entry());
    // Refusing: its turn ended, and the pane host takes no typed line.
    e.hooks(serde_json::json!({"call-edges": 2, "turn-opened-at": now - 90.0, "turn-ended-at": now - 80.0}));
    e.look();
    assert!(e.entry()["resumed"].is_null() && e.entry()["released"].is_null(), "a refused line resumed nothing: {}", e.entry());
    assert_eq!(e.entry()["resume_tries"], serde_json::json!(2), "each is one try: {}", e.entry());
    // It answers: its own model turn after the wall's end.
    let transcript = e.root.join(format!("home/projects/-tree/{WALLED_SID}.jsonl"));
    let mut text = std::fs::read_to_string(&transcript).unwrap();
    text.push_str(&format!("{}\n", serde_json::json!({"type": "assistant", "uuid": "a9", "sessionId": WALLED_SID, "timestamp": WalledSeat::stamp(WalledSeat::now()),
        "message": {"role": "assistant", "content": [{"type": "text", "text": "back"}]}})));
    std::fs::write(&transcript, text).unwrap();
    e.look();
    assert!(e.entry()["resumed"].is_number(), "it answered: {}", e.entry());
}

#[test]
fn handed_keep_pids_spares_next_and_live_headless_panes_with_pid_reuse_guard() {
    let root = std::env::temp_dir().join(format!("g5handedkeep{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let state = root.join("state");
    let override_state = root.join("headless-override");
    let global = root.join("_global");
    std::fs::create_dir_all(state.join("panes")).unwrap();
    std::fs::create_dir_all(override_state.join("panes")).unwrap();
    std::fs::create_dir_all(&global).unwrap();
    std::fs::write(
        global.join("settings.json"),
        fleetd_infra::json::encode(&serde_json::json!({
            "seats.headless_state_root": override_state.display().to_string(),
        }))
        .unwrap(),
    )
    .unwrap();
    let me = std::process::id();
    let my_start = fleetd_infra::proc::process_starttime(me).expect("own starttime");
    // Live pane under state_root with matching start time -> kept.
    std::fs::write(
        state.join("panes/pane_live.json"),
        fleetd_infra::json::encode(&serde_json::json!({"handle": "pane_live", "pid": me, "start": my_start}))
            .unwrap(),
    )
    .unwrap();
    // Stale pane with mismatched start time (PID reuse) -> NOT kept.
    std::fs::write(
        state.join("panes/pane_reused.json"),
        fleetd_infra::json::encode(&serde_json::json!({
            "handle": "pane_reused",
            "pid": me,
            "start": my_start + 999,
        }))
        .unwrap(),
    )
    .unwrap();
    // Live pane under override root -> kept (spawn a real sleeper to get a distinct PID).
    let mut kid = std::process::Command::new("sleep").arg("60").spawn().unwrap();
    let kid_pid = kid.id();
    let kid_start = fleetd_infra::proc::process_starttime(kid_pid).expect("kid starttime");
    std::fs::write(
        override_state.join("panes/pane_override.json"),
        fleetd_infra::json::encode(&serde_json::json!({
            "handle": "pane_override",
            "pid": kid_pid,
            "start": kid_start,
        }))
        .unwrap(),
    )
    .unwrap();
    // Dead PID -> NOT kept.
    std::fs::write(
        override_state.join("panes/pane_dead.json"),
        fleetd_infra::json::encode(&serde_json::json!({"handle": "pane_dead", "pid": 999_999_999u64, "start": 1}))
            .unwrap(),
    )
    .unwrap();
    let next = 424242u32;
    let keep = super::handed_keep_pids(next, &state, Some(&global));
    let _ = kid.kill();
    let _ = kid.wait();
    let _ = std::fs::remove_dir_all(&root);
    let mut expected = vec![me, kid_pid, next];
    expected.sort_unstable();
    assert_eq!(keep, expected);
}
