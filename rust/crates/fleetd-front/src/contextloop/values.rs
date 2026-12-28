//! `fleet loop`'s answer as plain Rust values: [`PyJson`] built here, `json.dumps`'s bytes written by
//! `fleetd_infra::pyjson`.
//!
//! The Python-faithful readers and writers of that module are the one copy; nothing here holds a string as
//! UTF-16 or reads a stamp of its own.
//!

use super::*;

/// Python's `bool(value)`: a missing key, `null`, a false, zero, an empty text, list or object is false.
pub(super) fn truthy(v: Option<&JsonValue>) -> bool {
    match v {
        None | Some(JsonValue::Null) => false,
        Some(JsonValue::Bool(b)) => *b,
        Some(JsonValue::Number(n)) => n.as_i64().is_some_and(|x| x != 0) || n.as_f64().is_some_and(|x| x != 0.0),
        Some(JsonValue::String(s)) => !s.is_empty(),
        Some(JsonValue::Array(a)) => !a.is_empty(),
        Some(JsonValue::Object(o)) => !o.is_empty(),
    }
}

pub(super) fn is_str(v: Option<&JsonValue>, want: &str) -> bool {
    v.and_then(JsonValue::as_str) == Some(want)
}

/// The object at `v`, or none for anything else (`x or {}` read as one).
pub(super) fn obj_of(v: Option<&JsonValue>) -> Option<&JsonMap<String, JsonValue>> {
    match v {
        Some(JsonValue::Object(o)) => Some(o),
        _ => None,
    }
}

pub(super) fn str_of(v: Option<&JsonValue>) -> Option<String> {
    v.and_then(JsonValue::as_str).map(str::to_owned)
}

/// `str_of` over an iterator of items.
pub(super) fn texts<'a>(items: impl Iterator<Item = &'a JsonValue>) -> Vec<String> {
    items.filter_map(|v| str_of(Some(v))).collect()
}

/// `str(x or default)`.
pub(super) fn str_or(v: Option<&JsonValue>, default: &str) -> String {
    match v {
        v if !truthy(v) => default.to_owned(),
        other => str_of(other).unwrap_or_else(|| default.to_owned()),
    }
}

/// `for x in (v or ())`: a list's items, an object's keys, a string's characters; anything else is no items.
pub(super) fn py_iter(v: Option<&JsonValue>) -> Vec<JsonValue> {
    match v {
        v if !truthy(v) => Vec::new(),
        Some(JsonValue::Array(items)) => items.clone(),
        Some(JsonValue::Object(o)) => o.keys().map(|k| JsonValue::String(k.clone())).collect(),
        Some(JsonValue::String(s)) => s.chars().map(|c| JsonValue::String(c.to_string())).collect(),
        _ => Vec::new(),
    }
}

pub(super) fn join(sep: &str, parts: &[String]) -> String {
    parts.join(sep)
}

/// `_cjk`: characters past U+2E80.
pub(super) fn cjk(s: &str) -> i64 {
    s.chars().filter(|&c| c as u32 > 0x2e80).count() as i64
}

/// `s[:n]` by characters.
pub(super) fn cp_prefix(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Python's `max(a, b)` over floats: the first unless the second is greater.
pub(super) fn py_max(a: f64, b: f64) -> f64 {
    if b > a { b } else { a }
}

/// `round(x)` to an int: half to even.
pub(super) fn round_int(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// `median(xs)` over ints: the middle one, or the floor of the two middles' mean.
pub(super) fn median(xs: &[i64]) -> Option<i64> {
    let mut xs = xs.to_vec();
    xs.sort_unstable();
    let n = xs.len();
    if n == 0 {
        return None;
    }
    Some(if n % 2 == 1 { xs[n / 2] } else { (i128::from(xs[n / 2 - 1]) + i128::from(xs[n / 2])).div_euclid(2) as i64 })
}

/// CPython's `sum()` of floats (3.12+): Neumaier's compensated sum, started from the int 0.
pub(super) fn py_fsum(xs: impl IntoIterator<Item = f64>) -> f64 {
    let mut it = xs.into_iter();
    let Some(first) = it.next() else { return 0.0 };
    let (mut total, mut c) = (0.0 + first, 0.0f64);
    for x in it {
        let t = total + x;
        if total.abs() >= x.abs() {
            c += (total - t) + x;
        } else {
            c += (x - t) + total;
        }
        total = t;
    }
    if c != 0.0 && c.is_finite() {
        total += c;
    }
    total
}

pub(super) fn has(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// The object at `key` of a parsed record; none for a missing key or a value that is not one.
pub(super) fn get<'a>(d: &'a JsonMap<String, JsonValue>, key: &str) -> Option<&'a JsonValue> {
    d.get(key)
}

/// A record's numbers as ints: a float that is whole is itself, anything else zero.
pub(super) fn int_of(v: Option<&JsonValue>) -> i64 {
    match v {
        Some(JsonValue::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().map(|x| x.trunc() as i64).unwrap_or(0)),
        Some(JsonValue::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

/// The one floor measurement's key for a part.
pub(super) fn part_key(p: &super::fold::Part) -> Option<String> {
    match p.kind {
        "claude_md" | "memory" => Some(format!("claudemd:{}", p.name)),
        "skill" => Some(format!("skill:{}", p.name)),
        _ => EXACT_KEYS.iter().find(|(name, _)| *name == p.name).map(|(_, key)| (*key).to_string()),
    }
}