//! Safe post-land proof-check parser and bounded executor for store rules whose `about:` path was touched.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// Maximum proof checks run in one land-meter pass.
pub const MAX_PROOFS_PER_PASS: usize = 3;
/// Bounded timeout for one proof command.
pub const PROOF_TIMEOUT: Duration = Duration::from_secs(120);
const PROOF_OUTPUT_CAP: usize = 64 * 1024;
const SUMMARY_MAX_CHARS: usize = 200;

/// Result of running one store rule's proof check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProofOutcome {
    Passed,
    /// The proof's test ran and failed.
    Failed(String),
    /// Every other end (spawn error, signal, timeout, build error, refusal): never retires a rule.
    Skipped(String),
}

/// Parse a rule's `proof:` command into a shell-free `fab test` of one cargo or go test, run on `head`.
pub fn parse_safe_proof_argv(proof: &str, repo_dir: &Path, head: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_tok = false;
    for ch in proof.chars() {
        if ch.is_control() {
            return Err("control character in proof command".into());
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                in_tok = true;
            }
            ' ' => {
                if in_tok {
                    tokens.push(std::mem::take(&mut cur));
                    in_tok = false;
                }
            }
            ';' | '&' | '|' | '$' | '`' | '<' | '>' | '(' | ')' | '\\' | '"' => {
                return Err(format!("disallowed shell character '{ch}' in proof command"));
            }
            _ => {
                cur.push(ch);
                in_tok = true;
            }
        }
    }
    if in_single {
        return Err("unterminated single quote in proof command".into());
    }
    if in_tok {
        tokens.push(cur);
    }
    if tokens.is_empty() {
        return Err("empty proof command".into());
    }
    let sub = match tokens.as_slice() {
        [a, b, dd, sub @ ..] if a == "fab" && b == "test" && dd == "--" => sub,
        all => all,
    };
    if !matches!(sub, [a, b, ..] if (a == "cargo" || a == "go") && b == "test") {
        return Err("proof command not in safe allowlist: cargo test, go test, or fab test -- one of those".into());
    }
    if sub.iter().any(|t| runs_a_program(t)) {
        return Err("proof command must not name a program for the test to run".into());
    }
    let repo = repo_dir.to_string_lossy();
    let door = ["fab", "test", "--repo", &repo, "--ref", head, "--"];
    Ok(door.iter().map(|s| s.to_string()).chain(sub.iter().cloned()).collect())
}

/// A cargo or go flag that makes the test run another program, with one dash or two, joined by `=` or not.
fn runs_a_program(tok: &str) -> bool {
    tok.starts_with('-') && matches!(tok.trim_start_matches('-').split('=').next(), Some("config" | "exec" | "toolexec" | "vettool"))
}

fn resolve_entry_point(program: &str) -> PathBuf {
    if program == "fab" {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(p) = exe.parent().and_then(Path::parent).map(|r| r.join("entry-points").join(program)) {
                if p.is_file() {
                    return p;
                }
            }
        }
    }
    PathBuf::from(program)
}

fn compact_summary(code: i32, out: &str, err: &str) -> String {
    let detail = err
        .lines()
        .rev()
        .chain(out.lines().rev())
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("non-zero exit");
    let short: String = detail.chars().take(SUMMARY_MAX_CHARS).collect();
    format!("exit {code}: {short}")
}

fn classify_fab_test_failure(code: i32, out: &str, err: &str) -> ProofOutcome {
    let summary = compact_summary(code, out, err);
    // Only the test runner's own verdict line: fab's "job …: FAILED" stands over a build error and a lost node too.
    let ran_and_failed = [out, err]
        .iter()
        .any(|s| s.lines().any(|l| l.starts_with("test result: FAILED") || l.starts_with("--- FAIL:")));
    if ran_and_failed {
        ProofOutcome::Failed(summary)
    } else {
        ProofOutcome::Skipped(format!("fab test did not finish a failing job ({summary})"))
    }
}

/// Execute an already-validated proof argv directly (never via a shell) under a bounded timeout.
pub fn run_proof_argv(argv: &[String], repo_dir: &Path, timeout: Duration) -> ProofOutcome {
    let Some((prog, args)) = argv.split_first() else {
        return ProofOutcome::Skipped("empty proof argv".into());
    };
    let mut cmd = std::process::Command::new(resolve_entry_point(prog));
    cmd.args(args).current_dir(repo_dir);
    match fleetd_infra::child::capped(&mut cmd, None, timeout, PROOF_OUTPUT_CAP) {
        Err(e) => ProofOutcome::Skipped(format!("spawn failed: {e}")),
        Ok(b) if !b.finished() => ProofOutcome::Skipped(format!("timed out after {}s", timeout.as_secs())),
        Ok(b) if b.ok() => ProofOutcome::Passed,
        Ok(b) => match b.code() {
            Some(code) => classify_fab_test_failure(code, &b.out_text(), &b.err_text()),
            None => ProofOutcome::Skipped("terminated by signal".into()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::land::meter::Meter;
    use serde_json::json;
    use std::process::Command;
    use std::sync::{Arc, Mutex};

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    fn parse(proof: &str) -> Result<Vec<String>, String> {
        parse_safe_proof_argv(proof, Path::new("/tmp/repo"), HEAD)
    }

    fn argv(sub: &[&str]) -> Vec<String> {
        ["fab", "test", "--repo", "/tmp/repo", "--ref", HEAD, "--"].iter().chain(sub).map(|s| s.to_string()).collect()
    }

    #[test]
    fn proof_check_parse_safe_argv() {
        assert_eq!(parse("cargo test -p foo -- bar").unwrap(), argv(&["cargo", "test", "-p", "foo", "--", "bar"]));
        assert_eq!(parse("go test ./... -run 'TestA|TestB'").unwrap(), argv(&["go", "test", "./...", "-run", "TestA|TestB"]));
        assert_eq!(parse("fab test -- cargo test -p x").unwrap(), argv(&["cargo", "test", "-p", "x"]));
        for bad in ["", "rm -rf /", "sh -c true", "cargo test; id", "cargo test | cat", "cargo test $(id)", "cargo test\nid", "fab test -- rm -rf /", "fab test --repo /etc -- cargo test -p x"] {
            assert!(parse(bad).is_err(), "must reject: {bad}");
        }
    }

    #[test]
    fn proof_fails_only_when_a_test_ran_and_failed() {
        for no_test_ran in [
            "fab: job job_1: FAILED node-a\nerror: could not compile `x` (lib) due to 1 previous error",
            "fab: job job_1: FAILED node-a\nerror: package ID specification `gone` did not match any packages",
            "fab: job job_1: FAILED node-a\nFAIL\texample.com/p [build failed]",
            "fab: job job_1: FAILED node-a lost",
            "fab test: refused",
            "error: expected `;`\n  |\n3 |     \"test result: FAILED\" x",
        ] {
            let got = classify_fab_test_failure(101, no_test_ran, "");
            assert!(matches!(got, ProofOutcome::Skipped(_)), "{no_test_ran:?}: {got:?}");
        }
        for ran in ["test result: FAILED. 0 passed; 1 failed", "--- FAIL: TestX (0.00s)"] {
            assert!(matches!(classify_fab_test_failure(101, ran, ""), ProofOutcome::Failed(_)), "{ran:?}");
        }
    }

    #[test]
    fn proof_never_runs_the_store_lint() {
        assert!(parse("fleet store lint").is_err());
    }

    #[test]
    fn proof_takes_no_fab_flag_and_no_program_runner() {
        for bad in [
            "fab test --send .env -- cargo test -p x",
            "fab test --patch /tmp/p -- cargo test -p x",
            "fab test name -- cargo test -p x",
            "cargo test --config target.x86_64-unknown-linux-gnu.runner=/bin/x",
            "cargo test --config=a.b=1",
            "go test -exec /bin/x ./...",
            "go test --exec=/bin/x ./...",
            "go test -toolexec=/bin/x ./...",
            "go test -vettool /bin/x ./...",
            "fab test -- go test ./... -exec /bin/x",
        ] {
            assert!(parse(bad).is_err(), "must reject: {bad}");
        }
    }

    struct RecordingRoom(Mutex<Vec<(String, String, String)>>);
    impl crate::land::ports::RoomPost for RecordingRoom {
        fn post(&self, room: &str, text: &str, key: &str) -> Result<(), String> {
            self.0.lock().unwrap().push((room.into(), text.into(), key.into()));
            Ok(())
        }
    }

    fn git_in(repo: &Path, args: &[&str]) {
        let st = Command::new("git").arg("-C").arg(repo).args(args)
            .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").status().unwrap();
        assert!(st.success(), "git {args:?}");
    }

    fn setup_repo(tag: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("g5-proof-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (repo, fleet, global) = (base.join("repo"), base.join("fleet"), base.join("fleet/_global"));
        std::fs::create_dir_all(global.join("priors")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(global.join("settings.json"), r#"{"land.red_cap.room":"ops"}"#).unwrap();
        git_in(&repo, &["init", "-b", "main"]);
        git_in(&repo, &["config", "fab.trunkRemote", "origin"]);
        git_in(&repo, &["config", "fab.trunkBranch", "main"]);
        std::fs::write(repo.join("src/init.rs"), "fn init() {}\n").unwrap();
        git_in(&repo, &["add", "."]);
        git_in(&repo, &["commit", "-m", "init"]);
        git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        (base, repo, fleet, global)
    }

    fn write_prior(global: &Path, id: &str, src: &str, about: &str, proof: &str, kw: &str) {
        let md = format!("---\nname: prior-{id}\nmetadata:\n  type: prior\n  id: {id}\n  statement: {id} {kw}\n  confidence: 0.80\n  load_class: dynamic\n  status: live\n  keywords: {kw}\n  source: {src}\n  about: {about}\n  proof: {proof}\n---\n\n{id}\n");
        std::fs::write(global.join("priors").join(format!("prior-{id}.md")), md).unwrap();
    }

    #[test]
    fn proof_check_meter_e2e() {
        let (base, repo, fleet, global) = setup_repo("meter");
        for (id, src, proof) in [
            ("outdated-rule", "agent-inferred", "cargo test -p outdated"),
            ("passing-rule", "agent-inferred", "cargo test -p passing"),
            ("owner-outdated", "owner 2026-01-01", "cargo test -p ownerfail"),
        ] {
            write_prior(&global, id, src, "path:src/foo.rs", proof, "quxneedle");
        }
        let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_c = calls.clone();
        let notices = Arc::new(RecordingRoom(Mutex::new(Vec::new())));
        let mut meter = Meter::new(&fleet, &fleet);
        meter.set_room_post(notices.clone());
        meter.set_proof_runner(Arc::new(move |argv, _| {
            calls_c.lock().unwrap().push(argv.to_vec());
            if argv.iter().any(|a| a == "passing") { ProofOutcome::Passed } else { ProofOutcome::Failed("exit 1: fail".into()) }
        }));
        let at = 1_800_000_000.0;
        let r1 = meter.meter_pass(&repo, at);
        assert_eq!(r1["proof_checks"]["checked"], json!(0), "{r1:?}");
        assert!(calls.lock().unwrap().is_empty() && notices.0.lock().unwrap().is_empty());
        std::fs::write(repo.join("src/foo.rs"), "pub fn foo() -> i32 { 2 }\n").unwrap();
        git_in(&repo, &["add", "src/foo.rs"]);
        git_in(&repo, &["commit", "-m", "touch foo"]);
        git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let landed = String::from_utf8(Command::new("git").arg("-C").arg(&repo).args(["rev-parse", "HEAD"]).output().unwrap().stdout).unwrap().trim().to_owned();
        let r2 = meter.meter_pass(&repo, at + 60.0);
        assert_eq!(r2["proof_checks"]["checked"], json!(3), "{r2:?}");
        // The landing may be at fault and go out again, so a first red retires nothing and rings nobody.
        assert_eq!((r2["proof_checks"]["retired"].clone(), r2["proof_checks"]["pending"].clone()), (json!([]), json!(2)), "{r2:?}");
        assert!(notices.0.lock().unwrap().is_empty());
        assert_eq!(meter.meter_pass(&repo, at + 120.0)["proof_checks"]["checked"], json!(0), "not asked again before the hour");
        let r2b = r2;
        let r2 = meter.meter_pass(&repo, at + 60.0 + 3600.0);
        assert_eq!(r2["proof_checks"]["checked"], json!(2), "{r2:?}");
        assert_eq!(r2["proof_checks"]["retired"].as_array().unwrap().len(), 1, "{r2:?}");
        assert_eq!(r2["proof_checks"]["retired"][0]["id"], json!("outdated-rule"));
        let wb = r2["proof_checks"]["retired"][0]["way_back"].as_str().unwrap_or("");
        assert!(wb.starts_with("fleet store add prior outdated-rule ") && wb.ends_with(" --force-new") && !wb.contains("revive"), "{wb}");
        assert_eq!(r2b["proof_checks"]["passed"][0]["id"], json!("passing-rule"));
        assert_eq!(r2["proof_checks"]["flagged_owner"][0]["id"], json!("owner-outdated"));
        let posted = notices.0.lock().unwrap().clone();
        assert_eq!(posted.len(), 2, "{posted:?}");
        assert!(posted.iter().any(|(r, t, _)| r == "ops" && t.contains("outdated-rule") && t.contains(&landed[..12]) && t.contains(wb)), "{posted:?}");
        assert!(posted.iter().any(|(r, t, _)| r == "ops" && t.contains("owner-outdated") && t.contains(&landed[..12])), "{posted:?}");
        let resolved: Vec<String> = fleetd_store::store_verbs::resolve(&global, "quxneedle", None, 10, at + 60.0)
            .into_iter().map(|(e, _)| e.id).collect();
        assert!(!resolved.contains(&"outdated-rule".into()) && resolved.contains(&"passing-rule".into()) && resolved.contains(&"owner-outdated".into()), "{resolved:?}");
        std::fs::write(repo.join("src/other.rs"), "pub fn other() {}\n").unwrap();
        git_in(&repo, &["add", "src/other.rs"]);
        git_in(&repo, &["commit", "-m", "touch other"]);
        git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let r3 = meter.meter_pass(&repo, at + 3720.0);
        assert_eq!((r3["proof_checks"]["checked"].clone(), notices.0.lock().unwrap().len()), (json!(0), 2), "{r3:?}");
        git_in(&repo, &["mv", "src/foo.rs", "src/bar.rs"]);
        git_in(&repo, &["commit", "-m", "move foo"]);
        git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let r4 = meter.meter_pass(&repo, at + 3780.0);
        let on_head = calls.lock().unwrap().iter().filter(|a| a.windows(2).any(|w| w[0] == "--ref" && w[1] == landed)).count();
        assert_eq!((r4["proof_checks"]["checked"].clone(), on_head), (json!(2), 5), "{r4:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn proof_check_queue_overflow_and_transient_retry() {
        let (base, repo, fleet, global) = setup_repo("queue");
        for id in ["r1", "r2", "r3", "r4"] {
            write_prior(&global, id, "agent-inferred", "path:src/foo.rs", &format!("cargo test -p {id}"), "qneedle");
        }
        let state_path = crate::land::shared::state_dir_path(&fleet, &fleet, &repo).join("land-meter.json");
        let read_pending = || -> usize {
            serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&state_path).unwrap_or_default()).ok()
                .and_then(|v| v.get("proof_check_pending")?.as_array().map(Vec::len)).unwrap_or(0)
        };
        let at = 1_800_000_000.0;
        let mk = |f: Arc<dyn Fn(&[String], &Path) -> ProofOutcome + Send + Sync>| { let mut m = Meter::new(&fleet, &fleet); m.set_proof_runner(f); m };
        let r4_fails: Arc<dyn Fn(&[String], &Path) -> ProofOutcome + Send + Sync> = Arc::new(|argv, _| {
            if argv.iter().any(|a| a == "r4") { ProofOutcome::Failed("exit 1: r4 fail".into()) } else { ProofOutcome::Passed }
        });
        assert_eq!(mk(r4_fails.clone()).meter_pass(&repo, at)["proof_checks"]["checked"], json!(0));
        std::fs::write(repo.join("src/foo.rs"), "pub fn foo() {}\n").unwrap();
        git_in(&repo, &["add", "src/foo.rs"]); git_in(&repo, &["commit", "-m", "touch foo"]); git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let p1 = mk(r4_fails.clone()).meter_pass(&repo, at + 60.0);
        assert_eq!((p1["proof_checks"]["checked"].clone(), read_pending()), (json!(3), 1), "{p1:?}");
        // r4 waited its turn and fails; the landing goes out of main again, and the rule, which was right, stays.
        let p2 = mk(r4_fails.clone()).meter_pass(&repo, at + 120.0);
        assert_eq!((p2["proof_checks"]["checked"].clone(), p2["proof_checks"]["retired"].clone(), read_pending()), (json!(1), json!([]), 1), "{p2:?}");
        git_in(&repo, &["revert", "--no-edit", "HEAD"]); git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let out = String::from_utf8(Command::new("git").arg("-C").arg(&repo).args(["rev-parse", "HEAD"]).output().unwrap().stdout).unwrap().trim().to_owned();
        assert_eq!(mk(r4_fails).meter_pass(&repo, at + 130.0)["proof_checks"]["retired"], json!([]));
        let healed: Arc<dyn Fn(&[String], &Path) -> ProofOutcome + Send + Sync> = Arc::new(move |argv, _| {
            if argv.contains(&out) { ProofOutcome::Passed } else { ProofOutcome::Failed("asked on the landing that went out".into()) }
        });
        let p3 = mk(healed).meter_pass(&repo, at + 3721.0);
        assert_eq!((p3["proof_checks"]["passed"][0]["id"].clone(), p3["proof_checks"]["retired"].clone(), read_pending()), (json!("r4"), json!([]), 0), "{p3:?}");
        for id in ["flaky", "stuck"] {
            write_prior(&global, id, "agent-inferred", "path:src/bar.rs", &format!("cargo test -p {id}"), "qneedle");
        }
        std::fs::write(repo.join("src/bar.rs"), "pub fn bar() {}\n").unwrap();
        git_in(&repo, &["add", "src/bar.rs"]); git_in(&repo, &["commit", "-m", "touch bar"]); git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let flaky_runs = Arc::new(Mutex::new(0u32));
        let flaky_c = flaky_runs.clone();
        let retry: Arc<dyn Fn(&[String], &Path) -> ProofOutcome + Send + Sync> = Arc::new(move |argv, _| {
            if argv.iter().any(|a| a == "flaky") {
                let mut n = flaky_c.lock().unwrap();
                *n += 1;
                if *n == 1 { ProofOutcome::Skipped("timed out".into()) } else { ProofOutcome::Passed }
            } else { ProofOutcome::Skipped("timed out".into()) }
        });
        assert_eq!((mk(retry.clone()).meter_pass(&repo, at + 3780.0)["proof_checks"]["checked"].clone(), read_pending()), (json!(2), 2));
        let t2 = mk(retry.clone()).meter_pass(&repo, at + 3840.0);
        assert_eq!((t2["proof_checks"]["passed"][0]["id"].clone(), read_pending()), (json!("flaky"), 1), "{t2:?}");
        assert_eq!((mk(retry.clone()).meter_pass(&repo, at + 3900.0)["proof_checks"]["checked"].clone(), read_pending()), (json!(1), 0));
        assert_eq!(mk(retry).meter_pass(&repo, at + 3960.0)["proof_checks"]["checked"], json!(0));
        let _ = std::fs::remove_dir_all(&base);
    }
}
