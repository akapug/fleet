//! WHAT A HOLD IS. Data only: `{"name", "event", "when": [clause...], "stderr"}`; a clause names a payload `field`
//! (dotted for a nested object) and one test, `in` a list of strings or `nonblank`. [`matches`] is the reference
//! reading of that data, holds.go `holdMatches` in Rust.
//!
//! A PUSH WAITS TOO. A shell line that runs `git push` or `git subtree push` is held until the front answers: a push
//! nobody judged could reach a public address. Its test, `runs`, is read by the client alone (holds_runs.go; [`matches`]
//! does not read it) and is published under `more_holds`: under `holds` a test an older client does not know makes it
//! block every subagent's call.
//!
//! A DEAD FRONT FAILS CLOSED. Depth and live children are harness records only the front reads, so the published hold is
//! the payload half alone: every sidechain delegation call is refused while the front does not answer, whatever the
//! budget, and the hold's stderr names both settings.
//!
//! WHEN IT IS WRITTEN. At the front's start ([`Publisher::refresh`] forced, from `HooksDuty::at_state_root`), and on
//! each PreToolUse when its source moved: the budget or the `judge.rungs` list. A temp file and a rename, and an
//! unchanged document is not rewritten.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use serde_json::{json, Map, Value};

use crate::adapters::ARGV_GUARD_PREFIX;

/// The document's format; the client holds nothing from a document in any other (holds.go `holdsFormat`).
pub const FORMAT: &str = "fleet-hook-holds/1";
/// The file under the state root (holds.go `holdsFile`).
pub const FILE: &str = "hook-holds.json";
pub const DELEGATION_TOOLS: [&str; 3] = ["Agent", "Task", "Workflow"];
const SUBAGENT_CAP: &str = "subagent-cap";
pub const MAX_CHILDREN_KEY: &str = "spawn_budget.max_children_per_subagent";
pub const MAX_DEPTH_KEY: &str = "spawn_budget.max_depth";

/// The spawn budget one call is judged against: the width (live children per caller) and the depth limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    pub width: i64,
    pub depth: i64,
}

/// The budget the effective settings give; a key that does not read as an integer falls back to its catalog default,
/// and one the catalog does not answer either is 0 (the standing ban), never an unbounded width.
pub fn budget(settings: &BTreeMap<String, Value>) -> Budget {
    let read = |key: &str| {
        settings
            .get(key)
            .and_then(Value::as_i64)
            .or_else(|| crate::facts::catalog_default(key).and_then(Value::as_i64))
            .unwrap_or(0)
            .max(0)
    };
    Budget { width: read(MAX_CHILDREN_KEY), depth: read(MAX_DEPTH_KEY) }
}

/// The resolved `judge.rungs` names `subagent-cap` (an empty value is the catalog's default, as the chain reads it).
pub fn armed(settings: &BTreeMap<String, Value>) -> bool {
    settings
        .get(crate::chains::JUDGE_RUNGS_KEY)
        .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
        .or_else(|| crate::facts::catalog_default(crate::chains::JUDGE_RUNGS_KEY))
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(SUBAGENT_CAP)))
}

/// Python's `str.strip` emptiness: Unicode White_Space plus the C0 information separators (holds.go `pythonSpace`).
fn blank(text: &str) -> bool {
    text.chars().all(fleetd_infra::shell::is_py_space)
}

/// The bounded-delegate contract every refusal ends with.
const CURE: &str = "The bounded-delegate contract: do your own slice, spawn nothing more, and report to your parent what should run next.";

fn children_refusal(children: Option<i64>, limit: i64, tool: &str) -> String {
    let fact = match children {
        Some(n) => format!("{tool} called from a subagent already holding {n} live children"),
        None => format!("{tool} called from a subagent whose live children have no harness record"),
    };
    format!(
        "{fact}; the spawn budget admits {limit} live children per caller (setting {MAX_CHILDREN_KEY} = {limit}, \
         `fleet settings set`). {CURE}"
    )
}

fn depth_refusal(depth: Option<i64>, limit: i64, tool: &str) -> String {
    let fact = match depth {
        Some(d) => format!("{tool} called from a subagent at depth {d}"),
        None => format!("{tool} called from a subagent whose depth has no harness record"),
    };
    format!(
        "{fact}; the spawn budget admits a spawn from depth {} at most (setting {MAX_DEPTH_KEY} = {limit}, \
         `fleet settings set`). {CURE}",
        limit - 1
    )
}

/// Why a sidechain Workflow is refused at every width.
fn workflow_refusal(tool: &str) -> String {
    format!(
        "{tool} called from a subagent: a Workflow fans out inside its script, and no count of that fan-out is readable \
         before it runs, so the spawn budget admits no Workflow from a subagent (use Agent within \
         {MAX_CHILDREN_KEY}). {CURE}"
    )
}

struct Caller {
    agent: String,
    roots: Vec<PathBuf>,
}

fn caller(payload: &Map<String, Value>) -> Option<Caller> {
    let agent = payload.get("agent_id").and_then(Value::as_str)?.trim();
    let shaped = (1..=128).contains(&agent.len()) && agent.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    let transcript = Path::new(payload.get("transcript_path").and_then(Value::as_str)?);
    if !shaped {
        return None;
    }
    let base = transcript.parent()?;
    let roots = if base.file_name().is_some_and(|n| n == "subagents") {
        vec![base.to_path_buf()]
    } else {
        let stem = transcript.file_name()?.to_str()?.strip_suffix(".jsonl").unwrap_or("");
        let mut dirs: Vec<&str> = Vec::new();
        for dir in [payload.get("session_id").and_then(Value::as_str).unwrap_or(""), stem] {
            if !dir.is_empty() && !dir.contains('/') && dir != "." && dir != ".." && !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        dirs.into_iter().map(|d| base.join(d).join("subagents")).collect()
    };
    Some(Caller { agent: agent.to_owned(), roots })
}

/// Every meta file under one root: its own `agent-*.meta.json` and each `workflows/<run>/`'s. A root that does not
/// exist is an empty forest; one that will not list is None (unknown, never zero).
fn metas(root: &Path) -> Option<Vec<PathBuf>> {
    let list = |dir: &Path| -> Option<Vec<PathBuf>> {
        match std::fs::read_dir(dir) {
            Ok(entries) => Some(
                entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("agent-") && n.ends_with(".meta.json")))
                    .collect(),
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Vec::new()),
            Err(_) => None,
        }
    };
    let mut out = list(root)?;
    match std::fs::read_dir(root.join("workflows")) {
        Ok(runs) => {
            for run in runs.flatten() {
                out.extend(list(&run.path())?);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    Some(out)
}

fn meta(path: &Path) -> Option<Map<String, Value>> {
    serde_json::from_slice::<Value>(&read_regular(path).ok()?).ok()?.as_object().cloned()
}

fn spawn_depth(caller: &Caller) -> Option<i64> {
    let leaf = format!("agent-{}.meta.json", caller.agent);
    caller.roots.iter().find_map(|root| {
        let mut paths = vec![root.join(&leaf)];
        paths.extend(metas(root).unwrap_or_default().into_iter().filter(|p| p.file_name().is_some_and(|n| n == leaf.as_str())));
        paths.iter().find_map(|p| meta(p)?.get("spawnDepth")?.as_i64().filter(|d| *d >= 1))
    })
}

fn live_children(caller: &Caller) -> Option<i64> {
    let mut live = 0;
    for root in &caller.roots {
        for path in metas(root)? {
            let Some(rec) = meta(&path) else { continue };
            if rec.get("parentAgentId").and_then(Value::as_str) == Some(caller.agent.as_str()) && rec.get("finished") != Some(&Value::Bool(true)) {
                live += 1;
            }
        }
    }
    Some(live)
}

pub fn nested(settings: &BTreeMap<String, Value>, payload: &Map<String, Value>) -> Option<String> {
    let tool = payload.get("tool_name").and_then(Value::as_str)?;
    // Devin's record says no depth and no parent, so its helper's spawn is refused by the depth line. The published hold does
    // not name its tool: no Devin payload names an agent, so the client could match none.
    if !DELEGATION_TOOLS.contains(&tool) && tool != fleetd_seats::seathooks::DEVIN_SPAWN {
        return None;
    }
    if !payload.get("agent_id").and_then(Value::as_str).is_some_and(|a| !blank(a)) {
        return None;
    }
    if !armed(settings) {
        return None;
    }
    let budget = budget(settings);
    if budget.width == 0 {
        return Some(children_refusal(None, 0, tool));
    }
    if tool == "Workflow" {
        return Some(workflow_refusal(tool));
    }
    let Some(caller) = caller(payload) else { return Some(depth_refusal(None, budget.depth, tool)) };
    match spawn_depth(&caller) {
        Some(depth) if depth < budget.depth => {}
        depth => return Some(depth_refusal(depth, budget.depth, tool)),
    }
    match live_children(&caller) {
        Some(n) if n < budget.width => None,
        n => Some(children_refusal(n, budget.width, tool)),
    }
}

fn document_for(is_armed: bool, budget: Budget) -> Value {
    let mut holds = Vec::new();
    if is_armed {
        let tools = DELEGATION_TOOLS.join(" or ");
        let why = if budget.width == 0 {
            children_refusal(Some(0), 0, &tools)
        } else {
            format!(
                "{tools} called from a subagent while fleetd did not answer: the spawn budget ({MAX_CHILDREN_KEY} = {}, \
                 {MAX_DEPTH_KEY} = {}) is judged from harness records only fleetd reads, so with fleetd down no nested \
                 spawn is admitted. {CURE}",
                budget.width, budget.depth
            )
        };
        holds.push(json!({
            "name": "nested-spawn",
            "event": "PreToolUse",
            "when": [{"field": "tool_name", "in": DELEGATION_TOOLS}, {"field": "agent_id", "nonblank": true}],
            "stderr": format!("{ARGV_GUARD_PREFIX}{why} (fleetd did not answer; this denial always holds: \
                               rust/crates/fleetd-hooks/src/holds.rs)\n"),
        }));
    }
    // No tool is named: the field is a shell's in every harness, whatever it calls that tool. Grok's own key is camel-case.
    let pushes: Vec<Value> = ["tool_input.command", "toolInput.command"]
        .iter()
        .map(|field| {
            json!({
                "name": "unjudged-push",
                "event": "PreToolUse",
                "when": [{"field": field, "runs": [["git", "push"], ["git", "subtree", "push"]]}],
                "stderr": format!("{ARGV_GUARD_PREFIX}fleet could not judge this push: its front did not answer. The hold lifts by \
                                   itself when the front answers, so run the same command again a moment later \
                                   (rust/crates/fleetd-hooks/src/holds.rs)\n"),
            })
        })
        .collect();
    json!({"format": FORMAT, "holds": holds, "more_holds": pushes, "undecided": []})
}

/// Whether `hold` refuses this call: the reference reading of the data the client applies (holds.go `holdMatches`).
pub fn matches(hold: &Value, event: &str, payload: &Map<String, Value>) -> bool {
    if hold.get("event").and_then(Value::as_str) != Some(event) {
        return false;
    }
    let Some(when) = hold.get("when").and_then(Value::as_array) else { return false };
    when.iter().all(|clause| {
        let field = clause.get("field").and_then(Value::as_str).unwrap_or("");
        let mut value = Some(payload);
        let mut leaf: Option<&Value> = None;
        for part in field.split('.') {
            leaf = value.and_then(|m| m.get(part));
            value = leaf.and_then(Value::as_object);
        }
        let Some(text) = leaf.and_then(Value::as_str) else { return false };
        if let Some(list) = clause.get("in").and_then(Value::as_array) {
            list.iter().any(|v| v.as_str() == Some(text))
        } else {
            clause.get("nonblank") == Some(&Value::Bool(true)) && !blank(text)
        }
    })
}

/// What a document is built from: the spawn budget and whether `subagent-cap` is armed.
type Source = (Budget, bool);

#[derive(Default)]
struct PublishState {
    seen: Option<Source>,
    /// True while one thread owns disk publishing; never held across the `state` mutex.
    writing: bool,
    /// Latest source seen by a concurrent non-forced `refresh` while `writing` was true: the active writer loops until
    /// `pending` is `None` before clearing `writing`.
    pending: Option<Source>,
}

struct WritingGuard<'a> {
    publisher: &'a Publisher,
    active: bool,
}

impl Drop for WritingGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut st = self.publisher.state.lock().unwrap_or_else(|e| e.into_inner());
            st.writing = false;
            self.publisher.done.notify_all();
        }
    }
}

/// The writer of one state root's document: its target and the source key it last wrote from (a cache, never a binding).
pub struct Publisher {
    target: PathBuf,
    state: Mutex<PublishState>,
    done: Condvar,
    #[cfg(test)]
    on_publish: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

impl Publisher {
    /// Publish into `state_root` (the socket's grandparent).
    pub fn at(state_root: &Path) -> Publisher {
        Publisher {
            target: state_root.join(FILE),
            state: Mutex::new(PublishState::default()),
            done: Condvar::new(),
            #[cfg(test)]
            on_publish: None,
        }
    }

    /// The file this publisher writes.
    pub fn path(&self) -> &Path {
        &self.target
    }

    /// Write the document when its source moved or the file is gone (always when `force`). True when it wrote. Never
    /// fails: a hook calls it, and a failed publish leaves the last document and retries on the next call.
    pub fn refresh(&self, force: bool, settings: &BTreeMap<String, Value>) -> bool {
        // The source is read before the lock: a hook call takes it, so it holds no work a concurrent call would wait on.
        let initial_key: Source = (budget(settings), armed(settings));
        let initial_present = self.target.exists();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !force && !st.writing && st.pending.is_none() && st.seen.as_ref() == Some(&initial_key) && initial_present {
                return false;
            }
            if !force && st.writing {
                // Another call is publishing now: hand it our latest source so the document converges without
                // making this hook call wait on disk I/O.
                st.pending = Some(initial_key);
                return false;
            }
            while st.writing {
                st = self.done.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            st.writing = true;
        }
        let mut guard = WritingGuard { publisher: self, active: true };
        let mut wrote_any = false;
        let mut cur_key = initial_key;
        let mut cur_force = force;
        let mut cur_present = Some(initial_present);
        loop {
            let present = cur_present.take().unwrap_or_else(|| self.target.exists());
            let already = !cur_force && present && {
                self.state.lock().unwrap_or_else(|e| e.into_inner()).seen.as_ref() == Some(&cur_key)
            };
            if !already {
                if let Ok(mut bytes) = serde_json::to_vec_pretty(&document_for(cur_key.1, cur_key.0)) {
                    bytes.push(b'\n');
                    if fleetd_infra::fs::read_regular(&self.target).is_ok_and(|held| held == bytes) {
                        self.state.lock().unwrap_or_else(|e| e.into_inner()).seen = Some(cur_key);
                    } else {
                        #[cfg(test)]
                        if let Some(hook) = &self.on_publish {
                            hook();
                        }
                        if replace_atomic(&self.target, &bytes, ReplaceOptions { mode: 0o600 }).is_ok() {
                            self.state.lock().unwrap_or_else(|e| e.into_inner()).seen = Some(cur_key);
                            wrote_any = true;
                        }
                    }
                }
            }
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(next) = st.pending.take() {
                cur_key = next;
                cur_force = false;
                continue;
            }
            st.writing = false;
            guard.active = false;
            self.done.notify_all();
            break;
        }
        wrote_any
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    #[test]
    fn concurrent_refresh_with_newer_source_does_not_leave_stale_document_on_disk() {
        let root = std::env::temp_dir().join(format!("g5-holds-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join("state");
        std::fs::create_dir_all(&state).unwrap();

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let fired = AtomicBool::new(false);
        let release_rx = Mutex::new(release_rx);
        let mut publisher = Publisher::at(&state);
        publisher.on_publish = Some(Arc::new(move || {
            if !fired.swap(true, Ordering::SeqCst) {
                let _ = entered_tx.send(());
                let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(10));
            }
        }));
        let publisher = Arc::new(publisher);

        let mut disarmed = BTreeMap::new();
        disarmed.insert(crate::chains::JUDGE_RUNGS_KEY.to_string(), json!(["probe"]));
        let mut armed_settings = BTreeMap::new();
        armed_settings.insert(crate::chains::JUDGE_RUNGS_KEY.to_string(), json!([SUBAGENT_CAP]));
        armed_settings.insert(MAX_CHILDREN_KEY.to_string(), json!(0));

        // Thread A starts publishing stale disarmed S1 and pauses inside on_publish right before replace_atomic.
        let a = {
            let p = Arc::clone(&publisher);
            let s1 = disarmed.clone();
            std::thread::spawn(move || p.refresh(false, &s1))
        };
        crate::testwait::until("thread A to enter publish", || entered_rx.recv().ok());

        // Invoke a concurrent non-forced refresh B with armed S2 (the standing ban, width 0).
        let (b_tx, b_rx) = mpsc::channel();
        let b = {
            let p = Arc::clone(&publisher);
            let s2 = armed_settings.clone();
            std::thread::spawn(move || {
                let wrote = p.refresh(false, &s2);
                let _ = b_tx.send(wrote);
            })
        };
        // B must return without waiting on A's blocked I/O. The wait is for B's own answer, not for a time this test
        // guessed: a loaded box only makes it late, and a red here still means B did block on A.
        let b_wrote = crate::testwait::until("concurrent refresh B to answer without blocking on A", || b_rx.recv().ok());
        assert!(!b_wrote, "B leaves publishing to active writer A");
        b.join().unwrap();

        // Release A and wait for it to finish.
        let _ = release_tx.send(());
        assert!(a.join().unwrap(), "A published");

        let on_disk: Value = serde_json::from_slice(&std::fs::read(publisher.path()).unwrap()).unwrap();
        let names: Vec<&str> = on_disk["holds"].as_array().unwrap().iter().filter_map(|h| h["name"].as_str()).collect();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(
            names,
            vec!["nested-spawn"],
            "hook-holds.json must converge to newer S2 instead of staying stuck on stale S1: {on_disk}"
        );
    }
}
