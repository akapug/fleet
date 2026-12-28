//! A text the compiler never reached (`gap: check-stopped-elsewhere`) waits for no clock only: it is asked once more
//! when a run shows its blocker mended — a file of its crate comes out clean, or the file the checker named in
//! `blocking_file:` comes out without an error of its own — past `REST_S`, the newest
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
//! renders no notes, so a turn-end finding surfaces on the next prompt's first context event. A helper that ended has
//! no answer to come: its parent's next answers carry what it never heard, for an hour. One answer holds [`NOTE_MAX`]
//! lines, repeats dropped; the rest comes with the next.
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

use fleetd_infra::shell::quote;
use fleetd_infra::time::now_epoch;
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
pub const SUITE_HINT_KEY: &str = "edit_check.suite_hint";
pub const HINT_KINDS_KEY: &str = "edit_check.hint_kinds";
pub const SWEEP_MAX_KEY: &str = "edit_check.sweep_max";
pub const SWEEP_AGE_KEY: &str = "edit_check.sweep_age_s";
/// Seconds an unchecked file rests before being asked again.
const REST_S: f64 = 3600.0;
pub const CHECK_SLICE_KEY: &str = "fleetd.check_slice";

const FINDINGS: &str = "editcheck-findings.jsonl";
const DELIVERED: &str = "editcheck-delivered";
/// In a parent's dir: the ended helpers whose rows it is still to hear.
const OWED_HELPERS: &str = "editcheck-ended.json";
/// In a helper's dir: records its parent dir and helper id while ended so late checks and resumes survive restarts.
const ENDED_MARK: &str = "editcheck-ended-parent.json";
/// How long a parent is owed an ended helper's rows, in seconds.
const OWED_S: f64 = 3600.0;
/// The most rows of one file an ended helper's parent hears line by line.
const HELPER_FILE_ROWS: usize = 3;
const HINTS: &str = "editcheck-hints.jsonl";
const HINTS_DELIVERED: &str = "editcheck-hints-delivered";
const HINTS_STATE: &str = "editcheck-hints-state.json";
const HINTS_LOCK: &str = "editcheck-hints.lock";
const COUNTERS: &str = "editcheck.json";
const LOCK: &str = "editcheck.lock";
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
/// The findings log's bound: past it the oldest rows drop (deliveries are cursors, so a truncated head just
/// means those findings are gone, never re-sent).
const FINDINGS_MAX: u64 = 512 << 10;
/// Cap on stdout + stderr captured from one checker invocation.
const EDITCHECK_OUTPUT_CAP: usize = 512 << 10;
/// Bounded cache of `(command, path) -> (mtime, len)` already verified with a verdict so unchanged files never re-run.
const CHECKED_CACHE_CAP: usize = 4096;
/// Maximum file size hashed for the content-SHA-256 cache; larger or unreadable files fail open without content caching.
const CONTENT_HASH_MAX_BYTES: u64 = 8 << 20;
/// Bounded heap-byte cap across cached verdicts in `content_checked`.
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
/// Most distinct waiting sessions coalesced onto a single in-flight `(command, path)` check.
const INFLIGHT_WAITERS_CAP: usize = 64;
/// How long new edits of a workspace wait after its checker could not run there at all.
const STUCK_COOLDOWN: Duration = Duration::from_secs(60);
/// The gaps that say so, beside a command that did not start or was not found, or was killed without a word. Any
/// other unjudged answer is about its one file, or a checker that takes its turns by itself: it holds nobody.
const STUCK_GAPS: [&str; 4] = ["check-server-failed", "check-disk-full", "check-build-setup-failed", "check-root-unavailable"];
/// The most findings one note carries.
const NOTE_MAX: usize = 20;
/// The most parent hops from an edited file to its crate's Cargo.toml and its checkout's `.git`.
const CHECKOUT_MAX_DEPTH: usize = 16;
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

static SEQ: AtomicU64 = AtomicU64::new(1);
/// The edit tools' newest calls, (session dir, path, when): a verdict whose tree was taken before a later one may be of a half-done change.
static EDITED: Mutex<VecDeque<(PathBuf, PathBuf, Instant)>> = Mutex::new(VecDeque::new());
/// Error texts already held back once, (session dir, path, message).
static HELD: Mutex<VecDeque<(PathBuf, PathBuf, String)>> = Mutex::new(VecDeque::new());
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

fn knobs(settings: &BTreeMap<String, Value>) -> Option<Knobs> {
    let command = settings.get(COMMAND_KEY).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let suite_hint = settings.get(SUITE_HINT_KEY).and_then(Value::as_str).unwrap_or("").trim().to_string();
    if command.is_empty() && suite_hint.is_empty() {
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
        suite_hint,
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
        once_more_gaps: DEFAULT_ONCE_MORE_GAPS.iter().map(|s| (*s).to_string()).collect(),
        check_slice: settings
            .get(CHECK_SLICE_KEY)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        check_slice_policy: fleetd_infra::child::CheckSlicePolicy::from_options(None, None, None, None),
        hint_kinds,
        skip_roots: DEFAULT_SKIP_ROOTS.iter().map(|s| (*s).to_string()).collect(),
        sweep_max: settings
            .get(SWEEP_MAX_KEY)
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .min(1000) as usize,
        sweep_age_s: secs(SWEEP_AGE_KEY, 86_400.0),
        rest: fleetd_infra::time::safe_duration_secs(REST_S),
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
    /// What earlier runs of this very text found in it and told: told once, and part of the verdict it ends with.
    told: Arc<Vec<Finding>>,
    /// Foreign findings (naming other files) already told in this ask-again chain, paired with that file's mtime when
    /// told: deduped across retries while that file is unchanged, without entering `clean_word` or `CachedVerdict`.
    told_elsewhere: Arc<Vec<(Finding, Option<SystemTime>)>>,
}

fn named_mtime(file: &str, edited: &Path) -> Option<SystemTime> {
    deliver::named_file(file, edited).and_then(|p| std::fs::metadata(p).ok()?.modified().ok())
}

impl Snap {
    /// The file reads otherwise now: nothing known of the old text holds.
    fn new_text(&mut self) {
        self.content_sha256 = None;
        self.told = Arc::default();
        self.told_elsewhere = Arc::default();
    }

    fn untold(&self, findings: &[Finding], edited: &Path) -> Vec<Finding> {
        findings
            .iter()
            .filter(|found| {
                if self.told.contains(found) {
                    return false;
                }
                if let Some((_, saved_mtime)) = self.told_elsewhere.iter().find(|(f, _)| f == *found) {
                    if named_mtime(&found.0, edited) == *saved_mtime {
                        return false;
                    }
                }
                true
            })
            .cloned()
            .collect()
    }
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
    /// Deferred because an older check for this `(command, path)` is currently in flight; cleared when that check ends.
    blocked_on: Option<(String, PathBuf)>,
    snap: Snap,
}

impl Pending {
    /// Requeue `key` for `not_before` with `next` attempts, or give up (false) when the budget is spent
    /// (`next` is None). A newer edit already waiting keeps its place.
    fn defer(state: &mut WorkerState, key: Key, mtime: SystemTime, len: u64, not_before: Instant, next: Option<Attempts>, snap: Snap) -> bool {
        let Some(next) = next else { return false };
        let told = Arc::clone(&snap.told);
        let told_elsewhere = Arc::clone(&snap.told_elsewhere);
        let asked = Pending { mtime, len, not_before, forced: false, attempts: next, queued: None, blocked_on: None, snap };
        let waiting = state.pending.entry(key).or_insert(asked);
        // The same text was scheduled again while its run was out: it keeps what it has spent.
        if waiting.mtime == mtime && waiting.len == len && waiting.attempts.asks + waiting.attempts.waits == 0 {
            waiting.attempts = next;
            waiting.not_before = not_before;
            waiting.forced = false;
            waiting.snap.told = told;
            waiting.snap.told_elsewhere = told_elsewhere;
        }
        true
    }

    /// Come back to the same bytes at `not_before` as an ASK again (a run's "not yet"), or give up (false) once
    /// `edit_check.ask_again_max` asks are spent.
    fn later(state: &mut WorkerState, key: Key, mtime: SystemTime, len: u64, not_before: Instant, attempts: Attempts, snap: Snap) -> bool {
        let next = (attempts.asks < snap.knobs.ask_again_max).then(|| Attempts { asks: attempts.asks + 1, ..attempts });
        Self::defer(state, key, mtime, len, not_before, next, snap)
    }

    fn wait(state: &mut WorkerState, key: Key, mtime: SystemTime, len: u64, not_before: Instant, attempts: Attempts, snap: Snap) -> bool {
        let next = (attempts.waits < snap.knobs.wait_max).then(|| Attempts { waits: attempts.waits + 1, ..attempts });
        Self::defer(state, key, mtime, len, not_before, next, snap)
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
        snap.new_text();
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
        let asked = Pending { mtime: s.mtime, len: s.len, not_before: Instant::now(), forced: false, attempts, queued: None, blocked_on: None, snap: s.snap.clone() };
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
    /// `again` carries what a run that said "not yet" needs to be asked once more.
    /// `rest` is set when the checker's own word ended the asking: these bytes are left alone that long.
    /// `judged` says the run answered for this file's bytes: only a judged run may mark them checked, or an
    /// unjudged run's entry would swallow the re-ask (and any later ask of the same bytes).
    Done { command: String, path: PathBuf, mtime: SystemTime, len: u64, root: PathBuf, stuck: bool, judged: bool, rest: Option<Duration>, again: Option<Box<(Key, Attempts, Snap)>>, flight_id: u64 },
    /// Unconditional cleanup from [`FlightGuard`] on thread exit/panic (or `tell_part` on changed file) so
    /// `WorkerState::in_flight` never leaks if `Done` was never sent.
    FlightEnded(Vec<(String, PathBuf, u64)>),
    /// Sent behind `Done`: see [`answered`].
    Answered(Box<Answered>),
    /// A check thread ended, or one file of a shared per-file unit did (`slots` counts the gate slots back).
    /// The worker frees them and hands them on in the same step, so no newer edit slips in.
    Freed { seat: String, gate: Arc<Gate>, slots: usize },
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
                .map(|c| quote(&c.to_string_lossy()))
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

/// An actively executing check for `(command, path)` on a worker thread.
struct InFlight {
    id: u64,
    mtime: SystemTime,
    len: u64,
    sha256: Option<String>,
    /// The `(global_dir, session)` whose check spawned this run.
    leader: (PathBuf, String),
    /// Distinct other sessions coalesced onto the same `(command, path, mtime, len)` while in flight.
    waiters: Vec<(Key, Snap)>,
}

struct WorkerState {
    pending: BTreeMap<Key, Pending>,
    in_flight: HashMap<(String, PathBuf), InFlight>,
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
    tx: Sender<Msg>,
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


mod deliver;
mod hints;
mod output;
mod runner;
mod sweep;

use hints::*;
use output::*;
use runner::*;
use sweep::*;

pub use deliver::{deliver, settle_stop, spend, spend_hint};
pub use hints::{case_window, mount_beat, BeatPass, BEAT_EVERY_S, BEAT_JOB, BEAT_MIN_RUNS, BEAT_WINDOW_S};
pub use sweep::{flush, note_tool_failure, note_tool_start, observe, sweep};

#[cfg(test)]
mod tests;
