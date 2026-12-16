//! `git.path_log`: the last commits on each repository path a spawn brief names (`rules/spawn_lastgood.ts`), read inside a
//! hard wall budget. Ported from gen3 rust/crates/fleetd-rulehost/src/path_log.rs (7f29dda974f3, f55bed70ef81; gen3's
//! Python twin fleetd/whatchanged.py `path_log`), held to gen3's answers by the spawn-lastgood parity part
//! (blackbox/06-hooks-rulehost/gen3-rule-parity) and tests/gen3_hotfix_7f29dda974f3.rs.
//!
//! `{at, paths, limit, commits, budget_ms}` -> `[{path, commits: [{sha, ago, subject}]}]` | null.
//!
//! - The worktree top is the nearest directory above `at` holding a `.git` (a directory or a linked worktree's file),
//!   found by name, never by running git. No top answers `[]`.
//! - A name resolves under the top (an absolute name only when it starts with the top; no `.`/`..` parts) and must
//!   exist there, or its directory must (a file a revert deleted keeps its history); the first `limit` distinct resolved
//!   names are read, the count checked BEFORE each name is resolved, so limit 0 reads none. None resolved answers `[]`.
//! - One `git log -n <commits> --no-merges` per path, all started at once and all bound by ONE deadline, `budget_ms`
//!   after the read began (`fleetd_infra::child::capped`, which kills a child's process group past it). Any git past the
//!   deadline, or exiting non-zero, answers null: the rule then attaches nothing, never a partial or slow note.

use serde_json::{json, Map, Value};
use std::path::Path;
use std::process::Command;
use std::time::Instant;

/// One path's `git log` stdout, at most this many bytes (K short lines).
const MAX_STDOUT: usize = 64 << 10;
/// The format both readers ask: short sha, git's relative age, subject, unit-separated.
const FORMAT: &str = "--format=%h%x1f%ar%x1f%s";

fn top_of(at: &str) -> Option<String> {
    let mut here = at.trim_end_matches('/').to_string();
    if here.is_empty() {
        here = "/".into();
    }
    loop {
        let dotgit = if here == "/" { "/.git".to_string() } else { format!("{here}/.git") };
        if std::fs::symlink_metadata(&dotgit).is_ok() {
            return Some(here);
        }
        let up = Path::new(&here).parent()?.to_string_lossy().into_owned();
        if up == here || up.is_empty() {
            return None;
        }
        here = up;
    }
}

fn relative(top: &str, name: &str) -> Option<String> {
    let top = top.trim_end_matches('/');
    let mut rest = name;
    if name.starts_with('/') {
        rest = name.strip_prefix(top)?.strip_prefix('/')?;
    }
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    if parts.is_empty() || parts.contains(&"..") {
        return None;
    }
    Some(parts.join("/"))
}

/// A path the worktree has, or had: it exists, or its directory (below the top) does, so a file a revert deleted is read.
fn present(top: &str, rel: &str) -> bool {
    let top = Path::new(top);
    if std::fs::symlink_metadata(top.join(rel)).is_ok() {
        return true;
    }
    match rel.rsplit_once('/') {
        Some((parent, _)) => top.join(parent).is_dir(),
        None => false,
    }
}

fn number(obj: &Map<String, Value>, key: &str) -> Result<f64, String> {
    obj.get(key).and_then(Value::as_f64).filter(|f| f.is_finite()).ok_or_else(|| format!("git.path_log wants {key}: number"))
}

/// One path's log inside the shared deadline: stdout, or None past the deadline or on a non-zero exit.
fn log_of(top: &str, rel: &str, n: &str, deadline: Instant) -> Option<String> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return None;
    }
    let mut cmd = Command::new("git");
    cmd.args(fleetd_infra::child::QUIET_GIT)
        .args(["--no-pager", "-C", top, "log", "-n", n, "--no-merges", FORMAT, "--", rel])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1");
    let got = fleetd_infra::child::capped(&mut cmd, None, left, MAX_STDOUT + 1).ok()?;
    (got.finished() && got.code() == Some(0) && got.out.len() <= MAX_STDOUT).then(|| got.out_text())
}

/// `git.path_log`'s reader.
pub fn read(args: &Value) -> Result<Value, String> {
    let started = Instant::now();
    let obj = args.as_object().ok_or("git.path_log wants an object")?;
    let at = obj.get("at").and_then(Value::as_str).ok_or("git.path_log wants at: string")?;
    let names = obj.get("paths").and_then(Value::as_array).ok_or("git.path_log wants paths: string[]")?;
    let limit = number(obj, "limit")?.max(0.0) as usize;
    let commits = number(obj, "commits")?.max(0.0) as i64;
    let budget = fleetd_infra::time::safe_duration_secs(number(obj, "budget_ms")?.max(0.0) / 1000.0);
    let deadline = started + budget;
    let Some(top) = (if at.starts_with('/') { top_of(at) } else { None }) else {
        return Ok(Value::Array(Vec::new()));
    };
    let mut chosen: Vec<String> = Vec::new();
    for name in names {
        if chosen.len() >= limit {
            break;
        }
        let Some(rel) = name.as_str().and_then(|n| relative(&top, n)) else { continue };
        if chosen.contains(&rel) || !present(&top, &rel) {
            continue;
        }
        chosen.push(rel);
    }
    if chosen.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    let n = commits.to_string();
    let outs: Vec<Option<String>> = std::thread::scope(|s| {
        let handles: Vec<_> = chosen.iter().map(|rel| s.spawn(|| log_of(&top, rel, &n, deadline))).collect();
        // Each thread is bound by the same deadline (its child is killed past it), so every join returns by then.
        handles.into_iter().map(|h| h.join().ok().flatten()).collect()
    });
    let mut rows = Vec::new();
    for (rel, out) in chosen.iter().zip(outs) {
        let Some(out) = out else { return Ok(Value::Null) };
        let found: Vec<Value> = out
            .split('\n')
            .filter_map(|line| {
                let parts: Vec<&str> = line.splitn(3, '\u{1f}').collect();
                (parts.len() == 3 && !parts[0].is_empty())
                    .then(|| json!({"sha": parts[0], "ago": parts[1], "subject": parts[2]}))
            })
            .collect();
        if !found.is_empty() {
            rows.push(json!({"path": rel, "commits": found}));
        }
    }
    if Instant::now() > deadline {
        return Ok(Value::Null);
    }
    Ok(Value::Array(rows))
}
