//! The whole-fleet hold the wall-park actuator asks before it acts (gen3 `fleetd/seats/admission.py` `Arrivals.fleet_held`
//! over `_read` / `_validate` / `resolved` / `_snapshot`, task/11826).
//!
//! THE HOLD IS THE DRAIN OWNER'S OWN MANIFEST, never a second ledger: `<global>/fleet_drain/latest.json` and the epoch
//! record it names (`<global>/fleet_drain/<epoch>.json`). An unresolved drain owns admission, so the fleet is held; a
//! resolved drain, or no `latest.json` at all, is no hold.
//!
//! FAIL CLOSED: anything this reader cannot prove reads UNKNOWN (`None`), never clear. A dangling or non-regular
//! `latest.json`, bytes that are not one strict JSON object (a duplicate member, a NaN), a schema or membership or unit
//! custody gen3 would refuse, a dry manifest, and a `latest.json` whose epoch record is missing or differs: each is
//! UNKNOWN, and the actuator's policy refuses on it exactly as it refuses on a real hold.

use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::path::Path;

/// gen3 `SETTLED`: the member wake words of a finished wake.
const SETTLED: [&str; 4] = ["woken", "kept-resting", "dormant", "stays-down"];

/// gen3 `HELD`: the one open-row wake word a finished drain may carry and still lapse past
/// `seats.arrival_held_lapse_s` (`admission.py:81`).
const HELD: &str = "held";

/// gen3 `verbs.py:313` binds this setting as `Arrivals(held_lapse_s=...)`: seconds after its wake a finished drain
/// whose only open rows are held seats keeps owning arrival admission; past it those held seats are the drain's
/// report, not a fleet-wide fence. 0 keeps the hold until the wake resolves it (`admission.py` `lapsed`). Read as the
/// crate reads its other settings (`crate::duty::read_settings_map`), gen3's shipped 21600 when the file names none.
const HELD_LAPSE_KEY: &str = "seats.arrival_held_lapse_s";
const HELD_LAPSE_DEFAULT: f64 = 21_600.0;

fn held_lapse_s(global: &Path) -> f64 {
    crate::duty::read_settings_map(global)
        .ok()
        .and_then(|map| map.get(HELD_LAPSE_KEY).and_then(Value::as_f64))
        .unwrap_or(HELD_LAPSE_DEFAULT)
}

/// gen3 `lapsed`: whether a finished drain (phase done, `woken_at` set, not dry) whose only open rows are held seats,
/// and whose every paused unit restarted (`wake_units` `started`, or a gen 1 manifest's `resumed_units`), has passed
/// `limit` seconds past its wake. A drain that never woke, is still in flight, or whose limit has not run does not
/// lapse; a limit of 0 never lapses (`admission.py:93`).
fn lapsed(rec: &Map<String, Value>, limit: f64) -> bool {
    let Some(at) = rec.get("woken_at").and_then(Value::as_f64) else { return false };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    if limit <= 0.0
        || rec.get("phase").and_then(Value::as_str) != Some("done")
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

/// gen3 `Arrivals.fleet_held`: `Some(true)` while an unresolved drain owns admission, `Some(false)` on a resolved or
/// absent drain custody record, `None` when it will not read. Never a wait. A finished drain whose only open rows are
/// held seats stops owning admission once `seats.arrival_held_lapse_s` has run past its wake (gen3 `_owned` over
/// `lapsed`), so the whole-fleet hold lifts with it.
pub fn fleet_held(global: &Path) -> Option<bool> {
    match snapshot(&global.join("fleet_drain")) {
        Ok(None) => Some(false),
        Ok(Some(rec)) => Some(!resolved(&rec) && !lapsed(&rec, held_lapse_s(global))),
        Err(_) => None,
    }
}

/// gen3 `Arrivals._snapshot`: `latest.json`, then the epoch record it names, which must hold the same record.
fn snapshot(dir: &Path) -> Result<Option<Map<String, Value>>, String> {
    let Some(rec) = read(&dir.join("latest.json"))? else { return Ok(None) };
    let epoch = rec.get("epoch").and_then(Value::as_str).unwrap_or_default().to_owned();
    match read(&dir.join(format!("{epoch}.json")))? {
        Some(other) if other == rec => Ok(Some(rec)),
        _ => Err("latest and epoch drain custody disagree".to_owned()),
    }
}

/// gen3 `_read`: a regular file's strict JSON, validated; absent is `None`, a dangling link or anything unreadable is
/// a refusal.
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

/// gen3 `_validate`: every rule, each refusing with gen3's own sentence.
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

/// gen3 `resolved`: the drain finished (phase done, woken, nothing held at wake), every member settled, every paused
/// unit restarted.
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
        && rec.get("phase").and_then(Value::as_str) == Some("done")
        && !truthy(rec.get("wake_held"))
        && rec.get("dry") != Some(&Value::Bool(true))
        && members.iter().all(|m| m.get("wake").and_then(Value::as_str).is_some_and(|w| SETTLED.contains(&w)))
        && units.iter().all(|u| u.as_str().and_then(|u| claims.and_then(|c| c.get(u))).and_then(Value::as_str) == Some("started"))
}
