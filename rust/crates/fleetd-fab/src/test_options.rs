
use std::collections::{BTreeMap, BTreeSet};

pub const FLAGS: &[&str] = &[
    "-v",
    "--verbose",
    "-q",
    "--quiet",
    "-b",
    "--buffer",
    "-c",
    "--catch",
];


fn is_py_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first == '_' || first.is_alphabetic()) {
        return false;
    }
    chars.all(|c| c == '_' || c.is_alphanumeric())
}

fn is_dotted_identifier(s: &str) -> bool {
    s.contains('.') && s.split('.').all(is_py_identifier)
}

pub fn argv_modules(argv: &[String]) -> Vec<String> {
    if argv.len() < 4 {
        return Vec::new();
    }
    let is_mod = argv[1] == "-m" && (argv[2] == "unittest" || argv[2] == "tests");
    if !is_mod {
        return Vec::new();
    }
    let mut words = argv[3..].iter();
    let mut named = Vec::new();
    while let Some(word) = words.next() {
        if argv[2] == "tests" && word == "--modules" {
            if let Some(list) = words.next() {
                named.extend(list.split_whitespace().map(str::to_owned));
            }
        } else if !FLAGS.contains(&word.as_str()) {
            named.push(word.clone());
        }
    }
    if named.is_empty() || named.iter().any(|m| !is_dotted_identifier(m)) {
        return Vec::new();
    }
    named
}

pub fn id_paths(named: &[String]) -> Vec<String> {
    let mut paths = BTreeSet::new();
    for name in named {
        let parts: Vec<&str> = name.split('.').collect();
        for n in 1..=parts.len() {
            let stem = parts[..n].join("/");
            paths.insert(format!("{stem}.py"));
            paths.insert(format!("{stem}/__init__.py"));
        }
    }
    paths.into_iter().collect()
}

pub fn id_modules(argv: &[String], held: &BTreeSet<String>) -> Vec<String> {
    let named = argv_modules(argv);
    if named.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for name in named {
        let parts: Vec<&str> = name.split('.').collect();
        let mut found = None;
        for n in (1..=parts.len()).rev() {
            let stem = parts[..n].join("/");
            if held.contains(&format!("{stem}.py")) || held.contains(&format!("{stem}/__init__.py"))
            {
                found = Some(parts[..n].join("."));
                break;
            }
        }
        if let Some(module) = found {
            if !out.contains(&module) {
                out.push(module);
            }
        }
    }
    out
}

pub fn parse_fab_needs(source: &str) -> Result<Vec<String>, String> {
    if !source.contains("FAB_NEEDS") {
        return Ok(Vec::new());
    }
    let lines: Vec<&str> = source.lines().collect();
    let mut bindings: Vec<usize> = Vec::new();
    let mut in_triple: Option<&str> = None;

    for (idx, line) in lines.iter().enumerate() {
        if let Some(delim) = in_triple {
            if line.contains(delim) {
                in_triple = None;
            }
            continue;
        }
        let trimmed = line.trim();
        if trimmed.starts_with("\"\"\"") {
            if trimmed.matches("\"\"\"").count() == 1 {
                in_triple = Some("\"\"\"");
            }
            continue;
        }
        if trimmed.starts_with("'''") {
            if trimmed.matches("'''").count() == 1 {
                in_triple = Some("'''");
            }
            continue;
        }
        // Only module-level (unindented) bindings count; def/class locals are ignored.
        if line.starts_with(' ') || line.starts_with('\t') || trimmed.starts_with('#') {
            continue;
        }
        let code = strip_comment_outside_strings(line);
        if is_fab_needs_binding(&code) {
            bindings.push(idx);
        }
    }
    if bindings.is_empty() {
        return Ok(Vec::new());
    }
    if bindings.len() > 1 {
        return Err(
            "FAB_NEEDS must have a single plain literal assignment, not multiple bindings"
                .to_owned(),
        );
    }

    let start = bindings[0];
    let first_code = strip_comment_outside_strings(lines[start]);
    let Some((lhs, rhs_first)) = first_code.split_once('=') else {
        return Err("FAB_NEEDS must have a single plain literal assignment".to_owned());
    };
    if lhs.trim() != "FAB_NEEDS" || rhs_first.starts_with('=') {
        return Err("FAB_NEEDS must have a single plain literal assignment".to_owned());
    }
    let mut rhs = rhs_first.trim().to_owned();
    let open = rhs.chars().next();
    let close = match open {
        Some('(') => ')',
        Some('[') => ']',
        _ => {
            return Err("FAB_NEEDS must be a literal tuple of KIND=VALUE strings".to_owned());
        }
    };
    let mut cursor = start + 1;
    while !has_closing_delim(&rhs, open.unwrap(), close) && cursor < lines.len() {
        rhs.push('\n');
        rhs.push_str(&strip_comment_outside_strings(lines[cursor]));
        cursor += 1;
    }
    parse_py_string_sequence(&rhs, open.unwrap(), close)
}

fn strip_comment_outside_strings(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut quote: Option<char> = None;
    let mut escape = false;
    for ch in line.chars() {
        if escape {
            out.push(ch);
            escape = false;
            continue;
        }
        if let Some(q) = quote {
            out.push(ch);
            if ch == '\\' {
                escape = true;
            } else if ch == q {
                quote = None;
            }
        } else if ch == '#' {
            break;
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
    out
}

fn is_fab_needs_binding(code: &str) -> bool {
    let trimmed = code.trim();
    if let Some(rest) = trimmed.strip_prefix("FAB_NEEDS") {
        let r = rest.trim_start();
        if r.starts_with('=') && !r.starts_with("==") {
            return true;
        }
        if r.starts_with("+=") || r.starts_with(':') {
            return true;
        }
    }
    if let Some(rest) = trimmed.strip_prefix("del ") {
        if rest.trim() == "FAB_NEEDS" {
            return true;
        }
    }
    false
}

fn has_closing_delim(text: &str, open: char, close: char) -> bool {
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut escape = false;
    for ch in text.chars() {
        if escape {
            escape = false;
            continue;
        }
        if let Some(q) = quote {
            if ch == '\\' {
                escape = true;
            } else if ch == q {
                quote = None;
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else if ch == open {
            depth += 1;
        } else if ch == close {
            depth -= 1;
            if depth == 0 {
                return true;
            }
        }
    }
    false
}

fn parse_py_string_sequence(
    text: &str,
    open: char,
    close: char,
) -> Result<Vec<String>, String> {
    let trimmed = text.trim();
    let Some(inner) = trimmed
        .strip_prefix(open)
        .and_then(|s| s.strip_suffix(close))
    else {
        return Err("FAB_NEEDS must be a literal tuple of KIND=VALUE strings".to_owned());
    };
    let mut items = Vec::new();
    let mut chars = inner.chars().peekable();
    let mut saw_comma = false;
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        if ch == ',' {
            saw_comma = true;
            chars.next();
            continue;
        }
        if ch != '\'' && ch != '"' {
            return Err("FAB_NEEDS must be a literal tuple of KIND=VALUE strings".to_owned());
        }
        let q = chars.next().unwrap();
        let mut s = String::new();
        let mut closed = false;
        while let Some(c) = chars.next() {
            if c == '\\' {
                let Some(next) = chars.next() else {
                    return Err("unterminated escape in FAB_NEEDS".to_owned());
                };
                match next {
                    'n' => s.push('\n'),
                    't' => s.push('\t'),
                    'r' => s.push('\r'),
                    '\\' => s.push('\\'),
                    '\'' => s.push('\''),
                    '\x22' => s.push('\x22'),
                    other => {
                        s.push('\\');
                        s.push(other);
                    }
                }
            } else if c == q {
                closed = true;
                break;
            } else {
                s.push(c);
            }
        }
        if !closed || !s.contains('=') {
            return Err("FAB_NEEDS must be a literal tuple of KIND=VALUE strings".to_owned());
        }
        items.push(s);
    }
    // Single parenthesized string without trailing comma is a str, not a tuple, in Python.
    if open == '(' && items.len() == 1 && !saw_comma {
        return Err("FAB_NEEDS must be a literal tuple of KIND=VALUE strings".to_owned());
    }
    Ok(items)
}

pub fn declared_needs<F>(
    mut read_blob: F,
    tip: &str,
    modules: &[String],
    held: &BTreeSet<String>,
) -> BTreeMap<String, Vec<String>>
where
    F: FnMut(&str, &str) -> Option<String>,
{
    let mut found = BTreeMap::new();
    for module in modules {
        let stem = module.replace('.', "/");
        let py = format!("{stem}.py");
        let init = format!("{stem}/__init__.py");
        let path = if held.contains(&py) {
            py
        } else if held.contains(&init) {
            init
        } else {
            continue;
        };
        if let Some(source) = read_blob(tip, &path) {
            if let Ok(needs) = parse_fab_needs(&source) {
                if !needs.is_empty() {
                    found.insert(module.clone(), needs);
                }
            }
        }
    }
    found
}
