
use crate::registry_read::{
    apply_bindings, authority_record, bindings, empty_registry, forgotten, merge_in_place,
    name_is_malformed, proven_legacy_stamps, same_location, stamped_key, Resolutions,
    ARCHIVED_AUTHORED_KEY, AUTHORED_FIELDS, LEGACY_STAMP_SEP, NEVER_MIGRATED, STAMP_SEP,
};
use fleetd_infra::child::bounded;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{create_private_dirs, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::pyjson::{self, PyJson};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const GLOBAL: &str = "_global";
const LOCK: &str = "registry.lock";
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
/// `gitident.GIT_DISCOVERY_BOUNDS`: the variables `scrub_git_env` keeps.
const KEEP: [&str; 2] = ["GIT_CEILING_DIRECTORIES", "GIT_DISCOVERY_ACROSS_FILESYSTEM"];
const LOCK_POLL: Duration = Duration::from_millis(50);
/// `unchanged.TAIL`: what every no-op answer ends with, word for word.
const UNCHANGED_TAIL: &str = "nothing was written and nobody was told";

pub struct Request<'a> {
    pub name: &'a str,
    pub path: &'a str,
    pub reason: &'a str,
    /// `--apply`: write the projection (under the lock). A preview (`false`) takes no lock and writes nothing.
    pub apply: bool,
    /// The digest a preview returned, echoed by `--apply`; a mismatch is "registry changed after preview".
    pub expect: Option<&'a str>,
}

#[derive(Debug)]
pub struct Plan {
    pub name: String,
    pub path: String,
    pub expect: String,
    pub record: PyJson,
}

#[derive(Debug)]
pub enum Refusal {
    ValueError(String),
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
    if !std::fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        return Err(Refusal::ValueError(format!("no folder stands at {path}")));
    }
    let (rc, root, why) = git(path, &["rev-parse", "--show-toplevel"]);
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
    // The projection's own row is a base for the record only at this path: at another one it is judged by the merged view
    // below, where a forgotten row is gone though an older forget left it in the file.
    let prior = object_at(&projection, "projects")
        .and_then(|p| p.get(name))
        .filter(|r| r.get("path").and_then(PyJson::as_str) == Some(path))
        .cloned();
    let read = digest(&projection, &auth);
    // `reg = merge(projection, auth)`: the strict merged view, over copies (the reads above stay raw for the digest).
    let mut reg = projection.clone();
    let mut auth_for_merge = auth.clone();
    let mut deps = Resolutions::default();
    merge_in_place(&mut reg, &mut auth_for_merge, &mut deps)
        .map_err(|e| Refusal::ValueError(format!("ValueError: {e}")))?;
    if let Some(rec) = object_at(&reg, "projects").and_then(|p| p.get(name)) {
        let holder = rec.get("path").and_then(PyJson::as_str);
        if holder != Some(path) {
            return Err(Refusal::ValueError(format!(
                "project name already binds another path: {name} is {}; free it with `fleet projects forget {name} --keep-log --apply`",
                holder.unwrap_or("a record without a path")
            )));
        }
    }
    if let Some(PyJson::Object(rows)) = object_at(&reg, "projects") {
        if rows.iter().any(|(key, row)| key != name && row.get("path").and_then(PyJson::as_str) == Some(path)) {
            return Err(Refusal::ValueError("checkout already registered under another project name".into()));
        }
    }
    let (_key, authored_rec) = authority_record(&auth, name, Some(path), &mut deps)
        .map_err(|e| Refusal::ValueError(format!("ValueError: {e}")))?;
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
    // A tombstone binds its own folder, never the word: a forgotten folder's archive and authored entry stand by path.
    let gone = forgotten_path(&auth, name);
    let authored_at = auth.get("projects").and_then(|p| p.get(name)).map(|e| e.get("path").and_then(PyJson::as_str));
    let others = authored_rec.is_none() && authored_at.is_some_and(|at| gone.is_none() || at != gone);
    if gone == Some(path) || others {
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
            create_private_dirs(dir).map_err(|e| Refusal::ValueError(format!("{}: {e}", fleetd_infra::unit_census::io_class(&e))))?;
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
        drop_replaced(&mut projection, &auth, name, path);
        write_json(projection_path, &projection)?;
    }
    Ok(Plan {
        name: name.to_string(),
        path: path.to_string(),
        expect: read,
        record,
    })
}

fn lock(projection: &Path, wait: Duration) -> Result<LockGuard, Refusal> {
    let parent = projection
        .parent()
        .ok_or_else(|| Refusal::ValueError("registry projection path has no parent directory".into()))?;
    let state = parent.join(".state");
    create_private_dirs(&state).map_err(|e| Refusal::ValueError(format!("{}: {e}", fleetd_infra::unit_census::io_class(&e))))?;
    let path = state.join(LOCK);
    let deadline = Instant::now() + wait;
    LockGuard::exclusive_until(&path, deadline, LOCK_POLL).map_err(|e| {
        if e.kind() == std::io::ErrorKind::TimedOut {
            Refusal::ValueError(format!(
                "{} is held by a registry writer (a scan or a repoint); apply again when it is done",
                path.display()
            ))
        } else {
            Refusal::ValueError(format!("{}: {e}", fleetd_infra::unit_census::io_class(&e)))
        }
    })
}

/// `lay.projection_raw()` / `lay.authored_raw()`: `_checked_value(pk.read_json(path, EMPTY, strict=True))`. The strict
/// layer read is shared (`registry_read::read_layer`); a missing file is the EMPTY layer there, and every failure is a
/// refusal here, mapped to this door's own `Refusal` sentence.
fn read_layer(path: &Path) -> Result<PyJson, Refusal> {
    crate::registry_read::read_layer(path).map_err(|e| Refusal::ValueError(e.0))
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

/// This process's REAL uid (Python `os.getuid`), from `/proc/self/status` on Linux, falling back to effective uid.
pub fn real_uid() -> u32 {
    #[cfg(target_os = "linux")]
    {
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
    #[cfg(not(target_os = "linux"))]
    {
        fleetd_infra::peer::effective_uid()
    }
}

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

fn record_path(reg: &PyJson, name: &str) -> Result<String, Refusal> {
    let Some(rec) = object_at(reg, "projects").and_then(|p| p.get(name)).filter(|r| matches!(r, PyJson::Object(_))) else {
        return Err(Refusal::ValueError(format!("unknown project '{name}'")));
    };
    match rec.get("path").and_then(PyJson::as_str) {
        Some(path) if path.starts_with('/') => Ok(path.to_string()),
        _ => Err(Refusal::ValueError("project path is not an absolute identity".into())),
    }
}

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

pub fn set_state(projection: &Path, authored: &Path, req: &StateRequest<'_>, lock_wait: Duration) -> Result<StateChange, Refusal> {
    let _guard = if req.apply { Some(lock(projection, lock_wait)?) } else { None };
    let mut auth = PyJson::Null;
    let entry = authored_of(projection, authored, req.name, &mut auth)?;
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

pub fn set_said(projection: &Path, authored: &Path, name: &str, text: &str, stuck: bool, by: &str, lock_wait: Duration) -> Result<(), Refusal> {
    let _guard = lock(projection, lock_wait)?;
    let mut auth = PyJson::Null;
    authored_of(projection, authored, name, &mut auth)?.set("said", PyJson::obj([
        ("text", PyJson::str(text)),
        ("stuck", PyJson::Bool(stuck)),
        ("by", PyJson::str(by)),
        ("ts", PyJson::int(crate::time::now() as i64)),
    ]));
    write_json(authored, &auth).map_err(|e| Refusal::ValueError(format!("registry UNKNOWN: {e}")))
}

/// Bind project `name` to a Claude account of its own, or (None) take the binding off: the field `credhome` {value: the account
/// folder, key: the name of its API key's secret, where it has one, reason, by, ts}, which `fleet projects credhome` lists and
/// every start reads (fleetd-seats ownaccount.rs). The caller asked who may write it. -> what stood there, to be put back as it was.
pub fn set_credhome(projection: &Path, authored: &Path, name: &str, bound: Option<PyJson>, lock_wait: Duration) -> Result<Option<PyJson>, Refusal> {
    let _guard = lock(projection, lock_wait)?;
    let mut auth = PyJson::Null;
    let entry = authored_of(projection, authored, name, &mut auth)?;
    let was = entry.get("credhome").cloned();
    match bound {
        None => remove(entry, "credhome"),
        Some(bound) => entry.set("credhome", bound),
    }
    write_json(authored, &auth).map_err(|e| Refusal::ValueError(format!("registry UNKNOWN: {e}")))?;
    Ok(was)
}

/// The binding [`set_credhome`] writes now, by `by`.
pub fn credhome(home: &str, key: Option<&str>, reason: &str, by: &str) -> PyJson {
    let mut said = PyJson::obj([("value", PyJson::str(home)), ("reason", PyJson::str(reason)), ("by", PyJson::str(by)), ("ts", PyJson::int(crate::time::now() as i64))]);
    if let Some(key) = key { said.set("key", PyJson::str(key)); }
    said
}

/// Project `name`'s own entry of the authored layer, which is read into `auth`; begun with its path where none stands.
fn authored_of<'a>(projection: &Path, authored: &Path, name: &str, auth: &'a mut PyJson) -> Result<&'a mut PyJson, Refusal> {
    let (reg, read) = read_merged(projection, authored)?;
    *auth = read;
    let path = record_path(&reg, name)?;
    let slot = authority_slot(auth, name, &path);
    let malformed = || Refusal::ValueError("registry UNKNOWN: registry project population is malformed".into());
    let entry = authored_slot(auth, &slot).ok_or_else(malformed)?;
    if entry.get("path").is_none() {
        entry.set("path", PyJson::str(&path));
    }
    Ok(entry)
}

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
    if forgotten_rows.get(name).is_some() && !listed(&reg, name) {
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

/// The folder `name`'s tombstone stands for.
fn forgotten_path<'a>(auth: &'a PyJson, name: &str) -> Option<&'a str> {
    auth.get("forgotten_projects")?.get(name)?.get("record")?.get("path")?.as_str()
}

/// Whether the merged view lists `name`: a forgotten name taken by another folder is a live project again.
fn listed(reg: &PyJson, name: &str) -> bool {
    object_at(reg, "projects").and_then(|p| p.get(name)).is_some()
}

/// The word was taken by a second folder that is now forgotten too: the older archive moves to the path-stamped key,
/// where it can still be restored, before the newer one is written under the name.
fn set_aside(forgotten: &mut PyJson, name: &str, newer: &str) {
    let Some(mut row) = forgotten.get(name).cloned() else { return };
    let Some(older) = row.get("record").and_then(|r| r.get("path")).and_then(PyJson::as_str).filter(|p| *p != newer) else { return };
    let key = stamped_key(name, LEGACY_STAMP_SEP, Some(older));
    if let Some(record) = projection_object_mut(&mut row, "record") {
        record.set("name", PyJson::str(&key));
    }
    forgotten.set(&key, row);
}

/// `name` now stands for `path`, or nothing does (""): a forgotten name of that folder leaves the projection in the same
/// write. The build client, the teams and the tasks read that file alone, and know nothing of what is forgotten. A name whose
/// tombstone stands for another folder is a live project again, and stays.
fn drop_replaced(projection: &mut PyJson, auth: &PyJson, name: &str, path: &str) {
    if let Some(PyJson::Object(rows)) = projection_object_mut(projection, "projects") {
        rows.retain(|(key, row)| key == name || row.get("path").and_then(PyJson::as_str) != Some(path) || forgotten_path(auth, key) != Some(path));
    }
}

/// Where a tombstone keeps the authored entry as it stood.
const ARCHIVED_ENTRY: &str = "authored_entry";

/// The authored entry of `name`, forgotten at `path`, moves into its tombstone whole: the teams are read from the authored
/// projects alone, and one that stays there has a lead for a project nobody knows. Whether one stood.
fn take_entry(auth: &mut PyJson, name: &str, path: &str) -> Result<bool, String> {
    let mut stood = false;
    while let (Some(key), Some(entry)) = authority_record(auth, name, Some(path), &mut Resolutions::default())? {
        let entry = entry.clone();
        let Some(row) = projection_object_mut(auth, "forgotten_projects").and_then(|f| projection_object_mut(f, name)) else { break };
        row.set(ARCHIVED_ENTRY, entry);
        if let Some(projects) = projection_object_mut(auth, "projects") { remove(projects, &key); }
        stood = true;
    }
    Ok(stood)
}

/// Where the folder is gone the row stays: by it the sweep asks fabd again for rights it could not take back
/// (gc_work.rs `forget_gone`).
fn drop_forgotten(projection: &Path, auth: &PyJson, path: &str) -> Result<(), Refusal> {
    let was = read_layer(projection)?;
    let mut now = was.clone();
    drop_replaced(&mut now, auth, "", path);
    if py_equal(&was, &now) { return Ok(()); }
    write_json(projection, &now).map_err(|e| Refusal::ValueError(format!("registry UNKNOWN: {e}")))
}

pub fn forget(projection: &Path, authored: &Path, name: &str, apply: bool, lock_wait: Duration) -> Result<String, Refusal> {
    archive(projection, authored, name, apply, lock_wait, false)
}

/// The same for a project whose folder still stands: a person takes back what `fleet projects add` wrote. A sweep that
/// looks for gone folders asks [`forget`].
pub fn forget_standing(projection: &Path, authored: &Path, name: &str, apply: bool, lock_wait: Duration) -> Result<String, Refusal> {
    archive(projection, authored, name, apply, lock_wait, true)
}

fn archive(projection: &Path, authored: &Path, name: &str, apply: bool, lock_wait: Duration, standing: bool) -> Result<String, Refusal> {
    let unknown = |e: String| Refusal::ValueError(format!("registry UNKNOWN: {e}"));
    let _guard = if apply { Some(lock(projection, lock_wait)?) } else { None };
    let (reg, mut auth) = read_merged(projection, authored)?;
    forgotten(&auth).map_err(unknown)?;
    if let Some(path) = forgotten_path(&auth, name).filter(|_| !listed(&reg, name)) {
        if apply {
            let path = &path.to_string();
            if take_entry(&mut auth, name, path).map_err(unknown)? {
                write_json(authored, &auth).map_err(|e| Refusal::ValueError(format!("registry UNKNOWN: {e}")))?;
            }
            if standing { drop_forgotten(projection, &auth, path)?; }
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
        Ok(_) if standing => {}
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
            set_aside(fp, name, &path);
            fp.set(name, row);
        }
        take_entry(&mut auth, name, &path).map_err(unknown)?;
        write_json(authored, &auth).map_err(|e| Refusal::ValueError(format!("registry UNKNOWN: {e}")))?;
        if standing { drop_forgotten(projection, &auth, &path)?; }
    }
    Ok(path)
}

pub fn restore(projection: &Path, authored: &Path, name: &str, apply: bool, lock_wait: Duration) -> Result<String, Refusal> {
    let unknown = |e: String| Refusal::ValueError(format!("registry UNKNOWN: {e}"));
    let unknown_refusal = |e: Refusal| {
        Refusal::ValueError(format!("registry UNKNOWN: {}", e.to_string().trim_start_matches("ValueError: ")))
    };
    let _guard = if apply { Some(lock(projection, lock_wait)?) } else { None };
    let mut auth = read_layer(authored).map_err(unknown_refusal)?;
    forgotten(&auth).map_err(unknown)?;
    let Some(row) = auth.get("forgotten_projects").and_then(|f| f.get(name)).cloned() else {
        if apply {
            let mut merged = read_layer(projection).map_err(unknown_refusal)?;
            let mut auth_for_merge = auth.clone();
            merge_in_place(&mut merged, &mut auth_for_merge, &mut Resolutions::default()).map_err(unknown)?;
            if let Some(path) = object_at(&merged, "projects")
                .and_then(|p| p.get(name))
                .and_then(|s| s.get("path"))
                .and_then(PyJson::as_str)
                .filter(|p| !p.is_empty())
            {
                return Err(Refusal::Unchanged(format!(
                    "fleet projects restore {name}: already registered ({path}): {UNCHANGED_TAIL}"
                )));
            }
        }
        return Err(Refusal::ValueError(format!("project '{name}' has no forgotten archive")));
    };
    let mut reg = read_layer(projection).map_err(unknown_refusal)?;
    let Some(rec) = row.get("record").filter(|r| matches!(r, PyJson::Object(_))) else {
        return Err(unknown("forgotten project archive is malformed".into()));
    };
    let Some(rec_path) = rec.get("path").and_then(PyJson::as_str).filter(|p| !p.is_empty()).map(str::to_string) else {
        return Err(unknown("forgotten project archive is malformed".into()));
    };
    let mut merged = reg.clone();
    let mut auth_for_merge = auth.clone();
    merge_in_place(&mut merged, &mut auth_for_merge, &mut Resolutions::default()).map_err(unknown)?;
    if let Some(PyJson::Object(active)) = object_at(&merged, "projects") {
        for (other, incumbent) in active {
            let inc_path = incumbent.get("path").and_then(PyJson::as_str);
            if other == name && inc_path != Some(rec_path.as_str()) {
                return Err(Refusal::ValueError("project name now belongs to a different path; restore refused".into()));
            }
            if other != name && inc_path == Some(rec_path.as_str()) {
                return Err(Refusal::ValueError("project path now belongs to a different name; restore refused".into()));
            }
        }
    }
    let (_key, entry) = authority_record(&auth, name, Some(&rec_path), &mut Resolutions::default()).map_err(unknown)?;
    let entry = entry.or_else(|| row.get(ARCHIVED_ENTRY)).filter(|e| matches!(e, PyJson::Object(_))).cloned();
    let marked: Vec<&str> = match row.get(ARCHIVED_AUTHORED_KEY) {
        Some(PyJson::Array(items)) => items.iter().filter_map(PyJson::as_str).collect(),
        _ => Vec::new(),
    };
    let keep: Vec<(&str, PyJson)> = AUTHORED_FIELDS
        .iter()
        .copied()
        .filter(|key| !NEVER_MIGRATED.contains(key) || marked.contains(key))
        .filter_map(|key| rec.get(key).map(|v| (key, v.clone())))
        .collect();
    let unmarked: Vec<(&str, PyJson)> = NEVER_MIGRATED
        .iter()
        .copied()
        .filter(|key| !marked.contains(key))
        .filter_map(|key| rec.get(key).filter(|v| !matches!(v, PyJson::Null)).map(|v| (key, v.clone())))
        .collect();
    if entry.as_ref().is_some_and(|e| keep.iter().any(|(k, v)| e.get(k).is_some_and(|ev| !py_equal(ev, v)))) {
        return Err(Refusal::ValueError("archived authored fields conflict with current authority; restore refused".into()));
    }
    if apply {
        let mut projected = match rec {
            PyJson::Object(pairs) => PyJson::Object(
                pairs.iter().filter(|(k, _)| !AUTHORED_FIELDS.contains(&k.as_str())).cloned().collect(),
            ),
            _ => PyJson::Object(Vec::new()),
        };
        let standing = object_at(&reg, "projects")
            .and_then(|p| p.get(name))
            .filter(|r| matches!(r, PyJson::Object(_)))
            .cloned();
        for &field in NEVER_MIGRATED {
            if keep.iter().any(|(k, v)| *k == field && !matches!(v, PyJson::Null)) {
                continue;
            }
            if let Some(sv) = standing.as_ref().and_then(|s| s.get(field)).filter(|v| !matches!(v, PyJson::Null)) {
                projected.set(field, sv.clone());
            } else if let Some((_, uv)) = unmarked.iter().find(|(k, _)| *k == field) {
                projected.set(field, uv.clone());
            }
        }
        ensure_projects(&mut reg);
        if let Some(rp) = projection_object_mut(&mut reg, "projects") {
            rp.set(name, projected);
        }
        drop_replaced(&mut reg, &auth, name, &rec_path);
        write_json(projection, &reg).map_err(|e| Refusal::ValueError(format!("registry UNKNOWN: {e}")))?;
        if !keep.is_empty() || entry.is_some() {
            let slot = authority_slot(&auth, name, &rec_path);
            let mut updated = entry.unwrap_or_else(|| PyJson::Object(Vec::new()));
            for (key, value) in &keep {
                updated.set(key, value.clone());
            }
            updated.set("path", PyJson::str(&rec_path));
            ensure_projects(&mut auth);
            if let Some(ep) = projection_object_mut(&mut auth, "projects") {
                ep.set(&slot, updated);
            }
        }
        if let Some(fp) = projection_object_mut(&mut auth, "forgotten_projects") {
            remove(fp, name);
        }
        write_json(authored, &auth).map_err(|e| Refusal::ValueError(format!("registry UNKNOWN: {e}")))?;
    }
    Ok(rec_path)
}

/// What [`unregister_clone`] takes out of `registry.json`, or would: the rows, and those among them that it ends itself.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Unregistered {
    pub rows: Vec<String>,
    pub scan_made: Vec<String>,
}

/// A registered parent checks clone layout before the caller's own check. Keep that failure
/// distinct so both checks can report the same category without parsing private diagnostics.
#[derive(Debug)]
pub enum CloneRefusal {
    NotAClone(Refusal),
    Registry(Refusal),
}

impl From<Refusal> for CloneRefusal {
    fn from(reason: Refusal) -> Self {
        Self::Registry(reason)
    }
}

/// Remove a standalone clone's projection entries from `registry.json` under the shared registry lock. Somebody's registration
/// refuses: it ends by `forget` or an authored `retired`. A row that a scan of the disk made ends here, when nothing names the
/// project: no authored record (team, light, gate), binding, session, land setting (`land`: the words of land.next.*), and
/// nothing `used` knows (the caller's look at seats and session folders; what does not read is an Err).
/// Refuses too when the clone contains another registered checkout, or sits inside a registered parent unless `real_path`
/// (on disk now at `at`) owns its own `.git` directory and no enclosing git repository tracks it.
///
/// With `apply == false` the same checks run without the lock and without a write.
#[allow(clippy::too_many_arguments)]
pub fn unregister_clone(
    projection: &Path,
    authored: &Path,
    real_path: &Path,
    at: &Path,
    land: &[String],
    used: &dyn Fn(&str) -> Result<Option<String>, String>,
    apply: bool,
    lock_wait: Duration,
) -> Result<Unregistered, CloneRefusal> {
    let unknown = |e: String| Refusal::ValueError(format!("registry UNKNOWN: {e}"));
    let _guard = if apply { Some(lock(projection, lock_wait)?) } else { None };
    let mut proj = read_layer(projection)?;
    let auth = read_layer(authored)?;
    forgotten(&auth).map_err(unknown)?;

    let mut merged = proj.clone();
    let mut auth_for_merge = auth.clone();
    let mut deps = Resolutions::default();
    merge_in_place(&mut merged, &mut auth_for_merge, &mut deps).map_err(unknown)?;

    // The clone may have been moved aside already, so a folder that is gone is read through its parent's real path.
    let resolve_entry = |raw: &str| -> PathBuf {
        let plain = PathBuf::from(normalize_path(raw));
        std::fs::canonicalize(raw)
            .ok()
            .or_else(|| Some(std::fs::canonicalize(plain.parent()?).ok()?.join(plain.file_name()?)))
            .unwrap_or(plain)
    };

    let mut out = Unregistered::default();
    if let Some(PyJson::Object(active)) = object_at(&merged, "projects") {
        for (name, rec) in active {
            let Some(raw) = rec.get("path").and_then(PyJson::as_str).filter(|p| !p.is_empty()) else {
                continue;
            };
            let entry_path = resolve_entry(raw);
            if entry_path != real_path {
                if real_path.starts_with(&entry_path) {
                    check_registered_parent(name, &entry_path, real_path, at)?;
                    continue;
                }
                if entry_path.starts_with(real_path) {
                    return Err(Refusal::ValueError(format!(
                        "target {} contains registered project '{name}' ({})",
                        real_path.display(),
                        entry_path.display()
                    )).into());
                }
                continue;
            }
            let set = |of: &PyJson, field: &str| of.get(field).is_some_and(|v| !matches!(v, PyJson::Null | PyJson::Bool(false)));
            let entry = authority_record(&auth, name, Some(raw), &mut Resolutions::default()).map_err(unknown)?.1;
            // A scan stamps `first_seen` and says "shelf"; `fleet projects add` says "active".
            let scan_made = set(rec, "first_seen") && rec.get("status").and_then(PyJson::as_str) == Some("shelf");
            let named = if land.iter().any(|word| word.split('=').next().map(str::trim) == Some(name) || word.contains(raw)) {
                Some("a land setting names it".to_owned())
            } else if set(rec, "retired") {
                entry.filter(|e| !set(e, "retired") && AUTHORED_FIELDS.iter().any(|f| set(e, f))).map(|_| "it has an authored record".to_owned())
            } else if !scan_made {
                Some("somebody registered it".to_owned())
            } else if entry.is_some() || auth.get("project_bindings").and_then(|b| b.get(name)).is_some() {
                Some("a scan made the row, but it has an authored record".to_owned())
            } else if set(rec, "last_seen") || rec.get("sessions").is_some_and(|s| !matches!(s, PyJson::Object(rows) if rows.is_empty())) {
                Some("a scan made the row, but it saw sessions in it".to_owned())
            } else {
                let by = used(name).map_err(unknown)?;
                if by.is_none() {
                    out.scan_made.push(name.clone());
                }
                by.map(|by| format!("a scan made the row, but {by}"))
            };
            if let Some(why) = named {
                return Err(Refusal::ValueError(format!(
                    "'{name}' is a registered project at {} ({why}); unregister it first with `fleet projects forget {name} --apply`",
                    real_path.display()
                )).into());
            }
        }
    }

    if let Some(PyJson::Object(rows)) = object_at(&proj, "projects") {
        for (key, rec) in rows {
            if let Some(raw) = rec.get("path").and_then(PyJson::as_str).filter(|p| !p.is_empty()) {
                if Path::new(raw) == real_path || resolve_entry(raw) == real_path {
                    out.rows.push(key.clone());
                }
            }
        }
    }
    out.rows.sort();
    out.rows.dedup();

    if apply && !out.rows.is_empty() {
        if let Some(PyJson::Object(rows)) = projection_object_mut(&mut proj, "projects") {
            rows.retain(|(key, _)| !out.rows.contains(key));
        }
        write_json(projection, &proj).map_err(|e| Refusal::ValueError(format!("registry UNKNOWN: {e}")))?;
    }
    Ok(out)
}

fn check_registered_parent(name: &str, entry_path: &Path, real_path: &Path, at: &Path) -> Result<(), CloneRefusal> {
    let refuse = |detail: &str| {
        Refusal::ValueError(format!(
            "target {} is inside registered project '{name}' ({}): {detail}",
            real_path.display(),
            entry_path.display()
        ))
    };
    let Ok(rel) = real_path.strip_prefix(entry_path) else {
        return Err(refuse("cannot resolve relative path under registered parent").into());
    };
    if rel.as_os_str().is_empty() || rel.components().any(|c| c.as_os_str() == ".git") {
        return Err(refuse("target sits inside parent's .git directory").into());
    }
    standalone_git(at).map_err(|e| CloneRefusal::NotAClone(refuse(&e)))?;
    check_not_owned_by_repo(entry_path, real_path, &refuse)?;
    if let Some(parent) = real_path.parent().filter(|p| *p != entry_path) {
        check_not_owned_by_repo(parent, real_path, &refuse)?;
    }
    Ok(())
}

/// Whether the folder at `at` is a git checkout with a `.git` directory of its own: Ok(false), or Ok(true) for one of which only
/// the hooks folders are left. Err: why not.
pub fn standalone_git(at: &Path) -> Result<bool, String> {
    let dot_git = at.join(".git");
    match std::fs::symlink_metadata(&dot_git) {
        Ok(m) if m.file_type().is_symlink() => return Err("target has a symlinked .git".into()),
        Ok(m) if !m.is_dir() => return Err("target .git is not a directory (linked worktree or submodule)".into()),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err("target has no standalone .git directory".into()),
        Err(e) => return Err(format!("cannot inspect target .git: {e}")),
    }
    match std::fs::symlink_metadata(dot_git.join("commondir")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => return Err("target shares another repository's git directory".into()),
        Err(e) => return Err(format!("cannot inspect target .git/commondir: {e}")),
    }
    if is_hooks_only_shell(at)? {
        return Ok(true);
    }
    let real = |path: &Path| std::fs::canonicalize(path).map_err(|e| format!("cannot canonicalize {}: {e}", path.display()));
    let (rc, out, err) = git_scrubbed(
        at,
        &["rev-parse", "--is-bare-repository", "--show-toplevel", "--path-format=absolute", "--git-dir", "--git-common-dir"],
    )
    .map_err(|e| format!("cannot inspect target git repository: {e}"))?;
    let err = non_hint_stderr(&err);
    let lines: Vec<&str> = out.lines().collect();
    if rc != Some(0) || !err.is_empty() || lines.len() != 4 {
        let why = if err.is_empty() { format!("rc {rc:?}") } else { err };
        return Err(format!("target is not a standalone git checkout ({why})"));
    }
    let own = real(at)?;
    if lines[0] != "false" || real(Path::new(lines[1]))? != own || [lines[2], lines[3]].iter().any(|dir| real(Path::new(dir)).ok() != Some(own.join(".git"))) {
        return Err("target is not a standalone git repository root".into());
    }
    Ok(false)
}

fn is_hooks_only_shell(at: &Path) -> Result<bool, String> {
    let names = |dir: &Path| -> Result<Vec<std::ffi::OsString>, String> {
        let rows = std::fs::read_dir(dir).and_then(|rows| rows.map(|row| Ok(row?.file_name())).collect());
        rows.map_err(|e| format!("cannot read {}: {e}", dir.display()))
    };
    if names(at)? != [".git"] {
        return Ok(false);
    }
    let inner = names(&at.join(".git"))?;
    Ok(!inner.is_empty() && inner.iter().all(|n| n == "hooks" || n == "fab-hooks"))
}

fn has_dot_git_on_chain(dir: &Path) -> Result<bool, String> {
    let meta = std::fs::metadata(dir).map_err(|e| format!("cannot inspect {}: {e}", dir.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    let dev = meta.dev();
    for anc in dir.ancestors() {
        if anc != dir {
            match std::fs::metadata(anc) {
                Ok(m) if m.dev() != dev => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        match std::fs::symlink_metadata(anc.join(".git")) {
            Ok(_) => return Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) if anc == dir => return Err(format!("cannot inspect {}: {e}", anc.join(".git").display())),
            Err(_) => return Ok(true),
        }
    }
    Ok(false)
}

fn check_not_owned_by_repo(probe_dir: &Path, real_path: &Path, refuse: &dyn Fn(&str) -> Refusal) -> Result<(), Refusal> {
    let has_dot_git = has_dot_git_on_chain(probe_dir).map_err(|e| refuse(&e))?;
    let (rc, out, err) = git_scrubbed(probe_dir, &["rev-parse", "--path-format=absolute", "--git-dir"])
        .map_err(|e| refuse(&format!("cannot inspect parent git repository: {e}")))?;
    if rc == Some(128) && !has_dot_git && out.trim().is_empty() && err.contains("not a git repository") {
        return Ok(());
    }
    let clean_err = non_hint_stderr(&err);
    if rc != Some(0) || !clean_err.is_empty() || out.trim().is_empty() {
        let why = if clean_err.is_empty() { format!("rc {rc:?}") } else { clean_err };
        return Err(refuse(&format!("cannot inspect parent git repository ({why})")));
    }

    let (brc, bout, berr) = git_scrubbed(probe_dir, &["rev-parse", "--is-bare-repository", "--is-inside-work-tree"])
        .map_err(|e| refuse(&format!("cannot inspect parent git repository: {e}")))?;
    let berr = non_hint_stderr(&berr);
    let blines: Vec<&str> = bout.lines().collect();
    if brc != Some(0) || !berr.is_empty() || blines.len() != 2 {
        let why = if berr.is_empty() { format!("rc {brc:?}") } else { berr };
        return Err(refuse(&format!("cannot inspect parent git repository ({why})")));
    }
    if blines[0] != "false" || blines[1] != "true" {
        return Err(refuse("parent is a bare or git-dir repository"));
    }

    let (prc, pout, perr) = git_scrubbed(
        probe_dir,
        &["rev-parse", "--show-toplevel", "--path-format=absolute", "--git-dir", "--git-common-dir"],
    )
    .map_err(|e| refuse(&format!("cannot inspect parent git repository: {e}")))?;
    let perr = non_hint_stderr(&perr);
    let plines: Vec<&str> = pout.lines().collect();
    if prc != Some(0) || !perr.is_empty() || plines.len() != 3 {
        let why = if perr.is_empty() { format!("rc {prc:?}") } else { perr };
        return Err(refuse(&format!("cannot resolve parent git paths ({why})")));
    }
    let top_real = std::fs::canonicalize(plines[0]).map_err(|e| refuse(&format!("cannot canonicalize parent toplevel: {e}")))?;
    let git_real = std::fs::canonicalize(plines[1]).map_err(|e| refuse(&format!("cannot canonicalize parent git-dir: {e}")))?;
    let common_real = std::fs::canonicalize(plines[2]).map_err(|e| refuse(&format!("cannot canonicalize parent git-common-dir: {e}")))?;
    if real_path == git_real || real_path.starts_with(&git_real) || real_path == common_real || real_path.starts_with(&common_real) {
        return Err(refuse("target sits inside parent's git directory"));
    }
    let Ok(rel_from_top) = real_path.strip_prefix(&top_real) else {
        return Err(refuse("cannot resolve target relative to parent repository root"));
    };
    if rel_from_top.as_os_str().is_empty() {
        return Err(refuse("target matches parent repository root"));
    }

    // 1. Tracked in parent's index (files, directories, or 160000 gitlinks/submodules).
    let (lrc, lout, lerr) = git_scrubbed_os(
        &top_real,
        &[std::ffi::OsStr::new("ls-files"), std::ffi::OsStr::new("-z"), std::ffi::OsStr::new("--"), rel_from_top.as_os_str()],
    )
    .map_err(|e| refuse(&format!("cannot check parent git index: {e}")))?;
    let lerr = non_hint_stderr(&lerr);
    if lrc != Some(0) || !lerr.is_empty() {
        let why = if lerr.is_empty() { format!("rc {lrc:?}") } else { lerr };
        return Err(refuse(&format!("cannot check parent git index ({why})")));
    }
    if !lout.is_empty() {
        return Err(refuse("target is tracked in parent's git index"));
    }

    // 2. Tracked in parent's HEAD (catches staged deletions like `git rm --cached`).
    let (hrc, _hout, herr) = git_scrubbed(&top_real, &["rev-parse", "--verify", "-q", "HEAD^{commit}"])
        .map_err(|e| refuse(&format!("cannot check parent HEAD: {e}")))?;
    let herr = non_hint_stderr(&herr);
    if hrc == Some(0) && herr.is_empty() {
        let (trc, tout, terr) = git_scrubbed_os(
            &top_real,
            &[
                std::ffi::OsStr::new("ls-tree"),
                std::ffi::OsStr::new("-z"),
                std::ffi::OsStr::new("HEAD"),
                std::ffi::OsStr::new("--"),
                rel_from_top.as_os_str(),
            ],
        )
        .map_err(|e| refuse(&format!("cannot check parent HEAD tree: {e}")))?;
        let terr = non_hint_stderr(&terr);
        if trc != Some(0) || !terr.is_empty() {
            let why = if terr.is_empty() { format!("rc {trc:?}") } else { terr };
            return Err(refuse(&format!("cannot check parent HEAD tree ({why})")));
        }
        if !tout.is_empty() {
            return Err(refuse("target is tracked in parent's HEAD"));
        }
    } else if hrc == Some(1) && herr.is_empty() {
        let (src, sout, serr) = git_scrubbed(&top_real, &["symbolic-ref", "-q", "HEAD"])
            .map_err(|e| refuse(&format!("cannot check parent HEAD: {e}")))?;
        let serr = non_hint_stderr(&serr);
        let sym = sout.trim();
        let missing = |base: &Path| {
            matches!(std::fs::symlink_metadata(base.join(sym)), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        };
        if src != Some(0) || !serr.is_empty() || !sym.starts_with("refs/") || !missing(&git_real) || !missing(&common_real) {
            return Err(refuse("cannot verify parent HEAD"));
        }
    } else {
        let why = if herr.is_empty() { format!("rc {hrc:?}") } else { herr };
        return Err(refuse(&format!("cannot verify parent HEAD ({why})")));
    }

    // 3. Declared as a submodule in parent's `.gitmodules`.
    match std::fs::symlink_metadata(top_real.join(".gitmodules")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(refuse(&format!("cannot inspect parent .gitmodules: {e}"))),
        Ok(_) => {
            let (mrc, mout, merr) = git_scrubbed(
                &top_real,
                &["config", "--file", ".gitmodules", "--null", "--get-regexp", "^submodule\\..*\\.path$"],
            )
            .map_err(|e| refuse(&format!("cannot inspect parent .gitmodules: {e}")))?;
            let merr = non_hint_stderr(&merr);
            if mrc == Some(0) && merr.is_empty() {
                for entry in mout.split('\0').filter(|e| !e.is_empty()) {
                    let Some((_, raw_sub)) = entry.split_once('\n') else {
                        return Err(refuse("unreadable entry in parent .gitmodules"));
                    };
                    let mut norm = PathBuf::new();
                    for comp in Path::new(raw_sub).components() {
                        match comp {
                            std::path::Component::CurDir => {}
                            other => norm.push(other.as_os_str()),
                        }
                    }
                    if !norm.as_os_str().is_empty()
                        && (rel_from_top == norm || rel_from_top.starts_with(&norm) || norm.starts_with(rel_from_top))
                    {
                        return Err(refuse("target is declared in parent's .gitmodules"));
                    }
                }
            } else if !(mrc == Some(1) && merr.is_empty() && mout.is_empty()) {
                let why = if merr.is_empty() { format!("rc {mrc:?}") } else { merr };
                return Err(refuse(&format!("cannot inspect parent .gitmodules ({why})")));
            }
        }
    }
    Ok(())
}

/// What git said on stderr but its hints.
pub fn non_hint_stderr(err: &str) -> String {
    err.lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with("hint:"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn git_scrubbed(path: &Path, args: &[&str]) -> Result<(Option<i32>, String, String), String> {
    let os_args: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
    git_scrubbed_os(path, &os_args)
}

fn git_scrubbed_os(path: &Path, args: &[&std::ffi::OsStr]) -> Result<(Option<i32>, String, String), String> {
    let mut cmd = Command::new("git");
    cmd.arg("--literal-pathspecs").arg("-C").arg(path).args(["-c", "core.fsmonitor=false"]).args(args);
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(&k);
        }
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    match bounded(&mut cmd, None, GIT_TIMEOUT) {
        Ok(got) if got.finished() => Ok((got.code(), got.out_text(), got.err_text())),
        Ok(_) => Err("git did not answer inside its bound".to_string()),
        Err(e) => Err(e.to_string()),
    }
}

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
        let dir = std::env::temp_dir().join(format!("fleet-regwrite-unit-{tag}-{}-{n}", std::process::id()));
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

    #[test]
    fn restore_dry_runs_restores_provenance_unmarked_fields_and_refuses_conflicts() {
        let root = temp_root("restore");
        let live = root.join("live");
        std::fs::create_dir_all(&live).unwrap();
        let gone = root.join("gone");
        let clash_old = root.join("clash-old");
        let clash_new = root.join("clash-new");
        let proj = root.join("registry.json");
        let auth = root.join("registry-authored.json");
        let live_s = live.to_string_lossy().to_string();
        let gone_s = gone.to_string_lossy().to_string();
        let clash_old_s = clash_old.to_string_lossy().to_string();
        let clash_new_s = clash_new.to_string_lossy().to_string();

        let proj_seed = serde_json::json!({
            "version": 1,
            "projects": {
                "live": {"name": "live", "path": live_s, "status": "active"},
                "clash-name": {"name": "clash-name", "path": clash_new_s, "status": "active"},
                "gone": {"name": "gone", "path": gone_s, "gate": {"mode": "standing"}},
                "a-later-name": {"name": "a-later-name", "path": gone_s, "status": "active"},
            }
        })
        .to_string();
        std::fs::write(&proj, &proj_seed).unwrap();
        let auth_seed = serde_json::json!({
            "version": 1,
            "projects": {},
            "forgotten_projects": {
                "gone": {
                    "record": {
                        "name": "gone",
                        "path": gone_s,
                        "status": "active",
                        "notes": "kept note",
                        "state": {"colour": "red", "reason": "x", "by": "o", "ts": 1},
                        "residency": {"value": "lan-only"},
                    },
                    "forgotten_at": "2026-12-16T00:00:00Z",
                    "authored_fields": ["state"],
                },
                "a-later-name": {
                    "record": {"name": "a-later-name", "path": gone_s, "status": "active"},
                    "forgotten_at": "2026-12-16T00:00:00Z",
                    "authored_fields": [],
                },
                "clash-name": {
                    "record": {"name": "clash-name", "path": clash_old_s, "status": "active"},
                    "forgotten_at": "2026-12-16T00:00:00Z",
                    "authored_fields": [],
                },
                "clash-path": {
                    "record": {"name": "clash-path", "path": live_s, "status": "active"},
                    "forgotten_at": "2026-12-16T00:00:00Z",
                    "authored_fields": [],
                },
            }
        })
        .to_string();
        std::fs::write(&auth, &auth_seed).unwrap();

        let wait = Duration::from_secs(5);
        assert!(matches!(
            restore(&proj, &auth, "missing", false, wait),
            Err(Refusal::ValueError(s)) if s == "project 'missing' has no forgotten archive"
        ));
        assert!(matches!(
            restore(&proj, &auth, "live", false, wait),
            Err(Refusal::ValueError(s)) if s == "project 'live' has no forgotten archive"
        ));
        assert!(matches!(
            restore(&proj, &auth, "live", true, wait),
            Err(Refusal::Unchanged(s)) if s == format!("fleet projects restore live: already registered ({live_s}): {UNCHANGED_TAIL}")
        ));
        assert!(matches!(
            restore(&proj, &auth, "clash-name", true, wait),
            Err(Refusal::ValueError(s)) if s == "project name now belongs to a different path; restore refused"
        ));
        assert!(matches!(
            restore(&proj, &auth, "clash-path", true, wait),
            Err(Refusal::ValueError(s)) if s == "project path now belongs to a different name; restore refused"
        ));

        // Dry-run returns path and modifies neither layer.
        assert_eq!(restore(&proj, &auth, "gone", false, wait).unwrap(), gone_s);
        assert_eq!(std::fs::read_to_string(&proj).unwrap(), proj_seed);
        assert_eq!(std::fs::read_to_string(&auth).unwrap(), auth_seed);

        // Apply restores projection (keeping standing NEVER_MIGRATED gate + unmarked residency, stripping authored state/notes)
        // and restores authored provenance (notes + marked state) while dropping the tombstone.
        assert_eq!(restore(&proj, &auth, "gone", true, wait).unwrap(), gone_s);
        let proj_written: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&proj).unwrap()).unwrap();
        let auth_written: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&auth).unwrap()).unwrap();
        assert_eq!(proj_written["projects"]["gone"]["name"], "gone");
        // The name the folder had meanwhile is forgotten: a reader of the projection alone finds only the restored one.
        assert!(proj_written["projects"].get("a-later-name").is_none());
        assert!(auth_written["forgotten_projects"].get("a-later-name").is_some());
        assert_eq!(proj_written["projects"]["gone"]["path"], gone_s);
        assert_eq!(proj_written["projects"]["gone"]["gate"]["mode"], "standing");
        assert_eq!(proj_written["projects"]["gone"]["residency"]["value"], "lan-only");
        assert!(proj_written["projects"]["gone"].get("state").is_none());
        assert!(proj_written["projects"]["gone"].get("notes").is_none());
        assert!(auth_written["forgotten_projects"].get("gone").is_none());
        assert_eq!(auth_written["projects"]["gone"]["path"], gone_s);
        assert_eq!(auth_written["projects"]["gone"]["notes"], "kept note");
        assert_eq!(auth_written["projects"]["gone"]["state"]["colour"], "red");
        assert!(auth_written["projects"]["gone"].get("residency").is_none());

        // Repeat --apply after restore answers Unchanged.
        assert!(matches!(
            restore(&proj, &auth, "gone", true, wait),
            Err(Refusal::Unchanged(s)) if s == format!("fleet projects restore gone: already registered ({gone_s}): {UNCHANGED_TAIL}")
        ));

        let _ = std::fs::remove_dir_all(&root);
    }
}
