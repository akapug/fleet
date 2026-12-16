//! The canonical project registry's WRITE doors, the ones `fleet projects` reaches: `register_git` (gen3
//! `fleetd/projectverbs.py` `register_git` at gen3 pin `d15202316fa3bb380482c6ba5fe27ffc350e1b6c`, lines 496-537) adds one
//! owned Git checkout as a project by writing the projection `<fleet_global>/registry.json`; [`set_state`] authors a
//! project's light and [`repoint`] moves a project whose folder someone else moved, each in the authored layer (gen3
//! `projectverbs.py` `cmd_state` and `cmd_membership`'s repoint, ported from gen3's Rust arm fleet-rebuild a760f49072
//! rust/crates/fleetd-bin/src/cli_projects.rs). `register_git` came forward from lane/projects-add-wire-13571-1206
//! (e0674bde5c, f2410f5001; task/13571), whose front half was a second `fleet projects` module beside main's and is not
//! carried.
//!
//! Not a second writer: every write takes the one lock every registry writer takes
//! (`<fleet_global>/.state/registry.lock`, gen3 `fleetd/projectmove.py` `registry_lock`), then reads both layers fresh
//! under it and writes the projection in gen3 `pk.write_json`'s bytes (`json.dumps(indent=2, ensure_ascii=False,
//! sort_keys=False)` + a newline, one rename). The merged view is this crate's read path
//! (`registry_read::merge_in_place`, the strict branch of gen3's `_load`), never a second merge.
//!
//! What gen3 does on an exact repeat is preserved: a `--apply` that finds the record already standing raises `Unchanged`
//! (`unchanged.said`) and writes nothing; a preview (`apply = false`) takes no lock and writes nothing either, returning
//! the digest a later `--apply` must echo as `expect`. Every refusal sentence is gen3's own.

use crate::registry_read::{
    apply_bindings, authority_record, bindings, checked_value, forgotten, merge_in_place, name_is_malformed,
    proven_legacy_stamps, py_error_name, same_location, stamped_key, Resolutions, ARCHIVED_AUTHORED_KEY,
    AUTHORED_FIELDS, LEGACY_STAMP_SEP, NEVER_MIGRATED, STAMP_SEP,
};
use fleetd_infra::child::bounded;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{create_private_dirs, read_regular, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::pyjson::{self, PyJson};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// gen3 `projectverbs.GLOBAL`: the one name no project home may take.
const GLOBAL: &str = "_global";
/// gen3 `EMPTY`: the layer a missing authority file reads as (`pk.read_json(path, EMPTY, strict=True)`).
fn empty_registry() -> PyJson {
    PyJson::obj([("version", PyJson::int(1)), ("projects", PyJson::Object(Vec::new()))])
}
/// The `.state/registry.lock` every registry writer shares, beside the projection (gen3 `registry_lock`).
const LOCK: &str = "registry.lock";
/// gen3 `_git`'s `timeout=10`.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
/// `gitident.GIT_DISCOVERY_BOUNDS`: the variables `scrub_git_env` keeps.
const KEEP: [&str; 2] = ["GIT_CEILING_DIRECTORIES", "GIT_DISCOVERY_ACROSS_FILESYSTEM"];
/// The lock poll interval (gen3 `pk.flock_ex(step=0.05)`).
const LOCK_POLL: Duration = Duration::from_millis(50);
/// `unchanged.TAIL`: what every no-op answer ends with, word for word.
const UNCHANGED_TAIL: &str = "nothing was written and nobody was told";

/// One `register_git` call's inputs, gen3's keyword arguments.
pub struct Request<'a> {
    pub name: &'a str,
    pub path: &'a str,
    pub reason: &'a str,
    /// `--apply`: write the projection (under the lock). A preview (`false`) takes no lock and writes nothing.
    pub apply: bool,
    /// The digest a preview returned, echoed by `--apply`; a mismatch is "registry changed after preview".
    pub expect: Option<&'a str>,
}

/// What a call produced: gen3's `{"name", "path", "expect", "record"}`. `expect` is the digest a later `--apply` echoes.
#[derive(Debug)]
pub struct Plan {
    pub name: String,
    pub path: String,
    pub expect: String,
    pub record: PyJson,
}

/// A call's refusal: gen3's `ValueError` sentence, or the `Unchanged` no-op answer (`unchanged.said`'s one line).
#[derive(Debug)]
pub enum Refusal {
    /// gen3 `ValueError`: the sentence is gen3's own where one is named.
    ValueError(String),
    /// gen3 `Unchanged`: `"<subject>: already <state>: nothing was written and nobody was told"`.
    Unchanged(String),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::ValueError(s) | Refusal::Unchanged(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for Refusal {}

/// gen3 `register_git(lay, name, path, *, reason, apply, expect)`. `projection` and `authored` are the two absolute
/// authority paths; `lock_wait` is `projects.lock_wait_s` (the caller reads it, as `layers()` does in gen3).
pub fn register_git(
    projection: &Path,
    authored: &Path,
    req: &Request<'_>,
    lock_wait: Duration,
) -> Result<Plan, Refusal> {
    // `with lay.locked(apply)`: the lock is taken only for a write, and released when this scope ends.
    let _guard = if req.apply {
        Some(lock(projection, lock_wait)?)
    } else {
        None
    };
    register_git_locked(projection, authored, req)
}

/// The body of [`register_git`], run under the write lock when `apply`.
fn register_git_locked(projection_path: &Path, authored_path: &Path, req: &Request<'_>) -> Result<Plan, Refusal> {
    let (name, path) = (req.name, req.path);
    if name_is_malformed(Some(name)) || name == GLOBAL || name.starts_with('.') {
        return Err(Refusal::ValueError("unsafe project-home name".into()));
    }
    if req.reason.trim().is_empty() {
        return Err(Refusal::ValueError("explicit registration needs a reason".into()));
    }
    if !Path::new(path).is_absolute() {
        return Err(Refusal::ValueError("project path must be an absolute Git checkout".into()));
    }
    // owned canonical Git checkout: a directory whose `--show-toplevel` is exactly `path`, whose realpath is `path`,
    // and whose own inode this (real) user owns.
    let is_dir = std::fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false);
    let (rc, root, why) = if is_dir {
        let (rc, root, why) = git(path, &["rev-parse", "--show-toplevel"]);
        (rc, root, why)
    } else {
        (1, None, Some("not Git".to_string()))
    };
    let owned = std::fs::metadata(path).map(|m| m.uid()).ok() == Some(real_uid());
    let real = std::fs::canonicalize(path).ok();
    if rc != 0 || root.as_deref() != Some(path) || real.as_deref() != Some(Path::new(path)) || !owned {
        let said = why.filter(|w| !w.is_empty()).unwrap_or_else(|| path.to_string());
        return Err(Refusal::ValueError(format!("owned canonical Git checkout UNKNOWN: {said}")));
    }
    let (_crc, common, _cwhy) = git(path, &["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    let common_owned = common
        .as_deref()
        .and_then(|c| std::fs::metadata(c).map(|m| m.uid()).ok())
        .is_some_and(|uid| uid == real_uid());
    if common.as_deref().is_none_or(str::is_empty) || !common_owned {
        return Err(Refusal::ValueError("owned canonical Git common directory UNKNOWN".into()));
    }

    let mut projection = read_layer(projection_path)?;
    let auth = read_layer(authored_path)?;
    let prior = object_at(&projection, "projects").and_then(|p| p.get(name)).cloned();
    if let Some(prior) = &prior {
        if prior.get("path").and_then(PyJson::as_str) != Some(path) {
            return Err(Refusal::ValueError("projection project name already binds another path".into()));
        }
    }
    let read = digest(&projection, &auth);
    // `reg = merge(projection, auth)`: the strict merged view, over copies (the reads above stay raw for the digest).
    let mut reg = projection.clone();
    let mut auth_for_merge = auth.clone();
    let mut deps = Resolutions::default();
    merge_in_place(&mut reg, &mut auth_for_merge, &mut deps)
        .map_err(|e| Refusal::ValueError(format!("ValueError: {e}")))?;
    if let Some(rec) = object_at(&reg, "projects").and_then(|p| p.get(name)) {
        if rec.get("path").and_then(PyJson::as_str) != Some(path) {
            return Err(Refusal::ValueError("project name already binds another path".into()));
        }
    }
    if let Some(PyJson::Object(rows)) = object_at(&reg, "projects") {
        if rows.iter().any(|(key, row)| key != name && row.get("path").and_then(PyJson::as_str) == Some(path)) {
            return Err(Refusal::ValueError("checkout already registered under another project name".into()));
        }
    }
    let (_key, authored_rec) = authority_record(&auth, name, Some(path), &mut deps)
        .map_err(|e| Refusal::ValueError(format!("ValueError: {e}")))?;
    // `_bindings(auth).get(name) and _bindings(auth)[name]["path"] != path`. `merge_in_place` above already validated
    // both `project_bindings` and `forgotten_projects`, so these are the same validated reads gen3 makes.
    let binding_path = auth
        .get("project_bindings")
        .and_then(|b| b.get(name))
        .and_then(|b| b.get("path"))
        .and_then(PyJson::as_str);
    if let Some(binding_path) = binding_path {
        if binding_path != path {
            return Err(Refusal::ValueError("project binding generation belongs to another path".into()));
        }
    }
    let forgotten = auth.get("forgotten_projects").and_then(|f| f.get(name)).is_some();
    let in_authored = auth.get("projects").and_then(|p| p.get(name)).is_some();
    if forgotten || (in_authored && authored_rec.is_none()) {
        return Err(Refusal::ValueError("project has incompatible authored or forgotten identity".into()));
    }
    if req.apply && req.expect != Some(read.as_str()) {
        return Err(Refusal::ValueError("registry changed after preview; read and accept again".into()));
    }
    // `record = dict(projection["projects"].get(name) or {}, name, path, kind="git", status="active")`.
    let mut record = prior.clone().unwrap_or_else(|| PyJson::Object(Vec::new()));
    record.set("name", PyJson::str(name));
    record.set("path", PyJson::str(path));
    record.set("kind", PyJson::str("git"));
    record.set("status", PyJson::str("active"));
    if req.apply {
        // A first install holds neither file, and the strict readers (registry_read.rs) answer UNKNOWN for a source that
        // is not there: this add writes the empty authored layer its own read above stood on, before the projection. A
        // home with a projection has lost its authored layer, which an empty one must not hide.
        let missing = |p: &Path| matches!(std::fs::symlink_metadata(p), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
        if missing(projection_path) && missing(authored_path) {
            let dir = authored_path.parent().ok_or_else(|| Refusal::ValueError("registry authored path has no parent directory".into()))?;
            create_private_dirs(dir).map_err(|e| Refusal::ValueError(format!("{}: {e}", py_error_name(&e))))?;
            write_json(authored_path, &empty_registry())?;
        }
        if prior.as_ref().is_some_and(|prior| py_equal(prior, &record)) {
            return Err(Refusal::Unchanged(format!(
                "fleet projects add {name}: already registered at {path}: {UNCHANGED_TAIL}"
            )));
        }
        ensure_projects(&mut projection);
        if let Some(PyJson::Object(rows)) = projection_object_mut(&mut projection, "projects") {
            match rows.iter_mut().find(|(k, _)| k == name) {
                Some(slot) => slot.1 = record.clone(),
                None => rows.push((name.to_string(), record.clone())),
            }
        }
        write_json(projection_path, &projection)?;
    }
    Ok(Plan {
        name: name.to_string(),
        path: path.to_string(),
        expect: read,
        record,
    })
}

/// The registry write lock (gen3 `registry_lock`): `<projection dir>/.state/registry.lock`, blocking up to `wait` then a
/// `Refused` naming the lock, exactly as gen3's `flock_ex` timeout raises.
fn lock(projection: &Path, wait: Duration) -> Result<LockGuard, Refusal> {
    let parent = projection
        .parent()
        .ok_or_else(|| Refusal::ValueError("registry projection path has no parent directory".into()))?;
    let state = parent.join(".state");
    create_private_dirs(&state).map_err(|e| Refusal::ValueError(format!("{}: {e}", py_error_name(&e))))?;
    let path = state.join(LOCK);
    let deadline = Instant::now() + wait;
    LockGuard::exclusive_until(&path, deadline, LOCK_POLL).map_err(|e| {
        if e.kind() == std::io::ErrorKind::TimedOut {
            Refusal::ValueError(format!(
                "{} is held by a registry writer (a scan or a repoint); apply again when it is done",
                path.display()
            ))
        } else {
            Refusal::ValueError(format!("{}: {e}", py_error_name(&e)))
        }
    })
}

/// `lay.projection_raw()` / `lay.authored_raw()`: `_checked_value(pk.read_json(path, EMPTY, strict=True))`. A missing
/// file is the EMPTY layer; a failed read or an invalid population is a refusal.
fn read_layer(path: &Path) -> Result<PyJson, Refusal> {
    let bytes = match read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(empty_registry()),
        Err(e) => return Err(Refusal::ValueError(format!("{}: {e}", py_error_name(&e)))),
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|e| Refusal::ValueError(format!("UnicodeDecodeError: {e}")))?;
    let doc = pyjson::loads_strict(text).ok_or_else(|| {
        Refusal::ValueError("ValueError: registry JSON is invalid or has duplicate keys".into())
    })?;
    checked_value(&doc).map_err(|e| Refusal::ValueError(format!("ValueError: {e}")))?;
    Ok(doc)
}

/// `pk.write_json`: `json.dumps(obj, indent=2, ensure_ascii=False, sort_keys=False) + "\n"`, one atomic rename. The mode
/// matches this crate's other registry writer (`registry_publish`) so the projection has one mode whichever door writes it.
fn write_json(path: &Path, doc: &PyJson) -> Result<(), Refusal> {
    let mut body = pyjson::dumps_indented_utf8(doc, 2);
    body.push('\n');
    replace_atomic(path, body.as_bytes(), ReplaceOptions { mode: 0o600 })
        .map_err(|e| Refusal::ValueError(format!("OSError: {e}")))
}

/// `hashlib.sha256(json.dumps([projection, auth], sort_keys=True, separators=(",", ":")).encode()).hexdigest()`: the
/// preview digest a later `--apply` must echo. Keys are sorted recursively; list order is kept, as `sort_keys` keeps it.
fn digest(projection: &PyJson, auth: &PyJson) -> String {
    let doc = PyJson::Array(vec![projection.clone(), auth.clone()]);
    sha256_hex(pyjson::dumps(&canonical(&doc)).as_bytes())
}

/// The recursive `sort_keys=True` pass: object pairs sorted by key, arrays in place.
fn canonical(value: &PyJson) -> PyJson {
    match value {
        PyJson::Object(pairs) => {
            let mut sorted: Vec<(String, PyJson)> =
                pairs.iter().map(|(k, v)| (k.clone(), canonical(v))).collect();
            sorted.sort_by(|a, b| a.0.cmp(&b.0));
            PyJson::Object(sorted)
        }
        PyJson::Array(items) => PyJson::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

/// Python `==` on two records: object member order is ignored (this crate's `PyJson` derives an order-sensitive
/// `PartialEq`, so the `Unchanged` compare asks this, not `==`).
fn py_equal(one: &PyJson, other: &PyJson) -> bool {
    match (one, other) {
        (PyJson::Object(a), PyJson::Object(b)) => {
            a.len() == b.len()
                && a.iter().all(|(k, v)| b.iter().find(|(bk, _)| bk == k).is_some_and(|(_, bv)| py_equal(v, bv)))
        }
        (PyJson::Array(a), PyJson::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| py_equal(x, y))
        }
        (a, b) => a == b,
    }
}

fn object_at<'a>(doc: &'a PyJson, key: &str) -> Option<&'a PyJson> {
    doc.get(key).filter(|v| matches!(v, PyJson::Object(_)))
}

fn projection_object_mut<'a>(doc: &'a mut PyJson, key: &str) -> Option<&'a mut PyJson> {
    match doc {
        PyJson::Object(pairs) => pairs.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

/// `projection.setdefault("projects", {})` — a malformed (non-object) `projects` is left for the write to refuse, as the
/// `_checked_value` read already refused it.
fn ensure_projects(doc: &mut PyJson) {
    if doc.get("projects").is_none() && matches!(doc, PyJson::Object(_)) {
        doc.set("projects", PyJson::Object(Vec::new()));
    }
}

/// This process's REAL uid (Python `os.getuid`), from `/proc/self/status`, the field gen3's ownership test reads.
fn real_uid() -> u32 {
    // fail-open-allow: gen3 os.getuid(): an unreadable status falls back to the effective uid
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| {
                l.strip_prefix("Uid:")
                    .and_then(|r| r.split_whitespace().next())
                    .and_then(|n| n.parse().ok())
            })
        })
        .unwrap_or_else(fleetd_infra::peer::effective_uid)
}

/// gen3 `projectverbs._git`: `git -C path ARGS` with the ambient `GIT_*` selection scrubbed (the discovery bounds kept),
/// `GIT_TERMINAL_PROMPT=0`, stdin `/dev/null`, ten seconds. `-> (rc, stdout.strip() or None, stderr.strip() or None)`.
fn git(path: &str, args: &[&str]) -> (i32, Option<String>, Option<String>) {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(path).args(args);
    for (k, _) in std::env::vars_os() {
        let name = k.to_string_lossy();
        if name.starts_with("GIT_") && !KEEP.contains(&name.as_ref()) {
            cmd.env_remove(&k);
        }
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    match bounded(&mut cmd, None, GIT_TIMEOUT) {
        Ok(got) if got.finished() => {
            let code = got.code().unwrap_or(1);
            let out = got.out_text();
            let err = got.err_text();
            let out = out.trim();
            let err = err.trim();
            (
                code,
                (!out.is_empty()).then(|| out.to_string()),
                (!err.is_empty()).then(|| err.to_string()),
            )
        }
        Ok(_) => (1, None, Some("git did not answer inside its bound".to_string())),
        Err(e) => (1, None, Some(e.to_string())),
    }
}

// ---------------------------------------------------------------- the authored layer's doors

/// `projectverbs.STATE_COLOURS`: the colours an authored light may name.
pub const STATE_COLOURS: &[&str] = &["green", "yellow", "orange", "red"];

/// Both layers read checked, and the strict merged view over copies (gen3 `load_merged(strict=True)`).
fn read_merged(projection_path: &Path, authored_path: &Path) -> Result<(PyJson, PyJson), Refusal> {
    let unknown = |e: Refusal| Refusal::ValueError(format!("registry UNKNOWN: {}", e.to_string().trim_start_matches("ValueError: ")));
    let projection = read_layer(projection_path).map_err(unknown)?;
    let auth = read_layer(authored_path).map_err(unknown)?;
    let mut reg = projection;
    let mut auth_for_merge = auth.clone();
    merge_in_place(&mut reg, &mut auth_for_merge, &mut Resolutions::default())
        .map_err(|e| Refusal::ValueError(format!("registry UNKNOWN: {e}")))?;
    Ok((reg, auth))
}

/// gen3 `record_for`: the merged record's absolute path, or why there is none.
fn record_path(reg: &PyJson, name: &str) -> Result<String, Refusal> {
    let Some(rec) = object_at(reg, "projects").and_then(|p| p.get(name)).filter(|r| matches!(r, PyJson::Object(_))) else {
        return Err(Refusal::ValueError(format!("unknown project '{name}'")));
    };
    match rec.get("path").and_then(PyJson::as_str) {
        Some(path) if path.starts_with('/') => Ok(path.to_string()),
        _ => Err(Refusal::ValueError("project path is not an absolute identity".into())),
    }
}

/// gen3 `projectmove.authority_slot`: the authored key (name, path) owns, else the plain name when free, else the
/// path-stamped key.
fn authority_slot(auth: &PyJson, name: &str, path: &str) -> String {
    if let Ok((Some(key), _)) = authority_record(auth, name, Some(path), &mut Resolutions::default()) {
        return key;
    }
    if auth.get("projects").and_then(|p| p.get(name)).is_none() {
        name.to_string()
    } else {
        stamped_key(name, STAMP_SEP, Some(path))
    }
}

/// `auth["projects"][slot]`, made (`setdefault`) when absent; None when the population is not an object.
fn authored_slot<'a>(auth: &'a mut PyJson, slot: &str) -> Option<&'a mut PyJson> {
    if auth.get("projects").is_none() {
        auth.set("projects", PyJson::Object(Vec::new()));
    }
    let PyJson::Object(rows) = projection_object_mut(auth, "projects")? else { return None };
    if !rows.iter().any(|(k, _)| k == slot) {
        rows.push((slot.to_string(), PyJson::Object(Vec::new())));
    }
    rows.iter_mut().find(|(k, _)| k == slot).map(|(_, v)| v).filter(|v| matches!(v, PyJson::Object(_)))
}

/// `del d[key]` on an object.
fn remove(doc: &mut PyJson, key: &str) {
    if let PyJson::Object(pairs) = doc {
        pairs.retain(|(k, _)| k != key);
    }
}

/// One `fleet projects state NAME COLOUR` call: `colour` is a state colour or `clear`.
pub struct StateRequest<'a> {
    pub name: &'a str,
    pub colour: &'a str,
    pub reason: &'a str,
    pub by: &'a str,
    pub apply: bool,
}

/// The light before and after (an authored `state` object, or None for the scan's).
pub struct StateChange {
    pub was: Option<PyJson>,
    pub now: Option<PyJson>,
}

/// gen3 `cmd_state`'s write: author (or clear) one project's light in the authored layer, under the registry lock
/// when `apply`. A dry-run reads and plans the same way and writes nothing. An `--apply` that finds the light already
/// so answers `Unchanged`.
pub fn set_state(projection: &Path, authored: &Path, req: &StateRequest<'_>, lock_wait: Duration) -> Result<StateChange, Refusal> {
    let _guard = if req.apply { Some(lock(projection, lock_wait)?) } else { None };
    let (reg, mut auth) = read_merged(projection, authored)?;
    let path = record_path(&reg, req.name)?;
    let slot = authority_slot(&auth, req.name, &path);
    let malformed = || Refusal::ValueError("registry UNKNOWN: registry project population is malformed".into());
    let entry = authored_slot(&mut auth, &slot).ok_or_else(malformed)?;
    if entry.get("path").is_none() {
        entry.set("path", PyJson::str(&path));
    }
    let was = entry.get("state").cloned();
    let subject = format!("fleet projects state {}", req.name);
    let now = if req.colour == "clear" {
        if req.apply && was.is_none() {
            return Err(Refusal::Unchanged(format!("{subject}: already lit by the scan (no authored light): {UNCHANGED_TAIL}")));
        }
        remove(entry, "state");
        None
    } else {
        let said = PyJson::obj([
            ("colour", PyJson::str(req.colour)),
            ("reason", PyJson::str(req.reason)),
            ("by", PyJson::str(req.by)),
            ("ts", PyJson::int(crate::time::now() as i64)),
        ]);
        let same = was.as_ref().is_some_and(|w| ["colour", "reason", "by"].iter().all(|k| w.get(k) == said.get(k)));
        if req.apply && same {
            return Err(Refusal::Unchanged(format!("{subject}: already {} for that reason: {UNCHANGED_TAIL}", req.colour)));
        }
        entry.set("state", said.clone());
        Some(said)
    };
    if req.apply {
        write_json(authored, &auth).map_err(|e| Refusal::ValueError(format!("registry UNKNOWN: {e}")))?;
        record_light(projection.parent().unwrap_or(projection), req.name, was.as_ref(), now.as_ref(), req.by);
    }
    Ok(StateChange { was, now })
}

/// gen3 `record_light`: one `light` row on `<fleet global>/team-events.jsonl`, appended under its sibling lock. Best
/// effort, as gen3's: the authored write already stands.
fn record_light(fleet_global: &Path, name: &str, was: Option<&PyJson>, now: Option<&PyJson>, by: &str) {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    fn colour_of(v: Option<&PyJson>) -> &str {
        v.and_then(|s| s.get("colour")).and_then(PyJson::as_str).unwrap_or("(the scan's)")
    }
    let actor = now.and_then(|n| n.get("by")).and_then(PyJson::as_str).filter(|s| !s.is_empty()).unwrap_or(by);
    let ts = match now.and_then(|n| n.get("ts")) {
        Some(PyJson::Int(d)) => d.clone(),
        _ => (crate::time::now() as i64).to_string(),
    };
    let reason = now.and_then(|n| n.get("reason")).and_then(PyJson::as_str).unwrap_or("");
    let row = PyJson::obj([
        ("kind", PyJson::str("light")),
        ("project", PyJson::str(name)),
        ("v", PyJson::Null),
        ("by", PyJson::str(actor)),
        ("ts", PyJson::Int(ts)),
        ("reason", PyJson::str(reason)),
        ("diff", PyJson::Array(vec![PyJson::str(&format!("light {} → {}", colour_of(was), colour_of(now)))])),
        ("id", PyJson::str(&format!("light:{name}:{}", &uuid_hex()[..12]))),
    ]);
    let events = fleet_global.join("team-events.jsonl");
    let lock_path = PathBuf::from(format!("{}.lock", events.display()));
    let Ok(_guard) = LockGuard::exclusive_until(&lock_path, Instant::now() + Duration::from_secs(10), LOCK_POLL) else { return };
    let line = format!("{}\n", pyjson::dumps_spaced_utf8(&row));
    // fail-open-allow: gen3 record_light is best effort once the authored write stands
    if let Ok(mut fh) = std::fs::OpenOptions::new().append(true).create(true).mode(0o600).custom_flags(libc_nofollow()).open(&events) {
        let _ = fh.write_all(line.as_bytes());
    }
}

const fn libc_nofollow() -> i32 {
    0o400000
}

/// `uuid.uuid4().hex`: 32 lowercase hex digits from the kernel's random source.
fn uuid_hex() -> String {
    use std::io::Read as _;
    let mut buf = [0u8; 16];
    // fail-open-allow: uuid4 entropy: a failed read falls back to time and pid
    if std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut buf)).is_err() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        buf = (nanos ^ (u128::from(std::process::id()) << 64)).to_le_bytes();
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// `os.path.normpath` for an absolute POSIX path.
fn normalize_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    format!("/{}", parts.join("/"))
}

/// gen3 `projectmove.unaccountable_stamp`: an authored entry at `where_path` spelled like (name, where)'s legacy stamp
/// that nothing in the authored file proves was stamped.
fn unaccountable_stamp(auth: &PyJson, name: &str, where_path: &str) -> Option<String> {
    let key = stamped_key(name, LEGACY_STAMP_SEP, Some(where_path));
    let entry = auth.get("projects").and_then(|p| p.get(&key)).filter(|e| matches!(e, PyJson::Object(_)))?;
    if same_location(entry.get("path").and_then(PyJson::as_str), Some(where_path), &mut Resolutions::default())
        && proven_legacy_stamps(auth).get(&key) != Some(&(name.to_string(), where_path.to_string()))
    {
        return Some(key);
    }
    None
}

/// gen3 `projectmove.unowned`: an entry's members that are neither its path nor an authored field.
fn unowned(entry: Option<&PyJson>) -> Vec<(String, PyJson)> {
    match entry {
        Some(PyJson::Object(pairs)) => pairs.iter().filter(|(k, _)| k != "path" && !AUTHORED_FIELDS.contains(&k.as_str())).cloned().collect(),
        _ => Vec::new(),
    }
}

/// One `fleet projects repoint NAME --from SOURCE (--to TARGET | --undo)` call.
pub struct RepointRequest<'a> {
    pub name: &'a str,
    pub source: &'a str,
    pub target: Option<&'a str>,
    pub undo: bool,
    pub apply: bool,
}

/// gen3 `cmd_membership`'s repoint: re-key a project whose folder someone else moved (its source gone, its target
/// there), recording the move in its binding's transitions so `--undo` can walk it back; the authored fields that
/// migrate go with it. Returns the target. Under the registry lock when `apply`; a dry-run writes nothing.
pub fn repoint(projection: &Path, authored: &Path, req: &RepointRequest<'_>, lock_wait: Duration) -> Result<String, Refusal> {
    let err = |s: &str| Refusal::ValueError(s.to_string());
    let unknown = |e: String| Refusal::ValueError(format!("registry UNKNOWN: {e}"));
    let _guard = if req.apply { Some(lock(projection, lock_wait)?) } else { None };
    let (reg, mut auth) = read_merged(projection, authored)?;
    let (name, source) = (req.name, req.source);
    bindings(&auth).map_err(unknown)?;
    forgotten(&auth).map_err(unknown)?;
    let empty = PyJson::Object(Vec::new());
    let forgotten_rows = auth.get("forgotten_projects").cloned().unwrap_or_else(|| empty.clone());
    let binding_rows = auth.get("project_bindings").cloned().unwrap_or_else(|| empty.clone());
    if forgotten_rows.get(name).is_some() {
        return Err(err("project is forgotten; restore before repoint or undo"));
    }
    let Some(PyJson::Object(reg_projects)) = object_at(&reg, "projects").cloned() else {
        return Err(err("registry UNKNOWN: registry project population is malformed"));
    };
    let Some(rec) = reg_projects.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()).filter(|r| matches!(r, PyJson::Object(_))) else {
        return Err(Refusal::ValueError(format!("unknown project '{name}'")));
    };
    let cur_path = rec.get("path").and_then(PyJson::as_str);
    if cur_path != Some(source) {
        if req.apply && !req.undo {
            if let Some(t) = req.target.filter(|t| cur_path == Some(*t)) {
                return Err(Refusal::Unchanged(format!("fleet projects repoint {name}: already at {t}: {UNCHANGED_TAIL}")));
            }
        }
        return Err(err("expected source does not match current project path"));
    }
    let binding = binding_rows.get(name).cloned();
    let target = if req.undo {
        if req.target.is_some() || binding.is_none() {
            return Err(err("undo requires binding history and no target"));
        }
        match binding.as_ref().and_then(|b| b.get("transitions")) {
            Some(PyJson::Array(ts)) => ts.last().and_then(|t| t.get("from")).and_then(PyJson::as_str).map(str::to_string),
            _ => None,
        }
        .ok_or_else(|| err("undo requires binding history and no target"))?
    } else {
        req.target.unwrap_or("").to_string()
    };
    for p in [source, target.as_str()] {
        if !p.starts_with('/') || normalize_path(p) != p {
            return Err(err("source and target must be normalized absolute paths"));
        }
    }
    if source == target {
        return Err(err("source and target are identical"));
    }
    if !req.undo {
        match std::fs::canonicalize(source) {
            Ok(_) => return Err(err("source still exists; repoint requires a gone location")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Refusal::ValueError(format!("source path is UNKNOWN, not gone: {e}"))),
        }
    }
    let resolved = match std::fs::canonicalize(&target) {
        Ok(p) if !p.is_dir() => return Err(err("target is not a directory")),
        Ok(p) => Some(p.to_string_lossy().into_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !req.undo {
                return Err(err("target directory does not exist"));
            }
            None
        }
        Err(e) => return Err(Refusal::ValueError(format!("target path is UNKNOWN: {e}"))),
    };
    let mut candidates: Vec<(String, String)> = Vec::new();
    for (other, row) in &reg_projects {
        if let Some(p) = row.get("path").and_then(PyJson::as_str) {
            candidates.push((other.clone(), p.to_string()));
        }
    }
    if let PyJson::Object(rows) = &forgotten_rows {
        for (other, row) in rows {
            if let Some(p) = row.get("record").and_then(|r| r.get("path")).and_then(PyJson::as_str) {
                candidates.push((other.clone(), p.to_string()));
            }
        }
    }
    if let PyJson::Object(rows) = &binding_rows {
        for (other, b) in rows {
            if let Some(PyJson::Object(locs)) = b.get("locations") {
                candidates.extend(locs.iter().map(|(p, _)| (other.clone(), p.clone())));
            }
        }
    }
    for (other, path) in &candidates {
        if other == name || path.is_empty() {
            continue;
        }
        if *path == target {
            return Err(err("target location belongs to another project"));
        }
        if let (Some(res), Ok(rp)) = (resolved.as_ref(), std::fs::canonicalize(path)) {
            if rp.to_string_lossy() == res.as_str() {
                return Err(err("target aliases another project location"));
            }
        }
    }
    for where_p in [source, target.as_str()] {
        if let Some(stamp) = unaccountable_stamp(&auth, name, where_p) {
            return Err(Refusal::ValueError(format!(
                "authored entry '{stamp}' is recorded at {where_p} and is spelled like a historical path stamp of project {name} for that location, and nothing in the authored file records that stamping; the move would capture it as the project's own record, so repoint refused rather than recomputing it"
            )));
        }
    }
    let mut deps = Resolutions::default();
    let destination = authority_record(&auth, name, Some(&target), &mut deps).map_err(unknown)?.1.cloned();
    let departed = authority_record(&auth, name, Some(source), &mut deps).map_err(unknown)?.1.cloned();
    let baseline = binding.as_ref().and_then(|b| b.get("locations")).and_then(|l| l.get(&target)).cloned();
    let mut keep: Vec<(String, PyJson)> = Vec::new();
    let put = |keep: &mut Vec<(String, PyJson)>, k: &str, v: PyJson| match keep.iter_mut().find(|(have, _)| have == k) {
        Some(slot) => slot.1 = v,
        None => keep.push((k.to_string(), v)),
    };
    for &key in AUTHORED_FIELDS {
        if !NEVER_MIGRATED.contains(&key) {
            if let Some(v) = rec.get(key) {
                put(&mut keep, key, v.clone());
            }
        }
    }
    for &field in NEVER_MIGRATED {
        if let Some(v) = departed.as_ref().and_then(|d| d.get(field)).filter(|v| !matches!(v, PyJson::Null)) {
            put(&mut keep, field, v.clone());
        }
    }
    if let Some(dest @ PyJson::Object(_)) = destination.as_ref() {
        for &key in AUTHORED_FIELDS {
            if let Some(dv) = dest.get(key) {
                let kept = keep.iter().find(|(k, _)| k == key).map(|(_, v)| v);
                if baseline.as_ref().and_then(|b| b.get(key)) != Some(dv) && kept != Some(dv) {
                    return Err(err("destination authored fields conflict; repoint refused"));
                }
            }
        }
    }
    let mut bmap = match binding {
        Some(b @ PyJson::Object(_)) => b,
        _ => PyJson::obj([("path", PyJson::str(source)), ("locations", PyJson::Object(Vec::new())), ("transitions", PyJson::Array(Vec::new()))]),
    };
    if bmap.get("locations").is_none() {
        bmap.set("locations", PyJson::Object(Vec::new()));
    }
    if let Some(PyJson::Object(locs)) = projection_object_mut(&mut bmap, "locations") {
        match locs.iter_mut().find(|(k, _)| k == source) {
            Some(slot) => slot.1 = rec.clone(),
            None => locs.push((source.to_string(), rec.clone())),
        }
        if !locs.iter().any(|(k, _)| *k == target) {
            let mut fresh = PyJson::obj([
                ("name", PyJson::str(name)),
                ("path", PyJson::str(&target)),
                ("kind", PyJson::str("dir")),
                ("status", PyJson::str("active")),
                ("sessions", PyJson::Object(Vec::new())),
                ("last_seen", PyJson::Null),
            ]);
            if let Some(h) = rec.get("home") {
                fresh.set("home", h.clone());
            }
            locs.push((target.clone(), fresh));
        }
        if let Some((_, next)) = locs.iter_mut().find(|(k, _)| *k == target) {
            for &key in AUTHORED_FIELDS {
                remove(next, key);
            }
            for (k, v) in &keep {
                next.set(k, v.clone());
            }
        }
    }
    let generation = uuid_hex();
    let transition = PyJson::obj([
        ("from", PyJson::str(source)),
        ("to", PyJson::str(&target)),
        ("action", PyJson::str(if req.undo { "undo" } else { "repoint" })),
        ("generation", PyJson::str(&generation)),
        ("at", PyJson::str(&crate::time::iso_utc(crate::time::now()).unwrap_or_default())),
        ("record", rec.clone()),
    ]);
    if !matches!(bmap.get("transitions"), Some(PyJson::Array(_))) {
        bmap.set("transitions", PyJson::Array(Vec::new()));
    }
    if let Some(PyJson::Array(ts)) = projection_object_mut(&mut bmap, "transitions") {
        ts.push(transition);
    }
    bmap.set("path", PyJson::str(&target));
    bmap.set("generation", PyJson::str(&generation));
    if auth.get("project_bindings").is_none() {
        auth.set("project_bindings", PyJson::Object(Vec::new()));
    }
    if let Some(pb) = projection_object_mut(&mut auth, "project_bindings") {
        pb.set(name, bmap);
    }
    let slot = authority_slot(&auth, name, &target);
    let mut entry = PyJson::Object(unowned(departed.as_ref()));
    for (k, v) in &keep {
        entry.set(k, v.clone());
    }
    entry.set("path", PyJson::str(&target));
    if auth.get("projects").is_none() {
        auth.set("projects", PyJson::Object(Vec::new()));
    }
    if let Some(ep) = projection_object_mut(&mut auth, "projects") {
        ep.set(&slot, entry);
    }
    let mut check = PyJson::Object(reg_projects);
    apply_bindings(&mut check, &auth, &mut Resolutions::default()).map_err(unknown)?;
    if req.apply {
        write_json(authored, &auth).map_err(|e| Refusal::ValueError(format!("registry UNKNOWN: {e}")))?;
    }
    Ok(target)
}

/// gen3 `projectverbs.forget`: archive a gone registration under `forgotten_projects` in the authored layer; never
/// remove project data. Under the registry lock when `apply`; a dry-run writes nothing. An `--apply` on an already
/// forgotten registration answers `Unchanged`. Returns the archived record's path.
pub fn forget(projection: &Path, authored: &Path, name: &str, apply: bool, lock_wait: Duration) -> Result<String, Refusal> {
    let unknown = |e: String| Refusal::ValueError(format!("registry UNKNOWN: {e}"));
    let _guard = if apply { Some(lock(projection, lock_wait)?) } else { None };
    let (reg, mut auth) = read_merged(projection, authored)?;
    forgotten(&auth).map_err(unknown)?;
    if let Some(path) = auth
        .get("forgotten_projects")
        .and_then(|f| f.get(name))
        .and_then(|row| row.get("record"))
        .and_then(|r| r.get("path"))
        .and_then(PyJson::as_str)
    {
        if apply {
            return Err(Refusal::Unchanged(format!("fleet projects forget {name}: already forgotten ({path}): {UNCHANGED_TAIL}")));
        }
        return Ok(path.to_string());
    }
    let Some(mut archived) = object_at(&reg, "projects")
        .and_then(|p| p.get(name))
        .filter(|r| matches!(r, PyJson::Object(_)))
        .cloned()
    else {
        return Err(Refusal::ValueError(format!("unknown project '{name}'")));
    };
    let Some(path) = archived.get("path").and_then(PyJson::as_str).filter(|p| p.starts_with('/')).map(str::to_string) else {
        return Err(Refusal::ValueError("project path is not an absolute identity".into()));
    };
    match std::fs::canonicalize(&path) {
        Ok(_) => return Err(Refusal::ValueError("project path still exists; forget only accepts a gone entry".into())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Refusal::ValueError(format!("project path is UNKNOWN, not gone: {e}"))),
    }
    archived.set("name", PyJson::str(name));
    let (_key, entry) = authority_record(&auth, name, Some(&path), &mut Resolutions::default()).map_err(unknown)?;
    let entry = entry.filter(|e| matches!(e, PyJson::Object(_)));
    let mut authored_marks = Vec::new();
    for &field in NEVER_MIGRATED {
        if let Some(ev) = entry.and_then(|e| e.get(field)).filter(|v| !matches!(v, PyJson::Null)) {
            if archived.get(field).is_some_and(|av| py_equal(av, ev)) {
                authored_marks.push(PyJson::str(field));
            }
        } else {
            remove(&mut archived, field);
        }
    }
    let row = PyJson::obj([
        ("record", archived),
        ("forgotten_at", PyJson::str(&crate::time::iso_utc(crate::time::now()).unwrap_or_default())),
        (ARCHIVED_AUTHORED_KEY, PyJson::Array(authored_marks)),
    ]);
    if apply {
        if auth.get("forgotten_projects").is_none() {
            auth.set("forgotten_projects", PyJson::Object(Vec::new()));
        }
        if let Some(fp) = projection_object_mut(&mut auth, "forgotten_projects") {
            fp.set(name, row);
        }
        write_json(authored, &auth).map_err(|e| Refusal::ValueError(format!("registry UNKNOWN: {e}")))?;
    }
    Ok(path)
}

/// Author one key in the authored layer's `host` block under the shared registry lock (`<projection dir>/.state/registry.lock`,
/// gen3 `fleetd/frictiondial.py` `_host_locked`): reads the authored layer strictly, refuses a malformed `host` block
/// without writing, writes the updated layer atomically (`0o600`), and returns what `key` held before.
pub fn set_host_value(
    projection: &Path,
    authored: &Path,
    key: &str,
    value: PyJson,
    lock_wait: Duration,
) -> Result<Option<PyJson>, Refusal> {
    let _guard = lock(projection, lock_wait)?;
    let mut doc = read_layer(authored)?;
    if doc.get("host").is_none() {
        doc.set("host", PyJson::Object(Vec::new()));
    }
    let host = projection_object_mut(&mut doc, "host")
        .ok_or_else(|| Refusal::ValueError("ValueError: authored host block is malformed".into()))?;
    let was = host.get(key).cloned();
    host.set(key, value);
    write_json(authored, &doc)?;
    Ok(was)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("gen5-regwrite-unit-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn forget_dry_runs_archives_and_marks_authored_provenance() {
        let root = temp_root("forget");
        let existing = root.join("live");
        std::fs::create_dir_all(&existing).unwrap();
        let gone = root.join("gone");
        let proj = root.join("registry.json");
        let auth = root.join("registry-authored.json");
        let existing_s = existing.to_string_lossy().to_string();
        let gone_s = gone.to_string_lossy().to_string();

        let proj_doc = serde_json::json!({
            "version": 1,
            "projects": {
                "live": {"name": "live", "path": existing_s},
                "gone": {"name": "gone", "path": gone_s, "residency": {"value": "lan-only"}},
            }
        })
        .to_string();
        std::fs::write(&proj, proj_doc).unwrap();
        let auth_seed = serde_json::json!({
            "version": 1,
            "projects": {
                "gone": {
                    "path": gone_s,
                    "state": {"colour": "red", "reason": "x", "by": "o", "ts": 1},
                }
            }
        })
        .to_string();
        std::fs::write(&auth, &auth_seed).unwrap();

        let wait = Duration::from_secs(5);
        assert!(matches!(
            forget(&proj, &auth, "missing", false, wait),
            Err(Refusal::ValueError(s)) if s == "unknown project 'missing'"
        ));
        assert!(matches!(
            forget(&proj, &auth, "live", false, wait),
            Err(Refusal::ValueError(s)) if s == "project path still exists; forget only accepts a gone entry"
        ));

        // Dry-run returns path and writes nothing.
        assert_eq!(forget(&proj, &auth, "gone", false, wait).unwrap(), gone_s);
        assert_eq!(std::fs::read_to_string(&auth).unwrap(), auth_seed);

        // Apply archives under forgotten_projects with authored_fields provenance and strips unauthored NEVER_MIGRATED.
        assert_eq!(forget(&proj, &auth, "gone", true, wait).unwrap(), gone_s);
        let written: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&auth).unwrap()).unwrap();
        let row = &written["forgotten_projects"]["gone"];
        assert_eq!(row["record"]["name"], "gone");
        assert_eq!(row["record"]["path"], gone_s);
        assert_eq!(row["record"]["state"]["colour"], "red");
        assert!(row["record"].get("residency").is_none());
        assert_eq!(row["authored_fields"], serde_json::json!(["state"]));
        assert!(row["forgotten_at"].as_str().unwrap().ends_with('Z'));

        // Repeat: dry-run returns archived path; --apply returns Unchanged.
        assert_eq!(forget(&proj, &auth, "gone", false, wait).unwrap(), gone_s);
        assert!(matches!(
            forget(&proj, &auth, "gone", true, wait),
            Err(Refusal::Unchanged(s)) if s == format!("fleet projects forget gone: already forgotten ({gone_s}): {UNCHANGED_TAIL}")
        ));

        let _ = std::fs::remove_dir_all(&root);
    }
}
