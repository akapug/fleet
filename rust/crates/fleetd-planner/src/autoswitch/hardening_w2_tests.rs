use super::*;

    #[test]
    fn tail_rows_rejects_non_regular_file() {
        let res = Pass::tail_rows(Path::new("/dev/null"), 1024, "needle", None);
        assert!(res.is_err(), "tail_rows must refuse non-regular file /dev/null");
    }

    /// A last row longer than the tail is still the newest row: it is read whole, never dropped.
    #[test]
    fn tail_rows_reads_a_last_row_longer_than_the_tail() {
        let dir = std::env::temp_dir().join(format!("g5-autoswitch-tail-long-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let body = "x".repeat(2 << 20);
        let head = json!({"type": "user", "text": "hello"});
        let row = json!({"type": "assistant", "isApiErrorMessage": true, "message": {"content": body}});
        let text = format!("{head}\n{row}\n");
        std::fs::write(&path, &text).unwrap();
        let got = Pass::tail_rows(&path, 1 << 20, "\"isApiErrorMessage\"", None);
        let _ = std::fs::remove_dir_all(&dir);
        let (rows, cursor, problem) = got.unwrap();
        assert_eq!(rows.len(), 1, "the last row past the 1 MiB tail must be read whole, not dropped");
        assert_eq!(rows[0]["message"]["content"].as_str().map(str::len), Some(2 << 20));
        assert_eq!(cursor["offset"].as_u64(), Some(text.len() as u64));
        assert!(problem.is_none(), "nothing was skipped: {problem:?}");
    }

    /// A row still being written, longer than the tail: nothing is returned yet, the cursor stays at its start, and
    /// once it is complete the next pass reads it whole.
    #[test]
    fn tail_rows_resumes_a_long_row_after_it_completes() {
        let dir = std::env::temp_dir().join(format!("g5-autoswitch-tail-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let head = format!("{}\n", json!({"type": "user", "text": "hello"}));
        let row = json!({"type": "assistant", "isApiErrorMessage": true, "message": {"content": "y".repeat(2 << 20)}}).to_string();
        std::fs::write(&path, format!("{head}{row}")).unwrap();
        let (rows, cursor, _) = Pass::tail_rows(&path, 1 << 20, "\"isApiErrorMessage\"", None).unwrap();
        assert!(rows.is_empty(), "an unterminated row is not read yet");
        assert_eq!(cursor["offset"].as_u64(), Some(head.len() as u64), "the cursor stays at the row's start, not the file's end");
        std::fs::write(&path, format!("{head}{row}\n")).unwrap();
        let got = Pass::tail_rows(&path, 1 << 20, "\"isApiErrorMessage\"", Some(&cursor));
        let _ = std::fs::remove_dir_all(&dir);
        let (rows, cursor, _) = got.unwrap();
        assert_eq!(rows.len(), 1, "the completed row must be read whole on the next pass");
        assert_eq!(rows[0]["message"]["content"].as_str().map(str::len), Some(2 << 20));
        assert_eq!(cursor["offset"].as_u64(), Some((head.len() + row.len() + 1) as u64));
    }

    /// A cursor a few MiB behind still reaches a refusal at the file's end in ONE pass: the read runs on to EOF.
    #[test]
    fn tail_rows_catches_up_from_a_cursor_behind_to_a_refusal_at_the_end() {
        let dir = std::env::temp_dir().join(format!("g5-autoswitch-tail-catchup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let filler = format!("{}\n", json!({"type": "user", "text": "f".repeat(1000)}));
        let mut text = String::new();
        while text.len() < 5 << 20 {
            text.push_str(&filler);
        }
        let at = text.len() as u64; // a line boundary about 5 MiB in
        while text.len() < 10 << 20 {
            text.push_str(&filler);
        }
        let refusal = json!({"type": "assistant", "isApiErrorMessage": true, "message": {"content": "weekly limit"}});
        text.push_str(&format!("{refusal}\n"));
        std::fs::write(&path, &text).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let cursor = json!({"dev": meta.dev(), "ino": meta.ino(), "offset": at});
        let got = Pass::tail_rows(&path, 1 << 20, "\"isApiErrorMessage\"", Some(&cursor));
        let _ = std::fs::remove_dir_all(&dir);
        let got = got.unwrap();
        assert_eq!(got.0.len(), 1, "the refusal at the end is found in one pass, not 1 MiB at a time");
        assert_eq!(got.1["offset"].as_u64(), Some(text.len() as u64));
    }

    /// One row past the line bound is skipped, not blinding: the refusal behind it is found, and the next pass reads
    /// nothing behind the cursor again.
    #[test]
    fn tail_rows_reads_behind_a_line_past_the_line_bound() {
        let dir = std::env::temp_dir().join(format!("g5-autoswitch-tail-beyond-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let huge = format!("{}\n", json!({"type": "user", "text": "z".repeat(fleetd_infra::lines::LINE_MAX_BYTES + (1 << 20))}));
        let refusal = format!("{}\n", json!({"type": "assistant", "isApiErrorMessage": true, "message": {"content": "weekly limit"}}));
        std::fs::write(&path, format!("{huge}{refusal}")).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let cursor = json!({"dev": meta.dev(), "ino": meta.ino(), "offset": 0});
        let got = Pass::tail_rows(&path, 1 << 20, "\"isApiErrorMessage\"", Some(&cursor));
        assert!(got.is_ok(), "one huge row must not blind the session: {got:?}");
        let got = got.unwrap();
        assert_eq!(got.0.len(), 1, "the refusal behind the huge row is found");
        let next = Pass::tail_rows(&path, 1 << 20, "\"isApiErrorMessage\"", Some(&got.1)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(next.0.is_empty(), "the next pass reads nothing behind the cursor again");
    }

    /// A last row past the line bound is skipped and named, never an endless error: the cursor moves past it, and the
    /// next pass is clean.
    #[test]
    fn tail_rows_skips_a_last_line_past_the_line_bound() {
        let dir = std::env::temp_dir().join(format!("g5-autoswitch-tail-skip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let huge = format!("{}\n", json!({"type": "user", "text": "z".repeat(fleetd_infra::lines::LINE_MAX_BYTES + (1 << 20))}));
        std::fs::write(&path, &huge).unwrap();
        let got = Pass::tail_rows(&path, 1 << 20, "\"isApiErrorMessage\"", None);
        assert!(got.is_ok(), "one huge row must not blind the session: {got:?}");
        let (rows, cursor, problem) = got.unwrap();
        assert!(rows.is_empty());
        assert_eq!(cursor["offset"].as_u64(), Some(huge.len() as u64), "the cursor moves past the skipped row");
        let problem = problem.expect("the skipped row is named once");
        assert!(
            problem.contains("ledger line bound") && problem.contains(&fleetd_infra::lines::LINE_MAX_BYTES.to_string()),
            "the problem names the bound: {problem}"
        );
        let next = Pass::tail_rows(&path, 1 << 20, "\"isApiErrorMessage\"", Some(&cursor)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(next.0.is_empty());
        assert!(next.2.is_none(), "the next pass does not repeat the problem: {:?}", next.2);
    }

    /// The front binds duty 2's doors; one that binds none answers so and runs no pass (no stand-in that refuses each effect).
    #[test]
    fn serve_with_no_doors_bound_refuses_and_runs_nothing() {
        let dir = std::env::temp_dir().join(format!("g5-autoswitch-unbound-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sources = crate::board::Sources::default();
        let caller = crate::Caller { principal: "fleetd".into(), seat: None, name: Some("test".into()), capabilities: Vec::new() };
        let verb = Verb { state_root: &dir, caller, stdin: None, now: 1_700_000_000.0, sources: &sources, deadline: None };
        let ans = serve(&verb, &["--dry-run".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(ans.rc, 1, "{ans:?}");
        assert!(ans.notes.iter().chain(&ans.lines).any(|l| l.contains("seat doors are not bound to this front")), "{ans:?}");
    }

    #[test]
    fn serve_does_not_panic_on_huge_budget_and_reports_held_lock() {
        assert_eq!(safe_secs(1e30, 3600.0, 25.0), Duration::from_secs(3600));
        let dir = std::env::temp_dir().join(format!(
            "g5-w2-autoswitch-serve-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = json!({
            "autoswitch.agy_enabled": false,
            "accounts.fleet_home_path": ""
        });
        std::fs::write(dir.join(crate::settings::OVERRIDES), cfg.to_string()).unwrap();

        // The served verb waits for its worker; the lock returns it before it reads account state.
        let state = dir.join(".state");
        std::fs::create_dir(&state).unwrap();
        let lock = state.join("autoswitch.lock.lock");
        let held = LockGuard::try_exclusive(&lock).unwrap();
        let sources = crate::board::Sources { autoswitch: Some(Arc::new(NoDoors)), ..crate::board::Sources::default() };
        let caller = crate::Caller {
            principal: "fleetd".into(),
            seat: None,
            name: Some("test".into()),
            capabilities: Vec::new(),
        };
        let verb = Verb {
            state_root: &dir,
            caller,
            stdin: None,
            now: 1_700_000_000.0,
            sources: &sources,
            deadline: None,
        };
        let ans = serve(&verb, &[]);
        assert_eq!(ans.rc, 0);
        assert!(ans.lines.iter().any(|line| line.contains("another pass holds the lock")));
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TOOTH: the question stood from 22 s to 54 s after the move and one look fell in it 9 s in, the next as it ended.
    /// Looks come at most a quarter of the time since the move apart, never under a quarter of the setting nor over it.
    #[test]
    fn the_first_looks_after_a_move_come_closer_together() {
        let (mut at, mut looks) = (0.0, Vec::new());
        while at < 300.0 {
            at += follow_wait(at, 20.0);
            looks.push(at);
        }
        assert!(looks.iter().filter(|t| (22.0..54.0).contains(*t)).count() >= 4, "{looks:?}");
        assert!(looks.len() < 25, "{looks:?}");
        assert_eq!((follow_wait(0.0, 20.0), follow_wait(80.0, 20.0), follow_wait(f64::MAX, 20.0)), (5.0, 20.0, 20.0));
    }

    #[test]
    fn follow_questions_exits_without_sleeping_when_no_recent_move_happened() {
        let dir = std::env::temp_dir().join(format!("g5-follow-nomove-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("_global");
        let home_a = dir.join("homes/a");
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::create_dir_all(&home_a).unwrap();
        let alias = dir.join("fleet-home");
        std::os::unix::fs::symlink(&home_a, &alias).unwrap();
        let status = std::process::Command::new("touch").args(["-h", "-d", "@1000000000"]).arg(&alias).status().unwrap();
        assert!(status.success());
        std::fs::write(
            root.join(crate::settings::OVERRIDES),
            serde_json::to_string(&json!({
                "accounts.fleet_home_path": alias.display().to_string(),
            })).unwrap(),
        ).unwrap();
        let mut kicker = Kicker::new();
        kicker.follow_s = 60.0;
        kicker.follow_every_s = 30.0;
        let kicker = Arc::new(kicker);
        let (done_tx, done_rx) = mpsc::channel();
        let (k2, r2) = (Arc::clone(&kicker), root.clone());
        let handle = std::thread::spawn(move || {
            k2.follow_questions(&r2, &NoDoors, 0, None);
            let _ = done_tx.send(());
        });
        let finished = done_rx.recv_timeout(Duration::from_millis(500)).is_ok();
        kicker.stop();
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(finished, "follow_questions must exit immediately without sleeping when no move happened in the follow window");
    }

    #[test]
    fn the_question_look_and_a_pass_hold_one_lock() {
        let dir = std::env::temp_dir().join(format!("g5-autoswitch-one-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("_global");
        let home = dir.join("homes/a");
        let alias = dir.join("fleet-home");
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::os::unix::fs::symlink(&home, &alias).unwrap();
        std::fs::write(root.join(crate::settings::OVERRIDES), json!({"accounts.fleet_home_path": alias.display().to_string()}).to_string()).unwrap();
        let s = Settings::load(&root).unwrap();
        let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
        let held = LockGuard::try_exclusive(&root.join(".state").join("autoswitch.lock.lock")).unwrap();
        let moved = look_loaded(&root, s, &NoDoors, now, 3600.0);
        let log = std::fs::read_to_string(root.join(".state").join(LOG_FILE)).unwrap_or_default();
        let stray = root.join(".state").join(".lock").exists();
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(moved, "a move this fresh is still looked at");
        assert!(log.contains("another pass holds the lock"), "the look ran beside the pass instead of holding off: {log:?}");
        assert!(!stray, "the look locked .state/.lock, a file no pass holds");
    }
