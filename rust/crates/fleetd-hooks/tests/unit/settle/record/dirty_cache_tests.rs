use super::*;
use std::process::Command;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};

/// A test that drops marks (one per root past [`WORKTREE_DIRTY_CACHE_MAX`]) unlinks the dropped roots' in-flight
/// probes, which can only send a caller around a flight. It takes this lock for writing and every other test here for
/// reading, so a drop never splits another test's coalescing mid-test.
static ROOT_GENS_TEST_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());

fn fresh_dir(tag: &str) -> std::path::PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("record-dirty-cache-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_real_git(repo: &Path, args: &[&str]) {
    let st = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .status()
        .expect("spawn real git");
    assert!(st.success(), "git {args:?} failed in {}", repo.display());
}

fn init_clean_repo(repo: &Path) {
    fs::create_dir_all(repo).unwrap();
    let st = Command::new("git")
        .args(["init", "-q"])
        .arg(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .status()
        .expect("git init");
    assert!(st.success());
    fs::write(repo.join("a.txt"), "one\n").unwrap();
    run_real_git(repo, &["add", "a.txt"]);
    run_real_git(repo, &["commit", "-q", "-m", "init"]);
}

fn make_counting_git_shim(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let log = dir.join("git-spawns.log");
    let shim = dir.join("git-shim.sh");
    let body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec git \"$@\"\n",
        log.display()
    );
    fs::write(&shim, body).unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    (shim, log)
}

fn spawn_count(log: &Path) -> usize {
    match fleetd_infra::fs::read_regular(log) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).lines().count(),
        Err(_) => 0,
    }
}

fn read_last_dirty(global_dir: &Path, sid: &str) -> Option<i64> {
    let path = session_dir(global_dir, sid).join("counters.json");
    let doc = read(&path)?;
    Some(py_int(doc.get("last-dirty")))
}

fn backdate_probe_stamp(global_dir: &Path, sid: &str, secs_ago: f64) {
    let path = session_dir(global_dir, sid).join("counters.json");
    let mut doc = read(&path).expect("counters.json must exist");
    doc.set("last-dirty-probe-at", PyJson::Float(now() - secs_ago));
    write(&path, &doc);
}

fn bash_payload(sid: &str, wd: &Path, cmd: &str) -> Map<String, Value> {
    serde_json::json!({
        "session_id": sid,
        "hook_event_name": "PostToolUse",
        "tool_name": "Bash",
        "cwd": wd.to_string_lossy(),
        "tool_input": { "command": cmd },
        "tool_response": { "exitCode": 0, "stdout": "ok" },
    })
    .as_object()
    .unwrap()
    .clone()
}

fn write_payload(sid: &str, wd: &Path, file: &Path) -> Map<String, Value> {
    serde_json::json!({
        "session_id": sid,
        "hook_event_name": "PostToolUse",
        "tool_name": "Write",
        "cwd": wd.to_string_lossy(),
        "tool_input": { "file_path": file.to_string_lossy() },
        "tool_response": { "ok": true },
    })
    .as_object()
    .unwrap()
    .clone()
}

#[test]
fn dirty_probe_dedups_across_sessions_and_readonly_bash_and_invalidates_on_change() {
    let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = fresh_dir("dedup-inval");
    let repo = dir.join("repo");
    init_clean_repo(&repo);
    let (shim, log) = make_counting_git_shim(&dir);
    let settings = BTreeMap::new();
    let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };

    with_git_bin(Some(&shim), || {
        // 1. Cold cache: first read-only Bash spawns git status once -> clean (0).
        record(&env, &bash_payload("s1", &repo, "git log -n 1"), 1_700_000_001.0, None).unwrap();
        assert_eq!(spawn_count(&log), 1, "cold probe must spawn git status once");
        assert_eq!(read_last_dirty(&dir, "s1"), Some(0));

        // 2. Sibling session on the exact same unchanged worktree: hits worktree cache (0 new spawns).
        record(&env, &bash_payload("s2", &repo, "fleet q clock"), 1_700_000_002.0, None).unwrap();
        assert_eq!(spawn_count(&log), 1, "sibling session on unchanged worktree must reuse cached status");
        assert_eq!(read_last_dirty(&dir, "s2"), Some(0));

        // 3. Same session past its 30s probe window running read-only Bash on an unmutated worktree:
        //    stat key unchanged and no mutating tool ran -> reuses cached status (0 new spawns).
        backdate_probe_stamp(&dir, "s1", 60.0);
        record(&env, &bash_payload("s1", &repo, "ls -la"), 1_700_000_062.0, None).unwrap();
        assert_eq!(spawn_count(&log), 1, "post-window read-only Bash on unmutated worktree must not respawn git status");
        assert_eq!(read_last_dirty(&dir, "s1"), Some(0));

        // 4. Real file edit + PostToolUse Write invalidates clean cache immediately -> detects dirty (1).
        fs::write(repo.join("a.txt"), "two\n").unwrap();
        record(&env, &write_payload("s3", &repo, &repo.join("a.txt")), 1_700_000_063.0, None).unwrap();
        assert_eq!(spawn_count(&log), 2, "Write after file edit must invalidate clean cache and re-probe");
        assert_eq!(read_last_dirty(&dir, "s3"), Some(1));

        // 5. Sibling session on the same dirty worktree within window reuses dirty=1 (0 new spawns).
        record(&env, &bash_payload("s4", &repo, "git log -n 1"), 1_700_000_064.0, None).unwrap();
        assert_eq!(spawn_count(&log), 2, "sibling session on unchanged dirty worktree must reuse cached status");
        assert_eq!(read_last_dirty(&dir, "s4"), Some(1));

        // 6. Staging changes `.git/index` -> stat key changes -> invalidates immediately.
        run_real_git(&repo, &["add", "a.txt"]);
        record(&env, &bash_payload("s5", &repo, "ls"), 1_700_000_065.0, None).unwrap();
        assert_eq!(spawn_count(&log), 3, "index change must invalidate worktree cache immediately");
        assert_eq!(read_last_dirty(&dir, "s5"), Some(1));

        // danger: reached-people: a commit still running (a hook may yet refuse it) silences the uncommitted-work count.
        let mut moved = bash_payload("s5", &repo, "git commit -m 'update a'");
        moved.insert("tool_response".into(), serde_json::json!({"stdout": "", "stderr": "", "backgroundTaskId": "b1"}));
        record(&env, &moved, 1_700_000_065.5, None).unwrap();
        let c = read(&session_dir(&dir, "s5").join("counters.json")).unwrap();
        assert_eq!(py_int(c.get("dirty-streak")), 2, "{c:?}");

        // 7. Real git commit + PostToolUse `git commit` probes immediately -> clean (0).
        run_real_git(&repo, &["commit", "-q", "-m", "update a"]);
        record(&env, &bash_payload("s1", &repo, "git commit -m 'update a'"), 1_700_000_066.0, None).unwrap();
        assert_eq!(spawn_count(&log), 5, "git commit must always probe immediately");
        assert_eq!(read_last_dirty(&dir, "s1"), Some(0));
    });

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dirty_probe_skips_outside_git_and_honors_zero_window_and_symlink_fail_closed() {
    let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = fresh_dir("guards");
    let (shim, log) = make_counting_git_shim(&dir);
    let settings = BTreeMap::new();
    let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };

    // 1. Outside any git repository: absolute cwd with no ancestor `.git` spawns zero git children.
    let non_git = dir.join("not-a-repo");
    fs::create_dir_all(&non_git).unwrap();
    with_git_bin(Some(&shim), || {
        record(&env, &bash_payload("s-out", &non_git, "ls"), 1_700_000_001.0, None).unwrap();
    });
    assert_eq!(spawn_count(&log), 0, "outside-git absolute cwd must not spawn git status");

    // 2. `record.dirty_probe_s = 0` means every call probes (no cache reuse).
    let repo = dir.join("repo-zero");
    init_clean_repo(&repo);
    let mut zero_settings = BTreeMap::new();
    zero_settings.insert("record.dirty_probe_s".to_string(), serde_json::json!(0));
    let zero_env = Env { global_dir: &dir, state_root: &dir, settings: &zero_settings, home: None };
    with_git_bin(Some(&shim), || {
        record(&zero_env, &bash_payload("s-z1", &repo, "ls"), 1_700_000_002.0, None).unwrap();
        record(&zero_env, &bash_payload("s-z2", &repo, "ls"), 1_700_000_003.0, None).unwrap();
    });
    assert_eq!(spawn_count(&log), 2, "record.dirty_probe_s=0 must probe every call without cache reuse");

    // 3. Symlinked `.git`: fail closed (must not cache).
    let real_git_repo = dir.join("real-git-target");
    init_clean_repo(&real_git_repo);
    let sym_repo = dir.join("sym-repo");
    fs::create_dir_all(&sym_repo).unwrap();
    std::os::unix::fs::symlink(real_git_repo.join(".git"), sym_repo.join(".git")).unwrap();
    with_git_bin(Some(&shim), || {
        record(&env, &bash_payload("s-sym1", &sym_repo, "ls"), 1_700_000_004.0, None).unwrap();
        record(&env, &bash_payload("s-sym2", &sym_repo, "ls"), 1_700_000_005.0, None).unwrap();
    });
    assert_eq!(spawn_count(&log), 4, "symlinked .git must fail closed and not reuse cache");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mutating_bash_inside_window_invalidates_readonly_fast_path_for_subdir_edit() {
    let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = fresh_dir("subdir-mut");
    let repo = dir.join("repo");
    init_clean_repo(&repo);
    fs::create_dir_all(repo.join("sub")).unwrap();
    fs::write(repo.join("sub/nested.txt"), "v1\n").unwrap();
    run_real_git(&repo, &["add", "sub/nested.txt"]);
    run_real_git(&repo, &["commit", "-q", "-m", "add nested"]);

    let (shim, log) = make_counting_git_shim(&dir);
    let settings = BTreeMap::new();
    let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
    let repo_root = repo.to_string_lossy().into_owned();

    with_git_bin(Some(&shim), || {
        // 1. Cold read-only Bash probes once -> clean.
        record(&env, &bash_payload("s1", &repo, "ls"), 1_700_000_001.0, None).unwrap();
        assert_eq!(spawn_count(&log), 1);
        assert_eq!(read_last_dirty(&dir, "s1"), Some(0));

        // 2. Mutating Bash modifies a nested file inside the 30s session throttle window
        //    (root dir mtime & .git/index unchanged; claim_probe returns false, but possibly_mutated is set).
        fs::write(repo.join("sub/nested.txt"), "v2\n").unwrap();
        record(
            &env,
            &bash_payload("s1", &repo, "echo v2 > sub/nested.txt"),
            1_700_000_005.0,
            None,
        )
        .unwrap();
        assert_eq!(spawn_count(&log), 1, "still inside session 30s throttle window");

        // 3. Past the 30s window (45s < 300s readonly_ttl), a read-only Bash must NOT hit readonly_ttl
        //    because possibly_mutated was armed -> re-probes and detects dirty=1 immediately.
        backdate_probe_stamp(&dir, "s1", 60.0);
        test_age_worktree_cache(&repo_root, std::time::Duration::from_secs(45));
        record(&env, &bash_payload("s1", &repo, "ls"), 1_700_000_065.0, None).unwrap();
        assert_eq!(spawn_count(&log), 2, "mutating Bash inside window must invalidate readonly fast path");
        assert_eq!(read_last_dirty(&dir, "s1"), Some(1));
    });

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn linked_worktree_caches_and_invalidates_on_head_ref_move() {
    let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = fresh_dir("linked-wt");
    let main_repo = dir.join("main");
    init_clean_repo(&main_repo);
    let linked_wt = dir.join("wt-linked");
    run_real_git(
        &main_repo,
        &["worktree", "add", "-q", "-b", "feat-linked", linked_wt.to_str().unwrap()],
    );

    let (shim, log) = make_counting_git_shim(&dir);
    let settings = BTreeMap::new();
    let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };

    with_git_bin(Some(&shim), || {
        // Cold probe on linked worktree (`.git` is a regular gitdir pointer file + `commondir`).
        record(&env, &bash_payload("s1", &linked_wt, "git log -n 1"), 1_700_000_001.0, None).unwrap();
        assert_eq!(spawn_count(&log), 1);
        assert_eq!(read_last_dirty(&dir, "s1"), Some(0));

        // Sibling session on the same linked worktree hits cache (0 new spawns).
        record(&env, &bash_payload("s2", &linked_wt, "fleet q clock"), 1_700_000_002.0, None).unwrap();
        assert_eq!(spawn_count(&log), 1, "linked worktree must cache across sibling sessions");
        assert_eq!(read_last_dirty(&dir, "s2"), Some(0));

        // External commit advances the linked worktree's branch ref in common dir -> invalidates cache!
        fs::write(linked_wt.join("a.txt"), "branch edit\n").unwrap();
        run_real_git(&linked_wt, &["add", "a.txt"]);
        run_real_git(&linked_wt, &["commit", "-q", "-m", "advance branch"]);
        record(&env, &bash_payload("s3", &linked_wt, "ls"), 1_700_000_003.0, None).unwrap();
        assert_eq!(spawn_count(&log), 2, "ref/index move in linked worktree must invalidate cache");
        assert_eq!(read_last_dirty(&dir, "s3"), Some(0));
    });

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn readonly_bash_classifier_fails_closed_on_mutations_and_redirects() {
    let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = fresh_dir("ro-cls");
    let mut settings = BTreeMap::new();
    settings.insert("assistant.command".to_string(), serde_json::json!(["codeassist", "pa"]));
    let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };

    let check = |cmd: &str| {
        let mut cache = None;
        readonly_bash(&env, cmd, &mut cache)
    };

    for safe in [
        "ls -la 2>/dev/null",
        "git log -n 5 --oneline",
        "cd /example/wt && git diff HEAD --stat",
        "fleet q clock --passes 2>&1",
        "fleet chat wait --seat demo-seat",
        "fab job status job_123",
        "codeassist pa check src/lib.rs",
        "cat Cargo.toml | grep name | head -n 5",
    ] {
        assert!(check(safe), "expected read-only Bash: {safe}");
    }

    for unsafe_cmd in [
        "echo hi > out.txt",
        "echo hi >> out.txt",
        "ls $(touch pwn)",
        "ls `touch pwn`",
        "sort -o out.txt in.txt",
        "fd -x rm",
        "git -c core.fsmonitor=x status",
        "git add a.txt",
        "git commit -m msg",
        "python3 -c 'print(1)'",
        "rm -f a.txt",
        "sed -i 's/a/b/' a.txt",
        "fleet land --apply",
        "codeassist pa pa_run src/lib.rs",
    ] {
        assert!(!check(unsafe_cmd), "expected mutating/unsafe Bash: {unsafe_cmd}");
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_sessions_on_cold_worktree_coalesce_single_git_dirty_probe() {
    let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = fresh_dir("singleflight");
    let repo = dir.join("repo");
    init_clean_repo(&repo);

    // Counting git shim gated by deterministic FIFOs so all 15 followers overlap the leader
    // in flight without any wall-clock sleep.
    let log = dir.join("git-spawns.log");
    let once_dir = dir.join("sf-leader-once");
    let entered_fifo = dir.join("sf-entered.fifo");
    let release_fifo = dir.join("sf-release.fifo");
    assert!(Command::new("mkfifo").arg(&entered_fifo).status().unwrap().success());
    assert!(Command::new("mkfifo").arg(&release_fifo).status().unwrap().success());
    let shim = dir.join("git-sf-shim.sh");
    let body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif mkdir '{}' 2>/dev/null; then\n  printf '1\\n' > '{}'\n  IFS= read -r _ < '{}'\nfi\nexec git \"$@\"\n",
        log.display(),
        once_dir.display(),
        entered_fifo.display(),
        release_fifo.display(),
    );
    fs::write(&shim, body).unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();

    let workers = 16usize;
    let mut handles = Vec::with_capacity(workers);
    // Launch leader first and wait on FIFO until it is inside `git_dirty`.
    {
        let dir = dir.clone();
        let repo = repo.clone();
        let shim = shim.clone();
        handles.push(std::thread::spawn(move || {
            let settings = BTreeMap::new();
            let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
            let payload = bash_payload("s-sf-0", &repo, "git status --short");
            with_git_bin(Some(&shim), || {
                record(&env, &payload, 1_700_000_001.0, None).unwrap()
            });
        }));
    }
    let sig = fs::read_to_string(&entered_fifo).expect("leader signals FIFO entry");
    assert_eq!(sig.trim(), "1");

    // Launch 15 cold sibling sessions on the same worktree while leader is in flight.
    for i in 1..workers {
        let dir = dir.clone();
        let repo = repo.clone();
        let shim = shim.clone();
        handles.push(std::thread::spawn(move || {
            let settings = BTreeMap::new();
            let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
            let payload = bash_payload(&format!("s-sf-{i}"), &repo, "git status --short");
            with_git_bin(Some(&shim), || {
                record(&env, &payload, 1_700_000_001.0 + i as f64, None).unwrap()
            });
        }));
    }

    let repo_root = repo.to_string_lossy().into_owned();
    wait_for_dirty_flight_waiters(&repo_root, &shim, workers - 1);
    fs::write(&release_fifo, "go\n").expect("release leader FIFO");
    for h in handles {
        h.join().expect("single-flight worker");
    }

    assert_eq!(
        spawn_count(&log),
        1,
        "16 cold sessions sharing one worktree must coalesce onto 1 in-flight git status probe"
    );
    for i in 0..workers {
        assert_eq!(
            read_last_dirty(&dir, &format!("s-sf-{i}")),
            Some(0),
            "coalesced session s-sf-{i} must receive the leader's dirty=0 reading"
        );
    }

    // A mutating Write arriving while an earlier probe is in flight must NOT coalesce onto
    // the pre-mutation probe: it bumps WORKTREE_MUTATION_GEN and runs its own probe.
    let repo2 = dir.join("repo-mut");
    init_clean_repo(&repo2);
    let log2 = dir.join("git-spawns-mut.log");
    let once_dir = dir.join("leader-once");
    let entered_fifo = dir.join("entered.fifo");
    let release_fifo = dir.join("release.fifo");
    assert!(Command::new("mkfifo").arg(&entered_fifo).status().unwrap().success());
    assert!(Command::new("mkfifo").arg(&release_fifo).status().unwrap().success());
    let shim2 = dir.join("git-mut-shim.sh");
    let body2 = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif mkdir '{}' 2>/dev/null; then\n  printf '1\\n' > '{}'\n  IFS= read -r _ < '{}'\nfi\nexec git \"$@\"\n",
        log2.display(),
        once_dir.display(),
        entered_fifo.display(),
        release_fifo.display(),
    );
    fs::write(&shim2, body2).unwrap();
    fs::set_permissions(&shim2, fs::Permissions::from_mode(0o755)).unwrap();

    let dir_l = dir.clone();
    let repo_l = repo2.clone();
    let shim_l = shim2.clone();
    let leader = std::thread::spawn(move || {
        let settings = BTreeMap::new();
        let env = Env { global_dir: &dir_l, state_root: &dir_l, settings: &settings, home: None };
        let payload = bash_payload("s-mut-leader", &repo_l, "git status --short");
        with_git_bin(Some(&shim_l), || {
            record(&env, &payload, 1_700_000_100.0, None).unwrap()
        });
    });

    // Deterministic FIFO handshake: blocks until the leader is inside `git_dirty`.
    let signal = fs::read_to_string(&entered_fifo).expect("leader signals entry on FIFO");
    assert_eq!(signal.trim(), "1");

    // Mutate the worktree and invoke a Write tool from another session while leader is in flight.
    fs::write(repo2.join("a.txt"), "mutated\n").unwrap();
    let settings = BTreeMap::new();
    let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
    with_git_bin(Some(&shim2), || {
        record(
            &env,
            &write_payload("s-mut-writer", &repo2, &repo2.join("a.txt")),
            1_700_000_101.0,
            None,
        )
        .unwrap();
    });
    // Release the leader probe via FIFO.
    fs::write(&release_fifo, "go\n").expect("release leader FIFO");
    leader.join().expect("leader probe");

    assert_eq!(
        spawn_count(&log2),
        2,
        "a mutating Write arriving during an in-flight probe must not coalesce onto the pre-mutation probe"
    );
    assert_eq!(
        read_last_dirty(&dir, "s-mut-writer"),
        Some(1),
        "mutating Write must observe dirty=1"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// An Edit/Write caller never joins a dirty probe already in flight: it refuses a clean cached reading because it
/// just wrote, and a flight's leader can publish one from its cache re-check (an entry a probe begun before the
/// write put there). Here a flight planted at the current mutation generation never finishes, so an edit caller
/// that joined it waits on it; one that does not runs its own probe of the clean repo.
#[test]
fn an_edit_caller_never_joins_an_in_flight_dirty_probe() {
    let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = fresh_dir("edit-nojoin");
    let repo = dir.join("repo");
    init_clean_repo(&repo);
    let root = repo.to_string_lossy().into_owned();
    let key: WorktreeCacheKey = (root.clone(), None);
    let flight = Arc::new(WorktreeDirtyFlight {
        stat_key: git_stat_key(&repo).expect("a stat key for the clean repo"),
        gen_before: worktree_root_gen(&root),
        outcome: Mutex::new(None),
        done: Condvar::new(),
        waiters: std::sync::atomic::AtomicUsize::new(0),
    });
    worktree_dirty_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key.clone(), Arc::clone(&flight));
    let (tx, rx) = std::sync::mpsc::channel();
    let (d, r) = (dir.clone(), root.clone());
    std::thread::spawn(move || {
        let settings = BTreeMap::new();
        let env = Env { global_dir: &d, state_root: &d, settings: &settings, home: None };
        let _ = tx.send(git_dirty_cached(&env, &r, &r, false, false, true));
    });
    let got = rx.recv_timeout(std::time::Duration::from_secs(20));
    // Release the planted flight either way, so a caller that joined it ends.
    worktree_dirty_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&key);
    *flight.outcome.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Some(true));
    flight.done.notify_all();
    assert_eq!(got.ok(), Some(Some(false)), "an edit caller must probe the clean repo itself, never wait on a flight");
    let _ = fs::remove_dir_all(&dir);
}

/// A mutation in another worktree never splits this one's coalesced probe: the flight is joined at its own root's
/// mutation mark, the scope `mark_worktree_mutated` invalidates cache entries in. Under one process-wide
/// generation every mark anywhere sent this worktree's callers around its flight (the coalescing test above saw 0
/// of 15 waiters on a busy node). A read-only caller joins the planted flight and takes its answer (`true`, though
/// the repo is clean), so it never ran a probe of its own.
#[test]
fn a_mutation_in_another_worktree_does_not_split_a_coalesced_probe() {
    let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = fresh_dir("other-root-mark");
    let repo = dir.join("repo");
    init_clean_repo(&repo);
    let root = repo.to_string_lossy().into_owned();
    let key: WorktreeCacheKey = (root.clone(), None);
    let flight = Arc::new(WorktreeDirtyFlight {
        stat_key: git_stat_key(&repo).expect("a stat key for the clean repo"),
        gen_before: worktree_root_gen(&root),
        outcome: Mutex::new(None),
        done: Condvar::new(),
        waiters: std::sync::atomic::AtomicUsize::new(0),
    });
    worktree_dirty_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key.clone(), Arc::clone(&flight));
    mark_worktree_mutated(&format!("{root}-another-worktree"));
    let (tx, rx) = std::sync::mpsc::channel();
    let (d, r) = (dir.clone(), root.clone());
    std::thread::spawn(move || {
        let settings = BTreeMap::new();
        let env = Env { global_dir: &d, state_root: &d, settings: &settings, home: None };
        let _ = tx.send(git_dirty_cached(&env, &r, &r, false, true, false));
    });
    // The join announces itself on the waiters condvar; a caller that went around the flight answers on rx instead.
    let deadline = Instant::now() + std::time::Duration::from_secs(20);
    let mut early = None;
    {
        let (mu, cv) = worktree_dirty_waiters_cv();
        let mut guard = mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while flight.waiters.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            if let Ok(got) = rx.try_recv() {
                early = Some(got);
                break;
            }
            guard = cv.wait_timeout(guard, std::time::Duration::from_millis(50)).unwrap_or_else(std::sync::PoisonError::into_inner).0;
        }
    }
    worktree_dirty_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&key);
    *flight.outcome.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Some(true));
    flight.done.notify_all();
    let got = early.or_else(|| rx.recv_timeout(std::time::Duration::from_secs(20)).ok());
    assert_eq!(got, Some(Some(true)), "a read-only caller must join its worktree's flight past another worktree's mark");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wave9_other_worktree_mutation_during_probe_does_not_poison_readonly_cache() {
    let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = fresh_dir("w9-cross-wt");
    let repo = dir.join("repo-a");
    init_clean_repo(&repo);
    let log = dir.join("git-spawns.log");
    let once_dir = dir.join("once");
    let entered_fifo = dir.join("entered.fifo");
    let release_fifo = dir.join("release.fifo");
    assert!(Command::new("mkfifo").arg(&entered_fifo).status().unwrap().success());
    assert!(Command::new("mkfifo").arg(&release_fifo).status().unwrap().success());
    let shim = dir.join("git-shim.sh");
    let body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif mkdir '{}' 2>/dev/null; then\n  printf '1\\n' > '{}'\n  IFS= read -r _ < '{}'\nfi\nexec git \"$@\"\n",
        log.display(),
        once_dir.display(),
        entered_fifo.display(),
        release_fifo.display(),
    );
    fs::write(&shim, body).unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();

    let dir_l = dir.clone();
    let repo_l = repo.clone();
    let shim_l = shim.clone();
    let leader = std::thread::spawn(move || {
        let settings = BTreeMap::new();
        let env = Env { global_dir: &dir_l, state_root: &dir_l, settings: &settings, home: None };
        with_git_bin(Some(&shim_l), || {
            record(&env, &bash_payload("s-a", &repo_l, "git status --short"), 1_700_000_001.0, None).unwrap()
        });
    });

    assert_eq!(fs::read_to_string(&entered_fifo).unwrap().trim(), "1");
    // Another seat mutates a completely different worktree while repo-a's probe is in flight.
    mark_worktree_mutated(&dir.join("repo-b").to_string_lossy());
    fs::write(&release_fifo, "go\n").unwrap();
    leader.join().unwrap();
    assert_eq!(spawn_count(&log), 1);

    // Past the 30s probe window (45s < 300s readonly TTL): repo-a was never mutated, so readonly Bash must hit cache.
    let repo_root = repo.to_string_lossy().into_owned();
    backdate_probe_stamp(&dir, "s-a", 60.0);
    test_age_worktree_cache(&repo_root, std::time::Duration::from_secs(45));
    let settings = BTreeMap::new();
    let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
    with_git_bin(Some(&shim), || {
        record(&env, &bash_payload("s-a", &repo, "git branch --show-current"), 1_700_000_065.0, None).unwrap();
        backdate_probe_stamp(&dir, "s-a", 60.0);
        record(&env, &bash_payload("s-a", &repo, "sort a.txt | uniq -c"), 1_700_000_070.0, None).unwrap();
    });
    assert_eq!(
        spawn_count(&log),
        1,
        "mutation in repo-b during repo-a's probe must not poison repo-a's readonly cache"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// A root whose mark was dropped from the bounded map never reads back 0: a flight begun before that root's last
/// mutation must not be joined after the drop. Here the flight is planted at the root's unmarked value, the root is
/// marked, then enough other roots are marked to drop it; a read-only caller must probe the clean repo itself
/// rather than wait on (and take the stale answer of) the pre-mutation flight.
#[test]
fn a_dropped_root_mark_never_rejoins_a_pre_mutation_flight() {
    let _gens = ROOT_GENS_TEST_LOCK.write().unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = fresh_dir("dropped-root-mark");
    let repo = dir.join("repo");
    init_clean_repo(&repo);
    let root = repo.to_string_lossy().into_owned();
    let key: WorktreeCacheKey = (root.clone(), None);
    let flight = Arc::new(WorktreeDirtyFlight {
        stat_key: git_stat_key(&repo).expect("a stat key for the clean repo"),
        gen_before: worktree_root_gen(&root),
        outcome: Mutex::new(None),
        done: Condvar::new(),
        waiters: std::sync::atomic::AtomicUsize::new(0),
    });
    worktree_dirty_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key.clone(), Arc::clone(&flight));
    mark_worktree_mutated(&root);
    for i in 0..=WORKTREE_DIRTY_CACHE_MAX {
        mark_worktree_mutated(&format!("{root}-other-{i}"));
    }
    assert!(
        !worktree_root_gens().lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains_key(&root),
        "the root's mark was dropped"
    );
    let (tx, rx) = std::sync::mpsc::channel();
    let (d, r) = (dir.clone(), root.clone());
    std::thread::spawn(move || {
        let settings = BTreeMap::new();
        let env = Env { global_dir: &d, state_root: &d, settings: &settings, home: None };
        let _ = tx.send(git_dirty_cached(&env, &r, &r, false, true, false));
    });
    let got = rx.recv_timeout(std::time::Duration::from_secs(20));
    worktree_dirty_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&key);
    *flight.outcome.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Some(true));
    flight.done.notify_all();
    assert_eq!(got.ok(), Some(Some(false)), "a caller must not join a flight begun before its root's dropped mark");
    let _ = fs::remove_dir_all(&dir);
}
