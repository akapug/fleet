//! Shared `path:line` citation extraction (the ROUND PACK's grammar) and its individual line references.

use fleetd_infra::regex::Regex;
use std::sync::OnceLock;

fn is_name_char(c: char) -> bool { c.is_alphanumeric() || matches!(c, '_' | '.' | '-') }

fn regex(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| fleetd_infra::regex::python(pattern).expect("a fixed citation pattern compiles"))
}

/// `_CITE` less its lookbehind, which `cites` applies: a path with a known extension, then `:` and its line items.
fn cite() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    static PATTERN: OnceLock<String> = OnceLock::new();
    let item = r"\d+(?:\s*[–-]\s*\d+|ff)?";
    let p = PATTERN.get_or_init(|| format!(r"((?:[\w.-]+/)*[\w-][\w.-]*\.(?:py|go|md|json|jsonl|js|mjs|ts|tsx|toml|sh|rs|ya?ml|txt|sql)):({item}(?:\s*,\s*{item})*)"));
    regex(&CELL, p)
}

/// `_CITE.findall`: (path, spec) of each citation not preceded by a path character (`(?<![\w/.-])`).
pub(crate) fn cites(text: &str) -> Vec<(String, String)> {
    let re = cite();
    let (mut out, mut at) = (Vec::new(), 0);
    while at <= text.len() {
        let Some(c) = re.captures_at(text, at) else { break };
        let whole = c.get(0).expect("group 0");
        if text[..whole.start()].chars().next_back().is_some_and(|ch| is_name_char(ch) || ch == '/') {
            at = whole.start() + text[whole.start()..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        out.push((c[1].to_string(), c[2].to_string()));
        at = if whole.end() > whole.start() { whole.end() } else { whole.end() + 1 };
    }
    out
}

fn first_number(spec: &str) -> Option<u32> {
    let digits = spec.bytes().take_while(u8::is_ascii_digit).count();
    (digits > 0).then(|| spec[..digits].parse().ok()).flatten()
}

/// Every separately cited line number, in citation order, with repeated citations kept.
pub(crate) fn citation_lines(text: &str) -> Vec<(String, u32)> {
    let mut out = Vec::new();
    for (path, spec) in cites(text) {
        for item in spec.split(',').map(str::trim) {
            if let Some(line) = first_number(item) {
                out.push((path.clone(), line));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn citations_need_a_path_start_and_expand_line_items() {
        let got = cites("see src/a.rs:10-12, /abs/b.py:3 and x.go:5ff, c.md:1,4");
        assert_eq!(got, vec![("src/a.rs".into(), "10-12".into()), ("x.go".into(), "5ff".into()), ("c.md".into(), "1,4".into())]);
        assert_eq!(citation_lines("see src/a.rs:10-12, x.go:5ff, c.md:1,4"), vec![
            ("src/a.rs".into(), 10),
            ("x.go".into(), 5),
            ("c.md".into(), 1),
            ("c.md".into(), 4),
        ]);
    }
}
