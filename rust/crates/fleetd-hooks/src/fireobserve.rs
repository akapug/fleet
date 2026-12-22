//! Observed relevance scoring at the fire producer, never a second classifier or a tuner.
//!
//! OFF by default (`relevance.observe_fires = false`). Only final delivered contextual notes
//! (JIT + reflex) are offered after the hook answer leaves, on the slow after-work lane
//! (`fleetd.hook_after_slow_workers`), keeping at least one slow worker free for other slow work.
//! Scores append to `<global>/.state/relevance-ledger.jsonl`, rotating to `.1` past
//! `relevance.observation_max_bytes` under a sibling flock (`relevance-ledger.jsonl.lock`).
//! Failed, unavailable, partial, or saturated observations never affect delivery or fabricate
//! probabilities: missing probabilities remain UNKNOWN in the fire census.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fleetd_infra::fs::{open_no_follow, LockGuard};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};

use crate::afterpool::AfterPoolConfig;
use crate::inject::{
    label_form, rerank, round4, InjectConfig, DEFAULT_CANDIDATES_CAP, DEFAULT_MAX_CANDIDATES,
    DEFAULT_RELEVANCE_THRESHOLD,
};

pub const OBSERVE_FIRES_KEY: &str = "relevance.observe_fires";
pub const SCORER_URL_KEY: &str = "relevance.scorer_url";
pub const OBSERVATION_MAX_BYTES_KEY: &str = "relevance.observation_max_bytes";
pub const THRESHOLD_KEY: &str = "relevance.threshold";
pub const CANDIDATES_KEY: &str = "relevance.candidates";

pub const DEFAULT_OBSERVATION_MAX_BYTES: u64 = 6_291_456;
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

const LOCK_WAIT: Duration = Duration::from_secs(5);
const LOCK_STEP: Duration = Duration::from_millis(5);
const LEDGER_WRITER: &str = "fleetd";

/// One delivered contextual note offered to the relevance scorer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScoreCandidate {
    pub id: String,
    pub note: String,
}

/// Answer returned by a relevance scorer callable.
#[derive(Clone, Debug, PartialEq)]
pub struct ScoreResponse {
    pub scores: BTreeMap<String, f64>,
    pub model: String,
    pub threshold: Option<f64>,
}

/// Pluggable scorer seam: `(label_form_turn, offered_rows) -> ScoreResponse`.
pub type ScorerFn =
    Arc<dyn Fn(&str, &[ScoreCandidate]) -> Result<ScoreResponse, String> + Send + Sync>;

fn valid_probability(v: f64) -> bool {
    v.is_finite() && (0.0..=1.0).contains(&v)
}

fn json_probability(v: &Value) -> Option<f64> {
    if v.is_boolean() {
        return None;
    }
    let f = v.as_f64().or_else(|| v.as_i64().map(|n| n as f64))?;
    valid_probability(f).then_some(f)
}

/// Normalize a delivered store or reflex line into the form the relevance classifier reads.
pub fn note(line: &str) -> String {
    let mut s = line.trim().to_string();
    // Strip trailing `…?(fleet|fab) store get ...)` pointer, replacing with `…`.
    if s.ends_with(')') {
        if let Some(open) = s.rfind('(') {
            let inner = &s[open + 1..s.len() - 1];
            if inner.starts_with("fleet store get ") || inner.starts_with("fab store get ") {
                let head = s[..open].trim_end();
                let head = head.strip_suffix('…').unwrap_or(head);
                s = format!("{head}…");
            }
        }
    }
    if let Some(rest) = s.strip_prefix("REFLEX: ") {
        return format!("reflex: {rest}");
    }
    for prefix in ["PREMISE ", "MOVE ", "TERM ", "REF ", "TOOL ", "CAP "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return rest.to_string();
        }
    }
    if let Some(after_prior) = s.strip_prefix("PRIOR ") {
        if let Some((num, rest)) = after_prior.split_once(' ') {
            if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
                return rest.to_string();
            }
        }
    }
    if let Some(after_gate) = s.strip_prefix("GATE of ") {
        if let Some((name, rest)) = after_gate.split_once(": ") {
            if !name.is_empty() && !name.bytes().any(|b| b.is_ascii_whitespace()) {
                return rest.to_string();
            }
        }
    }
    s
}

/// Build an HTTP scorer against `POST <base_url>/score` using the shared plain-HTTP JSON door.
/// Returns `None` when `base_url` is empty or does not use an `http://` endpoint.
pub fn http_scorer(base_url: &str, timeout: Duration) -> Option<ScorerFn> {
    let base = base_url.trim().trim_end_matches('/').to_string();
    if base.is_empty() || !base.starts_with("http://") {
        return None;
    }
    let endpoint = format!("{base}/score");
    Some(Arc::new(move |text: &str, rows: &[ScoreCandidate]| {
        let wire_rows: Vec<Value> = rows
            .iter()
            .map(|r| json!({"id": r.id, "text": r.note}))
            .collect();
        let body = json!({"turn": text, "rows": wire_rows}).to_string();
        let headers = [("User-Agent".to_string(), "fleet-relevance/1".to_string())];
        let raw = fleetd_infra::http::post(&endpoint, &body, &headers, timeout)
            .map_err(|e| format!("http error: {e}"))?;
        let payload: Value =
            serde_json::from_slice(&raw).map_err(|e| format!("invalid scorer json: {e}"))?;
        let obj = payload
            .as_object()
            .ok_or_else(|| "invalid scorer shape".to_string())?;
        let threshold = match obj.get("threshold") {
            None | Some(Value::Null) => None,
            Some(v) => Some(json_probability(v).ok_or_else(|| "invalid scorer shape".to_string())?),
        };
        let p_map = obj
            .get("p")
            .and_then(Value::as_object)
            .ok_or_else(|| "invalid scorer shape".to_string())?;
        let mut scores = BTreeMap::new();
        for row in rows {
            if let Some(val) = p_map.get(&row.id).and_then(json_probability) {
                scores.insert(row.id.clone(), val);
            }
        }
        if scores.is_empty() {
            return Err("the scorer service answered no row".to_string());
        }
        let model = obj
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("?")
            .to_string();
        Ok(ScoreResponse {
            scores,
            model,
            threshold,
        })
    }))
}

/// Strict opt-in check: a malformed or absent setting never enables scorer traffic.
pub fn observe_enabled(settings: &BTreeMap<String, Value>) -> bool {
    settings.get(OBSERVE_FIRES_KEY) == Some(&Value::Bool(true))
}

fn rotate_if_full(path: &Path, need: u64, max_bytes: u64) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.len().saturating_add(need) <= max_bytes => return true,
        Err(e) if e.kind() == ErrorKind::NotFound => return true,
        Ok(_) => {}
        Err(_) => return false,
    }
    let lock_path = PathBuf::from(format!("{}.lock", path.display()));
    let Ok(_held) = LockGuard::exclusive_until(&lock_path, Instant::now() + LOCK_WAIT, LOCK_STEP)
    else {
        return false;
    };
    let Ok(meta) = fs::symlink_metadata(path) else {
        return true;
    };
    if meta.is_file() && meta.len().saturating_add(need) > max_bytes {
        let rotated = PathBuf::from(format!("{}.1", path.display()));
        let _ = fs::rename(path, rotated);
    }
    true
}

/// Append one compact JSONL observation row to `path`, rotating to `.1` past `max_bytes`.
pub fn append_observation(path: &Path, row: &Value, max_bytes: u64) -> bool {
    if max_bytes == 0 {
        return false;
    }
    let mut data = match serde_json::to_vec(row) {
        Ok(v) => v,
        Err(_) => return false,
    };
    data.push(b'\n');
    let need = data.len() as u64;
    if need > max_bytes {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    if !parent.exists() {
        let mut builder = DirBuilder::new();
        builder.recursive(true).mode(0o700);
        if builder.create(parent).is_err() {
            return false;
        }
    }
    if !rotate_if_full(path, need, max_bytes) {
        return false;
    }
    let mut create_opts = OpenOptions::new();
    create_opts
        .write(true)
        .append(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(0o4000); // O_NONBLOCK on Linux
    let (mut file, created) = match open_no_follow(path, &mut create_opts, true) {
        Ok(f) => (f, true),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            let mut open_opts = OpenOptions::new();
            open_opts.write(true).append(true).custom_flags(0o4000);
            match open_no_follow(path, &mut open_opts, true) {
                Ok(f) => (f, false),
                Err(_) => return false,
            }
        }
        Err(_) => return false,
    };
    let Ok(info) = file.metadata() else {
        return false;
    };
    if !info.is_file() || info.nlink() != 1 || (info.mode() & 0o022) != 0 {
        return false;
    }
    if info.len().saturating_add(need) > max_bytes.saturating_mul(2) {
        return false;
    }
    let written = match file.write(&data) {
        Ok(n) => n,
        Err(_) => return false,
    };
    if written != data.len() {
        return false;
    }
    if file.sync_all().is_err() {
        return false;
    }
    if created {
        // fail-open-allow: best-effort parent directory fsync after the score line itself is already fsynced
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    let rotated = PathBuf::from(format!("{}.1", path.display()));
    for candidate in [path, rotated.as_path()] {
        if let Ok(retained) = fs::symlink_metadata(candidate) {
            if (retained.dev(), retained.ino()) == (info.dev(), info.ino()) {
                return true;
            }
        }
    }
    false
}

#[derive(Default)]
struct ObserverCounts {
    active: usize,
    running: usize,
    peak: usize,
    queued_peak: usize,
    admitted: u64,
    saturated: u64,
    storage_unavailable: u64,
    persisted: u64,
    write_failed: u64,
    failed: u64,
    partial: u64,
}

/// Bounded asynchronous fire observer owned by [`crate::duty::HooksDuty`].
pub struct FireObserver {
    ledger_path: PathBuf,
    scorer: Option<ScorerFn>,
    max_bytes: u64,
    threshold: f64,
    cap: usize,
    inject_config: InjectConfig,
    capacity: usize,
    counts: Mutex<ObserverCounts>,
}

impl FireObserver {
    pub fn from_settings(
        global_dir: &Path,
        settings: &BTreeMap<String, Value>,
        inject_config: InjectConfig,
    ) -> Self {
        let url = settings
            .get(SCORER_URL_KEY)
            .and_then(Value::as_str)
            .unwrap_or("");
        let scorer = http_scorer(url, HTTP_TIMEOUT);
        Self::with_scorer(global_dir, settings, inject_config, scorer)
    }

    pub fn with_scorer(
        global_dir: &Path,
        settings: &BTreeMap<String, Value>,
        inject_config: InjectConfig,
        scorer: Option<ScorerFn>,
    ) -> Self {
        let max_bytes = match settings.get(OBSERVATION_MAX_BYTES_KEY) {
            None => DEFAULT_OBSERVATION_MAX_BYTES,
            Some(v) if v.is_boolean() => 0,
            Some(v) => v
                .as_u64()
                .filter(|&n| n > 0)
                .unwrap_or(0),
        };
        let threshold = settings
            .get(THRESHOLD_KEY)
            .and_then(json_probability)
            .unwrap_or(DEFAULT_RELEVANCE_THRESHOLD);
        let cap = settings
            .get(CANDIDATES_KEY)
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_CANDIDATES_CAP);
        let slow_workers = AfterPoolConfig::from_settings(settings).slow_workers;
        Self {
            ledger_path: global_dir.join(".state").join("relevance-ledger.jsonl"),
            scorer,
            max_bytes,
            threshold,
            cap,
            inject_config,
            capacity: slow_workers.saturating_sub(1),
            counts: Mutex::new(ObserverCounts::default()),
        }
    }

    /// One metadata read, never a ledger scan; fail closed before scorer traffic.
    pub fn storage_available(&self) -> bool {
        if self.max_bytes == 0 {
            return false;
        }
        match fs::symlink_metadata(&self.ledger_path) {
            Ok(meta) => meta.is_file(),
            Err(e) if e.kind() == ErrorKind::NotFound => true,
            Err(_) => false,
        }
    }

    pub fn stats(&self) -> Value {
        let c = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "active": c.active,
            "running": c.running,
            "peak": c.peak,
            "queued_peak": c.queued_peak,
            "queued": c.active.saturating_sub(c.running),
            "capacity": self.capacity,
            "admitted": c.admitted,
            "saturated": c.saturated,
            "storage_unavailable": c.storage_unavailable,
            "persisted": c.persisted,
            "write_failed": c.write_failed,
            "failed": c.failed,
            "partial": c.partial,
        })
    }

    /// Stamp provenance before the inject-ledger append and reserve one slow-lane ticket.
    pub fn prepare(
        self: &Arc<Self>,
        enabled: bool,
        attempt: &str,
        prompt: &str,
        candidates: Vec<ScoreCandidate>,
    ) -> (Value, Option<Ticket>) {
        if !enabled {
            return (json!({"turn": attempt, "state": "off"}), None);
        }
        if self.scorer.is_none() {
            return (json!({"turn": attempt, "state": "unconfigured"}), None);
        }
        if !self.storage_available() {
            self.counts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .storage_unavailable += 1;
            return (json!({"turn": attempt, "state": "storage_unavailable"}), None);
        }
        {
            let mut c = self.counts.lock().unwrap_or_else(|e| e.into_inner());
            if c.active >= self.capacity {
                c.saturated += 1;
                return (json!({"turn": attempt, "state": "saturated"}), None);
            }
            c.active += 1;
            c.admitted += 1;
            c.peak = c.peak.max(c.active);
            let queued = c.active.saturating_sub(c.running);
            c.queued_peak = c.queued_peak.max(queued);
        }
        let total = candidates.len();
        let max_cands = self.inject_config.max_candidates.min(DEFAULT_MAX_CANDIDATES);
        let bounded: Vec<ScoreCandidate> = candidates.into_iter().take(max_cands).collect();
        let formed = label_form(prompt, &self.inject_config);
        let ticket = Ticket {
            owner: Arc::clone(self),
            attempt: attempt.to_string(),
            text: formed,
            candidates: bounded,
            total,
            started: false,
            done: false,
        };
        (json!({"turn": attempt, "state": "requested"}), Some(ticket))
    }
}

/// Reserved slow-lane observation ticket. Dropping it before `run` releases its slot cleanly.
pub struct Ticket {
    owner: Arc<FireObserver>,
    attempt: String,
    text: String,
    candidates: Vec<ScoreCandidate>,
    total: usize,
    started: bool,
    done: bool,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        let mut c = self.owner.counts.lock().unwrap_or_else(|e| e.into_inner());
        if self.started {
            c.running = c.running.saturating_sub(1);
        }
        c.active = c.active.saturating_sub(1);
    }
}

impl Ticket {
    /// Execute the observation on the slow lane and append its result row to the relevance ledger.
    pub fn run(mut self, enabled_now: impl FnOnce() -> bool) {
        {
            let mut c = self.owner.counts.lock().unwrap_or_else(|e| e.into_inner());
            if self.done || self.started {
                return;
            }
            self.started = true;
            c.running += 1;
        }
        let offered: BTreeSet<&str> = self.candidates.iter().map(|r| r.id.as_str()).collect();
        let mut event: Map<String, Value> = if !enabled_now() {
            let mut m = Map::new();
            m.insert("ev".into(), json!("fire-observation"));
            m.insert("writer".into(), json!(LEDGER_WRITER));
            m.insert("turn".into(), json!(self.attempt));
            m.insert("state".into(), json!("disabled"));
            m
        } else if !self.owner.storage_available() {
            self.owner
                .counts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .storage_unavailable += 1;
            let mut m = Map::new();
            m.insert("ev".into(), json!("fire-observation"));
            m.insert("writer".into(), json!(LEDGER_WRITER));
            m.insert("turn".into(), json!(self.attempt));
            m.insert("state".into(), json!("storage_unavailable"));
            m
        } else if let Some(scorer) = self.owner.scorer.as_ref() {
            match scorer(&self.text, &self.candidates) {
                Ok(resp) => {
                    let threshold_ok = resp.threshold.is_none_or(valid_probability);
                    if !threshold_ok {
                        self.owner
                            .counts
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .failed += 1;
                        failed_event(&self.attempt, "ValueError")
                    } else {
                        let mut rounded = BTreeMap::new();
                        for (k, v) in resp.scores {
                            if offered.contains(k.as_str()) && valid_probability(v) {
                                rounded.insert(k, round4(v));
                            }
                        }
                        let thr = resp.threshold.unwrap_or(self.owner.threshold);
                        let ids: Vec<String> =
                            self.candidates.iter().map(|r| r.id.clone()).collect();
                        let keep = rerank(&ids, &rounded, thr, self.owner.cap);
                        if rounded.len() < self.total {
                            self.owner
                                .counts
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .partial += 1;
                        }
                        let mut m = Map::new();
                        m.insert("ev".into(), json!("score"));
                        m.insert("writer".into(), json!(LEDGER_WRITER));
                        m.insert("turn".into(), json!(self.attempt));
                        m.insert("scores".into(), json!(rounded));
                        m.insert("threshold".into(), json!(thr));
                        m.insert("keep".into(), json!(keep));
                        m.insert("model".into(), json!(resp.model));
                        m.insert("offered".into(), json!(offered.len()));
                        m.insert("fires".into(), json!(self.total));
                        m
                    }
                }
                Err(_) => {
                    self.owner
                        .counts
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .failed += 1;
                    failed_event(&self.attempt, "ScorerError")
                }
            }
        } else {
            let mut m = Map::new();
            m.insert("ev".into(), json!("fire-observation"));
            m.insert("writer".into(), json!(LEDGER_WRITER));
            m.insert("turn".into(), json!(self.attempt));
            m.insert("state".into(), json!("unconfigured"));
            m
        };

        let ts = UtcTimestamp::now()
            .map(UtcTimestamp::format_utc_seconds)
            .unwrap_or_default();
        event.insert("ts".into(), json!(ts));
        let persisted =
            append_observation(&self.owner.ledger_path, &Value::Object(event), self.owner.max_bytes);
        {
            let mut c = self.owner.counts.lock().unwrap_or_else(|e| e.into_inner());
            if persisted {
                c.persisted += 1;
            } else {
                c.write_failed += 1;
            }
        }
        // Explicitly release active/running via Drop right here.
        drop(self);
    }
}

fn failed_event(attempt: &str, err: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("ev".into(), json!("fire-observation"));
    m.insert("writer".into(), json!(LEDGER_WRITER));
    m.insert("turn".into(), json!(attempt));
    m.insert("state".into(), json!("failed"));
    m.insert("error".into(), json!(err));
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_normalizes_reflex_kind_prefixes_and_store_pointers() {
        assert_eq!(note("REFLEX: Check locks first."), "reflex: Check locks first.");
        assert_eq!(
            note("PRIOR 0.90 Keep tests fast (fleet store get prior:fast)"),
            "Keep tests fast…"
        );
        assert_eq!(
            note("PREMISE Always verify… (fab store get premise:verify)"),
            "Always verify…"
        );
        assert_eq!(
            note("PREMISE Always verify … (fab store get premise:verify)"),
            "Always verify …"
        );
        assert_eq!(note("GATE of land: Run tests."), "Run tests.");
    }
}
