use super::*;

#[cfg(test)]
mod pkill_reach_security_tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::ErrorKind;
    use std::sync::Arc;
    use crate::friction::{count_friction_passes, evict_index_paths, index_ckpt_path, TestIndexCache, FRICTION_TAIL_MAX_BYTES};
    use super::door::{is_heard, read_skill_automatic};
    use super::pkill::parse_pkill_argv;
    use crate::facts::{CallFactHost, FactCaps, LiveFactContext, Scalars};
    use crate::host::FactHost;
    use crate::Event;

    fn make_host() -> CallFactHost {
        let dir = std::env::temp_dir();
        let scalars = Scalars::from_payload_with_seat(Event::PreToolUse, &Map::new(), None);
        CallFactHost::with_live_readers(Arc::new(LiveFactContext::new(
            dir.clone(),
            dir,
            scalars,
            Map::new(),
            BTreeMap::new(),
            Arc::new(BTreeMap::new()),
            Arc::new(FactCaps::default()),
            None,
        )))
    }

    /// The front keeps the seat register in its own state root (`<global>/fleetd-front/seats`), while the hook engine's
    /// `state_root` is its claims journal root (`<global>/.state/hooks`). A pane-woken vendor seat still owes no waiter
    /// there: red before the cure, `chat.beacon` read the hook root, found no record, and held the Stop for a waiter.
    #[test]
    fn beacon_pane_woken_reads_the_front_register_not_the_hooks_state_root() {
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let tmp = std::env::temp_dir().join(format!("fleetd-hooks-beacon-front-register-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let global = tmp.join("global");
        let hooks_state = global.join(".state/hooks");
        let front = global.join("fleetd-front");
        let chat = global.join("chat");
        let seat = format!("pane-front-{}", std::process::id());
        fs::create_dir_all(&hooks_state).unwrap();
        fs::create_dir_all(front.join("seats")).unwrap();
        fs::create_dir_all(&chat).unwrap();
        fs::write(chat.join(".roster.json"), json!({ seat.clone(): { "session": "sess-pane-front" } }).to_string()).unwrap();
        let front_register = fleetd_seats::record::Register::new(front.join("seats"), global.join("seats")).with_global_dir(global.clone());
        let mut record = Map::new();
        record.insert("harness".to_owned(), json!("vendor-cli"));
        record.insert("cli".to_owned(), json!("devin"));
        record.insert("family".to_owned(), json!("devin"));
        fleetd_seats::record::put_map(&front_register, &seat, &mut record).unwrap();
        let payload = Map::from_iter([
            ("session_id".to_owned(), json!("sess-pane-front")),
            ("hook_event_name".to_owned(), json!("Stop")),
        ]);
        let environ = BTreeMap::from([
            ("FLEET_CHAT_NAME".to_owned(), seat.clone()),
            ("FLEET_CHAT_ROOM".to_owned(), "main".to_owned()),
            ("FLEET_CHAT_DIR".to_owned(), chat.display().to_string()),
        ]);
        let scalars = Scalars::from_payload_with_seat(Event::Stop, &payload, Some(&seat));
        let fallback = Arc::new(OnceLock::new());
        fallback.set(front.clone()).unwrap();
        let ctx = LiveFactContext::new(
            global,
            hooks_state,
            scalars,
            payload,
            environ,
            BTreeMap::new(),
            FactCaps::default(),
            None,
        )
        .with_fallback_root(fallback);
        let answer = read_chat_beacon_with(&ctx, &fleetd_seats::census::RealProc::default()).expect("chat.beacon answers");
        assert_eq!(answer["hold"], Value::Null, "a pane-woken vendor seat owes no waiter: {answer}");
        assert!(answer.get("latch").is_none(), "an exempt seat moves no beacon latch: {answer}");
        let _ = fs::remove_dir_all(&tmp);
    }

    struct PkillProbeChild {
        child: std::process::Child,
    }

    impl PkillProbeChild {
        /// Spawn a deterministic child owned by our euid whose `/proc/<pid>/cmdline` starts with `/`
        /// and contains `token`, with zero grandchildren and guaranteed cleanup on drop.
        fn spawn(token: &str) -> Self {
            let child = Command::new("/bin/sh")
                .args(["-c", "read -r _", token])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn /bin/sh pkill probe child");
            Self { child }
        }
    }

    impl Drop for PkillProbeChild {
        fn drop(&mut self) {
            let _ = self.child.stdin.take();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn pkill_reach_matches_ere_patterns() {
        let mut host = make_host();
        let tok = "pkillreachprobeere";
        let _probe = PkillProbeChild::spawn(tok);
        let bracket = format!("[{}]{}", &tok[..1], &tok[1..]);
        let alt = format!("(definitely-no-such-alt|{tok})");
        for argv in [
            json!(["-f", ".+"]),
            json!(["-f", ".*"]),
            json!(["-f", "[a-z]+"]),
            json!(["-f", "[[:alpha:]]+"]),
            json!(["-f", "^/"]),
            json!(["-f", bracket]),
            json!(["-f", alt]),
            json!(["-x", ".+"]),
        ] {
            let got = host.read("pkill.reach", &argv).expect("pkill.reach");
            assert!(
                got.as_u64().is_some_and(|n| n >= 1),
                "ERE bypass: pkill.reach({argv}) returned {got}, expected >= 1"
            );
        }
        let none = host
            .read("pkill.reach", &json!(["-f", "definitely-no-such-proc-p1-6-sentinel"]))
            .expect("sentinel");
        assert_eq!(none, json!(0));
        let bad = host.read("pkill.reach", &json!(["-f", "[unclosed"])).expect("bad ere");
        assert_eq!(bad, Value::Null);
    }

    #[test]
    fn pkill_reach_parses_long_and_bundled_flags_and_selectors() {
        let mut host = make_host();
        let euid = current_euid().expect("euid").to_string();
        let tok = "pkillreachprobeflags";
        let _probe = PkillProbeChild::spawn(tok);
        let upper = tok.to_ascii_uppercase();
        for argv in [
            json!(["--full", ".+"]),
            json!(["--fu", ".+"]),
            json!(["--ful", tok]),
            json!(["--ignore-case", "-f", upper]),
            json!(["--exact", ".+"]),
            json!(["-9f", ".+"]),
            json!(["-f9", ".+"]),
            json!(["-if", upper]),
            json!(["-xf", ".+"]),
            json!(["-fu", euid, ".+"]),
            json!(["-e", "-f", ".+"]),
            json!(["--echo", "-f", ".+"]),
            json!(["--signal", "9", "-f", ".+"]),
            json!(["--signal=TERM", "-f", ".+"]),
            json!(["-f", ".+", "--"]),
            json!(["-f", ".+", "--euid", euid]),
            json!(["-f", ".+", "--signal", "9"]),
            json!(["-v", "definitely-no-such-proc-p1-6-sentinel"]),
            json!(["--inverse", "definitely-no-such-proc-p1-6-sentinel"]),
            json!(["-u", euid]),
            json!(["--euid", euid]),
            json!([format!("--euid={euid}")]),
        ] {
            let got = host.read("pkill.reach", &argv).expect("pkill.reach");
            assert!(
                got.as_u64().is_some_and(|n| n >= 1),
                "flag/selector bypass: pkill.reach({argv}) returned {got}, expected >= 1"
            );
        }
        let newest = host.read("pkill.reach", &json!(["--newest", "-f", ".+"])).expect("newest");
        assert_eq!(newest, json!(1));
        let oldest = host.read("pkill.reach", &json!(["--oldest", "-f", ".+"])).expect("oldest");
        assert_eq!(oldest, json!(1));
        let non_str = host.read("pkill.reach", &json!(["-f", 123]));
        assert!(non_str.is_err(), "non-string argv element must fail closed, got {non_str:?}");
    }

    #[test]
    fn hang_timeout_cure_teeth_lane_dirty_bounds_stalling_git() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::mpsc;

        struct StubCleanup {
            tmp: PathBuf,
            pid_file: PathBuf,
            dead: bool,
        }
        impl Drop for StubCleanup {
            fn drop(&mut self) {
                if !self.dead {
                    if let Ok(pid) = fs::read_to_string(&self.pid_file) {
                        let trimmed = pid.trim();
                        if !trimmed.is_empty() {
                            let _ = Command::new("kill").args(["-9", trimmed]).status();
                        }
                    }
                }
                let _ = fs::remove_dir_all(&self.tmp);
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "fleetd-hooks-hang-lane-dirty-sentinel-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let global_dir = tmp.join("global");
        let wt_dir = tmp.join("wt-lane-dirty-sentinel");
        fs::create_dir_all(global_dir.join(".state/lanes")).unwrap();
        fs::create_dir_all(&wt_dir).unwrap();
        fs::write(
            global_dir.join(".state/lanes/ledger.json"),
            json!([{"agent": "test-lane", "worktree": wt_dir.to_string_lossy()}]).to_string(),
        )
        .unwrap();

        let bin_dir = tmp.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let pid_file = tmp.join("git.pid");
        let mut cleanup = StubCleanup { tmp: tmp.clone(), pid_file: pid_file.clone(), dead: false };
        let git_stub = bin_dir.join("git");
        fs::write(
            &git_stub,
            format!(
                "#!/bin/sh\n\
                 echo $$ > '{}'\n\
                 exec sleep 60\n",
                pid_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&git_stub, fs::Permissions::from_mode(0o755)).unwrap();

        let payload = Map::new();
        let scalars = crate::facts::Scalars::from_payload_with_seat(crate::Event::Stop, &payload, payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
        let ctx = LiveFactContext::new(
            global_dir.clone(),
            global_dir,
            scalars,
            payload,
            BTreeMap::new(),
            BTreeMap::new(),
            crate::facts::FactCaps::default(),
            None,
        );

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(read_lane_dirty_with_git(&ctx, &json!("test-lane"), &git_stub));
        });
        let res = rx
            .recv_timeout(crate::testwait::patience())
            .expect("lane.dirty live fact hung on stalling git");
        let pid = crate::testwait::until("git stub pid recorded", || {
            fs::read_to_string(&pid_file).ok().and_then(|t| t.trim().parse::<i32>().ok())
        });
        crate::testwait::until("stalled git killed", || {
            !u32::try_from(pid).ok().is_some_and(|u| {
                matches!(
                    fleetd_infra::proc::process_state_and_starttime(u),
                    Ok((ref s, _)) if !matches!(s.as_str(), "Z" | "X")
                )
            })
        });
        cleanup.dead = true;
        let val = res.expect("lane.dirty must resolve cleanly on timeout");
        assert_eq!(val, json!({"dirty": 0, "dirty_files": null}));
    }

    struct DirtyGitBed {
        tmp: PathBuf,
        global_dir: PathBuf,
        log: PathBuf,
        stub: PathBuf,
    }
    impl DirtyGitBed {
        fn new(tag: &str, repos: &[(&str, &str)]) -> (Self, Vec<PathBuf>) {
            use std::os::unix::fs::PermissionsExt;
            let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
            let tmp = std::env::temp_dir().join(format!("fleetd-hooks-lane-dirty-{tag}-{}-{nanos}", std::process::id()));
            let _ = fs::remove_dir_all(&tmp);
            let global_dir = tmp.join("global");
            fs::create_dir_all(global_dir.join(".state/lanes")).unwrap();
            let mut dirs = Vec::new();
            let mut ledger = Vec::new();
            for &(agent, name) in repos {
                let d = tmp.join(name);
                fs::create_dir_all(&d).unwrap();
                Self::git(&d, &["init", "-q"]);
                ledger.push(json!({"agent": agent, "worktree": d.to_string_lossy()}));
                dirs.push(d);
            }
            fs::write(global_dir.join(".state/lanes/ledger.json"), Value::Array(ledger).to_string()).unwrap();
            let real = String::from_utf8(Command::new("sh").args(["-c", "command -v git"]).output().unwrap().stdout).unwrap();
            let log = tmp.join("launches.log");
            let stub = tmp.join("git-counting");
            fs::write(&stub, format!("#!/bin/sh\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n", log.display(), real.trim())).unwrap();
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
            (Self { tmp, global_dir, log, stub }, dirs)
        }
        fn git(at: &Path, args: &[&str]) {
            let ok = Command::new("git").arg("-C").arg(at).args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com")
                .status().is_ok_and(|s| s.success());
            assert!(ok, "git {args:?} in {}", at.display());
        }
        fn launches(&self) -> usize {
            fs::read_to_string(&self.log).unwrap_or_default().lines().count()
        }
        fn read(&self, args: Value, settings: BTreeMap<String, Value>) -> Value {
            let payload = Map::new();
            let ctx = LiveFactContext::new(
                self.global_dir.clone(), self.global_dir.clone(),
                crate::facts::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, None),
                payload, BTreeMap::new(), settings, crate::facts::FactCaps::default(), None,
            );
            read_lane_dirty_with_git(&ctx, &args, &self.stub).expect("lane.dirty answers")
        }
    }
    impl Drop for DirtyGitBed {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.tmp); }
    }

    #[test]
    fn lane_dirty_two_reads_of_an_unchanged_worktree_run_git_once() {
        let (bed, dirs) = DirtyGitBed::new("snap", &[("lane-snap", "repo"), ("lane-fresh", "fresh")]);
        let repo = &dirs[0];
        fs::write(repo.join("a.txt"), "a\n").unwrap();
        DirtyGitBed::git(repo, &["add", "a.txt"]);
        DirtyGitBed::git(repo, &["commit", "-q", "-m", "a"]);
        fs::write(repo.join("dirty.txt"), "d\n").unwrap();

        for _ in 0..2 {
            assert_eq!(bed.read(json!("lane-snap"), BTreeMap::new())["dirty"], json!(1), "one untracked file");
        }
        assert_eq!(bed.launches(), 1, "two reads of an unchanged worktree run git once, not once per call");
        DirtyGitBed::git(repo, &["add", "dirty.txt"]);
        DirtyGitBed::git(repo, &["commit", "-q", "-m", "d"]);
        assert_eq!(bed.read(json!("lane-snap"), BTreeMap::new())["dirty"], json!(0), "a moved HEAD reads git again");
        assert_eq!(bed.launches(), 2);
        if let Some(snap) = dirty_snapshots().lock().unwrap().get_mut(repo.to_str().unwrap()) {
            snap.at -= std::time::Duration::from_secs(61);
        }
        bed.read(json!("lane-snap"), BTreeMap::new());
        assert_eq!(bed.launches(), 3, "the 60s dirty snapshot TTL bounds how long a snapshot answers");
        fs::write(repo.join("later.txt"), "l\n").unwrap();
        DirtyGitBed::git(repo, &["add", "later.txt"]);
        let off = BTreeMap::from([("fleetd.request_spawn".to_owned(), json!(false))]);
        assert_eq!(bed.read(json!("lane-snap"), off.clone())["dirty"], json!(0), "the last snapshot answers while the switch is off");
        assert_eq!(bed.read(json!("lane-fresh"), off), json!({"dirty": 0, "dirty_files": null}), "no snapshot reads unknown");
        assert_eq!(bed.launches(), 3, "fleetd.request_spawn off starts no git");
    }

    #[test]
    fn lane_dirty_fresh_clean_never_trusts_cached_clean_but_keeps_cached_dirty() {
        let (bed, dirs) = DirtyGitBed::new("fresh", &[("lane-fc", "repo")]);
        let repo = &dirs[0];
        fs::write(repo.join("a.txt"), "a\n").unwrap();
        DirtyGitBed::git(repo, &["add", "a.txt"]);
        DirtyGitBed::git(repo, &["commit", "-q", "-m", "a"]);
        assert_eq!(bed.read(json!({"agent": "lane-fc", "fresh_clean": true}), BTreeMap::new())["dirty"], json!(0));
        assert_eq!(bed.launches(), 1);
        let off = BTreeMap::from([("fleetd.request_spawn".to_owned(), json!(false))]);
        assert_eq!(bed.read(json!({"agent": "lane-fc", "fresh_clean": true}), off), json!({"dirty": 0, "dirty_files": null}));
        assert_eq!(bed.launches(), 1);
        fs::write(repo.join("wip.rs"), "// wip\n").unwrap();
        assert_eq!(bed.read(json!({"agent": "lane-fc", "fresh_clean": true}), BTreeMap::new())["dirty"], json!(1));
        assert_eq!(bed.launches(), 2);
        assert_eq!(bed.read(json!({"agent": "lane-fc", "fresh_clean": true}), BTreeMap::new())["dirty"], json!(1));
        assert_eq!(bed.launches(), 2);
    }
    #[test]
    fn read_tail_string_refuses_fifo_nonblocking_and_bounds_bytes_read() {
        use std::sync::mpsc;

        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let tmp = std::env::temp_dir().join(format!("fleetd-hooks-tail-read-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let fifo = tmp.join("transcript.fifo");
        let ok = Command::new("mkfifo").arg(&fifo).status().is_ok_and(|s| s.success());
        assert!(ok, "mkfifo failed for {}", fifo.display());

        // FIFO with no writer must fail immediately with InvalidInput instead of blocking on open().
        let (tx, rx) = mpsc::channel();
        let fifo_read = fifo.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(read_tail_string(&fifo_read, 64));
        });
        let res = rx.recv_timeout(Duration::from_millis(500));
        if res.is_err() {
            let _ = OpenOptions::new().write(true).open(&fifo);
        }
        let _ = handle.join();
        let err = res
            .expect("read_tail_string hung on FIFO instead of opening nonblocking")
            .expect_err("read_tail_string must refuse FIFO");
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "FIFO refusal must be InvalidInput, got: {err:?}");

        // Non-regular directory is also refused.
        let dir_err = read_tail_string(&tmp, 64).expect_err("read_tail_string must refuse directory");
        assert_eq!(dir_err.kind(), ErrorKind::InvalidInput, "dir refusal must be InvalidInput, got: {dir_err:?}");

        // Bytes read are strictly bounded by tail_bytes even when metadata().len() == 0 (e.g. /proc/self/maps).
        let proc_maps = Path::new("/proc/self/maps");
        if proc_maps.exists() {
            let got = read_tail_string(proc_maps, 64).expect("bounded read of /proc/self/maps");
            assert!(
                got.len() <= 64,
                "read_tail_string exceeded tail_bytes=64 on zero-stat-size file: got {} bytes",
                got.len()
            );
        }

        // Control: normal regular file tail keeps lines after the first newline.
        let reg = tmp.join("regular.jsonl");
        fs::write(&reg, "first-line-dropped\nsecond-line-kept\n").unwrap();
        let tail = read_tail_string(&reg, 24).expect("regular file tail");
        assert_eq!(tail, "second-line-kept\n");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn friction_passes_follows_appends_without_rereading_prefix() {
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let tmp = std::env::temp_dir().join(format!("fleetd-hooks-friction-follow-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".state")).unwrap();
        let live = tmp.join(".state/friction.jsonl");
        let mut body = String::new();
        let pad = "p".repeat(256);
        for i in 0..2000 {
            let row = json!({
                "guard": if i % 100 == 0 { "fable_spawn" } else { "other_guard" },
                "reason": if i % 100 == 0 { "bypass" } else { "noise" },
                "ts": "2026-12-12T12:00:00Z",
                "pad": pad,
            });
            body.push_str(&row.to_string());
            body.push('\n');
        }
        fs::write(&live, &body).unwrap();
        let now = fleetd_infra::time::strict_ts_epoch("2026-12-12T12:05:00Z").unwrap();
        let first = count_friction_passes(&tmp, "fable_spawn", "bypass", 3600, now, 7, FRICTION_TAIL_MAX_BYTES).unwrap();
        assert_eq!(first, 20);

        let rchar = || -> u64 {
            fs::read_to_string("/proc/thread-self/io")
                .ok()
                .and_then(|s| s.lines().find_map(|l| l.strip_prefix("rchar:")?.trim().parse().ok()))
                .unwrap_or(0)
        };
        let b0 = rchar();
        let second = count_friction_passes(&tmp, "fable_spawn", "bypass", 3600, now, 7, FRICTION_TAIL_MAX_BYTES).unwrap();
        let b1 = rchar();
        assert_eq!(second, 20);
        assert!(b1.saturating_sub(b0) < 32 * 1024, "warm friction.passes must not re-read prefix: delta={}", b1.saturating_sub(b0));

        use std::io::Write;
        let mut f = OpenOptions::new().append(true).open(&live).unwrap();
        writeln!(f, "{}", json!({"guard": "fable_spawn", "reason": "bypass", "ts": "2026-12-12T12:01:00Z"})).unwrap();
        drop(f);
        let b2 = rchar();
        let third = count_friction_passes(&tmp, "fable_spawn", "bypass", 3600, now, 7, FRICTION_TAIL_MAX_BYTES).unwrap();
        let b3 = rchar();
        assert_eq!(third, 21);
        assert!(b3.saturating_sub(b2) < 32 * 1024, "append friction.passes must read O(change): delta={}", b3.saturating_sub(b2));
        let _ = fs::remove_dir_all(&tmp);
    }
    #[test]
    fn a_cold_restart_resumes_friction_counts_from_each_generations_checkpoint() {
        use std::io::Write as _;
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let tmp = std::env::temp_dir().join(format!("fleetd-hooks-friction-resume-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".state")).unwrap();
        let (live, dated) = (tmp.join(".state/friction.jsonl"), tmp.join(".state/friction.jsonl.2026-12-11"));
        let pad = "p".repeat(200);
        let rows = |day: &str, n: usize| {
            let mut body = String::new();
            for i in 0..n {
                let hit = i % 100 == 0;
                body.push_str(&json!({
                    "guard": if hit { "fable_spawn" } else { "other_guard" },
                    "reason": if hit { "bypass" } else { "noise" },
                    "ts": format!("{day}T12:00:00Z"),
                    "pad": pad,
                }).to_string());
                body.push('\n');
            }
            body
        };
        let live_body = rows("2026-12-12", 2000);
        let dated_body = rows("2026-12-11", 1500);
        fs::write(&live, &live_body).unwrap();
        fs::write(&dated, &dated_body).unwrap();
        let corpus = live_body.len() as u64 + dated_body.len() as u64;
        let now = fleetd_infra::time::strict_ts_epoch("2026-12-12T13:05:00Z").unwrap();
        let window = 2 * 86400;
        let rchar = || fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let forget = || evict_index_paths(&[live.as_path(), dated.as_path()]);

        // First cold read folds both generations whole and checkpoints each in friction-fold/.
        let r0 = rchar();
        let first = count_friction_passes(&tmp, "fable_spawn", "bypass", window, now, 7, FRICTION_TAIL_MAX_BYTES).unwrap();
        let whole = rchar().saturating_sub(r0);
        assert_eq!(first, 35);
        assert!(whole >= corpus, "the first cold read folds the corpus whole: {whole} of {corpus} B");
        for path in [&live, &dated] {
            let ckpt = index_ckpt_path(path).expect("ckpt path");
            assert!(ckpt.is_file(), "a cold fold checkpoints {} for the next start", path.display());
        }

        // Restart resumes every generation from its checkpoint without re-reading the corpus.
        forget();
        let r1 = rchar();
        let second = count_friction_passes(&tmp, "fable_spawn", "bypass", window, now, 7, FRICTION_TAIL_MAX_BYTES).unwrap();
        let reread = rchar().saturating_sub(r1);
        assert_eq!(second, 35, "the resumed index answers what the whole-read index answered");
        assert!(reread * 10 < corpus, "a cold restart read {reread} of {corpus} B: the corpus again");

        // Rows appended to one generation fold forward from its checkpoint cursor.
        let mut f = OpenOptions::new().append(true).open(&live).unwrap();
        writeln!(f, "{}", json!({"guard": "fable_spawn", "reason": "bypass", "ts": "2026-12-12T12:30:00Z", "pad": pad})).unwrap();
        drop(f);
        forget();
        let r2 = rchar();
        let third = count_friction_passes(&tmp, "fable_spawn", "bypass", window, now, 7, FRICTION_TAIL_MAX_BYTES).unwrap();
        let tail_read = rchar().saturating_sub(r2);
        assert_eq!(third, 36);
        assert!(tail_read < corpus / 10, "the append folded forward reads proofs and new rows only: {tail_read} B of {corpus}");

        // A truncated generation resets alone while the untouched generation resumes from checkpoint.
        let cut: String = dated_body.lines().take(500).map(|l| format!("{l}\n")).collect();
        fs::write(&dated, &cut).unwrap();
        forget();
        let r3 = rchar();
        let fourth = count_friction_passes(&tmp, "fable_spawn", "bypass", window, now, 7, FRICTION_TAIL_MAX_BYTES).unwrap();
        let reread = rchar().saturating_sub(r3);
        assert_eq!(fourth, 26, "15 hits of 1500 rows, cut to the first 500 rows keeps 5 hits: {fourth}");
        assert!(reread >= cut.len() as u64, "the truncated generation is read whole: {reread} of {} B", cut.len());
        assert!(reread < cut.len() as u64 + corpus / 10, "only the truncated generation is read whole: {reread} B");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn the_friction_index_stays_under_its_one_limit_while_every_count_stays_whole() {
        use std::io::Write as _;
        let tmp = std::env::temp_dir().join(format!("fleetd-hooks-friction-limit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let now = fleetd_infra::time::strict_ts_epoch("2026-12-12T12:05:00Z").unwrap();
        let row = |guard: &str, reason: &str| format!("{}\n", json!({"guard": guard, "reason": reason, "ts": "2026-12-12T12:00:00Z"}));
        let grow = |path: &Path, reasons: usize| {
            let mut f = OpenOptions::new().create(true).append(true).open(path).unwrap();
            for i in 0..reasons {
                f.write_all(row("noise", &format!("reason-{i:05}")).as_bytes()).unwrap();
            }
            f.write_all(row("fable-spawn", "bypass").as_bytes()).unwrap();
        };
        let (live, day) = (tmp.join("friction.jsonl"), tmp.join("friction.jsonl.2026-12-11"));
        let limit = 64 << 10;
        let index = TestIndexCache::default();
        let count = |path: &Path, want: i64| {
            assert_eq!(index.count(path, "fable-spawn", "bypass", now - 3600.0, now, limit).unwrap(), want, "{}", path.display());
            assert!(index.bytes() <= limit, "the index holds {} bytes over its one limit of {limit}", index.bytes());
        };
        grow(&day, 100);
        grow(&live, 100);
        count(&day, 1);
        count(&live, 1);
        assert_eq!(index.paths().len(), 2, "an index under its limit keeps every file");
        grow(&live, 500);
        count(&live, 2);
        assert_eq!(index.paths(), vec![live.clone()], "the least recently read file is dropped first");
        count(&day, 1);
        grow(&live, 4000);
        count(&live, 3);
        count(&live, 3);
        let _ = fs::remove_dir_all(&tmp);
    }
    #[test]
    fn g2_read_tail_string_caches_at_rest_and_slides_on_append() {
        use std::io::Write as _;
        let tmp = std::env::temp_dir().join(format!("fleetd-hooks-g2-tailstr-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("agent-sub.jsonl");
        let pad = "s".repeat(250);
        {
            let mut f = fs::File::create(&path).unwrap();
            for i in 0..1000 {
                writeln!(f, "{}", json!({"type": "assistant", "seq": i, "pad": pad})).unwrap();
            }
        }
        let window = 65_536u64;
        let cold = read_tail_string(&path, window).expect("cold tail");
        assert!(cold.contains("\"seq\":999"));

        // 5 repeat at-rest calls must hit transcript_tail cache (bounded tiny verify, not 5 * 64 KiB = 320 KiB).
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            let hit = read_tail_string(&path, window).expect("warm tail");
            assert_eq!(hit, cold);
        }
        let rest_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            rest_rchar < 16 << 10,
            "5 repeat read_tail_string calls must read < 16 KiB (not 320 KiB), got {rest_rchar}"
        );

        // 5 small appends must advance incrementally instead of re-reading 5 * 64 KiB = 320 KiB.
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for i in 1000..1005 {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(f, "{}", json!({"type": "assistant", "seq": i, "msg": "next"})).unwrap();
            drop(f);
            let got = read_tail_string(&path, window).expect("append tail");
            assert!(got.contains(&format!("\"seq\":{i}")));
        }
        let append_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert!(
            append_rchar < 48 << 10,
            "5 small appends in read_tail_string must read < 48 KiB (not 320 KiB), got {append_rchar}"
        );

        // Rotate/replace inode must refresh immediately.
        let rep = tmp.join("agent-sub.tmp");
        fs::write(&rep, "{\"type\":\"assistant\",\"seq\":8888}\n").unwrap();
        fs::rename(&rep, &path).unwrap();
        let rotated = read_tail_string(&path, window).expect("rotated tail");
        assert!(rotated.contains("\"seq\":8888"));
        assert!(!rotated.contains("\"seq\":1004"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_skill_automatic_fails_closed_on_symlink_directory_and_invalid_utf8() {
        use std::os::unix::fs::symlink;
        let nanos = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let tmp = std::env::temp_dir().join(format!(
            "fleetd-hooks-skill-auto-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let global = tmp.join("global");
        let home = tmp.join("home");
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(home.join(".claude/skills/sym-skill")).unwrap();
        fs::create_dir_all(home.join(".claude/skills/dir-skill/SKILL.md")).unwrap();
        fs::create_dir_all(home.join(".claude/skills/bad-utf8")).unwrap();
        fs::create_dir_all(home.join(".claude/skills/ok-auto")).unwrap();
        fs::create_dir_all(home.join(".claude/skills/ok-manual")).unwrap();

        let outside = tmp.join("outside.md");
        fs::write(&outside, "---\nname: sym-skill\n---\nbody\n").unwrap();
        symlink(&outside, home.join(".claude/skills/sym-skill/SKILL.md")).unwrap();
        fs::write(
            home.join(".claude/skills/bad-utf8/SKILL.md"),
            [0xffu8, 0xfe, 0xfd],
        )
        .unwrap();
        fs::write(
            home.join(".claude/skills/ok-auto/SKILL.md"),
            "---\nname: ok-auto\n---\nbody\n",
        )
        .unwrap();
        fs::write(
            home.join(".claude/skills/ok-manual/SKILL.md"),
            "---\nname: ok-manual\nautomatic: false\n---\nbody\n",
        )
        .unwrap();

        let environ = BTreeMap::from([("HOME".to_owned(), home.display().to_string())]);
        let payload = Map::new();
        let scalars = Scalars::from_payload_with_seat(Event::PreToolUse, &payload, None);
        let ctx = LiveFactContext::new(
            global.clone(),
            global,
            scalars,
            payload,
            environ,
            BTreeMap::new(),
            FactCaps::default(),
            None,
        );

        assert!(
            read_skill_automatic(&ctx, &json!("sym-skill")).is_err(),
            "symlink SKILL.md must fail closed"
        );
        assert!(
            read_skill_automatic(&ctx, &json!("dir-skill")).is_err(),
            "directory SKILL.md must fail closed"
        );
        assert!(
            read_skill_automatic(&ctx, &json!("bad-utf8")).is_err(),
            "invalid UTF-8 SKILL.md must fail closed"
        );
        assert_eq!(
            read_skill_automatic(&ctx, &json!("absent-skill")).unwrap(),
            Value::Bool(false)
        );
        assert_eq!(
            read_skill_automatic(&ctx, &json!("ok-auto")).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            read_skill_automatic(&ctx, &json!("ok-manual")).unwrap(),
            Value::Bool(false)
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn current_euid_matches_infra_effective_uid() {
        let want = fleetd_infra::peer::effective_uid();
        assert_eq!(current_euid(), Some(want));
        let mut host = make_host();
        assert_eq!(
            host.read("pkill.euid", &Value::Null).unwrap(),
            Value::String(want.to_string())
        );
    }

    #[test]
    fn caller_lineage_euid_and_zero_pgrp_sid_use_cross_platform_infra() {
        let self_pid = std::process::id() as i32;
        let lineage = caller_lineage(Some(self_pid));
        let arr = lineage.as_array().expect("caller_lineage returns array");
        assert!(!arr.is_empty(), "caller_lineage for self pid must be non-empty");
        assert!(
            arr[0].as_str().is_some_and(|s| s.starts_with(&format!("{self_pid} "))),
            "first lineage entry must start with self pid {self_pid}: {lineage}"
        );
        assert_eq!(caller_lineage(None), json!([]));
        assert_eq!(current_euid(), Some(fleetd_infra::peer::effective_uid()));

        let (own_pgid, own_sid) = fleetd_infra::proc::own_pgid_and_sid();
        let argv = vec!["-g".to_string(), "0".to_string(), "-s".to_string(), "0".to_string()];
        let q = parse_pkill_argv(&argv, current_euid()).expect("parse_pkill_argv -g 0 -s 0");
        assert_eq!(q.pgid, own_pgid.map(|p| vec![p]));
        assert_eq!(q.sid, own_sid.map(|s| vec![s]));
    }

    #[test]
    fn g2_build_reply_index_v2_reuses_shared_store_cache_across_single_edit() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("g5-reply-idx-shared-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let prem_dir = dir.join("heuristics");
        fs::create_dir_all(&prem_dir).unwrap();
        let body_pad = "word ".repeat(400);
        let past = std::time::SystemTime::now()
            .checked_sub(std::time::Duration::from_secs(15))
            .unwrap();
        let mut total_bytes = 0u64;
        for i in 0..220 {
            let p = prem_dir.join(format!("reply-{i:04}.md"));
            let content = format!(
                "---\nname: heuristic-reply-{i:04}\nmetadata:\n  type: heuristic\n  id: reply-{i:04}\n  statement: Check reply probe {i}\n  gloss: Check reply probe {i}\n  confidence: 0.90\n  load_class: jit\n  status: live\n  keywords: route:arrival.reply, reply-probe-{i}\n  project: \"*\"\n  stated_ts: 2026-12-01T00:00:00Z\n  last_updated: 2026-12-01T00:00:00Z\n---\n\n{body_pad}\n"
            );
            total_bytes += content.len() as u64;
            fs::write(&p, &content).unwrap();
            let f = fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(past).unwrap();
        }
        assert!(total_bytes > 500_000, "fixture store must exceed 500 KB, got {total_bytes}");

        // Shift test clock past the 2s settle window so per-file parsed entries enter the shared store cache
        // even though ctime was just set.
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(10));
        let make_ctx = |cwd: Option<&str>| {
            let mut payload = Map::new();
            if let Some(c) = cwd {
                payload.insert("cwd".into(), Value::String(c.to_string()));
            }
            let scalars = Scalars::from_payload_with_seat(crate::Event::Stop, &payload, None);
            LiveFactContext::new(
                dir.clone(),
                dir.clone(),
                scalars,
                payload,
                BTreeMap::new(),
                BTreeMap::new(),
                FactCaps::default(),
                None,
            )
        };

        // Cold load populates shared per-file store cache.
        let idx1 = build_reply_index_v2(&make_ctx(None));
        assert_eq!(idx1.0.len(), 220);

        // Edit 1 file: HeldReplyIndex misses, but rows_of_read_shared re-reads ONLY the 1 edited file (>10x drop)!
        let edited = prem_dir.join("reply-0000.md");
        fs::write(
            &edited,
            format!(
                "---\nname: heuristic-reply-0000\nmetadata:\n  type: heuristic\n  id: reply-0000\n  statement: Updated single heuristic\n  gloss: Updated single heuristic\n  confidence: 0.95\n  load_class: jit\n  status: live\n  keywords: route:arrival.reply, updated-probe\n  project: \"*\"\n  stated_ts: 2026-12-01T00:00:00Z\n  last_updated: 2026-12-02T00:00:00Z\n---\n\n{body_pad}\n"
            ),
        )
        .unwrap();
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let idx2 = build_reply_index_v2(&make_ctx(None));
        let edit_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        assert_eq!(idx2.0.len(), 220);
        assert!(
            idx2.0.iter().any(|e| e.get("line").and_then(Value::as_str).is_some_and(|l| l.contains("Updated single heuristic"))),
            "edited heuristic must appear in rebuilt reply index"
        );
        assert!(
            edit_bytes * 10 < total_bytes,
            "1-file edit rebuild must read <1/10 of store ({total_bytes} B), read {edit_bytes} B"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reflex_past_quiet_in_spent_session_does_not_silence_other_contexts() {
        let dir = PathBuf::from(format!("/tmp/g5-reflex-quiet-{}", std::process::id()));
        let key = format!("{}\0seat-a\0door.reflex.file-now", dir.display());
        mark_seat_heard(&dir, "seat-a", "door.reflex.file-now", 100.0);
        // Inside 3600s quiet: active mark suppresses and renews to 200.0.
        assert!(is_heard(&key, 3600.0, 200.0, true));
        assert!(is_heard(&key, 3600.0, 3750.0, false), "renewal at 200.0 extends quiet through 3800.0");
        // Past quiet (90000.0 > 200.0 + 3600.0): expired check must NOT overwrite the mark to 90000.0.
        assert!(!is_heard(&key, 3600.0, 90_000.0, true));
        assert!(!is_heard(&key, 3600.0, 90_005.0, true), "a later context must still hear the reflex once quiet expired");
    }
}

#[cfg(test)]
mod nested_run_tests {
    use super::chat_stop::runs_under_another;

    /// A seat's own session holds a turn end for the seat; a helper run of the same program under its name does not.
    #[test]
    fn only_a_nearer_run_of_the_same_program_is_nested() {
        let tree = |pid: u32| {
            let row = |comm: &str, up: u32| Some((comm.to_owned(), up));
            match pid {
                100 => row("agy", 1),     // the seat's enrolled session
                110 => row("bash", 100),  // its hook shell
                200 => row("agy", 110),   // a one-shot run it started
                210 => row("sh", 200),    // that run's hook shell
                300 => row("node", 1),    // another program altogether
                _ => None,
            }
        };
        let nested = |from: Option<u32>| runs_under_another(from, 100, "agy", tree);
        assert!(nested(Some(210)) && nested(Some(200)), "the one-shot run's own Stop");
        assert!(!nested(Some(110)) && !nested(Some(100)), "the seat's own Stop holds as before");
        assert!(!nested(Some(300)) && !nested(Some(999)) && !nested(None), "what cannot be told is the seat's own");
        assert!(!runs_under_another(Some(5), 100, "agy", |_| Some(("sh".into(), 5))), "a tree with no end stops reading");
    }
}

#[cfg(test)]
mod stop_ordered_tests {
    use super::*;
    use super::pkill::{count_pkill_matches_in, parse_pkill_argv};

    #[test]
    fn a_stop_verb_that_opens_a_sentence_orders_a_stop() {
        for prompt in [
            "stop the dirty live helper now",
            "Stop it.",
            "please kill that helper",
            "abort them",
            "halt now",
            "the count is off. stop that run",
            "interrupt the helper",
            "you can shut him down, ive got wwhat i need fo rnow",
            "ok you can stop her",
            "shut down both helpers",
        ] {
            assert!(orders_a_stop(prompt), "{prompt:?} orders a stop");
        }
    }

    #[test]
    fn a_question_a_negation_or_another_object_is_no_order() {
        for prompt in [
            "carry on with the slice",
            "why did the helper stop?",
            "don't stop it, it is still writing",
            "stop the land first",
            "the helper should stop when it is done",
            "I asked it to stop",
            "stop?",
            "\"Stop it?\"",
            "(kill that helper?)",
            "Fix fleetd-hooks. Stop hook fails on this task.",
            "Read stop_quiet.ts. Stop guard must protect this lane.",
            "Look at the logs. Kill switch broke this run.",
            "the run should stop",
            "please do not stop it",
            "can you shut him down?",
            "you can't shut him down",
            "you can stop him once he has committed",
            "shut the lid of that box",
            "shut down the server",
        ] {
            assert!(!orders_a_stop(prompt), "{prompt:?} orders no stop");
        }
    }

    /// danger: stuck: pkill pattern queries must check comm/cmdline before reading every PID's /proc/<pid>/status so non-matching processes do not cost ~3 MB per rulehost call.
    #[test]
    #[cfg(target_os = "linux")]
    fn pkill_matches_skips_proc_status_for_nonmatching_comm_on_positive_query() {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let fake_proc = std::env::temp_dir().join(format!("fleetd-hooks-pkill-io-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&fake_proc).unwrap();
        let uid = current_euid().unwrap_or(1000);
        let pad_status = format!("Name:\tother\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\nPPid:\t1\n{}\n", "VmPad:\t123456 kB\n".repeat(220));
        assert!(pad_status.len() > 3500);
        for pid in 50_000..50_300u32 {
            let pdir = fake_proc.join(pid.to_string());
            std::fs::create_dir_all(&pdir).unwrap();
            std::fs::write(pdir.join("status"), &pad_status).unwrap();
            let comm = if pid == 50_123 { "target_daemon\n" } else { "unrelated_proc\n" };
            std::fs::write(pdir.join("comm"), comm).unwrap();
        }
        let q = parse_pkill_argv(&["target_daemon".to_owned()], Some(uid)).expect("parse pkill");
        let re = fleetd_infra::regex::python("target_daemon").unwrap();
        let rchar = || {
            std::fs::read_to_string("/proc/thread-self/io")
                .unwrap()
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .unwrap()
        };
        let r0 = rchar();
        let matched = count_pkill_matches_in(&fake_proc, &q, Some(&re)).expect("count");
        let delta = rchar().saturating_sub(r0);
        let _ = std::fs::remove_dir_all(&fake_proc);
        assert_eq!(matched, 1, "exactly one matching pid must be counted");
        assert!(
            delta < 128 * 1024,
            "count_pkill_matches_in read {delta} B across 300 pids (expected < 128 KiB by checking comm before status)"
        );
    }

    #[test]
    fn scan_session_lane_rows_reads_packed_zst_subagents_14274() {
        use crate::facts::{FactCaps, Scalars};
        use crate::Event;
        use fleetd_infra::transcript::stored_frame;
        let dir = std::env::temp_dir().join(format!("g5-lane-stop-zst-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("sess-1").join("subagents");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("agent-z1.meta.json"), json!({"description": "packed lane"}).to_string()).unwrap();
        let row = json!({
            "type": "assistant",
            "timestamp": "2026-12-25T10:05:00Z",
            "message": {"content": [{"type": "text", "text": "packed stop say"}]}
        });
        let packed = sub.join("agent-z1.jsonl.zst");
        std::fs::write(&packed, stored_frame(format!("{row}\n").as_bytes())).unwrap();
        let mut payload = Map::new();
        payload.insert("transcript_path".to_owned(), json!(dir.join("sess-1.jsonl.zst")));
        let scalars = Scalars::from_payload_with_seat(Event::Stop, &payload, None);
        let ctx = LiveFactContext::new(
            dir.clone(),
            dir.clone(),
            scalars,
            payload,
            BTreeMap::new(),
            BTreeMap::new(),
            FactCaps::default(),
            None,
        );
        let rows = scan_session_lane_rows(&ctx, None).expect("scan_session_lane_rows");
        assert_eq!(rows.len(), 1, "packed subagent must be scanned: {rows:?}");
        assert_eq!(rows[0]["agent"], json!("z1"));
        assert_eq!(rows[0]["label"], json!("packed lane"));
        assert_eq!(rows[0]["last_say_read"], json!(true));
        assert_eq!(rows[0]["last_say"], json!("packed stop say"));
        std::fs::write(&packed, b"corrupt-zst").unwrap();
        let bad = scan_session_lane_rows(&ctx, None).expect("corrupt packed row");
        assert_eq!(bad[0]["last_say_read"], json!(false), "corrupt .zst must fail loudly, not decode garbage");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: read_transcript_model and read_lane_stop_ordered read 4-8 MiB cold tails instead of expanding progressively
    #[cfg(target_os = "linux")]
    #[test]
    fn transcript_model_and_stop_ordered_expand_progressively_without_full_tail_read() {
        use crate::facts::{FactCaps, Scalars};
        use crate::Event;
        let dir = std::env::temp_dir().join(format!("g5-lane-stop-prog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big-session.jsonl");
        let pad_row = json!({
            "type": "assistant",
            "isSidechain": true,
            "message": {"role": "assistant", "content": "x".repeat(4000)}
        })
        .to_string();
        let mut body = String::new();
        for _ in 0..560 {
            body.push_str(&pad_row);
            body.push('\n');
        }
        body.push_str(&json!({
            "type": "user",
            "sessionId": "s-prog",
            "message": {"role": "user", "content": "regular prompt"}
        }).to_string());
        body.push('\n');
        body.push_str(&json!({
            "type": "assistant",
            "message": {"model": "claude-opus-5-6", "content": [{"type": "text", "text": "ok"}]}
        }).to_string());
        body.push('\n');
        assert!(body.len() > 2_200_000, "fixture must exceed 2.2 MB, got {}", body.len());
        std::fs::write(&path, &body).unwrap();

        let mut payload = Map::new();
        payload.insert("transcript_path".to_owned(), json!(path.to_string_lossy()));
        payload.insert("session_id".to_owned(), json!("s-prog"));
        let scalars = Scalars::from_payload_with_seat(Event::PreToolUse, &payload, None);
        let ctx = LiveFactContext::new(
            dir.clone(),
            dir.clone(),
            scalars,
            payload,
            BTreeMap::new(),
            BTreeMap::new(),
            FactCaps::default(),
            None,
        );

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let got_model = read_transcript_model(
            &ctx,
            &json!({"path": path.to_string_lossy(), "scan_bytes": 4_194_304}),
        )
        .expect("read_transcript_model");
        let got_stop = read_lane_stop_ordered(&ctx, &Value::Null).expect("read_lane_stop_ordered");
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert_eq!(got_model["model"], json!("claude-opus-5-6"));
        assert_eq!(got_stop, Value::Null);
        assert!(
            delta < 512 * 1024,
            "progressive read_transcript_model + read_lane_stop_ordered read {delta} B on {} B transcript (expected < 512 KiB)",
            body.len()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
