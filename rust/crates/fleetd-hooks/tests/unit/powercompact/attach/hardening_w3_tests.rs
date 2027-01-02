use super::*;
use std::fs::OpenOptions;
use std::os::unix::fs::symlink;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;

fn fresh_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("g5-pc-attach-w3-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

// danger: lost-data: the line that says what the seat is, or a reply mark, pushes one of the owner's words out of the carry.
#[test]
fn what_the_seat_is_and_the_marks_never_displace_an_owner_word_in_the_agy_carry() {
    let dir = fresh_dir("agy-what");
    let words = |marked: bool| -> Vec<OwnerWord> {
        (0..12)
            .filter_map(|i| {
                let mut row = json!({"id": format!("w{i:02}"), "ts": "2026-12-03T12:00:00Z", "text": format!("word number {i:02} {}", "far ".repeat(20))});
                if marked { row["reply"] = json!({"at": "2026-12-03T12:00:09Z"}); }
                OwnerWord::of_row(&row)
            })
            .collect()
    };
    let (bare, marked) = (words(false), words(true));
    let what = "[fleet seat] You orchestrate up to 6 helpers.";
    let held = |block: &str| bare.iter().filter(|w| block.contains(&w.text)).count();
    let (mut all_three, mut filed) = (false, false);
    for cap in (600..2600).step_by(10) {
        // The file's path takes room in the block, so the two names are of one length.
        let (plain, both) = (dir.join(format!("bare-{cap}")), dir.join(format!("both-{cap}")));
        let alone = render_agy_carry("s", 7, "abc", &bare, cap, &plain);
        let block = agy_block("s", 7, "abc", &marked, Some(what), cap, &both);
        assert!(block.len() <= cap, "cap {cap}: {} bytes\n{block}", block.len());
        assert_eq!(held(&block), held(&alone), "cap {cap}: an owner word was pushed out\n{block}");
        if block.contains(what) {
            all_three |= block.contains(" [answered 2026-12-03 4:00am PT]");
        } else if held(&block) < bare.len() {
            assert!(fs::read_to_string(&both).unwrap().ends_with(what), "cap {cap}: neither the block nor its file says it");
            filed = true;
        }
    }
    assert!(all_three && filed, "{all_three} {filed}");
    let block = agy_block("s", 7, "abc", &marked, Some(what), 0, &dir.join("none"));
    assert!(held(&block) == 12 && block.contains(what) && block.matches(" [answered 2026-12-03 4:00am PT]").count() == 12, "{block}");
    let _ = fs::remove_dir_all(&dir);
}

fn run_no_block_on_fifo<T, F>(fifo: &Path, label: &str, f: F) -> T
where
    T: Send + 'static,
    F: FnOnce(String) -> T + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let path_str = fifo.to_string_lossy().into_owned();
    let handle = std::thread::spawn(move || {
        let _ = tx.send(f(path_str));
    });
    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(val) => {
            let _ = handle.join();
            val
        }
        Err(_) => {
            let _ = OpenOptions::new().write(true).open(fifo);
            let _ = handle.join();
            panic!("{label} blocked on FIFO");
        }
    }
}

#[test]
fn transcript_readers_do_not_block_on_fifo_and_follow_regular_symlink() {
    let dir = fresh_dir("fifo");
    let fifo = dir.join("transcript.jsonl");
    assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());

    let obs = run_no_block_on_fifo(&fifo, "open_obligations", |p| open_obligations(&p, 4096));
    assert!(obs.is_empty());

    let dir_tail = dir.clone();
    let tail = run_no_block_on_fifo(&fifo, "recent_tail", move |p| {
        let settings = BTreeMap::new();
        let knobs = Knobs::new(&dir_tail, &settings);
        recent_tail(&knobs, &p, 600, 1_700_000_000.0, 16, None)
    });
    assert!(tail.is_empty());

    let dir_since = dir.clone();
    let since_none = run_no_block_on_fifo(&fifo, "since", move |p| {
        let settings = BTreeMap::new();
        let knobs = Knobs::new(&dir_since, &settings);
        let mut manifest = Map::new();
        manifest.insert("transcript_size".into(), json!(100));
        manifest.insert(
            "transcript_cursor".into(),
            json!({"offset": 0, "dev": 1, "ino": 1, "anchor": ""}),
        );
        since(&knobs, &manifest, &p, 1_700_000_000.0, &mut Vec::new()).is_none()
    });
    assert!(since_none);

    // Symlink to a regular transcript file must still read obligations.
    let regular = dir.join("real.jsonl");
    let line = json!({"type": "obligation", "id": "ob-1", "revision": 1, "state": "open", "text": "finish audit"}).to_string();
    fs::write(&regular, format!("{line}\n")).unwrap();
    let link = dir.join("link.jsonl");
    symlink(&regular, &link).unwrap();
    let got = open_obligations(&link.to_string_lossy(), 4096);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].get("id").and_then(Value::as_str), Some("ob-1"));
}

// danger: lost-data: an inbound ask vanishes at a fold, or an unrelated seat gets it.
#[test]
fn pending_carry_folds_only_inbound_asks_without_acknowledging() {
    use std::io::Write as _;
    let dir = fresh_dir("pending-carry");
    let chat = dir.join("chat");
    let store = fleetd_chat::store::ChatStore::new(&chat, &dir);
    store.ensure_dirs().unwrap();
    let at = now();
    fs::write(chat.join(".roster.json"), json!({"seat-a":{"last_seen":at},"peer-b":{"last_seen":at},"peer-c":{"last_seen":at}}).to_string()).unwrap();
    let ts = fleetd_chat::store::format_unix_ts(at as u64 - 3600);
    for (id, from, to, ask) in [("aaaaaaaaaaaa", "peer-b", "seat-a", "verify the bridge"),
                                ("bbbbbbbbbbbb", "seat-a", "peer-c", "outgoing"),
                                ("cccccccccccc", "peer-b", "peer-c", "foreign")] {
        let row = json!({"id":id, "from":from, "to":[to], "room":"gate", "ts":ts,
                         "text":format!("@{to} [ACT] {ask} {} hidden-end", "x".repeat(500))});
        store.append_row("gate", &serde_json::from_value(row).unwrap()).unwrap();
    }
    let settings = BTreeMap::from([("powercompact.enabled".into(), json!(true))]);
    let env = BTreeMap::from([("FLEET_POWER_COMPACT".into(), "1".into()), ("FLEET_CHAT_DIR".into(), chat.display().to_string())]);
    let knobs = Knobs::new(&dir, &settings);
    let mut empty = Vec::new();
    assert!(append_pending(&knobs, &env, "peer-b", &mut empty, 8, 420).known, "verified empty inbox");
    assert!(empty.is_empty());
    assert!(!append_pending(&knobs, &env, "absent", &mut empty, 8, 420).known, "unknown seat");
    assert!(append_pending(&knobs, &env, "seat-a", &mut empty, 0, 420).known, "a display cap is not a read fault");
    assert!(empty.is_empty());
    let tx = dir.join("pending.jsonl");
    fs::write(&tx, "{\"type\":\"promise\",\"id\":\"typed-1\",\"revision\":1,\"state\":\"open\",\"text\":\"typed obligation\"}\n").unwrap();
    let payload = serde_json::from_value(json!({"source":"compact", "session_id":"pending", "transcript_path":tx})).unwrap();
    let (_, effect) = precompact(&dir, &settings, &env, &payload, Some("seat-a"), false);
    let effect = effect.unwrap();
    assert!(settle_precompact(&dir, &settings, &effect));
    writeln!(OpenOptions::new().append(true).open(&tx).unwrap(), "{}", json!({"type":"system","subtype":"compact_boundary"})).unwrap();
    let caller = super::CallerSeat::Seat(Some("seat-a".into()));
    let got = fold_carry(&dir, &settings, &env, &payload, &caller, "", Some(&chat), None, None, None, 0, Some(now()), &[], None).unwrap().unwrap();
    assert!(got.text.contains("typed-1"), "{}", got.text);
    assert!(got.text.contains("aaaaaaaaaaaa") && got.text.contains("verify the bridge"), "{}", got.text);
    // Outgoing rows may independently appear under DELEGATED RESULTS.
    assert_eq!(effect.args["capture"]["obligations"].as_array().unwrap().len(), 2);
    assert!(!got.text.contains("cccccccccccc") && !got.text.contains("hidden-end"));
    assert_eq!(effect.args["capture"]["open_obligations_known"], true);
    let cfg = fleetd_chat::settings::Settings::new(&dir);
    let pending = fleetd_chat::pending::Pending { store: &store, settings: &cfg };
    assert_eq!(pending.comms_owed_rows("seat-a").unwrap().0, 1);
    fs::remove_dir_all(dir).unwrap();
}

// danger: lost-data: a question arriving while the summary is being made never reaches the waking seat.
#[test]
fn pending_carry_refreshes_at_the_boundary_without_promoting_a_stale_manifest() {
    use std::io::Write as _;
    for label in ["now", "late", "offline", "empty", "typed"] {
        let aged = matches!(label, "late" | "typed");
        let readable = label != "offline";
        let dir = fresh_dir(label);
        let chat = dir.join("chat");
        let store = fleetd_chat::store::ChatStore::new(&chat, &dir);
        store.ensure_dirs().unwrap();
        let at = now();
        let roster = chat.join(".roster.json");
        fs::write(&roster, json!({"seat-a":{"last_seen":at},"peer-b":{"last_seen":at}}).to_string()).unwrap();
        let post = |id: &str| {
            let row = json!({"id":id, "from":"peer-b", "to":["seat-a"], "room":"gate",
                "ts":fleetd_chat::store::format_unix_ts(at as u64 - 60), "text":"@seat-a [ACT] check the bridge"});
            store.append_row("gate", &serde_json::from_value(row).unwrap()).unwrap();
        };
        post("aaaaaaaaaaaa");
        let settings = BTreeMap::from([("powercompact.enabled".into(), json!(true))]);
        let env = BTreeMap::from([("FLEET_POWER_COMPACT".into(), "1".into()), ("FLEET_CHAT_DIR".into(), chat.display().to_string())]);
        let tx = dir.join("ask.jsonl");
        let first = if label == "typed" {
            json!({"type":"promise", "id":"typed-1", "revision":1, "state":"open", "text":"finish review"})
        } else { json!({"type":"system"}) };
        fs::write(&tx, format!("{first}\n")).unwrap();
        let payload = serde_json::from_value(json!({"source":"compact", "session_id":label, "transcript_path":tx})).unwrap();
        let (_, effect) = precompact(&dir, &settings, &env, &payload, Some("seat-a"), false);
        let effect = effect.unwrap();
        assert_eq!(effect.args["capture"]["obligations"].as_array().unwrap().last().unwrap()["id"], "aaaaaaaaaaaa");
        assert!(settle_precompact(&dir, &settings, &effect));
        if aged {
            let path = manifest_path(&dir, label);
            let mut m = read_doc(&path);
            m.insert("captured_at".into(), json!(at - Knobs::new(&dir, &settings).stale_manifest_s() - 60.0));
            fs::write(path, serde_json::to_vec(&m).unwrap()).unwrap();
        }
        let ack = json!({"row":"aaaaaaaaaaaa", "seat":"seat-a", "state":"done", "ts":fleetd_chat::store::format_unix_ts(at as u64)});
        fs::create_dir_all(store.ack_path("gate").parent().unwrap()).unwrap();
        fs::write(store.ack_path("gate"), format!("{ack}\n")).unwrap();
        if !matches!(label, "empty" | "typed") { post("bbbbbbbbbbbb"); }
        if !readable { fs::remove_file(&roster).unwrap(); }
        writeln!(OpenOptions::new().append(true).open(&tx).unwrap(), "{}", json!({"type":"system","subtype":"compact_boundary"})).unwrap();
        let caller = super::CallerSeat::Seat(Some("seat-a".into()));
        let got = fold_carry(&dir, &settings, &env, &payload, &caller, "", Some(&chat), None, None, None, 0, Some(now()), &[], None).unwrap().unwrap();
        let score = &got.score.as_ref().unwrap().args["row"];
        assert_eq!(score["status"], if aged { "stale" } else { "ok" });
        if !readable {
            assert!(got.text.contains("could not be refreshed") && got.text.contains("aaaaaaaaaaaa rev=chat"));
        } else if matches!(label, "empty" | "typed") {
            assert!(!got.text.contains("rev=chat") && !got.text.contains("Pending chat:"));
            assert_eq!(got.text.contains("typed-1"), label == "typed");
            assert_eq!(score["fidelity"]["obligations_total"], usize::from(label == "typed"));
        } else {
            assert!(got.text.contains("bbbbbbbbbbbb rev=chat") && !got.text.contains("aaaaaaaaaaaa rev=chat"), "{label}: {}", got.text);
            assert_eq!(score["alignment"]["pre_obligation_ids"], json!(["bbbbbbbbbbbb"]));
            assert_eq!(score["fidelity"]["obligations_kept"], 1);
        }
        assert_eq!(got.text.contains("pending chat was refreshed"), aged);
        assert_eq!(score["fidelity"]["obligations_known"], readable && label != "typed", "{label}");
        fs::remove_dir_all(dir).unwrap();
    }
}

// danger: lost-data: a full inbox is called unread or vanishes from the actual Devin delivery.
#[test]
fn pending_carry_counts_the_whole_inbox_and_reaches_devin() {
    check_pending_carry(10, "7 of 10, the rest: fleet chat pending; ", "8 of 10, the rest: fleet chat pending; ");
    check_pending_carry(6, "6 of 6; ", "6 of 6; ");
    check_pending_carry(0, "", "");
}

fn check_pending_carry(current: u64, claude: &str, devin: &str) {
    let dir = fresh_dir("pending-full");
    let chat = dir.join("chat");
    let store = fleetd_chat::store::ChatStore::new(&chat, &dir);
    store.ensure_dirs().unwrap();
    let at = now();
    fs::write(chat.join(".roster.json"), json!({"seat-a":{"last_seen":at},"peer-b":{"last_seen":at}}).to_string()).unwrap();
    fs::create_dir_all(store.journal_dir()).unwrap();
    fs::write(store.journal_dir().join(fleetd_chat::rotate_flush::FLUSH_MARKS_FILE), "{}").unwrap();
    for i in 0..2 {
        let row = json!({"id":format!("old{i:09x}"), "from":"peer-b", "to":["seat-a"], "room":"gate",
            "ts":fleetd_chat::store::format_unix_ts(at as u64 - 9 * 86400 + i), "text":"@seat-a [ACT] expired-body"});
        store.append_row("gate", &serde_json::from_value(row).unwrap()).unwrap();
    }
    for i in 0..current {
        let row = json!({"id":format!("{i:012x}"), "from":"peer-b", "to":["seat-a"], "room":"gate",
            "ts":fleetd_chat::store::format_unix_ts(at as u64 - 3600 + i), "text":format!("@seat-a [ACT] verify bridge {i}")});
        store.append_row("gate", &serde_json::from_value(row).unwrap()).unwrap();
    }
    let settings = BTreeMap::from([("powercompact.enabled".into(), json!(true))]);
    let mut env = BTreeMap::from([("FLEET_POWER_COMPACT".into(), "1".into())]);
    let tx = dir.join("typed.jsonl");
    fs::write(&tx, json!({"type":"promise","id":"typed-1","revision":1,"state":"open","text":"typed obligation"}).to_string() + "\n").unwrap();
    let payload = serde_json::from_value(json!({"session_id":"full", "transcript_path":tx})).unwrap();
    let seat = Some("seat-a");
    let (_, effect) = precompact_in(Some(&dir), &dir, &settings, &env, &payload, seat, false);
    assert!(settle_precompact(&dir, &settings, &effect.unwrap()));
    let manifest = read_doc(&manifest_path(&dir, "full"));
    let (block, _) = render_manifest(&manifest, &[], (65536, None, None), None, None, None);
    assert!(block.contains("typed-1"), "{block}");
    assert_eq!(manifest["pending_unjudged"], 2);
    assert_eq!(manifest["open_obligations_known"], true);
    assert!(block.contains(&format!("Pending chat: {claude}2 older rows not judged")), "{block}");
    assert!(!block.contains("expired-body"));
    let receipts = manifest["open_obligations"].as_array().unwrap();
    assert_eq!(receipts.len(), (current as usize + 1).min(8));
    if current > 0 {
        let path = dir.join("full.txt");
        let cap = block.len() - 1;
        let (inline, _) = render_manifest(&manifest, &[], (65536, None, Some(cap)), Some(&path), None, None);
        assert!(inline.len() <= cap && inline.contains("full.txt") && !inline.contains("verify bridge"), "{inline}");
        assert_eq!(fs::read_to_string(&path).unwrap(), block);
        for row in receipts {
            assert_eq!(inline.contains(row["id"].as_str().unwrap()), row["revision"] == "chat", "{inline}");
        }
        // When only the pointer fits, keep it rather than a partial list of IDs.
        let tight = inline.lines().filter(|line| !line.starts_with("Chat IDs")).collect::<Vec<_>>().join("\n").len();
        let (pointer, _) = render_manifest(&manifest, &[], (65536, None, Some(tight)), Some(&path), None, None);
        assert!(pointer.len() <= tight && pointer.contains("full.txt") && !pointer.contains("Chat IDs"), "{pointer}");
    }

    env.insert("FLEET_AGENT_HARNESS".into(), "devin".into());
    let (_, effect) = precompact_in(Some(&dir), &dir, &settings, &env, &payload, seat, false);
    assert!(settle_precompact(&dir, &settings, &effect.unwrap()));
    let before = read_doc(&manifest_path(&dir, "full"));
    assert_eq!(before["pending_unjudged"], 2);
    assert_eq!(before["open_obligations_known"], true);
    assert_eq!(before["open_obligations"].as_array().unwrap().len(), (current as usize).min(8));
    mark_devin_compact(&dir, &settings, seat, "full", true);
    let (carry, _) = devin_compact_carry(&dir, Some(&dir), &settings, &payload, seat, true).unwrap();
    assert!(!carry.contains("typed-1"), "{carry}");
    let after = read_doc(&manifest_path(&dir, "full"));
    assert_eq!(after["open_obligations_known"], true);
    assert!(carry.contains(&format!("Pending chat: {devin}2 older rows not judged")), "{carry}");
    assert!(!carry.contains("expired-body"));
    assert_eq!(after["open_obligations"], before["open_obligations"]);
    for row in after["open_obligations"].as_array().unwrap() {
        assert!(carry.contains(row["id"].as_str().unwrap()));
    }
    fs::remove_dir_all(dir).unwrap();
}

// danger: lost-data: a preserved tool result is counted missing under the call id.
#[test]
fn pending_carry_tool_result_keeps_message_uuid_separate() {
    let ts = "2026-12-30T23:59:00Z";
    let mut rec = json!({"type":"user", "uuid":"receipt", "timestamp":ts, "message":{"content":[{"type":"tool_result", "tool_use_id":"call", "content":"ok"}]}});
    let mut tools = Vec::new();
    collect_tail_from_record(rec.as_object().unwrap(), ts, &mut HashMap::new(), &mut 0, &mut Vec::new(), &mut tools);
    assert_eq!(tools[0]["id"], "call");
    assert_eq!(tools[0]["source_uuid"], "receipt");
    let dir = fresh_dir("tool-replay");
    let path = dir.join("s.jsonl");
    let fold = json!({"type":"system","subtype":"compact_boundary","uuid":"ours","timestamp":"2026-12-31T00:00:00Z"});
    rec["uuid"] = json!("fresh");
    fs::write(&path, format!("{fold}\n{rec}\n")).unwrap();
    let (held, replayed) = super::super::check::held_turns(&path, "ours", None);
    assert!(!held.contains("receipt"));
    assert!(replayed.contains(&super::super::check::replay_key(&tools[0]).unwrap()));
    tools[0]["text"] = json!("different output");
    assert!(!replayed.contains(&super::super::check::replay_key(&tools[0]).unwrap()));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn precompact_obligations_honour_carry_commitment_chars_max_and_window_s() {
    let dir = fresh_dir("carry-bounds");
    let tx = dir.join("tx.jsonl");
    let now_s = 1_700_000_000.0_f64;
    let ts = |delta: i64| {
        fleetd_infra::time::UtcTimestamp::from_unix_parts(now_s as i64 - delta, 0)
            .unwrap()
            .format_utc_seconds()
    };
    let rows = [
        json!({"type": "obligation", "id": "old", "revision": 1, "state": "open", "timestamp": ts(3600), "text": "too old promise"}),
        json!({"type": "obligation", "id": "p1", "revision": 1, "state": "open", "timestamp": ts(100), "text": "a".repeat(120)}),
        json!({"type": "obligation", "id": "p2", "revision": 1, "state": "open", "timestamp": ts(50), "text": "b".repeat(120)}),
        json!({"type": "obligation", "id": "p3", "revision": 1, "state": "open", "timestamp": ts(10), "text": "c".repeat(120)}),
    ];
    let content: String = rows.iter().map(|r| format!("{r}\n")).collect();
    fs::write(&tx, content).unwrap();

    let got = open_obligations_bounded(&tx.to_string_lossy(), 65536, 80, 2, 600, now_s);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(got.len(), 2, "commitments_max=2 caps newest open obligations");
    assert_eq!(got[0]["id"], json!("p3"));
    assert_eq!(got[1]["id"], json!("p2"));
    assert_eq!(got[0]["text"].as_str().unwrap().chars().count(), 80, "commitment_chars=80 clips text");
    assert!(got[0]["text"].as_str().unwrap().ends_with("..."));
}

#[test]
fn g2_fallback_recent_tail_reuses_transcript_tail_cache_and_handles_truncation() {
    use std::io::Write as _;
    let dir = fresh_dir("fallback-tail-cache");
    let tx = dir.join("sess.jsonl");
    let now_s = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(1_797_600_000.0);
    let stamp = UtcTimestamp::from_unix_parts(now_s as i64 - 5, 0)
        .unwrap()
        .format_utc_seconds();
    let pad = "x".repeat(4000);
    {
        let mut f = fs::File::create(&tx).unwrap();
        for i in 0..320 {
            writeln!(
                f,
                "{}",
                json!({"type": "progress", "timestamp": &stamp, "pad": format!("{pad}-{i}")})
            )
            .unwrap();
        }
        writeln!(
            f,
            "{}",
            json!({"type": "assistant", "uuid": "a-1", "timestamp": &stamp, "message": {"content": "first note"}})
        )
        .unwrap();
    }
    let meta = fs::metadata(&tx).unwrap();
    let scan = 1024 * 1024;
    assert!(meta.len() > scan, "test transcript must exceed 1 MiB");
    let tx_str = tx.to_string_lossy().into_owned();
    let cached_settings = BTreeMap::new();
    let mut uncached_settings = BTreeMap::new();
    uncached_settings.insert(crate::transcript_tail::K_TAIL_HOLD_BYTES.to_string(), json!(0));

    let want = Some((meta.dev(), meta.ino()));
    // Warm cache.
    let warm = fallback_recent_tail(&tx_str, 600, meta.len(), want, scan, &cached_settings);
    let oracle = fallback_recent_tail(&tx_str, 600, meta.len(), want, scan, &uncached_settings);
    assert_eq!(warm, oracle);
    assert!(!warm.is_empty());

    // Re-warm after uncached call (which clears entry when hold=0).
    let _ = fallback_recent_tail(&tx_str, 600, meta.len(), want, scan, &cached_settings);
    let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
    for _ in 0..5 {
        let hit = fallback_recent_tail(&tx_str, 600, meta.len(), want, scan, &cached_settings);
        assert_eq!(hit, oracle);
    }
    let repeat_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
    assert!(
        repeat_bytes * 10 < scan,
        "5 cached fallback_recent_tail repeats must read <1/10 of 1 MiB window, read {repeat_bytes} B"
    );

    // Append a new assistant turn: incremental read must drop >10x and include the new note.
    {
        let mut f = fs::OpenOptions::new().append(true).open(&tx).unwrap();
        writeln!(
            f,
            "{}",
            json!({"type": "assistant", "uuid": "a-2", "timestamp": &stamp, "message": {"content": "second note"}})
        )
        .unwrap();
    }
    let meta2 = fs::metadata(&tx).unwrap();
    let r1 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
    let grew = fallback_recent_tail(&tx_str, 600, meta2.len(), Some((meta2.dev(), meta2.ino())), scan, &cached_settings);
    let append_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r1);
    assert!(
        append_bytes * 10 < scan,
        "append-only fallback_recent_tail must read <1/10 of 1 MiB window, read {append_bytes} B"
    );
    let oracle2 = fallback_recent_tail(&tx_str, 600, meta2.len(), Some((meta2.dev(), meta2.ino())), scan, &uncached_settings);
    assert_eq!(grew, oracle2);
    assert!(grew.iter().any(|v| v.get("id").and_then(Value::as_str) == Some("a-2")));

    // Truncate/rewrite must invalidate cache and match fresh content.
    fs::write(
        &tx,
        format!(
            "{}\n",
            json!({"type": "assistant", "uuid": "a-fresh", "timestamp": &stamp, "message": {"content": "after shrink"}})
        ),
    )
    .unwrap();
    let meta3 = fs::metadata(&tx).unwrap();
    let shrunk = fallback_recent_tail(&tx_str, 600, meta3.len(), Some((meta3.dev(), meta3.ino())), scan, &cached_settings);
    assert_eq!(shrunk.len(), 1);
    assert_eq!(shrunk[0].get("id").and_then(Value::as_str), Some("a-fresh"));

    let _ = fs::remove_dir_all(&dir);
}

// danger: lost-data: agy checkpoint carry silently drops SKILLS when owner words fill inline_max_bytes
#[test]
fn agy_checkpoint_carry_keeps_skills_pointer_when_owner_words_fill_inline_cap() {
    let dir = fresh_dir("agy-skills-cap");
    fs::create_dir_all(dir.join(".state/powercompact")).unwrap();
    fs::create_dir_all(dir.join("skills-hub/rust")).unwrap();
    fs::create_dir_all(dir.join("skills-hub/learn")).unwrap();
    fs::create_dir_all(dir.join("skills-hub/meld")).unwrap();
    fs::write(dir.join("skills-hub/rust/SKILL.md"), "# rust").unwrap();
    fs::write(dir.join("skills-hub/learn/SKILL.md"), "# learn").unwrap();
    fs::write(dir.join("skills-hub/meld/SKILL.md"), "# meld").unwrap();

    let tx = dir.join("transcript.jsonl");
    let mut lines = Vec::new();
    for step in 0..14_i64 {
        let body = format!("owner directive {step:02}: {}", "keep every detail verbatim ".repeat(8));
        lines.push(
            json!({
                "step_index": step,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": "DONE",
                "created_at": format!("2026-12-25T02:00:{step:02}Z"),
                "content": format!("<USER_REQUEST>\n{body}\n</USER_REQUEST>"),
            })
            .to_string(),
        );
    }
    let rust_skill = dir.join("skills-hub/rust/SKILL.md");
    lines.push(
        json!({
            "step_index": 14,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-25T02:13:00Z",
            "tool_calls": [{
                "name": "read_file",
                "args": {"Path": rust_skill.display().to_string()}
            }],
        })
        .to_string(),
    );
    lines.push(
        json!({
            "step_index": 15,
            "source": "SYSTEM",
            "type": "CHECKPOINT",
            "status": "DONE",
            "created_at": "2026-12-25T02:14:06Z",
            "content": "# Resuming from a compaction",
        })
        .to_string(),
    );
    fs::write(&tx, format!("{}\n", lines.join("\n"))).unwrap();

    let cap = 2600_usize;
    let optin_dir = dir.join(".state/powercompact");
    fs::create_dir_all(&optin_dir).unwrap();
    fs::write(optin_dir.join("optin-seats.json"), json!({"fleet-demopc": {"inline_max_bytes": cap}}).to_string()).unwrap();
    let mut settings = BTreeMap::new();
    settings.insert("powercompact.enabled".into(), json!(true));
    settings.insert("powercompact.seats".into(), json!(["fleet-demopc"]));
    settings.insert("skills.front".into(), json!(["learn", "meld"]));

    let payload: Map<String, Value> = serde_json::from_value(json!({
        "conversationId": "e7bcf37d-cap-test",
        "transcriptPath": tx.display().to_string(),
    }))
    .unwrap();
    let checkpoint = Some(crate::adapters::AgyTranscriptCheckpoint::Read {
        latest_checkpoint: Some(15),
        latest_step: Some(15),
        earliest_step: Some(0),
        truncated: false,
    });
    let mut environ = BTreeMap::new();
    environ.insert("FLEET_POWER_COMPACT".into(), "1".into());
    let block = agy_checkpoint_carry(&dir, None, &settings, &environ, &payload, Some("fleet-demopc"), checkpoint, 0)
        .expect("agy_checkpoint_carry must return a carry block");
    assert!(block.len() <= cap, "block exceeded cap {cap}: {} bytes\n{block}", block.len());
    assert!(block.contains("WITNESS: session=e7bcf37d-cap-test checkpoint=step-15"), "missing WITNESS:\n{block}");
    assert!(
        block.contains("SKILLS (reload if needed): used before compaction: rust; standing: learn, meld"),
        "agy carry must keep inline SKILLS pointer even when owner words overflow inline_max_bytes:\n{block}"
    );
    let overflow_full = fs::read_to_string(overflow_path(&dir, "e7bcf37d-cap-test", "agy-step-15", "agy:15"))
        .expect("overflow file must hold all displaced owner words verbatim");
    assert!(
        overflow_full.contains("owner directive 00:") && overflow_full.contains("owner directive 13:"),
        "overflow file must preserve every owner word verbatim"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// whenever the manifest adds an owner-named skill beyond owners.json
#[cfg(target_os = "linux")]
#[test]
fn fold_carry_scans_transcript_once_when_manifest_adds_owner_named_skill() {
    let dir = std::env::temp_dir().join(format!(
        "g5-fold-skills-once-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
    ));
    let _ = fs::remove_dir_all(&dir);
    for skill in ["build", "fix"] {
        let sd = dir.join("skills-hub").join(skill);
        fs::create_dir_all(&sd).unwrap();
        fs::write(sd.join("SKILL.md"), format!("# {skill}\n")).unwrap();
    }
    fs::create_dir_all(store_dir(&dir)).unwrap();
    fs::create_dir_all(dir.join(".state")).unwrap();

    let session = "sess-skills-once";
    let tx = dir.join(format!("{session}.jsonl"));
    let pad = "p".repeat(4000);
    let filler = format!("{}\n", json!({"type": "user", "message": {"content": pad}}));
    let mut body = String::with_capacity(4_600_000);
    // Place one skill + one boundary > 1.2 MiB before the final boundary so scan_claude_transcript expands to 4 MiB.
    body.push_str(&format!("{}\n", json!({"type": "system", "subtype": "compact_boundary"})));
    body.push_str(&format!(
        "{}\n",
        json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": "Skill", "input": {"skill": "build"}}]}}),
    ));
    for _ in 0..700 {
        body.push_str(&filler);
    }
    let pre_len = body.len() as u64;
    body.push_str(&format!("{}\n", json!({"type": "system", "subtype": "compact_boundary"})));
    fs::write(&tx, &body).unwrap();
    let meta = fs::metadata(&tx).unwrap();
    let epoch = "2026-12-25T08:00:00Z";
    let attempt = "att-1";
    let witness = witness_sha(session, epoch, attempt, pre_len);
    let cut_start = fleetd_infra::transcript::manifest_cut_start(pre_len, pre_len) as usize;
    let anchor = fleetd_infra::crypto::sha256_hex(&body.as_bytes()[cut_start..pre_len as usize]);
    let manifest = json!({
        "session_id": session,
        "seat": "seat-a",
        "compact_epoch": epoch,
        "carry_attempt": attempt,
        "witness_sha": witness,
        "transcript_size": pre_len,
        "transcript_path": tx.to_string_lossy(),
        "transcript_cursor": {"offset": pre_len, "dev": meta.dev(), "ino": meta.ino(), "anchor": anchor},
        "captured_at": 1_798_215_000.0,
        "owner_words": [{"id": "w1", "ts": epoch, "text": "please run /fix on this"}],
        "relayed_directives": [],
        "open_obligations": [],
        "live_workers": [],
        "recent_tail": [],
        "tail_window_s": 0
    });
    fs::write(manifest_path(&dir, session), manifest.to_string()).unwrap();
    let resume = json!({
        "seat-a": {
            "precompact": {
                "session": session,
                "at": epoch,
                "carry_attempt": attempt,
                "transcript_len": pre_len,
                "transcript_ino": meta.ino(),
                "transcript_dev": meta.dev()
            }
        }
    });
    fs::write(dir.join(".state/resumeturn.json"), resume.to_string()).unwrap();

    let mut settings = BTreeMap::new();
    settings.insert("powercompact.enabled".into(), json!(true));
    settings.insert("punt.tail_hold_bytes".into(), json!(0));
    let mut environ = BTreeMap::new();
    environ.insert("FLEET_POWER_COMPACT".into(), "1".into());
    let payload: Map<String, Value> = serde_json::from_value(json!({
        "source": "compact",
        "session_id": session,
        "transcript_path": tx.to_string_lossy(),
    }))
    .unwrap();
    let caller = super::CallerSeat::Seat(Some("seat-a".into()));

    // Warm process-wide catalog OnceLock and the withdrawal cache before measuring fold_carry's skills scan.
    let _ = crate::facts::catalog_default("skills.front");
    let _ = condense::active_withdrawals(&dir, &settings);
    let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
    let got = fold_carry(
        &dir, &settings, &environ, &payload, &caller, "", None, None, None, None, 0, Some(1_798_215_010.0), &[], None,
    )
    .unwrap()
    .expect("fold_carry returns Carried");
    let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
    let _ = fs::remove_dir_all(&dir);
    assert!(got.text.contains("used before compaction: build") && got.text.contains("named by owner: fix"), "got: {}", got.text);
    // Single progressive scan reads 1 MiB + ~3 MiB (~4 MiB); double scan reads ~8 MiB+.
    assert!(delta < 5_800_000, "fold_carry scanned transcript twice in skills::carry_line: read {delta} B (expected < 5.8 MB)");
}

/// OwnerReader, and owner_provenance Ledgers into re-reading ~834 KiB per call and stalling hook settlement.
#[test]
fn note_precompact_reuses_self_written_resumeturn_without_reread() {
    let dir = std::env::temp_dir().join(format!("g5-pc-resumeturn-selfwrite-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join(".state")).unwrap();
    let path = dir.join(".state/resumeturn.json");

    let mut root = Map::new();
    for i in 0..160usize {
        let text = format!("resume-injection-{i:04}-{}", "z".repeat(2200));
        let digest = sha256_hex(text.as_bytes());
        root.insert(
            format!("seat-{i:03}"),
            json!({"typed_injections": {format!("gen-{i}"): {"generation": format!("gen-{i}"), "text": text, "digest": digest}}}),
        );
    }
    let target = format!("resume-injection-0005-{}", "z".repeat(2200));
    let seed_bytes = serde_json::to_vec(&Value::Object(root.clone())).unwrap();
    assert!(seed_bytes.len() > 350_000);
    fs::write(&path, &seed_bytes).unwrap();

    let settings = BTreeMap::new();
    let mk_rec = |i: usize| {
        json!({"session": "s-devin", "trigger": "auto", "agent": null, "at": 1_798_215_000.0 + i as f64, "carry_attempt": format!("att-{i}")})
    };
    assert!(note_precompact(&dir, "seat-devin", mk_rec(0)));
    assert_eq!(OwnerReader::new(&dir).fleet_typed(&target), Some(true));
    let _ = crate::settle::owner_provenance::Ledgers::new(&dir, &settings)
        .fleet_typed_words(&target, None, Some("s-devin"));

    // 9 rapid PreCompact + reader cycles inside the 2 s racy window must not re-read ~350 KiB resumeturn.json.
    let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
    for i in 1..=9usize {
        assert!(note_precompact(&dir, "seat-devin", mk_rec(i)));
        let doc = cached_resumeturn(&dir).expect("cached resumeturn");
        assert_eq!(doc["seat-devin"]["precompact"]["carry_attempt"], json!(format!("att-{i}")));
        let reader = OwnerReader::new(&dir);
        assert_eq!(reader.fleet_typed(&target), Some(true));
        assert_eq!(reader.fleet_typed("genuine owner prompt"), Some(false));
        assert_eq!(
            crate::settle::owner_provenance::Ledgers::new(&dir, &settings)
                .fleet_typed_words(&target, None, Some("s-devin")),
            Some(true)
        );
    }
    let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
    assert!(warm_rchar < 256 * 1024, "9 rapid cycles read {warm_rchar} B (expected < 256 KiB)");

    // External atomic replacement inside the 2 s window must invalidate all three caches immediately.
    let fresh = "external-fresh-injection-payload";
    root.insert(
        "seat-ext".into(),
        json!({"typed_injections": {"gen-ext": {"generation": "gen-ext", "text": fresh, "digest": sha256_hex(fresh.as_bytes())}}}),
    );
    replace_atomic(&path, &serde_json::to_vec(&Value::Object(root)).unwrap(), ReplaceOptions { mode: 0o600 }).unwrap();
    assert!(cached_resumeturn(&dir).and_then(|d| d.get("seat-ext").cloned()).is_some());
    assert_eq!(OwnerReader::new(&dir).fleet_typed(fresh), Some(true));
    assert_eq!(
        crate::settle::owner_provenance::Ledgers::new(&dir, &settings).fleet_typed_words(fresh, None, Some("s-devin")),
        Some(true)
    );
    let _ = fs::remove_dir_all(&dir);
}

// danger: lost-data: a console or other-session owner word written to owner-words.jsonl between PreCompact
// (especially precomputed compaction) and SessionStart(compact) must be carried by prepare_attach instead of
// silently dropped from OWNER WORDS, carry.full.txt, and the fold score.
#[test]
fn fold_carry_includes_console_owner_words_arrived_after_precompact() {
    let dir = std::env::temp_dir().join(format!(
        "g5-fold-post-precompact-lineage-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(store_dir(&dir)).unwrap();
    fs::create_dir_all(dir.join(".state")).unwrap();

    let session = "sess-post-precompact-lineage";
    let tx = dir.join(format!("{session}.jsonl"));
    let now_s = now().floor();
    let older_ts = fleetd_infra::time::UtcTimestamp::from_unix_parts((now_s - 3600.0) as i64, 0).unwrap().to_string();
    let console_ts = fleetd_infra::time::UtcTimestamp::from_unix_parts((now_s - 31.0) as i64, 0).unwrap().to_string();
    let pre_line = format!("{}\n", json!({"type": "user", "message": {"content": "warmup"}}));
    let pre_len = pre_line.len() as u64;
    let boundary = format!("{}\n", json!({"type": "system", "subtype": "compact_boundary"}));
    fs::write(&tx, format!("{pre_line}{boundary}")).unwrap();
    let meta = fs::metadata(&tx).unwrap();

    let epoch = format!("{}", now_s - 1800.0);
    let attempt = "att-lineage-1";
    let witness = witness_sha(session, &epoch, attempt, pre_len);
    let cut_start = fleetd_infra::transcript::manifest_cut_start(pre_len, pre_len) as usize;
    let anchor = sha256_hex(&pre_line.as_bytes()[cut_start..pre_len as usize]);
    let manifest = json!({
        "session_id": session, "seat": "seat-a", "compact_epoch": epoch, "carry_attempt": attempt,
        "witness_sha": witness, "transcript_size": pre_len, "transcript_path": tx.to_string_lossy(),
        "transcript_cursor": {"offset": pre_len, "dev": meta.dev(), "ino": meta.ino(), "anchor": anchor},
        "captured_at": now_s - 1800.0,
        "owner_words": [{"id": "older-word-1", "ts": older_ts, "text": "earlier directive before precompact"}],
        "relayed_directives": [], "open_obligations": [], "live_workers": [], "recent_tail": [], "tail_window_s": 0
    });
    fs::write(manifest_path(&dir, session), manifest.to_string()).unwrap();

    let resume = json!({"seat-a": {"precompact": {
        "session": session, "at": epoch, "carry_attempt": attempt,
        "transcript_len": pre_len, "transcript_ino": meta.ino(), "transcript_dev": meta.dev()
    }}});
    fs::write(dir.join(".state/resumeturn.json"), resume.to_string()).unwrap();

    // Console verdict written to owner-words.jsonl AFTER PreCompact and BEFORE SessionStart(compact).
    let ow_path = dir.join(".state/owner-words.jsonl");
    let ow_lines = format!(
        "{}\n{}\n",
        json!({
            "id": "console-word-2", "at": console_ts, "speaker": "owner", "speaker_by": "console",
            "device": "device", "seat": Value::Null, "session": Value::Null, "to": "seat-a",
            "text": "updated instruction from console after precompact"
        }),
        json!({
            "id": "other-seat-word-9", "at": console_ts, "speaker": "owner", "speaker_by": "console",
            "device": "device", "seat": Value::Null, "session": Value::Null, "to": "seat-b",
            "text": "must not leak to another seat"
        }),
    );
    fs::write(&ow_path, ow_lines).unwrap();

    let mut settings = BTreeMap::new();
    settings.insert("powercompact.enabled".into(), json!(true));
    settings.insert("quote_check.record_file".into(), json!(ow_path.to_string_lossy()));
    let mut environ = BTreeMap::new();
    environ.insert("FLEET_POWER_COMPACT".into(), "1".into());
    let payload: Map<String, Value> = serde_json::from_value(json!({
        "source": "compact", "session_id": session, "transcript_path": tx.to_string_lossy(),
    })).unwrap();
    let caller = super::CallerSeat::Seat(Some("seat-a".into()));

    let got = fold_carry(
        &dir, &settings, &environ, &payload, &caller, "", None, None, None, None, 0, Some(now_s), &[], None,
    ).unwrap().expect("fold_carry returns Carried");
    let _ = fs::remove_dir_all(&dir);

    assert!(
        got.text.contains("console-word-2") && got.text.contains("updated instruction from console after precompact"),
        "post-PreCompact console owner word missing from carry: {}", got.text
    );
    assert!(got.text.contains("earlier directive before precompact"), "pre-existing owner word dropped: {}", got.text);
    assert!(
        !got.text.contains("other-seat-word-9") && !got.text.contains("must not leak to another seat"),
        "other seat's console word leaked into carry: {}", got.text
    );
    let score = got.score.expect("score effect staged");
    assert_eq!(score.args["row"]["fidelity"]["owner_words_total"], json!(2), "score args: {:?}", score.args);
}

#[test]
fn fold_carry_finds_its_own_compaction_after_a_rename() {
    let dir = std::env::temp_dir().join(format!("g5-fold-renamed-{}-{}", std::process::id(), now()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(store_dir(&dir)).unwrap();
    fs::create_dir_all(dir.join(".state")).unwrap();
    let session = "sess-renamed-midway";
    let tx = dir.join(format!("{session}.jsonl"));
    let pre_line = format!("{}\n", json!({"type": "user", "message": {"content": "warmup"}}));
    let pre_len = pre_line.len() as u64;
    fs::write(&tx, format!("{pre_line}{}\n", json!({"type": "system", "subtype": "compact_boundary"}))).unwrap();
    let meta = fs::metadata(&tx).unwrap();
    let (at, attempt) = (format!("{}", now().floor() - 1800.0), "att-renamed");
    let manifest = json!({
        "session_id": session, "seat": "seat-a", "compact_epoch": at, "carry_attempt": attempt,
        "witness_sha": witness_sha(session, &at, attempt, pre_len), "transcript_size": pre_len,
        "transcript_path": tx.to_string_lossy(),
        "transcript_cursor": {"offset": pre_len, "dev": meta.dev(), "ino": meta.ino(), "anchor": sha256_hex(pre_line.as_bytes())},
        "captured_at": now() - 1800.0,
        "owner_words": [{"id": "kept-word-1", "ts": "2026-12-25T08:00:00Z", "text": "keep the old name's work"}],
        "relayed_directives": [], "open_obligations": [], "live_workers": [], "recent_tail": [], "tail_window_s": 0
    });
    fs::write(manifest_path(&dir, session), manifest.to_string()).unwrap();
    let entry = |session: &str| json!({"precompact": {
        "session": session, "at": at, "carry_attempt": attempt,
        "transcript_len": pre_len, "transcript_ino": meta.ino(), "transcript_dev": meta.dev()
    }});
    fs::write(dir.join(".state/actors.json"), json!({
        "by_name": {"seat-a": "one", "seat-b": "one"},
        "actors": {"one": {"canonical_name": "seat-b", "aliases": ["seat-a"]}}
    }).to_string()).unwrap();
    let settings = BTreeMap::from([("powercompact.enabled".to_string(), json!(true))]);
    let environ = BTreeMap::from([("FLEET_POWER_COMPACT".to_string(), "1".to_string())]);
    let payload: Map<String, Value> = serde_json::from_value(json!({
        "source": "compact", "session_id": session, "transcript_path": tx.to_string_lossy(),
    })).unwrap();
    let carry = |resume: Value| {
        fs::write(dir.join(".state/resumeturn.json"), resume.to_string()).unwrap();
        let caller = super::CallerSeat::Seat(Some("seat-b".into()));
        fold_carry(&dir, &settings, &environ, &payload, &caller, "", None, None, None, None, 0, Some(now()), &[], None)
            .unwrap().expect("a fold answers").text
    };
    // Another session's entry is never taken, under the old name or any other.
    let other = carry(json!({"seat-a": entry("sess-of-another"), "seat-b": entry("sess-of-another-2")}));
    assert!(other.contains("missing-precompact-witness") && !other.contains("kept-word-1"), "{other}");
    let own = carry(json!({"seat-a": entry(session), "seat-b": entry("sess-of-another")}));
    assert!(own.contains("kept-word-1") && !own.contains("INCOMPLETE"), "{own}");
    let _ = fs::remove_dir_all(&dir);
}
