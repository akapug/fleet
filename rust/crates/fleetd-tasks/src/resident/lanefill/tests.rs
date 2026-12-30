//! The lane-fill ledger, pass, tip, comment-wake and room-cleanness tests, moved with the code they read.

#![cfg(test)]

use super::*;

#[cfg(all(test, target_os = "linux"))]
mod ledger_cache_tests {
    use super::*;

    /// danger: reached-people: the hub's plan-lead-tick stalled when ran_on re-read every settled ledger doc uncached (tens of MB and seconds of JSON parsing per tick).
    #[test]
    fn the_ledger_answers_rows_written_and_a_row_written_after_the_read() {
        let root = std::env::temp_dir().join(format!("g5-lanefill-doccache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ledger = Ledger::under(&root);
        let seats = ["seat-a", "seat-b", "seat-c", "seat-d"];
        let mut tried = Map::new();
        for k in 0..8usize {
            tried.insert(format!("task/{k}"), json!({"at": 1_798_000_000.0 + k as f64, "rev": format!("rev-{k:04}")}));
        }
        let mut doc = Map::new();
        doc.insert("tried".into(), Value::Object(tried));
        for seat in seats {
            ledger.try_write(seat, &doc).unwrap();
        }

        // A row written before the read answers for every seat; a row never written answers none.
        for seat in seats {
            assert!(ledger.ran_on(seat, "task/3").is_some());
            assert!(ledger.ran_on(seat, "task/99").is_none());
        }

        // A row written after the read answers at once.
        doc.insert("started".into(), json!({"row": "task/999", "at": 1_798_001_000.0, "handle": "h1", "rev": "r1"}));
        ledger.try_write("seat-a", &doc).unwrap();
        assert_eq!(ledger.ran_on("seat-a", "task/999"), Some(f64::INFINITY));
        assert!(ledger.ran_on("seat-b", "task/999").is_none(), "a row written for one seat answers only that seat");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: stuck: a single `lane-fill-nudge` pass previously called `active_helpers`, `helpers`, and
    /// `lane_state` separately inside `refill`, `lane_left`, and `fire` without sharing results across the
    /// tick, multiplying helper-dir scans and git spawns by 3-5x per call.
    #[test]
    fn nudge_pass_shares_helpers_grants_and_lane_tips_across_refill_lane_left_and_fire() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let root = std::env::temp_dir().join(format!("g5-lanefill-passshare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("chat")).unwrap();
        let now = crate::clock::now();
        std::fs::write(
            root.join("chat/.claims.json"),
            json!({
                "worktree:/tmp/repo/.git:seat-lane-101": {
                    "holder": "seat-a",
                    "repo": "/tmp/repo/.git",
                    "task": "task/101",
                    "exp_wall": now + 3600.0,
                    "ts": crate::clock::iso(now - 60.0),
                }
            })
            .to_string(),
        )
        .unwrap();
        let ledger = Ledger::under(&root);
        let mut ldoc = Map::new();
        ldoc.insert("filled_at".into(), json!(now));
        ldoc.insert("told".into(), json!({"at": now - 10_000.0, "running": 0}));
        ledger.try_write("seat-a", &ldoc).unwrap();

        let active_calls = Arc::new(AtomicUsize::new(0));
        let helpers_calls = Arc::new(AtomicUsize::new(0));
        let tip_calls = Arc::new(AtomicUsize::new(0));
        let launch_calls = Arc::new(AtomicUsize::new(0));
        let (ac, hc, tc, lc) = (
            Arc::clone(&active_calls),
            Arc::clone(&helpers_calls),
            Arc::clone(&tip_calls),
            Arc::clone(&launch_calls),
        );
        let nudge = Nudge {
            ledger,
            waker: None,
            tell: Arc::new(|_, _, _| Ok(())),
            lead: Arc::new(|_| Ok(None)),
            launch: Some(Arc::new(move |_, _, _| {
                lc.fetch_add(1, Ordering::SeqCst);
                Err(NO_LANE.to_owned())
            })),
            alive: Some(Arc::new(|_| false)),
            hold: Some(Arc::new(|_, _| Ok(None))),
            worked: Some(Arc::new(|_, _, _| Ok(false))),
            brought: Some(Arc::new(|_, _, _| Ok(Some(false)))),
            helpers: Some(Arc::new(move |_| {
                hc.fetch_add(1, Ordering::SeqCst);
                Ok(BTreeSet::new())
            })),
            active_helpers: Some(Arc::new(move |_| {
                ac.fetch_add(1, Ordering::SeqCst);
                Ok(BTreeMap::new())
            })),
            lane_state: Some(Arc::new(move |_, _| {
                tc.fetch_add(1, Ordering::SeqCst);
                Ok(Some(LaneTip {
                    sha: "a".repeat(40),
                    on_main: false,
                    ahead: 1,
                    own_commit: true,
                    commit_ts: Some(now - 60.0),
                }))
            })),
            passed_over: None,
        };
        let mut state = LaneFillState::default();
        state.apply(
            now,
            &json!({
                "seat": "seat-a",
                "cap": 4,
                "running": 0,
                "alive": 0,
                "free": 4,
                "queued": true,
                "under": true,
                "rows": ["task/101", "task/102"],
                "startable": ["task/101", "task/102"],
                "revs": {"task/101": "r1", "task/102": "r2"},
                "headless_helpers": true,
                "headless_per_look": 4,
                "headless_fail_stop": 3,
                "answer_s": 60.0,
                "why": null,
            }),
        );

        let _pass = PassScope::enter();
        assert_eq!(nudge.refill(&state, now, 60.0, 300.0), Ok(()));
        assert_eq!(nudge.lane_left(&state, now, 300.0), Ok(()));
        let (keys, _) = nudge.due(&state, now, 60.0);
        assert!(!keys.is_empty(), "expected fire() key to be due");
        assert_eq!(nudge.fire(&keys, &state, now, 60.0, 3), Ok(()));
        drop(_pass);
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(launch_calls.load(Ordering::SeqCst), 2, "both refill and fire must exercise start()");
        assert_eq!(active_calls.load(Ordering::SeqCst), 1, "active_helpers must run once across refill+fire");
        assert_eq!(helpers_calls.load(Ordering::SeqCst), 1, "helpers must run once across refill+lane_left+fire");
        assert_eq!(tip_calls.load(Ordering::SeqCst), 1, "lane_state must run once across refill+lane_left+fire");
    }

    /// danger: reached-people: the hub's lane-spawn tick stalled when AGY child heads were re-read uncached (~5.6 MB/tick).
    #[test]
    fn the_agy_census_answers_the_children_it_names_and_a_rewritten_head_answers_the_new_row() {
        let root = std::env::temp_dir().join(format!("g5-lanefill-agyhead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let brain = root.join(".gemini/antigravity-cli/brain");
        let parent_id = "11111111-1111-1111-1111-111111111111";
        let parent_dir = brain.join(parent_id);
        let parent_tx = parent_dir.join(".system_generated/logs/transcript.jsonl");
        std::fs::create_dir_all(parent_tx.parent().unwrap()).unwrap();
        std::fs::create_dir_all(parent_dir.join(".system_generated/subagents")).unwrap();
        std::fs::create_dir_all(root.join(".state")).unwrap();

        let mut parent_lines = String::new();
        let pad = "p".repeat(100 * 1024);
        let mut child0_base = String::new();
        for i in 0..8usize {
            let cid = format!("22222222-2222-2222-2222-{i:012}");
            let envelope = json!({"conversationId": cid});
            let spawn = json!({
                "type": "GENERIC",
                "content": format!("Created the following subagent:\n{envelope}")
            });
            parent_lines.push_str(&format!("{spawn}\n"));
            let child_tx = brain.join(&cid).join(".system_generated/logs/transcript.jsonl");
            std::fs::create_dir_all(child_tx.parent().unwrap()).unwrap();
            let brief = json!({
                "type": "USER_INPUT",
                "content": format!("Work on task/{} {pad}", 30000 + i),
            });
            let active = json!({"type": "TOOL_CALL", "content": "working"});
            let body = format!("{brief}\n{active}\n");
            if i == 0 {
                child0_base = body.clone();
            }
            std::fs::write(&child_tx, &body).unwrap();
        }
        std::fs::write(&parent_tx, &parent_lines).unwrap();
        let now = crate::clock::now();
        std::fs::write(
            root.join(".state/stopguard-slots-seat-agy.json"),
            json!({"v": 1, "seat": "seat-agy", "at": now, "subagents": {"transcript_path": parent_tx}}).to_string(),
        )
        .unwrap();

        let cold = crate::lane_census::living_in_app_helper_rows(&root, "seat-agy", now + 10.0, None).unwrap();
        assert_eq!(cold.len(), 8);
        for _ in 0..3 {
            let warm = crate::lane_census::living_in_app_helper_rows(&root, "seat-agy", now + 10.0, None).unwrap();
            assert_eq!(warm.len(), 8, "an unmoved estate answers the same rows");
        }

        // Appending a new line to an active child does not lose the row.
        let cid0 = "22222222-2222-2222-2222-000000000000";
        let child0 = brain.join(cid0).join(".system_generated/logs/transcript.jsonl");
        let appended = format!("{child0_base}{}\n", json!({"type": "TOOL_CALL", "content": "step 2"}));
        std::fs::write(&child0, &appended).unwrap();
        let after_append = crate::lane_census::living_in_app_helper_rows(&root, "seat-agy", now + 10.0, None).unwrap();
        assert!(after_append.contains("task/30000"));

        // Rewriting byte 0 with a new brief answers the new row and not the old.
        let brief_new = json!({"type": "USER_INPUT", "content": "Work on task/39999"});
        let active = json!({"type": "TOOL_CALL", "content": "working"});
        std::fs::write(&child0, format!("{brief_new}\n{active}\n")).unwrap();
        let after_rewrite = crate::lane_census::living_in_app_helper_rows(&root, "seat-agy", now + 10.0, None).unwrap();
        assert!(after_rewrite.contains("task/39999"), "a rewritten head must answer the new row: {after_rewrite:?}");
        assert!(!after_rewrite.contains("task/30000"));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: stuck: plan-lead-tick and lane-fill-nudge call active_helper_owners_for_seat_with_census across
    /// every seat; without sharing HeadlessSnapshot and spawnreserve::takes inside a PassScope, each seat re-walks
    /// headless panes twice and spawnreserve once (62 pane walks per plan-lead-tick).
    #[cfg(target_os = "linux")]
    #[test]
    fn pass_scope_shares_headless_snapshot_and_spawn_takes_across_seats() {
        let root = std::env::temp_dir().join(format!("g5lf-pass-headless-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join("fleetd-front");
        let panes = state.join("panes");
        let hooks = root.join(".state/hooks");
        let takes_path = fleetd_infra::spawnreserve::path(&hooks);
        std::fs::create_dir_all(&panes).unwrap();
        std::fs::create_dir_all(takes_path.parent().unwrap()).unwrap();
        std::fs::write(
            root.join("settings.json"),
            json!({"seats.headless_state_root": state.to_string_lossy()}).to_string(),
        )
        .unwrap();

        let self_pid = i64::from(std::process::id());
        let self_start = fleetd_infra::proc::process_starttime(std::process::id()).unwrap();
        for i in 0..20usize {
            let log = panes.join(format!("pane_live_{i:02}.log"));
            std::fs::write(&log, b"").unwrap();
            std::fs::write(
                panes.join(format!("pane_live_{i:02}.json")),
                json!({
                    "handle": format!("pane_live_{i:02}"),
                    "title": format!("seat-{i:02} helper task/{}", 50000 + i),
                    "cwd": root.join(format!("room-{i:02}")).to_string_lossy(),
                    "pid": self_pid,
                    "start": self_start,
                    "log": log.to_string_lossy(),
                })
                .to_string(),
            )
            .unwrap();
        }
        let now = crate::clock::now();
        let mut takes_map = Map::new();
        for i in 0..10usize {
            takes_map.insert(
                format!("tok_{i:02}"),
                json!({
                    "at": now,
                    "session": Value::Null,
                    "seat": format!("seat-{i:02}"),
                    "root": Value::Null,
                    "rows": [format!("task/{}", 60000 + i)],
                    "kind": "lane-fill",
                }),
            );
        }
        std::fs::write(
            &takes_path,
            json!({"version": fleetd_infra::spawnreserve::VERSION, "takes": takes_map}).to_string(),
        )
        .unwrap();

        PASS_HEADLESS_READS.with(|c| c.set(0));
        PASS_SPAWN_TAKES_READS.with(|c| c.set(0));
        // Control outside PassScope: each call walks headless panes and reads spawnreserve takes.
        for seat in ["seat-00", "seat-01"] {
            let uncached = active_helper_owners_for_seat_with_census(&root, &state, seat, now, None, None).unwrap();
            assert!(uncached.contains_key("task/50000"));
            assert!(uncached.contains_key("task/60000"));
        }
        assert_eq!(
            PASS_HEADLESS_READS.with(|c| c.get()),
            2,
            "without PassScope, 2 seats must execute 2 headless snapshot walks"
        );
        assert_eq!(
            PASS_SPAWN_TAKES_READS.with(|c| c.get()),
            2,
            "without PassScope, 2 seats must execute 2 spawnreserve reads"
        );

        PASS_HEADLESS_READS.with(|c| c.set(0));
        PASS_SPAWN_TAKES_READS.with(|c| c.set(0));
        {
            let _scope = PassScope::enter();
            for i in 0..20usize {
                let seat = format!("seat-{i:02}");
                let got = active_helper_owners_for_seat_with_census(&root, &state, &seat, now, None, None).unwrap();
                assert!(got.contains_key(&format!("task/{}", 50000 + i)), "missing own helper row for {seat}: {got:?}");
                assert!(got.contains_key(&format!("task/{}", 60000 + (i % 10))), "missing spawnreserve row for {seat}: {got:?}");
            }
            assert_eq!(
                PASS_HEADLESS_READS.with(|c| c.get()),
                1,
                "20 seats inside one PassScope must walk headless panes once, not per seat"
            );
            assert_eq!(
                PASS_SPAWN_TAKES_READS.with(|c| c.get()),
                1,
                "20 seats inside one PassScope must read spawnreserve takes once, not per seat"
            );
            // Invalidation after a launch must re-read freshly added panes immediately.
            let log_new = panes.join("pane_live_new.log");
            std::fs::write(&log_new, b"").unwrap();
            std::fs::write(
                panes.join("pane_live_new.json"),
                json!({
                    "handle": "pane_live_new",
                    "title": "seat-00 helper task/59999",
                    "cwd": root.join("room-new").to_string_lossy(),
                    "pid": self_pid,
                    "start": self_start,
                    "log": log_new.to_string_lossy(),
                })
                .to_string(),
            )
            .unwrap();
            invalidate_pass_seat("seat-00");
            let after = active_helper_owners_for_seat_with_census(&root, &state, "seat-00", now, None, None).unwrap();
            assert!(after.contains_key("task/59999"), "invalidate_pass_seat must refresh headless snapshot: {after:?}");
            assert_eq!(
                PASS_HEADLESS_READS.with(|c| c.get()),
                2,
                "invalidate_pass_seat must trigger exactly 1 headless snapshot refresh walk"
            );
            assert_eq!(
                PASS_SPAWN_TAKES_READS.with(|c| c.get()),
                2,
                "invalidate_pass_seat must trigger exactly 1 spawnreserve refresh read"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: stuck: `standing_lanes_with_owners` called both `active_helpers` and `helpers`, running
    /// `living_in_app_helper_rows` / `claude_census` twice per Claude seat on every `lane-fill-nudge` tick.
    #[test]
    fn standing_lanes_reuses_seat_living_helper_rows_inside_pass_scope() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-lanefill-inapp-share-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join("fleetd-front");
        let sub_dir = root.join("proj/sess-1/subagents");
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::create_dir_all(root.join("chat")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(root.join("chat/.claims.json"), "{}").unwrap();
        let tx = root.join("proj/sess-1.jsonl");
        std::fs::write(&tx, b"").unwrap();
        let now = crate::clock::now();
        std::fs::write(
            root.join(".state/stopguard-slots-seat-c.json"),
            json!({
                "v": 1,
                "seat": "seat-c",
                "at": now,
                "subagents": {"session_id": "sess-1", "transcript_path": tx.to_string_lossy()}
            })
            .to_string(),
        )
        .unwrap();

        let census_calls = Arc::new(AtomicUsize::new(0));
        let cc = Arc::clone(&census_calls);
        let claude_census: Arc<fleetd_seats::helperdoor::SubagentCensus> = Arc::new(Arc::new(move |_dir: &Path| {
            cc.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }));
        let (r1, s1, c1) = (root.clone(), state.clone(), Arc::clone(&claude_census));
        let helpers: Helpers = Arc::new(move |seat: &str| {
            seat_living_helper_rows(&r1, &s1, seat, now, Some(c1.as_ref()))
        });
        let (r2, s2, c2) = (root.clone(), state.clone(), Arc::clone(&claude_census));
        let active_helpers: HelperOwners = Arc::new(move |seat: &str| {
            active_helper_owners_for_seat_with_census(&r2, &s2, seat, now, None, Some(c2.as_ref()))
        });

        let ledger = Ledger::under(&root);
        let _pass = PassScope::enter();
        let _ = ledger
            .standing_lanes_with_owners("seat-c", None, Some(&helpers), Some(&active_helpers), None)
            .unwrap();
        assert_eq!(
            census_calls.load(Ordering::SeqCst),
            1,
            "active_helpers + helpers inside one PassScope must call claude_census only once"
        );
        invalidate_pass_seat("seat-c");
        let _ = ledger
            .standing_lanes_with_owners("seat-c", None, Some(&helpers), Some(&active_helpers), None)
            .unwrap();
        assert_eq!(
            census_calls.load(Ordering::SeqCst),
            2,
            "invalidate_pass_seat must clear cached in-app helper rows"
        );
        drop(_pass);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod lane_tip_git_tests {
    // danger: stuck: every held lane is asked on every pass, and a program per question starved the machine of starts.
    #[test]
    fn a_lane_that_has_not_moved_starts_no_git() {
        let dir = std::env::temp_dir().join(format!("g5lf-kept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |at: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(at).args(["-c", "user.email=t@t", "-c", "user.name=t"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&dir, &["init", "-b", "main"]);
        git(&dir, &["commit", "--allow-empty", "-m", "one"]);
        git(&dir, &["checkout", "-b", "lane/kept"]);
        git(&dir, &["commit", "--allow-empty", "-m", "two"]);
        // goal/12: the live checkout's shape — `extensions.worktreeConfig`, a linked sparse worktree, packed
        // refs and a config fat with `branch.*` keys — must still answer from the repository's files.
        git(&dir, &["checkout", "main"]);
        git(&dir, &["config", "extensions.worktreeConfig", "true"]);
        let mut bulk = String::new();
        for i in 0..400 {
            bulk.push_str(&format!("[branch \"lane/bulk-{i}\"]\n\tfabLeaseHolder = seat-x\n\tfabLeaseId = {i:08x}\n"));
        }
        let cfg = dir.join(".git/config");
        std::fs::write(&cfg, std::fs::read_to_string(&cfg).unwrap() + &bulk).unwrap();
        let wt = dir.join("room-wt");
        git(&dir, &["worktree", "add", "-b", "lane/room", wt.to_str().unwrap(), "main"]);
        git(&wt, &["config", "--worktree", "core.sparseCheckout", "true"]);
        git(&dir, &["pack-refs", "--all"]);
        git(&dir, &["checkout", "lane/kept"]);

        let repo = format!("{}/.git", dir.display());
        let first = super::lane_tip(&repo, "kept", None).unwrap().unwrap();
        let before = crate::git::thread_git_execs();
        let again = super::lane_tip(&repo, "kept", None).unwrap().unwrap();
        assert_eq!(crate::git::thread_git_execs() - before, 0, "a second look at an unmoved lane started git");
        assert_eq!(format!("{first:?}"), format!("{again:?}"));
        assert!(!again.on_main && again.ahead == 1 && again.commit_ts.is_some(), "{again:?}");

        let wt_repo = format!("{}/.git", wt.display());
        super::lane_tip(&wt_repo, "room", None).unwrap();
        let before = crate::git::thread_git_execs();
        super::lane_tip(&wt_repo, "room", None).unwrap();
        assert_eq!(crate::git::thread_git_execs() - before, 0, "a linked worktree's unmoved lane spawned git");

        git(&dir, &["commit", "--allow-empty", "-m", "three"]);
        assert_eq!(super::lane_tip(&repo, "kept", None).unwrap().unwrap().ahead, 2, "a moved ref is read again");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod comment_wakes_look_tests {
    use serde_json::json;

    // danger: reached-people: a resting starter that ignores an owner's or lead's comment never picks the work up, so the owner's word goes unanswered and the row stalls.
    #[test]
    fn a_new_comment_by_owner_lead_or_row_owner_wakes_a_resting_starter() {
        let dir = std::env::temp_dir().join(format!("g5lf-wake-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo-alpha");
        std::fs::create_dir_all(&repo).unwrap();
        let p = repo.to_string_lossy().to_string();
        std::fs::write(dir.join("settings.json"), json!({"chat.owner_names": ["Boss"]}).to_string()).unwrap();
        std::fs::write(dir.join("registry.json"), json!({"version": 1, "projects": {"alpha": {"name": "alpha", "path": p}}}).to_string()).unwrap();
        std::fs::write(dir.join("registry-authored.json"), json!({"projects": {"alpha": {"path": p, "team": {"v": 1, "members": [{"seat": "alpha-lead", "family": "claude", "role": "lead"}], "shares": {"claude": 100}}}}}).to_string()).unwrap();
        // (by, at, must wake): owner, project lead and the row's own owner wake; a third agent, `fleetd`, or a
        // comment written before the rest does not.
        for (by, at, wakes) in [("Boss", 1500.0, true), ("alpha-lead", 1500.0, true), ("seat-a", 1500.0, true),
                                ("random-peer", 1500.0, false), ("fleetd", 1500.0, false), ("Boss", 500.0, false)] {
            let row = json!({"id": "task/9999", "owner": "seat-a", "project": "alpha", "comments": [{"by": by, "at": at, "text": "note"}]});
            assert_eq!(super::comment_wakes_look(&dir, &dir, row.as_object().unwrap(), 1000.0), wakes, "{by} at {at}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod room_kept_tests {
    // danger: lost-data: a room with unsaved work is taken for clean
    #[test]
    fn a_kept_clean_answer_never_hides_work_from_a_hand_over() {
        let dir = std::env::temp_dir().join(format!("g5lf-room-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&dir).args(["-c", "user.email=t@t", "-c", "user.name=t"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-b", "main"]);
        git(&["commit", "--allow-empty", "-m", "one"]);
        assert!(super::room_is_clean(&dir).unwrap());
        // goal/12: the periodic standing-lane reads get the kept answer — no git while the stat key stands.
        let before = crate::git::thread_git_execs();
        assert!(super::room_is_clean(&dir).unwrap());
        assert_eq!(crate::git::thread_git_execs() - before, 0, "an unmoved room started git again");
        assert_eq!(fleetd_seats::duty::room_changed_at_kept(&dir).unwrap(), None);
        // A new file moves neither the index nor HEAD.
        std::fs::write(dir.join("new"), "unsaved").unwrap();
        assert!(fleetd_seats::duty::room_changed_at_kept(&dir).unwrap().is_some(), "the next helper was given a room with work as a clean one");
        assert!(!fleetd_infra::roomstatus::fresh(|| super::room_is_clean(&dir)).unwrap(), "asked at a hand-over, the kept answer was used");
        std::fs::remove_file(dir.join("new")).unwrap();
        assert!(fleetd_infra::roomstatus::fresh(|| super::room_is_clean(&dir)).unwrap());
        std::fs::write(dir.join("staged"), "unsaved").unwrap();
        git(&["add", "staged"]);
        let before = crate::git::thread_git_execs();
        assert!(!super::room_is_clean(&dir).unwrap(), "the index moved and the kept answer stood");
        assert_eq!(crate::git::thread_git_execs() - before, 1, "the moved index was not asked again");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
