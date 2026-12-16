//! Duty 3 Slice 1: Step Identity, Audit Compilation, Results & Reuse Engine.
//!
//! Ports gen3 `fabd/stepidentity.py`, `fabd/stepaudit.py`, `fabd/stepresults.py`,
//! and `fabd/stepreuse.py` with a fail-closed, `fleetd_infra::fs`-backed durable
//! store and scope-qualified graduation state machine.

use crate::{ErrorCode, FabError, DEFAULT_LOCK_POLL_MS, DEFAULT_LOCK_WAIT_MS, DEFAULT_STATE_FILE_MODE};
use fleetd_infra::crypto::{sha256, sha256_hex};
use fleetd_infra::fs::{read_no_follow, read_regular, replace_atomic, LockGuard, ReplaceError, ReplaceOptions};
/// The one repository path glob (moved to fleetd-infra so the declared gate's shard cones read paths as steps do).
pub use fleetd_infra::glob::glob_matches;
use fleetd_infra::pyjson::{self, PyJson};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Constants & error types
// ---------------------------------------------------------------------------

const STEP_IDENTITY_VERSION: u64 = 1;
pub const DEFAULT_STEP_RESULT_LOG_BYTES: usize = 1024 * 1024;
pub const DEFAULT_STEP_RESULT_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_STEP_RESULT_COUNT: usize = 128;
pub const DEFAULT_REUSE_QUALIFY_LANDS: u64 = 20;
pub const DEFAULT_REUSE_RECHECK_FRACTION: f64 = 0.2;
pub const DEFAULT_REUSE_MAX_ROWS: usize = 5_000;
const STEP_REUSE_DIR: &str = "step_reuse";
const STEP_REUSE_LOCK: &str = "step_reuse.lock";
const STEP_REUSE_STATE: &str = "state.json";
const STEP_REUSE_BLOBS: &str = "blobs";

#[derive(Debug)]
pub enum StepError { InvalidStep(String), Refused(String), Io(std::io::Error) }

impl StepError {
    pub fn invalid(msg: impl Into<String>) -> Self { Self::InvalidStep(msg.into()) }
    pub fn refused(msg: impl Into<String>) -> Self { Self::Refused(msg.into()) }
}

impl fmt::Display for StepError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidStep(m) => write!(f, "invalid step: {m}"),
            Self::Refused(m) => write!(f, "refused: {m}"),
            Self::Io(e) => write!(f, "step store I/O error: {e}"),
        }
    }
}

impl std::error::Error for StepError {}
impl From<std::io::Error> for StepError { fn from(err: std::io::Error) -> Self { Self::Io(err) } }
impl From<ReplaceError> for StepError { fn from(err: ReplaceError) -> Self { Self::Refused(format!("atomic replace failed: {err}")) } }

impl From<StepError> for FabError {
    fn from(err: StepError) -> Self {
        match err {
            StepError::InvalidStep(m) => FabError::bad_request(m),
            StepError::Refused(m) => FabError::new(ErrorCode::BadRequest, m),
            StepError::Io(e) => FabError::new(ErrorCode::Internal, format!("step reuse store I/O error: {e}")),
        }
    }
}

// ---------------------------------------------------------------------------
// Section A: Step Identity (stepidentity.py)
// ---------------------------------------------------------------------------

fn is_lower_hex(s: &str) -> bool { s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) }
pub fn is_sha256_hex(s: &str) -> bool { s.len() == 64 && is_lower_hex(s) }
pub fn is_git_oid(s: &str) -> bool { matches!(s.len(), 40 | 64) && is_lower_hex(s) }
fn sha256_u64_be(parts: &[&[u8]]) -> u64 { let h = sha256(parts); u64::from_be_bytes([h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]]) }
fn is_version_v1(v: &Value) -> bool { !v.is_boolean() && v.as_u64() == Some(STEP_IDENTITY_VERSION) }
fn attach_tracked(body: &mut Value, tree: &TreeInputs, tracked_files: bool) { if tracked_files { body["tracked"] = json!(sha256_hex(&tree.ls_files())); } }
fn verdict_step_json(name: Value, reads: Value, argv: Value, cwd: Value, env: Value) -> Value {
    json!({ "version": 1, "name": name, "kind": "verdict-only", "reads": reads, "outputs": [], "argv": argv, "cwd": cwd, "env": env })
}
fn is_valid_name(s: &str) -> bool {
    s.as_bytes().split_first().is_some_and(|(&f, rest)| f.is_ascii_alphanumeric() && rest.iter().all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')))
}
fn is_valid_env_name(s: &str) -> bool {
    s.as_bytes().split_first().is_some_and(|(&f, rest)| (f.is_ascii_alphabetic() || f == b'_') && rest.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'_'))
}
fn validate_text<'a>(value: &'a str, label: &str, allow_empty: bool) -> Result<&'a str, StepError> {
    if (value.is_empty() && !allow_empty) || value.chars().any(|c| (c as u32) < 32 || (c as u32) == 127) {
        return Err(StepError::invalid(format!("{label} must be {}printable string", if allow_empty { "a " } else { "a nonempty " })));
    }
    Ok(value)
}
fn is_unsafe_parts(path: &str) -> bool { path.split('/').any(|p| matches!(p, "" | "." | ".." | ".git")) }
fn is_unsafe_raw_parts(path: &[u8]) -> bool { path.split(|&b| b == b'/').any(|p| p.is_empty() || p == b"." || p == b".." || p == b".git") }

fn validate_path<'a>(value: &'a str, label: &str, is_glob: bool, allow_root: bool) -> Result<&'a str, StepError> {
    let value = validate_text(value, label, false)?;
    if allow_root && value == "." { return Ok(value); }
    if value.contains('\\') || is_unsafe_parts(value) { return Err(StepError::invalid(format!("{label} must be a normalized repository-relative path"))); }
    if is_glob && value.split('/').any(|p| p.contains("**") && p != "**") { return Err(StepError::invalid(format!("{label}: ** must occupy a whole path component"))); }
    Ok(value)
}

fn parse_string_list(value: &Value, label: &str, nonempty: bool) -> Result<Vec<String>, StepError> {
    let arr = value.as_array().ok_or_else(|| StepError::invalid(format!("{label} must be {}a list", if nonempty { "a nonempty " } else { "" })))?;
    if nonempty && arr.is_empty() { return Err(StepError::invalid(format!("{label} must be a nonempty a list"))); }
    arr.iter().map(|item| {
        let s = item.as_str().ok_or_else(|| StepError::invalid(format!("{label} must be a nonempty printable string")))?;
        validate_text(s, label, false)?;
        Ok(s.to_owned())
    }).collect()
}

fn paths_overlap(a: &str, b: &str) -> bool {
    a == b || (a.len() > b.len() && a.starts_with(b) && a.as_bytes()[b.len()] == b'/') || (b.len() > a.len() && b.starts_with(a) && b.as_bytes()[a.len()] == b'/')
}

/// SHA-256 of Python-canonical JSON (`sort_keys=True, separators=(",", ":"), ensure_ascii=True`).
pub fn canonical_digest(value: &Value) -> Result<String, StepError> { Ok(sha256_hex(pyjson::dumps(&PyJson::from(value)).as_bytes())) }
fn is_false(b: &bool) -> bool { !*b }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepDeclaration {
    pub version: u64, pub name: String, pub kind: String, pub reads: Vec<String>,
    pub outputs: Vec<String>, pub argv: Vec<String>, pub cwd: String, pub env: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caches: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scratch: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub tracked_files: bool,
}

impl StepDeclaration {
    pub fn to_canonical_value(&self) -> Value { serde_json::to_value(self).expect("StepDeclaration serialization is infallible") }
}

fn parse_sorted_unique(value: &Value, label: &str, nonempty: bool, check: impl Fn(&str) -> Result<(), StepError>) -> Result<Vec<String>, StepError> {
    let mut set = BTreeSet::new();
    for item in parse_string_list(value, label, nonempty)? { check(&item)?; set.insert(item); }
    Ok(set.into_iter().collect())
}

fn has_nested_prefix(sorted: &[String]) -> bool {
    sorted.iter().enumerate().any(|(i, path)| { let prefix = format!("{path}/"); sorted[i + 1..].iter().any(|o| o.starts_with(&prefix)) })
}

const DECL_REQUIRED: &[&str] = &["version", "name", "kind", "reads", "outputs", "argv", "cwd", "env"];
const DECL_OPTIONAL: &[&str] = &["caches", "scratch", "tracked_files"];

fn opt_sorted_unique(obj: &serde_json::Map<String, Value>, key: &str, check: impl Fn(&str) -> Result<(), StepError>) -> Result<Vec<String>, StepError> {
    match obj.get(key) { Some(v) => parse_sorted_unique(v, key, false, check), None => Ok(Vec::new()) }
}

pub fn validate_declaration(value: &Value) -> Result<StepDeclaration, StepError> {
    let obj = value.as_object().ok_or_else(|| StepError::invalid("step requires exactly: argv, cwd, env, kind, name, outputs, reads, version (optionally caches, scratch, tracked_files)"))?;
    for req in DECL_REQUIRED { if !obj.contains_key(*req) { return Err(StepError::invalid(format!("step missing required field '{req}'"))); } }
    for key in obj.keys() {
        if !DECL_REQUIRED.contains(&key.as_str()) && !DECL_OPTIONAL.contains(&key.as_str()) { return Err(StepError::invalid(format!("step contains unknown field '{key}'"))); }
    }
    if !is_version_v1(&obj["version"]) { return Err(StepError::invalid("unsupported step declaration version")); }
    let name = obj["name"].as_str().ok_or_else(|| StepError::invalid("name must be a nonempty printable string"))?;
    validate_text(name, "name", false)?;
    if !is_valid_name(name) { return Err(StepError::invalid("name must be a leg-manifest word")); }
    let kind = obj["kind"].as_str().filter(|&k| k == "verdict-only" || k == "outputs").ok_or_else(|| StepError::invalid("kind must be verdict-only or outputs"))?;
    let reads = parse_sorted_unique(&obj["reads"], "reads", true, |p| validate_path(p, "reads", true, false).map(|_| ()))?;
    let outputs = parse_sorted_unique(&obj["outputs"], "outputs", false, |p| validate_path(p, "outputs", false, false).map(|_| ()))?;
    if (kind == "outputs") != !outputs.is_empty() { return Err(StepError::invalid("only outputs steps must declare nonempty outputs")); }
    if has_nested_prefix(&outputs) { return Err(StepError::invalid("output roots must not overlap")); }
    let argv = parse_string_list(&obj["argv"], "argv", true)?;
    let cwd = obj["cwd"].as_str().ok_or_else(|| StepError::invalid("cwd must be a nonempty printable string"))?;
    validate_path(cwd, "cwd", false, true)?;
    let env = parse_sorted_unique(&obj["env"], "env", false, |e| if is_valid_env_name(e) { Ok(()) } else { Err(StepError::invalid("env must contain environment variable names")) })?;
    let caches = opt_sorted_unique(obj, "caches", |c| if is_valid_name(c) { Ok(()) } else { Err(StepError::invalid("caches must contain cache names")) })?;
    let scratch = opt_sorted_unique(obj, "scratch", |p| validate_path(p, "scratch", false, false).map(|_| ()))?;
    if has_nested_prefix(&scratch) { return Err(StepError::invalid("scratch paths must not overlap")); }
    for path in &scratch {
        if outputs.iter().any(|out| paths_overlap(path, out)) {
            return Err(StepError::invalid(format!("scratch path {path} overlaps a declared output: scratch bytes never enter a result")));
        }
        if cwd != "." && (cwd == path || cwd.starts_with(&format!("{path}/"))) { return Err(StepError::invalid("cwd must not lie inside a scratch path")); }
    }
    let tracked_files = match obj.get("tracked_files") { None => false, Some(Value::Bool(b)) => *b, Some(_) => return Err(StepError::invalid("tracked_files must be true or false")) };
    Ok(StepDeclaration { version: STEP_IDENTITY_VERSION, name: name.to_owned(), kind: kind.to_owned(), reads, outputs, argv, cwd: cwd.to_owned(), env, caches, scratch, tracked_files })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub path: String, pub raw_path: Vec<u8>, pub mode: String, pub kind: String, pub oid: String, pub unsupported: bool,
}

#[derive(Debug, Clone)]
pub struct TreeInputs { entries: Vec<TreeEntry>, by_path: BTreeMap<String, usize> }

impl TreeInputs {
    pub fn parse_ls_tree(ls_tree: &[u8]) -> Result<Self, StepError> {
        if !ls_tree.is_empty() && !ls_tree.ends_with(&[0]) { return Err(StepError::invalid("ls-tree must be NUL-terminated bytes")); }
        let (mut seen_raw, mut entries) = (BTreeSet::<Vec<u8>>::new(), Vec::new());
        for row in ls_tree.split(|&b| b == 0).filter(|r| !r.is_empty()) {
            let tab = row.iter().position(|&b| b == b'\t').ok_or_else(|| StepError::invalid("invalid ls-tree inventory: missing tab"))?;
            let (meta_bytes, path_bytes) = (&row[..tab], &row[tab + 1..]);
            let meta = std::str::from_utf8(meta_bytes).map_err(|_| StepError::invalid("invalid ls-tree inventory: non-ascii meta"))?;
            let mut mp = meta.split(' ');
            let mode = mp.next().ok_or_else(|| StepError::invalid("invalid ls-tree inventory: missing mode"))?;
            let kind = mp.next().ok_or_else(|| StepError::invalid("invalid ls-tree inventory: missing kind"))?;
            let oid = mp.next().ok_or_else(|| StepError::invalid("invalid ls-tree inventory: missing oid"))?;
            if mp.next().is_some() { return Err(StepError::invalid("invalid ls-tree inventory: extra meta fields")); }
            if is_unsafe_raw_parts(path_bytes) { return Err(StepError::invalid("tree entry is not a normalized repository path")); }
            let valid_mk = matches!((mode, kind), ("100644" | "100755" | "120000", "blob") | ("160000", "commit"));
            if !valid_mk || !is_git_oid(oid) || !seen_raw.insert(path_bytes.to_vec()) { return Err(StepError::invalid("invalid or duplicate tree entry")); }
            let (path, unsupported) = match std::str::from_utf8(path_bytes) {
                Ok(s) => (s.to_owned(), validate_path(s, "tree entry", false, false).is_err()),
                Err(_) => (String::from_utf8_lossy(path_bytes).into_owned(), true),
            };
            entries.push(TreeEntry { path, raw_path: path_bytes.to_vec(), mode: mode.to_owned(), kind: kind.to_owned(), oid: oid.to_owned(), unsupported });
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.raw_path.cmp(&b.raw_path)));
        let by_path = entries.iter().enumerate().map(|(i, e)| (e.path.clone(), i)).collect();
        Ok(Self { entries, by_path })
    }

    pub fn entries(&self) -> &[TreeEntry] { &self.entries }

    pub fn ls_files(&self) -> Vec<u8> {
        let mut raw_paths: Vec<&[u8]> = self.entries.iter().map(|e| e.raw_path.as_slice()).collect();
        raw_paths.sort_unstable();
        let mut out = Vec::new();
        for p in raw_paths { out.extend_from_slice(p); out.push(0); }
        out
    }

    fn literal_indices(&self, pattern: &str) -> Vec<usize> {
        let mut indices: Vec<usize> = self.by_path.get(pattern).copied().into_iter().collect();
        let prefix = format!("{pattern}/");
        let start = self.entries.partition_point(|e| e.path.as_str() < prefix.as_str());
        for (i, e) in self.entries[start..].iter().enumerate() {
            if !e.path.starts_with(&prefix) { break; }
            indices.push(start + i);
        }
        indices
    }

    pub fn select(&self, patterns: &[String]) -> Result<Vec<[String; 3]>, StepError> {
        let mut selected: BTreeMap<String, (String, String)> = BTreeMap::new();
        for pattern in patterns {
            let mut candidates = self.literal_indices(pattern);
            if candidates.is_empty() && pattern.chars().any(|c| matches!(c, '*' | '?' | '[')) {
                candidates.extend(self.entries.iter().enumerate().filter(|(_, e)| glob_matches(&e.path, pattern)).map(|(i, _)| i));
            }
            if candidates.is_empty() { return Err(StepError::invalid(format!("reads pattern matched no tracked files: {pattern}"))); }
            for idx in candidates {
                let entry = &self.entries[idx];
                if (entry.mode != "100644" && entry.mode != "100755") || entry.kind != "blob" {
                    return Err(StepError::invalid(format!("selected input is a symlink or submodule: {}", entry.path)));
                }
                if entry.unsupported { return Err(StepError::invalid(format!("selected input has a name a declaration cannot carry: {:?}", entry.path))); }
                selected.insert(entry.path.clone(), (entry.mode.clone(), entry.oid.clone()));
            }
        }
        Ok(selected.into_iter().map(|(path, (mode, oid))| [path, mode, oid]).collect())
    }
}

pub struct IdentityContext<'a> {
    pub project: &'a str, pub repository: &'a str, pub runner_digest: &'a str,
    pub toolchain_digest: &'a str, pub sandbox_digest: &'a str, pub environ: &'a BTreeMap<String, String>,
}

pub fn compute_identity(tree: &TreeInputs, step_value: &Value, ctx: &IdentityContext<'_>) -> Result<(String, Value), StepError> {
    let step = validate_declaration(step_value)?;
    validate_text(ctx.project, "project", false)?;
    validate_text(ctx.repository, "repository", false)?;
    for (label, digest_val) in [("runner", ctx.runner_digest), ("toolchain", ctx.toolchain_digest), ("sandbox", ctx.sandbox_digest)] {
        if !is_sha256_hex(digest_val) { return Err(StepError::invalid(format!("{label} must be a SHA-256 content digest"))); }
    }
    let selected = tree.select(&step.reads)?;
    if step.cwd != "." {
        let cwd_prefix = format!("{}/", step.cwd);
        if !selected.iter().any(|row| row[0].starts_with(&cwd_prefix)) { return Err(StepError::invalid("cwd must be represented in the declared inputs")); }
    }
    for output in &step.outputs {
        if tree.entries().iter().any(|e| paths_overlap(&e.path, output))
            || step.reads.iter().any(|pat| glob_matches(output, pat) || output.starts_with(&format!("{pat}/")))
        { return Err(StepError::invalid(format!("output root overlaps a tracked or declared input: {output}"))); }
    }
    for scratch_path in &step.scratch {
        if selected.iter().any(|row| paths_overlap(&row[0], scratch_path)) {
            return Err(StepError::invalid(format!("scratch path {scratch_path} overlaps a selected input")));
        }
    }
    let mut environment = Vec::with_capacity(step.env.len());
    for name in &step.env {
        let env_pair = match ctx.environ.get(name) {
            Some(val) => { validate_text(val, "environment value", true)?; json!([true, val]) }
            None => json!([false, null]),
        };
        environment.push(json!([name, canonical_digest(&env_pair)?]));
    }
    let mut body_val = json!({
        "version": STEP_IDENTITY_VERSION, "project": ctx.project, "repository": ctx.repository,
        "step": step.to_canonical_value(), "inputs": selected, "environment": environment,
        "runner": ctx.runner_digest, "toolchain": ctx.toolchain_digest, "sandbox": ctx.sandbox_digest,
    });
    attach_tracked(&mut body_val, tree, step.tracked_files);
    Ok((canonical_digest(&body_val)?, body_val))
}

/// Derive `{step_name: reuse_scope}` for an explicit ordered step plan from the pinned tree alone.
pub fn plan_scopes(tree: &TreeInputs, plan: &Value, project: &str, repository: &str) -> Result<BTreeMap<String, String>, StepError> {
    validate_text(project, "project", true)?;
    validate_text(repository, "repository", true)?;
    let steps = plan.get("steps").and_then(Value::as_array).ok_or_else(|| StepError::invalid("plan missing steps array"))?;
    let (mut closures, mut scopes) = (BTreeMap::<String, String>::new(), BTreeMap::new());
    for row in steps {
        let step = validate_declaration(row.get("step").ok_or_else(|| StepError::invalid("plan row missing step"))?)?;
        let needs_arr = row.get("needs").and_then(Value::as_array).ok_or_else(|| StepError::invalid("plan row missing needs"))?;
        let (mut needs, mut missing_need) = (Vec::with_capacity(needs_arr.len()), false);
        for n in needs_arr {
            let need_name = n.as_str().ok_or_else(|| StepError::invalid("plan need must be string"))?;
            if let Some(c) = closures.get(need_name) { needs.push(json!([need_name, c])); } else { missing_need = true; break; }
        }
        if missing_need { continue; }
        let Ok(inputs) = tree.select(&step.reads) else { continue };
        let mut body = json!({
            "version": STEP_IDENTITY_VERSION, "plan": "explicit", "project": project, "repository": repository,
            "step": step.to_canonical_value(), "inputs": inputs, "needs": needs,
        });
        attach_tracked(&mut body, tree, step.tracked_files);
        let closure = canonical_digest(&body)?;
        if step.caches.is_empty() { scopes.insert(step.name.clone(), closure.clone()); }
        closures.insert(step.name, closure);
    }
    Ok(scopes)
}

// ---------------------------------------------------------------------------
// Section B: Audit Compilation (stepaudit.py)
// ---------------------------------------------------------------------------

pub fn compile_audit_plan(tree: &TreeInputs, document: &Value, buckets: usize, maximum: usize) -> Result<Value, StepError> {
    Ok(compile_audit_scopes(tree, document, buckets, maximum, "", "")?.0)
}

pub fn compile_audit_scopes(tree: &TreeInputs, document: &Value, buckets: usize, maximum: usize, project: &str, repository: &str) -> Result<(Value, BTreeMap<String, String>), StepError> {
    let doc_obj = document.as_object().ok_or_else(|| StepError::refused("invalid source-owned aggregate audit plan"))?;
    if doc_obj.len() != 2 || !doc_obj.contains_key("version") || !doc_obj.contains_key("audit_batches") || !is_version_v1(&doc_obj["version"]) {
        return Err(StepError::refused("invalid source-owned aggregate audit plan"));
    }
    let audits = doc_obj["audit_batches"].as_array().filter(|a| !a.is_empty()).ok_or_else(|| StepError::refused("aggregate audits exceed the configured native step bound"))?;
    if buckets == 0 || buckets > maximum || audits.len().saturating_mul(buckets) > maximum {
        return Err(StepError::refused("aggregate audits exceed the configured native step bound"));
    }
    const AUDIT_FIELDS: &[&str] = &["name", "subjects", "checker_reads", "argv", "cwd", "env"];
    let (mut rows, mut names, mut scopes) = (Vec::new(), BTreeSet::new(), BTreeMap::new());
    for audit in audits {
        let a_obj = audit.as_object().ok_or_else(|| StepError::refused("invalid aggregate audit declaration"))?;
        if a_obj.len() != AUDIT_FIELDS.len() || AUDIT_FIELDS.iter().any(|k| !a_obj.contains_key(*k)) {
            return Err(StepError::refused("invalid aggregate audit declaration"));
        }
        let subjects_pats = parse_string_list(&a_obj["subjects"], "audit subjects", true)?;
        let checker_pats = parse_string_list(&a_obj["checker_reads"], "audit checker reads", true)?;
        let mut combined_reads = subjects_pats.clone();
        combined_reads.extend(checker_pats.iter().cloned());
        let base_val = verdict_step_json(a_obj["name"].clone(), json!(combined_reads), a_obj["argv"].clone(), a_obj["cwd"].clone(), a_obj["env"].clone());
        let base = validate_declaration(&base_val)?;
        if base.cwd != "." { return Err(StepError::refused("aggregate subject arguments are relative to the repository root")); }
        if !names.insert(base.name.clone()) { return Err(StepError::refused("duplicate aggregate audit name")); }
        let selected_subjects: Vec<String> = tree.select(&subjects_pats)?.into_iter().map(|r| r[0].clone()).collect();
        let closure_rows = tree.select(&checker_pats)?;
        let closure: Vec<String> = closure_rows.iter().map(|r| r[0].clone()).collect();
        let scope = canonical_digest(&json!({
            "version": 1, "project": project, "repository": repository, "audit": base.name,
            "buckets": buckets, "checker": closure_rows, "argv": base.argv, "cwd": base.cwd, "env": base.env,
        }))?;
        let mut grouped: Vec<Vec<String>> = vec![Vec::new(); buckets];
        for path in selected_subjects { grouped[(sha256_u64_be(&[path.as_bytes()]) % (buckets as u64)) as usize].push(path); }
        for (slot, paths) in grouped.into_iter().enumerate().filter(|(_, p)| !p.is_empty()) {
            let mut reads_set: BTreeSet<String> = closure.iter().cloned().collect();
            reads_set.extend(paths.iter().cloned());
            let mut argv = base.argv.clone();
            argv.extend(paths);
            let step_val = verdict_step_json(json!(format!("{}.b{slot}of{buckets}", base.name)), json!(reads_set.into_iter().collect::<Vec<_>>()), json!(argv), json!(base.cwd), json!(base.env));
            let step = validate_declaration(&step_val)?;
            scopes.insert(step.name.clone(), scope.clone());
            rows.push(json!({ "step": step.to_canonical_value(), "needs": [] }));
        }
    }
    if rows.is_empty() { return Err(StepError::refused("aggregate audit plan selected no subjects")); }
    Ok((json!({ "version": 1, "steps": rows }), scopes))
}

// ---------------------------------------------------------------------------
// Section C: Step Results & Tar Output Validation (stepresults.py)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepLimits { pub result_log_bytes: usize, pub result_bytes: usize, pub result_count: usize }

impl Default for StepLimits {
    fn default() -> Self { Self { result_log_bytes: DEFAULT_STEP_RESULT_LOG_BYTES, result_bytes: DEFAULT_STEP_RESULT_BYTES, result_count: DEFAULT_STEP_RESULT_COUNT } }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepTiming { pub wall_us: i64, pub command_us: i64, pub source_command_us: Option<i64>, pub saved_us: Option<i64> }

pub fn compute_timing(wall_us: i64, command_us: i64, reuse_source_command_us: Option<i64>, is_reuse: bool) -> Result<StepTiming, StepError> {
    if wall_us < 0 || command_us < 0 || command_us > wall_us { return Err(StepError::refused("invalid supervisor step timing")); }
    let source = if is_reuse { reuse_source_command_us } else { Some(command_us) };
    if source.is_some_and(|s| s < 0) { return Err(StepError::refused("invalid retained command timing")); }
    if is_reuse && command_us != 0 { return Err(StepError::refused("a cached step cannot claim new command execution")); }
    let saved_us = if !is_reuse { Some(0) } else { source.map(|s| (s - wall_us).max(0)) };
    Ok(StepTiming { wall_us, command_us, source_command_us: source, saved_us })
}

pub fn checked_identity(body: &Value, key: &str, tree: &TreeInputs, project: &str, repository: &str) -> Result<StepDeclaration, StepError> {
    let obj = body.as_object().ok_or_else(|| StepError::refused("invalid step identity"))?;
    let declared_tracked = obj.get("step").and_then(Value::as_object).and_then(|s| s.get("tracked_files")) == Some(&Value::Bool(true));
    const BASE_FIELDS: [&str; 9] = ["version", "project", "repository", "step", "inputs", "environment", "runner", "toolchain", "sandbox"];
    if obj.len() != BASE_FIELDS.len() + usize::from(declared_tracked)
        || BASE_FIELDS.iter().any(|k| !obj.contains_key(*k))
        || (declared_tracked && !obj.contains_key("tracked")) || !is_version_v1(&obj["version"])
    { return Err(StepError::refused("invalid step identity")); }
    if obj["project"].as_str() != Some(project) || obj["repository"].as_str() != Some(repository) { return Err(StepError::refused("step scope mismatch")); }
    let step = validate_declaration(&obj["step"])?;
    if !step.caches.is_empty() { return Err(StepError::refused("a step naming a node cache cannot be retained")); }
    if step.to_canonical_value() != obj["step"] || json!(tree.select(&step.reads)?) != obj["inputs"] {
        return Err(StepError::refused("step inputs do not match server source"));
    }
    if declared_tracked && obj["tracked"].as_str() != Some(sha256_hex(&tree.ls_files()).as_str()) {
        return Err(StepError::refused("step tracked-file list does not match server source"));
    }
    let req_str = |k: &str, msg: &str| obj[k].as_str().ok_or_else(|| StepError::refused(msg));
    let empty_env = BTreeMap::new();
    let _ = compute_identity(tree, &step.to_canonical_value(), &IdentityContext {
        project, repository, runner_digest: req_str("runner", "invalid runner digest")?,
        toolchain_digest: req_str("toolchain", "invalid toolchain digest")?, sandbox_digest: req_str("sandbox", "invalid sandbox digest")?, environ: &empty_env,
    })?;
    let env_arr = obj["environment"].as_array().filter(|a| a.len() == step.env.len()).ok_or_else(|| StepError::refused("invalid environment identity"))?;
    for (item, name) in env_arr.iter().zip(step.env.iter()) {
        let pair = item.as_array().filter(|a| a.len() == 2).ok_or_else(|| StepError::refused("invalid environment identity"))?;
        if pair[0].as_str() != Some(name.as_str()) || !pair[1].as_str().is_some_and(is_sha256_hex) { return Err(StepError::refused("invalid environment identity")); }
    }
    if !is_sha256_hex(key) || canonical_digest(body)? != key { return Err(StepError::refused("step key does not recompute")); }
    Ok(step)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarMemberInfo { pub name: String, pub mode: u32, pub size: usize, pub is_dir: bool }

fn parse_tar_octal(field: &[u8]) -> Result<u64, StepError> {
    let s = tar_str(field)?.trim();
    if s.is_empty() { return Ok(0); }
    u64::from_str_radix(s, 8).map_err(|_| StepError::refused("invalid output archive"))
}
fn tar_str(field: &[u8]) -> Result<&str, StepError> {
    std::str::from_utf8(&field[..field.iter().position(|&b| b == 0).unwrap_or(field.len())]).map_err(|_| StepError::refused("invalid output archive"))
}

/// Validate an uncompressed POSIX/USTAR tar archive before any restore side effect.
pub fn validate_output_tar(data: &[u8], roots: &[String], maximum: usize) -> Result<BTreeMap<String, TarMemberInfo>, StepError> {
    if data.len() > maximum { return Err(StepError::refused("output archive exceeds result bound")); }
    if data.is_empty() || !data.len().is_multiple_of(512) { return Err(StepError::refused("invalid output archive")); }
    let (mut members, mut total_expanded, mut offset) = (BTreeMap::<String, TarMemberInfo>::new(), 0usize, 0usize);
    while offset + 512 <= data.len() {
        let header = &data[offset..offset + 512];
        if header.iter().all(|&b| b == 0) { break; }
        let stored_sum = parse_tar_octal(&header[148..156])?;
        let computed_sum: u64 = header.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { b' ' as u64 } else { b as u64 }).sum();
        if stored_sum != computed_sum { return Err(StepError::refused("invalid output archive")); }
        let (is_dir, is_file) = (header[156] == b'5', matches!(header[156], b'0' | 0));
        if !is_dir && !is_file { return Err(StepError::refused("output contains a link, sparse file or special node")); }
        let (name_part, prefix_part) = (tar_str(&header[0..100])?, tar_str(&header[345..500])?);
        let raw_name = if prefix_part.is_empty() { name_part.to_owned() } else { format!("{prefix_part}/{name_part}") };
        let normalized_name = if is_dir { raw_name.trim_end_matches('/') } else { raw_name.as_str() };
        let name = validate_path(normalized_name, "output member", false, false).map_err(|_| StepError::refused("duplicate or undeclared output member"))?.to_owned();
        if members.contains_key(&name) || !roots.iter().any(|r| name == *r || name.starts_with(&format!("{r}/"))) {
            return Err(StepError::refused("duplicate or undeclared output member"));
        }
        let mode = parse_tar_octal(&header[100..108])? as u32;
        if (mode & !0o777) != 0 || (mode & 0o022) != 0 { return Err(StepError::refused("unsafe output permissions")); }
        let size = usize::try_from(parse_tar_octal(&header[124..136])?).map_err(|_| StepError::refused("invalid output member size"))?;
        if is_dir && size != 0 { return Err(StepError::refused("invalid output member size")); }
        total_expanded = total_expanded.checked_add(size).filter(|&t| t <= maximum).ok_or_else(|| StepError::refused("expanded outputs exceed result bound"))?;
        let next_offset = offset + 512 + size.div_ceil(512).saturating_mul(512);
        if next_offset > data.len() { return Err(StepError::refused("truncated output member")); }
        members.insert(name.clone(), TarMemberInfo { name, mode, size, is_dir });
        offset = next_offset;
    }
    if roots.iter().any(|root| !members.contains_key(root)) { return Err(StepError::refused("a declared output root is missing")); }
    for name in members.keys() {
        let mut cur = name.as_str();
        while let Some((parent, _)) = cur.rsplit_once('/') {
            if members.get(parent).is_some_and(|info| !info.is_dir) { return Err(StepError::refused("output file used as a parent")); }
            cur = parent;
        }
    }
    Ok(members)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepProvenance {
    pub source_job: String, pub source_tip: String, pub source_tree: String, pub source_attempt: String,
    pub source_fence: u64, pub step_key: String, pub envelope_sha256: String, pub log_sha256: String,
    pub log_full_sha256: String, pub log_full_bytes: usize, pub log_truncated: bool,
    pub outputs_sha256: Option<String>, pub command_wall_us: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct CompletedStep {
    pub identity: Value, pub key: String, pub exit_code: i32, pub log: Vec<u8>,
    pub outputs: Option<Vec<u8>>, pub view: Value, pub reuse: Option<StepProvenance>,
    pub timing: Option<(i64, i64)>, // (wall_us, command_us)
}

#[derive(Debug, Clone)]
pub struct ShadowComparison {
    pub identity: Value, pub key: String, pub exit_code: i32, pub view: Value,
    pub candidate: Option<StepProvenance>, pub timing: (i64, i64),
}

#[derive(Debug, Clone)]
pub struct SupervisorResults {
    pub project: String, pub repository: String, pub job: String, pub tree: String,
    pub effect: String, pub attempt: String, pub fence: u64, pub runner: String,
    pub steps: Vec<CompletedStep>, pub shadow: Vec<ShadowComparison>,
}

#[derive(Debug, Clone)]
pub struct RetainedHit {
    pub key: String, pub rc: i32, pub log: Vec<u8>, pub outputs: Option<Vec<u8>>, pub provenance: StepProvenance,
}

fn expected_view(key: &str, identity: &Value) -> Result<Value, StepError> {
    let inputs = identity.get("inputs").ok_or_else(|| StepError::refused("missing identity inputs"))?;
    let environment = identity.get("environment").ok_or_else(|| StepError::refused("missing identity environment"))?;
    let sandbox = identity.get("sandbox").and_then(Value::as_str).ok_or_else(|| StepError::refused("missing identity sandbox"))?;
    Ok(json!({ "key": key, "sandbox": sandbox, "inputs": canonical_digest(inputs)?, "environment": canonical_digest(environment)? }))
}
pub fn make_view_witness(key: &str, identity: &Value) -> Result<Value, StepError> { expected_view(key, identity) }

// ---------------------------------------------------------------------------
// Section D: Reuse Graduation & Fuse State Machine (stepreuse.py)
// ---------------------------------------------------------------------------

pub fn recheck(job: &str, step: &str, fraction: f64) -> bool {
    if fraction <= 0.0 { return false; }
    if fraction >= 1.0 { return true; }
    (sha256_u64_be(&[job.as_bytes(), b"\0", step.as_bytes()]) as f64) / (u64::MAX as f64 + 1.0) < fraction
}

/// Strip trailing `.b<slot>of<buckets>` suffix from an audit bucket step name.
pub fn scope_label(name: &str) -> &str {
    let Some((prefix, suffix)) = name.rsplit_once(".b").filter(|(p, _)| !p.is_empty()) else { return name };
    let Some((slot, buckets)) = suffix.split_once("of") else { return name };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if digits(slot) && digits(buckets) { prefix } else { name }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservationClass { Mismatch, Red, Match, Other }

impl ObservationClass {
    pub fn as_str(self) -> &'static str {
        match self { Self::Mismatch => "mismatch", Self::Red => "red", Self::Match => "match", Self::Other => "other" }
    }
}

pub fn classify_observation(comparison: &str, rc: i32, eligible: bool) -> ObservationClass {
    if comparison == "MISMATCH" { ObservationClass::Mismatch }
    else if rc != 0 { ObservationClass::Red }
    else if comparison == "match" && eligible { ObservationClass::Match }
    else { ObservationClass::Other }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FoldOutcome { Duplicate, Counted, Reset, Fused, AlreadyFused, Uncounted }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReuseSettings { pub reuse_enabled: bool, pub qualify_lands: u64, pub recheck_fraction: f64, pub reuse_fuse: bool }

impl Default for ReuseSettings {
    fn default() -> Self {
        Self { reuse_enabled: false, qualify_lands: DEFAULT_REUSE_QUALIFY_LANDS, recheck_fraction: DEFAULT_REUSE_RECHECK_FRACTION, reuse_fuse: true }
    }
}

impl ReuseSettings {
    pub fn from_map(settings: &BTreeMap<String, Value>) -> Result<Self, StepError> {
        let mut out = Self::default();
        if let Some(v) = settings.get("steps.reuse_enabled") {
            out.reuse_enabled = v.as_bool().ok_or_else(|| StepError::refused("steps.reuse_enabled must be boolean"))?;
        }
        if let Some(v) = settings.get("steps.reuse_qualify_lands") {
            out.qualify_lands = v.as_u64().filter(|&n| n >= 1 && !v.is_boolean()).ok_or_else(|| StepError::refused("steps.reuse_qualify_lands must be a positive integer"))?;
        }
        if let Some(v) = settings.get("steps.reuse_recheck_fraction") {
            out.recheck_fraction = v.as_f64().filter(|f| f.is_finite() && (0.0..=1.0).contains(f)).ok_or_else(|| StepError::refused("steps.reuse_recheck_fraction must be in 0.0..=1.0"))?;
        }
        if let Some(v) = settings.get("steps.reuse_fuse") {
            out.reuse_fuse = v.as_bool().ok_or_else(|| StepError::refused("steps.reuse_fuse must be boolean"))?;
        }
        Ok(out)
    }

    pub fn to_json(&self) -> Value {
        json!({ "steps.reuse_enabled": self.reuse_enabled, "steps.reuse_qualify_lands": self.qualify_lands, "steps.reuse_recheck_fraction": self.recheck_fraction, "steps.reuse_fuse": self.reuse_fuse })
    }
}

// ---------------------------------------------------------------------------
// Section E: Durable File-Backed Step Reuse Store (100% fleetd_infra::fs)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReuseScopeRow {
    pub project: String, pub repository: String, pub scope: String, pub label: String,
    pub lands: u64, pub fused: bool, pub fused_job: Option<String>, pub fused_step: Option<String>, pub updated_at: u64,
}
impl ReuseScopeRow { pub fn is_qualified(&self, bar: u64) -> bool { !self.fused && self.lands >= bar } }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetainedStepRecord {
    pub project: String, pub repository: String, pub job: String, pub tip: String, pub tree: String,
    pub effect: String, pub attempt: String, pub fence: u64, pub name: String, pub step_key: String,
    pub scope: Option<String>, pub envelope_json: String, pub envelope_sha256: String,
    pub log_ref: String, pub output_ref: Option<String>, pub finished_at: u64, pub source_clean: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShadowObservationRecord {
    pub project: String, pub repository: String, pub job: String, pub at: u64, pub fence: u64,
    pub role: Option<String>, pub name: String, pub comparison: String, pub rc: i32,
    pub wall_us: Option<i64>, pub execution: String, pub source_job: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedStepReuseState {
    #[serde(default)]
    scopes: BTreeMap<String, ReuseScopeRow>,
    #[serde(default)]
    trials: BTreeMap<String, FoldOutcome>,
    #[serde(default)]
    results: Vec<RetainedStepRecord>,
    #[serde(default)]
    observations: Vec<ShadowObservationRecord>,
}

fn scope_map_key(project: &str, repository: &str, scope: &str) -> String { format!("{project}\0{repository}\0{scope}") }
fn trial_map_key(project: &str, repository: &str, scope: &str, job: &str) -> String { format!("{project}\0{repository}\0{scope}\0{job}") }

pub struct StepReuseStore { root: PathBuf }

impl StepReuseStore {
    pub fn from_state_dir(state_dir: &Path) -> Self { Self { root: state_dir.join(STEP_REUSE_DIR) } }
    pub fn new(root: PathBuf) -> Self { Self { root } }
    pub fn root(&self) -> &Path { &self.root }
    fn state_path(&self) -> PathBuf { self.root.join(STEP_REUSE_STATE) }
    fn lock_path(&self) -> PathBuf { self.root.join(STEP_REUSE_LOCK) }
    fn blobs_dir(&self) -> PathBuf { self.root.join(STEP_REUSE_BLOBS) }
    fn ensure_dirs(&self) -> Result<(), StepError> { std::fs::create_dir_all(self.blobs_dir())?; Ok(()) }

    fn lock(&self) -> Result<LockGuard, StepError> {
        self.ensure_dirs()?;
        LockGuard::exclusive_until(&self.lock_path(), Instant::now() + Duration::from_millis(DEFAULT_LOCK_WAIT_MS), Duration::from_millis(DEFAULT_LOCK_POLL_MS)).map_err(StepError::Io)
    }

    /// Fail-closed read of durable state via `fleetd_infra::fs::read_regular` (O_NOFOLLOW + is_file).
    fn load_state(&self) -> Result<PersistedStepReuseState, StepError> {
        match read_regular(&self.state_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| StepError::refused(format!("corrupt step reuse state: {e}"))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(PersistedStepReuseState::default()),
            Err(e) => Err(StepError::refused(format!("step reuse state unreadable (symlink or non-regular file refused): {e}"))),
        }
    }

    fn write_state_atomic(&self, path: &Path, data: &[u8]) -> Result<(), StepError> {
        self.ensure_dirs()?;
        replace_atomic(path, data, ReplaceOptions { mode: DEFAULT_STATE_FILE_MODE })?;
        Ok(())
    }

    fn save_state(&self, state: &PersistedStepReuseState) -> Result<(), StepError> {
        let bytes = serde_json::to_vec(state).map_err(|e| StepError::refused(format!("serialize step reuse state: {e}")))?;
        self.write_state_atomic(&self.state_path(), &bytes)
    }

    fn store_blob(&self, data: &[u8]) -> Result<String, StepError> {
        let digest = sha256_hex(data);
        self.write_state_atomic(&self.blobs_dir().join(&digest), data)?;
        Ok(digest)
    }

    /// Read a content-addressed blob fail-closed: validates digest, refuses symlinks, verifies hash & bound.
    pub fn read_blob(&self, digest: &str, max_bytes: usize) -> Result<Vec<u8>, StepError> {
        if !is_sha256_hex(digest) { return Err(StepError::refused("invalid blob digest")); }
        let (bytes, truncated) = read_no_follow(&self.blobs_dir().join(digest), max_bytes as u64, false)
            .map_err(|e| StepError::refused(format!("blob unreadable: {e}")))?;
        if truncated || bytes.len() > max_bytes || sha256_hex(&bytes) != digest { return Err(StepError::refused("blob integrity check failed")); }
        Ok(bytes)
    }

    fn mutate_state<R>(&self, f: impl FnOnce(&mut PersistedStepReuseState) -> Result<(R, bool), StepError>) -> Result<R, StepError> {
        let _guard = self.lock()?;
        let mut state = self.load_state()?;
        let (out, dirty) = f(&mut state)?;
        if dirty { self.save_state(&state)?; }
        Ok(out)
    }

    pub fn scope_state(&self, project: &str, repository: &str, scope: &str) -> Result<Option<ReuseScopeRow>, StepError> {
        Ok(self.load_state()?.scopes.get(&scope_map_key(project, repository, scope)).cloned())
    }

    /// Record one trial for `(project, repository, scope, job)` following gen3 `stepreuse.fold` rules.
    #[allow(clippy::too_many_arguments)]
    pub fn fold(&self, project: &str, repository: &str, scope: &str, label: &str, job: &str, expected: &[String], verdicts: &BTreeMap<String, ObservationClass>, fuse: bool, at: u64) -> Result<FoldOutcome, StepError> {
        self.mutate_state(|state| {
            let tkey = trial_map_key(project, repository, scope, job);
            if state.trials.contains_key(&tkey) { return Ok((FoldOutcome::Duplicate, false)); }
            let row = state.scopes.entry(scope_map_key(project, repository, scope)).or_insert_with(|| ReuseScopeRow {
                project: project.to_owned(), repository: repository.to_owned(), scope: scope.to_owned(),
                label: label.to_owned(), lands: 0, fused: false, fused_job: None, fused_step: None, updated_at: at,
            });
            let expected_set: BTreeSet<&str> = expected.iter().map(String::as_str).collect();
            let observed_set: BTreeSet<&str> = verdicts.keys().map(String::as_str).collect();
            let all_match = !verdicts.is_empty() && observed_set == expected_set && verdicts.values().all(|&v| v == ObservationClass::Match);
            let outcome = if let Some((culprit, _)) = verdicts.iter().find(|(_, &v)| v == ObservationClass::Mismatch) {
                if row.fused { FoldOutcome::AlreadyFused } else {
                    row.lands = 0; row.updated_at = at;
                    if fuse { row.fused = true; row.fused_job = Some(job.to_owned()); row.fused_step = Some(culprit.clone()); FoldOutcome::Fused }
                    else { FoldOutcome::Reset }
                }
            } else if verdicts.values().any(|&v| v == ObservationClass::Red) { row.lands = 0; row.updated_at = at; FoldOutcome::Reset }
            else if all_match && !row.fused { row.lands = row.lands.saturating_add(1); row.updated_at = at; FoldOutcome::Counted }
            else { FoldOutcome::Uncounted };
            state.trials.insert(tkey, outcome);
            Ok((outcome, true))
        })
    }

    /// Validate and durably publish supervised step results + shadow observations.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_supervisor_results(&self, batch: &SupervisorResults, tree: &TreeInputs, tip: &str, scopes_by_step: &BTreeMap<String, String>, limits: &StepLimits, finished_at: u64, source_clean: bool) -> Result<Vec<RetainedStepRecord>, StepError> {
        if !is_sha256_hex(&batch.runner) { return Err(StepError::refused("supervisor attempt/source/runtime mismatch")); }
        if batch.steps.is_empty() || batch.steps.len() > limits.result_count { return Err(StepError::refused("invalid supervised step count")); }
        let (mut prepared, mut seen_names, mut total_bytes) = (Vec::with_capacity(batch.steps.len()), BTreeSet::new(), 0usize);
        for item in &batch.steps {
            if item.exit_code != 0 { return Err(StepError::refused("only completed successful supervisor steps may publish")); }
            let step = checked_identity(&item.identity, &item.key, tree, &batch.project, &batch.repository)?;
            if item.identity["runner"].as_str() != Some(batch.runner.as_str()) || !seen_names.insert(step.name.clone()) {
                return Err(StepError::refused("wrong runner or duplicate supervised step"));
            }
            if item.view != expected_view(&item.key, &item.identity)? { return Err(StepError::refused("missing or mismatched enforced-view witness")); }
            let reuse_prov = if let Some(ref claimed) = item.reuse {
                Some(self.lookup_raw(&batch.project, &batch.repository, &item.key, Some(&item.identity), limits, Some(&claimed.source_job))?
                    .filter(|h| &h.provenance == claimed && h.log == item.log && h.outputs == item.outputs)
                    .ok_or_else(|| StepError::refused("reused step no longer matches an authenticated retained hit"))?.provenance)
            } else { None };
            let log_slice: &[u8] = if limits.result_log_bytes == 0 { &[] } else if item.log.len() > limits.result_log_bytes { &item.log[item.log.len() - limits.result_log_bytes..] } else { &item.log };
            if step.kind == "outputs" {
                let out_bytes = item.outputs.as_deref().ok_or_else(|| StepError::refused("outputs step missing output archive"))?;
                validate_output_tar(out_bytes, &step.outputs, limits.result_bytes)?;
            } else if item.outputs.is_some() { return Err(StepError::refused("verdict-only step supplied outputs")); }
            total_bytes = total_bytes.saturating_add(log_slice.len()).saturating_add(item.outputs.as_ref().map_or(0, Vec::len));
            if total_bytes > limits.result_bytes { return Err(StepError::refused("supervised result batch exceeds byte bound")); }
            let full_log_sha = reuse_prov.as_ref().map_or_else(|| sha256_hex(&item.log), |r| r.log_full_sha256.clone());
            let full_log_bytes = reuse_prov.as_ref().map_or(item.log.len(), |r| r.log_full_bytes);
            let log_truncated = reuse_prov.as_ref().is_some_and(|r| r.log_truncated) || log_slice.len() != item.log.len();
            let outputs_meta = item.outputs.as_ref().map(|b| json!({ "sha256": sha256_hex(b), "bytes": b.len() }));
            let mut doc_val = json!({
                "version": 1, "key": item.key, "identity": item.identity,
                "job": batch.job, "tree": batch.tree, "effect": batch.effect, "attempt": batch.attempt,
                "fence": batch.fence, "rc": 0, "view": item.view,
                "log": { "sha256": sha256_hex(log_slice), "bytes": log_slice.len(), "full_sha256": full_log_sha, "full_bytes": full_log_bytes, "truncated": log_truncated },
                "outputs": outputs_meta.unwrap_or(Value::Null),
                "execution": if reuse_prov.is_some() { "cached" } else { "ran" },
                "reuse": reuse_prov.as_ref().map_or(Value::Null, |r| serde_json::to_value(r).unwrap_or(Value::Null)),
            });
            if let Some((wall_us, command_us)) = item.timing {
                let measured = compute_timing(wall_us, command_us, reuse_prov.as_ref().and_then(|r| r.command_wall_us), reuse_prov.is_some())?;
                doc_val["timing"] = serde_json::to_value(&measured).unwrap_or(Value::Null);
            }
            let doc_json = pyjson::dumps(&PyJson::from(&doc_val));
            total_bytes = total_bytes.saturating_add(doc_json.len());
            if total_bytes > limits.result_bytes { return Err(StepError::refused("supervised result metadata exceeds batch byte bound")); }
            prepared.push((step.name, item.key.clone(), sha256_hex(doc_json.as_bytes()), doc_json, log_slice.to_vec(), item.outputs.clone()));
        }
        // Validate all rows before writing any blob.
        self.mutate_state(|state| {
            let mut records = Vec::with_capacity(prepared.len());
            for (name, step_key, envelope_sha256, envelope_json, log_bytes, outputs_opt) in prepared {
                let log_ref = self.store_blob(&log_bytes)?;
                let output_ref = outputs_opt.as_deref().map(|b| self.store_blob(b)).transpose()?;
                let rec = RetainedStepRecord {
                    project: batch.project.clone(), repository: batch.repository.clone(), job: batch.job.clone(),
                    tip: tip.to_owned(), tree: batch.tree.clone(), effect: batch.effect.clone(),
                    attempt: batch.attempt.clone(), fence: batch.fence, scope: scopes_by_step.get(&name).cloned(),
                    name, step_key, envelope_json, envelope_sha256, log_ref, output_ref, finished_at, source_clean,
                };
                state.results.push(rec.clone());
                records.push(rec);
            }
            Ok((records, true))
        })
    }

    pub fn record_shadow_observation(&self, obs: ShadowObservationRecord) -> Result<(), StepError> {
        self.mutate_state(|state| { state.observations.push(obs); Ok(((), true)) })
    }

    /// Authenticated lookup of a retained step result. Any integrity or blob failure is a miss (`Ok(None)`).
    pub fn lookup_raw(&self, project: &str, repository: &str, key: &str, expected_identity: Option<&Value>, limits: &StepLimits, source_job: Option<&str>) -> Result<Option<RetainedHit>, StepError> {
        if !is_sha256_hex(key) { return Ok(None); }
        if let Some(id) = expected_identity {
            if canonical_digest(id)? != key || id.get("step").and_then(|s| s.get("caches")).and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
                return Ok(None);
            }
        }
        let state = self.load_state()?;
        let candidate = state.results.iter()
            .filter(|r| r.project == project && r.repository == repository && r.step_key == key && r.source_clean && source_job.is_none_or(|sj| r.job == sj))
            .max_by(|a, b| a.finished_at.cmp(&b.finished_at).then_with(|| a.job.cmp(&b.job)));
        Ok(candidate.and_then(|rec| self.verify_record(rec, expected_identity, limits)))
    }

    fn verify_blob(&self, blob_ref: &str, meta: &Value, max_bytes: usize) -> Option<(Vec<u8>, String)> {
        let bytes = self.read_blob(blob_ref, max_bytes).ok()?;
        let sha = sha256_hex(&bytes);
        (bytes.len() as u64 == meta["bytes"].as_u64()? && meta["sha256"].as_str() == Some(sha.as_str()) && blob_ref == sha).then_some((bytes, sha))
    }

    fn verify_record(&self, rec: &RetainedStepRecord, expected_identity: Option<&Value>, limits: &StepLimits) -> Option<RetainedHit> {
        let doc: Value = serde_json::from_str(&rec.envelope_json).ok()?;
        let computed_env_sha = canonical_digest(&doc).ok()?;
        let eq = |v: &Value, s: &str| v.as_str() == Some(s);
        if computed_env_sha != rec.envelope_sha256 || !eq(&doc["key"], &rec.step_key) || !eq(&doc["job"], &rec.job)
            || !eq(&doc["tree"], &rec.tree) || !eq(&doc["effect"], &rec.effect) || !eq(&doc["attempt"], &rec.attempt)
            || doc["fence"].as_u64() != Some(rec.fence) || doc["rc"].as_i64() != Some(0)
            || expected_identity.is_some_and(|expected_id| &doc["identity"] != expected_id)
            || !eq(&doc["identity"]["project"], &rec.project) || !eq(&doc["identity"]["repository"], &rec.repository)
        { return None; }
        let (log, log_sha) = self.verify_blob(&rec.log_ref, &doc["log"], limits.result_log_bytes)?;
        let (outputs, outputs_sha256) = if doc["identity"]["step"]["kind"].as_str()? == "outputs" {
            let (out_bytes, out_sha) = self.verify_blob(rec.output_ref.as_deref()?, &doc["outputs"], limits.result_bytes)?;
            let roots: Vec<String> = doc["identity"]["step"]["outputs"].as_array()?.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect();
            validate_output_tar(&out_bytes, &roots, limits.result_bytes).ok()?;
            (Some(out_bytes), Some(out_sha))
        } else {
            if rec.output_ref.is_some() || !doc["outputs"].is_null() { return None; }
            (None, None)
        };
        let command_wall_us = if let Some(t) = doc.get("timing").filter(|v| !v.is_null()) {
            let expected_t = compute_timing(t["wall_us"].as_i64()?, t["command_us"].as_i64()?, doc["reuse"]["command_wall_us"].as_i64(), !doc["reuse"].is_null()).ok()?;
            if serde_json::to_value(&expected_t).ok()? != *t { return None; }
            expected_t.source_command_us
        } else { None };
        let log_truncated = doc["log"]["truncated"].as_bool().unwrap_or(false) || doc["reuse"]["log_truncated"].as_bool().unwrap_or(false);
        Some(RetainedHit {
            key: rec.step_key.clone(), rc: 0, log, outputs,
            provenance: StepProvenance {
                source_job: rec.job.clone(), source_tip: rec.tip.clone(), source_tree: rec.tree.clone(),
                source_attempt: rec.attempt.clone(), source_fence: rec.fence, step_key: rec.step_key.clone(),
                envelope_sha256: computed_env_sha, log_sha256: log_sha,
                log_full_sha256: doc["log"]["full_sha256"].as_str()?.to_owned(),
                log_full_bytes: usize::try_from(doc["log"]["full_bytes"].as_u64()?).ok()?,
                log_truncated, outputs_sha256, command_wall_us,
            },
        })
    }

    /// Evidence readout for `step.reuse` (`fleet q gate-reuse` shape from gen3 `stepreuse.evidence`).
    pub fn evidence(&self, project: &str, repos: &[String], since: u64, bar: u64, limit: usize) -> Result<Value, StepError> {
        let state = self.load_state()?;
        let repo_set: BTreeSet<&str> = repos.iter().map(String::as_str).collect();
        let mut clean_jobs: BTreeMap<(&str, &str), bool> = BTreeMap::new();
        for rec in state.results.iter().filter(|r| r.project == project && repo_set.contains(r.repository.as_str())) {
            clean_jobs.entry((rec.repository.as_str(), rec.job.as_str())).and_modify(|clean| *clean &= rec.source_clean).or_insert(rec.source_clean);
        }
        let mut obs_filtered: Vec<&ShadowObservationRecord> = state.observations.iter().filter(|o| o.project == project && repo_set.contains(o.repository.as_str()) && o.at >= since).collect();
        obs_filtered.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.fence.cmp(&b.fence)));
        let (mut rows, mut truncated) = (Vec::new(), false);
        for obs in obs_filtered {
            let eligible = obs.source_job.as_deref().is_some_and(|sj| clean_jobs.get(&(obs.repository.as_str(), sj)).copied().unwrap_or(false));
            rows.push(json!({
                "job": obs.job, "at": obs.at, "fence": obs.fence, "role": obs.role, "name": obs.name,
                "label": scope_label(&obs.name), "comparison": obs.comparison,
                "verdict": classify_observation(&obs.comparison, obs.rc, eligible).as_str(),
                "rc": obs.rc, "wall_us": obs.wall_us, "execution": obs.execution,
            }));
            if rows.len() >= limit { truncated = true; break; }
        }
        let mut scopes: Vec<&ReuseScopeRow> = state.scopes.values().filter(|s| s.project == project && repo_set.contains(s.repository.as_str())).collect();
        scopes.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.updated_at.cmp(&b.updated_at)));
        let scopes_json: Vec<Value> = scopes.into_iter().map(|row| json!({
            "scope": row.scope, "label": row.label, "lands": row.lands, "fused": row.fused,
            "fused_job": row.fused_job, "fused_step": row.fused_step, "updated_at": row.updated_at, "active": row.is_qualified(bar),
        })).collect();
        Ok(json!({ "scopes": scopes_json, "observations": rows, "scanned": clean_jobs.len(), "truncated": truncated }))
    }
}
