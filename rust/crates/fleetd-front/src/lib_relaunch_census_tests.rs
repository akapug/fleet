use serde_json::json;
use std::fs;

#[test]
fn the_front_binds_the_censuses_so_a_folded_seat_relaunches_unless_its_work_lives() {
    let pid = std::process::id();
    let root = std::env::temp_dir().join(format!("current-relaunch-census-{pid}"));
    let _ = fs::remove_dir_all(&root);
    let (global, home) = (root.join("_global"), root.join("home"));
    let state_root = global.join("fleetd-front");
    fs::create_dir_all(state_root.join("seats")).unwrap();
    let own = format!("11111111-2222-4333-8444-{:012x}", pid);
    let folder = home.join("projects/-w-p");
    let subs = folder.join(&own).join("subagents");
    fs::create_dir_all(&subs).unwrap();
    // The live harness holding the fold: this process, proved by the registry's procStart against /proc.
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let ticks = stat[stat.rfind(')').unwrap() + 2..].split_whitespace().nth(19).unwrap().to_owned();
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as f64;
    fs::create_dir_all(home.join("sessions")).unwrap();
    fs::write(home.join(format!("sessions/{pid}.json")),
              json!({"pid": pid, "sessionId": own, "startedAt": now_ms - 60_000.0, "procStart": ticks}).to_string()).unwrap();
    let line = |v: serde_json::Value| format!("{v}\n");
    let launch = line(json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "toolu_a1", "name": "Agent", "input": {"description": "copied lane"}}]}}))
        + &line(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_a1", "content": "ok"}]}, "toolUseResult": {"isAsync": true, "status": "async_launched", "agentId": "a1"}}));
    // A copied result that proves nothing launched or not: the prefix lost its evidence, so only a clean census settles it.
    let lost = line(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_x", "content": "ok"}]}, "toolUseResult": null}));
    let agent = |reason: &str| {
        let content = if reason == "end_turn" { json!({"type": "text", "text": "done"}) } else { json!({"type": "tool_use"}) };
        fs::write(subs.join("agent-a1.jsonl"), line(json!({"type": "assistant", "message": {"stop_reason": reason, "content": [content]}}))).unwrap();
    };
    let fold = |text: &str| {
        fs::write(folder.join(format!("{own}.jsonl")), text).unwrap();
        fs::write(folder.join(format!("{own}.rewind.json")), json!({"format": "cv-rewind", "lines_written": text.matches('\n').count()}).to_string()).unwrap();
    };
    let duty = super::seats_duty(&global, &state_root, &state_root.join("chat"));
    let rec = json!({"config_home": home.display().to_string(), "session": own});
    let rec = rec.as_object().unwrap();

    fold(&(launch.clone() + &lost));
    agent("end_turn");
    let got = fleetd_seats::relaunchqueue::live_work(rec, None, &[], duty.background_census(), None, false);
    assert_eq!(got, Ok(()), "a dead copied agent and a clean census of the fold's harness relaunch");

    fold(&launch);
    agent("tool_use");
    let got = fleetd_seats::relaunchqueue::live_work(rec, None, &[], duty.background_census(), None, false);
    assert!(got.as_ref().is_err_and(|e| e.contains("live background work") && e.contains("copied lane")), "{got:?}");
    let _ = fs::remove_dir_all(&root);
}

/// danger: revert: seed_row_reader resolving 40 rows from a 1.3 MiB room must not re-read the whole room per row
#[test]
fn slice99_seed_row_reader_reads_room_without_quadratic_rescan() {
    let pid = std::process::id();
    let root = std::env::temp_dir().join(format!("seed-row-reader-s99-{pid}"));
    let _ = fs::remove_dir_all(&root);
    let (global, state_root) = (root.join("_global"), root.join("_global/fleetd-front"));
    let chat_dir = state_root.join("chat");
    fs::create_dir_all(&chat_dir).unwrap();
    let pad = "x".repeat(12_000);
    let mut raw = String::with_capacity(1_500_000);
    let mut ids = Vec::new();
    for i in 0..110u32 {
        let id = format!("{:012x}", 0x1000_0000_0000u64 + u64::from(i));
        if i < 40 {
            ids.push(id.clone());
        }
        raw.push_str(&json!({"id": id, "from": "lead", "ts": "2026-12-25T12:00:00Z", "text": format!("row-{i} {pad}")}).to_string());
        raw.push('\n');
    }
    fs::write(chat_dir.join("culture.jsonl"), &raw).unwrap();
    let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
    let reader = super::seed_row_reader(&chat_dir, &state_root, &global);
    // Warm once to populate room/span index on disk.
    let first = reader(&ids[..1]);
    assert!(first[0].is_ok(), "{:?}", first[0].as_ref().err());
    let mark = fleetd_infra::proc::thread_read_mark();
    let got = reader(&ids);
    let delta = fleetd_infra::proc::thread_read_delta(mark).expect("/proc/thread-self/io rchar");
    assert_eq!(got.len(), 40);
    assert!(got.iter().all(Result::is_ok), "all 40 rows must resolve");
    assert!(delta < raw.len() as u64, "40 indexed seed rows (~480 KiB payload) must not re-read the {} B room whole, read {delta} B", raw.len());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_project_that_stands_again_is_live_whatever_its_tombstone_says() {
    let root = std::env::temp_dir().join(format!("forgotten-read-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let (projection, authored) = (root.join("registry.json"), root.join("registry-authored.json"));
    fs::create_dir_all(&root).unwrap();
    let tombstone = |path: &str| json!({"record": {"name": "shop", "path": path}});
    let write = |path: &std::path::Path, v: serde_json::Value| fs::write(path, v.to_string()).unwrap();
    // Forgotten and gone: the note stands. The projection keeps its row on purpose after a gone-folder forget
    // (registry_write.rs:877-879); the merge removes it at the tombstone's path, so the name stays forgotten.
    write(&authored, json!({"projects": {}, "forgotten_projects": {"shop": tombstone("/gone/shop")}}));
    write(&projection, json!({"projects": {"shop": {"name": "shop", "path": "/gone/shop"}}}));
    assert_eq!(super::forgotten_project(&projection, &authored, "shop"), Ok(true), "a forgotten project's drop is a note");
    // Forgotten at another folder and standing again: the tombstone stays, the project is live.
    write(&authored, json!({"projects": {"shop": {"name": "shop", "path": "/here/shop"}}, "forgotten_projects": {"shop": tombstone("/gone/shop")}}));
    write(&projection, json!({"projects": {"shop": {"name": "shop", "path": "/here/shop"}}}));
    assert_eq!(super::forgotten_project(&projection, &authored, "shop"), Ok(false), "a standing project's drop fails");
    // Unknown to both: not forgotten, the drop fails as before.
    write(&authored, json!({"projects": {}, "forgotten_projects": {}}));
    write(&projection, json!({"projects": {}}));
    assert_eq!(super::forgotten_project(&projection, &authored, "shop"), Ok(false), "an unknown project's drop fails");
    let gone = root.join("gone-shop");
    let rec = json!({"name": "shop", "path": gone.display().to_string()});
    write(&projection, json!({"projects": {"shop": rec}}));
    write(&authored, json!({"projects": {"shop": rec}}));
    fleetd_store::registry_write::forget(&projection, &authored, "shop", true, std::time::Duration::from_secs(5))
        .expect("a gone-folder forget archives");
    let pop = fleetd_tasks::lanes::projects(&root).expect("the population reads");
    let st = fleetd_tasks::settings::Settings::load(&root).expect("the settings read");
    let why = fleetd_tasks::lanes::lead_of(&root, "shop", &pop, &st.lanes).expect_err("a forgotten project's lead does not resolve");
    assert!(why.contains("has no authored team"), "the real lead_of's refusal on a gone-folder forget: {why}");
    assert_eq!(super::forgotten_project(&projection, &authored, "shop"), Ok(true), "the note read answers the registry, not the words");
    assert!(super::forgotten_project(&root.join("gone.json"), &root.join("gone-too.json"), "shop").is_ok(), "a missing layer reads as empty");
    write(&projection, json!({"projects": []}));
    assert!(super::forgotten_project(&projection, &authored, "shop").is_err(), "a malformed population fails the drop");
    let _ = fs::remove_dir_all(&root);
}
