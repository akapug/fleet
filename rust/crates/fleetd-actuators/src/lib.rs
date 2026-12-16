//! Gen5 Duty 14 (`fleetd-actuators`):
//! - `fire`: trajectory Home store, sealed causal hash-chains, Stops + person-only lift, Scope guard,
//!   exit codes 0/3/4/5/6/7, fork/rewind/successor NDJSON bridge, `console_fire` cached fold.
//! - `actuators`: `ActuatorEngine` (`compare_and_act`, reversibility A/B/C, circuit breaker + noun
//!   gates, sampling), `learn_actuator` idempotent settle + `undo`, `actuator_review`, `alive_toggles`,
//!   `digest`, `door`, `console_actuators`.
//! - `secrets_notify`: 5-encoding `SecretRedactor`, URL/topic scrub, and `fleet_settings`
//!   (prototype `Vault` retired into `secrets_cli`).
//! - `secrets_cli`, `notify_cli`: the served `fleet secrets` and `fleet notify` (gen3's grammar).
//! - `clarity`: 12 deterministic STE/Fleetese rules, register tables, balanced backtick/quote
//!   exemptions, curated lexicon, write-time hook; `clarity_verb` (`Clarity`) serves `fleet clarity check|rules|skill`.
//! - `superfan`: `fleet superfan` (gen3 fleetd/superfan.py), served from the front ([`Superfan`]) and run by its timer.
//! - `score`: the score board's refresh, snapshot, and served `fab score [refresh] [--json]` door ([`Score`],
//!   gen3 fleetd/scoreverb.py), run by the fleet-scoreboard timer and served from the front.
//! - `elder`: `fleet elder <sha>`, the session that authored a commit (gen3 fleetd/history.py).
//! - `reflex`: `fleet reflex list|add|retire|smoke|audit|tune` (gen3 fleetd/reflexverb.py), served from the front ([`Reflex`]).
//! - `slice`: the owner-rulings slice's firing record over gen3's owner-actuator store (gen3 learn_actuator.py slice_view).
//! - `digest`: `fleet digest [--json]` (gen3 fleetd/actuator_verbs.py + cli_digest.rs), served from the front ([`Digest`]).
//! - `interview`: `fleet interview [--questions] [--redo]` (gen3 fleetd/seats/ops.py:956 + fleetd/interview.py + cli_interview.rs),
//!   served from the front ([`Interview`]) and executed in the caller's terminal via `fleetd interview`.

#![forbid(unsafe_code)]

/// The duty this crate owns, as PLAN.md names it (the front's ledger and typed refusals read it).
pub const DUTY: &str = "fire, team tools, actuators";

/// The CLI ledger's duty-14 verbs no composed duty-14 duty claims yet, each with why: the front answers them
/// `not_implemented` naming duty 14. fleetd-front's census (tests/duty14_served.rs) holds this list to the ledger both ways:
/// a duty-14 verb neither claimed nor listed here is red, and so is one listed here that a duty now claims. A word
/// [`dispatch`] matches is not a port until it is checked against gen3's grammar and files (12-09: team_verbs' reflex,
/// superfan and interview wrote files nothing read, so claiming them would have turned a loud refusal into a silent rc 0).
/// `telegram` is here, not claimed, because the ledger must keep it: rows.jsonl is land-regen from gen3's routes.json,
/// which still routes it, and the verb is retired (never ported), so no duty claims it.
pub const UNSERVED: [(&str, &str); 1] = [
    ("telegram", "gen3 fleetd/seats/ops.py telegram_verb over fleetd/telegram.py; the owner's phone bridge, never used or tested (owner 2026-12-16), retired with no port"),
];

/// The crate's process-wide memos no duty holds, for the front's heap census: the console's fire fold.
pub fn heap_census() -> Vec<fleetd_infra::heap::Reading> {
    fire::census()
}

pub mod actuators;
pub mod clarity;
mod clarity_verb;
pub use clarity_verb::Clarity;
pub mod digest;
pub use digest::Digest;
mod duty14;
pub mod interview;
pub use interview::Interview;
pub mod resident;
pub use duty14::{reads_caller_env, SecretsNotify, CALLER_ENV};
mod elder;
pub use elder::Elder;
pub mod fire;
pub mod fire_stops;
pub mod fire_store;
mod fire_list;
pub use fire_list::FireList;
pub mod notify_cli;
mod reflex;
pub use reflex::Reflex;
pub mod secrets_cli;
pub mod score;
pub use score::Score;
pub mod tuning;
pub mod secrets_notify;
pub mod slice;
pub mod superfan;
pub use superfan::Superfan;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const TOOLS_UNREADABLE_RC: i32 = 3;

/// Uniform command result for all Duty 14 verbs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CommandResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl CommandResult {
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            exit_code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
            data: None,
        }
    }

    pub fn ok_json(data: Value) -> Self {
        let stdout = serde_json::to_string_pretty(&data).unwrap_or_else(|_| "{}".to_string());
        Self {
            exit_code: 0,
            stdout,
            stderr: String::new(),
            data: Some(data),
        }
    }

    pub fn fail(exit_code: i32, stderr: impl Into<String>) -> Self {
        Self {
            exit_code,
            stdout: String::new(),
            stderr: stderr.into(),
            data: None,
        }
    }

    pub fn fail_json(exit_code: i32, stderr: impl Into<String>, data: Value) -> Self {
        let stdout = serde_json::to_string_pretty(&data).unwrap_or_else(|_| "{}".to_string());
        Self {
            exit_code,
            stdout,
            stderr: stderr.into(),
            data: Some(data),
        }
    }
}

/// Current UNIX timestamp in seconds.
pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Atomically write bytes to `path` via a temp file in the same directory and rename.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8], mode_0600: bool) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mode = if mode_0600 { 0o600 } else { 0o644 };
    fleetd_infra::fs::replace_atomic(path, bytes, fleetd_infra::fs::ReplaceOptions { mode })
        .map_err(|err| match err {
            fleetd_infra::fs::ReplaceError::NotPublished(e)
            | fleetd_infra::fs::ReplaceError::PublishedButNotSynced(e) => e,
        })
}

/// Ensure a directory exists with `0700` permissions on Unix.
pub(crate) fn ensure_dir_0700(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Execution context for the Duty 14 verb router.
///
/// It carries secrets: `stdin` is the one channel a secret value is read from (`secrets put` /
/// `secrets rotate`), and `env` can hold a token. `Debug` is written by
/// hand so neither reaches a log or a panic message.
#[derive(Clone)]
pub struct Duty14Context {
    pub state_root: PathBuf,
    pub repo_root: PathBuf,
    pub env: BTreeMap<String, String>,
    pub stdin: String,
    pub now_override: Option<u64>,
    /// The fleet-global tree whose settings (`tool_secrets.*`, `notify.*`) a verb reads; empty reads the
    /// shipped defaults.
    pub global: PathBuf,
    /// The proved caller's identity row the front attested (its `capabilities` list gates `secrets`), None when the
    /// call carried none.
    pub caller: Option<serde_json::Value>,
    /// The caller's working directory, when the call named one (`secrets run` refuses without it, as gen3 does).
    pub cwd: Option<PathBuf>,
}

/// Whether an environment name holds a secret, by name alone (its value is never inspected).
fn is_secret_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "API_KEY",
        "APIKEY",
        "PRIVATE",
    ]
    .iter()
    .any(|needle| upper.contains(needle))
        || upper.ends_with("_KEY")
        || upper == "KEY"
}

impl std::fmt::Debug for Duty14Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let env: BTreeMap<&str, &str> = self
            .env
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str(),
                    if is_secret_env(k) {
                        "[REDACTED]"
                    } else {
                        v.as_str()
                    },
                )
            })
            .collect();
        f.debug_struct("Duty14Context")
            .field("state_root", &self.state_root)
            .field("repo_root", &self.repo_root)
            .field("env", &env)
            // The stdin value is the secret channel; show that it is set, never its bytes.
            .field(
                "stdin",
                &if self.stdin.is_empty() {
                    "empty".to_string()
                } else {
                    format!("[REDACTED: {} bytes]", self.stdin.len())
                },
            )
            .field("now_override", &self.now_override)
            .field("global", &self.global)
            .field("caller", &self.caller.as_ref().map(|_| "[attested]"))
            .field("cwd", &self.cwd)
            .finish()
    }
}

impl Duty14Context {
    pub fn new(state_root: impl Into<PathBuf>, repo_root: impl Into<PathBuf>) -> Self {
        Self {
            state_root: state_root.into(),
            repo_root: repo_root.into(),
            env: BTreeMap::new(),
            stdin: String::new(),
            now_override: None,
            global: PathBuf::new(),
            caller: None,
            cwd: None,
        }
    }

    /// The same context reading settings under `global`.
    pub fn with_global(mut self, global: impl Into<PathBuf>) -> Self {
        self.global = global.into();
        self
    }

    /// The same context for the attested caller `caller`.
    pub fn with_caller(mut self, caller: Option<serde_json::Value>) -> Self {
        self.caller = caller;
        self
    }

    pub fn now(&self) -> u64 {
        self.now_override.unwrap_or_else(now_secs)
    }

    pub fn with_env(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.env.insert(k.into(), v.into());
        self
    }

    pub fn with_stdin(mut self, stdin: impl Into<String>) -> Self {
        self.stdin = stdin.into();
        self
    }

    pub fn with_now(mut self, ts: u64) -> Self {
        self.now_override = Some(ts);
        self
    }
}

fn cli_result(answer: fleetd_infra::duty::CliAnswer) -> CommandResult {
    CommandResult {
        exit_code: answer.rc,
        stdout: answer.lines.join("\n"),
        stderr: answer.notes.join("\n"),
        data: None,
    }
}

/// Duty 14 top-level verb router.
pub fn dispatch(verb: &str, args: &[&str], ctx: &Duty14Context) -> CommandResult {
    match verb {
        "fire" => fire::dispatch(args, ctx),
        "actuators" | "undo" | "digest" | "toggle" | "door" => actuators::dispatch(verb, args, ctx),
        // The served port (gen3 grammar, capability gates, age vault).
        "secrets" => cli_result(secrets_cli::cli(args, ctx)),
        "notify" => cli_result(notify_cli::cli(verb, args, ctx)),
        "clarity" => clarity::dispatch(args, ctx),
        "tools" => fleet_tools(&ctx.repo_root, args),
        "learning" => {
            LearningBridge::new(ctx.state_root.join("learning")).dispatch(args, ctx.now())
        }
        other => CommandResult::fail(2, format!("unknown duty14 verb: {other}")),
    }
}

// ---------------------------------------------------------------------------
// Console fold exports
// ---------------------------------------------------------------------------

pub fn console_fire(state_root: &Path) -> Result<Value, String> {
    fire::console_fire(&state_root.join("fire"))
}

pub fn console_actuators(state_root: &Path) -> Result<Value, String> {
    actuators::console_actuators(&state_root.join("actuators"))
}


// ---------------------------------------------------------------------------
// `fleet tools` — FEATURES.md + routes.json join (rc 3 on unreadable)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolEntry {
    pub name: String,
    pub feature_desc: Option<String>,
    pub routes: Vec<String>,
    pub matched: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolsReport {
    pub total_features: usize,
    pub total_routes: usize,
    pub matched_count: usize,
    pub unrouted_features: Vec<String>,
    pub undocumented_routes: Vec<String>,
    pub entries: Vec<ToolEntry>,
}

/// Join `FEATURES.md` and `routes.json` from `repo_root` (or explicit `--features` / `--routes`).
/// Returns `TOOLS_UNREADABLE_RC` (3) whenever either input is missing, unreadable, or malformed.
pub fn fleet_tools(repo_root: &Path, args: &[&str]) -> CommandResult {
    let mut features_path = repo_root.join("FEATURES.md");
    let mut routes_path = repo_root.join("routes.json");
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--features" if i + 1 < args.len() => {
                features_path = PathBuf::from(args[i + 1]);
                i += 2;
            }
            "--routes" if i + 1 < args.len() => {
                routes_path = PathBuf::from(args[i + 1]);
                i += 2;
            }
            _ => i += 1,
        }
    }

    match join_features_and_routes(&features_path, &routes_path) {
        Ok(report) => CommandResult::ok_json(serde_json::to_value(report).unwrap_or(Value::Null)),
        Err(msg) => CommandResult::fail(TOOLS_UNREADABLE_RC, msg),
    }
}

pub fn join_features_and_routes(
    features_path: &Path,
    routes_path: &Path,
) -> Result<ToolsReport, String> {
    let features_raw = fs::read_to_string(features_path)
        .map_err(|e| format!("unreadable FEATURES.md ({}): {e}", features_path.display()))?;
    let routes_raw = fs::read_to_string(routes_path)
        .map_err(|e| format!("unreadable routes.json ({}): {e}", routes_path.display()))?;
    let routes_json: Value = serde_json::from_str(&routes_raw)
        .map_err(|e| format!("invalid routes.json ({}): {e}", routes_path.display()))?;

    let features = parse_features_markdown(&features_raw);
    let routes_by_verb = extract_routes(&routes_json)?;

    let mut all_names: BTreeSet<String> = BTreeSet::new();
    for k in features.keys() {
        all_names.insert(k.clone());
    }
    for k in routes_by_verb.keys() {
        all_names.insert(k.clone());
    }

    let mut entries = Vec::new();
    let mut unrouted = Vec::new();
    let mut undocumented = Vec::new();
    let mut matched_count = 0usize;

    for name in all_names {
        let feat = features.get(&name).cloned();
        let routes = routes_by_verb.get(&name).cloned().unwrap_or_default();
        let matched = feat.is_some() && !routes.is_empty();
        if matched {
            matched_count += 1;
        } else if feat.is_some() {
            unrouted.push(name.clone());
        } else {
            undocumented.push(name.clone());
        }
        entries.push(ToolEntry {
            name,
            feature_desc: feat,
            routes,
            matched,
        });
    }

    let total_routes = routes_by_verb.values().map(Vec::len).sum();
    Ok(ToolsReport {
        total_features: features.len(),
        total_routes,
        matched_count,
        unrouted_features: unrouted,
        undocumented_routes: undocumented,
        entries,
    })
}

fn parse_features_markdown(raw: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        // Markdown table row: | `verb` | description |
        if trimmed.starts_with('|') && trimmed.ends_with('|') {
            let cols: Vec<&str> = trimmed
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .collect();
            if cols.len() >= 2 {
                let first = cols[0].trim_matches('`').trim();
                if first.is_empty()
                    || first.eq_ignore_ascii_case("feature")
                    || first.eq_ignore_ascii_case("verb")
                    || first.chars().all(|c| c == '-' || c == ':')
                {
                    continue;
                }
                let key = normalize_tool_key(first);
                if !key.is_empty() {
                    out.insert(key, cols[1].to_string());
                }
            }
            continue;
        }
        // Bullet row: - `verb`: description  OR  - **verb**: description
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            if let Some((lhs, rhs)) = rest.split_once(':') {
                let cleaned = lhs.trim().trim_matches('*').trim_matches('`').trim();
                let key = normalize_tool_key(cleaned);
                if !key.is_empty() {
                    out.insert(key, rhs.trim().to_string());
                }
            }
        }
    }
    out
}

fn extract_routes(val: &Value) -> Result<BTreeMap<String, Vec<String>>, String> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    match val {
        Value::Object(map) => {
            if let Some(Value::Array(arr)) = map.get("routes") {
                for item in arr {
                    insert_route_item(&mut out, item)?;
                }
            } else {
                for (k, v) in map {
                    let key = normalize_tool_key(k);
                    match v {
                        Value::Array(arr) => {
                            for s in arr {
                                if let Some(rs) = s.as_str() {
                                    out.entry(key.clone()).or_default().push(rs.to_string());
                                }
                            }
                        }
                        Value::String(s) => {
                            out.entry(key).or_default().push(s.clone());
                        }
                        Value::Object(_) => {
                            out.entry(key).or_default().push(k.clone());
                        }
                        _ => {}
                    }
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                insert_route_item(&mut out, item)?;
            }
        }
        _ => return Err("routes.json must be a JSON object or array".to_string()),
    }
    Ok(out)
}

fn insert_route_item(out: &mut BTreeMap<String, Vec<String>>, item: &Value) -> Result<(), String> {
    if let Some(s) = item.as_str() {
        let key = normalize_tool_key(s);
        if !key.is_empty() {
            out.entry(key).or_default().push(s.to_string());
        }
        return Ok(());
    }
    if let Some(obj) = item.as_object() {
        let route_str = obj
            .get("route")
            .or_else(|| obj.get("path"))
            .or_else(|| obj.get("verb"))
            .and_then(Value::as_str)
            .ok_or_else(|| "route object missing route/path/verb string".to_string())?;
        let verb = obj.get("verb").and_then(Value::as_str).unwrap_or(route_str);
        let key = normalize_tool_key(verb);
        if !key.is_empty() {
            out.entry(key).or_default().push(route_str.to_string());
        }
        return Ok(());
    }
    Err("invalid route entry in routes.json".to_string())
}

fn normalize_tool_key(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_start_matches("fleet ")
        .trim_start_matches("fab ")
        .trim_start_matches('/');
    trimmed
        .split(|c: char| c.is_whitespace() || c == '/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

// ---------------------------------------------------------------------------
// `learning` postmortem / error-tracking assessment bridge
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LearningAssessment {
    pub id: String,
    pub ts: u64,
    pub error_code: String,
    pub category: String,
    pub summary: String,
    pub root_cause: String,
    pub mitigation: String,
    pub resolved: bool,
}

#[derive(Debug, Clone)]
pub struct LearningBridge {
    dir: PathBuf,
}

impl LearningBridge {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn ledger_path(&self) -> PathBuf {
        self.dir.join("learning-assessments.jsonl")
    }

    pub fn record(&self, mut entry: LearningAssessment) -> Result<LearningAssessment, String> {
        fs::create_dir_all(&self.dir).map_err(|e| format!("mkdir learning dir: {e}"))?;
        if entry.id.is_empty() {
            let material = format!("{}:{}:{}", entry.ts, entry.error_code, entry.summary);
            entry.id = format!(
                "la_{}",
                &fleetd_infra::crypto::sha256_hex(material.as_bytes())[..12]
            );
        }
        let line =
            serde_json::to_string(&entry).map_err(|e| format!("serialize assessment: {e}"))?;
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = fleetd_infra::fs::open_no_follow(&self.ledger_path(), &mut opts, true)
            .map_err(|e| format!("open learning ledger: {e}"))?;
        if !f.metadata().map_err(|e| format!("stat learning ledger: {e}"))?.is_file() {
            return Err("open learning ledger: target is not a regular file".to_owned());
        }
        writeln!(f, "{line}").map_err(|e| format!("append learning ledger: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("sync learning ledger: {e}"))?;
        Ok(entry)
    }

    pub fn list(&self) -> Result<Vec<LearningAssessment>, String> {
        let path = self.ledger_path();
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&path).map_err(|e| format!("read learning ledger: {e}"))?;
        let mut out = Vec::new();
        for (idx, line) in raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let item: LearningAssessment = serde_json::from_str(trimmed)
                .map_err(|e| format!("corrupt learning ledger line {}: {e}", idx + 1))?;
            out.push(item);
        }
        Ok(out)
    }

    pub fn assess(&self) -> Result<Value, String> {
        let items = self.list()?;
        let mut by_code: BTreeMap<String, usize> = BTreeMap::new();
        let mut unresolved = 0usize;
        for item in &items {
            *by_code.entry(item.error_code.clone()).or_insert(0) += 1;
            if !item.resolved {
                unresolved += 1;
            }
        }
        let recurring: Vec<Value> = by_code
            .iter()
            .filter(|(_, count)| **count > 1)
            .map(|(code, count)| json!({"error_code": code, "occurrences": count}))
            .collect();
        Ok(json!({
            "total": items.len(),
            "unresolved": unresolved,
            "recurring": recurring,
            "by_error_code": by_code,
        }))
    }

    pub fn dispatch(&self, args: &[&str], now: u64) -> CommandResult {
        match args.first().copied().unwrap_or("assess") {
            "record" => {
                let error_code = arg_val(args, "--code").unwrap_or("E_UNKNOWN").to_string();
                let category = arg_val(args, "--category").unwrap_or("runtime").to_string();
                let summary = arg_val(args, "--summary").unwrap_or("").to_string();
                let root_cause = arg_val(args, "--root-cause").unwrap_or("").to_string();
                let mitigation = arg_val(args, "--mitigation").unwrap_or("").to_string();
                let resolved = args.contains(&"--resolved");
                let entry = LearningAssessment {
                    id: String::new(),
                    ts: now,
                    error_code,
                    category,
                    summary,
                    root_cause,
                    mitigation,
                    resolved,
                };
                match self.record(entry) {
                    Ok(saved) => {
                        CommandResult::ok_json(serde_json::to_value(saved).unwrap_or(Value::Null))
                    }
                    Err(e) => CommandResult::fail(1, e),
                }
            }
            "list" => match self.list() {
                Ok(items) => CommandResult::ok_json(json!({"assessments": items})),
                Err(e) => CommandResult::fail(1, e),
            },
            "assess" | "summary" => match self.assess() {
                Ok(val) => CommandResult::ok_json(val),
                Err(e) => CommandResult::fail(1, e),
            },
            other => CommandResult::fail(2, format!("unknown learning subcommand: {other}")),
        }
    }
}

pub(crate) fn arg_val<'a>(args: &[&'a str], flag: &str) -> Option<&'a str> {
    args.windows(2).find_map(|w| (w[0] == flag).then_some(w[1]))
}

#[cfg(test)]
mod persistence_audit11_teeth {
    use super::*;
    use std::os::unix::fs::symlink;

    fn scratch(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "audit11-actuators-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn atomic_write_cleans_up_temp_file_on_failed_rename() {
        let dir = scratch("tmp-leak");
        let target = dir.join("secret.bin");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("child"), b"x").unwrap();

        let err = atomic_write(&target, b"TOP-SECRET-VALUE", true);
        assert!(err.is_err(), "rename over non-empty directory must fail");

        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name() != "secret.bin")
            .collect();
        assert!(leftovers.is_empty(), "failed atomic_write must not leak secret temp files: {leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn learning_bridge_record_refuses_symlinked_ledger() {
        let dir = scratch("learning-symlink");
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"SENTINEL").unwrap();
        symlink(&victim, dir.join("learning-assessments.jsonl")).unwrap();

        let bridge = LearningBridge::new(&dir);
        let entry = LearningAssessment {
            id: String::new(),
            ts: 1,
            error_code: "E1".into(),
            category: "cat".into(),
            summary: "sum".into(),
            root_cause: "rc".into(),
            mitigation: "mit".into(),
            resolved: false,
        };
        assert!(bridge.record(entry).is_err(), "LearningBridge::record must refuse symlinked ledger");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "SENTINEL");
        let _ = fs::remove_dir_all(&dir);
    }
}
