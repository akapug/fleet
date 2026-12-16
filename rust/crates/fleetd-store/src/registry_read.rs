//! The canonical project registry's READ path: gen3 `fleetd/registryread.py`'s merge
//! (`_checked_value`, stamped/legacy authority keys, `_apply_bindings`, `_merge_in_place`)
//! and `fleetd/registry.py`'s two-source `Registry` (`_checked_registry`, `_load`,
//! `_snapshot`'s source/location witness recheck, `records`, `authored_records`).
//!
//! Documents are `fleetd_infra::pyjson::PyJson`, so an object's key order is the file's,
//! as gen3's dicts keep it. Sources are `<fleet_global>/registry.json` (the projection)
//! and `<fab_global>/registry-authored.json` (the authored layer); both reads are the
//! strict contract `pk.json_from_bytes(strict=True)` + `json.dumps(allow_nan=False)`:
//! `pyjson::loads_strict` refuses a repeated key and a non-finite constant, exactly the
//! pair of refusals gen3 ends in `RegistryUnknown`.
//!
//! The resident fold's cache is NOT ported: every call re-reads both sources and
//! re-runs the merge, which is the answer `_snapshot` computes whenever its witnesses
//! moved. What IS ported is the witness law: every physical location the merge
//! resolved is re-stat'ed afterwards, and either source file changing mid-read is
//! `RegistryUnknown`, never a torn view.

use fleetd_infra::crypto::sha1_hex;
use fleetd_infra::fs;
use fleetd_infra::pyjson::{loads_strict, PyJson};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use fleetd_infra::pyjson::truthy_opt as truthy;

/// `registry.DEFAULT_MAX_SOURCE_BYTES` (registry.py:22).
const MAX_SOURCE_BYTES: u64 = 4 << 20;
/// `_STAMP_SEP`, `_LEGACY_STAMP_SEP`, `_STAMP_HEX` (registryread.py:36-37).
pub(crate) const STAMP_SEP: char = '/';
pub(crate) const LEGACY_STAMP_SEP: char = '@';
const STAMP_HEX: usize = 8;
/// `REG_AUTHORED_FIELDS` (registryread.py:19-22).
pub(crate) const AUTHORED_FIELDS: &[&str] = &[
    "edges", "notes", "aliases", "external", "retired", "adopt", "gate", "state", "residency",
    "team", "credhome", "successor",
];
/// `REG_NEVER_MIGRATED` (registryread.py:23-24).
pub(crate) const NEVER_MIGRATED: &[&str] = &["gate", "state", "residency", "team", "credhome"];
/// `ARCHIVED_AUTHORED_KEY` (registryread.py:27).
pub(crate) const ARCHIVED_AUTHORED_KEY: &str = "authored_fields";

/// `RegistryUnknown` (registry.py:25): an unavailable authority sample is UNKNOWN,
/// never an empty registry. The message is gen3's own where one is named.
#[derive(Debug)]
pub struct RegistryUnknown(pub String);

impl std::fmt::Display for RegistryUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RegistryUnknown {}

// ---------------------------------------------------------------- PyJson object helpers
// gen3's dict verbs the merge is written in, over PyJson's ordered pairs.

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

/// A document value as a route answer carries it. An integer keeps its digits while they fit a JSON number, exactly the
/// value gen3's `json.dumps` writes back; past that its digits as a float, as gen3's own rule receives an over-wide one.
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

/// `name_is_malformed` (registryread.py:70-86): outside the registry's OWN
/// project-name contract — not a string, empty, a dot name, or carrying a path
/// separator. NOT a membership test.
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

/// `_stamped_head` (registryread.py:177-193): the name half of a stamp-shaped key,
/// shape only — the tail must be exactly `_STAMP_HEX` lowercase hex digits.
fn stamped_head(key: &str, sep: char) -> Option<&str> {
    let (head, tail) = key.rsplit_once(sep)?;
    (!head.is_empty() && is_lower_hex(tail, STAMP_HEX)).then_some(head)
}

/// `_qualified` / `_legacy_qualified` (registryread.py:135-162): `sha1((path or "").encode())[:8]`.
pub(crate) fn stamped_key(name: &str, sep: char, path: Option<&str>) -> String {
    format!("{name}{sep}{}", &sha1_hex(path.unwrap_or("").as_bytes())[..STAMP_HEX])
}

/// `_stamp_keys` (registryread.py:165-174).
fn stamp_keys(name: &str, path: Option<&str>) -> [String; 2] {
    [stamped_key(name, STAMP_SEP, path), stamped_key(name, LEGACY_STAMP_SEP, path)]
}

/// `_checked_value` (registryread.py:88-127): the population contract on a whole
/// document, or Err with gen3's own sentence.
pub(crate) fn checked_value(value: &PyJson) -> Result<(), String> {
    let projects = field_pairs(value, "projects")
        .ok_or_else(|| "registry project population is malformed".to_string())?;
    checked_projects(projects)
}

/// `_checked_value({"projects": projects})` for a caller holding the population
/// itself — `checked_projects` (registryread.py:130-133) is that same contract.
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

/// One consulted path's location signature — `_location_signature`
/// (registry.py:31-37): (dev, ino, mode, size, mtime_ns, ctime_ns), None when the
/// path is not there.
type Sig = (u64, u64, u32, u64, i64, i64);

fn meta_sig(m: std::fs::Metadata) -> Sig {
    (m.dev(), m.ino(), m.mode(), m.size(), m.mtime_nsec(), m.ctime_nsec())
}

fn location_sig(path: &Path) -> Option<Sig> {
    std::fs::metadata(path).ok().map(meta_sig)
}

/// The dependency table `_RESOLUTIONS` collects during a merge
/// (registryread.py:38-58): every absolute path `_resolved` was asked about, with
/// the signature it had THEN, so the caller can prove nothing moved underneath.
#[derive(Default)]
pub struct Resolutions {
    deps: BTreeMap<PathBuf, Option<Sig>>,
}

impl Resolutions {
    /// Re-stat every consulted path; any move since the merge is a changed source.
    fn unchanged(&self) -> bool {
        self.deps.iter().all(|(path, was)| location_sig(path) == *was)
    }
}

/// `_resolved` (registryread.py:44-58): a non-string or non-absolute path
/// resolves to None WITHOUT a witness; an absolute one is stat'ed into the
/// dependency table, then strict-resolved.
fn resolved(path: &str, deps: &mut Resolutions) -> Option<String> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return None;
    }
    deps.deps.insert(p.to_path_buf(), location_sig(p));
    p.canonicalize().ok().map(|c| c.to_string_lossy().into_owned())
}

/// `same_location` (registryread.py:61-67): equal spellings, else equal strict
/// resolutions.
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

/// `_proven_legacy_stamps` (registryread.py:196-249): the decode table for the
/// pre-`_STAMP_SEP` grammar, read RAW AND DEFENSIVE — never through the validators
/// it feeds.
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

/// `_same_authority_record` (registryread.py:252-275): content, never spelling.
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

/// `_authority_keys` (registryread.py:278-303): every key (name, path)'s record is
/// filed under, in write-slot order. `path` is `rec.get("path")` — None is a real
/// input: the stamp arms compute `_stamp("")` and `same_location` refuses them,
/// leaving only a path-less plain entry able to match.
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

/// `_authority_key` (registryread.py:306-327): the ONE key, or Err naming both
/// spellings when they record DIFFERENT declarations.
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

/// `authority_record` (registryread.py:330-344): (key, entry) for the record
/// (name, path) owns, or (None, None). `auth.get("projects", {})` — an absent
/// population is empty, a present non-dict is malformed.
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

/// `_forgotten` (registryread.py:347-379).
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

/// `_binding_record` (registryread.py:426-431).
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

/// `_bindings` (registryread.py:382-423).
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

/// `_binding_reservations` (registryread.py:434-441).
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

/// `_apply_bindings` (registryread.py:444-524): authored authority wins over stale or
/// missing projections, fail closed.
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

/// `_merge_in_place` (registryread.py:527-570): returns nothing; `reg` and `auth`
/// are mutated in place exactly as gen3's are (auth gains `projects` when absent).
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

/// `merge` (registryread.py:573-581): the canonical strict merged view of a projection and an authored layer, each held to
/// the population contract first and merged on private copies; neither argument changes.
pub fn merge(reg: &PyJson, auth: &PyJson) -> Result<PyJson, String> {
    checked_value(reg)?;
    checked_value(auth)?;
    let (mut reg, mut auth) = (reg.clone(), auth.clone());
    merge_in_place(&mut reg, &mut auth, &mut Resolutions::default())?;
    Ok(reg)
}

/// `authority_record` (registryread.py:330-344) for a reader outside this crate: the authored entry the record (name, path)
/// owns, or None; Err when two spellings of it record different declarations or the population is malformed.
pub fn authored_entry<'a>(auth: &'a PyJson, name: &str, path: Option<&str>) -> Result<Option<&'a PyJson>, String> {
    authority_record(auth, name, path, &mut Resolutions::default()).map(|(_, entry)| entry)
}

// ---------------------------------------------------------------- the Registry reader

/// `Registry` (registry.py:77-105): two explicit source paths, the strict read and
/// the witness-checked merge. No cache: each `fold` is a fresh `_snapshot` answer.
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
    /// `Registry.__init__` path contract (registry.py:84-88): both paths absolute.
    pub fn new(registry_path: &Path, authored_path: &Path) -> Result<Self, String> {
        if !registry_path.is_absolute() || !authored_path.is_absolute() {
            return Err("registry paths must be explicit and absolute".to_string());
        }
        Ok(Self {
            registry_path: registry_path.to_path_buf(),
            authored_path: authored_path.to_path_buf(),
        })
    }

    /// `_source_signature` (registry.py:138-144): `_signature` is `os.stat` —
    /// a source that is not there is UNKNOWN, not an absent layer.
    fn source_sig(&self, path: &Path) -> Result<Sig, RegistryUnknown> {
        std::fs::metadata(path)
            .map(meta_sig)
            .map_err(|e| unknown(py_error_name(&e)))
    }

    /// `_checked_registry` (registry.py:107-133): a bounded strict authority read.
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

    /// `_load(strict=True, persist=False)` (registry.py:251-265): both layers read,
    /// authored provenance kept before the in-memory merge.
    fn load(&self, deps: &mut Resolutions) -> Result<(Fold, PyJson), RegistryUnknown> {
        // `_checked_registry` errors are already `RegistryUnknown` sentences;
        // `_snapshot`'s except tuple does not re-wrap them.
        let mut reg = self.checked_registry(&self.registry_path)?;
        let mut auth = self.checked_registry(&self.authored_path)?;
        let auth_pre_merge = auth.clone();
        merge_in_place(&mut reg, &mut auth, deps).map_err(|_| unknown("ValueError"))?;
        let projects = reg.get("projects").cloned().unwrap_or(PyJson::Null);
        Ok((Fold { projects }, auth_pre_merge))
    }

    /// `_snapshot` (registry.py:148-180) minus the cache: both sources are
    /// witnessed before AND after the merge, and every location the merge
    /// resolved is re-stat'ed. Any movement is UNKNOWN, never a torn view.
    pub fn fold(&self) -> Result<Fold, RegistryUnknown> {
        let sources = [
            self.source_sig(&self.registry_path)?,
            self.source_sig(&self.authored_path)?,
        ];
        let mut deps = Resolutions::default();
        let (fold, _) = self.load(&mut deps)?;
        let after = [
            self.source_sig(&self.registry_path)?,
            self.source_sig(&self.authored_path)?,
        ];
        if sources != after || !deps.unchanged() {
            return Err(RegistryUnknown("registry source changed during read".to_string()));
        }
        Ok(fold)
    }

    /// `authored_records` (registry.py:212-225) over every registered project, sorted by key,
    /// using pre-merge authored provenance inside a single witness window.
    pub fn authored_snapshot(&self) -> Result<Vec<(String, PyJson, Option<PyJson>)>, RegistryUnknown> {
        let sources = [
            self.source_sig(&self.registry_path)?,
            self.source_sig(&self.authored_path)?,
        ];
        let mut deps = Resolutions::default();
        let (fold, auth_pre_merge) = self.load(&mut deps)?;
        let Some(entries) = pairs(&fold.projects) else {
            return Err(unknown("ValueError"));
        };
        let mut keys: Vec<String> = entries.iter().map(|(k, _)| k.clone()).collect();
        keys.sort();
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            let rec = fold
                .projects
                .get(&key)
                .ok_or_else(|| RegistryUnknown("bound project absent from registry".to_string()))?;
            let rec_path = field_str(rec, "path");
            let (_, authored) = authority_record(&auth_pre_merge, &key, rec_path, &mut deps)
                .map_err(|_| unknown("ValueError"))?;
            out.push((key, rec.clone(), authored.cloned()));
        }
        let after = [
            self.source_sig(&self.registry_path)?,
            self.source_sig(&self.authored_path)?,
        ];
        if sources != after || !deps.unchanged() {
            return Err(RegistryUnknown("registry source changed during read".to_string()));
        }
        Ok(out)
    }

    /// `records` (registry.py:191-202): caller-owned copies of the requested keys
    /// IN REQUEST ORDER (the dict comprehension's order); an absent key is
    /// UNKNOWN, never an empty record.
    pub fn records(
        &self,
        keys: &[String],
    ) -> Result<Vec<(String, PyJson)>, RegistryUnknown> {
        let fold = self.fold()?;
        keys.iter()
            .map(|key| {
                fold.projects
                    .get(key)
                    .map(|rec| (key.clone(), rec.clone()))
                    .ok_or_else(|| RegistryUnknown("bound project absent from registry".to_string()))
            })
            .collect()
    }
}

/// The Python exception class name `_snapshot` would print for an `os.stat`
/// failure — `type(exc).__name__` in registry.py:174.
pub fn py_error_name(e: &std::io::Error) -> &'static str {
    match e.kind() {
        std::io::ErrorKind::NotFound => "FileNotFoundError",
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        _ => "OSError",
    }
}

/// `pk.open_regular` (pk.py:477-503): open for reading, refusing anything but a
/// regular file before a read can block. O_NONBLOCK is a no-op on a regular file. gen3's open follows a file link, as a
/// front's state root carries registry.json: the file the link names is opened (fleetd_infra::fs::shared_target).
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
    //! gen3's registry.json reaches a front's state root as a file link (gen3 deploy.py `lay_front_state`), and gen3's
    //! pk.open_regular is a plain open that follows it: the fold reads the registry the link names (neon, 26c618e057a6).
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
