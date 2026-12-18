//! `idleseat` — a seat Listening with zero claimed rows, and whether it is free build capacity.

use serde_json::{Map, Value};

/// The role a row prints: the recorded word, or `UNKNOWN` when it did not read.
pub fn role_word(role: Option<&Value>) -> String {
    role.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
        .unwrap_or_else(|| "UNKNOWN".to_owned())
}

/// A RECORDED role that is not `worker`: a lead, or any other declared role.
pub fn not_a_build_slot(role: Option<&Value>) -> bool {
    role.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        .is_some_and(|r| !r.eq_ignore_ascii_case("worker"))
}

/// Whether a seat with this role is free build capacity: anything the wake would wake, i.e. not a RECORDED non-worker.
pub fn build_slot(role: Option<&Value>) -> bool {
    !not_a_build_slot(role)
}

/// One folded seat's idle reading.
#[derive(Debug, Clone, PartialEq)]
pub struct IdleRow {
    pub since: f64,
    pub at: f64,
    pub fresh_s: Option<f64>,
    pub role: Option<Value>,
    pub rows: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Listing {
    /// `(seat, row)` Listening and empty and free build capacity.
    pub slots: Vec<(String, IdleRow)>,
    /// `(seat, row)` Listening and empty but NOT build capacity.
    pub others: Vec<(String, IdleRow)>,
    /// `(seat, row)` whose reading stopped arriving.
    pub stale: Vec<(String, IdleRow)>,
    /// `(seat, row)` whose reading age cannot be bounded.
    pub unknown_age: Vec<(String, IdleRow)>,
}

pub fn bucket(rows: &[(String, IdleRow)], now: f64) -> Listing {
    let mut out = Listing::default();
    for (seat, r) in rows {
        match r.fresh_s {
            None => out.unknown_age.push((seat.clone(), r.clone())),
            Some(w) if now - r.at < w => {
                if build_slot(r.role.as_ref()) {
                    out.slots.push((seat.clone(), r.clone()));
                } else {
                    out.others.push((seat.clone(), r.clone()));
                }
            }
            Some(_) => out.stale.push((seat.clone(), r.clone())),
        }
    }
    out
}

pub fn render(listing: &Listing, stamp: &dyn Fn(f64) -> String) -> Vec<String> {
    let mut out = Vec::new();
    let row = |seat: &str, r: &IdleRow| {
        let tail = if r.rows.is_empty() { String::new() } else { format!(": {}", r.rows.join(", ")) };
        format!("  {:<20} {:<8} empty since {}, {} unclaimed row(s){}", seat, role_word(r.role.as_ref()), stamp(r.since), r.rows.len(), tail)
    };
    if !listing.slots.is_empty() {
        out.push(format!("idle-seat: {} seat(s) Listening and empty and free build capacity", listing.slots.len()));
        out.extend(listing.slots.iter().map(|(s, r)| row(s, r)));
    }
    if !listing.others.is_empty() {
        out.push(format!(
            "idle-seat: {} seat(s) Listening and empty but NOT build capacity (a lead routes work; it is not a build slot)",
            listing.others.len()
        ));
        out.extend(listing.others.iter().map(|(s, r)| row(s, r)));
    }
    if listing.slots.is_empty() && listing.others.is_empty() {
        out.push("idle-seat: no seat reads Listening with zero claimed rows".to_owned());
    }
    if !listing.stale.is_empty() {
        out.push(format!("idle-seat: {} seat(s) whose reading stopped arriving (not a current reading)", listing.stale.len()));
        out.extend(listing.stale.iter().map(|(s, r)| {
            format!("  {:<20} {:<8} last read {}, {} unclaimed row(s) then", s, role_word(r.role.as_ref()), stamp(r.at), r.rows.len())
        }));
    }
    if !listing.unknown_age.is_empty() {
        out.push(format!("idle-seat: {} seat(s) whose reading age is unknown (folded before the window rode the event)", listing.unknown_age.len()));
        out.extend(listing.unknown_age.iter().map(|(s, r)| {
            format!("  {:<20} {:<8} empty since {}, age unknown", s, role_word(r.role.as_ref()), stamp(r.since))
        }));
    }
    out
}

pub fn apply(state: &mut Map<String, Value>, ev: &Value) {
    let Some(seat) = ev.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return };
    let idle = ev.get("idle").and_then(Value::as_bool).unwrap_or(true);
    if !idle {
        state.remove(seat);
        return;
    }
    let at = ev.get("at").and_then(Value::as_f64).unwrap_or(0.0);
    let since = state.get(seat).and_then(|p| p.get("since")).and_then(Value::as_f64).unwrap_or(at);
    state.insert(
        seat.to_owned(),
        serde_json::json!({
            "since": since,
            "at": at,
            "rows": ev.get("rows").cloned().unwrap_or_else(|| serde_json::json!([])),
            "role": ev.get("role").cloned().unwrap_or(Value::Null),
            "fresh_s": ev.get("fresh_s").cloned().unwrap_or(Value::Null),
        }),
    );
}
