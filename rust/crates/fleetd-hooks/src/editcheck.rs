//! A text the compiler never reached (`gap: check-stopped-elsewhere`) waits for no clock only: it is asked once more
//! when a run shows its blocker mended — a file of its crate comes out clean, or the file the checker named in
//! `blocking_file:` comes out without an error of its own — past `edit_check.rest_s`, the newest
//! [`WAKE_MAX`] per such run, never twice by one mending file. A daemon that started since reads the texts
//! still owed back from the day files, and asks them for the seat whose clean run of their crate mends them.
//!
//! Flow: the PostToolUse arm of the chain ([`observe`]) records (session, path, mtime) into the worker's pending
//! set — the observation needs the caller's environment for the check to run under, which only the chain holds —
//! and the worker waits out the quiet window, re-statting so an edit during the wait restarts it. A check that
//! parses `file:line[:col]` errors out of the command's output appends rows to the session's
//! `editcheck-findings.jsonl`; [`deliver`] rides the soonest context answer (PreToolUse, PostToolUse, SessionStart,
//! UserPromptSubmit — the events whose answers render notes as `additionalContext`) as one note and stages
//! `editcheck_spend`, whose sink moves the session's delivered cursor past what was shown. A Stop's own answer
//! renders no notes, so a turn-end finding surfaces on the next prompt's first context event.
//!
//! are read for `level == "error"` diagnostics (both denied lints like `clippy::clone_on_copy` and compiler errors like
//! `E0277`, `E0063`, `E0433`, or uncoded syntax/type errors) whose primary span is in an edited file, and only those
//! reach the agent through the same findings log and note. Warnings, notes, help and spanless summaries stay out. A run
//! with no parsed diagnostics and a non-zero exit (broken/missing toolchain or external failure) is "not checked":
//! silent, counted `clippy_unchecked`. The command names the tree it is about to judge (`edit-check tree ID`) and stops
//! there when `{judged}` holds it: the answer that tree got is given again, counted `clippy_cache_hit`, no job sent. An
//! edit that lands before a run has read the checkout is in that run already, and its follow-up asked for the same bytes
//! again (12-22: 35 of 49 follow-up jobs in 3.6 h). An edit committed before its run began leaves no patch: HEAD is asked,
//! in the background class (12-23: 1,446 of 5,368 runs in a day had ended there, "the --patch is empty").
//!
//! A run that exits 101 with every error outside the edited crate's folder settled nothing for that crate
//! (`clippy_elsewhere`); a row of runs that settle nothing raises `timer:pass:edit-check` under `jobs-silent`.
//!
//! Counting: `.state/editcheck.json` keeps per-seat `ran`/`reported`/`unchecked`/`skipped`/`elsewhere`; the seat-tools mix
//! gains a fifth bucket column `auto` (fleetd_seats::toolmix `note_check`) so fleet's own runs never read as the
//! seat's pa calls. Old four-column rows still read (auto reads 0). Everything is fail-open.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Map, Value};

use crate::settle::{append_to, atomic_write_no_sync, session_dir};
use crate::effects::ValidatedEffect;

/// The settings keys. `edit_check.command` ships "auto" (the project's own toolchain); an explicit empty value is a
/// site's own off switch.
pub const COMMAND_KEY: &str = "edit_check.command";
pub const EXTS_KEY: &str = "edit_check.extensions";
pub const QUIET_KEY: &str = "edit_check.quiet_s";
pub const MAXRUN_KEY: &str = "edit_check.max_running";
pub const TIMEOUT_KEY: &str = "edit_check.timeout_s";
pub const AGAIN_S_KEY: &str = "edit_check.ask_again_s";
pub const AGAIN_MAX_KEY: &str = "edit_check.ask_again_max";
pub const WAIT_MAX_KEY: &str = "edit_check.wait_max";
pub const FINAL_GAPS_KEY: &str = "edit_check.final_gaps";
pub const ONCE_MORE_GAPS_KEY: &str = "edit_check.once_more_gaps";
pub const SUITE_HINT_KEY: &str = "edit_check.suite_hint";
pub const CLIPPY_KEY: &str = "edit_check.clippy";
pub const CLIPPY_COMMAND_KEY: &str = "edit_check.clippy_command";
pub const CLIPPY_ARGS_KEY: &str = "edit_check.clippy_args";
pub const CLIPPY_TIMEOUT_KEY: &str = "edit_check.clippy_timeout_s";
pub const HINT_KINDS_KEY: &str = "edit_check.hint_kinds";
pub const SKIP_ROOTS_KEY: &str = "edit_check.skip_roots";
pub const SWEEP_MAX_KEY: &str = "edit_check.sweep_max";
pub const SWEEP_AGE_KEY: &str = "edit_check.sweep_age_s";
pub const REST_KEY: &str = "edit_check.rest_s";
pub const CHECK_SLICE_KEY: &str = "fleetd.check_slice";
pub const CHECK_SLICE_RUNTIME_GRACE_KEY: &str = "fleetd.check_slice_runtime_grace_s";
pub const CHECK_SLICE_RUNTIME_MIN_KEY: &str = "fleetd.check_slice_runtime_min_s";
pub const CHECK_SLICE_STOP_TIMEOUT_KEY: &str = "fleetd.check_slice_stop_timeout_s";
pub const CHECK_SLICE_UNIT_STOP_WAIT_KEY: &str = "fleetd.check_slice_unit_stop_wait_s";

const FINDINGS: &str = "editcheck-findings.jsonl";
const DELIVERED: &str = "editcheck-delivered";
const HINTS: &str = "editcheck-hints.jsonl";
const HINTS_DELIVERED: &str = "editcheck-hints-delivered";
const HINTS_STATE: &str = "editcheck-hints-state.json";
const HINTS_LOCK: &str = "editcheck-hints.lock";
const COUNTERS: &str = "editcheck.json";
const LOCK: &str = "editcheck.lock";
const CHECKED_LEDGER_DIR: &str = "editcheck-checked";
const CHECKED_LEDGER_LOCK: &str = "editcheck-checked.lock";
const CHECKED_LEDGER_CAPPED: &str = "editcheck-checked-capped";
/// Allowed advisory hint kinds recognized from `file:line: hint: KIND: words` output lines.
const HINT_KINDS: &[&str] = &["twin", "circle", "bug"];
/// Checker `gap:` names whose answer cannot change without another edit: stop asking on a clock immediately.
const DEFAULT_FINAL_GAPS: &[&str] = &[
    "check-no-crate-compiles-it",
    "check-lang-unsupported",
    "check-cargo-cap-denied",
    "check-file-unread",
    "check-incomplete",
    "check-stopped-elsewhere",
    "check-build-setup-failed",
    "check-file-changed",
];
/// The session scratch root's own last component: the directory an agent CLI lays its per-session throwaway tree out inside `$TMPDIR` (`<TMPDIR>/claude-<uid>/<cwd slug>/<session>/scratchpad/…`).
const DEFAULT_SKIP_ROOTS: &[&str] = &["scratchpad"];
/// Checker `gap:` names worth asking at most once more (ask 0 and ask 1) before stopping.
const DEFAULT_ONCE_MORE_GAPS: &[&str] = &[
    "check-root-unavailable",
    "check-server-failed",
    "check-job-pid-unknown",
    "check-disk-full",
];
/// Bounded retention for session-scoped hint dedup and same-turn change tracking.
const HINTS_SEEN_CAP: usize = 512;
const HINTS_ACTIVE_CAP: usize = 32;
/// Daily append-only checked-edit ledger limits (14-day retention by filename, 16 MiB/day cap).
const CHECKED_LEDGER_KEEP_DAYS: i64 = 14;
const CHECKED_LEDGER_DAY_MAX_BYTES: u64 = 16 << 20;
/// The findings log's bound: past it the oldest rows drop (deliveries are cursors, so a truncated head just
/// means those findings are gone, never re-sent).
const FINDINGS_MAX: u64 = 512 << 10;
/// Cap on stdout + stderr captured from one checker invocation.
const EDITCHECK_OUTPUT_CAP: usize = 512 << 10;
/// Bounded cache of `(command, path) -> (mtime, len)` already verified with a verdict so unchanged files never re-run.
const CHECKED_CACHE_CAP: usize = 4096;
/// Maximum file size hashed for the content-SHA-256 cache; larger or unreadable files fail open without content caching.
const CONTENT_HASH_MAX_BYTES: u64 = 8 << 20;
/// Bounded heap-byte cap across cached verdicts in `content_checked` and `clippy_content_checked`.
const CONTENT_CACHE_MAX_BYTES: usize = 4 << 20;
/// Bounded map of `(command, workspace_root) -> cooldown_until` after the checker could not run there.
const COOLDOWN_CAP: usize = 256;
/// The most characters of a run's reason kept in a `not_checked` row.
const REASON_MAX: usize = 200;
/// The checker's gap for a compile that stopped at another file's error.
const STOPPED_GAP: &str = "check-stopped-elsewhere";
/// The most stopped texts remembered, the most one mending run asks again, and the most mending files per text.
const STOPPED_CAP: usize = 256;
const WAKE_MAX: usize = 4;
const WOKEN_MAX: usize = 3;
/// Bounded map of per-seat concurrency gates (evicts idle entries past this cap).
const GATES_CAP: usize = 256;
/// How long new edits of a workspace wait after its checker could not run there at all.
const STUCK_COOLDOWN: Duration = Duration::from_secs(60);
/// The gaps that say so, beside a command that did not start or was not found, or was killed without a word. Any
/// other unjudged answer is about its one file, or a checker that takes its turns by itself: it holds nobody.
const STUCK_GAPS: [&str; 4] = ["check-server-failed", "check-disk-full", "check-build-setup-failed", "check-root-unavailable"];
/// The most findings one note carries.
const NOTE_MAX: usize = 20;
/// The most crates one checkout's Clippy slot keeps waiting behind its running run; past it an edit is skipped, counted.
const CLIPPY_QUEUE_CAP: usize = 16;
/// Bounded map of per-checkout Clippy slots (evicts idle slots past this cap).
const CLIPPY_SLOTS_CAP: usize = 256;
/// Clippy's answers kept by the tree they judged, all checkouts together, and how many of one crate's a run is told of.
const CLIPPY_ANSWERS_CAP: usize = 64;
const CLIPPY_ANSWERS_TOLD: usize = 8;
/// An answer of more diagnostics than this is not kept.
const CLIPPY_ANSWER_DIAGS_MAX: usize = 200;
/// The line on which the Clippy command names the tree it judges.
const CLIPPY_TREE_LINE: &str = "edit-check tree ";
/// The most parent hops from an edited file to its crate's Cargo.toml and its checkout's `.git`.
const CLIPPY_ROOT_MAX_DEPTH: usize = 16;
/// The per-workspace-root sweep baselines under `.state/editcheck-sweep/`: the HEAD a sweep last answered and when.
const SWEEP_DIR: &str = "editcheck-sweep";
/// A prompt-event sweep skips a root another event swept this recently; a Stop always sweeps (its own flush is
/// what runs what the sweep schedules).
const SWEEP_MIN_INTERVAL_S: f64 = 20.0;
/// The most workspace roots one boundary event sweeps.
const SWEEP_MAX_ROOTS: usize = 4;
/// The most shell calls whose sweep waits for its turn.
const SWEEP_LINE: usize = 32;
/// The most commits one head move is read through per sweep, newest first.
const SWEEP_MAX_COMMITS: usize = 12;
/// Bound on one sweep git call and on its output.
const SWEEP_GIT_BOUND: Duration = Duration::from_secs(10);
const SWEEP_GIT_CAP: usize = 4 << 20;
/// The most checkouts whose `git status` answers the sweep holds; past it the least recently answered goes.
const SWEEP_STATUS_CAP: usize = 256;
/// The largest status answer kept: past it the sweep pays the spawn every time rather than hold the text.
const SWEEP_STATUS_MAX_BYTES: usize = 512 << 10;
/// Backstop only — the HEAD/`.git`-file stamps and the ctime walk are the invalidation; this bounds what they
/// cannot see (a global `core.excludesFile`, an fsmonitor hook's own state) to one fresh status per checkout
/// per this many seconds. Measured per-checkout sweep gaps run minutes, so the backstop must outlast them to
/// matter only where the exact checks cannot answer.
const SWEEP_STATUS_TTL_S: f64 = 1800.0;
/// Bound on the in-process ctime walk proving a cached status still true, and on the entries it walks; past
/// either the sweep pays the fresh `git status` it would have run anyway.
const SWEEP_PROBE_BOUND: Duration = Duration::from_millis(50);
const SWEEP_PROBE_MAX_ENTRIES: usize = 262_144;
/// The repository-selection variables a sweep's git drops, so `git -C root` reads the worktree it names and
/// never the caller's repository (fleetd-gates land/git.rs SELECTION_ENV's list).
const SWEEP_GIT_ENV: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
];

static SEQ: AtomicU64 = AtomicU64::new(1);
/// The edit tools' newest calls, (session dir, path, when): a verdict whose tree was taken before a later one may be of a half-done change.
static EDITED: Mutex<VecDeque<(PathBuf, PathBuf, Instant)>> = Mutex::new(VecDeque::new());
/// Error texts already held back once, (session dir, path, checker, message).
static HELD: Mutex<VecDeque<(PathBuf, PathBuf, &str, String)>> = Mutex::new(VecDeque::new());
type ForgotKey = (PathBuf, PathBuf, String, PathBuf, SystemTime);
static FORGOT: Mutex<VecDeque<ForgotKey>> = Mutex::new(VecDeque::new());
/// Per-session turn-mutation tracking: `UserPromptSubmit` records `false`, any potentially-mutating call outside
/// `EDIT_TOOLS` / `PASSIVE_TOOLS` / read-only shell flips it to `true`, and `Stop` skips its git sweep when it
/// takes `Some(false)`. Missing (`None`, e.g. mid-turn restart or direct `Stop`) fails closed and runs the sweep.
static TURN_MUTATED: Mutex<VecDeque<(PathBuf, bool)>> = Mutex::new(VecDeque::new());
/// Tools that never modify files in the workspace.
const PASSIVE_TOOLS: &[&str] = &[
    "Read",
    "Grep",
    "Glob",
    "read_file",
    "view_file",
    "LS",
    "WebFetch",
    "WebSearch",
    "ToolSearch",
    "SendMessage",
    "TaskGet",
    "TaskList",
    "TaskOutput",
    "TodoRead",
    "ListMcpResourcesTool",
    "ReadMcpResourceTool",
];
const EDITS_CAP: usize = 512;
const HELD_REASON: &str = "another file was edited after this check began";
static CONTENT_CACHE_ENTRIES: AtomicUsize = AtomicUsize::new(0);
static CONTENT_CACHE_BYTES: AtomicUsize = AtomicUsize::new(0);
static CLIPPY_CONTENT_CACHE_ENTRIES: AtomicUsize = AtomicUsize::new(0);
static CLIPPY_CONTENT_CACHE_BYTES: AtomicUsize = AtomicUsize::new(0);
static CLIPPY_ANSWERS: AtomicUsize = AtomicUsize::new(0);

type ContentKey = (String, PathBuf, String);
type Finding = (String, u64, String);
/// `(file, line, kind, words)` parsed from `file:line: hint: KIND: words`.
type Hint = (String, u64, String, String);

#[derive(Clone)]
struct CachedVerdict {
    /// When the run that said it began.
    since: SystemTime,
    findings: Vec<Finding>,
    hints: Vec<Hint>,
}

struct ContentEntry<V> {
    tick: u64,
    bytes: usize,
    value: V,
}

/// Bounded LRU cache keyed by `(command, path, content_sha256)` with both entry-count and byte caps.
struct ContentCache<V> {
    tick: u64,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
    entries: HashMap<ContentKey, ContentEntry<V>>,
}

impl<V> ContentCache<V> {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self { tick: 0, bytes: 0, max_entries, max_bytes, entries: HashMap::new() }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn bytes(&self) -> usize {
        self.bytes
    }

    fn get(&mut self, key: &ContentKey) -> Option<&V> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.tick = tick;
        Some(&entry.value)
    }

    fn insert(&mut self, key: ContentKey, value: V, value_bytes: usize) {
        if let Some(old) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
        let entry_bytes = content_key_bytes(&key).saturating_add(value_bytes);
        if self.max_entries == 0 || entry_bytes > self.max_bytes {
            return;
        }
        self.tick = self.tick.wrapping_add(1);
        self.bytes = self.bytes.saturating_add(entry_bytes);
        self.entries.insert(key, ContentEntry { tick: self.tick, bytes: entry_bytes, value });
        while self.entries.len() > self.max_entries || self.bytes > self.max_bytes {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(removed.bytes);
            }
        }
    }

    /// Drop `key`'s entry and its byte charge; the value back, None when the key was not cached.
    fn remove(&mut self, key: &ContentKey) -> Option<V> {
        let removed = self.entries.remove(key)?;
        self.bytes = self.bytes.saturating_sub(removed.bytes);
        Some(removed.value)
    }
}

fn content_key_bytes(key: &ContentKey) -> usize {
    key.0.len().saturating_add(key.1.as_os_str().len()).saturating_add(key.2.len()).saturating_add(96)
}

fn findings_bytes(findings: &[Finding]) -> usize {
    findings
        .iter()
        .map(|(file, _, msg)| file.len().saturating_add(msg.len()).saturating_add(48))
        .sum()
}

fn hints_bytes(hints: &[Hint]) -> usize {
    hints
        .iter()
        .map(|(file, _, kind, words)| file.len().saturating_add(kind.len()).saturating_add(words.len()).saturating_add(64))
        .sum()
}

fn verdict_bytes(verdict: &CachedVerdict) -> usize {
    findings_bytes(&verdict.findings).saturating_add(hints_bytes(&verdict.hints))
}

/// Bounded no-follow SHA-256 of `path` atomically verified against `(expected_mtime, expected_len)`.
/// Fails open (`None`) on symlinks, unreadable files, files over `CONTENT_HASH_MAX_BYTES`, or concurrent edits.
fn file_sha256_for_meta(path: &Path, expected_mtime: SystemTime, expected_len: u64) -> Option<String> {
    let (bytes, cut, meta) = fleetd_infra::fs::read_no_follow_meta(path, CONTENT_HASH_MAX_BYTES, false).ok()?;
    if cut || meta.len() != expected_len || meta.modified().ok() != Some(expected_mtime) {
        return None;
    }
    Some(fleetd_infra::crypto::sha256_hex(&bytes))
}

/// Bounded no-follow SHA-256 of `path` for delivery-time staleness checks.
/// Returns `None` on deleted/unreadable files, symlinks, or files over `CONTENT_HASH_MAX_BYTES`.
fn file_sha256(path: &Path) -> Option<String> {
    let (bytes, cut, _) = fleetd_infra::fs::read_no_follow_meta(path, CONTENT_HASH_MAX_BYTES, false).ok()?;
    if cut {
        return None;
    }
    Some(fleetd_infra::crypto::sha256_hex(&bytes))
}

fn file_matches_meta(path: &Path, expected_mtime: SystemTime, expected_len: u64) -> bool {
    std::fs::metadata(path)
        .and_then(|m| Ok((m.modified()?, m.len())))
        .is_ok_and(|(m, l)| m == expected_mtime && l == expected_len)
}

fn clippy_cache_key(knobs: &ClippyKnobs) -> String {
    let mut key = knobs.command.clone();
    for arg in &knobs.args {
        key.push('\0');
        key.push_str(arg);
    }
    key
}

fn editcheck_cache_census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::Reading;
    vec![
        Reading::new(
            "hooks.editcheck.content_cache",
            "editcheck.rs:WorkerState::content_checked",
            "bounded LRU file-check verdicts keyed by (command, path, sha256)",
        )
        .bound(CHECKED_CACHE_CAP)
        .bound_bytes(CONTENT_CACHE_MAX_BYTES as u64)
        .entries(CONTENT_CACHE_ENTRIES.load(Ordering::Relaxed))
        .bytes(CONTENT_CACHE_BYTES.load(Ordering::Relaxed) as u64),
        Reading::new(
            "hooks.editcheck.clippy_content_cache",
            "editcheck.rs:WorkerState::clippy_content_checked",
            "bounded LRU clean Clippy verdicts keyed by (command, path, sha256)",
        )
        .bound(CHECKED_CACHE_CAP)
        .bound_bytes(CONTENT_CACHE_MAX_BYTES as u64)
        .entries(CLIPPY_CONTENT_CACHE_ENTRIES.load(Ordering::Relaxed))
        .bytes(CLIPPY_CONTENT_CACHE_BYTES.load(Ordering::Relaxed) as u64),
        Reading::new(
            "hooks.editcheck.clippy_answers",
            "editcheck.rs:WorkerState::clippy_answers",
            "newest Clippy answers keyed by (command, crate manifest, git tree)",
        )
        .bound(CLIPPY_ANSWERS_CAP)
        .entries(CLIPPY_ANSWERS.load(Ordering::Relaxed)),
    ]
}

#[derive(Clone)]
struct Knobs {
    command: String,
    /// `edit_check.suite_hint`; empty is off.
    suite_hint: String,
    exts: Vec<String>,
    quiet: Duration,
    max_running: usize,
    timeout: Duration,
    ask_again: Duration,
    /// How often one edit of a file is asked again after an unjudged run; 0 asks once.
    ask_again_max: u32,
    /// How often one edit waits for a free slot or a cooling workspace; a wait is no ask.
    wait_max: u32,
    /// Checker `gap:` names that are final: never re-ask on a clock.
    final_gaps: BTreeSet<String>,
    /// Checker `gap:` names asked at most once more (ask 0 and ask 1).
    once_more_gaps: BTreeSet<String>,
    check_slice: String,
    check_slice_policy: fleetd_infra::child::CheckSlicePolicy,
    /// `edit_check.clippy` on with a non-empty `edit_check.clippy_command`; None is off.
    clippy: Option<ClippyKnobs>,
    /// Allowed advisory hint kinds (`twin`, `circle`, `bug`); empty means off.
    hint_kinds: BTreeSet<String>,
    /// Path roots (or bare path components) whose files are throwaway: never checked, never recorded.
    skip_roots: Vec<String>,
    /// The most files one boundary sweep schedules per workspace root; 0 is a site's own off for the sweep.
    sweep_max: usize,
    /// How long before a checkout's last sweep (before now at a first sight) an uncommitted file may have changed
    /// and still be swept.
    sweep_age_s: f64,
    /// How long a text whose asking ended without a verdict is left alone.
    rest: Duration,
}

#[derive(Clone)]
struct ClippyKnobs {
    command: String,
    args: Vec<String>,
    timeout: Duration,
}

fn clippy_knobs(settings: &BTreeMap<String, Value>) -> Option<ClippyKnobs> {
    if settings.get(CLIPPY_KEY).and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let command = settings.get(CLIPPY_COMMAND_KEY).and_then(Value::as_str)?.trim().to_string();
    if command.is_empty() {
        return None;
    }
    let args = settings
        .get(CLIPPY_ARGS_KEY)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let secs = settings
        .get(CLIPPY_TIMEOUT_KEY)
        .and_then(Value::as_f64)
        .filter(|f| f.is_finite() && *f > 0.0)
        .unwrap_or(600.0)
        .min(3600.0);
    Some(ClippyKnobs { command, args, timeout: fleetd_infra::time::safe_duration_secs(secs) })
}

fn knobs(settings: &BTreeMap<String, Value>) -> Option<Knobs> {
    let command = settings.get(COMMAND_KEY).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let clippy = clippy_knobs(settings);
    if command.is_empty() && clippy.is_none() {
        return None;
    }
    let secs = |key: &str, default: f64| {
        settings
            .get(key)
            .and_then(Value::as_f64)
            .filter(|f| f.is_finite() && *f > 0.0)
            .unwrap_or(default)
    };
    let exts = settings
        .get(EXTS_KEY)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|e| !e.is_empty())
        // "." alone names a file with no extension (a script under scripts/), matched by the empty extension below.
        .map(|e| if e == "." { String::new() } else { e.trim_start_matches('.').to_lowercase() })
        .collect();
    let hint_kinds: BTreeSet<String> = settings
        .get(HINT_KINDS_KEY)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|k| HINT_KINDS.contains(&k.as_str()))
        .collect();
    let gap_words = |key: &str, default: &[&str]| -> BTreeSet<String> {
        match settings.get(key).and_then(Value::as_array) {
            Some(items) => items
                .iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
            None => default.iter().map(|s| (*s).to_string()).collect(),
        }
    };
    Some(Knobs {
        command,
        suite_hint: settings.get(SUITE_HINT_KEY).and_then(Value::as_str).unwrap_or("").trim().to_string(),
        exts,
        quiet: fleetd_infra::time::safe_duration_secs(secs(QUIET_KEY, 2.0).min(3600.0)),
        max_running: settings
            .get(MAXRUN_KEY)
            .and_then(Value::as_u64)
            .unwrap_or(2)
            .clamp(1, 16) as usize,
        timeout: fleetd_infra::time::safe_duration_secs(secs(TIMEOUT_KEY, 120.0).min(3600.0)),
        ask_again: fleetd_infra::time::safe_duration_secs(secs(AGAIN_S_KEY, 30.0).min(3600.0)),
        ask_again_max: settings.get(AGAIN_MAX_KEY).and_then(Value::as_u64).unwrap_or(12).min(100) as u32,
        wait_max: settings.get(WAIT_MAX_KEY).and_then(Value::as_u64).unwrap_or(60).min(100) as u32,
        final_gaps: gap_words(FINAL_GAPS_KEY, DEFAULT_FINAL_GAPS),
        once_more_gaps: gap_words(ONCE_MORE_GAPS_KEY, DEFAULT_ONCE_MORE_GAPS),
        check_slice: settings
            .get(CHECK_SLICE_KEY)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        check_slice_policy: fleetd_infra::child::CheckSlicePolicy::from_options(
            settings.get(CHECK_SLICE_RUNTIME_GRACE_KEY).and_then(Value::as_u64),
            settings.get(CHECK_SLICE_RUNTIME_MIN_KEY).and_then(Value::as_u64),
            settings.get(CHECK_SLICE_STOP_TIMEOUT_KEY).and_then(Value::as_u64),
            settings.get(CHECK_SLICE_UNIT_STOP_WAIT_KEY).and_then(Value::as_u64),
        ),
        clippy,
        hint_kinds,
        skip_roots: match settings.get(SKIP_ROOTS_KEY).and_then(Value::as_array) {
            Some(items) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            None => DEFAULT_SKIP_ROOTS.iter().map(|s| (*s).to_string()).collect(),
        },
        sweep_max: settings
            .get(SWEEP_MAX_KEY)
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .min(1000) as usize,
        sweep_age_s: secs(SWEEP_AGE_KEY, 86_400.0),
        rest: fleetd_infra::time::safe_duration_secs(secs(REST_KEY, 3600.0).min(604_800.0)),
    })
}

/// Whether `path` sits under one of `roots`: a root matches as a whole path component (so `scratchpad` never
/// matches `scratchpad-notes.rs`'s directory) or as a leading path prefix (so a site may name an absolute scratch
/// root). Matched on the REAL path — symlinks resolved — so a scratch file reached through a link into the scratch
/// root is skipped too, and a real file whose link happens to point away from one is not.
fn under_skip_roots(path: &str, roots: &[String]) -> bool {
    if roots.is_empty() {
        return false;
    }
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
    let comps: Vec<String> = real.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    roots.iter().any(|r| comps.iter().any(|c| c == r) || real.starts_with(r))
}

/// What a check thread needs, captured when the edit was seen (the caller's environment included — the check
/// runs with the seat's environment, never the daemon's).
#[derive(Clone)]
struct Snap {
    global_dir: PathBuf,
    sd: PathBuf,
    seat: String,
    environ: Arc<BTreeMap<String, String>>,
    knobs: Knobs,
    mix: fleetd_seats::toolmix::Knobs,
    /// Bounded no-follow SHA-256 captured at `fire()` time (None if skipped, unreadable, or oversized).
    content_sha256: Option<String>,
    /// A sweep named the file, no edit tool: it takes a check slot after those an edit tool wrote.
    swept: bool,
    /// When the hook was told (epoch): from here on somebody may wait for the answer. A file one long shell call
    /// wrote is older, and until that call ended nobody could have read a word about it.
    known: f64,
    /// This edit of the file carried the [`suite_hint`], which the checked-edit ledger says as its hint kind.
    suite_hinted: bool,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    global_dir: PathBuf,
    session: String,
    path: String,
}

#[derive(Clone, Copy, Default)]
struct Attempts {
    /// How often this state of the file was asked again after an unjudged run; a new edit starts at 0.
    asks: u32,
    /// How often the command has already run for this state of the file (0 on the first run, then 1, 2, …).
    runs: u32,
    /// How often this state of the file waited for a free slot or a cooling workspace — never an ask.
    waits: u32,
    /// A run asked about many files had no word on this one: the next is about it alone.
    alone: bool,
}

struct Pending {
    mtime: SystemTime,
    len: u64,
    not_before: Instant,
    /// A Stop-flushed entry runs at once and does not wait out another quiet window on an mtime mismatch.
    forced: bool,
    attempts: Attempts,
    /// Since when this entry has waited for a free check slot; a slot that frees is handed to it (None: not waiting).
    queued: Option<Instant>,
    snap: Snap,
}

impl Pending {
    /// Requeue `key` for `not_before` with `next` attempts, or give up (false) when the budget is spent
    /// (`next` is None). A newer edit already waiting keeps its place.
    fn defer(state: &mut WorkerState, key: Key, mtime: SystemTime, len: u64, not_before: Instant, next: Option<Attempts>, snap: Snap) -> bool {
        let Some(next) = next else { return false };
        let asked = Pending { mtime, len, not_before, forced: false, attempts: next, queued: None, snap };
        let waiting = state.pending.entry(key).or_insert(asked);
        // The same text was scheduled again while its run was out: it keeps what it has spent.
        if waiting.mtime == mtime && waiting.len == len && waiting.attempts.asks + waiting.attempts.waits == 0 {
            waiting.attempts = next;
            waiting.not_before = not_before;
            waiting.forced = false;
        }
        true
    }

    /// Come back to the same bytes at `not_before` as an ASK again (a run's "not yet"), or give up (false) once
    /// `edit_check.ask_again_max` asks are spent.
    fn later(state: &mut WorkerState, key: Key, mtime: SystemTime, len: u64, not_before: Instant, attempts: Attempts, snap: Snap) -> bool {
        Self::defer(
            state,
            key,
            mtime,
            len,
            not_before,
            (attempts.asks < snap.knobs.ask_again_max)
                .then(|| Attempts { asks: attempts.asks + 1, ..attempts }),
            snap,
        )
    }

    fn wait(state: &mut WorkerState, key: Key, mtime: SystemTime, len: u64, not_before: Instant, attempts: Attempts, snap: Snap) -> bool {
        Self::defer(
            state,
            key,
            mtime,
            len,
            not_before,
            (attempts.waits < snap.knobs.wait_max)
                .then(|| Attempts { waits: attempts.waits + 1, ..attempts }),
            snap,
        )
    }
}

/// A text the compiler stopped short of, kept until a run judges it.
struct Stopped {
    key: Key,
    mtime: SystemTime,
    len: u64,
    at: Instant,
    root: PathBuf,
    /// The file the checker said stopped it, resolved against the checkout.
    blocker: Option<PathBuf>,
    /// Mending files that already had it asked again.
    woken: BTreeSet<PathBuf>,
    snap: Snap,
}

/// What one run of `path` says to the stopped texts.
struct Answered {
    command: String,
    path: PathBuf,
    root: PathBuf,
    judged: bool,
    /// Clean, so the crate compiles again; otherwise only texts blocked by this very file are due.
    clean: bool,
    /// The run had no error of this file's own.
    mends: bool,
    stopped: Option<Box<Stopped>>,
    /// The session and seat this run answered to.
    by: (Key, Snap),
}

/// A stopped text an earlier daemon left in the day files.
struct Lost {
    seat: String,
    path: PathBuf,
    sha256: String,
    at: u64,
    /// Asks the text already had after its first stop.
    spent: usize,
}

fn spent_woken(spent: usize) -> BTreeSet<PathBuf> {
    (0..spent.min(WOKEN_MAX)).map(|n| PathBuf::from(n.to_string())).collect()
}

/// The texts whose newest judged or stopped row, of yesterday's and today's day files, says the compiler stopped short of them.
fn lost_rows(global_dir: &Path) -> Vec<Lost> {
    let dir = global_dir.join(".state").join(CHECKED_LEDGER_DIR);
    let today = (now_epoch().max(0.0) as i64).div_euclid(86_400);
    let mut newest: HashMap<(String, String), Option<Lost>> = HashMap::new();
    for day in [today - 1, today] {
        // fail-open-allow: no day file or an unread one owes nobody an ask; the next edit checks its file as ever
        let Ok(text) = std::fs::read_to_string(dir.join(format!("{}.jsonl", checked_day_str(day)))) else { continue };
        for row in text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
            let (Some(seat), Some(path)) = (row["seat"].as_str(), row["path"].as_str()) else { continue };
            let slot = newest.entry((seat.to_string(), path.to_string())).or_default();
            let stopped = row["reason"].as_str().is_some_and(|r| r.contains(STOPPED_GAP));
            let sha = row["sha256"].as_str();
            if stopped {
                *slot = sha.map(|sha256| Lost {
                    seat: seat.to_string(),
                    path: PathBuf::from(path),
                    sha256: sha256.to_string(),
                    at: row["at"].as_u64().unwrap_or(0),
                    spent: slot.as_ref().filter(|b| b.sha256 == sha256).map_or(0, |b| b.spent + 1),
                });
            } else if matches!(row["outcome"].as_str(), Some("clean" | "errors"))
                || slot.as_ref().is_some_and(|b| Some(b.sha256.as_str()) != sha)
            {
                *slot = None;
            }
        }
    }
    newest.into_values().flatten().collect()
}

/// Remember again the lost texts of this clean run's seat and crate that still read as they did.
fn recall(state: &mut WorkerState, a: &Answered) {
    let (key, snap) = &a.by;
    let Some(lost) = state.lost.get_mut(&key.global_dir) else { return };
    let (mine, others): (Vec<Lost>, Vec<Lost>) = std::mem::take(lost).into_iter().partition(|l| l.seat == snap.seat && workspace_root(&l.path) == a.root);
    *lost = others;
    // A subagent's clean run recalls into its parent session so findings never land in an ephemeral subagent sd.
    let owner = key.session.split("/agents/").next().unwrap_or(&key.session).to_string();
    let sd = session_dir(&key.global_dir, &owner);
    for l in mine {
        let Ok((mtime, len)) = std::fs::metadata(&l.path).and_then(|m| Ok((m.modified()?, m.len()))) else { continue };
        if state.stopped.len() >= STOPPED_CAP || file_sha256_for_meta(&l.path, mtime, len).as_deref() != Some(l.sha256.as_str()) {
            continue;
        }
        let mut snap = snap.clone();
        snap.sd = sd.clone();
        snap.knobs.command = a.command.clone();
        snap.content_sha256 = Some(l.sha256);
        let age = Duration::from_secs((now_epoch().max(0.0) as u64).saturating_sub(l.at));
        let at = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
        let woken = spent_woken(l.spent);
        let key = Key { global_dir: key.global_dir.clone(), session: owner.clone(), path: l.path.to_string_lossy().into_owned() };
        let stopped = Stopped { key, mtime, len, at, root: a.root.clone(), blocker: None, woken, snap };
        state.stopped.entry((a.command.clone(), l.path)).or_insert(stopped);
    }
}

/// Whether a stopped text is still what its file reads. The same bytes written again (a revert taken back, a
/// checkout there and back) keep it, under the new time.
fn still_reads(path: &Path, s: &mut Stopped) -> bool {
    if file_matches_meta(path, s.mtime, s.len) {
        return true;
    }
    let Ok((mtime, len)) = std::fs::metadata(path).and_then(|m| Ok((m.modified()?, m.len()))) else { return false };
    if len != s.len || s.snap.content_sha256.is_none() || file_sha256_for_meta(path, mtime, len) != s.snap.content_sha256 {
        return false;
    }
    s.mtime = mtime;
    true
}

/// Keep or drop this file's stopped text, then ask again for the texts this run shows mended, newest first.
fn answered(state: &mut WorkerState, a: Answered) {
    let own = (a.command.clone(), a.path.clone());
    let global_dir = &a.by.0.global_dir;
    let lost = state.lost.entry(global_dir.clone()).or_insert_with(|| lost_rows(global_dir));
    let mut lost_spent = None;
    if a.judged || a.stopped.is_some() {
        let seat = &a.by.1.seat;
        if let Some(ref stopped) = a.stopped {
            lost_spent = lost
                .iter()
                .find(|l| l.seat == *seat && l.path == a.path && Some(l.sha256.as_str()) == stopped.snap.content_sha256.as_deref())
                .map(|l| l.spent);
        }
        lost.retain(|l| !(l.seat == *seat && l.path == a.path));
    }
    if a.clean {
        recall(state, &a);
    }
    if let Some(mut stopped) = a.stopped {
        if let Some(before) = state.stopped.remove(&own).filter(|b| b.mtime == stopped.mtime && b.len == stopped.len) {
            stopped.woken = before.woken;
        } else if let Some(spent) = lost_spent {
            stopped.woken = spent_woken(spent);
        }
        if state.stopped.len() >= STOPPED_CAP {
            if let Some(oldest) = state.stopped.iter().min_by_key(|(_, s)| s.at).map(|(k, _)| k.clone()) {
                state.stopped.remove(&oldest);
            }
        }
        state.stopped.insert(own.clone(), *stopped);
    } else if a.judged {
        state.stopped.remove(&own);
    }
    if !a.mends {
        return;
    }
    // A text that changed since is its own edit's to check.
    state.stopped.retain(|(_, path), s| still_reads(path, s));
    let mut due: Vec<((String, PathBuf), Instant)> = state
        .stopped
        .iter()
        .filter(|((command, path), s)| {
            *command == a.command
                && *path != a.path
                && ((a.clean && s.root == a.root) || s.blocker.as_ref() == Some(&a.path))
                && s.woken.len() < WOKEN_MAX
                && !s.woken.contains(&a.path)
        })
        .map(|(k, s)| (k.clone(), s.at))
        .collect();
    due.sort_by_key(|x| std::cmp::Reverse(x.1));
    for (file, _) in due.into_iter().take(WAKE_MAX) {
        let Some(s) = state.stopped.get_mut(&file) else { continue };
        s.woken.insert(a.path.clone());
        state.resting.remove(&file);
        // An ask already spent: past the rest and the cooldown, and a second stop ends it here.
        let attempts = Attempts { asks: 1, runs: 1, ..Attempts::default() };
        let asked = Pending { mtime: s.mtime, len: s.len, not_before: Instant::now(), forced: false, attempts, queued: None, snap: s.snap.clone() };
        state.pending.insert(s.key.clone(), asked);
    }
}

/// `max_running` per seat: checks past the bound are skipped, never queued (a queue would make "at most N at a
/// time" a lie about when they run).
struct Gate {
    cap: usize,
    running: AtomicUsize,
}

impl Gate {
    fn new(cap: usize) -> Self {
        Self { cap, running: AtomicUsize::new(0) }
    }
    fn try_take(&self) -> bool {
        let mut seen = self.running.load(Ordering::SeqCst);
        loop {
            if seen >= self.cap {
                return false;
            }
            match self.running.compare_exchange_weak(seen, seen + 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return true,
                Err(actual) => seen = actual,
            }
        }
    }
    fn release(&self) {
        self.running.fetch_sub(1, Ordering::SeqCst);
    }
}

enum Msg {
    Schedule { key: Key, mtime: SystemTime, len: u64, snap: Box<Snap> },
    Flush { global_dir: PathBuf, session: String },
    CacheVerdict { command: String, path: PathBuf, sha256: String, verdict: CachedVerdict },
    ForgetVerdict { command: String, path: PathBuf, sha256: String },
    /// `again` carries what a run that said "not yet" (exit 2, no finding) needs to be asked once more.
    /// `rest` is set when the checker's own word ended the asking: these bytes are left alone that long.
    /// `judged` says the run answered for this file's bytes: only a judged run may mark them checked, or an
    /// unjudged run's entry would swallow the re-ask (and any later ask of the same bytes).
    Done { command: String, path: PathBuf, mtime: SystemTime, len: u64, root: PathBuf, stuck: bool, judged: bool, rest: Option<Duration>, again: Option<Box<(Key, Attempts, Snap)>> },
    /// Sent behind `Done`: see [`answered`].
    Answered(Box<Answered>),
    /// A check thread ended. The worker frees its slot and hands it on in the same step, so no newer edit slips in.
    Freed { seat: String, gate: Arc<Gate> },
    /// A checkout's Clippy run ended: its slot frees, and `files` (each at the state it was asked for) are cached as
    /// judged unless the run was not checked. `snap` rides along so `clippy_ran` is bumped only after the cache writes
    /// have landed on the worker actor (preventing callers observing `clippy_ran == 1` from mutating the file before
    /// `file_matches_meta` and `clippy_content_checked` finish).
    ClippyDone {
        root: PathBuf,
        /// Files whose errors were held back: the crate's next run judges them.
        held: Option<Box<ClippyJob>>,
        clippy_key: String,
        files: Vec<(PathBuf, SystemTime, u64)>,
        clean_hashes: Vec<(PathBuf, String)>,
        end: ClippyEnd,
        snap: Box<Snap>,
    },
}

struct Worker {
    tx: Sender<Msg>,
}

static WORKER: OnceLock<Worker> = OnceLock::new();

fn worker() -> &'static Worker {
    WORKER.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(editcheck_cache_census()));
        let (tx, rx) = channel::<Msg>();
        let tx_done = tx.clone();
        let _ = std::thread::Builder::new().name("editcheck".into()).spawn(move || run(rx, tx_done));
        Worker { tx }
    })
}

/// Maximum parent directory hops when resolving a file's workspace root anchor.
const WORKSPACE_ROOT_MAX_DEPTH: usize = 12;

/// Nearest workspace anchor (`.git`, `Cargo.toml`, or `package.json`) above `path`, else `path`'s parent.
/// Metadata-only: reads zero file bytes.
fn workspace_root(path: &Path) -> PathBuf {
    let start = path.parent().unwrap_or_else(|| Path::new("/"));
    let mut cur = start;
    for _ in 0..WORKSPACE_ROOT_MAX_DEPTH {
        if cur.join(".git").exists() || cur.join("Cargo.toml").exists() || cur.join("package.json").exists() {
            return cur.to_path_buf();
        }
        let Some(parent) = cur.parent() else { break };
        if parent == cur {
            break;
        }
        cur = parent;
    }
    start.to_path_buf()
}

const AUTO_COMMAND: &str = "auto";

/// How far up from the edited file the toolchain markers (`go.mod`, `tsconfig.json`, `node_modules/.bin/tsc`) are
/// looked for — the same bound [`workspace_root`] walks.
const AUTO_MARKER_MAX_DEPTH: usize = 12;

/// The directories above `path`'s own, nearest first, bounded by [`AUTO_MARKER_MAX_DEPTH`].
fn marker_dirs(path: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut cur = path.parent();
    for _ in 0..AUTO_MARKER_MAX_DEPTH {
        let Some(dir) = cur else { break };
        dirs.push(dir.to_path_buf());
        match dir.parent() {
            Some(parent) if parent != dir => cur = Some(parent),
            _ => break,
        }
    }
    dirs
}

/// `path` is an executable file (a `node_modules/.bin` entry resolves through its symlink).
fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else { return false };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// `name` is an executable file on `path_env` — the seat's own PATH, never the daemon's.
fn on_path(name: &str, path_env: Option<&str>) -> bool {
    let Some(path_env) = path_env else { return false };
    std::env::split_paths(path_env).any(|dir| is_executable_file(&dir.join(name)))
}

/// The Python fallback's whole check, `python3 -c`'s script: compile() the file and print the finding itself in the
/// `file:line: msg` shape every checker here answers in — the interpreter's own traceback (`File "...", line N`)
/// is a shape `parse_output` does not read. It sits inside the command's single quotes, so it holds double quotes
/// only and no apostrophe.
const PY_COMPILE_SCRIPT: &str = "import sys\nf=sys.argv[1]\ntry:\n compile(open(f,encoding=\"utf-8\",errors=\"replace\").read(),f,\"exec\")\nexcept (SyntaxError,ValueError) as e:\n print(\"%s:%s: %s\"%(f,getattr(e,\"lineno\",0) or 1,getattr(e,\"msg\",str(e))))\n sys.exit(1)";

fn auto_command(path: &Path, path_env: Option<&str>) -> Option<String> {
    let dirs = marker_dirs(path);
    match path.extension()?.to_string_lossy().to_lowercase().as_str() {
        "go" => {
            if !dirs.iter().any(|d| d.join("go.mod").is_file()) || !on_path("go", path_env) {
                return None;
            }
            Some("go vet '{file}'".to_string())
        }
        "ts" | "tsx" | "mts" | "cts" => {
            if !dirs.iter().any(|d| d.join("tsconfig.json").is_file()) || !on_path("node", path_env) {
                return None;
            }
            let tsc = dirs
                .iter()
                .map(|d| d.join("node_modules/.bin/tsc"))
                .find(|c| is_executable_file(c))
                .map(|c| sh_quote(&c.to_string_lossy()))
                .or_else(|| on_path("tsc", path_env).then(|| "tsc".to_string()))?;
            Some(format!("{tsc} --noEmit --skipLibCheck --pretty false '{{file}}'"))
        }
        "py" | "pyi" => {
            if on_path("ruff", path_env) {
                return Some("ruff check --output-format concise '{file}'".to_string());
            }
            ["python3", "python"]
                .iter()
                .find(|py| on_path(py, path_env))
                .map(|py| format!("{py} -c '{PY_COMPILE_SCRIPT}' '{{file}}'"))
        }
        _ => None,
    }
}

struct WorkerState {
    pending: BTreeMap<Key, Pending>,
    gates: HashMap<String, Arc<Gate>>,
    checked: HashMap<(String, PathBuf), (SystemTime, u64)>,
    /// Texts whose asking ended without a verdict, left alone until the instant beside them.
    resting: HashMap<(String, PathBuf), (SystemTime, u64, Instant)>,
    /// Texts the compiler stopped short of, by command and path.
    stopped: HashMap<(String, PathBuf), Stopped>,
    /// Per state dir: the stopped texts its day files hold that no run of this daemon has spoken of.
    lost: HashMap<PathBuf, Vec<Lost>>,
    content_checked: ContentCache<CachedVerdict>,
    unchecked_until: HashMap<(String, PathBuf), Instant>,
    /// Per checkout root: whether its one Clippy runs, and the crates waiting behind it.
    clippy: HashMap<PathBuf, ClippySlot>,
    /// `path -> (mtime, len)` Clippy already judged, so an unchanged file never asks again.
    clippy_checked: HashMap<PathBuf, (SystemTime, u64)>,
    /// Bounded LRU of `(clippy_key, path, sha256)` clean Clippy verdicts so unchanged clean `.rs` files skip Clippy.
    clippy_content_checked: ContentCache<()>,
    /// The newest answers by the tree they judged, oldest first.
    clippy_answers: VecDeque<Arc<ClippyAnswer>>,
    tx: Sender<Msg>,
}

#[derive(Default)]
struct ClippySlot {
    running: bool,
    /// Keyed by the crate's manifest: edits to one crate while a run goes on coalesce into one follow-up run.
    queued: BTreeMap<PathBuf, ClippyJob>,
}

/// What Clippy said of one crate at one git tree: the same bytes under the same command have one answer.
struct ClippyAnswer {
    clippy_key: String,
    /// The crate's Cargo.toml, absolute, so another checkout's answer is never taken.
    manifest: PathBuf,
    tree: String,
    diags: Vec<Finding>,
    /// The run succeeded: a file it does not name is clean.
    ok: bool,
}

/// How a Clippy request ended.
enum ClippyEnd {
    Unchecked,
    /// Answered by an earlier run of the same tree; nothing was run.
    Again,
    Ran(Option<ClippyAnswer>),
}

/// One Clippy run: a crate of one checkout, and the edited files whose lints it reports.
struct ClippyJob {
    root: PathBuf,
    /// The crate's Cargo.toml, relative to `root`.
    manifest: PathBuf,
    krate: String,
    /// Edited file -> (mtime, len, session_dir, optional content sha256) when asked.
    files: BTreeMap<PathBuf, (SystemTime, u64, PathBuf, Option<String>)>,
    /// The latest asker's snapshot: the environment and knobs the run uses, the counters it bumps.
    snap: Snap,
}

fn forget_cached(state: &mut WorkerState, command: &str, path: &Path, sha256: &str) {
    let key = (command.to_string(), path.to_path_buf(), sha256.to_string());
    if state.content_checked.remove(&key).is_none() {
        return;
    }
    CONTENT_CACHE_ENTRIES.store(state.content_checked.len(), Ordering::Relaxed);
    CONTENT_CACHE_BYTES.store(state.content_checked.bytes(), Ordering::Relaxed);
    state.checked.remove(&(command.to_string(), path.to_path_buf()));
}

pub fn forget_verdict(command: &str, path: &Path, sha256: &str) {
    let _ = worker().tx.send(Msg::ForgetVerdict {
        command: command.to_string(),
        path: path.to_path_buf(),
        sha256: sha256.to_string(),
    });
}

fn run(rx: Receiver<Msg>, tx: Sender<Msg>) {
    let mut state = WorkerState {
        pending: BTreeMap::new(),
        gates: HashMap::new(),
        checked: HashMap::new(),
        resting: HashMap::new(),
        stopped: HashMap::new(),
        lost: HashMap::new(),
        content_checked: ContentCache::new(CHECKED_CACHE_CAP, CONTENT_CACHE_MAX_BYTES),
        unchecked_until: HashMap::new(),
        clippy: HashMap::new(),
        clippy_checked: HashMap::new(),
        clippy_content_checked: ContentCache::new(CHECKED_CACHE_CAP, CONTENT_CACHE_MAX_BYTES),
        clippy_answers: VecDeque::new(),
        tx,
    };
    loop {
        let now = Instant::now();
        for key in in_turn(&state, |p| p.not_before <= now) {
            fleetd_infra::dutyio::fold("editcheck", || fire(&mut state, &key));
        }
        let wait = state
            .pending
            .values()
            .map(|p| p.not_before)
            .min()
            .map(|t| t.saturating_duration_since(now))
            .unwrap_or(Duration::from_secs(300))
            .clamp(Duration::from_millis(20), Duration::from_secs(30));
        match rx.recv_timeout(wait) {
            Ok(Msg::Schedule { key, mtime, len, mut snap }) => {
                // A file an edit tool wrote stays one when a sweep names it too.
                if let Some(old) = state.pending.get_mut(&key) {
                    snap.swept &= old.snap.swept;
                    old.snap.swept = snap.swept;
                }
                // A sweep names the same text at every boundary: one already waiting to be asked again keeps its
                // count, or the budget would start over each time and never end.
                let asking = |p: &Pending| p.mtime == mtime && p.len == len && p.attempts.asks + p.attempts.waits > 0;
                if state.pending.get(&key).is_some_and(asking) {
                    continue;
                }
                state.pending.insert(
                    key,
                    Pending { mtime, len, not_before: Instant::now() + snap.knobs.quiet, forced: false, attempts: Attempts::default(), queued: None, snap: *snap },
                );
            }
            Ok(Msg::Flush { global_dir, session }) => {
                let sd = session_dir(&global_dir, &session);
                for p in state.pending.values_mut().filter(|p| p.attempts.asks == 0 && p.snap.global_dir == global_dir && p.snap.sd == sd) {
                    p.not_before = Instant::now();
                    p.forced = true;
                }
            }
            Ok(Msg::CacheVerdict { command, path, sha256, verdict }) => {
                let vbytes = verdict_bytes(&verdict);
                state.content_checked.insert((command, path, sha256), verdict, vbytes);
                CONTENT_CACHE_ENTRIES.store(state.content_checked.len(), Ordering::Relaxed);
                CONTENT_CACHE_BYTES.store(state.content_checked.bytes(), Ordering::Relaxed);
            }
            Ok(Msg::ForgetVerdict { command, path, sha256 }) => forget_cached(&mut state, &command, &path, &sha256),
            Ok(Msg::Done { command, path, mtime, len, root, stuck, judged, mut rest, again }) => {
                if let Some(again) = again.filter(|_| file_matches_meta(&path, mtime, len)) {
                    let (key, attempts, snap) = *again;
                    let not_before = Instant::now() + snap.knobs.ask_again;
                    if !Pending::later(&mut state, key, mtime, len, not_before, attempts, snap.clone()) {
                        rest = Some(snap.knobs.rest);
                        if attempts.asks > 0 {
                            // The ask budget is spent after real asks: one row says the asking stopped, with the runs it took.
                            let why = format!("still not judged after {} runs", attempts.runs);
                            record_checked(&snap, &path, snap.content_sha256.as_deref(), "not_checked", None, Some(&why));
                        }
                    }
                }
                if let Some(pause) = rest {
                    if state.resting.len() >= CHECKED_CACHE_CAP {
                        state.resting.clear();
                    }
                    state.resting.insert((command.clone(), path.clone()), (mtime, len, Instant::now() + pause));
                }
                if stuck {
                    let now = Instant::now();
                    if state.unchecked_until.len() >= COOLDOWN_CAP {
                        state.unchecked_until.retain(|_, until| *until > now);
                        if state.unchecked_until.len() >= COOLDOWN_CAP {
                            state.unchecked_until.clear();
                        }
                    }
                    state.unchecked_until.insert((command, root), now + STUCK_COOLDOWN);
                } else {
                    state.unchecked_until.remove(&(command.clone(), root));
                    // The checker ran here, so no cooldown — but a run that settled nothing for this file judged nothing either: its
                    // bytes stay un-checked so the re-ask (and a later ask of the same bytes) still runs.
                    if judged {
                        if state.checked.len() >= CHECKED_CACHE_CAP {
                            state.checked.clear();
                        }
                        state.checked.insert((command, path), (mtime, len));
                    }
                }
            }
            Ok(Msg::Answered(a)) => answered(&mut state, *a),
            Ok(Msg::Freed { seat, gate }) => {
                gate.release();
                for key in in_turn(&state, |p| p.queued.is_some() && p.snap.seat == seat) {
                    if gate.running.load(Ordering::SeqCst) >= gate.cap {
                        break;
                    }
                    fleetd_infra::dutyio::fold("editcheck", || fire(&mut state, &key));
                }
            }
            Ok(Msg::ClippyDone { root, held, clippy_key, mut files, clean_hashes, end, snap }) => {
                if let Some(held) = held {
                    files.retain(|(path, ..)| !held.files.contains_key(path));
                    if let Some(slot) = state.clippy.get_mut(&root) {
                        // Behind the later edit's own run of this crate where one waits, so one run answers both.
                        match slot.queued.entry(root.join(&held.manifest)) {
                            std::collections::btree_map::Entry::Occupied(mut waiting) => {
                                for (path, asked) in held.files {
                                    waiting.get_mut().files.entry(path).or_insert(asked);
                                }
                            }
                            std::collections::btree_map::Entry::Vacant(free) => {
                                free.insert(*held);
                            }
                        }
                    }
                }
                if !matches!(end, ClippyEnd::Unchecked) {
                    if state.clippy_checked.len() >= CHECKED_CACHE_CAP {
                        state.clippy_checked.clear();
                    }
                    for (path, mtime, len) in files {
                        state.clippy_checked.insert(path, (mtime, len));
                    }
                    for (path, sha256) in clean_hashes {
                        state.clippy_content_checked.insert((clippy_key.clone(), path, sha256), (), 0);
                    }
                    CLIPPY_CONTENT_CACHE_ENTRIES.store(state.clippy_content_checked.len(), Ordering::Relaxed);
                    CLIPPY_CONTENT_CACHE_BYTES.store(state.clippy_content_checked.bytes(), Ordering::Relaxed);
                }
                if let Some(slot) = state.clippy.get_mut(&root) {
                    slot.running = false;
                }
                let counted = if matches!(end, ClippyEnd::Again) { "clippy_cache_hit" } else { "clippy_ran" };
                if let ClippyEnd::Ran(Some(answer)) = end {
                    if state.clippy_answers.len() >= CLIPPY_ANSWERS_CAP {
                        state.clippy_answers.pop_front();
                    }
                    state.clippy_answers.push_back(Arc::new(answer));
                    CLIPPY_ANSWERS.store(state.clippy_answers.len(), Ordering::Relaxed);
                }
                bump(&snap, counted);
                clippy_start_next(&mut state, &root);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// The entries `wanted`, in the order they get a slot: those asked before (they collect work the checker has done
/// since), then what an edit tool wrote before what a sweep named, each the longest waiting first. Never key order,
/// which starved the same files behind every new edit.
fn in_turn(state: &WorkerState, wanted: impl Fn(&Pending) -> bool) -> Vec<Key> {
    let mut turn: Vec<(bool, bool, Instant, &Key)> = state
        .pending
        .iter()
        .filter(|(_, p)| wanted(p))
        .map(|(k, p)| (p.attempts.asks == 0, p.snap.swept, p.queued.unwrap_or(p.not_before), k))
        .collect();
    turn.sort();
    turn.into_iter().map(|(_, _, _, k)| k.clone()).collect()
}

const FILES: &str = "{files}";
/// The most files of one question; the checker takes no more.
const FILES_MAX: usize = 20;
/// The line by which a checker asked about several files ends its word on one:
/// `file-checked: exit=N sha256=S path=FILE`.
const FILE_CHECKED: &str = "file-checked:";
const CHANGED_REASON: &str = "the file changed after the question; it is asked again";

/// How often the word of a run about several files is looked for.
const FILE_CHECKED_EVERY: Duration = Duration::from_millis(250);

/// One file that is ready to be checked.
#[derive(Clone)]
struct Asked {
    key: Key,
    attempts: Attempts,
    path: PathBuf,
    mtime: SystemTime,
    len: u64,
    root: PathBuf,
    command: String,
    queued: Option<Instant>,
    snap: Snap,
}

/// The files that may go out in the question of `first`, in turn: due, of its session and workspace, asked as often,
/// and named by the same hand. What an edit tool wrote takes only files of its own crate along, whose compile it waits
/// for anyway.
fn beside(state: &WorkerState, first: &Asked) -> Vec<Key> {
    let rust = |path: &Path| path.extension().is_some_and(|ext| ext == "rs");
    if first.attempts.alone || !first.command.contains(FILES) || !rust(&first.path) {
        return Vec::new();
    }
    let crate_of = |path: &Path| path.ancestors().skip(1).take(CLIPPY_ROOT_MAX_DEPTH).find(|dir| dir.join("Cargo.toml").is_file()).map(Path::to_path_buf);
    let (now, own) = (Instant::now(), crate_of(&first.path));
    let mut keys = in_turn(state, |p| (p.not_before <= now || p.queued.is_some()) && !p.attempts.alone && p.attempts.runs == first.attempts.runs
        && p.snap.swept == first.snap.swept && p.snap.seat == first.snap.seat && p.snap.knobs.command == first.command);
    keys.retain(|key| {
        let path = Path::new(&key.path);
        key.session == first.key.session && key.global_dir == first.key.global_dir && rust(path)
            && workspace_root(path) == first.root && (first.snap.swept || crate_of(path) == own)
    });
    keys
}

/// One due entry, with the files that go out beside it: gate open? Then the check itself runs on its own thread so one
/// slow command never holds the worker (or the seat's other files) hostage.
fn fire(state: &mut WorkerState, key: &Key) {
    let Some(first) = ready(state, key) else { return };
    if state.gates.len() >= GATES_CAP && !state.gates.contains_key(&first.snap.seat) {
        state.gates.retain(|_, g| g.running.load(Ordering::SeqCst) > 0);
    }
    let gate = Arc::clone(
        state
            .gates
            .entry(first.snap.seat.clone())
            .or_insert_with(|| Arc::new(Gate::new(first.snap.knobs.max_running))),
    );
    if !gate.try_take() {
        let Asked { key, attempts, path, mtime, len, queued, snap, .. } = first;
        let not_before = Instant::now() + snap.knobs.ask_again;
        let since = queued.unwrap_or_else(Instant::now);
        if Pending::wait(state, key.clone(), mtime, len, not_before, attempts, snap.clone()) {
            if let Some(waiting) = state.pending.get_mut(&key) {
                waiting.queued = Some(since);
            }
        } else {
            bump(&snap, "skipped");
            if attempts.waits > 0 {
                let why = format!("waited {} times for a free check slot", attempts.waits);
                record_checked(&snap, &path, snap.content_sha256.as_deref(), "not_checked", None, Some(&why));
            }
        }
        return;
    }
    let others = beside(state, &first);
    let mut files = vec![first];
    for key in others {
        if files.len() == FILES_MAX {
            break;
        }
        files.extend(ready(state, &key));
    }
    let snaps: Vec<Snap> = files.iter().map(|file| file.snap.clone()).collect();
    let (run_gate, run_tx, seat) = (Arc::clone(&gate), state.tx.clone(), snaps[0].seat.clone());
    if std::thread::Builder::new().name("editcheck-run".into()).spawn(move || {
        run_in_slot(seat, run_gate, run_tx.clone(), || run_checks(files, &run_tx));
    }).is_err() {
        gate.release();
        for snap in &snaps {
            bump(snap, "skipped");
        }
    }
}

fn suite_hint(snap: &mut Snap, path: &Path) {
    if snap.knobs.suite_hint.is_empty() {
        return;
    }
    let Some((root, suite, line)) = cut_suite(path) else { return };
    let command = snap.knobs.suite_hint.replace("{suite}", &suite).replace("{root}", &sh_quote(&root.to_string_lossy()));
    let words = format!("main runs this test in a tree that holds only the files its gate-suite line names; before you land, run it so: {command}");
    let hint: Hint = (path.to_string_lossy().into_owned(), line, "suite".to_string(), words);
    if load_hint_seen(&snap.sd).contains(&(hint.0.clone(), hint.2.clone(), hint.3.clone())) {
        return;
    }
    append_hint(&snap.sd, &snap.seat, &hint, None, line_at(path, line).as_deref());
    snap.suite_hinted = true;
}

/// The checkout, the path in it and the line number of the `gate-suite:` line of a script that go/suites runs in a cut
/// tree: named as a test, with "gate-suite: <seconds> <pattern>" in its first 40 lines. A path the shell would read
/// as more than a name answers None.
fn cut_suite(path: &Path) -> Option<(PathBuf, String, u64)> {
    let name = path.file_name()?.to_str()?;
    let (stem, ext) = name.split_once('.').unwrap_or((name, ""));
    let named = ext == "test.mjs"
        || matches!(ext, "" | "py" | "sh") && (stem.starts_with("test_") || stem.starts_with("test-") || stem.ends_with("-test") || stem.ends_with("_test"));
    if !named {
        return None;
    }
    let text = String::from_utf8(fleetd_infra::fs::read_regular(path).ok()?).ok()?;
    let (at, reach) = text.lines().take(40).enumerate().find_map(|(at, l)| Some((at, l.strip_prefix("# gate-suite: ").or_else(|| l.strip_prefix("// gate-suite: "))?)))?;
    if reach.split_whitespace().nth(1) == Some("always") {
        return None;
    }
    let root = checkout(path)?;
    let suite = path.strip_prefix(root).ok()?.to_str()?;
    if !suite.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b)) {
        return None;
    }
    Some((root.to_path_buf(), suite.to_string(), at as u64 + 1))
}

/// The entry of `key`, taken out of the queue, when it is to be checked now: still quiet? unchanged since last verdict?
/// workspace cooled down? None: it was answered here, waits on, or is gone.
fn ready(state: &mut WorkerState, key: &Key) -> Option<Asked> {
    let mut p = state.pending.remove(key)?;
    let path = PathBuf::from(&key.path);
    let (mtime, len) = match std::fs::metadata(&path).and_then(|m| Ok((m.modified()?, m.len()))) {
        Ok((mtime, len)) if !p.forced && (mtime != p.mtime || len != p.len) => {
            // Touched since it was scheduled (an edit the hook never saw, or a rewrite): the quiet window restarts.
            p.snap.content_sha256 = None;
            state.pending.insert(key.clone(), Pending { mtime, len, not_before: Instant::now() + p.snap.knobs.quiet, forced: false, attempts: Attempts::default(), queued: None, snap: p.snap });
            return None;
        }
        Ok(pair) => pair,
        // Deleted before its check: nothing to check, nothing to count.
        Err(_) => return None,
    };
    let same_meta = mtime == p.mtime && len == p.len;
    // A file to be asked again that changed since is its new edit's to check, seen by the hook or not.
    if p.attempts.asks > 0 && !same_meta {
        return None;
    }
    // Reuse the SHA-256 already computed on the first attempt when retrying the same unchanged (mtime, len) file
    // after either an unjudged ask or a busy-gate/cooldown wait.
    let mut cached_sha: Option<Option<String>> = (same_meta && (p.attempts.asks > 0 || p.attempts.waits > 0))
        .then(|| p.snap.content_sha256.clone())
        .filter(Option::is_some);
    let mut get_sha = || -> Option<String> {
        cached_sha.get_or_insert_with(|| file_sha256_for_meta(&path, mtime, len)).clone()
    };
    if p.attempts.asks == 0 && p.attempts.waits == 0 {
        suite_hint(&mut p.snap, &path);
    }
    if p.snap.knobs.clippy.is_some() && (!same_meta || (p.attempts.asks == 0 && p.attempts.waits == 0)) {
        clippy_request(state, &p.snap, &path, mtime, len, &mut get_sha);
    }
    if p.snap.knobs.command.is_empty() {
        return None;
    }
    let command = if p.snap.knobs.command == AUTO_COMMAND {
        auto_command(&path, p.snap.environ.get("PATH").map(String::as_str))?
    } else {
        p.snap.knobs.command.clone()
    };
    let check_key = (command.clone(), path.clone());
    if state.checked.get(&check_key) == Some(&(mtime, len)) {
        return None;
    }
    let resting = |&(m, l, until): &(SystemTime, u64, Instant)| m == mtime && l == len && Instant::now() < until;
    if p.attempts.asks == 0 && state.resting.get(&check_key).is_some_and(resting) {
        return None;
    }
    let sha256 = get_sha();
    let root = workspace_root(&path);
    if let Some(ref hash) = sha256 {
        let content_key = (command.clone(), path.clone(), hash.clone());
        if let Some(cached) = state.content_checked.get(&content_key).cloned() {
            if state.checked.len() >= CHECKED_CACHE_CAP {
                state.checked.clear();
            }
            state.checked.insert(check_key, (mtime, len));
            // A text put back to one found clean mends as a clean run does.
            let clean = !cached.findings.iter().any(|(file, _, _)| names_file(file, &path, &root));
            answered(state, Answered { command: command.clone(), path: path.clone(), root: root.clone(), judged: true, clean, mends: clean, stopped: None, by: (key.clone(), p.snap.clone()) });
            if !cached.findings.is_empty() {
                append_findings(&p.snap.sd, &cached.findings, &path, Some(hash.as_str()), Some(command.as_str()), cached.since);
                record_checked(&p.snap, &path, Some(hash.as_str()), "errors", None, None);
                bump(&p.snap, "cache_hit");
                bump(&p.snap, "reported");
            } else {
                let seen = load_hint_seen(&p.snap.sd);
                let chosen = pick_hint(&cached.hints, &path, &root, &p.snap.knobs.hint_kinds, &seen);
                if let Some(ref h) = chosen {
                    append_hint(&p.snap.sd, &p.snap.seat, h, Some(hash.as_str()), line_at(&path, h.1).as_deref());
                }
                record_checked(
                    &p.snap,
                    &path,
                    Some(hash.as_str()),
                    "clean",
                    chosen.as_ref().map(|h| h.2.as_str()),
                    None,
                );
                bump(&p.snap, "cache_hit");
            }
            return None;
        }
    }
    // Preserve the computed SHA-256 across busy-gate and cooldown wait retries (and for `record_checked` if waits exhaust).
    p.snap.content_sha256 = sha256.clone();
    let cooldown_key = (command.clone(), root.clone());
    // The cooldown holds back new edits; a file already asked has its own clock and count.
    let cooling = state.unchecked_until.get(&cooldown_key).copied().filter(|until| p.attempts.asks == 0 && Instant::now() < *until);
    if let Some(until) = cooling {
        let snap = p.snap.clone();
        if !Pending::wait(state, key.clone(), mtime, len, until, p.attempts, p.snap) {
            bump(&snap, "skipped");
            if p.attempts.waits > 0 {
                let why = format!("waited {} times out a cooling workspace", p.attempts.waits);
                record_checked(&snap, &path, snap.content_sha256.as_deref(), "not_checked", None, Some(&why));
            }
        }
        return None;
    }
    Some(Asked { key: key.clone(), attempts: p.attempts, path, mtime, len, root, command, queued: p.queued, snap: p.snap })
}

struct FreedOnDrop {
    seat: String,
    gate: Option<Arc<Gate>>,
    tx: Sender<Msg>,
}

impl Drop for FreedOnDrop {
    fn drop(&mut self) {
        if let Some(gate) = self.gate.take() {
            if let Err(std::sync::mpsc::SendError(Msg::Freed { gate, .. })) =
                self.tx.send(Msg::Freed { seat: std::mem::take(&mut self.seat), gate })
            {
                gate.release();
            }
        }
    }
}

fn run_in_slot(seat: String, gate: Arc<Gate>, tx: Sender<Msg>, f: impl FnOnce()) {
    let _freed = FreedOnDrop { seat, gate: Some(gate), tx };
    fleetd_infra::dutyio::fold("editcheck-run", f);
}

/// What the command said of one file: its exit code and lines.
struct Said {
    code: Option<i32>,
    text: String,
    /// The bytes the checker read, where it names them.
    sha256: Option<String>,
}

type Ran = Result<Said, String>;

/// `sh -c` the command of `files` with `{ask}`, `{file}` and `{files}` expanded, the seat's environment, `timeout_s`
/// bound, its output kept or written to `out`. Runs through `fleetd_infra::child::capped_in_slice` under
/// `fleetd.check_slice` so timeouts kill the whole control group/process group and check I/O bills to check children
/// instead of the resident.
fn run_command(files: &[Asked], out: Option<&Path>) -> Ran {
    let (first, snap) = (&files[0], &files[0].snap);
    let quoted: Vec<String> = files.iter().map(|file| sh_quote(&file.key.path)).collect();
    let mut cmd = first.command.replace("{ask}", &first.attempts.runs.to_string()).replace(FILES, &quoted.join(" ")).replace("{file}", &first.key.path);
    if let Some(out) = out {
        cmd = format!("exec >{}\n{cmd}", sh_quote(&out.to_string_lossy()));
    }
    let dir = first.path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
    let env: Vec<(std::ffi::OsString, std::ffi::OsString)> = snap
        .environ
        .iter()
        .map(|(k, v)| (std::ffi::OsString::from(k), std::ffi::OsString::from(v)))
        .collect();
    let args = [std::ffi::OsString::from("-c"), std::ffi::OsString::from(&cmd)];
    let opts = fleetd_infra::child::CheckSliceOpts {
        slice: &snap.knobs.check_slice,
        label: "editcheck",
        cwd: &dir,
        env: fleetd_infra::child::IsolatedEnv::Exact(&env),
        stdin: None,
        timeout: snap.knobs.timeout,
        cap: EDITCHECK_OUTPUT_CAP,
        policy: snap.knobs.check_slice_policy,
    };
    let ran = fleetd_infra::child::capped_in_slice(std::ffi::OsStr::new("sh"), &args, &opts).map_err(|e| format!("the command did not run: {e:?}"))?;
    Ok(Said { code: ran.code(), text: format!("{}\n{}", ran.out_text(), ran.err_text()), sha256: None })
}

/// Run the check of `files`. Several are each told as soon as the checker ends its word on them, so that none waits
/// for another's; one it has no word on is asked again alone.
fn run_checks(files: Vec<Asked>, tx: &Sender<Msg>) {
    let when = (Instant::now(), SystemTime::now());
    let several = (files.len() > 1).then(|| {
        let out = files[0].snap.sd.join(format!("editcheck-run-{}-{}.out", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&files[0].snap.sd)
            .and_then(|()| std::fs::File::options().read(true).write(true).create(true).truncate(true).open(&out)).map(|word| (out, word))
    });
    let (out, word) = match several {
        Some(Ok(opened)) => opened,
        // No place for its word on each: one after the other.
        _ => {
            for file in files {
                let ran = run_command(std::slice::from_ref(&file), None);
                run_check(file, ran, when, tx);
            }
            return;
        }
    };
    let ended = std::sync::atomic::AtomicBool::new(false);
    let (ran, told) = std::thread::scope(|scope| {
        let told = scope.spawn(|| fleetd_infra::dutyio::fold("editcheck-run", || tell_as_it_comes(&files, word, &ended, when, tx)));
        let ran = run_command(&files, Some(&out));
        ended.store(true, Ordering::SeqCst);
        (ran, told.join())
    });
    let _ = std::fs::remove_file(&out);
    let Ok((told, mut rest)) = told else { return };
    let failed = ran.map(|said| rest.push_str(&said.text)).err();
    for (file, told) in files.into_iter().zip(told) {
        // What the command said after the checker's words, of this file.
        let more: String = rest.lines()
            .filter(|line| parse_anchor_line(line).or_else(|| parse_paren_line(line)).is_some_and(|(named, ..)| names_file(&named, &file.path, &file.root)))
            .flat_map(|line| [line, "\n"]).collect();
        match (told, &failed) {
            (None, Some(why)) => run_check(file, Err(why.clone()), when, tx),
            (None, None) => {
                let Asked { key, attempts, path, mtime, len, root, command, snap, .. } = file;
                let again = Some(Box::new((key, Attempts { alone: true, ..attempts }, snap)));
                let _ = tx.send(Msg::Done { command, path, mtime, len, root, stuck: false, judged: false, rest: None, again });
            }
            (Some(_), _) if more.is_empty() || !file_matches_meta(&file.path, file.mtime, file.len) => {}
            (Some(0), _) => run_check(file, Ok(Said { code: Some(0), text: more, sha256: None }), when, tx),
            (Some(_), _) => append_findings(&file.snap.sd, &parse_output(&more).0, &file.path, file.snap.content_sha256.as_deref(), Some(&file.command), when.1),
        }
    }
}

/// Follow the output of a run about `files` until it `ended`, and tell each file's part as its [`FILE_CHECKED`] line
/// comes. The exit code each was told with, and the lines after the last of them.
fn tell_as_it_comes(files: &[Asked], out: std::fs::File, ended: &std::sync::atomic::AtomicBool, when: (Instant, SystemTime), tx: &Sender<Msg>) -> (Vec<Option<i32>>, String) {
    use std::io::BufRead;
    let mut told = vec![None; files.len()];
    let (mut own, mut line) = (String::new(), Vec::new());
    let mut out = std::io::BufReader::new(out);
    loop {
        let last = ended.load(Ordering::SeqCst);
        while out.read_until(b'\n', &mut line).is_ok_and(|read| read > 0) {
            if line.last() != Some(&b'\n') && !last {
                break;
            }
            let said = String::from_utf8_lossy(&std::mem::take(&mut line)).into_owned();
            let Some(end) = said.strip_prefix(FILE_CHECKED) else {
                if own.len() < EDITCHECK_OUTPUT_CAP {
                    own.push_str(&said);
                }
                continue;
            };
            let text = std::mem::take(&mut own);
            let Some((facts, path)) = end.trim_end().split_once(" path=") else { continue };
            let fact = |name: &str| facts.split_whitespace().find_map(|word| word.strip_prefix(name)?.strip_prefix('='));
            let Some(exit) = fact("exit").and_then(|exit| exit.parse::<i32>().ok()) else { continue };
            if let Some(at) = files.iter().position(|file| file.key.path.escape_debug().to_string() == path).filter(|at| told[*at].is_none()) {
                told[at] = Some(exit);
                tell_part(files[at].clone(), Said { code: Some(exit), text, sha256: fact("sha256").filter(|sha| *sha != "-").map(str::to_string) }, when, tx);
            }
        }
        if last {
            return (told, own);
        }
        std::thread::sleep(FILE_CHECKED_EVERY);
    }
}

/// One file's part of a run about several, unless it is of other bytes than those asked about, or than those there
/// now: then the file is asked again.
fn tell_part(mut file: Asked, said: Said, when: (Instant, SystemTime), tx: &Sender<Msg>) {
    let asked = file.snap.content_sha256.as_ref();
    if file_matches_meta(&file.path, file.mtime, file.len) && said.sha256.as_ref().zip(asked).is_none_or(|(read, asked)| read == asked) {
        return run_check(file, Ok(said), when, tx);
    }
    record_checked(&file.snap, &file.path, asked.map(String::as_str), "held", None, Some(CHANGED_REASON));
    if let Ok((mtime, len)) = std::fs::metadata(&file.path).and_then(|m| Ok((m.modified()?, m.len()))) {
        file.snap.content_sha256 = None;
        let _ = tx.send(Msg::Schedule { key: file.key, mtime, len, snap: Box::new(file.snap) });
    }
}

/// What a run said of one file, parsed for `file:line[:col]` errors, told and kept. Enqueues [`Msg::Done`] before
/// updating counters so any observer waiting on counters sees the cache/cooldown state deterministically ahead of
/// follow-ups.
fn run_check(file: Asked, said: Ran, (began, since): (Instant, SystemTime), tx: &Sender<Msg>) {
    let Asked { key, attempts, path, mtime, len, root, command, mut snap, .. } = file;
    snap.knobs.command = command;
    let (snap, path) = (&snap, path.as_path());
    let next_attempts = Attempts { runs: attempts.runs + 1, ..attempts };
    let send_done = |stuck: bool, judged: bool, rest: bool, again: bool| {
        let _ = tx.send(Msg::Done {
            command: snap.knobs.command.clone(),
            path: path.to_path_buf(),
            mtime,
            len,
            root: root.clone(),
            stuck,
            judged,
            rest: rest.then_some(snap.knobs.rest),
            again: again.then(|| Box::new((key.clone(), next_attempts, snap.clone()))),
        });
    };
    let Said { code, text, .. } = match said {
        Ok(said) => said,
        Err(why) => {
            note_check(snap, "command", false, || why.clone());
            record_checked(snap, path, snap.content_sha256.as_deref(), "not_checked", None, Some(&why));
            send_done(true, false, false, false);
            bump(snap, "unchecked");
            return;
        }
    };
    let (findings, hints) = parse_output(&text);
    let answered = findings.iter().any(|(file, _, _)| names_file(file, path, &root));
    let settled = code == Some(0) || answered;
    // A cancelled run is no run at all: it answers for nothing and settles nothing.
    if code != Some(130) {
        note_check(snap, "command", settled, || match findings.first() {
            Some((file, line, msg)) => format!("{file}:{line}: {msg}"),
            None => {
                let said = text.lines().map(str::trim).find(|l| !l.is_empty());
                format!("exit {:?}: {}", code, said.unwrap_or("no output"))
            }
        });
    }
    if !settled && !findings.is_empty() && code == Some(101) {
        bump(snap, "elsewhere");
    }
    let stop_asking = output_has_gap(&text, &snap.knobs.final_gaps)
        || (attempts.runs >= 1 && output_has_gap(&text, &snap.knobs.once_more_gaps));
    let not_yet = code == Some(2) || text.lines().any(|l| l.trim().starts_with("gap:"));
    let again = !settled && not_yet && !stop_asking;
    let elsewhere = !answered && output_has_gap(&text, &BTreeSet::from([STOPPED_GAP.to_string()]));
    let tell_stopped = |judged: bool| {
        let still_same = file_matches_meta(path, mtime, len);
        let clean = still_same && code == Some(0) && !answered;
        let stopped = (elsewhere && still_same).then(|| {
            let named = text.lines().find_map(|l| l.trim().strip_prefix("blocking_file:")).map(str::trim);
            let blocker = named.filter(|f| !f.is_empty()).and_then(|f| checkout(path).map(|top| top.join(f)));
            Box::new(Stopped { key: key.clone(), mtime, len, at: Instant::now(), root: root.clone(), blocker, woken: BTreeSet::new(), snap: snap.clone() })
        });
        let _ = tx.send(Msg::Answered(Box::new(Answered {
            command: snap.knobs.command.clone(),
            path: path.to_path_buf(),
            root: root.clone(),
            judged,
            clean,
            mends: clean || (elsewhere && still_same),
            stopped,
            by: (key.clone(), snap.clone()),
        })));
    };
    if findings.is_empty() {
        // Exit 2 is the checker's own "not checked"; a timeout or an unparseable failure reads the same to the seat.
        let unchecked = code != Some(0);
        if !unchecked {
            let still_same = file_matches_meta(path, mtime, len);
            let chosen = if still_same {
                let seen = load_hint_seen(&snap.sd);
                let h = pick_hint(&hints, path, &root, &snap.knobs.hint_kinds, &seen);
                if let Some(ref h) = h {
                    append_hint(&snap.sd, &snap.seat, h, snap.content_sha256.as_deref(), line_at(path, h.1).as_deref());
                }
                h
            } else {
                None
            };
            record_checked(
                snap,
                path,
                snap.content_sha256.as_deref(),
                "clean",
                chosen.as_ref().map(|h| h.2.as_str()),
                None,
            );
            if let Some(sha256) = snap.content_sha256.as_ref().filter(|_| still_same) {
                let _ = tx.send(Msg::CacheVerdict {
                    command: snap.knobs.command.clone(),
                    path: path.to_path_buf(),
                    sha256: sha256.clone(),
                    verdict: CachedVerdict { since, findings: Vec::new(), hints: hints.iter().take(NOTE_MAX).cloned().collect() },
                });
            }
        } else {
            let why = not_checked_reason(&text, code);
            record_checked(snap, path, snap.content_sha256.as_deref(), "not_checked", None, Some(&why));
        }
        // Killed silent is a cannot-run too: the wrapper's own death reads as no code, a timeout as 124, and a child
        // the kernel killed — a segfault, an out-of-memory kill — as the shell's 128+signal report, none with a word.
        let stuck = unchecked
            && (matches!(code, Some(126 | 127))
                || (text.trim().is_empty() && code.is_none_or(|c| c == 124 || (129..=192).contains(&c)))
                || output_has_gap(&text, &STUCK_GAPS.map(str::to_string).into()));
        send_done(stuck, !unchecked, unchecked && stop_asking, again);
        tell_stopped(!unchecked);
        bump(snap, "ran");
        if unchecked {
            bump(snap, "unchecked");
        }
        return;
    }
    let still_same = file_matches_meta(path, mtime, len);
    // Errors of a change the agent has since gone on with: nothing told or cached, the same ask runs once more as
    // soon as the file is quiet.
    if still_same && attempts.asks < snap.knobs.ask_again_max && hold(&snap.sd, path, "command", began, findings.iter().map(|f| f.2.as_str())) {
        record_checked(snap, path, snap.content_sha256.as_deref(), "held", None, Some(HELD_REASON));
        let mut soon = snap.clone();
        soon.knobs.ask_again = snap.knobs.quiet;
        let _ = tx.send(Msg::Done {
            command: snap.knobs.command.clone(),
            path: path.to_path_buf(),
            mtime,
            len,
            root,
            stuck: false,
            judged: false,
            rest: None,
            again: Some(Box::new((key, attempts, soon))),
        });
        bump(snap, "ran");
        return;
    }
    let ledger_outcome = if answered {
        "errors"
    } else if code == Some(0) {
        "clean"
    } else {
        "not_checked"
    };
    let why = (ledger_outcome == "not_checked").then(|| not_checked_reason(&text, code));
    record_checked(snap, path, snap.content_sha256.as_deref(), ledger_outcome, None, why.as_deref());
    if still_same {
        append_findings(&snap.sd, &findings, path, snap.content_sha256.as_deref(), Some(snap.knobs.command.as_str()), since);
        if settled {
            if let Some(sha256) = snap.content_sha256.as_ref() {
                let _ = tx.send(Msg::CacheVerdict {
                    command: snap.knobs.command.clone(),
                    path: path.to_path_buf(),
                    sha256: sha256.clone(),
                    verdict: CachedVerdict {
                        since,
                        findings: findings.iter().take(NOTE_MAX * 4).cloned().collect(),
                        hints: Vec::new(),
                    },
                });
            }
        }
    }
    // Findings mean the checker answered, so nothing waits. `again` still re-asks exit 2, and an unsettled run is no
    // verdict for these bytes, so it is not judged and marks nothing checked.
    send_done(false, settled, !settled && stop_asking, again);
    tell_stopped(settled);
    bump(snap, "ran");
    if still_same {
        bump(snap, "reported");
        let _ = fleetd_seats::toolmix::note_check(&snap.global_dir, &snap.mix, &snap.seat, now_epoch());
    }
}

/// The crate and checkout a `.rs` file belongs to: the nearest ancestor holding `.git` (the checkout root) and the
/// nearest Cargo.toml at or below it that declares a `[package]` (its `name` read from that section). None for a
/// file outside a checkout or outside any package. Reads only the manifests on the way up.
fn clippy_target(path: &Path) -> Option<(PathBuf, PathBuf, String)> {
    let mut package: Option<(PathBuf, String)> = None;
    let mut cur = path.parent()?;
    for _ in 0..CLIPPY_ROOT_MAX_DEPTH {
        if package.is_none() {
            let manifest = cur.join("Cargo.toml");
            if let Some(name) = fleetd_infra::fs::read_regular(&manifest).ok().and_then(|raw| String::from_utf8(raw).ok()).as_deref().and_then(package_name) {
                package = Some((manifest, name));
            }
        }
        if cur.join(".git").exists() {
            let (manifest, name) = package?;
            let rel = manifest.strip_prefix(cur).ok()?.to_path_buf();
            return Some((cur.to_path_buf(), rel, name));
        }
        cur = cur.parent()?;
    }
    None
}

/// `name = "…"` inside a manifest's `[package]` section; None for a manifest with no package (a virtual workspace).
fn package_name(manifest: &str) -> Option<String> {
    let mut in_package = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if !in_package {
            continue;
        }
        let Some(rest) = line.strip_prefix("name") else { continue };
        let Some(value) = rest.trim_start().strip_prefix('=') else { continue };
        let name = value.trim().trim_matches(|c| c == '"' || c == '\'');
        if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return Some(name.to_string());
        }
    }
    None
}

/// A quiet `.rs` edit asks for Clippy on its crate. Already judged at this state: nothing. Its checkout's Clippy idle:
/// the run starts now. Running: the file joins the crate's one waiting follow-up run (coalesced), started when the
/// running one ends.
fn clippy_request(
    state: &mut WorkerState,
    snap: &Snap,
    path: &Path,
    mtime: SystemTime,
    len: u64,
    get_sha: &mut impl FnMut() -> Option<String>,
) {
    let Some(knobs) = snap.knobs.clippy.as_ref() else { return };
    if path.extension().and_then(|e| e.to_str()) != Some("rs") {
        return;
    }
    if state.clippy_checked.get(path) == Some(&(mtime, len)) {
        return;
    }
    let sha256 = get_sha();
    if let Some(ref hash) = sha256 {
        let content_key = (clippy_cache_key(knobs), path.to_path_buf(), hash.clone());
        if state.clippy_content_checked.get(&content_key).is_some() {
            if state.clippy_checked.len() >= CHECKED_CACHE_CAP {
                state.clippy_checked.clear();
            }
            state.clippy_checked.insert(path.to_path_buf(), (mtime, len));
            bump(snap, "clippy_cache_hit");
            return;
        }
    }
    let Some((root, manifest, krate)) = clippy_target(path) else { return };
    if state.clippy.len() >= CLIPPY_SLOTS_CAP && !state.clippy.contains_key(&root) {
        state.clippy.retain(|_, s| s.running || !s.queued.is_empty());
    }
    let slot = state.clippy.entry(root.clone()).or_default();
    let key = root.join(&manifest);
    if !slot.queued.contains_key(&key) && slot.queued.len() >= CLIPPY_QUEUE_CAP {
        bump(snap, "clippy_skipped");
        return;
    }
    let job = slot.queued.entry(key).or_insert_with(|| ClippyJob {
        root: root.clone(),
        manifest,
        krate,
        files: BTreeMap::new(),
        snap: snap.clone(),
    });
    job.snap = snap.clone();
    job.files.insert(path.to_path_buf(), (mtime, len, snap.sd.clone(), sha256));
    if !slot.running {
        clippy_start_next(state, &root);
    }
}

/// Start the checkout's next waiting Clippy run, if it is idle and one waits; drop the slot once idle and empty.
fn clippy_start_next(state: &mut WorkerState, root: &Path) {
    loop {
        let mut job = {
            let Some(slot) = state.clippy.get_mut(root) else { return };
            if slot.running {
                return;
            }
            let Some((_, job)) = slot.queued.pop_first() else {
                state.clippy.remove(root);
                return;
            };
            job
        };
        if let Some(knobs) = job.snap.knobs.clippy.as_ref() {
            let ckey = clippy_cache_key(knobs);
            let mut hit_count = 0usize;
            job.files.retain(|path, (mtime, len, _, sha256)| {
                if state.clippy_checked.get(path) == Some(&(*mtime, *len)) {
                    return false;
                }
                if let Some(hash) = sha256 {
                    let content_key = (ckey.clone(), path.clone(), hash.clone());
                    if state.clippy_content_checked.get(&content_key).is_some() {
                        if state.clippy_checked.len() >= CHECKED_CACHE_CAP {
                            state.clippy_checked.clear();
                        }
                        state.clippy_checked.insert(path.clone(), (*mtime, *len));
                        hit_count += 1;
                        return false;
                    }
                }
                true
            });
            for _ in 0..hit_count {
                bump(&job.snap, "clippy_cache_hit");
            }
            if job.files.is_empty() {
                continue;
            }
        }
        let Some(slot) = state.clippy.get_mut(root) else { return };
        slot.running = true;
        let tx = state.tx.clone();
        let root2 = root.to_path_buf();
        let clippy_key = job.snap.knobs.clippy.as_ref().map(clippy_cache_key).unwrap_or_default();
        let manifest = job.root.join(&job.manifest);
        let judged: Vec<Arc<ClippyAnswer>> = state
            .clippy_answers
            .iter()
            .rev()
            .filter(|a| a.manifest == manifest && a.clippy_key == clippy_key)
            .take(CLIPPY_ANSWERS_TOLD)
            .cloned()
            .collect();
        let spawned = std::thread::Builder::new().name("editcheck-clippy".into()).spawn(move || {
            fleetd_infra::dutyio::fold("editcheck-clippy", || {
            let files: Vec<(PathBuf, SystemTime, u64)> = job.files.iter().map(|(p, (m, l, _, _))| (p.clone(), *m, *l)).collect();
            let mut clean_hashes = Vec::new();
            let mut held = Vec::new();
            let end = run_clippy(&job, &clippy_key, manifest, &judged, &mut clean_hashes, &mut held);
            let snap = Box::new(job.snap.clone());
            job.files.retain(|path, _| held.contains(path));
            let held = (!held.is_empty()).then(|| Box::new(job));
            let _ = tx.send(Msg::ClippyDone { root: root2, held, clippy_key, files, clean_hashes, end, snap });
            });
        });
        if spawned.is_err() {
            if let Some(slot) = state.clippy.get_mut(root) {
                slot.running = false;
            }
        }
        return;
    }
}

/// One value for the Clippy command's template, single-quoted for `sh`.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// `edit_check.clippy_timeout_s`'s margin for the shipped `timeout -k 20 {cancel_after}` wrapper: the fab call ends
/// this many seconds before the hook's own bound kills the whole process group, so `--cancel-on-exit` cancels the job
/// and none waits for nobody. The floor keeps the wrapper off `timeout 0`, which would disable the bound.
const CLIPPY_CANCEL_MARGIN_S: u64 = 30;
const CLIPPY_CANCEL_FLOOR_S: u64 = 1;

/// The Clippy run: `edit_check.clippy_command` with `{root}` `{manifest}` `{crate}` `{timeout}` `{cancel_after}`
/// `{judged}` `{args}` expanded (each value shell-quoted), `sh -c` in the checkout root under the asker's environment, bound by
/// `edit_check.clippy_timeout_s`. Its error diagnostics (denied lints and compiler errors) in the job's edited files
/// become findings in each file's session. `{cancel_after}` is the bound minus 30 s (floor 1): the shipped command wraps its
/// `fab test` in `timeout -k 20 {cancel_after}` so the client cancels the job before the bound kills the whole
/// process group. `Unchecked` is an exit other than 0 and 101 (Cargo's own verdicts), or
/// a 101 with no parsed diagnostic at all. A tree the command names and `judged` holds is answered by the run that judged it.
fn run_clippy(
    job: &ClippyJob,
    clippy_key: &str,
    manifest: PathBuf,
    judged: &[Arc<ClippyAnswer>],
    clean_hashes: &mut Vec<(PathBuf, String)>,
    held: &mut Vec<PathBuf>,
) -> ClippyEnd {
    let Some(knobs) = job.snap.knobs.clippy.as_ref() else { return ClippyEnd::Unchecked };
    let args = knobs.args.iter().map(|a| sh_quote(a)).collect::<Vec<_>>().join(" ");
    let bound_s = knobs.timeout.as_secs().max(1);
    let cancel_after_s = bound_s.saturating_sub(CLIPPY_CANCEL_MARGIN_S).max(CLIPPY_CANCEL_FLOOR_S);
    let cmd = knobs
        .command
        .replace("{root}", &sh_quote(&job.root.to_string_lossy()))
        .replace("{manifest}", &sh_quote(&job.manifest.to_string_lossy()))
        .replace("{crate}", &sh_quote(&job.krate))
        .replace("{timeout}", &bound_s.to_string())
        .replace("{cancel_after}", &cancel_after_s.to_string())
        .replace("{judged}", &sh_quote(&judged.iter().map(|a| a.tree.as_str()).collect::<Vec<_>>().join(" ")))
        .replace("{args}", &args);
    let env: Vec<(std::ffi::OsString, std::ffi::OsString)> = job
        .snap
        .environ
        .iter()
        .map(|(k, v)| (std::ffi::OsString::from(k), std::ffi::OsString::from(v)))
        .collect();
    let args = [std::ffi::OsString::from("-c"), std::ffi::OsString::from(&cmd)];
    let opts = fleetd_infra::child::CheckSliceOpts {
        slice: &job.snap.knobs.check_slice,
        label: "editcheck-clippy",
        cwd: &job.root,
        env: fleetd_infra::child::IsolatedEnv::Exact(&env),
        stdin: None,
        timeout: knobs.timeout,
        cap: EDITCHECK_OUTPUT_CAP,
        policy: job.snap.knobs.check_slice_policy,
    };
    let (began, since) = (Instant::now(), SystemTime::now());
    let ran = match fleetd_infra::child::capped_in_slice(std::ffi::OsStr::new("sh"), &args, &opts) {
        Ok(ran) => ran,
        Err(e) => {
            note_check(&job.snap, "clippy", false, || format!("the command did not run: {e:?}"));
            bump(&job.snap, "clippy_unchecked");
            return ClippyEnd::Unchecked;
        }
    };
    let mut text = ran.out_text();
    text.push('\n');
    text.push_str(&ran.err_text());
    let tree = text
        .lines()
        .find_map(|l| l.strip_prefix(CLIPPY_TREE_LINE))
        .map(str::trim)
        .filter(|t| t.len() >= 40 && t.bytes().all(|b| b.is_ascii_hexdigit()));
    let again = tree.and_then(|t| judged.iter().find(|a| a.tree == t));
    let (diags, ok) = match again {
        Some(a) => (a.diags.clone(), a.ok),
        None => (parse_clippy(&text), ran.ok()),
    };
    // Did this run settle anything for the crate: clean, or an error inside its folder. A cancelled job (130: a newer
    // push of the same question took its place) is no run at all, and neither is a wordless exit 3: the command says it
    // does not judge this checkout (the setting leaves a project whose own check holds the lints).
    let declined = ran.code() == Some(3) && text.trim().is_empty();
    let crate_dir = manifest.parent().unwrap_or(&job.root);
    let inside = diags.iter().any(|(file, _, _)| in_crate(file, &job.root, crate_dir));
    let settled = ok || inside;
    if settled || (again.is_none() && ran.code() != Some(130) && !declined) {
        note_check(&job.snap, "clippy", settled, || match diags.first() {
            Some((file, line, msg)) => format!("{file}:{line}: {msg}"),
            None => {
                let said = text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('{') && !l.starts_with(CLIPPY_TREE_LINE));
                format!("exit {:?}: {}", ran.code(), said.unwrap_or("no output"))
            }
        });
    }
    if again.is_none() && !settled && !diags.is_empty() && ran.code() == Some(101) {
        bump(&job.snap, "clippy_elsewhere");
    }
    if again.is_none() && diags.is_empty() && ran.code() != Some(0) {
        bump(&job.snap, "clippy_unchecked");
        return ClippyEnd::Unchecked;
    }
    let mut by_file: BTreeMap<(&Path, &Path, Option<&str>), Vec<Finding>> = BTreeMap::new();
    for (path, (mtime, len, sd, sha256)) in &job.files {
        let still_same = file_matches_meta(path, *mtime, *len);
        let mut matched_diag = false;
        for (file, line, msg) in &diags {
            if names_file(file, path, &job.root) {
                matched_diag = true;
                if still_same {
                    by_file
                        .entry((sd.as_path(), path.as_path(), sha256.as_deref()))
                        .or_default()
                        .push((file.clone(), *line, msg.clone()));
                }
            }
        }
        // A failed dependency can emit diagnostics before Cargo even starts this crate.
        // Report any matching diagnostics, but only a successful run proves absence.
        if ok && !matched_diag && still_same {
            if let Some(hash) = sha256.as_ref() {
                clean_hashes.push((path.clone(), hash.clone()));
            }
        }
    }
    by_file.retain(|(sd, edited, sha256), found| {
        if !hold(sd, edited, "clippy", began, found.iter().map(|f| f.2.as_str())) {
            // Clippy caches no findings verdict (only clean hashes), so its rows name no command to forget.
            append_findings(sd, found, edited, *sha256, None, since);
            return true;
        }
        record_checked(&job.snap, edited, *sha256, "held", None, Some(HELD_REASON));
        held.push(edited.to_path_buf());
        false
    });
    if !by_file.is_empty() {
        bump(&job.snap, "clippy_reported");
        let _ = fleetd_seats::toolmix::note_check(&job.snap.global_dir, &job.snap.mix, &job.snap.seat, now_epoch());
    }
    if again.is_some() {
        return ClippyEnd::Again;
    }
    // Cut short after its first diagnostic, by its time limit say: it answers for no other file.
    if !matches!(ran.code(), Some(0 | 101)) {
        bump(&job.snap, "clippy_unchecked");
        return ClippyEnd::Unchecked;
    }
    ClippyEnd::Ran(tree.filter(|_| diags.len() <= CLIPPY_ANSWER_DIAGS_MAX).map(|t| ClippyAnswer {
        clippy_key: clippy_key.to_string(),
        manifest,
        tree: t.to_string(),
        diags,
        ok,
    }))
}

/// Does a compiler's `file` name the edited `path` of the checkout at `root`? Cargo names a file relative to its workspace.
/// A module that a test target's generated list includes is named by its absolute path on the node that compiled it
/// (`/tmp/fab-sccache/src/rust/crates/x/tests/y.rs`), which ends with the path inside the checkout.
fn names_file(file: &str, path: &Path, root: &Path) -> bool {
    let raw = Path::new(file);
    // `go vet`'s ad-hoc package names the file `./name.go`: a leading `.` is no component of the path it names.
    let stripped = raw
        .components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect::<PathBuf>();
    let file = if stripped.as_os_str().is_empty() { raw } else { stripped.as_path() };
    path.ends_with(file) || (file.is_absolute() && path.strip_prefix(root).is_ok_and(|inside| file.ends_with(inside)))
}

/// Is a compiler's `file` inside `crate_dir` of the checkout at `root`? Cargo names it relative to the crate's
/// workspace (some folder from the crate up to the root), or absolutely on the node that compiled it.
fn in_crate(file: &str, root: &Path, crate_dir: &Path) -> bool {
    let file = Path::new(file);
    let is_ours = |p: PathBuf| p.starts_with(crate_dir) && p.is_file();
    if file.is_absolute() {
        let mut parts = file.components();
        while parts.next().is_some() {
            let rest = parts.as_path();
            if rest.is_relative() && !rest.as_os_str().is_empty() && is_ours(root.join(rest)) {
                return true;
            }
        }
        return false;
    }
    crate_dir.ancestors().take_while(|a| a.starts_with(root)).any(|a| is_ours(a.join(file)))
}

/// Error diagnostics out of Cargo's `--message-format=json` lines: each `compiler-message` at error level (both denied
/// lints like `clippy::clone_on_copy` / `unused_variables` and Rust compiler errors like `E0277`, `E0063`, `E0433`, or
/// uncoded syntax/type errors), once for each file a primary span is in (a module loaded twice has one at each place that
/// loads it; the file as Cargo names it, see `names_file`) and at that span's line, as `<code>: <message>` (or
/// `error: <message>` when uncoded). Warnings, notes, help, failure-notes, spanless summaries (`aborting due to …`) and
/// other lines are skipped; duplicates (the library and its test build say it twice) fold.
fn parse_clippy(text: &str) -> Vec<(String, u64, String)> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if v.get("reason").and_then(Value::as_str) != Some("compiler-message") {
            continue;
        }
        let msg = &v["message"];
        let level = msg["level"].as_str().unwrap_or("");
        if level != "error" && !level.starts_with("error:") {
            continue;
        }
        let body = msg["message"].as_str().unwrap_or("").trim();
        if body.is_empty() {
            continue;
        }
        let label = msg["code"]["code"].as_str().map(str::trim).filter(|c| !c.is_empty()).unwrap_or("error");
        let text = format!("{label}: {body}");
        let mut files = BTreeSet::new();
        for span in msg["spans"].as_array().into_iter().flatten().filter(|s| s["is_primary"].as_bool() == Some(true)) {
            let (Some(file), Some(line_no)) = (span["file_name"].as_str(), span["line_start"].as_u64()) else { continue };
            if file.is_empty() || line_no == 0 || !files.insert(file) {
                continue;
            }
            if seen.insert((file.to_string(), line_no, text.clone())) {
                out.push((file.to_string(), line_no, text.clone()));
            }
        }
    }
    out
}

/// `file:line[:col] [severity] [code]: message` out of a checker's output, splitting plain advisory hint lines
/// (`file:line[:col]: hint: KIND: words`, where `KIND` is `twin`, `circle`, or `bug`) apart from real errors, and
/// reading tsc's `file(line,col): message` where the colon scan found nothing — a paren finding is an error,
/// never a hint. Any `file:line: hint: ...` line is never misclassified as an error, even if its kind is unknown
/// or empty.
fn parse_output(text: &str) -> (Vec<Finding>, Vec<Hint>) {
    let mut errors = Vec::new();
    let mut hints = Vec::new();
    // The checker's own fields say why nothing was judged; a `--cores 2:8:` in them is no file and line.
    let is_output = |line: &&str| !["reason:", "gap:"].iter().any(|field| line.trim_start().starts_with(field));
    for line in text.lines().filter(is_output) {
        let Some((file, line_no, msg)) = parse_anchor_line(line) else {
            if let Some((file, line_no, msg)) = parse_paren_line(line) {
                errors.push((file, line_no, msg));
            }
            continue;
        };
        if let Some(after_hint) = msg.strip_prefix("hint:") {
            if let Some((raw_kind, raw_words)) = after_hint.trim_start().split_once(':') {
                let kind = raw_kind.trim();
                let words = raw_words.trim();
                if HINT_KINDS.contains(&kind) && !words.is_empty() {
                    hints.push((file, line_no, kind.to_string(), words.to_string()));
                }
            }
            continue;
        }
        errors.push((file, line_no, msg));
    }
    (errors, hints)
}

/// `file(line,col): message` — tsc's diagnostic (`bad.ts(2,5): error TS2322: …`), tried only where the
/// `file:line[:col]` scan found nothing so a colon-bearing line keeps its old reading.
fn parse_paren_line(line: &str) -> Option<(String, u64, String)> {
    for (i, _) in line.match_indices('(') {
        let inner = &line[i + 1..];
        let Some(close) = inner.find(')') else { continue };
        let Some((l, c)) = inner[..close].split_once(',') else { continue };
        let (Ok(line_no), Ok(_col)) = (l.trim().parse::<u64>(), c.trim().parse::<u64>()) else { continue };
        if line_no == 0 {
            continue;
        }
        let Some(msg) = inner[close + 1..].strip_prefix(':') else { continue };
        let msg = msg.trim();
        let file = line[..i].trim();
        if msg.is_empty() || file.is_empty() {
            continue;
        }
        return Some((file.to_string(), line_no, msg.to_string()));
    }
    None
}

fn parse_anchor_line(line: &str) -> Option<(String, u64, String)> {
    let bytes = line.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b != b':' {
            continue;
        }
        let rest = &line[i + 1..];
        let digits = rest.bytes().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 {
            continue;
        }
        let tail = &rest[digits..];
        if !(tail.starts_with(':') || tail.starts_with(' ') || tail.is_empty()) {
            continue;
        }
        let line_no: u64 = rest[..digits].parse().ok()?;
        let mut msg = tail;
        if let Some(r) = msg.strip_prefix(':') {
            let cols = r.bytes().take_while(|c| c.is_ascii_digit()).count();
            let after = &r[cols..];
            msg = if cols > 0 && (after.starts_with(':') || after.starts_with(' ') || after.is_empty()) {
                after
            } else {
                r
            };
        }
        let msg = msg.trim_start_matches([':', ' ']).trim().to_string();
        let file = line[..i].trim().to_string();
        if file.is_empty() || line_no == 0 {
            continue;
        }
        return Some((file, line_no, msg));
    }
    None
}

fn is_build_rs(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()) == Some("build.rs")
}

/// Choose at most one allowed, unseen advisory hint targeting `path` (excluding `build.rs` duplicate hints).
fn pick_hint(
    hints: &[Hint],
    path: &Path,
    root: &Path,
    allowed: &BTreeSet<String>,
    seen: &BTreeSet<(String, String, String)>,
) -> Option<Hint> {
    if allowed.is_empty() {
        return None;
    }
    let canon = path.to_string_lossy().into_owned();
    let skip_twin = is_build_rs(path);
    for (h_file, line, kind, words) in hints {
        if !names_file(h_file, path, root) || !allowed.contains(kind.as_str()) {
            continue;
        }
        if skip_twin && kind == "twin" {
            continue;
        }
        if seen.contains(&(canon.clone(), kind.clone(), words.clone())) {
            continue;
        }
        return Some((canon, *line, kind.clone(), words.clone()));
    }
    None
}

/// 1-based line text of `path` (bounded, no-follow; fails open to `None` on symlinks, binary, or out-of-range lines).
fn line_at(path: &Path, line_no: u64) -> Option<String> {
    if line_no == 0 {
        return None;
    }
    let (bytes, cut, _) = fleetd_infra::fs::read_no_follow_meta(path, CONTENT_HASH_MAX_BYTES, false).ok()?;
    if cut {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    text.lines().nth((line_no - 1) as usize).map(str::to_string)
}

#[derive(Default)]
struct HintState {
    seen: Vec<(String, String, String)>,
    turn_pending: Vec<ActiveHint>,
}

struct ActiveHint {
    file: String,
    line: u64,
    seat: String,
    sha256: Option<String>,
    line_text: Option<String>,
    delivered_tool_use_id: Option<String>,
}

fn parse_hint_state(raw: &[u8]) -> HintState {
    let Ok(doc) = serde_json::from_slice::<Value>(raw) else { return HintState::default() };
    let seen = doc
        .get("seen")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let a = v.as_array()?;
            Some((a.first()?.as_str()?.to_string(), a.get(1)?.as_str()?.to_string(), a.get(2)?.as_str()?.to_string()))
        })
        .collect();
    let turn_pending = doc
        .get("turn_pending")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| {
            Some(ActiveHint {
                file: v.get("file")?.as_str()?.to_string(),
                line: v.get("line")?.as_u64()?,
                seat: v.get("seat")?.as_str()?.to_string(),
                sha256: v.get("sha256").and_then(Value::as_str).map(str::to_string),
                line_text: v.get("line_text").and_then(Value::as_str).map(str::to_string),
                delivered_tool_use_id: v.get("tool_use_id").and_then(Value::as_str).map(str::to_string),
            })
        })
        .collect();
    HintState { seen, turn_pending }
}

fn serialize_hint_state(state: &HintState) -> Vec<u8> {
    let seen: Vec<Value> = state
        .seen
        .iter()
        .map(|(f, k, w)| serde_json::json!([f, k, w]))
        .collect();
    let pending: Vec<Value> = state
        .turn_pending
        .iter()
        .map(|h| {
            serde_json::json!({
                "file": h.file,
                "line": h.line,
                "seat": h.seat,
                "sha256": h.sha256,
                "line_text": h.line_text,
                "tool_use_id": h.delivered_tool_use_id,
            })
        })
        .collect();
    let doc = serde_json::json!({"v": 1, "seen": seen, "turn_pending": pending});
    format!("{doc}\n").into_bytes()
}

fn load_hint_seen(sd: &Path) -> BTreeSet<(String, String, String)> {
    let path = sd.join(HINTS_STATE);
    let Ok(raw) = fleetd_infra::fs::read_regular(&path) else { return BTreeSet::new() };
    parse_hint_state(&raw).seen.into_iter().collect()
}

fn rewrite_hint_state(sd: &Path, change: impl FnOnce(&mut HintState) -> bool) {
    let _ = std::fs::create_dir_all(sd);
    let lock = sd.join(HINTS_LOCK);
    let Ok(_held) = fleetd_infra::fs::LockGuard::exclusive_until(&lock, Instant::now() + Duration::from_secs(1), Duration::from_millis(5)) else {
        return;
    };
    let path = sd.join(HINTS_STATE);
    let mut state = fleetd_infra::fs::read_regular(&path)
        .ok()
        .map(|b| parse_hint_state(&b))
        .unwrap_or_default();
    if change(&mut state) {
        let _ = atomic_write_no_sync(&path, &serialize_hint_state(&state), 0o600);
    }
}

fn clear_turn_hints(sd: &Path) {
    let path = sd.join(HINTS_STATE);
    if std::fs::metadata(&path).is_err() {
        return;
    }
    rewrite_hint_state(sd, |state| {
        if state.turn_pending.is_empty() {
            return false;
        }
        state.turn_pending.clear();
        true
    });
}

fn note_hint_changed(
    global_dir: &Path,
    sd: &Path,
    seat: &str,
    path: &str,
    mtime: SystemTime,
    len: u64,
    tool_use_id: Option<&str>,
) {
    if std::fs::metadata(sd.join(HINTS_STATE)).is_err() {
        return;
    }
    let mut bumped: Vec<String> = Vec::new();
    let mut current_sha: Option<Option<String>> = None;
    rewrite_hint_state(sd, |state| {
        if state.turn_pending.is_empty() {
            return false;
        }
        let before = state.turn_pending.len();
        state.turn_pending.retain(|entry| {
            if entry.file != path {
                return true;
            }
            if let (Some(deliv), Some(cur)) = (entry.delivered_tool_use_id.as_deref(), tool_use_id) {
                if deliv == cur {
                    return true;
                }
            }
            let sha = current_sha
                .get_or_insert_with(|| file_sha256_for_meta(Path::new(path), mtime, len))
                .as_deref();
            if let (Some(old), Some(cur)) = (entry.sha256.as_deref(), sha) {
                if old == cur {
                    return true;
                }
            }
            if let Some(ref old_line) = entry.line_text {
                if line_at(Path::new(path), entry.line).as_deref() == Some(old_line.as_str()) {
                    return true;
                }
            }
            bumped.push(if entry.seat.is_empty() { seat.to_string() } else { entry.seat.clone() });
            false
        });
        state.turn_pending.len() != before
    });
    for who in bumped {
        bump_seat(global_dir, &who, "hints_changed");
    }
}

fn append_hint(sd: &Path, seat: &str, hint: &Hint, sha256: Option<&str>, line_text: Option<&str>) {
    let _ = std::fs::create_dir_all(sd);
    let path = sd.join(HINTS);
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > FINDINGS_MAX {
            if let Ok(raw) = fleetd_infra::fs::read_regular(&path) {
                let keep_from = raw.len() / 2;
                let start = raw[keep_from..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map(|i| keep_from + i + 1)
                    .unwrap_or(raw.len());
                let _ = atomic_write_no_sync(&path, &raw[start..], 0o600);
                let _ = std::fs::remove_file(sd.join(HINTS_DELIVERED));
            }
        }
    }
    let at = now_epoch();
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let row = serde_json::json!({
        "id": id,
        "at": at,
        "file": hint.0,
        "line": hint.1,
        "kind": hint.2,
        "words": hint.3,
        "seat": seat,
        "sha256": sha256,
        "line_text": line_text,
    });
    if let Some(mut f) = append_to(&path, &mut std::fs::OpenOptions::new()) {
        use std::io::Write;
        let _ = f.write_all(format!("{row}\n").as_bytes());
    }
}

fn checked_day_str(day: i64) -> String {
    let (y, m, d) = fleetd_infra::time::civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}

fn parse_checked_day_name(name: &str) -> Option<i64> {
    let stem = name.strip_suffix(".jsonl")?;
    let (y, m, d) = fleetd_infra::time::parse_date(stem)?;
    Some(fleetd_infra::time::days_from_civil(y, m, d))
}

fn prune_checked_dir(dir: &Path, today: i64, keep_days: i64) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if !entry.file_type().ok().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Some(file_day) = entry.file_name().to_str().and_then(parse_checked_day_name) else {
            continue;
        };
        if today - file_day > keep_days {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn note_checked_cap_once(global_dir: &Path, day_str: &str, day_max_bytes: u64) {
    let state_dir = global_dir.join(".state");
    let marker = state_dir.join(CHECKED_LEDGER_CAPPED);
    if fleetd_infra::fs::read_regular(&marker)
        .ok()
        .is_some_and(|b| std::str::from_utf8(&b).ok().map(str::trim) == Some(day_str))
    {
        return;
    }
    let lock = state_dir.join(CHECKED_LEDGER_LOCK);
    let Ok(_held) = fleetd_infra::fs::LockGuard::exclusive_until(&lock, Instant::now() + Duration::from_secs(1), Duration::from_millis(5)) else {
        return;
    };
    if fleetd_infra::fs::read_regular(&marker)
        .ok()
        .is_some_and(|b| std::str::from_utf8(&b).ok().map(str::trim) == Some(day_str))
    {
        return;
    }
    let _ = atomic_write_no_sync(&marker, format!("{day_str}\n").as_bytes(), 0o644);
    rewrite_counters_dir(global_dir, |doc| {
        doc["checked_cap_day"] = Value::from(day_str);
    });
    crate::settle::saiddone::swallow(
        global_dir,
        "editcheck.checked_ledger",
        "day_cap",
        &format!("{CHECKED_LEDGER_DIR}/{day_str}.jsonl reached {day_max_bytes} B cap; stopped appending for today"),
    );
}

/// Whether the checker's output carries a `gap: <name>` line naming one of `gaps`.
fn output_has_gap(text: &str, gaps: &BTreeSet<String>) -> bool {
    if gaps.is_empty() {
        return false;
    }
    text.lines().filter_map(|l| l.trim().strip_prefix("gap:")).any(|rest| {
        rest.split_whitespace()
            .next()
            .map(|w| w.trim_end_matches([';', ',']).to_ascii_lowercase())
            .is_some_and(|w| gaps.contains(&w))
    })
}

/// Why a run judged nothing, in the checker's own words: its `reason:` and `gap:` lines where it prints them, else
/// the first line that is no advisory hint, with the exit code; a run cut off by a signal or the clock says so.
fn not_checked_reason(text: &str, code: Option<i32>) -> String {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let named: Vec<&str> = lines.clone().filter(|l| ["gap:", "reason:", "not checked:", "NOT JUDGED:"].iter().any(|p| l.starts_with(p))).collect();
    let said = if named.is_empty() {
        lines.find(|l| !l.contains(": hint: ")).unwrap_or("no output").to_string()
    } else {
        // The gap is the short name of the answer, so it leads and survives the cut.
        let (gap, rest): (Vec<&str>, Vec<&str>) = named.into_iter().partition(|l| l.starts_with("gap:"));
        [gap, rest].concat().join("; ")
    };
    let code = code.map_or_else(|| "killed".to_string(), |c| format!("exit {c}"));
    format!("{code}: {said}").chars().take(REASON_MAX).collect()
}

/// Append one checked-edit row to `.state/editcheck-checked/YYYY-MM-DD.jsonl` (append-only, no rewrites).
/// First write of a day prunes strictly `YYYY-MM-DD.jsonl` regular files older than 14 days in that folder;
/// reaching the 16 MiB per-day cap stops appending for today and records once.
fn record_checked(
    snap: &Snap,
    path: &Path,
    sha256: Option<&str>,
    outcome: &str,
    hint_kind: Option<&str>,
    reason: Option<&str>,
) {
    record_checked_at(
        &snap.global_dir,
        &snap.seat,
        path,
        sha256,
        outcome,
        hint_kind.or(snap.suite_hinted.then_some("suite")),
        reason,
        Some((snap.known, snap.swept)),
        now_epoch().max(0.0) as u64,
        CHECKED_LEDGER_KEEP_DAYS,
        CHECKED_LEDGER_DAY_MAX_BYTES,
    );
}

#[allow(clippy::too_many_arguments)]
fn record_checked_at(
    global_dir: &Path,
    seat: &str,
    path: &Path,
    sha256: Option<&str>,
    outcome: &str,
    hint_kind: Option<&str>,
    reason: Option<&str>,
    asked: Option<(f64, bool)>,
    now: u64,
    keep_days: i64,
    day_max_bytes: u64,
) {
    let state_dir = global_dir.join(".state");
    let dir = state_dir.join(CHECKED_LEDGER_DIR);
    let _ = std::fs::create_dir_all(&dir);
    let today = (now as i64).div_euclid(86_400);
    let day_str = checked_day_str(today);
    let ledger = dir.join(format!("{day_str}.jsonl"));
    if std::fs::symlink_metadata(&ledger).is_err() {
        let lock = state_dir.join(CHECKED_LEDGER_LOCK);
        if let Ok(_held) = fleetd_infra::fs::LockGuard::exclusive_until(&lock, Instant::now() + Duration::from_secs(1), Duration::from_millis(5)) {
            if std::fs::symlink_metadata(&ledger).is_err() {
                prune_checked_dir(&dir, today, keep_days);
                let _ = append_to(&ledger, &mut std::fs::OpenOptions::new());
            }
        }
    }
    let len = std::fs::symlink_metadata(&ledger).map(|m| m.len()).unwrap_or(0);
    if len >= day_max_bytes {
        note_checked_cap_once(global_dir, &day_str, day_max_bytes);
        return;
    }
    let mut row = serde_json::json!({
        "at": now,
        "seat": seat,
        "path": path.to_string_lossy(),
        "sha256": sha256,
        "outcome": outcome,
        "hint_kind": hint_kind,
        "reason": reason,
    });
    if let Some((known, swept)) = asked {
        row["known"] = Value::from(known.round() as u64);
        row["swept"] = Value::from(swept);
    }
    let line = format!("{row}\n");
    if len.saturating_add(line.len() as u64) > day_max_bytes {
        note_checked_cap_once(global_dir, &day_str, day_max_bytes);
        return;
    }
    if let Some(mut f) = append_to(&ledger, &mut std::fs::OpenOptions::new()) {
        use std::io::Write;
        let _ = f.write_all(line.as_bytes());
    }
}

fn append_findings(sd: &Path, findings: &[(String, u64, String)], edited: &Path, sha256: Option<&str>, command: Option<&str>, since: SystemTime) {
    // A subagent's dir is made here: the parent's exists already (settlement writes its other files), so this is a
    // no-op on that path.
    let _ = std::fs::create_dir_all(sd);
    let path = sd.join(FINDINGS);
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > FINDINGS_MAX {
            // Keep the tail half on a row boundary: deliveries are cursors, so dropped rows are simply gone.
            if let Ok(raw) = fleetd_infra::fs::read_regular(&path) {
                let keep_from = raw.len() / 2;
                let start = raw[keep_from..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map(|i| keep_from + i + 1)
                    .unwrap_or(raw.len());
                let _ = atomic_write_no_sync(&path, &raw[start..], 0o600);
                // The byte cursor no longer names a place in the rewritten file: drop it so the kept tail is
                // delivered once more rather than never.
                let _ = std::fs::remove_file(sd.join(DELIVERED));
            }
        }
    }
    let at = now_epoch();
    let since = since.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs_f64();
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let edited_str = edited.to_string_lossy();
    let mut body = String::new();
    for (file, line, msg) in findings.iter().take(NOTE_MAX * 4) {
        let mut row = serde_json::json!({"id": id, "at": at, "since": since, "file": file, "line": line, "msg": msg});
        if let Some(hash) = sha256.filter(|h| !h.is_empty() && !edited_str.is_empty()) {
            row["edited"] = Value::from(edited_str.as_ref());
            row["sha256"] = Value::from(hash);
            // The checker that cached this text's verdict: a row delivery drops as stale forgets exactly it.
            if let Some(cmd) = command.filter(|c| !c.is_empty()) {
                row["command"] = Value::from(cmd);
            }
        }
        body.push_str(&row.to_string());
        body.push('\n');
    }
    if let Some(mut f) = append_to(&path, &mut std::fs::OpenOptions::new()) {
        use std::io::Write;
        let _ = f.write_all(body.as_bytes());
    }
}

/// `.state/editcheck.json` per-seat counters under one lock: `ran` every execution, `reported` findings shown,
/// `unchecked` ran without a verdict (exit 2 "not checked", timeout, spawn failure), `skipped` the max_running
/// overflow — silent but counted, as the spec asks. `elsewhere` and `clippy_elsewhere`: a run that exited 101 with
/// every error outside the file it was asked about (the command check) or outside the edited crate's folder (Clippy).
/// `hints_told` and `hints_changed`: advisory hints delivered and same-turn edits to the flagged place, kept apart from `reported`.
fn bump(snap: &Snap, field: &str) {
    bump_seat(&snap.global_dir, &snap.seat, field);
}

fn bump_seat(global_dir: &Path, seat: &str, field: &str) {
    rewrite_counters_dir(global_dir, |doc| {
        if !doc["seats"].is_object() {
            doc["seats"] = serde_json::json!({});
        }
        let Some(seats) = doc["seats"].as_object_mut() else { return };
        let row = seats.entry(seat.to_string()).or_insert_with(|| serde_json::json!({}));
        let n = row.get(field).and_then(Value::as_i64).unwrap_or(0) + 1;
        row[field] = Value::from(n);
    });
}

/// The most unsettled runs one kind's record holds; [`BEAT_MIN_RUNS`] cannot ask for more.
const UNSETTLED_CAP: usize = 200;

/// The estate's record of one check beside the counters (`clippy`, or `command` for `edit_check.command`), read by the unified job beat (`timer:pass:edit-check`, `jobs-silent`): `unsettled`, one `{"at": time, "seat": seat}` per run since this seat last gave a verdict, `first`, what the first of them said, and `settled_at`, the time of that last verdict.
fn note_check(snap: &Snap, kind: &str, settled: bool, said: impl FnOnce() -> String) {
    rewrite_counters(snap, |doc| {
        let now = now_epoch();
        if !doc.is_object() {
            *doc = serde_json::json!({"v": 1, "seats": {}});
        }
        if !doc[kind].is_object() {
            doc[kind] = serde_json::json!({});
        }
        let Some(row) = doc[kind].as_object_mut() else { return };
        if settled {
            // Clear this seat's blind runs and any legacy unattributed float timestamps (which belonged to no seat).
            let kept: Vec<Value> = row.get("unsettled").and_then(Value::as_array).map_or_else(Vec::new, |at| {
                at.iter().filter(|run| {
                    run.get("seat").and_then(Value::as_str).is_some_and(|s| s != snap.seat.as_str())
                }).cloned().collect()
            });
            row.insert("unsettled".to_string(), Value::from(kept));
            if let Some(firsts) = row.get_mut("first_by_seat").and_then(Value::as_object_mut) {
                firsts.remove(&snap.seat);
            }
            row.insert("settled_at".to_string(), Value::from(now));
            return;
        }
        let mut at = row.get("unsettled").and_then(Value::as_array).cloned().unwrap_or_default();
        let seat_has_run = at.iter().any(|run| run.get("seat").and_then(Value::as_str) == Some(snap.seat.as_str()));
        if !seat_has_run {
            let msg: String = said().chars().take(300).collect();
            if at.is_empty() {
                row.insert("first".to_string(), Value::from(msg.clone()));
            }
            let firsts = row.entry("first_by_seat").or_insert_with(|| serde_json::json!({}));
            if !firsts.is_object() {
                *firsts = serde_json::json!({});
            }
            if let Some(m) = firsts.as_object_mut() {
                m.insert(snap.seat.clone(), Value::from(msg));
            }
        }
        at.push(serde_json::json!({"at": now, "seat": snap.seat}));
        at.drain(..at.len().saturating_sub(UNSETTLED_CAP));
        row.insert("unsettled".to_string(), Value::from(at));
    });
}

fn rewrite_counters(snap: &Snap, change: impl FnOnce(&mut Value)) {
    rewrite_counters_dir(&snap.global_dir, change);
}

pub const BEAT_JOB: &str = "timer:pass:edit-check";
/// Default rolling window over which an edit check must give a verdict per seat (1 h).
pub const BEAT_WINDOW_S: f64 = 3_600.0;
/// Unsettled runs for one seat inside [`BEAT_WINDOW_S`] before `timer:pass:edit-check` reads RED.
pub const BEAT_MIN_RUNS: usize = 20;
/// Re-evaluation cadence for the rolling window when no new editcheck writes arrive (5 min).
pub const BEAT_EVERY_S: u64 = 300;

pub fn case_window(counters: &Path, window_s: f64, min_runs: usize, now_s: f64) -> Result<fleetd_bones::clock::CaseWindow, String> {
    use std::io::ErrorKind;

    let bytes = match fleetd_infra::fs::read_regular(counters) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(fleetd_bones::clock::CaseWindow::default()),
        Err(e) => return Err(format!("not read: {}: {e}", counters.display())),
    };
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("not read: {}: {e}", counters.display()))?;
    let mut seen = 0u64;
    let mut acted = 0u64;
    if let Some(seats) = doc.get("seats").and_then(Value::as_object) {
        for row in seats.values() {
            let ran = row.get("ran").and_then(Value::as_u64).unwrap_or(0);
            let elsewhere = row.get("elsewhere").and_then(Value::as_u64).unwrap_or(0);
            let clippy_ran = row.get("clippy_ran").and_then(Value::as_u64).unwrap_or(0);
            let clippy_elsewhere = row.get("clippy_elsewhere").and_then(Value::as_u64).unwrap_or(0);
            seen = seen.saturating_add(ran).saturating_add(clippy_ran);
            acted = acted
                .saturating_add(ran.saturating_sub(elsewhere))
                .saturating_add(clippy_ran.saturating_sub(clippy_elsewhere));
        }
    }
    let last_act = ["clippy", "command"]
        .into_iter()
        .filter_map(|k| doc[k].get("settled_at").and_then(Value::as_f64).filter(|t| t.is_finite() && *t > 0.0))
        .fold(None::<f64>, |acc, t| Some(acc.map_or(t, |a| a.max(t))))
        .map(fleetd_infra::time::safe_system_time);
    let since = now_s - window_s;
    let hours = window_s / 3600.0;
    let mut unacted = 0u64;
    let mut details = Vec::new();
    for (kind, said) in [("clippy", "edit_check.clippy"), ("command", "edit_check.command")] {
        let row = &doc[kind];
        let runs: BTreeMap<&str, usize> = row["unsettled"].as_array().map_or_default(|at| {
            at.iter()
                .filter_map(|run| {
                    let t = run.get("at").or(Some(run)).and_then(Value::as_f64)?;
                    (t >= since).then(|| run["seat"].as_str().unwrap_or("unnamed seat"))
                })
                .fold(BTreeMap::new(), |mut by: BTreeMap<&str, usize>, seat| {
                    *by.entry(seat).or_default() += 1;
                    by
                })
        });
        let (blind_seat, count) = runs.into_iter().max_by_key(|(_, n)| *n).unwrap_or(("", 0));
        if count >= min_runs {
            let first = row
                .get("first_by_seat")
                .and_then(|m| m.get(blind_seat))
                .and_then(Value::as_str)
                .or_else(|| row.get("first").and_then(Value::as_str))
                .unwrap_or("not recorded");
            unacted = unacted.max(count as u64);
            details.push(format!(
                "edit-check {said} is blind: {count} runs in {hours} h for {blind_seat} and none gave a verdict. First: {first}"
            ));
        }
    }
    Ok(fleetd_bones::clock::CaseWindow {
        seen: seen.max(unacted),
        acted,
        unacted,
        last_act,
        detail: (!details.is_empty()).then(|| details.join("; ")),
    })
}

/// Resident beat pass for [`BEAT_JOB`], reporting `.state/editcheck.json` into `Ctx::cases_window`.
pub struct BeatPass {
    counters: PathBuf,
    window_s: f64,
    min_runs: usize,
    every: Duration,
    last_sig: Option<(u64, u64, u64)>,
}

impl BeatPass {
    pub fn new(global: &Path) -> Self {
        Self {
            counters: global.join(".state").join(COUNTERS),
            window_s: BEAT_WINDOW_S,
            min_runs: BEAT_MIN_RUNS,
            every: Duration::from_secs(BEAT_EVERY_S),
            last_sig: None,
        }
    }

    pub fn with_window(mut self, window_s: f64, min_runs: usize) -> Self {
        self.window_s = window_s.max(1.0);
        self.min_runs = min_runs.max(1);
        self
    }
}

impl fleetd_bones::clock::Body for BeatPass {
    fn run(&mut self, ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
        ctx.wake_in(self.every);
        let now_s = ctx
            .now
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        match case_window(&self.counters, self.window_s, self.min_runs, now_s) {
            Ok(w) => {
                let sig = (w.seen, w.acted, w.unacted);
                let changed = self.last_sig.replace(sig).is_some_and(|prev| prev != sig);
                ctx.cases_window(w);
                if changed {
                    fleetd_bones::clock::Outcome::Changed
                } else {
                    fleetd_bones::clock::Outcome::Unchanged
                }
            }
            Err(why) => fleetd_bones::clock::Outcome::Failed(why),
        }
    }
}

/// Mount [`BEAT_JOB`] on the bones clock watching `<global>/.state/editcheck.json`.
pub fn mount_beat(bones: &fleetd_bones::Bones, global: &Path) -> Result<(), String> {
    bones.mount(
        BEAT_JOB,
        fleetd_bones::clock::Mount {
            inputs: vec![fleetd_bones::clock::Input::File(global.join(".state").join(COUNTERS))],
            due_in: Some(Duration::from_secs(BEAT_EVERY_S)),
            at_start: true,
            doc: "watches .state/editcheck.json for per-seat unsettled edit_check.clippy and edit_check.command runs".into(),
            body: Box::new(BeatPass::new(global).with_window(BEAT_WINDOW_S, BEAT_MIN_RUNS)),
        },
    )
}

fn rewrite_counters_dir(global_dir: &Path, change: impl FnOnce(&mut Value)) {
    let dir = global_dir.join(".state");
    let _ = std::fs::create_dir_all(&dir);
    let lock = dir.join(LOCK);
    let Ok(_held) = fleetd_infra::fs::LockGuard::exclusive_until(&lock, Instant::now() + Duration::from_secs(1), Duration::from_millis(5)) else {
        return;
    };
    let path = dir.join(COUNTERS);
    let mut doc: Value = fleetd_infra::fs::read_regular(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| serde_json::json!({"v": 1, "seats": {}}));
    change(&mut doc);
    let _ = atomic_write_no_sync(&path, format!("{doc}\n").as_bytes(), 0o644);
}

use fleetd_infra::time::now_epoch;

/// The edited file a PostToolUse names: `file_path`, `notebook_path` or `path`, whichever the edit tool carries.
fn edited_path(payload: &Map<String, Value>) -> Option<String> {
    let input = payload.get("tool_input").and_then(Value::as_object)?;
    ["file_path", "notebook_path", "path"]
        .iter()
        .filter_map(|k| input.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .find(|p| !p.is_empty())
        .map(str::to_string)
}

/// The state-dir key a payload's findings belong to: the session alone for the seat's own turns (byte-identical
/// to `session_dir(sid)`), and `sid/agents/<agent>` for a subagent, whose findings are its own to hear.
fn owner_key(sid: &str, agent: &str) -> String {
    if agent.is_empty() {
        sid.to_string()
    } else {
        format!("{sid}/agents/{agent}")
    }
}

/// The session a scheduled check answers to, resolved once per event: the state key findings land under
/// ([`owner_key`], a subagent's its own), the seat counters bump for, and the snapshot every scheduled file of
/// the event shares — the caller's environment included, which the check runs under.
fn session_snap(
    global_dir: &Path,
    front_root: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    payload: &Map<String, Value>,
    knobs: &Knobs,
) -> Option<(String, Snap)> {
    let sid = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let seat = crate::facts::seat::chat_name(environ, global_dir, front_root).unwrap_or_else(|| sid.to_string());
    let mix = fleetd_seats::toolmix::Knobs::new(
        settings.get(fleetd_seats::toolmix::DIR_KEY).and_then(Value::as_str),
        settings.get(fleetd_seats::toolmix::WINDOW_KEY).and_then(Value::as_f64),
        settings.get(fleetd_seats::toolmix::BUCKET_KEY).and_then(Value::as_f64),
    );
    // A subagent's payload names its agent_id: its findings live in that agent's own dir, keyed apart from the
    // parent's pending set, so neither ever delivers the other's.
    let agent = payload.get("agent_id").and_then(Value::as_str).filter(|a| !a.is_empty()).unwrap_or("");
    let session = owner_key(sid, agent);
    let sd = session_dir(global_dir, &session);
    Some((
        session,
        Snap {
            global_dir: global_dir.to_path_buf(),
            sd,
            seat,
            environ: Arc::new(environ.clone()),
            knobs: knobs.clone(),
            mix,
            content_sha256: None,
            swept: false,
            known: now_epoch(),
            suite_hinted: false,
        },
    ))
}

/// Words of an error no other file can cause or cure: it does not parse, or a name of its own is not used.
const STANDS_ALONE: &[&str] = &[
    "syntax", "expected one of", "expected `", "unclosed", "unterminated", "was never closed", "unexpected ", "' expected",
    "unused", "never used", "not used",
];

fn needs_another_file(msg: &str) -> bool {
    let msg = msg.to_ascii_lowercase();
    !STANDS_ALONE.iter().any(|word| msg.contains(word))
}

/// The nearest ancestor holding `.git`.
fn checkout(path: &Path) -> Option<&Path> {
    path.ancestors().skip(1).take(CLIPPY_ROOT_MAX_DEPTH).find(|dir| dir.join(".git").exists())
}

fn note_edit(sd: &Path, path: &Path) {
    let mut edited = EDITED.lock().unwrap_or_else(|e| e.into_inner());
    edited.retain(|(s, p, _)| s != sd || p != path);
    if edited.len() >= EDITS_CAP {
        edited.pop_front();
    }
    edited.push_back((sd.to_path_buf(), path.to_path_buf(), Instant::now()));
}

/// Whether `checker`'s errors for `path`, from a run that began at `began`, wait for one more run: its agent edited
/// another file of the checkout since, every error could be another file's doing, and one of the texts was not
/// held before. A text is held once, so an agent that edits without pause still hears its errors.
fn hold<'a>(sd: &Path, path: &Path, checker: &'static str, began: Instant, msgs: impl Iterator<Item = &'a str> + Clone) -> bool {
    if !msgs.clone().all(needs_another_file) {
        return false;
    }
    let Some(root) = checkout(path) else { return false };
    let later = EDITED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|(s, p, at)| s == sd && p != path && *at > began && p.starts_with(root));
    if !later {
        return false;
    }
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    let mut fresh = false;
    for msg in msgs {
        if held.iter().any(|(s, p, c, m)| s == sd && p == path && *c == checker && m == msg) {
            continue;
        }
        if held.len() >= EDITS_CAP {
            held.pop_front();
        }
        held.push_back((sd.to_path_buf(), path.to_path_buf(), checker, msg.to_string()));
        fresh = true;
    }
    fresh
}

/// Schedule one file for the session `session_snap` resolved: the skip roots and the extension filter apply
/// here so an edit-tool observation and a sweep candidate meet the same bar, then the worker's pending set
/// takes it exactly as [`observe`] always has. `tool_use_id` feeds hint-change tracking; a sweep has none.
fn schedule_file(session: &str, snap: &Snap, path: &str, mtime: SystemTime, len: u64, tool_use_id: Option<&str>) {
    if under_skip_roots(path, &snap.knobs.skip_roots) {
        return;
    }
    if !snap.knobs.exts.is_empty() {
        let ext = Path::new(path)
            .extension()
            .map(|e| e.to_string_lossy().trim_start_matches('.').to_lowercase())
            .unwrap_or_default();
        if !snap.knobs.exts.contains(&ext) {
            return;
        }
    }
    note_hint_changed(&snap.global_dir, &snap.sd, &snap.seat, path, mtime, len, tool_use_id);
    let _ = worker().tx.send(Msg::Schedule {
        key: Key { global_dir: snap.global_dir.clone(), session: session.to_string(), path: path.to_string() },
        mtime,
        len,
        snap: Box::new(snap.clone()),
    });
}

fn payload_sd(global_dir: &Path, payload: &Map<String, Value>) -> Option<PathBuf> {
    let sid = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let agent = payload.get("agent_id").and_then(Value::as_str).filter(|a| !a.is_empty()).unwrap_or("");
    Some(session_dir(global_dir, &owner_key(sid, agent)))
}

fn note_turn_start(sd: &Path) {
    let mut turns = TURN_MUTATED.lock().unwrap_or_else(|e| e.into_inner());
    turns.retain(|(s, _)| s != sd);
    if turns.len() >= EDITS_CAP {
        turns.pop_front();
    }
    turns.push_back((sd.to_path_buf(), false));
}

fn note_turn_mutated(sd: &Path) {
    let mut turns = TURN_MUTATED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, mutated)) = turns.iter_mut().find(|(s, _)| s == sd) {
        *mutated = true;
    }
}

fn turn_clean(sd: &Path) -> bool {
    TURN_MUTATED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|(s, mutated)| s == sd && !*mutated)
}

fn take_turn_mutated(sd: &Path) -> Option<bool> {
    let mut turns = TURN_MUTATED.lock().unwrap_or_else(|e| e.into_inner());
    let pos = turns.iter().position(|(s, _)| s == sd)?;
    turns.remove(pos).map(|(_, mutated)| mutated)
}

fn shell_is_readonly(global_dir: &Path, settings: &BTreeMap<String, Value>, payload: &Map<String, Value>) -> bool {
    let Some(raw) = payload
        .get("tool_input")
        .and_then(|v| v.get("command"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    let id = payload.get("tool_use_id").and_then(Value::as_str).unwrap_or_default();
    let cmd = crate::hubcost::recorded_operand(global_dir, id, raw)
        .unwrap_or_else(|| fleetd_chat::delivery::without_own_call(raw).to_owned());
    crate::settle::record::is_readonly_bash(settings, &cmd)
}

/// PreToolUse hook for turn-mutation tracking: if a non-passive, non-edit, non-readonly tool is allowed to start,
/// mark the turn mutated before execution so an interrupted tool (no PostToolUse/PostToolUseFailure) still triggers
/// the turn-end `Stop` sweep. Fast-paths out with no command parsing when the turn is untracked or already mutated.
pub fn note_tool_start(global_dir: &Path, settings: &BTreeMap<String, Value>, payload: &Map<String, Value>) {
    let Some(sd) = payload_sd(global_dir, payload) else { return };
    if !turn_clean(&sd) {
        return;
    }
    let tool = payload.get("tool_name").and_then(Value::as_str).unwrap_or("");
    if PASSIVE_TOOLS.contains(&tool) || crate::hosted::EDIT_TOOLS.contains(&tool) {
        return;
    }
    if (tool == "Bash" || tool == "Monitor") && shell_is_readonly(global_dir, settings, payload) {
        return;
    }
    note_turn_mutated(&sd);
}

/// PostToolUseFailure hook for turn-mutation tracking: a failed non-passive, non-readonly call (e.g. a shell command
/// that wrote a file and exited non-zero, or a partially-applied edit) marks the turn mutated so `Stop` sweeps it.
pub fn note_tool_failure(global_dir: &Path, settings: &BTreeMap<String, Value>, payload: &Map<String, Value>) {
    let Some(sd) = payload_sd(global_dir, payload) else { return };
    if !turn_clean(&sd) {
        return;
    }
    let tool = payload.get("tool_name").and_then(Value::as_str).unwrap_or("");
    if PASSIVE_TOOLS.contains(&tool) {
        return;
    }
    if (tool == "Bash" || tool == "Monitor") && shell_is_readonly(global_dir, settings, payload) {
        return;
    }
    note_turn_mutated(&sd);
}

/// The PostToolUse observation: an edit tool's call records (session, path) into the worker's pending set. Called
/// from the chain's PostToolUse arm on an Allow verdict — the settlement path has no caller environment, and the
/// check must run under the seat's, so the snapshot is taken here where `environ` is in hand.
pub fn observe(global_dir: &Path, front_root: &Path, settings: &BTreeMap<String, Value>, environ: &BTreeMap<String, String>, payload: &Map<String, Value>) {
    let Some(knobs) = knobs(settings) else { return };
    let tool = payload.get("tool_name").and_then(Value::as_str).unwrap_or("");
    if tool == "Bash" || tool == "Monitor" {
        // A provably read-only shell call changed no file: skip the off-clock git sweep and keep the turn clean.
        if shell_is_readonly(global_dir, settings, payload) {
            return;
        }
        if let Some(sd) = payload_sd(global_dir, payload) {
            note_turn_mutated(&sd);
        }
        sweep_edited(global_dir, front_root, settings, environ, payload, &knobs);
        return;
    }
    if PASSIVE_TOOLS.contains(&tool) {
        return;
    }
    if !crate::hosted::EDIT_TOOLS.contains(&tool) {
        if let Some(sd) = payload_sd(global_dir, payload) {
            note_turn_mutated(&sd);
        }
        return;
    }
    let Some(raw) = edited_path(payload) else {
        if let Some(sd) = payload_sd(global_dir, payload) {
            note_turn_mutated(&sd);
        }
        return;
    };
    let path = if Path::new(&raw).is_absolute() {
        PathBuf::from(&raw)
    } else {
        environ
            .get("PWD")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")))
            .join(&raw)
    };
    let path = path.to_string_lossy().into_owned();
    let Ok(meta) = std::fs::metadata(&path) else {
        if let Some(sd) = payload_sd(global_dir, payload) {
            note_turn_mutated(&sd);
        }
        return;
    };
    let Ok(mtime) = meta.modified() else { return };
    let len = meta.len();
    let Some((session, snap)) = session_snap(global_dir, front_root, settings, environ, payload, &knobs) else { return };
    note_edit(&snap.sd, Path::new(&path));
    schedule_file(&session, &snap, &path, mtime, len, payload.get("tool_use_id").and_then(Value::as_str));
}

/// The paths this session has edited with an edit tool, newest first.
fn edited_paths(sd: &Path) -> Vec<PathBuf> {
    EDITED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .rev()
        .filter(|(s, ..)| s == sd)
        .map(|(_, path, _)| path.clone())
        .collect()
}

/// Single-worker bounded queue for off-clock shell sweeps: catches panics per job so one bad job cannot kill
/// host-wide sweeps, and respawns on `Disconnected` (or after a transient spawn failure) instead of caching a
/// dead sender forever.
struct SweepLine<T: Send + 'static> {
    tx: Mutex<Option<std::sync::mpsc::SyncSender<T>>>,
    run: fn(T),
}

impl<T: Send + 'static> SweepLine<T> {
    const fn new(run: fn(T)) -> Self {
        Self { tx: Mutex::new(None), run }
    }

    fn enqueue(&self, item: T) {
        let mut guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        let item = match guard.as_ref() {
            Some(tx) => match tx.try_send(item) {
                Ok(()) | Err(std::sync::mpsc::TrySendError::Full(_)) => return,
                Err(std::sync::mpsc::TrySendError::Disconnected(item)) => {
                    *guard = None;
                    item
                }
            },
            None => item,
        };
        let (tx, rx) = std::sync::mpsc::sync_channel::<T>(SWEEP_LINE);
        let run = self.run;
        if std::thread::Builder::new()
            .name("editcheck-sweep".into())
            .spawn(move || {
                for job in rx {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(job)));
                }
            })
            .is_ok()
        {
            let _ = tx.try_send(item);
            *guard = Some(tx);
        }
    }
}

fn run_sweep_edited((edited, session, snap): (Vec<PathBuf>, String, Snap)) {
    let mut swept = BTreeSet::new();
    for root in edited.iter().filter_map(|path| checkout(path)) {
        if swept.len() >= SWEEP_MAX_ROOTS {
            break;
        }
        sweep_root(&snap.global_dir, root, &session, &snap, snap.knobs.sweep_max, false, true, &mut swept);
    }
}

fn sweep_edited(
    global_dir: &Path,
    front_root: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    payload: &Map<String, Value>,
    knobs: &Knobs,
) {
    if knobs.sweep_max == 0 {
        return;
    }
    let Some((session, mut snap)) = session_snap(global_dir, front_root, settings, environ, payload, knobs) else { return };
    let edited = edited_paths(&snap.sd);
    if edited.is_empty() {
        return;
    }
    snap.swept = true;
    // Off the clock: git takes 0.1 to 0.4 s of a checkout, and the agent waits for this answer. One thread, so one
    // sweep at a time for the whole host. A full line drops this one: the next shell call or the turn's end takes it.
    static LINE: SweepLine<(Vec<PathBuf>, String, Snap)> = SweepLine::new(run_sweep_edited);
    LINE.enqueue((edited, session, snap));
}

/// The workspace roots a boundary event sweeps: the payload's `cwd` and the caller's `PWD`, each anchored to its
/// nearest workspace marker ([`workspace_root`]), deduplicated, bounded. `workspace_root` reads its input as a
/// file path, so the directory itself is named through a probe component.
fn sweep_roots(payload: &Map<String, Value>, environ: &BTreeMap<String, String>) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for cwd in [
        payload.get("cwd").and_then(Value::as_str),
        environ.get("PWD").map(String::as_str),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|s| !s.is_empty())
    {
        let root = workspace_root(&Path::new(cwd).join(".sweep-probe"));
        if !roots.contains(&root) {
            roots.push(root);
            if roots.len() >= SWEEP_MAX_ROOTS {
                break;
            }
        }
    }
    roots
}

/// One bounded `git -C root` read for the sweep (rev-parse, status, diff, log, merge-base): the selection
/// variables are dropped so the call reads the worktree it names, never the caller's repository.
fn sweep_git(root: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = std::process::Command::new("git");
    cmd.args(fleetd_infra::child::QUIET_GIT).arg("-C").arg(root).args(args);
    for name in SWEEP_GIT_ENV {
        cmd.env_remove(name);
    }
    let ran = fleetd_infra::child::capped(&mut cmd, None, SWEEP_GIT_BOUND, SWEEP_GIT_CAP).ok()?;
    (ran.finished() && ran.ok()).then(|| ran.out_text())
}

/// The trunk merge-base a first-sight sweep diffs from, so a lane's already-committed work is met once:
/// `origin/main`, then `origin/HEAD`; None where neither resolves (a local-only repo then diffs nothing until
/// its HEAD first moves).
fn sweep_merge_base(root: &Path, head: &str) -> Option<String> {
    for reference in ["origin/main", "origin/HEAD"] {
        if let Some(out) = sweep_git(root, &["merge-base", "HEAD", reference]) {
            let base = out.trim();
            if !base.is_empty() && base != head {
                return Some(base.to_string());
            }
        }
    }
    None
}

/// Whether a commit subject is mechanical estate churn, never this seat's edits: lands, take-outs and reverts
/// bring or undo whole lanes, so their files were judged on the lane (or need no judgment at all).
fn sweep_mechanical(subject: &str) -> bool {
    let s = subject.trim_start();
    s.starts_with("land lane/") || s.starts_with("take out lane/") || s.starts_with("revert ")
}

/// The other side of each merge, cherry-pick or revert open in this checkout: what it brought differs from HEAD
/// too, so a file is the agent's own only when it differs from these as well.
fn sweep_open_sides(root: &Path) -> Vec<String> {
    let Some(gitdir) = root.to_str().and_then(crate::facts::git::find_git_dir) else { return Vec::new() };
    let mut sides = Vec::new();
    // A revert brings what stood before the commit it undoes.
    for (head, before) in [("MERGE_HEAD", ""), ("CHERRY_PICK_HEAD", ""), ("REVERT_HEAD", "^")] {
        // fail-open-allow: no such file is no such operation; an unread one leaves every difference to be checked
        let Ok(text) = fleetd_infra::fs::read_regular(&Path::new(&gitdir).join(head)) else { continue };
        sides.extend(String::from_utf8_lossy(&text).split_whitespace().map(|sha| format!("{sha}{before}")));
    }
    sides
}

/// The files the lane's own new commits touched since `from`: `git log --first-parent --no-merges` with each
/// commit's subject ahead of its names (`\x1fCOMMIT\x1f` markers), mechanical subjects skipped, the newest
/// `SWEEP_MAX_COMMITS` commits read. First-parent keeps a merge's brought-in trunk changes out, and a commit the
/// trunk already holds is left: a fast-forward or a move to the trunk's tip brings other agents' work.
fn sweep_commit_files(root: &Path, from: &str, head: &str) -> Vec<PathBuf> {
    let range = format!("{from}..{head}");
    let Some(out) = sweep_git(
        root,
        &[
            "log", "--ignore-missing", "--first-parent", "--no-merges", "--pretty=format:%x1fCOMMIT%x1f%s", "--name-only",
            &range, "^origin/main", "^origin/HEAD",
        ],
    ) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for chunk in out.split("\u{1f}COMMIT\u{1f}").skip(1).take(SWEEP_MAX_COMMITS) {
        let mut lines = chunk.lines();
        let Some(subject) = lines.next() else { continue };
        if sweep_mechanical(subject) {
            continue;
        }
        files.extend(lines.filter(|l| !l.trim().is_empty()).map(|p| root.join(p.trim())));
    }
    files
}

/// Parse one NUL-delimited `git status --porcelain=v1 -z` record (`XY PATH`) into `([X, Y], path)`.
fn parse_status_entry(entry: &str) -> Option<([u8; 2], &str)> {
    let bytes = entry.as_bytes();
    if bytes.len() < 4 || bytes[2] != b' ' {
        return None;
    }
    Some(([bytes[0], bytes[1]], &entry[3..]))
}

/// The sweep's `git status` arguments, verbatim: the answer is cached per checkout, so they must never drift.
const SWEEP_STATUS_ARGS: [&str; 6] = [
    "status",
    "--porcelain=v1",
    "-z",
    "--untracked-files=all",
    "--no-renames",
    "--ignore-submodules=dirty",
];

/// One checkout's cached `git status` answer and everything that makes it true: the HEAD commit it was taken
/// at, the stamps of the `.git` files the answer can read (the index — staged state is half the porcelain —
/// the configs `status` honors, `info/exclude`, `info/attributes`), the worktree ctime horizon it was spawned
/// at, and its age for the TTL backstop. Held answers are shared across sessions: a checkout's status is a
/// fact about the checkout, not the seat asking (goal/12 — the sweep was the hub's clearest items×time spawn).
struct SweepStatus {
    head: String,
    stamps: Vec<Option<fleetd_infra::filecache::FileStamp>>,
    changed_after_ns: i128,
    at: f64,
    out: Arc<str>,
}

/// The sweep's status answers by checkout. A hit costs one bounded ctime walk and a handful of stats, never a
/// spawn; a miss pays exactly the spawn it would have run anyway.
static SWEEP_STATUS: Mutex<BTreeMap<PathBuf, SweepStatus>> = Mutex::new(BTreeMap::new());

/// The `.git` files a `git status` answer can depend on, as stat stamps: the index, the configs, and the
/// info-dir exclude/attribute files in both the per-worktree gitdir and the common dir (which one git reads
/// differs by layout, so both are stamped). `None` where a file does not exist — one appearing later still
/// differs. `None` overall where the checkout's git layout cannot be read without spawning git: such a root
/// simply never caches and pays the spawn every sweep, exactly as before.
fn sweep_status_stamps(git_root: &Path) -> Option<Vec<Option<fleetd_infra::filecache::FileStamp>>> {
    let (gitdir, common) = fleetd_infra::revlist_cache::gitdirs_no_spawn(git_root)?;
    let mut paths = vec![
        gitdir.join("index"),
        gitdir.join("config"),
        gitdir.join("config.worktree"),
        gitdir.join("info").join("exclude"),
        gitdir.join("info").join("attributes"),
        common.join("config"),
        common.join("info").join("exclude"),
        common.join("info").join("attributes"),
    ];
    paths.sort();
    paths.dedup();
    Some(paths.iter().map(|p| fleetd_infra::filecache::FileStamp::of_file(p)).collect())
}

/// The worktree half of a cached status's validity: true while no entry at or under `root` carries a ctime
/// newer than `changed_after_ns` — the instant the answer's `git status` was spawned, so anything the scan
/// could not have seen is newer. `.git` internals are the stamps' and HEAD's job and are never walked; a
/// directory or entry that cannot be read proves nothing, so the walk calls the tree busy — the sweep pays
/// the fresh status it would have run anyway, never a guessed-quiet answer. Deletions need no entry of their
/// own: a file gone since the answer fails the same `metadata`/`lately` reads a fresh ` D` line would.
fn sweep_worktree_quiet(root: &Path, changed_after_ns: i128) -> bool {
    let deadline = Instant::now() + SWEEP_PROBE_BOUND;
    let mut stack = vec![root.to_path_buf()];
    let mut seen = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { return false };
        for entry in entries {
            seen += 1;
            if seen > SWEEP_PROBE_MAX_ENTRIES || ((seen & 0x3FF) == 0 && Instant::now() >= deadline) {
                return false;
            }
            let Ok(entry) = entry else { return false };
            if entry.file_name().to_str() == Some(".git") {
                continue;
            }
            // `DirEntry::metadata` does not traverse symlinks: a link's own times are what `git status`
            // reports for it, and a link to a directory is never descended (git does not follow either).
            let Ok(meta) = entry.metadata() else { return false };
            #[cfg(unix)]
            let changed = {
                use std::os::unix::fs::MetadataExt as _;
                i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec())
            };
            #[cfg(not(unix))]
            let changed = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(i128::MIN, |t| i128::try_from(t.as_nanos()).unwrap_or(i128::MAX));
            if changed > changed_after_ns {
                return false;
            }
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    true
}

/// The sweep's one `git status`, from the per-checkout cache while it still answers what a fresh spawn
/// would: HEAD, the `.git` stamps and the TTL hold, and the ctime walk proves no worktree entry moved since
/// the answer was taken. Anything else pays the spawn and refills the cache. `head` is the commit
/// [`sweep_root`] already resolved — the same string the baseline records, so the key costs nothing extra.
fn sweep_status(git_root: &Path, head: &str) -> Option<Arc<str>> {
    let Some(stamps) = sweep_status_stamps(git_root) else {
        return sweep_git(git_root, &SWEEP_STATUS_ARGS).map(Arc::from);
    };
    let now = now_epoch();
    let held = {
        let map = SWEEP_STATUS.lock().unwrap_or_else(|e| e.into_inner());
        map.get(git_root)
            .filter(|entry| entry.head == head && entry.stamps == stamps && now - entry.at < SWEEP_STATUS_TTL_S)
            .map(|entry| (entry.changed_after_ns, Arc::clone(&entry.out)))
    };
    if let Some((changed_after_ns, out)) = held {
        if sweep_worktree_quiet(git_root, changed_after_ns) {
            return Some(out);
        }
    }
    // The horizon is taken before the spawn: a write that lands while git starts still postdates it, so the
    // next sweep's walk sees it and pays the fresh status this answer may have missed.
    let Some(changed_after_ns) = fleetd_infra::time::unix_now_ns() else {
        return sweep_git(git_root, &SWEEP_STATUS_ARGS).map(Arc::from);
    };
    let out = sweep_git(git_root, &SWEEP_STATUS_ARGS)?;
    let arc: Arc<str> = Arc::from(out);
    if arc.len() <= SWEEP_STATUS_MAX_BYTES {
        let mut map = SWEEP_STATUS.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= SWEEP_STATUS_CAP {
            if let Some(oldest) = map.iter().min_by(|a, b| a.1.at.total_cmp(&b.1.at)).map(|(k, _)| k.clone()) {
                map.remove(&oldest);
            }
        }
        map.insert(
            git_root.to_path_buf(),
            SweepStatus { head: head.to_string(), stamps, changed_after_ns, at: now_epoch(), out: Arc::clone(&arc) },
        );
    }
    Some(arc)
}

/// One workspace root's sweep: every file whose bytes changed since the last answer — uncommitted work first
/// (the common blind write: a shell redirection, a script, `cargo fmt`), then the lane's own new commits —
/// scheduled through the same path an edit-tool write takes, newest first, at most `max`. The baseline file
/// records the HEAD this sweep answered, so a moved HEAD diffs exactly the commits since; a first sight diffs
/// from the trunk merge-base so a lane's existing committed work is met once. The baseline is written after the
/// schedules are sent: a lost write re-sweeps (the content cache makes the repeat cheap), a lost schedule would
/// be the blind spot again. `new_only` (a shell call's sweep) takes just what changed since the last one: the rest
/// is queued, running or answered, and naming it again while its run is out would start a second run of it.
#[allow(clippy::too_many_arguments)]
fn sweep_root(global_dir: &Path, root: &Path, session: &str, snap: &Snap, max: usize, force: bool, new_only: bool, swept: &mut BTreeSet<PathBuf>) {
    let Ok(root) = std::fs::canonicalize(root) else { return };
    // The sweep answers for the checkout, not the anchor: `workspace_root` can land on a crate's Cargo.toml
    // inside a repo, while git reports `--name-only` paths toplevel-relative and scopes `ls-files` to its cwd.
    // Everything below runs at the toplevel so paths join once and no untracked file outside the anchor hides;
    // two anchors in one checkout (`cwd` and `PWD` in different crates) sweep it once.
    // The two ref questions are read from the repository's files; git is started only where that reader declines.
    let top = fleetd_infra::revlist_cache::show_toplevel_no_spawn(&root)
        .or_else(|| sweep_git(&root, &["rev-parse", "--show-toplevel"]).map(|top| PathBuf::from(top.trim())));
    let Some(Ok(git_root)) = top.map(std::fs::canonicalize) else { return };
    if !swept.insert(git_root.clone()) {
        return;
    }
    let dir = global_dir.join(".state").join(SWEEP_DIR);
    let _ = std::fs::create_dir_all(&dir);
    let base_path = dir.join(format!("{}.json", fleetd_infra::crypto::sha256_hex(git_root.to_string_lossy().as_bytes())));
    let prior: Option<(String, f64)> = fleetd_infra::fs::read_regular(&base_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| Some((v.get("head")?.as_str()?.to_string(), v.get("at")?.as_f64()?)));
    let started = now_epoch();
    if !force && prior.as_ref().is_some_and(|(_, at)| started - at < SWEEP_MIN_INTERVAL_S) {
        return;
    }
    let head = fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(&git_root, "HEAD")
        .or_else(|| sweep_git(&git_root, &["rev-parse", "--verify", "HEAD^{commit}"]));
    let Some(head) = head else { return };
    let head = head.trim().to_string();
    if head.is_empty() {
        return;
    }
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut candidates: Vec<PathBuf> = Vec::new();
    // Uncommitted work: tracked differences to HEAD, then untracked files (.gitignore already applied) — only what
    // changed lately, or a file left lying in a checkout is asked at every boundary for good. The margin reaches
    // back before the last sweep, so a check a restart lost is asked again. "Changed" is ctime — change time —
    // not mtime: tar, cp -p, rsync -a and touch -r preserve mtime but never ctime, so a file placed with its old
    // timestamp is still taken; the chmods and renames that also move ctime cost one schedule apiece, which
    // fire()'s (mtime, len) check and content-sha cache answer without a rerun.
    let since = match prior.as_ref() {
        // A second of margin for the kernel's coarse change times.
        Some((_, at)) if new_only => at - 1.0,
        Some((_, at)) => at - snap.knobs.sweep_age_s,
        None => started - snap.knobs.sweep_age_s,
    };
    let lately = |path: &Path| {
        let Ok(meta) = std::fs::metadata(path) else { return false };
        #[cfg(unix)]
        let changed = {
            use std::os::unix::fs::MetadataExt as _;
            meta.ctime() as f64 + meta.ctime_nsec() as f64 / 1e9
        };
        #[cfg(not(unix))]
        let changed = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(f64::NEG_INFINITY, |t| t.as_secs_f64());
        changed >= since
    };
    let mut brought: Option<Vec<BTreeSet<String>>> = None;
    // One `git status` answers both tracked changes against HEAD and untracked non-ignored files (`-uall` lists
    // every file inside untracked directories; `--no-renames` avoids rename scoring and extra ORIG_PATH records;
    // `--ignore-submodules=dirty` matches `git diff HEAD`). The answer comes from the per-checkout cache while
    // HEAD, the `.git` stamps and the worktree's ctimes say it still holds — the sweep's hottest spawn was this
    // full-worktree read per event per root (goal/12).
    if let Some(out) = sweep_status(&git_root, &head) {
        let mut entries = out.split('\0');
        while let Some(entry) = entries.next() {
            let Some((xy, p)) = parse_status_entry(entry) else {
                continue;
            };
            if matches!(xy[0], b'R' | b'C') || matches!(xy[1], b'R' | b'C') {
                // Defensive: even with `--no-renames`, consume any trailing ORIG_PATH NUL record if emitted.
                let _ = entries.next();
            }
            if xy == *b"!!" || p.is_empty() {
                continue;
            }
            let tracked = xy != *b"??";
            if tracked {
                let sides = brought.get_or_insert_with(|| {
                    sweep_open_sides(&git_root)
                        .iter()
                        .filter_map(|side| sweep_git(&git_root, &["diff", "--name-only", "-z", side]))
                        .map(|out| out.split('\0').map(str::to_string).collect())
                        .collect()
                });
                if !sides.iter().all(|differs| differs.contains(p)) {
                    continue;
                }
            }
            let path = git_root.join(p);
            if lately(&path) && seen.insert(path.clone()) {
                candidates.push(path);
            }
        }
    }
    // Committed work: the commits since the last answer, or since the trunk merge-base on a first sight.
    // Never gate committed files on `lately()`: `from..head` is already strictly the unseen commits, and
    // advancing `base_path`'s `head` below would drop any skipped commit file permanently.
    let from = match prior.as_ref().map(|(h, _)| h.as_str()) {
        Some(old) if old != head => Some(old.to_string()),
        Some(_) => None,
        None => sweep_merge_base(&git_root, &head),
    };
    if let Some(from) = from {
        for path in sweep_commit_files(&git_root, &from, &head) {
            if seen.insert(path.clone()) {
                candidates.push(path);
            }
        }
    }
    // Stat once, keep real files the filters admit, newest first, at most `max` scheduled.
    let mut eligible: Vec<(PathBuf, SystemTime, u64)> = candidates
        .into_iter()
        .filter_map(|path| {
            let p = path.to_string_lossy().into_owned();
            let meta = std::fs::metadata(&path).ok()?;
            if !meta.is_file() {
                return None;
            }
            let mtime = meta.modified().ok()?;
            Some((path, mtime, meta.len(), p))
        })
        .filter(|(_, _, _, p)| {
            !under_skip_roots(p, &snap.knobs.skip_roots)
                && (snap.knobs.exts.is_empty() || {
                    let ext = Path::new(p)
                        .extension()
                        .map(|e| e.to_string_lossy().trim_start_matches('.').to_lowercase())
                        .unwrap_or_default();
                    snap.knobs.exts.contains(&ext)
                })
        })
        .map(|(path, mtime, len, _)| (path, mtime, len))
        .collect();
    eligible.sort_by_key(|e| std::cmp::Reverse(e.1));
    for (path, mtime, len) in eligible.into_iter().take(max) {
        schedule_file(session, snap, &path.to_string_lossy(), mtime, len, None);
    }
    let doc = serde_json::json!({"head": head, "at": started});
    let _ = atomic_write_no_sync(&base_path, format!("{doc}\n").as_bytes(), 0o600);
}

pub fn sweep(
    global_dir: &Path,
    front_root: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    payload: &Map<String, Value>,
    turn_end: bool,
) {
    let Some(knobs) = knobs(settings) else { return };
    if knobs.sweep_max == 0 {
        return;
    }
    let Some((session, mut snap)) = session_snap(global_dir, front_root, settings, environ, payload, &knobs) else { return };
    if turn_end {
        if take_turn_mutated(&snap.sd) == Some(false) {
            return;
        }
    } else {
        note_turn_start(&snap.sd);
    }
    snap.swept = true;
    let mut swept = BTreeSet::new();
    let mut queued_roots = sweep_roots(payload, environ);
    for path in edited_paths(&snap.sd) {
        if let Some(root) = checkout(&path) {
            let root = root.to_path_buf();
            if !queued_roots.contains(&root) {
                queued_roots.push(root);
            }
        }
    }
    for root in queued_roots {
        if swept.len() >= SWEEP_MAX_ROOTS {
            break;
        }
        sweep_root(global_dir, &root, &session, &snap, knobs.sweep_max, turn_end, false, &mut swept);
    }
}

/// A Stop's settlement: run every still-pending check for the session now — the turn-end pass the spec asks for.
/// The worker does the running; this only moves the deadlines.
pub fn flush(global_dir: &Path, payload: &Map<String, Value>) {
    let Some(sid) = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return };
    // A subagent's Stop settles its own pending checks; the parent's Stop settles the parent's.
    let agent = payload.get("agent_id").and_then(Value::as_str).filter(|a| !a.is_empty()).unwrap_or("");
    let _ = worker().tx.send(Msg::Flush { global_dir: global_dir.to_path_buf(), session: owner_key(sid, agent) });
}

/// The file the call this answer stands before is about to edit: an edit tool's PreToolUse, no other event.
fn about_to_edit(payload: &Map<String, Value>) -> Option<PathBuf> {
    let text = |key: &str| payload.get(key).and_then(Value::as_str).unwrap_or("");
    if text("hook_event_name") != "PreToolUse" || !crate::hosted::EDIT_TOOLS.contains(&text("tool_name")) {
        return None;
    }
    Some(Path::new(text("cwd")).join(edited_path(payload)?))
}

/// The soonest context answer after findings landed carries them as ONE note and stages `editcheck_spend`, whose
/// sink advances the session's delivered cursor past exactly what was shown — findings appended mid-answer are
/// never eaten undelivered. Advisory hints ride separately under their own headline ("one thing to look at"),
/// capped at one per delivery and suppressed whenever the same file has real errors in this delivery.
pub fn deliver(global_dir: &Path, payload: &Map<String, Value>, notes: &mut Vec<String>, after: &mut Vec<ValidatedEffect>) {
    let Some(sid) = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return };
    // Only the owner of the findings hears them: the parent's own answer reads the parent's dir, a subagent's
    // answer (same session_id, its agent_id) reads that agent's dir - never the other's.
    let agent = payload.get("agent_id").and_then(Value::as_str).filter(|a| !a.is_empty()).unwrap_or("");
    let key = owner_key(sid, agent);
    let sd = session_dir(global_dir, &key);
    if payload.get("hook_event_name").and_then(Value::as_str) == Some("UserPromptSubmit") {
        clear_turn_hints(&sd);
    }
    let error_files = deliver_findings(&sd, &key, about_to_edit(payload).as_deref(), notes, after);
    deliver_hints(&sd, &key, payload.get("tool_use_id").and_then(Value::as_str), &error_files, notes, after);
}

/// The file a finding's line stands in: the checker names it absolutely (maybe under the checkout of the node that
/// compiled it) or relative to some folder from the edited file up to its checkout.
fn named_file(file: &str, edited: &Path) -> Option<PathBuf> {
    let file = Path::new(file);
    if file.is_absolute() && file.is_file() {
        return Some(file.to_path_buf());
    }
    let mut parts = file.components();
    if file.is_absolute() {
        parts.next();
    }
    loop {
        let rest = parts.as_path();
        if rest.as_os_str().is_empty() {
            return None;
        }
        let found = edited.ancestors().skip(1).take(CLIPPY_ROOT_MAX_DEPTH).map(|dir| dir.join(rest)).find(|p| p.is_file());
        if found.is_some() || file.is_relative() {
            return found;
        }
        parts.next();
    }
}

fn forget_dropped(sd: &Path, row: &Value, edited: &str, named: &Path, named_mtime: SystemTime, after: &mut Vec<ValidatedEffect>) {
    let (Some(command), Some(sha256)) = (
        row.get("command").and_then(Value::as_str).filter(|s| !s.is_empty()),
        row.get("sha256").and_then(Value::as_str).filter(|s| !s.is_empty()),
    ) else {
        return;
    };
    let mark = (sd.to_path_buf(), PathBuf::from(edited), sha256.to_string(), named.to_path_buf(), named_mtime);
    {
        let mut forgot = FORGOT.lock().unwrap_or_else(|e| e.into_inner());
        if forgot.iter().any(|m| *m == mark) {
            return;
        }
        if forgot.len() >= EDITS_CAP {
            forgot.pop_front();
        }
        forgot.push_back(mark);
    }
    if let Ok(effect) = ValidatedEffect::from_value(&serde_json::json!({
        "op": "editcheck_forget",
        "args": {"command": command, "path": edited, "sha256": sha256},
    })) {
        after.push(effect);
    }
}

fn deliver_findings(sd: &Path, key: &str, editing: Option<&Path>, notes: &mut Vec<String>, after: &mut Vec<ValidatedEffect>) -> BTreeSet<String> {
    let mut held = Vec::new();
    let mut error_files = BTreeSet::new();
    let path = sd.join(FINDINGS);
    let Ok(meta) = std::fs::metadata(&path) else { return error_files };
    if meta.len() > FINDINGS_MAX * 4 {
        return error_files;
    }
    let delivered = fleetd_infra::fs::read_regular(&sd.join(DELIVERED))
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| t.trim().parse::<u64>().ok())
        .unwrap_or(0) as usize;
    if meta.len() <= delivered as u64 {
        return error_files;
    }
    let Ok(raw) = fleetd_infra::fs::read_regular(&path) else { return error_files };
    if raw.len() <= delivered {
        return error_files;
    }
    let fresh = &raw[delivered..];
    // Deliver whole rows only: a row still being appended waits for the next answer.
    let end = fresh.iter().rposition(|&b| b == b'\n').map(|i| i + 1).unwrap_or(0);
    if end == 0 {
        return error_files;
    }
    let mut found: Vec<(String, u64, String)> = Vec::new();
    let mut current_shas: HashMap<String, Option<String>> = HashMap::new();
    for line in String::from_utf8_lossy(&fresh[..end]).lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let (Some(file), Some(line_no), Some(msg)) = (
            v.get("file").and_then(Value::as_str),
            v.get("line").and_then(Value::as_u64),
            v.get("msg").and_then(Value::as_str),
        ) else {
            continue;
        };
        if let Some(editing) = editing {
            let edited = Path::new(v.get("edited").and_then(Value::as_str).unwrap_or(file));
            if edited == editing || named_file(file, edited).is_some_and(|named| named == editing) {
                error_files.insert(file.to_string()); // and no hint of this file goes out beside the edit either
                held.push(v.clone());
                continue;
            }
        }
        if let Some(want_sha) = v.get("sha256").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            let target = v
                .get("edited")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| Path::new(file).is_absolute().then_some(file));
            if let Some(edited) = target {
                let cur = current_shas
                    .entry(edited.to_string())
                    .or_insert_with(|| file_sha256(Path::new(edited)));
                if cur.as_deref() != Some(want_sha) {
                    continue;
                }
            }
        }
        // The file the line stands in may be another than the edited one: changed since the run began, the line is old.
        let edited = v.get("edited").and_then(Value::as_str).unwrap_or(file);
        if let Some(since) = v.get("since").and_then(Value::as_f64) {
            // (The edited file itself is judged by its bytes above: reverted to them, its verdict stands again.)
            let named = named_file(file, Path::new(edited))
                .filter(|named| named != Path::new(edited))
                .and_then(|named| {
                    std::fs::metadata(&named)
                        .and_then(|m| m.modified())
                        .ok()
                        .map(|mtime| (named, mtime))
                });
            if let Some((named_path, named_mtime)) = named.filter(|(_, mtime)| {
                mtime.duration_since(SystemTime::UNIX_EPOCH).is_ok_and(|m| m.as_secs_f64() > since)
            }) {
                forget_dropped(sd, &v, edited, &named_path, named_mtime, after);
                continue;
            }
        }
        error_files.insert(file.to_string());
        found.push((file.to_string(), line_no, msg.to_string()));
    }
    if !found.is_empty() {
        let mut note = format!("[fleet edit-check] automatic check found {} problem(s):", found.len().min(NOTE_MAX));
        for (file, line, msg) in found.iter().take(NOTE_MAX) {
            note.push_str(&format!("\n{file}:{line}: {msg}"));
        }
        if found.len() > NOTE_MAX {
            note.push_str(&format!("\n… and {} more", found.len() - NOTE_MAX));
        }
        notes.push(note);
    }
    if let Ok(effect) = ValidatedEffect::from_value(&serde_json::json!({
        "op": "editcheck_spend",
        "args": {"session": key, "offset": (delivered + end).to_string(), "held": held},
    })) {
        after.push(effect);
    }
    error_files
}

fn deliver_hints(
    sd: &Path,
    key: &str,
    tool_use_id: Option<&str>,
    error_files: &BTreeSet<String>,
    notes: &mut Vec<String>,
    after: &mut Vec<ValidatedEffect>,
) {
    let path = sd.join(HINTS);
    let Ok(meta) = std::fs::metadata(&path) else { return };
    if meta.len() > FINDINGS_MAX * 4 {
        return;
    }
    let delivered = fleetd_infra::fs::read_regular(&sd.join(HINTS_DELIVERED))
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| t.trim().parse::<u64>().ok())
        .unwrap_or(0) as usize;
    if meta.len() <= delivered as u64 {
        return;
    }
    let Ok(raw) = fleetd_infra::fs::read_regular(&path) else { return };
    if raw.len() <= delivered {
        return;
    }
    let fresh = &raw[delivered..];
    let end = fresh.iter().rposition(|&b| b == b'\n').map(|i| i + 1).unwrap_or(0);
    if end == 0 {
        return;
    }
    let seen = load_hint_seen(sd);
    let mut chosen: Option<Value> = None;
    for line in String::from_utf8_lossy(&fresh[..end]).lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let (Some(file), Some(line_no), Some(kind), Some(words)) = (
            v.get("file").and_then(Value::as_str),
            v.get("line").and_then(Value::as_u64),
            v.get("kind").and_then(Value::as_str),
            v.get("words").and_then(Value::as_str),
        ) else {
            continue;
        };
        if error_files.iter().any(|ef| ef == file || names_file(ef, Path::new(file), Path::new("/"))) {
            continue;
        }
        if seen.contains(&(file.to_string(), kind.to_string(), words.to_string())) {
            continue;
        }
        notes.push(format!("[fleet edit-check] one thing to look at:\n{file}:{line_no}: hint: {kind}: {words}"));
        chosen = Some(serde_json::json!({
            "file": file,
            "line": line_no,
            "kind": kind,
            "words": words,
            "seat": v.get("seat").and_then(Value::as_str).unwrap_or(""),
            "sha256": v.get("sha256").cloned().unwrap_or(Value::Null),
            "line_text": v.get("line_text").cloned().unwrap_or(Value::Null),
            "tool_use_id": tool_use_id,
        }));
        break;
    }
    if let Ok(effect) = ValidatedEffect::from_value(&serde_json::json!({
        "op": "editcheck_hint_spend",
        "args": {
            "session": key,
            "offset": (delivered + end).to_string(),
            "told": chosen.unwrap_or(Value::Null),
        },
    })) {
        after.push(effect);
    }
}

/// The hint spend sink: advances the delivered cursor, records `(file, kind, words)` dedup + same-turn active state,
/// and bumps per-seat `hints_told` when a hint was delivered.
pub fn spend_hint(global_dir: &Path, session: &str, offset: &str, told: &Value) {
    if session.is_empty() {
        return;
    }
    let Ok(new) = offset.trim().parse::<u64>() else { return };
    let sd = session_dir(global_dir, session);
    let path = sd.join(HINTS_DELIVERED);
    let old = fleetd_infra::fs::read_regular(&path)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| t.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if new > old {
        let _ = atomic_write_no_sync(&path, format!("{new}\n").as_bytes(), 0o600);
    }
    let Some(obj) = told.as_object() else { return };
    let (Some(file), Some(line_no), Some(kind), Some(words)) = (
        obj.get("file").and_then(Value::as_str),
        obj.get("line").and_then(Value::as_u64),
        obj.get("kind").and_then(Value::as_str),
        obj.get("words").and_then(Value::as_str),
    ) else {
        return;
    };
    let seat = obj.get("seat").and_then(Value::as_str).unwrap_or("");
    let dedup_key = (file.to_string(), kind.to_string(), words.to_string());
    let mut newly_recorded = false;
    rewrite_hint_state(&sd, |state| {
        if state.seen.contains(&dedup_key) {
            return false;
        }
        state.seen.push(dedup_key.clone());
        if state.seen.len() > HINTS_SEEN_CAP {
            let extra = state.seen.len() - HINTS_SEEN_CAP;
            state.seen.drain(..extra);
        }
        state.turn_pending.push(ActiveHint {
            file: file.to_string(),
            line: line_no,
            seat: seat.to_string(),
            sha256: obj.get("sha256").and_then(Value::as_str).map(str::to_string),
            line_text: obj.get("line_text").and_then(Value::as_str).map(str::to_string),
            delivered_tool_use_id: obj.get("tool_use_id").and_then(Value::as_str).map(str::to_string),
        });
        if state.turn_pending.len() > HINTS_ACTIVE_CAP {
            let extra = state.turn_pending.len() - HINTS_ACTIVE_CAP;
            state.turn_pending.drain(..extra);
        }
        newly_recorded = true;
        true
    });
    if newly_recorded && !seat.is_empty() {
        bump_seat(global_dir, seat, "hints_told");
    }
}

/// The spend sink's write: the delivered cursor moves to `offset` (never backwards — an older spend landing after
/// a newer one cannot un-deliver findings). The `held` rows are appended again first, and only by the spend that
/// moves the cursor past them.
pub fn spend(global_dir: &Path, session: &str, offset: &str, held: &Value) {
    if session.is_empty() {
        return;
    }
    let Ok(new) = offset.trim().parse::<u64>() else { return };
    let sd = session_dir(global_dir, session);
    let path = sd.join(DELIVERED);
    let old = fleetd_infra::fs::read_regular(&path)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| t.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if new > old {
        let rows: String = held.as_array().into_iter().flatten().map(|row| format!("{row}\n")).collect();
        if !rows.is_empty() {
            if let Some(mut f) = append_to(&sd.join(FINDINGS), &mut std::fs::OpenOptions::new()) {
                use std::io::Write;
                let _ = f.write_all(rows.as_bytes());
            }
        }
        let _ = atomic_write_no_sync(&path, format!("{new}\n").as_bytes(), 0o600);
    }
}

/// `rung_writes`' Stop arm calls this: a Stop settlement flushes the session's pending checks and ends the turn for
/// same-turn hint-change tracking.
pub fn settle_stop(global_dir: &Path, s: &crate::settle::Settlement) {
    if s.event == crate::Event::Stop {
        if let Some(sid) = s.payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            let agent = s.payload.get("agent_id").and_then(Value::as_str).filter(|a| !a.is_empty()).unwrap_or("");
            clear_turn_hints(&session_dir(global_dir, &owner_key(sid, agent)));
        }
        flush(global_dir, &s.payload);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_cache_evicts_lru_and_respects_byte_cap() {
        let mut cache: ContentCache<Vec<Finding>> = ContentCache::new(2, 4096);
        let k1 = ("cmd".to_string(), PathBuf::from("/a.rs"), "h1".to_string());
        let k2 = ("cmd".to_string(), PathBuf::from("/b.rs"), "h2".to_string());
        let k3 = ("cmd".to_string(), PathBuf::from("/c.rs"), "h3".to_string());

        cache.insert(k1.clone(), Vec::new(), 0);
        cache.insert(k2.clone(), vec![("/b.rs".into(), 2, "err".into())], 64);
        // Touch k1 so k2 becomes least-recently used.
        assert!(cache.get(&k1).is_some());
        cache.insert(k3.clone(), Vec::new(), 0);

        assert_eq!(cache.len(), 2);
        assert!(cache.get(&k1).is_some(), "recently read k1 must survive LRU eviction");
        assert!(cache.get(&k3).is_some(), "newly inserted k3 must remain");
        assert!(cache.get(&k2).is_none(), "least-recently used k2 must be evicted");

        // Oversized entry past max_bytes is ignored rather than panicking or overflowing bounds.
        let mut tight: ContentCache<Vec<Finding>> = ContentCache::new(8, 200);
        tight.insert(k1.clone(), vec![("/a.rs".into(), 1, "x".repeat(500))], 600);
        assert_eq!(tight.len(), 0);
        assert_eq!(tight.bytes(), 0);
    }

    #[test]
    fn file_sha256_for_meta_fails_open_on_symlink_and_mtime_mismatch() {
        let dir = std::env::temp_dir().join(format!("g5-ec-hash-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ok.rs");
        std::fs::write(&file, "fn ok() {}\n").unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        let mtime = meta.modified().unwrap();
        let len = meta.len();

        let h1 = file_sha256_for_meta(&file, mtime, len).expect("regular file hashes");
        assert_eq!(h1.len(), 64);
        assert!(file_sha256_for_meta(&file, mtime + Duration::from_secs(1), len).is_none());
        assert!(file_sha256_for_meta(&file, mtime, len + 1).is_none());

        let link = dir.join("sym.rs");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(file_sha256_for_meta(&link, mtime, len).is_none(), "symlink must fail open to None");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_clippy_surfaces_compiler_errors_and_filters_non_errors() {
        let diag = |level: &str, code: Option<&str>, file: Option<&str>, line: u64, msg: &str| {
            let code_val = match code {
                Some(c) => serde_json::json!({"code": c, "explanation": null}),
                None => Value::Null,
            };
            let spans = match file {
                Some(f) => serde_json::json!([{"file_name": f, "line_start": line, "line_end": line, "is_primary": true}]),
                None => serde_json::json!([]),
            };
            serde_json::json!({
                "reason": "compiler-message",
                "package_id": "edit_fixture 0.1.0",
                "message": {
                    "message": msg,
                    "code": code_val,
                    "level": level,
                    "spans": spans,
                    "children": [],
                    "rendered": msg,
                }
            })
            .to_string()
        };
        let output = [
            "   Compiling edit_fixture v0.1.0".to_string(),
            diag("error", Some("E0277"), Some("crates/foo/src/lib.rs"), 12, "the trait bound `A: B` is not satisfied"),
            diag("error", Some("E0277"), Some("crates/foo/src/lib.rs"), 12, "the trait bound `A: B` is not satisfied"),
            diag("error", Some("E0063"), Some("crates/foo/src/lib.rs"), 18, "missing field `x` in initializer of `Foo`"),
            diag("error", Some("E0433"), Some("crates/foo/src/lib.rs"), 25, "failed to resolve: use of undeclared crate or module `bar`"),
            diag("error", None, Some("crates/foo/src/lib.rs"), 30, "expected `;`, found `}`"),
            diag("error", Some("clippy::clone_on_copy"), Some("crates/foo/src/lib.rs"), 40, "using `clone` on type `u32`"),
            diag("error", None, None, 0, "aborting due to 5 previous errors"),
            diag("warning", Some("dead_code"), Some("crates/foo/src/lib.rs"), 50, "function `dead` is never used"),
            diag("note", None, Some("crates/foo/src/lib.rs"), 12, "required by a bound"),
            diag("help", None, Some("crates/foo/src/lib.rs"), 18, "add the missing field"),
            diag("failure-note", None, None, 0, "For more information about this error, try `rustc --explain E0277`."),
        ]
        .join("\n");

        let parsed = parse_clippy(&output);
        assert_eq!(
            parsed,
            vec![
                ("crates/foo/src/lib.rs".to_string(), 12, "E0277: the trait bound `A: B` is not satisfied".to_string()),
                ("crates/foo/src/lib.rs".to_string(), 18, "E0063: missing field `x` in initializer of `Foo`".to_string()),
                ("crates/foo/src/lib.rs".to_string(), 25, "E0433: failed to resolve: use of undeclared crate or module `bar`".to_string()),
                ("crates/foo/src/lib.rs".to_string(), 30, "error: expected `;`, found `}`".to_string()),
                ("crates/foo/src/lib.rs".to_string(), 40, "clippy::clone_on_copy: using `clone` on type `u32`".to_string()),
            ]
        );
    }

    /// An executable stub at `path` (detection checks the mode bit, never runs it).
    fn exec_stub(path: &Path) {
        std::fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    // danger: false-green: a wrong pick here is a fresh install checking nothing, or the wrong tool, silently.
    #[test]
    fn auto_command_asks_the_toolchain_the_project_has() {
        let root = std::env::temp_dir().join(format!("g5-ec-auto-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        let work = root.join("work");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(work.join("node_modules/.bin")).unwrap();
        let path_env = bin.to_string_lossy().into_owned();
        let empty_path = "";

        // Python: ruff on PATH wins; without it the interpreter's own compile() is the fallback; with neither, None.
        let py = work.join("bad.py");
        assert!(auto_command(&py, Some(empty_path)).is_none(), "no checker on PATH: nothing runs");
        exec_stub(&bin.join("python3"));
        let cmd = auto_command(&py, Some(&path_env)).expect("python3 answers a .py");
        assert!(cmd.starts_with("python3 -c '") && cmd.ends_with("'{file}'"), "{cmd}");
        exec_stub(&bin.join("ruff"));
        let cmd = auto_command(&py, Some(&path_env)).expect("ruff answers a .py");
        assert_eq!(cmd, "ruff check --output-format concise '{file}'");

        // Go: go.mod upward and `go` on PATH; the marker alone or the tool alone answers nothing.
        let go = work.join("bad.go");
        assert!(auto_command(&go, Some(&path_env)).is_none(), "no go.mod: nothing runs");
        std::fs::write(work.join("go.mod"), "module example.com/x\n").unwrap();
        assert!(auto_command(&go, Some(empty_path)).is_none(), "no `go` on PATH: nothing runs");
        exec_stub(&bin.join("go"));
        assert_eq!(auto_command(&go, Some(&path_env)).as_deref(), Some("go vet '{file}'"));

        // A script test whose gate-suite line names a pattern is told how main runs it; "always" and no line are not.
        std::fs::create_dir_all(work.join(".git")).unwrap();
        for (name, line, cut) in [("x-test", "# gate-suite: 60 ^x$", true), ("test_x.py", "# gate-suite: 60 always", false), ("test_y.py", "pass", false), ("x.py", "# gate-suite: 60 ^x$", false), ("a b-test", "# gate-suite: 60 ^x$", false)] {
            std::fs::write(work.join(name), format!("#!/bin/sh\n{line}\n")).unwrap();
            assert_eq!(cut_suite(&work.join(name)), cut.then(|| (work.clone(), name.to_string(), 2)), "{name}: {line}");
        }

        // TypeScript: tsconfig.json upward, node on PATH, the project's own node_modules/.bin/tsc before PATH's.
        let ts = work.join("bad.ts");
        assert!(auto_command(&ts, Some(&path_env)).is_none(), "no tsconfig: nothing runs");
        std::fs::write(work.join("tsconfig.json"), "{}\n").unwrap();
        exec_stub(&bin.join("node"));
        exec_stub(&bin.join("tsc"));
        exec_stub(&work.join("node_modules/.bin/tsc"));
        let cmd = auto_command(&ts, Some(&path_env)).expect("tsc answers a .ts under tsconfig");
        assert!(cmd.contains("node_modules/.bin/tsc") && cmd.contains("--noEmit --skipLibCheck --pretty false"), "{cmd}");
        std::fs::remove_file(work.join("node_modules/.bin/tsc")).unwrap();
        let cmd = auto_command(&ts, Some(&path_env)).expect("PATH tsc answers when the project has none");
        assert!(cmd.starts_with("tsc --noEmit"), "{cmd}");
        // No node, no tsc run: tsc is a node program.
        std::fs::remove_file(bin.join("node")).unwrap();
        assert!(auto_command(&ts, Some(&path_env)).is_none(), "no node: tsc cannot run");

        // Never a default: Rust and everything else stays silent, marker or not.
        for name in ["lib.rs", "notes.md", "data.json", "script.sh", "Makefile"] {
            let f = work.join(name);
            std::fs::write(&f, "x\n").unwrap();
            assert!(auto_command(&f, Some(&path_env)).is_none(), "{name} must not be auto-checked");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: false-green: tsc's `file(line,col):` unread means every TypeScript finding drops before the agent sees it.
    #[test]
    fn parse_output_reads_tsc_parens_where_colon_finds_nothing() {
        let (errors, hints) = parse_output(
            "bad.ts(2,5): error TS2322: Type 'string' is not assignable to type 'number'.\n\
             src/ok.ts(10,1): error TS2304: Cannot find name 'x'.\n\
             bad.py:3:4: E999 syntax error\n\
             x.ts(4,1): hint: twin: paren-shaped, so an error even though it says hint:\n\
             foo(bar): no digits here\n\
             foo(1): no comma\n\
             foo(1,2) no colon\n\
             Found 2 errors.",
        );
        assert_eq!(
            errors,
            vec![
                ("bad.ts".to_string(), 2, "error TS2322: Type 'string' is not assignable to type 'number'.".to_string()),
                ("src/ok.ts".to_string(), 10, "error TS2304: Cannot find name 'x'.".to_string()),
                ("bad.py".to_string(), 3, "E999 syntax error".to_string()),
                ("x.ts".to_string(), 4, "hint: twin: paren-shaped, so an error even though it says hint:".to_string()),
            ]
        );
        assert!(hints.is_empty(), "a paren line is an error finding, never a hint: {hints:?}");
        // A wait for a node was told to agents as "1 problem": the advice in it reads like `file:8:`.
        let (errors, _) = parse_output("reason: no node has room; run `fab test --cores 2:8: --repo .`\n  gap: check-waits x:3: y");
        assert!(errors.is_empty(), "{errors:?}");
        // A line both shapes match keeps the colon reading, as before.
        let (errors, _) = parse_output("a(1,2): b:7: msg");
        assert_eq!(errors, vec![("a(1,2): b".to_string(), 7, "msg".to_string())]);
    }

    #[test]
    fn names_file_reads_go_vets_dot_slash() {
        let path = Path::new("/a/b/bad.go");
        let root = Path::new("/a/b");
        assert!(names_file("./bad.go", path, root));
        assert!(names_file("bad.go", path, root));
        assert!(!names_file("./other.go", path, root));
        assert!(!names_file(".", path, root), "a bare dot names nothing");
    }

    #[test]
    fn the_shipped_command_default_is_auto() {
        assert_eq!(crate::facts::catalog_default(COMMAND_KEY), Some(&serde_json::json!("auto")));
    }

    /// danger: false-green: without this guard, plain `hint:` lines (including unknown future kinds) could be misread as
    /// real errors or silently dropped instead of split into the hint carrier.
    #[test]
    fn parse_output_splits_plain_hints_and_errors_without_misclassifying_unknown_hints() {
        let out = "\
a.rs:3:4 error E0425: missing value
a.rs:10: hint: twin: use helper::run
a.rs:12:2: hint: circle: cycle with b.rs
a.rs:15: hint: bug: divides by zero when n == 0
a.rs:18: hint: future_kind: ignored rather than error
a.rs:19: hint: twin:
not an anchor line
";
        let (errors, hints) = parse_output(out);
        assert_eq!(errors, vec![("a.rs".to_string(), 3, "error E0425: missing value".to_string())]);
        assert_eq!(
            hints,
            vec![
                ("a.rs".to_string(), 10, "twin".to_string(), "use helper::run".to_string()),
                ("a.rs".to_string(), 12, "circle".to_string(), "cycle with b.rs".to_string()),
                ("a.rs".to_string(), 15, "bug".to_string(), "divides by zero when n == 0".to_string()),
            ]
        );
    }

    /// danger: lost-data: without this guard, daily checked-edit ledgers could prune non-ledger files/symlinks/subdirs,
    /// retain >14d daily files, or rewrite/overflow past the per-day cap.
    #[test]
    fn checked_ledger_daily_files_prune_strictly_and_cap_without_rewriting() {
        let dir = std::env::temp_dir().join(format!("g5-ec-ledger-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ledger_dir = dir.join(".state").join(CHECKED_LEDGER_DIR);
        std::fs::create_dir_all(&ledger_dir).unwrap();
        let now = 2_000_000_000u64;
        let today = (now as i64).div_euclid(86_400);
        let expired = ledger_dir.join(format!("{}.jsonl", checked_day_str(today - 15)));
        let boundary = ledger_dir.join(format!("{}.jsonl", checked_day_str(today - 14)));
        let non_matching = ledger_dir.join("notes.txt");
        let bad_date = ledger_dir.join("2020-02-30.jsonl");
        let subdir = ledger_dir.join(format!("{}.jsonl", checked_day_str(today - 20)));
        let target = dir.join("outside.jsonl");
        let symlink_old = ledger_dir.join(format!("{}.jsonl", checked_day_str(today - 16)));
        std::fs::write(&expired, "{\"at\":1}\n").unwrap();
        std::fs::write(&boundary, "{\"at\":2}\n").unwrap();
        std::fs::write(&non_matching, "keep\n").unwrap();
        std::fs::write(&bad_date, "keep\n").unwrap();
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::write(&target, "outside\n").unwrap();
        std::os::unix::fs::symlink(&target, &symlink_old).unwrap();

        // First write of today creates YYYY-MM-DD.jsonl, prunes >14d regular YYYY-MM-DD.jsonl files only, and caps at 300 B.
        for i in 0..8u64 {
            record_checked_at(&dir, "S", Path::new(&format!("/f{i}.rs")), Some("bb"), "clean", Some("twin"), None, None, now + i, 14, 300);
        }
        assert!(!expired.exists(), "15-day-old daily file must be pruned");
        assert!(boundary.exists(), "14-day-old boundary file must survive");
        assert!(non_matching.exists() && bad_date.exists() && subdir.is_dir(), "non-matching entries and subdirs must be untouched");
        assert!(std::fs::symlink_metadata(&symlink_old).is_ok() && target.exists(), "symlinks must never be unlinked");

        let today_file = ledger_dir.join(format!("{}.jsonl", checked_day_str(today)));
        let raw = std::fs::read_to_string(&today_file).unwrap();
        assert!(raw.len() <= 300, "per-day cap must stop appending cleanly: {} B", raw.len());
        assert!(raw.contains("/f0.rs") && !raw.contains("/f7.rs"), "append-only keeps earliest rows and stops at cap: {raw}");
        let counters_doc: Value = serde_json::from_slice(&std::fs::read(dir.join(".state").join(COUNTERS)).unwrap()).unwrap();
        assert_eq!(counters_doc["checked_cap_day"].as_str(), Some(checked_day_str(today).as_str()), "{counters_doc}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: false-green: a finding told beside the edit that repairs it reads as an error still standing.
    #[test]
    fn a_finding_of_the_file_about_to_be_edited_is_held_until_its_bytes_decide() {
        let dir = std::env::temp_dir().join(format!("g5-ec-held-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // (case, the file the next call edits, whether that edit repairs, told before it, told after it)
        for (sid, target, repairs, before, after_edit) in [
            ("s-held-repaired", "judged.rs", true, false, false),
            ("s-held-left", "judged.rs", false, false, true),
            ("s-other-file", "other.rs", false, true, false),
        ] {
            let sd = session_dir(&dir, sid);
            std::fs::create_dir_all(&sd).unwrap();
            let judged = sd.join("judged.rs");
            std::fs::write(&judged, "fn bad() { gone(); }\n").unwrap();
            let row = serde_json::json!({
                "id": 1, "at": 1.0, "file": "judged.rs", "line": 1, "msg": "error E0425: gone",
                "edited": judged.to_string_lossy(), "sha256": file_sha256(&judged).unwrap(),
            });
            std::fs::write(sd.join(FINDINGS), format!("{row}\n")).unwrap();
            let told = |event: &str| {
                let payload = serde_json::json!({
                    "session_id": sid, "hook_event_name": event, "tool_name": "Edit",
                    "tool_input": {"file_path": sd.join(target).to_string_lossy()},
                });
                let (mut notes, mut after) = (Vec::new(), Vec::new());
                deliver(&dir, payload.as_object().unwrap(), &mut notes, &mut after);
                for eff in after.iter().filter(|e| e.op == "editcheck_spend") {
                    spend(&dir, sid, eff.args["offset"].as_str().unwrap(), &eff.args["held"]);
                }
                !notes.is_empty()
            };
            assert_eq!(told("PreToolUse"), before, "{sid}: before the edit");
            if repairs {
                std::fs::write(&judged, "fn good() {}\n").unwrap();
            }
            assert_eq!(told("PostToolUse"), after_edit, "{sid}: after the edit");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: false-green: without this guard, deliver_findings surfaces stale findings after the edited file was
    /// modified or deleted, repeats unchanged findings, or breaks delivery of legacy rows lacking a content sha256.
    #[test]
    fn deliver_findings_drops_stale_sha_keeps_matching_once_and_delivers_legacy_rows() {
        let dir = std::env::temp_dir().join(format!("g5-ec-stale-deliver-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let run_deliver = |sid: &str| -> (Vec<String>, Vec<ValidatedEffect>) {
            let mut payload = Map::new();
            payload.insert("session_id".into(), Value::from(sid));
            let mut notes = Vec::new();
            let mut after = Vec::new();
            deliver(&dir, &payload, &mut notes, &mut after);
            (notes, after)
        };
        let apply_spend = |after: &[ValidatedEffect]| {
            for eff in after {
                if eff.op == "editcheck_spend" {
                    let s = eff.args.get("session").and_then(Value::as_str).unwrap_or("");
                    let off = eff.args.get("offset").and_then(Value::as_str).unwrap_or("");
                    spend(&dir, s, off, &eff.args["held"]);
                }
            }
        };

        // 1. Edited file changed after finding was recorded -> deliver tells NOTHING and advances cursor cleanly.
        let changed = dir.join("changed.rs");
        let old_bytes = b"fn bad() { prompt_verbs(); }\n";
        std::fs::write(&changed, old_bytes).unwrap();
        let old_sha = fleetd_infra::crypto::sha256_hex(old_bytes);
        let sid_changed = "s-stale-changed";
        let sd_changed = session_dir(&dir, sid_changed);
        std::fs::create_dir_all(&sd_changed).unwrap();
        let row_changed = serde_json::json!({
            "id": 1, "at": 1.0, "file": "changed.rs", "line": 1747,
            "msg": "error E0425: cannot find function prompt_verbs",
            "edited": changed.to_string_lossy(), "sha256": old_sha,
        });
        std::fs::write(sd_changed.join(FINDINGS), format!("{row_changed}\n")).unwrap();
        std::fs::write(&changed, "fn good() {}\n").unwrap();

        let (notes, after) = run_deliver(sid_changed);
        assert!(notes.is_empty(), "changed edited file must drop stale finding: {notes:?}");
        assert!(after.iter().any(|e| e.op == "editcheck_spend"), "stale finding must still advance delivered cursor: {after:?}");
        apply_spend(&after);
        let (notes2, after2) = run_deliver(sid_changed);
        assert!(notes2.is_empty() && after2.is_empty(), "cursor advanced past stale row: {notes2:?} {after2:?}");

        // 2. Edited file deleted before delivery -> drops cleanly without crashing and advances cursor.
        let deleted = dir.join("deleted.rs");
        std::fs::write(&deleted, old_bytes).unwrap();
        let sid_deleted = "s-stale-deleted";
        let sd_deleted = session_dir(&dir, sid_deleted);
        std::fs::create_dir_all(&sd_deleted).unwrap();
        let row_deleted = serde_json::json!({
            "id": 2, "at": 1.0, "file": "deleted.rs", "line": 5, "msg": "error E0425: gone",
            "edited": deleted.to_string_lossy(), "sha256": old_sha,
        });
        std::fs::write(sd_deleted.join(FINDINGS), format!("{row_deleted}\n")).unwrap();
        std::fs::remove_file(&deleted).unwrap();

        let (notes, after) = run_deliver(sid_deleted);
        assert!(notes.is_empty(), "deleted edited file must drop stale finding: {notes:?}");
        assert!(after.iter().any(|e| e.op == "editcheck_spend"), "deleted stale finding must advance cursor: {after:?}");
        apply_spend(&after);

        // 3. Same content -> delivered ONCE, second deliver tells nothing.
        let same = dir.join("same.rs");
        let same_bytes = b"fn still_broken() {}\n";
        std::fs::write(&same, same_bytes).unwrap();
        let same_sha = fleetd_infra::crypto::sha256_hex(same_bytes);
        let sid_same = "s-stale-same";
        let sd_same = session_dir(&dir, sid_same);
        std::fs::create_dir_all(&sd_same).unwrap();
        let row_same = serde_json::json!({
            "id": 3, "at": 1.0, "file": "same.rs", "line": 7, "msg": "error E0425: still here",
            "edited": same.to_string_lossy(), "sha256": same_sha,
        });
        std::fs::write(sd_same.join(FINDINGS), format!("{row_same}\n")).unwrap();

        let (notes, after) = run_deliver(sid_same);
        assert_eq!(notes.len(), 1, "matching sha must deliver once: {notes:?}");
        assert!(notes[0].contains("same.rs:7: error E0425: still here"), "{notes:?}");
        apply_spend(&after);
        let (notes2, after2) = run_deliver(sid_same);
        assert!(notes2.is_empty() && after2.is_empty(), "second deliver must tell nothing: {notes2:?} {after2:?}");

        // 4. Legacy row without sha256 -> delivered as today.
        let sid_legacy = "s-stale-legacy";
        let sd_legacy = session_dir(&dir, sid_legacy);
        std::fs::create_dir_all(&sd_legacy).unwrap();
        let row_legacy = serde_json::json!({
            "id": 4, "at": 1.0, "file": "legacy.rs", "line": 12, "msg": "error E1: legacy row",
        });
        std::fs::write(sd_legacy.join(FINDINGS), format!("{row_legacy}\n")).unwrap();

        let (notes, after) = run_deliver(sid_legacy);
        assert_eq!(notes.len(), 1, "legacy row without sha256 must still deliver: {notes:?}");
        assert!(notes[0].contains("legacy.rs:12: error E1: legacy row"), "{notes:?}");
        apply_spend(&after);
        let (notes2, after2) = run_deliver(sid_legacy);
        assert!(notes2.is_empty() && after2.is_empty(), "legacy row spent once: {notes2:?} {after2:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropped_stale_finding_forgets_its_verdict_once_per_text_and_file_state() {
        let dir = std::env::temp_dir().join(format!("g5-ec-forget-unit-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let edited = dir.join("edited.rs");
        let other = dir.join("other.rs");
        let edited_bytes = b"fn edited() { broken(); }\n";
        std::fs::write(&edited, edited_bytes).unwrap();
        std::fs::write(&other, b"fn other() {}\n").unwrap();
        // The named file's mtimes are set by hand: the drop bound keys on them, so they must differ on purpose.
        let touch = |path: &Path, secs: u64| {
            std::fs::File::options().write(true).open(path).unwrap().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
        };
        touch(&other, 100);
        let sha = fleetd_infra::crypto::sha256_hex(edited_bytes);
        let command = "check '{file}'";
        let sid = "s-forget";
        let sd = session_dir(&dir, sid);
        std::fs::create_dir_all(&sd).unwrap();

        let run_deliver = |sid: &str| -> (Vec<String>, Vec<ValidatedEffect>) {
            let mut payload = Map::new();
            payload.insert("session_id".into(), Value::from(sid));
            let mut notes = Vec::new();
            let mut after = Vec::new();
            deliver(&dir, &payload, &mut notes, &mut after);
            (notes, after)
        };
        let apply_spend = |after: &[ValidatedEffect]| {
            for eff in after {
                if eff.op == "editcheck_spend" {
                    let s = eff.args.get("session").and_then(Value::as_str).unwrap_or("");
                    let off = eff.args.get("offset").and_then(Value::as_str).unwrap_or("");
                    spend(&dir, s, off, &eff.args["held"]);
                }
            }
        };
        let forget_count = |after: &[ValidatedEffect]| after.iter().filter(|e| e.op == "editcheck_forget").count();
        // The error stands in other.rs, which changed after the run that cached edited's verdict began (since: 1.0).
        let row = |id: u64| {
            serde_json::json!({
                "id": id, "at": 1.0, "since": 1.0, "file": "other.rs", "line": 3,
                "msg": "error E0425: cannot find function broken",
                "edited": edited.to_string_lossy(), "sha256": sha, "command": command,
            })
        };
        let findings = sd.join(FINDINGS);
        std::fs::write(&findings, format!("{}\n", row(1))).unwrap();

        let (notes, after) = run_deliver(sid);
        assert!(notes.is_empty(), "stale row must be dropped: {notes:?}");
        assert_eq!(forget_count(&after), 1, "a dropped row forgets its cached verdict once: {after:?}");
        let forget = after.iter().find(|e| e.op == "editcheck_forget").expect("one forget staged");
        assert_eq!(forget.args.get("command").and_then(Value::as_str), Some(command));
        assert_eq!(forget.args.get("path").and_then(Value::as_str), Some(edited.to_string_lossy().as_ref()));
        assert_eq!(forget.args.get("sha256").and_then(Value::as_str), Some(sha.as_str()));
        apply_spend(&after);

        // The same text dropped again in the same file state asks nothing more: the bound holds.
        std::fs::write(&findings, format!("{}\n{}\n", row(1), row(2))).unwrap();
        let (notes, after) = run_deliver(sid);
        assert!(notes.is_empty(), "second stale row drops too: {notes:?}");
        assert_eq!(forget_count(&after), 0, "same text and file state forgets once only: {after:?}");
        apply_spend(&after);

        // The named file's state moved: a new drop forgets again, so the re-ask can happen.
        std::fs::write(&other, b"fn other() { changed(); }\n").unwrap();
        touch(&other, 200);
        std::fs::write(&findings, format!("{}\n{}\n{}\n", row(1), row(2), row(3))).unwrap();
        let (notes, after) = run_deliver(sid);
        assert!(notes.is_empty(), "third stale row drops too: {notes:?}");
        assert_eq!(forget_count(&after), 1, "a new file state earns one more forget: {after:?}");
        apply_spend(&after);

        // The staged forget reaches the worker: the cached verdict of that text and its judged marker are gone,
        // so the next ask of the same bytes runs the checker once more; another text's verdict stays.
        let (tx, _rx) = channel::<Msg>();
        let mut state = WorkerState {
            pending: BTreeMap::new(),
            gates: HashMap::new(),
            checked: HashMap::new(),
            resting: HashMap::new(),
            stopped: HashMap::new(),
            lost: HashMap::new(),
            content_checked: ContentCache::new(CHECKED_CACHE_CAP, CONTENT_CACHE_MAX_BYTES),
            unchecked_until: HashMap::new(),
            clippy: HashMap::new(),
            clippy_checked: HashMap::new(),
            clippy_content_checked: ContentCache::new(CHECKED_CACHE_CAP, CONTENT_CACHE_MAX_BYTES),
            clippy_answers: VecDeque::new(),
            tx,
        };
        let verdict = || CachedVerdict {
            since: SystemTime::UNIX_EPOCH + Duration::from_secs(1),
            findings: vec![("other.rs".to_string(), 3, "error E0425: cannot find function broken".to_string())],
            hints: Vec::new(),
        };
        let ckey = (command.to_string(), edited.clone(), sha.clone());
        state.content_checked.insert(ckey.clone(), verdict(), 128);
        state.checked.insert((command.to_string(), edited.clone()), (SystemTime::UNIX_EPOCH, 10));
        let other_sha = "f".repeat(64);
        state.content_checked.insert((command.to_string(), edited.clone(), other_sha.clone()), verdict(), 128);

        forget_cached(&mut state, command, &edited, &sha);
        assert!(state.content_checked.get(&ckey).is_none(), "the dropped row's verdict must be forgotten");
        assert!(!state.checked.contains_key(&(command.to_string(), edited.clone())), "its judged marker goes with it");
        assert!(
            state.content_checked.get(&(command.to_string(), edited.clone(), other_sha)).is_some(),
            "another text's verdict stays"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: false-green: a check thread panic that leaks its slot wedges the seat's gate and leaves later edits unchecked.
    #[test]
    fn freed_slot_returns_when_check_thread_panics() {
        let (tx, rx) = channel::<Msg>();
        let gate = Arc::new(Gate::new(1));
        assert!(gate.try_take());
        let g = Arc::clone(&gate);
        let h = std::thread::spawn(move || {
            run_in_slot("Panic-Seat".into(), g, tx, || panic!("simulated check panic"));
        });
        assert!(h.join().is_err(), "closure panic must unwind the check thread");
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Msg::Freed { seat, gate: freed }) => {
                assert_eq!(seat, "Panic-Seat");
                freed.release();
            }
            other => panic!("panicking check thread must still send Msg::Freed, got {}", other.is_ok()),
        }
        assert_eq!(gate.running.load(Ordering::SeqCst), 0);
        assert!(gate.try_take(), "slot must be reusable after a check thread panic");

        // Closed worker channel fallback: gate still releases directly on unwind.
        let (tx2, rx2) = channel::<Msg>();
        drop(rx2);
        let g2 = Arc::clone(&gate);
        let h2 = std::thread::spawn(move || {
            run_in_slot("Panic-Seat".into(), g2, tx2, || panic!("simulated panic on shutdown"));
        });
        assert!(h2.join().is_err());
        assert_eq!(gate.running.load(Ordering::SeqCst), 0, "closed channel fallback must still release gate");
        assert!(gate.try_take());
        gate.release();
    }

    fn idle_state(tx: Sender<Msg>) -> WorkerState {
        WorkerState {
            pending: BTreeMap::new(),
            gates: HashMap::new(),
            checked: HashMap::new(),
            resting: HashMap::new(),
            stopped: HashMap::new(),
            lost: HashMap::new(),
            content_checked: ContentCache::new(CHECKED_CACHE_CAP, CONTENT_CACHE_MAX_BYTES),
            unchecked_until: HashMap::new(),
            clippy: HashMap::new(),
            clippy_checked: HashMap::new(),
            clippy_content_checked: ContentCache::new(CHECKED_CACHE_CAP, CONTENT_CACHE_MAX_BYTES),
            clippy_answers: VecDeque::new(),
            tx,
        }
    }

    fn snap_in(dir: &Path) -> Snap {
        Snap {
            suite_hinted: false,
            seat: "seat-a".into(),
            global_dir: dir.to_path_buf(),
            sd: dir.join("sd"),
            environ: Arc::new(BTreeMap::new()),
            knobs: Knobs {
                command: "true {file}".into(),
                suite_hint: String::new(),
                exts: Vec::new(),
                quiet: Duration::from_millis(1),
                timeout: Duration::from_secs(5),
                max_running: 1,
                ask_again: Duration::from_millis(1),
                ask_again_max: 8,
                sweep_age_s: 86_400.0,
                rest: Duration::from_secs(3600),
                wait_max: 60,
                final_gaps: BTreeSet::new(),
                once_more_gaps: BTreeSet::new(),
                check_slice: String::new(),
                check_slice_policy: fleetd_infra::child::CheckSlicePolicy::from_options(None, None, None, None),
                clippy: None,
                hint_kinds: BTreeSet::new(),
                skip_roots: Vec::new(),
                sweep_max: 100,
            },
            mix: fleetd_seats::toolmix::Knobs::new(None, None, None),
            content_sha256: None,
            swept: false,
            known: now_epoch(),
        }
    }

    /// danger: stuck: a sweep's many files held an agent's own edits from their check for a quarter of an hour
    #[test]
    fn an_edited_file_takes_a_free_slot_before_swept_files() {
        let (tx, _rx) = channel::<Msg>();
        let mut state = idle_state(tx);
        let dir = PathBuf::from("/nowhere");
        let began = Instant::now();
        for (path, swept, after_ms) in [("swept-late.rs", true, 2), ("edited.rs", false, 3), ("swept-early.rs", true, 1)] {
            let key = Key { global_dir: dir.clone(), session: "s".into(), path: path.into() };
            let mut snap = snap_in(&dir);
            snap.swept = swept;
            let queued = Some(began + Duration::from_millis(after_ms));
            let waiting = Pending { mtime: SystemTime::now(), len: 1, not_before: began, forced: false, attempts: Attempts::default(), queued, snap };
            state.pending.insert(key, waiting);
        }
        let turn: Vec<String> = in_turn(&state, |_| true).into_iter().map(|k| k.path).collect();
        assert_eq!(turn, ["edited.rs", "swept-early.rs", "swept-late.rs"]);
    }

    /// danger: false-green: one question about many files calls a file clean whose text changed after it was put
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_changed_after_a_question_about_many_is_asked_again_and_never_clean() {
        let (tx, rx) = channel::<Msg>();
        let mut state = idle_state(tx);
        let dir = std::env::temp_dir().join(format!("g5-ec-many-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        // The checker read other bytes of b, c changed on the disk meanwhile, d has an error, and it says nothing of e.
        let command = "echo asked >> asks; set -- {files}; for f; do case $f in \
            */a.rs) s=$(sha256sum $f | cut -d' ' -f1); r=0;; */b.rs) s=0000; r=0;; */c.rs) echo '// more' >> $f; s=-; r=0;; \
            */d.rs) echo \"$f:1:1 error E0425: no x\"; s=-; r=1;; *) continue;; esac; echo \"file-checked: exit=$r sha256=$s path=$f\"; done; exit 1";
        for name in ["a", "b", "c", "d", "e"] {
            let path = dir.join(format!("{name}.rs"));
            std::fs::write(&path, format!("fn {name}() {{}}\n")).unwrap();
            let meta = std::fs::metadata(&path).unwrap();
            let mut snap = snap_in(&dir);
            (snap.knobs.command, snap.swept) = (command.into(), true);
            let key = Key { global_dir: dir.clone(), session: "s".into(), path: path.to_string_lossy().into_owned() };
            state.pending.insert(key, Pending { mtime: meta.modified().unwrap(), len: meta.len(), not_before: Instant::now(), forced: false, attempts: Attempts::default(), queued: None, snap });
        }
        let first = in_turn(&state, |_| true).remove(0);
        fire(&mut state, &first);
        assert!(state.pending.is_empty(), "all go out in one question");
        let name = |path: &Path| path.file_stem().unwrap().to_string_lossy().into_owned();
        let (mut clean, mut errors, mut anew, mut alone) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        loop {
            match rx.recv_timeout(Duration::from_secs(30)).expect("the run ends") {
                Msg::CacheVerdict { path, verdict, .. } if verdict.findings.is_empty() => clean.push(name(&path)),
                Msg::CacheVerdict { path, .. } => errors.push(name(&path)),
                Msg::Schedule { key, .. } => anew.push(name(Path::new(&key.path))),
                Msg::Done { path, again: Some(again), .. } if again.1.alone => alone.push(name(&path)),
                Msg::Freed { .. } => break,
                _ => {}
            }
        }
        assert_eq!((clean, errors, anew, alone), (vec!["a".into()], vec!["d".into()], vec!["b".into(), "c".into()], vec!["e".into()]));
        assert_eq!(std::fs::read_to_string(dir.join("asks")).unwrap(), "asked\n", "one question");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: waited editcheck retries re-read and re-hash the edited file on every busy-gate or cooldown tick
    #[cfg(target_os = "linux")]
    #[test]
    fn editcheck_wait_retries_reuse_sha256_without_rereading_file() {
        let nanos = SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("g5-editcheck-wait-rchar-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let file = dir.join("big.rs");
        let body = format!("fn big() {{\n{}\n}}\n", "    let _x = 1;\n".repeat(16_000));
        assert!(body.len() > 240_000, "fixture must be > 240 KiB, got {}", body.len());
        std::fs::write(&file, &body).unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        let (mtime, len) = (meta.modified().unwrap(), meta.len());

        let (tx, _rx) = channel::<Msg>();
        let mut state = idle_state(tx);
        let gate = Arc::new(Gate::new(1));
        assert!(gate.try_take(), "occupy sole gate slot so fire() defers via Pending::wait");
        state.gates.insert("seat-a".into(), Arc::clone(&gate));

        let key = Key {
            global_dir: dir.clone(),
            session: "sess-a".into(),
            path: file.to_string_lossy().into_owned(),
        };
        let snap = snap_in(&dir);
        state.pending.insert(
            key.clone(),
            Pending {
                mtime,
                len,
                not_before: Instant::now(),
                forced: false,
                attempts: Attempts::default(),
                queued: None,
                snap,
            },
        );

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..6 {
            fire(&mut state, &key);
        }
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        gate.release();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            delta < (body.len() as u64) + 64 * 1024,
            "6 busy-gate wait retries over {}-byte file read {delta} B (expected 1 read < {} B)",
            body.len(),
            body.len() + 64 * 1024
        );
    }

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=fixture", "-c", "user.email=fixture@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn wait_until(bound: Duration, mut ready: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + bound;
        let (_tx, rx) = channel::<()>();
        loop {
            if ready() {
                return true;
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let _ = rx.recv_timeout(left.min(Duration::from_millis(20)));
        }
    }

    /// danger: false-green: a `new_only` shell sweep gated `from..head` committed files on `lately()`, dropping
    /// files whose ctime preceded the prior sweep before overwriting `head`, so turn-end `Stop` never saw them.
    #[test]
    fn new_only_sweep_keeps_committed_files_even_when_ctime_precedes_last_sweep() {
        let dir = std::env::temp_dir().join(format!("g5-ec-sweep-commit-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("base.rs"), "fn base() {}\n").unwrap();
        git_in(&repo, &["init", "-q"]);
        git_in(&repo, &["add", "-A"]);
        git_in(&repo, &["commit", "-q", "-m", "base"]);
        let base_sha = git_in(&repo, &["rev-parse", "HEAD"]);

        let committed = repo.join("committed.rs");
        std::fs::write(&committed, "fn committed() {}\n").unwrap();
        git_in(&repo, &["add", "-A"]);
        git_in(&repo, &["commit", "-q", "-m", "add committed"]);
        let repo = std::fs::canonicalize(&repo).unwrap();

        // Prior baseline records `base_sha` at a timestamp ahead of `committed.rs`'s ctime, modeling a file edited
        // >1s before the prior sweep and later committed during a shell call.
        let sweep_dir = global.join(".state").join(SWEEP_DIR);
        std::fs::create_dir_all(&sweep_dir).unwrap();
        let base_path = sweep_dir.join(format!("{}.json", fleetd_infra::crypto::sha256_hex(repo.to_string_lossy().as_bytes())));
        let prior_doc = serde_json::json!({"head": base_sha, "at": now_epoch() + 60.0});
        std::fs::write(&base_path, format!("{prior_doc}\n")).unwrap();

        let log = dir.join("runs.log");
        let sid = "s-ec-sweep-commit-new-only";
        let mut snap = snap_in(&global);
        snap.seat = "Sweep-Commit-Seat".into();
        snap.sd = session_dir(&global, sid);
        snap.swept = true;
        snap.knobs.command = format!("printf '%s\\n' \"{{file}}\" >> '{}'", log.display());
        snap.knobs.exts = vec!["rs".into()];
        snap.knobs.ask_again_max = 0;
        snap.knobs.wait_max = 0;

        let mut swept = BTreeSet::new();
        sweep_root(&global, &repo, sid, &snap, 100, true, true, &mut swept);
        let mut stop_payload = Map::new();
        stop_payload.insert("session_id".into(), Value::from(sid));
        flush(&global, &stop_payload);

        let ran = wait_until(Duration::from_secs(2), || {
            std::fs::read_to_string(&log).unwrap_or_default().contains("committed.rs")
        });
        let seen = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ran, "new_only sweep must still schedule committed files in from..head; log={seen:?}");
    }

    /// danger: lost-data: the sweep's per-checkout `git status` cache (goal/12) must serve a quiet burst
    /// from the held answer — one spawn for two sweeps — and must still see a write that lands between them,
    /// or a stale answer quietly drops the file from every check.
    #[test]
    fn sweep_status_cache_serves_a_quiet_burst_and_sees_a_new_write() {
        let dir = std::env::temp_dir().join(format!("g5-ec-sweep-status-cache-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("base.rs"), "fn base() {}\n").unwrap();
        git_in(&repo, &["init", "-q"]);
        git_in(&repo, &["add", "-A"]);
        git_in(&repo, &["commit", "-q", "-m", "base"]);
        let repo = std::fs::canonicalize(&repo).unwrap();

        let log = dir.join("runs.log");
        let sid = "s-ec-sweep-status-cache";
        let mut snap = snap_in(&global);
        snap.seat = "Sweep-Status-Seat".into();
        snap.sd = session_dir(&global, sid);
        snap.swept = true;
        snap.knobs.command = format!("printf '%s\\n' \"{{file}}\" >> '{}'", log.display());
        snap.knobs.exts = vec!["rs".into()];
        snap.knobs.max_running = 4;
        snap.knobs.ask_again_max = 0;
        snap.knobs.wait_max = 0;

        std::fs::write(repo.join("first.rs"), "fn first() {}\n").unwrap();
        let horizon = |repo: &Path| {
            SWEEP_STATUS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(repo)
                .map(|entry| (entry.changed_after_ns, entry.out.to_string()))
        };

        let mut swept = BTreeSet::new();
        sweep_root(&global, &repo, sid, &snap, 100, true, false, &mut swept);
        let first = horizon(&repo).expect("the first sweep fills the status cache");
        assert!(first.1.contains("first.rs"), "held answer must name the dirty file: {:?}", first.1);

        // A second forced sweep on the untouched worktree: a fresh spawn would re-store a later horizon.
        let mut swept = BTreeSet::new();
        sweep_root(&global, &repo, sid, &snap, 100, true, false, &mut swept);
        let second = horizon(&repo).expect("the cache entry survives the second sweep");
        assert_eq!(first.0, second.0, "a quiet burst must reuse the held status, not respawn");
        assert_eq!(first.1, second.1);

        // A write between sweeps is exactly what the horizon exists to see.
        std::fs::write(repo.join("second.rs"), "fn second() {}\n").unwrap();
        let mut swept = BTreeSet::new();
        sweep_root(&global, &repo, sid, &snap, 100, true, false, &mut swept);
        let third = horizon(&repo).expect("the cache entry survives the third sweep");
        assert!(third.0 > first.0, "a worktree write must force a fresh status");
        assert!(third.1.contains("second.rs"), "the fresh answer must name the new file: {:?}", third.1);

        let mut stop_payload = Map::new();
        stop_payload.insert("session_id".into(), Value::from(sid));
        flush(&global, &stop_payload);
        let ran = wait_until(Duration::from_secs(2), || {
            std::fs::read_to_string(&log).unwrap_or_default().contains("second.rs")
        });
        let seen = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ran, "the post-write sweep must schedule the new file; log={seen:?}");
    }

    /// danger: false-green: a helper's cwd is its seat dir rather than its claimed checkout; if a shell sweep is
    /// skipped by the 20s interval or a full line, turn-end `sweep(..., true)` must still sweep `EDITED` checkouts.
    #[test]
    fn turn_end_sweep_also_sweeps_edited_checkouts_outside_cwd() {
        let dir = std::env::temp_dir().join(format!("g5-ec-sweep-edited-stop-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let seat_dir = dir.join("seat");
        let wt = dir.join("wt");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&seat_dir).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join("a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(wt.join("b.rs"), "fn b() {}\n").unwrap();
        git_in(&wt, &["init", "-q"]);
        git_in(&wt, &["add", "-A"]);
        git_in(&wt, &["commit", "-q", "-m", "base"]);
        let head_sha = git_in(&wt, &["rev-parse", "HEAD"]);
        let wt = std::fs::canonicalize(&wt).unwrap();

        let log = dir.join("runs.log");
        let mut settings = BTreeMap::new();
        settings.insert("edit_check.command".into(), serde_json::json!(format!("printf '%s\\n' \"{{file}}\" >> '{}'", log.display())));
        settings.insert("edit_check.extensions".into(), serde_json::json!(["rs"]));
        settings.insert("edit_check.quiet_s".into(), serde_json::json!(0.01));
        settings.insert("edit_check.max_running".into(), serde_json::json!(2));
        settings.insert("edit_check.timeout_s".into(), serde_json::json!(10.0));
        settings.insert("edit_check.ask_again_max".into(), serde_json::json!(0));
        settings.insert("edit_check.wait_max".into(), serde_json::json!(0));
        settings.insert("fleetd.check_slice".into(), serde_json::json!(""));

        let mut environ = BTreeMap::new();
        environ.insert("FLEET_CHAT_NAME".into(), "Sweep-Helper-Stop-Seat".into());
        environ.insert("PWD".into(), seat_dir.to_string_lossy().into_owned());

        let sid = "s-ec-sweep-edited-stop";
        let file_a = wt.join("a.rs");
        std::fs::write(&file_a, "fn a() { 1; }\n").unwrap();
        let mut write_payload = Map::new();
        write_payload.insert("session_id".into(), Value::from(sid));
        write_payload.insert("cwd".into(), Value::from(seat_dir.to_string_lossy().into_owned()));
        write_payload.insert("tool_name".into(), Value::from("Write"));
        write_payload.insert("tool_input".into(), serde_json::json!({"file_path": file_a.to_string_lossy()}));
        observe(&global, &global, &settings, &environ, &write_payload);
        assert!(
            wait_until(Duration::from_secs(3), || {
                std::fs::read_to_string(&log).unwrap_or_default().contains("a.rs")
            }),
            "initial edit-tool write must run and record EDITED"
        );

        // Simulate a recent sweep baseline (<20s ago) that would throttle a non-forced shell sweep.
        let sweep_dir = global.join(".state").join(SWEEP_DIR);
        std::fs::create_dir_all(&sweep_dir).unwrap();
        let base_path = sweep_dir.join(format!("{}.json", fleetd_infra::crypto::sha256_hex(wt.to_string_lossy().as_bytes())));
        std::fs::write(&base_path, format!("{}\n", serde_json::json!({"head": head_sha, "at": now_epoch()}))).unwrap();

        // A shell script modifies b.rs inside the edited worktree while cwd/PWD remain at seat_dir.
        std::fs::write(wt.join("b.rs"), "fn b() { 2; }\n").unwrap();
        let mut stop_payload = Map::new();
        stop_payload.insert("session_id".into(), Value::from(sid));
        stop_payload.insert("cwd".into(), Value::from(seat_dir.to_string_lossy().into_owned()));
        sweep(&global, &global, &settings, &environ, &stop_payload, true);
        flush(&global, &stop_payload);

        let ran = wait_until(Duration::from_secs(2), || {
            std::fs::read_to_string(&log).unwrap_or_default().contains("b.rs")
        });
        let seen = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ran, "turn-end sweep must also sweep EDITED checkouts outside cwd/PWD; log={seen:?}");
    }

    /// danger: stuck: a single panic or dead worker in `sweep_edited` previously left its `OnceLock` sender
    /// permanently disconnected, killing host-wide shell sweeps until daemon restart.
    #[test]
    fn sweep_line_survives_worker_panic_and_respawns_after_disconnect() {
        type Job = (bool, Sender<&'static str>);
        fn run_job((should_panic, done): Job) {
            if should_panic {
                panic!("simulated sweep panic");
            }
            let _ = done.send("ok");
        }

        let line = SweepLine::new(run_job);
        let (tx1, _rx1) = channel();
        let (tx2, rx2) = channel();
        line.enqueue((true, tx1));
        line.enqueue((false, tx2));
        assert_eq!(
            rx2.recv_timeout(Duration::from_secs(2)),
            Ok("ok"),
            "worker must stay alive after a panicking job"
        );

        let (dead_tx, dead_rx) = std::sync::mpsc::sync_channel::<Job>(1);
        drop(dead_rx);
        *line.tx.lock().unwrap() = Some(dead_tx);
        let (tx3, rx3) = channel();
        line.enqueue((false, tx3));
        assert_eq!(
            rx3.recv_timeout(Duration::from_secs(2)),
            Ok("ok"),
            "disconnected sender must respawn worker and run the job"
        );
    }
}
