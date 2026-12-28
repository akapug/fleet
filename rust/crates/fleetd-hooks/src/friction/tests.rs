    use super::*;

    fn settings_map() -> BTreeMap<String, Value> {
        BTreeMap::new()
    }

    #[test]
    fn autopilot_status_distinguishes_no_pass_quiet_and_pre_upgrade_lines() {
        let root = std::env::temp_dir().join(format!("g5f-autopilot-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let state = root.join(".state");
        let path = state.join("friction-autopilot.json");
        let map = BTreeMap::from([("frictionpilot.pass_every_s".to_owned(), json!(123))]);
        let status = || serve(&root, &map, &["autopilot".into(), "--status".into()], 2_000.0).unwrap();
        let none = CliAnswer::out(0, vec![
            "friction autopilot: no resident pass has run yet and the state file carries none (every 123s)".into()
        ]);
        assert_eq!(status(), none);
        assert!(!state.exists(), "a status read must not initialize state");
        std::fs::create_dir(&state).unwrap();
        for raw in ["{", "[]", r#"{"v":2,"last_pass":1}"#, r#"{"v":1,"last_pass":"1"}"#, r#"{"v":1,"last_lines":["old"]}"#] {
            std::fs::write(&path, raw).unwrap();
            assert_eq!(status(), none, "{raw}");
        }
        let header = "friction autopilot: last resident pass 1970-01-01T00:15:00Z";
        let old = "(the stored pass's lines were not kept; this start has not run one yet)";
        for (raw, body) in [
            (r#"{"v":1,"last_pass":900}"#, old),
            (r#"{"v":1,"last_pass":900,"last_lines":"bad"}"#, old),
            (r#"{"v":1,"last_pass":900,"last_lines":[]}"#, "(a quiet pass)"),
            (r#"{"v":1,"last_pass":900,"last_lines":[null,"bad\nline",4]}"#, "(a quiet pass)"),
            (r#"{"v":1,"last_pass":900.95,"last_lines":[false,"kept","bad\nline"]}"#, "kept"),
        ] {
            std::fs::write(&path, raw).unwrap();
            assert_eq!(status(), CliAnswer::out(0, vec![header.into(), body.into()]), "{raw}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        }
        assert_eq!(std::fs::read_dir(&state).unwrap().count(), 1, "no lock or new ledger");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn autopilot_owner_then_sorted_unknown_then_status_before_any_pass_flag() {
        let root = std::env::temp_dir().join(format!("g5f-autopilot-flags-{}", std::process::id()));
        let call = |map: &BTreeMap<String, Value>, flags: &[&str]| {
            let mut args = vec!["autopilot".to_owned()];
            args.extend(flags.iter().map(|s| (*s).to_owned()));
            serve(&root, map, &args, 2_000.0).unwrap()
        };
        let bad = ["--zzz", "--status", "--aaa", "--tick"];
        let off = BTreeMap::from([("frictionpilot.enabled".to_owned(), json!(false))]);
        let disabled = call(&off, &bad);
        assert_eq!(disabled.rc, 3);
        assert!(disabled.lines.is_empty() && disabled.notes[0].contains("not composed"));
        let on = settings_map();
        for flags in [&bad[..], &["--aaa", "--dry-run"]] {
            let unknown = call(&on, flags);
            assert_eq!(unknown.rc, 2);
            assert!(unknown.lines.is_empty());
            assert_eq!(unknown.notes[0], "fleet friction autopilot: unknown argument '--aaa'");
            assert!(unknown.notes[1].contains("fleet friction autopilot"));
        }
        let mixed = call(&on, &["--tick", "--status", "--json", "--dry-run", "--status"]);
        assert_eq!(mixed, call(&on, &["--status"]));
        assert_eq!(mixed.rc, 0);
        assert!(mixed.lines[0].ends_with("(every 900s)"));
        assert!(!root.exists());
    }

    /// The window is `[now - days, now]`. `now = 0.0` is the shape a caller's failed clock read takes when it is handed
    /// down as `unwrap_or(0.0)`: every real row (near 1.7e9) falls outside the window, and the census prints as a
    /// measured zero. This arm FAILS on the pre-guard code — its failure message prints the answer it got, which is the
    /// empty census `total=0 rc=0` — and PASSES once `serve` refuses a `now` it cannot window by.
    #[test]
    fn a_clock_that_did_not_read_refuses_rather_than_printing_an_empty_census() {
        let root = std::env::temp_dir().join(format!("g5f-friction-clock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(root.join(".state/friction.jsonl"), r#"{"id":"x","ts":"2026-12-05T18:00:00Z","guard":"g","seat":"s","reason":"PreToolUse:Bash:r"}"#).unwrap();
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let refusal = match serve(&root, &settings_map(), &["--days".into(), "1".into(), "--json".into()], bad) {
                Err(refusal) => refusal,
                Ok(answer) => {
                    let doc: Value = answer.lines.first()
                        .and_then(|l| serde_json::from_str(l).ok())
                        .unwrap_or(Value::Null);
                    panic!(
                        "now={bad} answered instead of refusing: it printed an empty census total={} rc={} over a \
                         window no real row can fall in",
                        doc["total"], answer.rc
                    );
                }
            };
            assert_eq!(refusal.reason, CLOCK_UNAVAILABLE, "now={bad}: {refusal:?}");
            assert!(refusal.detail.as_deref().unwrap_or("").contains("nothing was measured"), "{refusal:?}");
        }
    }

    /// A real instant is not refused (the control for the arm above): the same ledger counts its one row.
    #[test]
    fn a_real_clock_still_answers_the_census() {
        let root = std::env::temp_dir().join(format!("g5f-friction-clock-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(root.join(".state/friction.jsonl"), r#"{"id":"x","ts":"2026-12-05T18:00:00Z","guard":"g","seat":"s","reason":"PreToolUse:Bash:r"}"#).unwrap();
        let answer = serve(&root, &settings_map(), &["--days".into(), "1".into(), "--json".into()], 1_796_504_400.0)
            .expect("a real instant answers");
        let doc: Value = serde_json::from_str(&answer.lines[0]).unwrap();
        assert_eq!(doc["total"], json!(1), "{doc}");
    }

    /// THE RED-FIRST TOOTH for the tip's own fix: a guard whose refusal answered for a check whose NAME is a prefix of another check name (`reach` / `reachcallers`, both live in this codebase and both emitting `Check: "reach"` from one arm and `"reachcallers"` from another).
    #[test]
    fn a_check_that_merely_starts_with_the_guard_name_still_prints_by_check() {
        let result = json!({
            "total": 1, "invalid": 0, "rewrites": 0, "cant_tell": 0, "other_passes": 0,
            "guards": [{
                "guard": "reach",
                "refusals": 1,
                "whys": Value::Null,
                "seats": {"seat-a": 1},
                "checks": {"reachcallers": 1}
            }],
            "bypasses": {"total": 0, "mismatched": 0, "envs": {}, "guards": []},
            "declared": {"total": 0, "reasons": {}, "gates": []}
        });
        let lines = census_lines(&result, 1, false, 8);
        let by_check = lines.iter().find(|l| l.trim_start().starts_with("by check:"));
        assert_eq!(by_check.map(String::as_str), Some("         by check: reachcallers 1"), "{lines:#?}");
    }

    #[test]
    fn read_generations_bounds_extreme_retain_days_without_overflow() {
        let base = std::env::temp_dir().join(format!("fleet-friction-retain-{}.jsonl", std::process::id()));
        let got_max = read_generations(&base, i64::MAX, 1_796_504_400.0, i64::MAX);
        assert_eq!(got_max, vec![base.clone()]);
        let got_min = read_generations(&base, 7, 1_796_504_400.0, i64::MIN);
        assert_eq!(got_min, vec![base]);
    }

    #[test]
    fn a_check_equal_to_the_guard_name_is_suppressed() {
        let result = json!({
            "total": 1, "invalid": 0, "rewrites": 0, "cant_tell": 0, "other_passes": 0,
            "guards": [{"guard": "reach", "refusals": 1, "whys": Value::Null, "seats": {"seat-a": 1}, "checks": {"reach": 1}}],
            "bypasses": {"total": 0, "mismatched": 0, "envs": {}, "guards": []},
            "declared": {"total": 0, "reasons": {}, "gates": []}
        });
        let lines = census_lines(&result, 1, false, 8);
        assert!(!lines.iter().any(|l| l.trim_start().starts_with("by check:")), "{lines:#?}");
    }

    #[test]
    fn an_unreadable_ledger_answers_rc_1_and_a_note_not_an_empty_census() {
        let root = std::env::temp_dir().join(format!("g5f-friction-unreadable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state/friction.jsonl")).unwrap();
        let text = serve(&root, &settings_map(), &["--days".into(), "1".into()], 1_796_504_400.0).unwrap();
        assert_eq!(text.rc, 1, "{text:?}");
        assert!(text.lines.is_empty(), "a text caller gets no stdout line: {text:?}");
        assert!(
            text.notes.iter().any(|n| n.contains("UNREADABLE") && n.contains("NOT zero refusals")),
            "{text:?}"
        );
        let json = serve(&root, &settings_map(), &["--days".into(), "1".into(), "--json".into()], 1_796_504_400.0).unwrap();
        assert_eq!(json.rc, 1, "{json:?}");
        let doc: Value = serde_json::from_str(&json.lines[0]).unwrap();
        assert_eq!(doc["total"], Value::Null, "an unreadable ledger is null, never 0: {doc}");
        assert!(doc["unreadable"].as_str().unwrap_or("").starts_with("unreadable: "), "{doc}");
    }

    #[test]
    fn the_report_alias_answers_the_census_exactly_as_the_bare_verb() {
        let root = std::env::temp_dir().join(format!("g5f-friction-report-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(root.join(".state/friction.jsonl"), r#"{"id":"x","ts":"2026-12-05T18:00:00Z","guard":"g","seat":"s","reason":"PreToolUse:Bash:r"}"#).unwrap();
        let bare = serve(&root, &settings_map(), &["--days".into(), "1".into(), "--json".into()], 1_796_504_400.0).unwrap();
        let alias = serve(&root, &settings_map(), &["report".into(), "--days".into(), "1".into(), "--json".into()], 1_796_504_400.0).unwrap();
        assert_eq!(alias.lines, bare.lines, "report is an alias for the bare verb");
        assert_eq!(alias.rc, bare.rc);
    }

    #[test]
    fn a_mismatched_row_prints_its_line_even_with_no_bypasses() {
        let result = json!({
            "total": 1, "invalid": 0, "rewrites": 0, "cant_tell": 0, "other_passes": 0,
            "guards": [{"guard": "g", "refusals": 1, "whys": Value::Null, "seats": {"s": 1}, "checks": {"r": 1}}],
            "bypasses": {"total": 0, "mismatched": 1, "envs": {}, "guards": []},
            "declared": {"total": 0, "reasons": {}, "gates": []}
        });
        let lines = census_lines(&result, 1, false, 8);
        assert!(
            lines.iter().any(|l| l.contains("1 row with skip provenance and no bypass: reason")),
            "{lines:#?}"
        );
    }

    #[test]
    fn friction_verbs_stream_ledger_over_64_mib() {
        use std::io::{Seek as _, SeekFrom, Write as _};
        let root = std::env::temp_dir().join(format!("g5f-friction-over64m-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let path = root.join(".state/friction.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        f.set_len(64 << 20).unwrap();
        f.seek(SeekFrom::End(0)).unwrap();
        let refusal = json!({"id": "r1", "ts": "2026-12-05T18:00:00Z", "guard": "g", "seat": "s", "reason": "PreToolUse:Bash:r"});
        let brk = json!({"id": "b1", "kind": "break", "ref": "ep1", "ts": "2026-12-05T18:00:00Z"});
        writeln!(f, "\n{refusal}").unwrap();
        writeln!(f, "{brk}").unwrap();
        drop(f);
        let now = 1_796_504_400.0;
        let census = serve(&root, &settings_map(), &["--days".into(), "1".into(), "--json".into()], now).unwrap();
        let breaks = serve(&root, &settings_map(), &["breaks".into(), "--weeks".into(), "1".into(), "--json".into()], now).unwrap();
        let cost = serve(&root, &settings_map(), &["cost".into(), "--days".into(), "1".into(), "--json".into()], now).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(census.rc, 0, "{census:?}");
        let cdoc: Value = serde_json::from_str(&census.lines[0]).unwrap();
        assert_eq!(cdoc["total"], json!(1), "{cdoc}");
        assert_eq!(breaks.rc, 0, "{breaks:?}");
        let bdoc: Value = serde_json::from_str(&breaks.lines[0]).unwrap();
        assert_eq!(bdoc["unreadable"], Value::Null, "{bdoc}");
        assert_eq!(cost.rc, 0, "{cost:?}");
        let kdoc: Value = serde_json::from_str(&cost.lines[0]).unwrap();
        assert_eq!(kdoc["sources"]["refusals"]["status"], json!("observed"), "{kdoc}");
        assert_eq!(kdoc["rankings"]["refusals"][0]["observed_events"], json!(1), "{kdoc}");
    }

    #[test]
    fn friction_census_and_cost_warm_straddle_equals_cold_scan() {
        use std::io::Write as _;
        use std::time::Duration;

        let base = std::env::temp_dir().join(format!("t14093-friction-straddle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let rows: Vec<Value> = {
            let mut v = Vec::new();
            // Two days of refusals, one every 7 minutes, guards, seats, reasons and whys varying, plus invalid rows.
            for i in 0..420 {
                let at = 1_796_342_400 + i * 420;
                let ts = epoch_ts_f64(at as f64);
                let guard = ["argv-guard", "push-guard", "reach"][i as usize % 3];
                let seat = ["alpha", "beta"][i as usize % 2];
                v.push(json!({
                    "id": format!("r-{i}"),
                    "ts": ts,
                    "guard": guard,
                    "seat": seat,
                    "reason": format!("PreToolUse:Bash:rung{}", i % 4),
                    "why": format!("why {}", i % 5),
                }));
                if i % 50 == 0 {
                    v.push(json!({"id": format!("bad-{i}"), "ts": ts}));
                }
            }
            v
        };
        let write_ledger = |dir: &Path| {
            std::fs::create_dir_all(dir.join(".state")).unwrap();
            let mut f = std::fs::File::create(dir.join(".state/friction.jsonl")).unwrap();
            for row in &rows {
                serde_json::to_writer(&mut f, row).unwrap();
                writeln!(f).unwrap();
            }
        };
        let warm = base.join("warm");
        write_ledger(&warm);
        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
        let map = settings_map();
        let census_args = vec!["--days".into(), "1".into(), "--json".into()];
        let cost_args = vec!["cost".into(), "--days".into(), "1".into(), "--json".into()];
        // Fill the warm cache with a full scan whose window holds every row.
        let _ = serve(&warm, &map, &["--days".to_owned(), "7".to_owned(), "--json".to_owned()], 1_796_600_000.0).unwrap();
        let _ = serve(&warm, &map, &["cost".to_owned(), "--days".to_owned(), "7".to_owned(), "--json".to_owned()], 1_796_600_000.0).unwrap();
        // Clocks mid-hour (both window ends split an hour that holds rows on each side) and on an hour edge.
        for (k, now) in [1_796_452_200.0, 1_796_454_000.0, 1_796_458_333.5, 1_796_400_000.0].into_iter().enumerate() {
            let cold = base.join(format!("cold-{k}"));
            write_ledger(&cold);
            for args in [&census_args, &cost_args] {
                let read = |dir: &Path| {
                    let ans = serve(dir, &map, args, now).unwrap();
                    let root = dir.display().to_string();
                    (ans.rc, ans.lines.iter().map(|l| l.replace(&root, "<root>")).collect::<Vec<_>>(), ans.notes)
                };
                let want = read(&cold);
                assert_eq!(read(&warm), want, "warm != cold at now={now} for {args:?}");
                assert_eq!(want.0, 0);
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn friction_census_breaks_and_cost_steady_state_rchar_bounded_and_invalidates() {
        use std::io::Write as _;
        use std::os::unix::fs::symlink;
        use std::time::Duration;

        let root = std::env::temp_dir().join(format!("t14093-friction-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();

        let rotated = root.join(".state/friction.jsonl.2026-12-04");
        let active = root.join(".state/friction.jsonl");

        // Build ~2 MiB across a rotated day and the active ledger, dominated by rewrite rows like production.
        let write_row = |f: &mut std::fs::File, row: &Value| {
            serde_json::to_writer(&mut *f, row).unwrap();
            writeln!(f).unwrap();
        };
        {
            let mut f = std::fs::File::create(&rotated).unwrap();
            let pad = "p".repeat(180);
            for i in 0..7_000 {
                let sec = i % 60;
                let min = (i / 60) % 60;
                let hr = (i / 3600) % 24;
                write_row(&mut f, &json!({
                    "id": format!("rw-{i}"),
                    "kind": "rewrite",
                    "ts": format!("2026-12-04T{hr:02}:{min:02}:{sec:02}Z"),
                    "guard": "argv-guard",
                    "seat": "alpha",
                    "pad": pad,
                }));
            }
            write_row(&mut f, &json!({
                "id": "ref-rot-1",
                "ts": "2026-12-04T12:00:00Z",
                "guard": "argv-guard",
                "seat": "alpha",
                "reason": "PreToolUse:Bash:rung1",
                "why": "rotated refusal",
            }));
            write_row(&mut f, &json!({
                "id": "brk-1",
                "kind": "break",
                "ref": "ep-1",
                "ts": "2026-12-04T13:00:00Z",
            }));
            write_row(&mut f, &json!({
                "id": "not-1",
                "kind": "notice",
                "ref": "ep-1",
                "ts": "2026-12-04T13:30:00Z",
            }));
        }
        {
            let mut f = std::fs::File::create(&active).unwrap();
            let pad = "q".repeat(180);
            for i in 0..3_000 {
                let sec = i % 60;
                let min = (i / 60) % 60;
                write_row(&mut f, &json!({
                    "id": format!("rwa-{i}"),
                    "kind": "rewrite",
                    "ts": format!("2026-12-05T10:{min:02}:{sec:02}Z"),
                    "guard": "argv-guard",
                    "seat": "beta",
                    "pad": pad,
                }));
            }
            write_row(&mut f, &json!({
                "id": "ref-act-1",
                "ts": "2026-12-05T17:00:00Z",
                "guard": "push-guard",
                "seat": "beta",
                "reason": "PreToolUse:Bash:rung2",
                "why": "active refusal",
            }));
            write_row(&mut f, &json!({
                "id": "fix-1",
                "kind": "fix",
                "ref": "ep-1",
                "ts": "2026-12-05T14:00:00Z",
            }));
        }

        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
        let now = 1_796_504_400.0;
        let map = settings_map();
        let census_args = vec!["--days".into(), "7".into(), "--json".into()];
        let breaks_args = vec!["breaks".into(), "--weeks".into(), "2".into(), "--json".into()];
        let cost_args = vec!["cost".into(), "--days".into(), "7".into(), "--json".into()];

        let cold_census = serve(&root, &map, &census_args, now).unwrap();
        let cold_breaks = serve(&root, &map, &breaks_args, now).unwrap();
        let cold_cost = serve(&root, &map, &cost_args, now).unwrap();
        assert_eq!(cold_census.rc, 0);
        assert_eq!(cold_breaks.rc, 0);
        assert_eq!(cold_cost.rc, 0);

        // Repeat calls on unchanged files must read bounded steady-state bytes (well below 1 MiB across 15 calls).
        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..5 {
            assert_eq!(serve(&root, &map, &census_args, now).unwrap(), cold_census);
            assert_eq!(serve(&root, &map, &breaks_args, now).unwrap(), cold_breaks);
            assert_eq!(serve(&root, &map, &cost_args, now).unwrap(), cold_cost);
        }
        if let Some(warm_rchar) = fleetd_infra::proc::thread_read_delta(mark) {
            assert!(
                warm_rchar < 65_536,
                "15 warm friction calls must stay < 64 KiB rchar, read {warm_rchar} B"
            );
        }

        // Appending new rows immediately invalidates cache for all three verbs.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&active).unwrap();
            write_row(&mut f, &json!({
                "id": "ref-act-2",
                "ts": "2026-12-05T18:00:00Z",
                "guard": "push-guard",
                "seat": "beta",
                "reason": "PreToolUse:Bash:rung2",
                "why": "fresh refusal",
            }));
            write_row(&mut f, &json!({
                "id": "brk-2",
                "kind": "break",
                "ref": "ep-2",
                "ts": "2026-12-05T18:05:00Z",
            }));
        }
        let upd_census: Value =
            serde_json::from_str(&serve(&root, &map, &census_args, now).unwrap().lines[0]).unwrap();
        assert_eq!(upd_census["total"], json!(3), "appended refusal must invalidate census cache");
        let upd_cost: Value =
            serde_json::from_str(&serve(&root, &map, &cost_args, now).unwrap().lines[0]).unwrap();
        assert_eq!(
            upd_cost["rankings"]["refusals"][0]["observed_events"],
            json!(2),
            "appended refusal must invalidate cost cache"
        );
        let upd_breaks: Value =
            serde_json::from_str(&serve(&root, &map, &breaks_args, now).unwrap().lines[0]).unwrap();
        let total_breaks: i64 = upd_breaks["by_week"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|w| w["breaks"].as_i64())
            .sum();
        assert_eq!(total_breaks, 2, "appended break must invalidate breaks cache");

        // Fail closed: replacing a cached generation with a symlink must answer UNREADABLE (rc 1), never stale cache.
        let decoy = root.join(".state/decoy.jsonl");
        std::fs::write(&decoy, "{}\n").unwrap();
        std::fs::remove_file(&rotated).unwrap();
        symlink(&decoy, &rotated).unwrap();
        assert_eq!(serve(&root, &map, &census_args, now).unwrap().rc, 1);
        assert_eq!(serve(&root, &map, &breaks_args, now).unwrap().rc, 1);
        assert_eq!(serve(&root, &map, &cost_args, now).unwrap().rc, 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    fn setup_large_friction_fixture(tag: &str, with_break: bool) -> (std::path::PathBuf, std::path::PathBuf, u64) {
        let root = std::env::temp_dir().join(format!("g5-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join(".state");
        std::fs::create_dir_all(&state).unwrap();
        let active = state.join("friction.jsonl");
        let pad = "p".repeat(1450);
        {
            use std::io::Write as _;
            let mut f = std::fs::File::create(&active).unwrap();
            for i in 0..2000 {
                let row = json!({
                    "id": format!("rw-{i}"),
                    "kind": "rewrite",
                    "ts": format!("2026-12-05T10:{:02}:{:02}Z", (i / 60) % 60, i % 60),
                    "guard": "argv-guard",
                    "seat": "alpha",
                    "pad": pad,
                });
                writeln!(f, "{row}").unwrap();
            }
            writeln!(f, "{}", json!({"id":"ref-0","ts":"2026-12-05T17:00:00Z","guard":"push-guard","seat":"alpha","reason":"PreToolUse:Bash:rung2","why":"init"})).unwrap();
            if with_break {
                writeln!(f, "{}", json!({"id":"brk-0","kind":"break","ref":"ep-0","ts":"2026-12-05T17:01:00Z"})).unwrap();
            }
        }
        let len = std::fs::metadata(&active).unwrap().len();
        assert!(len > 2_500_000, "fixture must exceed 2.5 MiB (got {len})");
        (root, active, len)
    }

    #[cfg(target_os = "linux")]
    fn append_refusal_row(path: &Path, id: &str, ts: &str, why: &str, brk: Option<(&str, &str)>) {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(f, "{}", json!({"id": id, "ts": ts, "guard": "push-guard", "seat": "alpha", "reason": "PreToolUse:Bash:rung2", "why": why})).unwrap();
        if let Some((bid, bts)) = brk {
            writeln!(f, "{}", json!({"id": bid, "kind": "break", "ref": format!("ep-{bid}"), "ts": bts})).unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    fn reset_refusal_file(path: &Path, id: &str) {
        std::fs::write(
            path,
            format!("{}\n", json!({"id": id, "ts": "2026-12-05T19:00:00Z", "guard": "push-guard", "seat": "alpha", "reason": "PreToolUse:Bash:rung2", "why": "reset"})),
        )
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn active_growing_friction_ledger_scans_incrementally_across_appends() {
        let (root, active, file_len) = setup_large_friction_fixture("friction-inc-active", true);

        let now = 1_796_504_400.0;
        let map = settings_map();
        let run = |args: &[&str]| -> Value {
            let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            let ans = serve(&root, &map, &owned, now).unwrap();
            assert_eq!(ans.rc, 0, "{:?}: {:?}", args, ans.lines);
            serde_json::from_str(&ans.lines[0]).unwrap()
        };

        // Cold population (unsettled active file).
        assert_eq!(run(&["--days", "7", "--json"])["total"], json!(1));
        let _ = run(&["breaks", "--weeks", "2", "--json"]);
        let _ = run(&["cost", "--days", "7", "--json"]);

        // Two rounds of appends + reads across all 3 verbs (6 calls total) without settling.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for round in 1..=2 {
            let r_ts = format!("2026-12-05T18:0{round}:00Z");
            let b_id = format!("brk-{round}");
            let b_ts = format!("2026-12-05T18:1{round}:00Z");
            append_refusal_row(&active, &format!("ref-{round}"), &r_ts, &format!("app-{round}"), Some((&b_id, &b_ts)));
            assert_eq!(run(&["--days", "7", "--json"])["total"], json!(1 + round), "round {round} census");
            let b = run(&["breaks", "--weeks", "2", "--json"]);
            let breaks: i64 = b["by_week"].as_array().unwrap().iter().filter_map(|w| w["breaks"].as_i64()).sum();
            assert_eq!(breaks, 1 + round, "round {round} breaks");
            assert_eq!(
                run(&["cost", "--days", "7", "--json"])["rankings"]["refusals"][0]["observed_events"],
                json!(1 + round),
                "round {round} cost"
            );
        }
        let inc_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            inc_rchar < 256 * 1024,
            "6 incremental friction calls over growing {file_len}-byte active ledger read {inc_rchar} B (must be < 256 KiB)"
        );

        reset_refusal_file(&active, "ref-reset");
        assert_eq!(run(&["--days", "7", "--json"])["total"], json!(1), "truncation must reset census cache");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn autopilot_scans_growing_friction_ledger_incrementally() {
        let (root, active, len) = setup_large_friction_fixture("friction-ap-inc", false);
        let state = root.join(".state");
        let now = 1_796_504_400.0;
        let map = settings_map();
        let ask = || -> Value {
            let args: Vec<String> = ["autopilot", "--dry-run", "--json"].iter().map(|s| (*s).to_owned()).collect();
            let ans = serve(&root, &map, &args, now).unwrap();
            assert_eq!(ans.rc, 0, "{:?}", ans.lines);
            serde_json::from_str(&ans.lines[0]).unwrap()
        };

        assert_eq!(ask()["causes"][0]["hits"], json!(1));

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for step in 1..=3 {
            append_refusal_row(&active, &format!("ap-{step}"), &format!("2026-12-05T18:0{step}:00Z"), &format!("step-{step}"), None);
            let rep = ask();
            assert_eq!(rep["causes"][0]["hits"], json!(1 + step), "step {step}: {rep}");
        }
        let read_b = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            read_b < 256 * 1024,
            "3 incremental autopilot passes over {len}-byte ledger read {read_b} B (must be < 256 KiB)"
        );

        reset_refusal_file(&active, "ap-reset");
        assert_eq!(ask()["causes"][0]["hits"], json!(1));

        let decoy = state.join("decoy.jsonl");
        std::fs::write(&decoy, "").unwrap();
        std::fs::remove_file(&active).unwrap();
        std::os::unix::fs::symlink(&decoy, &active).unwrap();
        assert!(ask()["unreadable"].is_string(), "symlink must fail closed");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: lost-data: without on-disk checkpoints, a fleetd restart re-scans 1+ GB of friction logs.
    #[cfg(target_os = "linux")]
    #[test]
    fn friction_caches_persist_checkpoints_across_cold_restart() {
        let (root, active, len) = setup_large_friction_fixture("friction-ckpt-restart", false);
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let (now, map) = (1_796_504_400.0, settings_map());
        let verbs: Vec<Vec<String>> = [
            &["--days", "7", "--json"][..],
            &["breaks", "--weeks", "2", "--json"][..],
            &["cost", "--days", "7", "--json"][..],
            &["autopilot", "--dry-run", "--json"][..],
        ].iter().map(|v| v.iter().map(|s| (*s).to_owned()).collect()).collect();
        let clear_all = || {
            census_cache().lock().unwrap().clear();
            breaks_cache().lock().unwrap().clear();
            cost_cache().lock().unwrap().clear();
            autopilot::clear_cache();
        };

        let cold: Vec<_> = verbs.iter().map(|a| serve(&root, &map, a, now).unwrap()).collect();
        assert!(cold.iter().all(|a| a.rc == 0));

        clear_all();
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for (a, want) in verbs.iter().zip(&cold) {
            assert_eq!(&serve(&root, &map, a, now).unwrap(), want);
        }
        let restart_read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(restart_read < 256 * 1024, "restart across 4 friction verbs over {len} B read {restart_read} B");

        append_refusal_row(&active, "ckpt-inc-1", "2026-12-05T18:10:00Z", "inc-1", None);
        clear_all();
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let after: Vec<Value> = verbs.iter().map(|a| serde_json::from_str(&serve(&root, &map, a, now).unwrap().lines[0]).unwrap()).collect();
        let inc_read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert_eq!(after[0]["total"], json!(2));
        assert_eq!(after[2]["rankings"]["refusals"][0]["observed_events"], json!(2));
        assert_eq!(after[3]["causes"][0]["hits"], json!(2));
        assert!(inc_read < 256 * 1024, "post-restart append resume over {len} B read {inc_read} B");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: refusal: historical release probe rows in friction.jsonl inflate refusal census, cost, and autopilot counts.
    #[test]
    fn historical_synthetic_probe_rows_are_ignored_by_census_cost_autopilot_and_agg() {
        use std::io::Write as _;
        let root = std::env::temp_dir().join(format!("g5f-friction-probe-filter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let ledger = root.join(".state/friction.jsonl");

        let probe_exact = json!({
            "id": "p1",
            "ts": "2026-12-05T18:00:00Z",
            "guard": "argv-guard",
            "seat": "hook-decision-probe",
            "session": "hook-decision-probe",
            "reason": "PreToolUse:Bash:hub-cost",
            "facts": {"tool_use_id": "toolu_probe_deny", "shape": "find:path.flag.arg"},
        });
        let probe_tool_id = json!({
            "id": "p2",
            "ts": "2026-12-05T18:01:00Z",
            "guard": "argv-guard",
            "seat": "custom-seat",
            "session": "custom-session",
            "reason": "PreToolUse:Bash:hub-cost",
            "facts": {"tool_use_id": "toolu_probe_extra", "shape": "find:path"},
        });
        let probe_session = json!({
            "id": "p3",
            "ts": "2026-12-05T18:02:00Z",
            "guard": "push-guard",
            "seat": "custom-seat",
            "session": "hook-decision-probe",
            "reason": "PreToolUse:Bash:hub-cost",
            "facts": {"tool_use_id": "toolu_other"},
        });
        let real_argv = json!({
            "id": "r1",
            "ts": "2026-12-05T18:03:00Z",
            "guard": "argv-guard",
            "seat": "fleet-demojc",
            "session": "real-session",
            "reason": "PreToolUse:Bash:hub-cost",
            "facts": {"tool_use_id": "toolu_real_1", "shape": "git:arg"},
        });
        let real_push = json!({
            "id": "r2",
            "ts": "2026-12-05T18:04:00Z",
            "guard": "push-guard",
            "seat": "fleet-demojc",
            "session": "real-session",
            "reason": "PreToolUse:Bash:push",
            "facts": {"tool_use_id": "toolu_real_2"},
        });
        {
            let mut f = std::fs::File::create(&ledger).unwrap();
            for row in [&probe_exact, &probe_tool_id, &probe_session, &real_argv, &real_push] {
                writeln!(f, "{row}").unwrap();
            }
        }

        let now = 1_796_504_400.0;
        let map = settings_map();

        let census_ans = serve(&root, &map, &["--days".into(), "1".into(), "--json".into()], now).unwrap();
        assert_eq!(census_ans.rc, 0);
        let cdoc: Value = serde_json::from_str(&census_ans.lines[0]).unwrap();
        assert_eq!(cdoc["total"], json!(2), "only the 2 real refusals should count: {cdoc}");
        assert_eq!(cdoc["command_shapes"], json!({"git:arg": 1}), "probe shapes must be excluded: {cdoc}");

        let cost_ans = serve(&root, &map, &["cost".into(), "--days".into(), "1".into(), "--json".into()], now).unwrap();
        assert_eq!(cost_ans.rc, 0);
        let kdoc: Value = serde_json::from_str(&cost_ans.lines[0]).unwrap();
        let total_cost_events: i64 = kdoc["rankings"]["refusals"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["observed_events"].as_i64())
            .sum();
        assert_eq!(total_cost_events, 2, "cost must exclude probe rows: {kdoc}");

        let ap_ans = serve(&root, &map, &["autopilot".into(), "--dry-run".into(), "--json".into()], now).unwrap();
        assert_eq!(ap_ans.rc, 0);
        let adoc: Value = serde_json::from_str(&ap_ans.lines[0]).unwrap();
        let ap_hits: i64 = adoc["causes"].as_array().unwrap().iter().filter_map(|c| c["hits"].as_i64()).sum();
        assert_eq!(ap_hits, 1, "autopilot must exclude probe push-guard row: {adoc}");

        // Direct CensusAgg::record_row guard against synthetic probe rows.
        let mut agg = CensusAgg::default();
        agg.record_row(&probe_exact, now, "argv-guard", "bypass:");
        agg.record_row(&probe_tool_id, now, "argv-guard", "bypass:");
        assert_eq!(agg.total, 0, "CensusAgg::record_row must ignore synthetic probes");

        let _ = std::fs::remove_dir_all(&root);
    }
