//! WHERE IT READS. The registry (`<global>/registry.json`, resolved through the front's file link via
//! `fleetd_infra::fs::shared_target`, its `projects`) names each project's path; the authored file
//! (`<global>/registry-authored.json`, else fab's `.fab/_global/registry-authored.json` beside a hub's `_global`) holds
//! each project's team under its key, or under `<key>/<sha1(path)[..8]>` for a re-registered path. An authored entry
//! counts only at the project's current location. The policy (`project_state.share_min`, `share_max`, `team_roles`) is
//! the caller's settings read (`Policy::of`).

use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::path::Path;

/// The largest registry, authored or settings file this reader decodes.
const MAX_BYTES: usize = 4 << 20;
/// `project_state.team_roles`'s default.
const ROLES_DEFAULT: [&str; 4] = ["lead", "builder", "reviewer", "checker"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    pub share_min: i64,
    pub share_max: i64,
    pub roles: Vec<String>,
}

impl Policy {
    /// The policy from settings keys read through `get` (None: the key is unset, its default stands); Err when a key is
    /// set to a shape the policy cannot hold, or the minimum share exceeds the maximum.
    pub fn of(get: impl Fn(&str) -> Option<Value>) -> Result<Policy, String> {
        let int_or = |key: &str, default: i64| match get(key) {
            None => Ok(default),
            Some(v) => v.as_i64().ok_or_else(|| format!("{key} is not a whole number")),
        };
        let (share_min, share_max) = (int_or("project_state.share_min", 0)?, int_or("project_state.share_max", 100)?);
        let roles = match get("project_state.team_roles") {
            None => ROLES_DEFAULT.iter().map(|r| (*r).to_owned()).collect(),
            Some(Value::Array(a)) if !a.is_empty() && a.iter().all(|v| v.as_str().is_some_and(|s| !s.is_empty())) => {
                a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()
            }
            Some(_) => return Err("project_state.team_roles is not a list of role words".into()),
        };
        if share_min > share_max {
            return Err("project_state.share_min exceeds project_state.share_max".into());
        }
        Ok(Policy { share_min, share_max, roles })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Team {
    pub v: i64,
    pub members: Vec<Value>,
    pub shares: Map<String, Value>,
    pub said: Map<String, Value>,
}

impl Team {
    pub fn lead(&self) -> Option<String> {
        let leads: Vec<&str> = self.members.iter().filter(|m| m["role"] == "lead").filter_map(|m| m["seat"].as_str()).collect();
        (leads.len() == 1).then(|| leads[0].to_owned())
    }
}

/// The JSON object at `path`, decoded strictly; Ok(None) when the file is absent.
pub(crate) fn read_obj(path: &Path) -> Result<Option<Map<String, Value>>, String> {
    let shown = path.display();
    // Shared while the file's stat holds: a list of leads asks this once for each project.
    let bytes = match fleetd_infra::filecache::read_bounded(path, MAX_BYTES as u64) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{shown} does not read ({e})")),
    };
    match fleetd_infra::json::decode_strict(&bytes).map_err(|e| format!("{shown} does not decode ({e})"))? {
        Value::Object(map) => Ok(Some(map)),
        _ => Err(format!("{shown} is not a JSON object")),
    }
}

/// The registered projects (`<global>/registry.json` `projects`, resolved through a front's shared file link); a home
/// with no registry yet is an empty population.
pub(crate) fn registered(global: &Path) -> Result<Map<String, Value>, String> {
    let link = global.join("registry.json");
    let path = fleetd_infra::fs::shared_target(&link).map_err(|e| format!("{} does not read ({e})", link.display()))?;
    let Some(doc) = read_obj(&path)? else { return Ok(Map::new()) };
    match doc.get("projects") {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(p)) => Ok(p.clone()),
        Some(_) => Err("the registry's projects are not a mapping".into()),
    }
}

/// The authored file this reader reads and [`write_team`] writes: the one beside the registry when it is there, else fab's
/// beside a hub's `_global` (`<home>/.fab/_global/registry-authored.json`), else (no hub) the one beside the registry.
pub fn authored_path(global: &Path) -> std::path::PathBuf {
    let beside = global.join("registry-authored.json");
    if std::fs::symlink_metadata(&beside).is_ok() {
        return beside;
    }
    let hub = (global.file_name().and_then(|n| n.to_str()) == Some("_global")).then(|| global.parent().and_then(Path::parent)).flatten();
    hub.map_or(beside, |home| home.join(".fab/_global/registry-authored.json"))
}

/// The authored file ([`authored_path`]); Ok(None) when it is not there.
fn authored_doc(global: &Path) -> Result<Option<Map<String, Value>>, String> {
    read_obj(&authored_path(global))
}

/// The projects whose light the owner set red, by name: every authored entry of the name says so (`fleet projects state`).
/// Err when the authored file does not read. Who asks whether a project is paused asks `fleetd_tasks::health::paused`.
pub fn red_lights(global: &Path) -> Result<BTreeSet<String>, String> {
    let doc = authored_doc(global)?.unwrap_or_default();
    let mut lights: std::collections::BTreeMap<&str, bool> = Default::default();
    for (key, entry) in doc.get("projects").and_then(Value::as_object).into_iter().flatten() {
        // A name that stands at a second place carries that place's stamp ([`stamped`]).
        let name = key.split_once('/').map_or(key.as_str(), |(name, _)| name);
        *lights.entry(name).or_insert(true) &= entry.pointer("/state/colour").and_then(Value::as_str) == Some("red");
    }
    Ok(lights.into_iter().filter(|(_, red)| *red).map(|(name, _)| name.to_owned()).collect())
}

/// A directory's (real path, dev, inode), or None when it is not an absolute directory.
pub(crate) fn dir_location(path: &str) -> Option<(String, u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    if !Path::new(path).is_absolute() {
        return None;
    }
    let resolved = std::fs::canonicalize(path).ok()?;
    let meta = std::fs::metadata(&resolved).ok()?;
    meta.is_dir().then(|| (resolved.to_string_lossy().into_owned(), meta.dev(), meta.ino()))
}

fn same_location(one: Option<&str>, other: &str) -> bool {
    let Some(one) = one.filter(|s| !s.is_empty()) else { return false };
    if one.trim_end_matches('/') == other.trim_end_matches('/') {
        return true;
    }
    let canon = |p: &str| Path::new(p).is_absolute().then(|| std::fs::canonicalize(p).ok()).flatten();
    matches!((canon(one), canon(other)), (Some(a), Some(b)) if a == b)
}

fn authored_entry<'a>(projects: &'a Map<String, Value>, key: &str, rec_path: &str) -> Result<Option<&'a Map<String, Value>>, String> {
    Ok(standing(projects, key, rec_path)?.first().map(|(_, e)| *e))
}

fn stamped(key: &str, rec_path: &str) -> String {
    format!("{key}/{}", &fleetd_infra::crypto::sha1_hex(rec_path.as_bytes())[..8])
}

/// The authored entries standing at one project's location, each with its key.
type Standing<'a> = Vec<(String, &'a Map<String, Value>)>;

/// Every authored entry standing at `rec_path` for `key`, with its key, in the reader's order; Err when they disagree.
fn standing<'a>(projects: &'a Map<String, Value>, key: &str, rec_path: &str) -> Result<Standing<'a>, String> {
    let mut hits: Standing<'a> = Vec::new();
    if let Some(e) = projects.get(key).and_then(Value::as_object) {
        if !crate::pytext::py_truthy(e.get("path")) || same_location(e.get("path").and_then(Value::as_str), rec_path) {
            hits.push((key.to_owned(), e));
        }
    }
    let stamped = stamped(key, rec_path);
    if let Some(e) = projects.get(&stamped).and_then(Value::as_object) {
        if same_location(e.get("path").and_then(Value::as_str), rec_path) {
            hits.push((stamped, e));
        }
    }
    let agree = |a: &Map<String, Value>, b: &Map<String, Value>| a.keys().chain(b.keys()).filter(|k| k.as_str() != "path").all(|k| a.get(k) == b.get(k));
    if hits.len() > 1 && !hits[1..].iter().all(|(_, other)| agree(hits[0].1, other)) {
        return Err(format!("project {key}'s authored entries disagree"));
    }
    Ok(hits)
}

/// Validate `key`'s authored team at `rec_path` inside an already-loaded authored registry object.
pub(crate) fn team_in_doc(doc: &Map<String, Value>, key: &str, rec_path: &str, policy: &Policy) -> Result<Option<Team>, String> {
    let projects = doc.get("projects").and_then(Value::as_object).ok_or("the authored registry's projects are not a mapping")?;
    let Some(said) = authored_entry(projects, key, rec_path)? else { return Ok(None) };
    let Some(team) = said.get("team") else { return Ok(None) };
    let bad = |what: &str| format!("project {key}'s authored team {what}");
    let team = team.as_object().ok_or_else(|| bad("is not a mapping"))?;
    let v = team.get("v").and_then(Value::as_i64).filter(|&v| v >= 1).ok_or_else(|| bad("has no version"))?;
    let members = match team.get("members") {
        None => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(_) => return Err(bad("members are not a list")),
    };
    let mut seen = BTreeSet::new();
    for member in &members {
        let word = |k: &str| member.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        let (Some(seat), Some(_family), Some(role)) = (word("seat"), word("family"), word("role")) else { return Err(bad("has a member without seat, family or role")) };
        let named = seat.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        if !named || !seen.insert(seat.to_ascii_lowercase()) || !policy.roles.iter().any(|r| r == role) {
            return Err(bad(&format!("names {seat} badly, twice or in a role outside project_state.team_roles")));
        }
    }
    let mut shares = std::collections::BTreeMap::new();
    match team.get("shares") {
        None => {}
        Some(Value::Object(raw)) => {
            for (family, val) in raw {
                let n = val.as_i64().filter(|n| (policy.share_min..=policy.share_max).contains(n));
                let (false, Some(n)) = (family.is_empty(), n) else { return Err(bad(&format!("gives {family:?} a share outside the policy"))) };
                shares.insert(family.clone(), Value::from(n));
            }
        }
        Some(_) => return Err(bad("shares are not a mapping")),
    }
    Ok(Some(Team { v, members, shares: shares.into_iter().collect(), said: team.clone() }))
}

pub fn team_at(global: &Path, key: &str, rec_path: &str, policy: &Policy) -> Result<Option<Team>, String> {
    let Some(doc) = authored_doc(global)? else { return Ok(None) };
    team_in_doc(&doc, key, rec_path, policy)
}

/// `team_at` over an authored registry object the caller already read: the same validation, without a second read of the
/// authored file (the console's Projects page reads it once for each project's light and team).
pub fn team_in(doc: &Map<String, Value>, key: &str, rec_path: &str, policy: &Policy) -> Result<Option<Team>, String> {
    team_in_doc(doc, key, rec_path, policy)
}

/// Project `key`'s authored team at its registered location; Err when it is not registered or does not read.
pub fn team_of(global: &Path, key: &str, policy: &Policy) -> Result<Option<Team>, String> {
    let projects = registered(global)?;
    let rec = projects.get(key).ok_or_else(|| format!("project {key} is not registered"))?;
    let rec_path = rec.get("path").and_then(Value::as_str).unwrap_or("");
    team_at(global, key, rec_path, policy)
}

pub fn lead(global: &Path, key: &str, policy: &Policy) -> Result<Option<String>, String> {
    Ok(team_of(global, key, policy)?.and_then(|t| Team::lead(&t)))
}

/// The team policy this home's settings file holds (`<global>/settings.json`, a missing file the defaults).
pub fn home_policy(global: &Path) -> Result<Policy, String> {
    let settings = read_obj(&global.join("settings.json"))?.unwrap_or_default();
    Policy::of(|k| settings.get(k).cloned())
}



/// What a team write answers instead of writing. None of them writes anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteRefusal {
    Invalid(String),
    Stale { now: i64, said: String },
    /// Another registry writer held the lock past the wait.
    Busy(String),
    /// The registry or the authored file does not read (UNKNOWN, never an empty team).
    Unread(String),
}

impl std::fmt::Display for WriteRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteRefusal::Invalid(s) | WriteRefusal::Busy(s) | WriteRefusal::Unread(s) | WriteRefusal::Stale { said: s, .. } => f.write_str(s),
        }
    }
}

pub struct TeamWrite<'a> {
    pub key: &'a str,
    pub expect: i64,
    pub members: &'a [Value],
    pub by: &'a str,
    pub reason: &'a str,
    pub no_lead: bool,
    pub apply: bool,
    pub lock_wait: std::time::Duration,
}

/// A write's outcome: the team that stood before (None when none, or a malformed one it replaced), the team as written
/// (read back through [`team_in_doc`]) and the file it is in.
#[derive(Clone, Debug)]
pub struct Written {
    pub was: Option<Team>,
    pub team: Team,
    pub path: std::path::PathBuf,
}

fn registry_lock(global: &Path, wait: std::time::Duration) -> Result<fleetd_infra::fs::LockGuard, WriteRefusal> {
    let link = global.join("registry.json");
    let reg = fleetd_infra::fs::shared_target(&link).map_err(|e| WriteRefusal::Unread(format!("{} does not read ({e})", link.display())))?;
    let state = reg.parent().unwrap_or(global).join(".state");
    fleetd_infra::fs::create_private_dirs(&state).map_err(|e| WriteRefusal::Unread(format!("{} is not a directory ({e})", state.display())))?;
    let path = state.join("registry.lock");
    let deadline = std::time::Instant::now() + wait;
    fleetd_infra::fs::LockGuard::exclusive_until(&path, deadline, std::time::Duration::from_millis(50)).map_err(|e| match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
            WriteRefusal::Busy(format!("lock busy: {} is held by another registry writer; nothing was written", path.display()))
        }
        _ => WriteRefusal::Unread(format!("{} does not lock ({e})", path.display())),
    })
}

fn member_py(m: &Value) -> fleetd_infra::pyjson::PyJson {
    use fleetd_infra::pyjson::PyJson;
    let word = |k: &str| m.get(k).and_then(Value::as_str).map_or(PyJson::Null, PyJson::str);
    PyJson::obj([("seat", word("seat")), ("family", word("family")), ("role", word("role"))])
}

pub fn write_team(global: &Path, w: &TeamWrite<'_>, policy: &Policy) -> Result<Written, WriteRefusal> {
    use fleetd_infra::pyjson::{self, PyJson};
    use WriteRefusal::{Invalid, Stale, Unread};
    let reason = w.reason.split_whitespace().collect::<Vec<_>>().join(" ");
    if reason.is_empty() || reason.len() > 2000 {
        return Err(Invalid("a team change needs a reason of at most 2000 characters (it rides the team record)".into()));
    }
    let by = w.by.trim();
    if by.is_empty() {
        return Err(Invalid("a team change records who made it, and no author was named".into()));
    }
    if w.expect < 0 {
        return Err(Invalid("the version you edited is required (--expect V, 0 when no team is authored)".into()));
    }
    let leads = w.members.iter().filter(|m| m["role"] == "lead").count();
    if leads > 1 {
        return Err(Invalid(format!("the team would name {leads} leads, and a team with several leads is led by nobody; name one lead")));
    }
    if leads == 0 && !w.no_lead {
        return Err(Invalid("the team would name no lead; name one (SEAT:lead:FAMILY or --role SEAT:lead), or say the project goes without one (--no-lead)".into()));
    }
    let _guard = if w.apply { Some(registry_lock(global, w.lock_wait)?) } else { None };
    let projects = registered(global).map_err(Unread)?;
    let rec = projects.get(w.key).and_then(Value::as_object).ok_or_else(|| Invalid(format!("unknown project '{}'", w.key)))?;
    let rec_path = rec.get("path").and_then(Value::as_str).filter(|p| Path::new(p).is_absolute())
        .ok_or_else(|| Invalid(format!("project {}'s path is not an absolute identity", w.key)))?;
    let path = authored_path(global);
    let shown = path.display();
    let bytes = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(Unread(format!("{shown} does not read ({e})"))),
    };
    let (sdoc, mut doc) = match &bytes {
        None => (serde_json::json!({"version": 1, "projects": {}}), PyJson::obj([("version", PyJson::int(1)), ("projects", PyJson::Object(Vec::new()))])),
        Some(b) if b.len() > MAX_BYTES => return Err(Unread(format!("{shown} is over {MAX_BYTES} bytes"))),
        Some(b) => {
            let text = std::str::from_utf8(b).map_err(|e| Unread(format!("{shown} is not UTF-8 ({e})")))?;
            let sdoc = fleetd_infra::json::decode_strict(b).map_err(|e| Unread(format!("{shown} does not decode ({e})")))?;
            (sdoc, pyjson::loads_strict(text).ok_or_else(|| Unread(format!("{shown} does not decode")))?)
        }
    };
    let sdoc = sdoc.as_object().cloned().ok_or_else(|| Unread(format!("{shown} is not a JSON object")))?;
    let empty = Map::new();
    let sprojects = match sdoc.get("projects") {
        None => &empty,
        Some(Value::Object(p)) => p,
        Some(_) => return Err(Unread(format!("{shown}'s projects are not a mapping"))),
    };
    let hits = standing(sprojects, w.key, rec_path).map_err(Unread)?;
    let was = team_in_doc(&sdoc, w.key, rec_path, policy).ok().flatten();
    let raw_v = hits.first().and_then(|(_, e)| e.get("team")).and_then(|t| t.get("v")).and_then(Value::as_i64).filter(|v| *v >= 1).unwrap_or(0);
    let now_v = was.as_ref().map_or(raw_v, |t| t.v);
    if w.expect != now_v {
        return Err(Stale { now: now_v, said: format!("the team is v{now_v} now and this change was made against v{}, so nothing was saved; read it again and make the change again", w.expect) });
    }
    let shares: Vec<(String, PyJson)> = was.as_ref().map(|t| t.shares.iter().map(|(f, n)| (f.clone(), PyJson::int(n.as_i64().unwrap_or(0)))).collect()).unwrap_or_default();
    let ts = fleetd_infra::time::UtcTimestamp::now().map_or(0, |t| t.as_unix_f64() as i64);
    let team = PyJson::obj([
        ("members", PyJson::Array(w.members.iter().map(member_py).collect())),
        ("shares", PyJson::Object(shares)),
        ("v", PyJson::int(now_v + 1)),
        ("by", PyJson::str(by)),
        ("ts", PyJson::int(ts)),
        ("reason", PyJson::str(&reason)),
    ]);
    let mut slots: Vec<String> = hits.iter().map(|(k, _)| k.clone()).collect();
    if slots.is_empty() {
        slots.push(if sprojects.contains_key(w.key) { stamped(w.key, rec_path) } else { w.key.to_owned() });
    }
    if doc.get("projects").is_none() {
        doc.set("projects", PyJson::Object(Vec::new()));
    }
    let Some(PyJson::Object(rows)) = (match &mut doc {
        PyJson::Object(pairs) => pairs.iter_mut().find(|(k, _)| k == "projects").map(|(_, v)| v),
        _ => None,
    }) else {
        return Err(Unread(format!("{shown}'s projects are not a mapping")));
    };
    for slot in &slots {
        if !rows.iter().any(|(k, _)| k == slot) {
            rows.push((slot.clone(), PyJson::Object(Vec::new())));
        }
        let entry = rows.iter_mut().find(|(k, _)| k == slot).map(|(_, v)| v).filter(|v| matches!(v, PyJson::Object(_)))
            .ok_or_else(|| Unread(format!("{shown}'s entry {slot} is not a mapping")))?;
        if entry.get("path").is_none() {
            entry.set("path", PyJson::str(rec_path));
        }
        entry.set("team", team.clone());
    }
    let mut body = pyjson::dumps_indented_utf8(&doc, 2);
    body.push('\n');
    // The reader's law is the writer's: the bytes about to be published must read back as this team.
    let back = fleetd_infra::json::decode_strict(body.as_bytes()).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default();
    let written = match team_in_doc(&back, w.key, rec_path, policy) {
        Ok(Some(t)) if t.v == now_v + 1 => t,
        Ok(_) => return Err(Unread(format!("project {}'s team did not read back as written", w.key))),
        Err(why) => return Err(Invalid(why)),
    };
    if w.apply {
        if let Some(parent) = path.parent() {
            fleetd_infra::fs::create_private_dirs(parent).map_err(|e| Unread(format!("{} is not a directory ({e})", parent.display())))?;
        }
        match fleetd_infra::fs::replace_atomic(&path, body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }) {
            Ok(()) | Err(fleetd_infra::fs::ReplaceError::PublishedButNotSynced(_)) => {}
            Err(fleetd_infra::fs::ReplaceError::NotPublished(e)) => return Err(Unread(format!("{shown} was not written ({e}); nothing changed"))),
        }
    }
    Ok(Written { was, team: written, path })
}

pub fn edit(members: &[Value], add: &[String], remove: &[String], roles: &[String]) -> Result<Vec<Value>, String> {
    fn at(out: &[Value], seat: &str) -> Option<usize> {
        out.iter().position(|m| m["seat"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(seat)))
    }
    let mut out: Vec<Value> = members.to_vec();
    for seat in remove {
        let i = at(&out, seat).ok_or_else(|| format!("{seat} is not on the team"))?;
        out.remove(i);
    }
    for spec in add {
        let parts: Vec<&str> = spec.split(':').collect();
        match parts.as_slice() {
            [seat, role, family] if !seat.is_empty() && !role.is_empty() && !family.is_empty() => {
                if at(&out, seat).is_some() {
                    return Err(format!("{seat} is already on the team (change its role with --role {seat}:ROLE)"));
                }
                out.push(serde_json::json!({"seat": seat, "family": family, "role": role}));
            }
            [seat, role] if !seat.is_empty() && !role.is_empty() => {
                return Err(format!("fleet does not guess which family {seat} spends; name it ({seat}:{role}:FAMILY)"));
            }
            _ => return Err(format!("an added member is SEAT:ROLE:FAMILY, not {spec:?}")),
        }
    }
    for spec in roles {
        let (seat, role) = spec.split_once(':').filter(|(s, r)| !s.is_empty() && !r.is_empty())
            .ok_or_else(|| format!("a role change is SEAT:ROLE for a seat on the team, not {spec:?}"))?;
        let i = at(&out, seat).ok_or_else(|| format!("{seat} is not on the team"))?;
        out[i]["role"] = Value::from(role);
    }
    Ok(out)
}

pub fn diff(before: &[Value], after: &[Value]) -> Vec<String> {
    fn seat(m: &Value) -> String {
        m["seat"].as_str().unwrap_or("").to_owned()
    }
    fn find(list: &[Value], s: &str) -> Option<Value> {
        list.iter().find(|m| m["seat"].as_str().is_some_and(|x| x.eq_ignore_ascii_case(s))).cloned()
    }
    let mut out = Vec::new();
    for m in before {
        match find(after, &seat(m)) {
            None => out.push(format!("- {} ({})", seat(m), m["role"].as_str().unwrap_or("?"))),
            Some(n) if n["role"] != m["role"] => out.push(format!("~ {} {} -> {}", seat(m), m["role"].as_str().unwrap_or("?"), n["role"].as_str().unwrap_or("?"))),
            Some(_) => {}
        }
    }
    for n in after {
        if find(before, &seat(n)).is_none() {
            out.push(format!("+ {} {} ({})", seat(n), n["role"].as_str().unwrap_or("?"), n["family"].as_str().unwrap_or("?")));
        }
    }
    out
}

pub const SET_USAGE: &str = "usage: fleet team set PROJECT --expect V [--add SEAT:ROLE:FAMILY]... [--remove SEAT]... [--role SEAT:ROLE]... [--no-lead] --reason TEXT [--apply]\n  --expect is the version you read (fleet team PROJECT; 0 when none is authored). Leaving off --apply is a preview that writes nothing.\n  Only the project's lead, the owner's door, or a seat holding seats.manage may change a team.";

/// `fleet team`'s usage: the read, and where the write is.
pub const USAGE: &str = "usage: fleet team PROJECT [--json]\n  Who is on the project's team, in which role, the version, who set it and why, and the line that puts a seat on it. Reads only; fleet projects list names the projects.\n  fleet team set --help changes a team.";

/// Who may land in the project without being on its team. The right (fleetd-land right.rs) lets a key land in the checkout it
/// is bound to, and every ordinary seat's is the server's own repository. The server takes the only local project of the list
/// for that one (fleetd-front derived_estate_home); with several, only its start says which, and that is not read here.
fn also_lands(key: &str, project: &Value, listed: usize) -> String {
    let external = project["external"].as_bool() == Some(true) || ["kind", "status"].iter().any(|f| project[*f] == "external");
    let path = project["path"].as_str().unwrap_or("FOLDER");
    if listed == 1 && !external && Path::new(path).is_dir() {
        format!("May land without being on the team: every agent of this install, because {key} is its only project")
    } else {
        format!("May land without being on the team: every agent of this install, if the server was started for this project. To ask for one agent, in its own window: fleet land may {path}")
    }
}

fn set_line(key: &str, v: i64, spec: &str, reason: &str) -> String {
    format!("fleet team set {key} --expect {v} --add {spec} --reason {reason} --apply")
}

/// What an add and a start say while `seat` is not on its project's team, so it cannot land until somebody puts it there:
/// the line to run, filled in, for whoever may (it is printed, never run here, and gives nobody a right). None once the
/// seat is on the team, or when its record names no registered project.
pub(crate) fn join_line(global: &Path, seat: &str, record: &Map<String, Value>) -> Option<String> {
    let word = |k: &str| record.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let project = word("project")?;
    let unknown = |why: String| Some(format!("team: whether {seat} is on the team of {project} is UNKNOWN: {why}; fleet team {project} reads it"));
    let projects = match registered(global) { Ok(p) => p, Err(why) => return unknown(why) };
    let (key, _) = projects.iter().find(|(key, rec)| rec.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(key) == project)?;
    let (policy, team) = match home_policy(global).and_then(|p| team_of(global, key, &p).map(|t| (p, t))) { Ok(read) => read, Err(why) => return unknown(why) };
    if team.as_ref().is_some_and(|t| t.members.iter().any(|m| m["seat"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(seat)))) { return None; }
    // A second lead is one the writer refuses, so a record that says lead joins as a builder.
    let role = word("role").filter(|r| *r != "lead" && policy.roles.iter().any(|p| p == r)).unwrap_or("builder");
    let line = set_line(key, team.map_or(0, |t| t.v), &format!("{seat}:{role}:{}", word("family").unwrap_or("FAMILY")), &format!("'new agent {seat}'"));
    Some(format!("team: {seat} is not on the team of {key}; its lead, a seat holding {TEAM_GRANT} or the owner puts it there: {line}"))
}

fn show(global: &Path, args: &[String], now: f64) -> Result<Vec<String>, (i32, String)> {
    let json = args.iter().any(|a| a == "--json");
    let words: Vec<&String> = args.iter().filter(|a| *a != "--json").collect();
    let [key] = words.as_slice() else { return Err((2, format!("fleet team: name one project\n{USAGE}"))) };
    if key.starts_with('-') {
        return Err((2, format!("fleet team: unknown flag {key}\n{USAGE}")));
    }
    let unknown = |why: String| (1, format!("fleet team {key}: UNKNOWN: {why}"));
    let projects = registered(global).map_err(unknown)?;
    let Some(project) = projects.get(key.as_str()) else {
        return Err((1, format!("fleet team {key}: no such project. Next: fleet projects list")));
    };
    let team = home_policy(global).and_then(|policy| team_of(global, key, &policy)).map_err(unknown)?;
    let said = |k: &str| team.as_ref().and_then(|t| t.said.get(k)).cloned().unwrap_or(Value::Null);
    let (v, members) = team.as_ref().map_or((0, Vec::new()), |t| (t.v, t.members.clone()));
    if json {
        return Ok(vec![serde_json::json!({"project": key, "v": v, "members": members, "by": said("by"), "ts": said("ts"), "reason": said("reason")}).to_string()]);
    }
    let mut lines = match &team {
        None => vec![format!("{key}: no team is set (version 0)")],
        Some(_) => {
            let ago = said("ts").as_f64().map(|ts| ((now - ts).max(0.0) / 60.0) as u64).map_or_else(|| "at an unknown time".to_owned(), |m| match m {
                0..=119 => format!("{m} min ago"),
                120..=2879 => format!("{} hours ago", m / 60),
                _ => format!("{} days ago", m / 1440),
            });
            vec![format!("{key}: version {v}, set by {} {ago}", said("by").as_str().unwrap_or("an unknown seat"))]
        }
    };
    lines.extend(members.iter().map(|m| format!("  {:<9} {} ({})", m["role"].as_str().unwrap_or("?"), m["seat"].as_str().unwrap_or("?"), m["family"].as_str().unwrap_or("?"))));
    if let Some(why) = said("reason").as_str().filter(|r| !r.is_empty()) {
        lines.push(format!("  why: {why}"));
    }
    lines.push(also_lands(key, project, projects.len()));
    lines.push(format!("Put a seat on it: {}", set_line(key, v, "SEAT:builder:FAMILY", "TEXT")));
    lines.push(format!("Who may: its lead, a seat holding {TEAM_GRANT}, or the owner on the Projects page"));
    Ok(lines)
}

pub const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The capability that writes any project's team from a seat (the registry grant): the integrator's `seats.manage`.
pub const TEAM_GRANT: &str = "seats.manage";

pub fn serve(global: &Path, words: &[String], caller: Option<&Value>, lock_wait: std::time::Duration) -> Value {
    let answer = |rc: i32, lines: Vec<String>, notes: Vec<String>| serde_json::json!({"lines": lines, "notes": notes, "rc": rc});
    let refuse = |rc: i32, note: String| answer(rc, Vec::new(), vec![note]);
    let args = words.get(1..).unwrap_or_default();
    let set = args.first().map(String::as_str) == Some("set");
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help" | "help")) {
        return answer(0, if set { SET_USAGE } else { USAGE }.lines().map(str::to_owned).collect(), Vec::new());
    }
    if !set {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        return show(global, args, now).map_or_else(|(rc, why)| refuse(rc, why), |lines| answer(0, lines, Vec::new()));
    }
    let (mut pos, mut add, mut remove, mut roles) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut expect, mut reason, mut no_lead, mut apply) = (None, None, false, false);
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        let mut value = |flag: &str| it.next().filter(|v| !v.starts_with("--")).cloned().ok_or_else(|| format!("{flag} wants a value"));
        let got = match a.as_str() {
            "--apply" => { apply = true; Ok(()) }
            "--no-lead" => { no_lead = true; Ok(()) }
            "--add" => value("--add").map(|v| add.push(v)),
            "--remove" => value("--remove").map(|v| remove.push(v)),
            "--role" => value("--role").map(|v| roles.push(v)),
            "--expect" if expect.is_none() => value("--expect").map(|v| expect = Some(v)),
            "--reason" if reason.is_none() => value("--reason").map(|v| reason = Some(v)),
            "--expect" | "--reason" => Err(format!("{a} given twice")),
            flag if flag.starts_with('-') => Err(format!("unknown flag {flag}")),
            word => { pos.push(word.to_owned()); Ok(()) }
        };
        if let Err(problem) = got {
            return refuse(2, format!("fleet team set: {problem}\n{SET_USAGE}"));
        }
    }
    let [key] = pos.as_slice() else { return refuse(2, format!("fleet team set: name one project\n{SET_USAGE}")) };
    let Some(expect) = expect.as_deref().and_then(|e| e.parse::<i64>().ok()).filter(|e| *e >= 0) else {
        return refuse(2, format!("fleet team set: --expect V is required: the version you were looking at (0 when no team is authored; fleet team {key} prints it)"));
    };
    let Some(reason) = reason.filter(|r| !r.trim().is_empty()) else { return refuse(2, "fleet team set: --reason is required (it rides the team record)".into()) };
    if add.is_empty() && remove.is_empty() && roles.is_empty() {
        return refuse(2, "fleet team set: nothing to change: --add, --remove or --role".into());
    }
    let Some(name) = caller.and_then(|c| c.get("name")).and_then(Value::as_str).filter(|n| !n.is_empty()) else {
        return refuse(1, "fleet team set: no seat identity on this call; a team change records who made it, so nothing was written".into());
    };
    let granted = caller.and_then(|c| c.get("capabilities")).and_then(Value::as_array)
        .is_some_and(|caps| caps.iter().any(|c| c.as_str().is_some_and(|c| c == TEAM_GRANT || c == "*")));
    let unknown = |why: String| refuse(1, format!("fleet team set: UNKNOWN: {why}; nothing was written"));
    let policy = match home_policy(global) {
        Ok(p) => p,
        Err(why) => return unknown(why),
    };
    let rec_path = match registered(global) {
        Ok(p) => match p.get(key.as_str()).and_then(|r| r.get("path")).and_then(Value::as_str) {
            Some(path) => path.to_owned(),
            None => return refuse(1, format!("fleet team set: unknown project '{key}'")),
        },
        Err(why) => return unknown(why),
    };
    let current = match team_at(global, key, &rec_path, &policy) {
        Ok(t) => t,
        Err(_) if granted => None,
        Err(why) => return unknown(why),
    };
    let lead = current.as_ref().and_then(Team::lead);
    if !granted && !lead.as_deref().is_some_and(|l| l.eq_ignore_ascii_case(name)) {
        let led = lead.map_or_else(|| "nobody leads it".to_owned(), |l| format!("its lead is {l}"));
        return refuse(1, format!("fleet team set: {name} may not change {key}'s team ({led}): only the project's lead, the owner's door (Projects page), or a seat holding {TEAM_GRANT} may; nothing was written"));
    }
    let base = current.as_ref().map(|t| t.members.clone()).unwrap_or_default();
    let members = match edit(&base, &add, &remove, &roles) {
        Ok(m) => m,
        Err(problem) => return refuse(2, format!("fleet team set: {problem}")),
    };
    let w = TeamWrite { key, expect, members: &members, by: name, reason: &reason, no_lead, apply, lock_wait };
    match write_team(global, &w, &policy) {
        Ok(done) => {
            let mut lines = vec![format!("fleet team set: {} {key} v{expect} -> v{}", if apply { "applied" } else { "dry-run" }, done.team.v)];
            let changed = diff(&base, &done.team.members);
            lines.extend(if changed.is_empty() { vec!["  (no member changed)".to_owned()] } else { changed.into_iter().map(|l| format!("  {l}")).collect() });
            if !apply {
                lines.push("  repeat with --apply to author it".into());
            }
            answer(0, lines, Vec::new())
        }
        Err(WriteRefusal::Stale { said, .. }) => refuse(1, format!("fleet team set: STALE: {said}")),
        Err(WriteRefusal::Invalid(why)) => refuse(2, format!("fleet team set: {why}")),
        Err(WriteRefusal::Busy(why) | WriteRefusal::Unread(why)) => unknown(why),
    }
}
