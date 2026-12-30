//! Engine-wide reasons live once in `_global/land/off.json` (`{"off": {...}}`), with a fallback to any project's
//! `"off"` key. The file's reader (`fleetd_gates::land::stand`'s `Kept`) refuses no unknown key, so a file that still
//! names `rooms.follow` or `rooms.prewarm` reads as before and never stops the engine.

use serde_json::Value;
use std::collections::BTreeMap;

/// The file's key where a project says why each switch it leaves off is off: `{"off": {"behind.whole_ms": "TEXT"}}`.
pub const OFF_KEY: &str = "off";

/// Shared file under `_global/land/` holding engine-wide reasons once per switch instead of repeating them in every
/// project file: `{"off": {...}}`.
pub const SHARED_OFF_FILE: &str = "off.json";

/// One optional setting of the engine's file that stands off, with its own doc line and any recorded reason (`why`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OffNumber {
    /// The key's name in the census and in `off.json` / a project file's `off` key: `behind.whole_ms`, `rooms.idle_ms`.
    pub name: String,
    /// Its own doc line, as the engine's struct says it.
    pub doc: &'static str,
    /// What the engine or project says of it being off; None when nothing is recorded.
    pub why: Option<String>,
}

pub const SWITCHES: &[(&str, &str, &str)] = &[];

/// Every optional setting of the engine's file (both numeric tuning parameters and real feature switches), kept for
/// per-project display such as the Landed console view (`fleetd-console/src/land_flow.rs`).
pub const NUMBERS: &[(&str, &str, &str)] = &[
    // behind.rs, the standing runner's Conf: numeric ms tuning parameters (absent or 0 = default behaviour).
    (
        "behind.apart_ms",
        "engine.behind.apart_ms",
        "Minimum time between the starts of two full rounds when nothing is red, due by clock, or asked now. Absent or 0 = as today (begin a round as soon as main moves).",
    ),
    (
        "behind.whole_ms",
        "engine.behind.whole_ms",
        "So long a pass stands although what the test reads has changed, where no landing since it changed a file of the test's crate: the runner is sent [UNTOUCHED] for it. A test that reads the tree, one that ever took a change out and one that guards a danger stand so for behind.guard_ms at most, one that is both of the first two not at all; every test of a part a take-out names is asked as without this. Absent or 0 = as without it. Changes to dependencies or external includes may wait too. Expiry makes a test due, not necessarily finished.",
    ),
    // enter.rs, the door's Limits: numeric count/batch limits (absent or 0 = unbounded / one at a time).
    (
        "door.checks_at_once",
        "door.checks_at_once",
        "So many type checks run at once: what mends main first, then the change that has waited longest. More at once than the boxes can do only moves the queue to where nobody keeps that order. Never more than there are rooms. None: every check starts as it comes.",
    ),
    (
        "door.together",
        "door.together",
        "Up to so many plain changes that wait for one of checks_at_once are merged one on the other, and one type check answers for all of them. 0: each is checked by itself.",
    ),
    (
        "rooms.idle_ms",
        "rooms.idle_ms",
        "So long with no check in a room and none that waits for one, and the job is ended: what it held of its boxes is free. The next check that waits starts it again, and what the rooms built is still there. None: the job stays.",
    ),
];

/// True when a number's value reads off: absent, `null`, `false`, a number at 0, empty words. A number the file
/// names at a real value is on; one it leaves out or zeroes is the switch this module names.
pub fn is_off(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => !*b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f == 0.0),
        Some(Value::Array(a)) => a.is_empty(),
        Some(Value::String(s)) => s.trim().is_empty(),
        Some(Value::Object(o)) => o.is_empty(),
    }
}

/// The number's value under `doc` by its path in the file (`engine.behind.whole_ms`, `rooms.idle_ms`).
fn value_at<'a>(doc: &'a Value, path: &str) -> Option<&'a Value> {
    let mut rest = path;
    let mut here = doc;
    loop {
        let (head, tail) = match rest.split_once('.') {
            Some((head, tail)) => (head, Some(tail)),
            None => (rest, None),
        };
        here = here.get(head)?;
        match tail {
            Some(tail) => rest = tail,
            None => return Some(here),
        }
    }
}

/// What the project says of being off: the file's `off` key, each name to its reason. A key that does not read is
/// an empty map, never a refusal: the numbers stay named, without a reason.
pub fn reasons(doc: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(Value::Object(map)) = doc.get(OFF_KEY) else { return out };
    for (name, why) in map {
        let Some(why) = why.as_str() else { continue };
        let why = why.trim();
        if !why.is_empty() {
            out.insert(name.clone(), why.to_owned());
        }
    }
    out
}

/// What a shared engine file (`_global/land/off.json`) says of each off switch: accepts either a flat object
/// (`{"behind.whole_ms": "TEXT"}`) or one wrapped under `"off"` (`{"off": {...}}`). An unread or empty entry is
/// ignored, never a refusal.
pub fn shared_reasons(doc: &Value) -> BTreeMap<String, String> {
    let mut out = reasons(doc);
    let Some(map) = doc.as_object() else { return out };
    for (name, why) in map {
        if name == OFF_KEY {
            continue;
        }
        let Some(why) = why.as_str() else { continue };
        let why = why.trim();
        if !why.is_empty() {
            out.entry(name.clone()).or_insert_with(|| why.to_owned());
        }
    }
    out
}

/// For one project's file, every optional number of the engine it leaves out or has at 0, each with its own doc
/// line and what the project says of it being off. Pure: the file in, the names out, nothing read or written.
pub fn off_numbers(doc: &Value) -> Vec<OffNumber> {
    let said = reasons(doc);
    NUMBERS
        .iter()
        .filter(|(_, path, _)| is_off(value_at(doc, path)))
        .map(|(name, _, doc_line)| OffNumber {
            name: (*name).to_owned(),
            doc: doc_line,
            why: said.get(*name).cloned(),
        })
        .collect()
}

pub fn off_switches_across(docs: &[&Value], shared: Option<&Value>) -> Vec<OffNumber> {
    if docs.is_empty() {
        return Vec::new();
    }
    let shared_map = shared.map(shared_reasons).unwrap_or_default();
    SWITCHES
        .iter()
        .filter(|(_, path, _)| docs.iter().all(|doc| is_off(value_at(doc, path))))
        .map(|(name, _, doc_line)| {
            let why = shared_map
                .get(*name)
                .cloned()
                .or_else(|| docs.iter().find_map(|doc| reasons(doc).remove(*name)));
            OffNumber {
                name: (*name).to_owned(),
                doc: doc_line,
                why,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;

    #[test]
    fn a_file_without_whole_ms_names_it_and_a_file_with_it_does_not() {
        let without = json!({"engine": {"behind": {"cores": 12, "wall_ms": 3_600_000}}});
        let named = off_numbers(&without);
        assert!(
            named.iter().any(|o| o.name == "behind.whole_ms"),
            "a file without whole_ms leaves the switch off, and the census must name it: {named:?}"
        );
        let whole = named.iter().find(|o| o.name == "behind.whole_ms").unwrap();
        assert!(whole.doc.contains("Absent or 0 = as without it"), "the row names its own doc line: {}", whole.doc);
        assert_eq!(whole.why, None, "the project says nothing of it, so it owes a reason");

        let with = json!({"engine": {"behind": {"cores": 12, "whole_ms": 7_200_000}}});
        assert!(
            !off_numbers(&with).iter().any(|o| o.name == "behind.whole_ms"),
            "a file with whole_ms at a real number is no switch: {with}"
        );
    }

    #[test]
    fn a_zero_reads_off_and_a_real_number_reads_on() {
        assert!(is_off(None));
        assert!(is_off(Some(&Value::Null)));
        assert!(is_off(Some(&json!(0))));
        assert!(is_off(Some(&json!(0.0))));
        assert!(is_off(Some(&json!(false))));
        assert!(is_off(Some(&json!(""))));
        assert!(is_off(Some(&json!([]))));
        assert!(is_off(Some(&json!({}))));
        assert!(!is_off(Some(&json!(1))));
        assert!(!is_off(Some(&json!(true))));
        assert!(!is_off(Some(&json!("word"))));
    }

    #[test]
    fn a_project_says_why_in_its_file_and_the_reason_rides_the_row() {
        let doc = json!({
            "engine": {"behind": {"whole_ms": 0}},
            "off": {"behind.whole_ms": "waits for engine 33", "rooms.idle_ms": "  "},
        });
        let named = off_numbers(&doc);
        let whole = named.iter().find(|o| o.name == "behind.whole_ms").expect("whole_ms at 0 is off");
        assert_eq!(whole.why.as_deref(), Some("waits for engine 33"));
        // An empty reason says nothing: the row owes a reason still.
        let idle = named.iter().find(|o| o.name == "rooms.idle_ms").expect("rooms is absent, so idle_ms is off");
        assert_eq!(idle.why, None);
    }

    #[test]
    fn the_file_reader_refuses_no_unknown_key_so_the_off_key_needs_no_reader() {
        // The engine's own reader of the file (stand.rs Kept) derives Deserialize with no deny_unknown_fields:
        // an "off" key rides the file and the engine reads it as before.
        #[derive(Deserialize)]
        struct Kept {
            #[serde(default)]
            engine: Value,
        }
        let text = r#"{"engine": {}, "off": {"behind.whole_ms": "waits for engine 33"}}"#;
        let kept: Kept = serde_json::from_str(text).expect("an unknown key reads: the file's reader refuses none");
        assert!(kept.engine.is_object());
    }

    #[test]
    fn the_engine_names_no_default_off_switch_and_a_file_that_still_names_one_reads() {
        let p1 = json!({"engine": {"behind": {"cores": 12}}, "door": {"check_ms": 60_000}});
        let p2 = json!({"engine": {"behind": {"cores": 12}}, "rooms": {"runner": "rooms"}});
        let p3 = json!({"engine": {"behind": {"cores": 12}}, "rooms": {"follow": {"lowest": 1, "highest": 2}, "prewarm": true}, "off": {"rooms.prewarm": "from project file"}});

        // The engine's own feature switches are gone; numeric ms/count parameters are never switches either.
        for retired in ["rooms.follow", "rooms.prewarm"] {
            assert!(
                !SWITCHES.iter().any(|(n, _, _)| *n == retired),
                "{retired} is gone with the code that read it"
            );
        }
        for numeric in ["behind.apart_ms", "behind.whole_ms", "door.checks_at_once", "door.together", "rooms.idle_ms"] {
            assert!(
                !SWITCHES.iter().any(|(n, _, _)| *n == numeric),
                "{numeric} is a numeric tuning parameter, not a switch"
            );
        }

        // No project list produces nothing, and no project names an engine switch.
        assert!(off_switches_across(&[], None).is_empty());
        assert!(off_switches_across(&[&p1], None).is_empty());
        assert!(off_switches_across(&[&p1, &p2, &p3], None).is_empty());

        // A shared off.json that still names a retired switch reads, and clears nothing that is not a switch.
        let flat = json!({"rooms.follow": "pinned 1 room per box", "rooms.prewarm": "no idle burn"});
        assert!(off_switches_across(&[&p1, &p2], Some(&flat)).is_empty());
        let wrapped = json!({"off": {"rooms.follow": "wrapped reason", "rooms.prewarm": "  "}});
        assert!(off_switches_across(&[&p1, &p2], Some(&wrapped)).is_empty());
    }
}