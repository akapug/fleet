
use std::collections::{HashMap, HashSet};

pub const INDEX: &str = "MEMORY.md";
const NEST_PARENT: &str = "metadata";

fn is_common_word(w: &str) -> bool {
    match w.len() {
        3 => matches!(
            w,
            "the" | "and" | "for" | "not" | "are" | "was" | "its" | "but" | "one"
        ),
        4 => matches!(
            w,
            "that" | "this" | "with" | "from" | "when" | "seat" | "type" | "name" | "true"
        ),
        5 => matches!(w, "every" | "seats" | "owner" | "until" | "check"),
        6 => w == "memory",
        7 => w == "written",
        8 => w == "metadata",
        9 => w == "node_type",
        11 => w == "description",
        12 => w == "circumstance",
        _ => false,
    }
}

/// A frontmatter value as written: its quotes off, a trailing comment off.
pub fn value_of(raw: &str) -> String {
    let text = raw.trim();
    if text.is_empty() || text.starts_with('#') {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let quote = chars[0];
    if quote == '\'' || quote == '"' {
        let mut i = 1;
        while i < chars.len() {
            let ch = chars[i];
            if quote == '"' && ch == '\\' && i + 1 < chars.len() {
                i += 2;
                continue;
            }
            if ch == quote {
                if quote == '\'' && i + 1 < chars.len() && chars[i + 1] == '\'' {
                    i += 2;
                    continue;
                }
                let tail: String = chars[i + 1..].iter().collect();
                let tail = tail.trim();
                if tail.is_empty() || tail.starts_with('#') {
                    return chars[1..i].iter().collect();
                }
                break;
            }
            i += 1;
        }
        return text.trim_matches(quote).to_string();
    }
    let bytes = text.as_bytes();
    let mut cut = text.len();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b' ' || bytes[i] == b'\t' {
            let mut j = i;
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'#' {
                cut = i;
                break;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    text[..cut].trim_end().to_string()
}

fn key_at(line: &str, at: usize) -> Option<(&str, &str)> {
    let body = &line[at..];
    let first = body.chars().next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let end = body
        .char_indices()
        .find(|&(_, c)| !(c.is_alphanumeric() || c == '_' || c == '-'))
        .map_or(body.len(), |(i, _)| i);
    let key = &body[..end];
    let after = body[end..].trim_start_matches([' ', '\t']);
    let value = after
        .strip_prefix(':')?
        .trim_start_matches([' ', '\t'])
        .trim_end_matches([' ', '\t']);
    Some((key, value))
}

fn nested_key(line: &str) -> Option<(&str, &str)> {
    let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
    if indent == 0 {
        return None;
    }
    key_at(line, indent)
}

/// Split a leading `---` frontmatter block into `(head, body)` slices without allocating.
/// `head` holds the lines between opening and closing `---` (empty when there are none).
fn frontmatter_head_and_body(text: &str) -> Option<(&str, &str)> {
    let nl0 = text.find('\n')?;
    if text[..nl0].trim() != "---" {
        return None;
    }
    let head_start = nl0 + 1;
    let mut pos = head_start;
    loop {
        let (line, line_end, next_pos) = match text[pos..].find('\n') {
            Some(rel) => (&text[pos..pos + rel], pos + rel, pos + rel + 1),
            None => (&text[pos..], text.len(), text.len()),
        };
        if line.trim() == "---" {
            let head = if pos == head_start { "" } else { &text[head_start..pos - 1] };
            return Some((head, &text[next_pos..]));
        }
        if line_end == text.len() {
            return None;
        }
        pos = next_pos;
    }
}

/// Split `---` frontmatter block (with `metadata:` nested fallback) and body.
pub fn split_frontmatter(text: &str) -> (Option<HashMap<String, String>>, String) {
    let Some((head, body)) = frontmatter_head_and_body(text) else {
        return (None, text.to_string());
    };
    let mut fields: HashMap<String, String> = HashMap::new();
    let mut nested: Vec<(String, String)> = Vec::new();
    let mut parent: Option<String> = None;
    if !head.is_empty() {
        for line in head.split('\n') {
            if let Some((key, value)) = key_at(line, 0) {
                let key = key.to_lowercase();
                parent = Some(key.clone());
                if fields.get(&key).is_none_or(String::is_empty) {
                    fields.insert(key, value_of(value));
                }
                continue;
            }
            if let Some((key, value)) =
                nested_key(line).filter(|_| parent.as_deref() == Some(NEST_PARENT))
            {
                let key = key.to_lowercase();
                match nested.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, held)) if held.is_empty() => *held = value_of(value),
                    Some(_) => {}
                    None => nested.push((key, value_of(value))),
                }
            }
        }
    }
    for (key, value) in nested {
        if fields.get(&key).is_none_or(String::is_empty) {
            fields.insert(key, value);
        }
    }
    (Some(fields), body.to_string())
}

fn eq_lower_ascii(s: &str, target: &str) -> bool {
    if s.is_ascii() {
        s.eq_ignore_ascii_case(target)
    } else {
        s.to_lowercase() == target
    }
}

fn scan_lower_bytes(lower: &str, visit: &mut impl FnMut(&str)) {
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !(b.is_ascii_lowercase() || b.is_ascii_digit()) {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < bytes.len() {
            let c = bytes[j];
            if !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-') {
                break;
            }
            j += 1;
        }
        let w = &lower[i..j];
        if j - i >= 3 && !is_common_word(w) {
            visit(w);
        }
        i = j;
    }
}

fn visit_segment(seg: &str, visit: &mut impl FnMut(&str)) {
    if !seg.is_ascii() {
        let lower = seg.to_lowercase();
        scan_lower_bytes(&lower, visit);
        return;
    }
    let bytes = seg.as_bytes();
    let mut stack = [0u8; 64];
    let mut heap = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !b.is_ascii_alphanumeric() {
            i += 1;
            continue;
        }
        let mut upper = b.is_ascii_uppercase();
        let mut j = i + 1;
        while j < bytes.len() {
            let c = bytes[j];
            if !(c.is_ascii_alphanumeric() || c == b'_' || c == b'-') {
                break;
            }
            upper |= c.is_ascii_uppercase();
            j += 1;
        }
        let len = j - i;
        if len >= 3 {
            let word: &str = if !upper {
                &seg[i..j]
            } else if len <= stack.len() {
                for (dst, &src) in stack[..len].iter_mut().zip(&bytes[i..j]) {
                    *dst = src.to_ascii_lowercase();
                }
                std::str::from_utf8(&stack[..len]).expect("ASCII slice is valid UTF-8")
            } else {
                heap.clear();
                heap.push_str(&seg[i..j]);
                heap.make_ascii_lowercase();
                &heap
            };
            if !is_common_word(word) {
                visit(word);
            }
        }
        i = j;
    }
}

pub fn visit_telling_words(text: &str, mut visit: impl FnMut(&str)) {
    let set_if_empty = |slot: &mut Option<String>, val: &str| {
        if slot.as_deref().is_none_or(str::is_empty) {
            *slot = Some(value_of(val));
        }
    };
    let (name, desc, body) = match frontmatter_head_and_body(text) {
        None => (None, None, text),
        Some((head, body)) => {
            let (mut name, mut desc, mut nested_name, mut nested_desc) = (None, None, None, None);
            let mut in_metadata = false;
            for line in head.split('\n').filter(|_| !head.is_empty()) {
                if let Some((key, value)) = key_at(line, 0) {
                    in_metadata = eq_lower_ascii(key, NEST_PARENT);
                    if eq_lower_ascii(key, "name") {
                        set_if_empty(&mut name, value);
                    } else if eq_lower_ascii(key, "description") {
                        set_if_empty(&mut desc, value);
                    }
                } else if let Some((key, value)) = nested_key(line).filter(|_| in_metadata) {
                    if eq_lower_ascii(key, "name") {
                        set_if_empty(&mut nested_name, value);
                    } else if eq_lower_ascii(key, "description") {
                        set_if_empty(&mut nested_desc, value);
                    }
                }
            }
            (
                name.filter(|s| !s.is_empty()).or(nested_name),
                desc.filter(|s| !s.is_empty()).or(nested_desc),
                body,
            )
        }
    };
    if let Some(name) = &name {
        visit_segment(name, &mut visit);
    }
    if let Some(desc) = &desc {
        visit_segment(desc, &mut visit);
    }
    visit_segment(body, &mut visit);
}

pub fn telling_words(text: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    visit_telling_words(text, |w| {
        if !out.contains(w) {
            out.insert(w.to_string());
        }
    });
    out
}

pub fn is_index(name: &str, patterns: &[String]) -> bool {
    let base = name.rsplit('/').next().unwrap_or(name);
    base == INDEX
        || patterns.iter().any(|p| {
            p == base
                || (p.chars().count() > 1
                    && p.starts_with('*')
                    && base.ends_with(&p[1..]))
        })
}
