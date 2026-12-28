//! The resident fold's cache is a strictly bounded, racy-clean process-wide LRU
//! (`MAX_FOLD_CACHE_ENTRIES`, `MAX_FOLD_CACHE_BYTES`, registered in `fleetd_infra::heap::register`
//! under `store.registry.fold_cache`). Every cached entry stores both source witnesses
//! (including symlink identity when a source is a file link) and the full `Resolutions`
//! dependency table, and serves only once both sources are past the 2-second racy window
//! (`fleetd_infra::time::unix_now_ns`) and every witness still matches unchanged. Any
//! source movement, edit, truncation, or dependency move immediately invalidates and
//! falls through to the fresh witness-checked merge.

use crate::store_jit::FileSig;
use fleetd_infra::crypto::sha1_hex;
use fleetd_infra::fs;
use fleetd_infra::pyjson::{loads_strict, PyJson};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use fleetd_infra::pyjson::truthy_opt as truthy;

const MAX_SOURCE_BYTES: u64 = 4 << 20;
pub(crate) const STAMP_SEP: char = '/';
pub(crate) const LEGACY_STAMP_SEP: char = '@';
const STAMP_HEX: usize = 8;
pub(crate) const AUTHORED_FIELDS: &[&str] = &[
    "edges", "notes", "aliases", "external", "retired", "adopt", "gate", "state", "said", "residency",
    "team", "credhome", "successor",
];
pub(crate) const NEVER_MIGRATED: &[&str] = &["gate", "state", "said", "residency", "team", "credhome"];
pub(crate) const ARCHIVED_AUTHORED_KEY: &str = "authored_fields";

#[derive(Debug)]
pub struct RegistryUnknown(pub String);

impl std::fmt::Display for RegistryUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RegistryUnknown {}


pub fn empty_registry() -> PyJson {
    PyJson::obj([("version", PyJson::int(1)), ("projects", PyJson::Object(Vec::new()))])
}

/// Why one strict layer read failed: a missing file is never an error (it reads as
/// [`empty_registry`]), everything else is. Each caller maps this into its own refusal type.
#[derive(Debug)]
pub struct LayerError(pub String);

impl std::fmt::Display for LayerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LayerError {}

/// `lay.projection_raw()` / `lay.authored_raw()`: `_checked_value(pk.read_json(path, EMPTY, strict=True))`.
pub fn read_layer(path: &Path) -> Result<PyJson, LayerError> {
    let io_err = |e: std::io::Error| LayerError(format!("{}: {e}", fleetd_infra::unit_census::io_class(&e)));
    let bytes = match fs::read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(empty_registry()),
        Err(e) => return Err(io_err(e)),
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|e| LayerError(format!("UnicodeDecodeError: {e}")))?;
    let doc = loads_strict(text)
        .ok_or_else(|| LayerError("ValueError: registry JSON is invalid or has duplicate keys".to_string()))?;
    checked_value(&doc).map_err(|e| LayerError(format!("ValueError: {e}")))?;
    Ok(doc)
}


/// The projection population as one stat-keyed snapshot: the document's `projects` object, or why
/// the projection could not be read. A snapshot is only ever served when the file's signature is
/// unchanged since it was read, so a rewrite is read fresh on the next call.
#[derive(Clone)]
pub struct Projection {
    projects: Arc<PyJson>,
}

impl Projection {
    /// The `projects` object of `<state_root>/registry.json`, as one stat-keyed snapshot. The path is
    /// read through [`fleetd_infra::fs::shared_target`], so a front's state root that carries the
    /// registry as a file link reads the file the link names. An absent, dangling, unreadable or
    /// malformed projection is [`ProjectionError`], never an empty population.
    pub fn read(state_root: &Path) -> Result<Projection, ProjectionError> {
        let named = state_root.join("registry.json");
        let reg = fs::shared_target(&named).map_err(|e| ProjectionError::absent(&e))?;
        let dangling = reg != named && std::fs::symlink_metadata(&reg).is_err();
        let meta = if dangling { std::fs::symlink_metadata(&named) } else { std::fs::symlink_metadata(&reg) };
        let Ok(meta) = meta else {
            // absent (or not a file): the consumer decides what an absent registry means.
            return Err(ProjectionError { kind: ProjectionFailure::Absent, why: "registry absent or not a file".to_string() });
        };
        if dangling || meta.file_type().is_symlink() || !meta.is_file() {
            return Err(ProjectionError {
                kind: ProjectionFailure::Unreadable,
                why: "registry path exists but cannot be opened (a dangling symlink)".to_string(),
            });
        }
        let sig = FileSig::of(reg.clone(), &meta);
        if let Some(hit) = projection_cache().lock().ok().and_then(|c| {
            c.get(&reg)
                .filter(|(old, _)| *old == sig)
                .map(|(_, doc)| Projection { projects: Arc::clone(doc) })
        }) {
            return Ok(hit);
        }
        let raw = fs::read_regular(&reg).map_err(|e| ProjectionError {
            kind: ProjectionFailure::Unreadable,
            why: format!("{}: {e}", fleetd_infra::unit_census::io_class(&e)),
        })?;
        let text = std::str::from_utf8(&raw).map_err(|e| ProjectionError {
            kind: ProjectionFailure::Unreadable,
            why: format!("UnicodeDecodeError: {e}"),
        })?;
        let doc = loads_strict(text).ok_or_else(|| ProjectionError {
            kind: ProjectionFailure::Malformed,
            why: "registry JSON is invalid or has duplicate keys".to_string(),
        })?;
        let Some(projects) = field_pairs(&doc, "projects") else {
            return Err(ProjectionError {
                kind: ProjectionFailure::Malformed,
                why: "projects is not an object".to_string(),
            });
        };
        for (name, rec) in projects {
            if !matches!(rec, PyJson::Object(_)) {
                return Err(ProjectionError {
                    kind: ProjectionFailure::Malformed,
                    why: format!("project {} is not an object", fleetd_infra::text::repr(name)),
                });
            }
        }
        let projects = PyJson::Object(projects.to_vec());
        // One open file is one coherent document; memoise it only under the signature it was read at,
        // so a concurrent rewrite is read next call. Bounded; over the bound the first key is evicted.
        if let Ok(mut cache) = projection_cache().lock() {
            cache.remove(&reg);
            while cache.len() >= MAX_PROJECTION_CACHE_ENTRIES {
                let Some(oldest) = cache.iter().next().map(|(k, _)| k.clone()) else { break };
                cache.remove(&oldest);
            }
            cache.insert(reg, (sig, Arc::new(projects.clone())));
        }
        Ok(Projection { projects: Arc::new(projects) })
    }

    /// The registered project records, in registry order: `(name, record)` pairs. This is the single
    /// place the projection population is read into typed pairs; callers map it into their own type.
    pub fn records(&self) -> Vec<(String, PyJson)> {
        match &*self.projects {
            PyJson::Object(pairs) => pairs.clone(),
            _ => Vec::new(),
        }
    }

    /// The registered project keys, sorted. `store_coverage::project_lenses` answers exactly this.
    pub fn keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self
            .records()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        keys.sort();
        keys
    }
}

/// How a projection failed to read: absent (the name is not there), unreadable (it is there but
/// cannot be opened), or malformed (it opened but is not a valid population). The consumer decides
/// what each means; the read never collapses one into an empty population.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectionFailure {
    Absent,
    Unreadable,
    Malformed,
}

/// Why the projection could not be read: never an empty population, the consumer decides what it means.
#[derive(Debug)]
pub struct ProjectionError {
    pub kind: ProjectionFailure,
    pub why: String,
}

impl ProjectionError {
    fn absent(e: &std::io::Error) -> ProjectionError {
        ProjectionError {
            kind: ProjectionFailure::Absent,
            why: format!("{}: {e}", fleetd_infra::unit_census::io_class(e)),
        }
    }
}

impl std::fmt::Display for ProjectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

impl std::error::Error for ProjectionError {}

/// The projection read cache's entry bound: one stat-keyed snapshot per registry path.
const MAX_PROJECTION_CACHE_ENTRIES: usize = 16;

/// Process-wide, stat-keyed: `(registry.json path) -> (FileSig, projects object)`. A `BTreeMap` keyed
/// by path so `remove`/`insert` are O(log n). A handful of registry paths share one process, so the
/// bound is never met in practice; over it the first key is evicted.
type ProjectionMap = BTreeMap<PathBuf, (FileSig, Arc<PyJson>)>;

static PROJECTION_CACHE: OnceLock<Mutex<ProjectionMap>> = OnceLock::new();

fn projection_cache() -> &'static Mutex<ProjectionMap> {
    PROJECTION_CACHE.get_or_init(|| Mutex::new(BTreeMap::new()))
}


type Pairs = Vec<(String, PyJson)>;

fn pairs(v: &PyJson) -> Option<&[(String, PyJson)]> {
    match v {
        PyJson::Object(p) => Some(p),
        _ => None,
    }
}

fn pairs_mut(v: &mut PyJson) -> Option<&mut Pairs> {
    match v {
        PyJson::Object(p) => Some(p),
        _ => None,
    }
}

fn field_pairs<'a>(v: &'a PyJson, key: &str) -> Option<&'a [(String, PyJson)]> {
    v.get(key).and_then(pairs)
}

fn field_str<'a>(v: &'a PyJson, key: &str) -> Option<&'a str> {
    v.get(key).and_then(PyJson::as_str)
}

fn is_object(v: &PyJson) -> bool {
    matches!(v, PyJson::Object(_))
}

fn nonempty_str(v: &PyJson) -> bool {
    matches!(v, PyJson::Str(s) if !s.is_empty())
}

fn all_nonempty_strs(v: &PyJson) -> bool {
    matches!(v, PyJson::Array(items) if items.iter().all(nonempty_str))
}

fn has_pair(p: &[(String, PyJson)], key: &str) -> bool {
    p.iter().any(|(k, _)| k == key)
}

fn pair_names(v: Option<&PyJson>) -> Vec<String> {
    v.and_then(pairs)
        .map(|p| p.iter().map(|(n, _)| n.clone()).collect())
        .unwrap_or_default()
}

/// `d.pop(key, None)`.
fn pop(v: &mut PyJson, key: &str) -> Option<PyJson> {
    let p = pairs_mut(v)?;
    let i = p.iter().position(|(k, _)| k == key)?;
    Some(p.remove(i).1)
}

fn get_mut<'a>(v: &'a mut PyJson, key: &str) -> Option<&'a mut PyJson> {
    pairs_mut(v)?.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// A document value as a route answer carries it.
pub fn to_json(v: &PyJson) -> serde_json::Value {
    use serde_json::Value;
    match v {
        PyJson::Null => Value::Null,
        PyJson::Bool(b) => Value::Bool(*b),
        PyJson::Int(d) => d
            .parse::<i64>()
            .map(Value::from)
            .or_else(|_| d.parse::<u64>().map(Value::from))
            .unwrap_or_else(|_| {
                d.parse::<f64>()
                    .ok()
                    .and_then(serde_json::Number::from_f64)
                    .map_or(Value::Null, Value::Number)
            }),
        PyJson::Float(f) => serde_json::Number::from_f64(*f).map_or(Value::Null, Value::Number),
        PyJson::Str(s) => Value::String(s.clone()),
        PyJson::Array(items) => Value::Array(items.iter().map(to_json).collect()),
        PyJson::Object(pairs) => {
            Value::Object(pairs.iter().map(|(k, v)| (k.clone(), to_json(v))).collect())
        }
    }
}

// ---------------------------------------------------------------- the population contract

pub fn name_is_malformed(name: Option<&str>) -> bool {
    name.is_none_or(|n| n.is_empty() || matches!(n, "." | "..") || n.contains(['/', '\\']))
}

/// The logical name a registry key carries: its stamped head when it is stamp-shaped under the current separator,
/// else the key itself. An operator binding's key is judged by this name
/// (`projectmap.Binding.__post_init__` uses `registryread._stamped_head(self.key) or self.key`).
pub fn logical_name(key: &str) -> &str {
    stamped_head(key, STAMP_SEP).unwrap_or(key)
}

/// `registry.read`'s key contract as `projectmap.Binding` applies it to an operator binding:
/// `reg_name_is_malformed(_reg_stamped_head(self.key) or self.key)`.
pub fn key_is_malformed(key: &str) -> bool {
    name_is_malformed(Some(logical_name(key)))
}

fn stamped_head(key: &str, sep: char) -> Option<&str> {
    let (head, tail) = key.rsplit_once(sep)?;
    (!head.is_empty() && is_lower_hex(tail, STAMP_HEX)).then_some(head)
}

pub(crate) fn stamped_key(name: &str, sep: char, path: Option<&str>) -> String {
    format!("{name}{sep}{}", &sha1_hex(path.unwrap_or("").as_bytes())[..STAMP_HEX])
}

fn stamp_keys(name: &str, path: Option<&str>) -> [String; 2] {
    [stamped_key(name, STAMP_SEP, path), stamped_key(name, LEGACY_STAMP_SEP, path)]
}

pub(crate) fn checked_value(value: &PyJson) -> Result<(), String> {
    let projects = field_pairs(value, "projects")
        .ok_or_else(|| "registry project population is malformed".to_string())?;
    checked_projects(projects)
}

fn checked_projects(projects: &[(String, PyJson)]) -> Result<(), String> {
    for (name, rec) in projects {
        // name_is_malformed(_stamped_head(name) or name): the LOGICAL name a
        // stamp-shaped key carries is what the name contract judges.
        if key_is_malformed(name) {
            return Err("registry project name is malformed".to_string());
        }
        if !is_object(rec) {
            return Err("registry project population is malformed".to_string());
        }
        if ["path", "name"].iter().any(|f| rec.get(f).is_some_and(|v| !nonempty_str(v))) {
            return Err("registry project identity is malformed".to_string());
        }
        if rec.get("cwds").is_some_and(|cwds| !all_nonempty_strs(cwds)) {
            return Err("registry project cwd population is malformed".to_string());
        }
        if let Some(scope) = rec.get("cv_scope") {
            if !is_object(scope) {
                return Err("registry project scope is malformed".to_string());
            }
            if scope.get("cwd_prefixes").is_some_and(|p| !all_nonempty_strs(p)) {
                return Err("registry project prefixes are malformed".to_string());
            }
        }
    }
    Ok(())
}

/// `_checked_value({"projects": {name: rec}})` — one record through the same contract.
fn checked_one(name: &str, rec: &PyJson) -> Result<(), String> {
    checked_projects(&[(name.to_string(), rec.clone())])
}

// ---------------------------------------------------------------- resolution witnesses

type Sig = (u64, u64, u32, u64, i128, i128);

fn full_ns(sec: i64, nsec: i64) -> i128 {
    i128::from(sec)
        .saturating_mul(1_000_000_000)
        .saturating_add(i128::from(nsec))
}

/// own-stamp: holds mode and nlink beside the identity
fn meta_sig(m: &std::fs::Metadata) -> Sig {
    (
        m.dev(),
        m.ino(),
        m.mode(),
        m.size(),
        full_ns(m.mtime(), m.mtime_nsec()),
        full_ns(m.ctime(), m.ctime_nsec()),
    )
}

/// A path as one read of the list found it: its signature, when it was made, and where it really lay.
#[derive(Clone)]
struct Seen {
    sig: Sig,
    made: Option<std::time::SystemTime>,
    real: Option<PathBuf>,
}

impl Seen {
    fn of(meta: &std::fs::Metadata, real: Option<PathBuf>) -> Seen {
        Seen { sig: meta_sig(meta), made: meta.created().ok(), real }
    }

    /// Does path still lead to it? A file made or removed in a folder moves only the folder's size and times. Then it
    /// is the same folder when its number, the time it was made and its real place are the same; that costs a walk of
    /// the path, so it is asked last.
    fn still(&self, path: &Path) -> bool {
        let Ok(meta) = std::fs::metadata(path) else { return false };
        let now = meta_sig(&meta);
        let same = |a: &Sig| (a.0, a.1, a.2);
        now == self.sig || meta.is_dir() && same(&now) == same(&self.sig) && meta.created().ok() == self.made && path.canonicalize().ok() == self.real
    }
}

#[derive(Clone, Default)]
pub struct Resolutions {
    deps: BTreeMap<PathBuf, Option<Seen>>,
}

impl Resolutions {
    /// Re-stat every consulted path; any move since the merge is a changed source.
    fn unchanged(&self) -> bool {
        self.deps.iter().all(|(path, was)| was.as_ref().map_or_else(|| std::fs::metadata(path).is_err(), |w| w.still(path)))
    }
}

fn resolved(path: &str, deps: &mut Resolutions) -> Option<String> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return None;
    }
    let meta = std::fs::metadata(p).ok();
    let real = p.canonicalize().ok();
    deps.deps.insert(p.to_path_buf(), meta.map(|m| Seen::of(&m, real.clone())));
    real.map(|c| c.to_string_lossy().into_owned())
}

pub(crate) fn same_location(one: Option<&str>, other: Option<&str>, deps: &mut Resolutions) -> bool {
    let (Some(one), Some(other)) = (one, other) else { return false };
    if one.is_empty() || other.is_empty() {
        return false;
    }
    if rstrip_sep(one) == rstrip_sep(other) {
        return true;
    }
    matches!((resolved(one, deps), resolved(other, deps)), (Some(a), Some(b)) if rstrip_sep(&a) == rstrip_sep(&b))
}

/// `str.rstrip(os.sep)` — every trailing separator, not one.
fn rstrip_sep(s: &str) -> &str {
    s.trim_end_matches('/')
}

// ---------------------------------------------------------------- the authored-layer validators

pub(crate) fn proven_legacy_stamps(auth: &PyJson) -> BTreeMap<String, (String, String)> {
    let mut out = BTreeMap::new();
    let mut offer = |name: &str, path: Option<&str>| {
        if let Some(p) = path.filter(|p| !name.is_empty() && !p.is_empty()) {
            out.entry(stamped_key(name, LEGACY_STAMP_SEP, Some(p)))
                .or_insert_with(|| (name.to_string(), p.to_string()));
        }
    };
    for (name, binding) in field_pairs(auth, "project_bindings").into_iter().flatten() {
        offer(name, field_str(binding, "path"));
        for (path, _) in field_pairs(binding, "locations").into_iter().flatten() {
            offer(name, Some(path));
        }
        if let Some(PyJson::Array(transitions)) = binding.get("transitions") {
            for event in transitions.iter().filter(|e| is_object(e)) {
                offer(name, field_str(event, "from"));
                offer(name, field_str(event, "to"));
            }
        }
    }
    for (name, row) in field_pairs(auth, "forgotten_projects").into_iter().flatten() {
        offer(name, row.get("record").and_then(|r| field_str(r, "path")));
    }
    out
}

fn same_authority_record(first: &PyJson, second: &PyJson, deps: &mut Resolutions) -> bool {
    let (Some(p1), Some(p2)) = (pairs(first), pairs(second)) else { return false };
    if !same_location(field_str(first, "path"), field_str(second, "path"), deps) {
        return false;
    }
    let keys: BTreeSet<&str> = p1
        .iter()
        .chain(p2)
        .map(|(k, _)| k.as_str())
        .filter(|&k| k != "path")
        .collect();
    keys.into_iter().all(|field| first.get(field) == second.get(field))
}

fn authority_keys(
    entries: &PyJson,
    name: &str,
    path: Option<&str>,
    proven: &BTreeMap<String, (String, String)>,
    deps: &mut Resolutions,
) -> Vec<String> {
    let mut found = Vec::new();
    if entries.get(name).is_some_and(|e| {
        is_object(e) && (!truthy(e.get("path")) || same_location(field_str(e, "path"), path, deps))
    }) {
        found.push(name.to_string());
    }
    let stamped = stamped_key(name, STAMP_SEP, path);
    if entries.get(&stamped).is_some_and(|e| is_object(e) && same_location(field_str(e, "path"), path, deps)) {
        found.push(stamped);
    }
    let legacy = stamped_key(name, LEGACY_STAMP_SEP, path);
    if entries.get(&legacy).is_some_and(|e| {
        is_object(e)
            && proven.get(&legacy).is_some_and(|(n, p)| n.as_str() == name && Some(p.as_str()) == path)
            && same_location(field_str(e, "path"), path, deps)
    }) {
        found.push(legacy);
    }
    found
}

fn authority_key(
    entries: &PyJson,
    name: &str,
    path: Option<&str>,
    proven: &BTreeMap<String, (String, String)>,
    deps: &mut Resolutions,
) -> Result<Option<String>, String> {
    let found = authority_keys(entries, name, path, proven, deps);
    if found.len() > 1 {
        let head = entries.get(&found[0]).unwrap_or(&PyJson::Null);
        let all_same = found[1..]
            .iter()
            .all(|k| same_authority_record(head, entries.get(k).unwrap_or(&PyJson::Null), deps));
        if !all_same {
            let shown = path.unwrap_or("");
            let listed = found.iter().map(|k| format!("'{k}'")).collect::<Vec<_>>().join(" and ");
            return Err(format!(
                "authored entries {listed} record DIFFERENT declarations for project {name} at {shown}; \
                 one (project, location) holds exactly one record, so which of them is the \
                 authority is ambiguous — remove the duplicate"
            ));
        }
    }
    Ok(found.into_iter().next())
}

pub(crate) fn authority_record<'a>(
    auth: &'a PyJson,
    name: &str,
    path: Option<&str>,
    deps: &mut Resolutions,
) -> Result<(Option<String>, Option<&'a PyJson>), String> {
    // `auth.get("projects", {})`: absent is the empty population — no key can
    // match it, so (None, None) without a resolver pass; present non-dict errs.
    let Some(entries) = auth.get("projects") else { return Ok((None, None)) };
    if !is_object(entries) {
        return Err("authored project population is malformed".to_string());
    }
    let proven = proven_legacy_stamps(auth);
    Ok(match authority_key(entries, name, path, &proven, deps)? {
        Some(key) => {
            let entry = entries.get(&key);
            (Some(key), entry)
        }
        None => (None, None),
    })
}

// ---------------------------------------------------------------- forgotten / bindings / merge

pub(crate) fn forgotten(auth: &PyJson) -> Result<(), String> {
    let Some(entries) = auth.get("forgotten_projects") else { return Ok(()) };
    let entries = pairs(entries).ok_or_else(|| "forgotten project population is malformed".to_string())?;
    for (name, row) in entries {
        if name_is_malformed(Some(name)) || !is_object(row) {
            return Err("forgotten project identity is malformed".to_string());
        }
        let Some(rec) = row.get("record").filter(|r| {
            is_object(r)
                && field_str(r, "name") == Some(name.as_str())
                && r.get("path").is_some_and(nonempty_str)
        }) else {
            return Err("forgotten project archive is malformed".to_string());
        };
        if let Some(marks) = row.get(ARCHIVED_AUTHORED_KEY) {
            let mut seen = BTreeSet::new();
            let ok = matches!(marks, PyJson::Array(items) if items.iter().all(|m| {
                m.as_str().is_some_and(|f| {
                    NEVER_MIGRATED.contains(&f)
                        && rec.get(f).is_some_and(|v| *v != PyJson::Null)
                        && seen.insert(f)
                })
            }));
            if !ok {
                return Err("forgotten project provenance is malformed".to_string());
            }
        }
        checked_one(name, rec)?;
    }
    Ok(())
}

fn binding_record(name: &str, path: &str, rec: &PyJson) -> Result<(), String> {
    // os.path.normpath(path) == path: absolute, every segment after the root
    // non-empty and not "."/"..", no doubled separator, no trailing separator
    // ("/" itself excepted).
    let norm_ok = Path::new(path).is_absolute()
        && (path == "/"
            || (!path.ends_with('/')
                && path[1..].split('/').all(|s| !s.is_empty() && !matches!(s, "." | ".."))));
    let rec_ok = is_object(rec)
        && field_str(rec, "name") == Some(name)
        && field_str(rec, "path") == Some(path);
    if !norm_ok || !rec_ok {
        return Err("project binding record stamp is malformed".to_string());
    }
    checked_one(name, rec)
}

pub(crate) fn bindings(auth: &PyJson) -> Result<(), String> {
    let Some(bindings) = auth.get("project_bindings") else { return Ok(()) };
    let bindings = pairs(bindings).ok_or_else(|| "project binding population is malformed".to_string())?;
    for (name, binding) in bindings {
        if !is_object(binding) {
            return Err("project binding is malformed".to_string());
        }
        let (Some(locations), Some(PyJson::Array(transitions))) =
            (field_pairs(binding, "locations"), binding.get("transitions"))
        else {
            return Err("project binding history is malformed".to_string());
        };
        if transitions.is_empty() {
            return Err("project binding history is malformed".to_string());
        }
        for (path, rec) in locations {
            binding_record(name, path, rec)?;
        }
        let mut previous: Option<&str> = None;
        let mut generations = BTreeSet::new();
        for event in transitions {
            if !is_object(event) || !matches!(field_str(event, "action"), Some("repoint" | "undo")) {
                return Err("project binding transition is malformed".to_string());
            }
            let (Some(source), Some(target)) = (field_str(event, "from"), field_str(event, "to")) else {
                return Err("project binding chain is malformed".to_string());
            };
            if source == target
                || !has_pair(locations, source)
                || !has_pair(locations, target)
                || previous.is_some_and(|p| source != p)
            {
                return Err("project binding chain is malformed".to_string());
            }
            let Some(generation) = field_str(event, "generation").filter(|g| is_lower_hex(g, 32)) else {
                return Err("project binding generation is malformed".to_string());
            };
            if !generations.insert(generation) {
                return Err("project binding generation is malformed".to_string());
            }
            // `_binding_record(name, source, event.get("record"))` — an absent
            // record is the stamp check's own refusal, not the chain's.
            binding_record(name, source, event.get("record").unwrap_or(&PyJson::Null))?;
            previous = Some(target);
        }
        if field_str(binding, "generation") != transitions.last().and_then(|e| field_str(e, "generation")) {
            return Err("project binding generation disagrees with history".to_string());
        }
        if field_str(binding, "path") != previous {
            return Err("project binding current path disagrees with history".to_string());
        }
    }
    Ok(())
}

fn binding_reservations(bindings_val: &PyJson) -> Result<BTreeMap<String, String>, String> {
    let mut reserved: BTreeMap<String, String> = BTreeMap::new();
    for (name, binding) in pairs(bindings_val).into_iter().flatten() {
        for (path, _) in field_pairs(binding, "locations").into_iter().flatten() {
            if reserved.get(path).is_some_and(|owner| owner != name) {
                return Err("project bindings reserve the same location".to_string());
            }
            reserved.insert(path.clone(), name.clone());
        }
    }
    Ok(reserved)
}

pub(crate) fn apply_bindings(
    projects: &mut PyJson,
    auth: &PyJson,
    deps: &mut Resolutions,
) -> Result<(), String> {
    bindings(auth)?;
    forgotten(auth)?;
    let empty = PyJson::Object(Vec::new());
    let bindings_val = auth.get("project_bindings").unwrap_or(&empty);
    let reserved = binding_reservations(bindings_val)?;
    if pairs(bindings_val).is_none_or(|b| b.is_empty()) {
        return Ok(());
    }
    // `_checked_value({"projects": projects})`.
    let population = pairs(projects)
        .ok_or_else(|| "registry project population is malformed".to_string())?;
    checked_projects(population)?;
    let in_binding_locs = |name: &str, path: Option<&str>| {
        path.is_some_and(|p| {
            bindings_val
                .get(name)
                .and_then(|b| field_pairs(b, "locations"))
                .is_some_and(|l| has_pair(l, p))
        })
    };
    // forgotten-vs-binding and projection-vs-binding conflicts.
    for (name, row) in field_pairs(auth, "forgotten_projects").into_iter().flatten() {
        let path = row.get("record").and_then(|r| field_str(r, "path")).unwrap_or("");
        let binding_path = bindings_val.get(name).and_then(|b| field_str(b, "path"));
        if reserved.get(path).is_some_and(|owner| owner != name)
            || (bindings_val.get(name).is_some() && binding_path != Some(path))
        {
            return Err("forgotten archive conflicts with project binding".to_string());
        }
    }
    // The projection side of the same law.
    for (name, rec) in population {
        let path = field_str(rec, "path");
        if path.is_some_and(|p| reserved.get(p).is_some_and(|o| o != name))
            || (bindings_val.get(name).is_some() && !in_binding_locs(name, path))
        {
            return Err("projection conflicts with project binding".to_string());
        }
    }
    // Authored entries vs reservations and bindings. `auth.get("projects", {})`
    // — absent is empty, a present non-dict is no answer at all.
    if let Some(auth_projects_val) = auth.get("projects") {
        let auth_projects = pairs(auth_projects_val)
            .ok_or_else(|| "authored project population is malformed".to_string())?;
        for (name, entry) in auth_projects {
            let path = field_str(entry, "path");
            if let Some((p, owner)) = path.and_then(|p| reserved.get(p).map(|o| (p, o))) {
                if name != owner && !stamp_keys(owner, Some(p)).contains(name) {
                    return Err("authored entry conflicts with project binding".to_string());
                }
            }
            if bindings_val.get(name).is_some() && !in_binding_locs(name, path) {
                return Err("authored name conflicts with project binding".to_string());
            }
        }
    }
    // Imported aliases can collide without equal path strings: resolve the
    // reserved locations once and refuse a physical alias held by another name.
    let mut resolved_locs: BTreeMap<&str, Option<String>> = BTreeMap::new();
    let mut physical_owners: BTreeMap<String, &str> = BTreeMap::new();
    for (location, owner) in &reserved {
        let physical = resolved(location, deps);
        if let Some(phys) = &physical {
            if physical_owners.get(phys).is_some_and(|other| *other != owner.as_str()) {
                return Err("project bindings reserve aliased locations".to_string());
            }
            physical_owners.insert(phys.clone(), owner);
        }
        resolved_locs.insert(location, physical);
    }
    let candidates = population
        .iter()
        .map(|(n, r)| (n.as_str(), field_str(r, "path")))
        .chain(
            field_pairs(auth, "forgotten_projects")
                .into_iter()
                .flatten()
                .map(|(n, r)| (n.as_str(), r.get("record").and_then(|rec| field_str(rec, "path")))),
        )
        .chain(
            field_pairs(auth, "projects")
                .into_iter()
                .flatten()
                .map(|(n, e)| (n.as_str(), field_str(e, "path"))),
        );
    for (name, path) in candidates {
        let Some(path) = path.filter(|p| !p.is_empty()) else { continue };
        let Some(actual) = resolved(path, deps) else { continue };
        for (location, physical) in &resolved_locs {
            let owner = &reserved[*location];
            if physical.as_deref() == Some(actual.as_str())
                && name != owner.as_str()
                && !stamp_keys(owner, Some(path)).iter().any(|k| k == name)
            {
                return Err("project alias conflicts with reserved binding location".to_string());
            }
        }
    }
    // Each binding's current record: projection path+generation must match, else
    // the archived location record stands; then the authored stamp must exist.
    for (name, binding) in pairs(bindings_val).into_iter().flatten() {
        let path = field_str(binding, "path").unwrap_or("");
        let generation = field_str(binding, "generation").unwrap_or("");
        let proj_rec = projects.get(name);
        let mut rec = if proj_rec.and_then(|r| field_str(r, "path")) != Some(path)
            || proj_rec.and_then(|r| field_str(r, "_binding_generation")) != Some(generation)
        {
            binding
                .get("locations")
                .and_then(|l| l.get(path))
                .cloned()
                .ok_or_else(|| "project binding history is malformed".to_string())?
        } else {
            proj_rec.cloned().unwrap_or(PyJson::Null)
        };
        let (_key, current_authored) = authority_record(auth, name, Some(path), deps)?;
        if current_authored.and_then(|e| field_str(e, "path")) != Some(path) {
            return Err("project binding has no matching authored path stamp".to_string());
        }
        for key in AUTHORED_FIELDS {
            pop(&mut rec, key);
        }
        rec.set("name", PyJson::str(name));
        rec.set("path", PyJson::str(path));
        rec.set("_binding_generation", PyJson::str(generation));
        projects.set(name, rec);
    }
    Ok(())
}

pub(crate) fn merge_in_place(
    reg: &mut PyJson,
    auth: &mut PyJson,
    deps: &mut Resolutions,
) -> Result<(), String> {
    if reg.get("projects").is_none() {
        reg.set("projects", PyJson::Object(Vec::new()));
    }
    apply_bindings(get_mut(reg, "projects").expect("projects ensured"), auth, deps)?;
    if auth.get("projects").is_none() {
        auth.set("projects", PyJson::Object(Vec::new()));
    }
    forgotten(auth)?;
    // The mixed-era migration, in memory only (persist is never True here;
    // `pending` is `moved and not strict` and strict is always True on this
    // read path, so it is not computed).
    let project_names = pair_names(reg.get("projects"));
    for name in &project_names {
        let Some(rec_snap) = reg.get("projects").and_then(|p| p.get(name)).cloned() else {
            continue;
        };
        // NEVER_MIGRATED_FIELDS is excluded here and nowhere else.
        let found: Vec<&str> = AUTHORED_FIELDS
            .iter()
            .copied()
            .filter(|k| rec_snap.get(k).is_some() && !NEVER_MIGRATED.contains(k))
            .collect();
        if found.is_empty() {
            continue;
        }
        let rec_path = field_str(&rec_snap, "path");
        let (key, entry) = authority_record(auth, name, rec_path, deps)?;
        let entry_key = match entry {
            Some(_) => key.expect("entry implies key"),
            None => {
                let auth_projects = field_pairs(auth, "projects")
                    .ok_or_else(|| "authored project population is malformed".to_string())?;
                if has_pair(auth_projects, name) {
                    continue;
                }
                name.clone()
            }
        };
        // Mutable phase: rec loses each found key; the authored entry gains it
        // only where absent — `entry.setdefault(k, rec.pop(k))`.
        let rec_slot = get_mut(reg, "projects")
            .and_then(|p| get_mut(p, name))
            .ok_or_else(|| "registry project population is malformed".to_string())?;
        let entries_obj = get_mut(auth, "projects")
            .filter(|v| is_object(v))
            .ok_or_else(|| "authored project population is malformed".to_string())?;
        if entries_obj.get(&entry_key).is_none() {
            entries_obj.set(&entry_key, PyJson::obj([("path", PyJson::str(rec_path.unwrap_or("")))]));
        }
        let entry_slot = get_mut(entries_obj, &entry_key)
            .ok_or_else(|| "authored project population is malformed".to_string())?;
        for k in found {
            let value = pop(rec_slot, k).unwrap_or(PyJson::Null);
            if entry_slot.get(k).is_none() {
                entry_slot.set(k, value);
            }
        }
    }
    // Second pass: merged records get the authored fields (authored wins).
    for name in &project_names {
        let rec_path = reg
            .get("projects")
            .and_then(|p| p.get(name))
            .and_then(|r| field_str(r, "path"))
            .map(str::to_string);
        let (_key, entry) = authority_record(auth, name, rec_path.as_deref(), deps)?;
        let Some(entry) = entry else { continue };
        let updates: Vec<(&str, PyJson)> = AUTHORED_FIELDS
            .iter()
            .copied()
            .filter_map(|k| entry.get(k).map(|v| (k, v.clone())))
            .collect();
        if let Some(slot) = get_mut(reg, "projects").and_then(|p| get_mut(p, name)) {
            for (k, v) in updates {
                slot.set(k, v);
            }
        }
    }
    // External anchors outlive a projection wipe. `bindings` here is the same
    // validated `auth["project_bindings"]` `_apply_bindings` returned.
    let reserved = binding_reservations(auth.get("project_bindings").unwrap_or(&PyJson::Null))?;
    let auth_names = match auth.get("projects") {
        None => Vec::new(),
        Some(v) => pairs(v)
            .ok_or_else(|| "authored project population is malformed".to_string())?
            .iter()
            .map(|(n, _)| n.clone())
            .collect(),
    };
    for name in auth_names {
        let entry = auth.get("projects").and_then(|p| p.get(&name)).unwrap_or(&PyJson::Null);
        let entry_path = field_str(entry, "path");
        if reg.get("projects").and_then(|p| p.get(&name)).is_some()
            || entry_path.is_some_and(|p| reserved.contains_key(p))
            || !truthy(entry.get("external"))
        {
            continue;
        }
        let mut rec = PyJson::obj([
            ("name", PyJson::str(&name)),
            ("path", PyJson::str(entry_path.unwrap_or(""))),
            ("kind", PyJson::str("external")),
            ("status", PyJson::str("external")),
            ("sessions", PyJson::Object(Vec::new())),
            ("last_seen", PyJson::Null),
        ]);
        for k in AUTHORED_FIELDS {
            if let Some(v) = entry.get(k) {
                rec.set(k, v.clone());
            }
        }
        get_mut(reg, "projects").unwrap().set(&name, rec);
    }
    // Forgotten archives remove the projection row at the same path.
    for (name, row) in field_pairs(auth, "forgotten_projects").into_iter().flatten() {
        let path = row.get("record").and_then(|r| field_str(r, "path"));
        let same = reg.get("projects").and_then(|p| p.get(name)).and_then(|r| field_str(r, "path")) == path;
        if !same {
            continue;
        }
        if let Some(p) = get_mut(reg, "projects").and_then(pairs_mut) {
            p.retain(|(k, _)| k != name);
        }
    }
    Ok(())
}

pub fn merge(reg: &PyJson, auth: &PyJson) -> Result<PyJson, String> {
    checked_value(reg)?;
    checked_value(auth)?;
    let (mut reg, mut auth) = (reg.clone(), auth.clone());
    merge_in_place(&mut reg, &mut auth, &mut Resolutions::default())?;
    Ok(reg)
}

pub fn authored_entry<'a>(auth: &'a PyJson, name: &str, path: Option<&str>) -> Result<Option<&'a PyJson>, String> {
    authority_record(auth, name, path, &mut Resolutions::default()).map(|(_, entry)| entry)
}

// ---------------------------------------------------------------- bounded fold cache

const MAX_FOLD_CACHE_ENTRIES: usize = 16;
const MAX_FOLD_CACHE_BYTES: usize = 8 * 1024 * 1024;
const RACY_WINDOW_NS: i128 = 2_000_000_000;

type AuthoredRow = (String, PyJson, Option<PyJson>);

#[derive(Clone, Copy, PartialEq, Eq)]
struct SourceWitness {
    target: Sig,
    link: Option<Sig>,
    is_regular: bool,
}

impl SourceWitness {
    fn settled(self, now_ns: i128) -> bool {
        let ok_sig = |s: Sig| {
            let latest = s.4.max(s.5);
            latest <= now_ns && now_ns.saturating_sub(latest) >= RACY_WINDOW_NS
        };
        self.is_regular && ok_sig(self.target) && self.link.is_none_or(ok_sig)
    }
}

struct CachedAuthored {
    deps: Resolutions,
    rows: Arc<Vec<AuthoredRow>>,
    approx_bytes: usize,
}

struct CachedFold {
    tick: u64,
    sources: [SourceWitness; 2],
    fold_deps: Resolutions,
    projects: Arc<PyJson>,
    authored: Option<CachedAuthored>,
    base_bytes: usize,
    approx_bytes: usize,
}

#[derive(Default)]
struct FoldCache {
    tick: u64,
    bytes: usize,
    entries: BTreeMap<(PathBuf, PathBuf), CachedFold>,
}

impl FoldCache {
    fn remove_key(&mut self, key: &(PathBuf, PathBuf)) {
        if let Some(old) = self.entries.remove(key) {
            self.bytes = self.bytes.saturating_sub(old.approx_bytes);
        }
    }

    fn evict_for(&mut self, key: &(PathBuf, PathBuf), needed: usize) {
        while self.entries.len() >= MAX_FOLD_CACHE_ENTRIES
            || self.bytes.saturating_add(needed) > MAX_FOLD_CACHE_BYTES
        {
            let Some(oldest) = self
                .entries
                .iter()
                .filter(|(k, _)| *k != key)
                .min_by_key(|(_, e)| e.tick)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove_key(&oldest);
        }
    }

    fn insert(
        &mut self,
        key: (PathBuf, PathBuf),
        sources: [SourceWitness; 2],
        fold_deps: Resolutions,
        projects: Arc<PyJson>,
        authored: Option<CachedAuthored>,
    ) {
        let key_bytes = key.0.as_os_str().len().saturating_add(key.1.as_os_str().len());
        let base_bytes = key_bytes
            .saturating_add(estimate_pyjson_bytes(&projects))
            .saturating_add(estimate_deps_bytes(&fold_deps))
            .saturating_add(128);
        let authored_bytes = authored.as_ref().map_or(0, |a| a.approx_bytes);
        let approx_bytes = base_bytes.saturating_add(authored_bytes);
        if approx_bytes > MAX_FOLD_CACHE_BYTES {
            self.remove_key(&key);
            return;
        }
        self.remove_key(&key);
        self.evict_for(&key, approx_bytes);
        if self.bytes.saturating_add(approx_bytes) > MAX_FOLD_CACHE_BYTES {
            return;
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.bytes = self.bytes.saturating_add(approx_bytes);
        self.entries.insert(
            key,
            CachedFold {
                tick,
                sources,
                fold_deps,
                projects,
                authored,
                base_bytes,
                approx_bytes,
            },
        );
    }

    fn attach_authored(
        &mut self,
        key: &(PathBuf, PathBuf),
        sources: [SourceWitness; 2],
        authored: CachedAuthored,
    ) {
        let Some(existing_base) = self
            .entries
            .get(key)
            .filter(|e| e.sources == sources)
            .map(|e| e.base_bytes)
        else {
            return;
        };
        let new_total = existing_base.saturating_add(authored.approx_bytes);
        if new_total > MAX_FOLD_CACHE_BYTES {
            return;
        }
        let old_total = self.entries.get(key).map_or(0, |e| e.approx_bytes);
        let delta = new_total.saturating_sub(old_total);
        self.evict_for(key, delta);
        if let Some(entry) = self.entries.get_mut(key).filter(|e| e.sources == sources) {
            if self.bytes.saturating_sub(entry.approx_bytes).saturating_add(new_total)
                <= MAX_FOLD_CACHE_BYTES
            {
                self.bytes = self
                    .bytes
                    .saturating_sub(entry.approx_bytes)
                    .saturating_add(new_total);
                self.tick = self.tick.wrapping_add(1);
                entry.tick = self.tick;
                entry.approx_bytes = new_total;
                entry.authored = Some(authored);
            }
        }
    }
}

static FOLD_CACHE: OnceLock<Mutex<FoldCache>> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static TEST_NOW_OFFSET_NS: std::cell::Cell<i128> = const { std::cell::Cell::new(0) };
    static TEST_FOLD_CACHE_MISSES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn now_ns() -> Option<i128> {
    let base = fleetd_infra::time::unix_now_ns()?;
    #[cfg(test)]
    {
        Some(base.saturating_add(TEST_NOW_OFFSET_NS.with(std::cell::Cell::get)))
    }
    #[cfg(not(test))]
    {
        Some(base)
    }
}

fn fold_cache() -> &'static Mutex<FoldCache> {
    FOLD_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![fold_cache_census()]));
        Mutex::new(FoldCache::default())
    })
}

/// Heap-census reading for `registry_read.rs:FOLD_CACHE` (reported via `fleetd_infra::heap::registered`).
fn fold_cache_census() -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::Reading;
    let r = Reading::new(
        "store.registry.fold_cache",
        "registry_read.rs:FOLD_CACHE",
        "MAX_FOLD_CACHE_ENTRIES / MAX_FOLD_CACHE_BYTES",
    )
    .bound(MAX_FOLD_CACHE_ENTRIES)
    .bound_bytes(MAX_FOLD_CACHE_BYTES as u64);
    let Some(cache) = FOLD_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(cache, |r, st| r.entries(st.entries.len()).bytes(st.bytes as u64))
}

fn estimate_pyjson_bytes(root: &PyJson) -> usize {
    let mut total = std::mem::size_of::<PyJson>();
    let mut stack = vec![root];
    while let Some(v) = stack.pop() {
        match v {
            PyJson::Null | PyJson::Bool(_) | PyJson::Float(_) => {}
            PyJson::Int(s) | PyJson::Str(s) => {
                total = total.saturating_add(s.capacity());
            }
            PyJson::Array(items) => {
                total = total.saturating_add(items.capacity() * std::mem::size_of::<PyJson>());
                for item in items {
                    stack.push(item);
                }
            }
            PyJson::Object(entries) => {
                total = total
                    .saturating_add(entries.capacity() * std::mem::size_of::<(String, PyJson)>());
                for (k, val) in entries {
                    total = total.saturating_add(k.capacity());
                    stack.push(val);
                }
            }
        }
    }
    total
}

fn estimate_deps_bytes(deps: &Resolutions) -> usize {
    deps.deps
        .keys()
        .map(|p| p.as_os_str().len().saturating_add(p.as_os_str().len()).saturating_add(std::mem::size_of::<Option<Seen>>()).saturating_add(48))
        .sum()
}

fn estimate_authored_bytes(rows: &[AuthoredRow], deps: &Resolutions) -> usize {
    let row_bytes: usize = rows
        .iter()
        .map(|(k, rec, auth)| {
            k.capacity()
                .saturating_add(estimate_pyjson_bytes(rec))
                .saturating_add(auth.as_ref().map_or(0, estimate_pyjson_bytes))
                .saturating_add(std::mem::size_of::<AuthoredRow>())
        })
        .sum();
    row_bytes
        .saturating_add(estimate_deps_bytes(deps))
        .saturating_add(64)
}

// ---------------------------------------------------------------- the Registry reader

pub struct Registry {
    pub registry_path: PathBuf,
    pub authored_path: PathBuf,
}

/// What one fold produced: the merged projection document.
pub struct Fold {
    pub projects: PyJson,
}

fn unknown(kind: &str) -> RegistryUnknown {
    RegistryUnknown(format!("registry UNKNOWN ({kind})"))
}

impl Registry {
    pub fn new(registry_path: &Path, authored_path: &Path) -> Result<Self, String> {
        if !registry_path.is_absolute() || !authored_path.is_absolute() {
            return Err("registry paths must be explicit and absolute".to_string());
        }
        Ok(Self {
            registry_path: registry_path.to_path_buf(),
            authored_path: authored_path.to_path_buf(),
        })
    }

    fn source_witness(&self, path: &Path) -> Result<SourceWitness, RegistryUnknown> {
        let lmeta = std::fs::symlink_metadata(path).map_err(|e| unknown(fleetd_infra::unit_census::io_class(&e)))?;
        if lmeta.file_type().is_symlink() {
            let tmeta = std::fs::metadata(path).map_err(|e| unknown(fleetd_infra::unit_census::io_class(&e)))?;
            Ok(SourceWitness {
                target: meta_sig(&tmeta),
                link: Some(meta_sig(&lmeta)),
                is_regular: tmeta.is_file(),
            })
        } else {
            Ok(SourceWitness {
                target: meta_sig(&lmeta),
                link: None,
                is_regular: lmeta.is_file(),
            })
        }
    }

    fn cache_key(&self) -> (PathBuf, PathBuf) {
        (self.registry_path.clone(), self.authored_path.clone())
    }

    fn checked_registry(&self, path: &Path) -> Result<PyJson, RegistryUnknown> {
        if !path.is_absolute() {
            return Err(RegistryUnknown("registry binding absent".to_string()));
        }
        // pk.open_regular: a FIFO/socket/device where a source belongs refuses
        // before a read can block; a missing path is UNKNOWN either way.
        let mut file = open_regular(path).map_err(|_| unknown("OSError"))?;
        let mut raw = Vec::new();
        file.by_ref()
            .take(MAX_SOURCE_BYTES + 1)
            .read_to_end(&mut raw)
            .map_err(|_| unknown("OSError"))?;
        if raw.len() as u64 > MAX_SOURCE_BYTES {
            return Err(RegistryUnknown("registry source exceeds budget".to_string()));
        }
        let text = std::str::from_utf8(&raw).map_err(|_| unknown("UnicodeDecodeError"))?;
        let value = loads_strict(text).ok_or_else(|| unknown("ValueError"))?;
        checked_value(&value).map_err(|_| unknown("ValueError"))?;
        // json.dumps(value, ensure_ascii=False, allow_nan=False): loads_strict
        // already refused the non-finite constants that call raises on, and every
        // PyJson encodes — the round-trip's remaining verdict is covered.
        Ok(value)
    }

    fn load(
        &self,
        deps: &mut Resolutions,
        keep_authored: bool,
    ) -> Result<(PyJson, Option<PyJson>), RegistryUnknown> {
        // `_checked_registry` errors are already `RegistryUnknown` sentences;
        // `_snapshot`'s except tuple does not re-wrap them.
        let mut reg = self.checked_registry(&self.registry_path)?;
        let mut auth = self.checked_registry(&self.authored_path)?;
        let auth_pre_merge = keep_authored.then(|| auth.clone());
        merge_in_place(&mut reg, &mut auth, deps).map_err(|_| unknown("ValueError"))?;
        let projects = reg.get("projects").cloned().unwrap_or(PyJson::Null);
        Ok((projects, auth_pre_merge))
    }

    fn fold_arc(&self) -> Result<Arc<PyJson>, RegistryUnknown> {
        let sources = [
            self.source_witness(&self.registry_path)?,
            self.source_witness(&self.authored_path)?,
        ];
        let settled = now_ns()
            .is_some_and(|now| sources[0].settled(now) && sources[1].settled(now));
        let key = self.cache_key();
        if settled {
            let candidate = {
                let mut cache = fold_cache().lock().unwrap_or_else(|e| e.into_inner());
                let tick = cache.tick.wrapping_add(1);
                if let Some(entry) = cache.entries.get_mut(&key).filter(|e| e.sources == sources) {
                    entry.tick = tick;
                    let hit = (Arc::clone(&entry.projects), entry.fold_deps.clone());
                    cache.tick = tick;
                    Some(hit)
                } else {
                    None
                }
            };
            if let Some((projects, deps)) = candidate {
                if deps.unchanged() {
                    return Ok(projects);
                }
                fold_cache()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove_key(&key);
            }
        }
        #[cfg(test)]
        TEST_FOLD_CACHE_MISSES.with(|c| c.set(c.get() + 1));
        let mut deps = Resolutions::default();
        let (projects, _) = self.load(&mut deps, false)?;
        let after = [
            self.source_witness(&self.registry_path)?,
            self.source_witness(&self.authored_path)?,
        ];
        if sources[0].target != after[0].target
            || sources[1].target != after[1].target
            || !deps.unchanged()
        {
            return Err(RegistryUnknown("registry source changed during read".to_string()));
        }
        let projects = Arc::new(projects);
        if settled && sources == after {
            fold_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, after, deps, Arc::clone(&projects), None);
        }
        Ok(projects)
    }

    pub fn fold(&self) -> Result<Fold, RegistryUnknown> {
        let projects = self.fold_arc()?;
        Ok(Fold {
            projects: (*projects).clone(),
        })
    }

    pub fn authored_snapshot(&self) -> Result<Vec<AuthoredRow>, RegistryUnknown> {
        let sources = [
            self.source_witness(&self.registry_path)?,
            self.source_witness(&self.authored_path)?,
        ];
        let settled = now_ns()
            .is_some_and(|now| sources[0].settled(now) && sources[1].settled(now));
        let key = self.cache_key();
        if settled {
            let candidate = {
                let mut cache = fold_cache().lock().unwrap_or_else(|e| e.into_inner());
                let tick = cache.tick.wrapping_add(1);
                if let Some(entry) = cache.entries.get_mut(&key).filter(|e| e.sources == sources) {
                    if let Some(authored) = entry.authored.as_ref() {
                        entry.tick = tick;
                        let hit = (Arc::clone(&authored.rows), authored.deps.clone());
                        cache.tick = tick;
                        Some(hit)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some((rows, deps)) = candidate {
                if deps.unchanged() {
                    return Ok((*rows).clone());
                }
                fold_cache()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove_key(&key);
            }
        }
        #[cfg(test)]
        TEST_FOLD_CACHE_MISSES.with(|c| c.set(c.get() + 1));
        let mut deps = Resolutions::default();
        let (projects, auth_pre_merge) = self.load(&mut deps, true)?;
        let fold_deps = deps.clone();
        let auth_pre_merge = auth_pre_merge.unwrap_or(PyJson::Null);
        let Some(entries) = pairs(&projects) else {
            return Err(unknown("ValueError"));
        };
        let mut keys: Vec<String> = entries.iter().map(|(k, _)| k.clone()).collect();
        keys.sort();
        let mut out = Vec::with_capacity(keys.len());
        for project_key in keys {
            let rec = projects
                .get(&project_key)
                .ok_or_else(|| RegistryUnknown("bound project absent from registry".to_string()))?;
            let rec_path = field_str(rec, "path");
            let (_, authored) = authority_record(&auth_pre_merge, &project_key, rec_path, &mut deps)
                .map_err(|_| unknown("ValueError"))?;
            out.push((project_key, rec.clone(), authored.cloned()));
        }
        let after = [
            self.source_witness(&self.registry_path)?,
            self.source_witness(&self.authored_path)?,
        ];
        if sources[0].target != after[0].target
            || sources[1].target != after[1].target
            || !deps.unchanged()
        {
            return Err(RegistryUnknown("registry source changed during read".to_string()));
        }
        if settled && sources == after {
            let approx_bytes = estimate_authored_bytes(&out, &deps);
            let rows_arc = Arc::new(out.clone());
            let cached_authored = CachedAuthored {
                deps,
                rows: rows_arc,
                approx_bytes,
            };
            let mut cache = fold_cache().lock().unwrap_or_else(|e| e.into_inner());
            if cache.entries.get(&key).is_some_and(|e| e.sources == after) {
                cache.attach_authored(&key, after, cached_authored);
            } else {
                cache.insert(key, after, fold_deps, Arc::new(projects), Some(cached_authored));
            }
        }
        Ok(out)
    }

    pub fn records(
        &self,
        keys: &[String],
    ) -> Result<Vec<(String, PyJson)>, RegistryUnknown> {
        let projects = self.fold_arc()?;
        keys.iter()
            .map(|key| {
                projects
                    .get(key)
                    .map(|rec| (key.clone(), rec.clone()))
                    .ok_or_else(|| RegistryUnknown("bound project absent from registry".to_string()))
            })
            .collect()
    }
}

fn open_regular(path: &Path) -> Result<File, std::io::Error> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    let file = fs::open_no_follow(&fs::shared_target(path)?, &mut options, true)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ))
    }
}

#[cfg(test)]
mod front_link_tests {
    use super::Registry;
    use std::fs;

    #[test]
    fn the_fold_reads_the_registry_a_fronts_link_names() {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!("g5-registry-read-link-{}-{n}", std::process::id()));
        let (global, front) = (base.join("_global"), base.join("_global/fleetd-front"));
        fs::create_dir_all(&front).unwrap();
        fs::write(global.join("registry.json"), br#"{"version":1,"projects":{"alpha":{"name":"alpha","path":"/x/alpha"}}}"#).unwrap();
        fs::write(global.join("registry-authored.json"), br#"{"version":1,"projects":{}}"#).unwrap();
        std::os::unix::fs::symlink(global.join("registry.json"), front.join("registry.json")).unwrap();
        let reg = Registry::new(&front.join("registry.json"), &global.join("registry-authored.json")).unwrap();
        let fold = reg.fold().map_err(|e| e.0);
        let _ = fs::remove_dir_all(&base);
        assert!(fold.expect("a linked registry folds").projects.get("alpha").is_some());
    }
}

#[cfg(test)]
mod fold_cache_tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct ClockGuard(i128);
    impl ClockGuard {
        fn advance(delta_ns: i128) -> Self {
            let prev = TEST_NOW_OFFSET_NS.with(|c| {
                let old = c.get();
                c.set(old.saturating_add(delta_ns));
                old
            });
            Self(prev)
        }
    }
    impl Drop for ClockGuard {
        fn drop(&mut self) {
            TEST_NOW_OFFSET_NS.with(|c| c.set(self.0));
        }
    }

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "g5-reg-cache-{tag}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// danger: refusal: a file made in a project's folder refuses every read of the project list, and so every land
    #[test]
    fn a_folder_that_gets_a_file_has_not_moved_and_one_that_is_another_folder_has() {
        let scratch = Scratch::new("moved");
        let [one, two, link] = ["one", "two", "link"].map(|n| scratch.0.join(n));
        for dir in [&one, &two] {
            fs::create_dir_all(dir).unwrap();
        }
        std::os::unix::fs::symlink(&one, &link).unwrap();
        let read = |path: &Path| {
            let mut deps = Resolutions::default();
            resolved(path.to_str().unwrap(), &mut deps).unwrap();
            deps
        };
        let (direct, linked) = (read(&one), read(&link));
        fs::write(one.join(".merge_file_x"), "x").unwrap();
        assert!(direct.unchanged() && linked.unchanged(), "a file came into the folder");
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&two, &link).unwrap();
        assert!(!linked.unchanged(), "the name leads to another folder");
        let renamed = read(&link);
        fs::rename(&two, scratch.0.join("three")).unwrap();
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(scratch.0.join("three"), &link).unwrap();
        assert!(!renamed.unchanged(), "the same folder lies somewhere else");
        fs::remove_dir_all(&one).unwrap();
        assert!(!direct.unchanged(), "the folder is gone");
        fs::create_dir(&one).unwrap();
        // Many disks give the new folder the old one's number at once; here the old answer is given the new number, so any disk shows it.
        let mut before = direct;
        let new = fs::metadata(&one).unwrap();
        let was = before.deps.values_mut().next().unwrap().as_mut().unwrap();
        (was.sig.0, was.sig.1) = (new.dev(), new.ino());
        assert!(!before.unchanged(), "a later folder of the same name and number");
    }

    #[test]
    fn fold_cache_hits_when_settled_and_invalidates_on_edit_truncation_and_symlink_swap() {
        let scratch = Scratch::new("hit-inv");
        let reg_p = scratch.0.join("registry.json");
        let auth_p = scratch.0.join("registry-authored.json");
        let link_p = scratch.0.join("registry-link.json");
        fs::write(
            &reg_p,
            br#"{"version":1,"projects":{"alpha":{"name":"alpha","path":"/x/alpha"}}}"#,
        )
        .unwrap();
        fs::write(
            &auth_p,
            br#"{"version":1,"projects":{"alpha":{"path":"/x/alpha","notes":"v1"}}}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&reg_p, &link_p).unwrap();

        let reg = Registry::new(&link_p, &auth_p).unwrap();

        // Advance thread-local clock past the 2-second racy window without sleeping.
        let _clock = ClockGuard::advance(5_000_000_000);

        let before = TEST_FOLD_CACHE_MISSES.with(std::cell::Cell::get);
        let first = reg.fold().expect("cold fold");
        assert_eq!(first.projects.get("alpha").and_then(|v| v.get("notes")), Some(&PyJson::str("v1")));
        let after_cold = TEST_FOLD_CACHE_MISSES.with(std::cell::Cell::get);
        assert_eq!(after_cold, before + 1, "cold fold must miss exactly once");

        // Second fold and records() hit warm cache with zero additional misses.
        let second = reg.fold().expect("warm fold");
        assert_eq!(second.projects, first.projects);
        let recs = reg.records(&["alpha".to_string()]).expect("warm records");
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].1.get("notes"), Some(&PyJson::str("v1")));
        assert_eq!(
            TEST_FOLD_CACHE_MISSES.with(std::cell::Cell::get),
            after_cold,
            "warm fold() and records() must hit cache"
        );

        // authored_snapshot() populates authored cache, then hits warm on repeat.
        let snap1 = reg.authored_snapshot().expect("authored cold");
        let after_auth_cold = TEST_FOLD_CACHE_MISSES.with(std::cell::Cell::get);
        assert_eq!(after_auth_cold, after_cold + 1, "first authored_snapshot must miss once");
        let snap2 = reg.authored_snapshot().expect("authored warm");
        assert_eq!(snap1, snap2);
        assert_eq!(
            TEST_FOLD_CACHE_MISSES.with(std::cell::Cell::get),
            after_auth_cold,
            "repeat authored_snapshot() must hit cache"
        );

        // Heap census registration is live and bounded.
        let readings = fleetd_infra::heap::registered();
        let entry = readings
            .iter()
            .find(|r| r.owner == "store.registry.fold_cache")
            .expect("store.registry.fold_cache registered in heap census");
        assert_eq!(entry.bound, Some(MAX_FOLD_CACHE_ENTRIES));
        assert_eq!(entry.bound_bytes, Some(MAX_FOLD_CACHE_BYTES as u64));

        // Live edit of authored layer immediately invalidates (even with same clock).
        fs::write(
            &auth_p,
            br#"{"version":1,"projects":{"alpha":{"path":"/x/alpha","notes":"v2-updated"}}}"#,
        )
        .unwrap();
        let edited = reg.fold().expect("edited fold");
        assert_eq!(
            edited.projects.get("alpha").and_then(|v| v.get("notes")),
            Some(&PyJson::str("v2-updated"))
        );
        let edited_auth = reg.authored_snapshot().expect("edited authored");
        assert_eq!(
            edited_auth[0].2.as_ref().and_then(|v| v.get("notes")),
            Some(&PyJson::str("v2-updated"))
        );

        // Live truncation invalidates and fails closed with RegistryUnknown.
        fs::write(&reg_p, b"").unwrap();
        assert!(reg.fold().is_err(), "truncated registry must fail closed");
    }

    #[test]
    fn fold_cache_stays_racy_clean_within_settle_window() {
        let scratch = Scratch::new("racy");
        let reg_p = scratch.0.join("registry.json");
        let auth_p = scratch.0.join("registry-authored.json");
        fs::write(
            &reg_p,
            br#"{"version":1,"projects":{"alpha":{"name":"alpha","path":"/x/a1"}}}"#,
        )
        .unwrap();
        fs::write(&auth_p, br#"{"version":1,"projects":{}}"#).unwrap();

        let reg = Registry::new(&reg_p, &auth_p).unwrap();
        let f1 = reg.fold().expect("first racy fold");
        assert_eq!(
            f1.projects.get("alpha").and_then(|v| v.get("path")),
            Some(&PyJson::str("/x/a1"))
        );

        // Same-byte-length overwrite inside the 2s settle window must never return stale cache.
        fs::write(
            &reg_p,
            br#"{"version":1,"projects":{"alpha":{"name":"alpha","path":"/x/a2"}}}"#,
        )
        .unwrap();
        let f2 = reg.fold().expect("second racy fold");
        assert_eq!(
            f2.projects.get("alpha").and_then(|v| v.get("path")),
            Some(&PyJson::str("/x/a2"))
        );
    }
}
