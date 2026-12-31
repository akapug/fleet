
use fleetd_chat::render::truthy;
use fleetd_chat::store::ChatStore;
use fleetd_infra::pyjson::PyJson;
use serde_json::{json, Value};
use std::path::Path;

use crate::projects::Standing;
use crate::voice::projects::spoken_project_name;

pub const SAID_MAX_WORDS: usize = 25;

/// A project of the merged registry, as [`Standing`] reads it (lead Err: its team does not read).
pub struct Led {
    pub name: String,
    pub path: String,
    pub lead: Result<Option<String>, String>,
    pub retired: bool,
    pub shelved: bool,
}

/// Every project of the merged registry `reg`, its lead from the authored layer `auth`, its seats under `state_root`.
pub fn led(reg: &PyJson, auth: &PyJson, state_root: &Path, global: &Path) -> Result<Vec<Led>, String> {
    fleetd_seats::team::home_policy(global)?;
    let doc = fleetd_store::settings::val::to_serde(auth);
    let doc = doc.as_object().ok_or("the authored layer is malformed")?;
    let Some(PyJson::Object(records)) = reg.get("projects") else { return Err("registry project population is malformed".into()) };
    let stand = Standing::of(Some(doc.clone()), state_root, global);
    let rows = records.iter().map(|(key, rec)| {
        let path = rec.get("path").and_then(PyJson::as_str).unwrap_or("");
        let retired = truthy(rec.get("retired").map(fleetd_store::settings::val::to_serde).as_ref());
        Led { name: key.clone(), path: path.to_owned(), lead: stand.lead(key, path), retired, shelved: stand.shelved(key, path) }
    });
    Ok(rows.collect())
}

/// The two layers of the fleet's global folder, merged; a projects' authored layer that does not read counts as
/// empty only where `names_only` asks for the registry's names.
fn layers(global: &Path, names_only: bool) -> Result<(PyJson, PyJson), String> {
    use fleetd_store::registry_read::{merge, read_layer};
    let auth = match read_layer(&fleetd_seats::team::authored_path(global)) {
        Err(_) if names_only => PyJson::Object(Vec::new()),
        read => read.map_err(|e| e.to_string())?,
    };
    let projection = read_layer(&global.join("registry.json")).map_err(|e| e.to_string())?;
    Ok((merge(&projection, &auth)?, auth))
}

/// Every project as the voice's look-ups know it; none where the registry does not read.
pub(crate) fn population(store: &ChatStore) -> Vec<Led> {
    let global = store.fleet_global();
    let read = layers(global, true).and_then(|(reg, auth)| led(&reg, &auth, &store.global_dir, global));
    read.map_err(|why| eprintln!("fleetd-console: the projects do not read: {why}")).unwrap_or_default()
}

/// The list, and what stands beside it.
pub struct Said {
    /// Every led project, those with something in the way first, then today's sentences, the old ones, those without; then by name: `project`, `lead`, `text`, `by`, `ts`,
    /// `stuck`, and `old` (too old to be read as news; null when nothing was ever said).
    pub rows: Vec<Value>,
    /// Those nobody leads; one on the shelf ([`fleetd_seats::team::shelved`]) is no news here.
    pub leadless: Vec<String>,
    pub notes: Vec<String>,
}

pub fn list(reg: &PyJson, auth: &PyJson, state_root: &Path, global: &Path, fresh_h: f64) -> Result<Said, String> {
    let mut said = Said { rows: Vec::new(), leadless: Vec::new(), notes: Vec::new() };
    let now = fleetd_infra::time::now_epoch();
    for Led { name, path, lead, shelved, .. } in led(reg, auth, state_root, global)?.into_iter().filter(|p| !p.retired) {
        let lead = match lead {
            Ok(Some(lead)) => lead,
            Ok(None) => {
                said.leadless.extend((!shelved).then_some(name));
                continue;
            }
            Err(why) => {
                said.notes.push(format!("the team of {name} does not read ({why})"));
                continue;
            }
        };
        let kept = fleetd_store::registry_read::authored_entry(auth, &name, Some(&path))?;
        let kept = kept.and_then(|e| e.get("said")).map(fleetd_store::settings::val::to_serde).unwrap_or_default();
        let old = kept["ts"].as_f64().map(|ts| now - ts > fresh_h * 3600.0);
        said.rows.push(json!({"project": name, "lead": lead, "text": kept["text"], "by": kept["by"], "ts": kept["ts"], "stuck": kept["stuck"] == true, "old": old}));
    }
    let rank = |r: &Value| r["old"].as_bool().map_or(2, u8::from);
    said.rows.sort_by_key(|r| (r["stuck"] != true, rank(r), r["project"].as_str().unwrap_or("").to_owned()));
    said.leadless.sort();
    Ok(said)
}

/// Hours a project lead's status line stays fresh before reading old.
const PROJECTS_SAID_FRESH_H: f64 = 24.0;

/// The list as the voice reads it, from the layers of the fleet's own global folder; None: they do not read.
pub(crate) fn read(store: &ChatStore) -> Option<Said> {
    let global = store.fleet_global();
    let read = layers(global, false).and_then(|(reg, auth)| list(&reg, &auth, &store.global_dir, global, PROJECTS_SAID_FRESH_H));
    read.map_err(|why| eprintln!("fleetd-console: what the leads say of their projects does not read: {why}")).ok()
}

/// What the lead of `project` ended a quiet turn with, as its away headline says it changed: (the lead's seat, the words, the
/// second they were said).
pub fn lead_headline(project: &str, global: &Path, state_root: &Path) -> Option<(String, String, i64)> {
    let policy = fleetd_seats::team::home_policy(global).ok()?;
    let lead = fleetd_seats::team::lead(global, project, &policy).ok()??;
    let limits = crate::ReadLimits::from_settings(&crate::settings::ConsoleSettings::default());
    let read = crate::sensors::statuses(&[(&lead, "its program", "")], state_root, global, &limits);
    let said = read.first()?;
    Some((lead, said["status"].as_str()?.to_owned(), said["at"].as_f64()? as i64))
}

/// The briefing's lines on the projects: the same sentences he would hear.
pub(crate) fn headlines(store: &ChatStore) -> Vec<String> {
    read(store).map(|said| said.rows.iter().map(spoken).collect()).unwrap_or_default()
}

/// The sentences as the voice reads them: one for each lead that said something, and one for all that did not.
pub(crate) fn told(rows: &[Value]) -> Vec<String> {
    let (said, silent): (Vec<&Value>, Vec<&Value>) = rows.iter().partition(|r| !r["old"].is_null());
    let names: Vec<String> = silent.iter().map(|r| spoken_project_name(r["project"].as_str().unwrap_or(""))).collect();
    let closing = match names.as_slice() {
        [] => None,
        [one] => Some(format!("{one}: no word from its lead yet.")),
        [first @ .., last] if first.len() < 3 => Some(format!("No word yet from the leads of {} and {last}.", first.join(", "))),
        many => Some(format!("No word yet from the leads of {} {}projects.", in_words(many.len() as u64), if said.is_empty() { "" } else { "other " })),
    };
    said.into_iter().map(spoken).chain(closing).collect()
}

pub(crate) fn in_words(n: u64) -> String {
    const WORDS: [&str; 12] = ["one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve"];
    WORDS.get(n.saturating_sub(1) as usize).map_or_else(|| n.to_string(), |w| (*w).to_owned())
}

/// One project's sentence as he hears it: what its lead wrote, or how long ago the last word was.
pub(crate) fn spoken(row: &Value) -> String {
    let name = spoken_project_name(row["project"].as_str().unwrap_or(""));
    // A sentence whose record holds no time is no word at all: nothing says it is today's.
    let Some(text) = row["text"].as_str().filter(|_| !row["old"].is_null()) else { return format!("{name}: no word from its lead yet.") };
    let secs = (fleetd_infra::time::now_epoch() - row["ts"].as_f64().unwrap_or(0.0)).max(0.0) as u64;
    let (n, unit) = if secs >= 86_400 { (secs / 86_400, "day") } else { ((secs / 3600).max(1), "hour") };
    let ago = format!("{} {unit}{} ago", in_words(n), if n == 1 { "" } else { "s" });
    if row["old"] == true {
        return format!("{name}: last word from its lead {ago}.");
    }
    // The words stand as they were written; an hour later he hears how old they are too.
    let when = if secs < 3600 { String::new() } else { format!(", {ago}") };
    let stop = if text.ends_with(['.', '!', '?']) { "" } else { "." };
    format!("{name}{when}: {text}{stop}")
}
