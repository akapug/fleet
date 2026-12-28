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
    fn commit_policy_skips_observer_when_call_deadline_is_zero() {
        let root = std::env::temp_dir().join(format!("g5-observe-deadline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_obs = Arc::clone(&hits);
        let duty = HooksDuty::with_config(chain, HooksDutyConfig::default())
            .unwrap()
            .with_observer(Arc::new(move |_| {
                hits_obs.fetch_add(1, Ordering::SeqCst);
            }));

        let mut req = Map::new();
        req.insert("event".into(), json!("PreToolUse"));
        req.insert("env".into(), json!({"FLEET_CHAT_NAME": "seat-a"}));
        let expired = DutyCall {
            op: "hook.policy",
            request: &req,
            caller: None,
            roster: &NoRoster,
            deadline: Instant::now() - Duration::from_secs(1),
        };
        let token = duty.commit_policy(
            &expired,
            Event::PreToolUse,
            Object::new().into(),
            Some("seat-a"),
            "call-expired".into(),
            "",
            "",
            0,
            false,
            Vec::new(),
            crate::settle::friction::Tally::default(),
            Carried::default(),
        );
        assert!(token.is_none(), "expired call stages no settlement");
        assert_eq!(hits.load(Ordering::SeqCst), 0, "expired call must not invoke observer");

        // Also check end-to-end call with an already-expired deadline returns hook_deadline and does not observe.
        let err = duty.call(&expired).unwrap_err();
        assert_eq!(err.reason, "hook_deadline");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Live deadline DOES observe and stage.
        let live = DutyCall {
            op: "hook.policy",
            request: &req,
            caller: None,
            roster: &NoRoster,
            deadline: Instant::now() + Duration::from_secs(10),
        };
        let token = duty.commit_policy(
            &live,
            Event::PreToolUse,
            Object::new().into(),
            Some("seat-a"),
            "call-live".into(),
            "",
            "",
            0,
            false,
            Vec::new(),
            crate::settle::friction::Tally::default(),
            Carried::default(),
        );
        assert!(token.is_some(), "live call stages settlement");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "live call invokes observer once");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hook_stats_exposes_exact_non_null_heap_census_for_quickjs_and_caches() {
        let root = std::env::temp_dir().join(format!("g5-hooks-heap-census-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        std::fs::create_dir_all(root.join("state/.state")).unwrap();
        std::fs::create_dir_all(root.join("release/rules")).unwrap();
        std::fs::create_dir_all(root.join("release/fleetd")).unwrap();
        std::fs::write(
            root.join("rules/alloc_census.ts"),
            r#"
export const descriptor = {
  id: "alloc-census",
  events: ["PreToolUse"],
  phase: "judge",
  cost: "cheap",
  facts: [],
  effects: [],
};
const retained: string[] = [];
export function judge(_call: any, _host: any) {
  retained.push("x".repeat(262144));
  return { kind: "abstain" };
}
"#,
        )
        .unwrap();
        std::fs::write(
            root.join("state/.state/owner-decisions.jsonl"),
            "{\"id\":\"card1\",\"kind\":\"decision\",\"status\":\"open\",\"asker\":\"lead\",\"title\":\"decide cache bound?\",\"context\":\"heap census accounting\"}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("state/.state/owner-words.jsonl"),
            "{\"id\":\"w1\",\"text\":\"keep every cache bounded and censused with exact bytes\"}\n",
        )
        .unwrap();
        for catalog in ["defaults.json", "fab-defaults.json"] {
            std::fs::write(root.join("release/fleetd").join(catalog), "{\"keys\":{\"synthetic.census_key\":{}}}").unwrap();
        }

        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        chain.rungs = vec!["alloc-census".into()];
        let duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap();

        let req: Map<String, Value> = json!({
            "event": "PreToolUse",
            "payload": {
                "hook_event_name": "PreToolUse",
                "tool_name": "Bash",
                "cwd": "/",
                "tool_input": { "command": "echo hi" }
            },
            "env": { "FLEET_CHAT_NAME": "seat-a" }
        })
        .as_object()
        .unwrap()
        .clone();
        let run_policy = |duty: &HooksDuty| {
            let call = DutyCall {
                op: "hook.policy",
                request: &req,
                caller: None,
                roster: &NoRoster,
                deadline: Instant::now() + Duration::from_secs(10),
            };
            duty.call(&call).unwrap()
        };
        let _ = run_policy(&duty);

        // Populate disjoint caches: ownerask folds, mood, fallback, state_claim.
        let mut oa_settings = std::collections::BTreeMap::new();
        oa_settings.insert("owner_asks.enabled".into(), json!(true));
        oa_settings.insert("owner_asks.ask_pattern".into(), json!(r"\?"));
        oa_settings.insert(
            "quote_check.record_file".into(),
            json!(root.join("state/.state/owner-words.jsonl").to_string_lossy()),
        );
        let _ = crate::settle::ownerask::build_ownerask_doc(
            &root.join("state/.state"),
            &oa_settings,
            "lead",
            1_700_000_000.0,
            None,
            None,
        );
        crate::facts::mood::note_measured_mood(
            &root,
            &std::collections::BTreeMap::new(),
            "seat-census-1",
            "PreToolUse",
            Some("[fleet test-guard] refused"),
            "call-census-1",
            1_700_000_000.0,
        );
        let _ = crate::powercompact::fallback::publish_pointer(
            &root.join("carry"),
            "sess-census-1",
            "rules body",
            crate::powercompact::fallback::rules_generation(),
        );
        let mut env_sc = std::collections::BTreeMap::new();
        env_sc.insert(
            "FLEET_RELEASE_ROOT".into(),
            root.join("release").to_string_lossy().into_owned(),
        );
        let sc_payload = Map::new();
        let sc_scalars = crate::facts::Scalars::from_payload_with_seat(Event::PreToolUse, &sc_payload, sc_payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
        let sc_ctx = crate::facts::LiveFactContext::new(
            root.clone(),
            root.join("state"),
            sc_scalars,
            sc_payload,
            env_sc,
            std::collections::BTreeMap::new(),
            crate::facts::FactCaps::default(),
            None,
        );
        let _ = (crate::facts::state_claim::READERS[0].1)(
            &sc_ctx,
            &json!({"read": "exists", "subject": "synthetic.census_key"}),
        );

        let stats_call = DutyCall {
            op: "hook.stats",
            request: &Map::new(),
            caller: None,
            roster: &NoRoster,
            deadline: Instant::now() + Duration::from_secs(10),
        };
        // Wait for the event: a sibling parallel test that holds a process-global cache lock answers `skipped: true`.
        let settled_stats = |required: &[&str]| -> Value {
            crate::testwait::until("hook.stats heap_census to stop answering skipped", || {
                let s = duty.call(&stats_call).unwrap();
                let any_skipped = s.get("heap_census").and_then(Value::as_object).is_none_or(|c| {
                    required
                        .iter()
                        .any(|o| c.get(*o).and_then(|v| v.get("skipped")).and_then(Value::as_bool) == Some(true))
                });
                (!any_skipped).then_some(s)
            })
        };
        let stats1 = settled_stats(&["hooks.quickjs.runtimes"]);
        let census1 = stats1
            .get("heap_census")
            .and_then(Value::as_object)
            .unwrap_or_else(|| panic!("hook.stats must expose heap_census object: {stats1}"));

        let qjs1 = census1
            .get("hooks.quickjs.runtimes")
            .and_then(Value::as_object)
            .unwrap_or_else(|| panic!("missing hooks.quickjs.runtimes: {census1:?}"));
        let bytes1 = qjs1
            .get("bytes")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| panic!("hooks.quickjs.runtimes bytes must be non-null u64: {qjs1:?}"));
        let malloc1 = qjs1
            .get("malloc_size")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        assert!(qjs1.get("entries").and_then(Value::as_u64).unwrap_or(0) >= 1, "{qjs1:?}");
        assert!(malloc1 >= 262_144, "QuickJS malloc_size must reflect 256 KiB retained allocation: {qjs1:?}");
        assert!(bytes1 >= malloc1, "{qjs1:?}");
        assert!(qjs1.get("bound_bytes").and_then(Value::as_u64).unwrap_or(0) >= (16 << 20), "{qjs1:?}");

        // Second call retains another 256 KiB in the kept QuickJS world -> census must grow accordingly.
        let _ = run_policy(&duty);
        let owners = [
            "hooks.quickjs.modules",
            "hooks.ownerask.folds",
            "hooks.mood.seats",
            "hooks.fallback.rules_written",
            "hooks.state_claim.release_names",
        ];
        let mut required2 = vec!["hooks.quickjs.runtimes"];
        required2.extend_from_slice(&owners);
        let stats2 = settled_stats(&required2);
        let census2 = stats2["heap_census"].as_object().unwrap();
        let malloc2 = census2["hooks.quickjs.runtimes"]["malloc_size"].as_u64().unwrap();
        assert!(
            malloc2 >= malloc1 + 262_144,
            "QuickJS malloc_size must track live heap growth: before={malloc1} after={malloc2}"
        );

        for owner in owners {
            let row = census2
                .get(owner)
                .and_then(Value::as_object)
                .unwrap_or_else(|| panic!("missing {owner} in heap_census: {census2:?}"));
            let b = row
                .get("bytes")
                .and_then(Value::as_u64)
                .unwrap_or_else(|| panic!("{owner} must report non-null bytes: {row:?}"));
            assert!(b > 0, "{owner} must report bytes > 0 after population: {row:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A hook client's births read is I/O on /proc, and every hook call shares the duty's stats lock: a slow read held
    /// under that lock makes every concurrent call (and hook.stats) wait behind it. Here the client's stat is a FIFO, so
    /// its read blocks until the test writes it; a concurrent call with no pid, and hook.stats, must answer meanwhile.
    #[test]
    fn a_slow_births_read_never_delays_a_concurrent_hook_answer() {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(target_os = "linux")]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(target_os = "macos")]
        const O_NONBLOCK: i32 = 0x0004;
        let root = std::env::temp_dir().join(format!("g5-births-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        let proc = root.join("proc");
        std::fs::create_dir_all(proc.join("4242")).unwrap();
        let fifo = proc.join("4242").join("stat");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success(), "mkfifo");
        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        let mut duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap();
        duty.proc_root = proc.clone();
        let duty = Arc::new(duty);
        let request = |pid: Option<u32>| {
            let mut req = Map::new();
            req.insert("event".into(), json!("PreToolUse"));
            req.insert("payload".into(), json!({"tool_name": "Bash", "tool_input": {"command": "ls"}, "cwd": "/tmp"}));
            req.insert("env".into(), json!({"FLEET_CHAT_NAME": "seat-a"}));
            if let Some(pid) = pid { req.insert("pid".into(), json!(pid)); }
            req
        };
        let answer = |duty: &HooksDuty, req: &Map<String, Value>| {
            duty.call(&DutyCall { op: "hook.policy", request: req, caller: None, roster: &NoRoster, deadline: Instant::now() + Duration::from_secs(30) })
        };

        // Call A: its client's births read blocks on the FIFO.
        let slow = {
            let duty = Arc::clone(&duty);
            let req = request(Some(4242));
            std::thread::spawn(move || answer(&duty, &req).err().map(|r| r.reason))
        };
        // A is inside the read once the FIFO has a reader: until then a non-blocking writer open fails (ENXIO).
        let mut writer = crate::testwait::until("the slow call to reach its births read (a non-blocking open fails with ENXIO until it does)", || {
            std::fs::OpenOptions::new().write(true).custom_flags(O_NONBLOCK).open(&fifo).ok()
        });

        // Call B (no pid) and hook.stats, while A's read is blocked.
        let (tx, rx) = std::sync::mpsc::channel();
        let quick = {
            let duty = Arc::clone(&duty);
            let req = request(None);
            std::thread::spawn(move || {
                // An empty rules dir answers hook_unavailable: what is watched is that it answers, not what.
                let answered = answer(&duty, &req).err().map(|r| r.reason);
                let stats = duty.stats();
                let _ = tx.send((answered, stats["client_births"]["measured"].as_u64()));
            })
        };
        // Under the 30 s deadline of its own call, at which a B that waited would answer too.
        let waited = rx.recv_timeout(Duration::from_secs(20));
        // Release A whatever happened, so the test always ends.
        let stat = "4242 (fleetc) S 1 4242 4242 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n";
        writer.write_all(stat.as_bytes()).unwrap();
        drop(writer);
        let slow_answer = slow.join().unwrap();
        quick.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let (quick_answer, measured_meanwhile) = waited.expect("a concurrent hook call and hook.stats waited behind a slow births read");
        assert_eq!(quick_answer, slow_answer, "both calls answer alike; only the births read differs");
        assert_eq!(measured_meanwhile, Some(0), "the slow call's reading is not in yet while its read blocks");
        assert_eq!(duty.stats()["client_births"]["measured"].as_u64(), Some(1), "the slow call's reading counts once it is read");
    }

    #[test]
    fn deadline_for_caps_huge_finite_floats_without_panicking() {
        let mut cfg = HooksDutyConfig {
            default_deadline_s: f64::MAX,
            ..HooksDutyConfig::default()
        };
        assert_eq!(cfg.deadline_for(Event::PreToolUse), Duration::from_secs(3_153_600_000));
        cfg.event_deadlines_s.insert("PreToolUse".to_owned(), 1e30);
        assert_eq!(cfg.deadline_for(Event::PreToolUse), Duration::from_secs(3_153_600_000));
        cfg.event_deadlines_s.insert("PreToolUse".to_owned(), f64::NAN);
        cfg.default_deadline_s = -5.0;
        assert_eq!(
            cfg.deadline_for(Event::PreToolUse),
            Duration::from_secs_f64(DEFAULT_EVENT_DEADLINE_SECS) // duration-secs-f64-allow: compile-time constant DEFAULT_EVENT_DEADLINE_SECS
        );
    }

    #[test]
    fn duty_and_crate_heap_census_wire_quickjs_mood_ownerask_refocus_and_ownerwords() {
        use fleetd_infra::duty::Duty;
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "g5-hooks-g2-p7f-census-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        std::fs::create_dir_all(root.join("state/.state")).unwrap();

        std::fs::write(
            root.join("rules/census_wire.ts"),
            r#"
export const descriptor = {
  id: "census-wire",
  events: ["PreToolUse"],
  phase: "judge",
  cost: "cheap",
  facts: [],
  effects: [],
};
const retained: string[] = [];
export function judge(_call: any, _host: any) {
  retained.push("q".repeat(131072));
  return { kind: "abstain" };
}
"#,
        )
        .unwrap();
        let words_path = root.join("state/.state/owner-words.jsonl");
        std::fs::write(
            &words_path,
            "{\"id\":\"ow-p7f-1\",\"at\":\"2026-12-14T00:00:00Z\",\"seat\":\"seat-a\",\"session\":\"sess-a\",\"text\":\"keep every long lived cache measured in the process heap census with bounded bytes\"}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("state/.state/owner-words.directives.jsonl"),
            "{\"act\":\"bind\",\"session\":\"sess-a\",\"seat\":\"seat-a\"}\n{\"act\":\"slug\",\"id\":\"ow-p7f-1\",\"slug\":\"census-wire\"}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("state/.state/owner-decisions.jsonl"),
            "{\"id\":\"card-p7f\",\"kind\":\"decision\",\"status\":\"open\",\"asker\":\"lead\",\"title\":\"wire census bytes?\",\"context\":\"heap census visibility\"}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("follow.jsonl"),
            "{\"id\":\"task/p7f-1\",\"kind\":\"task\",\"state\":\"in_progress\",\"owner\":\"seat-a\",\"priority\":\"P0\",\"title\":\"wire heap census caches\",\"ts\":\"2026-12-14T00:00:00Z\",\"at\":1765670400.0,\"created\":1765670400.0,\"ev\":\"add\",\"by\":\"tester\"}\n",
        )
        .unwrap();

        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        chain.rungs = vec!["census-wire".into()];
        let duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap();

        let req: Map<String, Value> = json!({
            "event": "PreToolUse",
            "payload": {
                "hook_event_name": "PreToolUse",
                "tool_name": "Bash",
                "cwd": "/",
                "tool_input": { "command": "echo census" }
            },
            "env": { "FLEET_CHAT_NAME": "seat-a" }
        })
        .as_object()
        .unwrap()
        .clone();
        let policy_call = DutyCall {
            op: "hook.policy",
            request: &req,
            caller: None,
            roster: &NoRoster,
            deadline: Instant::now() + Duration::from_secs(10),
        };
        let _ = duty.call(&policy_call).unwrap();

        // Populate ownerask folds + index.
        let mut oa_settings = std::collections::BTreeMap::new();
        oa_settings.insert("owner_asks.enabled".into(), json!(true));
        oa_settings.insert("owner_asks.ask_pattern".into(), json!(r"\?"));
        oa_settings.insert(
            "quote_check.record_file".into(),
            json!(words_path.to_string_lossy()),
        );
        let _ = crate::settle::ownerask::build_ownerask_doc(
            &root.join("state/.state"),
            &oa_settings,
            "lead",
            1_700_000_000.0,
            None,
            None,
        );

        // Populate mood seats cache.
        crate::facts::mood::note_measured_mood(
            &root,
            &std::collections::BTreeMap::new(),
            "seat-p7f-1",
            "PreToolUse",
            Some("[fleet test-guard] refused"),
            "call-p7f-1",
            1_700_000_000.0,
        );

        // Populate refocus_goal record cache and ownerwords index + acts caches via their live readers.
        let mut settings_map = std::collections::BTreeMap::new();
        settings_map.insert(
            "quote_check.record_file".into(),
            json!(words_path.to_string_lossy()),
        );
        settings_map.insert("refocus.every_turns".into(), json!(1));
        let mut fact_payload = Map::new();
        fact_payload.insert("session_id".into(), json!("sess-a"));
        let mut fact_env = std::collections::BTreeMap::new();
        fact_env.insert("FLEET_CHAT_NAME".into(), "seat-a".into());
        let scalars = crate::facts::Scalars::from_payload_with_seat(
            Event::UserPromptSubmit,
            &fact_payload,
            Some("seat-a"),
        );
        let ctx = crate::facts::LiveFactContext::new(
            root.clone(),
            root.join("state"),
            scalars,
            fact_payload,
            fact_env,
            settings_map,
            crate::facts::FactCaps::default(),
            None,
        );
        let refocus_reader = crate::facts::seat::READERS
            .iter()
            .find(|(name, _)| *name == "refocus.turn")
            .expect("refocus.turn reader")
            .1;
        let _ = refocus_reader(&ctx, &json!([]));
        let _ = crate::facts::ownerwords::directives_prompt_lines(&ctx, Some("seat-a"));

        fn find<'a>(list: &'a [fleetd_infra::heap::Reading], owner: &str) -> &'a fleetd_infra::heap::Reading {
            list.iter()
                .find(|r| r.owner == owner)
                .unwrap_or_else(|| panic!("missing {owner} in census: {list:?}"))
        }

        // Wait for the event: a sibling test that briefly holds a process-wide cache lock answers `skipped`.
        let (duty_readings, crate_readings) = crate::testwait::until("the heap census to stop answering skipped", || {
            let d = duty.census();
            let c = crate::heap_census();
            let busy = d.iter().chain(c.iter()).any(|r| r.skipped.is_some());
            (!busy).then_some((d, c))
        });

        for owner in [
            "hooks.quickjs.runtimes",
            "hooks.quickjs.modules",
            "hooks.mood.seats",
        ] {
            let r = find(&duty_readings, owner);
            assert!(
                r.bytes.is_some_and(|b| b > 0),
                "{owner} in HooksDuty::census must report bytes > 0: {r:?}"
            );
            assert!(
                r.entries >= 1,
                "{owner} in HooksDuty::census must report entries >= 1: {r:?}"
            );
        }
        assert!(
            find(&duty_readings, "hooks.quickjs.runtimes").bound_bytes.is_some_and(|b| b >= (16 << 20)),
            "hooks.quickjs.runtimes must report bound_bytes: {:?}",
            find(&duty_readings, "hooks.quickjs.runtimes")
        );
        assert_eq!(find(&duty_readings, "hooks.mood.seats").bound, Some(512));

        for (owner, min_bound) in [
            ("hooks.ownerask.folds", Some(16)),
            ("hooks.refocus_goal.records", Some(8)),
            ("hooks.ownerwords.index", Some(16)),
            ("hooks.ownerwords.acts", Some(16)),
        ] {
            let r = find(&crate_readings, owner);
            assert!(
                r.bytes.is_some_and(|b| b > 0),
                "{owner} in fleetd_hooks::heap_census must report bytes > 0: {r:?}"
            );
            assert!(
                r.entries >= 1,
                "{owner} in fleetd_hooks::heap_census must report entries >= 1: {r:?}"
            );
            assert_eq!(r.bound, min_bound, "{owner} bound mismatch: {r:?}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn afterfx_retained_journal_above_min_bytes_skips_zero_drop_rewrite_and_does_not_recompact_every_2s() {
        use std::os::unix::fs::MetadataExt as _;

        let root = std::env::temp_dir().join(format!("g5-afterfx-tooth1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        let duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap();

        let journal_root = duty.journal_root();
        let file = crate::settle::afterfx::path(&journal_root);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();

        let t0 = Instant::now();
        let e0 = 50_000.0;
        let mut buf = String::new();
        let mut idx = 0usize;
        let pad_why = "r".repeat(80);
        while buf.len() < (crate::settle::afterfx::COMPACT_MIN_BYTES as usize + 48 * 1024) {
            let at = e0 - 600.0 + (idx as f64) * 0.01;
            let row = json!({
                "op": "done",
                "k": format!("tooth1_{idx:05}"),
                "t": format!("t{idx}"),
                "why": pad_why,
                "at": at,
            });
            buf.push_str(&row.to_string());
            buf.push('\n');
            idx += 1;
        }
        std::fs::write(&file, &buf).unwrap();
        let ino_before = std::fs::metadata(&file).unwrap().ino();
        let len_before = std::fs::metadata(&file).unwrap().len();

        // First tick: inspects once, finds 0 droppable rows, skips replace_atomic, seeds watermark.
        duty.maybe_drain_afterfx_at(t0, e0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 0, "0 droppable rows must write 0 bytes");
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), 0, "no retry owed -> no scan");
        assert_eq!(std::fs::metadata(&file).unwrap().ino(), ino_before);
        assert_eq!(std::fs::metadata(&file).unwrap().len(), len_before);

        // Subsequent 2s ticks and even 60s/300s ticks: still 0 rewrites and 0 scans.
        for secs in [2u64, 4, 6, 8, 60, 300] {
            duty.maybe_drain_afterfx_at(t0 + Duration::from_secs(secs), e0 + secs as f64);
        }
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 0);
        assert_eq!(duty.afterfx_scans.load(Ordering::Relaxed), 0);
        assert_eq!(std::fs::metadata(&file).unwrap().ino(), ino_before);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn afterfx_compacts_after_new_bytes_past_interval_and_reaps_expired_rows_on_sweep() {
        let root = std::env::temp_dir().join(format!("g5-afterfx-tooth2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        let mut chain = crate::rulewall::chain(&root);
        chain.rules_dir = Some(root.join("rules"));
        let duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap();

        let journal_root = duty.journal_root();
        let file = crate::settle::afterfx::path(&journal_root);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();

        let t0 = Instant::now();
        let e0 = 60_000.0;
        let mut buf = String::new();
        let mut initial_rows = 0usize;
        let pad_old = "o".repeat(80);
        while buf.len() < (crate::settle::afterfx::COMPACT_MIN_BYTES as usize + 32 * 1024) {
            let at = e0 - 1200.0 + (initial_rows as f64) * 0.01;
            let row = json!({
                "op": "done",
                "k": format!("old_{initial_rows:05}"),
                "t": format!("t{initial_rows}"),
                "why": pad_old,
                "at": at,
            });
            buf.push_str(&row.to_string());
            buf.push('\n');
            initial_rows += 1;
        }
        std::fs::write(&file, &buf).unwrap();

        // Seed watermark at t0 (zero-drop skip).
        duty.maybe_drain_afterfx_at(t0, e0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 0);

        // Append >= COMPACT_MIN_BYTES of superseded pending+done rows.
        let mut extra = String::new();
        let mut dup = 0usize;
        let pad_churn = "p".repeat(120);
        while extra.len() < (crate::settle::afterfx::COMPACT_MIN_BYTES as usize + 16 * 1024) {
            let at = e0 + 10.0;
            let k = format!("churn_{dup:05}");
            let t = format!("tc{dup}");
            let p_row = json!({"op": "pending", "k": k, "t": t, "pad": pad_churn, "at": at});
            let d_row = json!({"op": "done", "k": k, "t": t, "at": at});
            extra.push_str(&p_row.to_string());
            extra.push('\n');
            extra.push_str(&d_row.to_string());
            extra.push('\n');
            dup += 1;
        }
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
            f.write_all(extra.as_bytes()).unwrap();
        }
        let grown_len = std::fs::metadata(&file).unwrap().len();

        // Inside COMPACT_MIN_INTERVAL (+10s): must NOT compact yet.
        // Note: simulate self-tracked bytes so external_growth does not trigger a scan here;
        // we are specifically testing compaction cadence.
        {
            let mut last = duty.afterfx_last.lock().unwrap();
            let wm = last.get_mut(&journal_root).unwrap();
            wm.tracked_bytes = grown_len;
        }
        duty.maybe_drain_afterfx_at(t0 + Duration::from_secs(10), e0 + 10.0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 0, "must wait for COMPACT_MIN_INTERVAL");

        // Once COMPACT_MIN_INTERVAL (+60s) elapses: compaction runs and drops superseded pending rows.
        let t1 = t0 + crate::settle::afterfx::COMPACT_MIN_INTERVAL;
        let e1 = e0 + 60.0;
        duty.maybe_drain_afterfx_at(t1, e1);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 1, "growth past interval must compact");
        let after_growth_len = std::fs::metadata(&file).unwrap().len();
        assert!(after_growth_len < grown_len, "compaction must shrink superseded pending bytes");

        // 2s later: must NOT re-compact.
        duty.maybe_drain_afterfx_at(t1 + Duration::from_secs(2), e1 + 2.0);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 1);

        // Periodic retention sweep with 0 new bytes once initial rows age past retain_s (3600s)
        // and COMPACT_MAX_INTERVAL (300s) elapses: compaction runs and reaps expired >1h rows.
        let wait_expire = Duration::from_secs(2500); // e0-1200 -> age at e1+2500 is 3760 > 3600
        let t2 = t1 + wait_expire;
        let e2 = e1 + wait_expire.as_secs_f64();
        duty.maybe_drain_afterfx_at(t2, e2);
        assert_eq!(duty.afterfx_compacts.load(Ordering::Relaxed), 2, "expiry sweep must run");
        let sc = crate::settle::afterfx::scan(&journal_root);
        assert!(!sc.keys.contains_key("old_00000"), "expired >1h rows must be reaped");
        assert!(sc.keys.contains_key("churn_00000"), "non-expired churn rows must survive");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn afterfx_failing_retry_backs_off_without_2s_scans_while_new_pending_drains_promptly() {
        let root = std::env::temp_dir().join(format!("g5-afterfx-tooth3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("rules")).unwrap();
        // Rule that emits a `probe.fx` after-effect on `PostToolUse` (targets hook-events.jsonl);
        // `PreToolUse` calls abstain with no failing effect and settle cleanly via self-appends.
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
        let duty = HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap();

        // Block `<state>/.state/hook-events.jsonl` by making it a directory so `probe.fx` fails Transient.
        let blocker = duty.journal_root().join(".state/hook-events.jsonl");
        std::fs::create_dir_all(&blocker).unwrap();

        let run_event = |event: &str, tool_use_id: &str| {
            let mut req = Map::new();
            req.insert("event".into(), json!(event));
            req.insert(
                "payload".into(),
                json!({
                    "hook_event_name": event,
                    "session_id": "sess-tooth3",
                    "prompt_id": "turn-1",
                    "tool_use_id": tool_use_id,
                    "tool_name": "Read",
                    "tool_input": {"file_path": "/tmp/t3.txt"},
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
            let token = ans[SETTLE].as_str().unwrap().to_string();
            duty.settled(&token, true);
        };

        // Trigger 1 failing settle: arms retry_owed == 1 and retry backoff (15s).
        run_event("PostToolUse", "fail-one");
        assert_eq!(duty.afterfx_retry_owed.load(Ordering::Relaxed), 1);
        let scans_after_fail = duty.afterfx_scans.load(Ordering::Relaxed);
        let base_t = Instant::now();
        let base_e = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(100_000.0);

        // Advance in 2s ticks inside backoff (+2s .. +10s): ZERO full-journal scans!
        for secs in [2u64, 4, 6, 8, 10] {
            duty.maybe_drain_afterfx_at(base_t + Duration::from_secs(secs), base_e + secs as f64);
        }
        assert_eq!(
            duty.afterfx_scans.load(Ordering::Relaxed),
            scans_after_fail,
            "failing retry in backoff must NOT re-scan journal every 2s"
        );

        // Normal succeeding live calls append pending+done via duty itself: still must NOT trigger scans!
        run_event("PreToolUse", "ok-normal-1");
        duty.maybe_drain_afterfx_at(base_t + Duration::from_secs(12), base_e + 12.0);
        assert_eq!(
            duty.afterfx_scans.load(Ordering::Relaxed),
            scans_after_fail,
            "normal live self-appends must NOT break retry backoff"
        );

        // Append a brand-new external pending settlement directly to after-effects.jsonl while
        // the failing row is still in backoff: must drain promptly on the next tick!
        let ext_settlement = Settlement {
            call_id: "PostToolUse:sess-tooth3:ext".into(),
            event: Event::PostToolUse,
            payload: Map::new().into(),
            action: String::new(),
            stderr: String::new(),
            exit: 0,
            denied: false,
            at: base_e + 14.0,
            after: Vec::new(),
            friction: Default::default(),
            reads: None,
            chat_name: None,
            chat_dir: None,
            canonical: None,
            held_notes: Vec::new(),
        };
        assert!(crate::settle::afterfx::journal(
            &duty.journal_root(),
            "k_external_pending",
            "tok_ext",
            &ext_settlement
        ));
        // Still inside backoff if we re-check at +14s -> tick at +16s? Let's ensure next_retry_at is
        // still in the future (+10s from now) so ONLY external_growth can fire the drain!
        let drain_t = base_t + Duration::from_secs(14);
        {
            let mut last = duty.afterfx_last.lock().unwrap();
            let wm = last.get_mut(&duty.journal_root()).unwrap();
            wm.last_drain = Some(drain_t - AFTERFX_DRAIN_INTERVAL);
            wm.next_retry_at = Some(drain_t + Duration::from_secs(60));
        }
        duty.maybe_drain_afterfx_at(drain_t, base_e + 14.0);
        assert_eq!(
            duty.afterfx_scans.load(Ordering::Relaxed),
            scans_after_fail + 1,
            "newly appended external pending row must trigger prompt drain"
        );
        let sc = crate::settle::afterfx::scan(&duty.journal_root());
        assert_eq!(
            sc.keys.get("k_external_pending").and_then(|s| s.terminal.as_deref()),
            Some("done"),
            "external pending row must be settled promptly"
        );

        // Lift the blocker and advance past retry backoff: failing row retries, succeeds, clears owed.
        std::fs::remove_dir(&blocker).unwrap();
        let retry_t = drain_t + crate::settle::afterfx::RETRY_MAX_BACKOFF + Duration::from_secs(1);
        duty.maybe_drain_afterfx_at(retry_t, base_e + 100.0);
        assert_eq!(duty.afterfx_retry_owed.load(Ordering::Relaxed), 0, "retry must succeed after backoff");
        assert!(blocker.is_file(), "hook-events.jsonl must receive the retried after-effect");

        let _ = std::fs::remove_dir_all(&root);
    }

