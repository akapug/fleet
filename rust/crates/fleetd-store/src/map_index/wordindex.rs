//! The word-extraction laws the map index's folds run, vendored inside duty 11's port of
//! `fleetd/agentmap.py` (gen4 `fleetd-wordindex` row.rs/tokens.rs/ts.rs/words.rs + fleetd-chat
//! pyfloat.rs). The gen4 crate is duty 9's ledger cone; until it lands, the map index carries the
//! four pieces it calls — `row_words`, `WORD_CHARS`, `parse_ts_epoch`, `words_blob_*` — here, byte
//! for byte where the source allows. When duty 9's crate lands, this module is the dedupe point.
//!
//! The rules ported verbatim:
//! - a word is a maximal run of TERM characters `[a-z0-9_./#:@+-]` cut at WORD_CHARS (40) bytes,
//!   plus, for every punctuation character inside a run that is followed by at least one term
//!   character, the run of term characters after it cut at 40 (`agentmap._TERM` + `agentmap._INNER`);
//! - `row_words` is `json.loads` -> dict-only -> `str(text or "")` -> the escape-aware intersection
//!   of the text's words with the raw line's words (`agentmap.row_words`);
//! - `parse_ts_epoch` is Python's strip, then fleetd-infra time.rs `parse_ts_epoch` (gen3
//!   `fleetd/pk.py`'s one copy: one trailing `Z`, the `24:00` end-of-day arm, the three `time.strptime`
//!   formats with `_strptime`'s field patterns and calendar validation);
//! - text is decoded `utf-8`/`replace` then lowercased before tokenizing, as every Python call site
//!   does.
//!
//! Gen5 substitutions, named:
//! - `json.loads` is `serde_json`: a JSON integer wider than u64/i64 reads None where Python keeps
//!   a bigint (no fleet chat row carries one), `NaN`/`Infinity` literals read None where Python
//!   parses them (no fleet chat row carries one), and a UTF-16/32 BOM'd row reads torn (the gen4
//!   port's documented edge, unchanged);
//! - `Json::Int(digits)` (Python's arbitrary-precision int text) reads through serde's i64/u64 —
//!   `str()` of either is the same digits for every value serde holds;
//! - `Json::Float` `str()` goes through the CPython `repr(float)` port below (`pyfloat`), the same
//!   function gen4's row.rs calls.

use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashSet;

// ---------------------------------------------------------------- tokens (gen4 tokens.rs, verbatim)

/// `agentmap.WORD_CHARS`: the longest word the index keeps.
pub const WORD_CHARS: usize = 40;

/// `agentmap.TERM_PUNCT`: the punctuation a term carries; inside `_TERM_CHARS` it is what
/// `_INNER` cuts word starts after.
const TERM_PUNCT: &[u8] = b"_./#:@+-";

/// `_TERM_CHARS` = `a-z0-9` + TERM_PUNCT. Lowercase ASCII only: every call site lowercases first,
/// exactly as the Python regex sees it.
#[inline]
pub fn is_term(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || TERM_PUNCT.contains(&b)
}

#[inline]
fn is_punct(b: u8) -> bool {
    TERM_PUNCT.contains(&b)
}

/// `agentmap.words_of`'s set over `low` — the UTF-8 bytes of text the caller decoded (`utf-8`/
/// `replace`) and lowercased. Members are slices of `low`, deduplicated by content.
pub fn words_of_lowered(low: &[u8]) -> HashSet<&[u8]> {
    let mut out = HashSet::new();
    let n = low.len();
    let mut i = 0usize;
    while i < n {
        if !is_term(low[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && is_term(low[i]) {
            i += 1;
        }
        let end = i;
        // `_TERM.findall`: the whole run, cut at WORD_CHARS.
        out.insert(&low[start..start + (end - start).min(WORD_CHARS)]);
        // `_INNER.findall`: after each punctuation character with at least one term character
        // behind it, the following run cut at WORD_CHARS. A punct at the run's end has none
        // behind it and yields nothing.
        for p in start..end {
            if is_punct(low[p]) && p + 1 < end {
                out.insert(&low[p + 1..(p + 1 + WORD_CHARS).min(end)]);
            }
        }
    }
    out
}

/// The reply wordblob: members sorted (deterministic), single-space joined. Words are term
/// characters — never whitespace — so the Python side's `blob.split()` rebuilds the set exactly.
pub fn join(set: &HashSet<&[u8]>) -> Vec<u8> {
    let mut words: Vec<&[u8]> = set.iter().copied().collect();
    words.sort_unstable();
    let mut out = Vec::new();
    for (i, w) in words.iter().enumerate() {
        if i > 0 {
            out.push(b' ');
        }
        out.extend_from_slice(w);
    }
    out
}

// ---------------------------------------------------------------- words (gen4 words.rs, verbatim)

/// The space-joined wordblob for `data` as the fold reads it.
pub fn words_blob_bytes(data: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(data);
    words_blob_str(&text)
}

/// The wordblob of `text` — a `&str` the caller already decoded.
pub fn words_blob_str(text: &str) -> Vec<u8> {
    let lowered = text.to_lowercase();
    join(&words_of_lowered(lowered.as_bytes()))
}

// ---------------------------------------------------------------- pyfloat (gen4 fleetd-chat pyfloat.rs, verbatim)

/// CPython `repr(float)` / `json.dumps(float)` formatting, std-only. `json.dumps` writes a float
/// with `float_repr_style == "short"`: the shortest digit string that round-trips, laid out fixed
/// when the decimal point lands in `-4 < decpt <= 16` and exponential otherwise, with the exponent
/// signed and padded to at least two digits (`1e-05`, `1e+16`, `100.0`, `-0.0`). Rust's `{:+e}`
/// gives the same shortest digits; this module re-lays them out the way `pystrtod.format_float_short`
/// does.
mod pyfloat {
    /// `repr(x)` for a finite f64, Python style.
    pub fn repr(x: f64) -> String {
        if x.is_nan() {
            return "NaN".to_string();
        }
        if x.is_infinite() {
            return if x < 0.0 { "-Infinity" } else { "Infinity" }.to_string();
        }
        if x == 0.0 {
            // Python keeps the sign of zero: repr(-0.0) == '-0.0'.
            return if x.is_sign_negative() { "-0.0" } else { "0.0" }.to_string();
        }
        let neg = x < 0.0;
        // {:e} is the shortest round-trip mantissa: "d", "d.ddd", "1.5e-7".
        let sci = format!("{:e}", x.abs());
        let (mantissa, exp) = sci.split_once('e').unwrap();
        let exp: i32 = exp.parse().unwrap();
        let digits: String = mantissa.chars().filter(|c| c.is_ascii_digit()).collect();
        // value = 0.digits * 10^decpt  (mantissa d.ddd * 10^exp = digits * 10^(exp+1-len))
        let decpt = exp + 1;
        let body = if decpt <= -4 || decpt > 16 {
            // exponential: d[.ddd]e±XX, exponent at least two digits
            let mut out = String::new();
            out.push_str(&digits[..1]);
            if digits.len() > 1 {
                out.push('.');
                out.push_str(&digits[1..]);
            }
            let e = decpt - 1;
            out.push('e');
            out.push(if e < 0 { '-' } else { '+' });
            let ae = e.abs();
            if ae < 10 {
                out.push('0');
            }
            out.push_str(&ae.to_string());
            out
        } else if decpt <= 0 {
            // 0.000ddd
            let mut out = String::from("0.");
            for _ in 0..-decpt {
                out.push('0');
            }
            out.push_str(&digits);
            out
        } else if decpt as usize >= digits.len() {
            // ddd000.0
            let mut out = digits.clone();
            for _ in 0..(decpt as usize - digits.len()) {
                out.push('0');
            }
            out.push_str(".0");
            out
        } else {
            // dd.ddd
            let at = decpt as usize;
            format!("{}.{}", &digits[..at], &digits[at..])
        };
        if neg {
            format!("-{}", body)
        } else {
            body
        }
    }
}

// ---------------------------------------------------------------- ts (gen4 fleetd-wordindex ts.rs, adapted)

/// `parse_ts_epoch(value)`: the epoch, or None. Only a JSON string is a timestamp; every other
/// value is None, as `isinstance(value, str)` gates it in Python.
pub fn parse_ts_epoch(value: Option<&Value>) -> Option<i64> {
    let Some(Value::String(s)) = value else { return None };
    fleetd_infra::time::parse_ts_epoch(s.trim_matches(py_space)).map(|epoch| epoch as i64)
}

/// `parse_ts_epoch` on an already-extracted string (the chat fold's `m.get("ts")` Str arm). gen3 pk.parse_ts_epoch is
/// fleetd-infra time.rs `parse_ts_epoch`, the one copy; Python's `str.strip` set, `\x1c`-`\x1f` with it, first.
pub fn parse_ts_epoch_str(s: &str) -> Option<i64> {
    fleetd_infra::time::parse_ts_epoch(s.trim_matches(py_space)).map(|epoch| epoch as i64)
}

/// `str.strip`'s character set: Python `isspace` is Unicode White_Space plus `\x1c`-`\x1f` (which
/// Rust's `char::is_whitespace` lacks).
fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

// ---------------------------------------------------------------- row (gen4 fleetd-wordindex row.rs, serde_json)

/// What `row_words` answers for one raw row (no trailing newline).
pub enum Row {
    /// Not a JSON object (or not decodable): the fold skips it, as `row_words(...) is None` does.
    NotRow,
    /// The Python fold must compute this row itself (`str()` of a non-scalar `text`). Rare-to-never
    /// on fleet rows; counted, never silently different.
    Fallback,
    /// (stamp, wordblob): stamp is `pk.parse_ts_epoch(m.get("ts"))` — None maps to the fold's NaN
    /// exactly as the Python tuple does; the blob is the word set space-joined (`join`), empty set
    /// -> empty blob.
    Ok { ts: Option<i64>, blob: Vec<u8> },
}

/// `row_words(raw)`.
pub fn row_words(raw: &[u8]) -> Row {
    // `json.loads(raw)`: bytes are UTF-8 here (see module doc for the UTF-16/32 edge); anything
    // else is a ValueError -> None. A leading UTF-8 BOM reads `utf-8-sig` to `json.detect_encoding`,
    // so it is stripped first.
    let raw = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw);
    let text = match std::str::from_utf8(raw) {
        Ok(t) => t,
        Err(_) => return Row::NotRow,
    };
    let parsed: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return Row::NotRow,
    };
    let Value::Object(map) = parsed else {
        return Row::NotRow;
    };
    let said = match scalar_str(map.get("text")) {
        Some(s) => s,
        None => return Row::Fallback,
    };
    // `words_of(said.lower())`: the lowered buffer stays alive while the word set borrows it, so
    // tokenizing allocates nothing per word.
    let said_lowered = said.to_lowercase();
    let text_words = words_of_lowered(said_lowered.as_bytes());
    // The fast path: no '"' or '\\' in the text and the raw line carries `"<said>"` verbatim — the
    // line's words are then the text's.
    if !said.contains('"')
        && !said.contains('\\')
        && contains(raw, format!("\"{}\"", said).as_bytes())
    {
        return Row::Ok {
            ts: parse_ts_epoch(map.get("ts")),
            blob: join(&text_words),
        };
    }
    let lossy = String::from_utf8_lossy(raw);
    let line_lowered = lossy.to_lowercase();
    let line_words = words_of_lowered(line_lowered.as_bytes());
    let mut out: HashSet<&[u8]> = text_words.intersection(&line_words).copied().collect();
    let rest: Vec<&[u8]> = text_words.difference(&line_words).copied().collect();
    if !rest.is_empty() {
        let mut ordered: Vec<&[u8]> = line_words.iter().copied().collect();
        ordered.sort_unstable();
        for &w in &rest {
            let i = bisect_left(&ordered, w);
            let mut best = 0usize;
            // `for j in (i - 1, i)`: i-1 wraps to usize::MAX at i == 0, which the bounds check drops
            // exactly as `0 <= j` does in Python.
            for j in [i.wrapping_sub(1), i] {
                if j < ordered.len() {
                    best = best.max(common_prefix(w, ordered[j]));
                }
            }
            if best > 0 {
                out.insert(&w[..best]);
            }
        }
    }
    Row::Ok {
        ts: parse_ts_epoch(map.get("ts")),
        blob: join(&out),
    }
}

/// `bisect.bisect_left(ordered, w)` over the sorted word list.
fn bisect_left(ordered: &[&[u8]], w: &[u8]) -> usize {
    let mut lo = 0usize;
    let mut hi = ordered.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        if ordered[mid] < w {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// `os.path.commonprefix([a, b])`'s length: the shared byte prefix. Both words are ASCII term
/// characters, so bytes are characters here.
fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

/// `needle in haystack` over raw bytes.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    let first = needle[0];
    let limit = haystack.len() - needle.len();
    let mut at = 0usize;
    while at <= limit {
        match haystack[at..=limit].iter().position(|&b| b == first) {
            Some(off) => {
                let s = at + off;
                if &haystack[s..s + needle.len()] == needle {
                    return true;
                }
                at = s + 1;
            }
            None => return false,
        }
    }
    false
}

/// `str(m.get(key) or "")` for any row key: None for the Fallback arm (a truthy array/object —
/// Python `repr`), the scalar's `str()` otherwise. Shared by `row_words` (`text`) and the
/// searchindex fold (`text`, `from`). serde_json's `Number` covers gen4's `Json::Int`/`Json::Float`:
/// an integer prints its digits and a float goes through `pyfloat::repr`, Python's `str(float)`.
fn scalar_str(value: Option<&Value>) -> Option<Cow<'_, str>> {
    let v = match value {
        None | Some(Value::Null) => return Some(Cow::Borrowed("")),
        Some(v) => v,
    };
    // `or ""`: falsy values collapse before str() runs.
    let falsy = match v {
        Value::Bool(b) => !*b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        Value::Null => unreachable!(),
    };
    if falsy {
        return Some(Cow::Borrowed(""));
    }
    match v {
        Value::String(s) => Some(Cow::Borrowed(s.as_str())),
        Value::Bool(b) => Some(Cow::Borrowed(if *b { "True" } else { "False" })),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(Cow::Owned(i.to_string()))
            } else if let Some(u) = n.as_u64() {
                Some(Cow::Owned(u.to_string()))
            } else {
                n.as_f64().map(|f| Cow::Owned(py_str_float(f)))
            }
        }
        Value::Array(_) | Value::Object(_) => None, // str() would be Python repr
        Value::Null => unreachable!(),
    }
}

/// `str(float)`: Python prints `nan`, `inf`, `-inf` where `json.dumps` (and pyfloat::repr's JSON
/// arm) writes `NaN`/`Infinity`.
fn py_str_float(f: f64) -> String {
    if f.is_nan() {
        "nan".to_string()
    } else if f == f64::INFINITY {
        "inf".to_string()
    } else if f == f64::NEG_INFINITY {
        "-inf".to_string()
    } else {
        pyfloat::repr(f)
    }
}
