use super::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TmpDir(PathBuf);
impl TmpDir {
    fn new(tag: &str) -> Self {
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("g5-git-attr-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).expect("mkdir tmp");
        Self(p)
    }
    fn path(&self) -> &Path { &self.0 }
}
impl Drop for TmpDir {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

fn record_git<T>(f: impl FnOnce() -> T) -> (T, Vec<GitCallLog>) {
    TEST_GIT_LOG.with(|c| *c.borrow_mut() = Some(Vec::new()));
    let res = f();
    let log = TEST_GIT_LOG.with(|c| c.borrow_mut().take()).unwrap_or_default();
    (res, log)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn git_stdin(dir: &Path, args: &[&str], input: &str) {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git");
    child.stdin.as_mut().unwrap().write_all(input.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
}

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.name", "Owner Name"]);
    git(dir, &["config", "user.email", "owner@example.com"]);
}

fn commit(dir: &Path, name: &str, body: &str, msg: &str) -> String {
    fs::write(dir.join(name), body).unwrap();
    git(dir, &["add", name]);
    git(dir, &["commit", "-q", "-m", msg]);
    git(dir, &["rev-parse", "HEAD"])
}

#[test]
fn p0_1_option_injection_in_destination_and_rev_parse_never_executes_or_parses_flags() {
    let tmp = TmpDir::new("p0-1-opt");
    let bare = tmp.path().join("other.git");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare"]);

    let repo = tmp.path().join("work");
    init_repo(&repo);
    let c1 = commit(&repo, "a.txt", "1\n", "clean base");
    git(&repo, &["push", "-q", bare.to_str().unwrap(), "main"]);

    let marker = tmp.path().join("pwned");
    let payload = format!("--upload-pack=touch {}", marker.display());

    // 1. Direct target starting with `-`: must never spawn ls-remote or execute payload.
    let (res, log) = record_git(|| {
        read_git_published_tips(None, &json!({
            "at": repo.to_str().unwrap(),
            "target": payload,
            "seconds": 5.0,
        }))
        .unwrap()
    });
    assert_eq!(res["ok"], json!(false), "leading-dash target must fail closed: {res}");
    assert!(!marker.exists(), "upload-pack payload must never execute");
    assert!(
        !log.iter().any(|c| c.subcmd == "ls-remote"),
        "leading-dash destination must be rejected before spawning ls-remote: {log:?}"
    );

    // 1b. Empty target: must fail closed before spawning ls-remote.
    let (res_empty, log_empty) = record_git(|| {
        read_git_published_tips(None, &json!({
            "at": repo.to_str().unwrap(),
            "target": "",
            "seconds": 5.0,
        }))
        .unwrap()
    });
    assert_eq!(res_empty["ok"], json!(false), "empty target must fail closed: {res_empty}");
    assert!(
        !log_empty.iter().any(|c| c.subcmd == "ls-remote"),
        "empty destination must be rejected before spawning ls-remote: {log_empty:?}"
    );

    // 2. Remote URL in .git/config starting with `-`: must never spawn ls-remote or execute payload.
    git(&repo, &["config", "remote.evil.url", &payload]);
    let (res2, log2) = record_git(|| {
        read_git_published_tips(None, &json!({
            "at": repo.to_str().unwrap(),
            "target": "evil",
            "seconds": 5.0,
        }))
        .unwrap()
    });
    assert_eq!(res2["ok"], json!(false), "leading-dash remote URL must fail closed: {res2}");
    assert!(!marker.exists(), "configured upload-pack payload must never execute");
    assert!(
        !log2.iter().any(|c| c.subcmd == "ls-remote"),
        "leading-dash configured URL must be rejected before spawning ls-remote: {log2:?}"
    );

    // 3. Remote literally named `-v`: `--` before <target>/<name> lets remote get-url read it cleanly.
    git(&repo, &["remote", "add", "--", "-v", bare.to_str().unwrap()]);
    let dash_pub = read_git_published_tips(None, &json!({
        "at": repo.to_str().unwrap(),
        "target": "-v",
        "seconds": 5.0,
    }))
    .unwrap();
    assert_eq!(dash_pub["ok"], json!(true), "remote named -v must resolve via `--`: {dash_pub}");
    assert!(dash_pub["commits"].as_array().unwrap().contains(&json!(c1)), "{dash_pub}");

    let mut upstream_settings = std::collections::BTreeMap::new();
    upstream_settings.insert(
        "judge.attribution_upstreams".to_string(),
        json!([bare.to_str().unwrap()]),
    );
    let upstream_ctx = LiveFactContext::new(
        repo.join("g"),
        repo.join("s"),
        super::super::Scalars::from_payload_with_seat(
            crate::Event::PreToolUse,
            &json!({ "hook_event_name": "PreToolUse", "tool_name": "Bash", "cwd": repo.to_str().unwrap(), "tool_input": { "command": "git status" } }).as_object().unwrap().clone(),
            None,
        ),
        json!({}).as_object().unwrap().clone(),
        Default::default(),
        upstream_settings,
        super::super::FactCaps::default(),
        None,
    );
    let other = read_git_other_remote_tips(
        Some(&upstream_ctx),
        &json!({
            "at": repo.to_str().unwrap(),
            "target": "origin",
            "destination": null,
            "seconds": 5.0,
        }),
    )
    .unwrap();
    assert!(
        other.as_array().unwrap().contains(&json!(c1)),
        "other_remote_tips must pass `--` before remote name `-v` (with the -v URL named as the upstream): {other}"
    );

    // 4. rev-parse --verify must pass --end-of-options so flag-like revs are never parsed as options.
    let rp = read_git_rev_parse(None, &json!({
        "at": repo.to_str().unwrap(),
        "rev": "--git-path=foo",
        "seconds": 5.0,
    }))
    .unwrap();
    assert_ne!(
        rp["rc"],
        json!(0),
        "rev-parse --verify must reject flag-like rev via --end-of-options: {rp}"
    );
}

#[test]
fn p0_3b_git_replace_cannot_hide_ai_credit_on_live_scan_path() {
    let tmp = TmpDir::new("p0-3b-replace");
    let repo = tmp.path().join("work");
    init_repo(&repo);
    let base = commit(&repo, "a.txt", "0\n", "clean base");
    let bad = commit(&repo, "b.txt", "1\n", "work\n\nCo-Authored-By: Claude <bot@example.com>");
    let tree = git(&repo, &["rev-parse", "HEAD^{tree}"]);
    let clean_copy = git(&repo, &["commit-tree", &tree, "-p", &base, "-m", "clean replacement"]);
    git(&repo, &["replace", &bad, &clean_copy]);

    // Both live scan branches: stdin (non-empty excluded) and non-stdin (empty excluded).
    for excluded in [vec![base.clone()], Vec::new()] {
        let scan = read_git_scan_commits(None, &json!({
            "at": repo.to_str().unwrap(),
            "revs": [bad],
            "excluded": excluded,
            "cap": 200,
            "seconds": 5.0,
            "marks": ["anthropic"],
            "models": ["claude"],
        }))
        .unwrap();
        assert_eq!(scan["rc"], json!(0), "{scan}");
        assert_eq!(
            scan["hit"][0],
            json!(bad),
            "git replace must never hide an AI-credited commit on live scan path: {scan}"
        );
    }
}

#[test]
fn p0_3c_scan_commits_supports_ref_selectors_and_rejects_unknown_flags() {
    let tmp = TmpDir::new("p0-3c-sel");
    let repo = tmp.path().join("work");
    init_repo(&repo);
    let base = commit(&repo, "a.txt", "0\n", "clean base");

    git(&repo, &["checkout", "-q", "-b", "side-ai"]);
    let side_bad = commit(&repo, "side.txt", "1\n", "side\n\nCo-Authored-By: Claude <bot@example.com>");

    git(&repo, &["checkout", "-q", "--detach", &base]);
    let tag_bad = commit(&repo, "tag.txt", "2\n", "tagged\n\nCo-Authored-By: Claude <bot@example.com>");
    git(&repo, &["tag", "v-dirty", &tag_bad]);
    git(&repo, &["checkout", "-q", "main"]);

    // --branches finds side-ai while HEAD (main) is clean.
    let by_branches = read_git_scan_commits(None, &json!({
        "at": repo.to_str().unwrap(),
        "revs": ["--branches"],
        "excluded": [base],
        "cap": 200,
        "seconds": 5.0,
        "marks": ["anthropic"],
        "models": ["claude"],
    }))
    .unwrap();
    assert_eq!(by_branches["rc"], json!(0), "--branches must scan all branches: {by_branches}");
    assert_eq!(by_branches["hit"][0], json!(side_bad), "{by_branches}");

    // --tags finds v-dirty while HEAD (main) is clean (also with empty excluded / non-stdin path).
    for excluded in [vec![base.clone()], Vec::new()] {
        let by_tags = read_git_scan_commits(None, &json!({
            "at": repo.to_str().unwrap(),
            "revs": ["--tags"],
            "excluded": excluded,
            "cap": 200,
            "seconds": 5.0,
            "marks": ["anthropic"],
            "models": ["claude"],
        }))
        .unwrap();
        assert_eq!(by_tags["rc"], json!(0), "--tags must scan all tags: {by_tags}");
        assert_eq!(by_tags["hit"][0], json!(tag_bad), "{by_tags}");
    }

    // --all finds unpublished AI commit across all refs.
    let by_all = read_git_scan_commits(None, &json!({
        "at": repo.to_str().unwrap(),
        "revs": ["--all"],
        "excluded": [base],
        "cap": 200,
        "seconds": 5.0,
        "marks": ["anthropic"],
        "models": ["claude"],
    }))
    .unwrap();
    assert_eq!(by_all["rc"], json!(0), "--all must scan all refs: {by_all}");
    assert!(by_all["hit"].is_array(), "{by_all}");

    // Combined selector + explicit ref (`HEAD` + `--tags` as emitted for --follow-tags).
    let by_combo = read_git_scan_commits(None, &json!({
        "at": repo.to_str().unwrap(),
        "revs": ["HEAD", "--tags"],
        "excluded": [base],
        "cap": 200,
        "seconds": 5.0,
        "marks": ["anthropic"],
        "models": ["claude"],
    }))
    .unwrap();
    assert_eq!(by_combo["rc"], json!(0), "HEAD + --tags must scan both: {by_combo}");
    assert_eq!(by_combo["hit"][0], json!(tag_bad), "{by_combo}");

    // Unknown leading-`-` option must fail closed (Null), never return rc != 0.
    let bad_flag = read_git_scan_commits(None, &json!({
        "at": repo.to_str().unwrap(),
        "revs": ["--upload-pack=evil"],
        "excluded": [],
        "cap": 200,
        "seconds": 5.0,
        "marks": ["anthropic"],
        "models": ["claude"],
    }))
    .unwrap();
    assert!(bad_flag.is_null(), "unknown leading-dash rev must fail closed as Null: {bad_flag}");
}

#[test]
fn scan_commits_uses_stdin_for_large_excluded_set_without_argv_explosion() {
    let tmp = TmpDir::new("scan-stdin");
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let base = commit(&repo, "base.txt", "0\n", "legacy\n\nCo-Authored-By: Claude <bot@example.com>");
    let mut excluded = vec![base.clone()];
    for i in 1..400 {
        excluded.push(format!("{i:040x}"));
    }
    // Only valid SHAs exist in git; create 400 refs pointing to `base` and duplicate/distinct commits.
    let mut real_excluded = vec![base.clone()];
    for i in 0..5 {
        let c = commit(&repo, "f.txt", &format!("{i}\n"), &format!("published {i}"));
        real_excluded.push(c);
    }
    // Duplicate the 6 real commits to 600 entries to simulate large excluded lists cleanly.
    let mut large_excluded = Vec::with_capacity(600);
    while large_excluded.len() < 600 {
        large_excluded.extend(real_excluded.iter().cloned());
    }
    large_excluded.truncate(600);
    let tip_clean = commit(&repo, "clean.txt", "ok\n", "clean commit");

    let (ans, log) = record_git(|| {
        read_git_scan_commits(None, &json!({
            "at": repo.to_str().unwrap(),
            "revs": [tip_clean],
            "excluded": large_excluded,
            "cap": 200,
            "seconds": 5.0,
            "marks": ["anthropic"],
            "models": ["claude"],
        }))
        .unwrap()
    });
    assert_eq!(ans, json!({ "rc": 0, "hit": null }));
    assert_eq!(log.len(), 1, "expected 1 rev-list call, got {log:?}");
    assert!(log[0].had_stdin, "rev-list must feed excluded commits via --stdin, got {log:?}");
    assert!(log[0].argc <= 16, "rev-list must not explode argv ({} args): {log:?}", log[0].argc);

    let tip_bad = commit(&repo, "bad.txt", "bad\n", "bad\n\nCo-Authored-By: Claude <bot@example.com>");
    let (bad_ans, bad_log) = record_git(|| {
        read_git_scan_commits(None, &json!({
            "at": repo.to_str().unwrap(),
            "revs": [tip_bad],
            "excluded": large_excluded,
            "cap": 200,
            "seconds": 5.0,
            "marks": ["anthropic"],
            "models": ["claude"],
        }))
        .unwrap()
    });
    assert_eq!(bad_ans["rc"], json!(0));
    assert_eq!(bad_ans["hit"][0], json!(tip_bad));
    assert!(bad_log[0].had_stdin && bad_log[0].argc <= 16);
}

#[test]
fn published_tips_skips_rev_parse_peel_and_uses_for_each_ref_locally() {
    let tmp = TmpDir::new("pub-perf");
    let bare = tmp.path().join("origin.git");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare"]);

    let repo = tmp.path().join("work");
    init_repo(&repo);
    let base = commit(&repo, "a.txt", "0\n", "base\n\nCo-Authored-By: Claude <bot@example.com>");
    let c2 = commit(&repo, "b.txt", "1\n", "second");
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "main"]);

    // Seed 250 refs on the bare remote (with duplicate OIDs) plus an annotated tag + nested tag.
    let mut updates = String::new();
    for i in 0..250 {
        let oid = if i % 2 == 0 { &base } else { &c2 };
        updates.push_str(&format!("create refs/heads/lane/b{i} {oid}\n"));
    }
    git_stdin(&bare, &["update-ref", "--stdin"], &updates);
    git(&repo, &["tag", "-a", "-m", "t1", "v1", &base]);
    let t1 = git(&repo, &["rev-parse", "refs/tags/v1"]);
    git(&repo, &["tag", "-a", "-m", "t2", "v2", &t1]);
    git(&repo, &["push", "-q", "origin", "refs/tags/v1", "refs/tags/v2"]);

    // 1. Bare local remote: must NOT spawn rev-parse peel, must bound argv <= 16, and must peel tags.
    let (res, log) = record_git(|| {
        read_git_published_tips(None, &json!({
            "at": repo.to_str().unwrap(),
            "target": "origin",
            "seconds": 5.0,
        }))
        .unwrap()
    });
    assert_eq!(res["ok"], json!(true));
    let commits: Vec<&str> = res["commits"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert!(commits.contains(&base.as_str()) && commits.contains(&c2.as_str()), "missing published commits: {commits:?}");
    assert!(
        !log.iter().any(|c| c.subcmd == "rev-parse"),
        "live_commits must not spawn rev-parse peel: {log:?}"
    );
    assert!(
        log.iter().all(|c| c.argc <= 16),
        "published_tips must not explode argv: {log:?}"
    );

    // 2. Local `.` push with commit-only refs: single for-each-ref (no ls-remote, no cat-file, no rev-parse).
    git(&repo, &["tag", "-d", "v1", "v2"]);
    let (dot_res, dot_log) = record_git(|| {
        read_git_published_tips(None, &json!({
            "at": repo.to_str().unwrap(),
            "target": ".",
            "seconds": 5.0,
        }))
        .unwrap()
    });
    assert_eq!(dot_res["ok"], json!(true));
    assert!(
        !dot_log.iter().any(|c| matches!(c.subcmd.as_str(), "ls-remote" | "cat-file" | "rev-parse")),
        "dot push with commit refs must use for-each-ref directly without ls-remote/cat-file/rev-parse: {dot_log:?}"
    );
}

#[test]
fn resolve_local_oids_serves_settled_object_store_from_oid_reads_cache() {
    let tmp = TmpDir::new("oid-reads");
    let repo = tmp.path().join("work");
    init_repo(&repo);
    let c1 = commit(&repo, "a.txt", "1\n", "first");
    let c2 = commit(&repo, "b.txt", "2\n", "second");
    git(&repo, &["tag", "-a", "-m", "v1", "v1", &c2]);
    let tag_oid = git(&repo, &["rev-parse", "v1^{tag}"]);
    let missing = "0".repeat(40);
    let oids = vec![c1.clone(), c2.clone(), tag_oid.clone(), missing.clone()];
    let budget = || Budget::from_seconds(5.0, None, Duration::ZERO).unwrap();
    let mut want = vec![c1.clone(), c2.clone()];
    want.sort();

    // Cold read: cat-file batch-checks for the kinds and the tag peel.
    let (first, cold) = record_git(|| resolve_local_oids(repo.to_str().unwrap(), &oids, budget()).unwrap());
    assert_eq!(first, want, "commit + peeled tag resolve to their commits, missing stays absent: {first:?}");
    assert!(
        cold.iter().any(|c| c.subcmd == "cat-file"),
        "cold resolve must read the object store live: {cold:?}"
    );

    // Settled store: the same oids cost no git child at all — only the stamp pass runs.
    let (second, warm) = record_git(|| resolve_local_oids(repo.to_str().unwrap(), &oids, budget()).unwrap());
    assert_eq!(second, want);
    assert!(warm.is_empty(), "settled object store must spawn no git child: {warm:?}");

    // A new commit moves the object-store stamp: the next read goes live again and sees it.
    let c3 = commit(&repo, "c.txt", "3\n", "third");
    let oids2 = vec![c1.clone(), c2.clone(), c3.clone(), tag_oid.clone(), missing.clone()];
    let mut want2 = vec![c1.clone(), c2.clone(), c3.clone()];
    want2.sort();
    let (third, moved) = record_git(|| resolve_local_oids(repo.to_str().unwrap(), &oids2, budget()).unwrap());
    assert_eq!(third, want2, "a moved object store must re-resolve live: {third:?}");
    assert!(
        moved.iter().any(|c| c.subcmd == "cat-file"),
        "moved object store must not be served from held answers: {moved:?}"
    );
    let (fourth, warm2) = record_git(|| resolve_local_oids(repo.to_str().unwrap(), &oids2, budget()).unwrap());
    assert_eq!(fourth, want2);
    assert!(warm2.is_empty(), "re-settled object store must spawn no git child: {warm2:?}");

}

#[test]
fn bare_push_resolves_push_remote_in_one_config_call_with_regex_metachars() {
    let tmp = TmpDir::new("cfg-single");
    let bare = tmp.path().join("origin.git");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare"]);

    let repo = tmp.path().join("work");
    init_repo(&repo);
    commit(&repo, "a.txt", "0\n", "base");
    git(&repo, &["checkout", "-q", "-b", "lane/Foo.Bar+1"]);
    git(&repo, &["remote", "add", "up", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "up", "lane/Foo.Bar+1"]);
    git(&repo, &["config", "branch.lane/Foo.Bar+1.remote", "up"]);
    // Distractor branch with lowercased name must NOT match case-sensitive subsection.
    git(&repo, &["config", "branch.lane/foo.bar+1.pushRemote", "wrong"]);

    let (res, log) = record_git(|| {
        read_git_published_tips(None, &json!({
            "at": repo.to_str().unwrap(),
            "target": null,
            "seconds": 5.0,
        }))
        .unwrap()
    });
    assert_eq!(res["ok"], json!(true));
    assert_eq!(res["target"], json!("up"));
    let cfg_calls = log.iter().filter(|c| c.subcmd == "config").count();
    assert!(cfg_calls <= 1, "bare push must resolve target in at most 1 git config call, got {log:?}");
}

#[test]
fn non_commit_refs_fail_closed_and_deleted_remote_branch_never_cached() {
    let tmp = TmpDir::new("fail-closed");
    let bare = tmp.path().join("origin.git");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare"]);

    let repo = tmp.path().join("work");
    init_repo(&repo);
    let c1 = commit(&repo, "a.txt", "0\n", "clean");
    let ai = commit(&repo, "b.txt", "1\n", "ai\n\nCo-Authored-By: Claude <bot@example.com>");
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "main"]);

    // 1. Live push sees `ai` published; deleting the remote branch must immediately remove it (no stale cache).
    let first = read_git_published_tips(None, &json!({
        "at": repo.to_str().unwrap(),
        "target": "origin",
        "seconds": 5.0,
    }))
    .unwrap();
    assert_eq!(first["ok"], json!(true));
    assert!(first["commits"].as_array().unwrap().iter().any(|v| v == &json!(ai)));

    git(&bare, &["update-ref", "refs/heads/main", &c1]);
    let second = read_git_published_tips(None, &json!({
        "at": repo.to_str().unwrap(),
        "target": "origin",
        "seconds": 5.0,
    }))
    .unwrap();
    assert_eq!(second["ok"], json!(true));
    assert!(
        !second["commits"].as_array().unwrap().iter().any(|v| v == &json!(ai)),
        "deleted/rewound remote commit must NEVER stay cached as published: {second}"
    );

    // 2. A ref pointing to a tree object must fail closed (ok: false), not silently skip.
    let tree = git(&repo, &["rev-parse", "HEAD^{tree}"]);
    git(&bare, &["update-ref", "refs/snap/tree", &tree]);
    let with_tree = read_git_published_tips(None, &json!({
        "at": repo.to_str().unwrap(),
        "target": "origin",
        "seconds": 5.0,
    }))
    .unwrap();
    assert_eq!(with_tree["ok"], json!(false), "tree ref must fail closed: {with_tree}");
}

fn push_ctx(cwd: &Path, command: &str) -> LiveFactContext {
    let payload = json!({
        "hook_event_name": "PreToolUse", "tool_name": "Bash", "cwd": cwd.to_str().unwrap(),
        "tool_input": { "command": command },
    })
    .as_object()
    .unwrap()
    .clone();
    let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, None);
    let mut settings = std::collections::BTreeMap::new();
    settings.insert("judge.attribution_marks".to_string(), json!(["anthropic"]));
    settings.insert("judge.attribution_models".to_string(), json!(["claude"]));
    LiveFactContext::new(cwd.join("g"), cwd.join("s"), scalars, payload, Default::default(), settings,
        super::super::FactCaps::default(), None)
}

fn clean_ask(at: &str, target: Option<&str>) -> Value {
    json!({ "at": at, "target": target, "seconds": 5.0 })
}

fn clean_repo(tag: &str) -> (TmpDir, PathBuf) {
    let tmp = TmpDir::new(tag);
    let repo = tmp.path().join("work");
    init_repo(&repo);
    let repo = fs::canonicalize(&repo).unwrap();
    commit(&repo, "a.txt", "0\n", "clean root");
    // A network destination: the clean path never reads it, and a live read of it fails.
    git(&repo, &["remote", "add", "origin", "https://127.0.0.1:9/fleet/x.git"]);
    (tmp, repo)
}

#[test]
fn clean_history_push_skips_the_destination_and_scan_reads_past_held_tips_uncapped() {
    let (tmp, repo) = clean_repo("clean-skip");
    let tip = commit(&repo, "b.txt", "1\n", "clean work mentioning claude in prose");
    let at = repo.to_str().unwrap();
    let ctx = push_ctx(&repo, "git push origin main");
    let ask = clean_ask(at, Some("origin"));

    // 1. A wholly clean history: no destination read, nothing taken as published, the pushed tip held clean.
    let (res, log) = record_git(|| read_git_published_tips(Some(&ctx), &ask).unwrap());
    assert_eq!((&res["clean"], &res["ok"]), (&json!(true), &json!(false)), "{res}");
    assert!(res["commits"].as_array().unwrap().contains(&json!(tip)), "{res}");
    assert!(
        !log.iter().any(|c| matches!(c.subcmd.as_str(), "ls-remote" | "ls-remote-bg")),
        "a clean history must not read the destination: {log:?}"
    );
    // 2. Held: zero rev-list calls (every source is already a held clean tip) and no scan.
    let (again, log2) = record_git(|| read_git_published_tips(Some(&ctx), &ask).unwrap());
    assert_eq!(again["clean"], json!(true), "{again}");
    assert_eq!(log2.iter().filter(|c| c.subcmd == "rev-list").count(), 0, "a held tip costs zero rev-list calls: {log2:?}");

    // 3. The ref moved past the held tips: a credit under more commits than `cap` is still read.
    let bad = commit(&repo, "c.txt", "2\n", "credited\n\nCo-Authored-By: Claude <bot@example.com>");
    let mut top = String::new();
    for i in 0..3 {
        top = commit(&repo, "d.txt", &format!("{i}\n"), "clean on top");
    }
    let scan = read_git_scan_commits(None, &json!({
        "at": at, "revs": [top], "excluded": again["commits"], "cap": 1, "seconds": 5.0,
        "marks": ["anthropic"], "models": ["claude"],
    }))
    .unwrap();
    assert_eq!(scan["hit"][0], json!(bad), "past held clean tips every commit is read, not the first cap: {scan}");

    // 4. A credited history is never skipped: the destination read runs via the non-blocking network cache path.
    let (live, log3) = record_git(|| read_git_published_tips(Some(&ctx), &ask).unwrap());
    assert!(live.get("clean").is_none(), "{live}");
    assert!(!log3.iter().any(|c| c.subcmd == "ls-remote"), "network ls-remote must stay off hook thread: {log3:?}");
    assert!(log3.iter().any(|c| c.subcmd == "ls-remote-bg"), "credited history must consult network ls-remote path: {log3:?}");

    // 5. Local destinations are always read live: `.`, and a local bare whose config asks for ls-remote.
    let (clean_tmp, clean) = clean_repo("clean-local");
    let bare = clean_tmp.path().join("hidden.git");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare"]);
    git(&bare, &["config", "uploadpack.hideRefs", "refs/hidden/"]);
    git(&clean, &["remote", "add", "hidden", bare.to_str().unwrap()]);
    let cat = clean.to_str().unwrap();
    let dot = read_git_published_tips(Some(&push_ctx(&clean, "git push . HEAD:refs/heads/x")), &clean_ask(cat, Some("."))).unwrap();
    assert!(dot.get("clean").is_none(), "{dot}");
    let (hidden, hlog) = record_git(|| {
        read_git_published_tips(Some(&push_ctx(&clean, "git push hidden main")), &clean_ask(cat, Some("hidden"))).unwrap()
    });
    assert!(hidden.get("clean").is_none() && hlog.iter().any(|c| c.subcmd == "ls-remote"), "{hidden} {hlog:?}");
    drop(tmp);
}

#[test]
fn clean_history_path_only_reads_a_push_whose_command_line_names_its_refs() {
    let (_tmp, repo) = clean_repo("clean-select");
    commit(&repo, "b.txt", "1\n", "clean work");
    let at = repo.to_str().unwrap();
    let clean = |command: &str, target: Option<&str>| -> Value {
        let (res, log) = record_git(|| read_git_published_tips(Some(&push_ctx(&repo, command)), &clean_ask(at, target)).unwrap());
        assert!(!log.iter().any(|c| c.subcmd == "ls-remote"), "{command}: network ls-remote must not block hook thread: {log:?}");
        assert_eq!(res.get("clean").is_some(), !log.iter().any(|c| c.subcmd == "ls-remote-bg"), "{command}: {res} {log:?}");
        res
    };
    assert_eq!(clean("git push origin main", Some("origin"))["clean"], json!(true));
    for (command, target) in [
        ("git push", None),
        ("git push origin", Some("origin")),
        ("git push --all origin", Some("origin")),
        ("git push --tags origin main", Some("origin")),
        ("git push --fol origin main", Some("origin")),
        ("git push --mirror origin", Some("origin")),
        ("git push origin :", Some("origin")),
    ] {
        assert!(clean(command, target).get("clean").is_none(), "{command} selects refs the command line does not name");
    }
    git(&repo, &["config", "remote.origin.push", "refs/heads/other:refs/heads/main"]);
    assert!(clean("git push", None).get("clean").is_none(), "a bare push under remote.origin.push");
    assert!(clean("git push origin main", Some("origin")).get("clean").is_none(), "a named push under remote.origin.push");
}

#[test]
fn a_held_tip_that_fails_to_read_never_answers_the_push_fails_on_its_own() {
    let (_tmp, repo) = clean_repo("clean-pruned");
    let at = repo.to_str().unwrap();
    git(&repo, &["checkout", "-q", "-b", "side"]);
    let side = commit(&repo, "s.txt", "1\n", "clean side work");
    let held = read_git_published_tips(Some(&push_ctx(&repo, "git push origin side")), &clean_ask(at, Some("origin"))).unwrap();
    assert_eq!(held["clean"], json!(true), "{held}");
    assert!(held["commits"].as_array().unwrap().contains(&json!(side)), "{held}");
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["branch", "-q", "-D", "side"]);
    git(&repo, &["reflog", "expire", "--expire=now", "--all"]);
    git(&repo, &["gc", "-q", "--prune=now"]);
    let bad = commit(&repo, "c.txt", "2\n", "credited\n\nCo-Authored-By: Claude <bot@example.com>");
    let scan = read_git_scan_commits(None, &json!({
        "at": at, "revs": [bad], "excluded": held["commits"], "cap": 200, "seconds": 5.0,
        "marks": ["anthropic"], "models": ["claude"],
    }))
    .unwrap();
    assert_eq!(scan["hit"][0], json!(bad), "a held tip that fails to read must not answer rc != 0: {scan}");
}

#[test]
fn a_proof_evicted_between_the_two_facts_reads_the_whole_history_uncapped() {
    let (_tmp, repo) = clean_repo("clean-evicted");
    commit(&repo, "b.txt", "1\n", "clean work");
    let at = repo.to_str().unwrap();
    let answer = read_git_published_tips(Some(&push_ctx(&repo, "git push origin main")), &clean_ask(at, Some("origin"))).unwrap();
    assert_eq!(answer["clean"], json!(true), "{answer}");
    super::super::attribution_clean::forget(at, &super::super::attribution_clean::words_key(&["anthropic".into()], &["claude".into()]));
    let bad = commit(&repo, "c.txt", "2\n", "credited\n\nCo-Authored-By: Claude <bot@example.com>");
    let mut top = String::new();
    for i in 0..3 {
        top = commit(&repo, "d.txt", &format!("{i}\n"), "clean on top");
    }
    let scan = read_git_scan_commits(None, &json!({
        "at": at, "revs": [top], "excluded": answer["commits"], "cap": 1, "seconds": 5.0,
        "marks": ["anthropic"], "models": ["claude"],
    }))
    .unwrap();
    assert!(scan.is_null() || scan["hit"][0] == json!(bad), "an evicted proof must refuse or cannot-decide, never pass: {scan}");
}

#[test]
fn a_range_or_exclusion_source_never_holds_a_tip_over_a_credited_commit() {
    for poison in ["{c1}..lane", "lane ^{c1}", "+{c1}..lane:refs/heads/x"] {
        let (_tmp, repo) = clean_repo("clean-poison");
        let at = repo.to_str().unwrap();
        git(&repo, &["checkout", "-q", "-b", "lane"]);
        let c1 = commit(&repo, "c.txt", "1\n", "credited\n\nCo-Authored-By: Claude <bot@example.com>");
        let c2 = commit(&repo, "d.txt", "2\n", "clean on top");
        let words = poison.replace("{c1}", &c1);
        let first = read_git_published_tips(Some(&push_ctx(&repo, &format!("git push origin {words}"))), &clean_ask(at, Some("origin"))).unwrap();
        let plain = read_git_published_tips(Some(&push_ctx(&repo, "git push origin lane")), &clean_ask(at, Some("origin"))).unwrap();
        assert!(plain.get("clean").is_none(), "after {words}, a plain push of a credited history must not be clean: {plain}");
        let excluded = first["commits"].as_array().unwrap().iter().chain(plain["commits"].as_array().unwrap()).cloned().collect::<Vec<_>>();
        let scan = read_git_scan_commits(None, &json!({
            "at": at, "revs": [c2], "excluded": excluded, "cap": 200, "seconds": 5.0,
            "marks": ["anthropic"], "models": ["claude"],
        }))
        .unwrap();
        assert_eq!(scan["hit"][0], json!(c1), "after {words}, the credited commit must be found: {scan}");
        assert!(first.get("clean").is_none(), "{words}: revision syntax must take the live read: {first}");
        // The not-clean mark is keyed by the resolved commit: the same tip named by its id skips the walk.
        let (by_id, log) = record_git(|| {
            read_git_published_tips(Some(&push_ctx(&repo, &format!("git push origin {c2}:refs/heads/y"))), &clean_ask(at, Some("origin"))).unwrap()
        });
        assert!(by_id.get("clean").is_none(), "{by_id}");
        // The clean walk feeds its sources on stdin; the one capped scan of a push about to refuse does not.
        assert!(!log.iter().any(|c| c.subcmd == "rev-list" && c.had_stdin), "a tip marked not clean by name is not walked again by id: {log:?}");
    }
}

#[test]
fn clean_history_path_reads_only_sources_that_resolve_to_one_commit() {
    let (_tmp, repo) = clean_repo("clean-revsyntax");
    let at = repo.to_str().unwrap();
    git(&repo, &["checkout", "-q", "-b", "lane"]);
    let c1 = commit(&repo, "c.txt", "1\n", "clean one");
    let c2 = commit(&repo, "d.txt", "2\n", "clean two");
    git(&repo, &["tag", "-a", "-m", "t", "tg"]);
    let clean = |words: &str| -> Value {
        super::super::attribution_clean::forget(at, &super::super::attribution_clean::words_key(&["anthropic".into()], &["claude".into()]));
        read_git_published_tips(Some(&push_ctx(&repo, &format!("git push origin {words}"))), &clean_ask(at, Some("origin"))).unwrap()
    };
    for words in [
        format!("{c1}..lane"),
        format!("{c1}...lane"),
        "lane^!".to_string(),
        "lane^@".to_string(),
        "lane^-".to_string(),
        format!("+^{c1}:refs/heads/x"),
        format!("lane ^{c1}"),
        "nope".to_string(),
    ] {
        assert!(clean(&words).get("clean").is_none(), "{words} names no single commit: the live read");
    }
    for words in ["lane".to_string(), format!("{c2}:refs/heads/x"), "lane~0:refs/heads/y".to_string(), "tg".to_string(), format!("+{c1}:refs/heads/z")] {
        let res = clean(&words);
        assert_eq!(res["clean"], json!(true), "{words} names one commit: the fast path: {res}");
    }
}

fn ls_remote_refresh_count(key: &LsRemoteKey) -> u64 {
    let (lock, _) = ls_remote_refresh_signal();
    lock.lock().unwrap_or_else(|e| e.into_inner()).get(key).copied().unwrap_or(0)
}

fn wait_for_ls_remote_refresh(key: &LsRemoteKey, prev: u64, max_wait: Duration) -> u64 {
    let (lock, cv) = ls_remote_refresh_signal();
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let (guard, timed) = cv
        .wait_timeout_while(guard, max_wait, |counts| counts.get(key).copied().unwrap_or(0) <= prev)
        .unwrap_or_else(|e| e.into_inner());
    let now = guard.get(key).copied().unwrap_or(0);
    assert!(
        !timed.timed_out() && now > prev,
        "timed out waiting for background ls-remote refresh (prev={prev}, now={now})"
    );
    now
}

fn age_ls_remote_cache_entry(key: &LsRemoteKey, age: Duration) {
    let mut cache = ls_remote_cache().lock().unwrap_or_else(|e| e.into_inner());
    let entry = cache.entries.get_mut(key).expect("expected cached ls-remote entry");
    entry.1 = Instant::now().checked_sub(age).expect("instant checked_sub");
}

#[test]
fn cold_and_warm_network_ls_remote_never_blocks_hook_path() {
    use std::fs::OpenOptions;
    use std::os::unix::fs::PermissionsExt;

    let tmp = TmpDir::new("net-ls-remote-cache");
    let bare = tmp.path().join("origin.git");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare"]);

    let repo = tmp.path().join("work");
    init_repo(&repo);
    let legacy_ai = commit(&repo, "legacy.txt", "0\n", "legacy\n\nCo-Authored-By: Claude <bot@example.com>");
    git(&repo, &["push", "-q", bare.to_str().unwrap(), "main"]);

    // Configure a network remote (`ssh://...`) whose transport is gated by a FIFO so any
    // synchronous `ls-remote` on the hook thread blocks instead of returning immediately.
    let count_file = tmp.path().join("ssh_count.txt");
    let done_file = tmp.path().join("ssh_done.txt");
    let gate_fifo = tmp.path().join("ssh_gate.fifo");
    let mkfifo = Command::new("mkfifo").arg(&gate_fifo).status().expect("mkfifo");
    assert!(mkfifo.success(), "mkfifo failed");

    let wrapper = tmp.path().join("ssh-wrap.sh");
    let script = format!(
        "#!/bin/sh\nprintf '1\\n' >> '{}'\nif [ -p '{}' ]; then\n  timeout 15 cat '{}' >/dev/null 2>&1 || true\nfi\nprintf 'done\\n' > '{}'\nexec git-upload-pack '{}'\n",
        count_file.display(),
        gate_fifo.display(),
        gate_fifo.display(),
        done_file.display(),
        bare.display(),
    );
    fs::write(&wrapper, script).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let ssh_count = || -> usize {
        fs::read_to_string(&count_file).map(|s| s.lines().count()).unwrap_or(0)
    };

    git(&repo, &["remote", "add", "origin", "ssh://slow.test/repo.git"]);
    git(&repo, &["config", "ssh.variant", "simple"]);
    git(&repo, &["config", "core.sshCommand", wrapper.to_str().unwrap()]);
    git(&repo, &["update-ref", "refs/remotes/origin/main", &legacy_ai]);

    let clean_tip = commit(&repo, "clean.txt", "1\n", "clean commit on top of legacy");
    git(&repo, &["checkout", "-q", "-b", "lane/dirty", &legacy_ai]);
    let dirty_ai = commit(&repo, "dirty.txt", "2\n", "new dirty\n\nCo-Authored-By: Claude <bot@example.com>");
    git(&repo, &["checkout", "-q", "main"]);

    let at = repo.to_str().unwrap();
    let cache_key = ls_remote_key(at, "ssh://slow.test/repo.git", &["refs/*"]);
    let prev_refreshes = ls_remote_refresh_count(&cache_key);

    // 1. Cold call: must NEVER run synchronous `ls-remote` on the hook thread; must return
    //    immediately with ok: false + local tracking commits while background refresh warms.
    let (cold, cold_log) = record_git(|| {
        read_git_published_tips(None, &json!({
            "at": at,
            "target": "origin",
            "seconds": 3.0,
        }))
        .unwrap()
    });
    assert!(
        !cold_log.iter().any(|c| c.subcmd == "ls-remote"),
        "cold network read must not block hook thread on synchronous ls-remote: {cold_log:?}"
    );
    assert!(
        !done_file.exists(),
        "hook call must return before gated background ssh finishes"
    );
    assert_eq!(cold["ok"], json!(false), "cold miss must fail closed to tracking refs: {cold}");
    let cold_commits = cold["commits"].as_array().unwrap();
    assert!(
        cold_commits.contains(&json!(legacy_ai)),
        "cold fallback must include tracking ref commit: {cold}"
    );

    // With cold fallback commits, clean push is allowed while a dirty push is still refused.
    let clean_scan = read_git_scan_commits(None, &json!({
        "at": at,
        "revs": [clean_tip],
        "excluded": cold_commits,
        "cap": 200,
        "seconds": 5.0,
        "marks": ["anthropic"],
        "models": ["claude"],
    }))
    .unwrap();
    assert_eq!(clean_scan, json!({ "rc": 0, "hit": null }), "clean push must pass on cold fallback: {clean_scan}");

    let dirty_scan = read_git_scan_commits(None, &json!({
        "at": at,
        "revs": [dirty_ai],
        "excluded": cold_commits,
        "cap": 200,
        "seconds": 5.0,
        "marks": ["anthropic"],
        "models": ["claude"],
    }))
    .unwrap();
    assert_eq!(dirty_scan["rc"], json!(0), "{dirty_scan}");
    assert_eq!(dirty_scan["hit"][0], json!(dirty_ai), "dirty push must still refuse on cold fallback: {dirty_scan}");

    // Release the FIFO gate and wait on the Condvar for the background refresh to populate the cache.
    drop(OpenOptions::new().write(true).open(&gate_fifo).expect("release cold gate"));
    let count1 = wait_for_ls_remote_refresh(&cache_key, prev_refreshes, Duration::from_secs(5));
    let _ = fs::remove_file(&gate_fifo);
    assert_eq!(ssh_count(), 1, "cold miss should trigger exactly 1 background ssh invocation");

    // Delete local tracking ref so ONLY the cached `ls-remote` tips know `legacy_ai` is published.
    git(&repo, &["update-ref", "-d", "refs/remotes/origin/main"]);

    // 2. Warm call: must return immediately with ok: true + published legacy AI commit and 0 new ssh calls.
    let (warm, warm_log) = record_git(|| {
        read_git_published_tips(None, &json!({
            "at": at,
            "target": "origin",
            "seconds": 3.0,
        }))
        .unwrap()
    });
    assert!(
        !warm_log.iter().any(|c| c.subcmd == "ls-remote"),
        "warm hit must never spawn synchronous ls-remote: {warm_log:?}"
    );
    assert_eq!(warm["ok"], json!(true), "warm cache hit must return ok: true: {warm}");
    assert!(
        warm["commits"].as_array().unwrap().contains(&json!(legacy_ai)),
        "warm cache hit must include published legacy AI commit: {warm}"
    );
    assert_eq!(ssh_count(), 1, "warm cache hit must trigger 0 new ssh invocations");

    // 3. Stale call: push a new commit to the bare repo, re-arm the FIFO gate, and age the cache
    //    entry past LS_REMOTE_CACHE_TTL. The hook call must STILL return immediately with the
    //    held commits while the background refresh runs off-path and updates the cache.
    git(&repo, &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/extra"]);
    let _ = fs::remove_file(&done_file);
    let mkfifo2 = Command::new("mkfifo").arg(&gate_fifo).status().expect("mkfifo 2");
    assert!(mkfifo2.success(), "mkfifo 2 failed");
    age_ls_remote_cache_entry(&cache_key, LS_REMOTE_CACHE_TTL + Duration::from_secs(1));

    let (stale, stale_log) = record_git(|| {
        read_git_published_tips(None, &json!({
            "at": at,
            "target": "origin",
            "seconds": 3.0,
        }))
        .unwrap()
    });
    assert!(
        !stale_log.iter().any(|c| c.subcmd == "ls-remote"),
        "stale hit must never block hook thread on synchronous ls-remote: {stale_log:?}"
    );
    assert!(
        !done_file.exists(),
        "stale hit must return before gated background refresh finishes"
    );
    assert_eq!(stale["ok"], json!(true), "stale cache hit must return ok: true: {stale}");
    assert!(
        stale["commits"].as_array().unwrap().contains(&json!(legacy_ai)),
        "stale cache hit must return held commits immediately: {stale}"
    );

    // Release stale refresh gate, wait for refresh completion, and verify updated tips are cached.
    drop(OpenOptions::new().write(true).open(&gate_fifo).expect("release stale gate"));
    let _count2 = wait_for_ls_remote_refresh(&cache_key, count1, Duration::from_secs(5));
    let _ = fs::remove_file(&gate_fifo);
    assert_eq!(ssh_count(), 2, "stale hit must kick off a background refresh");

    let (refreshed, refreshed_log) = record_git(|| {
        read_git_published_tips(None, &json!({
            "at": at,
            "target": "origin",
            "seconds": 3.0,
        }))
        .unwrap()
    });
    assert!(!refreshed_log.iter().any(|c| c.subcmd == "ls-remote"), "{refreshed_log:?}");
    assert_eq!(refreshed["ok"], json!(true), "{refreshed}");
    let refreshed_commits = refreshed["commits"].as_array().unwrap();
    assert!(
        refreshed_commits.contains(&json!(legacy_ai)) && refreshed_commits.contains(&json!(clean_tip)),
        "refreshed cache must include newly published tip: {refreshed}"
    );
    assert_eq!(ssh_count(), 2, "fresh post-refresh hit must trigger 0 new ssh invocations");

}

#[test]
fn wave9_warm_attribution_eliminates_redundant_git_spawns_and_invalidates() {
    let (_tmp, repo) = clean_repo("w9-zero-spawn");
    git(&repo, &["checkout", "-q", "-b", "lane/w9-demo"]);
    let c1 = commit(&repo, "f1.txt", "1\n", "clean work 1");
    let at = repo.to_str().unwrap();

    // 1. Short branch name rev-parse resolves with 0 git spawns and tracks branch advance immediately.
    let (rp1, rp_log1) = record_git(|| {
        read_git_rev_parse(None, &json!({ "at": at, "rev": "lane/w9-demo", "seconds": 5.0 })).unwrap()
    });
    assert_eq!(rp1["rc"], json!(0));
    assert_eq!(rp1["out"], json!(format!("{c1}\n")));
    assert_eq!(rp_log1.len(), 0, "unambiguous short branch rev_parse must spawn 0 git children: {rp_log1:?}");

    let c2 = commit(&repo, "f2.txt", "2\n", "clean work 2");
    let (rp2, rp_log2) = record_git(|| {
        read_git_rev_parse(None, &json!({ "at": at, "rev": "lane/w9-demo", "seconds": 5.0 })).unwrap()
    });
    assert_eq!(rp2["out"], json!(format!("{c2}\n")), "branch advance must invalidate immediately");
    assert_eq!(rp_log2.len(), 0, "advanced branch rev_parse must still spawn 0 git children: {rp_log2:?}");

    // 2. Empty judge.attribution_upstreams must return [] with 0 git spawns (never spawn `git remote`).
    let ctx = push_ctx(&repo, "git push origin lane/w9-demo");
    let (other, other_log) = record_git(|| {
        read_git_other_remote_tips(
            Some(&ctx),
            &json!({ "at": at, "target": "origin", "destination": null, "seconds": 5.0 }),
        )
        .unwrap()
    });
    assert_eq!(other, json!([]));
    assert_eq!(
        other_log.len(),
        0,
        "other_remote_tips with empty attribution_upstreams must spawn 0 git children: {other_log:?}"
    );

    // 3. Clean push warm check: published_tips + rev_parse + scan_commits spawn 0 rev-list/cat-file/rev-parse children.
    let ask = clean_ask(at, Some("origin"));
    let cold_pub = read_git_published_tips(Some(&ctx), &ask).unwrap();
    assert_eq!(cold_pub["clean"], json!(true), "{cold_pub}");

    let ((warm_pub, warm_rp, warm_scan), warm_log) = record_git(|| {
        let p = read_git_published_tips(Some(&ctx), &ask).unwrap();
        let r = read_git_rev_parse(Some(&ctx), &json!({ "at": at, "rev": "lane/w9-demo", "seconds": 5.0 })).unwrap();
        let sha = r["out"].as_str().unwrap().trim().to_string();
        let s = read_git_scan_commits(
            Some(&ctx),
            &json!({
                "at": at, "revs": [sha], "excluded": p["commits"], "cap": 200, "seconds": 5.0,
                "marks": ["anthropic"], "models": ["claude"],
            }),
        )
        .unwrap();
        (p, r, s)
    });
    assert_eq!(warm_pub["clean"], json!(true));
    assert_eq!(warm_rp["out"], json!(format!("{c2}\n")));
    assert_eq!(warm_scan, json!({ "rc": 0, "hit": null }));
    let heavy_spawns: Vec<_> = warm_log
        .iter()
        .filter(|c| matches!(c.subcmd.as_str(), "rev-list" | "cat-file" | "rev-parse"))
        .collect();
    assert!(
        heavy_spawns.is_empty(),
        "warm clean push must spawn 0 rev-list/cat-file/rev-parse children: {warm_log:?}"
    );

    // 4. Adding a credited commit invalidates immediately and catches the credit.
    let bad = commit(&repo, "f3.txt", "3\n", "bad\n\nCo-Authored-By: Claude <bot@example.com>");
    let scan_bad = read_git_scan_commits(
        Some(&ctx),
        &json!({
            "at": at, "revs": [bad], "excluded": warm_pub["commits"], "cap": 200, "seconds": 5.0,
            "marks": ["anthropic"], "models": ["claude"],
        }),
    )
    .unwrap();
    assert_eq!(scan_bad["hit"][0], json!(bad), "new credited commit must be detected immediately: {scan_bad}");

    // 5. Repeat identical scan_commits on immutable 40-hex OIDs (both live capped and held uncapped) hits cache (0 spawns).
    let (scan_cold, log_cold) = record_git(|| {
        read_git_scan_commits(
            None,
            &json!({
                "at": at, "revs": [bad], "excluded": [c1], "cap": 200, "seconds": 5.0,
                "marks": ["anthropic"], "models": ["claude"],
            }),
        )
        .unwrap()
    });
    assert_eq!(scan_cold["hit"][0], json!(bad));
    assert_eq!(log_cold.len(), 1);
    let (scan_warm, log_warm) = record_git(|| {
        read_git_scan_commits(
            None,
            &json!({
                "at": at, "revs": [bad], "excluded": [c1], "cap": 200, "seconds": 5.0,
                "marks": ["anthropic"], "models": ["claude"],
            }),
        )
        .unwrap()
    });
    assert_eq!(scan_warm, scan_cold);
    assert_eq!(log_warm.len(), 0, "repeated immutable-OID live scan_commits must spawn 0 git children: {log_warm:?}");

    let (held_warm, held_log) = record_git(|| {
        read_git_scan_commits(
            Some(&ctx),
            &json!({
                "at": at, "revs": [bad], "excluded": warm_pub["commits"], "cap": 200, "seconds": 5.0,
                "marks": ["anthropic"], "models": ["claude"],
            }),
        )
        .unwrap()
    });
    assert_eq!(held_warm["hit"][0], json!(bad));
    assert_eq!(held_log.len(), 0, "repeated immutable-OID held scan_commits must spawn 0 git children: {held_log:?}");

}

/// Only a push the held answer would refuse waits for the destination: one its tracking refs clear returns before
/// the read ends, and one a stale answer would refuse gets what the destination holds now.
#[test]
fn a_push_waits_for_the_destination_only_when_the_held_answer_would_refuse_it() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TmpDir::new("wait-to-refuse");
    let bare = tmp.path().join("origin.git");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare"]);
    let repo = tmp.path().join("work");
    init_repo(&repo);
    let repo = fs::canonicalize(&repo).unwrap();
    let legacy = commit(&repo, "legacy.txt", "0\n", "legacy\n\nCo-Authored-By: Claude <bot@example.com>");
    git(&repo, &["push", "-q", bare.to_str().unwrap(), "main"]);
    commit(&repo, "clean.txt", "1\n", "clean work");
    let done = tmp.path().join("done");
    let gate = tmp.path().join("gate");
    let transport = tmp.path().join("ssh.sh");
    fs::write(
        &transport,
        format!(
            "#!/bin/sh\ni=0\nwhile [ ! -f '{}' ] && [ \"$i\" -lt 200 ]; do sleep 0.01; i=$((i + 1)); done\necho >'{}'\nexec git-upload-pack '{}'\n",
            gate.display(),
            done.display(),
            bare.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&transport, fs::Permissions::from_mode(0o755)).unwrap();
    let url = "ssh://wait.test/repo.git";
    git(&repo, &["remote", "add", "origin", url]);
    git(&repo, &["config", "ssh.variant", "simple"]);
    git(&repo, &["config", "core.sshCommand", transport.to_str().unwrap()]);
    git(&repo, &["update-ref", "refs/remotes/origin/main", &legacy]);

    let at = repo.to_str().unwrap();
    let ctx = push_ctx(&repo, "git push origin main");
    let ask = json!({ "at": at, "target": "origin", "seconds": 30.0 });
    let key = ls_remote_key(at, url, &["refs/*"]);
    let seen = ls_remote_refresh_count(&key);

    let cold = read_git_published_tips(Some(&ctx), &ask).unwrap();
    assert!(!done.exists(), "the tracking refs clear this push, so it never waits: {cold}");
    assert_eq!((&cold["ok"], &cold["commits"]), (&json!(false), &json!([legacy])), "{cold}");
    fs::write(&gate, b"").unwrap();
    wait_for_ls_remote_refresh(&key, seen, Duration::from_secs(30));

    // Another checkout publishes a credited commit this one then builds on; the held answer is older than it.
    let theirs = commit(&repo, "theirs.txt", "2\n", "theirs\n\nCo-Authored-By: Claude <bot@example.com>");
    git(&repo, &["push", "-q", bare.to_str().unwrap(), "main:refs/heads/theirs"]);
    commit(&repo, "mine.txt", "3\n", "clean work on theirs");
    age_ls_remote_cache_entry(&key, LS_REMOTE_CACHE_TTL + Duration::from_secs(1));
    let stale = read_git_published_tips(Some(&ctx), &ask).unwrap();
    assert_eq!((&stale["ok"], &stale["commits"]), (&json!(true), &json!([theirs])), "{stale}");
}

/// Tips that do not fit and cannot be bounded to the push (its source is unreadable), or whose bound is itself too
/// long (a merge of many published branches), vouch for nothing: an answer over the cap would allow the push.
#[test]
fn tips_that_neither_fit_nor_bound_vouch_for_nothing() {
    let tmp = TmpDir::new("no-fit");
    let bare = tmp.path().join("origin.git");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare"]);
    let repo = tmp.path().join("work");
    init_repo(&repo);
    let repo = fs::canonicalize(&repo).unwrap();
    let base = commit(&repo, "base.txt", "0\n", "base");
    let mut merge = vec!["commit-tree".to_string(), "HEAD^{tree}".into(), "-m".into(), "merge".into()];
    for i in 0..8 {
        let tip = git(&repo, &["commit-tree", "HEAD^{tree}", "-p", &base, "-m", &format!("branch {i}")]);
        git(&repo, &["push", "-q", bare.to_str().unwrap(), &format!("{tip}:refs/heads/b{i}")]);
        merge.extend(["-p".into(), tip]);
    }
    let merged = git(&repo, &merge.iter().map(String::as_str).collect::<Vec<_>>());
    git(&repo, &["update-ref", "refs/heads/main", &merged]);
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    let ask = |command: &str| {
        let mut ctx = push_ctx(&repo, command);
        let mut caps = super::super::FactCaps::default();
        // Room for five commit ids.
        caps.per_fact_json_bytes.insert("git.published_tips".into(), (8 << 10) + 5 * 43);
        ctx.caps = std::sync::Arc::new(caps);
        read_git_published_tips(Some(&ctx), &json!({ "at": repo.to_str().unwrap(), "target": "origin", "seconds": 30.0 })).unwrap()
    };
    let long_bound = ask("git push origin main");
    git(&repo, &["symbolic-ref", "HEAD", "refs/heads/unborn"]);
    let no_bound = ask("git push origin main $MORE");
    let of = |answer: &Value| json!([answer["ok"], answer["commits"]]);
    assert_eq!([of(&long_bound), of(&no_bound)], [json!([false, []]), json!([false, []])], "[long bound, no bound]");
}

/// The rule scans a credited push again past an upstream's tips. That second scan can fail (its time ran out, a tip
/// is not here), and "cannot tell" allowed the push although the first had read a credit.
#[test]
fn a_credit_once_read_outlives_a_later_scan_that_fails() {
    let tmp = TmpDir::new("credit-stands");
    let repo = tmp.path().join("work");
    init_repo(&repo);
    let base = commit(&repo, "base.txt", "0\n", "base");
    let bad = commit(&repo, "bad.txt", "1\n", "bad\n\nCo-Authored-By: Claude <bot@example.com>");
    let ctx = push_ctx(&repo, "git push origin main");
    let scan = |revs: &str, past: &str, seconds: f64| {
        read_git_scan_commits(Some(&ctx), &json!({
            "at": repo.to_str().unwrap(), "revs": [revs], "excluded": [past], "cap": 200, "seconds": seconds,
            "marks": ["anthropic"], "models": ["claude"],
        }))
        .unwrap()
    };
    let absent = "1".repeat(40);
    assert_ne!(scan(&bad, &absent, 30.0)["rc"], json!(0), "no scan has read a credit yet");
    let first = scan(&bad, &base, 30.0);
    assert_eq!(first["hit"][0], json!(bad), "{first}");
    assert_eq!(scan(&bad, &absent, 30.0), first, "a tip git does not have");
    assert_eq!(scan(&bad, &"2".repeat(40), 1e-6), first, "no time left");
    assert_ne!(scan("main~1", &absent, 30.0)["rc"], json!(0), "another push keeps its own answer");
    assert_eq!(scan(&bad, &bad, 30.0)["hit"], json!(null), "a scan that ran clears it");
    assert_ne!(scan(&bad, &absent, 30.0)["rc"], json!(0), "and it stays cleared");
}
