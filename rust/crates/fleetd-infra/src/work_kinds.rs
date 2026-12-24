//! One row of the table of work kinds (`job.kinds`) as a settings word, `<kind>=<JSON object of columns>`: read alike by the
//! settings writer, which refuses a malformed one before it is stored, and by fabd, which lays the columns over its table.

use serde_json::{Map, Value};

/// What a column takes.
#[derive(Clone, Copy, Debug)]
pub enum Takes {
    One(&'static [&'static str]),
    Flag,
    /// A whole number from the first to the second; true where null (no limit) is a value too.
    Count(u64, u64, bool),
    /// null, one of the words, or a number above 0.
    Bar(&'static [&'static str]),
    /// null or one of the words.
    MaybeOne(&'static [&'static str]),
    /// A number from 0 to 1.
    Share,
    Signs,
}

/// Every column of a row but its name, and what it takes. fabd's own reader judges the same (its test compares the two).
pub const COLUMNS: &[(&str, Takes)] = &[
    ("match", Takes::Signs), ("cores", Takes::One(&["shared", "whole", "gate"])), ("own_cores", Takes::Count(0, u32::MAX as u64, false)),
    ("load_max", Takes::Bar(&["gate"])), ("load_if_timed", Takes::Flag), ("per_disk_max", Takes::Count(1, u32::MAX as u64, true)),
    ("memory_gb", Takes::Count(1, 1 << 20, true)), ("stop", Takes::One(&["yes", "young", "no"])), ("ramp_s", Takes::Count(0, 3600, false)),
    ("borrow", Takes::Flag), ("weight", Takes::MaybeOne(&["normal", "background"])),
    ("start_share", Takes::Share), ("start_wait_s", Takes::Count(0, 86_400, false)), ("tmp", Takes::One(&["auto", "disk"])),
];
/// What a job shows of its kind: lists of words, then flags.
pub const SIGN_WORDS: &[&str] = &["class", "verb", "requires", "family", "priority"];
pub const SIGN_FLAGS: &[&str] = &["gate", "quiet"];

pub fn kind_ok(kind: &str) -> bool {
    !kind.is_empty() && kind.len() <= 32 && kind.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn column_error(name: &str, v: &Value) -> Option<String> {
    let Some((_, takes)) = COLUMNS.iter().find(|(n, _)| *n == name) else {
        return Some(format!("there is no column {name} ({})", COLUMNS.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(", ")));
    };
    let one = |words: &[&str]| v.as_str().is_some_and(|s| words.contains(&s));
    let (ok, wants) = match takes {
        Takes::One(w) => (one(w), format!("one of {}", w.join(", "))),
        Takes::MaybeOne(w) => (v.is_null() || one(w), format!("null or one of {}", w.join(", "))),
        Takes::Flag => (v.is_boolean(), "true or false".into()),
        Takes::Count(lo, hi, null) => (*null && v.is_null() || v.as_u64().is_some_and(|n| (*lo..=*hi).contains(&n)), format!("a whole number from {lo} to {hi}{}", if *null { ", or null" } else { "" })),
        Takes::Bar(w) => (v.is_null() || one(w) || v.as_f64().is_some_and(|f| f.is_finite() && f > 0.0), format!("null, {} or a number above 0", w.join(", "))),
        Takes::Share => (v.as_f64().is_some_and(|f| (0.0..=1.0).contains(&f)), "a number from 0 (off) to 1".into()),
        Takes::Signs => {
            let Some(signs) = v.as_object() else { return Some("match must be an object of signs".into()) };
            return signs.iter().find_map(|(k, v)| {
                let (ok, wants) = if SIGN_WORDS.contains(&k.as_str()) {
                    (v.as_array().is_some_and(|a| a.iter().all(|w| w.as_str().is_some_and(|s| !s.trim().is_empty()))), "a list of words")
                } else if SIGN_FLAGS.contains(&k.as_str()) { (v.is_boolean(), "true or false") }
                else { return Some(format!("match has no sign {k} ({}, {})", SIGN_WORDS.join(", "), SIGN_FLAGS.join(", "))) };
                (!ok).then(|| format!("match.{k} must be {wants}"))
            });
        }
    };
    (!ok).then(|| format!("{name} must be {wants}"))
}

/// The row a word writes: its kind and the columns it names.
pub fn row(word: &str) -> Result<(String, Map<String, Value>), String> {
    let (kind, columns) = word.split_once('=').ok_or_else(|| "names no row (`<kind>={...}`)".to_owned())?;
    let kind = kind.trim();
    if !kind_ok(kind) { return Err(format!("{kind:?} is no kind: lower-case letters, digits and - (at most 32)")); }
    let Ok(Value::Object(columns)) = crate::json::decode(columns.trim().as_bytes()) else { return Err(format!("{kind}: its columns are not one JSON object")) };
    if columns.is_empty() { return Err(format!("{kind}: names no column")); }
    match columns.iter().find_map(|(name, v)| column_error(name, v)) {
        Some(why) => Err(format!("{kind}: {why}")),
        None => Ok((kind.to_owned(), columns)),
    }
}

/// `rows` as `job.kinds` holds them (objects with their `kind`), with the columns `words` name laid over the row of their kind.
pub fn over(rows: Option<&Value>, words: &[Value]) -> Result<Value, String> {
    let mut out: Vec<Value> = rows.and_then(Value::as_array).cloned().unwrap_or_default();
    for w in words {
        let (kind, columns) = row(w.as_str().ok_or("rows must be words")?)?;
        let at = out.iter().position(|r| r.get("kind").and_then(Value::as_str) == Some(kind.as_str())).unwrap_or_else(|| {
            out.push(serde_json::json!({ "kind": kind }));
            out.len() - 1
        });
        if let Some(held) = out[at].as_object_mut() { held.extend(columns); }
    }
    Ok(Value::Array(out))
}

/// One line a row, as a person reads the table: the row jobs are read by, and which of its columns were set here.
pub fn lines(shipped: &[String], set: &[String]) -> Vec<String> {
    let read = |words: &[String]| -> Vec<(String, Map<String, Value>)> { words.iter().filter_map(|w| row(w).ok()).collect() };
    let (mut rows, set) = (read(shipped), read(set));
    for (kind, columns) in &set {
        match rows.iter_mut().find(|(k, _)| k == kind) { Some((_, held)) => held.extend(columns.clone()), None => rows.push((kind.clone(), columns.clone())) }
    }
    rows.into_iter().map(|(kind, columns)| {
        let here = set.iter().find(|(k, _)| *k == kind).map(|(_, c)| format!("  (set here: {})", c.keys().map(String::as_str).collect::<Vec<_>>().join(", "))).unwrap_or_default();
        format!("{kind}={}{here}", Value::Object(columns))
    }).collect()
}
