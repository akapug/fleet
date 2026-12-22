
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
const LIMIT_DEFAULT: i64 = 1000;
/// The shipped catalog default of [`BRANCH_KEY`].
const BRANCH_DEFAULT: &str = "seat/{seat}";
/// Seconds one local git read or move may take; a start never waits longer on its tree.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
const JOIN: &str = "\n\n";

/// What a stale tree gets: moved to its trunk, or left with the reason it stays.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Said {
    /// A tree a move cannot cost anything: fast-forward (or detach) to the trunk.
    Refresh,
    /// Any other stale tree: the joined plain reasons it was not moved.
    Warn(String),
}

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
    static ALL_GIT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// stdout of one local git call in `path` through the shared bounded runner (the whole call — exit and both pipes — inside [`GIT_TIMEOUT`], the group killed past it).
fn git(path: &Path, args: &[&str], read: bool) -> Ran {
    #[cfg(test)]
    {
        ALL_GIT_CALLS.with(|c| c.set(c.get() + 1));
        if args.first() == Some(&"rev-list") && args.contains(&"--count") {
            REV_LIST_CALLS.with(|c| c.set(c.get() + 1));
        }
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

/// A seat room's move through the repository that owns it (`fleet seat set <seat> --cwd NEW --move`): `git worktree
/// move` in that repository's main checkout, then `git worktree repair` for every worktree registered below the room,
/// which rides along inside the folder and would otherwise read prunable. Planned whole before anything moves.
#[derive(Debug, Clone)]
pub(crate) struct RoomMove {
    /// The owning repository's main checkout, where git is asked.
    pub main: PathBuf,
    /// The room's folder now.
    pub old: String,
    /// Where it goes: a path that is not there yet.
    pub new: String,
    /// Each live worktree registered below `old`, as its path under the room (`.scratch-r11`).
    pub nested: Vec<String>,
}

/// One `git worktree list --porcelain` read: each entry's path and whether git calls it prunable.
fn worktrees(main: &Path) -> Result<Vec<(String, bool)>, String> {
    let ran = git(main, &["worktree", "list", "--porcelain"], true);
    if !ran.ok() { return Err(format!("git worktree list did not read ({})", ran.err.trim())); }
    Ok(ran.out.split("\n\n").filter_map(|block| {
        let path = block.lines().find_map(|l| l.strip_prefix("worktree "))?;
        Some((path.to_owned(), block.lines().any(|l| l.starts_with("prunable"))))
    }).collect())
}

/// Resolves `path` for comparison against worktrees and pending destinations: canonicalizes each existing
/// ancestor (following symlinks on ancestors, and on the final component only when `follow_leaf` is true)
/// and lexically normalizes `.` and `..` on any tail that does not exist yet.
pub(crate) fn resolve_room_path(path: &str, follow_leaf: bool) -> PathBuf {
    let mut out = PathBuf::new();
    let comps: Vec<std::path::Component<'_>> = Path::new(path).components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        let is_last = idx + 1 == comps.len();
        match comp {
            std::path::Component::RootDir => { out.push("/"); }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if let Ok(canon) = fs::canonicalize(&out) { out = canon; }
                out.pop();
            }
            std::path::Component::Normal(part) => {
                out.push(part);
                if !is_last || follow_leaf {
                    if let Ok(canon) = fs::canonicalize(&out) { out = canon; }
                }
            }
            std::path::Component::Prefix(p) => { out.push(p.as_os_str()); }
        }
    }
    out
}

/// Plans the move of the worktree at `old` to `new`, or says why it cannot be moved, with nothing touched: `old` must be
/// a linked worktree's own top folder (never a symlink, a folder inside a checkout, or a repository's main checkout), and
/// `new` must not be there yet, and lie outside `old`. A `new` that is another repository's checkout is named as such.
pub(crate) fn plan_room_move(old: &str, new: &str) -> Result<RoomMove, String> {
    let at = Path::new(old);
    match fs::symlink_metadata(at) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!("{old} is a symlink, and git moves a worktree's own folder: a plain --cwd binds the folder it points at"));
        }
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(format!("{old} is no folder")),
        Err(e) => return Err(format!("{old} does not read ({e})")),
    }
    let canon = fs::canonicalize(at).map_err(|e| format!("{old} does not resolve ({e})"))?;
    let top = git(at, &["rev-parse", "--show-toplevel"], true).word().ok_or_else(|| format!("{old} is no git checkout"))?;
    if Path::new(&top) != canon {
        return Err(format!("{old} sits inside the checkout {top}, not at its top, and git moves a worktree whole"));
    }
    let dirs = git(at, &["rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir"], true);
    let (git_dir, common) = match dirs.word().as_deref().map(|w| w.lines().map(str::to_owned).collect::<Vec<_>>()).as_deref() {
        Some([d, c]) => (d.clone(), c.clone()),
        _ => return Err(format!("{old}'s git dirs do not read ({})", dirs.err.trim())),
    };
    if git_dir == common {
        return Err(format!("{old} is its repository's main checkout ({common}), which git does not move"));
    }
    let listed = worktrees(at)?;
    let main = listed.first().map(|(p, _)| PathBuf::from(p)).ok_or_else(|| format!("{old}'s repository lists no worktree"))?;
    let below: Vec<String> = [old.trim_end_matches('/').to_owned(), canon.to_string_lossy().into_owned()].into_iter().map(|p| format!("{p}/")).collect();
    let nested: Vec<String> = listed.iter().filter(|(_, prunable)| !prunable)
        .filter_map(|(p, _)| below.iter().find_map(|b| p.strip_prefix(b.as_str())).map(str::to_owned)).collect();
    let resolved_new = resolve_room_path(new, false);
    if below.iter().any(|b| new.starts_with(b.as_str())) || resolved_new.starts_with(&canon) {
        return Err(format!("{new} lies inside {old}, the room it would move"));
    }
    match fs::symlink_metadata(new) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{new} does not read ({e})")),
        Ok(_) => {
            let there = Path::new(new);
            let other = git(there, &["rev-parse", "--path-format=absolute", "--git-common-dir"], true).word();
            let its_top = git(there, &["rev-parse", "--show-toplevel"], true).word();
            if let (Some(other), Some(its_top)) = (other, its_top) {
                if fs::canonicalize(there).is_ok_and(|c| c == Path::new(&its_top)) && other != common {
                    return Err(format!("{new} is already a checkout of another repository ({other}), and {old} belongs to {common}: name a path that is not there"));
                }
            }
            return Err(format!("{new} is already there, and --move makes it: name a path that is not there (a plain --cwd binds a folder that exists)"));
        }
    }
    Ok(RoomMove { main, old: old.trim_end_matches('/').to_owned(), new: new.trim_end_matches('/').to_owned(), nested })
}

/// A gone room made fresh: a detached worktree of the repository that owns NEW's room directory, at its trunk.
#[derive(Debug, Clone)]
pub(crate) struct RoomMake {
    /// The owning repository's main checkout, where git is asked.
    pub main: PathBuf,
    /// Where the room is made: a path that is not there yet, or an empty folder.
    pub new: String,
    /// The trunk ref it is made at (`origin/main`), and that ref's commit.
    pub base: String,
    pub sha: String,
    /// git still lists NEW as a worktree whose folder is gone, so the add needs `--force` past that stale entry.
    pub stale: bool,
}

/// The main checkout `<root>` whose room directory `<root>-wt` holds `path` (the layout `fab work claim` makes,
/// fleetd-tasks work.rs `room_of`: `<root>-wt/<lane>` and a seat's `<root>-wt/seats/<name>`), nearest first.
fn repo_of_room(path: &Path) -> Option<PathBuf> {
    path.ancestors().skip(1).find_map(|dir| {
        let root = dir.file_name()?.to_str()?.strip_suffix("-wt").filter(|r| !r.is_empty())?;
        let main = dir.parent()?.join(root);
        let dirs = git(&main, &["rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir"], true).word()?;
        let mut lines = dirs.lines();
        let top = git(&main, &["rev-parse", "--show-toplevel"], true).word()?;
        (lines.next()? == lines.next()? && fs::canonicalize(&main).is_ok_and(|c| c == Path::new(&top))).then_some(main)
    })
}

/// Plans a fresh room at `new`, or says why none can be made, with nothing touched: NEW lies under a `<root>-wt` room
/// directory whose `<root>` is a repository's main checkout with a trunk ref, and is not there yet (or an empty folder).
pub(crate) fn plan_room_make(new: &str) -> Result<RoomMake, String> {
    let new = new.trim_end_matches('/');
    match fs::symlink_metadata(new) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{new} does not read ({e})")),
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() && fs::read_dir(new).is_ok_and(|mut d| d.next().is_none()) => {}
        Ok(_) => return Err(format!("{new} is already there and not an empty folder, and --move makes the room fresh: name a path that is not there (a plain --cwd binds a folder that exists)")),
    }
    let resolved = resolve_room_path(new, false);
    let main = repo_of_room(&resolved).or_else(|| repo_of_room(Path::new(new))).ok_or_else(|| format!("{new} lies under no <repo>-wt room directory of a repository's main checkout, so no repository owns a room there: name NEW as <repo>-wt/seats/<name>"))?;
    let (base, sha) = BASES.iter().find_map(|r| {
        let sha = git(&main, &["rev-parse", "--verify", "-q", &format!("{r}^{{commit}}")], true).word()?;
        Some((r.trim_start_matches("refs/remotes/").to_owned(), sha))
    }).ok_or_else(|| format!("{} names no origin/main to make the room at", main.display()))?;
    let canon_new = resolved.to_string_lossy().into_owned();
    let stale = worktrees(&main)?.iter().any(|(p, prunable)| *prunable && (p == new || *p == canon_new));
    Ok(RoomMake { main, new: new.to_owned(), base, sha, stale })
}

/// Makes the planned room: its parent folders, then `git worktree add --detach NEW <sha>` in the owning repository,
/// which must then list NEW as a live worktree.
pub(crate) fn make_room(m: &RoomMake) -> Result<(), String> {
    if let Some(parent) = Path::new(&m.new).parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{} could not be made ({e}); nothing was made", parent.display()))?;
    }
    let mut args = vec!["worktree", "add", "--detach", "-q"];
    if m.stale { args.push("--force"); }
    args.extend([m.new.as_str(), m.sha.as_str()]);
    let ran = git(&m.main, &args, false);
    if !ran.ok() { return Err(format!("git worktree add refused ({}); nothing was made", ran.err.trim())); }
    made_or_left(m, worktrees(&m.main))
}

/// After `git worktree add` ran: Ok when the owning repository lists NEW as a live worktree.
fn made_or_left(m: &RoomMake, listed: Result<Vec<(String, bool)>, String>) -> Result<(), String> {
    let canon = fs::canonicalize(&m.new).map(|c| c.to_string_lossy().into_owned()).unwrap_or_default();
    let why = match listed {
        Ok(l) if l.iter().any(|(p, prunable)| !prunable && (*p == m.new || *p == canon)) => return Ok(()),
        Ok(_) => format!("{} lists no live worktree at {}", m.main.display(), m.new),
        Err(e) => e,
    };
    let main = m.main.display();
    Err(format!("git worktree add ran, but {why}, so whatever it left at {new} is unverified and was not removed: read \
`git -C {main} worktree list`, then take it away (`git -C {main} worktree remove {new}`) or bind it before asking again", new = m.new))
}

/// The fresh room taken away again (it holds nothing but the trunk's checkout).
pub(crate) fn unmake_room(m: &RoomMake) -> Result<(), String> {
    let ran = git(&m.main, &["worktree", "remove", "--force", &m.new], false);
    if ran.ok() { Ok(()) } else { Err(format!("git worktree remove refused ({})", ran.err.trim())) }
}

/// `git worktree repair` for each nested worktree now at `at`, then a fresh list that must show every one of them at
/// `at` and not prunable.
fn repair_nested(main: &Path, at: &str, nested: &[String]) -> Result<(), String> {
    if nested.is_empty() { return Ok(()); }
    let paths: Vec<String> = nested.iter().map(|n| format!("{at}/{n}")).collect();
    let mut args = vec!["worktree", "repair"];
    args.extend(paths.iter().map(String::as_str));
    let ran = git(main, &args, false);
    if !ran.ok() { return Err(format!("git worktree repair failed ({})", ran.err.trim())); }
    let listed = worktrees(main)?;
    let registered = |p: &str| {
        let canon = fs::canonicalize(p).ok().map(|c| c.to_string_lossy().into_owned());
        listed.iter().any(|(q, prunable)| !prunable && (q == p || canon.as_deref() == Some(q.as_str())))
    };
    match paths.iter().find(|p| !registered(p)) {
        Some(lost) => Err(format!("the nested worktree {lost} did not register after the repair")),
        None => Ok(()),
    }
}

/// Moves the room and repairs its nested worktrees. A repair that fails moves it back, so the room stands at `old`
/// whenever this answers Err, unless the Err says moving it back failed too.
pub(crate) fn move_room(m: &RoomMove) -> Result<(), String> {
    if let Some(parent) = Path::new(&m.new).parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{} could not be made ({e}); nothing moved", parent.display()))?;
    }
    let ran = git(&m.main, &["worktree", "move", &m.old, &m.new], false);
    if !ran.ok() { return Err(format!("git worktree move refused ({}); nothing moved", ran.err.trim())); }
    repair_nested(&m.main, &m.new, &m.nested).map_err(|why| match move_back(m) {
        Ok(()) => format!("{why}; the room was moved back to {}", m.old),
        Err(back) => format!("{why}; moving it back failed too ({back}), so the room stands at {}", m.new),
    })
}

/// The move undone: the room back at `old` and its nested worktrees repaired there.
pub(crate) fn move_back(m: &RoomMove) -> Result<(), String> {
    let ran = git(&m.main, &["worktree", "move", &m.new, &m.old], false);
    if !ran.ok() { return Err(format!("git worktree move back refused ({})", ran.err.trim())); }
    repair_nested(&m.main, &m.old, &m.nested)
}

/// The tree at `path` against its trunk, or `None` when it is no git checkout or names no trunk
/// ref. A tree at most `limit` behind is read no further (the start's cost stays two rev-parses
/// and one count). Local refs only: no fetch.
fn read(path: &Path, limit: i64) -> Option<Tree> {
    if path.as_os_str().is_empty() || !path.is_dir() {
        return None;
    }
    let top = fleetd_infra::revlist_cache::show_toplevel_no_spawn(path)
        .or_else(|| git(path, &["rev-parse", "--show-toplevel"], true).word().map(PathBuf::from))?;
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
            .ok_or_else(|| "git rev-list failed".to_owned())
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
            .ok_or_else(|| "git rev-list failed".to_owned())
    })
    .ok()?;
    let outside = i64::try_from(outside_u64).ok()?;
    let status = git(&top, &["status", "--porcelain", "--untracked-files=no"], true);
    if !status.ok() {
        return None;
    }
    let dirty = status.out.lines().filter(|l| !l.trim().is_empty()).count();
    let branch = match fleetd_infra::revlist_cache::symbolic_ref_head_no_spawn(&top) {
        Some(b) => b,
        None => git(&top, &["symbolic-ref", "-q", "--short", "HEAD"], true).word(),
    };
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

/// The branch a start of `seat` in `top` may fast-forward: `seats.home_branch_template` with `{seat}` and `{repo}` filled (`{repo}` is the project checkout's basename, read from the checkout's git common dir).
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

/// `text` with the stale-tree warning after it when the record's tree will start stale; `text` alone otherwise (a tree the start will fast-forward carries no warning: it will not be stale).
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

fn record_unread(global_dir: &Path, seat: &str, path: &Path, why: &str) -> Option<Value> {
    let tree = Tree { top: path.to_string_lossy().into_owned(), base: "UNKNOWN".into(), behind: -1, outside: 0, branch: None, dirty: 0, age: String::new() };
    record_row(global_dir, seat, &tree, "unread", why)
}

/// The effect: called once per real start (never a plan), before the pane host starts the seat in `path`.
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

    #[test]
    fn part13q_seattree_warm_read_within_limit_spawns_zero_git() {
        let dir = std::env::temp_dir().join(format!(
            "fleet-seattree-p13q-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        let run_git = |args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(&repo).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["-c", "user.name=test", "-c", "user.email=none", "commit", "--allow-empty", "-q", "-m", "c1"]);
        run_git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);

        let g0 = ALL_GIT_CALLS.with(std::cell::Cell::get);
        let t1 = read(&repo, 20).expect("read");
        let g1 = ALL_GIT_CALLS.with(std::cell::Cell::get);
        let t2 = read(&repo, 20).expect("warm read");
        let g2 = ALL_GIT_CALLS.with(std::cell::Cell::get);
        assert_eq!(t1.behind, 0);
        assert_eq!(t2.behind, 0);
        assert_eq!(g1 - g0, 0, "HEAD == origin/main must need 0 git spawns (no rev-parse --show-toplevel)");
        assert_eq!(g2 - g1, 0, "warm read within limit must spawn 0 git processes");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod room_make_tests {
    use super::*;

    /// A fresh room whose `git worktree add` ran, with a file in it standing for what the add left there.
    fn left(tag: &str) -> RoomMake {
        let root = std::env::temp_dir().join(format!("seattree-left-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let new = root.join("repo-wt/seats/s1");
        fs::create_dir_all(&new).unwrap();
        fs::write(new.join("left"), b"x").unwrap();
        RoomMake { main: root.join("repo"), new: new.to_string_lossy().into_owned(), base: "origin/main".into(), sha: "0".repeat(40), stale: false }
    }

    #[test]
    fn a_list_that_fails_after_add_names_the_leftover_and_removes_nothing() {
        let m = left("list-fails");
        let err = made_or_left(&m, Err("git worktree list did not read (boom)".into())).unwrap_err();
        assert!(err.contains("boom") && err.contains(&m.new) && err.contains("not removed") && err.contains("worktree remove"), "{err}");
        assert!(Path::new(&m.new).join("left").is_file(), "nothing at NEW was removed");
        let err = made_or_left(&m, Ok(vec![(m.new.clone(), true)])).unwrap_err();
        assert!(err.contains("lists no live worktree") && err.contains(&m.new) && err.contains("not removed"), "{err}");
        assert!(Path::new(&m.new).join("left").is_file(), "nothing at NEW was removed");
        assert_eq!(made_or_left(&m, Ok(vec![(m.new.clone(), false)])), Ok(()));
        let _ = fs::remove_dir_all(Path::new(&m.new).ancestors().nth(3).unwrap());
    }
}
