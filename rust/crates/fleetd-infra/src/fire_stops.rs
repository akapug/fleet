//! The stops a sealed Fire stops ledger still holds (`<fire home>/stops/ledger.jsonl`).
//!
//! A stop is a file and a row. A cleaned folder is not a lift, so only a row ends a stop, a person's lift or the end of a
//! seat's stop whose work is over ([`ends_itself`]): Fire's jobs, its verbs
//! and the console add these to the files they find.

use serde_json::{Map, Value};

const SEATS_OF_1118: [&str; 6] = [
    "s20261118T101633-50ae",
    "s20261118T112431-17a0",
    "s20261118T170923-c368",
    "s20261118T195324-0a21",
    "s20261118T200600-eaef",
    "s20261118T201104-c979",
];

/// Whether `stop` may end with no person: a seat placed it, on one piece of work or one tree. A person's stop, one whose
/// placer is not known, and a stop on everything end only by a person's lift.
pub fn ends_itself(stop: &Map<String, Value>) -> bool {
    let is = |key: &str| stop.get(key).and_then(Value::as_str).unwrap_or_default();
    matches!(is("scope"), "one" | "tree") && (is("placed_by") == "seat" || SEATS_OF_1118.contains(&is("id")))
}

/// Every `stop` row that no `lift` row and no `ended` row closed, in the order placed. A line that does not read holds everything, as a stop file
/// that does not read does.
pub fn standing(ledger: &[u8]) -> Vec<Map<String, Value>> {
    let mut out: Vec<Map<String, Value>> = Vec::new();
    for line in ledger.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let Ok(Value::Object(mut row)) = serde_json::from_slice::<Value>(line) else {
            out.push(unreadable("ledger"));
            continue;
        };
        let id = row.get("id").cloned();
        match row.remove("kind").as_ref().and_then(Value::as_str) {
            Some("stop") => out.push(row),
            Some("lift") => out.retain(|s| s.get("id") != id.as_ref()),
            Some("ended") => out.retain(|s| s.get("id") != id.as_ref() || !ends_itself(s)),
            _ => {}
        }
    }
    out
}

/// The stop an unreadable file `<sid>.json` or ledger line stands for: one that holds everything.
pub fn unreadable(sid: &str) -> Map<String, Value> {
    [("id", sid), ("scope", "all"), ("why", "an unreadable stop file holds everything"), ("by", "?")]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), Value::String(v.to_owned())))
        .collect()
}
