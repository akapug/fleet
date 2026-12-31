use super::*;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_global(tag: &str) -> std::path::PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("g5-owner-prov-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join(".state")).unwrap();
    dir
}

fn thread_rchar() -> u64 {
    fleetd_infra::proc::thread_read_bytes().expect("read /proc/thread-self/io rchar")
}

#[test]
fn recipients_see_registration_in_existing_large_family_on_next_read() {
    let global = temp_global("new-recipient");
    let family = global.join("seats/family");
    for n in 0..40 {
        fs::create_dir_all(family.join(format!("seat-{n}"))).unwrap();
    }
    let settings = Settings::new();
    let first = Ledgers::new(&global, &settings);
    assert!(first.recipients().is_empty());
    fs::write(family.join("seat-1/register.json"), br#"{"session":"fresh","seat":"new-seat"}"#).unwrap();
    let next = Ledgers::new(&global, &settings);
    assert_eq!(next.recipients().get("new-seat").map(String::as_str), Some("fresh"));
    assert!(next.applies(Some("new-seat"), Some("fresh")));
    assert!(!next.applies(Some("new-seat"), Some("other")));
    fs::remove_dir_all(global).unwrap();
}

#[test]
fn ledgers_cache_cuts_rchar_and_invalidates_on_mutate_append_truncate_and_register_edit() {
    let global = temp_global("rchar-and-invalidation");
    let state = global.join(".state");

    // 1. ~400 KiB resumeturn.json
    let mut resume_root = Map::new();
    for i in 0..160usize {
        let text = format!("resume-inj-{i:04}-{}", "a".repeat(2300));
        let digest = sha256_hex(text.as_bytes());
        resume_root.insert(
            format!("seat-{i:03}"),
            serde_json::json!({
                "typed_injections": {
                    format!("gen-{i}"): {
                        "generation": format!("gen-{i}"),
                        "text": text,
                        "digest": digest,
                    }
                }
            }),
        );
    }
    let resume_path = state.join("resumeturn.json");
    fs::write(&resume_path, serde_json::to_vec(&Value::Object(resume_root.clone())).unwrap()).unwrap();

    // 2. ~360 KiB relaytexts.json (recipient lookup is lazy on digest match)
    let mut relay_records = Vec::with_capacity(200);
    for i in 0..200usize {
        relay_records.push(serde_json::json!({
            "via": "relay",
            "to": "other-seat",
            "digest": sha256_hex(format!("relay-msg-{i}").as_bytes()),
            "at": 1_700_000_000.0 + i as f64,
            "pad": "b".repeat(1650),
        }));
    }
    let relay_path = state.join("relaytexts.json");
    let mut relay_doc = serde_json::json!({
        "records": relay_records,
        "pruned": {"other-seat": 1_600_000_000.0},
    });
    fs::write(&relay_path, serde_json::to_vec(&relay_doc).unwrap()).unwrap();

    // 3. ~440 KiB panetyped.jsonl
    let pane_path = fleetd_infra::panetyped::path(&global);
    let mut pane_buf = String::with_capacity(460_000);
    for i in 0..220usize {
        let line = serde_json::json!({
            "at": 1_700_000_000.0 + i as f64,
            "chars": 16,
            "digest": sha256_hex(format!("pane-send-{i}").as_bytes()),
            "to": "other-seat",
            "via": "tmux",
            "pad": "c".repeat(1850),
        });
        pane_buf.push_str(&line.to_string());
        pane_buf.push('\n');
    }
    fs::write(&pane_path, pane_buf.as_bytes()).unwrap();

    // 4. Seat registers under <global>/seats/<family>/<seat>/register.json
    for i in 0..10usize {
        let sdir = global.join(format!("seats/fam-{i}/seat-{i}"));
        fs::create_dir_all(&sdir).unwrap();
        fs::write(
            sdir.join("register.json"),
            serde_json::json!({
                "session": format!("sess-other-{i}"),
                "seat": format!("other-seat-{i}"),
                "handle": format!("h-{i}"),
            })
            .to_string(),
        )
        .unwrap();
    }
    let target_reg_dir = global.join("seats/fam-target/target-seat");
    fs::create_dir_all(&target_reg_dir).unwrap();
    let target_reg = target_reg_dir.join("register.json");
    fs::write(
        &target_reg,
        serde_json::json!({"session": "sess-other-mapped", "seat": "alias-seat", "handle": "h-target"}).to_string(),
    )
    .unwrap();

    let settings = Settings::new();

    let owner_prompt = Value::String("genuine owner prompt not sent by fleet".into());
    let ts_val = Value::String("2026-12-14T18:00:00Z".into());
    let ts_epoch = UtcTimestamp::parse_iso_utc("2026-12-14T18:00:00Z").unwrap().as_unix_f64();

    // Large documents must not enter the stamp cache during the same racy-write window
    // as small ones. Start the cold/warm measurement on a stable fixture.
    let recent = Ledgers::new(&global, &settings);
    assert_eq!(recent.pane_sends().unwrap().len(), 220);
    if !FileStamp::from_meta(&fs::metadata(&pane_path).unwrap()).settled() {
        let held = ledger_cache().lock().unwrap_or_else(|e| e.into_inner());
        assert!(held.sends.get_entry(&pane_path).is_none());
    }
    let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
    // Cold fill (1 call)
    let r_cold_0 = thread_rchar();
    let t_cold_0 = Instant::now();
    let cold_ans = Ledgers::new(&global, &settings).fleet_typed(Some(&owner_prompt), Some(&ts_val), Some("sess-target"));
    let cold_ms = t_cold_0.elapsed().as_secs_f64() * 1000.0;
    let cold_rchar = thread_rchar().saturating_sub(r_cold_0);
    assert_eq!(cold_ans, Some(false), "genuine prompt must read as not fleet-typed");
    assert!(cold_rchar >= 1_000_000, "cold fill must read >= 1 MiB of ledgers, got {cold_rchar}");

    // 20 warm calls
    let r_warm_0 = thread_rchar();
    let t_warm_0 = Instant::now();
    for _ in 0..20 {
        let ans = Ledgers::new(&global, &settings).fleet_typed(Some(&owner_prompt), Some(&ts_val), Some("sess-target"));
        assert_eq!(ans, Some(false));
    }
    let warm_total_ms = t_warm_0.elapsed().as_secs_f64() * 1000.0;
    let warm_avg_ms = warm_total_ms / 20.0;
    let warm_total_rchar = thread_rchar().saturating_sub(r_warm_0);
    let warm_per_call = warm_total_rchar / 20;
    eprintln!(
        "AB_OWNER_PROV_LEDGER_CACHE: cold_rchar={cold_rchar}B ({cold_ms:.2}ms) warm_20_rchar={warm_total_rchar}B ({warm_per_call}B/call, {warm_avg_ms:.3}ms/call)"
    );
    // Cold-vs-warm per-call rchar must drop by >15x (total across 20 warm calls < cold_rchar).
    assert!(
        warm_total_rchar * 15 < cold_rchar * 20 && warm_per_call < cold_rchar / 15,
        "expected >15x rchar reduction: cold={cold_rchar}B/call warm={warm_per_call}B/call (20-call total={warm_total_rchar}B)"
    );

    drop(_clk); // Later writes must be fresh, not three seconds old.
    // Mutation 1: atomic replacement of resumeturn.json invalidates immediately.
    let inj_prompt = "newly injected resume prompt text";
    let inj_digest = sha256_hex(inj_prompt.as_bytes());
    resume_root.insert(
        "seat-new".into(),
        serde_json::json!({
            "typed_injections": {
                "gen-new": {"generation": "gen-new", "text": inj_prompt, "digest": inj_digest}
            }
        }),
    );
    fleetd_infra::fs::replace_atomic(
        &resume_path,
        &serde_json::to_vec(&Value::Object(resume_root.clone())).unwrap(),
        fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
    )
    .unwrap();
    assert_eq!(
        Ledgers::new(&global, &settings).fleet_typed(Some(&Value::String(inj_prompt.into())), Some(&ts_val), Some("sess-target")),
        Some(true),
        "atomic replace of resumeturn.json must invalidate immediately"
    );

    // Mutation 2: rewrite of relaytexts.json invalidates immediately.
    let relay_prompt = "newly relayed machine text";
    let relay_digest = sha256_hex(relay_prompt.as_bytes());
    relay_doc["records"].as_array_mut().unwrap().push(serde_json::json!({
        "via": "relay",
        "to": "sess-target",
        "digest": relay_digest,
        "at": ts_epoch - 5.0,
    }));
    fs::write(&relay_path, serde_json::to_vec(&relay_doc).unwrap()).unwrap();
    assert_eq!(
        Ledgers::new(&global, &settings).fleet_typed(Some(&Value::String(relay_prompt.into())), Some(&ts_val), Some("sess-target")),
        Some(true),
        "rewrite of relaytexts.json must invalidate immediately"
    );

    // Mutation 3: append to panetyped.jsonl invalidates immediately AND reads only the delta (< 16 KiB).
    let pane_prompt = "freshly pane typed line";
    let pane_digest = sha256_hex(folded(pane_prompt).as_bytes());
    {
        let mut f = OpenOptions::new().append(true).open(&pane_path).unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "at": ts_epoch - 3.0,
                "chars": pane_prompt.chars().count(),
                "digest": pane_digest,
                "to": "alias-seat",
                "via": "tmux",
            })
        )
        .unwrap();
        f.flush().unwrap();
    }
    // Currently alias-seat maps to sess-other-mapped (not sess-target), so it does NOT apply to sess-target yet.
    // Isolate the append read from the just-rewritten injection and relay documents, which
    // must still be reread until settled. Keep the end-to-end classification assertion below.
    let ledgers = Ledgers::new(&global, &settings);
    ledgers.typed_injections().unwrap();
    ledgers.relays().unwrap();
    let r_inc_0 = thread_rchar();
    let ans_other = ledgers.fleet_typed(
        Some(&Value::String(pane_prompt.into())),
        Some(&ts_val),
        Some("sess-target"),
    );
    let inc_rchar = thread_rchar().saturating_sub(r_inc_0);
    assert_eq!(ans_other, Some(false), "send to alias-seat (mapped to sess-other-mapped) must not apply to sess-target");
    eprintln!("AB_OWNER_PROV_PANETYPED_APPEND: delta_rchar={inc_rchar}B (file ~440 KiB)");
    assert!(
        inc_rchar < 16 * 1024,
        "panetyped.jsonl append should incrementally read < 16 KiB, read {inc_rchar}B"
    );

    // Mutation 4: in-place mutation of register.json twice in the same millisecond immediately updates recipients().
    fs::write(
        &target_reg,
        serde_json::json!({"session": "sess-target", "seat": "alias-seat", "handle": "h-target"}).to_string(),
    )
    .unwrap();
    assert_eq!(
        Ledgers::new(&global, &settings).fleet_typed(
            Some(&Value::String(pane_prompt.into())),
            Some(&ts_val),
            Some("sess-target"),
        ),
        Some(true),
        "in-place edit of register.json must immediately map alias-seat -> sess-target"
    );
    // Second immediate in-place edit (exact same byte length as the first!)
    fs::write(
        &target_reg,
        serde_json::json!({"session": "sess-other2", "seat": "alias-seat", "handle": "h-target"}).to_string(),
    )
    .unwrap();
    assert_eq!(
        Ledgers::new(&global, &settings).fleet_typed(
            Some(&Value::String(pane_prompt.into())),
            Some(&ts_val),
            Some("sess-target"),
        ),
        Some(false),
        "second same-length in-place edit of register.json must immediately invalidate"
    );

    // Mutation 5: truncation/rewrite of panetyped.jsonl removing the appended send falls back cleanly.
    fs::write(&pane_path, pane_buf.as_bytes()).unwrap();
    assert_eq!(
        Ledgers::new(&global, &settings).fleet_typed(
            Some(&Value::String(pane_prompt.into())),
            Some(&ts_val),
            Some("sess-other-mapped"),
        ),
        Some(false),
        "truncating panetyped.jsonl must immediately invalidate cached sends"
    );

    // Mutation 6: fail-closed on corrupt resumeturn.json (never caches errors) and recovers on restore.
    fs::write(&resume_path, b"{corrupt json").unwrap();
    assert_eq!(
        Ledgers::new(&global, &settings).fleet_typed(Some(&owner_prompt), Some(&ts_val), Some("sess-target")),
        None,
        "corrupt resumeturn.json must fail closed as UNKNOWN (None)"
    );
    fs::write(&resume_path, serde_json::to_vec(&Value::Object(resume_root)).unwrap()).unwrap();
    assert_eq!(
        Ledgers::new(&global, &settings).fleet_typed(Some(&owner_prompt), Some(&ts_val), Some("sess-target")),
        Some(false),
        "restoring valid resumeturn.json must immediately recover"
    );

    // Mutation 7: symlink fails closed (never follows symlinks).
    let link_target = state.join("real_resume.json");
    fs::write(&link_target, b"{}").unwrap();
    fs::remove_file(&resume_path).unwrap();
    std::os::unix::fs::symlink(&link_target, &resume_path).unwrap();
    assert_eq!(
        Ledgers::new(&global, &settings).fleet_typed(Some(&owner_prompt), Some(&ts_val), Some("sess-target")),
        None,
        "symlink resumeturn.json must fail closed as UNKNOWN (None)"
    );

    let _ = fs::remove_dir_all(&global);
}

#[test]
fn turn_door_short_circuits_non_command_prompts_without_reading_ledgers() {
    let global = temp_global("turn-door-short-circuit");
    let state = global.join(".state");
    let chat = global.join("chat");
    fs::create_dir_all(&chat).unwrap();

    // Populate a cold ~400 KiB resumeturn.json that would be read if turn_door ran provenance first.
    let mut resume_root = Map::new();
    for i in 0..160usize {
        let text = format!("td-inj-{i:04}-{}", "z".repeat(2300));
        let digest = sha256_hex(text.as_bytes());
        resume_root.insert(
            format!("seat-{i:03}"),
            serde_json::json!({
                "typed_injections": {
                    format!("gen-{i}"): {"generation": format!("gen-{i}"), "text": text, "digest": digest}
                }
            }),
        );
    }
    fs::write(
        state.join("resumeturn.json"),
        serde_json::to_vec(&Value::Object(resume_root)).unwrap(),
    )
    .unwrap();

    let session = "td-short-sess";
    let transcript = global.join(format!("{session}.jsonl"));
    let non_cmd = serde_json::json!({
        "type": "user",
        "isSidechain": false,
        "sessionId": session,
        "promptId": "pid-plain",
        "uuid": "u-plain",
        "timestamp": "2026-12-14T18:00:00Z",
        "origin": {"kind": "human"},
        "promptSource": "typed",
        "turnOrigin": "human",
        "message": {"role": "user", "content": "just a normal coding prompt"},
    });
    let away_cmd = serde_json::json!({
        "type": "user",
        "isSidechain": false,
        "sessionId": session,
        "promptId": "pid-away",
        "uuid": "u-away",
        "timestamp": "2026-12-14T18:00:01Z",
        "origin": {"kind": "human"},
        "promptSource": "typed",
        "turnOrigin": "human",
        "message": {"role": "user", "content": "/away stepping out"},
    });
    fs::write(&transcript, format!("{non_cmd}\n{away_cmd}\n")).unwrap();

    let env = BTreeMap::from([
        ("FLEET_CHAT_NAME".to_string(), "test-seat".to_string()),
        ("FLEET_CHAT_ROOM".to_string(), "main".to_string()),
    ]);
    let settings = Settings::new();
    let make_payload = |pid: &str| {
        let Value::Object(m) = serde_json::json!({
            "hook_event_name": "PreToolUse",
            "session_id": session,
            "prompt_id": pid,
            "transcript_path": transcript.to_string_lossy(),
        }) else {
            unreachable!()
        };
        m
    };

    // Non-command prompt must short-circuit BEFORE reading the cold 400 KiB resumeturn.json.
    let r0 = thread_rchar();
    let none_eff = super::super::turn_door::effect(&global, &make_payload("pid-plain"), &chat, &env, &settings);
    let non_cmd_rchar = thread_rchar().saturating_sub(r0);
    assert!(none_eff.is_none(), "normal prompt must emit no turn_door effect");
    assert!(
        non_cmd_rchar < 16 * 1024,
        "non-command PreToolUse read {non_cmd_rchar}B (must not read cold 400 KiB resumeturn.json)"
    );

    // Actual `/away` command must still run provenance and emit the turn_door effect.
    let away_eff = super::super::turn_door::effect(&global, &make_payload("pid-away"), &chat, &env, &settings);
    assert!(away_eff.is_some(), "owner /away prompt must still emit turn_door effect");

    let _ = fs::remove_dir_all(&global);
}

#[test]
fn scratch_skip_reason_enforces_component_boundaries_symlinks_and_claude_encoded_dirs() {
    let global = temp_global("scratch-boundaries");
    let real_dir = global.join("real-workspace");
    let link_to_tmp = real_dir.join("link-into-tmp");
    let tmp_target = std::env::temp_dir().join(format!("g5-ow-symlink-target-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_target);
    fs::create_dir_all(&real_dir).unwrap();
    fs::create_dir_all(&tmp_target).unwrap();
    std::os::unix::fs::symlink(&tmp_target, &link_to_tmp).unwrap();

    let mut settings = Settings::new();
    settings.insert("launch.workspace_fab_scratch".into(), Value::from("/srv/op/scratch"));
    settings.insert("ram.work_tmp".into(), Value::from("/work/tmp"));
    let ledgers = Ledgers::new(&global, &settings);

    for ok in ["/srv/op/scratchpad", "/srv/op/scratch-notes", "/tmp2/real", "/tmp/x/../../srv/op/dev"] {
        assert_eq!(ledgers.scratch_skip_reason(None, Some(ok), None), None, "must keep {ok}");
    }
    let link_child = link_to_tmp.join("missing-sub").to_string_lossy().into_owned();
    for bad in ["/srv/op/scratch", "/srv/op/scratch/sub", "/work/tmp/fleetrt-live", "/srv/op/dev/../../../tmp/run", &link_child] {
        assert_eq!(ledgers.scratch_skip_reason(None, Some(bad), None), Some(ScratchSkipReason::Workspace), "must reject {bad}");
    }
    assert_eq!(
        ledgers.scratch_skip_reason(None, None, Some(Path::new("/home/op/.claude/projects/-tmp-probe/s.jsonl"))),
        Some(ScratchSkipReason::EncodedProject)
    );
    assert_eq!(ledgers.scratch_skip_reason(None, None, Some(Path::new("/home/op/.claude/projects/-srv-op-scratchpad/s.jsonl"))), None);
    assert_eq!(
        ledgers.scratch_skip_reason(None, Some("/srv/op/scratch-notes"), Some(Path::new("/home/op/.claude/projects/-srv-op-scratch-notes/s.jsonl"))),
        None
    );
    // Real Claude project folder whose agent cd'd into scratch keeps owner words; scratch project folder skips even with real cwd.
    let rec_scratch_cwd = serde_json::json!({"cwd": "/srv/op/scratch/run-1"});
    assert_eq!(
        ledgers.scratch_skip_reason(rec_scratch_cwd.as_object(), Some("/srv/op/scratch/run-1"), Some(Path::new("/home/op/.claude/projects/-srv-op-workspace-app/s.jsonl"))),
        None
    );
    let rec_real_cwd = serde_json::json!({"cwd": "/srv/op/workspace/app"});
    assert_eq!(
        ledgers.scratch_skip_reason(rec_real_cwd.as_object(), Some("/srv/op/workspace/app"), Some(Path::new("/home/op/.claude/projects/-srv-op-scratch-run-1/s.jsonl"))),
        Some(ScratchSkipReason::EncodedProject)
    );
    let before = scratch_skip_counts()["workspace_under_scratch"];
    ledgers.record_skip(ScratchSkipReason::Workspace);
    assert!(scratch_skip_counts()["workspace_under_scratch"] > before);

    let _ = fs::remove_dir_all(&tmp_target);
    let _ = fs::remove_dir_all(&global);
}

#[test]
fn blind_send_on_prior_record_does_not_poison_queued_after_typed_on_same_ledgers() {
    let global = temp_global("unconfirmed-reuse");
    let session = "sess-unconfirmed-reuse";
    let prefix = "[from beacons] hold.";
    let owner_tail = "------ actually fix the deploy";
    let epoch = |s: &str| UtcTimestamp::parse_iso_utc(s).unwrap().as_unix_f64();
    let pane_rows = [
        serde_json::json!({"at": epoch("2026-12-30T10:00:00Z"), "to": session, "via": "tmux"}),
        serde_json::json!({"at": epoch("2026-12-30T10:20:00Z"), "chars": prefix.chars().count(), "digest": sha256_hex(folded(prefix).as_bytes()), "to": session, "via": "tmux"}),
        serde_json::json!({"at": epoch("2026-12-30T10:40:00Z"), "to": session, "via": "tmux"}),
    ];
    fs::write(fleetd_infra::panetyped::path(&global), pane_rows.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n").unwrap();
    let obj = |v: Value| match v { Value::Object(m) => m, _ => unreachable!() };
    let open_blind = obj(serde_json::json!({
        "type": "user", "isSidechain": false, "sessionId": session, "promptId": "pid-open-blind", "uuid": "u-open-blind",
        "timestamp": "2026-12-30T10:00:05Z", "origin": {"kind": "human"}, "promptSource": "typed", "turnOrigin": "human",
        "message": {"role": "user", "content": "did i type this during a blind send"},
    }));
    let queued = |id: &str, ts: &str, prompt: &str| obj(serde_json::json!({
        "type": "attachment", "isSidechain": false, "sessionId": session, "uuid": format!("u-{id}"), "timestamp": ts,
        "attachment": {"type": "queued_command", "commandMode": "prompt", "humanTurn": true, "origin": {"kind": "human"}, "delivery_id": id, "timestamp": ts, "prompt": prompt},
    }));
    let queued_after_typed = queued("deliv-after-typed", "2026-12-30T10:20:05Z", &format!("{prefix}\n{owner_tail}"));
    let queued_blind = queued("deliv-blind", "2026-12-30T10:40:05Z", "another prompt during a blind send");
    let settings = Settings::new();

    // 1. Direct Ledgers reuse: blind open sets unconfirmed/blind; queued_after_typed must still resolve cleanly.
    let ledgers = Ledgers::new(&global, &settings);
    assert_eq!(ledgers.provenance(Some(&open_blind)), Provenance::Machine);
    assert!(ledgers.unconfirmed.get() && ledgers.blind.get());
    assert_eq!(ledgers.delivered_owner(&queued_after_typed).as_deref(), Some("deliv-after-typed"));
    assert_eq!(ledgers.last_blind_send(), None);

    // 2. StopTurn::provenance (admit_midturn = true) and leaves_owner_unanswered (reverse scan after blind queued).
    let turn_prov = StopTurn { session: session.to_owned(), open: open_blind.clone(), after: vec![queued_after_typed.clone()] };
    assert_eq!(turn_prov.provenance(&global, &settings, true), StopTurnProvenance::Owner);
    let turn_unans = StopTurn { session: session.to_owned(), open: open_blind.clone(), after: vec![queued_after_typed.clone(), queued_blind] };
    assert!(turn_unans.leaves_owner_unanswered(&global, &settings, "NOOP"));

    // 3. backfill_row_at still preserves blind-send detection and owner-after-typed extraction on the same Ledgers.
    assert_eq!(ledgers.backfill_row_at(&Value::Object(open_blind), None), Ok(None));
    assert_eq!(ledgers.last_blind_send(), Some((Some("tmux".to_owned()), Some(session.to_owned()))));
    let row = ledgers.backfill_row_at(&Value::Object(queued_after_typed), None).unwrap().unwrap();
    assert_eq!(row.get("text").and_then(Value::as_str), Some(owner_tail));
    assert_eq!(ledgers.last_blind_send(), None);

    let _ = fs::remove_dir_all(&global);
}
