//! What a hook call leaves in the seat's own records once its answer has left: one implementation per event (gen3
//! fleetd/hooks/settle.py, the native half in rust/crates/fleetd-hooks/src/settle.rs).
//!
//! THE BOUNDARY, gen3's two halves (codex's ruling 12-04 00:55Z, (4) and (5)). The answer-commit records ([`committed`]: a
//! tool's open and close, the prompt's turn opening, a StopFailure's turn end) are written with the answer, before it is
//! written, as gen3's bodies and its native host write them; a call answered past its deadline commits none. Everything
//! gen3 runs as `caller.after` (the rules' `Phase::After` effects, a Stop's turn end, the record rung's record) is staged
//! as a [`Settlement`] and settled only once the front has written the whole answer to the caller's socket (fleetd-front
//! server.rs, gen3 fleetd/server.py:1368-1382 `_after`). A write that failed settles none of it: what it staged is dropped
//! and never replayed (gen3 caller.py:166-181).
//!
//! THE CALL. Its id is gen3's (claims.rs:149-167 `call_id_for_request`): the client's `attempt` names one invocation and
//! is never a settlement signal. A tool is opened and closed by its session and `tool_use_id`, so a PostToolUse of
//! another session cannot close it, and a close that arrives before its open is remembered (closed-tools.json) so the late
//! open records nothing (gen3 pretool.py:30-110).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fleetd_infra::fs::{read_regular, replace_unsynced, LockGuard, ReplaceOptions};
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::{Map, Value};

use crate::effects::ValidatedEffect;
use crate::Event;
pub(super) use fleetd_infra::pyjson::truthy_opt as py_truthy;

pub mod afterfx;
pub mod directives;
mod fabbind;
pub mod firelog;
pub mod friction;
pub mod intent;
pub(crate) mod lifecycle;
pub mod prompt;
pub mod record;
pub mod runtime_session;
pub mod saiddone;
pub(crate) mod owner_provenance;
pub mod ownerask;
pub(crate) mod ownerwords;
pub mod owed;
pub(crate) mod posture;
pub mod stopreads;
pub(crate) mod turn_door;
mod workingset;

const SEEN_DIR_KEY: &str = "inject.seen_dir";

/// Resolve a directory setting (catalog default if absent/empty), expanding `{global}`, `{fleet}` and leading `~/`.
pub(crate) fn expand_dir(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    daemon_home: Option<&str>,
    key: &str,
    fallback: Option<&str>,
) -> PathBuf {
    let raw = [settings.get(key), crate::facts::catalog_default(key)]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find(|s| !s.trim().is_empty())
        .or(fallback)
        .expect("the compiled Fleet catalog names the directory setting default");
    let fleet = global_dir.parent().unwrap_or(global_dir);
    let expanded = raw
        .replace("{global}", &global_dir.to_string_lossy())
        .replace("{fleet}", &fleet.to_string_lossy());
    if let Some(rest) = expanded.strip_prefix("~/") {
        let home = daemon_home
            .filter(|s| !s.is_empty())
            .map(std::ffi::OsString::from)
            .or_else(|| std::env::var_os("HOME").filter(|s| !s.is_empty()));
        if let Some(mut home) = home {
            home.push("/");
            home.push(rest);
            return PathBuf::from(home);
        }
    }
    PathBuf::from(expanded)
}

/// The seen ledger shared by SessionStart and UPS.
pub(crate) fn inject_seen_dir(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    daemon_home: Option<&str>,
) -> PathBuf {
    expand_dir(global_dir, settings, daemon_home, SEEN_DIR_KEY, None)
}

/// The events a settlement writes records for (gen3 settle.py `EVENTS`); `hook.after` refuses any other as not settled.
pub const EVENTS: &[Event] = &[
    Event::Stop,
    Event::StopFailure,
    Event::PreToolUse,
    Event::PostToolUse,
    Event::PostToolUseFailure,
    Event::UserPromptSubmit,
];

/// `pretool.GUARDED`: the installed guard's own matcher, the tools tracked in in-flight-tools.json.
pub const GUARDED: &[&str] = &[
    "Bash", "Monitor", "Read", "read_file", "view_file", "Write", "Edit", "MultiEdit", "NotebookEdit", "Agent", "Task",
    "Workflow", "Skill", "SendMessage", "TaskStop", "Grep", "Glob",
];

const INFLIGHT_FILE: &str = "in-flight-tools.json";
const CLOSED_FILE: &str = "closed-tools.json";
/// `pretool.CLOSED_KEEP`: the guarded calls remembered as left before their open.
const CLOSED_KEEP: usize = 32;
/// `tool_open`'s bound on the calls held in flight.
const INFLIGHT_KEEP: usize = 32;
/// `record.COUNTERS_LOCK_WAIT_S` and its step: the bounded flock every writer of a session's dir shares.
pub(super) const LOCK_WAIT: Duration = Duration::from_secs(1);
pub(super) const LOCK_STEP: Duration = Duration::from_millis(5);

/// One answered call, staged until its answer has left.
#[derive(Clone, Debug)]
pub struct Settlement {
    pub call_id: String,
    pub event: Event,
    pub payload: Map<String, Value>,
    /// The answer as written: its stdout, its stderr, and its exit.
    pub action: String,
    pub stderr: String,
    pub exit: i64,
    /// The rules refused the call (a deny rendered as JSON at exit 0 included).
    pub denied: bool,
    /// When the answer was made, as an epoch: the edges it writes carry the answer's time.
    pub at: f64,
    /// The rules' effect batch, in order: its `Phase::After` effects run at settlement under their batch index.
    pub after: Vec<ValidatedEffect>,
    /// What the friction ledger counts of the rules' answers, written with the answer ([`friction::committed`]).
    pub friction: friction::Tally,
    /// What a live Stop read, kept for the Stop reads ledger ([`stopreads::record`]); none when the ledger is off.
    pub reads: Option<std::sync::Arc<stopreads::ReadsRec>>,
    /// The seat the caller's own environment names (`home.chat_name`: FLEET_CHAT_NAME), for what settlement writes per seat.
    pub chat_name: Option<String>,
    /// The chat store this call's facts read (`crate::facts::call_chat_dir`), where its owed-ask ledger work lands
    /// ([`owed`]); none for an answer made elsewhere.
    pub chat_dir: Option<PathBuf>,
    /// The natively joined caller's canonical session (its key's session, [`runtime_session::canonical_of`]), whose
    /// runtime-session link this call's harness session re-points once the answer has left ([`after`]); none for a
    /// caller no native key proves and for an answer made elsewhere.
    pub canonical: Option<String>,
}

/// gen3 `claims.call_id_for_request`: UserPromptSubmit prefers the client's attempt, every other event its prompt id
/// first; then `<event>[:<session>]:attempt:<attempt>`; else an id minted for this call alone.
pub fn call_id(event: Event, attempt: Option<&str>, payload: &Map<String, Value>, minted: impl FnOnce() -> String) -> String {
    let text = |key: &str| payload.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    let attempt = attempt.filter(|a| valid_attempt(a));
    let name = event.as_str();
    if event != Event::UserPromptSubmit || attempt.is_none() {
        if let (Some(session), Some(prompt_id)) = (text("session_id"), text("prompt_id")) {
            return match text("prompt") {
                Some(prompt) => format!("{name}:{}", prompt_call_key(session, Some(prompt_id), prompt)),
                None => format!("{name}:{session}:{prompt_id}"),
            };
        }
    }
    match (attempt, text("session_id")) {
        (Some(a), Some(session)) => format!("{name}:{session}:attempt:{a}"),
        (Some(a), None) => format!("{name}:attempt:{a}"),
        (None, _) => format!("{name}:minted:{}", minted()),
    }
}

/// A settlement's own identity for its after-work gate and effect receipts: its claims `call_id` with the first 16 hex of
/// the sha256 of the call's payload (gen3 d62a311a0de4's working-set op key, `workingset:{sid}:{tid}:{digest}`, and its
/// sibling f4aa63929 keying the after journal `{id}#{digest}` — gen5 settles all of a call's after-work behind one gate,
/// so the two land as one key). The claims id is turn-constant for a prompt-bearing turn ([`call_id`] prefers the turn's
/// `prompt_id` for every non-UserPromptSubmit event), so two distinct tool calls in one turn share it; keyed on the id
/// alone the second call's after-work (its working-set row, its `set_state`) is read as a retry and dropped, the
/// double-fire d62a311 cured, here on the `prompt_id` path. The call's own payload tells them apart: two calls that differ
/// are two, as the front appends them; a true retry carries the same payload and still settles once.
pub fn settle_key(call_id: &str, payload: &Map<String, Value>) -> String {
    match fleetd_infra::json::encode(payload) {
        Ok(bytes) => format!("{call_id}#{}", &fleetd_infra::crypto::sha256_hex(&bytes)[..16]),
        Err(_) => call_id.to_string(),
    }
}

/// gen3 `claims::valid_attempt`: 1..=64 of [0-9A-Za-z_-].
fn valid_attempt(a: &str) -> bool {
    (1..=64).contains(&a.len()) && a.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// gen3 `settle_batch5_wired::prompt_call_key`: a queued prompt reuses the running turn's prompt id with its own text.
fn prompt_call_key(session: &str, prompt_id: Option<&str>, prompt: &str) -> String {
    let digest = fleetd_infra::crypto::sha256_hex(prompt.as_bytes());
    match prompt_id {
        Some(pid) => format!("{session}:{pid}:{}", &digest[..16]),
        None => format!("{session}:{digest}"),
    }
}

/// `settle.blocks`: exit 2, or a JSON decision that blocks or denies.
pub fn blocks(out: &str, code: i64) -> bool {
    if code == 2 {
        return true;
    }
    let text = out.trim();
    if !text.starts_with('{') {
        return false;
    }
    let Ok(Value::Object(doc)) = fleetd_infra::json::decode::<Value>(text.as_bytes()) else {
        return false;
    };
    doc.get("decision").and_then(Value::as_str) == Some("block")
        || doc.get("continue") == Some(&Value::Bool(false))
        || doc
            .get("hookSpecificOutput")
            .and_then(|s| s.get("permissionDecision"))
            .and_then(Value::as_str)
            == Some("deny")
}

/// The records gen3 commits WITH the answer, before it is written: the PreToolUse body opens its allowed guarded tool
/// (pretool.py:139-150 `body` -> settle.pre_tool), PostToolUse closes it before it is judged (pretool.py:125-133
/// `post_body`), the prompt's body opens its turn (settle.py:197-219, "inside _whisper.gather"), and a StopFailure's body
/// closes the turn on its error (stop.py:102); and the judge body's friction rows (judge.py:497-514, [`friction`]). gen3's
/// native host commits the same with its answer. A call answered
/// past its deadline commits none (it is answered hook_deadline). Fail-open: a record that cannot be written is lost,
/// never the answer.
pub fn committed(env: &record::Env<'_>, s: &Settlement) {
    committed_inner(env, s, false);
}

fn committed_inner(env: &record::Env<'_>, s: &Settlement, check_closed: bool) {
    let global_dir = env.global_dir;
    let why_max = env.settings.get("friction.why_max_chars").and_then(Value::as_u64).unwrap_or(240) as usize;
    friction::committed(global_dir, s, why_max);
    intent::committed(env, s);
    let text = |key: &str| s.payload.get(key).and_then(Value::as_str).unwrap_or("");
    let session = text("session_id");
    let tool = Some(text("tool_name")).filter(|t| !t.is_empty()).unwrap_or_else(|| text("tool"));
    match s.event {
        Event::PreToolUse if s.exit == 0 && !s.denied && !blocks(&s.action, s.exit) && GUARDED.contains(&tool) => {
            tool_open(global_dir, session, tool, text("tool_use_id"), s.at, check_closed);
        }
        Event::PostToolUse | Event::PostToolUseFailure => tool_close(global_dir, session, tool, text("tool_use_id")),
        Event::StopFailure if !s.payload.get("agent_id").is_some_and(truthy) => {
            let text = s.payload.get("last_assistant_message").filter(|v| truthy(v)).or(s.payload.get("error_details"));
            let failure = Failure { error: s.payload.get("error"), text, prompt: s.payload.get("prompt_id") };
            turn_close(global_dir, session, Some(&failure), s.at);
            clear_tools(global_dir, session, s.at);
        }
        Event::UserPromptSubmit if !blocks(&s.action, s.exit) => turn_open(global_dir, &s.payload, s.at),
        _ => {}
    }
}

/// The event's records once its answer has left (gen3 caller.after): a Stop that lets the turn end closes it and clears
/// its tools (settle.py:60-97 `stop` -> `_turn_ended`), then said-done's record of the turn (`saiddone.at_stop`, the
/// settle pack's `saiddone_record`, [`saiddone::record`]); a settle pack's fault leaves its breadcrumb
/// ([`saiddone::swallow_logged`]). First, a natively joined seat's runtime-session link follows the harness session this
/// call came from (gen3 policy.py `_observe` -> `record.note_runtime_session`, [`runtime_session::note`]).
pub fn after(global_dir: &Path, s: &Settlement) {
    // A subagent's call (its payload names an agent_id) speaks for the subagent, never for the seat's own harness session:
    // noting it would move the seat's link onto the subagent's (neon 7dba10bb P1).
    let subagent = s.payload.get("agent_id").is_some_and(truthy);
    if let (false, Some(canonical), Some(runtime)) = (subagent, s.canonical.as_deref(), s.payload.get("session_id").and_then(Value::as_str)) {
        runtime_session::note(global_dir, canonical, runtime);
    }
    let ends = s.event == Event::Stop && !blocks(&s.action, s.exit);
    if ends {
        let session = s.payload.get("session_id").and_then(Value::as_str).unwrap_or("");
        turn_close(global_dir, session, None, s.at);
        clear_tools(global_dir, session, s.at);
    }
    for effect in &s.after {
        match effect.op.as_str() {
            saiddone::RECORD if ends => saiddone::record(global_dir, effect),
            saiddone::SWALLOW => saiddone::swallow_logged(global_dir, effect),
            _ => {}
        }
    }
}

/// Both halves, for an answer made elsewhere and already gone (`hook.after`, gen3 settle.py `_after_only_inner`).
pub fn records(env: &record::Env<'_>, s: &Settlement) {
    committed_inner(env, s, true);
    after(env.global_dir, s);
}

/// The `record_event` writes settlement makes itself, with the call in hand (the effect sink sees no payload): the
/// `record` rung's three (rules/record.ts), gen3's `post_record` (settle.py:146-170).
const RUNG_WRITES: &[&str] = &["record", "firelog.followed", "fabbind.observe"];

/// Whether settlement owns an effect, so the executor skips it: the record rung's writes ([`RUNG_WRITES`]), made once the
/// answer has left, a rule's `friction_record`, written with the answer ([`friction::committed`]), a prompt's
/// rendered sample ([`prompt::WHISPER_AFTER`]), which its ledgers carry once the answer has left ([`prompt::record`]),
/// and a Stop's said-done record and a breadcrumb, written once it has left ([`after`]).
pub fn owns(effect: &ValidatedEffect) -> bool {
    friction::owns(effect)
        || intent::owns(effect)
        || owed::owns(effect)
        || effect.op == crate::powercompact::PRECOMPACT
        || effect.op == crate::powercompact::CONSUME
        || effect.op == crate::powercompact::SCORE
        || effect.op == crate::powercompact::RULES_FILE
        || effect.op == prompt::WHISPER_AFTER
        || effect.op == saiddone::RECORD
        || effect.op == saiddone::SWALLOW
        || effect.op == "hubcost_trap"
        || effect.op == "record_event" && effect.args.get("name").and_then(Value::as_str).is_some_and(|n| RUNG_WRITES.contains(&n))
}

/// The rungs' writes this settlement owns (`owns`), in the batch's order, once a tool call's answer has left: its record
/// (counters, edit logs, working set, tool signals), whether it followed a note the turn fired, the fab binding sensor;
/// and an answered prompt's three ledgers ([`prompt::record`]).
/// What ONE response holds, settled by that response whether or not its logical call's after-work already ran (two
/// answers to one attempt settle the call once, `HooksDuty::first_after`): a carried fold's generation, consumed when
/// the answer reached the seat, released for the next start when it did not; and that fold's score, written as its one
/// terminal row under the front's state root only when the answer reached the seat (crate::powercompact).
pub fn answered(env: &record::Env<'_>, s: &Settlement, delivered: bool, fold_wait: std::time::Duration) {
    for effect in s.after.iter().filter(|e| e.op == crate::powercompact::CONSUME) {
        if delivered {
            crate::powercompact::settle_consume(env.global_dir, effect);
        } else {
            crate::powercompact::release(env.global_dir, effect);
        }
    }
    for effect in s.after.iter().filter(|e| e.op == crate::powercompact::SCORE && delivered) {
        crate::powercompact::settle_score(env.state_root, effect, fold_wait);
    }
}

/// Whether a front state root is bound (`HooksDuty::at_state_root`): the fold fallback is written only where the kept
/// client reads it, never into the global dir an unbound duty stands in with (gen3: an unbound root writes nothing).
fn fallback_bound(env: &record::Env<'_>) -> bool {
    env.state_root != env.global_dir
}

/// `key` is the settlement's after-work key ([`settle_key`]): the record's counters rewrite carries it as its
/// `fx-applied` mark, so a settlement re-driven after a restart counts its call edge once (gen3 d0d0ec87221e), and a
/// failed counters commit fails the record as gen3's journaled `post_record` failed its entry for the next drain.
pub fn rung_writes(env: &record::Env<'_>, s: &Settlement, key: Option<&str>) -> Result<(), String> {
    if s.event == Event::Stop {
        stopreads::record(env, s);
        autofold_turn_ended(env, s);
        return Ok(());
    }
    if s.event == Event::UserPromptSubmit {
        prompt::record(env, s);
        // A prompt that goes on to the seat publishes its owner-question reads (gen3 settle.prompt_open).
        if !blocks(&s.action, s.exit) && !s.denied {
            ownerwords::record(env, s);
            ownerask::publish(env, s, s.chat_name.as_deref());
            directives::bind_prompt(env, s);
            // The session's fold fallback, current for a fold the front will not answer (gen3 publish_carry).
            if fallback_bound(env) {
                crate::powercompact::fallback::after_prompt(env.state_root, env.global_dir, env.settings, &s.payload, s.chat_name.as_deref());
            }
        }
        return Ok(());
    }
    if s.event == Event::PreCompact {
        prompt::precompact_reset(env, s);
    }
    // A compaction's capture (crate::powercompact), once the answer has left; a carried fold settles by its response
    // ([`answered`]).
    for effect in s.after.iter().filter(|e| e.op == crate::powercompact::PRECOMPACT) {
        crate::powercompact::settle_precompact(env.global_dir, env.settings, effect);
        if fallback_bound(env) {
            crate::powercompact::fallback::after_precompact(env.state_root, env.global_dir, env.settings, effect);
        }
    }
    // A power-compact start's own rules restore and pointer, written to the fold fallback once its answer has left
    // (gen3 f3ad2b5c3eac start_answer's settle write), generation-ordered so an older publish cannot land over it.
    for effect in s.after.iter().filter(|e| e.op == crate::powercompact::RULES_FILE) {
        if fallback_bound(env) {
            let text = |k: &str| effect.args.get(k).and_then(Value::as_str).unwrap_or("");
            crate::powercompact::fallback::publish_pointer(
                &crate::powercompact::fallback::folder(env.state_root),
                text("session"),
                text("rules"),
                effect.args.get("generation").and_then(Value::as_i64).unwrap_or_default().max(0) as u64,
            );
        }
    }
    if !matches!(s.event, Event::PostToolUse | Event::PostToolUseFailure) {
        return Ok(());
    }
    owed::work(env.global_dir, s);
    let mut payload = s.payload.clone();
    if !payload.get("hook_event_name").is_some_and(truthy) {
        payload.insert("hook_event_name".into(), Value::String(s.event.as_str().to_string()));
    }
    for effect in s.after.iter().filter(|e| owns(e)) {
        match effect.args.get("name").and_then(Value::as_str) {
            Some("record") => {
                // The seat's tool mix (fleetd_seats::toolmix) counts a call once its counters committed: one fold of a
                // bounded file per call, lost (never doubled) when it cannot be written.
                if let (Some(mix), Some(seat)) = (record::record(env, &payload, s.at, key)?, s.chat_name.as_deref()) {
                    let _ = fleetd_seats::toolmix::note(env.global_dir, &record::toolmix_knobs(env), seat, s.at, mix.pa, mix.grep);
                }
            }
            Some("firelog.followed") => firelog::followed(env, &payload),
            Some("fabbind.observe") => fabbind::observe(env, &payload, s.at),
            _ => {}
        }
    }
    Ok(())
}

/// Gen3 `stop._fold_due` -> `autofold.Pass.fire` -> `Watch.run`: a non-blocking Stop for a named seat wakes the
/// turn-end autofold sweep when `compaction.fold_auto` (default true) or `compaction.fold_seat_words` is set,
/// ensuring the three sweep latches exist on disk without overwriting pre-existing state. Fail-open.
fn autofold_turn_ended(env: &record::Env<'_>, s: &Settlement) {
    if blocks(&s.action, s.exit) || s.denied || !s.chat_name.as_deref().is_some_and(|n| !n.is_empty()) {
        return;
    }
    let fold_auto = env.settings.get("compaction.fold_auto").and_then(Value::as_bool).unwrap_or(true);
    let fold_words = env
        .settings
        .get("compaction.fold_seat_words")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if !fold_auto && !fold_words {
        return;
    }
    let state_dir = env.global_dir.join(".state");
    if std::fs::create_dir_all(&state_dir).is_err() {
        return;
    }
    let defaults = [
        ("autofold-gate.json", serde_json::json!({"moving": [], "stops": {}})),
        ("autofold-fill.json", serde_json::json!({})),
        ("autofold-decisions.json", serde_json::json!({})),
    ];
    for (name, doc) in defaults {
        let path = state_dir.join(name);
        if std::fs::symlink_metadata(&path).is_ok() {
            continue;
        }
        let Ok(_held) = LockGuard::exclusive_until(
            &state_dir.join(format!("{name}.lock")),
            Instant::now() + LOCK_WAIT,
            LOCK_STEP,
        ) else {
            continue;
        };
        if std::fs::symlink_metadata(&path).is_ok() {
            continue;
        }
        let body = format!("{}\n", pyjson::dumps_spaced(&PyJson::from(&doc)));
        let _ = atomic_write_no_sync(&path, body.as_bytes(), 0o600);
    }
}

/// `record.session_dir`: `<global>/.state/reflex-state/<session_key>`, the key [A-Za-z0-9_-] with every other char '_',
/// at most 80.
pub fn session_dir(global_dir: &Path, session: &str) -> PathBuf {
    let key: String = session
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .take(80)
        .collect();
    global_dir.join(".state").join("reflex-state").join(key)
}

/// `record._counters_locked`: the session dir itself, flocked, waited for at most a second; none skips the write.
pub(super) fn locked(sd: &Path) -> Option<LockGuard> {
    std::fs::create_dir_all(sd).ok()?;
    LockGuard::dir_until(sd, Instant::now() + LOCK_WAIT, LOCK_STEP).ok()
}

/// `pk.read_json(path, None)`: a missing, unreadable or torn file is none.
pub(super) fn read(path: &Path) -> Option<PyJson> {
    pyjson::loads(&String::from_utf8(read_regular(path).ok()?).ok()?)
}

/// A state log opened to append (created as `options` says), through fleetd-infra's no-follow open: a symlinked log is
/// none.
pub(super) fn append_to(path: &Path, options: &mut std::fs::OpenOptions) -> Option<std::fs::File> {
    fleetd_infra::fs::open_no_follow(path, options.append(true).create(true), false).ok()
}

/// A whole-file replace by one rename and never synced (gen3 `pk.atomic_write`, `chat_delivery.py:publish`): creates
/// missing parent directories as `pk.atomic_write` does (`os.makedirs(..., exist_ok=True)`), and omits the fsyncs that
/// stall per-call hook answers.
pub(crate) fn atomic_write_no_sync(path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    replace_unsynced(path, data, ReplaceOptions { mode }).map_err(std::io::Error::other)
}

/// `pk.write_json`: indent 2 and a newline, replaced whole by one rename and never synced, as gen3 writes it
/// (`pk.atomic_write`): these are per-call records, several on a hook's answer path, and two fsyncs each were most of
/// the answer-commit cost.
pub(super) fn write(path: &Path, doc: &PyJson) {
    let text = format!("{}\n", pyjson::dumps_indented(doc, 2));
    let _ = replace_unsynced(path, text.as_bytes(), ReplaceOptions { mode: 0o644 });
}

/// `pk.write_json` that reports the rename's failure: the commit point a journaled call edge fails on (gen3
/// d0d0ec87221e `post_record`'s `Err`), where [`write`]'s best-effort drop is right for every other record.
pub(super) fn write_checked(path: &Path, doc: &PyJson) -> Result<(), String> {
    let text = format!("{}\n", pyjson::dumps_indented(doc, 2));
    replace_unsynced(path, text.as_bytes(), ReplaceOptions { mode: 0o644 })
        .map_err(|e| format!("settle.write {}: {e:?}", path.display()))
}

/// `record._stamp`: a number, or a text that parses as one; anything else is 0.
pub(super) fn stamp_of(v: Option<&PyJson>) -> f64 {
    match v {
        Some(PyJson::Float(f)) => *f,
        Some(PyJson::Int(d)) => d.parse().unwrap_or(0.0),
        Some(PyJson::Str(s)) => s.trim().parse().ok().filter(|f: &f64| f.is_finite()).unwrap_or(0.0),
        _ => 0.0,
    }
}

fn stamp(entry: &PyJson) -> f64 {
    stamp_of(entry.get("at"))
}

pub(super) use crate::facts::truthy;

/// gen3 `pk.slug(s, cap=60)`: [A-Za-z0-9_-] kept, every other char '-', trimmed of '-', lowercased, capped at 60.
pub(crate) fn pk_slug(s: &str) -> String {
    let replaced: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' }).collect();
    let cut: String = replaced.trim_matches('-').to_ascii_lowercase().chars().take(60).collect();
    if cut.is_empty() {
        "default".to_string()
    } else {
        cut
    }
}

/// Python `str(v)` for a payload scalar (a container as its JSON).
pub(super) fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

pub(super) fn py_int(v: Option<&PyJson>) -> i64 {
    match v {
        Some(PyJson::Bool(b)) => i64::from(*b),
        Some(PyJson::Int(d)) => d.trim().parse().unwrap_or(0),
        Some(PyJson::Float(f)) => *f as i64,
        Some(PyJson::Str(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// A StopFailure's turn-end account (`settle.stop_failure`): its error, its text and its prompt id.
pub struct Failure<'a> {
    pub error: Option<&'a Value>,
    pub text: Option<&'a Value>,
    pub prompt: Option<&'a Value>,
}

const FAILURE_FIELDS: &[&str] = &["turn-ended-error", "turn-ended-text", "turn-ended-prompt"];

/// `record.turn_close`: the turn-end edge in counters.json, on the file's own evidence, never moving backwards.
pub fn turn_close(global_dir: &Path, session: &str, failure: Option<&Failure<'_>>, at: f64) {
    if session.is_empty() {
        return;
    }
    let sd = session_dir(global_dir, session);
    let path = sd.join("counters.json");
    if !path.exists() {
        return;
    }
    let Some(_held) = locked(&sd) else {
        return;
    };
    let Some(mut doc @ PyJson::Object(_)) = read(&path) else {
        return;
    };
    if stamp_of(doc.get("turn-ended-at")) >= at {
        return;
    }
    doc.set("turn-ended-at", PyJson::Float(at));
    if let PyJson::Object(pairs) = &mut doc {
        pairs.retain(|(k, _)| !FAILURE_FIELDS.contains(&k.as_str()));
    }
    if let Some(fail) = failure {
        let error = fail.error.filter(|v| truthy(v)).map_or_else(|| "unknown".to_string(), py_str);
        doc.set("turn-ended-error", PyJson::Str(error.chars().take(80).collect()));
        let text = fail.text.filter(|v| truthy(v)).map(py_str).unwrap_or_default();
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        doc.set("turn-ended-text", PyJson::Str(text.chars().take(400).collect()));
        if let Some(prompt) = fail.prompt.filter(|v| truthy(v)) {
            doc.set("turn-ended-prompt", PyJson::Str(py_str(prompt).chars().take(80).collect()));
        }
    }
    write(&path, &doc);
}

/// The `stop_turn_ended` op's sequence (`next_op_id`'s counter, gen3 `settle_batch2_wired.rs:43`).
static TURN_ENDED_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// `stop_turn_ended` (gen3 `settle_batch2_wired.rs:3045`; gen3 pushes the op only when
/// `judge.native_after_writes_batch2` is on, gen3 `policy.rs:2354`): the Stop's turn end, appended as one
/// canonical row (keys sorted, `at` rounded to 3 places, the `op_id` gen3's `next_op_id("turnend")` mints)
/// to `.state/turn-ended.jsonl`. gen3 journals the append through `WriteJournal`; the row is the ledger's
/// content, so the append writes it whole.
pub fn turn_ended(state_root: &Path, session: &str, seat: Option<&str>, at: f64) -> Result<(), String> {
    if session.is_empty() {
        return Ok(());
    }
    let dir = state_root.join(".state");
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let at = (at * 1000.0).round() / 1000.0;
    let seq = TURN_ENDED_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let op_id = format!("turnend-{}-{}-{seq}", std::process::id(), (at * 1e6) as u64);
    let row = serde_json::json!({"at": at, "event": "Stop", "op_id": op_id, "seat": seat.filter(|s| !s.is_empty())});
    crate::calibrate::append_jsonl(&dir.join("turn-ended.jsonl"), &[row])
        .map_err(|e| format!("turn-ended append: {e}"))?;
    Ok(())
}

/// `record.turn_open`: close the prior open turn and open this prompt's in counters.json, never moving backwards. A
/// subagent's prompt, a session id that is not one, or a transcript of another session opens nothing.
pub fn turn_open(global_dir: &Path, payload: &Map<String, Value>, at: f64) {
    if payload.contains_key("agent_id")
        || payload.get("hook_event_name").and_then(Value::as_str) != Some("UserPromptSubmit")
    {
        return;
    }
    let Some(sid) = payload.get("session_id").and_then(Value::as_str) else {
        return;
    };
    if sid.is_empty() || sid.len() > 80 || !sid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return;
    }
    let Some(prompt) = payload.get("prompt").and_then(Value::as_str) else {
        return;
    };
    if let Some(tp) = payload.get("transcript_path") {
        let base = tp.as_str().and_then(|tp| Path::new(tp).file_name()).and_then(|n| n.to_str());
        if base != Some(format!("{sid}.jsonl").as_str()) {
            return;
        }
    }
    let notice = i64::from(prompt.trim_start().starts_with("<task-notification>"));
    let sd = session_dir(global_dir, sid);
    let Some(_held) = locked(&sd) else {
        return;
    };
    let path = sd.join("counters.json");
    let mut doc = if path.exists() {
        match read(&path) {
            Some(doc @ PyJson::Object(_)) => doc,
            _ => return,
        }
    } else {
        PyJson::Object(Vec::new())
    };
    if stamp_of(doc.get("turn-opened-at")) >= at {
        return;
    }
    // `record._closed`: the open turn closing counts as stalled unless it moved forward, was a notice, or made no call.
    let mut stalled = py_int(doc.get("stalled-turns").filter(|v| py_truthy(Some(v))));
    if py_truthy(doc.get("turn-open")) {
        if py_truthy(doc.get("turn-forward")) {
            stalled = 0;
        } else if !py_truthy(doc.get("turn-notice")) && py_int(doc.get("turn-calls")) != 0 {
            stalled += 1;
        }
    }
    doc.set("stalled-turns", PyJson::int(stalled));
    doc.set("turn-open", PyJson::int(1));
    doc.set("turn-calls", PyJson::int(0));
    doc.set("turn-forward", PyJson::int(0));
    doc.set("turn-notice", PyJson::int(notice));
    doc.set("turn-opened-at", PyJson::Float(at));
    write(&path, &doc);
}

/// `pretool.tool_open`: an allowed guarded call in flight, skipping calls already in `closed-tools.json`
/// when `check_closed` is set (`hook.after` async settlement, gen3 `pretool.py:32-51` `at is not None`).
pub fn tool_open(global_dir: &Path, session: &str, tool: &str, tool_id: &str, at: f64, check_closed: bool) {
    if session.is_empty() || tool.is_empty() || tool_id.is_empty() {
        return;
    }
    let sd = session_dir(global_dir, session);
    let Some(_held) = locked(&sd) else {
        return;
    };
    if check_closed {
        if let Some(PyJson::Array(left)) = read(&sd.join(CLOSED_FILE)) {
            if left.iter().any(|t| t.as_str() == Some(tool_id)) {
                return;
            }
        }
    }
    let path = sd.join(INFLIGHT_FILE);
    let mut inflight = match read(&path) {
        Some(doc @ PyJson::Object(_)) => doc,
        _ => PyJson::Object(Vec::new()),
    };
    inflight.set(tool_id, PyJson::obj([("tool", PyJson::str(tool)), ("at", PyJson::Float(at))]));
    if let PyJson::Object(pairs) = &mut inflight {
        if pairs.len() > INFLIGHT_KEEP {
            pairs.sort_by(|a, b| stamp(&a.1).total_cmp(&stamp(&b.1)));
            pairs.drain(..pairs.len() - INFLIGHT_KEEP);
        }
    }
    write(&path, &inflight);
}

/// `pretool.tool_close`: the call leaves the in-flight set; a guarded call not in flight yet is remembered as left.
pub fn tool_close(global_dir: &Path, session: &str, tool: &str, tool_id: &str) {
    if session.is_empty() || tool_id.is_empty() {
        return;
    }
    let sd = session_dir(global_dir, session);
    let path = sd.join(INFLIGHT_FILE);
    let guarded = GUARDED.contains(&tool);
    if !path.exists() && !(guarded && sd.is_dir()) {
        return;
    }
    let Some(_held) = locked(&sd) else {
        return;
    };
    match read(&path) {
        Some(PyJson::Object(mut pairs)) if pairs.iter().any(|(k, _)| k == tool_id) => {
            pairs.retain(|(k, _)| k != tool_id);
            write(&path, &PyJson::Object(pairs));
        }
        _ if guarded => left(&sd, tool_id),
        _ => {}
    }
}

/// `pretool._left`: `tool_id` among the last CLOSED_KEEP guarded calls that left before they were opened. Under the lock.
fn left(sd: &Path, tool_id: &str) {
    let path = sd.join(CLOSED_FILE);
    let mut kept: Vec<PyJson> = match read(&path) {
        Some(PyJson::Array(items)) => items
            .into_iter()
            .map(|t| match t {
                PyJson::Str(s) => s,
                other => pyjson::dumps(&other),
            })
            .filter(|t| t != tool_id)
            .map(PyJson::Str)
            .collect(),
        _ => Vec::new(),
    };
    if kept.len() >= CLOSED_KEEP {
        kept.drain(..kept.len() + 1 - CLOSED_KEEP);
    }
    kept.push(PyJson::str(tool_id));
    write(&path, &PyJson::Array(kept));
}

/// `pretool.clear_tools`: the turn ended at `at`; a call opened after it is the next turn's and stays.
pub fn clear_tools(global_dir: &Path, session: &str, at: f64) {
    if session.is_empty() {
        return;
    }
    let sd = session_dir(global_dir, session);
    let path = sd.join(INFLIGHT_FILE);
    if !path.exists() {
        return;
    }
    let Some(_held) = locked(&sd) else {
        return;
    };
    let kept = match read(&path) {
        Some(PyJson::Object(pairs)) => pairs
            .into_iter()
            .filter(|(_, v)| matches!(v, PyJson::Object(_)) && stamp(v) > at)
            .collect(),
        _ => Vec::new(),
    };
    write(&path, &PyJson::Object(kept));
}
