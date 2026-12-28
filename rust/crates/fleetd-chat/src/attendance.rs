//! The roster is the one register. Escalation lock, then roster lock, is the shared order; a failed read never becomes an
//! empty roster. A DELIVERED alert, not an attempt, advances the latch. Attempts bind to a spell AND an attempt id, so a late
//! actuator cannot settle a newer repair. Nothing here types into a pane.

use crate::settings::Settings;
use crate::store::{atomic_write, ChatStore};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub const BUCKETS: [(&str, &str); 9] = [
    ("covered", "covered"),
    ("WAKING", "waking"),
    ("BUSY", "busy"),
    ("DEAF", "deaf"),
    ("DEAF-IN-EFFECT", "deaf_in_effect"),
    ("RESTING", "resting"),
    ("VACANT", "vacant"),
    ("UNPROVEN", "unproven"),
    ("MISROUTED", "misrouted"),
];

/// The verdicts a reachability EDGE is owed for: proven unreachable. UNPROVEN is a census fault, never a change worth a row.
pub const EDGE: [&str; 3] = ["DEAF", "DEAF-IN-EFFECT", "MISROUTED"];

/// The verdicts with no live beacon and a live seat (a turn open, BUSY, or closed, DEAF): one re-arm spell runs across both.
pub const NO_BEACON: [&str; 2] = ["BUSY", "DEAF"];

pub const EDGE_LOCK: &str = ".roster.json.escalate.lock";

/// The verdict's bucket.
pub fn bucket(verdict: &str) -> &'static str {
    BUCKETS.iter().find(|(word, _)| *word == verdict).map(|(_, b)| *b).unwrap_or("unproven")
}

pub(crate) fn field<'a>(row: &'a Value, key: &str) -> &'a str {
    row.get(key).and_then(Value::as_str).unwrap_or("")
}

pub(crate) use fleetd_infra::json::truthy_opt as truthy;

fn num(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|f| f.is_finite() && !v.is_some_and(Value::is_boolean))
}

fn or_null(v: &Value, k: &str) -> Value { v.get(k).cloned().unwrap_or(Value::Null) }

fn att_of<'a>(rows: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    rows.get(key).and_then(|r| r.get("attendance")).filter(|a| a.is_object())
}

fn att_mut<'a>(rows: &'a mut Map<String, Value>, key: &str) -> Option<&'a mut Value> {
    rows.get_mut(key).and_then(|r| r.get_mut("attendance")).filter(|a| a.is_object())
}

fn is_terminal(kind: &str, outcome: &str) -> bool {
    if kind == "rearm" { matches!(outcome, "drained" | "covered" | "ignored") } else { matches!(outcome, "typed" | "drained" | "covered") }
}

pub fn unreachable(row: &Value) -> bool {
    fleetd_seats::wake::beacon::unreachable(field(row, "verdict"), row.get("live").and_then(Value::as_array).is_some_and(|a| !a.is_empty()))
}

pub fn edge(row: &Value) -> bool { EDGE.contains(&field(row, "verdict")) }

pub fn terminal(episode: Option<&Value>) -> bool {
    episode.filter(|e| e.is_object()).is_some_and(|ep| is_terminal(field(ep, "kind"), field(ep, "outcome")))
}

pub fn typed_count(episode: Option<&Value>) -> i64 {
    match episode.and_then(|e| e.get("typed_count")) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0).max(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0).max(0),
        _ => 0,
    }
}

/// Delivered re-arm attempts per DEAF spell before the owner page is owed once (prior default `beacons.rearm_typed_bound`).
pub const REARM_TYPED_BOUND: f64 = 3.0;
/// Consecutive unreachable census samples before paging the project lead (prior default `beacons.lead_after_samples`).
pub const LEAD_AFTER_SAMPLES: f64 = 2.0;
/// Interval in seconds between attended beacon census passes (prior default `beacons.pass_every_s`).
pub const PASS_EVERY_S: f64 = 300.0;
/// Whether the resident's attended beacon pass and keeper run (prior default `beacons.pass_enabled`).
pub const PASS_ENABLED: bool = true;

pub fn repair_due(att: &Value, now: f64, _settings: &Settings) -> bool {
    let Some(ep) = att.get("repair").filter(|e| e.is_object()) else { return true };
    if ep.get("since") != att.get("since") { return true; }
    if terminal(Some(ep)) { return false; }
    if field(ep, "outcome") != "typed" { return true; }
    if typed_count(Some(ep)) as f64 >= REARM_TYPED_BOUND { return false; }
    let at = num(ep.get("closed_at")).filter(|v| *v != 0.0).or_else(|| num(ep.get("at"))).unwrap_or(0.0);
    at + fleetd_seats::wake::waiters::REARM_VERIFY_S <= now
}

pub fn drain_proven(owed: Option<&Value>, crow: &Value) -> Option<bool> {
    let Some(owed) = owed.filter(|o| truthy(Some(o))) else { return Some(true) };
    let pair = owed.as_array().filter(|a| a.len() == 2)?;
    if truthy(crow.get("undrained_unreadable")) { return None; }
    let ev = crow.get("undrained_evidence");
    let room = pair[0].as_str().unwrap_or("");
    let scanned = ev.and_then(|e| e.get("scanned")).and_then(Value::as_array);
    let bounded = ev.and_then(|e| e.get("bounded")).and_then(Value::as_object);
    if bounded.is_some_and(|b| b.contains_key(room)) { return None; }
    if !scanned.is_some_and(|sc| sc.iter().any(|r| r.as_str() == Some(room))) {
        let indexed = ev.and_then(|e| e.get("basis")).and_then(Value::as_str) == Some(crate::backlog_rooms::INDEX_BASIS);
        let estate = ev.and_then(|e| e.get("estate")).and_then(|e| e.get(0)).and_then(Value::as_str);
        let folded = ev.and_then(|e| e.get("unfolded")).is_some_and(|u| {
            u.get("rooms").and_then(Value::as_u64) == Some(0) && u.get("complete").and_then(Value::as_bool) == Some(true)
        });
        return (indexed && scanned.is_some() && estate == Some("complete") && folded).then_some(true);
    }
    let seen = ev.and_then(|e| e.get("seen")).and_then(Value::as_array);
    Some(!seen.is_some_and(|rows| rows.iter().any(|r| r.as_array().is_some_and(|r| r.len() == 2 && r[0] == pair[0] && r[1] == pair[1]))))
}

/// The alarm's row is still owed, but a whole census no longer counts it as fresh evidence (older than the seat's last
/// proven turn and its beacon's arm): it is ledger hygiene now, whatever newer row the seat also owes.
fn aged_out(owed: Option<&Value>, crow: &Value) -> bool {
    let Some(owed) = owed.filter(|o| truthy(Some(o))) else { return false };
    !truthy(crow.get("undrained_unreadable"))
        && drain_proven(Some(owed), crow) == Some(false)
        && crow.get("undrained_fresh_rows").and_then(Value::as_array).is_some_and(|fresh| !fresh.contains(owed))
}

pub fn observe(mut crow: Value, prior: Option<&Value>) -> Value {
    if prior.filter(|p| p.is_object()).is_some_and(|p| {
        field(p, "state") == "DEAF-IN-EFFECT"
            && field(&crow, "verdict") == "covered"
            && !truthy(crow.get("undrained_hygiene"))
            && !truthy(crow.get("undrained_asks_nothing"))
            && drain_proven(p.get("undrained_row"), &crow) != Some(true)
            && !aged_out(p.get("undrained_row"), &crow)
    }) {
        crow["verdict"] = json!("DEAF-IN-EFFECT");
        crow["why"] = json!("the alarm's exact row is not proven consumed; recovery held");
    }
    crow
}

pub fn rebucket(rep: &mut Map<String, Value>, new: &Value) {
    let seat = field(new, "seat").to_owned();
    let same = |row: &Value| field(row, "seat") == seat;
    for (key, list) in rep.iter_mut() {
        let named = key == "seats" || key == "unreachable" || BUCKETS.iter().any(|(_, b)| *b == key.as_str());
        let Some(rows) = list.as_array_mut().filter(|_| named) else { continue };
        if key == "seats" {
            for row in rows.iter_mut().filter(|r| same(r)) { *row = new.clone(); }
            continue;
        }
        rows.retain(|r| !same(r));
        if key == bucket(field(new, "verdict")) || (key == "unreachable" && unreachable(new)) {
            rows.push(new.clone());
        }
    }
}

/// One owed edge: (the roster key, the attendance written, the attendance before).
pub type Transition = (String, Value, Value);

#[derive(Debug, Default)]
pub struct Attended {
    pub written: Vec<String>,
    pub transitions: Vec<Transition>,
    pub error: Option<String>,
    pub census: Option<String>,
    /// Each seat's attendance image, by the census row's own seat name.
    pub images: BTreeMap<String, Value>,
}

#[derive(Debug, Default)]
pub struct Delivered {
    pub chat: bool,
    pub alarms: usize,
    pub delivered: Vec<String>,
    pub error: Option<String>,
}

/// The roster's attendance over one chat store.
pub struct Attendance {
    store: ChatStore,
    settings: Settings,
    off_clock: bool,
}

fn keys_of(seat: &str, rows: &Map<String, Value>) -> Option<String> {
    match crate::roster::canonical_keys(seat, rows).as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    }
}

impl Attendance {
    pub fn new(store: ChatStore, settings: Settings) -> Attendance { Attendance { store, settings, off_clock: false } }

    /// For a look off the pass's clock (one seat, asked by its dot): it reads and records, and is no sample toward
    /// `beacons.lead_after_samples`.
    pub fn off_clock(mut self) -> Attendance {
        self.off_clock = true;
        self
    }

    /// The re-arm typed to a deaf seat is under two passes old and nothing has proved it failed (a refused or ignored one
    /// has another outcome): its alarm waits, so a repair that works is told to nobody.
    fn under_repair(&self, att: &Value, now: f64) -> bool {
        let Some(ep) = att.get("repair").filter(|e| e.is_object()) else { return false };
        // An UNPROVEN sample restarts `since`; a DEAF one binds the repair to its own spell.
        let spell = match field(att, "state") { "DEAF" => ep.get("since") == att.get("since"), "UNPROVEN" => true, _ => false };
        spell && truthy(att.get("alarm")) && !truthy(att.get("pane")) && field(ep, "kind") == "rearm" && field(ep, "outcome") == "typed"
            && num(ep.get("closed_at")).is_some_and(|at| now - at < 2.0 * PASS_EVERY_S)
    }

    pub fn edge_lock(&self) -> Result<crate::store::RoomLockGuard, String> {
        self.store.named_lock(EDGE_LOCK).map_err(|e| format!("escalation lock: {e}"))
    }

    fn roster_lock(&self) -> Result<crate::store::RoomLockGuard, String> {
        self.store.named_lock(crate::nativejoin::ROSTER_LOCK).map_err(|e| format!("roster lock: {e}"))
    }

    fn read(&self) -> Result<Map<String, Value>, String> {
        match crate::roster::roster_checked(&self.store) {
            (_, true) => Err("roster is UNKNOWN".to_owned()),
            (rows, false) => Ok(rows),
        }
    }

    fn write(&self, rows: &Map<String, Value>) -> Result<(), String> {
        crate::roster::publish(&self.store, rows).map_err(|e| e.to_string())
    }

    pub fn attend(&self, rep: &mut Map<String, Value>, now: f64, fleet: bool) -> Attended {
        let mut out = Attended::default();
        if let Err(why) = self.attend_in(rep, now, fleet, &mut out) { out.error = Some(why); }
        out
    }

    fn attend_in(&self, rep: &mut Map<String, Value>, now: f64, fleet: bool, out: &mut Attended) -> Result<(), String> {
        let _edge = self.edge_lock()?;
        let _roster = self.roster_lock()?;
        let mut rows = self.read()?;
        let rolled: Vec<(Value, bool)> = [("seats", true), ("unrolled", false)]
            .into_iter()
            .flat_map(|(k, flag)| rep.get(k).and_then(Value::as_array).into_iter().flatten().map(move |r| (r.clone(), flag)))
            .collect();
        let after = LEAD_AFTER_SAMPLES;
        for (crow, is_rolled) in rolled {
            let Some(seat) = keys_of(field(&crow, "seat"), &rows) else { continue }; // never mint or choose an ambiguous identity
            let prior = att_of(&rows, &seat).cloned().unwrap_or_else(|| json!({}));
            let held = observe(crow.clone(), Some(&prior));
            let crow = if held != crow { rebucket(rep, &held); held } else { crow };
            let (word, prior_state) = (field(&crow, "verdict").to_owned(), field(&prior, "state").to_owned());
            let mut episode = or_null(&prior, "repair");
            if episode.is_object() && field(&episode, "kind") == "rearm" {
                if word == "covered" && !terminal(Some(&episode)) {
                    episode["outcome"] = json!("covered");
                    episode["closed_at"] = json!(now);
                    episode["detail"] = json!("the seat answers again: its beacon is live");
                } else if word != prior_state && NO_BEACON.contains(&word.as_str()) && NO_BEACON.contains(&prior_state.as_str())
                    && episode.get("since") == prior.get("since")
                {
                    episode["since"] = json!(now); // one re-arm spell across a turn's start or end
                }
            }
            // A BEACON READING UNKNOWN IS NOT A CHANGE: a proven-unreachable seat keeps its alarm through an UNPROVEN sample.
            let (is_edge, prior_alarm) = (edge(&crow), truthy(prior.get("alarm")));
            let alarm = is_edge || (word == "UNPROVEN" && prior_alarm);
            let one = i64::from(!self.off_clock);
            let samples = if alarm && prior_alarm { num(prior.get("samples")).unwrap_or(0.0) as i64 + one } else if alarm { one } else { 0 };
            // THE LEAD PAGE IS ITS OWN DELIVERY: a spell whose samples reach the threshold owes one more delivery, latched by
            // `lead_paged` until it ends; owed only on a PROVEN unreachable sample.
            let paged = truthy(prior.get("lead_paged")) && alarm && prior_alarm;
            let lead_due = alarm && is_edge && !paged && samples as f64 >= after;
            let since = if prior_state == word { prior.get("since").filter(|v| truthy(Some(v))).cloned().unwrap_or_else(|| json!(now)) } else { json!(now) };
            let undrained = if word == "DEAF-IN-EFFECT" {
                crow.get("undrained_row").filter(|o| truthy(Some(o))).or_else(|| crow.get("undrained_evidence").and_then(|e| e.get("oldest")).filter(|o| truthy(Some(o)))).cloned().unwrap_or_else(|| or_null(&prior, "undrained_row"))
            } else {
                Value::Null
            };
            let att = json!({
                "state": word, "at": now, "since": since, "seen": or_null(&crow, "seen"),
                "covered": if word == "covered" { json!(now) } else { or_null(&prior, "covered") },
                "standing": if truthy(crow.get("standing")) { json!(now) } else { or_null(&prior, "standing") },
                "alarm": alarm, "samples": samples, "waited": or_null(&crow, "waited"),
                "undrained_row": undrained, "alerted": or_null(&prior, "alerted"),
                "alarmed": truthy(prior.get("alarmed")), "repair": episode,
                "rearm": if word == "WAKING" { or_null(&crow, "rearm") } else { Value::Null },
                "why": or_null(&crow, "why"), "pane": truthy(crow.get("pane_woken")),
                "lead_paged": paged, "lead_due": lead_due,
            });
            if let Some(row) = rows.get_mut(&seat).and_then(Value::as_object_mut) {
                row.insert("attendance".into(), att.clone());
            }
            // The census row carries the count too, so the poster asks over the whole alarm set, not only the batch.
            let crow_seat = field(&crow, "seat");
            for list in ["seats", "unrolled"] {
                for r in rep.get_mut(list).and_then(Value::as_array_mut).into_iter().flatten().filter(|r| field(r, "seat") == crow_seat) {
                    r["samples"] = json!(samples);
                }
            }
            out.written.push(seat.clone());
            out.images.insert(crow_seat.to_owned(), att.clone());
            if is_rolled && (alarm != truthy(att.get("alarmed")) || lead_due) {
                out.transitions.push((seat, att, prior));
            }
        }
        if !out.written.is_empty() { self.write(&rows)?; }
        if fleet {
            let seats: Vec<Value> = rep.get("seats").and_then(Value::as_array).into_iter().flatten().map(|r| {
                let live = r.get("live").and_then(Value::as_array).map_or(0, Vec::len);
                json!({"seat": field(r, "seat"), "verdict": field(r, "verdict"), "live": live > 0, "beacons": live})
            }).collect();
            let doc = json!({"at": now, "live_probe": truthy(rep.get("live_probe")), "agent_probe": truthy(rep.get("agent_probe")),
                             "cardinality": rep.get("cardinality").cloned().unwrap_or(Value::Null), "seats": seats});
            let path = self.store.chat_dir.join(".roster.json.census.json");
            if let Err(e) = serde_json::to_vec(&doc).map_err(|e| e.to_string()).and_then(|b| atomic_write(&path, &b).map_err(|e| e.to_string())) {
                out.census = Some(e);
            }
        }
        Ok(())
    }

    pub fn pending(&self, transitions: &[Transition]) -> Result<Vec<Transition>, String> {
        let _roster = self.roster_lock()?;
        let rows = self.read()?;
        let mut out = Vec::new();
        for (seat, expected, prior) in transitions {
            let Some(key) = keys_of(seat, &rows) else { continue };
            let Some(att) = att_of(&rows, &key) else { continue };
            if ["state", "alarm", "since"].iter().any(|k| att.get(*k) != expected.get(*k)) { continue; }
            if truthy(att.get("alarmed")) != truthy(att.get("alarm")) || (truthy(att.get("alarm")) && truthy(att.get("lead_due"))) {
                out.push((key, att.clone(), prior.clone()));
            }
        }
        Ok(out)
    }

    pub fn deliver(&self, transitions: &[Transition], poster: impl FnOnce(&[Transition]) -> bool) -> Delivered {
        let mut out = Delivered { chat: true, ..Delivered::default() };
        let run = || -> Result<(usize, Vec<String>), String> {
            let _edge = self.edge_lock()?;
            let mut fresh = self.pending(transitions)?;
            let now = fleetd_infra::time::now_epoch();
            fresh.retain(|t| !self.under_repair(&t.1, now)); // unacknowledged, so still owed to a later pass
            let alarms = fresh.iter().filter(|t| truthy(t.1.get("alarm"))).count();
            if fresh.is_empty() { return Ok((alarms, Vec::new())); }
            if !poster(&fresh) { return Err("chat delivery returned no receipt".to_owned()); }
            self.acknowledge(&fresh)?;
            Ok((alarms, fresh.into_iter().map(|t| t.0).collect()))
        };
        match run() {
            Ok((alarms, delivered)) => (out.alarms, out.delivered) = (alarms, delivered),
            Err(why) => (out.chat, out.error) = (false, Some(why)),
        }
        out
    }

    pub fn acknowledge(&self, transitions: &[Transition]) -> Result<(), String> {
        let _roster = self.roster_lock()?;
        let mut rows = self.read()?;
        for (seat, expected, _) in transitions {
            let Some(current) = att_mut(&mut rows, seat).filter(|c| ["at", "since", "state", "alarm"].iter().all(|k| c.get(*k) == expected.get(*k))) else {
                return Err("attendance changed during alert delivery; edge remains owed".to_owned());
            };
            current["alerted"] = or_null(expected, "state");
            current["alarmed"] = json!(truthy(expected.get("alarm")));
            if truthy(expected.get("lead_due")) {
                current["lead_paged"] = json!(true);
                current["lead_due"] = json!(false);
            }
        }
        if !transitions.is_empty() { self.write(&rows)?; }
        Ok(())
    }

    pub fn install(&self, seat: &str, expected: Option<&Value>, now: f64, kind: Option<&str>, states: Option<&[&str]>) -> Option<String> {
        let _roster = self.roster_lock().ok()?;
        let mut rows = self.read().ok()?;
        let key = keys_of(seat, &rows)?;
        let att = att_mut(&mut rows, &key)?;
        if expected.is_some_and(|e| att.get("since") != e.get("since"))
            || states.is_some_and(|s| !s.contains(&field(att, "state")))
            || !repair_due(att, now, &self.settings)
        {
            return None;
        }
        let prior = att.get("repair").cloned();
        let same = prior.as_ref().is_some_and(|p| p.is_object() && p.get("since") == att.get("since"));
        let number = if same {
            prior.as_ref().and_then(|p| p.get("attempt")).and_then(Value::as_str)
                .and_then(|s| s.rsplit('#').next()).and_then(|n| n.parse::<i64>().ok()).map_or(2, |n| n + 1)
        } else { 1 };
        let since = or_null(att, "since");
        let attempt = format!("{}#{number}", match &since { Value::String(s) => s.clone(), other => py_num(other) });
        let mut ep = json!({"at": now, "since": since, "attempt": attempt, "born": now, "outcome": "wake", "detail": "",
                            "typed_count": if same { typed_count(prior.as_ref()) } else { 0 }});
        if let Some(kind) = kind { ep["kind"] = json!(kind); }
        att["repair"] = ep;
        self.write(&rows).ok()?;
        Some(attempt)
    }

    pub fn settle(&self, seat: &str, outcome: &str, attempt: &str, detail: &str, now: f64) -> bool {
        let Ok(_roster) = self.roster_lock() else { return false };
        let Ok(mut rows) = self.read() else { return false };
        let Some(key) = keys_of(seat, &rows) else { return false };
        let Some(att) = att_mut(&mut rows, &key) else { return false };
        let since = att.get("since").cloned();
        let Some(ep) = att.get_mut("repair").filter(|e| e.is_object()) else { return false };
        if ep.get("since").cloned() != since || attempt.is_empty() || field(ep, "attempt") != attempt { return false; }
        let (kind, cur) = (field(ep, "kind"), field(ep, "outcome"));
        if (is_terminal(kind, cur) && !is_terminal(kind, outcome)) || (matches!(cur, "covered" | "drained") && outcome == "ignored") {
            return false;
        }
        if cur == outcome { return true; } // an actuator receipt is idempotent; replay cannot spend the typed bound twice
        if outcome == "typed" && kind == "rearm" { ep["typed_count"] = json!(typed_count(Some(ep)) + 1); }
        ep["outcome"] = json!(outcome);
        if !detail.is_empty() { ep["detail"] = json!(detail); }
        ep["closed_at"] = json!(now);
        self.write(&rows).is_ok()
    }

    pub fn path(&self) -> std::path::PathBuf { self.store.chat_dir.join(".roster.json") }
}

/// Python's `str()` of a JSON number (`1800000000.0`, `5`).
fn py_num(v: &Value) -> String {
    match v {
        Value::Number(n) if n.is_f64() => {
            let f = n.as_f64().unwrap_or(0.0);
            if f.fract() == 0.0 && f.abs() < 1e16 { format!("{f:.1}") } else { format!("{f}") }
        }
        other => other.to_string(),
    }
}