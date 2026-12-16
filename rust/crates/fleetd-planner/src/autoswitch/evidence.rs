//! The switch's candidate evidence, written and read with one stamp: gen3 fleetd/pacefacts.py \`_switch_evidence\`
//! (:667, a8e73dcfbc) and the failover fold of fleetd/pacecore.py (:859-862). A pass saves \`candidate_evidence\`, the
//! non-secret projection of its candidates/choose (\`Pass::evidence\`); a capacity reader consumes only that projection
//! for switch eligibility and exact order, and never runs the switch or its probes. Missing, stale or foreign evidence
//! leaves every member quota-only, never an eligible target.
//!
//! The stamp is the switch's own (\`config_stamp\` over \`STAMP_KEYS\`, ledger \`autoswitch-evidence-config-stamp-bytes\`):
//! the writer and this reader hash the same keys the same way, so evidence is dropped when, and only when, a decision
//! input changed.

use super::STAMP_KEYS;
use crate::settings::Settings;
use serde_json::{json, Map, Value};

/// The basis a member's failover order names when live evidence answered it (gen3's literal).
pub const BASIS: &str = "autoswitch candidates/choose";

/// The settings stamp a pass's evidence carries and a reader compares: sha256 over the compact sorted JSON of
/// \`STAMP_KEYS\` and their effective values.
pub fn config_stamp(s: &Settings) -> String {
    let stamp: Map<String, Value> = STAMP_KEYS.iter().map(|k| ((*k).to_owned(), s.get(k))).collect();
    fleetd_infra::crypto::sha256_hex(fleetd_infra::json::encode_compact_sorted(&Value::Object(stamp)).unwrap_or_default().as_bytes())
}

/// gen3 pacecore \`_num\`: a real, finite number (a bool is none).
fn num(v: Option<&Value>) -> Option<f64> { v.filter(|v| v.is_number()).and_then(Value::as_f64).filter(|f| f.is_finite()) }

/// Python's \`str(x or default)\` for a reason the evidence names.
fn reason(v: Option<&Value>, default: &str) -> String {
    match v.filter(|v| fleetd_infra::json::truthy(v)) {
        None => default.to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(other) => other.to_string(),
    }
}

/// Whether \`evidence\` is current for these members: version 1, \`0 <= at <= now < until <= at + reading_max_age_s\`, the
/// members' one current account its \`current\`, its stamp this settings' stamp, and its order unique account keys.
fn known(s: &Settings, e: &Map<String, Value>, members: &[Map<String, Value>], now: f64) -> bool {
    let (Some(at), Some(until)) = (num(e.get("at")), num(e.get("until"))) else { return false };
    let max_age = s.number("switchrule.reading_max_age_s").unwrap_or_default();
    let current: Vec<&Value> = members.iter().filter(|m| m.get("current") == Some(&Value::Bool(true))).map(|m| m.get("key").unwrap_or(&Value::Null)).collect();
    let unique = e.get("order").and_then(Value::as_array).is_some_and(|o| {
        let keys: Vec<&str> = o.iter().filter_map(Value::as_str).collect();
        keys.len() == o.len() && keys.iter().collect::<std::collections::BTreeSet<_>>().len() == keys.len()
    });
    fleetd_infra::json::py_eq_int(e.get("v"), 1) && 0.0 <= at && at <= now && now < until && until <= at + max_age
        && current.len() == 1 && Some(current[0]) == e.get("current")
        && e.get("config").and_then(Value::as_str) == Some(config_stamp(s).as_str()) && unique
}

/// gen3 \`_switch_evidence(home, evidence, members, now)\`: each member's \`rotation_exit\`, \`switch_eligible\`,
/// \`switch_why\`, \`failover_rank\` and \`failover_basis\` from the evidence, and its \`evidence_until\` bounded by the evidence's.
/// A member is eligible only when the evidence is current, ranks it, it is not the current account, it is usable with
/// authority, and its own evidence still runs.
pub fn switch_evidence(s: &Settings, evidence: &Value, members: &mut [Map<String, Value>], now: f64) {
    let empty = Map::new();
    let e = evidence.as_object().unwrap_or(&empty);
    let (known, until) = (known(s, e, members, now), num(e.get("until")));
    let ranks: Map<String, Value> = if known {
        e["order"].as_array().into_iter().flatten().enumerate().filter_map(|(i, k)| Some((k.as_str()?.to_owned(), json!(i)))).collect()
    } else { Map::new() };
    let reasons = e.get("reasons").and_then(Value::as_object).cloned().unwrap_or_default();
    for m in members.iter_mut() {
        let (key, end) = (m.get("key").and_then(Value::as_str).unwrap_or_default().to_owned(), num(m.get("evidence_until")));
        let eligible = known && m.get("current") != Some(&Value::Bool(true)) && ranks.contains_key(&key)
            && m.get("usable") == Some(&Value::Bool(true)) && end.is_some_and(|end| end > now)
            && m.get("authority") == Some(&Value::Bool(true));
        let why = if eligible { Value::Null } else if known {
            json!(format!("quota-only: {}", reason(reasons.get(&key), "no eligible switch target for this account")))
        } else {
            json!("quota-only: routing candidate evidence unavailable, stale or for another active account/configuration")
        };
        m.insert("rotation_exit".into(), json!(eligible));
        m.insert("switch_eligible".into(), if known { json!(eligible) } else { Value::Null });
        m.insert("switch_why".into(), why);
        m.insert("failover_rank".into(), if eligible { ranks[&key].clone() } else { Value::Null });
        m.insert("failover_basis".into(), if known { json!(BASIS) } else { Value::Null });
        if let (true, Some(end), Some(until)) = (known, end, until) { m.insert("evidence_until".into(), json!(end.min(until))); }
    }
}

/// gen3 pacecore's pool fold of its members (pacecore.py:859-862, the pace producer's `pool_pace` calls it): the failover
/// order (each eligible member's label, by rank) and its basis (the first member's that names one).
pub fn failover<'a, I: IntoIterator<Item = &'a Map<String, Value>> + Clone>(members: I) -> (Vec<String>, Option<String>) {
    let mut ranked: Vec<(f64, String)> = members.clone().into_iter()
        .filter(|m| m.get("rotation_exit") == Some(&Value::Bool(true)))
        .filter_map(|m| Some((num(m.get("failover_rank"))?, m.get("label")?.as_str()?.to_owned()))).collect();
    ranked.sort_by(|a, b| a.0.total_cmp(&b.0));
    let basis = members.into_iter().find_map(|m| m.get("failover_basis").and_then(Value::as_str).filter(|b| !b.is_empty()).map(str::to_owned));
    (ranked.into_iter().map(|(_, label)| label).collect(), basis)
}
