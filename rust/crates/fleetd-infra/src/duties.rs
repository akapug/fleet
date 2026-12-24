//! Who holds a duty: the `incidents.board_owners` words, `<duty>=<seat>`. One parser for every reader: the board and its
//! unowned-red row (gates, readings, tips, sections), and duty 5's choice of whom a page asks (`fleetd_bones::holder`).

use serde_json::Value;
use std::collections::BTreeMap;

pub const SETTING: &str = "incidents.board_owners";

/// A seat as a word names it, its leading `@` trimmed; None for a word that names nobody.
pub fn seat_word(raw: &str) -> Option<String> {
    let seat = raw.trim().trim_start_matches('@');
    let nobody = seat.is_empty() || seat == "?" || ["none", "unowned", "null"].iter().any(|w| seat.eq_ignore_ascii_case(w));
    (!nobody).then(|| seat.to_owned())
}

/// {duty, lowercased: seat} of the setting's words (or of an object of the same); a later word wins, and one that names
/// nobody clears.
pub fn parse(raw: Option<&Value>) -> BTreeMap<String, String> {
    let words: Vec<(&str, &str)> = match raw {
        Some(Value::Array(items)) => items.iter().filter_map(|w| w.as_str()?.split_once('=')).collect(),
        Some(Value::Object(map)) => map.iter().filter_map(|(k, v)| Some((k.as_str(), v.as_str()?))).collect(),
        _ => Vec::new(),
    };
    let mut out = BTreeMap::new();
    for (key, seat) in words {
        let key = key.trim().to_ascii_lowercase();
        match seat_word(seat) {
            _ if key.is_empty() => {}
            Some(seat) => { out.insert(key, seat); }
            None => { out.remove(&key); }
        }
    }
    out
}
