//! THE HOLD IS THE DRAIN OWNER'S OWN MANIFEST, never a second ledger: `<global>/fleet_drain/latest.json` and the epoch
//! record it names (`<global>/fleet_drain/<epoch>.json`). An unresolved drain owns admission, so the fleet is held; a
//! resolved drain, or no `latest.json` at all, is no hold.

use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::path::Path;

const SETTLED: [&str; 4] = ["woken", "kept-resting", "dormant", "stays-down"];

const HELD: &str = "held";

/// Seconds after its wake a finished drain whose only open rows are held seats keeps owning arrival admission
/// (6 hours); past it those held seats are the drain's report, not a fleet-wide fence (`admission.py` `lapsed`).
/// 0 keeps the hold until the wake resolves it.
pub const HELD_LAPSE_DEFAULT_S: f64 = 21_600.0;

fn wakeable_phase(rec: &Map<String, Value>) -> bool {
    matches!(rec.get("phase").and_then(Value::as_str), Some("done" | "rests" | "exits"))
}

fn lapsed(rec: &Map<String, Value>, limit: f64) -> bool {
    let Some(at) = rec.get("woken_at").and_then(Value::as_f64) else { return false };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    if limit <= 0.0
        || !wakeable_phase(rec)
        || rec.get("dry") == Some(&Value::Bool(true))
        || now - at < limit
    {
        return false;
    }
    let rows_lapsed = |row: Option<&Value>| {
        row.and_then(Value::as_str)
            .is_some_and(|wake| SETTLED.contains(&wake) || wake == HELD)
    };
    if !rec.get("members").and_then(Value::as_array).is_some_and(|rows| rows.iter().all(|row| rows_lapsed(row.get("wake")))) {
        return false;
    }
    let claims = rec.get("wake_units").and_then(Value::as_object);
    let resumed: Vec<&str> = rec
        .get("resumed_units")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    rec.get("paused_units")
        .and_then(Value::as_array)
        .map(|units| {
            units.iter().all(|unit| match unit.as_str().and_then(|u| claims.and_then(|c| c.get(u))).and_then(Value::as_str) {
                Some("started") => true,
                _ => unit.as_str().is_some_and(|u| !claims.is_some_and(|c| c.contains_key(u)) && resumed.contains(&u)),
            })
        })
        .unwrap_or(true)
}

pub fn fleet_held(global: &Path) -> Option<bool> {
    fleet_held_with_lapse(global, HELD_LAPSE_DEFAULT_S)
}

/// [`fleet_held`] with an explicit held-row lapse window in seconds (used by tests; 0 never lapses).
pub fn fleet_held_with_lapse(global: &Path, limit_s: f64) -> Option<bool> {
    match snapshot(&global.join("fleet_drain")) {
        Ok(None) => Some(false),
        // A soft phase, standing or called off, has rested nobody: the fleet goes on working.
        Ok(Some(rec)) if matches!(rec.get("phase").and_then(Value::as_str), Some(crate::fleetdrain::SOFT | crate::fleetdrain::CALLED_OFF)) => Some(false),
        Ok(Some(rec)) => Some(!resolved(&rec) && !lapsed(&rec, limit_s)),
        Err(_) => None,
    }
}

fn snapshot(dir: &Path) -> Result<Option<Map<String, Value>>, String> {
    let Some(rec) = read(&dir.join("latest.json"))? else { return Ok(None) };
    let epoch = rec.get("epoch").and_then(Value::as_str).unwrap_or_default().to_owned();
    match read(&dir.join(format!("{epoch}.json")))? {
        Some(other) if other == rec => Ok(Some(rec)),
        _ => Err("latest and epoch drain custody disagree".to_owned()),
    }
}

fn read(path: &Path) -> Result<Option<Map<String, Value>>, String> {
    let bytes = match fleetd_infra::fs::read_regular(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && std::fs::symlink_metadata(path).is_err() => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err("drain custody is a dangling link".to_owned()),
        Err(_) => return Err("drain custody is unreadable".to_owned()),
    };
    match fleetd_infra::json::decode_strict(&bytes) {
        Ok(Value::Object(rec)) => validate(rec).map(Some),
        _ => Err("drain custody is unreadable".to_owned()),
    }
}

fn valid_epoch(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(|e| {
        !e.is_empty() && !matches!(e, "latest" | "." | "..") && !e.contains('/') && !e.contains("..")
    })
}

fn positive_finite(v: &Value) -> bool {
    v.is_number() && v.as_f64().is_some_and(|x| x.is_finite() && x > 0.0)
}

fn validate(rec: Map<String, Value>) -> Result<Map<String, Value>, String> {
    let v_is_one = rec.get("v").is_some_and(|v| v.is_i64() || v.is_u64()) && rec.get("v").and_then(Value::as_i64) == Some(1);
    let Some(members) = rec.get("members").and_then(Value::as_array).filter(|_| v_is_one && valid_epoch(rec.get("epoch"))) else {
        return Err("drain schema or epoch is UNKNOWN".to_owned());
    };
    let mut names = BTreeSet::new();
    for row in members {
        let ok = row.as_object().is_some_and(|row| {
            let seat = row.get("seat").and_then(Value::as_str).filter(|s| crate::record::valid_name(s));
            let session_ok = row.get("session").is_some_and(|s| s.is_null() || s.is_string());
            seat.is_some_and(|s| session_ok && names.insert(s.to_lowercase()))
        });
        if !ok {
            return Err("drain membership is UNKNOWN".to_owned());
        }
    }
    let units: Vec<&str> = match rec.get("paused_units") {
        None => Vec::new(),
        Some(Value::Array(units)) => {
            let names: Option<Vec<&str>> = units.iter().map(|u| u.as_str().filter(|u| !u.trim().is_empty())).collect();
            let names = names.ok_or_else(|| "drain unit custody is UNKNOWN".to_owned())?;
            if names.iter().collect::<BTreeSet<_>>().len() != names.len() {
                return Err("drain unit custody is UNKNOWN".to_owned());
            }
            names
        }
        Some(_) => return Err("drain unit custody is UNKNOWN".to_owned()),
    };
    let claims_ok = match rec.get("wake_units") {
        None => true,
        Some(Value::Object(claims)) => claims
            .iter()
            .all(|(u, s)| units.contains(&u.as_str()) && matches!(s.as_str(), Some("admitting" | "started"))),
        Some(_) => false,
    };
    if !claims_ok {
        return Err("drain unit custody is UNKNOWN".to_owned());
    }
    if rec.get("woken_at").is_some_and(|at| !at.is_null() && !positive_finite(at)) {
        return Err("drain completion stamp is UNKNOWN".to_owned());
    }
    if rec.get("dry") == Some(&Value::Bool(true)) {
        return Err("a dry manifest grants no arrival admission".to_owned());
    }
    Ok(rec)
}

/// Whether the drain reached a wakeable phase (`done`, `rests`, or `exits`), was woken with nothing held at
/// wake, every member settled, and every paused unit restarted.
fn resolved(rec: &Map<String, Value>) -> bool {
    let truthy = |v: Option<&Value>| match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::Bool(true)) => true,
    };
    let members = rec.get("members").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let claims = rec.get("wake_units").and_then(Value::as_object);
    let units = rec.get("paused_units").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    rec.get("woken_at").is_some_and(|at| !at.is_null())
        && wakeable_phase(rec)
        && !truthy(rec.get("wake_held"))
        && rec.get("dry") != Some(&Value::Bool(true))
        && members.iter().all(|m| m.get("wake").and_then(Value::as_str).is_some_and(|w| SETTLED.contains(&w)))
        && units.iter().all(|u| u.as_str().and_then(|u| claims.and_then(|c| c.get(u))).and_then(Value::as_str) == Some("started"))
}
