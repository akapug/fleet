//! Python's json where its bytes are the contract (a row's text is signed as written): `json.loads` keeps an object's keys
//! in the order they came (a repeated key keeps its first place and its last value), and `json.dumps(v, separators=(",", ":"))`
//! writes them back in that order with ensure_ascii: every character outside space..~ is escaped, as \uXXXX (a surrogate pair
//! past the BMP), and a float is written as Python's repr writes it.

/// One JSON value as Python holds it.
#[derive(Clone, Debug, PartialEq)]
pub enum PyJson {
    Null,
    Bool(bool),
    /// An integer's digits, as Python's int prints them.
    Int(String),
    Float(f64),
    Str(String),
    Array(Vec<PyJson>),
    Object(Vec<(String, PyJson)>),
}

impl PyJson {
    /// `d[key] = value`: in place when the key is there, else at the end. Not an object: nothing.
    pub fn set(&mut self, key: &str, value: PyJson) {
        if let PyJson::Object(pairs) = self {
            match pairs.iter_mut().find(|(k, _)| k == key) {
                Some(slot) => slot.1 = value,
                None => pairs.push((key.to_string(), value)),
            }
        }
    }

    pub fn str(s: &str) -> PyJson {
        PyJson::Str(s.to_string())
    }
}

impl PyJson {
    /// An object from its pairs, in their order.
    pub fn obj<const N: usize>(pairs: [(&str, PyJson); N]) -> PyJson {
        PyJson::Object(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    pub fn int(n: i64) -> PyJson {
        PyJson::Int(n.to_string())
    }

    /// A text, or null.
    pub fn opt(s: Option<&str>) -> PyJson {
        s.map_or(PyJson::Null, PyJson::str)
    }

    /// The member at `key` of an object.
    pub fn get(&self, key: &str) -> Option<&PyJson> {
        match self {
            PyJson::Object(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            PyJson::Str(s) => Some(s),
            _ => None,
        }
    }
}

/// A `serde_json` value as Python holds it: an object keeps the map's (sorted) order, an integer its digits.
impl From<&serde_json::Value> for PyJson {
    fn from(value: &serde_json::Value) -> PyJson {
        use serde_json::Value as V;
        match value {
            V::Null => PyJson::Null,
            V::Bool(b) => PyJson::Bool(*b),
            V::Number(n) if n.is_f64() => PyJson::Float(n.as_f64().unwrap_or(0.0)),
            V::Number(n) => PyJson::Int(n.to_string()),
            V::String(s) => PyJson::Str(s.clone()),
            V::Array(items) => PyJson::Array(items.iter().map(PyJson::from).collect()),
            V::Object(map) => PyJson::Object(map.iter().map(|(k, v)| (k.clone(), PyJson::from(v))).collect()),
        }
    }
}

/// `json.loads`, or None where Python would raise (or would hold a lone surrogate, which a Rust string cannot).
pub fn loads(text: &str) -> Option<PyJson> {
    let mut p = Parser {
        s: text,
        b: text.as_bytes(),
        i: 0,
        strict: false,
    };
    p.ws();
    let v = p.value(0)?;
    p.ws();
    (p.i == p.b.len()).then_some(v)
}

/// `json.loads` under the authority-file contract (`pk.json_from_bytes(strict=True)` plus the
/// `json.dumps(..., allow_nan=False)` round-trip `registry._checked_registry` ends with): a repeated
/// object key is no value (Python's `unique_fields` hook), and neither are the non-finite constants
/// `allow_nan=False` refuses. Order and every other Python-faithful spelling are `loads`'s own.
pub fn loads_strict(text: &str) -> Option<PyJson> {
    let mut p = Parser {
        s: text,
        b: text.as_bytes(),
        i: 0,
        strict: true,
    };
    p.ws();
    let v = p.value(0)?;
    p.ws();
    (p.i == p.b.len()).then_some(v)
}

/// `json.dumps(value, separators=(",", ":"))`.
pub fn dumps(value: &PyJson) -> String {
    let mut out = String::new();
    dump(value, &mut out, None, 0, false, true);
    out
}

/// `json.dumps(value, separators=(",", ":"), ensure_ascii=False)`: compact, ordered, and non-ASCII stays literal UTF-8 (control characters below space are still \uXXXX).
pub fn dumps_utf8(value: &PyJson) -> String {
    let mut out = String::new();
    dump(value, &mut out, None, 0, false, false);
    out
}

/// Ordered UTF-8 object with one member per line and compact member values. The optional
/// named object is expanded one level too (for catalogs with an entries map).
pub fn dumps_object_rows_utf8(members: &[(String, PyJson)], entries_field: Option<&str>) -> String {
    fn rows(out: &mut String, members: &[(String, PyJson)], depth: usize, entries_field: Option<&str>) {
        out.push('{');
        for (i, (key, value)) in members.iter().enumerate() {
            if i != 0 {
                out.push(',');
            }
            newline(out, Some(2), depth + 1);
            dump_str(key, out, false);
            out.push_str(": ");
            match value {
                PyJson::Object(entries) if entries_field == Some(key.as_str()) => {
                    rows(out, entries, depth + 1, None);
                }
                value => dump(value, out, None, 0, false, false),
            }
        }
        newline(out, Some(2), depth);
        out.push('}');
    }

    let mut out = String::new();
    rows(&mut out, members, 0, entries_field);
    out.push('\n');
    out
}

/// `json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False)`: the canonical bytes a notary core hashes
/// and signs (its `canon`). Keys in code-point order, every character but `"`, `\` and the C0 controls written as it is.
pub fn dumps_canon(value: &PyJson) -> String {
    fn go(value: &PyJson, out: &mut String) {
        match value {
            PyJson::Str(s) => esc_raw(s, out),
            PyJson::Array(items) => {
                out.push('[');
                for (n, item) in items.iter().enumerate() {
                    if n > 0 {
                        out.push(',');
                    }
                    go(item, out);
                }
                out.push(']');
            }
            PyJson::Object(pairs) => {
                let mut sorted: Vec<&(String, PyJson)> = pairs.iter().collect();
                sorted.sort_by(|a, b| a.0.cmp(&b.0));
                out.push('{');
                for (n, (k, v)) in sorted.into_iter().enumerate() {
                    if n > 0 {
                        out.push(',');
                    }
                    esc_raw(k, out);
                    out.push(':');
                    go(v, out);
                }
                out.push('}');
            }
            other => dump(other, out, None, 0, false, false),
        }
    }
    fn esc_raw(s: &str, out: &mut String) {
        out.push('"');
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{8}' => out.push_str("\\b"),
                '\u{c}' => out.push_str("\\f"),
                '\u{0}'..='\u{1f}' => out.push_str(&format!("\\u{:04x}", c as u32)),
                _ => out.push(c),
            }
        }
        out.push('"');
    }
    let mut out = String::new();
    go(value, &mut out);
    out
}

/// `json.dumps(value)`: Python's default separators, ", " between items and ": " after a key.
pub fn dumps_spaced(value: &PyJson) -> String {
    let mut out = String::new();
    dump(value, &mut out, None, 0, true, true);
    out
}

/// `json.dumps(value, ensure_ascii=False)`: Python's default separators, non-ASCII literal UTF-8.
pub fn dumps_spaced_utf8(value: &PyJson) -> String {
    let mut out = String::new();
    dump(value, &mut out, None, 0, true, false);
    out
}

/// `json.dumps(value, indent=n)`, preserving the source objects' key order.
pub fn dumps_indented(value: &PyJson, indent: usize) -> String {
    let mut out = String::new();
    dump(value, &mut out, Some(indent), 0, false, true);
    out
}

/// `json.dumps(value, indent=n, ensure_ascii=False)`, preserving the source objects' key order (`pk.write_json`).
pub fn dumps_indented_utf8(value: &PyJson, indent: usize) -> String {
    let mut out = String::new();
    dump(value, &mut out, Some(indent), 0, false, false);
    out
}

fn dump(
    value: &PyJson,
    out: &mut String,
    indent: Option<usize>,
    depth: usize,
    spaced: bool,
    ascii: bool,
) {
    let between = if spaced { ", " } else { "," };
    match value {
        PyJson::Null => out.push_str("null"),
        PyJson::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        PyJson::Int(d) => out.push_str(d),
        PyJson::Float(f) => out.push_str(&float_repr(*f)),
        PyJson::Str(s) => dump_str(s, out, ascii),
        PyJson::Array(items) => {
            out.push('[');
            for (n, item) in items.iter().enumerate() {
                if n > 0 {
                    out.push_str(between);
                }
                newline(out, indent, depth + 1);
                dump(item, out, indent, depth + 1, spaced, ascii);
            }
            if !items.is_empty() {
                newline(out, indent, depth);
            }
            out.push(']');
        }
        PyJson::Object(pairs) => {
            out.push('{');
            for (n, (k, v)) in pairs.iter().enumerate() {
                if n > 0 {
                    out.push_str(between);
                }
                newline(out, indent, depth + 1);
                dump_str(k, out, ascii);
                out.push(':');
                if indent.is_some() || spaced {
                    out.push(' ');
                }
                dump(v, out, indent, depth + 1, spaced, ascii);
            }
            if !pairs.is_empty() {
                newline(out, indent, depth);
            }
            out.push('}');
        }
    }
}

fn newline(out: &mut String, indent: Option<usize>, depth: usize) {
    if let Some(n) = indent {
        out.push('\n');
        out.extend(std::iter::repeat_n(' ', n * depth));
    }
}

fn dump_str(s: &str, out: &mut String, ascii: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            // ensure_ascii=False: every character at or above space stays
            // literal UTF-8; only the sub-space remainder is \uXXXX.
            c if !ascii && (c as u32) >= 0x20 => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for u in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{:04x}", u));
                }
            }
        }
    }
    out.push('"');
}

/// Python's `float.__repr__`: the shortest digits that read back, positional for exponents -4..16, else d.ddde+XX.
/// Python's `bool(v)` for a `PyJson`: `null`, `false`, a zero, `""`, `[]` and `{}` are false;
/// everything else is true. A Python integer is true for any spelling of zero (`"0"`, `"00"`,
/// `"-0"`) and false otherwise, so the digits are read rather than compared to one literal.
pub fn truthy(v: &PyJson) -> bool {
    match v {
        PyJson::Null => false,
        PyJson::Bool(b) => *b,
        PyJson::Int(digits) => digits.trim_start_matches('-').bytes().any(|c| c != b'0'),
        PyJson::Float(f) => *f != 0.0,
        PyJson::Str(s) => !s.is_empty(),
        PyJson::Array(a) => !a.is_empty(),
        PyJson::Object(o) => !o.is_empty(),
    }
}

/// `truthy` for a member that may be absent, Python's `bool(d.get(key))` and `bool(None)`.
pub fn truthy_opt(v: Option<&PyJson>) -> bool {
    v.is_some_and(truthy)
}

/// A number word the Fleet lines print: a whole number (`x.fract() == 0.0`) with magnitude below 1e15 prints as an integer (`85`, not `85.0`); anything else prints as Rust's `{x}` (`0.1`).
pub fn num_word(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e15 { format!("{}", x as i64) } else { format!("{x}") }
}

pub fn float_repr(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    let sci = format!("{f:e}");
    let (mant, exp) = sci.split_once('e').unwrap_or((sci.as_str(), "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let (sign, mant) = mant.strip_prefix('-').map_or(("", mant), |m| ("-", m));
    let digits: String = mant.chars().filter(char::is_ascii_digit).collect();
    if (-4..16).contains(&exp) {
        let point = exp + 1;
        let body = if point <= 0 {
            format!("0.{}{digits}", "0".repeat((-point) as usize))
        } else if point as usize >= digits.len() {
            format!("{digits}{}.0", "0".repeat(point as usize - digits.len()))
        } else {
            format!("{}.{}", &digits[..point as usize], &digits[point as usize..])
        };
        return format!("{sign}{body}");
    }
    let m = if digits.len() > 1 { format!("{}.{}", &digits[..1], &digits[1..]) } else { digits };
    format!("{sign}{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
}

/// How many bytes at the start of `b` a JSON string holds as they are written: up to a quote, a backslash or a control
/// character. Eight at a time, since most of a catalog is prose: a byte is marked by the borrow that subtracting makes, and
/// the lowest mark is always a true one.
fn plain_run(b: &[u8]) -> usize {
    const ONE: u64 = 0x0101_0101_0101_0101;
    const TOP: u64 = 0x8080_8080_8080_8080;
    let mut n = 0;
    while let Some(&[a, c, d, e, f, g, h, i]) = b.get(n..n + 8) {
        let w = u64::from_le_bytes([a, c, d, e, f, g, h, i]);
        let (quote, slash) = (w ^ (ONE * 0x22), w ^ (ONE * 0x5c));
        let hit = (quote.wrapping_sub(ONE) & !quote | slash.wrapping_sub(ONE) & !slash | w.wrapping_sub(ONE * 0x20) & !w) & TOP;
        if hit != 0 {
            return n + hit.trailing_zeros() as usize / 8;
        }
        n += 8;
    }
    while b.get(n).is_some_and(|c| !matches!(c, 0..=0x1f | b'"' | b'\\')) {
        n += 1;
    }
    n
}

/// Past this many members an object finds a repeated key through an index: a settings catalog holds thousands, and one look
/// through all of them a member was a quarter of its reading.
const INDEXED_MEMBERS: usize = 32;

struct Parser<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
    strict: bool,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.b.get(self.i).is_some_and(|c| matches!(c, b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn eat(&mut self, lit: &str) -> bool {
        if self.b[self.i..].starts_with(lit.as_bytes()) {
            self.i += lit.len();
            return true;
        }
        false
    }

    fn value(&mut self, depth: usize) -> Option<PyJson> {
        if depth > 512 {
            return None;
        }
        match *self.b.get(self.i)? {
            b'{' => {
                self.i += 1;
                let mut out: Vec<(String, PyJson)> = Vec::new();
                let mut index = std::collections::HashMap::new();
                self.ws();
                if self.eat("}") {
                    return Some(PyJson::Object(out));
                }
                loop {
                    self.ws();
                    let k = self.string()?;
                    self.ws();
                    if !self.eat(":") {
                        return None;
                    }
                    self.ws();
                    let v = self.value(depth + 1)?;
                    let held = if out.len() < INDEXED_MEMBERS {
                        out.iter().position(|(have, _)| *have == k)
                    } else {
                        if index.is_empty() {
                            index.extend(out.iter().enumerate().map(|(at, (have, _))| (have.clone(), at)));
                        }
                        index.get(&k).copied()
                    };
                    match held {
                        Some(_) if self.strict => return None,
                        Some(at) => out[at].1 = v,
                        None => {
                            if !index.is_empty() {
                                index.insert(k.clone(), out.len());
                            }
                            out.push((k, v));
                        }
                    }
                    self.ws();
                    if self.eat("}") {
                        return Some(PyJson::Object(out));
                    }
                    if !self.eat(",") {
                        return None;
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut out = Vec::new();
                self.ws();
                if self.eat("]") {
                    return Some(PyJson::Array(out));
                }
                loop {
                    self.ws();
                    out.push(self.value(depth + 1)?);
                    self.ws();
                    if self.eat("]") {
                        return Some(PyJson::Array(out));
                    }
                    if !self.eat(",") {
                        return None;
                    }
                }
            }
            b'"' => self.string().map(PyJson::Str),
            b't' if self.eat("true") => Some(PyJson::Bool(true)),
            b'f' if self.eat("false") => Some(PyJson::Bool(false)),
            b'n' if self.eat("null") => Some(PyJson::Null),
            b'N' if self.strict => None,
            b'I' if self.strict => None,
            b'-' if self.strict && self.b[self.i..].starts_with(b"-Infinity") => None,
            b'N' if self.eat("NaN") => Some(PyJson::Float(f64::NAN)),
            b'I' if self.eat("Infinity") => Some(PyJson::Float(f64::INFINITY)),
            b'-' if self.eat("-Infinity") => Some(PyJson::Float(f64::NEG_INFINITY)),
            _ => match self.number()? {
                PyJson::Float(f) if self.strict && !f.is_finite() => None,
                v => Some(v),
            },
        }
    }

    fn number(&mut self) -> Option<PyJson> {
        let start = self.i;
        let neg = self.eat("-");
        let int_start = self.i;
        match self.b.get(self.i)? {
            b'0' => self.i += 1,
            b'1'..=b'9' => {
                while self.b.get(self.i).is_some_and(u8::is_ascii_digit) {
                    self.i += 1;
                }
            }
            _ => return None,
        }
        let int_end = self.i;
        let mut float = false;
        if self.b.get(self.i) == Some(&b'.') && self.b.get(self.i + 1).is_some_and(u8::is_ascii_digit) {
            float = true;
            self.i += 1;
            while self.b.get(self.i).is_some_and(u8::is_ascii_digit) {
                self.i += 1;
            }
        }
        if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
            let save = self.i;
            self.i += 1;
            if matches!(self.b.get(self.i), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if self.b.get(self.i).is_some_and(u8::is_ascii_digit) {
                float = true;
                while self.b.get(self.i).is_some_and(u8::is_ascii_digit) {
                    self.i += 1;
                }
            } else {
                self.i = save;
            }
        }
        let text = std::str::from_utf8(&self.b[start..self.i]).ok()?;
        if float {
            return text.parse::<f64>().ok().map(PyJson::Float);
        }
        let digits = std::str::from_utf8(&self.b[int_start..int_end]).ok()?;
        Some(PyJson::Int(if neg && digits != "0" { format!("-{digits}") } else { digits.to_string() }))
    }

    fn hex4(&mut self) -> Option<u32> {
        let bytes = self.b.get(self.i..self.i + 4)?;
        if !bytes.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        let s = std::str::from_utf8(bytes).ok()?;
        self.i += 4;
        u32::from_str_radix(s, 16).ok()
    }

    fn string(&mut self) -> Option<String> {
        if !self.eat("\"") {
            return None;
        }
        let mut out = String::new();
        loop {
            let run = plain_run(&self.b[self.i..]);
            out.push_str(self.s.get(self.i..self.i + run)?);
            self.i += run;
            match *self.b.get(self.i)? {
                b'"' => {
                    self.i += 1;
                    return Some(out);
                }
                b'\\' => {
                    self.i += 1;
                    let e = *self.b.get(self.i)?;
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            let code = if (0xd800..0xdc00).contains(&hi) && self.b[self.i..].starts_with(b"\\u") {
                                let save = self.i;
                                self.i += 2;
                                let lo = self.hex4()?;
                                if (0xdc00..0xe000).contains(&lo) {
                                    0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00)
                                } else {
                                    self.i = save;
                                    hi
                                }
                            } else {
                                hi
                            };
                            out.push(char::from_u32(code)?);
                        }
                        _ => return None,
                    }
                }
                // A control character: nothing else ends a run.
                _ => return None,
            }
        }
    }
}

/// `json.dumps(value, indent=indent, sort_keys=sort)` over a serde value: Python's default separators (", " and ": ", or
/// "," and a newline with an indent) and ensure_ascii. Floats print as Python's repr.
pub fn dumps_value(value: &serde_json::Value, indent: Option<usize>, sort: bool) -> String {
    let mut out = String::new();
    dump_serde(value, indent, (", ", ": "), true, sort, 0, &mut out);
    out
}

fn dump_serde(v: &serde_json::Value, indent: Option<usize>, seps: (&str, &str), ascii: bool, sort: bool, depth: usize, out: &mut String) {
    use serde_json::Value as V;
    let (open_sep, item_sep, close) = match indent {
        Some(n) => (format!("\n{}", " ".repeat(n * (depth + 1))), format!(",\n{}", " ".repeat(n * (depth + 1))), format!("\n{}", " ".repeat(n * depth))),
        None => (String::new(), seps.0.to_string(), String::new()),
    };
    match v {
        V::Null => out.push_str("null"),
        V::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        V::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => out.push_str(&i.to_string()),
            (_, Some(u), _) => out.push_str(&u.to_string()),
            (_, _, Some(f)) => out.push_str(&float_repr(f)),
            _ => out.push_str("null"),
        },
        V::String(s) => dump_str(s, out, ascii),
        V::Array(a) if a.is_empty() => out.push_str("[]"),
        V::Array(a) => {
            out.push('[');
            out.push_str(&open_sep);
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(&item_sep);
                }
                dump_serde(x, indent, seps, ascii, sort, depth + 1, out);
            }
            out.push_str(&close);
            out.push(']');
        }
        V::Object(m) if m.is_empty() => out.push_str("{}"),
        V::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            if sort {
                keys.sort();
            }
            out.push('{');
            out.push_str(&open_sep);
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(&item_sep);
                }
                dump_str(k, out, ascii);
                out.push_str(seps.1);
                dump_serde(&m[k], indent, seps, ascii, sort, depth + 1, out);
            }
            out.push_str(&close);
            out.push('}');
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_order_escaping_and_floats_are_pythons() {
        let mut v = loads(r#" {"round": 1, "tip": "ab", "kind": "best", "seat": "s\u00e9at", "x": 1.50, "y": 1e20, "z": -0} "#).unwrap();
        v.set("family", PyJson::str("claude"));
        v.set("kind", PyJson::str("built"));
        assert_eq!(dumps(&v), r#"{"round":1,"tip":"ab","kind":"built","seat":"s\u00e9at","x":1.5,"y":1e+20,"z":0,"family":"claude"}"#);
        assert_eq!(dumps(&PyJson::str("a\u{7f}\u{1f600}\"\\\n")), r#""a\u007f\ud83d\ude00\"\\\n""#);
        assert_eq!(float_repr(0.0001), "0.0001");
        assert_eq!(float_repr(0.00001), "1e-05");
        assert_eq!(float_repr(1234567890123456.0), "1234567890123456.0");
        assert_eq!(float_repr(12345678901234567.0), "1.2345678901234568e+16");
        assert_eq!(loads("{\"a\":1} x"), None);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn loads_and_loads_strict_reject_signed_unicode_escapes() {
        for bad in [
            r#""\u+041""#,
            r#""\u+000""#,
            r#""\u-041""#,
            r#"{"k":"\u+041"}"#,
        ] {
            assert_eq!(loads(bad), None, "loads must reject {bad}");
            assert_eq!(loads_strict(bad), None, "loads_strict must reject {bad}");
        }
        assert_eq!(loads_strict(r#""\u0041""#), Some(PyJson::str("A")));
    }
}
