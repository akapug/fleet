//! The by-word merge of a keyed words setting (`<word>=<value>` rows), shared by every reader of the settings file: the
//! store's resolver and each duty's own read answer one override alike.

use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub fn merge_words(base: &[String], over: &[String]) -> Vec<String> {
    let name_of = |w: &str| w.split_once('=').map(|(n, _)| n.trim().to_string());
    let mut named: BTreeMap<String, &String> = BTreeMap::new();
    for w in over {
        if let Some(n) = name_of(w) { named.insert(n, w); }
    }
    let (mut out, mut done) = (Vec::new(), BTreeSet::new());
    let place = |n: String, out: &mut Vec<String>, done: &mut BTreeSet<String>| {
        if named.get(&n).is_some_and(|r| r.split_once('=').is_some_and(|(_, v)| !v.trim().is_empty())) {
            out.push(named[&n].clone());
        }
        done.insert(n);
    };
    for w in base {
        match name_of(w) {
            Some(n) if named.contains_key(&n) => if !done.contains(&n) { place(n, &mut out, &mut done); },
            _ => out.push(w.clone()),
        }
    }
    for w in over {
        match name_of(w) {
            None => if !out.contains(w) { out.push(w.clone()); },
            Some(n) => if !done.contains(&n) { place(n, &mut out, &mut done); },
        }
    }
    out
}

/// Parse a list-delta override object `{"add": [...], "drop": [...]}`: an object with at least one of `"add"` /
/// `"drop"`, no other keys, and each present value an array of non-empty strings.
pub fn parse_delta(raw: &Value) -> Option<(Vec<String>, Vec<String>)> {
    let obj = raw.as_object()?;
    if obj.is_empty() || obj.keys().any(|k| !matches!(k.as_str(), "add" | "drop")) {
        return None;
    }
    let list = |key: &str| -> Option<Vec<String>> {
        match obj.get(key) {
            None => Some(Vec::new()),
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| v.as_str().filter(|s| !s.trim().is_empty()).map(str::to_owned))
                .collect(),
            Some(_) => None,
        }
    };
    Some((list("add")?, list("drop")?))
}

/// Apply a list delta `(add, drop)` over `base`: `base` minus `drop`, then `add` appended, deduplicated in stable order.
pub fn apply_delta(base: &[String], add: &[String], drop: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(base.len() + add.len());
    for w in base {
        if !drop.contains(w) && !out.contains(w) {
            out.push(w.clone());
        }
    }
    for w in add {
        if !drop.contains(w) && !out.contains(w) {
            out.push(w.clone());
        }
    }
    out
}

/// Resolve `raw` as a list delta over `base`, returning `Some(merged)` when `raw` is a valid
/// `{"add": [...], "drop": [...]}` delta object, else `None`.
pub fn resolve_delta(base: &[String], raw: &Value) -> Option<Vec<String>> {
    let (add, drop) = parse_delta(raw)?;
    Some(apply_delta(base, &add, &drop))
}

pub fn merge_shipped(values: &mut Map<String, Value>, catalog: &'static str) {
    let Some(catalog) = crate::json::compiled_in(catalog).get("keys").and_then(Value::as_object) else { return };
    let words = |v: &Value| v.as_array()?.iter().map(|w| w.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>();
    for (key, over) in values.iter_mut() {
        let Some(entry) = catalog.get(key) else { continue };
        if entry.get("type").and_then(Value::as_str) != Some("words") {
            continue;
        }
        let Some(base) = entry.get("default").and_then(words) else { continue };
        if let Some(merged) = resolve_delta(&base, over) {
            *over = Value::Array(merged.into_iter().map(Value::String).collect());
            continue;
        }
        if entry.get("keyed").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(over_words) = words(over) else { continue };
        let merged = if key == crate::role_traits::KEY {
            crate::role_traits::merge_rows(&base, &over_words)
        } else {
            merge_words(&base, &over_words)
        };
        *over = Value::Array(merged.into_iter().map(Value::String).collect());
    }
}
