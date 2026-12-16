//! A small reader of a Python module's top level — the slice gen3 heal.py reads with `ast`
//! (`_top_names`, `enclosing`, `imports_of`, `declared_owner`, `declared_subject`). It scans logical lines with a
//! string/comment state machine rather than parsing: every construct it answers is a module-level statement shape
//! (a `class`/`def` header, a `NAME = value` assignment, an `import`/`from` line), and a triple-quoted string's
//! interior is never a statement. String literals are kept verbatim in the logical text (with `;` and newlines
//! inside them blanked, so a docstring's `import os` or `def f` can never read as a statement) so a module-level
//! `NAME = "literal"` still answers `declared_owner`/`declared_subject`. Where gen3 parses, a file that does not
//! scan clean still answers what it can; gen3's `ast.parse` failure reads as "declares nothing", and an
//! unparseable file here scans to the same empty answer for the literal questions.

use std::collections::BTreeSet;

/// Bracket bytes, as byte strings: the depth counters below match on membership, not per-char literals.
const OPEN_BRACKETS: &[u8] = b"([{";
const CLOSE_BRACKETS: &[u8] = b")]}";

/// One module's scan.
#[derive(Clone, Debug, Default)]
pub struct PyTop {
    /// `_top_names`: top-level class/function names and `NAME` assign targets.
    pub names: BTreeSet<String>,
    /// Module-level `NAME = <string literal>` pairs, in source order (declared_owner/declared_subject read these).
    pub strings: Vec<(String, String)>,
    /// `imports_of`: every dotted name an `import`/`from ... import` names, before the caller's `.py`/`__init__.py`
    /// expansion (gen3 collects `a.b` then expands each to both paths).
    pub imports: BTreeSet<String>,
    /// Top-level `class`/`def` spans as (def line, name, end line inclusive), for `enclosing`.
    spans: Vec<(usize, String, usize)>,
}

impl PyTop {
    /// Scan `source` once. Only column-0 statements answer the module-level questions (`_top_names`, `enclosing`,
    /// `declared_owner`, `declared_subject`): gen3 reads `tree.body`, so a `def`/`NAME =`/`FLEET_TEST_*` inside a
    /// function or class body is not a declaration. `imports_of` reads every level, as gen3's `ast.walk` does.
    pub fn scan(source: &str) -> PyTop {
        let mut top = PyTop::default();
        let logical = logical_lines(source);
        let mut open: Option<(usize, String)> = None;
        for (start, text, top_level) in &logical {
            let stmt = text.trim();
            if stmt.is_empty() {
                continue;
            }
            // A top-level non-def statement closes the preceding class/def span before it.
            if *top_level && open.is_some() && def_name(stmt).is_none() {
                let (s, n) = open.take().unwrap();
                top.spans.push((s, n, start.saturating_sub(1)));
            }
            for seg in stmt.split(';') {
                let seg = seg.trim();
                if seg.is_empty() {
                    continue;
                }
                if *top_level {
                    if let Some(name) = def_name(seg) {
                        top.names.insert(name.clone());
                        if let Some((s, n)) = open.take() {
                            top.spans.push((s, n, start.saturating_sub(1)));
                        }
                        open = Some((*start, name));
                        continue;
                    }
                    let targets = assign_targets(seg);
                    if !targets.is_empty() {
                        for target in &targets {
                            top.names.insert(target.clone());
                        }
                        if let Some(value) = string_literal(seg) {
                            for target in targets {
                                top.strings.push((target, value.clone()));
                            }
                        }
                    }
                }
                for name in import_names(seg) {
                    top.imports.insert(name);
                }
            }
        }
        if let Some((s, n)) = open {
            top.spans.push((s, n, usize::MAX));
        }
        top
    }

    /// gen3 `enclosing`: the top-level class or function whose span holds `line` (1-based), or None.
    pub fn enclosing(&self, line: usize) -> Option<&str> {
        self.spans.iter().find(|(s, _, e)| *s <= line && line <= *e).map(|(_, n, _)| n.as_str())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Str {
    None,
    Single { quote: u8, raw: bool },
    Triple { quote: u8, raw: bool },
}

/// The source's logical lines as (first line number, text with comments dropped and string interiors kept but
/// `;`/newlines inside literals blanked, whether the statement starts at column 0 — gen3's `tree.body` level).
/// Bracket depth and trailing backslash join physical lines; a triple-quoted string joins them too.
fn logical_lines(source: &str) -> Vec<(usize, String, bool)> {
    let mut out: Vec<(usize, String, bool)> = Vec::new();
    let mut cur = String::new();
    let mut cur_start = 0usize;
    let mut cur_top = false;
    let mut started = false;
    let mut str_state = Str::None;
    let mut depth = 0i32;
    let mut line_no = 0usize;
    let mut tail: Vec<char> = Vec::new(); // last emitted chars, for string-prefix detection
    for raw_line in source.split('\n') {
        line_no += 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if cur.is_empty() {
            cur_start = line_no;
            started = false;
            cur_top = false;
        }
        let b = line.as_bytes();
        let mut i = 0usize;
        while i < b.len() {
            match str_state {
                Str::None => {
                    let c = b[i];
                    if c == b'#' {
                        break;
                    }
                    if c == b'"' || c == b'\'' {
                        let (raw, triple, skip) = string_head(b, i, &tail);
                        str_state = if triple { Str::Triple { quote: c, raw } } else { Str::Single { quote: c, raw } };
                        // keep the literal's opening quote(s) verbatim; the prefix letters were already emitted
                        for _ in 0..skip {
                            if !started && !c.is_ascii_whitespace() { started = true; cur_top = i == 0; }
                            cur.push(b[i] as char);
                            tail.push(b[i] as char);
                            i += 1;
                        }
                        continue;
                    }
                    if OPEN_BRACKETS.contains(&c) {
                        depth += 1;
                    } else if CLOSE_BRACKETS.contains(&c) {
                        depth -= 1;
                    }
                    let ch = c as char;
                    if !started && !ch.is_whitespace() { started = true; cur_top = i == 0; }
                    cur.push(ch);
                    tail.push(ch);
                    if tail.len() > 4 {
                        tail.remove(0);
                    }
                    i += 1;
                }
                Str::Single { quote, raw } => {
                    let c = b[i];
                    if !raw && c == b'\\' {
                        // keep the escape pair verbatim
                        for k in 0..2.min(b.len() - i) {
                            cur.push(b[i + k] as char);
                        }
                        i = (i + 2).min(b.len());
                        continue;
                    }
                    cur.push(if c == b';' { '\u{2}' } else { c as char });
                    if c == quote {
                        str_state = Str::None;
                    }
                    i += 1;
                }
                Str::Triple { quote, raw } => {
                    let c = b[i];
                    if !raw && c == b'\\' {
                        for k in 0..2.min(b.len() - i) {
                            cur.push(b[i + k] as char);
                        }
                        i = (i + 2).min(b.len());
                        continue;
                    }
                    if c == quote && i + 2 < b.len() && b[i + 1] == quote && b[i + 2] == quote {
                        cur.push_str(if quote == b'"' { "\"\"\"" } else { "'''" });
                        str_state = Str::None;
                        i += 3;
                        continue;
                    }
                    // interior: newlines and `;` blanked so the content can never read as a statement
                    cur.push(match c {
                        b'\n' => ' ',
                        b';' => '\u{2}',
                        _ => c as char,
                    });
                    i += 1;
                }
            }
        }
        // A single-quoted string cannot span a line; a triple-quoted one can.
        if let Str::Single { .. } = str_state {
            str_state = Str::None;
        }
        let open_str = !matches!(str_state, Str::None);
        let joined = depth > 0 || line.ends_with('\\') || open_str;
        if joined {
            cur.push(' ');
        } else {
            depth = 0;
            let text = cur.trim().to_string();
            cur.clear();
            tail.clear();
            if !text.is_empty() {
                out.push((cur_start, text, cur_top));
            }
        }
    }
    if !cur.trim().is_empty() {
        out.push((cur_start, cur.trim().to_string(), cur_top));
    }
    out
}

/// At a quote at `b[i]`: (raw, is_triple, how many quote bytes to emit). `tail` holds the last emitted chars for the
/// `[rRbBfFuU]{0,2}` prefix check.
fn string_head(b: &[u8], i: usize, tail: &[char]) -> (bool, bool, usize) {
    let c = b[i];
    let triple = i + 2 < b.len() && b[i + 1] == c && b[i + 2] == c;
    let mut raw = false;
    let mut seen = 0;
    for ch in tail.iter().rev() {
        if seen >= 2 {
            break;
        }
        if matches!(ch, 'r' | 'R' | 'b' | 'B' | 'f' | 'F' | 'u' | 'U') {
            raw |= *ch == 'r' || *ch == 'R';
            seen += 1;
        } else {
            break;
        }
    }
    (raw, triple, if triple { 3 } else { 1 })
}

/// `class NAME`/`def NAME`/`async def NAME` at statement start -> the name (the char after it must be `(` for a def,
/// `:`/`(` for a class).
fn def_name(seg: &str) -> Option<String> {
    let (kind_def, rest) = if let Some(r) = seg.strip_prefix("async def ") {
        (true, r)
    } else if let Some(r) = seg.strip_prefix("def ") {
        (true, r)
    } else {
        let r = seg.strip_prefix("class ")?;
        (false, r)
    };
    let name: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
    if name.is_empty() {
        return None;
    }
    let after = &rest[name.len()..];
    let ok = if kind_def { after.starts_with('(') } else { after.starts_with('(') || after.starts_with(':') };
    ok.then_some(name)
}

/// Byte offsets of depth-0 single `=` in `seg` (not `==`, `<=`, `>=`, `!=`, `:=`).
fn eq_positions(seg: &str) -> Vec<usize> {
    let b = seg.as_bytes();
    let mut eqs = Vec::new();
    let (mut i, mut depth) = (0usize, 0i32);
    while i < b.len() {
        let c = b[i];
        if OPEN_BRACKETS.contains(&c) {
            depth += 1;
        } else if CLOSE_BRACKETS.contains(&c) {
            depth -= 1;
        } else if c == b'=' && depth == 0 {
            let prev = i.checked_sub(1).map(|p| b[p]);
            let next = b.get(i + 1).copied();
            if !matches!(prev, Some(b'=') | Some(b'<') | Some(b'>') | Some(b'!') | Some(b':')) && next != Some(b'=') {
                eqs.push(i);
            }
        }
        i += 1;
    }
    eqs
}

/// Depth-0 `NAME =` targets of one statement segment (gen3 `ast.Assign` targets that are `ast.Name`; an AnnAssign's
/// `x: int` segment is not a bare name and drops out the same way).
fn assign_targets(seg: &str) -> Vec<String> {
    let eqs = eq_positions(seg);
    if eqs.is_empty() {
        return Vec::new();
    }
    let mut targets = Vec::new();
    let mut start = 0usize;
    for &e in &eqs {
        let text = seg[start..e].trim();
        if is_name(text) {
            targets.push(text.to_string());
        }
        start = e + 1;
    }
    targets
}

fn is_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_alphanumeric() || c == '_')
}

/// The string literal a statement's last `=` segment holds, unescaped; None for non-literals, bytes, f-strings and
/// concatenations (each is not an `ast.Constant` str in gen3 either).
fn string_literal(seg: &str) -> Option<String> {
    let eqs = eq_positions(seg);
    let value = seg[eqs.last()? + 1..].trim();
    literal_string(value)
}

/// `"lit"`/`'lit'`/`"""lit"""` with an optional str prefix -> its content, Python-unescaped; None otherwise.
fn literal_string(v: &str) -> Option<String> {
    let mut v = v.trim();
    // strip balanced outer parens: `("lit")` is still a Constant in ast
    while v.starts_with('(') && v.ends_with(')') {
        let inner = v[1..v.len() - 1].trim();
        if inner.starts_with('"') || inner.starts_with('\'') || inner.starts_with('(') {
            v = inner;
        } else {
            break;
        }
    }
    let b = v.as_bytes();
    let mut i = 0usize;
    let (mut is_bytes, mut is_f, mut is_raw) = (false, false, false);
    while i < b.len() && i < 3 {
        match b[i].to_ascii_lowercase() {
            b'r' => {
                is_raw = true;
                i += 1;
            }
            b'u' => i += 1,
            b'b' => {
                is_bytes = true;
                i += 1;
            }
            b'f' => {
                is_f = true;
                i += 1;
            }
            _ => break,
        }
    }
    if is_bytes || is_f || i >= b.len() {
        return None;
    }
    let q = b[i];
    if q != b'"' && q != b'\'' {
        return None;
    }
    let triple = i + 2 < b.len() && b[i + 1] == q && b[i + 2] == q;
    let qlen = if triple { 3 } else { 1 };
    if v.len() < i + qlen * 2 {
        return None;
    }
    let body = &v[i + qlen..];
    let close = if triple {
        let mut pos = None;
        let bb = body.as_bytes();
        let mut k = 0usize;
        while k + 2 < bb.len() {
            if bb[k] == b'\\' {
                k += 2;
                continue;
            }
            if bb[k] == q && bb[k + 1] == q && bb[k + 2] == q {
                pos = Some(k);
                break;
            }
            k += 1;
        }
        pos?
    } else {
        // a single-quoted literal's first unescaped quote ends it
        let mut pos = None;
        let bb = body.as_bytes();
        let mut k = 0usize;
        while k < bb.len() {
            if bb[k] == b'\\' {
                k += 2;
                continue;
            }
            if bb[k] == q {
                pos = Some(k);
                break;
            }
            k += 1;
        }
        pos?
    };
    let inner = &body[..close];
    let after = body[close + qlen..].trim();
    if !after.is_empty() {
        return None; // concatenation or a call: not one Constant
    }
    Some(if is_raw { inner.to_string() } else { unescape(inner) })
}

/// Python's simple string unescape for the escapes a literal owner/subject value could carry.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('0') => out.push('\0'),
            Some('\\') => out.push('\\'),
            Some('\'') => out.push('\''),
            Some('"') => out.push('"'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// `import a.b, c` / `from a.b import c, d` -> the dotted names gen3's `imports_of` collects (relative imports and
/// `import` inside brackets are handled by the logical-line join; a `;`-separated `import` arrives as its own
/// segment).
fn import_names(seg: &str) -> Vec<String> {
    let seg = seg.trim();
    if let Some(rest) = seg.strip_prefix("import ") {
        return rest
            .split(',')
            .filter_map(|part| {
                let name = part.split_whitespace().next()?.trim_end_matches(')').trim();
                (!name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.')).then(|| name.to_string())
            })
            .collect();
    }
    if let Some(rest) = seg.strip_prefix("from ") {
        let Some((module, names)) = rest.split_once(" import ") else { return Vec::new() };
        let module = module.trim();
        if module.is_empty() || module.starts_with('.') {
            return Vec::new(); // gen3 `node.level`: relative imports name no repo path
        }
        let mut out = vec![module.to_string()];
        for part in names.split(',') {
            let piece = part.trim().trim_start_matches('(').trim_end_matches(')').trim();
            if piece.is_empty() {
                continue;
            }
            let alias = piece.split_whitespace().next().unwrap_or("");
            if !alias.is_empty() && alias != "*" && alias.chars().all(|c| c.is_alphanumeric() || c == '_') {
                out.push(format!("{module}.{alias}"));
            }
        }
        return out;
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triple_quoted_literals_decode_verbatim_and_ignore_docstring_bodies() {
        let src = concat!(
            "\"\"\"module docstring\n",
            "def fake_fn():\n",
            "import fake_mod\n",
            "\"\"\"\n",
            "FLEET_TEST_OWNER = \"\"\"seat-alpha\"\"\"\n",
            "FLEET_TEST_SUBJECT = '''test-tree'''\n",
            "RAW_NOTE = r'''keep\\nraw'''\n",
            "CONCAT = \"\"\"a\"\"\" + \"\"\"b\"\"\"\n",
        );
        let top = PyTop::scan(src);
        assert!(!top.names.contains("fake_fn"), "docstring body leaked into names: {:?}", top.names);
        assert!(!top.imports.contains("fake_mod"), "docstring body leaked into imports: {:?}", top.imports);
        assert_eq!(literal_string("\"\"\"seat-alpha\"\"\""), Some("seat-alpha".to_string()));
        assert_eq!(literal_string("'''test-tree'''"), Some("test-tree".to_string()));
        assert_eq!(literal_string("\"\"\"a\"\"\" + \"\"\"b\"\"\""), None);
        assert_eq!(
            top.strings,
            vec![
                ("FLEET_TEST_OWNER".to_string(), "seat-alpha".to_string()),
                ("FLEET_TEST_SUBJECT".to_string(), "test-tree".to_string()),
                ("RAW_NOTE".to_string(), "keep\\nraw".to_string()),
            ]
        );
    }

    #[test]
    fn enclosing_spans_multi_line_class_with_nested_def_and_closes_on_next_top_level() {
        let src = concat!(
            "class Foo:\n",         // line 1
            "    \"\"\"doc\n",      // line 2
            "    body\"\"\"\n",     // line 3
            "    x = 1\n",          // line 4
            "    def bar(self):\n", // line 5
            "        y = 2\n",      // line 6
            "        assert y\n",   // line 7
            "\n",                   // line 8
            "def baz():\n",         // line 9
            "    return 42\n",      // line 10
            "\n",                   // line 11
            "TOP_CONST = 7\n",      // line 12
        );
        let top = PyTop::scan(src);
        assert!(top.names.contains("Foo"));
        assert!(top.names.contains("baz"));
        assert!(!top.names.contains("bar"));
        for line in 1..=8 {
            assert_eq!(top.enclosing(line), Some("Foo"), "line {line}");
        }
        assert_eq!(top.enclosing(9), Some("baz"));
        assert_eq!(top.enclosing(10), Some("baz"));
        assert_eq!(top.enclosing(11), Some("baz"));
        assert_eq!(top.enclosing(12), None);
    }
}
