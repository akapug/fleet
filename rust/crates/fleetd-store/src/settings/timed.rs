//! Gen3 `fleetd/settings_until.py` (`_settings_until` timed overrides):
//! duration/ISO parsing, live/expired view per key, and record storage.

use fleetd_infra::settings_until::{
    format_until_iso, parse_until_str, RECORDS as INFRA_RECORDS,
};
use fleetd_infra::time::UtcTimestamp;

use super::val::{self, Value};

pub const RECORDS: &str = INFRA_RECORDS;

/// One parsed timed-write record for a key.
#[derive(Clone, Debug)]
pub struct TimedView {
    pub value: Option<Value>,
    pub until: Option<String>,
    pub expired: bool,
    pub malformed: bool,
    /// The deadline a lapsed timed write ended at (`expired`), so a reader names it as gen3's `view` suffix does:
    /// " (until <instant> expired)" (fleetd/settings_until.py).
    pub ended: Option<String>,
}

/// Parse `--until` (`30m`, `2h`, `1d`, `90s`, or RFC3339/ISO UTC timestamp) into `(unix_secs, canonical_iso)`.
pub fn parse_until(raw: &str, now: f64) -> Result<(f64, String), String> {
    let text = raw.trim();
    if text.is_empty() {
        return Err("until must be non-empty".to_string());
    }
    if let Some(secs) = parse_duration(text) {
        if secs <= 0.0 {
            return Err(format!("until {text:?} must be in the future"));
        }
        let target = (now + secs).floor();
        let iso = format_iso(target).ok_or_else(|| format!("until {text:?} is out of range"))?;
        return Ok((target, iso));
    }
    if let Some(ts) = UtcTimestamp::parse_rfc3339(text).or_else(|| UtcTimestamp::parse_iso_utc(text)) {
        let target = ts.as_unix_f64();
        if target <= now {
            return Err(format!("until {text:?} is not in the future"));
        }
        let iso = format_iso(target).ok_or_else(|| format!("until {text:?} is out of range"))?;
        return Ok((target, iso));
    }
    Err(format!(
        "until {text:?} is not a duration (30m, 2h, 1d) or ISO UTC instant"
    ))
}

fn parse_duration(text: &str) -> Option<f64> {
    let (num_s, mult) = if let Some(s) = text.strip_suffix('s') {
        (s, 1.0)
    } else if let Some(s) = text.strip_suffix('m') {
        (s, 60.0)
    } else if let Some(s) = text.strip_suffix('h') {
        (s, 3600.0)
    } else {
        let s = text.strip_suffix('d')?;
        (s, 86400.0)
    };
    if num_s.is_empty() || !num_s.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let n: f64 = num_s.parse().ok()?;
    Some(n * mult)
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

fn restore_prior_pyjson(rec: &Value) -> Option<Value> {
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

/// Evaluate `key` in `doc` through `_settings_until` at `now` (unix seconds).
///
/// Accepts both Gen3 numeric-epoch `until` (`prior` + `prior_present`) and legacy Gen5 ISO-8601 `until` (`was`).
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
        return TimedView {
            value: Some(raw.clone()),
            until: None,
            expired: false,
            malformed: false,
            ended: None,
        };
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

/// Gen3 `settings_until.end`'s target: while `key`'s timed write in `doc` is live at `now`, the value its clock would
/// restore (`Some(None)`: the key leaves the file); `None` while no live dose of `key` stands.
/// The record's own `until` rides along, for the revert row's `ended_until` (gen3 settings_products.py `revert`).
pub fn live_restore(doc: &Value, key: &str, now: f64) -> Option<(Option<Value>, Value)> {
    let raw = doc.get(key)?;
    let rec = doc.get(RECORDS)?.get(key)?;
    let exp = matching_deadline(rec, raw).ok().flatten()?;
    (now < exp).then(|| (restore_prior_pyjson(rec), rec.get("until").cloned().unwrap_or(Value::Null)))
}

/// Gen3's source suffix for a lapsed timed write of `key` in `doc` (fleetd/settings_until.py `view`):
/// " (until <instant> expired)", appended to whatever answers once the clock ended it, so a read names the end
/// rather than showing the restored value as if nothing had happened. None while no lapsed record matches.
pub fn expired_note(doc: &Value, key: &str, now: f64) -> Option<String> {
    view(doc, key, now).ended.map(|u| format!(" (until {u} expired)"))
}

/// Record or clear `_settings_until[key]` in `doc` (an `Object`) using the canonical Gen3 schema:
/// `{"value": V, "until": <unix_secs_f64>, "prior": P|null, "prior_present": bool}`.
/// `previous_raw` is the override before replacement. If it is itself timed (its record's value is the raw value),
/// carry forward its standing baseline whether the earlier deadline has passed or reads malformed: gen3
/// `settings_until.standing` judges the record by its value alone.
pub fn record(
    doc: &mut Vec<(String, Value)>,
    key: &str,
    value: &Value,
    previous_raw: Option<&Value>,
    until_iso: Option<&str>,
) {
    let mut table: Vec<(String, Value)> = match val::map_remove(doc, RECORDS) {
        Some(Value::Object(pairs)) => pairs,
        _ => Vec::new(),
    };
    let previous_record = val::map_remove(&mut table, key);
    if let Some(iso) = until_iso {
        let prior = previous_raw.and_then(|raw| match &previous_record {
            Some(rec) if rec.get("value").is_some_and(|v| val::py_eq(v, raw)) => restore_prior_pyjson(rec),
            _ => Some(raw.clone()),
        });
        let prior_present = prior.is_some();
        let until_val = parse_until_str(iso)
            .map(Value::Float)
            .unwrap_or_else(|| Value::Str(iso.to_string()));
        let entry = val::map(vec![
            ("value", value.clone()),
            ("until", until_val),
            ("prior", prior.unwrap_or(Value::Null)),
            ("prior_present", Value::Bool(prior_present)),
        ]);
        table.push((key.to_string(), entry));
    }
    if !table.is_empty() {
        doc.push((RECORDS.to_string(), Value::Object(table)));
    }
}
