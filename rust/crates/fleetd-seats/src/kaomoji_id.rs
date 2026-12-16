//! `kaomoji_id`: the shared kaomoji id rule, one face, one id, and the name skeleton that catches look-alike names.
//!
//! `kaomoji_id/RULE.md` is the rule, an unedited copy of the kaomoji-id repo at the commit `kaomoji_id/PIN.json` names
//! (the same rule the agent service vendors at `packages/shared-types/src/kaomoji-id`, so a face claimed in fleet and in
//! the agent service's container has one id). This file follows it step for step; the tables it reads are the vendored
//! `kaomoji_id/tables`, compiled in and checked against their pins before use, and the face and name cases (`vectors.json`, `name-vectors.json`) run through
//! the functions below in `tests/kaomoji_id_vendored.rs`, beside a check that every vendored file still has its pinned
//! sha256.
//!
//! Steps 2 and 3 of each procedure read the value as received and the checked-in tables, never the runtime's Unicode
//! data. NFKC and NFKD are the vendored `unicode-normalization` crate's; it may know a newer Unicode than the tables,
//! which is safe because the tables refuse every code point Unicode 16.0 does not assign before normalization sees it
//! (RULE.md, "Canonical form"). An older crate is not safe; the vendored test checks its version.

use std::collections::HashMap;
use std::sync::OnceLock;

use unicode_normalization::UnicodeNormalization;

/// The provenance file: the kaomoji-id commit the vendored files were copied from, and each file's sha256 pin.
pub const PIN: &str = include_str!("kaomoji_id/PIN.json");

/// The two tables the steps read, by their path in [`PIN`]. Each is checked against its pin before it is read, so a
/// drifted table refuses every face and name rather than answering under another rule.
const UNICODE_TABLE: (&str, &str) = ("tables/unicode-16.0.0.json", include_str!("kaomoji_id/tables/unicode-16.0.0.json"));
const NAME_TABLE: (&str, &str) =
    ("tables/name-skeleton-16.0.0.json", include_str!("kaomoji_id/tables/name-skeleton-16.0.0.json"));

/// The refusal when a table would not read, is not its pinned bytes, or names a Unicode version newer than the
/// normalization crate's: fail closed, never a face or a skeleton read without the rule's tables.
pub const TABLES_UNREADABLE: &str = "kaomoji_tables_unreadable";

/// Trimmed from both ends of a face, and turned into one space inside a name (RULE.md "Canonical form", step 5).
const TRIM: &[u32] = &[
    0x9, 0xa, 0xb, 0xc, 0xd, 0x20, 0xa0, 0x1680, 0x2000, 0x2001, 0x2002, 0x2003, 0x2004, 0x2005, 0x2006, 0x2007,
    0x2008, 0x2009, 0x200a, 0x2028, 0x2029, 0x202f, 0x205f, 0x3000,
];

/// A face or a name as received. The rule speaks of code points: a JSON or JavaScript caller can send a lone surrogate,
/// which a Rust `str` cannot hold, so [`Received::CodePoints`] carries it; a value that is not text at all is
/// [`Received::NotText`] (step 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Received<'a> {
    /// Text, as a Rust string.
    Text(&'a str),
    /// Text, as code points (a lone surrogate included).
    CodePoints(&'a [u32]),
    /// Not a string.
    NotText,
}

struct Tables {
    unassigned: Vec<(u32, u32)>,
    invisible: Vec<(u32, u32)>,
    confusables: HashMap<u32, Vec<u32>>,
    case_fold: HashMap<u32, Vec<u32>>,
}

fn ranges(doc: &serde_json::Value, key: &str) -> Option<Vec<(u32, u32)>> {
    doc.get(key)?
        .as_array()?
        .iter()
        .map(|pair| Some((u32::try_from(pair.get(0)?.as_u64()?).ok()?, u32::try_from(pair.get(1)?.as_u64()?).ok()?)))
        .collect()
}

fn mapping(doc: &serde_json::Value, key: &str) -> Option<HashMap<u32, Vec<u32>>> {
    doc.get(key)?
        .as_array()?
        .iter()
        .map(|entry| {
            let from = u32::try_from(entry.get(0)?.as_u64()?).ok()?;
            let to = entry.get(1)?.as_array()?.iter().map(|cp| u32::try_from(cp.as_u64()?).ok()).collect::<Option<Vec<_>>>()?;
            Some((from, to))
        })
        .collect()
}

/// A vendored table's JSON, when its bytes are the sha256 [`PIN`] names for it.
fn pinned((path, text): (&str, &str)) -> Option<serde_json::Value> {
    let pin: serde_json::Value = serde_json::from_str(PIN).ok()?;
    let want = pin.get("files")?.get(path)?.as_str()?;
    (fleetd_infra::crypto::sha256_hex(text.as_bytes()) == want).then(|| serde_json::from_str(text).ok())?
}

/// A table's `unicode_version` as (major, minor, update).
fn version_of(doc: &serde_json::Value) -> Option<(u8, u8, u8)> {
    let mut parts = doc.get("unicode_version")?.as_str()?.split('.').map(|p| p.parse::<u8>().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

fn parse_tables() -> Option<Tables> {
    let unicode = pinned(UNICODE_TABLE)?;
    let names = pinned(NAME_TABLE)?;
    let version = unicode.get("unicode_version")?.as_str()?.to_owned();
    if names.get("unicode_version")?.as_str()? != version {
        return None;
    }
    // NFKC is safe only from a normalization that knows the tables' Unicode or a later one (RULE.md "Canonical form").
    if version_of(&unicode)? > unicode_normalization::UNICODE_VERSION {
        return None;
    }
    Some(Tables {
        unassigned: ranges(&unicode, "unassigned")?,
        invisible: ranges(&unicode, "invisible")?,
        confusables: mapping(&names, "confusables")?,
        case_fold: mapping(&names, "case_fold")?,
    })
}

fn tables() -> Result<&'static Tables, &'static str> {
    static TABLES: OnceLock<Option<Tables>> = OnceLock::new();
    TABLES.get_or_init(parse_tables).as_ref().ok_or(TABLES_UNREADABLE)
}

fn in_ranges(table: &[(u32, u32)], cp: u32) -> bool {
    table
        .binary_search_by(|&(start, end)| {
            if cp < start {
                std::cmp::Ordering::Greater
            } else if cp > end {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

fn is_surrogate(cp: u32) -> bool {
    (0xd800..=0xdfff).contains(&cp)
}

fn is_trim(cp: u32) -> bool {
    TRIM.contains(&cp)
}

/// Unassigned in the rule's Unicode version (general category Cn), or past the last code point.
fn is_unassigned(t: &Tables, cp: u32) -> bool {
    char::from_u32(cp).is_none() || in_ranges(&t.unassigned, cp)
}

fn is_invisible(t: &Tables, cp: u32) -> bool {
    in_ranges(&t.invisible, cp)
}

fn code_points(given: Received<'_>) -> Option<Vec<u32>> {
    match given {
        Received::Text(text) => Some(text.chars().map(u32::from).collect()),
        Received::CodePoints(points) => Some(points.to_vec()),
        Received::NotText => None,
    }
}

/// Steps 1 to 3 of both procedures: text, no lone surrogate, every code point assigned. The words are the caller's.
fn received_text(
    given: Received<'_>,
    words: [&'static str; 3],
) -> Result<(&'static Tables, String), &'static str> {
    let [not_text, lone_surrogate, unassigned] = words;
    let points = code_points(given).ok_or(not_text)?;
    if points.iter().any(|&cp| is_surrogate(cp)) {
        return Err(lone_surrogate);
    }
    let t = tables()?;
    if points.iter().any(|&cp| is_unassigned(t, cp)) {
        return Err(unassigned);
    }
    Ok((t, points.iter().filter_map(|&cp| char::from_u32(cp)).collect()))
}

/// The canonical form of a proposed face, or the refusal word (RULE.md "Canonical form"). `max_chars` is the limit, in
/// code points (the `face.max_chars` setting).
pub fn canonical_face(face: Received<'_>, max_chars: usize) -> Result<String, &'static str> {
    let (t, text) = received_text(face, ["kaomoji_must_be_string", "kaomoji_lone_surrogate", "kaomoji_unassigned"])?;
    let normal: Vec<char> = text.nfkc().collect();
    let start = normal.iter().position(|&ch| !is_trim(u32::from(ch))).unwrap_or(normal.len());
    let end = normal.iter().rposition(|&ch| !is_trim(u32::from(ch))).map_or(start, |at| at + 1);
    let kept = normal.get(start..end).unwrap_or(&[]);
    if kept.is_empty() {
        return Err("kaomoji_empty");
    }
    if kept.len() > max_chars {
        return Err("kaomoji_too_long");
    }
    if kept.iter().any(|&ch| is_invisible(t, u32::from(ch))) {
        return Err("kaomoji_invisible_chars");
    }
    Ok(kept.iter().collect())
}

/// The face id: the lowercase hex sha256 of the canonical form's UTF-8 bytes (RULE.md "The id"). Pass the form
/// [`canonical_face`] returned. A public identifier, never a credential.
pub fn face_id(canonical: &str) -> String {
    fleetd_infra::crypto::sha256_hex(canonical.as_bytes())
}

fn mapped(table: &HashMap<u32, Vec<u32>>, text: impl Iterator<Item = char>) -> String {
    let mut out = String::new();
    for ch in text {
        match table.get(&u32::from(ch)) {
            Some(to) => out.extend(to.iter().filter_map(|&cp| char::from_u32(cp))),
            None => out.push(ch),
        }
    }
    out
}

/// One pass of the name skeleton (RULE.md "Name skeleton", "One pass").
fn name_pass(t: &Tables, text: &str) -> String {
    let prototypes = mapped(&t.confusables, text.nfkd());
    let folded = mapped(&t.case_fold, prototypes.nfkc());
    let mut out = String::new();
    let mut gap = false;
    for ch in folded.chars() {
        let cp = u32::from(ch);
        if is_trim(cp) {
            gap = true;
        } else if !is_invisible(t, cp) {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(ch);
        }
    }
    out
}

/// The skeleton of a name, or the refusal word (RULE.md "Name skeleton"). A comparison key: never shown, never stored
/// in place of the name, never an id. `max_passes` is the pass limit (the `face.name_max_passes` setting).
pub fn name_skeleton(name: Received<'_>, max_passes: usize) -> Result<String, &'static str> {
    let (t, mut text) = received_text(name, ["name_must_be_string", "name_lone_surrogate", "name_unassigned"])?;
    let mut stable = false;
    let mut pass = 0;
    while pass < max_passes && !stable {
        let next = name_pass(t, &text);
        stable = next == text;
        text = next;
        pass += 1;
    }
    if !stable {
        return Err("name_unstable");
    }
    if text.is_empty() {
        return Err("name_empty");
    }
    Ok(text)
}
