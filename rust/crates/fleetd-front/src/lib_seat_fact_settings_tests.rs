use fleetd_seats::census::{Census, Kind, Row};
use serde_json::json;

/// The front binds duty 11's fold: with no settings.json at all, a seat its hooks saw answer is judged.
#[test]
fn the_seats_duty_reads_the_shipped_catalog_for_its_seat_facts() {
    let root = std::env::temp_dir().join(format!("current-seat-fact-settings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let global = root.join("_global");
    let state_root = global.join("fleetd-front");
    let chat_dir = state_root.join("chat");
    std::fs::create_dir_all(state_root.join("seats")).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let rs = global.join(".state").join("reflex-state").join("sess-s1");
    std::fs::create_dir_all(&rs).unwrap();
    std::fs::write(rs.join("counters.json"), json!({"call-at": now - 30.0, "turn-opened-at": now - 35.0, "turn-ended-at": now - 10.0}).to_string()).unwrap();
    let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats")).with_global_dir(global.clone());
    let mut record = json!({"v": 2, "seat": "s1", "harness": "claude-native", "session": "sess-s1"}).as_object().cloned().unwrap();
    fleetd_seats::record::put_map(&register, "s1", &mut record).unwrap();
    let mut census = Census::default();
    census.rows.push(Row {
        pid: 4242, ppid: 1, starttime: 100, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
        seat: Some("s1".into()), home: None, session: Some("sess-s1".into()), session_via: None, attribution: "env", family_env: None, session_shared: false,
        harness_pid: None, cwd: None, pane: None, leader: None, parent_pid: None, headless: false, child: false,
    });
    census.by_seat.insert("s1".into(), vec![4242]);
    let duty = super::seats_duty(&global, &state_root, &chat_dir);
    let (v, facts) = duty.verdict_with("s1", &census, &root.join("proc")).unwrap();
    let _ = std::fs::remove_dir_all(&root);
    assert_ne!(v.state, fleetd_seats::state::UNKNOWN, "the shipped catalog answers the facts' keys: {v:?} {:?}", facts.details);
    assert_eq!(facts.answered, fleetd_seats::Fact::Bool(true), "{:?}", facts.details);
}

#[test]
fn the_seats_duty_reads_the_agents_pages_own_list_of_signs() {
    let root = std::env::temp_dir().join(format!("front-seat-dots-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let global = root.join("_global");
    let state_root = global.join("fleetd-front");
    std::fs::create_dir_all(state_root.join("seats")).unwrap();
    std::fs::write(state_root.join("seats/s1.json"),
        json!({"seat": "s1", "harness": "claude-native", "project": "p", "config_home": root.join("no-home")}).to_string()).unwrap();
    let read = super::seats_duty(&global, &state_root, &state_root.join("chat")).dots_reader().expect("the front binds the dots");
    let rows = read();
    let _ = std::fs::remove_dir_all(&root);
    let rows = rows.unwrap();
    assert_eq!(rows.iter().map(|r| r.seat.as_str()).collect::<Vec<_>>(), ["s1"]);
    assert!(rows[0].dots.is_empty(), "{:?}", rows[0]);
}

#[test]
fn the_dots_watcher_matches_the_agents_page_key_by_key_for_a_dead_inbox_watch() {
    use fleetd_infra::duty::{Call, Duty, Roster, WORDS_OP};
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    struct NoRoster;
    impl Roster for NoRoster { fn known(&self, _: &str) -> Option<bool> { Some(false) } }
    struct Reap(Child);
    impl Drop for Reap { fn drop(&mut self) { let _ = self.0.kill(); let _ = self.0.wait(); } }

    let root = std::env::temp_dir().join(format!("front-seat-dots-15187-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (global, home, wt) = (root.join(".fleet/_global"), root.join("toy-home"), root.join("wt"));
    let (state_root, chat_dir) = (global.join("fleetd-front"), global.join("fleetd-front/chat"));
    for dir in [&state_root, &chat_dir, &state_root.join("seats"), &home, &wt, &global.join(".state")] {
        std::fs::DirBuilder::new().mode(0o700).recursive(true).create(dir).unwrap();
    }
    std::fs::write(global.join("settings.json"), json!({
        "console.enabled": true, "console.port": 0, "owner_web.port": 0,
        "console.warm_on_start": true, "console.seats_ttl_s": 30.0
    }).to_string()).unwrap();

    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
    let rs = global.join(".state/reflex-state/sess-toy");
    std::fs::create_dir_all(&rs).unwrap();
    std::fs::write(rs.join("counters.json"), json!({"call-at": now - 5.0, "turn-opened-at": now - 10.0}).to_string()).unwrap();
    std::fs::create_dir_all(global.join("skills-hub/demo")).unwrap();
    std::fs::write(global.join("skills-hub/demo/SKILL.md"), "# Demo\n").unwrap();
    std::fs::write(home.join("CLAUDE.md"), "# Rules\n").unwrap();
    std::fs::write(home.join(".credentials.json"), "{}").unwrap();
    std::os::unix::fs::symlink(global.join("skills-hub"), home.join("skills")).unwrap();
    let hooks = fleetd_seats::seathooks::HookRows::of_estate(&global).written("claude-settings", &serde_json::Map::new()).unwrap().unwrap();
    std::fs::write(home.join("settings.json"), serde_json::Value::Object(hooks).to_string()).unwrap();
    std::fs::write(global.join(".state/faces.json"), json!({"toy": "(o.o)"}).to_string()).unwrap();
    std::fs::write(state_root.join("seats/toy.json"), json!({
        "v": 2, "seat": "toy", "harness": "claude-native", "family": "claude", "project": "toy-proj",
        "config_home": home, "cred_home": home, "worktree": wt, "session": "sess-toy", "started_at": now - 600.0
    }).to_string()).unwrap();
    std::fs::write(chat_dir.join(".roster.json"), json!({
        "toy": {"room": "ops", "family": "claude", "attendance": {"state": "DEAF", "why": "no live inbox watch", "at": now}}
    }).to_string()).unwrap();

    let claude = root.join("claude");
    std::fs::write(&claude, "#!/bin/sh\necho up\nread -r _\n").unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut child = Command::new(&claude)
        .env_clear().env("HOME", &root).env("FLEET_HOME", root.join(".fleet"))
        .env("FLEET_CHAT_NAME", "toy").env("FLEET_HEADLESS_HANDLE", "toy-pane").env("CLAUDE_CONFIG_DIR", &home)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut up = String::new();
    BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut up).unwrap();
    let _reap = Reap(child);

    let seats = Arc::new(super::seats_duty(&global, &state_root, &chat_dir));
    let bones = Arc::new(fleetd_bones::Bones::compose(&global).expect("bones"));
    fleetd_seats::healthtick::mount(&bones, Arc::clone(&seats), fleetd_seats::healthtick::Bindings::default()).unwrap();
    let front = crate::server::start(&state_root, &global, vec![Arc::clone(&seats) as Arc<dyn Duty>, bones as Arc<dyn Duty>]).unwrap();

    let req = json!({"words": ["seat", "check", "toy", "--json"], "cwd": global.to_string_lossy()});
    let ans = seats.call(&Call {
        op: WORDS_OP, request: req.as_object().unwrap(), caller: None, roster: &NoRoster,
        deadline: Instant::now() + Duration::from_secs(30),
    }).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&ans["lines"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("\n")).unwrap();
    assert_eq!(doc["state"], "ok", "{doc}");
    let mut facts = serde_json::Map::new();
    facts.insert("records".into(), json!([doc["row"].clone()]));
    let page_toy = fleetd_console::seat_card::dots_of(&fleetd_console::backing::PageData { state: "ok".into(), sources: Vec::new(), facts })
        .unwrap().into_iter().find(|r| r.seat == "toy").unwrap();
    assert_eq!(page_toy.state, "Working", "toy must be live on page: {page_toy:?} row={}", doc["row"]);
    assert_eq!(page_toy.dots.get("beacon").and_then(|d| d["color"].as_str()), Some("red"), "page must see dead inbox watch: {:?}", page_toy.dots);

    let t0 = Instant::now();
    let watcher_toy = seats.dots_reader().unwrap()().unwrap().into_iter().find(|r| r.seat == "toy").unwrap();
    let first_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let t1 = Instant::now();
    let watcher_warm = seats.dots_reader().unwrap()().unwrap().into_iter().find(|r| r.seat == "toy").unwrap();
    let warm_ms = t1.elapsed().as_secs_f64() * 1000.0;
    eprintln!("[METRIC task_15187_seat_dots] first_ms={first_ms:.1} warm_ms={warm_ms:.1}");

    assert!(front.stop_within(std::time::Duration::from_secs(60)), "the stop finishes inside its budget");
    drop(_reap);
    let _ = std::fs::remove_dir_all(&root);

    assert_eq!(watcher_toy.state, page_toy.state);
    assert_eq!(watcher_toy.dots, page_toy.dots, "watcher != page (watcher={:?} vs page={:?})", watcher_toy.dots, page_toy.dots);
    assert_eq!(watcher_warm.dots, page_toy.dots);
}
