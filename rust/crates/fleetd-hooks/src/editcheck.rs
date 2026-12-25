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
//! (`clippy_elsewhere`); a row of runs that settle nothing is the incident `edit-clippy-blind`.
//!
//! Counting: `.state/editcheck.json` keeps per-seat `ran`/`reported`/`unchecked`/`skipped`/`elsewhere`; the seat-tools mix
//! gains a fifth bucket column `auto` (fleetd_seats::toolmix `note_check`) so fleet's own runs never read as the
//! seat's pa calls. Old four-column rows still read (auto reads 0). Everything is fail-open.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock};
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
pub const FINAL_GAPS_KEY: &str = "edit_check.final_gaps";
pub const ONCE_MORE_GAPS_KEY: &str = "edit_check.once_more_gaps";
pub const CLIPPY_KEY: &str = "edit_check.clippy";
pub const CLIPPY_COMMAND_KEY: &str = "edit_check.clippy_command";
pub const CLIPPY_ARGS_KEY: &str = "edit_check.clippy_args";
pub const CLIPPY_TIMEOUT_KEY: &str = "edit_check.clippy_timeout_s";
pub const HINT_KINDS_KEY: &str = "edit_check.hint_kinds";
pub const SKIP_ROOTS_KEY: &str = "edit_check.skip_roots";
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
const CHECKED_CACHE_CAP: usize = 1024;
/// Maximum file size hashed for the content-SHA-256 cache; larger or unreadable files fail open without content caching.
const CONTENT_HASH_MAX_BYTES: u64 = 8 << 20;
/// Bounded heap-byte cap across cached verdicts in `content_checked` and `clippy_content_checked`.
const CONTENT_CACHE_MAX_BYTES: usize = 4 << 20;
/// Bounded map of `(command, workspace_root) -> cooldown_until` after an `unchecked` outcome (exit != 0 with no findings or timeout).
const COOLDOWN_CAP: usize = 256;
/// The most characters of a run's reason kept in a `not_checked` row.
const REASON_MAX: usize = 200;
/// Bounded map of per-seat concurrency gates (evicts idle entries past this cap).
const GATES_CAP: usize = 256;
/// Cooldown after a workspace's checker returns `unchecked`, preventing repeat heavy spawns while a workspace checker is warming or broken.
const UNCHECKED_COOLDOWN: Duration = Duration::from_secs(60);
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

static SEQ: AtomicU64 = AtomicU64::new(1);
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
    exts: Vec<String>,
    quiet: Duration,
    max_running: usize,
    timeout: Duration,
    ask_again: Duration,
    /// How often one edit of a file is put off or asked again; 0 asks once.
    ask_again_max: u32,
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
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    global_dir: PathBuf,
    session: String,
    path: String,
}

#[derive(Clone, Copy, Default)]
struct Attempts {
    /// How often this state of the file was put off or asked already; a new edit starts at 0.
    asks: u32,
    /// How often the command has already run for this state of the file (0 on the first run, then 1, 2, …).
    runs: u32,
}

struct Pending {
    mtime: SystemTime,
    len: u64,
    not_before: Instant,
    /// A Stop-flushed entry runs at once and does not wait out another quiet window on an mtime mismatch.
    forced: bool,
    attempts: Attempts,
    snap: Snap,
}

impl Pending {
    /// Come back to the same bytes at `not_before`, or give up (false) once the asks are spent. A newer edit
    /// already waiting keeps its place.
    fn later(state: &mut WorkerState, key: Key, mtime: SystemTime, len: u64, not_before: Instant, attempts: Attempts, snap: Snap) -> bool {
        if attempts.asks >= snap.knobs.ask_again_max {
            return false;
        }
        let next = Attempts { asks: attempts.asks + 1, runs: attempts.runs };
        state.pending.entry(key).or_insert(Pending { mtime, len, not_before, forced: false, attempts: next, snap });
        true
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
    /// `again` carries what a run that said "not yet" (exit 2, no finding) needs to be asked once more.
    Done { command: String, path: PathBuf, mtime: SystemTime, len: u64, root: PathBuf, unchecked: bool, again: Option<Box<(Key, Attempts, Snap)>> },
    /// A checkout's Clippy run ended: its slot frees, and `files` (each at the state it was asked for) are cached as
    /// judged unless the run was not checked. `snap` rides along so `clippy_ran` is bumped only after the cache writes
    /// have landed on the worker actor (preventing callers observing `clippy_ran == 1` from mutating the file before
    /// `file_matches_meta` and `clippy_content_checked` finish).
    ClippyDone {
        root: PathBuf,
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

fn run(rx: Receiver<Msg>, tx: Sender<Msg>) {
    let mut state = WorkerState {
        pending: BTreeMap::new(),
        gates: HashMap::new(),
        checked: HashMap::new(),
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
        let due: Vec<Key> = state
            .pending
            .iter()
            .filter(|(_, p)| p.not_before <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for key in due {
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
            Ok(Msg::Schedule { key, mtime, len, snap }) => {
                state.pending.insert(
                    key,
                    Pending { mtime, len, not_before: Instant::now() + snap.knobs.quiet, forced: false, attempts: Attempts::default(), snap: *snap },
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
            Ok(Msg::Done { command, path, mtime, len, root, unchecked, again }) => {
                if let Some(again) = again.filter(|_| file_matches_meta(&path, mtime, len)) {
                    let (key, attempts, snap) = *again;
                    let not_before = Instant::now() + snap.knobs.ask_again;
                    Pending::later(&mut state, key, mtime, len, not_before, attempts, snap);
                }
                if unchecked {
                    let now = Instant::now();
                    if state.unchecked_until.len() >= COOLDOWN_CAP {
                        state.unchecked_until.retain(|_, until| *until > now);
                        if state.unchecked_until.len() >= COOLDOWN_CAP {
                            state.unchecked_until.clear();
                        }
                    }
                    state.unchecked_until.insert((command, root), now + UNCHECKED_COOLDOWN);
                } else {
                    state.unchecked_until.remove(&(command.clone(), root));
                    if state.checked.len() >= CHECKED_CACHE_CAP {
                        state.checked.clear();
                    }
                    state.checked.insert((command, path), (mtime, len));
                }
            }
            Ok(Msg::ClippyDone { root, clippy_key, files, clean_hashes, end, snap }) => {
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

/// One due entry: still quiet? unchanged since last verdict? workspace cooled down? gate open? Then the check itself
/// runs on its own thread so one slow command never holds the worker (or the seat's other files) hostage.
fn fire(state: &mut WorkerState, key: &Key) {
    let Some(p) = state.pending.remove(key) else { return };
    let path = PathBuf::from(&key.path);
    let (mtime, len) = match std::fs::metadata(&path).and_then(|m| Ok((m.modified()?, m.len()))) {
        Ok((mtime, len)) if !p.forced && (mtime != p.mtime || len != p.len) => {
            // Touched since it was scheduled (an edit the hook never saw, or a rewrite): the quiet window restarts.
            state.pending.insert(key.clone(), Pending { mtime, len, not_before: Instant::now() + p.snap.knobs.quiet, forced: false, attempts: Attempts::default(), snap: p.snap });
            return;
        }
        Ok(pair) => pair,
        // Deleted before its check: nothing to check, nothing to count.
        Err(_) => return,
    };
    // A file to be asked again that changed since is its new edit's to check, seen by the hook or not.
    if p.attempts.asks > 0 && (mtime != p.mtime || len != p.len) {
        return;
    }
    // Reuse the SHA-256 already computed on asks == 0 when retrying the same unchanged (mtime, len) file.
    let mut cached_sha: Option<Option<String>> = (p.attempts.asks > 0)
        .then(|| p.snap.content_sha256.clone())
        .filter(Option::is_some);
    let mut get_sha = || -> Option<String> {
        cached_sha.get_or_insert_with(|| file_sha256_for_meta(&path, mtime, len)).clone()
    };
    if p.snap.knobs.clippy.is_some() && p.attempts.asks == 0 {
        clippy_request(state, &p.snap, &path, mtime, len, &mut get_sha);
    }
    if p.snap.knobs.command.is_empty() {
        return;
    }
    let command = if p.snap.knobs.command == AUTO_COMMAND {
        let Some(command) = auto_command(&path, p.snap.environ.get("PATH").map(String::as_str)) else {
            return;
        };
        command
    } else {
        p.snap.knobs.command.clone()
    };
    let check_key = (command.clone(), path.clone());
    if state.checked.get(&check_key) == Some(&(mtime, len)) {
        return;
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
            if !cached.findings.is_empty() {
                append_findings(&p.snap.sd, &cached.findings, &path, Some(hash.as_str()));
                record_checked(&p.snap.global_dir, &p.snap.seat, &path, Some(hash.as_str()), "errors", None, None);
                bump(&p.snap, "cache_hit");
                bump(&p.snap, "reported");
            } else {
                let seen = load_hint_seen(&p.snap.sd);
                let chosen = pick_hint(&cached.hints, &path, &root, &p.snap.knobs.hint_kinds, &seen);
                if let Some(ref h) = chosen {
                    append_hint(&p.snap.sd, &p.snap.seat, h, Some(hash.as_str()), line_at(&path, h.1).as_deref());
                }
                record_checked(
                    &p.snap.global_dir,
                    &p.snap.seat,
                    &path,
                    Some(hash.as_str()),
                    "clean",
                    chosen.as_ref().map(|h| h.2.as_str()),
                    None,
                );
                bump(&p.snap, "cache_hit");
            }
            return;
        }
    }
    let cooldown_key = (command.clone(), root.clone());
    // The cooldown holds back new edits; a file already asked has its own clock and count.
    let cooling = state.unchecked_until.get(&cooldown_key).copied().filter(|until| p.attempts.asks == 0 && Instant::now() < *until);
    if let Some(until) = cooling {
        let snap = p.snap.clone();
        if !Pending::later(state, key.clone(), mtime, len, until, p.attempts, p.snap) {
            bump(&snap, "skipped");
        }
        return;
    }
    if state.gates.len() >= GATES_CAP && !state.gates.contains_key(&p.snap.seat) {
        state.gates.retain(|_, g| g.running.load(Ordering::SeqCst) > 0);
    }
    let gate = Arc::clone(
        state
            .gates
            .entry(p.snap.seat.clone())
            .or_insert_with(|| Arc::new(Gate::new(p.snap.knobs.max_running))),
    );
    if !gate.try_take() {
        let snap = p.snap.clone();
        let not_before = Instant::now() + snap.knobs.ask_again;
        if !Pending::later(state, key.clone(), mtime, len, not_before, p.attempts, p.snap) {
            bump(&snap, "skipped");
        }
        return;
    }
    let snap = p.snap;
    let mut run_snap = snap.clone();
    run_snap.knobs.command = command;
    run_snap.content_sha256 = sha256;
    let run_gate = Arc::clone(&gate);
    let run_tx = state.tx.clone();
    let path2 = path.clone();
    let (key, attempts) = (key.clone(), p.attempts);
    match std::thread::Builder::new().name("editcheck-run".into()).spawn(move || {
        fleetd_infra::dutyio::fold("editcheck-run", || run_check(&run_snap, key, attempts, &path2, mtime, len, root, &run_tx));
        run_gate.release();
    }) {
        Ok(_) => {}
        Err(_) => {
            gate.release();
            bump(&snap, "skipped");
        }
    }
}

/// The check itself: `sh -c` the command with `{ask}` and `{file}` expanded, the seat's environment, `timeout_s` bound,
/// output parsed for `file:line[:col]` errors. Runs through `fleetd_infra::child::capped_in_slice` under
/// `fleetd.check_slice` so timeouts kill the whole control group/process group and check I/O bills to check children
/// instead of the resident. Enqueues [`Msg::Done`] before updating counters so any observer waiting on counters sees
/// the cache/cooldown state deterministically ahead of follow-ups.
#[allow(clippy::too_many_arguments)]
fn run_check(snap: &Snap, key: Key, attempts: Attempts, path: &Path, mtime: SystemTime, len: u64, root: PathBuf, tx: &Sender<Msg>) {
    let file = path.to_string_lossy().into_owned();
    let cmd = snap
        .knobs
        .command
        .replace("{ask}", &attempts.runs.to_string())
        .replace("{file}", &file);
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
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
    let next_attempts = Attempts { asks: attempts.asks, runs: attempts.runs + 1 };
    let send_done = |unchecked: bool, again: bool| {
        let _ = tx.send(Msg::Done {
            command: snap.knobs.command.clone(),
            path: path.to_path_buf(),
            mtime,
            len,
            root: root.clone(),
            unchecked,
            again: again.then(|| Box::new((key.clone(), next_attempts, snap.clone()))),
        });
    };
    let ran = match fleetd_infra::child::capped_in_slice(std::ffi::OsStr::new("sh"), &args, &opts) {
        Ok(ran) => ran,
        Err(e) => {
            note_check(snap, "command", false, || format!("the command did not run: {e:?}"));
            let why = format!("the command did not run: {e:?}");
            record_checked(&snap.global_dir, &snap.seat, path, snap.content_sha256.as_deref(), "not_checked", None, Some(&why));
            send_done(true, false);
            bump(snap, "unchecked");
            return;
        }
    };
    let mut text = ran.out_text();
    text.push('\n');
    text.push_str(&ran.err_text());
    let (findings, hints) = parse_output(&text);
    let answered = findings.iter().any(|(file, _, _)| names_file(file, path, &root));
    let settled = ran.code() == Some(0) || answered;
    // A cancelled run is no run at all: it answers for nothing and settles nothing.
    if ran.code() != Some(130) {
        note_check(snap, "command", settled, || match findings.first() {
            Some((file, line, msg)) => format!("{file}:{line}: {msg}"),
            None => {
                let said = text.lines().map(str::trim).find(|l| !l.is_empty());
                format!("exit {:?}: {}", ran.code(), said.unwrap_or("no output"))
            }
        });
    }
    if !settled && !findings.is_empty() && ran.code() == Some(101) {
        bump(snap, "elsewhere");
    }
    if findings.is_empty() {
        // Exit 2 is the checker's own "not checked"; a timeout or an unparseable failure reads the same to the seat.
        let unchecked = ran.code() != Some(0);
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
                &snap.global_dir,
                &snap.seat,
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
                    verdict: CachedVerdict { findings: Vec::new(), hints: hints.iter().take(NOTE_MAX).cloned().collect() },
                });
            }
        } else {
            let why = not_checked_reason(&text, ran.code());
            record_checked(&snap.global_dir, &snap.seat, path, snap.content_sha256.as_deref(), "not_checked", None, Some(&why));
        }
        // Exit 2 is "not yet" unless the checker named a final gap (or a once-more gap after its retry).
        let stop_asking = output_has_gap(&text, &snap.knobs.final_gaps)
            || (attempts.runs >= 1 && output_has_gap(&text, &snap.knobs.once_more_gaps));
        send_done(unchecked, ran.code() == Some(2) && !stop_asking);
        bump(snap, "ran");
        if unchecked {
            bump(snap, "unchecked");
        }
        return;
    }
    let still_same = file_matches_meta(path, mtime, len);
    let ledger_outcome = if answered {
        "errors"
    } else if ran.code() == Some(0) {
        "clean"
    } else {
        "not_checked"
    };
    let why = (ledger_outcome == "not_checked").then(|| not_checked_reason(&text, ran.code()));
    record_checked(&snap.global_dir, &snap.seat, path, snap.content_sha256.as_deref(), ledger_outcome, None, why.as_deref());
    if still_same {
        append_findings(&snap.sd, &findings, path, snap.content_sha256.as_deref());
        if let Some(sha256) = snap.content_sha256.as_ref() {
            let _ = tx.send(Msg::CacheVerdict {
                command: snap.knobs.command.clone(),
                path: path.to_path_buf(),
                sha256: sha256.clone(),
                verdict: CachedVerdict {
                    findings: findings.iter().take(NOTE_MAX * 4).cloned().collect(),
                    hints: Vec::new(),
                },
            });
        }
    }
    send_done(false, false);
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
            let end = run_clippy(&job, &clippy_key, manifest, &judged, &mut clean_hashes);
            let _ = tx.send(Msg::ClippyDone { root: root2, clippy_key, files, clean_hashes, end, snap: Box::new(job.snap) });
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
    // push of the same question took its place) is no run at all.
    let crate_dir = manifest.parent().unwrap_or(&job.root);
    let inside = diags.iter().any(|(file, _, _)| in_crate(file, &job.root, crate_dir));
    let settled = ok || inside;
    if settled || (again.is_none() && ran.code() != Some(130)) {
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
                        .push((path.to_string_lossy().into_owned(), *line, msg.clone()));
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
    for ((sd, edited, sha256), found) in &by_file {
        append_findings(sd, found, edited, *sha256);
    }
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
    for line in text.lines() {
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
    let named: Vec<&str> = lines.clone().filter(|l| l.starts_with("gap:") || l.starts_with("reason:")).collect();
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
    global_dir: &Path,
    seat: &str,
    path: &Path,
    sha256: Option<&str>,
    outcome: &str,
    hint_kind: Option<&str>,
    reason: Option<&str>,
) {
    record_checked_at(
        global_dir,
        seat,
        path,
        sha256,
        outcome,
        hint_kind,
        reason,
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
    let row = serde_json::json!({
        "at": now,
        "seat": seat,
        "path": path.to_string_lossy(),
        "sha256": sha256,
        "outcome": outcome,
        "hint_kind": hint_kind,
        "reason": reason,
    });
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

fn append_findings(sd: &Path, findings: &[(String, u64, String)], edited: &Path, sha256: Option<&str>) {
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
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let edited_str = edited.to_string_lossy();
    let mut body = String::new();
    for (file, line, msg) in findings.iter().take(NOTE_MAX * 4) {
        let mut row = serde_json::json!({"id": id, "at": at, "file": file, "line": line, "msg": msg});
        if let Some(hash) = sha256.filter(|h| !h.is_empty() && !edited_str.is_empty()) {
            row["edited"] = Value::from(edited_str.as_ref());
            row["sha256"] = Value::from(hash);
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

/// The most unsettled runs one kind's record holds; `incidents.edit_clippy.min_runs` cannot ask for more.
const UNSETTLED_CAP: usize = 200;

/// The estate's record of one check beside the counters (`clippy`, or `command` for `edit_check.command`), read by the
/// incident watch (`edit-clippy-blind`): `unsettled`, the times of the runs since the last one that gave a verdict,
/// `first`, what the first of them said, and `settled_at`, the time of that last verdict.
fn note_check(snap: &Snap, kind: &str, settled: bool, said: impl FnOnce() -> String) {
    rewrite_counters(snap, |doc| {
        let now = now_epoch();
        if settled {
            doc[kind] = serde_json::json!({"settled_at": now, "unsettled": []});
            return;
        }
        if !doc[kind].is_object() {
            doc[kind] = serde_json::json!({});
        }
        let row = &mut doc[kind];
        let mut at = row["unsettled"].as_array().cloned().unwrap_or_default();
        if at.is_empty() {
            row["first"] = Value::from(said().chars().take(300).collect::<String>());
        }
        at.push(Value::from(now));
        at.drain(..at.len().saturating_sub(UNSETTLED_CAP));
        row["unsettled"] = Value::from(at);
    });
}

fn rewrite_counters(snap: &Snap, change: impl FnOnce(&mut Value)) {
    rewrite_counters_dir(&snap.global_dir, change);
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

/// The PostToolUse observation: an edit tool's call records (session, path) into the worker's pending set. Called
/// from the chain's PostToolUse arm on an Allow verdict — the settlement path has no caller environment, and the
/// check must run under the seat's, so the snapshot is taken here where `environ` is in hand.
pub fn observe(global_dir: &Path, front_root: &Path, settings: &BTreeMap<String, Value>, environ: &BTreeMap<String, String>, payload: &Map<String, Value>) {
    let Some(knobs) = knobs(settings) else { return };
    let tool = payload.get("tool_name").and_then(Value::as_str).unwrap_or("");
    if !crate::hosted::EDIT_TOOLS.contains(&tool) {
        return;
    }
    let Some(raw) = edited_path(payload) else { return };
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
    if under_skip_roots(&path, &knobs.skip_roots) {
        return;
    }
    if !knobs.exts.is_empty() {
        let ext = Path::new(&path)
            .extension()
            .map(|e| e.to_string_lossy().trim_start_matches('.').to_lowercase())
            .unwrap_or_default();
        if !knobs.exts.contains(&ext) {
            return;
        }
    }
    let Ok(meta) = std::fs::metadata(&path) else { return };
    let Ok(mtime) = meta.modified() else { return };
    let len = meta.len();
    let Some(sid) = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return };
    let seat = crate::facts::seat::chat_name(environ, global_dir, front_root).unwrap_or_else(|| sid.to_string());
    let mix = fleetd_seats::toolmix::Knobs::new(
        settings.get(fleetd_seats::toolmix::DIR_KEY).and_then(Value::as_str),
        settings.get(fleetd_seats::toolmix::WINDOW_KEY).and_then(Value::as_f64),
        settings.get(fleetd_seats::toolmix::BUCKET_KEY).and_then(Value::as_f64),
    );
    // A subagent's payload names its agent_id: its findings live in that agent's own dir, keyed apart from the
    // parent's pending set, so neither ever delivers the other's.
    let agent = payload.get("agent_id").and_then(Value::as_str).filter(|a| !a.is_empty()).unwrap_or("");
    let sd = session_dir(global_dir, &owner_key(sid, agent));
    note_hint_changed(
        global_dir,
        &sd,
        &seat,
        &path,
        mtime,
        len,
        payload.get("tool_use_id").and_then(Value::as_str),
    );
    let snap = Snap {
        global_dir: global_dir.to_path_buf(),
        sd,
        seat,
        environ: Arc::new(environ.clone()),
        knobs,
        mix,
        content_sha256: None,
    };
    let _ = worker().tx.send(Msg::Schedule {
        key: Key { global_dir: global_dir.to_path_buf(), session: owner_key(sid, agent), path },
        mtime,
        len,
        snap: Box::new(snap),
    });
}

/// A Stop's settlement: run every still-pending check for the session now — the turn-end pass the spec asks for.
/// The worker does the running; this only moves the deadlines.
pub fn flush(global_dir: &Path, payload: &Map<String, Value>) {
    let Some(sid) = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return };
    // A subagent's Stop settles its own pending checks; the parent's Stop settles the parent's.
    let agent = payload.get("agent_id").and_then(Value::as_str).filter(|a| !a.is_empty()).unwrap_or("");
    let _ = worker().tx.send(Msg::Flush { global_dir: global_dir.to_path_buf(), session: owner_key(sid, agent) });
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
    let error_files = deliver_findings(&sd, &key, notes, after);
    deliver_hints(&sd, &key, payload.get("tool_use_id").and_then(Value::as_str), &error_files, notes, after);
}

fn deliver_findings(sd: &Path, key: &str, notes: &mut Vec<String>, after: &mut Vec<ValidatedEffect>) -> BTreeSet<String> {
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
        "args": {"session": key, "offset": (delivered + end).to_string()},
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
/// a newer one cannot un-deliver findings).
pub fn spend(global_dir: &Path, session: &str, offset: &str) {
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
            record_checked_at(&dir, "S", Path::new(&format!("/f{i}.rs")), Some("bb"), "clean", Some("twin"), None, now + i, 14, 300);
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
                    spend(&dir, s, off);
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
}
