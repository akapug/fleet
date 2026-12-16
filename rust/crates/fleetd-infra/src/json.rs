//! Typed JSON and the compact sorted Serde encoding used by existing records.

use std::cell::Cell;
use std::fmt;

use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess,
    Visitor,
};
use serde::Serialize;
pub use serde_json::{Error, Value};
use serde_json::{Map, Number};

/// Read one complete JSON value, allowing trailing whitespace but not a second value.
pub fn decode<T: DeserializeOwned>(input: &[u8]) -> Result<T, Error> {
    serde_json::from_slice(input)
}

#[derive(Debug)]
pub enum StrictDecodeError {
    Json(Error),
    DuplicateMember,
}

impl fmt::Display for StrictDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(error) => fmt::Display::fmt(error, f),
            Self::DuplicateMember => f.write_str("duplicate object member"),
        }
    }
}

impl std::error::Error for StrictDecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Json(error) => Some(error),
            Self::DuplicateMember => None,
        }
    }
}

/// Read one complete JSON value and reject duplicate object names at any depth.
/// Names are compared after JSON unescaping, in their own object only. Every name
/// is read literally, as Gen3's `json.loads` reads it: serde_json's own `Value`
/// decoder treats its private token names (`$serde_json::private::RawValue`, and
/// `::Number` under arbitrary_precision) as instructions, which would let a
/// record decode to a tree its bytes do not hold and hide a duplicate inside it.
/// Invalid or trailing JSON is reported before a duplicate.
pub fn decode_strict(input: &[u8]) -> Result<Value, StrictDecodeError> {
    let duplicate = Cell::new(false);
    let mut reader = serde_json::Deserializer::from_slice(input);
    let value = Literal(&duplicate)
        .deserialize(&mut reader)
        .and_then(|value| reader.end().map(|()| value))
        .map_err(StrictDecodeError::Json)?;
    if duplicate.get() {
        return Err(StrictDecodeError::DuplicateMember);
    }
    Ok(value)
}

/// Every path in `v` whose value is a float, joined by `.` with `[i]` for array elements.
///
/// Exists so a caller outside this crate can assert a signed record carries no float without re-implementing a JSON
/// walk: CPython spells a small float `1e-07` where Rust writes `1e-7`, so a float in a record that must hash-match
/// gen3's bytes diverges silently. Handing back the paths (not a bool) lets the caller name the offending field.
pub fn float_paths(v: &Value) -> Vec<String> {
    fn walk(v: &Value, at: &str, out: &mut Vec<String>) {
        match v {
            Value::Number(n) if n.is_f64() => out.push(at.to_owned()),
            Value::Object(map) => {
                for (k, child) in map {
                    let path = if at.is_empty() { k.clone() } else { format!("{at}.{k}") };
                    walk(child, &path, out);
                }
            }
            Value::Array(items) => {
                for (i, child) in items.iter().enumerate() {
                    walk(child, &format!("{at}[{i}]"), out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(v, "", &mut out);
    out
}

/// Builds a `Value` from the parser's events alone; flags a repeated name.
#[derive(Clone, Copy)]
struct Literal<'a>(&'a Cell<bool>);

impl<'de> DeserializeSeed<'de> for Literal<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Literal<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        Ok(Number::from_f64(value).map_or(Value::Null, Value::Number))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Value, E> {
        Ok(Value::String(value))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(self)? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut members = Map::new();
        while let Some(name) = map.next_key::<String>()? {
            let value = map.next_value_seed(self)?;
            if members.insert(name, value).is_some() {
                self.0.set(true);
            }
        }
        Ok(Value::Object(members))
    }
}

/// Python's `bool(v)` for a JSON value: `null`, `false`, a zero, `""`, `[]` and `{}` are false;
/// everything else is true. One copy, because the 2026-12-07 duplication audit found 43.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_none_or(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `truthy` for a member that may be absent, Python's `bool(d.get(key))` and `bool(None)`.
pub fn truthy_opt(v: Option<&Value>) -> bool {
    v.is_some_and(truthy)
}

/// Serialize a value to compact UTF-8 JSON with no trailing newline.
pub fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, Error> {
    serde_json::to_vec(value)
}

/// Encode compact UTF-8 JSON with recursively sorted object keys and no newline.
/// Arrays keep their order; strings and numbers keep Serde's spelling, not CPython's.
pub fn encode_compact_sorted(value: &Value) -> Result<String, Error> {
    let mut sorted = value.clone();
    sorted.sort_all_objects();
    serde_json::to_string(&sorted)
}

/// Gen3's `value == n` over a `json.loads` value (Python equality): an int or float of that value, or a bool (`True == 1`,
/// `False == 0`), is `n`; a string, null, list or object never is. A record version gen3 reads as `doc.get("v") == 1`
/// keeps `v: 1.0` and `v: true` rows; a reader gen3 types strictly (`type(v) is int`) does not use this.
pub fn py_eq_int(value: Option<&Value>, n: i64) -> bool {
    match value {
        Some(Value::Number(x)) if x.is_f64() => x.as_f64().is_some_and(|f| f.is_finite() && f.fract() == 0.0 && (-9223372036854775808.0..9223372036854775808.0).contains(&f) && (f as i64) == n),
        Some(Value::Number(x)) => x.as_i64() == Some(n),
        Some(Value::Bool(b)) => i64::from(*b) == n,
        _ => false,
    }
}

/// Gen3's `float(value)` over a `json.loads` value: a number, a bool (`True` is 1.0), or a string Python's `float` reads.
/// None is where Python raises (null, a list, an object, other text, or no value).
pub fn py_float(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(x) => x.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::String(s) => py_float_text(s),
        _ => None,
    }
}

/// Python's `float(text)`: surrounding whitespace, a sign, `inf`/`infinity`/`nan`, and underscores only between digits.
pub fn py_float_text(text: &str) -> Option<f64> {
    let t = text.trim();
    let b = t.as_bytes();
    for (i, c) in b.iter().enumerate() {
        if *c == b'_' && !(i > 0 && b[i - 1].is_ascii_digit() && b.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            return None;
        }
    }
    t.replace('_', "").parse::<f64>().ok()
}

/// Failure modes for [`replace_object_member`]. Variants carry no input bytes, key names, or
/// values so callers operating on secret-bearing tables never echo file contents on refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplaceMemberError {
    InvalidJson,
    DuplicateMember,
    NotAnObject,
    InvalidReplacement,
}

impl fmt::Display for ReplaceMemberError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson => f.write_str("not valid JSON"),
            Self::DuplicateMember => f.write_str("JSON object contains a duplicate key"),
            Self::NotAnObject => f.write_str("JSON value is not an object"),
            Self::InvalidReplacement => f.write_str("replacement value is not valid JSON"),
        }
    }
}

impl std::error::Error for ReplaceMemberError {}

fn skip_json_ws(raw: &[u8], mut pos: usize) -> usize {
    while pos < raw.len() && matches!(raw[pos], b' ' | b'\t' | b'\n' | b'\r') {
        pos += 1;
    }
    pos
}

/// Set or replace one top-level member in a strict JSON object while leaving every other
/// top-level member's exact raw bytes (keys, values, number spellings, escapes, and order)
/// byte-identical. Returns `(updated_bytes, previous_value_of_name)`.
pub fn replace_object_member(
    raw: &[u8],
    name: &str,
    value_json: &[u8],
) -> Result<(Vec<u8>, Option<Value>), ReplaceMemberError> {
    let trimmed_val = value_json.trim_ascii();
    decode_strict(trimmed_val).map_err(|_| ReplaceMemberError::InvalidReplacement)?;
    let Value::Object(mut parsed) = (match decode_strict(raw) {
        Ok(value) => value,
        Err(StrictDecodeError::DuplicateMember) => return Err(ReplaceMemberError::DuplicateMember),
        Err(StrictDecodeError::Json(_)) => return Err(ReplaceMemberError::InvalidJson),
    }) else {
        return Err(ReplaceMemberError::NotAnObject);
    };
    let previous = parsed.remove(name);

    let mut pos = skip_json_ws(raw, 0);
    if raw.get(pos) != Some(&b'{') {
        return Err(ReplaceMemberError::NotAnObject);
    }
    pos = skip_json_ws(raw, pos + 1);

    let mut existing_val_span: Option<(usize, usize)> = None;
    let mut last_member: Option<(usize, usize, usize, usize)> = None;
    let close_brace: usize;

    if raw.get(pos) == Some(&b'}') {
        close_brace = pos;
    } else {
        loop {
            let key_start = pos;
            let mut key_stream =
                serde_json::Deserializer::from_slice(&raw[pos..]).into_iter::<String>();
            let key = key_stream
                .next()
                .ok_or(ReplaceMemberError::InvalidJson)?
                .map_err(|_| ReplaceMemberError::InvalidJson)?;
            let key_end = pos + key_stream.byte_offset();
            let colon_pos = skip_json_ws(raw, key_end);
            if raw.get(colon_pos) != Some(&b':') {
                return Err(ReplaceMemberError::InvalidJson);
            }
            let val_start = skip_json_ws(raw, colon_pos + 1);
            let mut val_stream =
                serde_json::Deserializer::from_slice(&raw[val_start..]).into_iter::<IgnoredAny>();
            let _ = val_stream
                .next()
                .ok_or(ReplaceMemberError::InvalidJson)?
                .map_err(|_| ReplaceMemberError::InvalidJson)?;
            let val_end = val_start + val_stream.byte_offset();
            if key == name {
                existing_val_span = Some((val_start, val_end));
            }
            last_member = Some((key_start, colon_pos, val_start, val_end));
            pos = skip_json_ws(raw, val_end);
            match raw.get(pos) {
                Some(&b',') => {
                    pos = skip_json_ws(raw, pos + 1);
                }
                Some(&b'}') => {
                    close_brace = pos;
                    break;
                }
                _ => return Err(ReplaceMemberError::InvalidJson),
            }
        }
    }

    let out = if let Some((val_start, val_end)) = existing_val_span {
        let mut out = Vec::with_capacity(raw.len() + trimmed_val.len());
        out.extend_from_slice(&raw[..val_start]);
        out.extend_from_slice(trimmed_val);
        out.extend_from_slice(&raw[val_end..]);
        out
    } else if let Some((last_key_start, last_colon_pos, last_val_start, last_val_end)) = last_member
    {
        let key_bytes =
            serde_json::to_vec(name).map_err(|_| ReplaceMemberError::InvalidReplacement)?;
        let before_key = &raw[..last_key_start];
        let indent_info = before_key.iter().rposition(|&b| b == b'\n').and_then(|nl| {
            let indent = &before_key[nl + 1..];
            indent.iter().all(|&b| matches!(b, b' ' | b'\t')).then(|| {
                let eol: &[u8] = if nl > 0 && before_key[nl - 1] == b'\r' {
                    b"\r\n"
                } else {
                    b"\n"
                };
                (eol, indent)
            })
        });
        let spaced_colon = last_val_start > last_colon_pos + 1;
        let colon_sep: &[u8] = if spaced_colon { b": " } else { b":" };
        let mut out = Vec::with_capacity(raw.len() + key_bytes.len() + trimmed_val.len() + 16);
        out.extend_from_slice(&raw[..last_val_end]);
        out.push(b',');
        if let Some((eol, indent)) = indent_info {
            out.extend_from_slice(eol);
            out.extend_from_slice(indent);
        } else if spaced_colon {
            out.push(b' ');
        }
        out.extend_from_slice(&key_bytes);
        out.extend_from_slice(colon_sep);
        out.extend_from_slice(trimmed_val);
        out.extend_from_slice(&raw[last_val_end..]);
        out
    } else {
        let key_bytes =
            serde_json::to_vec(name).map_err(|_| ReplaceMemberError::InvalidReplacement)?;
        let trailing = &raw[close_brace + 1..];
        let mut out = Vec::with_capacity(key_bytes.len() + trimmed_val.len() + trailing.len() + 16);
        if raw[..close_brace].contains(&b'\n') {
            out.extend_from_slice(b"{\n  ");
            out.extend_from_slice(&key_bytes);
            out.extend_from_slice(b": ");
            out.extend_from_slice(trimmed_val);
            out.extend_from_slice(b"\n}");
        } else {
            out.push(b'{');
            out.extend_from_slice(&key_bytes);
            out.extend_from_slice(b": ");
            out.extend_from_slice(trimmed_val);
            out.push(b'}');
        }
        out.extend_from_slice(trailing);
        out
    };

    if !matches!(decode_strict(&out), Ok(Value::Object(_))) {
        return Err(ReplaceMemberError::InvalidJson);
    }
    Ok((out, previous))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn py_eq_int_is_python_equality() {
        let one = |v: Value| py_eq_int(Some(&v), 1);
        assert!(one(serde_json::json!(1)) && one(serde_json::json!(1.0)) && one(serde_json::json!(true)));
        assert!(!one(serde_json::json!("1")) && !one(serde_json::json!(false)) && !one(Value::Null) && !one(serde_json::json!(1.5)));
        assert!(!py_eq_int(None, 1));
        assert!(py_eq_int(Some(&serde_json::json!(false)), 0) && py_eq_int(Some(&serde_json::json!(2.0)), 2));
    }

    #[test]
    fn py_eq_int_exact_beyond_f64_mantissa() {
        let two_53 = 1_i64 << 53;
        assert!(py_eq_int(Some(&serde_json::json!(9007199254740992.0)), two_53));
        assert!(!py_eq_int(Some(&serde_json::json!(9007199254740992.0)), two_53 + 1));
        assert!(!py_eq_int(Some(&serde_json::json!(9223372036854775808.0)), i64::MAX));
        assert!(py_eq_int(Some(&serde_json::json!(i64::MAX)), i64::MAX));
        assert!(py_eq_int(Some(&serde_json::json!(-9223372036854775808.0)), i64::MIN));
        assert!(!py_eq_int(Some(&serde_json::json!(-9223372036854777856.0)), i64::MIN));
        assert!(py_eq_int(Some(&serde_json::json!(i64::MIN)), i64::MIN));
        assert!(py_eq_int(Some(&serde_json::json!(-0.0)), 0));
        assert!(!py_eq_int(Some(&serde_json::json!(-0.0)), 1));
        assert!(py_eq_int(Some(&serde_json::json!(9223372036854774784.0)), 9223372036854774784));
        assert!(!py_eq_int(Some(&serde_json::json!(9223372036854774784.0)), 9223372036854774785));
    }

    #[test]
    fn py_float_is_pythons_float() {
        let f = |v: Value| py_float(Some(&v));
        assert_eq!(f(serde_json::json!(5)), Some(5.0));
        assert_eq!(f(serde_json::json!(true)), Some(1.0));
        assert_eq!(f(serde_json::json!(" 1_000.5 ")), Some(1000.5));
        assert_eq!(f(serde_json::json!("-inf")), Some(f64::NEG_INFINITY));
        for bad in [Value::Null, serde_json::json!([]), serde_json::json!({}), serde_json::json!("1__0"), serde_json::json!("x")] {
            assert_eq!(f(bad), None);
        }
        assert_eq!(py_float(None), None);
    }

    #[test]
    fn typed_round_trip_keeps_unsigned_integers_and_unicode() {
        let value = (u64::MAX, "Δ\n".to_owned(), Some(false));
        let bytes = encode(&value).unwrap();
        assert_eq!(bytes, "[18446744073709551615,\"Δ\\n\",false]".as_bytes());
        assert_eq!(
            decode::<(u64, String, Option<bool>)>(&bytes).unwrap(),
            value
        );
    }

    #[test]
    fn rejects_extra_values_and_wrong_field_types() {
        assert_eq!(decode::<u64>(b"1\n").unwrap(), 1);
        assert!(decode::<u64>(b"1 2").is_err());
        assert!(decode::<u64>(b"\"1\"").is_err());
    }

    #[test]
    fn strict_decode_rejects_duplicate_names_at_any_depth() {
        for bytes in [
            br#"{"key":1,"key":2}"#.as_slice(),
            br#"{"rows":[{"key":1,"\u006bey":2}]}"#,
            br#"{"rows":[{"a\"b:c":1,"a\u0022b:c":2}]}"#,
        ] {
            assert!(matches!(
                decode_strict(bytes),
                Err(StrictDecodeError::DuplicateMember)
            ));
        }
    }

    #[test]
    fn strict_decode_keeps_escaped_strings_and_names_local_to_each_object() {
        let bytes = br#" {"rows": [{"k":"a:\"b\\"},{"\u006b":"c:d"}],"k":"tail"} "#;
        let value = decode_strict(bytes).unwrap();
        assert_eq!(value["rows"][0]["k"], "a:\"b\\");
        assert_eq!(value["rows"][1]["k"], "c:d");
        assert_eq!(value["k"], "tail");
    }

    #[test]
    fn strict_decode_reads_serde_private_tokens_as_plain_names() {
        // serde_json's own Value decoder (raw_value is on for fs::json_cas) replaces
        // an object whose first name is this token with the JSON inside its string,
        // so {"k":1,"k":2} hid behind one counted colon. Gen3 json.loads reads the
        // bytes literally; so must the strict reader.
        let bytes = br#"{"x":{"$serde_json::private::RawValue":"{\"k\":1,\"k\":2}"}}"#;
        let value = decode_strict(bytes).unwrap();
        assert_eq!(
            value["x"]["$serde_json::private::RawValue"],
            r#"{"k":1,"k":2}"#
        );
        for bytes in [
            br#"{"$serde_json::private::RawValue":"[]"}"#.as_slice(),
            br#"{"$serde_json::private::Number":"1"}"#,
        ] {
            assert!(decode_strict(bytes).unwrap().is_object());
        }
        assert!(matches!(
            decode_strict(
                br#"{"$serde_json::private::RawValue":"1","$serde_json::private::RawValue":"2"}"#
            ),
            Err(StrictDecodeError::DuplicateMember)
        ));
    }

    #[test]
    fn strict_decode_rejects_invalid_or_trailing_json_before_inspecting_members() {
        for bytes in [br#"{"key":1,"key":2} {}"#.as_slice(), br#"{"key":"\q"}"#] {
            assert!(matches!(
                decode_strict(bytes),
                Err(StrictDecodeError::Json(_))
            ));
        }
    }

    #[test]
    fn replace_object_member_preserves_other_members_byte_for_byte() {
        let raw = concat!(
            "{\n",
            "  \"private-names\": [\"alpha\", \"\\u0062eta\"],\n",
            "  \"ratio\": 1.000,\n",
            "  \"nested\": {\"z\": 1e5, \"a\": true}\n",
            "}\n",
        );
        let (added, prev) = replace_object_member(raw.as_bytes(), "k", br#""v1""#).unwrap();
        assert_eq!(prev, None);
        assert_eq!(
            std::str::from_utf8(&added).unwrap(),
            concat!(
                "{\n",
                "  \"private-names\": [\"alpha\", \"\\u0062eta\"],\n",
                "  \"ratio\": 1.000,\n",
                "  \"nested\": {\"z\": 1e5, \"a\": true},\n",
                "  \"k\": \"v1\"\n",
                "}\n",
            )
        );

        let (updated, prev2) = replace_object_member(&added, "k", br#""v2""#).unwrap();
        assert_eq!(prev2, Some(serde_json::json!("v1")));
        assert_eq!(
            std::str::from_utf8(&updated).unwrap(),
            std::str::from_utf8(&added).unwrap().replace("\"v1\"", "\"v2\"")
        );

        let (compact, _) =
            replace_object_member(br#"{"a":1,"b":"x"}"#, "k", br#""v""#).unwrap();
        assert_eq!(compact, br#"{"a":1,"b":"x","k":"v"}"#);

        let (from_empty, _) = replace_object_member(b"{}\n", "k", br#""v""#).unwrap();
        assert_eq!(from_empty, b"{\"k\": \"v\"}\n");
    }

    #[test]
    fn replace_object_member_rejects_non_object_duplicate_and_invalid_json() {
        assert_eq!(replace_object_member(b"[]", "k", b"1"), Err(ReplaceMemberError::NotAnObject));
        assert_eq!(replace_object_member(b"\"s\"", "k", b"1"), Err(ReplaceMemberError::NotAnObject));
        assert_eq!(replace_object_member(b"{bad", "k", b"1"), Err(ReplaceMemberError::InvalidJson));
        assert_eq!(
            replace_object_member(br#"{"a":1,"a":2}"#, "k", b"1"),
            Err(ReplaceMemberError::DuplicateMember)
        );
        assert_eq!(
            replace_object_member(br#"{"a":1}"#, "k", b"bad"),
            Err(ReplaceMemberError::InvalidReplacement)
        );
    }
}