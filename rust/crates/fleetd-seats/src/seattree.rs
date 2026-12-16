
//! A seat's tree against its own trunk, at the start of the seat (gen3 `f960b848cd5b` +
//! `152243b51c5e`, `fleetd/seats/seattree.py`; blackbox row
//! `02-seats-sessions/gen3-hotfix-f960b848cd5b-seat-start-tree-refresh-preserves-ignored.json`,
//! which also covers the native-door twin `65f5c8c9456c`).
//!
//! fleet-rebuild-neon launched with its cwd in a worktree 10,173 commits behind gen3 origin/main
//! (its tip from 11-22) and ported gen5 code from those old gen3 files: nothing at its start said
//! the tree was old. Every start now reads how far its tree sits behind that repo's own
//! origin/main, FROM LOCAL REFS ONLY (no fetch: a start never waits on the network), and past
//! `seats.launch_stale_behind_max` it does the cheap safe thing:
//!
//! - a tree it can move without losing anything (no tracked change, no commit outside the trunk,
//!   on the seat's own home branch `seats.home_branch_template` or on a detached HEAD) is
//!   fast-forwarded to the trunk at the effect boundary ([`at_start`], called from
//!   `duty::seat_start_verb` before the pane host starts the seat); git itself refuses a move
//!   that would overwrite an untracked file, and `--no-overwrite-ignore` keeps an ignored path
//!   upstream starts tracking (152243b51c5e);
//! - any other tree starts as it is, its first turn carries one plain warning line
//!   ([`with_warning`], folded into the default first turn in `duty::build_start`), and the start
//!   writes a counted row.
//!
//! It never discards work: no reset, no checkout of another branch, no clean. A read or a move
//! that fails never stops a start. The rows go to `<global>/.state/seat-tree.jsonl`, one per stale
//! start: refreshed, refresh-failed or warned.

use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The setting: commits behind the repo's own trunk a start's tree may be before the start acts;
/// 0 turns the check off (the rollback).
pub(crate) const LIMIT_KEY: &str = "seats.launch_stale_behind_max";
/// The seat home's branch template (`seat/{seat}` by default): the one named branch a start may
/// fast-forward.
pub(crate) const BRANCH_KEY: &str = "seats.home_branch_template";
/// The trunk refs, first found wins: the remote's main, else the branch its HEAD names.
const BASES: [&str; 2] = ["refs/remotes/origin/main", "refs/remotes/origin/HEAD"];
/// The shipped catalog default of [`LIMIT_KEY`] (gen3 `defaults.d/seats.json`).
const LIMIT_DEFAULT: i64 = 1000;
/// The shipped catalog default of [`BRANCH_KEY`].
const BRANCH_DEFAULT: &str = "seat/{seat}";
/// Seconds one local git read or move may take; a start never waits longer on its tree.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
/// gen3 `ownergrants.JOIN`: the blank line between the first turn and the warning that follows it.
const JOIN: &str = "\n\n";

/// What a stale tree gets: moved to its trunk, or left with the reason it stays.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Said {
    /// A tree a move cannot cost anything: fast-forward (or detach) to the trunk.
    Refresh,
    /// Any other stale tree: the joined plain reasons it was not moved.
    Warn(String),
}

/// gen3 `seattree.Tree`: the checkout's read against its trunk.
#[derive(Debug, Clone)]
pub(crate) struct Tree {
    /// The checkout's top folder.
    pub top: String,
    /// The trunk ref read, short (`origin/main`).
    pub base: String,
    /// Commits on the trunk the tree's HEAD does not hold.
    pub behind: i64,
    /// Commits HEAD holds that the trunk does not (work a move must keep).
    pub outside: i64,
    /// The branch HEAD names, `None` when detached.
    pub branch: Option<String>,
    /// Tracked files changed in the tree (untracked ones git itself protects).
    pub dirty: usize,
    /// How old the trunk ref's tip is, as git says it (`%cr`; at the most, when last fetched).
    pub age: String,
}

/// One bounded git call's answer: exit code (-1 when it did not run or was stopped), stdout, stderr.
struct Ran {
    code: i32,
    out: String,
    err: String,
}

impl Ran {
    fn ok(&self) -> bool {
        self.code == 0
    }
    /// stdout trimmed, when the call succeeded (gen3 `_git`'s contract for reads).
    fn word(&self) -> Option<String> {
        self.ok().then(|| self.out.trim().to_owned()).filter(|s| !s.is_empty())
    }
}

// Per thread, not per process: libtest runs this module's tests in parallel, and a sibling test's
// read() on its own repo must not land in another test's count (a process-wide atomic did, and the
// cache test read 4 calls where its own pass made 2).
#[cfg(test)]
thread_local! {
    static REV_LIST_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// stdout of one local git call in `path` through the shared bounded runner (the whole call —
/// exit and both pipes — inside [`GIT_TIMEOUT`], the group killed past it). `read` takes no
/// optional lock and never writes the index it reads (gen3 `GIT_OPTIONAL_LOCKS=0`).
fn git(path: &Path, args: &[&str], read: bool) -> Ran {
    #[cfg(test)]
    if args.first() == Some(&"rev-list") && args.contains(&"--count") {
        REV_LIST_CALLS.with(|c| c.set(c.get() + 1));
    }
    let mut cmd = Command::new("git");
    cmd.args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-C"])
        .arg(path)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    if read {
        cmd.env("GIT_OPTIONAL_LOCKS", "0");
    }
    let ran = match fleetd_infra::child::bounded(&mut cmd, None, GIT_TIMEOUT) {
        Ok(ran) => ran,
        Err(exc) => {
            return Ran { code: -1, out: String::new(), err: format!("git did not run: {exc}") };
        }
    };
    if !ran.finished() {
        return Ran { code: -1, out: String::new(), err: format!("git {} did not finish in {}s", args.first().copied().unwrap_or(""), GIT_TIMEOUT.as_secs()) };
    }
    Ran { code: ran.code().unwrap_or(-1), out: ran.out_text(), err: ran.err_text() }
}

/// The tree at `path` against its trunk, or `None` when it is no git checkout or names no trunk
/// ref. A tree at most `limit` behind is read no further (the start's cost stays two rev-parses
/// and one count). Local refs only: no fetch.
fn read(path: &Path, limit: i64) -> Option<Tree> {
    if path.as_os_str().is_empty() || !path.is_dir() {
        return None;
    }
    let top = git(path, &["rev-parse", "--show-toplevel"], true).word()?;
    let top = PathBuf::from(top);
    let (base, base_sha) = BASES.iter().find_map(|r| {
        let sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(&top, r)
            .or_else(|| git(&top, &["rev-parse", "--verify", "-q", r], true).word())?;
        Some((r.trim_start_matches("refs/remotes/").to_owned(), sha))
    })?;
    let full = format!("refs/remotes/{base}");
    let head_sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(&top, "HEAD")
        .or_else(|| git(&top, &["rev-parse", "--verify", "-q", "HEAD"], true).word())
        .unwrap_or_default();
    let cache_repo = fleetd_infra::revlist_cache::gitdirs_no_spawn(&top)
        .map(|(_, common)| common)
        .unwrap_or_else(|| top.clone());
    let behind_u64 = fleetd_infra::revlist_cache::count_one_way(&cache_repo, &head_sha, &base_sha, || {
        git(&top, &["rev-list", "--count", &format!("HEAD..{full}")], true)
            .word()
            .and_then(|w| w.parse::<u64>().ok())
            .ok_or(())
    })
    .ok()?;
    let behind = i64::try_from(behind_u64).ok()?;
    if behind <= limit {
        return Some(Tree { top: top.to_string_lossy().into_owned(), base, behind, outside: 0, branch: None, dirty: 0, age: String::new() });
    }
    let outside_u64 = fleetd_infra::revlist_cache::count_one_way(&cache_repo, &base_sha, &head_sha, || {
        git(&top, &["rev-list", "--count", &format!("{full}..HEAD")], true)
            .word()
            .and_then(|w| w.parse::<u64>().ok())
            .ok_or(())
    })
    .ok()?;
    let outside = i64::try_from(outside_u64).ok()?;
    let status = git(&top, &["status", "--porcelain", "--untracked-files=no"], true);
    if !status.ok() {
        return None;
    }
    let dirty = status.out.lines().filter(|l| !l.trim().is_empty()).count();
    let branch = git(&top, &["symbolic-ref", "-q", "--short", "HEAD"], true).word();
    let age = git(&top, &["log", "-1", "--format=%cr", &full], true).word().unwrap_or_default();
    Some(Tree {
        top: top.to_string_lossy().into_owned(),
        base,
        behind,
        outside,
        branch,
        dirty,
        age,
    })
}

/// The setting as an int; the shipped default when the map names none, 0 (off) when it does not
/// read as one (gen3 `limit_of`: `max(0, int(home.setting(LIMIT_KEY) or 0))` over the catalog).
fn limit_of(settings: &Map<String, Value>) -> i64 {
    let Some(v) = settings.get(LIMIT_KEY) else { return LIMIT_DEFAULT };
    let n = match v {
        Value::Number(n) => n.as_i64().unwrap_or(0),
        Value::String(s) => s.trim().parse::<i64>().unwrap_or(0),
        Value::Bool(b) => i64::from(*b),
        _ => 0,
    };
    n.max(0)
}

/// The branch a start of `seat` in `top` may fast-forward: `seats.home_branch_template` with
/// `{seat}` and `{repo}` filled (`{repo}` is the project checkout's basename, read from the
/// checkout's git common dir). `None` when the template reads empty (gen3 `home_branch`).
fn home_branch(settings: &Map<String, Value>, seat: &str, top: &Path) -> Option<String> {
    let template = match settings.get(BRANCH_KEY) {
        None => BRANCH_DEFAULT.to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) => String::new(),
        Some(v) => v.to_string(),
    };
    if template.is_empty() {
        return None;
    }
    let common = git(top, &["rev-parse", "--path-format=absolute", "--git-common-dir"], true).word().unwrap_or_default();
    let common = common.trim_end_matches('/');
    let repo = Path::new(common).parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    Some(template.replace("{seat}", seat).replace("{repo}", &repo))
}

/// `None` when the tree needs nothing (unread, the check off, or at most `limit` behind); else
/// [`Said::Refresh`] for a tree a move cannot cost anything, or [`Said::Warn`] naming what keeps
/// it where it is (gen3 `verdict`).
fn verdict(tree: &Tree, limit: i64, branch_ok: Option<&str>) -> Option<Said> {
    if limit <= 0 || tree.behind <= limit {
        return None;
    }
    let mut why = Vec::new();
    if tree.dirty > 0 {
        why.push(format!("it has {} changed tracked file{}", tree.dirty, if tree.dirty == 1 { "" } else { "s" }));
    }
    if tree.outside > 0 {
        why.push(format!("it holds {} commit{} not on {}", tree.outside, if tree.outside == 1 { "" } else { "s" }, tree.base));
    }
    if let Some(b) = tree.branch.as_deref() {
        if branch_ok != Some(b) {
            why.push(format!("it is on branch {b}, not the seat's own {}", branch_ok.unwrap_or("home branch")));
        }
    }
    Some(if why.is_empty() { Said::Refresh } else { Said::Warn(why.join(" and ")) })
}

/// The one plain line a stale start's first turn carries (gen3 `warning`, byte for byte).
fn warning(tree: &Tree, why: &str) -> String {
    format!(
        "WARNING: your working tree {} ({}) is {} commits behind {} (that ref's tip is from {}; no fetch was made) and was not moved because {}. Code you read here may be old: fetch, then work from a fresh worktree off {} before you port, cite or build on it.",
        tree.top,
        tree.branch.as_deref().unwrap_or("detached HEAD"),
        tree.behind,
        tree.base,
        if tree.age.is_empty() { "UNKNOWN" } else { tree.age.as_str() },
        why,
        tree.base
    )
}

/// (tree, verdict) for a start of `seat` in `path`; `(None, None)` when there is nothing to say
/// (gen3 `judge`).
fn judge(settings: &Map<String, Value>, seat: &str, path: &Path) -> (Option<Tree>, Option<Said>) {
    let limit = limit_of(settings);
    if limit <= 0 {
        return (None, None);
    }
    let Some(tree) = read(path, limit) else { return (None, None) };
    if tree.behind <= limit {
        return (Some(tree), None);
    }
    let said = verdict(&tree, limit, home_branch(settings, seat, Path::new(&tree.top)).as_deref());
    (Some(tree), said)
}

/// `text` with the stale-tree warning after it when the record's tree will start stale; `text`
/// alone otherwise (a tree the start will fast-forward carries no warning: it will not be
/// stale). A pure read: nothing is moved or written here (gen3 `with_warning`). `path` is the
/// record's own `worktree`, exactly where gen3's `start_path` points — a `--cwd` override does
/// not move the warning's read.
pub(crate) fn with_warning(settings: &Map<String, Value>, seat: &str, path: Option<&str>, text: &str) -> String {
    if text.is_empty() {
        return text.to_owned();
    }
    let Some(path) = path.filter(|s| !s.is_empty()) else { return text.to_owned() };
    let (tree, said) = judge(settings, seat, Path::new(path));
    match (tree, said) {
        (Some(tree), Some(Said::Warn(why))) => format!("{text}{JOIN}{}", warning(&tree, &why)),
        _ => text.to_owned(),
    }
}

/// Move the tree to its trunk: a fast-forward of its branch, or a detached HEAD moved to the
/// trunk — both with `--no-overwrite-ignore`, so git refuses rather than overwrite a changed,
/// untracked or ignored file (152243b51c5e). `Err` is git's reason; `Ok` means moved.
fn refresh(tree: &Tree) -> Result<(), String> {
    let base = tree.base.as_str();
    let top = Path::new(&tree.top);
    let ran = if tree.branch.is_some() {
        git(top, &["merge", "--ff-only", "--quiet", "--no-overwrite-ignore", base], false)
    } else {
        git(top, &["checkout", "--quiet", "--detach", "--no-overwrite-ignore", base], false)
    };
    if ran.ok() {
        return Ok(());
    }
    let raw = if ran.err.trim().is_empty() { ran.out.trim() } else { ran.err.trim() };
    let tail: String = raw.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
    Err(if tail.is_empty() { format!("git exited {}", ran.code) } else { tail })
}

/// One counted row under the home's global dir; never fails the caller (a row that cannot be
/// written must not stop a start) — `None` is the answer then (gen3 `record_row`).
fn record_row(global_dir: &Path, seat: &str, tree: &Tree, state: &str, why: &str) -> Option<Value> {
    let dir = global_dir.join(".state");
    fs::create_dir_all(&dir).ok()?;
    let at = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| (d.as_secs_f64() * 1000.0).round() / 1000.0).unwrap_or(0.0);
    let mut bytes = fleetd_infra::json::encode(&json!({
        "at": at,
        "seat": seat,
        "path": tree.top,
        "base": tree.base,
        "behind": tree.behind,
        "branch": tree.branch,
        "state": state,
        "why": why,
    }))
    .ok()?;
    bytes.push(b'\n');
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    let mut fh = fleetd_infra::fs::open_no_follow(&dir.join("seat-tree.jsonl"), &mut options, false).ok()?;
    fh.write_all(&bytes).ok()?;
    fleetd_infra::json::decode::<Value>(&bytes[..bytes.len() - 1]).ok()
}

/// The unread row: a start whose tree read itself failed writes `state: "unread"` and still
/// starts (gen3 `at_start`'s `except` arm).
fn record_unread(global_dir: &Path, seat: &str, path: &Path, why: &str) -> Option<Value> {
    let tree = Tree { top: path.to_string_lossy().into_owned(), base: "UNKNOWN".into(), behind: -1, outside: 0, branch: None, dirty: 0, age: String::new() };
    record_row(global_dir, seat, &tree, "unread", why)
}

/// The effect: called once per real start (never a plan), before the pane host starts the seat
/// in `path`. A tree a move cannot cost anything is fast-forwarded; any stale tree writes its
/// counted row. Returns the row written, or `None` (gen3 `at_start`). A stale tree never stops a
/// start: every failure lands in the row, not in the answer.
pub(crate) fn at_start(settings: &Map<String, Value>, global_dir: &Path, seat: &str, path: &Path) -> Option<Value> {
    let (tree, said) = judge(settings, seat, path);
    let (tree, said) = match (tree, said) {
        (Some(tree), Some(said)) => (tree, said),
        _ => return None,
    };
    match said {
        Said::Refresh => {
            let (state, why) = match refresh(&tree) {
                Ok(()) => ("refreshed", String::new()),
                Err(exc) => ("refresh-failed", exc),
            };
            record_row(global_dir, seat, &tree, state, &why)
        }
        Said::Warn(why) => record_row(global_dir, seat, &tree, "warned", &why),
    }
}

/// `at_start` for a settings read that failed: the unread row, as gen3's `except` arm writes it.
pub(crate) fn at_start_unread(global_dir: &Path, seat: &str, path: &Path, why: &str) -> Option<Value> {
    record_unread(global_dir, seat, path, why)

}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn run_git(repo: &Path, args: &[&str]) {
        let st = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .expect("git runs");
        assert!(st.success(), "git {args:?} failed");
    }

    #[test]
    fn git_calls_disable_repo_fsmonitor_and_hooks() {
        let dir = std::env::temp_dir().join(format!("g5-w2-seattree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        run_git(&repo, &["init", "-q"]);
        run_git(&repo, &["-c", "user.name=test", "-c", "user.email=none", "commit", "--allow-empty", "-q", "-m", "c1"]);
        run_git(&repo, &["-c", "user.name=test", "-c", "user.email=none", "commit", "--allow-empty", "-q", "-m", "c2"]);
        run_git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        run_git(&repo, &["checkout", "-q", "--detach", "HEAD~1"]);

        let fsmon_hit = dir.join("fsmon.hit");
        let hook_hit = dir.join("hook.hit");
        let hook_script = repo.join(".git/hooks/post-checkout");
        std::fs::create_dir_all(hook_script.parent().unwrap()).unwrap();
        std::fs::write(&hook_script, format!("#!/bin/sh\ntouch '{}'\n", hook_hit.display())).unwrap();
        std::fs::set_permissions(&hook_script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let fsmon_cmd = format!("sh -c 'touch \"{}\"'", fsmon_hit.display());
        run_git(&repo, &["config", "core.fsmonitor", &fsmon_cmd]);

        let tree = read(&repo, 0).expect("tree reads");
        let _ = refresh(&tree);

        let fsmon_ran = fsmon_hit.exists();
        let hook_ran = hook_hit.exists();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(!fsmon_ran, "seattree::read must disable core.fsmonitor");
        assert!(!hook_ran, "seattree::refresh must disable repo hooks via core.hooksPath=/dev/null");
    }

    #[test]
    fn seattree_read_caches_rev_list_per_head_base_and_invalidates_on_move() {
        let calls = || REV_LIST_CALLS.with(std::cell::Cell::get);
        let dir = std::env::temp_dir().join(format!(
            "g5-seattree-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        run_git(&repo, &["init", "-q", "-b", "main"]);
        run_git(&repo, &["-c", "user.name=test", "-c", "user.email=none", "commit", "--allow-empty", "-q", "-m", "c1"]);
        run_git(&repo, &["-c", "user.name=test", "-c", "user.email=none", "commit", "--allow-empty", "-q", "-m", "c2"]);
        run_git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        run_git(&repo, &["checkout", "-q", "-b", "lane/x", "HEAD~1"]);

        let before = calls();
        let t1 = read(&repo, 0).expect("first read");
        assert_eq!((t1.behind, t1.outside), (1, 0));
        let after_first = calls();
        assert!(after_first > before, "first read must count rev-list");

        // Second pass on unchanged (HEAD, origin/main): 0 rev-list --count calls.
        let t2 = read(&repo, 0).expect("second read");
        assert_eq!((t2.behind, t2.outside), (1, 0));
        assert_eq!(
            calls(),
            after_first,
            "second pass on unchanged (HEAD, origin/main) must run 0 rev-list --count calls"
        );

        // Moving HEAD invalidates cleanly and recounts both behind and outside.
        run_git(&repo, &["-c", "user.name=test", "-c", "user.email=none", "commit", "--allow-empty", "-q", "-m", "lane-1"]);
        let t3 = read(&repo, 0).expect("third read");
        assert_eq!((t3.behind, t3.outside), (1, 1), "moving HEAD must invalidate and recount");
        assert!(
            calls() > after_first,
            "moving HEAD must trigger fresh rev-list --count"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
