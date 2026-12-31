    use super::*;

    /// danger: secret: a file's name in a checkout is run as a command by the check of its edit, with all the seat can read
    #[test]
    fn a_files_name_is_one_word_of_the_checks_command() {
        for name in ["/r/p.$project.tsx", "/r/a b.rs", "/r/$(echo ran)`echo ran`.go", "/r/it's \"$HOME\" \\.py", "/r/{file}.ts"] {
            for form in ["printf %s \"{file}\"", "printf %s '{file}'", "printf %s {file}", "X=; case \"${X:-}:{file}\" in :*) printf %s \"$(printf %s \"{file}\")\";; esac"] {
                let ran = std::process::Command::new("sh").args(["-c", &runner::with_file(form, name)]).output().unwrap();
                assert_eq!(String::from_utf8_lossy(&ran.stdout), name, "{form}: {}", String::from_utf8_lossy(&ran.stderr));
            }
        }
    }

    #[test]
    fn content_cache_evicts_lru_and_respects_byte_cap() {
        let mut cache: ContentCache<Vec<Finding>> = ContentCache::new(2, 4096);
        let k1 = ("cmd".to_string(), PathBuf::from("/a.rs"), "h1".to_string());
        let k2 = ("cmd".to_string(), PathBuf::from("/b.rs"), "h2".to_string());
        let k3 = ("cmd".to_string(), PathBuf::from("/c.rs"), "h3".to_string());

        cache.insert(k1.clone(), Vec::new(), 0);
        cache.insert(k2.clone(), vec![("/b.rs".into(), 2, "err".into())], 64);
        // Touch k1 so k2 becomes least-recently used.
        assert!(cache.get(&k1).is_some());
        cache.insert(k3.clone(), Vec::new(), 0);

        assert_eq!(cache.len(), 2);
        assert!(cache.get(&k1).is_some(), "recently read k1 must survive LRU eviction");
        assert!(cache.get(&k3).is_some(), "newly inserted k3 must remain");
        assert!(cache.get(&k2).is_none(), "least-recently used k2 must be evicted");

        // Oversized entry past max_bytes is ignored rather than panicking or overflowing bounds.
        let mut tight: ContentCache<Vec<Finding>> = ContentCache::new(8, 200);
        tight.insert(k1.clone(), vec![("/a.rs".into(), 1, "x".repeat(500))], 600);
        assert_eq!(tight.len(), 0);
        assert_eq!(tight.bytes(), 0);
    }

    #[test]
    fn file_sha256_for_meta_fails_open_on_symlink_and_mtime_mismatch() {
        let dir = std::env::temp_dir().join(format!("g5-ec-hash-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ok.rs");
        std::fs::write(&file, "fn ok() {}\n").unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        let mtime = meta.modified().unwrap();
        let len = meta.len();

        let h1 = file_sha256_for_meta(&file, mtime, len).expect("regular file hashes");
        assert_eq!(h1.len(), 64);
        assert!(file_sha256_for_meta(&file, mtime + Duration::from_secs(1), len).is_none());
        assert!(file_sha256_for_meta(&file, mtime, len + 1).is_none());

        let link = dir.join("sym.rs");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(file_sha256_for_meta(&link, mtime, len).is_none(), "symlink must fail open to None");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An executable stub at `path` (detection checks the mode bit, never runs it).
    fn exec_stub(path: &Path) {
        std::fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    // danger: false-green: a wrong pick here is a fresh install checking nothing, or the wrong tool, silently.
    #[test]
    fn auto_command_asks_the_toolchain_the_project_has() {
        let root = std::env::temp_dir().join(format!("g5-ec-auto-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        let work = root.join("work");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(work.join("node_modules/.bin")).unwrap();
        let path_env = bin.to_string_lossy().into_owned();
        let empty_path = "";

        // Python: ruff on PATH wins; without it the interpreter's own compile() is the fallback; with neither, None.
        let py = work.join("bad.py");
        assert!(auto_command(&py, Some(empty_path)).is_none(), "no checker on PATH: nothing runs");
        exec_stub(&bin.join("python3"));
        let cmd = auto_command(&py, Some(&path_env)).expect("python3 answers a .py");
        assert!(cmd.starts_with("python3 -c '") && cmd.ends_with("'{file}'"), "{cmd}");
        exec_stub(&bin.join("ruff"));
        let cmd = auto_command(&py, Some(&path_env)).expect("ruff answers a .py");
        assert_eq!(cmd, "ruff check --output-format concise '{file}'");

        // Go: go.mod upward and `go` on PATH; the marker alone or the tool alone answers nothing.
        let go = work.join("bad.go");
        assert!(auto_command(&go, Some(&path_env)).is_none(), "no go.mod: nothing runs");
        std::fs::write(work.join("go.mod"), "module example.com/x\n").unwrap();
        assert!(auto_command(&go, Some(empty_path)).is_none(), "no `go` on PATH: nothing runs");
        exec_stub(&bin.join("go"));
        assert_eq!(auto_command(&go, Some(&path_env)).as_deref(), Some("go vet '{file}'"));

        // A script test whose gate-suite line names a pattern is told how main runs it; "always" and no line are not.
        std::fs::create_dir_all(work.join(".git")).unwrap();
        for (name, line, cut) in [
            ("x-test", "# gate-suite: 60 ^x$", true),
            ("only-pat-test", "# gate-suite: 60 only ^x$", true),
            ("only-always-test", "# gate-suite: 60 only always", false),
            ("no-pat-test", "# gate-suite: 60", false),
            ("prose-test", "# gate-suite: runs in a cut tree", false),
            ("test_x.py", "# gate-suite: 60 always", false),
            ("test_y.py", "pass", false),
            ("x.py", "# gate-suite: 60 ^x$", false),
            ("a b-test", "# gate-suite: 60 ^x$", false),
        ] {
            std::fs::write(work.join(name), format!("#!/bin/sh\n{line}\n")).unwrap();
            assert_eq!(cut_suite(&work.join(name)), cut.then(|| (work.clone(), name.to_string(), 2)), "{name}: {line}");
        }
        assert!(cut_suite(&work.join("node_modules/../x-test")).is_none(), "parent traversal rejected");
        assert!(knobs(&BTreeMap::from([(COMMAND_KEY.into(), serde_json::json!("auto"))]), EditCheckOverrides::default()).is_some(), "command activates knobs");
        assert!(knobs(&BTreeMap::new(), EditCheckOverrides::default()).is_none(), "all off stays None");

        // TypeScript: tsconfig.json upward, node on PATH, the project's own node_modules/.bin/tsc before PATH's.
        let ts = work.join("bad.ts");
        assert!(auto_command(&ts, Some(&path_env)).is_none(), "no tsconfig: nothing runs");
        std::fs::write(work.join("tsconfig.json"), "{}\n").unwrap();
        exec_stub(&bin.join("node"));
        exec_stub(&bin.join("tsc"));
        exec_stub(&work.join("node_modules/.bin/tsc"));
        let cmd = auto_command(&ts, Some(&path_env)).expect("tsc answers a .ts under tsconfig");
        assert!(cmd.contains("node_modules/.bin/tsc") && cmd.contains("--noEmit --skipLibCheck --pretty false"), "{cmd}");
        std::fs::remove_file(work.join("node_modules/.bin/tsc")).unwrap();
        let cmd = auto_command(&ts, Some(&path_env)).expect("PATH tsc answers when the project has none");
        assert!(cmd.starts_with("tsc --noEmit"), "{cmd}");
        // No node, no tsc run: tsc is a node program.
        std::fs::remove_file(bin.join("node")).unwrap();
        assert!(auto_command(&ts, Some(&path_env)).is_none(), "no node: tsc cannot run");

        // Never a default: Rust and everything else stays silent, marker or not.
        for name in ["lib.rs", "notes.md", "data.json", "script.sh", "Makefile"] {
            let f = work.join(name);
            std::fs::write(&f, "x\n").unwrap();
            assert!(auto_command(&f, Some(&path_env)).is_none(), "{name} must not be auto-checked");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: false-green: tsc's `file(line,col):` unread means every TypeScript finding drops before the agent sees it.
    #[test]
    fn parse_output_reads_tsc_parens_where_colon_finds_nothing() {
        let (errors, hints) = parse_output(
            "bad.ts(2,5): error TS2322: Type 'string' is not assignable to type 'number'.\n\
             src/ok.ts(10,1): error TS2304: Cannot find name 'x'.\n\
             bad.py:3:4: E999 syntax error\n\
             x.ts(4,1): hint: twin: paren-shaped, so an error even though it says hint:\n\
             foo(bar): no digits here\n\
             foo(1): no comma\n\
             foo(1,2) no colon\n\
             Found 2 errors.",
        );
        assert_eq!(
            errors,
            vec![
                ("bad.ts".to_string(), 2, "error TS2322: Type 'string' is not assignable to type 'number'.".to_string()),
                ("src/ok.ts".to_string(), 10, "error TS2304: Cannot find name 'x'.".to_string()),
                ("bad.py".to_string(), 3, "E999 syntax error".to_string()),
                ("x.ts".to_string(), 4, "hint: twin: paren-shaped, so an error even though it says hint:".to_string()),
            ]
        );
        assert!(hints.is_empty(), "a paren line is an error finding, never a hint: {hints:?}");
        // A wait for a node was told to agents as "1 problem": the advice in it reads like `file:8:`.
        let (errors, _) = parse_output("reason: no node has room; run `fab test --cores 2:8: --repo .`\n  gap: check-waits x:3: y");
        assert!(errors.is_empty(), "{errors:?}");
        // A line both shapes match keeps the colon reading, as before.
        let (errors, _) = parse_output("a(1,2): b:7: msg");
        assert_eq!(errors, vec![("a(1,2): b".to_string(), 7, "msg".to_string())]);
    }

    #[test]
    fn names_file_reads_go_vets_dot_slash() {
        let path = Path::new("/a/b/bad.go");
        let root = Path::new("/a/b");
        assert!(names_file("./bad.go", path, root));
        assert!(names_file("bad.go", path, root));
        assert!(!names_file("./other.go", path, root));
        assert!(!names_file(".", path, root), "a bare dot names nothing");
    }

    #[test]
    fn the_shipped_command_default_is_auto() {
        assert_eq!(crate::facts::catalog_default(COMMAND_KEY), Some(&serde_json::json!("auto")));
    }

    /// danger: false-green: without this guard, plain `hint:` lines (including unknown future kinds) could be misread as
    /// real errors or silently dropped instead of split into the hint carrier.
    #[test]
    fn parse_output_splits_plain_hints_and_errors_without_misclassifying_unknown_hints() {
        let out = "\
a.rs:3:4 error E0425: missing value
a.rs:10: hint: twin: use helper::run
a.rs:12:2: hint: circle: cycle with b.rs
a.rs:15: hint: bug: divides by zero when n == 0
a.rs:18: hint: future_kind: ignored rather than error
a.rs:19: hint: twin:
not an anchor line
";
        let (errors, hints) = parse_output(out);
        assert_eq!(errors, vec![("a.rs".to_string(), 3, "error E0425: missing value".to_string())]);
        assert_eq!(
            hints,
            vec![
                ("a.rs".to_string(), 10, "twin".to_string(), "use helper::run".to_string()),
                ("a.rs".to_string(), 12, "circle".to_string(), "cycle with b.rs".to_string()),
                ("a.rs".to_string(), 15, "bug".to_string(), "divides by zero when n == 0".to_string()),
            ]
        );
    }

    #[test]
    fn parse_output_reads_checker_finding_json() {
        let (errors, hints) = parse_output(
            "  {\"at\":\"site-ops.sh:31:9\",\"code\":\"SC1073\",\"message\":\"Couldn't parse this test expression. Fix to allow more checks.\",\"severity\":\"warning\"}\n\
             {\"at\":\"/x/y/deep/a b.sh:7:2\",\"code\":\"syntax\",\"message\":\"unexpected end of file\",\"severity\":\"error\"}\n",
        );
        assert_eq!(
            errors,
            vec![
                ("site-ops.sh".to_string(), 31, "SC1073: Couldn't parse this test expression. Fix to allow more checks.".to_string()),
                ("/x/y/deep/a b.sh".to_string(), 7, "syntax: unexpected end of file".to_string()),
            ]
        );
        assert!(hints.is_empty());
    }

    /// danger: lost-data: without this guard, daily checked-edit ledgers could prune non-ledger files/symlinks/subdirs,
    /// retain >14d daily files, or rewrite/overflow past the per-day cap.
    #[test]
    fn checked_ledger_daily_files_prune_strictly_and_cap_without_rewriting() {
        let dir = std::env::temp_dir().join(format!("g5-ec-ledger-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ledger_dir = dir.join(".state").join(CHECKED_LEDGER_DIR);
        std::fs::create_dir_all(&ledger_dir).unwrap();
        let now = 2_000_000_000u64;
        let today = (now as i64).div_euclid(86_400);
        let expired = ledger_dir.join(format!("{}.jsonl", checked_day_str(today - 15)));
        let boundary = ledger_dir.join(format!("{}.jsonl", checked_day_str(today - 14)));
        let non_matching = ledger_dir.join("notes.txt");
        let bad_date = ledger_dir.join("2020-02-30.jsonl");
        let subdir = ledger_dir.join(format!("{}.jsonl", checked_day_str(today - 20)));
        let target = dir.join("outside.jsonl");
        let symlink_old = ledger_dir.join(format!("{}.jsonl", checked_day_str(today - 16)));
        std::fs::write(&expired, "{\"at\":1}\n").unwrap();
        std::fs::write(&boundary, "{\"at\":2}\n").unwrap();
        std::fs::write(&non_matching, "keep\n").unwrap();
        std::fs::write(&bad_date, "keep\n").unwrap();
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::write(&target, "outside\n").unwrap();
        std::os::unix::fs::symlink(&target, &symlink_old).unwrap();

        // First write of today creates YYYY-MM-DD.jsonl, prunes >14d regular YYYY-MM-DD.jsonl files only, and caps at 300 B.
        for i in 0..8u64 {
            record_checked_at(&dir, "S", Path::new(&format!("/f{i}.rs")), Some("bb"), "clean", Some("twin"), None, None, now + i, 14, 300);
        }
        assert!(!expired.exists(), "15-day-old daily file must be pruned");
        assert!(boundary.exists(), "14-day-old boundary file must survive");
        assert!(non_matching.exists() && bad_date.exists() && subdir.is_dir(), "non-matching entries and subdirs must be untouched");
        assert!(std::fs::symlink_metadata(&symlink_old).is_ok() && target.exists(), "symlinks must never be unlinked");

        let today_file = ledger_dir.join(format!("{}.jsonl", checked_day_str(today)));
        let raw = std::fs::read_to_string(&today_file).unwrap();
        assert!(raw.len() <= 300, "per-day cap must stop appending cleanly: {} B", raw.len());
        assert!(raw.contains("/f0.rs") && !raw.contains("/f7.rs"), "append-only keeps earliest rows and stops at cap: {raw}");
        let counters_doc: Value = serde_json::from_slice(&std::fs::read(dir.join(".state").join(COUNTERS)).unwrap()).unwrap();
        assert_eq!(counters_doc["checked_cap_day"].as_str(), Some(checked_day_str(today).as_str()), "{counters_doc}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: false-green: a finding told beside the edit that repairs it reads as an error still standing.
    #[test]
    fn a_finding_of_the_file_about_to_be_edited_is_held_until_its_bytes_decide() {
        let dir = std::env::temp_dir().join(format!("g5-ec-held-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // (case, the file the next call edits, whether that edit repairs, told before it, told after it)
        for (sid, target, repairs, before, after_edit) in [
            ("s-held-repaired", "judged.rs", true, false, false),
            ("s-held-left", "judged.rs", false, false, true),
            ("s-other-file", "other.rs", false, true, false),
        ] {
            let sd = session_dir(&dir, sid);
            std::fs::create_dir_all(&sd).unwrap();
            let judged = sd.join("judged.rs");
            std::fs::write(&judged, "fn bad() { gone(); }\n").unwrap();
            let row = serde_json::json!({
                "id": 1, "at": 1.0, "file": "judged.rs", "line": 1, "msg": "error E0425: gone",
                "edited": judged.to_string_lossy(), "sha256": file_sha256(&judged).unwrap(),
            });
            std::fs::write(sd.join(FINDINGS), format!("{row}\n")).unwrap();
            let told = |event: &str| {
                let payload = serde_json::json!({
                    "session_id": sid, "hook_event_name": event, "tool_name": "Edit",
                    "tool_input": {"file_path": sd.join(target).to_string_lossy()},
                });
                let (mut notes, mut after) = (Vec::new(), Vec::new());
                deliver(&dir, payload.as_object().unwrap(), &mut notes, &mut after);
                for eff in after.iter().filter(|e| e.op == "editcheck_spend") {
                    spend(&dir, sid, eff.args["offset"].as_str().unwrap(), &eff.args["held"]);
                }
                !notes.is_empty()
            };
            assert_eq!(told("PreToolUse"), before, "{sid}: before the edit");
            if repairs {
                std::fs::write(&judged, "fn good() {}\n").unwrap();
            }
            assert_eq!(told("PostToolUse"), after_edit, "{sid}: after the edit");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: false-green: without this guard, deliver_findings surfaces stale findings after the edited file was
    /// modified or deleted, repeats unchanged findings, or breaks delivery of legacy rows lacking a content sha256.
    #[test]
    fn deliver_findings_drops_stale_sha_keeps_matching_once_and_delivers_legacy_rows() {
        let dir = std::env::temp_dir().join(format!("g5-ec-stale-deliver-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let run_deliver = |sid: &str| -> (Vec<String>, Vec<ValidatedEffect>) {
            let mut payload = Map::new();
            payload.insert("session_id".into(), Value::from(sid));
            let mut notes = Vec::new();
            let mut after = Vec::new();
            deliver(&dir, &payload, &mut notes, &mut after);
            (notes, after)
        };
        let apply_spend = |after: &[ValidatedEffect]| {
            for eff in after {
                if eff.op == "editcheck_spend" {
                    let s = eff.args.get("session").and_then(Value::as_str).unwrap_or("");
                    let off = eff.args.get("offset").and_then(Value::as_str).unwrap_or("");
                    spend(&dir, s, off, &eff.args["held"]);
                }
            }
        };

        // 1. Edited file changed after finding was recorded -> deliver tells NOTHING and advances cursor cleanly.
        let changed = dir.join("changed.rs");
        let old_bytes = b"fn bad() { prompt_verbs(); }\n";
        std::fs::write(&changed, old_bytes).unwrap();
        let old_sha = fleetd_infra::crypto::sha256_hex(old_bytes);
        let sid_changed = "s-stale-changed";
        let sd_changed = session_dir(&dir, sid_changed);
        std::fs::create_dir_all(&sd_changed).unwrap();
        let row_changed = serde_json::json!({
            "id": 1, "at": 1.0, "file": "changed.rs", "line": 1747,
            "msg": "error E0425: cannot find function prompt_verbs",
            "edited": changed.to_string_lossy(), "sha256": old_sha,
        });
        std::fs::write(sd_changed.join(FINDINGS), format!("{row_changed}\n")).unwrap();
        std::fs::write(&changed, "fn good() {}\n").unwrap();

        let (notes, after) = run_deliver(sid_changed);
        assert!(notes.is_empty(), "changed edited file must drop stale finding: {notes:?}");
        assert!(after.iter().any(|e| e.op == "editcheck_spend"), "stale finding must still advance delivered cursor: {after:?}");
        apply_spend(&after);
        let (notes2, after2) = run_deliver(sid_changed);
        assert!(notes2.is_empty() && after2.is_empty(), "cursor advanced past stale row: {notes2:?} {after2:?}");

        // 2. Edited file deleted before delivery -> drops cleanly without crashing and advances cursor.
        let deleted = dir.join("deleted.rs");
        std::fs::write(&deleted, old_bytes).unwrap();
        let sid_deleted = "s-stale-deleted";
        let sd_deleted = session_dir(&dir, sid_deleted);
        std::fs::create_dir_all(&sd_deleted).unwrap();
        let row_deleted = serde_json::json!({
            "id": 2, "at": 1.0, "file": "deleted.rs", "line": 5, "msg": "error E0425: gone",
            "edited": deleted.to_string_lossy(), "sha256": old_sha,
        });
        std::fs::write(sd_deleted.join(FINDINGS), format!("{row_deleted}\n")).unwrap();
        std::fs::remove_file(&deleted).unwrap();

        let (notes, after) = run_deliver(sid_deleted);
        assert!(notes.is_empty(), "deleted edited file must drop stale finding: {notes:?}");
        assert!(after.iter().any(|e| e.op == "editcheck_spend"), "deleted stale finding must advance cursor: {after:?}");
        apply_spend(&after);

        // 3. Same content -> delivered ONCE, second deliver tells nothing.
        let same = dir.join("same.rs");
        let same_bytes = b"fn still_broken() {}\n";
        std::fs::write(&same, same_bytes).unwrap();
        let same_sha = fleetd_infra::crypto::sha256_hex(same_bytes);
        let sid_same = "s-stale-same";
        let sd_same = session_dir(&dir, sid_same);
        std::fs::create_dir_all(&sd_same).unwrap();
        let row_same = serde_json::json!({
            "id": 3, "at": 1.0, "file": "same.rs", "line": 7, "msg": "error E0425: still here",
            "edited": same.to_string_lossy(), "sha256": same_sha,
        });
        std::fs::write(sd_same.join(FINDINGS), format!("{row_same}\n")).unwrap();

        let (notes, after) = run_deliver(sid_same);
        assert_eq!(notes.len(), 1, "matching sha must deliver once: {notes:?}");
        assert!(notes[0].contains("same.rs:7: error E0425: still here"), "{notes:?}");
        apply_spend(&after);
        let (notes2, after2) = run_deliver(sid_same);
        assert!(notes2.is_empty() && after2.is_empty(), "second deliver must tell nothing: {notes2:?} {after2:?}");

        // 4. Legacy row without sha256 -> delivered as today.
        let sid_legacy = "s-stale-legacy";
        let sd_legacy = session_dir(&dir, sid_legacy);
        std::fs::create_dir_all(&sd_legacy).unwrap();
        let row_legacy = serde_json::json!({
            "id": 4, "at": 1.0, "file": "legacy.rs", "line": 12, "msg": "error E1: legacy row",
        });
        std::fs::write(sd_legacy.join(FINDINGS), format!("{row_legacy}\n")).unwrap();

        let (notes, after) = run_deliver(sid_legacy);
        assert_eq!(notes.len(), 1, "legacy row without sha256 must still deliver: {notes:?}");
        assert!(notes[0].contains("legacy.rs:12: error E1: legacy row"), "{notes:?}");
        apply_spend(&after);
        let (notes2, after2) = run_deliver(sid_legacy);
        assert!(notes2.is_empty() && after2.is_empty(), "legacy row spent once: {notes2:?} {after2:?}");

        let sid_danger = "s-stale-danger";
        let sd_danger = session_dir(&dir, sid_danger);
        std::fs::create_dir_all(&sd_danger).unwrap();
        // `since` stands where the checker's own row puts it: the time the run began, before the file it names was
        // read. Without it the staleness arm at deliver.rs:262 drops every row, and a fixture proves nothing.
        // No `since`: the staleness arm at deliver.rs:260 reads the file the row names, and this fixture has none to
        // read. A row that carries one must name a file that stands, as the checker's own rows do.
        let danger_row = |id: u64, msg: &str| serde_json::json!({
            "id": id, "at": now_epoch(), "file": "checks/pushed_test.go", "line": 1, "msg": msg,
        });
        let first = "TestPushedNames guards a named danger and is gone, or lost its danger line: put it back with its line";
        std::fs::write(sd_danger.join(FINDINGS), format!("{}\n", danger_row(5, first))).unwrap();
        let (notes, after) = run_deliver(sid_danger);
        assert_eq!(notes.len(), 1, "the danger note must be told: {notes:?}");
        assert!(notes[0].contains("checks/pushed_test.go:1:"), "{notes:?}");
        apply_spend(&after);
        // The next edit of the same session appends the same state again, as the checker does after every edit.
        std::fs::write(sd_danger.join(FINDINGS), format!("{}\n{}\n", danger_row(5, first), danger_row(6, first))).unwrap();
        let (notes2, _) = run_deliver(sid_danger);
        assert!(notes2.is_empty(), "the danger note must be spent once per session: {notes2:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deliver_findings_summarizes_faults_that_stood_before_the_edit() {
        let dir = std::env::temp_dir().join(format!("g5-ec-old-faults-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        // The case's shape: faults at line 31, the edit at line 1270 — every line but 1270 stands.
        let committed: String = (1..=1300).map(|n| format!("line {n:04}\n")).collect();
        let sh = repo.join("site-ops.sh");
        std::fs::write(&sh, &committed).unwrap();
        git_in(&repo, &["init", "-q"]);
        git_in(&repo, &["add", "-A"]);
        git_in(&repo, &["commit", "-q", "-m", "base"]);
        std::fs::write(&sh, committed.replacen("line 1270\n", "line 1270 edited\n", 1)).unwrap();
        // A file new in the lane has no HEAD to stand on.
        let newf = repo.join("new.sh");
        std::fs::write(&newf, "#!/bin/sh\necho hi\n").unwrap();

        let sid = "s-old-faults";
        let sd = session_dir(&dir, sid);
        std::fs::create_dir_all(&sd).unwrap();
        let row = |id: u64, file: &str, edited: &Path, line: u64, msg: &str| {
            serde_json::json!({"id": id, "at": 1.0, "file": file, "line": line, "msg": msg, "edited": edited.to_string_lossy()})
        };
        let faults = [
            ("site-ops.sh", 31, "SC1073: Couldn't parse this test expression. Fix to allow more checks."),
            ("site-ops.sh", 33, "SC1072: Expected comparison operator."),
            ("site-ops.sh", 40, "error[E0308]: mismatched types"),
            ("site-ops.sh", 1290, "syntax error near unexpected token `)'"),
            ("site-ops.sh", 1270, "SC2086: Double quote to prevent globbing."),
            ("new.sh", 1, "SC2148: Tips depend on target shell."),
        ];
        let edited_of = |file: &str| if file == "new.sh" { newf.clone() } else { sh.clone() };
        let mut body = String::new();
        for (i, (file, line, msg)) in faults.iter().enumerate() {
            body.push_str(&format!("{}\n", row(i as u64 + 1, file, &edited_of(file), *line, msg)));
        }
        std::fs::write(sd.join(FINDINGS), body).unwrap();

        let mut payload = Map::new();
        payload.insert("session_id".into(), Value::from(sid));
        let mut notes = Vec::new();
        let mut after = Vec::new();
        deliver(&dir, &payload, &mut notes, &mut after);
        // First sighting: nothing proves the faults stood before — all six are told as found.
        assert_eq!(notes.len(), 1, "one note: {notes:?}");
        assert!(notes[0].contains("found 6 problem(s)"), "{}", notes[0]);
        let spend_all = |after: &[ValidatedEffect]| {
            for eff in after {
                if eff.op == "editcheck_spend" {
                    spend(&dir, eff.args["session"].as_str().unwrap(), eff.args["offset"].as_str().unwrap(), &eff.args["held"]);
                }
            }
        };
        spend_all(&after);

        // The next check reports the same triples again, as a re-check does: the two SC faults on
        // unchanged lines were carried before, so they summarize; the rest are told.
        let mut f = std::fs::OpenOptions::new().append(true).open(sd.join(FINDINGS)).unwrap();
        use std::io::Write;
        for (i, (file, line, msg)) in faults.iter().enumerate() {
            writeln!(f, "{}", row(i as u64 + 10, file, &edited_of(file), *line, msg)).unwrap();
        }
        drop(f);
        let mut notes2 = Vec::new();
        let mut after2 = Vec::new();
        deliver(&dir, &payload, &mut notes2, &mut after2);
        assert_eq!(notes2.len(), 1, "one note: {notes2:?}");
        let note = &notes2[0];
        assert!(note.contains("found 4 problem(s)"), "{note}");
        assert!(note.contains("site-ops.sh:1270: SC2086"), "{note}");
        assert!(note.contains("site-ops.sh:40: error[E0308]"), "{note}");
        assert!(note.contains("site-ops.sh:1290: syntax error"), "{note}");
        assert!(note.contains("new.sh:1: SC2148"), "{note}");
        assert!(note.contains("site-ops.sh: stood before your edit: 2, first at 31"), "{note}");
        assert!(!note.contains("SC1073") && !note.contains("SC1072"), "old faults are not told as problems: {note}");
        let prob = note.find("site-ops.sh:1270:").unwrap();
        let old_at = note.find("stood before your edit").unwrap();
        assert!(prob < old_at, "old faults are told after the others: {note}");
        spend_all(&after2);

        let mut f = std::fs::OpenOptions::new().append(true).open(sd.join(FINDINGS)).unwrap();
        writeln!(f, "{}", row(20, "site-ops.sh", &sh, 31, "syntax error: unexpected end of file")).unwrap();
        drop(f);
        let mut notes3 = Vec::new();
        let mut after3 = Vec::new();
        deliver(&dir, &payload, &mut notes3, &mut after3);
        assert_eq!(notes3.len(), 1, "one note: {notes3:?}");
        assert!(notes3[0].contains("found 1 problem(s)"), "{}", notes3[0]);
        assert!(notes3[0].contains("site-ops.sh:31: syntax error"), "{}", notes3[0]);
        assert!(!notes3[0].contains("stood before your edit"), "{}", notes3[0]);
        spend_all(&after3);

        // Once per file per session: the same standing fault carried again is spent silently.
        let mut f = std::fs::OpenOptions::new().append(true).open(sd.join(FINDINGS)).unwrap();
        writeln!(f, "{}", row(21, "site-ops.sh", &sh, 31, "SC1073: Couldn't parse this test expression. Fix to allow more checks.")).unwrap();
        drop(f);
        let mut notes4 = Vec::new();
        let mut after4 = Vec::new();
        deliver(&dir, &payload, &mut notes4, &mut after4);
        assert!(notes4.is_empty(), "the file's old faults were told once: {notes4:?}");
        assert!(after4.iter().any(|e| e.op == "editcheck_spend"), "the once-heard row is still spent: {after4:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deliver_findings_says_nothing_of_style_faults_in_files_the_lane_did_not_change() {
        let dir = std::env::temp_dir().join(format!("g5-ec-unchanged-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join("scripts/lib")).unwrap();
        let heavy = repo.join("scripts/lib/fab-heavy.sh");
        let touched = repo.join("scripts/lib/touched.sh");
        let committed = repo.join("scripts/lib/committed.sh");
        std::fs::write(&heavy, "#!/bin/sh\nmin_core_speed=1\n").unwrap();
        std::fs::write(&touched, "#!/bin/sh\necho hi\n").unwrap();
        git_in(&repo, &["init", "-q"]);
        git_in(&repo, &["add", "-A"]);
        git_in(&repo, &["commit", "-q", "-m", "base"]);
        git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        // The lane commits its own file and one shell file of its own; the other two stand as at base.
        std::fs::write(repo.join("production-ship.mjs"), "export const speed = 1;\n").unwrap();
        std::fs::write(&committed, "#!/bin/sh\necho ho\n").unwrap();
        git_in(&repo, &["add", "production-ship.mjs", "scripts/lib/committed.sh"]);
        git_in(&repo, &["commit", "-q", "-m", "lane change"]);
        // One shell file gains one uncommitted changed line.
        std::fs::write(&touched, "#!/bin/sh\necho hi there\n").unwrap();

        let sid = "s-unchanged-file";
        let sd = session_dir(&dir, sid);
        std::fs::create_dir_all(&sd).unwrap();
        let fault = "SC2034: min_core_speed appears unused";
        let row = |id: u64, file: &Path, line: u64| {
            serde_json::json!({"id": id, "at": 1.0, "file": file.to_string_lossy(), "line": line, "msg": fault, "edited": file.to_string_lossy().to_string()})
        };
        let body = format!("{}\n{}\n{}\n", row(1, &heavy, 2), row(2, &touched, 2), row(3, &committed, 2));
        std::fs::write(sd.join(FINDINGS), body).unwrap();

        let mut payload = Map::new();
        payload.insert("session_id".into(), Value::from(sid));
        let mut notes = Vec::new();
        let mut after = Vec::new();
        deliver(&dir, &payload, &mut notes, &mut after);
        let note = notes.join("\n");
        assert!(note.contains("found 2 problem(s)"), "{note}");
        assert!(note.contains("touched.sh:2: SC2034"), "{note}");
        assert!(note.contains("committed.sh:2: SC2034"), "{note}");
        assert!(!note.contains("fab-heavy.sh"), "a style fault of a file the lane did not change is told nowhere: {note}");
        // The silent row is spent: the cursor advances past it and nothing is held.
        let eff = after.iter().find(|e| e.op == "editcheck_spend").expect("a spend effect");
        assert!(eff.args["held"].as_array().is_some_and(|held| held.is_empty()), "the silent row is not held: {eff:?}");
        for eff in &after {
            if eff.op == "editcheck_spend" {
                spend(&dir, eff.args["session"].as_str().unwrap(), eff.args["offset"].as_str().unwrap(), &eff.args["held"]);
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deliver_findings_judges_a_seen_file_by_its_own_answer_when_the_head_cache_is_full() {
        let dir = std::env::temp_dir().join(format!("g5-ec-cap-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let mut files = Vec::new();
        for n in 0..8 {
            let f = repo.join(format!("f{n}.sh"));
            std::fs::write(&f, format!("#!/bin/sh\nvar{n}=1\n")).unwrap();
            files.push(f);
        }
        git_in(&repo, &["init", "-q"]);
        git_in(&repo, &["add", "-A"]);
        git_in(&repo, &["commit", "-q", "-m", "base"]);
        git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        // The seen file (files[7]) gains one uncommitted line at 3; its fault stands at line 2, a
        // line the change did not touch. The seven fillers (files[0..6]) stand as at the merge base.
        std::fs::write(&files[7], "#!/bin/sh\nvar7=1\nvar7b=2\n").unwrap();

        let sid = "s-cap";
        let sd = session_dir(&dir, sid);
        std::fs::create_dir_all(&sd).unwrap();
        let row = |id: u64, file: &Path| {
            serde_json::json!({"id": id, "at": 1.0, "file": file.to_string_lossy(), "line": 2, "msg": "SC2034: var appears unused", "edited": file.to_string_lossy().to_string()})
        };
        // The first check reports the seven first-sighting faults (unchanged at the merge base: told
        // nowhere, spent) and the seen file's triple (first sighting: told as found). The seven
        // fillers' rows come first and fill the cache; the seen file's row comes last.
        let mut body = String::new();
        for (i, f) in files.iter().take(7).enumerate() {
            body.push_str(&format!("{}\n", row(i as u64 + 1, f)));
        }
        body.push_str(&format!("{}\n", row(100, &files[7])));
        std::fs::write(sd.join(FINDINGS), body).unwrap();
        let mut payload = Map::new();
        payload.insert("session_id".into(), Value::from(sid));
        let mut notes = Vec::new();
        let mut after = Vec::new();
        deliver(&dir, &payload, &mut notes, &mut after);
        let note = notes.join("\n");
        assert!(note.contains("found 1 problem(s)"), "{note}");
        assert!(note.contains("f7.sh:2: SC2034"), "{note}");
        for eff in &after {
            if eff.op == "editcheck_spend" {
                spend(&dir, eff.args["session"].as_str().unwrap(), eff.args["offset"].as_str().unwrap(), &eff.args["held"]);
            }
        }
        // The next check reports the same eight triples: the seven are seen and stand unchanged as
        // at the merge base (told nowhere); the seen file's triple was carried before, and its fault
        // stands on a line the uncommitted change did not touch — judged by its own answer, told as
        // standing before the edit, never as this edit's own. Appended (not overwritten): `seen` is
        // built from the bytes before the cursor, which the first spend advanced past the first batch.
        let mut f = std::fs::OpenOptions::new().append(true).open(sd.join(FINDINGS)).unwrap();
        use std::io::Write;
        for (i, file) in files.iter().take(7).enumerate() {
            writeln!(f, "{}", row(i as u64 + 10, file)).unwrap();
        }
        writeln!(f, "{}", row(101, &files[7])).unwrap();
        drop(f);
        let mut notes2 = Vec::new();
        let mut after2 = Vec::new();
        deliver(&dir, &payload, &mut notes2, &mut after2);
        let note2 = notes2.join("\n");
        assert!(note2.contains("stood before your edit"), "{note2}");
        assert!(!note2.contains("found 1 problem(s)"), "{note2}");
        assert!(!note2.contains("f7.sh:2: SC2034"), "{note2}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropped_stale_finding_forgets_its_verdict_once_per_text_and_file_state() {
        let dir = std::env::temp_dir().join(format!("g5-ec-forget-unit-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let edited = dir.join("edited.rs");
        let other = dir.join("other.rs");
        let edited_bytes = b"fn edited() { broken(); }\n";
        std::fs::write(&edited, edited_bytes).unwrap();
        std::fs::write(&other, b"fn other() {}\n").unwrap();
        // The named file's mtimes are set by hand: the drop bound keys on them, so they must differ on purpose.
        let touch = |path: &Path, secs: u64| {
            std::fs::File::options().write(true).open(path).unwrap().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
        };
        touch(&other, 100);
        let sha = fleetd_infra::crypto::sha256_hex(edited_bytes);
        let command = "check '{file}'";
        let sid = "s-forget";
        let sd = session_dir(&dir, sid);
        std::fs::create_dir_all(&sd).unwrap();

        let run_deliver = |sid: &str| -> (Vec<String>, Vec<ValidatedEffect>) {
            let mut payload = Map::new();
            payload.insert("session_id".into(), Value::from(sid));
            let mut notes = Vec::new();
            let mut after = Vec::new();
            deliver(&dir, &payload, &mut notes, &mut after);
            (notes, after)
        };
        let apply_spend = |after: &[ValidatedEffect]| {
            for eff in after {
                if eff.op == "editcheck_spend" {
                    let s = eff.args.get("session").and_then(Value::as_str).unwrap_or("");
                    let off = eff.args.get("offset").and_then(Value::as_str).unwrap_or("");
                    spend(&dir, s, off, &eff.args["held"]);
                }
            }
        };
        let forget_count = |after: &[ValidatedEffect]| after.iter().filter(|e| e.op == "editcheck_forget").count();
        // The error stands in other.rs, which changed after the run that cached edited's verdict began (since: 1.0).
        let row = |id: u64| {
            serde_json::json!({
                "id": id, "at": 1.0, "since": 1.0, "file": "other.rs", "line": 3,
                "msg": "error E0425: cannot find function broken",
                "edited": edited.to_string_lossy(), "sha256": sha, "command": command,
            })
        };
        let findings = sd.join(FINDINGS);
        std::fs::write(&findings, format!("{}\n", row(1))).unwrap();

        let (notes, after) = run_deliver(sid);
        assert!(notes.is_empty(), "stale row must be dropped: {notes:?}");
        assert_eq!(forget_count(&after), 1, "a dropped row forgets its cached verdict once: {after:?}");
        let forget = after.iter().find(|e| e.op == "editcheck_forget").expect("one forget staged");
        assert_eq!(forget.args.get("command").and_then(Value::as_str), Some(command));
        assert_eq!(forget.args.get("path").and_then(Value::as_str), Some(edited.to_string_lossy().as_ref()));
        assert_eq!(forget.args.get("sha256").and_then(Value::as_str), Some(sha.as_str()));
        apply_spend(&after);

        // The same text dropped again in the same file state asks nothing more: the bound holds.
        std::fs::write(&findings, format!("{}\n{}\n", row(1), row(2))).unwrap();
        let (notes, after) = run_deliver(sid);
        assert!(notes.is_empty(), "second stale row drops too: {notes:?}");
        assert_eq!(forget_count(&after), 0, "same text and file state forgets once only: {after:?}");
        apply_spend(&after);

        // The named file's state moved: a new drop forgets again, so the re-ask can happen.
        std::fs::write(&other, b"fn other() { changed(); }\n").unwrap();
        touch(&other, 200);
        std::fs::write(&findings, format!("{}\n{}\n{}\n", row(1), row(2), row(3))).unwrap();
        let (notes, after) = run_deliver(sid);
        assert!(notes.is_empty(), "third stale row drops too: {notes:?}");
        assert_eq!(forget_count(&after), 1, "a new file state earns one more forget: {after:?}");
        apply_spend(&after);

        // The staged forget reaches the worker: the cached verdict of that text and its judged marker are gone,
        // so the next ask of the same bytes runs the checker once more; another text's verdict stays.
        let (tx, _rx) = channel::<Msg>();
        let mut state = WorkerState {
            pending: BTreeMap::new(),
            in_flight: HashMap::new(),
            gates: HashMap::new(),
            checked: HashMap::new(),
            resting: HashMap::new(),
            stopped: HashMap::new(),
            lost: HashMap::new(),
            content_checked: ContentCache::new(CHECKED_CACHE_CAP, CONTENT_CACHE_MAX_BYTES),
            unchecked_until: HashMap::new(),
            tx,
        };
        let verdict = || CachedVerdict {
            since: SystemTime::UNIX_EPOCH + Duration::from_secs(1),
            findings: vec![("other.rs".to_string(), 3, "error E0425: cannot find function broken".to_string())],
            hints: Vec::new(),
        };
        let ckey = (command.to_string(), edited.clone(), sha.clone());
        state.content_checked.insert(ckey.clone(), verdict(), 128);
        state.checked.insert((command.to_string(), edited.clone()), (SystemTime::UNIX_EPOCH, 10));
        let other_sha = "f".repeat(64);
        state.content_checked.insert((command.to_string(), edited.clone(), other_sha.clone()), verdict(), 128);

        forget_cached(&mut state, command, &edited, &sha);
        assert!(state.content_checked.get(&ckey).is_none(), "the dropped row's verdict must be forgotten");
        assert!(!state.checked.contains_key(&(command.to_string(), edited.clone())), "its judged marker goes with it");
        assert!(
            state.content_checked.get(&(command.to_string(), edited.clone(), other_sha)).is_some(),
            "another text's verdict stays"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deliver_findings_tells_stale_finding_with_clause_when_another_file_edited_after_since() {
        let dir = std::env::temp_dir().join(format!("g5-ec-clause-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let run_deliver = |sid: &str| -> (Vec<String>, Vec<ValidatedEffect>) {
            let mut payload = Map::new();
            payload.insert("session_id".into(), Value::from(sid));
            let mut notes = Vec::new();
            let mut after = Vec::new();
            deliver(&dir, &payload, &mut notes, &mut after);
            (notes, after)
        };

        // Build a checkout with a.rs (the edited file) and b.rs (the other file).
        let checkout = dir.join("co");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::write(checkout.join(".git"), "").unwrap(); // .git marker for checkout detection
        let a_rs = checkout.join("a.rs");
        let b_rs = checkout.join("b.rs");
        std::fs::write(&a_rs, "fn a() {}\n").unwrap();
        std::fs::write(&b_rs, "fn b() {}\n").unwrap();
        let a_bytes = std::fs::read(&a_rs).unwrap();
        let a_sha = fleetd_infra::crypto::sha256_hex(&a_bytes);

        let sid = "s-clause";
        let sd = session_dir(&dir, sid);
        std::fs::create_dir_all(&sd).unwrap();

        // `since` = T. a.rs mtime set to T+1 (after since, triggers the stale arm).
        let since = 1000.0_f64;
        let touch = |path: &Path, secs: f64| {
            std::fs::File::options().write(true).open(path).unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs_f64(secs)).unwrap();
        };
        touch(&a_rs, since + 1.0);

        let row = serde_json::json!({
            "id": 1, "at": since, "since": since, "file": "a.rs", "line": 3,
            "msg": "error E0425: cannot find function foo",
            "edited": a_rs.to_string_lossy(), "sha256": a_sha,
        });
        std::fs::write(sd.join(FINDINGS), format!("{row}\n")).unwrap();

        // Case 1: b.rs edited AFTER since -> clause names b.rs.
        // Record b.rs in EDITED via note_edit (the sweep's own mechanism).
        note_edit(&sd, &b_rs);
        touch(&b_rs, since + 5.0); // mtime after since

        let (notes, after) = run_deliver(sid);
        assert_eq!(notes.len(), 1, "finding must be told: {notes:?}");
        assert!(notes[0].contains("a.rs:3: error E0425"), "must name the finding: {notes:?}");
        assert!(
            notes[0].contains("(checked before your last edit of"),
            "must carry the clause: {notes:?}"
        );
        assert!(
            notes[0].contains(&b_rs.display().to_string()),
            "clause must name b.rs: {notes:?}"
        );
        // Spend to clear the cursor so we can reuse the session dir.
        for eff in &after {
            if eff.op == "editcheck_spend" {
                let s = eff.args.get("session").and_then(Value::as_str).unwrap_or("");
                let off = eff.args.get("offset").and_then(Value::as_str).unwrap_or("");
                spend(&dir, s, off, &eff.args["held"]);
            }
        }

        // Case 2: b.rs edited BEFORE since -> told without clause.
        // Clear EDITED for this session by using a fresh session id.
        let sid2 = "s-clause-before";
        let sd2 = session_dir(&dir, sid2);
        std::fs::create_dir_all(&sd2).unwrap();
        std::fs::write(sd2.join(FINDINGS), format!("{row}\n")).unwrap();
        note_edit(&sd2, &b_rs);
        touch(&b_rs, since - 1.0); // mtime before since

        let mut payload = Map::new();
        payload.insert("session_id".into(), Value::from(sid2));
        let mut notes2 = Vec::new();
        let mut after2 = Vec::new();
        deliver(&dir, &payload, &mut notes2, &mut after2);
        assert_eq!(notes2.len(), 1, "finding must be told: {notes2:?}");
        assert!(notes2[0].contains("a.rs:3: error E0425"), "{notes2:?}");
        assert!(
            !notes2[0].contains("(checked before your last edit of"),
            "no clause when b.rs edited before since: {notes2:?}"
        );

        // Case 3: b.rs in another checkout -> told without clause.
        let other_co = dir.join("other_co");
        std::fs::create_dir_all(&other_co).unwrap();
        std::fs::write(other_co.join(".git"), "").unwrap();
        let b_other = other_co.join("b.rs");
        std::fs::write(&b_other, "fn b_other() {}\n").unwrap();
        touch(&b_other, since + 5.0);

        let sid3 = "s-clause-other";
        let sd3 = session_dir(&dir, sid3);
        std::fs::create_dir_all(&sd3).unwrap();
        std::fs::write(sd3.join(FINDINGS), format!("{row}\n")).unwrap();
        note_edit(&sd3, &b_other); // EDITED records b_other, but it is in a different checkout

        let mut payload = Map::new();
        payload.insert("session_id".into(), Value::from(sid3));
        let mut notes3 = Vec::new();
        let mut after3 = Vec::new();
        deliver(&dir, &payload, &mut notes3, &mut after3);
        assert_eq!(notes3.len(), 1, "finding must be told: {notes3:?}");
        assert!(notes3[0].contains("a.rs:3: error E0425"), "{notes3:?}");
        assert!(
            !notes3[0].contains("(checked before your last edit of"),
            "no clause when b.rs is in another checkout: {notes3:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: false-green: a check thread panic that leaks its slot wedges the seat's gate and leaves later edits unchecked.
    #[test]
    fn freed_slot_returns_when_check_thread_panics() {
        let (tx, rx) = channel::<Msg>();
        let gate = Arc::new(Gate::new(1));
        assert!(gate.try_take());
        let g = Arc::clone(&gate);
        let h = std::thread::spawn(move || {
            run_in_slot("Panic-Seat".into(), g, tx, 1, |_| panic!("simulated check panic"));
        });
        assert!(h.join().is_err(), "closure panic must unwind the check thread");
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Msg::Freed { seat, gate: freed, slots: 1 }) => {
                assert_eq!(seat, "Panic-Seat");
                freed.release();
            }
            other => panic!("panicking check thread must still send Msg::Freed, got {}", other.is_ok()),
        }
        assert_eq!(gate.running.load(Ordering::SeqCst), 0);
        assert!(gate.try_take(), "slot must be reusable after a check thread panic");

        // Closed worker channel fallback: gate still releases directly on unwind.
        let (tx2, rx2) = channel::<Msg>();
        drop(rx2);
        let g2 = Arc::clone(&gate);
        let h2 = std::thread::spawn(move || {
            run_in_slot("Panic-Seat".into(), g2, tx2, 1, |_| panic!("simulated panic on shutdown"));
        });
        assert!(h2.join().is_err());
        assert_eq!(gate.running.load(Ordering::SeqCst), 0, "closed channel fallback must still release gate");
        assert!(gate.try_take());
        gate.release();
    }

    fn idle_state(tx: Sender<Msg>) -> WorkerState {
        WorkerState {
            pending: BTreeMap::new(),
            in_flight: HashMap::new(),
            gates: HashMap::new(),
            checked: HashMap::new(),
            resting: HashMap::new(),
            stopped: HashMap::new(),
            lost: HashMap::new(),
            content_checked: ContentCache::new(CHECKED_CACHE_CAP, CONTENT_CACHE_MAX_BYTES),
            unchecked_until: HashMap::new(),
            tx,
        }
    }

    fn snap_in(dir: &Path) -> Snap {
        Snap {
            suite_hinted: false,
            told: Arc::default(),
            told_elsewhere: Arc::default(),
            seat: "seat-a".into(),
            global_dir: dir.to_path_buf(),
            sd: dir.join("sd"),
            environ: Arc::new(BTreeMap::new()),
            knobs: Knobs {
                command: "true {file}".into(),
                suite_hint: String::new(),
                exts: Vec::new(),
                quiet: Duration::from_millis(1),
                timeout: Duration::from_secs(5),
                max_running: 1,
                ask_again: Duration::from_millis(1),
                ask_again_max: 8,
                sweep_age_s: 86_400.0,
                rest: Duration::from_secs(3600),
                wait_max: 60,
                final_gaps: BTreeSet::new(),
                once_more_gaps: BTreeSet::new(),
                check_slice: String::new(),
                check_slice_policy: fleetd_infra::child::CheckSlicePolicy::from_options(None, None, None, None),
                hint_kinds: BTreeSet::new(),
                skip_roots: Vec::new(),
                sweep_max: 100,
            },
            mix: fleetd_seats::toolmix::Knobs::new(None, None, None),
            content_sha256: None,
            swept: false,
            known: now_epoch(),
        }
    }

    /// danger: stuck: a sweep's many files held an agent's own edits from their check for a quarter of an hour
    #[test]
    fn an_edited_file_takes_a_free_slot_before_swept_files() {
        let (tx, _rx) = channel::<Msg>();
        let mut state = idle_state(tx);
        let dir = PathBuf::from("/nowhere");
        let began = Instant::now();
        for (path, swept, after_ms) in [("swept-late.rs", true, 2), ("edited.rs", false, 3), ("swept-early.rs", true, 1)] {
            let key = Key { global_dir: dir.clone(), session: "s".into(), path: path.into() };
            let mut snap = snap_in(&dir);
            snap.swept = swept;
            let queued = Some(began + Duration::from_millis(after_ms));
            let waiting = Pending { mtime: SystemTime::now(), len: 1, not_before: began, forced: false, attempts: Attempts::default(), queued, blocked_on: None, snap };
            state.pending.insert(key, waiting);
        }
        let turn: Vec<String> = in_turn(&state, |_| true).into_iter().map(|k| k.path).collect();
        assert_eq!(turn, ["edited.rs", "swept-early.rs", "swept-late.rs"]);
    }

    /// danger: false-green: one question about many files calls a file clean whose text changed after it was put
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_changed_after_a_question_about_many_is_asked_again_and_never_clean() {
        let (tx, rx) = channel::<Msg>();
        let mut state = idle_state(tx);
        let dir = std::env::temp_dir().join(format!("g5-ec-many-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        // The checker read other bytes of b, c changed on the disk meanwhile, d has an error, and it says nothing of e.
        let command = "echo asked >> asks; set -- {files}; for f; do case $f in \
            */a.rs) s=$(sha256sum $f | cut -d' ' -f1); r=0;; */b.rs) s=0000; r=0;; */c.rs) echo '// more' >> $f; s=-; r=0;; \
            */d.rs) echo \"$f:1:1 error E0425: no x\"; s=-; r=1;; *) continue;; esac; echo \"file-checked: exit=$r sha256=$s path=$f\"; done; exit 1";
        for name in ["a", "b", "c", "d", "e"] {
            let path = dir.join(format!("{name}.rs"));
            std::fs::write(&path, format!("fn {name}() {{}}\n")).unwrap();
            let meta = std::fs::metadata(&path).unwrap();
            let mut snap = snap_in(&dir);
            (snap.knobs.command, snap.swept) = (command.into(), true);
            let key = Key { global_dir: dir.clone(), session: "s".into(), path: path.to_string_lossy().into_owned() };
            state.pending.insert(key, Pending { mtime: meta.modified().unwrap(), len: meta.len(), not_before: Instant::now(), forced: false, attempts: Attempts::default(), queued: None, blocked_on: None, snap });
        }
        let first = in_turn(&state, |_| true).remove(0);
        fire(&mut state, &first);
        assert!(state.pending.is_empty(), "all go out in one question");
        let name = |path: &Path| path.file_stem().unwrap().to_string_lossy().into_owned();
        let (mut clean, mut errors, mut anew, mut alone) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        loop {
            match rx.recv_timeout(Duration::from_secs(30)).expect("the run ends") {
                Msg::CacheVerdict { path, verdict, .. } if verdict.findings.is_empty() => clean.push(name(&path)),
                Msg::CacheVerdict { path, .. } => errors.push(name(&path)),
                Msg::Schedule { key, .. } => anew.push(name(Path::new(&key.path))),
                Msg::Done { path, again: Some(again), .. } if again.1.alone => alone.push(name(&path)),
                Msg::Freed { .. } => break,
                _ => {}
            }
        }
        assert_eq!((clean, errors, anew, alone), (vec!["a".into()], vec!["d".into()], vec!["b".into(), "c".into()], vec!["e".into()]));
        assert_eq!(std::fs::read_to_string(dir.join("asks")).unwrap(), "asked\n", "one question");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: lost-data: files whose command names no `{files}` used to each pay a check unit; now they share
    /// one, each file's gate slot going back as its own command ends inside it — proven here by a's exit landing
    /// while b still sleeps, and c taking the freed slot before b's verdict arrives.
    #[cfg(target_os = "linux")]
    #[test]
    fn files_without_a_files_question_share_one_unit_and_free_their_slots_as_their_checks_end() {
        let (tx, rx) = channel::<Msg>();
        let mut state = idle_state(tx);
        let dir = std::env::temp_dir().join(format!("g5-ec-each-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let asks = dir.join("asks");
        let command = format!(
            "echo {{file}} >> {}; case {{file}} in */b.rs) sleep 1;; esac; echo done-{{file}}; exit 0",
            asks.display()
        );
        let began = Instant::now();
        for name in ["a", "b", "c"] {
            let path = dir.join(format!("{name}.rs"));
            std::fs::write(&path, format!("fn {name}() {{}}\n")).unwrap();
            let meta = std::fs::metadata(&path).unwrap();
            let mut snap = snap_in(&dir);
            (snap.knobs.command, snap.knobs.max_running) = (command.clone(), 2);
            let key = Key { global_dir: dir.clone(), session: "s".into(), path: path.to_string_lossy().into_owned() };
            state.pending.insert(key, Pending { mtime: meta.modified().unwrap(), len: meta.len(), not_before: began, forced: false, attempts: Attempts::default(), queued: None, blocked_on: None, snap });
        }
        state.gates.insert("seat-a".into(), Arc::new(Gate::new(2)));
        let first = in_turn(&state, |_| true).remove(0);
        fire(&mut state, &first);
        assert_eq!(state.pending.len(), 1, "two slots: a and b go out in the one batch, c waits");
        let sd = dir.join("sd");
        // One script for the batch; a's exit word lands while b's command still sleeps — per-file ends, one unit.
        let split = wait_until(Duration::from_secs(5), || {
            let names: Vec<String> = std::fs::read_dir(&sd).map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
            names.iter().filter(|n| n.starts_with("editcheck-each-") && n.ends_with(".sh")).count() == 1
                && names.iter().any(|n| n.ends_with(".st-0"))
                && !names.iter().any(|n| n.ends_with(".st-1"))
        });
        assert!(split, "a's st-0 must land inside the shared unit while b's st-1 has not");
        // The worker's half of Msg::Freed, done by hand: a's slot goes back, c takes it and finishes before b.
        let mut verdicts = Vec::new();
        let mut fired_c = false;
        let deadline = Instant::now() + Duration::from_secs(30);
        while verdicts.len() < 3 && Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Msg::CacheVerdict { path, .. }) => verdicts.push(path.file_stem().unwrap().to_string_lossy().into_owned()),
                Ok(Msg::Freed { gate: freed, slots, .. }) => {
                    for _ in 0..slots {
                        freed.release();
                    }
                    if !fired_c {
                        fired_c = true;
                        let ck = in_turn(&state, |_| true).remove(0);
                        fire(&mut state, &ck);
                    }
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        let ran = std::fs::read_to_string(&asks).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(fired_c, "a's freed slot must go to the waiting c");
        assert_eq!(verdicts, ["a", "c", "b"], "c's verdict lands while b still sleeps; asks: {ran}");
    }

    /// danger: reached-people: files of one crate waited in a line, each behind a whole check, with the seat's places free
    #[cfg(target_os = "linux")]
    #[test]
    fn checks_of_one_crate_run_side_by_side() {
        let (tx, rx) = channel::<Msg>();
        let mut state = idle_state(tx);
        let dir = std::env::temp_dir().join(format!("g5-ec-one-crate-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        let events = dir.join("events.log");
        // Each check ends only once both have started, or after 3 s: in a line, the first ends alone.
        let command = format!(
            "echo start >> '{0}'; n=0; while [ $(grep -c start '{0}') -lt 2 ] && [ $n -lt 60 ]; do sleep 0.05; n=$((n+1)); done; echo end >> '{0}'",
            events.display()
        );
        for name in ["a", "b"] {
            let path = dir.join(format!("{name}.rs"));
            std::fs::write(&path, format!("fn {name}() {{}}\n")).unwrap();
            let meta = std::fs::metadata(&path).unwrap();
            let mut snap = snap_in(&dir);
            (snap.knobs.command, snap.knobs.max_running) = (command.clone(), 2);
            let key = Key { global_dir: dir.clone(), session: "s".into(), path: path.to_string_lossy().into_owned() };
            state.pending.insert(key, Pending { mtime: meta.modified().unwrap(), len: meta.len(), not_before: Instant::now(), forced: false, attempts: Attempts::default(), queued: None, blocked_on: None, snap });
        }
        for key in in_turn(&state, |_| true) {
            fire(&mut state, &key);
        }
        assert!(state.pending.is_empty(), "two places free: neither file of the crate waits for the other");
        let mut verdicts = 0;
        while verdicts < 2 {
            if let Msg::CacheVerdict { .. } = rx.recv_timeout(Duration::from_secs(15)).expect("both checks answer") {
                verdicts += 1;
            }
        }
        let log = std::fs::read_to_string(&events).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(log, "start\nstart\nend\nend\n", "the two checks overlap");
    }

    /// danger: revert: a stray `.git` in `$HOME` turns loose files into repository checks over the whole home folder
    #[test]
    fn editcheck_skips_home_directory_as_repository_root() {
        let dir = std::env::temp_dir().join(format!("g5-ec-home-root-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        let fake_home = dir.join("fake-home");
        let loose_dir = fake_home.join("private/scratch");
        let sub_repo = fake_home.join("dev/real-repo");
        std::fs::create_dir_all(fake_home.join(".git")).unwrap();
        std::fs::create_dir_all(&loose_dir).unwrap();
        std::fs::create_dir_all(sub_repo.join(".git")).unwrap();
        let loose_file = loose_dir.join("notes.rs");
        let repo_file = sub_repo.join("lib.rs");
        let direct_home_file = fake_home.join("top.rs");
        std::fs::write(&loose_file, "fn a() {}\n").unwrap();
        std::fs::write(&repo_file, "fn b() {}\n").unwrap();
        std::fs::write(&direct_home_file, "fn c() {}\n").unwrap();

        let mut env = BTreeMap::new();
        env.insert("HOME".into(), fake_home.to_string_lossy().into_owned());
        assert!(is_home_repo_file(&loose_file, &env), "loose file under stray $HOME/.git must be skipped");
        assert!(is_home_repo_file(&direct_home_file, &env), "file directly in $HOME must be skipped");
        assert!(!is_home_repo_file(&repo_file, &env), "file inside real sub-repository below $HOME must still check");

        // Verify ready() also drops a home-repo file rather than running a check on it.
        let (tx, _rx) = channel::<Msg>();
        let mut state = idle_state(tx);
        let meta = std::fs::metadata(&loose_file).unwrap();
        let mut snap = snap_in(&dir);
        snap.environ = Arc::new(env);
        let key = Key { global_dir: dir.clone(), session: "s".into(), path: loose_file.to_string_lossy().into_owned() };
        state.pending.insert(key.clone(), Pending { mtime: meta.modified().unwrap(), len: meta.len(), not_before: Instant::now(), forced: false, attempts: Attempts::default(), queued: None, blocked_on: None, snap });
        assert!(ready(&mut state, &key).is_none(), "ready() must refuse to check a file whose repo root is $HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: waited editcheck retries re-read and re-hash the edited file on every busy-gate or cooldown tick
    #[cfg(target_os = "linux")]
    #[test]
    fn editcheck_wait_retries_reuse_sha256_without_rereading_file() {
        let nanos = SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("g5-editcheck-wait-rchar-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let file = dir.join("big.rs");
        let body = format!("fn big() {{\n{}\n}}\n", "    let _x = 1;\n".repeat(16_000));
        assert!(body.len() > 240_000, "fixture must be > 240 KiB, got {}", body.len());
        std::fs::write(&file, &body).unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        let (mtime, len) = (meta.modified().unwrap(), meta.len());

        let (tx, _rx) = channel::<Msg>();
        let mut state = idle_state(tx);
        let gate = Arc::new(Gate::new(1));
        assert!(gate.try_take(), "occupy sole gate slot so fire() defers via Pending::wait");
        state.gates.insert("seat-a".into(), Arc::clone(&gate));

        let key = Key {
            global_dir: dir.clone(),
            session: "sess-a".into(),
            path: file.to_string_lossy().into_owned(),
        };
        let snap = snap_in(&dir);
        state.pending.insert(
            key.clone(),
            Pending {
                mtime,
                len,
                not_before: Instant::now(),
                forced: false,
                attempts: Attempts::default(),
                queued: None,
                blocked_on: None,
                snap,
            },
        );

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..6 {
            fire(&mut state, &key);
        }
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        gate.release();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            delta < (body.len() as u64) + 64 * 1024,
            "6 busy-gate wait retries over {}-byte file read {delta} B (expected 1 read < {} B)",
            body.len(),
            body.len() + 64 * 1024
        );
    }

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=fixture", "-c", "user.email=fixture@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn wait_until(bound: Duration, mut ready: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + bound;
        let (_tx, rx) = channel::<()>();
        loop {
            if ready() {
                return true;
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let _ = rx.recv_timeout(left.min(Duration::from_millis(20)));
        }
    }

    /// danger: false-green: a `new_only` shell sweep gated `from..head` committed files on `lately()`, dropping
    /// files whose ctime preceded the prior sweep before overwriting `head`, so turn-end `Stop` never saw them.
    #[test]
    fn new_only_sweep_keeps_committed_files_even_when_ctime_precedes_last_sweep() {
        let dir = std::env::temp_dir().join(format!("g5-ec-sweep-commit-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("base.rs"), "fn base() {}\n").unwrap();
        git_in(&repo, &["init", "-q"]);
        git_in(&repo, &["add", "-A"]);
        git_in(&repo, &["commit", "-q", "-m", "base"]);
        let base_sha = git_in(&repo, &["rev-parse", "HEAD"]);

        let committed = repo.join("committed.rs");
        std::fs::write(&committed, "fn committed() {}\n").unwrap();
        git_in(&repo, &["add", "-A"]);
        git_in(&repo, &["commit", "-q", "-m", "add committed"]);
        let repo = std::fs::canonicalize(&repo).unwrap();

        // Prior baseline records `base_sha` at a timestamp ahead of `committed.rs`'s ctime, modeling a file edited
        // >1s before the prior sweep and later committed during a shell call.
        let sweep_dir = global.join(".state").join(SWEEP_DIR);
        std::fs::create_dir_all(&sweep_dir).unwrap();
        let base_path = sweep_dir.join(format!("{}.json", fleetd_infra::crypto::sha256_hex(repo.to_string_lossy().as_bytes())));
        let prior_doc = serde_json::json!({"head": base_sha, "at": now_epoch() + 60.0});
        std::fs::write(&base_path, format!("{prior_doc}\n")).unwrap();

        let log = dir.join("runs.log");
        let sid = "s-ec-sweep-commit-new-only";
        let mut snap = snap_in(&global);
        snap.seat = "Sweep-Commit-Seat".into();
        snap.sd = session_dir(&global, sid);
        snap.swept = true;
        snap.knobs.command = format!("printf '%s\\n' \"{{file}}\" >> '{}'", log.display());
        snap.knobs.exts = vec!["rs".into()];
        snap.knobs.ask_again_max = 0;
        snap.knobs.wait_max = 0;

        let mut swept = BTreeSet::new();
        sweep_root(&global, &repo, sid, &snap, 100, true, true, &mut swept);
        let mut stop_payload = Map::new();
        stop_payload.insert("session_id".into(), Value::from(sid));
        flush(&global, &stop_payload);

        let ran = wait_until(Duration::from_secs(2), || {
            std::fs::read_to_string(&log).unwrap_or_default().contains("committed.rs")
        });
        let seen = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ran, "new_only sweep must still schedule committed files in from..head; log={seen:?}");
    }

    /// danger: lost-data: the sweep's per-checkout `git status` cache (goal/12) must serve a quiet burst
    /// from the held answer — one spawn for two sweeps — and must still see a write that lands between them,
    /// or a stale answer quietly drops the file from every check.
    #[test]
    fn sweep_status_cache_serves_a_quiet_burst_and_sees_a_new_write() {
        let dir = std::env::temp_dir().join(format!("g5-ec-sweep-status-cache-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("base.rs"), "fn base() {}\n").unwrap();
        git_in(&repo, &["init", "-q"]);
        git_in(&repo, &["add", "-A"]);
        git_in(&repo, &["commit", "-q", "-m", "base"]);
        let repo = std::fs::canonicalize(&repo).unwrap();

        let log = dir.join("runs.log");
        let sid = "s-ec-sweep-status-cache";
        let mut snap = snap_in(&global);
        snap.seat = "Sweep-Status-Seat".into();
        snap.sd = session_dir(&global, sid);
        snap.swept = true;
        snap.knobs.command = format!("printf '%s\\n' \"{{file}}\" >> '{}'", log.display());
        snap.knobs.exts = vec!["rs".into()];
        snap.knobs.max_running = 4;
        snap.knobs.ask_again_max = 0;
        snap.knobs.wait_max = 0;

        std::fs::write(repo.join("first.rs"), "fn first() {}\n").unwrap();
        let horizon = |repo: &Path| {
            SWEEP_STATUS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(repo)
                .map(|entry| (entry.changed_after_ns, entry.out.to_string()))
        };

        let mut swept = BTreeSet::new();
        sweep_root(&global, &repo, sid, &snap, 100, true, false, &mut swept);
        let first = horizon(&repo).expect("the first sweep fills the status cache");
        assert!(first.1.contains("first.rs"), "held answer must name the dirty file: {:?}", first.1);

        // A second forced sweep on the untouched worktree: a fresh spawn would re-store a later horizon.
        let mut swept = BTreeSet::new();
        sweep_root(&global, &repo, sid, &snap, 100, true, false, &mut swept);
        let second = horizon(&repo).expect("the cache entry survives the second sweep");
        assert_eq!(first.0, second.0, "a quiet burst must reuse the held status, not respawn");
        assert_eq!(first.1, second.1);

        // A write between sweeps is exactly what the horizon exists to see.
        std::fs::write(repo.join("second.rs"), "fn second() {}\n").unwrap();
        let mut swept = BTreeSet::new();
        sweep_root(&global, &repo, sid, &snap, 100, true, false, &mut swept);
        let third = horizon(&repo).expect("the cache entry survives the third sweep");
        assert!(third.0 > first.0, "a worktree write must force a fresh status");
        assert!(third.1.contains("second.rs"), "the fresh answer must name the new file: {:?}", third.1);

        let mut stop_payload = Map::new();
        stop_payload.insert("session_id".into(), Value::from(sid));
        flush(&global, &stop_payload);
        let ran = wait_until(Duration::from_secs(2), || {
            std::fs::read_to_string(&log).unwrap_or_default().contains("second.rs")
        });
        let seen = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ran, "the post-write sweep must schedule the new file; log={seen:?}");
    }

    /// danger: false-green: a helper's cwd is its seat dir rather than its claimed checkout; if a shell sweep is
    /// skipped by the 20s interval or a full line, turn-end `sweep(..., true)` must still sweep `EDITED` checkouts.
    #[test]
    fn turn_end_sweep_also_sweeps_edited_checkouts_outside_cwd() {
        let dir = std::env::temp_dir().join(format!("g5-ec-sweep-edited-stop-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let seat_dir = dir.join("seat");
        let wt = dir.join("wt");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&seat_dir).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join("a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(wt.join("b.rs"), "fn b() {}\n").unwrap();
        git_in(&wt, &["init", "-q"]);
        git_in(&wt, &["add", "-A"]);
        git_in(&wt, &["commit", "-q", "-m", "base"]);
        let head_sha = git_in(&wt, &["rev-parse", "HEAD"]);
        let wt = std::fs::canonicalize(&wt).unwrap();

        let log = dir.join("runs.log");
        let mut settings = BTreeMap::new();
        settings.insert("edit_check.command".into(), serde_json::json!(format!("printf '%s\\n' \"{{file}}\" >> '{}'", log.display())));
        settings.insert("edit_check.extensions".into(), serde_json::json!(["rs"]));
        settings.insert("edit_check.max_running".into(), serde_json::json!(2));
        settings.insert("edit_check.ask_again_max".into(), serde_json::json!(0));
        settings.insert("fleetd.check_slice".into(), serde_json::json!(""));
        let ov = EditCheckOverrides { quiet: Some(0.01), timeout: Some(10.0), ..Default::default() };

        let mut environ = BTreeMap::new();
        environ.insert("FLEET_CHAT_NAME".into(), "Sweep-Helper-Stop-Seat".into());
        environ.insert("PWD".into(), seat_dir.to_string_lossy().into_owned());

        let sid = "s-ec-sweep-edited-stop";
        let file_a = wt.join("a.rs");
        std::fs::write(&file_a, "fn a() { 1; }\n").unwrap();
        let mut write_payload = Map::new();
        write_payload.insert("session_id".into(), Value::from(sid));
        write_payload.insert("cwd".into(), Value::from(seat_dir.to_string_lossy().into_owned()));
        write_payload.insert("tool_name".into(), Value::from("Write"));
        write_payload.insert("tool_input".into(), serde_json::json!({"file_path": file_a.to_string_lossy()}));
        observe_with(&global, &global, &settings, &environ, &write_payload, ov);
        assert!(
            wait_until(Duration::from_secs(3), || {
                std::fs::read_to_string(&log).unwrap_or_default().contains("a.rs")
            }),
            "initial edit-tool write must run and record EDITED"
        );

        // Simulate a recent sweep baseline (<20s ago) that would throttle a non-forced shell sweep.
        let sweep_dir = global.join(".state").join(SWEEP_DIR);
        std::fs::create_dir_all(&sweep_dir).unwrap();
        let base_path = sweep_dir.join(format!("{}.json", fleetd_infra::crypto::sha256_hex(wt.to_string_lossy().as_bytes())));
        std::fs::write(&base_path, format!("{}\n", serde_json::json!({"head": head_sha, "at": now_epoch()}))).unwrap();

        // A shell script modifies b.rs inside the edited worktree while cwd/PWD remain at seat_dir.
        std::fs::write(wt.join("b.rs"), "fn b() { 2; }\n").unwrap();
        let mut stop_payload = Map::new();
        stop_payload.insert("session_id".into(), Value::from(sid));
        stop_payload.insert("cwd".into(), Value::from(seat_dir.to_string_lossy().into_owned()));
        sweep_with(&global, &global, &settings, &environ, &stop_payload, true, ov);
        flush(&global, &stop_payload);

        let ran = wait_until(Duration::from_secs(2), || {
            std::fs::read_to_string(&log).unwrap_or_default().contains("b.rs")
        });
        let seen = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ran, "turn-end sweep must also sweep EDITED checkouts outside cwd/PWD; log={seen:?}");
    }

    /// danger: stuck: a single panic or dead worker in `sweep_edited` previously left its `OnceLock` sender
    /// permanently disconnected, killing host-wide shell sweeps until daemon restart.
    #[test]
    fn sweep_line_survives_worker_panic_and_respawns_after_disconnect() {
        type Job = (bool, Sender<&'static str>);
        fn run_job((should_panic, done): Job) {
            if should_panic {
                panic!("simulated sweep panic");
            }
            let _ = done.send("ok");
        }

        let line = SweepLine::new(run_job);
        let (tx1, _rx1) = channel();
        let (tx2, rx2) = channel();
        line.enqueue((true, tx1));
        line.enqueue((false, tx2));
        assert_eq!(
            rx2.recv_timeout(Duration::from_secs(2)),
            Ok("ok"),
            "worker must stay alive after a panicking job"
        );

        let (dead_tx, dead_rx) = std::sync::mpsc::sync_channel::<Job>(1);
        drop(dead_rx);
        *line.tx.lock().unwrap() = Some(dead_tx);
        let (tx3, rx3) = channel();
        line.enqueue((false, tx3));
        assert_eq!(
            rx3.recv_timeout(Duration::from_secs(2)),
            Ok("ok"),
            "disconnected sender must respawn worker and run the job"
        );
    }

    fn ec_tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("g5-ec-{tag}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ec_notes(dir: &Path, sid: &str) -> (Vec<String>, Vec<ValidatedEffect>) {
        let (mut notes, mut after) = (Vec::new(), Vec::new());
        deliver(dir, serde_json::json!({"session_id": sid, "hook_event_name": "PostToolUse", "tool_name": "Read"}).as_object().unwrap(), &mut notes, &mut after);
        (notes, after)
    }

    #[cfg(target_os = "linux")]
    fn ec_drain(state: &mut WorkerState, rx: &Receiver<Msg>) {
        loop {
            let msg = rx.recv_timeout(Duration::from_secs(30)).expect("check finishes");
            let done = matches!(msg, Msg::Freed { .. });
            handle_msg(state, msg);
            if done { break; }
        }
    }

    /// danger: reached-people: ended-helper ownership survives restart/cap-eviction for late checks and resumes,
    /// and oversized helper findings (> FINDINGS_MAX * 4) evict from parent's editcheck-ended.json.
    #[test]
    fn ended_helper_state_survives_restart_and_evicts_oversized() {
        let dir = ec_tmp("ended-persist");
        let stop = |sid: &str, agent: &str| crate::settle::Settlement {
            call_id: format!("SubagentStop:{sid}:{agent}"), event: crate::Event::SubagentStop,
            payload: serde_json::json!({"session_id": sid, "agent_id": agent}).as_object().cloned().unwrap().into(),
            action: String::new(), stderr: String::new(), exit: 0, denied: false, at: 0.0, after: Vec::new(),
            friction: Default::default(), chat_name: None, chat_dir: None, canonical: None, held_notes: Vec::new(),
        };
        let owed = |p: &Path| fleetd_infra::fs::read_regular(&p.join(OWED_HELPERS)).ok()
            .and_then(|b| serde_json::from_slice::<Map<String, Value>>(&b).ok()).unwrap_or_default();

        let (pa, pb, pc) = (session_dir(&dir, "s-a"), session_dir(&dir, "s-b"), session_dir(&dir, "s-c"));
        let (ha, hb, hc) = (session_dir(&dir, &owner_key("s-a", "h-late")), session_dir(&dir, &owner_key("s-b", "h-res")), session_dir(&dir, &owner_key("s-c", "h-big")));
        settle_stop(&dir, &stop("s-a", "h-late"));
        let (fa, fb) = (dir.join("late.rs"), dir.join("res.rs"));
        std::fs::write(&fb, "fn r() {}\n").unwrap();
        append_findings(&hb, &[(fb.to_string_lossy().into(), 3, "error E1: res".into())], &fb, file_sha256(&fb).as_deref(), "check '{file}'", SystemTime::now());
        settle_stop(&dir, &stop("s-b", "h-res"));
        std::fs::create_dir_all(&hc).unwrap();
        std::fs::write(hc.join(FINDINGS), "{\"file\":\"/gone/a.rs\",\"line\":1,\"msg\":\"e\"}\n").unwrap();
        settle_stop(&dir, &stop("s-c", "h-big"));
        std::fs::OpenOptions::new().write(true).open(hc.join(FINDINGS)).unwrap().set_len(FINDINGS_MAX * 4 + 1024).unwrap();
        for n in 0..=EDITS_CAP { settle_stop(&dir, &stop("s-churn", &format!("c-{n}"))); }

        std::fs::write(&fa, "fn l() {}\n").unwrap();
        append_findings(&ha, &[(fa.to_string_lossy().into(), 7, "error E1: late".into())], &fa, file_sha256(&fa).as_deref(), "check '{file}'", SystemTime::now());
        assert!(owed(&pa).contains_key("h-late") && ec_notes(&dir, "s-a").0.iter().any(|n| n.contains("h-late") && n.contains("late.rs:7")));
        deliver(&dir, serde_json::json!({"session_id": "s-b", "agent_id": "h-res", "hook_event_name": "PreToolUse", "tool_name": "Edit", "tool_input": {"file_path": fb.to_string_lossy()}}).as_object().unwrap(), &mut Vec::new(), &mut Vec::new());
        assert!(!owed(&pb).contains_key("h-res"));
        let _ = ec_notes(&dir, "s-c");
        assert!(!owed(&pc).contains_key("h-big") && !pc.join(OWED_HELPERS).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: lost-data: staggered parallel spends never duplicate or drop held rows, and failed held-row append leaves DELIVERED unchanged.
    #[test]
    fn staggered_and_failed_spend_with_held_rows_never_duplicates_or_loses() {
        let dir = ec_tmp("spend-cure");
        let cur = |sd: &Path| fleetd_infra::fs::read_regular(&sd.join(DELIVERED)).ok().and_then(|b| String::from_utf8(b).ok()?.trim().parse::<u64>().ok()).unwrap_or(0);
        let row = |n: usize| format!("{}\n", serde_json::json!({"file": "/gone/a.rs", "line": n, "msg": format!("error E9: row {n};")}));
        let apply = |after: &[ValidatedEffect]| for e in after.iter().filter(|e| e.op == "editcheck_spend") {
            spend(&dir, e.args["session"].as_str().unwrap(), e.args["offset"].as_str().unwrap(), &e.args["held"]);
        };

        let sd1 = session_dir(&dir, "s-stag");
        std::fs::create_dir_all(&sd1).unwrap();
        std::fs::write(sd1.join(FINDINGS), (1..=25).map(&row).collect::<String>()).unwrap();
        let (_, a1) = ec_notes(&dir, "s-stag");
        { use std::io::Write; std::fs::OpenOptions::new().append(true).open(sd1.join(FINDINGS)).unwrap().write_all(row(26).as_bytes()).unwrap(); }
        let (_, a2) = ec_notes(&dir, "s-stag");
        apply(&a1);
        apply(&a2);
        assert_eq!(std::fs::read_to_string(sd1.join(FINDINGS)).unwrap()[cur(&sd1) as usize..].lines().count(), 6);
        let (n3, a3) = ec_notes(&dir, "s-stag");
        apply(&a3);
        let joined = n3.join("\n");
        for n in 21..=26 { assert_eq!(joined.matches(&format!("row {n};")).count(), 1, "{joined}"); }
        assert!(ec_notes(&dir, "s-stag").0.is_empty());

        let sd2 = session_dir(&dir, "s-fail");
        std::fs::create_dir_all(&sd2).unwrap();
        let (fp, bak) = (sd2.join(FINDINGS), sd2.join("findings.bak"));
        std::fs::write(&fp, (1..=22).map(&row).collect::<String>()).unwrap();
        let (_, af) = ec_notes(&dir, "s-fail");
        std::fs::rename(&fp, &bak).unwrap();
        std::fs::create_dir(&fp).unwrap();
        apply(&af);
        assert_eq!(cur(&sd2), 0);
        std::fs::remove_dir(&fp).unwrap();
        std::fs::rename(&bak, &fp).unwrap();
        apply(&af);
        let nf = ec_notes(&dir, "s-fail").0.join("\n");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(nf.contains("row 21;") && nf.contains("row 22;"));
    }

    /// danger: reached-people: an unsettled ask_again retry tells a foreign finding once (re-telling only if changed) and never leaks it into CachedVerdict.
    #[test]
    fn foreign_finding_beside_unsettled_gap_is_told_once_and_not_cached_as_own_verdict() {
        let dir = ec_tmp("foreign-retry");
        let (edited, other, runs_log) = (dir.join("edited.rs"), dir.join("other.rs"), dir.join("runs.log"));
        std::fs::write(&edited, "fn edited() {}\n").unwrap();
        std::fs::write(&other, "fn other() { broken(); }\n").unwrap();
        let (mtime, len) = { let m = std::fs::metadata(&edited).unwrap(); (m.modified().unwrap(), m.len()) };
        let (tx, rx) = channel::<Msg>();
        let mut state = idle_state(tx);
        let mut snap = snap_in(&dir);
        snap.knobs.command = format!("echo r >> '{0}'; n=$(wc -l < '{0}'); if [ \"$n\" -le 3 ]; then printf '%s:5:1 error E0425: foreign boom\\ngap: check-warming\\n' '{1}'; exit 1; fi; exit 0", runs_log.display(), other.display());
        let key = Key { global_dir: dir.clone(), session: "s-foreign".into(), path: edited.to_string_lossy().into_owned() };
        state.pending.insert(key.clone(), Pending { mtime, len, not_before: Instant::now(), forced: false, attempts: Attempts::default(), queued: None, blocked_on: None, snap });
        let drain = |state: &mut WorkerState| -> (Option<(Attempts, Snap)>, Option<CachedVerdict>) {
            let (mut again_out, mut cached_out) = (None, None);
            loop {
                match rx.recv_timeout(Duration::from_secs(15)).expect("check finishes") {
                    Msg::Done { command, path, flight_id, again, .. } => { let _ = take_in_flight(state, &command, &path, flight_id); if let Some(a) = again { again_out = Some((a.1, a.2)); } }
                    Msg::CacheVerdict { verdict, .. } => cached_out = Some(verdict),
                    Msg::Freed { gate, slots, .. } => { for _ in 0..slots { gate.release(); } return (again_out, cached_out); }
                    _ => {}
                }
            }
        };
        let rows = |sd: &Path| std::fs::read_to_string(sd.join(FINDINGS)).unwrap_or_default().lines().count();

        fire(&mut state, &key);
        let (a1, s1) = drain(&mut state).0.expect("run 1");
        assert_eq!(rows(&s1.sd), 1);
        assert!(Pending::later(&mut state, key.clone(), mtime, len, Instant::now(), a1, s1));
        fire(&mut state, &key);
        let (a2, s2) = drain(&mut state).0.expect("run 2");
        assert_eq!(rows(&s2.sd), 1);
        std::fs::OpenOptions::new().write(true).open(&other).unwrap().set_modified(std::fs::metadata(&other).unwrap().modified().unwrap() + Duration::from_secs(5)).unwrap();
        assert!(Pending::later(&mut state, key.clone(), mtime, len, Instant::now(), a2, s2));
        fire(&mut state, &key);
        let (a3, s3) = drain(&mut state).0.expect("run 3");
        assert_eq!(rows(&s3.sd), 2);
        assert!(Pending::later(&mut state, key.clone(), mtime, len, Instant::now(), a3, s3));
        fire(&mut state, &key);
        let cached = drain(&mut state).1.expect("clean cache");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(cached.findings.is_empty(), "{:?}", cached.findings);
    }

    // danger: lost-data: in-flight coalescing dedups same-meta runs across sessions and serializes newer meta without overlap.
    #[cfg(target_os = "linux")]
    #[test]
    fn inflight_coalesces_same_meta_across_sessions_and_serializes_new_meta() {
        let dir = ec_tmp("inflight");
        let (file, runs, events, started, release, seen) = (dir.join("f.rs"), dir.join("runs.log"), dir.join("events.log"), dir.join("started"), dir.join("release"), dir.join("seen"));
        std::fs::write(&file, "fn v1() {}\n").unwrap();
        let (m1, l1) = { let m = std::fs::metadata(&file).unwrap(); (m.modified().unwrap(), m.len()) };
        let cmd = format!(
            "echo start >> '{0}'; n=$(wc -l < '{1}' 2>/dev/null || echo 0); echo r >> '{1}'; \
             if [ \"$n\" -eq 0 ]; then touch '{2}'; i=0; while [ ! -f '{3}' ] && [ $i -lt 200 ]; do sleep 0.02; i=$((i+1)); done; fi; \
             cat '{{file}}' > '{4}'; echo end >> '{0}'; printf '%s:1:1 error E0425: boom\\n' '{{file}}'; exit 1",
            events.display(), runs.display(), started.display(), release.display(), seen.display()
        );
        let mk = |sid: &str, seat: &str, swept: bool| { let mut s = snap_in(&dir); (s.sd, s.seat, s.knobs.command, s.knobs.max_running, s.swept) = (session_dir(&dir, sid), seat.into(), cmd.clone(), 4, swept); s };
        let (tx, rx) = channel::<Msg>();
        let mut state = idle_state(tx);
        let key = |sid: &str| Key { global_dir: dir.clone(), session: sid.into(), path: file.to_string_lossy().into_owned() };
        let pend = |m, l, snap| Pending { mtime: m, len: l, not_before: Instant::now(), forced: false, attempts: Attempts::default(), queued: None, blocked_on: None, snap };

        state.pending.insert(key("sa"), pend(m1, l1, mk("sa", "seat-a", false)));
        fire(&mut state, &key("sa"));
        assert!(wait_until(Duration::from_secs(30), || started.exists()));
        for (sid, seat) in [("sa", "seat-a"), ("sb", "seat-b")] { state.pending.insert(key(sid), pend(m1, l1, mk(sid, seat, true))); fire(&mut state, &key(sid)); }
        assert!(state.gates["seat-a"].running.load(Ordering::SeqCst) == 1 && !state.gates.contains_key("seat-b"));
        std::fs::write(&release, "go\n").unwrap();
        ec_drain(&mut state, &rx);
        assert!(std::fs::read_to_string(&runs).unwrap().lines().count() == 1 && ec_notes(&dir, "sa").0.iter().any(|n| n.contains("boom")) && ec_notes(&dir, "sb").0.iter().any(|n| n.contains("boom")));

        for f in [&started, &release, &runs, &events] { let _ = std::fs::remove_file(f); }
        state.checked.clear();
        state.content_checked = ContentCache::new(CHECKED_CACHE_CAP, CONTENT_CACHE_MAX_BYTES);
        state.pending.insert(key("sa"), pend(m1, l1, mk("sa", "seat-a", false)));
        fire(&mut state, &key("sa"));
        assert!(wait_until(Duration::from_secs(30), || started.exists()));
        std::fs::write(&file, "fn v2_longer() {}\n").unwrap();
        std::fs::OpenOptions::new().write(true).open(&file).unwrap().set_modified(m1 + Duration::from_secs(2)).unwrap();
        let (m2, l2) = { let m = std::fs::metadata(&file).unwrap(); (m.modified().unwrap(), m.len()) };
        state.pending.insert(key("sa"), pend(m2, l2, mk("sa", "seat-a", false)));
        fire(&mut state, &key("sa"));
        assert!(state.pending[&key("sa")].blocked_on.is_some());
        std::fs::write(&release, "go\n").unwrap();
        ec_drain(&mut state, &rx);
        assert!(state.pending[&key("sa")].blocked_on.is_none());
        fire(&mut state, &key("sa"));
        ec_drain(&mut state, &rx);
        assert_eq!(std::fs::read_to_string(&events).unwrap(), "start\nend\nstart\nend\n");
        assert!(std::fs::read_to_string(&seen).unwrap().contains("v2_longer"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: lost-data: if an in-flight check fails or panics, `in_flight` must clear so future checks run.
    #[cfg(target_os = "linux")]
    #[test]
    fn inflight_cleanup_after_failure_and_panic_allows_subsequent_run() {
        let dir = ec_tmp("inflight-err");
        let (file, runs) = (dir.join("flaky.rs"), dir.join("runs.log"));
        std::fs::write(&file, "fn flaky() {}\n").unwrap();
        let (mtime, len) = { let m = std::fs::metadata(&file).unwrap(); (m.modified().unwrap(), m.len()) };
        let cmd = format!("echo r >> '{0}'; n=$(wc -l < '{0}'); if [ \"$n\" -eq 1 ]; then exit 1; fi; printf '%s:2:1 error E0425: ok-after\\n' '{{file}}'; exit 1", runs.display());
        let (tx, rx) = channel::<Msg>();
        let mut state = idle_state(tx.clone());
        let key = Key { global_dir: dir.clone(), session: "s-err".into(), path: file.to_string_lossy().into_owned() };
        let mk = || { let mut s = snap_in(&dir); (s.sd, s.knobs.command, s.knobs.max_running) = (session_dir(&dir, "s-err"), cmd.clone(), 2); s };
        let pend = || Pending { mtime, len, not_before: Instant::now(), forced: false, attempts: Attempts::default(), queued: None, blocked_on: None, snap: mk() };

        state.pending.insert(key.clone(), pend());
        fire(&mut state, &key);
        ec_drain(&mut state, &rx);
        assert!(state.in_flight.is_empty());
        let ck = (cmd.clone(), file.clone());
        state.in_flight.insert(ck.clone(), InFlight { id: 77, mtime, len, sha256: None, leader: (dir.clone(), "other".into()), asked: (Attempts::default(), mk()), waiters: vec![(key.clone(), mk())] });
        assert!(std::thread::spawn(move || { let _g = FlightGuard { flights: vec![(ck.0, ck.1, 77)], tx }; panic!("boom"); }).join().is_err());
        handle_msg(&mut state, rx.recv_timeout(Duration::from_secs(30)).expect("FlightEnded"));
        assert!(state.in_flight.is_empty() && state.pending.contains_key(&key));
        fire(&mut state, &key);
        ec_drain(&mut state, &rx);
        assert!(std::fs::read_to_string(&runs).unwrap_or_default().lines().count() == 2 && std::fs::read_to_string(session_dir(&dir, "s-err").join(FINDINGS)).unwrap_or_default().contains("ok-after"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: lost-data: caching session-filtered `tell_hint` output must not drop raw hints for coalesced waiters or cache hits.
    #[cfg(target_os = "linux")]
    #[test]
    fn cached_and_coalesced_hints_survive_leader_already_heard_or_hints_off() {
        let dir = ec_tmp("hint-coal");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let (file, started, release) = (dir.join("h.rs"), dir.join("started"), dir.join("release"));
        std::fs::write(&file, "fn alpha() {}\n").unwrap();
        let (m1, l1) = { let m = std::fs::metadata(&file).unwrap(); (m.modified().unwrap(), m.len()) };
        let cmd = format!("touch '{0}'; i=0; while [ ! -f '{1}' ] && [ $i -lt 200 ]; do sleep 0.02; i=$((i+1)); done; printf '%s:1: hint: circle: h now needs b\\n' '{{file}}'; exit 0", started.display(), release.display());
        let mk = |sid: &str, seat: &str| { let mut s = snap_in(&dir); (s.sd, s.seat, s.knobs.command, s.knobs.max_running) = (session_dir(&dir, sid), seat.into(), cmd.clone(), 4); s.knobs.hint_kinds = ["circle".into()].into_iter().collect(); s };
        let (tx, rx) = channel::<Msg>();
        let mut state = idle_state(tx);
        let key = |sid: &str| Key { global_dir: dir.clone(), session: sid.into(), path: file.to_string_lossy().into_owned() };
        let pend = |m, snap| Pending { mtime: m, len: l1, not_before: Instant::now(), forced: false, attempts: Attempts::default(), queued: None, blocked_on: None, snap };

        rewrite_hint_state(&session_dir(&dir, "sa"), |st| { st.seen.push((file.to_string_lossy().into_owned(), "circle".into(), "h now needs b".into())); true });
        state.pending.insert(key("sa"), pend(m1, mk("sa", "seat-a")));
        fire(&mut state, &key("sa"));
        assert!(wait_until(Duration::from_secs(30), || started.exists()));
        state.pending.insert(key("sb"), pend(m1, mk("sb", "seat-b")));
        fire(&mut state, &key("sb"));
        std::fs::write(&release, "go\n").unwrap();
        ec_drain(&mut state, &rx);
        let m2 = m1 + Duration::from_secs(5);
        std::fs::OpenOptions::new().write(true).open(&file).unwrap().set_modified(m2).unwrap();
        state.pending.insert(key("sc"), pend(m2, mk("sc", "seat-c")));
        fire(&mut state, &key("sc"));
        assert!(ec_notes(&dir, "sa").0.is_empty() && ec_notes(&dir, "sb").0.iter().any(|n| n.contains("h now needs b")) && ec_notes(&dir, "sc").0.iter().any(|n| n.contains("h now needs b")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_second_lane_on_a_file_hears_of_the_first_once_and_nothing_after_it_landed() {
        let dir = ec_tmp("other-lane");
        let (main, a, b) = (dir.join("main"), dir.join("a"), dir.join("b"));
        std::fs::create_dir_all(&main).unwrap();
        git_in(&main, &["init", "-q", "-b", "main"]);
        std::fs::write(main.join("f.rs"), "fn f() {}\n").unwrap();
        git_in(&main, &["add", "f.rs"]);
        git_in(&main, &["commit", "-qm", "one"]);
        git_in(&main, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git_in(&main, &["worktree", "add", "-q", "-b", "lane/a", a.to_str().unwrap()]);
        git_in(&main, &["worktree", "add", "-q", "-b", "lane/b", b.to_str().unwrap()]);
        std::fs::write(a.join("f.rs"), "fn f() { a() }\n").unwrap();
        record_checked_at(&dir, "seat-a", &a.join("f.rs"), None, "clean", None, None, None, now_epoch() as u64, 14, 1 << 20);

        let (tx, rx) = channel::<Msg>();
        let mut state = idle_state(tx);
        let mut edit = |sid: &str, text: &str| {
            let file = b.join("f.rs");
            std::fs::write(&file, text).unwrap();
            let meta = std::fs::metadata(&file).unwrap();
            let mut snap = snap_in(&dir);
            (snap.sd, snap.seat) = (session_dir(&dir, sid), "seat-b".into());
            let key = Key { global_dir: dir.clone(), session: sid.into(), path: file.to_string_lossy().into_owned() };
            state.pending.insert(key.clone(), Pending { mtime: meta.modified().unwrap(), len: meta.len(), not_before: Instant::now(), forced: false, attempts: Attempts::default(), queued: None, blocked_on: None, snap });
            fire(&mut state, &key);
            ec_drain(&mut state, &rx);
            let (notes, after) = ec_notes(&dir, sid);
            // The production harness applies the delivery effects after a read; do the same so `seen` records the
            // told hint and the next edit of the same file and lane is silent.
            for eff in after.iter().filter(|e| e.op == "editcheck_hint_spend") {
                spend_hint(&dir, eff.args["session"].as_str().unwrap_or(sid), eff.args["offset"].as_str().unwrap_or("0"), eff.args.get("told").unwrap_or(&serde_json::Value::Null));
            }
            notes.join("\n")
        };
        let first = edit("sb", "fn f() { b() }\n");
        assert!(first.contains("seat-a") && first.contains("lane/a"), "who and which lane: {first:?}");
        let again = edit("sb", "fn f() { bb() }\n");
        assert!(!again.contains("seat-a"), "once per file and lane: {again:?}");
        git_in(&a, &["commit", "-qam", "two"]);
        git_in(&main, &["update-ref", "refs/remotes/origin/main", "lane/a"]);
        let landed = edit("sc", "fn f() { c() }\n");
        assert!(!landed.contains("seat-a"), "a landed lane is no other hand: {landed:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The other lane's row is for a DIFFERENT file than the one being edited: the relative paths differ, so no note.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_second_lane_on_a_different_file_hears_nothing() {
        let dir = ec_tmp("other-lane-different");
        let (main, a, b) = (dir.join("main"), dir.join("a"), dir.join("b"));
        std::fs::create_dir_all(&main).unwrap();
        git_in(&main, &["init", "-q", "-b", "main"]);
        std::fs::write(main.join("f.rs"), "fn f() {}\n").unwrap();
        std::fs::write(main.join("g.rs"), "fn g() {}\n").unwrap();
        git_in(&main, &["add", "f.rs", "g.rs"]);
        git_in(&main, &["commit", "-qm", "one"]);
        git_in(&main, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git_in(&main, &["worktree", "add", "-q", "-b", "lane/a", a.to_str().unwrap()]);
        git_in(&main, &["worktree", "add", "-q", "-b", "lane/b", b.to_str().unwrap()]);
        // seat-a's unlanded edit is on g.rs, NOT f.rs.
        std::fs::write(a.join("g.rs"), "fn g() { a() }\n").unwrap();
        record_checked_at(&dir, "seat-a", &a.join("g.rs"), None, "clean", None, None, None, now_epoch() as u64, 14, 1 << 20);

        let (tx, rx) = channel::<Msg>();
        let mut state = idle_state(tx);
        // seat-b edits f.rs; seat-a's row is for g.rs, so the relative paths differ and no note is owed.
        let file = b.join("f.rs");
        std::fs::write(&file, "fn f() { b() }\n").unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        let mut snap = snap_in(&dir);
        (snap.sd, snap.seat) = (session_dir(&dir, "sd"), "seat-b".into());
        let key = Key { global_dir: dir.clone(), session: "sd".into(), path: file.to_string_lossy().into_owned() };
        state.pending.insert(key.clone(), Pending { mtime: meta.modified().unwrap(), len: meta.len(), not_before: Instant::now(), forced: false, attempts: Attempts::default(), queued: None, blocked_on: None, snap });
        fire(&mut state, &key);
        ec_drain(&mut state, &rx);
        let heard = ec_notes(&dir, "sd").0.join("\n");
        assert!(!heard.contains("seat-a"), "a different file is no other hand: {heard:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: lost-data: a waiting same-file twin hint survives both copies shifting down together and drops when one copy is removed.
    #[test]
    fn waiting_same_file_twin_survives_shifted_lines_and_drops_when_deduplicated() {
        let dir = ec_tmp("samefile-twin");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let (dup, block) = (dir.join("dup.rs"), "fn body() {\n    work();\n}\n");
        std::fs::write(&dup, format!("{block}\n{block}")).unwrap();
        let mut snap = snap_in(&dir);
        (snap.sd, snap.knobs.hint_kinds) = (session_dir(&dir, "s-sf"), ["twin".into()].into_iter().collect());
        keep_hints(&snap, &[(dup.to_string_lossy().into_owned(), 5, "twin".into(), "lines 5 to 7 stand already at dup.rs lines 1 to 3. Next: use that one, or move it where both reach it".into())], &dup, &dir);
        let pad = "// pad\n".repeat(10);
        std::fs::write(&dup, format!("{pad}{block}\n{block}")).unwrap();
        let told = tell_hint(&snap, &[], &dup, &dir, None);
        let parsed = crate::twice::Told::read(&told[0].3).expect("twin wording");
        std::fs::write(&dup, format!("{pad}{block}")).unwrap();
        let after = tell_hint(&snap, &[], &dup, &dir, None);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(told.len() == 1 && parsed.here.0 != parsed.there.from && after.is_empty());
    }

    // danger: lost-data: heard hints left behind in `waiting` must not evict older unheard waiting hints past HINTS_ACTIVE_CAP.
    #[test]
    fn spend_hint_prunes_waiting_so_heard_entries_never_evict_unheard_waiting_hints() {
        let dir = ec_tmp("wait-prune");
        let (sid, target) = ("s-prune", dir.join("target.rs"));
        let mut snap = snap_in(&dir);
        (snap.sd, snap.knobs.hint_kinds) = (session_dir(&dir, sid), ["circle".into()].into_iter().collect());
        std::fs::write(&target, "use crate::cycle_target;\n").unwrap();
        keep_hints(&snap, &[(target.to_string_lossy().into_owned(), 1, "circle".into(), "target needs b".into())], &target, &dir);
        for i in 0..(HINTS_ACTIVE_CAP + 4) {
            let (f, msg) = (dir.join(format!("other_{i}.rs")), format!("other_{i} needs x"));
            std::fs::write(&f, format!("use crate::m_{i};\n")).unwrap();
            assert_eq!(tell_hint(&snap, &[(f.to_string_lossy().into_owned(), 1, "circle".into(), msg.clone())], &f, &dir, None).len(), 1);
            spend_hint(&dir, sid, &((i + 1) as u64).to_string(), &serde_json::json!({"file": f.to_string_lossy(), "line": 1, "kind": "circle", "words": msg, "subject": msg, "seat": snap.seat}));
        }
        let surviving = tell_hint(&snap, &[], &target, &dir, None);
        assert!(surviving.len() == 1 && surviving[0].3 == "target needs b");
        // A change of allowed kinds before the next clean run applies to queued hints too.
        snap.knobs.hint_kinds = ["bug".into()].into_iter().collect();
        let bug = (target.to_string_lossy().into_owned(), 1, "bug".into(), "check target".into());
        let replay = tell_hint(&snap, std::slice::from_ref(&bug), &target, &dir, None);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(replay, vec![bug], "a disabled waiting circle must not displace a fresh allowed hint");
    }

#[test]
fn prove_16048_two_gone_danger_tests_of_one_file_are_each_heard_once() {
    let dir = std::env::temp_dir().join(format!("g5-ec-prove16048-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let sd = session_dir(&dir, "s-two");
    std::fs::create_dir_all(&sd).unwrap();
    let row = |id: u64, t: &str| serde_json::json!({"id": id, "at": now_epoch(), "file": "a_test.go", "line": 1, "msg": format!("{t} guards a named danger and is gone")}).to_string() + "\n";
    let mut findings = String::new();
    let mut told = Vec::new();
    for edit in 0..3 {
        findings.push_str(&(row(edit * 2, "TestOne") + &row(edit * 2 + 1, "TestTwo")));
        std::fs::write(sd.join(FINDINGS), &findings).unwrap();
        let mut payload = Map::new();
        payload.insert("session_id".into(), Value::from("s-two"));
        let (mut notes, mut after) = (Vec::new(), Vec::new());
        deliver(&dir, &payload, &mut notes, &mut after);
        for eff in after.iter().filter(|e| e.op == "editcheck_spend") {
            spend(&dir, "s-two", eff.args["offset"].as_str().unwrap(), &eff.args["held"]);
        }
        told.push(notes);
    }
    assert!(told[1].is_empty() && told[2].is_empty(), "told again at later edits: {told:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
