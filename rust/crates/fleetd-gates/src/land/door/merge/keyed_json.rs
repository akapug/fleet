//! Merge JSON by member, not by line or by fields inside a member's value.

use super::{MergeOutcome, Sides};
use fleetd_infra::{
    json,
    pyjson::{self, PyJson},
};
use std::collections::{HashMap, HashSet};

/// The shipped settings catalogs (fleetd-store's shipped_fleet.json and shipped_fab.json): one object each, its settings
/// under "keys". Lanes add settings to both all day, so a line merge called two disjoint additions a conflict (12-12:
/// shipped_fab.json decided 7 train conflicts after 02:00Z while shipped_fleet.json, merged here, decided none).
pub(super) const SHIPPED_CATALOGS: &str = "rust/crates/fleetd-store/src/settings/shipped_*.json";

// Preserve base order, then append new keys in ours/theirs order, like keyed JSONL.
// For a wrapped catalog, also merge the named member's entries and print them one per line.
pub(super) fn merge_keyed_json(sides: Sides<'_>, entries_field: Option<&str>) -> MergeOutcome {
    match merge(sides, entries_field) {
        Ok(members) => MergeOutcome::Merged(pyjson::dumps_object_rows_utf8(&members, entries_field)),
        Err(reason) => MergeOutcome::Refused(format!("keyed_json: {reason}")),
    }
}

type Members = [(String, PyJson)];

fn merge(sides: Sides<'_>, entries_field: Option<&str>) -> Result<Vec<(String, PyJson)>, String> {
    let base = parse("base", sides.base)?;
    let ours = parse("ours", sides.ours)?;
    let theirs = parse("theirs", sides.theirs)?;
    let entries = entries_field
        .map(|field| {
            let base = entries_of("base", &base, field)?;
            let ours = entries_of("ours", &ours, field)?;
            let theirs = entries_of("theirs", &theirs, field)?;
            merge_members(base, ours, theirs, None).map(|members| (field, PyJson::Object(members)))
        })
        .transpose()?;
    merge_members(&base, &ours, &theirs, entries)
}

fn parse(side: &str, raw: &str) -> Result<Vec<(String, PyJson)>, String> {
    // The shared strict decoder validates escapes and rejects duplicates at every depth.
    // The catalog's ordered reader then keeps member order and its exact integer values for rendering.
    json::decode_strict(raw.as_bytes()).map_err(|err| format!("{side}: {err}"))?;
    match pyjson::loads(raw) {
        Some(PyJson::Object(members)) => Ok(members),
        _ => Err(format!("{side} must be a JSON object")),
    }
}

fn entries_of<'a>(side: &str, members: &'a Members, field: &str) -> Result<&'a Members, String> {
    members
        .iter()
        .find_map(|(key, value)| match value {
            PyJson::Object(entries) if key == field => Some(entries.as_slice()),
            _ => None,
        })
        .ok_or_else(|| format!("{side} member {field:?} must be a JSON object"))
}

fn index(members: &Members) -> HashMap<&str, &PyJson> {
    members
        .iter()
        .map(|(key, value)| (key.as_str(), value))
        .collect()
}

fn merge_members(
    base: &Members,
    ours: &Members,
    theirs: &Members,
    mut entries: Option<(&str, PyJson)>,
) -> Result<Vec<(String, PyJson)>, String> {
    let (b, o, t) = (index(base), index(ours), index(theirs));
    let mut seen = HashSet::new();
    let mut merged = Vec::with_capacity(base.len());
    for (key, _) in base.iter().chain(ours).chain(theirs) {
        if !seen.insert(key) {
            continue;
        }
        if let Some((_, value)) = entries.take_if(|(field, _)| *field == key.as_str()) {
            merged.push((key.clone(), value));
            continue;
        }
        let (b, o, t) = (
            b.get(key.as_str()).copied(),
            o.get(key.as_str()).copied(),
            t.get(key.as_str()).copied(),
        );
        let value = if same(o, t) {
            // Keep the base spelling/order if neither side changed this value.
            if same(o, b) {
                b
            } else {
                o
            }
        } else if same(o, b) {
            t
        } else if same(t, b) {
            o
        } else {
            let kind = match (b, o, t) {
                (None, _, _) => "additions",
                (_, None, _) | (_, _, None) => "edit/delete",
                _ => "edits",
            };
            return Err(format!("conflicting {kind} on key {key:?}"));
        };
        if let Some(value) = value {
            merged.push((key.clone(), value.clone()));
        }
    }
    Ok(merged)
}

fn same(a: Option<&PyJson>, b: Option<&PyJson>) -> bool {
    match (a, b) {
        (Some(PyJson::Object(a)), Some(PyJson::Object(b))) => {
            if a.len() != b.len() {
                return false;
            }
            // Common case: the two versions already use the same member order.
            if a.iter().zip(b).all(|((a, _), (b, _))| a == b) {
                return a
                    .iter()
                    .zip(b)
                    .all(|((_, a), (_, b))| same(Some(a), Some(b)));
            }
            let b = index(b);
            a.iter()
                .all(|(key, value)| same(Some(value), b.get(key.as_str()).copied()))
        }
        (Some(PyJson::Array(a)), Some(PyJson::Array(b))) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(Some(a), Some(b)))
        }
        (Some(PyJson::Float(a)), Some(PyJson::Float(b))) => a.to_bits() == b.to_bits(),
        (a, b) => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::land::door::merge::{MergeOutcome, MergePolicy};
    use serde_json::json;

    const SHIPPED_FLEET_PATH: &str = "rust/crates/fleetd-store/src/settings/shipped_fleet.json";
    const SHIPPED_FAB_PATH: &str = "rust/crates/fleetd-store/src/settings/shipped_fab.json";
    const SHIPPED_FAB: &str = include_str!("../../../../../fleetd-store/src/settings/shipped_fab.json");

    /// The refusal text, the one reading these tests make of a refused outcome.
    trait Refusal {
        fn refusal_reason(&self) -> Option<&str>;
    }

    impl Refusal for MergeOutcome {
        fn refusal_reason(&self) -> Option<&str> {
            match self {
                MergeOutcome::Refused(reason) => Some(reason.as_str()),
                MergeOutcome::Merged(_) | MergeOutcome::Pinned(_) => None,
            }
        }
    }

    #[test]
    fn catalog_merges_disjoint_settings_and_keeps_unchanged_metadata() {
        let base = r#"{"schema":1,"keys":{"kept":{"doc":"café\nline"},"gone":null,"edit":{"default":[1,2]}}}"#;
        let ours = r#"{"schema":1,"keys":{"kept":{"doc":"café\nline"},"edit":{"default":[1,2]},"new":null}}"#;
        let theirs = r#"{"keys":{"kept":{"doc":"café\nline"},"gone":null,"edit":{"default":[2,1]},"other":true},"schema":1}"#;
        let policy = MergePolicy::default_gen5();
        let merged = policy.merge(SHIPPED_FLEET_PATH, base, ours, theirs);
        let output = merged.merged().expect("independent settings compose");
        assert_eq!(
            output,
            concat!(
                "{\n  \"schema\": 1,\n  \"keys\": {\n",
                "    \"kept\": {\"doc\":\"café\\nline\"},\n",
                "    \"edit\": {\"default\":[2,1]},\n",
                "    \"new\": null,\n    \"other\": true\n  }\n}\n",
            )
        );
        assert_eq!(
            json::decode_strict(output.as_bytes()).unwrap(),
            json!({
                "schema": 1, "keys": {"kept": {"doc": "café\nline"}, "edit": {"default": [2,1]}, "new": null, "other": true}
            })
        );
        assert!(policy.rule_for("shipped_fleet.json").is_none());
        assert_eq!(policy.rule_for(SHIPPED_FAB_PATH), policy.rule_for(SHIPPED_FLEET_PATH), "both catalogs merge by setting");
        assert!(policy.rule_for("rust/crates/fleetd-store/src/settings/shipped_fab.json.orig").is_none());
    }

    #[test]
    fn catalog_treats_each_setting_as_atomic() {
        let policy = MergePolicy::default_gen5();
        let base = r#"{"keys":{"a":{"default":1,"doc":"old"}}}"#;
        let edited = r#"{"keys":{"a":{"default":2,"doc":"old"}}}"#;
        let other_edit = r#"{"keys":{"a":{"default":1,"doc":"new"}}}"#;
        let equivalent = r#"{"keys":{"a":{"doc":"old","default":2}}}"#;
        let deleted = r#"{"keys":{}}"#;
        for (base, ours, theirs, conflict) in [
            (base, edited, other_edit, "edits"),
            (base, deleted, edited, "edit/delete"),
            (base, edited, deleted, "edit/delete"),
            (deleted, edited, other_edit, "additions"),
        ] {
            let outcome = policy.merge(SHIPPED_FLEET_PATH, base, ours, theirs);
            assert_eq!(
                outcome.refusal_reason(),
                Some(format!("keyed_json: conflicting {conflict} on key \"a\"").as_str())
            );
        }
        for (base, ours, theirs, expected) in [
            (base, edited, equivalent, edited),
            (deleted, edited, equivalent, edited),
            (base, deleted, deleted, deleted),
        ] {
            let outcome = policy.merge(SHIPPED_FLEET_PATH, base, ours, theirs);
            let out = outcome.merged().expect("identical changes collapse once");
            assert_eq!(
                json::decode_strict(out.as_bytes()).unwrap(),
                json::decode_strict(expected.as_bytes()).unwrap()
            );
        }
    }

    #[test]
    fn json_policy_rejects_invalid_input_on_each_side() {
        let policy =
            MergePolicy::from_json(r#"{"rules":[{"pattern":"test.json","kind":"keyed_json"}]}"#)
                .unwrap();
        let good = r#"{"key":null}"#;
        let merged = policy.merge("test.json", good, good, good);
        assert_eq!(merged.merged(), Some("{\n  \"key\": null\n}\n"));
        for bad in [
            "",
            "[]",
            "null",
            "{",
            "{} {}",
            r#"{"a":"\u+123"}"#,
            r#"{"a":1,"a":2}"#,
            r#"{"key":[{"a":1,"a":2}]}"#,
        ] {
            for (side, base, ours, theirs) in [
                ("base", bad, good, good),
                ("ours", good, bad, good),
                ("theirs", good, good, bad),
            ] {
                let outcome = policy.merge("test.json", base, ours, theirs);
                assert!(
                    outcome
                        .refusal_reason()
                        .is_some_and(|reason| reason.contains(side)),
                    "{side} accepted {bad:?}: {outcome:?}"
                );
            }
        }
        let invalid_catalog = MergePolicy::default_gen5().merge(
            SHIPPED_FLEET_PATH,
            r#"{"keys":{}}"#,
            r#"{"keys":[]}"#,
            r#"{"keys":{}}"#,
        );
        assert_eq!(
            invalid_catalog.refusal_reason(),
            Some("keyed_json: ours member \"keys\" must be a JSON object")
        );
    }

    #[test]
    fn shipped_catalog_renders_idempotently_without_changing_values() {
        let fleet = include_str!("../../../../../fleetd-store/src/settings/shipped_fleet.json");
        let policy = MergePolicy::default_gen5();
        for (path, shipped) in [(SHIPPED_FLEET_PATH, fleet), (SHIPPED_FAB_PATH, SHIPPED_FAB)] {
            let doc = json::decode_strict(shipped.as_bytes()).expect("shipped catalog is strictly valid");
            assert!(doc["keys"].as_object().is_some_and(|keys| !keys.is_empty()));
            let result = policy.merge(path, shipped, shipped, shipped);
            let rendered = result.merged().expect("the actual catalog composes");
            assert_eq!(json::decode_strict(rendered.as_bytes()).unwrap(), doc);
            assert_eq!(policy.merge(path, rendered, rendered, rendered).merged(), Some(rendered));
        }
    }

    #[test]
    fn fab_catalog_composes_two_lanes_settings_and_names_a_setting_both_changed() {
        let policy = MergePolicy::default_gen5();
        let add = |line: &str| SHIPPED_FAB.replacen("  \"keys\": {\n", &format!("  \"keys\": {{\n    {line},\n"), 1);
        let ours = add(r#""land.ours_new": {"type":"int","default":1,"doc":"ours"}"#);
        let theirs = add(r#""land.theirs_new": {"type":"int","default":2,"doc":"theirs"}"#);
        assert_ne!(ours, SHIPPED_FAB, "the fixture added a setting");
        let merged = policy.merge(SHIPPED_FAB_PATH, SHIPPED_FAB, &ours, &theirs);
        let out = merged.merged().expect("two lanes adding different settings compose");
        let doc = json::decode_strict(out.as_bytes()).unwrap();
        assert_eq!(doc["keys"]["land.ours_new"]["default"], json!(1));
        assert_eq!(doc["keys"]["land.theirs_new"]["default"], json!(2));
        let base = json::decode_strict(SHIPPED_FAB.as_bytes()).unwrap();
        assert_eq!(doc["keys"].as_object().unwrap().len(), base["keys"].as_object().unwrap().len() + 2);

        let other = add(r#""land.ours_new": {"type":"int","default":3,"doc":"ours"}"#);
        assert_eq!(
            policy.merge(SHIPPED_FAB_PATH, SHIPPED_FAB, &ours, &other).refusal_reason(),
            Some("keyed_json: conflicting additions on key \"land.ours_new\""),
            "one setting added two ways is a conflict naming it"
        );
    }
}
