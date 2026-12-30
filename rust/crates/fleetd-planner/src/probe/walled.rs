
use crate::capacity::{Inputs, Limit};
use crate::words::State;
use serde_json::{json, Map, Value};
use std::path::Path;

const HOUR_S: f64 = 3600.0;
const DAY_S: f64 = 24.0 * HOUR_S;
/// A ceiling ends this long after the step or wall it rests on: a day, and an hour for the pass that gives the place back
/// to do it before the ceiling ends by itself. Its end less this is thereby when a step was written (the hour between two
/// steps runs from there), or the wall a later pass is waiting out.
const HOLD_S: f64 = DAY_S + HOUR_S;
/// The longest wait an hourly meter states, with the skew of a page's own clock.
const HOURLY_MAX_S: f64 = HOUR_S + 300.0;
/// Fewer minutes of the walled hour than this on the ledger, and how many ran is not known.
const SAMPLES_MIN: usize = 10;

/// One seat's verdict, shaped as the probe's ceiling writer takes it: the rule with its target, and while it holds, the
/// ceiling's count and end.
pub(super) type Look = (Value, &'static str, Option<f64>, String);

/// The seat's own newest wall, when it is its hourly meter's.
fn hourly(entry: &Map<String, Value>) -> Option<f64> {
    let (since, until) = (entry.get("since")?.as_f64()?, entry.get("until")?.as_f64()?);
    let own = entry.get("source").and_then(Value::as_str) == Some("its pane");
    let meter = entry.get("reading").and_then(Value::as_str).is_some_and(|r| r.contains(crate::moneyread::DEVIN_FREE_REFUSAL));
    (own && meter && until > since && until - since <= HOURLY_MAX_S).then_some(since)
}

/// Every seat an hourly wall or this rule's own ceiling names, each judged.
pub(super) fn looks(rule: &Value, inputs: &Inputs, root: &Path, s: &crate::settings::Settings, now: f64) -> Vec<Look> {
    let premise = format!("{}{}", super::PREMISE, rule["name"].as_str().unwrap_or_default());
    let record = fleetd_seats::walldoor::Door::new(root).held_shared();
    let mut seats: std::collections::BTreeSet<&str> = inputs.ceilings.iter()
        .filter(|(_, w)| w.premise.as_deref() == Some(premise.as_str())).map(|(n, _)| n.as_str()).collect();
    if let Some(record) = &record {
        seats.extend(record.iter().filter(|(_, e)| e.as_object().and_then(hourly).is_some()).map(|(n, _)| n.as_str()));
    }
    if seats.is_empty() {
        return Vec::new();
    }
    let ran = crate::reading::lane_capacity_samples(root, s, now).ok().map(|(_, seats)| seats);
    seats.into_iter().map(|seat| {
        let mine = inputs.ceilings.get(seat).filter(|w| w.premise.as_deref() == Some(premise.as_str()));
        // The ceiling that stands: its count, when it was written, and whether it still binds.
        let held = mine.and_then(|w| Some((w.cap?, w.ends? - HOLD_S, w.state != State::Expired)));
        let entry = record.as_ref().map(|r| r.get(seat).and_then(Value::as_object));
        let look = |verdict: &'static str, measured: Option<f64>, detail: String, cap: Option<(i64, String)>| {
            let mut r = rule.clone();
            r["target"] = json!(seat);
            if let Some((cap, until)) = cap {
                (r["cap"], r["until"]) = (json!(cap), json!(until));
            }
            (r, verdict, measured, detail)
        };
        let ends = |at: f64| crate::clock::instant(at + HOLD_S);
        let keep = |why: &str| match (held, mine.and_then(|w| w.valid_until.clone())) {
            (Some((cap, ..)), Some(until)) => look("holds", None, format!("{why}: its ceiling stands"), Some((cap, until))),
            _ => look("unknown", None, why.to_owned(), None),
        };
        if inputs.words.get(seat).is_some_and(|w| w.standing().is_some() && w.valid_until.is_some()) {
            return look("clear", None, "its own width word has an end, and stays".into(), None);
        }
        let Some(entry) = entry else { return keep("the wall record does not read") };
        let base = match inputs.cap_before_ceilings(seat) {
            Ok(Limit::Lanes(n)) => n as i64,
            _ => return keep("its width does not read"),
        };
        // A new wall of its hourly meter, an hour or more after the last step.
        let wall = entry.and_then(hourly)
            .filter(|since| now - since < HOUR_S && held.is_none_or(|(_, at, _)| *since >= at + HOUR_S));
        if let Some(since) = wall {
            let hour: Vec<f64> = ran.as_ref().and_then(|r| r.get(seat)).into_iter().flatten()
                .filter(|(at, _)| *at > since - HOUR_S && *at <= since).map(|(_, n)| *n).collect();
            // The meter is spent by helpers over the whole hour, so the hour's mean is how many were too many.
            let n = (hour.len() >= SAMPLES_MIN).then(|| (hour.iter().sum::<f64>() / hour.len() as f64).round() as i64);
            let width = held.filter(|h| h.2).map_or(base, |h| h.0.min(base));
            if let Some(n) = n.filter(|n| *n >= 2) {
                let to = (n - 1).max(width - 1).max(1);
                if to < width {
                    let detail = format!("its hourly meter walled it with {n} helpers: {width} to {to}");
                    return look("holds", Some(n as f64), detail, Some((to, ends(now))));
                }
            }
        }
        let Some((cap, at, _)) = held else { return look("clear", None, "no new hourly wall that lowers it".into(), None) };
        if now < at + DAY_S {
            return keep("a step less than a day old");
        }
        let walled = entry.and_then(hourly).filter(|since| now - since < DAY_S);
        match walled {
            Some(since) => look("holds", None, "walled within the last day: no place back yet".into(), Some((cap, ends(since)))),
            None if cap + 1 < base => look("holds", None, format!("a day without a wall: {cap} to {}", cap + 1), Some((cap + 1, ends(now)))),
            None => look("clear", None, "a day without a wall: its width is its own again".into(), None),
        }
    }).collect()
}
