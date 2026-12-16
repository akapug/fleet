//! Native `TEST` selection, standalone observations, and push qualification binding.
//!
//! Port of gen3 `fabd/testoptions.py`. No cache-hit authority is invented here: absent a
//! complete runtime import-input witness every requested module executes again.

use crate::policy::canonical_json_bytes;
use crate::steps::is_sha256_hex;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::json::truthy_opt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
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
    "placement",
    "isolated_sockets",
    "isolated_toolchain",
    "isolated_network",
    "isolated_limits",
];

pub const MODULES_PLACEHOLDER: &str = "{modules}";
pub const CONTROL_ROLE: &str = "control";
pub const EVIDENCE_PROTOCOL: i64 = 1;
pub const PUSH_QUAL_VERSION: i64 = 1;

/// Structured refusal matching gen3 `fabd/wire.py:Refusal`.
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
    s.len() == 40
        && s.bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Strict canonical JSON encoding matching `fabd/canon.py` (rejects floats).
pub fn canon_digest_hex(value: &Value) -> Result<String, TestOptionsRefusal> {
    fn check(v: &Value) -> Result<(), TestOptionsRefusal> {
        match v {
            Value::Null | Value::Bool(_) | Value::String(_) => Ok(()),
            Value::Number(n) => {
                if n.is_i64() || n.is_u64() {
                    Ok(())
                } else {
                    Err(TestOptionsRefusal::invalid(
                        "floats have no canonical form here",
                    ))
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    check(item)?;
                }
                Ok(())
            }
            Value::Object(map) => {
                for val in map.values() {
                    check(val)?;
                }
                Ok(())
            }
        }
    }
    check(value)?;
    let bytes = canonical_json_bytes(value)
        .map_err(|e| TestOptionsRefusal::invalid(format!("canonical json failed: {e}")))?;
    Ok(sha256_hex(&bytes))
}

// ---------------------------------------------------------------------------
// Push qualification execution & context validation (`testoptions.py:22-72`)
// ---------------------------------------------------------------------------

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

/// Validate closed version-1 push execution policy (`fabd/testoptions.py:22`).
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

/// Normalize resource spec matching `fabd/policy.py:resources` (`fabd/policy.py:127`).
pub fn normalize_resources(doc: &Value) -> Result<BTreeMap<String, i64>, TestOptionsRefusal> {
    const REQUIRED: &[&str] = &["cpu_millicores", "memory_bytes", "scratch_bytes", "wall_ms"];
    const OPTIONAL: &[&str] = &["cpu_min_millicores"];
    let Some(obj) = doc.as_object() else {
        return Err(TestOptionsRefusal::invalid(
            "push execution resources are invalid",
        ));
    };
    for k in obj.keys() {
        if !REQUIRED.contains(&k.as_str()) && !OPTIONAL.contains(&k.as_str()) {
            return Err(TestOptionsRefusal::invalid(
                "push execution resources are invalid",
            ));
        }
    }
    let mut out = BTreeMap::new();
    for &key in REQUIRED {
        let Some(v) = obj.get(key).and_then(Value::as_i64) else {
            return Err(TestOptionsRefusal::invalid(
                "push execution resources are invalid",
            ));
        };
        let min = if matches!(key, "scratch_bytes" | "wall_ms") {
            0
        } else {
            1
        };
        if v < min {
            return Err(TestOptionsRefusal::invalid(
                "push execution resources are invalid",
            ));
        }
        out.insert(key.to_owned(), v);
    }
    if let Some(min_cpu_val) = obj.get("cpu_min_millicores") {
        let Some(min_cpu) = min_cpu_val.as_i64() else {
            return Err(TestOptionsRefusal::invalid(
                "push execution resources are invalid",
            ));
        };
        if min_cpu < 1 || min_cpu > out["cpu_millicores"] {
            return Err(TestOptionsRefusal::invalid(
                "push execution resources are invalid",
            ));
        }
        out.insert("cpu_min_millicores".to_owned(), min_cpu);
    }
    Ok(out)
}

/// Verify actual normalized resources/threads/isolated_home match the bound push execution policy
/// (`fabd/testoptions.py:36`).
pub fn accepted_push_execution(
    context: &PushContext,
    suite_resources: &Value,
    suite_isolated_home: bool,
    actual_resources: &Value,
    threads_max: Option<i64>,
    isolated_home: bool,
) -> Result<PushExecution, TestOptionsRefusal> {
    let execution = push_execution(&serde_json::to_value(&context.execution).unwrap())?;
    let actual = normalize_resources(actual_resources)?;
    let mut expected_doc = suite_resources
        .as_object()
        .cloned()
        .ok_or_else(|| TestOptionsRefusal::invalid("push execution resources are invalid"))?;
    expected_doc.insert("cpu_millicores".to_owned(), json!(execution.cpu_millicores));
    let expected = normalize_resources(&Value::Object(expected_doc))?;
    if actual != expected
        || threads_max != Some(execution.threads_max)
        || isolated_home != suite_isolated_home
    {
        return Err(TestOptionsRefusal::new(
            "PUSH_EXECUTION_MISMATCH",
            "normalized execution differs from the bound push CPU/thread and suite-defaults policy",
        ));
    }
    Ok(execution)
}

/// Validate closed version-1 `push_qualification` scope (`fabd/testoptions.py:61`).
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
        if !is_sha256_hex(s) {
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

/// Resolve and validate job priority against operator policy (`fabd/testoptions.py:77`).
pub fn priority(
    value: Option<&Value>,
    priority_default: &str,
    research_priority: &str,
    priority_order: &[String],
) -> Result<String, TestOptionsRefusal> {
    let chosen = match value {
        None | Some(Value::Null) => priority_default,
        Some(Value::String(s)) if s == "research" => research_priority,
        Some(Value::String(s)) => s.as_str(),
        Some(_) => {
            return Err(TestOptionsRefusal::invalid(format!(
                "priority must name one of {}",
                priority_order.join(", ")
            )));
        }
    };
    if !priority_order.iter().any(|p| p == chosen) {
        return Err(TestOptionsRefusal::invalid(format!(
            "priority must name one of {}",
            priority_order.join(", ")
        )));
    }
    Ok(chosen.to_owned())
}

/// Validate request test-option fields and cross-field constraints (`fabd/testoptions.py:86`).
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

// ---------------------------------------------------------------------------
// Module name & FAB_NEEDS helpers (`fabd/testoptions.py:244-312`)
// ---------------------------------------------------------------------------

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

/// Complete unittest/tests modules named in a plain argv (`fabd/testoptions.py:244`).
pub fn argv_modules(argv: &[String]) -> Vec<String> {
    if argv.len() < 4 {
        return Vec::new();
    }
    let is_mod = argv[1] == "-m" && (argv[2] == "unittest" || argv[2] == "tests");
    if !is_mod {
        return Vec::new();
    }
    // Gen3 0e9fb3cb76: undo client_cli::fold_modules for discovery only. Never
    // interpret --modules-from (job data) or unittest options as a module list.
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

/// Every candidate `.py` / `/__init__.py` path for each dotted prefix of `named` (`fabd/testoptions.py:262`).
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

/// Narrow test IDs (`pkg.mod.Cls.test_a`) to their longest present module in `held` (`fabd/testoptions.py:269`).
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

/// Parse top-level `FAB_NEEDS = (...)` or `[...]` literal `KIND=VALUE` strings
/// (matching `land/checks/select.py:needs_of`).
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

/// Extract `{module: [FAB_NEEDS...]}` for modules present in `held` (`fabd/testoptions.py:292`).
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

// ---------------------------------------------------------------------------
// Selection / Control / Bind / Qualifying-push seams (`testoptions.py:109-404`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionResult {
    pub modules: Vec<String>,
    pub left: Vec<String>,
    pub guards: Vec<String>,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

/// Host seam for `resolve()` so callers can plug in repo storage, land refs, and selector.
pub trait ResolveHost {
    fn tree_of(&self, commit: &str) -> Option<String>;
    fn is_ancestor(&self, base: &str, tip: &str) -> Result<bool, TestOptionsRefusal>;
    fn ls_tree_paths(&self, commit: &str, paths: &[String]) -> Result<BTreeSet<String>, TestOptionsRefusal>;
    fn read_blob(&self, commit: &str, path: &str) -> Option<String>;
    fn read_control_ref(
        &self,
        target_ref: &str,
        preview: bool,
    ) -> Result<Option<String>, TestOptionsRefusal>;
    fn sync_control_target(&self, target_ref: &str, base: &str) -> Result<(), TestOptionsRefusal>;
    fn select_modules(
        &self,
        base: Option<&str>,
        tip: &str,
        select_conf: &Value,
        hand: &[String],
        readers: bool,
    ) -> Result<SelectionResult, TestOptionsRefusal>;
    fn selector_id(&self) -> Result<String, TestOptionsRefusal>;
}

#[derive(Debug, Clone)]
pub struct ResolveConfig {
    pub land_target_ref: String,
    pub land_select: Value,
    pub suite_argv: Vec<String>,
    pub suite_resources: Value,
    pub suite_isolated_home: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedTestOptions {
    pub tip: Option<String>,
    pub argv: Vec<String>,
    pub info: Map<String, Value>,
}

/// Return effective `tip`, `argv`, and visible selection/observation contract (`fabd/testoptions.py:109`).
#[allow(clippy::too_many_arguments)]
pub fn resolve(
    host: &dyn ResolveHost,
    request: &Value,
    config: &ResolveConfig,
    kind: Option<&str>,
    argv: Option<&[String]>,
    preview: bool,
) -> Result<ResolvedTestOptions, TestOptionsRefusal> {
    validate(request, kind)?;
    let obj = request.as_object().unwrap();
    let active = FIELDS
        .iter()
        .filter(|&&f| f != "priority")
        .any(|&f| truthy_opt(obj.get(f)));
    let mut tip = obj.get("tip").and_then(Value::as_str).map(str::to_owned);
    let mut info = Map::new();
    let caller_argv: Vec<String> = argv.map(|a| a.to_vec()).unwrap_or_default();

    if !active {
        if let Some(ref tip_sha) = tip {
            if is_hex40(tip_sha) {
                let named = argv_modules(&caller_argv);
                if !named.is_empty() {
                    let held = host.ls_tree_paths(tip_sha, &id_paths(&named))?;
                    let modules = id_modules(&caller_argv, &held);
                    if !modules.is_empty() {
                        let needs = declared_needs(
                            |c, p| host.read_blob(c, p),
                            tip_sha,
                            &modules,
                            &held,
                        );
                        if !needs.is_empty() {
                            info.insert("declared_needs".to_owned(), json!(needs));
                        }
                    }
                }
            }
        }
        return Ok(ResolvedTestOptions {
            tip,
            argv: caller_argv,
            info,
        });
    }

    let Some(initial_tip) = tip.clone() else {
        return Err(TestOptionsRefusal::invalid(
            "tip must name a full uploaded commit",
        ));
    };
    if !is_hex40(&initial_tip) {
        return Err(TestOptionsRefusal::invalid(
            "tip must name a full uploaded commit",
        ));
    }

    let mut base: Option<String> = None;
    let context = match obj.get("push_qualification") {
        Some(v) => Some(push_context(v)?),
        None => None,
    };

    if let Some(ref ctx) = context {
        let mut merged_res = config
            .suite_resources
            .as_object()
            .cloned()
            .unwrap_or_default();
        if let Some(req_res) = obj.get("resources").and_then(Value::as_object) {
            for (k, v) in req_res {
                merged_res.insert(k.clone(), v.clone());
            }
        }
        let threads_max = obj.get("threads_max").and_then(Value::as_i64);
        let isolated_home = obj
            .get("isolated_home")
            .and_then(Value::as_bool)
            .unwrap_or(config.suite_isolated_home);
        let exec = accepted_push_execution(
            ctx,
            &config.suite_resources,
            config.suite_isolated_home,
            &Value::Object(merged_res),
            threads_max,
            isolated_home,
        )?;
        info.insert("execution".to_owned(), json!(exec));
        // The destination is the checkout's declared trunk (git config fab.trunkRef / fab.trunkRemote), which the
        // pre-push hook read before it asked; land.target_ref is where a fabd LAND pushes, not the trunk's store, so it
        // is never compared here (gen3 fabd/testoptions.py, 74abe8b820: the comparison refused every push of a
        // checkout whose trunk is not that copy).
        let base_tree = host.tree_of(&ctx.base).ok_or_else(|| {
            TestOptionsRefusal::new("SOURCE_MISSING", "push qualification base is not held")
        })?;
        if !host.is_ancestor(&ctx.base, &initial_tip)? {
            return Err(TestOptionsRefusal::invalid(
                "push qualification base is not an ancestor of its tip",
            ));
        }
        base = Some(ctx.base.clone());
        info.insert("push_qualification".to_owned(), json!(ctx));
        info.insert("base".to_owned(), json!(ctx.base));
        info.insert("base_tree".to_owned(), json!(base_tree));
        info.insert("selector".to_owned(), json!(host.selector_id()?));
        info.insert(
            "select_hash".to_owned(),
            json!(canon_digest_hex(&config.land_select)?),
        );
    }

    if truthy_opt(obj.get("control")) || truthy_opt(obj.get("focus")) {
        let target = &config.land_target_ref;
        let control_base = host.read_control_ref(target, preview)?.ok_or_else(|| {
            TestOptionsRefusal::new(
                "TARGET_MISSING",
                format!(
                    "{target} has no control commit; fetch its declared main history and try fab test --focus --plan --repo /ABS/LANE (a lane also reads origin/<branch>)"
                ),
            )
        })?;
        if !preview {
            host.sync_control_target(target, &control_base)?;
        }
        if host.tree_of(&control_base).is_none() {
            return Err(TestOptionsRefusal::new(
                "SOURCE_MISSING",
                format!(
                    "control history {control_base} is not held; preview never fetches it"
                ),
            ));
        }
        base = Some(control_base.clone());
        info.insert("target_ref".to_owned(), json!(target));
        info.insert("base".to_owned(), json!(control_base));
        if truthy_opt(obj.get("control")) {
            tip = Some(control_base);
            info.insert("control".to_owned(), json!("main"));
        }
    }

    let effective_tip = tip.as_deref().unwrap();
    if host.tree_of(effective_tip).is_none() {
        return Err(TestOptionsRefusal::new(
            "SOURCE_MISSING",
            "upload the requested tip before selection",
        ));
    }

    let command: &[String] = if context.is_some() {
        &config.suite_argv
    } else if !caller_argv.is_empty() {
        &caller_argv
    } else {
        &config.suite_argv
    };
    if command.len() < 4 || command[1] != "-m" || command[2] != "unittest" {
        return Err(TestOptionsRefusal::invalid(
            "native test observations/focus require PYTHON -m unittest MODULE... or a suite with {modules}",
        ));
    }
    if context.is_some()
        && (obj.get("argv").is_some_and(|v| !v.is_null())
            || command[3..] != [MODULES_PLACEHOLDER.to_owned()])
    {
        return Err(TestOptionsRefusal::invalid(
            "push qualification requires the configured unittest {modules} suite, without caller argv",
        ));
    }

    let flags: Vec<String> = command[3..]
        .iter()
        .filter(|w| FLAGS.contains(&w.as_str()))
        .cloned()
        .collect();
    let mut modules: Vec<String> = command[3..]
        .iter()
        .filter(|w| !FLAGS.contains(&w.as_str()))
        .cloned()
        .collect();
    let is_template = modules.len() == 1 && modules[0] == MODULES_PLACEHOLDER;
    if !is_template
        && (modules.is_empty() || modules.iter().any(|m| !is_dotted_identifier(m)))
    {
        return Err(TestOptionsRefusal::invalid(
            "name complete unittest modules; partial ids and discovery are not observations",
        ));
    }

    if context.is_some() || truthy_opt(obj.get("focus")) || is_template {
        if config.land_select.get("kind").and_then(Value::as_str) != Some("python-modules") {
            return Err(TestOptionsRefusal::new(
                "SELECT_DECLARATION",
                "focus requires land.select.kind=python-modules",
            ));
        }
        let selection_tip = if truthy_opt(obj.get("focus")) {
            initial_tip.as_str()
        } else {
            effective_tip
        };
        let sel_base = if context.is_some() || truthy_opt(obj.get("focus")) {
            base.as_deref()
        } else {
            None
        };
        let hand: &[String] = if is_template { &[] } else { &modules };
        let picked = host.select_modules(sel_base, selection_tip, &config.land_select, hand, false)?;
        if context.is_some() && !picked.left.is_empty() {
            return Err(TestOptionsRefusal::new(
                "PUSH_QUALIFICATION_PARTIAL",
                "a capped selection cannot mint a whole-plan push witness",
            ));
        }
        modules = picked.modules.clone();
        let mut sel_obj = serde_json::to_value(&picked)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        sel_obj.insert("tip".to_owned(), json!(selection_tip));
        info.insert("selection".to_owned(), Value::Object(sel_obj));
    }

    modules = modules
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if modules.is_empty() {
        return Err(TestOptionsRefusal::new(
            "SELECT_EMPTY",
            "no test modules selected; no successful job is synthesized",
        ));
    }

    let mut check_paths = Vec::with_capacity(modules.len() * 2);
    for m in &modules {
        let stem = m.replace('.', "/");
        check_paths.push(format!("{stem}.py"));
        check_paths.push(format!("{stem}/__init__.py"));
    }
    let held = host.ls_tree_paths(effective_tip, &check_paths)?;
    for m in &modules {
        let stem = m.replace('.', "/");
        if !held.contains(&format!("{stem}.py")) && !held.contains(&format!("{stem}/__init__.py")) {
            return Err(TestOptionsRefusal::new(
                "SELECT_UNKNOWN_MODULE",
                format!("{m} is not a module of the selected commit"),
            ));
        }
    }

    let needs = declared_needs(|c, p| host.read_blob(c, p), effective_tip, &modules, &held);
    info.insert("modules".to_owned(), json!(modules));
    info.insert("flags".to_owned(), json!(flags));
    info.insert("observed".to_owned(), json!(true));
    info.insert("declared_needs".to_owned(), json!(needs));

    if truthy_opt(obj.get("cache_results"))
        || truthy_opt(obj.get("rerun_since"))
        || truthy_opt(obj.get("control"))
    {
        info.insert(
            "cache_results".to_owned(),
            json!(truthy_opt(obj.get("cache_results"))),
        );
        info.insert("cache_reuse".to_owned(), json!("UNKNOWN"));
        info.insert(
            "cache_reason".to_owned(),
            json!("no complete runtime import-input witness; fresh execution required"),
        );
    }

    if let Some(since) = obj.get("rerun_since").and_then(Value::as_str) {
        if host.tree_of(since).is_none() {
            return Err(TestOptionsRefusal::new(
                "SOURCE_MISSING",
                format!("upload rerun_since commit {since} first"),
            ));
        }
        let impact = host.select_modules(Some(since), effective_tip, &config.land_select, &[], true)?;
        let impacted: BTreeSet<&str> = impact
            .modules
            .iter()
            .chain(impact.left.iter())
            .map(String::as_str)
            .collect();
        let affected: Vec<String> = modules
            .iter()
            .filter(|m| impacted.contains(m.as_str()))
            .cloned()
            .collect();
        info.insert("rerun_since".to_owned(), json!(since));
        info.insert("affected".to_owned(), json!(affected));
        info.insert("rerun".to_owned(), json!(modules));
        info.insert("inherited".to_owned(), json!([]));
    }

    let mut effective_argv = command[..3].to_vec();
    effective_argv.extend(flags);
    effective_argv.extend(modules);
    Ok(ResolvedTestOptions {
        tip,
        argv: effective_argv,
        info,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutorQualification {
    pub runner: String,
    pub audit_runner: String,
    pub audit_worker: String,
}

/// Bind standalone `TEST` observation & qualification metadata onto `doc` (`fabd/testoptions.py:315`).
pub fn bind(
    doc: &mut Map<String, Value>,
    info: &mut Map<String, Value>,
    config: &Value,
    revision: i64,
    executor: &ExecutorQualification,
) -> Result<(), TestOptionsRefusal> {
    if !info.contains_key("modules") {
        return Ok(());
    }
    if let Some(pq_val) = info.get("push_qualification") {
        let ctx = push_context(pq_val)?;
        let default_suite = config
            .get("ci")
            .and_then(|c| c.get("default_suite"))
            .and_then(Value::as_str)
            .unwrap_or("default");
        let suite = config
            .get("ci")
            .and_then(|c| c.get("suites"))
            .and_then(|s| s.get(default_suite))
            .ok_or_else(|| TestOptionsRefusal::invalid("default suite missing"))?;
        let suite_res = suite
            .get("resources")
            .ok_or_else(|| TestOptionsRefusal::invalid("suite resources missing"))?;
        let suite_iso = suite
            .get("isolated_home")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let doc_res = doc
            .get("resources")
            .ok_or_else(|| TestOptionsRefusal::invalid("doc resources missing"))?;
        let doc_threads = doc.get("threads_max").and_then(Value::as_i64);
        let doc_iso = doc
            .get("isolated_home")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let exec = accepted_push_execution(
            &ctx,
            suite_res,
            suite_iso,
            doc_res,
            doc_threads,
            doc_iso,
        )?;
        info.insert("execution".to_owned(), json!(exec));
    }

    doc.insert("test_options".to_owned(), Value::Object(info.clone()));
    let modules = info["modules"].clone();
    let flags = info
        .get("flags")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let argv_prefix: Vec<Value> = doc
        .get("argv")
        .and_then(Value::as_array)
        .map(|a| a.iter().take(3).cloned().collect())
        .unwrap_or_default();
    let mut templated_argv = argv_prefix;
    templated_argv.extend(flags.clone());
    templated_argv.push(json!(MODULES_PLACEHOLDER));

    let config_hash = canon_digest_hex(config)?;
    let mut scope = Map::new();
    for k in [
        "suite",
        "resources",
        "placement",
        "isolated_home",
        "executor",
        "compiler_use",
        "input",
        "artifacts",
        "threads_max",
        "python",
        "docker",
        "user_manager",
        "unsandboxed",
        "carry",
        "setup",
        "compile_cache",
    ] {
        scope.insert(k.to_owned(), doc.get(k).cloned().unwrap_or(Value::Null));
    }
    scope.insert("argv".to_owned(), Value::Array(templated_argv));
    scope.insert("config".to_owned(), json!(config_hash));
    scope.insert("runner".to_owned(), json!(executor.runner));
    scope.insert("audit_runner".to_owned(), json!(executor.audit_runner));
    scope.insert("audit_worker".to_owned(), json!(executor.audit_worker));
    scope.insert("evidence_protocol".to_owned(), json!(EVIDENCE_PROTOCOL));
    let suite_key = canon_digest_hex(&Value::Object(scope))?;

    let base_sha = if info.contains_key("push_qualification") {
        info.get("base").cloned().unwrap_or(Value::Null)
    } else {
        doc.get("tip").cloned().unwrap_or(Value::Null)
    };
    let red_exits = config
        .get("land")
        .and_then(|l| l.get("red"))
        .and_then(|r| r.get("red_exits"))
        .cloned()
        .unwrap_or_else(|| json!([1]));
    let guards = info
        .get("selection")
        .and_then(|s| s.get("guards"))
        .cloned()
        .unwrap_or_else(|| json!([]));

    doc.insert(
        "land_child".to_owned(),
        json!({
            "role": CONTROL_ROLE,
            "standalone": true,
            "modules": modules,
            "sha": doc.get("tip").cloned().unwrap_or(Value::Null),
            "base": base_sha,
            "suite_key": suite_key,
            "whole": false,
            "red_exits": red_exits,
            "audits": {
                "required": guards,
                "modules": info["modules"],
                "flags": flags,
            },
        }),
    );

    let mut qual = Map::new();
    qual.insert("config_revision".to_owned(), json!(revision));
    qual.insert("config_hash".to_owned(), json!(config_hash));
    qual.insert("runner".to_owned(), json!(executor.runner));
    qual.insert("audit_runner".to_owned(), json!(executor.audit_runner));
    qual.insert("audit_worker".to_owned(), json!(executor.audit_worker));
    doc.insert("qualification".to_owned(), Value::Object(qual));
    let spec_hash = canon_digest_hex(&Value::Object(doc.clone()))?;
    if let Some(q) = doc.get_mut("qualification").and_then(Value::as_object_mut) {
        q.insert("spec_hash".to_owned(), json!(spec_hash));
    }
    Ok(())
}
