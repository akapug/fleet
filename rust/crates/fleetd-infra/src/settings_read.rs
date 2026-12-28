//! One door in `fleetd-infra` (zero `fleetd-store` dependency, so `fleetd-seats`, `fleetd-bones`, and every leaf crate
//! share it): each getter takes a key and returns the override if admissible, else the shipped catalog default (or the
//! matching `SettingSpec` default for spec-only keys) — never a second hand-kept default in caller code.
//!
//! Callers whose fail-closed policy is intentionally zero/off when a setting cannot be read name that choice explicitly
//! via [`off_if_unread`] or [`ShippedSettings::bool_off_if_unread`] / [`ShippedSettings::int_off_if_unread`] /
//! [`ShippedSettings::number_off_if_unread`].

use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::Mutex;

#[cfg(unix)]
use crate::filecache::FileStamp;
use crate::settings_spec::{self, Product};

#[cfg(unix)]
const SETTINGS_FILE_CACHE_CAP: usize = 8;

/// The shipped fleet catalog JSON text, compiled in on release / `text-compiled-in` builds and read once per process
/// from the source tree in debug builds.
pub fn shipped_fleet_json() -> &'static str {
    crate::tree_text!(include_str!("../../fleetd-store/src/settings/shipped_fleet.json"))
}

/// The shipped fab catalog JSON text, compiled in on release / `text-compiled-in` builds and read once per process
/// from the source tree in debug builds.
pub fn shipped_fab_json() -> &'static str {
    crate::tree_text!(include_str!("../../fleetd-store/src/settings/shipped_fab.json"))
}

fn spec_catalog_entries(product: Product) -> &'static BTreeMap<String, Value> {
    static FLEET: OnceLock<BTreeMap<String, Value>> = OnceLock::new();
    static FAB: OnceLock<BTreeMap<String, Value>> = OnceLock::new();
    let cell = match product {
        Product::Fleet => &FLEET,
        Product::Fab => &FAB,
    };
    cell.get_or_init(|| {
        settings_spec::shipped_specs(product)
            .into_iter()
            .map(|spec| (spec.key.to_owned(), spec.to_catalog_entry()))
            .collect()
    })
}

/// `key`'s shipped fleet catalog row (`shipped_fleet.json`, falling back to `settings_spec::shipped_specs(Fleet)` for
/// spec-only keys such as `planner.front_seats_dir` and `planner.seats_dir`).
pub fn fleet_row(key: &str) -> Option<&'static Value> {
    crate::json::compiled_in(shipped_fleet_json())["keys"]
        .get(key)
        .or_else(|| spec_catalog_entries(Product::Fleet).get(key))
}

/// `key`'s shipped fab catalog row (`shipped_fab.json`, falling back to `settings_spec::shipped_specs(Fab)`).
pub fn fab_row(key: &str) -> Option<&'static Value> {
    crate::json::compiled_in(shipped_fab_json())["keys"]
        .get(key)
        .or_else(|| spec_catalog_entries(Product::Fab).get(key))
}

/// Why the shipped fab catalog retired `key` (its `retired` map); None: it did not.
pub fn fab_retired_why(key: &str) -> Option<&'static str> {
    crate::json::compiled_in(shipped_fab_json())["retired"].get(key).and_then(Value::as_str)
}

/// `key`'s shipped fleet default; `Value::Null` for a key the catalog does not hold.
pub fn fleet_default(key: &str) -> Value {
    fleet_row(key)
        .and_then(|r| r.get("default"))
        .cloned()
        .unwrap_or(Value::Null)
}

/// `key`'s shipped fab default; `Value::Null` for a key the catalog does not hold.
pub fn fab_default(key: &str) -> Value {
    fab_row(key)
        .and_then(|r| r.get("default"))
        .cloned()
        .unwrap_or(Value::Null)
}

pub fn fab_default_text(key: &str) -> String {
    fab_default(key).as_str().unwrap_or_default().to_owned()
}

fn as_i64_val(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn as_u64_val(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|i| u64::try_from(i).ok()))
        .or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn as_f64_val(v: &Value) -> Option<f64> {
    v.as_f64()
        .filter(|f| f.is_finite())
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()).filter(|f| f.is_finite()))
}

fn as_words_val(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

pub fn fleet_default_bool(key: &str) -> bool {
    fleet_default(key).as_bool().unwrap_or(false)
}

pub fn fleet_default_i64(key: &str) -> i64 {
    as_i64_val(&fleet_default(key)).unwrap_or(0)
}

pub fn fleet_default_u64(key: &str) -> u64 {
    as_u64_val(&fleet_default(key)).unwrap_or(0)
}

pub fn fleet_default_usize(key: &str) -> usize {
    usize::try_from(fleet_default_u64(key)).unwrap_or(usize::MAX)
}

pub fn fleet_default_f64(key: &str) -> f64 {
    as_f64_val(&fleet_default(key)).unwrap_or(0.0)
}

pub fn fleet_default_text(key: &str) -> String {
    fleet_default(key).as_str().unwrap_or_default().to_owned()
}

pub fn fleet_default_words(key: &str) -> Vec<String> {
    as_words_val(&fleet_default(key))
}

/// Explicit zero/off value for a setting that fails closed when unreadable (`off_if_unread`).
pub trait OffValue {
    fn off() -> Self;
}

impl OffValue for bool {
    fn off() -> Self {
        false
    }
}

impl OffValue for i64 {
    fn off() -> Self {
        0
    }
}

impl OffValue for u64 {
    fn off() -> Self {
        0
    }
}

impl OffValue for usize {
    fn off() -> Self {
        0
    }
}

impl OffValue for f64 {
    fn off() -> Self {
        0.0
    }
}

impl OffValue for String {
    fn off() -> Self {
        String::new()
    }
}

impl OffValue for Vec<String> {
    fn off() -> Self {
        Vec::new()
    }
}

/// Fail closed to off/zero when a setting read returned `None`, marking the choice in the code instead of hiding a
/// differing fallback literal beside the shipped default.
pub fn off_if_unread<T: OffValue>(read: Option<T>) -> T {
    read.unwrap_or_else(T::off)
}

fn fits(kind: &str, value: &Value) -> bool {
    match kind {
        "bool" => value.is_boolean(),
        "int" => value.as_i64().is_some(),
        "number" => value.is_number(),
        "text" | "path" | "choice" => value.is_string(),
        "words" | "paths" => value.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
        "object" | "map" => value.is_object(),
        _ => true,
    }
}

fn override_entry<'a>(overrides: &'a Map<String, Value>, key: &str, row: Option<&'static Value>) -> Option<&'a Value> {
    if let Some(v) = overrides.get(key) {
        return Some(v);
    }
    match row.and_then(|r| r.get("was")) {
        Some(Value::String(old)) => overrides.get(old.as_str()),
        Some(Value::Array(olds)) => olds.iter().filter_map(Value::as_str).find_map(|old| overrides.get(old)),
        _ => None,
    }
}

fn resolve_from_map(overrides: &Map<String, Value>, key: &str) -> Value {
    let row = fleet_row(key);
    let kind = row.and_then(|r| r.get("type")).and_then(Value::as_str).unwrap_or("");
    if let Some(v) = override_entry(overrides, key, row) {
        if kind == "words" {
            if let Some(base) = row.and_then(|r| r.get("default")).map(as_words_val) {
                if let Some(merged) = crate::settings_keyed::resolve_delta(&base, v) {
                    return Value::Array(merged.into_iter().map(Value::String).collect());
                }
            }
        }
        if row.is_none() || fits(kind, v) {
            return v.clone();
        }
    }
    row.and_then(|r| r.get("default")).cloned().unwrap_or(Value::Null)
}

/// Borrowed view over an existing override map, resolving every key against the shipped fleet catalog with no second
/// default in caller code.
#[derive(Clone, Copy, Debug)]
pub struct ShippedView<'a> {
    overrides: &'a Map<String, Value>,
}

impl<'a> ShippedView<'a> {
    pub fn fleet(overrides: &'a Map<String, Value>) -> Self {
        Self { overrides }
    }

    pub fn value(&self, key: &str) -> Value {
        resolve_from_map(self.overrides, key)
    }

    pub fn int(&self, key: &str) -> i64 {
        as_i64_val(&self.value(key)).unwrap_or(0)
    }

    pub fn number(&self, key: &str) -> f64 {
        as_f64_val(&self.value(key)).unwrap_or(0.0)
    }

    pub fn text(&self, key: &str) -> String {
        self.value(key).as_str().unwrap_or_default().to_owned()
    }
}

#[cfg(unix)]
struct CachedSettingsDoc {
    path: PathBuf,
    stamp: FileStamp,
    doc: Map<String, Value>,
}

#[cfg(unix)]
static SETTINGS_FILE_CACHE: OnceLock<Mutex<Vec<CachedSettingsDoc>>> = OnceLock::new();

#[cfg(unix)]
fn settings_file_cache() -> &'static Mutex<Vec<CachedSettingsDoc>> {
    SETTINGS_FILE_CACHE.get_or_init(|| {
        crate::heap::register(|| {
            let r = crate::heap::Reading::new(
                "infra.settings.file_cache",
                "fleetd-infra/src/settings_read.rs:SETTINGS_FILE_CACHE",
                "stat-keyed settings.json cache for ShippedSettings::load",
            )
            .bound(SETTINGS_FILE_CACHE_CAP);
            let Some(held) = SETTINGS_FILE_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        Mutex::new(Vec::new())
    })
}

/// Live fleet settings loaded from `<global>/settings.json` over the shipped fleet catalog: honors `_settings_until`
/// deadlines, `{add, drop}` list deltas, keyed words merges, and `was` aliases; records `broken` if the file exists
/// but cannot be read or parsed.
#[derive(Clone, Debug, Default)]
pub struct ShippedSettings {
    overrides: Map<String, Value>,
    raw_overrides: Map<String, Value>,
    broken: Option<String>,
}

impl ShippedSettings {
    /// Load `<global>/settings.json` at the current wall clock, stat-cached on Unix. A missing file means shipped
    /// defaults (`broken() == None`); a present file that cannot be read or parsed sets `broken()`.
    pub fn load(global: &Path) -> Self {
        let now = crate::time::UtcTimestamp::now()
            .map_or(f64::NAN, crate::time::UtcTimestamp::as_unix_f64);
        let path = global.join("settings.json");

        #[cfg(unix)]
        let pre_stamp = std::fs::symlink_metadata(&path)
            .ok()
            .filter(|m| m.file_type().is_file())
            .map(|m| FileStamp::from_meta(&m));
        #[cfg(unix)]
        let cached_doc = pre_stamp.and_then(|stamp| {
            settings_file_cache().lock().ok().and_then(|held| {
                held.iter()
                    .find(|e| e.path == path && e.stamp == stamp)
                    .map(|e| e.doc.clone())
            })
        });
        #[cfg(not(unix))]
        let cached_doc: Option<Map<String, Value>> = None;

        let (overrides, raw_overrides, broken) = if let Some(doc) = cached_doc {
            let doc = crate::settings_until::until_view(&doc, now);
            let raw_overrides = doc.clone();
            let mut doc = doc;
            crate::settings_keyed::merge_shipped(&mut doc, shipped_fleet_json());
            (doc, raw_overrides, None)
        } else {
            match crate::fs::read_regular(&path) {
                Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                    Ok(Value::Object(parsed_doc)) => {
                        #[cfg(unix)]
                        if let Some(stamp) = pre_stamp {
                            let still_same = std::fs::symlink_metadata(&path)
                                .ok()
                                .filter(|m| m.file_type().is_file())
                                .is_some_and(|m| FileStamp::from_meta(&m) == stamp);
                            if still_same {
                                if let Ok(mut held) = settings_file_cache().lock() {
                                    crate::filecache::hold_newest(
                                        &mut held,
                                        SETTINGS_FILE_CACHE_CAP,
                                        CachedSettingsDoc {
                                            path: path.clone(),
                                            stamp,
                                            doc: parsed_doc.clone(),
                                        },
                                        |a, b| a.path == b.path,
                                    );
                                }
                            }
                        }
                        let doc = crate::settings_until::until_view(&parsed_doc, now);
                        let raw_overrides = doc.clone();
                        let mut doc = doc;
                        crate::settings_keyed::merge_shipped(&mut doc, shipped_fleet_json());
                        (doc, raw_overrides, None)
                    }
                    Ok(_) => {
                        #[cfg(unix)]
                        if let Ok(mut held) = settings_file_cache().lock() {
                            held.retain(|e| e.path != path);
                        }
                        (Map::new(), Map::new(), Some("is not a JSON object".to_owned()))
                    }
                    Err(e) => {
                        #[cfg(unix)]
                        if let Ok(mut held) = settings_file_cache().lock() {
                            held.retain(|e| e.path != path);
                        }
                        (Map::new(), Map::new(), Some(format!("does not parse: {e}")))
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    #[cfg(unix)]
                    if let Ok(mut held) = settings_file_cache().lock() {
                        held.retain(|e| e.path != path);
                    }
                    (Map::new(), Map::new(), None)
                }
                Err(e) => {
                    #[cfg(unix)]
                    if let Ok(mut held) = settings_file_cache().lock() {
                        held.retain(|e| e.path != path);
                    }
                    (Map::new(), Map::new(), Some(format!("cannot be read: {e}")))
                }
            }
        };
        Self {
            overrides,
            raw_overrides,
            broken,
        }
    }

    /// Settings over an explicit override map (a caller that already holds one); never `broken`.
    pub fn with(overrides: Map<String, Value>) -> Self {
        Self {
            raw_overrides: overrides.clone(),
            overrides,
            broken: None,
        }
    }

    /// Why `settings.json` is present but unreadable or unparseable, when it is (`load`'s verdict).
    pub fn broken(&self) -> Option<&str> {
        self.broken.as_deref()
    }

    /// `key`'s value: its override when one of the catalog's type is set, else the shipped catalog default; `Null`
    /// for a key the catalog does not hold.
    pub fn value(&self, key: &str) -> Value {
        resolve_from_map(&self.overrides, key)
    }

    pub fn bool(&self, key: &str) -> bool {
        self.value(key).as_bool().unwrap_or(false)
    }

    pub fn int(&self, key: &str) -> i64 {
        let v = self.value(key);
        v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).unwrap_or(0)
    }

    pub fn number(&self, key: &str) -> f64 {
        self.value(key).as_f64().unwrap_or(0.0)
    }

    pub fn text(&self, key: &str) -> String {
        self.value(key).as_str().unwrap_or_default().to_owned()
    }

    pub fn words(&self, key: &str) -> Vec<String> {
        as_words_val(&self.value(key))
    }

    /// `key`'s words with the keyed merge NOT applied: the override as `settings.json` wrote it, else the shipped
    /// catalog default (used by the upgrades dependency pass so a site override does not re-probe shipped upstreams).
    pub fn words_raw(&self, key: &str) -> Vec<String> {
        let base = as_words_val(&fleet_default(key));
        match self.raw_overrides.get(key) {
            Some(v) if v.is_array() => as_words_val(v),
            // `{add, drop}` is its writer's list over the shipped one: read raw it was the shipped list without a word.
            Some(v) => crate::settings_keyed::resolve_delta(&base, v).unwrap_or(base),
            None => base,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_shipped_catalog_and_spec_only_defaults_without_second_copy() {
        assert_eq!(fleet_default_i64("compaction.carry_max_pct"), 40);
        assert_eq!(fleet_default_text("planner.front_seats_dir"), "fleetd-front/seats");
        assert_eq!(fleet_default_text("planner.seats_dir"), "seats");
        assert_eq!(fleet_default_u64("servicetier.slice_cpu_weight"), 100);
        assert_eq!(fleet_default_words("precompute.force_flags"), vec!["tengu_sepia_moth"]);

        let mut ov = Map::new();
        ov.insert("bones.outbound.due_min".to_owned(), json!("wrong-type"));
        let view = ShippedView::fleet(&ov);
        assert_eq!(view.number("bones.outbound.due_min"), 60.0);
        assert!(fleet_default_bool("bones.outbound.enabled"));
        ov.insert("precompute.force_flags".to_owned(), json!({"add": ["x"], "drop": []}));
        assert_eq!(ShippedSettings::with(ov).words_raw("precompute.force_flags"), vec!["tengu_sepia_moth", "x"]);
    }

    #[test]
    fn off_if_unread_fails_closed_on_broken_settings_file() {
        let dir = std::env::temp_dir().join(format!("infra-settings-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), "{not-json").unwrap();
        let broken = ShippedSettings::load(&dir);
        assert!(broken.broken().is_some());
        assert!(!off_if_unread(broken.broken().is_none().then(|| broken.bool("bones.outbound.enabled"))));
        assert_eq!(off_if_unread(broken.broken().is_none().then(|| broken.int("compaction.carry_max_pct"))), 0);
        assert_eq!(off_if_unread(broken.broken().is_none().then(|| broken.number("bones.outbound.due_min"))), 0.0);
        assert!(!off_if_unread::<bool>(None));
        assert_eq!(off_if_unread::<usize>(None), 0);
        assert_eq!(off_if_unread::<f64>(Some(2.5)), 2.5);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
