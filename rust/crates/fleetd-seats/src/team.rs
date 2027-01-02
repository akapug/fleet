//! WHERE IT READS. The registry (`<global>/registry.json`, resolved through the front's file link via
//! `fleetd_infra::fs::shared_target`, its `projects`) names each project's path; the authored file
//! (`<global>/registry-authored.json`, else fab's `_global/registry-authored.json` beside a hub's `_global` — fab's home
//! is `FAB_HOME` when the process names one, else the `.fab` beside the fleet home) holds
//! each project's team under its key, or under `<key>/<sha1(path)[..8]>` for a re-registered path. An authored entry
//! counts only at the project's current location. The recognized team roles are fixed
//! (`Policy::of`: lead, builder, reviewer, checker).

use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// The largest registry, authored or settings file this reader decodes.
const MAX_BYTES: usize = 4 << 20;
const TEAM_OBJ_CACHE_CAP: usize = 32;
/// Built-in authored team roles.
const ROLES_DEFAULT: [&str; 4] = ["lead", "builder", "reviewer", "checker"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    pub share_min: i64,
    pub share_max: i64,
    pub roles: Vec<String>,
}

impl Policy {
    /// The fixed authored-team policy (`0..=100` shares and [`ROLES_DEFAULT`]).
    pub fn of(_get: impl Fn(&str) -> Option<Value>) -> Result<Policy, String> {
        Ok(Policy {
            share_min: 0,
            share_max: 100,
            roles: ROLES_DEFAULT.iter().map(|r| (*r).to_owned()).collect(),
        })
    }
}

/// The most characters a team's wish for the week holds.
const WISH_MAX: usize = 200;
/// How old a wish grows before its lead is asked once whether it still holds, in seconds.
pub(crate) const WISH_OLD_S: f64 = 7.0 * 86_400.0;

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

    /// What the owner wants from this team this week, as its record holds it: the words, who wrote them and when.
    pub fn wish(&self) -> Option<(&str, &str, i64)> {
        let wish = self.said.get("wish")?;
        Some((wish["text"].as_str().filter(|t| !t.is_empty())?, wish["by"].as_str()?, wish["ts"].as_i64()?))
    }

    /// The members the team names to stand in for its lead, in its order (`stands_in`, 1 first).
    pub fn stand_ins(&self) -> Vec<String> {
        let mut named: Vec<(i64, &str)> = self.members.iter().filter(|m| m["role"] != "lead")
            .filter_map(|m| Some((m["stands_in"].as_i64()?, m["seat"].as_str()?))).collect();
        named.sort_unstable();
        named.into_iter().map(|(_, seat)| seat.to_owned()).collect()
    }
}

/// The JSON object at `path`, decoded strictly and cached by settled `FileStamp` so repeat
/// team/lead lookups over unchanged `registry.json`, `registry-authored.json` and `settings.json`
/// pay 0 read bytes and 0 JSON decode; Ok(None) when the file is absent. Never caches failed reads.
pub(crate) fn read_obj_shared(path: &Path) -> Result<Option<Arc<Map<String, Value>>>, String> {
    use fleetd_infra::filecache::{hold_newest, settled_file, touch, FileStamp};
    type Entry = (PathBuf, FileStamp, Arc<Map<String, Value>>);
    static CACHE: OnceLock<Mutex<Vec<Entry>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let shown = path.display();
    let before = settled_file(path);
    if let Some((stamp, true)) = before {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, s, _)| p == path && *s == stamp) {
            let doc = Arc::clone(&held[pos].2);
            touch(&mut held, pos);
            return Ok(Some(doc));
        }
    }
    let bytes = match fleetd_infra::filecache::read_bounded(path, MAX_BYTES as u64) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _, _)| p != path);
            return Ok(None);
        }
        Err(e) => {
            cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _, _)| p != path);
            return Err(format!("{shown} does not read ({e})"));
        }
    };
    let map = match fleetd_infra::json::decode_strict(&bytes).map_err(|e| format!("{shown} does not decode ({e})")) {
        Ok(Value::Object(map)) => Arc::new(map),
        Ok(_) => {
            cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _, _)| p != path);
            return Err(format!("{shown} is not a JSON object"));
        }
        Err(why) => {
            cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _, _)| p != path);
            return Err(why);
        }
    };
    if let Some((stamp, true)) = before {
        if settled_file(path).is_some_and(|(after, settled)| settled && after == stamp) {
            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
            hold_newest(&mut held, TEAM_OBJ_CACHE_CAP, (path.to_path_buf(), stamp, Arc::clone(&map)), |a, b| a.0 == b.0);
        } else {
            cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _, _)| p != path);
        }
    } else {
        cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _, _)| p != path);
    }
    Ok(Some(map))
}

/// The JSON object at `path`, decoded strictly; Ok(None) when the file is absent.
pub(crate) fn read_obj(path: &Path) -> Result<Option<Map<String, Value>>, String> {
    Ok(read_obj_shared(path)?.map(|arc| (*arc).clone()))
}

/// The registered projects (`<global>/registry.json` `projects`, resolved through a front's shared file link); a home
/// with no registry yet is an empty population.
pub(crate) fn registered(global: &Path) -> Result<Map<String, Value>, String> {
    let link = global.join("registry.json");
    let path = fleetd_infra::fs::shared_target(&link).map_err(|e| format!("{} does not read ({e})", link.display()))?;
    let Some(doc) = read_obj_shared(&path)? else { return Ok(Map::new()) };
    match doc.get("projects") {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(p)) => Ok(with_former_names(global, p.clone())),
        Some(_) => Err("the registry's projects are not a mapping".into()),
    }
}

/// `projects` with the names each had before (`aliases`, which a rename writes in the authored layer alone) in its record,
/// so that [`registered_as`] leads an old name on for every reader. An authored layer that does not read adds none.
fn with_former_names(global: &Path, mut projects: Map<String, Value>) -> Map<String, Value> {
    let doc = authored_doc_shared(global).ok().flatten();
    for (key, entry) in doc.as_deref().and_then(|d| d.get("projects")).and_then(Value::as_object).into_iter().flatten() {
        let (Some(names @ Value::Array(_)), Some(Value::Object(rec))) = (entry.get("aliases"), projects.get_mut(key)) else { continue };
        rec.insert("aliases".into(), names.clone());
    }
    projects
}

/// The one project of `projects` registered as `name` (its name, else its key), with its key; where none is, the one that
/// had the name before ([`with_former_names`]). None for two of one name.
pub(crate) fn registered_as<'a>(projects: &'a Map<String, Value>, name: &str) -> Option<(&'a String, &'a Value)> {
    let now = |key: &str, rec: &Value| rec.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(key) == name;
    let before = |rec: &Value| rec.get("aliases").and_then(Value::as_array).is_some_and(|a| a.iter().any(|v| v.as_str() == Some(name)));
    let mut hits = projects.iter().filter(|(key, rec)| now(key, rec)).peekable();
    if hits.peek().is_some() { return hits.next().filter(|_| hits.next().is_none()); }
    let mut hits = projects.iter().filter(|(_, rec)| before(rec));
    hits.next().filter(|_| hits.next().is_none())
}

/// The key of the project `wanted` names (its name now or before, else its key), and those of `records` whose own record
/// names it: whom `fleet stop --project` and the console's Stop both mean. None: no such project is registered.
pub fn agents_of(global: &Path, wanted: &str, records: &std::collections::BTreeMap<String, Map<String, Value>>) -> Result<Option<(String, Vec<String>)>, String> {
    let projects = registered(global)?;
    let Some(key) = registered_as(&projects, wanted).map(|(key, _)| key.clone()).or_else(|| projects.contains_key(wanted).then(|| wanted.to_owned())) else { return Ok(None) };
    let of = |record: &Map<String, Value>| record.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()).is_some_and(|p| led_on(&projects, p) == key);
    let seats = records.iter().filter(|(_, record)| of(record)).map(|(seat, _)| seat.clone()).collect();
    Ok(Some((key, seats)))
}

/// The key a project answers to now: `name` when the registry holds it, else the project [`registered_as`] leads it on to.
/// This crate cannot call fleetd-tasks' `project_key`.
pub(crate) fn led_on(projects: &Map<String, Value>, name: &str) -> String {
    if projects.contains_key(name) { return name.to_owned(); }
    registered_as(projects, name).map_or_else(|| name.to_owned(), |(key, _)| key.clone())
}

/// The room of project `key`: its registered name, else its key.
pub fn room_of(global: &Path, key: &str) -> String {
    let name = registered(global).ok().and_then(|p| p.get(key)?.get("name")?.as_str().filter(|n| !n.is_empty()).map(str::to_owned));
    name.unwrap_or_else(|| key.to_owned())
}

/// The authored file this reader reads and [`write_team`] writes: the one beside the registry when it is there, else fab's
/// beside a hub's `_global` (fab's home is `FAB_HOME` when the process names one, else the `.fab` beside the fleet home,
/// [`fleetd_infra::fabhome::composed_in`] — the file the front writes, `fleetd_store::registry_bindings::registry_paths`),
/// else (no hub) the one beside the registry.
pub fn authored_path(global: &Path) -> std::path::PathBuf {
    authored_path_in(global, &fleetd_infra::fabhome::process_env)
}

/// [`authored_path`], reading the environment through `env` (a test's own reader, so a test never touches the process env).
pub(crate) fn authored_path_in(global: &Path, env: &dyn Fn(&str) -> Option<String>) -> std::path::PathBuf {
    let beside = global.join("registry-authored.json");
    if std::fs::symlink_metadata(&beside).is_ok() {
        return beside;
    }
    let fleet_home = (global.file_name().and_then(|n| n.to_str()) == Some("_global")).then(|| global.parent()).flatten();
    fleet_home.map_or_else(|| beside.clone(), |fleet_home| {
        fleetd_infra::fabhome::composed_in(fleet_home, env).join("_global").join("registry-authored.json")
    })
}

/// The authored file ([`authored_path`]); Ok(None) when it is not there.
pub(crate) fn authored_doc_shared(global: &Path) -> Result<Option<Arc<Map<String, Value>>>, String> {
    read_obj_shared(&authored_path(global))
}

fn authored_doc(global: &Path) -> Result<Option<Map<String, Value>>, String> {
    Ok(authored_doc_shared(global)?.map(|arc| (*arc).clone()))
}

/// Whether `repo` (a real path) is the checkout of a project somebody registered: an authored entry names it, and not as
/// external. `registry.json` is no answer here: it lists every repository its scan met on the disk, a download too.
pub(crate) fn registered_checkout(global: &Path, repo: &Path) -> Result<bool, String> {
    let doc = authored_doc(global)?.unwrap_or_default();
    let own = |entry: &Value| entry.get("external").is_none_or(|v| v.is_null() || v == false);
    let stands = |entry: &Value| entry.get("path").and_then(Value::as_str).filter(|p| Path::new(p).is_absolute())
        .and_then(|p| std::fs::canonicalize(p).ok()).is_some_and(|p| p == repo);
    match doc.get("projects") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Object(projects)) => Ok(projects.values().any(|entry| own(entry) && stands(entry))),
        Some(_) => Err("the authored registry's projects are not a mapping".into()),
    }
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
        let allowed = policy.roles.join(", ");
        let why = if !named {
            Some(format!("names {seat} badly (a seat is letters, digits, dot, underscore and dash)"))
        } else if seen.contains(&seat.to_ascii_lowercase()) {
            Some(format!("names {seat} twice"))
        } else if !policy.roles.iter().any(|r| r == role) {
            Some(format!("gives {seat} the role {role:?}, which is outside the allowed team roles ({allowed})"))
        } else {
            None
        };
        if let Some(why) = why {
            return Err(bad(&why));
        }
        seen.insert(seat.to_ascii_lowercase());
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
    let rec = projects.get(key).ok_or_else(|| format!("project {key} is not registered; `fleet projects list` names them"))?;
    let rec_path = rec.get("path").and_then(Value::as_str).unwrap_or("");
    team_at(global, key, rec_path, policy)
}

pub fn lead(global: &Path, key: &str, policy: &Policy) -> Result<Option<String>, String> {
    Ok(team_of(global, key, policy)?.and_then(|t| Team::lead(&t)))
}

/// Project `key`'s authored lead, resolving `policy` lazily only when `key` is registered and has an authored team to
/// validate (so callers on homes with no registry or authored team never read `<global>/settings.json`).
pub(crate) fn lead_lazy(global: &Path, key: &str, policy: impl FnOnce() -> Result<Policy, String>) -> Result<Option<String>, String> {
    let projects = registered(global)?;
    let rec = projects.get(key).ok_or_else(|| format!("project {key} is not registered; `fleet projects list` names them"))?;
    let rec_path = rec.get("path").and_then(Value::as_str).unwrap_or("");
    let Some(doc) = authored_doc_shared(global)? else { return Ok(None) };
    let authored = doc.get("projects").and_then(Value::as_object).ok_or("the authored registry's projects are not a mapping")?;
    let Some(said) = authored_entry(authored, key, rec_path)? else { return Ok(None) };
    if said.get("team").is_none() {
        return Ok(None);
    }
    let policy = policy()?;
    Ok(team_in_doc(&doc, key, rec_path, &policy)?.and_then(|t| Team::lead(&t)))
}

/// A non-retired project led by a seat, with its authored `fleet projects say` sentence when present.
#[derive(Clone, Debug, PartialEq)]
pub struct LedSaid {
    pub project: String,
    pub said_text: Option<String>,
    pub said_ts: Option<f64>,
}

/// Every active (non-retired) registered project whose authored team names `seat` as its sole lead,
/// together with its authored `said` sentence `(text, ts)` if written. Reads through the stat-cached
/// registry and authored layer (`read_obj_shared`, 0 bytes read when unchanged).
pub fn led_projects_said(global: &Path, seat: &str, policy: &Policy) -> Result<Vec<LedSaid>, String> {
    let Some(authored) = authored_doc_shared(global)? else {
        return Ok(Vec::new());
    };
    let Some(auth_projects) = authored.get("projects").and_then(Value::as_object) else {
        return Err("the authored registry's projects are not a mapping".into());
    };
    let reg_projects = registered(global)?;
    let mut out = Vec::new();
    for (key, rec) in &reg_projects {
        if crate::pytext::py_truthy(rec.get("retired")) {
            continue;
        }
        let rec_path = rec.get("path").and_then(Value::as_str).unwrap_or("");
        let Ok(Some(entry)) = authored_entry(auth_projects, key, rec_path) else {
            continue;
        };
        if crate::pytext::py_truthy(entry.get("retired")) {
            continue;
        }
        let Ok(Some(team)) = team_in_doc(&authored, key, rec_path, policy) else {
            continue;
        };
        if !team.lead().is_some_and(|lead| lead.eq_ignore_ascii_case(seat)) {
            continue;
        }
        let said = entry.get("said").and_then(Value::as_object);
        let said_text = said
            .and_then(|s| s.get("text"))
            .and_then(Value::as_str)
            .filter(|t| !t.trim().is_empty())
            .map(str::to_owned);
        let said_ts = said
            .and_then(|s| s.get("ts"))
            .and_then(Value::as_f64)
            .filter(|t| t.is_finite());
        out.push(LedSaid { project: key.clone(), said_text, said_ts });
    }
    Ok(out)
}

/// The team policy this home's settings file holds (`<global>/settings.json`, a missing file the defaults).
pub fn home_policy(global: &Path) -> Result<Policy, String> {
    let settings = read_obj_shared(&global.join("settings.json"))?;
    Policy::of(|k| settings.as_deref().and_then(|m| m.get(k)).cloned())
}


/// The one line that says a team's wish, dated on the owner's clock (`clock.zone`); None where nobody wrote one.
pub fn wish_line(global: &Path, team: &Team) -> Option<String> {
    let (text, by, ts) = team.wish()?;
    let settings = read_obj(&global.join("settings.json")).ok().flatten().unwrap_or_default();
    let (_, month, day) = fleetd_infra::stepins::owner_zone(settings.get("clock.zone").and_then(Value::as_str)).1.date_at(ts);
    Some(format!("This week: {text} ({by}, {month:02}-{day:02})"))
}

// ---------------------------------------------------------------- who stands in for a lead (written by [`crate::standin`])

pub(crate) fn stand_ins_path(global: &Path) -> std::path::PathBuf {
    global.join("stand-ins.json")
}

/// The record that holds for `key` at `now` while `lead` leads it; Err when the file does not read, which is not nobody.
pub(crate) fn stand_in(global: &Path, key: &str, lead: &str, now: f64) -> Result<Option<Map<String, Value>>, String> {
    Ok(read_obj(&stand_ins_path(global))?.and_then(|doc| holding(global, &doc, key, lead, now)))
}

/// [`stand_in`] in a document already read: its seat under the name it has now.
pub(crate) fn holding(global: &Path, doc: &Map<String, Value>, key: &str, lead: &str, now: f64) -> Option<Map<String, Value>> {
    // Written for the lead under a name it had then: a rename ends no stand-in.
    let renamed = |of: &str| crate::record::current_names(global).get(&of.to_lowercase()).is_some_and(|now| now.eq_ignore_ascii_case(lead));
    let mut held = doc.get(key)?.as_object().filter(|record| record.get("until").and_then(Value::as_f64).is_some_and(|until| now < until)
        && record.get("lead").and_then(Value::as_str).is_some_and(|of| of.eq_ignore_ascii_case(lead) || renamed(of)))?.clone();
    if let Some(Value::String(seat)) = held.get_mut("seat") {
        *seat = crate::record::current_name(global, &global.join("fleetd-front"), std::mem::take(seat));
    }
    Some(held)
}

/// Who is told, asked and handed what `lead`, the authored lead of `project` (its key or its name), is: the seat that
/// stands in for it, else `lead`, also where the file does not read: an ask goes somewhere.
pub fn instead(global: &Path, project: &str, lead: String, now: f64) -> String {
    let named = |key: &str| stand_in(global, key, &lead, now).ok().flatten().and_then(|r| r.get("seat").and_then(Value::as_str).map(str::to_owned));
    named(project)
        .or_else(|| {
            let projects = stand_ins_path(global).exists().then(|| registered(global).ok()).flatten()?;
            named(registered_as(&projects, project)?.0)
        })
        .unwrap_or(lead)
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
    /// The team's wish for the week: None keeps the one that stands, "" removes it, words replace it, dated by this write.
    pub wish: Option<&'a str>,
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

pub(crate) fn registry_lock(global: &Path, wait: std::time::Duration) -> Result<fleetd_infra::fs::LockGuard, WriteRefusal> {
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
    let mut member = PyJson::obj([("seat", word("seat")), ("family", word("family")), ("role", word("role"))]);
    if let Some(place) = m.get("stands_in").and_then(Value::as_i64) {
        member.set("stands_in", PyJson::int(place));
    }
    member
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
    let wish = w.wish.map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "));
    if let Some(n) = wish.as_ref().map(|text| text.chars().count()).filter(|n| *n > WISH_MAX) {
        return Err(Invalid(format!("the wish is {n} characters and at most {WISH_MAX} are kept")));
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
    let mut team = PyJson::obj([
        ("members", PyJson::Array(w.members.iter().map(member_py).collect())),
        ("shares", PyJson::Object(shares)),
        ("v", PyJson::int(now_v + 1)),
        ("by", PyJson::str(by)),
        ("ts", PyJson::int(ts)),
        ("reason", PyJson::str(&reason)),
    ]);
    // The members this write replaces, for the owner's take-back.
    if let Some(was) = &was {
        team.set("before", PyJson::Array(was.members.iter().map(member_py).collect()));
    }
    let kept = was.as_ref().and_then(Team::wish).map(|(text, by, at)| (text.to_owned(), by.to_owned(), at));
    if let Some((text, by, at)) = wish.map_or(kept, |text| (!text.is_empty()).then(|| (text, by.to_owned(), ts))) {
        team.set("wish", PyJson::obj([("text", PyJson::str(&text)), ("by", PyJson::str(&by)), ("ts", PyJson::int(at))]));
    }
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

// ---------------------------------------------------------------- a rename's relabel (`fleet seat rename`)

/// One project's team that names a seat under the name it is leaving, and the same list as the rename leaves it: the
/// name swapped where it stands, role and family kept. A list that holds both names keeps the new name's entry, in the
/// old name's role. No list gains a member.
pub struct Relabel {
    key: String,
    v: i64,
    role: String,
    /// What the line adds when the list held both names.
    also: Option<String>,
    was: Vec<Value>,
    now: Vec<Value>,
    reason: String,
}

impl Relabel {
    /// The plan's line.
    pub fn line(&self) -> String {
        format!("team {}: {}, version {}{}", self.key, self.role, self.v, self.also.as_deref().unwrap_or(""))
    }

    fn write(&self, global: &Path, by: &str, expect: i64, members: &[Value], reason: &str, apply: bool) -> Result<(), String> {
        let policy = home_policy(global)?;
        // A relabel is not the place to demand a lead: a list that had none keeps none.
        let w = TeamWrite { key: &self.key, expect, members, by, reason, no_lead: true, wish: None, apply, lock_wait: LOCK_WAIT };
        write_team(global, &w, &policy).map(drop).map_err(|why| format!("the team of {}: {why}", self.key))
    }

    /// Write the list, one version up.
    pub fn apply(&self, global: &Path, by: &str) -> Result<(), String> {
        self.write(global, by, self.v, &self.now, &self.reason, true)
    }

    /// Put the members back as they stood, again one version up; refused when somebody wrote the team since.
    pub fn undo(&self, global: &Path, by: &str) -> Result<(), String> {
        self.write(global, by, self.v + 1, &self.was, &format!("{}: undone, the rename did not finish", self.reason), true)
    }
}

/// Every registered project whose authored team names `old`, each checked through the writer's dry run, so a list that
/// could not be written stops the rename before its first write. Reads nothing more when no authored team names `old`.
pub fn relabels(global: &Path, old: &str, new: &str, by: &str) -> Result<Vec<Relabel>, String> {
    let is = |m: &Value, name: &str| m["seat"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(name));
    let names = |entry: &Value| entry.pointer("/team/members").and_then(Value::as_array).is_some_and(|m| m.iter().any(|m| is(m, old)));
    let doc = authored_doc(global)?.unwrap_or_default();
    let Some(entries) = doc.get("projects").and_then(Value::as_object).filter(|p| p.values().any(names)) else { return Ok(Vec::new()) };
    let policy = home_policy(global)?;
    let mut out = Vec::new();
    for (key, rec) in registered(global)? {
        // The project's own entry, or a path-stamped one.
        if !entries.iter().any(|(k, e)| k.strip_prefix(key.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')) && names(e)) {
            continue;
        }
        let path = rec.get("path").and_then(Value::as_str).unwrap_or("");
        let Some(team) = team_in_doc(&doc, &key, path, &policy)? else { continue };
        let Some(role) = team.members.iter().find(|m| is(m, old)).and_then(|m| m["role"].as_str()).map(str::to_owned) else { continue };
        let also = team.members.iter().find(|m| is(m, new)).and_then(|m| m["role"].as_str())
            .map(|was| format!("; {new} was on it too as {was}: one entry stays, as {role}"));
        let mut now = team.members.clone();
        if also.is_some() {
            now.retain(|m| !is(m, old));
        }
        for m in &mut now {
            if is(m, old) {
                m["seat"] = Value::from(new);
            } else if is(m, new) {
                m["role"] = Value::from(role.as_str());
            }
        }
        let one = Relabel { key, v: team.v, role, also, was: team.members, now, reason: format!("renamed {old} -> {new}") };
        one.write(global, by, one.v, &one.now, &one.reason, false)?;
        out.push(one);
    }
    Ok(out)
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
        // A lead stands in for nobody, and its old place among them does not come back when it stops leading.
        if let Some(member) = out[i].as_object_mut().filter(|_| role == "lead") {
            member.remove("stands_in");
        }
    }
    Ok(out)
}

/// A seat whose OWN record names this project joins its team as a builder by itself, so naming it a stand-in needs
/// no second write first. None when the record does not read or names another project.
pub fn member_of_own_record(global: &Path, key: &str, seat: &str) -> Option<Value> {
    let record = crate::carryoptin::record_of(None, global, seat)?;
    let named = record.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty())?;
    // Its own word for the project, or the registry's key of that word (the two differ for a renamed project).
    let ours = named == key || registered(global).ok().is_some_and(|projects| registered_as(&projects, key).is_some_and(|(k, _)| named == k));
    if !ours {
        return None;
    }
    let family = record.get("family").and_then(Value::as_str).map(str::trim).filter(|f| !f.is_empty()).unwrap_or("");
    if family.is_empty() {
        return None;
    }
    Some(serde_json::json!({"seat": seat, "family": family, "role": "builder"}))
}

/// `fleet team set --stand-ins A,B`: these members stand in for the lead, in this order, and no other; "none" names nobody.
pub fn name_stand_ins(global: &Path, key: &str, members: &mut Vec<Value>, names: &str) -> Result<(), String> {
    for member in members.iter_mut().filter_map(Value::as_object_mut) {
        member.remove("stands_in");
    }
    // The rank is the order NAMED (`at + 1` of the old loop, kept); the place is where the member stands, which for a
    // seat joined by its own record is the end of the list.
    for (rank, name) in names.split(',').filter(|n| *n != "none").enumerate() {
        if members.iter().any(|m| m["role"] == "lead" && m["seat"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(name))) {
            return Err(format!("{name:?} leads {key}, so it cannot stand in for itself; name another agent of the team"));
        }
        let found = members.iter().position(|m| m["role"] != "lead" && m["seat"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(name)));
        let at = match found {
            Some(i) => i,
            None => match member_of_own_record(global, key, name) {
                Some(member) => {
                    members.push(member);
                    members.len() - 1
                }
                None => {
                    let v = home_policy(global).and_then(|p| team_of(global, key, &p)).map_or_else(|_| "V".to_owned(), |t| t.map_or(0, |t| t.v).to_string());
                    return Err(format!("{name:?} is not on the team beside its lead, and its own record names no project, so it cannot stand in for it; put it on the team first (fleet team set {key} --expect {v} --add {name}:builder:FAMILY --reason TEXT --apply)"))
                }
            },
        };
        members[at]["stands_in"] = Value::from(rank as i64 + 1);
    }
    Ok(())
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

pub const SET_USAGE: &str = "usage: fleet team set PROJECT --expect V [--add SEAT:ROLE:FAMILY]... [--remove SEAT]... [--role SEAT:ROLE]... [--stand-ins SEAT,SEAT|none] [--wish TEXT|none] [--no-lead] --reason TEXT [--apply]\n  --expect is the version you read (fleet team PROJECT; 0 when none is authored). Leaving off --apply is a preview that writes nothing.\n  --stand-ins names who answers for the lead while it is out (after 30 min quiet), the first one that can.\n  --wish is what the owner wants from the team this week, said to each of its agents; at most 200 characters.\n  Only the project's lead, the owner's door, or a seat holding seats.manage may change a team.";

/// `fleet team`'s usage: the read, and where the write is.
pub const USAGE: &str = "usage: fleet team PROJECT... [--json] [--places: without counting helpers]\n  The team in its places: the chief, the lead and who stands in, then every agent of the project with who fills its place now, what it may change and its helpers; the version, who set it and why. Several projects are read together, with --json only. Reads only; fleet projects list names the projects.\n  fleet team set --help changes a team.";

/// Whether every agent of this install may land in the project `project` (one of `listed` registered) without being
/// on its team: it is the only, non-external project and its checkout is here, so every key's own checkout is it —
/// the read [`also_lands`] prints as "every agent of this install".
pub(crate) fn every_agent_lands(project: &Value, listed: usize) -> bool {
    let external = project["external"].as_bool() == Some(true) || ["kind", "status"].iter().any(|f| project[*f] == "external");
    let path = project["path"].as_str().unwrap_or("FOLDER");
    listed == 1 && !external && Path::new(path).is_dir()
}

/// Who may land in the project without being on its team. The right (fleetd-land right.rs) lets a key land in the checkout it
/// is bound to, and every ordinary seat's is the server's own repository. The server takes the only local project of the list
/// for that one (fleetd-front derived_estate_home); with several, only its start says which, and that is not read here.
fn also_lands(key: &str, project: &Value, listed: usize) -> String {
    let path = project["path"].as_str().unwrap_or("FOLDER");
    if every_agent_lands(project, listed) {
        format!("May land without being on the team: every agent of this install, because {key} is its only project")
    } else {
        format!("May land without being on the team: every agent of this install, if the server was started for this project. To ask for one agent, in its own window: fleet land may {path}")
    }
}

/// The `fleet team set` line that puts `spec` on `key`'s team at version `v`, filled in by the caller; printed, never run here.
pub(crate) fn set_line(key: &str, v: i64, spec: &str, reason: &str) -> String {
    format!("fleet team set {key} --expect {v} --add {spec} --reason {reason} --apply")
}

/// What an add and a start say while `seat` is not on its project's team, so it cannot land until somebody puts it there:
/// the line to run, filled in, for whoever may (it is printed, never run here, and gives nobody a right). None once the
/// seat is on the team, or when its record names no registered project.
fn join_line(global: &Path, seat: &str, record: &Map<String, Value>) -> Option<String> {
    let word = |k: &str| record.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let project = word("project")?;
    let unknown = |why: String| Some(format!("team: whether {seat} is on the team of {project} is UNKNOWN: {why}; fleet team {project} reads it"));
    let projects = match registered(global) { Ok(p) => p, Err(why) => return unknown(why) };
    let (key, _) = registered_as(&projects, project)?;
    let (policy, team) = match home_policy(global).and_then(|p| team_of(global, key, &p).map(|t| (p, t))) { Ok(read) => read, Err(why) => return unknown(why) };
    if team.as_ref().is_some_and(|t| t.members.iter().any(|m| m["seat"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(seat)))) { return None; }
    let role = member_role(record, &policy);
    let line = set_line(key, team.map_or(0, |t| t.v), &format!("{seat}:{role}:{}", word("family").unwrap_or("FAMILY")), &format!("'new agent {seat}'"));
    Some(format!("team: {seat} is not on the team of {key}; its lead, a seat holding {TEAM_GRANT} or the owner puts it there: {line}"))
}

pub(crate) fn join_at_open(global: &Path, seat: &str, record: &Map<String, Value>, caller: Option<&Value>) -> Vec<String> {
    let word = |k: &str| record.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let projects = registered(global).unwrap_or_default();
    let checkout = word("worktree").and_then(|room| std::fs::canonicalize(crate::seattree::repo_of_new_room(room).unwrap_or_else(|| room.into())).ok());
    let code = projects.iter().find(|(_, p)| p["path"].as_str().and_then(|p| std::fs::canonicalize(p).ok()).is_some_and(|p| Some(p) == checkout));
    let mut named: Vec<&str> = word("project").map(|p| registered_as(&projects, p).map_or(p, |(key, _)| key.as_str())).into_iter().collect();
    named.extend(code.map(|(key, _)| key.as_str()).filter(|key| !named.contains(key)));
    named.into_iter().filter_map(|project| {
        let mut record = record.clone();
        record.insert("project".into(), Value::from(project));
        let line = join_line(global, seat, &record)?;
        let put = || -> Option<Result<String, String>> {
            if !crate::record::never_started(&record) { return None; }
            let by = caller?.get("name")?.as_str().filter(|n| !n.is_empty())?;
            let family = record.get("family")?.as_str().filter(|f| !f.is_empty())?;
            let (key, _) = registered_as(&projects, project)?;
            let policy = home_policy(global).ok()?;
            let team = team_of(global, key, &policy).ok()?;
            may_author(caller, team.as_ref().and_then(Team::lead).as_deref()).ok()?;
            let (v, was) = team.as_ref().map_or((0, Vec::new()), |t| (t.v, t.members.clone()));
            let role = member_role(&record, &policy);
            Some(edit(&was, &[format!("{seat}:{role}:{family}")], &[], &[]).and_then(|members| {
                let w = TeamWrite { key, expect: v, members: &members, by, reason: &format!("new agent {seat}"), no_lead: true, wish: None, apply: true, lock_wait: LOCK_WAIT };
                write_team(global, &w, &policy).map(|done| format!("team: {seat} is now on the team of {key} as {role} ({family}), version {}", done.team.v)).map_err(|why| why.to_string())
            }))
        };
        Some(match put() {
            Some(Ok(done)) => done,
            Some(Err(why)) => format!("{line} (not put there now: {why})"),
            None => line,
        })
    }).collect()
}

/// The role an agent joins a team in. A second lead is one the writer refuses, so a record that says lead joins as a builder.
fn member_role<'a>(record: &'a Map<String, Value>, policy: &Policy) -> &'a str {
    record.get("role").and_then(Value::as_str).map(str::trim).filter(|r| *r != "lead" && policy.roles.iter().any(|p| p == r)).unwrap_or("builder")
}

fn show(global: &Path, args: &[String], now: f64, chart: Option<&ChartFn<'_>>) -> Result<Vec<String>, (i32, String)> {
    let json = args.iter().any(|a| a == "--json");
    let words: Vec<&String> = args.iter().filter(|a| !matches!(a.as_str(), "--json" | "--places")).collect();
    if json && words.len() > 1 {
        // One list, over one read of the agents; a project that does not read says so in its own entry.
        let docs = words.iter().map(|key| match show(global, &[(*key).clone(), "--json".to_owned()], now, chart) {
            Ok(doc) => doc.concat(),
            Err((_, why)) => serde_json::json!({"project": key, "chart_unknown": why}).to_string(),
        });
        return Ok(vec![format!("[{}]", docs.collect::<Vec<_>>().join(","))]);
    }
    let [key] = words.as_slice() else { return Err((2, format!("fleet team: name one project\n{USAGE}"))) };
    if key.starts_with('-') {
        return Err((2, format!("fleet team: unknown flag {key}\n{USAGE}")));
    }
    let unknown = |why: String| (1, format!("fleet team {key}: UNKNOWN: {why}"));
    let projects = registered(global).map_err(unknown)?;
    let key = &led_on(&projects, key);
    let Some(project) = projects.get(key.as_str()) else {
        return Err((1, format!("fleet team {key}: no such project. Next: fleet projects list")));
    };
    let team = home_policy(global).and_then(|policy| team_of(global, key, &policy)).map_err(unknown)?;
    let said = |k: &str| team.as_ref().and_then(|t| t.said.get(k)).cloned().unwrap_or(Value::Null);
    let (v, members) = team.as_ref().map_or((0, Vec::new()), |t| (t.v, t.members.clone()));
    let style = fleetd_infra::teamstyle::worn(global);
    let post = |role: &str| style.as_ref().map(|style| style.title(role, "").to_owned());
    // The chart (duty::chart) is every agent's place; without it the authored list alone is shown.
    let chart = chart.map(|read| read(key, team.as_ref()));
    if json {
        let members: Vec<Value> = members
            .iter()
            .map(|m| {
                let mut o = m.as_object().cloned().unwrap_or_default();
                if let Some(p) = post(m["role"].as_str().unwrap_or("")) {
                    o.insert("post".into(), Value::String(p));
                }
                Value::Object(o)
            })
            .collect();
        let mut doc = serde_json::json!({"project": key, "v": v, "members": members, "by": said("by"), "ts": said("ts"), "reason": said("reason"), "wish": said("wish")});
        match chart {
            Some(Ok((_, chart))) => doc["chart"] = chart,
            Some(Err(why)) => doc["chart_unknown"] = Value::from(why),
            None => {}
        }
        return Ok(vec![doc.to_string()]);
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
    lines.extend(team.as_ref().and_then(|t| wish_line(global, t)));
    let listed = || members.iter().map(|m| {
        let role = m["role"].as_str().unwrap_or("?");
        let seat = m["seat"].as_str().unwrap_or("?");
        let family = m["family"].as_str().unwrap_or("?");
        match post(role) {
            Some(p) => format!("  {:<9} {} ({}) — {p}", role, seat, family),
            None => format!("  {:<9} {} ({})", role, seat, family),
        }
    });
    match chart {
        Some(Ok((chart, _))) => lines.extend(chart),
        Some(Err(why)) => lines.extend(listed().chain([format!("  who is in which place is UNKNOWN: {why}")])),
        None => lines.extend(listed()),
    }
    if let Some(why) = said("reason").as_str().filter(|r| !r.is_empty()) {
        lines.push(format!("  why: {why}"));
    }
    lines.push(also_lands(key, project, projects.len()));
    lines.push(format!("Put a seat on it: {}", set_line(key, v, "SEAT:builder:FAMILY", "TEXT")));
    lines.push(format!("Who may: its lead, a seat holding {TEAM_GRANT}, or the owner on the Team tab of the Agents page"));
    Ok(lines)
}

pub const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Whether a project is on the shelf: nobody leads it and no seat's record names it (`named`:
/// [`crate::record::seat_projects_of`]; unread, nobody is).
pub fn shelved(led: bool, project: &str, named: &Option<BTreeSet<String>>) -> bool {
    !led && named.as_ref().is_some_and(|named| !named.contains(project))
}

/// The capability that writes any project's team from a seat (the registry grant): the integrator's `seats.manage`.
pub const TEAM_GRANT: &str = "seats.manage";

/// Whether `caller` may write a project's own record from a seat: its `lead` may, and a seat holding [`TEAM_GRANT`]. The
/// owner writes through his own doors. Err: who does lead it.
pub fn may_author(caller: Option<&Value>, lead: Option<&str>) -> Result<(), String> {
    let name = caller.and_then(|c| c.get("name")).and_then(Value::as_str).filter(|n| !n.is_empty());
    if holds_grant(caller) || matches!((name, lead), (Some(n), Some(l)) if l.eq_ignore_ascii_case(n)) {
        return Ok(());
    }
    Err(lead.map_or_else(|| "nobody leads it".to_owned(), |l| format!("its lead is {l}")))
}

fn holds_grant(caller: Option<&Value>) -> bool {
    caller.and_then(|c| c.get("capabilities")).and_then(Value::as_array)
        .is_some_and(|caps| caps.iter().any(|c| c.as_str().is_some_and(|c| c == TEAM_GRANT || c == "*")))
}

pub fn serve(global: &Path, words: &[String], caller: Option<&Value>, lock_wait: std::time::Duration) -> Value {
    serve_charted(global, words, caller, lock_wait, None)
}

/// A project's chart, over the team its caller read, as (its lines, its object), or why it does not read.
pub type ChartFn<'a> = dyn Fn(&str, Option<&Team>) -> Result<(Vec<String>, Value), String> + 'a;

/// [`serve`] with the reader of a project's chart, which the read shows in place of the authored list.
pub fn serve_charted(global: &Path, words: &[String], caller: Option<&Value>, lock_wait: std::time::Duration, chart: Option<&ChartFn<'_>>) -> Value {
    let answer = |rc: i32, lines: Vec<String>, notes: Vec<String>| serde_json::json!({"lines": lines, "notes": notes, "rc": rc});
    let refuse = |rc: i32, note: String| answer(rc, Vec::new(), vec![note]);
    let args = words.get(1..).unwrap_or_default();
    let set = args.first().map(String::as_str) == Some("set");
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help" | "help")) {
        return answer(0, if set { SET_USAGE } else { USAGE }.lines().map(str::to_owned).collect(), Vec::new());
    }
    if !set {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        return show(global, args, now, chart).map_or_else(|(rc, why)| refuse(rc, why), |lines| answer(0, lines, Vec::new()));
    }
    let (mut pos, mut add, mut remove, mut roles) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut expect, mut reason, mut stand_ins, mut wish, mut no_lead, mut apply) = (None, None, None, None, false, false);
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
            "--stand-ins" if stand_ins.is_none() => value("--stand-ins").map(|v| stand_ins = Some(v)),
            "--wish" if wish.is_none() => value("--wish").map(|v: String| wish = Some(v)),
            "--expect" | "--reason" | "--stand-ins" | "--wish" => Err(format!("{a} given twice")),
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
    if add.is_empty() && remove.is_empty() && roles.is_empty() && stand_ins.is_none() && wish.is_none() {
        return refuse(2, "fleet team set: nothing to change: --add, --remove, --role, --stand-ins or --wish".into());
    }
    if wish.as_deref().is_some_and(|text| text.trim().is_empty()) {
        return refuse(2, "fleet team set: --wish takes the words, or none".into());
    }
    let wish = wish.as_deref().map(|text| if text.trim() == "none" { "" } else { text });
    let Some(name) = caller.and_then(|c| c.get("name")).and_then(Value::as_str).filter(|n| !n.is_empty()) else {
        return refuse(1, "fleet team set: no seat identity on this call; a team change records who made it, so nothing was written".into());
    };
    let unknown = |why: String| refuse(1, format!("fleet team set: UNKNOWN: {why}; nothing was written"));
    let policy = match home_policy(global) {
        Ok(p) => p,
        Err(why) => return unknown(why),
    };
    let key = &registered(global).map_or_else(|_| key.clone(), |p| led_on(&p, key));
    let rec_path = match registered(global) {
        Ok(p) => match p.get(key.as_str()).and_then(|r| r.get("path")).and_then(Value::as_str) {
            Some(path) => path.to_owned(),
            None => return refuse(1, format!("fleet team set: unknown project '{key}'")),
        },
        Err(why) => return unknown(why),
    };
    let current = match team_at(global, key, &rec_path, &policy) {
        Ok(t) => t,
        Err(_) if holds_grant(caller) => None,
        Err(why) => return unknown(why),
    };
    let lead = current.as_ref().and_then(Team::lead);
    if let Err(led) = may_author(caller, lead.as_deref()) {
        return refuse(1, format!("fleet team set: {name} may not change {key}'s team ({led}): only the project's lead, the owner's door (the Team tab), or a seat holding {TEAM_GRANT} may; nothing was written"));
    }
    let base = current.as_ref().map(|t| t.members.clone()).unwrap_or_default();
    let edited = edit(&base, &add, &remove, &roles).and_then(|mut m| {
        stand_ins.as_deref().map_or(Ok(()), |names| name_stand_ins(global, key, &mut m, names))?;
        Ok(m)
    });
    let members = match edited {
        Ok(m) => m,
        Err(problem) => return refuse(2, format!("fleet team set: {problem}")),
    };
    // An added name no record knows may be a planned agent: said, not refused. A record's family is the agent's.
    let mut unrecorded = Vec::new();
    for spec in &add {
        let mut part = spec.split(':');
        let (Some(seat), Some(role), Some(family)) = (part.next(), part.next(), part.next()) else { continue };
        let Some(record) = crate::carryoptin::record_of(None, global, seat) else {
            unrecorded.push(format!("  {seat}: no agent of that name is recorded yet"));
            continue;
        };
        if let Some(own) = record.get("family").and_then(Value::as_str).map(str::trim).filter(|f| !f.is_empty() && !f.eq_ignore_ascii_case(family)) {
            return refuse(2, format!("fleet team set: {seat} is recorded as family {own}, not {family}; --add {seat}:{role}:{own}; nothing was written"));
        }
    }
    let w = TeamWrite { key, expect, members: &members, by: name, reason: &reason, no_lead, wish, apply, lock_wait };
    match write_team(global, &w, &policy) {
        Ok(done) => {
            let mut lines = vec![format!("fleet team set: {} {key} v{expect} -> v{}", if apply { "applied" } else { "dry-run" }, done.team.v)];
            let changed = diff(&base, &done.team.members);
            lines.extend(if changed.is_empty() { vec!["  (no member changed)".to_owned()] } else { changed.into_iter().map(|l| format!("  {l}")).collect() });
            lines.append(&mut unrecorded);
            if stand_ins.is_some() {
                lines.push(format!("  stands in for the lead, in order: {}", Some(done.team.stand_ins().join(", ")).filter(|s| !s.is_empty()).unwrap_or_else(|| "nobody".into())));
            }
            if wish.is_some() {
                lines.push(format!("  {}", wish_line(global, &done.team).unwrap_or_else(|| "This week: nothing".into())));
            }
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

#[cfg(test)]
mod agents_of_tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn agents_of_matches_records_storing_project_key_when_name_differs() {
        let dir = std::env::temp_dir().join(format!(
            "fleet-agents-of-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("registry.json"),
            json!({"version": 1, "projects": {"kettles-repo": {"name": "Kettles", "path": "/home/op/kettles"}}}).to_string(),
        )
        .unwrap();
        let rec = |p: &str| json!({"project": p}).as_object().cloned().unwrap();
        let records = BTreeMap::from([
            ("bert".to_owned(), rec("kettles-repo")),
            ("carl".to_owned(), rec("Kettles")),
            ("dora".to_owned(), rec("other")),
        ]);
        let want = Some(("kettles-repo".to_owned(), vec!["bert".to_owned(), "carl".to_owned()]));
        assert_eq!(agents_of(&dir, "kettles-repo", &records).unwrap(), want);
        assert_eq!(agents_of(&dir, "Kettles", &records).unwrap(), want);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod authored_path_tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    /// A test's own environment reader: the pairs it holds, nothing else. No test touches the process env.
    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: BTreeMap<String, String> = pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        move |k: &str| map.get(k).cloned()
    }

    struct Scratch(PathBuf);
    impl Scratch {
        /// A made home: `<tmp>/home/.fleet/_global` (the hub's global dir) and `<tmp>/fabhome/_global`.
        fn new(tag: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!("g5-team-authored-{tag}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("home/.fleet/_global")).unwrap();
            std::fs::create_dir_all(dir.join("fabhome/_global")).unwrap();
            Scratch(dir)
        }
        fn global(&self) -> PathBuf { self.0.join("home/.fleet/_global") }
    }
    impl Drop for Scratch {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    /// No FAB_HOME: the path is byte for byte as today — the `.fab/_global` file beside the fleet home.
    #[test]
    fn authored_path_without_fab_home_is_the_fab_beside_the_fleet_home() {
        let tmp = Scratch::new("no-fab-home");
        let global = tmp.global();
        let env = env_of(&[("HOME", &tmp.0.join("home").to_string_lossy())]);
        assert_eq!(
            authored_path_in(&global, &env),
            tmp.0.join("home/.fab/_global/registry-authored.json"),
        );
        // An empty FAB_HOME is no pin: the same path.
        let env = env_of(&[("HOME", &tmp.0.join("home").to_string_lossy()), ("FAB_HOME", "")]);
        assert_eq!(
            authored_path_in(&global, &env),
            tmp.0.join("home/.fab/_global/registry-authored.json"),
        );
    }

    /// FAB_HOME set: the file the front writes — FAB_HOME/_global — not the `.fab` beside the fleet home
    /// (red before FAB_HOME was consulted: the old rule built `<home>/.fab/_global` whatever FAB_HOME said).
    #[test]
    fn authored_path_follows_fab_home_to_the_file_the_front_writes() {
        let tmp = Scratch::new("fab-home-set");
        let global = tmp.global();
        let env = env_of(&[("FAB_HOME", &tmp.0.join("fabhome").to_string_lossy())]);
        assert_eq!(
            authored_path_in(&global, &env),
            tmp.0.join("fabhome/_global/registry-authored.json"),
        );
    }

    /// A file beside the registry still wins, over FAB_HOME too.
    #[test]
    fn authored_path_beside_the_registry_wins() {
        let tmp = Scratch::new("beside-wins");
        let global = tmp.global();
        std::fs::write(global.join("registry-authored.json"), "{}").unwrap();
        let env = env_of(&[("FAB_HOME", &tmp.0.join("fabhome").to_string_lossy())]);
        assert_eq!(authored_path_in(&global, &env), global.join("registry-authored.json"));
    }

    /// No hub (the global is not named `_global`): the beside path as today, whatever FAB_HOME says.
    #[test]
    fn authored_path_off_a_hub_keeps_the_beside_path() {
        let tmp = Scratch::new("no-hub");
        let global = tmp.0.join("home/.fleet/settings");
        std::fs::create_dir_all(&global).unwrap();
        let env = env_of(&[("FAB_HOME", &tmp.0.join("fabhome").to_string_lossy())]);
        assert_eq!(authored_path_in(&global, &env), global.join("registry-authored.json"));
    }
}
