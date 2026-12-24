//! 4-layer settings overlay engine (`default -> culture -> host -> project`),
//! culture replacements block on `fleet.culture` & `authority`-bearing keys;
//! opted-in words may add to the shipped list. Reads only, `--until` expiry
//! included: the one writer is `settings::products_write`.

use crate::settings::{catalog, products::read_culture_settings_in, val};
use crate::settings_catalog::{CatalogError, KeySpec, SettingsCatalog, SettingType};
use crate::time;
use fleetd_infra::{crypto, settings_until};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Which layer supplied the effective setting value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SettingLayer {
    Default,
    Culture,
    Host,
    Project,
}

/// Resolved setting value with provenance and optional `--until` expiry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolvedSetting {
    pub key: String,
    pub value: Value,
    pub layer: SettingLayer,
    pub until: Option<String>,
    /// Specific provenance for a composite value, beyond its layer tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsError {
    Catalog(CatalogError),
    Invalid(String),
}

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Catalog(e) => write!(f, "{e}"),
            Self::Invalid(m) => write!(f, "invalid: {m}"),
        }
    }
}

impl std::error::Error for SettingsError {}

impl From<CatalogError> for SettingsError {
    fn from(value: CatalogError) -> Self {
        Self::Catalog(value)
    }
}

/// Lightweight direct readers used by `store_resolve` and `inject` without loading the full catalog.
/// They read through the read-once cache ([`settings_doc`]): the file body is read and parsed once
/// per stat signature, not once per call.
pub fn raw_setting_value(state_root: &Path, key: &str) -> Option<Value> {
    let doc = settings_doc(&state_root.join("settings.json"))?;
    resolve_map_key(&doc, key, time::now()).map(|(v, _)| v)
}

pub fn raw_setting_bool(state_root: &Path, key: &str) -> Option<bool> {
    raw_setting_value(state_root, key).and_then(|v| v.as_bool())
}

pub fn raw_setting_usize(state_root: &Path, key: &str) -> Option<usize> {
    raw_setting_value(state_root, key)
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
}

fn resolve_map_key(map: &Map<String, Value>, key: &str, now: f64) -> Option<(Value, Option<String>)> {
    let has_sidecar = map
        .get(settings_until::RECORDS)
        .and_then(Value::as_object)
        .is_some_and(|r| r.contains_key(key));
    if has_sidecar {
        let (val, until) = settings_until::view_key_with_until(map, key, now);
        return val.map(|v| (v, until));
    }
    let raw = map.get(key)?;
    unwrap_timed_value(raw, now)
}

/// A legacy inline timed wrapper `{ "value": <V>, "until"|"until_epoch": <T> }`, as [`unwrap_timed_value`] reads one.
fn inline_wrapper(raw: &Value) -> Option<&Map<String, Value>> {
    raw.as_object()
        .filter(|o| o.contains_key("value") && (o.contains_key("until") || o.contains_key("until_epoch")))
}

/// An inline wrapper's deadline: `until_epoch` first, then `until`, each through the shared `_settings_until` parser.
fn inline_until(obj: &Map<String, Value>) -> Option<f64> {
    ["until_epoch", "until"]
        .into_iter()
        .find_map(|k| obj.get(k).and_then(settings_until::parse_until_value))
}

/// The earliest instant strictly after `after` at which [`resolve_map_key`]'s answer over `map` can change with no
/// write to the file: a `_settings_until` record's deadline or a legacy inline wrapper's. A warm reader of a settings
/// file refills at this instant, so it never serves a timed value the cold read has already expired.
pub fn next_timed_change(map: &Map<String, Value>, after: f64) -> Option<f64> {
    let inline = map
        .values()
        .filter_map(|raw| inline_wrapper(raw).and_then(inline_until))
        .filter(|u| *u > after);
    settings_until::next_deadline(map, after).into_iter().chain(inline).reduce(f64::min)
}

/// Unwrap either a plain JSON value or a timed override `{ "value": <V>, "until": "<ISO>" }`.
/// Returns `None` if the override has expired at `now`.
fn unwrap_timed_value(raw: &Value, now: f64) -> Option<(Value, Option<String>)> {
    if let Some(obj) = inline_wrapper(raw) {
        let until_epoch = inline_until(obj);
        if until_epoch.is_some_and(|exp| now >= exp) {
            return None;
        }
        let until_str = obj
            .get("until")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| until_epoch.and_then(settings_until::format_until_iso));
        return Some((obj.get("value").cloned().unwrap_or(Value::Null), until_str));
    }
    Some((raw.clone(), None))
}

fn read_json_object(path: &Path) -> Map<String, Value> {
    settings_doc(path)
        .map(|doc| (*doc).clone())
        .unwrap_or_default()
}

// ---- settings.json read-once cache -------------------------------------------------
//
// `raw_setting_*` and `SettingsEngine::layers` used to re-read and re-parse `settings.json` on
// every call — three full reads per `inject` build, one per key per `get_many`. [`settings_doc`]
// reads a file once per stat signature and serves the parsed object until the file's
// (dev, ino, size, mtime, ctime) moves: a signature miss is a refresh, never a stale answer. The
// signature and the 2 s racy window are `settings::products`' own (`stat_sig`/`is_racy`, the law
// `read_file_shared` keeps), and only a clean parse of a JSON object is kept, so a torn or absent
// file answers exactly as the uncached read did.
//
// The cache is bounded per settings directory by `settings.read_once_budget_bytes`, read from the
// cached file's own overrides ([`doc_budget`], default [`READ_ONCE_BUDGET_DEFAULT`]; `0` reads
// fresh every call): a file larger than the budget, or a directory whose cached bytes would pass
// it, is not kept.

/// The settings key bounding one directory's read-once cache, in bytes.
pub const READ_ONCE_BUDGET_KEY: &str = "settings.read_once_budget_bytes";
/// The budget an undeclared `settings.read_once_budget_bytes` reads as.
pub const READ_ONCE_BUDGET_DEFAULT: usize = 1024 * 1024;

/// Process-wide caps on the settings read-once document cache and per-dir counters.
const DOC_CACHE_MAX_FILES: usize = 256;
const DOC_CACHE_MAX_DIRS: usize = 512;

struct DocEntry {
    sig: crate::settings::products::StatSig,
    len: u64,
    last_used: u64,
    doc: Arc<Map<String, Value>>,
}

#[derive(Default)]
struct DocCache {
    clock: u64,
    docs: HashMap<PathBuf, DocEntry>,
    per_dir: HashMap<PathBuf, (u64, u64, u64)>,
}

impl DocCache {
    fn record_dir_read(&mut self, dir: &Path, len: u64) {
        let tick = self.clock.wrapping_add(1);
        self.clock = tick;
        if self.per_dir.len() >= DOC_CACHE_MAX_DIRS && !self.per_dir.contains_key(dir) {
            let drop_n = (DOC_CACHE_MAX_DIRS / 4).max(1);
            let mut by_age: Vec<(u64, PathBuf)> = self
                .per_dir
                .iter()
                .map(|(k, &(_, _, u))| (u, k.clone()))
                .collect();
            by_age.sort_unstable_by_key(|(u, _)| *u);
            for (_, old_dir) in by_age.into_iter().take(drop_n) {
                self.per_dir.remove(&old_dir);
            }
        }
        let entry = self.per_dir.entry(dir.to_path_buf()).or_insert((0, 0, tick));
        entry.0 = entry.0.wrapping_add(1);
        entry.1 = entry.1.wrapping_add(len);
        entry.2 = tick;
    }
}

static DOC_CACHE: OnceLock<Mutex<DocCache>> = OnceLock::new();
static DOC_READS: AtomicU64 = AtomicU64::new(0);
static DOC_READ_BYTES: AtomicU64 = AtomicU64::new(0);

fn doc_cache() -> &'static Mutex<DocCache> {
    DOC_CACHE.get_or_init(Default::default)
}

/// Non-blocking heap census reading for the bounded settings_ops document cache.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    let Some(cache) = DOC_CACHE.get() else {
        return Vec::new();
    };
    vec![fleetd_infra::heap::Reading::new(
        "store.settings_ops.docs",
        "settings_ops.rs:DOC_CACHE",
        "DOC_CACHE_MAX_FILES",
    )
    .bound(DOC_CACHE_MAX_FILES)
    .read(cache, |r, held| {
        let bytes: u64 = held.docs.values().map(|e| e.len).sum();
        r.entries(held.docs.len()).bytes(bytes).estimate()
    })]
}

/// Process-wide `(file bodies read, bytes read)` through the settings read-once cache — the
/// ops read of what the cache saves.
pub fn settings_doc_read_stats() -> (u64, u64) {
    (
        DOC_READS.load(Ordering::Relaxed),
        DOC_READ_BYTES.load(Ordering::Relaxed),
    )
}

/// Per-directory `(file bodies read, bytes read)` for `<dir>/settings.json` through the settings
/// read-once cache, scoped to one settings directory without sibling interference.
pub fn settings_doc_read_stats_for(dir: &Path) -> (u64, u64) {
    doc_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .per_dir
        .get(dir)
        .map(|&(reads, bytes, _)| (reads, bytes))
        .unwrap_or((0, 0))
}

/// One fresh read+parse of a settings JSON object file; every body read counts in
/// [`settings_doc_read_stats`]. `None` on any of the uncached read's failure modes.
fn read_doc_fresh(path: &Path) -> Option<(Arc<Map<String, Value>>, u64)> {
    // fail-open-allow: the read-once cache refill keeps the uncached read's contract: a settings file that does not read
    // (absent, or a link or non-regular file read_regular refuses) is no document (raw_setting_* answer absent).
    let bytes = fleetd_infra::fs::read_regular(path).ok()?;
    let len = bytes.len() as u64;
    DOC_READS.fetch_add(1, Ordering::Relaxed);
    DOC_READ_BYTES.fetch_add(len, Ordering::Relaxed);
    if let Some(dir) = path.parent() {
        doc_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_dir_read(dir, len);
    }
    let text = String::from_utf8(bytes).ok()?;
    let doc = serde_json::from_str::<Value>(&text).ok()?;
    let map = doc.as_object()?.clone();
    Some((Arc::new(map), len))
}

/// The read-once byte budget one settings directory's cache holds, from the file's own
/// `settings.read_once_budget_bytes` override (a timed override unwraps first); `0` caches nothing.
fn doc_budget(doc: &Map<String, Value>) -> usize {
    // Through the `_settings_until` sidecar as every other key resolves (an expired `--until` override is gone), then
    // the legacy inline wrapper.
    resolve_map_key(doc, READ_ONCE_BUDGET_KEY, time::now())
        .and_then(|(v, _)| v.as_u64())
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(READ_ONCE_BUDGET_DEFAULT)
}

/// The parsed JSON object at `path`, read once per stat signature and refreshed when the file
/// changes. `None` when the file is absent, unreadable, not UTF-8, not JSON, or not a JSON object —
/// the same answer the uncached read gave.
pub(crate) fn settings_doc(path: &Path) -> Option<Arc<Map<String, Value>>> {
    let sig = match crate::settings::products::stat_sig(path) {
        Ok(sig) => sig,
        Err(_) => {
            doc_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .docs
                .remove(path);
            return read_doc_fresh(path).map(|(doc, _)| doc);
        }
    };
    let kept = {
        let mut cache = doc_cache().lock().unwrap_or_else(|e| e.into_inner());
        let tick = cache.clock.wrapping_add(1);
        cache.clock = tick;
        cache
            .docs
            .get_mut(path)
            .filter(|e| e.sig == sig && !crate::settings::products::is_racy(&e.sig))
            .map(|e| {
                e.last_used = tick;
                e.doc.clone()
            })
    };
    if let Some(doc) = kept {
        return Some(doc);
    }
    // A path this read does not cache drops what the cache held for it: a stale entry would answer the next read
    // whose signature happens to match, and holds its bytes against the directory's budget.
    let forget = || {
        doc_cache().lock().unwrap_or_else(|e| e.into_inner()).docs.remove(path);
    };
    let Some((doc, len)) = read_doc_fresh(path) else {
        forget();
        return None;
    };
    // Cache only a file that did not move under the read (products::read_file_shared's own check).
    if crate::settings::products::stat_sig(path).ok() != Some(sig) {
        forget();
        return Some(doc);
    }
    let budget = doc_budget(&doc);
    if budget == 0 || len as usize > budget {
        forget();
        return Some(doc);
    }
    let mut cache = doc_cache().lock().unwrap_or_else(|e| e.into_inner());
    let tick = cache.clock.wrapping_add(1);
    cache.clock = tick;
    if cache.docs.len() >= DOC_CACHE_MAX_FILES && !cache.docs.contains_key(path) {
        let drop_n = (DOC_CACHE_MAX_FILES / 4).max(1);
        let mut by_age: Vec<(u64, PathBuf)> = cache
            .docs
            .iter()
            .map(|(k, e)| (e.last_used, k.clone()))
            .collect();
        by_age.sort_unstable_by_key(|(u, _)| *u);
        for (_, old_path) in by_age.into_iter().take(drop_n) {
            cache.docs.remove(&old_path);
        }
    }
    cache.docs.insert(
        path.to_path_buf(),
        DocEntry {
            sig,
            len,
            last_used: tick,
            doc: doc.clone(),
        },
    );
    // Bound the settings directory's cached bytes by the budget its own file declares.
    let scope = path.parent().unwrap_or(path).to_path_buf();
    loop {
        let total: u64 = cache
            .docs
            .iter()
            .filter(|(p, _)| p.parent() == Some(scope.as_path()))
            .map(|(_, e)| e.len)
            .sum();
        if total <= budget as u64 {
            break;
        }
        let victim = cache
            .docs
            .keys()
            .find(|p| p.parent() == Some(scope.as_path()) && p.as_path() != path)
            .cloned();
        match victim {
            Some(v) => {
                cache.docs.remove(&v);
            }
            None => break,
        }
    }
    Some(doc)
}

/// Check whether a key is blocked from being set by the `culture` layer.
pub fn is_culture_blocked(spec: &KeySpec) -> bool {
    spec.name == "fleet.culture" || spec.authority.is_some()
}

/// The override maps one resolution reads; [`SettingsEngine::effective`] reads each file once for every key.
struct Layers {
    culture: Option<(String, Map<String, Value>)>,
    host: Map<String, Value>,
    project: Map<String, Value>,
}

/// Stateful 4-layer settings engine bound to `(state_root, catalog)`.
pub struct SettingsEngine {
    state_root: PathBuf,
    catalog: Arc<SettingsCatalog>,
    release_root: Option<PathBuf>,
}

impl SettingsEngine {
    pub fn new(state_root: impl Into<PathBuf>, catalog: impl Into<Arc<SettingsCatalog>>) -> Self {
        Self {
            state_root: state_root.into(),
            catalog: catalog.into(),
            release_root: None,
        }
    }

    pub fn with_release_root(mut self, release_root: Option<&Path>) -> Self { self.release_root = release_root.map(Path::to_path_buf); self }

    pub fn catalog(&self) -> &SettingsCatalog {
        &self.catalog
    }

    fn host_path(&self) -> PathBuf {
        self.state_root.join("settings.json")
    }

    fn project_path(&self, project: &str) -> PathBuf {
        self.state_root
            .parent()
            .unwrap_or(&self.state_root)
            .join(project)
            .join("settings.json")
    }

    fn culture(&self, host_map: &Map<String, Value>) -> Option<(String, Map<String, Value>)> {
        let name = match host_map.get("fleet.culture") {
            Some(raw) => catalog::select_culture_name(raw.as_str()),
            None => catalog::select_culture_name(self.catalog.resolve("fleet.culture")?.default.as_str()),
        };
        let doc = read_culture_settings_in(&self.state_root, name, self.release_root.as_deref())?;
        match val::to_serde(&doc) {
            Value::Object(map) => Some((name.to_owned(), map)),
            _ => None,
        }
    }

    fn resolve_spec(&self, key: &str) -> Result<&KeySpec, CatalogError> {
        self.catalog
            .resolve(key)
            .ok_or_else(|| CatalogError::UnknownKey(key.to_string()))
    }

    fn lookup_in_map(
        map: &Map<String, Value>,
        spec: &KeySpec,
        now: f64,
    ) -> Option<(Value, Option<String>)> {
        std::iter::once(spec.name.as_str())
            .chain(spec.was.iter().map(String::as_str))
            .find_map(|k| resolve_map_key(map, k, now))
    }

    fn validate_project(project: Option<&str>) -> Result<Option<&str>, SettingsError> {
        let Some(p) = project.filter(|p| !p.trim().is_empty()) else {
            return Ok(None);
        };
        if let Some(why) = crate::settings::products::check_project_name(p) {
            return Err(SettingsError::Invalid(why));
        }
        Ok(Some(p))
    }

    /// The override layers one resolution reads (culture, host, project), each file read once.
    fn layers(&self, project: Option<&str>) -> Layers {
        let host = read_json_object(&self.host_path());
        let culture = self.culture(&host);
        let project = project
            .filter(|p| !p.trim().is_empty() && crate::settings::products::check_project_name(p).is_none())
            .map(|p| read_json_object(&self.project_path(p)))
            .unwrap_or_default();
        Layers { culture, host, project }
    }

    /// Resolve a single key across the 4-layer overlay (`default -> culture -> host -> project`).
    pub fn get(
        &self,
        key: &str,
        project: Option<&str>,
        now: f64,
    ) -> Result<ResolvedSetting, SettingsError> {
        let project = Self::validate_project(project)?;
        let spec = self.resolve_spec(key)?;
        Ok(self.resolve_in(spec, &self.layers(project), now))
    }

    fn resolve_in(&self, spec: &KeySpec, layers: &Layers, now: f64) -> ResolvedSetting {
        let resolved = |value, layer, until, source| ResolvedSetting {
            key: spec.name.clone(),
            value,
            layer,
            until,
            source,
        };
        let valid = |value: &Value| self.catalog.validate(&spec.name, value).is_ok();
        let merge_keyed = |base: &Value, over: Value| -> Value {
            let strs = |v: &Value| v.as_array()?.iter().map(|w| w.as_str().map(str::to_string)).collect::<Option<Vec<_>>>();
            if spec.keyed {
                if let (Some(b), Some(o)) = (strs(base), strs(&over)) {
                    let merged = if spec.name == fleetd_infra::role_traits::KEY {
                        fleetd_infra::role_traits::merge_rows(&b, &o)
                    } else {
                        catalog::keyed_merge_words(&b, &o)
                    };
                    return Value::Array(merged.into_iter().map(Value::String).collect());
                }
            }
            over
        };

        // An override that does not validate is skipped.
        let mut base = resolved(spec.default.clone(), SettingLayer::Default, None, None);
        if let Some((name, culture)) = &layers.culture {
            if !is_culture_blocked(spec) {
                if let Some((value, until)) = Self::lookup_in_map(culture, spec, now) {
                    if valid(&value) {
                        base = resolved(value, SettingLayer::Culture, until, None);
                    }
                }
            }
            if base.layer == SettingLayer::Default
                && spec.name != "fleet.culture"
                && spec.culture_adds
                && spec.kind == SettingType::Words
            {
                let sum = (|| {
                    let words = culture.get("adds")?.get(&spec.name)?.as_array()?;
                    catalog::append_culture_words(spec.default.as_array()?, words, Value::as_str)
                })();
                if let Some(sum) = sum.map(Value::Array).filter(valid) {
                    base = resolved(sum, SettingLayer::Culture, None, Some(format!("culture {name} adds")));
                }
            }
        }

        for (map, layer) in [(&layers.project, SettingLayer::Project), (&layers.host, SettingLayer::Host)] {
            if let Some((raw, until)) = Self::lookup_in_map(map, spec, now) {
                let value = merge_keyed(&base.value, raw);
                if valid(&value) {
                    return resolved(value, layer, until, None);
                }
            }
        }

        base
    }

    /// Resolve multiple keys in one call; the override layers are read once for all of them.
    pub fn get_many(
        &self,
        keys: &[&str],
        project: Option<&str>,
        now: f64,
    ) -> Result<BTreeMap<String, ResolvedSetting>, SettingsError> {
        // The same project check get() makes (audit #16): a project name that escapes is refused, never read as none.
        let project = Self::validate_project(project)?;
        let layers = self.layers(project);
        let mut out = BTreeMap::new();
        for k in keys {
            let spec = self
                .catalog
                .resolve(k)
                .ok_or_else(|| CatalogError::UnknownKey(k.to_string()))?;
            let res = self.resolve_in(spec, &layers, now);
            out.insert(res.key.clone(), res);
        }
        Ok(out)
    }

    /// Snapshot of all effective values across the catalog.
    pub fn effective(&self, project: Option<&str>, now: f64) -> BTreeMap<String, ResolvedSetting> {
        let layers = self.layers(project);
        self.catalog
            .keys()
            .iter()
            .map(|(name, spec)| (name.clone(), self.resolve_in(spec, &layers, now)))
            .collect()
    }

    /// Deterministic version hash of the current effective settings snapshot.
    pub fn version(&self, project: Option<&str>, now: f64) -> String {
        let eff = self.effective(project, now);
        let bytes = fleetd_infra::json::encode(&eff).unwrap_or_default();
        crypto::sha256_hex(&bytes)
    }
}

#[cfg(test)]
mod audit16_tests {
    use super::*;
    use std::fs;

    #[test]
    fn audit16_settings_engine_rejects_project_path_traversal() {
        let outer = std::env::temp_dir().join(format!("g5settingsops-trav-{}", std::process::id()));
        let _ = fs::remove_dir_all(&outer);
        let global = outer.join("estate").join("_global");
        fs::create_dir_all(&global).unwrap();
        let escaped = outer.join("escaped");
        fs::create_dir_all(&escaped).unwrap();
        fs::write(escaped.join("settings.json"), r#"{"demo.n":99}"#).unwrap();

        let mut cat = SettingsCatalog::new();
        cat.load_json_str("test.json", r#"{"keys":{"demo.n":{"type":"int","default":1,"doc":"demo"}}}"#).unwrap();
        let got = SettingsEngine::new(&global, cat).get("demo.n", Some("../escaped"), 1000.0);
        let _ = fs::remove_dir_all(&outer);

        assert!(got.is_err(), "SettingsEngine::get must reject traversal project, got {got:?}");
    }
}

#[cfg(all(test, unix))]
mod fail_open_wave7_tests {
    use super::*;
    use std::fs;

    #[test]
    fn fail_open_wave7_settings_ops_refuses_symlinks() {
        let dir = std::env::temp_dir().join(format!("fleetd-store-ops-w7-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let out_s = dir.join("out_settings.json");
        fs::write(&out_s, r#"{"foo":"bar"}"#).unwrap();
        let sym_s = dir.join("settings.json");
        std::os::unix::fs::symlink(&out_s, &sym_s).unwrap();

        let raw = raw_setting_value(&dir, "foo");
        let map = read_json_object(&sym_s);


        let _ = fs::remove_dir_all(&dir);
        assert!(raw.is_none(), "raw_setting_value must refuse symlink: {raw:?}");
        assert!(map.is_empty(), "read_json_object must refuse symlink: {map:?}");
    }

    #[test]
    fn resident_doc_cache_per_dir_is_bounded_and_keeps_hot_dir() {
        let mut cache = DocCache::default();
        let hot = PathBuf::from("hot-dir");
        cache.record_dir_read(&hot, 42);
        for i in 0..600usize {
            let dir = PathBuf::from(format!("ephemeral-{i}"));
            cache.record_dir_read(&dir, 10);
            if i % 100 == 0 {
                cache.record_dir_read(&hot, 1);
            }
        }
        assert!(
            cache.per_dir.len() <= DOC_CACHE_MAX_DIRS,
            "per_dir leaked past {DOC_CACHE_MAX_DIRS}: {}",
            cache.per_dir.len()
        );
        assert!(
            cache.per_dir.contains_key(&hot),
            "recently touched hot dir must survive LRU eviction"
        );
    }
}
