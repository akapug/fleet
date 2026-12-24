//! `fire`: the trajectory `Home` the resident jobs write (`0700`, atomic `record.json`, sealed causal hash-chain ledgers),
//! the stops they read (placed and lifted by `fire_stops`), one cure's settings, and its one model step (`run_step`).

use crate::{atomic_write, ensure_dir_0700};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{open_no_follow, read_regular};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const EXIT_NOT_FOUND: i32 = 6;
pub const EXIT_TAMPERED: i32 = 7;

pub const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";
pub const SDK_PIN_DEFAULT: &str = "bridge-mjs-v1";

pub const LOCAL_MODEL_ARM: &str = "qwen4-35b-a3b";

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FireConfig {
    pub(crate) budget_tokens: u64,
    pub(crate) budget_requests: u64,
    pub(crate) budget_output_weight: f64,
    /// `fire.cures_per_day`: the cures that may ask the model in one UTC day.
    pub(crate) cures_per_day: u64,
}

impl Default for FireConfig {
    fn default() -> Self {
        Self { budget_tokens: 60_000, budget_requests: 12, budget_output_weight: 5.0, cures_per_day: 200 }
    }
}

impl FireConfig {
    /// The budget as a settings reader answers it (the clock's own, resident.rs). A null or unusable value is the default.
    pub(crate) fn read(get: impl Fn(&str) -> Value) -> Self {
        let mut cfg = Self::default();
        let count = |key: &str, fallback: u64| get(key).as_u64().filter(|&n| n > 0).unwrap_or(fallback);
        cfg.budget_tokens = count("fire.budget_tokens", cfg.budget_tokens);
        cfg.budget_requests = count("fire.budget_requests", cfg.budget_requests);
        cfg.cures_per_day = count("fire.cures_per_day", cfg.cures_per_day);
        if let Some(w) = get("fire.budget_output_weight").as_f64().filter(|w| w.is_finite() && *w > 0.0) {
            cfg.budget_output_weight = w;
        }
        cfg
    }

    pub(crate) fn weighted_tokens(&self, input_tokens: u64, output_tokens: u64) -> u64 {
        let weighted_out = (output_tokens as f64 * self.budget_output_weight).ceil() as u64;
        input_tokens.saturating_add(weighted_out)
    }
}

/// How long one model step may take: a cure is one small request, and a step that missed this bound is no answer.
pub const STEP_TIMEOUT: Duration = Duration::from_secs(300);

/// How much of a step's answer (or error text) is kept: a patch and a short trail of its tokens, not a whole transcript.
const STEP_OUTPUT_CAP: usize = 1 << 20;

/// One model step over the bridge: the request on the bridge's stdin, the answer read back.
pub struct StepAnswer {
    /// The model's answer text when the step exited 0.
    pub answer: String,
    /// The step's own failure text (its exit code and the end of its error stream) when it did not.
    pub failure: String,
}

impl StepAnswer {
    pub fn ok(&self) -> bool {
        self.failure.is_empty()
    }
}

/// Run ONE model step: `node <bridge>` with `request` on its stdin, bounded at [`STEP_TIMEOUT`] and killed as a group
/// past it, its answer (stdout) or its own error text (stderr) kept up to [`STEP_OUTPUT_CAP`].
///
/// `bridge` is [`crate::fire_cure::bridge_path`]'s result: a caller with no bridge never calls this (a no, not a step attempt), so there
/// is no fallback model here and none is looked for. A step that cannot start, times out, or exits non-zero is a
/// failure carrying the bridge's own words, never a made-up answer.
pub fn run_step(bridge: &Path, request: &str, env: &BTreeMap<String, String>) -> StepAnswer {
    let mut cmd = std::process::Command::new("node");
    cmd.arg(bridge);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let got = match fleetd_infra::child::capped(&mut cmd, Some(request.as_bytes()), STEP_TIMEOUT, STEP_OUTPUT_CAP) {
        Ok(got) => got,
        Err(e) => return StepAnswer { answer: String::new(), failure: format!("{} did not start: {e}", bridge.display()) },
    };
    let err = got.err_text();
    let why = match got.status {
        None => format!("{} timed out after {}s running", bridge.display(), STEP_TIMEOUT.as_secs()),
        Some(status) if status.success() => return StepAnswer { answer: got.out_text(), failure: String::new() },
        Some(status) => {
            let code = status.code().unwrap_or(1);
            // The end of its error stream at a character boundary: a log is bytes, and a cut inside a character would
            // not print.
            let keep = 2000;
            let start = err.len().saturating_sub(keep);
            let start = (start..err.len()).find(|i| err.is_char_boundary(*i)).unwrap_or(err.len());
            format!("{} exited {code}: {}", bridge.display(), err[start..].trim())
        }
    };
    StepAnswer { answer: String::new(), failure: why }
}

// ---------------------------------------------------------------------------
// Sealed causal hash-chain ledger
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SealedEntry {
    pub seq: u64,
    pub ts: u64,
    pub prev_hash: String,
    pub hash: String,
    pub kind: String,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TamperError {
    pub path: PathBuf,
    pub line: usize,
    pub reason: String,
}

impl std::fmt::Display for TamperError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "sealed ledger tamper at {} line {}: {}",
            self.path.display(),
            self.line,
            self.reason
        )
    }
}

const SEALED_LEDGER_BUF_BYTES: usize = 8 * 1024;
const SEALED_LEDGER_CACHE_MAX: usize = 64;
const SEALED_LEDGER_ENTRIES_CACHE_MAX_BYTES: u64 = 256 * 1024;
const SEALED_LEDGER_RACY_CLEAN_NS: i128 = 2_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LedgerStatKey {
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    pub(crate) size: u64,
    pub(crate) mtime_ns: i128,
    pub(crate) ctime_ns: i128,
}

#[derive(Clone)]
enum CachedLedgerVerdict {
    Tampered(TamperError),
    Valid {
        tail: Option<(u64, String)>,
        entries: Option<Vec<SealedEntry>>,
    },
}

struct SealedLedgerMemo {
    used: u64,
    stat: LedgerStatKey,
    racy_clean: bool,
    verdict: CachedLedgerVerdict,
}

#[derive(Default)]
struct SealedLedgerCache {
    clock: u64,
    entries: BTreeMap<PathBuf, SealedLedgerMemo>,
}

static SEALED_LEDGER_CACHE: OnceLock<Mutex<SealedLedgerCache>> = OnceLock::new();

pub(crate) fn ledger_stat_key(meta: &fs::Metadata) -> LedgerStatKey {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        LedgerStatKey {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mtime_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
            ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
        }
    }
    #[cfg(not(unix))]
    {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i128)
            .unwrap_or(0);
        LedgerStatKey {
            dev: 0,
            ino: 0,
            size: meta.len(),
            mtime_ns,
            ctime_ns: mtime_ns,
        }
    }
}

pub(crate) fn now_unix_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

pub(crate) fn is_racy_clean(stat: &LedgerStatKey, now_ns: i128) -> bool {
    let latest_ts = stat.mtime_ns.max(stat.ctime_ns);
    latest_ts > 0 && now_ns.saturating_sub(latest_ts) >= SEALED_LEDGER_RACY_CLEAN_NS
}

fn evict_sealed_ledger_cache(path: &Path) {
    let Some(cache) = SEALED_LEDGER_CACHE.get() else { return };
    if let Ok(mut guard) = cache.lock() {
        guard.entries.remove(path);
    }
}

type VerifiedLedger = (Option<(u64, String)>, Vec<SealedEntry>);

fn lookup_sealed_ledger_cache(
    path: &Path,
    stat: LedgerStatKey,
    want_entries: bool,
) -> Option<Result<VerifiedLedger, TamperError>> {
    let cache = SEALED_LEDGER_CACHE.get()?;
    let mut guard = cache.lock().ok()?;
    let tick = guard.clock.wrapping_add(1);
    guard.clock = tick;
    let memo = guard.entries.get_mut(path)?;
    if memo.stat != stat || !memo.racy_clean {
        return None;
    }
    match &memo.verdict {
        CachedLedgerVerdict::Tampered(err) => {
            memo.used = tick;
            Some(Err(err.clone()))
        }
        CachedLedgerVerdict::Valid { tail, entries } => {
            if want_entries {
                let rows = entries.as_ref()?.clone();
                memo.used = tick;
                Some(Ok((tail.clone(), rows)))
            } else {
                memo.used = tick;
                Some(Ok((tail.clone(), Vec::new())))
            }
        }
    }
}

fn store_sealed_ledger_cache(
    path: &Path,
    stat: LedgerStatKey,
    racy_clean: bool,
    verdict: CachedLedgerVerdict,
) {
    let cache = SEALED_LEDGER_CACHE.get_or_init(|| Mutex::new(SealedLedgerCache::default()));
    let Ok(mut guard) = cache.lock() else { return };
    let tick = guard.clock.wrapping_add(1);
    guard.clock = tick;
    if guard.entries.len() >= SEALED_LEDGER_CACHE_MAX && !guard.entries.contains_key(path) {
        let drop_n = (SEALED_LEDGER_CACHE_MAX / 4).max(1);
        let mut by_age: Vec<(u64, PathBuf)> = guard
            .entries
            .iter()
            .map(|(k, m)| (m.used, k.clone()))
            .collect();
        by_age.sort_unstable_by_key(|(u, _)| *u);
        for (_, old_path) in by_age.into_iter().take(drop_n) {
            guard.entries.remove(&old_path);
        }
    }
    guard.entries.insert(
        path.to_path_buf(),
        SealedLedgerMemo {
            used: tick,
            stat,
            racy_clean,
            verdict,
        },
    );
}

pub struct SealedLedger {
    path: PathBuf,
}

impl SealedLedger {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn err(&self, line: usize, reason: impl Into<String>) -> TamperError {
        TamperError {
            path: self.path.clone(),
            line,
            reason: reason.into(),
        }
    }

    fn compute_hash(seq: u64, ts: u64, prev_hash: &str, kind: &str, payload: &Value) -> String {
        let canonical = serde_json::to_vec(&json!({
            "seq": seq,
            "ts": ts,
            "prev_hash": prev_hash,
            "kind": kind,
            "payload": payload,
        }))
        .unwrap_or_default();
        sha256_hex(&canonical)
    }

    fn verify_stream_at(
        &self,
        want_entries: bool,
        now_ns: i128,
    ) -> Result<VerifiedLedger, TamperError> {
        // A ledger that is not there is empty; one whose path cannot be checked (a parent with no search
        // permission, a dangling link) is TAMPERED, never an empty chain an append could restart at seq 1.
        let meta = match fs::symlink_metadata(&self.path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                evict_sealed_ledger_cache(&self.path);
                return Ok((None, Vec::new()));
            }
            Err(e) => {
                evict_sealed_ledger_cache(&self.path);
                return Err(self.err(0, format!("cannot check ledger path {}: {e}", self.path.display())));
            }
        };
        if !meta.file_type().is_file() {
            evict_sealed_ledger_cache(&self.path);
            return Err(self.err(0, "read error: target is not a regular file"));
        }
        let stat = ledger_stat_key(&meta);
        if let Some(hit) = lookup_sealed_ledger_cache(&self.path, stat, want_entries) {
            return hit;
        }
        let mut opts = OpenOptions::new();
        opts.read(true);
        let file = open_no_follow(&self.path, &mut opts, true).map_err(|e| {
            evict_sealed_ledger_cache(&self.path);
            self.err(0, format!("read error: {e}"))
        })?;
        let opened = file.metadata().map_err(|e| {
            evict_sealed_ledger_cache(&self.path);
            self.err(0, format!("read error: {e}"))
        })?;
        if !opened.is_file() {
            evict_sealed_ledger_cache(&self.path);
            return Err(self.err(0, "read error: target is not a regular file"));
        }
        let opened_stat = ledger_stat_key(&opened);
        let racy_clean = is_racy_clean(&opened_stat, now_ns);
        let mut reader = io::BufReader::with_capacity(SEALED_LEDGER_BUF_BYTES, file);
        let mut entries = Vec::new();
        let mut expected_prev = GENESIS_HASH.to_string();
        let mut expected_seq = 1u64;
        let mut last: Option<(u64, String)> = None;
        let mut line = String::new();
        let mut line_no = 0usize;

        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) => {
                    let err = self.err(0, format!("read error: {e}"));
                    if e.kind() == io::ErrorKind::InvalidData {
                        store_sealed_ledger_cache(
                            &self.path,
                            opened_stat,
                            racy_clean,
                            CachedLedgerVerdict::Tampered(err.clone()),
                        );
                    } else {
                        evict_sealed_ledger_cache(&self.path);
                    }
                    return Err(err);
                }
            }
            line_no += 1;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let entry: SealedEntry = match serde_json::from_str(trimmed) {
                Ok(e) => e,
                Err(e) => {
                    let err = self.err(line_no, format!("invalid json: {e}"));
                    store_sealed_ledger_cache(
                        &self.path,
                        opened_stat,
                        racy_clean,
                        CachedLedgerVerdict::Tampered(err.clone()),
                    );
                    return Err(err);
                }
            };
            if entry.seq != expected_seq {
                let err = self.err(
                    line_no,
                    format!("seq mismatch: expected {expected_seq}, got {}", entry.seq),
                );
                store_sealed_ledger_cache(
                    &self.path,
                    opened_stat,
                    racy_clean,
                    CachedLedgerVerdict::Tampered(err.clone()),
                );
                return Err(err);
            }
            if entry.prev_hash != expected_prev {
                let err = self.err(
                    line_no,
                    format!("prev_hash mismatch: expected {expected_prev}, got {}", entry.prev_hash),
                );
                store_sealed_ledger_cache(
                    &self.path,
                    opened_stat,
                    racy_clean,
                    CachedLedgerVerdict::Tampered(err.clone()),
                );
                return Err(err);
            }
            let recomputed = Self::compute_hash(
                entry.seq,
                entry.ts,
                &entry.prev_hash,
                &entry.kind,
                &entry.payload,
            );
            if entry.hash != recomputed {
                let err = self.err(
                    line_no,
                    format!("hash mismatch: expected {recomputed}, got {}", entry.hash),
                );
                store_sealed_ledger_cache(
                    &self.path,
                    opened_stat,
                    racy_clean,
                    CachedLedgerVerdict::Tampered(err.clone()),
                );
                return Err(err);
            }
            expected_prev = entry.hash.clone();
            expected_seq += 1;
            last = Some((entry.seq, entry.hash.clone()));
            if want_entries {
                entries.push(entry);
            }
        }
        let cached_entries = if want_entries && opened_stat.size <= SEALED_LEDGER_ENTRIES_CACHE_MAX_BYTES {
            Some(entries.clone())
        } else {
            None
        };
        store_sealed_ledger_cache(
            &self.path,
            opened_stat,
            racy_clean,
            CachedLedgerVerdict::Valid {
                tail: last.clone(),
                entries: cached_entries,
            },
        );
        Ok((last, entries))
    }

    /// Read and cryptographically verify every link in the hash chain.
    pub fn verify_and_read(&self) -> Result<Vec<SealedEntry>, TamperError> {
        self.verify_stream_at(true, now_unix_ns()).map(|(_, entries)| entries)
    }

    /// Cryptographically verify every link in the hash chain and return only the tail `(seq, hash)`.
    fn verify_tail(&self) -> Result<Option<(u64, String)>, TamperError> {
        self.verify_stream_at(false, now_unix_ns()).map(|(tail, _)| tail)
    }

    /// Verify existing chain, then append a new sealed entry.
    pub fn append(&self, ts: u64, kind: &str, payload: Value) -> Result<SealedEntry, TamperError> {
        if let Some(parent) = self.path.parent() {
            ensure_dir_0700(parent).map_err(|e| self.err(0, format!("mkdir failed: {e}")))?;
        }
        let (seq, prev_hash) = match self.verify_tail()? {
            Some((last_seq, last_hash)) => (last_seq + 1, last_hash),
            None => (1, GENESIS_HASH.to_string()),
        };
        let hash = Self::compute_hash(seq, ts, &prev_hash, kind, &payload);
        let entry = SealedEntry {
            seq,
            ts,
            prev_hash,
            hash,
            kind: kind.to_string(),
            payload,
        };
        let mut line = serde_json::to_string(&entry)
            .map_err(|e| self.err(seq as usize, format!("serialize error: {e}")))?;
        line.push('\n');
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = open_no_follow(&self.path, &mut opts, true)
            .map_err(|e| self.err(seq as usize, format!("open error: {e}")))?;
        if !f
            .metadata()
            .map_err(|e| self.err(seq as usize, format!("stat error: {e}")))?
            .is_file()
        {
            return Err(self.err(seq as usize, "open error: target is not a regular file"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
        f.write_all(line.as_bytes())
            .map_err(|e| self.err(seq as usize, format!("write error: {e}")))?;
        f.sync_all()
            .map_err(|e| self.err(seq as usize, format!("sync error: {e}")))?;
        evict_sealed_ledger_cache(&self.path);
        Ok(entry)
    }
}

// ---------------------------------------------------------------------------
// Scope guard (default-refuse, canUseTool + PreToolUse)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScopeRule {
    pub tool: String,
    #[serde(default)]
    pub path_prefix: Option<String>,
    pub allow: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScopePolicy {
    pub rules: Vec<ScopeRule>,
}

// ---------------------------------------------------------------------------
// Stops + person-only lift
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StopRecord {
    pub stop_id: String,
    pub scope: String, // "*" or trajectory id
    pub reason: String,
    pub actor: String,
    pub ts: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LiftRecord {
    pub stop_id: String,
    pub actor: String,
    pub reason: String,
    pub ts: u64,
}

// ---------------------------------------------------------------------------
// Trajectory record + Home store
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrajectoryStatus {
    Running,
    Waiting,
    Stopped,
    Red,
    Completed,
    Superseded,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TrajectoryRecord {
    pub id: String,
    pub goal: String,
    pub status: TrajectoryStatus,
    pub created_ts: u64,
    pub updated_ts: u64,
    pub head_seq: u64,
    pub sdk_pin: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub fork_from_seq: Option<u64>,
    #[serde(default)]
    pub successor_id: Option<String>,
    #[serde(default)]
    pub scope: ScopePolicy,
}

/// Whether `path` is absent from the filesystem: Ok(true) only when the path itself is not there
/// (`NotFound`); a path whose existence cannot be checked (permission denied, I/O error) is Err, never absent.
fn absent(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

#[derive(Debug, Clone)]
pub struct FireHome {
    root: PathBuf,
}

impl FireHome {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, String> {
        let root = root.into();
        ensure_dir_0700(&root).map_err(|e| format!("init fire home: {e}"))?;
        for sub in ["traj", "stops", "waits"] {
            ensure_dir_0700(&root.join(sub)).map_err(|e| format!("init fire {sub}: {e}"))?;
        }
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn traj_dir(&self, id: &str) -> PathBuf {
        self.root.join("traj").join(id)
    }

    pub fn record_path(&self, id: &str) -> PathBuf {
        self.traj_dir(id).join("record.json")
    }

    pub fn log_ledger(&self, id: &str) -> SealedLedger {
        SealedLedger::new(self.traj_dir(id).join("log.jsonl"))
    }

    pub fn stops_ledger(&self) -> SealedLedger {
        SealedLedger::new(self.root.join("stops").join("ledger.jsonl"))
    }

    pub fn admissions_ledger(&self) -> SealedLedger {
        SealedLedger::new(self.root.join("admissions.jsonl"))
    }

    fn append_admission(&self, ts: u64, kind: &str, payload: Value) -> Result<(), TamperError> {
        let path = self.admissions_ledger().path().to_path_buf();
        if crate::fire_chain::has_chain(&path)? {
            let mut row = serde_json::Map::new();
            row.insert("what".into(), Value::String(kind.to_string()));
            if let Some(obj) = payload.as_object() {
                for (k, v) in obj {
                    let key = if k == "traj_id" || k == "child_id" {
                        "trajectory"
                    } else {
                        k.as_str()
                    };
                    row.insert(key.to_string(), v.clone());
                }
            }
            row.insert("go".into(), Value::Bool(true));
            row.insert("kind".into(), Value::String("admission".into()));
            row.insert("at".into(), Value::String(crate::fire_store::stamp(ts as f64)));
            row.insert("pid".into(), Value::from(std::process::id()));
            crate::fire_chain::append_flchain2(&path, &Value::Object(row))
        } else {
            self.admissions_ledger().append(ts, kind, payload).map(|_| ())
        }
    }

    fn validate_id(id: &str) -> Result<(), String> {
        if id.is_empty() || id.starts_with('.') || id.contains(['/', '\\', '\0']) || id.contains("..") {
            return Err(format!("invalid trajectory id: {id}"));
        }
        Ok(())
    }

    pub fn write_record(&self, rec: &TrajectoryRecord) -> Result<(), String> {
        Self::validate_id(&rec.id)?;
        let dir = self.traj_dir(&rec.id);
        ensure_dir_0700(&dir).map_err(|e| format!("mkdir traj dir: {e}"))?;
        ensure_dir_0700(&dir.join("files")).map_err(|e| format!("mkdir traj files: {e}"))?;
        let bytes =
            serde_json::to_vec_pretty(rec).map_err(|e| format!("serialize record.json: {e}"))?;
        atomic_write(&self.record_path(&rec.id), &bytes, true)
            .map_err(|e| format!("atomic write record.json: {e}"))
    }

    pub fn read_record(&self, id: &str) -> Result<Option<TrajectoryRecord>, String> {
        Self::validate_id(id)?;
        let path = self.record_path(id);
        match absent(&path) {
            Ok(true) => return Ok(None),
            Ok(false) => {}
            Err(e) => return Err(format!("cannot check record.json ({}): {e}", path.display())),
        }
        let bytes = read_regular(&path).map_err(|e| format!("read record.json: {e}"))?;
        let rec: TrajectoryRecord =
            serde_json::from_slice(&bytes).map_err(|e| format!("parse record.json: {e}"))?;
        Ok(Some(rec))
    }

    fn require_record(&self, id: &str, label: &str) -> Result<TrajectoryRecord, (i32, String)> {
        self.read_record(id)
            .map_err(|e| (EXIT_TAMPERED, e))?
            .ok_or_else(|| (EXIT_NOT_FOUND, format!("{label} not found: {id}")))
    }

    /// Start a new trajectory with atomic `record.json` and sealed genesis entries.
    pub fn start(
        &self,
        id: &str,
        goal: &str,
        scope: ScopePolicy,
        ts: u64,
    ) -> Result<TrajectoryRecord, String> {
        Self::validate_id(id)?;
        let rec = TrajectoryRecord {
            id: id.to_string(),
            goal: goal.to_string(),
            status: TrajectoryStatus::Running,
            created_ts: ts,
            updated_ts: ts,
            head_seq: 1,
            sdk_pin: SDK_PIN_DEFAULT.to_string(),
            parent_id: None,
            fork_from_seq: None,
            successor_id: None,
            scope,
        };
        self.append_admission(ts, "admit", json!({"traj_id": id, "goal": goal}))
            .map_err(|e| e.to_string())?;
        self.write_record(&rec)?;
        self.log_ledger(id)
            .append(ts, "start", json!({"goal": goal, "sdk_pin": rec.sdk_pin}))
            .map_err(|e| e.to_string())?;
        Ok(rec)
    }

    /// Compute active stops from `stops/ledger.jsonl` (or `stops/active/*.json` after `FLCHAIN2`
    /// verification when `stops/ledger.jsonl.chain` exists). If `traj_id` is Some, filter to matching or "*".
    pub fn active_stops(&self, traj_id: Option<&str>) -> Result<Vec<StopRecord>, TamperError> {
        let path = self.stops_ledger().path().to_path_buf();
        if crate::fire_chain::has_chain(&path)? {
            return crate::fire_chain::active_stops_flchain2(&self.root, traj_id);
        }
        let entries = self.stops_ledger().verify_and_read()?;
        let mut stops: BTreeMap<String, StopRecord> = BTreeMap::new();
        for entry in entries {
            match entry.kind.as_str() {
                "stop" => {
                    if let Ok(stop) = serde_json::from_value::<StopRecord>(entry.payload) {
                        stops.insert(stop.stop_id.clone(), stop);
                    }
                }
                "lift" => {
                    if let Ok(lift) = serde_json::from_value::<LiftRecord>(entry.payload) {
                        stops.remove(&lift.stop_id);
                    }
                }
                _ => {}
            }
        }
        let filtered = stops
            .into_values()
            .filter(|s| match traj_id {
                None => true,
                Some(id) => matches!(s.scope.as_str(), "*" | "all") || s.scope == id,
            })
            .collect();
        Ok(filtered)
    }

    pub fn record_event(
        &self,
        traj_id: &str,
        kind: &str,
        payload: Value,
        ts: u64,
    ) -> Result<SealedEntry, (i32, String)> {
        let mut rec = self.require_record(traj_id, "trajectory")?;
        let entry = self.log_ledger(traj_id).append(ts, kind, payload).map_err(tamper_err)?;
        match kind {
            "red" => rec.status = TrajectoryStatus::Red,
            "cure_red" => rec.status = TrajectoryStatus::Running,
            "wait" => rec.status = TrajectoryStatus::Waiting,
            "complete" => rec.status = TrajectoryStatus::Completed,
            _ => {}
        }
        rec.head_seq = entry.seq;
        rec.updated_ts = ts;
        self.write_record(&rec).map_err(|e| (1, e))?;
        Ok(entry)
    }
}

fn tamper_err(e: TamperError) -> (i32, String) {
    (EXIT_TAMPERED, e.to_string())
}

/// The sealed-ledger verification cache, a bounded LRU.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    let mut out = Vec::new();
    if let Some(cache) = SEALED_LEDGER_CACHE.get() {
        out.push(
            fleetd_infra::heap::Reading::new(
                "actuators.sealed_ledger",
                "fire.rs:SEALED_LEDGER_CACHE",
                "SEALED_LEDGER_CACHE_MAX",
            )
            .bound(SEALED_LEDGER_CACHE_MAX)
            .read(cache, |r, held| r.entries(held.entries.len())),
        );
    }
    out.extend(crate::fire_chain::census());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_uncheckable_sealed_ledger_is_a_tamper_error_not_an_empty_chain() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("fleet-fire-uncheckable-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = FireHome::open(&root).unwrap();
        // A ledger that is genuinely absent still reads empty (the control).
        assert!(home.stops_ledger().verify_and_read().unwrap().is_empty());
        home.stops_ledger().append(1, "stop", json!({"why": "x"})).unwrap();
        assert_eq!(home.stops_ledger().verify_and_read().unwrap().len(), 1);
        // A trajectory whose record the caller cannot check is an error, never "no such record".
        let rec = TrajectoryRecord {
            id: "t1".into(),
            goal: "g".into(),
            status: TrajectoryStatus::Running,
            created_ts: 1,
            updated_ts: 1,
            head_seq: 0,
            sdk_pin: SDK_PIN_DEFAULT.into(),
            parent_id: None,
            fork_from_seq: None,
            successor_id: None,
            scope: ScopePolicy::default(),
        };
        home.write_record(&rec).unwrap();
        assert!(home.read_record("t1").unwrap().is_some());
        let stops = root.join("stops");
        let traj = root.join("traj");
        let traj_t1 = traj.join("t1");
        fs::set_permissions(&stops, fs::Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(&traj_t1, fs::Permissions::from_mode(0o000)).unwrap();
        let ledger = home.stops_ledger().verify_and_read();
        let record = home.read_record("t1");
        fs::set_permissions(&stops, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&traj_t1, fs::Permissions::from_mode(0o700)).unwrap();
        if fs::read_dir(&stops).is_err() {
            // Root ignores the mode bits; this probe proves nothing for root and is skipped.
            let _ = fs::remove_dir_all(&root);
            return;
        }
        let e = ledger.expect_err("an uncheckable sealed ledger must not read as empty");
        assert!(e.reason.contains("cannot check ledger path"), "{e}");
        let e = record.expect_err("an uncheckable record path must not read as absent");
        assert!(e.contains("cannot check record.json"), "{e}");
        let _ = fs::remove_dir_all(&root);
    }

    /// A dangling link at a sealed ledger's path is not an absent ledger: appending must refuse instead of
    /// creating the link's target with a fresh seq-1 chain.
    #[test]
    fn a_dangling_link_at_a_sealed_ledger_path_refuses_an_append() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("fleet-fire-dangling-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = FireHome::open(&root).unwrap();
        let target = root.join("nowhere.jsonl");
        symlink(&target, root.join("stops").join("ledger.jsonl")).unwrap();
        let read = home.stops_ledger().verify_and_read();
        let appended = home.stops_ledger().append(1, "stop", json!({"why": "x"}));
        assert!(read.is_err(), "a dangling link is a tamper error, never an empty chain: {read:?}");
        assert!(appended.is_err(), "append refuses: {appended:?}");
        assert!(!target.exists(), "the link's target was never created");
        let _ = fs::remove_dir_all(&root);
    }

    /// Steady-state racy-clean stat cache hits read 0 bytes for both valid and tampered ledgers,
    /// and invalidate immediately on mutation or symlink swap.
    #[test]
    fn sealed_ledger_racy_clean_stat_cache_reads_zero_bytes_and_invalidates_on_change() {
        let root = std::env::temp_dir().join(format!(
            "fire-racy-cache-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&root);
        let home = FireHome::open(&root).unwrap();

        // 1. Valid multi-entry ledger: populate cache with a clock 5s past the file's timestamps.
        let stops = home.stops_ledger();
        for i in 0..30u64 {
            stops
                .append(1_700_000_000 + i, "stop", json!({"id": i, "pad": "x".repeat(512)}))
                .unwrap();
        }
        let stat = ledger_stat_key(&fs::symlink_metadata(stops.path()).unwrap());
        let future_ns = stat.mtime_ns.max(stat.ctime_ns) + SEALED_LEDGER_RACY_CLEAN_NS + 3_000_000_000;
        let (_, entries1) = stops.verify_stream_at(true, future_ns).unwrap();
        assert_eq!(entries1.len(), 30);

        // Measure `/proc/thread-self/io` self-probe cost right before each loop because writing or
        // reading a 1 MiB ledger grows the decimal digit lengths of `rchar`/`wchar`/`write_bytes`
        // inside `/proc/thread-self/io` itself (e.g. 101 B -> 104 B). Allow +16 B slack for a
        // power-of-10 digit rollover during the probe; any real ledger read pulls at least a full
        // BufReader fill (thousands of bytes).
        let self_probe_bytes = || {
            fleetd_infra::proc::thread_read_bytes()
                .zip(fleetd_infra::proc::thread_read_bytes())
                .map(|(a, b)| b.saturating_sub(a))
                .unwrap_or(0)
        };
        let self_probe_valid = self_probe_bytes();
        let r0 = fleetd_infra::proc::thread_read_bytes();
        for _ in 0..5 {
            let (_, rows) = stops.verify_stream_at(true, future_ns).unwrap();
            assert_eq!(rows.len(), 30);
            let (tail, _) = stops.verify_stream_at(false, future_ns).unwrap();
            assert_eq!(tail.map(|(s, _)| s), Some(30));
        }
        if let Some(delta) = r0
            .zip(fleetd_infra::proc::thread_read_bytes())
            .map(|(a, b)| b.saturating_sub(a))
        {
            assert!(
                delta <= self_probe_valid.saturating_add(16),
                "racy-clean unchanged valid ledger must read 0 file bytes (got delta={delta}, self_probe={self_probe_valid})"
            );
        }

        // Appending invalidates the cache immediately.
        stops
            .append(1_700_000_999, "stop", json!({"id": 999}))
            .unwrap();
        assert_eq!(stops.verify_and_read().unwrap().len(), 31);

        let adm = home.admissions_ledger();
        let legacy_line = "{\"what\":\"start\",\"competency\":\"inbox-row\",\"pad\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"}\n";
        let mut buf = String::with_capacity(1_050_000);
        while buf.len() < 1_048_576 {
            buf.push_str(legacy_line);
        }
        fs::write(adm.path(), &buf).unwrap();
        let adm_stat = ledger_stat_key(&fs::symlink_metadata(adm.path()).unwrap());
        let adm_future = adm_stat.mtime_ns.max(adm_stat.ctime_ns) + SEALED_LEDGER_RACY_CLEAN_NS + 3_000_000_000;

        let r_cold0 = fleetd_infra::proc::thread_read_bytes();
        let err1 = adm.verify_stream_at(false, adm_future).unwrap_err();
        assert_eq!(err1.line, 1);
        if let Some(cold) = r_cold0
            .zip(fleetd_infra::proc::thread_read_bytes())
            .map(|(a, b)| b.saturating_sub(a))
        {
            assert!(cold <= 32 * 1024, "cold line-1 tamper must stop early, read {cold} B");
        }

        let self_probe_tampered = self_probe_bytes();
        let r_warm0 = fleetd_infra::proc::thread_read_bytes();
        for _ in 0..5 {
            let err = adm.verify_stream_at(false, adm_future).unwrap_err();
            assert_eq!(err.line, 1);
        }
        if let Some(warm) = r_warm0
            .zip(fleetd_infra::proc::thread_read_bytes())
            .map(|(a, b)| b.saturating_sub(a))
        {
            assert!(
                warm <= self_probe_tampered.saturating_add(16),
                "racy-clean unchanged tampered ledger must read 0 file bytes (got warm={warm}, self_probe={self_probe_tampered})"
            );
        }

        // Removing the tampered file immediately clears the cached verdict.
        fs::remove_file(adm.path()).unwrap();
        assert!(adm.verify_and_read().unwrap().is_empty());

        let _ = fs::remove_dir_all(&root);
    }
}
