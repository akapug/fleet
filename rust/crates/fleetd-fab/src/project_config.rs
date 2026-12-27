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
        return Err(FabError::bad_request(format!("{bad} is no project config section (one of {})", SECTIONS.join(", "))));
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
    }
    Ok(())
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
