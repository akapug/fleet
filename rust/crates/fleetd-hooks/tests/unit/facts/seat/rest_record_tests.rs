use super::rest_sig;
use serde_json::{json, Map};

fn scratch(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("fleetd-hooks-rest-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_rest_fleet_seat_rest_writes_is_the_one_the_hooks_rest_reader_sees() {
    let global = scratch("seen");
    assert_eq!(rest_sig(&global, "Napper"), Ok(None), "no rest yet: nothing to hold");
    fleetd_seats::wake::rest::mark(&global, "napper", "lunch", "owner", "owner", None, 100.0).expect("the rest writes");
    assert!(matches!(rest_sig(&global, "Napper"), Ok(Some(_))), "the hooks' rest reader must see the rest fleet seat rest wrote");
    let _ = std::fs::remove_dir_all(&global);
}

#[test]
fn rest_sig_at_changes_when_relaunch_queue_appears_changes_or_clears() {
    use fleetd_seats::relaunchqueue as rq;
    let global = scratch("relaunch-sig");
    let front = global.join("fleetd-front");
    let seats = front.join("seats");
    std::fs::create_dir_all(&seats).unwrap();
    assert_eq!(super::rest_sig_at(&global, &front, "alice"), Ok(None));

    let mut doc = rq::record("alice", &["alice".into()], "alice", "2026-12-25T05:00:00Z", "p", "/exit", &std::collections::BTreeMap::new(), false);
    rq::write(&seats, "alice", &doc).unwrap();
    let sig1 = super::rest_sig_at(&global, &front, "alice").unwrap();
    assert!(sig1.as_deref().is_some_and(|s| s.starts_with("q:")), "{sig1:?}");

    doc.insert(rq::TAKEN_BACK.into(), json!(123.0));
    rq::write(&seats, "alice", &doc).unwrap();
    let sig2 = super::rest_sig_at(&global, &front, "alice").unwrap();
    assert_ne!(sig2, sig1, "modifying the queue must invalidate chat_delivery.ts quiet cache");

    rq::remove(&seats, "alice");
    assert_eq!(super::rest_sig_at(&global, &front, "alice"), Ok(None));
    let _ = std::fs::remove_dir_all(&global);
}

/// The hook engine's own state root is its journal, not the seat register: once the front binds its root,
/// `seat.record` and `seat.names` read the register there and never the hook root's stale mirror.
#[test]
fn seat_record_and_names_read_the_front_register_when_roots_split() {
    let global = scratch("front-register");
    let hooks = global.join(".state/hooks");
    let front = global.join("fleetd-front");
    std::fs::create_dir_all(hooks.join("seats")).unwrap();
    std::fs::create_dir_all(front.join("seats")).unwrap();
    let front_register = fleetd_seats::record::Register::new(front.join("seats"), global.join("seats")).with_global_dir(global.clone());
    let mut front_record = Map::new();
    front_record.insert("harness".to_owned(), json!("vendor-cli"));
    front_record.insert("family".to_owned(), json!("devin"));
    fleetd_seats::record::put_map(&front_register, "front-seat", &mut front_record).unwrap();
    let hooks_register = fleetd_seats::record::Register::new(hooks.join("seats"), global.join("seats")).with_global_dir(global.clone());
    let mut stale_record = Map::new();
    stale_record.insert("harness".to_owned(), json!("claude-proxy"));
    fleetd_seats::record::put_map(&hooks_register, "stale-only", &mut stale_record).unwrap();
    let fallback = std::sync::Arc::new(std::sync::OnceLock::new());
    fallback.set(front).unwrap();
    let ctx = crate::facts::LiveFactContext::new(
        global.clone(),
        hooks,
        crate::facts::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &crate::Object::new(), None),
        crate::Object::new(),
        std::collections::BTreeMap::new(),
        std::collections::BTreeMap::new(),
        crate::facts::FactCaps::default(),
        None,
    )
    .with_fallback_root(fallback);
    let record = super::read_seat_record(&ctx, &serde_json::json!("front-seat")).expect("seat.record answers");
    assert_eq!(record["harness"], serde_json::json!("vendor-cli"), "the front register's record answers: {record}");
    assert_eq!(super::read_seat_record(&ctx, &serde_json::json!("stale-only")), Ok(serde_json::Value::Null));
    assert_eq!(super::read_seat_names(&ctx, &serde_json::Value::Null), Ok(serde_json::json!(["front-seat"])));
    let _ = std::fs::remove_dir_all(&global);
}

#[test]
fn roster_seat_does_not_reread_settled_roster_and_invalidates_on_change() {
    let dir = scratch("roster-seat-speed");
    let pad = "p".repeat(1_800);
    let mut map = serde_json::Map::new();
    for i in 0..60 {
        let sid = format!("sess-{i:04}");
        map.insert(
            format!("seat-{i:02}"),
            serde_json::json!({
                "session": sid,
                "sessions": [sid, format!("hist-{i:04}")],
                "pad": pad,
            }),
        );
    }
    let roster_path = dir.join(".roster.json");
    std::fs::write(&roster_path, serde_json::to_string_pretty(&serde_json::Value::Object(map.clone())).unwrap()).unwrap();
    let clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

    assert_eq!(super::roster_seat(&dir, "sess-0005").as_deref(), Some("seat-05"));
    assert_eq!(super::roster_seat(&dir, "hist-0005").as_deref(), Some("seat-05"));
    assert_eq!(super::roster_seat(&dir, "unknown-sess"), None);

    let rchar = || -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .expect("/proc/thread-self/io")
            .lines()
            .find_map(|l| l.strip_prefix("rchar:"))
            .and_then(|v| v.trim().parse().ok())
            .expect("rchar")
    };
    let b0 = rchar();
    for _ in 0..20 {
        assert_eq!(super::roster_seat(&dir, "sess-0005").as_deref(), Some("seat-05"));
        assert_eq!(super::roster_seat(&dir, "hist-0005").as_deref(), Some("seat-05"));
    }
    let delta = rchar() - b0;
    assert!(
        delta < 32_000,
        "40x roster_seat on settled 120 KB roster read {delta} bytes (expected < 32 KB; uncached reads > 4.8 MB)"
    );

    // Mutate roster and confirm immediate invalidation (current beats historical, tie by sorted seat name).
    drop(clk);
    map.insert("seat-00".into(), serde_json::json!({ "session": "shared", "sessions": ["shared"] }));
    map.insert("seat-99".into(), serde_json::json!({ "session": "other", "sessions": ["shared"] }));
    let tmp = dir.join(".roster.json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&serde_json::Value::Object(map)).unwrap()).unwrap();
    std::fs::rename(&tmp, &roster_path).unwrap();
    assert_eq!(super::roster_seat(&dir, "shared").as_deref(), Some("seat-00"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn seat_name_validation_and_path_joins_refuse_dots_slashes_and_empty_keeper() {
    for bad in ["", ".", "..", ".keeper", "..keeper", "...keeper", "a/b", "../x"] {
        assert_eq!(super::valid_chat_name(bad), None, "valid_chat_name({bad:?}) must refuse");
    }
    assert_eq!(super::valid_chat_name("alpha.keeper").as_deref(), Some("alpha"));
    assert_eq!(super::valid_chat_name(".hidden-ok").as_deref(), Some(".hidden-ok"));

    let global = scratch("seat-join-escape");
    let rest_dir = fleetd_seats::lifecycle::rest_dir(&global);
    std::fs::create_dir_all(&rest_dir).unwrap();
    std::fs::write(global.join(".state/escape.json"), "{}").unwrap();
    std::fs::write(rest_dir.join("...json"), "{}").unwrap();
    assert_eq!(rest_sig(&global, "../escape"), Ok(None), "rest_sig must refuse path traversal");
    assert_eq!(rest_sig(&global, ".."), Ok(None), "rest_sig must refuse dotdot");

    let state_root = global.join("state");
    std::fs::create_dir_all(state_root.join("seats")).unwrap();
    std::fs::write(state_root.join("escape.json"), r#"{"leaked":true}"#).unwrap();
    std::fs::write(state_root.join("seats/...json"), r#"{"leaked":true}"#).unwrap();
    let ctx = crate::facts::LiveFactContext::new(
        global.clone(),
        state_root,
        crate::facts::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &crate::Object::new(), None),
        crate::Object::new(),
        std::collections::BTreeMap::new(),
        std::collections::BTreeMap::new(),
        crate::facts::FactCaps::default(),
        None,
    );
    for bad in ["../escape", "..", "."] {
        assert_eq!(
            super::read_seat_record(&ctx, &serde_json::json!(bad)),
            Ok(serde_json::Value::Null),
            "read_seat_record({bad:?}) must refuse traversal and dot names"
        );
    }
    let _ = std::fs::remove_dir_all(&global);
}

#[test]
fn state_session_saecho_and_seat_of_reject_path_traversal_and_symlinks() {
    let dir = scratch("path-guard");
    let global = dir.join("global");
    let state = dir.join("state");
    std::fs::create_dir_all(global.join(".state/saecho")).unwrap();
    std::fs::create_dir_all(state.join("sessions")).unwrap();
    std::fs::create_dir_all(state.join("session-state/my-rule")).unwrap();

    // Write a decoy file outside .state/saecho and sessions/ that traversal would hit.
    std::fs::write(global.join(".state/escape.cursor"), "999999\n").unwrap();
    std::fs::write(state.join("escape.json"), r#"{"seat":"leaked"}"#).unwrap();
    std::fs::write(state.join("session-state/my-rule/s1.json"), r#"{"version":3,"state":"ok"}"#).unwrap();

    let transcript = dir.join("t.jsonl");
    std::fs::write(&transcript, "a\nb\nc\n").unwrap();
    let sym_transcript = dir.join("t-link.jsonl");
    std::os::unix::fs::symlink(&transcript, &sym_transcript).unwrap();

    // seat_of must reject traversal in session id.
    let empty_env = std::collections::BTreeMap::new();
    assert_eq!(super::seat_of(None, &empty_env, Some("../escape"), &state, &dir.join("chat"), &global, &state), None);

    let make_ctx = |sid: &str, tpath: &std::path::Path| {
        let mut payload = serde_json::Map::new();
        payload.insert("session_id".into(), serde_json::json!(sid));
        payload.insert("transcript_path".into(), serde_json::json!(tpath.to_string_lossy()));
        let scalars = crate::facts::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, None);
        crate::facts::LiveFactContext::new(
            global.clone(),
            state.clone(),
            scalars,
            payload,
            std::collections::BTreeMap::new(),
            std::collections::BTreeMap::new(),
            crate::facts::FactCaps::default(),
            None,
        )
    };

    // state.session rejects traversal rule ids and serves normal rule ids.
    let ctx_ok = make_ctx("s1", &transcript);
    for bad_rule in ["..", ".", "../escape", "a/b", "/etc", "a\\b"] {
        assert!(
            super::read_state_session(&ctx_ok, &serde_json::json!(bad_rule)).is_err(),
            "must reject traversal rule id {bad_rule:?}"
        );
    }
    let ok_state = super::read_state_session(&ctx_ok, &serde_json::json!("my-rule")).unwrap();
    assert_eq!(ok_state["version"], 3);
    assert_eq!(ok_state["state"], "ok");

    // saecho.pending: see saecho_pending_reads_the_sweeps_transcript_and_cursor (it reads what the sweep reads).

    let _ = std::fs::remove_dir_all(&dir);
}

/// saecho.pending answers from what the sweep reads: the same approved transcript (a regular-file alias resolves as the sweep resolves it) and the sweep's own cursor in the chat dir it is handed; a FIFO or a directory reads zero without blocking.
#[test]
fn saecho_pending_reads_the_sweeps_transcript_and_cursor() {
    let dir = scratch("saecho-shared");
    let global = dir.join("global");
    let chat = dir.join("chat");
    std::fs::create_dir_all(global.join(".state")).unwrap();
    std::fs::create_dir_all(&chat).unwrap();
    let real = dir.join("real-agent.jsonl");
    std::fs::write(&real, "a\nb\nc\n").unwrap();
    let alias = dir.join("agent-ag1.jsonl");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let pending = |atpath: &std::path::Path| {
        let mut payload = serde_json::Map::new();
        payload.insert("session_id".into(), serde_json::json!("s1"));
        payload.insert("agent_id".into(), serde_json::json!("ag1"));
        payload.insert("agent_transcript_path".into(), serde_json::json!(atpath.to_string_lossy()));
        let scalars = crate::facts::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, None);
        let ctx = crate::facts::LiveFactContext::new(
            global.clone(),
            dir.join("state"),
            scalars,
            payload,
            std::collections::BTreeMap::new(),
            std::collections::BTreeMap::new(),
            crate::facts::FactCaps::default(),
            None,
        );
        super::read_saecho_pending(&ctx, &serde_json::json!(chat.to_string_lossy())).unwrap()["lines"].clone()
    };
    let sweep = || crate::settle::lifecycle::saecho_sweep(&chat, "ag1", "s1", None, Some(alias.to_str().unwrap()), "seat-a").unwrap();
    assert_eq!(pending(&alias), 3, "a regular transcript alias the sweep accepts must not read as zero");
    sweep();
    assert_eq!(pending(&alias), 0, "pending reads the cursor the sweep wrote");
    let mut f = std::fs::OpenOptions::new().append(true).open(&real).unwrap();
    std::io::Write::write_all(&mut f, b"d\n").unwrap();
    assert_eq!(pending(&alias), 1, "a line past the sweep's cursor is pending");
    sweep();
    // The first unread row crosses the former 256 KiB limit; its newline, not just its bytes, makes it pending.
    let row = serde_json::json!({"data": "x".repeat(300 << 10)}).to_string();
    std::io::Write::write_all(&mut f, row.as_bytes()).unwrap();
    assert_eq!(pending(&alias), 0, "a partial row is not pending");
    std::io::Write::write_all(&mut f, b"\n").unwrap();
    assert_eq!(pending(&alias), 1, "the sweep can consume the complete large row");
    sweep();
    assert_eq!(pending(&alias), 0, "the sweep consumed exactly the large row");
    let fifo = dir.join("fifo.jsonl");
    assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
    assert_eq!(pending(&fifo), 0, "a FIFO reads zero without blocking");
    assert_eq!(pending(&dir), 0, "a directory reads zero");
    let _ = std::fs::remove_dir_all(&dir);
}
