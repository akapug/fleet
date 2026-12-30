//! Shared `_settings_until` timed-override schema and evaluation.

use crate::time::{UtcTimestamp, Zone};
use serde_json::{Map, Value};

/// Sidecar key in `settings.json` holding timed overrides.
pub const RECORDS: &str = "_settings_until";

const MIN_UNIX_SECS_F64: f64 = -62_135_596_800.0;
const MAX_UNIX_SECS_F64: f64 = 253_402_300_799.0;

/// The owner zone a bare `--until`/`valid_until` day ends on, loaded as fleetd-seats' exemptions review loads it
/// (`clock.zoneinfo_dir`, `clock.zone`; a value `get` answers None, unset or blank reads the shipped default;
/// UTC when the named zone does not load). `get` is the caller's settings reader, None for unset.
pub fn owner_zone(get: &dyn Fn(&str) -> Option<String>) -> Zone {
    let text = |key: &str, shipped: &str| -> String {
        get(key)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| shipped.to_owned())
    };
    Zone::load(
        std::path::Path::new(&text("clock.zoneinfo_dir", "/usr/share/zoneinfo")),
        &text("clock.zone", "America/Los_Angeles"),
    )
    .unwrap_or_else(|_| Zone::utc())
}

pub fn until_day_end(text: &str, zone: &Zone) -> Option<f64> {
    let (y, m, d) = crate::time::parse_date(text.trim())?;
    zone.day_end(y, m, d).map(|t| t as f64)
}

/// Parse a `_settings_until` deadline string (RFC3339 or legacy ISO UTC) into positive finite unix seconds.
pub fn parse_until_str(raw: &str) -> Option<f64> {
    UtcTimestamp::parse_rfc3339(raw)
        .or_else(|| UtcTimestamp::parse_iso_utc(raw))
        .map(UtcTimestamp::as_unix_f64)
        .filter(|u| *u > 0.0 && u.is_finite())
}

/// Parse a `_settings_until` `until` JSON value: positive finite number (int/float) or RFC3339/ISO-8601 string.
pub fn parse_until_value(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64().filter(|u| *u > 0.0 && u.is_finite()),
        Value::String(s) => parse_until_str(s),
        _ => None,
    }
}

/// Parse `--until` (`30m`, `2h`, `1d`, `90s`, a bare `YYYY-MM-DD` day in `zone`, or RFC3339/ISO UTC timestamp)
/// into `(unix_secs, canonical_iso)`.
pub fn parse_until(raw: &str, now: f64, zone: &Zone) -> Result<(f64, String), String> {
    let text = raw.trim();
    if text.is_empty() {
        return Err("until must be non-empty".to_string());
    }
    if let Some(secs) = parse_duration(text) {
        if secs <= 0.0 {
            return Err(format!("until {text:?} must be in the future"));
        }
        let target = (now + secs).floor();
        let iso = format_until_iso(target).ok_or_else(|| format!("until {text:?} is out of range"))?;
        return Ok((target, iso));
    }
    if let Some(target) = until_day_end(text, zone) {
        if target <= now {
            return Err(format!("until {text:?} is not in the future"));
        }
        let iso = format_until_iso(target).ok_or_else(|| format!("until {text:?} is out of range"))?;
        return Ok((target, iso));
    }
    if let Some(ts) = UtcTimestamp::parse_rfc3339(text).or_else(|| UtcTimestamp::parse_iso_utc(text)) {
        let target = ts.as_unix_f64();
        if target <= now {
            return Err(format!("until {text:?} is not in the future"));
        }
        let iso = format_until_iso(target).ok_or_else(|| format!("until {text:?} is out of range"))?;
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

/// Format a unix-seconds deadline as canonical UTC RFC3339 seconds (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn format_until_iso(epoch: f64) -> Option<String> {
    if !epoch.is_finite() {
        return None;
    }
    let secs = epoch.floor();
    if !(MIN_UNIX_SECS_F64..=MAX_UNIX_SECS_F64).contains(&secs) {
        return None;
    }
    UtcTimestamp::from_unix_parts(secs as i64, 0).map(UtcTimestamp::format_utc_seconds)
}

fn same_number(x: &serde_json::Number, y: &serde_json::Number) -> bool {
    let eq_i64_f64 = |i: i64, f: f64| {
        f.is_finite()
            && f.fract() == 0.0
            && (-9223372036854775808.0..9223372036854775808.0).contains(&f)
            && (f as i64) == i
    };
    let eq_u64_f64 = |u: u64, f: f64| {
        f.is_finite()
            && f.fract() == 0.0
            && (0.0..18446744073709551616.0).contains(&f)
            && (f as u64) == u
    };
    match (x.as_i64(), x.as_u64(), y.as_i64(), y.as_u64()) {
        (Some(a), _, Some(b), _) => a == b,
        (_, Some(a), _, Some(b)) => a == b,
        (Some(_), _, _, Some(_)) | (_, Some(_), Some(_), _) => false,
        (Some(i), _, None, None) => y.as_f64().is_some_and(|f| eq_i64_f64(i, f)),
        (None, None, Some(i), _) => x.as_f64().is_some_and(|f| eq_i64_f64(i, f)),
        (_, Some(u), None, None) => y.as_f64().is_some_and(|f| eq_u64_f64(u, f)),
        (None, None, _, Some(u)) => x.as_f64().is_some_and(|f| eq_u64_f64(u, f)),
        (None, None, None, None) => x.as_f64() == y.as_f64(),
    }
}

pub fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => same_number(x, y),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(u, v)| same_value(u, v))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, xv)| y.get(k).is_some_and(|yv| same_value(xv, yv)))
        }
        _ => a == b,
    }
}

/// Python's truthiness of a JSON value (`if rec.get("prior_present")`): the one copy in [`crate::json`].
pub use crate::json::truthy;

/// Restore the prior value from an expired `_settings_until` record.
pub fn restore_prior(rec: &Map<String, Value>) -> Option<Value> {
    restore_prior_ref(rec).cloned()
}

/// The baseline a new timed write of `key` ends on: the value held, or, while that value is itself a timed write (live or
/// lapsed), the one its own end restores (fleetd-store's `timed::standing_prior` is the same rule on its own value type).
pub fn standing_prior(doc: &Map<String, Value>, key: &str) -> Option<Value> {
    let held = doc.get(key)?;
    match doc.get(RECORDS).and_then(|r| r.get(key)).and_then(Value::as_object) {
        Some(rec) if rec.get("value").is_some_and(|v| same_value(v, held)) => restore_prior(rec),
        _ => Some(held.clone()),
    }
}

/// Borrowed prior lookup for callers returning `Option<&Value>`.
pub fn restore_prior_ref(rec: &Map<String, Value>) -> Option<&Value> {
    if let Some(pp) = rec.get("prior_present") {
        return truthy(pp).then(|| rec.get("prior").unwrap_or(&Value::Null));
    }
    rec.get("was").filter(|w| !w.is_null())
}

/// Evaluate `key` in `doc` at `now` (unix seconds), returning `(effective_value, live_until_iso)`.
pub fn view_key_with_until(
    doc: &Map<String, Value>,
    key: &str,
    now: f64,
) -> (Option<Value>, Option<String>) {
    let Some(current) = doc.get(key) else {
        return (None, None);
    };
    let Some(rec) = doc
        .get(RECORDS)
        .and_then(Value::as_object)
        .and_then(|r| r.get(key))
        .and_then(Value::as_object)
    else {
        return (Some(current.clone()), None);
    };
    if !rec.get("value").is_some_and(|v| same_value(v, current)) {
        return (Some(current.clone()), None);
    }
    let Some(until) = rec.get("until").and_then(parse_until_value) else {
        return (Some(current.clone()), None);
    };
    if now >= until {
        return (restore_prior(rec), None);
    }
    let until_iso = match rec.get("until") {
        Some(Value::String(s)) => Some(s.clone()),
        _ => format_until_iso(until),
    };
    (Some(current.clone()), until_iso)
}

/// Borrowed lookup of `key` in `doc` at `at` (unix seconds).
pub fn over<'a>(doc: &'a Map<String, Value>, key: &str, at: f64) -> Option<&'a Value> {
    let value = doc.get(key)?;
    let Some(rec) = doc
        .get(RECORDS)
        .and_then(Value::as_object)
        .and_then(|r| r.get(key))
        .and_then(Value::as_object)
    else {
        return Some(value);
    };
    let until = rec.get("until").and_then(parse_until_value);
    match until {
        Some(until) if rec.get("value").is_some_and(|v| same_value(v, value)) && at >= until => {
            restore_prior_ref(rec)
        }
        _ => Some(value),
    }
}

/// The keys of `values` whose timed write's deadline passed at `now` while the override still holds that write's value:
/// what [`until_view`] reverts on every read, and what the gc loop's settings-lapse step writes back into the file
/// (fleetd-store `Product::lapse_expired`), so a reader of the raw file sees what `fleet settings get` shows. A NaN
/// `now` lapses nothing.
pub fn lapsed_keys(values: &Map<String, Value>, now: f64) -> Vec<String> {
    let Some(Value::Object(records)) = values.get(RECORDS) else {
        return Vec::new();
    };
    records
        .iter()
        .filter(|(key, record)| {
            let (Value::Object(record), Some(current)) = (record, values.get(key.as_str())) else {
                return false;
            };
            record.get("value").is_some_and(|v| same_value(v, current))
                && record.get("until").and_then(parse_until_value).is_some_and(|until| now >= until)
        })
        .map(|(key, _)| key.clone())
        .collect()
}

/// Apply `_settings_until` expiry across every key in `values` at `now` (unix seconds).
pub fn until_view(values: &Map<String, Value>, now: f64) -> Map<String, Value> {
    let mut view = values.clone();
    let Some(Value::Object(records)) = values.get(RECORDS) else {
        return view;
    };
    for key in lapsed_keys(values, now) {
        let Some(Value::Object(record)) = records.get(&key) else {
            continue;
        };
        match restore_prior(record) {
            Some(prior) => {
                view.insert(key, prior);
            }
            None => {
                view.remove(&key);
            }
        }
    }
    view
}

/// Earliest `_settings_until` deadline strictly after `after` (unix seconds), across both numeric and ISO-8601 entries.
pub fn next_deadline(doc: &Map<String, Value>, after: f64) -> Option<f64> {
    doc.get(RECORDS)
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|records| records.values())
        .filter_map(|rec| rec.get("until").and_then(parse_until_value))
        .filter(|u| *u > after)
        .fold(None, |min: Option<f64>, u| Some(min.map_or(u, |m| m.min(u))))
}

pub fn record_map(
    doc: &mut Map<String, Value>,
    key: &str,
    value: &Value,
    prior: Option<&Value>,
    until_epoch: Option<f64>,
) {
    let mut table = match doc.remove(RECORDS) {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    table.remove(key);
    if let Some(exp) = until_epoch.filter(|u| *u > 0.0 && u.is_finite()) {
        if let Some(num) = serde_json::Number::from_f64(exp) {
            let mut entry = Map::new();
            entry.insert("value".to_owned(), value.clone());
            entry.insert("until".to_owned(), Value::Number(num));
            entry.insert("prior".to_owned(), prior.cloned().unwrap_or(Value::Null));
            entry.insert("prior_present".to_owned(), Value::Bool(prior.is_some()));
            table.insert(key.to_owned(), Value::Object(entry));
        }
    }
    if !table.is_empty() {
        doc.insert(RECORDS.to_owned(), Value::Object(table));
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn same_value_distinguishes_large_integers_and_until_view_is_nan_safe() {
        let two_53 = 1_i64 << 53;
        assert!(!same_value(&json!(two_53), &json!(two_53 + 1)));
        assert!(!same_value(&json!(u64::MAX), &json!(u64::MAX - 1)));
        assert!(!same_value(&json!(i64::MIN), &json!(i64::MIN + 1)));
        assert!(same_value(&json!(7), &json!(7.0)));
        assert!(same_value(&json!(two_53), &json!(9007199254740992.0)));
        assert!(!same_value(&json!(two_53 + 1), &json!(9007199254740992.0)));
        assert!(same_value(&json!(i64::MIN), &json!(-9223372036854775808.0)));
        assert!(!same_value(&json!(i64::MAX), &json!(9223372036854775808.0)));
        assert!(same_value(&json!(0), &json!(-0.0)));

        let mut doc = Map::new();
        doc.insert("k".to_owned(), json!("override"));
        let mut rec = Map::new();
        rec.insert("value".to_owned(), json!("override"));
        rec.insert("until".to_owned(), json!(100.0));
        rec.insert("prior".to_owned(), json!("old"));
        rec.insert("prior_present".to_owned(), json!(true));
        let mut table = Map::new();
        table.insert("k".to_owned(), Value::Object(rec));
        doc.insert(RECORDS.to_owned(), Value::Object(table));

        assert_eq!(over(&doc, "k", f64::NAN), Some(&json!("override")));
        assert_eq!(view_key_with_until(&doc, "k", f64::NAN).0, Some(json!("override")));
        let view = until_view(&doc, f64::NAN);
        assert_eq!(
            view.get("k"),
            Some(&json!("override")),
            "until_view must not expire overrides when now is NaN"
        );
    }
}
