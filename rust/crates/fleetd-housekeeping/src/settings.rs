
pub(crate) use fleetd_infra::filecache::FileStamp;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const SETTINGS_FILE_CACHE_CAP: usize = 8;

/// The cell of a bounded, stat-keyed file cache, made once with its reading in the heap census: `[owner, source, kind]`
/// name the reading, `cap` is the bound the cache's own writers keep.
pub(crate) fn file_cache<T: Send + 'static>(
    cell: &'static OnceLock<Mutex<Vec<T>>>,
    [owner, source, kind]: [&'static str; 3],
    cap: usize,
) -> &'static Mutex<Vec<T>> {
    cell.get_or_init(|| {
        fleetd_infra::heap::register(move || {
            let r = fleetd_infra::heap::Reading::new(owner, source, kind).bound(cap);
            let Some(held) = cell.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        Mutex::new(Vec::new())
    })
}

struct CachedSettingsDoc {
    path: PathBuf,
    stamp: FileStamp,
    doc: Map<String, Value>,
}

static SETTINGS_FILE_CACHE: OnceLock<Mutex<Vec<CachedSettingsDoc>>> = OnceLock::new();

fn settings_file_cache() -> &'static Mutex<Vec<CachedSettingsDoc>> {
    file_cache(&SETTINGS_FILE_CACHE, ["housekeeping.settings.file_cache", "fleetd-housekeeping/src/settings.rs:SETTINGS_FILE_CACHE", "stat-keyed settings.json cache for housekeeping Settings::load"], SETTINGS_FILE_CACHE_CAP)
}

const CATALOGS: [&str; 11] = [
    include_str!("settings/gc.json"),
    include_str!("settings/incidents.json"),
    include_str!("settings/vitals.json"),
    include_str!("settings/upstream-watch.json"),
    include_str!("settings/proxy-address.json"),
    include_str!("settings/borrowed.json"),
    include_str!("settings/doctor.json"),
    include_str!("settings/seat-archive.json"),
    include_str!("settings/disk-fill.json"),
    include_str!("settings/ledger-verify.json"),
    include_str!("settings/devin-stores.json"),
];

fn catalog() -> &'static Map<String, Value> {
    static PARSED: OnceLock<Map<String, Value>> = OnceLock::new();
    PARSED.get_or_init(|| {
        let mut keys = Map::new();
        for text in CATALOGS {
            let doc: Value = serde_json::from_str(text).expect("a settings catalog is JSON");
            keys.extend(doc.get("keys").and_then(Value::as_object).cloned().expect("a catalog holds keys"));
        }
        keys
    })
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

/// The settings one call reads: the catalog's defaults under the fleet's flat override.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    overrides: Map<String, Value>,
    /// `settings.json`'s overrides exactly as the file wrote them, before `merge_shipped` merged the keyed words settings over their shipped defaults.
    raw_overrides: Map<String, Value>,
    /// Why `settings.json` is present but could not be read as overrides, when it is: every catalog
    /// default then stands in for overrides the host may have set (`gc.protected_paths` among them),
    /// so a pass that can move or delete must refuse on this rather than act on fences it never saw.
    broken: Option<String>,
}

impl Settings {
    pub fn load(global: &Path) -> Settings {
        let now = fleetd_infra::time::UtcTimestamp::now().map_or(f64::NAN, fleetd_infra::time::UtcTimestamp::as_unix_f64);
        let path = global.join("settings.json");
        let pre_stamp = std::fs::symlink_metadata(&path)
            .ok()
            .filter(|m| m.file_type().is_file())
            .map(|m| FileStamp::from_meta(&m));
        let cached_doc = pre_stamp.and_then(|stamp| {
            settings_file_cache().lock().ok().and_then(|held| {
                held.iter()
                    .find(|e| e.path == path && e.stamp == stamp)
                    .map(|e| e.doc.clone())
            })
        });
        let (overrides, raw_overrides, broken) = if let Some(doc) = cached_doc {
            let doc = fleetd_infra::settings_until::until_view(&doc, now);
            let raw_overrides = doc.clone();
            let mut doc = doc;
            fleetd_infra::settings_keyed::merge_shipped(&mut doc, fleetd_store::settings::catalog::shipped_fleet_json());
            (doc, raw_overrides, None)
        } else {
            match fleetd_infra::fs::read_regular(&path) {
                Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                    Ok(Value::Object(parsed_doc)) => {
                        if let Some(stamp) = pre_stamp {
                            let still_same = std::fs::symlink_metadata(&path)
                                .ok()
                                .filter(|m| m.file_type().is_file())
                                .is_some_and(|m| FileStamp::from_meta(&m) == stamp);
                            if still_same {
                                if let Ok(mut held) = settings_file_cache().lock() {
                                    fleetd_infra::filecache::hold_newest(&mut held, SETTINGS_FILE_CACHE_CAP, CachedSettingsDoc {
                                        path: path.clone(),
                                        stamp,
                                        doc: parsed_doc.clone(),
                                    }, |a, b| a.path == b.path);
                                }
                            }
                        }
                        let doc = fleetd_infra::settings_until::until_view(&parsed_doc, now);
                        let raw_overrides = doc.clone();
                        let mut doc = doc;
                        fleetd_infra::settings_keyed::merge_shipped(&mut doc, fleetd_store::settings::catalog::shipped_fleet_json());
                        (doc, raw_overrides, None)
                    }
                    Ok(_) => {
                        if let Ok(mut held) = settings_file_cache().lock() {
                            held.retain(|e| e.path != path);
                        }
                        (Map::new(), Map::new(), Some("is not a JSON object".to_string()))
                    }
                    Err(e) => {
                        if let Ok(mut held) = settings_file_cache().lock() {
                            held.retain(|e| e.path != path);
                        }
                        (Map::new(), Map::new(), Some(format!("does not parse: {e}")))
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if let Ok(mut held) = settings_file_cache().lock() {
                        held.retain(|e| e.path != path);
                    }
                    (Map::new(), Map::new(), None)
                }
                Err(e) => {
                    if let Ok(mut held) = settings_file_cache().lock() {
                        held.retain(|e| e.path != path);
                    }
                    (Map::new(), Map::new(), Some(format!("cannot be read: {e}")))
                }
            }
        };
        Settings { overrides, raw_overrides, broken }
    }

    /// Settings over an explicit override map (a caller that already holds one); never `broken`.
    pub fn with(overrides: Map<String, Value>) -> Settings {
        Settings { raw_overrides: overrides.clone(), overrides, broken: None }
    }

    /// Why `settings.json` is present but unreadable or unparseable, when it is (`load`'s verdict). `None` on a
    /// missing or well-formed file: readers may then trust the catalog defaults under the overrides.
    pub fn broken(&self) -> Option<&str> {
        self.broken.as_deref()
    }

    /// `key`'s value: its override when one of the catalog's type is set, else the catalog default; Null for a key the
    /// catalog does not have.
    pub fn value(&self, key: &str) -> Value {
        let row = catalog().get(key);
        let kind = row.and_then(|r| r.get("type")).and_then(Value::as_str).unwrap_or("");
        if let Some(v) = self.overrides.get(key).filter(|v| row.is_none() || fits(kind, v)) {
            return v.clone();
        }
        row.and_then(|r| r.get("default")).cloned().unwrap_or(Value::Null)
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
        self.value(key).as_str().unwrap_or_default().to_string()
    }

    pub fn words(&self, key: &str) -> Vec<String> {
        self.value(key)
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default()
    }

    /// `key`'s words with the keyed merge NOT applied: the override as `settings.json` wrote it, else the catalog
    /// default. The one reader that must see only what the override named is the upgrades dependency pass
    /// (`fleetd-housekeeping/src/upgrades.rs`): it probes `release_source` over HTTP (api.github.com, registry.npmjs.org)
    /// per dependency it was given, and a merge would put every shipped dependency back on the wire for a site that
    /// overrode the list to the dependencies it actually manages. Harm named by
    /// `tests/upgrades_watch_14027.rs` (`no_http`/`mock_http` panic on any fetch it did not ask for); every other reader
    /// goes through `load`'s `merge_shipped`.
    pub fn words_raw(&self, key: &str) -> Vec<String> {
        self.raw_overrides
            .get(key)
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_else(|| {
                catalog()
                    .get(key)
                    .and_then(|r| r.get("default"))
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                    .unwrap_or_default()
            })
    }
}
