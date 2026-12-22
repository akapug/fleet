//! `fire`: trajectory `Home` store (`0700`, atomic `record.json`, sealed causal hash-chain ledgers,
//! non-blocking `LockGuard` `step.lock`), `Stops` + person-only `lift`, `Scope` default-refuse
//! guard, `step` exit codes (`0`/`3`/`4`/`5`/`6`/`7`), `fork`/`rewind`/`successor` NDJSON bridge
//! protocol for `bridge.mjs`, 4-tier `inbox`/`inbox-row`, and `console_fire` cached fold.

use crate::{arg_val, atomic_write, ensure_dir_0700, now_secs, CommandResult, Duty14Context};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{open_no_follow, read_regular, LockGuard};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const EXIT_OK: i32 = 0;
pub const EXIT_BUSY: i32 = 3;
pub const EXIT_STOPPED: i32 = 4;
pub const EXIT_SCOPE_REFUSED: i32 = 5;
pub const EXIT_NOT_FOUND: i32 = 6;
pub const EXIT_TAMPERED: i32 = 7;

pub const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";
pub const SDK_PIN_DEFAULT: &str = "bridge-mjs-v1";

pub const LOCAL_MODEL_ARM: &str = "qwen4-35b-a3b";

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FireConfig {
    pub(crate) login_home: String,
    pub(crate) sdk_vendor_dir: String,
    pub(crate) sdk_vendor_sha256: String,
    pub(crate) default_model: String,
    pub(crate) auto_route: bool,
    pub(crate) budget_tokens: u64,
    pub(crate) budget_requests: u64,
    pub(crate) budget_output_weight: f64,
    /// `fire.cures_per_day`: the cures that may ask the model in one UTC day.
    pub(crate) cures_per_day: u64,
    pub(crate) repo: String,
    pub(crate) adopt_tools: bool,
    pub(crate) inbox_ack_forms: Vec<String>,
    /// `fire.bridge_path`: the bridge a cure's step runs, empty for the one this release carries.
    pub(crate) bridge_path: String,
}

impl Default for FireConfig {
    fn default() -> Self {
        Self {
            login_home: String::new(),
            sdk_vendor_dir: String::new(),
            sdk_vendor_sha256: String::new(),
            default_model: "claude-haiku-5-5".to_string(),
            auto_route: true,
            budget_tokens: 60_000,
            budget_requests: 12,
            budget_output_weight: 5.0,
            cures_per_day: 200,
            repo: String::new(),
            adopt_tools: false,
            inbox_ack_forms: vec![
                "fact:landed".to_string(),
                "fact:task-closed".to_string(),
                "claim:taken".to_string(),
                "claim:released".to_string(),
            ],
            bridge_path: String::new(),
        }
    }
}

impl FireConfig {
    /// Every catalog key [`FireConfig::read`] asks for.
    const KEYS: [&'static str; 13] = [
        "fire.login_home",
        "fire.sdk_vendor_dir",
        "fire.sdk_vendor_sha256",
        "fire.default_model",
        "fire.auto_route",
        "fire.budget_tokens",
        "fire.budget_requests",
        "fire.budget_output_weight",
        "fire.repo",
        "fire.adopt_tools",
        "fire.inbox_ack_forms",
        "fire.bridge_path",
        "fire.cures_per_day",
    ];

    pub(crate) fn load(global: &Path) -> Self {
        if global.as_os_str().is_empty() {
            return Self::default();
        }
        let vals: BTreeMap<&str, Value> = Self::KEYS
            .into_iter()
            .zip(crate::secrets_notify::fleet_settings(global, &Self::KEYS))
            .filter_map(|(key, val)| val.map(|v| (key, v)))
            .collect();
        Self::read(|key| vals.get(key).cloned().unwrap_or(Value::Null))
    }

    /// The configuration as any settings reader answers it: [`FireConfig::load`]'s fold, or the clock's own reader
    /// (resident.rs), so a cure and `fleet fire step` price by one parse. A null or unusable value is the default.
    pub(crate) fn read(get: impl Fn(&str) -> Value) -> Self {
        let mut cfg = Self::default();
        let text = |key: &str, fallback: &str| get(key).as_str().unwrap_or(fallback).to_owned();
        let flag = |key: &str, fallback: bool| get(key).as_bool().unwrap_or(fallback);
        let count = |key: &str, fallback: u64| get(key).as_u64().filter(|&n| n > 0).unwrap_or(fallback);
        cfg.login_home = text("fire.login_home", &cfg.login_home);
        cfg.sdk_vendor_dir = text("fire.sdk_vendor_dir", &cfg.sdk_vendor_dir);
        cfg.sdk_vendor_sha256 = text("fire.sdk_vendor_sha256", &cfg.sdk_vendor_sha256);
        let model = text("fire.default_model", &cfg.default_model);
        if !model.trim().is_empty() {
            cfg.default_model = model;
        }
        cfg.auto_route = flag("fire.auto_route", cfg.auto_route);
        cfg.budget_tokens = count("fire.budget_tokens", cfg.budget_tokens);
        cfg.budget_requests = count("fire.budget_requests", cfg.budget_requests);
        cfg.cures_per_day = count("fire.cures_per_day", cfg.cures_per_day);
        if let Some(w) = get("fire.budget_output_weight").as_f64().filter(|w| w.is_finite() && *w > 0.0) {
            cfg.budget_output_weight = w;
        }
        cfg.repo = text("fire.repo", &cfg.repo);
        cfg.adopt_tools = flag("fire.adopt_tools", cfg.adopt_tools);
        if let Some(arr) = get("fire.inbox_ack_forms").as_array() {
            cfg.inbox_ack_forms = arr.iter().filter_map(Value::as_str).map(str::to_owned).collect();
        }
        cfg.bridge_path = text("fire.bridge_path", &cfg.bridge_path);
        cfg
    }

    pub(crate) fn weighted_tokens(&self, input_tokens: u64, output_tokens: u64) -> u64 {
        let weighted_out = (output_tokens as f64 * self.budget_output_weight).ceil() as u64;
        input_tokens.saturating_add(weighted_out)
    }

    /// Whether a sealed form (`tag:kind` / `tag:state`) is admitted for code auto-ack (`fire.inbox_ack_forms`).
    pub(crate) fn form_ackable(&self, form: &str) -> bool {
        self.inbox_ack_forms.iter().any(|f| f == form)
    }

    /// Active SDK pin: configured `fire.sdk_vendor_sha256` when non-empty, else `SDK_PIN_DEFAULT`.
    pub(crate) fn effective_sdk_pin(&self) -> &str {
        if self.sdk_vendor_sha256.trim().is_empty() {
            SDK_PIN_DEFAULT
        } else {
            self.sdk_vendor_sha256.as_str()
        }
    }

    pub fn model_arm(&self, asked: Option<&str>) -> String {
        match asked.map(str::trim).filter(|m| !m.is_empty()) {
            Some(m) => m.to_string(),
            None => self.default_model.clone(),
        }
    }

    /// Whether a model step has its box-local login and vendor SDK tree configured.
    pub(crate) fn step_ready(&self) -> Result<(), &'static str> {
        if self.login_home.trim().is_empty() {
            return Err("fire.login_home is empty");
        }
        if self.sdk_vendor_dir.trim().is_empty() {
            return Err("fire.sdk_vendor_dir is empty");
        }
        if self.sdk_vendor_sha256.trim().is_empty() {
            return Err("fire.sdk_vendor_sha256 is empty");
        }
        Ok(())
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
        let line = serde_json::to_string(&entry)
            .map_err(|e| self.err(seq as usize, format!("serialize error: {e}")))?;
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
        writeln!(f, "{line}")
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeHookMode {
    CanUseTool,
    PreToolUse,
}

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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScopeDecision {
    pub allowed: bool,
    pub mode: ScopeHookMode,
    pub tool: String,
    pub target: Option<String>,
    pub reason: String,
}

impl ScopePolicy {
    fn decision(
        allowed: bool,
        mode: ScopeHookMode,
        tool: &str,
        target: Option<&str>,
        reason: impl Into<String>,
    ) -> ScopeDecision {
        ScopeDecision {
            allowed,
            mode,
            tool: tool.to_string(),
            target: target.map(str::to_string),
            reason: reason.into(),
        }
    }

    /// Default-refuse evaluation: deny rules win; otherwise an explicit allow rule must match.
    pub fn decide(&self, mode: ScopeHookMode, tool: &str, target: Option<&str>) -> ScopeDecision {
        // Explicit deny always wins; otherwise an explicit allow rule is required.
        for (allow, verb) in [(false, "explicitly denied"), (true, "allowed")] {
            if let Some(rule) = self.rules.iter().find(|r| r.allow == allow && Self::matches(r, tool, target)) {
                return Self::decision(allow, mode, tool, target, format!("{verb} by rule for tool '{}'", rule.tool));
            }
        }
        Self::decision(false, mode, tool, target, "default-refuse: no matching allow rule")
    }

    fn matches(rule: &ScopeRule, tool: &str, target: Option<&str>) -> bool {
        let tool_ok = rule.tool == "*" || rule.tool == tool;
        if !tool_ok {
            return false;
        }
        match &rule.path_prefix {
            None => true,
            Some(prefix) => target.is_some_and(|t| path_matches_prefix(t, prefix, rule.allow)),
        }
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn path_matches_prefix(target: &str, prefix: &str, is_allow: bool) -> bool {
    if target.is_empty() || prefix.is_empty() || target.contains('\0') || prefix.contains('\0') {
        return false;
    }
    let tp = Path::new(target);
    if is_allow && tp.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return false;
    }
    normalize_lexical(tp).starts_with(normalize_lexical(Path::new(prefix)))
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
// Bridge NDJSON protocol (`bridge.mjs`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum BridgeFrame {
    Start {
        traj_id: String,
        goal: String,
        sdk_pin: String,
    },
    Step {
        traj_id: String,
        seq: u64,
        tool: String,
        target: Option<String>,
    },
    Fork {
        parent_id: String,
        child_id: String,
        from_seq: u64,
        reason: String,
    },
    Rewind {
        traj_id: String,
        to_seq: u64,
        reason: String,
    },
    Successor {
        traj_id: String,
        next_id: String,
        reason: String,
    },
    Event {
        traj_id: String,
        kind: String,
        payload: Value,
    },
    ScopeCheck {
        traj_id: String,
        decision: ScopeDecision,
    },
    Result {
        traj_id: String,
        exit_code: i32,
        summary: String,
    },
}

impl BridgeFrame {
    pub fn to_ndjson_line(&self) -> Result<String, String> {
        let mut s = serde_json::to_string(self).map_err(|e| format!("encode bridge frame: {e}"))?;
        s.push('\n');
        Ok(s)
    }

    pub fn from_ndjson_line(line: &str) -> Result<Self, String> {
        serde_json::from_str(line.trim()).map_err(|e| format!("decode bridge frame: {e}"))
    }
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboxRow {
    pub traj_id: String,
    pub tier: u8, // 0=red/stopped, 1=waiting/needs decision, 2=running, 3=completed/superseded
    pub status: TrajectoryStatus,
    pub summary: String,
    pub updated_ts: u64,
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

    pub fn step_lock_path(&self, id: &str) -> PathBuf {
        self.traj_dir(id).join("step.lock")
    }

    pub fn stops_ledger(&self) -> SealedLedger {
        SealedLedger::new(self.root.join("stops").join("ledger.jsonl"))
    }

    pub fn admissions_ledger(&self) -> SealedLedger {
        SealedLedger::new(self.root.join("admissions.jsonl"))
    }

    fn verify_admissions(&self) -> Result<(), TamperError> {
        let path = self.admissions_ledger().path().to_path_buf();
        if crate::fire_chain::has_chain(&path)? {
            crate::fire_chain::verify_flchain2(&path).map(|_| ())
        } else {
            self.admissions_ledger().verify_tail().map(|_| ())
        }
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

    pub fn corrections_ledger(&self) -> SealedLedger {
        SealedLedger::new(self.root.join("corrections.jsonl"))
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

    fn verify_seq(&self, id: &str, seq: u64, op: &str) -> Result<(), (i32, String)> {
        let log = self.log_ledger(id).verify_and_read().map_err(tamper_err)?;
        if seq == 0 || seq > log.len() as u64 {
            return Err((EXIT_NOT_FOUND, format!("{op} seq {seq} out of range (1..={})", log.len())));
        }
        Ok(())
    }

    pub fn list_records(&self) -> Result<Vec<TrajectoryRecord>, String> {
        let traj_root = self.root.join("traj");
        match absent(&traj_root) {
            Ok(true) => return Ok(Vec::new()),
            Ok(false) => {}
            Err(e) => return Err(format!("cannot check traj root ({}): {e}", traj_root.display())),
        }
        let mut records = Vec::new();
        for entry in fs::read_dir(&traj_root).map_err(|e| format!("readdir traj: {e}"))? {
            let entry = entry.map_err(|e| format!("readdir entry: {e}"))?;
            if let Some(id) = entry.file_name().to_str() {
                if let Some(rec) = self.read_record(id)? {
                    records.push(rec);
                }
            }
        }
        records.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(records)
    }

    /// Start a new trajectory with atomic `record.json` and sealed genesis entries.
    pub fn start(
        &self,
        id: &str,
        goal: &str,
        scope: ScopePolicy,
        ts: u64,
    ) -> Result<(TrajectoryRecord, BridgeFrame), String> {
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
        let frame = BridgeFrame::Start {
            traj_id: id.to_string(),
            goal: goal.to_string(),
            sdk_pin: rec.sdk_pin.clone(),
        };
        Ok((rec, frame))
    }

    /// Acquire non-blocking exclusive `step.lock` via `fleetd_infra::fs::LockGuard`.
    pub fn try_lock_step(&self, id: &str) -> Result<Option<LockGuard>, String> {
        let path = self.step_lock_path(id);
        match LockGuard::try_exclusive(&path) {
            Ok(guard) => Ok(Some(guard)),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(format!("try_lock step.lock: {e}")),
        }
    }

    /// Record a stop in `stops/ledger.jsonl` (or `stops/active/<id>.json` + sealed `FLCHAIN2`
    /// row when `stops/ledger.jsonl.chain` exists).
    pub fn add_stop(
        &self,
        scope: &str,
        reason: &str,
        actor: &str,
        ts: u64,
    ) -> Result<StopRecord, TamperError> {
        let id_material = format!("{ts}:{scope}:{reason}:{actor}");
        let stop_id = format!("stop_{}", &sha256_hex(id_material.as_bytes())[..12]);
        let stop = StopRecord {
            stop_id,
            scope: scope.to_string(),
            reason: reason.to_string(),
            actor: actor.to_string(),
            ts,
        };
        let path = self.stops_ledger().path().to_path_buf();
        if crate::fire_chain::has_chain(&path)? {
            crate::fire_chain::add_stop_flchain2(&self.root, &stop)?;
        } else {
            self.stops_ledger().append(
                ts,
                "stop",
                serde_json::to_value(&stop).unwrap_or(Value::Null),
            )?;
        }
        Ok(stop)
    }

    /// Person-only lift: refuses whenever `FLEET_FIRE_TRAJECTORY` (or ancestor marker) is in `env`.
    pub fn lift_stop(
        &self,
        stop_id: &str,
        actor: &str,
        reason: &str,
        env: &BTreeMap<String, String>,
        ts: u64,
    ) -> Result<LiftRecord, (i32, String)> {
        if env.contains_key("FLEET_FIRE_TRAJECTORY")
            || env.contains_key("FLEET_FIRE_ANCESTOR")
            || std::env::var_os("FLEET_FIRE_TRAJECTORY").is_some()
        {
            return Err((
                EXIT_SCOPE_REFUSED,
                "lift is person-only: refused because FLEET_FIRE_TRAJECTORY is set in environment"
                    .to_string(),
            ));
        }
        let active = self.active_stops(None).map_err(tamper_err)?;
        if !active.iter().any(|s| s.stop_id == stop_id) {
            return Err((EXIT_NOT_FOUND, format!("active stop not found: {stop_id}")));
        }
        let lift = LiftRecord {
            stop_id: stop_id.to_string(),
            actor: actor.to_string(),
            reason: reason.to_string(),
            ts,
        };
        let path = self.stops_ledger().path().to_path_buf();
        if crate::fire_chain::has_chain(&path).map_err(tamper_err)? {
            crate::fire_chain::lift_stop_flchain2(&self.root, &lift)?;
        } else {
            self.stops_ledger()
                .append(ts, "lift", serde_json::to_value(&lift).unwrap_or(Value::Null))
                .map_err(tamper_err)?;
        }
        Ok(lift)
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

    /// Execute one bounded step with exact exit codes:
    /// - 6 (`EXIT_NOT_FOUND`): trajectory missing
    /// - 7 (`EXIT_TAMPERED`): sealed ledger tampered
    /// - 3 (`EXIT_BUSY`): `step.lock` already held
    /// - 4 (`EXIT_STOPPED`): active stop applies
    /// - 5 (`EXIT_SCOPE_REFUSED`): default-refuse Scope guard rejected tool
    /// - 0 (`EXIT_OK`): step recorded
    pub fn step(
        &self,
        traj_id: &str,
        tool: &str,
        target: Option<&str>,
        mode: ScopeHookMode,
        ts: u64,
    ) -> CommandResult {
        let mut rec = match self.require_record(traj_id, "trajectory") {
            Ok(r) => r,
            Err((rc, e)) => return CommandResult::fail(rc, e),
        };

        // Verify all sealed ledgers before mutating anything.
        if let Err(e) = self.log_ledger(traj_id).verify_tail() {
            return CommandResult::fail(EXIT_TAMPERED, e.to_string());
        }
        if let Err(e) = self.verify_admissions() {
            return CommandResult::fail(EXIT_TAMPERED, e.to_string());
        }
        if let Err(e) = self.corrections_ledger().verify_tail() {
            return CommandResult::fail(EXIT_TAMPERED, e.to_string());
        }
        let stops = match self.active_stops(Some(traj_id)) {
            Ok(s) => s,
            Err(e) => return CommandResult::fail(EXIT_TAMPERED, e.to_string()),
        };

        // Acquire non-blocking step.lock.
        let _lock = match self.try_lock_step(traj_id) {
            Ok(Some(f)) => f,
            Ok(None) => return CommandResult::fail(EXIT_BUSY, format!("trajectory {traj_id} is busy (step.lock held)")),
            Err(e) => return CommandResult::fail(EXIT_BUSY, e),
        };

        // Check active stops.
        if !stops.is_empty() {
            rec.status = TrajectoryStatus::Stopped;
            rec.updated_ts = ts;
            let _ = self.write_record(&rec);
            return CommandResult::fail_json(
                EXIT_STOPPED,
                format!("trajectory {traj_id} blocked by {} active stop(s)", stops.len()),
                json!({"traj_id": traj_id, "stops": stops}),
            );
        }

        // Check Scope default-refuse guard.
        let decision = rec.scope.decide(mode, tool, target);
        if !decision.allowed {
            let _ = self.log_ledger(traj_id).append(ts, "scope_refused", serde_json::to_value(&decision).unwrap_or(Value::Null));
            return CommandResult::fail_json(
                EXIT_SCOPE_REFUSED,
                format!("scope refused: {}", decision.reason),
                json!({"traj_id": traj_id, "decision": decision}),
            );
        }

        let entry = match self.log_ledger(traj_id).append(ts, "step", json!({"tool": tool, "target": target, "decision": decision})) {
            Ok(e) => e,
            Err(e) => return CommandResult::fail(EXIT_TAMPERED, e.to_string()),
        };

        rec.head_seq = entry.seq;
        rec.updated_ts = ts;
        rec.status = TrajectoryStatus::Running;
        if let Err(e) = self.write_record(&rec) {
            return CommandResult::fail(1, e);
        }

        let frame = BridgeFrame::Step {
            traj_id: traj_id.to_string(),
            seq: entry.seq,
            tool: tool.to_string(),
            target: target.map(str::to_string),
        };
        CommandResult::ok_json(json!({"traj_id": traj_id, "seq": entry.seq, "hash": entry.hash, "bridge_frame": frame}))
    }

    pub fn correct(
        &self,
        traj_id: &str,
        note: &str,
        actor: &str,
        ts: u64,
    ) -> Result<SealedEntry, (i32, String)> {
        self.require_record(traj_id, "trajectory")?;
        let corr = self
            .corrections_ledger()
            .append(ts, "correction", json!({"traj_id": traj_id, "note": note, "actor": actor}))
            .map_err(tamper_err)?;
        self.log_ledger(traj_id)
            .append(ts, "correction", json!({"note": note, "actor": actor}))
            .map_err(tamper_err)?;
        Ok(corr)
    }

    pub fn fork(
        &self,
        parent_id: &str,
        child_id: &str,
        from_seq: u64,
        reason: &str,
        ts: u64,
    ) -> Result<(TrajectoryRecord, BridgeFrame), (i32, String)> {
        Self::validate_id(parent_id).map_err(|e| (1, e))?;
        Self::validate_id(child_id).map_err(|e| (1, e))?;
        let parent = self.require_record(parent_id, "parent trajectory")?;
        self.verify_seq(parent_id, from_seq, "fork")?;

        let child = TrajectoryRecord {
            id: child_id.to_string(),
            goal: parent.goal.clone(),
            status: TrajectoryStatus::Running,
            created_ts: ts,
            updated_ts: ts,
            head_seq: 1,
            sdk_pin: parent.sdk_pin.clone(),
            parent_id: Some(parent_id.to_string()),
            fork_from_seq: Some(from_seq),
            successor_id: None,
            scope: parent.scope.clone(),
        };
        self.append_admission(
            ts,
            "fork",
            json!({"parent_id": parent_id, "child_id": child_id, "from_seq": from_seq, "reason": reason}),
        )
        .map_err(tamper_err)?;
        self.write_record(&child).map_err(|e| (1, e))?;
        self.log_ledger(child_id)
            .append(ts, "fork", json!({"parent_id": parent_id, "from_seq": from_seq, "reason": reason}))
            .map_err(tamper_err)?;
        let frame = BridgeFrame::Fork {
            parent_id: parent_id.to_string(),
            child_id: child_id.to_string(),
            from_seq,
            reason: reason.to_string(),
        };
        Ok((child, frame))
    }

    pub fn rewind(
        &self,
        traj_id: &str,
        to_seq: u64,
        reason: &str,
        ts: u64,
    ) -> Result<(TrajectoryRecord, BridgeFrame), (i32, String)> {
        let mut rec = self.require_record(traj_id, "trajectory")?;
        self.verify_seq(traj_id, to_seq, "rewind")?;
        self.log_ledger(traj_id)
            .append(ts, "rewind", json!({"to_seq": to_seq, "reason": reason}))
            .map_err(tamper_err)?;
        rec.head_seq = to_seq;
        rec.updated_ts = ts;
        self.write_record(&rec).map_err(|e| (1, e))?;
        let frame = BridgeFrame::Rewind {
            traj_id: traj_id.to_string(),
            to_seq,
            reason: reason.to_string(),
        };
        Ok((rec, frame))
    }

    pub fn successor(
        &self,
        traj_id: &str,
        next_id: &str,
        reason: &str,
        ts: u64,
    ) -> Result<(TrajectoryRecord, BridgeFrame), (i32, String)> {
        let mut rec = self.require_record(traj_id, "trajectory")?;
        rec.successor_id = Some(next_id.to_string());
        rec.status = TrajectoryStatus::Superseded;
        rec.updated_ts = ts;
        self.write_record(&rec).map_err(|e| (1, e))?;
        self.log_ledger(traj_id)
            .append(ts, "successor", json!({"next_id": next_id, "reason": reason}))
            .map_err(tamper_err)?;
        let frame = BridgeFrame::Successor {
            traj_id: traj_id.to_string(),
            next_id: next_id.to_string(),
            reason: reason.to_string(),
        };
        Ok((rec, frame))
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

    /// 4-tier inbox sorter:
    /// Tier 0: Red / Stopped (or blocked by active stop)
    /// Tier 1: Waiting (human decision / admission)
    /// Tier 2: Running
    /// Tier 3: Completed / Superseded
    pub fn inbox(&self) -> Result<Vec<InboxRow>, String> {
        let records = self.list_records()?;
        let stops = self.active_stops(None).map_err(|e| e.to_string())?;
        let global_stop = stops.iter().any(|s| matches!(s.scope.as_str(), "*" | "all"));
        let stopped_ids: BTreeSet<String> = stops.iter().map(|s| s.scope.clone()).collect();

        let mut rows: Vec<InboxRow> = records
            .into_iter()
            .map(|rec| {
                let tier = if global_stop || stopped_ids.contains(&rec.id) {
                    0
                } else {
                    match rec.status {
                        TrajectoryStatus::Red | TrajectoryStatus::Stopped => 0,
                        TrajectoryStatus::Waiting => 1,
                        TrajectoryStatus::Running => 2,
                        TrajectoryStatus::Completed | TrajectoryStatus::Superseded => 3,
                    }
                };
                InboxRow {
                    traj_id: rec.id,
                    tier,
                    status: rec.status,
                    summary: rec.goal,
                    updated_ts: rec.updated_ts,
                }
            })
            .collect();
        rows.sort_by(|a, b| {
            a.tier
                .cmp(&b.tier)
                .then_with(|| b.updated_ts.cmp(&a.updated_ts))
                .then_with(|| a.traj_id.cmp(&b.traj_id))
        });
        Ok(rows)
    }

    pub fn cold_read(&self, traj_id: &str) -> Result<Value, (i32, String)> {
        let rec = self.require_record(traj_id, "trajectory")?;
        let log = self.log_ledger(traj_id).verify_and_read().map_err(tamper_err)?;
        let stops = self.active_stops(Some(traj_id)).map_err(tamper_err)?;
        Ok(json!({
            "record": rec,
            "entry_count": log.len(),
            "last_entry": log.last(),
            "active_stops": stops,
        }))
    }
}

fn tamper_err(e: TamperError) -> (i32, String) {
    (EXIT_TAMPERED, e.to_string())
}

// ---------------------------------------------------------------------------
// `console_fire` cached fold
// ---------------------------------------------------------------------------

const FIRE_FOLD_CACHE_MAX: usize = 64;

#[derive(Default)]
struct FireFoldCache {
    clock: u64,
    entries: BTreeMap<PathBuf, (u64, String, Value)>,
}

static FIRE_FOLD_CACHE: OnceLock<Mutex<FireFoldCache>> = OnceLock::new();

fn compute_fire_fingerprint(root: &Path) -> String {
    let mut parts = Vec::new();
    let collect_meta = |p: &Path, out: &mut Vec<String>| {
        if let Ok(meta) = fs::metadata(p) {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            out.push(format!("{}:{}:{}", p.display(), meta.len(), mtime));
        }
    };
    collect_meta(&root.join("stops/ledger.jsonl"), &mut parts);
    collect_meta(&root.join("stops/ledger.jsonl.chain"), &mut parts);
    collect_meta(&root.join("stops/active"), &mut parts);
    collect_meta(&root.join("admissions.jsonl"), &mut parts);
    collect_meta(&root.join("admissions.jsonl.chain"), &mut parts);
    collect_meta(&root.join("corrections.jsonl"), &mut parts);
    if let Ok(rd) = fs::read_dir(root.join("traj")) {
        let mut dirs: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
        dirs.sort();
        for d in dirs {
            collect_meta(&d.join("record.json"), &mut parts);
            collect_meta(&d.join("log.jsonl"), &mut parts);
        }
    }
    sha256_hex(parts.join("|").as_bytes())
}

/// Cached fold for console display of Fire state.
pub fn console_fire(fire_root: &Path) -> Result<Value, String> {
    let fp = compute_fire_fingerprint(fire_root);
    let cache = FIRE_FOLD_CACHE.get_or_init(|| Mutex::new(FireFoldCache::default()));
    if let Ok(mut guard) = cache.lock() {
        let tick = guard.clock.wrapping_add(1);
        guard.clock = tick;
        if let Some((used, cached_fp, val)) = guard.entries.get_mut(fire_root) {
            if cached_fp == &fp {
                *used = tick;
                return Ok(val.clone());
            }
        }
    }

    let home = FireHome::open(fire_root)?;
    let records = home.list_records()?;
    let active_stops = home.active_stops(None).map_err(|e| e.to_string())?;
    let inbox = home.inbox()?;
    let mut tier_counts = [0usize; 4];
    for row in &inbox {
        if (row.tier as usize) < tier_counts.len() {
            tier_counts[row.tier as usize] += 1;
        }
    }
    let val = json!({
        "fingerprint": fp,
        "trajectory_count": records.len(),
        "active_stops": active_stops,
        "tier_counts": {
            "tier0_urgent": tier_counts[0],
            "tier1_waiting": tier_counts[1],
            "tier2_running": tier_counts[2],
            "tier3_settled": tier_counts[3],
        },
        "inbox": inbox,
    });
    if let Ok(mut guard) = cache.lock() {
        let tick = guard.clock.wrapping_add(1);
        guard.clock = tick;
        if guard.entries.len() >= FIRE_FOLD_CACHE_MAX && !guard.entries.contains_key(fire_root) {
            let drop_n = (FIRE_FOLD_CACHE_MAX / 4).max(1);
            let mut by_age: Vec<(u64, PathBuf)> = guard
                .entries
                .iter()
                .map(|(k, (u, _, _))| (*u, k.clone()))
                .collect();
            by_age.sort_unstable_by_key(|(u, _)| *u);
            for (_, old_root) in by_age.into_iter().take(drop_n) {
                guard.entries.remove(&old_root);
            }
        }
        guard
            .entries
            .insert(fire_root.to_path_buf(), (tick, fp, val.clone()));
    }
    Ok(val)
}

// ---------------------------------------------------------------------------
// CLI dispatch (`fleet fire ...`)
// ---------------------------------------------------------------------------

fn id_arg<'a>(rest: &[&'a str]) -> Option<&'a str> {
    arg_val(rest, "--id").or_else(|| rest.first().copied())
}

fn hook_mode(rest: &[&str]) -> ScopeHookMode {
    if rest.contains(&"--pre-tool-use") {
        ScopeHookMode::PreToolUse
    } else {
        ScopeHookMode::CanUseTool
    }
}

fn seq_arg(rest: &[&str]) -> u64 {
    arg_val(rest, "--seq").and_then(|s| s.parse().ok()).unwrap_or(1)
}

fn json_res<T: Serialize>(res: Result<T, (i32, String)>) -> CommandResult {
    match res {
        Ok(v) => CommandResult::ok_json(serde_json::to_value(v).unwrap_or(Value::Null)),
        Err((rc, e)) => CommandResult::fail(rc, e),
    }
}

fn frame_res(res: Result<(TrajectoryRecord, BridgeFrame), (i32, String)>) -> CommandResult {
    json_res(res.map(|(rec, frame)| json!({"record": rec, "bridge_frame": frame})))
}

fn ok_or_rc<T: Serialize, E: ToString>(res: Result<T, E>, err_rc: i32) -> CommandResult {
    json_res(res.map_err(|e| (err_rc, e.to_string())))
}

pub fn dispatch(args: &[&str], ctx: &Duty14Context) -> CommandResult {
    let home = match FireHome::open(ctx.state_root.join("fire")) {
        Ok(h) => h,
        Err(e) => return CommandResult::fail(1, e),
    };
    let cfg = FireConfig::load(&ctx.global);
    let ts = ctx.now();
    let sub = args.first().copied().unwrap_or("list");
    let rest = if args.is_empty() { &[][..] } else { &args[1..] };
    let arg = |flag: &str, default: &'static str| arg_val(rest, flag).unwrap_or(default);

    match sub {
        "list" => ok_or_rc(home.list_records().map(|recs| json!({"trajectories": recs})), 1),
        "show" => match rest.first().copied() {
            Some(id) => json_res(home.cold_read(id)),
            None => CommandResult::fail(2, "usage: fire show <id>"),
        },
        "why" => {
            let Some(id) = rest.first().copied() else {
                return CommandResult::fail(2, "usage: fire why <id>");
            };
            ok_or_rc(
                home.active_stops(Some(id)).and_then(|stops| {
                    let log = home.log_ledger(id).verify_and_read()?;
                    let recent: Vec<_> = log.iter().rev().take(5).cloned().collect();
                    Ok(json!({"traj_id": id, "active_stops": stops, "recent_events": recent}))
                }),
                EXIT_TAMPERED,
            )
        }
        "stops" => ok_or_rc(home.active_stops(rest.first().copied()).map(|stops| json!({"stops": stops})), EXIT_TAMPERED),
        "decisions" => {
            let Some(id) = rest.first().copied() else {
                return CommandResult::fail(2, "usage: fire decisions <id>");
            };
            ok_or_rc(
                home.log_ledger(id).verify_and_read().map(|entries| {
                    let decs: Vec<_> = entries.into_iter().filter(|e| e.kind == "step" || e.kind == "scope_refused").collect();
                    json!({"traj_id": id, "decisions": decs})
                }),
                EXIT_TAMPERED,
            )
        }
        "sdk-pin" => CommandResult::ok_json(json!({
            "sdk_pin": cfg.effective_sdk_pin(),
            "sdk_vendor_dir": cfg.sdk_vendor_dir,
            "sdk_vendor_sha256": cfg.sdk_vendor_sha256,
            "step_ready": cfg.step_ready().is_ok(),
            // The bridge a step speaks to, or the plain no: a caller sees it before starting anything.
            // The bridge a cure's step speaks to: the file fire.bridge_path names, else the one this release carries.
            "bridge": match crate::fire_cure::bridge_path(&cfg.bridge_path, home.root()) {
                Ok(path) => json!(path.display().to_string()),
                Err(why) => json!(why),
            },
            // The arm a trajectory asks with nothing else named; a cure asks console.voice_front_model instead.
            "model_arm": cfg.model_arm(None),
        })),
        "start" => {
            let rules = arg_val(rest, "--allow")
                .map(|allow_tool| ScopeRule {
                    tool: allow_tool.to_string(),
                    path_prefix: arg_val(rest, "--prefix").map(str::to_string),
                    allow: true,
                })
                .into_iter()
                .collect();
            frame_res(home.start(id_arg(rest).unwrap_or("traj_default"), arg("--goal", "unspecified"), ScopePolicy { rules }, ts).map_err(|e| (1, e)))
        }
        "stop" => ok_or_rc(home.add_stop(arg("--scope", "*"), arg("--reason", "manual stop"), arg("--actor", "owner"), ts), EXIT_TAMPERED),
        "lift" => match id_arg(rest) {
            Some(stop_id) => json_res(home.lift_stop(stop_id, arg("--actor", "owner"), arg("--reason", "cleared by owner"), &ctx.env, ts)),
            None => CommandResult::fail(2, "usage: fire lift <stop_id>"),
        },
        "step" => match id_arg(rest) {
            Some(id) => {
                let tool = arg("--tool", "shell");
                if (tool == "adopt_tool" || tool.starts_with("adopt_tool:")) && !cfg.adopt_tools {
                    return CommandResult::fail_json(
                        EXIT_SCOPE_REFUSED,
                        "scope refused: fire.adopt_tools is off",
                        json!({"traj_id": id, "tool": tool, "reason": "fire.adopt_tools is off"}),
                    );
                }
                if let Ok(entries) = home.log_ledger(id).verify_and_read() {
                    let steps = entries.iter().filter(|e| e.kind == "step").count() as u64;
                    if steps >= cfg.budget_requests {
                        return CommandResult::fail_json(
                            EXIT_SCOPE_REFUSED,
                            format!("budget exhausted: {steps} >= fire.budget_requests ({})", cfg.budget_requests),
                            json!({"traj_id": id, "steps": steps, "budget_requests": cfg.budget_requests}),
                        );
                    }
                }
                let in_toks = arg_val(rest, "--tokens").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                let out_toks = arg_val(rest, "--output-tokens").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                let weighted = cfg.weighted_tokens(in_toks, out_toks);
                if weighted > cfg.budget_tokens {
                    return CommandResult::fail_json(
                        EXIT_SCOPE_REFUSED,
                        format!("budget exhausted: {weighted} > fire.budget_tokens ({})", cfg.budget_tokens),
                        json!({"traj_id": id, "weighted_tokens": weighted, "budget_tokens": cfg.budget_tokens, "budget_output_weight": cfg.budget_output_weight}),
                    );
                }
                home.step(id, tool, arg_val(rest, "--target"), hook_mode(rest), ts)
            }
            None => CommandResult::fail(2, "usage: fire step <id> --tool <tool>"),
        },
        "correct" => match id_arg(rest) {
            Some(id) => json_res(home.correct(id, arg("--note", ""), arg("--actor", "owner"), ts)),
            None => CommandResult::fail(2, "usage: fire correct <id> --note <text>"),
        },
        "fork" => frame_res(home.fork(arg("--parent", ""), arg("--child", ""), seq_arg(rest), arg("--reason", "fork"), ts)),
        "rewind" => frame_res(home.rewind(id_arg(rest).unwrap_or(""), seq_arg(rest), arg("--reason", "rewind"), ts)),
        "successor" => frame_res(home.successor(arg("--id", ""), arg("--next", ""), arg("--reason", "handoff"), ts)),
        "event" => json_res(home.record_event(arg("--id", ""), arg("--kind", "note"), json!({"msg": arg("--msg", "")}), ts)),
        "cure-red" => json_res(home.record_event(id_arg(rest).unwrap_or(""), "cure_red", json!({"note": arg("--note", "cured")}), ts)),
        "recover" | "follow" | "route" => json_res(
            home.cold_read(id_arg(rest).unwrap_or("")).map(|v| {
                json!({
                    "op": sub,
                    "state": v,
                    "ts": now_secs(),
                    "config": {
                        "default_model": cfg.default_model,
                        "auto_route": cfg.auto_route,
                        "budget_tokens": cfg.budget_tokens,
                        "budget_requests": cfg.budget_requests,
                        "budget_output_weight": cfg.budget_output_weight,
                        "login_home": cfg.login_home,
                        "repo": cfg.repo,
                        "adopt_tools": cfg.adopt_tools,
                        "inbox_ack_forms": cfg.inbox_ack_forms,
                    }
                })
            }),
        ),
        "cold-read" => json_res(home.cold_read(id_arg(rest).unwrap_or(""))),
        "inbox" | "inbox-row" => json_res(home.inbox().map_err(|e| (1, e)).and_then(|rows| {
            if sub == "inbox-row" {
                if let Some(id) = rest.first().copied() {
                    return rows
                        .into_iter()
                        .find(|r| r.traj_id == id)
                        .map(|row| serde_json::to_value(row).unwrap_or(Value::Null))
                        .ok_or_else(|| (EXIT_NOT_FOUND, format!("no inbox row for {id}")));
                }
            }
            if let Some(form) = arg_val(rest, "--form") {
                return Ok(json!({
                    "rows": rows,
                    "ack_forms": cfg.inbox_ack_forms,
                    "form": form,
                    "ackable": cfg.form_ackable(form),
                }));
            }
            Ok(json!({"rows": rows, "ack_forms": cfg.inbox_ack_forms}))
        })),
        "scope" => {
            let tool = arg("--tool", "");
            if (tool == "adopt_tool" || tool.starts_with("adopt_tool:")) && !cfg.adopt_tools {
                let decision = ScopeDecision {
                    allowed: false,
                    mode: hook_mode(rest),
                    tool: tool.to_string(),
                    target: arg_val(rest, "--target").map(str::to_string),
                    reason: "fire.adopt_tools is off: model-written tools are refused".to_string(),
                };
                return CommandResult::fail_json(
                    EXIT_SCOPE_REFUSED,
                    decision.reason.as_str(),
                    serde_json::to_value(&decision).unwrap_or(Value::Null),
                );
            }
            let policy = arg_val(rest, "--id")
                .and_then(|id| home.read_record(id).ok().flatten())
                .map(|r| r.scope)
                .unwrap_or_default();
            let decision = policy.decide(hook_mode(rest), tool, arg_val(rest, "--target"));
            let (rc, stderr) = if decision.allowed { (EXIT_OK, "") } else { (EXIT_SCOPE_REFUSED, decision.reason.as_str()) };
            CommandResult::fail_json(rc, stderr, serde_json::to_value(&decision).unwrap_or(Value::Null))
        }
        "console" => ok_or_rc(console_fire(home.root()), 1),
        other => CommandResult::fail(2, format!("unknown fire subcommand: {other}")),
    }
}

/// The console's fire fold and sealed-ledger verification cache; both are bounded LRUs.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    let mut out = Vec::new();
    if let Some(cache) = FIRE_FOLD_CACHE.get() {
        out.push(
            fleetd_infra::heap::Reading::new(
                "actuators.fire_fold",
                "fire.rs:FIRE_FOLD_CACHE",
                "FIRE_FOLD_CACHE_MAX",
            )
            .bound(FIRE_FOLD_CACHE_MAX)
            .read(cache, |r, held| r.of(held.entries.len(), &held.entries)),
        );
    }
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
        fs::set_permissions(&traj, fs::Permissions::from_mode(0o000)).unwrap();
        let listed = home.list_records();
        fs::set_permissions(&traj, fs::Permissions::from_mode(0o700)).unwrap();
        if fs::read_dir(&stops).is_err() {
            // Root ignores the mode bits; this probe proves nothing for root and is skipped.
            let _ = fs::remove_dir_all(&root);
            return;
        }
        let e = ledger.expect_err("an uncheckable sealed ledger must not read as empty");
        assert!(e.reason.contains("cannot check ledger path"), "{e}");
        let e = record.expect_err("an uncheckable record path must not read as absent");
        assert!(e.contains("cannot check record.json"), "{e}");
        let e = listed.expect_err("an uncheckable traj root must not list as empty");
        assert!(e.contains("readdir traj") || e.contains("cannot check traj root"), "{e}");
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

    #[test]
    fn fire_settings_drive_scope_budgets_sdk_pin_route_and_inbox_ack_forms() {
        let root = std::env::temp_dir().join(format!("fleet-fire-settings-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state = root.join("state");
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::write(
            global.join("settings.json"),
            json!({
                "fire.login_home": "/var/lib/fire-login",
                "fire.sdk_vendor_dir": "/opt/fire-sdk",
                "fire.sdk_vendor_sha256": "deadbeef1234",
                "fire.default_model": "claude-sonnet-4-6",
                "fire.auto_route": false,
                "fire.budget_tokens": 1000,
                "fire.budget_requests": 1,
                "fire.budget_output_weight": 10.0,
                "fire.repo": "/srv/repo",
                "fire.adopt_tools": false,
                "fire.inbox_ack_forms": ["fact:landed", "claim:released"]
            })
            .to_string(),
        )
        .unwrap();

        let cfg = FireConfig::load(&global);
        assert_eq!(cfg.login_home, "/var/lib/fire-login");
        assert_eq!(cfg.sdk_vendor_dir, "/opt/fire-sdk");
        assert_eq!(cfg.sdk_vendor_sha256, "deadbeef1234");
        assert_eq!(cfg.default_model, "claude-sonnet-4-6");
        assert!(!cfg.auto_route);
        assert_eq!(cfg.budget_tokens, 1000);
        assert_eq!(cfg.budget_requests, 1);
        assert!((cfg.budget_output_weight - 10.0).abs() < 1e-9);
        assert_eq!(cfg.repo, "/srv/repo");
        assert!(!cfg.adopt_tools);
        assert!(cfg.form_ackable("fact:landed") && !cfg.form_ackable("fact:task-closed"));
        assert!(cfg.step_ready().is_ok());
        assert_eq!(cfg.weighted_tokens(100, 100), 1100);

        let ctx = Duty14Context {
            state_root: state.clone(),
            repo_root: root.clone(),
            env: BTreeMap::new(),
            stdin: String::new(),
            now_override: Some(1_700_000_000),
            global: global.clone(),
            caller: None,
            cwd: None,
        };
        let pin = dispatch(&["sdk-pin"], &ctx);
        assert_eq!(pin.exit_code, 0);
        assert_eq!(pin.data.as_ref().unwrap()["sdk_pin"], json!("deadbeef1234"));
        assert_eq!(pin.data.as_ref().unwrap()["sdk_vendor_dir"], json!("/opt/fire-sdk"));
        // The arm a request asks with nothing else named is the configured default, not a second guess.
        assert_eq!(pin.data.as_ref().unwrap()["model_arm"], json!("claude-sonnet-4-6"));
        assert_eq!(cfg.model_arm(None), "claude-sonnet-4-6");
        // A caller that names an arm asks that one; the default only stands in when nothing is named.
        assert_eq!(cfg.model_arm(Some("qwen4-35b-a3b")), "qwen4-35b-a3b");
        assert_eq!(cfg.model_arm(Some("  ")), "claude-sonnet-4-6");
        assert_eq!(FireConfig::default().model_arm(None), "claude-haiku-5-5");

        let started = dispatch(&["start", "t-cfg", "--goal", "test", "--allow", "*"], &ctx);
        assert_eq!(started.exit_code, 0);

        // fire.adopt_tools=false refuses adopt_tool even under wildcard allow.
        let adopt_refused = dispatch(&["scope", "--id", "t-cfg", "--tool", "adopt_tool"], &ctx);
        assert_eq!(adopt_refused.exit_code, EXIT_SCOPE_REFUSED);

        // fire.budget_tokens + fire.budget_output_weight=10 refuses 100 in + 100 out (1100 > 1000).
        let over_tok = dispatch(&["step", "t-cfg", "--tool", "shell", "--tokens", "100", "--output-tokens", "100"], &ctx);
        assert_eq!(over_tok.exit_code, EXIT_SCOPE_REFUSED);

        // First step within budget succeeds; second exceeds fire.budget_requests=1.
        let ok_step = dispatch(&["step", "t-cfg", "--tool", "shell", "--tokens", "50", "--output-tokens", "10"], &ctx);
        assert_eq!(ok_step.exit_code, 0);
        let over_req = dispatch(&["step", "t-cfg", "--tool", "shell"], &ctx);
        assert_eq!(over_req.exit_code, EXIT_SCOPE_REFUSED);

        // route reports resolved model/auto_route/repo/login_home.
        let routed = dispatch(&["route", "t-cfg"], &ctx);
        assert_eq!(routed.exit_code, 0);
        let rc = &routed.data.as_ref().unwrap()["config"];
        assert_eq!(rc["default_model"], json!("claude-sonnet-4-6"));
        assert_eq!(rc["auto_route"], json!(false));
        assert_eq!(rc["repo"], json!("/srv/repo"));
        assert_eq!(rc["login_home"], json!("/var/lib/fire-login"));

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
