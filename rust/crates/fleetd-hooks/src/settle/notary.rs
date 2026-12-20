//! All crypto, locking, symlink checks, and fail-closed file handling live in
//! `fleetd_infra::notary_chain`. Failures never break the tool call.

use std::collections::BTreeMap;
use std::path::Path;

use fleetd_infra::pyjson::PyJson;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};

use super::Settlement;
use crate::Event;

const MAX_FIELD_CHARS: usize = 2048;
const MAX_EXCERPT_CHARS: usize = 2000;
const MAX_JSON_DEPTH: usize = 8;

fn seat_listed(settings: &BTreeMap<String, Value>, seat: &str) -> bool {
    match settings.get("notary.seats") {
        Some(Value::Array(words)) => words.iter().filter_map(Value::as_str).any(|w| w == seat),
        Some(Value::String(words)) => words.split_whitespace().any(|w| w == seat),
        _ => false,
    }
}

fn sign_interval_s(settings: &BTreeMap<String, Value>) -> f64 {
    let raw = settings
        .get("notary.sign_interval_s")
        .or_else(|| crate::facts::catalog_default("notary.sign_interval_s"));
    match raw.and_then(Value::as_f64) {
        Some(v) if v.is_finite() => v.max(0.0),
        // Fail closed to per-entry signing if neither settings nor catalog yields a finite value.
        _ => 0.0,
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push_str("...[truncated]");
    out
}

fn bound_json_value(v: &Value, depth: usize) -> Value {
    if depth >= MAX_JSON_DEPTH {
        return Value::String(truncate_chars(&v.to_string(), MAX_FIELD_CHARS));
    }
    match v {
        Value::String(s) => Value::String(truncate_chars(s, MAX_FIELD_CHARS)),
        Value::Array(items) => Value::Array(items.iter().take(64).map(|x| bound_json_value(x, depth + 1)).collect()),
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, val) in map.iter().take(64) {
                out.insert(k.clone(), bound_json_value(val, depth + 1));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn bounded_input_json(tool_input: Option<&Value>) -> String {
    match tool_input {
        Some(Value::String(s)) => truncate_chars(s, MAX_FIELD_CHARS),
        Some(v) => serde_json::to_string(&bound_json_value(v, 0)).unwrap_or_default(),
        None => "{}".to_owned(),
    }
}

fn response_is_error(payload: &Map<String, Value>) -> bool {
    if payload.get("error").is_some_and(super::truthy) {
        return true;
    }
    let Some(resp) = payload.get("tool_response") else {
        return false;
    };
    if resp.get("is_error").is_some_and(super::truthy) || resp.get("error").is_some_and(super::truthy) {
        return true;
    }
    resp.get("exit_code")
        .or_else(|| resp.get("exitCode"))
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0)
}

fn extract_excerpt(payload: &Map<String, Value>) -> String {
    if let Some(err) = payload.get("error").filter(|v| super::truthy(v)) {
        let raw = err.as_str().map(str::to_owned).unwrap_or_else(|| err.to_string());
        return truncate_chars(raw.trim(), MAX_EXCERPT_CHARS);
    }
    let Some(resp) = payload.get("tool_response") else {
        return String::new();
    };
    if let Some(s) = resp.as_str() {
        return truncate_chars(s.trim(), MAX_EXCERPT_CHARS);
    }
    if let Some(obj) = resp.as_object() {
        for key in ["stderr", "stdout", "output", "content", "message", "text"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                return truncate_chars(s, MAX_EXCERPT_CHARS);
            }
        }
    }
    truncate_chars(&serde_json::to_string(&bound_json_value(resp, 0)).unwrap_or_default(), MAX_EXCERPT_CHARS)
}

fn call_ref(s: &Settlement) -> &str {
    s.payload
        .get("tool_use_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .unwrap_or(&s.call_id)
}

fn tool_name(payload: &Map<String, Value>) -> &str {
    payload
        .get("tool_name")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .or_else(|| payload.get("tool").and_then(Value::as_str).filter(|t| !t.is_empty()))
        .unwrap_or("unknown")
}

fn entry_body(s: &Settlement) -> Option<PyJson> {
    let cid = call_ref(s);
    match s.event {
        Event::PreToolUse => {
            let mut body = PyJson::obj([
                ("tool", PyJson::str(tool_name(&s.payload))),
                ("call", PyJson::str(cid)),
                ("input", PyJson::str(&bounded_input_json(s.payload.get("tool_input")))),
                ("source", PyJson::str("hook")),
            ]);
            if s.denied || super::blocks(&s.action, s.exit) {
                body.set("denied", PyJson::Bool(true));
            }
            Some(body)
        }
        Event::PostToolUse | Event::PostToolUseFailure => {
            let is_error = s.event == Event::PostToolUseFailure || response_is_error(&s.payload);
            let excerpt = extract_excerpt(&s.payload);
            Some(PyJson::obj([
                ("result_of", PyJson::str(cid)),
                ("excerpt", PyJson::str(&excerpt)),
                ("is_error", PyJson::Bool(is_error)),
                ("source", PyJson::str("hook")),
            ]))
        }
        _ => None,
    }
}

/// Record one settled tool-call or tool-result entry into the seat's notary log when `seat` is listed
/// in `notary.seats` and does not run under a proxy notary. Fail-closed on key/log/config errors
/// without affecting the hook answer or other settlement records.
pub(crate) fn record(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    s: &Settlement,
    seat_override: Option<&str>,
) {
    let Some(body) = entry_body(s) else {
        return;
    };
    let Some(seat) = seat_override
        .or(s.chat_name.as_deref())
        .map(str::trim)
        .filter(|n| !n.is_empty())
    else {
        return;
    };
    if !seat_listed(settings, seat) {
        return;
    }
    let at = if s.at.is_finite() && s.at > 0.0 {
        s.at
    } else {
        UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0)
    };
    let interval_s = sign_interval_s(settings);
    let res = if interval_s <= 0.0 {
        fleetd_infra::notary_chain::append_for_non_proxy_seat(global_dir, seat, body, at)
    } else {
        fleetd_infra::notary_chain::append_for_non_proxy_seat_with_cadence(global_dir, seat, body, at, interval_s)
    };
    if let Err(err) = res {
        eprintln!("fleetd-hooks: notary record skipped for {seat}: {err}");
    }
}
