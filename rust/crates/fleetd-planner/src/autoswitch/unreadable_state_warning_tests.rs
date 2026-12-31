use super::*;

    /// A seams fake capturing every `say` row so the teeth can count posts.
    #[derive(Default)]
    struct Spy {
        rows: Mutex<Vec<String>>,
    }
    impl Seams for Spy {
        fn say(&self, _room: &str, text: &str, _dm: Option<&str>, _key: Option<&str>) -> Result<(), String> {
            self.rows.lock().unwrap_or_else(|e| e.into_inner()).push(text.to_owned());
            Ok(())
        }
    }

    fn fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("g5-unreadable-warn-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let state_path = dir.join(".state").join(STATE_FILE);
        let marker = dir.join(".state").join(format!("{STATE_FILE}.unreadable-warned"));
        (dir, state_path, marker)
    }

    fn pass_at<'a>(dir: &Path, spy: &'a Spy, dry: bool) -> Pass<'a> {
        Pass::new(dir, Settings::empty(), spy, 1_700_000_000.0, dry)
    }

    #[test]
    fn unreadable_state_posts_once_per_stretch_and_rearms_on_a_good_read() {
        let (dir, state_path, marker) = fixture("latch");
        let spy = Spy::default();
        std::fs::write(&state_path, "{corrupt-autoswitch").unwrap();

        // Three unreadable passes: one row, posted on the first only; the latch marker is written once.
        for stretch in 0..3 {
            let pass = pass_at(&dir, &spy, false);
            let mut lines = Vec::new();
            pass.warn_unreadable_state(&mut lines);
            assert_eq!(spy.rows.lock().unwrap().len(), 1, "pass {stretch} of the unreadable stretch must not post again");
            assert!(marker.exists(), "the latch marker must be written outside the unreadable state file");
        }
        let row = spy.rows.lock().unwrap()[0].clone();
        assert!(row.contains("does not read"), "the row must say the state file does not read: {row}");
        assert!(row.contains("headroom and login pages are suppressed"), "the row must name what is suppressed: {row}");
        assert!(row.contains(&state_path.display().to_string()), "the row must name the state file path: {row}");

        // One good read re-arms: the marker is cleared and nothing posts.
        std::fs::write(&state_path, "{}").unwrap();
        let pass = pass_at(&dir, &spy, false);
        assert!(pass.state_readable, "a valid state file must read");
        let mut lines = Vec::new();
        pass.warn_unreadable_state(&mut lines);
        assert!(!marker.exists(), "a good read must clear the latch marker");
        assert_eq!(spy.rows.lock().unwrap().len(), 1, "a good read posts nothing");

        // Corrupt again: the warning fires once more.
        std::fs::write(&state_path, "{corrupt-autoswitch").unwrap();
        let pass = pass_at(&dir, &spy, false);
        assert!(!pass.state_readable, "a corrupt state file must not read");
        let mut lines = Vec::new();
        pass.warn_unreadable_state(&mut lines);
        assert_eq!(spy.rows.lock().unwrap().len(), 2, "a new unreadable stretch after a good read must post again");
        assert!(marker.exists(), "the latch must be written again for the new stretch");
        assert!(lines.iter().any(|l| l.contains("state unreadable warning: posted")), "the pass lines must carry the post: {lines:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dry_run_posts_nothing_and_writes_no_marker() {
        let (dir, state_path, marker) = fixture("dry");
        let spy = Spy::default();
        std::fs::write(&state_path, "{corrupt-autoswitch").unwrap();

        let pass = pass_at(&dir, &spy, true);
        assert!(!pass.state_readable);
        let mut lines = Vec::new();
        pass.warn_unreadable_state(&mut lines);
        assert!(spy.rows.lock().unwrap().is_empty(), "a dry run must post no row");
        assert!(!marker.exists(), "a dry run must write no marker");
        assert!(lines.is_empty(), "a dry run must say nothing: {lines:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn part13ac_autoswitch_last_word_and_walled_agents_cache_cuts_repeat_and_append_rchar() {
        use std::io::Write as _;
        use std::time::SystemTime;

        let dir = std::env::temp_dir().join(format!("g5-autoswitch-p13ac-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let proj = dir.join("home").join("projects").join("proj-a");
        std::fs::create_dir_all(&proj).unwrap();
        let session = "sess-p13ac";
        let transcript = proj.join(format!("{session}.jsonl"));

        // Build a ~9 MiB transcript (> 8 MiB resume_tail_bytes and > 1 MiB refusal_tail_bytes)
        // with an early walled agent notification inside the 8 MiB tail and a latest assistant refusal.
        let mut buf = String::with_capacity(9_600_000);
        let pad = "p".repeat(16_000);
        for i in 0..120 {
            let line = json!({"type": "user", "timestamp": "2026-12-20T05:00:00Z", "message": {"role": "user", "content": format!("early-{i}-{pad}")}}).to_string();
            buf.push_str(&line);
            buf.push('\n');
        }
        // Inside the 8 MiB tail (at ~2 MiB offset, ~7.5 MiB from EOF): a failed subagent task notification.
        let notif1 = json!({
            "type": "queue-operation",
            "timestamp": "2026-12-20T05:50:00Z",
            "content": "<task-notification><task-id>agent-1</task-id><status>failed</status><summary>Agent \"worker-a\" failed: You've hit your weekly limit</summary></task-notification>"
        }).to_string();
        buf.push_str(&notif1);
        buf.push('\n');
        for i in 0..450 {
            let line = json!({"type": "assistant", "timestamp": "2026-12-20T05:55:00Z", "message": {"role": "assistant", "content": format!("mid-{i}-{pad}")}}).to_string();
            buf.push_str(&line);
            buf.push('\n');
        }
        let ref1 = json!({
            "type": "assistant",
            "uuid": "ref-1",
            "isApiErrorMessage": true,
            "error": "rate_limit",
            "timestamp": "2026-12-20T05:58:00Z",
            "message": {"role": "assistant", "content": "You've hit your weekly limit"}
        }).to_string();
        buf.push_str(&ref1);
        buf.push('\n');
        std::fs::write(&transcript, &buf).unwrap();
        assert!(buf.len() > 8_500_000, "fixture must exceed 8 MiB resume_tail_bytes: {}", buf.len());
        let old_t = SystemTime::now() - std::time::Duration::from_secs(10);
        std::fs::File::options().write(true).open(&transcript).unwrap().set_modified(old_t).unwrap();

        let now = fleetd_infra::time::UtcTimestamp::parse_iso_utc("2026-12-20T06:00:00Z").unwrap().as_unix_f64();
        let spy = Spy::default();
        let pass = Pass::new(&dir, Settings::empty(), &spy, now, false);
        let paths = vec![transcript.clone()];

        // Cold read populates caches and returns exact answers.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        let cold_walled = pass.walled_at(&dir.join("home"), session);
        let cold_agents = pass.walled_agents(&paths);
        let cold_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r0);
        assert_eq!(cold_walled.as_ref().map(|(id, _)| id.as_str()), Some("ref-1"));
        assert_eq!(cold_agents, vec![("agent-1".to_owned(), Some("worker-a".to_owned()))]);
        assert!(cold_rchar >= 8_000_000, "cold pass must read ~9 MiB tail, got {cold_rchar}");

        // 5 warm repeats (unchanged settled file) must hit stat cache (< 256 KiB total vs ~45 MiB uncached).
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        for _ in 0..5 {
            assert_eq!(pass.walled_at(&dir.join("home"), session), cold_walled);
            assert!(!pass.went_on(&dir.join("home"), session));
            assert_eq!(pass.walled_agents(&paths), cold_agents);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r1);
        assert!(
            warm_rchar < 256 * 1024,
            "5 warm repeats of walled_at + went_on + walled_agents must read < 256 KiB, got {warm_rchar} B"
        );

        // Append a small 4 KiB delta with a second failed subagent and a new non-error assistant reply:
        // incremental append read must stay < 256 KiB (not re-read 9 MiB) and reflect both updates!
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&transcript).unwrap();
            let notif2 = json!({
                "type": "queue-operation",
                "timestamp": "2026-12-20T05:59:00Z",
                "content": "<task-notification><task-id>agent-2</task-id><status>failed</status><summary>Agent \"worker-b\" failed: You've hit your weekly limit</summary></task-notification>"
            }).to_string();
            let ok2 = json!({
                "type": "assistant",
                "uuid": "ok-2",
                "timestamp": "2026-12-20T05:59:30Z",
                "message": {"role": "assistant", "content": "continuing work"}
            }).to_string();
            writeln!(f, "{notif2}").unwrap();
            writeln!(f, "{ok2}").unwrap();
        }
        let r2 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        assert!(pass.went_on(&dir.join("home"), session), "new assistant reply must mark went_on=true");
        assert_eq!(pass.walled_at(&dir.join("home"), session), None, "new assistant reply must clear walled_at");
        let after_append_agents = pass.walled_agents(&paths);
        let append_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r2);
        assert_eq!(
            after_append_agents,
            vec![
                ("agent-1".to_owned(), Some("worker-a".to_owned())),
                ("agent-2".to_owned(), Some("worker-b".to_owned())),
            ]
        );
        assert!(
            append_rchar < 256 * 1024,
            "small append to 9 MiB transcript must read < 256 KiB incrementally, got {append_rchar} B"
        );

        // Truncate/rewrite invalidates cache cleanly.
        let ref2 = json!({
            "type": "assistant",
            "uuid": "ref-2",
            "isApiErrorMessage": true,
            "error": "rate_limit",
            "timestamp": "2026-12-20T05:59:50Z",
            "message": {"role": "assistant", "content": "You've hit your weekly limit"}
        }).to_string();
        std::fs::write(&transcript, format!("{ref2}\n")).unwrap();
        assert_eq!(pass.walled_at(&dir.join("home"), session).as_ref().map(|(id, _)| id.as_str()), Some("ref-2"));
        assert!(pass.walled_agents(&paths).is_empty(), "truncated file must drop old notifications");

        // Symlinked transcript fails closed.
        let link = proj.join("sess-link.jsonl");
        std::os::unix::fs::symlink(&transcript, &link).unwrap();
        assert_eq!(pass.walled_at(&dir.join("home"), "sess-link"), None);
        assert!(pass.walled_agents(&[link]).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn slice38_autoswitch_pass_shares_census_records_and_retains_off_home_refusal_cursors() {
        use std::io::Write as _;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let base = std::env::temp_dir().join(format!("g5-as-s38-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("_global");
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let (home_a, home_b, home_c) = (base.join("a"), base.join("b"), base.join("c"));
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        for (h, em) in [(&home_a, "a@example.invalid"), (&home_b, "b@example.invalid")] {
            std::fs::create_dir_all(h.join("projects/p")).unwrap();
            std::fs::write(h.join(".claude.json"), json!({"oauthAccount":{"emailAddress":em}}).to_string()).unwrap();
            std::fs::write(h.join(".credentials.json"), json!({"claudeAiOauth":{"accessToken":"t","expiresAt":(now+3600.0)*1e3}}).to_string()).unwrap();
        }
        std::fs::create_dir_all(&home_c).unwrap();
        std::os::unix::fs::symlink(home_b.join("projects"), home_c.join("projects")).unwrap();
        let alias = base.join("fleet-home");
        std::os::unix::fs::symlink(&home_a, &alias).unwrap();
        let (ra, rb) = (std::fs::canonicalize(&home_a).unwrap(), std::fs::canonicalize(&home_b).unwrap());
        std::fs::write(root.join(".state/autoswitch.json"), json!({"fleet_target": ra.display().to_string()}).to_string()).unwrap();
        std::fs::write(root.join("settings.json"), json!({"accounts.fleet_home_path": alias.display().to_string(), "planner.usage_record": base.join("u.json").display().to_string(), "autoswitch.agy_seats": []}).to_string()).unwrap();
        std::fs::write(base.join("u.json"), json!({"accounts":{"a@example.invalid":{"percent":20.0,"session_percent":10.0,"at":now},"b@example.invalid":{"percent":25.0,"session_percent":10.0,"at":now}}}).to_string()).unwrap();

        let tx_b = home_b.join("projects/p/sess-off.jsonl");
        let pad = "q".repeat(8_000);
        let big: String = (0..260).map(|i| format!("{}\n", json!({"type":"user","timestamp":"2026-12-20T05:00:00Z","message":{"role":"user","content":format!("{i}-{pad}")}}))).collect();
        std::fs::write(&tx_b, &big).unwrap();

        struct S { cn: AtomicUsize, rn: AtomicUsize, p: Vec<Proc>, r: Vec<(String, Value)>, a: Vec<HostAccount> }
        impl Seams for S {
            fn host_accounts(&self) -> Result<Vec<HostAccount>, String> { Ok(self.a.clone()) }
            fn census(&self) -> Result<Vec<Proc>, String> { self.cn.fetch_add(1, Ordering::SeqCst); Ok(self.p.clone()) }
            fn census_with_gap(&self) -> Result<(Vec<Proc>, Option<String>), String> { self.cn.fetch_add(1, Ordering::SeqCst); Ok((self.p.clone(), None)) }
            fn records(&self) -> Result<Vec<(String, Value)>, String> { self.rn.fetch_add(1, Ordering::SeqCst); Ok(self.r.clone()) }
            fn pane(&self, _: &str) -> Result<Option<DialogPane>, String> { Ok(None) }
            fn held(&self, _: &str) -> Result<Option<String>, String> { Ok(None) }
        }
        let seams = S {
            cn: AtomicUsize::new(0), rn: AtomicUsize::new(0),
            p: vec![
                Proc { claude: true, child: false, headless: false, seat: Some("seat-a".into()), home: Some(ra.display().to_string()), session: Some("s-on".into()) },
                Proc { claude: true, child: false, headless: false, seat: Some("seat-b".into()), home: Some(rb.display().to_string()), session: Some("sess-off".into()) },
            ],
            r: vec![
                ("seat-a".into(), json!({"harness":"claude-native","config_home":alias.display().to_string()})),
                ("seat-b".into(), json!({"harness":"claude-native","config_home":rb.display().to_string()})),
            ],
            a: vec![HostAccount { id: "a".into(), email: "a@example.invalid".into(), home: ra.display().to_string(), ..HostAccount::default() }],
        };

        let mut pass = Pass::new(&root, Settings::load(&root).unwrap(), &seams, now, false);
        let _ = pass.claude(None, None);
        pass.flush(&mut Vec::new());
        assert_eq!(seams.cn.load(Ordering::SeqCst), 1, "steady-state pass must walk census once");
        assert_eq!(seams.rn.load(Ordering::SeqCst), 1, "steady-state pass must read records once");

        let later = now + 1200.0;
        let mut p2 = Pass::new(&root, Settings::load(&root).unwrap(), &seams, later, false);
        let _ = p2.session_refusals(&ra, &BTreeMap::new(), later - 600.0, &mut Vec::new());
        writeln!(std::fs::OpenOptions::new().append(true).open(&tx_b).unwrap(), "{}", json!({"type":"assistant","timestamp":"2026-12-20T05:10:00Z","message":{"role":"assistant","content":"ok"}})).unwrap();
        let off = BTreeMap::from([("sess-off".into(), Some("seat-b".into()))]);
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        let _ = p2.session_refusals(&home_c, &off, later - 600.0, &mut Vec::new());
        let dr = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        assert!(dr < 64 * 1024, "rotated off-home symlinked read must resume cursor (< 64 KiB), got {dr} B");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// danger: stuck: uncached read_doc_with re-reads autoswitch.json on every planner-resident and capacity-board round
    #[test]
    fn lane_cuts_with_caches_settled_autoswitch_state() {
        let _clock = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
        let root = std::env::temp_dir().join(format!("g5-asw-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let settings = Settings::load(&root).unwrap();
        let path = state_path(&root, &settings);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body = json!({
            pace::TRIM_KEY: {"seat-a": {"lanes": 2, "until": 2_000_000_000.0}},
            "dialog_stuck": {"seat-a": {"why": "ok"}},
            "pad": "a".repeat(32 * 1024),
        });
        std::fs::write(&path, body.to_string()).unwrap();

        assert_eq!(lane_cuts_with(&root, &settings, 1_900_000_000.0).unwrap().get("seat-a").map(|v| v.0), Some(2));
        assert!(dialog_debt(&root).unwrap().contains_key("seat-a"));
        let before = fleetd_infra::proc::thread_read_bytes().unwrap();
        for _ in 0..20 {
            assert_eq!(lane_cuts_with(&root, &settings, 1_900_000_000.0).unwrap().get("seat-a").map(|v| v.0), Some(2));
        }
        let read_b = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(before);
        assert!(read_b < 4096, "20 warm lane_cuts_with calls on settled 32 KiB autoswitch.json must hit filecache (< 4 KiB), read {read_b} B");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: stuck: Pass::set marking unchanged keys dirty rewrites autoswitch.json and wakes planner-resident
    #[test]
    fn pass_set_unchanged_value_does_not_dirty_or_rewrite_state_file() {
        use std::os::unix::fs::MetadataExt;
        struct EmptySeams;
        impl Seams for EmptySeams {
            fn host_accounts(&self) -> Result<Vec<HostAccount>, String> { Ok(Vec::new()) }
            fn census(&self) -> Result<Vec<Proc>, String> { Ok(Vec::new()) }
            fn records(&self) -> Result<Vec<(String, Value)>, String> { Ok(Vec::new()) }
            fn pane(&self, _: &str) -> Result<Option<DialogPane>, String> { Ok(None) }
            fn held(&self, _: &str) -> Result<Option<String>, String> { Ok(None) }
        }
        let dir = std::env::temp_dir().join(format!("g5-asw-nodirty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = Settings::load(&dir).unwrap();
        let state_file = state_path(&dir, &cfg);
        std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
        std::fs::write(&state_file, json!({"target": "acct-a"}).to_string()).unwrap();
        let ino_before = std::fs::metadata(&state_file).unwrap().ino();

        let mut pass = Pass::new(&dir, cfg, &EmptySeams, 1_750_000_000.0, false);
        pass.set("target", json!("acct-a"));
        let mut lines = Vec::new();
        pass.flush(&mut lines);
        assert_eq!(std::fs::metadata(&state_file).unwrap().ino(), ino_before, "unchanged Pass::set must not rewrite autoswitch.json");

        pass.set("target", json!("acct-b"));
        pass.flush(&mut lines);
        let after: Value = serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert_eq!(after["target"], json!("acct-b"), "changed Pass::set must persist new value");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_packed_transcript_and_subagent_are_read_by_autoswitch() {
        let root = std::env::temp_dir().join(format!("g5-asw-packed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let subs = root.join("projects/-w/sess-1/subagents");
        std::fs::create_dir_all(&subs).unwrap();
        let parent_packed = root.join("projects/-w/sess-1.jsonl.zst");
        let sub_packed = subs.join("agent-h1.jsonl.zst");
        let parent_plain = format!(
            "{}\n{}\n",
            json!({"type": "user", "timestamp": "2026-12-20T10:00:00Z", "message": {"role": "user", "content": "<task-notification><task-id>h1</task-id><status>failed</status><summary>You've hit your 5-hour limit · resets 5pm (UTC)</summary></task-notification>"}}),
            json!({"type": "assistant", "isApiErrorMessage": true, "timestamp": "2026-12-20T10:00:05Z", "message": {"content": [{"type": "text", "text": "You've hit your 5-hour limit"}]}})
        );
        let sub_plain = format!("{}\n", json!({"type": "assistant", "timestamp": "2026-12-20T10:05:00Z", "isApiErrorMessage": false, "message": {"role": "assistant", "content": [{"type": "text", "text": "back online"}]}}));
        std::fs::write(&parent_packed, fleetd_infra::transcript::stored_frame(parent_plain.as_bytes())).unwrap();
        std::fs::write(&sub_packed, fleetd_infra::transcript::stored_frame(sub_plain.as_bytes())).unwrap();

        let files = Pass::session_files(&root, "sess-1", true);
        assert!(files.contains(&parent_packed) && files.contains(&sub_packed), "missed packed: {files:?}");
        let (rows, cursor, _) = Pass::tail_rows(&parent_packed, 65_536, "\"isApiErrorMessage\"", None).unwrap();
        assert_eq!((rows.len(), cursor["offset"].as_u64()), (1, Some(parent_plain.len() as u64)));
        assert!(Pass::tail_rows(&parent_packed, 65_536, "\"isApiErrorMessage\"", Some(&cursor)).unwrap().0.is_empty());

        let words = vec!["5-hour limit".to_owned()];
        let notifs = cached_walled_notifs(&parent_packed, 65_536, &words).unwrap();
        assert_eq!(notifs.len(), 1);
        assert!(notifs[0].walled && notifs[0].id == "h1");

        let now = fleetd_infra::time::UtcTimestamp::parse_iso_utc("2026-12-20T10:10:00Z").unwrap().as_unix_f64();
        let s = Settings::empty();
        assert!(helpers::ended(&s, now, std::slice::from_ref(&parent_packed), &|_, _| false).is_empty());
        std::fs::remove_file(&sub_packed).unwrap();
        let ended = helpers::ended(&s, now, std::slice::from_ref(&parent_packed), &|_, _| false);
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].id, "h1");

        std::fs::write(&parent_packed, b"not-zstd").unwrap();
        assert!(Pass::tail_rows(&parent_packed, 65_536, "\"isApiErrorMessage\"", None).is_err());
        assert!(cached_walled_notifs(&parent_packed, 65_536, &words).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: stuck: dry-run session_refusals re-reads the entire unread transcript delta since the last 5-minute flush on every call
    #[test]
    fn dry_run_session_refusals_caches_appended_delta_without_rereading() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("g5-asw-refcache-{}-{}", std::process::id(), fleetd_infra::time::unix_now_ns().unwrap_or(0)));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("_global");
        let home = dir.join("home");
        let proj = home.join("projects/-w");
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::create_dir_all(&proj).unwrap();
        let tx = proj.join("sess-dry.jsonl");
        let pad = "p".repeat(8000);
        let mut buf = String::with_capacity(2_200_000);
        for i in 0..250 {
            buf.push_str(&json!({"type":"user","timestamp":"2026-12-20T05:00:00Z","message":{"role":"user","content":format!("{i}-{pad}")}}).to_string());
            buf.push('\n');
        }
        buf.push_str(&json!({"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","uuid":"ref-1","timestamp":"2026-12-20T05:50:00Z","message":{"role":"assistant","content":"You've hit your weekly limit"}}).to_string());
        buf.push('\n');
        std::fs::write(&tx, &buf).unwrap();
        let meta = std::fs::metadata(&tx).unwrap();
        let key = std::fs::canonicalize(&tx).unwrap().display().to_string();
        let now = fleetd_infra::time::UtcTimestamp::parse_iso_utc("2026-12-20T06:00:00Z").unwrap().as_unix_f64();
        let state = json!({"refusal_transcript_offsets": {key: {"dev": meta.dev(), "ino": meta.ino(), "offset": 0, "at": now - 60.0}}});
        std::fs::write(root.join(".state/autoswitch.json"), state.to_string()).unwrap();

        let s = Settings::load(&root).unwrap();
        let sessions = BTreeMap::from([("sess-dry".to_owned(), Some("seat-a".to_owned()))]);
        let mut p1 = Pass::new(&root, s.clone(), &NoDoors, now, true);
        let got1 = p1.session_refusals(&home, &sessions, now - 3600.0, &mut Vec::new());
        assert_eq!(got1.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["ref-1"]);

        // Append a tiny delta (new refusal) while autoswitch.json still holds offset=0.
        let mut f = std::fs::OpenOptions::new().append(true).open(&tx).unwrap();
        writeln!(f, "{}", json!({"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","uuid":"ref-2","timestamp":"2026-12-20T05:55:00Z","message":{"role":"assistant","content":"You've hit your weekly limit"}})).unwrap();
        drop(f);

        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..3 {
            let mut pd = Pass::new(&root, s.clone(), &NoDoors, now, true);
            let got = pd.session_refusals(&home, &sessions, now - 3600.0, &mut Vec::new());
            assert_eq!(got.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["ref-1", "ref-2"]);
        }
        let delta = fleetd_infra::proc::thread_read_delta(mark).expect("rchar");
        assert!(delta < 64 * 1024, "3 dry-run session_refusals must reuse in-memory refusal cursor (< 64 KiB), read {delta} B");

        // Truncation/rewrite must fail closed and drop old cached refusals.
        std::fs::write(&tx, format!("{}\n", json!({"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","uuid":"ref-3","timestamp":"2026-12-20T05:58:00Z","message":{"role":"assistant","content":"You've hit your weekly limit"}}))).unwrap();
        let mut pt = Pass::new(&root, s, &NoDoors, now, true);
        let got_trunc = pt.session_refusals(&home, &sessions, now - 3600.0, &mut Vec::new());
        assert_eq!(got_trunc.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["ref-3"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: autoswitch-pass streams every active main transcript twice per pass (session_refusals then helpers::tell cached_walled_notifs)
    #[test]
    fn session_refusals_fuses_walled_notifs_delta_in_single_pass() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("g5-asw-fuse-{}-{}", std::process::id(), fleetd_infra::time::unix_now_ns().unwrap_or(0)));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("_global");
        let home = dir.join("home");
        let proj = home.join("projects/-w");
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::create_dir_all(&proj).unwrap();
        let tx = proj.join("sess-fuse.jsonl");
        let seed = json!({"type":"user","timestamp":"2026-12-20T05:00:00Z","message":{"role":"user","content":"start"}}).to_string();
        std::fs::write(&tx, format!("{seed}\n")).unwrap();

        let now = fleetd_infra::time::UtcTimestamp::parse_iso_utc("2026-12-20T06:00:00Z").unwrap().as_unix_f64();
        let s = Settings::load(&root).unwrap();
        let resume_max = s.number("autoswitch.resume_tail_bytes").unwrap_or(8_388_608.0) as u64;
        let helper_words: Vec<String> = helpers::HELPER_REFUSAL_WORDS.iter().map(|s| (*s).to_owned()).collect();
        let sessions = BTreeMap::from([("sess-fuse".to_owned(), Some("seat-a".to_owned()))]);

        // Pass 1 (warm both refusal cursor and walled_notifs cache at seed EOF).
        let mut p1 = Pass::new(&root, s.clone(), &NoDoors, now, false);
        assert!(p1.session_refusals(&home, &sessions, now - 3600.0, &mut Vec::new()).is_empty());
        assert!(cached_walled_notifs(&tx, resume_max, &helper_words).unwrap().is_empty());
        p1.flush(&mut Vec::new());

        // Append ~1.5 MiB + a failed-on-limit task-notification + a refusal.
        let pad = "d".repeat(8000);
        let mut f = std::fs::OpenOptions::new().append(true).open(&tx).unwrap();
        for i in 0..180 {
            writeln!(f, "{}", json!({"type":"user","timestamp":"2026-12-20T05:40:00Z","message":{"role":"user","content":format!("{i}-{pad}")}})).unwrap();
        }
        writeln!(f, "{}", json!({"type":"user","timestamp":"2026-12-20T05:50:00Z","message":{"role":"user","content":"<task-notification><task-id>h-fuse</task-id><status>failed</status><summary>You've hit your weekly limit</summary></task-notification>"}})).unwrap();
        writeln!(f, "{}", json!({"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","uuid":"ref-fuse","timestamp":"2026-12-20T05:51:00Z","message":{"role":"assistant","content":"You've hit your weekly limit"}})).unwrap();
        drop(f);

        // Pass 2: session_refusals streams the 1.5 MiB delta ONCE and must fuse walled_notifs update.
        let mut p2 = Pass::new(&root, s, &NoDoors, now, false);
        let refs = p2.session_refusals(&home, &sessions, now - 3600.0, &mut Vec::new());
        assert_eq!(refs.len(), 1);

        let mark = fleetd_infra::proc::thread_read_mark();
        let notifs = cached_walled_notifs(&tx, resume_max, &helper_words).unwrap();
        let delta = fleetd_infra::proc::thread_read_delta(mark).expect("rchar");
        assert!(notifs.iter().any(|n| n.id == "h-fuse" && n.walled), "fused cache must hold new notif: {notifs:?}");
        assert!(delta < 32 * 1024, "cached_walled_notifs after fused session_refusals must not re-stream 1.5 MiB delta (< 32 KiB), read {delta} B");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: email_of reads 300 KiB .claude.json uncached up to 10 times per autoswitch pass
    #[test]
    fn email_of_caches_settled_claude_json() {
        let dir = std::env::temp_dir().join(format!("g5-asw-email-{}-{}", std::process::id(), fleetd_infra::time::unix_now_ns().unwrap_or(0)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cj = dir.join(".claude.json");
        let doc = json!({"oauthAccount": {"emailAddress": "User@Example.Invalid"}, "pad": "x".repeat(300_000)});
        std::fs::write(&cj, doc.to_string()).unwrap();
        let _clock = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));

        assert_eq!(email_of(&dir, 1 << 20).as_deref(), Some("user@example.invalid"));
        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..20 {
            assert_eq!(email_of(&dir, 1 << 20).as_deref(), Some("user@example.invalid"));
        }
        let delta = fleetd_infra::proc::thread_read_delta(mark).expect("rchar");
        assert!(delta < 4096, "20 warm email_of calls on settled 300 KiB .claude.json must hit cache (< 4 KiB), read {delta} B");

        // Invalidation on content/size change.
        std::fs::write(&cj, json!({"oauthAccount": {"emailAddress": "other@example.invalid"}}).to_string()).unwrap();
        assert_eq!(email_of(&dir, 1 << 20).as_deref(), Some("other@example.invalid"));

        // Symlink fails closed.
        let target = dir.join("real.json");
        std::fs::rename(&cj, &target).unwrap();
        std::os::unix::fs::symlink(&target, &cj).unwrap();
        assert_eq!(email_of(&dir, 1 << 20), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: autoswitch-pass Belady-thrashes last_word and walled_notifs caches when more than 64 transcripts are active
    #[test]
    fn cached_last_word_and_walled_notifs_hold_over_64_transcripts_without_thrashing() {
        let dir = std::env::temp_dir().join(format!("g5-asw-lru72-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let line = format!(
            "{}\n",
            json!({"type":"assistant","timestamp":"2026-12-20T05:00:00Z","message":{"role":"assistant","content":"p".repeat(16_000)}})
        );
        let paths: Vec<PathBuf> = (0..72)
            .map(|i| {
                let p = dir.join(format!("s{i:03}.jsonl"));
                std::fs::write(&p, &line).unwrap();
                p
            })
            .collect();
        let _clock = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
        let words = vec!["weekly limit".to_owned()];

        // Pass 1: warm all 72 files in both caches.
        for p in &paths {
            assert!(cached_last_word(p, 1 << 20).unwrap().is_some());
            assert!(cached_walled_notifs(p, 1 << 20, &words).unwrap().is_empty());
        }

        // Pass 2: settled unchanged files must hit cache without LRU thrashing (~2.3 MiB if evicted).
        let mark = fleetd_infra::proc::thread_read_mark();
        for p in &paths {
            assert!(cached_last_word(p, 1 << 20).unwrap().is_some());
            assert!(cached_walled_notifs(p, 1 << 20, &words).unwrap().is_empty());
        }
        let delta = fleetd_infra::proc::thread_read_delta(mark).expect("rchar");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(delta < 64 * 1024, "second pass over 72 settled transcripts must not Belady-thrash (< 64 KiB), read {delta} B");
    }

    /// danger: stuck: autoswitch-pass re-decompresses packed `.jsonl.zst` transcripts via `open_own` on every pass instead of caching settled packed summaries
    #[test]
    fn packed_transcript_refusals_and_walled_notifs_cache_without_re_decompressing() {
        let dir = std::env::temp_dir().join(format!(
            "g5-asw-packed-cache-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let packed = dir.join("sess-packed.jsonl.zst");
        let pad = "p".repeat(4_000);
        let mut plain = String::with_capacity(110_000);
        for i in 0..24 {
            plain.push_str(&json!({"type":"user","timestamp":"2026-12-20T05:00:00Z","message":{"role":"user","content":format!("{i}-{pad}")}}).to_string());
            plain.push('\n');
        }
        plain.push_str(&json!({"type":"user","timestamp":"2026-12-20T10:00:00Z","message":{"role":"user","content":"<task-notification><task-id>h1</task-id><status>failed</status><summary>You've hit your 5-hour limit</summary></task-notification>"}}).to_string());
        plain.push('\n');
        plain.push_str(&json!({"type":"assistant","isApiErrorMessage":true,"timestamp":"2026-12-20T10:00:05Z","message":{"content":[{"type":"text","text":"You've hit your 5-hour limit"}]}}).to_string());
        plain.push('\n');
        assert!(plain.len() > 96_000 && plain.len() < 128 * 1024, "fixture size {}", plain.len());
        std::fs::write(&packed, fleetd_infra::transcript::stored_frame(plain.as_bytes())).unwrap();

        let _clock = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
        let words = vec!["5-hour limit".to_owned()];
        let fused = FusedTailTargets {
            resume_max: 1 << 20,
            helper_words: &words,
            helper_words_key: "k".to_owned(),
            refusal_max: 1 << 20,
        };

        // Pass 1: cold read warms packed caches.
        let (rows1, cursor1, err1) = cached_refusal_rows(&packed, 1 << 20, None, &fused).unwrap();
        assert_eq!((rows1.len(), err1, cursor1["offset"].as_u64()), (1, None, Some(plain.len() as u64)));
        let notifs1 = cached_walled_notifs(&packed, 1 << 20, &words).unwrap();
        assert_eq!(notifs1.len(), 1);
        assert!(notifs1[0].walled && notifs1[0].id == "h1");

        // Pass 2: warm settled reads (cursor at EOF, dry-run None cursor, and 2x walled_notifs) must hit cache (< 16 KiB).
        let mark = fleetd_infra::proc::thread_read_mark();
        let (rows_eof, cursor_eof, err_eof) = cached_refusal_rows(&packed, 1 << 20, Some(&cursor1), &fused).unwrap();
        assert!(rows_eof.is_empty() && err_eof.is_none() && cursor_eof == cursor1);
        let (rows_dry, cursor_dry, err_dry) = cached_refusal_rows(&packed, 1 << 20, None, &fused).unwrap();
        assert_eq!((rows_dry.len(), err_dry, cursor_dry), (1, None, cursor1.clone()));
        assert_eq!(cached_walled_notifs(&packed, 1 << 20, &words).unwrap().len(), 1);
        assert_eq!(cached_walled_notifs(&packed, 1 << 20, &words).unwrap().len(), 1);
        let warm_delta = fleetd_infra::proc::thread_read_delta(mark).expect("rchar");

        // Corrupting the packed file must invalidate the cache and fail closed.
        std::fs::write(&packed, b"not-zstd").unwrap();
        assert!(cached_refusal_rows(&packed, 1 << 20, Some(&cursor1), &fused).is_err());
        assert!(cached_walled_notifs(&packed, 1 << 20, &words).is_err());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            warm_delta < 16 * 1024,
            "warm settled packed transcript reads must hit cache (< 16 KiB), read {warm_delta} B"
        );
    }
