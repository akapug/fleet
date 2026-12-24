//! Typed 7-type settings catalog loader (`defaults.d/*.json`):
//! `int`, `words`, `text`, `number`, `bool`, `choice`, `ranks`.
//! Preserves `authority`, `was` aliases, `empty_ok`, `min`/`max`, `choices`, `capword`, `timed`, `ownersaid`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

/// The 7 setting value types supported by `defaults.d/*.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SettingType {
    Int,
    Words,
    Text,
    Number,
    Bool,
    Choice,
    Ranks,
}

impl SettingType {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "int" => Some(Self::Int),
            "words" => Some(Self::Words),
            "text" => Some(Self::Text),
            "number" => Some(Self::Number),
            "bool" => Some(Self::Bool),
            "choice" => Some(Self::Choice),
            "ranks" => Some(Self::Ranks),
            _ => None,
        }
    }
}

/// Authority specification on a protected setting key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthoritySpec {
    pub write: String,
    pub act: String,
    pub read: String,
    pub steers: String,
}

/// One typed setting key definition loaded from `defaults.d/*.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KeySpec {
    pub name: String,
    pub kind: SettingType,
    pub default: Value,
    pub doc: String,
    pub choices: Vec<String>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub empty_ok: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub culture_adds: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keyed: bool,
    pub authority: Option<AuthoritySpec>,
    pub was: Vec<String>,
    pub not_a_switch: Option<String>,
    pub capword: bool,
    pub timed: bool,
    pub ownersaid: bool,
    pub source_file: String,
}

/// Error returned while loading or validating catalog definitions/values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CatalogError {
    Io(String),
    Parse(String),
    UnknownKey(String),
    InvalidValue { key: String, reason: String },
}

impl std::fmt::Display for CatalogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(m) => write!(f, "catalog I/O error: {m}"),
            Self::Parse(m) => write!(f, "catalog parse error: {m}"),
            Self::UnknownKey(k) => write!(f, "unknown setting key: {k}"),
            Self::InvalidValue { key, reason } => write!(f, "invalid value for {key}: {reason}"),
        }
    }
}

impl std::error::Error for CatalogError {}

fn json_str(m: &Map<String, Value>, k: &str) -> String {
    m.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

fn json_bool(m: &Map<String, Value>, k: &str) -> bool {
    m.get(k).and_then(Value::as_bool).unwrap_or(false)
}

fn json_str_list(arr: &[Value]) -> Vec<String> {
    arr.iter().filter_map(Value::as_str).map(str::to_string).collect()
}

/// Complete typed settings catalog with `was` alias index.
#[derive(Clone, Debug, Default)]
pub struct SettingsCatalog {
    keys: BTreeMap<String, KeySpec>,
    aliases: HashMap<String, String>,
    entry_warnings: Vec<String>,
}

impl SettingsCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Load all `*.json` files in `defaults_dir` in sorted filename order.
    pub fn load_dir(defaults_dir: &Path) -> Result<Self, CatalogError> {
        let mut cat = Self::new();
        let rd = fs::read_dir(defaults_dir).map_err(|e| CatalogError::Io(e.to_string()))?;
        let mut files: Vec<std::path::PathBuf> = rd
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        files.sort();
        for path in files {
            let bytes = fleetd_infra::fs::read_regular(&path)
                .map_err(|e| CatalogError::Io(format!("{}: {e}", path.display())))?;
            let raw = String::from_utf8(bytes)
                .map_err(|e| CatalogError::Io(format!("{}: {e}", path.display())))?;
            let fname = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            cat.load_json_str(&fname, &raw)?;
        }
        Ok(cat)
    }

    /// Parse one `defaults.d/*.json` document and register all keys and `was` aliases.
    pub fn load_json_str(&mut self, source_file: &str, raw: &str) -> Result<(), CatalogError> {
        let parse_err = |msg: String| CatalogError::Parse(format!("{source_file}: {msg}"));
        let doc: Value = serde_json::from_str(raw).map_err(|e| parse_err(e.to_string()))?;
        self.load_doc(source_file, &doc)
    }

    /// As [`Self::load_json_str`], for a document already read ([`fleetd_infra::json::compiled_in`]).
    pub fn load_doc(&mut self, source_file: &str, doc: &Value) -> Result<(), CatalogError> {
        let parse_err = |msg: String| CatalogError::Parse(format!("{source_file}: {msg}"));
        let Some(keys_obj) = doc.get("keys").and_then(Value::as_object) else {
            return Err(parse_err("missing top-level `keys` object".into()));
        };
        for (name, spec_val) in keys_obj {
            let Some(obj) = spec_val.as_object() else {
                return Err(parse_err(format!("key `{name}` must be an object")));
            };
            let raw_type = obj
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| parse_err(format!("key `{name}` missing `type`")))?;
            let kind = SettingType::parse(raw_type)
                .ok_or_else(|| parse_err(format!("key `{name}` has unknown type `{raw_type}`")))?;
            let culture_adds = match obj.get("culture_adds") {
                None => false,
                Some(flag) => flag
                    .as_bool()
                    .ok_or_else(|| parse_err(format!("key `{name}` culture_adds must be a boolean")))?,
            };
            if culture_adds && kind != SettingType::Words {
                return Err(parse_err(format!("key `{name}` culture_adds requires a words entry")));
            }
            let keyed = match obj.get("keyed") {
                None => false,
                Some(flag) => flag
                    .as_bool()
                    .ok_or_else(|| parse_err(format!("key `{name}` keyed must be a boolean")))?,
            };
            let default = obj
                .get("default")
                .cloned()
                .ok_or_else(|| parse_err(format!("key `{name}` missing `default`")))?;
            if keyed {
                let rows = default.as_array().and_then(|xs| {
                    xs.iter().map(|w| w.as_str().map(str::to_string)).collect::<Option<Vec<String>>>()
                });
                if kind != SettingType::Words || !rows.is_some_and(|r| crate::settings::catalog::keyed_rows(&r)) {
                    return Err(parse_err(format!(
                        "key `{name}` keyed marks a words list of `<word>=<value>` rows, each word named once"
                    )));
                }
            }
            let choices = match obj.get("choices") {
                Some(Value::Array(arr)) => json_str_list(arr),
                _ => Vec::new(),
            };
            let authority = obj.get("authority").and_then(Value::as_object).map(|a| AuthoritySpec {
                write: json_str(a, "write"),
                act: json_str(a, "act"),
                read: json_str(a, "read"),
                steers: json_str(a, "steers"),
            });
            let was = match obj.get("was") {
                Some(Value::String(s)) => vec![s.clone()],
                Some(Value::Array(arr)) => json_str_list(arr),
                _ => Vec::new(),
            };
            let spec = KeySpec {
                name: name.clone(),
                kind,
                default,
                doc: json_str(obj, "doc"),
                choices,
                min: obj.get("min").and_then(Value::as_f64),
                max: obj.get("max").and_then(Value::as_f64),
                empty_ok: json_bool(obj, "empty_ok"),
                culture_adds,
                keyed,
                authority,
                was: was.clone(),
                not_a_switch: obj.get("not_a_switch").and_then(Value::as_str).map(str::to_string),
                capword: json_bool(obj, "capword"),
                timed: json_bool(obj, "timed"),
                ownersaid: json_bool(obj, "ownersaid"),
                source_file: source_file.to_string(),
            };
            Self::validate_spec_value(&spec, &spec.default)?;
            if let Some(why) =
                crate::settings::catalog::entry_error(name, &crate::settings::val::from_serde(spec_val))
            {
                let msg = format!("{source_file}: {why}");
                eprintln!("fleetd-store: settings catalog entry warning: {msg}");
                self.entry_warnings.push(msg);
            }
            for old in was {
                self.aliases.insert(old, name.clone());
            }
            self.keys.insert(name.clone(), spec);
        }
        Ok(())
    }

    /// Resolve a canonical key name or `was` alias to its canonical `KeySpec`.
    pub fn resolve(&self, key: &str) -> Option<&KeySpec> {
        self.keys
            .get(key)
            .or_else(|| self.aliases.get(key).and_then(|canon| self.keys.get(canon)))
    }

    /// Canonical key name for `key` (following `was` aliases).
    pub fn canonical_name<'a>(&'a self, key: &'a str) -> Option<&'a str> {
        self.resolve(key).map(|s| s.name.as_str())
    }

    pub fn keys(&self) -> &BTreeMap<String, KeySpec> {
        &self.keys
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Non-fatal `catalog::entry_error` warnings recorded during load.
    pub fn entry_warnings(&self) -> &[String] {
        &self.entry_warnings
    }

    /// Validate a candidate value against the catalog's 7-type schema and bounds.
    pub fn validate(&self, key: &str, value: &Value) -> Result<&KeySpec, CatalogError> {
        let spec = self
            .resolve(key)
            .ok_or_else(|| CatalogError::UnknownKey(key.to_string()))?;
        Self::validate_spec_value(spec, value)?;
        Ok(spec)
    }

    fn validate_spec_value(spec: &KeySpec, value: &Value) -> Result<(), CatalogError> {
        let err = |reason: String| CatalogError::InvalidValue {
            key: spec.name.clone(),
            reason,
        };
        let check_bounds = |f: f64, disp: &dyn std::fmt::Display| -> Result<(), CatalogError> {
            if let Some(min) = spec.min.filter(|&min| f < min) {
                return Err(err(format!("value {disp} < min {min}")));
            }
            if let Some(max) = spec.max.filter(|&max| f > max) {
                return Err(err(format!("value {disp} > max {max}")));
            }
            Ok(())
        };
        match spec.kind {
            SettingType::Bool => {
                if !value.is_boolean() {
                    return Err(err("expected boolean".into()));
                }
            }
            SettingType::Int => {
                let n = value.as_i64().ok_or_else(|| err("expected integer".into()))?;
                check_bounds(n as f64, &n)?;
            }
            SettingType::Number => {
                let f = value.as_f64().ok_or_else(|| err("expected number".into()))?;
                if !f.is_finite() {
                    return Err(err("number must be finite".into()));
                }
                check_bounds(f, &f)?;
            }
            SettingType::Text => {
                let s = value.as_str().ok_or_else(|| err("expected string".into()))?;
                if s.is_empty() && !spec.empty_ok && !spec.default.as_str().is_some_and(str::is_empty) {
                    return Err(err("empty string not allowed".into()));
                }
            }
            SettingType::Choice => {
                let s = value.as_str().ok_or_else(|| err("expected string choice".into()))?;
                if !spec.choices.is_empty() && !spec.choices.iter().any(|c| c == s) {
                    return Err(err(format!("choice `{s}` not in {:?}", spec.choices)));
                }
            }
            SettingType::Words => {
                let arr = value.as_array().ok_or_else(|| err("expected array of strings".into()))?;
                if arr.is_empty() && !spec.empty_ok && !spec.default.as_array().is_some_and(Vec::is_empty) {
                    return Err(err("empty words array not allowed".into()));
                }
                if !arr.iter().all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())) {
                    return Err(err("all words entries must be non-empty strings".into()));
                }
            }
            SettingType::Ranks => {
                let obj = value
                    .as_object()
                    .ok_or_else(|| err("expected object mapping label -> numeric rank".into()))?;
                if !obj.values().all(|v| v.as_f64().is_some_and(f64::is_finite)) {
                    return Err(err("all rank values must be finite numbers".into()));
                }
            }
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod fail_open_wave7_tests {
    use super::*;

    #[test]
    fn fail_open_wave7_catalog_load_dir_refuses_symlink() {
        let dir = std::env::temp_dir().join(format!("fleetd-store-cat-w7-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let defs = dir.join("defaults");
        fs::create_dir_all(&defs).unwrap();
        let out = dir.join("outside.json");
        fs::write(&out, r#"{"keys":{}}"#).unwrap();
        std::os::unix::fs::symlink(&out, defs.join("a.json")).unwrap();

        let res = SettingsCatalog::load_dir(&defs);
        let _ = fs::remove_dir_all(&dir);
        assert!(res.is_err(), "SettingsCatalog::load_dir must refuse symlink: {res:?}");
    }
}
