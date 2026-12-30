//! The leading mentions and tags of a chat row, shared by chat and the seat boot brief.

use crate::shell::is_py_space as py_space;

type Row = serde_json::Map<String, serde_json::Value>;

pub fn scan_while(t: &[char], mut i: usize, pred: impl Fn(char) -> bool) -> usize {
    while i < t.len() && pred(t[i]) {
        i += 1;
    }
    i
}

/// classify._LEAD_TOKENS: `(?:(?:@[A-Za-z0-9._-]+|\[[A-Za-z][A-Za-z0-9\s;:.,/-]*\])[\s,:]*)*` -> where the lead ends.
pub fn lead_end(cs: &[char]) -> usize {
    let mut i = 0;
    loop {
        let j = if cs.get(i) == Some(&'@') {
            let e = scan_while(cs, i + 1, |c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
            if e == i + 1 { return i; }
            e
        } else if cs.get(i) == Some(&'[') && cs.get(i + 1).is_some_and(char::is_ascii_alphabetic) {
            let e = scan_while(cs, i + 2, |c| c.is_ascii_alphanumeric() || py_space(c) || matches!(c, ';' | ':' | '.' | ',' | '/' | '-'));
            if cs.get(e) != Some(&']') { return i; }
            e + 1
        } else {
            return i;
        };
        i = scan_while(cs, j, |c| py_space(c) || matches!(c, ',' | ':'));
    }
}

/// classify.py `_LEAD_TOKENS.match(text).group(0)`: leading @mentions and [TAG]s with their separators.
pub fn lead_tokens(text: &str) -> String {
    let t: Vec<char> = text.chars().collect();
    t[..lead_end(&t)].iter().collect()
}

/// A tag's opening bracket (a chat tag, not JSON).
const OPEN: char = '[';

/// `_FYI_TAG` / `_ACT_TAG` searched in `lead`: `[NAME]` or `[NAME<sep>...]`, any case.
pub fn has_tag(lead: &str, name: &str) -> bool {
    let (t, n): (Vec<char>, usize) = (lead.chars().collect(), name.chars().count());
    (0..t.len()).any(|i| {
        if t[i] != OPEN || i + 1 + n > t.len() || !t[i + 1..i + 1 + n].iter().zip(name.chars()).all(|(a, b)| a.eq_ignore_ascii_case(&b)) {
            return false;
        }
        match t.get(i + 1 + n) {
            Some(']') => true,
            Some(&c) if py_space(c) || ";:,/".contains(c) => t[i + 2 + n..].contains(&']'),
            _ => false,
        }
    })
}

/// classify.py FYI_LEAD.
pub const FYI_LEAD: &str = "FYI, nothing to do: ";

/// Whether a row carries another system's words (`fleet chat post --foreign-*`). A field that is there but malformed still
/// counts; a JSON null reads as absent.
pub fn is_foreign(row: &Row) -> bool {
    row.get("foreign").is_some_and(|v| !v.is_null())
}

/// The part of `text` a foreign row may speak in Fleet's own form: the `@name`s before its first other word, which are the seats its bridge named.
pub fn foreign_lead(text: &str) -> &str {
    let mut i = 0;
    while let Some(after) = text[i..].strip_prefix('@') {
        let name = after.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))).unwrap_or(after.len());
        if name == 0 {
            break;
        }
        let rest = after[name..].trim_start_matches(|c| py_space(c) || matches!(c, ',' | ':'));
        i = text.len() - rest.len();
    }
    &text[..i]
}

/// The text of a row as a reader of Fleet's marks and addresses may take it: the whole of a seat's row, and only
/// [`foreign_lead`] of a foreign one. What a reader is SHOWN is the row's own `text`, never this.
pub fn heard(row: &Row) -> Option<&str> {
    let text = row.get("text")?.as_str()?;
    Some(if is_foreign(row) { foreign_lead(text) } else { text })
}

/// classify.declared_act.
pub fn declared_act(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let lead = lead_tokens(text);
    has_tag(&lead, "ACT") || text[lead.len()..].strip_prefix(FYI_LEAD).is_some_and(|tail| has_tag(&lead_tokens(tail), "ACT"))
}
