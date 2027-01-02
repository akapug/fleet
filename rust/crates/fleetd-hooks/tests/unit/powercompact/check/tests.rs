use super::*;

// danger: lost-data: neither a named file nor a replay of the previous carry is this fold's delivery.
#[test]
fn missing_lane_18766_is_not_rescued_by_the_intended_carry() {
    let dir = std::env::temp_dir().join(format!("g5-lane-18766-{}", std::process::id()));
    let front = dir.join("front");
    for p in [store_dir(&dir), store_dir(&front)] { std::fs::create_dir_all(p).unwrap(); }
    std::fs::write(dir.join(".state/panetyped.jsonl"), "").unwrap();
    let now = fleetd_infra::time::now_epoch().floor();
    let stamp = fleetd_infra::time::UtcTimestamp::from_unix_parts(now as i64 - 120, 0).unwrap().to_string();
    let tp = dir.join("sess.jsonl");
    let boundary = json!({"type":"system","subtype":"compact_boundary","uuid":"f","timestamp":stamp});
    let summary = json!({"type":"user","uuid":"sum","timestamp":stamp,"isCompactSummary":true,"message":{"content":"See sess.saved.carry.full.txt"}});
    let witness = "WITNESS: session=sess epoch=2";
    let full = "Your open lanes, read from git just now:\n- blue-long in /work/blue-long: nothing unsaved\n- blue in /work/blue: one change";
    let short = full.lines().take(2).collect::<Vec<_>>().join("\n");
    let hook = |text: &str| json!({"type":"attachment","timestamp":stamp,"attachment":{"type":"hook_additional_context","hookEvent":"SessionStart","hookName":"SessionStart:compact","content":[text]}});
    let old = hook(&format!("{full}\nWITNESS: session=sess epoch=1"));
    std::fs::write(store_dir(&dir).join("sess.saved.carry.full.txt"), full).unwrap();
    std::fs::write(store_dir(&dir).join("sess.manifest.json"), json!({"seat":"synthetic", "transcript_path":tp}).to_string()).unwrap();
    let score = json!({"seat":"synthetic","session_id":"sess","fold_id":"f","scored_at":now-110.0,"status":"ok",
        "alignment":{"pre_lanes":["blue-long","blue"],"receipt":fleetd_seats::carry::fold_receipt(witness)},
        "fidelity":{"obligations_known":true,"obligations_kept":0,"obligations_total":0,"relayed_kept":0,"relayed_total":0}});
    std::fs::write(store_dir(&front).join("scores.jsonl"), format!("{score}\n")).unwrap();
    let check = |text: &str| {
        let current = hook(&format!("{text}\n{witness}"));
        std::fs::write(&tp, format!("{boundary}\n{summary}\n{old}\n{current}\n")).unwrap();
        run(&front, &dir, &Knobs::of(&|_| Value::Null), &|| Some(Vec::new()), now).unwrap()
    };
    let lost = check(&short);
    assert_eq!(lost["state"], "bad", "{lost}");
    assert!(lost["owed"][0]["what"][0].as_str().unwrap().contains("(blue)"));
    let settings = BTreeMap::from([("seats.integrator_seat".into(), json!("lead"))]);
    let env = crate::settle::record::Env { global_dir: &dir, state_root: &front, settings: &settings, home: None };
    let chat = front.join("chat");
    let store = fleetd_chat::store::resolve_chat_store(&dir, Some((&chat, &front)));
    let room = |to: &str| store.room_path(&fleetd_chat::store::dm_room(to));
    let unread = on_delivery(&env, &score, "missing-file", Some(&chat));
    assert_eq!(unread["state"], "unknown");
    assert!(unread["line"].as_str().unwrap().contains("not read: its transcript does not open"));
    // Fault injection: substituting the intended file for the received text falsely clears both lanes.
    let intended = std::fs::read_to_string(store_dir(&dir).join("sess.saved.carry.full.txt")).unwrap();
    let whole = check(&intended);
    assert_eq!(whole["state"], "good", "{whole}");
    assert_eq!(whole["owed"], json!([]));
    let complete = on_delivery(&env, &score, tp.to_str().unwrap(), Some(&chat));
    assert_eq!(complete["state"], "good", "{complete}");
    assert!(!room("synthetic").exists() && !room("lead").exists());
    let named = format!("{short}\nMore open lanes: blue-long blue");
    assert_eq!(check(&named)["state"], "good");
    let clipped = crate::powercompact::lanes::beside_rows(&named, &[], "", named.len() - 1);
    assert!(clipped.len() < named.len());
    assert_eq!(check(&clipped)["state"], "bad");
    assert_eq!(check(&format!("{short}\n\nMore open lanes: blue"))["state"], "bad");
    check(&short);
    let mut staged = score.clone();
    staged["asked_at"] = json!(now - 121.0);
    let effect = crate::effects::ValidatedEffect::from_value(&json!({"op":crate::powercompact::SCORE,"args":{"row":staged,"transcript":tp}})).unwrap();
    let scores = store_dir(&front).join("scores.jsonl");
    std::fs::write(&scores, "").unwrap();
    for _ in 0..2 { crate::powercompact::settle_score(&env, Some(&chat), &effect, std::time::Duration::ZERO); }
    let logged: Value = serde_json::from_slice(&std::fs::read(scores).unwrap()).unwrap();
    assert_eq!(logged["check"]["state"], "bad", "{logged}");
    assert_eq!(logged["check"]["notified"], json!(["synthetic", "lead"]), "{logged}");
    for to in ["synthetic", "lead"] {
        let rows = std::fs::read_to_string(room(to)).unwrap();
        assert_eq!(rows.lines().count(), 1);
        assert!(rows.contains("1 of 2 open lanes missing (blue)") && !rows.contains("one change"));
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

// danger: lost-data: a failed pending read must not certify that no promises were lost.
#[test]
fn retention_18232_daily_verdict_distinguishes_empty_unknown_and_loss() {
    let dir = std::env::temp_dir().join(format!("g5-pc-owed-{}", std::process::id()));
    let front = dir.join("front");
    for p in [store_dir(&dir), store_dir(&front), dir.join(".state")] { std::fs::create_dir_all(p).unwrap(); }
    std::fs::write(dir.join(".state/panetyped.jsonl"), "").unwrap();
    let now = fleetd_infra::time::now_epoch().floor();
    let stamp = fleetd_infra::time::UtcTimestamp::from_unix_parts(now as i64 - 120, 0).unwrap().to_string();
    let tp = dir.join("sess.jsonl");
    let boundary = json!({"type":"system","subtype":"compact_boundary","uuid":"f","timestamp":stamp});
    let summary = json!({"type":"user","uuid":"sum","timestamp":stamp,"isCompactSummary":true,"message":{"content":"Work complete."}});
    std::fs::write(&tp, format!("{boundary}\n{summary}\n")).unwrap();
    std::fs::write(store_dir(&dir).join("sess.manifest.json"), json!({"seat":"synthetic", "transcript_path":tp}).to_string()).unwrap();
    for (known, total, state) in [(Some(true), 0, "good"), (Some(false), 0, "unknown"), (None, 0, "unknown"), (Some(true), 1, "bad")] {
        let mut score = json!({"seat":"synthetic","session_id":"sess","fold_id":"f","scored_at":now-110.0,"status":"ok",
            "fidelity":{"obligations_kept":0,"obligations_total":total,"relayed_kept":0,"relayed_total":0}});
        if let Some(k) = known { score["fidelity"]["obligations_known"] = json!(k); }
        std::fs::write(store_dir(&front).join("scores.jsonl"), format!("{score}\n")).unwrap();
        let doc = run(&front, &dir, &Knobs::of(&|_| Value::Null), &|| Some(Vec::new()), now).unwrap();
        assert_eq!(doc["state"], state, "{doc}");
        assert_eq!(doc["compactions"][state], 1);
        let owed = doc["owed"].as_array().unwrap();
        if state == "good" {
            assert!(owed.is_empty());
        } else {
            assert!(doc["line"].as_str().unwrap().contains("open promises"));
            assert_eq!(owed.len(), 1, "{doc}");
            assert_eq!(owed[0]["state"], state);
            let mut other = owed[0].clone();
            other["seat"] = json!("another");
            let grouped = pages(&[owed[0].clone(), other]);
            assert_eq!(grouped.len(), 1);
            assert_eq!(grouped[0].class.as_deref(), Some("obligations"));
            assert_eq!(grouped[0].lines().len(), 2);
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn retention_18232_helper_tolerance_counts_transcripts_not_folds() {
    let dir = std::env::temp_dir().join(format!("g5-pc-coverage-{}", std::process::id()));
    let front = dir.join("front");
    let sub = dir.join("sess/subagents");
    for p in [store_dir(&dir), store_dir(&front), sub.clone()] { std::fs::create_dir_all(p).unwrap(); }
    let scores = store_dir(&front).join("scores.jsonl");
    std::fs::write(&scores, "").unwrap();
    let tp = dir.join("sess.jsonl");
    std::fs::write(&tp, "").unwrap();
    std::fs::write(store_dir(&dir).join("sess.manifest.json"), json!({"seat":"synthetic", "transcript_path":tp}).to_string()).unwrap();
    let now = fleetd_infra::time::now_epoch().floor();
    let knobs = Knobs::of(&|_| Value::Null);
    let stamp = fleetd_infra::time::UtcTimestamp::from_unix_parts((now - knobs.settle_s) as i64 - 10, 0).unwrap().to_string();
    let hook = |event: &str| json!({"timestamp":stamp,"attachment":{"type":"hook_additional_context","hookEvent":event,"content":["standing order line 1"]}});
    let fold = json!({"type":"system","subtype":"compact_boundary","timestamp":stamp});
    let one = format!("{}\n{fold}\n{}\n", hook("SubagentStart"), hook("SessionStart"));
    std::fs::write(sub.join("broken.jsonl.zst"), "not a zstd frame").unwrap();
    let pass = || run(&front, &dir, &knobs, &|| Some(Vec::new()), now).unwrap();
    for i in 1..=49 {
        std::fs::write(sub.join(format!("agent-{i}.jsonl")), one.repeat(2)).unwrap();
        if i == 48 { assert_eq!(pass()["state"], "unknown", "1 of 49 exceeds 2% despite 96 judged folds"); }
    }
    let doc = pass();
    assert_eq!(doc["state"], "good", "{doc}");
    assert_eq!(doc["helper_folds"]["of"], 98);
    assert_eq!(doc["helper_folds"]["unread"], 1);
    assert_eq!(doc["helper_folds"]["transcripts"], 50);
    assert!(doc["line"].as_str().unwrap().contains("Helpers whose transcript did not read: 1 of 50"));
    std::fs::remove_file(scores).unwrap();
    assert_eq!(pass()["state"], "unknown", "missing main scores are never tolerated");
    std::fs::remove_dir_all(&dir).unwrap();
}

fn collision_words() -> [super::super::owners::OwnerWord; 2] {
    [9, 1].map(|n| super::super::owners::OwnerWord {
        id: format!("12345678-0000-4000-8000-00000000000{n}"),
        ts: format!("2026-12-28T01:00:00.{n}00Z"),
        text: format!("synthetic request {n}"),
        family: "claude".into(),
        is_correction: false,
        reply: super::super::replies::Reply::Unmarked,
    })
}

// danger: lost-data: a partial inline run ends between two messages stamped in the same second.
#[test]
fn compact_identity_collision_inline_cut() {
    use super::super::render::{words_alone, InlineCarry};
    let words = collision_words();
    let stamp = "2026-12-28T01:00:00Z";
    let mut carry = InlineCarry { inline: 1, oldest: stamp.into(), newest: stamp.into(), ..Default::default() };
    let render = |c: &InlineCarry| words_alone(&words, 4096, Path::new("synthetic"), Some(c));
    assert!(render(&carry).contains(&words[1].text));
    carry.inline = 2;
    assert!(render(&carry).is_empty());
    carry.inline = 1;
    carry.oldest = words[0].ts.clone();
    carry.newest = words[0].ts.clone();
    let legacy = render(&carry);
    assert!(legacy.contains(&words[1].text) && !legacy.contains(&words[0].text));
}

// danger: lost-data: shortening colliding IDs loses which owner request each reply mark belongs to.
#[test]
fn compact_identity_collision_reply_marks() {
    let words = collision_words();
    let read = Read {
        words: words.iter().map(|w| (w.id.clone(), CheckedWord::of(1.0, &w.text))).collect(),
        session: "synthetic".into(), folds: vec![], unread: None, bests: Ok(vec![]), settled: Ok(vec![]), ino: 1,
    };
    let wrong = |id: &str| {
        let fold = Seen {
            at: 2.0, held: format!("- [{id} 2026-12-28T01:00:00Z] [not answered]: synthetic request 1"),
            said: BTreeMap::from([(words[0].id.clone(), Said { full: true, any: true, turn: false })]),
            ..Default::default()
        };
        let result = judge(Path::new("synthetic"), &fold, (&read, &lineage::Lineage::default()), None, None,
            &mut BTreeSet::new(), &Knobs::of(&|_| Value::Null));
        result.doubt.iter().any(|(key, _)| *key == "answered-mark")
    };
    assert!(!wrong("12345678"));
    assert!(!wrong(&words[1].id));
    assert!(wrong(&words[0].id));
    let block = super::super::render::words_alone(&words, 4096, Path::new("synthetic"), None);
    assert!(words.iter().all(|w| block.contains(&w.id)));
    let old = "- [12345678 2026-12-28T01:00:00Z] [not answered]: synthetic";
    let mixed = super::super::render::CarryIds::new(["12345678", words[0].id.as_str()].into_iter());
    assert_eq!(carry_reply_mark(old, "12345678", &mixed), None);
    let unique = super::super::render::CarryIds::of(&words[..1]);
    assert_eq!(carry_reply_mark(old, &words[0].id, &unique), Some("not answered"));
}


// danger: lost-data: a later healthy helper fold must not overwrite an earlier failing short fold's id, timestamp, session, or line ratio.
#[test]
fn helper_pass_attributes_short_fold_not_later_healthy_fold() {
    let dir = std::env::temp_dir().join(format!("g5-pc-helper-attr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = store_dir(&dir);
    std::fs::create_dir_all(&store).unwrap();

    let ts = |e: f64| fleetd_infra::time::UtcTimestamp::from_unix_parts(e as i64, 0).map(|t| t.to_string()).unwrap_or_default();
    let jsonl = |agent: &str, fold_at: f64, orders: &[String], back: &[String]| {
        let h = |id: &str, ev: &str, body: &str, at: f64| {
            json!({"type": "attachment", "isSidechain": true, "sessionId": agent, "uuid": format!("{agent}-{id}"), "timestamp": ts(at),
                "attachment": {"type": "hook_additional_context", "hookEvent": ev, "content": [body]}}).to_string()
        };
        let b = json!({"type": "system", "subtype": "compact_boundary", "isSidechain": true, "sessionId": agent,
            "uuid": format!("{agent}-fold"), "timestamp": ts(fold_at), "compactMetadata": {"postTokens": 900}}).to_string();
        format!("{}\n{b}\n{}\n", h("s", "SubagentStart", &orders.join("\n"), fold_at - 50.0), h("b", "SessionStart", &back.join("\n"), fold_at + 1.0))
    };

    let now = fleetd_infra::time::now_epoch().floor();
    let (since, t_short, t_healthy) = (now - 300.0, now - 200.0, now - 100.0);
    let orders: Vec<String> = (1..=35).map(|i| format!("standing order line {i}")).collect();
    let pre_omit_orders: Vec<String> = [
        "COUNT MODE: old wording for helper turns.",
        "Rainbow Compact: /docs/CONSTITUTION.md. Ask; someone answers.",
        "fleet physics",
        "- TEST: once before landing.",
        "- RECEIPTS: bind a tree.",
        "- QUIET: no narration.",
        "PREMISE close-a-task-row-criterion-fit: End your own finished row: Money, logins, deletes.",
        "PREMISE public-push-release-money-and-logins-are-the-owners-call: Public pushes, releases, money, logins are his call.",
        "PREMISE non-safety-1: Read a measurement tool parser.",
        "PREMISE non-safety-2: Never add run totals by hand.",
        "PREMISE non-safety-3: Measure through the entry point.",
        "PREMISE non-safety-4: Grep every caller before grading.",
        "PREMISE non-safety-5: Commits on your own lane are pre-authorized.",
        "[fleet] full text: fleet store get <type>:<id>",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let post_omit_back: Vec<String> = [
        "COUNT MODE: new wording for helper turns.",
        "Rainbow Compact: /docs/CONSTITUTION.md. Ask; someone answers.",
        crate::inject::SUBAGENT_OMIT_CLAUDE_MD_SAFETY_LINE,
        "PREMISE close-a-task-row-criterion-fit: End your own finished row: Money, logins, deletes.",
        "PREMISE public-push-release-money-and-logins-are-the-owners-call: Public pushes, releases, money, logins are his call.",
        "[fleet] full text: fleet store get <type>:<id>",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();

    for (sess, agent, at, ord, back) in [
        ("sess-short", "agent-a2ac53ff6e21f8a30", t_short, orders.as_slice(), &orders[..1]),
        ("sess-healthy", "agent-aca3e81a9890e92e5", t_healthy, orders.as_slice(), &orders[..]),
        ("sess-omit-ok", "agent-af6a2480b539c7c92", t_healthy + 10.0, pre_omit_orders.as_slice(), post_omit_back.as_slice()),
    ] {
        let sub = dir.join(format!("projects/-w/{sess}/subagents"));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(store.join(format!("{sess}.manifest.json")),
            json!({"seat": "helper-seat", "transcript_path": dir.join(format!("projects/-w/{sess}.jsonl")).display().to_string()}).to_string()).unwrap();
        std::fs::write(sub.join(format!("{agent}.jsonl")), jsonl(agent, at, ord, back)).unwrap();
    }

    let mut findings = Vec::new();
    let (all, short) = helper_pass(&dir, (since, now), &Knobs::of(&|_| Value::Null), &mut findings);

    assert!(short);
    assert_eq!((all.of, all.whole), (3, 2), "omitClaudeMd transition must count whole; findings={findings:?}");
    assert_eq!(findings.len(), 1, "{findings:?}");
    let f = &findings[0];
    assert_eq!((f["fold"].as_str(), f["at"].as_f64(), f["session"].as_str()), (Some("a2ac53ff6e21f8a30"), Some(t_short), Some("sess-short")), "{f}");
    assert!(f["what"][0].as_str().unwrap_or("").contains("1 of 3 compactions inside its helpers brought back less than half of their standing orders (1 of 35 lines came back)"), "{f}");

    // Transitioning to omitClaudeMd while dropping the safety premises must still fail (no false-green).
    let sub_bad = dir.join("projects/-w/sess-omit-bad/subagents");
    std::fs::create_dir_all(&sub_bad).unwrap();
    std::fs::write(store.join("sess-omit-bad.manifest.json"),
        json!({"seat": "omit-bad-seat", "transcript_path": dir.join("projects/-w/sess-omit-bad.jsonl").display().to_string()}).to_string()).unwrap();
    let dropped_safety = vec![crate::inject::SUBAGENT_OMIT_CLAUDE_MD_SAFETY_LINE.to_owned(), "Rainbow Compact: /docs/CONSTITUTION.md. Ask; someone answers.".to_owned()];
    std::fs::write(sub_bad.join("agent-a0000000000000bad.jsonl"), jsonl("agent-a0000000000000bad", t_healthy + 20.0, &pre_omit_orders, &dropped_safety)).unwrap();
    let mut findings2 = Vec::new();
    let (_, short2) = helper_pass(&dir, (since, now), &Knobs::of(&|_| Value::Null), &mut findings2);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(short2 && findings2.iter().any(|f| f["seat"] == "omit-bad-seat"), "{findings2:?}");
}

// danger: lost-data: a compaction caught inside its settle window is marked checked and skipped on every later pass, hiding any loss it had.
#[test]
fn unsettled_compaction_is_judged_on_next_pass_not_skipped_as_checked() {
    let dir = std::env::temp_dir().join(format!("g5-pc-unsettled-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let front = dir.join("front");
    let gstore = store_dir(&dir);
    let fstore = store_dir(&front);
    std::fs::create_dir_all(&gstore).unwrap();
    std::fs::create_dir_all(&fstore).unwrap();
    // Empty panetyped.jsonl so OwnerReader::readable() is true.
    std::fs::create_dir_all(dir.join(".state")).unwrap();
    std::fs::write(dir.join(".state/panetyped.jsonl"), "").unwrap();

    let ts = |e: f64| fleetd_infra::time::UtcTimestamp::from_unix_parts(e as i64, 0).map(|t| t.to_string()).unwrap_or_default();
    let now = fleetd_infra::time::now_epoch().floor();
    let fold_at = now - 5.0; // within settle_s (30s)

    // Session A: fold_0 (settled, kept — including a chat-notification queued_command preserved only by uuid in
    // preservedMessages.uuids with ring-wrap "\n| " and multi-line " | " / " ⏎ ") + fold_1 (within settle_s, loses owner messages).
    let ow_rows = [
        json!({"id": "w-wrap", "at": ts(now - 126.0), "to": "seat-a", "speaker": "owner", "speaker_by": "console", "device": "device", "place": {"room": "dm-seat-a"}, "text": "alpha beta gamma delta wrapped across ring line"}),
        json!({"id": "w-pipe", "at": ts(now - 125.0), "to": "seat-a", "speaker": "owner", "speaker_by": "console", "device": "device", "place": {"room": "dm-seat-a"}, "text": "first line of note\nsecond line of note"}),
        json!({"id": "w-break", "at": ts(now - 124.0), "to": "seat-a", "speaker": "owner", "speaker_by": "console", "device": "device", "place": {"room": "dm-seat-a"}, "text": "upper clause\nlower clause"}),
    ];
    std::fs::write(dir.join(".state/owner-words.jsonl"), ow_rows.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();
    let t_a = dir.join("sess-a.jsonl");
    let a_lines = [
        json!({"type": "attachment", "isSidechain": false, "sessionId": "sess-a", "uuid": "att-w1", "timestamp": ts(now - 200.0),
            "attachment": {"type": "queued_command", "commandMode": "prompt", "humanTurn": true, "origin": {"kind": "human"}, "delivery_id": "w1", "prompt": "keep the blue ledger intact", "timestamp": ts(now - 200.0)}}),
        json!({"type": "attachment", "isSidechain": false, "sessionId": "sess-a", "uuid": "effc-kept", "timestamp": ts(now - 120.0),
            "attachment": {"type": "queued_command", "commandMode": "task-notification", "origin": {"kind": "task-notification"}, "prompt": "<result>[fleet chat dm -> seat-a] owner: alpha beta gamma\n| delta wrapped across ring line\n[fleet chat dm -> seat-a] owner: first line of note | second line of note\n[fleet chat dm -> seat-a] owner: upper clause \u{23ce} lower clause</result>", "timestamp": ts(now - 120.0)}}),
        json!({"type":"queue-operation", "content":"<task-notification><task-id>a111</task-id><status>completed</status></task-notification>"}),
        json!({"type":"queue-operation", "content":"<task-notification><task-id>b111</task-id><status>completed</status></task-notification>"}),
        json!({"type":"user", "toolUseResult":{"status":"async_launched", "agentId":"a111"}}),
        json!({"type":"user", "toolUseResult":{"backgroundTaskId":"b111"}}),
        json!({"type": "system", "subtype": "compact_boundary", "isSidechain": false, "content": "Conversation compacted", "uuid": "fold-a0", "timestamp": ts(now - 100.0),
            "compactMetadata": {"preservedMessages": {"uuids": ["effc-kept"]}}}),
        json!({"type": "user", "isCompactSummary": true, "isSidechain": false, "uuid": "sum-a0", "timestamp": ts(now - 99.0),
            "message": {"role": "user", "content": "keep the blue ledger intact"}}),
        json!({"type": "assistant", "isSidechain": false, "uuid": "a-settle", "timestamp": ts(now - 50.0),
            "message": {"role": "assistant", "model": "m", "stop_reason": "end_turn", "content": [{"type": "text", "text": "Continuing."}]}}),
        json!({"type":"user", "timestamp":ts(now - 20.0), "toolUseResult":{"status":"async_launched", "agentId":"a222"}}),
        json!({"type": "system", "subtype": "compact_boundary", "isSidechain": false, "content": "Conversation compacted", "uuid": "fold-a1", "timestamp": ts(fold_at)}),
        json!({"type": "user", "isCompactSummary": true, "isSidechain": false, "uuid": "sum-a1", "timestamp": ts(fold_at + 1.0),
            "message": {"role": "user", "content": "- work continues without it"}}),
    ];
    std::fs::write(&t_a, a_lines.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();
    std::fs::write(gstore.join("sess-a.manifest.json"), json!({"seat": "seat-a", "transcript_path": t_a}).to_string()).unwrap();
    let meta_a = std::fs::metadata(&t_a).unwrap();
    owners::capture(&dir, t_a.to_str().unwrap(), Some((meta_a.len(), meta_a.ino(), meta_a.dev())), "sess-a", &OwnerReader::new(&dir));

    // Session B: single fold within settle_s, no score row at all, loses owner message.
    let t_b = dir.join("sess-b.jsonl");
    let b_lines = [
        json!({"type": "attachment", "isSidechain": false, "sessionId": "sess-b", "uuid": "att-w2", "timestamp": ts(now - 120.0),
            "attachment": {"type": "queued_command", "commandMode": "prompt", "humanTurn": true, "origin": {"kind": "human"}, "delivery_id": "w2", "prompt": "never drop the red ledger", "timestamp": ts(now - 120.0)}}),
        json!({"type": "system", "subtype": "compact_boundary", "isSidechain": false, "content": "Conversation compacted", "uuid": "fold-b1", "timestamp": ts(fold_at)}),
        json!({"type": "user", "isCompactSummary": true, "isSidechain": false, "uuid": "sum-b1", "timestamp": ts(fold_at + 1.0),
            "message": {"role": "user", "content": "- nothing about it"}}),
    ];
    std::fs::write(&t_b, b_lines.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();
    std::fs::write(gstore.join("sess-b.manifest.json"), json!({"seat": "seat-b", "transcript_path": t_b}).to_string()).unwrap();

    let scores = [
        json!({"seat": "seat-a", "session_id": "sess-a", "fold_id": "fold-a0", "after_fold": "", "scored_at": now - 98.0, "status": "ok",
            "fidelity": {"owner_words_kept": 1, "owner_words_total": 1, "obligations_known": true, "obligations_kept": 1, "obligations_total": 1, "relayed_kept": 0, "relayed_total": 0}}),
        json!({"seat": "seat-a", "session_id": "sess-a", "fold_id": "fold-a1", "after_fold": "", "scored_at": fold_at + 2.0, "status": "ok",
            "fidelity": {"owner_words_kept": 1, "owner_words_total": 1, "obligations_known": true, "obligations_kept": 1, "obligations_total": 1, "relayed_kept": 0, "relayed_total": 0}}),
    ];
    std::fs::write(fstore.join("scores.jsonl"), scores.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();

    let ow_path = dir.join(".state/owner-words.jsonl");
    let knobs = Knobs::of(&|k| if k == "quote_check.record_file" { json!(ow_path) } else { Value::Null });
    let doc1 = run(&front, &dir, &knobs, &|| Some(Vec::new()), now).expect("pass 1 runs");
    save(&front, &doc1).unwrap();
    assert_eq!(doc1["compactions"]["good"], 1, "fold-a0 is already settled and good: {doc1}");
    assert_eq!(doc1["compactions"]["unknown"], 2, "fold-a1 and fold-b1 are still being written: {doc1}");
    assert_eq!(doc1["compactions"]["bad"], 0, "{doc1}");

    // Next day: both deferred folds are now past settle_s and must be judged (and fold-a0 must not be re-judged).
    let doc2 = run(&front, &dir, &knobs, &|| Some(Vec::new()), now + knobs.every_s + 60.0).expect("pass 2 runs");
    save(&front, &doc2).unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(doc2["compactions"]["good"], 0, "fold-a0 was already judged on pass 1: {doc2}");
    assert_eq!(doc2["compactions"]["bad"], 2, "both previously unsettled folds must now be judged bad: {doc2}");
    let findings = doc2["findings"].as_array().unwrap();
    let fa = findings.iter().find(|f| f["fold"] == "fold-a1").expect("finding for fold-a1");
    let fb = findings.iter().find(|f| f["fold"] == "fold-b1").expect("finding for fold-b1");
    assert!(fa["what"].to_string().contains("4 of 4 owner messages missing") && fa["what"].to_string().contains("w1"), "{fa}");
    assert!(fa["what"].to_string().contains("a222"), "a live helper is still owed: {fa}");
    assert!(!fa["what"].to_string().contains("no fold score was written"), "fold-a1's score from pass 1 must be retained: {fa}");
    assert!(fb["what"].to_string().contains("1 of 1 owner messages missing (w2)"), "{fb}");
}

// danger: lost-data: a precomputed summary predating a newer owner message must not fire answered-mark via substring
// collision, while a summary covering an older unanswered word or a wrong [answered] carry mark still fires.
#[test]
fn precomputed_summary_predating_owner_word_never_fires_answered_mark() {
    let dir = std::env::temp_dir().join(format!("g5-pc-presum-mark-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (front, gstore, fstore) = (dir.join("front"), store_dir(&dir), store_dir(&dir.join("front")));
    for p in [&gstore, &fstore, &dir.join(".state")] { std::fs::create_dir_all(p).unwrap(); }
    std::fs::write(dir.join(".state/panetyped.jsonl"), "").unwrap();

    let ts = |e: f64| fleetd_infra::time::UtcTimestamp::from_unix_parts(e as i64, 0).map(|t| t.to_string()).unwrap_or_default();
    let now = fleetd_infra::time::now_epoch().floor();
    let (fold_at, sum_at) = (now - 120.0, now - 5020.0);
    let ask = |sid: &str, id: &str, at: f64| json!({"type": "attachment", "isSidechain": false, "sessionId": sid, "uuid": format!("att-{id}"), "timestamp": ts(at),
        "attachment": {"type": "queued_command", "commandMode": "prompt", "humanTurn": true, "origin": {"kind": "human"}, "delivery_id": id,
            "prompt": "please run bench firmware upgrade on station two now", "timestamp": ts(at)}});
    let case = |sid: &str, id: &str, w_at: f64, sum: &str, mark: &str| {
        let tp = dir.join(format!("{sid}.jsonl"));
        let recs = [
            ask(sid, id, w_at),
            json!({"type": "system", "subtype": "compact_boundary", "isSidechain": false, "uuid": format!("fold-{sid}"), "timestamp": ts(fold_at), "compactMetadata": {"precomputed": true}}),
            json!({"type": "user", "isCompactSummary": true, "isSidechain": false, "uuid": format!("sum-{sid}"), "timestamp": ts(sum_at), "message": {"role": "user", "content": sum}}),
            json!({"type": "attachment", "isSidechain": false, "sessionId": sid, "uuid": format!("ss-{sid}"), "timestamp": ts(fold_at + 1.0),
                "attachment": {"type": "hook_additional_context", "hookEvent": "SessionStart",
                    "content": [format!("[fleet power-compact verbatim]\n  - [{id} {}] [{mark}]: please run bench firmware upgrade on station two now", ts(w_at))]}}),
        ];
        std::fs::write(&tp, recs.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();
        std::fs::write(gstore.join(format!("{sid}.manifest.json")), json!({"seat": format!("seat-{sid}"), "transcript_path": tp}).to_string()).unwrap();
        json!({"seat": format!("seat-{sid}"), "session_id": sid, "fold_id": format!("fold-{sid}"), "after_fold": "", "scored_at": fold_at + 2.0, "status": "ok",
            "fidelity": {"owner_words_kept": 1, "owner_words_total": 1, "obligations_known": true, "obligations_kept": 1, "obligations_total": 1, "relayed_kept": 0, "relayed_total": 0}})
    };
    let scores = [
        case("s-post-ok", "w-post-ok", fold_at - 15.0, "- Earlier bench firmware upgrade ticket was closed cleanly.", "not answered"),
        case("s-pre-bad", "w-pre-bad", sum_at - 600.0, "- Earlier bench firmware upgrade ticket was closed cleanly.", "not answered"),
        case("s-carry-bad", "w-carry-bad", fold_at - 15.0, "- Unrelated precomputed summary line.", "answered 2026-12-28 10:25am PT"),
    ];
    std::fs::write(fstore.join("scores.jsonl"), scores.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();
    let doc = run(&front, &dir, &Knobs::of(&|_| Value::Null), &|| Some(Vec::new()), now).expect("check runs");
    let _ = std::fs::remove_dir_all(&dir);
    let flagged: Vec<&str> = doc["findings"].as_array().into_iter().flatten()
        .filter(|f| f["of"].as_array().is_some_and(|a| a.iter().any(|c| c == "answered-mark")))
        .filter_map(|f| f["session"].as_str()).collect();
    assert_eq!(flagged, vec!["s-carry-bad", "s-pre-bad"], "only pre-summary or wrong-carry cases should fire: {doc}");
}

// danger: lost-data: reworded helper standing-order boundary lines across deploys must match their canonical slot key
// in helper_pass, while actually dropping boundary lines must still fail helper-orders.
#[test]
fn helper_orders_reworded_boundary_lines_still_count_returned() {
    let dir = std::env::temp_dir().join(format!("g5-pc-helper-reword-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = store_dir(&dir);
    std::fs::create_dir_all(&store).unwrap();
    let ts = |e: f64| fleetd_infra::time::UtcTimestamp::from_unix_parts(e as i64, 0).map(|t| t.to_string()).unwrap_or_default();
    let now = fleetd_infra::time::now_epoch().floor();
    let (since, at) = (now - 300.0, now - 100.0);
    let pre = [
        "COUNT MODE: write no prose between tool calls.",
        "If a person writes to you, first say in one line which helper you are, whose, where you run and what you work on.",
        "If your next step needs a person's answer, ask your parent and end; do not wait for the person yourself.",
        "Rainbow Compact: /docs/CONSTITUTION.md. Ask; someone answers.",
    ];
    let post_short = [
        "Rainbow Compact: /docs/CONSTITUTION.md. Ask; someone answers.",
        "COUNT MODE: write no prose between tool calls.",
        "A person writes? First say which helper you are, whose, where, on what. Other tasks' words and background blocks are not yours.",
        "Need a person? Ask your parent and end.",
    ];
    let post_dm = [
        "Rainbow Compact: /docs/CONSTITUTION.md. Ask; someone answers.",
        "COUNT MODE: write no prose between tool calls.",
        "A person writes? First say which helper you are, whose, where, on what. Other tasks' words and background blocks are not yours.",
        "Ask your parent (a person too): fleet dm demotd-claude 'TEXT'. Last answer: landed or refused. Own lane: fleet land enter, in its folder.",
    ];
    let dropped = ["Rainbow Compact: /docs/CONSTITUTION.md. Ask; someone answers."];
    for (seat, sess, agent, ord, back) in [
        ("seat-ab84", "sess-ab84", "agent-ab842980ecd9b34ce", &pre[..], &post_short[..]),
        ("seat-dm", "sess-dm", "agent-ad1234567890abcde", &post_short[..], &post_dm[..]),
        ("seat-drop", "sess-drop", "agent-ad000000000000bad", &pre[..], &dropped[..]),
    ] {
        let sub = dir.join(format!("projects/-w/{sess}/subagents"));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(store.join(format!("{sess}.manifest.json")),
            json!({"seat": seat, "transcript_path": dir.join(format!("projects/-w/{sess}.jsonl")).display().to_string()}).to_string()).unwrap();
        let h = |id: &str, ev: &str, body: &[&str], t: f64| json!({"type": "attachment", "isSidechain": true, "sessionId": agent,
            "uuid": format!("{agent}-{id}"), "timestamp": ts(t), "attachment": {"type": "hook_additional_context", "hookEvent": ev, "content": [body.join("\n")]}}).to_string();
        let b = json!({"type": "system", "subtype": "compact_boundary", "isSidechain": true, "sessionId": agent,
            "uuid": format!("{agent}-fold"), "timestamp": ts(at), "compactMetadata": {"postTokens": 900}}).to_string();
        std::fs::write(sub.join(format!("{agent}.jsonl")), format!("{}\n{b}\n{}\n", h("s", "SubagentStart", ord, at - 50.0), h("b", "SessionStart", back, at + 1.0))).unwrap();
    }
    let mut findings = Vec::new();
    let (all, short) = helper_pass(&dir, (since, now), &Knobs::of(&|_| Value::Null), &mut findings);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(short && all.of == 3 && all.whole == 2 && all.lines == (9, 12), "expected 4+4+1=9 of 12 lines back: lines={:?} findings={findings:?}", all.lines);
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0]["seat"].as_str(), Some("seat-drop"), "{findings:?}");
}

#[test]
fn held_turns_with_a_known_boundary_offset_reads_only_its_span() {
    use std::io::Write as _;
    let dir = std::env::temp_dir().join(format!("g5-held-hint-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pad = format!("{}\n", json!({"type":"progress","pad":"p".repeat(4000)}));
    let boundary = json!({"type":"system","subtype":"compact_boundary","uuid":"fold-x",
        "timestamp":"2026-12-31T00:00:00Z",
        "compactMetadata":{"preservedMessages":{"uuids":["keep-1"]}}}).to_string() + "\n";
    let mut body = String::new();
    let mut written = 0u64;
    while written < 10 * 1024 * 1024 {
        body.push_str(&pad);
        written += pad.len() as u64;
    }
    let off = body.len() as u64;
    body.push_str(&boundary);
    while body.len() < 20 * 1024 * 1024 {
        body.push_str(&pad);
    }
    let make = |name: &str| {
        let p = dir.join(name);
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(body.as_bytes()).unwrap();
        p
    };
    let cold_path = make("cold.jsonl");
    let hint_path = make("hint.jsonl");
    let r0 = fleetd_infra::proc::thread_read_mark();
    let (cold_kept, cold_replayed) = held_turns(&cold_path, "fold-x", None);
    let cold_read = fleetd_infra::proc::thread_read_delta(r0).unwrap_or(0);
    let r1 = fleetd_infra::proc::thread_read_mark();
    let (hint_kept, hint_replayed) = held_turns(&hint_path, "fold-x", Some(off));
    let hint_read = fleetd_infra::proc::thread_read_delta(r1).unwrap_or(0);
    assert!(cold_kept.contains("keep-1"), "the boundary's preserved words are held: {cold_kept:?}");
    assert_eq!((hint_kept, hint_replayed), (cold_kept, cold_replayed), "the hint changes no answer");
    eprintln!("held_turns 20 MiB, boundary 10 MiB deep: cold={cold_read} B hinted={hint_read} B");
    assert!(
        hint_read + (4 << 20) < cold_read,
        "hinted held_turns read {hint_read} B vs cold {cold_read} B — the known offset must size the window, not the bound"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
