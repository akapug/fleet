
use fleetd_infra::json::truthy_opt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub const FIELDS: &[&str] = &[
    "priority",
    "control",
    "cache_results",
    "rerun_since",
    "focus",
    "push_qualification",
];

pub const PUSH_FIELDS: &[&str] = &[
    "v",
    "common_id",
    "remote_id",
    "target_ref",
    "base",
    "policy_hash",
    "execution",
];

pub const EXECUTION_FIELDS: &[&str] = &["v", "cpu_millicores", "threads_max", "suite_defaults"];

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

pub const PUSH_OVERRIDE_FIELDS: &[&str] = &[
    "suite",
    "argv",
    "setup",
    "input",
    "source",
    "carry",
    "compiler_use",
    "python",
    "docker",
    "user_manager",
    "unsandboxed",
    "userns",
    "placement",
    "isolated_sockets",
    "isolated_toolchain",
    "isolated_network",
    "isolated_limits",
];

pub const PUSH_QUAL_VERSION: i64 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestOptionsRefusal {
    pub code: String,
    pub detail: String,
}

impl TestOptionsRefusal {
    pub fn new(code: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            detail: detail.into(),
        }
    }

    pub fn invalid(detail: impl Into<String>) -> Self {
        Self::new("INVALID", detail)
    }
}

impl fmt::Display for TestOptionsRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for TestOptionsRefusal {}

/// Validate 40-character lowercase hex commit SHA (`sources.HEX40`).
pub fn is_hex40(s: &str) -> bool {
    fleetd_infra::crypto::is_lower_hex(s, 40)
}


#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushExecution {
    pub v: i64,
    pub cpu_millicores: i64,
    pub threads_max: i64,
    pub suite_defaults: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushContext {
    pub v: i64,
    pub common_id: String,
    pub remote_id: String,
    pub target_ref: String,
    pub base: String,
    pub policy_hash: String,
    pub execution: PushExecution,
}

pub fn push_execution(value: &Value) -> Result<PushExecution, TestOptionsRefusal> {
    let err = || {
        TestOptionsRefusal::invalid(
            "push execution needs its closed version-1 CPU/thread and suite-defaults policy",
        )
    };
    let Some(obj) = value.as_object() else {
        return Err(err());
    };
    if obj.len() != EXECUTION_FIELDS.len()
        || EXECUTION_FIELDS.iter().any(|k| !obj.contains_key(*k))
    {
        return Err(err());
    }
    let Some(v) = obj["v"].as_i64() else {
        return Err(err());
    };
    if v != PUSH_QUAL_VERSION || obj["suite_defaults"].as_bool() != Some(true) {
        return Err(err());
    }
    let Some(cpu) = obj["cpu_millicores"].as_i64() else {
        return Err(err());
    };
    let Some(threads) = obj["threads_max"].as_i64() else {
        return Err(err());
    };
    if cpu <= 0 || threads < 1 {
        return Err(err());
    }
    Ok(PushExecution {
        v,
        cpu_millicores: cpu,
        threads_max: threads,
        suite_defaults: true,
    })
}

pub fn push_context(value: &Value) -> Result<PushContext, TestOptionsRefusal> {
    let Some(obj) = value.as_object() else {
        return Err(TestOptionsRefusal::invalid(
            "push_qualification needs its closed version-1 scope",
        ));
    };
    if obj.len() != PUSH_FIELDS.len()
        || PUSH_FIELDS.iter().any(|k| !obj.contains_key(*k))
        || obj["v"].as_i64() != Some(PUSH_QUAL_VERSION)
    {
        return Err(TestOptionsRefusal::invalid(
            "push_qualification needs its closed version-1 scope",
        ));
    }
    for key in ["common_id", "remote_id", "policy_hash"] {
        let Some(s) = obj[key].as_str() else {
            return Err(TestOptionsRefusal::invalid(format!(
                "push_qualification.{key} must be SHA256"
            )));
        };
        if !fleetd_infra::crypto::is_lower_hex(s, 64) {
            return Err(TestOptionsRefusal::invalid(format!(
                "push_qualification.{key} must be SHA256"
            )));
        }
    }
    let Some(base) = obj["base"].as_str() else {
        return Err(TestOptionsRefusal::invalid(
            "push_qualification.base must be a full uploaded commit",
        ));
    };
    if !is_hex40(base) {
        return Err(TestOptionsRefusal::invalid(
            "push_qualification.base must be a full uploaded commit",
        ));
    }
    let Some(target_ref) = obj["target_ref"].as_str() else {
        return Err(TestOptionsRefusal::invalid(
            "push_qualification.target_ref must name the checkout's declared trunk branch (refs/heads/BRANCH)",
        ));
    };
    if !target_ref.starts_with("refs/heads/") {
        return Err(TestOptionsRefusal::invalid(
            "push_qualification.target_ref must name the checkout's declared trunk branch (refs/heads/BRANCH)",
        ));
    }
    let execution = push_execution(&obj["execution"])?;
    Ok(PushContext {
        v: PUSH_QUAL_VERSION,
        common_id: obj["common_id"].as_str().unwrap().to_owned(),
        remote_id: obj["remote_id"].as_str().unwrap().to_owned(),
        target_ref: target_ref.to_owned(),
        base: base.to_owned(),
        policy_hash: obj["policy_hash"].as_str().unwrap().to_owned(),
        execution,
    })
}

pub fn validate(request: &Value, kind: Option<&str>) -> Result<(), TestOptionsRefusal> {
    let Some(obj) = request.as_object() else {
        return Err(TestOptionsRefusal::invalid("request must be a JSON object"));
    };
    if let Some(pq) = obj.get("push_qualification") {
        push_context(pq)?;
        if ["control", "rerun_since", "focus"]
            .iter()
            .any(|k| truthy_opt(obj.get(*k)))
        {
            return Err(TestOptionsRefusal::invalid(
                "push qualification derives its own full plan, without selection overrides",
            ));
        }
        if PUSH_OVERRIDE_FIELDS.iter().any(|k| obj.contains_key(*k))
            || obj.get("isolated_home") == Some(&Value::Bool(false))
        {
            return Err(TestOptionsRefusal::invalid(
                "push qualification uses the configured execution context, without caller overrides",
            ));
        }
    }
    for name in ["focus", "cache_results"] {
        if let Some(v) = obj.get(name) {
            if !v.is_boolean() {
                return Err(TestOptionsRefusal::invalid(format!(
                    "{name} must be boolean"
                )));
            }
        }
    }
    match obj.get("control") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if s == "main" => {}
        _ => {
            return Err(TestOptionsRefusal::invalid(
                "control must be main (the configured land target, not a guessed branch)",
            ));
        }
    }
    if let Some(since) = obj.get("rerun_since") {
        if !since.is_null() {
            let valid = since.as_str().is_some_and(is_hex40);
            if !valid {
                return Err(TestOptionsRefusal::invalid(
                    "rerun_since must name a full uploaded commit",
                ));
            }
        }
    }
    if let Some(k) = kind {
        if k != "TEST"
            && FIELDS
                .iter()
                .filter(|&&f| f != "priority")
                .any(|&f| truthy_opt(obj.get(f)))
        {
            return Err(TestOptionsRefusal::invalid(
                "control/cache_results/rerun_since/focus apply only to TEST",
            ));
        }
    }
    Ok(())
}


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
