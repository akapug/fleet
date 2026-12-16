//! Gen5 Duty 3 Slice 3: Native compute dispatch options (`fabd/computeoptions.py`),
//! per-thread one-instant projection scope (`fabd/projscope.py`), and the four-rung
//! box-inventory provider chain (`fabd/boxes.py`).

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::read_regular;
use fleetd_infra::json::encode_compact_sorted;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::any::{Any, TypeId};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

// ---------------------------------------------------------------------------
// Constants & environment variable names (exact gen3 defaults)
// ---------------------------------------------------------------------------

/// Historical isolated-sockets profile (`computeoptions.py:14`).
pub const SOCKET_PROFILE: &str = "helm-unittest-v1";
/// Allowed `--isolated-toolchain` values (`computeoptions.py:83`).
pub const ALLOWED_TOOLCHAINS: &[&str] = &["private-job-v1", "warm-rust-v1"];
/// Allowed gate identity formats (`computeoptions.py:118`).
pub const ALLOWED_GATE_FORMATS: &[&str] = &["fab-gate-job-v2", "helm-fab-gate-job-v2"];
/// Allowed gate classes (`computeoptions.py:134`).
pub const ALLOWED_GATE_CLASSES: &[&str] = &["ordinary", "shadow", "land-authority"];
/// Exclusive upper bound on gate queue/execution milliseconds (`computeoptions.py:60,129`).
pub const MAX_GATE_DURATION_MS: u64 = 315_576_000_000;
/// Unconsented SSH candidate note (`boxes.py:43-44`).
pub const CANDIDATE_NOTE: &str =
    "listed from the SSH config, not probed — opt in with FAB_BOXES_SSH_CONSENT=all or name this host in it";

pub const ENV_MIN_CORE_SPEED: &str = "FAB_MIN_CORE_SPEED";
pub const ENV_SOURCE_LAYOUTS: &str = "FAB_SOURCE_LAYOUTS";
pub const ENV_STORAGE_MATRIX_HOSTS: &str = "FAB_STORAGE_MATRIX_HOSTS";
pub const ENV_BOXES_SSH_CONSENT: &str = "FAB_BOXES_SSH_CONSENT";
pub const ENV_BOXES_SSH_CONFIG: &str = "FAB_BOXES_SSH_CONFIG";
pub const ENV_BOXES_EXTERNAL_CLI: &str = "FAB_BOXES_EXTERNAL_CLI";

const GATE_FLAGS: &[&str] = &[
    "--gate-authority", "--gate-class", "--gate-execution-s", "--gate-expected-tree",
    "--gate-identity-json", "--gate-label", "--gate-queue-s", "--gate-request-key",
];

const VALUE_FLAGS: &[&str] = &[
    "--min-core-speed", "--isolated-toolchain", "--isolated-sockets", "--isolated-network",
    "--hub-port", "--fab-source-repo", "--fab-source-commit", "--fab-source-tree",
    "--gate-authority", "--gate-class", "--gate-execution-s", "--gate-expected-tree",
    "--gate-identity-json", "--gate-label", "--gate-queue-s", "--gate-request-key",
];

const SOURCE_ENV_KEYS: &[&str] = &["dir", "sha", "tree", "guard", "blob", "sha256"];
const IDENTITY_REQUIRED_KEYS: &[&str] = &["format", "repository", "tree", "scope", "interpreter", "runner"];

fn err(msg: impl Into<String>) -> ComputeOptionsError { ComputeOptionsError::new(msg) }
fn obj_str<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> { m.get(k).and_then(Value::as_str) }
fn exact_keys(m: &Map<String, Value>, keys: &[&str]) -> bool { m.len() == keys.len() && keys.iter().all(|k| m.contains_key(*k)) }
fn is_host_rest(b: &u8) -> bool { b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-') }
fn frac_milli(frac: &str) -> Option<u64> {
    if frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit()) { return None; }
    let mut buf = [b'0'; 3];
    buf[..frac.len()].copy_from_slice(frac.as_bytes());
    std::str::from_utf8(&buf).ok()?.parse().ok()
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputeOptionsError(pub String);

impl ComputeOptionsError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl fmt::Display for ComputeOptionsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ComputeOptionsError {}

// ---------------------------------------------------------------------------
// Part 1: Compute Dispatch Options (`fabd/computeoptions.py`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IsolatedLimits {
    pub memory_bytes: u64,
    pub tasks: u64,
    pub cpu_percent: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRequest {
    pub repo: Option<String>,
    pub commit: Option<String>,
    pub tree: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSpec {
    pub commit: String,
    pub tree: String,
    pub guard: Option<String>,
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateSpec {
    pub authority: String,
    pub request_key: String,
    pub expected_tree: String,
    pub identity: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub class: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_core_speed_milli: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hub_ports: Option<Vec<u16>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolated_sockets: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolated_toolchain: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolated_network: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolated_limits: Option<IsolatedLimits>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateSpec>,
}

/// Parse `--min-core-speed` / `FAB_MIN_CORE_SPEED` into integer thousandths.
/// Matches `^(?:0|[1-9][0-9]*)(?:\.[0-9]{1,3})?$` and positive signed-64 bounds.
pub fn parse_speed_milli(value: &str) -> Result<i64, ComputeOptionsError> {
    let err_fmt = || err("--min-core-speed / FAB_MIN_CORE_SPEED needs a positive decimal with at most 3 places");
    let err_range = || err("--min-core-speed / FAB_MIN_CORE_SPEED needs positive signed-64 integer thousandths");
    let (whole_str, frac_str) = match value.split_once('.') {
        Some((w, f)) if !f.is_empty() && f.len() <= 3 && f.bytes().all(|b| b.is_ascii_digit()) => (w, f),
        Some(_) => return Err(err_fmt()),
        None => (value, ""),
    };
    if whole_str.is_empty()
        || !whole_str.bytes().all(|b| b.is_ascii_digit())
        || (whole_str.len() > 1 && whole_str.starts_with('0'))
    {
        return Err(err_fmt());
    }
    let whole: i64 = whole_str.parse().map_err(|_| err_range())?;
    let frac = frac_milli(frac_str).ok_or_else(err_fmt)? as i64;
    let result = whole.checked_mul(1000).and_then(|v| v.checked_add(frac)).ok_or_else(err_range)?;
    if result <= 0 { return Err(err_range()); }
    Ok(result)
}

/// Validate a JSON object representing `isolated_limits`.
pub fn parse_limits(value: &Value) -> Result<IsolatedLimits, ComputeOptionsError> {
    const NEEDS: &str = "isolated_limits needs memory_bytes, tasks and cpu_percent";
    let map = value.as_object().filter(|m| exact_keys(m, &["memory_bytes", "tasks", "cpu_percent"])).ok_or_else(|| err(NEEDS))?;
    let read_pos = |k: &str| -> Result<u64, ComputeOptionsError> {
        let v = map.get(k).ok_or_else(|| err(NEEDS))?;
        // Reject bools, floats, negatives, and zero.
        v.as_u64().filter(|&n| n > 0).ok_or_else(|| err("isolated_limits values must be positive whole numbers"))
    };
    Ok(IsolatedLimits { memory_bytes: read_pos("memory_bytes")?, tasks: read_pos("tasks")?, cpu_percent: read_pos("cpu_percent")? })
}

/// Parse positive finite seconds to exact millisecond precision (< `MAX_GATE_DURATION_MS`).
pub fn parse_seconds_to_ms(raw: &str, name: &str) -> Result<u64, ComputeOptionsError> {
    let bad = || err(format!("--gate-{name}-s needs positive finite seconds, to millisecond precision"));
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with(['-', '+']) { return Err(bad()); }
    let (whole_str, frac_str) = match trimmed.split_once('.') {
        Some((w, f)) => {
            if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) { return Err(bad()); }
            // Trailing zeros beyond 3 places are still exact milliseconds (matching Decimal).
            let sig = f.trim_end_matches('0');
            if sig.len() > 3 { return Err(bad()); }
            (w, sig)
        }
        None => (trimmed, ""),
    };
    if whole_str.is_empty() || !whole_str.bytes().all(|b| b.is_ascii_digit()) { return Err(bad()); }
    let whole: u64 = whole_str.parse().map_err(|_| bad())?;
    let frac = frac_milli(frac_str).ok_or_else(bad)?;
    let millis = whole.checked_mul(1000).and_then(|v| v.checked_add(frac)).ok_or_else(bad)?;
    if millis == 0 || millis >= MAX_GATE_DURATION_MS { return Err(bad()); }
    Ok(millis)
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_safe_authority(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=192).contains(&b.len()) && b[0].is_ascii_alphanumeric() && b[1..].iter().all(is_host_rest)
}

fn is_shell_var_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && (b[0].is_ascii_alphabetic() || b[0] == b'_') && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

/// Validate a gate specification JSON object (`computeoptions.gate_spec`).
pub fn validate_gate_spec(doc: &Value) -> Result<GateSpec, ComputeOptionsError> {
    const NEEDS: &str = "gate needs authority, request_key, expected_tree and identity";
    const BAD_ID: &str = "gate identity must bind the declared tree and complete gate workload";
    const ALLOWED: &[&str] = &["authority", "request_key", "expected_tree", "identity", "queue_ms", "execution_ms", "label", "class"];
    let map = doc.as_object().ok_or_else(|| err(NEEDS))?;
    if !["authority", "request_key", "expected_tree", "identity"].iter().all(|r| map.contains_key(*r))
        || !map.keys().all(|k| ALLOWED.contains(&k.as_str()))
    {
        return Err(err(NEEDS));
    }
    let authority = obj_str(map, "authority").filter(|s| is_safe_authority(s)).ok_or_else(|| err("gate authority must be a safe host atom"))?.to_owned();
    let request_key = obj_str(map, "request_key").filter(|s| is_lower_hex(s, 64)).ok_or_else(|| err("gate request_key needs full lowercase 64-hex"))?.to_owned();
    let expected_tree = obj_str(map, "expected_tree").filter(|s| is_lower_hex(s, 40)).ok_or_else(|| err("gate expected_tree needs full lowercase 40-hex"))?.to_owned();

    let identity = map.get("identity").ok_or_else(|| err(BAD_ID))?;
    let id_map = identity.as_object().ok_or_else(|| err(BAD_ID))?;
    let id_keys: BTreeSet<&str> = id_map.keys().map(String::as_str).filter(|&k| k != "attempt").collect();
    let req_keys: BTreeSet<&str> = IDENTITY_REQUIRED_KEYS.iter().copied().collect();
    let format_ok = obj_str(id_map, "format").is_some_and(|f| ALLOWED_GATE_FORMATS.contains(&f));
    let attempt_ok = id_map.get("attempt").is_none_or(|v| v.as_u64().is_some_and(|n| n >= 2));
    let tree_ok = obj_str(id_map, "tree") == Some(expected_tree.as_str());
    if id_keys != req_keys || !format_ok || !attempt_ok || !tree_ok {
        return Err(err(BAD_ID));
    }
    let canonical = encode_compact_sorted(identity).map_err(|_| err("gate identity is not canonical JSON"))?;
    if sha256_hex(canonical.as_bytes()) != request_key {
        return Err(err("gate request key differs from its canonical identity"));
    }

    let parse_ms_field = |field: &str| -> Result<Option<u64>, ComputeOptionsError> {
        map.get(field)
            .map(|v| {
                v.as_u64()
                    .filter(|&n| n > 0 && n < MAX_GATE_DURATION_MS)
                    .ok_or_else(|| err(format!("gate {field} needs positive whole milliseconds")))
            })
            .transpose()
    };
    let (queue_ms, execution_ms) = (parse_ms_field("queue_ms")?, parse_ms_field("execution_ms")?);

    let label = match map.get("label") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = v.as_str()
                .filter(|s| { let n = s.chars().count(); (1..=120).contains(&n) && !s.chars().any(char::is_control) })
                .ok_or_else(|| err("gate label must be printable text of 1 to 120 characters"))?;
            Some(s.to_owned())
        }
    };
    let class = match map.get("class") {
        None => "ordinary".to_owned(),
        Some(v) => v.as_str()
            .filter(|s| ALLOWED_GATE_CLASSES.contains(s))
            .ok_or_else(|| err("gate class needs ordinary, shadow or land-authority"))?
            .to_owned(),
    };
    Ok(GateSpec { authority, request_key, expected_tree, identity: identity.clone(), queue_ms, execution_ms, label, class })
}

/// Validate a closed source descriptor (`computeoptions.source_spec`).
pub fn validate_source_spec(doc: &Value) -> Result<SourceSpec, ComputeOptionsError> {
    const ENV_ERR: &str = "source.env needs six distinct shell variable names";
    let map = doc.as_object().filter(|m| exact_keys(m, &["commit", "tree", "guard", "env"])).ok_or_else(|| err("source needs commit, tree, guard and env"))?;
    let commit = obj_str(map, "commit").filter(|s| is_lower_hex(s, 40)).ok_or_else(|| err("source.commit needs full lowercase 40-hex"))?.to_owned();
    let tree = obj_str(map, "tree").filter(|s| is_lower_hex(s, 40)).ok_or_else(|| err("source.tree needs full lowercase 40-hex"))?.to_owned();
    let guard = match map.get("guard") {
        Some(Value::Null) => None,
        Some(Value::String(g)) if !g.is_empty() && !g.starts_with('/') && !g.split('/').any(|p| matches!(p, "" | "." | "..")) => Some(g.clone()),
        _ => return Err(err("source.guard must be a source-relative file")),
    };
    let env_map = map.get("env").and_then(Value::as_object).filter(|m| m.len() == SOURCE_ENV_KEYS.len()).ok_or_else(|| err(ENV_ERR))?;
    let (mut env, mut seen_vals) = (BTreeMap::new(), BTreeSet::new());
    for &key in SOURCE_ENV_KEYS {
        let val = obj_str(env_map, key).filter(|s| is_shell_var_name(s)).ok_or_else(|| err(ENV_ERR))?;
        if !seen_vals.insert(val) { return Err(err(ENV_ERR)); }
        env.insert(key.to_owned(), val.to_owned());
    }
    Ok(SourceSpec { commit, tree, guard, env })
}

fn take_single_flag(argv: &mut Vec<String>, name: &str) -> Result<Option<String>, ComputeOptionsError> {
    // gen3's `_take` drains EVERY occurrence and the LAST wins (`fabd/client.py:1544-1554`).
    Ok(take_multi_flag(argv, name)?.pop())
}

fn take_multi_flag(argv: &mut Vec<String>, name: &str) -> Result<Vec<String>, ComputeOptionsError> {
    let mut out = Vec::new();
    while let Some(pos) = argv.iter().position(|w| w == name) {
        if pos + 1 >= argv.len() { return Err(err(format!("{name} requires a value"))); }
        out.push(argv.remove(pos + 1));
        argv.remove(pos);
    }
    Ok(out)
}

fn take_bool_flag(argv: &mut Vec<String>, name: &str) -> bool {
    if let Some(pos) = argv.iter().position(|w| w == name) { argv.remove(pos); true } else { false }
}

/// Remove compatibility compute options from `argv` with an explicit `FAB_MIN_CORE_SPEED` value.
pub fn take_options_with_env(
    argv: &mut Vec<String>,
    env_min_core_speed: Option<&str>,
) -> Result<ComputeOptions, ComputeOptionsError> {
    // Expand `--flag=value` for known VALUE_FLAGS.
    let mut expanded = Vec::with_capacity(argv.len());
    for word in argv.drain(..) {
        if let Some((name, val)) = word.split_once('=') {
            if VALUE_FLAGS.contains(&name) {
                expanded.push(name.to_owned());
                expanded.push(val.to_owned());
                continue;
            }
        }
        expanded.push(word);
    }
    *argv = expanded;

    let mut result = ComputeOptions::default();

    // --gate-* flags
    let mut gate_raw: BTreeMap<String, String> = BTreeMap::new();
    for &flag in GATE_FLAGS {
        if let Some(val) = take_single_flag(argv, flag)? {
            gate_raw.insert(flag[7..].replace('-', "_"), val);
        }
    }
    if !gate_raw.is_empty() {
        let mut doc = Map::new();
        let identity_str = gate_raw.remove("identity_json").unwrap_or_default();
        let identity: Value = serde_json::from_str(&identity_str).map_err(|_| err("--gate-identity-json needs the complete gate identity"))?;
        doc.insert("identity".to_owned(), identity);
        for name in ["queue", "execution"] {
            if let Some(raw) = gate_raw.remove(&format!("{name}_s")) {
                doc.insert(format!("{name}_ms"), json!(parse_seconds_to_ms(&raw, name)?));
            }
        }
        for (k, v) in gate_raw { doc.insert(k, Value::String(v)); }
        result.gate = Some(validate_gate_spec(&Value::Object(doc))?);
    }

    // --min-core-speed (flag wins over FAB_MIN_CORE_SPEED)
    let floor = take_single_flag(argv, "--min-core-speed")?;
    if let Some(raw_speed) = floor.as_deref().or(env_min_core_speed) {
        result.min_core_speed_milli = Some(parse_speed_milli(raw_speed)?);
    }

    // --hub-port (multiple)
    let raw_ports = take_multi_flag(argv, "--hub-port")?;
    if !raw_ports.is_empty() {
        let mut ports = BTreeSet::new();
        for p in raw_ports {
            let num: u32 = (!p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()))
                .then(|| p.parse::<u32>().ok())
                .flatten()
                .filter(|n| (1..=65535).contains(n))
                .ok_or_else(|| err("--hub-port needs a TCP port from 1 to 65535"))?;
            ports.insert(num as u16);
        }
        result.hub_ports = Some(ports.into_iter().collect());
    }

    if let Some(sockets) = take_single_flag(argv, "--isolated-sockets")? {
        if sockets != SOCKET_PROFILE { return Err(err(format!("--isolated-sockets needs the historical {SOCKET_PROFILE} profile"))); }
        result.isolated_sockets = Some(sockets);
    }
    if let Some(toolchain) = take_single_flag(argv, "--isolated-toolchain")? {
        if !ALLOWED_TOOLCHAINS.contains(&toolchain.as_str()) { return Err(err("--isolated-toolchain needs private-job-v1 or warm-rust-v1")); }
        result.isolated_toolchain = Some(toolchain);
    }
    // --isolated-network: a job may NARROW its node's network, never widen it (`computeoptions.py:86-90`).
    if let Some(network) = take_single_flag(argv, "--isolated-network")? {
        if network != "none" { return Err(err("--isolated-network needs none: a job may narrow its node's network, never widen it")); }
        result.isolated_network = Some(network);
    }

    // --isolated-limits BYTES TASKS CPU_PERCENT
    if let Some(at) = argv.iter().position(|w| w == "--isolated-limits") {
        const LIM_ERR: &str = "--isolated-limits needs BYTES TASKS CPU_PERCENT";
        if at + 3 >= argv.len() { return Err(err(LIM_ERR)); }
        let parse_u64 = |w: &str| -> Result<u64, ComputeOptionsError> {
            if w.is_empty() || !w.bytes().all(|b| b.is_ascii_digit()) { return Err(err(LIM_ERR)); }
            w.parse().map_err(|_| err(LIM_ERR))
        };
        let (mem, tasks, cpu) = (parse_u64(&argv[at + 1])?, parse_u64(&argv[at + 2])?, parse_u64(&argv[at + 3])?);
        argv.drain(at..=at + 3);
        result.isolated_limits = Some(parse_limits(&json!({ "memory_bytes": mem, "tasks": tasks, "cpu_percent": cpu }))?);
    }

    // --fab-source and --fab-source-{repo,commit,tree}
    let src_repo = take_single_flag(argv, "--fab-source-repo")?;
    let src_commit = take_single_flag(argv, "--fab-source-commit")?;
    let src_tree = take_single_flag(argv, "--fab-source-tree")?;
    let has_flag = take_bool_flag(argv, "--fab-source");
    let any_named = src_repo.is_some() || src_commit.is_some() || src_tree.is_some();
    let all_named = src_repo.is_some() && src_commit.is_some() && src_tree.is_some();
    if has_flag || any_named {
        if any_named && !all_named {
            return Err(err("explicit --fab-source needs --fab-source-repo, --fab-source-commit and --fab-source-tree together"));
        }
        result.source = Some(SourceRequest { repo: src_repo, commit: src_commit, tree: src_tree });
    }

    Ok(result)
}

// ---------------------------------------------------------------------------
// Part 2: One-Instant Projection Scope (`fabd/projscope.py`)
// ---------------------------------------------------------------------------

/// Distinct error returned when the ambient cooperative budget is already spent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeExpired {
    pub what: String,
}

impl fmt::Display for ScopeExpired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "budget spent before {}", self.what)
    }
}

impl std::error::Error for ScopeExpired {}

#[derive(Default)]
struct ScopeState {
    depth: usize,
    cache: HashMap<(TypeId, String), Box<dyn Any>>,
    deadlines: Vec<Option<Instant>>,
    closers: Vec<Box<dyn FnOnce()>>,
}

thread_local! {
    static SCOPE_TLS: RefCell<ScopeState> = RefCell::new(ScopeState::default());
}

/// Re-entrant, per-thread one-instant projection scope.
/// Dropping the outermost scope clears the cache and runs registered `on_exit` closers LIFO.
pub struct ProjScope {
    _not_send: std::marker::PhantomData<*const ()>,
}

impl ProjScope {
    /// Enter a projection scope without adding a new deadline (inherits enclosing deadline if any).
    pub fn enter() -> Self { Self::enter_with_deadline(None) }

    /// Enter a projection scope with an optional monotonic deadline.
    /// A nested scope may only tighten the effective deadline (`min(outer, mine)`).
    pub fn enter_with_deadline(deadline: Option<Instant>) -> Self {
        SCOPE_TLS.with(|cell| {
            let mut state = cell.borrow_mut();
            state.depth += 1;
            let outer = state.deadlines.last().copied().flatten();
            let eff = match (outer, deadline) {
                (Some(o), Some(m)) => Some(o.min(m)),
                (o, m) => o.or(m),
            };
            state.deadlines.push(eff);
        });
        Self { _not_send: std::marker::PhantomData }
    }
}

impl Drop for ProjScope {
    fn drop(&mut self) {
        let closers = SCOPE_TLS.with(|cell| {
            let mut state = cell.borrow_mut();
            state.depth = state.depth.saturating_sub(1);
            let _ = state.deadlines.pop();
            if state.depth == 0 {
                state.cache.clear();
                state.deadlines.clear();
                std::mem::take(&mut state.closers)
            } else {
                Vec::new()
            }
        });
        // Run closers newest-first, ignoring panics so cleanup never replaces an in-flight error.
        for close in closers.into_iter().rev() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(close));
        }
    }
}

/// Is a projection scope active on THIS thread?
pub fn scope_active() -> bool { SCOPE_TLS.with(|cell| cell.borrow().depth > 0) }

/// The innermost ambient monotonic deadline on this thread, or `None` when unbudgeted.
pub fn scope_deadline() -> Option<Instant> { SCOPE_TLS.with(|cell| cell.borrow().deadlines.last().copied().flatten()) }

/// Seconds remaining on the ambient budget, or `None` when unbudgeted.
/// `None` ("spend freely") and `Some(<= 0.0)` ("spend nothing") are distinct answers.
pub fn scope_remaining_secs() -> Option<f64> {
    let dl = scope_deadline()?;
    let now = Instant::now();
    Some(if dl >= now { dl.duration_since(now).as_secs_f64() } else { -now.duration_since(dl).as_secs_f64() })
}

/// Cooperative spending boundary check: returns `Ok(None)` when unbudgeted,
/// `Ok(Some(secs))` when budget remains, or `Err(ScopeExpired)` when expired.
pub fn spend_or_raise(what: &str) -> Result<Option<f64>, ScopeExpired> {
    let left = scope_remaining_secs();
    if left.is_some_and(|secs| secs <= 0.0) {
        return Err(ScopeExpired { what: what.to_owned() });
    }
    Ok(left)
}

/// Memoize a fallible computation once per `(TypeId, key)` inside the active thread scope.
/// Outside a scope, always computes. An `Err` result is NEVER memoized.
pub fn memo_try<V, E, F>(key: &str, compute: F) -> Result<V, E>
where
    V: Clone + 'static,
    F: FnOnce() -> Result<V, E>,
{
    if !scope_active() { return compute(); }
    let cache_key = (TypeId::of::<V>(), key.to_owned());
    if let Some(val) = SCOPE_TLS.with(|c| c.borrow().cache.get(&cache_key).and_then(|v| v.downcast_ref::<V>()).cloned()) {
        return Ok(val);
    }
    let val = compute()?;
    SCOPE_TLS.with(|cell| {
        let mut state = cell.borrow_mut();
        if state.depth > 0 { state.cache.insert(cache_key, Box::new(val.clone())); }
    });
    Ok(val)
}

/// Memoize an infallible computation (including `Option<T>` where `None` is cached).
pub fn memo_value<V, F>(key: &str, compute: F) -> V
where
    V: Clone + 'static,
    F: FnOnce() -> V,
{
    let Ok(val) = memo_try::<V, std::convert::Infallible, _>(key, || Ok(compute()));
    val
}

/// Evict a cached key of type `V` from the current thread's scope (no-op if missing or outside scope).
pub fn forget<V: 'static>(key: &str) {
    SCOPE_TLS.with(|cell| {
        let mut state = cell.borrow_mut();
        if state.depth > 0 { state.cache.remove(&(TypeId::of::<V>(), key.to_owned())); }
    });
}

/// Register a cleanup callback to run when the OUTERMOST scope on this thread ends.
/// Returns `false` (and does not register) when called outside a scope.
pub fn on_exit<F: FnOnce() + 'static>(close: F) -> bool {
    SCOPE_TLS.with(|cell| {
        let mut state = cell.borrow_mut();
        if state.depth == 0 { return false; }
        state.closers.push(Box::new(close));
        true
    })
}

// ---------------------------------------------------------------------------
// Part 3: Boxes Inventory Provider Chain (`fabd/boxes.py`)
// ---------------------------------------------------------------------------

/// Validate a box/SSH host name (`\A[A-Za-z0-9._][A-Za-z0-9._-]{0,127}\Z`).
/// Rejects SSH wildcard patterns (`*`, `?`, `!`) and leading hyphens.
pub fn is_valid_host(host: &str) -> bool {
    let b = host.as_bytes();
    (1..=128).contains(&b.len())
        && (b[0].is_ascii_alphanumeric() || matches!(b[0], b'.' | b'_'))
        && b[1..].iter().all(is_host_rest)
}

/// Parse `FAB_STORAGE_MATRIX_HOSTS` into an ordered, deduplicated host list; `None` when unset.
pub fn parse_declared_hosts(raw: Option<&str>) -> Result<Option<Vec<String>>, ComputeOptionsError> {
    let Some(raw) = raw else { return Ok(None); };
    let (mut out, mut seen) = (Vec::new(), BTreeSet::new());
    for host in raw.split(',').map(str::trim).filter(|h| !h.is_empty()) {
        if !is_valid_host(host) { return Err(err(format!("invalid host in FAB_STORAGE_MATRIX_HOSTS: {host}"))); }
        if seen.insert(host.to_owned()) { out.push(host.to_owned()); }
    }
    Ok(Some(out))
}

/// Read `FAB_STORAGE_MATRIX_HOSTS` from the process environment.
pub fn declared_hosts() -> Result<Option<Vec<String>>, ComputeOptionsError> {
    parse_declared_hosts(std::env::var(ENV_STORAGE_MATRIX_HOSTS).ok().as_deref())
}

/// Parse `FAB_BOXES_SSH_CONSENT` -> `(every, named_hosts)`.
pub fn parse_ssh_consent(raw: Option<&str>) -> (bool, BTreeSet<String>) {
    let trimmed = raw.unwrap_or("").trim();
    if trimmed.eq_ignore_ascii_case("all") || trimmed == "1" { return (true, BTreeSet::new()); }
    (false, trimmed.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect())
}

/// Read `FAB_BOXES_SSH_CONSENT` from the process environment.
pub fn ssh_consent() -> (bool, BTreeSet<String>) {
    parse_ssh_consent(std::env::var(ENV_BOXES_SSH_CONSENT).ok().as_deref())
}

/// One rung in the box-inventory provider chain.
pub trait BoxProvider {
    fn name(&self) -> &str;
    fn boxes(&self) -> (Vec<Value>, Option<String>);
}

/// Rung 1 (floor): this machine, always visible, zero config.
#[derive(Debug, Clone, Default)]
pub struct LocalProvider {
    pub hostname_override: Option<String>,
}

impl LocalProvider {
    fn resolve_hostname(&self) -> String {
        if let Some(ref h) = self.hostname_override { return h.clone(); }
        match read_regular(Path::new("/proc/sys/kernel/hostname")) {
            Ok(bytes) => {
                let s = String::from_utf8_lossy(&bytes).trim().to_owned();
                if s.is_empty() { "localhost".to_owned() } else { s }
            }
            Err(_) => "localhost".to_owned(),
        }
    }
}

impl BoxProvider for LocalProvider {
    fn name(&self) -> &str { "local" }

    fn boxes(&self) -> (Vec<Value>, Option<String>) {
        (vec![json!({ "host": self.resolve_hostname(), "label": "This box", "probe_mode": "local", "reachable": true, "provider": "local" })], None)
    }
}

/// Rung 2: optional cross-box inventory CLI (`FAB_BOXES_EXTERNAL_CLI` or native `fabc`).
#[derive(Debug, Clone)]
pub struct ExternalInventoryProvider {
    pub binary: String,
    pub native: bool,
}

impl ExternalInventoryProvider {
    pub fn new(binary: Option<String>) -> Self {
        match binary.filter(|s| !s.is_empty()) {
            Some(binary) => Self { binary, native: false },
            None => Self { binary: "fabc".to_owned(), native: true },
        }
    }

    /// Parse raw JSON stdout from the external/native inventory CLI (`boxes.py:111-134`).
    pub fn parse_output(stdout: &str, native: bool) -> (Vec<Value>, Option<String>) {
        let parsed: Value = match serde_json::from_str(stdout) {
            Ok(v) => v,
            Err(e) => return (Vec::new(), Some(format!("storage inventory is unreadable: {e}"))),
        };
        let Some(nodes) = parsed.get("nodes").and_then(Value::as_array) else {
            return (Vec::new(), Some("storage inventory has no nodes list".to_owned()));
        };
        let rows = nodes.iter().map(|raw| {
            let Some(obj) = raw.as_object() else { return raw.clone(); };
            let mut row = obj.clone();
            row.entry("provider".to_owned()).or_insert_with(|| json!("external"));
            if !row.contains_key("host") {
                if let Some(node_name) = obj_str(&row, "node").map(str::to_owned) {
                    let is_up = obj_str(&row, "state") == Some("up");
                    row.insert("host".to_owned(), Value::String(node_name));
                    row.insert("reachable".to_owned(), Value::Bool(is_up));
                    row.entry("device_kind".to_owned()).or_insert_with(|| json!("fab-node"));
                }
            }
            if native && (matches!(row.get("label"), None | Some(Value::Null)) || obj_str(&row, "label") == Some("")) {
                if let Some(host) = obj_str(&row, "host").map(str::to_owned) {
                    row.insert("label".to_owned(), Value::String(host));
                }
            }
            Value::Object(row)
        }).collect();
        (rows, None)
    }
}

impl BoxProvider for ExternalInventoryProvider {
    fn name(&self) -> &str { "external" }

    fn boxes(&self) -> (Vec<Value>, Option<String>) {
        let subcmd = if self.native { "capacity" } else { "nodes" };
        let output = match Command::new(&self.binary).args([subcmd, "--json"]).output() {
            Ok(out) => out,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), None),
            Err(e) => return (Vec::new(), Some(format!("storage inventory failed: {e}"))),
        };
        if !output.status.success() {
            let (stderr, stdout) = (String::from_utf8_lossy(&output.stderr), String::from_utf8_lossy(&output.stdout));
            let detail = if !stderr.trim().is_empty() { stderr.trim().to_owned() }
                else if !stdout.trim().is_empty() { stdout.trim().to_owned() }
                else { format!("exit {}", output.status.code().unwrap_or(-1)) };
            let truncated: String = detail.chars().take(240).collect();
            return (Vec::new(), Some(format!("storage inventory failed: {truncated}")));
        }
        Self::parse_output(&String::from_utf8_lossy(&output.stdout), self.native)
    }
}

/// Rung 3: owner-declared hosts (`FAB_STORAGE_MATRIX_HOSTS`).
#[derive(Debug, Clone, Default)]
pub struct DeclaredProvider {
    pub raw_override: Option<Option<String>>,
}

impl BoxProvider for DeclaredProvider {
    fn name(&self) -> &str { "declared" }

    fn boxes(&self) -> (Vec<Value>, Option<String>) {
        let parsed = match &self.raw_override {
            Some(opt) => parse_declared_hosts(opt.as_deref()),
            None => declared_hosts(),
        };
        let hosts = match parsed {
            Ok(Some(list)) => list,
            Ok(None) => return (Vec::new(), None),
            Err(e) => return (Vec::new(), Some(e.0)),
        };
        let rows = hosts.into_iter().map(|host| json!({
            "host": host, "label": host, "ssh_host": host, "probe_mode": "ssh", "reachable": true, "provider": "declared",
        })).collect();
        (rows, None)
    }
}

/// Rung 4: SSH config candidates (`FAB_BOXES_SSH_CONFIG`, consent via `FAB_BOXES_SSH_CONSENT`).
/// Reads ONLY `Host` names; never parses `HostName`, `User`, `IdentityFile`, or other directives.
#[derive(Debug, Clone, Default)]
pub struct SshConfigProvider {
    pub config_path_override: Option<PathBuf>,
    pub consent_override: Option<Option<String>>,
}

impl SshConfigProvider {
    pub fn resolved_path(&self) -> Option<PathBuf> {
        if let Some(ref p) = self.config_path_override { return Some(p.clone()); }
        if let Some(env_path) = std::env::var(ENV_BOXES_SSH_CONFIG).ok().filter(|s| !s.is_empty()) {
            return Some(PathBuf::from(env_path));
        }
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".ssh/config"))
    }

    /// Parse `Host` lines from SSH config text without reading any other directive.
    pub fn parse_config(text: &str, every: bool, named: &BTreeSet<String>) -> Vec<Value> {
        let (mut rows, mut seen) = (Vec::new(), BTreeSet::new());
        for line in text.lines() {
            let mut words = line.split('#').next().unwrap_or("").split_whitespace();
            if !words.next().is_some_and(|k| k.eq_ignore_ascii_case("host")) { continue; }
            for host in words {
                if !is_valid_host(host) || !seen.insert(host.to_owned()) { continue; }
                let row = if every || named.contains(host) {
                    json!({ "host": host, "label": host, "ssh_host": host, "provider": "ssh-config", "probe_mode": "ssh", "reachable": true })
                } else {
                    json!({
                        "host": host, "label": host, "ssh_host": host, "provider": "ssh-config",
                        "probe_mode": "candidate", "reachable": false, "display_only": true, "notes": CANDIDATE_NOTE,
                    })
                };
                rows.push(row);
            }
        }
        rows
    }
}

impl BoxProvider for SshConfigProvider {
    fn name(&self) -> &str { "ssh-config" }

    fn boxes(&self) -> (Vec<Value>, Option<String>) {
        let Some(path) = self.resolved_path() else { return (Vec::new(), None); };
        let bytes = match read_regular(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), None),
            Err(e) => return (Vec::new(), Some(format!("ssh config unreadable: {e}"))),
        };
        let (every, named) = match &self.consent_override {
            Some(opt) => parse_ssh_consent(opt.as_deref()),
            None => ssh_consent(),
        };
        (Self::parse_config(&String::from_utf8_lossy(&bytes), every, &named), None)
    }
}

/// Merge box-inventory provider rungs into `({"nodes": [...]}, warning_or_none)`.
///
/// Merge law (`boxes.py:23-27`):
/// - Local floor comes first; a later rung's `probe_mode: "local"` row enriches it.
/// - Any other host is owned by the first rung that names it; later rungs fill missing keys only.
/// - An unprobed `candidate` contributes nothing to a host a richer rung already named.
pub fn merge_inventory(providers: &[&dyn BoxProvider]) -> (Value, Option<String>) {
    let (mut nodes, mut warnings, mut by_host, mut local_idx) = (Vec::<Value>::new(), Vec::<String>::new(), HashMap::<String, usize>::new(), None::<usize>);

    let register = |idx: usize, row: &Map<String, Value>, by_host: &mut HashMap<String, usize>| {
        for field in ["host", "ssh_host"] {
            if let Some(key) = obj_str(row, field).filter(|s| !s.is_empty()) {
                by_host.entry(key.to_owned()).or_insert(idx);
            }
        }
    };

    for provider in providers {
        let (rows, warning) = provider.boxes();
        if let Some(w) = warning.filter(|s| !s.is_empty()) { warnings.push(w); }
        for row in rows {
            let Some(obj) = row.as_object() else { nodes.push(row); continue; };
            if obj_str(obj, "probe_mode") == Some("local") {
                if let Some(idx) = local_idx {
                    if let Some(existing) = nodes[idx].as_object_mut() {
                        for (k, v) in obj {
                            if !v.is_null() { existing.insert(k.clone(), v.clone()); }
                        }
                        register(idx, existing, &mut by_host);
                    }
                } else {
                    let idx = nodes.len();
                    local_idx = Some(idx);
                    register(idx, obj, &mut by_host);
                    nodes.push(Value::Object(obj.clone()));
                }
                continue;
            }
            let known_idx = ["host", "ssh_host"]
                .iter()
                .filter_map(|f| obj_str(obj, f).filter(|s| !s.is_empty()))
                .find_map(|k| by_host.get(k).copied());
            if let Some(idx) = known_idx {
                if obj_str(obj, "probe_mode") != Some("candidate") {
                    if let Some(existing) = nodes[idx].as_object_mut() {
                        for (k, v) in obj { existing.entry(k.clone()).or_insert_with(|| v.clone()); }
                    }
                }
                continue;
            }
            let idx = nodes.len();
            register(idx, obj, &mut by_host);
            nodes.push(Value::Object(obj.clone()));
        }
    }

    (json!({ "nodes": nodes }), (!warnings.is_empty()).then(|| warnings.join("; ")))
}
