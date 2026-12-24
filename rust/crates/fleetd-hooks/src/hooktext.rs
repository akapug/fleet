//! Tracks per-session taught hook-text kinds in an in-memory LRU cache bounded by
//! `hooktext.sessions_kept`, backed on disk at `<hooktext.taught_dir>/<pk_slug(session)>.json`
//! (`{"v": 1, "session": ..., "kinds": [...]}`) so a resident restart does not re-teach an open
//! context while a SessionStart/PreCompact boundary (`forget`) clears both disk and memory.
//!
//! Also enforces the non-truncating line-length budget receipts `hooktext.stop_line_chars` and
//! `hooktext.posture_line_chars`: a line past its budget is always delivered whole, and emits a
//! `hooktext.over-budget` receipt (`record_event` -> `.state/hook-events.jsonl`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use serde_json::{json, Value};

use crate::effects::ValidatedEffect;

/// Sessions whose taught hook texts this resident keeps in memory (default 512, `1..=100_000`).
pub const SESSIONS_KEY: &str = "hooktext.sessions_kept";
/// Characters one line of a Stop block's short form may take before emitting an over-budget receipt (default 300, `40..=10_000`).
pub const STOP_LINE_KEY: &str = "hooktext.stop_line_chars";
/// Characters the passive-ending posture line may take before emitting an over-budget receipt (default 200, `40..=10_000`).
pub const POSTURE_LINE_KEY: &str = "hooktext.posture_line_chars";
/// Directory holding `<pk_slug(session)>.json` taught-kind files (default `"{global}/.state/hooktaught"`).
pub const TAUGHT_DIR_KEY: &str = "hooktext.taught_dir";
/// Default value of `hooktext.taught_dir`.
pub const TAUGHT_DEFAULT: &str = "{global}/.state/hooktaught";
/// Prefix stripped from a Stop hold line before measuring against `hooktext.stop_line_chars`.
pub const TAG: &str = "[fleet stop-guard] ";
/// Receipt event name written to `.state/hook-events.jsonl` when a line exceeds its char budget.
pub const OVER_BUDGET_EVENT: &str = "hooktext.over-budget";

const DEFAULT_SESSIONS_KEPT: usize = 512;
const DEFAULT_STOP_LINE_CHARS: usize = 300;
const DEFAULT_POSTURE_LINE_CHARS: usize = 200;
const TAUGHT_VERSION: i64 = 1;
const TAUGHT_TTL: Duration = Duration::from_secs(7 * 86_400);

type CacheKey = (PathBuf, String);

#[derive(Default)]
struct TaughtCache {
    order: VecDeque<CacheKey>,
    entries: HashMap<CacheKey, BTreeSet<String>>,
    forgotten_order: VecDeque<CacheKey>,
    forgotten: HashSet<CacheKey>,
}

impl TaughtCache {
    fn touch_insert(&mut self, key: CacheKey, kinds: BTreeSet<String>, cap: usize) {
        let cap = cap.max(1);
        self.forgotten.remove(&key);
        if let Some(pos) = self.forgotten_order.iter().position(|k| k == &key) {
            self.forgotten_order.remove(pos);
        }
        if let Some(pos) = self.order.iter().position(|k| k == &key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, kinds);
        while self.entries.len() > cap {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn remove(&mut self, key: &CacheKey) {
        self.entries.remove(key);
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
    }

    fn mark_forgotten(&mut self, key: CacheKey, cap: usize) {
        let cap = cap.max(1);
        self.remove(&key);
        if self.forgotten.insert(key.clone()) {
            self.forgotten_order.push_back(key);
        }
        while self.forgotten.len() > cap {
            if let Some(oldest) = self.forgotten_order.pop_front() {
                self.forgotten.remove(&oldest);
            } else {
                break;
            }
        }
    }
}

fn cache() -> &'static Mutex<TaughtCache> {
    static CACHE: OnceLock<Mutex<TaughtCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(TaughtCache::default()))
}

/// Resolve `hooktext.sessions_kept` (default 512, clamped to `1..=100_000`).
pub fn sessions_kept(settings: &BTreeMap<String, Value>) -> usize {
    settings
        .get(SESSIONS_KEY)
        .and_then(Value::as_i64)
        .map(|n| n.clamp(1, 100_000) as usize)
        .unwrap_or(DEFAULT_SESSIONS_KEPT)
}

/// Resolve `hooktext.stop_line_chars` (default 300, clamped to `40..=10_000`).
pub fn stop_line_chars(settings: &BTreeMap<String, Value>) -> usize {
    settings
        .get(STOP_LINE_KEY)
        .and_then(Value::as_i64)
        .map(|n| n.clamp(40, 10_000) as usize)
        .unwrap_or(DEFAULT_STOP_LINE_CHARS)
}

/// Resolve `hooktext.posture_line_chars` (default 200, clamped to `40..=10_000`).
pub fn posture_line_chars(settings: &BTreeMap<String, Value>) -> usize {
    settings
        .get(POSTURE_LINE_KEY)
        .and_then(Value::as_i64)
        .map(|n| n.clamp(40, 10_000) as usize)
        .unwrap_or(DEFAULT_POSTURE_LINE_CHARS)
}

/// Resolve `hooktext.taught_dir`, expanding `{global}`, `{fleet}` and leading `~/`.
pub fn taught_dir(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    daemon_home: Option<&str>,
) -> PathBuf {
    crate::settle::expand_dir(
        global_dir,
        settings,
        daemon_home,
        TAUGHT_DIR_KEY,
        Some(TAUGHT_DEFAULT),
    )
}

/// File path for one session's taught-kind record under `dir`.
pub fn session_path(dir: &Path, session: &str) -> Option<PathBuf> {
    if session.is_empty() {
        return None;
    }
    Some(dir.join(format!("{}.json", fleetd_infra::text::pk_slug(session, 60))))
}

fn load_from_disk(dir: &Path, session: &str) -> BTreeSet<String> {
    let Some(found) = session_path(dir, session) else {
        return BTreeSet::new();
    };
    let Ok(bytes) = read_regular(&found) else {
        return BTreeSet::new();
    };
    let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(&bytes) else {
        return BTreeSet::new();
    };
    if doc.get("v").and_then(Value::as_i64) != Some(TAUGHT_VERSION)
        || doc.get("session").and_then(Value::as_str) != Some(session)
    {
        return BTreeSet::new();
    }
    let Some(kinds) = doc.get("kinds").and_then(Value::as_array) else {
        return BTreeSet::new();
    };
    if !kinds.iter().all(Value::is_string) {
        return BTreeSet::new();
    }
    kinds
        .iter()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn save_to_disk(dir: &Path, session: &str, kinds: &BTreeSet<String>) {
    let Some(found) = session_path(dir, session) else {
        return;
    };
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let list: Vec<&str> = kinds.iter().map(String::as_str).collect();
    let body = format!(
        "{}\n",
        json!({"v": TAUGHT_VERSION, "session": session, "kinds": list})
    );
    if replace_atomic(&found, body.as_bytes(), ReplaceOptions { mode: 0o600 }).is_err() {
        return;
    }
    let now = SystemTime::now();
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p == found || p.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let stale = fs::symlink_metadata(&p)
            .and_then(|m| m.modified())
            .is_ok_and(|m| now.duration_since(m).unwrap_or(Duration::ZERO) > TAUGHT_TTL);
        if stale {
            let _ = fs::remove_file(&p);
        }
    }
}

/// Has `session` already been taught `kind`? Reads memory first, then `<taught_dir>/<slug>.json`,
/// populating the in-memory LRU cache bounded by `hooktext.sessions_kept`.
pub fn is_taught(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    daemon_home: Option<&str>,
    session: &str,
    kind: &str,
) -> bool {
    if session.is_empty() || kind.is_empty() {
        return false;
    }
    let dir = taught_dir(global_dir, settings, daemon_home);
    let cap = sessions_kept(settings);
    let key = (dir.clone(), session.to_string());
    {
        let guard = cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(held) = guard.entries.get(&key) {
            return held.contains(kind);
        }
        if guard.forgotten.contains(&key) {
            return false;
        }
    }
    let found = load_from_disk(&dir, session);
    let hit = found.contains(kind);
    if !found.is_empty() {
        let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
        if !guard.forgotten.contains(&key) {
            guard.touch_insert(key, found, cap);
        }
    }
    hit
}

/// Record `kind` as taught for `session` in both the bounded in-memory LRU cache and on disk.
pub fn teach(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    daemon_home: Option<&str>,
    session: &str,
    kind: &str,
) {
    if session.is_empty() || kind.is_empty() {
        return;
    }
    let dir = taught_dir(global_dir, settings, daemon_home);
    let cap = sessions_kept(settings);
    let key = (dir.clone(), session.to_string());
    let known = {
        let guard = cache().lock().unwrap_or_else(|e| e.into_inner());
        guard.entries.contains_key(&key)
    };
    let loaded = if known {
        BTreeSet::new()
    } else {
        load_from_disk(&dir, session)
    };
    let held = {
        let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
        let mut kinds = guard.entries.remove(&key).unwrap_or(loaded);
        kinds.insert(kind.to_string());
        let snapshot = kinds.clone();
        guard.touch_insert(key, kinds, cap);
        snapshot
    };
    save_to_disk(&dir, session, &held);
}

/// Forget everything taught to `session` at a context boundary (SessionStart / PreCompact),
/// clearing both in-memory cache and disk file (recording in `forgotten` if disk unlink fails).
pub fn forget(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    daemon_home: Option<&str>,
    session: &str,
) {
    if session.is_empty() {
        return;
    }
    let dir = taught_dir(global_dir, settings, daemon_home);
    let cap = sessions_kept(settings);
    let key = (dir.clone(), session.to_string());
    {
        let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&key);
    }
    let Some(found) = session_path(&dir, session) else {
        return;
    };
    match fs::remove_file(&found) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(_) => {
            let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
            guard.mark_forgotten(key, cap);
        }
    }
}

pub fn over(text: &str, limit: usize) -> usize {
    text.lines()
        .map(|line| line.chars().count().saturating_sub(limit))
        .max()
        .unwrap_or(0)
}

/// Structured `record_event` name carrying `(kind, detail)` for a `hooktext.over-budget` receipt.
pub fn over_budget_event_name(kind: &str, past: usize, key: &str) -> String {
    format!("{OVER_BUDGET_EVENT}:{kind}:{past} chars past {key}")
}

/// Build the `record_event` effect for a line that ran `past` characters over `key`.
pub fn over_budget_effect(kind: &str, past: usize, key: &str) -> Option<ValidatedEffect> {
    if past == 0 || kind.is_empty() || key.is_empty() {
        return None;
    }
    ValidatedEffect::from_value(&json!({
        "op": "record_event",
        "args": { "name": over_budget_event_name(kind, past, key) }
    }))
    .ok()
}

/// Parse a `hooktext.over-budget:<kind>:<detail>` `record_event` name into `(kind, detail)`.
pub fn parse_over_budget_event(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix(OVER_BUDGET_EVENT)?.strip_prefix(':')?;
    let (kind, detail) = rest.split_once(':')?;
    (!kind.is_empty() && !detail.is_empty()).then_some((kind, detail))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn is_cached(
        global_dir: &Path,
        settings: &BTreeMap<String, Value>,
        daemon_home: Option<&str>,
        session: &str,
    ) -> bool {
        if session.is_empty() {
            return false;
        }
        let dir = taught_dir(global_dir, settings, daemon_home);
        let key = (dir, session.to_string());
        let guard = cache().lock().unwrap_or_else(|e| e.into_inner());
        guard.entries.contains_key(&key)
    }

    fn cached_count_for(
        global_dir: &Path,
        settings: &BTreeMap<String, Value>,
        daemon_home: Option<&str>,
    ) -> usize {
        let dir = taught_dir(global_dir, settings, daemon_home);
        let guard = cache().lock().unwrap_or_else(|e| e.into_inner());
        guard.entries.keys().filter(|(d, _)| d == &dir).count()
    }

    #[test]
    fn sessions_kept_bounds_in_memory_lru_and_reloads_evicted_session_from_disk() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "fleetd-hooktext-lru-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        let settings: BTreeMap<String, Value> =
            [("hooktext.sessions_kept".to_string(), json!(2))].into_iter().collect();

        teach(&root, &settings, None, "s1", "inbox");
        teach(&root, &settings, None, "s2", "inbox");
        teach(&root, &settings, None, "s3", "beacon");

        assert_eq!(cached_count_for(&root, &settings, None), 2);
        assert!(!is_cached(&root, &settings, None, "s1"), "oldest session evicted past sessions_kept=2");
        assert!(is_cached(&root, &settings, None, "s2"));
        assert!(is_cached(&root, &settings, None, "s3"));

        // Evicted session still reloads from disk and maintains the 2-entry cap.
        assert!(is_taught(&root, &settings, None, "s1", "inbox"));
        assert!(!is_taught(&root, &settings, None, "s1", "beacon"));
        assert_eq!(cached_count_for(&root, &settings, None), 2);

        let _ = fs::remove_dir_all(&root);
    }
}
