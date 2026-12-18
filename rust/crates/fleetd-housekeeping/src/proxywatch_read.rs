//! Reads `<fleet_global>/.state/proxywatch.json` with strict JSON decode (duplicate keys refused;
//! missing file reports "no record yet", never an empty healthy state). Also answers `--pace-only`
//! and `--install-timer` constant replies and `vendor-reset show|set|clear`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use fleetd_infra::json::{decode_strict, truthy_opt as is_truthy};
use serde_json::{json, Map, Value};

use crate::settings::Settings;
use crate::CommandOutput;

const STATE_REL: &str = "proxywatch.json";
const VENDOR_RESETS: &str = "proxywatch-vendor-resets.json";

const HEALTHY: &str = "HEALTHY";
const PASS: &str = "PASS";
const FAIL: &str = "FAIL";
const UNKNOWN: &str = "UNKNOWN";
const PROXY_COOLDOWN: &str = "PROXY-COOLDOWN";

pub const READ_USAGE: &str = "usage: fleet proxywatch [--json]\n       fleet proxywatch vendor-reset set FAMILY WHEN | show | clear FAMILY\n       fleet proxywatch proof SEAT [--json] | addr [--json] [--configs]\n  The seat proxies' health and error readout from the posting pass's last record (<fleet global>/.state/proxywatch.json):\n  each family's upstream state, each proxy seat's proof, meter and roster state. Sends no request. Exit 0 clean, 1 a\n  family or proof reads a fault, 2 the record is stale or does not read. WHEN is ISO-8601 with a zone or epoch s/ms.";

pub const PROOF_USAGE: &str = "usage: fleet proxywatch proof SEAT [--json]\nA proxy seat's runtime proof and its canary result, read from the proxywatch pass's record (<fleet global>/.state/proxywatch.json); read-only, sends no request. Exit 0 only when the proof passes: the record is fresh, it holds a well-formed proof for SEAT, and that proof's canary is HEALTHY or walled (PROXY-COOLDOWN); 1 naming what missed, with the pass's canary refusal when it kept one; 3 when the record does not read; 2 on a usage error. Help reads nothing.";

const VENDOR_USAGE: &str =
    "usage: fleet proxywatch vendor-reset set <family> <ISO-8601|epoch-ms> | show | clear <family>";

const PACE_ONLY: &str = "fleet proxywatch --pace-only: fleetd's own pace producer re-produces the common capacity record on its own clock; `fleet burn --json` reads it";
const INSTALL_TIMER: &str = "fleet proxywatch --install-timer: fleet 0.1 installs no proxywatch timer; the deploy door owns every unit";
const POST_FLAGS_REFUSAL: &str =
    "fleet proxywatch: --post/--force take only --json; --dark-only takes only --post";

fn asks_help(words: &[&str]) -> bool {
    words
        .iter()
        .take_while(|w| **w != "--")
        .any(|w| matches!(*w, "-h" | "--help" | "help"))
}

fn val_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_owned(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn ago(seconds: i64) -> String {
    fleetd_infra::time::state_age(seconds.max(0) as f64)
}

fn watch_max_age_s(settings: &Settings) -> i64 {
    let period = settings.int("proxywatch.pass_period_s").max(60);
    let slack = settings.int("proxywatch.stale_slack_s").max(0);
    (2 * period + slack).max(120)
}

fn unreadable_bar(settings: &Settings) -> Option<f64> {
    let n = settings.int("proxywatch.meter_unreadable_polls");
    (n > 0).then_some(n as f64)
}

fn read_state(global_dir: &Path) -> Result<Map<String, Value>, String> {
    let path = global_dir.join(".state").join(STATE_REL);
    // fail-open-allow: missing proxywatch.json is reported as Err ("no proxywatch record yet"), never empty healthy
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("no proxywatch record yet at {}", path.display()));
        }
        Err(e) => return Err(format!("could not read {}: {e}", path.display())),
    };
    let val = decode_strict(&bytes).map_err(|e| format!("{} did not parse: {e}", path.display()))?;
    match val {
        Value::Object(map) => Ok(map),
        _ => Err(format!("{} is not a JSON object", path.display())),
    }
}

fn unreadable_polls(doc: &Map<String, Value>, seat: &str) -> Option<i64> {
    doc.get("meter_unreadable_polls")
        .and_then(Value::as_object)
        .and_then(|m| m.get(seat))
        .and_then(Value::as_i64)
        .filter(|n| *n > 0)
}

fn proof_shape(proof: &Value) -> Result<(), String> {
    let Some(obj) = proof.as_object() else {
        return Err("the runtime proof is not an object".to_owned());
    };
    let Some(canary) = obj.get("canary").and_then(Value::as_object) else {
        return Err("the runtime proof carries no canary object".to_owned());
    };
    let Some(route) = obj.get("route").and_then(Value::as_object) else {
        return Err("the runtime proof carries no route object".to_owned());
    };
    let state = canary.get("state").and_then(Value::as_str).unwrap_or("");
    if state != HEALTHY && state != PROXY_COOLDOWN {
        return Err(format!(
            "the runtime proof's canary is {}/{} (not {HEALTHY} or {PROXY_COOLDOWN})",
            val_str(canary.get("state")),
            val_str(canary.get("status"))
        ));
    }
    if route.get("alias").and_then(Value::as_str).is_none_or(|s| s.trim().is_empty()) {
        return Err("the runtime proof's route names no alias".to_owned());
    }
    Ok(())
}

fn judge_proof(seat: &str, doc: &Map<String, Value>, max_age: i64, now: f64, bar: Option<f64>) -> Value {
    let polls = unreadable_polls(doc, seat);
    let mut found = json!({
        "seat": seat,
        "verdict": FAIL,
        "why": "",
        "state_age_s": Value::Null,
        "proof": Value::Null,
        "canary_refusal": Value::Null,
        "unreadable_polls": polls,
    });
    let Some(stamp) = doc.get("ts").and_then(Value::as_f64).filter(|f| f.is_finite()) else {
        found["verdict"] = json!(UNKNOWN);
        found["why"] = json!("the proxywatch record carries no readable timestamp");
        return found;
    };
    let age = (now - stamp).trunc() as i64;
    found["state_age_s"] = json!(age);

    let canary_refusal = doc
        .get("canary_refusals")
        .and_then(Value::as_object)
        .and_then(|m| m.get(seat))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    if let Some(ref r) = canary_refusal {
        found["canary_refusal"] = json!(r);
    }

    let proof = doc
        .get("proxy_runtime")
        .and_then(Value::as_object)
        .and_then(|m| m.get(seat));
    if let Some(p @ Value::Object(_)) = proof {
        found["proof"] = p.clone();
    }

    if age < 0 {
        found["why"] = json!("the proxywatch record's timestamp is in the future");
    } else if age > max_age {
        found["why"] = json!(format!(
            "the proxywatch record is {age}s old, past its bar of {max_age}s (two missed posting periods plus the margin)"
        ));
    } else if let (Some(b), Some(streak)) = (bar, polls) {
        if (streak as f64) >= b {
            found["why"] = json!(format!(
                "its usage read UNREADABLE for {streak} consecutive polls (bar {} of proxywatch.meter_unreadable_polls): the proxy serves traffic nothing measures (`fleet proxywatch` names the meter's reason and the one good read that clears it)",
                b as i64
            ));
            return found;
        }
        apply_proof_verdict(&mut found, seat, proof, canary_refusal.as_deref());
    } else {
        apply_proof_verdict(&mut found, seat, proof, canary_refusal.as_deref());
    }
    found
}

fn apply_proof_verdict(found: &mut Value, seat: &str, proof: Option<&Value>, canary_refusal: Option<&str>) {
    match proof {
        None => {
            let why = match canary_refusal {
                Some(r) => format!("the last pass holds no runtime proof for {seat}: its canary refused: {r}"),
                None => format!(
                    "the last pass holds no runtime proof for {seat} and kept no canary refusal for it (not a proxy seat it watches, or not measured that pass)"
                ),
            };
            found["why"] = json!(why);
        }
        Some(p) => match proof_shape(p) {
            Err(why) => found["why"] = json!(why),
            Ok(()) => {
                found["verdict"] = json!(PASS);
                found["why"] = json!(format!(
                    "the last pass measured an authenticated canary {}/{} on route {}",
                    val_str(p.get("canary").and_then(|c| c.get("state"))),
                    val_str(p.get("canary").and_then(|c| c.get("status"))),
                    val_str(p.get("route").and_then(|r| r.get("alias")))
                ));
            }
        },
    }
}

fn proof_lines(found: &Value, now: f64) -> Vec<String> {
    let mut said = vec![format!(
        "{} {}: {}",
        val_str(found.get("seat")),
        val_str(found.get("verdict")),
        val_str(found.get("why"))
    )];
    if let Some(age) = found.get("state_age_s").and_then(Value::as_i64) {
        said.push(format!("  record:  {age}s old"));
    }
    match found.get("proof").and_then(Value::as_object) {
        Some(p) => {
            let empty = Map::new();
            let route = p.get("route").and_then(Value::as_object).unwrap_or(&empty);
            let canary = p.get("canary").and_then(Value::as_object).unwrap_or(&empty);
            let observed_txt = p
                .get("observed_at")
                .and_then(Value::as_f64)
                .filter(|f| f.is_finite())
                .map(|f| format!("{}s ago", (now - f).trunc() as i64))
                .unwrap_or_else(|| "at no readable time".to_owned());
            said.push(format!(
                "  proof:   session {}, model {}, route {} via {}, proxy pid {}",
                val_str(p.get("session")),
                val_str(p.get("model")),
                val_str(route.get("alias")),
                val_str(route.get("provider")),
                val_str(p.get("proxy_pid"))
            ));
            said.push(format!(
                "  canary:  {}/{}, observed {}",
                val_str(canary.get("state")),
                val_str(canary.get("status")),
                observed_txt
            ));
        }
        None => said.push("  proof:   none held".to_owned()),
    }
    if is_truthy(found.get("canary_refusal")) {
        said.push(format!("  refusal: {}", val_str(found.get("canary_refusal"))));
    }
    if let Some(polls) = found.get("unreadable_polls").and_then(Value::as_i64) {
        if polls > 0 {
            said.push(format!("  usage:   UNREADABLE {polls} poll(s) in a row"));
        }
    }
    said
}

/// Serve `fleet proxywatch proof SEAT [--json]`.
pub fn serve_proof_cli(args: &[&str], global_dir: &Path, settings: &Settings) -> CommandOutput {
    if asks_help(args) {
        return CommandOutput::ok(PROOF_USAGE, json!({ "usage": PROOF_USAGE }));
    }
    let mut words = Vec::new();
    let mut json_count = 0usize;
    for a in args {
        if *a == "--json" {
            json_count += 1;
        } else {
            words.push(*a);
        }
    }
    let as_json = json_count > 0;
    if words.len() != 1 || words[0].starts_with('-') || json_count > 1 {
        let first_line = PROOF_USAGE.lines().next().unwrap_or(PROOF_USAGE);
        let msg = format!("fleet proxywatch proof: name one seat\n{first_line}");
        return CommandOutput::err(2, msg, json!({ "error": "usage" }));
    }
    let seat = words[0];
    let now = crate::unix_now_f64();
    let max_age = watch_max_age_s(settings);
    let bar = unreadable_bar(settings);
    let found = match read_state(global_dir) {
        Ok(doc) => judge_proof(seat, &doc, max_age, now, bar),
        Err(why) => json!({
            "seat": seat,
            "verdict": UNKNOWN,
            "why": why,
            "state_age_s": Value::Null,
            "proof": Value::Null,
            "canary_refusal": Value::Null,
            "unreadable_polls": Value::Null,
        }),
    };
    let rc = match found["verdict"].as_str().unwrap_or(UNKNOWN) {
        PASS => 0,
        FAIL => 1,
        _ => 3,
    };
    let text = if as_json {
        serde_json::to_string(&found).unwrap_or_else(|_| found.to_string())
    } else {
        proof_lines(&found, now).join("\n")
    };
    CommandOutput { rc, stdout: text, stderr: String::new(), payload: found }
}

/// The drift rung's sample judged on its own clock (fleetd-planner proxydrift.rs): a record the pass wrote a minute
/// ago can carry a drift sample judged days ago, and the record's age says nothing about it. `state`: `no data` (no
/// sample, or a sample that judged no seat), `off`, `stale` (older than `max_age_s`), `alarm` (one or more alarms
/// on), else `healthy`.
fn drift_reading(doc: &Map<String, Value>, max_age: i64, now: f64) -> Value {
    let Some(rec) = doc.get("proxy_drift").and_then(Value::as_object) else {
        return json!({"state": "no data", "why": "the record holds no drift sample", "age_s": null, "max_age_s": max_age, "record": null});
    };
    let age_s = rec.get("ts").and_then(Value::as_f64).filter(|f| f.is_finite()).map(|f| (now - f).trunc() as i64);
    let on: Vec<String> = rec.get("alarms").and_then(Value::as_object).into_iter().flatten()
        .filter(|(_, a)| a.get("clearing") != Some(&Value::Bool(true))).map(|(k, _)| k.clone()).collect();
    let seats = rec.get("seats").and_then(Value::as_object).map_or(0, Map::len);
    let (state, why) = if rec.get("off") == Some(&Value::Bool(true)) {
        ("off", val_str(rec.get("why")))
    } else if age_s.is_none() {
        ("no data", "the drift sample has no readable timestamp".to_owned())
    } else if age_s.is_some_and(|a| a > max_age) {
        ("stale", format!("the drift sample was judged {} ago, past {}: the record's own age does not make it current",
                          ago(age_s.unwrap_or(0)), ago(max_age)))
    } else if !on.is_empty() {
        ("alarm", format!("{} alarm(s) on: {}", on.len(), on.join(", ")))
    } else if seats == 0 {
        ("no data", rec.get("ledger_why").filter(|w| w.is_string()).map_or("no proxy request in the drift window".to_owned(), |w| val_str(Some(w))))
    } else {
        ("healthy", format!("{seats} seat(s) judged, no alarm"))
    };
    json!({"state": state, "why": why, "age_s": age_s, "max_age_s": max_age, "alarms": on, "seats": seats,
           "record": Value::Object(rec.clone())})
}

fn drift_max_age_s(settings: &Settings) -> i64 {
    let every = settings.int("proxydrift.every_s");
    let every = if every > 0 { every } else { 300 };
    watch_max_age_s(settings).max(2 * every + settings.int("proxywatch.stale_slack_s").max(0))
}

fn build_reading(doc: &Map<String, Value>, max_age: i64, drift_max: i64, now: f64, bar: Option<f64>) -> Value {
    let age_s = doc
        .get("ts")
        .and_then(Value::as_f64)
        .filter(|f| f.is_finite())
        .map(|f| (now - f).trunc() as i64);
    let stale = age_s.is_none_or(|a| a > max_age);

    let mut families = Vec::new();
    if let Some(up) = doc.get("upstream").and_then(Value::as_object) {
        let mut names: Vec<&String> = up.keys().collect();
        names.sort();
        for name in names {
            let rec = up.get(name).and_then(Value::as_object);
            let state = rec
                .and_then(|r| r.get("state"))
                .filter(|v| is_truthy(Some(*v)))
                .cloned()
                .unwrap_or_else(|| json!(UNKNOWN));
            let since = rec.and_then(|r| r.get("since")).cloned().unwrap_or(Value::Null);
            let dark = rec.and_then(|r| r.get("dark")).is_some_and(|v| is_truthy(Some(v)));
            let mut seats: Vec<String> = rec
                .and_then(|r| r.get("seats"))
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(|v| val_str(Some(v))).collect())
                .unwrap_or_default();
            seats.sort();
            families.push(json!({
                "family": name,
                "state": state,
                "since": since,
                "dark": dark,
                "seats": seats,
            }));
        }
    }

    let roster = doc
        .get("capacity_roster")
        .and_then(|c| c.get("seats"))
        .and_then(Value::as_object);
    let mut meters: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    if let Some(arr) = doc.get("proxy_usage").and_then(Value::as_array) {
        for row in arr {
            if let Some(obj) = row.as_object() {
                if let Some(s) = obj.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    meters.insert(s.to_owned(), obj);
                }
            }
        }
    }
    let runtime = doc.get("proxy_runtime").and_then(Value::as_object);
    let refusals = doc.get("canary_refusals").and_then(Value::as_object);

    let mut names: BTreeSet<String> = BTreeSet::new();
    if let Some(r) = roster { names.extend(r.keys().cloned()); }
    names.extend(meters.keys().cloned());
    if let Some(rt) = runtime { names.extend(rt.keys().cloned()); }
    if let Some(rf) = refusals { names.extend(rf.keys().cloned()); }

    let mut seat_rows = Vec::new();
    for seat in names {
        let held = roster.and_then(|r| r.get(&seat)).and_then(Value::as_object);
        let meter = meters.get(&seat).copied();
        let lost = meter
            .and_then(|m| m.get("lost"))
            .filter(|v| is_truthy(Some(*v)))
            .cloned()
            .unwrap_or_else(|| json!(0));
        let streak = unreadable_polls(doc, &seat).unwrap_or(0);
        let (proof_v, proof_why) = if runtime.is_some_and(|rt| rt.contains_key(&seat)) {
            let judged = judge_proof(&seat, doc, max_age, now, bar);
            let why = judged.get("why").filter(|v| is_truthy(Some(*v))).cloned().unwrap_or(Value::Null);
            (judged.get("verdict").cloned().unwrap_or(Value::Null), why)
        } else if bar.is_some_and(|b| (streak as f64) >= b) {
            (json!(FAIL), json!(format!("usage UNREADABLE {streak} poll(s) in a row")))
        } else if refusals.is_some_and(|rf| rf.contains_key(&seat)) {
            (
                json!("NONE"),
                json!(format!("the pass's canary was refused; `fleet proxywatch proof {seat}` names why")),
            )
        } else {
            (Value::Null, Value::Null)
        };
        seat_rows.push(json!({
            "seat": seat,
            "family": meter.and_then(|m| m.get("family")).cloned().unwrap_or(Value::Null),
            "roster": held.and_then(|h| h.get("state")).cloned().unwrap_or(Value::Null),
            "cert": held.and_then(|h| h.get("cert")).cloned().unwrap_or(Value::Null),
            "roster_why": held.and_then(|h| h.get("why")).cloned().unwrap_or(Value::Null),
            "meter": meter.and_then(|m| m.get("status")).cloned().unwrap_or(Value::Null),
            "meter_why": meter.and_then(|m| m.get("reason")).cloned().unwrap_or(Value::Null),
            "lost": lost,
            "proof": proof_v,
            "proof_why": proof_why,
        }));
    }

    let burn_line = doc
        .get("burn_flags")
        .and_then(|b| b.get("line"))
        .and_then(Value::as_str)
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null);
    let pending: i64 = ["pending_chat", "pending_ntfy"]
        .iter()
        .filter_map(|k| doc.get(*k).and_then(Value::as_array))
        .map(|a| a.len() as i64)
        .sum();
    let mut carried: Vec<String> = doc
        .get("carried")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| val_str(Some(v))).collect())
        .unwrap_or_default();
    carried.sort();
    let hub_fault = doc
        .get("hub_fault")
        .filter(|v| v.as_object().and_then(|o| o.get("hub")).is_some_and(|h| is_truthy(Some(h))))
        .cloned()
        .unwrap_or(Value::Null);

    json!({
        "age_s": age_s,
        "stale": stale,
        "max_age_s": max_age,
        "families": families,
        "seats": seat_rows,
        "hub_fault": hub_fault,
        "burn_line": burn_line,
        "pending": pending,
        "writer": doc.get("writer").filter(|v| v.is_string()).cloned().unwrap_or(Value::Null),
        "drift": drift_reading(doc, drift_max, now),
        "carried": carried,
    })
}

fn has_faults(got: &Value) -> bool {
    let fam_fault = got["families"]
        .as_array()
        .is_some_and(|fams| fams.iter().any(|f| f["state"].as_str() != Some(HEALTHY)));
    let seat_fault = got["seats"]
        .as_array()
        .is_some_and(|seats| seats.iter().any(|s| s["proof"].as_str() == Some(FAIL)));
    fam_fault || seat_fault
}

fn render_reading(got: &Value) -> Vec<String> {
    let age_part = match got["age_s"].as_i64() {
        Some(a) => format!("written {} ago", ago(a)),
        None => "no readable timestamp".to_owned(),
    };
    let mut lines = vec![format!(
        "fleet proxywatch — the seat proxies, from the posting pass's last record ({age_part})"
    )];
    if got["stale"].as_bool() == Some(true) {
        lines.push(format!(
            "  STALE: the record is older than {}, so the posting pass has not run; nothing below is current",
            ago(got["max_age_s"].as_i64().unwrap_or(0))
        ));
    }
    if let Some(hub) = got["hub_fault"].as_object() {
        let detail = hub.get("detail").filter(|v| is_truthy(Some(*v))).map(|v| val_str(Some(v))).unwrap_or_default();
        lines.push(format!(
            "  HUB-NETWORK {}: the hub's own network failed in transit when this pass ran, so no family was judged; each reads UNKNOWN with its prior darkness carried: {detail}",
            val_str(hub.get("hub"))
        ));
    }
    let families = got["families"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    for f in families {
        let since_part = f
            .get("since")
            .filter(|v| is_truthy(Some(*v)))
            .map(|v| format!(" (since {})", val_str(Some(v))))
            .unwrap_or_default();
        let dark_part = if f["dark"].as_bool() == Some(true) { "  dark" } else { "" };
        let seats_part = f["seats"]
            .as_array()
            .filter(|a| !a.is_empty())
            .map(|a| format!("  seats={}", a.iter().map(|v| val_str(Some(v))).collect::<Vec<_>>().join(",")))
            .unwrap_or_default();
        lines.push(format!(
            "  family:{:<24} upstream={}{}{}{}",
            val_str(f.get("family")),
            val_str(f.get("state")),
            since_part,
            dark_part,
            seats_part
        ));
    }
    let seats = got["seats"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    for s in seats {
        let roster = s.get("roster").filter(|v| is_truthy(Some(*v))).map(|v| val_str(Some(v))).unwrap_or_else(|| "-".into());
        let cert_part = s.get("cert").filter(|v| is_truthy(Some(*v))).map(|v| format!("/cert={}", val_str(Some(v)))).unwrap_or_default();
        let meter = s.get("meter").filter(|v| is_truthy(Some(*v))).map(|v| val_str(Some(v))).unwrap_or_else(|| "-".into());
        let meter_why = if meter != "READ" {
            s.get("meter_why").filter(|v| is_truthy(Some(*v))).map(|v| format!("({})", val_str(Some(v)))).unwrap_or_default()
        } else {
            String::new()
        };
        let lost_part = s.get("lost").and_then(Value::as_i64).filter(|n| *n != 0).map(|n| format!("  LOST {n} record(s)")).unwrap_or_default();
        let proof_part = s
            .get("proof")
            .filter(|v| is_truthy(Some(*v)))
            .map(|v| {
                let pv = val_str(Some(v));
                let why = if pv != PASS {
                    s.get("proof_why").filter(|w| is_truthy(Some(*w))).map(|w| format!(" ({})", val_str(Some(w)))).unwrap_or_default()
                } else {
                    String::new()
                };
                format!("  proof={pv}{why}")
            })
            .unwrap_or_default();
        lines.push(format!(
            "  {:<28} roster={roster}{cert_part} meter={meter}{meter_why}{lost_part}{proof_part}",
            val_str(s.get("seat"))
        ));
    }
    if let Some(line) = got["burn_line"].as_str() {
        let first = line.split('|').next().unwrap_or("");
        lines.push(format!("  burn flags: {first}"));
    }
    if let Some(pending) = got["pending"].as_i64().filter(|n| *n != 0) {
        lines.push(format!("  {pending} alert(s) the pass owes delivery"));
    }
    if let Some(carried) = got["carried"].as_array().filter(|a| !a.is_empty()) {
        let joined = carried.iter().map(|v| val_str(Some(v))).collect::<Vec<_>>().join(", ");
        lines.push(format!("  carried as it stood, not re-measured by this pass: {joined}"));
    }
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    for f in families {
        *counts.entry(val_str(f.get("state"))).or_insert(0) += 1;
    }
    let counts_str = if counts.is_empty() {
        "none".to_owned()
    } else {
        counts.iter().map(|(w, n)| format!("{n} {w}")).collect::<Vec<_>>().join(", ")
    };
    let failing = seats.iter().filter(|s| s["proof"].as_str() == Some(FAIL)).count();
    lines.push(format!(
        "  {} famil{}: {counts_str}; {} proxy {}, {failing} proof(s) failing",
        families.len(),
        if families.len() == 1 { "y" } else { "ies" },
        seats.len(),
        if seats.len() == 1 { "seat" } else { "seats" },
    ));
    let drift = &got["drift"];
    lines.push(match drift["state"].as_str().unwrap_or("no data") {
        "stale" => format!("  drift: STALE, UNKNOWN now: {}", val_str(drift.get("why"))),
        state => format!("  drift: {state}: {}{}", val_str(drift.get("why")),
                         drift["age_s"].as_i64().map_or(String::new(), |a| format!(" (judged {} ago)", ago(a)))),
    });
    lines
}

fn resets_path(global_dir: &Path) -> PathBuf {
    global_dir.join(".state").join(VENDOR_RESETS)
}

fn serve_vendor_reset(args: &[&str], global_dir: &Path) -> CommandOutput {
    if asks_help(args) || args.is_empty() {
        return CommandOutput::ok(VENDOR_USAGE, json!({ "usage": VENDOR_USAGE }));
    }
    let path = resets_path(global_dir);
    match args[0] {
        "show" => {
            // fail-open-allow: missing vendor-resets file is empty {}; other IO errors fail with rc 1
            let doc = match fs::read(&path) {
                Ok(b) => serde_json::from_slice::<Value>(&b).unwrap_or_else(|_| json!({})),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
                Err(e) => return CommandOutput::err(1, format!("fleet proxywatch vendor-reset: {e}"), json!({})),
            };
            let text = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".into());
            CommandOutput::ok(text, doc)
        }
        "clear" if args.len() == 2 => {
            let fam = args[1];
            // fail-open-allow: absent vendor-resets file starts an empty map before clear/set
            let mut map = match fs::read(&path) {
                Ok(b) => serde_json::from_slice::<Map<String, Value>>(&b).unwrap_or_default(),
                Err(_) => Map::new(),
            };
            let removed = map.remove(fam).is_some();
            if removed {
                let _ = fs::create_dir_all(path.parent().unwrap_or(global_dir));
                let encoded = serde_json::to_string_pretty(&Value::Object(map)).unwrap_or_else(|_| "{}".into()) + "\n";
                if let Err(e) = fs::write(&path, encoded) {
                    return CommandOutput::err(1, format!("fleet proxywatch vendor-reset: {e}"), json!({}));
                }
            }
            let msg = if removed { format!("cleared vendor-reset for {fam}") } else { format!("no vendor-reset for {fam}") };
            CommandOutput::ok(msg, json!({ "family": fam, "cleared": removed }))
        }
        "set" if args.len() == 3 => {
            let (fam, when) = (args[1], args[2]);
            // fail-open-allow: absent vendor-resets file starts an empty map before clear/set
            let mut map = match fs::read(&path) {
                Ok(b) => serde_json::from_slice::<Map<String, Value>>(&b).unwrap_or_default(),
                Err(_) => Map::new(),
            };
            map.insert(fam.to_owned(), json!({ "reset_at": when, "set_at": crate::unix_now_f64() }));
            let _ = fs::create_dir_all(path.parent().unwrap_or(global_dir));
            let encoded = serde_json::to_string_pretty(&Value::Object(map)).unwrap_or_else(|_| "{}".into()) + "\n";
            if let Err(e) = fs::write(&path, encoded) {
                return CommandOutput::err(1, format!("fleet proxywatch vendor-reset: {e}"), json!({}));
            }
            CommandOutput::ok(format!("set vendor-reset for {fam} -> {when}"), json!({ "family": fam, "reset_at": when }))
        }
        _ => CommandOutput::err(2, VENDOR_USAGE, json!({ "error": "usage" })),
    }
}

/// Serve `fleet proxywatch [--json]`, `--pace-only`, `--install-timer`, `vendor-reset ...`.
pub fn serve_read_cli(args: &[&str], global_dir: &Path, settings: &Settings) -> CommandOutput {
    if asks_help(args) {
        return CommandOutput::ok(READ_USAGE, json!({ "usage": READ_USAGE }));
    }
    if args.first() == Some(&"vendor-reset") {
        return serve_vendor_reset(&args[1..], global_dir);
    }
    if args.contains(&"--pace-only") {
        return CommandOutput::ok(PACE_ONLY, json!({ "note": PACE_ONLY }));
    }
    if args.contains(&"--install-timer") {
        return CommandOutput::ok(INSTALL_TIMER, json!({ "note": INSTALL_TIMER }));
    }
    if args.iter().any(|a| matches!(*a, "--post" | "--force" | "--dark-only")) {
        if args.iter().any(|a| !matches!(*a, "--post" | "--force" | "--dark-only" | "--json"))
            || (args.contains(&"--dark-only") && !args.contains(&"--post"))
        {
            return CommandOutput::err(2, POST_FLAGS_REFUSAL, json!({ "error": "usage" }));
        }
        return CommandOutput::err(
            2,
            "fleet proxywatch --post: posting pass is owned by the resident clock in fleet 0.1",
            json!({ "error": "not_supported" }),
        );
    }
    if args.iter().any(|a| *a != "--json") {
        return CommandOutput::err(2, READ_USAGE, json!({ "error": "usage" }));
    }
    let as_json = args.contains(&"--json");
    let now = crate::unix_now_f64();
    let max_age = watch_max_age_s(settings);
    let bar = unreadable_bar(settings);
    let doc = match read_state(global_dir) {
        Ok(d) => d,
        Err(why) => return CommandOutput::err(2, format!("fleet proxywatch: {why}"), json!({ "error": why })),
    };
    let got = build_reading(&doc, max_age, drift_max_age_s(settings), now, bar);
    let rc = if got["stale"].as_bool() == Some(true) {
        2
    } else if has_faults(&got) || matches!(got["drift"]["state"].as_str(), Some("stale" | "alarm")) {
        1
    } else {
        0
    };
    let text = if as_json {
        serde_json::to_string_pretty(&got).unwrap_or_else(|_| got.to_string())
    } else {
        render_reading(&got).join("\n")
    };
    CommandOutput { rc, stdout: text, stderr: String::new(), payload: got }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tmp(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "fleetd-proxywatch-read-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".state")).unwrap();
        dir
    }

    #[test]
    fn proxywatch_missing_healthy_fault_and_proof() {
        let dir = tmp("read");
        let settings = Settings::default();

        // Missing record -> exit 2, never healthy
        let miss = serve_read_cli(&[], &dir, &settings);
        assert_eq!(miss.rc, 2);
        assert!(miss.stderr.contains("no proxywatch record yet"), "{miss:?}");

        let now = crate::unix_now_f64();
        fs::write(
            dir.join(".state").join(STATE_REL),
            json!({
                "ts": now,
                "upstream": {
                    "anthropic": {"state": "HEALTHY", "seats": ["seat-a"]}
                },
                "proxy_runtime": {
                    "seat-a": {
                        "session": "s1",
                        "model": "claude",
                        "proxy_pid": 42,
                        "observed_at": now,
                        "route": {"alias": "main", "provider": "anthropic"},
                        "canary": {"state": "HEALTHY", "status": 200}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let ok = serve_read_cli(&[], &dir, &settings);
        assert_eq!(ok.rc, 0, "{ok:?}");
        assert!(ok.stdout.contains("family:anthropic"), "{}", ok.stdout);
        assert!(ok.stdout.contains("proof=PASS"), "{}", ok.stdout);

        let proof_ok = serve_proof_cli(&["seat-a"], &dir, &settings);
        assert_eq!(proof_ok.rc, 0, "{proof_ok:?}");
        assert!(proof_ok.stdout.contains("seat-a PASS:"), "{}", proof_ok.stdout);

        let proof_miss = serve_proof_cli(&["seat-b", "--json"], &dir, &settings);
        assert_eq!(proof_miss.rc, 1, "{proof_miss:?}");
        assert_eq!(proof_miss.payload["verdict"], "FAIL");

        let _ = fs::remove_dir_all(&dir);
    }
}

/// The drift sample is judged on its own clock.
#[cfg(test)]
mod drift_reading_tests {
    use super::*;

    fn read(doc: Value, tag: &str) -> CommandOutput {
        let dir = std::env::temp_dir().join(format!("fleetd-proxywatch-drift-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".state")).unwrap();
        fs::write(dir.join(".state").join(STATE_REL), doc.to_string()).unwrap();
        let got = serve_read_cli(&["--json"], &dir, &Settings::default());
        let _ = fs::remove_dir_all(&dir);
        got
    }

    #[test]
    fn a_fresh_record_with_an_old_drift_sample_reads_stale_not_healthy() {
        let now = crate::unix_now_f64();
        let got = read(json!({"ts": now - 30.0, "proxy_drift": {"ts": 1_796_622_791.0, "alarms": {}, "seats": {"seat-a": {"calls": 400}}}}), "old");
        assert_eq!(got.payload["stale"], false, "{:?}", got.payload);
        assert_eq!(got.payload["drift"]["state"], "stale", "{:?}", got.payload);
        assert_eq!(got.rc, 1, "a stale drift sample is no healthy reading: {got:?}");
    }

    #[test]
    fn a_sample_that_judged_no_seat_reads_no_data_and_a_judged_one_healthy() {
        let now = crate::unix_now_f64();
        let none = read(json!({"ts": now, "proxy_drift": {"ts": now, "alarms": {}, "seats": {}}}), "none");
        assert_eq!(none.payload["drift"]["state"], "no data", "{:?}", none.payload);
        let absent = read(json!({"ts": now}), "absent");
        assert_eq!(absent.payload["drift"]["state"], "no data", "{:?}", absent.payload);
        let fine = read(json!({"ts": now, "proxy_drift": {"ts": now, "alarms": {}, "seats": {"seat-a": {"calls": 400}}}}), "fine");
        assert_eq!((fine.payload["drift"]["state"].clone(), fine.rc), (json!("healthy"), 0), "{:?}", fine.payload);
    }
}
