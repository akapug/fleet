use super::*;
use std::sync::mpsc;

    /// danger: money: every `fleet capacity board` call paid a fresh whole-estate read (~8 GB/hr duty_io)
    #[test]
    fn board_fresh_window_serves_the_held_board_without_a_worker() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let budget = Budget::default();
        let shape = || Shape { verb: "board", project: None, all: true, written: [None; 2] };
        let calls = Arc::new(AtomicU64::new(0));
        let compute = |calls: &Arc<AtomicU64>| {
            let calls = Arc::clone(calls);
            move |_: &dyn Fn(&str)| {
                let n = calls.fetch_add(1, Ordering::Relaxed) + 1;
                Ok(json!({"n": n}))
            }
        };
        let t0 = unix_now();
        // The first call of a shape computes.
        let first = budget.run(shape(), 8.0, 30.0, t0, None, compute(&calls));
        assert!(matches!(first, Bounded::Done(Ok(_))), "the first board computes");
        // Inside the window the held board answers and no second compute runs.
        let second = budget.run(shape(), 8.0, 30.0, t0 + 10.0, None, compute(&calls));
        match second {
            Bounded::Done(Ok(got)) => assert_eq!(got["n"], json!(1), "the held board answers inside the window"),
            _ => panic!("inside the board fresh window the held board must answer"),
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1, "a call inside the fresh window must not start a worker");
        // Past the window the shape computes again.
        let third = budget.run(shape(), 8.0, 30.0, t0 + 45.0, None, compute(&calls));
        assert!(matches!(third, Bounded::Done(Ok(_))), "past the window the shape computes");
        assert_eq!(calls.load(Ordering::Relaxed), 2, "past the window a new read runs");
        // 0 disables the window: every call computes.
        let fourth = budget.run(shape(), 8.0, 0.0, t0 + 46.0, None, compute(&calls));
        assert!(matches!(fourth, Bounded::Done(Ok(_))), "fresh_s 0 computes");
        assert_eq!(calls.load(Ordering::Relaxed), 3, "fresh_s 0 reads every call");
        // Another shape is never served this shape's board.
        let other = budget.run(
            Shape { verb: "board", project: Some("proj".to_owned()), all: false, written: [None; 2] },
            8.0,
            30.0,
            t0 + 47.0,
            None,
            compute(&calls),
        );
        assert!(matches!(other, Bounded::Done(Ok(_))), "another shape computes its own board");
        assert_eq!(calls.load(Ordering::Relaxed), 4, "a different shape is not served the held board");
    }

    /// Hold a worker on a channel until a watchdog lets it go, `hold_s` after it starts (a watchdog wait, not a sleep:
    /// the event is the release, the timeout only stands the watchdog down). Returns the compute closure and the
    /// stand-down sender.
    fn held_worker(hold: std::time::Duration) -> (impl Fn(&dyn Fn(&str)) -> Result<Value, String>, mpsc::Sender<()>) {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (wd_tx, wd_rx) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            if wd_rx.recv_timeout(hold).is_err() {
                let _ = release_tx.send(());
            }
        });
        let compute = move |_: &dyn Fn(&str)| {
            let _ = release_rx.recv();
            Ok(json!({"held": true}))
        };
        (compute, wd_tx)
    }

    #[test]
    fn a_cold_board_waits_the_maximum_and_answers_done() {
        let budget = Budget::default();
        let shape = || Shape { verb: "board", project: None, all: true, written: [None; 2] };
        let t0 = unix_now();
        // The worker is held longer than the 0.5 s budget the setting names; the cold branch lifts the wait to
        // BOARD_BUDGET_MAX_S, so the call waits the worker out and answers Done.
        let (compute, stand_down) = held_worker(std::time::Duration::from_millis(700));
        let res = budget.run(shape(), 0.5, 0.0, t0, None, compute);
        let _ = stand_down.send(());
        assert!(matches!(res, Bounded::Done(Ok(_))), "a cold board waits the maximum, not the short budget");
    }

    #[test]
    fn a_held_board_answers_stale_after_the_short_wait() {
        let budget = Budget::default();
        let shape = || Shape { verb: "board", project: None, all: true, written: [None; 2] };
        let t0 = unix_now();
        // First call computes a board so one is held.
        let first = budget.run(shape(), 25.0, 0.0, t0, None, |_: &dyn Fn(&str)| Ok(json!({"held": true})));
        assert!(matches!(first, Bounded::Done(Ok(_))), "the first call computes the held board");
        // Second call: a worker held longer than the short wait answers the held board, Stale (the keep: the held
        // wait stays short, it is not lifted to the maximum).
        let (compute, stand_down) = held_worker(std::time::Duration::from_millis(700));
        let res = budget.run(shape(), 0.5, 0.0, unix_now(), None, compute);
        let _ = stand_down.send(());
        match res {
            Bounded::Stale { got, stale } => {
                assert_eq!(got["held"], json!(true), "the held board answers");
                assert!(stale["age_s"].is_number(), "the stale board says how old it is");
            }
            _ => panic!("a held board past the short wait answers Stale"),
        }
    }

    #[test]
    fn a_cold_call_never_waits_past_its_call_deadline() {
        let budget = Budget::default();
        let shape = || Shape { verb: "board", project: None, all: true, written: [None; 2] };
        let t0 = unix_now();
        // The worker is held 700 ms; the call's deadline is 300 ms out. Even though the cold wait is lifted to the
        // maximum, the wait is capped at the deadline, so the call answers inside it (Warming: cold, worker still held).
        let deadline = Some(std::time::Instant::now() + std::time::Duration::from_millis(300));
        let (compute, stand_down) = held_worker(std::time::Duration::from_millis(700));
        let res = budget.run(shape(), 0.5, 0.0, t0, deadline, compute);
        let _ = stand_down.send(());
        match res {
            Bounded::Warming { .. } => {}
            _ => panic!("a cold call past its deadline answers Warming while the worker runs"),
        }
    }

    #[test]
    fn startable_mask_refuses_unbriefed_tier2_row_and_allows_briefed_readonly_or_tier1() {
        let dir = std::env::temp_dir().join(format!("g5-15046-board-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = Settings::load(&dir).unwrap();
        let now = 1_800_000_000.0;
        let _ = fleetd_tasks::brief::live_since(&dir, now - 10.0);
        let unbriefed = json!({
            "id": "task/9101", "kind": "task", "state": "open", "owner": "worker-q",
            "project": "project-a", "title": "Fix thing", "next": "fix it", "created": now
        });
        let briefed = json!({
            "id": "task/9102", "kind": "task", "state": "open", "owner": "worker-q",
            "project": "project-a", "title": "Fix parser crash on empty input", "next": "patch parser",
            "created": now,
            "comments": [{"by": "lead-a", "text": "wrong: crashes\ncause: rust/crates/foo/src/a.rs:12\nkeep: keep public API\ntest: fab test --crate foo\nask: if schema differs"}]
        });
        let readonly = json!({
            "id": "task/9103", "kind": "task", "state": "open", "owner": "worker-q",
            "project": "project-a", "title": "Count open rows", "next": "count rows",
            "created": now, "labels": ["read-only"],
            "comments": [{"by": "lead-a", "text": "wrong: uncounted\ncause: rust/crates/foo/src/a.rs:12\nkeep: no edits\ndone when: prints open row count\nask: if unread"}]
        });
        let rows = vec![unbriefed.clone(), briefed, readonly];
        let mut resolver = ProjectResolver::new(&dir);
        let ready = vec!["open".to_owned()];
        let finished = fleetd_tasks::finished::Finished::empty(&dir, now + 5.0);
        let qwen_mask = startable_mask(&rows, "worker-q", "project-a", Some("qwen4"), None, &mut resolver, &ready, &[], &s, now + 5.0, &finished);
        assert_eq!(qwen_mask.iter().map(|(b, _)| *b).collect::<Vec<_>>(), vec![Begin::No, Begin::Free, Begin::Free], "unbriefed row stopped on qwen4; briefed and read-only allowed");

        let mut claude_row = unbriefed;
        claude_row["owner"] = json!("lead-c");
        let claude_mask = startable_mask(&[claude_row.clone()], "lead-c", "project-a", Some("claude"), None, &mut resolver, &ready, &[], &s, now + 5.0, &finished);
        assert_eq!(claude_mask.iter().map(|(b, _)| *b).collect::<Vec<_>>(), vec![Begin::Free], "tier 1 claude row is not stopped");

        // What the offer judge holds, or dates ahead, is no row to begin on the board, in lane-fill or in the hand line.
        let row = |more: Value| {
            let mut row = claude_row.clone();
            row.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            row
        };
        let held = [
            row(json!({"standdown": {"reason": "paused", "by": "lead-a", "ts": now}})),
            row(json!({"comments": [{"by": "lead-a", "text": "HOLD: not yet"}]})),
            row(json!({"close_proposal": {"by": "other", "project": "project-a", "at": now, "reason": "met", "hold_until": 1e15}})),
            row(json!({"next": "not before 2027-03-01: merge"})),
        ];
        let mask = startable_mask(&held, "lead-c", "project-a", Some("claude"), None, &mut resolver, &ready, &[], &s, now + 5.0, &finished);
        assert_eq!(mask.iter().map(|(b, _)| *b).collect::<Vec<_>>(), vec![Begin::No; 4], "stood down, held, proposed for close and dated rows are not begun");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn init_live_estate(root: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf, String, f64) {
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(&repo).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run_git(&["init", "-q"]);
        run_git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "live"]);
        let live_sha = run_git(&["rev-parse", "HEAD"]);
        let commit_ts: f64 = run_git(&["show", "-s", "--format=%ct", &live_sha]).parse().unwrap();
        let estate = root.join("estate");
        let rel_live = estate.join("releases").join(&live_sha);
        std::fs::create_dir_all(&rel_live).unwrap();
        std::os::unix::fs::symlink(&rel_live, estate.join("live")).unwrap();
        (repo, estate, live_sha, commit_ts)
    }

    #[test]
    fn the_counted_zero_line_names_how_many_wait_for_the_version_a_date_or_a_brief() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-15941-board-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let (repo, estate, _live_sha, commit_ts) = init_live_estate(&root);
        std::fs::write(root.join("settings.json"), json!({ fleetd_seats::seathooks::ESTATE_ROOT_KEY: estate.to_string_lossy() }).to_string()).unwrap();
        // The brief gate reads the estate's live release: a row filed before it and past the grace owes a brief the
        // starter cannot read; one filed after it is inside the window and owes none.
        let now = commit_ts + 3_600.0;
        let s = Settings::load(&root).unwrap();
        let base = |id: &str, extra: Value| {
            let mut r = json!({"id": id, "kind": "task", "state": "open", "owner": "worker-a", "project": "proj-a",
                               "title": id, "next": "do it", "created": now, "refs": [], "comments": []});
            for (k, v) in extra.as_object().cloned().unwrap_or_default() { r[k] = v; }
            r
        };
        // A cure on main: a measured trunk commit the live release lacks. The estate's `live` names the repo's first
        // commit, so a LATER commit in the same repo is one the live release cannot have (rev-list <later> ^<live>
        // answers with <later>, so `version_waits` counts it as waiting on the version).
        let later = {
            let out = std::process::Command::new("git").current_dir(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "cure"]).output().unwrap();
            assert!(out.status.success(), "git commit cure: {}", String::from_utf8_lossy(&out.stderr));
            let sha = String::from_utf8_lossy(&std::process::Command::new("git").current_dir(&repo).args(["rev-parse", "HEAD"]).output().unwrap().stdout).trim().to_owned();
            assert!(fleetd_seats::record::is_release_commit(&sha), "the cure commit must read as a release commit: {sha}");
            sha
        };
        let obs = json!({"by": "admin", "rank": "measured", "ts": commit_ts + 5.0,
                         "commit": {"repo": repo.to_string_lossy(), "sha": later, "trunk": "origin/main"}});
        let rows = vec![
            // 0..2: landed — the cure is on main, and only the live version is left.
            base("task/9201", json!({"ev": "observed", "by": "admin", "observed": obs})),
            base("task/9202", json!({"ev": "observed", "by": "admin", "observed": obs})),
            base("task/9203", json!({"ev": "observed", "by": "admin", "observed": obs})),
            // 3: has a date still ahead.
            base("task/9204", json!({"waits_for": "the load run on Sunday", "due": now + 86_400.0})),
            // 4..5: no brief the starter of this family reads.
            base("task/9205", json!({})),
            base("task/9206", json!({})),
        ];
        let finished = fleetd_tasks::finished::Finished::of(&root, rows.iter().filter_map(Value::as_object), now, std::time::Duration::from_secs(10), None);
        let mut resolver = ProjectResolver::new(&root);
        let mask = startable_mask(&rows, "worker-a", "proj-a", Some("qwen4"), None, &mut resolver, &["open".to_owned()], &[], &s, now, &finished);
        let mut why = HeldCounts::default();
        for held in mask.iter().filter_map(|(_, h)| *h) {
            why.add(held);
        }
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!((why.on_main, why.date, why.no_brief), (3, 1, 2), "every held row must be counted by why it does not start: {rows:?}");
        let th = Thresholds { own: Some(0), margin: Some(0), idle: Some(1), need: Some(1), uncapped_width: None };
        // 14 places free, 6 held, none of them startable: the sentence names 3, 1 and 2 and says no free place is free.
        let (word, said, _) = load_verdict_ready(Some(0), Some(14), Some(6), &th, false, None, Some(0),
                                                 LoadPosture::open(), false, why);
        assert_eq!(word, "OK", "a counted zero is no idle lane: {said}");
        assert!(said.contains("3 landed and wait for the live version or a close"), "{said}");
        assert!(said.contains("1 have a date"), "{said}");
        assert!(said.contains("2 have no brief the starter can read"), "{said}");
        assert!(!said.contains("for a free place"), "a free place is said only when none is free: {said}");
    }

    #[test]
    // danger: reached-people: capacity board counts unanswered close proposals, live ready-to-end cures, and waiting-for-date rows as startable and wakes helpers for nothing.
    fn startable_excludes_lapsed_close_proposals_live_ready_to_end_and_waiting_date_rows() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-15459-startable-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let (repo, estate, live_sha, commit_ts) = init_live_estate(&root);
        std::fs::write(root.join("settings.json"), json!({ fleetd_seats::seathooks::ESTATE_ROOT_KEY: estate.to_string_lossy() }).to_string()).unwrap();
        std::fs::write(root.join(".state/actors.json"), json!({
            "by_name": {"worker-old": "a1", "worker-a": "a1"},
            "actors": {"a1": {"actor_id": "a1", "canonical_name": "worker-a", "aliases": ["worker-old"]}}
        }).to_string()).unwrap();

        let (now, created, repo_s) = (commit_ts + 7_200.0, commit_ts - 3_600.0, repo.to_string_lossy().into_owned());
        let seen_at = now - 60.0;
        let s = Settings::load(&root).unwrap();
        let base = |id: &str, extra: Value| {
            let mut r = json!({"id": id, "kind": "task", "state": "open", "owner": "worker-a", "project": "proj-a",
                               "title": id, "next": "do it", "created": created, "refs": [], "comments": []});
            for (k, v) in extra.as_object().cloned().unwrap_or_default() { r[k] = v; }
            r
        };
        let obs = json!({"by": "admin", "rank": "measured", "ts": commit_ts + 5.0,
                         "commit": {"repo": repo_s, "sha": live_sha, "trunk": "origin/main"}});
        let rows = vec![
            // 0: unanswered close_proposal past hold_until with non-answering READ comment.
            base("task/9001", json!({"ev": "comment", "by": "reader-a", "at": now - 100.0,
                "close_proposal": {"by": "worker-a", "project": "proj-a", "at": now - 120_000.0, "hold_until": now - 30_000.0, "reason": "met"},
                "comments": [{"by": "reader-a", "at": now - 100.0, "text": "READ deadbeef: land, no doubt."}]})),
            // 1: look_first close_proposal followed by a same-seat rename handoff.
            base("task/9002", json!({"ev": "handoff", "by": "worker-old", "at": now - 600.0,
                "close_proposal": {"by": "worker-old", "project": "proj-a", "at": now - 1_200.0, "hold_until": now + 86_400.0, "look_first": true, "reason": "met"}})),
            // 2: live cure + proved SEEN comment (ready to end via verbs/selfclose).
            base("task/9003", json!({"observed": obs,
                "comments": [{"by": "worker-a", "at": seen_at, "text": "SEEN: I ran `fleet capacity board`, it printed `0 could start now`"}]})),
            // 3: live cure + post-live "NOT SEEN because: <event>" (event-waiting end).
            base("task/9004", json!({"observed": obs,
                "comments": [{"by": "worker-a", "at": seen_at, "text": "NOT SEEN because: waits for Sunday 2 AM PT load run"}]})),
            // 4: waits_for + future due without clock_move.
            base("task/9005", json!({"waits_for": "worker-b finishes 15435 first", "due": now + 86_400.0})),
            // 5: clock_move with expired due AND future touched + recheck_s.
            base("task/9006", json!({"due": now - 3_600.0, "recheck_s": 518_400.0, "touched": now - 1_000.0,
                "clock_move": {"at": now - 1_000.0, "because": "re-read after 7-day window"}})),
            // 6: typed waits-on ref.
            base("task/9007", json!({"refs": ["waits-on:task/99"]})),
            // 7..9 (controls): NOT SEEN live cure, lead-answered proposal, plain ready open row.
            base("task/9008", json!({"observed": obs,
                "comments": [{"by": "reader-b", "at": seen_at, "text": "NOT SEEN: missing second hook file"}]})),
            base("task/9009", json!({"lead": "lead-a", "ev": "comment", "by": "lead-a", "at": now - 50.0,
                "close_proposal": {"by": "worker-a", "project": "proj-a", "at": now - 120_000.0, "hold_until": now - 30_000.0, "reason": "met"},
                "comments": [{"by": "lead-a", "at": now - 50.0, "text": "NOT YET: clause 2 missing"}]})),
            base("task/9010", json!({})),
        ];
        let finished = fleetd_tasks::finished::Finished::of(&root, rows.iter().filter_map(Value::as_object), now, std::time::Duration::from_secs(10), None);
        let mut resolver = ProjectResolver::new(&root);
        let mask = startable_mask(&rows, "worker-a", "proj-a", Some("claude"), None, &mut resolver, &["open".to_owned()], &[], &s, now, &finished);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(mask.iter().map(|(b, _)| *b != Begin::No).collect::<Vec<_>>(), vec![false, false, false, false, false, false, false, true, true, true],
            "unanswered/rename close proposals, live ready-to-end cures, waits_for/recheck-clock/waits-on rows must stay out of 'could start now'");
    }

    #[test]
    fn board_startable_and_held_date_honor_future_hour_live_and_task_waits() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-17505-board-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let s = Settings::empty();
        let ts = |str_ts: &str| fleetd_tasks::clock::parse_stamp(str_ts).unwrap();
        let before = ts("2026-12-30T13:30:00Z");
        let after_19 = ts("2026-12-30T19:01:00Z");
        let base = |id: &str, extra: Value| {
            let mut r = json!({"id": id, "kind": "task", "state": "open", "owner": "worker-a", "project": "proj-a",
                               "title": id, "next": "do it", "created": ts("2026-12-30T12:00:00Z"), "refs": [], "comments": []});
            for (k, v) in extra.as_object().cloned().unwrap_or_default() { r[k] = v; }
            r
        };
        let sha = "c".repeat(40);
        let rows = vec![
            base("task/1", json!({"after": ["at:2026-12-30T14:00:00Z"]})),
            base("task/2", json!({"next": "not before 2026-12-30T19:00Z: upgrade"})),
            base("task/3", json!({"after": [format!("live:{sha}")]})),
            base("task/4", json!({"after": ["task/99"]})),
            base("task/5", json!({"after": ["at:2026-12-30T12:00:00Z", "task/99"]})),
            base("task/6", json!({"after": [format!("live:{sha}")], "after_freed": before - 60.0})),
            base("task/7", json!({"after": ["task/99"], "after_freed": before - 60.0})),
        ];
        let fin_before = fleetd_tasks::finished::Finished::empty(&root, before);
        let mut res = ProjectResolver::new(&root);
        let mask_before = startable_mask(&rows, "worker-a", "proj-a", Some("claude"), None, &mut res, &["open".to_owned()], &[], &s, before, &fin_before);
        assert_eq!(mask_before[0], (Begin::No, Some(Held::Date)), "--after at:FUTURE must be Held::Date, not Held::Other");
        assert_eq!(mask_before[1].0, Begin::No, "same-day future ISO hour must not be startable before 19:00Z");
        assert_eq!(mask_before[2].0, Begin::No, "unfreed live:SHA must not be startable");
        assert_eq!(mask_before[3].0, Begin::No, "unfreed task/N must not be startable");
        assert_eq!(mask_before[4].0, Begin::No, "past at: beside open task/N must stay unstartable");
        assert_eq!(mask_before[5].0, Begin::Free, "freed live:SHA must be startable");
        assert_eq!(mask_before[6].0, Begin::Free, "freed task/N must be startable");

        let fin_after = fleetd_tasks::finished::Finished::empty(&root, after_19);
        let mask_after = startable_mask(&rows, "worker-a", "proj-a", Some("claude"), None, &mut res, &["open".to_owned()], &[], &s, after_19, &fin_after);
        assert_eq!(mask_after[0].0, Begin::Free, "--after at:14:00Z must be startable after its hour even before after-free tick");
        assert_eq!(mask_after[1].0, Begin::Free, "same-day ISO hour 19:00Z must be startable at 19:01Z");
        assert_eq!(mask_after[2].0, Begin::No, "unfreed live:SHA must still wait");
        assert_eq!(mask_after[3].0, Begin::No, "unfreed task/N must still wait");
        assert_eq!(mask_after[4].0, Begin::No, "past at: beside open task/N must still wait");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn board_needs_brief_skips_finished_rows_and_shows_owed_by_me_whole() {
        let root = std::env::temp_dir().join(format!("board-brief-me-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let chat_dir = root.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(root.join("seats")).unwrap();
        let (repo, estate, live_sha, _) = init_live_estate(&root);

        let now = 1_800_000_000.0;
        let _ = fleetd_tasks::brief::live_since(&root, now - 60.0);
        std::fs::write(
            root.join("settings.json"),
            json!({
                "proxy429.journal": false,
                fleetd_seats::seathooks::ESTATE_ROOT_KEY: estate.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();
        for (seat, fam) in [("worker-q", "qwen4"), ("debtor-a", "claude"), ("other-lead", "claude")] {
            std::fs::write(root.join(format!("seats/{seat}.json")),
                json!({"seat": seat, "harness": "claude-native", "family": fam, "project": "fleet"}).to_string()).unwrap();
        }
        std::fs::write(chat_dir.join(".roster.json"), json!({"worker-q": {"seat": "worker-q", "project": "fleet"}}).to_string()).unwrap();

        let mut rows = Vec::new();
        let mut makers = BTreeMap::new();
        for i in 0..14 {
            let id = format!("task/200{i:02}");
            makers.insert(id.clone(), "debtor-a".to_owned());
            rows.push(json!({"id": id, "kind": "task", "state": "open", "owner": "worker-q", "project": "fleet", "title": "Fix", "next": "fix", "created": now - 600.0 - (i as f64) * 10.0}));
        }
        for i in 0..15 {
            let id = format!("task/100{i:02}");
            makers.insert(id.clone(), "other-lead".to_owned());
            rows.push(json!({"id": id, "kind": "task", "state": "open", "owner": "worker-q", "project": "fleet", "title": "Fix", "next": "fix", "created": now - 5000.0 - (i as f64) * 10.0}));
        }
        makers.insert("task/30001".to_owned(), "debtor-a".to_owned());
        rows.push(json!({"id": "task/30001", "kind": "task", "state": "open", "owner": "worker-q", "project": "fleet", "title": "Done", "next": "fix", "created": now - 9000.0,
            "ev": "close_proposal", "by": "worker-q", "at": now - 10.0,
            "close_proposal": {"by": "worker-q", "project": "fleet", "at": now - 10.0, "reason": "met", "hold_until": 1e15}}));
        makers.insert("task/30002".to_owned(), "debtor-a".to_owned());
        rows.push(json!({"id": "task/30002", "kind": "task", "state": "open", "owner": "worker-q", "project": "fleet", "title": "Live cure", "next": "fix", "created": now - 9000.0,
            "observed": {"by": "trunk-meter", "rank": "measured", "ts": now - 20.0,
                         "commit": {"repo": repo.to_string_lossy(), "sha": live_sha, "trunk": "origin/main"}}}));
        makers.insert("task/30003".to_owned(), "other-lead".to_owned());
        rows.push(json!({"id": "task/30003", "kind": "task", "state": "open", "owner": "worker-q", "project": "fleet", "lead": "other-lead", "title": "Reopen", "next": "fix", "created": now - 9000.0,
            "ev": "comment", "by": "other-lead", "at": now - 5.0, "comments": [{"by": "other-lead", "at": now - 5.0, "text": "needs fix"}],
            "close_proposal": {"by": "worker-q", "project": "fleet", "at": now - 10.0, "reason": "met", "hold_until": 1e15}}));

        let (rows_arc, makers_arc) = (Arc::new(rows), Arc::new(makers));
        let sources = Sources {
            chat_dir: Some(chat_dir),
            live: Some(Arc::new(|ns: &[String]| ns.iter().map(|n| (n.clone(), Ok("Working".to_owned()))).collect())),
            tasks: Some(Arc::new(move |_| Ok((*rows_arc).clone()))),
            makers: Some(Arc::new(move |ids: &[String]| ids.iter().filter_map(|id| makers_arc.get(id).map(|m| (id.clone(), m.clone()))).collect())),
            ..Sources::default()
        };
        let budget = Budget::default();
        let anon = serve_held(&crate::Verb { state_root: &root, caller: Default::default(), stdin: None, now: now + 5.0, sources: &sources, deadline: None },
            &["--all".into()], None, None, Some(&budget));
        let anon_text = anon.lines.join("\n");
        assert!(
            !anon_text.contains("task/30001")
                && !anon_text.contains("task/30002")
                && anon_text.contains("task/30003")
                && anon_text.contains("+18 more needing a brief")
        );
        let me = serve_held(&crate::Verb { state_root: &root, caller: crate::Caller { seat: Some("debtor-a".into()), ..Default::default() }, stdin: None, now: now + 6.0, sources: &sources, deadline: None },
            &["--all".into()], None, None, Some(&budget));
        let mine_text = me.lines.join("\n");
        assert!((0..14).all(|i| mine_text.contains(&format!("task/200{i:02} -> worker-q"))));
        assert!(!mine_text.contains("task/30002"));
        assert!(mine_text.contains("+4 more needing a brief (owed by others)"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn board_needs_brief_leaves_out_a_row_younger_than_ten_minutes() {
        let root = std::env::temp_dir().join(format!("board-brief-age-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let chat_dir = root.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(root.join("seats")).unwrap();
        let (_repo, estate, _live_sha, _) = init_live_estate(&root);
        let now = 1_800_000_000.0;
        let _ = fleetd_tasks::brief::live_since(&root, now - 60.0);
        std::fs::write(root.join("settings.json"),
            json!({fleetd_seats::seathooks::ESTATE_ROOT_KEY: estate.to_string_lossy()}).to_string()).unwrap();
        std::fs::write(root.join("seats/worker-q.json"),
            json!({"seat": "worker-q", "harness": "claude-native", "family": "qwen4", "project": "fleet"}).to_string()).unwrap();
        std::fs::write(chat_dir.join(".roster.json"), json!({"worker-q": {"seat": "worker-q", "project": "fleet"}}).to_string()).unwrap();

        let rows = vec![
            // 5 minutes old: not yet named.
            json!({"id": "task/5001", "kind": "task", "state": "open", "owner": "worker-q", "project": "fleet", "title": "Fix", "next": "fix", "created": now - 300.0}),
            // 11 minutes old: named.
            json!({"id": "task/5002", "kind": "task", "state": "open", "owner": "worker-q", "project": "fleet", "title": "Fix", "next": "fix", "created": now - 660.0}),
        ];
        let makers: BTreeMap<String, String> = BTreeMap::new();
        let (rows_arc, makers_arc) = (Arc::new(rows), Arc::new(makers));
        let sources = Sources {
            chat_dir: Some(chat_dir),
            live: Some(Arc::new(|ns: &[String]| ns.iter().map(|n| (n.clone(), Ok("Working".to_owned()))).collect())),
            tasks: Some(Arc::new(move |_| Ok((*rows_arc).clone()))),
            makers: Some(Arc::new(move |ids: &[String]| ids.iter().filter_map(|id| makers_arc.get(id).map(|m| (id.clone(), m.clone()))).collect())),
            ..Sources::default()
        };
        let budget = Budget::default();
        let anon = serve_held(&crate::Verb { state_root: &root, caller: Default::default(), stdin: None, now: now + 5.0, sources: &sources, deadline: None },
            &["--all".into()], None, None, Some(&budget));
        let anon_text = anon.lines.join("\n");
        assert!(!anon_text.contains("task/5001"), "a row of 5 minutes is not named: {anon_text}");
        assert!(anon_text.contains("task/5002"), "a row of 11 minutes is named: {anon_text}");
        let _ = std::fs::remove_dir_all(&root);
    }
