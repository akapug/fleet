//! A project's own config document: the one place it is read and written.
//!
//! The document is nested sections (ci and fab; accepts.rs names those nothing reads), one project_configs row a
//! revision (sqlite_store), held in the project's `extra`. A setting in it can be written with an end, in the timed
//! form every settings file has (`fleetd_infra::settings_until`): the record `_settings_until` stands in the object
//! that holds the key, beside it. Every reader takes [`in_force`]: the end is judged when a job is issued, with no
//! timer and no session, and the row carries it over a restart.

use crate::kind_identity::PROJECT_CONFIG_KEY;
use crate::store::Project;
use crate::FabError;
use fleetd_infra::settings_until::{
    lapsed_keys, parse_until_value, record_map, same_value, standing_prior, until_view, view_key_with_until, RECORDS,
};
use serde_json::{Map, Value};

const SECTIONS: &[&str] = &["ci", "fab"];

pub(crate) fn now_s() -> f64 { crate::now_ms() as f64 / 1000.0 }

/// The document of `project` that is in force now; None when it has none.
pub(crate) fn in_force(project: Option<&Project>) -> Option<Value> {
    project?.extra.get(PROJECT_CONFIG_KEY).map(|doc| view(doc, now_s()))
}

/// `doc` as a reader has it at `now` (unix seconds): every timed write past its end reads as what stood before it, and the
/// records are left out. A nested object that held nothing but an ended write goes with it (an empty ci.suites entry is a
/// suite of its own).
pub fn view(doc: &Value, now: f64) -> Value {
    fn at(value: &Value, now: f64) -> (Value, bool) {
        let Value::Object(map) = value else { return (value.clone(), false) };
        let mut ended = !lapsed_keys(map, now).is_empty();
        let mut held = Map::new();
        for (key, value) in until_view(map, now) {
            if key == RECORDS { continue; }
            let (value, gone) = at(&value, now);
            if gone { ended = true; } else { held.insert(key, value); }
        }
        let gone = ended && held.is_empty();
        (Value::Object(held), gone)
    }
    at(doc, now).0
}

/// The ends still ahead at `now`: {"SECTION.KEY": ISO instant}.
pub(crate) fn ends(doc: &Value, now: f64) -> Map<String, Value> {
    fn walk(value: &Value, at: &str, now: f64, out: &mut Map<String, Value>) {
        let Value::Object(map) = value else { return };
        for (key, value) in map.iter().filter(|(k, _)| *k != RECORDS) {
            let path = if at.is_empty() { key.clone() } else { format!("{at}.{key}") };
            if let Some(until) = view_key_with_until(map, key, now).1 { out.insert(path.clone(), Value::String(until)); }
            walk(value, &path, now, out);
        }
    }
    let mut out = Map::new();
    walk(doc, "", now, &mut out);
    out
}

/// `doc` with the one setting `path` ("SECTION.KEY") written: `null` with no end clears it. With an end it is recorded over
/// the value that stands without a clock, so a trial set over a trial still ends on the project's own value.
pub(crate) fn with_setting(doc: &Value, path: &str, value: &Value, until: Option<f64>) -> Result<Value, FabError> {
    let words: Vec<&str> = path.split('.').collect();
    let (Some((key, parents)), true) = (words.split_last(), words.len() > 1 && words.iter().all(|w| !w.is_empty() && *w != RECORDS)) else {
        return Err(FabError::bad_request(format!("path {path:?} must name one setting as SECTION.KEY (sections: {})", SECTIONS.join(", "))));
    };
    let clears = value.is_null() && until.is_none();
    let mut out = doc.clone();
    let mut at = &mut out;
    for word in parents {
        let map = at.as_object_mut().ok_or_else(|| FabError::bad_request(format!("{path}: what holds {word} is no object")))?;
        if clears && !map.contains_key(*word) { return Ok(doc.clone()); }
        at = map.entry((*word).to_owned()).or_insert_with(|| Value::Object(Map::new()));
    }
    let map = at.as_object_mut().ok_or_else(|| FabError::bad_request(format!("{path}: what holds {key} is no object")))?;
    let prior = standing_prior(map, key);
    record_map(map, key, value, prior.as_ref(), until);
    if clears { map.remove(*key); } else { map.insert((*key).to_owned(), value.clone()); }
    Ok(out)
}

/// Refuses a document its readers could not use, as it stands with every timed write live and as it reads once all of them
/// have ended, and a record that would never end its write (no instant, or a value that is not the one held).
pub(crate) fn check(doc: &Value) -> Result<(), FabError> {
    if let Some(bad) = doc.as_object().and_then(|o| o.keys().find(|k| !SECTIONS.contains(&k.as_str()) && !crate::accepts::CONFIG_UNREAD.iter().any(|(s, _)| s == k))) {
        let way = if fleetd_infra::settings_read::fab_row(bad).is_some() {
            format!("; it is a setting of this machine: fab settings set {bad} VALUE")
        } else {
            String::new()
        };
        return Err(FabError::bad_request(format!("{bad} is no project config section (one of {}){way}", SECTIONS.join(", "))));
    }
    check_records(doc, "")?;
    for doc in [view(doc, 0.0), view(doc, f64::INFINITY)] {
        crate::node_runner::failure_debug(&doc)?;
        crate::reds_first::rules(Some(&doc))?;
        crate::node_runner::docker_requires_ask(Some(&doc))?;
        if let Some(ci) = doc.get("ci") {
            if !ci.is_object() { return Err(FabError::bad_request("ci must be an object")); }
            if let Some(v) = ci.get("target_slot_max_gb") { crate::compiler_use::parse_target_slot_max_gb(v).map_err(FabError::bad_request)?; }
            // Any other word reads as off (compiler_use::project_compile_cache), so its writer would believe in a cache.
            if ci.get("compile_cache").is_some_and(|v| !v.is_null() && !matches!(v.as_str(), Some("sccache" | "sccache_all" | "off"))) {
                return Err(FabError::bad_request("ci.compile_cache must be sccache, sccache_all or off"));
            }
        }
        p0_seats(Some(&doc))?;
        crate::cache_ram::named(Some(&doc))?;
        rustc_ram_temps(Some(&doc))?;
        target_ram(Some(&doc))?;
        SharedBase::of(Some(&doc))?;
        SharedBase::under(Some(&doc), "shared_packages")?;
        crate::no_sync::quiet_sync(Some(&doc))?;
    }
    Ok(())
}

/// Whether this project's Rust jobs may lease a warm Cargo target slot in RAM (`<hot>/target-ram`, `ci.target_ram`;
/// none: false, and true on a machine whose plan made that folder, crate::fit). Off by default; a node without `<hot>/target-ram` or short of RAM/space silently uses `<hot>/target`.
pub(crate) fn target_ram(doc: Option<&Value>) -> Result<Option<bool>, FabError> {
    match doc.and_then(|d| d.get("ci")).and_then(|ci| ci.get("target_ram")) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_bool().map(Some).ok_or_else(|| FabError::bad_request("ci.target_ram must be true or false")),
    }
}

/// `ci.shared_base`: a project's Rust jobs on a node read one shared warm folder and write in a layer of their own.
/// `{"nodes": true | [names], "origin": URL, "fill": "SHELL LINE"}`; none or false: off. The origin is where the project's main is read
/// (`fab mirror ensure --repo`): what fills the folder is never taken from a job's word. A node that cannot do it gives warm
/// slots as before. What the folder holds is what the jobs of the last day built, read from their cargo words; a project whose jobs
/// build through a script of its own names in `fill` the line that builds the same, run in main's tree in the words' place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SharedBase { nodes: Option<Vec<String>>, pub origin: String, pub fill: Option<String> }

impl SharedBase {
    pub(crate) fn on(&self, host: &str) -> bool { self.nodes.as_ref().is_none_or(|n| n.iter().any(|n| n == host)) }

    pub(crate) fn of(doc: Option<&Value>) -> Result<Option<Self>, FabError> { Self::under(doc, "shared_base") }

    /// The setting `ci.<key>` in this form: `shared_base` (Cargo), `shared_packages` (JavaScript, crate::pkg_base; its jobs with
    /// docker read them too, so only for a project none of whose containers mounts the checkout: it would find no packages there).
    pub(crate) fn under(doc: Option<&Value>, key: &str) -> Result<Option<Self>, FabError> {
        let bad = || FabError::bad_request(format!(r#"ci.{key} must be false or {{"nodes": true or a list of node names, "origin": the git address main is read from}}{}"#, if key == "shared_base" { r#", and "fill": a shell line, where a script of the project builds"# } else { ". Only where no container of a job mounts the checkout: it finds node_modules empty" }));
        let map = match doc.and_then(|d| d.get("ci")).and_then(|ci| ci.get(key)) {
            None | Some(Value::Null | Value::Bool(false)) => return Ok(None),
            Some(Value::Object(map)) if map.keys().all(|k| k == "nodes" || k == "origin" || k == "fill" && key == "shared_base") => map,
            Some(_) => return Err(bad()),
        };
        let nodes = match map.get("nodes") {
            Some(Value::Bool(true)) => None,
            Some(Value::Array(names)) => Some(names.iter().map(|n| n.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>().ok_or_else(bad)?),
            _ => return Err(bad()),
        };
        let origin = map.get("origin").and_then(Value::as_str).filter(|o| !o.is_empty() && !o.starts_with('-') && !o.contains(|c: char| c.is_whitespace() || c.is_control())).ok_or_else(bad)?;
        let fill = map.get("fill").map(|f| f.as_str().filter(|f| !f.trim().is_empty() && !f.contains(char::is_control)).map(str::to_owned).ok_or_else(bad)).transpose()?;
        Ok(Some(Self { nodes, origin: origin.to_owned(), fill }))
    }
}

/// Whether this project's Rust jobs may keep their compile temps in RAM (`ci.rustc_ram_temps`; none: true). That puts a
/// rustc wrapper in the job's cargo config, which a build that compares its toolchain with a bare one must be able to refuse.
pub(crate) fn rustc_ram_temps(doc: Option<&Value>) -> Result<bool, FabError> {
    match doc.and_then(|d| d.get("ci")).and_then(|ci| ci.get("rustc_ram_temps")) {
        None | Some(Value::Null) => Ok(true),
        Some(v) => v.as_bool().ok_or_else(|| FabError::bad_request("ci.rustc_ram_temps must be true or false (false: no rustc wrapper from fab)")),
    }
}

/// The seats whose p0 counts in this project (`fab.p0_seats`, a list of seat names); none: everybody's does.
///
/// It keeps p0 for the few who need it now, and is no security border: a job names its own seat (`serves.seat`).
pub(crate) fn p0_seats(doc: Option<&Value>) -> Result<Vec<&str>, FabError> {
    let Some(list) = doc.and_then(|d| d.get("fab")).and_then(|fab| fab.get("p0_seats")) else { return Ok(Vec::new()) };
    let named = |v: &Value| v.as_str().is_some_and(|s| !s.trim().is_empty() && s.trim() == s && !s.chars().any(char::is_control));
    list.as_array().filter(|a| a.iter().all(named)).map(|a| a.iter().filter_map(Value::as_str).collect())
        .ok_or_else(|| FabError::bad_request("fab.p0_seats must be a list of seat names ([]: everybody's p0 counts)"))
}

fn check_records(value: &Value, at: &str) -> Result<(), FabError> {
    let Value::Object(map) = value else { return Ok(()) };
    if let Some(records) = map.get(RECORDS) {
        let records = records.as_object().ok_or_else(|| FabError::bad_request(format!("{at}{RECORDS} must be an object of records")))?;
        for (key, rec) in records {
            let ends = rec.get("until").and_then(parse_until_value).is_some() && rec.get("prior_present").is_some_and(Value::is_boolean)
                && rec.get("value").zip(map.get(key)).is_some_and(|(v, held)| same_value(v, held));
            if !ends {
                return Err(FabError::bad_request(format!(
                    "{at}{key}: its {RECORDS} record names no end, or not the value held, so its write would never end: write the setting with its own until, or drop the record")));
            }
        }
    }
    map.iter().filter(|(k, _)| *k != RECORDS).try_for_each(|(k, v)| check_records(v, &format!("{at}{k}.")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_timed_setting_reads_until_its_end_and_leaves_nothing_behind() {
        let base = json!({"ci": {"compile_cache": "sccache"}});
        let doc = with_setting(&base, "ci.target_slot_max_gb", &json!(60), Some(100.0)).unwrap();
        let doc = with_setting(&doc, "fab.test.failure_debug", &json!(true), Some(200.0)).unwrap();
        check(&doc).unwrap();
        let live = json!({"ci": {"compile_cache": "sccache", "target_slot_max_gb": 60}, "fab": {"test": {"failure_debug": true}}});
        assert_eq!(view(&doc, 99.9), live);
        assert_eq!(view(&doc, 100.0), json!({"ci": {"compile_cache": "sccache"}, "fab": {"test": {"failure_debug": true}}}));
        assert_eq!(view(&doc, 200.0), base, "the sections the trial opened are gone with it");
        assert_eq!(ends(&doc, 99.9).keys().collect::<Vec<_>>(), ["ci.target_slot_max_gb", "fab.test.failure_debug"]);
        assert_eq!(ends(&doc, 150.0).keys().collect::<Vec<_>>(), ["fab.test.failure_debug"]);
        // A suite the trial alone made is no suite of the project's afterwards, and a section emptied by hand stays.
        let suite = with_setting(&json!({"fab": {}}), "ci.suites.trial.kind", &json!("BUILD"), Some(100.0)).unwrap();
        assert_eq!(view(&suite, 100.0), json!({"fab": {}}));
    }

    #[test]
    fn a_nested_edit_that_would_strand_an_outer_end_is_refused() {
        let doc = with_setting(&json!({}), "fab.test", &json!({"failure_debug": true}), Some(100.0)).unwrap();
        check(&doc).unwrap();
        let edited = with_setting(&doc, "fab.test.failure_debug_cap_s", &json!(30), None).unwrap();
        assert!(check(&edited).unwrap_err().message.contains("fab.test"), "the outer record no longer names what is held");
    }
}
