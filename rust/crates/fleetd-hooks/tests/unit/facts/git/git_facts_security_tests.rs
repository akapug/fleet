use super::*;
use crate::facts::{CallFactHost, FactCaps, LiveFactContext, Scalars};
use crate::host::FactHost;
use crate::Event;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn scratch_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "fleetd-hooks-git-sec-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir scratch");
    dir
}

fn make_host(cwd: &Path, command: &str) -> CallFactHost {
    let mut payload = Map::new();
    payload.insert("tool_name".into(), json!("Bash"));
    payload.insert("tool_input".into(), json!({ "command": command }));
    payload.insert("cwd".into(), json!(cwd.to_string_lossy().into_owned()));
    let scalars = Scalars::from_payload_with_seat(Event::PreToolUse, &payload, payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
    CallFactHost::with_live_readers(Arc::new(LiveFactContext::new(
        cwd.to_path_buf(),
        cwd.to_path_buf(),
        scalars,
        payload,
        BTreeMap::new(),
        Arc::new(BTreeMap::new()),
        Arc::new(FactCaps::default()),
        None,
    )))
}

#[test]
fn dynamic_pre_verb_words_do_not_drop_git_calls_and_mark_at_uncertain() {
    let dir = scratch_dir("dynamic-pre-verb");
    for (cmd, verb) in [
        (r#"git -C"$DIR" push --force origin main"#, "push"),
        (r#"git --git-dir="$G" push --force origin main"#, "push"),
        (r#"git --work-tree="$W" reset --hard"#, "reset"),
        (r#"git $OPTS push --force origin main"#, "push"),
        (r#"git -c"user.name=$U" push --force origin main"#, "push"),
    ] {
        let mut host = make_host(&dir, cmd);
        let calls = host
            .read("git.calls", &json!({ "verbs": [verb] }))
            .expect("git.calls");
        let arr = calls.as_array().expect("array");
        assert_eq!(arr.len(), 1, "dynamic prefix dropped `{cmd}`: {calls}");
        assert_eq!(arr[0]["verb"], json!(verb));
        assert_eq!(
            arr[0]["at"],
            Value::Null,
            "dynamic prefix `{cmd}` must mark at=null (uncertain), got {}",
            arr[0]["at"]
        );
        if verb == "push" {
            let pw = host.read("git.push_words", &Value::Null).expect("push_words");
            assert_eq!(pw.as_array().map(Vec::len), Some(1), "push_words dropped `{cmd}`");
            assert_eq!(pw[0]["at"], Value::Null);
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn help_flag_does_not_short_circuit_when_value_or_post_dd_or_after_dynamic() {
    let dir = scratch_dir("help-bypass");
    let not_help = [
        ("git push -o -h --force origin main", "push"),
        ("git push --push-option --help --force origin main", "push"),
        ("git push --repo -h --force origin main", "push"),
        ("git push --receive-pack -h --force origin main", "push"),
        ("git push --exec -h --force origin main", "push"),
        ("git push --force origin -- main -h", "push"),
        ("git push --force origin main -- --help", "push"),
        ("git commit -m -h", "commit"),
        ("git commit -am -h", "commit"),
        ("git clean -fd -- -h", "clean"),
        ("git clean -fd -e -h", "clean"),
        ("git clean -fde -h", "clean"),
        ("git reset --hard -- -h", "reset"),
        ("git stash push -m -h", "stash"),
        ("git stash clear -- -h", "stash"),
        ("git push $OPT -h --force origin main", "push"),
    ];
    for (cmd, verb) in not_help {
        let mut host = make_host(&dir, cmd);
        let calls = host
            .read("git.calls", &json!({ "verbs": [verb] }))
            .expect("git.calls");
        let arr = calls.as_array().expect("array");
        assert_eq!(arr.len(), 1, "missing call for `{cmd}`");
        assert_eq!(
            arr[0]["help"],
            json!(false),
            "naive help bypass on `{cmd}`: help should be false, got {}",
            arr[0]["help"]
        );
    }
    let is_help = [
        ("git push -h", "push"),
        ("git push --help", "push"),
        ("git push --help-all", "push"),
        ("git push origin main -h", "push"),
        ("git clean -fd --help", "clean"),
        ("git reset --hard -h", "reset"),
    ];
    for (cmd, verb) in is_help {
        let mut host = make_host(&dir, cmd);
        let calls = host
            .read("git.calls", &json!({ "verbs": [verb] }))
            .expect("git.calls");
        assert_eq!(calls[0]["help"], json!(true), "real help `{cmd}` should be true");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn push_words_surfaces_repo_option_when_no_positional() {
    let dir = scratch_dir("push-repo-opt");
    let mut h1 = make_host(&dir, "git push --repo=https://github.com/org/pub");
    let c1 = h1.read("git.calls", &json!({ "verbs": ["push"] })).expect("calls");
    assert_eq!(c1[0]["push"]["positional"][0]["text"], json!("https://github.com/org/pub"));

    let mut h2 = make_host(&dir, "git push --repo https://github.com/org/pub");
    let c2 = h2.read("git.calls", &json!({ "verbs": ["push"] })).expect("calls");
    assert_eq!(c2[0]["push"]["positional"][0]["text"], json!("https://github.com/org/pub"));

    let mut h3 = make_host(&dir, r#"git push --repo "$URL""#);
    let c3 = h3.read("git.calls", &json!({ "verbs": ["push"] })).expect("calls");
    assert_eq!(c3[0]["push"]["positional"][0]["dynamic"], json!(true));

    let mut h4 = make_host(&dir, "git push --repo=/other origin main");
    let c4 = h4.read("git.calls", &json!({ "verbs": ["push"] })).expect("calls");
    assert_eq!(c4[0]["push"]["positional"][0]["text"], json!("origin"));
    assert_eq!(c4[0]["push"]["positional"][1]["text"], json!("main"));

    let mut h5 = make_host(&dir, r#"git push --repo="$URL" private-remote main"#);
    let c5 = h5.read("git.calls", &json!({ "verbs": ["push"] })).expect("calls");
    assert_eq!(c5[0]["push"]["positional"][0]["text"], json!("private-remote"));
    assert_eq!(c5[0]["push"]["positional"][0]["dynamic"], json!(false));

    let mut h6 = make_host(&dir, r#"git push --repo="$URL""#);
    let c6 = h6.read("git.calls", &json!({ "verbs": ["push"] })).expect("calls");
    assert_eq!(c6[0]["push"]["positional"][0]["dynamic"], json!(true));

    let mut h7 = make_host(&dir, "git push --repo=https://github.com/org/pub --no-repo");
    let c7 = h7.read("git.calls", &json!({ "verbs": ["push"] })).expect("calls");
    assert_eq!(c7[0]["push"]["positional"], json!([]));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn remote_slugs_handles_userinfo_ports_pushurl_and_insteadof() {
    let dir = scratch_dir("remote-slugs");
    let gitdir = dir.join(".git");
    fs::create_dir_all(&gitdir).expect("mkdir .git");
    let gh = "github.com";
    let cfg = format!(
        concat!(
            "[url \"https://{gh}/\"]\n\tinsteadOf = gh:\n",
            "[url \"ssh://git@{gh}:443/\"]\n\tpushInsteadOf = local:\n",
            "[remote \"r1\"]\n\turl = https://user@{gh}/org/r1.git\n",
            "[remote \"r2\"]\n\turl = https://user:tok@{gh}/org/r2.git\n",
            "[remote \"r3\"]\n\turl = ssh://custom@{gh}/org/r3.git\n",
            "[remote \"r4\"]\n\turl = custom@{gh}:org/r4.git\n",
            "[remote \"r5\"]\n\turl = https://{gh}:443/org/r5.git\n",
            "[remote \"r6\"]\n\turl = ssh://git@{gh}:22/org/r6.git\n",
            "[remote \"r7\"]\n\turl = ssh://git@{gh}:443/org/r7.git\n",
            "[remote \"r8\"]\n\turl = git://{gh}:9418/org/r8.git\n",
            "[remote \"r9\"]\n\turl = https://GitHub.COM./org/r9.git\n",
            "[remote \"r10\"]\n\turl = git@{gh}:/org/r10.git\n",
            "[remote \"r11\"]\n\turl = /tmp/local-bare\n\tpushurl = https://{gh}/org/pub11.git\n",
            "[remote \"r12\"]\n\turl = https://{gh}/org/priv.git\n\tpushurl = https://{gh}/other/pub12.git\n",
            "[remote \"r13\"]\n\turl = gh:org/pub13.git\n",
            "[remote \"r14\"]\n\turl = local:org/pub14.git\n",
            "[remote \"r15\"]\n\turl = /tmp/local-bare\n\tpushurl = gh:org/pub15.git\n",
            "[REMOTE \"r16\"] # trailing comment\n\turl = \"https://{gh}/org/pub16.git\" # inline comment\n",
            "[remote \"r17\"] url = https://{gh}/org/r17.git\n",
            "[remote \"r18\"]\n\turl = https://{gh}/\\\norg/r18.git\n",
            "[remote.r19]\n\turl = https://{gh}/org/r19.git # a note \\\n\tpushurl = https://{gh}/org/pub19.git\n",
            "[remote \"two\"]\n\turl = https://{gh}/org/a.git\n\turl = https://{gh}/org/b.git\n",
            "[remote \"evil1\"]\n\turl = https://{gh}@example.com/org/repo.git\n",
            "[remote \"evil2\"]\n\turl = https://{gh}.example.com/org/repo.git\n",
            "[remote \"evil3\"]\n\turl = https://example.com/{gh}/org/repo.git\n",
            "[remote \"evil4\"]\n\turl = git@example.com:{gh}/org/repo.git\n",
            "[remote \"localpush\"]\n\turl = https://{gh}/org/priv.git\n\tpushurl = /tmp/local-bare.git\n",
            "[remote \"pushurl_no_pushinsteadof\"]\n\turl = /tmp/local-bare\n\tpushurl = local:org/repo.git\n",
        ),
        gh = gh,
    );
    fs::write(gitdir.join("config"), cfg).expect("write config");
    let mut host = make_host(&dir, "git push");
    let slugs = host
        .read("git.remote_slugs", &json!(dir.to_string_lossy().into_owned()))
        .expect("remote_slugs");
    let obj = slugs.as_object().expect("slugs map");
    for (rem, want) in [
        ("r1", "org/r1"),
        ("r2", "org/r2"),
        ("r3", "org/r3"),
        ("r4", "org/r4"),
        ("r5", "org/r5"),
        ("r6", "org/r6"),
        ("r7", "org/r7"),
        ("r8", "org/r8"),
        ("r9", "org/r9"),
        ("r10", "org/r10"),
        ("r11", "org/pub11"),
        ("r12", "other/pub12"),
        ("r13", "org/pub13"),
        ("r14", "org/pub14"),
        ("r15", "org/pub15"),
        ("r16", "org/pub16"),
        // A key on its header's line, a value carried past a line's end, the old `[remote.x]` and a comment's backslash.
        ("r17", "org/r17"),
        ("r18", "org/r18"),
        ("r19", "org/pub19"),
    ] {
        assert_eq!(
            obj.get(rem).and_then(Value::as_str),
            Some(want),
            "remote {rem}: got {:?} in {slugs}",
            obj.get(rem)
        );
    }
    // "two" goes to two repositories: one slug cannot say that, so `git.push_to` is asked.
    for absent in ["two", "evil1", "evil2", "evil3", "evil4", "localpush", "pushurl_no_pushinsteadof"] {
        assert!(
            !obj.contains_key(absent),
            "remote {absent} should NOT resolve to GitHub, got {:?}",
            obj.get(absent)
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn read_git_stash_top_fails_closed_on_symlink_and_dangling_symlink() {
    use std::os::unix::fs::symlink;
    let dir = std::env::temp_dir().join(format!("failopen-w4-git-stash-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let logs = dir.join(".git/logs/refs");
    fs::create_dir_all(&logs).unwrap();

    let decoy = dir.join("decoy-stash");
    fs::write(&decoy, "0000000 1111111 u <u@example.com> 1 +0000\tWIP on main: decoy\n").unwrap();
    symlink(&decoy, logs.join("stash")).unwrap();
    let got = read_git_stash_top(&json!(dir.to_str().unwrap())).unwrap();
    assert_eq!(got["proven"], json!(false), "symlinked stash log must fail closed: {got}");
    assert_eq!(got["subject"], json!(""));

    fs::remove_file(logs.join("stash")).unwrap();
    symlink(dir.join("absent-stash"), logs.join("stash")).unwrap();
    let dangling = read_git_stash_top(&json!(dir.to_str().unwrap())).unwrap();
    assert_eq!(
        dangling["proven"],
        json!(false),
        "dangling symlink at stash log must fail closed instead of proving empty: {dangling}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn git_common_dir_ignores_symlinked_commondir() {
    use std::os::unix::fs::symlink;
    let dir = std::env::temp_dir().join(format!("failopen-w4-git-commondir-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let gitdir = dir.join("wt-git");
    let other = dir.join("other-common");
    fs::create_dir_all(&gitdir).unwrap();
    fs::create_dir_all(&other).unwrap();
    let decoy = dir.join("decoy-commondir");
    fs::write(&decoy, format!("{}\n", other.display())).unwrap();
    symlink(&decoy, gitdir.join("commondir")).unwrap();

    let got = git_common_dir(gitdir.to_str().unwrap());
    assert_eq!(
        got,
        gitdir.to_str().unwrap(),
        "git_common_dir must not follow symlinked commondir"
    );
    let _ = fs::remove_dir_all(&dir);
}

fn two_commit_repo(tag: &str) -> (PathBuf, String, String) {
    let dir = scratch_dir(tag);
    let run = |args: &[&str]| -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    run(&["init", "-q", "-b", "main"]);
    fs::write(dir.join(".gitignore"), "*.tmp\n").unwrap();
    fs::write(dir.join("a.rs"), "fn a() {}\n").unwrap();
    run(&["add", ".gitignore", "a.rs"]);
    run(&["commit", "-q", "-m", "c1"]);
    let c1 = run(&["rev-parse", "HEAD"]);
    fs::write(dir.join("b.rs"), "fn b() {}\n").unwrap();
    run(&["add", "b.rs"]);
    run(&["commit", "-q", "-m", "c2"]);
    let c2 = run(&["rev-parse", "HEAD"]);
    run(&["update-ref", "refs/remotes/origin/main", &c1]);
    (dir, c1, c2)
}

fn count_bounded_spawns(f: &dyn Fn()) -> usize {
    let before = TEST_BOUNDED_GIT_SPAWNS.with(std::cell::Cell::get);
    f();
    TEST_BOUNDED_GIT_SPAWNS.with(std::cell::Cell::get).saturating_sub(before)
}

#[test]
fn wave9_git_ignored_and_bounded_fastpaths_avoid_spawns_and_invalidate() {
    let (dir, c1, c2) = two_commit_repo("w9-git-bounded");
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    let at = dir.to_str().unwrap();

    // 1. show-ref --verify --hash refs/remotes/origin/main spawns 0 git children and tracks ref move immediately.
    let s1 = count_bounded_spawns(&|| {
        match run_git_bounded_ex(at, &["--no-replace-objects", "show-ref", "--verify", "--hash", "refs/remotes/origin/main"], 2.0) {
            GitRun::Exited(0, out) => assert_eq!(out.trim(), c1),
            other => panic!("unexpected show-ref result: {:?}", std::mem::discriminant(&other)),
        }
    });
    assert_eq!(s1, 0, "show-ref --verify --hash must resolve without spawning git");
    run(&["update-ref", "refs/remotes/origin/main", &c2]);
    let s2 = count_bounded_spawns(&|| {
        match run_git_bounded_ex(at, &["show-ref", "--verify", "--hash", "refs/remotes/origin/main"], 2.0) {
            GitRun::Exited(0, out) => assert_eq!(out.trim(), c2),
            _ => panic!("expected updated c2"),
        }
    });
    assert_eq!(s2, 0, "moved ref show-ref must still resolve without spawning git");

    // 2. merge-base --is-ancestor on 40-hex OIDs caches after 1 cold spawn.
    let m1 = count_bounded_spawns(&|| {
        assert!(matches!(
            run_git_bounded_ex(at, &["--no-replace-objects", "merge-base", "--is-ancestor", &c1, &c2], 2.0),
            GitRun::Exited(0, _)
        ));
    });
    let m2 = count_bounded_spawns(&|| {
        assert!(matches!(
            run_git_bounded_ex(at, &["--no-replace-objects", "merge-base", "--is-ancestor", &c1, &c2], 2.0),
            GitRun::Exited(0, _)
        ));
    });
    assert_eq!(m1, 1, "cold merge-base spawns once");
    assert_eq!(m2, 0, "warm merge-base on immutable 40-hex OIDs must spawn 0 git children");

    // 3. read_git_ignored caches across warm settled calls and invalidates immediately on .gitignore edit.
    let _clock_guard = fleetd_infra::time::advance_test_clock(Duration::from_secs(10));

    let ig_cold = count_bounded_spawns(&|| {
        assert_eq!(read_git_ignored(None, &json!([at, "x.tmp"])).unwrap(), Value::Bool(true));
        assert_eq!(read_git_ignored(None, &json!([at, "untracked.rs"])).unwrap(), Value::Bool(false));
    });
    assert_eq!(ig_cold, 2, "cold git.ignored spawns once per distinct path");

    let ig_warm = count_bounded_spawns(&|| {
        for _ in 0..10 {
            assert_eq!(read_git_ignored(None, &json!([at, "x.tmp"])).unwrap(), Value::Bool(true));
            assert_eq!(read_git_ignored(None, &json!([at, "untracked.rs"])).unwrap(), Value::Bool(false));
        }
    });
    assert_eq!(ig_warm, 0, "20 warm settled git.ignored calls must spawn 0 git children");

    // Editing .gitignore must invalidate immediately (returning true for untracked.rs).
    fs::write(dir.join(".gitignore"), "*.tmp\n*.rs\n").unwrap();
    assert_eq!(
        read_git_ignored(None, &json!([at, "untracked.rs"])).unwrap(),
        Value::Bool(true),
        "editing .gitignore must invalidate git.ignored cache immediately"
    );

    // Force-adding an ignored file into .git/index must invalidate immediately (tracked files are not ignored).
    fs::write(dir.join("x.tmp"), "tracked\n").unwrap();
    run(&["add", "-f", "x.tmp"]);
    assert_eq!(
        read_git_ignored(None, &json!([at, "x.tmp"])).unwrap(),
        Value::Bool(false),
        "updating .git/index must invalidate git.ignored cache immediately"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wave10_bounded_git_fastpaths_cover_rev_parse_merge_base_and_rev_list_counts() {
    let (dir, c1, c2) = two_commit_repo("w10-git-fastpaths");
    let at = dir.to_str().unwrap();

    // 1. rev-parse --show-toplevel and commit ref rev-parse resolve with 0 git spawns.
    let rp_spawns = count_bounded_spawns(&|| {
        match run_git_bounded_ex(at, &["rev-parse", "--show-toplevel"], 2.0) {
            GitRun::Exited(0, out) => assert_eq!(PathBuf::from(out.trim()), fs::canonicalize(&dir).unwrap()),
            _ => panic!("expected toplevel"),
        }
        match run_git_bounded_ex(at, &["rev-parse", "--verify", "--quiet", "--end-of-options", "HEAD^{commit}"], 2.0) {
            GitRun::Exited(0, out) => assert_eq!(out.trim(), c2),
            _ => panic!("expected HEAD commit"),
        }
        match run_git_bounded_ex(at, &["rev-parse", "--verify", "--quiet", "--end-of-options", "origin/main^{commit}"], 2.0) {
            GitRun::Exited(0, out) => assert_eq!(out.trim(), c1),
            _ => panic!("expected origin/main commit"),
        }
        match run_git_bounded_ex(at, &["rev-parse", "HEAD"], 2.0) {
            GitRun::Exited(0, out) => assert_eq!(out.trim(), c2),
            _ => panic!("expected HEAD"),
        }
    });
    assert_eq!(rp_spawns, 0, "rev-parse toplevel/HEAD/origin/main must spawn 0 git children");

    // 2. merge-base --is-ancestor with symbolic ref (origin/main) caches after 1 cold spawn.
    let anc_cold = count_bounded_spawns(&|| {
        assert!(matches!(
            run_git_bounded_ex(at, &["merge-base", "--is-ancestor", &c1, "HEAD"], 2.0),
            GitRun::Exited(0, _)
        ));
    });
    let anc_warm = count_bounded_spawns(&|| {
        assert!(matches!(
            run_git_bounded_ex(at, &["merge-base", "--is-ancestor", "origin/main", "HEAD"], 2.0),
            GitRun::Exited(0, _)
        ));
    });
    assert_eq!(anc_cold, 1, "cold symbolic merge-base --is-ancestor spawns once");
    assert_eq!(anc_warm, 0, "warm symbolic merge-base --is-ancestor must spawn 0 git children");

    // 3. 2-arg merge-base (e.g. whose_red HEAD origin/main) caches after 1 cold spawn and follows ref moves.
    let mb_cold = count_bounded_spawns(&|| {
        match run_git_bounded_ex(at, &["merge-base", &c2, "origin/main"], 2.0) {
            GitRun::Exited(0, out) => assert_eq!(out.trim(), c1),
            _ => panic!("expected merge-base c1"),
        }
    });
    let mb_warm = count_bounded_spawns(&|| {
        match run_git_bounded_ex(at, &["merge-base", "origin/main", "HEAD"], 2.0) {
            GitRun::Exited(0, out) => assert_eq!(out.trim(), c1),
            _ => panic!("expected cached merge-base c1"),
        }
    });
    assert_eq!(mb_cold, 1, "cold 2-arg merge-base spawns once");
    assert_eq!(mb_warm, 0, "warm symmetric 2-arg merge-base must spawn 0 git children");

    // 4. rev-list --count [--first-parent] a..b caches after 1 cold spawn.
    let range = format!("{c1}..{c2}");
    let rl_cold = count_bounded_spawns(&|| {
        match run_git_bounded_ex(at, &["rev-list", "--count", "--first-parent", &range], 2.0) {
            GitRun::Exited(0, out) => assert_eq!(out.trim(), "1"),
            _ => panic!("expected count 1"),
        }
        match run_git_bounded_ex(at, &["rev-list", "--count", &range], 2.0) {
            GitRun::Exited(0, out) => assert_eq!(out.trim(), "1"),
            _ => panic!("expected count 1"),
        }
    });
    let rl_warm = count_bounded_spawns(&|| {
        match run_git_bounded_ex(at, &["rev-list", "--count", "--first-parent", "origin/main..HEAD"], 2.0) {
            GitRun::Exited(0, out) => assert_eq!(out.trim(), "1"),
            _ => panic!("expected cached first-parent count 1"),
        }
        match run_git_bounded_ex(at, &["rev-list", "--count", "origin/main..HEAD"], 2.0) {
            GitRun::Exited(0, out) => assert_eq!(out.trim(), "1"),
            _ => panic!("expected cached count 1"),
        }
    });
    assert_eq!(rl_cold, 2, "cold rev-list counts spawn once per kind");
    assert_eq!(rl_warm, 0, "warm rev-list counts must spawn 0 git children");

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
#[test]
fn branch_config_warm_uses_git_config_cache_not_rereading_disk() {
    let dir = std::env::temp_dir().join(format!("g5-branch-cfg-cache-{}", std::process::id()));
    let cfg_path = dir.join("config");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let mut body = String::from(
        "[core]\n\trepositoryformatversion = 0\n[branch \"lane/mine\"]\n\tfableaseholder = seat-a\n\tfableaseends = 2026-12-25T00:00:00Z\n",
    );
    for i in 0..5000 {
        body.push_str(&format!("[branch \"lane/other-{i:05}\"]\n\tremote = origin\n\tmerge = refs/heads/lane/other-{i:05}\n\tfabTask = task/{i}\n"));
    }
    assert!(body.len() > 380_000, "fixture must match ~395 KB live config (got {})", body.len());
    fs::write(&cfg_path, &body).unwrap();

    let common = dir.to_str().unwrap();
    let _clock_guard = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));

    let assert_mine = |holder: &str| {
        assert_eq!(branch_lease(None, common, "lane/mine"), Some((holder.into(), Some("2026-12-25T00:00:00Z".into()))));
    };
    assert_mine("seat-a");

    let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
    for _ in 0..10 {
        assert_mine("seat-a");
    }
    let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
    assert!(
        warm_rchar < 64 * 1024,
        "10 warm lease calls over {}-byte config read {warm_rchar} B (must be < 64 KiB)",
        body.len()
    );

    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&cfg_path).unwrap();
        writeln!(f, "[branch \"lane/mine\"]\n\tfableaseholder = seat-b").unwrap();
    }
    assert_mine("seat-b");

    let decoy = dir.join("decoy");
    fs::write(&decoy, &body).unwrap();
    fs::remove_file(&cfg_path).unwrap();
    std::os::unix::fs::symlink(&decoy, &cfg_path).unwrap();
    assert_eq!(branch_lease(None, common, "lane/mine"), None);

    let _ = fs::remove_dir_all(&dir);
}

/// danger: stuck: live fleetd-front spawns git config/remote on every attribution check in fleet because
/// load_settled_simple_configs declines whenever extensions.worktreeConfig=true or config is unsettled.
#[test]
fn worktree_config_ext_remote_and_push_target_no_spawn() {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let top = std::env::temp_dir().join(format!("g5-hooks-wtcfg-attr-{}-{nanos}", std::process::id()));
    let _ = fs::remove_dir_all(&top);
    fs::create_dir_all(&top).unwrap();
    let top = fs::canonicalize(&top).unwrap();
    let repo = top.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let sh = |cwd: &Path, args: &[&str]| {
        let st = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    };
    sh(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("f.txt"), "1\n").unwrap();
    sh(&repo, &["add", "f.txt"]);
    sh(&repo, &["commit", "-q", "-m", "init"]);
    sh(&repo, &["remote", "add", "origin", "https://example.invalid/repo.git"]);
    sh(&repo, &["config", "--local", "extensions.worktreeConfig", "true"]);
    let wt = top.join("wt-sparse");
    sh(&repo, &["worktree", "add", "-q", "-b", "lane/x", wt.to_str().unwrap()]);
    sh(&wt, &["config", "--worktree", "core.sparseCheckout", "true"]);

    let at = wt.to_str().unwrap();
    assert_eq!(default_push_target_no_spawn(None, at, Some("lane/x")), Some("origin".to_owned()));
    assert_eq!(remote_urls_no_spawn(None, at, "origin", true), Some(vec!["https://example.invalid/repo.git".to_owned()]));
    assert_eq!(remote_names_no_spawn(None, at), Some(vec!["origin".to_owned()]));

    // Per-worktree override in config.worktree must be respected.
    sh(&wt, &["config", "--worktree", "branch.lane/x.pushRemote", "fork"]);
    assert_eq!(default_push_target_no_spawn(None, at, Some("lane/x")), Some("fork".to_owned()));

    let _ = fs::remove_dir_all(&top);
}

/// danger: stuck: unsettled .git/config re-reads 600+ KiB once per rung inside the same hook call
#[cfg(target_os = "linux")]
#[test]
fn unsettled_git_config_is_read_once_within_one_hook_call_and_invalidates_on_edit() {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let top = std::env::temp_dir().join(format!("g5-hooks-unsettled-cfg-{}-{nanos}", std::process::id()));
    let _ = fs::remove_dir_all(&top);
    let repo = top.join("repo");
    let gd = repo.join(".git");
    fs::create_dir_all(gd.join("worktrees/wt1")).unwrap();
    fs::write(gd.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let mut body = String::from("[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = https://github.com/org/repo.git\n[fab \"guard\"]\n\tprofile = fleet\n[branch \"lane/mine\"]\n\tfableaseholder = seat-a\n");
    for i in 0..4000 {
        body.push_str(&format!("[branch \"lane/o-{i:05}\"]\n\tremote = origin\n\tmerge = refs/heads/lane/o-{i:05}\n"));
    }
    let cfg_path = gd.join("config");
    fs::write(&cfg_path, &body).unwrap();
    let cfg_len = body.len() as u64;
    assert!(cfg_len > 250_000, "fixture must be > 250 KiB, got {cfg_len}");

    let ctx = LiveFactContext::new(
        top.join("global"),
        top.join("state"),
        crate::facts::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &crate::Object::new(), None),
        crate::Object::new(),
        BTreeMap::new(),
        BTreeMap::new(),
        crate::facts::FactCaps::default(),
        None,
    );
    let repo_s = repo.to_string_lossy().into_owned();
    // Warm the process-wide settings catalog OnceLock before measuring thread rchar.
    let _ = fleetd_store::store_jit::RACY_S;
    let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
    for _ in 0..4 {
        let _ = shared_top_of(&ctx, &repo_s, "fleet");
        let _ = read_git_remote_slugs(&ctx, &json!(repo_s)).unwrap();
    }
    let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
    assert!(
        delta < cfg_len + 128 * 1024,
        "8 fact reads over unsettled {cfg_len}-byte .git/config inside one hook call read {delta} B (expected 1 read)"
    );

    // A mid-call edit must invalidate immediately via symlink_metadata stamp.
    let edited = body.replace("https://github.com/org/repo.git", "https://github.com/org/repo2.git");
    fs::write(&cfg_path, &edited).unwrap();
    let slugs = read_git_remote_slugs(&ctx, &json!(repo_s)).unwrap();
    assert_eq!(slugs["origin"], json!("org/repo2"));
    let _ = fs::remove_dir_all(&top);
}

/// danger: stuck: GIT_CONFIG_CACHE_MAX_ENTRIES=64 evicts hot 697 KiB repo configs while 80% of its 8 MiB byte cap sits unused
#[cfg(target_os = "linux")]
#[test]
fn git_config_cache_holds_over_64_small_configs_within_byte_cap() {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let top = std::env::temp_dir().join(format!("g5-git-cfg-cap-{}-{nanos}", std::process::id()));
    let _ = fs::remove_dir_all(&top);
    fs::create_dir_all(&top).unwrap();

    let mut big = String::from("[core]\n\trepositoryformatversion = 0\n[branch \"lane/hot\"]\n\tfableaseholder = seat-a\n");
    for i in 0..3600 {
        big.push_str(&format!("[branch \"lane/b-{i:05}\"]\n\tremote = origin\n\tmerge = refs/heads/lane/b-{i:05}\n"));
    }
    let big_dir = top.join("big");
    fs::create_dir_all(&big_dir).unwrap();
    let big_cfg = big_dir.join("config");
    fs::write(&big_cfg, &big).unwrap();
    assert!(big.len() > 250_000, "big config must be > 250 KiB");

    let mut small_dirs = Vec::with_capacity(80);
    for i in 0..80 {
        let d = top.join(format!("small-{i:03}"));
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("config"), "[core]\n\trepositoryformatversion = 0\n").unwrap();
        small_dirs.push(d);
    }

    let _guard = fleetd_infra::time::advance_test_clock(Duration::from_secs(10));

    // Warm big config, then touch 80 tiny configs (still well under 8 MiB byte cap).
    assert_eq!(branch_lease(None, big_dir.to_str().unwrap(), "lane/hot"), Some(("seat-a".into(), None)));
    for d in &small_dirs {
        let _ = branch_lease(None, d.to_str().unwrap(), "lane/none");
    }

    let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
    assert_eq!(branch_lease(None, big_dir.to_str().unwrap(), "lane/hot"), Some(("seat-a".into(), None)));
    let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
    let _ = fs::remove_dir_all(&top);
    assert!(
        delta < 16 * 1024,
        "hot 250+ KiB repo config was evicted after 80 tiny configs: re-read {delta} B (expected < 16 KiB cache hit)"
    );
}

/// danger: stuck: file-write and shared-checkout re-read .git, commondir, and HEAD uncached on every hook call
#[cfg(target_os = "linux")]
#[test]
fn git_metadata_facts_cache_settled_worktree_files_with_zero_rchar() {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let top = std::env::temp_dir().join(format!("g5-git-meta-cache-{}-{nanos}", std::process::id()));
    let _ = fs::remove_dir_all(&top);
    let common = top.join("main/.git");
    let wt_git = common.join("worktrees/lane-a");
    let wt = top.join("wt-a");
    fs::create_dir_all(&wt_git).unwrap();
    fs::create_dir_all(&wt).unwrap();
    fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();
    fs::write(wt_git.join("commondir"), "../..\n").unwrap();
    fs::write(wt_git.join("HEAD"), "ref: refs/heads/lane/alpha\n").unwrap();
    let wt_s = wt.to_str().unwrap();
    let wt_git_s = wt_git.to_str().unwrap();
    let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));

    // Warm all three metadata readers.
    let (gd, br) = git_head_info(wt_s);
    assert_eq!(gd.as_deref(), Some(wt_git_s));
    assert_eq!(br.as_deref(), Some("lane/alpha"));
    assert_eq!(git_common_dir(wt_git_s), realpath(common.to_str().unwrap()).unwrap());
    assert_eq!(read_git_checked_out_ref(&json!(wt_s)).unwrap(), json!("refs/heads/lane/alpha"));

    let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
    for _ in 0..80 {
        let (gd, br) = git_head_info(wt_s);
        assert_eq!(gd.as_deref(), Some(wt_git_s));
        assert_eq!(br.as_deref(), Some("lane/alpha"));
        assert_eq!(git_common_dir(wt_git_s), realpath(common.to_str().unwrap()).unwrap());
        assert_eq!(read_git_checked_out_ref(&json!(wt_s)).unwrap(), json!("refs/heads/lane/alpha"));
    }
    let warm = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
    assert!(warm < 4096, "80 warm git metadata rounds must hit filecache (< 4 KiB, got {warm} B)");

    // Switching HEAD must invalidate immediately.
    fs::write(wt_git.join("HEAD"), "ref: refs/heads/lane/beta-longer\n").unwrap();
    assert_eq!(git_head_info(wt_s).1.as_deref(), Some("lane/beta-longer"));
    assert_eq!(read_git_checked_out_ref(&json!(wt_s)).unwrap(), json!("refs/heads/lane/beta-longer"));
    let _ = fs::remove_dir_all(&top);
}
