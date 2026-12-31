//! One bounded child process: the shared runner every crate's short external call (git, systemctl, cv, a probe) goes
//! through. The child is spawned without forking the caller (std's posix_spawn path, `clone(CLONE_VM|CLONE_VFORK)`) and
//! leads a process group of its own; its stdin is fed and its stdout and stderr drained on threads, and one deadline
//! covers both its exit and the close of its pipes. At the deadline the whole group is killed (so a grandchild
//! dies with it) and nothing it wrote is returned: an answer that missed its bound is not an answer.
//!
//! The leader is not reaped until its pipes are judged, so its pid still names the group when a lingering member
//! holding a pipe past the deadline is killed; a reaped leader's pid could name someone else's group.

use crate::time::Deadline;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(5);
const ETXTBSY_RETRY_WAIT: Duration = Duration::from_millis(5);
const ETXTBSY_RETRY_BUDGET: Duration = Duration::from_millis(500);

type IoCounters = (Option<u64>, Option<u64>);
type ReapTally = (u64, Option<u64>, Option<u64>);
static REAPED_CHILDREN: Mutex<Option<BTreeMap<(String, String), ReapTally>>> = Mutex::new(None);

thread_local! {
    /// One-shot fixed label for a self-exec worker. Git verbs come from Command::get_args instead.
    static PENDING_SUBCOMMAND: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Skip global options, including their operands (even a directory named `log` is not a verb).
/// Stop on an unfamiliar option rather than guessing where its arguments end.
fn git_subcommand_label(cmd: &Command) -> Option<&'static str> {
    const KNOWN: &[&str] = &[
        "for-each-ref", "rev-parse", "rev-list", "log", "status", "ls-files", "ls-remote", "ls-tree", "config",
        "branch", "worktree", "stash", "diff", "show", "cat-file", "fetch", "push", "pull", "commit", "merge",
        "checkout", "switch", "clean", "clone", "add", "rm", "mv", "tag", "remote", "submodule", "describe",
        "blame", "grep", "init", "restore", "rebase", "cherry-pick", "apply", "am", "format-patch", "send-email",
        "merge-base", "update-ref", "symbolic-ref", "show-ref", "check-ref-format", "reflog", "diff-tree", "diff-index",
        "hash-object", "commit-tree", "read-tree", "write-tree", "check-attr", "check-ignore", "archive", "bundle",
        "patch-id",
    ];
    let mut args = cmd.get_args();
    while let Some(arg) = args.next() {
        match arg.to_str()? {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env" => { args.next()?; }
            "--no-optional-locks" | "--no-replace-objects" | "--no-pager" | "-P" | "--bare" | "--literal-pathspecs" => {}
            a if ["--git-dir=", "--work-tree=", "--namespace=", "--config-env=", "-C", "-c"].iter().any(|p| a.starts_with(p)) => {}
            verb => return KNOWN.iter().copied().find(|k| *k == verb),
        }
    }
    None
}

// A sliding minute in one-second buckets. Sites and verbs have compile-time cardinality;
// even an unlimited stream of distinct object reads can keep only 256 digests per second.
type Site = (&'static str, u32, u32);
type Question = [u8; 32];
struct GitSecond {
    start: Instant,
    starts: BTreeMap<(Site, &'static str), u64>,
    verified: BTreeMap<(Site, Question), u64>,
}
static GIT_STARTS: Mutex<VecDeque<GitSecond>> = Mutex::new(VecDeque::new());

fn git_minute() -> std::sync::MutexGuard<'static, VecDeque<GitSecond>> {
    let mut minute = GIT_STARTS.lock().unwrap_or_else(|e| e.into_inner());
    while minute.front().is_some_and(|s| s.start.elapsed().as_secs() >= 60) { minute.pop_front(); }
    minute
}

#[track_caller]
fn git_started(verb: &'static str) -> (Site, Instant) {
    let caller = Location::caller();
    let file = caller.file();
    let suffix = file.strip_prefix("crates/").or_else(|| file.rsplit_once("/crates/").map(|(_, s)| s))
        .unwrap_or_else(|| file.rsplit('/').next().unwrap_or("unknown"));
    let site = (suffix, caller.line(), caller.column());
    let mut minute = git_minute();
    let now = Instant::now();
    if minute.back().is_none_or(|s| now.duration_since(s.start).as_secs() >= 1) {
        minute.push_back(GitSecond { start: now, starts: BTreeMap::new(), verified: BTreeMap::new() });
    }
    let second = minute.back_mut().expect("just opened a bucket");
    *second.starts.entry((site, verb)).or_default() += 1;
    (site, second.start)
}

fn note_batch((site, start): (Site, Instant), cmd: &Command, input: &[u8], answer: &Bounded) {
    let Some(question) = pinned_batch(cmd, input, answer) else { return; };
    // Credit the original start bucket, never resurrect a start that has aged out.
    let mut minute = git_minute();
    let Some(second) = minute.iter_mut().find(|s| s.start == start) else { return; };
    let key = (site, question);
    if second.verified.len() < 256 || second.verified.contains_key(&key) {
        *second.verified.entry(key).or_default() += 1;
    }
}

/// Only the pinned raw `source_git` batch shape. Require a full, resolved object id for every
/// input line: even a successful batch can report missing objects or resolve a short id or ref.
/// Nothing from argv, stdin, the repository path or the answer is kept except a question digest.
fn pinned_batch(cmd: &Command, input: &[u8], answer: &Bounded) -> Option<Question> {
    if !answer.ok() || !answer.err.is_empty() || input.is_empty() || !input.ends_with(b"\n") { return None; }
    let mut args = cmd.get_args();
    if !args.by_ref().take(QUIET_GIT.len()).eq(QUIET_GIT.iter().map(OsStr::new)) || args.next()? != "--git-dir" { return None; }
    let repo = args.next()?;
    if !Path::new(repo).is_absolute() || !args.eq([OsStr::new("cat-file"), OsStr::new("--batch")]) { return None; }
    if !cmd.get_envs().any(|(k, v)| k == "GIT_NO_REPLACE_OBJECTS" && v == Some(OsStr::new("1"))) { return None; }
    for key in ["GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES"] {
        if !cmd.get_envs().any(|(k, v)| k == key && v.is_none()) { return None; }
    }
    let mut out = answer.out.as_slice();
    for oid in input[..input.len() - 1].split(|b| *b == b'\n') {
        if !matches!(oid.len(), 40 | 64) || !oid.iter().all(u8::is_ascii_hexdigit) { return None; }
        let frame = out.strip_prefix(oid)?.strip_prefix(b" ")?;
        let end = frame.iter().position(|b| *b == b'\n')?;
        let (_, size) = std::str::from_utf8(&frame[..end]).ok()?.split_once(' ')?;
        out = frame.get(end + 1..)?.get(size.parse::<usize>().ok()?..)?.strip_prefix(b"\n")?;
    }
    if !out.is_empty() { return None; }
    let mut hash = blake3::Hasher::new();
    hash.update(repo.as_encoded_bytes()).update(b"\0").update(input);
    Some(*hash.finalize().as_bytes())
}

/// One bounded Git call site in the last minute. Unknown includes in-flight and unverified questions.
#[derive(Default)]
pub struct GitCaller {
    pub verbs: BTreeMap<&'static str, u64>,
    pub verified: u64,
    pub identical: u64,
}

pub fn git_callers() -> BTreeMap<String, GitCaller> {
    let mut callers = BTreeMap::<Site, GitCaller>::new();
    let mut seen = BTreeSet::new();
    for second in git_minute().iter() {
        for (&(site, verb), count) in &second.starts {
            *callers.entry(site).or_default().verbs.entry(verb).or_default() += count;
        }
        for (&key, count) in &second.verified {
            let row = callers.entry(key.0).or_default();
            row.verified += count;
            row.identical += count - u64::from(seen.insert(key));
        }
    }
    callers.into_iter().map(|((file, line, column), row)| (format!("{file}:{line}:{column}"), row)).collect()
}

/// Label the next bounded child with a fixed caller-chosen name (a self-exec worker, say), shown beside the program
/// in the children table. The name is the caller's fixed label, never an argument the child was handed.
pub fn set_pending_subcommand(label: String) {
    PENDING_SUBCOMMAND.with(|cell| *cell.borrow_mut() = Some(label));
}

/// Take and clear the pending subcommand label (called by `capped` at entry).
fn take_pending_subcommand() -> Option<String> {
    PENDING_SUBCOMMAND.with(|cell| cell.borrow_mut().take())
}

/// What the children waited for here read and wrote, as far as it was seen: Linux adds just that to this process's own
/// /proc/<pid>/io, so a meter of this process takes it off again.
static REAPED_READ: AtomicU64 = AtomicU64::new(0);
static REAPED_WRITE: AtomicU64 = AtomicU64::new(0);

/// Disk (read, written) bytes of every child reaped so far whose counters were read.
pub fn reaped_io() -> (u64, u64) { (REAPED_READ.load(Ordering::Relaxed), REAPED_WRITE.load(Ordering::Relaxed)) }

fn note_reaped_child(program: &str, subcommand: Option<&str>, (read, write): (Option<u64>, Option<u64>)) {
    REAPED_READ.fetch_add(read.unwrap_or(0), Ordering::Relaxed);
    REAPED_WRITE.fetch_add(write.unwrap_or(0), Ordering::Relaxed);
    let mut guard = REAPED_CHILDREN.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(BTreeMap::new);
    let key = (program.to_string(), subcommand.unwrap_or("").to_string());
    let (count, reads, writes) = map.entry(key).or_insert((0, Some(0), Some(0)));
    *count += 1;
    *reads = reads.zip(read).and_then(|(a, b)| a.checked_add(b));
    *writes = writes.zip(write).and_then(|(a, b)| a.checked_add(b));
}

/// Program, fixed subcommand (empty if absent), reap count, disk bytes read, written, in program/subcommand order.
pub type ReapedChild = (String, String, u64, Option<u64>, Option<u64>);

/// Cumulative bounded children, sorted by program and label.
pub fn reaped_children() -> Vec<ReapedChild> {
    match REAPED_CHILDREN.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some(map) => map.iter().map(|((p, s), (n, r, w))| (p.clone(), s.clone(), *n, *r, *w)).collect(),
        None => Vec::new(),
    }
}

/// Isolated check children by caller label: cumulative isolated runs, measured disk bytes (captured from each
/// transient check service's `/proc/$$/io` receipt), count of isolated runs whose receipt was unavailable, and explicit
/// direct-fallback runs (whose I/O is already folded into the parent resident's `/proc/<pid>/io` by the kernel and is
/// never double-billed into `runs`/`read_bytes`/`write_bytes`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckChildIo {
    pub label: String,
    pub runs: u64,
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub unknown_io: u64,
    pub fallback_runs: u64,
    pub last_fallback_reason: Option<&'static str>,
}

static CHECK_CHILDREN: Mutex<Option<BTreeMap<String, CheckChildIo>>> = Mutex::new(None);
#[cfg(target_os = "linux")]
static CHECK_SLICE_SEQ: AtomicU64 = AtomicU64::new(1);

fn record_check_io(label: &str, (read, write): IoCounters) {
    let mut guard = CHECK_CHILDREN.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(BTreeMap::new);
    let row = map.entry(label.to_string()).or_insert_with(|| CheckChildIo {
        label: label.to_string(),
        ..CheckChildIo::default()
    });
    row.runs = row.runs.saturating_add(1);
    match (read, write) {
        (Some(r), Some(w)) => {
            row.read_bytes = row.read_bytes.saturating_add(r);
            row.write_bytes = row.write_bytes.saturating_add(w);
        }
        _ => {
            row.unknown_io = row.unknown_io.saturating_add(1);
        }
    }
}

fn record_check_fallback(label: &str, reason: &'static str) {
    let mut guard = CHECK_CHILDREN.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(BTreeMap::new);
    let row = map.entry(label.to_string()).or_insert_with(|| CheckChildIo {
        label: label.to_string(),
        ..CheckChildIo::default()
    });
    row.fallback_runs = row.fallback_runs.saturating_add(1);
    row.last_fallback_reason = Some(reason);
}

/// Cumulative check-child I/O counters, sorted by label.
pub fn check_children() -> Vec<CheckChildIo> {
    match CHECK_CHILDREN.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some(map) => map.values().cloned().collect(),
        None => Vec::new(),
    }
}

/// A `NAME=VALUE` assignment env(1) accepts: a shell identifier name, any value (it may hold `=`).
fn env_assignment(arg: &str) -> Option<(&str, &str)> {
    let (name, value) = arg.split_once('=')?;
    let plain = !name.is_empty()
        && name.bytes().next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    plain.then_some((name, value))
}

/// `env NAME=VALUE ... [--] PROG ARGS` run as ONE exec: -> (PROG's index in `argv`, the assignments env(1)
/// would have set on it). Spawning argv[0] `env` costs a second execve for the same image; a caller that
/// applies the pairs with `Command::env` gets env(1)'s environment with one process. None when `argv`
/// does not open with that plain form — env's own options (`-i`, `-u`, `-S`, `--ignore-signal=`), a
/// program candidate that is itself an assignment or an option, or no program after the assignments —
/// and the caller spawns `argv` as given, env included.
pub fn env_exec(argv: &[String]) -> Option<(usize, Vec<(String, String)>)> {
    if argv.first().map(String::as_str) != Some("env") {
        return None;
    }
    let mut pairs = Vec::new();
    let mut at = 1;
    while let Some((name, value)) = argv.get(at).and_then(|a| env_assignment(a)) {
        pairs.push((name.to_owned(), value.to_owned()));
        at += 1;
    }
    // `env K=V -- PROG`: the `--` ends env's options, so what follows is the program even starting with '-'.
    let dashdash = argv.get(at).map(String::as_str) == Some("--");
    if dashdash {
        at += 1;
    }
    let prog = argv.get(at)?;
    if prog.contains('=') || (!dashdash && prog.starts_with('-')) {
        return None;
    }
    Some((at, pairs))
}

/// Environment policy for [`capped_in_slice`].
pub enum IsolatedEnv<'a> {
    /// Start with a clean environment containing only these `(key, value)` pairs (`Command::env_clear().envs(...)`).
    Exact(&'a [(OsString, OsString)]),
    /// Inherit the current process's environment with these `(key, value)` overrides applied (`Command::envs(...)`).
    InheritWith(&'a [(OsString, OsString)]),
}

/// Default and catalog bounds for [`CheckSlicePolicy`] (`fleetd.check_slice_*` in `shipped_fleet.json`).
const CHECK_SLICE_RUNTIME_GRACE_DEFAULT_S: u64 = 5;
const CHECK_SLICE_RUNTIME_GRACE_MIN_S: u64 = 1;
const CHECK_SLICE_RUNTIME_GRACE_MAX_S: u64 = 60;
const CHECK_SLICE_RUNTIME_MIN_DEFAULT_S: u64 = 6;
const CHECK_SLICE_RUNTIME_MIN_MIN_S: u64 = 1;
const CHECK_SLICE_RUNTIME_MIN_MAX_S: u64 = 120;
const CHECK_SLICE_STOP_TIMEOUT_DEFAULT_S: u64 = 5;
const CHECK_SLICE_STOP_TIMEOUT_MIN_S: u64 = 1;
const CHECK_SLICE_STOP_TIMEOUT_MAX_S: u64 = 60;
const CHECK_SLICE_UNIT_STOP_WAIT_DEFAULT_S: u64 = 2;
const CHECK_SLICE_UNIT_STOP_WAIT_MIN_S: u64 = 1;
const CHECK_SLICE_UNIT_STOP_WAIT_MAX_S: u64 = 30;

/// Transient user-systemd service timeout policy for [`capped_in_slice`].
/// Defaults match the shipped `fleetd.check_slice_*` settings catalog entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckSlicePolicy {
    /// Headroom above caller timeout for `RuntimeMaxSec` (`fleetd.check_slice_runtime_grace_s`).
    pub runtime_grace_s: u64,
    /// Minimum `RuntimeMaxSec` passed to systemd (`fleetd.check_slice_runtime_min_s`).
    pub runtime_min_s: u64,
    /// `TimeoutStopSec` (seconds) passed to systemd (`fleetd.check_slice_stop_timeout_s`).
    pub stop_timeout_s: u64,
    /// Wall wait (seconds) bounding each `systemctl --user kill|stop` call (`fleetd.check_slice_unit_stop_wait_s`).
    pub unit_stop_wait_s: u64,
}

impl Default for CheckSlicePolicy {
    fn default() -> Self {
        Self {
            runtime_grace_s: CHECK_SLICE_RUNTIME_GRACE_DEFAULT_S,
            runtime_min_s: CHECK_SLICE_RUNTIME_MIN_DEFAULT_S,
            stop_timeout_s: CHECK_SLICE_STOP_TIMEOUT_DEFAULT_S,
            unit_stop_wait_s: CHECK_SLICE_UNIT_STOP_WAIT_DEFAULT_S,
        }
    }
}

impl CheckSlicePolicy {
    /// Build a bounded policy from optional setting values, falling back to shipped catalog defaults.
    pub fn from_options(
        runtime_grace_s: Option<u64>,
        runtime_min_s: Option<u64>,
        stop_timeout_s: Option<u64>,
        unit_stop_wait_s: Option<u64>,
    ) -> Self {
        let def = Self::default();
        Self {
            runtime_grace_s: runtime_grace_s.unwrap_or(def.runtime_grace_s),
            runtime_min_s: runtime_min_s.unwrap_or(def.runtime_min_s),
            stop_timeout_s: stop_timeout_s.unwrap_or(def.stop_timeout_s),
            unit_stop_wait_s: unit_stop_wait_s.unwrap_or(def.unit_stop_wait_s),
        }
        .sanitized()
    }

    /// Clamp every field to its shipped catalog range.
    fn sanitized(self) -> Self {
        Self {
            runtime_grace_s: self
                .runtime_grace_s
                .clamp(CHECK_SLICE_RUNTIME_GRACE_MIN_S, CHECK_SLICE_RUNTIME_GRACE_MAX_S),
            runtime_min_s: self
                .runtime_min_s
                .clamp(CHECK_SLICE_RUNTIME_MIN_MIN_S, CHECK_SLICE_RUNTIME_MIN_MAX_S),
            stop_timeout_s: self
                .stop_timeout_s
                .clamp(CHECK_SLICE_STOP_TIMEOUT_MIN_S, CHECK_SLICE_STOP_TIMEOUT_MAX_S),
            unit_stop_wait_s: self
                .unit_stop_wait_s
                .clamp(CHECK_SLICE_UNIT_STOP_WAIT_MIN_S, CHECK_SLICE_UNIT_STOP_WAIT_MAX_S),
        }
    }

    /// Wall wait duration for `systemctl --user` cleanup calls.
    #[cfg(target_os = "linux")]
    fn unit_stop_wait(self) -> Duration {
        Duration::from_secs(self.sanitized().unit_stop_wait_s)
    }
}

/// Options for running a bounded check in an isolated transient user systemd service ([`capped_in_slice`]).
pub struct CheckSliceOpts<'a> {
    /// Target user systemd slice (e.g. `"fleet-checks.slice"`). Empty string disables isolation and runs directly.
    pub slice: &'a str,
    /// Fixed caller label for [`check_children`] accounting (e.g. `"editcheck"`, `"tick-release-export-check"`).
    pub label: &'a str,
    /// Working directory for the command.
    pub cwd: &'a Path,
    /// Environment passed to the check command.
    pub env: IsolatedEnv<'a>,
    /// Optional stdin bytes piped to the check command.
    pub stdin: Option<&'a [u8]>,
    /// Hard wall timeout.
    pub timeout: Duration,
    /// Maximum bytes captured from each of stdout and stderr.
    pub cap: usize,
    /// Transient unit timeout policy (defaults match `fleetd.check_slice_*` settings).
    pub policy: CheckSlicePolicy,
}

/// The runner is the sole waiter. Open immediately after spawn: on Linux the zombie's io
/// file can become root-owned. The descriptor pins this proc entry, but read nothing until
/// WNOWAIT confirms exit, even if poll reported an error. A missed open stays unknown.
struct Reap {
    program: String,
    subcommand: Option<String>,
    #[cfg(target_os = "linux")]
    io: Option<std::fs::File>,
}

#[cfg(target_os = "linux")]
fn exited_io(child: &mut Child, file: Option<std::fs::File>) -> (Option<u64>, Option<u64>) {
    let Some(mut file) = file else { return (None, None); };
    if !matches!(exited_unreaped(child), Ok(true)) { return (None, None); }
    let mut text = String::new();
    if file.read_to_string(&mut text).is_err() { return (None, None); }
    crate::proc::disk_io(&text)
}

impl Reap {
    fn wait_and_note(self, mut child: Child) -> io::Result<(ExitStatus, IoCounters)> {
        #[cfg(target_os = "linux")]
        let counters = exited_io(&mut child, self.io);
        #[cfg(not(target_os = "linux"))]
        let counters = (None, None);
        let status = child.wait()?;
        note_reaped_child(&self.program, self.subcommand.as_deref(), counters);
        Ok((status, counters))
    }
}

fn is_etxtbsy(err: &io::Error) -> bool { err.kind() == io::ErrorKind::ExecutableFileBusy || err.raw_os_error() == Some(libc::ETXTBSY) }

fn spawn_retry_until(cmd: &mut Command, deadline: Deadline) -> io::Result<Child> {
    #[cfg(unix)]
    crate::nofile::restore_in_bounded_child(cmd);
    loop {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(err) if is_etxtbsy(&err) && !deadline.is_expired() => std::thread::sleep(ETXTBSY_RETRY_WAIT.min(deadline.remaining())),
            Err(err) => return Err(err),
        }
    }
}

pub const QUIET_GIT: &[&str] = &["--no-optional-locks", "-c", "maintenance.auto=false", "-c", "gc.auto=0", "-c", "core.preloadIndex=false"];

/// Global git flags that consume the following word as their operand (shared by hooks and desk refresh).
pub const GIT_OPT_WITH_ARG: &[&str] =
    &["-c", "-C", "--git-dir", "--work-tree", "--namespace", "--super-prefix", "--config-env"];

/// Git subcommands that only read the repository (shared by hooks' dirty-probe cache and desk refresh's reader check).
pub const READONLY_GIT_SUBS: &[&str] = &[
    "status", "log", "diff", "show", "rev-parse", "rev-list", "grep", "ls-files", "ls-tree", "cat-file",
    "for-each-ref", "show-ref", "merge-base", "merge-tree", "symbolic-ref", "describe", "shortlog", "blame",
    "reflog", "check-ignore", "check-attr", "diff-tree", "diff-index", "diff-files", "count-objects", "name-rev",
    "version", "ls-remote",
];

/// Whether a concrete `git` argv (words after `"git"`) is strictly read-only.
/// Fails closed on `-c` / `--config-env`, output/ext-diff/textconv flags, write forms of `symbolic-ref`/`reflog`,
/// and any subcommand outside [`READONLY_GIT_SUBS`] plus the read-only query forms of `branch`, `remote`, `worktree`.
pub fn readonly_git_argv(args: &[&str]) -> bool {
    let mut i = 0;
    let (sub, idx) = loop {
        let Some(&t) = args.get(i) else { return false };
        if t.starts_with("-c") || t == "--config-env" || t.starts_with("--config-env=") {
            return false;
        }
        if GIT_OPT_WITH_ARG.contains(&t) {
            if i + 1 >= args.len() { return false; }
            i += 2;
        } else if t.starts_with('-') {
            i += 1;
        } else {
            break (t, i);
        }
    };
    let rest = &args[idx + 1..];
    for &w in rest.iter().take_while(|&&w| w != "--") {
        if w == "--output" || w.starts_with("--output=") || w == "--ext-diff" || w == "--textconv"
            || (sub == "grep" && (w == "-O" || w.starts_with("-O") || w == "--open-files-in-pager" || w.starts_with("--open-files-in-pager=")))
        {
            return false;
        }
    }
    if sub == "symbolic-ref" {
        let mut pos = 0usize;
        let mut past_dd = false;
        for &w in rest {
            if !past_dd && w == "--" { past_dd = true; continue; }
            if !past_dd && w.starts_with('-') {
                if w == "-d" || w == "--delete" || (w.starts_with('-') && !w.starts_with("--") && w[1..].contains('d')) {
                    return false;
                }
            } else {
                pos += 1;
                if pos > 1 { return false; }
            }
        }
        return true;
    }
    if sub == "reflog" {
        let action = rest.iter().find(|w| !w.starts_with('-')).copied();
        return matches!(action, None | Some("show" | "exists"));
    }
    if READONLY_GIT_SUBS.contains(&sub) {
        return true;
    }
    match sub {
        "branch" => {
            !rest.is_empty()
                && rest.iter().all(|w| {
                    matches!(
                        *w,
                        "--show-current" | "--list" | "-l" | "-a" | "--all" | "-r" | "--remotes" | "-v" | "-vv" | "--verbose" | "--merged" | "--no-merged"
                    )
                })
        }
        "remote" => rest.is_empty() || matches!(rest[0], "-v" | "--verbose" | "get-url" | "show"),
        "worktree" => rest.first().is_some_and(|w| *w == "list"),
        _ => false,
    }
}

/// Variables of git's that change nothing about where a worktree's top is; any other `GIT_*` sends the question to git.
const TOPLEVEL_BLIND_ENV: [&str; 12] = [
    "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM", "GIT_CONFIG_NOSYSTEM", "GIT_TERMINAL_PROMPT", "GIT_OPTIONAL_LOCKS",
    "GIT_NO_REPLACE_OBJECTS", "GIT_NO_LAZY_FETCH", "GIT_EDITOR", "GIT_PAGER", "GIT_ASKPASS", "GIT_SSH", "GIT_SSH_COMMAND",
];

pub fn toplevel_unstarted(cmd: &Command) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStringExt;
    let args: Vec<&OsStr> = cmd.get_args().collect();
    let [globals @ .., verb, flag] = args.as_slice() else { return None };
    // The name alone: a caller that names a program by path, or gives it its own PATH, means that program.
    if *verb != "rev-parse" || *flag != "--show-toplevel" || cmd.get_program() != "git" {
        return None;
    }
    let named = |name: &OsStr| name.to_str().is_some_and(|n| n == "PATH" || (n.starts_with("GIT_") && !TOPLEVEL_BLIND_ENV.contains(&n)));
    if cmd.get_envs().any(|(name, value)| named(name) && (value.is_some() || name == "PATH"))
        || std::env::vars_os().any(|(name, _)| name != "PATH" && named(&name) && !cmd.get_envs().any(|(n, v)| n == name && v.is_none()))
    {
        return None;
    }
    let mut dir = match cmd.get_current_dir() {
        // A directory to start in that is gone fails the start, whatever `-C` says.
        Some(at) if !at.is_dir() => return None,
        Some(at) => std::env::current_dir().ok()?.join(at),
        None => std::env::current_dir().ok()?,
    };
    let mut globals = globals.iter();
    while let Some(word) = globals.next() {
        match word.to_str()? {
            "--no-optional-locks" | "--no-replace-objects" | "--no-pager" => {}
            "-C" => dir.push(globals.next()?),
            "-c" => {
                let (key, _) = globals.next()?.to_str()?.split_once('=')?;
                let quiet = ["maintenance.auto", "gc.auto", "core.preloadindex", "core.fsmonitor", "submodule.recurse", "core.hookspath"];
                if !quiet.iter().any(|q| key.eq_ignore_ascii_case(q)) {
                    return None;
                }
            }
            _ => return None,
        }
    }
    let mut out = crate::revlist_cache::certain_toplevel(&dir)?.into_os_string().into_vec();
    out.push(b'\n');
    Some(out)
}

/// A bounded call's answer. `status` is None when the child or its pipes missed the deadline; then both streams are
/// empty, never a partial answer.
#[derive(Clone, Debug)]
pub struct Bounded { pub status: Option<ExitStatus>, pub out: Vec<u8>, pub err: Vec<u8> }

impl Bounded {
    /// Whether the child exited and its pipes closed inside the deadline.
    pub fn finished(&self) -> bool { self.status.is_some() }
    /// The exit code; None when it missed the deadline or a signal ended it.
    pub fn code(&self) -> Option<i32> { self.status.and_then(|s| s.code()) }
    /// Exited zero inside the deadline.
    pub fn ok(&self) -> bool { self.status.is_some_and(|s| s.success()) }
    pub fn out_text(&self) -> String { String::from_utf8_lossy(&self.out).into_owned() }
    pub fn err_text(&self) -> String { String::from_utf8_lossy(&self.err).into_owned() }
}

/// Run `cmd` (its argv, environment and directory are the caller's; its stdio is set here) with `stdin` fed, killed with
/// its group at `timeout`. Err when it did not start, or the deadline is unrepresentable.
#[track_caller]
pub fn bounded(cmd: &mut Command, stdin: Option<&[u8]>, timeout: Duration) -> io::Result<Bounded> { capped(cmd, stdin, timeout, usize::MAX) }

/// `bounded`, keeping at most `cap` bytes of each stream: past it the pipe is closed, as a reader that stops reading.
///
/// No pre-exec hook: one makes std fork the whole caller, copying its page tables per call. In the hub's front
/// (~0.7-0.9 GB RSS) that fork was 20-57 ms of every child's start, about 230 a minute, and 40 ms p50 of a git call
/// in the suite_c retire replay (fab job_9ddc8786cb669bab67a22ae1, forked, vs job_c7b462b818e50cef00abf63a). So the
/// child is not armed to die with the caller (`PR_SET_PDEATHSIG` is a pre-exec hook).
///
/// The contract is narrower than the hook's, not equivalent to it. Now a child is ended only by:
/// - the deadline's group kill, while the caller lives to enforce it;
/// - a front's stop and its reload's exit tail (`proc::end_children_except`, which walks process groups);
/// - the unit's cgroup, which systemd kills whole when the unit stops or its main process dies
///   (`KillMode=control-group`; a spawned child stays in its caller's cgroup).
///
/// So an ordinary child does NOT die promptly with its parent when the caller runs outside a managed unit (a `fleet` or
/// `fab` CLI killed mid-call leaves its child to run to its own end), or when a reload's exit tail runs out of time (a
/// child the tail did not reach, or one started after its walk, outlives the old front until it ends by itself or the
/// unit stops). A child that must not outlive its parent in those cases arms itself (`proc::die_with_parent`, as
/// `fleetd fold-child` does).
#[track_caller]
pub fn capped(cmd: &mut Command, stdin: Option<&[u8]>, timeout: Duration, cap: usize) -> io::Result<Bounded> {
    capped_inner(cmd, stdin, timeout, cap, false).map(|(answer, _)| answer)
}

/// `capped`, and then whatever the child left running in its group is killed: for a program fleet only asks a question.
#[track_caller]
pub fn capped_and_ended(cmd: &mut Command, stdin: Option<&[u8]>, timeout: Duration, cap: usize) -> io::Result<Bounded> {
    capped_inner(cmd, stdin, timeout, cap, true).map(|(answer, _)| answer)
}

#[track_caller]
fn reap_of(cmd: &Command, pending: Option<String>, pid: u32) -> (Reap, Option<(Site, Instant)>) {
    #[cfg(target_os = "linux")]
    let io = std::fs::File::open(format!("/proc/{pid}/io")).ok();
    #[cfg(not(target_os = "linux"))]
    let _ = pid;
    let (program, subcommand, batch) = if Path::new(cmd.get_program()).file_name() == Some(OsStr::new("git")) {
        let verb = git_subcommand_label(cmd);
        let start = git_started(verb.unwrap_or("other"));
        ("git".to_owned(), verb.map(str::to_owned), (verb == Some("cat-file")).then_some(start))
    } else {
        (cmd.get_program().to_string_lossy().into_owned(), pending, None)
    };
    (Reap { program, subcommand, #[cfg(target_os = "linux")] io }, batch)
}

#[track_caller]
fn capped_inner(
    cmd: &mut Command,
    stdin: Option<&[u8]>,
    timeout: Duration,
    cap: usize,
    end_group: bool,
) -> io::Result<(Bounded, IoCounters)> {
    let pending = take_pending_subcommand();
    let deadline = Deadline::after(timeout).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unrepresentable child deadline"))?;
    if let Some(out) = stdin.is_none().then(|| toplevel_unstarted(cmd)).flatten().filter(|out| out.len() <= cap) {
        use std::os::unix::process::ExitStatusExt;
        return Ok((Bounded { status: Some(ExitStatus::from_raw(0)), out, err: Vec::new() }, IoCounters::default()));
    }
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    { use std::os::unix::process::CommandExt; cmd.process_group(0); }
    let retry_deadline = Deadline::after(ETXTBSY_RETRY_BUDGET).map_or(deadline, |d| if d.instant() < deadline.instant() { d } else { deadline });
    let child = spawn_retry_until(cmd, retry_deadline)?;
    let group = child.id();
    #[cfg(target_os = "linux")]
    let pidfd = open_pidfd(child.id()); // Readiness gets the last available fd before accounting.
    let (reap, batch) = reap_of(cmd, pending, child.id());
    let run = || {
        #[cfg(target_os = "linux")]
        if let Ok(pidfd) = pidfd {
            return capped_poll(child, pidfd, stdin, deadline, cap, reap);
        }
        capped_threads(child, stdin, deadline, cap, reap)
    };
    let (answer, counters) = run()?;
    // The group keeps its number while a member lives; with none left this finds nothing to kill.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if end_group {
        let _ = crate::isolation::kill_process_group(group);
    }
    if let (Some(start), Some(input)) = (batch, stdin) { note_batch(start, cmd, input, &answer); }
    Ok((answer, counters))
}

/// Pipe `producer`'s stdout directly into `consumer`'s stdin via an OS kernel pipe under one shared `timeout`,
/// so the parent never reads `producer`'s output stream into its own memory or `/proc/self/io` `rchar`.
/// Both children lead their own process groups and both are killed on timeout or spawn failure; returns `ok()`
/// only when both exit zero inside `timeout`.
#[track_caller]
pub fn bounded_pipe(producer: &mut Command, consumer: &mut Command, timeout: Duration) -> io::Result<Bounded> {
    let pending = take_pending_subcommand();
    let deadline = Deadline::after(timeout).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unrepresentable child deadline"))?;
    let retry_deadline = Deadline::after(ETXTBSY_RETRY_BUDGET).map_or(deadline, |d| if d.instant() < deadline.instant() { d } else { deadline });
    producer.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    { use std::os::unix::process::CommandExt; producer.process_group(0); }
    let mut prod = spawn_retry_until(producer, retry_deadline)?;
    #[cfg(target_os = "linux")]
    let prod_pidfd = open_pidfd(prod.id());
    let (prod_reap, _) = reap_of(producer, pending, prod.id());
    let Some(prod_out) = prod.stdout.take() else {
        stop(&mut prod);
        return Err(io::Error::other("producer stdout pipe missing"));
    };
    consumer.stdin(Stdio::from(prod_out)).stdout(Stdio::piped()).stderr(Stdio::piped());
    { use std::os::unix::process::CommandExt; consumer.process_group(0); }
    let cons = match spawn_retry_until(consumer, retry_deadline) {
        Ok(c) => c,
        Err(e) => { stop(&mut prod); return Err(e); }
    };
    #[cfg(target_os = "linux")]
    let cons_pidfd = open_pidfd(cons.id());
    let (cons_reap, _) = reap_of(consumer, None, cons.id());
    #[cfg(target_os = "linux")]
    if let (Ok(pf), Ok(cf)) = (prod_pidfd, cons_pidfd) {
        return pipe_poll(prod, pf, prod_reap, cons, cf, cons_reap, deadline);
    }
    pipe_threads(prod, prod_reap, cons, cons_reap, deadline)
}

/// Run a bounded check in a transient user systemd service under `opts.slice` so its child I/O is NOT folded into
/// this process's `/proc/<pid>/io` on `wait()`, while capturing its exact counters from `/proc/$$/io` into
/// [`check_children`]. Falls back cleanly to direct [`capped`] when `opts.slice` is empty or `systemd-run --user` is
/// unavailable, counting the fallback in `CheckChildIo::fallback_runs` without double-billing direct child I/O into
/// isolated `runs`/`read_bytes`/`write_bytes` (since the kernel already folds direct child I/O into the parent resident).
#[track_caller]
pub fn capped_in_slice(
    program: &OsStr,
    args: &[OsString],
    opts: &CheckSliceOpts<'_>,
) -> io::Result<Bounded> {
    #[cfg(target_os = "linux")]
    {
        capped_in_slice_with_sd(systemd_run_for_slice(opts.slice), program, args, opts)
    }
    #[cfg(not(target_os = "linux"))]
    {
        capped_direct_for_check(program, args, opts, "non_linux")
    }
}

#[cfg(target_os = "linux")]
#[track_caller]
fn capped_in_slice_with_sd(
    sd_bin: Result<PathBuf, &'static str>,
    program: &OsStr,
    args: &[OsString],
    opts: &CheckSliceOpts<'_>,
) -> io::Result<Bounded> {
    match sd_bin {
        Ok(bin) => match try_capped_in_slice(&bin, program, args, opts) {
            Ok(res) => res,
            Err(reason) => capped_direct_for_check(program, args, opts, reason),
        },
        Err(reason) => capped_direct_for_check(program, args, opts, reason),
    }
}

#[track_caller]
fn capped_direct_for_check(
    program: &OsStr,
    args: &[OsString],
    opts: &CheckSliceOpts<'_>,
    reason: &'static str,
) -> io::Result<Bounded> {
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(opts.cwd);
    match opts.env {
        IsolatedEnv::Exact(pairs) => {
            cmd.env_clear();
            for (k, v) in pairs {
                cmd.env(k, v);
            }
        }
        IsolatedEnv::InheritWith(pairs) => {
            for (k, v) in pairs {
                cmd.env(k, v);
            }
        }
    }
    set_pending_subcommand(opts.label.to_string());
    let answer = capped(&mut cmd, opts.stdin, opts.timeout, opts.cap)?;
    record_check_fallback(opts.label, reason);
    Ok(answer)
}

#[cfg(target_os = "linux")]
fn valid_slice_name(slice: &str) -> bool {
    !slice.is_empty()
        && slice.ends_with(".slice")
        && !slice.starts_with('-')
        && !slice.contains('/')
        && slice
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@'))
}

#[cfg(target_os = "linux")]
fn find_executable(program: &OsStr) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    let is_exec = |p: &Path| {
        std::fs::metadata(p)
            .ok()
            .is_some_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
    };
    if program.as_bytes().contains(&b'/') {
        let p = Path::new(program);
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            std::env::current_dir().ok()?.join(p)
        };
        return is_exec(&abs).then_some(abs);
    }
    let path_var = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/bin:/usr/bin"));
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(program);
        if is_exec(&cand) {
            return Some(cand);
        }
    }
    None
}

#[cfg(target_os = "linux")]
pub fn systemd_run_for_slice(slice: &str) -> Result<PathBuf, &'static str> {
    use std::os::unix::fs::FileTypeExt;
    if slice.is_empty() {
        return Err("empty_slice");
    }
    if !valid_slice_name(slice) {
        return Err("invalid_slice");
    }
    let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return Err("no_user_bus");
    };
    let sock = Path::new(&xdg).join("systemd").join("private");
    if !std::fs::metadata(&sock).ok().is_some_and(|m| m.file_type().is_socket()) {
        return Err("no_user_bus");
    }
    if !Path::new("/usr/bin/env").is_file() || !Path::new("/bin/sh").is_file() {
        return Err("no_systemd_run");
    }
    find_executable(OsStr::new("systemd-run")).ok_or("no_systemd_run")
}

/// No systemd, no slice: a Mac holds no job to one.
#[cfg(not(target_os = "linux"))]
pub fn systemd_run_for_slice(_slice: &str) -> Result<PathBuf, &'static str> {
    Err("no_systemd_run")
}

#[cfg(target_os = "linux")]
const UNIT_LABEL_MAX_CHARS: usize = 48;
#[cfg(target_os = "linux")]
const WRAPPER_SCRIPT_INIT_CAP: usize = 512;
/// How long a run's folder is kept at least, whoever owns it.
#[cfg(target_os = "linux")]
const CHECK_DIR_KEPT_S: u64 = 3600;

#[cfg(target_os = "linux")]
fn sanitize_unit_label(label: &str) -> String {
    let clean: String = label
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' { b as char } else { '-' })
        .take(UNIT_LABEL_MAX_CHARS)
        .collect();
    if clean.is_empty() { "check".to_string() } else { clean }
}

#[cfg(target_os = "linux")]
struct CheckScratchDir {
    path: PathBuf,
}

#[cfg(target_os = "linux")]
impl CheckScratchDir {
    /// The name carries the owner's pid; a folder is left while that pid lives, and for `CHECK_DIR_KEPT_S` whoever owns
    /// it (an owner in another pid namespace reads as gone here).
    fn sweep_left(base: &Path) {
        let Ok(entries) = std::fs::read_dir(base) else { return };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(rest) = name.to_str().and_then(|n| n.strip_prefix("fleet-check-")) else { continue };
            let mut parts = rest.rsplit('-');
            let seq = parts.next().and_then(|s| s.parse::<u64>().ok());
            let Some(pid) = parts.next().and_then(|s| s.parse::<u32>().ok()).filter(|_| seq.is_some()) else { continue };
            // `DirEntry::metadata` does not follow a link.
            let left = entry.metadata().is_ok_and(|m| {
                m.is_dir() && m.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() >= CHECK_DIR_KEPT_S)
            });
            if left && pid != std::process::id() && !crate::proc::pid_alive(pid) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }

    fn create(label: &str, seq: u64) -> io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        Self::sweep_left(&base);
        let path = base.join(format!(
            "fleet-check-{}-{}-{seq}",
            sanitize_unit_label(label),
            std::process::id()
        ));
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(&path)?;
        Ok(Self { path })
    }
}

#[cfg(target_os = "linux")]
impl Drop for CheckScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(target_os = "linux")]
fn push_sh_single_quoted(buf: &mut Vec<u8>, raw: &[u8]) -> bool {
    if raw.contains(&0) {
        return false;
    }
    buf.push(b'\'');
    for &b in raw {
        if b == b'\'' {
            buf.extend_from_slice(b"'\\''");
        } else {
            buf.push(b);
        }
    }
    buf.push(b'\'');
    true
}

#[cfg(target_os = "linux")]
fn build_check_wrapper_script(
    started_path: &Path,
    io_path: &Path,
    abs_cwd: &Path,
    env: &[(OsString, OsString)],
    resolved_program: &Path,
    args: &[OsString],
) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    let mut script = Vec::with_capacity(WRAPPER_SCRIPT_INIT_CAP);
    script.extend_from_slice(b"#!/bin/sh\n: > ");
    if !push_sh_single_quoted(&mut script, started_path.as_os_str().as_bytes()) {
        return None;
    }
    // The script holds the asker's environment, so it goes as soon as the shell has it open: nothing is left to remove
    // when the asking process ends before its `Drop`.
    script.extend_from_slice(b"\nrm -f -- \"$0\"\ncd ");
    if !push_sh_single_quoted(&mut script, abs_cwd.as_os_str().as_bytes()) {
        return None;
    }
    script.extend_from_slice(b" || exit 126\n/usr/bin/env -i");
    for (k, v) in env {
        let kb = k.as_bytes();
        let vb = v.as_bytes();
        if kb.is_empty() || kb.contains(&b'=') || kb.contains(&0) || vb.contains(&0) {
            return None;
        }
        let mut kv = Vec::with_capacity(kb.len() + 1 + vb.len());
        kv.extend_from_slice(kb);
        kv.push(b'=');
        kv.extend_from_slice(vb);
        script.push(b' ');
        if !push_sh_single_quoted(&mut script, &kv) {
            return None;
        }
    }
    script.extend_from_slice(b" /bin/sh -c 'exec \"$@\"' _ ");
    if !push_sh_single_quoted(&mut script, resolved_program.as_os_str().as_bytes()) {
        return None;
    }
    for arg in args {
        script.push(b' ');
        if !push_sh_single_quoted(&mut script, arg.as_bytes()) {
            return None;
        }
    }
    script.extend_from_slice(
        b"\nrc=$?\nwhile IFS= read -r l; do printf '%s\\n' \"$l\"; done < /proc/$$/io > ",
    );
    if !push_sh_single_quoted(&mut script, io_path.as_os_str().as_bytes()) {
        return None;
    }
    script.extend_from_slice(b" 2>/dev/null || :\nexit \"$rc\"\n");
    Some(script)
}

#[cfg(target_os = "linux")]
fn read_check_io_receipt(path: &Path) -> (Option<u64>, Option<u64>) {
    let Ok((bytes, _)) = crate::fs::read_no_follow(path, 8192, false) else {
        return (None, None);
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return (None, None);
    };
    crate::proc::disk_io(text)
}

#[cfg(target_os = "linux")]
pub fn stop_transient_unit(unit: &str, stop_wait: Duration) {
    let Some(systemctl) = find_executable(OsStr::new("systemctl")) else {
        return;
    };
    let _ = stop_transient_unit_with(&systemctl, unit, stop_wait);
}

#[cfg(target_os = "linux")]
fn stop_transient_unit_with(systemctl: &Path, unit: &str, stop_wait: Duration) -> (bool, bool) {
    let mut kill = Command::new(systemctl);
    kill.args(["--user", "kill", "--kill-whom=all", "--signal=SIGKILL", unit]);
    let kill_done = capped(&mut kill, None, stop_wait, 1024).is_ok_and(|b| b.finished());
    let mut stop = Command::new(systemctl);
    stop.args(["--user", "stop", unit]);
    let stop_done = capped(&mut stop, None, stop_wait, 1024).is_ok_and(|b| b.finished());
    (kill_done, stop_done)
}

#[cfg(target_os = "linux")]
fn resolve_slice_program(program: &OsStr) -> Option<PathBuf> {
    let p = Path::new(program);
    if p == Path::new("/proc/self/exe") || p == Path::new("/proc/thread-self/exe") {
        return Some(PathBuf::from(format!("/proc/{}/exe", std::process::id())));
    }
    find_executable(program)
}

/// Attempt to run inside a transient user systemd service. Returns `Err(reason)` if setup or systemd launch
/// itself failed before the check started, signalling the caller to fall back to direct [`capped`].
#[cfg(target_os = "linux")]
#[track_caller]
fn try_capped_in_slice(
    systemd_run_bin: &Path,
    program: &OsStr,
    args: &[OsString],
    opts: &CheckSliceOpts<'_>,
) -> Result<io::Result<Bounded>, &'static str> {
    use std::os::unix::fs::OpenOptionsExt;
    let abs_cwd = if opts.cwd.is_absolute() {
        opts.cwd.to_path_buf()
    } else {
        std::env::current_dir().map_err(|_| "setup_failed")?.join(opts.cwd)
    };
    if !abs_cwd.is_dir() {
        return Ok(Err(io::Error::new(
            io::ErrorKind::NotFound,
            "working directory does not exist",
        )));
    }
    let resolved_program = resolve_slice_program(program).ok_or("setup_failed")?;
    let seq = CHECK_SLICE_SEQ.fetch_add(1, Ordering::Relaxed);
    let scratch = CheckScratchDir::create(opts.label, seq).map_err(|_| "setup_failed")?;
    let started_path = scratch.path.join("started");
    let io_path = scratch.path.join("io");
    let run_sh_path = scratch.path.join("run.sh");

    let effective_env: Vec<(OsString, OsString)> = match opts.env {
        IsolatedEnv::Exact(pairs) => pairs.to_vec(),
        IsolatedEnv::InheritWith(overrides) => {
            let mut merged: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
            for (k, v) in overrides {
                merged.insert(k.clone(), v.clone());
            }
            merged.into_iter().collect()
        }
    };
    let script = build_check_wrapper_script(
        &started_path,
        &io_path,
        &abs_cwd,
        &effective_env,
        &resolved_program,
        args,
    )
    .ok_or("setup_failed")?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&run_sh_path)
        .map_err(|_| "setup_failed")?;
    file.write_all(&script).map_err(|_| "setup_failed")?;
    drop(file);

    let policy = opts.policy.sanitized();
    let unit = format!(
        "fleet-check-{}-{}-{seq}.service",
        sanitize_unit_label(opts.label),
        std::process::id()
    );
    let runtime_max_s = opts
        .timeout
        .as_secs()
        .saturating_add(policy.runtime_grace_s)
        .max(policy.runtime_min_s);
    let mut sd = Command::new(systemd_run_bin);
    sd.args(["--user", "--wait", "--pipe", "--quiet", "--collect"]);
    sd.arg(format!("--slice={}", opts.slice));
    sd.arg(format!("--unit={unit}"));
    sd.arg("--working-directory=/");
    sd.arg("--property=KillMode=control-group");
    sd.arg(format!("--property=TimeoutStopSec={}", policy.stop_timeout_s));
    sd.arg(format!("--property=RuntimeMaxSec={runtime_max_s}"));
    sd.arg("--");
    sd.arg("/bin/sh");
    sd.arg(&run_sh_path);

    set_pending_subcommand(format!("slice:{}", opts.label));
    let answer = capped(&mut sd, opts.stdin, opts.timeout, opts.cap).map_err(|_| "spawn_failed")?;
    if !answer.finished() {
        stop_transient_unit(&unit, policy.unit_stop_wait());
        record_check_io(opts.label, read_check_io_receipt(&io_path));
        return Ok(Ok(answer));
    }
    if !started_path.exists() {
        return Err("unit_not_started");
    }
    record_check_io(opts.label, read_check_io_receipt(&io_path));
    Ok(Ok(answer))
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn open_pidfd(pid: u32) -> io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let raw = libc::pid_t::try_from(pid).ok().filter(|&p| p > 0).ok_or_else(|| io::Error::other("child pid out of range"))?;
    // SAFETY: pidfd_open(2) takes a positive pid and flags (0 => CLOEXEC) and returns a new fd or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw, 0 as libc::c_uint) };
    if fd < 0 { return Err(io::Error::last_os_error()); }
    // SAFETY: `fd` is a newly created valid descriptor owned solely by this caller.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as libc::c_int) })
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn set_nonblocking(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: `fd` is an open descriptor owned by this call; F_GETFL takes no pointer.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: `fd` is still open; F_SETFL takes the integer flags by value.
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
struct PollSet<const N: usize> {
    pfds: [libc::pollfd; N],
    len: usize,
}

#[cfg(target_os = "linux")]
impl<const N: usize> PollSet<N> {
    fn new() -> Self { Self { pfds: [libc::pollfd { fd: -1, events: 0, revents: 0 }; N], len: 0 } }
    fn push(&mut self, fd: libc::c_int, events: libc::c_short) -> usize {
        let idx = self.len;
        self.pfds[idx] = libc::pollfd { fd, events, revents: 0 };
        self.len += 1;
        idx
    }
    fn opt<F: std::os::fd::AsRawFd>(&mut self, pipe: &Option<F>, events: libc::c_short) -> Option<usize> {
        pipe.as_ref().map(|p| self.push(p.as_raw_fd(), events))
    }
    fn ready(&self, idx: Option<usize>) -> bool { idx.is_some_and(|i| self.pfds[i].revents != 0) }
    #[allow(unsafe_code)]
    fn wait(&mut self, rem: Duration) -> io::Result<bool> {
        let ms = rem.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
        // SAFETY: `pfds[..len]` holds valid pollfd entries for the duration of the syscall.
        let n = unsafe { libc::poll(self.pfds.as_mut_ptr(), self.len as libc::nfds_t, ms) };
        if n < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted { Ok(false) } else { Err(e) };
        }
        Ok(n > 0)
    }
}

/// Drain pipes, feed stdin, and wait for child exit in one poll(2) loop on Linux: zero helper threads,
/// zero 5 ms polling sleeps, while keeping the leader unreaped until its pipes close or the deadline hits.
#[cfg(target_os = "linux")]
fn capped_poll(
    mut child: Child,
    pidfd: std::os::fd::OwnedFd,
    stdin: Option<&[u8]>,
    deadline: Deadline,
    cap: usize,
    reap: Reap,
) -> io::Result<(Bounded, IoCounters)> {
    use std::os::fd::AsRawFd;
    let mut in_pipe = stdin.filter(|b| !b.is_empty()).and_then(|_| child.stdin.take());
    if in_pipe.is_none() { drop(child.stdin.take()); }
    let mut out_pipe = (cap > 0).then(|| child.stdout.take()).flatten();
    if out_pipe.is_none() { drop(child.stdout.take()); }
    let mut err_pipe = (cap > 0).then(|| child.stderr.take()).flatten();
    if err_pipe.is_none() { drop(child.stderr.take()); }
    for fd in [in_pipe.as_ref().map(|p| p.as_raw_fd()), out_pipe.as_ref().map(|p| p.as_raw_fd()), err_pipe.as_ref().map(|p| p.as_raw_fd())].into_iter().flatten() {
        if let Err(e) = set_nonblocking(fd) { stop(&mut child); return Err(e); }
    }
    let stdin_bytes = stdin.unwrap_or(&[]);
    let (mut written, mut out, mut err, mut exited) = (0usize, Vec::new(), Vec::new(), false);
    let mut buf = [0u8; 8192];
    while !exited || out_pipe.is_some() || err_pipe.is_some() || in_pipe.is_some() {
        let rem = deadline.remaining();
        if rem.is_zero() { break; }
        let mut set = PollSet::<4>::new();
        let i_pid = (!exited).then(|| set.push(pidfd.as_raw_fd(), libc::POLLIN));
        let i_in = set.opt(&in_pipe, libc::POLLOUT);
        let i_out = set.opt(&out_pipe, libc::POLLIN);
        let i_err = set.opt(&err_pipe, libc::POLLIN);
        match set.wait(rem) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => { stop(&mut child); return Err(e); }
        }
        if let Some(i) = i_in.filter(|&i| set.pfds[i].revents != 0) {
            if set.pfds[i].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                in_pipe = None;
            } else if let Some(ref mut p) = in_pipe {
                loop {
                    match p.write(&stdin_bytes[written..]) {
                        Ok(0) => { in_pipe = None; break; }
                        Ok(k) => { written += k; if written >= stdin_bytes.len() { in_pipe = None; break; } }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => { in_pipe = None; break; }
                    }
                }
            }
        }
        if set.ready(i_out) {
            drain_nonblocking(&mut out_pipe, &mut out, cap, &mut buf);
        }
        if set.ready(i_err) {
            drain_nonblocking(&mut err_pipe, &mut err, cap, &mut buf);
        }
        if set.ready(i_pid) {
            exited = true;
        }
    }
    if !exited || out_pipe.is_some() || err_pipe.is_some() || in_pipe.is_some() {
        stop(&mut child);
        return Ok((Bounded { status: None, out: Vec::new(), err: Vec::new() }, (None, None)));
    }
    let (status, counters) = reap.wait_and_note(child)?;
    Ok((Bounded { status: Some(status), out, err }, counters))
}

#[cfg(target_os = "linux")]
fn drain_nonblocking<R: Read>(pipe: &mut Option<R>, dst: &mut Vec<u8>, cap: usize, buf: &mut [u8]) {
    let Some(ref mut p) = pipe else { return; };
    loop {
        let want = cap.saturating_sub(dst.len());
        if want == 0 { *pipe = None; return; }
        let take = want.min(buf.len());
        match p.read(&mut buf[..take]) {
            Ok(0) => { *pipe = None; return; }
            Ok(k) => { dst.extend_from_slice(&buf[..k]); if dst.len() >= cap { *pipe = None; return; } }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
            Err(_) => { *pipe = None; return; }
        }
    }
}

fn capped_threads(
    mut child: Child,
    stdin: Option<&[u8]>,
    deadline: Deadline,
    cap: usize,
    reap: Reap,
) -> io::Result<(Bounded, IoCounters)> {
    // Written beside the reads, so input larger than the pipe never blocks the bound; dropped, it closes stdin.
    let feed = stdin.zip(child.stdin.take()).map(|(bytes, mut pipe)| {
        let bytes = bytes.to_vec();
        std::thread::spawn(move || { let _ = pipe.write_all(&bytes); })
    });
    let prog = Path::new(&reap.program).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| reap.program.clone());
    let (out, err) = (drain(child.stdout.take(), cap, &prog), drain(child.stderr.take(), cap, &prog));
    let mut exited = false;
    while !deadline.is_expired() {
        match exited_unreaped(&mut child) {
            Ok(true) => { exited = true; break; }
            Ok(false) => std::thread::sleep(POLL.min(deadline.remaining())),
            Err(e) => { stop(&mut child); return Err(e); }
        }
    }
    // Reaping the child need not close its pipes: a member it left behind may hold them. Await them inside the deadline.
    while exited && (!out.is_finished() || !err.is_finished() || feed.as_ref().is_some_and(|f| !f.is_finished())) {
        if deadline.is_expired() { exited = false; break; }
        std::thread::sleep(POLL.min(deadline.remaining()));
    }
    if !exited {
        stop(&mut child);
        return Ok((Bounded { status: None, out: Vec::new(), err: Vec::new() }, (None, None)));
    }
    let (status, counters) = reap.wait_and_note(child)?;
    if let Some(feed) = feed { let _ = feed.join(); }
    Ok((Bounded { status: Some(status), out: out.join().unwrap_or_default(), err: err.join().unwrap_or_default() }, counters))
}

fn finish_pipe(
    prod: Child,
    prod_reap: Reap,
    cons: Child,
    cons_reap: Reap,
    cons_out: Vec<u8>,
    cons_err: Vec<u8>,
    prod_err: Vec<u8>,
) -> io::Result<Bounded> {
    let (prod_status, _) = prod_reap.wait_and_note(prod)?;
    let (cons_status, _) = cons_reap.wait_and_note(cons)?;
    if !prod_status.success() {
        let err = if !prod_err.is_empty() { prod_err } else { cons_err };
        return Ok(Bounded { status: Some(prod_status), out: Vec::new(), err });
    }
    Ok(Bounded { status: Some(cons_status), out: cons_out, err: cons_err })
}

#[cfg(target_os = "linux")]
fn pipe_poll(
    mut prod: Child,
    prod_pidfd: std::os::fd::OwnedFd,
    prod_reap: Reap,
    mut cons: Child,
    cons_pidfd: std::os::fd::OwnedFd,
    cons_reap: Reap,
    deadline: Deadline,
) -> io::Result<Bounded> {
    use std::os::fd::AsRawFd;
    let mut out_pipe = cons.stdout.take();
    let mut err_pipe = cons.stderr.take();
    let mut perr_pipe = prod.stderr.take();
    for fd in [out_pipe.as_ref().map(|p| p.as_raw_fd()), err_pipe.as_ref().map(|p| p.as_raw_fd()), perr_pipe.as_ref().map(|p| p.as_raw_fd())].into_iter().flatten() {
        if let Err(e) = set_nonblocking(fd) { stop(&mut prod); stop(&mut cons); return Err(e); }
    }
    let (mut out, mut err, mut perr) = (Vec::new(), Vec::new(), Vec::new());
    let (mut prod_exited, mut cons_exited) = (false, false);
    let mut buf = [0u8; 8192];
    while !prod_exited || !cons_exited || out_pipe.is_some() || err_pipe.is_some() || perr_pipe.is_some() {
        let rem = deadline.remaining();
        if rem.is_zero() { break; }
        let mut set = PollSet::<5>::new();
        let i_pp = (!prod_exited).then(|| set.push(prod_pidfd.as_raw_fd(), libc::POLLIN));
        let i_cp = (!cons_exited).then(|| set.push(cons_pidfd.as_raw_fd(), libc::POLLIN));
        let i_out = set.opt(&out_pipe, libc::POLLIN);
        let i_err = set.opt(&err_pipe, libc::POLLIN);
        let i_perr = set.opt(&perr_pipe, libc::POLLIN);
        match set.wait(rem) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => { stop(&mut prod); stop(&mut cons); return Err(e); }
        }
        if set.ready(i_out) { drain_nonblocking(&mut out_pipe, &mut out, usize::MAX, &mut buf); }
        if set.ready(i_err) { drain_nonblocking(&mut err_pipe, &mut err, usize::MAX, &mut buf); }
        if set.ready(i_perr) { drain_nonblocking(&mut perr_pipe, &mut perr, usize::MAX, &mut buf); }
        if set.ready(i_pp) { prod_exited = true; }
        if set.ready(i_cp) { cons_exited = true; }
    }
    if !prod_exited || !cons_exited || out_pipe.is_some() || err_pipe.is_some() || perr_pipe.is_some() {
        stop(&mut prod); stop(&mut cons);
        return Ok(Bounded { status: None, out: Vec::new(), err: Vec::new() });
    }
    finish_pipe(prod, prod_reap, cons, cons_reap, out, err, perr)
}

fn pipe_threads(
    mut prod: Child,
    prod_reap: Reap,
    mut cons: Child,
    cons_reap: Reap,
    deadline: Deadline,
) -> io::Result<Bounded> {
    let (out, err, perr) = (
        drain(cons.stdout.take(), usize::MAX, &cons_reap.program),
        drain(cons.stderr.take(), usize::MAX, &cons_reap.program),
        drain(prod.stderr.take(), usize::MAX, &prod_reap.program),
    );
    let (mut prod_exited, mut cons_exited) = (false, false);
    while !deadline.is_expired() && (!prod_exited || !cons_exited) {
        if !prod_exited {
            match exited_unreaped(&mut prod) { Ok(b) => prod_exited = b, Err(e) => { stop(&mut prod); stop(&mut cons); return Err(e); } }
        }
        if !cons_exited {
            match exited_unreaped(&mut cons) { Ok(b) => cons_exited = b, Err(e) => { stop(&mut prod); stop(&mut cons); return Err(e); } }
        }
        if !prod_exited || !cons_exited { std::thread::sleep(POLL.min(deadline.remaining())); }
    }
    let mut done = prod_exited && cons_exited;
    while done && (!out.is_finished() || !err.is_finished() || !perr.is_finished()) {
        if deadline.is_expired() { done = false; break; }
        std::thread::sleep(POLL.min(deadline.remaining()));
    }
    if !done {
        stop(&mut prod); stop(&mut cons);
        return Ok(Bounded { status: None, out: Vec::new(), err: Vec::new() });
    }
    finish_pipe(prod, prod_reap, cons, cons_reap, out.join().unwrap_or_default(), err.join().unwrap_or_default(), perr.join().unwrap_or_default())
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>, cap: usize, prog: &str) -> JoinHandle<Vec<u8>> {
    let name = format!("child:{prog}");
    std::thread::spawn(move || {
        crate::dutyio::fold(&name, move || {
            let mut bytes = Vec::new();
            if let Some(pipe) = pipe { let _ = pipe.take(u64::try_from(cap).unwrap_or(u64::MAX)).read_to_end(&mut bytes); }
            bytes
        })
    })
}

/// Kill the child's whole group, then reap the leader.
fn stop(child: &mut Child) { kill_group(child); let _ = child.kill(); let _ = child.wait(); }

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn kill_group(child: &Child) { let _ = crate::isolation::kill_process_group(child.id()); }
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn kill_group(_child: &Child) {}

/// Whether the child has exited, leaving it unreaped (waitid WNOWAIT), so its pid still names its group.
/// The caller must be the sole waiter for this child.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(unsafe_code)]
pub fn exited_unreaped(child: &mut Child) -> io::Result<bool> {
    let pid = libc::id_t::try_from(child.id()).map_err(|_| io::Error::other("child pid out of range"))?;
    // SAFETY: siginfo_t is plain old data for which all-zero bytes are a valid value.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a valid, writable siginfo_t for the whole call; WNOWAIT leaves the child waitable for std.
    if unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(target_os = "linux")]
    // SAFETY: waitid filled `info` (or left it zeroed under WNOHANG); si_pid reads the field it set for SIGCHLD.
    let reported_pid = unsafe { info.si_pid() };
    #[cfg(target_os = "macos")]
    let reported_pid = info.si_pid;
    Ok(reported_pid != 0)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn exited_unreaped(child: &mut Child) -> io::Result<bool> { child.try_wait().map(|s| s.is_some()) }

/// Let the child's existing deadline loop feed stdin even when the reader stalls.
#[cfg(unix)]
pub fn nonblocking_stdin(pipe: &std::process::ChildStdin) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    set_nonblocking(pipe.as_raw_fd())
}

/// Take at most one buffer of diagnostic bytes from a child-owned stderr pipe without waiting for EOF.
/// Consumes the read end; an empty pipe is a successful read of zero bytes even if a writer is still open.
#[cfg(unix)]
pub fn take_available_stderr(mut pipe: std::process::ChildStderr, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::fd::{AsFd, AsRawFd};
    set_nonblocking(pipe.as_fd().as_raw_fd())?;
    match pipe.read(buf) { Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(0), result => result }
}

#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("infra-child-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(script);
        cmd
    }

    /// `env K=V ... PROG` unwraps to PROG's index and pairs; anything env itself interprets stays env's.
    #[test]
    fn env_exec_unwraps_plain_assignments_only() {
        let argv = |w: &[&str]| w.iter().map(|s| (*s).to_owned()).collect::<Vec<String>>();
        assert_eq!(
            env_exec(&argv(&["env", "GIT_CONFIG_GLOBAL=/dev/null", "git", "-C", "/r", "log"])),
            Some((2, vec![("GIT_CONFIG_GLOBAL".to_owned(), "/dev/null".to_owned())]))
        );
        assert_eq!(env_exec(&argv(&["env", "git", "status"])), Some((1, vec![])));
        assert_eq!(
            env_exec(&argv(&["env", "A=1", "B=x=y", "--", "fab", "job"])),
            Some((4, vec![("A".to_owned(), "1".to_owned()), ("B".to_owned(), "x=y".to_owned())]))
        );
        for stays in [
            &["git", "status"][..],
            &["env", "-i", "HOME=/h", "bash"][..],
            &["env", "--ignore-signal=CHLD", "t"][..],
            &["env", "-S", "sh ./g.sh"][..],
            &["env", "K=V"][..],
            &["env", "K=V", "-"][..],
        ] {
            assert_eq!(env_exec(&argv(stays)), None, "{stays:?} must spawn env itself");
        }
    }

    /// A reap that comes past 2 s is still waited for: `dead` waits the reap itself, never a wall clock of its own.
    /// danger: false-green: with a wall clock of its own it answers "not dead" at 2 s on a busy node, and the test that
    /// calls it reads a grandchild still running as one it killed.
    #[test]
    fn a_reap_that_comes_past_two_seconds_is_still_waited_for() {
        let dir = scratch("deadtooth");
        let pids = dir.join("gc");
        // The grandchild leaves at 8 s and its parent reaps it; that reap is the event, and it comes past 2 s.
        let mut cmd = sh(&format!("sleep 8 & echo $! > {}; wait", pids.display()));
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = cmd.spawn().expect("spawn the sleeper");
        let gc_pid = pid_in(&pids);
        let dead = dead(gc_pid);
        let _ = std::process::Command::new("kill").arg("-9").arg(gc_pid.to_string()).status();
        let _ = std::process::Command::new("kill").arg("-9").arg(child.id().to_string()).status();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(dir);
        assert!(dead, "dead answered before the reap of {gc_pid}");
    }

    /// The pid a test child wrote to `file`, waited for briefly (the child writes it as it starts).
    fn pid_in(file: &Path) -> i32 {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(pid) = std::fs::read_to_string(file).ok().and_then(|t| t.trim().parse().ok()) {
                return pid;
            }
            assert!(Instant::now() < until, "no pid in {}", file.display());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Gone or a zombie awaiting its new parent's reap: either way no longer running. The wait is for the reap itself
    /// (`crate::testwait`, one look every 2 ms), never a wall-clock guess of how long the parent takes to reap.
    fn dead(pid: i32) -> bool {
        crate::testwait::seen(|| {
            let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next()));
            matches!(state, None | Some('Z') | Some('X')).then_some(())
        })
        .is_some()
    }

    #[test]
    fn a_never_ending_child_and_its_grandchild_die_at_the_deadline() {
        let dir = scratch("hang");
        let pids = dir.join("grandchild");
        let script = format!("sleep 600 & echo $! > {}; echo partial; wait", pids.display());
        let started = Instant::now();
        let got = bounded(&mut sh(&script), None, Duration::from_millis(250)).unwrap();
        let took = started.elapsed();
        assert!(!got.finished() && got.code().is_none(), "{got:?}");
        assert!(got.out.is_empty() && got.err.is_empty(), "nothing written before the deadline is returned: {got:?}");
        assert!(took < Duration::from_secs(60), "returned at the deadline, not at the child's end: {took:?}");
        let grandchild = pid_in(&pids);
        let alive = !dead(grandchild);
        if alive {
            // A red run leaves no sleeper behind.
            let _ = std::process::Command::new("kill").arg("-9").arg(grandchild.to_string()).status();
        }
        assert!(!alive, "the grandchild {grandchild} outlived the deadline");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn output_held_past_the_deadline_by_a_lingering_grandchild_is_not_an_answer() {
        let dir = scratch("late");
        let pids = dir.join("grandchild");
        // The child exits at once; a grandchild keeps its stdout and writes after the deadline.
        let script = format!("(sleep 1; echo late) & echo $! > {}; echo early", pids.display());
        // Waiting for the grandchild would answer: its status and both lines. The empty answer is the proof, whatever the clock.
        let got = bounded(&mut sh(&script), None, Duration::from_millis(250)).unwrap();
        assert!(got.status.is_none() && got.out.is_empty(), "early output is not returned as the answer: {got:?}");
        let grandchild = pid_in(&pids);
        let alive = !dead(grandchild);
        if alive {
            let _ = std::process::Command::new("kill").arg("-9").arg(grandchild.to_string()).status();
        }
        assert!(!alive, "the grandchild {grandchild} holding the pipe outlived the deadline");
        let _ = std::fs::remove_dir_all(dir);
    }

    thread_local! {
        static FORKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    extern "C" fn count_fork() {
        FORKS.with(|n| n.set(n.get() + 1));
    }

    /// The forks this thread has made: a pthread_atfork prepare hook runs in the thread that forks, and glibc's
    /// posix_spawn (clone with CLONE_VFORK) runs none.
    #[allow(unsafe_code)]
    fn forks_on_this_thread() -> u64 {
        static ARMED: std::sync::Once = std::sync::Once::new();
        // SAFETY: registers a prepare handler that touches only the forking thread's own counter.
        ARMED.call_once(|| assert_eq!(unsafe { libc::pthread_atfork(Some(count_fork), None, None) }, 0));
        FORKS.with(std::cell::Cell::get)
    }

    /// A bounded child is spawned without a fork, answers whole, leads its own process group, and stays in its caller's
    /// cgroup, so a unit's stop still ends it.
    #[test]
    #[allow(unsafe_code)]
    fn a_bounded_child_never_forks_its_caller_and_stays_in_its_cgroup() {
        let before = forks_on_this_thread();
        let mut hooked = sh("exit 0");
        // SAFETY: an empty hook, only to make std take its fork path: the census must see a fork, or it proves nothing.
        unsafe { std::os::unix::process::CommandExt::pre_exec(&mut hooked, || Ok(())) };
        assert!(hooked.status().unwrap().success());
        assert!(forks_on_this_thread() > before, "the fork census must see a hooked spawn's fork");
        let before = forks_on_this_thread();
        let got = bounded(&mut sh("cat; echo oops >&2; exit 3"), Some(b"fed"), Duration::from_secs(10)).unwrap();
        assert_eq!((got.code(), got.out_text().as_str(), got.err_text().as_str()), (Some(3), "fed", "oops\n"));
        let got = capped(&mut sh("cat /proc/$$/stat; cat /proc/$$/cgroup"), None, Duration::from_secs(10), 1 << 16).unwrap();
        assert_eq!(forks_on_this_thread(), before, "a bounded child forked its caller");
        let text = got.out_text();
        let (stat, cgroup) = text.split_once('\n').unwrap();
        let fields: Vec<&str> = stat.rsplit_once(") ").unwrap().1.split(' ').collect();
        assert_eq!(fields[2], stat.split(' ').next().unwrap(), "the child leads its own process group: {stat}");
        assert_eq!(cgroup.trim_end(), std::fs::read_to_string("/proc/self/cgroup").unwrap().trim_end(), "the child left its caller's cgroup");
    }

    // danger: stuck: raising 1024->8192 on the Linux hub must not reintroduce 20-57ms fork() into child::capped on 230 git/min.
    #[test]
    fn bounded_child_stays_fork_free_after_linux_1024_nofile_raise() {
        const CHILD_ENV: &str = "FLEETD_INFRA_NOFILE_1024_NOFORK";
        if std::env::var_os(CHILD_ENV).is_some() {
            let cur = crate::nofile::current().unwrap();
            assert_eq!(cur.soft, 1024);
            let target = 4096u64.min(cur.hard);
            assert!(target > 1024);
            assert!(matches!(
                crate::nofile::raise_soft_limit(target).unwrap(),
                crate::nofile::RaiseOutcome::Raised { from: 1024, to, .. } if to == target
            ));
            let before = forks_on_this_thread();
            let got = bounded(&mut sh("exit 0"), None, Duration::from_secs(10)).unwrap();
            assert!(got.ok());
            assert_eq!(forks_on_this_thread(), before, "child::bounded must stay fork-free on Linux after 1024->raise");
            // Long-lived/isolated children still restore 1024.
            let mut iso = sh("ulimit -Sn");
            crate::isolation::configure_child_isolation(&mut iso, &[], None).unwrap();
            let out = iso.output().unwrap();
            assert!(out.status.success());
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1024");
            return;
        }
        let host = crate::nofile::current().unwrap();
        if !crate::nofile::is_infinity(host.hard) && host.hard <= 1024 {
            crate::not_run_here!("needs a hard limit above 1024 open files");
            return;
        }
        let out = Command::new("/bin/sh")
            .args(["-c", "ulimit -Sn 1024 && exec \"$1\" --exact child::tests::bounded_child_stays_fork_free_after_linux_1024_nofile_raise --nocapture", "sh"])
            .arg(std::env::current_exe().unwrap())
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "stdout={}\nstderr={}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn check_wrapper_script_captures_proc_io_and_preserves_dollar_env() {
        let dir = scratch("wrapper-script");
        let started = dir.join("started");
        let io_file = dir.join("io");
        let run_sh = dir.join("run.sh");
        let env = vec![
            (OsString::from("VAL"), OsString::from("lit$HOME/${USER}/'q'")),
            (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
        ];
        let args = vec![
            OsString::from("-c"),
            OsString::from("in=$(cat); printf '%s|%s' \"$in\" \"$VAL\"; dd if=/dev/zero bs=65536 count=16 of=/dev/null 2>/dev/null; exit 4"),
        ];
        let script = build_check_wrapper_script(
            &started,
            &io_file,
            &dir,
            &env,
            Path::new("/bin/sh"),
            &args,
        )
        .expect("script built");
        std::fs::write(&run_sh, &script).unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.arg(&run_sh);
        let got = bounded(&mut cmd, Some(b"pipe-data"), Duration::from_secs(10)).unwrap();
        assert_eq!(got.code(), Some(4), "{got:?}");
        assert_eq!(got.out_text(), "pipe-data|lit$HOME/${USER}/'q'");
        assert!(started.exists(), "started marker created");
        assert!(!run_sh.exists(), "the script, which holds the environment, is gone once it runs");
        // Device-to-device copies touch no disk, so only that the receipt parses is asserted here.
        let (read, write) = read_check_io_receipt(&io_file);
        assert!(read.is_some() && write.is_some(), "the receipt reads: {read:?} {write:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn try_capped_in_slice_resolves_proc_self_exe_to_parent_image_not_sh() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("self-exe-wrapper");
        let fake_ok = dir.join("fake-systemd-run-ok");
        std::fs::write(
            &fake_ok,
            "#!/bin/sh\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = \"--\" ]; then shift; break; fi\n  shift\ndone\nexec \"$@\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_ok, std::fs::Permissions::from_mode(0o700)).unwrap();

        let test_name = "child::tests::try_capped_in_slice_resolves_proc_self_exe_to_parent_image_not_sh";
        let args = vec![
            OsString::from("--list"),
            OsString::from("--exact"),
            OsString::from(test_name),
        ];
        let env = vec![(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))];
        let opts = CheckSliceOpts {
            slice: "fleet-checks.slice",
            label: "test-self-exe",
            cwd: &dir,
            env: IsolatedEnv::Exact(&env),
            stdin: None,
            timeout: Duration::from_secs(10),
            cap: 1 << 16,
            policy: CheckSlicePolicy::default(),
        };
        for self_path in ["/proc/self/exe", "/proc/thread-self/exe"] {
            let got = try_capped_in_slice(&fake_ok, OsStr::new(self_path), &args, &opts)
                .expect("wrapper launched")
                .unwrap();
            assert_eq!(got.code(), Some(0), "{self_path} must exec parent binary, not /bin/sh: {got:?}");
            assert!(
                got.out_text().contains(test_name),
                "{self_path} output did not come from parent test binary: {}",
                got.out_text()
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
