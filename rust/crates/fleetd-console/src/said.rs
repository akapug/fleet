
use fleetd_chat::render::truthy;
use fleetd_chat::store::ChatStore;
use fleetd_infra::pyjson::PyJson;
use serde_json::{json, Value};
use std::path::Path;

use crate::projects::Standing;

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

/// The two layers of the fleet's global folder, merged, for the names: a projects' authored layer that does not read counts as empty.
fn layers(global: &Path) -> Result<(PyJson, PyJson), String> {
    use fleetd_store::registry_read::{merge, read_layer};
    let auth = read_layer(&fleetd_seats::team::authored_path(global)).unwrap_or(PyJson::Object(Vec::new()));
    let projection = read_layer(&global.join("registry.json")).map_err(|e| e.to_string())?;
    Ok((merge(&projection, &auth)?, auth))
}

/// Every project as the voice knows it; none where the registry does not read.
pub(crate) fn population(store: &ChatStore) -> Vec<Led> {
    let global = store.fleet_global();
    let read = layers(global).and_then(|(reg, auth)| led(&reg, &auth, &store.global_dir, global));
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
