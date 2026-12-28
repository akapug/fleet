    use super::*;
    use fleetd_infra::duty::Roster;
    use std::sync::Arc;

    struct NoRoster;
    impl Roster for NoRoster {
        fn known(&self, _name: &str) -> Option<bool> {
            None
        }
    }

    #[test]
    fn afterfx_compaction_policy_steers_hooks_duty() {
        let root = std::env::temp_dir().join(format!("g5-afterfx-settings-compact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();

        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        // Custom small thresholds: 8 KiB min_bytes, 10 s min_interval, 32 KiB burst, 20 s max_interval.
        let cfg = HooksDutyConfig {
            afterfx_compact: crate::settle::afterfx::CompactPolicy::new(8 * 1024, 10, 32 * 1024, 20),
            ..HooksDutyConfig::default()
        };
        let mut duty = HooksDuty::with_config(chain, cfg).unwrap();

        let journal_root = duty.journal_root();
        let file = crate::settle::afterfx::path(&journal_root);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();

        let t0 = Instant::now();
        let e0 = 80_000.0;
        let pad_init = "i".repeat(80);
        let mut buf = String::new();
        let mut idx = 0usize;
        // ~10 KiB initial journal: well under 256 KiB default, above custom 8 KiB min_bytes.
        while buf.len() < 10 * 1024 {
            let at = e0 - 3550.0 + (idx as f64) * 0.01;
            let row = json!({"op": "done", "k": format!("init_{idx:04}"), "t": format!("t{idx}"), "why": pad_init, "at": at});
            buf.push_str(&row.to_string());
            buf.push('\n');
            idx += 1;
        }
        std::fs::write(&file, &buf).unwrap();

        // Seed watermark at t0 (0 droppable -> zero-drop skip).
        duty.maybe_drain_afterfx_at(t0, e0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 0);

        // Append ~9 KiB of superseded pending+done rows (> custom 8 KiB min_bytes, < 256 KiB default).
        let append_superseded = |prefix: &str, target_bytes: usize, at: f64| {
            let mut extra = String::new();
            let mut n = 0usize;
            let pad = "c".repeat(120);
            while extra.len() < target_bytes {
                let k = format!("{prefix}_{n:05}");
                let t = format!("t_{prefix}_{n}");
                extra.push_str(&json!({"op": "pending", "k": k, "t": t, "pad": pad, "at": at}).to_string());
                extra.push('\n');
                extra.push_str(&json!({"op": "done", "k": k, "t": t, "at": at}).to_string());
                extra.push('\n');
                n += 1;
            }
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
            f.write_all(extra.as_bytes()).unwrap();
            let new_len = std::fs::metadata(&file).unwrap().len();
            let mut last = duty.afterfx_last.lock().unwrap();
            last.get_mut(&journal_root).unwrap().tracked_bytes = new_len;
        };

        append_superseded("g1", 9 * 1024, e0 + 5.0);
        // At +5 s (< custom 10 s min_interval): holds off.
        duty.maybe_drain_afterfx_at(t0 + Duration::from_secs(5), e0 + 5.0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 0, "must honor custom min_interval");
        // At +10 s (>= custom 10 s min_interval, well inside 60 s default): compacts!
        let t1 = t0 + Duration::from_secs(10);
        let e1 = e0 + 10.0;
        duty.maybe_drain_afterfx_at(t1, e1);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 1, "custom min_bytes + min_interval must compact at +10s");

        // Raise min_interval to 120 s, keep burst_bytes at 32 KiB.
        duty.config.afterfx_compact = crate::settle::afterfx::CompactPolicy::new(8 * 1024, 120, 32 * 1024, 20);
        append_superseded("g2", 9 * 1024, e1 + 30.0);
        // At +30 s (< 120 s min_interval): holds off!
        duty.maybe_drain_afterfx_at(t1 + Duration::from_secs(30), e1 + 30.0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 1, "raised min_interval=120 must suppress compaction at +30s");

        // Append another ~36 KiB burst (> custom 32 KiB burst_bytes, far below 8 MiB default):
        // triggers early inside the 120 s min_interval!
        append_superseded("burst", 36 * 1024, e1 + 35.0);
        let t2 = t1 + Duration::from_secs(35);
        let e2 = e1 + 35.0;
        duty.maybe_drain_afterfx_at(t2, e2);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 2, "custom burst_bytes must trigger early inside min_interval");

        // Set max_interval=20, min_interval=10; initial rows were at e0-3550 so at
        // e2+20 = e0+65 they are 3615 s old (> 3600 s retain_s). Sweep fires at +20 s (not 300 s)!
        duty.config.afterfx_compact = crate::settle::afterfx::CompactPolicy::new(8 * 1024, 10, 32 * 1024, 20);
        duty.maybe_drain_afterfx_at(t2 + Duration::from_secs(15), e2 + 15.0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 2, "must wait for custom max_interval=20");
        duty.maybe_drain_afterfx_at(t2 + Duration::from_secs(20), e2 + 20.0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 3, "custom max_interval=20 must reap expired rows");
        let sc = crate::settle::afterfx::scan(&journal_root);
        assert!(!sc.keys.contains_key("init_0000"), "expired initial rows must be reaped");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn afterfx_retry_backoff_settings_steer_hooks_duty_live() {
        let root = std::env::temp_dir().join(format!("g5-afterfx-settings-backoff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        std::fs::write(
            root.join("rules/fxprobe.ts"),
            r#"
export const descriptor = {
  id: "fxprobe",
  phase: "judge",
  cost: "cheap",
  events: ["PostToolUse"],
  facts: [],
  effects: ["record_event"],
};
export function judge(_facts: any, _host: any) {
  return { kind: "abstain", effects: [{ op: "record_event", args: { name: "probe.fx" } }] };
}
"#,
        )
        .unwrap();
        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        chain.rungs = vec!["fxprobe".into()];
        chain.environ.insert("HOME".into(), root.to_string_lossy().into_owned());
        // Short custom backoff: 4 s base, 8 s max (far below 15 s / 60 s defaults).
        let cfg = HooksDutyConfig {
            afterfx_retry: crate::settle::afterfx::RetryBackoffPolicy::new(4, 8),
            ..HooksDutyConfig::default()
        };
        let mut duty = HooksDuty::with_config(chain, cfg).unwrap();

        let blocker = duty.journal_root().join(".state/hook-events.jsonl");
        std::fs::create_dir_all(&blocker).unwrap();

        let mut req = Map::new();
        req.insert("event".into(), json!("PostToolUse"));
        req.insert(
            "payload".into(),
            json!({
                "hook_event_name": "PostToolUse",
                "session_id": "sess-backoff-setting",
                "prompt_id": "turn-1",
                "tool_use_id": "fail-b1",
                "tool_name": "Read",
                "tool_input": {"file_path": "/tmp/b1.txt"},
                "tool_response": {"type": "text"},
                "cwd": "/tmp"
            }),
        );
        let ans = duty
            .call(&DutyCall {
                op: "hook.policy",
                request: &req,
                caller: None,
                roster: &NoRoster,
                deadline: Instant::now() + Duration::from_secs(10),
            })
            .unwrap();
        duty.settled(ans[SETTLE].as_str().unwrap(), true);
        assert_eq!(duty.afterfx_retry_owed.load(Ordering::Relaxed), 1);

        let scans0 = duty.afterfx_scans.load(Ordering::Relaxed);
        let t0 = Instant::now();
        let e0 = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(100_000.0);

        // At +2 s (< 4 s custom base): no scan.
        duty.maybe_drain_afterfx_at(t0 + Duration::from_secs(2), e0 + 2.0);
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), scans0, "must wait for custom base backoff (4 s)");

        // At +5 s (>= 4 s custom base, well inside 15 s default): scans and doubles backoff to 8 s!
        let t1 = t0 + Duration::from_secs(5);
        let e1 = e0 + 5.0;
        duty.maybe_drain_afterfx_at(t1, e1);
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), scans0 + 1, "custom 4 s base backoff must fire at +5 s");

        // At t1 + 6 s (< 8 s doubled backoff): no scan.
        duty.maybe_drain_afterfx_at(t1 + Duration::from_secs(6), e1 + 6.0);
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), scans0 + 1, "must hold during 8 s doubled backoff");

        // At t1 + 8 s (>= 8 s custom max, well inside 30 s default): scans and stays capped at 8 s!
        let t2 = t1 + Duration::from_secs(8);
        let e2 = e1 + 8.0;
        duty.maybe_drain_afterfx_at(t2, e2);
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), scans0 + 2, "custom 8 s max backoff must cap doubling");

        // Update policy with inverted bounds (base=25 s, max=10 s -> clamped to 25 s):
        // next drain at t2 + 8 s picks up the policy and schedules +25 s backoff!
        duty.config.afterfx_retry = crate::settle::afterfx::RetryBackoffPolicy::new(25, 10);
        let t3 = t2 + Duration::from_secs(8);
        let e3 = e2 + 8.0;
        duty.maybe_drain_afterfx_at(t3, e3);
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), scans0 + 3);

        // At t3 + 12 s (< live 25 s clamped backoff): no scan.
        duty.maybe_drain_afterfx_at(t3 + Duration::from_secs(12), e3 + 12.0);
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), scans0 + 3, "live-raised base=25 (clamped max>=base) must hold at +12 s");

        // Lift blocker and advance to t3 + 25 s: scans and settles!
        std::fs::remove_dir(&blocker).unwrap();
        duty.maybe_drain_afterfx_at(t3 + Duration::from_secs(25), e3 + 25.0);
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), scans0 + 4);
        assert_eq!(duty.afterfx_retry_owed.load(Ordering::Relaxed), 0);
        assert!(blocker.is_file());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn process_started_and_age_read_via_infra() {
        let age = process_age_s().expect("process_age_s reads");
        assert!(age.is_finite() && (0.0..86_400.0).contains(&age), "unexpected age: {age}");
        let started = process_started().expect("process_started reads");
        let now = UtcTimestamp::now().expect("now").as_unix_f64();
        assert!(
            started.is_finite() && started > 1_700_000_000.0 && started <= now + 1.0,
            "unexpected started: {started} vs now {now}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn afterfx_steady_state_compaction_rchar_stays_bounded_with_parity_and_invalidation() {
        fn thread_rchar() -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("/proc/thread-self/io")
                .lines()
                .find_map(|line| line.strip_prefix("rchar:"))
                .and_then(|v| v.trim().parse().ok())
                .expect("rchar field")
        }

        let root = std::env::temp_dir().join(format!(
            "g5-afterfx-compaction-rchar-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        let cfg = HooksDutyConfig {
            afterfx_compact: crate::settle::afterfx::CompactPolicy::new(16 * 1024, 60, 512 * 1024, 300),
            ..HooksDutyConfig::default()
        };
        let duty = HooksDuty::with_config(chain, cfg).unwrap();

        let journal_root = duty.journal_root();
        let file = crate::settle::afterfx::path(&journal_root);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();

        let now_epoch = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(1_800_000_000.0);
        let t0 = Instant::now();
        let pad_why = "w".repeat(120);
        let mut seed = String::with_capacity(3 * 1024 * 1024 + 65536);
        let mut idx = 0usize;
        while seed.len() < 3 * 1024 * 1024 {
            let at = now_epoch - 600.0 + (idx as f64) * 0.001;
            seed.push_str(
                &json!({
                    "op": "done",
                    "k": format!("seed_{idx:05}"),
                    "t": format!("t_seed_{idx:05}"),
                    "why": pad_why,
                    "at": at
                })
                .to_string(),
            );
            seed.push('\n');
            idx += 1;
        }
        std::fs::write(&file, &seed).unwrap();

        // Cold pass: seeds watermark (and compaction index once cured).
        duty.maybe_drain_afterfx_at(t0, now_epoch);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 0);

        let make_settlement = |cid: &str, payload_blob: &str, at: f64| crate::settle::Settlement {
            call_id: cid.to_string(),
            event: Event::PostToolUse,
            payload: serde_json::json!({
                "tool_name": "Bash",
                "tool_response": payload_blob,
            })
            .as_object()
            .cloned()
            .unwrap()
            .into(),
            action: String::new(),
            stderr: String::new(),
            exit: 0,
            denied: false,
            at,
            after: Vec::new(),
            friction: Default::default(),
            reads: None,
            chat_name: Some("seat-rchar".into()),
            chat_dir: None,
            canonical: None,
            held_notes: Vec::new(),
        };

        let small_blob = "x".repeat(4096);
        let burst_blob = "B".repeat(700 * 1024);

        let r0 = thread_rchar();
        let mut t = t0;
        let mut ep = now_epoch;
        for cycle in 0..6usize {
            if cycle == 2 {
                // Burst cycle: one huge >64 KiB pending payload followed immediately by done,
                // triggering burst_cap compaction inside min_interval_s.
                t += Duration::from_secs(5);
                ep += 5.0;
                for j in 0..10usize {
                    let k = format!("burst_{cycle}_{j}");
                    let tok = format!("tok_{k}");
                    let s = make_settlement(&k, &burst_blob, ep);
                    assert!(duty.journal_afterfx(&journal_root, &k, &tok, &s));
                    assert!(duty.mark_afterfx(&journal_root, &k, &tok, "done", None));
                }
            } else {
                // Periodic growth cycle: >50% of 3 MiB retained baseline (capped at 512 KiB burst_bytes).
                t += Duration::from_secs(65);
                ep += 65.0;
                for j in 0..140usize {
                    let k = format!("steady_{cycle}_{j}");
                    let tok = format!("tok_{k}");
                    let s = make_settlement(&k, &small_blob, ep);
                    assert!(duty.journal_afterfx(&journal_root, &k, &tok, &s));
                    assert!(duty.mark_afterfx(&journal_root, &k, &tok, "done", None));
                }
            }
            duty.maybe_drain_afterfx_at(t, ep);
        }
        let warm_rchar = thread_rchar().saturating_sub(r0);
        assert_eq!(
            duty.afterfx_compacts.load(Ordering::Relaxed),
            6,
            "all 6 cycles must compact after-effects.jsonl"
        );
        assert!(
            warm_rchar < 64 * 1024,
            "6 warm steady+burst after-effects.jsonl compactions over 3 MiB retained journal read {warm_rchar} B (expected < 64 KiB)"
        );

        // Verify parity: all seeded + steady + burst keys survived as terminal `done` and zero remain open.
        let sc = crate::settle::afterfx::scan(&journal_root);
        assert!(sc.open.is_empty(), "expected 0 open keys after compaction: {:?}", sc.open);
        assert_eq!(sc.keys.get("seed_00000").and_then(|s| s.terminal.as_deref()), Some("done"));
        assert_eq!(sc.keys.get("burst_2_9").and_then(|s| s.terminal.as_deref()), Some("done"));
        assert_eq!(sc.keys.get("steady_5_139").and_then(|s| s.terminal.as_deref()), Some("done"));

        // External append must be preserved on next compaction (invalidates/tails index safely).
        let ext_k = "external_done_key";
        assert!(crate::settle::afterfx::mark(&journal_root, ext_k, "tok_ext", "done", None));
        t += Duration::from_secs(65);
        ep += 65.0;
        for j in 0..140usize {
            let k = format!("post_ext_{j}");
            let tok = format!("tok_{k}");
            let s = make_settlement(&k, &small_blob, ep);
            assert!(duty.journal_afterfx(&journal_root, &k, &tok, &s));
            assert!(duty.mark_afterfx(&journal_root, &k, &tok, "done", None));
        }
        duty.maybe_drain_afterfx_at(t, ep);
        let sc_ext = crate::settle::afterfx::scan(&journal_root);
        assert_eq!(
            sc_ext.keys.get(ext_k).and_then(|s| s.terminal.as_deref()),
            Some("done"),
            "external append must survive compaction without loss"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn after_done_and_after_seen_rings_are_idempotent_and_fifo_bounded() {
        let root = std::env::temp_dir().join(format!(
            "hooks-ringset-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut duty = crate::rulewall::open(&root).expect("open HooksDuty");
        duty.config.after_seen_cap = 4;

        // Idempotent note_after_done must not push duplicate entries that evict earlier distinct keys.
        duty.note_after_done("k0");
        for _ in 0..8 {
            duty.note_after_done("k1");
        }
        assert!(
            duty.after_done("k0"),
            "repeated note_after_done for k1 must not evict distinct key k0"
        );
        assert!(duty.after_done("k1"));

        // Distinct keys past cap=4 evict strictly FIFO.
        duty.note_after_done("k2");
        duty.note_after_done("k3");
        assert!(duty.after_done("k0"), "cap=4 holds k0..k3");
        duty.note_after_done("k4");
        assert!(!duty.after_done("k0"), "k4 must evict oldest key k0");
        assert!(duty.after_done("k1") && duty.after_done("k4"));

        // first_after tracks uniqueness and FIFO eviction at cap=4.
        assert!(duty.first_after("s0"));
        assert!(!duty.first_after("s0"), "duplicate first_after must return false");
        assert!(duty.first_after("s1"));
        assert!(duty.first_after("s2"));
        assert!(duty.first_after("s3"));
        assert!(!duty.first_after("s0"), "s0 still in cap=4 ring");
        assert!(duty.first_after("s4"), "s4 evicts s0");
        assert!(duty.first_after("s0"), "evicted s0 can be inserted again");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn helper_agent_env_promotes_agent_id_and_replaces_falsy_agent_type() {
        let root = std::env::temp_dir().join(format!("g5-hooks-helper-agent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        std::fs::write(
            root.join("rules/echo_agent.ts"),
            r#"
export const descriptor = {
  id: "echo-agent",
  events: ["PreToolUse"],
  phase: "judge",
  cost: "cheap",
  facts: ["payload:agent_id", "payload:agent_type"],
  effects: [],
};
export function judge(_facts: any, host: any) {
  return {
    kind: "refuse",
    reason: `id=${String(host.fact("payload", "agent_id"))} type=${String(host.fact("payload", "agent_type"))}`,
  };
}
"#,
        )
        .unwrap();
        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        chain.rungs = vec!["echo-agent".into()];
        let duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap();

        let call_with = |payload: Value| {
            let req: Map<String, Value> = json!({
                "event": "PreToolUse",
                "payload": payload,
                "env": { "FLEET_CHAT_NAME": "seat-a", "FLEET_HELPER_AGENT": "helper-seat-a-task-1" }
            })
            .as_object()
            .unwrap()
            .clone();
            let call = DutyCall {
                op: "hook.policy",
                request: &req,
                caller: None,
                roster: &NoRoster,
                deadline: Instant::now() + Duration::from_secs(10),
            };
            duty.call(&call).unwrap()
        };

        let null_fields = call_with(json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "cwd": "/",
            "tool_input": { "command": "echo hi" },
            "agent_id": null,
            "agent_type": null
        }));
        let stderr = null_fields.get("stderr").and_then(Value::as_str).unwrap_or("");
        assert!(
            stderr.contains("id=helper-seat-a-task-1 type=headless-helper"),
            "falsy agent_id/agent_type must both be promoted from FLEET_HELPER_AGENT; got: {null_fields}"
        );

        let existing = call_with(json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "cwd": "/",
            "tool_input": { "command": "echo hi" },
            "agent_id": "sub-99",
            "agent_type": "Explore"
        }));
        let existing_stderr = existing.get("stderr").and_then(Value::as_str).unwrap_or("");
        assert!(
            existing_stderr.contains("id=sub-99 type=Explore"),
            "explicit subagent agent_id/agent_type must not be overwritten; got: {existing}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: secret: the peer env read must stay narrowed to the one name the verb needs, never wider.
    #[test]
    fn friction_record_is_the_one_verb_reading_the_helper_agent_mark() {
        let root = std::env::temp_dir().join(format!("g5-hooks-caller-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let duty = crate::rulewall::open(&root).expect("open HooksDuty");
        let request = |doc: Value| doc.as_object().unwrap().clone();
        assert_eq!(
            duty.caller_env(&request(json!({"words": ["friction", "record", "edit-checks"]}))),
            &["FLEET_HELPER_AGENT"]
        );
        for words in [
            json!(["friction"]),
            json!(["friction", "dial"]),
            json!(["friction", "autopilot"]),
            json!(["hooks", "status"]),
        ] {
            assert!(
                duty.caller_env(&request(json!({"words": words}))).is_empty(),
                "{words} reads no caller env"
            );
        }
        // A hook op's request carries no `words`: the mark admission is cli.run's alone (hook calls
        // already read the peer env whole, bind_hook_caller).
        assert!(duty.caller_env(&request(json!({"event": "PreToolUse", "payload": {}}))).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: refusal: a helper's first refusal counted as the session's fifth stops it before it ever retried.
    #[test]
    fn a_friction_record_call_counts_the_helper_agent_mark_apart_from_the_session() {
        let root = std::env::temp_dir().join(format!("g5-hooks-friction-agent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let duty = crate::rulewall::open(&root).expect("open HooksDuty");
        let tree = root.join("tree");
        std::fs::create_dir_all(tree.join(".git")).unwrap();
        let cwd = tree.to_string_lossy().into_owned();
        let record = |env: Option<&str>| {
            std::fs::write(tree.join(".git").join("FAB_REFUSAL_WHY"), b"edit-checks\tsome reason\n").unwrap();
            let mut req = json!({
                "words": ["friction", "record", "edit-checks", "--reason", "pre-commit"],
                "session": "sess-9",
                "cwd": cwd,
            });
            if let Some(agent) = env {
                req["env"] = json!({"FLEET_HELPER_AGENT": agent});
            }
            let req = req.as_object().unwrap().clone();
            duty.call(&DutyCall {
                op: WORDS_OP,
                request: &req,
                caller: None,
                roster: &NoRoster,
                deadline: Instant::now() + Duration::from_secs(10),
            })
            .unwrap()
        };
        let lines = |answer: &Value| {
            answer["lines"].as_array().unwrap().iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>()
        };

        // helper-x's own three tries stop it under ITS name.
        for _ in 0..2 {
            assert!(lines(&record(Some("helper-x"))).is_empty());
        }
        let said = lines(&record(Some("helper-x")));
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("helper-x") && said[0].contains("3 times"), "{said:?}");

        // helper-y's first try in the same session is a first try, not helper-x's fourth.
        assert!(lines(&record(Some("helper-y"))).is_empty());

        assert!(lines(&record(None)).is_empty());
        assert!(lines(&record(None)).is_empty());
        let said = lines(&record(None));
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("3 times") && said[0].contains("this session"), "{said:?}");
        assert!(!said[0].contains("its helpers included"), "the count is the caller's, not the session's whole: {said:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: lost-data: missing census coverage hides ~1.5 MiB steady heap owners during memory alarms.
    #[test]
    fn hooks_duty_census_reports_after_done_tail_and_retained_maps() {
        let root = std::env::temp_dir().join(format!(
            "g5-hooks-census-coverage-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let duty = crate::rulewall::open(&root).expect("open HooksDuty");

        for i in 0..500 {
            duty.note_after_done(&format!("done-key-{i:04}"));
        }
        {
            let mut tail = duty.tail.lock().unwrap();
            tail.note(100.0, 10.0, 25.0, false);
            for i in 0..2000 {
                tail.note(1000.0 + i as f64 * 0.05, 500.0, 12.0, false);
            }
        }
        duty.afterfx_inflight.lock().unwrap().insert("k-in".into(), Arc::new(AfterfxApply::default()));
        duty.afterfx_staged.lock().unwrap().insert("k-st".into(), 1);
        *duty.afterfx_open_attempts.lock().unwrap() = Some(HashMap::from([("k-op".into(), 2)]));
        duty.aftlog_flight.lock().unwrap().insert("sess-aft".into());
        duty.devin_spells.lock().unwrap().insert("sess-dev".into(), (Instant::now(), false));
        duty.friction_tick_report.lock().unwrap().push("rotated 1 line".into());

        let find = |owner: &str| crate::census_row::of(owner, || duty.census());

        let done = find("hooks.after_done");
        assert_eq!(done.entries, 500);
        assert_eq!(done.bound, Some(duty.config.after_seen_cap));
        assert!(done.bytes.unwrap_or(0) > 0);

        let recent = find("hooks.tail.recent");
        assert_eq!(recent.entries, 2000);
        assert_eq!(recent.bound, Some(65536));
        assert!(
            recent.bytes.unwrap_or(0) >= (2000 * std::mem::size_of::<(f64, u32, bool)>()) as u64,
            "recent bytes too small: {recent:?}"
        );

        let minutes = find("hooks.tail.minutes");
        assert!(minutes.entries >= 2, "{minutes:?}");
        assert!(minutes.bytes.unwrap_or(0) > 0, "{minutes:?}");

        for (owner, want_entries) in [
            ("hooks.afterfx.inflight", 1usize),
            ("hooks.afterfx.staged", 1),
            ("hooks.afterfx.open_attempts", 1),
            ("hooks.aftlog_flight", 1),
            ("hooks.devin_spells", 1),
            ("hooks.friction_tick_report", 1),
        ] {
            let r = find(owner);
            assert_eq!(r.entries, want_entries, "{owner}: {r:?}");
            assert!(r.bytes.unwrap_or(0) > 0, "{owner}: {r:?}");
            assert!(!r.source_field.is_empty() && !r.bound_kind.is_empty(), "{owner}: {r:?}");
        }

        for owner in ["hooks.history.callers", "hooks.pending_hints", "hooks.grep_hints"] {
            let r = find(owner);
            assert!(!r.source_field.is_empty() && !r.bound_kind.is_empty(), "{owner}: {r:?}");
        }

        let said = crate::census_row::of("hooks.watchrenew.said", crate::heap_census);
        assert_eq!(said.bound, Some(4096));

        let _ = std::fs::remove_dir_all(&root);
    }
