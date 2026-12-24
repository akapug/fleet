//! `git.path_log`: the last commits on each repository path a spawn brief names (`rules/spawn_lastgood.ts`), read inside a hard wall budget.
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
//! - A path's commits follow from HEAD's commit, so they are kept under it and a second brief naming the path starts no
//!   git, in any worktree on that commit. Only the age moves with the clock: git is asked the commit's time (`%at`) and
//!   `ago` words it as git's own `%ar` does.

use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

/// One path's `git log` stdout, at most this many bytes (K short lines).
const MAX_STDOUT: usize = 64 << 10;
/// Short sha, author time, subject, unit-separated.
const FORMAT: &str = "--format=%h%x1f%at%x1f%s";
/// Paths whose commits are kept, and the longest `git log` answer that is.
const KEPT_MAX: usize = 256;
const KEPT_STDOUT: usize = 8 << 10;

struct Commit {
    sha: String,
    at: Option<i64>,
    subject: String,
}
fleetd_infra::heap_size!(Commit; sha, subject);

/// (common dir, HEAD's commit, what can change a commit's history under it, path, how many).
type Key = (PathBuf, String, String, String, String);

#[derive(Default)]
struct Kept {
    tick: u64,
    entries: HashMap<Key, (u64, Arc<Vec<Commit>>)>,
}

fn kept() -> &'static Mutex<Kept> {
    static KEPT: OnceLock<Mutex<Kept>> = OnceLock::new();
    KEPT.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new("hooks.path_log.commits", "facts/path_log.rs:kept", "a path's last commits, kept under HEAD's commit");
            Some(vec![r.bound(KEPT_MAX).read(kept(), |r, k| r.of(k.entries.len(), &k.entries))])
        });
        Mutex::new(Kept::default())
    })
}

/// (common dir, HEAD's commit, history stamp) of the checkout at `top`, read from its files; None keeps nothing. A
/// shallow boundary, a graft or a replaced object changes what git walks from the same commit.
fn head_of(top: &str) -> Option<(PathBuf, String, String)> {
    let common = fleetd_infra::revlist_cache::gitdirs_no_spawn(Path::new(top))?.1;
    let head = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(Path::new(top), "HEAD")?;
    let stamp = ["shallow", "info/grafts", "refs/replace"].map(|f| match std::fs::symlink_metadata(common.join(f)) {
        Ok(m) => format!("{}.{}.{}.{}", m.ino(), m.len(), m.mtime(), m.mtime_nsec()),
        Err(_) => String::new(),
    });
    Some((common, head, stamp.join(" ")))
}

/// git's own words for an age (date.c `show_date_relative`), so a kept commit reads as a fresh `%ar` would.
fn ago(at: i64, now: i64) -> String {
    let many = |n: i64, unit: &str| format!("{n} {unit}{}", if n == 1 { "" } else { "s" });
    if now < at {
        return "in the future".into();
    }
    let seconds = now - at;
    let minutes = (seconds + 30) / 60;
    let hours = (minutes + 30) / 60;
    let days = (hours + 12) / 24;
    let said = if seconds < 90 {
        many(seconds, "second")
    } else if minutes < 90 {
        many(minutes, "minute")
    } else if hours < 36 {
        many(hours, "hour")
    } else if days < 14 {
        many(days, "day")
    } else if days < 70 {
        many((days + 3) / 7, "week")
    } else if days < 365 {
        many((days + 15) / 30, "month")
    } else if days < 1825 {
        let months = (days * 24 + 365) / 730;
        match months % 12 {
            0 => many(months / 12, "year"),
            rest => format!("{}, {}", many(months / 12, "year"), many(rest, "month")),
        }
    } else {
        many((days + 183) / 365, "year")
    };
    said + " ago"
}

#[cfg(test)]
static STARTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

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

/// One path's commits: kept under this HEAD, else read from git and kept.
fn commits_of(top: &str, head: Option<&(PathBuf, String, String)>, rel: &str, n: &str, deadline: Instant) -> Option<Arc<Vec<Commit>>> {
    let key = head.map(|(common, sha, stamp)| (common.clone(), sha.clone(), stamp.clone(), rel.to_owned(), n.to_owned()));
    if let Some(key) = &key {
        let mut k = kept().lock().unwrap_or_else(|e| e.into_inner());
        k.tick += 1;
        let tick = k.tick;
        if let Some((used, found)) = k.entries.get_mut(key) {
            *used = tick;
            return Some(found.clone());
        }
    }
    let out = log_of(top, rel, n, deadline)?;
    let found: Vec<Commit> = out
        .split('\n')
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\u{1f}');
            let (sha, at, subject) = (parts.next()?, parts.next()?, parts.next()?);
            (!sha.is_empty()).then(|| Commit { sha: sha.to_owned(), at: at.parse().ok(), subject: subject.to_owned() })
        })
        .collect();
    let found = Arc::new(found);
    // Kept only when HEAD still stands where it stood before git read it.
    if let Some(key) = key.filter(|_| out.len() <= KEPT_STDOUT && head_of(top).as_ref() == head) {
        let mut k = kept().lock().unwrap_or_else(|e| e.into_inner());
        if k.entries.len() >= KEPT_MAX {
            if let Some(oldest) = k.entries.iter().min_by_key(|(_, (used, _))| *used).map(|(key, _)| key.clone()) {
                k.entries.remove(&oldest);
            }
        }
        k.tick += 1;
        let tick = k.tick;
        k.entries.insert(key, (tick, found.clone()));
    }
    Some(found)
}

/// One path's log inside the shared deadline: stdout, or None past the deadline or on a non-zero exit.
fn log_of(top: &str, rel: &str, n: &str, deadline: Instant) -> Option<String> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return None;
    }
    #[cfg(test)]
    STARTED.lock().unwrap().push(top.to_owned());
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
    let head = head_of(&top);
    let outs: Vec<Option<Arc<Vec<Commit>>>> = std::thread::scope(|s| {
        let handles: Vec<_> = chosen.iter().map(|rel| s.spawn(|| commits_of(&top, head.as_ref(), rel, &n, deadline))).collect();
        // Each thread is bound by the same deadline (its child is killed past it), so every join returns by then.
        handles.into_iter().map(|h| h.join().ok().flatten()).collect()
    });
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let mut rows = Vec::new();
    for (rel, out) in chosen.iter().zip(outs) {
        let Some(out) = out else { return Ok(Value::Null) };
        let found: Vec<Value> = out
            .iter()
            .map(|c| json!({"sha": c.sha, "ago": c.at.map(|at| ago(at, now)).unwrap_or_default(), "subject": c.subject}))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn git(repo: &Path, args: &[&str], date: Option<i64>) -> String {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(repo).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(args);
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
        if let Some(at) = date {
            cmd.env("GIT_AUTHOR_DATE", format!("{at} +0000"));
        }
        let out = cmd.output().expect("git");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim_end().to_owned()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fleet-path-log-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("main")).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        git(&dir.join("main"), &["init", "-q", "-b", "main"], None);
        dir
    }

    fn commit(repo: &Path, file: &str, says: &str) -> String {
        std::fs::write(repo.join(file), says).unwrap();
        git(repo, &["add", file], None);
        git(repo, &["commit", "-q", "-m", says], None);
        git(repo, &["rev-parse", "--short", "HEAD"], None)
    }

    /// The path's subjects as the fact answers them, and how many gits that took under `below`.
    fn asked(below: &Path, at: &Path, path: &str) -> (Vec<String>, usize) {
        let below = below.to_str().unwrap();
        let count = || STARTED.lock().unwrap().iter().filter(|t| t.starts_with(below)).count();
        let before = count();
        let got = read(&json!({"at": at.to_str().unwrap(), "paths": [path], "limit": 4, "commits": 3, "budget_ms": 30_000})).unwrap();
        let commits = got[0]["commits"].as_array().unwrap_or_else(|| panic!("no commits: {got}"));
        (commits.iter().map(|c| c["subject"].as_str().unwrap().to_owned()).collect(), count() - before)
    }

    #[test]
    fn a_paths_commits_are_read_once_until_head_moves() {
        let dir = scratch("kept");
        let (main, room) = (dir.join("main"), dir.join("room"));
        commit(&main, "a", "one");
        assert_eq!(asked(&dir, &main, "a"), (vec!["one".into()], 1), "the first brief asks git");
        assert_eq!(asked(&dir, &main, "a"), (vec!["one".into()], 0), "a second one does not");
        git(&main, &["pack-refs", "--all"], None);
        assert_eq!(asked(&dir, &main, "a"), (vec!["one".into()], 0), "nor with the same commit in a packed ref");
        git(&main, &["worktree", "add", "-q", "--detach", room.to_str().unwrap()], None);
        assert_eq!(asked(&dir, &room, "a"), (vec!["one".into()], 0), "nor from a detached worktree on that commit");
        commit(&main, "a", "two");
        assert_eq!(asked(&dir, &main, "a"), (vec!["two".into(), "one".into()], 1), "a new commit is read");
        assert_eq!(asked(&dir, &room, "a"), (vec!["one".into()], 0), "and the worktree left behind keeps its own answer");
        git(&main, &["reset", "-q", "--hard", "HEAD~1"], None);
        assert_eq!(asked(&dir, &main, "a").0, ["one"], "a branch moved back reads as it stands");
        let got = crate::census_row::of("hooks.path_log.commits", fleetd_infra::heap::registered);
        assert!(got.bound == Some(KEPT_MAX) && got.entries >= 2, "{got:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_age_is_worded_as_git_words_it() {
        let dir = scratch("ages");
        let main = dir.join("main");
        const M: i64 = 60;
        const H: i64 = 60 * M;
        const D: i64 = 24 * H;
        // Each a little past its unit's edge, so the seconds this test takes never move the word.
        let ages = [
            -H, 100, 2 * M, 45 * M, 89 * M, 91 * M, 2 * H, 34 * H, 36 * H, 3 * D, 13 * D, 15 * D, 30 * D, 68 * D, 71 * D, 100 * D,
            300 * D, 363 * D, 366 * D, 400 * D, 500 * D, 731 * D, 1000 * D, 1500 * D, 1823 * D, 1826 * D, 2300 * D, 9000 * D,
        ];
        let base = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        for age in ages {
            git(&main, &["commit", "-q", "--allow-empty", "-m", "x"], Some(base - age));
        }
        let out = git(&main, &["log", "--format=%at %ar"], None);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        let mut compared = 0;
        for line in out.lines() {
            let (at, want) = line.split_once(' ').unwrap();
            assert_eq!(ago(at.parse().unwrap(), now), want, "{line}");
            compared += 1;
        }
        assert_eq!(compared, ages.len());
        for (age, want) in [(0, "0 seconds ago"), (1, "1 second ago"), (365 * D, "1 year ago")] {
            assert_eq!(ago(base - age, base), want);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
