use super::*;

#[test]
fn prompt_census_cache_never_trusts_a_stamp_it_cached_inside_the_racy_window() {
    let dir = std::env::temp_dir().join(format!("g5-prompt-census-racy-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("prompt-census.json");
    let old = "{\"v\": 1, \"turns\": 7, \"df\": {\"oldword\": 3}}\n";
    let new = "{\"v\": 1, \"turns\": 8, \"df\": {\"newword\": 4}}\n";
    assert_eq!(old.len(), new.len());
    fs::write(&path, new).unwrap();
    let stamp = FileStamp::of_file(&path).unwrap();
    put_prompt_census_cache(path.clone(), stamp, old.as_bytes(), 7, BTreeMap::from([("oldword".to_owned(), 3)]));
    let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
    let (turns, df) = census_read_cached(&path);
    assert_eq!(turns, 8, "a stamp cached inside the racy window answered held counts: {df:?}");
    assert_eq!(df.get("newword"), Some(&4));
    assert!(!df.contains_key("oldword"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn parse_iso_utc_epoch_and_classify_arrival_do_not_panic_on_extreme_years() {
    assert!(parse_iso_utc_epoch("2026-12-10T00:00:00Z").is_some());
    assert!(parse_iso_utc_epoch("999999999999999-01-01T00:00:00Z").is_none());
    assert!(parse_iso_utc_epoch("-9223372036854775808-01-01T00:00:00Z").is_none());
    let prompt = "<task-notification><event>[fleet chat main\u{2192}seat @999999999999999-01-01T00:00:00Z] peer: hi</event></task-notification>";
    let arrival = classify_arrival(prompt, None, 1_800_000_000.0);
    assert_eq!(arrival.kind, PEER);
}

#[test]
fn a_wrapped_ring_reads_as_its_rows() {
    let ring = "[fleet chat \u{2192} seat @2026-12-25T09:00:00Z] peer: (a peer seat, not the owner) @seat please\n\
                    | [fleet chat \u{2192} seat @2026-12-25T09:00:00Z] owner: read this\n\
                    [fleet chat \u{2192} seat @2026-12-25T09:01:00Z] other: hi\n\
                    (+2 waiting \u{2014} fleet chat read --id 0a,0b)";
    let prompt = format!("<task-notification><event>{ring}</event></task-notification>");
    let (authors, _, _, waiting) = wake_rows(&prompt);
    assert_eq!((authors.as_slice(), waiting), (["peer".to_string(), "other".into()].as_slice(), true));
    let rows = woken_rows(&prompt);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows[0].1.ends_with("@seat please [fleet chat \u{2192} seat @2026-12-25T09:00:00Z] owner: read this"), "{rows:?}");
    let quiet = format!("<task-notification><event>{}</event></task-notification>", ring.lines().take(2).collect::<Vec<_>>().join("\n"));
    assert_eq!(wake_rows(&quiet).2, 0, "a further line is not another monitor's line");
}

#[test]
fn seen_save_and_record_saturate_extreme_turn_and_line_bounds() {
    let dir = std::env::temp_dir().join(format!("g5-prompt-w4-turn-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let seen_dir = dir.join(".state/inject-seen");
    fs::create_dir_all(&seen_dir).unwrap();

    let mut st = SeenState::fresh();
    st.turn = i64::MAX;
    st.lines.insert("fp1".to_string(), (0, i64::MIN));
    seen_save(&seen_dir, "overflow-lines", &st, "2026-12-10T00:00:00Z");

    let max_path = seen_dir.join(format!("{}.json", fleetd_infra::text::pk_slug("max-turn-sess", 60)));
    let doc = json!({ "v": 1, "turn": i64::MAX, "fired": {} });
    fs::write(&max_path, doc.to_string()).unwrap();

    let settings = BTreeMap::new();
    let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
    let mut payload = Map::new();
    payload.insert("session_id".into(), json!("max-turn-sess"));
    payload.insert("prompt".into(), json!("hello world"));
    let settlement = Settlement {
        call_id: "c1".into(),
        event: crate::Event::UserPromptSubmit,
        payload: payload.into(),
        action: String::new(),
        stderr: String::new(),
        exit: 0,
        denied: false,
        at: 1_800_000_000.0,
        after: Vec::new(),
        friction: super::super::friction::Tally::default(),
        chat_name: None,
        chat_dir: None,
        canonical: None,
        held_notes: Vec::new(),
    };
    record(&env, &settlement);
    assert_eq!(seen_load(&seen_dir, "max-turn-sess").turn, i64::MAX);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn append_rotating_refuses_fifo_with_open_reader() {
    let dir = std::env::temp_dir().join(format!("g5-prompt-w4-fifo-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let fifo = dir.join("ledger.jsonl");
    assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
    let mut rw = OpenOptions::new().read(true).write(true).open(&fifo).unwrap();
    append_rotating(&fifo, b"LEAKED\n", 1024, None);
    rw.write_all(b"END").unwrap();
    use std::io::Read as _;
    let mut buf = [0u8; 32];
    let n = rw.read(&mut buf).unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(&buf[..n], b"END", "append_rotating must not write ledger bytes into a FIFO");
}

#[test]
fn a_delivered_note_is_read_back_whole_from_its_answer() {
    let note = "red: module::same at a.rs:1:2\n  left: 1\n  right: 2";
    let action = |context: &str| json!({"hookSpecificOutput": {"additionalContext": context, "hookEventName": "PostToolUse"}}).to_string();
    for context in [note.to_string(), format!("[fleet] another note\n{note}\n[fleet] and one after it")] {
        assert_eq!(delivered_note(&action(&context)).as_deref(), Some(note));
    }
    assert_eq!(delivered_note(&action("[fleet] no failure, though red: is said here")), None);
    assert_eq!(delivered_note("red: not an answer"), None);
}

#[test]
fn record_agy_wake_clears_pending_reset_only_when_reset_seen_is_true_and_preserves_slow_writer_guard() {
    let dir = std::env::temp_dir().join(format!("g5-prompt-agy-reset-orphan-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let seen_dir = dir.join(".state/inject-seen");
    fs::create_dir_all(&seen_dir).unwrap();

    let settings = BTreeMap::new();
    let sid = "agy-reset-unit";
    let slug = fleetd_infra::text::pk_slug(sid, 60);
    let seen_path = seen_dir.join(format!("{slug}.json"));
    let reset_path = seen_path.with_extension("json.reset");

    let wake: crate::chains::WakePinned = (
        "PREMISE rule-01: verify ground truth".to_string(),
        crate::pinned::PinnedAdmission {
            plan: Vec::new(),
            lines: vec!["PREMISE rule-01: verify ground truth".to_string()],
            ids: vec!["rule-01".to_string()],
            dropped: Vec::new(),
            dropped_ids: Vec::new(),
            used: 36,
            budget: 8192,
            footer: None,
            who: Vec::new(),
            who_bytes: 0,
            who_fits: true,
            who_cap: 0,
            by_prompt: false,
            extra: BTreeMap::new(),
        },
        1,
        None,
    );
    let rec = AgyWakeRecord {
        global_dir: &dir,
        settings: &settings,
        home: None,
        session: sid,
        wake: &wake,
        began: Instant::now(),
    };

    // 1. reset_seen == true: clears pre-existing .json.reset under the seen lock and restores suppression.
    let mut old = SeenState::fresh();
    old.turn = 5;
    old.pinned = Some("olddigest0000000".to_string());
    old.pinned_turn = Some(5);
    old.pinned_checkpoint = Some(10);
    seen_save(&seen_dir, sid, &old, "2026-12-21T00:00:00Z");
    fs::write(&reset_path, b"").unwrap();
    assert!(crate::sessionstart::reset_pending(&seen_path));

    let cp20 = Some(crate::adapters::AgyTranscriptCheckpoint::Read {
        latest_checkpoint: Some(20),
        latest_step: Some(25),
        earliest_step: Some(1),
        truncated: false,
    });
    record_agy_wake(&rec, "newdigest1234567", cp20, true);
    assert!(
        !crate::sessionstart::reset_pending(&seen_path),
        "record_agy_wake(..., reset_seen=true) must remove pending .json.reset under lock"
    );
    let heard = heard_pinned(&seen_dir, sid)
        .expect("heard_pinned must read freshly saved seen file")
        .expect("heard_pinned must not be suppressed by an orphaned .json.reset");
    assert!(heard.is_fresh("newdigest1234567", Cadence { turns: 0, notices: 24 }, false));
    assert!(heard.pinned_checkpoint_covered(20));

    // 2. Slow-writer race guard (reset_seen == false / seen_save): a pending .json.reset dropped after
    //    seen_load must NOT be cleared by seen_save so the next post-compact wake still re-delivers.
    fs::write(&reset_path, b"").unwrap();
    let mut stale = SeenState::fresh();
    stale.turn = 6;
    stale.pinned = Some("staledigest00000".to_string());
    stale.pinned_turn = Some(6);
    seen_save(&seen_dir, sid, &stale, "2026-12-21T00:00:30Z");
    assert!(
        crate::sessionstart::reset_pending(&seen_path),
        "seen_save (reset_seen=false write path) must preserve pending .json.reset for slow-writer race guard"
    );
    assert!(
        heard_pinned(&seen_dir, sid).expect("heard_pinned ok").is_none(),
        "pending .json.reset must keep heard_pinned fresh/absent after slow pre-compact write"
    );

    // 3. Symlink safety: a symlink at .json.reset is never treated as a regular pending reset or followed.
    fs::remove_file(&reset_path).unwrap();
    let sentinel = dir.join("outside-sentinel.txt");
    fs::write(&sentinel, b"do-not-touch").unwrap();
    std::os::unix::fs::symlink(&sentinel, &reset_path).unwrap();
    let cp21 = Some(crate::adapters::AgyTranscriptCheckpoint::Read {
        latest_checkpoint: Some(21),
        latest_step: Some(26),
        earliest_step: Some(1),
        truncated: false,
    });
    record_agy_wake(&rec, "newdigest1234567", cp21, true);
    assert_eq!(fs::read(&sentinel).unwrap(), b"do-not-touch");
    let heard2 = heard_pinned(&seen_dir, sid)
        .expect("heard_pinned ok")
        .expect("seen file updated");
    assert!(heard2.pinned_checkpoint_covered(21));

    let _ = fs::remove_dir_all(&dir);
}

/// danger: reached-people: PostToolUse deliver_post_compact_rules_on_tool calls is_post_compact_epoch and heard_pinned uncached on every tool call
#[test]
fn post_compact_epoch_and_heard_pinned_read_zero_bytes_when_settled() {
    let dir = std::env::temp_dir().join(format!(
        "g5-prompt-seen-cache-{}-{}",
        std::process::id(),
        fleetd_infra::time::unix_now_ns().unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let sid = "sess-settled-seen";
    let slug = fleetd_infra::text::pk_slug(sid, 60);
    let epoch_path = dir.join(format!("{slug}.json.epoch"));
    let seen_path = dir.join(format!("{slug}.json"));
    fs::write(&epoch_path, json!({"source": "compact", "vouch": "vouched"}).to_string()).unwrap();
    let mut fired = Map::new();
    for i in 0..300 {
        fired.insert(format!("rule:{i:03}"), json!(["fp".repeat(16), i]));
    }
    fs::write(
        &seen_path,
        json!({
            "v": 1,
            "turn": 12,
            "pinned": "abcdef0123456789",
            "pinned_turn": 10,
            "fired": fired,
        })
        .to_string(),
    )
    .unwrap();
    assert!(fs::metadata(&seen_path).unwrap().len() > 12 * 1024);

    let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
    assert!(is_post_compact_epoch(&dir, sid));
    assert!(heard_pinned(&dir, sid).unwrap().is_some());

    let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
    for _ in 0..10 {
        assert!(is_post_compact_epoch(&dir, sid));
        assert!(heard_pinned(&dir, sid).unwrap().is_some());
    }
    let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
    let _ = fs::remove_dir_all(&dir);
    assert!(
        delta < 2048,
        "10 settled is_post_compact_epoch + heard_pinned calls must read < 2 KiB, read {delta} B"
    );
}
