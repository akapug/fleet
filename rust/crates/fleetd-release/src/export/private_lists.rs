//! Three doors read the same operator lists — the release scrub (`export::scrub`), the push/land
//! lines check (`fleetd-gates land/pushhook/export.rs`), and the commit guard
//! (`fleetd-gates commitguard/{secret,nevertrack,rail_private_name}.rs`) — and the copies had
//! already drifted: one folded `str::to_lowercase` (every letter), another
//! `str::to_ascii_lowercase` (a-z only), so an accented needle ("ZOË …") was stored one way by one
//! door and another way by the next, and a line carrying it was stopped at one door and let
//! through at the other. The stricter reading won: EVERY fold below is `to_lowercase`, so what
//! one door stops, all doors stop.
//!
//! What deliberately stays out: the rail's private-NAME admit ids (`<entry> <id> <reason>`,
//! `rail_private_name::admit_id`, the 8-hex default) are a different scheme from the secret
//! line id and keep their own length; `OwnNames::hide` keeps a byte-exact ASCII fold because it
//! blanks byte ranges of possibly non-UTF-8 content (a missed exemption refuses, never leaks).

use fleetd_infra::crypto::sha256_hex;
use serde_json::Value;
use std::collections::BTreeMap;

pub const NAMES_FILE: &str = "local-names.json";
pub const NEEDLES_FILE: &str = "private-needles.txt";
pub const SECRET_ADMIT: &str = ".fab/secret-admit";
/// The secret admit line id's length: the first 12 hex digits of the line's sha256, upper-case.
/// (The rail's private-name admit id is a different, configurable length — `rail_private_name::ADMIT_ID_LEN`.)
pub const ADMIT_ID_LEN: usize = 12;
pub const NAMES_KEYS: [&str; 2] = ["private-names", "export-private-names"];

/// (entry number, folded bytes, shape): each needle line and a path needle's dash-encoded form.
pub type NeedleForm = (usize, Vec<u8>, &'static str);

pub fn line_id(line: &[u8]) -> String {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    sha256_hex(line)[..ADMIT_ID_LEN].to_uppercase()
}

/// One admit-file row `<id-hex> <reason>` -> (upper-cased id, reason); None when the row does not
/// parse. `line` must already be trimmed (every caller trims its rows). The strict door
/// (`commitguard::secret`) turns a None into UNKNOWN; the lenient doors skip the row.
pub fn admit_row(line: &str, id_len: usize) -> Option<(String, String)> {
    let (id, rest) = line.split_once([' ', '\t'])?;
    let why = rest.trim();
    (id.len() == id_len && id.bytes().all(|b| b.is_ascii_hexdigit()) && !why.is_empty())
        .then(|| (id.to_uppercase(), why.to_owned()))
}

/// The lenient admit-file read (the export scrub and the push lines door): each row that parses
/// admits its id; a row that does not parse admits nothing.
pub fn parse_secret_admissions(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for row in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        if let Some((id, why)) = admit_row(row, ADMIT_ID_LEN) {
            out.insert(id, why);
        }
    }
    out
}

pub fn needle_shape(needle: &str) -> &'static str {
    if needle.contains('@') {
        "address"
    } else if needle.contains('/') || needle.starts_with('~') {
        "path"
    } else {
        "word"
    }
}

pub(crate) fn dash_encode(s: &str) -> String {
    s.trim_start_matches('~').chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

pub fn parse_needle_forms(text: &str, own_email: &str) -> Vec<NeedleForm> {
    let own = own_email.trim().to_lowercase();
    let mut out = Vec::new();
    for (idx, needle) in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).enumerate() {
        let number = idx + 1;
        let low = needle.to_lowercase();
        if !own.is_empty() && low == own {
            continue;
        }
        let shape = needle_shape(needle);
        out.push((number, low.as_bytes().to_vec(), shape));
        if shape == "path" {
            let dashed = dash_encode(&low);
            if !dashed.trim_matches('-').is_empty() && dashed != low {
                out.push((number, dashed.into_bytes(), shape));
            }
        }
    }
    out
}

/// The one case fold for private-list CONTENT: `str::to_lowercase` on the bytes read as UTF-8
/// (lossy where they are not — a needle is always valid UTF-8, so a replacement character can
/// only stand where no needle byte could match anyway). ASCII input folds byte-for-byte, which
/// is exactly what `to_lowercase` gives it.
pub fn lower_bytes(bytes: &[u8]) -> Vec<u8> {
    if bytes.is_ascii() {
        return bytes.to_ascii_lowercase();
    }
    String::from_utf8_lossy(bytes).to_lowercase().into_bytes()
}

/// `text` lowercased with `str::to_lowercase`, keeping for every folded character the byte span
/// of the ORIGINAL character it came from — so a match in the folded text maps back to exact
/// original offsets even where a case fold expands one character into several (U+0130 'İ' ->
/// "i" + U+0307). [`Folded::orig_span`] is for matches at folded char boundaries, which a
/// `&str` substring match always is.
pub struct Folded {
    pub text: String,
    /// (folded byte start, folded byte len, orig byte start, orig byte end) per folded char.
    map: Vec<(usize, usize, usize, usize)>,
}

impl Folded {
    pub fn new(src: &str) -> Folded {
        let mut text = String::with_capacity(src.len());
        let mut map = Vec::with_capacity(src.len());
        for (os, ch) in src.char_indices() {
            let oe = os + ch.len_utf8();
            for lc in ch.to_lowercase() {
                let fs = text.len();
                text.push(lc);
                map.push((fs, lc.len_utf8(), os, oe));
            }
        }
        Folded { text, map }
    }

    /// The original byte span covering folded byte range `[start, end)` (both char boundaries).
    /// A boundary inside a case expansion maps to the whole original character, so a mask can
    /// never leave half of an expanded character showing.
    pub fn orig_span(&self, start: usize, end: usize) -> (usize, usize) {
        let at = |pos: usize| self.map.partition_point(|e| e.0 < pos);
        let orig_start = if start >= self.text.len() { self.text.len() } else { self.map[at(start)].2 };
        // `end`'s char is the last folded char starting before it; its source span ends the match.
        let orig_end = if end == 0 { 0 } else { self.map[at(end) - 1].3 };
        (orig_start, orig_end)
    }
}

/// The entries one names-table value states: each string of an array, or the value itself when
/// it is a bare string; trimmed, empties dropped. Case and duplicates are the caller's business —
/// the rail's case-sensitive prose leg keeps the written case and every position (its entry
/// numbers are positions).
pub fn name_entries(value: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |s: &str| {
        let t = s.trim();
        if !t.is_empty() {
            out.push(t.to_owned());
        }
    };
    match value {
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    push(s);
                }
            }
        }
        Some(Value::String(s)) => push(s),
        _ => {}
    }
    out
}

/// One value's entries folded for matching: trimmed, `to_lowercase`, each kept once.
fn push_unique_lower(dst: &mut Vec<String>, val: &str) {
    let norm = val.trim().to_lowercase();
    if !norm.is_empty() && !dst.contains(&norm) {
        dst.push(norm);
    }
}

pub fn collect_words(value: Option<&Value>, dst: &mut Vec<String>) {
    match value {
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    push_unique_lower(dst, s);
                }
            }
        }
        Some(Value::String(s)) => push_unique_lower(dst, s),
        _ => {}
    }
}

/// The names table's entries under `keys`, in key order, each trimmed, lower-cased and kept
/// once. `table` is the parsed local-names JSON (a non-object states nothing).
pub fn names_for_keys<K: AsRef<str>>(table: &Value, keys: &[K]) -> Vec<String> {
    let mut out = Vec::new();
    for key in keys {
        collect_words(table.get(key.as_ref()), &mut out);
    }
    out
}

/// The same read from already-read raw bytes (the land measure parses the file once for its
/// digest and its scan): Err when the file does not read as a JSON object or lists no name
/// under `keys` — a scan with no list is not clean.
pub fn names_for_keys_from_bytes<K: AsRef<str>>(raw: &[u8], keys: &[K]) -> Result<Vec<String>, String> {
    let table: Value = serde_json::from_slice(raw).map_err(|_| "the names table is not a JSON object".to_owned())?;
    if !table.is_object() {
        return Err("the names table is not a JSON object".to_owned());
    }
    let out = names_for_keys(&table, keys);
    if out.is_empty() {
        return Err("the names table lists no name under the policy's keys".to_owned());
    }
    Ok(out)
}
