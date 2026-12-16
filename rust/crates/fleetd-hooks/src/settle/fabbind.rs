//! The fab binding sensor's second method, `fabbind.observe` (gen3 fleetd/bones/fabbind.py:194-260, ported natively in
//! gen3 rust/crates/fleetd-hooks/src/recordfx.rs `apply_observe`): a main tool call that ran one local `fab` verb which
//! binds, read from the call's own exit and stderr, stamps the shared seen doc `<global>/.state/fabbind-seen.json`: `good`
//! when it answered, `bad` with the refusal line when it refused `no fabd bound`. Anything the shell reader cannot
//! attribute to that one call (pipes, redirects, several programs, scripts, a remote shell, a merged stderr) is UNKNOWN and
//! changes neither. The record rung's `record_event` "fabbind.observe", written once the answer has left.

use std::collections::BTreeMap;
use std::time::Instant;

use fleetd_infra::fs::LockGuard;
use fleetd_infra::pyjson::PyJson;
use fleetd_infra::shell;
use serde_json::{Map, Value};

use super::record::{event_exit, response, Env};
use super::{read, write, LOCK_STEP, LOCK_WAIT};

/// `fabbind._BIND_REFUSAL` / `REFUSED` / `NO_CHECKOUT`, verbatim: the client's words.
const BIND_REFUSAL: &str = "fab: no fabd bound: set FABD_CLIENT_ROOT, or FABD_SOCKET and FABD_TOKEN_FILE";
const REFUSED: &str = "no fabd bound";
const NO_CHECKOUT: &str = "is no registered project's checkout";
/// gen3 fabd/routewrap.py VERBS + READS + NODE_READS + SELF_READS: the verbs that bind.
const BOUND_VERBS: &[&str] = &[
    "test", "build", "job", "run", "jest", "js", "vitest", "status", "tail", "kill", "artifacts", "log", "logs",
    "capacity", "nodes", "whoami",
];
/// Args that read another binding or never bind.
const REJECT_ARGS: &[&str] = &["--client-root", "--project", "--help", "-h", "--plan", "--dry-run"];
const REJECT_PREFIXES: &[&str] = &["--client-root=", "--project="];
const CODE_KEYS: &[&str] = &["exitCode", "exit_code", "returncode", "code"];
const SEEN_FILE: &str = "fabbind-seen.json";

/// What one call says about the caller's binding: `Some(Some(line))` refused, `Some(None)` answered, None nothing.
fn sighting(env: &Env<'_>, payload: &Map<String, Value>) -> Option<Option<String>> {
    if payload.get("tool_name").and_then(Value::as_str) != Some("Bash") {
        return None;
    }
    let command = payload.get("tool_input").and_then(|t| t.get("command")).and_then(Value::as_str)?;
    let resp = payload.get("tool_response").and_then(Value::as_object)?;
    let event = payload.get("hook_event_name").and_then(Value::as_str).unwrap_or("");
    if !command.contains("fab")
        || !matches!(event, "PostToolUse" | "PostToolUseFailure")
        || payload.get("is_interrupt").is_some_and(super::truthy)
    {
        return None;
    }
    // The reader does not certify channel or exit provenance past fd duplication, here strings or !.
    if command.contains(['<', '>', '!']) {
        return None;
    }
    let depth = env.settings.get("judge.max_depth").and_then(Value::as_u64).unwrap_or(4) as usize;
    let cwd = payload.get("cwd").and_then(Value::as_str);
    let read = shell::read(command, cwd, &BTreeMap::new(), depth);
    let calls = &read.commands;
    let (last, before) = calls.split_last()?;
    if read.unread.is_some()
        || !read.scripts.is_empty()
        || read.loops > 0
        || !read.assigned.is_empty()
        || read.cwd_control()
        || read.cwd_unsettled
        || before.iter().any(|c| c.program() != "cd")
    {
        return None;
    }
    let clean = calls.iter().all(|c| {
        c.redirects.is_empty()
            && c.assigns.is_empty()
            && c.piped_from.is_none()
            && !c.cwd_unsettled
            && c.words.iter().all(|w| !w.dynamic && !w.glob && w.literal_prefix.is_none())
    });
    if last.program() != "fab" || last.origin != "top" || !last.wrapped.is_empty() || !clean {
        return None;
    }
    let args: Vec<&str> = last.args().iter().map(|w| w.text.as_str()).collect();
    if args.iter().any(|a| REJECT_ARGS.contains(a) || REJECT_PREFIXES.iter().any(|p| a.starts_with(p))) {
        return None;
    }
    if !args.first().is_some_and(|v| BOUND_VERBS.contains(v)) {
        return None;
    }
    // Every exit-code field present is a non-negative int, and they agree.
    let mut codes = CODE_KEYS.iter().filter_map(|k| resp.get(*k));
    let first = codes.clone().next();
    if codes.any(|c| c.as_i64().is_none_or(|n| n < 0) || Some(c) != first) {
        return None;
    }
    let failed = event == "PostToolUseFailure";
    let code = event_exit(payload, response(payload), failed);
    let stderr = match resp.get("stderr") {
        None | Some(Value::Null) => "",
        Some(Value::String(s)) => s.as_str(),
        Some(v) if !super::truthy(v) => "",
        Some(_) => return None,
    };
    if stderr.contains(NO_CHECKOUT) {
        return None;
    }
    let merged = ["stdout", "output", "error"].iter().any(|k| resp.get(*k).is_some_and(super::truthy));
    if code == 1 && stderr.trim() == BIND_REFUSAL && !merged {
        return Some(Some(stderr.trim().chars().take(160).collect()));
    }
    (code == 0 && !failed && !stderr.contains(REFUSED)).then_some(None)
}

/// `fabbind.observe`: one call's sighting into the shared seen doc, under its flock (`fabbind-seen.json.lock`, the lock
/// gen3's Python and Rust writers both take). Fail-open: a sighting that cannot be written is lost.
pub fn observe(env: &Env<'_>, payload: &Map<String, Value>, at: f64) {
    let Some(seen) = sighting(env, payload) else {
        return;
    };
    let dir = env.global_dir.join(".state");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join(SEEN_FILE);
    let Ok(_lock) = LockGuard::exclusive_until(&dir.join(format!("{SEEN_FILE}.lock")), Instant::now() + LOCK_WAIT, LOCK_STEP)
    else {
        return;
    };
    let held = read(&path);
    let num = |key: &str| match held.as_ref().and_then(|d| d.get(key)) {
        Some(v @ (PyJson::Int(_) | PyJson::Float(_))) => v.clone(),
        _ => PyJson::Null,
    };
    let line = held.as_ref().and_then(|d| d.get("line")).and_then(PyJson::as_str).unwrap_or("").to_string();
    let (bad, good, line) = match seen {
        Some(refusal) => (PyJson::Float(at), num("good"), refusal),
        None => (num("bad"), PyJson::Float(at), line),
    };
    write(&path, &PyJson::obj([("bad", bad), ("good", good), ("line", PyJson::str(&line))]));
}
