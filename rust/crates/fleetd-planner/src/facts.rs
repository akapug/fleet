//! The facts the kept TS rules read about capacity (rules/subagent_cap.ts, lead_hand.ts, plan_pace.ts): each door fact is a rendering of the one resolver's door (`capacity::Inputs::door`), and each `planpace.*` fact is the plan-pace reading (`pace`) or a text over it; all are served from the resident's held reading (`resident::Resident::fact`).
//!
//! Each object answer also carries `age_s`: how long ago the held reading was taken.

use crate::capacity::Inputs;
use crate::reading::{homed_pools, refill_waste};
use serde_json::{json, Value};

/// The names this duty answers for the rule host.
pub const NAMES: [&str; 14] = [
    "subagent_cap.qualification",
    "subagent_cap.limit",
    "familylanes.share",
    CENSUS,
    PACE,
    READING,
    LINE,
    SUMMARY,
    TOKENS,
    ERROR_PRESSURE,
    READ,
    CAPACITY_LINE,
    SEAT_RECORD,
    HOMED_WASTE,
];

pub const READ: &str = "capacity.read";
pub const CAPACITY_LINE: &str = "capacity.line";
pub const SEAT_RECORD: &str = "capacity.seat_record";
/// `homed.waste(seat, reading)`: the waste clause for a lead whose own homed project's pool strands room at its refill
/// (`reading::homed_pools`, `refill_waste`, `waste_lanes`), or null. Args: `{seat, reading, settings: {homed_pools,
/// refill_waste_pct, per_lane_pct_h}}`; `project` is the seat's own record's project.
pub const HOMED_WASTE: &str = "homed.waste";

pub(crate) fn capacity_note_read(mut reading: Value) -> Value {
    let wall = crate::reading::wall(&reading);
    let Some(fields) = reading.as_object_mut() else { return reading };
    fields.retain(|key, _| matches!(key.as_str(), "seat" | "at" | "running" | "limit" | "limit_why" | "limit_bound" | "family_lanes" | "mode" | "seats_room"));
    if let Some(room) = fields.get_mut("seats_room").and_then(Value::as_object_mut) {
        room.retain(|key, _| key == "seats");
        if let Some(rows) = room.get_mut("seats").and_then(Value::as_array_mut) {
            for row in rows.iter_mut().filter_map(Value::as_object_mut) {
                row.retain(|key, _| matches!(key.as_str(), "name" | "project" | "family" | "family_word" | "room" | "live"));
            }
        }
    }
    fields.insert("wall".into(), json!(wall));
    reading
}

pub const PACE: &str = "planpace.pace";
pub const READING: &str = "planpace.reading";
pub const LINE: &str = "planpace.line";
pub const SUMMARY: &str = "planpace.summary";
pub const TOKENS: &str = "planpace.tokens";
pub const ERROR_PRESSURE: &str = "planpace.error_pressure";

/// The live census (`census::Census::live`): `{live, why, parts}` for the calling session, read at the call, never aged.
pub const CENSUS: &str = "subagents.live";

/// One fact for `seat` over `inputs`, or None for a name this duty does not serve.
pub fn fact(inputs: &Inputs, name: &str, seat: &str) -> Option<Value> {
    Some(match name {
        "subagent_cap.qualification" => match inputs.spawn_door(seat) {
            Ok(door) => {
                let cap = if door.measured() { door.cap.json() } else { Value::Null };
                json!({"cap": cap, "evidence": door.evidence})
            }
            Err(raised) => raised.json(),
        },
        "subagent_cap.limit" => match inputs.spawn_limit(seat) {
            Ok(cap) => json!({"limit": cap.limit.json(), "source": cap.source}),
            Err(raised) => raised.json(),
        },
        "familylanes.share" => inputs
            .share(seat)
            .map_or(Value::Null, |s| json!([s.lanes, s.source])),
        HOMED_WASTE => inputs.register.as_ref().ok().and_then(|r| r.get(seat))
            .and_then(|x| homed_waste(x, None, &[])).map_or(Value::Null, Value::String),
        _ => return None,
    })
}

/// `homed.waste`: the clause naming a homed project's own pool lane budget when that pool's dated walk strands more
/// than `capacity.mode.refill_waste_pct` of its capacity at its soonest refill; null otherwise. `seat` is the seat's
/// register entry (its record names the project), `args` the settings the rule passes: `{reading?, homed_pools?,
/// refill_waste_pct?, per_lane_pct_h?, now?}`, `rooms` the pool rows the reading carries. A project with no homed pool,
/// an unread walk, a passed refill or no measured lane rate says nothing. `room_rows` are the record's rows
/// (`pools::Pool::room`, each carrying its walk and the `homed`/`project` the producer stamped) when the caller has them
/// without a reading, which is the path the live fact takes.
pub fn homed_waste(seat: &crate::capacity::Seat, args: Option<&Value>, room_rows: &[Value]) -> Option<String> {
    let seat_rec = seat.record.clone()?;
    let project = seat_rec["project"].as_str().filter(|p| !p.is_empty())?;
    let arg = |k: &str| args.and_then(|a| a.get(k)).cloned();
    let stated: std::collections::BTreeMap<String, String> = arg("homed_pools").and_then(|v| v.as_object().cloned())
        .unwrap_or_default().into_iter().filter_map(|(k, v)| Some((k, v.as_str()?.to_owned()))).collect();
    let reading = arg("reading").unwrap_or(Value::Null);
    let share = arg("refill_waste_pct").and_then(|v| v.as_f64()).unwrap_or(10.0);
    let rate = arg("per_lane_pct_h").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let now = arg("now").and_then(|v| v.as_f64())
        .unwrap_or_else(|| fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0));
    // The rows the reading carries (its `pools.rooms`), else the record's own rows.
    let carried: Vec<Value> = reading["pools"]["rooms"].as_array().cloned().unwrap_or_else(|| room_rows.to_vec());
    // A seat spends its family's pool only through a model of its family: a Claude pool is never a savant seat's to
    // spend, however much room the spawn guard offers it (the cross-family leak demo-gemini's read named).
    let own_family = reading["family_lanes"]["family"].as_str().filter(|f| !f.is_empty());
    let carried: Vec<Value> = carried.into_iter().filter(|r| match own_family {
        Some(f) => r["family"].as_str().is_none_or(|rf| rf == f),
        None => true,
    }).collect();
    // A row is the project's own pool when the settings home it there (by pool name) or the producer stamped it homed to it.
    let homed: std::collections::BTreeMap<String, String> = carried.iter().filter_map(|r| {
        let name = r["name"].as_str()?;
        let project = stated.get(name).cloned()
            .or_else(|| (r["homed"] == true).then(|| r["project"].as_str().map(str::to_owned)).flatten())?;
        Some((name.to_owned(), project))
    }).collect();
    for (name, room) in homed_pools(&json!({"pools": {"rooms": carried}}), &homed, Some(project)) {
        let cap = room["capacity_pct"].as_f64();
        let Some((points, at, who)) = refill_waste(room) else { continue };
        if cap.is_some_and(|c| c > 0.0) && 100.0 * points / cap.unwrap_or(100.0) <= share { continue; }
        let Some(more) = crate::reading::waste_lanes(points, at, now, cap, Some(rate)) else { continue };
        return Some(format!(
            "own pool: {more} lane{} at your project's homed pool {name}, {points:.0}% would waste at {who}'s refill in {:.1}h (past \
             capacity.mode.refill_waste_pct {share}); this project's codex seat stays at advisor/QC width: \
             work-moves-down-the-tier-list, applied per project",
            if more == 1 { "" } else { "s" }, (at - now) / 3600.0));
    }
    None
}

/// `value` with the held reading's age, where it is an object (a share's list and a null carry none).
pub fn aged(mut value: Value, age_s: f64) -> Value {
    if let Value::Object(m) = &mut value {
        m.insert("age_s".into(), json!(age_s.max(0.0)));
    }
    value
}
