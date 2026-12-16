//! `fleet capsule <session-id-prefix>` (duty 1): the session's era on HEAD before its last activity, as local time,
//! and the commands to stand it up; prints commands, writes nothing. Ported from gen3's Rust arm (fleet-rebuild
//! a760f49072 rust/crates/fleetd-bin/src/cli_capsule.rs) onto gen5's seams: the catalog is [`crate::sessioncat`]'s one
//! `cv ls` read and the bounded child runner is `fleetd_infra::child::capped`.
//!
//! gen3 `fleetd/sessions/verbs.py` `capsule_verb` (gen 1's `fleet/capsule.py`): help is the usage on stdout; bare or a
//! catalog miss is a refusal; a cwd that is not a git repo (or vanished) answers the no-era lines; otherwise a bounded
//! `git -C <cwd> rev-list -1 [--before=<local stamp>] HEAD` names the era and the worktree/resume commands.

use crate::sessioncat::{self, Res};
use fleetd_infra::duty::CliAnswer;
use fleetd_seats::pytext::{clip, py_str};
use serde_json::Value;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// verbs.py `capsule_verb`'s usage.
pub const USAGE: &str = "usage: fleet capsule <session-id-prefix>";
const MAX_PIPE_BYTES: usize = 64 * 1024;

/// `pk.cv_stamp_epoch(value)`: ISO-8601 date/datetime (optional fractional seconds and Z/±HH:MM) -> UTC epoch.
fn cv_stamp_epoch(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_str)
        .and_then(fleetd_infra::time::UtcTimestamp::parse_iso_utc)
        .map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
}

/// Format an epoch as local time `%Y-%m-%d %H:%M:%S` through GNU `date`, bounded.
fn format_localtime(epoch: f64) -> Option<String> {
    let whole = epoch.trunc() as i64;
    let mut cmd = Command::new("date");
    cmd.args(["-d", &format!("@{whole}"), "+%Y-%m-%d %H:%M:%S"]);
    let got = fleetd_infra::child::capped(&mut cmd, None, Duration::from_secs(3), MAX_PIPE_BYTES).ok()?;
    if !got.finished() || !got.ok() {
        return None;
    }
    let text = String::from_utf8_lossy(&got.out).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// `fleet capsule ...`: `args` the words after the verb.
pub fn serve(global: &Path, state_root: &Path, args: &[String]) -> CliAnswer {
    if fleetd_infra::argv::asks_help(args) {
        return CliAnswer::out(0, vec![USAGE.to_string()]);
    }
    let Some(prefix) = args.first() else {
        return CliAnswer::refuse(2, USAGE.to_string());
    };
    let settings = crate::server::FleetSettings::new(global, state_root);
    let row = match sessioncat::resolve(&settings, global, prefix) {
        Res::Row(row) => row,
        Res::Why(why) => return CliAnswer::refuse(1, format!("fleet capsule: {}", sessioncat::cv_why(&why))),
        Res::Defer(why) => return sessioncat::defer("capsule", why),
    };
    let Some(sid) = row.get("id").and_then(Value::as_str) else {
        return sessioncat::defer("capsule", "cli.run.capsule.id");
    };
    let cwd = match row.get("cwd") {
        None | Some(Value::Null) => "",
        Some(Value::String(s)) => s.as_str(),
        _ => return sessioncat::defer("capsule", "cli.run.capsule.cwd"),
    };
    let harness = match row.get("harness") {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        other => py_str(other),
    };
    let title = clip(row.get("title").and_then(Value::as_str).unwrap_or(""), 70);
    let short = clip(sid, 8);
    let mut lines = vec![format!("fleet capsule {short} ({harness}): {title}")];
    if cwd.is_empty() || !Path::new(cwd).join(".git").exists() {
        lines.push("  session cwd is not a git repo (or vanished) — no era sha".to_string());
        lines.push(format!("  resume:  fleet sessions resume {short}"));
        return CliAnswer::out(0, lines);
    }
    let when = match cv_stamp_epoch(row.get("updated_at")) {
        Some(epoch) => match format_localtime(epoch) {
            Some(when) => Some(when),
            None => return sessioncat::defer("capsule", "cli.run.capsule.localtime"),
        },
        None => None,
    };
    let mut git = Command::new("git");
    git.args(["-C", cwd, "rev-list", "-1"]);
    if let Some(ref when) = when {
        git.arg(format!("--before={when}"));
    }
    git.arg("HEAD");
    let sha = match fleetd_infra::child::capped(&mut git, None, Duration::from_secs(10), MAX_PIPE_BYTES) {
        Ok(got) if got.finished() && got.code() == Some(0) => String::from_utf8_lossy(&got.out).trim().to_string(),
        Ok(got) if got.finished() => String::new(),
        _ => return sessioncat::defer("capsule", "cli.run.capsule.git"),
    };
    if sha.is_empty() {
        lines.push("  no commit on HEAD before the session's last activity".to_string());
        lines.push(format!("  resume:  fleet sessions resume {short}"));
        return CliAnswer::out(0, lines);
    }
    let sha8 = clip(&sha, 8);
    let sha12 = clip(&sha, 12);
    let tree = format!("{}-capsules/{short}-{sha8}", cwd.trim_end_matches('/'));
    let when_label = when.as_deref().unwrap_or("undated");
    lines.push(format!("  era: {sha12} on HEAD ({when_label})"));
    lines.push(format!("  materialize:  git -C {cwd} worktree add {tree} {sha}"));
    lines.push(format!("  resume in place (safest):   fleet sessions resume {short}"));
    lines.push(format!("  resume inside the era:      fleet rehome {short} {tree} && fleet sessions resume {short}"));
    CliAnswer::out(0, lines)
}

/// Whether `fleet capsule` writes: it never does (it prints commands).
pub fn writes(_args: &[&str]) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("fleetd-capsule-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn parses_cv_stamps() {
        assert_eq!(
            cv_stamp_epoch(Some(&Value::String("2024-01-15T12:00:00+00:00".into()))),
            Some(1705320000.0)
        );
        assert_eq!(
            cv_stamp_epoch(Some(&Value::String("2024-01-15T12:00:00.5Z".into()))),
            Some(1705320000.5)
        );
        assert_eq!(
            cv_stamp_epoch(Some(&Value::String("2020-01-01T00:00:00Z".into()))),
            Some(1577836800.0)
        );
        assert_eq!(cv_stamp_epoch(Some(&Value::String("not-a-date".into()))), None);
        assert_eq!(cv_stamp_epoch(None), None);
    }

    #[test]
    fn help_and_bare_usage() {
        let d = dir("usage");
        let bare = serve(&d, &d, &[]);
        assert_eq!(bare.rc, 2);
        assert_eq!(bare.notes, vec![USAGE.to_string()]);
        let help = serve(&d, &d, &["-h".to_string()]);
        assert_eq!(help.rc, 0);
        assert_eq!(help.lines, vec![USAGE.to_string()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn worktree_git_file_resolves_era_sha() {
        use std::os::unix::fs::PermissionsExt;
        let d = dir("worktree");
        let repo = d.join("repo");
        let wt = d.join("wt");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |cwd: &Path, args: &[&str]| {
            let st = Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        git(&repo, &["init", "-q"]);
        std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
        git(&repo, &["add", "a.txt"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        git(&repo, &["worktree", "add", "-q", "-b", "seat/test", wt.to_str().unwrap()]);
        assert!(wt.join(".git").is_file(), "worktree .git must be a regular file");
        let cv = d.join("fake-cv");
        let rows = serde_json::json!([{
            "id": "abcdef12-3456-7890-abcd-ef1234567890",
            "harness": "claude",
            "cwd": wt.to_string_lossy(),
            "title": "worktree session",
            "updated_at": "2099-01-01T00:00:00Z"
        }]);
        std::fs::write(&cv, format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", rows.to_string().replace('\'', "'\\''"))).unwrap();
        std::fs::set_permissions(&cv, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(d.join("settings.json"), serde_json::json!({"sessions.cv_exe": cv.to_string_lossy()}).to_string()).unwrap();
        let a = serve(&d, &d, &["abcdef12".to_string()]);
        assert_eq!(a.rc, 0, "{a:?}");
        assert!(a.lines.iter().any(|l| l.contains("era: ")), "expected era sha for git worktree, got: {:?}", a.lines);
        let _ = std::fs::remove_dir_all(&d);
    }
}
