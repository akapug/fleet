use super::*;

    #[test]
    fn a_packed_transcript_and_subagent_are_read_by_census() {
        use fleetd_infra::transcript::stored_frame;

        let dir = std::env::temp_dir().join(format!("g5-census-packed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let proj = dir.join("projects/-w");
        let sess = proj.join("sess-1");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();

        let parent_packed = proj.join("sess-1.jsonl.zst");
        let parent_plain = format!("{}\n", json!({
            "type": "user",
            "timestamp": "2026-12-20T10:00:10Z",
            "message": {"role": "user", "content": "<task-notification><task-id>a1</task-id><status>completed</status></task-notification>"}
        }));
        fs::write(&parent_packed, stored_frame(parent_plain.as_bytes())).unwrap();

        let sub_packed = subs.join("agent-a1.jsonl.zst");
        let sub_plain = format!("{}\n", json!({
            "type": "assistant",
            "timestamp": "2026-12-20T10:00:05Z",
            "message": {
                "role": "assistant",
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 100, "cache_read_input_tokens": 200, "cache_creation_input_tokens": 50, "output_tokens": 25},
                "content": [{"type": "text", "text": "done"}]
            }
        }));
        fs::write(&sub_packed, stored_frame(sub_plain.as_bytes())).unwrap();
        fs::write(subs.join("agent-a1.meta.json"), r#"{"finished": true}"#).unwrap();

        let payload = json!({
            "transcript_path": parent_packed.to_string_lossy(),
            "tool_input": {"to": "a1"}
        });
        assert_eq!(session_dir(&payload), Some(sess.clone()), "session_dir must strip .jsonl.zst");
        assert!(finished_record(&sub_packed, None), "finished_record must map .jsonl.zst to .meta.json");

        let k = Knobs::of(&Settings::empty());
        assert_eq!(Census::held_tokens(&payload, &k), Some(375), "held_tokens must read packed subagent");

        let found = every_transcript(&sess).unwrap();
        assert_eq!(found.len(), 1, "every_transcript must find packed subagent: {found:?}");
        assert_eq!(found[0].0, sub_packed);

        let mut census = Census::default();
        assert_eq!(census.agent_alive(&parent_packed, Some("a1"), &k), Some(false), "packed finished subagent is not running");

        // Corrupt packed subagent must return None (UNKNOWN), never false. The harness's finish
        // flag goes away first: is_running asks finished_record before it reads the tail (the
        // order that made a cold census cheap), so with `finished: true` still in
        // agent-a1.meta.json a broken file correctly answers "not running" and this half would
        // prove nothing about a broken file alone.
        fs::remove_file(subs.join("agent-a1.meta.json")).unwrap();
        fs::write(&sub_packed, b"corrupt-zst").unwrap();
        assert_eq!(Census::held_tokens(&payload, &k), None);
        assert_eq!(census.agent_alive(&parent_packed, Some("a1"), &k), None);
        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: stuck: finished subagent transcripts must not stay pinned in the 16 MiB raw
    /// PLANNER_TAIL_CACHE (evicting active subagents across 300+ finished children) nor force
    /// fresh Census callers to re-read multi-MiB dead tails.
    #[test]
    fn settled_subagents_do_not_pin_raw_tails_or_thrash_across_fresh_censuses() {
        let dir = std::env::temp_dir().join(format!(
            "census-settled-tail-evict-{}-{}",
            std::process::id(),
            fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<8>().unwrap_or([0x64; 8]))
        ));
        let sess = dir.join("sess-settled");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let parent = dir.join("sess-settled.jsonl");
        fs::write(&parent, "{}\n").unwrap();

        let pad = "p".repeat(4000);
        let mut finished_blob = String::with_capacity(70_000);
        for i in 0..16 {
            finished_blob.push_str(
                &json!({"type": "assistant", "timestamp": "2026-12-24T10:00:00Z", "seq": i, "pad": pad}).to_string(),
            );
            finished_blob.push('\n');
        }
        finished_blob.push_str(
            &json!({"type": "assistant", "timestamp": "2026-12-24T10:01:00Z", "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}}).to_string(),
        );
        finished_blob.push('\n');

        let mut finished_paths = Vec::new();
        for i in 0..40usize {
            let p = subs.join(format!("agent-fin-{i:02}.jsonl"));
            fs::write(&p, &finished_blob).unwrap();
            finished_paths.push(p);
        }
        let running_path = subs.join("agent-live-00.jsonl");
        let mut live_blob = finished_blob.clone();
        live_blob.push_str(
            &json!({"type": "assistant", "timestamp": "2026-12-24T10:02:00Z", "message": {"content": [{"type": "tool_use", "id": "tu-1", "name": "Bash", "input": {"command": "echo working"}}]}}).to_string(),
        );
        live_blob.push('\n');
        fs::write(&running_path, &live_blob).unwrap();

        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let k = Knobs::of(&Settings::empty());

        let mut c1 = Census::default();
        for (i, p) in finished_paths.iter().enumerate() {
            let res = c1.is_running(&sess, &format!("fin-{i:02}"), p, None, &k);
            assert_eq!(res.map(|r| r.0), Some(false), "finished subagent {i} must read not running");
        }
        let live_res = c1.is_running(&sess, "live-00", &running_path, None, &k);
        assert_eq!(live_res.map(|r| r.0), Some(true), "live subagent must read running");

        let pinned_finished = {
            let guard = planner_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
            finished_paths.iter().filter(|p| guard.entries.iter().any(|(k, _)| k == *p)).count()
        };
        let live_pinned = {
            let guard = planner_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
            guard.entries.iter().any(|(k, _)| k == &running_path)
        };

        // Fresh Census caller scanning the same 40 finished subagents must hit compact settled cache with ~0 bytes read.
        let mut c2 = Census::default();
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for (i, p) in finished_paths.iter().enumerate() {
            let res = c2.is_running(&sess, &format!("fin-{i:02}"), p, None, &k);
            assert_eq!(res.map(|r| r.0), Some(false));
        }
        let fresh_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        eprintln!(
            "[METRIC planner_settled_40] pinned_finished={pinned_finished} live_pinned={live_pinned} fresh_rchar={fresh_rchar}"
        );
        assert_eq!(
            pinned_finished, 0,
            "finished subagents must be evicted from 16 MiB raw PLANNER_TAIL_CACHE, still pinned {pinned_finished}"
        );
        assert!(live_pinned, "running subagent must stay warm in PLANNER_TAIL_CACHE");
        assert!(
            fresh_rchar < 64 << 10,
            "fresh Census over 40 settled finished subagents must read < 64 KiB (not 2.6 MiB), read {fresh_rchar} B"
        );

        // Appending a new tool_use to a previously finished subagent must invalidate the settled walk cache.
        fs::write(&finished_paths[0], &live_blob).unwrap();
        let resumed = c2.is_running(&sess, "fin-00", &finished_paths[0], None, &k);
        assert_eq!(resumed.map(|r| r.0), Some(true), "resumed subagent must invalidate settled walk cache");

        // The hourly list reads long-ended helpers through the restart door's rows: more of them than one seat's folders
        // held before (4096) are each read once, never their meta again on the next pass.
        let many = dir.join("sess-many");
        fs::create_dir_all(many.join("subagents")).unwrap();
        for i in 0..4200usize {
            fs::write(many.join(format!("subagents/agent-old{i}.jsonl")), "{}\n").unwrap();
            fs::write(many.join(format!("subagents/agent-old{i}.meta.json")), r#"{"finished": true}"#).unwrap();
        }
        let mut c3 = Census::default();
        let patient = Knobs { count_budget_s: 600.0, ..k.clone() };
        let later = fleetd_infra::time::now_epoch() + 100_000.0;
        assert_eq!(c3.helper_door_rows(&many, later, &patient).map(|r| r.len()), Ok(4200));
        assert_eq!(c3.settled.len(), 4200, "every ended helper is remembered, none read again while unchanged");
        // The hourly list's budget stands only while it counts: the spawn door keeps its own.
        let budget = || Knobs::of(&Settings::empty()).count_budget_s;
        assert_eq!((with_count_budget(10.0, budget), budget()), (10.0, 0.7));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn asked_in_parses_duration_units_and_skips_short_starts_before_real_waits() {
        assert_eq!(spelled_s("0s (it"), 0.0);
        assert_eq!(spelled_s("30s (it"), 30.0);
        assert_eq!(spelled_s("120s (it"), 120.0);
        assert_eq!(spelled_s("1m 20s (it"), 80.0);
        assert_eq!(spelled_s("1h 4m 26s, (it"), 3866.0);
        assert_eq!(spelled_s("500ms (it"), 0.0);
        assert_eq!(spelled_s("-5s (it"), 0.0);
        assert_eq!(spelled_s("infs (it"), 0.0);

        let names = BTreeMap::from([("u2".to_owned(), "Poll".to_owned())]);
        let scripts = BTreeMap::from([
            ("7406".to_owned(), "ssh node-a".to_owned()),
            ("7407".to_owned(), "rm -rf $D".to_owned()),
        ]);
        let make = |body: &str| json!({
            "type": "user",
            "timestamp": "2026-12-25T04:54:24.045Z",
            "message": {"content": [{"type": "tool_result", "tool_use_id": "u2",
                "content": format!("<event nonce=\"n\" kind=\"repl-status\">{body}</event>")}]}
        });
        // Single 0s start hint is rejected at min_stood_s = 30.
        let zero = make("#7406 running for 4m 30s, and its Bash call hasn&#39;t started after 0s (it may be waiting for the user to answer a permission prompt). Poll again.");
        assert!(asked_in(&zero, &names, &scripts, 30.0).is_none());
        // Missing "started after " is rejected even when min_stood_s = 0.
        let no_after = make("#7406 running (it may be waiting for the user to answer a permission prompt).");
        assert!(asked_in(&no_after, &names, &scripts, 0.0).is_none());
        // Multi-eval event: a 0s hint followed by a 2m 5s wait skips the 0s hint and returns the real wait.
        let both = make("#7406 running for 4m 30s, and its Bash call hasn&#39;t started after 0s (it may be waiting for the user to answer a permission prompt); #7407 running for 3m, and its Bash call hasn&#39;t started after 2m 5s (it may be waiting for the user to answer a permission prompt).");
        let got = asked_in(&both, &names, &scripts, 30.0).expect("must match second eval past threshold");
        assert_eq!((got.eval.as_str(), got.cmd.as_str(), got.stood), ("7407", "rm -rf $D", 125.0));
    }

    #[test]
    fn asked_told_is_silent_only_while_a_command_the_census_holds_still_runs() {
        let live = BTreeMap::from([("bg1".to_owned(), Shell::default())]);
        assert!(!asked_told(&["bg1".to_owned(), "bg2".to_owned()], &live));
        // A background start whose end was never told (TaskStop, restart, a dead shell) reads dead: not held, so told.
        assert!(asked_told(&["dead".to_owned()], &live));
        // No background command at all: told.
        assert!(asked_told(&[], &live));
    }

    /// danger: stuck: agy_is_running reads full 64 KiB tail_bytes upfront on every cold AGY child transcript instead of probing 4 KiB -> 16 KiB -> tail_bytes
    #[test]
    fn agy_is_running_probes_progressively_before_full_tail_bytes() {
        let dir = std::env::temp_dir().join(format!("census-agy-prog-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let done_path = dir.join("done.jsonl");
        let live_path_a = dir.join("live-a.jsonl");
        let live_path_b = dir.join("live-b.jsonl");
        let wide_path = dir.join("wide.jsonl");
        let pad = "p".repeat(1000);
        let mut prefix = String::with_capacity(140_000);
        for i in 0..130usize {
            prefix.push_str(&json!({"type": "TOOL", "i": i, "pad": pad}).to_string());
            prefix.push('\n');
        }
        let done_line = json!({"type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": []}).to_string();
        let live_line = json!({"type": "PLANNER_RESPONSE", "status": "RUNNING", "tool_calls": ["x"]}).to_string();
        let wide_line = json!({"type": "PLANNER_RESPONSE", "status": "RUNNING", "tool_calls": ["x"], "blob": "w".repeat(9_000)}).to_string();
        fs::write(&done_path, format!("{prefix}{done_line}\n")).unwrap();
        fs::write(&live_path_a, format!("{prefix}{live_line}\n")).unwrap();
        fs::write(&live_path_b, format!("{prefix}{live_line}\n")).unwrap();
        fs::write(&wide_path, format!("{prefix}{wide_line}\n")).unwrap();

        let k = Knobs::of(&Settings::empty());
        let mark = fleetd_infra::proc::thread_read_mark();
        let live_a = agy_is_running(&live_path_a, &k, None).map_err(|Unread(s)| s).unwrap();
        let live_b = agy_is_running(&live_path_b, &k, None).map_err(|Unread(s)| s).unwrap();
        let delta = fleetd_infra::proc::thread_read_delta(mark).expect("thread_read_delta");
        let wide_v = agy_is_running(&wide_path, &k, None).map_err(|Unread(s)| s).unwrap();
        let done_v = agy_is_running(&done_path, &k, None).map_err(|Unread(s)| s).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(live_a, (true, false));
        assert_eq!(live_b, (true, false));
        assert_eq!(wide_v, (true, false));
        assert_eq!(done_v, (false, false));
        assert!(
            delta < 24 * 1024,
            "cold agy_is_running over two 130 KiB transcripts must probe progressively (< 24 KiB), read {delta} B"
        );
    }

    /// danger: stuck: `helper_door_rows` called uncached `finished_record` on every silent finished subagent on
    /// every warm call, re-reading 1,000+ `.meta.json` files per seat tick instead of consulting `self.settled`.
    #[test]
    fn helper_door_rows_skips_rereading_settled_finished_metas_on_warm_calls() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("census-door-settled-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sess = dir.join("sess-door");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let pad = "m".repeat(4096);
        let meta_body = json!({"finished": true, "description": pad}).to_string();
        for i in 0..200usize {
            let id = format!("f{i:03}");
            fs::write(subs.join(format!("agent-{id}.jsonl")), b"{\"type\":\"assistant\"}\n").unwrap();
            fs::write(subs.join(format!("agent-{id}.meta.json")), &meta_body).unwrap();
        }
        let mut k = Knobs::of(&Settings::empty());
        k.live_max_age_s = 10.0;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64() + 3600.0;
        let mut census = Census {
            procs: Some((Instant::now(), Arc::default())),
            ..Census::default()
        };
        let cold = census.helper_door_rows(&sess, now, &k).unwrap();
        assert_eq!(cold.len(), 200);
        assert!(cold.iter().all(|(_, _, v)| *v == HelperVerdict::Ended));

        let mark = fleetd_infra::proc::thread_read_mark();
        let warm = census.helper_door_rows(&sess, now, &k).unwrap();
        let warm_read = fleetd_infra::proc::thread_read_delta(mark).expect("thread_read_delta");
        assert_eq!(warm.len(), 200);
        assert!(warm.iter().all(|(_, _, v)| *v == HelperVerdict::Ended));
        assert!(
            warm_read < 32 * 1024,
            "warm helper_door_rows must reuse settled verdicts without re-reading 200 meta.json files (< 32 KiB), read {warm_read} B"
        );

        // Appending a new running line (and clearing finished meta, as a resumed helper does past META_SLACK_S)
        // invalidates the settled stamp immediately.
        let resumed = subs.join("agent-f000.jsonl");
        fs::write(subs.join("agent-f000.meta.json"), json!({"description": "resumed"}).to_string()).unwrap();
        fs::write(
            &resumed,
            format!(
                "{}\n",
                json!({"type": "user", "message": {"content": "resumed"}})
            ),
        )
        .unwrap();
        let now_live = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let after = census.helper_door_rows(&sess, now_live, &k).unwrap();
        assert!(
            after.iter().any(|(id, _, v)| id == "f000" && matches!(v, HelperVerdict::Runs(Runs::Working))),
            "modified transcript must invalidate settled cache and report Working"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: stuck: `holders()` skipped running subagents even when `self.tails` already held their live shell
    /// and never cached aged parent-owned shells while any running subagent was skipped, re-scanning finished
    /// transcripts on every tick until blowing `subagent_cap.count_budget_s`.
    #[test]
    fn holders_resolves_running_tail_shells_and_caches_aged_parent_shells() {
        use std::io::Write;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("census-holders-run-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sess = dir.join("sess-hr");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let fmt_ts = |ep: f64| fleetd_infra::time::epoch_ts(ep as i64);
        let pad = "q".repeat(3600);
        for i in 0..20usize {
            let p = subs.join(format!("agent-fin{i:02}.jsonl"));
            let mut f = fs::File::create(&p).unwrap();
            for j in 0..60usize {
                writeln!(f, "{}", json!({"type": "assistant", "timestamp": fmt_ts(now - 300.0 + j as f64), "pad": pad})).unwrap();
            }
            writeln!(
                f,
                "{}",
                json!({"type": "assistant", "timestamp": fmt_ts(now - 10.0), "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}})
            )
            .unwrap();
        }
        let run_path = subs.join("agent-run0.jsonl");
        fs::write(
            &run_path,
            format!(
                "{}\n",
                json!({
                    "type": "user",
                    "timestamp": fmt_ts(now - 20.0),
                    "toolUseResult": {"backgroundTaskId": "b_run_tail"},
                    "message": {"content": [{"type": "tool_result"}]}
                })
            ),
        )
        .unwrap();

        let mut k = Knobs::of(&Settings::empty());
        k.shell_search_max = 64;
        let mut census = Census {
            procs: Some((
                Instant::now(),
                Arc::new(BTreeMap::from([(
                    "sess-hr".to_owned(),
                    BTreeMap::from([(
                        "b_run_tail".to_owned(),
                        Shell { pids: vec![41], started: Some(now - 20.0), ..Shell::default() },
                    )]),
                )])),
            )),
            ..Census::default()
        };
        // Populate `self.tails` via `is_running`, just like `count()` and `helper_door_rows()` do.
        assert_eq!(census.is_running(&sess, "run0", &run_path, None, &k).map(|r| r.0), Some(true));
        let running_set = BTreeSet::from([run_path.clone()]);
        let mut why = Map::new();
        let m1 = fleetd_infra::proc::thread_read_mark();
        let held1 = census.holders(&sess, now, &running_set, None, &k, &mut why).unwrap_or_else(|Unread(w)| panic!("{w}")).unwrap();
        let read_tail_shell = fleetd_infra::proc::thread_read_delta(m1).expect("delta");
        assert!(held1.is_empty(), "running subagent's shell is not a finished holder");
        assert!(
            read_tail_shell < 128 * 1024,
            "holders() must resolve running subagent's tail shell without scanning 20 finished transcripts (< 128 KiB), read {read_tail_shell} B"
        );
        // When `run0` finishes while `b_run_tail` stays live, cached owner attributes it immediately.
        fs::write(subs.join("agent-run0.meta.json"), json!({"finished": true}).to_string()).unwrap();
        let m2 = fleetd_infra::proc::thread_read_mark();
        let held2 = census.holders(&sess, now, &BTreeSet::new(), None, &k, &mut why).unwrap_or_else(|Unread(w)| panic!("{w}")).unwrap();
        let read_after_fin = fleetd_infra::proc::thread_read_delta(m2).expect("delta");
        assert_eq!(held2.get(&run_path), Some(&vec!["b_run_tail".to_owned()]));
        assert!(read_after_fin < 64 * 1024, "cached owner must attribute after finish (< 64 KiB), read {read_after_fin} B");

        // Aged parent-owned shell (>= YOUNG_S) alongside a running subagent settles and caches in `owners`.
        let run2 = subs.join("agent-run2.jsonl");
        fs::write(&run2, format!("{}\n", json!({"type": "user", "timestamp": fmt_ts(now - 200.0), "message": {"content": "working"}}))).unwrap();
        census.procs = Some((
            Instant::now(),
            Arc::new(BTreeMap::from([(
                "sess-hr".to_owned(),
                BTreeMap::from([(
                    "b_old_parent".to_owned(),
                    Shell { pids: vec![42], started: Some(now - 120.0), ..Shell::default() },
                )]),
            )])),
        ));
        let run2_set = BTreeSet::from([run2.clone()]);
        let _ = census.holders(&sess, now, &run2_set, None, &k, &mut why).unwrap_or_else(|Unread(w)| panic!("{w}")).unwrap();
        let m3 = fleetd_infra::proc::thread_read_mark();
        for _ in 0..3 {
            let h = census.holders(&sess, now, &run2_set, None, &k, &mut why).unwrap_or_else(|Unread(w)| panic!("{w}")).unwrap();
            assert!(h.is_empty());
        }
        let read_repeat = fleetd_infra::proc::thread_read_delta(m3).expect("delta");
        assert!(
            census.owners.get(&(sess.clone(), "b_old_parent".to_owned())) == Some(&PathBuf::new()),
            "aged parent shell must cache parent ownership in self.owners"
        );
        assert!(read_repeat < 64 * 1024, "repeated holders() on aged parent shell must hit owners cache (< 64 KiB), read {read_repeat} B");
        let _ = fs::remove_dir_all(&dir);
    }

    // danger: stuck: a Claude helper stopped by TaskStop in the parent transcript keeps holding a free-place slot until age-out; SendMessage revives it.
    #[test]
    fn taskstop_in_parent_ends_claude_helper_and_send_message_revives_it() {
        use std::io::Write as _;

        let root = std::env::temp_dir().join(format!("fleet-census-t15336-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sess = root.join("sess-ts");
        let sub = sess.join("subagents");
        fs::create_dir_all(&sub).unwrap();
        let parent = root.join("sess-ts.jsonl");
        fs::write(&parent, "").unwrap();

        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let ts = |off: f64| fleetd_seats::record::epoch_ts(now + off).unwrap();
        let brief = json!({"type": "user", "timestamp": ts(-60.0), "message": {"role": "user", "content": "Work task/25336"}});
        let work = json!({"type": "assistant", "timestamp": ts(-50.0), "message": {"role": "assistant", "stop_reason": "tool_use", "content": [{"type": "tool_use", "id": "b1", "name": "Bash", "input": {"command": "ls"}}]}});
        for id in ["h_ts", "h_qk"] {
            fs::write(sub.join(format!("agent-{id}.meta.json")), json!({"description": id}).to_string()).unwrap();
            fs::write(sub.join(format!("agent-{id}.jsonl")), format!("{brief}\n{work}\n")).unwrap();
        }

        let payload = json!({"session_id": "sess-ts", "transcript_path": parent});
        let mut k = Knobs::of(&Settings::empty()).reserve_off();
        k.stop_statuses = ["completed", "failed", "killed", "stopped"].map(String::from).to_vec();
        let mut c = Census::default();

        // Refused TaskStop leaves both helpers live.
        let refused = format!(
            "{}\n{}\n",
            json!({"type": "assistant", "timestamp": ts(-40.0), "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "r1", "name": "TaskStop", "input": {"task_id": "h_ts"}}]}}),
            json!({"type": "user", "timestamp": ts(-40.0), "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "r1", "is_error": true, "content": "Permission denied for TaskStop"}]}}),
        );
        fs::write(&parent, &refused).unwrap();
        assert_eq!(c.live(&payload, None, now, &k)["live"], json!(2));

        // Succeeded TaskStop (toolUseResult) for h_ts + attachment queued_command killed for h_qk -> 0 live.
        let mut pf = fs::OpenOptions::new().append(true).open(&parent).unwrap();
        writeln!(
            pf,
            "{}",
            json!({"type": "user", "timestamp": ts(-30.0), "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "ok1", "content": "Successfully stopped task: h_ts"}]}, "toolUseResult": {"message": "Successfully stopped task: h_ts", "task_id": "h_ts", "task_type": "local_agent"}})
        )
        .unwrap();
        writeln!(
            pf,
            "{}",
            json!({"type": "attachment", "timestamp": ts(-30.0), "attachment": {"type": "queued_command", "prompt": "<task-notification>\n<task-id>h_qk</task-id>\n<status>killed</status>\n</task-notification>"}})
        )
        .unwrap();
        drop(pf);
        assert_eq!(c.live(&payload, None, now, &k)["live"], json!(0), "stopped helpers must not count live");

        // SendMessage revives h_ts (newer timestamp > -30.0) -> 1 live.
        let mut hf = fs::OpenOptions::new().append(true).open(sub.join("agent-h_ts.jsonl")).unwrap();
        writeln!(hf, "{}", json!({"type": "user", "timestamp": ts(-10.0), "message": {"role": "user", "content": "Resume work"}})).unwrap();
        drop(hf);
        assert_eq!(c.live(&payload, None, now, &k)["live"], json!(1), "SendMessage must revive stopped helper");

        let _ = fs::remove_dir_all(&root);
    }

    // danger: stuck: a helper whose background command started >64 KiB back must still count live+waiting in Census
    // across end_turn via the shared incremental BgStartStore (no wider tail), and release incrementally on append.
    #[test]
    fn bg_start_beyond_64k_holds_in_census_and_releases_incrementally() {
        use std::io::Write as _;

        let root = std::env::temp_dir().join(format!("fleet-census-bg64-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sess = root.join("sess-bg64");
        let sub = sess.join("subagents");
        fs::create_dir_all(&sub).unwrap();
        let parent = root.join("sess-bg64.jsonl");
        fs::write(&parent, "").unwrap();

        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let ts = |off: f64| fleetd_infra::time::epoch_ts((now + off) as i64);
        let pad = "q".repeat(3800);
        let filler: String = (0..32)
            .map(|i| format!("{}\n", json!({"type": "assistant", "timestamp": ts(-90.0 + i as f64 * 0.5), "pad": pad})))
            .collect();
        assert!(filler.len() > 120 * 1024);

        let helper_path = sub.join("agent-h_far.jsonl");
        fs::write(
            &helper_path,
            format!(
                "{}\n{}\n{filler}{}\n",
                json!({"type": "user", "timestamp": ts(-150.0), "message": {"role": "user", "content": "Work task/25336"}}),
                json!({"type": "user", "timestamp": ts(-140.0), "toolUseResult": {"backgroundTaskId": "bg_far_1"}, "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "running"}]}}),
                json!({"type": "assistant", "timestamp": ts(-20.0), "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "Waiting"}]}}),
            ),
        )
        .unwrap();

        let payload = json!({"session_id": "sess-bg64", "transcript_path": parent});
        let mut k = Knobs::of(&Settings::empty()).reserve_off();
        k.tail_bytes = 65_536;
        let mut c = Census { procs: Some((Instant::now(), Arc::new(BTreeMap::new()))), ..Census::default() };

        let got = c.live(&payload, None, now, &k);
        assert_eq!(got["live"], json!(1), "helper with >64 KiB open bg start must hold live: {got}");
        assert_eq!(got["parts"]["waiting"], json!(1), "must count as waiting: {got}");
        assert_eq!(c.running(&payload, now, &k).unwrap().get("h_far"), Some(&Some(true)));
        let door = c.helper_door_rows(&sess, now, &k).unwrap();
        assert!(
            door.iter().any(|(id, _, v)| id == "h_far" && matches!(v, HelperVerdict::Runs(Runs::Working))),
            "helper_door_rows must report h_far running: {door:?}"
        );

        // Append <task-notification> + end_turn: must advance incrementally (no full >120 KiB re-read) and release.
        let mut hf = fs::OpenOptions::new().append(true).open(&helper_path).unwrap();
        writeln!(
            hf,
            "{}\n{}",
            json!({"type": "user", "timestamp": ts(-10.0), "message": {"role": "user", "content": "<task-notification><task-id>bg_far_1</task-id><status>completed</status></task-notification>"}}),
            json!({"type": "assistant", "timestamp": ts(-5.0), "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "All done"}]}}),
        )
        .unwrap();
        drop(hf);

        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let after = c.live(&payload, None, now, &k);
        let delta = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        assert_eq!(after["live"], json!(0), "helper must release once <task-notification> arrives: {after}");
        assert!(delta < 32 * 1024, "incremental append must not re-read >120 KiB file (read {delta} B)");
        assert_eq!(c.running(&payload, now, &k).unwrap().get("h_far"), Some(&Some(false)));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_finished_flag_at_a_pause_holds_until_the_parent_hears_the_end() {
        use std::io::Write as _;
        use std::time::Duration;

        let root = std::env::temp_dir().join(format!(
            "fleet-census-pause-15336-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let sess = root.join("sess-pause");
        let sub = sess.join("subagents");
        fs::create_dir_all(&sub).unwrap();
        let parent = root.join("sess-pause.jsonl");

        let now = fleetd_infra::time::now_epoch();
        let ts = |off: f64| fleetd_seats::record::epoch_ts(now + off).unwrap();
        let line = |v: Value| format!("{v}\n");
        let ended = line(json!({
            "type": "assistant",
            "timestamp": ts(-5.0),
            "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "Wait"}]}
        }));
        let brief = line(json!({
            "type": "user",
            "timestamp": ts(-90.0),
            "message": {"role": "user", "content": "Work task/25336"}
        }));
        let note = |id: &str, extra: &str, at: f64| {
            line(json!({
                "type": "user",
                "timestamp": ts(at),
                "message": {"role": "user", "content": format!("<task-notification><task-id>{id}</task-id><status>completed</status>{extra}</task-notification>")}
            }))
        };
        let paused = "<note>This agent stopped with background work of its own still running. It may resume on its own.</note>";

        fs::write(&parent, note("waits", paused, -5.0) + &note("done", "", -5.0)).unwrap();
        let tx = |id: &str| sub.join(format!("agent-{id}.jsonl"));
        for id in ["waits", "done", "unsaid"] {
            fs::write(tx(id), brief.clone() + &ended).unwrap();
            fs::write(sub.join(format!("agent-{id}.meta.json")), json!({"description": id, "finished": true}).to_string()).unwrap();
        }

        let stop = fleetd_seats::helperdoor::StopSettings::default();
        let runs_door = |id: &str, stop: &fleetd_seats::helperdoor::StopSettings| {
            fleetd_seats::helperdoor::claude_helper_running_with(&sub, id, &tx(id), stop, Some(Instant::now() + Duration::from_secs(5)))
        };
        let payload = json!({"session_id": "sess-pause", "transcript_path": parent});
        let k = Knobs::of(&Settings::empty()).reserve_off();
        let mut c = Census { procs: Some((Instant::now(), Arc::new(BTreeMap::new()))), ..Census::default() };

        // Both helperdoor and Census agree: paused helper holds despite finished:true; done/unsaid are gone.
        assert_eq!(runs_door("waits", &stop), Some(true), "door: paused over its own command");
        assert_eq!(c.running(&payload, now, &k).unwrap().get("waits"), Some(&Some(true)), "census.running: paused over its own command");
        assert_eq!(c.running(&payload, now, &k).unwrap().get("done"), Some(&Some(false)), "census.running: done");
        assert_eq!(c.running(&payload, now, &k).unwrap().get("unsaid"), Some(&Some(false)), "census.running: unsaid");
        assert_eq!(c.live(&payload, None, now, &k)["live"], json!(1), "census.live: paused helper counts live");
        let door = c.helper_door_rows(&sess, now, &k).unwrap();
        assert!(
            door.iter().any(|(id, _, v)| id == "waits" && matches!(v, HelperVerdict::Runs(Runs::Working))),
            "census.helper_door_rows must hold paused helper: {door:?}"
        );
        assert!(
            door.iter().any(|(id, _, v)| id == "done" && *v == HelperVerdict::Ended),
            "census.helper_door_rows: done must be Ended: {door:?}"
        );
        let carried = c.helper_door_rows_mode(&sess, now, &k, true).unwrap();
        assert!(
            carried.iter().any(|(id, _, v)| id == "waits" && matches!(v, HelperVerdict::Runs(Runs::Working))),
            "carried age-capped census must hold recent paused helper: {carried:?}"
        );

        // Past live_max_age_s: a pause nobody ends is let go by both door and Census.
        // Backdate the paused transcript by 60 s instead of using live_max_age_s = 0.0, so a coarse fs mtime tick never races `now`.
        let old_at = std::time::SystemTime::now() - Duration::from_secs(60);
        fs::OpenOptions::new().write(true).open(tx("waits")).unwrap().set_modified(old_at).unwrap();
        let old_stop = fleetd_seats::helperdoor::StopSettings { live_max_age_s: 1.0, ..stop.clone() };
        let old_k = Knobs { live_max_age_s: 1.0, ..k.clone() };
        assert_eq!(runs_door("waits", &old_stop), Some(false), "door: let go at live_max_age_s");
        assert_eq!(c.is_running(&sess, "waits", &tx("waits"), None, &old_k).map(|r| r.0), Some(false), "census.is_running: let go at live_max_age_s");
        assert_eq!(c.live(&payload, None, now, &old_k)["live"], json!(0), "census.live: let go at live_max_age_s");

        // Parent hears the real end notification: both door and Census release immediately on the next call.
        let mut parent_file = fs::OpenOptions::new().append(true).open(&parent).unwrap();
        parent_file.write_all(note("waits", "", -2.0).as_bytes()).unwrap();
        drop(parent_file);
        assert_eq!(runs_door("waits", &stop), Some(false), "door: the parent heard the end");
        assert_eq!(c.running(&payload, now, &k).unwrap().get("waits"), Some(&Some(false)), "census.running: the parent heard the end");
        assert_eq!(c.live(&payload, None, now, &k)["live"], json!(0), "census.live: the parent heard the end");
        let door_after = c.helper_door_rows(&sess, now, &k).unwrap();
        assert!(
            door_after.iter().any(|(id, _, v)| id == "waits" && *v == HelperVerdict::Ended),
            "census.helper_door_rows: released once parent heard the end: {door_after:?}"
        );

        // Shared Census isolation: an age-capped pass (`age_cap = true`) settling an old open-`tool_use` helper as
        // `Ended` must NOT poison `self.settled` for a subsequent restart-door pass (`age_cap = false`, `Runs::Silent`).
        let silent_tx = sub.join("agent-silent.jsonl");
        let open_tool = line(json!({
            "type": "assistant",
            "timestamp": ts(-20_000.0),
            "message": {"role": "assistant", "stop_reason": "tool_use", "content": [{"type": "tool_use", "id": "t9", "name": "Bash", "input": {"command": "git push"}}]}
        }));
        fs::write(&silent_tx, &open_tool).unwrap();
        fs::write(sub.join("agent-silent.meta.json"), json!({"description": "silent prompt"}).to_string()).unwrap();
        let future_now = now + k.live_max_age_s + 3600.0;
        let carried_old = c.helper_door_rows_mode(&sess, future_now, &k, true).unwrap();
        assert!(
            carried_old.iter().any(|(id, _, v)| id == "silent" && *v == HelperVerdict::Ended),
            "age-capped pass must return Ended without opening: {carried_old:?}"
        );
        let door_old = c.helper_door_rows_mode(&sess, future_now, &k, false).unwrap();
        assert!(
            door_old.iter().any(|(id, _, v)| id == "silent" && matches!(v, HelperVerdict::Runs(Runs::Silent))),
            "shared Census must not poison restart-door Runs::Silent after age-capped pass: {door_old:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    // danger: stuck: Census holds private ParentStopStore and BgStartStore separate from helperdoor's process-wide caches, double-scanning up to 64 MiB parent transcripts per seat in planner-seatlive and re-scanning cold in every lane-fill-nudge / lane-end Census::default().
    #[test]
    fn census_shares_parent_stop_and_bg_start_caches_with_helperdoor() {
        use std::io::Write as _;
        use std::time::Duration;

        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-census-shared-stop-bg-{}-{stamp}", std::process::id()));
        let (sess, parent) = (root.join("sess-shared"), root.join("sess-shared.jsonl"));
        let sub = sess.join("subagents");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&sub).unwrap();
        let now = fleetd_infra::time::now_epoch();
        let ts = |off: f64| fleetd_seats::record::epoch_ts(now + off).unwrap();

        // Build a 6 MiB parent transcript so cold re-scans stand out clearly over small metadata/tail reads.
        let mut pfile = fs::File::create(&parent).unwrap();
        let pad = "p".repeat(3800);
        for i in 0..1600 {
            let line = format!(
                "{}\n",
                json!({"type": "assistant", "timestamp": ts(-600.0 + (i as f64) * 0.2), "message": {"content": pad}})
            );
            pfile.write_all(line.as_bytes()).unwrap();
        }
        drop(pfile);

        // 1. Finished subagent whose `finished: true` meta triggers `paused_for_own_work_at` (warms helperdoor::PARENT_STOP_CACHE).
        let done_tx = sub.join("agent-done1.jsonl");
        fs::write(&done_tx, format!("{}\n", json!({"type": "assistant", "timestamp": ts(-500.0), "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "ok"}]}}))).unwrap();
        fs::write(sub.join("agent-done1.meta.json"), json!({"finished": true}).to_string()).unwrap();

        // 2. Live subagent whose `is_running_at` checks `notified_until` on the same parent.
        let live_tx = sub.join("agent-live1.jsonl");
        fs::write(&live_tx, format!("{}\n", json!({"type": "assistant", "timestamp": ts(-500.0), "message": {"role": "assistant", "stop_reason": "tool_use", "content": [{"type": "tool_use", "id": "u1", "name": "Bash", "input": {"command": "echo hi"}}]}}))).unwrap();

        // 3. Ended subagent > 2 MiB with background start near byte 0 (triggers open_bg_shells past 64 KiB tail).
        let bg_tx = sub.join("agent-bg1.jsonl");
        let mut bfile = fs::File::create(&bg_tx).unwrap();
        let bg_start = format!("{}\n", json!({"type": "user", "timestamp": ts(-500.0), "toolUseResult": {"backgroundTaskId": "bg-42"}, "message": {"content": [{"type": "tool_result"}]}}));
        bfile.write_all(bg_start.as_bytes()).unwrap();
        for _ in 0..600 {
            let line = format!("{}\n", json!({"type": "assistant", "timestamp": ts(-400.0), "message": {"content": pad}}));
            bfile.write_all(line.as_bytes()).unwrap();
        }
        let bg_end = format!("{}\n", json!({"type": "assistant", "timestamp": ts(-300.0), "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "waiting"}]}}));
        bfile.write_all(bg_end.as_bytes()).unwrap();
        drop(bfile);

        // Settle all files past the 2 s racy-clean window so caches may hold them, matching done1's `-500s` mtime
        // so `paused_for_own_work_at` covers down to `ts(-500.0)` just as `live1`'s `notified_until` does.
        let past_done = std::time::SystemTime::now() - Duration::from_secs(500);
        for p in [&done_tx, &sub.join("agent-done1.meta.json")] {
            fs::OpenOptions::new().write(true).open(p).unwrap().set_modified(past_done).unwrap();
        }
        let past = std::time::SystemTime::now() - Duration::from_secs(10);
        for p in [&parent, &live_tx, &bg_tx] {
            fs::OpenOptions::new().write(true).open(p).unwrap().set_modified(past).unwrap();
        }

        let mut k = Knobs::of(&Settings::empty()).reserve_off();
        k.shell_snapshot_s = 60.0;
        let payload = json!({"session_id": "sess-shared", "transcript_path": parent.to_string_lossy()});

        // Warm helperdoor::PARENT_STOP_CACHE via `paused_for_own_work_at` (done1) and BG_START_CACHE via Census 1 (bg1).
        let mut c1 = Census { procs: Some((Instant::now(), Arc::new(BTreeMap::new()))), ..Census::default() };
        assert_eq!(c1.is_running_at(&sess, "done1", &done_tx, None, Some(now), true, true, true, &k, None).map(|r| r.0), Some(false));
        assert_eq!(c1.is_running_at(&sess, "bg1", &bg_tx, None, Some(now), true, true, true, &k, None).map(|r| r.0), Some(true));

        // Now measure rchar across (a) c1 checking live1 (`notified_until` on the already-warm parent) and
        // (b) a fresh Census::default() (as lane-fill-nudge / lane-end / helper_census construct) running `live()`.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert_eq!(c1.is_running_at(&sess, "live1", &live_tx, None, Some(now), true, true, true, &k, None).map(|r| r.0), Some(true));
        let mut c2 = Census { procs: Some((Instant::now(), Arc::new(BTreeMap::new()))), ..Census::default() };
        assert_eq!(c2.live(&payload, None, now, &k)["live"], json!(2));
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            delta < 256 * 1024,
            "shared ParentStopStore + BgStartStore must avoid re-scanning 6 MiB parent / 2 MiB child across helperdoor & fresh Census (< 256 KiB), read {delta} B"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shared_walks_serve_two_censuses_one_walk() {
        let root = std::env::temp_dir().join(format!("fleet-census-sharedwalk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sub = root.join("sess-sw/subagents");
        fs::create_dir_all(&sub).unwrap();
        fs::write(root.join("sess-sw.jsonl"), "").unwrap();
        fs::write(sub.join("agent-h.jsonl"), "{\"type\":\"user\",\"timestamp\":\"2020-01-01T00:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"Work\"}}\n").unwrap();
        let k = Knobs::of(&Settings::empty()).reserve_off();
        let p = json!({"session_id": "sess-sw", "transcript_path": root.join("sess-sw.jsonl")});
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let (mut a, mut b) = (Census::default().with_shared_walks(), Census::default().with_shared_walks());
        SHARED_WALK_WALKS.store(0, std::sync::atomic::Ordering::Relaxed);
        let first = a.live(&p, None, now, &k);
        assert_eq!((SHARED_WALK_WALKS.load(std::sync::atomic::Ordering::Relaxed), first["live"].as_i64()), (1, Some(1)));
        assert_eq!(b.live(&p, None, now, &k), first, "two consumers inside the window get identical census results");
        assert_eq!(SHARED_WALK_WALKS.load(std::sync::atomic::Ordering::Relaxed), 1, "the second census walked nothing");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shared_walks_miss_when_a_watched_file_changes() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!("fleet-census-sharedwalk-stamps-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sess = root.join("sess-sw2");
        let sub = sess.join("subagents");
        fs::create_dir_all(&sub).unwrap();
        let parent = root.join("sess-sw2.jsonl");
        fs::write(&parent, "").unwrap();
        let child = sub.join("agent-h.jsonl");
        fs::write(&child, "{\"type\":\"user\",\"timestamp\":\"2020-01-01T00:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"Work\"}}\n").unwrap();
        let meta = sub.join("agent-h.meta.json");
        let sig = 42u64;
        let census = Census::default();
        let keep = || shared_walk_keep(&sess, &child, true, sig, (true, false, Vec::new()), &census);
        let append = |p: &Path, line: &str| {
            fs::OpenOptions::new().append(true).open(p).unwrap().write_all(line.as_bytes()).unwrap();
        };
        keep();
        assert!(shared_walk_get(&sess, &child, true, sig).is_some(), "unchanged watch: the kept verdict stands");
        append(&parent, "{\"type\":\"user\"}\n");
        assert!(shared_walk_get(&sess, &child, true, sig).is_none(), "the parent transcript gained a line: the kept verdict is stale");
        keep();
        assert!(shared_walk_get(&sess, &child, true, sig).is_some(), "re-kept after the walk: the verdict stands again");
        append(&child, "{\"type\":\"assistant\"}\n");
        assert!(shared_walk_get(&sess, &child, true, sig).is_none(), "the transcript itself gained a line: stale too");
        keep();
        fs::write(&meta, "{\"finished\":true}\n").unwrap();
        assert!(shared_walk_get(&sess, &child, true, sig).is_none(), "the finished record appeared beside it: the stop is seen at once");
        let _ = fs::remove_dir_all(&root);
    }

    /// Brand-new Devin seat (neither `sessions.db` nor `session_locks/` exists yet):
    /// with a live pid, `helpers_of` must agree with `devin_sessions_of` (`Ok(vec![])`, idle 0)
    /// so `relaunch.rs` `door_of_with` does not stall in `Step::Unread`; with empty `pids`,
    /// or when only one of store/locks exists, it must still fail closed (`Err`).
    #[test]
    fn helpers_of_brand_new_devin_seat_returns_empty_and_guards_empty_pids() {
        let root = std::env::temp_dir().join(format!("fleet-census-devin-new-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let devin_data = root.join("devin-data");
        let proc_root = root.join("proc");
        fs::create_dir_all(&devin_data).unwrap();
        fs::create_dir_all(&proc_root).unwrap();
        let Value::Object(rec) = json!({
            "v": 2,
            "seat": "seat-devin-new",
            "family": "devin",
            "harness": "vendor-cli",
            "cli": "devin",
            "agent_cmd": format!("env XDG_DATA_HOME={} devin", devin_data.display()),
            "started_at": 1_700_000_000.0
        }) else { unreachable!() };
        assert_eq!(helpers_of(&root, &rec, &[52_001], &proc_root), Ok(Vec::new()));
        assert!(helpers_of(&root, &rec, &[], &proc_root).is_err(), "empty pids must fail closed");
        let store = fleetd_seats::devinstore::store_of(&rec).expect("devin store path");
        fs::create_dir_all(store.parent().unwrap()).unwrap();
        fs::write(&store, b"").unwrap();
        assert!(helpers_of(&root, &rec, &[52_001], &proc_root).is_err(), "store without locks must fail closed");
        let _ = fs::remove_dir_all(&root);
    }
