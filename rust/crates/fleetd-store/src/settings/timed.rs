
pub use fleetd_infra::settings_until::parse_until;
use fleetd_infra::settings_until::{
    format_until_iso, parse_until_str, RECORDS as INFRA_RECORDS,
};

use super::val::{self, Value};

pub const RECORDS: &str = INFRA_RECORDS;

/// One parsed timed-write record for a key.
#[derive(Clone, Debug)]
pub struct TimedView {
    pub value: Option<Value>,
    pub until: Option<String>,
    pub expired: bool,
    pub malformed: bool,
    /// The deadline a lapsed timed write ended at (`expired`), so a reader names it ([`ended_words`]).
    pub ended: Option<String>,
}

pub fn format_iso(epoch: f64) -> Option<String> {
    format_until_iso(epoch)
}

fn parse_until_pyjson(v: &Value) -> Option<f64> {
    match v {
        Value::Float(f) if *f > 0.0 && f.is_finite() => Some(*f),
        Value::Int(s) => s.parse::<f64>().ok().filter(|u| *u > 0.0 && u.is_finite()),
        Value::Str(s) => parse_until_str(s),
        _ => None,
    }
}

use fleetd_infra::pyjson::truthy as py_truthy;

pub(super) fn restore_prior_pyjson(rec: &Value) -> Option<Value> {
    if let Some(pp) = rec.get("prior_present") {
        return py_truthy(pp).then(|| rec.get("prior").cloned().unwrap_or(Value::Null));
    }
    rec.get("was")
        .filter(|w| !matches!(w, Value::Null))
        .cloned()
}

// Err is a malformed deadline; Ok(None) is a valid deadline for a different value.
fn matching_deadline(rec: &Value, raw: &Value) -> Result<Option<f64>, ()> {
    let exp = rec.get("until").and_then(parse_until_pyjson).ok_or(())?;
    Ok(rec.get("value").is_some_and(|v| val::py_eq(v, raw)).then_some(exp))
}

/// A legacy inline timed wrapper `{"value": V, "until"|"until_epoch": T}`: what it reads at `now`, or `None` when
/// `raw` is not one.
fn inline_fields(raw: &Value) -> Option<(&Value, f64)> {
    let Value::Object(map) = raw else { return None };
    let value = &map.iter().find(|(k, _)| k == "value")?.1;
    let end = ["until_epoch", "until"]
        .into_iter()
        .find_map(|k| map.iter().find(|(n, _)| n == k).and_then(|(_, v)| parse_until_pyjson(v)))?;
    Some((value, end))
}

/// `raw` through its inline wrapper when it carries one, else `raw` itself.
fn inline_view(raw: &Value, now: f64) -> TimedView {
    let plain = || TimedView { value: Some(raw.clone()), until: None, expired: false, malformed: false, ended: None };
    let Some((value, end)) = inline_fields(raw) else { return plain() };
    if now >= end {
        return TimedView {
            value: None,
            until: None,
            expired: true,
            malformed: false,
            ended: format_iso(end),
        };
    }
    TimedView {
        value: Some(value.clone()),
        until: format_iso(end),
        expired: false,
        malformed: false,
        ended: None,
    }
}

/// Evaluate `key` in `doc` through `_settings_until` at `now` (unix seconds).
pub fn view(doc: &Value, key: &str, now: f64) -> TimedView {
    let raw = match doc.get(key) {
        Some(v) => v,
        None => {
            return TimedView {
                value: None,
                until: None,
                expired: false,
                malformed: false,
                ended: None,
            }
        }
    };
    let rec = doc.get(RECORDS).and_then(|r| r.get(key));
    let Some(rec) = rec else {
        // With no `_settings_until` record, a legacy inline `{"value": V, "until"|"until_epoch": T}` wrapper is
        // still a timed write: it reads as its value while live, and retires with its deadline.
        return inline_view(raw, now);
    };
    let deadline = matching_deadline(rec, raw);
    let Ok(Some(exp)) = deadline else {
        return TimedView {
            value: Some(raw.clone()),
            until: None,
            expired: false,
            malformed: deadline.is_err(),
            ended: None,
        };
    };
    let until_iso = match rec.get("until") {
        Some(Value::Str(s)) => Some(s.clone()),
        _ => format_iso(exp),
    };
    if now >= exp {
        return TimedView {
            value: restore_prior_pyjson(rec),
            until: None,
            expired: true,
            malformed: false,
            ended: until_iso,
        };
    }
    TimedView {
        value: Some(raw.clone()),
        until: until_iso,
        expired: false,
        malformed: false,
        ended: None,
    }
}

pub fn live_restore(doc: &Value, key: &str, now: f64) -> Option<(Option<Value>, Value)> {
    let raw = doc.get(key)?;
    let rec = doc.get(RECORDS)?.get(key)?;
    let exp = matching_deadline(rec, raw).ok().flatten()?;
    (now < exp).then(|| (restore_prior_pyjson(rec), rec.get("until").cloned().unwrap_or(Value::Null)))
}

/// Write `value` as `key`'s override and `after` as what stands past the end its record holds; the end itself, and every
/// other field of the record, stay. For a key whose timed write is live.
pub fn edit_live(doc: &mut [(String, Value)], key: &str, value: &Value, after: Option<&Value>) {
    for (k, held) in doc.iter_mut() {
        if k == key {
            *held = value.clone();
        }
        let (true, Value::Object(records)) = (k == RECORDS, held) else { continue };
        let Some((_, Value::Object(record))) = records.iter_mut().find(|(k, _)| k == key) else { continue };
        for (field, v) in record.iter_mut() {
            match field.as_str() {
                "value" => *v = value.clone(),
                "prior" | "was" => *v = after.cloned().unwrap_or(Value::Null),
                "prior_present" => *v = Value::Bool(after.is_some()),
                _ => {}
            }
        }
    }
}

/// Where the note of an ended timed write begins in a source; what stands before it names the layer.
pub(super) const ENDED: &str = "; its timed words ended ";

/// The note itself.
pub(super) fn ended_words(until: &str) -> String {
    format!("{ENDED}{until}, these stand")
}

/// [`ended_words`] for a lapsed timed write of `key` in `doc`. None while no lapsed record matches.
pub fn ended_note(doc: &Value, key: &str, now: f64) -> Option<String> {
    view(doc, key, now).ended.map(|u| ended_words(&u))
}

/// The standing baseline `prior` that [`record`] keeps for `key` from `doc` alone
/// (when no `readback` credit lineage overrides it): if `key`'s raw override matches its
/// existing `_settings_until` record's `value`, unwrap to that record's prior; otherwise
/// keep the raw override.
pub fn standing_prior(previous_raw: Option<&Value>, previous_record: Option<&Value>) -> Option<Value> {
    previous_raw.and_then(|raw| match previous_record {
        Some(rec) if rec.get("value").is_some_and(|v| val::py_eq(v, raw)) => restore_prior_pyjson(rec),
        _ => Some(raw.clone()),
    })
}

pub fn record(
    doc: &mut Vec<(String, Value)>,
    key: &str,
    value: &Value,
    previous_raw: Option<&Value>,
    until_iso: Option<&str>,
) {
    record_with_prior(doc, key, value, previous_raw, until_iso, None);
}

/// Like [`record`], stamping a `"source"` marker on the `_settings_until[key]` entry when `until_iso`
/// is `Some` so a group verb such as `fleet seat lead-handoff --end` can distinguish its own doses
/// from independent `fleet settings set --until` doses.
pub fn record_sourced(
    doc: &mut Vec<(String, Value)>,
    key: &str,
    value: &Value,
    previous_raw: Option<&Value>,
    until_iso: Option<&str>,
    source: Option<&str>,
) {
    record_inner(doc, key, value, previous_raw, until_iso, None, source);
}

/// Like [`record`], with an optional resolved `credited_prior` (`Some(prior)`) overriding the raw
/// carry-forward baseline when `--until` is written for a readback-tracked dial.
pub fn record_with_prior(
    doc: &mut Vec<(String, Value)>,
    key: &str,
    value: &Value,
    previous_raw: Option<&Value>,
    until_iso: Option<&str>,
    credited_prior: Option<Option<Value>>,
) {
    record_inner(doc, key, value, previous_raw, until_iso, credited_prior, None);
}

fn record_inner(
    doc: &mut Vec<(String, Value)>,
    key: &str,
    value: &Value,
    previous_raw: Option<&Value>,
    until_iso: Option<&str>,
    credited_prior: Option<Option<Value>>,
    source: Option<&str>,
) {
    let mut table: Vec<(String, Value)> = match val::map_remove(doc, RECORDS) {
        Some(Value::Object(pairs)) => pairs,
        _ => Vec::new(),
    };
    let previous_record = val::map_remove(&mut table, key);
    if let Some(iso) = until_iso {
        let prior = match credited_prior {
            Some(resolved) => resolved,
            None => standing_prior(previous_raw, previous_record.as_ref()),
        };
        let prior_present = prior.is_some();
        let until_val = parse_until_str(iso)
            .map(Value::Float)
            .unwrap_or_else(|| Value::Str(iso.to_string()));
        let mut fields = vec![
            ("value", value.clone()),
            ("until", until_val),
            ("prior", prior.unwrap_or(Value::Null)),
            ("prior_present", Value::Bool(prior_present)),
        ];
        if let Some(src) = source {
            fields.push(("source", Value::Str(src.to_owned())));
        }
        let entry = val::map(fields);
        table.push((key.to_string(), entry));
    }
    if !table.is_empty() {
        doc.push((RECORDS.to_string(), Value::Object(table)));
    }
}

/// A legacy inline timed wrapper `{"value": V, "until"|"until_epoch": T}`.
fn inline_wrapper(raw: &serde_json::Value) -> Option<&serde_json::Map<String, serde_json::Value>> {
    raw.as_object()
        .filter(|o| o.contains_key("value") && (o.contains_key("until") || o.contains_key("until_epoch")))
}

/// An inline wrapper's deadline: `until_epoch` first, then `until`, each through the shared `_settings_until` parser.
fn inline_until(obj: &serde_json::Map<String, serde_json::Value>) -> Option<f64> {
    ["until_epoch", "until"]
        .into_iter()
        .find_map(|k| obj.get(k).and_then(fleetd_infra::settings_until::parse_until_value))
}

/// The earliest instant strictly after `after` at which a read of this `settings.json` document can change with
/// no write to it: a `_settings_until` record's deadline, or a legacy inline wrapper's. A warm reader refills at
/// this instant, so it never serves a timed value the cold read has already expired.
pub fn next_change(doc: &serde_json::Map<String, serde_json::Value>, after: f64) -> Option<f64> {
    let inline = doc
        .values()
        .filter_map(|raw| inline_wrapper(raw).and_then(inline_until))
        .filter(|u| *u > after);
    fleetd_infra::settings_until::next_deadline(doc, after)
        .into_iter()
        .chain(inline)
        .reduce(f64::min)
}
