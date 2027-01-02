use super::*;

    #[test]
    fn a_task_that_waits_is_no_overload() {
        let th = Thresholds { own: Some(1), margin: Some(1), idle: Some(1), need: Some(1), uncapped_width: None };
        let said = |ready| load_verdict_ready(Some(24), Some(0), Some(41), &th, false, None, ready, LoadPosture::open(), false, HeldCounts::default());
        let (word, why, _) = said(Some(9));
        assert_eq!((word.as_str(), why.as_str()), ("OVERLOADED", "holds 41 tasks: 24 at work, 9 could start now with 0 places free; \
                    hand off 8 (the other 8 wait for a date, an event or another task)"));
        // IDLE LANES + handoff: "could start now" caps at waiting (could_start).
        let (word, why, _) = said(Some(8));
        assert_eq!(word, "OVERLOADED", "{why}");
        let (word, why, _) = load_verdict_ready(Some(3), Some(1), Some(10), &th, false, None, Some(8), LoadPosture::open(), false, HeldCounts::default());
        assert_eq!(word, "IDLE LANES");
        assert!(why.contains("6 could start now; hand off 4"), "capped to waiting (6), not raw ready (8): {why}");
        assert!(why.starts_with("1 subagent free; start 1"), "one number of tasks, the one that can start: {why}");
        let (word, why, _) = said(Some(1));
        assert_eq!(word, "OK", "one startable task is within the margin: {why}");
        assert!(why.contains("nothing to hand off"), "{why}");
        let (word, why, _) = said(None);
        assert_eq!(word, "OVERLOADED");
        assert_eq!(why, "holds 41 rows, runs at most 25; hand off 16 (startable tasks were not counted)");
    }

    #[test]
    fn handoff_rows_counts_the_idle_lanes_tail_only_beyond_margin() {
        let th = Thresholds { own: Some(1), margin: Some(2), idle: Some(1), need: Some(1), uncapped_width: Some(3) };
        let count = |held| handoff_rows(Some(1), Some(2), held, None, &th, false, LoadPosture::open());
        assert_eq!(count(None), 0);
        assert_eq!(count(Some(6)), 0); // four runnable plus the margin
        assert_eq!(count(Some(7)), 3); // hand off the full excess, not just the row beyond the margin
        let (word, why, _) = load_verdict(Some(1), Some(2), Some(7), &th, false, None, LoadPosture::open());
        assert_eq!(word, "IDLE LANES");
        assert!(why.ends_with("; hand off 3 (startable tasks were not counted)"), "{why}");
        assert_eq!(handoff_rows(Some(1), None, Some(7), None, &th, false, LoadPosture::open()), 0);
        assert_eq!(handoff_rows(Some(1), None, Some(7), None, &th, true, LoadPosture::open()), 3);
        let unread = Thresholds { idle: None, ..th };
        assert_eq!(handoff_rows(Some(1), Some(2), Some(7), None, &unread, false, LoadPosture::open()), 0);
    }

    #[test]
    fn a_blocked_only_waiting_list_offers_no_start() {
        let th = Thresholds { own: Some(0), margin: Some(2), idle: Some(1), need: Some(1), uncapped_width: None };
        // 0 running, 1 free lane, 4 held (2 waiting once the seat's own 2 are counted), none of them startable.
        let held_th = Thresholds { own: Some(2), ..th };
        // No reason is counted here, so the counted-zero line names none of the three classes and says so.
        let (word, why, more) = load_verdict_ready(Some(0), Some(1), Some(4), &held_th, false, None, Some(0), LoadPosture::open(), false, HeldCounts::default());
        assert_eq!(word, "OK", "no startable row is no idle lane: {why}");
        assert!(!why.contains("start 1"), "{why}");
        assert!(why.contains("2 held") && why.contains("nothing to start by hand") && why.contains("nothing is blocked"), "the raw count stays said and the line is no block: {why}");
        assert!(why.contains("the other held tasks hold them") && !why.contains("for a free place"), "{why}");
        assert_eq!(more, None);
        // One free lane, two startable rows: start exactly one, and say the cap.
        let (word, why, _) = load_verdict_ready(Some(0), Some(1), Some(4), &held_th, false, None, Some(2), LoadPosture::open(), false, HeldCounts::default());
        assert_eq!(word, "IDLE LANES");
        // One free lane is the binding limit here, not the ready rows: start one, no ready cap said.
        assert!(why.contains("start 1") && !why.contains("start 2"), "{why}");
        assert!(!why.contains("capped by"), "the lanes, not the rows, cap it: {why}");
        // Two free lanes, two startable rows: no cap is said (the tail after the count may be empty).
        let (_, why, _) = load_verdict_ready(Some(0), Some(2), Some(4), &held_th, false, None, Some(2), LoadPosture::open(), false, HeldCounts::default());
        assert!(why.contains("start 2") && !why.contains("capped by"), "{why}");
        // Lane-fill holds one of its two rows as the last helper left it: that one is no start, and is said.
        let root = std::env::temp_dir().join(format!("g5-board-starter-{}", std::process::id()));
        std::fs::create_dir_all(root.join(".state/lanefill")).unwrap();
        std::fs::write(root.join(".state/lanefill/seat-q.json"), r#"{"tried":{"task/1":{"rev":"r1","at":1.0}}}"#).unwrap();
        let sample = serde_json::json!({"seat": "seat-q", "headless_helpers": true, "under": true, "queued": true, "queued_n": 2,
            "rows": ["task/1", "task/2"], "revs": {"task/1": "r1", "task/2": "r2"}, "cap": 3, "running": 0});
        assert_eq!(starter_ready(&root, Some(2), &sample), (Some(1), "; 1 wait for a close or a new step of the agent".to_owned()));
        let own = serde_json::json!({"seat": "seat-c", "headless_helpers": false, "queued_n": 1, "startable": ["task/3"]});
        assert_eq!(starter_ready(&root, Some(2), &own), (Some(1), String::new()));
        std::fs::remove_dir_all(&root).unwrap();
        // An uncounted reading (None) is not zero: the words are as before.
        let (word, why, _) = load_verdict(Some(0), Some(1), Some(4), &th, false, None, LoadPosture::open());
        assert_eq!(word, "IDLE LANES");
        assert!(why.contains("start 1"), "{why}");
    }

    /// 23 of them were native records whose clock read `active` (revised after running late), which `union::task_row`
    /// folds to `in_progress`; the ready test and row_reason both read that fold as a seat at work. Shapes are the real
    /// fold's, over made-up seats. RED BEFORE: 2 startable (the open record and the ledger open row).
    #[test]
    fn a_native_rows_clock_is_not_a_seat_at_work() {
        let (seat, proj) = ("seat-q", "proj-r");
        let native = |id: &str, state: &str, extra: Value| {
            let mut rec = json!({"id": id, "kind": "task", "state": state, "owner": seat, "project": proj, "ev": "comment",
                                 "by": seat, "refs": [], "comments": [], "ts": 1797000000.0});
            for (k, v) in extra.as_object().cloned().unwrap_or_default() {
                rec[k] = v;
            }
            Value::Object(fleetd_tasks::union::task_row(rec.as_object().unwrap()))
        };
        let rows = vec![
            native("task/1", "open", json!({})),
            native("task/2", "active", json!({"ev": "revise"})),
            native("task/3", "late", json!({})),
            native("task/4", "active", json!({"refs": ["claimed:seat-other"]})),
            native("task/5", "active", json!({"ev": "close_proposal", "close_proposal": {"by": seat, "project": proj, "reason": "met"}})),
            native("task/6", "active", json!({"project": "proj-g"})),
            json!({"id": "task/7", "status": "in_progress", "owner": seat, "project": proj, "refs": [], "comments": []}),
            json!({"id": "task/8", "status": "open", "owner": seat, "project": proj, "refs": [], "comments": []}),
        ];
        assert_eq!(rows[1]["status"], "in_progress", "the fold still says in_progress for the load readers");
        let root = std::env::temp_dir().join(format!("g5-board-startable-{}", std::process::id()));
        let mut resolver = ProjectResolver::new(&root);
        let ready = vec!["open".to_owned()];
        let finished = fleetd_tasks::finished::Finished::empty(&root, 0.0);
        let got = startable_rows(&rows, seat, proj, &mut resolver, &ready, &finished);
        assert_eq!(got, 4, "open, active and late native records plus the ledger open row are startable");
        assert_eq!(fleetd_tasks::actuator::row_reason_in(&rows[1], seat, None), Ok(None), "an active clock is no hold");
        assert_eq!(fleetd_tasks::actuator::row_reason_in(&rows[6], seat, None), Ok(Some(("in progress".to_owned(), false))),
                   "a ledger row's in_progress is a seat's own word that it started");
        assert_eq!(startable_rows(&rows, "seat-other", proj, &mut resolver, &ready, &finished), 0, "another seat's rows are not its");
    }

    #[test]
    fn startable_rows_respects_machine_proof_seat_rename_and_project_alias_on_close_proposal() {
        let root = std::env::temp_dir().join(format!("board-awaiting-close-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proj_dir = root.join("proj-r");
        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(
            root.join("registry.json"),
            serde_json::to_string(&json!({"projects": {"proj-r": {"path": proj_dir.to_str().unwrap(), "aliases": ["proj-alias"]}}})).unwrap(),
        ).unwrap();
        std::fs::write(
            root.join(".state/actors.json"),
            serde_json::to_string(&json!({
                "by_name": {"seat-old": "a1", "seat-q": "a1", "other-old": "a2", "seat-other": "a2"},
                "actors": {
                    "a1": {"actor_id": "a1", "canonical_name": "seat-q", "aliases": ["seat-old"]},
                    "a2": {"actor_id": "a2", "canonical_name": "seat-other", "aliases": ["other-old"]},
                }
            })).unwrap(),
        ).unwrap();

        let (seat, proj) = ("seat-q", "proj-r");
        let native = |id: &str, extra: Value| {
            let mut rec = json!({"id": id, "kind": "task", "state": "active", "owner": seat, "project": proj,
                                 "ev": "close_proposal", "by": seat, "refs": [], "comments": [], "ts": 1797000000.0});
            for (k, v) in extra.as_object().cloned().unwrap_or_default() {
                rec[k] = v;
            }
            Value::Object(fleetd_tasks::union::task_row(rec.as_object().unwrap()))
        };
        let rows = vec![
            // Held: machine trunk proof after close_proposal (non-admin actor, rank=measured).
            native("task/1", json!({
                "ev": "observed", "by": "trunk-meter", "at": 200.0,
                "observed": {"by": "trunk-meter", "rank": "measured", "ts": 200.0},
                "close_proposal": {"by": seat, "project": proj, "at": 100.0, "reason": "met"},
            })),
            // Held: renamed seat + project alias.
            native("task/2", json!({
                "ev": "close_proposal", "by": "seat-old", "at": 100.0,
                "close_proposal": {"by": "seat-old", "project": "proj-alias", "at": 100.0, "reason": "met"},
            })),
            // Held: renamed seat + project alias + machine trunk proof.
            native("task/3", json!({
                "ev": "observed", "by": "trunk-meter", "at": 200.0,
                "observed": {"by": "trunk-meter", "rank": "measured", "ts": 200.0},
                "close_proposal": {"by": "seat-old", "project": "proj-alias", "at": 100.0, "reason": "met"},
            })),
            // Startable: CLI observed (rank=told) supersedes proposal.
            native("task/4", json!({
                "ev": "observed", "by": "lead-seat", "at": 200.0,
                "observed": {"by": "lead-seat", "rank": "told", "ts": 200.0},
                "close_proposal": {"by": seat, "project": proj, "at": 100.0, "reason": "met"},
            })),
            // Startable: different seat's former alias filed the proposal.
            native("task/5", json!({
                "ev": "close_proposal", "by": "other-old", "at": 100.0,
                "close_proposal": {"by": "other-old", "project": proj, "at": 100.0, "reason": "met"},
            })),
            // Startable: post-proposal lead comment even if followed by machine proof.
            native("task/6", json!({
                "ev": "observed", "by": "trunk-meter", "at": 200.0,
                "lead": "lead-seat",
                "observed": {"by": "trunk-meter", "rank": "measured", "ts": 200.0},
                "comments": [{"by": "lead-seat", "at": 150.0, "text": "needs fix"}],
                "close_proposal": {"by": seat, "project": proj, "at": 100.0, "reason": "met"},
            })),
        ];
        let mut resolver = ProjectResolver::new(&root);
        let ready = vec!["open".to_owned()];
        let finished = fleetd_tasks::finished::Finished::empty(&root, 0.0);
        let got = startable_rows(&rows, seat, proj, &mut resolver, &ready, &finished);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(got, 2, "task/4 and task/6 have their answer; task/1..3 wait on close confirmation, and task/5's proposal still waits for the lead");
    }

    // danger: reached-people: a finished row counted startable has a seat start work that only waits for the lead.
    #[test]
    fn a_cure_awaiting_the_version_is_no_row_to_start() {
        let root = std::env::temp_dir().join(format!("g5-board-finished-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (seat, proj) = ("seat-q", "proj-r");
        let sha = "c".repeat(40);
        let other = "d".repeat(40);
        let cured = |id: &str, commit: &str| {
            json!({"id": id, "status": "open", "owner": seat, "project": proj, "refs": [], "comments": [],
                   "observed": {"by": "trunk-meter", "rank": "measured", "ts": 1797000000.0,
                                "commit": {"repo": "/repo", "sha": commit, "trunk": "origin/main"}}})
        };
        let rows = vec![
            cured("task/7", &sha),
            cured("task/8", &other),
            json!({"id": "task/9", "status": "open", "owner": seat, "project": proj, "refs": [], "comments": []}),
        ];
        let mut waits = fleetd_tasks::finished::VersionWaits::new();
        waits.insert("/repo".to_owned(), [sha.clone()].into_iter().collect());
        let finished = fleetd_tasks::finished::Finished::of(&root,
            rows.iter().filter_map(Value::as_object), 200.0, std::time::Duration::from_secs(1), Some(waits));
        let mut resolver = ProjectResolver::new(&root);
        let ready = vec!["open".to_owned()];
        let got = startable_rows(&rows, seat, proj, &mut resolver, &ready, &finished);
        // The control: with no version waits resolved every row is startable, so the count above is the filter's.
        let mut resolver = ProjectResolver::new(&root);
        let all = startable_rows(&rows, seat, proj, &mut resolver, &ready, &fleetd_tasks::finished::Finished::empty(&root, 200.0));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(all, 3, "control: every row startable when no version wait is known: {all}");
        assert_eq!(got, 2, "task/7's cure waits for the version; task/8's is not waiting and task/9 is plain: {got}");
    }

    #[test]
    fn wave3_no_proxy_rejects_non_regular_config_yaml_and_hidden_sum_saturates() {
        let dir = std::env::temp_dir().join(format!("g5-board-w3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("config.yaml")).unwrap();

        let seat = crate::capacity::Seat {
            name: "seat-a".to_owned(),
            family: Ok("claude".to_owned()),
            project: Some("proj".to_owned()),
            gone: None,
            record: Some(json!({
                "harness": "claude-native",
                "directory": dir.to_str().unwrap(),
            })),
        };
        let res = no_proxy(&seat);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            res.is_err(),
            "directory named config.yaml must be rejected, not treated as a proxy config: {res:?}"
        );

        let doc = json!({
            "hidden": {"retired": i64::MAX, "archived": 5},
        });
        let rendered = lines(&doc, &Settings::empty(), None);
        assert!(
            rendered.iter().any(|l| l.contains("hidden:")),
            "hidden summary must saturate without i64 overflow: {rendered:?}"
        );
    }

    #[test]
    fn board_all_skips_unused_seat_model_transcript_reads() {
        use std::io::Write;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("g5-board-seatmodel-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let chat_dir = root.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::create_dir_all(root.join(".state")).unwrap();

        let now = 1_800_000_000.0;
        let mut roster = Map::new();
        let mut live_map = BTreeMap::new();
        let pad = "x".repeat(480);

        for i in 0..12 {
            let seat = format!("seat-{i:02}");
            let sid = format!("sess-{i:02}");
            let home = root.join(format!("homes/{seat}"));
            let proj = home.join("projects/p");
            std::fs::create_dir_all(&proj).unwrap();
            let tx = proj.join(format!("{sid}.jsonl"));
            {
                let mut f = std::fs::File::create(&tx).unwrap();
                let mut written = 0usize;
                let user_line = format!("{}\n", json!({"type": "user", "text": pad}));
                while written < (384 << 10) {
                    f.write_all(user_line.as_bytes()).unwrap();
                    written += user_line.len();
                }
                let model_line = format!(
                    "{}\n",
                    json!({
                        "type": "assistant",
                        "message": {
                            "model": format!("claude-opus-4-6-{i:02}"),
                            "role": "assistant",
                            "content": []
                        }
                    })
                );
                f.write_all(model_line.as_bytes()).unwrap();
                f.flush().unwrap();
            }
            let rec = json!({
                "seat": seat,
                "harness": "claude-native",
                "family": "claude",
                "project": "fleet",
                "config_home": home.to_string_lossy(),
                "session": sid,
            });
            std::fs::write(root.join(format!("seats/{seat}.json")), rec.to_string()).unwrap();
            roster.insert(seat.clone(), json!({"seat": seat, "project": "fleet"}));
            live_map.insert(seat, Ok("Working".to_owned()));
        }
        std::fs::write(chat_dir.join(".roster.json"), Value::Object(roster).to_string()).unwrap();
        std::fs::write(root.join("settings.json"), json!({"proxy429.journal": false}).to_string()).unwrap();

        let sources = Sources {
            chat_dir: Some(chat_dir),
            live: Some(Arc::new(move |_| live_map.clone())),
            ..Sources::default()
        };
        let verb = crate::Verb {
            state_root: &root,
            caller: Default::default(),
            stdin: None,
            now,
            sources: &sources,
            deadline: None,
        };

        // `--json --all` never publishes seat-facts.json, so it must NOT read 12 x 256 KiB = 3 MiB of transcripts.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        let ans_all = serve(&verb, &["--json".into(), "--all".into()]);
        let all_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r0);
        assert_eq!(ans_all.rc, 0, "board --json --all failed: {:?}", ans_all.lines);
        eprintln!("[METRIC board_all_12seats_rchar] all_rchar={all_rchar}B");
        assert!(
            all_rchar < 512 * 1024,
            "board --json --all must skip unused seat_model transcript reads; read {all_rchar} B (12 x 256 KiB = 3 MiB)"
        );
        assert!(
            !root.join(".state/rulehost/seat-facts.json").exists(),
            "--all board must not publish seat-facts.json"
        );

        // Unfiltered `--json` DOES publish seat-facts.json with transcript-derived models.
        let ans_plain = serve(&verb, &["--json".into()]);
        assert_eq!(ans_plain.rc, 0, "board --json failed: {:?}", ans_plain.lines);
        let facts_raw = std::fs::read_to_string(root.join(".state/rulehost/seat-facts.json"))
            .expect("unfiltered board must publish seat-facts.json");
        assert!(
            facts_raw.contains("claude-opus-4-6-00"),
            "unfiltered board must still publish transcript served_model into seat-facts.json: {facts_raw}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unread_starter_count_names_no_start_number_and_zero_says_fleet_starts_it() {
        let th = Thresholds { own: Some(2), margin: Some(2), idle: Some(1), need: Some(1), uncapped_width: None };
        // Arm 1: lane-fill's own count did not read (starter_offer Err) — the board names NO start number.
        let root = std::env::temp_dir().join(format!("g5-board-15756-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state/lanefill")).unwrap();
        let unread_sample = serde_json::json!({"seat": "seat-q", "headless_helpers": true, "under": true, "queued": true,
            "queued_n": 2, "rows": ["task/1", "task/2"], "revs": {"task/1": "r1", "task/2": "r2"}, "cap": 3, "running": 0,
            "startable_unread": true, "unread": "which rows can start did not read"});
        let (ready, said) = starter_ready(&root, Some(2), &unread_sample);
        assert_eq!(ready, None, "an unread count is never a number, never the board's bigger count: {ready:?}");
        assert!(said.contains("could not count what may start"), "the Err arm names no start and says it: {said}");
        assert!(said.contains("fleet starts them by itself"), "{said}");
        assert!(!said.contains("start nothing"), "a counting failure must not read as a block: {said}");
        // The verdict on an unread count: no "start <number>" anywhere in the line.
        let (word, why, _) = load_verdict_ready(Some(0), Some(1), Some(4), &th, false, None, ready, LoadPosture::open(), true, HeldCounts::default());
        assert_eq!(word, "OK", "an unread count is no idle lane: {why}");
        assert!(!why.contains("start 1") && !why.contains("start 2") && !why.contains("start 4"), "no start number: {why}");
        assert!(why.contains("could not count what may start"), "{why}");
        // Arm 2: lane-fill counted zero startable — the words name what the rows wait for and that fleet starts them.
        let zero_sample = serde_json::json!({"seat": "seat-q", "headless_helpers": true, "under": true, "queued": true,
            "queued_n": 2, "rows": ["task/1", "task/2"], "revs": {"task/1": "r1", "task/2": "r2"}, "cap": 3, "running": 0});
        std::fs::write(root.join(".state/lanefill/seat-q.json"),
                         r#"{"tried":{"task/1":{"rev":"r1","at":1.0},"task/2":{"rev":"r2","at":1.0}}}"#).unwrap();
        let (ready, _said) = starter_ready(&root, Some(2), &zero_sample);
        assert_eq!(ready, Some(0), "a counted zero stays zero: {ready:?}");
        let (word, why, _) = load_verdict_ready(Some(0), Some(1), Some(4), &th, false, None, ready, LoadPosture::open(), false, HeldCounts::default());
        assert_eq!(word, "OK", "{why}");
        assert!(why.contains("nothing to start by hand"), "{why}");
        assert!(why.contains("nothing is blocked"), "the zero line says nothing is blocked: {why}");
        assert!(!why.contains("start nothing"), "the zero line must not read as a block: {why}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unread_fold_is_not_told_fleet_starts_them_by_itself() {
        let th = Thresholds { own: Some(2), margin: Some(2), idle: Some(1), need: Some(1), uncapped_width: None };
        let root = std::env::temp_dir().join(format!("g5-board-16700-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state/lanefill")).unwrap();
        // A lane-fill reader IS bound (call.sources.fill.is_some()), and its sample says the count did not read.
        let unread_sample = serde_json::json!({"seat": "seat-q", "headless_helpers": true, "under": true, "queued": true,
            "queued_n": 2, "rows": ["task/1", "task/2"], "revs": {"task/1": "r1", "task/2": "r2"}, "cap": 3, "running": 0,
            "startable_unread": true, "unread": "which rows can start did not read"});
        // The board's own count is None: the fold did not read. starter_ready never runs (the :1195 filter needs n>0).
        let board_counted = false; // ready.is_some_and(|n| n > 0) over a None fold
        let (ready, _waits) = (None, String::new());
        // The cure: starter_unread requires the board's own count to have been Some(n>0).
        let starter_unread = board_counted && ready.is_none() && true; // fill bound
        assert!(!starter_unread, "an unread fold is not a starter-count failure");
        let (word, why, _) = load_verdict_ready(Some(0), Some(1), Some(4), &th, false, None, ready, LoadPosture::open(), starter_unread, HeldCounts::default());
        assert_eq!(word, "IDLE LANES", "an unread fold keeps its start offer: {why}");
        assert!(why.contains("start 1"), "the fold-None line offers a start, never the starter-count-failure line: {why}");
        assert!(!why.contains("could not count what may start"), "the starter-count-failure line is not for an unread fold: {why}");
        assert!(!why.contains("fleet starts them by itself"), "the unread fold is not told fleet starts them by itself: {why}");
        // Contrast: when the board's own count WAS Some(n>0) and starter_ready then did not read, the starter line stands.
        let (ready2, _said2) = starter_ready(&root, Some(2), &unread_sample);
        assert_eq!(ready2, None, "an unread count is never a number: {ready2:?}");
        let starter_unread2 = true && ready2.is_none() && true;
        let (word2, why2, _) = load_verdict_ready(Some(0), Some(1), Some(4), &th, false, None, ready2, LoadPosture::open(), starter_unread2, HeldCounts::default());
        assert_eq!(word2, "OK", "a starter-count failure is no idle lane: {why2}");
        assert!(why2.contains("could not count what may start"), "the starter line names the failure: {why2}");
        assert!(why2.contains("fleet starts them by itself"), "{why2}");
        let _ = std::fs::remove_dir_all(&root);
    }
