//! Duty 13's settings, read per call as gen3 reads them (fleetd/hooks/settings.py: a change needs no restart). The catalog
//! is gen3's own: the duty's catalogs fleetd/defaults.d/{gc,incidents,vitals,upstream-watch,proxy-address}.json copied
//! whole beside this file, and the rows it borrows from other products' catalogs (seats.do_not_track from seats.json,
//! chat.alerts_room from chat.json) copied verbatim into borrowed.json. Every key keeps gen3's type and default. doctor.json
//! is gen5's own: the mechanisms the fleet has retired, which the doctor shows no check for; seat-archive.json is gen5's own: the gc seat-archive step's bounds; disk-fill.json is gen5's own: the trash reap's measured fill bar. The
//! override is the fleet's flat `<global>/settings.json` (`{key: value}`, gen3 compose.py settings_files); an override
//! of the wrong type is not applied and the catalog default stands, as gen3's fold refuses it.

use serde_json::{Map, Value};
use std::path::Path;
use std::sync::OnceLock;

const CATALOGS: [&str; 10] = [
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

/// Whether `value` is of the catalog type `kind` (gen3 settings_catalog.py's types).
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
    /// Why `settings.json` is present but could not be read as overrides, when it is: every catalog
    /// default then stands in for overrides the host may have set (`gc.protected_paths` among them),
    /// so a pass that can move or delete must refuse on this rather than act on fences it never saw.
    broken: Option<String>,
}

impl Settings {
    /// The fleet's settings under `global` (gen3 `home.global_dir`), read now, each key through its `--until` deadline
    /// (an expired dose reads as the value it replaced, as `fleet settings get` reads it). A missing file means
    /// defaults; a file that is present but cannot be read or does not parse is `broken`, and its reason is kept.
    pub fn load(global: &Path) -> Settings {
        let now = fleetd_infra::time::UtcTimestamp::now().map_or(f64::NAN, fleetd_infra::time::UtcTimestamp::as_unix_f64);
        let (overrides, broken) = match fleetd_infra::fs::read_regular(&global.join("settings.json")) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(Value::Object(doc)) => (fleetd_infra::settings_until::until_view(&doc, now), None),
                Ok(_) => (Map::new(), Some("is not a JSON object".to_string())),
                Err(e) => (Map::new(), Some(format!("does not parse: {e}"))),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Map::new(), None),
            Err(e) => (Map::new(), Some(format!("cannot be read: {e}"))),
        };
        Settings { overrides, broken }
    }

    /// Settings over an explicit override map (a caller that already holds one); never `broken`.
    pub fn with(overrides: Map<String, Value>) -> Settings {
        Settings { overrides, broken: None }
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
}
