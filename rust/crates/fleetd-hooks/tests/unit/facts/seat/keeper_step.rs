include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../testsupport/thread_io.rs"));

#[test]
fn the_hook_derivation_folds_the_keeper_step_in() {
    let root = std::env::temp_dir().join(format!("fleetd-hooks-keeper-step-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".state/recuts")).unwrap();
    let doc = serde_json::json!({"seat": "me", "keeper_session": "old", "lead_session": "new", "ended": null});
    std::fs::write(root.join(".state/recuts/me.json"), doc.to_string()).unwrap();
    let env: std::collections::BTreeMap<String, String> = [("FLEET_CHAT_NAME".to_owned(), "me".to_owned())].into();
    let of = |named: Option<&str>, session: Option<&str>| super::seat_of(named, &env, session, &root, &root.join("chat"), &root, &root);
    assert_eq!(of(None, Some("old")).as_deref(), Some("me.keeper"));
    assert_eq!(of(Some("me"), Some("old")).as_deref(), Some("me.keeper"), "an authenticated seat's keeper session too");
    assert_eq!(of(None, Some("new")).as_deref(), Some("me"), "the new session IS the seat");
    assert_eq!(of(None, None).as_deref(), Some("me"));
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(target_os = "linux")]
static SEAT_RECORD_CACHE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(target_os = "linux")]
#[test]
fn seat_record_cache_cuts_rchar_and_invalidates_on_change() {
    let _serial = SEAT_RECORD_CACHE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = std::env::temp_dir().join(format!("fleetd-hooks-seat-record-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("seats")).unwrap();
    let rec_path = root.join("seats/bench-seat.json");
    let pad = "p".repeat(12_000);
    let write_rec = |model: &str| {
        let tmp = root.join("seats/bench-seat.json.tmp");
        std::fs::write(&tmp, serde_json::json!({"seat": "bench-seat", "model": model, "pad": pad}).to_string()).unwrap();
        std::fs::rename(&tmp, &rec_path).unwrap();
    };
    write_rec("claude-opus-5-5");
    let clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

    let ctx = crate::facts::LiveFactContext::new(
        root.clone(),
        root.clone(),
        crate::facts::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &serde_json::Map::new(), Some("bench-seat")),
        serde_json::Map::new(),
        std::collections::BTreeMap::new(),
        std::collections::BTreeMap::new(),
        crate::facts::FactCaps::default(),
        None,
    );
    // Warm cache
    let first = super::read_seat_record(&ctx, &serde_json::json!("bench-seat")).unwrap();
    assert_eq!(first["model"], "claude-opus-5-5");

    let (r0, s0) = thread_io();
    for _ in 0..50 {
        let got = super::read_seat_record(&ctx, &serde_json::json!("bench-seat")).unwrap();
        assert_eq!(got["model"], "claude-opus-5-5");
    }
    let (r1, s1) = thread_io();
    let dr = r1 - r0;
    let ds = s1 - s0;
    eprintln!("MEASURE seat_record_50x_cached: rchar={dr} B syscr={ds}");
    assert!(
        dr < 8_192,
        "50x read_seat_record on settled 12 KB record read {dr} bytes / {ds} syscr (expected < 8 KB; uncached > 600 KB)"
    );

    // Mutate and verify immediate invalidation (inside racy window too).
    drop(clk);
    write_rec("gpt-5.4");
    let after = super::read_seat_record(&ctx, &serde_json::json!("bench-seat")).unwrap();
    assert_eq!(after["model"], "gpt-5.4");

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(target_os = "linux")]
#[test]
fn seat_record_cache_bounds_total_bytes_and_skips_oversized_values() {
    let _serial = SEAT_RECORD_CACHE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = std::env::temp_dir().join(format!("fleetd-hooks-seat-record-bytes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    let oversized = root.join("oversized.json");
    let big_pad = "b".repeat(280 << 10);
    std::fs::write(&oversized, serde_json::json!({"kind": "oversized", "pad": big_pad}).to_string()).unwrap();

    // 85 files * ~220 KiB = ~18.7 MiB (> 16 MiB byte bound) while 85 < 512 entry bound.
    let count = 85usize;
    let pad = "p".repeat(220 << 10);
    let mut paths = Vec::with_capacity(count);
    for idx in 0..count {
        let p = root.join(format!("entry-{idx:03}.json"));
        std::fs::write(&p, serde_json::json!({"idx": idx, "pad": pad}).to_string()).unwrap();
        paths.push(p);
    }
    let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

    // Values over 256 KiB still decode and return normally, but are not retained in the cache.
    let big_val = super::read_json_cached(&oversized).unwrap().expect("oversized file decodes");
    assert_eq!(big_val["kind"], "oversized");
    {
        let guard = super::seat_record_cache().lock().unwrap_or_else(|e| e.into_inner());
        assert!(guard.get_entry(&oversized).is_none(), "values > 256 KiB must not be kept in SEAT_RECORD_CACHE");
    }

    for (idx, p) in paths.iter().enumerate() {
        let val = super::read_json_cached(p).unwrap().expect("entry decodes");
        assert_eq!(val["idx"], idx);
    }

    {
        let guard = super::seat_record_cache().lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            guard.total_bytes() <= super::SEAT_RECORD_CACHE_MAX_BYTES,
            "total_bytes={} exceeded cap {}",
            guard.total_bytes(),
            super::SEAT_RECORD_CACHE_MAX_BYTES
        );
        assert!(
            guard.total_bytes() > 14 << 20,
            "expected cache filled near 16 MiB bound, got {} bytes",
            guard.total_bytes()
        );
        // Siblings read their own records through this cache: only this test's files are counted.
        let kept = paths.iter().filter(|p| guard.get_entry(p.as_path()).is_some()).count();
        assert!(kept < count, "byte bound must evict before 512-entry cap: kept={kept} count={count}");
        assert!(guard.get_entry(&paths[0]).is_none(), "oldest entry must be evicted first");
        assert!(guard.get_entry(&paths[count - 1]).is_some(), "newest entry must remain cached");
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn rapid_set_state_writes_hit_seat_record_cache() {
    let root = std::env::temp_dir().join(format!("seat-wt-rchar-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let sink = crate::effects::sinks::FleetEffectSink::new(&root, crate::effects::EffectsConfig::default());
    let pad = "v".repeat(10 * 1024);
    let state_path = root.join("session-state/lead-hand/s-rapid.json");
    let start = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
    for v in 0..25i64 {
        let eff = crate::effects::ValidatedEffect {
            op: "set_state".into(),
            args: serde_json::json!({
                "rule": "lead-hand", "session": "s-rapid", "expect": v,
                "value": { "n": v, "pad": &pad }
            }).as_object().unwrap().clone(),
        };
        let rcpt = crate::effects::Receipt { call_id: format!("c{v}"), index: 0 };
        crate::effects::Sink::apply(&sink, &rcpt, &eff).unwrap();
        let got = super::read_json_cached(&state_path).unwrap().expect("cached state");
        assert_eq!(got["version"], v + 1);
    }
    let delta = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(start);
    let _ = std::fs::remove_dir_all(&root);
    assert!(delta < 16 * 1024, "25 rapid set_state + read_json_cached cycles read {delta} B (expected < 16 KiB)");
}

#[test]
fn slow_session_start_scores_from_ask_time_not_composition_time() {
    use serde_json::{json, Value};
    use std::io::Write as _;
    let root = std::env::temp_dir().join(format!("fleetd-hooks-fold-asked-at-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let global = root.join("_global");
    let state_root = global.join("fleetd-front");
    let store = state_root.join(".state").join("powercompact");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::create_dir_all(&store).unwrap();

    let transcript = root.join("s-fold.jsonl");
    let mut f = std::fs::File::create(&transcript).unwrap();
    writeln!(
        f,
        "{}",
        json!({"type": "user", "turnOrigin": "human", "origin": {"kind": "human"}, "promptSource": "typed",
               "sessionId": "s-fold", "promptId": "prompt-0", "uuid": "uuid-0",
               "timestamp": "2026-12-05T08:00:00.000Z", "isSidechain": false,
               "message": {"role": "user", "content": "the first fold's words"}})
    )
    .unwrap();

    let settings = std::collections::BTreeMap::from([("inject.enabled".into(), json!(true))]);
    let environ = std::collections::BTreeMap::from([
        ("HOME".into(), global.to_string_lossy().into_owned()),
        ("FLEET_CHAT_NAME".into(), "heron".into()),
        ("FLEET_POWER_COMPACT".into(), "1".into()),
    ]);
    let mut payload = crate::Object::new();
    payload.insert("session_id".into(), json!("s-fold"));
    payload.insert("transcript_path".into(), json!(transcript.to_string_lossy()));
    payload.insert("cwd".into(), json!(global.to_string_lossy()));
    payload.insert("source".into(), json!("compact"));

    let (_hint, pre_eff) = crate::powercompact::precompact(&global, &settings, &environ, &payload, Some("heron"), false);
    crate::powercompact::settle_precompact(&global, &settings, pre_eff.as_ref().expect("precompact effect"));

    // The kept client missed its deadline first and claimed `after-start`.
    let missed = json!({"v": 1, "session_id": "s-fold", "fold_id": "", "after_fold": "start", "status": "fallback", "reason": "no-answer"});
    assert_eq!(fleetd_seats::carry::record_fold_score(&store, &missed).unwrap(), fleetd_seats::carry::FoldScore::Recorded);

    // Simulate SessionStart(compact) asked 2.5 s ago (> FOLD_OWN_SLACK_S), with Claude Code
    // writing this fold's own compact_boundary 0.3 s after the ask.
    let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
    let t_ask = now - 2.5;
    let boundary_ts = t_ask + 0.3;
    let secs = boundary_ts.floor() as i64;
    let nanos = ((boundary_ts - secs as f64) * 1e9).clamp(0.0, 999_999_999.0) as u32;
    let stamp = fleetd_infra::time::UtcTimestamp::from_unix_parts(secs, nanos).unwrap().to_string();
    writeln!(
        f,
        "{}",
        json!({"parentUuid": null, "isSidechain": false, "type": "system", "subtype": "compact_boundary",
               "content": "Conversation compacted", "uuid": "fold-0", "timestamp": stamp})
    )
    .unwrap();
    drop(f);

    let staged = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let fallback = std::sync::Arc::new(std::sync::OnceLock::new());
    fallback.set(state_root.clone()).unwrap();
    let mut ctx = crate::facts::LiveFactContext::new(
        global.clone(),
        state_root.clone(),
        crate::facts::Scalars::from_payload_with_seat(crate::Event::SessionStart, &payload, Some("heron")),
        payload,
        environ,
        settings,
        crate::facts::FactCaps::default(),
        None,
    )
    .with_staged(std::sync::Arc::clone(&staged))
    .with_fallback_root(fallback);
    ctx.now_epoch = t_ask;

    let actual = super::read_compaction_carry(&ctx, &Value::Null).expect("compaction.carry succeeds");
    let score_eff = staged
        .lock()
        .unwrap()
        .iter()
        .find(|e| e.op == crate::powercompact::SCORE)
        .cloned()
        .expect("powercompact_score staged");
    let receipt = fleetd_seats::carry::fold_receipt(actual["text"].as_str().unwrap()).expect("actual fold witness");
    assert_eq!(score_eff.args["row"]["alignment"]["receipt"], receipt);
    assert_eq!(score_eff.args["row"]["alignment"]["pre_lanes"], json!([]));
    let asked_at = score_eff.args["row"]["asked_at"].as_f64().expect("asked_at present");
    assert!(
        (asked_at - t_ask).abs() < 1e-3,
        "score asked_at ({asked_at}) must reflect call ask time ({t_ask}), not late composition time ({now})"
    );

    let env = crate::settle::record::Env { global_dir: &global, state_root: &state_root, settings: &ctx.settings, home: None };
    crate::powercompact::settle_score(&env, None, &score_eff, std::time::Duration::ZERO);
    let rows: Vec<Value> = std::fs::read_to_string(store.join("scores.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 1, "late fleetd score must dedup on after-start, not add a second row: {rows:?}");
    assert!(
        !store.join("folds").join("s-fold.after-fold-0.json").exists(),
        "late fleetd score must not poison the next fold's after-fold-0 claim"
    );
    let _ = std::fs::remove_dir_all(&root);
}

// danger: lost-data: a small memory profile takes the owner's words out of a compaction
#[test]
fn the_smallest_memory_profile_keeps_every_owner_word() {
    use serde_json::{json, Value};
    let root = std::env::temp_dir().join(format!("fleetd-hooks-profile-words-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let words: Vec<String> = (0..12).map(|i| format!("owner word number {i:02}")).collect();
    let carried = |label: &str, of: Value| -> String {
        let global = root.join(label).join("_global");
        let state_root = global.join("fleetd-front");
        std::fs::create_dir_all(state_root.join(".state/powercompact")).unwrap();
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64() as i64;
        let at = |ago: i64| fleetd_infra::time::UtcTimestamp::from_unix_parts(now - ago, 0).unwrap().to_string();
        let mut rows: Vec<String> = words.iter().enumerate().map(|(i, text)| {
            json!({"type": "user", "turnOrigin": "human", "origin": {"kind": "human"}, "promptSource": "typed", "sessionId": "s-small",
                   "promptId": format!("prompt-{i}"), "uuid": format!("uuid-{i}"), "timestamp": at(300 - i as i64), "isSidechain": false,
                   "message": {"role": "user", "content": text}}).to_string()
        }).collect();
        rows.push(json!({"type": "assistant", "sessionId": "s-small", "uuid": "answer-0", "timestamp": at(60),
                         "message": {"role": "assistant", "content": [{"type": "text", "text": "the seat's own newest step"}]}}).to_string());
        let transcript = root.join(label).join("s-small.jsonl");
        std::fs::write(&transcript, rows.join("\n") + "\n").unwrap();
        let settings = std::collections::BTreeMap::from([
            ("inject.enabled".into(), json!(true)),
            ("compaction.profile_of".into(), of),
            ("compaction.profiles".into(), json!(["least:compaction.powercompact_tail_tokens=0", "least:compaction.carry_max_pct=1",
                "least:compaction.rules_chars=0"])),
        ]);
        let environ = std::collections::BTreeMap::from([
            ("HOME".into(), global.to_string_lossy().into_owned()),
            ("FLEET_CHAT_NAME".into(), "heron".into()),
            ("FLEET_POWER_COMPACT".into(), "1".into()),
        ]);
        let mut payload = crate::Object::new();
        for (k, v) in [("session_id", json!("s-small")), ("transcript_path", json!(transcript)), ("cwd", json!(global)), ("source", json!("compact"))] {
            payload.insert(k.into(), v);
        }
        let (_, effect) = crate::powercompact::precompact(&global, &settings, &environ, &payload, Some("heron"), false);
        crate::powercompact::settle_precompact(&global, &settings, effect.as_ref().expect("precompact effect"));
        let fallback = std::sync::Arc::new(std::sync::OnceLock::new());
        fallback.set(state_root.clone()).unwrap();
        let scalars = crate::facts::Scalars::from_payload_with_seat(crate::Event::SessionStart, &payload, Some("heron"));
        let ctx = crate::facts::LiveFactContext::new(global, state_root, scalars, payload, environ, settings, crate::facts::FactCaps::default(), None)
            .with_fallback_root(fallback);
        super::read_compaction_carry(&ctx, &Value::Null).expect("compaction.carry succeeds").to_string()
    };
    let (today, least) = (carried("today", json!([])), carried("least", json!(["heron=least"])));
    assert!(today.contains("own newest step") && !least.contains("own newest step"), "the profile is read: {today}\n\n{least}");
    for word in &words {
        assert!(least.contains(word.as_str()), "{word} is gone: {least}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

// danger: lost-data: compaction.carry must carry the post-compaction skills line on both power-compact and plain arms
#[test]
fn compaction_carry_includes_skills_pointer_on_fold_and_plain_arms() {
    use serde_json::{json, Value};
    let root = std::env::temp_dir().join(format!("fleetd-hooks-skills-carry-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (global, state_root) = (root.join("global"), root.join("state"));
    std::fs::create_dir_all(state_root.join("seats")).unwrap();
    for sk in ["away", "commonsense", "generalize", "learn", "meld"] {
        let d = global.join("skills-hub").join(sk);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("SKILL.md"), format!("# {sk}\n")).unwrap();
    }
    let tr = root.join("sess.jsonl");
    let body = [
        json!({"type":"user","uuid":"u1","timestamp":"2026-12-24T12:00:00Z","message":{"role":"user","content":"check this"}}),
        json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"learn"}}]}}),
        json!({"type":"system","subtype":"compact_boundary"}),
        json!({"type":"attachment","attachment":{"type":"invoked_skills","skills":[{"name":"away"}]}}),
    ]
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    std::fs::write(&tr, body).unwrap();
    let settings = std::collections::BTreeMap::from([
        ("inject.enabled".into(), json!(true)),
        ("skills.front".into(), json!(["away", "commonsense", "generalize", "learn", "meld"])),
    ]);
    let run = |power: bool, with_tr: bool| -> String {
        let mut env = std::collections::BTreeMap::from([("HOME".into(), global.to_string_lossy().into_owned()), ("FLEET_CHAT_NAME".into(), "heron".into())]);
        if power { env.insert("FLEET_POWER_COMPACT".into(), "1".into()); }
        let mut payload = crate::Object::from_iter([("session_id".into(), json!(if power { "s-pow" } else { "s-plain" })), ("cwd".into(), json!(global)), ("source".into(), json!("compact"))]);
        if with_tr { payload.insert("transcript_path".into(), json!(tr)); }
        if power {
            let (_, eff) = crate::powercompact::precompact(&global, &settings, &env, &payload, Some("heron"), false);
            crate::powercompact::settle_precompact(&global, &settings, eff.as_ref().expect("precompact effect"));
        }
        let fb = std::sync::Arc::new(std::sync::OnceLock::new());
        fb.set(state_root.clone()).unwrap();
        let scalars = crate::facts::Scalars::from_payload_with_seat(crate::Event::SessionStart, &payload, Some("heron"));
        let ctx = crate::facts::LiveFactContext::new(global.clone(), state_root.clone(), scalars, payload, env, settings.clone(), crate::facts::FactCaps::default(), None).with_fallback_root(fb);
        super::read_compaction_carry(&ctx, &Value::Null).expect("carry")["text"].as_str().unwrap_or("").to_string()
    };
    let pow = run(true, true);
    assert!(pow.contains("used before compaction: learn") && pow.contains("standing: commonsense, generalize, meld") && !pow.contains("away"), "fold arm: {pow}");
    let plain = run(false, false);
    assert!(plain.contains("standing: away, commonsense, generalize, learn, meld"), "plain arm (opencode/devin): {plain}");
    let _ = std::fs::remove_dir_all(&root);
}

// danger: lost-data: OpenCode carries no transcript_path, so used_skills must ride payload.used_skills and reserve room ahead of typed_messages
#[test]
fn plain_compaction_carry_carries_payload_used_skills_ahead_of_long_typed_messages() {
    use serde_json::{json, Value};
    let root = std::env::temp_dir().join(format!("fleetd-hooks-opencode-skills-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (global, state_root) = (root.join("global"), root.join("state"));
    std::fs::create_dir_all(state_root.join("seats")).unwrap();
    for sk in ["away", "commonsense", "generalize", "learn", "meld", "onboard", "tdd"] {
        let d = global.join("skills-hub").join(sk);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("SKILL.md"), format!("# {sk}\n")).unwrap();
    }
    let settings = std::collections::BTreeMap::from([
        ("inject.enabled".into(), json!(true)),
        ("powercompact.enabled".into(), json!(false)),
        ("compaction.block_chars".into(), json!(2400)),
        ("skills.front".into(), json!(["away", "commonsense", "generalize", "learn", "meld"])),
    ]);
    let optin_dir = global.join(".state/powercompact");
    std::fs::create_dir_all(&optin_dir).unwrap();
    std::fs::write(optin_dir.join("optin-seats.json"), json!({"oc-seat": {"inline_max_bytes": 2400}}).to_string()).unwrap();
    let env = std::collections::BTreeMap::from([
        ("HOME".into(), global.to_string_lossy().into_owned()),
        ("FLEET_CHAT_NAME".into(), "oc-seat".into()),
    ]);
    let long_msg = "owner prompt text ".repeat(55);
    let fill_msg = "short filler line ".repeat(12);
    let payload = crate::Object::from_iter([
        ("session_id".into(), json!("ses_oc_skills")),
        ("cwd".into(), json!(global)),
        ("source".into(), json!("compact")),
        ("used_skills".into(), json!(["onboard", "tdd"])),
        ("typed_messages".into(), json!([
            {"text": long_msg, "at": "2026-12-24T12:03:00Z"},
            {"text": long_msg, "at": "2026-12-24T12:02:00Z"},
            {"text": fill_msg, "at": "2026-12-24T12:01:00Z"},
            {"text": fill_msg, "at": "2026-12-24T12:00:00Z"},
        ])),
    ]);
    let fb = std::sync::Arc::new(std::sync::OnceLock::new());
    fb.set(state_root.clone()).unwrap();
    let scalars = crate::facts::Scalars::from_payload_with_seat(crate::Event::SessionStart, &payload, Some("oc-seat"));
    let ctx = crate::facts::LiveFactContext::new(global.clone(), state_root.clone(), scalars, payload, env, settings, crate::facts::FactCaps::default(), None).with_fallback_root(fb);
    let text = super::read_compaction_carry(&ctx, &Value::Null).expect("carry")["text"].as_str().unwrap_or("").to_string();
    assert!(text.contains("used before compaction: onboard, tdd"), "payload.used_skills missing: {text}");
    assert!(text.contains("standing: away, commonsense, generalize, learn, meld"), "standing skills crowded out by typed_messages: {text}");
    assert!(text.len() <= 2400, "carry must still stay inside inline_max_bytes (len={}): {text}", text.len());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fold_compaction_carry_keeps_owner_named_skills_across_earlier_spans_without_path_false_positives() {
    use serde_json::{json, Value};
    let root = std::env::temp_dir().join(format!("fleetd-hooks-owner-named-skills-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (global, state_root) = (root.join("global"), root.join("state"));
    std::fs::create_dir_all(state_root.join("seats")).unwrap();
    std::fs::create_dir_all(global.join(".state/powercompact")).unwrap();
    for sk in ["away", "build", "fix", "learn", "meld", "orca-cli", "reframe", "sop"] {
        let d = global.join("skills-hub").join(sk);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("SKILL.md"), format!("# {sk}\n")).unwrap();
    }
    let tr = root.join("sess.jsonl");
    let lines = [
        json!({
            "type": "user",
            "turnOrigin": "human",
            "origin": {"kind": "human"},
            "promptSource": "typed",
            "sessionId": "s-owner-skills",
            "promptId": "prompt-0",
            "uuid": "u-owner-1",
            "isSidechain": false,
            "timestamp": "2026-12-22T11:38:35.641Z",
            "message": {"role": "user", "content": "im /away just food for thought for you to /reframe if needed and use /SOP and $orca-cli (ignore /build/foo, http://host/fix, and/or, /nonexistent-skill)"}
        }),
        json!({
            "type": "user",
            "uuid": "u-peer-1",
            "timestamp": "2026-12-22T12:00:00.000Z",
            "message": {"role": "user", "content": "[fleet chat] peer says /learn"}
        }),
        json!({"type": "system", "subtype": "compact_boundary", "timestamp": "2026-12-23T01:00:00.000Z"}),
        json!({"type": "assistant", "timestamp": "2026-12-24T02:00:00.000Z", "message": {"role": "assistant", "content": [{"type": "text", "text": "working"}]}}),
        json!({"type": "system", "subtype": "compact_boundary", "timestamp": "2026-12-25T13:15:41.000Z"}),
        json!({"type": "attachment", "timestamp": "2026-12-25T13:15:41.018Z", "attachment": {"type": "invoked_skills", "skills": [{"name": "away", "content": "..."}]}}),
    ];
    std::fs::write(&tr, lines.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n") + "\n").unwrap();
    let settings = std::collections::BTreeMap::from([
        ("inject.enabled".into(), json!(true)),
        ("skills.front".into(), json!(["away", "build", "fix", "learn", "meld"])),
    ]);
    let env = std::collections::BTreeMap::from([
        ("HOME".into(), global.to_string_lossy().into_owned()),
        ("FLEET_CHAT_NAME".into(), "heron".into()),
        ("FLEET_POWER_COMPACT".into(), "1".into()),
    ]);
    let payload = crate::Object::from_iter([
        ("session_id".into(), json!("s-owner-skills")),
        ("cwd".into(), json!(global)),
        ("source".into(), json!("compact")),
        ("transcript_path".into(), json!(tr)),
    ]);
    let (_, eff) = crate::powercompact::precompact(&global, &settings, &env, &payload, Some("heron"), false);
    crate::powercompact::settle_precompact(&global, &settings, eff.as_ref().expect("precompact effect"));
    let fb = std::sync::Arc::new(std::sync::OnceLock::new());
    fb.set(state_root.clone()).unwrap();
    let scalars = crate::facts::Scalars::from_payload_with_seat(crate::Event::SessionStart, &payload, Some("heron"));
    let ctx = crate::facts::LiveFactContext::new(global.clone(), state_root.clone(), scalars, payload, env, settings, crate::facts::FactCaps::default(), None).with_fallback_root(fb);
    let text = super::read_compaction_carry(&ctx, &Value::Null).expect("carry")["text"].as_str().unwrap_or("").to_string();
    let skills_line = text.lines().find(|l| l.starts_with("SKILLS (reload if needed): ")).unwrap_or("");
    assert!(skills_line.contains("named by owner: "), "missing owner-named skills section: {skills_line}");
    for sk in ["reframe", "sop", "orca-cli"] {
        assert!(skills_line.contains(sk), "owner-named skill `{sk}` missing from SKILLS line: {skills_line}");
    }
    assert!(!skills_line.contains("away") && !skills_line.contains("nonexistent-skill"), "restored/invalid skill leaked: {skills_line}");
    let owner_part = skills_line.split("named by owner: ").nth(1).unwrap_or("").split(';').next().unwrap_or("");
    assert!(!owner_part.contains("build") && !owner_part.contains("fix") && !owner_part.contains("learn"), "path/url/peer false positive in named by owner: {skills_line}");
    let _ = std::fs::remove_dir_all(&root);
}
