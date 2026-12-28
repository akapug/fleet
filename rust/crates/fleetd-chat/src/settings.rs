
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// How often a wait on a lock file tries again.
pub(crate) const LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(10);
/// The bytes one page of a room's rows holds where the caller names none, and the least it may name.
pub(crate) const ROWS_PAGE_BYTES: usize = 262_144;
pub(crate) const ROWS_PAGE_FLOOR_BYTES: usize = 4096;
/// The rooms one rows read may name.
pub(crate) const ROWS_ROOMS_MAX: usize = 512;
/// The unrung rings the wait plane holds.
pub(crate) const WAIT_RINGS_MAX: usize = 4096;
/// The room files whose restore-marker offset one process keeps; past it every one is dropped and read again.
pub(crate) const WAKE_MARKS_MAX: usize = 4096;
/// The rooms whose ack map one process keeps, about 13 KB each. Keep it above the number of rooms: past it the least
/// recently asked is read again whole.
pub(crate) const ACK_TAILS_MAX: usize = 2048;
/// The rooms whose summary one process keeps. Keep it above the number of rooms.
pub(crate) const ROOM_SUMMARIES_HELD: usize = 8192;

fn catalog_row(key: &str) -> Option<&'static Value> {
    fleetd_infra::settings_read::fleet_row(key)
}

/// State roots whose parsed overrides one process keeps: one in a duty, one per scratch root in a test run. A bound on
/// memory only (past it every kept copy is dropped and read again), never on what a lookup sees.
const HELD_ROOTS_MAX: usize = 256;

/// Duty 9's view of the settings under one state root.
#[derive(Clone, Debug)]
pub struct Settings {
    file: PathBuf,
    /// Optional per-call snapshot of parsed overrides taken by [`Settings::snapshot`] so a single
    /// RPC or hook call reads `settings.json` at most once across dozens of key/row lookups even
    /// inside the 2s racy window.
    pinned: Option<Arc<Map<String, Value>>>,
}

type Held = Mutex<HashMap<PathBuf, (crate::statkey::Stamp, Arc<Map<String, Value>>)>>;
/// Each state root's parsed overrides, cleared whole past HELD_ROOTS_MAX roots.
/// Holds only valid settled files (or proven-absent files); corrupt or unreadable files are never cached.
static HELD: OnceLock<Held> = OnceLock::new();

/// The held settings overrides.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    let Some(held) = HELD.get() else { return Vec::new() };
    vec![fleetd_infra::heap::Reading::new("chat.settings.held", "settings.rs:HELD", "HELD_ROOTS_MAX").bound(HELD_ROOTS_MAX).read(held, |r, held| {
        let bytes: usize = held.iter().map(|(p, (_, map))| fleetd_infra::heap::HeapSize::heap_bytes(p) + fleetd_infra::heap::HeapSize::heap_bytes(&**map)).sum();
        r.entries(held.len()).bytes(bytes as u64)
    })]
}

impl Settings {
    pub fn new(state_root: &Path) -> Self {
        Self { file: state_root.join("settings.json"), pinned: None }
    }

    /// Take a consistent per-call snapshot of the effective overrides: one stat (0 B when settled)
    /// or one read (when unsettled), reused across every key lookup on the returned `Settings`.
    pub fn snapshot(&self) -> Self {
        if self.pinned.is_some() {
            return self.clone();
        }
        Self { file: self.file.clone(), pinned: Some(self.overrides()) }
    }

    /// The settings root's overrides, parsed once per change: kept while the file stands at the settled stamp it was
    /// read at (crate::statkey), so a lookup costs a stat, not a read of every product's keys. A change is read on the
    /// next lookup. An absent file is a reading kept the same way.
    fn overrides(&self) -> Arc<Map<String, Value>> {
        self.try_overrides().unwrap_or_default()
    }

    /// Valid-only settled read of the settings root's overrides: returns `Err` when the file exists
    /// but cannot be read as a JSON object (and never caches errors or symlinks).
    fn try_overrides(&self) -> std::io::Result<Arc<Map<String, Value>>> {
        if let Some(ref pinned) = self.pinned {
            return Ok(Arc::clone(pinned));
        }
        let held = HELD.get_or_init(|| Mutex::new(HashMap::new()));
        let file = self.file.parent().map(fleetd_infra::fs::effective_settings_root)
            .map_or_else(|| self.file.clone(), |d| d.join("settings.json"));
        let stamp = crate::statkey::settled_or_absent(&file);
        if let Some(stamp) = stamp {
            if let Some((at, map)) = held.lock().ok().as_ref().and_then(|h| h.get(&file)) {
                if *at == stamp {
                    return Ok(Arc::clone(map));
                }
            }
        }
        let map = match fleetd_infra::fs::read_regular(&file) {
            Ok(bytes) => Arc::new(serde_json::from_slice::<Map<String, Value>>(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Arc::new(Map::new()),
            Err(e) => return Err(e),
        };
        if let (Some(stamp), Ok(mut held)) = (stamp, held.lock()) {
            if held.len() >= HELD_ROOTS_MAX && !held.contains_key(&file) {
                held.clear();
            }
            held.insert(file, (stamp, Arc::clone(&map)));
        }
        Ok(map)
    }

    /// The dir these settings stand in: `ChatStore::settings_root` when they are a store's own.
    pub(crate) fn root(&self) -> &Path { self.file.parent().unwrap_or(Path::new(".")) }

    /// The effective value of a catalogued key.
    pub fn value(&self, key: &str) -> Value {
        let row = catalog_row(key).unwrap_or_else(|| panic!("duty 9 reads {key}, which no catalog defines"));
        let default = row.get("default").cloned().unwrap_or(Value::Null);
        match self.overrides().get(key) {
            Some(v) if row.get("type").and_then(Value::as_str) == Some("words") => {
                if let Some(base) = default.as_array().and_then(|a| a.iter().map(|w| w.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>()) {
                    if let Some(merged) = fleetd_infra::settings_keyed::resolve_delta(&base, v) {
                        return Value::Array(merged.into_iter().map(Value::String).collect());
                    }
                }
                if admissible(row, v) { v.clone() } else { default }
            }
            Some(v) if admissible(row, v) => v.clone(),
            _ => default,
        }
    }

    pub fn int(&self, key: &str) -> i64 { let v = self.value(key); v.as_i64().unwrap_or_else(|| v.as_f64().map(|f| f as i64).unwrap_or(0)) }

    pub fn usize(&self, key: &str) -> usize { usize::try_from(self.int(key).max(0)).unwrap_or(usize::MAX) }

    pub fn number(&self, key: &str) -> f64 { self.value(key).as_f64().unwrap_or(0.0) }

    pub fn flag(&self, key: &str) -> bool { self.value(key).as_bool().unwrap_or(false) }

    pub fn text(&self, key: &str) -> String { self.value(key).as_str().unwrap_or("").to_string() }

    /// A key's effective value whoever catalogues it: this catalog's (`value`), else the override of a key another
    /// product's catalog owns (`foreign`), None when neither has it. For a reader shared with another duty that reads
    /// keys duty 9 does not catalog (fleetd-seats `beacon_arm` reads `seats_advice.beacon_mode`).
    pub fn lookup(&self, key: &str) -> Option<Value> {
        if catalog_row(key).is_some() { Some(self.value(key)) } else { self.foreign(key) }
    }

    /// The override of a key another product's catalog owns (as `secret_guard.patterns`, fab's), unchecked here: the
    /// reader that uses it validates it and keeps its own default when it does not.
    pub fn foreign(&self, key: &str) -> Option<Value> { self.overrides().get(key).cloned() }

    /// [`Self::foreign`] for a caller that deletes on the answer: `Err` when the file is there but cannot be read as a
    /// settings object, which `foreign` reads as no override. Shares the valid-only settled cache with [`Self::overrides`].
    pub fn try_foreign(&self, key: &str) -> std::io::Result<Option<Value>> {
        Ok(self.try_overrides()?.get(key).cloned())
    }

    /// The rows of `seats.role_traits`, which the seats duty resolves (fleetd-seats `role_trait_rows`): what each role does.
    pub fn role_traits(&self) -> Vec<String> {
        fleetd_seats::duty::role_trait_rows(fleetd_infra::fs::effective_settings_root(self.root()))
    }

    pub fn words(&self, key: &str) -> Vec<String> {
        self.value(key)
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
    }

    /// Typed read through a shared `SettingSpec` (takes ONLY `&'static SettingSpec`, never a raw key string).
    pub fn spec_bool(&self, spec: &'static fleetd_infra::settings_spec::SettingSpec) -> bool {
        let ov = self.overrides();
        fleetd_infra::settings_spec::SpecReader::from_map(&ov, crate::readop::now_epoch() as f64).bool(spec)
    }

    pub fn spec_int(&self, spec: &'static fleetd_infra::settings_spec::SettingSpec) -> i64 {
        let ov = self.overrides();
        fleetd_infra::settings_spec::SpecReader::from_map(&ov, crate::readop::now_epoch() as f64).int(spec)
    }

    pub fn spec_words(&self, spec: &'static fleetd_infra::settings_spec::SettingSpec) -> Vec<String> {
        let ov = self.overrides();
        fleetd_infra::settings_spec::SpecReader::from_map(&ov, crate::readop::now_epoch() as f64).words(spec)
    }
}

/// Is `v` a value this catalog row admits: its type, and for numbers its bounds and integrality.
fn admissible(row: &Value, v: &Value) -> bool {
    let kind = row.get("type").and_then(Value::as_str).unwrap_or("");
    let within = |n: f64| {
        row.get("min").and_then(Value::as_f64).is_none_or(|m| n >= m)
            && row.get("max").and_then(Value::as_f64).is_none_or(|m| n <= m)
    };
    match kind {
        "int" => v.as_i64().is_some_and(|n| within(n as f64)),
        "number" => v.as_f64().is_some_and(|n| n.is_finite() && within(n)) && !v.is_boolean(),
        "bool" => v.is_boolean(),
        "words" | "paths" => v.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
        "object" | "map" => v.is_object(),
        "choice" => v.as_str().is_some_and(|s| {
            row.get("choices").and_then(Value::as_array).is_none_or(|c| c.iter().any(|x| x.as_str() == Some(s)))
        }),
        _ => v.is_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_load_and_an_override_in_bounds_wins() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = Settings::new(&dir);
        assert_eq!(s.int("chat.search_max_rows"), 200);
        assert_eq!(s.int("chat.wait_hold_ms"), 25_000);
        assert_eq!(s.number("chat.shared_lock_wait_s"), 30.0);
        assert_eq!(s.words("chat.join_reserved_names"), ["owner", "all", "here", "everyone", "anyone"]);
        std::fs::write(dir.join("settings.json"), br#"{"chat.search_max_rows": 7, "chat.read_row_chars": 5}"#).unwrap();
        assert_eq!(s.int("chat.search_max_rows"), 7);
        assert_eq!(s.int("chat.read_row_chars"), 1200, "below the catalog's min: the default stands");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fleetd_front_state_root_falls_back_to_parent_global_settings() {
        let base = std::env::temp_dir().join(format!("fleetd-chat-settings-fb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let global = base.join("_global");
        let state_root = global.join("fleetd-front");
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::write(global.join("settings.json"), br#"{"chat.search_max_rows": 9}"#).unwrap();
        let s = Settings::new(&state_root);
        assert_eq!(s.int("chat.search_max_rows"), 9);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn delta_overrides_resolve_for_shipped_fleet_keys_across_chat_readers() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-delta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), serde_json::json!({
            "chat.wait.wake_kinds": {"add": ["custom-kind"], "drop": ["dm"]},
            "custody.any_project_seats": {"add": ["helper-seat"], "drop": []},
        }).to_string()).unwrap();
        let s = Settings::new(&dir);
        let kinds_val = crate::ownerproof::setting(&s, "chat.wait.wake_kinds");
        let kinds: Vec<&str> = kinds_val.as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(kinds.contains(&"custom-kind") && !kinds.contains(&"dm") && kinds.contains(&"owner"));
        assert_eq!(s.lookup("custody.any_project_seats"), Some(serde_json::json!(["helper-seat"])));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, unix))]
mod fail_open_wave7_tests {
    use super::*;

    #[test]
    fn fail_open_wave7_chat_settings_refuses_symlink() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-settings-w7-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let outside = dir.join("outside.json");
        std::fs::write(&outside, br#"{"chat.search_max_rows": 7}"#).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("settings.json")).unwrap();
        let got = Settings::new(&dir).int("chat.search_max_rows");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got, 200, "Settings::overrides must refuse symlinked settings.json");
    }
}
