//! `fleet friction dial [N] [--json]` (gen3 `fleetd/hooks/friction.py` `dial()`, `fleetd/frictiondial.py` `set_dial()`,
//! and `fleetd/frictionloop.py` `_serve_dial`).
//!
//! Answers even when `frictionpilot.enabled` is off: the dial belongs to the hooks layer and lives in the authored
//! registry's `host.friction_dial` block (`<fab_home>/_global/registry-authored.json`), written under the shared
//! `<global>/.state/registry.lock` via `fleetd_store::registry_write::set_host_value`.

use std::collections::BTreeMap;
use std::path::Path;

use fleetd_infra::duty::{CliAnswer, Refusal};
use fleetd_infra::fs::read_regular;
use fleetd_infra::pyjson::{dumps_value, PyJson};
use fleetd_infra::time::epoch_ts_f64;
use serde_json::{json, Value};

pub const DIAL_KEY: &str = "friction_dial";
pub const DIAL_MIN: i64 = 2;
pub const DIAL_MAX: i64 = 50;
pub const DIAL_DEFAULT: i64 = 5;
pub const DIAL_REFUSAL: &str = "The number must be a whole number from 2 to 50.";
pub const DIAL_USAGE: &str = "fleet friction dial [N] [--json]  (N is a whole number from 2 to 50)";
const LOCK_WAIT_KEY: &str = "projects.lock_wait_s";
const LOCK_WAIT_DEFAULT_S: f64 = 10.0;

/// gen3 `fleetd/hooks/friction.py:590` `dial(path=...)`: read the owner's dial from the authored registry's `host` block.
/// Corrupt or out-of-bounds state never silently invents a value: it returns the default with `problem` naming why.
pub fn read_dial(authored: &Path) -> Value {
    let mut out = json!({
        "value": DIAL_DEFAULT,
        "default": DIAL_DEFAULT,
        "min": DIAL_MIN,
        "max": DIAL_MAX,
        "authored": false,
        "by": "",
        "ts": Value::Null,
        "problem": Value::Null,
    });
    let unreadable = format!("The saved settings could not be read, so the default of {DIAL_DEFAULT} is in use.");
    let bytes = match read_regular(authored) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return out,
        Err(_) => {
            out["problem"] = json!(unreadable);
            return out;
        }
    };
    let Ok(Value::Object(doc)) = fleetd_infra::json::decode::<Value>(&bytes) else {
        out["problem"] = json!(unreadable);
        return out;
    };
    let Some(host) = doc.get("host").and_then(Value::as_object) else {
        return out;
    };
    let Some(said) = host.get(DIAL_KEY) else {
        return out;
    };
    let valid = said.as_object().and_then(|obj| {
        obj.get("value")
            .and_then(Value::as_i64)
            .filter(|&v| (DIAL_MIN..=DIAL_MAX).contains(&v))
            .map(|v| (obj, v))
    });
    let Some((obj, value)) = valid else {
        out["problem"] = json!(format!(
            "The saved number was not a whole number from {DIAL_MIN} to {DIAL_MAX}, so the default of {DIAL_DEFAULT} is in use. Setting it again replaces it."
        ));
        return out;
    };
    out["value"] = json!(value);
    out["authored"] = json!(true);
    out["by"] = json!(obj.get("by").and_then(Value::as_str).unwrap_or(""));
    out["ts"] = obj.get("ts").and_then(Value::as_i64).map_or(Value::Null, Value::from);
    out
}

/// `fleet friction dial [N] [--json]` (gen3 `frictionloop._serve_dial`, lines 2806-2858).
pub(super) fn serve(
    global_dir: &Path,
    state_root: &Path,
    map: &BTreeMap<String, Value>,
    args: &[String],
    seat: Option<&str>,
    now: f64,
) -> Result<CliAnswer, Refusal> {
    let (typed, rest) = match args.split_first() {
        Some((head, tail)) if !head.starts_with('-') => (Some(head.as_str()), tail),
        _ => (None, args),
    };
    // gen3 argv.guard_tail("fleet friction dial", rest, flags=("--json",), usage=DIAL_USAGE)
    let mut junk: Vec<&str> = Vec::new();
    let mut want_help = false;
    let mut want_json = false;
    for arg in rest {
        match arg.as_str() {
            "-h" | "--help" => want_help = true,
            "--json" => want_json = true,
            other => junk.push(other),
        }
    }
    if let Some(bad) = junk.first() {
        return Ok(CliAnswer {
            lines: Vec::new(),
            notes: vec![format!("fleet friction dial: unknown arg '{bad}' ({DIAL_USAGE})")],
            rc: 2,
        });
    }
    if want_help {
        return Ok(CliAnswer::out(0, vec![DIAL_USAGE.to_owned()]));
    }
    let (projection, authored) = fleetd_store::registry_bindings::registry_paths(state_root, global_dir);
    if let Some(typed) = typed {
        let parsed = (!typed.is_empty() && typed.len() <= 3 && typed.bytes().all(|b| b.is_ascii_digit()))
            .then(|| typed.parse::<i64>().ok())
            .flatten()
            .filter(|&v| (DIAL_MIN..=DIAL_MAX).contains(&v));
        let Some(value) = parsed else {
            return Ok(CliAnswer {
                lines: Vec::new(),
                notes: vec![format!("fleet friction dial: {DIAL_REFUSAL}"), format!("usage: {DIAL_USAGE}")],
                rc: 2,
            });
        };
        let lock_wait_s = map
            .get(LOCK_WAIT_KEY)
            .and_then(Value::as_f64)
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(LOCK_WAIT_DEFAULT_S);
        let entry = PyJson::obj([
            ("value", PyJson::int(value)),
            ("by", PyJson::str(seat.unwrap_or(""))),
            ("ts", PyJson::int(now.floor() as i64)),
        ]);
        let was = match fleetd_store::registry_write::set_host_value(
            &projection,
            &authored,
            DIAL_KEY,
            entry,
            fleetd_infra::time::safe_duration_secs(lock_wait_s),
        ) {
            Ok(was) => was,
            Err(exc) => {
                return Ok(CliAnswer {
                    lines: Vec::new(),
                    notes: vec![format!("fleet friction dial: not saved: the settings could not be read ({exc})")],
                    rc: 1,
                });
            }
        };
        let got = read_dial(&authored);
        if want_json {
            return Ok(super::json_answer(&got));
        }
        let was_str = was
            .as_ref()
            .and_then(|w| w.get("value"))
            .and_then(|v| match v {
                PyJson::Int(n) => Some(n.clone()),
                _ => None,
            })
            .unwrap_or_else(|| "the default".to_owned());
        return Ok(CliAnswer::out(
            0,
            vec![format!(
                "fleet friction dial — set to {value} (was {was_str}). A seat is now told after {value} refusals by one guard in one day."
            )],
        ));
    }
    let got = read_dial(&authored);
    let mut notes = Vec::new();
    let has_problem = got["problem"].as_str().is_some();
    if let Some(problem) = got["problem"].as_str() {
        notes.push(format!("fleet friction dial: {problem}"));
    }
    let rc = if has_problem { 1 } else { 0 };
    if want_json {
        return Ok(CliAnswer { lines: vec![dumps_value(&got, None, true)], notes, rc });
    }
    let val = got["value"].as_i64().unwrap_or(DIAL_DEFAULT);
    let tail = if got["authored"].as_bool() == Some(true) {
        let who = got["by"].as_str().filter(|s| !s.is_empty()).unwrap_or("an unnamed terminal");
        let when = got["ts"]
            .as_i64()
            .map(|t| epoch_ts_f64(t as f64))
            .unwrap_or_else(|| "(no time recorded)".to_owned());
        format!("set by {who} {when}")
    } else {
        "the default; nobody has set it".to_owned()
    };
    Ok(CliAnswer {
        lines: vec![format!("fleet friction dial — {val} refusals by one guard in one day, {tail}")],
        notes,
        rc,
    })
}
