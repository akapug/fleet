use super::*;
use std::time::Duration;

#[test]
fn verb_names_match_at_word_boundaries() {
    assert!(verb_prefix_match("chat post", "chat post"));
    assert!(verb_prefix_match("chat post fleet", "chat post"));
    assert!(verb_prefix_match("chat", "chat post"));
    assert!(!verb_prefix_match("chat", "chatroom"));
    assert!(!verb_prefix_match("post", "chat post"));
    assert_eq!(normalize_verb("  Fleet   Chat  POST "), "chat post");
    assert_eq!(normalize_verb("fab release follow"), "release follow");
}

#[test]
fn call_deadline_headroom_scales_above_50ms_and_stays_bounded() {
    // 1050 ms remaining scales headroom to 262.5 ms (well above the old 50 ms cap).
    let mid = call_deadline_headroom_ms(1050.0, &BTreeMap::new());
    assert!(mid > 50.0 && mid <= 300.0, "expected 50 < headroom <= 300 for 1050ms, got {mid}");
    assert!((mid - 262.5).abs() < 1e-6, "got {mid}");

    // Large production budgets (5-10 s) stay capped at 300 ms so read_budget_ms (400 ms) governs.
    for large in [1200.0, 5000.0, 10_000.0] {
        let h = call_deadline_headroom_ms(large, &BTreeMap::new());
        assert!(h <= 300.0, "expected headroom <= 300ms for {large}ms, got {h}");
        assert!((h - 300.0).abs() < 1e-6, "got {h}");
        assert!(((400.0_f64).min(large - h) - 400.0).abs() < 1e-6, "read_budget_ms must still govern at {large}ms");
    }

    // Tight deadlines (<= 40 ms) floor headroom at 40 ms so read_state skips spawning a child.
    for tight in [0.0, 20.0, 40.0] {
        let h = call_deadline_headroom_ms(tight, &BTreeMap::new());
        assert!((h - 40.0).abs() < 1e-6, "got {h}");
        assert!(tight - h <= 0.0, "left_ms <= 40 must leave no spawn budget");
    }

    // End-to-end check: a call deadline with <= 40 ms left returns "not read in time" immediately.
    let home = scratch("tight-headroom");
    let ctx = ctx_at(&home, None).with_deadline(Some(Instant::now() + Duration::from_millis(30)));
    let ans = read_state(&ctx, &ctx.state_read_first, &json!({"read": "landed", "subject": "d4297ee494"})).unwrap();
    assert_eq!(ans["holds"], Value::Null, "{ans}");
    assert_eq!(ans["source"], json!("not read in time"), "{ans}");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn a_named_repository_is_read_first_and_an_unknown_sha_says_nothing() {
    let home = scratch("named-repo");
    let named = home.join("acme-protocol");
    fs::create_dir_all(&named).unwrap();
    let init = |at: &Path| {
        fs::create_dir_all(at).unwrap();
        let out = std::process::Command::new("git")
            .arg("-C").arg(at)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "init", "-q", "-b", "main"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success(), "git init {}: {}", at.display(), String::from_utf8_lossy(&out.stderr));
    };
    init(&home);
    init(&named);
    let sha = |at: &Path| {
        let out = std::process::Command::new("git")
            .arg("-C").arg(at)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "one"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success(), "git commit {}: {}", at.display(), String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&std::process::Command::new("git").arg("-C").arg(at).args(["rev-parse", "HEAD"]).output().unwrap().stdout).trim().to_string()
    };
    let only_named = sha(&named);
    let out = std::process::Command::new("git")
        .arg("-C").arg(&named)
        .args(["remote", "add", "origin", "/fixture/origin.git"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "git remote add: {}", String::from_utf8_lossy(&out.stderr));
    let out = std::process::Command::new("git")
        .arg("-C").arg(&named)
        .args(["update-ref", "refs/remotes/origin/main", "HEAD"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "git update-ref: {}", String::from_utf8_lossy(&out.stderr));

    let ctx = ctx_at(&home, None);
    // Both arms: the sha of the named repository reads true THERE, and the source names that folder.
    let ans = read_landed(&ctx, &only_named, &[named.to_str().unwrap()], Instant::now() + Duration::from_secs(5)).unwrap();
    assert_eq!(ans["holds"], json!(true), "{ans} {}", ans["source"]);
    assert!(ans["source"].as_str().unwrap().contains(named.to_str().unwrap()), "{ans}");
    // A commit no folder knows: passed over in silence, never accused at the home.
    let unknown = "4d395603f2";
    let ans = read_landed(&ctx, unknown, &[], Instant::now() + Duration::from_secs(5)).unwrap();
    assert_eq!(ans["holds"], Value::Null, "{ans}");
    assert_eq!(ans["source"], json!(""), "{ans}");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn sha_like_bounds() {
    assert!(sha_like("d4297ee494"));
    assert!(sha_like(&"a".repeat(40)));
    assert!(!sha_like("abcdef"));
    assert!(!sha_like(&"a".repeat(41)));
    assert!(!sha_like("state-claim"));
    assert!(!sha_like("task/23148"));
}

fn ctx_at(cwd: &Path, release: Option<&Path>) -> LiveFactContext {
    let mut payload = serde_json::Map::new();
    payload.insert("cwd".into(), json!(cwd.to_string_lossy()));
    let mut environ = std::collections::BTreeMap::new();
    if let Some(r) = release {
        environ.insert("FLEET_RELEASE_ROOT".to_string(), r.to_string_lossy().into_owned());
    }
    let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, None);
    LiveFactContext::new(cwd.join("global"), cwd.join("state"), scalars, payload, environ,
        BTreeMap::new(), super::super::FactCaps::default(), None)
}

fn git(at: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git").arg("-C").arg(at)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(3)
}

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("state-claim-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// The landed reader reads git itself: on origin/main holds, off it does not, an unknown object is unread.
#[test]
fn landed_reads_the_shared_checkouts_origin_main() {
    let repo = scratch("landed");
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "a"]);
    let on = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["remote", "add", "origin", "."]);
    git(&repo, &["update-ref", "refs/remotes/origin/main", &on]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "b"]);
    let off = git(&repo, &["rev-parse", "HEAD"]);
    let ctx = ctx_at(&repo, None);
    assert_eq!(read_landed(&ctx, &on, &[], soon()).unwrap()["holds"], json!(true));
    assert_eq!(read_landed(&ctx, &off, &[], soon()).unwrap()["holds"], json!(false));
    assert_eq!(read_landed(&ctx, "deadbeefdeadbeef", &[], soon()).unwrap()["holds"], Value::Null);
    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn landed_uses_only_the_configured_main_and_never_a_leftover_tracking_ref() {
    let repo = scratch("landed-remote");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "old"]);
    git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "landed"]);
    let tip = git(&repo, &["rev-parse", "HEAD"]);
    let ctx = ctx_at(&repo, None);
    let landed = || read_landed(&ctx, &tip, &[], soon()).unwrap();
    // No configured remote: neither local main nor an orphaned tracking ref is evidence.
    assert_eq!(landed()["holds"], Value::Null);
    git(&repo, &["remote", "add", "github", "."]);
    git(&repo, &["tag", "github/main", "HEAD~"]);
    assert_eq!(landed()["holds"], Value::Null);
    git(&repo, &["update-ref", "refs/remotes/github/main", &tip]);
    let answer = landed();
    assert_eq!(answer["holds"], json!(true), "{answer}");
    assert!(answer["source"].as_str().unwrap().contains("github/main"));
    // With two configured remotes, main's own upstream wins, even over a configured origin.
    git(&repo, &["remote", "add", "origin", "."]);
    git(&repo, &["branch", "--set-upstream-to=refs/remotes/github/main", "main"]);
    assert_eq!(landed()["holds"], json!(true));
    git(&repo, &["config", "branch.main.remote", "missing"]);
    assert_eq!(landed()["holds"], Value::Null);
    let _ = fs::remove_dir_all(&repo);
}

/// The claim's own path names the registered checkout the read runs in.
#[test]
fn landed_reads_in_the_checkout_the_claims_paths_name() {
    let home = scratch("paths");
    let repo = home.join("proj");
    fs::create_dir_all(repo.join("src")).unwrap();
    git(&repo, &["init", "-q"]);
    fs::write(repo.join("src/lib.rs"), "").unwrap();
    git(&repo, &["add", "src/lib.rs"]);
    git(&repo, &["commit", "-q", "-m", "a"]);
    let on = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["remote", "add", "origin", "."]);
    git(&repo, &["update-ref", "refs/remotes/origin/main", &on]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "b"]);
    let off = git(&repo, &["rev-parse", "HEAD"]);
    let away = home.join("not-a-checkout");
    fs::create_dir_all(away.join("global")).unwrap();
    let registry = json!({"version": 1, "projects": {"proj": {"path": repo.to_string_lossy(), "kind": "git", "status": "active"}}});
    fs::write(away.join("global/registry.json"), registry.to_string()).unwrap();
    let ctx = ctx_at(&away, None);
    let blind = read_landed(&ctx, &on, &[], soon()).unwrap();
    assert_eq!(blind["holds"], Value::Null, "{blind}");
    assert!(blind["source"].as_str().unwrap().contains("no shared checkout"), "{blind}");
    let read = read_landed(&ctx, &on, &["src/lib.rs"], soon()).unwrap();
    assert_eq!(read["holds"], json!(true), "{read}");
    assert!(read["source"].as_str().unwrap().contains("(in "), "{read}");
    assert_eq!(read_landed(&ctx, &off, &["src/lib.rs"], soon()).unwrap()["holds"], json!(false));
    // An absolute path names its own repository, registered or not.
    let abs = repo.join("src/lib.rs");
    assert_eq!(read_landed(&ctx, &on, &[abs.to_str().unwrap()], soon()).unwrap()["holds"], json!(true));
    // A path no registered checkout holds is no checkout: unread, never a conviction.
    assert_eq!(read_landed(&ctx, &on, &["nowhere/x.rs"], soon()).unwrap()["holds"], Value::Null);
    let _ = fs::remove_dir_all(&home);
}

/// An unread claim whose target this session's own tool calls read says so (`session`); a brief naming it, or the
/// asking call's own tool_use, is no reading.
#[test]
fn an_unread_claim_names_what_the_session_read() {
    let home = scratch("session");
    let transcript = home.join("t.jsonl");
    let line = |v: Value| v.to_string() + "\n";
    let brief = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "t-brief", "name": "Agent", "input": {"prompt": "0e55cf876 is in the live release"}}]}});
    let own = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "t-own", "name": "Bash", "input": {"command": "echo 0e55cf876"}}]}});
    fs::write(&transcript, line(brief.clone()) + &line(own.clone())).unwrap();
    let mut payload = serde_json::Map::new();
    payload.insert("cwd".into(), json!(home.to_string_lossy()));
    payload.insert("transcript_path".into(), json!(transcript.to_string_lossy()));
    payload.insert("tool_use_id".into(), json!("t-own"));
    let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
    let ctx = LiveFactContext::new(home.join("global"), home.join("state"), scalars, payload, BTreeMap::new(),
        BTreeMap::new(), super::super::FactCaps::default(), None);
    let unread = || holds(None, "git merge-base unreadable: no shared checkout".into());
    assert!(with_session(&ctx, unread(), "0e55cf876", &[]).get("session").is_none(), "a brief and the call's own tool_use read nothing");
    let read = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "t-read", "name": "REPL", "input": {"code": "git show origin/main:rust/crates/x/src/lib.rs"}}]}});
    let result = json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t-log", "content": "0e55cf876 feat: team verbs"}]}});
    fs::write(&transcript, line(brief) + &line(read) + &line(own)).unwrap();
    assert_eq!(with_session(&ctx, unread(), "0e55cf876", &["rust/crates/x/src/lib.rs"])["session"], json!("rust/crates/x/src/lib.rs"));
    fs::write(&transcript, line(result)).unwrap();
    assert_eq!(with_session(&ctx, unread(), "0e55cf876", &[])["session"], json!("0e55cf876"));
    // An answer that read the system, or ran out of time, is never touched.
    assert!(with_session(&ctx, holds(Some(false), "x".into()), "0e55cf876", &[]).get("session").is_none());
    assert!(with_session(&ctx, holds(None, "not read in time".into()), "0e55cf876", &[]).get("session").is_none());
    let _ = fs::remove_dir_all(&home);
}

/// An unread claim does not spend transcript I/O in `with_session` once the read deadline or act budget is spent.
#[test]
fn with_session_respects_expired_read_deadline() {
    let home = scratch("session-deadline");
    let transcript = home.join("t.jsonl");
    let result = json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t-log", "content": "0e55cf876 feat: team verbs"}]}});
    fs::write(&transcript, result.to_string() + "\n").unwrap();
    let mut payload = serde_json::Map::new();
    payload.insert("cwd".into(), json!(home.to_string_lossy()));
    payload.insert("transcript_path".into(), json!(transcript.to_string_lossy()));
    let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
    let expired = Instant::now().checked_sub(Duration::from_millis(10)).unwrap_or_else(Instant::now);
    let ctx_deadline = LiveFactContext::new(
        home.join("global"),
        home.join("state"),
        scalars.clone(),
        payload.clone(),
        BTreeMap::new(),
        BTreeMap::new(),
        super::super::FactCaps::default(),
        None,
    ).with_deadline(Some(expired));
    let unread = || holds(None, "git merge-base unreadable: no shared checkout".into());
    assert!(
        with_session(&ctx_deadline, unread(), "0e55cf876", &[]).get("session").is_none(),
        "expired call deadline must skip transcript scan in with_session"
    );
    let ctx_budget = LiveFactContext::new(
        home.join("global"),
        home.join("state"),
        scalars,
        payload,
        BTreeMap::new(),
        BTreeMap::new(),
        super::super::FactCaps::default(),
        None,
    );
    let spent = Instant::now().checked_sub(Duration::from_millis(500)).unwrap_or_else(Instant::now);
    *ctx_budget.state_read_first.lock().unwrap() = Some(spent);
    assert!(
        with_session(&ctx_budget, unread(), "0e55cf876", &[]).get("session").is_none(),
        "spent state.read budget must skip transcript scan in with_session"
    );
    let _ = fs::remove_dir_all(&home);
}

fn synthetic_release(root: &Path) {
    fs::create_dir_all(root.join("rules")).unwrap();
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(root.join("rules/synthetic_rule.ts"), "").unwrap();
    fs::write(root.join("rules/host.d.ts"), "export interface FactTable {\n  \"synthetic.fact\": x;\n}\n").unwrap();
}

/// The tables scripts/stage-fleetd ships beside rules/, and no `ledger/`.
fn ship_tables(root: &Path, setting: &str) {
    fs::create_dir_all(root.join("fleetd")).unwrap();
    fs::write(root.join(ROUTES), r#"{"routes":{"fleet synthetic verb":"new"},"retired":{"fab old-verb":{}}}"#).unwrap();
    fs::write(root.join(CATALOGS[0]), json!({"keys": {setting: {}}}).to_string()).unwrap();
    fs::write(root.join(CATALOGS[1]), r#"{"keys":{"synthetic.fab_key":{}},"retired":["synthetic.gone"]}"#).unwrap();
}

/// The live release's own shape, as staged: every name reads, and one no table holds reads as absent, not UNREAD.
#[test]
fn a_command_form_the_release_does_not_ship_is_refused_by_name() {
    let fixture = scratch("command-form-refusal");
    let rel = fixture.join("synthetic-release");
    synthetic_release(&rel);
    ship_tables(&rel, "synthetic.shipped_only");
    let ctx = ctx_at(&fixture, Some(&rel));
    for subject in ["fleet chat waiter", "fleet chat wait", "fleet synthetic verb"] {
        let got = read_live(&ctx, subject, &[], soon()).unwrap();
        let source = got["source"].as_str().unwrap_or("");
        if subject == "fleet synthetic verb" {
            assert_eq!(got["holds"], json!(true), "{subject}: {got}");
            assert!(source.contains(subject), "{subject}: {got}");
        } else {
            assert_eq!(got["holds"], json!(false), "{subject}: {got}");
            assert!(
                source.contains(&format!("holds no rule, verb or setting {subject}")),
                "{subject}: {got}"
            );
        }
    }
    let _ = fs::remove_dir_all(&fixture);
}

#[test]
fn a_staged_release_answers_verbs_and_settings_without_a_ledger() {
    let fixture = scratch("shipped-tables");
    let rel = fixture.join("synthetic-release");
    synthetic_release(&rel);
    ship_tables(&rel, "synthetic.shipped_only");
    assert!(!rel.join("ledger").exists());
    let ctx = ctx_at(&fixture, Some(&rel));
    for (subject, want) in [
        ("fleet synthetic verb", true), ("fab old-verb", true), ("synthetic.fab_key", true), ("synthetic.gone", true),
        ("synthetic.shipped_only", true), ("synthetic-rule", true), ("never-shipped", false),
    ] {
        let got = read_exists(&ctx, subject, None).unwrap();
        assert_eq!(got["holds"], json!(want), "{subject}: {got}");
    }
    // The files a real release is staged from parse into both tables.
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let verbs = table_names(&repo.join("go/kept-client/routes.json"), &ROUTE_TABLES).unwrap();
    assert!(verbs.contains("fleet chat react"), "{} verbs", verbs.len());
    for file in ["shipped_fleet.json", "shipped_fab.json"] {
        let keys = table_names(&repo.join("rust/crates/fleetd-store/src/settings").join(file), &CATALOG_TABLES).unwrap();
        assert!(keys.len() > 100, "{file}: {} keys", keys.len());
    }
    let _ = fs::remove_dir_all(fixture);
}

fn assert_setting(ctx: &LiveFactContext, subject: &str, expected: Option<bool>) {
    let exists = read_exists(ctx, subject, None).unwrap();
    let live = read_live(ctx, subject, &[], soon()).unwrap();
    for answer in [&exists, &live] {
        assert_eq!(answer["holds"], json!(expected), "{subject}: {answer}");
    }
    if expected == Some(true) {
        assert!(exists["source"].as_str().unwrap().starts_with("setting table:"), "{exists}");
        assert!(live["source"].as_str().unwrap().ends_with("(setting)"), "{live}");
    }
}

#[test]
fn unbound_release_keeps_direct_rule_and_fact_evidence_but_missing_tables_are_unread() {
    let fixture = scratch("synthetic-unbound");
    let rel = fixture.join("synthetic-release");
    synthetic_release(&rel);
    let ctx = ctx_at(&fixture, Some(&rel));
    assert_eq!(read_exists(&ctx, "synthetic-rule", None).unwrap()["holds"], json!(true));
    assert_eq!(read_live(&ctx, "synthetic-rule", &[], soon()).unwrap()["holds"], json!(true));
    assert_eq!(read_exists(&ctx, "synthetic.fact", None).unwrap()["holds"], json!(true));
    assert_eq!(read_live(&ctx, "synthetic.fact", &[], soon()).unwrap()["holds"], Value::Null);
    assert_eq!(read_exists(&ctx, "synthetic verb", None).unwrap()["holds"], Value::Null);
    assert_setting(&ctx, "state_claim.enabled", None);
    let _ = fs::remove_dir_all(fixture);
}

fn run_synthetic_test(exe: &Path, exact: &str, key: &str, fixture: &Path) -> std::process::Output {
    // A sibling test can fork while the executable is being copied and briefly hold it open for writing.
    let mut attempts = 0usize;
    crate::testwait::until("synthetic packaged exe spawns without ETXTBSY", || {
        match std::process::Command::new(exe).args(["--exact", exact]).env(key, fixture).output() {
            Ok(out) => Some(out),
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy || err.raw_os_error() == Some(26) => {
                attempts += 1;
                None
            }
            Err(err) => panic!("spawn synthetic test exe failed after {attempts} retries: {err}"),
        }
    })
}

#[test]
fn setting_evidence_follows_the_physical_release() {
    const FIXTURE: &str = "STATE_CLAIM_SYNTHETIC_PACKAGED_FIXTURE";
    if let Some(fixture) = std::env::var_os(FIXTURE) {
        let fixture = PathBuf::from(fixture);
        let same_root_alias = fixture.join("synthetic-release-alias");
        let other_with_tables = fixture.join("with-tables/releases/synthetic-other");
        let different_name = fixture.join("no-tables/releases/synthetic-other");
        let same_name = fixture.join("no-tables/releases/synthetic-release");
        assert_setting(&ctx_at(&fixture, None), "state_claim.enabled", Some(true));
        assert_setting(&ctx_at(&fixture, Some(&same_root_alias)), "state_claim.enabled", Some(true));
        assert_setting(&ctx_at(&fixture, Some(&other_with_tables)), "synthetic.shipped_only", Some(true));
        for other in [&different_name, &same_name] {
            assert_setting(&ctx_at(&fixture, Some(other)), "state_claim.enabled", None);
        }
        return;
    }

    // Run a copy of just this test in a labeled synthetic package, so /proc/self/exe is real evidence.
    let fixture = scratch("synthetic-packaged");
    let running = fixture.join("running/releases-staging/synthetic-release");
    let with_tables = fixture.join("with-tables/releases/synthetic-other");
    for rel in [
        &running,
        &with_tables,
        &fixture.join("no-tables/releases/synthetic-other"),
        &fixture.join("no-tables/releases/synthetic-release"),
    ] {
        synthetic_release(rel);
    }
    std::os::unix::fs::symlink(&running, fixture.join("synthetic-release-alias")).unwrap();
    ship_tables(&with_tables, "synthetic.shipped_only");
    let exe = running.join("bin/synthetic-test");
    let current = std::env::current_exe().unwrap();
    if fs::hard_link(&current, &exe).is_err() {
        fs::copy(&current, &exe).unwrap();
    }
    let exact = concat!(module_path!(), "::setting_evidence_follows_the_physical_release").trim_start_matches("fleetd_hooks::");
    let result = run_synthetic_test(&exe, exact, FIXTURE, &fixture);
    let _ = fs::remove_dir_all(fixture);
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(result.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&result.stderr));
}

#[test]
fn bound_release_missing_fab_catalog_marks_settings_catalog_unread() {
    const FIXTURE: &str = "STATE_CLAIM_BOUND_MISSING_FAB_CATALOG_FIXTURE";
    if let Some(fixture) = std::env::var_os(FIXTURE) {
        let fixture = PathBuf::from(fixture);
        let running = fixture.join("running/releases-staging/synthetic-release");
        // Fleet keys in hooks_catalog() still resolve as present on a bound release.
        assert_eq!(tables_hold(&running, "state_claim.enabled", true, None), Ok(Some("setting")));
        // Fab keys omitted by hooks_catalog() MUST report settings catalog unread when fab-defaults.json is absent,
        // never Ok(None) (which would let a false "work.gone_room_h does not exist" claim pass).
        assert_eq!(
            tables_hold(&running, "work.gone_room_h", true, None),
            Err("settings catalog".to_string()),
            "bound release missing fab-defaults.json must mark settings catalog unread"
        );
        let got = read_exists(&ctx_at(&fixture, None), "work.gone_room_h", None).unwrap();
        assert_eq!(got["holds"], Value::Null, "{got}");
        assert!(got["source"].as_str().unwrap_or("").contains("settings catalog"), "{got}");
        return;
    }

    let fixture = scratch("bound-missing-fab");
    let running = fixture.join("running/releases-staging/synthetic-release");
    synthetic_release(&running);
    fs::create_dir_all(running.join("fleetd")).unwrap();
    fs::write(running.join(ROUTES), r#"{"routes":{"fleet chat post":"new"}}"#).unwrap();
    fs::write(running.join(CATALOGS[0]), r#"{"keys":{"state_claim.enabled":{}}}"#).unwrap();
    // Deliberately omit CATALOGS[1] (`fleetd/fab-defaults.json`).
    let exe = running.join("bin/synthetic-test");
    let current = std::env::current_exe().unwrap();
    if fs::hard_link(&current, &exe).is_err() {
        fs::copy(&current, &exe).unwrap();
    }
    let exact = concat!(module_path!(), "::bound_release_missing_fab_catalog_marks_settings_catalog_unread")
        .trim_start_matches("fleetd_hooks::");
    let result = run_synthetic_test(&exe, exact, FIXTURE, &fixture);
    let _ = fs::remove_dir_all(fixture);
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(result.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&result.stderr));
}

fn thread_rchar() -> Option<u64> {
    let text = fs::read_to_string("/proc/thread-self/io").ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix("rchar:"))
        .and_then(|v| v.trim().parse::<u64>().ok())
}

/// A `LiveFactContext` over `global`/`state` bound to one warm resident task fold (`Tasks::open` + `open_rows`),
/// as fleetd-front binds it at startup. Shared by the assigned/ledger-goal fold test and the unfolded-view test.
fn ctx_with_warm_tasks(fixture: &Path, global: &Path, seat: &str) -> LiveFactContext {
    let tasks = Arc::new(fleetd_tasks::Tasks::open(global));
    let _ = tasks.open_rows().unwrap();
    let holder = Arc::new(OnceLock::new());
    let _ = holder.set(Arc::clone(&tasks));
    let payload = serde_json::Map::new();
    let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, Some(seat));
    LiveFactContext::new(
        global.to_path_buf(),
        fixture.join("state"),
        scalars,
        payload,
        BTreeMap::new(),
        BTreeMap::new(),
        super::super::FactCaps::default(),
        None,
    )
    .with_tasks(holder)
}

fn seed_big_follow(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let pad = "p".repeat(3800);
    let mut out = String::with_capacity(7 << 20);
    for i in 0..1700u32 {
        let row = json!({
            "id": format!("task/{i}"),
            "kind": "task",
            "ev": "add",
            "state": "done",
            "owner": "seat-old",
            "title": format!("closed row {i}"),
            "pad": pad,
        });
        out.push_str(&row.to_string());
        out.push('\n');
    }
    out.push_str(&json!({
        "id": "task/9001",
        "kind": "task",
        "ev": "add",
        "state": "open",
        "owner": "seat-alpha",
        "priority": "P0",
        "title": "active row",
        "ts": "2026-12-15T08:00:00Z",
    }).to_string());
    out.push('\n');
    out.push_str(&json!({
        "id": "goal/9002",
        "kind": "goal",
        "ev": "add",
        "state": "open",
        "owner": "seat-alpha",
        "priority": "P0",
        "title": "resident follow goal",
        "ts": "2026-12-15T08:01:00Z",
    }).to_string());
    out.push('\n');
    fs::write(dir.join("follow.jsonl"), out).unwrap();
}

#[test]
fn read_assigned_and_ledger_goal_share_resident_tasks_fold_without_rereading_follow_jsonl() {
    let fixture = scratch("follow-shared-fold");
    let global = fixture.join("global");
    seed_big_follow(&global);
    assert!(fs::metadata(global.join("follow.jsonl")).unwrap().len() >= (6 << 20));

    let ctx = ctx_with_warm_tasks(&fixture, &global, "seat-alpha");

    let before = thread_rchar();
    for _ in 0..5 {
        let ans = read_assigned(&ctx, "task/9001", Some("seat-alpha")).unwrap();
        assert_eq!(ans["holds"], json!(true), "assigned must match warm fold: {ans}");
        let goal = super::super::refocus_goal::ledger_goal(&ctx, "seat-alpha").expect("goal row");
        assert!(goal.0.contains("goal/9002"), "ledger_goal must match warm fold: {goal:?}");
    }
    let after = thread_rchar();
    if let (Some(r0), Some(r1)) = (before, after) {
        let delta = r1.saturating_sub(r0);
        assert!(
            delta < (1 << 20),
            "5 assigned + 5 ledger_goal reads against warm Tasks fold read {delta} bytes (expected <1 MiB, never 10x 6 MiB)"
        );
    }

    // Incremental growth: appending a new owner row is observed immediately with only tail I/O.
    let mut f = fs::OpenOptions::new().append(true).open(global.join("follow.jsonl")).unwrap();
    use std::io::Write;
    writeln!(
        f,
        "{}",
        json!({"id": "task/9001", "kind": "task", "ev": "set", "state": "open", "owner": "seat-beta", "title": "reassigned"})
    )
    .unwrap();
    let r_inc_0 = thread_rchar();
    let updated = read_assigned(&ctx, "task/9001", Some("seat-beta")).unwrap();
    let r_inc_1 = thread_rchar();
    assert_eq!(updated["holds"], json!(true), "incremental append must be observed: {updated}");
    if let (Some(a), Some(b)) = (r_inc_0, r_inc_1) {
        let delta = b.saturating_sub(a);
        assert!(delta < (1 << 20), "incremental append refresh read {delta} bytes (expected <1 MiB)");
    }

    // Standalone unbound fallback (no Tasks wired) must also keep TASKS_CACHE warm across calls.
    let unbound_payload = serde_json::Map::new();
    let unbound_scalars = super::super::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &unbound_payload, Some("seat-beta"));
    let unbound = LiveFactContext::new(
        global.clone(),
        fixture.join("state"),
        unbound_scalars,
        unbound_payload,
        BTreeMap::new(),
        BTreeMap::new(),
        super::super::FactCaps::default(),
        None,
    );
    let first = read_assigned(&unbound, "task/9001", Some("seat-beta")).unwrap();
    assert_eq!(first["holds"], json!(true));
    let u0 = thread_rchar();
    for _ in 0..4 {
        let ans = read_assigned(&unbound, "task/9001", Some("seat-beta")).unwrap();
        assert_eq!(ans["holds"], json!(true));
    }
    let u1 = thread_rchar();
    if let (Some(a), Some(b)) = (u0, u1) {
        let delta = b.saturating_sub(a);
        assert!(delta < (1 << 20), "unbound TASKS_CACHE warm reads read {delta} bytes (expected <1 MiB)");
    }
    let _ = fs::remove_dir_all(fixture);
}

#[test]
fn read_assigned_unfolded_view_never_claims_no_record() {
    let fixture = scratch("unfolded-no-record");
    let global = fixture.join("global");
    fs::create_dir_all(&global).unwrap();

    // Empty routed union (no routes file, no fleet ledger) and an empty native record: the folded view is empty, so
    // row_nonblocking answers Ok(None) for a subject that may well exist in a record this snapshot never folded.
    let ctx = ctx_with_warm_tasks(&fixture, &global, "seat-alpha");

    // The folded view is empty, so task/7777 is not in it. read_assigned must answer holds(null) (UNREAD, absence
    // not proven), never holds(false) "no record": a snapshot that folded nothing cannot prove a row is absent.
    let ans = read_assigned(&ctx, "task/7777", Some("seat-alpha")).unwrap();
    assert_eq!(
        ans["holds"],
        json!(null),
        "an unfolded view must answer holds(null) UNREAD, never holds(false) claiming no record: {ans}"
    );
    assert!(
        ans["source"].as_str().unwrap().contains("not in the folded view"),
        "source must say absence is not proven: {ans}"
    );

    let _ = fs::remove_dir_all(fixture);
}

#[test]
fn part13q_state_claim_main_tip_and_ancestor_cache_avoid_repeated_git_spawns() {
    let nanos = SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let fixture = std::env::temp_dir().join(format!("fleet-stateclaim-p13q-{}-{nanos}", std::process::id()));
    let _ = fs::remove_dir_all(&fixture);
    let repo = fixture.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-C"])
            .arg(&repo)
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["remote", "add", "origin", "https://example.invalid/demo.git"]);
    fs::write(repo.join("a.txt"), "a\n").unwrap();
    run(&["add", "a.txt"]);
    run(&["commit", "-q", "-m", "c1"]);
    let c1 = run(&["rev-parse", "HEAD"]);
    fs::write(repo.join("b.txt"), "b\n").unwrap();
    run(&["add", "b.txt"]);
    run(&["commit", "-q", "-m", "c2"]);
    run(&["update-ref", "refs/remotes/origin/main", "HEAD"]);

    let payload = serde_json::Map::new();
    let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, Some("seat-x"));
    let ctx = LiveFactContext::new(
        fixture.join("global"),
        fixture.join("state"),
        scalars,
        payload,
        BTreeMap::new(),
        BTreeMap::new(),
        super::super::FactCaps::default(),
        None,
    );
    let places = vec![repo.to_string_lossy().into_owned()];
    let dl = || Instant::now() + std::time::Duration::from_secs(5);

    let g0 = STATE_CLAIM_GIT_CALLS.with(std::cell::Cell::get);
    let first = ancestor_holds_in(&ctx, &places, &c1, None, dl());
    let g1 = STATE_CLAIM_GIT_CALLS.with(std::cell::Cell::get);
    let second = ancestor_holds_in(&ctx, &places, &c1, None, dl());
    let g2 = STATE_CLAIM_GIT_CALLS.with(std::cell::Cell::get);

    assert_eq!(first["holds"], json!(true), "{first}");
    assert_eq!(second["holds"], json!(true), "{second}");
    assert_eq!(g1 - g0, 1, "cold ancestor check must resolve main_tip without git and spawn only 1 merge-base");
    assert_eq!(g2 - g1, 0, "warm ancestor check must spawn 0 git processes");
    let _ = fs::remove_dir_all(&fixture);
}

#[test]
fn session_and_stuck_reads_hit_warm_caches() {
    let fixture = scratch("warm-reads");
    let global = fixture.join("global");
    fs::create_dir_all(global.join(".state/rulehost")).unwrap();
    // seat-facts verdict file, padded so its first read is unmistakable in rchar.
    let pad = "x".repeat(256 << 10);
    fs::write(
        global.join(".state/rulehost/seat-facts.json"),
        json!({"at": 9_999_999_999.0_f64, "pad": pad, "seats": {"seat-x": {"live": "Working"}}}).to_string(),
    )
    .unwrap();
    let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));

    // a transcript bigger than SESSION_SCAN_BYTES, its last window holding the needle.
    let transcript = fixture.join("t.jsonl");
    {
        let mut t = String::new();
        let pad = "x".repeat(2000);
        for i in 0..2600u32 {
            t.push_str(&json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":format!("tu_{i}"),"name":"Read","input":{"file_path":format!("/p/{i}"),"pad":pad}}]}}).to_string());
            t.push('\n');
        }
        t.push_str(&json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu_hit","name":"Read","input":{"file_path":"NEEDLE-PATH"}}]}}).to_string());
        t.push('\n');
        fs::write(&transcript, t).unwrap();
    }
    assert!(fs::metadata(&transcript).unwrap().len() > SESSION_SCAN_BYTES);

    let mut payload = serde_json::Map::new();
    payload.insert("agent_transcript_path".into(), json!(transcript.to_string_lossy()));
    payload.insert("tool_use_id".into(), json!("tu_own"));
    let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, Some("seat-alpha"));
    let ctx = LiveFactContext::new(
        global.clone(),
        fixture.join("state"),
        scalars,
        payload,
        BTreeMap::new(),
        BTreeMap::new(),
        super::super::FactCaps::default(),
        None,
    );
    let dl = || Some(Instant::now() + Duration::from_secs(10));
    // a debug build's first catalog_default reads the shipped tables once per process — warm it
    // unmeasured so the byte ceilings below see only the rung's own reads.
    let _ = crate::facts::catalog_default("punt.tail_hold_bytes");

    // cold tail: skipped rather than paid a multi-MiB read.
    let c0 = thread_rchar();
    assert_eq!(session_read(&ctx, &["NEEDLE-PATH"], dl()), None);
    let cold = c0.zip(thread_rchar()).map(|(a, b)| b.saturating_sub(a)).unwrap_or(0);
    assert!(cold < (1 << 20), "a cold transcript tail must not be read for the advisory note: {cold} B");

    // warm tail (a sibling rung's wider window): the needle answers with ~0 bytes.
    crate::transcript_tail::read_tail(&transcript, SESSION_SCAN_BYTES, &ctx.settings).unwrap();
    let w0 = thread_rchar();
    assert_eq!(session_read(&ctx, &["NEEDLE-PATH"], dl()).as_deref(), Some("NEEDLE-PATH"));
    let warm = w0.zip(thread_rchar()).map(|(a, b)| b.saturating_sub(a)).unwrap_or(0);
    assert!(warm < (1 << 20), "a warm transcript tail must answer without re-reading: {warm} B");

    // seat-facts: the first read pays the file once, the settled second read pays ~0.
    let s0 = thread_rchar();
    let first = read_stuck(&ctx, "seat-x").unwrap();
    let s1 = thread_rchar();
    let paid = s0.zip(s1).map(|(a, b)| b.saturating_sub(a)).unwrap_or(0);
    let s2 = thread_rchar();
    assert_eq!(read_stuck(&ctx, "seat-x").unwrap(), first);
    let s3 = thread_rchar();
    let again = s2.zip(s3).map(|(a, b)| b.saturating_sub(a)).unwrap_or(0);
    assert!(paid > (64 << 10) && again < (32 << 10), "seat-facts.json must be read once then served settled: paid={paid} B again={again} B");
    let _ = fs::remove_dir_all(&fixture);
}
