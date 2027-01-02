use super::*;

    #[test]
    fn census_bounds_extreme_or_invalid_count_budget_without_panicking() {
        let root = std::env::temp_dir().join(format!("fleet-hardening-census-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let payload = json!({"transcript_path": root.join("sess.jsonl")});
        let mut k = Knobs::of(&Settings::empty());
        k.shell_snapshot_s = 60.0;
        let mut c = Census::default();
        for bad in [-1.0, f64::NAN, f64::INFINITY, 1e18, 1e30] {
            k.count_budget_s = bad;
            let _ = c.running(&payload, 1_800_000_000.0, &k);
            let _ = c.live(&payload, None, 1_800_000_000.0, &k);
            let _ = c.shells(&payload, 1_800_000_000.0, &k);
        }
        k.count_budget_s = 1e30;
        assert_eq!(c.running(&payload, 1_800_000_000.0, &k), Ok(BTreeMap::new()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cold_notified_recent_child_avoids_reading_full_64mib_parent_window() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!("fleet-cold-notified-ab-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sess = root.join("sess-ab");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let parent = root.join("sess-ab.jsonl");
        // Build a 64 MiB parent transcript spanning 2 hours, matching live hub parent transcripts.
        {
            let mut f = std::io::BufWriter::new(fs::File::create(&parent).unwrap());
            let pad = "a".repeat(3900);
            let total_lines = (64 << 20) / 4000;
            for i in 0..total_lines {
                let sec = (i * 7200) / total_lines;
                let h = 10 + sec / 3600;
                let m = (sec % 3600) / 60;
                let s = sec % 60;
                let ts = format!("2026-12-13T{h:02}:{m:02}:{s:02}Z");
                writeln!(f, "{}", json!({"type": "assistant", "timestamp": ts, "pad": pad})).unwrap();
            }
        }
        // Running child whose newest record is 15 seconds before parent EOF.
        let child = subs.join("agent-live1.jsonl");
        let child_row = json!({
            "type": "assistant",
            "timestamp": "2026-12-13T11:59:45Z",
            "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use"}]}
        });
        fs::write(&child, format!("{child_row}\n")).unwrap();

        let mut k = Knobs::of(&Settings::empty());
        k.notify_window_bytes = 64 << 20;
        k.shell_snapshot_s = 60.0;
        let payload = json!({
            "session_id": "sess-ab",
            "transcript_path": parent.to_string_lossy(),
        });
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let mut c = Census::default();

        let rchar_before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let t0 = Instant::now();
        let rows = c.running(&payload, now, &k).expect("running");
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let rchar_delta = fleetd_infra::proc::thread_read_bytes()
            .expect("rchar")
            .saturating_sub(rchar_before);
        eprintln!("AB_LANEEND_COLD_NOTIFIED rchar={rchar_delta} elapsed_ms={elapsed_ms:.2}");
        assert_eq!(rows.get("live1"), Some(&Some(true)), "live child must read running: {rows:?}");
        assert!(
            rchar_delta < 2 << 20,
            "cold notified on recent child must stop after initial chunks, not read full 64 MiB window (read {rchar_delta} bytes)"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn follow_stops_expands_backward_past_attachments_and_keeps_newest_stop() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!("fleet-follow-stops-correctness-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sess = root.join("sess-corr");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let parent = root.join("sess-corr.jsonl");
        {
            let mut f = std::io::BufWriter::new(fs::File::create(&parent).unwrap());
            let pad = "p".repeat(3900);
            let total_lines: usize = (4 << 20) / 4000;
            for i in 0..total_lines {
                let sec = (i * 7200) / total_lines;
                let h = 10 + sec / 3600;
                let m = (sec % 3600) / 60;
                let s = sec % 60;
                let ts = format!("2026-12-13T{h:02}:{m:02}:{s:02}Z");
                if i == total_lines / 4 {
                    writeln!(
                        f,
                        "{}",
                        json!({"type": "user", "timestamp": ts, "message": {"content": format!("{NOTE}<task-id>old1</task-id><status>completed</status>")}})
                    )
                    .unwrap();
                    writeln!(
                        f,
                        "{}",
                        json!({"type": "user", "timestamp": ts, "message": {"content": format!("{NOTE}<task-id>dual1</task-id><status>completed</status>")}})
                    )
                    .unwrap();
                } else if i == total_lines.saturating_sub(60) {
                    // Lagging attachment right at the start of the final ~240 KiB chunk must NOT fool floor_ts!
                    writeln!(
                        f,
                        "{}",
                        json!({"type": "attachment", "timestamp": "2026-12-13T09:00:00Z", "pad": pad})
                    )
                    .unwrap();
                } else if i == total_lines.saturating_sub(5) {
                    writeln!(
                        f,
                        "{}",
                        json!({"type": "user", "timestamp": "2026-12-13T11:59:50Z", "message": {"content": format!("{NOTE}<task-id>dual1</task-id><status>completed</status>")}})
                    )
                    .unwrap();
                } else {
                    writeln!(f, "{}", json!({"type": "assistant", "timestamp": ts, "pad": pad})).unwrap();
                }
            }
        }
        let mut k = Knobs::of(&Settings::empty());
        k.notify_window_bytes = 64 << 20;
        k.stop_statuses = vec!["completed".to_owned()];
        let mut c = Census::default();

        // 1. Recent child hits the fast path (stops within first chunk), seeing dual1's newest stop.
        assert!(c.notified(&parent, "dual1", Some("2026-12-13T11:59:00Z"), &k));
        // 2. Older child triggers backward expansion past the lagging attachment and finds its stop!
        assert!(c.notified(&parent, "old1", Some("2026-12-13T10:25:00Z"), &k));
        // 3.
        assert_eq!(c.stop_ts(&parent, "dual1", &k).as_deref(), Some("2026-12-13T11:59:50Z"));
        let _ = fs::remove_dir_all(&root);
    }

    /// A parent bigger than one count's budget converges: each read past the deadline is "budget" and keeps what it read, so
    /// the next goes on. RED ON THE OLD SOURCE: it began at byte 0 each time and a budget it missed once it missed for good.
    #[test]
    fn an_agy_parent_past_the_budget_is_read_to_its_end_over_the_next_reads() {
        let dir = std::env::temp_dir().join(format!("g5-agy-steps-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let parent = agy_transcript(&dir.join("brain"), "p");
        fs::create_dir_all(parent.parent().unwrap()).unwrap();
        let spawn = |cid: &str| json!({"type": "GENERIC", "content": format!("Created the following subagent: {}", json!({"conversationId": cid}))}).to_string() + "\n";
        let pad = json!({"type": "GENERIC", "content": "x".repeat(1 << 20)}).to_string() + "\n";
        fs::write(&parent, spawn("first") + &pad.repeat(17) + &spawn("last")).unwrap();
        let past = Some(Instant::now());
        for _ in 0..2 {
            assert_eq!(agyledger::read(&parent, past).map(|l| l.ids), Err("budget".to_owned()));
        }
        let ids = agyledger::read(&parent, past).map(|l| l.ids);
        assert_eq!(ids, Ok(vec!["first".to_owned(), "last".to_owned()]));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The hooks ask this of every agy call: a helper names its parent, a conversation agy opened in a pane names none, and
    /// where neither record is there the question stays open. A helper resumed in a pane is a main conversation.
    #[test]
    fn a_helper_conversation_names_its_parent_until_a_pane_opens_it() {
        let dir = std::env::temp_dir().join(format!("g5-caller-parent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (main, helper) = ("11111111-1111-4111-8111-111111111111", "22222222-2222-4222-8222-222222222222");
        let home = |own: &str| dir.join("brain").join(own).join(".system_generated");
        for (own, sender) in [(main, helper), (helper, main)] {
            fs::create_dir_all(home(own).join("messages")).unwrap();
            fs::create_dir_all(home(own).join("logs")).unwrap();
            fs::write(home(own).join("messages/m.json"), json!({"sender": sender}).to_string()).unwrap();
            fs::write(home(own).join("logs/transcript.jsonl"), "{}\n").unwrap();
        }
        let envelope = format!("Created At: x\nCreated the following subagent:\n{}", json!({"conversationId": helper}));
        // A command's output and a file view quote the envelope; neither spawned anything.
        let quoted = format!("Created At: x\nCommand exited with code 0.\n{envelope}");
        let said = format!("{}\n{}\n", json!({"type": "GENERIC", "content": quoted}), json!({"type": "VIEW_FILE", "content": envelope}));
        fs::write(home(main).join("logs/transcript.jsonl"), &said).unwrap();
        let ask = |own: &str| caller_parent(&json!({"transcript_path": home(own).join(format!("logs/{own}.jsonl"))}));
        assert!(ask(helper)["unread"].is_string(), "a quoted envelope is no spawn: {}", ask(helper));
        fs::write(home(main).join("logs/transcript.jsonl"), format!("{said}{}\n", json!({"type": "GENERIC", "content": envelope}))).unwrap();
        assert_eq!(ask(helper), json!({"parent": main}));
        let open = |own: &str| {
            fs::create_dir_all(dir.join("presence")).unwrap();
            fs::write(dir.join("presence").join(format!("{own}.lock")), "").unwrap();
        };
        assert!(ask(main)["unread"].is_string(), "no lock and no parent proves nothing");
        open(main);
        assert_eq!(ask(main), json!({"parent": null}));
        assert_eq!(ask(helper), json!({"parent": main}));
        open(helper);
        assert_eq!(ask(helper), json!({"parent": null}), "a helper resumed in a pane is a main conversation");
        assert!(caller_parent(&json!({"transcript_path": "/home/u/.claude/projects/p/s.jsonl"}))["unread"].is_string());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn g2_claude_tail_caches_at_rest_and_slides_on_append() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("g5-g2-planner-tail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent-c1.jsonl");
        let pad = "a".repeat(250);
        {
            let mut f = fs::File::create(&path).unwrap();
            for i in 0..1000 {
                writeln!(
                    f,
                    "{}",
                    json!({"type": "assistant", "timestamp": "2026-12-14T00:00:00Z", "seq": i, "pad": pad})
                )
                .unwrap();
            }
        }
        let window = 65_536u64;
        let cold = tail(&path, window).expect("cold tail");
        assert!(cold.iter().any(|l| l.contains("\"seq\":999")));

        // At rest: 5 repeat tail() calls must read 0 bytes.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            let hit = tail(&path, window).expect("warm tail");
            assert_eq!(hit, cold);
        }
        let rest_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(rest_rchar < 1024, "at-rest planner tail() must read 0 file bytes, got {rest_rchar}");

        // Append 5 small lines (~120 B each): must read only O(delta + proof), not 5 * 64 KiB = 320 KiB.
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for i in 1000..1005 {
            let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(
                f,
                "{}",
                json!({"type": "assistant", "timestamp": "2026-12-14T00:01:00Z", "seq": i, "msg": "step"})
            )
            .unwrap();
            drop(f);
            let got = tail(&path, window).expect("append tail");
            assert!(
                got.iter().any(|l| l.contains(&format!("\"seq\":{i}"))),
                "appended line seq={i} must appear in tail"
            );
        }
        let append_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert!(
            append_rchar < 16 << 10,
            "5 small appends on 64 KiB planner tail must read < 16 KiB (not 320 KiB), got {append_rchar}"
        );

        // Rotate/replace inode: must reset and read fresh content.
        let tmp = dir.join("agent-c1.tmp");
        fs::write(&tmp, "{\"type\":\"assistant\",\"seq\":9999}\n").unwrap();
        fs::rename(&tmp, &path).unwrap();
        let rotated = tail(&path, window).expect("rotated tail");
        assert!(rotated.iter().any(|l| l.contains("\"seq\":9999")));
        assert!(!rotated.iter().any(|l| l.contains("\"seq\":1004")));

        // Symlink must be refused.
        let link = dir.join("agent-link.jsonl");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(tail(&link, window).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn proc_readers_refuse_symlinks_and_read_regular_files() {
        let dir = std::env::temp_dir().join(format!(
            "census-proc-failopen-{}-{}",
            std::process::id(),
            fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<8>().unwrap_or([0x3c; 8]))
        ));
        let proc = dir.join("proc");
        fs::create_dir_all(&proc).unwrap();

        let outside_stat = dir.join("outside-stat");
        fs::write(
            &outside_stat,
            "100 (bash) S 42 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 500 0 0\n",
        )
        .unwrap();
        fs::create_dir_all(proc.join("100")).unwrap();
        std::os::unix::fs::symlink(&outside_stat, proc.join("100/stat")).unwrap();
        assert!(
            stat_field(&proc, 100, 1).is_none(),
            "stat_field must refuse a symlinked /proc/<pid>/stat"
        );

        let outside_btime = dir.join("outside-btime");
        fs::write(&outside_btime, "btime 1700000000\n").unwrap();
        std::os::unix::fs::symlink(&outside_btime, proc.join("stat")).unwrap();
        let out_file = dir.join("sess1/tasks/sh1.output");
        fs::create_dir_all(out_file.parent().unwrap()).unwrap();
        fs::write(&out_file, b"").unwrap();
        fs::create_dir_all(proc.join("200/fd")).unwrap();
        fs::write(
            proc.join("200/stat"),
            "200 (python3) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 500 0 0\n",
        )
        .unwrap();
        fs::write(proc.join("200/cmdline"), b"python3\0script.py\0").unwrap();
        std::os::unix::fs::symlink(&out_file, proc.join("200/fd/1")).unwrap();
        let snap_link = held_shell_snapshot(&proc, &mut HashMap::new()).unwrap();
        assert!(
            snap_link["sess1"]["sh1"].started.is_none(),
            "held_shell_snapshot must refuse a symlinked /proc/stat"
        );
        // Control: regular /proc/stat supplies boot time.
        fs::remove_file(proc.join("stat")).unwrap();
        fs::write(proc.join("stat"), "btime 1700000000\n").unwrap();
        let snap_reg = held_shell_snapshot(&proc, &mut HashMap::new()).unwrap();
        assert!(
            snap_reg["sess1"]["sh1"].started.is_some(),
            "regular /proc/stat must supply shell start time"
        );

        let outside_cmdline = dir.join("outside-cmdline");
        fs::write(&outside_cmdline, b"sleep\x0060\0").unwrap();
        fs::create_dir_all(proc.join("300")).unwrap();
        std::os::unix::fs::symlink(&outside_cmdline, proc.join("300/cmdline")).unwrap();
        assert!(
            cmdline(&proc, 300).is_none(),
            "cmdline must refuse a symlinked /proc/<pid>/cmdline"
        );
        // Control: regular cmdline is bounded to 8192 bytes.
        fs::create_dir_all(proc.join("301")).unwrap();
        fs::write(proc.join("301/cmdline"), vec![b'a'; 9000]).unwrap();
        assert_eq!(cmdline(&proc, 301).unwrap().len(), 8192);

        let outside_children = dir.join("outside-children");
        fs::write(&outside_children, "401\n").unwrap();
        fs::create_dir_all(proc.join("400/task/400")).unwrap();
        fs::write(
            proc.join("400/cmdline"),
            b"bash\0/tmp/shell-snapshots/snapshot-bash-1.sh\0",
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside_children, proc.join("400/task/400/children")).unwrap();
        fs::create_dir_all(proc.join("401")).unwrap();
        fs::write(proc.join("401/cmdline"), b"sleep\x0060\0").unwrap();
        assert!(
            Pass::new(&proc, &mut HashMap::new()).idle(400).is_none(),
            "a holders pass must refuse a symlinked /proc/<pid>/task/<pid>/children"
        );
        // Control: regular children file detects idle wrapper.
        fs::remove_file(proc.join("400/task/400/children")).unwrap();
        fs::write(proc.join("400/task/400/children"), "401\n").unwrap();
        assert_eq!(Pass::new(&proc, &mut HashMap::new()).idle(400), Some(true));

        // Control: real /proc/self/auxv still resolves clock ticks.
        assert!(
            clock_ticks().is_some_and(|hz| hz > 0.0),
            "clock_ticks must read /proc/self/auxv via read_regular"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_owners_and_holders_avoid_full_transcript_and_parent_reads() {
        use std::io::Write;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("fleet-shell-read-cure-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sess = dir.join("sess-cure");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let pad = "p".repeat(3800);

        // Anchor timestamps near current wall clock so file mtimes (>= started - OWNER_SLACK_S) are realistic.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let fmt_ts = |ep: f64| fleetd_infra::time::epoch_ts(ep as i64);

        // 1. A 4 MiB finished subagent transcript spanning [now - 10800s .. now - 60s] with an early shell start
        //    `b_early` at `now - 10500s` (near byte 0) and a recent finish line at EOF.
        let big_fin = subs.join("agent-bigfin.jsonl");
        {
            let mut f = fs::File::create(&big_fin).unwrap();
            writeln!(
                f,
                "{}",
                json!({
                    "type": "user",
                    "timestamp": fmt_ts(now - 10800.0),
                    "message": {"content": "boot"}
                })
            )
            .unwrap();
            writeln!(
                f,
                "{}",
                json!({
                    "type": "user",
                    "timestamp": fmt_ts(now - 10500.0),
                    "toolUseResult": {"backgroundTaskId": "b_early"},
                    "message": {"content": [{"type": "tool_result"}]}
                })
            )
            .unwrap();
            let total_lines = 1150usize;
            for i in 0..total_lines {
                let ts = fmt_ts(now - 10400.0 + (i as f64 / total_lines as f64) * 10300.0);
                writeln!(f, "{}", json!({"type": "assistant", "timestamp": ts, "pad": pad})).unwrap();
            }
            writeln!(
                f,
                "{}",
                json!({
                    "type": "assistant",
                    "timestamp": fmt_ts(now - 60.0),
                    "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}
                })
            )
            .unwrap();
        }
        assert!(fs::metadata(&big_fin).unwrap().len() >= 4 << 20);

        // Cold search for a recent shell (`now - 120s`, not in `big_fin`) must stop after tail chunks (< 1.5 MiB),
        // NOT scan the full 4+ MiB file from byte 0.
        let mut k = Knobs::of(&Settings::empty());
        k.shell_search_max = 16;
        let mut census = Census::default();
        let live_recent = BTreeMap::from([(
            "b_recent".to_owned(),
            Shell { pids: vec![11], started: Some(now - 120.0), ..Shell::default() },
        )]);
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (owners, unproven) = census
            .shell_owners(&sess, &live_recent, now, None, &k)
            .unwrap_or_else(|Unread(w)| panic!("recent shell unread: {w}"));
        let read_recent = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(unproven.is_empty(), "recent shell must settle cleanly: {unproven:?}");
        assert_eq!(owners["b_recent"], Some(PathBuf::new()));
        assert!(
            read_recent < 1_500_000,
            "recent shell on 4+ MiB transcript must stop via backward timestamp cutoff (< 1.5 MiB), read {read_recent} B"
        );

        // Control: asking for `b_early` (`started = now - 10500s`) expands backward from `ix.floor` and finds it!
        let live_early = BTreeMap::from([(
            "b_early".to_owned(),
            Shell { pids: vec![12], started: Some(now - 10500.0), ..Shell::default() },
        )]);
        let (owners_early, unproven_early) = census
            .shell_owners(&sess, &live_early, now, None, &k)
            .unwrap_or_else(|Unread(w)| panic!("early shell unread: {w}"));
        assert!(unproven_early.is_empty());
        assert_eq!(
            owners_early["b_early"],
            Some(big_fin.clone()),
            "older shell near byte 0 must still be found via backward expansion"
        );

        // 2. Birth-time filter: a 4 MiB finished transcript born at `now - 60s` MUST NOT be scanned for an old shell
        //    started at `now - 7200s` (2 hours earlier), while a transcript with NO head timestamps fails open.
        let born_later = subs.join("agent-bornlater.jsonl");
        {
            let mut f = fs::File::create(&born_later).unwrap();
            for _ in 0..1050 {
                writeln!(f, "{}", json!({"type": "assistant", "timestamp": fmt_ts(now - 60.0), "pad": pad})).unwrap();
            }
        }
        let no_ts = subs.join("agent-nots.jsonl");
        fs::write(
            &no_ts,
            format!(
                "{}\n",
                json!({"type": "user", "toolUseResult": {"backgroundTaskId": "b_old_nots"}, "message": {"content": [{"type": "tool_result"}]}})
            ),
        )
        .unwrap();

        let mut census_bt = Census::default();
        // Remove big_fin so this sub-check isolates born_later + no_ts.
        fs::remove_file(&big_fin).unwrap();
        let live_old_miss = BTreeMap::from([(
            "b_old_miss".to_owned(),
            Shell { pids: vec![13], started: Some(now - 7200.0), ..Shell::default() },
        )]);
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (owners_bt, unproven_bt) = census_bt
            .shell_owners(&sess, &live_old_miss, now, None, &k)
            .unwrap_or_else(|Unread(w)| panic!("birth-time miss unread: {w}"));
        let read_bt = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert!(unproven_bt.is_empty());
        assert_eq!(owners_bt["b_old_miss"], Some(PathBuf::new()));
        assert!(
            read_bt < 256 << 10,
            "4+ MiB transcript born 2h after shell started must be skipped via head timestamp (< 256 KiB), read {read_bt} B"
        );

        // Fail-open control: transcript without head timestamps still finds `b_old_nots`.
        let live_old_nots = BTreeMap::from([(
            "b_old_nots".to_owned(),
            Shell { pids: vec![14], started: Some(now - 7200.0), ..Shell::default() },
        )]);
        let (owners_nots, unproven_nots) = census_bt
            .shell_owners(&sess, &live_old_nots, now, None, &k)
            .unwrap_or_else(|Unread(w)| panic!("no-ts unread: {w}"));
        assert!(unproven_nots.is_empty());
        assert_eq!(owners_nots["b_old_nots"], Some(no_ts.clone()));

        // 3. `holders()` skips running subagents AND skips reading `parent.jsonl` on young shells (< YOUNG_S),
        //    and seamlessly attributes the shell if that running subagent later finishes while the shell stays live!
        fs::remove_file(&born_later).unwrap();
        fs::remove_file(&no_ts).unwrap();
        let parent = with_ext(&sess, "jsonl");
        {
            let mut f = fs::File::create(&parent).unwrap();
            for _ in 0..1050 {
                writeln!(f, "{}", json!({"type": "assistant", "timestamp": fmt_ts(now - 30.0), "pad": pad})).unwrap();
            }
        }
        let running_sub = subs.join("agent-running.jsonl");
        {
            let mut f = fs::File::create(&running_sub).unwrap();
            for _ in 0..1050 {
                writeln!(f, "{}", json!({"type": "assistant", "timestamp": fmt_ts(now - 100.0), "pad": pad})).unwrap();
            }
            writeln!(
                f,
                "{}",
                json!({
                    "type": "user",
                    "timestamp": fmt_ts(now - 10.0),
                    "toolUseResult": {"backgroundTaskId": "b_young_run"},
                    "message": {"content": [{"type": "tool_result"}]}
                })
            )
            .unwrap();
            writeln!(
                f,
                "{}",
                json!({
                    "type": "assistant",
                    "timestamp": fmt_ts(now - 5.0),
                    "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}
                })
            )
            .unwrap();
        }
        let mut census_h = Census {
            procs: Some((
                Instant::now(),
                Arc::new(BTreeMap::from([(
                    "sess-cure".to_owned(),
                    BTreeMap::from([(
                        "b_young_run".to_owned(),
                        Shell { pids: vec![15], started: Some(now - 10.0), ..Shell::default() },
                    )]),
                )])),
            )),
            ..Census::default()
        };
        let running_set = BTreeSet::from([running_sub.clone()]);
        let mut why = Map::new();
        let r2 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let held_while_running = census_h
            .holders(&sess, now, &running_set, None, &k, &mut why)
            .unwrap_or_else(|Unread(w)| panic!("holders while running unread: {w}"))
            .unwrap();
        let read_holders = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r2);
        assert!(why.is_empty(), "holders while running must not fail: {why:?}");
        assert!(held_while_running.is_empty(), "running agent's own shell is not counted as a finished holder");
        assert!(
            read_holders < 256 << 10,
            "holders() must skip running 4+ MiB subagent and 4+ MiB parent on young shell (< 256 KiB), read {read_holders} B"
        );

        // Transition: now `running_sub` finishes (harness writes `.meta.json` `finished: true`, `running_set` becomes
        // empty) while `b_young_run` stays live! Because `owners` was NOT poisoned as parent-owned while `running_sub`
        // was skipped, `holders()` must now discover `running_sub` as the finished owner (and read < 1.5 MiB via
        // backward chunking!).
        fs::write(subs.join("agent-running.meta.json"), r#"{"finished": true}"#).unwrap();
        let r3 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let held_after_finish = census_h
            .holders(&sess, now, &BTreeSet::new(), None, &k, &mut why)
            .unwrap_or_else(|Unread(w)| panic!("holders after finish unread: {w}"))
            .unwrap();
        let read_after = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r3);
        assert!(why.is_empty(), "holders after finish must not fail: {why:?}");
        assert_eq!(
            held_after_finish.get(&running_sub),
            Some(&vec!["b_young_run".to_owned()]),
            "once the running subagent finishes, its live shell must be attributed to it"
        );
        assert!(
            read_after < 1_500_000,
            "post-finish attribution of young shell must use backward tail scan (< 1.5 MiB), read {read_after} B"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_search_max_prunes_newer_transcripts_and_reports_cap_cut() {
        use std::time::Duration;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("fleet-shell-cap-15865-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sess = dir.join("sess-cap15865");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let fmt_ts = |ep: f64| fleetd_infra::time::epoch_ts(ep as i64);

        // Starter transcript ran 2 hours ago and started `b_old_shell`; backdated so newer subagents sort ahead of it.
        let starter = subs.join("agent-starter.jsonl");
        fs::write(
            &starter,
            format!(
                "{}\n{}\n",
                json!({"type": "user", "timestamp": fmt_ts(now - 7200.0), "message": {"content": "start"}}),
                json!({
                    "type": "user",
                    "timestamp": fmt_ts(now - 7100.0),
                    "toolUseResult": {"backgroundTaskId": "b_old_shell"},
                    "message": {"content": [{"type": "tool_result"}]}
                })
            ),
        )
        .unwrap();
        let old_mtime = SystemTime::now() - Duration::from_secs(7000);
        fs::OpenOptions::new().write(true).open(&starter).unwrap().set_modified(old_mtime).unwrap();

        // Six newer subagents born strictly after `started + OWNER_SLACK_S` exceed `shell_search_max = 4`.
        for i in 0..6 {
            let p = subs.join(format!("agent-newer{i}.jsonl"));
            fs::write(
                &p,
                format!("{}\n", json!({"type": "assistant", "timestamp": fmt_ts(now - 30.0), "message": {"stop_reason": "end_turn", "content": []}})),
            )
            .unwrap();
        }

        let mut k = Knobs::of(&Settings::empty());
        k.shell_search_max = 4;
        let mut census = Census::default();
        let live_old = BTreeMap::from([(
            "b_old_shell".to_owned(),
            Shell { pids: vec![21], started: Some(now - 7100.0), ..Shell::default() },
        )]);
        let (owners, unproven) = census
            .shell_owners(&sess, &live_old, now, None, &k)
            .unwrap_or_else(|Unread(w)| panic!("old shell unread: {w}"));
        assert!(unproven.is_empty(), "newer transcripts must not burn shell_search_max: {unproven:?}");
        assert_eq!(owners["b_old_shell"], Some(starter.clone()), "starter past newer subagents must be found");

        // Five overlapping transcripts exceed `shell_search_max = 4`: `holders()` fails closed and names `shell_search_max=4`.
        for i in 0..5 {
            let p = subs.join(format!("agent-overlap{i}.jsonl"));
            fs::write(
                &p,
                format!("{}\n", json!({"type": "assistant", "timestamp": fmt_ts(now - 7300.0), "message": {"stop_reason": "end_turn", "content": []}})),
            )
            .unwrap();
            let ov_mtime = SystemTime::now() - Duration::from_secs(7050);
            fs::OpenOptions::new().write(true).open(&p).unwrap().set_modified(ov_mtime).unwrap();
        }
        let mut census_cap = Census {
            procs: Some((
                Instant::now(),
                Arc::new(BTreeMap::from([(
                    "sess-cap15865".to_owned(),
                    BTreeMap::from([(
                        "b_overcap".to_owned(),
                        Shell { pids: vec![22], started: Some(now - 7100.0), ..Shell::default() },
                    )]),
                )])),
            )),
            ..Census::default()
        };
        let mut why = Map::new();
        let held = census_cap
            .holders(&sess, now, &BTreeSet::new(), None, &k, &mut why)
            .unwrap_or_else(|Unread(w)| panic!("overcap holders unread: {w}"));
        assert!(held.is_none(), "overlapping transcripts exceeding shell_search_max must fail closed");
        assert_eq!(why.get("reader").and_then(Value::as_str), Some("shell-owners"), "{why:?}");
        let how = why.get("how").and_then(Value::as_str).unwrap_or("");
        assert!(how.contains("shell_search_max=4"), "shell-owners why must name shell_search_max=4, got: {how:?}");

        let _ = fs::remove_dir_all(&dir);
    }
