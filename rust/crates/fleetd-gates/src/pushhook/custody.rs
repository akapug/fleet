
use serde_json::Value;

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
