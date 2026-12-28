
pub use regex_lite::{Captures, Regex};

/// A Python `re` pattern, compiled: `\Z` is the end of the text (this engine's `\z`); a `{` Python reads as a literal
/// (no `{m}`, `{m,}`, `{,n}` or `{m,n}` follows it) is escaped, and `{,n}` reads `{0,n}`; in a class, a leading `]` and
/// the `[ & ~ --` this engine would read as nested classes or set operations are literals, as in Python. -> the regex, or
/// why not.
pub fn python(pattern: &str) -> Result<Regex, String> {
    const CACHE_CAP: usize = 256;
    const MAX_CACHED_LEN: usize = 1024;
    static CACHE: std::sync::Mutex<Vec<(String, Regex)>> = std::sync::Mutex::new(Vec::new());
    if pattern.len() <= MAX_CACHED_LEN {
        let mut held = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, _)| p == pattern) {
            let rx = held[pos].1.clone();
            crate::filecache::touch(&mut held, pos);
            return Ok(rx);
        }
    }
    let rx = compile_python(pattern)?;
    if pattern.len() <= MAX_CACHED_LEN {
        let mut held = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        crate::filecache::hold_newest(&mut held, CACHE_CAP, (pattern.to_owned(), rx.clone()), |a, b| a.0 == b.0);
    }
    Ok(rx)
}

fn compile_python(pattern: &str) -> Result<Regex, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len());
    let (mut i, mut class) = (0, false);
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        match c {
            '\\' => match chars.get(i) {
                Some('Z') => {
                    out.push_str("\\z");
                    i += 1;
                }
                Some(&n) => {
                    out.push('\\');
                    out.push(n);
                    i += 1;
                }
                None => out.push('\\'),
            },
            '[' if !class => {
                class = true;
                out.push(c);
                // A `]` first in a class (after any `^`) is a literal in Python.
                if chars.get(i) == Some(&'^') {
                    out.push('^');
                    i += 1;
                }
                if chars.get(i) == Some(&']') {
                    out.push_str("\\]");
                    i += 1;
                }
            }
            ']' if class => {
                class = false;
                out.push(c);
            }
            // Python reads these literally in a class; this engine reads `[` as a nested class and `&& -- ~~` as set
            // operations.
            '[' | '&' | '~' if class => {
                out.push('\\');
                out.push(c);
            }
            '-' if class && chars.get(i) == Some(&'-') => out.push_str("\\-"),
            '{' if !class => {
                let close = chars[i..].iter().position(|&x| x == '}').map(|p| i + p);
                let body: Option<String> = close.map(|e| chars[i..e].iter().collect());
                let (lo, hi) = body.as_deref().map_or(("x", None), |b| b.split_once(',').map_or((b, None), |(l, h)| (l, Some(h))));
                let digits = |s: &str| s.chars().all(|d| d.is_ascii_digit());
                if let Some(end) = close.filter(|_| digits(lo) && hi.is_none_or(digits) && !(lo.is_empty() && hi.is_none_or(str::is_empty))) {
                    out.push('{');
                    out.push_str(if lo.is_empty() { "0" } else { lo });
                    if let Some(h) = hi {
                        out.push(',');
                        out.push_str(h);
                    }
                    out.push('}');
                    i = end + 1;
                } else {
                    out.push_str("\\{");
                }
            }
            _ => out.push(c),
        }
    }
    if out.contains("(?=") || out.contains("(?!") || out.contains("(?<=") || out.contains("(?<!") {
        return Err(format!("{pattern:?} uses lookaround, which this engine does not run"));
    }
    Regex::new(&out).map_err(|e| format!("{pattern:?}: {e}"))
}

/// The setting every secret scanner reads its shapes from (fab's catalog owns it).
pub const SECRET_PATTERNS_KEY: &str = "secret_guard.patterns";

pub const SECRET_PATTERNS_DEFAULT: [(&str, &str); 11] = [
    ("anthropic key", r"sk-ant-[A-Za-z0-9_-]{8,}"),
    ("api key", r"\bsk-(?:[A-Za-z0-9]{20,}|(?:proj|svcacct|admin|or-v1)-[A-Za-z0-9_-]{20,})"),
    ("github token", r"\bgh[pousr]_[A-Za-z0-9]{20,}"),
    ("github pat", r"github_pat_[A-Za-z0-9_]{20,}"),
    ("aws access key", r"\bAKIA[0-9A-Z]{16}\b"),
    ("slack token", r"\bxox[abprs]-[A-Za-z0-9-]{10,}"),
    ("private key", r"-----BEGIN [A-Z ]*PRIVATE KEY-----"),
    ("jwt", r"\beyJ[A-Za-z0-9_-]{20,}\.eyJ[A-Za-z0-9_-]{20,}"),
    ("bearer header", r#"[Aa]uthorization['\"]?\s*[:=]\s*['\"]?Bearer\s+[A-Za-z0-9_.~+/=-]{16,}"#),
    ("seat token env", r"ANTHROPIC_AUTH_TOKEN\s*=\s*\S{16,}"),
    ("bare seat token", r"(?m)^\s*[0-9a-f]{64}\s*$"),
];

/// `SECRET_PATTERNS_DEFAULT`, compiled.
pub fn secret_patterns_default() -> Vec<(String, Regex)> {
    SECRET_PATTERNS_DEFAULT.iter().map(|(l, r)| ((*l).to_owned(), python(r).expect("default secret shapes compile"))).collect()
}

pub fn secret_patterns(text: &str) -> Result<Vec<(String, Regex)>, String> {
    use serde_json::Value;
    let key = SECRET_PATTERNS_KEY;
    let rows: Value = serde_json::from_str(text).map_err(|e| format!("{key} is not JSON: {e}"))?;
    let rows = rows.as_array().filter(|r| !r.is_empty()).ok_or_else(|| format!("{key} is not a non-empty JSON list"))?;
    rows.iter()
        .map(|row| {
            let obj = row.as_object().filter(|o| o.len() == 2).ok_or_else(|| format!("{key} entry is not {{label, regex}}"))?;
            match (obj.get("label").and_then(Value::as_str), obj.get("regex").and_then(Value::as_str)) {
                (Some(label), Some(rx)) if !label.is_empty() && !rx.is_empty() => Ok((label.to_owned(), python(rx)?)),
                _ => Err(format!("{key} entry is not {{label, regex}}")),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_patterns_compile_and_match() {
        let key = python(r"\bgh[pousr]_[A-Za-z0-9]{20,}").unwrap();
        assert!(key.is_match(concat!("token ghp_", "abcdefghijklmnopqrstu1 here")));
        assert!(!key.is_match("xghp_abcdefghijklmnopqrstu1"));
        assert!(python(r"(?m)^\s*[0-9a-f]{64}\s*$").unwrap().is_match(&format!("a\n{}\nb", "0".repeat(64))));
        assert!(python(r"end\Z").unwrap().is_match("the end"));
        assert!(python(r"(?<!x)y").unwrap_err().contains("lookaround"));
        // Python reads a brace that opens no repetition as a literal, and {,n} as {0,n}.
        assert!(python(r"owner{ decides").unwrap().is_match("the owner{ decides"));
        assert!(python(r"a{}b").unwrap().is_match("a{}b"));
        assert!(python(r"x{2}").unwrap().is_match("axxb") && !python(r"^x{2}$").unwrap().is_match("x"));
        assert!(python(r"^ab{,2}c$").unwrap().is_match("ac") && !python(r"^ab{,2}c$").unwrap().is_match("abbbc"));
        assert!(python(r"[{]x").unwrap().is_match("{x") && python(r"[]a]").unwrap().is_match("]"));
        assert!(python(r"^[[&~-]+$").unwrap().is_match("[&~-"));
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn python_treats_empty_comma_braces_as_literal() {
        let rx = python(r"^a{,}b$").unwrap();
        assert!(rx.is_match("a{,}b"), "a{{,}}b must match literally");
        assert!(!rx.is_match("b") && !rx.is_match("ab") && !rx.is_match("aaab"));
        assert!(python(r"^a{2}$").unwrap().is_match("aa"));
        assert!(python(r"^a{2,}$").unwrap().is_match("aaa"));
        assert!(python(r"^a{,2}$").unwrap().is_match(""));
        assert!(python(r"^a{1,2}$").unwrap().is_match("a"));
    }
}
