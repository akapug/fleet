//! The facts the kept TS rules read about capacity (rules/subagent_cap.ts, lead_hand.ts, plan_pace.ts): each door fact is
//! a rendering of the one resolver's door (`capacity::Inputs::door`), and each `planpace.*` fact is the plan-pace reading
//! (`pace`) or a text over it; all are served from the resident's held reading (`resident::Resident::fact`). Shapes are gen3's (rust/crates/fleetd-rulehost/src/subagent_cap_facts.rs over
//! fleetd/hooks/rungs/subagent_cap.py):
//! - `subagent_cap.qualification`: `{cap, evidence: {qualified, qualification: {basis, why, ...}, ...}}`, or `{raised, text}`;
//! - `subagent_cap.limit`: `{limit, source}` (`limit` null for uncapped), or `{raised, text}`;
//! - `familylanes.share`: `[lanes, source]`, or null.
//!
//! Each object answer also carries `age_s`: how long ago the held reading was taken.

use crate::capacity::Inputs;
use serde_json::{json, Value};

/// The names this duty answers for the rule host.
pub const NAMES: [&str; 13] = [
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
];

/// gen3 `capacity.read(seat, payload)`, `capacity.line(reading, spawning=True)` and the seat's register record
/// (`reading::read`, `reading::line`): the spawn door's capacity reading, read by rules/capacity_note.ts.
pub const READ: &str = "capacity.read";
pub const CAPACITY_LINE: &str = "capacity.line";
pub const SEAT_RECORD: &str = "capacity.seat_record";

/// Project only the hosted answer (gen3 a6877aecf2). Pools and full seat rows can exceed the host's 64 KiB cap.
/// Gen5 derives the wall from `own`; keep the resulting text, not the pools that explain it.
pub(crate) fn capacity_note_read(mut reading: Value) -> Value {
    let wall = crate::reading::wall(&reading);
    let Some(fields) = reading.as_object_mut() else { return reading };
    fields.retain(|key, _| matches!(key.as_str(), "seat" | "at" | "running" | "limit" | "limit_why" | "family_lanes" | "mode" | "seats_room"));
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

/// gen3 `planpace.pace(seat)`: the seat's fair-share entry while it is paced, else null.
pub const PACE: &str = "planpace.pace";
/// gen3 `planpace.reading(seat)`: the reading of the seat's key and family.
pub const READING: &str = "planpace.reading";
/// gen3 `planpace.line(reading)`, `summary(reading)`, `_tokens(reading)` and `error_pressure(own, tokens)`: texts and a
/// judgement over a reading the rule passes back.
pub const LINE: &str = "planpace.line";
pub const SUMMARY: &str = "planpace.summary";
pub const TOKENS: &str = "planpace.tokens";
pub const ERROR_PRESSURE: &str = "planpace.error_pressure";

/// The live census (`census::Census::live`): `{live, why, parts}` for the calling session, read at the call, never aged.
pub const CENSUS: &str = "subagents.live";

/// One fact for `seat` over `inputs`, or None for a name this duty does not serve.
pub fn fact(inputs: &Inputs, name: &str, seat: &str) -> Option<Value> {
    Some(match name {
        "subagent_cap.qualification" => match inputs.door(seat) {
            Ok(door) => {
                let cap = if door.measured() { door.cap.json() } else { Value::Null };
                json!({"cap": cap, "evidence": door.evidence})
            }
            Err(raised) => raised.json(),
        },
        "subagent_cap.limit" => match inputs.limit(seat) {
            Ok(cap) => json!({"limit": cap.limit.json(), "source": cap.source}),
            Err(raised) => raised.json(),
        },
        "familylanes.share" => inputs
            .share(seat)
            .map_or(Value::Null, |s| json!([s.lanes, s.source])),
        _ => return None,
    })
}

/// `value` with the held reading's age, where it is an object (a share's list and a null carry none).
pub fn aged(mut value: Value, age_s: f64) -> Value {
    if let Value::Object(m) = &mut value {
        m.insert("age_s".into(), json!(age_s.max(0.0)));
    }
    value
}
