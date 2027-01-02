use super::gone_binary;

/// A console walk named `fleetd` starts from the front's running image when the front's binary is gone from its path
/// (job_b65cf9b341a3d52fcc67c71f's relink): here the image is this test binary, and `--list` exits 0.
#[test]
fn a_console_walk_starts_from_the_running_image_when_its_binary_is_gone() {
    use fleetd_fab::console_follow::ConsoleFollowHost;
    let test = concat!(module_path!(), "::a_console_walk_starts_from_the_running_image_when_its_binary_is_gone");
    gone_binary::in_a_process_whose_binary_is_gone(test, || {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("walk-gone-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("walk.log");
        let mut host = super::ConsoleFollowRunner { widths: Vec::new(), surface: Vec::new() };
        let code = host.run_walk(&["fleetd".to_owned(), "--list".to_owned()], &log, &dir, &dir, 60);
        let said = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(code, Some(0), "the running image did not start: {said}");
    });
}

#[test]
fn post_machine_row_writes_to_live_front_chat_store_not_global_chat() {
    let global = std::env::temp_dir().join(format!(
        "tick-chat-root-{}-{}",
        std::process::id(),
        fleetd_infra::time::unix_now_ns().unwrap_or(0)
    ));
    let live_chat = global.join(crate::listen::DEFAULT_ROOT_DIR).join("chat");
    let _ = std::fs::remove_dir_all(&global);
    std::fs::create_dir_all(&live_chat).unwrap();

    let id = super::post_machine_row(&global, "alerts", "superfan", "split-root ping", Some("k-split-1"))
        .expect("post_machine_row succeeds");
    assert!(id.is_some(), "expected row id");

    let live_store = fleetd_chat::store::resolve_chat_store(&global, None);
    assert_eq!(live_store.chat_dir, live_chat, "canonical reader must resolve live front chat dir");
    let rows = fleetd_chat::read::read_room_all(&live_store, "alerts").unwrap_or_default();
    let stale_exists = global.join("chat").join("alerts.jsonl").exists();
    let _ = std::fs::remove_dir_all(&global);

    assert!(!stale_exists, "post_machine_row must never write into stale <global>/chat/alerts.jsonl");
    assert_eq!(rows.len(), 1, "row must land in live <global>/fleetd-front/chat/alerts.jsonl: {rows:?}");
    assert_eq!(rows[0].text.as_deref(), Some("split-root ping"));
}

/// danger: reached-people: without it the daily unit-identity row can silently stop reaching the integrator's DM
/// lane or the alerts room again (unregistered sender, dead project-lead walk, wrong store root) and no unit with
/// an unbound key is ever named to a reader.
/// The daily unit-identity check's row must reach a reader: a unit belongs to no project, so the row goes to
/// `seats.integrator_seat`'s DM lane (addressed, so deliverable() hands it over), or `alerts` when the
/// estate names none — never to a project-lead walk that always answers "no lead reads for it".
#[test]
fn unit_identity_tell_reaches_the_integrators_dm_or_the_alerts_room() {
    let mk = |tag: &str| {
        let global = std::env::temp_dir().join(format!(
            "tick-unit-identity-{tag}-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(global.join(crate::listen::DEFAULT_ROOT_DIR).join("chat")).unwrap();
        global
    };

    // With an integrator seat named, the row lands addressed in that seat's DM lane.
    let global = mk("dm");
    std::fs::write(
        global.join("settings.json"),
        serde_json::json!({"seats.integrator_seat": "fleet-demonc"}).to_string(),
    )
    .unwrap();
    super::unit_identity_tell(&global, "unit x.service posts with no bound key", "unit-identity-check/x.service/1")
        .expect("the tell posts");
    let store = fleetd_chat::store::resolve_chat_store(&global, None);
    let room = fleetd_chat::store::dm_room("fleet-demonc");
    let dm = fleetd_chat::read::read_room_all(&store, &room).unwrap_or_default();
    assert_eq!(dm.len(), 1, "one row in the integrator's DM lane: {dm:?}");
    let text = dm[0].text.as_deref().unwrap_or_default();
    assert!(text.starts_with("@fleet-demonc "), "DM machine row must be addressed to the seat: {text:?}");
    assert!(text.contains("x.service posts with no bound key"), "{text:?}");
    let alerts = fleetd_chat::read::read_room_all(&store, "alerts").unwrap_or_default();
    assert!(alerts.is_empty(), "no row may leak into alerts while an integrator is named: {alerts:?}");
    let _ = std::fs::remove_dir_all(&global);

    // With none named, the row lands in the alerts room instead of being dropped.
    let global = mk("alerts");
    super::unit_identity_tell(&global, "unit y.service posts with no bound key", "unit-identity-check/y.service/2")
        .expect("the tell posts without an integrator");
    let store = fleetd_chat::store::resolve_chat_store(&global, None);
    let alerts = fleetd_chat::read::read_room_all(&store, "alerts").unwrap_or_default();
    assert_eq!(alerts.len(), 1, "one row in the alerts room: {alerts:?}");
    assert!(alerts[0].text.as_deref().unwrap_or_default().contains("y.service posts with no bound key"));
    let _ = std::fs::remove_dir_all(&global);
}

#[test]
fn unit_identity_check_names_planted_unit_once_without_repo_or_python() {
    let tmp = std::env::temp_dir().join(format!(
        "tick-unit-identity-planted-{}-{}",
        std::process::id(),
        fleetd_infra::time::unix_now_ns().unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    let global = tmp.join("fleet/_global");
    let unit_dir = tmp.join("units");
    let wants = unit_dir.join("timers.target.wants");
    std::fs::create_dir_all(global.join(crate::listen::DEFAULT_ROOT_DIR).join("chat")).unwrap();
    std::fs::create_dir_all(&wants).unwrap();

    // Deliberately NO release.follow.repo in settings.json: the release binary must not need a git checkout or python3.
    std::fs::write(
        global.join("settings.json"),
        serde_json::json!({"seats.integrator_seat": "fleet-demonc"}).to_string(),
    )
    .unwrap();

    let script = tmp.join("planted.sh");
    std::fs::write(&script, "#!/bin/sh\nfleet chat post --room alerts -- 'hello'\n").unwrap();
    let gate_script = tmp.join("gate.sh");
    std::fs::write(&gate_script, "#!/bin/sh\nfab task list\n").unwrap();
    // Planted enabled template instance under timers.target.wants (not returned by list-unit-files).
    std::fs::write(wants.join("planted-gate@seat1.service"), "").unwrap();

    let mode = std::cell::Cell::new(1u8);
    let run = |words: &[&str]| -> Result<String, String> {
        match words.first().copied() {
            Some("list-unit-files") => Ok("planted-nightly.service enabled\n".to_owned()),
            Some("show") => {
                let mut out = String::new();
                for &arg in &words[1..] {
                    match arg {
                        "planted-nightly.service" => {
                            out.push_str("Id=planted-nightly.service\n");
                            out.push_str(&format!(
                                "ExecStart={{ path=/bin/sh ; argv[]=/bin/sh {} ; ignore_errors=no }}\n",
                                script.display()
                            ));
                            if mode.get() == 2 {
                                out.push_str("Environment=FLEET_CHAT_NAME=planted-bot\n");
                            } else {
                                out.push_str("Environment=\n");
                            }
                            out.push_str("Triggers=\n\n");
                        }
                        "planted-gate@seat1.service" => {
                            out.push_str("Id=planted-gate@seat1.service\n");
                            out.push_str(&format!(
                                "ExecStart={{ path=/bin/sh ; argv[]=/bin/sh {} ; ignore_errors=no }}\n",
                                gate_script.display()
                            ));
                            out.push_str("Environment=\nTriggers=\n\n");
                        }
                        _ => {}
                    }
                }
                Ok(out)
            }
            other => Err(format!("unexpected systemctl call: {other:?}")),
        }
    };

    // One planted unit had calls refused, the other only ever posted what was taken.
    let refused = |units: &[&str]| -> Result<std::collections::BTreeMap<String, u64>, String> {
        assert!(!units.is_empty(), "nothing is counted when nothing is due");
        Ok([("planted-nightly.service".to_owned(), 3)].into())
    };

    let run_pass = |now: f64| -> (String, String) {
        let rows = crate::unit_identity::daily_with(&global, &run, Some(&unit_dir)).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        super::unit_identity_apply(&global, now, &rows, &refused, &mut out, &mut err);
        (
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    };

    let store = fleetd_chat::store::resolve_chat_store(&global, None);
    let dm = fleetd_chat::store::dm_room("fleet-demonc");

    // Pass 1: names both planted-nightly.service and planted-gate@seat1.service together in ONE row, never auto-enrols.
    let (out1, err1) = run_pass(1_798_156_800.0);
    assert!(err1.is_empty(), "pass 1 must not fail: out={out1:?} stderr={err1:?}");
    let rows1 = fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default();
    assert_eq!(rows1.len(), 1, "expected 1 combined row on pass 1, got {rows1:?}");
    let text1 = rows1[0].text.as_deref().unwrap_or_default();
    eprintln!(
        "task/24571 posted row: id={} room={} from={} text={:?}",
        rows1[0].id.as_deref().unwrap_or_default(),
        dm,
        rows1[0].from,
        text1
    );
    assert!(
        text1.lines().any(|l| l.contains("planted-nightly.service")
            && l.contains("no bound key")
            && l.contains("fleet unit enrol planted-nightly.service --name planted-nightly.service --apply")),
        "missing planted-nightly line (unit + why + enrol): {text1:?}"
    );
    assert!(
        text1.lines().any(|l| l.starts_with("- planted-nightly.service: 3 refused call(s) in 7 days:")),
        "a unit with refused calls says how many: {text1:?}"
    );
    assert!(
        text1.lines().any(|l| l.starts_with("- planted-gate@seat1.service: a note, no key asked: no refused call in 7 days;")
            && !l.contains("fleet unit enrol")),
        "a unit with none is a note with no command: {text1:?}"
    );
    assert!(text1.contains("1 had a call refused") && text1.contains("waits for the owner's own word"), "{text1:?}");
    assert!(
        !global.join("unit-identities.json").exists(),
        "daily pass must never enrol by itself"
    );
    let cursor1: serde_json::Value =
        serde_json::from_slice(&std::fs::read(global.join("unit-identity-named.json")).unwrap()).unwrap();
    assert!(cursor1["named"]["planted-nightly.service"].is_string(), "cursor1={cursor1}");
    assert!(cursor1["named"]["planted-gate@seat1.service"].is_string(), "cursor1={cursor1}");

    // Pass 2: unchanged units must NOT be named again.
    let (_, err2) = run_pass(1_798_156_860.0);
    assert!(err2.is_empty(), "pass 2 stderr={err2:?}");
    let rows2 = fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default();
    assert_eq!(rows2.len(), 1, "unchanged units must not be named again: {rows2:?}");

    // Pass 3: planted-nightly.service changes its declared chat name -> fingerprint moves -> named once more (and only it).
    mode.set(2);
    let (_, err3) = run_pass(1_798_156_920.0);
    assert!(err3.is_empty(), "pass 3 stderr={err3:?}");
    let rows3 = fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default();
    assert_eq!(rows3.len(), 2, "changed unit must be named again: {rows3:?}");
    let latest = rows3[1].text.as_deref().unwrap_or_default();
    assert!(
        latest.contains("fleet unit enrol planted-nightly.service --name planted-bot --apply"),
        "changed unit row must carry updated enrol command: {latest:?}"
    );
    assert!(
        !latest.contains("planted-gate@seat1.service"),
        "unchanged unit must not reappear in changed-only row: {latest:?}"
    );

    // Pass 4: enrolling both units clears the cursor and posts nothing new.
    let key1 = tmp.join("k1.key");
    let key2 = tmp.join("k2.key");
    std::fs::write(&key1, "k1").unwrap();
    std::fs::write(&key2, "k2").unwrap();
    std::fs::write(
        global.join("unit-identities.json"),
        serde_json::json!({
            "units": {
                "planted-nightly.service": {"name": "planted-bot", "key": key1.display().to_string()},
                "planted-gate@seat1.service": {"name": "planted-gate@seat1.service", "key": key2.display().to_string()},
            }
        })
        .to_string(),
    )
    .unwrap();
    let (_, err4) = run_pass(1_798_156_980.0);
    assert!(err4.is_empty(), "pass 4 stderr={err4:?}");
    let rows4 = fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default();
    assert_eq!(rows4.len(), 2, "enrolled units must post no new rows: {rows4:?}");
    let cursor4: serde_json::Value =
        serde_json::from_slice(&std::fs::read(global.join("unit-identity-named.json")).unwrap()).unwrap();
    assert_eq!(cursor4["named"], serde_json::json!({}), "cursor must clear when all units pass: {cursor4}");

    // Pass 5: when the one row fails to send, NONE of its units is kept as named.
    let fail_global = tmp.join("fail/_global");
    std::fs::create_dir_all(fail_global.join(crate::listen::DEFAULT_ROOT_DIR)).unwrap();
    // Blocking chat dir with a regular file forces post_machine_row to fail.
    std::fs::write(fail_global.join(crate::listen::DEFAULT_ROOT_DIR).join("chat"), "not-a-dir").unwrap();
    std::fs::write(
        fail_global.join("settings.json"),
        serde_json::json!({"seats.integrator_seat": "fleet-demonc"}).to_string(),
    )
    .unwrap();
    let two_rows: Vec<crate::unit_identity::DailyRow> = [("fail-a.service", "fp-a"), ("fail-b.service", "fp-b")]
        .into_iter()
        .map(|(u, fp)| crate::unit_identity::DailyRow {
            unit: u.into(),
            posts_in: u.into(),
            why: format!("posts in {u}, which has no bound key"),
            fingerprint: fp.into(),
            enrol: format!("fleet unit enrol {u} --name {u} --apply"),
        })
        .collect();
    let all_refused = |units: &[&str]| -> Result<std::collections::BTreeMap<String, u64>, String> {
        Ok(units.iter().map(|u| ((*u).to_owned(), 1u64)).collect())
    };
    let (mut fout, mut ferr) = (Vec::new(), Vec::new());
    super::unit_identity_apply(&fail_global, 1_798_157_040.0, &two_rows, &all_refused, &mut fout, &mut ferr);
    assert!(
        !ferr.is_empty(),
        "failed send must report an error on stderr: out={}",
        String::from_utf8_lossy(&fout)
    );
    let fail_cursor: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fail_global.join("unit-identity-named.json")).unwrap()).unwrap();
    assert_eq!(
        fail_cursor["named"],
        serde_json::json!({}),
        "failed send must keep NONE of its units as named: {fail_cursor}"
    );

    // Pass 6: >40 units -> ONE row with at most 40 unit lines and "and N more, all in unit-identity-named.json".
    let cap_global = tmp.join("cap/_global");
    std::fs::create_dir_all(cap_global.join(crate::listen::DEFAULT_ROOT_DIR).join("chat")).unwrap();
    std::fs::write(
        cap_global.join("settings.json"),
        serde_json::json!({"seats.integrator_seat": "fleet-demonc"}).to_string(),
    )
    .unwrap();
    let many_rows: Vec<crate::unit_identity::DailyRow> = (0..43)
        .map(|i| {
            let u = format!("u{i:02}.service");
            crate::unit_identity::DailyRow {
                unit: u.clone(),
                posts_in: u.clone(),
                why: format!("posts in {u}, which has no bound key"),
                fingerprint: format!("fp-{i:02}"),
                enrol: format!("fleet unit enrol {u} --name {u} --apply"),
            }
        })
        .collect();
    let (mut cout, mut cerr) = (Vec::new(), Vec::new());
    super::unit_identity_apply(&cap_global, 1_798_157_100.0, &many_rows, &all_refused, &mut cout, &mut cerr);
    assert!(cerr.is_empty(), "cap pass stderr={}", String::from_utf8_lossy(&cerr));
    let cap_store = fleetd_chat::store::resolve_chat_store(&cap_global, None);
    let cap_dm = fleetd_chat::read::read_room_all(&cap_store, &dm).unwrap_or_default();
    assert_eq!(cap_dm.len(), 1, "43 units must still send ONE row: {cap_dm:?}");
    let cap_text = cap_dm[0].text.as_deref().unwrap_or_default();
    let unit_line_count = cap_text.lines().filter(|l| l.starts_with("- ")).count();
    assert_eq!(unit_line_count, 40, "inline list must cap at 40 lines: {cap_text:?}");
    assert!(cap_text.contains("u00.service") && cap_text.contains("u39.service"), "{cap_text:?}");
    assert!(!cap_text.contains("u40.service"), "41st unit must be omitted inline: {cap_text:?}");
    assert!(
        cap_text.contains("and 3 more, all in unit-identity-named.json"),
        "missing overflow tail: {cap_text:?}"
    );
    let cap_cursor: serde_json::Value =
        serde_json::from_slice(&std::fs::read(cap_global.join("unit-identity-named.json")).unwrap()).unwrap();
    assert_eq!(
        cap_cursor["named"].as_object().map(serde_json::Map::len),
        Some(43),
        "all 43 units must be recorded in unit-identity-named.json: {cap_cursor}"
    );
    let (mut cout2, mut cerr2) = (Vec::new(), Vec::new());
    super::unit_identity_apply(&cap_global, 1_798_157_160.0, &many_rows, &all_refused, &mut cout2, &mut cerr2);
    assert!(cerr2.is_empty(), "cap pass 2 stderr={}", String::from_utf8_lossy(&cerr2));
    assert_eq!(
        fleetd_chat::read::read_room_all(&cap_store, &dm).unwrap_or_default().len(),
        1,
        "re-running unchanged 43 units must post no second row"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

/// danger: reached-people: keying unit-identity-named.json by outer `unit` alone overwrites earlier rows when
/// one unit has multiple ExecStart batch targets, re-posting alerts to the integrator DM every day forever.
#[test]
fn unit_identity_multi_exec_start_batch_units_do_not_repost_daily() {
    let tmp = std::env::temp_dir().join(format!(
        "tick-unit-identity-multi-{}-{}",
        std::process::id(),
        fleetd_infra::time::unix_now_ns().unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    let global = tmp.join("fleet/_global");
    let unit_dir = tmp.join("units");
    std::fs::create_dir_all(global.join(crate::listen::DEFAULT_ROOT_DIR).join("chat")).unwrap();
    std::fs::create_dir_all(&unit_dir).unwrap();
    std::fs::write(
        global.join("settings.json"),
        serde_json::json!({"seats.integrator_seat": "fleet-demonc"}).to_string(),
    )
    .unwrap();
    let script_a = tmp.join("a.sh");
    let script_b = tmp.join("b.sh");
    std::fs::write(&script_a, "#!/bin/sh\nfleet chat post --room alerts -- a\n").unwrap();
    std::fs::write(&script_b, "#!/bin/sh\nfleet chat post --room alerts -- b\n").unwrap();
    let run = |words: &[&str]| -> Result<String, String> {
        match words.first().copied() {
            Some("list-unit-files") => Ok("multi.service enabled\n".to_owned()),
            Some("show") => Ok(format!(
                "Id=multi.service\n\
                 ExecStart={{ path=/usr/local/bin/hub-batch-run ; argv[]=/usr/local/bin/hub-batch-run --unit=batch-a -- /bin/sh {} ; ignore_errors=no }}\n\
                 ExecStart={{ path=/usr/local/bin/hub-batch-run ; argv[]=/usr/local/bin/hub-batch-run --unit=batch-b -- /bin/sh {} ; ignore_errors=no }}\n\
                 Environment=\nTriggers=\n\n",
                script_a.display(),
                script_b.display()
            )),
            other => Err(format!("unexpected systemctl call: {other:?}")),
        }
    };

    let store = fleetd_chat::store::resolve_chat_store(&global, None);
    let dm = fleetd_chat::store::dm_room("fleet-demonc");

    let all_refused = |units: &[&str]| -> Result<std::collections::BTreeMap<String, u64>, String> {
        Ok(units.iter().map(|u| ((*u).to_owned(), 1u64)).collect())
    };
    let rows1 = crate::unit_identity::daily_with(&global, &run, Some(&unit_dir)).unwrap();
    assert_eq!(rows1.len(), 2, "expected 2 batch rows for multi.service: {rows1:?}");
    let (mut out1, mut err1) = (Vec::new(), Vec::new());
    super::unit_identity_apply(&global, 1_798_156_800.0, &rows1, &all_refused, &mut out1, &mut err1);
    assert!(err1.is_empty(), "day 1 err={}", String::from_utf8_lossy(&err1));
    assert_eq!(fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default().len(), 1);

    // Day 2 with identical rows must post 0 new DMs and keep both (unit, posts_in) entries in the cursor.
    let rows2 = crate::unit_identity::daily_with(&global, &run, Some(&unit_dir)).unwrap();
    let (mut out2, mut err2) = (Vec::new(), Vec::new());
    super::unit_identity_apply(&global, 1_798_243_200.0, &rows2, &all_refused, &mut out2, &mut err2);
    assert!(err2.is_empty(), "day 2 err={}", String::from_utf8_lossy(&err2));
    let dm_rows2 = fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default();
    assert_eq!(
        dm_rows2.len(),
        1,
        "unchanged multi-ExecStart batch unit must not re-post on day 2: {dm_rows2:?}"
    );
    let cursor: serde_json::Value =
        serde_json::from_slice(&std::fs::read(global.join("unit-identity-named.json")).unwrap()).unwrap();
    let map = cursor["named"].as_object().expect("named cursor map");
    assert_eq!(map.len(), 2, "cursor must retain both batch targets: {cursor}");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn unit_identity_note_with_zero_refused_stays_silent_and_rings_when_refused() {
    let tmp = std::env::temp_dir().join(format!(
        "tick-unit-identity-silent-{}-{}",
        std::process::id(),
        fleetd_infra::time::unix_now_ns().unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    let global = tmp.join("fleet/_global");
    std::fs::create_dir_all(global.join(crate::listen::DEFAULT_ROOT_DIR).join("chat")).unwrap();
    std::fs::write(
        global.join("settings.json"),
        serde_json::json!({"seats.integrator_seat": "fleet-demonc"}).to_string(),
    )
    .unwrap();
    let rows = vec![crate::unit_identity::DailyRow {
        unit: "landed-a-card.service".into(),
        posts_in: "landed-a-card.service".into(),
        why: "posts in landed-a-card.service, which has no bound key".into(),
        fingerprint: "fp-card-1".into(),
        enrol: "fleet unit enrol landed-a-card.service --name landed-a-card.service --apply".into(),
    }];
    let store = fleetd_chat::store::resolve_chat_store(&global, None);
    let dm = fleetd_chat::store::dm_room("fleet-demonc");

    // Day 1: 0 refused calls -> stay silent (no DM), record in unit-identity-named.json.
    let (mut out1, mut err1) = (Vec::new(), Vec::new());
    super::unit_identity_apply(&global, 1_798_156_800.0, &rows, &|_| Ok(Default::default()), &mut out1, &mut err1);
    assert!(err1.is_empty(), "day 1 err={}", String::from_utf8_lossy(&err1));
    assert!(
        fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default().is_empty(),
        "zero refused calls must not wake the integrator by DM"
    );
    let cursor1: serde_json::Value =
        serde_json::from_slice(&std::fs::read(global.join("unit-identity-named.json")).unwrap()).unwrap();
    assert!(cursor1["named"]["landed-a-card.service"].is_string(), "cursor1={cursor1}");

    // Day 2: still 0 refused calls -> still silent.
    let (mut out2, mut err2) = (Vec::new(), Vec::new());
    super::unit_identity_apply(&global, 1_798_243_200.0, &rows, &|_| Ok(Default::default()), &mut out2, &mut err2);
    assert!(err2.is_empty(), "day 2 err={}", String::from_utf8_lossy(&err2));
    assert!(fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default().is_empty());

    // Day 3: same unit file (same fingerprint) now has 2 refused calls -> must ring DM once.
    let (mut out3, mut err3) = (Vec::new(), Vec::new());
    super::unit_identity_apply(
        &global,
        1_798_329_600.0,
        &rows,
        &|_| Ok([("landed-a-card.service".to_owned(), 2)].into()),
        &mut out3,
        &mut err3,
    );
    assert!(err3.is_empty(), "day 3 err={}", String::from_utf8_lossy(&err3));
    let dm3 = fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default();
    assert_eq!(dm3.len(), 1, "unit transitioning 0 -> 2 refused calls must ring DM: {dm3:?}");
    let text3 = dm3[0].text.as_deref().unwrap_or_default();
    assert!(text3.contains("landed-a-card.service: 2 refused call(s)"), "{text3:?}");

    // Day 4: already rung for fp-card-1 -> stays silent.
    let (mut out4, mut err4) = (Vec::new(), Vec::new());
    super::unit_identity_apply(
        &global,
        1_798_416_000.0,
        &rows,
        &|_| Ok([("landed-a-card.service".to_owned(), 2)].into()),
        &mut out4,
        &mut err4,
    );
    assert!(err4.is_empty(), "day 4 err={}", String::from_utf8_lossy(&err4));
    assert_eq!(fleetd_chat::read::read_room_all(&store, &dm).unwrap_or_default().len(), 1);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn corpus_help_skips_compaction_check_and_writes_no_state() {
    for flag in ["--help", "-h"] {
        let global = std::env::temp_dir().join(format!(
            "tick-corpus-help-{}-{}-{}",
            flag.trim_start_matches('-'),
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).unwrap();
        let global_str = global.display().to_string();
        let argv: Vec<String> = ["backup", "--state-root", global_str.as_str(), flag]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = super::corpus(&argv, &mut out, &mut err);
        let stdout = String::from_utf8_lossy(&out).into_owned();
        let stderr = String::from_utf8_lossy(&err).into_owned();
        let front_exists = global.join(crate::listen::DEFAULT_ROOT_DIR).exists();
        let _ = std::fs::remove_dir_all(&global);
        assert_eq!(rc, 0, "{flag} must exit 0: out={stdout:?} err={stderr:?}");
        assert!(!stdout.trim().is_empty(), "{flag} must print usage");
        assert!(
            !front_exists,
            "{flag} must skip compaction_check and write nothing under fleetd-front (out={stdout:?})"
        );
    }
}

/// danger: lost-data: nightly corpus tick must persist the daily keyed-post audit so lost posts surface on /health
#[test]
fn chat_key_audit_writes_state_file_and_reads_zero_for_live_keyed_post() {
    let global = std::env::temp_dir().join(format!(
        "tick-chat-key-audit-{}-{}",
        std::process::id(),
        fleetd_infra::time::unix_now_ns().unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&global);
    let state_root = global.join(crate::listen::DEFAULT_ROOT_DIR);
    let live_chat = state_root.join("chat");
    std::fs::create_dir_all(&live_chat).unwrap();
    let now = 1_798_156_800.0;
    let row = serde_json::json!({"id": "ab0000000001", "ts": "2026-12-24T23:00:00Z", "from": "alice", "text": "present"});
    std::fs::write(live_chat.join("ops.jsonl"), format!("{row}\n")).unwrap();
    let key_dir = state_root.join("chat-post-keys");
    std::fs::create_dir_all(&key_dir).unwrap();
    std::fs::write(
        key_dir.join("owner-ab0000000001.json"),
        serde_json::to_vec(&serde_json::json!({
            "v": 1,
            "key_hash": "a".repeat(64),
            "request_hash": "b".repeat(64),
            "prepared": {"room": "ops", "row": row, "sign_hex": ""},
            "committed": {"room": "ops", "row": row},
        }))
        .unwrap(),
    )
    .unwrap();

    let (mut out, mut err) = (Vec::new(), Vec::new());
    super::chat_key_audit(&global, now, &mut out, &mut err);
    let stdout = String::from_utf8_lossy(&out);
    let stderr = String::from_utf8_lossy(&err);
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
    assert!(stdout.contains("0 new keyed posts missing"), "stdout={stdout}");
    let saved: serde_json::Value = serde_json::from_slice(
        &std::fs::read(state_root.join(fleetd_chat::keyaudit::STATE_REL)).unwrap(),
    )
    .unwrap();
    assert_eq!(saved["missing_recent"], 0, "{saved}");
    assert_eq!(saved["checked_recent"], 1, "{saved}");
    let _ = std::fs::remove_dir_all(&global);
}

#[test]
fn owner_words_audit_retries_after_send_failure_and_falls_back_to_alerts() {
    let tmp = std::env::temp_dir().join(format!(
        "tick-ow-audit-retry-{}-{}",
        std::process::id(),
        fleetd_infra::time::unix_now_ns().unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    let home = tmp.join("u");
    let global = home.join(".fleet/_global");
    let state_root = global.join(crate::listen::DEFAULT_ROOT_DIR);
    std::fs::create_dir_all(&state_root).unwrap();
    // Blocking chat dir with a regular file forces post_machine_row to fail.
    let chat_blocker = state_root.join("chat");
    std::fs::write(&chat_blocker, "not a dir").unwrap();
    let claude_home = home.join(".claude");
    std::fs::write(
        global.join("settings.json"),
        serde_json::json!({"door.hook_homes": [claude_home.to_string_lossy()]}).to_string(),
    )
    .unwrap();

    let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
    let at_iso = fleetd_infra::time::UtcTimestamp::from_unix_parts(now as i64 - 30, 0)
        .unwrap()
        .format_utc_seconds();
    let secret = "synthetic-retry-secret-must-not-leak";
    let transcript = claude_home.join("projects/-p/sess-retry.jsonl");
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    std::fs::write(
        &transcript,
        format!(
            "{}\n",
            serde_json::json!({
                "type": "user", "isSidechain": false, "sessionId": "sess-retry", "promptId": "p-retry",
                "uuid": "ow-retry-1", "timestamp": at_iso, "origin": {"kind": "human"},
                "promptSource": "typed", "turnOrigin": "human",
                "message": {"role": "user", "content": secret},
            })
        ),
    )
    .unwrap();

    // Pass 1: send fails -> stamp must NOT be written.
    let (mut out1, mut err1) = (Vec::new(), Vec::new());
    super::owner_words_audit(&global, now, &mut out1, &mut err1);
    let stderr1 = String::from_utf8_lossy(&err1);
    assert!(stderr1.contains("did not send, kept for the next pass"), "stderr1={stderr1}");
    assert!(!global.join(super::OWNER_WORDS_AUDIT_STAMP_REL).exists(), "failed send must not stamp");

    // Unblock chat dir: pass 2 on the same day retries, lands in `alerts`, stamps, and leaks zero body text.
    std::fs::remove_file(&chat_blocker).unwrap();
    std::fs::create_dir_all(&chat_blocker).unwrap();
    let (mut out2, mut err2) = (Vec::new(), Vec::new());
    super::owner_words_audit(&global, now + 60.0, &mut out2, &mut err2);
    assert!(err2.is_empty(), "stderr2={}", String::from_utf8_lossy(&err2));
    let store = fleetd_chat::store::resolve_chat_store(&global, None);
    let alerts = fleetd_chat::read::read_room_all(&store, "alerts").unwrap_or_default();
    assert_eq!(alerts.len(), 1, "expected 1 alert row: {alerts:?}");
    let body = alerts[0].text.as_deref().unwrap_or_default();
    assert!(body.contains("1 missing") && body.contains("ow-retry-1") && body.contains(&at_iso), "body={body}");
    assert!(!body.contains(secret), "body leaked prompt text: {body}");
    assert!(global.join(super::OWNER_WORDS_AUDIT_STAMP_REL).exists(), "successful send must stamp");

    // Pass 3 one hour later: stamped -> skipped, no second alert.
    let (mut out3, mut err3) = (Vec::new(), Vec::new());
    super::owner_words_audit(&global, now + 3600.0, &mut out3, &mut err3);
    assert!(out3.is_empty() && err3.is_empty(), "same-day pass must be skipped");
    assert_eq!(fleetd_chat::read::read_room_all(&store, "alerts").unwrap_or_default().len(), 1);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn follower_settings_reads_prebuild_during_watch_rollback() {
    let tmp = std::env::temp_dir().join(format!("tick-prebuild-watch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    assert!(super::follower_settings(&tmp, 1_800_000_000).prebuild_during_watch, "shipped default is true");
    std::fs::write(tmp.join("settings.json"), r#"{"release.follow.prebuild_during_watch": false}"#).unwrap();
    assert!(!super::follower_settings(&tmp, 1_800_000_000).prebuild_during_watch, "canonical rollback false");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn follower_settings_reads_watch_cost_min_cores_override() {
    let tmp = std::env::temp_dir().join(format!("tick-watch-min-cores-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    assert_eq!(super::follower_settings(&tmp, 1_800_000_000).watch.cost.min_cores, 0.05);
    std::fs::write(tmp.join("settings.json"), r#"{"release.follow.watch_cost_min_cores": 0.25}"#).unwrap();
    assert_eq!(super::follower_settings(&tmp, 1_800_000_000).watch.cost.min_cores, 0.25);
    let _ = std::fs::remove_dir_all(&tmp);
}
