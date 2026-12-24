//! The rule below is that generator's rule (its GRADE_RULE), now the only one.
//!
//! A leg is a reading marked `leg: true`; every other reading is information. A leg whose bar is a setting carries
//! `bar_key` and `bar_value`, the value the grade used, so a reader sees which knob moves it.

use serde_json::{json, Map, Value};

/// The card's schema id.
pub const SCHEMA: &str = "goal-card/1";

/// How a gate's legs make its verdict.
pub const GRADE_RULE: &str = "FAIL if a read leg misses its bar (a measured miss outranks an unreadable leg); UNKNOWN if none \
misses but a leg cannot be read, or the gate has no leg with a live sensor; OWNER'S CALL if every other leg meets its bar \
and only the owner's own act remains; PASS only if every leg is read and meets its bar. A reading with no bar is \
information, never the grade.";

/// What the release card does with the grades: a red gate nobody owns stops the release.
pub const RELEASE_RULE: &str = "a gate that reads FAIL with no owner in incidents.board_owners stops the release card; an \
owned red is listed with its owner and does not stop it; a gate pending retirement is never graded";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    Keep,
    Merged,
    PendingRetirement,
}

impl Standing {
    pub fn as_str(self) -> &'static str {
        match self {
            Standing::Keep => "keep",
            Standing::Merged => "merged",
            Standing::PendingRetirement => "pending retirement",
        }
    }
}

/// One gate on the card: its number on the board, its name by what it measures, and its standing.
pub struct Gate {
    pub n: u64,
    pub name: &'static str,
    pub standing: Standing,
    pub measures: &'static str,
}

/// The card's gates, in the board's row order. Gates 6 and 7 are not on it.
pub const GATES: [Gate; 8] = [
    Gate { n: 1, name: "host saturation", standing: Standing::Merged,
        measures: "the box the owner types on stays responsive: app.slice cpu and memory pressure, task births" },
    Gate { n: 2, name: "daemon stability", standing: Standing::Keep,
        measures: "the resident front under load: memory growth, hook latency, unanswered calls, due jobs, mounted watches" },
    Gate { n: 3, name: "seat off the hub", standing: Standing::PendingRetirement,
        measures: "a one-time proof of a remote-client topology; it becomes a suite test, so it is not graded here" },
    Gate { n: 4, name: "backlog health", standing: Standing::Merged,
        measures: "nothing dropped: unserved verbs, Python in fleet units, unclassified port rows, open pre-release rows, the ledger check" },
    Gate { n: 5, name: "delivery: land keeps main green", standing: Standing::Keep,
        measures: "lands a day, land-call-to-main p50, recovery, red minutes, the resident's staging wait, the release a main commit" },
    Gate { n: 8, name: "console walk", standing: Standing::Keep,
        measures: "an agent walk of every page not under Experimental, at the configured widths, on the live release" },
    Gate { n: 9, name: "release hygiene: clean public copy", standing: Standing::Keep,
        measures: "the export written with no scanner refusal, a naive-agent review of that copy, the owner's flip" },
    Gate { n: 10, name: "recovery drill and seat config drift", standing: Standing::Keep,
        measures: "a drain, an unattended boot, every seat back within a bound, every live seat carrying its full culture" },
];

/// The gates the card no longer carries, with when and why they left.
pub const RETIRED: [(u64, &str, &str); 2] = [
    (6, "big asks", "folded into the goal loop by the policy: not a quality gate"),
    (7, "beats the plain harness", "retired by the policy; a future eval comes in as a new row"),
];

/// The bars this card reads from settings, with the value each takes when the setting is unset or unreadable (the
/// shipped default).
pub const BAR_DEFAULTS: [(&str, f64); 17] = [
    ("goal.main.release_proof_max_age_h", 26.0),
    ("goal.bar.vm_boot_max_age_h", 6.0),
    ("goal.bar.app_psi_max_pct", 5.0),
    ("goal.bar.due_jobs_no_run_max", 0.0),
    ("goal.bar.unmounted_watches_max", 0.0),
    ("goal.bar.unserved_verbs_max", 0.0),
    ("goal.bar.python_procs_max", 0.0),
    ("goal.bar.ledger_gap_rows_max", 0.0),
    ("goal.bar.pre_release_open_max", 0.0),
    ("goal.bar.untriaged_rows_max", 0.0),
    ("goal.main.red_minutes_24h_max", 30.0),
    ("goal.bar.main_cover_min_pct", 90.0),
    ("goal.bar.release_ahead_max", 0.0),
    ("goal.main.lands_per_day_min", 1.0),
    ("stack.hub.resident_growth_mb_h", 200.0),
    ("stack.hub.births_per_s_bar", 150.0),
    ("stack.land.p50_max_min", 5.0),
];

/// Every bar in [`BAR_DEFAULTS`] as it stands now: the setting (an expiring override honoured) when it reads as a
/// finite number at or above 0, else its default. `{key: value}`.
pub fn bars(settings: Option<&Map<String, Value>>, now: f64) -> Map<String, Value> {
    BAR_DEFAULTS
        .iter()
        .map(|&(key, default)| {
            let v = settings
                .and_then(|m| fleetd_infra::settings_until::over(m, key, now))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(default);
            (key.to_owned(), json!(v))
        })
        .collect()
}

/// The value of `key` in a [`bars`] map, else its default.
pub fn bar(bars: Option<&Value>, key: &str) -> f64 {
    bars.and_then(|b| b.get(key)).and_then(Value::as_f64).unwrap_or_else(|| {
        BAR_DEFAULTS.iter().find(|(k, _)| *k == key).map_or(0.0, |(_, d)| *d)
    })
}

/// Mark `reading` a leg graded against the setting `key` at `value`.
pub fn keyed(mut reading: Value, key: &str, value: Value) -> Value {
    if let Some(o) = reading.as_object_mut() {
        o.insert("leg".into(), json!(true));
        o.insert("bar_key".into(), json!(key));
        o.insert("bar_value".into(), value);
    }
    reading
}

/// Mark `reading` a leg whose bar is not a number a setting holds (a receipt, `green`).
pub fn leg(mut reading: Value) -> Value {
    if let Some(o) = reading.as_object_mut() {
        o.insert("leg".into(), json!(true));
    }
    reading
}

/// One gate's verdict from its readings, and a line saying why ([`GRADE_RULE`]).
pub fn grade(readings: &[Value]) -> (&'static str, String) {
    let legs: Vec<&Value> = readings.iter().filter(|r| r.get("leg") == Some(&Value::Bool(true))).collect();
    let (owner, legs): (Vec<&Value>, Vec<&Value>) = legs.into_iter().partition(|r| r.get("owner") == Some(&Value::Bool(true)));
    let label = |r: &Value| r.get("label").and_then(Value::as_str).unwrap_or("?").to_owned();
    let fail: Vec<&Value> = legs.iter().copied().filter(|r| r.get("ok") == Some(&Value::Bool(false))).collect();
    let unread: Vec<&Value> = legs.iter().copied().filter(|r| !r.get("ok").is_some_and(Value::is_boolean)).collect();
    let met = legs.len() - fail.len() - unread.len();
    let verdict = if !fail.is_empty() {
        "FAIL"
    } else if !unread.is_empty() || legs.is_empty() {
        "UNKNOWN"
    } else if !owner.is_empty() {
        "OWNER'S CALL"
    } else {
        "PASS"
    };
    let mut parts = vec![if legs.is_empty() {
        "no leg of this gate has a live sensor yet".to_owned()
    } else {
        format!("{met} of {} legs meet their bar", legs.len())
    }];
    if !fail.is_empty() {
        parts.push(format!("missed: {}", fail.iter().map(|r| format!("{} {} (bar {})", label(r), short(&r["value"]), short(&r["bar"]))).collect::<Vec<_>>().join("; ")));
    }
    if !unread.is_empty() {
        parts.push(format!("unread: {}", unread.iter().map(|r| label(r)).collect::<Vec<_>>().join("; ")));
    }
    if !owner.is_empty() {
        parts.push(format!("the owner's: {}", owner.iter().map(|r| label(r)).collect::<Vec<_>>().join("; ")));
    }
    (verdict, parts.join("; "))
}

fn short(v: &Value) -> String {
    let s = match v {
        Value::String(s) => s.clone(),
        Value::Null => "unread".into(),
        other => other.to_string(),
    };
    s.chars().take(120).collect()
}

/// Grade the board's gate rows in place (each row's verdict, summary, name, standing and what it measures, from
/// [`GATES`]), drop rows the card does not carry, and put the card beside them as `facts.card`.
pub fn grade_rows(facts: &mut Map<String, Value>, now: f64) {
    let Some(rows) = facts.get_mut("gates").and_then(|g| g.get_mut("rows")).and_then(Value::as_array_mut) else {
        let why = facts.get("gates").and_then(|g| g.get("why")).and_then(Value::as_str).unwrap_or("the board read no gate rows").to_owned();
        facts.insert("card".into(), unread_card(&why, now));
        return;
    };
    rows.retain(|r| GATES.iter().any(|g| Some(g.n) == r.get("gate").and_then(Value::as_u64)));
    for row in rows.iter_mut() {
        let Some(spec) = GATES.iter().find(|g| Some(g.n) == row.get("gate").and_then(Value::as_u64)) else { continue };
        let readings = row.get("readings").and_then(Value::as_array).cloned().unwrap_or_default();
        let (verdict, summary) = match spec.standing {
            Standing::PendingRetirement => ("PENDING RETIREMENT", spec.measures.to_owned()),
            _ => grade(&readings),
        };
        row["name"] = json!(spec.name);
        row["standing"] = json!(spec.standing.as_str());
        row["measures"] = json!(spec.measures);
        row["verdict"] = json!(verdict);
        row["summary"] = json!(summary);
    }
    let card = card_of(rows, now);
    facts.insert("card".into(), card);
}

fn unread_card(why: &str, now: f64) -> Value {
    json!({"schema": SCHEMA, "at_epoch": now as i64, "rule": GRADE_RULE, "release_rule": RELEASE_RULE,
        "gates": [], "retired": retired(), "why": why,
        "release": {"go": false, "stops": [{"gate": null, "why": format!("the gates are unread: {why}")}], "owned_reds": []}})
}

fn retired() -> Value {
    Value::Array(RETIRED.iter().map(|(n, name, why)| json!({"gate": n, "name": name, "why": why})).collect())
}

/// The card from graded rows: each gate's verdict, legs (label, value, ok, bar and its setting), information readings
/// and owner, and the release's go or what stops it.
fn card_of(rows: &[Value], now: f64) -> Value {
    let mut gates = Vec::new();
    let (mut stops, mut owned_reds) = (Vec::new(), Vec::new());
    for row in rows {
        let readings = row.get("readings").and_then(Value::as_array).cloned().unwrap_or_default();
        let (legs, info): (Vec<Value>, Vec<Value>) = readings.into_iter().partition(|r| r.get("leg") == Some(&Value::Bool(true)));
        let legs: Vec<Value> = legs.iter().map(card_leg).collect();
        let info: Vec<Value> = info.iter().map(|r| json!({"label": r.get("label"), "value": r.get("value"), "why": r.get("why")})).collect();
        let owner = row.get("owner").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let gn = row.get("gate").cloned().unwrap_or(Value::Null);
        let verdict = row.get("verdict").and_then(Value::as_str).unwrap_or("UNKNOWN");
        if verdict == "FAIL" {
            match owner {
                Some(o) => owned_reds.push(json!({"gate": gn, "owner": o})),
                None => stops.push(json!({"gate": gn, "why": format!("gate {gn} ({}) reads FAIL and nobody owns it: set {}=<seat> in incidents.board_owners",
                    row.get("name").and_then(Value::as_str).unwrap_or("?"), row.get("owner_key").and_then(Value::as_str).unwrap_or("gate:?"))})),
            }
        }
        gates.push(json!({"gate": gn, "name": row.get("name"), "standing": row.get("standing"), "measures": row.get("measures"),
            "verdict": verdict, "summary": row.get("summary"), "owner": owner, "owner_key": row.get("owner_key"),
            "legs": legs, "info": info}));
    }
    json!({"schema": SCHEMA, "at_epoch": now as i64, "rule": GRADE_RULE, "release_rule": RELEASE_RULE,
        "gates": gates, "retired": retired(),
        "release": {"go": stops.is_empty(), "stops": stops, "owned_reds": owned_reds}})
}

fn card_leg(r: &Value) -> Value {
    let bar = json!({"key": r.get("bar_key"), "value": r.get("bar_value"), "text": r.get("bar")});
    let mut leg = json!({"label": r.get("label"), "value": r.get("value"), "ok": r.get("ok"), "bar": bar});
    if let Some(w) = r.get("why").filter(|w| !w.is_null()) {
        leg["why"] = w.clone();
    }
    if r.get("owner") == Some(&Value::Bool(true)) {
        leg["owners_act"] = json!(true);
    }
    leg
}

/// `fleet q goal`'s text: one line per gate, its legs under it, and the release line last.
pub fn lines(card: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let release = &card["release"];
    let stops = release["stops"].as_array().map_or(0, Vec::len);
    out.push(if release["go"] == json!(true) {
        format!("release card: GO ({} owned red gate(s))", release["owned_reds"].as_array().map_or(0, Vec::len))
    } else {
        format!("release card: STOPPED by {stops} gate(s): {}", release["stops"].as_array().into_iter().flatten()
            .filter_map(|s| s["why"].as_str()).collect::<Vec<_>>().join("; "))
    });
    if let Some(why) = card["why"].as_str() {
        out.push(format!("gates unread: {why}"));
    }
    for g in card["gates"].as_array().into_iter().flatten() {
        out.push(format!("{:>2} {:<20} {:<38} owner {}  ({})", short(&g["gate"]), short(&g["verdict"]), short(&g["name"]),
            g["owner"].as_str().unwrap_or("NONE"), short(&g["summary"])));
        for l in g["legs"].as_array().into_iter().flatten() {
            let state = match l["ok"].as_bool() { Some(true) => "ok", Some(false) => "MISS", None => "unread" };
            let bar = match (l["bar"]["key"].as_str(), &l["bar"]["value"]) {
                (Some(k), v) if !v.is_null() => format!("{k} = {}", short(v)),
                _ => short(&l["bar"]["text"]),
            };
            out.push(format!("     {state:<7} {}: {}  (bar {bar})", short(&l["label"]), short(&l["value"])));
        }
    }
    for r in card["retired"].as_array().into_iter().flatten() {
        out.push(format!("{:>2} RETIRED {}: {}", short(&r["gate"]), short(&r["name"]), short(&r["why"])));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(label: &str, ok: Value, leg: bool) -> Value {
        json!({"label": label, "value": 1, "ok": ok, "leg": leg, "bar": "b"})
    }

    #[test]
    fn a_missed_leg_outranks_an_unread_one_and_info_never_grades() {
        assert_eq!(grade(&[r("a", json!(false), true), r("b", Value::Null, true)]).0, "FAIL");
        assert_eq!(grade(&[r("a", json!(true), true), r("b", Value::Null, true)]).0, "UNKNOWN");
        assert_eq!(grade(&[r("a", json!(true), true), r("i", json!(false), false)]).0, "PASS");
        assert_eq!(grade(&[r("i", json!(true), false)]).0, "UNKNOWN", "no leg is never PASS");
        let mut owner = r("flip", Value::Null, true);
        owner["owner"] = json!(true);
        assert_eq!(grade(&[r("a", json!(true), true), owner]).0, "OWNER'S CALL");
    }

    #[test]
    fn bars_take_the_setting_else_the_shipped_default() {
        let m: Map<String, Value> = serde_json::from_value(json!({"goal.main.red_minutes_24h_max": 45, "stack.land.p50_max_min": "x"})).unwrap();
        let b = Value::Object(bars(Some(&m), 0.0));
        assert_eq!(bar(Some(&b), "goal.main.red_minutes_24h_max"), 45.0);
        assert_eq!(bar(Some(&b), "stack.land.p50_max_min"), 5.0, "an unreadable value keeps the default");
        assert_eq!(bar(None, "goal.bar.app_psi_max_pct"), 5.0);
    }
}
