//! `idleseat` — a seat Listening with zero claimed rows, and whether it is free build capacity.
//!
//! gen3 `fleetd/bones/idleseat.py` (589 lines): the `seat.idle` fold (`init`/`apply`), `query` (the listing), the latch,
//! the `idle-seat-wake` subscription and its remedy. This module ports the RULE the listing turns on — `_role_word`,
//! `_build_slot`, `_not_a_build_slot` (`idleseat.py:108-124`) — and the query's four buckets, because that rule is what
//! `blackbox/05-bones-timers/gen3-hotfix-ba4d0c0d6dcc-idle-seat-unrecorded-role.json` measures. The tick that produces
//! rows and the wake remedy stay on their own ledger rows (`timer:kernel:tick:idle-seat`, `timer:kernel:remedy:idle-seat-wake`).
//!
//! THE CURE THIS CARRIES (gen3 `idleseat.py:113-124`, the 12-03 row): a LEAD ROUTES WORK; IT IS NOT A BUILD SLOT. The
//! listing named a project's lead "Listening and empty, 0 unclaimed row(s)" while `seat where` said `role lead`, inviting
//! another seat to hand the lead a build row. But the opposite mistake was worse: a seat with **no recorded role** was
//! listed as "not counted" while the wake WOULD have taken it, so a reader trusted the list and left real capacity idle.
//! An unrecorded role is not a known non-worker, so it IS build capacity — and the row still prints `UNKNOWN`, because a
//! label is not a guess.
//!
//! A ROW IS ONLY A READING WHILE ITS READING KEEPS ARRIVING (gen3 `idleseat.py:130-146`): the fold holds the last
//! `seat.idle` it heard, and nothing removes a row when the tick stops. Printed unbounded, a lapsed row is a claim about
//! now that nobody measured — on 11-22 the listing named a seat "empty since 05:57Z" while `seat where` read `Working`
//! in the same minute. The wake path already bounded this at `look_s * 3`; the query uses the same bar, carried on the
//! row as `fresh_s`. A row with no `fresh_s` is reported as age-unknown, never as current.

use serde_json::{Map, Value};

/// The role a row prints: the recorded word, or `UNKNOWN` when it did not read. Never a guess (gen3 `_role_word`).
pub fn role_word(role: Option<&Value>) -> String {
    role.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
        .unwrap_or_else(|| "UNKNOWN".to_owned())
}

/// A RECORDED role that is not `worker`: a lead, or any other declared role. An unrecorded role is NOT a known
/// non-worker, so it is not excluded by this test (gen3 `_not_a_build_slot`).
pub fn not_a_build_slot(role: Option<&Value>) -> bool {
    role.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        .is_some_and(|r| !r.eq_ignore_ascii_case("worker"))
}

/// Whether a seat with this role is free build capacity: anything the wake would wake, i.e. not a RECORDED non-worker.
/// An unrecorded role IS a build slot, exactly as the wake takes it — while still printing `UNKNOWN` (gen3 `_build_slot`).
pub fn build_slot(role: Option<&Value>) -> bool {
    !not_a_build_slot(role)
}

/// One folded seat's idle reading.
#[derive(Debug, Clone, PartialEq)]
pub struct IdleRow {
    /// The instant its empty stretch began (gen3 `since`).
    pub since: f64,
    /// When the reading last arrived (gen3 `at`).
    pub at: f64,
    /// The window the reading is good for, when the event carried one (gen3 `fresh_s`).
    pub fresh_s: Option<f64>,
    /// The recorded role, as the fold carried it (gen3 `role`).
    pub role: Option<Value>,
    /// The unclaimed rows it held (gen3 `rows`).
    pub rows: Vec<String>,
}

/// The query's answer: the line groups gen3 prints, in its own order.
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

/// The four buckets `now` puts each row in (gen3 `query`'s split, `idleseat.py:155-165`): a row with no `fresh_s`
/// cannot be bounded and lands in `unknown_age`; a row inside its window is live; a row past it is stale.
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

/// The listing's lines, in gen3's own order and words (gen3 `query`, `idleseat.py:167-190`).
///
/// `stamp` renders an instant the way the caller's clock prints it (gen3 `clock_day_hm`), so this module needs no time
/// formatting of its own and a tooth can pin the text.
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

/// The `seat.idle` fold (gen3 `idleseat.py:59-88`): fold one event into the state map. A seat becomes idle at its
/// event's `at`; a later idle event keeps the instant its stretch BEGAN, so a second look does not restart the clock;
/// a non-idle event removes the row.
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
