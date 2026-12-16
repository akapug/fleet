//! The after-work journal (gen3 2faa84a0f7dc, `recordfx` + `after::WHOLE`, ported to gen5's native
//! settle): a natively answered call's whole [`Settlement`] is journaled with the answer — on disk
//! before the answer leaves — keyed by [`super::settle_key`], and applied once. A crash between the
//! journal and the apply replays the row at the next drain; a retried call finds its key already
//! terminal and settles nothing twice; a failed apply is marked `fail` and tried again by the next
//! drain up to `fleetd.after_native_attempts`, then `conflict` and never again.
//!
//! THE ROWS. One JSON object per line in `<state>/.state/rulehost/after-effects.jsonl` (gen3
//! `recordfx::journal_path`'s shape):
//!   `{"op":"pending","k":key,"t":token,"s":wire,"at":epoch}` — journaled at stage, before publish;
//!   `{"op":"done"|"drop"|"conflict","k":key,"t":token,"why":..,"at":epoch}` — terminal;
//!   `{"op":"fail","k":key,"t":token,"n":attempt,"why":..,"at":epoch}` — a failed apply, retried.
//! A key is terminal once any `done`/`drop`/`conflict` row names it; later rows for it are ignored
//! (a retried call journals another `pending`, which the terminal row already answers). `drop` is
//! gen5's boundary kept for the KNOWN-undelivered answer (codex 12-04 00:55Z): only a crash's
//! unknown delivery replays.
//!
//! WHAT THE WIRE CARRIES. Everything [`Settlement`] needs to re-run once, minus what cannot cross a
//! restart: `friction` (already committed with the answer) and `reads`' live taps (the ledger line
//! needs only the kept facts and the cut flag, [`super::stopreads::ReadsRec::wire`]).
//!
//! BOUNDS. The journal is this engine's alone: [`compact`] rewrites it past
//! `fleetd.effects_journal_retention_s` (floor [`RETRY_HORIZON_S`], gen3's window a retry of the
//! call can still find its key in), keeping every open row and the terminal rows still inside the
//! window. Every write is fail-open: a journal that cannot be written loses durability, never the
//! answer — the in-memory staging still settles the call once, as before the port.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{Settlement, EVENTS};
use crate::effects::ValidatedEffect;
use crate::Event;

/// `fleetd.after_native_attempts`: failed applies of one journaled settlement before it is given up
/// (`conflict`). gen3 recordfx.rs `ATTEMPTS_KEY`/`ATTEMPTS_DEFAULT`.
pub const ATTEMPTS_KEY: &str = "fleetd.after_native_attempts";
const ATTEMPTS_DEFAULT: u64 = 5;
/// `fleetd.after_native_whole`: the rollback switch — false stages and settles exactly as before the
/// port (in-memory only, no journal, no replay). gen3 recordfx.rs `WHOLE_KEY`, on by default.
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
/// The least retention honoured whatever `fleetd.effects_journal_retention_s` says: past every retry
/// a call can still make of its own id (gen3 recordfx.rs `RETRY_HORIZON_S`).
pub const RETRY_HORIZON_S: f64 = 600.0;
/// Default for [`COMPACT_MIN_BYTES_KEY`]: a journal smaller than this is never compacted, and
/// routine growth compaction waits until at least this many new bytes have accumulated since the
/// last compaction (gen3 `COMPACT_MIN_BYTES`).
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

/// `<state>/.state/rulehost/after-effects.jsonl` under `state_root` (gen3 `recordfx::journal_path`).
pub fn path(state_root: &Path) -> PathBuf {
    state_root.join(".state").join("rulehost").join("after-effects.jsonl")
}

/// Whether this engine journals and replays after-work ([`WHOLE_KEY`], on unless set false).
pub fn owns(settings: &BTreeMap<String, Value>) -> bool {
    settings.get(WHOLE_KEY).and_then(Value::as_bool).unwrap_or(true)
}

/// The apply cap ([`ATTEMPTS_KEY`], default [`ATTEMPTS_DEFAULT`], never under 1 — gen3's read).
pub fn attempts_cap(settings: &BTreeMap<String, Value>) -> u64 {
    settings
        .get(ATTEMPTS_KEY)
        .and_then(Value::as_u64)
        .filter(|n| *n >= 1)
        .unwrap_or(ATTEMPTS_DEFAULT)
}

/// The retention a finished key stays journaled: `fleetd.effects_journal_retention_s`, never under
/// [`RETRY_HORIZON_S`] (gen3 recordfx.rs `RETENTION_KEY`/`RETRY_HORIZON_S` read at each drain).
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
    pub payload: Map<String, Value>,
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
    })
}

fn now() -> f64 {
    UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0)
}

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
            for p in &paths {
                let _ = (state.hook)(p);
            }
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

fn append_row_nosync(path: &Path, row: &Value) -> Option<u64> {
    let parent = path.parent().map(Path::to_path_buf)?;
    if std::fs::create_dir_all(&parent).is_err() {
        return None;
    }
    let mut line = serde_json::to_vec(row).ok()?;
    line.push(b'\n');
    let mut f = open_no_follow(
        path,
        std::fs::OpenOptions::new().create(true).append(true).mode(0o600),
        false,
    )
    .ok()?;
    use std::io::Write as _;
    f.write_all(&line).ok()?;
    Some(line.len() as u64)
}

fn append_row(path: &Path, row: &Value) -> bool {
    if append_row_nosync(path, row).is_none() {
        return false;
    }
    let _ = default_sync_file(path);
    true
}

fn append_row_queued_bytes(path: &Path, row: &Value, syncer: &Syncer) -> Option<u64> {
    let written = append_row_nosync(path, row)?;
    syncer.note(path.to_path_buf());
    Some(written)
}

/// Journal one staged settlement as `pending`, keyed, carrying the front's settle token.
/// Fail-open: false when the row could not be written (the in-memory staging still settles it).
pub fn journal(state_root: &Path, key: &str, token: &str, s: &Settlement) -> bool {
    let row = serde_json::json!({
        "op": "pending", "k": key, "t": token, "s": to_wire(s), "at": now(),
    });
    append_row(&path(state_root), &row)
}

/// Journal one staged settlement as `pending`, scheduling durability through `syncer`.
/// Returns the bytes written on success, or `None` when fail-open append failed.
pub fn journal_queued(
    state_root: &Path,
    key: &str,
    token: &str,
    s: &Settlement,
    syncer: &Syncer,
) -> Option<u64> {
    let row = serde_json::json!({
        "op": "pending", "k": key, "t": token, "s": to_wire(s), "at": now(),
    });
    append_row_queued_bytes(&path(state_root), &row, syncer)
}

/// Mark a journaled key `done`, `drop` or `conflict` (terminal).
pub fn mark(state_root: &Path, key: &str, token: &str, op: &str, why: Option<&str>) -> bool {
    let mut row = serde_json::json!({"op": op, "k": key, "t": token, "at": now()});
    if let Some(why) = why {
        row["why"] = Value::from(why);
    }
    append_row(&path(state_root), &row)
}

/// Mark a journaled key `done`, `drop` or `conflict`, scheduling durability through `syncer`.
/// Returns the bytes written on success, or `None` when fail-open append failed.
pub fn mark_queued(
    state_root: &Path,
    key: &str,
    token: &str,
    op: &str,
    why: Option<&str>,
    syncer: &Syncer,
) -> Option<u64> {
    let mut row = serde_json::json!({"op": op, "k": key, "t": token, "at": now()});
    if let Some(why) = why {
        row["why"] = Value::from(why);
    }
    append_row_queued_bytes(&path(state_root), &row, syncer)
}

/// Mark a failed apply `fail` at attempt `n`, repeating the settlement so the next drain's retry
/// needs no earlier row (gen3: each journaled writer's batch answer rides its entries).
pub fn fail(state_root: &Path, key: &str, token: &str, n: u64, why: &str, s: &Settlement) -> bool {
    let row = serde_json::json!({
        "op": "fail", "k": key, "t": token, "n": n, "why": why, "s": to_wire(s), "at": now(),
    });
    append_row(&path(state_root), &row)
}

/// Mark a failed apply `fail`, scheduling durability through `syncer`.
/// Returns the bytes written on success, or `None` when fail-open append failed.
pub fn fail_queued(
    state_root: &Path,
    key: &str,
    token: &str,
    n: u64,
    why: &str,
    s: &Settlement,
    syncer: &Syncer,
) -> Option<u64> {
    let row = serde_json::json!({
        "op": "fail", "k": key, "t": token, "n": n, "why": why, "s": to_wire(s), "at": now(),
    });
    append_row_queued_bytes(&path(state_root), &row, syncer)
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

/// Fold the journal. `done`/`conflict` are final: every later row for the key is ignored (a retried
/// call journals another `pending`, which the terminal row already answers). `drop` is weak: it
/// settles only the delivery that failed, so a redelivered answer's `pending`/`fail` rows still
/// count and a later `done`/`conflict` upgrades it — the codex 12-04 boundary kept for the
/// KNOWN-undelivered answer alone.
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

/// Rewrite the journal keeping, per key, its latest row when the key is still open or its terminal
/// row is inside the retention window — skipping disk rewrite completely when zero rows would be
/// dropped and the file is already canonical.
pub fn compact_with_stats(state_root: &Path, retain_s: f64, now: f64) -> Option<CompactResult> {
    let file = path(state_root);
    let bytes = read_regular(&file).ok()?;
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
    for entry in &kept {
        if entry.terminal && now - entry.at > retain_s {
            dropped += 1;
            continue;
        }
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
    replace_atomic(&file, &out, ReplaceOptions { mode: 0o600 }).ok()?;
    Some(CompactResult {
        before_bytes,
        after_bytes: out.len() as u64,
        dropped,
        rewrote: true,
        oldest_terminal_at,
    })
}

/// Rewrite the journal keeping, per key, its latest row when the key is still open or its terminal
/// row is inside the retention window — the claims journal's compaction shape (gen3
/// `Executor::compact`): in-flight intents and a bounded retry window, never history.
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

    // Growth trigger: >= policy.min_bytes of new/droppable bytes since the last compaction,
    // rate-limited by policy.min_interval unless runaway burst growth exceeds the safety cap.
    if grown >= policy.min_bytes {
        if elapsed >= policy.min_interval {
            return true;
        }
        let burst_cap = wm.compacted_bytes.saturating_mul(2).max(policy.burst_bytes);
        if grown >= burst_cap {
            return true;
        }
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

    fn sample() -> Settlement {
        Settlement {
            call_id: "PostToolUse:sess:turn".into(),
            event: Event::PostToolUse,
            payload: Map::new(),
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
        }
    }
}
