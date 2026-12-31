//! The queue-age judgement `fleetd fab-alarm` composes (`crate::fab_alarm`), over
//! `fleetd_bones::stack_pass::{summarize_fab, fab_items}`.

use fleetd_bones::stack_pass::{fab_items, summarize_fab, FabSettings};
use serde_json::{json, Map, Value};

fn req_obj<'a>(req: &'a Map<String, Value>, key: &str, err: &str) -> Result<&'a Value, String> {
    req.get(key).filter(|v| v.is_object()).ok_or_else(|| err.to_owned())
}

fn finite_num(req: &Map<String, Value>, key: &str) -> Result<Option<f64>, String> {
    match req.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_f64().filter(|n| n.is_finite()).map(Some).ok_or_else(|| format!("{key} must be a finite number")),
    }
}

/// The queue-age judgement (also `fleetd fab-alarm`'s, crate::fab_alarm, in process).
pub(crate) fn eval_stack(req: &Map<String, Value>) -> Result<Value, String> {
    let capacity = req_obj(req, "capacity", "capacity must be a JSON object")?;
    let now = finite_num(req, "now")?.ok_or_else(|| "now must be a finite number".to_owned())?;
    let at = finite_num(req, "at")?.unwrap_or(now);
    let mut settings = FabSettings::default();
    for (key, slot) in [
        ("queue_wait_max_min", &mut settings.queue_wait_max_min),
        ("max_age_s", &mut settings.max_age_s),
        ("min_up_pct", &mut settings.min_up_pct),
        ("disk_fill_max_pct", &mut settings.disk_fill_max_pct),
        ("infra_fail_max_pct", &mut settings.infra_fail_max_pct),
    ] {
        if let Some(v) = finite_num(req, key)? { *slot = v; }
    }
    let summary = summarize_fab(capacity);
    let items = fab_items(&settings, Some(&summary), Some(at), None, now);
    Ok(json!({"summary": summary, "items": items}))
}

