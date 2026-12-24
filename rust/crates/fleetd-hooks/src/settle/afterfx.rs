//! WHAT THE WIRE CARRIES. Everything [`Settlement`] needs to re-run once, minus what cannot cross a
//! restart: `friction` (already committed with the answer) and `reads`' live taps (the ledger line
//! needs only the kept facts and the cut flag, [`super::stopreads::ReadsRec::wire`]).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, ReplaceOptions};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Settlement, EVENTS};
use crate::effects::ValidatedEffect;
use crate::Event;

/// `fleetd.after_native_attempts`: failed applies of one journaled settlement before it is given up (`conflict`).
pub const ATTEMPTS_KEY: &str = "fleetd.after_native_attempts";
const ATTEMPTS_DEFAULT: u64 = 5;
/// `fleetd.after_native_whole`: the rollback switch — false stages and settles exactly as before the port (in-memory only, no journal, no replay).
pub const WHOLE_KEY: &str = "fleetd.after_native_whole";
/// `hooks.afterfx_compact_min_bytes`: minimum journal size and newly appended byte delta before
/// routine compaction runs (default [`COMPACT_MIN_BYTES`] = 256 KiB).
pub const COMPACT_MIN_BYTES_KEY: &str = "hooks.afterfx_compact_min_bytes";
/// `hooks.afterfx_compact_min_interval_s`: minimum seconds between routine growth-triggered
/// compactions (default [`COMPACT_MIN_INTERVAL`] = 60 s).
pub const COMPACT_MIN_INTERVAL_KEY: &str = "hooks.afterfx_compact_min_interval_s";
/// `hooks.afterfx_compact_burst_bytes`: hard burst byte-growth ceiling that triggers compaction
/// inside the minimum interval (default [`COMPACT_BURST_BYTES`] = 8 MiB).
pub const COMPACT_BURST_BYTES_KEY: &str = "hooks.afterfx_compact_burst_bytes";
/// `hooks.afterfx_compact_max_interval_s`: periodic retention-expiry sweep interval in seconds
/// once retained terminal rows age past `retain_s` (default [`COMPACT_MAX_INTERVAL`] = 300 s).
pub const COMPACT_MAX_INTERVAL_KEY: &str = "hooks.afterfx_compact_max_interval_s";
/// `hooks.afterfx_retry_base_backoff_s`: initial exponential backoff in seconds before
/// `HooksDuty` re-scans `after-effects.jsonl` for a failing retry row (default [`RETRY_BASE_BACKOFF`] = 15 s).
pub const RETRY_BASE_BACKOFF_KEY: &str = "hooks.afterfx_retry_base_backoff_s";
/// `hooks.afterfx_retry_max_backoff_s`: maximum exponential backoff in seconds between background
/// retry scans for persistent failing rows (default [`RETRY_MAX_BACKOFF`] = 60 s).
pub const RETRY_MAX_BACKOFF_KEY: &str = "hooks.afterfx_retry_max_backoff_s";
pub const RETRY_HORIZON_S: f64 = 600.0;
pub const COMPACT_MIN_BYTES: u64 = 256 * 1024;
/// Default for [`COMPACT_MIN_INTERVAL_KEY`]: minimum interval between routine growth-triggered
/// compactions so steady append churn does not repeatedly rewrite retained terminal rows.
pub const COMPACT_MIN_INTERVAL: Duration = Duration::from_secs(60);
/// Default for [`COMPACT_MAX_INTERVAL_KEY`]: periodic retention sweep interval once at least one
/// retained terminal row is old enough to expire past `retain_s`.
pub const COMPACT_MAX_INTERVAL: Duration = Duration::from_secs(300);
/// Default for [`COMPACT_BURST_BYTES_KEY`]: hard burst safety ceiling (`max(2 * compacted_bytes, this)`)
/// that triggers early compaction inside the minimum interval.
pub const COMPACT_BURST_BYTES: u64 = 8 * 1024 * 1024;
/// Default for [`RETRY_BASE_BACKOFF_KEY`]: initial backoff before `maybe_drain_afterfx` re-scans
/// `after-effects.jsonl` for a failing retry row when no external bytes have arrived on disk.
pub const RETRY_BASE_BACKOFF: Duration = Duration::from_secs(15);
/// Default for [`RETRY_MAX_BACKOFF_KEY`]: maximum exponential backoff between background retry
/// scans for persistent failing rows.
pub const RETRY_MAX_BACKOFF: Duration = Duration::from_secs(60);

fn setting_pos_u64(settings: &BTreeMap<String, Value>, key: &str, default: u64) -> u64 {
    settings
        .get(key)
        .and_then(Value::as_u64)
        .filter(|&n| n >= 1)
        .unwrap_or(default)
}

/// Compaction policy for `after-effects.jsonl`, resolved from live `hooks.afterfx_compact_*`
/// settings with exact defaults ([`COMPACT_MIN_BYTES`], [`COMPACT_MIN_INTERVAL`],
/// [`COMPACT_BURST_BYTES`], [`COMPACT_MAX_INTERVAL`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactPolicy {
    pub min_bytes: u64,
    pub min_interval: Duration,
    pub burst_bytes: u64,
    pub max_interval: Duration,
}

impl Default for CompactPolicy {
    fn default() -> Self {
        Self {
            min_bytes: COMPACT_MIN_BYTES,
            min_interval: COMPACT_MIN_INTERVAL,
            burst_bytes: COMPACT_BURST_BYTES,
            max_interval: COMPACT_MAX_INTERVAL,
        }
    }
}

impl CompactPolicy {
    /// Resolve from effective settings, clamping `burst_bytes >= min_bytes` and
    /// `max_interval >= min_interval`.
    pub fn from_settings(settings: &BTreeMap<String, Value>) -> Self {
        let min_bytes = setting_pos_u64(settings, COMPACT_MIN_BYTES_KEY, COMPACT_MIN_BYTES);
        let min_interval_s = setting_pos_u64(
            settings,
            COMPACT_MIN_INTERVAL_KEY,
            COMPACT_MIN_INTERVAL.as_secs(),
        );
        let burst_bytes = setting_pos_u64(settings, COMPACT_BURST_BYTES_KEY, COMPACT_BURST_BYTES)
            .max(min_bytes);
        let max_interval_s = setting_pos_u64(
            settings,
            COMPACT_MAX_INTERVAL_KEY,
            COMPACT_MAX_INTERVAL.as_secs(),
        )
        .max(min_interval_s);
        Self {
            min_bytes,
            min_interval: Duration::from_secs(min_interval_s),
            burst_bytes,
            max_interval: Duration::from_secs(max_interval_s),
        }
    }
}

/// Retry-scan backoff policy for persistent failing rows in `after-effects.jsonl`, resolved from
/// live `hooks.afterfx_retry_*` settings with exact defaults ([`RETRY_BASE_BACKOFF`] = 15 s,
/// [`RETRY_MAX_BACKOFF`] = 60 s).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryBackoffPolicy {
    pub base: Duration,
    pub max: Duration,
}

impl Default for RetryBackoffPolicy {
    fn default() -> Self {
        Self {
            base: RETRY_BASE_BACKOFF,
            max: RETRY_MAX_BACKOFF,
        }
    }
}

impl RetryBackoffPolicy {
    /// Resolve from effective settings, clamping `max >= base`.
    pub fn from_settings(settings: &BTreeMap<String, Value>) -> Self {
        let base_s = setting_pos_u64(
            settings,
            RETRY_BASE_BACKOFF_KEY,
            RETRY_BASE_BACKOFF.as_secs(),
        );
        let max_s = setting_pos_u64(
            settings,
            RETRY_MAX_BACKOFF_KEY,
            RETRY_MAX_BACKOFF.as_secs(),
        )
        .max(base_s);
        Self {
            base: Duration::from_secs(base_s),
            max: Duration::from_secs(max_s),
        }
    }

    /// Initial backoff when arming a failing retry sequence, clamped to `[base, max]`.
    pub fn arm_backoff(&self, current: Option<Duration>) -> Duration {
        current.unwrap_or(self.base).clamp(self.base, self.max)
    }

    /// Exponentially advance the backoff after a drain leaves retries owed, clamped to `[base, max]`.
    pub fn next_backoff(&self, current: Option<Duration>) -> Duration {
        match current {
            None => self.base,
            Some(cur) => cur.saturating_mul(2).clamp(self.base, self.max),
        }
    }
}

pub fn path(state_root: &Path) -> PathBuf {
    state_root.join(".state").join("rulehost").join("after-effects.jsonl")
}

/// Whether this engine journals and replays after-work ([`WHOLE_KEY`], on unless set false).
pub fn owns(settings: &BTreeMap<String, Value>) -> bool {
    settings.get(WHOLE_KEY).and_then(Value::as_bool).unwrap_or(true)
}

pub fn attempts_cap(settings: &BTreeMap<String, Value>) -> u64 {
    settings
        .get(ATTEMPTS_KEY)
        .and_then(Value::as_u64)
        .filter(|n| *n >= 1)
        .unwrap_or(ATTEMPTS_DEFAULT)
}

pub fn retention_s(settings: &BTreeMap<String, Value>) -> f64 {
    settings
        .get(crate::effects::RETENTION_KEY)
        .and_then(Value::as_f64)
        .unwrap_or(3600.0)
        .max(RETRY_HORIZON_S)
}

/// One settlement as the journal carries it: every field [`Settlement`] needs to run once, with
/// `reads` reduced to the ledger line's inputs ([`super::stopreads::ReadsRec::wire`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Wire {
    pub call_id: String,
    pub event: String,
    pub payload: crate::payload::Payload,
    pub action: String,
    pub stderr: String,
    pub exit: i64,
    pub denied: bool,
    pub at: f64,
    pub after: Vec<ValidatedEffect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reads: Option<WireReads>,
    /// The natively joined caller's canonical session (main's Settlement.canonical), so a replay notes the same pair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical: Option<String>,
    /// A Stop's rule notes held for the seat's next answer that carries notes (crate::turnnote), so a replayed Stop
    /// settlement keeps them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held_notes: Vec<String>,
}

/// The Stop reads record's durable half: the kept facts and the cut flag `stopreads::line` reads.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireReads {
    pub facts: BTreeMap<String, Value>,
    pub cut: bool,
}

/// `Settlement` -> its journal form.
pub fn to_wire(s: &Settlement) -> Wire {
    Wire {
        call_id: s.call_id.clone(),
        event: s.event.as_str().to_string(),
        payload: s.payload.clone(),
        action: s.action.clone(),
        stderr: s.stderr.clone(),
        exit: s.exit,
        denied: s.denied,
        at: s.at,
        after: s.after.clone(),
        chat_name: s.chat_name.clone(),
        chat_dir: s.chat_dir.clone(),
        canonical: s.canonical.clone(),
        held_notes: s.held_notes.clone(),
        reads: s.reads.as_deref().map(|rec| {
            let (facts, cut) = rec.wire();
            WireReads { facts, cut }
        }),
    }
}

/// The journal form -> a [`Settlement`] ready to run once, or None when the event is not one
/// settlement serves ([`EVENTS`]) — such a row is a conflict, never a replay.
pub fn from_wire(w: &Wire) -> Option<Settlement> {
    let event: Event = w.event.parse().ok()?;
    if !EVENTS.contains(&event) {
        return None;
    }
    Some(Settlement {
        call_id: w.call_id.clone(),
        event,
        payload: w.payload.clone(),
        action: w.action.clone(),
        stderr: w.stderr.clone(),
        exit: w.exit,
        denied: w.denied,
        at: w.at,
        after: w.after.clone(),
        friction: Default::default(),
        reads: w.reads.as_ref().map(|r| {
            Arc::new(super::stopreads::ReadsRec::from_wire(r.facts.clone(), r.cut))
        }),
        chat_name: w.chat_name.clone(),
        chat_dir: w.chat_dir.clone(),
        canonical: w.canonical.clone(),
        held_notes: w.held_notes.clone(),
    })
}

use fleetd_infra::time::now_epoch as now;

/// Injectable file-sync operation for tests (`default_sync_file` calls `sync_all`).
pub type SyncHook = Arc<dyn Fn(&Path) -> std::io::Result<()> + Send + Sync>;

/// Sync a journal file on disk (`fsync`) without modifying it.
pub fn default_sync_file(path: &Path) -> std::io::Result<()> {
    let f = open_no_follow(path, std::fs::OpenOptions::new().read(true), false)?;
    f.sync_all()
}

struct SyncInner {
    written: u64,
    synced: u64,
    paths: BTreeSet<PathBuf>,
    stop: bool,
    worker_started: bool,
}

struct SyncState {
    mu: Mutex<SyncInner>,
    wake: Condvar,
    done: Condvar,
    hook: SyncHook,
}

/// Asynchronous coalescing group-commit syncer for `after-effects.jsonl` appends.
///
/// Appends write their JSONL row to the kernel page cache synchronously before returning (so a
/// process crash / SIGKILL or an immediate `scan()` never loses a row), then signal this background
/// worker to coalesce `fsync` calls off the hook reply and settle paths. `flush()` / `shutdown()`
/// wait for every noted append to finish syncing.
pub struct Syncer {
    state: Arc<SyncState>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Default for Syncer {
    fn default() -> Self {
        Self::new()
    }
}

impl Syncer {
    pub fn new() -> Self {
        Self::with_sync_hook(Arc::new(default_sync_file))
    }

    pub fn with_sync_hook(hook: SyncHook) -> Self {
        Self {
            state: Arc::new(SyncState {
                mu: Mutex::new(SyncInner {
                    written: 0,
                    synced: 0,
                    paths: BTreeSet::new(),
                    stop: false,
                    worker_started: false,
                }),
                wake: Condvar::new(),
                done: Condvar::new(),
                hook,
            }),
            worker: Mutex::new(None),
        }
    }

    /// Record that `file` has newly appended bytes needing background fsync durability.
    /// Never blocks on disk I/O.
    pub fn note(&self, file: PathBuf) {
        let need_spawn = {
            let mut inner = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
            inner.paths.insert(file);
            inner.written += 1;
            let spawn = !inner.worker_started && !inner.stop;
            if spawn {
                inner.worker_started = true;
            }
            self.state.wake.notify_one();
            spawn
        };
        if need_spawn {
            let state = Arc::clone(&self.state);
            match std::thread::Builder::new()
                .name("afterfx-sync".into())
                .spawn(move || Self::run(state))
            {
                Ok(handle) => {
                    *self.worker.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
                }
                Err(_) => {
                    let mut inner = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
                    inner.worker_started = false;
                }
            }
        }
    }

    fn run(state: Arc<SyncState>) {
        loop {
            let (target, paths) = {
                let mut inner = state.mu.lock().unwrap_or_else(|e| e.into_inner());
                while inner.written == inner.synced && !inner.stop {
                    inner = state.wake.wait(inner).unwrap_or_else(|e| e.into_inner());
                }
                if inner.written == inner.synced && inner.stop {
                    return;
                }
                let target = inner.written;
                let paths = std::mem::take(&mut inner.paths);
                (target, paths)
            };
            fleetd_infra::dutyio::fold("afterfx-sync", || {
                for p in &paths {
                    let _ = (state.hook)(p);
                }
            });
            let mut inner = state.mu.lock().unwrap_or_else(|e| e.into_inner());
            inner.synced = inner.synced.max(target);
            state.done.notify_all();
        }
    }

    /// Wait until all bytes noted so far have completed fsync (within `timeout`).
    pub fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut inner = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
        let target = inner.written;
        if inner.synced >= target {
            return true;
        }
        if !inner.worker_started {
            let paths = std::mem::take(&mut inner.paths);
            drop(inner);
            for p in &paths {
                let _ = (self.state.hook)(p);
            }
            let mut inner = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
            inner.synced = inner.synced.max(target);
            self.state.done.notify_all();
            return true;
        }
        self.state.wake.notify_all();
        while inner.synced < target {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            let (guard, _) = self
                .state
                .done
                .wait_timeout(inner, left)
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
        }
        true
    }

    /// Flush pending durability work and stop the background worker.
    pub fn shutdown(&self, timeout: Duration) {
        {
            let mut inner = self.state.mu.lock().unwrap_or_else(|e| e.into_inner());
            inner.stop = true;
            self.state.wake.notify_all();
        }
        if self.flush(timeout) {
            if let Some(handle) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for Syncer {
    fn drop(&mut self) {
        self.shutdown(Duration::from_secs(5));
    }
}

fn serialize_row(row: &impl Serialize) -> Option<Vec<u8>> {
    let mut line = serde_json::to_vec(row).ok()?;
    line.push(b'\n');
    Some(line)
}

// Length and a tail probe cannot detect an in-place edit earlier in the journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct JournalStamp {
    id: (u64, u64),
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl JournalStamp {
    fn from_meta(m: &std::fs::Metadata) -> Self {
        Self {
            id: (m.dev(), m.ino()),
            len: m.len(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
        }
    }

    fn at_path(path: &Path, len: u64) -> Option<Self> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        (meta.is_file() && meta.len() == len).then(|| Self::from_meta(&meta))
    }

    fn matches_path(self, path: &Path) -> bool {
        Self::at_path(path, self.len) == Some(self)
    }
}

fn append_serialized_nosync(path: &Path, line: &[u8]) -> Option<(JournalStamp, JournalStamp)> {
    let parent = path.parent().map(Path::to_path_buf)?;
    if std::fs::create_dir_all(&parent).is_err() {
        return None;
    }
    let mut f = open_no_follow(
        path,
        std::fs::OpenOptions::new().create(true).append(true).mode(0o600),
        false,
    )
    .ok()?;
    use std::io::Write as _;
    let before = JournalStamp::from_meta(&f.metadata().ok()?);
    f.write_all(line).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    Some((before, JournalStamp::from_meta(&meta)))
}

fn append_row_nosync(path: &Path, row: &Value) -> Option<u64> {
    let line = serialize_row(row)?;
    append_serialized_nosync(path, &line)?;
    Some(line.len() as u64)
}

fn append_row(path: &Path, row: &Value) -> bool {
    if append_row_nosync(path, row).is_none() {
        return false;
    }
    let _ = default_sync_file(path);
    true
}

/// Receipt of a self-appended row written through [`journal_queued_indexed`],
/// [`mark_queued_indexed`], or [`fail_queued_indexed`].
pub struct AppendedRow {
    pub bytes: u64,
    before: JournalStamp,
    after: JournalStamp,
    pub at: f64,
    pub line: Vec<u8>,
}

fn append_row_indexed_inner(
    path: &Path,
    row: &impl Serialize,
    at: f64,
    syncer: &Syncer,
    write_mu: &Mutex<()>,
    on_written: impl FnOnce(&AppendedRow),
) -> Option<u64> {
    // Serialize JSON outside the append lock; hold `write_mu` only across the page-cache
    // `O_APPEND` write + in-memory index update so the journal stamp stays
    // strictly ordered with the file on disk.
    let line = serialize_row(row)?;
    let written = line.len() as u64;
    let ok = {
        let _guard = write_mu.lock().unwrap_or_else(|e| e.into_inner());
        match append_serialized_nosync(path, &line) {
            Some((before, after)) => {
                let rec = AppendedRow { bytes: written, before, after, at, line };
                on_written(&rec);
                true
            }
            None => false,
        }
    };
    if !ok {
        return None;
    }
    syncer.note(path.to_path_buf());
    Some(written)
}

/// Journal one staged settlement as `pending`, updating `on_written` under `write_mu` in exact
/// `O_APPEND` order and scheduling durability through `syncer`.
pub fn journal_queued_indexed(
    state_root: &Path,
    key: &str,
    token: &str,
    s: &Settlement,
    syncer: &Syncer,
    write_mu: &Mutex<()>,
    on_written: impl FnOnce(&AppendedRow),
) -> Option<u64> {
    /// Written straight from the settlement: a row built as a value first would copy the call's whole payload into it.
    #[derive(Serialize)]
    struct Pending<'a> {
        at: f64,
        k: &'a str,
        op: &'a str,
        s: Wire,
        t: &'a str,
    }
    let at = now();
    let row = Pending { at, k: key, op: "pending", s: to_wire(s), t: token };
    append_row_indexed_inner(&path(state_root), &row, at, syncer, write_mu, on_written)
}

/// Mark a journaled key `done`, `drop`, or `conflict`, updating `on_written` under `write_mu` in
/// exact `O_APPEND` order and scheduling durability through `syncer`.
#[allow(clippy::too_many_arguments)]
pub fn mark_queued_indexed(
    state_root: &Path,
    key: &str,
    token: &str,
    op: &str,
    why: Option<&str>,
    syncer: &Syncer,
    write_mu: &Mutex<()>,
    on_written: impl FnOnce(&AppendedRow),
) -> Option<u64> {
    let at = now();
    let mut row = serde_json::json!({"op": op, "k": key, "t": token, "at": at});
    if let Some(why) = why {
        row["why"] = Value::from(why);
    }
    append_row_indexed_inner(&path(state_root), &row, at, syncer, write_mu, on_written)
}

/// Mark a failed apply `fail`, updating `on_written` under `write_mu` in exact `O_APPEND` order
/// and scheduling durability through `syncer`.
#[allow(clippy::too_many_arguments)]
pub fn fail_queued_indexed(
    state_root: &Path,
    key: &str,
    token: &str,
    n: u64,
    why: &str,
    s: &Settlement,
    syncer: &Syncer,
    write_mu: &Mutex<()>,
    on_written: impl FnOnce(&AppendedRow),
) -> Option<u64> {
    let at = now();
    let row = serde_json::json!({
        "op": "fail", "k": key, "t": token, "n": n, "why": why, "s": to_wire(s), "at": at,
    });
    append_row_indexed_inner(&path(state_root), &row, at, syncer, write_mu, on_written)
}

/// Journal one staged settlement as `pending`, keyed, carrying the front's settle token.
/// Fail-open: false when the row could not be written (the in-memory staging still settles it).
pub fn journal(state_root: &Path, key: &str, token: &str, s: &Settlement) -> bool {
    let row = serde_json::json!({
        "op": "pending", "k": key, "t": token, "s": to_wire(s), "at": now(),
    });
    append_row(&path(state_root), &row)
}

/// Mark a journaled key `done`, `drop` or `conflict` (terminal).
pub fn mark(state_root: &Path, key: &str, token: &str, op: &str, why: Option<&str>) -> bool {
    let mut row = serde_json::json!({"op": op, "k": key, "t": token, "at": now()});
    if let Some(why) = why {
        row["why"] = Value::from(why);
    }
    append_row(&path(state_root), &row)
}

pub fn fail(state_root: &Path, key: &str, token: &str, n: u64, why: &str, s: &Settlement) -> bool {
    let row = serde_json::json!({
        "op": "fail", "k": key, "t": token, "n": n, "why": why, "s": to_wire(s), "at": now(),
    });
    append_row(&path(state_root), &row)
}

/// What the journal says of one key once every row is folded in order.
#[derive(Debug, Default)]
pub struct KeyState {
    /// The settlement the latest `pending`/`fail` row carried (a `fail` row repeats it so a retry
    /// needs no earlier row).
    pub wire: Option<Wire>,
    /// Failed applies journaled for the key.
    pub attempts: u64,
    /// The terminal op (`done`, `drop`, `conflict`), when one was journaled.
    pub terminal: Option<String>,
    /// The settle token of the latest open `pending` row (an evicted staged entry's handle).
    pub token: Option<String>,
}

/// Every key's folded state, plus the open keys' order of first journal.
pub struct Scan {
    pub keys: BTreeMap<String, KeyState>,
    /// Open (non-terminal) keys in journal order.
    pub open: Vec<String>,
}

/// Fold the journal. `done`/`conflict` are final: every later row for the key is ignored (a retried call journals
/// another `pending`, which the terminal row already answers).
pub fn scan(state_root: &Path) -> Scan {
    let mut keys: BTreeMap<String, KeyState> = BTreeMap::new();
    let mut open: Vec<String> = Vec::new();
    let Ok(bytes) = read_regular(&path(state_root)) else {
        return Scan { keys, open };
    };
    for line in String::from_utf8_lossy(&bytes).lines() {
        let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
        let (Some(op), Some(key)) = (row.get("op").and_then(Value::as_str), row.get("k").and_then(Value::as_str)) else {
            continue;
        };
        let state = keys.entry(key.to_string()).or_default();
        if matches!(state.terminal.as_deref(), Some("done") | Some("conflict")) {
            continue;
        }
        match op {
            "pending" => {
                state.terminal = None;
                if let Some(wire) = row.get("s").and_then(|s| serde_json::from_value::<Wire>(s.clone()).ok()) {
                    state.wire = Some(wire);
                }
                if let Some(t) = row.get("t").and_then(Value::as_str) {
                    state.token = Some(t.to_string());
                }
                if !open.iter().any(|k| k == key) {
                    open.push(key.to_string());
                }
            }
            "fail" => {
                state.terminal = None;
                state.attempts = state.attempts.max(row.get("n").and_then(Value::as_u64).unwrap_or(state.attempts + 1));
                if let Some(wire) = row.get("s").and_then(|s| serde_json::from_value::<Wire>(s.clone()).ok()) {
                    state.wire = Some(wire);
                }
                if let Some(t) = row.get("t").and_then(Value::as_str) {
                    state.token = Some(t.to_string());
                }
                if !open.iter().any(|k| k == key) {
                    open.push(key.to_string());
                }
            }
            "drop" | "done" | "conflict" => {
                state.terminal = Some(op.to_string());
                open.retain(|k| k != key);
            }
            _ => {}
        }
    }
    Scan { keys, open }
}

/// Borrow an optional JSON string without allocating when unescaped, falling back to owned on escapes.
fn borrow_opt_str<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Cow<'de, str>>, D::Error> {
    struct V;
    impl<'de> serde::de::Visitor<'de> for V {
        type Value = Option<Cow<'de, str>>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an optional string")
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_some<D2: serde::Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
            d.deserialize_str(Self)
        }
        fn visit_borrowed_str<E: serde::de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
            Ok(Some(Cow::Borrowed(v)))
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(Cow::Owned(v.to_owned())))
        }
        fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(Cow::Owned(v)))
        }
    }
    d.deserialize_option(V)
}

/// Minimal row header borrowed during [`compact`] so compaction validates every JSONL line
/// without building a `serde_json::Value` AST per row (which amplified a 2.3 MiB retained journal
/// into ~16-20 MiB of `< 128 KiB` glibc arena chunks per pass and lifted `RssAnon` floors 23-50 MiB).
#[derive(Deserialize)]
#[serde(bound(deserialize = "'de: 'a"))]
struct CompactRow<'a> {
    #[serde(default, deserialize_with = "borrow_opt_str")]
    op: Option<Cow<'a, str>>,
    #[serde(default, deserialize_with = "borrow_opt_str")]
    k: Option<Cow<'a, str>>,
    #[serde(default)]
    at: Option<f64>,
}

struct KeptRow<'a> {
    line: &'a str,
    final_terminal: bool,
    terminal: bool,
    at: f64,
}

/// Outcome of one [`compact_with_stats`] pass.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactResult {
    /// Journal size in bytes before compaction.
    pub before_bytes: u64,
    /// Journal size in bytes after compaction (equals `before_bytes` when `rewrote == false`).
    pub after_bytes: u64,
    /// Total rows dropped (superseded, torn/unreadable, and expired terminal rows).
    pub dropped: usize,
    /// True when `replace_atomic` rewrote the file; false when `dropped == 0` and the file was
    /// already canonical (zero disk write / fsync).
    pub rewrote: bool,
    /// Minimum `at` epoch timestamp among surviving terminal rows (`None` when none remain).
    pub oldest_terminal_at: Option<f64>,
}

/// Per-root compaction baseline used by [`compact_due`] so compaction triggers only on what
/// compaction can remove (newly appended/superseded bytes since the last compaction or expired
/// retained terminal rows), never on raw retained file size alone.
#[derive(Debug, Clone, Default)]
pub struct CompactWatermark {
    /// Post-compaction file size in bytes (0 before first compaction).
    pub compacted_bytes: u64,
    /// Monotonic time of the last compaction pass (`None` before first compaction).
    pub compacted_at: Option<Instant>,
    /// Wall-clock unix seconds of the last compaction pass (`None` before first compaction).
    pub compacted_at_epoch: Option<f64>,
    /// Minimum `at` timestamp of surviving terminal rows after the last compaction.
    pub oldest_terminal_at: Option<f64>,
    /// File mtime recorded after the last compaction pass.
    pub compacted_mtime: Option<SystemTime>,
}

impl CompactWatermark {
    /// Record the outcome of a compaction pass (whether it rewrote the file or skipped a
    /// zero-drop rewrite) so subsequent [`compact_due`] checks compare against this baseline.
    pub fn record(
        &mut self,
        res: &CompactResult,
        now_instant: Instant,
        now_epoch: f64,
        mtime: Option<SystemTime>,
    ) {
        self.compacted_bytes = res.after_bytes;
        self.compacted_at = Some(now_instant);
        self.compacted_at_epoch = Some(now_epoch);
        self.oldest_terminal_at = res.oldest_terminal_at;
        self.compacted_mtime = mtime;
    }
}

/// Trailing bytes read to verify the file on disk matches the write-through compaction index
/// before compacting from memory without re-reading the multi-MiB journal.
const COMPACT_INDEX_PROBE_BYTES: usize = 64;
/// Fixed chunk size for [`CompactIndex`] terminal-row storage (256 KiB). Sized above glibc's
/// 128 KiB `MMAP_THRESHOLD` so each chunk allocates via `mmap` and returns directly to the OS on
/// compaction or drop without arena fragmentation or 2x `Vec` doubling waste.
const COMPACT_INDEX_CHUNK_BYTES: usize = 256 << 10;
/// Hard byte cap on [`CompactIndex`]'s terminal-row chunk arena (16 MiB). Past this, the index
/// invalidates itself and compaction falls back transparently to disk `read_regular`.
pub const COMPACT_INDEX_MAX_BYTES: usize = 16 << 20;
/// Hard entry cap on [`CompactIndex`] (128k distinct keys).
pub const COMPACT_INDEX_MAX_ENTRIES: usize = 128_000;
/// Hard byte cap on a single open (`pending`/`fail`) row buffered inside [`CompactIndex`].
/// Oversized open rows stay unbuffered (`line: None`) and fall back safely to disk compaction.
const COMPACT_INDEX_OPEN_ROW_MAX_BYTES: usize = 64 << 10;
/// Hard aggregate byte cap on buffered open (`pending`/`fail`) rows in [`CompactIndex`].
const COMPACT_INDEX_OPEN_MAX_BYTES: usize = 2 << 20;
/// Sentinel empty slot in [`CompactIndex`]'s open-addressed index table.
const COMPACT_INDEX_EMPTY_SLOT: u32 = u32::MAX;
/// Initial power-of-two slot count when allocating [`CompactIndex`]'s open-addressed table.
const COMPACT_INDEX_MIN_TABLE_SLOTS: usize = 64;
/// Load-factor threshold (`entries * LOAD_NUM >= slots * LOAD_DEN`, i.e. 0.70) for rehashing
/// [`CompactIndex`]'s open-addressed table, keeping probe chains short at 4 bytes per slot.
const COMPACT_INDEX_LOAD_NUM: usize = 10;
const COMPACT_INDEX_LOAD_DEN: usize = 7;
/// Growth factor for power-of-two table sizing (`table.len() * TABLE_GROW_FACTOR`).
const COMPACT_INDEX_TABLE_GROW: usize = 2;
/// FNV-1a 64-bit offset basis and prime for hashing settle keys in [`CompactIndex`]'s table.
const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0000_0100_0000_01b3;
/// Minimum non-control ASCII byte in JSON strings (bytes below this require `\uXXXX` escaping).
const JSON_FIRST_UNESCAPED_BYTE: u8 = 0x20;
/// Packed bit flags in [`IndexedRow::flags`].
const ROW_FLAG_FINAL_TERMINAL: u8 = 1 << 0;
const ROW_FLAG_TERMINAL: u8 = 1 << 1;
const ROW_FLAG_ESCAPED_KEY: u8 = 1 << 2;

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h = FNV1A_OFFSET_BASIS;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV1A_PRIME);
    }
    h
}

/// Locate an unescaped UTF-8 key verbatim inside a serialized JSON object line (`"k":"<key>"`).
/// Returns the byte offset of `<key>` inside `line` when found verbatim, or `None` when the key
/// needs JSON escaping or uses non-standard encoding.
fn locate_unescaped_key_in_line(line: &[u8], key: &[u8]) -> Option<usize> {
    if key.iter().any(|&b| b == b'"' || b == b'\\' || b < JSON_FIRST_UNESCAPED_BYTE) {
        return None;
    }
    const NEEDLE: &[u8] = b"\"k\":";
    let mut pos = 0usize;
    while pos.saturating_add(NEEDLE.len()) <= line.len() {
        let rel = line[pos..].windows(NEEDLE.len()).position(|w| w == NEEDLE)?;
        let mut cursor = pos + rel + NEEDLE.len();
        while cursor < line.len() && line[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor < line.len() && line[cursor] == b'"' {
            let start = cursor + 1;
            let end = start.saturating_add(key.len());
            if end < line.len() && &line[start..end] == key && line[end] == b'"' {
                return Some(start);
            }
        }
        pos = pos + rel + NEEDLE.len();
    }
    None
}

#[derive(Debug, Default, Clone, Copy)]
struct IndexedRow {
    at: f64,
    /// Byte offset in `chunks[chunk_idx]` of the line (WITHOUT trailing `\n`).
    line_off: u32,
    /// Byte length of the line (WITHOUT trailing `\n`).
    line_len: u32,
    /// Byte offset of key bytes: inside `escaped_keys` when `ROW_FLAG_ESCAPED_KEY` is set,
    /// otherwise directly inside `chunks[chunk_idx]` (zero duplicate key storage).
    key_off: u32,
    /// Byte length of the key.
    key_len: u16,
    /// Chunk index in `CompactIndex::chunks`.
    chunk_idx: u8,
    /// Packed `ROW_FLAG_*` bits.
    flags: u8,
}

impl IndexedRow {
    fn is_final_terminal(self) -> bool {
        (self.flags & ROW_FLAG_FINAL_TERMINAL) != 0
    }

    fn is_terminal(self) -> bool {
        (self.flags & ROW_FLAG_TERMINAL) != 0
    }

    fn is_escaped_key(self) -> bool {
        (self.flags & ROW_FLAG_ESCAPED_KEY) != 0
    }
}

#[derive(Debug, Clone)]
struct OpenRow {
    slot: usize,
    /// Latest open line (WITHOUT trailing `\n`), or `None` when the row exceeded
    /// `COMPACT_INDEX_OPEN_ROW_MAX_BYTES` or `COMPACT_INDEX_OPEN_MAX_BYTES`.
    line: Option<Vec<u8>>,
}

/// Tracks the observed generation and tail of the journal across self-appends
/// and compactions so steady-state periodic and burst compactions verify the 64-byte tail probe
/// and compact directly from memory (0 multi-MiB `read_regular` calls, 0 per-key `String` heap
/// fragmentation). Open (`pending`/`fail`) rows are NEVER copied into the append-only terminal
/// `chunks` — only currently live open rows within `COMPACT_INDEX_OPEN_ROW_MAX_BYTES` /
/// `COMPACT_INDEX_OPEN_MAX_BYTES` are held in `open_keys` and freed immediately when terminal,
/// letting the 64-byte fast path succeed even while live tool hooks are in flight.
/// Any inode swap, truncation, external append, observable same-size edit, symlink, cap overrun, or
/// unbuffered oversized open row falls back cleanly to full disk compaction.
#[derive(Debug, Clone)]
pub struct CompactIndex {
    valid: bool,
    stamp: Option<JournalStamp>,
    tail_probe: [u8; COMPACT_INDEX_PROBE_BYTES],
    tail_probe_len: u8,
    chunks: Vec<Vec<u8>>,
    chunk_bytes: usize,
    escaped_keys: Vec<u8>,
    entries: Vec<IndexedRow>,
    table: Vec<u32>,
    // Slot of the first occurrence, as in the disk compactor, plus the latest open line when
    // within budget. A reopened weak drop keeps its existing slot and overrides it while open.
    open_keys: HashMap<String, OpenRow>,
    open_bytes: usize,
    open_unbuffered: usize,
    dropped: usize,
    all_canonical: bool,
}

impl Default for CompactIndex {
    fn default() -> Self {
        Self {
            valid: false,
            stamp: None,
            tail_probe: [0u8; COMPACT_INDEX_PROBE_BYTES],
            tail_probe_len: 0,
            chunks: Vec::new(),
            chunk_bytes: 0,
            escaped_keys: Vec::new(),
            entries: Vec::new(),
            table: Vec::new(),
            open_keys: HashMap::new(),
            open_bytes: 0,
            open_unbuffered: 0,
            dropped: 0,
            all_canonical: false,
        }
    }
}

impl CompactIndex {
    /// Drop all indexed state and reclaim buffers (forces next compaction to read from disk).
    pub fn invalidate(&mut self) {
        self.valid = false;
        self.stamp = None;
        self.tail_probe_len = 0;
        self.chunks = Vec::new();
        self.chunk_bytes = 0;
        self.escaped_keys = Vec::new();
        self.entries = Vec::new();
        self.table = Vec::new();
        self.open_keys = HashMap::new();
        self.open_bytes = 0;
        self.open_unbuffered = 0;
        self.dropped = 0;
        self.all_canonical = false;
    }

    /// Number of indexed keys currently held (terminal + currently open).
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    fn set_open_row(&mut self, key: &str, slot: usize, line_no_nl: &[u8]) {
        if let Some(prev) = self.open_keys.remove(key) {
            match prev.line {
                Some(bytes) => self.open_bytes = self.open_bytes.saturating_sub(bytes.len()),
                None => self.open_unbuffered = self.open_unbuffered.saturating_sub(1),
            }
        }
        let line = if line_no_nl.len() <= COMPACT_INDEX_OPEN_ROW_MAX_BYTES
            && self.open_bytes.saturating_add(line_no_nl.len()) <= COMPACT_INDEX_OPEN_MAX_BYTES
        {
            self.open_bytes = self.open_bytes.saturating_add(line_no_nl.len());
            Some(line_no_nl.to_vec())
        } else {
            self.open_unbuffered = self.open_unbuffered.saturating_add(1);
            None
        };
        self.open_keys.insert(key.to_owned(), OpenRow { slot, line });
    }

    fn remove_open_row(&mut self, key: &str) -> Option<usize> {
        let prev = self.open_keys.remove(key)?;
        match prev.line {
            Some(bytes) => self.open_bytes = self.open_bytes.saturating_sub(bytes.len()),
            None => self.open_unbuffered = self.open_unbuffered.saturating_sub(1),
        }
        Some(prev.slot)
    }

    fn reserve_open(&mut self, key: &str, line_no_nl: &[u8]) {
        let slot = self.entries.len();
        self.entries.push(IndexedRow::default());
        self.set_open_row(key, slot, line_no_nl);
    }

    /// Approximate heap bytes owned by this index (for `HooksDuty::census`).
    pub fn approx_bytes(&self) -> usize {
        let chunks_cap: usize = self.chunks.iter().map(Vec::capacity).sum();
        let open_bytes: usize = self
            .open_keys
            .iter()
            .map(|(k, v)| {
                k.capacity()
                    .saturating_add(v.line.as_ref().map_or(0, Vec::capacity))
                    .saturating_add(std::mem::size_of::<(String, OpenRow)>())
            })
            .sum();
        chunks_cap
            .saturating_add(self.chunks.capacity().saturating_mul(std::mem::size_of::<Vec<u8>>()))
            .saturating_add(self.escaped_keys.capacity())
            .saturating_add(self.entries.capacity().saturating_mul(std::mem::size_of::<IndexedRow>()))
            .saturating_add(self.table.capacity().saturating_mul(std::mem::size_of::<u32>()))
            .saturating_add(open_bytes)
    }

    fn set_tail_probe_from_slice(&mut self, bytes: &[u8]) {
        let keep = bytes.len().min(COMPACT_INDEX_PROBE_BYTES);
        self.tail_probe[..keep].copy_from_slice(&bytes[bytes.len() - keep..]);
        self.tail_probe_len = keep as u8;
    }

    fn update_tail_probe_from_append(&mut self, appended: &[u8]) {
        if appended.is_empty() {
            return;
        }
        if appended.len() >= COMPACT_INDEX_PROBE_BYTES {
            self.set_tail_probe_from_slice(appended);
            return;
        }
        let old_len = self.tail_probe_len as usize;
        let combined = old_len + appended.len();
        if combined <= COMPACT_INDEX_PROBE_BYTES {
            self.tail_probe[old_len..combined].copy_from_slice(appended);
            self.tail_probe_len = combined as u8;
        } else {
            let keep_old = COMPACT_INDEX_PROBE_BYTES - appended.len();
            self.tail_probe.copy_within(old_len - keep_old..old_len, 0);
            self.tail_probe[keep_old..COMPACT_INDEX_PROBE_BYTES].copy_from_slice(appended);
            self.tail_probe_len = COMPACT_INDEX_PROBE_BYTES as u8;
        }
    }

    fn slice(&self, row: &IndexedRow) -> &[u8] {
        let chunk = &self.chunks[row.chunk_idx as usize];
        let start = row.line_off as usize;
        let end = start.saturating_add(row.line_len as usize);
        &chunk[start..end]
    }

    fn key_bytes(&self, row: &IndexedRow) -> &[u8] {
        let start = row.key_off as usize;
        let end = start.saturating_add(row.key_len as usize);
        if row.is_escaped_key() {
            &self.escaped_keys[start..end]
        } else {
            &self.chunks[row.chunk_idx as usize][start..end]
        }
    }

    fn find_entry(&self, key: &[u8]) -> Option<usize> {
        if self.table.is_empty() {
            return None;
        }
        let mask = self.table.len() - 1;
        let mut slot = (fnv1a_64(key) as usize) & mask;
        loop {
            let raw = self.table[slot];
            if raw == COMPACT_INDEX_EMPTY_SLOT {
                return None;
            }
            let idx = raw as usize;
            if self.key_bytes(&self.entries[idx]) == key {
                return Some(idx);
            }
            slot = (slot + 1) & mask;
        }
    }

    fn ensure_table_capacity(&mut self, next_entries: usize, inserting: usize) {
        if !self.table.is_empty()
            && next_entries.saturating_mul(COMPACT_INDEX_LOAD_NUM)
                < self.table.len().saturating_mul(COMPACT_INDEX_LOAD_DEN)
        {
            return;
        }
        let mut next_slots = self
            .table
            .len()
            .saturating_mul(COMPACT_INDEX_TABLE_GROW)
            .max(COMPACT_INDEX_MIN_TABLE_SLOTS);
        while next_entries.saturating_mul(COMPACT_INDEX_LOAD_NUM)
            >= next_slots.saturating_mul(COMPACT_INDEX_LOAD_DEN)
        {
            next_slots = next_slots.saturating_mul(COMPACT_INDEX_TABLE_GROW);
        }
        let mut next_table = vec![COMPACT_INDEX_EMPTY_SLOT; next_slots];
        let mask = next_slots - 1;
        for (idx, row) in self.entries.iter().enumerate() {
            // Open slots have no stored line. The caller inserts the new terminal exactly once.
            if !row.is_terminal() || idx == inserting {
                continue;
            }
            let Ok(idx_u32) = u32::try_from(idx) else {
                continue;
            };
            let mut slot = (fnv1a_64(self.key_bytes(row)) as usize) & mask;
            while next_table[slot] != COMPACT_INDEX_EMPTY_SLOT {
                slot = (slot + 1) & mask;
            }
            next_table[slot] = idx_u32;
        }
        self.table = next_table;
    }

    fn insert_table_entry(&mut self, idx: usize, key: &[u8]) {
        let Ok(idx_u32) = u32::try_from(idx) else {
            return;
        };
        self.ensure_table_capacity(self.entries.len(), idx);
        let mask = self.table.len() - 1;
        let mut slot = (fnv1a_64(key) as usize) & mask;
        while self.table[slot] != COMPACT_INDEX_EMPTY_SLOT {
            slot = (slot + 1) & mask;
        }
        self.table[slot] = idx_u32;
    }

    fn push_terminal_row(
        &mut self,
        key: &[u8],
        line_no_nl: &[u8],
        final_terminal: bool,
        at: f64,
    ) -> Option<IndexedRow> {
        let key_len = u16::try_from(key.len()).ok()?;
        let line_len = u32::try_from(line_no_nl.len()).ok()?;
        let needed = line_no_nl.len().saturating_add(1);
        if self.chunk_bytes.saturating_add(needed) > COMPACT_INDEX_MAX_BYTES {
            return None;
        }
        let fits_last = self
            .chunks
            .last()
            .is_some_and(|c| c.len().saturating_add(needed) <= c.capacity());
        if !fits_last {
            if self.chunks.len() >= u8::MAX as usize {
                return None;
            }
            // Charge the unused ends too: a row cannot straddle chunks.
            let allocated: usize = self.chunks.iter().map(Vec::capacity).sum();
            let remaining = COMPACT_INDEX_MAX_BYTES.saturating_sub(allocated);
            if needed > remaining {
                return None;
            }
            let cap = needed.max(COMPACT_INDEX_CHUNK_BYTES).min(remaining);
            self.chunks.push(Vec::with_capacity(cap));
        }
        let chunk_idx = u8::try_from(self.chunks.len().checked_sub(1)?).ok()?;
        let chunk = self.chunks.last_mut()?;
        let line_off = u32::try_from(chunk.len()).ok()?;
        chunk.extend_from_slice(line_no_nl);
        chunk.push(b'\n');
        self.chunk_bytes = self.chunk_bytes.saturating_add(needed);

        let mut flags = ROW_FLAG_TERMINAL;
        if final_terminal {
            flags |= ROW_FLAG_FINAL_TERMINAL;
        }
        let key_off = match locate_unescaped_key_in_line(line_no_nl, key) {
            Some(rel) => line_off.checked_add(u32::try_from(rel).ok()?)?,
            None => {
                flags |= ROW_FLAG_ESCAPED_KEY;
                let off = u32::try_from(self.escaped_keys.len()).ok()?;
                self.escaped_keys.extend_from_slice(key);
                off
            }
        };
        Some(IndexedRow {
            at,
            line_off,
            line_len,
            key_off,
            key_len,
            chunk_idx,
            flags,
        })
    }

    /// Fold one self-appended row into the write-through index. Invalidates immediately on any
    /// generation or post-append length mismatch or memory cap.
    pub fn note_append(&mut self, op: &str, key: &str, rec: &AppendedRow) {
        if !self.valid {
            return;
        }
        // Check the generation *before* our write changes both timestamps and the tail.
        if self.stamp != Some(rec.before)
            || rec.before.id != rec.after.id
            || rec.before.len.checked_add(rec.bytes) != Some(rec.after.len)
        {
            self.invalidate();
            return;
        }
        self.stamp = Some(rec.after);
        self.update_tail_probe_from_append(&rec.line);

        let line_no_nl = match rec.line.strip_suffix(b"\n") {
            Some(stripped) => stripped,
            None => {
                self.all_canonical = false;
                &rec.line
            }
        };
        let final_terminal = matches!(op, "done" | "conflict");
        let terminal = final_terminal || op == "drop";
        let key_bytes = key.as_bytes();

        if !terminal {
            // Open (`pending`/`fail`) rows are NEVER buffered into append-only `chunks`: track the
            // live key and bounded latest line in `open_keys` (freed immediately on terminal).
            if let Some(slot) = self.open_keys.get(key).map(|o| o.slot) {
                self.dropped = self.dropped.saturating_add(1);
                self.set_open_row(key, slot, line_no_nl);
            } else if let Some(idx) = self.find_entry(key_bytes) {
                self.dropped = self.dropped.saturating_add(1);
                // A redelivery reopens a weak drop. Keep its key in the table until replaced;
                // `open_keys` overrides slot `idx` during fast-path compaction while open.
                if !self.entries[idx].is_final_terminal() {
                    self.set_open_row(key, idx, line_no_nl);
                }
            } else if self.entry_count() >= COMPACT_INDEX_MAX_ENTRIES {
                self.invalidate();
            } else {
                self.reserve_open(key, line_no_nl);
            }
            return;
        }

        let slot = self.remove_open_row(key).or_else(|| self.find_entry(key_bytes));
        if let Some(idx) = slot {
            self.dropped = self.dropped.saturating_add(1);
            if self.entries[idx].is_final_terminal() {
                return;
            }
        } else if self.entry_count() >= COMPACT_INDEX_MAX_ENTRIES {
            self.invalidate();
            return;
        }
        let Some(row) = self.push_terminal_row(key_bytes, line_no_nl, final_terminal, rec.at)
        else {
            self.invalidate();
            return;
        };
        if let Some(idx) = slot {
            let indexed = self.entries[idx].is_terminal();
            self.entries[idx] = row;
            if !indexed {
                self.insert_table_entry(idx, key_bytes);
            }
        } else {
            let idx = self.entries.len();
            self.entries.push(row);
            self.insert_table_entry(idx, key_bytes);
        }
    }
}

fn verify_tail_probe(file: &mut std::fs::File, disk_len: u64, expected: &[u8]) -> bool {
    if disk_len == 0 {
        return expected.is_empty();
    }
    if expected.is_empty() || (expected.len() as u64) > disk_len {
        return false;
    }
    let start = disk_len - expected.len() as u64;
    if file.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut got = [0u8; COMPACT_INDEX_PROBE_BYTES];
    let slot = &mut got[..expected.len()];
    file.read_exact(slot).is_ok() && slot == expected
}

/// Seed `index` from a freshly canonicalized journal matching `file` on disk.
fn seed_index_from_canonical<'a>(
    stamp: JournalStamp,
    disk_bytes: &[u8],
    rows: impl Iterator<Item = (&'a [u8], &'a [u8], bool, bool, f64)>,
    expected_entries: usize,
    index: &mut CompactIndex,
) {
    if expected_entries > COMPACT_INDEX_MAX_ENTRIES {
        index.invalidate();
        return;
    }
    let mut next = CompactIndex::default();
    next.entries.reserve_exact(expected_entries);
    for (key, line, final_terminal, terminal, at) in rows {
        if !terminal {
            let Ok(k_str) = std::str::from_utf8(key) else {
                index.invalidate();
                return;
            };
            next.reserve_open(k_str, line);
            continue;
        }
        let Some(row) = next.push_terminal_row(key, line, final_terminal, at) else {
            index.invalidate();
            return;
        };
        let idx = next.entries.len();
        next.entries.push(row);
        next.insert_table_entry(idx, key);
    }
    next.set_tail_probe_from_slice(disk_bytes);
    next.stamp = Some(stamp);
    next.dropped = 0;
    next.all_canonical = true;
    next.valid = true;
    *index = next;
}

/// Compact `after-effects.jsonl` using `index` when the generation and the 64-byte tail
/// probe verify the file on disk matches our write-through state (reading only <= 64 B instead of
/// the whole multi-MiB journal). Falls back transparently to full disk compaction on cold start,
/// external writes/rotations, symlinks, or open rows, and re-seeds `index` afterward.
pub fn compact_with_index(
    state_root: &Path,
    retain_s: f64,
    now: f64,
    index: &mut CompactIndex,
) -> Option<CompactResult> {
    let file = path(state_root);
    let mut fh = match open_no_follow(&file, std::fs::OpenOptions::new().read(true), false) {
        Ok(f) => f,
        Err(_) => {
            index.invalidate();
            return None;
        }
    };
    let meta = match fh.metadata() {
        Ok(m) if m.file_type().is_file() => m,
        _ => {
            index.invalidate();
            return None;
        }
    };
    let stamp = JournalStamp::from_meta(&meta);
    let disk_len = stamp.len;

    // Fast path: index matches file generation and 64-byte tail probe, and all live open rows
    // (if any) are buffered within budget. Total disk read is <= 64 bytes.
    if index.valid
        && index.open_unbuffered == 0
        && index.stamp == Some(stamp)
        && verify_tail_probe(&mut fh, disk_len, &index.tail_probe[..index.tail_probe_len as usize])
    {
        drop(fh);
        let open_by_slot: HashMap<usize, (&str, &[u8])> = if index.open_keys.is_empty() {
            HashMap::new()
        } else {
            let mut m = HashMap::with_capacity(index.open_keys.len());
            for (k, open) in &index.open_keys {
                if let Some(line) = open.line.as_deref() {
                    m.insert(open.slot, (k.as_str(), line));
                }
            }
            m
        };
        let mut oldest_terminal_at: Option<f64> = None;
        let mut kept_bytes: usize = 0;
        let mut expired: usize = 0;
        let mut surviving: usize = 0;
        for (idx, entry) in index.entries.iter().enumerate() {
            if let Some(&(_, line)) = open_by_slot.get(&idx) {
                kept_bytes = kept_bytes.saturating_add(line.len()).saturating_add(1);
                surviving += 1;
                continue;
            }
            debug_assert!(entry.is_terminal(), "non-open slot on the fast path must be terminal");
            if now - entry.at > retain_s {
                expired += 1;
                continue;
            }
            oldest_terminal_at = Some(match oldest_terminal_at {
                Some(cur) => cur.min(entry.at),
                None => entry.at,
            });
            kept_bytes = kept_bytes.saturating_add(entry.line_len as usize).saturating_add(1);
            surviving += 1;
        }
        let total_dropped = index.dropped.saturating_add(expired);
        if total_dropped == 0 && index.all_canonical && kept_bytes as u64 == disk_len {
            return Some(CompactResult {
                before_bytes: disk_len,
                after_bytes: disk_len,
                dropped: 0,
                rewrote: false,
                oldest_terminal_at,
            });
        }
        // Build compacted output in one contiguous mmap-sized pass.
        let mut out = Vec::with_capacity(kept_bytes);
        for (idx, entry) in index.entries.iter().enumerate() {
            if let Some(&(_, line)) = open_by_slot.get(&idx) {
                out.extend_from_slice(line);
                out.push(b'\n');
                continue;
            }
            if now - entry.at > retain_s {
                continue;
            }
            out.extend_from_slice(index.slice(entry));
            out.push(b'\n');
        }
        if !stamp.matches_path(&file) || replace_atomic(&file, &out, ReplaceOptions { mode: 0o600 }).is_err() {
            index.invalidate();
            return None;
        }
        let after_bytes = out.len() as u64;
        // Rebuild compact chunked index from surviving entries (zero per-key String allocations
        // for terminal rows; live open rows re-inserted within open budget).
        let mut next = CompactIndex::default();
        if let Some(replacement) = JournalStamp::at_path(&file, after_bytes) {
            next.entries.reserve_exact(surviving);
            let mut ok = surviving <= COMPACT_INDEX_MAX_ENTRIES;
            if ok {
                for (idx, entry) in index.entries.iter().enumerate() {
                    if let Some(&(k_str, line)) = open_by_slot.get(&idx) {
                        next.reserve_open(k_str, line);
                        continue;
                    }
                    if now - entry.at > retain_s {
                        continue;
                    }
                    let key = index.key_bytes(entry);
                    let slice = index.slice(entry);
                    let Some(row) = next.push_terminal_row(key, slice, entry.is_final_terminal(), entry.at) else {
                        ok = false;
                        break;
                    };
                    let new_idx = next.entries.len();
                    next.entries.push(row);
                    next.insert_table_entry(new_idx, key);
                }
            }
            if ok {
                next.set_tail_probe_from_slice(&out);
                next.stamp = Some(replacement);
                next.dropped = 0;
                next.all_canonical = true;
                next.valid = true;
                *index = next;
            } else {
                index.invalidate();
            }
        } else {
            index.invalidate();
        }
        return Some(CompactResult {
            before_bytes: disk_len,
            after_bytes,
            dropped: total_dropped,
            rewrote: true,
            oldest_terminal_at,
        });
    }

    // Fallback path: read the already-opened regular fd from offset 0 (no second open, no symlink
    // TOCTOU), compact with identical semantics, and seed `index` from the canonical result.
    index.invalidate();
    if fh.seek(SeekFrom::Start(0)).is_err() {
        return None;
    }
    let mut bytes = Vec::with_capacity(usize::try_from(disk_len).unwrap_or(0));
    if fh.read_to_end(&mut bytes).is_err() || bytes.len() as u64 != disk_len {
        return None;
    }
    drop(fh);
    compact_bytes_and_seed(&file, bytes, retain_s, now, Some((index, stamp)))
}

/// Rewrite the journal keeping, per key, its latest row when the key is still open or its terminal
/// row is inside the retention window — skipping disk rewrite completely when zero rows would be
/// dropped and the file is already canonical.
pub fn compact_with_stats(state_root: &Path, retain_s: f64, now: f64) -> Option<CompactResult> {
    let file = path(state_root);
    let bytes = read_regular(&file).ok()?;
    compact_bytes_and_seed(&file, bytes, retain_s, now, None)
}

fn compact_bytes_and_seed(
    file: &Path,
    bytes: Vec<u8>,
    retain_s: f64,
    now: f64,
    index: Option<(&mut CompactIndex, JournalStamp)>,
) -> Option<CompactResult> {
    let before_bytes = bytes.len() as u64;
    let text = String::from_utf8_lossy(&bytes);
    // Size the index above glibc's 128 KiB MMAP_THRESHOLD on large journals so the temporary hash
    // table and row slice table go straight to mmap/munmap on drop instead of fragmenting arenas.
    let est = if bytes.len() >= COMPACT_MIN_BYTES as usize {
        (bytes.len() / 128).min(1 << 20)
    } else {
        0
    };
    let mut by_key: HashMap<Cow<'_, str>, usize> = HashMap::with_capacity(est);
    let mut kept: Vec<KeptRow<'_>> = Vec::with_capacity(est);
    let mut dropped: usize = 0;
    for line in text.lines() {
        let Ok(row) = serde_json::from_str::<CompactRow<'_>>(line) else {
            dropped += 1;
            continue;
        };
        let Some(key) = row.k else {
            dropped += 1;
            continue;
        };
        let op = row.op.as_deref().unwrap_or("");
        let final_terminal = matches!(op, "done" | "conflict");
        let terminal = final_terminal || op == "drop";
        let at = row.at.unwrap_or(0.0);
        let entry = KeptRow { line, final_terminal, terminal, at };
        if let Some(&idx) = by_key.get(&key) {
            dropped += 1;
            if kept[idx].final_terminal {
                continue;
            }
            kept[idx] = entry;
        } else {
            let idx = kept.len();
            kept.push(entry);
            by_key.insert(key, idx);
        }
    }
    let mut oldest_terminal_at: Option<f64> = None;
    let mut kept_bytes: usize = 0;
    let mut surviving_keys: usize = 0;
    for entry in &kept {
        if entry.terminal && now - entry.at > retain_s {
            dropped += 1;
            continue;
        }
        surviving_keys += 1;
        if entry.terminal {
            oldest_terminal_at = Some(match oldest_terminal_at {
                Some(cur) => cur.min(entry.at),
                None => entry.at,
            });
        }
        kept_bytes += entry.line.len() + 1;
    }
    // Zero-drop fast path: every line survived verbatim in order with valid UTF-8 and `\n`
    // endings, so rewriting would produce identical bytes. Skip allocation and replace_atomic.
    if dropped == 0 && matches!(text, Cow::Borrowed(_)) && kept_bytes == bytes.len() {
        if let Some((index, stamp)) = index {
            if !stamp.matches_path(file) {
                return None;
            }
            let mut key_by_idx: Vec<Option<&str>> = vec![None; kept.len()];
            for (k, &idx) in &by_key {
                if idx < key_by_idx.len() {
                    key_by_idx[idx] = Some(k.as_ref());
                }
            }
            let iter = kept.iter().enumerate().filter_map(|(idx, entry)| {
                let k = key_by_idx[idx]?;
                Some((k.as_bytes(), entry.line.as_bytes(), entry.final_terminal, entry.terminal, entry.at))
            });
            seed_index_from_canonical(stamp, &bytes, iter, surviving_keys, index);
        }
        return Some(CompactResult {
            before_bytes,
            after_bytes: before_bytes,
            dropped: 0,
            rewrote: false,
            oldest_terminal_at,
        });
    }
    let mut out = Vec::with_capacity(kept_bytes);
    for entry in &kept {
        if entry.terminal && now - entry.at > retain_s {
            continue;
        }
        out.extend_from_slice(entry.line.as_bytes());
        out.push(b'\n');
    }
    if index.as_ref().is_some_and(|(_, stamp)| !stamp.matches_path(file)) {
        return None;
    }
    replace_atomic(file, &out, ReplaceOptions { mode: 0o600 }).ok()?;
    let after_bytes = out.len() as u64;
    if let Some((index, _)) = index {
        let mut key_by_idx: Vec<Option<&str>> = vec![None; kept.len()];
        for (k, &idx) in &by_key {
            if idx < key_by_idx.len() {
                key_by_idx[idx] = Some(k.as_ref());
            }
        }
        let iter = kept.iter().enumerate().filter_map(|(idx, entry)| {
            if entry.terminal && now - entry.at > retain_s {
                return None;
            }
            let k = key_by_idx[idx]?;
            Some((k.as_bytes(), entry.line.as_bytes(), entry.final_terminal, entry.terminal, entry.at))
        });
        if let Some(replacement) = JournalStamp::at_path(file, after_bytes) {
            seed_index_from_canonical(replacement, &out, iter, surviving_keys, index);
        }
    }
    Some(CompactResult {
        before_bytes,
        after_bytes,
        dropped,
        rewrote: true,
        oldest_terminal_at,
    })
}

pub fn compact(state_root: &Path, retain_s: f64, now: f64) -> bool {
    compact_with_stats(state_root, retain_s, now).is_some()
}

/// Whether compaction is warranted under [`CompactPolicy::default()`] based on what compaction can
/// remove — newly appended bytes since the last compaction or retained terminal rows whose
/// retention window has expired — rather than raw retained file size alone.
pub fn compact_due(
    state_root: &Path,
    wm: &CompactWatermark,
    retain_s: f64,
    now_instant: Instant,
    now_epoch: f64,
) -> bool {
    compact_due_with_policy(
        state_root,
        wm,
        retain_s,
        &CompactPolicy::default(),
        now_instant,
        now_epoch,
    )
}

/// Whether compaction is warranted under `policy` based on what compaction can remove — newly
/// appended bytes since the last compaction or retained terminal rows whose retention window has
/// expired — rather than raw retained file size alone.
pub fn compact_due_with_policy(
    state_root: &Path,
    wm: &CompactWatermark,
    retain_s: f64,
    policy: &CompactPolicy,
    now_instant: Instant,
    now_epoch: f64,
) -> bool {
    let Ok(meta) = std::fs::metadata(path(state_root)) else {
        return false;
    };
    let len = meta.len();
    if len < policy.min_bytes {
        return false;
    }
    let Some(last_at) = wm.compacted_at else {
        // First compaction pass in this process: inspect once to seed the baseline and reap any
        // pre-existing superseded/expired rows (`compact_with_stats` skips writing if 0 drop).
        return true;
    };
    let elapsed = now_instant.saturating_duration_since(last_at);
    let grown = len.saturating_sub(wm.compacted_bytes);

    // Growth trigger: wait until newly appended bytes reach at least half the last compacted
    // retained baseline (floored at policy.min_bytes, capped at policy.burst_bytes), rate-limited
    // by policy.min_interval unless runaway burst growth exceeds the safety cap. This keeps
    // compaction write amplification bounded on multi-MiB retained journals instead of rewriting
    // the full retained set every policy.min_bytes (256 KiB) of new appends.
    let growth_threshold = policy
        .min_bytes
        .max(wm.compacted_bytes / 2)
        .min(policy.burst_bytes);
    if grown >= growth_threshold && elapsed >= policy.min_interval {
        return true;
    }
    let burst_cap = wm.compacted_bytes.saturating_mul(2).max(policy.burst_bytes);
    if grown >= burst_cap {
        return true;
    }

    // Periodic retention sweep: once policy.max_interval has elapsed and at least one retained
    // terminal row is old enough to expire.
    if elapsed >= policy.max_interval {
        let has_expired = match (wm.oldest_terminal_at, wm.compacted_at_epoch) {
            (Some(oldest), _) => now_epoch - oldest > retain_s,
            (None, Some(ep)) => grown > 0 && now_epoch - ep > retain_s,
            (None, None) => false,
        };
        if has_expired {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_terminal_once_and_later_pending_rows_are_ignored() {
        let dir = std::env::temp_dir().join(format!("afterfx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(journal(&dir, "k1", "t1", &sample()));
        assert!(mark(&dir, "k1", "t1", "done", None));
        // A retried call journals another pending for the same key: the done row answers it.
        assert!(journal(&dir, "k1", "t2", &sample()));
        let scan = scan(&dir);
        let st = &scan.keys["k1"];
        assert_eq!(st.terminal.as_deref(), Some("done"));
        assert!(scan.open.is_empty(), "a terminal key is never open: {:?}", scan.open);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failures_count_attempts_and_fail_rows_keep_the_wire() {
        let dir = std::env::temp_dir().join(format!("afterfx-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        journal(&dir, "k2", "t1", &sample());
        fail(&dir, "k2", "t1", 1, "io", &sample());
        let st = &scan(&dir).keys["k2"];
        assert_eq!(st.attempts, 1);
        assert!(st.wire.is_some(), "a fail row repeats the settlement for the retry");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_keeps_terminal_done_and_conflict_over_later_pending() {
        let dir = std::env::temp_dir().join(format!("afterfx-compact-term-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(journal(&dir, "k_done", "t1", &sample()));
        assert!(mark(&dir, "k_done", "t1", "done", None));
        assert!(journal(&dir, "k_done", "t2", &sample()));
        assert!(journal(&dir, "k_conf", "t1", &sample()));
        assert!(mark(&dir, "k_conf", "t1", "conflict", Some("exhausted")));
        assert!(journal(&dir, "k_conf", "t2", &sample()));
        assert!(compact(&dir, 3600.0, now()));
        let sc = scan(&dir);
        assert_eq!(sc.keys["k_done"].terminal.as_deref(), Some("done"));
        assert_eq!(sc.keys["k_conf"].terminal.as_deref(), Some("conflict"));
        assert!(sc.open.is_empty(), "terminal keys must not resurrect across compact: {:?}", sc.open);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_and_scan_keep_retrying_fail_rows_open_and_clear_weak_drop() {
        let dir = std::env::temp_dir().join(format!("afterfx-compact-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(journal(&dir, "k_retry", "t1", &sample()));
        assert!(fail(&dir, "k_retry", "t1", 2, "transient", &sample()));
        assert!(journal(&dir, "k_drop", "t3", &sample()));
        assert!(mark(&dir, "k_drop", "t3", "drop", None));
        assert!(journal(&dir, "k_drop", "t4", &sample()));
        assert!(compact(&dir, 3600.0, now()));
        let sc = scan(&dir);
        assert!(sc.open.iter().any(|k| k == "k_retry"), "compacted fail row must remain open: {:?}", sc.open);
        assert_eq!(sc.keys["k_retry"].attempts, 2);
        assert_eq!(sc.keys["k_retry"].token.as_deref(), Some("t1"));
        assert!(sc.keys["k_retry"].wire.is_some());
        assert!(sc.open.iter().any(|k| k == "k_drop"), "redelivered pending reopens weak drop: {:?}", sc.open);
        assert_eq!(sc.keys["k_drop"].terminal, None);
        assert_eq!(sc.keys["k_drop"].token.as_deref(), Some("t4"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_borrows_unescaped_rows_handles_escapes_and_drops_expired_or_torn() {
        let dir = std::env::temp_dir().join(format!("afterfx-compact-borrow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = path(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let line_plain = r#"{"op":"done","k":"plain_key","t":"t1","at":1000.0}"#;
        let row: CompactRow<'_> = serde_json::from_str(line_plain).unwrap();
        assert!(matches!(row.op, Some(Cow::Borrowed("done"))));
        assert!(matches!(row.k, Some(Cow::Borrowed("plain_key"))));
        assert_eq!(row.at, Some(1000.0));

        let raw = concat!(
            "{\"op\":\"done\",\"k\":\"expired\",\"t\":\"t0\",\"at\":100.0}\n",
            "{\"op\":\"pending\",\"k\":\"esc\\\"key\",\"t\":\"t1\",\"at\":990.0}\n",
            "{\"op\":\"done\",\"k\":\"esc\\\"key\",\"t\":\"t1\",\"at\":995.0}\n",
            "{\"op\":\"done\",\"k\":\"plain_key\",\"t\":\"t2\",\"at\":996.0}\n",
            "{\"op\":\"pending\",\"k\":\"torn_line\n",
            "{\"op\":\"pending\",\"k\":\"plain_key\",\"t\":\"t3\",\"at\":999.0}\n"
        );
        std::fs::write(&file, raw).unwrap();
        assert!(compact(&dir, 600.0, 1000.0));
        let sc = scan(&dir);
        assert!(!sc.keys.contains_key("expired"), "expired terminal row must be pruned");
        assert!(!sc.keys.contains_key("torn_line"), "torn JSON line must be skipped");
        assert_eq!(sc.keys["esc\"key"].terminal.as_deref(), Some("done"));
        assert_eq!(sc.keys["plain_key"].terminal.as_deref(), Some("done"));
        assert!(sc.open.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_skips_rewrite_on_zero_droppable_rows_and_compact_due_waits_for_delta_or_expiry() {
        use std::os::unix::fs::MetadataExt as _;

        let dir = std::env::temp_dir().join(format!("afterfx-compact-due-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = path(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();

        let retain_s = 3600.0;
        let t0 = Instant::now();
        let e0 = 10_000.0;

        // Below COMPACT_MIN_BYTES: never due even on cold start.
        std::fs::write(&file, "{\"op\":\"done\",\"k\":\"k0\",\"t\":\"t0\",\"at\":9900.0}\n").unwrap();
        let mut wm = CompactWatermark::default();
        assert!(!compact_due(&dir, &wm, retain_s, t0, e0));

        // Build a > 256 KiB (~300 KiB) journal full of retained (< 1h) unique terminal rows.
        let mut buf = String::new();
        let mut idx = 0usize;
        let pad_why = "x".repeat(80);
        while buf.len() < (COMPACT_MIN_BYTES as usize + 44 * 1024) {
            let at = e0 - 1000.0 + (idx as f64) * 0.01;
            let row = serde_json::json!({
                "op": "done",
                "k": format!("retained_{idx:05}"),
                "t": format!("t{idx}"),
                "why": pad_why,
                "at": at,
            });
            buf.push_str(&row.to_string());
            buf.push('\n');
            idx += 1;
        }
        std::fs::write(&file, &buf).unwrap();
        let ino_before = std::fs::metadata(&file).unwrap().ino();
        let len_before = std::fs::metadata(&file).unwrap().len();

        // Cold start: due once to inspect and seed the watermark.
        assert!(compact_due(&dir, &wm, retain_s, t0, e0));
        let res = compact_with_stats(&dir, retain_s, e0).expect("compact succeeds");
        assert_eq!(res.dropped, 0, "no rows are superseded or expired");
        assert!(!res.rewrote, "zero-drop journal must skip replace_atomic (0 bytes written)");
        assert_eq!(res.after_bytes, len_before);
        assert_eq!(std::fs::metadata(&file).unwrap().ino(), ino_before, "inode must not change on zero-drop skip");
        assert!(res.oldest_terminal_at.is_some_and(|oldest| (oldest - (e0 - 1000.0)).abs() < 0.05));
        wm.record(&res, t0, e0, std::fs::metadata(&file).unwrap().modified().ok());

        // Subsequent ticks (+2s, +30s, +60s, +300s) with 0 new bytes and 0 expired rows: NOT due!
        assert!(!compact_due(&dir, &wm, retain_s, t0 + Duration::from_secs(2), e0 + 2.0));
        assert!(!compact_due(&dir, &wm, retain_s, t0 + Duration::from_secs(30), e0 + 30.0));
        assert!(!compact_due(&dir, &wm, retain_s, t0 + COMPACT_MIN_INTERVAL, e0 + 60.0));
        assert!(!compact_due(&dir, &wm, retain_s, t0 + COMPACT_MAX_INTERVAL, e0 + 300.0));

        // Append >= COMPACT_MIN_BYTES of superseded pending+done rows:
        // NOT due inside COMPACT_MIN_INTERVAL (+10s), DUE once COMPACT_MIN_INTERVAL (+60s) elapses.
        let mut extra = String::new();
        let mut dup = 0usize;
        let pad_pending = "p".repeat(120);
        while extra.len() < COMPACT_MIN_BYTES as usize + 8192 {
            let at = e0 + 10.0;
            let k = format!("dup_{dup:05}");
            let t = format!("t{dup}");
            let p_row = serde_json::json!({"op": "pending", "k": k, "t": t, "pad": pad_pending, "at": at});
            let d_row = serde_json::json!({"op": "done", "k": k, "t": t, "at": at});
            extra.push_str(&p_row.to_string());
            extra.push('\n');
            extra.push_str(&d_row.to_string());
            extra.push('\n');
            dup += 1;
        }
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
            f.write_all(extra.as_bytes()).unwrap();
        }
        assert!(!compact_due(&dir, &wm, retain_s, t0 + Duration::from_secs(10), e0 + 10.0));
        assert!(compact_due(&dir, &wm, retain_s, t0 + COMPACT_MIN_INTERVAL, e0 + 60.0));

        let t1 = t0 + COMPACT_MIN_INTERVAL;
        let e1 = e0 + 60.0;
        let res2 = compact_with_stats(&dir, retain_s, e1).expect("growth compact succeeds");
        assert!(res2.rewrote, "superseded pending rows must be compacted");
        assert_eq!(res2.dropped, dup, "every superseded pending row must be dropped");
        assert!(res2.after_bytes < res2.before_bytes);
        wm.record(&res2, t1, e1, std::fs::metadata(&file).unwrap().modified().ok());
        // 2s later: not due again.
        assert!(!compact_due(&dir, &wm, retain_s, t1 + Duration::from_secs(2), e1 + 2.0));

        // Periodic retention sweep with 0 new bytes: once oldest retained row ages past retain_s
        // AND COMPACT_MAX_INTERVAL has elapsed, compact_due fires and reaps expired rows.
        let expire_wait = Duration::from_secs(2700); // oldest was at e0-1000, now e1+2700 = e0+2760 -> age 3760 > 3600
        let t2 = t1 + expire_wait;
        let e2 = e1 + expire_wait.as_secs_f64();
        assert!(compact_due(&dir, &wm, retain_s, t2, e2));
        let res3 = compact_with_stats(&dir, retain_s, e2).expect("expiry compact succeeds");
        assert!(res3.rewrote);
        assert!(res3.dropped >= idx, "all initial retained rows must expire past retain_s: {res3:?}");
        assert!(res3.after_bytes < res3.before_bytes);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_due_waits_for_doubling_past_last_compacted_watermark() {
        let dir = std::env::temp_dir().join(format!("afterfx-compact-burst-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = path(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();

        let t0 = Instant::now();
        let e0 = 20_000.0;
        let retain_s = 3600.0;

        // Below COMPACT_MIN_BYTES: never due, even with an empty watermark.
        std::fs::write(&file, vec![b'a'; (COMPACT_MIN_BYTES - 1) as usize]).unwrap();
        let empty_wm = CompactWatermark::default();
        assert!(!compact_due(&dir, &empty_wm, retain_s, t0, e0));

        // At COMPACT_MIN_BYTES with an empty watermark (cold start): due once.
        std::fs::write(&file, vec![b'a'; COMPACT_MIN_BYTES as usize]).unwrap();
        assert!(compact_due(&dir, &empty_wm, retain_s, t0, e0));

        // Once watermark is recorded at 256 KiB, a +44 KiB file is NOT due even past COMPACT_MIN_INTERVAL.
        let wm = CompactWatermark {
            compacted_bytes: COMPACT_MIN_BYTES,
            compacted_at: Some(t0),
            compacted_at_epoch: Some(e0),
            oldest_terminal_at: Some(e0),
            compacted_mtime: None,
        };
        std::fs::write(&file, vec![b'a'; (COMPACT_MIN_BYTES + 44 * 1024) as usize]).unwrap();
        assert!(!compact_due(&dir, &wm, retain_s, t0 + COMPACT_MIN_INTERVAL, e0 + 60.0));

        // At 2 * COMPACT_MIN_BYTES (+256 KiB grown): waits for COMPACT_MIN_INTERVAL (not due at +2s),
        // then becomes due once COMPACT_MIN_INTERVAL elapses.
        std::fs::write(&file, vec![b'a'; (COMPACT_MIN_BYTES * 2) as usize]).unwrap();
        assert!(!compact_due(&dir, &wm, retain_s, t0 + Duration::from_secs(2), e0 + 2.0));
        assert!(compact_due(&dir, &wm, retain_s, t0 + COMPACT_MIN_INTERVAL, e0 + 60.0));

        // Runaway burst past COMPACT_BURST_BYTES triggers early even inside COMPACT_MIN_INTERVAL.
        std::fs::write(&file, vec![b'a'; (COMPACT_MIN_BYTES + COMPACT_BURST_BYTES) as usize]).unwrap();
        assert!(compact_due(&dir, &wm, retain_s, t0 + Duration::from_secs(2), e0 + 2.0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_and_retry_policies_read_settings_and_clamp_invariants() {
        let empty = BTreeMap::new();
        assert_eq!(CompactPolicy::from_settings(&empty), CompactPolicy::default());
        assert_eq!(RetryBackoffPolicy::from_settings(&empty), RetryBackoffPolicy::default());

        // Non-positive or non-integer values fall back cleanly to defaults.
        let mut bad = BTreeMap::new();
        bad.insert(COMPACT_MIN_BYTES_KEY.into(), Value::from(0));
        bad.insert(COMPACT_MIN_INTERVAL_KEY.into(), Value::from(-5));
        bad.insert(COMPACT_BURST_BYTES_KEY.into(), Value::from("nope"));
        bad.insert(COMPACT_MAX_INTERVAL_KEY.into(), Value::Null);
        bad.insert(RETRY_BASE_BACKOFF_KEY.into(), Value::from(0));
        bad.insert(RETRY_MAX_BACKOFF_KEY.into(), Value::from(false));
        assert_eq!(CompactPolicy::from_settings(&bad), CompactPolicy::default());
        assert_eq!(RetryBackoffPolicy::from_settings(&bad), RetryBackoffPolicy::default());

        // Custom values with inverted bounds clamp safely: burst >= min_bytes,
        // max_interval >= min_interval, retry.max >= retry.base.
        let mut inverted = BTreeMap::new();
        inverted.insert(COMPACT_MIN_BYTES_KEY.into(), Value::from(100_000u64));
        inverted.insert(COMPACT_BURST_BYTES_KEY.into(), Value::from(40_000u64));
        inverted.insert(COMPACT_MIN_INTERVAL_KEY.into(), Value::from(90u64));
        inverted.insert(COMPACT_MAX_INTERVAL_KEY.into(), Value::from(30u64));
        inverted.insert(RETRY_BASE_BACKOFF_KEY.into(), Value::from(45u64));
        inverted.insert(RETRY_MAX_BACKOFF_KEY.into(), Value::from(10u64));
        let cp = CompactPolicy::from_settings(&inverted);
        assert_eq!(cp.min_bytes, 100_000);
        assert_eq!(cp.burst_bytes, 100_000);
        assert_eq!(cp.min_interval, Duration::from_secs(90));
        assert_eq!(cp.max_interval, Duration::from_secs(90));

        let rp = RetryBackoffPolicy::from_settings(&inverted);
        assert_eq!(rp.base, Duration::from_secs(45));
        assert_eq!(rp.max, Duration::from_secs(45));
        assert_eq!(rp.arm_backoff(None), Duration::from_secs(45));
        assert_eq!(rp.next_backoff(Some(Duration::from_secs(45))), Duration::from_secs(45));
    }

    #[test]
    fn compact_due_with_policy_honors_custom_bytes_intervals_and_burst_settings() {
        let dir = std::env::temp_dir().join(format!("afterfx-policy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = path(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();

        let mut settings = BTreeMap::new();
        settings.insert(COMPACT_MIN_BYTES_KEY.into(), Value::from(8 * 1024u64));
        settings.insert(COMPACT_MIN_INTERVAL_KEY.into(), Value::from(10u64));
        settings.insert(COMPACT_BURST_BYTES_KEY.into(), Value::from(32 * 1024u64));
        settings.insert(COMPACT_MAX_INTERVAL_KEY.into(), Value::from(25u64));
        let policy = CompactPolicy::from_settings(&settings);

        let t0 = Instant::now();
        let e0 = 50_000.0;
        let retain_s = 3600.0;

        // Cold start respects custom min_bytes (8 KiB, not 256 KiB).
        std::fs::write(&file, vec![b'a'; 8 * 1024 - 1]).unwrap();
        assert!(!compact_due_with_policy(&dir, &CompactWatermark::default(), retain_s, &policy, t0, e0));
        std::fs::write(&file, vec![b'a'; 8 * 1024]).unwrap();
        assert!(compact_due_with_policy(&dir, &CompactWatermark::default(), retain_s, &policy, t0, e0));

        let wm = CompactWatermark {
            compacted_bytes: 8 * 1024,
            compacted_at: Some(t0),
            compacted_at_epoch: Some(e0),
            oldest_terminal_at: Some(e0 - 3590.0),
            compacted_mtime: None,
        };

        // +8 KiB growth waits for custom min_interval (10 s), not 60 s.
        std::fs::write(&file, vec![b'a'; 16 * 1024]).unwrap();
        assert!(!compact_due_with_policy(&dir, &wm, retain_s, &policy, t0 + Duration::from_secs(9), e0 + 9.0));
        assert!(compact_due_with_policy(&dir, &wm, retain_s, &policy, t0 + Duration::from_secs(10), e0 + 10.0));

        // Burst past custom burst_bytes (32 KiB, not 8 MiB) fires inside min_interval.
        std::fs::write(&file, vec![b'a'; 8 * 1024 + 32 * 1024]).unwrap();
        assert!(compact_due_with_policy(&dir, &wm, retain_s, &policy, t0 + Duration::from_secs(2), e0 + 2.0));

        // Expiry sweep with 0 growth fires at custom max_interval (25 s), not 300 s.
        std::fs::write(&file, vec![b'a'; 8 * 1024]).unwrap();
        assert!(!compact_due_with_policy(&dir, &wm, retain_s, &policy, t0 + Duration::from_secs(24), e0 + 24.0));
        assert!(compact_due_with_policy(&dir, &wm, retain_s, &policy, t0 + Duration::from_secs(25), e0 + 25.0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_due_scales_growth_threshold_with_large_retained_watermark() {
        let dir = std::env::temp_dir().join(format!("afterfx-scale-wm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = path(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();

        let t0 = Instant::now();
        let e0 = 80_000.0;
        let retain_s = 3600.0;

        // With a 2 MiB retained watermark (live-hub steady state), growth_threshold = max(256 KiB, 1 MiB) = 1 MiB.
        let base_bytes = 2 * 1024 * 1024u64;
        let wm = CompactWatermark {
            compacted_bytes: base_bytes,
            compacted_at: Some(t0),
            compacted_at_epoch: Some(e0),
            oldest_terminal_at: Some(e0 - 100.0),
            compacted_mtime: None,
        };

        // +256 KiB and +512 KiB grown must NOT trigger compaction even past COMPACT_MIN_INTERVAL.
        for delta in [COMPACT_MIN_BYTES, 512 * 1024] {
            std::fs::write(&file, vec![b'a'; (base_bytes + delta) as usize]).unwrap();
            assert!(
                !compact_due(&dir, &wm, retain_s, t0 + COMPACT_MIN_INTERVAL, e0 + 60.0),
                "2 MiB journal must not rewrite after only {delta} B growth"
            );
        }

        // At +1 MiB (half of 2 MiB watermark): waits for COMPACT_MIN_INTERVAL, then fires.
        std::fs::write(&file, vec![b'a'; (base_bytes + base_bytes / 2) as usize]).unwrap();
        assert!(!compact_due(&dir, &wm, retain_s, t0 + Duration::from_secs(10), e0 + 10.0));
        assert!(compact_due(&dir, &wm, retain_s, t0 + COMPACT_MIN_INTERVAL, e0 + 60.0));

        // On a very large (20 MiB) watermark, growth_threshold caps at COMPACT_BURST_BYTES (8 MiB).
        let huge_base = 20 * 1024 * 1024u64;
        let huge_wm = CompactWatermark {
            compacted_bytes: huge_base,
            compacted_at: Some(t0),
            compacted_at_epoch: Some(e0),
            oldest_terminal_at: Some(e0 - 100.0),
            compacted_mtime: None,
        };
        let f = std::fs::File::create(&file).unwrap();
        f.set_len(huge_base + COMPACT_BURST_BYTES - 1).unwrap();
        assert!(!compact_due(&dir, &huge_wm, retain_s, t0 + COMPACT_MIN_INTERVAL, e0 + 60.0));
        f.set_len(huge_base + COMPACT_BURST_BYTES).unwrap();
        assert!(compact_due(&dir, &huge_wm, retain_s, t0 + COMPACT_MIN_INTERVAL, e0 + 60.0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_index_counts_open_rows_toward_the_seed_limit() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("g5-afterfx-seed-limit-{}", std::process::id()));
        let file = path(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut bytes = Vec::new();
        for i in 0..=COMPACT_INDEX_MAX_ENTRIES {
            writeln!(bytes, "{}", serde_json::json!({"op": "pending", "k": i.to_string()})).unwrap();
        }
        std::fs::write(&file, &bytes).unwrap();
        let mut index = CompactIndex::default();
        let result = compact_with_index(&dir, 3600.0, 1.0, &mut index).unwrap();
        assert!(!result.rewrote);
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
        assert!(!index.valid, "oversized seed retained {} keys", index.entry_count());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn compact_index_matches_disk_order_when_open_keys_finish_in_reverse() {
        let dir = std::env::temp_dir().join(format!("g5-afterfx-order-{}", std::process::id()));
        let file = path(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"{\"op\":\"pending\",\"k\":\"first\"}\n").unwrap();
        let mut index = CompactIndex::default();
        compact_with_index(&dir, 3600.0, 1.0, &mut index).unwrap();
        let syncer = Syncer::new();
        let write_mu = Mutex::new(());
        for (op, key) in [("pending", "second"), ("done", "second"), ("done", "first")] {
            let row = serde_json::json!({"op": op, "k": key, "at": 1.0});
            append_row_indexed_inner(&file, &row, 1.0, &syncer, &write_mu, |rec| index.note_append(op, key, rec)).unwrap();
        }
        assert!(index.valid && index.open_keys.is_empty());
        let reference = dir.join("reference");
        compact_bytes_and_seed(&reference, std::fs::read(&file).unwrap(), 3600.0, 1.0, None).unwrap();
        compact_with_index(&dir, 3600.0, 1.0, &mut index).unwrap();
        assert_eq!(std::fs::read_to_string(file).unwrap(), std::fs::read_to_string(reference).unwrap());
        assert_eq!(index.table.iter().filter(|&&slot| slot != COMPACT_INDEX_EMPTY_SLOT).count(), index.entry_count());
        syncer.shutdown(Duration::from_secs(2));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn compact_index_preserves_same_length_prefix_rewrite_before_and_after_self_append() {
        use std::os::unix::fs::FileExt as _;

        let dir = std::env::temp_dir().join(format!("g5-afterfx-prefix-{}", std::process::id()));
        let file = path(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let syncer = Syncer::new();
        let write_mu = Mutex::new(());
        for append in [true, false] {
            let seed = concat!(
                "{\"k\":\"first\",\"op\":\"done\",\"at\":100.0}\n",
                "{\"k\":\"second\",\"op\":\"done\",\"at\":100.0}\n",
                "{\"k\":\"expire\",\"op\":\"done\",\"at\":1.0}\n",
            );
            std::fs::write(&file, seed).unwrap();
            let mut index = CompactIndex::default();
            assert!(!compact_with_index(&dir, 100.0, 100.0, &mut index).unwrap().rewrote);
            assert!(index.valid && index.open_keys.is_empty());
            let offset = seed.find("first").unwrap();
            assert!(offset + "first".len() + COMPACT_INDEX_PROBE_BYTES < seed.len());
            let fd = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
            fd.write_all_at(b"other", offset as u64).unwrap();
            // Force a distinct generation even on coarse timestamp filesystems.
            fd.set_modified(SystemTime::UNIX_EPOCH).unwrap();
            assert_eq!(fd.metadata().unwrap().len(), seed.len() as u64);
            if append {
                for op in ["pending", "done"] {
                    let row = serde_json::json!({"op": op, "k": "third", "at": 100.0});
                    append_row_indexed_inner(&file, &row, 100.0, &syncer, &write_mu, |rec| {
                        index.note_append(op, "third", rec);
                    }).unwrap();
                }
            }
            let reference = dir.join("reference");
            compact_bytes_and_seed(&reference, std::fs::read(&file).unwrap(), 100.0, 102.0, None).unwrap();
            let expected = std::fs::read_to_string(reference).unwrap();
            assert!(expected.contains("other") && !expected.contains("first"));
            assert!(compact_with_index(&dir, 100.0, 102.0, &mut index).unwrap().rewrote);
            assert_eq!(std::fs::read_to_string(&file).unwrap(), expected, "append={append}");
            assert!(index.valid);
        }
        syncer.shutdown(Duration::from_secs(2));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn compact_index_handles_inode_swap_tail_tamper_symlink_and_oversized_open_rows() {
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!(
            "g5-afterfx-compact-index-edges-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let file = path(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();

        let syncer = Syncer::new();
        let write_mu = Mutex::new(());
        let mut index = CompactIndex::default();

        // Seed 3 terminal rows and run cold compact_with_index to populate index.
        let base_at = 50_000.0;
        let seed_lines = [
            serde_json::json!({"op": "done", "k": "k_old", "t": "t0", "at": base_at - 3500.0}).to_string(),
            serde_json::json!({"op": "done", "k": "k_keep", "t": "t1", "at": base_at - 10.0}).to_string(),
        ];
        std::fs::write(&file, format!("{}\n", seed_lines.join("\n"))).unwrap();
        let r0 = compact_with_index(&dir, 3600.0, base_at, &mut index).expect("cold seed");
        assert!(!r0.rewrote, "canonical seed should zero-drop skip");
        assert!(index.valid);

        // 1. Open pending rows (small or oversized) stay out of `chunks` (0 payload bytes copied)
        //    and force safe disk fallback if compacted while still open, preserving the open row verbatim.
        let mut huge = sample();
        huge.payload.insert("tool_response".into(), Value::String("H".repeat(96 * 1024)));
        let buf_before = index.chunk_bytes;
        assert!(journal_queued_indexed(&dir, "k_huge", "t_huge", &huge, &syncer, &write_mu, |rec| {
            index.note_append("pending", "k_huge", rec);
        })
        .is_some());
        assert_eq!(index.open_keys.len(), 1);
        assert_eq!(index.chunk_bytes, buf_before, "open row must not copy payload into index chunks");
        let r_open = compact_with_index(&dir, 3600.0, base_at + 1.0, &mut index).expect("open fallback");
        assert!(!r_open.rewrote, "single open row with no drops stays canonical");
        assert_eq!(index.open_keys.len(), 1, "still-open row stays in open_keys after fallback seed");
        assert_eq!(index.chunk_bytes, buf_before, "fallback seed must not buffer open payload");
        let sc_open = scan(&dir);
        assert!(sc_open.open.iter().any(|k| k == "k_huge"), "open oversized row must survive compaction");

        // Mark k_huge done -> supersedes oversized pending row and compacts cleanly on fast path.
        assert!(mark_queued_indexed(&dir, "k_huge", "t_huge", "done", None, &syncer, &write_mu, |rec| {
            index.note_append("done", "k_huge", rec);
        })
        .is_some());
        assert!(index.open_keys.is_empty());
        let r_done = compact_with_index(&dir, 3600.0, base_at + 2.0, &mut index).expect("done compact");
        assert!(r_done.rewrote);
        assert!(r_done.after_bytes < 2048, "huge pending payload must be dropped: {}", r_done.after_bytes);

        // 2. Retention expiry drops k_old when now advances past base_at + 101.0.
        let r_exp = compact_with_index(&dir, 3600.0, base_at + 200.0, &mut index).expect("expiry compact");
        assert!(r_exp.rewrote);
        let sc_exp = scan(&dir);
        assert!(!sc_exp.keys.contains_key("k_old"), "expired k_old must be reaped");
        assert_eq!(sc_exp.keys.get("k_keep").and_then(|s| s.terminal.as_deref()), Some("done"));
        assert_eq!(sc_exp.keys.get("k_huge").and_then(|s| s.terminal.as_deref()), Some("done"));

        // 3. Same-size in-place tamper at the tail must be caught by 64-byte tail probe.
        let raw = std::fs::read_to_string(&file).unwrap();
        let tampered = raw.replace("k_huge", "k_HUGE");
        assert_eq!(raw.len(), tampered.len());
        std::fs::write(&file, &tampered).unwrap();
        let r_tamper = compact_with_index(&dir, 3600.0, base_at + 205.0, &mut index).expect("tamper fallback");
        assert!(!r_tamper.rewrote);
        assert!(scan(&dir).keys.contains_key("k_HUGE"), "tail tamper must invalidate index and reload from disk");

        // 4. External atomic inode swap must invalidate index and reload cleanly.
        let tmp = file.with_extension("swap");
        let swapped = serde_json::json!({"op": "done", "k": "k_swapped", "t": "ts", "at": base_at + 206.0}).to_string();
        std::fs::write(&tmp, format!("{swapped}\n")).unwrap();
        std::fs::rename(&tmp, &file).unwrap();
        let r_swap = compact_with_index(&dir, 3600.0, base_at + 210.0, &mut index).expect("inode swap fallback");
        assert!(!r_swap.rewrote);
        assert!(scan(&dir).keys.contains_key("k_swapped"));

        // 5. Symlink at after-effects.jsonl must fail closed and invalidate index without touching target.
        let decoy = dir.join("decoy.jsonl");
        std::fs::write(&decoy, "SENTINEL\n").unwrap();
        std::fs::remove_file(&file).unwrap();
        symlink(&decoy, &file).unwrap();
        assert!(compact_with_index(&dir, 3600.0, base_at + 220.0, &mut index).is_none());
        assert!(!index.valid);
        assert_eq!(std::fs::read_to_string(&decoy).unwrap(), "SENTINEL\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_index_steady_pending_done_retains_zero_pending_garbage_and_preserves_drop_reopen_and_escaped_keys() {
        let dir = std::env::temp_dir().join(format!(
            "g5-afterfx-compact-index-steady-heap-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let file = path(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();

        let syncer = Syncer::new();
        let write_mu = Mutex::new(());
        let mut index = CompactIndex::default();

        let base_at = 60_000.0;
        let seed_line = serde_json::json!({"op": "done", "k": "seed_0", "t": "t0", "at": base_at}).to_string();
        std::fs::write(&file, format!("{seed_line}\n")).unwrap();
        assert!(compact_with_index(&dir, 3600.0, base_at, &mut index).is_some());
        assert!(index.valid);

        // Weak drop -> reopened pending -> final done, plus JSON-escaped key.
        let mut s = sample();
        s.payload.insert("tool_input".into(), Value::String("x".repeat(400)));
        assert!(mark_queued_indexed(&dir, "k_reopen", "t1", "drop", None, &syncer, &write_mu, |rec| {
            index.note_append("drop", "k_reopen", rec);
        })
        .is_some());
        assert!(journal_queued_indexed(&dir, "k_reopen", "t2", &s, &syncer, &write_mu, |rec| {
            index.note_append("pending", "k_reopen", rec);
        })
        .is_some());
        assert_eq!(index.open_keys.len(), 1);
        assert!(mark_queued_indexed(&dir, "k_reopen", "t2", "done", None, &syncer, &write_mu, |rec| {
            index.note_append("done", "k_reopen", rec);
        })
        .is_some());
        assert!(index.open_keys.is_empty());

        let esc_key = "PostToolUse:esc\"key\\1";
        assert!(journal_queued_indexed(&dir, esc_key, "te", &s, &syncer, &write_mu, |rec| {
            index.note_append("pending", esc_key, rec);
        })
        .is_some());
        assert!(mark_queued_indexed(&dir, esc_key, "te", "done", None, &syncer, &write_mu, |rec| {
            index.note_append("done", esc_key, rec);
        })
        .is_some());
        assert!(journal_queued_indexed(&dir, esc_key, "te2", &s, &syncer, &write_mu, |rec| {
            index.note_append("pending", esc_key, rec);
        })
        .is_some());
        assert!(index.open_keys.is_empty(), "pending after final done must not reopen");

        // Simulate 12,000 steady pending (~550 B) + done (~95 B) cycles without compaction.
        // Without dropping pending payloads & per-key String allocations, this grew >7 MiB.
        for i in 0..12_000usize {
            let k = format!("PostToolUse:s-mem-w0:toolu_{i:05}#0123456789abcdef");
            let tok = format!("tok_{i:05}");
            assert!(journal_queued_indexed(&dir, &k, &tok, &s, &syncer, &write_mu, |rec| {
                index.note_append("pending", &k, rec);
            })
            .is_some());
            assert!(mark_queued_indexed(&dir, &k, &tok, "done", None, &syncer, &write_mu, |rec| {
                index.note_append("done", &k, rec);
            })
            .is_some());
        }
        assert!(index.open_keys.is_empty());
        assert!(
            index.approx_bytes() < 3 * 1024 * 1024,
            "12,000 steady pending+done rows should stay well under 3 MiB in CompactIndex, got {} B",
            index.approx_bytes()
        );

        let res = compact_with_index(&dir, 3600.0, base_at + 10.0, &mut index).expect("fast compact");
        assert!(res.rewrote);
        assert!(index.valid);
        let sc = scan(&dir);
        assert!(sc.open.is_empty());
        assert_eq!(sc.keys.get("k_reopen").and_then(|st| st.terminal.as_deref()), Some("done"));
        assert_eq!(sc.keys.get(esc_key).and_then(|st| st.terminal.as_deref()), Some("done"));
        assert_eq!(
            sc.keys
                .get("PostToolUse:s-mem-w0:toolu_11999#0123456789abcdef")
                .and_then(|st| st.terminal.as_deref()),
            Some("done")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn sample() -> Settlement {
        Settlement {
            call_id: "PostToolUse:sess:turn".into(),
            event: Event::PostToolUse,
            payload: Default::default(),
            action: String::new(),
            stderr: String::new(),
            exit: 0,
            denied: false,
            at: 1.0,
            after: Vec::new(),
            friction: Default::default(),
            reads: None,
            chat_name: None,
            chat_dir: None,
            canonical: None,
            held_notes: Vec::new(),
        }
    }
}
