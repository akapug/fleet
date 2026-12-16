//! Closed land custody grammar for the push-tests fix door (gen3 `44c48ccb1b6d`:
//! `land/custody.py` `check`, `rust/crates/fleetd-land/src/custody.rs` `check_fix_door`,
//! `client/internal/seatkey/landcost.go` `landCost.valid`).

use serde_json::{json, Value};

/// The closed fix-door field set: every key the writer emits, plus `audits_skipped` kept for rows
/// that carry it, and `could_not` (the named ids the door could not run, gen3 `44c48ccb1b6d`).
pub const FIX_DOOR_FIELDS: [&str; 9] = [
    "requested_ids",
    "ids",
    "gone",
    "touched",
    "audits_reported",
    "audits_skipped",
    "still",
    "reported",
    "could_not",
];

/// Refusal message emitted when a `fix_door` custody record violates the closed grammar.
pub const INVALID_FIX_DOOR_REASON: &str = "invalid land fix-door metadata";

/// Canonical fix-door metadata emitted by the push-tests fix door writer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FixDoorRecord {
    pub requested_ids: Vec<String>,
    pub ids: Vec<String>,
    pub gone: Vec<String>,
    pub touched: Vec<String>,
    pub audits_reported: Vec<String>,
    pub audits_skipped: Vec<String>,
    pub still: Vec<String>,
    pub reported: Vec<String>,
    pub could_not: Vec<String>,
}

impl FixDoorRecord {
    /// Emit this record as a JSON object keyed strictly by [`FIX_DOOR_FIELDS`].
    pub fn to_value(&self) -> Value {
        json!({
            "requested_ids": self.requested_ids,
            "ids": self.ids,
            "gone": self.gone,
            "touched": self.touched,
            "audits_reported": self.audits_reported,
            "audits_skipped": self.audits_skipped,
            "still": self.still,
            "reported": self.reported,
            "could_not": self.could_not,
        })
    }
}

/// Validate a `push.cost.fix_door` JSON value against the closed [`FIX_DOOR_FIELDS`] grammar.
pub fn check_fix_door(value: &Value) -> Result<(), String> {
    let Some(map) = value.as_object() else {
        return Err(INVALID_FIX_DOOR_REASON.to_owned());
    };
    for (key, items) in map {
        if !FIX_DOOR_FIELDS.contains(&key.as_str()) {
            return Err(INVALID_FIX_DOOR_REASON.to_owned());
        }
        let Some(list) = items.as_array() else {
            return Err(INVALID_FIX_DOOR_REASON.to_owned());
        };
        if list.iter().any(|x| !x.is_string()) {
            return Err(INVALID_FIX_DOOR_REASON.to_owned());
        }
    }
    Ok(())
}

/// Validate the `fix_door` entry of a land custody `push.cost` object when present.
pub fn check_land_custody_cost(cost: &Value) -> Result<(), String> {
    let Some(obj) = cost.as_object() else {
        return Err("invalid land cost metadata".to_owned());
    };
    if let Some(fix_door) = obj.get("fix_door") {
        check_fix_door(fix_door)?;
    }
    Ok(())
}
