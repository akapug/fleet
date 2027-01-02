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
        assert!(token.unwrap().is_none(), "expired call stages no settlement");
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
        assert!(token.unwrap().is_some(), "live call stages settlement");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "live call invokes observer once");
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
            chat_name: None,
            chat_dir: None,
            canonical: None,
            held_notes: Vec::new(),
        };
        assert!(crate::settle::afterfx::journal_queued_indexed(
            &duty.journal_root(),
            "k_external_pending",
            "tok_ext",
            &ext_settlement,
            &crate::settle::afterfx::Syncer::new(),
            &std::sync::Mutex::new(()),
            |_| {}
        )
        .is_some());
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

