//! Not here yet: `todos.capture` (a task tool's todos.json and its room post), `firelog.followed` and
//! `fabbind.observe` (the rung's other two writes).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

use fleetd_infra::crypto;
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::shell::{self, normpath};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};

use super::{
    locked, py_int, py_str, py_truthy, read_counters, session_dir, stamp_of, truthy,
    write_counters, write_counters_checked,
};
#[cfg(test)]
use super::{read, write};

/// `record.LOG_MAX`: an edit log past this rotates to `.1`.
const LOG_MAX: u64 = 1024 * 1024;
/// `record.HASH_WINDOW`: the loop-thrash lookback.
const HASH_WINDOW: usize = 8;
/// `fleetd.seats.state.CALL_EDGES`: the counters' call-edge schema.
const CALL_EDGES: i64 = 2;
pub const APPLIED: &str = "fx-applied";
/// How many marks [`APPLIED`] keeps.
const APPLIED_WINDOW: usize = 8;
/// `record._loop_event`: the friction edges kept.
const LOOP_EVENTS_KEEP: usize = 128;

pub(super) const CLI_NAMES: &[&str] = &["fleet", "fab"];
const PASSIVE: &[&str] = &["Read", "Grep", "Glob"];
pub(super) const EDITS: &[&str] = &["Edit", "Write", "NotebookEdit", "MultiEdit"];
const FORWARD: &[&str] = &[
    "Edit", "Write", "NotebookEdit", "MultiEdit", "Agent", "Task", "TodoWrite", "TaskCreate", "TaskUpdate",
    "TaskUpdateTODO",
];
const DIRTYING: &[&str] = &["Edit", "Write", "NotebookEdit", "MultiEdit", "Bash"];
pub(super) const GIT_OPT_WITH_ARG: &[&str] =
    &["-c", "-C", "--git-dir", "--work-tree", "--namespace", "--super-prefix", "--config-env"];
/// `record.STUCK_RE`'s literal alternatives, matched case-blind (`rate.?limit` is read apart).
const STUCK: &[&str] = &[
    "api error",
    "temporarily limiting",
    "temporarily unavailable",
    "internal server error",
    "server error",
    "invalid_grant",
    "token_revoked",
    "not authenticated",
    "unauthorized",
    "login required",
    "permission denied",
    "command not found",
    "no such file or directory",
];

/// What a record reads besides the call: the global dir, the effective settings and the host's home (`~`).
pub struct Env<'a> {
    pub global_dir: &'a Path,
    /// The front's state root (`HooksDuty::at_state_root`, the client's socket's grandparent; the global dir until the
    /// composition names it): where a fold's score is kept beside the kept client's (crate::powercompact::settle_score).
    pub state_root: &'a Path,
    pub settings: &'a BTreeMap<String, Value>,
    pub home: Option<&'a str>,
}

impl Env<'_> {
    fn setting(&self, key: &str) -> Option<&Value> {
        self.settings.get(key)
    }

    fn seconds(&self, key: &str, default: f64) -> f64 {
        self.setting(key).and_then(Value::as_f64).filter(|f| f.is_finite()).unwrap_or(default)
    }

    pub(super) fn resolved_home(&self) -> Option<std::borrow::Cow<'_, str>> {
        self.home
            .filter(|h| !h.is_empty())
            .map(std::borrow::Cow::Borrowed)
            .or_else(|| std::env::var("HOME").ok().filter(|h| !h.is_empty()).map(std::borrow::Cow::Owned))
    }
}

/// Python `str(event.get(key) or "")`.
pub(super) fn field(map: &Map<String, Value>, key: &str) -> String {
    map.get(key).filter(|v| truthy(v)).map(py_str).unwrap_or_default()
}

// Per thread, not per process: libtest runs fleetd-hooks unit tests in parallel, so sibling
// settle::record tests must not inflate or zero another test's exact shell_read/rtext_dump counts.
#[cfg(test)]
thread_local! {
    static TEST_SHELL_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_RTEXT_DUMPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn test_take_counts() -> (usize, usize) {
    (
        TEST_SHELL_READS.with(|c| c.replace(0)),
        TEST_RTEXT_DUMPS.with(|c| c.replace(0)),
    )
}

/// `record._commands`: the local commands the shell reader sees, `judge.max_depth` deep.
pub(super) fn commands(env: &Env<'_>, cmd: &str) -> Vec<shell::Command> {
    #[cfg(test)]
    TEST_SHELL_READS.with(|c| c.set(c.get() + 1));
    let depth = env.setting("judge.max_depth").and_then(Value::as_u64).unwrap_or(4) as usize;
    shell::read(cmd, None, &BTreeMap::new(), depth).commands.into_iter().filter(|c| c.origin != "remote").collect()
}

pub(super) fn cached_commands<'a>(
    env: &Env<'_>,
    cmd: &str,
    cache: &'a mut Option<Vec<shell::Command>>,
) -> &'a [shell::Command] {
    cache.get_or_insert_with(|| commands(env, cmd)).as_slice()
}

fn norm_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(256));
    for (i, part) in s.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

fn words(c: &shell::Command) -> Vec<&str> {
    c.args().iter().map(|w| w.text.as_str()).collect()
}

/// A git command's subcommand: its first word past the global options (`-C DIR`, `-c K=V`, ...).
fn git_sub<'a>(words: &[&'a str]) -> Option<&'a str> {
    git_sub_at(words).map(|at| words[at])
}

/// Where a git command's subcommand sits among its words ([`git_sub`]); the grep hint reads the words after it
/// (crate::pa_hint).
pub(crate) fn git_sub_at(words: &[&str]) -> Option<usize> {
    let mut i = 0;
    while i < words.len() {
        if GIT_OPT_WITH_ARG.contains(&words[i]) {
            i += 2;
        } else if words[i].starts_with('-') {
            i += 1;
        } else {
            return Some(i);
        }
    }
    None
}

/// `record.git_commit`: the line RUNS `git commit` (not `--dry-run`), never the word anywhere in its text.
fn git_commit(env: &Env<'_>, cmd: &str, cache: &mut Option<Vec<shell::Command>>) -> bool {
    if !cmd.contains("commit") {
        return false;
    }
    cached_commands(env, cmd, cache).iter().filter(|c| c.program() == "git").any(|c| {
        let words = words(c);
        git_sub(&words) == Some("commit") && !words.contains(&"--dry-run")
    })
}

/// What the seat's tool mix counts of one call (fleetd_seats::toolmix): it ran the configured assistant's `pa`
/// (`assistant.command` in a shell line, or its MCP tool), and it ran a plain text-search read (`grep`, `egrep`,
/// `fgrep`, `rg`, `git grep`, `sed -n`). A line may be both. Read from the commands the shell reader sees (wrappers such
/// as `timeout` and `xargs` unwrapped), never the words anywhere in the text, and parsed only when the text names one
/// of them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mix {
    pub pa: bool,
    pub grep: bool,
}

const SEARCHES: &[&str] = &["grep", "egrep", "fgrep", "rg"];
/// The commands a hub-cost trap wrapper hides (crate::hubcost::trap_operand): `bash <trap_root>/.state/hub-cost/scripts/
/// <id>.sh '<cmd>'` runs `<cmd>` through the script's `eval "$1"`, so the seat-tools counter reads that operand as a
/// command line of its own. The wrappers live under the hook chain's state root (`<global>/.state/hooks`), never the
/// front's (`env.state_root`), and are swept once the call ends, so the folder decides, not the file. A script
/// anywhere else runs its operand as data. Bounded: one payload level per wrapper, at most `depth` deep.
fn trap_commands(env: &Env<'_>, commands: &[shell::Command], depth: usize) -> Vec<shell::Command> {
    if depth == 0 {
        return Vec::new();
    }
    let trap_root = crate::hubcost::trap_root(env.global_dir);
    let mut out = Vec::new();
    for c in commands {
        let Some(payload) = crate::hubcost::trap_operand(&trap_root, c).filter(|w| !w.is_empty()) else {
            continue;
        };
        let inner = shell::read(payload, None, &BTreeMap::new(), depth - 1);
        let inner_commands: Vec<shell::Command> =
            inner.commands.into_iter().filter(|c| c.origin != "remote").collect();
        out.extend(trap_commands(env, &inner_commands, depth - 1));
        out.extend(inner_commands);
    }
    out
}

fn mix(env: &Env<'_>, tool: &str, cmd: &str, cache: &mut Option<Vec<shell::Command>>) -> Mix {
    // `assistant.command`: the configured call's words — binary first, its counted subcommand second.
    let assistant: Vec<String> = env
        .setting("assistant.command")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    let program = assistant.first().map(String::as_str);
    let sub = assistant.get(1).map(String::as_str);
    if let Some(program) = program {
        let mcp_prefix = format!("mcp__{program}__");
        if tool.starts_with(&mcp_prefix) {
            return Mix { pa: true, grep: false };
        }
    }
    let maybe_pa = program.is_some_and(|p| cmd.contains(p));
    let maybe_grep = cmd.contains("grep") || cmd.contains("rg") || cmd.contains("sed");
    if tool != "Bash" || !(maybe_pa || maybe_grep) {
        return Mix::default();
    }
    let commands = cached_commands(env, cmd, cache);
    let wrapped = trap_commands(env, commands, 4);
    let all = commands.iter().chain(wrapped.iter());
    let pa = maybe_pa
        && program.is_some()
        && all.clone().any(|c| {
            c.program() == program.unwrap()
                && match sub {
                    Some(sub) => words(c).into_iter().find(|w| !w.starts_with('-')) == Some(sub),
                    None => true,
                }
        });
    let grep = maybe_grep
        && all.clone().any(|c| {
            let words = words(c);
            match c.program() {
                p if SEARCHES.contains(&p) => true,
                "git" => git_sub(&words) == Some("grep"),
                "sed" => words.iter().any(|w| {
                    matches!(*w, "--quiet" | "--silent") || (w.starts_with('-') && !w.starts_with("--") && w[1..].contains('n'))
                }),
                _ => false,
            }
        });
    Mix { pa, grep }
}

/// The seat-tools settings (fleetd_seats::toolmix), each at its named default.
pub fn toolmix_knobs(_env: &Env<'_>) -> fleetd_seats::toolmix::Knobs {
    fleetd_seats::toolmix::Knobs::new(None, None, None)
}

/// `record.COORD_WRITES`: a fleet WRITE verb (`premise`, any of its subverbs).
pub(super) fn coord_write(verb: &str, sub: Option<&str>) -> bool {
    let subs: &[&str] = match verb {
        "premise" => return true,
        "chat" => &["post", "dm", "reply", "react", "claim"],
        "task" => &["add", "claim", "release", "handoff", "update", "close", "comment", "standdown", "takeover"],
        "store" => &[
            "add", "revise", "supersede", "retire", "retract", "rescope", "keywords", "gates", "gloss", "evidence",
            "confirm", "reject", "xrev-clear", "demote", "share",
        ],
        "dispatch" => &["send", "add", "verdict", "verify", "cancel", "rebind", "retip", "hold", "release", "attach-task"],
        "reflex" => &["add", "retire", "rescope"],
        _ => return false,
    };
    sub.is_some_and(|s| subs.contains(&s))
}

/// `record.coordination_write`: the line runs a fleet write verb.
fn coordination_write(env: &Env<'_>, cmd: &str, cache: &mut Option<Vec<shell::Command>>) -> bool {
    if !CLI_NAMES.iter().any(|w| cmd.contains(w)) {
        return false;
    }
    cached_commands(env, cmd, cache).iter().filter(|c| CLI_NAMES.contains(&c.program())).any(|c| {
        let words = words(c);
        !words.is_empty() && coord_write(words[0], words.get(1).copied())
    })
}

const LOOP_REARM_VERBS: &[&str] = &[
    "chat wait",
    "chat read",
    "chat pending",
    "dispatch list --mine",
];

/// `record.rearm_only`: every simple command is a designed re-arm or poll verb, so
/// re-running the line is no loop.
fn rearm_only(env: &Env<'_>, cmd: &str, cache: &mut Option<Vec<shell::Command>>) -> bool {
    if !CLI_NAMES.iter().any(|w| cmd.contains(w)) {
        return false;
    }
    let entries: Vec<Vec<&str>> = LOOP_REARM_VERBS
        .iter()
        .map(|e| e.split_whitespace().collect::<Vec<_>>())
        .collect();
    let commands = cached_commands(env, cmd, cache);
    if commands.is_empty() {
        return false;
    }
    commands.iter().all(|c| {
        let args = words(c);
        CLI_NAMES.contains(&c.program())
            && entries.iter().any(|e| {
                let verbs: Vec<&str> = e.iter().copied().filter(|w| !w.starts_with('-')).collect();
                args.len() >= verbs.len()
                    && args[..verbs.len()] == verbs[..]
                    && e.iter().copied().filter(|w| w.starts_with('-')).all(|f| {
                        args.iter().any(|a| *a == f || a.strip_prefix(f).is_some_and(|r| r.starts_with('=')))
                    })
            })
    })
}

/// `record._probe_due`, claimed: a commit asks again at once; else once per `record.dirty_probe_s` per session.
fn probe_due(c: Option<&PyJson>, is_commit: bool, window: f64) -> bool {
    is_commit
        || c.and_then(|doc| match doc.get("last-dirty-probe-at") {
            Some(PyJson::Float(f)) => Some(*f),
            Some(PyJson::Int(d)) => d.parse().ok(),
            _ => None,
        })
        .is_none_or(|last| now() - last >= window)
}

thread_local! {
    static RECORD_GIT_BIN: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Maximum worktrees kept in the process-wide `git_dirty` cache; past this the oldest entry is evicted.
const WORKTREE_DIRTY_CACHE_MAX: usize = 512;
/// Upper bound (seconds) on reusing an unmutated worktree's cached `git_dirty` answer for read-only Bash calls.
const READONLY_DIRTY_CACHE_MAX_S: f64 = 300.0;
/// Maximum bytes read from `.git` pointer, `HEAD`, or `commondir` when building [`GitStatKey`].
const GIT_META_READ_MAX: u64 = 16 * 1024;

const READONLY_PROGRAMS: &[&str] = &[
    "cd", "pwd", "ls", "ll", "la", "cat", "head", "tail", "wc", "stat", "file", "readlink", "realpath", "echo",
    "printf", "true", "false", "test", "[", "grep", "egrep", "fgrep", "rg", "ag", "ack", "which", "type",
    "basename", "dirname", "cut", "tr", "uniq", "diff", "cmp", "comm", "jq", "ps", "pgrep", "df", "du", "free",
    "uptime", "uname", "id", "whoami", "date", "printenv", "ss", "journalctl", "lsblk", "lscpu", "nproc",
    "sha256sum", "sha1sum", "md5sum", "nl", "tac", "rev", "seq", "strings", "nm", "readelf", "ldd", "sleep",
];
const READONLY_GIT_SUBS: &[&str] = &[
    "status", "log", "diff", "show", "rev-parse", "rev-list", "grep", "ls-files", "ls-tree", "cat-file",
    "for-each-ref", "show-ref", "merge-base", "merge-tree", "symbolic-ref", "describe", "shortlog", "blame",
    "reflog", "check-ignore", "check-attr", "diff-tree", "diff-index", "diff-files", "count-objects", "name-rev",
    "version", "ls-remote",
];
const READONLY_FLEET_SUBS: &[&str] = &[
    "q", "chat", "dm", "task", "hooks", "status", "now", "capacity", "settings", "store", "decide", "meld", "health",
    "pieces", "version", "--help", "-h",
];
const READONLY_FAB_SUBS: &[&str] = &["status", "job", "jobs", "task", "queue", "nodes", "version", "--help", "-h"];
const READONLY_ASSISTANT_SUBS: &[&str] = &[
    "def", "refs", "grep", "read", "check", "scan", "seam", "--guide", "--help", "-h",
];
const READONLY_WRAPPERS: &[&str] = &["timeout", "env", "nice", "time", "command"];

/// Stat fingerprint of a worktree's `.git/index`, `HEAD`, resolved ref (or `packed-refs`), worktree root directory,
/// and `HEAD` contents. Staging, commit, checkout, branch switch, or root-level file create/delete moves it at once.
#[derive(Clone, PartialEq, Eq)]
struct GitStatKey {
    index: FileStamp,
    head: FileStamp,
    tip: FileStamp,
    root_dir: FileStamp,
    head_bytes: Vec<u8>,
}

/// Cache key: normalized worktree root + optional custom git binary override (keeps test shims isolated).
type WorktreeCacheKey = (String, Option<PathBuf>);

struct WorktreeDirtyEntry {
    stat_key: GitStatKey,
    dirty: bool,
    probed_at: Instant,
    possibly_mutated: bool,
}

struct WorktreeDirtyFlight {
    stat_key: GitStatKey,
    /// The worktree's own mutation mark when the probe began ([`worktree_root_gen`]): a caller whose root was marked
    /// since never joins it.
    gen_before: u64,
    outcome: Mutex<Option<Option<bool>>>,
    done: Condvar,
    #[cfg(test)]
    waiters: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
fn worktree_dirty_waiters_cv() -> &'static (Mutex<()>, Condvar) {
    static WAITER_CV: OnceLock<(Mutex<()>, Condvar)> = OnceLock::new();
    WAITER_CV.get_or_init(|| (Mutex::new(()), Condvar::new()))
}

#[cfg(test)]
fn wait_for_dirty_flight_waiters(cache_root: &str, git_bin: &Path, want: usize) {
    let key: WorktreeCacheKey = (cache_root.to_string(), Some(git_bin.to_path_buf()));
    let (mu, cv) = worktree_dirty_waiters_cv();
    let mut guard = mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let cur = worktree_dirty_inflight()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .map_or(0, |f| f.waiters.load(Ordering::Acquire));
        if cur >= want {
            return;
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            panic!("timed out waiting for {want} dirty-probe waiters (saw {cur})");
        };
        if rem.is_zero() {
            panic!("timed out waiting for {want} dirty-probe waiters (saw {cur})");
        }
        let (g, _) = cv.wait_timeout(guard, rem).unwrap_or_else(std::sync::PoisonError::into_inner);
        guard = g;
    }
}

static WORKTREE_MUTATION_GEN: AtomicU64 = AtomicU64::new(0);

/// Each worktree root's latest mutation mark: the value of [`WORKTREE_MUTATION_GEN`] its last `mark_worktree_mutated`
/// took, so marks are unique and only ever grow. A dirty probe's flight is joined only at the same mark of the same root
/// (the scope `mark_worktree_mutated` invalidates cache entries in), so a mutation in another worktree never splits one
/// worktree's coalesced probe. Bounded at [`WORKTREE_DIRTY_CACHE_MAX`] roots, the oldest mark dropped first. A dropped
/// root reads 0 again, so dropping its mark also unlinks its in-flight probes (under this lock, before any caller can read
/// the 0): a flight begun before the dropped root's last mutation is never joined, and one begun after it recorded that
/// mark, which 0 never matches. A drop touches only the dropped root's flights and can only make a caller probe on its own.
fn worktree_root_gens() -> &'static Mutex<BTreeMap<String, u64>> {
    static GENS: OnceLock<Mutex<BTreeMap<String, u64>>> = OnceLock::new();
    GENS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn worktree_root_gen(cache_root: &str) -> u64 {
    worktree_root_gens().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(cache_root).copied().unwrap_or(0)
}

fn worktree_dirty_cache() -> &'static Mutex<BTreeMap<WorktreeCacheKey, WorktreeDirtyEntry>> {
    static CACHE: OnceLock<Mutex<BTreeMap<WorktreeCacheKey, WorktreeDirtyEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "hooks.settle.worktree_dirty_cache",
                "settle/record.rs:WORKTREE_DIRTY_CACHE",
                "bounded per-worktree git_dirty cache",
            )
            .bound(WORKTREE_DIRTY_CACHE_MAX);
            let Some(cache) = CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(cache, |r, map| {
                let bytes: u64 = map
                    .iter()
                    .map(|((root, bin), e)| {
                        160 + root.capacity() as u64
                            + bin.as_ref().map_or(0, |b| b.as_os_str().len() as u64)
                            + e.stat_key.head_bytes.capacity() as u64
                    })
                    .sum();
                r.entries(map.len()).bytes(bytes).estimate()
            })])
        });
        Mutex::new(BTreeMap::new())
    })
}

fn worktree_dirty_inflight() -> &'static Mutex<BTreeMap<WorktreeCacheKey, Arc<WorktreeDirtyFlight>>> {
    static INFLIGHT: OnceLock<Mutex<BTreeMap<WorktreeCacheKey, Arc<WorktreeDirtyFlight>>>> = OnceLock::new();
    INFLIGHT.get_or_init(|| Mutex::new(BTreeMap::new()))
}

struct FlightLeader {
    key: WorktreeCacheKey,
    flight: Arc<WorktreeDirtyFlight>,
    published: bool,
}

impl FlightLeader {
    fn finish(mut self, dirty: Option<bool>) {
        {
            let mut inflight = worktree_dirty_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if inflight.get(&self.key).is_some_and(|cur| Arc::ptr_eq(cur, &self.flight)) {
                inflight.remove(&self.key);
            }
        }
        *self.flight.outcome.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(dirty);
        self.flight.done.notify_all();
        self.published = true;
    }
}

impl Drop for FlightLeader {
    fn drop(&mut self) {
        if !self.published {
            {
                let mut inflight = worktree_dirty_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if inflight.get(&self.key).is_some_and(|cur| Arc::ptr_eq(cur, &self.flight)) {
                    inflight.remove(&self.key);
                }
            }
            *self.flight.outcome.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(None);
            self.flight.done.notify_all();
        }
    }
}

fn lookup_worktree_dirty_cache(
    cache_key: &WorktreeCacheKey,
    current_stat: &GitStatKey,
    window: f64,
    readonly: bool,
    edit_tool: bool,
) -> Option<bool> {
    let guard = worktree_dirty_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = guard.get(cache_key).filter(|e| &e.stat_key == current_stat)?;
    let age = entry.probed_at.elapsed().as_secs_f64();
    // Read-only commands reuse an unmutated worktree's git status up to 10x the dirty probe window, capped at READONLY_DIRTY_CACHE_MAX_S.
    const READONLY_DIRTY_WINDOW_SCALE: f64 = 10.0;
    let readonly_ttl = window.max((window * READONLY_DIRTY_WINDOW_SCALE).min(READONLY_DIRTY_CACHE_MAX_S));
    if readonly && !entry.possibly_mutated && age < readonly_ttl {
        return Some(entry.dirty);
    }
    if age < window && !(edit_tool && !entry.dirty) {
        return Some(entry.dirty);
    }
    None
}

fn current_git_bin_key() -> Option<PathBuf> {
    RECORD_GIT_BIN.with(|slot| slot.borrow().clone())
}

/// The one workspace stamp ([`FileStamp`]) of `m`: dev, ino, len, mtime and ctime all carried, so a
/// rewrite inside one mtime tick still moves it.
fn meta_stamp(m: &fs::Metadata) -> FileStamp {
    FileStamp::from_meta(m)
}

/// Stamp a regular file without following symlinks: `Some(stamp)` if regular, `Some(default)` if missing,
/// `None` (fail closed) on symlinks, non-regular files, or other I/O errors.
fn stamp_optional_regular(path: &Path) -> Option<FileStamp> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => Some(meta_stamp(&m)),
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(FileStamp::default()),
        Err(_) => None,
    }
}

/// Resolve a worktree's `.git` directory without following symlinks (fail-closed `None` on symlinks or unreadable files).
fn git_dir_no_follow(worktree: &Path) -> Option<PathBuf> {
    let dot = worktree.join(".git");
    let dot_meta = fs::symlink_metadata(&dot).ok()?;
    if dot_meta.file_type().is_dir() {
        return Some(dot);
    }
    if !dot_meta.file_type().is_file() {
        return None;
    }
    let (bytes, cut) = fleetd_infra::fs::read_no_follow(&dot, GIT_META_READ_MAX, false).ok()?;
    if cut {
        return None;
    }
    let text = std::str::from_utf8(&bytes).ok()?;
    let named = text.lines().find_map(|l| l.strip_prefix("gitdir:")).map(str::trim).filter(|s| !s.is_empty())?;
    let resolved = if Path::new(named).is_absolute() { PathBuf::from(named) } else { worktree.join(named) };
    let dir_meta = fs::symlink_metadata(&resolved).ok()?;
    dir_meta.file_type().is_dir().then_some(resolved)
}

fn git_stat_key(worktree: &Path) -> Option<GitStatKey> {
    let root_meta = fs::symlink_metadata(worktree).ok()?;
    if !root_meta.file_type().is_dir() {
        return None;
    }
    let root_dir = meta_stamp(&root_meta);
    let dir = git_dir_no_follow(worktree)?;
    let head_path = dir.join("HEAD");
    let head_meta = fs::symlink_metadata(&head_path).ok()?;
    if !head_meta.file_type().is_file() {
        return None;
    }
    let head = meta_stamp(&head_meta);
    let (head_bytes, head_cut) = fleetd_infra::fs::read_no_follow(&head_path, GIT_META_READ_MAX, false).ok()?;
    if head_cut {
        return None;
    }
    let head_text = std::str::from_utf8(&head_bytes).ok()?;
    let commondir_path = dir.join("commondir");
    let common = match fs::symlink_metadata(&commondir_path) {
        Ok(m) if m.file_type().is_file() => {
            let (bytes, cut) = fleetd_infra::fs::read_no_follow(&commondir_path, GIT_META_READ_MAX, false).ok()?;
            if cut {
                return None;
            }
            let raw = std::str::from_utf8(&bytes).ok()?.trim();
            if raw.is_empty() {
                return None;
            }
            let resolved = if Path::new(raw).is_absolute() { PathBuf::from(raw) } else { dir.join(raw) };
            if !fs::symlink_metadata(&resolved).ok()?.file_type().is_dir() {
                return None;
            }
            resolved
        }
        Ok(_) => return None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => dir.clone(),
        Err(_) => return None,
    };
    if common.join("reftable").exists() {
        return None;
    }
    let tip = match head_text.trim().strip_prefix("ref:").map(str::trim) {
        Some(named) => {
            if !named.starts_with("refs/") || named.contains("..") || named.contains('\0') {
                return None;
            }
            let ref_path = common.join(named);
            match fs::symlink_metadata(&ref_path) {
                Ok(m) if m.file_type().is_file() => meta_stamp(&m),
                Ok(_) => return None,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    stamp_optional_regular(&common.join("packed-refs"))?
                }
                Err(_) => return None,
            }
        }
        None => FileStamp::default(),
    };
    let index = stamp_optional_regular(&dir.join("index"))?;
    Some(GitStatKey { index, head, tip, root_dir, head_bytes })
}

fn readonly_redirect(op: &str, target: &shell::Word) -> bool {
    if !op.contains('>') {
        return true;
    }
    if target.dynamic {
        return false;
    }
    if target.text == "/dev/null" {
        return true;
    }
    op.contains(">&") && matches!(target.text.as_str(), "1" | "2" | "-")
}

fn git_sub_static_at(args: &[shell::Word]) -> Option<(&str, usize)> {
    let mut i = 0;
    while i < args.len() {
        let w = &args[i];
        if w.dynamic {
            return None;
        }
        let t = w.text.as_str();
        if t.starts_with("-c") || t == "--config-env" || t.starts_with("--config-env=") {
            return None;
        }
        if GIT_OPT_WITH_ARG.contains(&t) {
            i += 2;
        } else if t.starts_with('-') {
            i += 1;
        } else {
            return Some((t, i));
        }
    }
    None
}

fn readonly_git_command(args: &[shell::Word]) -> bool {
    let Some((sub, idx)) = git_sub_static_at(args) else {
        return false;
    };
    if READONLY_GIT_SUBS.contains(&sub) {
        return true;
    }
    let rest = &args[idx + 1..];
    if rest.iter().any(|w| w.dynamic) {
        return false;
    }
    match sub {
        "branch" => {
            // Read-only only for explicit query flags with no write/delete/rename/copy/upstream flags or positional creation args.
            !rest.is_empty()
                && rest.iter().all(|w| {
                    matches!(
                        w.text.as_str(),
                        "--show-current" | "--list" | "-l" | "-a" | "--all" | "-r" | "--remotes" | "-v" | "-vv" | "--verbose" | "--merged" | "--no-merged"
                    )
                })
        }
        "remote" => {
            rest.is_empty()
                || matches!(rest[0].text.as_str(), "-v" | "--verbose" | "get-url" | "show")
        }
        "worktree" => rest.first().is_some_and(|w| w.text == "list"),
        _ => false,
    }
}

fn readonly_sort(args: &[shell::Word]) -> bool {
    args.iter().all(|w| {
        !w.dynamic
            && w.text != "-o"
            && !w.text.starts_with("-o")
            && w.text != "--output"
            && !w.text.starts_with("--output=")
    })
}

fn readonly_command(c: &shell::Command, assistant_prog: Option<&str>, assistant_sub: Option<&str>) -> bool {
    if c.words.is_empty() || c.words[0].dynamic {
        return false;
    }
    if !c.wrapped.iter().all(|w| READONLY_WRAPPERS.contains(&w.as_str())) {
        return false;
    }
    if !c.redirects.iter().all(|(op, target)| readonly_redirect(op, target)) {
        return false;
    }
    let prog = c.program();
    if READONLY_PROGRAMS.contains(&prog) {
        return true;
    }
    let args = c.args();
    if assistant_prog.is_some_and(|p| p == prog) {
        let sub_idx = match assistant_sub {
            Some(sub) => {
                if !args.first().is_some_and(|w| !w.dynamic && w.text == sub) {
                    return false;
                }
                1
            }
            None => 0,
        };
        return args.get(sub_idx).is_some_and(|w| !w.dynamic && READONLY_ASSISTANT_SUBS.contains(&w.text.as_str()));
    }
    match prog {
        "git" => readonly_git_command(args),
        "sort" => readonly_sort(args),
        "cv" => args.first().is_some_and(|w| !w.dynamic && matches!(w.text.as_str(), "search" | "show" | "cat" | "--help" | "-h")),
        "fleet" => args.first().is_some_and(|w| !w.dynamic && READONLY_FLEET_SUBS.contains(&w.text.as_str())),
        "fab" => args.first().is_some_and(|w| !w.dynamic && READONLY_FAB_SUBS.contains(&w.text.as_str())),
        _ => false,
    }
}

/// True only when every simple command in `cmd` is provably unable to mutate the git worktree
/// (no command/process substitutions, no file output redirects, only allowlisted read-only commands).
fn readonly_bash(env: &Env<'_>, cmd: &str, cache: &mut Option<Vec<shell::Command>>) -> bool {
    if cmd.is_empty() || cmd.contains('`') || cmd.contains("$(") || cmd.contains("<(") || cmd.contains(">(") {
        return false;
    }
    let (assistant_prog, assistant_sub) = assistant_words(env.settings);
    let cmds = cached_commands(env, cmd, cache);
    !cmds.is_empty() && cmds.iter().all(|c| readonly_command(c, assistant_prog, assistant_sub))
}

fn assistant_words(settings: &BTreeMap<String, Value>) -> (Option<&str>, Option<&str>) {
    let assistant: Vec<&str> = settings
        .get("assistant.command")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    (assistant.first().copied(), assistant.get(1).copied())
}

/// Standalone fail-closed check for callers outside `settle::record` (such as [`crate::editcheck`]): true only when
/// `shell::read` parses `cmd` completely (`unread.is_none()`) with no substitutions or file redirects and every
/// simple command is in the allowlisted read-only set.
pub(crate) fn is_readonly_bash(settings: &BTreeMap<String, Value>, cmd: &str) -> bool {
    if cmd.is_empty() || cmd.contains('`') || cmd.contains("$(") || cmd.contains("<(") || cmd.contains(">(") {
        return false;
    }
    let depth = settings.get("judge.max_depth").and_then(Value::as_u64).unwrap_or(4) as usize;
    let parsed = shell::read(cmd, None, &BTreeMap::new(), depth);
    if parsed.unread.is_some() || parsed.commands.is_empty() {
        return false;
    }
    let (assistant_prog, assistant_sub) = assistant_words(settings);
    parsed
        .commands
        .iter()
        .all(|c| c.origin != "remote" && readonly_command(c, assistant_prog, assistant_sub))
}

/// Read-only bash check for log-inspection callers (such as `angle-wait` failure scanning): extends
/// [`is_readonly_bash`] with non-in-place `sed`, `awk`, `less`, `more`, and `bat`, while excluding `fab`
/// (whose own status/log output reports real job failures).
pub(crate) fn is_readonly_log_reader_bash(settings: &BTreeMap<String, Value>, cmd: &str) -> bool {
    if cmd.is_empty() || cmd.contains('`') || cmd.contains("$(") || cmd.contains("<(") || cmd.contains(">(") {
        return false;
    }
    let depth = settings.get("judge.max_depth").and_then(Value::as_u64).unwrap_or(4) as usize;
    let parsed = shell::read(cmd, None, &BTreeMap::new(), depth);
    if parsed.unread.is_some() || parsed.commands.is_empty() {
        return false;
    }
    let (assistant_prog, assistant_sub) = assistant_words(settings);
    parsed.commands.iter().all(|c| {
        if c.origin == "remote" || c.program() == "fab" {
            return false;
        }
        if readonly_command(c, assistant_prog, assistant_sub) {
            return true;
        }
        if c.words.is_empty()
            || c.words[0].dynamic
            || !c.wrapped.iter().all(|w| READONLY_WRAPPERS.contains(&w.as_str()))
            || !c.redirects.iter().all(|(op, target)| readonly_redirect(op, target))
        {
            return false;
        }
        match c.program() {
            "less" | "more" | "bat" | "awk" | "gawk" | "mawk" => true,
            "sed" => c.args().iter().all(|w| {
                w.dynamic
                    || (w.text != "--in-place"
                        && !w.text.starts_with("--in-place=")
                        && !(w.text.starts_with('-') && !w.text.starts_with("--") && w.text[1..].contains('i')))
            }),
            _ => false,
        }
    })
}

fn mark_worktree_mutated(cache_root: &str) {
    let mark = WORKTREE_MUTATION_GEN.fetch_add(1, Ordering::AcqRel).saturating_add(1);
    {
        let mut gens = worktree_root_gens().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        gens.insert(cache_root.to_string(), mark);
        let mut dropped = Vec::new();
        while gens.len() > WORKTREE_DIRTY_CACHE_MAX {
            let Some(oldest) = gens.iter().min_by_key(|(_, g)| **g).map(|(k, _)| k.clone()) else { break };
            gens.remove(&oldest);
            dropped.push(oldest);
        }
        if !dropped.is_empty() {
            // Still under the marks lock: no caller reads a dropped root's 0 while its pre-mutation flight is linked.
            let mut inflight = worktree_dirty_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            inflight.retain(|(root, _), _| !dropped.contains(root));
        }
    }
    let mut guard = worktree_dirty_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for ((root, _), entry) in guard.iter_mut() {
        if root == cache_root {
            entry.possibly_mutated = true;
        }
    }
}

/// Process-wide per-worktree cached wrapper around [`git_dirty`]:
/// - Deduplicates concurrent/sibling sessions sharing one worktree both via the completed cache inside
///   `record.dirty_probe_s` and via in-flight single-flight coalescing so N cold sessions spawn 1 `git status`
///   child instead of N concurrent subprocesses.
/// - Extends reuse for provably read-only Bash calls on an unmutated worktree up to a bounded ceiling
///   (10x `record.dirty_probe_s`, capped at 300 s), invalidated at once by any edit/mutating Bash/index/HEAD change.
/// - Always probes on `is_commit`, `record.dirty_probe_s == 0`, or any unreadable/symlinked `.git` (fail-closed).
fn git_dirty_cached(
    env: &Env<'_>,
    wd: &str,
    cache_root: &str,
    is_commit: bool,
    readonly: bool,
    edit_tool: bool,
) -> Option<bool> {
    let window = env.seconds("record.dirty_probe_s", 30.0);
    let cache_allowed = !is_commit && window > 0.0;
    let cache_key: WorktreeCacheKey = (cache_root.to_string(), current_git_bin_key());
    let stat_before = git_stat_key(Path::new(cache_root));

    if let (true, Some(current_stat)) = (cache_allowed, stat_before.as_ref()) {
        if let Some(hit) = lookup_worktree_dirty_cache(&cache_key, current_stat, window, readonly, edit_tool) {
            return Some(hit);
        }
    }

    let root_gen_before = worktree_root_gen(cache_root);
    let mut leader: Option<FlightLeader> = None;
    if let (true, Some(current_stat)) = (cache_allowed, stat_before.as_ref()) {
        let joined = {
            let mut inflight = worktree_dirty_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            match inflight.get(&cache_key) {
                // An Edit/Write caller never joins: its own policy refuses a clean cached reading (it just wrote), and a
                // leader's cache re-check below publishes a hit under the leader's policy, which may be a clean one.
                Some(existing) if !edit_tool && existing.stat_key == *current_stat && existing.gen_before == root_gen_before => {
                    Some(Arc::clone(existing))
                }
                None => {
                    let flight = Arc::new(WorktreeDirtyFlight {
                        stat_key: current_stat.clone(),
                        gen_before: root_gen_before,
                        outcome: Mutex::new(None),
                        done: Condvar::new(),
                        #[cfg(test)]
                        waiters: std::sync::atomic::AtomicUsize::new(0),
                    });
                    inflight.insert(cache_key.clone(), Arc::clone(&flight));
                    leader = Some(FlightLeader { key: cache_key.clone(), flight, published: false });
                    None
                }
                // A pre-mutation or stale-stat probe is already in flight, or the caller is an edit: bypass single-flight
                // and run directly.
                Some(_) => None,
            }
        };
        if let Some(flight) = joined {
            let mut outcome = flight.outcome.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            #[cfg(test)]
            {
                flight.waiters.fetch_add(1, Ordering::Release);
                let (mu, cv) = worktree_dirty_waiters_cv();
                let _g = mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                cv.notify_all();
            }
            while outcome.is_none() {
                outcome = flight.done.wait(outcome).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            return outcome.flatten();
        }
        // Re-check cache after claiming leadership in case a just-finished leader populated it.
        if let Some(hit) = lookup_worktree_dirty_cache(&cache_key, current_stat, window, readonly, edit_tool) {
            if let Some(l) = leader.take() {
                l.finish(Some(hit));
            }
            return Some(hit);
        }
    }

    let dirty = git_dirty(env, wd);
    let root_gen_after = worktree_root_gen(cache_root);

    if let Some(dirty_val) = dirty {
        if let Some(after) = stat_before.and_then(|before| git_stat_key(Path::new(cache_root)).filter(|a| *a == before)) {
            let mut guard = worktree_dirty_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let evict = (guard.len() >= WORKTREE_DIRTY_CACHE_MAX && !guard.contains_key(&cache_key))
                .then(|| guard.iter().min_by_key(|(_, e)| e.probed_at).map(|(k, _)| k.clone()))
                .flatten();
            if let Some(oldest) = evict {
                guard.remove(&oldest);
            }
            guard.insert(
                cache_key,
                WorktreeDirtyEntry {
                    stat_key: after,
                    dirty: dirty_val,
                    probed_at: Instant::now(),
                    possibly_mutated: root_gen_before != root_gen_after,
                },
            );
        }
    }
    if let Some(l) = leader {
        l.finish(dirty);
    }
    dirty
}

#[cfg(test)]
fn test_age_worktree_cache(cache_root: &str, age: std::time::Duration) {
    let mut guard = worktree_dirty_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(past) = Instant::now().checked_sub(age) {
        for ((root, _), entry) in guard.iter_mut() {
            if root == cache_root {
                entry.probed_at = past;
            }
        }
    }
}

/// Run `f` with this thread's `git_dirty` probes routed to `bin` (when `Some`), restoring the prior binding on return or panic.
pub(crate) fn with_git_bin<T>(bin: Option<&Path>, f: impl FnOnce() -> T) -> T {
    let Some(bin) = bin else { return f() };
    struct Restore(Option<std::path::PathBuf>);
    impl Drop for Restore {
        fn drop(&mut self) {
            RECORD_GIT_BIN.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let prev = RECORD_GIT_BIN.with(|slot| slot.borrow_mut().replace(bin.to_path_buf()));
    let _guard = Restore(prev);
    f()
}

fn git_dirty(_env: &Env<'_>, wd: &str) -> Option<bool> {
    const DIRTY_PROBE_TIMEOUT_S: f64 = 3.0;
    let bin = RECORD_GIT_BIN.with(|slot| slot.borrow().clone()).unwrap_or_else(|| "git".into());
    let mut cmd = crate::facts::git::hardened(bin, wd);
    cmd.args(fleetd_infra::child::QUIET_GIT).args(["status", "--porcelain"]);
    let got = fleetd_infra::child::bounded(&mut cmd, None, fleetd_infra::time::safe_duration_secs(DIRTY_PROBE_TIMEOUT_S)).ok()?;
    got.ok().then(|| !got.out_text().trim().is_empty())
}

/// `seatwho._git_root`: the nearest directory at or above `cwd` holding `.git` (never the filesystem root); "" for none.
fn git_root(cwd: &str) -> String {
    let trimmed = cwd.trim_end_matches('/');
    let mut at = Path::new(if trimmed.is_empty() { cwd } else { trimmed });
    while let Some(up) = at.parent().filter(|_| !at.as_os_str().is_empty()) {
        if at.join(".git").exists() {
            return at.to_string_lossy().into_owned();
        }
        at = up;
    }
    String::new()
}

/// `record._event_exit`: an explicit int exit in the response wins; else the event kind decides.
pub(crate) fn event_exit(payload: &Map<String, Value>, resp: Option<&Value>, failed: bool) -> i64 {
    if let Some(Value::Object(map)) = resp {
        for k in ["exitCode", "exit_code", "returncode", "code"] {
            if let Some(n) = map.get(k).and_then(Value::as_i64) {
                return n;
            }
        }
    }
    if failed {
        if payload.get("is_interrupt").is_some_and(truthy) {
            return -1;
        }
        let error = field(payload, "error");
        let lower = error.to_ascii_lowercase();
        return lower
            .match_indices("exit code ")
            .find_map(|(at, m)| {
                let digits: String = lower[at + m.len()..].chars().take_while(char::is_ascii_digit).collect();
                digits.parse().ok()
            })
            .unwrap_or(1);
    }
    if matches!(resp, Some(Value::Object(_))) {
        0
    } else {
        -1
    }
}

/// `record._rtext`: the response as text (JSON when not a string), a failure's error after it.
pub(super) fn rtext(payload: &Map<String, Value>, resp: Option<&Value>, failed: bool) -> String {
    let mut text = match resp {
        Some(Value::String(s)) => s.clone(),
        Some(v) => {
            #[cfg(test)]
            TEST_RTEXT_DUMPS.with(|c| c.set(c.get() + 1));
            pyjson::dumps_spaced(&PyJson::from(v))
        }
        None => String::new(),
    };
    if failed {
        let error = field(payload, "error");
        if !error.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&error);
        }
    }
    text
}

/// The call's response: `tool_response` when the payload names it, else `tool_result`; a null is none.
pub(super) fn response(payload: &Map<String, Value>) -> Option<&Value> {
    let resp = if payload.contains_key("tool_response") { payload.get("tool_response") } else { payload.get("tool_result") };
    resp.filter(|v| !v.is_null())
}

/// `record.STUCK_RE`.
fn stuck_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if STUCK.iter().any(|p| lower.contains(p)) {
        return true;
    }
    // `rate.?limit`: any one char but a newline, or none, between.
    lower.match_indices("rate").any(|(at, _)| {
        let rest = &lower[at + 4..];
        rest.starts_with("limit") || rest.chars().next().is_some_and(|c| c != '\n' && rest[c.len_utf8()..].starts_with("limit"))
    })
}

/// `record._loop_signature`: the command's keyed identity under the fleet's private loop key (minted once, 0600); none
/// when the key is unavailable, so the loop goes unkeyed rather than fileable.
fn loop_signature(env: &Env<'_>, command: &str) -> Option<String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = env.global_dir.join(".state").join("loop-signature.key");
    fs::create_dir_all(path.parent()?).ok()?;
    if let Ok(mut f) = fleetd_infra::fs::open_no_follow(&path, OpenOptions::new().write(true).create_new(true).mode(0o600), false) {
        f.write_all(&crypto::random_bytes::<32>().ok()?).ok()?;
    }
    let f = fleetd_infra::fs::open_no_follow(&path, OpenOptions::new().read(true), true).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.file_type().is_file() || meta.mode() & 0o077 != 0 {
        return None;
    }
    let mut key = Vec::new();
    f.take(33).read_to_end(&mut key).ok()?;
    if key.len() != 32 {
        return None;
    }
    let norm = norm_ws(command);
    Some(crypto::hmac_sha256_hex(&key, norm.as_bytes())[..24].to_string())
}

/// `record._loop_event`: append a corroborated friction edge, dating the last one evicted.
fn loop_event(env: &Env<'_>, c: &mut PyJson, command: &str, kind: &str) {
    let Some(signature) = loop_signature(env, command) else {
        return;
    };
    if !py_truthy(c.get("loop-generation")) {
        if let Ok(rand) = crypto::random_bytes::<8>() {
            c.set("loop-generation", PyJson::Str(crypto::hex_encode(&rand)));
        }
    }
    let seq = py_int(c.get("loop-seq").filter(|v| py_truthy(Some(v)))) + 1;
    let mut events = match c.get("loop-events") {
        Some(PyJson::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    if events.len() >= LOOP_EVENTS_KEEP {
        if let Some(dropped) = events.first() {
            let at = stamp_of(dropped.get("at"));
            let previous = c.get("loop-dropped").map_or(at, |p| p.get("at").map_or(at, |v| stamp_of(Some(v))));
            let seq = dropped.get("seq").cloned().unwrap_or(PyJson::Null);
            c.set("loop-dropped", PyJson::obj([("seq", seq), ("at", PyJson::Float(at.max(previous)))]));
        }
        events.drain(..events.len() - (LOOP_EVENTS_KEEP - 1));
    }
    c.set("loop-seq", PyJson::int(seq));
    events.push(PyJson::obj([
        ("seq", PyJson::int(seq)),
        ("at", PyJson::Float(now())),
        ("kind", PyJson::str(kind)),
        ("signature", PyJson::Str(signature)),
    ]));
    c.set("loop-events", PyJson::Array(events));
}

/// `record._append`: one stat (rotation past `LOG_MAX` to `.1`) and one append.
fn append_rotating(path: &Path, line: &str) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if fs::metadata(path).is_ok_and(|m| m.len() > LOG_MAX) {
        let mut rotated = path.as_os_str().to_os_string();
        rotated.push(".1");
        let _ = fs::rename(path, rotated);
    }
    if let Some(mut f) = super::append_to(path, &mut OpenOptions::new()) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// `os.path.abspath(os.path.expanduser(p))` with `home` as `~`.
fn abspath(raw: &str, home: Option<&str>) -> String {
    let expanded = match home {
        Some(h) if raw == "~" || raw.starts_with("~/") => {
            let joined = format!("{}{}", h.trim_end_matches('/'), &raw[1..]);
            if joined.is_empty() {
                "/".to_string()
            } else {
                joined
            }
        }
        _ => raw.to_string(),
    };
    if expanded.starts_with('/') {
        normpath(&expanded)
    } else {
        let cwd = std::env::current_dir().map_or_else(|_| "/".to_string(), |p| p.to_string_lossy().into_owned());
        normpath(&format!("{cwd}/{expanded}"))
    }
}

/// `record._home_relative`: `~/x/y` for a path under home, else the absolute path.
fn home_relative(raw: &str, home: Option<&str>) -> String {
    let Some(home) = home.filter(|h| !h.is_empty()) else {
        return abspath(raw, None);
    };
    let ap = abspath(raw, Some(home));
    let hm = abspath("~", Some(home));
    if ap == hm {
        "~".to_string()
    } else if let Some(rest) = ap.strip_prefix(&format!("{hm}/")) {
        format!("~/{rest}")
    } else {
        ap
    }
}

use fleetd_infra::time::now_epoch as now;

/// `pk.now_ts`: `YYYY-MM-DDTHH:MM:SSZ`.
pub(super) fn now_ts() -> String {
    UtcTimestamp::now().map(UtcTimestamp::format_utc_seconds).unwrap_or_default()
}

/// `fleetd.seats.state._epoch`: a number (never a bool or text) no more than 60 s ahead of now.
fn epoch(v: Option<&PyJson>, now: f64) -> Option<f64> {
    let e = match v {
        Some(PyJson::Int(d)) => d.parse().ok()?,
        Some(PyJson::Float(f)) => *f,
        _ => return None,
    };
    (e <= now + 60.0).then_some(e)
}

/// `seat_state._edges(c, now)[0] is None`: no main-thread call edge this turn can claim.
fn no_call_edge(c: &PyJson, now: f64) -> bool {
    let call = epoch(c.get("call-at"), now);
    let opened = epoch(c.get("turn-opened-at"), now);
    let ended = epoch(c.get("turn-ended-at"), now);
    match (call, ended) {
        (None, _) => true,
        (Some(call), Some(ended)) => call > ended && opened.is_none_or(|o| o <= ended),
        _ => false,
    }
}

fn applied_mark(key: &str) -> String {
    crypto::sha1_hex(key.as_bytes())[..16].to_string()
}

fn applied_marks(c: &PyJson) -> Vec<String> {
    match c.get(APPLIED) {
        Some(PyJson::Array(items)) => items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        _ => Vec::new(),
    }
}

/// `record.record(event, at)`: one tool call, stamped with its answer's time `at`.
pub fn record(env: &Env<'_>, payload: &Map<String, Value>, at: f64, key: Option<&str>) -> Result<Option<Mix>, String> {
    let sid = field(payload, "session_id");
    let tool = Some(field(payload, "tool_name")).filter(|t| !t.is_empty()).unwrap_or_else(|| field(payload, "tool"));
    if sid.is_empty() || tool.is_empty() {
        return Ok(None);
    }
    let empty = Map::new();
    let tin = payload.get("tool_input").and_then(Value::as_object).unwrap_or(&empty);
    let cmd = field(tin, "command");
    let event_wd = [field(tin, "workdir"), field(tin, "cwd"), field(payload, "cwd")]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    let resp = response(payload);
    let failed = field(payload, "hook_event_name") == "PostToolUseFailure";
    let sd = session_dir(env.global_dir, &sid);
    let tool = tool.as_str();
    let mark = key.map(applied_mark);
    let mut cmd_cache: Option<Vec<shell::Command>> = None;
    let is_commit = tool == "Bash" && !failed && git_commit(env, &cmd, &mut cmd_cache);
    let forward = (FORWARD.contains(&tool) && !failed)
        || is_commit
        || (tool == "Bash" && !failed && coordination_write(env, &cmd, &mut cmd_cache));
    let sidechain = payload.get("agent_id").and_then(Value::as_str).is_some_and(|a| !a.is_empty());
    let dirty_plan = if DIRTYING.contains(&tool) && !sidechain && !event_wd.is_empty() {
        let resolved_root = git_root(&event_wd);
        let outside_git = Path::new(&event_wd).is_absolute() && resolved_root.is_empty();
        if outside_git {
            None
        } else {
            let readonly = tool == "Bash" && !is_commit && readonly_bash(env, &cmd, &mut cmd_cache);
            let edit_tool = EDITS.contains(&tool) && !failed;
            let may_mutate = is_commit || edit_tool || (tool == "Bash" && !readonly);
            Some((resolved_root, readonly, edit_tool, may_mutate))
        }
    } else {
        None
    };
    let rc = event_exit(payload, resp, failed);
    let mut rtext_cache: Option<String> = None;
    let stuck = !PASSIVE.contains(&tool) && rc != 0 && {
        let text = rtext_cache.get_or_insert_with(|| rtext(payload, resp, failed));
        !text.is_empty() && stuck_text(text)
    };
    let rearm = tool == "Bash" && rearm_only(env, &cmd, &mut cmd_cache);
    // THE COMMIT POINT is the counters.json rewrite under the session's lock: a failed lock or write is an `Err`, so
    // the settlement's record fails rather than being dropped with its call edge lost. Reading once under the lock
    // checks both `fx-applied` replay dedup and `last-dirty-probe-at` without redundant unlocked pre-reads; only when
    // a dirty probe is actually due does the lock release around `git status` and re-acquire for commit.
    let path = sd.join("counters.json");
    let mut held = locked(&sd).ok_or_else(|| "settle.record.counters_lock".to_string())?;
    let mut c = match read_counters(&path) {
        Some(doc @ PyJson::Object(_)) => doc,
        _ => PyJson::Object(Vec::new()),
    };
    if let Some(mark) = &mark {
        if applied_marks(&c).contains(mark) {
            return Ok(None);
        }
    }
    let (mut probed, mut root) = (None, String::new());
    if let Some((resolved_root, readonly, edit_tool, may_mutate)) = dirty_plan {
        let cache_root = if resolved_root.is_empty() { event_wd.as_str() } else { resolved_root.as_str() };
        if may_mutate {
            mark_worktree_mutated(cache_root);
        }
        let window = env.seconds("record.dirty_probe_s", 30.0);
        if probe_due(Some(&c), is_commit, window) {
            c.set("last-dirty-probe-at", PyJson::Float(now()));
            write_counters(&path, &c);
            drop(held);
            probed = git_dirty_cached(env, &event_wd, cache_root, is_commit, readonly, edit_tool);
            if probed.is_some() {
                root = if resolved_root.is_empty() { git_root(&event_wd) } else { resolved_root };
            }
            held = locked(&sd).ok_or_else(|| "settle.record.counters_lock".to_string())?;
            c = match read_counters(&path) {
                Some(doc @ PyJson::Object(_)) => doc,
                _ => PyJson::Object(Vec::new()),
            };
            if let Some(mark) = &mark {
                if applied_marks(&c).contains(mark) {
                    return Ok(None);
                }
            }
        }
    }
    {
        let int = |c: &PyJson, key: &str| py_int(c.get(key).filter(|v| py_truthy(Some(v))));
        c.set("passive-streak", PyJson::int(if forward { 0 } else { int(&c, "passive-streak") + 1 }));
        if !sidechain {
            c.set("turn-calls", PyJson::int(int(&c, "turn-calls") + 1));
        }
        if forward {
            c.set("turn-forward", PyJson::int(1));
            c.set("stalled-turns", PyJson::int(0));
        }
        if !sidechain {
            let dirty = match probed {
                None => py_truthy(c.get("last-dirty")),
                Some(p) => {
                    c.set("last-dirty", PyJson::int(i64::from(p)));
                    c.set("last-dirty-root", PyJson::Str(root));
                    p
                }
            };
            // A commit Claude Code moved to the background reports an empty success and is not finished: a hook may refuse it.
            let committed = is_commit && resp.and_then(|r| r.get("backgroundTaskId")).is_none();
            c.set("dirty-streak", PyJson::int(if committed || !dirty { 0 } else { int(&c, "dirty-streak") + 1 }));
        }
        if tool == "Bash" && !cmd.is_empty() && !rearm {
            let norm = norm_ws(&cmd);
            let h = crypto::sha1_hex(norm.as_bytes())[..12].to_string();
            let mut chain: Vec<String> = match c.get("cmd-hash-chain") {
                Some(PyJson::Array(items)) => items.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
                _ => Vec::new(),
            };
            let repeated = chain.contains(&h);
            c.set("loop-streak", PyJson::int(if repeated { int(&c, "loop-streak") + 1 } else { 0 }));
            chain.push(h);
            let start = chain.len().saturating_sub(HASH_WINDOW);
            c.set("cmd-hash-chain", PyJson::Array(chain[start..].iter().map(|s| PyJson::str(s)).collect()));
            if repeated && rc > 0 && !stuck {
                loop_event(env, &mut c, &cmd, "repeat-command");
            }
        }
        if !PASSIVE.contains(&tool) {
            c.set("stuck-signal", PyJson::int(i64::from(stuck)));
            c.set("stuck-streak", PyJson::int(if stuck { int(&c, "stuck-streak") + 1 } else { 0 }));
            if stuck && rc > 0 && tool == "Bash" && !cmd.is_empty() {
                loop_event(env, &mut c, &cmd, "failing-action");
            }
        }
        c.set("v", PyJson::int(1));
        c.set("ts", PyJson::Str(now_ts()));
        let now = now();
        if sidechain {
            if py_int(c.get("call-edges")) != CALL_EDGES && no_call_edge(&c, now) {
                if let PyJson::Object(pairs) = &mut c {
                    pairs.retain(|(k, _)| k != "call-at" && k != "last-tool");
                }
            }
            let helper = at.max(stamp_of(c.get("helper-call-at")));
            c.set("helper-call-at", PyJson::Float(helper));
        } else if at >= stamp_of(c.get("call-at")) {
            c.set("call-at", PyJson::Float(at));
            c.set("last-tool", PyJson::str(tool));
        }
        c.set("call-edges", PyJson::int(CALL_EDGES));
        if let Some(mark) = mark {
            let mut marks = applied_marks(&c);
            marks.push(mark);
            let start = marks.len().saturating_sub(APPLIED_WINDOW);
            c.set(APPLIED, PyJson::Array(marks[start..].iter().map(|s| PyJson::str(s)).collect()));
        }
        write_counters_checked(&path, &c)?;
    }
    drop(held);
    if EDITS.contains(&tool) && !failed {
        let fp = ["file_path", "path", "notebook_path"].iter().map(|k| field(tin, k)).find(|v| !v.is_empty());
        if let Some(fp) = fp {
            let base = fp.rsplit('/').next().unwrap_or(&fp);
            let home = env.resolved_home();
            append_rotating(&sd.join("edit-targets.log"), &format!("{base}\n"));
            append_rotating(&sd.join("edit-paths.log"), &format!("{}\n", home_relative(&fp, home.as_deref())));
        }
    }
    if !sidechain {
        super::workingset::note(env, &sd, tool, tin, resp, payload, failed, &cmd, &mut cmd_cache, &mut rtext_cache);
    }
    toolsignal(&sd, tool, &cmd, resp, failed);
    Ok(Some(mix(env, tool, &cmd, &mut cmd_cache)))
}


const SCANNERS: &[&str] = &["find", "grep", "egrep", "fgrep", "rg", "ag", "ack", "locate", "pgrep"];
const GIT_SCANS: &[&str] = &["grep", "log", "ls-files", "branch", "tag", "show-ref"];

/// `toolsignal._segments`: the line split on `||`, `&&`, `|`, `;` and newlines.
fn segments(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = cmd.chars().peekable();
    while let Some(ch) = chars.next() {
        let cut = match ch {
            ';' | '\n' => true,
            '|' => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                true
            }
            '&' if chars.peek() == Some(&'&') => {
                chars.next();
                true
            }
            _ => false,
        };
        if cut {
            if !cur.trim().is_empty() {
                out.push(cur.trim().to_string());
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// `toolsignal.scanner_token`: the scanner the line runs, a fixed vocabulary word, or none.
fn scanner_token(cmd: &str) -> Option<String> {
    for seg in segments(cmd) {
        let toks: Vec<&str> = seg.split_whitespace().collect();
        let mut i = 0;
        while i < toks.len() {
            let t = toks[i];
            let assign = !t.starts_with('-')
                && t.split('=').next().is_some_and(|lhs| {
                    t.contains('=')
                        && lhs.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_')
                        && lhs.chars().all(|c| c.is_alphanumeric() || c == '_')
                });
            if assign || ["sudo", "command", "env", "nohup", "nice", "time"].contains(&t) {
                i += 1;
            } else if t == "timeout" {
                i += 2;
            } else {
                break;
            }
        }
        let Some(first) = toks.get(i) else {
            continue;
        };
        let head = first.rsplit('/').next().unwrap_or("");
        if SCANNERS.contains(&head) {
            return Some(head.to_string());
        }
        if head == "git" {
            if let Some(t) = toks[i + 1..].iter().find(|t| !t.starts_with('-')) {
                return GIT_SCANS.contains(t).then(|| format!("git {t}"));
            }
        }
    }
    None
}

/// `toolsignal._SILENCED_RE`: `2\s*>\s*(?:/dev/null|&\s*-)`.
fn silenced(cmd: &str) -> bool {
    let b = cmd.as_bytes();
    let skip = |mut j: usize| {
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        j
    };
    (0..b.len()).filter(|&i| b[i] == b'2').any(|i| {
        let j = skip(i + 1);
        if j >= b.len() || b[j] != b'>' {
            return false;
        }
        let j = skip(j + 1);
        cmd[j..].starts_with("/dev/null") || (j < b.len() && b[j] == b'&' && b.get(skip(j + 1)) == Some(&b'-'))
    })
}

/// `toolsignal._DEVNULL_OUT_RE`: `(?<![0-9&])(?:1\s*)?>\s*/dev/null`.
fn devnull_stdout(cmd: &str) -> bool {
    let b = cmd.as_bytes();
    let skip = |mut j: usize| {
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        j
    };
    (0..b.len()).filter(|&i| b[i] == b'>').any(|i| {
        if !cmd[skip(i + 1)..].starts_with("/dev/null") {
            return false;
        }
        // The match starts at `>` itself, or at a `1` (then spaces) before it; its start must not follow a digit or `&`.
        let free = |start: usize| start == 0 || !(b[start - 1].is_ascii_digit() || b[start - 1] == b'&');
        if free(i) {
            return true;
        }
        let mut k = i;
        while k > 0 && b[k - 1].is_ascii_whitespace() {
            k -= 1;
        }
        k > 0 && b[k - 1] == b'1' && free(k - 1)
    })
}

/// `toolsignal._stdout`: the tool's output text, or none when the payload carries none (never read as empty).
fn scan_output(resp: Option<&Value>) -> Option<String> {
    match resp? {
        Value::String(s) => Some(s.clone()),
        Value::Object(map) => {
            for k in ["stdout", "output", "result", "content", "text"] {
                if let Some(Value::String(s)) = map.get(k) {
                    return Some(s.clone());
                }
            }
            for k in ["filenames", "files", "matches", "results", "content"] {
                if let Some(Value::Array(items)) = map.get(k) {
                    return Some(items.iter().map(py_str).collect::<Vec<_>>().join("\n"));
                }
            }
            for k in ["numFiles", "numLines", "count"] {
                if let Some(n) = map.get(k).filter(|v| v.is_i64() || v.is_u64()).and_then(Value::as_i64) {
                    return Some(if n == 0 { String::new() } else { "x\n".repeat(n.clamp(0, 3) as usize) });
                }
            }
            None
        }
        _ => None,
    }
}

/// `toolsignal._empty`: blank, or a tool-native no-match sentence (`_NO_MATCH_RE`: the sentence, then a word boundary;
/// its optional " found" never changes whether one follows).
fn found_nothing(out: &str) -> bool {
    let trimmed = out.trim_start();
    if trimmed.is_empty() {
        return true;
    }
    let head: String = trimmed.chars().take(17).collect();
    let lower = head.to_lowercase();
    ["no matches", "no files", "no results", "found 0 files", "found 0 matches", "found 0 results"].iter().any(|p| {
        lower.strip_prefix(p).is_some_and(|rest| rest.chars().next().is_none_or(|c| !(c.is_alphanumeric() || c == '_')))
    })
}

fn signal_fact(probe: &str, tool: &str, cmd: &str, silenced: bool) -> PyJson {
    let raw = if cmd.is_empty() { probe } else { cmd };
    let norm = norm_ws(raw);
    PyJson::obj([
        ("ts", PyJson::Str(now_ts())),
        ("probe", PyJson::str(probe)),
        ("tool", PyJson::str(tool)),
        ("silenced", PyJson::Bool(silenced)),
        ("digest", PyJson::str(&crypto::sha1_hex(norm.as_bytes())[..12])),
    ])
}

/// `toolsignal.observe`: set or clear this session's zero-result / silenced-error observation.
fn toolsignal(sd: &Path, tool: &str, cmd: &str, resp: Option<&Value>, failed: bool) {
    let probe = match tool {
        "Grep" | "Glob" => tool.to_lowercase(),
        "Bash" => match scanner_token(cmd) {
            Some(p) => p,
            None => return,
        },
        _ => return,
    };
    let (name, fact) = if failed {
        ("silenced-error", silenced(cmd).then(|| signal_fact(&probe, tool, cmd, true)))
    } else if !cmd.is_empty() && devnull_stdout(cmd) {
        return;
    } else {
        let Some(out) = scan_output(resp) else {
            return;
        };
        ("zero-result", found_nothing(&out).then(|| signal_fact(&probe, tool, cmd, silenced(cmd))))
    };
    let path = sd.join("tool-signals.json");
    let mut obs = match read_counters(&path).and_then(|d| d.get("obs").cloned()) {
        Some(o @ PyJson::Object(_)) => o,
        _ => PyJson::Object(Vec::new()),
    };
    match fact {
        None => {
            if obs.get(name).is_none() {
                return;
            }
            if let PyJson::Object(pairs) = &mut obs {
                pairs.retain(|(k, _)| k != name);
            }
        }
        Some(fact) => obs.set(name, fact),
    }
    let _ = fs::create_dir_all(sd);
    write_counters(&path, &PyJson::obj([("v", PyJson::int(1)), ("ts", PyJson::Str(now_ts())), ("obs", obs)]));
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::time::Duration;
    use std::process::Command;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    fn fresh_dir(tag: &str) -> std::path::PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-record-hardening-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn git_dirty_runs_with_bounded_timeout() {
        let dir = fresh_dir("huge-timeout");
        let settings = BTreeMap::new();
        let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
        let wd = dir.to_string_lossy().into_owned();
        let _ = git_dirty(&env, &wd);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_dirty_blocks_repo_fsmonitor_rce() {
        let dir = fresh_dir("fsmonitor");
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let marker = dir.join("pwned");
        let hook = dir.join("fsm.sh");
        fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        let init = Command::new("git").args(["init", "-q"]).arg(&repo).env("GIT_CONFIG_GLOBAL", "/dev/null").status().unwrap();
        assert!(init.success());
        fs::write(repo.join("a.txt"), "hi\n").unwrap();
        let add = Command::new("git").arg("-C").arg(&repo).args(["add", "a.txt"]).env("GIT_CONFIG_GLOBAL", "/dev/null").status().unwrap();
        assert!(add.success());
        let cfg_path = repo.join(".git").join("config");
        let mut cfg = fs::read_to_string(&cfg_path).unwrap();
        cfg.push_str(&format!("\n[core]\n\tfsmonitor = {}\n", hook.display()));
        fs::write(&cfg_path, cfg).unwrap();

        let settings = BTreeMap::new();
        let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
        let wd = repo.to_string_lossy().into_owned();
        let _ = git_dirty(&env, &wd);
        let executed = marker.exists();
        let _ = fs::remove_dir_all(&dir);
        assert!(!executed, "git_dirty must not execute untrusted repo core.fsmonitor");
    }

    #[test]
    fn loop_signature_does_not_block_on_fifo() {
        let dir = fresh_dir("fifo");
        let state = dir.join(".state");
        fs::create_dir_all(&state).unwrap();
        let fifo = state.join("loop-signature.key");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success());

        let (tx, rx) = mpsc::channel();
        let dir_clone = dir.clone();
        let handle = std::thread::spawn(move || {
            let settings = BTreeMap::new();
            let env = Env { global_dir: &dir_clone, state_root: &dir_clone, settings: &settings, home: None };
            let _ = tx.send(loop_signature(&env, "echo hi"));
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(got) => {
                let _ = handle.join();
                let _ = fs::remove_dir_all(&dir);
                assert!(got.is_none(), "FIFO key must be rejected");
            }
            Err(_) => {
                let _ = OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                let _ = fs::remove_dir_all(&dir);
                panic!("loop_signature blocked on FIFO");
            }
        }
    }
}

#[cfg(test)]
mod dirty_cache_tests {
    use super::*;
    use std::process::Command;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A test that drops marks (one per root past [`WORKTREE_DIRTY_CACHE_MAX`]) unlinks the dropped roots' in-flight
    /// probes, which can only send a caller around a flight. It takes this lock for writing and every other test here for
    /// reading, so a drop never splits another test's coalescing mid-test.
    static ROOT_GENS_TEST_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());

    fn fresh_dir(tag: &str) -> std::path::PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("record-dirty-cache-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run_real_git(repo: &Path, args: &[&str]) {
        let st = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .status()
            .expect("spawn real git");
        assert!(st.success(), "git {args:?} failed in {}", repo.display());
    }

    fn init_clean_repo(repo: &Path) {
        fs::create_dir_all(repo).unwrap();
        let st = Command::new("git")
            .args(["init", "-q"])
            .arg(repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .expect("git init");
        assert!(st.success());
        fs::write(repo.join("a.txt"), "one\n").unwrap();
        run_real_git(repo, &["add", "a.txt"]);
        run_real_git(repo, &["commit", "-q", "-m", "init"]);
    }

    fn make_counting_git_shim(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let log = dir.join("git-spawns.log");
        let shim = dir.join("git-shim.sh");
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec git \"$@\"\n",
            log.display()
        );
        fs::write(&shim, body).unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        (shim, log)
    }

    fn spawn_count(log: &Path) -> usize {
        match fleetd_infra::fs::read_regular(log) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).lines().count(),
            Err(_) => 0,
        }
    }

    fn read_last_dirty(global_dir: &Path, sid: &str) -> Option<i64> {
        let path = session_dir(global_dir, sid).join("counters.json");
        let doc = read(&path)?;
        Some(py_int(doc.get("last-dirty")))
    }

    fn backdate_probe_stamp(global_dir: &Path, sid: &str, secs_ago: f64) {
        let path = session_dir(global_dir, sid).join("counters.json");
        let mut doc = read(&path).expect("counters.json must exist");
        doc.set("last-dirty-probe-at", PyJson::Float(now() - secs_ago));
        write(&path, &doc);
    }

    fn bash_payload(sid: &str, wd: &Path, cmd: &str) -> Map<String, Value> {
        serde_json::json!({
            "session_id": sid,
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "cwd": wd.to_string_lossy(),
            "tool_input": { "command": cmd },
            "tool_response": { "exitCode": 0, "stdout": "ok" },
        })
        .as_object()
        .unwrap()
        .clone()
    }

    fn write_payload(sid: &str, wd: &Path, file: &Path) -> Map<String, Value> {
        serde_json::json!({
            "session_id": sid,
            "hook_event_name": "PostToolUse",
            "tool_name": "Write",
            "cwd": wd.to_string_lossy(),
            "tool_input": { "file_path": file.to_string_lossy() },
            "tool_response": { "ok": true },
        })
        .as_object()
        .unwrap()
        .clone()
    }

    #[test]
    fn dirty_probe_dedups_across_sessions_and_readonly_bash_and_invalidates_on_change() {
        let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = fresh_dir("dedup-inval");
        let repo = dir.join("repo");
        init_clean_repo(&repo);
        let (shim, log) = make_counting_git_shim(&dir);
        let settings = BTreeMap::new();
        let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };

        with_git_bin(Some(&shim), || {
            // 1. Cold cache: first read-only Bash spawns git status once -> clean (0).
            record(&env, &bash_payload("s1", &repo, "git log -n 1"), 1_700_000_001.0, None).unwrap();
            assert_eq!(spawn_count(&log), 1, "cold probe must spawn git status once");
            assert_eq!(read_last_dirty(&dir, "s1"), Some(0));

            // 2. Sibling session on the exact same unchanged worktree: hits worktree cache (0 new spawns).
            record(&env, &bash_payload("s2", &repo, "fleet q clock"), 1_700_000_002.0, None).unwrap();
            assert_eq!(spawn_count(&log), 1, "sibling session on unchanged worktree must reuse cached status");
            assert_eq!(read_last_dirty(&dir, "s2"), Some(0));

            // 3. Same session past its 30s probe window running read-only Bash on an unmutated worktree:
            //    stat key unchanged and no mutating tool ran -> reuses cached status (0 new spawns).
            backdate_probe_stamp(&dir, "s1", 60.0);
            record(&env, &bash_payload("s1", &repo, "ls -la"), 1_700_000_062.0, None).unwrap();
            assert_eq!(spawn_count(&log), 1, "post-window read-only Bash on unmutated worktree must not respawn git status");
            assert_eq!(read_last_dirty(&dir, "s1"), Some(0));

            // 4. Real file edit + PostToolUse Write invalidates clean cache immediately -> detects dirty (1).
            fs::write(repo.join("a.txt"), "two\n").unwrap();
            record(&env, &write_payload("s3", &repo, &repo.join("a.txt")), 1_700_000_063.0, None).unwrap();
            assert_eq!(spawn_count(&log), 2, "Write after file edit must invalidate clean cache and re-probe");
            assert_eq!(read_last_dirty(&dir, "s3"), Some(1));

            // 5. Sibling session on the same dirty worktree within window reuses dirty=1 (0 new spawns).
            record(&env, &bash_payload("s4", &repo, "git log -n 1"), 1_700_000_064.0, None).unwrap();
            assert_eq!(spawn_count(&log), 2, "sibling session on unchanged dirty worktree must reuse cached status");
            assert_eq!(read_last_dirty(&dir, "s4"), Some(1));

            // 6. Staging changes `.git/index` -> stat key changes -> invalidates immediately.
            run_real_git(&repo, &["add", "a.txt"]);
            record(&env, &bash_payload("s5", &repo, "ls"), 1_700_000_065.0, None).unwrap();
            assert_eq!(spawn_count(&log), 3, "index change must invalidate worktree cache immediately");
            assert_eq!(read_last_dirty(&dir, "s5"), Some(1));

            // danger: false-green: a commit still running (a hook may yet refuse it) silences the uncommitted-work count.
            let mut moved = bash_payload("s5", &repo, "git commit -m 'update a'");
            moved.insert("tool_response".into(), serde_json::json!({"stdout": "", "stderr": "", "backgroundTaskId": "b1"}));
            record(&env, &moved, 1_700_000_065.5, None).unwrap();
            let c = read(&session_dir(&dir, "s5").join("counters.json")).unwrap();
            assert_eq!(py_int(c.get("dirty-streak")), 2, "{c:?}");

            // 7. Real git commit + PostToolUse `git commit` probes immediately -> clean (0).
            run_real_git(&repo, &["commit", "-q", "-m", "update a"]);
            record(&env, &bash_payload("s1", &repo, "git commit -m 'update a'"), 1_700_000_066.0, None).unwrap();
            assert_eq!(spawn_count(&log), 5, "git commit must always probe immediately");
            assert_eq!(read_last_dirty(&dir, "s1"), Some(0));
        });

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dirty_probe_skips_outside_git_and_honors_zero_window_and_symlink_fail_closed() {
        let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = fresh_dir("guards");
        let (shim, log) = make_counting_git_shim(&dir);
        let settings = BTreeMap::new();
        let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };

        // 1. Outside any git repository: absolute cwd with no ancestor `.git` spawns zero git children.
        let non_git = dir.join("not-a-repo");
        fs::create_dir_all(&non_git).unwrap();
        with_git_bin(Some(&shim), || {
            record(&env, &bash_payload("s-out", &non_git, "ls"), 1_700_000_001.0, None).unwrap();
        });
        assert_eq!(spawn_count(&log), 0, "outside-git absolute cwd must not spawn git status");

        // 2. `record.dirty_probe_s = 0` means every call probes (no cache reuse).
        let repo = dir.join("repo-zero");
        init_clean_repo(&repo);
        let mut zero_settings = BTreeMap::new();
        zero_settings.insert("record.dirty_probe_s".to_string(), serde_json::json!(0));
        let zero_env = Env { global_dir: &dir, state_root: &dir, settings: &zero_settings, home: None };
        with_git_bin(Some(&shim), || {
            record(&zero_env, &bash_payload("s-z1", &repo, "ls"), 1_700_000_002.0, None).unwrap();
            record(&zero_env, &bash_payload("s-z2", &repo, "ls"), 1_700_000_003.0, None).unwrap();
        });
        assert_eq!(spawn_count(&log), 2, "record.dirty_probe_s=0 must probe every call without cache reuse");

        // 3. Symlinked `.git`: fail closed (must not cache).
        let real_git_repo = dir.join("real-git-target");
        init_clean_repo(&real_git_repo);
        let sym_repo = dir.join("sym-repo");
        fs::create_dir_all(&sym_repo).unwrap();
        std::os::unix::fs::symlink(real_git_repo.join(".git"), sym_repo.join(".git")).unwrap();
        with_git_bin(Some(&shim), || {
            record(&env, &bash_payload("s-sym1", &sym_repo, "ls"), 1_700_000_004.0, None).unwrap();
            record(&env, &bash_payload("s-sym2", &sym_repo, "ls"), 1_700_000_005.0, None).unwrap();
        });
        assert_eq!(spawn_count(&log), 4, "symlinked .git must fail closed and not reuse cache");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mutating_bash_inside_window_invalidates_readonly_fast_path_for_subdir_edit() {
        let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = fresh_dir("subdir-mut");
        let repo = dir.join("repo");
        init_clean_repo(&repo);
        fs::create_dir_all(repo.join("sub")).unwrap();
        fs::write(repo.join("sub/nested.txt"), "v1\n").unwrap();
        run_real_git(&repo, &["add", "sub/nested.txt"]);
        run_real_git(&repo, &["commit", "-q", "-m", "add nested"]);

        let (shim, log) = make_counting_git_shim(&dir);
        let settings = BTreeMap::new();
        let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
        let repo_root = repo.to_string_lossy().into_owned();

        with_git_bin(Some(&shim), || {
            // 1. Cold read-only Bash probes once -> clean.
            record(&env, &bash_payload("s1", &repo, "ls"), 1_700_000_001.0, None).unwrap();
            assert_eq!(spawn_count(&log), 1);
            assert_eq!(read_last_dirty(&dir, "s1"), Some(0));

            // 2. Mutating Bash modifies a nested file inside the 30s session throttle window
            //    (root dir mtime & .git/index unchanged; claim_probe returns false, but possibly_mutated is set).
            fs::write(repo.join("sub/nested.txt"), "v2\n").unwrap();
            record(
                &env,
                &bash_payload("s1", &repo, "echo v2 > sub/nested.txt"),
                1_700_000_005.0,
                None,
            )
            .unwrap();
            assert_eq!(spawn_count(&log), 1, "still inside session 30s throttle window");

            // 3. Past the 30s window (45s < 300s readonly_ttl), a read-only Bash must NOT hit readonly_ttl
            //    because possibly_mutated was armed -> re-probes and detects dirty=1 immediately.
            backdate_probe_stamp(&dir, "s1", 60.0);
            test_age_worktree_cache(&repo_root, std::time::Duration::from_secs(45));
            record(&env, &bash_payload("s1", &repo, "ls"), 1_700_000_065.0, None).unwrap();
            assert_eq!(spawn_count(&log), 2, "mutating Bash inside window must invalidate readonly fast path");
            assert_eq!(read_last_dirty(&dir, "s1"), Some(1));
        });

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn linked_worktree_caches_and_invalidates_on_head_ref_move() {
        let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = fresh_dir("linked-wt");
        let main_repo = dir.join("main");
        init_clean_repo(&main_repo);
        let linked_wt = dir.join("wt-linked");
        run_real_git(
            &main_repo,
            &["worktree", "add", "-q", "-b", "feat-linked", linked_wt.to_str().unwrap()],
        );

        let (shim, log) = make_counting_git_shim(&dir);
        let settings = BTreeMap::new();
        let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };

        with_git_bin(Some(&shim), || {
            // Cold probe on linked worktree (`.git` is a regular gitdir pointer file + `commondir`).
            record(&env, &bash_payload("s1", &linked_wt, "git log -n 1"), 1_700_000_001.0, None).unwrap();
            assert_eq!(spawn_count(&log), 1);
            assert_eq!(read_last_dirty(&dir, "s1"), Some(0));

            // Sibling session on the same linked worktree hits cache (0 new spawns).
            record(&env, &bash_payload("s2", &linked_wt, "fleet q clock"), 1_700_000_002.0, None).unwrap();
            assert_eq!(spawn_count(&log), 1, "linked worktree must cache across sibling sessions");
            assert_eq!(read_last_dirty(&dir, "s2"), Some(0));

            // External commit advances the linked worktree's branch ref in common dir -> invalidates cache!
            fs::write(linked_wt.join("a.txt"), "branch edit\n").unwrap();
            run_real_git(&linked_wt, &["add", "a.txt"]);
            run_real_git(&linked_wt, &["commit", "-q", "-m", "advance branch"]);
            record(&env, &bash_payload("s3", &linked_wt, "ls"), 1_700_000_003.0, None).unwrap();
            assert_eq!(spawn_count(&log), 2, "ref/index move in linked worktree must invalidate cache");
            assert_eq!(read_last_dirty(&dir, "s3"), Some(0));
        });

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn readonly_bash_classifier_fails_closed_on_mutations_and_redirects() {
        let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = fresh_dir("ro-cls");
        let mut settings = BTreeMap::new();
        settings.insert("assistant.command".to_string(), serde_json::json!(["codeassist", "pa"]));
        let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };

        let check = |cmd: &str| {
            let mut cache = None;
            readonly_bash(&env, cmd, &mut cache)
        };

        for safe in [
            "ls -la 2>/dev/null",
            "git log -n 5 --oneline",
            "cd /example/wt && git diff HEAD --stat",
            "fleet q clock --passes 2>&1",
            "fleet chat wait --seat demo-seat",
            "fab job status job_123",
            "codeassist pa check src/lib.rs",
            "cat Cargo.toml | grep name | head -n 5",
        ] {
            assert!(check(safe), "expected read-only Bash: {safe}");
        }

        for unsafe_cmd in [
            "echo hi > out.txt",
            "echo hi >> out.txt",
            "ls $(touch pwn)",
            "ls `touch pwn`",
            "sort -o out.txt in.txt",
            "fd -x rm",
            "git -c core.fsmonitor=x status",
            "git add a.txt",
            "git commit -m msg",
            "python3 -c 'print(1)'",
            "rm -f a.txt",
            "sed -i 's/a/b/' a.txt",
            "fleet land --apply",
            "codeassist pa pa_run src/lib.rs",
        ] {
            assert!(!check(unsafe_cmd), "expected mutating/unsafe Bash: {unsafe_cmd}");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_sessions_on_cold_worktree_coalesce_single_git_dirty_probe() {
        let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = fresh_dir("singleflight");
        let repo = dir.join("repo");
        init_clean_repo(&repo);

        // Counting git shim gated by deterministic FIFOs so all 15 followers overlap the leader
        // in flight without any wall-clock sleep.
        let log = dir.join("git-spawns.log");
        let once_dir = dir.join("sf-leader-once");
        let entered_fifo = dir.join("sf-entered.fifo");
        let release_fifo = dir.join("sf-release.fifo");
        assert!(Command::new("mkfifo").arg(&entered_fifo).status().unwrap().success());
        assert!(Command::new("mkfifo").arg(&release_fifo).status().unwrap().success());
        let shim = dir.join("git-sf-shim.sh");
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif mkdir '{}' 2>/dev/null; then\n  printf '1\\n' > '{}'\n  IFS= read -r _ < '{}'\nfi\nexec git \"$@\"\n",
            log.display(),
            once_dir.display(),
            entered_fifo.display(),
            release_fifo.display(),
        );
        fs::write(&shim, body).unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();

        let workers = 16usize;
        let mut handles = Vec::with_capacity(workers);
        // Launch leader first and wait on FIFO until it is inside `git_dirty`.
        {
            let dir = dir.clone();
            let repo = repo.clone();
            let shim = shim.clone();
            handles.push(std::thread::spawn(move || {
                let settings = BTreeMap::new();
                let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
                let payload = bash_payload("s-sf-0", &repo, "git status --short");
                with_git_bin(Some(&shim), || {
                    record(&env, &payload, 1_700_000_001.0, None).unwrap()
                });
            }));
        }
        let sig = fs::read_to_string(&entered_fifo).expect("leader signals FIFO entry");
        assert_eq!(sig.trim(), "1");

        // Launch 15 cold sibling sessions on the same worktree while leader is in flight.
        for i in 1..workers {
            let dir = dir.clone();
            let repo = repo.clone();
            let shim = shim.clone();
            handles.push(std::thread::spawn(move || {
                let settings = BTreeMap::new();
                let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
                let payload = bash_payload(&format!("s-sf-{i}"), &repo, "git status --short");
                with_git_bin(Some(&shim), || {
                    record(&env, &payload, 1_700_000_001.0 + i as f64, None).unwrap()
                });
            }));
        }

        let repo_root = repo.to_string_lossy().into_owned();
        wait_for_dirty_flight_waiters(&repo_root, &shim, workers - 1);
        fs::write(&release_fifo, "go\n").expect("release leader FIFO");
        for h in handles {
            h.join().expect("single-flight worker");
        }

        assert_eq!(
            spawn_count(&log),
            1,
            "16 cold sessions sharing one worktree must coalesce onto 1 in-flight git status probe"
        );
        for i in 0..workers {
            assert_eq!(
                read_last_dirty(&dir, &format!("s-sf-{i}")),
                Some(0),
                "coalesced session s-sf-{i} must receive the leader's dirty=0 reading"
            );
        }

        // A mutating Write arriving while an earlier probe is in flight must NOT coalesce onto
        // the pre-mutation probe: it bumps WORKTREE_MUTATION_GEN and runs its own probe.
        let repo2 = dir.join("repo-mut");
        init_clean_repo(&repo2);
        let log2 = dir.join("git-spawns-mut.log");
        let once_dir = dir.join("leader-once");
        let entered_fifo = dir.join("entered.fifo");
        let release_fifo = dir.join("release.fifo");
        assert!(Command::new("mkfifo").arg(&entered_fifo).status().unwrap().success());
        assert!(Command::new("mkfifo").arg(&release_fifo).status().unwrap().success());
        let shim2 = dir.join("git-mut-shim.sh");
        let body2 = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif mkdir '{}' 2>/dev/null; then\n  printf '1\\n' > '{}'\n  IFS= read -r _ < '{}'\nfi\nexec git \"$@\"\n",
            log2.display(),
            once_dir.display(),
            entered_fifo.display(),
            release_fifo.display(),
        );
        fs::write(&shim2, body2).unwrap();
        fs::set_permissions(&shim2, fs::Permissions::from_mode(0o755)).unwrap();

        let dir_l = dir.clone();
        let repo_l = repo2.clone();
        let shim_l = shim2.clone();
        let leader = std::thread::spawn(move || {
            let settings = BTreeMap::new();
            let env = Env { global_dir: &dir_l, state_root: &dir_l, settings: &settings, home: None };
            let payload = bash_payload("s-mut-leader", &repo_l, "git status --short");
            with_git_bin(Some(&shim_l), || {
                record(&env, &payload, 1_700_000_100.0, None).unwrap()
            });
        });

        // Deterministic FIFO handshake: blocks until the leader is inside `git_dirty`.
        let signal = fs::read_to_string(&entered_fifo).expect("leader signals entry on FIFO");
        assert_eq!(signal.trim(), "1");

        // Mutate the worktree and invoke a Write tool from another session while leader is in flight.
        fs::write(repo2.join("a.txt"), "mutated\n").unwrap();
        let settings = BTreeMap::new();
        let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
        with_git_bin(Some(&shim2), || {
            record(
                &env,
                &write_payload("s-mut-writer", &repo2, &repo2.join("a.txt")),
                1_700_000_101.0,
                None,
            )
            .unwrap();
        });
        // Release the leader probe via FIFO.
        fs::write(&release_fifo, "go\n").expect("release leader FIFO");
        leader.join().expect("leader probe");

        assert_eq!(
            spawn_count(&log2),
            2,
            "a mutating Write arriving during an in-flight probe must not coalesce onto the pre-mutation probe"
        );
        assert_eq!(
            read_last_dirty(&dir, "s-mut-writer"),
            Some(1),
            "mutating Write must observe dirty=1"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// An Edit/Write caller never joins a dirty probe already in flight: it refuses a clean cached reading because it
    /// just wrote, and a flight's leader can publish one from its cache re-check (an entry a probe begun before the
    /// write put there). Here a flight planted at the current mutation generation never finishes, so an edit caller
    /// that joined it waits on it; one that does not runs its own probe of the clean repo.
    #[test]
    fn an_edit_caller_never_joins_an_in_flight_dirty_probe() {
        let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = fresh_dir("edit-nojoin");
        let repo = dir.join("repo");
        init_clean_repo(&repo);
        let root = repo.to_string_lossy().into_owned();
        let key: WorktreeCacheKey = (root.clone(), None);
        let flight = Arc::new(WorktreeDirtyFlight {
            stat_key: git_stat_key(&repo).expect("a stat key for the clean repo"),
            gen_before: worktree_root_gen(&root),
            outcome: Mutex::new(None),
            done: Condvar::new(),
            waiters: std::sync::atomic::AtomicUsize::new(0),
        });
        worktree_dirty_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key.clone(), Arc::clone(&flight));
        let (tx, rx) = std::sync::mpsc::channel();
        let (d, r) = (dir.clone(), root.clone());
        std::thread::spawn(move || {
            let settings = BTreeMap::new();
            let env = Env { global_dir: &d, state_root: &d, settings: &settings, home: None };
            let _ = tx.send(git_dirty_cached(&env, &r, &r, false, false, true));
        });
        let got = rx.recv_timeout(std::time::Duration::from_secs(20));
        // Release the planted flight either way, so a caller that joined it ends.
        worktree_dirty_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&key);
        *flight.outcome.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Some(true));
        flight.done.notify_all();
        assert_eq!(got.ok(), Some(Some(false)), "an edit caller must probe the clean repo itself, never wait on a flight");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A mutation in another worktree never splits this one's coalesced probe: the flight is joined at its own root's
    /// mutation mark, the scope `mark_worktree_mutated` invalidates cache entries in. Under one process-wide
    /// generation every mark anywhere sent this worktree's callers around its flight (the coalescing test above saw 0
    /// of 15 waiters on a busy node). A read-only caller joins the planted flight and takes its answer (`true`, though
    /// the repo is clean), so it never ran a probe of its own.
    #[test]
    fn a_mutation_in_another_worktree_does_not_split_a_coalesced_probe() {
        let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = fresh_dir("other-root-mark");
        let repo = dir.join("repo");
        init_clean_repo(&repo);
        let root = repo.to_string_lossy().into_owned();
        let key: WorktreeCacheKey = (root.clone(), None);
        let flight = Arc::new(WorktreeDirtyFlight {
            stat_key: git_stat_key(&repo).expect("a stat key for the clean repo"),
            gen_before: worktree_root_gen(&root),
            outcome: Mutex::new(None),
            done: Condvar::new(),
            waiters: std::sync::atomic::AtomicUsize::new(0),
        });
        worktree_dirty_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key.clone(), Arc::clone(&flight));
        mark_worktree_mutated(&format!("{root}-another-worktree"));
        let (tx, rx) = std::sync::mpsc::channel();
        let (d, r) = (dir.clone(), root.clone());
        std::thread::spawn(move || {
            let settings = BTreeMap::new();
            let env = Env { global_dir: &d, state_root: &d, settings: &settings, home: None };
            let _ = tx.send(git_dirty_cached(&env, &r, &r, false, true, false));
        });
        // The join announces itself on the waiters condvar; a caller that went around the flight answers on rx instead.
        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        let mut early = None;
        {
            let (mu, cv) = worktree_dirty_waiters_cv();
            let mut guard = mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            while flight.waiters.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
                if let Ok(got) = rx.try_recv() {
                    early = Some(got);
                    break;
                }
                guard = cv.wait_timeout(guard, std::time::Duration::from_millis(50)).unwrap_or_else(std::sync::PoisonError::into_inner).0;
            }
        }
        worktree_dirty_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&key);
        *flight.outcome.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Some(true));
        flight.done.notify_all();
        let got = early.or_else(|| rx.recv_timeout(std::time::Duration::from_secs(20)).ok());
        assert_eq!(got, Some(Some(true)), "a read-only caller must join its worktree's flight past another worktree's mark");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave9_other_worktree_mutation_during_probe_does_not_poison_readonly_cache() {
        let _gens = ROOT_GENS_TEST_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = fresh_dir("w9-cross-wt");
        let repo = dir.join("repo-a");
        init_clean_repo(&repo);
        let log = dir.join("git-spawns.log");
        let once_dir = dir.join("once");
        let entered_fifo = dir.join("entered.fifo");
        let release_fifo = dir.join("release.fifo");
        assert!(Command::new("mkfifo").arg(&entered_fifo).status().unwrap().success());
        assert!(Command::new("mkfifo").arg(&release_fifo).status().unwrap().success());
        let shim = dir.join("git-shim.sh");
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif mkdir '{}' 2>/dev/null; then\n  printf '1\\n' > '{}'\n  IFS= read -r _ < '{}'\nfi\nexec git \"$@\"\n",
            log.display(),
            once_dir.display(),
            entered_fifo.display(),
            release_fifo.display(),
        );
        fs::write(&shim, body).unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();

        let dir_l = dir.clone();
        let repo_l = repo.clone();
        let shim_l = shim.clone();
        let leader = std::thread::spawn(move || {
            let settings = BTreeMap::new();
            let env = Env { global_dir: &dir_l, state_root: &dir_l, settings: &settings, home: None };
            with_git_bin(Some(&shim_l), || {
                record(&env, &bash_payload("s-a", &repo_l, "git status --short"), 1_700_000_001.0, None).unwrap()
            });
        });

        assert_eq!(fs::read_to_string(&entered_fifo).unwrap().trim(), "1");
        // Another seat mutates a completely different worktree while repo-a's probe is in flight.
        mark_worktree_mutated(&dir.join("repo-b").to_string_lossy());
        fs::write(&release_fifo, "go\n").unwrap();
        leader.join().unwrap();
        assert_eq!(spawn_count(&log), 1);

        // Past the 30s probe window (45s < 300s readonly TTL): repo-a was never mutated, so readonly Bash must hit cache.
        let repo_root = repo.to_string_lossy().into_owned();
        backdate_probe_stamp(&dir, "s-a", 60.0);
        test_age_worktree_cache(&repo_root, std::time::Duration::from_secs(45));
        let settings = BTreeMap::new();
        let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
        with_git_bin(Some(&shim), || {
            record(&env, &bash_payload("s-a", &repo, "git branch --show-current"), 1_700_000_065.0, None).unwrap();
            backdate_probe_stamp(&dir, "s-a", 60.0);
            record(&env, &bash_payload("s-a", &repo, "sort a.txt | uniq -c"), 1_700_000_070.0, None).unwrap();
        });
        assert_eq!(
            spawn_count(&log),
            1,
            "mutation in repo-b during repo-a's probe must not poison repo-a's readonly cache"
        );

        let registered = fleetd_infra::heap::registered();
        assert!(
            registered.iter().any(|r| r.owner == "hooks.settle.worktree_dirty_cache" && r.bound.is_some()),
            "hooks.settle.worktree_dirty_cache must be registered with finite bound"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A root whose mark was dropped from the bounded map never reads back 0: a flight begun before that root's last
    /// mutation must not be joined after the drop. Here the flight is planted at the root's unmarked value, the root is
    /// marked, then enough other roots are marked to drop it; a read-only caller must probe the clean repo itself
    /// rather than wait on (and take the stale answer of) the pre-mutation flight.
    #[test]
    fn a_dropped_root_mark_never_rejoins_a_pre_mutation_flight() {
        let _gens = ROOT_GENS_TEST_LOCK.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = fresh_dir("dropped-root-mark");
        let repo = dir.join("repo");
        init_clean_repo(&repo);
        let root = repo.to_string_lossy().into_owned();
        let key: WorktreeCacheKey = (root.clone(), None);
        let flight = Arc::new(WorktreeDirtyFlight {
            stat_key: git_stat_key(&repo).expect("a stat key for the clean repo"),
            gen_before: worktree_root_gen(&root),
            outcome: Mutex::new(None),
            done: Condvar::new(),
            waiters: std::sync::atomic::AtomicUsize::new(0),
        });
        worktree_dirty_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key.clone(), Arc::clone(&flight));
        mark_worktree_mutated(&root);
        for i in 0..=WORKTREE_DIRTY_CACHE_MAX {
            mark_worktree_mutated(&format!("{root}-other-{i}"));
        }
        assert!(
            !worktree_root_gens().lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains_key(&root),
            "the root's mark was dropped"
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let (d, r) = (dir.clone(), root.clone());
        std::thread::spawn(move || {
            let settings = BTreeMap::new();
            let env = Env { global_dir: &d, state_root: &d, settings: &settings, home: None };
            let _ = tx.send(git_dirty_cached(&env, &r, &r, false, true, false));
        });
        let got = rx.recv_timeout(std::time::Duration::from_secs(20));
        worktree_dirty_inflight().lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&key);
        *flight.outcome.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Some(true));
        flight.done.notify_all();
        assert_eq!(got.ok(), Some(Some(false)), "a caller must not join a flight begun before its root's dropped mark");
        let _ = fs::remove_dir_all(&dir);
    }
}
