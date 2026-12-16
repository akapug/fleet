//! The gate receipt mint: the process a `fab gate` job runs on a fabd node, ported whole from gen3
//! `fabd/gatereceipt.py` `mint` + `main` (the run driver gen5 had not ported; census row 35). bin/fab-gate-mint is this module's
//! `main`; the job's argv is `fab-gate-mint mint SPEC_JSON`, its cwd the job worktree.
//!
//! It reads the checkout's HEAD, tree and dirt, spawns the declared argv in the worktree with its whole output kept in
//! SPEC.out/gate-command-output.txt, reads the bracket again after, and writes one receipt row to SPEC.out/gate-receipts.jsonl,
//! beside the output and the job's home profile. The process that writes the receipt is the process that spawned the suite,
//! so its interpreter and host are this process's own. A failing leg's log (a leg manifest the run wrote names it) is copied,
//! bounded, to SPEC.out/legs/<run>/<leg>.log; while the command runs, a HEARTBEAT line goes to the job's own log each
//! heartbeat_s in which the output or a leg log grew; a leg silent and idle for legs.stall_s is ended (`watch_legs`).
//!
//! The row is gen 1's v4 grammar byte for byte (keys in gatereceipt.py's order, floats as Python's repr writes them, through
//! fleetd_infra::pyjson), so every ledger reader recomputes its id ([`crate::gate_reuse::receipt_id`]). The interpreter block names
//! this minter: `{"name": "fab-gate-mint", "version": <sha256 of its own image, 12 hex>, "language": "rust", "executable": <realpath>}`.
//!
//! A spec naming `shards` (a declaration's named shards, gate_shards.rs) adds the receipt's `shards` block and each shard's
//! leg exits inside the id. Keys require `reuse: true` and a readable runtime; with `only`, the command gets FAB_GATE_LEGS.
//!
//! Not ported, refused by name (exit 2, nothing runs): a spec naming a `shard` (gen3's sharded gate; no authored gate block
//! declares shards). Its standalone half stays: a job with a shard variable set in its environment and no shard spec refuses.
//! Deliberate departures, each safer than gen3: a spec that does not read (a missing key, an unknown protocol, an `out` that
//! leaves the worktree) refuses with exit 2 where gen3 died on a traceback (exit 1, read as FAILED); a stopped run's
//! leader is reaped during containment, so its process group can confirm empty (gen3 left it a zombie, which held the group
//! "alive" until the grace ran out).

use crate::gate::{self, Protocol, Verdict};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use fleetd_infra::fs::{open_no_follow, read_no_follow, read_no_follow_meta, read_regular};
use fleetd_infra::proc::{clock_ticks, signal_group, signal_pid as signal, uname, SIGKILL, SIGTERM};
use fleetd_infra::signals::CaughtStops;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// gen3 VERSION: the receipt grammar this mint writes.
pub const VERSION: i64 = 4;
pub const RECEIPTS: &str = "gate-receipts.jsonl";
pub const COMMAND_OUTPUT: &str = "gate-command-output.txt";
pub const HOME_PROFILE: &str = "home-profile.json";
/// Under SPEC.out: the copied leg logs, an artifact of every gate job, so a failed leg reads after the job room is reaped.
pub const LEGS_DIR: &str = "legs";
/// This minter's name in the receipt's interpreter block.
pub const MINTER: &str = "fab-gate-mint";
/// gen3 TEXT_CAP: one bounded printable line.
const TEXT_CAP: usize = 500;
const MACHINE_ID_PATHS: [&str; 2] = ["/etc/machine-id", "/var/lib/dbus/machine-id"];
/// The leftovers' wait after a cancel's TERM: the node KILLs the job within its cancel grace, so the leg copy goes first.
const STOPPED_GRACE_S: f64 = 1.0;
/// Where the node's runner puts the job's process snapshot when the silence watchdog stops it.
const SNAPSHOT_ARTIFACT: &str = ".fab-silent/process-snapshot.txt";
/// The line put where a leg log's middle was cut; a leg log is never cut without it.
fn cut_mark(cut: u64, whole: u64) -> String {
    format!("\n[fab-gate: {cut} of {whole} bytes cut here; the head and the tail are kept (gate.leg_log_bytes)]\n")
}
/// The line this process writes to the job's own log when the gate's output or a leg log grew since the last one: the
/// command writes to COMMAND_OUTPUT and its legs to their own logs, never to the job's log, which fabd's silence watchdog reads.
pub const HEARTBEAT: &str = "fab-gate[node]: heartbeat";
/// gate.heartbeat_s's catalog default, for a spec that names none.
const HEARTBEAT_DEFAULT_S: f64 = 300.0;
/// What a shard job's command reads to know its slice; a standalone gate never runs with one set.
const SHARD_ENV: [&str; 4] = ["FAB_GATE_SHARD", "FAB_GATE_SHARDS", "FAB_GATE_NONCE", "FAB_GATE_ATTEMPT"];
const NEEDS_ENV: &str = "FAB_GATE_NEEDS";
/// How many held module names a receipt keeps; the counts are always whole.
const UNRUN_KEEP: usize = 50;
const EXIT_WHERE: &str = "; the end of its stdout+stderr is kept in this receipt (stderr_tail; `gate.stderr_tail_bytes` bounds it)";

// ------------------------------------------------------------------------------------------------ the spec

/// gen3 `fabd/gate.py` `_submit_once`'s spec, read: what the job runs and how its receipt is bounded.
#[derive(Clone, Debug)]
pub struct Spec {
    pub argv: Vec<String>,
    pub protocol: Protocol,
    /// Written into the row as it came (its key order kept).
    pub suite_command: PyJson,
    pub label: PyJson,
    pub out: String,
    pub tail_bytes: usize,
    pub grace_s: f64,
    pub sweep: bool,
    pub heartbeat_s: f64,
    pub legs: Option<Legs>,
    pub unrun_needs: Vec<String>,
    pub shard: bool,
    /// spec["shards"]: the declaration's named shards and, for `fab gate`'s rerun of what is owed, the ones to run
    /// (gate_shards.rs). The receipt then carries each shard's legs, even when reuse was not requested.
    pub shard_plan: Option<ShardPlan>,
}

/// The named shards a run records, and the ones it was asked to run (`None`: the whole gate).
#[derive(Clone, Debug)]
pub struct ShardPlan {
    pub shards: Vec<crate::gate_shards::NamedShard>,
    pub only: Option<Vec<String>>,
    /// Permission to probe the runtime and key the shards, independent of recording legs.
    pub reuse: bool,
}

/// spec["legs"]: the leg manifests to read and the bounds on what is kept of them.
#[derive(Clone, Debug, Default)]
pub struct Legs {
    pub manifests: Vec<String>,
    pub leg_bytes: Option<i64>,
    pub total_bytes: Option<i64>,
    pub keep_all: bool,
    pub stall_s: f64,
    pub stall_poll_s: f64,
    pub stall_cpu_s: f64,
}

fn num(v: Option<&PyJson>) -> Option<f64> {
    match v? {
        PyJson::Int(s) => s.parse::<f64>().ok(),
        PyJson::Float(f) => Some(*f),
        PyJson::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }
}

/// Python's `spec.get(key) or default` for a number.
fn num_or(v: Option<&PyJson>, default: f64) -> f64 {
    num(v).filter(|n| *n != 0.0).unwrap_or(default)
}

fn strings(v: Option<&PyJson>) -> Option<Vec<String>> {
    match v? {
        PyJson::Array(items) => items.iter().map(|i| i.as_str().map(str::to_owned)).collect(),
        _ => None,
    }
}

impl Spec {
    /// The spec's JSON text, read; `Err` names what does not read (the caller refuses, nothing runs).
    pub fn parse(text: &str) -> Result<Spec, String> {
        let doc = pyjson::loads(text).ok_or("the spec is not JSON")?;
        if !matches!(doc, PyJson::Object(_)) {
            return Err("the spec is not a JSON object".into());
        }
        let argv = strings(doc.get("argv")).filter(|a| !a.is_empty()).ok_or("spec.argv is not a non-empty list of strings")?;
        let protocol = match doc.get("protocol").and_then(PyJson::as_str) {
            Some("exit") => Protocol::Exit,
            Some("unittest") => Protocol::Unittest,
            _ => return Err("spec.protocol is neither \"exit\" nor \"unittest\"".into()),
        };
        let suite_command = doc.get("suite_command").cloned().ok_or("spec.suite_command is missing")?;
        let out = doc.get("out").and_then(PyJson::as_str).ok_or("spec.out is not a string")?.to_owned();
        if out.is_empty() || out.starts_with('/') || out.split('/').any(|p| p == "..") {
            return Err(format!("spec.out {out:?} is not a path inside the worktree"));
        }
        let legs = match doc.get("legs") {
            Some(l @ PyJson::Object(_)) => {
                let stall_s = num_or(l.get("stall_s"), 0.0);
                Some(Legs {
                    manifests: match l.get("manifests") {
                        Some(PyJson::Array(items)) => items.iter().filter_map(PyJson::as_str).map(str::to_owned).collect(),
                        _ => Vec::new(),
                    },
                    leg_bytes: num(l.get("leg_bytes")).map(|n| n as i64),
                    total_bytes: num(l.get("total_bytes")).map(|n| n as i64),
                    keep_all: l.get("keep").and_then(PyJson::as_str) == Some("all"),
                    stall_s,
                    stall_poll_s: num_or(l.get("stall_poll_s"), stall_s),
                    stall_cpu_s: num_or(l.get("stall_cpu_s"), 0.0),
                })
            }
            _ => None,
        };
        let unrun_needs = match doc.get("unrun_needs") {
            None | Some(PyJson::Null) => Vec::new(),
            v => strings(v).ok_or("spec.unrun_needs is not a list of strings")?,
        };
        let shard_plan = match doc.get(crate::gate_shards::FIELD) {
            None | Some(PyJson::Null) => None,
            Some(plan) => {
                let plan = to_value(plan);
                let shards = crate::gate_shards::parse(plan.get("declared").unwrap_or(&Value::Null)).map_err(|why| format!("spec.shards.declared does not read: {why}"))?;
                let only = match plan.get("only") {
                    None | Some(Value::Null) => None,
                    Some(Value::Array(names)) if names.iter().all(|n| n.as_str().is_some_and(|n| shards.iter().any(|s| s.name == n))) => {
                        Some(names.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                    }
                    Some(other) => return Err(format!("spec.shards.only is {other}, not a list of declared shard names")),
                };
                let reuse = plan.get("reuse").and_then(Value::as_bool) == Some(true);
                Some(ShardPlan { shards, only, reuse })
            }
        };
        Ok(Spec {
            argv,
            protocol,
            suite_command,
            label: doc.get("label").cloned().unwrap_or(PyJson::Null),
            out,
            tail_bytes: num(doc.get("tail_bytes")).map_or(16384, |n| n.max(0.0) as usize),
            grace_s: num(doc.get("grace_s")).unwrap_or(5.0),
            sweep: doc.get("sweep").is_some_and(pyjson::truthy),
            heartbeat_s: num_or(doc.get("heartbeat_s"), HEARTBEAT_DEFAULT_S),
            legs,
            unrun_needs,
            shard: !matches!(doc.get("shard"), None | Some(PyJson::Null)),
            shard_plan,
        })
    }
}

/// gen3 `shard_env` for this port: a shard spec is refused by name, and a standalone gate with any shard variable set
/// refuses (a slice under a standalone receipt would read as the whole gate). -> the refusal, or None to run.
pub fn shard_refusal(spec: &Spec, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    if spec.shard {
        return Some("this gate job's spec names a shard: sharded gates are not ported to fab-gate-mint (refused by name); nothing ran".into());
    }
    let mut stray: Vec<&str> = SHARD_ENV.iter().copied().filter(|n| env(n).is_some()).collect();
    stray.sort_unstable();
    if env(NEEDS_ENV).is_some() {
        stray.push(NEEDS_ENV);
    }
    (!stray.is_empty()).then(|| {
        format!(
            "this standalone gate job has {} set and no shard spec: a shard's environment comes whole from `fab gate`'s shard spec, never inherited or partial; nothing ran",
            stray.join(", ")
        )
    })
}

// ------------------------------------------------------------------------------------------------ small Python spellings

/// Python's str.isspace for one character (str.split()'s separators).
fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// gen3 `text` (gen 1 `_failure_text`): one bounded printable line, its cut visible.
pub fn text(value: &str) -> String {
    let line = value.split(py_space).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
    if line.chars().count() <= TEXT_CAP {
        line
    } else {
        format!("{}...", line.chars().take(TEXT_CAP - 3).collect::<String>())
    }
}

/// An OSError's strerror: Rust's message without its " (os error N)".
fn strerror(e: &io::Error) -> String {
    let said = e.to_string();
    match said.rfind(" (os error ") {
        Some(at) => said[..at].to_owned(),
        None => said,
    }
}

/// Python's `"%s: %s" % (type(exc).__name__, exc)` for a failed spawn of `program`.
fn spawn_error(e: &io::Error, program: &str) -> String {
    let class = match e.kind() {
        io::ErrorKind::NotFound => "FileNotFoundError",
        io::ErrorKind::PermissionDenied => "PermissionError",
        _ => "OSError",
    };
    match e.raw_os_error() {
        Some(n) => format!("{class}: [Errno {n}] {}: {}", strerror(e), py_repr(program)),
        None => format!("{class}: {e}"),
    }
}

/// Python's repr of a plain string (its quote choice; the escapes a printable path never needs are not reproduced).
fn py_repr(s: &str) -> String {
    if s.contains('\'') && !s.contains('"') {
        format!("\"{s}\"")
    } else {
        format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

/// Python's str.splitlines boundaries.
fn splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if matches!(c, '\n' | '\r' | '\u{0b}' | '\u{0c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            out.push(&s[start..i]);
            let mut end = i + c.len_utf8();
            if c == '\r' {
                if let Some(&(j, '\n')) = chars.peek() {
                    chars.next();
                    end = j + 1;
                }
            }
            start = end;
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// gen3 `_LEG_WORD`: `[A-Za-z0-9][A-Za-z0-9._+-]{0,127}`.
fn leg_word(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'+' | b'-'))
}

fn mtime(m: &fs::Metadata) -> f64 {
    m.mtime() as f64 + m.mtime_nsec() as f64 / 1e9
}

fn epoch_now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// A row as the ledger's readers hold it (serde_json), for the id recompute.
fn to_value(v: &PyJson) -> Value {
    match v {
        PyJson::Null => Value::Null,
        PyJson::Bool(b) => Value::Bool(*b),
        PyJson::Int(s) => s
            .parse::<i64>()
            .map(Value::from)
            .or_else(|_| s.parse::<u64>().map(Value::from))
            .unwrap_or_else(|_| Value::String(s.clone())),
        PyJson::Float(f) => serde_json::Number::from_f64(*f).map_or(Value::Null, Value::Number),
        PyJson::Str(s) => Value::String(s.clone()),
        PyJson::Array(items) => Value::Array(items.iter().map(to_value).collect()),
        PyJson::Object(pairs) => Value::Object(pairs.iter().map(|(k, v)| (k.clone(), to_value(v))).collect()),
    }
}

/// gen 1 eventledger.encode: the exact bytes every writer of the ledger appends for `row`.
pub fn encode(row: &PyJson) -> Vec<u8> {
    let mut bytes = pyjson::dumps_utf8(row).into_bytes();
    bytes.push(b'\n');
    bytes
}

fn fits(row: &PyJson) -> bool {
    encode(row).len() <= gate::MAX_EVENT_BYTES
}

/// gen3 `receipt_id`, the one every reader recomputes.
pub fn receipt_id(row: &PyJson) -> Option<String> {
    crate::gate_reuse::receipt_id(&to_value(row))
}

// ------------------------------------------------------------------------------------------------ this process and its checkout

/// gen3 `interpreter`, for this minter: its name, its own image's sha256 (12 hex), its language and its real path.
pub fn interpreter() -> PyJson {
    let exe = std::env::current_exe().ok();
    let real = exe.as_deref().and_then(|p| fs::canonicalize(p).ok()).or(exe);
    // The version names the minter's image when it reads; it is outside the id, judges nothing, and an empty one says
    // unread (gen3's interpreter() never fails either).
    let version = match real.as_deref().map(read_regular) {
        Some(Ok(image)) => sha256_hex(&image)[..12].to_owned(),
        _ => String::new(), // fail-open-allow: an unread image is an empty version, outside the receipt id
    };
    PyJson::obj([
        ("name", PyJson::str(MINTER)),
        ("version", PyJson::Str(version)),
        ("language", PyJson::str("rust")),
        ("executable", PyJson::Str(real.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default())),
    ])
}

/// gen3 `host`: this machine, its machine id hashed (a receipt travels; a raw machine id there is a fingerprint).
pub fn host() -> PyJson {
    let (node, system, release) = uname().unwrap_or_default();
    let raw = MACHINE_ID_PATHS
        .iter()
        // fail-open-allow: gen3 host() reads each machine-id path in turn, an unreadable one skipped; none gives id ""
        .filter_map(|p| read_no_follow(Path::new(p), 4096, false).ok().map(|(b, _)| String::from_utf8_lossy(&b).into_owned()))
        .map(|s| s.trim().to_owned())
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    let id = if raw.is_empty() { String::new() } else { sha256_hex(raw.as_bytes())[..16].to_owned() };
    PyJson::obj([
        ("node", PyJson::Str(text(&node))),
        ("system", PyJson::Str(text(&system))),
        ("release", PyJson::Str(text(&release))),
        ("id", PyJson::Str(id)),
    ])
}

fn git(repo: &Path, args: &[&str]) -> (i32, String) {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args(args).stdin(Stdio::null());
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    let ceiling = repo.parent().unwrap_or(repo);
    cmd.env("GIT_CEILING_DIRECTORIES", ceiling);
    match cmd.output() {
        Ok(out) => (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).trim().to_owned()),
        Err(_) => (-1, String::new()),
    }
}

/// gen3 `tree_state`: (head, tree, dirty) of the checkout; dirty when git cannot say (an unreadable tree never mints a
/// clean one). `own` is the directory this process writes the receipt into, which is never the suite's change.
pub fn tree_state(repo: &Path, own: &str) -> (Option<String>, Option<String>, bool) {
    let (rc, head) = git(repo, &["rev-parse", "--verify", "HEAD^{commit}"]);
    let (rc2, tree) = git(repo, &["rev-parse", "HEAD^{tree}"]);
    if rc != 0 || rc2 != 0 || head.is_empty() || tree.is_empty() {
        return (None, None, true);
    }
    let exclude = format!(":(exclude){own}");
    let (rc, status) = git(repo, &["status", "--porcelain", "--", ".", &exclude]);
    if rc != 0 || !status.is_empty() {
        let lines: Vec<&str> = splitlines(&status).into_iter().take(20).collect();
        eprintln!("fab-gate[node]: {} is dirty (git status rc {rc}): {}", repo.display(), lines.join("; "));
    }
    (Some(head.to_lowercase()), Some(tree.to_lowercase()), rc != 0 || !status.is_empty())
}

// ------------------------------------------------------------------------------------------------ verdicts

/// What the run's output and exit say, before the bracket is judged.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    pub status: String,
    pub ran: Option<u64>,
    pub skipped: Option<u64>,
    pub detail: String,
    pub elapsed: Option<f64>,
    pub failures: Vec<gate::UnittestFailure>,
    pub failures_unreadable: bool,
}

/// gen3 `exit_result`: the exit status is the verdict, and no count is claimed.
pub fn exit_result(rc: Option<i32>, name: &str, where_: &str) -> Outcome {
    let (status, detail) = match rc {
        None => ("UNKNOWN", format!("{name} never exited; the declared command's exit status is its verdict and there is none{where_}")),
        Some(rc) => (
            if rc == 0 { "OK" } else { "FAILED" },
            format!("{name} exited {rc}; the declared `exit` protocol reads that status as the verdict and counts no tests{where_}"),
        ),
    };
    Outcome {
        status: status.into(),
        ran: None,
        skipped: None,
        detail,
        elapsed: None,
        failures: Vec::new(),
        failures_unreadable: true,
    }
}

/// gen3 `unittest_result` over gate.rs's parser, each failure's words bounded as gen3 bounds them.
pub fn unittest_result(out: &str) -> Outcome {
    let parsed = gate::parse_unittest_output(out);
    Outcome {
        status: match parsed.verdict {
            Verdict::Passed => "OK",
            Verdict::Failed => "FAILED",
            Verdict::Unknown(_) => "UNKNOWN",
        }
        .into(),
        ran: parsed.ran,
        skipped: parsed.skipped,
        detail: parsed.detail,
        elapsed: parsed.elapsed,
        failures: parsed
            .failures
            .into_iter()
            .map(|f| gate::UnittestFailure { kind: f.kind, test: text(&f.test), traceback: text(&f.traceback) })
            .collect(),
        failures_unreadable: parsed.failures_unreadable,
    }
}

/// The receipt's verdict under the unittest protocol (gen3 `mint`): the footer, checked against the runner's exit.
fn unittest_verdict(whole: &str, rc: Option<i32>) -> Outcome {
    let mut result = unittest_result(whole);
    match rc {
        None => {
            result.status = "UNKNOWN".into();
            result.detail = "the runner never exited".into();
            result.failures_unreadable = true;
        }
        Some(rc) if (result.status == "OK" && rc != 0) || (result.status == "FAILED" && rc == 0) => {
            let more = if result.detail.is_empty() { String::new() } else { format!("; {}", result.detail) };
            result.detail = format!("the summary says {} and the runner exited {rc} — two sources disagree{more}", result.status);
            result.status = "UNKNOWN".into();
            result.failures_unreadable = true;
        }
        Some(_) => {}
    }
    if result.status == "UNKNOWN" && result.detail.is_empty() {
        let rc = rc.map_or_else(|| "None".to_owned(), |r| r.to_string());
        result.detail = format!("no verdict: the run printed no readable summary; the runner exited {rc}");
    }
    result
}

// ------------------------------------------------------------------------------------------------ the output's end

/// gen3 `tail_end`: the largest end of the output (`last`, its final bytes, of `size` in all) that keeps `row`
/// appendable under the ledger's event cap, halved until one fits. Diagnostic only and outside the id.
pub fn tail_end(last: &[u8], size: u64, row: &PyJson, cap: usize, source: Option<&str>) -> Option<(String, PyJson)> {
    let blank = last.iter().all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c));
    if blank && size <= last.len() as u64 {
        return None;
    }
    let mut keep = (size.min(cap as u64)) as usize;
    while keep > 0 {
        let slice = &last[last.len().saturating_sub(keep)..];
        let kept: String = slice.utf8_chunks().map(|c| c.valid()).collect();
        if !kept.is_empty() {
            let truncated = (keep as u64) < size;
            if truncated && keep < gate::TAIL_FLOOR {
                return None;
            }
            let mut meta = PyJson::obj([("total_bytes", PyJson::Int(size.to_string())), ("truncated", PyJson::Bool(truncated))]);
            if let Some(source) = source {
                meta.set("source", PyJson::str(source));
            }
            let mut with = row.clone();
            with.set("stderr_tail", PyJson::Str(kept.clone()));
            with.set("stderr_tail_meta", meta.clone());
            if fits(&with) {
                return Some((kept, meta));
            }
        }
        keep /= 2;
    }
    None
}

/// gen3 `read_end`: the last `cap` bytes of the file and its size, read by a seek, never whole; an unread file is an error.
fn read_end(path: &Path, cap: usize) -> io::Result<(Vec<u8>, u64)> {
    read_no_follow_meta(path, cap as u64, true).map(|(bytes, _, meta)| (bytes, meta.len()))
}

// ------------------------------------------------------------------------------------------------ leg manifests and logs

/// fnmatch for one name: `*`, `?`, `[seq]` and `[!seq]` (a `[` with no closing `]` is itself).
fn fnmatch(pat: &[char], name: &[char]) -> bool {
    match pat.first() {
        None => name.is_empty(),
        Some('*') => (0..=name.len()).any(|i| fnmatch(&pat[1..], &name[i..])),
        Some('?') => !name.is_empty() && fnmatch(&pat[1..], &name[1..]),
        Some('[') => {
            let mut j = 1;
            if pat.get(j) == Some(&'!') {
                j += 1;
            }
            if pat.get(j) == Some(&']') {
                j += 1;
            }
            while j < pat.len() && pat[j] != ']' {
                j += 1;
            }
            if j >= pat.len() {
                return name.first() == Some(&'[') && fnmatch(&pat[1..], &name[1..]);
            }
            let Some(&c) = name.first() else { return false };
            let (negate, body) = match pat[1..j].split_first() {
                Some(('!', rest)) => (true, rest),
                _ => (false, &pat[1..j]),
            };
            let mut hit = false;
            let mut k = 0;
            while k < body.len() {
                if k + 2 < body.len() && body[k + 1] == '-' {
                    hit |= body[k] <= c && c <= body[k + 2];
                    k += 3;
                } else {
                    hit |= body[k] == c;
                    k += 1;
                }
            }
            hit != negate && fnmatch(&pat[j + 1..], &name[1..])
        }
        Some(&p) => name.first() == Some(&p) && fnmatch(&pat[1..], &name[1..]),
    }
}

fn magic(part: &str) -> bool {
    part.contains(['*', '?', '['])
}

/// Python's glob.glob of `pattern` under the literal directory `base` (not recursive; a hidden name only for a
/// component that starts with a dot).
fn glob(base: &Path, pattern: &str) -> Vec<PathBuf> {
    let parts: Vec<&str> = pattern.split('/').filter(|p| !p.is_empty()).collect();
    let mut found = vec![base.to_path_buf()];
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        let mut next = Vec::new();
        for dir in &found {
            if !magic(part) {
                let path = dir.join(part);
                if (last && fs::symlink_metadata(&path).is_ok()) || (!last && path.is_dir()) {
                    next.push(path);
                }
                continue;
            }
            let Ok(entries) = fs::read_dir(dir) else { continue };
            let pat: Vec<char> = part.chars().collect();
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') && !part.starts_with('.') {
                    continue;
                }
                if !fnmatch(&pat, &name.chars().collect::<Vec<_>>()) {
                    continue;
                }
                let path = entry.path();
                if last || path.is_dir() {
                    next.push(path);
                }
            }
        }
        found = next;
    }
    if parts.is_empty() {
        return Vec::new();
    }
    found
}

fn safe_pattern(p: &str) -> bool {
    !p.is_empty() && !p.starts_with('/') && !p.split('/').any(|c| c == "..")
}

/// A leg's exit as its manifest row says it: a code, unreadable (counts as failing), or still running (no row).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegRc {
    Code(i64),
    Unread,
    Running,
}

/// gen3 `leg_manifests`: each leg manifest the run wrote (a file matching one of `patterns` changed at or after `since`), its
/// legs in the order they first ran, a name once, its first non-zero rc kept.
pub fn leg_manifests(repo: &Path, patterns: &[String], since: f64) -> Vec<(PathBuf, Vec<(String, LegRc)>)> {
    let mut found: Vec<(PathBuf, Vec<(String, LegRc)>)> = Vec::new();
    for pattern in patterns.iter().filter(|p| safe_pattern(p)) {
        let mut paths = glob(repo, pattern);
        paths.sort_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
        for path in paths {
            let Ok(info) = fs::symlink_metadata(&path) else { continue };
            if !info.file_type().is_file() || mtime(&info) < since || found.iter().any(|(p, _)| *p == path) {
                continue;
            }
            // fail-open-allow: gen3 leg_manifests skips a manifest that does not read (OSError: continue); it only names legs
            let Ok(raw) = read_regular(&path) else { continue };
            let body = String::from_utf8_lossy(&raw);
            let mut legs: Vec<(String, LegRc)> = Vec::new();
            for line in splitlines(&body) {
                let cells: Vec<&str> = line.split('\t').collect();
                if cells.len() < 2 || !leg_word(cells[0]) {
                    continue;
                }
                let cell = cells[1].trim_matches(py_space);
                let digits = cell.strip_prefix('-').unwrap_or(cell);
                let rc = if !digits.is_empty() && digits.len() <= 9 && digits.bytes().all(|b| b.is_ascii_digit()) {
                    cell.parse().map_or(LegRc::Unread, LegRc::Code)
                } else {
                    LegRc::Unread
                };
                match legs.iter_mut().find(|(n, _)| n == cells[0]) {
                    Some(slot) if slot.1 == LegRc::Code(0) => slot.1 = rc,
                    Some(_) => {}
                    None => legs.push((cells[0].to_owned(), rc)),
                }
            }
            found.push((path, legs));
        }
    }
    found
}

/// gen3 `running_legs`: the legs a stopped run left with no manifest row (each `<name>.log` beside the manifest no row
/// names), the most recently written first.
pub fn running_legs(manifest: &Path, legs: &[(String, LegRc)]) -> Vec<String> {
    let Some(dir) = manifest.parent() else { return Vec::new() };
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut found: Vec<(f64, String)> = Vec::new();
    for entry in entries.flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        let Some(name) = file.strip_suffix(".log") else { continue };
        if !leg_word(name) || legs.iter().any(|(n, _)| n == name) {
            continue;
        }
        if let Ok(info) = fs::symlink_metadata(entry.path()) {
            if info.file_type().is_file() {
                found.push((mtime(&info), name.to_owned()));
            }
        }
    }
    found.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    found.into_iter().map(|(_, n)| n).collect()
}

/// gen3 `cut_middle`: the file's bytes bounded by `cap`: whole when they fit, else the head and the tail with the cut mark
/// between, at most `cap` in all. None when `cap` cannot hold the mark.
fn cut_middle(file: &File, size: u64, cap: i64) -> io::Result<Option<(Vec<u8>, bool)>> {
    let read = |len: u64, at: u64| -> io::Result<Vec<u8>> {
        let mut buf = vec![0; len as usize];
        let mut got = 0;
        while got < buf.len() {
            let n = file.read_at(&mut buf[got..], at + got as u64)?;
            if n == 0 {
                break;
            }
            got += n;
        }
        buf.truncate(got);
        Ok(buf)
    };
    if size as i64 <= cap {
        return Ok(Some((read(size, 0)?, false)));
    }
    let room = cap - cut_mark(size, size).len() as i64;
    if room <= 0 {
        return Ok(None);
    }
    let room = room as u64;
    let head = room / 2;
    let tail = room - head;
    let mut body = read(head, 0)?;
    body.extend_from_slice(cut_mark(size - room, size).as_bytes());
    body.extend(read(tail, size - tail)?);
    Ok(Some((body, true)))
}

/// gen3 `keep_legs`: copy each failing leg's log (each passing one's too under keep "all") into SPEC.out/legs/, each bounded by
/// leg_bytes and all together by total_bytes, failing legs first; a `stopped` run keeps each leg still running too. -> the lines
/// naming where each log now is; empty when no leg failed. `Err` is gen3's exception, named in the output.
pub fn keep_legs(repo: &Path, out_dir: &Path, spec: &Spec, since: f64, stopped: bool, stalls: &BTreeMap<String, String>) -> Result<Vec<String>, String> {
    let Some(want) = &spec.legs else { return Ok(Vec::new()) };
    let legs_dir = out_dir.join(LEGS_DIR);
    let where_ = format!("{}/{LEGS_DIR}", spec.out);
    let mut picked: Vec<(bool, String, String, LegRc, PathBuf)> = Vec::new();
    for (index, (manifest, legs)) in leg_manifests(repo, &want.manifests, since).into_iter().enumerate() {
        let dir = manifest.parent().map(Path::to_path_buf).unwrap_or_default();
        let run = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let run = if leg_word(&run) { run } else { format!("run-{index}") };
        for (name, rc) in &legs {
            picked.push((*rc == LegRc::Code(0), run.clone(), name.clone(), *rc, dir.join(format!("{name}.log"))));
        }
        if stopped {
            for name in running_legs(&manifest, &legs) {
                let log = dir.join(format!("{name}.log"));
                picked.push((false, run.clone(), name, LegRc::Running, log));
            }
        }
    }
    if picked.iter().all(|p| p.0) {
        return Ok(Vec::new());
    }
    let total = want.total_bytes.ok_or("KeyError: 'total_bytes'")?;
    let leg_bytes = want.leg_bytes.ok_or("KeyError: 'leg_bytes'")?;
    let mut lines = Vec::new();
    let mut left = total;
    picked.sort_by_key(|p| p.0);
    for (passed, run, name, rc, source) in picked {
        if passed && !want.keep_all {
            continue;
        }
        let state = match rc {
            _ if passed => "passed".to_owned(),
            LegRc::Running => "was still running when the gate was stopped".to_owned(),
            LegRc::Unread => "exited ?".to_owned(),
            LegRc::Code(n) => format!("exited {n}"),
        };
        let mut said = format!("fab-gate[node]: leg {name} {state}");
        if let Some(why) = stalls.get(&name) {
            said.push_str(&format!(" (fab ended it: {why})"));
        }
        let shown = source.strip_prefix(repo).map_or_else(|_| source.display().to_string(), |p| p.display().to_string());
        let file = match open_no_follow(&source, OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(e) => {
                lines.push(format!("{said}; its log {shown} was not kept ({})", strerror(&e)));
                continue;
            }
        };
        let info = file.metadata().map_err(|e| format!("OSError: {e}"))?;
        if !info.file_type().is_file() {
            lines.push(format!("{said}; its log {shown} was not kept (not a regular file)"));
            continue;
        }
        let Some((body, cut)) = cut_middle(&file, info.len(), leg_bytes.min(left)).map_err(|e| format!("OSError: {e}"))? else {
            lines.push(format!(
                "{said}; its log {shown} ({} bytes) was not kept: gate.leg_logs_total_bytes ({total}) is spent",
                info.len()
            ));
            continue;
        };
        let dir = legs_dir.join(&run);
        fs::create_dir_all(&dir).map_err(|e| format!("OSError: {e}"))?;
        fs::write(dir.join(format!("{name}.log")), &body).map_err(|e| format!("OSError: {e}"))?;
        left -= body.len() as i64;
        let kept = if cut {
            format!("{} of {} bytes: its middle cut, the head and the tail kept", body.len(), info.len())
        } else {
            format!("whole, {} bytes", info.len())
        };
        lines.push(format!("{said}; its log is the job artifact {where_}/{run}/{name}.log ({kept})"));
    }
    Ok(lines)
}

/// gen3 `written`: (bytes of the command's output, bytes of every leg log this run wrote).
fn written(repo: &Path, output: &Path, patterns: &[String], since: f64) -> (u64, u64) {
    let mut legs = 0;
    let mut seen = BTreeSet::new();
    for pattern in patterns.iter().filter(|p| safe_pattern(p)) {
        let dir = pattern.rsplit_once('/').map_or("", |(d, _)| d);
        let logs = if dir.is_empty() { "*.log".to_owned() } else { format!("{dir}/*.log") };
        for path in glob(repo, &logs) {
            let stem = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if leg_word(stem.strip_suffix(".log").unwrap_or("")) && seen.insert(path.clone()) {
                if let Ok(info) = fs::symlink_metadata(&path) {
                    if info.file_type().is_file() && mtime(&info) >= since {
                        legs += info.len();
                    }
                }
            }
        }
    }
    (fs::metadata(output).map_or(0, |m| m.len()), legs)
}

// ------------------------------------------------------------------------------------------------ processes

/// One process as /proc shows it: (ppid, CPU ticks with its reaped children's, start time, (dev, ino) of its fd 1 and 2).
type ProcRow = (i32, u64, u64, Vec<(u64, u64)>);

fn stat_cells(pid: i32) -> Option<Vec<String>> {
    // fail-open-allow: a process gone between the listing and the read is no row (gen3 _proc_table); /proc states no size
    let (raw, _) = read_no_follow(Path::new(&format!("/proc/{pid}/stat")), 4096, false).ok()?;
    let raw = String::from_utf8_lossy(&raw);
    Some(raw.rsplit_once(')')?.1.split_whitespace().map(str::to_owned).collect())
}

/// gen3 `_proc_table`.
fn proc_table() -> HashMap<i32, ProcRow> {
    let mut table = HashMap::new();
    let Ok(entries) = fs::read_dir("/proc") else { return table };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else { continue };
        let Some(cells) = stat_cells(pid) else { continue };
        let int = |i: usize| cells.get(i).and_then(|c| c.parse::<i64>().ok());
        let (Some(ppid), Some(start)) = (int(1), int(19)) else { continue };
        let Some(ticks) = [11, 12, 13, 14].iter().map(|i| int(*i)).sum::<Option<i64>>() else { continue };
        let outs = [1, 2]
            .iter()
            .filter_map(|fd| fs::metadata(format!("/proc/{pid}/fd/{fd}")).ok())
            .map(|m| (m.dev(), m.ino()))
            .collect();
        table.insert(pid, (ppid as i32, ticks.max(0) as u64, start.max(0) as u64, outs));
    }
    table
}

/// gen3 `_opens`: whether `pid` holds the file `ident` open on any descriptor.
fn opens(pid: i32, ident: (u64, u64)) -> bool {
    let Ok(fds) = fs::read_dir(format!("/proc/{pid}/fd")) else { return false };
    fds.flatten().any(|fd| fs::metadata(fd.path()).is_ok_and(|m| (m.dev(), m.ino()) == ident))
}

/// gen3 `leg_tree`: the pids of a running leg (each process whose stdout or stderr is the leg's log, and every process under
/// one); a holder of the gate command's own output is the runner, never the leg.
fn leg_tree(table: &HashMap<i32, ProcRow>, log: (u64, u64), runner_output: Option<(u64, u64)>) -> BTreeSet<i32> {
    let mut tree: BTreeSet<i32> = table
        .iter()
        .filter(|(_, row)| row.3.contains(&log))
        .map(|(pid, _)| *pid)
        .filter(|pid| runner_output.is_none_or(|r| !opens(*pid, r)))
        .collect();
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for (pid, row) in table {
        children.entry(row.0).or_default().push(*pid);
    }
    let mut todo: Vec<i32> = tree.iter().copied().collect();
    while let Some(pid) = todo.pop() {
        for child in children.get(&pid).into_iter().flatten() {
            if tree.insert(*child) {
                todo.push(*child);
            }
        }
    }
    tree
}

/// gen3 `stalled`: one look at a running leg against the look that last saw it progress. -> True once neither its log grew
/// nor its tree burned `busy_ticks` for `limit_s`. A tree whose CPU went down lost a process, which is progress too.
pub fn stalled(seen: &mut HashMap<PathBuf, (u64, u64, f64)>, key: &Path, size: u64, ticks: u64, moment: f64, limit_s: f64, busy_ticks: f64) -> bool {
    match seen.get(key) {
        Some(&(last_size, last_ticks, at)) if last_size == size && ticks >= last_ticks && ((ticks - last_ticks) as f64) < busy_ticks => {
            moment - at >= limit_s
        }
        _ => {
            seen.insert(key.to_path_buf(), (size, ticks, moment));
            false
        }
    }
}

/// gen3 `_end_tree`: TERM each of `pids` still the process `table` read, then KILL what is left past `grace_s`.
fn end_tree(table: &HashMap<i32, ProcRow>, pids: &BTreeSet<i32>, grace_s: f64) {
    let alive = || -> Vec<i32> {
        pids.iter()
            .copied()
            .filter(|pid| {
                stat_cells(*pid).is_some_and(|c| {
                    c.get(19).and_then(|s| s.parse::<u64>().ok()) == table.get(pid).map(|r| r.2) && c.first().map(String::as_str) != Some("Z")
                })
            })
            .collect()
    };
    for sig in [SIGTERM, SIGKILL] {
        for pid in alive() {
            signal(pid, sig);
        }
        let deadline = Instant::now() + fleetd_infra::time::safe_duration_secs(grace_s.max(0.0));
        while Instant::now() < deadline && !alive().is_empty() {
            std::thread::sleep(Duration::from_millis(50));
        }
        if alive().is_empty() {
            return;
        }
    }
}

/// gen3 `stall_reason`.
pub fn stall_reason(limit_s: f64) -> String {
    format!("no output and no CPU progress in its process tree for {}s (gate.leg_stall_s): stalled", limit_s as i64)
}


/// gen3 `watch_legs`: until `stop` hangs up, each legs.stall_poll_s, every leg a manifest names as running whose log has not
/// grown and whose process tree burned under legs.stall_cpu_s for legs.stall_s is stalled: a line naming it goes to its own log
/// and the job's, its tree is TERMed then KILLed past spec.grace_s, and `stalls` keeps the reason for the receipt.
fn watch_legs(stop: mpsc::Receiver<()>, repo: PathBuf, spec: Spec, since: f64, stalls: Arc<Mutex<BTreeMap<String, String>>>, runner_output: PathBuf) {
    let Some(want) = spec.legs.clone() else { return };
    let limit = want.stall_s;
    if limit == 0.0 {
        return;
    }
    // gen3 os.sysconf("SC_CLK_TCK"); Linux's USER_HZ is 100 wherever the call does not answer.
    let busy = want.stall_cpu_s * clock_ticks().unwrap_or(100) as f64;
    let every = fleetd_infra::time::safe_duration_secs(want.stall_poll_s.max(0.001));
    let grace = if spec.grace_s > 0.0 { spec.grace_s } else { 0.0 };
    let began = Instant::now();
    let mut seen: HashMap<PathBuf, (u64, u64, f64)> = HashMap::new();
    let mut ended: BTreeSet<PathBuf> = BTreeSet::new();
    while let Err(RecvTimeoutError::Timeout) = stop.recv_timeout(every) {
        let mut running = Vec::new();
        for (manifest, legs) in leg_manifests(&repo, &want.manifests, since) {
            for name in running_legs(&manifest, &legs) {
                let path = manifest.parent().unwrap_or(Path::new("")).join(format!("{name}.log"));
                if let Ok(info) = fs::symlink_metadata(&path) {
                    if info.file_type().is_file() && !ended.contains(&path) {
                        running.push((name, path, info));
                    }
                }
            }
        }
        if running.is_empty() {
            continue;
        }
        let table = proc_table();
        let moment = began.elapsed().as_secs_f64();
        let runner = fs::metadata(&runner_output).ok().map(|m| (m.dev(), m.ino()));
        for (name, path, info) in running {
            let tree = leg_tree(&table, (info.dev(), info.ino()), runner);
            if tree.is_empty() {
                seen.remove(&path);
                continue;
            }
            let ticks = tree.iter().filter_map(|p| table.get(p)).map(|r| r.1).sum();
            if !stalled(&mut seen, &path, info.len(), ticks, moment, limit, busy) {
                continue;
            }
            ended.insert(path.clone());
            let line = format!("fab-gate[node]: leg {name} {}; fab ended its {} process(es)", stall_reason(limit), tree.len());
            stalls.lock().unwrap_or_else(|e| e.into_inner()).insert(name.clone(), stall_reason(limit));
            let mut opts = OpenOptions::new();
            opts.append(true);
            // A courtesy copy in the leg's own log; the job's log and the receipt carry the line whatever this write does.
            if let Ok(mut f) = open_no_follow(&path, &mut opts, true) {
                let _ = write!(f, "\n{line}\n");
            }
            eprintln!("{line}");
            end_tree(&table, &tree, grace);
        }
    }
}

/// gen3 `beat`: until `stop` hangs up, each `every`, a HEARTBEAT line when what `measure` returns changed since the last look.
pub fn beat(stop: &mpsc::Receiver<()>, every: Duration, measure: &dyn Fn() -> (u64, u64), say: &mut dyn FnMut(String), began: Instant) {
    let mut last = measure();
    while let Err(RecvTimeoutError::Timeout) = stop.recv_timeout(every) {
        let now = measure();
        if now != last {
            say(format!(
                "{HEARTBEAT} {}s in: output {:+} bytes ({} in all), leg logs {:+} bytes ({} in all)",
                began.elapsed().as_secs(),
                now.0 as i64 - last.0 as i64,
                now.0,
                now.1 as i64 - last.1 as i64,
                now.1
            ));
        }
        last = now;
    }
}

/// This process's cgroup v2 directory, or None.
fn own_cgroup() -> Option<PathBuf> {
    // fail-open-allow: no readable cgroup is no cgroup sweep; containment then confirms only by the process group (gen3 _cgroup)
    let (raw, _) = read_no_follow(Path::new("/proc/self/cgroup"), 65536, false).ok()?;
    let raw = String::from_utf8_lossy(&raw);
    let line = raw.lines().find(|l| l.starts_with("0::"))?;
    let path = PathBuf::from(format!("/sys/fs/cgroup{}", line[3..].trim()));
    path.join("cgroup.procs").is_file().then_some(path)
}

fn ancestors() -> BTreeSet<i32> {
    let mut pid = std::process::id() as i32;
    let mut pids = BTreeSet::from([pid]);
    while pid > 1 {
        match stat_cells(pid).and_then(|c| c.get(1).and_then(|p| p.parse::<i32>().ok())) {
            Some(parent) => {
                pid = parent;
                pids.insert(pid);
            }
            None => break,
        }
    }
    pids
}

/// The cgroup's processes that are not `mine`; 0 (a member this pid namespace cannot see) is never a pid to signal.
fn strays(cgroup: &Path, mine: &BTreeSet<i32>) -> Option<Vec<i32>> {
    // fail-open-allow: an unread member list is None, which never confirms the cgroup empty (gen3 _strays)
    let (raw, _) = read_no_follow(&cgroup.join("cgroup.procs"), 1 << 20, false).ok()?;
    let raw = String::from_utf8_lossy(&raw);
    raw.split_whitespace().map(|p| p.parse::<i32>().ok()).collect::<Option<Vec<_>>>().map(|all| {
        all.into_iter().filter(|p| *p > 0 && !mine.contains(p)).collect()
    })
}

/// gen3 `contain`: the suite's leftovers stopped, and how that was confirmed: every process of this job's own cgroup but this one
/// and its ancestors, TERMed then KILLed past `grace_s`, re-read empty is `native-cgroup`; else the suite's process group gone is
/// `posix-group`. None when neither confirms. `reap` collects the leader once it exits (a zombie still answers its group).
fn contain(pgid: i32, grace_s: f64, sweep: bool, reap: &mut dyn FnMut()) -> Option<PyJson> {
    let cgroup = if sweep { own_cgroup() } else { None };
    let mine = ancestors();
    for sig in [SIGTERM, SIGKILL] {
        signal_group(pgid, sig);
        if let Some(cg) = &cgroup {
            for pid in strays(cg, &mine).unwrap_or_default() {
                signal(pid, sig);
            }
        }
        let deadline = Instant::now() + fleetd_infra::time::safe_duration_secs(grace_s.max(0.0));
        while Instant::now() < deadline {
            reap();
            let left = cgroup.as_ref().and_then(|cg| strays(cg, &mine));
            let group = signal_group(pgid, 0);
            if !group && (cgroup.is_none() || left.as_deref() == Some(&[][..])) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    reap();
    let block = |mode: &str, scope: &str| {
        PyJson::obj([("v", PyJson::int(1)), ("mode", PyJson::str(mode)), ("scope", PyJson::str(scope)), ("cleanup", PyJson::str("confirmed"))])
    };
    if let Some(cg) = &cgroup {
        if strays(cg, &mine).as_deref() == Some(&[][..]) {
            return Some(block("native-cgroup", "descendant-tree"));
        }
    }
    (!signal_group(pgid, 0)).then(|| block("posix-group", "process-group"))
}

// ------------------------------------------------------------------------------------------------ held-back modules

/// gen3 `UNRUN_LINE` over one line: (module, tests held back).
fn unrun_line(line: &str) -> Option<(String, i64)> {
    let rest = line.strip_prefix("UNRUN: ")?;
    let end = rest.find(py_space).filter(|e| *e > 0)?;
    let (module, rest) = rest.split_at(end);
    let rest = rest.strip_prefix(" declares FAB_NEEDS ")?;
    // (\S+), : a run of non-space ending at a ", ".
    let word_end = rest.find(py_space).unwrap_or(rest.len());
    let word = &rest[..word_end];
    if word.len() < 2 || !word.ends_with(',') || !rest[word_end..].starts_with(' ') {
        return None;
    }
    let rest = &rest[word_end + 1..];
    for (at, _) in rest.match_indices('(') {
        let after = &rest[at + 1..];
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() {
            continue;
        }
        let tail = &after[digits.len()..];
        if tail.starts_with(" tests held back)") || tail.starts_with(" test held back)") {
            return digits.parse().ok().map(|n| (module.to_owned(), n));
        }
    }
    None
}

/// gen3 `unrun_block`: the receipt's `unrun` block for a run whose caller was refused spec.unrun_needs, counted from the
/// guard's own lines in the output. None when no need was refused.
pub fn unrun_block(spec: &Spec, output: &str) -> Option<gate::Unrun> {
    if spec.unrun_needs.is_empty() {
        return None;
    }
    let mut held: BTreeMap<String, i64> = BTreeMap::new();
    for line in output.split('\n') {
        if let Some((module, n)) = unrun_line(line) {
            held.insert(module, n);
        }
    }
    let mut needs = spec.unrun_needs.clone();
    needs.sort();
    Some(gate::Unrun {
        needs,
        modules: held.len() as i64,
        tests: held.values().sum(),
        held: held.keys().take(UNRUN_KEEP).cloned().collect(),
    })
}

fn unrun_json(block: &gate::Unrun) -> PyJson {
    let words = |v: &[String]| PyJson::Array(v.iter().map(|s| PyJson::str(s)).collect());
    PyJson::obj([
        ("v", PyJson::int(1)),
        ("needs", words(&block.needs)),
        ("modules", PyJson::int(block.modules)),
        ("tests", PyJson::int(block.tests)),
        ("held", words(&block.held)),
    ])
}

// ------------------------------------------------------------------------------------------------ the row

/// Everything a receipt row is made of, measured by `mint` (or read back from a gen3 row by the teeth).
#[derive(Clone, Debug)]
pub struct Facts {
    pub ts: String,
    pub repo_id: String,
    pub before: (Option<String>, Option<String>, bool),
    pub after: (Option<String>, Option<String>, bool),
    pub interpreter: PyJson,
    pub host: PyJson,
    pub argv: Vec<String>,
    pub label: PyJson,
    pub rc: Option<i32>,
    pub wall: f64,
    pub containment: Option<PyJson>,
    pub suite_command: PyJson,
    pub outcome: Outcome,
    pub stalls: BTreeMap<String, String>,
    pub unrun: Option<gate::Unrun>,
    /// The named shards' block (gate_shards.rs `block`), when the spec declared shards.
    pub shards: Option<PyJson>,
}

fn opt_str(v: &Option<String>) -> PyJson {
    v.as_deref().map_or(PyJson::Null, PyJson::str)
}

fn opt_int<T: ToString>(v: Option<T>) -> PyJson {
    v.map_or(PyJson::Null, |n| PyJson::Int(n.to_string()))
}

/// gen3 `mint`'s row, in its key order, its id set and an UNKNOWN's detail pointing at it; no tail yet.
pub fn assemble(f: &Facts) -> PyJson {
    let (head, tree, dirty) = &f.before;
    let (head_after, tree_after, dirty_after) = &f.after;
    let mut row = PyJson::obj([
        ("v", PyJson::int(VERSION)),
        ("event", PyJson::str("gate")),
        ("ts", PyJson::str(&f.ts)),
        ("repo_id", PyJson::str(&f.repo_id)),
        ("head", opt_str(head)),
        ("tree", opt_str(tree)),
        ("dirty", PyJson::Bool(*dirty)),
        ("head_after", opt_str(head_after)),
        ("tree_after", opt_str(tree_after)),
        ("dirty_after", PyJson::Bool(*dirty_after)),
        ("interpreter", f.interpreter.clone()),
        ("host", f.host.clone()),
        ("argv", PyJson::Array(f.argv.iter().map(|a| PyJson::str(a)).collect())),
        ("suite", PyJson::Bool(true)),
        ("label", f.label.clone()),
        ("rc", opt_int(f.rc)),
        ("wall", PyJson::Float(f.wall)),
    ]);
    if let Some(c) = &f.containment {
        row.set("containment", c.clone());
    }
    row.set("suite_command", f.suite_command.clone());
    let o = &f.outcome;
    let mut status = o.status.clone();
    let mut detail = o.detail.clone();
    if status == "OK" && (*dirty || *dirty_after || head != head_after || tree != tree_after) {
        status = "UNKNOWN".into();
        let py = |v: &Option<String>| v.clone().unwrap_or_else(|| "None".into());
        let pyb = |b: bool| if b { "True" } else { "False" };
        detail = format!(
            "the worktree moved or was dirty around the run (before {}/{} dirty={}, after {}/{} dirty={}); {detail}",
            py(head),
            py(tree),
            pyb(*dirty),
            py(head_after),
            py(tree_after),
            pyb(*dirty_after)
        );
    }
    if !f.stalls.is_empty() {
        let names: Vec<&str> = f.stalls.keys().map(String::as_str).collect();
        let reasons: BTreeSet<&str> = f.stalls.values().map(String::as_str).collect();
        detail = format!("{detail}; fab ended stalled leg(s) {}: {}", names.join(", "), reasons.into_iter().collect::<Vec<_>>().join("; "));
    }
    if let Some(u) = &f.unrun {
        detail = format!("{}; {detail}", gate::unrun_text(u));
    }
    row.set("status", PyJson::Str(status.clone()));
    row.set(crate::gate_reuse::RAN_FIELD, opt_int(o.ran));
    row.set("skipped", opt_int(o.skipped));
    row.set("detail", PyJson::Str(detail.clone()));
    row.set("elapsed", o.elapsed.map_or(PyJson::Null, PyJson::Float));
    row.set("failures_unreadable", PyJson::Bool(o.failures_unreadable));
    row.set(
        "failures",
        PyJson::Array(
            o.failures
                .iter()
                .map(|x| PyJson::obj([("kind", PyJson::str(&x.kind)), ("test", PyJson::str(&x.test)), ("traceback", PyJson::str(&x.traceback))]))
                .collect(),
        ),
    );
    row.set("base_check", PyJson::Null);
    if let Some(u) = &f.unrun {
        row.set("unrun", unrun_json(u));
    }
    if let Some(block) = &f.shards {
        row.set(crate::gate_shards::FIELD, block.clone());
    }
    let id = receipt_id(&row);
    row.set("id", opt_str(&id));
    if status == "UNKNOWN" {
        let said = if detail.is_empty() { "the verdict could not be read".to_owned() } else { detail };
        let id = id.unwrap_or_else(|| "None".into());
        row.set("detail", PyJson::Str(format!("{said}; read it: `fab gate show {id}`")));
    }
    row
}

/// `row`'s stderr_tail from the output's end, when gen3 keeps one (the exit protocol always; unittest unless OK).
pub fn with_tail(mut row: PyJson, protocol: Protocol, last: &[u8], size: u64, cap: usize) -> PyJson {
    let ok = row.get("status").and_then(PyJson::as_str) == Some("OK");
    if protocol == Protocol::Exit || !ok {
        let source = (protocol == Protocol::Exit).then_some(gate::DECLARED_OUTPUT_SOURCE);
        if let Some((kept, meta)) = tail_end(last, size, &row, cap, source) {
            row.set("stderr_tail", PyJson::Str(kept));
            row.set("stderr_tail_meta", meta);
        }
    }
    row
}

// ------------------------------------------------------------------------------------------------ the run

fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status.code().unwrap_or_else(|| -status.signal().unwrap_or(0))
}

/// Wait for the command; a TERM ends the wait (`stopped`), an INT stops the group and this process as gen3's KeyboardInterrupt did.
fn wait(child: &mut Child, stops: &CaughtStops) -> (Option<i32>, bool) {
    loop {
        if stops.int() {
            signal_group(child.id() as i32, SIGTERM);
            stops.die_by_int();
        }
        if stops.term() {
            return (None, true);
        }
        match child.try_wait() {
            Ok(Some(status)) => return (Some(exit_code(status)), false),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return (None, false),
        }
    }
}

/// gen3 `mint`: run the declared command in `repo` (the job's worktree) and write its receipt under spec.out. -> the row.
pub fn mint(spec: &Spec, repo: &Path) -> io::Result<PyJson> {
    let out_dir = repo.join(&spec.out);
    let mut cmd = Command::new(&spec.argv[0]);
    cmd.args(&spec.argv[1..]).current_dir(repo).stdin(Stdio::null());
    if !spec.unrun_needs.is_empty() {
        // The needs fabd refused this gate's caller: the run's guard reports each module declaring one as a named UNRUN skip.
        cmd.env("FAB_NEEDS_UNRUN", spec.unrun_needs.join(","));
    }
    if let Some(ShardPlan { shards, only: Some(only), .. }) = &spec.shard_plan {
        // fab gate's rerun of the owed shards: the command runs only their legs if it reads this; every leg it ran is recorded.
        cmd.env(crate::gate_shards::LEGS_ENV, crate::gate_shards::legs_env(shards, only));
    }
    let before = tree_state(repo, &spec.out);
    let started = Instant::now();
    let began = epoch_now();
    let ts = fleetd_infra::time::epoch_ts_f64(began);
    let output_path = out_dir.join(COMMAND_OUTPUT);
    fs::create_dir_all(out_dir.join(LEGS_DIR))?;
    let since = began - 1.0;
    let stalls = Arc::new(Mutex::new(BTreeMap::new()));
    let mut pgid = None;
    let mut rc = None;
    let mut stopped = false;
    let mut child_held: Option<Child> = None;
    let spawned = (|| -> io::Result<()> {
        let sink = File::create(&output_path)?;
        cmd.stdout(Stdio::from(sink.try_clone()?)).stderr(Stdio::from(sink));
        let mut child = fleetd_infra::proc::spawn_new_session(&mut cmd)?;
        pgid = Some(child.id() as i32);
        let stops = CaughtStops::install();
        let patterns = spec.legs.as_ref().map(|l| l.manifests.clone()).unwrap_or_default();
        let (beat_tx, beat_rx) = mpsc::channel::<()>();
        let (watch_tx, watch_rx) = mpsc::channel::<()>();
        let beating = {
            let (repo, output) = (repo.to_path_buf(), output_path.clone());
            let every = fleetd_infra::time::safe_duration_secs(spec.heartbeat_s.max(0.001));
            std::thread::spawn(move || {
                let measure = || written(&repo, &output, &patterns, since);
                beat(&beat_rx, every, &measure, &mut |line| eprintln!("{line}"), started);
            })
        };
        let watching = {
            let (repo, spec, stalls, output) = (repo.to_path_buf(), spec.clone(), stalls.clone(), output_path.clone());
            std::thread::spawn(move || watch_legs(watch_rx, repo, spec, since, stalls, output))
        };
        let (code, was_stopped) = wait(&mut child, &stops);
        rc = code;
        stopped = was_stopped;
        drop((beat_tx, watch_tx));
        let _ = beating.join();
        let _ = watching.join();
        drop(stops);
        child_held = Some(child);
        Ok(())
    })();
    let spawn_err = spawned.err().map(|e| spawn_error(&e, &spec.argv[0]));
    let wall = (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
    let stalls = stalls.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let legs = |stopped: bool| -> Vec<String> {
        let lines = keep_legs(repo, &out_dir, spec, since, stopped, &stalls)
            .unwrap_or_else(|why| vec![format!("fab-gate[node]: the leg logs were not kept ({why})")]);
        for line in &lines {
            eprintln!("{line}");
        }
        lines
    };
    // A cancel's TERM reached the whole job at once and its KILL follows within the node's cancel grace: the legs' logs are
    // copied first, before the leftovers' wait, so what the run left is kept even when the receipt is not.
    let mut notes = if stopped { Some(legs(true)) } else { None };
    // The cgroup sweep only inside a fabd job: anywhere else this process's cgroup is shared with processes not the suite's.
    let sweep = spec.sweep && std::env::var_os("FAB_ID").is_some_and(|v| !v.is_empty());
    let grace = if stopped { spec.grace_s.min(STOPPED_GRACE_S) } else { spec.grace_s };
    let containment = pgid.and_then(|pgid| {
        let mut reap = || {
            if let Some(child) = child_held.as_mut() {
                let _ = child.try_wait();
            }
        };
        contain(pgid, grace, sweep, &mut reap)
    });
    let whole = if spec.protocol != Protocol::Exit || !spec.unrun_needs.is_empty() {
        Some(String::from_utf8_lossy(&read_regular(&output_path)?).into_owned())
    } else {
        None
    };
    let mut notes = notes.take().unwrap_or_else(|| legs(false));
    if stopped {
        notes.push(format!(
            "fab-gate[node]: the gate was stopped by a TERM (fab's cancel: a kill, the wall or the silence watchdog) after {wall:.1}s; the job's process snapshot, when fab took one, is its artifact {SNAPSHOT_ARTIFACT}"
        ));
        eprintln!("{}", notes[notes.len() - 1]);
    }
    if !notes.is_empty() {
        let (last, size) = read_end(&output_path, 1)?;
        let lead = if size == 0 || last == b"\n" { "" } else { "\n" };
        let mut opts = OpenOptions::new();
        opts.append(true);
        let mut f = open_no_follow(&output_path, &mut opts, false)?;
        f.write_all(format!("{lead}{}\n", notes.join("\n")).as_bytes())?;
    }
    let after = tree_state(repo, &spec.out);
    let outcome = if spec.protocol == Protocol::Exit {
        let name = &spec.argv[0];
        let mut result = exit_result(rc, name, EXIT_WHERE);
        if stopped {
            result.detail = format!(
                "{name} was stopped by a TERM before it exited (fab's cancel: a kill, the wall or the silence watchdog); there is no exit status to read{EXIT_WHERE}"
            );
        }
        if let Some(err) = &spawn_err {
            result.detail = format!("{name} could not be started ({err}){EXIT_WHERE}");
        }
        result
    } else {
        unittest_verdict(whole.as_deref().unwrap_or(""), rc)
    };
    let shards = spec.shard_plan.as_ref().map(|plan| shard_block(plan, spec, repo, &before, since));
    let facts = Facts {
        ts,
        repo_id: repo.to_string_lossy().into_owned(),
        before,
        after,
        interpreter: interpreter(),
        host: host(),
        argv: spec.argv.clone(),
        label: spec.label.clone(),
        rc,
        wall,
        containment,
        suite_command: spec.suite_command.clone(),
        outcome,
        stalls,
        unrun: whole.as_deref().and_then(|w| unrun_block(spec, w)),
        shards,
    };
    let row = assemble(&facts);
    let (last, size) = read_end(&output_path, spec.tail_bytes)?;
    let row = with_tail(row, spec.protocol, &last, size, spec.tail_bytes);
    fs::write(out_dir.join(RECEIPTS), encode(&row))?;
    let profile = PyJson::obj([
        ("job", PyJson::opt(std::env::var("FAB_ID").ok().as_deref())),
        ("profile", PyJson::opt(std::env::var("FAB_HOME_PROFILE").ok().as_deref())),
    ]);
    fs::write(out_dir.join(HOME_PROFILE), pyjson::dumps_spaced(&profile))?;
    Ok(row)
}

/// The receipt's named-shard block: every leg the run's manifests name with its exit (null if still running or unread),
/// plus the runtime and each shard's key at the starting tree if reuse was requested and its inputs read.
fn shard_block(plan: &ShardPlan, spec: &Spec, repo: &Path, before: &(Option<String>, Option<String>, bool), since: f64) -> PyJson {
    let mut legs: Vec<crate::gate_shards::LegExit> = Vec::new();
    let manifests = spec.legs.as_ref().map(|l| l.manifests.clone()).unwrap_or_default();
    for (manifest, ran) in leg_manifests(repo, &manifests, since) {
        for (name, rc) in &ran {
            legs.push((name.clone(), match rc { LegRc::Code(c) => Some(*c), LegRc::Unread | LegRc::Running => None }));
        }
        for name in running_legs(&manifest, &ran) {
            legs.push((name, None));
        }
    }
    let only = plan.only.as_deref();
    if !plan.reuse {
        return crate::gate_shards::block(&plan.shards, &legs, only, None, None);
    }
    let keyed = || -> Result<_, String> {
        let tree = before.1.as_deref().ok_or("the run's tree did not read")?;
        let runtime = runtime_identity(&spec.argv[0], repo)?;
        let entries = crate::gate_shards::ls_tree(repo, tree, Duration::from_secs(120))?;
        let runner = crate::gate_shards::runner(&to_value(&spec.suite_command), &spec.argv);
        let keys = crate::gate_shards::keys(&entries, &plan.shards, &runner, &runtime);
        Ok((runtime, keys))
    };
    match keyed() {
        Ok((runtime, keys)) => crate::gate_shards::block(&plan.shards, &legs, only, Some((&runtime, &keys)), None),
        Err(why) => crate::gate_shards::block(&plan.shards, &legs, only, None, Some(&why)),
    }
}

/// The runtime identity a shard receipt binds, measured here on the node (fleetd-fab steps.rs `IdentityContext`'s three
/// digests; gen3 pushtests.py :1886 bound a kept record to its runtime): the runner, this minter's own image; the
/// toolchain, the gate command's resolved executable and the node's rustc and cargo as they name themselves; the
/// sandbox, the job's home profile and the node's system. Do not hash missing inputs into a reusable identity.
fn runtime_identity(argv0: &str, repo: &Path) -> Result<Value, &'static str> {
    let digest = |v: Value| sha256_hex(pyjson::dumps(&PyJson::from(&v)).as_bytes());
    let image = |p: &Path| read_regular(p).ok().filter(|b| !b.is_empty()).map(|b| sha256_hex(&b));
    let minter = std::env::current_exe().ok().and_then(|p| fs::canonicalize(p).ok())
        .as_deref().and_then(image).ok_or("the minter image did not read")?;
    let resolved = if argv0.contains('/') {
        fs::canonicalize(repo.join(argv0)).ok()
    } else {
        std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path).map(|d| repo.join(d).join(argv0)).find(|c| c.is_file())
                .and_then(|c| fs::canonicalize(c).ok())
        })
    }.filter(|p| fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o111 != 0))
        .ok_or("the gate executable did not resolve")?;
    let command = resolved.to_str().zip(image(&resolved)).ok_or("the gate executable did not read")?;
    let profile = std::env::var("FAB_HOME_PROFILE").ok().filter(|p| !p.trim().is_empty()).ok_or("the home profile did not read")?;
    let (_, system, _) = uname().ok_or("the node system did not read")?;
    let probe = |cmd: &str, arg: &str| {
        const PROBE_CAP: usize = 16 * 1024;
        let mut cmd = Command::new(cmd);
        cmd.arg(arg).current_dir(repo);
        let answer = fleetd_infra::child::capped(&mut cmd, None, Duration::from_secs(5), PROBE_CAP).ok()?;
        // A full buffer could have been cut even if the command exited zero.
        if !answer.ok() || answer.out.len() >= PROBE_CAP || answer.err.len() >= PROBE_CAP {
            return None;
        }
        String::from_utf8(answer.out).ok().filter(|s| !s.trim().is_empty())
    };
    let rustc = probe("rustc", "-vV").ok_or("the rustc version did not read")?;
    let cargo = probe("cargo", "-V").ok_or("the cargo version did not read")?;
    Ok(serde_json::json!({
        "runner": digest(serde_json::json!({"minter": MINTER, "image": minter})),
        "toolchain": digest(serde_json::json!({"command": command, "rustc": rustc, "cargo": cargo})),
        "sandbox": digest(serde_json::json!({"home_profile": profile, "system": system})),
    }))
}

/// The job log's last line under a receipt that is not OK: where its output and failing legs' logs are, and the verb that
/// brings them back after the job's room is reaped.
pub fn fetch_line(out: &str, job: &str) -> String {
    format!(
        "fab-gate[node]: this job's artifacts keep the gate's output ({out}/{COMMAND_OUTPUT}) and each failing leg's log ({out}/{LEGS_DIR}/); `fab gate --join {job}` fetches them to .fab-artifacts/{job}/{out}/"
    )
}

/// bin/fab-gate-mint: `fab-gate-mint mint SPEC_JSON`, cwd the job worktree. Exit 0 OK, 1 FAILED, 3 UNKNOWN, 2 refused (nothing ran).
pub fn main(args: &[String]) -> i32 {
    if args.len() != 2 || args[0] != "mint" {
        eprintln!("fab-gate-mint: usage: fab-gate-mint mint SPEC_JSON (`fab gate` ships it as a gate job; cwd is the job worktree)");
        return 2;
    }
    let spec = match Spec::parse(&args[1]) {
        Ok(spec) => spec,
        Err(why) => {
            eprintln!("fab-gate[node]: REFUSED: {why}; nothing ran");
            return 2;
        }
    };
    if let Some(why) = shard_refusal(&spec, &|name| std::env::var(name).ok()) {
        eprintln!("fab-gate[node]: REFUSED: {why}");
        return 2;
    }
    let repo = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("fab-gate[node]: REFUSED: the job worktree does not read ({e}); nothing ran");
            return 2;
        }
    };
    let row = match mint(&spec, &repo) {
        Ok(row) => row,
        Err(e) => {
            eprintln!("fab-gate[node]: no receipt: {e}");
            return 3;
        }
    };
    let field = |k: &str| row.get(k).and_then(PyJson::as_str).unwrap_or("None").to_owned();
    let rc = match row.get("rc") {
        Some(PyJson::Int(n)) => n.clone(),
        _ => "None".into(),
    };
    let wall = match row.get("wall") {
        Some(PyJson::Float(w)) => *w,
        _ => 0.0,
    };
    let node = row.get("host").and_then(|h| h.get("node")).and_then(PyJson::as_str).unwrap_or("").to_owned();
    let status = field("status");
    println!("fab-gate[node]: receipt {}:{} {status} rc={rc} wall={wall:.1}s on {node}", field("event"), field("id"));
    if status != "OK" {
        let job = std::env::var("FAB_JOB_ID").ok().filter(|j| !j.is_empty()).unwrap_or_else(|| "JOB".into());
        println!("{}", fetch_line(&spec.out, &job));
    }
    match status.as_str() {
        "OK" => 0,
        "FAILED" => 1,
        _ => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEDGER_ROWS: &str = include_str!("../tests/fixtures/gate-mint/gen3-ledger-rows.jsonl");
    const SCENARIO_ROWS: &str = include_str!("../tests/fixtures/gate-mint/gen3-minted-scenarios.jsonl");

    fn s(v: Option<&PyJson>) -> Option<String> {
        v.and_then(PyJson::as_str).map(str::to_owned)
    }

    fn int(v: Option<&PyJson>) -> Option<i64> {
        match v? {
            PyJson::Int(n) => n.parse().ok(),
            _ => None,
        }
    }

    /// The facts a gen3 row was minted from, read back out of it: what `mint` measures, and the verdict before
    /// assemble's own additions (an UNKNOWN's pointer to its id, the held-back modules' sentence).
    fn facts_from(row: &PyJson) -> Facts {
        let unrun = row.get("unrun").map(|u| gate::Unrun {
            needs: strings(u.get("needs")).unwrap(),
            modules: int(u.get("modules")).unwrap(),
            tests: int(u.get("tests")).unwrap(),
            held: strings(u.get("held")).unwrap(),
        });
        let id = s(row.get("id")).unwrap();
        let mut detail = s(row.get("detail")).unwrap();
        if s(row.get("status")).as_deref() == Some("UNKNOWN") {
            let pointer = format!("; read it: `fab gate show {id}`");
            detail = detail.strip_suffix(&pointer).expect("an UNKNOWN row points at its id").to_owned();
        }
        if let Some(u) = &unrun {
            detail = detail.strip_prefix(&format!("{}; ", gate::unrun_text(u))).expect("the held-back sentence leads").to_owned();
        }
        let failures = match row.get("failures") {
            Some(PyJson::Array(items)) => items
                .iter()
                .map(|f| gate::UnittestFailure {
                    kind: s(f.get("kind")).unwrap(),
                    test: s(f.get("test")).unwrap(),
                    traceback: s(f.get("traceback")).unwrap(),
                })
                .collect(),
            _ => Vec::new(),
        };
        Facts {
            ts: s(row.get("ts")).unwrap(),
            repo_id: s(row.get("repo_id")).unwrap(),
            before: (s(row.get("head")), s(row.get("tree")), row.get("dirty") == Some(&PyJson::Bool(true))),
            after: (s(row.get("head_after")), s(row.get("tree_after")), row.get("dirty_after") == Some(&PyJson::Bool(true))),
            interpreter: row.get("interpreter").cloned().unwrap(),
            host: row.get("host").cloned().unwrap(),
            argv: strings(row.get("argv")).unwrap(),
            label: row.get("label").cloned().unwrap(),
            rc: int(row.get("rc")).map(|n| n as i32),
            wall: num(row.get("wall")).unwrap(),
            containment: row.get("containment").cloned(),
            suite_command: row.get("suite_command").cloned().unwrap(),
            outcome: Outcome {
                status: s(row.get("status")).unwrap(),
                ran: int(row.get(crate::gate_reuse::RAN_FIELD)).map(|n| n as u64),
                skipped: int(row.get("skipped")).map(|n| n as u64),
                detail,
                elapsed: num(row.get("elapsed")),
                failures,
                failures_unreadable: row.get("failures_unreadable") == Some(&PyJson::Bool(true)),
            },
            stalls: BTreeMap::new(),
            unrun,
            shards: row.get(crate::gate_shards::FIELD).cloned(),
        }
    }

    /// Guard (1): every gen3-minted row, real ledger rows and the scenarios gen3's own gatereceipt.py minted, re-minted from
    /// its facts is the same bytes, and its id recomputes. A tail is re-cut from the kept tail with gen3's total.
    #[test]
    fn a_gen3_row_reassembled_from_its_facts_is_byte_for_byte_the_row() {
        let mut checked = 0;
        for line in LEDGER_ROWS.lines().chain(SCENARIO_ROWS.lines()) {
            let row = pyjson::loads(line).expect("a fixture row reads");
            let protocol = match row.get("suite_command").and_then(|c| c.get("protocol")).and_then(PyJson::as_str) {
                Some("unittest") => Protocol::Unittest,
                _ => Protocol::Exit,
            };
            let id = s(row.get("id")).unwrap();
            assert_eq!(receipt_id(&row).as_deref(), Some(id.as_str()), "gen3's id recomputes: {line:.200}");
            let tail = s(row.get("stderr_tail")).unwrap_or_default();
            let total = row.get("stderr_tail_meta").and_then(|m| int(m.get("total_bytes"))).map_or(0, |n| n as u64);
            let again = with_tail(assemble(&facts_from(&row)), protocol, tail.as_bytes(), total, tail.len());
            let got = String::from_utf8(encode(&again)).unwrap();
            assert_eq!(got, format!("{line}\n"), "re-minted row differs from gen3's ({id})");
            checked += 1;
        }
        assert_eq!(checked, 23, "11 ledger rows and 12 scenario rows");
    }

    #[test]
    fn text_is_one_bounded_line() {
        assert_eq!(text("  a\tb\n\u{1c}c  "), "a b c");
        let long = "x".repeat(600);
        let cut = text(&long);
        assert_eq!(cut.chars().count(), TEXT_CAP);
        assert!(cut.ends_with("..."));
        assert_eq!(text(&"é".repeat(500)), "é".repeat(500));
    }

    #[test]
    fn the_guards_unrun_lines_are_read_as_gen3s_pattern_reads_them() {
        assert_eq!(
            unrun_line("UNRUN: tests.test_net declares FAB_NEEDS net=github, held (4 tests held back)"),
            Some(("tests.test_net".into(), 4))
        );
        assert_eq!(unrun_line("UNRUN: m declares FAB_NEEDS a=b,c=d, x (y) (1 test held back)"), Some(("m".into(), 1)));
        assert_eq!(unrun_line("UNRUN: m declares FAB_NEEDS a=b (1 test held back)"), None, "no \", \" after the need");
        assert_eq!(unrun_line(" UNRUN: m declares FAB_NEEDS a=b, (1 test held back)"), None, "anchored at the line start");
        let spec = Spec::parse(r#"{"argv":["true"],"protocol":"exit","suite_command":null,"out":".fab-gate","unrun_needs":["z=1","a=2"]}"#).unwrap();
        let block = unrun_block(&spec, "UNRUN: b declares FAB_NEEDS z=1, (2 tests held back)\nUNRUN: a declares FAB_NEEDS a=2, (3 tests held back)\nUNRUN: b declares FAB_NEEDS z=1, (5 tests held back)\n").unwrap();
        assert_eq!(block, gate::Unrun { needs: vec!["a=2".into(), "z=1".into()], modules: 2, tests: 8, held: vec!["a".into(), "b".into()] });
    }

    #[test]
    fn a_spec_that_does_not_read_or_names_a_shard_is_refused() {
        for bad in [
            "nope",
            r#"{"protocol":"exit","suite_command":null,"out":".fab-gate"}"#,
            r#"{"argv":["true"],"protocol":"pytest","suite_command":null,"out":".fab-gate"}"#,
            r#"{"argv":["true"],"protocol":"exit","out":".fab-gate"}"#,
            r#"{"argv":["true"],"protocol":"exit","suite_command":null,"out":"/tmp/x"}"#,
            r#"{"argv":["true"],"protocol":"exit","suite_command":null,"out":"a/../../x"}"#,
        ] {
            assert!(Spec::parse(bad).is_err(), "{bad}");
        }
        let none = |_: &str| None;
        let sharded = Spec::parse(r#"{"argv":["true"],"protocol":"exit","suite_command":null,"out":".fab-gate","shard":{"index":1,"of":2}}"#).unwrap();
        assert!(shard_refusal(&sharded, &none).unwrap().contains("not ported"));
        let plain = Spec::parse(r#"{"argv":["true"],"protocol":"exit","suite_command":null,"out":".fab-gate","shard":null}"#).unwrap();
        assert_eq!(shard_refusal(&plain, &none), None);
        let ambient = |n: &str| (n == "FAB_GATE_NONCE" || n == NEEDS_ENV).then(|| "x".to_owned());
        assert_eq!(
            shard_refusal(&plain, &ambient).unwrap(),
            "this standalone gate job has FAB_GATE_NONCE, FAB_GATE_NEEDS set and no shard spec: a shard's environment comes whole from `fab gate`'s shard spec, never inherited or partial; nothing ran"
        );
    }

    #[test]
    fn spec_defaults_are_gen3s() {
        let spec = Spec::parse(r#"{"argv":["a"],"protocol":"unittest","suite_command":{"z":1,"a":2},"out":".fab-gate","heartbeat_s":0,"legs":{"stall_s":30}}"#).unwrap();
        assert_eq!(spec.tail_bytes, 16384);
        assert_eq!(spec.grace_s, 5.0);
        assert_eq!(spec.heartbeat_s, HEARTBEAT_DEFAULT_S, "a zero heartbeat is gen3's `or` default");
        assert!(!spec.sweep);
        assert_eq!(spec.label, PyJson::Null);
        let legs = spec.legs.unwrap();
        assert_eq!((legs.stall_s, legs.stall_poll_s, legs.stall_cpu_s), (30.0, 30.0, 0.0));
        assert_eq!(pyjson::dumps(&spec.suite_command), r#"{"z":1,"a":2}"#, "the suite command keeps its order");
    }

    #[test]
    fn globbing_and_manifests_read_as_gen3_reads_them() {
        let root = std::env::temp_dir().join(format!("gate-mint-glob-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".gate-runs/r1")).unwrap();
        fs::create_dir_all(root.join(".gate-runs/.hidden")).unwrap();
        fs::write(root.join(".gate-runs/r1/manifest.tsv"), "a\t0\nb\t2\na\t5\nb\t0\nc\tx\n bad\t1\nd\t-3\r\ne\t1234567890\n").unwrap();
        fs::write(root.join(".gate-runs/.hidden/manifest.tsv"), "z\t1\n").unwrap();
        fs::write(root.join(".gate-runs/r1/f.log"), "running").unwrap();
        fs::write(root.join(".gate-runs/r1/a.log"), "a").unwrap();
        let found = leg_manifests(&root, &[".gate-runs/*/manifest.tsv".into(), "../x".into(), "/abs".into()], 0.0);
        assert_eq!(found.len(), 1, "a hidden directory is not globbed by *: {found:?}");
        assert_eq!(
            found[0].1,
            vec![
                ("a".into(), LegRc::Code(5)),
                ("b".into(), LegRc::Code(2)),
                ("c".into(), LegRc::Unread),
                ("d".into(), LegRc::Code(-3)),
                ("e".into(), LegRc::Unread),
            ]
        );
        assert_eq!(running_legs(&found[0].0, &found[0].1), vec!["f".to_owned()]);
        assert!(leg_manifests(&root, &[".gate-runs/*/manifest.tsv".into()], epoch_now() + 60.0).is_empty(), "an old manifest is not this run's");
        assert!(fnmatch(&"r[0-9]".chars().collect::<Vec<_>>(), &"r1".chars().collect::<Vec<_>>()));
        assert!(!fnmatch(&"r[!0-9]".chars().collect::<Vec<_>>(), &"r1".chars().collect::<Vec<_>>()));
        assert!(fnmatch(&"[x".chars().collect::<Vec<_>>(), &"[x".chars().collect::<Vec<_>>()));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_leg_log_past_its_bound_keeps_its_head_and_tail_around_the_mark() {
        let path = std::env::temp_dir().join(format!("gate-mint-cut-{}", std::process::id()));
        let body: Vec<u8> = (0..2000u32).map(|i| b'a' + (i % 26) as u8).collect();
        fs::write(&path, &body).unwrap();
        let file = File::open(&path).unwrap();
        assert_eq!(cut_middle(&file, 2000, 5000).unwrap(), Some((body.clone(), false)));
        let (cut, was) = cut_middle(&file, 2000, 300).unwrap().unwrap();
        assert!(was);
        assert_eq!(cut.len(), 300);
        let mark = cut_mark(2000 - (300 - cut_mark(2000, 2000).len() as u64), 2000);
        let room = 300 - mark.len();
        assert_eq!(&cut[..room / 2], &body[..room / 2]);
        assert!(cut.ends_with(&body[2000 - (room - room / 2)..]));
        assert_eq!(cut_middle(&file, 2000, 10).unwrap(), None, "a cap that cannot hold the mark keeps nothing");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_leg_stalls_only_when_neither_its_log_nor_its_cpu_moves() {
        let mut seen = HashMap::new();
        let key = Path::new("leg.log");
        assert!(!stalled(&mut seen, key, 10, 100, 0.0, 5.0, 50.0), "first look");
        assert!(!stalled(&mut seen, key, 10, 120, 4.0, 5.0, 50.0), "quiet under the limit");
        assert!(stalled(&mut seen, key, 10, 140, 5.5, 5.0, 50.0), "quiet past the limit");
        assert!(!stalled(&mut seen, key, 11, 140, 6.0, 5.0, 50.0), "its log grew");
        assert!(!stalled(&mut seen, key, 11, 200, 12.0, 5.0, 50.0), "it burned CPU");
        assert!(!stalled(&mut seen, key, 11, 10, 30.0, 5.0, 50.0), "it lost a process");
    }

    #[test]
    fn a_tail_halves_until_the_row_fits_the_event_cap() {
        let row = PyJson::obj([("v", PyJson::int(4)), ("pad", PyJson::Str("p".repeat(40_000)))]);
        let out = "y".repeat(60_000);
        let (kept, meta) = tail_end(out.as_bytes(), 60_000, &row, 60_000, Some("src")).unwrap();
        assert_eq!(kept.len(), 15_000, "60000 halved twice");
        assert_eq!(pyjson::dumps(&meta), r#"{"total_bytes":60000,"truncated":true,"source":"src"}"#);
        assert_eq!(tail_end(b"  \n", 3, &row, 100, None), None, "a blank whole output keeps nothing");
        let huge = PyJson::obj([("pad", PyJson::Str("p".repeat(gate::MAX_EVENT_BYTES)))]);
        assert_eq!(tail_end(out.as_bytes(), 60_000, &huge, 60_000, None), None, "under the floor nothing is kept");
    }

    #[test]
    fn unittest_verdicts_check_the_footer_against_the_exit() {
        let ok = "Ran 3 tests in 0.012s\n\nOK (skipped=1)\n";
        let v = unittest_verdict(ok, Some(0));
        assert_eq!((v.status.as_str(), v.ran, v.skipped, v.elapsed), ("OK", Some(3), Some(1), Some(0.012)));
        let v = unittest_verdict(ok, Some(4));
        assert_eq!(v.status, "UNKNOWN");
        assert_eq!(v.detail, "the summary says OK and the runner exited 4 — two sources disagree; skipped=1");
        let v = unittest_verdict("", None);
        assert_eq!(v.detail, "the runner never exited");
        let v = unittest_verdict("nothing", Some(0));
        assert_eq!(v.detail, "no verdict: the run printed no readable summary; the runner exited 0");
    }
}
