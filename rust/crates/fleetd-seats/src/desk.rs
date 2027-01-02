//! 1. fetch the trunk; a home within "seats.launch_stale_behind_max" of it needs nothing at a start;
//! 2. leave the home alone, with the reason, when a merge, rebase or cherry-pick is under way, a submodule changed, the
//!    index is held, or another process or seat works in it;
//! 3. save the whole home on a named branch without moving the branch it stands on: what was staged as one commit, then
//!    the working tree as the next, so both are read back apart. Both are ordinary "git commit"s, in a scratch worktree
//!    with no files, so the repository's own commit hooks judge them and never touch the home;
//! 4. compare every changed file with that branch byte for byte, and push it through the repository's own push hook, but
//!    only when it holds no untracked file: a seat's scratch notes stay on the local branch, and the line says so;
//! 5. only then set the home on the trunk, detached (a land step pushes to the main branch, which git refuses while a
//!    folder has it checked out).
//!
//! A repository's main checkout (its ".git" is the repository's own folder) is a shared folder that lives on its trunk
//! branch, as the home rule of rules/shared_checkout.ts holds it: it is never saved, detached or taken off a branch. Clean
//! and on the trunk's branch it is fast-forwarded; in any other state it stays, with the reason.
//!
//! A step that fails or cannot be read leaves the home as it was, and the caller goes on with the reason. Nothing here
//! forces, resets or cleans: ignored files are neither saved nor removed, and one the trunk would overwrite stops the
//! move. A snapshot the commit hooks refuse (a private name in a note) is not kept even locally: the push hook does not
//! run that scan, so a later push would publish it unseen.

use crate::seattree;
use serde_json::{json, Map, Value};
use fleetd_infra::trunk;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

/// "PROJECT=N" words over [seattree::LIMIT_KEY]; "PROJECT=0" leaves that project's homes alone.
const PROJECT_LIMITS_KEY: &str = "seats.desk_refresh_projects";
/// Seconds the fetch, save and push of one home's refresh may take together before leaving it as it was.
const BUDGET_DEFAULT: f64 = 120.0;
/// Maximum megabytes of changed files one home's snapshot may hold before refusing.
const MAX_MB_DEFAULT: f64 = 256.0;
/// Branch name template for a home snapshot (`{seat}` and `{stamp}` expanded).
const BRANCH_DEFAULT: &str = "desk/{seat}/{stamp}";
/// The move itself is never cut short to answer sooner: a checkout killed half way leaves a mixed tree.
const MOVE_LIMIT: Duration = Duration::from_secs(600);
/// How often a second refresh of one home asks whether the first is done.
const LOCK_POLL: Duration = Duration::from_millis(100);
/// How long a stopped seat's own last children get to end before they count as work in its home.
const SETTLE: Duration = Duration::from_secs(5);
/// How long putting a home back waits for another git that holds its index.
const LOCK_WAIT: Duration = Duration::from_secs(60);
const LOCKED: &str = "its index could not be locked";
/// How [worker]'s reason starts.
const BUSY: &str = "another process works in it";
/// How old a half merge, cherry-pick or revert (youngest of `<STATE>_HEAD`, `index`, and `MERGE_MSG` if present) must be before Start/Asked saves it.
const HALF_OLD_AGE: Duration = Duration::from_secs(86_400);
const STALE_AGE_MAX: Duration = Duration::from_secs(18 * 3600);
/// Cap on first-parent commits scanned when checking the oldest missing trunk commit's age.
const STALE_AGE_SCAN_MAX: &str = "1000";
/// How old an `index.lock` must be before the daily telling reports it as held; younger locks belong to an active git command.
const INDEX_LOCK_STALE: Duration = Duration::from_secs(300);
/// Git state files belonging to a single-step merge, cherry-pick or revert.
const HALF_STATE_FILES: [&str; 7] = ["MERGE_HEAD", "MERGE_MODE", "MERGE_MSG", "MERGE_RR", "AUTO_MERGE", "CHERRY_PICK_HEAD", "REVERT_HEAD"];
/// Plain read-only programs of the seat itself that do not stop the move of a clean home (unless holding a writable fd in it).
const READERS: [&str; 11] = ["grep", "egrep", "fgrep", "rg", "cat", "head", "tail", "less", "ls", "wc", "jq"];
/// A harness starts its tool servers beside itself, in its own session, within this many clock ticks (a minute); what
/// starts later there is a turn's work.
const SERVERS_TICKS: u64 = 60 * 100;
pub(crate) const SHELLS: [&str; 6] = ["sh", "bash", "dash", "zsh", "fish", "ksh"];
/// Git, builds and editors: they work on the folder they stand in, whatever their words say.
const WORKERS: [&str; 32] = ["git", "cargo", "rustc", "rustfmt", "rust-analyzer", "make", "ninja", "cmake", "cc", "cc1", "gcc", "g++", "clang", "ld", "go", "gopls", "pnpm", "yarn", "bun",
    "tsc", "gradle", "mvn", "java", "pytest", "vi", "vim", "nvim", "nano", "emacs", "hx", "code", "patch"];
const INTERPRETERS: [&str; 6] = ["python", "node", "deno", "perl", "ruby", "php"];

/// Who asks, which decides how far behind is too far and what a changed home gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum When {
    /// The seat is about to start: past the limit its home is saved and moved.
    Start,
    /// The seat asks for its own home at a quiet moment: saved and moved however little it is behind.
    Asked,
    /// A release went live under a running seat: a clean home moves, any other waits for its seat.
    Release,
}

/// The harness processes of the seat.
#[derive(Default)]
pub(crate) struct Harness {
    /// The running seat's own, which stands in its home and is no work there; none for a seat that starts.
    pub mains: Vec<i32>,
    /// Any other, which is a helper at work.
    pub helpers: Vec<i32>,
}

pub(crate) struct Ask<'a> {
    pub settings: &'a Map<String, Value>,
    pub global_dir: &'a Path,
    pub seat: &'a str,
    pub same_seat: &'a dyn Fn(&str) -> bool,
    pub record: &'a Map<String, Value>,
    /// The folder the seat runs in.
    pub path: &'a Path,
    pub proc_root: &'a Path,
    /// The other seat that lives in this home now, if any ("Err" when that does not read).
    pub shared: &'a dyn Fn(&Path) -> Result<Option<String>, String>,
    pub harness: &'a dyn Fn() -> Harness,
    /// Whether the seat's turn is still over, asked after the fetch and before the first write; a seat that starts has none.
    pub turn_over: &'a dyn Fn() -> bool,
    pub when: When,
    /// Say what would be done; fetch, save and move nothing.
    pub dry: bool,
    pub until: Instant,
}

/// Where the home's changes were saved.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Saved {
    pub branch: String,
    pub sha: String,
    pub pushed: bool,
    pub push_refused: Option<String>,
    /// Why a snapshot was intentionally kept local without pushing (untracked files or a merge message).
    local_note: Option<&'static str>,
    files: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    /// Nothing to do, and nothing to say.
    Current,
    /// The home stands on the trunk now.
    Refreshed,
    /// The home is as it was; the line says why.
    Kept,
    /// A running seat's changed home, which waits for that seat's own "fleet seat refresh".
    Waits,
    /// A running seat's home that a process holds now: looked at again. The line is empty within the limit.
    Held,
    /// The seat's next turn opened while its trunk was fetched. No line.
    Open,
}

#[derive(Debug, Clone)]
pub(crate) struct Said {
    pub state: State,
    pub line: String,
    /// The commit the home and the trunk share, which names one stretch of staleness; empty when that did not read.
    pub since: String,
    /// The trunk could not be fetched, which is said once a release.
    pub unfetched: bool,
    /// The row of this act; [State::Held] alone leaves it to its caller, who looks many times.
    pub row: Value,
}

impl Said {
    fn current(line: &str) -> Said { Said { state: State::Current, line: line.to_owned(), since: String::new(), unfetched: false, row: Value::Null } }
}

/// What a git call's error says when its time ran out and it was stopped, and not when git itself refused.
const KILLED: &str = "did not finish in";

/// How one git call runs. "door" keeps the repository's own hooks; every other call runs none.
#[derive(Default)]
struct How<'a> { index: Option<&'a Path>, stdin: Option<&'a [u8]>, door: bool, env: Vec<(&'a str, String)>, limit: Option<Duration> }

#[cfg(test)]
thread_local! {
    static DESK_GIT_EXECS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct Git { until: Instant }

impl Git {
    fn run(&self, dir: &Path, args: &[&OsStr], how: How<'_>) -> Result<(Vec<u8>, String), String> {
        #[cfg(test)]
        DESK_GIT_EXECS.with(|c| c.set(c.get() + 1));
        let word = args.iter().find(|a| !a.as_bytes().starts_with(b"-") && !a.as_bytes().contains(&b'=')).map_or_else(String::new, |a| a.to_string_lossy().into_owned());
        let left = how.limit.unwrap_or_else(|| self.until.saturating_duration_since(Instant::now()));
        if left.is_zero() { return Err(format!("the time budget ({BUDGET_DEFAULT:.0}s) ran out before git {word}")); }
        let mut cmd = Command::new("git");
        cmd.args(["-c", "core.fsmonitor=false", "-c", "submodule.recurse=false"]);
        if !how.door { cmd.args(["-c", "core.hooksPath=/dev/null"]); }
        cmd.arg("-C").arg(dir).args(args).env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0").env("LC_ALL", "C");
        for name in trunk::GIT_ENV { cmd.env_remove(name); }
        for (name, value) in &how.env { cmd.env(name, value); }
        if let Some(index) = how.index { cmd.env("GIT_INDEX_FILE", index); }
        let ran = fleetd_infra::child::bounded(&mut cmd, how.stdin, left).map_err(|e| format!("git {word} did not run: {e}"))?;
        let err = ran.err_text();
        if !ran.finished() { return Err(format!("git {word} {KILLED} {}s", left.as_secs())); }
        if !ran.ok() { return Err(format!("git {word} refused ({})", tail(if err.trim().is_empty() { "no reason given" } else { &err }))); }
        Ok((ran.out, err))
    }
    fn raw(&self, dir: &Path, args: &[&str], how: How<'_>) -> Result<Vec<u8>, String> {
        self.run(dir, &args.iter().map(OsStr::new).collect::<Vec<_>>(), how).map(|(out, _)| out)
    }
    fn word(&self, dir: &Path, args: &[&str]) -> Result<String, String> {
        self.raw(dir, args, How::default()).map(|out| String::from_utf8_lossy(&out).trim().to_owned())
    }
}

/// What a refusal said, on one line: a hook's own "REFUSED:" lines when it wrote any (they name the file and never the
/// word), else the end of the text.
fn tail(text: &str) -> String {
    let refused: Vec<&str> = text.lines().map(str::trim).filter(|l| l.contains("REFUSED:")).take(3).collect();
    let line = if refused.is_empty() { text.split_whitespace().collect::<Vec<_>>().join(" ") } else { refused.join("; ") };
    let skip = line.chars().count().saturating_sub(400);
    line.chars().skip(if refused.is_empty() { skip } else { 0 }).take(600).collect()
}

fn os(path: &[u8]) -> &Path { Path::new(OsStr::from_bytes(path)) }

/// The one line a home that waits for its own seat's refresh carries: how far it stands behind, what holds it back, and the command that saves it on a branch and puts it on fresh main.
pub(crate) fn waits_line(top: &Path, age: &str, short: &str, why: &str, more: &str) -> String {
    format!("Your home {} is {age} behind {short} and was not moved under you: {why}.{more} At your next quiet moment run: fleet seat refresh (it saves everything on a branch, then puts your home on fresh main).", top.display())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HoldNotice {
    pub line: String,
    pub summary: String,
}

/// One home past the limit, read by the seat waker: what it holds, and how far it stands behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Waiting {
    /// Every changed, deleted or untracked path that is not ignored: what a refresh would save.
    pub files: usize,
    /// Commits on the trunk the home does not hold; -1 when that did not read.
    pub behind: i64,
    /// The trunk it stands behind (`origin/main`).
    pub short: String,
    /// The home's repository root.
    pub top: PathBuf,
    /// A half merge, rebase, bisect, unmerged file or held index holding the home back.
    pub hold: Option<HoldNotice>,
    /// Why a clean home waits for its own seat's refresh (named branch or commits not on main).
    pub why: Option<String>,
}

/// Whether `top` stands past the staleness limit: unknown (`behind < 0`), more than `limit` commits behind,
/// or `behind > 0` with the oldest missing first-parent commit in `HEAD..<target>` at least [`STALE_AGE_MAX`] old.
/// Spawns zero git commands when `behind == 0`, `behind < 0`, or `behind > limit`.
fn past_limit(git: &Git, top: &Path, target: &str, behind: i64, limit: i64) -> bool {
    if behind < 0 || behind > limit { return true; }
    if behind == 0 { return false; }
    let Ok(out) = git.word(top, &["rev-list", "--first-parent", "-n", STALE_AGE_SCAN_MAX, "--format=%ct", &format!("HEAD..{target}")]) else {
        return false;
    };
    let Some(oldest) = out.lines().rev().find_map(|l| l.trim().parse::<u64>().ok()) else { return false };
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    now.saturating_sub(oldest) >= STALE_AGE_MAX.as_secs()
}

pub(crate) fn waiting(settings: &Map<String, Value>, seat: &str, record: &Map<String, Value>, path: &Path, until: Instant) -> Result<Option<Waiting>, String> {
    let limit = limit(settings, record);
    if limit == 0 { return Ok(None); }
    let git = Git { until };
    let top = match fleetd_infra::revlist_cache::show_toplevel_no_spawn(path) {
        Some(t) => t,
        None => match git.word(path, &["rev-parse", "--show-toplevel"]) {
            Ok(t) => PathBuf::from(t),
            Err(_) => return Ok(None),
        },
    };
    let Ok(Some(known)) = trunk::start_from(&top, None) else { return Ok(None) };
    // Local refs, as [`seattree::behind`] reads them: a trunk that cannot be fetched is no measure, and this read never fetches.
    let behind = seattree::behind(&top).unwrap_or(-1);
    if !past_limit(&git, &top, &known.sha, behind, limit) { return Ok(None); }
    let dirs_no_spawn = fleetd_infra::revlist_cache::gitdirs_no_spawn(&top);
    let git_dir = match &dirs_no_spawn {
        Some((gd, _)) => gd.clone(),
        None => PathBuf::from(git.word(&top, &["rev-parse", "--absolute-git-dir"])?),
    };
    if let Some(hold) = inspect_hold(&git, &top, &git_dir, settings, behind, true)? {
        let notice = match hold {
            Hold::Always(info) if info.transient_lock => return Ok(None),
            Hold::Always(info) => HoldNotice { line: info.notice, summary: info.summary },
            Hold::Half(h) => {
                let common_dir = match &dirs_no_spawn {
                    Some((_, common)) => common.to_string_lossy().into_owned(),
                    None => git.word(&top, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?,
                };
                let branch = fleetd_infra::revlist_cache::symbolic_ref_head_no_spawn(&top)
                    .unwrap_or_else(|| git.word(&top, &["symbolic-ref", "-q", "--short", "HEAD"]).ok());
                let main_co = is_main_checkout(&git_dir, &common_dir, branch.as_deref(), known.branch());
                HoldNotice { line: h.notice(settings, behind, true, main_co), summary: format!("half {} keeps it behind", h.kind.noun()) }
            }
        };
        return Ok(Some(Waiting { files: 0, behind, short: known.short().to_owned(), top, hold: Some(notice), why: None }));
    }
    let found = changes(&git, &top)?;
    if !found.paths.is_empty() {
        return Ok(Some(Waiting { files: found.paths.len(), behind, short: known.short().to_owned(), top, hold: None, why: None }));
    }
    let common_dir = match &dirs_no_spawn {
        Some((_, common)) => common.to_string_lossy().into_owned(),
        None => git.word(&top, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?,
    };
    let branch = fleetd_infra::revlist_cache::symbolic_ref_head_no_spawn(&top)
        .unwrap_or_else(|| git.word(&top, &["symbolic-ref", "-q", "--short", "HEAD"]).ok());
    let main_co = is_main_checkout(&git_dir, &common_dir, branch.as_deref(), known.branch());
    let head = match fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(&top, "HEAD^{commit}") {
        Some(sha) => sha,
        None => git.word(&top, &["rev-parse", "--verify", "HEAD^{commit}"])?,
    };
    let outside: usize = if head == known.sha {
        0
    } else {
        let count_u64 = fleetd_infra::revlist_cache::count_one_way(&top, &known.sha, &head, || {
            git.word(&top, &["rev-list", "--count", &format!("{}..HEAD", known.sha)])?
                .parse::<u64>()
                .map_err(|_| "its own commits did not count".to_owned())
        })?;
        usize::try_from(count_u64).map_err(|_| "its own commits did not count")?
    };
    let why = if main_co {
        if branch.as_deref() != Some(known.branch()) {
            Some(branch.as_ref().map_or_else(|| "it stands on a detached HEAD".to_owned(), |b| format!("it stands on branch {b}")))
        } else if outside > 0 {
            Some(format!("it holds {} not on main", plural(outside, "commit")))
        } else {
            None
        }
    } else if outside > 0 {
        Some(format!("{} not on main", plural(outside, "commit")))
    } else if branch.is_some() && branch != seattree::home_branch(settings, seat, &top) {
        Some(format!("it stands on branch {}", branch.as_deref().unwrap_or_default()))
    } else {
        None
    };
    Ok(Some(Waiting { files: 0, behind, short: known.short().to_owned(), top, hold: None, why }))
}

/// The most commits behind the trunk a start of this record's home may be; 0 is off.
fn limit(settings: &Map<String, Value>, record: &Map<String, Value>) -> i64 {
    let project = record.get("project").and_then(Value::as_str).unwrap_or("");
    settings.get(PROJECT_LIMITS_KEY).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
        .filter_map(|w| w.split_once('=')).filter(|(p, _)| !project.is_empty() && p.trim() == project)
        .find_map(|(_, n)| n.trim().parse::<i64>().ok()).unwrap_or_else(|| seattree::limit_of(settings)).max(0)
}

pub(crate) fn budget(_settings: &Map<String, Value>) -> Duration {
    fleetd_infra::time::safe_duration_secs(BUDGET_DEFAULT)
}

/// Everything that differs from HEAD in a home, from one status read.
#[derive(Debug, PartialEq, Default)]
struct Changes {
    /// Every changed, deleted or untracked path that is not ignored.
    paths: Vec<Vec<u8>>,
    /// Other repositories standing untracked inside the home: they keep their own history, and are neither saved nor moved.
    nested: usize,
    /// Of the paths, the ones git does not track.
    untracked: Vec<Vec<u8>>,
}

fn changes(git: &Git, top: &Path) -> Result<Changes, String> {
    let args = ["status", "--porcelain=v2", "-z", "--untracked-files=all", "--ignore-submodules=none", "--no-renames"].map(OsStr::new);
    let (out, err) = git.run(top, &args, How::default())?;
    if !err.trim().is_empty() { return Err(format!("its state did not read whole ({})", tail(&err))); }
    let mut found = Changes::default();
    for row in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let path = match row[0] {
            b'?' => row.get(2..),
            b'u' => return Err("it holds an unfinished merge (unmerged files)".to_owned()),
            b'1' => {
                if row.get(5) == Some(&b'S') { return Err("a submodule in it changed".to_owned()); }
                row.splitn(9, |b| *b == b' ').nth(8)
            }
            _ => None,
        }.ok_or("its state read as no row fleet knows")?;
        if path.ends_with(b"/") { found.nested += 1; continue; }
        if row[0] == b'?' { found.untracked.push(path.to_vec()); }
        found.paths.push(path.to_vec());
    }
    Ok(found)
}

/// An untracked file of the home that the trunk tracks too: saved or not, main's file would stand where the seat's was.
fn taken(git: &Git, top: &Path, target: &str, untracked: &[Vec<u8>]) -> Result<(), String> {
    if untracked.is_empty() { return Ok(()); }
    let listed = git.raw(top, &["ls-tree", "-r", "-z", "--name-only", "--full-tree", target], How::default())?;
    let main: BTreeSet<&[u8]> = listed.split(|b| *b == 0).collect();
    let clash = untracked.iter().find(|p| {
        let below = [p.as_slice(), b"/"].concat();
        main.contains(p.as_slice()) || main.range(below.as_slice()..).next().is_some_and(|m| m.starts_with(&below))
            || (0..p.len()).filter(|i| p[*i] == b'/').any(|i| main.contains(&p[..i]))
    });
    clash.map_or(Ok(()), |p| Err(format!("main would overwrite its untracked file {}: rename that file first", String::from_utf8_lossy(p))))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HalfKind { Merge, CherryPick, Revert }

impl HalfKind {
    fn noun(self) -> &'static str { match self { Self::Merge => "merge", Self::CherryPick => "cherry-pick", Self::Revert => "revert" } }
    fn article_noun(self) -> &'static str { match self { Self::Merge => "a merge", Self::CherryPick => "a cherry-pick", Self::Revert => "a revert" } }
    fn file(self) -> &'static str { match self { Self::Merge => "MERGE_HEAD", Self::CherryPick => "CHERRY_PICK_HEAD", Self::Revert => "REVERT_HEAD" } }
}

struct HalfState {
    kind: HalfKind,
    started: Option<SystemTime>,
    old: bool,
    raw: Vec<u8>,
    oids: Vec<String>,
    merge_msg: Option<String>,
    aux_files: Vec<(String, Vec<u8>, Option<SystemTime>)>,
}

struct HoldInfo { why: String, notice: String, summary: String, transient_lock: bool }

enum Hold { Always(HoldInfo), Half(HalfState) }

/// Whether the youngest (most recent) of `<STATE>_HEAD`, `index`, and `MERGE_MSG` (if present) is at least 24h old;
/// any unreadable or future date counts as young.
fn half_is_old(state_mtime: Option<SystemTime>, index_mtime: Option<SystemTime>, msg_mtime: Option<Option<SystemTime>>, now: SystemTime) -> bool {
    let (Some(s), Some(i)) = (state_mtime, index_mtime) else { return false };
    let mut youngest = s.max(i);
    if let Some(opt_m) = msg_mtime {
        let Some(m) = opt_m else { return false };
        youngest = youngest.max(m);
    }
    now.duration_since(youngest).is_ok_and(|age| age >= HALF_OLD_AGE)
}

fn of_date(settings: &Map<String, Value>, mtime: Option<SystemTime>) -> String {
    let Some(secs) = mtime.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64) else {
        return String::new();
    };
    let (_, month, day) = fleetd_infra::stepins::owner_zone(settings.get("clock.zone").and_then(Value::as_str)).1.date_at(secs);
    format!(" of {month:02}-{day:02}")
}

fn behind_words(behind: i64, fetched: bool) -> String {
    if behind < 0 { "an unknown number of commits".to_owned() }
    else { format!("{}{}", if fetched { "" } else { "at least " }, plural(usize::try_from(behind).unwrap_or(0), "commit")) }
}

impl HalfState {
    fn has_merge_msg(&self) -> bool { self.merge_msg.as_deref().is_some_and(|m| !m.trim().is_empty()) }
    fn aux_bytes(&self) -> Vec<(&str, &[u8])> { self.aux_files.iter().map(|(n, b, _)| (n.as_str(), b.as_slice())).collect() }
    fn notice(&self, settings: &Map<String, Value>, behind: i64, fetched: bool, main_checkout: bool) -> String {
        let date = of_date(settings, self.started);
        let age = behind_words(behind, fetched);
        let noun = self.kind.noun();
        if self.old && !main_checkout {
            format!("your half {noun}{date} keeps you {age} behind: fleet seat refresh saves it on a lane and moves you")
        } else {
            format!("your half {noun}{date} keeps you {age} behind: finish or abort it, then run fleet seat refresh")
        }
    }
}

fn is_main_checkout(git_dir: &Path, common_dir: &str, branch: Option<&str>, trunk_branch: &str) -> bool {
    common_dir == git_dir.to_string_lossy()
        && (branch == Some(trunk_branch) || match fs::read_dir(git_dir.join("worktrees")) { Ok(mut all) => all.next().is_some(), Err(e) => e.kind() != std::io::ErrorKind::NotFound })
}

/// Why nobody may touch this home now, or an old/young single-step merge/cherry-pick/revert with no unmerged files.
fn inspect_hold(git: &Git, top: &Path, git_dir: &Path, settings: &Map<String, Value>, behind: i64, fetched: bool) -> Result<Option<Hold>, String> {
    let age = behind_words(behind, fetched);
    for (name, what, label, action) in [
        ("rebase-merge", "a rebase", "half rebase", "finish or abort it, then run fleet seat refresh"),
        ("rebase-apply", "a rebase", "half rebase", "finish or abort it, then run fleet seat refresh"),
        ("sequencer", "a cherry-pick or revert", "half cherry-pick or revert", "finish or abort it, then run fleet seat refresh"),
        ("BISECT_LOG", "a bisect", "bisect", "run git bisect reset, then fleet seat refresh"),
    ] {
        if let Ok(meta) = fs::symlink_metadata(git_dir.join(name)) {
            let date = of_date(settings, meta.modified().ok());
            return Ok(Some(Hold::Always(HoldInfo {
                why: format!("{what} is under way in it"),
                notice: format!("your {label}{date} keeps you {age} behind: {action}"),
                summary: format!("{label} keeps it behind"),
                transient_lock: false,
            })));
        }
    }
    let lock = git_dir.join("index.lock");
    if let Ok(meta) = fs::symlink_metadata(&lock) {
        let mtime = meta.modified().ok();
        let lock_age = mtime.and_then(|t| SystemTime::now().duration_since(t).ok());
        let mins = lock_age.map_or(0, |d| d.as_secs() / 60);
        let transient_lock = !lock_age.is_some_and(|d| d >= INDEX_LOCK_STALE);
        let date = of_date(settings, mtime);
        return Ok(Some(Hold::Always(HoldInfo {
            why: format!("another git command holds its index ({}, {mins} min old)", lock.display()),
            notice: format!("your held index ({}){date} keeps you {age} behind: clear it once no git runs, then run fleet seat refresh", lock.display()),
            summary: "held index keeps it behind".to_owned(),
            transient_lock,
        })));
    }
    let present: Vec<HalfKind> = [HalfKind::Merge, HalfKind::CherryPick, HalfKind::Revert]
        .into_iter().filter(|k| fs::symlink_metadata(git_dir.join(k.file())).is_ok()).collect();
    if !git.raw(top, &["ls-files", "-u", "-z"], How::default())?.is_empty() {
        let (why, label, date) = match present.first().copied() {
            Some(k) => {
                let date = of_date(settings, fs::symlink_metadata(git_dir.join(k.file())).ok().and_then(|m| m.modified().ok()));
                (format!("{} is under way in it (unmerged files)", k.article_noun()), format!("half {} (with unmerged files)", k.noun()), date)
            }
            None => ("it holds an unfinished merge (unmerged files)".to_owned(), "unfinished merge (with unmerged files)".to_owned(), String::new()),
        };
        return Ok(Some(Hold::Always(HoldInfo {
            why,
            notice: format!("your {label}{date} keeps you {age} behind: resolve or abort it, then run fleet seat refresh"),
            summary: format!("{label} keeps it behind"),
            transient_lock: false,
        })));
    }
    let flags = git.raw(top, &["ls-files", "-v", "-z"], How::default())?;
    let hidden = flags.split(|b| *b == 0).filter(|r| r.first().is_some_and(|f| f.is_ascii_lowercase() || *f == b'S')).count();
    if hidden > 0 {
        let why = format!("git was told to skip {hidden} of its files (assume-unchanged or a sparse checkout), so their changes cannot be read");
        return Ok(Some(Hold::Always(HoldInfo { why: why.clone(), notice: waits_line(top, &age, "origin/main", &why, ""), summary: format!("{hidden} skipped files keep it behind"), transient_lock: false })));
    }
    if present.is_empty() { return Ok(None); }
    if present.len() > 1 {
        let why = "multiple git operations are under way in it".to_owned();
        return Ok(Some(Hold::Always(HoldInfo {
            why,
            notice: format!("multiple git operations keep you {age} behind: finish or abort them, then run fleet seat refresh"),
            summary: "multiple git operations keep it behind".to_owned(),
            transient_lock: false,
        })));
    }
    let kind = present[0];
    let state_path = git_dir.join(kind.file());
    let fail_closed = |why: String, mtime: Option<SystemTime>| {
        let date = of_date(settings, mtime);
        Hold::Always(HoldInfo {
            why,
            notice: format!("your half {}{date} keeps you {age} behind: finish or abort it, then run fleet seat refresh", kind.noun()),
            summary: format!("half {} keeps it behind", kind.noun()),
            transient_lock: false,
        })
    };
    let Ok(meta) = fs::symlink_metadata(&state_path) else {
        return Ok(Some(fail_closed(format!("{} is under way in it", kind.article_noun()), None)));
    };
    let started = meta.modified().ok();
    if !meta.is_file() { return Ok(Some(fail_closed(format!("{} is under way in it", kind.article_noun()), started))); }
    let Ok(raw) = fleetd_infra::fs::read_regular(&state_path) else {
        return Ok(Some(fail_closed(format!("{} is under way in it", kind.article_noun()), started)));
    };
    let Ok(text) = std::str::from_utf8(&raw) else {
        return Ok(Some(fail_closed(format!("{} is under way in it", kind.article_noun()), started)));
    };
    let mut oids = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Ok(resolved) = git.word(top, &["rev-parse", "--verify", &format!("{line}^{{commit}}")]) else {
            return Ok(Some(fail_closed(format!("{} is under way in it", kind.article_noun()), started)));
        };
        oids.push(resolved);
    }
    if oids.is_empty() || (kind != HalfKind::Merge && oids.len() != 1) {
        return Ok(Some(fail_closed(format!("{} is under way in it", kind.article_noun()), started)));
    }
    let mut aux_files = Vec::new();
    for name in HALF_STATE_FILES {
        let p = git_dir.join(name);
        match fs::symlink_metadata(&p) {
            Ok(m) if m.is_file() => {
                let Ok(bytes) = fleetd_infra::fs::read_regular(&p) else {
                    return Ok(Some(fail_closed(format!("{} is under way in it", kind.article_noun()), started)));
                };
                aux_files.push((name.to_owned(), bytes, m.modified().ok()));
            }
            Ok(_) => return Ok(Some(fail_closed(format!("{} is under way in it", kind.article_noun()), started))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Ok(Some(fail_closed(format!("{} is under way in it", kind.article_noun()), started))),
        }
    }
    let msg_entry = aux_files.iter().find(|(n, _, _)| n == "MERGE_MSG");
    let msg_mtime = msg_entry.map(|(_, _, t)| *t);
    let merge_msg = msg_entry.map(|(_, bytes, _)| String::from_utf8_lossy(bytes).into_owned());
    let index_mtime = fs::symlink_metadata(git_dir.join("index")).ok().filter(|m| m.is_file()).and_then(|m| m.modified().ok());
    let old = half_is_old(started, index_mtime, msg_mtime, SystemTime::now());
    Ok(Some(Hold::Half(HalfState { kind, started, old, raw, oids, merge_msg, aux_files })))
}

/// One process that stands in the home itself, not in another checkout below it.
struct Proc { pid: i32, ppid: i32, session: i32, on_terminal: bool, start: u64, comm: String, args: Vec<String>, whose: Option<String> }

/// A path of the home itself: one in another checkout below it is not.
fn inside(top: &Path, path: &Path) -> bool {
    // fail-open-allow: only a folder that holds its own .git is another checkout
    path.starts_with(top) && !path.ancestors().take_while(|d| *d != top).any(|d| fs::symlink_metadata(d.join(".git")).is_ok())
}

/// Whether `sed` args contain no in-place editing (`-i`, clustered `-ni`, `--in-place`, or prefix thereof).
fn sed_is_readonly(args: &[&str]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let w = args[i];
        if w == "--" { break; }
        if w == "--expression" || w == "--file" { i += 2; continue; }
        if w.starts_with("--") {
            let opt = w.split('=').next().unwrap_or(w);
            if opt == "--in-place" || (opt.len() >= 4 && "--in-place".starts_with(opt)) { return false; }
            i += 1;
            continue;
        }
        if w.starts_with('-') && w.len() > 1 {
            let mut takes_next = false;
            for (pos, ch) in w[1..].char_indices() {
                if ch == 'i' { return false; }
                if ch == 'e' || ch == 'f' {
                    if pos + 1 == w[1..].len() { takes_next = true; }
                    break;
                }
            }
            i += if takes_next { 2 } else { 1 };
            continue;
        }
        i += 1;
    }
    true
}

/// Whether `less` args contain no log-file output flags (`-o`, `-O`, `--log-file`, `--LOG-FILE`).
fn less_is_readonly(args: &[&str]) -> bool {
    for &w in args.iter().take_while(|&&w| w != "--") {
        if w == "--log-file" || w.starts_with("--log-file=") || w == "--LOG-FILE" || w.starts_with("--LOG-FILE=") { return false; }
        if w.starts_with('-') && !w.starts_with("--") && w[1..].chars().any(|c| c == 'o' || c == 'O') { return false; }
    }
    true
}

/// Whether an open fd under `/proc/<pid>/fd` is open for writing (or unreadable, fail-closed).
/// Reads `/proc/<pid>/fdinfo/<N>`'s octal `flags:` (O_ACCMODE = 0o3) when present, falling back to the
/// procfs fd symlink's owner-write bit (0o200) when `fdinfo` is absent.
fn fd_writable(dir: &Path, fd: &Path, how: &fs::Metadata) -> bool {
    if let Some(name) = fd.file_name() {
        let info = dir.join("fdinfo").join(name);
        // fail-open-allow: unreadable/unparseable fdinfo returns true (fail-closed); NotFound falls back to procfs fd symlink mode
        match fs::read_to_string(&info) {
            Ok(text) => {
                let flags = text.lines()
                    .find_map(|l| l.strip_prefix("flags:"))
                    .and_then(|v| u32::from_str_radix(v.trim(), 8).ok());
                return match flags { Some(f) => (f & 0o3) != 0, None => true };
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return true,
        }
    }
    how.permissions().mode() & 0o200 != 0
}

impl Proc {
    fn read(dir: &Path, pid: i32) -> Proc {
        // fail-open-allow: every fact that does not read is left empty, which excuses nothing: the process counts as work
        let read = |name: &str| fs::read(dir.join(name)).unwrap_or_default();
        let stat = String::from_utf8_lossy(&read("stat")).into_owned();
        let fields: Vec<&str> = stat.rsplit_once(')').map(|(_, r)| r.split_whitespace().collect()).unwrap_or_default();
        let field = |n: usize| fields.get(n).and_then(|f| f.parse::<i64>().ok()).unwrap_or(0);
        Proc {
            pid, ppid: i32::try_from(field(1)).unwrap_or(0), session: i32::try_from(field(3)).unwrap_or(0), on_terminal: field(4) != 0, start: u64::try_from(field(19)).unwrap_or(0),
            comm: String::from_utf8_lossy(&read("comm")).trim().to_owned(),
            args: read("cmdline").split(|b| *b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect(),
            whose: read("environ").split(|b| *b == 0).find_map(|v| v.strip_prefix(b"FLEET_CHAT_NAME=")).map(|n| String::from_utf8_lossy(n).into_owned()),
        }
    }
    fn shell(&self) -> bool { SHELLS.contains(&self.comm.trim_start_matches('-')) }
    /// A person's shell on a terminal, with no script and no command of its own: what it runs is a process beside it.
    fn idle_shell(&self) -> bool {
        self.shell() && self.on_terminal && !self.args.is_empty() && self.args.iter().skip(1).all(|a| a.starts_with('-') && (a.starts_with("--") || !a.contains('c')))
    }
    /// Its command, by file name, then its words. npm shows its whole command as one word.
    fn words(&self) -> Vec<&str> {
        let mut words: Vec<&str> = match self.args.as_slice() { [one] => one.split_whitespace().collect(), all => all.iter().map(String::as_str).collect() };
        if let Some(first) = words.first_mut() { *first = first.rsplit('/').next().unwrap_or_default(); }
        words
    }
    /// The seat's inbox wait, which every seat holds all its life, the "fleet seat" command that asked for this, and a kept
    /// ssh connection ("ssh: SOCKET [mux]"), which stands wherever it was first opened. None reads or writes a file of the home.
    fn client(&self) -> bool {
        let words = self.words();
        if words.first() == Some(&"ssh:") && words.last() == Some(&"[mux]") { return true; }
        words.first() == Some(&"fleet") && (words.get(1) == Some(&"seat") || words.get(1..3) == Some(&["chat", "wait"]))
    }
    /// A wait and nothing else, whatever file it reads for that.
    fn waits(&self) -> bool {
        let words = self.words();
        self.client() || matches!(words.first(), Some(&("sleep" | "tail" | "inotifywait")))
            || matches!(words.first(), Some(&("fab" | "fabclient" | "fabc-client"))) && words.get(1..3) == Some(&["job", "wait"])
    }
    fn reads_only(&self) -> bool {
        let words = self.words();
        let Some(name) = words.first().map(|n| n.trim_start_matches('-')) else { return false };
        if name == "git" {
            return self.comm.starts_with("git") && fleetd_infra::child::readonly_git_argv(&words[1..]);
        }
        if WORKERS.contains(&self.comm.as_str()) { return false; }
        if name == "sed" { return sed_is_readonly(&words[1..]); }
        if name == "less" { return less_is_readonly(&words[1..]); }
        READERS.contains(&name)
    }
    /// Whether this process of the seat itself can touch the home it stands in: git, a build or an editor; an open file, a program, a script or another word of its command there; a program text that only it knows.
    fn touches(&self, dir: &Path, top: &Path, clean: bool) -> bool {
        let words = self.words();
        let Some(name) = words.first().map(|n| n.trim_start_matches('-')) else { return true };
        let waits = self.waits();
        let reader = clean && self.reads_only();
        if !reader && (WORKERS.contains(&name) || WORKERS.contains(&self.comm.as_str()) || (name == "npm" && words.get(1) != Some(&"exec"))) { return true; }
        let (Ok(cwd), Ok(exe), Ok(fds)) = (fs::read_link(dir.join("cwd")), fs::read_link(dir.join("exe")), fs::read_dir(dir.join("fd"))) else { return true };
        if inside(top, &exe) { return true; }
        for fd in fds {
            let Ok(fd) = fd.map(|e| e.path()) else { return true };
            // One that was closed since the list was read holds nothing.
            let (Ok(to), Ok(how)) = (fs::read_link(&fd), fs::symlink_metadata(&fd)) else { if fs::symlink_metadata(&fd).is_ok() { return true; } continue };
            if inside(top, &to) && !((waits || reader) && !fd_writable(dir, &fd, &how)) { return true; }
        }
        if waits || reader { return false; }
        let is_there = |word: &str| { let at = cwd.join(word); inside(top, &at) && fs::symlink_metadata(at).is_ok() };
        if words.iter().skip(1).any(|w| is_there(w) || w.split_once('=').is_some_and(|(_, v)| !v.is_empty() && is_there(v))) { return true; }
        // An interpreter whose first word is no file runs a text or a module nobody can read here.
        INTERPRETERS.iter().any(|i| name.strip_prefix(i).is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.')))
            && !words.iter().skip(1).find(|w| !w.starts_with('-')).is_some_and(|w| cwd.join(w).is_file())
    }
}

/// What works in the home, if anything, and how many of the seat's own processes run on in it. Not work: fleetd, an idle
/// shell, [Proc::client], the running seat's harness with the servers it started beside itself, a process of the seat that
/// cannot touch the home ([Proc::touches]), and the shells that only wait above one of those. For a seat that asks itself
/// nothing of its own is work. Anything else is, a helper's harness too. A process whose folder this user may not read is
/// not seen.
fn worker(proc_root: &Path, top: &Path, same_seat: &dyn Fn(&str) -> bool, harness: &Harness, asked: bool, clean: bool) -> Result<(Option<(String, bool)>, usize), String> {
    let mains = &harness.mains;
    let mut here = Vec::new();
    for entry in fs::read_dir(proc_root).map_err(|e| format!("the processes did not read ({e})"))?.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.parse::<i32>().ok()).filter(|p| u32::try_from(*p) != Ok(std::process::id())) else { continue };
        let Ok(cwd) = fs::read_link(entry.path().join("cwd")) else { continue }; // fail-open-allow: another user's process, or one that ended
        if inside(top, &cwd) { here.push(Proc::read(&entry.path(), pid)); }
    }
    let servers: Vec<(i32, u64)> = here.iter().filter(|p| mains.contains(&p.pid)).map(|p| (p.session, p.start)).collect();
    let beside = |p: &Proc| p.session != 0 && servers.iter().any(|(session, start)| p.session == *session && (*start..=start + SERVERS_TICKS).contains(&p.start));
    let mut own: BTreeSet<i32> = here.iter().filter(|p| p.whose.as_deref().is_some_and(same_seat)).map(|p| p.pid).collect();
    loop {
        let below: Vec<i32> = here.iter().filter(|p| p.whose.is_none() && !own.contains(&p.pid) && (mains.contains(&p.ppid) || (own.contains(&p.ppid) && !mains.is_empty()))).map(|p| p.pid).collect();
        if below.is_empty() { break; }
        own.extend(below);
    }
    let dir = |p: &Proc| proc_root.join(p.pid.to_string());
    // A shell's own next command is not known, so it waits only while a command of its runs, wherever that one stands.
    let still = |p: &Proc| own.contains(&p.pid) && !harness.helpers.contains(&p.pid) && !p.touches(&dir(p), top, clean)
        // fail-open-allow: children that do not read excuse nothing
        && (!p.shell() || !here.iter().any(|c| c.ppid == p.pid) && fs::read_to_string(dir(p).join(format!("task/{}/children", p.pid))).is_ok_and(|c| !c.trim().is_empty()));
    let mut waits: BTreeSet<i32> = here.iter().filter(|p| mains.contains(&p.pid) || beside(p) || p.client()).map(|p| p.pid).collect();
    let quiet = waits.clone();
    if asked { waits.extend(&own); } else { waits.extend(here.iter().filter(|p| still(p)).map(|p| p.pid)); }
    loop {
        let above: Vec<i32> = here.iter().filter(|p| (p.shell() || p.comm == "timeout") && !waits.contains(&p.pid) && here.iter().any(|c| c.ppid == p.pid && waits.contains(&c.pid))
            && (!own.contains(&p.pid) || !p.touches(&dir(p), top, clean))).map(|p| p.pid).collect();
        if above.is_empty() { break; }
        waits.extend(above);
    }
    let work = here.iter().find(|p| !waits.contains(&p.pid) && !p.comm.starts_with("fleetd") && !p.idle_shell())
        .map(|p| (format!("{BUSY} (pid {}, {}{})", p.pid, p.comm, p.whose.as_ref().map(|w| format!(" of {w}")).unwrap_or_default()), own.contains(&p.pid)));
    Ok((work, own.iter().filter(|pid| !quiet.contains(pid)).count()))
}

/// The home as it stood before anything was changed.
struct Was { top: PathBuf, git_dir: PathBuf, head: String, branch: Option<String>, index: Vec<u8>, state_files: Vec<(String, Vec<u8>, Option<SystemTime>)> }

impl Was {
    /// Puts "bytes" in place as the home's index and HEAD on "head", under git's own index lock: nobody else's index is
    /// ever written over, and no file in the home is touched.
    fn stand(&self, git: &Git, bytes: &[u8], over: Option<&[u8]>, head: &[&str]) -> Result<(), String> {
        let (index, lock) = (self.git_dir.join("index"), self.git_dir.join("index.lock"));
        // fail-open-allow: create_new follows no link, and its error is carried out
        let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&lock).map_err(|e| format!("{LOCKED} ({e})"))?;
        let done = (|| {
            if let Some(over) = over {
                if fleetd_infra::fs::read_regular(&index).map_err(|e| format!("its index does not read ({e})"))? != over { return Err("its index changed while it was being saved".to_owned()); }
            }
            file.write_all(bytes).and_then(|()| file.sync_all()).map_err(|e| format!("its index could not be written ({e})"))?;
            git.raw(&self.top, head, How { limit: Some(MOVE_LIMIT), ..How::default() })?;
            fs::rename(&lock, &index).map_err(|e| format!("its index could not be put in place ({e})"))
        })();
        if done.is_err() { let _ = fs::remove_file(&lock); }
        done
    }

    /// The home back as it stood, after a move from "from" to "to" that did not end, for "why": each file the move had
    /// already changed gets its bytes from "from" again. A file that is neither side's is somebody's and is left and named.
    /// Only a git that was stopped leaves its own index lock. A lock beside a refusal is another git's, at work in here.
    fn back(&self, from: &str, to: &str, why: &str) -> Result<(), String> {
        let whole = Git { until: Instant::now() + MOVE_LIMIT };
        let killed = why.contains(KILLED);
        // Git asks for the index lock before it touches a file.
        if killed { let _ = fs::remove_file(self.git_dir.join("index.lock")); }
        let unknown = if !killed && why.contains("index.lock") { 0 } else { self.files_back(&whole, from, to)? };
        // A refused git wrote neither the index nor HEAD, so with nothing saved both are as they were, or newly somebody's.
        if killed || self.head != from || whole.word(&self.top, &["rev-parse", "HEAD"])? != from {
            let holds = |tree: &str| whole.raw(&self.top, &["diff-index", "--cached", "--quiet", tree, "--"], How::default()).is_ok();
            if !holds(from) && !holds(to) { return Err("something was staged in it meanwhile, which was left as found".to_owned()); }
            let head = self.branch.as_ref().map(|b| format!("refs/heads/{b}"));
            let words = match &head { Some(b) => vec!["symbolic-ref", "HEAD", b.as_str()], None => vec!["update-ref", "--no-deref", "HEAD", self.head.as_str()] };
            let until = Instant::now() + LOCK_WAIT;
            while let Err(e) = self.stand(&whole, &self.index, None, &words) {
                if !e.contains(LOCKED) || Instant::now() >= until { return Err(e); }
                std::thread::sleep(LOCK_POLL);
            }
        }
        for (name, bytes, mtime) in &self.state_files {
            let at = self.git_dir.join(name);
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            let mut file = fleetd_infra::fs::open_no_follow(&at, &mut opts, false).map_err(|e| format!("{name} could not be put back ({e})"))?;
            file.write_all(bytes).map_err(|e| format!("{name} could not be put back ({e})"))?;
            if let Some(t) = mtime { file.set_modified(*t).map_err(|e| format!("{name} time could not be put back ({e})"))?; }
        }
        if unknown > 0 { return Err(format!("{unknown} files changed under the move and were left as found")); }
        Ok(())
    }

    /// The files half of [Was::back]; how many were neither side's.
    fn files_back(&self, whole: &Git, from: &str, to: &str) -> Result<usize, String> {
        let diff = whole.raw(&self.top, &["diff-tree", "-r", "-z", "--no-renames", "--full-index", from, to], How::default())?;
        let mut rows = diff.split(|b| *b == 0).filter(|r| !r.is_empty());
        let mut unknown = 0usize;
        let mut puts = Vec::new();
        // A move git refused changed nothing, and this list is empty.
        let mut touched: BTreeSet<Vec<u8>> = changes(whole, &self.top)?.paths.into_iter().collect();
        touched.extend(whole.raw(&self.top, &["diff", "--name-only", "-z", "--no-renames", "--no-ext-diff", from], How::default())?.split(|b| *b == 0).filter(|p| !p.is_empty()).map(<[u8]>::to_vec));
        while let (Some(meta), Some(path)) = (rows.next(), rows.next()) {
            if !touched.contains(path) { continue; }
            let meta = String::from_utf8_lossy(meta).into_owned();
            let f: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
            let [had_mode, new_mode, had, new, ..] = f[..] else { return Err("the trees' difference did not read".to_owned()) };
            if had_mode == "160000" || new_mode == "160000" { continue; }
            let at = self.top.join(os(path));
            let want = blob(whole, &self.top, had_mode, had)?;
            let now = on_disk(&at).map_err(|e| format!("{} does not read ({e})", at.display()))?;
            if now == want { continue; }
            if now.is_some() && now != blob(whole, &self.top, new_mode, new)? { unknown += 1; continue; }
            puts.push((at, want));
        }
        // What goes away goes first: where "from" has a file "to" may have a folder, and the other way round.
        puts.sort_by_key(|(_, want)| want.is_some());
        for (at, want) in puts { put(&self.top, &at, want.as_ref()).map_err(|e| format!("{} could not be put back ({e})", at.display()))?; }
        Ok(unknown)
    }
}

/// A path as it is on disk: its git mode and bytes, or None for no file there.
type OnDisk = Option<(&'static str, Vec<u8>)>;

fn on_disk(path: &Path) -> std::io::Result<OnDisk> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(None),
        Err(e) => return Err(e),
    };
    if meta.is_dir() { return Ok(None); }
    if meta.file_type().is_symlink() { return Ok(Some(("120000", fs::read_link(path)?.into_os_string().into_vec()))); }
    if !meta.is_file() { return Err(std::io::Error::other("it is no regular file")); }
    Ok(Some((if meta.mode() & 0o100 != 0 { "100755" } else { "100644" }, fleetd_infra::fs::read_regular(path)?)))
}

fn blob(git: &Git, top: &Path, mode: &str, oid: &str) -> Result<OnDisk, String> {
    let mode = match mode { "000000" => return Ok(None), "120000" => "120000", "100755" => "100755", _ => "100644" };
    Ok(Some((mode, git.raw(top, &["cat-file", "blob", oid], How::default())?)))
}

fn put(top: &Path, at: &Path, want: Option<&(&'static str, Vec<u8>)>) -> std::io::Result<()> {
    if fs::symlink_metadata(at).is_ok() { fs::remove_file(at)?; }
    let Some((mode, bytes)) = want else {
        // As git does: a folder its last file has left goes too, and one that holds anything stays.
        for dir in at.ancestors().skip(1).take_while(|d| *d != top) { if fs::remove_dir(dir).is_err() { break; } }
        return Ok(());
    };
    if let Some(dir) = at.parent() { fs::create_dir_all(dir)?; }
    if *mode == "120000" { return std::os::unix::fs::symlink(OsString::from_vec(bytes.clone()), at); }
    fs::write(at, bytes)?;
    if *mode == "100755" { fs::set_permissions(at, fs::Permissions::from_mode(0o755))?; }
    Ok(())
}

/// Every changed path of the home against "tip": the same bytes and mode there, or gone from both.
fn proven(git: &Git, top: &Path, tip: &str, paths: &[Vec<u8>]) -> Result<(), String> {
    let modes = git.word(top, &["config", "--type=bool", "--get", "core.fileMode"]).map_or(true, |w| w != "false");
    let listed = git.raw(top, &["ls-tree", "-r", "-z", "--full-tree", tip], How::default())?;
    let tree: BTreeMap<&[u8], (String, String)> = listed.split(|b| *b == 0).filter_map(|r| {
        let tab = r.iter().position(|b| *b == b'\t')?;
        let meta = String::from_utf8_lossy(&r[..tab]).into_owned();
        let mut f = meta.split(' ');
        Some((&r[tab + 1..], (f.next()?.to_owned(), f.nth(1)?.to_owned())))
    }).collect();
    let asked: String = paths.iter().filter_map(|p| tree.get(p.as_slice())).map(|(_, oid)| format!("{oid}\n")).collect();
    let out = git.raw(top, &["cat-file", "--batch"], How { stdin: Some(asked.as_bytes()), ..How::default() })?;
    let mut rest = out.as_slice();
    for path in paths {
        let differs = || format!("the snapshot does not hold {} as it is on disk", String::from_utf8_lossy(path));
        let now = on_disk(&top.join(os(path))).map_err(|e| format!("{} does not read ({e})", String::from_utf8_lossy(path)))?;
        let Some((mode, _)) = tree.get(path.as_slice()) else {
            if now.is_some() { return Err(differs()); }
            continue;
        };
        let end = rest.iter().position(|b| *b == b'\n').ok_or_else(differs)?;
        let size: usize = String::from_utf8_lossy(&rest[..end]).rsplit(' ').next().and_then(|n| n.parse().ok()).ok_or_else(differs)?;
        let bytes = rest.get(end + 1..end + 1 + size).ok_or_else(differs)?;
        rest = rest.get(end + 2 + size..).unwrap_or(&[]);
        let (is, held) = now.ok_or_else(differs)?;
        let same_mode = is == mode || (!modes && is != "120000" && mode != "120000");
        if held != bytes || !same_mode { return Err(differs()); }
    }
    Ok(())
}

/// A folder removed when the act that made it ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(global_dir: &Path, seat: &str) -> Result<Scratch, String> {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = global_dir.join(".state/desk-refresh").join(format!("{seat}-{}-{nanos}", std::process::id()));
        fleetd_infra::fs::create_private_dirs(&dir).map_err(|e| format!("{} could not be made ({e})", dir.display()))?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

/// Proves the staged commit holds the home's exact staged index (matching every non-intent-to-add entry, zero unmerged
/// entries) and exact parents. Intent-to-add entries (`git add -N`) are omitted from `write-tree`/`git commit` and are
/// saved and proven byte-for-byte in the working-tree commit on top.
fn proven_staged(git: &Git, top: &Path, staged_sha: &str, expected_parents: &[&str], paths: &[Vec<u8>]) -> Result<(), String> {
    let want_parents = std::iter::once(staged_sha).chain(expected_parents.iter().copied()).collect::<Vec<_>>().join(" ");
    let got_parents = git.word(top, &["rev-list", "--parents", "-n", "1", staged_sha])?;
    if got_parents != want_parents {
        return Err("the staged snapshot does not carry the expected parents".to_owned());
    }
    if !git.raw(top, &["ls-files", "-u", "-z"], How::default())?.is_empty() {
        return Err("it holds an unfinished merge (unmerged files)".to_owned());
    }
    git.raw(top, &["diff", "--cached", "--ita-invisible-in-index", "--no-ext-diff", "--quiet", staged_sha, "--"], How::default())
        .map_err(|_| "the staged snapshot does not hold the index byte for byte".to_owned())?;
    let tree_raw = git.raw(top, &["ls-tree", "-r", "-z", "--full-tree", staged_sha], How::default())?;
    let tree_map: BTreeMap<&[u8], (&str, &str)> = tree_raw.split(|b| *b == 0).filter(|r| !r.is_empty()).filter_map(|row| {
        let tab = row.iter().position(|b| *b == b'\t')?;
        let meta = std::str::from_utf8(&row[..tab]).ok()?;
        let mut f = meta.split(' ');
        Some((&row[tab + 1..], (f.next()?, f.nth(1)?)))
    }).collect();
    let asked: String = paths.iter().filter_map(|p| tree_map.get(p.as_slice())).filter(|(m, _)| *m != "160000").map(|(_, oid)| format!("{oid}\n")).collect();
    if !asked.is_empty() {
        let checked = git.raw(top, &["cat-file", "--batch-check"], How { stdin: Some(asked.as_bytes()), ..How::default() })?;
        if String::from_utf8_lossy(&checked).lines().any(|l| l.ends_with(" missing")) {
            return Err("a staged snapshot object is missing".to_owned());
        }
    }
    Ok(())
}

/// The home's whole state saved: the index the home would have with everything in it, and the branch that holds it.
struct Snapshot { index: Vec<u8>, saved: Saved, staged_sha: Option<String> }

/// Everything the home holds on a branch of its own, by ordinary commits in a scratch worktree. The home is only read.
fn save(git: &Git, a: &Ask<'_>, was: &Was, found: &Changes, half: Option<&HalfState>) -> Result<Snapshot, String> {
    let top = was.top.as_path();
    let max = MAX_MB_DEFAULT * 1_048_576.0;
    let size: u64 = found.paths.iter().filter_map(|p| fs::symlink_metadata(top.join(os(p))).ok()).filter(|m| !m.is_dir()).map(|m| m.len()).sum();
    if size as f64 > max { return Err(format!("its changes are {} MB, past {MAX_MB_DEFAULT:.0} MB", size / 1_048_576)); }
    let scratch = Scratch::new(a.global_dir, a.seat)?;
    let index = scratch.0.join("index");
    fs::write(&index, &was.index).map_err(|e| format!("its index could not be copied ({e})"))?;
    let with = |stdin| How { index: Some(&index), stdin, ..How::default() };
    let tree = || git.raw(top, &["write-tree"], with(None)).map(|o| String::from_utf8_lossy(&o).trim().to_owned());
    let staged = tree()?;
    let mut list = found.paths.join(&0u8);
    list.push(0);
    if !found.paths.is_empty() { git.raw(top, &["update-index", "--add", "--remove", "--replace", "-z", "--stdin"], with(Some(&list)))?; }
    let whole = tree()?;
    let base = git.word(top, &["rev-parse", "HEAD^{tree}"])?;
    let merge_parents: &[String] = match half { Some(h) if h.kind == HalfKind::Merge => &h.oids, _ => &[] };
    // Two commits, the index first: what was staged and what was not are read back apart.
    // A half merge ALWAYS gets a staged merge commit even when its tree equals HEAD^{tree}, so both parents are kept.
    let mut steps: Vec<(&str, &str)> = Vec::new();
    if staged != base || !merge_parents.is_empty() { steps.push((&staged, "staged")); }
    if whole != staged { steps.push((&whole, "working tree")); }
    let named = BRANCH_DEFAULT.replace("{seat}", a.seat);
    let merge_msg = half.and_then(|h| h.merge_msg.as_deref());
    let (saved, staged_sha) = match earlier(git, was, &named, &steps, &base, merge_parents, merge_msg)? {
        Some((branch, sha)) => {
            let staged_sha = match steps.as_slice() {
                [(_, "staged")] => Some(sha.clone()),
                [(_, "staged"), _] => Some(git.word(top, &["rev-parse", &format!("{sha}^")])?),
                _ => None,
            };
            (Saved { branch, sha, pushed: false, push_refused: None, local_note: None, files: found.paths.len() }, staged_sha)
        }
        None => {
            let (sha, staged_sha) = if steps.is_empty() { (was.head.clone(), None) } else { commits(git, was, &scratch.0.join("room"), &steps, a.seat, half)? };
            let stamp: String = fleetd_infra::time::UtcTimestamp::now().ok_or("the clock did not read")?.format_utc_seconds().chars().filter(char::is_ascii_alphanumeric).collect();
            let branch = named.replace("{stamp}", &stamp);
            git.raw(top, &["update-ref", &format!("refs/heads/{branch}"), &sha, &"0".repeat(was.head.len())], How { door: true, ..How::default() })?;
            (Saved { branch, sha, pushed: false, push_refused: None, local_note: None, files: found.paths.len() }, staged_sha)
        }
    };
    let index = fleetd_infra::fs::read_regular(&index).map_err(|e| format!("the saved index does not read ({e})"))?;
    Ok(Snapshot { index, saved, staged_sha })
}

/// The branch an earlier refresh saved this very state on, when it could not go on after it: it is used again, never
/// made twice.
fn earlier(git: &Git, was: &Was, named: &str, steps: &[(&str, &str)], base: &str, merge_parents: &[String], merge_msg: Option<&str>) -> Result<Option<(String, String)>, String> {
    let prefix = named.split("{stamp}").next().unwrap_or(named);
    let refs = git.word(&was.top, &["for-each-ref", "--format=%(refname:short) %(objectname)", &format!("refs/heads/{prefix}*"), &format!("refs/heads/{prefix}**")])?;
    let want: Vec<&str> = std::iter::once(base).chain(steps.iter().map(|(tree, _)| *tree)).collect();
    let want_first_parents = std::iter::once(was.head.as_str()).chain(merge_parents.iter().map(String::as_str)).collect::<Vec<_>>().join(" ");
    let want_msg = merge_msg.filter(|m| !m.trim().is_empty());
    for (branch, sha) in refs.lines().filter_map(|l| l.split_once(' ')) {
        let log = git.word(&was.top, &["log", "--first-parent", "--reverse", "--format=%H\t%T\t%P", &format!("-{}", want.len()), sha])?;
        let rows: Vec<(&str, &str, &str)> = log.lines().filter_map(|l| {
            let mut parts = l.splitn(3, '\t');
            Some((parts.next()?, parts.next()?, parts.next()?))
        }).collect();
        let parents_ok = rows.get(1).is_none_or(|(_, _, p)| *p == want_first_parents);
        if !(rows.first().is_some_and(|(first, _, _)| *first == was.head) && rows.iter().map(|(_, tree, _)| *tree).eq(want.iter().copied()) && parents_ok) {
            continue;
        }
        if let Some((first_saved, _, _)) = rows.get(1) {
            const TAIL: &str = "A commit named staged holds the index; the one named working tree holds every file.\n";
            let body = String::from_utf8_lossy(&git.raw(&was.top, &["log", "-1", "--format=%B", first_saved], How::default())?).into_owned();
            let tail = body.split_once(TAIL).map(|(_, rest)| rest.trim_end_matches('\n'));
            let msg_ok = match want_msg {
                Some(msg) => tail == Some(format!("\n{}", msg.trim_end_matches('\n')).as_str()),
                None => tail == Some(""),
            };
            if !msg_ok { continue; }
        }
        return Ok(Some((branch.to_owned(), sha.to_owned())));
    }
    Ok(None)
}

/// The snapshot's commits, made by "git commit" under the repository's own hooks in a worktree that has an index and no
/// files, so a hook that rewrites files rewrites none of the seat's. Returns `(tip_sha, staged_sha)`.
fn commits(git: &Git, was: &Was, room: &Path, steps: &[(&str, &str)], seat: &str, half: Option<&HalfState>) -> Result<(String, Option<String>), String> {
    let at = room.to_string_lossy().into_owned();
    // Asked as the door asks (every other call here runs with no hooks path at all). A hooks path written relative to the home would name nothing from the scratch worktree, and the scan would not run.
    let hooks = format!("core.hooksPath={}", String::from_utf8_lossy(&git.raw(&was.top, &["rev-parse", "--path-format=absolute", "--git-path", "hooks"], How { door: true, ..How::default() })?).trim());
    git.raw(&was.top, &["worktree", "add", "--quiet", "--no-checkout", "--detach", &at, &was.head], How::default())?;
    let stood = was.branch.as_deref().unwrap_or("a detached HEAD");
    let half_note = match half {
        Some(h) => format!(" ({} of {})", h.kind.noun(), h.oids.join(" ")),
        None => String::new(),
    };
    let mut scratch_merge_head: Option<PathBuf> = None;
    let made = (|| -> Result<(String, Option<String>), String> {
        let mut staged_sha = None;
        for (idx, (tree, what)) in steps.iter().enumerate() {
            git.raw(room, &["read-tree", tree], How::default())?;
            let is_merge_step = idx == 0 && half.is_some_and(|h| h.kind == HalfKind::Merge);
            if is_merge_step {
                let Some(h) = half else { return Err("merge parents missing".to_owned()); };
                let room_git_dir = PathBuf::from(git.word(room, &["rev-parse", "--absolute-git-dir"])?);
                let mh = room_git_dir.join("MERGE_HEAD");
                scratch_merge_head = Some(mh.clone());
                let body = format!("{}\n", h.oids.join("\n"));
                fs::write(&mh, body).map_err(|e| format!("MERGE_HEAD could not be written in scratch ({e})"))?;
            }
            let mut text = format!("chore: {seat}'s desk as it stood, {what}\n\nSaved from {stood} at {}{half_note} before the desk went to main.\nA commit named staged holds the index; the one named working tree holds every file.\n", was.head);
            if idx == 0 {
                if let Some(msg) = half.and_then(|h| h.merge_msg.as_deref()).filter(|m| !m.trim().is_empty()) {
                    text.push('\n');
                    text.push_str(msg);
                    if !msg.ends_with('\n') { text.push('\n'); }
                }
            }
            let args = ["-c", hooks.as_str(), "-c", "commit.status=false", "commit", "--quiet", "--cleanup=verbatim", "-F", "-"].map(OsStr::new);
            let time = git.until.saturating_duration_since(Instant::now()).as_secs().max(1).to_string();
            let (_, said) = git.run(room, &args, How { door: true, stdin: Some(text.as_bytes()), env: vec![("FAB_PRIVATE_NAME_CHANGE_TIME_S", time)], ..How::default() })
                .map_err(|why| format!("the commit hooks did not take its snapshot, so none was kept: {why}"))?;
            if said.contains("[fab private-name] CANNOT TELL") {
                return Err("the private-name scan could not judge its snapshot, so none was kept".to_owned());
            }
            if git.word(room, &["rev-parse", "HEAD^{tree}"])? != *tree { return Err("a commit hook changed its snapshot, so none was kept".to_owned()); }
            let cur = git.word(room, &["rev-parse", "HEAD"])?;
            if *what == "staged" { staged_sha = Some(cur); }
        }
        Ok((git.word(room, &["rev-parse", "HEAD"])?, staged_sha))
    })();
    // An empty commit, and none of the files a hook wrote beside it, leave the scratch worktree clean, so git takes it away
    // without being forced.
    let gone = (|| {
        if let Some(mh) = &scratch_merge_head { let _ = fs::remove_file(mh); }
        for entry in fs::read_dir(room).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            if entry.file_name() == ".git" { continue; }
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            if kind.is_dir() { fs::remove_dir_all(entry.path()) } else { fs::remove_file(entry.path()) }.map_err(|e| e.to_string())?;
        }
        let empty = git.raw(room, &["mktree"], How { stdin: Some(b""), ..How::default() }).map(|o| String::from_utf8_lossy(&o).trim().to_owned())?;
        let who = |k| (k, "fleet".to_owned());
        let env = vec![who("GIT_AUTHOR_NAME"), who("GIT_AUTHOR_EMAIL"), who("GIT_COMMITTER_NAME"), who("GIT_COMMITTER_EMAIL")];
        let none = git.raw(room, &["commit-tree", &empty, "-m", "scratch"], How { env, ..How::default() }).map(|o| String::from_utf8_lossy(&o).trim().to_owned())?;
        git.raw(room, &["read-tree", "--empty"], How::default())?;
        git.raw(room, &["update-ref", "--no-deref", "HEAD", &none], How::default())?;
        git.raw(&was.top, &["worktree", "remove", &at], How::default())
    })();
    match (made, gone) {
        (Ok(_), Err(why)) => Err(format!("the scratch worktree {at} did not go away ({why})")),
        (made, _) => made,
    }
}

pub(crate) fn plural(n: usize, what: &str) -> String { format!("{n} {what}{}", if n == 1 { "" } else { "s" }) }

/// Where a seat's own scratch already goes: the FAB_SCRATCH_DIR its start places for it (launch.workspace_fab_scratch,
/// over `launch.workspace_root`, outside every home). Named so a home holding a note has somewhere to put it that no
/// commit ever carries.
const SCRATCH_PLACE: &str = "FAB_SCRATCH_DIR (what your start already places for you, outside every home)";

/// Refreshes one home, or says why it stays. Never an error: a start goes on whatever this answers.
pub(crate) fn refresh(a: &Ask<'_>) -> Said {
    let limit = limit(a.settings, a.record);
    if limit == 0 { return Said::current(&format!("{}'s home is left alone: {} is 0 for its project", a.seat, seattree::LIMIT_KEY)); }
    let git = Git { until: a.until };
    let Ok(path) = fs::canonicalize(a.path) else {
        return Said::current(&format!("{} is no git checkout", a.path.display()));
    };
    let top = match fleetd_infra::revlist_cache::show_toplevel_no_spawn(a.path) {
        Some(t) => t,
        None => match git.word(a.path, &["rev-parse", "--show-toplevel"]) {
            Ok(t) => PathBuf::from(t),
            Err(_) => return Said::current(&format!("{} is no git checkout", a.path.display())),
        },
    };
    let Ok(Some(known)) = trunk::start_from(&top, None) else { return Said::current(&format!("{} names no trunk (origin/main)", top.display())) };
    let (short, remote) = (known.short().to_owned(), known.remote().to_owned());
    let mut seen = Seen { behind: -1, branch: None, since: String::new(), fetched: true, files: 0, untracked: 0, past_limit: false };
    let mut saved = None;
    let home = Home { path, top: top.clone(), short: short.clone(), branch: known.branch().to_owned(), remote: remote.clone(), limit, own: Cell::new(0) };
    let done = act(a, &git, &home, &mut seen, &mut saved);
    let ran = if a.when == When::Asked && home.own.get() > 0 { format!(" Running processes of your own that stayed in it: {}.", home.own.get()) } else { String::new() };
    // Refs of an earlier fetch give the least it can be behind, and 0 of them is no measure.
    if !seen.fetched && seen.behind == 0 { seen.behind = -1; }
    let least = if seen.fetched { "" } else { "at least " };
    let age = if seen.behind < 0 { "an unknown number of commits".to_owned() } else { format!("{least}{}", plural(usize::try_from(seen.behind).unwrap_or(0), "commit")) };
    let kept = saved.as_ref().map(|s: &Saved| format!(" What it holds is on local branch {} at {}, {}.", s.branch, &s.sha[..s.sha.len().min(12)], if s.pushed { format!("pushed to {remote}") } else { "NOT pushed".to_owned() })).unwrap_or_default();
    // A refresh is refused by the repository's own hooks when the home holds a scratch file no commit may carry (a private
    // name in one): that refusal is right, and what it leaves behind is a home that stays old with nothing naming the way
    // out. So the line names the scratch already there, and where the seat's own scratch goes, which is outside the home.
    let scratch = || {
        if seen.files == 0 { return String::new(); }
        let what: String = if seen.untracked == 0 { "is tracked by git".to_owned() } else { format!("is changed, {} of them not tracked by git", plural(seen.untracked, "file")) };
        format!(" {} of it {what}. A scratch file is a note, not work: a commit of one is refused by the repository's own hooks (a private name in it stays refused), and that leaves the home old with no snapshot to go on. Move {} to the scratch your start already gives you, {} which is outside every home, then run it again.", plural(seen.files, "changed file"), plural(seen.files, "file"), SCRATCH_PLACE)
    };
    let waits = |why: &str| waits_line(&top, &age, &short, why, &scratch());
    let (state, line, why) = match done {
        Ok(Done::Nothing(why)) => return Said::current(&why),
        Ok(Done::Would(what)) => return Said::current(&what),
        Ok(Done::Open) => return Said { state: State::Open, ..Said::current("") },
        Ok(Done::Moved(sha)) => {
            let held = match &saved {
                Some(s) => {
                    let place = if s.pushed {
                        format!("saved on branch {}, pushed to {remote},", s.branch)
                    } else if let Some(why) = &s.push_refused {
                        format!("saved on branch {}, on this machine only, because the push was refused: {why},", s.branch)
                    } else {
                        let why = s.local_note.unwrap_or("untracked files are in it");
                        format!("kept on local branch {}, not pushed ({why}),", s.branch)
                    };
                    format!(" Everything it held ({}) is {place} at {}: the commit named staged is what was staged, the one named working tree is every file.", plural(s.files, "changed file"), &s.sha[..s.sha.len().min(12)])
                }
                None => " It held no uncommitted change.".to_owned(),
            };
            let left = seen.branch.as_ref().map(|b| format!(" Branch {b} was not moved.")).unwrap_or_default();
            (State::Refreshed, format!("Your home {} was {age} behind {short} and now stands on it, freshly fetched, at {} (detached).{held}{left}{ran} Take a room for work: fab work claim <lane>.", top.display(), &sha[..sha.len().min(12)]), String::new())
        }
        Ok(Done::Forwarded(sha)) => (State::Refreshed, format!("Your home {} was {age} behind {short}. It is its repository's main checkout, so it stays on its branch, which was fast-forwarded to {short}, freshly fetched, at {}.{ran} Take a room for work: fab work claim <lane>.", top.display(), &sha[..sha.len().min(12)]), String::new()),
        Ok(Done::Held(why)) if !seen.past_limit => (State::Held, String::new(), why),
        Ok(Done::Held(why)) => (State::Held, waits(&why), why),
        Ok(Done::Waits(why)) => (State::Waits, waits(&why), why),
        Ok(Done::Notice { line, why }) => (State::Waits, line, why),
        Err(why) => (State::Kept, format!("Your home {} is {age} behind {short} and stays as it was, because {why}.{}{kept} Code you read there may be old: work in a room (fab work claim <lane>), and run fleet seat refresh once that is cleared.", top.display(), scratch()), why),
    };
    let row = json!({
        "seat": a.seat, "path": top.to_string_lossy(), "base": short, "behind": seen.behind, "branch": seen.branch,
        "state": match state { State::Refreshed => "refreshed", State::Waits | State::Held => "waits", _ => "kept" }, "why": why,
        "saved": saved.as_ref().map(|s| json!({"branch": s.branch, "sha": s.sha, "pushed": s.pushed, "push_refused": s.push_refused, "files": s.files})),
    });
    if state != State::Held { seattree::record_row(a.global_dir, row.clone()); }
    Said { state, line, since: seen.since, unfetched: !seen.fetched, row }
}

struct Home { path: PathBuf, top: PathBuf, short: String, branch: String, remote: String, limit: i64, own: Cell<usize> }
struct Seen { behind: i64, branch: Option<String>, since: String, fetched: bool, files: usize, untracked: usize, past_limit: bool }
enum Done { Nothing(String), Would(String), Waits(String), Notice { line: String, why: String }, Held(String), Open, Moved(String), Forwarded(String) }

fn act(a: &Ask<'_>, git: &Git, h: &Home, seen: &mut Seen, saved: &mut Option<Saved>) -> Result<Done, String> {
    let top = h.top.as_path();
    let dirs_no_spawn = fleetd_infra::revlist_cache::gitdirs_no_spawn(top);
    let git_dir = match &dirs_no_spawn {
        Some((gd, _)) => gd.clone(),
        None => PathBuf::from(git.word(top, &["rev-parse", "--absolute-git-dir"])?),
    };
    let count = |seen: &mut Seen| seattree::behind(top).map(|n| seen.behind = n).ok_or("how far behind it is did not read");
    // Two starts at once: the second waits here, then finds the home current.
    let lock = git_dir.join("fleet-desk.lock");
    let _one = if a.dry { None } else {
        Some(fleetd_infra::fs::LockGuard::exclusive_until(&lock, a.until, LOCK_POLL).or_else(|e| {
            if e.kind() == std::io::ErrorKind::TimedOut { return Err("another refresh of it did not end".to_owned()); }
            // Refused, not busy: no later release changes that, so the seat is told by what its home stands on, once, not once a release.
            count(seen)?;
            if seen.behind == 0 { seen.behind = -1; }
            seen.since = git.word(top, &["merge-base", "HEAD", &h.short]).unwrap_or_default();
            Err(format!("fleet may not write in its repository: {} ({e})", lock.display()))
        })?)
    };
    // The refs an earlier fetch left say how old it is at least, should the trunk not answer now.
    count(seen)?;
    let target = trunk::start_from(top, (!a.dry).then_some(a.until)).map_err(|why| {
        seen.fetched = false;
        format!("its trunk could not be fetched ({})", tail(&why))
    })?.ok_or("it names no trunk")?.sha;
    count(seen)?;
    let head = match fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(top, "HEAD^{commit}") {
        Some(sha) => sha,
        None => git.word(top, &["rev-parse", "--verify", "HEAD^{commit}"])?,
    };
    seen.branch = match fleetd_infra::revlist_cache::symbolic_ref_head_no_spawn(top) {
        Some(b) => b,
        None => git.word(top, &["symbolic-ref", "-q", "--short", "HEAD"]).ok(),
    };
    seen.since = if head == target {
        head.clone()
    } else {
        fleetd_infra::revlist_cache::merge_base_oid(top, &head, &target, || {
            match git.word(top, &["merge-base", &head, &target]) {
                Ok(w) if !w.is_empty() => Ok(Some(w)),
                _ => Err(()),
            }
        })
        .ok()
        .flatten()
        .unwrap_or_default()
    };
    // A home that shares no commit with its main stays where it is and says why: an empty merge base means the remote
    // points at another repository (a shared checkout that changed what it points at), and moving onto it would take the
    // home out of its own history. The caller builds a line from this Err that says the home stays as it was, and the
    // once-told key keeps a refusal from being said again at each release.
    if head != target && seen.since.is_empty() {
        return Err(format!("it shares no commit with {}: the remote may point at another repository (git remote -v)", h.short));
    }
    let near = format!("Your home {} is {} behind {}", top.display(), plural(usize::try_from(seen.behind).unwrap_or(0), "commit"), h.short);
    let past_cell: std::cell::OnceCell<bool> = std::cell::OnceCell::new();
    let is_past = |seen: &mut Seen| -> bool {
        let p = *past_cell.get_or_init(|| past_limit(git, top, &target, seen.behind, h.limit));
        seen.past_limit = p;
        p
    };
    if match a.when { When::Start => !is_past(seen), When::Release => seen.behind == 0, When::Asked => false } { return Ok(Done::Nothing(near)); }
    let home = a.record.get("worktree").and_then(Value::as_str).and_then(|w| fs::canonicalize(w).ok());
    if home.as_deref() != Some(h.path.as_path()) || h.path != top { return Err(format!("it is not the registered home of {}", a.seat)); }
    // The folder a project shares: the repository's own, with the trunk's branch in it or with worktrees beside it. A clone
    // that stands anywhere else and has none is the seat's own desk, and moves as a worktree does.
    let common_dir = match &dirs_no_spawn {
        Some((_, common)) => common.to_string_lossy().into_owned(),
        None => git.word(top, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?,
    };
    let main_checkout = is_main_checkout(&git_dir, &common_dir, seen.branch.as_deref(), h.branch.as_str());
    let half = match inspect_hold(git, top, &git_dir, a.settings, seen.behind, seen.fetched)? {
        None => None,
        Some(Hold::Always(info)) => {
            if a.when == When::Release {
                if !is_past(seen) { return Ok(Done::Nothing(near)); }
                return Ok(if info.transient_lock { Done::Held(info.why) } else { Done::Notice { line: info.notice, why: info.why } });
            }
            return Err(info.why);
        }
        Some(Hold::Half(h_state)) => {
            if a.when == When::Release {
                return Ok(if is_past(seen) {
                    Done::Notice { line: h_state.notice(a.settings, seen.behind, seen.fetched, main_checkout), why: format!("{} is under way in it", h_state.kind.article_noun()) }
                } else {
                    Done::Nothing(near)
                });
            }
            if main_checkout {
                return Err(format!("it is its repository's main checkout, which only moves forward, clean and on {}, and {} is under way in it", h.branch, h_state.kind.article_noun()));
            }
            if !h_state.old {
                return Err(format!("{} is under way in it", h_state.kind.article_noun()));
            }
            Some(h_state)
        }
    };
    let found = changes(git, top)?;
    // Held on the Seen so the line a refused refresh says can count them after the home is left as it was.
    (seen.files, seen.untracked) = (found.paths.len(), found.untracked.len());
    if a.when == When::Asked && seen.behind == 0 && found.paths.is_empty() && seen.branch.is_none() && head == target && half.is_none() { return Ok(Done::Nothing(near)); }
    // Git's count is wrong for a home whose commit is dated after the trunk's; the commit both share is not.
    let outside: usize = if seen.since == head {
        0
    } else {
        let count_u64 = fleetd_infra::revlist_cache::count_one_way(top, &target, &head, || {
            git.word(top, &["rev-list", "--count", &format!("{target}..HEAD")])?
                .parse::<u64>()
                .map_err(|_| "its own commits did not count".to_owned())
        })?;
        usize::try_from(count_u64).map_err(|_| "its own commits did not count")?
    };
    if main_checkout {
        if seen.behind == 0 { return Ok(Done::Nothing(near)); }
        let trunk = h.branch.as_str();
        let why = if !found.paths.is_empty() { format!("it holds {}", plural(found.paths.len(), "changed file")) }
            else if seen.branch.as_deref() != Some(trunk) { seen.branch.as_ref().map_or_else(|| "it stands on a detached HEAD".to_owned(), |b| format!("it stands on branch {b}")) }
            else if outside > 0 { format!("it holds {} not on main", plural(outside, "commit")) } else { String::new() };
        if !why.is_empty() {
            if a.when == When::Release && !is_past(seen) { return Ok(Done::Nothing(near)); }
            return Err(format!("it is its repository's main checkout, which only moves forward, clean and on {trunk}, and {why}"));
        }
    }
    if a.when == When::Release && !main_checkout {
        let own = seattree::home_branch(a.settings, a.seat, top);
        let why = if !found.paths.is_empty() { plural(found.paths.len(), "changed file") } else if outside > 0 { format!("{} not on main", plural(outside, "commit")) }
            else if seen.branch.is_some() && seen.branch != own { format!("it stands on branch {}", seen.branch.as_deref().unwrap_or_default()) } else { String::new() };
        if !why.is_empty() { return Ok(if is_past(seen) { Done::Waits(why) } else { Done::Nothing(near) }); }
    }
    let clean = found.paths.is_empty() && half.is_none();
    let busy = || -> Result<(), String> {
        if let Some(other) = (a.shared)(&h.path)? { return Err(format!("{other} lives in it too")); }
        let (settled, harness) = (Instant::now() + SETTLE, (a.harness)());
        loop {
            let (work, own) = worker(a.proc_root, top, a.same_seat, &harness, a.when == When::Asked, clean)?;
            h.own.set(own);
            let Some((why, is_own)) = work else { return Ok(()) };
            if a.when != When::Start || !is_own || Instant::now() >= settled { return Err(why); }
            std::thread::sleep(LOCK_POLL);
        }
    };
    match busy() {
        // Beside a running seat a build ends by itself; one that holds the home past the limit is named to its seat.
        Err(why) if a.when == When::Release && why.starts_with(BUSY) => { let _ = is_past(seen); return Ok(Done::Held(why)); }
        other => other?,
    }
    if !(a.turn_over)() { return Ok(Done::Open); }
    taken(git, top, &target, &found.untracked)?;
    if main_checkout {
        if a.dry { return Ok(Done::Would(format!("{near} (as last fetched). A run without --dry-run would fast-forward its branch to {}", h.short))); }
        let was = Was { index: fleetd_infra::fs::read_regular(&git_dir.join("index")).map_err(|e| format!("its index does not read ({e})"))?, top: h.top.clone(), git_dir, head: head.clone(), branch: seen.branch.clone(), state_files: Vec::new() };
        let ran = git.raw(top, &["merge", "--quiet", "--ff-only", "--no-autostash", "--no-overwrite-ignore", &target], How { limit: Some(MOVE_LIMIT), ..How::default() });
        // The branch moves last: once it stands on the target the files are the target's.
        let after = Git { until: Instant::now() + MOVE_LIMIT };
        if after.word(top, &["rev-parse", "HEAD"])? == target { return Ok(Done::Forwarded(target)); }
        let why = ran.err().unwrap_or_else(|| "its branch did not move".to_owned());
        return match was.back(&head, &target, &why) {
            Ok(()) => Err(format!("its fast-forward was refused ({why})")),
            Err(back) => Err(format!("its fast-forward stopped part way ({why}), and putting it back did not end ({back})")),
        };
    }
    let must_save = !found.paths.is_empty() || (seen.branch.is_none() && outside > 0) || half.as_ref().is_some_and(|h| h.kind == HalfKind::Merge);
    let has_merge_msg = half.as_ref().is_some_and(HalfState::has_merge_msg);
    if a.dry {
        let save = if must_save { format!("save {} on a {} branch, then ", plural(found.paths.len(), "changed file"), if found.untracked.is_empty() && !has_merge_msg { "pushed" } else { "local" }) } else { String::new() };
        return Ok(Done::Would(format!("{near} (as last fetched). A run without --dry-run would {save}set it on fresh {}, detached", h.short)));
    }
    let state_files = half.as_ref().map_or_else(Vec::new, |h| h.aux_files.clone());
    let was = Was { index: fleetd_infra::fs::read_regular(&git_dir.join("index")).map_err(|e| format!("its index does not read ({e})"))?, top: h.top.clone(), git_dir, head: head.clone(), branch: seen.branch.clone(), state_files };
    let mut from = head.clone();
    if must_save {
        let snap = save(git, a, &was, &found, half.as_ref())?;
        from.clone_from(&snap.saved.sha);
        let branch = snap.saved.branch.clone();
        let kept = saved.insert(snap.saved);
        let expected_parents: Vec<&str> = match &half {
            Some(h) if h.kind == HalfKind::Merge => std::iter::once(head.as_str()).chain(h.oids.iter().map(String::as_str)).collect(),
            _ => vec![head.as_str()],
        };
        if let Some(ref staged_sha) = snap.staged_sha {
            proven_staged(git, top, staged_sha, &expected_parents, &found.paths)?;
        }
        proven(git, top, &kept.sha, &found.paths)?;
        // An untracked file or handwritten MERGE_MSG is a seat's own note, and others may read the remote: it never leaves this machine.
        if found.untracked.is_empty() && !has_merge_msg {
            match git.raw(top, &["push", "--quiet", "--no-follow-tags", &h.remote, &format!("refs/heads/{branch}:refs/heads/{branch}")], How { door: true, ..How::default() }) {
                Ok(_) => kept.pushed = true,
                Err(why) => kept.push_refused = Some(why),
            }
        } else if found.untracked.is_empty() && has_merge_msg {
            kept.local_note = Some("a merge message is in it");
        }
        // The save and the push took time: only the home that was saved is moved.
        busy()?;
        let cur_head = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(top, "HEAD")
            .map(Ok)
            .unwrap_or_else(|| git.word(top, &["rev-parse", "HEAD"]))?;
        let hold_unchanged = match (inspect_hold(git, top, &was.git_dir, a.settings, seen.behind, seen.fetched)?, &half) {
            (None, None) => true,
            (Some(Hold::Half(now_h)), Some(orig_h)) => now_h.kind == orig_h.kind && now_h.raw == orig_h.raw && now_h.aux_bytes() == orig_h.aux_bytes() && now_h.old,
            _ => false,
        };
        if !hold_unchanged || changes(git, top)? != found || cur_head != head { return Err("it changed while it was being saved".to_owned()); }
        if let Some(ref staged_sha) = snap.staged_sha {
            proven_staged(git, top, staged_sha, &expected_parents, &found.paths)?;
        }
        proven(git, top, &kept.sha, &found.paths)?;
        // The files are the snapshot's already; HEAD and the index now say so too, which makes the home clean.
        was.stand(git, &snap.index, Some(&was.index), &["update-ref", "--no-deref", "HEAD", &from, &head])?;
    }
    let moved = git.raw(top, &["checkout", "--quiet", "--detach", "--no-overwrite-ignore", &target], How { limit: Some(MOVE_LIMIT), ..How::default() })
        .and_then(|_| {
            for (name, _, _) in &was.state_files {
                let at = was.git_dir.join(name);
                if fs::symlink_metadata(&at).is_ok() {
                    fs::remove_file(&at).map_err(|e| format!("{name} did not go away after the move ({e})"))?;
                }
            }
            let after = Git { until: Instant::now() + MOVE_LIMIT };
            let left = changes(&after, top)?.paths.len();
            if left > 0 || after.word(top, &["rev-parse", "HEAD"])? != target { return Err(format!("the move left {}", plural(left, "file") + " that are not the trunk's")); }
            if inspect_hold(&after, top, &was.git_dir, a.settings, 0, true)?.is_some() { return Err("the move left git state behind".to_owned()); }
            Ok(())
        });
    match moved {
        Ok(()) => Ok(Done::Moved(target)),
        Err(why) => match was.back(&from, &target, &why) {
            Ok(()) => Err(format!("the move to main was refused ({why})")),
            Err(back) => Err(format!("the move to main stopped part way ({why}), and putting it back did not end ({back})")),
        },
    }
}

#[cfg(test)]
mod back_tests {
    use super::*;
    use fleetd_infra::trunk::fixture_git as run;

    // danger: lost-data: putting a home back takes the lock, or the staging, of another git that works in it.
    #[test]
    fn a_refused_move_leaves_another_gits_lock_and_index_and_a_killed_one_is_put_back_whole() {
        let top = std::env::temp_dir().join(format!("desk-back-{}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        fs::create_dir_all(&top).unwrap();
        let top = fs::canonicalize(&top).unwrap();
        run(&top, &["init", "-q", "-b", "main"]);
        fs::write(top.join("foo"), "file\n").unwrap();
        run(&top, &["add", "-A"]);
        run(&top, &["commit", "-qm", "from"]);
        let from = run(&top, &["rev-parse", "HEAD"]);
        run(&top, &["checkout", "-q", "-b", "next"]);
        fs::remove_file(top.join("foo")).unwrap();
        fs::create_dir(top.join("foo")).unwrap();
        fs::write(top.join("foo/bar"), "folder\n").unwrap();
        run(&top, &["add", "-A"]);
        run(&top, &["commit", "-qm", "to"]);
        let to = run(&top, &["rev-parse", "HEAD"]);
        run(&top, &["checkout", "-q", "main"]);
        let (git_dir, git) = (top.join(".git"), Git { until: Instant::now() + MOVE_LIMIT });
        let (index, lock) = (git_dir.join("index"), git_dir.join("index.lock"));
        let was = Was { top: top.clone(), git_dir, head: from.clone(), branch: Some("main".to_owned()), index: fs::read(&index).unwrap(), state_files: Vec::new() };

        // Another git holds the index when each of the two moves comes, and goes on to stage a file.
        for args in [["merge", "--quiet", "--ff-only", &to], ["checkout", "--quiet", "--detach", &to]] {
            fs::write(&lock, "theirs").unwrap();
            let why = git.raw(&top, &args, How::default()).unwrap_err();
            assert_eq!(was.back(&from, &to, &why), Ok(()), "{why}");
            assert_eq!(fs::read_to_string(&lock).unwrap(), "theirs", "the lock is its holder's");
            fs::remove_file(&lock).unwrap();
            fs::write(top.join("new"), "theirs\n").unwrap();
            run(&top, &["add", "new"]);
            assert_eq!(was.back(&from, &to, &why), Ok(()));
            assert_eq!(run(&top, &["status", "--porcelain"]), "A  new", "what they staged stays staged");
            run(&top, &["rm", "-qf", "new"]);
        }

        // Stopped half way: the files are the target's, HEAD and the index are not, and its own lock is left.
        fs::remove_file(top.join("foo")).unwrap();
        fs::create_dir(top.join("foo")).unwrap();
        fs::write(top.join("foo/bar"), "folder\n").unwrap();
        fs::write(&lock, "").unwrap();
        assert_eq!(was.back(&from, &to, &format!("git checkout {KILLED} 600s")), Ok(()));
        assert_eq!((fs::read_to_string(top.join("foo")).unwrap(), run(&top, &["status", "--porcelain", "-b"])), ("file\n".to_owned(), "## main".to_owned()));
        let _ = fs::remove_dir_all(&top);
    }

    /// already-current desk (waiting + dry refresh) must resolve refs/dirs/merge-base with 0 desk git spawns.
    #[test]
    fn desk_waiting_and_dry_refresh_when_current_spawn_zero_git() {
        let top = std::env::temp_dir().join(format!("g5-desk-nospawn-{}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        fs::create_dir_all(&top).unwrap();
        let top = fs::canonicalize(&top).unwrap();
        run(&top, &["init", "-q", "-b", "main"]);
        fs::write(top.join("a.txt"), "1\n").unwrap();
        run(&top, &["add", "a.txt"]);
        run(&top, &["commit", "-qm", "c1"]);
        run(&top, &["update-ref", "refs/remotes/origin/main", "HEAD"]);

        let settings = Map::new();
        let mut record = Map::new();
        record.insert("worktree".into(), json!(top.to_string_lossy()));
        let until = Instant::now() + Duration::from_secs(30);

        let before = DESK_GIT_EXECS.with(std::cell::Cell::get);
        assert_eq!(waiting(&settings, "test-seat", &record, &top, until).unwrap(), None);
        let said = refresh(&Ask {
            settings: &settings,
            global_dir: &top,
            seat: "test-seat",
            same_seat: &|n| n == "test-seat",
            record: &record,
            path: &top,
            proc_root: Path::new("/proc"),
            shared: &|_| Ok(None),
            harness: &Harness::default,
            turn_over: &|| true,
            when: When::Start,
            dry: true,
            until,
        });
        assert_eq!(said.state, State::Current);
        assert_eq!(DESK_GIT_EXECS.with(std::cell::Cell::get) - before, 0, "current desk waiting + dry refresh must spawn 0 desk git processes");
        let _ = fs::remove_dir_all(&top);
    }

    fn set_age(path: &Path, secs_ago: u64) {
        let past = SystemTime::now() - Duration::from_secs(secs_ago);
        let f = fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(past).unwrap();
    }

    struct MiniDesk {
        root: PathBuf,
        global: PathBuf,
        trunk: PathBuf,
        home: PathBuf,
        git_dir: PathBuf,
        record: Map<String, Value>,
        settings: Map<String, Value>,
    }

    impl MiniDesk {
        fn new(tag: &str, behind: usize) -> MiniDesk {
            let root = std::env::temp_dir().join(format!("desk-16672-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let root = fs::canonicalize(&root).unwrap();
            let (global, seed, trunk, repo, home) = (
                root.join("global"), root.join("seed"), root.join("trunk.git"), root.join("repo"), root.join("desk"),
            );
            fs::create_dir_all(&global).unwrap();
            fs::create_dir_all(&seed).unwrap();
            run(&seed, &["init", "-q", "-b", "main"]);
            fs::write(seed.join("a.txt"), "base\n").unwrap();
            fs::write(seed.join("keep.txt"), "keep\n").unwrap();
            run(&seed, &["add", "-A"]);
            run(&seed, &["commit", "-qm", "c0"]);
            run(&root, &["clone", "-q", "--bare", seed.to_str().unwrap(), trunk.to_str().unwrap()]);
            run(&root, &["clone", "-q", trunk.to_str().unwrap(), repo.to_str().unwrap()]);
            run(&repo, &["checkout", "-q", "--detach"]);
            run(&repo, &["worktree", "add", "-q", "-b", "lane/x", home.to_str().unwrap()]);
            run(&home, &["config", "user.name", "seat"]);
            run(&home, &["config", "user.email", "seat@test"]);
            // Advance trunk by `behind` commits via seed + push.
            for i in 1..=behind {
                fs::write(seed.join("a.txt"), format!("trunk {i}\n")).unwrap();
                run(&seed, &["commit", "-qam", &format!("t{i}")]);
            }
            run(&seed, &["push", "-q", trunk.to_str().unwrap(), "main:main"]);
            let git_dir = PathBuf::from(run(&home, &["rev-parse", "--absolute-git-dir"]));
            let mut record = Map::new();
            record.insert("worktree".into(), json!(home.to_string_lossy()));
            let mut settings = Map::new();
            settings.insert(seattree::LIMIT_KEY.into(), json!(2));
            MiniDesk { root, global, trunk, home, git_dir, record, settings }
        }

        fn make_staged_merge(&self, age_merge_s: u64, age_index_s: u64, add_mm: bool) -> (String, String) {
            run(&self.home, &["checkout", "-q", "-b", "side"]);
            fs::write(self.home.join("merged.txt"), "from side\n").unwrap();
            fs::write(self.home.join("both.txt"), "side version\n").unwrap();
            run(&self.home, &["add", "-A"]);
            run(&self.home, &["commit", "-qm", "side"]);
            let side = run(&self.home, &["rev-parse", "HEAD"]);
            run(&self.home, &["checkout", "-q", "lane/x"]);
            fs::write(self.home.join("both.txt"), "main version\n").unwrap();
            run(&self.home, &["add", "both.txt"]);
            run(&self.home, &["commit", "-qm", "lane"]);
            let head = run(&self.home, &["rev-parse", "HEAD"]);
            // Start a real merge that conflicts on both.txt, then resolve and stage it cleanly.
            let out = Command::new("git").arg("-C").arg(&self.home).args(["merge", "side"])
                .env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
            assert!(!out.status.success(), "expected merge conflict");
            fs::write(self.home.join("both.txt"), "merged staged\n").unwrap();
            run(&self.home, &["add", "both.txt", "merged.txt"]);
            assert!(self.git_dir.join("MERGE_HEAD").exists());
            if add_mm {
                fs::write(self.home.join("both.txt"), "hand edited\n").unwrap();
                fs::write(self.home.join("keep.txt"), "unstaged edit\n").unwrap();
            }
            set_age(&self.git_dir.join("MERGE_HEAD"), age_merge_s);
            if self.git_dir.join("MERGE_MSG").exists() { set_age(&self.git_dir.join("MERGE_MSG"), age_merge_s); }
            set_age(&self.git_dir.join("index"), age_index_s);
            (head, side)
        }

        fn ask(&self, when: When, proc_root: &Path) -> Said {
            refresh(&Ask {
                settings: &self.settings,
                global_dir: &self.global,
                seat: "s1",
                same_seat: &|n| n == "s1",
                record: &self.record,
                path: &self.home,
                proc_root,
                shared: &|_| Ok(None),
                harness: &Harness::default,
                turn_over: &|| true,
                when,
                dry: false,
                until: Instant::now() + Duration::from_secs(60),
            })
        }
    }

    impl Drop for MiniDesk {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); }
    }

    fn fake_proc(proc_root: &Path, pid: i32, cwd: &Path, comm: &str, cmdline: &[&str], seat: &str, open_file: Option<(&Path, bool)>) {
        let dir = proc_root.join(pid.to_string());
        fs::create_dir_all(dir.join("fd")).unwrap();
        fs::create_dir_all(dir.join("fdinfo")).unwrap();
        std::os::unix::fs::symlink(cwd, dir.join("cwd")).unwrap();
        std::os::unix::fs::symlink("/usr/bin/true", dir.join("exe")).unwrap();
        fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
        let mut raw = Vec::new();
        for w in cmdline { raw.extend_from_slice(w.as_bytes()); raw.push(0); }
        fs::write(dir.join("cmdline"), raw).unwrap();
        fs::write(dir.join("environ"), format!("FLEET_CHAT_NAME={seat}\0")).unwrap();
        fs::write(dir.join("stat"), format!("{pid} ({comm}) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 100 0 0\n")).unwrap();
        if let Some((target, writable)) = open_file {
            std::os::unix::fs::symlink(target, dir.join("fd/3")).unwrap();
            let flags = if writable { "02100001" } else { "02100000" };
            fs::write(dir.join("fdinfo/3"), format!("pos:\t0\nflags:\t{flags}\nmnt_id:\t1\n")).unwrap();
        }
    }

    #[test]
    fn old_staged_merge_with_mm_is_saved_with_both_parents_verified_and_moved() {
        let d = MiniDesk::new("old-merge", 5);
        let (head, side) = d.make_staged_merge(48 * 3600, 25 * 3600, true);
        // Mirror fleet-democc-codex's real desk: ORIG_HEAD + 4 MM entries + 2 intent-to-add (`git add -N`) entries.
        fs::write(d.git_dir.join("ORIG_HEAD"), format!("{head}\n")).unwrap();
        for n in 1..=3 {
            let f = format!("mm{n}.txt");
            fs::write(d.home.join(&f), format!("staged mm {n}\n")).unwrap();
            run(&d.home, &["add", &f]);
            fs::write(d.home.join(&f), format!("edited mm {n}\n")).unwrap();
        }
        for n in 1..=2 {
            let f = format!("ita{n}.txt");
            fs::write(d.home.join(&f), format!("intent {n}\n")).unwrap();
            run(&d.home, &["add", "-N", &f]);
        }
        set_age(&d.git_dir.join("MERGE_HEAD"), 48 * 3600);
        set_age(&d.git_dir.join("index"), 25 * 3600);
        let empty_proc = d.root.join("proc");
        fs::create_dir_all(&empty_proc).unwrap();

        let said = d.ask(When::Start, &empty_proc);
        assert_eq!(said.state, State::Refreshed, "old merge must be saved and moved: {}", said.line);
        assert_eq!(run(&d.home, &["rev-parse", "HEAD"]), run(&d.trunk, &["rev-parse", "main"]));
        assert!(!d.git_dir.join("MERGE_HEAD").exists(), "MERGE_HEAD must be ended after move");
        assert_eq!(run(&d.home, &["status", "--porcelain"]), "");
        assert_eq!(run(&d.home, &["rev-parse", "lane/x"]), head, "original branch must not move");

        let saved: Vec<String> = run(&d.home, &["for-each-ref", "--format=%(refname:short)", "refs/heads/desk"])
            .lines().map(str::to_owned).collect();
        assert_eq!(saved.len(), 1, "one desk branch saved locally (MERGE_MSG stays off remote): {saved:?}");
        assert!(run(&d.trunk, &["for-each-ref", "--format=%(refname:short)", "refs/heads/desk"]).is_empty(), "MERGE_MSG branch must not push to remote");
        let tip = &saved[0];
        let working_commit = run(&d.home, &["rev-parse", tip]);
        let staged_commit = run(&d.home, &["rev-parse", &format!("{tip}^")]);
        // Staged commit has BOTH parents: HEAD and MERGE_HEAD.
        assert_eq!(
            run(&d.home, &["rev-list", "--parents", "-n", "1", &staged_commit]),
            format!("{staged_commit} {head} {side}"),
            "staged merge commit must preserve both HEAD and MERGE_HEAD parents"
        );
        // Both saved trees match byte-for-byte what stood in the index and working tree (MM + intent-to-add).
        assert_eq!(run(&d.home, &["cat-file", "blob", &format!("{staged_commit}:both.txt")]), "merged staged");
        assert_eq!(run(&d.home, &["cat-file", "blob", &format!("{staged_commit}:merged.txt")]), "from side");
        assert_eq!(run(&d.home, &["cat-file", "blob", &format!("{working_commit}:both.txt")]), "hand edited");
        assert_eq!(run(&d.home, &["cat-file", "blob", &format!("{working_commit}:keep.txt")]), "unstaged edit");
        for n in 1..=3 {
            assert_eq!(run(&d.home, &["cat-file", "blob", &format!("{staged_commit}:mm{n}.txt")]), format!("staged mm {n}"));
            assert_eq!(run(&d.home, &["cat-file", "blob", &format!("{working_commit}:mm{n}.txt")]), format!("edited mm {n}"));
        }
        for n in 1..=2 {
            assert_eq!(run(&d.home, &["ls-tree", "--name-only", &staged_commit, &format!("ita{n}.txt")]), "");
            assert_eq!(run(&d.home, &["cat-file", "blob", &format!("{working_commit}:ita{n}.txt")]), format!("intent {n}"));
        }

        // Old cherry-pick at When::Asked is saved (single parent) and moved cleanly too.
        let d2 = MiniDesk::new("old-cp", 3);
        run(&d2.home, &["checkout", "-q", "-b", "cp-src"]);
        fs::write(d2.home.join("cp.txt"), "picked\n").unwrap();
        run(&d2.home, &["add", "cp.txt"]);
        run(&d2.home, &["commit", "-qm", "cp-src"]);
        let src = run(&d2.home, &["rev-parse", "HEAD"]);
        run(&d2.home, &["checkout", "-q", "lane/x"]);
        let cp_head = run(&d2.home, &["rev-parse", "HEAD"]);
        run(&d2.home, &["cherry-pick", "--no-commit", &src]);
        let _ = fs::remove_file(d2.git_dir.join("MERGE_MSG"));
        fs::write(d2.git_dir.join("CHERRY_PICK_HEAD"), format!("{src}\n")).unwrap();
        set_age(&d2.git_dir.join("CHERRY_PICK_HEAD"), 48 * 3600);
        set_age(&d2.git_dir.join("index"), 25 * 3600);
        let p2 = d2.root.join("proc");
        fs::create_dir_all(&p2).unwrap();
        let said2 = d2.ask(When::Asked, &p2);
        assert_eq!(said2.state, State::Refreshed, "old cherry-pick at Asked must save and move: {}", said2.line);
        assert!(!d2.git_dir.join("CHERRY_PICK_HEAD").exists());
        let cp_branch = run(&d2.trunk, &["for-each-ref", "--format=%(refname:short)", "refs/heads/desk"]);
        let cp_tip = run(&d2.trunk, &["rev-parse", &cp_branch]);
        assert_eq!(run(&d2.trunk, &["rev-list", "--parents", "-n", "1", &cp_tip]), format!("{cp_tip} {cp_head}"));
        assert_eq!(run(&d2.trunk, &["cat-file", "blob", &format!("{cp_tip}:cp.txt")]), "picked");
    }

    #[test]
    fn young_merge_unmerged_files_and_rebase_stay_untouched() {
        // 1. Young merge (MERGE_HEAD 48h old, but index touched 1h ago -> youngest is 1h -> young!).
        let d = MiniDesk::new("young-merge", 5);
        let (head, _) = d.make_staged_merge(48 * 3600, 3600, false);
        let empty_proc = d.root.join("proc");
        fs::create_dir_all(&empty_proc).unwrap();
        let said = d.ask(When::Start, &empty_proc);
        assert_eq!(said.state, State::Kept, "young merge must stay untouched: {}", said.line);
        assert_eq!(run(&d.home, &["rev-parse", "HEAD"]), head);
        assert!(d.git_dir.join("MERGE_HEAD").exists());

        // 2. Unreadable or future mtime counts as young.
        let now = SystemTime::now();
        let old = now - Duration::from_secs(48 * 3600);
        let future = now + Duration::from_secs(3600);
        assert!(!half_is_old(None, Some(old), None, now) && !half_is_old(Some(old), None, None, now)
            && !half_is_old(Some(future), Some(old), None, now) && !half_is_old(Some(old), Some(old), Some(None), now)
            && half_is_old(Some(old), Some(old), Some(Some(old)), now));

        // 3. Old merge (>24h) with unmerged/conflicted files must stay untouched.
        let d2 = MiniDesk::new("unmerged-old", 5);
        run(&d2.home, &["checkout", "-q", "-b", "side"]);
        fs::write(d2.home.join("a.txt"), "side\n").unwrap();
        run(&d2.home, &["commit", "-qam", "side"]);
        run(&d2.home, &["checkout", "-q", "lane/x"]);
        fs::write(d2.home.join("a.txt"), "mine\n").unwrap();
        run(&d2.home, &["commit", "-qam", "mine"]);
        let head2 = run(&d2.home, &["rev-parse", "HEAD"]);
        let out = Command::new("git").arg("-C").arg(&d2.home).args(["merge", "side"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
        assert!(!out.status.success());
        set_age(&d2.git_dir.join("MERGE_HEAD"), 48 * 3600);
        set_age(&d2.git_dir.join("index"), 48 * 3600);
        let p2 = d2.root.join("proc");
        fs::create_dir_all(&p2).unwrap();
        let said2 = d2.ask(When::Start, &p2);
        assert_eq!(said2.state, State::Kept, "unmerged files must stay untouched: {}", said2.line);
        assert_eq!(run(&d2.home, &["rev-parse", "HEAD"]), head2);
        assert!(d2.git_dir.join("MERGE_HEAD").exists());

        // 3. Old rebase (>24h) must stay untouched.
        let d3 = MiniDesk::new("old-rebase", 5);
        fs::create_dir_all(d3.git_dir.join("rebase-merge")).unwrap();
        set_age(&d3.git_dir.join("index"), 48 * 3600);
        let head3 = run(&d3.home, &["rev-parse", "HEAD"]);
        let p3 = d3.root.join("proc");
        fs::create_dir_all(&p3).unwrap();
        let said3 = d3.ask(When::Start, &p3);
        assert_eq!(said3.state, State::Kept, "rebase must stay untouched: {}", said3.line);
        assert_eq!(run(&d3.home, &["rev-parse", "HEAD"]), head3);
        assert!(d3.git_dir.join("rebase-merge").exists());
    }

    #[test]
    fn when_release_leaves_old_merge_untouched_and_names_it_with_refresh_command() {
        let d = MiniDesk::new("release-merge", 5);
        let (head, _) = d.make_staged_merge(48 * 3600, 25 * 3600, false);
        let empty_proc = d.root.join("proc");
        fs::create_dir_all(&empty_proc).unwrap();

        let said = d.ask(When::Release, &empty_proc);
        assert_eq!(said.state, State::Waits, "When::Release must wait on old merge: {}", said.line);
        assert_eq!(run(&d.home, &["rev-parse", "HEAD"]), head, "When::Release must not move a half merge");
        assert!(d.git_dir.join("MERGE_HEAD").exists(), "MERGE_HEAD must stay at When::Release");
        assert!(
            said.line.contains("your half merge of ")
                && said.line.contains("keeps you 5 commits behind: fleet seat refresh saves it on a lane and moves you"),
            "unexpected release notice: {}",
            said.line
        );
    }

    #[test]
    fn clean_home_moves_past_seat_readers_but_blocks_writers_dirty_and_other_seats() {
        // Allowed readers on a clean home: grep, rg, sed without -i, git status/diff/log.
        for (tag, comm, args) in [
            ("grep", "grep", &["grep", "base", "a.txt"][..]),
            ("rg", "rg", &["rg", "base", "a.txt"][..]),
            ("sed-ro", "sed", &["sed", "-n", "1,5p", "a.txt"][..]),
            ("git-status", "git", &["git", "status", "--porcelain"][..]),
            ("git-diff", "git", &["git", "diff", "HEAD"][..]),
            ("git-log", "git", &["git", "log", "-n", "5"][..]),
        ] {
            let d = MiniDesk::new(&format!("rd-{tag}"), 5);
            let proc_root = d.root.join("proc");
            fake_proc(&proc_root, 5001, &d.home, comm, args, "s1", Some((&d.home.join("a.txt"), false)));
            let said = d.ask(When::Start, &proc_root);
            assert_eq!(said.state, State::Refreshed, "{tag} reader on clean home must not block: {}", said.line);
            assert_eq!(run(&d.home, &["rev-parse", "HEAD"]), run(&d.trunk, &["rev-parse", "main"]));
        }

        // Blocked on a clean home: sed -i, sed -ni, git commit, reader with writable fd, other seat's grep.
        for (tag, comm, args, seat, writable) in [
            ("sed-i", "sed", &["sed", "-i", "s/a/b/", "a.txt"][..], "s1", false),
            ("sed-ni", "sed", &["sed", "-ni", "1p", "a.txt"][..], "s1", false),
            ("git-commit", "git", &["git", "commit", "-m", "x"][..], "s1", false),
            ("grep-wfd", "grep", &["grep", "base", "a.txt"][..], "s1", true),
            ("other-grep", "grep", &["grep", "base", "a.txt"][..], "other-seat", false),
        ] {
            let d = MiniDesk::new(&format!("blk-{tag}"), 5);
            let head = run(&d.home, &["rev-parse", "HEAD"]);
            let proc_root = d.root.join("proc");
            fake_proc(&proc_root, 5002, &d.home, comm, args, seat, Some((&d.home.join("a.txt"), writable)));
            let said = d.ask(When::Start, &proc_root);
            assert_eq!(said.state, State::Kept, "{tag} must STILL block: {}", said.line);
            assert_eq!(run(&d.home, &["rev-parse", "HEAD"]), head);
        }

        // Blocked on a DIRTY home: even seat-owned grep must block.
        let d = MiniDesk::new("dirty-grep", 5);
        fs::write(d.home.join("keep.txt"), "dirty\n").unwrap();
        let head = run(&d.home, &["rev-parse", "HEAD"]);
        let proc_root = d.root.join("proc");
        fake_proc(&proc_root, 5003, &d.home, "grep", &["grep", "dirty", "keep.txt"], "s1", Some((&d.home.join("keep.txt"), false)));
        let said = d.ask(When::Start, &proc_root);
        assert_eq!(said.state, State::Kept, "grep on a dirty home must STILL block: {}", said.line);
        assert_eq!(run(&d.home, &["rev-parse", "HEAD"]), head);
    }

    #[test]
    fn fresh_merge_msg_holds_old_merge_and_old_merge_msg_is_preserved_verbatim() {
        let d = MiniDesk::new("merge-msg", 5);
        let (head, _) = d.make_staged_merge(48 * 3600, 48 * 3600, false);
        let custom_msg = "Merge branch 'side' into lane/x\n\nHand-written merge rationale 12346-ABC.\n# Conflicts:\n#\tboth.txt\n";
        let msg = d.git_dir.join("MERGE_MSG");
        fs::write(&msg, custom_msg).unwrap();
        let empty_proc = d.root.join("proc");
        fs::create_dir_all(&empty_proc).unwrap();

        // Fresh MERGE_MSG (<24h) keeps the desk untouched even when MERGE_HEAD and index are 48h old.
        let young = d.ask(When::Start, &empty_proc);
        assert_eq!(young.state, State::Kept, "fresh MERGE_MSG must hold the desk: {}", young.line);
        assert_eq!(run(&d.home, &["rev-parse", "HEAD"]), head);
        assert_eq!(fs::read_to_string(&msg).unwrap(), custom_msg);

        // Once MERGE_MSG is >=24h old too, it is preserved verbatim locally and NEVER pushed to remote.
        set_age(&msg, 48 * 3600);
        let saved = d.ask(When::Start, &empty_proc);
        assert_eq!(saved.state, State::Refreshed, "old MERGE_MSG must save and move: {}", saved.line);
        assert!(saved.line.contains("not pushed (a merge message is in it)"), "{}", saved.line);
        assert!(run(&d.trunk, &["for-each-ref", "--format=%(refname:short)", "refs/heads/desk"]).is_empty(), "MERGE_MSG must never be pushed to remote");
        let branch = run(&d.home, &["for-each-ref", "--format=%(refname:short)", "refs/heads/desk"]);
        let body = run(&d.home, &["log", "-1", "--format=%B", &branch]);
        assert!(body.contains(&format!("\n\n{}", custom_msg.trim_end())), "MERGE_MSG must be preserved verbatim locally:\n{body}");

        // Adapted from @fleet-democc-codex's desk-msg.patch: a fresh handwritten MERGE_MSG with MM edits never vanishes.
        let d2 = MiniDesk::new("unique-note", 5);
        d2.make_staged_merge(48 * 3600, 25 * 3600, true);
        let unique = "handwritten conflict rationale 12346-ABC";
        let msg2 = d2.git_dir.join("MERGE_MSG");
        fs::write(&msg2, unique).unwrap();
        let p2 = d2.root.join("proc");
        fs::create_dir_all(&p2).unwrap();
        let _said = d2.ask(When::Start, &p2);
        let history = run(&d2.home, &["log", "--all", "--format=%B"]);
        let remains = fs::read_to_string(&msg2).is_ok_and(|x| x == unique);
        assert!(remains || history.contains(unique), "handwritten MERGE_MSG vanished from home and all saved commit messages");
    }

    #[test]
    fn fresh_index_lock_emits_no_waiting_hold_while_old_index_lock_does() {
        let d = MiniDesk::new("idx-lock", 5);
        run(&d.home, &["fetch", "-q", "origin"]);
        let lock = d.git_dir.join("index.lock");
        fs::write(&lock, "").unwrap();
        let until = Instant::now() + Duration::from_secs(30);

        let fresh = waiting(&d.settings, "s1", &d.record, &d.home, until).unwrap();
        assert!(fresh.and_then(|w| w.hold).is_none(), "fresh index.lock (<5m) must not emit Waiting::hold");

        set_age(&lock, 360);
        let stale = waiting(&d.settings, "s1", &d.record, &d.home, until).unwrap().and_then(|w| w.hold);
        assert!(stale.as_ref().is_some_and(|h| h.line.contains("your held index (")), "stale index.lock (>=5m) must emit Waiting::hold: {stale:?}");
    }

    #[test]
    fn slow_repo_past_age_limit_triggers_refresh_and_waiting_within_commit_limit() {
        let make_aged = |tag: &str, age_secs: u64| -> MiniDesk {
            let mut d = MiniDesk::new(tag, 0);
            d.settings.insert(seattree::LIMIT_KEY.into(), json!(200));
            let seed = d.root.join("seed");
            let ts = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs().saturating_sub(age_secs);
            let date = format!("{ts} +0000");
            fs::write(seed.join("a.txt"), format!("aged {age_secs}\n")).unwrap();
            let out = Command::new("git").arg("-C").arg(&seed)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qam", "aged"])
                .env("GIT_AUTHOR_DATE", &date).env("GIT_COMMITTER_DATE", &date)
                .env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            run(&seed, &["push", "-q", d.trunk.to_str().unwrap(), "main:main"]);
            run(&d.home, &["fetch", "-q", "origin"]);
            d.record.insert("worktree".into(), json!(d.home.to_string_lossy()));
            d
        };
        let until = Instant::now() + Duration::from_secs(30);

        // Young commit (1h old, 1 behind <= 200): stays within limit.
        let young = make_aged("age-young", 3600);
        let p_young = young.root.join("proc");
        fs::create_dir_all(&p_young).unwrap();
        assert_eq!(young.ask(When::Start, &p_young).state, State::Current, "1h-old commit within commit limit stays Current");
        assert_eq!(waiting(&young.settings, "s1", &young.record, &young.home, until).unwrap(), None, "1h-old commit within commit limit is not waiting");

        // Old commit (25h old, 1 behind <= 200): past age limit at Start, Release, and waiting().
        let old_start = make_aged("age-old-start", 25 * 3600);
        let p_old = old_start.root.join("proc");
        fs::create_dir_all(&p_old).unwrap();
        let said_start = old_start.ask(When::Start, &p_old);
        assert_eq!(said_start.state, State::Refreshed, "25h-old commit must refresh at Start even when behind <= limit: {}", said_start.line);
        assert_eq!(run(&old_start.home, &["rev-parse", "HEAD"]), run(&old_start.trunk, &["rev-parse", "main"]));

        let old_rel = make_aged("age-old-rel", 25 * 3600);
        let p_rel = old_rel.root.join("proc");
        fs::create_dir_all(&p_rel).unwrap();
        let said_rel = old_rel.ask(When::Release, &p_rel);
        assert_eq!(said_rel.state, State::Waits, "25h-old branch desk must Wait at Release even when behind <= limit: {}", said_rel.line);
        assert!(said_rel.line.contains("it stands on branch lane/x"), "{}", said_rel.line);
        let got_wait = waiting(&old_rel.settings, "s1", &old_rel.record, &old_rel.home, until).unwrap();
        assert!(got_wait.as_ref().is_some_and(|w| w.behind == 1 && w.why.as_deref() == Some("it stands on branch lane/x")), "25h-old desk must be reported by waiting() with branch reason: {got_wait:?}");
    }

    #[test]
    fn renamed_seat_pre_rename_env_does_not_self_block_desk_refresh() {
        let d = MiniDesk::new("renamed-worker", 5);
        run(&d.home, &["checkout", "-q", "--detach"]);
        let proc_root = d.root.join("proc");
        let outside_script = d.root.join("asked.py");
        fs::write(&outside_script, "# waiter\n").unwrap();
        let script = outside_script.to_string_lossy().into_owned();
        // Child python3 waiter (ppid=6002) under bash (pid=6002, ppid=6001) under harness (pid=6001), all carrying old name.
        fake_proc(&proc_root, 6001, &d.home, "claude", &["claude"], "old-name", None);
        fake_proc(&proc_root, 6002, &d.home, "bash", &["bash", "-c", "python3 asked.py"], "old-name", None);
        fs::write(proc_root.join("6002/stat"), "6002 (bash) S 6001 6002 6002 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 10\n").unwrap();
        fake_proc(&proc_root, 6003, &d.home, "python3", &["python3", "-I", &script], "old-name", None);
        fs::write(proc_root.join("6003/stat"), "6003 (python3) S 6002 6002 6002 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 10\n").unwrap();

        let harness = Harness { mains: vec![6001], helpers: vec![] };
        // Without rename recognition (same_seat only matches current name), the old-name bash self-blocks.
        let (blocked, _) = worker(&proc_root, &d.home, &|n| n == "new-name", &harness, false, true).unwrap();
        assert!(blocked.as_ref().is_some_and(|(w, is_own)| w.contains("of old-name") && !is_own), "{blocked:?}");

        // With rename recognition (same_seat matches current or prior name), Release is unblocked.
        let same = |n: &str| n == "new-name" || n == "old-name";
        let (clear, _) = worker(&proc_root, &d.home, &same, &harness, false, true).unwrap();
        assert_eq!(clear, None, "renamed seat's own outside waiter must not block Release");

        // An actual working command (cargo with an open file in the home, started well after the harness) of the
        // renamed seat STILL blocks Release (with is_own=true), and is excused on Asked (manual fleet seat refresh).
        let open_in_home = d.home.join("a.txt");
        fake_proc(&proc_root, 6004, &d.home, "cargo", &["cargo", "test"], "old-name", Some((&open_in_home, true)));
        fs::write(proc_root.join("6004/stat"), "6004 (cargo) S 6001 6004 6004 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 10000 0 0\n").unwrap();
        let (rel_busy, _) = worker(&proc_root, &d.home, &same, &harness, false, true).unwrap();
        assert!(rel_busy.as_ref().is_some_and(|(w, is_own)| w.contains("cargo of old-name") && *is_own), "{rel_busy:?}");
        let (asked_ok, _) = worker(&proc_root, &d.home, &same, &harness, true, true).unwrap();
        assert_eq!(asked_ok, None, "manual fleet seat refresh must excuse renamed seat's own process");

        // A truly different seat's process still blocks both Release and Asked (with is_own=false).
        fake_proc(&proc_root, 6005, &d.home, "python3", &["python3", "-I", &script], "other-seat", None);
        fs::write(proc_root.join("6005/stat"), "6005 (python3) S 1 6005 6005 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 10000 0 0\n").unwrap();
        let (other_asked, _) = worker(&proc_root, &d.home, &same, &harness, true, true).unwrap();
        assert!(other_asked.as_ref().is_some_and(|(w, is_own)| w.contains("of other-seat") && !is_own), "{other_asked:?}");
    }
}
