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

fn note_reaped_child(program: &str, subcommand: Option<&str>, (read, write): (Option<u64>, Option<u64>)) {
    let mut guard = REAPED_CHILDREN.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(BTreeMap::new);
    let key = (program.to_string(), subcommand.unwrap_or("").to_string());
    let (count, reads, writes) = map.entry(key).or_insert((0, Some(0), Some(0)));
    *count += 1;
    *reads = reads.zip(read).and_then(|(a, b)| a.checked_add(b));
    *writes = writes.zip(write).and_then(|(a, b)| a.checked_add(b));
}

/// Program, fixed subcommand (empty if absent), reap count, rchar, wchar, in program/subcommand order.
pub type ReapedChild = (String, String, u64, Option<u64>, Option<u64>);

/// Cumulative bounded children, sorted by program and label.
pub fn reaped_children() -> Vec<ReapedChild> {
    match REAPED_CHILDREN.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some(map) => map.iter().map(|((p, s), (n, r, w))| (p.clone(), s.clone(), *n, *r, *w)).collect(),
        None => Vec::new(),
    }
}

/// Isolated check children by caller label: cumulative isolated runs, measured rchar/wchar bytes (captured from each
/// transient check service's `/proc/$$/io` receipt), count of isolated runs whose receipt was unavailable, and explicit
/// direct-fallback runs (whose I/O is already folded into the parent resident's `/proc/<pid>/io` by the kernel and is
/// never double-billed into `runs`/`rchar`/`wchar`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckChildIo {
    pub label: String,
    pub runs: u64,
    pub rchar: u64,
    pub wchar: u64,
    pub unknown_io: u64,
    pub fallback_runs: u64,
    pub last_fallback_reason: Option<&'static str>,
}

static CHECK_CHILDREN: Mutex<Option<BTreeMap<String, CheckChildIo>>> = Mutex::new(None);
#[cfg(target_os = "linux")]
static CHECK_SLICE_SEQ: AtomicU64 = AtomicU64::new(1);

fn record_check_io(label: &str, rchar: Option<u64>, wchar: Option<u64>) {
    let mut guard = CHECK_CHILDREN.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(BTreeMap::new);
    let row = map.entry(label.to_string()).or_insert_with(|| CheckChildIo {
        label: label.to_string(),
        ..CheckChildIo::default()
    });
    row.runs = row.runs.saturating_add(1);
    match (rchar, wchar) {
        (Some(r), Some(w)) => {
            row.rchar = row.rchar.saturating_add(r);
            row.wchar = row.wchar.saturating_add(w);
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
    (crate::proc::io_counter(&text, "rchar:"), crate::proc::io_counter(&text, "wchar:"))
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
    loop {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(err) if is_etxtbsy(&err) && !deadline.is_expired() => std::thread::sleep(ETXTBSY_RETRY_WAIT.min(deadline.remaining())),
            Err(err) => return Err(err),
        }
    }
}

pub const QUIET_GIT: &[&str] = &["--no-optional-locks", "-c", "maintenance.auto=false", "-c", "gc.auto=0", "-c", "core.preloadIndex=false"];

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
/// The contract is narrower than the hook's, not equivalent to it. Now a child is ended only by: - the deadline's
/// group kill, while the caller lives to enforce it; - a front's stop and its reload's exit tail
/// (`proc::end_children_except`, which walks process groups); - the unit's cgroup, which systemd kills whole when
/// the unit stops or its main process dies (`KillMode=control-group`; a spawned child stays in its caller's
/// cgroup).
///
/// So an ordinary child does NOT die promptly with its parent when the caller runs outside a managed unit (a `fleet` or
/// `fab` CLI killed mid-call leaves its child to run to its own end), or when a reload's exit tail runs out of time (a
/// child the tail did not reach, or one started after its walk, outlives the old front until it ends by itself or the
/// unit stops). A child that must not outlive its parent in those cases arms itself (`proc::die_with_parent`, as
/// `fleetd fold-child` does).
#[track_caller]
pub fn capped(cmd: &mut Command, stdin: Option<&[u8]>, timeout: Duration, cap: usize) -> io::Result<Bounded> {
    capped_inner(cmd, stdin, timeout, cap).map(|(answer, _)| answer)
}

#[track_caller]
fn capped_inner(
    cmd: &mut Command,
    stdin: Option<&[u8]>,
    timeout: Duration,
    cap: usize,
) -> io::Result<(Bounded, IoCounters)> {
    let pending = take_pending_subcommand();
    let deadline = Deadline::after(timeout).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unrepresentable child deadline"))?;
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    { use std::os::unix::process::CommandExt; cmd.process_group(0); }
    let retry_deadline = Deadline::after(ETXTBSY_RETRY_BUDGET).map_or(deadline, |d| if d.instant() < deadline.instant() { d } else { deadline });
    let child = spawn_retry_until(cmd, retry_deadline)?;
    #[cfg(target_os = "linux")]
    let pidfd = open_pidfd(child.id()); // Readiness gets the last available fd before accounting.
    #[cfg(target_os = "linux")]
    let io = std::fs::File::open(format!("/proc/{}/io", child.id())).ok();
    let (program, subcommand, batch) = if Path::new(cmd.get_program()).file_name() == Some(OsStr::new("git")) {
        let verb = git_subcommand_label(cmd);
        let start = git_started(verb.unwrap_or("other"));
        ("git".to_owned(), verb.map(str::to_owned), (verb == Some("cat-file")).then_some(start))
    } else {
        (cmd.get_program().to_string_lossy().into_owned(), pending, None)
    };
    let reap = Reap {
        program,
        subcommand,
        #[cfg(target_os = "linux")]
        io,
    };
    let run = || {
        #[cfg(target_os = "linux")]
        if let Ok(pidfd) = pidfd {
            return capped_poll(child, pidfd, stdin, deadline, cap, reap);
        }
        capped_threads(child, stdin, deadline, cap, reap)
    };
    let (answer, counters) = run()?;
    if let (Some(start), Some(input)) = (batch, stdin) { note_batch(start, cmd, input, &answer); }
    Ok((answer, counters))
}

/// Run a bounded check in a transient user systemd service under `opts.slice` so its child I/O is NOT folded into
/// this process's `/proc/<pid>/io` on `wait()`, while capturing its exact `rchar`/`wchar` from `/proc/$$/io` into
/// [`check_children`]. Falls back cleanly to direct [`capped`] when `opts.slice` is empty or `systemd-run --user` is
/// unavailable, counting the fallback in `CheckChildIo::fallback_runs` without double-billing direct child I/O into
/// isolated `runs`/`rchar`/`wchar` (since the kernel already folds direct child I/O into the parent resident).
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
fn systemd_run_for_slice(slice: &str) -> Result<PathBuf, &'static str> {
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

#[cfg(target_os = "linux")]
const UNIT_LABEL_MAX_CHARS: usize = 48;
#[cfg(target_os = "linux")]
const WRAPPER_SCRIPT_INIT_CAP: usize = 512;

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
    fn create(label: &str, seq: u64) -> io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(std::env::temp_dir);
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
    script.extend_from_slice(b"\ncd ");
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
fn parse_proc_io_text(text: &str) -> (Option<u64>, Option<u64>) {
    (
        crate::proc::io_counter(text, "rchar:"),
        crate::proc::io_counter(text, "wchar:"),
    )
}

#[cfg(target_os = "linux")]
fn read_check_io_receipt(path: &Path) -> (Option<u64>, Option<u64>) {
    let Ok((bytes, _)) = crate::fs::read_no_follow(path, 8192, false) else {
        return (None, None);
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return (None, None);
    };
    parse_proc_io_text(text)
}

#[cfg(target_os = "linux")]
fn stop_transient_unit(unit: &str, stop_wait: Duration) {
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
        let (rchar, wchar) = read_check_io_receipt(&io_path);
        record_check_io(opts.label, rchar, wchar);
        return Ok(Ok(answer));
    }
    if !started_path.exists() {
        return Err("unit_not_started");
    }
    let (rchar, wchar) = read_check_io_receipt(&io_path);
    record_check_io(opts.label, rchar, wchar);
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
        let mut pfds = [libc::pollfd { fd: -1, events: 0, revents: 0 }; 4];
        let (mut nfds, mut i_pid, mut i_in, mut i_out, mut i_err) = (0usize, None, None, None, None);
        if !exited {
            i_pid = Some(nfds);
            pfds[nfds] = libc::pollfd { fd: pidfd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            nfds += 1;
        }
        if let Some(ref p) = in_pipe {
            i_in = Some(nfds);
            pfds[nfds] = libc::pollfd { fd: p.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
            nfds += 1;
        }
        if let Some(ref p) = out_pipe {
            i_out = Some(nfds);
            pfds[nfds] = libc::pollfd { fd: p.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            nfds += 1;
        }
        if let Some(ref p) = err_pipe {
            i_err = Some(nfds);
            pfds[nfds] = libc::pollfd { fd: p.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            nfds += 1;
        }
        let ms = rem.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
        // SAFETY: `pfds` holds `nfds` valid pollfd entries (nfds <= 4).
        #[allow(unsafe_code)]
        let n = unsafe { libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, ms) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted { continue; }
            stop(&mut child);
            return Err(e);
        }
        if n == 0 { continue; }
        if let Some(i) = i_in.filter(|&i| pfds[i].revents != 0) {
            if pfds[i].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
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
        if i_out.is_some_and(|i| pfds[i].revents != 0) {
            drain_nonblocking(&mut out_pipe, &mut out, cap, &mut buf);
        }
        if i_err.is_some_and(|i| pfds[i].revents != 0) {
            drain_nonblocking(&mut err_pipe, &mut err, cap, &mut buf);
        }
        if i_pid.is_some_and(|i| pfds[i].revents != 0) {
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
    let (out, err) = (drain(child.stdout.take(), cap), drain(child.stderr.take(), cap));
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

fn drain<R: Read + Send + 'static>(pipe: Option<R>, cap: usize) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(pipe) = pipe { let _ = pipe.take(u64::try_from(cap).unwrap_or(u64::MAX)).read_to_end(&mut bytes); }
        bytes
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

    #[test]
    fn running_child_has_no_sample_and_missing_totals_stay_unknown() {
        let mut child = sh("read line").stdin(Stdio::piped()).spawn().unwrap();
        let file = std::fs::File::open(format!("/proc/{}/io", child.id())).unwrap();
        let running = exited_io(&mut child, Some(file));
        drop(child.stdin.take());
        child.wait().unwrap();
        assert_eq!(running, (None, None));
        let label = "test-incomplete-io";
        for sample in [(Some(3), Some(0)), (None, Some(4)), (Some(7), Some(5))] {
            note_reaped_child(label, None, sample);
        }
        let row = reaped_children().into_iter().find(|r| r.0 == label).unwrap();
        assert_eq!((row.2, row.3, row.4), (3, None, Some(9)));
    }

    #[test]
    fn threaded_fallback_samples_after_exit_before_wait() {
        let child = sh("read line; printf %s \"$line\"")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let label = "test-threaded-io";
        let reap = Reap {
            program: label.into(), subcommand: None,
            io: std::fs::File::open(format!("/proc/{}/io", child.id())).ok(),
        };
        let deadline = Deadline::after(Duration::from_secs(10)).unwrap();
        let (got, _) = capped_threads(child, Some(b"hello\n"), deadline, 32, reap).unwrap();
        assert_eq!(got.out, b"hello");
        let row = reaped_children().into_iter().find(|r| r.0 == label).unwrap();
        assert!(row.3.is_some_and(|r| r >= 6));
        assert_eq!(row.4, Some(5));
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

    /// Gone or a zombie awaiting its new parent's reap: either way no longer running.
    fn dead(pid: i32) -> bool {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next()));
            if matches!(state, None | Some('Z') | Some('X')) {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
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
        assert!(took < Duration::from_secs(3), "returned at the deadline, not at the child's end: {took:?}");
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
        let started = Instant::now();
        let got = bounded(&mut sh(&script), None, Duration::from_millis(250)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert!(got.status.is_none() && got.out.is_empty(), "early output is not returned as the answer: {got:?}");
        let grandchild = pid_in(&pids);
        let alive = !dead(grandchild);
        if alive {
            let _ = std::process::Command::new("kill").arg("-9").arg(grandchild.to_string()).status();
        }
        assert!(!alive, "the grandchild {grandchild} holding the pipe outlived the deadline");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_child_inside_its_bound_answers_with_its_code_streams_and_input() {
        let got = bounded(&mut sh("cat; echo oops >&2; exit 3"), Some(b"fed"), Duration::from_secs(10)).unwrap();
        assert_eq!((got.code(), got.out_text().as_str(), got.err_text().as_str()), (Some(3), "fed", "oops\n"));
        // Input larger than a pipe buffer neither blocks the bound nor loses bytes.
        let big = vec![b'x'; 1 << 20];
        let got = bounded(&mut sh("wc -c"), Some(&big), Duration::from_secs(10)).unwrap();
        assert!(got.ok() && got.out_text().trim() == "1048576", "{got:?}");
        // Output larger than a pipe buffer is drained while the child runs.
        let got = bounded(&mut sh("head -c 1000000 /dev/zero"), None, Duration::from_secs(10)).unwrap();
        assert_eq!(got.out.len(), 1_000_000);
        let got = capped(&mut sh("head -c 1000000 /dev/zero"), None, Duration::from_secs(10), 10).unwrap();
        assert!(got.finished() && got.out.len() == 10, "{:?}", got.status);
        assert!(bounded(&mut Command::new("/nonexistent/program"), None, Duration::from_secs(1)).is_err());
        // Edge cases of nonblocking poll(2) loop: empty stdin, cap=0, and child exiting without reading large stdin.
        let got = bounded(&mut sh("cat"), Some(b""), Duration::from_secs(10)).unwrap();
        assert!(got.ok() && got.out.is_empty(), "{got:?}");
        let got = capped(&mut sh("echo ignored"), None, Duration::from_secs(10), 0).unwrap();
        assert!(got.finished() && got.out.is_empty(), "{:?}", got.status);
        let got = bounded(&mut sh("exit 0"), Some(&big), Duration::from_secs(10)).unwrap();
        assert!(got.ok(), "{got:?}");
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

    #[test]
    fn capped_in_slice_fallback_preserves_streams_env_and_records_check_io() {
        let dir = scratch("slice-fallback");
        let label = "test-slice-fallback";
        let env = vec![
            (OsString::from("FOO"), OsString::from("a$b${HOME}\nline2")),
            (OsString::from("EMPTY"), OsString::from("")),
        ];
        let script = "in=$(cat); printf 'in=%s|foo=%s|empty=%s|pwd=%s|home=%s' \"$in\" \"$FOO\" \"$EMPTY\" \"$PWD\" \"${HOME-unset}\"; printf 'err-line' >&2; exit 7";
        let args = vec![OsString::from("-c"), OsString::from(script)];
        let opts = CheckSliceOpts {
            slice: "",
            label,
            cwd: &dir,
            env: IsolatedEnv::Exact(&env),
            stdin: Some(b"hello-in"),
            timeout: Duration::from_secs(10),
            cap: 1 << 16,
            policy: CheckSlicePolicy::default(),
        };
        let got = capped_in_slice(OsStr::new("sh"), &args, &opts).unwrap();
        assert_eq!(got.code(), Some(7), "{got:?}");
        assert_eq!(got.err_text(), "err-line");
        let want = format!("in=hello-in|foo=a$b${{HOME}}\nline2|empty=|pwd={}|home=unset", dir.display());
        assert_eq!(got.out_text(), want);
        let row = check_children().into_iter().find(|r| r.label == label).expect("recorded fallback row");
        assert_eq!(row.runs, 0, "direct fallback must not bill isolated runs: {row:?}");
        assert_eq!(row.rchar, 0, "direct fallback must not double-bill rchar: {row:?}");
        assert_eq!(row.wchar, 0, "direct fallback must not double-bill wchar: {row:?}");
        assert_eq!(row.unknown_io, 0, "direct fallback must not bump unknown_io: {row:?}");
        assert_eq!(row.fallback_runs, 1, "direct fallback must increment fallback_runs: {row:?}");
        assert_eq!(row.last_fallback_reason, Some("empty_slice"), "{row:?}");

        // Invalid slice name also falls back cleanly without double-billing isolated counters.
        let bad_label = "test-slice-invalid";
        let bad_opts = CheckSliceOpts {
            slice: "../evil.slice",
            label: bad_label,
            cwd: &dir,
            env: IsolatedEnv::Exact(&env),
            stdin: Some(b"hi"),
            timeout: Duration::from_secs(10),
            cap: 1 << 16,
            policy: CheckSlicePolicy::default(),
        };
        let bad_got = capped_in_slice(OsStr::new("sh"), &args, &bad_opts).unwrap();
        assert_eq!(bad_got.code(), Some(7), "{bad_got:?}");
        let bad_row = check_children().into_iter().find(|r| r.label == bad_label).expect("recorded invalid fallback");
        assert_eq!((bad_row.runs, bad_row.rchar, bad_row.wchar, bad_row.fallback_runs), (0, 0, 0, 1), "{bad_row:?}");
        assert_eq!(bad_row.last_fallback_reason, Some("invalid_slice"), "{bad_row:?}");
        let _ = std::fs::remove_dir_all(dir);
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
        let (rchar, wchar) = read_check_io_receipt(&io_file);
        assert!(rchar.is_some_and(|r| r >= 1 << 20), "expected >= 1 MiB rchar, got {rchar:?}");
        assert!(wchar.is_some_and(|w| w >= 1 << 20), "expected >= 1 MiB wchar, got {wchar:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parse_proc_io_and_record_check_io_handle_missing_receipts() {
        let sample = "rchar: 4194304\nwchar: 1048576\nsyscr: 10\nsyscw: 5\n";
        assert_eq!(parse_proc_io_text(sample), (Some(4_194_304), Some(1_048_576)));
        assert_eq!(parse_proc_io_text("corrupt"), (None, None));
        let label = "test-record-check-io";
        record_check_io(label, Some(100), Some(40));
        record_check_io(label, None, None);
        record_check_io(label, Some(250), Some(60));
        let row = check_children().into_iter().find(|r| r.label == label).unwrap();
        assert_eq!(row.runs, 3);
        assert_eq!(row.rchar, 350);
        assert_eq!(row.wchar, 100);
        assert_eq!(row.unknown_io, 1);
    }

    /// Integration tooth: proves a 4 MiB child read in `capped_in_slice("fleet-checks.slice")` does NOT fold into
    /// parent `/proc/self/io` (`< 256 KiB` delta) while `check_children()` bills `>= 4 MiB` (whereas direct
    /// `capped()` folds `>= 4 MiB` into parent `/proc/self/io`).
    #[test]
    fn capped_in_slice_isolates_child_io_from_parent_proc_io() {
        let Ok(_) = systemd_run_for_slice("fleet-checks.slice") else {
            eprintln!("skipping live systemd-run isolation tooth: no user systemd bus");
            return;
        };
        let self_rchar = || -> u64 {
            let text = std::fs::read_to_string("/proc/self/io").unwrap();
            crate::proc::io_counter(&text, "rchar:").unwrap()
        };
        let dir = scratch("slice-io-iso");
        let label = "test-slice-io-iso";
        let env = vec![(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))];
        let args = vec![
            OsString::from("-c"),
            OsString::from("dd if=/dev/zero bs=1048576 count=4 of=/dev/null 2>/dev/null; printf ok"),
        ];
        // Baseline proof (RED without isolation): direct `capped()` folds >= 4 MiB into parent /proc/self/io.
        let mut direct = Command::new("/bin/sh");
        direct.args(&args).current_dir(&dir);
        let before_direct = self_rchar();
        let d_got = capped(&mut direct, None, Duration::from_secs(10), 1024).unwrap();
        let direct_delta = self_rchar().saturating_sub(before_direct);
        assert!(d_got.ok() && d_got.out_text() == "ok", "{d_got:?}");
        assert!(direct_delta >= 4 << 20, "expected direct capped() to fold >= 4 MiB into parent, got {direct_delta}");

        // GREEN with `capped_in_slice`: parent /proc/self/io gains < 256 KiB while check_children() bills >= 4 MiB.
        // Retry once if a sibling test thread reaped a large child inside the same 30 ms window.
        let mut best_iso_delta = u64::MAX;
        for _ in 0..2 {
            let before_iso = self_rchar();
            let opts = CheckSliceOpts {
                slice: "fleet-checks.slice",
                label,
                cwd: &dir,
                env: IsolatedEnv::Exact(&env),
                stdin: None,
                timeout: Duration::from_secs(15),
                cap: 1024,
                policy: CheckSlicePolicy::default(),
            };
            let got = capped_in_slice(OsStr::new("sh"), &args, &opts).unwrap();
            let iso_delta = self_rchar().saturating_sub(before_iso);
            assert!(got.ok() && got.out_text() == "ok", "{got:?}");
            best_iso_delta = best_iso_delta.min(iso_delta);
            if best_iso_delta < 256 << 10 {
                break;
            }
        }
        assert!(
            best_iso_delta < 256 << 10,
            "isolated check folded {best_iso_delta} B into parent /proc/self/io (expected < 256 KiB; direct was {direct_delta} B)"
        );
        let row = check_children().into_iter().find(|r| r.label == label).expect("billed in check_children");
        assert!(row.runs >= 1 && row.rchar >= 4 << 20, "expected >= 4 MiB billed in check_children, got {row:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn try_capped_in_slice_passes_exact_systemd_flags_and_falls_back_when_unit_never_starts() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("fake-sd-run");
        let argv_log = dir.join("argv.log");
        let fake_ok = dir.join("fake-systemd-run-ok");
        let fake_ok_src = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = \"--\" ]; then shift; break; fi\n  shift\ndone\nexec \"$@\"\n",
            argv_log.display()
        );
        std::fs::write(&fake_ok, fake_ok_src).unwrap();
        std::fs::set_permissions(&fake_ok, std::fs::Permissions::from_mode(0o700)).unwrap();

        let label = "test-fake-sd-run";
        let env = vec![
            (OsString::from("KEEP"), OsString::from("a$b${HOME}")),
            (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
        ];
        let args = vec![
            OsString::from("-c"),
            OsString::from("in=$(cat); printf '%s|%s' \"$in\" \"$KEEP\"; dd if=/dev/zero bs=65536 count=16 of=/dev/null 2>/dev/null; exit 5"),
        ];
        let opts = CheckSliceOpts {
            slice: "fleet-checks.slice",
            label,
            cwd: &dir,
            env: IsolatedEnv::Exact(&env),
            stdin: Some(b"from-stdin"),
            timeout: Duration::from_secs(10),
            cap: 1 << 16,
            policy: CheckSlicePolicy::default(),
        };
        let got = try_capped_in_slice(&fake_ok, OsStr::new("sh"), &args, &opts)
            .expect("fake systemd-run launched wrapper")
            .unwrap();
        assert_eq!(got.code(), Some(5), "{got:?}");
        assert_eq!(got.out_text(), "from-stdin|a$b${HOME}");

        let logged: Vec<String> = std::fs::read_to_string(&argv_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        for required in [
            "--user",
            "--wait",
            "--pipe",
            "--quiet",
            "--collect",
            "--slice=fleet-checks.slice",
            "--working-directory=/",
            "--property=KillMode=control-group",
            "--property=TimeoutStopSec=5",
            "--property=RuntimeMaxSec=15",
            "--",
            "/bin/sh",
        ] {
            assert!(logged.iter().any(|a| a == required), "missing {required} in {logged:?}");
        }
        assert!(
            logged.iter().any(|a| a.starts_with("--unit=fleet-check-test-fake-sd-run-")),
            "missing unique unit name in {logged:?}"
        );
        let row = check_children().into_iter().find(|r| r.label == label).expect("recorded check io");
        assert!(row.runs >= 1 && row.rchar >= 1 << 20 && row.wchar >= 1 << 20, "{row:?}");

        // Mode 2: systemd-run fails before starting run.sh (no started marker) -> returns Err("unit_not_started")
        // and capped_in_slice_with_sd falls back cleanly without double-billing isolated counters.
        let fake_fail = dir.join("fake-systemd-run-fail");
        std::fs::write(&fake_fail, "#!/bin/sh\necho 'Failed to connect to bus' >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&fake_fail, std::fs::Permissions::from_mode(0o700)).unwrap();
        let res = try_capped_in_slice(&fake_fail, OsStr::new("sh"), &args, &opts);
        assert_eq!(res.err(), Some("unit_not_started"), "failed unit launch must report unit_not_started");

        let fb_label = "test-fake-sd-fail-fallback";
        let fb_opts = CheckSliceOpts { label: fb_label, ..opts };
        let fb_got = capped_in_slice_with_sd(Ok(fake_fail), OsStr::new("sh"), &args, &fb_opts).unwrap();
        assert_eq!(fb_got.code(), Some(5), "{fb_got:?}");
        assert_eq!(fb_got.out_text(), "from-stdin|a$b${HOME}");
        let fb_row = check_children().into_iter().find(|r| r.label == fb_label).expect("recorded unit_not_started fallback");
        assert_eq!((fb_row.runs, fb_row.rchar, fb_row.wchar, fb_row.fallback_runs), (0, 0, 0, 1), "{fb_row:?}");
        assert_eq!(fb_row.last_fallback_reason, Some("unit_not_started"), "{fb_row:?}");

        // Mode 3: missing systemd-run binary -> spawn_failed fallback without double-billing.
        let spawn_label = "test-fake-sd-spawn-fail";
        let spawn_opts = CheckSliceOpts { label: spawn_label, ..fb_opts };
        let spawn_got = capped_in_slice_with_sd(Ok(dir.join("no-such-systemd-run")), OsStr::new("sh"), &args, &spawn_opts).unwrap();
        assert_eq!(spawn_got.code(), Some(5), "{spawn_got:?}");
        let spawn_row = check_children().into_iter().find(|r| r.label == spawn_label).expect("recorded spawn_failed fallback");
        assert_eq!((spawn_row.runs, spawn_row.rchar, spawn_row.wchar, spawn_row.fallback_runs), (0, 0, 0, 1), "{spawn_row:?}");
        assert_eq!(spawn_row.last_fallback_reason, Some("spawn_failed"), "{spawn_row:?}");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn try_capped_in_slice_honors_custom_policy_and_stop_wait() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("custom-policy");
        let argv_log = dir.join("argv.log");
        let fake_ok = dir.join("fake-systemd-run-policy");
        let fake_ok_src = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = \"--\" ]; then shift; break; fi\n  shift\ndone\nexec \"$@\"\n",
            argv_log.display()
        );
        std::fs::write(&fake_ok, fake_ok_src).unwrap();
        std::fs::set_permissions(&fake_ok, std::fs::Permissions::from_mode(0o700)).unwrap();

        let clamped = CheckSlicePolicy::from_options(Some(0), Some(999), None, Some(0));
        assert_eq!(
            clamped,
            CheckSlicePolicy {
                runtime_grace_s: 1,
                runtime_min_s: 120,
                stop_timeout_s: 5,
                unit_stop_wait_s: 1,
            }
        );
        assert_eq!(clamped.unit_stop_wait(), Duration::from_secs(1));

        let policy = CheckSlicePolicy {
            runtime_grace_s: 12,
            runtime_min_s: 25,
            stop_timeout_s: 9,
            unit_stop_wait_s: 1,
        };
        let env = vec![(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))];
        let args = vec![OsString::from("-c"), OsString::from("printf ok")];

        // Case 1: timeout 10s + grace 12s = 22s < min 25s -> RuntimeMaxSec=25, TimeoutStopSec=9.
        let opts_min = CheckSliceOpts {
            slice: "fleet-checks.slice",
            label: "test-custom-policy-min",
            cwd: &dir,
            env: IsolatedEnv::Exact(&env),
            stdin: None,
            timeout: Duration::from_secs(10),
            cap: 1024,
            policy,
        };
        let got = try_capped_in_slice(&fake_ok, OsStr::new("sh"), &args, &opts_min)
            .expect("custom policy min launched")
            .unwrap();
        assert!(got.ok() && got.out_text() == "ok", "{got:?}");
        let logged: Vec<String> = std::fs::read_to_string(&argv_log).unwrap().lines().map(str::to_string).collect();
        assert!(logged.iter().any(|a| a == "--property=TimeoutStopSec=9"), "expected TimeoutStopSec=9 in {logged:?}");
        assert!(logged.iter().any(|a| a == "--property=RuntimeMaxSec=25"), "expected RuntimeMaxSec=25 in {logged:?}");

        // Case 2: timeout 30s + grace 12s = 42s > min 25s -> RuntimeMaxSec=42.
        let opts_grace = CheckSliceOpts {
            timeout: Duration::from_secs(30),
            label: "test-custom-policy-grace",
            ..opts_min
        };
        let got2 = try_capped_in_slice(&fake_ok, OsStr::new("sh"), &args, &opts_grace)
            .expect("custom policy grace launched")
            .unwrap();
        assert!(got2.ok() && got2.out_text() == "ok", "{got2:?}");
        let logged2: Vec<String> = std::fs::read_to_string(&argv_log).unwrap().lines().map(str::to_string).collect();
        assert!(logged2.iter().any(|a| a == "--property=RuntimeMaxSec=42"), "expected RuntimeMaxSec=42 in {logged2:?}");

        // Case 3: stop_transient_unit_with passes exact systemctl kill+stop calls and enforces stop_wait on a hung call.
        let ctl_log = dir.join("ctl.log");
        let fake_ctl_ok = dir.join("fake-systemctl-ok");
        std::fs::write(&fake_ctl_ok, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", ctl_log.display())).unwrap();
        std::fs::set_permissions(&fake_ctl_ok, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(stop_transient_unit_with(&fake_ctl_ok, "fleet-check-test.service", policy.unit_stop_wait()), (true, true));
        let ctl_lines: Vec<String> = std::fs::read_to_string(&ctl_log).unwrap().lines().map(str::to_string).collect();
        assert_eq!(
            ctl_lines,
            vec![
                "--user kill --kill-whom=all --signal=SIGKILL fleet-check-test.service".to_string(),
                "--user stop fleet-check-test.service".to_string(),
            ]
        );

        let late_marker = dir.join("late");
        let fake_ctl_hang = dir.join("fake-systemctl-hang");
        std::fs::write(&fake_ctl_hang, format!("#!/bin/sh\nsleep 10\n: > '{}'\n", late_marker.display())).unwrap();
        std::fs::set_permissions(&fake_ctl_hang, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            stop_transient_unit_with(&fake_ctl_hang, "fleet-check-test.service", Duration::from_millis(120)),
            (false, false)
        );
        assert!(!late_marker.exists(), "stop_wait must kill hung systemctl before late marker");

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
