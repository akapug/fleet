//! Tracks per-session taught hook-text kinds in an in-memory LRU cache bounded to
//! 512 sessions, backed on disk at `<hooktext.taught_dir>/<pk_slug(session)>.json`
//! (`{"v": 1, "session": ..., "kinds": [...]}`) so a resident restart does not re-teach an open
//! context while a SessionStart/PreCompact boundary (`forget`) clears both disk and memory.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use serde_json::{json, Value};

use crate::effects::ValidatedEffect;

/// Label used in over-budget receipts when the passive-ending posture line exceeds its 200-char budget.
pub const POSTURE_LINE_LABEL: &str = "posture line budget";
/// Prefix stripped from a Stop hold line before measuring against the 300-char Stop line budget.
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

/// Sessions whose taught hook texts this resident keeps in memory (512).
pub fn sessions_kept(_settings: &BTreeMap<String, Value>) -> usize {
    DEFAULT_SESSIONS_KEPT
}

/// Characters one line of a Stop block's short form may take before emitting an over-budget receipt (300).
pub fn stop_line_chars(_settings: &BTreeMap<String, Value>) -> usize {
    DEFAULT_STOP_LINE_CHARS
}

/// Characters the passive-ending posture line may take before emitting an over-budget receipt (200).
pub fn posture_line_chars(_settings: &BTreeMap<String, Value>) -> usize {
    DEFAULT_POSTURE_LINE_CHARS
}

/// Resolve the taught-kind directory under `global_dir`.
pub fn taught_dir(
    global_dir: &Path,
    _settings: &BTreeMap<String, Value>,
    _daemon_home: Option<&str>,
) -> PathBuf {
    global_dir.join(".state").join("hooktaught")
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
/// populating the in-memory LRU cache bounded to 512 sessions.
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

/// File beside `hook-events.jsonl` under the hooks' state root that remembers which `hooktext.over-budget` receipts were written today: `{"v": 1, "day": <UTC day number>, "said": ["<kind>:<detail>",...]}`.
pub fn over_budget_said_path(state_root: &Path) -> PathBuf {
    state_root.join(".state").join("hooktext-over-budget.json")
}

const SAID_VERSION: i64 = 1;

/// The UTC day `now_epoch` falls in, as days since the epoch (floor): the key of the once-a-day receipt.
fn utc_day(now_epoch: f64) -> i64 {
    (now_epoch.floor() as i64).div_euclid(86_400)
}

/// The keys the once-a-day file holds for `today`; empty when it is missing, of another day, or does not read (nothing is
/// remembered then, so the receipt is written: fail visible).
fn said_on(state_root: &Path, today: i64) -> BTreeSet<String> {
    let Ok(bytes) = read_regular(&over_budget_said_path(state_root)) else {
        return BTreeSet::new();
    };
    let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(&bytes) else {
        return BTreeSet::new();
    };
    if doc.get("v").and_then(Value::as_i64) != Some(SAID_VERSION)
        || doc.get("day").and_then(Value::as_i64) != Some(today)
    {
        return BTreeSet::new();
    }
    doc.get("said")
        .and_then(Value::as_array)
        .map(|keys| {
            keys.iter()
                .filter_map(Value::as_str)
                .filter(|k| !k.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Has the `hooktext.over-budget` receipt of `(kind, detail)` been written already on the UTC day of `now_epoch`? Keyed by
/// kind and detail and by nothing else: one text is one complaint, whatever seat or session said it, and another excess
/// (`10 chars past ...`, another kind) is written the first day it appears.
pub fn over_budget_said_today(state_root: &Path, kind: &str, detail: &str, now_epoch: f64) -> bool {
    said_on(state_root, utc_day(now_epoch)).contains(&format!("{kind}:{detail}"))
}

/// Remember that the `hooktext.over-budget` receipt of `(kind, detail)` was written on the UTC day of `now_epoch`. A file
/// of another day is replaced whole, so the file never holds more than one day's keys. A write that fails remembers
/// nothing, and the next prompt writes the receipt again (fail visible). The caller holds the ledger's lock.
pub fn mark_over_budget_said(state_root: &Path, kind: &str, detail: &str, now_epoch: f64) {
    if kind.is_empty() || detail.is_empty() {
        return;
    }
    let today = utc_day(now_epoch);
    let mut keys = said_on(state_root, today);
    keys.insert(format!("{kind}:{detail}"));
    let path = over_budget_said_path(state_root);
    let Some(dir) = path.parent() else {
        return;
    };
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    let body = format!("{}\n", json!({"v": SAID_VERSION, "day": today, "said": keys}));
    let _ = replace_atomic(&path, body.as_bytes(), ReplaceOptions { mode: 0o600 });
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
        let settings = BTreeMap::new();
        let dir = taught_dir(&root, &settings, None);

        // Verify LRU eviction directly at cap=2 and disk reload after eviction.
        let mut local = TaughtCache::default();
        local.touch_insert((dir.clone(), "s1".into()), BTreeSet::from(["inbox".into()]), 2);
        local.touch_insert((dir.clone(), "s2".into()), BTreeSet::from(["inbox".into()]), 2);
        local.touch_insert((dir.clone(), "s3".into()), BTreeSet::from(["beacon".into()]), 2);
        assert_eq!(local.entries.len(), 2);
        assert!(!local.entries.contains_key(&(dir.clone(), "s1".into())), "oldest session evicted past cap=2");
        assert!(local.entries.contains_key(&(dir.clone(), "s2".into())));
        assert!(local.entries.contains_key(&(dir.clone(), "s3".into())));

        // Full teach/reload path persists to disk and reloads after in-memory removal.
        teach(&root, &settings, None, "s1", "inbox");
        {
            let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&(dir.clone(), "s1".into()));
        }
        assert!(!is_cached(&root, &settings, None, "s1"));
        assert!(is_taught(&root, &settings, None, "s1", "inbox"));
        assert!(!is_taught(&root, &settings, None, "s1", "beacon"));
        assert_eq!(cached_count_for(&root, &settings, None), 1);

        let _ = fs::remove_dir_all(&root);
    }

    const T0: f64 = 1_798_588_800.0;
    const AWAY: &str = "61 chars past posture line budget";

    #[test]
    fn over_budget_receipt_of_one_kind_and_detail_is_written_once_a_utc_day() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "fleetd-hooktext-once-a-day-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        let path = over_budget_said_path(&root);
        assert!(path.ends_with(".state/hooktext-over-budget.json"), "{}", path.display());
        assert!(!path.exists(), "nothing is written by a look: {}", path.display());

        // Never written: due. The same day, from any seat or session: written. Another excess, another kind: due.
        assert!(!over_budget_said_today(&root, "away", AWAY, T0), "never written");
        mark_over_budget_said(&root, "away", AWAY, T0);
        assert!(over_budget_said_today(&root, "away", AWAY, T0), "written at T0");
        assert!(over_budget_said_today(&root, "away", AWAY, T0 + 3_600.0), "the same day an hour later");
        assert!(over_budget_said_today(&root, "away", AWAY, T0 + 86_399.0), "the last second of the day");
        assert!(!over_budget_said_today(&root, "away", "10 chars past posture line budget", T0), "another excess is its own complaint");
        assert!(!over_budget_said_today(&root, "inbox", AWAY, T0), "another kind is its own complaint");

        // The next day: due again, and the file keeps one day's keys only.
        assert!(!over_budget_said_today(&root, "away", AWAY, T0 + 86_400.0), "the next day");
        mark_over_budget_said(&root, "away", "10 chars past posture line budget", T0 + 3_600.0);
        let read = |key: &str| serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap()[key].clone();
        assert_eq!(read("said").as_array().map(Vec::len), Some(2), "two excesses said today: {}", read("said"));
        mark_over_budget_said(&root, "away", AWAY, T0 + 86_400.0);
        assert_eq!(read("day").as_i64(), Some(20_818), "the new day");
        assert_eq!(read("said"), json!(["away:61 chars past posture line budget"]), "yesterday's keys are gone");

        // A file that does not read remembers nothing: the receipt is written (fail visible).
        fs::write(&path, b"{not json").unwrap();
        assert!(!over_budget_said_today(&root, "away", AWAY, T0 + 86_400.0), "an unreadable file says not written");
        mark_over_budget_said(&root, "away", AWAY, T0 + 86_400.0);
        assert!(over_budget_said_today(&root, "away", AWAY, T0 + 86_400.0), "and is replaced by one that reads");
        // An empty kind or detail is no key: nothing is written.
        let before = fs::read(&path).unwrap();
        mark_over_budget_said(&root, "", AWAY, T0 + 86_400.0);
        mark_over_budget_said(&root, "away", "", T0 + 86_400.0);
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(!over_budget_said_today(&root, "", "", T0 + 86_400.0));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn over_measures_exactly_the_budget_as_within_and_one_char_more_as_past() {
        let settings = BTreeMap::new();
        assert_eq!(posture_line_chars(&settings), 200);
        assert_eq!(stop_line_chars(&settings), 300);
        assert_eq!(over(&"a".repeat(200), posture_line_chars(&settings)), 0, "exactly 200 is within");
        assert_eq!(over(&"a".repeat(201), posture_line_chars(&settings)), 1, "201 is one past");
        assert_eq!(over(&"a".repeat(300), stop_line_chars(&settings)), 0, "a Stop line of exactly 300 is within");
        assert_eq!(over(&"a".repeat(301), stop_line_chars(&settings)), 1, "301 is one past");
        assert_eq!(over("short\nand the longest line is still short\n", 200), 0, "the longest line is measured");
        let accents = format!("short\n{}", "\u{00e9}".repeat(201));
        assert_eq!(over(&accents, 200), 1, "characters, not bytes: 201 chars are 603 bytes");
        assert_eq!(over("", 200), 0);
        // The receipt name carries (kind, detail) and parses back; a 0 excess builds none.
        let past = over(&"b".repeat(261), posture_line_chars(&settings));
        assert_eq!(past, 61);
        let effect = over_budget_effect("away", past, POSTURE_LINE_LABEL).expect("a receipt past the budget");
        let named = effect.args.get("name").and_then(Value::as_str).unwrap();
        assert_eq!(named, over_budget_event_name("away", past, POSTURE_LINE_LABEL));
        assert_eq!(named, "hooktext.over-budget:away:61 chars past posture line budget");
        assert_eq!(parse_over_budget_event(named), Some(("away", "61 chars past posture line budget")));
        assert!(over_budget_effect("away", 0, POSTURE_LINE_LABEL).is_none(), "within budget builds no receipt");
        assert!(over_budget_effect("", 1, POSTURE_LINE_LABEL).is_none());
        assert_eq!(parse_over_budget_event("ping"), None);
        assert_eq!(parse_over_budget_event("hooktext.over-budget:away:"), None);
    }
}
