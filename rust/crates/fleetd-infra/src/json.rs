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

/// A JSON document compiled into the program (`include_str!`), read once a process: every caller of the same text
/// shares the one tree, whichever crate included it. A text that is no JSON reads null, as a missing key does.
pub fn compiled_in(text: &'static str) -> &'static Value {
    static READ: std::sync::Mutex<Vec<(&'static str, &'static Value)>> = std::sync::Mutex::new(Vec::new());
    let mut read = READ.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // Settings reads come here often: the same address answers without comparing 1.8 MB; another crate's copy is compared once.
    if let Some((_, doc)) = read.iter().find(|(have, _)| std::ptr::eq(*have, text)) {
        return doc;
    }
    let doc = match read.iter().find(|(have, _)| *have == text) {
        Some((_, doc)) => *doc,
        None => Box::leak(Box::new(serde_json::from_str(text).unwrap_or(Value::Null))),
    };
    read.push((text, doc));
    doc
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

/// Python's `bool(v)` for a JSON value: `null`, `false`, a zero, `""`, `[]` and `{}` are false; everything else is
/// true.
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

/// Python's `str(v)` (`%s`) of a `json.loads` value: `None`, `True`, a float's repr, a text as it is.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// Python's `repr(v)` (`%r`) of a `json.loads` value.
pub fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => match n.as_f64().filter(|_| n.is_f64()) {
            Some(f) => crate::pyjson::float_repr(f),
            None => n.to_string(),
        },
        Value::String(s) => crate::text::repr(s),
        Value::Array(items) => format!("[{}]", items.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(map) => {
            let members: Vec<String> = map.iter().map(|(k, v)| format!("{}: {}", crate::text::repr(k), py_repr(v))).collect();
            format!("{{{}}}", members.join(", "))
        }
    }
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

pub fn py_eq_int(value: Option<&Value>, n: i64) -> bool {
    match value {
        Some(Value::Number(x)) if x.is_f64() => x.as_f64().is_some_and(|f| f.is_finite() && f.fract() == 0.0 && (-9223372036854775808.0..9223372036854775808.0).contains(&f) && (f as i64) == n),
        Some(Value::Number(x)) => x.as_i64() == Some(n),
        Some(Value::Bool(b)) => i64::from(*b) == n,
        _ => false,
    }
}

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

/// Where one member of an object, or one element of an array, stands in the text it was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    /// The member's name. None: an element.
    pub key: Option<String>,
    /// Where it begins: at its name, or at its value.
    pub start: usize,
    pub value: std::ops::Range<usize>,
}

/// The pieces of an object or an array, for a writer that keeps the text of what it does not change, and where the closing
/// bracket stands. A name held twice is given twice. None: neither of the two, or not JSON.
pub fn pieces(raw: &[u8]) -> Option<(Vec<Piece>, usize)> {
    let open = skip_json_ws(raw, 0);
    let end = match raw.get(open) {
        Some(b'{') => b'}',
        Some(b'[') => b']',
        _ => return None,
    };
    let mut found = Vec::new();
    let mut pos = skip_json_ws(raw, open + 1);
    if raw.get(pos) == Some(&end) {
        return Some((found, pos));
    }
    loop {
        let start = pos;
        let mut key = None;
        if end == b'}' {
            let mut names = serde_json::Deserializer::from_slice(&raw[pos..]).into_iter::<String>();
            key = Some(names.next()?.ok()?);
            pos = skip_json_ws(raw, pos + names.byte_offset());
            if raw.get(pos) != Some(&b':') {
                return None;
            }
            pos = skip_json_ws(raw, pos + 1);
        }
        let mut values = serde_json::Deserializer::from_slice(&raw[pos..]).into_iter::<IgnoredAny>();
        values.next()?.ok()?;
        let value = pos..pos + values.byte_offset();
        pos = skip_json_ws(raw, value.end);
        found.push(Piece { key, start, value });
        match raw.get(pos) {
            Some(b',') => pos = skip_json_ws(raw, pos + 1),
            Some(last) if *last == end => return Some((found, pos)),
            _ => return None,
        }
    }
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

    let (members, close_brace) = pieces(raw).ok_or(ReplaceMemberError::InvalidJson)?;
    let existing_val_span = members.iter().find(|m| m.key.as_deref() == Some(name)).map(|m| (m.value.start, m.value.end));
    let last_member = members.last().map(|m| (m.start, m.value.start, m.value.end));

    let out = if let Some((val_start, val_end)) = existing_val_span {
        let mut out = Vec::with_capacity(raw.len() + trimmed_val.len());
        out.extend_from_slice(&raw[..val_start]);
        out.extend_from_slice(trimmed_val);
        out.extend_from_slice(&raw[val_end..]);
        out
    } else if let Some((last_key_start, last_val_start, last_val_end)) = last_member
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
        let spaced_colon = raw[last_val_start - 1] != b':';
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

/// One string as Go's encoding/json writes it, HTML characters escaped.
fn go_string(text: &str, out: &mut Vec<u8>) {
    out.push(b'"');
    for c in text.chars() {
        match c {
            '"' => out.extend_from_slice(br#"\""#),
            '\\' => out.extend_from_slice(br"\\"),
            '\n' => out.extend_from_slice(br"\n"),
            '\r' => out.extend_from_slice(br"\r"),
            '\t' => out.extend_from_slice(br"\t"),
            '\u{8}' => out.extend_from_slice(br"\b"),
            '\u{c}' => out.extend_from_slice(br"\f"),
            '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => out.extend_from_slice(format!("\\u{:04x}", c as u32).as_bytes()),
            c if c < ' ' => out.extend_from_slice(format!("\\u{:04x}", c as u32).as_bytes()),
            c => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    out.push(b'"');
}

/// Go's compaction of one raw value: no space outside strings, and the HTML characters escaped inside them.
fn go_compact(raw: &str, out: &mut Vec<u8>) {
    let (mut quoted, mut escaped) = (false, false);
    for c in raw.chars() {
        if !quoted && matches!(c, ' ' | '\t' | '\n' | '\r') {
            continue;
        }
        if matches!(c, '<' | '>' | '&' | '\u{2028}' | '\u{2029}') {
            out.extend_from_slice(format!("\\u{:04x}", c as u32).as_bytes());
        } else {
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        }
        quoted ^= c == '"' && !escaped;
        escaped = quoted && c == '\\' && !escaped;
    }
}

/// The object with its member `name` cut to `{"head":..,"bytes":..,"sha256":..}` where that member's own text passes
/// `over` bytes: byte for byte the hook client's cap (go/client/cmd/fleet current_hook_frame_cap.go capHookPayload, a Go map
/// of raw values: keys sorted, the last of a repeated key standing, values compacted). Some(None): it fits as it is.
/// None: not an object in UTF-8.
pub fn go_cut_member(raw: &[u8], name: &str, over: usize) -> Option<Option<Vec<u8>>> {
    let text = std::str::from_utf8(raw).ok()?;
    let members: std::collections::BTreeMap<String, &str> =
        pieces(raw)?.0.into_iter().map(|p| p.key.map(|key| (key, &text[p.value]))).collect::<Option<_>>()?;
    let Some(long) = members.get(name).filter(|value| value.len() > over) else { return Some(None) };
    let mut head = over;
    while !long.is_char_boundary(head) {
        head -= 1;
    }
    let mut out = vec![b'{'];
    for (i, (key, value)) in members.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        go_string(key, &mut out);
        out.push(b':');
        if key == name {
            out.extend_from_slice(br#"{"head":"#);
            go_string(&long[..head], &mut out);
            out.extend_from_slice(br#","bytes":"#);
            out.extend_from_slice(long.len().to_string().as_bytes());
            out.extend_from_slice(br#","sha256":"#);
            go_string(&crate::crypto::sha256_hex(long.as_bytes()), &mut out);
            out.push(b'}');
        } else {
            go_compact(value, &mut out);
        }
    }
    out.push(b'}');
    Some(Some(out))
}

/// Put `"key":value` last into an encoded, non-empty object, `value` as its own bytes. `key` needs no escaping.
pub fn append_member(object: &mut Vec<u8>, key: &str, value: &[u8]) {
    object.pop();
    object.extend_from_slice(b",\"");
    object.extend_from_slice(key.as_bytes());
    object.extend_from_slice(b"\":");
    object.extend_from_slice(value);
    object.push(b'}');
}

/// Incremental character-by-character skipper for a streamed JSON object (`{...}`),
/// tracking string quoting, escapes, and nested object depth across chunk boundaries.
#[derive(Clone, Debug, Default)]
pub struct JsonObjectSkipper {
    depth: usize,
    in_str: bool,
    escape: bool,
}

impl JsonObjectSkipper {
    /// Start skipping at an opening `{`.
    pub fn start(&mut self) {
        self.depth = 1;
        self.in_str = false;
        self.escape = false;
    }

    /// True while inside an unclosed JSON object.
    pub fn active(&self) -> bool {
        self.depth > 0
    }

    /// Feed one character while [`Self::active`]; returns `true` when the closing `}` finishes the object.
    pub fn step(&mut self, ch: char) -> bool {
        if self.depth == 0 {
            return false;
        }
        if self.in_str {
            if self.escape {
                self.escape = false;
            } else if ch == '\\' {
                self.escape = true;
            } else if ch == '"' {
                self.in_str = false;
            }
            return false;
        }
        match ch {
            '"' => self.in_str = true,
            '{' => self.depth += 1,
            '}' => {
                self.depth = self.depth.saturating_sub(1);
                return self.depth == 0;
            }
            _ => {}
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn strict_decode_reads_serde_private_tokens_as_plain_names() {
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
            let value = decode_strict(bytes).unwrap();
            assert!(value.is_object());
            assert_eq!(serde_json::from_slice::<Value>(bytes).unwrap(), value);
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
