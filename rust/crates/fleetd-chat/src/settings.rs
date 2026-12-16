//! Duty 9's settings, read per call as gen3 reads them (fleetd/chatread/_home.py `setting`: "a setting's change needs no
//! restart"). The catalog is gen3's own chat catalog, fleetd/defaults.d/chat.json, copied whole beside this file
//! (settings.json), with gen3's meetings catalog (fleetd/defaults.d/meetings.json, meetings.json here) that the meld door
//! stamps into a seed: every key keeps gen3's type, default and bounds. An override is the state root's flat
//! `settings.json` (`{key: value}`, the file gen3's fleet product writes and the other duties read). An override of the
//! wrong type or out of the key's bounds is not applied: the catalog default stands, and `fault` says why.
//!
//! A few values gen3 holds as module constants rather than catalog keys get a gen5 key here (DECISIONS.md in the plan home: no
//! hardcodes), each with gen3's constant as its default and the file:line it comes from (`GEN5_KEYS`).

use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const CATALOG: &str = include_str!("settings.json");
const MEETINGS: &str = include_str!("meetings.json");

/// Keys gen3 keeps as constants, not catalog rows: (key, type, default, min, max, where gen3 holds it).
const GEN5_KEYS: &[(&str, &str, f64, f64, f64, &str)] = &[
    ("chat.rows_page_bytes", "int", 262_144.0, 4096.0, 16_777_216.0, "default page size in bytes for reading room rows"),
    ("chat.rows_page_floor_bytes", "int", 4096.0, 512.0, 16_777_216.0, "minimum page size in bytes for reading room rows"),
    ("chat.rows_rooms_max", "int", 512.0, 1.0, 65_536.0, "maximum number of rooms included in a single rows feed read"),
    ("chat.lock_poll_ms", "int", 10.0, 1.0, 1000.0, "poll interval in milliseconds when waiting on a room try-lock"),
    ("chat.wait_poll_ms", "int", 250.0, 1.0, 60_000.0, "poll interval in milliseconds for rechecking the chat wake plane"),
    ("chat.wait_final_fence_reserve_ms", "int", 1000.0, 1.0, 30_000.0, "time reserved at the end of a bound wait for its fenced final look"),
    ("chat.wait_rings_max", "int", 4096.0, 1.0, 1_048_576.0, "maximum unrung rings held by the wait plane"),
    ("chat.wake_marks_max", "int", 4096.0, 1.0, 1_048_576.0, "room files (device, inode) whose restore-marker offset one process keeps (crate::wake::mark); past it every kept offset is dropped and read again. A rotated room leaves its old inode's entry behind, so the count, not the rooms, bounds it"),
    ("chat.ack_tails_max", "int", 512.0, 1.0, 65_536.0, "rooms whose ack records one process keeps parsed with the offset it read them to (crate::pending::ack_acts); past it the least-recently-used tail is evicted"),
    ("chat.ack_tails_hold_bytes", "int", 33_554_432.0, 0.0, 1_073_741_824.0, "ack-tail cache heap bytes one process keeps parsed between reads (crate::pending::ack_acts), least recently read dropped first alongside chat.ack_tails_max and idle TTL; an ack file whose parsed heap exceeds it is read without caching"),
    ("chat.rows_hold_bytes", "int", 33_554_432.0, 0.0, 1_073_741_824.0, "room-log bytes one process keeps parsed between reads (crate::rows::read_checked), least recently read dropped first; a room larger than it is read whole every call"),
    ("chat.room_summaries_held", "int", 8192.0, 1.0, 1_048_576.0, "rooms whose summary (row count, fault, newest row) one process keeps with the offset it summed each to (crate::rows::summary, used by the console Chat page, Home tile, and fleet chat rooms); past it the least recently read is dropped and summed again whole"),
    ("chat.rowindex_hold_bytes", "int", 16_777_216.0, 0.0, 1_073_741_824.0, "row-id index bytes one process keeps parsed with the offset it read each idx file to (crate::rowindex); past it every held parse is dropped and read again"),
    ("chat.wait_pass_read_margin_bytes", "int", 4096.0, 0.0, 1_048_576.0, "the bytes one chat-wait pass may read past what changed (cursor files and a byte of each tail's seam) to stay O(change)"),
    ("beacons.census_rooms_from_index", "int", 1.0, 0.0, 1.0, "1 reads only the rooms the owed index files a row for the seat in (its names, a broadcast, its DM lane, an owner row in its home), its standing rooms and its pins; 0 falls back to scanning every recent room for every seat and session"),
    ("fleetd.max_response_bytes", "int", 16_777_216.0, 512.0, 16_777_216.0, "the front's maximum response size in bytes, which a read fits its lines inside"),
];

/// Choices gen3 holds in another product's catalog that duty 9's answers turn on: (key, default, choices, where).
const GEN5_CHOICES: &[(&str, &str, &[&str], &str)] = &[(
    "fleetd.identity_enforcement",
    "report",
    &["off", "report", "on"],
    "fleetd.identity_enforcement: off and report answer another seat's lane, on refuses it",
)];

fn catalog() -> &'static Map<String, Value> {
    static PARSED: OnceLock<Map<String, Value>> = OnceLock::new();
    PARSED.get_or_init(|| {
        let doc: Value = serde_json::from_str(CATALOG).expect("chat settings catalog is valid JSON");
        let mut keys = doc.get("keys").and_then(Value::as_object).cloned().expect("the catalog holds keys");
        let meetings: Value = serde_json::from_str(MEETINGS).expect("meetings settings catalog is valid JSON");
        keys.extend(meetings.get("keys").and_then(Value::as_object).cloned().expect("the meetings catalog holds keys"));
        for (key, kind, default, min, max, why) in GEN5_KEYS {
            let def = if *kind == "int" { json!(*default as i64) } else { json!(*default) };
            keys.insert((*key).to_string(), json!({"type": kind, "default": def, "min": min, "max": max, "doc": why}));
        }
        for (key, default, choices, why) in GEN5_CHOICES {
            keys.insert((*key).to_string(), json!({"type": "choice", "default": default, "choices": choices, "doc": why}));
        }
        keys
    })
}

/// State roots whose parsed overrides one process keeps: one in a duty, one per scratch root in a test run. A bound on
/// memory only (past it every kept copy is dropped and read again), never on what a lookup sees.
const HELD_ROOTS_MAX: usize = 256;

/// Duty 9's view of the settings under one state root.
#[derive(Clone, Debug)]
pub struct Settings {
    file: PathBuf,
}

type Held = Mutex<HashMap<PathBuf, (crate::statkey::Stamp, Arc<Map<String, Value>>)>>;
/// Each state root's parsed overrides, cleared whole past HELD_ROOTS_MAX roots.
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
        Self { file: state_root.join("settings.json") }
    }

    /// The settings root's overrides, parsed once per change: kept while the file stands at the settled stamp it was read at
    /// (crate::statkey), so a lookup costs a stat, not a read of every product's keys (12-06: the chat-wait driver
    /// re-read a hub's settings file per lookup, hundreds of lookups a pass). A change is read on the next lookup. An absent
    /// file is a reading kept the same way (12-07: the live front's state root has no settings.json, and the beacon pass
    /// opened it about 157,000 times a pass to learn so).
    fn overrides(&self) -> Arc<Map<String, Value>> {
        let held = HELD.get_or_init(|| Mutex::new(HashMap::new()));
        let file = self.file.parent().map(fleetd_infra::fs::effective_settings_root)
            .map_or_else(|| self.file.clone(), |d| d.join("settings.json"));
        let stamp = crate::statkey::settled_or_absent(&file);
        if let Some(stamp) = stamp {
            if let Some((at, map)) = held.lock().ok().as_ref().and_then(|h| h.get(&file)) {
                if *at == stamp {
                    return Arc::clone(map);
                }
            }
        }
        let map = Arc::new(
            fleetd_infra::fs::read_regular(&file)
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
        );
        if let (Some(stamp), Ok(mut held)) = (stamp, held.lock()) {
            if held.len() >= HELD_ROOTS_MAX && !held.contains_key(&file) {
                held.clear();
            }
            held.insert(file, (stamp, Arc::clone(&map)));
        }
        map
    }

    /// The effective value of a catalogued key. An uncatalogued key is a code defect and panics, as gen3's fold raises.
    pub fn value(&self, key: &str) -> Value {
        let row = catalog().get(key).unwrap_or_else(|| panic!("duty 9 reads {key}, which no catalog defines"));
        let default = row.get("default").cloned().unwrap_or(Value::Null);
        match self.overrides().get(key) {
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
        if catalog().contains_key(key) { Some(self.value(key)) } else { self.foreign(key) }
    }

    /// The override of a key another product's catalog owns (as `secret_guard.patterns`, fab's), unchecked here: the
    /// reader that uses it validates it and keeps its own default when it does not.
    pub fn foreign(&self, key: &str) -> Option<Value> { self.overrides().get(key).cloned() }

    pub fn words(&self, key: &str) -> Vec<String> {
        self.value(key)
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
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
        "words" => v.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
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
    fn defaults_are_gen3s_and_an_override_in_bounds_wins() {
        let dir = std::env::temp_dir().join(format!("fleetd-chat-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = Settings::new(&dir);
        assert_eq!(s.int("chat.search_max_rows"), 200);
        assert_eq!(s.int("chat.wait_hold_ms"), 25_000);
        assert_eq!(s.number("chat.shared_lock_wait_s"), 30.0);
        assert_eq!(s.words("chat.join_reserved_names"), ["owner", "all", "here", "everyone", "anyone"]);
        assert_eq!(s.int("chat.rows_page_bytes"), 262_144);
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
