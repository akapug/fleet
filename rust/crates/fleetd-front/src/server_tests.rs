//! A seat record written here goes through `fleetd_seats::record::put_map` — the one writer of
//! `<state_root>/seats/<seat>.json` — never a `fs::write` of that path: `record_teeth`'s
//! `no_second_source_writes_the_seat_record_path` is the guard.
use super::*;

#[test]
fn the_owners_seat_verb_runs_duty_2_as_him_and_gives_up_at_its_setting() {
    struct Nobody;
    impl fleetd_infra::duty::Roster for Nobody {
        fn known(&self, _: &str) -> Option<bool> { None }
    }
    /// Says who asked and what; with a gate, only once the gate has closed.
    struct Seats(Option<Mutex<std::sync::mpsc::Receiver<()>>>);
    impl Duty for Seats {
        fn number(&self) -> u8 { 2 }
        fn ops(&self) -> &[&'static str] { &[] }
        fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
            if let Some(gate) = &self.0 { let _ = gate.lock().unwrap().recv(); }
            let caller = call.caller.unwrap();
            Ok(json!({"rc": 0, "lines": [call.op, call.words().join(" "), caller["name"], caller["capabilities"].to_string()], "notes": []}))
        }
        fn writes(&self, _: &str) -> Option<fleetd_infra::duty::Writes> { None }
    }
    let global = std::env::temp_dir().join(format!("g5-owner-seat-verb-{}", std::process::id()));
    std::fs::create_dir_all(&global).unwrap();
    let ask = |gate| owner_seat_verb(Arc::new(Seats(gate)), Arc::new(Nobody), "the-owner".into(), &global, &global)(&["seat", "resume", "alpha"]);
    assert_eq!(ask(None), Some((0, "cli.run\nseat resume alpha\nthe-owner\n[\"seats.manage\"]".to_owned())));
    let (hold, gate) = std::sync::mpsc::channel();
    let timed = owner_seat_verb_with(
        Arc::new(Seats(Some(Mutex::new(gate)))),
        Arc::new(Nobody),
        "the-owner".into(),
        || Some(Duration::from_millis(20)),
    )(&["seat", "resume", "alpha"]);
    assert_eq!(timed, None, "no answer within the bound is no outcome");
    drop(hold);
    // The real duty behind the same seam: its refusal comes back as one.
    let real = owner_seat_verb(Arc::new(crate::seats_duty(&global, &global, &global.join("chat"))), Arc::new(Nobody), "the-owner".into(), &global, &global);
    let (rc, said) = real(&["seat", "relaunch", "nobody"]).unwrap();
    assert!(rc == 1 && said.contains("unknown seat 'nobody'"), "{rc} {said}");
    std::fs::remove_dir_all(&global).unwrap();
}

#[test]
fn the_trays_open_press_opens_a_pane_on_the_session_in_a_scratch_estate() {
    use std::os::unix::fs::PermissionsExt;
    struct Nobody;
    impl fleetd_infra::duty::Roster for Nobody { fn known(&self, _: &str) -> Option<bool> { None } }
    let root = std::env::temp_dir().join(format!("g5-tray-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let global = root.join("_global");
    let state_root = global.join("fleetd-front");
    let chat = state_root.join("chat");
    let proc_root = root.join("proc");
    let work = root.join("work");
    let home = root.join("home-alt");
    // The seats dir is NOT pre-created here: `SeatsDuty::new`'s readers make it when they need it, and
    // a fixture that writes a record goes through `put_map` (the one writer), which makes it too.
    for d in [chat.clone(), proc_root.clone(), work.join(".git"), home.join("projects/-work")] {
        std::fs::create_dir_all(&d).unwrap();
    }
    let sid = "abcdef12-3456-7890-abcd-ef1234567890";
    let transcript = home.join("projects/-work").join(format!("{sid}.jsonl"));
    std::fs::write(&transcript, "{}\n").unwrap();
    let cv = root.join("cv-fake");
    let cv_row = json!([{"id": sid, "harness": "claude", "cwd": work.to_string_lossy(), "title": "t", "path": transcript.to_string_lossy()}]).to_string();
    let cv_body = format!("#!/bin/sh\nprintf '%s' '{}'\n", cv_row);
    std::fs::write(&cv, cv_body).unwrap();
    std::fs::set_permissions(&cv, std::fs::Permissions::from_mode(0o755)).unwrap();
    let log = root.join("orca-calls.log");
    let orca = root.join("orca-fake");
    let created = json!({"result": {"terminal": {"handle": "term-77"}}}).to_string();
    let listed = json!({"result": {"terminals": [{"handle": "term-77", "title": "x", "connected": true, "orphaned": false}], "visualLayouts": []}}).to_string();
    let ok = json!({"ok": true}).to_string();
    let orca_body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\ncase \"$*\" in\n  *\"terminal create\"*) printf '%s' '{created}' ;;\n  *\"terminal list\"*) printf '%s' '{listed}' ;;\n  *) printf '%s' '{ok}' ;;\nesac\n",
        log = log.display(),
    );
    std::fs::write(&orca, orca_body).unwrap();
    std::fs::set_permissions(&orca, std::fs::Permissions::from_mode(0o755)).unwrap();
    let settings = json!({
        "sessions.cv_exe": cv.to_string_lossy(),
        "seats.pane_host": "orca", "seats.orca_exe": orca.to_string_lossy(), "seats.host_timeout_s": 5,
        "seats.orca_place_order": ["cwd"], "seats.orca_user_data": root.join("orca-ud").to_string_lossy(),
        "fleetd.request_spawn": false,
    });
    std::fs::write(global.join("settings.json"), serde_json::to_vec(&settings).unwrap()).unwrap();
    let duty = fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(
        proc_root.clone(),
        Arc::new(|_| fleetd_seats::census::Census::default()),
        Arc::new(|| Ok(Vec::new())),
    );
    let verb = owner_seat_verb(Arc::new(duty), Arc::new(Nobody), "the-owner".into(), &global, &state_root);
    let store = DecisionStore::new(global.clone(), chat.clone(), state_root.clone()).with_seat_verb(verb);
    let payload = json!({"session": sid});
    let (st, body) = store.handle_post("/api/owner/launch", payload.as_object().unwrap()).unwrap();
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["ok"], json!(true), "{body}");
    assert!(body["said"].as_str().is_some_and(|s| s.contains("Opened session abcdef12 in a pane.")), "{body}");
    let calls = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(calls.contains("terminal create"), "the press asked the pane host for a pane: {calls}");
    assert!(calls.contains(&format!("--resume {sid}")), "the pane's command resumes the session: {calls}");
    assert!(calls.contains("CLAUDE_CONFIG_DIR="), "the pane's command pins the owning home: {calls}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_owners_ask_forks_the_experts_session_and_its_answer_reads() {
    use std::os::unix::fs::PermissionsExt;
    struct Nobody;
    impl fleetd_infra::duty::Roster for Nobody { fn known(&self, _: &str) -> Option<bool> { None } }
    let root = std::env::temp_dir().join(format!("g5-owner-ask-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (global, home, work) = (root.join("_global"), root.join("claude-home"), root.join("w"));
    let (state_root, proc_root) = (global.join("fleetd-front"), root.join("proc"));
    for d in [state_root.join("chat"), proc_root.clone(), work.clone(), home.join("projects/-w")] { std::fs::create_dir_all(&d).unwrap(); }
    let sid = "a1b2c3d4-0000-4000-8000-000000017742";
    let transcript = home.join("projects/-w").join(format!("{sid}.jsonl"));
    let said = json!({"type": "assistant", "timestamp": "2026-12-18T09:00:00Z", "cwd": work.to_string_lossy(), "sessionId": sid, "message": {"model": "claude-test-1",
        "usage": {"input_tokens": 2, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 100}}});
    std::fs::write(&transcript, format!("{said}\n")).unwrap();
    let claude = root.join("fake-claude");
    std::fs::write(&claude, format!("#!/bin/sh\ncat > '{}'\ncat <<'STREAM'\n{}\nSTREAM\n", root.join("asked").display(),
        json!({"type": "result", "subtype": "success", "is_error": false, "result": "PERSIMMON", "session_id": "f-new"}))).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(global.join("settings.json"), json!({"seats.claude_exe": claude.to_string_lossy(), "fleetd.request_spawn": false}).to_string()).unwrap();
    std::fs::write(global.join("session-experts.json"), json!({sid: {"domain": "ponds", "topic": "ponds", "state": "warm", "harness": "claude", "config_home": home.to_string_lossy()}}).to_string()).unwrap();
    let duty = fleetd_seats::SeatsDuty::new(&global, &state_root, None).with_runtime(proc_root, Arc::new(|_| fleetd_seats::census::Census::default()), Arc::new(|| Ok(Vec::new())));
    let verb = owner_seat_verb(Arc::new(duty), Arc::new(Nobody), "the-owner".into(), &global, &state_root);
    let store = DecisionStore::new(global.clone(), state_root.join("chat"), state_root.clone()).with_seat_verb(Arc::clone(&verb));
    let (st, body) = store.handle_post("/api/owner/experts", json!({"action": "ask", "topic": "ponds", "question": "what word?"}).as_object().unwrap()).unwrap();
    assert_eq!((st, body["ok"].as_bool()), (200, Some(true)), "{body}");
    let id = body["ask_id"].as_str().unwrap().to_owned();
    let (rc, read) = verb(&["expert", "ask", "--status", &id, "--wait", "--json"]).unwrap();
    assert!(rc == 0 && read.contains("\"answer\": \"PERSIMMON\""), "{rc} {read}");
    assert!(std::fs::read_to_string(root.join("asked")).is_ok_and(|q| q.starts_with("what word?")), "the fork was asked his question");
    let _ = std::fs::remove_dir_all(&root);
}

/// A scratch estate for the owner's Resume press: `seat` with a session and `more` on its record, the front's own duty 2,
/// and a pane host that logs what it is asked. -> its root, global dir, state root, that duty and the log.
fn resume_estate(seat: &str, more: &Value) -> (PathBuf, PathBuf, PathBuf, Arc<dyn Duty>, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("g5-resume-{seat}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let global = root.join("_global");
    let state_root = global.join("fleetd-front");
    let (chat, proc_root, work) = (state_root.join("chat"), root.join("proc"), root.join("work"));
    for d in [global.join("seats"), chat.clone(), proc_root.clone(), work.join(".git")] { std::fs::create_dir_all(&d).unwrap(); }
    let sid = format!("ses_{seat}0001");
    let (log, orca) = (root.join("orca-calls.log"), root.join("orca-fake"));
    let created = json!({"result": {"terminal": {"handle": "term-78"}}}).to_string();
    let listed = json!({"result": {"terminals": [{"handle": "term-78", "title": "x", "connected": true, "orphaned": false}], "visualLayouts": []}}).to_string();
    let ok = json!({"ok": true}).to_string();
    std::fs::write(&orca, format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$*\" in\n  *\"terminal create\"*) printf '%s' '{created}' ;;\n  *\"terminal list\"*) printf '%s' '{listed}' ;;\n  *) printf '%s' '{ok}' ;;\nesac\n",
        log.display())).unwrap();
    std::fs::set_permissions(&orca, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(global.join("settings.json"), json!({
        "seats.pane_host": "orca", "seats.orca_exe": orca.to_string_lossy(), "seats.host_timeout_s": 120,
        "seats.orca_place_order": ["cwd"], "seats.orca_user_data": root.join("orca-ud").to_string_lossy(),
        "fleetd.request_spawn": false,
    }).to_string()).unwrap();
    let mut record = json!({
        "v": 2, "seat": seat, "harness": "vendor-cli", "cli": "opencode", "family": "opencode", "pane_host": "orca",
        "agent_cmd": format!("cd {} && exec opencode --standalone --auto", work.display()), "model": "m1-free",
        "worktree": work.to_string_lossy(), "session": sid,
    });
    record.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    // Through the one writer of the seat record, `fleetd_seats::record::put_map`: it makes the dir and
    // stamps `v`/`seat`/`updated` itself, so no fixture hand-writes that path (record_teeth's guard).
    let mut record_map = record.as_object_mut().unwrap().clone();
    let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
        .with_global_dir(global.clone());
    fleetd_seats::record::put_map(&register, seat, &mut record_map).unwrap();
    let mut duty = crate::seats_duty(&global, &state_root, &chat).with_runtime(proc_root, Arc::new(|_| fleetd_seats::census::Census::default()), Arc::new(|| Ok(Vec::new())));
    duty.timings.start_confirm_s = Some(0.0);
    (root, global, state_root, Arc::new(duty), log)
}

/// An agent's resume is refused and leaves the rest standing; his press ends the rest and a pane opens on the
/// seat's session.
#[test]
fn the_owners_resume_starts_a_resting_seat_and_an_agents_still_refuses() {
    use fleetd_seats::wake::{read::rest_record, rest, Reader};
    struct Nobody;
    impl fleetd_infra::duty::Roster for Nobody { fn known(&self, _: &str) -> Option<bool> { None } }
    let (root, global, state_root, duty, log) = resume_estate("napper", &json!({}));
    let (chat, sid) = (state_root.join("chat"), "ses_napper0001");
    rest::mark(&global, "napper", "back at noon", "the-owner", "owner", None, std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()).unwrap();
    let opened = || std::fs::read_to_string(&log).unwrap_or_default();
    let request = Map::from_iter([("words".to_owned(), json!(["seat", "resume", "napper"]))]);
    let agent = json!({"principal_id": "lead", "name": "lead", "capabilities": ["seats.manage"]});
    let refused = duty.call(&Call { op: WORDS_OP, request: &request, caller: Some(&agent), roster: &Nobody, deadline: Instant::now() + Duration::from_secs(120) }).unwrap();
    assert!(refused["rc"] == json!(1) && refused.to_string().contains("fleet seat rest napper --end"), "{refused}");
    assert!(!opened().contains("terminal create") && matches!(rest_record(&global, "napper"), Reader::Read(r) if r.ended.is_none()), "an agent's resume ends no rest");
    let verb = owner_seat_verb(duty, Arc::new(Nobody), "the-owner".into(), &global, &state_root);
    let store = DecisionStore::new(global.clone(), chat, state_root.clone()).with_seat_verb(verb);
    let (st, body) = store.handle_post("/api/owner/seat", json!({"seat": "napper", "action": "resume"}).as_object().unwrap()).unwrap();
    assert_eq!((st, body["ok"].as_bool()), (200, Some(true)), "{body} {}", opened());
    assert!(opened().contains("terminal create") && opened().contains(sid), "a pane opened on the seat's session: {}", opened());
    assert!(matches!(rest_record(&global, "napper"), Reader::Read(r) if r.ended.is_some()), "the rest ended: {body}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_owners_resume_opens_an_ended_expert_again_and_an_agents_still_refuses() {
    struct Nobody;
    impl fleetd_infra::duty::Roster for Nobody { fn known(&self, _: &str) -> Option<bool> { None } }
    // Renamed since it was opened, and dropped from the register of experts, so nothing but its own record names it.
    let ended = json!({"topic": "pond", "sid": "ses_ducky0001", "until": 1000.0, "at": 900.0, "by": "lead", "goal": "count the ducks"});
    let (root, global, state_root, duty, log) = resume_estate("ducky", &json!({"expert": ended}));
    let record = || serde_json::from_slice::<Value>(&std::fs::read(state_root.join("seats/ducky.json")).unwrap()).unwrap();
    let opened = || std::fs::read_to_string(&log).unwrap_or_default();
    let request = Map::from_iter([("words".to_owned(), json!(["seat", "resume", "ducky"]))]);
    for name in ["lead", "the-owner"] {
        let agent = json!({"principal_id": name, "name": name, "capabilities": ["seats.manage", "settings.set"]});
        let refused = duty.call(&Call { op: WORDS_OP, request: &request, caller: Some(&agent), roster: &Nobody, deadline: Instant::now() + Duration::from_secs(120) }).unwrap();
        assert!(refused["rc"] == json!(1) && refused.to_string().contains("whose goal's time ended at"), "{name}: {refused}");
    }
    assert!(record()["expert"]["until"] == json!(1000.0) && !opened().contains("terminal create"), "an agent's call opens nothing");
    let verb = owner_seat_verb(duty, Arc::new(Nobody), "the-owner".into(), &global, &state_root);
    let store = DecisionStore::new(global.clone(), state_root.join("chat"), state_root.clone()).with_seat_verb(verb);
    let press = || store.handle_post("/api/owner/seat", json!({"seat": "ducky", "action": "resume"}).as_object().unwrap()).unwrap();
    // A press whose start fails leaves the old end standing, so an agent's call gains nothing by it.
    std::fs::rename(root.join("work"), root.join("away")).unwrap();
    let (st, body) = press();
    assert!(st == 400 && body["error"].as_str().unwrap().contains("the folder it worked in is gone"), "{body}");
    assert_eq!(record()["expert"]["until"], json!(1000.0), "{body}");
    std::fs::rename(root.join("away"), root.join("work")).unwrap();
    let (st, body) = press();
    assert_eq!((st, body["ok"].as_bool()), (200, Some(true)), "{body} {}", opened());
    let said = body["said"].as_str().unwrap();
    assert!(said.contains("ducky is open again until ") && said.contains(['a', 'p']) && !said.contains('Z'), "the page names the new end in his clock: {said}");
    assert!(opened().contains("terminal create") && opened().contains("ses_ducky0001"), "a pane opened on its conversation: {}", opened());
    let (mark, now) = (record()["expert"].clone(), fleetd_infra::time::now_epoch());
    assert!(mark["until"].as_f64().unwrap() > now && mark["at"].as_f64().unwrap() > now - 600.0, "{mark}");
    assert_eq!([&mark["topic"], &mark["goal"], &mark["sid"], &mark["by"]], [&json!("pond"), &json!("count the ducks"), &json!("ses_ducky0001"), &json!("lead")]);
    let read = |path: &Path| serde_json::from_slice::<Value>(&std::fs::read(path).unwrap()).unwrap();
    assert!(read(&global.join("settings.json"))["subagent_cap.by_family"].to_string().contains("ducky=2:valid_until="), "its width is its own again");
    assert_eq!(read(&global.join(fleetd_seats::experts::FILE))["ses_ducky0001"]["awake"], json!("ducky"), "so its new end stops it");
    let _ = std::fs::remove_dir_all(&root);
}

/// danger: revert: The owner's console TAKE OUT press must undo a flagged landing in ANY registered project (where
/// the owner stands in no project team) through the real console route -> real owner_land_verb -> real LandDuty ->
/// real standing engine, while a non-team seat pressing undo must still be refused.
#[test]
fn the_owners_take_out_press_undoes_a_flagged_landing_through_standing_engine_and_refuses_non_team_seat() {
    use fleetd_infra::crypto::{ed25519_public_key, ed25519_sign, hex_encode};
    use std::os::unix::fs::PermissionsExt;
    struct Nobody;
    impl fleetd_infra::duty::Roster for Nobody { fn known(&self, _: &str) -> Option<bool> { None } }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let root = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("g5-owner-takeout-{}-{nanos}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let fleet = root.join("fleet");
    let global = fleet.join("_global");
    let state_root = global.join("fleetd-front");
    let chat = state_root.join("chat");
    let fab_home = fleetd_infra::fabhome::beside(&fleet);
    let (estate, bare_estate, shop, bare_shop, hooks) = (root.join("estate"), root.join("estate.git"), root.join("shop"), root.join("shop.git"), root.join("hooks"));
    for d in [&estate, &bare_estate, &shop, &bare_shop, &hooks, &global, &state_root, &chat, &global.join("land")] {
        std::fs::create_dir_all(d).unwrap();
    }
    let git = |dir: &Path, args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .arg("-C").arg(dir).args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@e")
            .env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@e")
            .output().unwrap();
        assert!(out.status.success(), "git {args:?} in {} failed: {}", dir.display(), String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    for (dir, bare) in [(&estate, &bare_estate), (&shop, &bare_shop)] {
        git(bare, &["init", "-q", "--bare", "-b", "main"]);
        git(dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("app.py"), "one = 1\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", "init"]);
        git(dir, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(dir, &["push", "-q", "origin", "main"]);
        git(dir, &["fetch", "-q", "origin"]);
    }
    std::fs::write(hooks.join("pre-push"), "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(hooks.join("pre-push"), std::fs::Permissions::from_mode(0o755)).unwrap();

    // Register `shop` whose team names ONLY `ann` and `cy` — NEVER `"the-owner"`.
    std::fs::write(global.join("registry.json"), json!({"version": 1, "projects": {"shop": {"path": shop, "kind": "git"}}}).to_string()).unwrap();
    // The seat records go through the one writer, `fleetd_seats::record::put_map`, which makes the dir.
    let records = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
        .with_global_dir(global.clone());
    for (seat, fam) in [("ann", "f"), ("cy", "g"), ("outsider", "g")] {
        let mut map = json!({"seat": seat, "family": fam}).as_object().unwrap().clone();
        fleetd_seats::record::put_map(&records, seat, &mut map).unwrap();
    }
    let team = json!({"v": 1, "by": "t", "ts": 1, "reason": "t", "shares": {}, "members": [
        {"seat": "ann", "family": "f", "role": "builder"},
        {"seat": "cy", "family": "g", "role": "builder"},
    ]});
    std::fs::create_dir_all(fab_home.join("_global")).unwrap();
    let authored_path = if fab_home == fleet { global.join("registry-authored.json") } else { root.join("fab/_global/registry-authored.json") };
    std::fs::create_dir_all(authored_path.parent().unwrap()).unwrap();
    std::fs::write(&authored_path, json!({"version": 1, "projects": {"shop": {"path": shop, "team": team}}}).to_string()).unwrap();

    let seed = [11u8; 32];
    let public = hex_encode(&ed25519_public_key(&seed));
    std::fs::write(state_root.join("machine-keys.json"), json!({"keys": [{"pk_hex": public, "state": "current"}]}).to_string()).unwrap();
    let signs: Arc<fleetd_gates::land::stand::Seal> = Arc::new(move |text| Ok(hex_encode(&ed25519_sign(&seed, text))));

    let row = json!({
        "url": bare_shop, "trunk": "main",
        "secrets": [], "types": [], "test": [], "parts": [],
        "dangers": {"deletes": ["drop*.py"]}, "dangers_mode": "flag",
        "door_core_ms": 1000, "chosen_core_ms": 1000, "guard": hooks
    });
    std::fs::write(global.join("settings.json"), json!({
        "land.next.projects": [format!("shop={row}")],
        "land.next.on": ["shop"],
        "land.red_cap.lead": "ann",
        "land.red_cap.room": "shop-room"
    }).to_string()).unwrap();

    // Write standing engine config for `shop` and run the real standing engine on a thread.
    let mut proj = row.clone();
    proj["name"] = "shop".into();
    proj["live_age_ms"] = 90_000_000.into();
    let mut toy: Value = serde_json::from_str(include_str!("../../fleetd-land/scoreboard.json")).unwrap();
    toy["engine"]["engine"]["look_ms"] = 100.into();
    toy["engine"]["engine"]["again_ms"] = 200.into();
    toy["engine"]["engine"]["out"]["apart_ms"] = 0.into();
    let stand_doc = json!({
        "project": proj,
        "log": fleetd_land::desk::log_of(&fleet, "shop"),
        "fab": "/bin/true",
        "door": toy["engine"]["door"],
        "engine": toy["engine"]["engine"],
        "list_wall_ms": 60_000,
        "tests_a_job": 9,
        "unread": {"repo": shop, "main": "origin/main", "since_ms": 0, "first": [], "last": [], "families": [["ann", "f"], ["cy", "g"]], "wide": 9, "hold_ms": 600_000, "due_ms": 1, "at_once": 50, "fill_ms": 60_000}
    });
    std::fs::write(global.join("land/shop.json"), stand_doc.to_string()).unwrap();
    let fleet_for_engine = fleet.clone();
    let engine = std::thread::spawn(move || {
        let args = vec!["--home".to_owned(), fleet_for_engine.to_string_lossy().into_owned(), "run".to_owned(), "shop".to_owned()];
        fleetd_gates::land::stand::cli(&args)
    });
    struct StopOnDrop(PathBuf, Option<std::thread::JoinHandle<i32>>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            let orders = self.0.join("_global/land/shop.orders");
            let _ = std::fs::create_dir_all(&orders);
            let _ = std::fs::write(orders.join("stop"), "test");
            if let Some(h) = self.1.take() { let _ = h.join(); }
        }
    }
    let _guard = StopOnDrop(fleet.clone(), Some(engine));

    let estate_dir = estate.clone();
    let duty = Arc::new(
        fleetd_gates::land::LandDuty::with_homes(&fleet, authored_path.parent().unwrap().parent().unwrap())
            .with_repo_binding(move |_, _| Ok(Some(estate_dir.clone())))
            .with_seal(signs),
    );
    let land_as = |caller: Value, dir: &Path, words: &[&str]| -> (i64, String) {
        let full: Vec<&str> = std::iter::once("land").chain(words.iter().copied()).collect();
        let req = Map::from_iter([("words".to_owned(), json!(full)), ("cwd".to_owned(), json!(dir))]);
        let ans = duty.call(&Call { op: WORDS_OP, request: &req, caller: Some(&caller), roster: &Nobody, deadline: Instant::now() + Duration::from_secs(60) }).unwrap();
        let txt = ["lines", "notes"].iter().filter_map(|k| ans.get(*k)?.as_array()).flatten().filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
        (ans["rc"].as_i64().unwrap(), txt)
    };
    let put = |lane: &str, file: &str, body: &str| {
        let dir = root.join(lane);
        git(&shop, &["fetch", "-q", "origin"]);
        git(&shop, &["worktree", "add", "-q", "-b", lane, dir.to_str().unwrap(), "origin/main"]);
        std::fs::write(dir.join(file), body).unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", lane]);
        dir
    };
    let ann = json!({"name": "ann", "seat_id": "seat-ann", "project_id": "p", "repo_id": "r"});
    let del_dir = put("drop-old", "drop_old.py", "drop = True\n");
    let (rc, said) = land_as(ann.clone(), &del_dir, &["enter"]);
    assert_eq!(rc, 0, "flagged deletion must land under dangers_mode=flag: {said}");
    let del_sha = git(&bare_shop, &["rev-parse", "main"]);

    let keep_dir = put("keep-other", "keep_other.py", "keep = True\n");
    let (rc, said) = land_as(ann, &keep_dir, &["enter"]);
    assert_eq!(rc, 0, "unrelated change must land: {said}");

    // Negative control 1: a non-team seat (even carrying identity.add) is REFUSED by real LandDuty.
    let bad_seat = json!({"name": "outsider", "seat_id": "seat-outsider", "capabilities": ["land.run", "identity.add"]});
    let (rc, said) = land_as(bad_seat, &shop, &["undo", &del_sha, "not mine"]);
    assert_eq!(rc, 1, "non-team seat must be refused undo: {said}");

    // Negative control 2: a forged unsigned Paper::Hand carrying `owner: true` is REFUSED by the standing engine.
    let orders = global.join("land/shop.orders");
    std::fs::create_dir_all(&orders).unwrap();
    let hand_tmp = orders.join("forged-hand.tmp");
    let hand_path = orders.join("forged-hand.order");
    let hand_said = orders.join("forged-hand.said");
    let hand_json = json!({"undo": {"project": "shop", "name": del_sha, "by": "the-owner", "why": "forged", "owner": true}});
    std::fs::write(&hand_tmp, hand_json.to_string()).unwrap();
    std::fs::rename(&hand_tmp, &hand_path).unwrap();
    crate::testwait::until("engine answers forged hand order", || hand_said.is_file());
    let hand_reply: Value = serde_json::from_str(&std::fs::read_to_string(&hand_said).expect("engine answers forged hand order")).unwrap();
    assert_eq!(hand_reply["done"], json!(false), "unsigned Hand order with owner=true must be refused: {hand_reply}");
    assert!(hand_reply.to_string().contains("does not name the-owner"), "unsigned Hand order with owner=true must hit team check, not parse error: {hand_reply}");

    // Real console route -> real owner_land_verb -> real LandDuty -> real standing engine takes out ONLY del_sha!
    let verb = owner_land_verb(Arc::clone(&duty) as Arc<dyn Duty>, Arc::new(Nobody), "the-owner".into(), &global, &state_root);
    let store = DecisionStore::new(global.clone(), chat, state_root.clone()).with_land_verb(verb);
    let (st, body) = store.handle_post("/api/owner/land/take-out", json!({"project": "shop", "commit": del_sha, "change": "drop-old"}).as_object().unwrap()).unwrap();
    assert_eq!((st, body["ok"].as_bool()), (200, Some(true)), "owner TAKE OUT press must succeed through standing engine: {body}");
    let tree = git(&bare_shop, &["ls-tree", "--name-only", "main"]);
    assert!(!tree.contains("drop_old.py"), "TAKE OUT must remove drop_old.py from main: {tree}");
    assert!(tree.contains("keep_other.py"), "TAKE OUT must keep unrelated keep_other.py on main: {tree}");

    drop(_guard);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn promotion_refuses_an_unreadable_or_invalid_bound_policy() {
    struct Roster;
    impl fleetd_infra::duty::Roster for Roster {
        fn known(&self, _: &str) -> Option<bool> { None }
    }
    let global = std::env::temp_dir().join(format!("g5-promotion-policy-{}", std::process::id()));
    std::fs::create_dir(&global).unwrap();
    let state = global.join("no-store");
    assert!(std::fs::File::create_new(&state).is_ok(), "the fixture never opens an identity store");
    let settings = Arc::new(FleetSettings::new(&global, &state));
    let duty = Arc::new(fleetd_seats::SeatsDuty::new(&global, &state, None).with_fact_settings(settings));
    let registry = register(&Table::ledger(), vec![duty]).unwrap_or_else(|why| panic!("register seat duty: {why}"));
    let route = |request: &Map<String, Value>| registry.route_words(request)
        .unwrap_or_else(|err| panic!("seat words did not route: {}", err.refusal.reason));
    for (words, writes) in [
        (json!(["seat", "role", "seat-a", "seat"]), false),
        (json!(["seat", "role", "seat-a", "seat", "--apply"]), true),
        (json!(["seat", "grant", "seat-a", "seats.manage", "--dry-run"]), false),
        (json!(["seat", "grant", "seat-a", "seats.manage"]), true),
    ] {
        let request = Map::from_iter([("words".to_owned(), words)]);
        let served = route(&request);
        assert_eq!(served.duty.number(), 2, "{request:?}");
        assert_eq!(served.writes(&request), writes, "{request:?}");
    }
    assert_eq!(registry.ops["identity.grant"].duty.number(), 2);
    let request = Map::from_iter([("words".to_owned(), json!(["seat", "role", "seat-a", "seat"]))]);
    let caller = json!({"principal_id": "fixture-principal", "project_id": "fixture-project", "session_id": "fixture-session"});
    let call = || route(&request).duty.call(&Call {
        op: WORDS_OP,
        request: &request,
        caller: Some(&caller),
        roster: &Roster,
        deadline: Instant::now() + Duration::from_secs(1),
    });
    let path = global.join("settings.json");
    let set = |bytes: &[u8]| {
        fleetd_infra::fs::replace_atomic(&path, bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).unwrap();
    };
    let default = call().unwrap();
    set(br#"{"seats.promote_by": "seats.manage"}"#);
    let override_ok = call().unwrap();
    set(b"{");
    let unreadable = call().unwrap_err();
    let refused = [br#"{"seats.promote_by": 42}"#.as_slice(), br#"{"seats.promote_by": "not.a.capability"}"#].map(|bytes| {
        set(bytes);
        call().unwrap()
    });
    std::fs::remove_dir_all(global).unwrap();
    for control in [default, override_ok] {
        assert_eq!(control["notes"][0], "fleet seat role: the identity store would not open", "{control}");
    }
    assert_eq!(unreadable.reason, "AUTH_DENIED", "a broken file is refused by the outer capability policy");
    for got in refused {
        assert_eq!(got["rc"], 1, "{got}");
        assert_eq!(got["notes"][0], "fleet seat role: seats.promote_by does not name a capability; nothing was granted", "{got}");
    }
}

/// The door names a switch's keeper by the session its `cli.run` carries; the lead's session, a call naming none, and
/// every other op keep the seat's name.
#[test]
fn the_door_names_a_switchs_old_session_the_keeper() {
    let global = std::env::temp_dir().join(format!("g5-door-keeper-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&global);
    std::fs::create_dir_all(global.join(".state/recuts")).unwrap();
    std::fs::write(global.join(".state/recuts/me.json"),
                   json!({"seat": "me", "keeper_session": "old", "lead_session": "new", "ended": null}).to_string()).unwrap();
    let state_root = global.join(listen::DEFAULT_ROOT_DIR);
    let named = |op: &str, session: Option<&str>| {
        let mut row = json!({"principal_id": "p", "name": "me"});
        keeper_at_door(&mut row, op, session, &state_root);
        row["name"].as_str().unwrap().to_owned()
    };
    assert_eq!(named(WORDS_OP, Some("old")), "me.keeper");
    assert_eq!(named(WORDS_OP, Some("new")), "me");
    assert_eq!(named(WORDS_OP, None), "me");
    assert_eq!(named("chat.wait", Some("old")), "me");
    let _ = std::fs::remove_dir_all(&global);
}

/// They read them beside the native ones, whose records come whole; a routed copy older than the native close stays
/// out, and a routed union that does not read is UNKNOWN, never a shorter list.
#[test]
fn the_console_reads_the_routed_rows_beside_the_native_ones() {
    let root = std::env::temp_dir().join(format!("g5-console-routed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (global, fab) = (root.join("global"), root.join("fab/_global"));
    std::fs::create_dir_all(&global).unwrap();
    std::fs::create_dir_all(&fab).unwrap();
    std::fs::write(global.join("settings.json"), json!({"tasks.fab_home": root.join("fab").to_str().unwrap()}).to_string()).unwrap();
    let lines = |rows: &[Value]| rows.iter().map(|r| format!("{r}\n")).collect::<String>();
    let native = json!({"id": "task/1", "kind": "task", "state": "late", "owner": "a", "created": 1.0});
    std::fs::write(global.join("follow.jsonl"), lines(&[native.clone(), json!({"id": "task/2", "kind": "task", "state": "done", "created": 2.0, "closed": {"at": 9.0}})])).unwrap();
    std::fs::write(fab.join("tasks.jsonl"), lines(&[
        json!({"id": "proj/71", "status": "in_progress", "owner": "b", "priority": "P0", "title": "routed urgent"}),
        json!({"id": "proj/72", "status": "closed", "owner": "b", "title": "routed closed"}),
        json!({"id": "task/1", "status": "open", "owner": "a", "title": "the native row's old copy"}),
        json!({"id": "task/2", "status": "open", "owner": "b", "title": "closed since in the native record", "last_updated": 3.0}),
    ])).unwrap();
    let duty: Arc<dyn Duty> = Arc::new(fleetd_tasks::Tasks::open(&global));
    let readers = [console_tasks(Some(Arc::clone(&duty))), console_follow_rows(Some(Arc::clone(&duty)))];
    let open = console_task_health(Some(duty))().unwrap().all;
    assert!(fleetd_tasks::health::line("all", &open).starts_with("all: open 2 ("), "the weather gauge counts the rows the pages count: {open:?}");
    for read in &readers {
        let rows = read().unwrap();
        assert_eq!(rows.iter().map(|r| r["id"].as_str().unwrap()).collect::<Vec<_>>(), ["task/1", "proj/71"]);
        assert_eq!(rows[0], native, "a native row is its own record, whole");
    }
    std::fs::write(fab.join("ledger-routes.json"), "not json").unwrap();
    for read in &readers { assert!(read().is_err(), "an unread union is no short list"); }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_picture_is_told_who_ended_a_task_and_when() {
    let root = std::env::temp_dir().join(format!("g5-console-lately-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let now = fleetd_infra::time::now_epoch().floor();
    let row = |id: &str, state: &str, at: f64, closed: Value| json!({"id": id, "kind": "task", "state": state, "owner": "a", "title": id, "created": 1.0, "at": at, "closed": closed});
    let rows = [
        row("task/1", "active", now, Value::Null), row("task/2", "done", now - 60.0, json!({"at": now - 60.0, "by": "b", "why": "seen"})),
        row("task/3", "abandoned", now - 20.0, json!({"at": now - 30.0, "by": "c"})), row("task/4", "done", now, json!({"at": now - 90_000.0, "by": "b"})),
    ];
    std::fs::write(root.join("follow.jsonl"), rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
    let read = console_tasks_lately(Some(Arc::new(fleetd_tasks::Tasks::open(&root)) as Arc<dyn Duty>))().unwrap();
    let mut said: Vec<_> = read.iter().map(|r| (r["id"].as_str().unwrap(), r["closed"]["at"].as_f64(), r["closed"]["by"].as_str())).collect();
    said.sort_by_key(|row| row.0);
    assert_eq!(said, [("task/1", None, None), ("task/2", Some(now - 60.0), Some("b")), ("task/3", Some(now - 30.0), Some("c"))]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_console_reads_the_composed_duty_8_and_folds_no_record_of_its_own() {
    let root = std::env::temp_dir().join(format!("g5-console-tasks-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    {
        let bounds = fleetd_tasks::settings::Settings::from_values(&Map::new()).unwrap().ledger;
        let mut ledger = fleetd_tasks::ledger::Ledger::open(root.join("follow.jsonl"), bounds).unwrap();
        let _held = ledger.lock().unwrap();
        for (id, state) in [("task/1", "open"), ("task/2", "done")] {
            let row = json!({"id": id, "kind": "task", "state": state, "created": 1.0});
            ledger.append(row.as_object().unwrap()).unwrap();
        }
    }
    let tasks = Arc::new(fleetd_tasks::Tasks::open(&root));
    let held = Arc::strong_count(&tasks);
    let read = console_tasks(Some(Arc::clone(&tasks) as Arc<dyn Duty>));
    assert_eq!(Arc::strong_count(&tasks), held + 1, "the console holds the composed duty 8 itself");
    let rows = read().expect("duty 8's record reads");
    assert_eq!(rows, tasks.open_rows().unwrap(), "the open rows of the one record");
    assert_eq!(rows.iter().map(|r| r["id"].as_str().unwrap()).collect::<Vec<_>>(), ["task/1"]);
    let unbound = console_tasks(None);
    assert_eq!(unbound().unwrap_err(), "duty 8 is not composed on this front");
    let other = console_tasks(Some(Arc::new(Stuck::default()) as Arc<dyn Duty>));
    assert_eq!(other().unwrap_err(), "duty 8 is not composed on this front");
    let health = console_task_health(Some(Arc::clone(&tasks) as Arc<dyn Duty>));
    let snap = health().expect("duty 8's task health reads");
    assert_eq!(snap, tasks.health_snapshot().unwrap());
    assert!(fleetd_tasks::health::line("all projects", &snap.all).starts_with("all projects: open 1 ("));
    assert_eq!(console_task_health(None)().unwrap_err(), "duty 8 is not composed on this front");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_recorded_verb_is_a_ledger_verb_never_free_text() {
    let land = Arc::new(fleetd_gates::land::LandDuty::new(&std::env::temp_dir()));
    let registry = register(&Table::ledger(), vec![land]).unwrap();
    let metadata = |words| {
        let mut note = CallNote::default();
        note.route_words(&registry, &Map::from_iter([("words".into(), words)]))
            .unwrap_or_else(|e| panic!("{}", e.refusal.reason));
        (note.verb, note.io_op)
    };
    assert_eq!(metadata(json!(["landmeter", "--json"])), (Some("land".into()), Some("cli.run:land meter".into())));
    assert_eq!(metadata(json!(["not-a-ledger-verb-7f3a", "x"])), (None, None));
}

#[test]
fn attempts_are_bounded_to_spec() {
    assert!(valid_attempt(&"a".repeat(16)));
    assert!(!valid_attempt(&"a".repeat(15)));
    assert!(!valid_attempt(&"A".repeat(32)));
    assert!(valid_hook_attempt("call_1-A"));
    assert!(!valid_hook_attempt("a:b"));
    assert!(!valid_hook_attempt(""));
}

#[test]
fn a_failed_hello_reply_is_unanswered_not_silent() {
    use fleetd_console::FrontHealth;

    let root = std::env::temp_dir().join(format!("g5hello-drop{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(&root)
        .unwrap();
    let root = std::fs::canonicalize(root).unwrap();
    let front = start(&root, &root, Vec::new()).unwrap();
    let (mut server, client) = UnixStream::pair().unwrap();
    drop(client);
    assert!(!front.send_hello(&mut server, &json!({"ok": true})));
    let snapshot = front.meter().snapshot();
    assert_eq!(snapshot.silent_dials, 0);
    assert_eq!(snapshot.unanswered_calls, 1);
    assert_eq!(snapshot.unanswered[0].what, "hello");
    assert!(front.stop_within(std::time::Duration::from_secs(60)), "the stop finishes inside its budget");
    std::fs::remove_dir_all(root).unwrap();
}

/// A stop the test releases only after the front has returned its verdict.
#[derive(Default)]
struct Stuck {
    sealed: OnceLock<(Instant, Instant)>,
    entered: Signal,
    release: Signal,
    exited: Signal,
}

impl Duty for Stuck {
    fn closing(&self, deadline: Instant) {
        self.sealed.set((Instant::now(), deadline)).unwrap();
    }
    fn number(&self) -> u8 {
        9
    }
    fn ops(&self) -> &[&'static str] {
        &[]
    }
    fn call(&self, _call: &Call<'_>) -> Result<Value, Refusal> {
        Err(Refusal::new("unsupported_operation"))
    }
    fn writes(&self, _op: &str) -> Option<fleetd_infra::duty::Writes> {
        None
    }
    fn stop(&self) {
        signal_set(&self.entered);
        let _ = signal_wait(&self.release, Duration::from_secs(30));
        signal_set(&self.exited);
    }
}

#[test]
fn a_stop_past_its_budget_is_left_to_the_exit() {
    let root = std::env::temp_dir().join(format!("g5budget{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(&root)
        .unwrap();
    let root = std::fs::canonicalize(root).unwrap();
    let stuck = Arc::new(Stuck::default());
    let front = start(&root, &root, vec![stuck.clone()]).unwrap();
    let budget = Duration::from_millis(300);
    let began = Instant::now();
    assert!(
        !front.stop_within(budget),
        "a duty that does not stop holds no exit past the budget"
    );
    let returned = Instant::now();
    assert!(signal_wait(&stuck.entered, Duration::from_secs(5)), "stop callback never ran");
    assert!(!signal_wait(&stuck.exited, Duration::ZERO), "front waited for the stuck stop to finish");
    signal_set(&stuck.release);
    assert!(signal_wait(&stuck.exited, Duration::from_secs(5)), "stop did not finish on release");
    let &(sealed, deadline) = stuck.sealed.get().expect("seal before a stuck stop callback");
    assert!(returned >= deadline, "front gave up before its own stop deadline");
    assert!((began + budget..=sealed + budget).contains(&deadline));
    assert!(front.closing() && !front.socket.exists());
    std::fs::remove_dir_all(&root).unwrap();
}

// danger: lost-data: the old process can exit before its one-second journal clock fires.
#[cfg(target_os = "linux")]
#[test]
fn handed_stop_drains_the_last_ordinary_journal_without_stopping_duties() {
    let root = std::env::temp_dir().join(format!("g5handjournal{}", std::process::id()));
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(&root).unwrap();
    let root = std::fs::canonicalize(root).unwrap();
    let stuck = Arc::new(Stuck::default());
    signal_set(&stuck.release);
    let front = start(&root, &root, vec![stuck.clone()]).unwrap();
    let store = fleetd_chat::ChatStore::new(root.join("chat"), &root);
    // At the active-call drain boundary, model the last admitted writer. Only the dirty
    // batch retains the journal file after machine_row returns, including during sync.
    front.stop_as(true, |_| {
        fleetd_chat::post::machine_row(&store, "ops", "upstream-watch", "last ordinary row", None, None).unwrap();
    });
    let journal = store.journal_dir();
    assert!(std::fs::read_dir(&journal).unwrap().next().is_some());
    let held = std::fs::read_dir("/proc/self/fd").unwrap().flatten()
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .any(|path| path.parent() == Some(journal.as_path()));
    assert!(!held, "handed stop left an ordinary journal queued for the old process");
    assert!(!signal_wait(&stuck.entered, Duration::ZERO));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_stop_drains_and_unlinks_its_own_socket() {
    let root = std::env::temp_dir().join(format!("g5stop{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(&root)
        .unwrap();
    let root = std::fs::canonicalize(root).unwrap();
    let front = start(&root, &root, Vec::new()).unwrap();
    let serving = {
        let front = Arc::clone(&front);
        std::thread::spawn(move || front.serve())
    };
    assert!(front.socket.exists());
    assert!(front.stop_within(std::time::Duration::from_secs(60)), "the stop finishes inside its budget");
    serving.join().unwrap().unwrap();
    assert!(
        !front.socket.exists(),
        "the front's own socket goes with it"
    );
    let phase = std::fs::read_to_string(root.join(crate::phase::PHASE_FILE)).unwrap();
    assert!(phase.contains("stopping"), "{phase}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn tailnet_name_is_the_bound_machine_only() {
    let bind: IpAddr = "100.64.0.0".parse().unwrap();
    let suffix = TAILNET_NAME_SUFFIX;
    let mut status = json!({
        "Self": {"TailscaleIPs": [bind], "DNSName": format!("Box.Example{suffix}.")},
        "Peer": {"other": {"TailscaleIPs": [bind], "DNSName": format!("peer.example{suffix}.")}}
    });
    assert_eq!(tailnet_name_from_status(&status, bind), Some(format!("box.example{suffix}")));
    status["Self"]["TailscaleIPs"] = json!(["192.0.2.1"]);
    assert_eq!(tailnet_name_from_status(&status, bind), None, "a peer cannot supply the name");
    status["Self"]["TailscaleIPs"] = json!([bind]);
    for bad in ["", "other.localhost", "not-a-name/", "name.example.invalid"] {
        status["Self"]["DNSName"] = json!(bad);
        assert_eq!(tailnet_name_from_status(&status, bind), None);
    }
    status["Self"] = Value::Null;
    assert_eq!(tailnet_name_from_status(&status, bind), None);
}

#[test]
fn console_settings_fall_back_from_explicit_service_state_root_to_estate_global() {
    let base = std::env::temp_dir().join(format!("g5consolecfg{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fleet_global = base.join(".fleet").join("_global");
    let state_root = fleet_global.join(listen::DEFAULT_ROOT_DIR);
    std::fs::create_dir_all(&state_root).unwrap();
    std::fs::write(fleet_global.join(crate::settings::SETTINGS_FILE), r#"{"console.port": 0}"#).unwrap();

    let overrides = read_settings_map(&state_root).unwrap();
    let mut cs = ConsoleSettings::default();
    cs.apply_overrides(&overrides);
    assert_eq!(cs.port, 0, "staging console.port=0 must not fall back to default 7433");

    std::fs::remove_dir_all(&base).unwrap();
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn until_warm_trims_boot_fragmented_arena_pages() {
    let root = std::env::temp_dir().join(format!("g5warmtrim{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(&root)
        .unwrap();
    let root = std::fs::canonicalize(root).unwrap();

    // Fragment glibc arenas with ~15.5 MiB of pinned 32 KiB holes so malloc_trim(0) inside until_warm has interior
    // pages to release immediately once duties finish warming.
    let mut pinned: Vec<Vec<u8>> = Vec::new();
    let mut dropped: Vec<Vec<u8>> = Vec::new();
    for i in 0..512usize {
        let mut buf = vec![0u8; 32 << 10];
        for off in (0..buf.len()).step_by(4096) {
            buf[off] = (i & 0xff) as u8 ^ 0x55;
        }
        if i % 32 == 0 || i == 511 {
            pinned.push(buf);
        } else {
            dropped.push(buf);
        }
    }
    drop(dropped);

    let front = start(&root, &root, Vec::new()).unwrap();
    crate::testwait::until("boot warmup trims", || front.warm_trims.load(std::sync::atomic::Ordering::Relaxed) > 0);
    let trims_after = front.warm_trims.load(std::sync::atomic::Ordering::Relaxed);
    assert!(front.stop_within(std::time::Duration::from_secs(60)), "the stop finishes inside its budget");
    let _ = std::fs::remove_dir_all(&root);

    assert_eq!(std::hint::black_box(&pinned).len(), 17);
    assert!(
        trims_after > 0,
        "until_warm must call alloc::trim() after boot warmup (warm_trims={trims_after})"
    );
}

type Signal = Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>;

fn signal_new() -> Signal {
    Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()))
}

fn signal_set(signal: &Signal) {
    let (lock, cv) = &**signal;
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
    cv.notify_all();
}

fn signal_wait(signal: &Signal, timeout: Duration) -> bool {
    let (lock, cv) = &**signal;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let (guard, _) = cv
        .wait_timeout_while(guard, timeout, |set| !*set)
        .unwrap_or_else(|e| e.into_inner());
    *guard
}

/// Duty whose `warm` callback exposes whether `fleetd-warm` has finished before `Front::stop_within()` returns.
struct BgProbe {
    warm_entered: Signal,
    warm_done: Signal,
    release: Option<Signal>,
    warm_exited: Arc<std::sync::atomic::AtomicBool>,
    warm_result: bool,
}

impl Duty for BgProbe {
    fn number(&self) -> u8 {
        9
    }
    fn ops(&self) -> &[&'static str] {
        &[]
    }
    fn call(&self, _call: &Call<'_>) -> Result<Value, Refusal> {
        Err(Refusal::new("unsupported_operation"))
    }
    fn writes(&self, _op: &str) -> Option<fleetd_infra::duty::Writes> {
        None
    }
    fn warm(&self) -> bool {
        signal_set(&self.warm_entered);
        if let Some(release) = &self.release {
            let _ = signal_wait(release, Duration::from_secs(5));
        }
        self.warm_exited.store(true, std::sync::atomic::Ordering::SeqCst);
        signal_set(&self.warm_done);
        self.warm_result
    }
}

fn private_test_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(&root)
        .unwrap();
    std::fs::canonicalize(root).unwrap()
}

#[test]
fn stop_joins_warm_and_census_threads_before_returning() {
    let root = private_test_root("g5bgjoin");
    std::fs::write(root.join(crate::settings::SETTINGS_FILE), r#"{"console.enabled": false}"#).unwrap();
    let warm_entered = signal_new();
    let release = signal_new();
    let warm_exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let probe: Arc<dyn Duty> = Arc::new(BgProbe {
        warm_entered: Arc::clone(&warm_entered),
        warm_done: signal_new(),
        release: Some(Arc::clone(&release)),
        warm_exited: Arc::clone(&warm_exited),
        warm_result: true,
    });
    let front = start(&root, &root, vec![probe]).unwrap();
    assert!(signal_wait(&warm_entered, crate::testwait::HANG), "fleetd-warm entered warm()");
    // Nothing releases `warm()` before the join is judged: it parks on a `release` no one sets, so the
    // thread is still inside `warm()` when `stop_within()` returns. A stop that never joins it leaves
    // `warm_exited` false and this fails; a stop that joins it must have woken the thread first.
    // A timed release would only race the join — and wallclock refuses a rest for exactly that.
    assert!(front.stop_within(std::time::Duration::from_secs(60)), "the stop finishes inside its budget");
    let warm_done = warm_exited.load(std::sync::atomic::Ordering::SeqCst);
    assert!(warm_done, "Front::stop_within must join fleetd-warm before returning");
    // Now let the parked thread go, and wait for it to leave `warm()` rather than leaving the test to
    // end while the thread is still inside it.
    signal_set(&release);
    crate::testwait::until("fleetd-warm left warm()", || warm_exited.load(std::sync::atomic::Ordering::SeqCst));
    std::fs::remove_dir_all(&root).unwrap();
    assert!(!root.exists());
}

#[test]
fn stop_wakes_sleeping_bg_threads_and_allows_immediate_dir_cleanup() {
    let root = private_test_root("g5bgwake");
    std::fs::write(
        root.join(crate::settings::SETTINGS_FILE),
        r#"{"console.enabled": false}"#,
    )
    .unwrap();
    let mut settings = Settings::load(&root).unwrap();
    settings.stop_poll = Duration::from_secs(60);
    settings.warm_poll = Duration::from_secs(60);
    let warm_entered = signal_new();
    let warm_done = signal_new();
    let probe: Arc<dyn Duty> = Arc::new(BgProbe {
        warm_entered: Arc::clone(&warm_entered),
        warm_done: Arc::clone(&warm_done),
        release: None,
        warm_exited: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        warm_result: false,
    });
    let front = start_with_settings(&root, &root, vec![probe], None, None, Some(settings)).unwrap();
    assert!(signal_wait(&warm_entered, crate::testwait::HANG), "fleetd-warm polled once");
    assert!(signal_wait(&warm_done, crate::testwait::HANG), "fleetd-warm finished first pass");
    assert!(front.stop_within(std::time::Duration::from_secs(60)), "the stop finishes inside its budget");
    // The event `stop_within()` owes, not a bound on how long it takes: both loops wait on `bg_stop` for their
    // whole poll (`warm_poll` is 60 s above, the census cadence longer still), so a stop that slept
    // its way out instead of waking them would leave the handles unjoined, and the estate then still in
    // use by the census thread would not come out.
    let joined = front
        .bg_threads
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .all(Option::is_none);
    assert!(
        joined,
        "Front::stop_within must wake the sleeping fleetd-warm and fleetd-heap-census and join them before it returns"
    );
    std::fs::remove_dir_all(&root).unwrap();

    for i in 0..8usize {
        let dir = private_test_root(&format!("g5bgloop-{i}"));
        std::fs::write(dir.join(crate::settings::SETTINGS_FILE), r#"{"console.enabled": false}"#).unwrap();
        let front = start(&dir, &dir, Vec::new()).unwrap();
        assert!(front.stop_within(std::time::Duration::from_secs(60)), "the stop finishes inside its budget");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn read_agent_meta_caches_warm_reads_and_invalidates_on_change() {
    let dir = private_test_root("agent-meta-cache");
    let transcript = dir.join("agent-1.jsonl");
    let meta = dir.join("agent-1.meta.json");
    let pad = "p".repeat(64 << 10);
    let first_doc = json!({"description": "build patch", "agentType": "builder", "workflow": "lane", "pad": pad});
    std::fs::write(&meta, serde_json::to_vec(&first_doc).unwrap()).unwrap();
    let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));

    let tpath = transcript.to_string_lossy().into_owned();
    let cold = read_agent_meta(&tpath);
    assert_eq!(cold, ("build patch".to_owned(), "builder".to_owned(), "lane".to_owned()));

    #[cfg(target_os = "linux")]
    let rchar_now = || -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .expect("read /proc/thread-self/io")
            .lines()
            .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
            .expect("rchar")
    };
    #[cfg(target_os = "linux")]
    let before = rchar_now();
    for _ in 0..16 {
        assert_eq!(read_agent_meta(&tpath), cold);
    }
    #[cfg(target_os = "linux")]
    {
        let delta = rchar_now().saturating_sub(before);
        assert!(delta < 4096, "16 warm read_agent_meta calls should read ~0 bytes, moved {delta}");
    }

    let second_doc = json!({"task": "verify fix", "kind": "reviewer", "workflow": "gate"});
    std::fs::write(&meta, serde_json::to_vec(&second_doc).unwrap()).unwrap();
    let updated = read_agent_meta(&tpath);
    assert_eq!(updated, ("verify fix".to_owned(), "reviewer".to_owned(), "gate".to_owned()));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn read_agent_meta_reads_meta_for_packed_zst_transcript_14274() {
    let dir = private_test_root("agent-meta-zst");
    let packed = dir.join("agent-1.jsonl.zst");
    let meta = dir.join("agent-1.meta.json");
    let doc = json!({"description": "packed build", "agentType": "builder", "workflow": "lane"});
    std::fs::write(&meta, serde_json::to_vec(&doc).unwrap()).unwrap();
    let got = read_agent_meta(&packed.to_string_lossy());
    assert_eq!(got, ("packed build".to_owned(), "builder".to_owned(), "lane".to_owned()));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn front_keeps_tls_after_setup_and_releases_it_in_stop_web() {
    use rustls::pki_types::{pem::PemObject, CertificateDer, ServerName};
    use std::io::Write;
    use std::net::TcpStream;

    let root = private_test_root("g5tls");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fleetd-console/tests/fixtures");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let settings = json!({
        "console.enabled": true, "console.port": 0, "web.bind": "127.0.0.1",
        "console.tailnet_bind": "100.64.0.0", "console.tailnet_peers": ["100.64.0.0"],
        "console.tls": true, "console.tls_port": addr.port(),
        "console.tls_cert": fixtures.join("tls-14000b-cert.pem"),
        "console.tls_key": fixtures.join("tls-14000b-key.pem"),
    });
    std::fs::write(root.join(crate::settings::SETTINGS_FILE), settings.to_string()).unwrap();
    TEST_TAILNET_TLS.set(Some(listener));
    let front = start(&root, &root, Vec::new()).unwrap();
    assert!(TEST_TAILNET_TLS.take().is_none(), "setup did not bind the TLS port");

    let mut roots = rustls::RootCertStore::empty();
    let ca = include_bytes!("../../fleetd-console/tests/fixtures/tls-14000b-ca.pem");
    roots.add(CertificateDer::from_pem_slice(ca).unwrap()).unwrap();
    let config = rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
    let client = rustls::ClientConnection::new(Arc::new(config), ServerName::try_from("localhost").unwrap()).unwrap();
    let timeout = Duration::from_secs(5);
    let tcp = TcpStream::connect_timeout(&addr, timeout).expect("TLS listener must outlive setup");
    tcp.set_read_timeout(Some(timeout)).unwrap();
    tcp.set_write_timeout(Some(timeout)).unwrap();
    let mut stream = rustls::StreamOwned::new(client, tcp);
    write!(stream, "GET /health HTTP/1.1\r\nHost: 100.64.0.0:{}\r\nConnection: close\r\n\r\n", addr.port()).unwrap();
    stream.flush().unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    // A loopback client is NOT a Tailnet peer. Its specific encrypted refusal proves the
    // real Tailnet dispatch ran without admitting the fixture or weakening authorization.
    assert!(response.starts_with("HTTP/1.1 403 ") && response.contains("console.tailnet_peers"), "{response}");
    drop(stream);
    front.stop_web();
    assert_eq!(TcpStream::connect_timeout(&addr, timeout).unwrap_err().kind(), std::io::ErrorKind::ConnectionRefused);
    assert!(front.stop_within(std::time::Duration::from_secs(60)), "the stop finishes inside its budget");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_tailnet_page_opens_when_its_address_comes_after_the_start() {
    use std::io::Write;

    let root = private_test_root("late-tailnet");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    *TEST_TAILNET_LATE.lock().unwrap() = Some((false, listener));
    std::fs::write(root.join(crate::settings::SETTINGS_FILE), json!({
        "console.enabled": true, "console.port": 0, "web.bind": "127.0.0.1",
        "console.tailnet_bind": "100.64.0.0", "console.tailnet_peers": ["100.64.0.0"],
    }).to_string()).unwrap();
    let front = start(&root, &root, Vec::new()).unwrap();
    let timeout = Duration::from_secs(10);
    let mut stream = std::net::TcpStream::connect_timeout(&addr, timeout).unwrap();
    stream.set_read_timeout(Some(timeout)).unwrap();
    write!(stream, "GET /health HTTP/1.1\r\nHost: 100.64.0.0:{}\r\nConnection: close\r\n\r\n", addr.port()).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).expect("nobody serves the address that came later");
    assert!(answer.starts_with("HTTP/1.1 403 ") && answer.contains("console.tailnet_peers"), "{answer}");
    assert!(front.stop_within(std::time::Duration::from_secs(60)), "the stop finishes inside its budget");
    std::fs::remove_dir_all(root).unwrap();
}

/// `answers_its_own_calls` must connect through `accept::connect` (`via_dir`) so deep state
/// roots past Linux's 108-byte `sun_path` limit do not fail every store-first reload, and must
/// not leak its `own-<pid>.sock.bind.lock` sidecar.
#[test]
fn answers_its_own_calls_works_on_deep_socket_path_past_sun_path() {
    let base = private_test_root("deep-own");
    let mut deep = base.clone();
    while deep.join("run").join(format!("own-{}.sock", std::process::id())).as_os_str().len()
        < fleetd_infra::accept::SUN_PATH_BYTES + 10
    {
        deep = deep.join("deep-segment");
        std::fs::DirBuilder::new().mode(0o700).create(&deep).unwrap();
    }
    let front = start(&deep, &deep, Vec::new()).unwrap();
    let own_path = front.socket.with_file_name(format!("own-{}.sock", std::process::id()));
    assert!(own_path.as_os_str().len() >= fleetd_infra::accept::SUN_PATH_BYTES);
    front
        .answers_its_own_calls()
        .expect("answers_its_own_calls must succeed past SUN_PATH_BYTES");
    let mut lock_name = own_path.into_os_string();
    lock_name.push(".bind.lock");
    assert!(
        !std::path::Path::new(&lock_name).exists(),
        "answers_its_own_calls must not leak own-<pid>.sock.bind.lock"
    );
    assert!(front.stop_within(std::time::Duration::from_secs(60)), "the stop finishes inside its budget");
    std::fs::remove_dir_all(&base).unwrap();
}
