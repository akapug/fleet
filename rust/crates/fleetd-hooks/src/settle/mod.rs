
use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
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
#[path = "friction_rows.rs"]
pub mod friction;
pub mod intent;
pub(crate) mod lifecycle;
pub(crate) mod notary;
pub mod prompt;
pub mod record;
pub mod runtime_session;
#[path = "saiddone_stop.rs"]
pub mod saiddone;
pub(crate) mod owner_provenance;
pub mod ownerask;
#[path = "ownerwords_prompt.rs"]
pub(crate) mod ownerwords;
#[path = "owed_asks_after.rs"]
pub mod owed;
pub(crate) mod posture;
pub(crate) mod turn_door;
pub(crate) mod workingset;
pub(crate) use workingset::started_in_background;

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

/// The seen ledger shared by SessionStart and UPS (`<global>/.state/inject-seen`).
pub(crate) fn inject_seen_dir(
    global_dir: &Path,
    _settings: &BTreeMap<String, Value>,
    _daemon_home: Option<&str>,
) -> PathBuf {
    global_dir.join(".state").join("inject-seen")
}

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

/// Project-local watch marker word recognized as a beacon-arming Monitor call (prior default `beacons.project_watch_words`).
const PROJECT_WATCH_WORDS: &str = "gt-wake-beacon";

/// A `Monitor` call that arms the seat's watch: its shell line holds a beacon-arm word, one of [`fleetd_seats::wake::waiters::ARM_RECIPES`]' `wait_cmd`s (`fleet chat wait`) or [`PROJECT_WATCH_WORDS`].
pub fn watch_armer(cmd: &str, _settings: &BTreeMap<String, Value>) -> bool {
    let entries = fleetd_seats::wake::waiters::shipped_arm_recipes();
    let wait_cmd = |cmd: &str| {
        cmd.split(" --seat ")
            .next()
            .unwrap_or(cmd)
            .split_whitespace()
            .take_while(|w| !w.starts_with('-'))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let words: Vec<String> = entries
        .iter()
        .filter_map(|entry| entry.split_once('='))
        .map(|(_, recipe)| wait_cmd(recipe))
        .filter(|w| !w.is_empty())
        .chain(PROJECT_WATCH_WORDS.split_whitespace().map(str::to_owned))
        .collect();
    !cmd.is_empty() && words.iter().any(|w| cmd.contains(w.as_str()))
}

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
    pub payload: crate::payload::Payload,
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
    /// The seat the caller's own environment names (`home.chat_name`: FLEET_CHAT_NAME), for what settlement writes per seat.
    pub chat_name: Option<String>,
    /// The chat store this call's facts read (`crate::facts::call_chat_dir`), where its owed-ask ledger work lands
    /// ([`owed`]); none for an answer made elsewhere.
    pub chat_dir: Option<PathBuf>,
    /// The natively joined caller's canonical session (its key's session, [`runtime_session::canonical_of`]), whose
    /// runtime-session link this call's harness session re-points once the answer has left ([`after`]); none for a
    /// caller no native key proves and for an answer made elsewhere.
    pub canonical: Option<String>,
    /// A Stop's rule notes (state-claim's correction, any rung's note) that a Stop's answer renders none of
    /// (adapters.rs: the `aside` goes to stderr, and the seat never reads its own hook's stderr). Held here so
    /// [`after`] keeps them in the session's state for the seat's next answer that carries notes to give
    /// (crate::turnnote); empty for every other event, and for a Stop that refused or was denied.
    pub held_notes: Vec<String>,
}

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

pub fn settle_key(call_id: &str, payload: &crate::payload::Payload) -> String {
    match payload.digest() {
        Some(digest) => format!("{call_id}#{digest}"),
        None => call_id.to_string(),
    }
}

fn valid_attempt(a: &str) -> bool {
    (1..=64).contains(&a.len()) && a.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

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

/// On `Event::Stop`, `{"continue": false, "stopReason": ...}` halts continuation (so the turn
/// DOES end) rather than blocking the stop.
pub fn stop_blocks(out: &str, code: i64) -> bool {
    if !blocks(out, code) {
        return false;
    }
    if code == 0 {
        if let Ok(Value::Object(doc)) = fleetd_infra::json::decode::<Value>(out.trim().as_bytes()) {
            if doc.get("continue") == Some(&Value::Bool(false))
                && doc.get("stopReason").and_then(Value::as_str).is_some()
            {
                return false;
            }
        }
    }
    true
}

pub fn committed(env: &record::Env<'_>, s: &Settlement) {
    committed_inner(env, s, false);
}

fn committed_inner(env: &record::Env<'_>, s: &Settlement, check_closed: bool) {
    let global_dir = env.global_dir;
    friction::committed(global_dir, s, 240);
    intent::committed(env, s);
    let text = |key: &str| s.payload.get(key).and_then(Value::as_str).unwrap_or("");
    let session = text("session_id");
    let tool = Some(text("tool_name")).filter(|t| !t.is_empty()).unwrap_or_else(|| text("tool"));
    match s.event {
        Event::PreToolUse if s.exit == 0 && !s.denied && !blocks(&s.action, s.exit) && GUARDED.contains(&tool) => {
            tool_open(global_dir, session, tool, text("tool_use_id"), s.at, check_closed);
            if tool == "Monitor" && watch_armer(s.payload.get("tool_input").and_then(|ti| ti.get("command")).and_then(Value::as_str).unwrap_or(""), env.settings) {
                let sd = session_dir(global_dir, session);
                if locked(&sd).is_some() {
                    let path = sd.join("counters.json");
                    let mut doc = match read_counters(&path) {
                        Some(doc @ PyJson::Object(_)) => doc,
                        _ => PyJson::Object(Vec::new()),
                    };
                    doc.set("watch-at", PyJson::Float(s.at));
                    write_counters(&path, &doc);
                }
            }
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

pub fn after(env: &record::Env<'_>, s: &Settlement) -> bool {
    let global_dir = env.global_dir;
    let subagent = s.payload.get("agent_id").is_some_and(truthy);
    if let (false, Some(canonical), Some(runtime)) = (subagent, s.canonical.as_deref(), s.payload.get("session_id").and_then(Value::as_str)) {
        runtime_session::note(global_dir, canonical, runtime);
    }
    // A turn ended between two tool calls gets no Stop of its own, so this is its end.
    let post_tool_ends = s.event == Event::PostToolUse && blocks(&s.action, s.exit) && !stop_blocks(&s.action, s.exit);
    if post_tool_ends {
        let session = s.payload.get("session_id").and_then(Value::as_str).unwrap_or("");
        turn_close(global_dir, session, None, s.at);
        clear_tools(global_dir, session, s.at);
    }
    let ends = s.event == Event::Stop && !stop_blocks(&s.action, s.exit);
    if ends {
        let session = s.payload.get("session_id").and_then(Value::as_str).unwrap_or("");
        turn_close(global_dir, session, None, s.at);
        clear_tools(global_dir, session, s.at);
        if !subagent {
            if let Some(text) = s
                .payload
                .get("last_assistant_message")
                .and_then(Value::as_str)
                .filter(|t| fleetd_infra::statusline::is_reply(t))
            {
                crate::facts::directive_results::note_owner_reply(
                    global_dir,
                    session,
                    // A session that runs on through a rename still names itself by the old name.
                    s.chat_name.clone().map(|name| fleetd_seats::record::current_name(global_dir, env.state_root, name)).as_deref(),
                    s.at,
                    text,
                );
            }
        }
        crate::askedpane::at_stop(env, s);
        crate::turnnote::at_stop(env, s);
    }
    for effect in &s.after {
        match effect.op.as_str() {
            saiddone::RECORD if ends => {
                saiddone::record_under(global_dir, effect, saiddone::ledger_max_bytes(env.settings))
            }
            saiddone::SWALLOW => saiddone::swallow_logged(global_dir, effect),
            _ => {}
        }
    }
    !subagent && (post_tool_ends || ends)
}

pub fn records(env: &record::Env<'_>, s: &Settlement) {
    committed_inner(env, s, true);
    let _ = after(env, s);
}

const RUNG_WRITES: &[&str] = &["record", "firelog.followed", "fabbind.observe"];

/// Whether settlement owns an effect, so the executor skips it: the record rung's writes ([`RUNG_WRITES`]), made once the
/// answer has left, a rule's `friction_record`, written with the answer ([`friction::committed`]), a prompt's
/// rendered sample ([`prompt::WHISPER_AFTER`]), which its ledgers carry once the answer has left ([`prompt::record`]),
/// and a Stop's said-done record and a breadcrumb, written once it has left ([`after`]).
pub fn owns(effect: &ValidatedEffect) -> bool {
    // A spawn's lane reservation is released by its settlement's own answer (crate::settle::answered), never by the
    // journaled after-work: the TTL covers a process that died before it settled.
    // A pane send's custody is written by the chain with its verdict (crate::panecustody::commit).
    effect.op == "spawn_reservation" || crate::panecustody::owns(effect) || friction::owns(effect)
        || intent::owns(effect)
        || owed::owns(effect)
        || effect.op == crate::powercompact::PRECOMPACT
        || effect.op == crate::powercompact::CONSUME
        || effect.op == crate::powercompact::SCORE
        || effect.op == crate::powercompact::RULES_FILE
        || effect.op == crate::answer_limit::HELD
        || effect.op == prompt::WHISPER_AFTER
        || effect.op == prompt::SESSION_PINNED_AFTER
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
    if matches!(s.event, Event::SessionStart) {
        for effect in s.after.iter().filter(|e| e.op == "sessionstart_boundary") {
            crate::sessionstart::settle_page(env.global_dir, &effect.args, delivered);
        }
    }
    if delivered && matches!(s.event, Event::PostToolUse | Event::PostToolUseFailure) && s.action.contains(crate::pa_hint::test_failure::NOTE) {
        prompt::record_test_hint(env, s);
    }
    // The spawn door's lane reservation (crate::spawnreserve): an answer that was refused, or never delivered, drops
    // it now (the launch failed). A delivered allow keeps it: the reply's settlement is not the launch's, and the
    // subagent's own record has not appeared yet, so dropping it would let the next launch in. The census's take read
    // settles it once a live record correlates with it, and the TTL covers a launch that never records.
    let kept = delivered && !s.denied && s.exit == 0 && !blocks(&s.action, s.exit);
    let hooks_root = crate::hubcost::trap_root(env.global_dir);
    for effect in s.after.iter().filter(|e| e.op == "spawn_reservation") {
        let Some(id) = effect.args.get("id").and_then(serde_json::Value::as_str) else { continue };
        if kept {
            continue;
        }
        // chains.rs reserves and releases under ChainConfig::state_root (hubcost::trap_root(global_dir)),
        // while env.state_root is the front's state root; release from trap_root first and also env.state_root
        // if a caller used it directly.
        let _ = crate::spawnreserve::release(&hooks_root, id);
        if env.state_root != hooks_root {
            let _ = crate::spawnreserve::release(env.state_root, id);
        }
    }
    for effect in s.after.iter().filter(|e| e.op == crate::answer_limit::HELD && !delivered) {
        crate::answer_limit::settle(env.state_root, effect);
    }
    for effect in s.after.iter().filter(|e| e.op == crate::powercompact::CONSUME) {
        if delivered {
            crate::powercompact::settle_consume(env.global_dir, effect);
        } else {
            crate::powercompact::release(env.global_dir, effect);
        }
    }
    for effect in s.after.iter().filter(|e| e.op == crate::powercompact::SCORE && delivered) {
        crate::powercompact::settle_score(env, s.chat_dir.as_deref(), effect, fold_wait);
    }
}

fn fallback_bound(env: &record::Env<'_>) -> bool {
    env.state_root != env.global_dir
}

pub fn rung_writes(env: &record::Env<'_>, s: &Settlement, key: Option<&str>) -> Result<(), String> {
    if s.event == Event::Stop {
        // `edit_check.*`: the turn end runs every still-pending check for the session at once.
        crate::editcheck::settle_stop(env.global_dir, s);
        if fallback_bound(env) && !blocks(&s.action, s.exit) && !s.denied {
            crate::powercompact::fallback::after_stop(env.state_root, env.global_dir, env.settings, &s.payload, s.chat_name.as_deref());
        }
        return Ok(());
    }
    if s.event == Event::SubagentStop {
        crate::editcheck::settle_stop(env.global_dir, s);
    }
    if s.event == Event::UserPromptSubmit {
        prompt::record(env, s);
        if !blocks(&s.action, s.exit) && !s.denied {
            ownerwords::record(env, s, true)?;
            ownerask::publish(env, s, s.chat_name.as_deref());
            directives::bind_prompt(env, s);
            if fallback_bound(env) {
                crate::powercompact::fallback::after_prompt(env.state_root, env.global_dir, env.settings, &s.payload, s.chat_name.as_deref());
            }
        }
        return Ok(());
    }
    if s.event == Event::PreCompact {
        prompt::precompact_reset(env, s);
    } else if s.event == Event::PostCompact {
        prompt::postcompact_reset(env, s);
    }
    if matches!(s.event, Event::PreCompact | Event::PostCompact)
        && !s.denied
        && !blocks(&s.action, s.exit)
        && !s.payload.get("agent_id").is_some_and(truthy)
    {
        let harness = s
            .payload
            .get("family")
            .or_else(|| s.payload.get("harness"))
            .or_else(|| s.payload.get("_fleet_harness"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if harness.eq_ignore_ascii_case("devin") {
            let session = s.payload.get("session_id").and_then(Value::as_str).unwrap_or("");
            crate::powercompact::mark_devin_compact(
                env.global_dir,
                env.settings,
                s.chat_name.as_deref(),
                session,
                s.event == Event::PostCompact,
            );
        }
    }
    // A compaction's capture (crate::powercompact), once the answer has left; a carried fold settles by its response
    // ([`answered`]).
    for effect in s.after.iter().filter(|e| e.op == crate::powercompact::PRECOMPACT) {
        crate::powercompact::settle_precompact(env.global_dir, env.settings, effect);
        if fallback_bound(env) {
            crate::powercompact::fallback::after_precompact(env.state_root, env.global_dir, env.settings, effect);
        }
    }
    for effect in s.after.iter().filter(|e| e.op == crate::powercompact::RULES_FILE) {
        if fallback_bound(env) {
            let text = |k: &str| effect.args.get(k).and_then(Value::as_str).unwrap_or("");
            let generation = effect.args.get("generation").and_then(Value::as_i64).unwrap_or_default().max(0) as u64;
            crate::powercompact::stage_first_turn(env.state_root, text("session"), text("first_turn"), generation);
            crate::powercompact::fallback::publish_pointer(
                &crate::powercompact::fallback::folder(env.state_root),
                text("session"),
                text("rules"),
                generation,
            );
        }
    }
    if !s.denied && !blocks(&s.action, s.exit) {
        for effect in s.after.iter().filter(|e| e.op == prompt::SESSION_PINNED_AFTER) {
            prompt::record_session_pinned(env, effect);
        }
    }
    if !matches!(s.event, Event::PostToolUse | Event::PostToolUseFailure) {
        return Ok(());
    }
    owed::work(env.global_dir, s);
    let mut payload = s.payload.clone();
    // Only the record rung sees the command inside the measuring trap. Keep the original
    // payload for the settlement key, replay, and any other consumer of the wire evidence.
    if payload.get("tool_name").and_then(Value::as_str) == Some("Bash") {
        let id = s.payload.get("tool_use_id").and_then(Value::as_str).unwrap_or_default();
        let given = s.payload.get("tool_input").and_then(|v| v.get("command")).and_then(Value::as_str);
        let meant = given.map(|cmd| crate::hubcost::recorded_operand(env.global_dir, id, cmd)
            .unwrap_or_else(|| fleetd_chat::delivery::without_own_call(cmd).to_owned()));
        // Written only when it differs: a change makes the payload a copy of its own.
        if let Some(meant) = meant.filter(|m| given != Some(m.as_str())) {
            if let Some(cmd) = payload.get_mut("tool_input").and_then(|v| v.get_mut("command")) {
                *cmd = Value::String(meant);
            }
        }
    }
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

const COUNTERS_CACHE_CAP: usize = 512;

static COUNTERS_CACHE: std::sync::OnceLock<
    std::sync::Mutex<fleetd_infra::filecache::StatCache<PathBuf, (bool, PyJson)>>,
> = std::sync::OnceLock::new();

fn counters_cache() -> &'static std::sync::Mutex<fleetd_infra::filecache::StatCache<PathBuf, (bool, PyJson)>> {
    COUNTERS_CACHE.get_or_init(|| std::sync::Mutex::new(fleetd_infra::filecache::StatCache::new(COUNTERS_CACHE_CAP)))
}

fn counters_cache_put(
    path: PathBuf,
    stamp: fleetd_infra::filecache::FileStamp,
    self_written: bool,
    doc: PyJson,
    serialized_len: usize,
) {
    let approx_bytes = path
        .as_os_str()
        .len()
        .saturating_add(serialized_len.saturating_mul(2))
        .saturating_add(128);
    counters_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .put(path, stamp, (self_written, doc), approx_bytes);
}

fn cache_written_counters(path: &Path, doc: &PyJson, serialized_len: usize) {
    match fleetd_infra::filecache::FileStamp::of_file(path) {
        Some(stamp) => counters_cache_put(path.to_path_buf(), stamp, true, doc.clone(), serialized_len),
        None => invalidate_counters_cache(path),
    }
}

/// Drop `path` from the bounded session-state JSON cache (used after external/alternate atomic writes).
pub(crate) fn invalidate_counters_cache(path: &Path) {
    if let Some(cache) = COUNTERS_CACHE.get() {
        cache.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
    }
}

/// Read `<session>/{counters,in-flight-tools,closed-tools,tool-signals}.json` through the bounded stat-keyed cache.
pub(crate) fn read_counters(path: &Path) -> Option<PyJson> {
    let Some(stamp) = fleetd_infra::filecache::FileStamp::of_file(path) else {
        invalidate_counters_cache(path);
        return None;
    };
    {
        let mut held = counters_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, doc)) = held.get_if(path, |s, (sw, _)| *s == stamp && (*sw || stamp.settled())) {
            return Some(doc.clone());
        }
        held.remove(path);
    }
    let bytes = match read_regular(path) {
        Ok(b) => b,
        Err(_) => {
            invalidate_counters_cache(path);
            return None;
        }
    };
    let serialized_len = bytes.len();
    let Some(doc) = String::from_utf8(bytes).ok().and_then(|s| pyjson::loads(&s)) else {
        invalidate_counters_cache(path);
        return None;
    };
    if fleetd_infra::filecache::FileStamp::of_file(path) == Some(stamp) {
        counters_cache_put(path.to_path_buf(), stamp, false, doc.clone(), serialized_len);
    } else {
        invalidate_counters_cache(path);
    }
    Some(doc)
}

/// Atomically replace `<session>/counters.json` (unsynced) and refresh its cached stamp on success.
pub(super) fn write_counters(path: &Path, doc: &PyJson) {
    let text = format!("{}\n", pyjson::dumps_indented(doc, 2));
    if replace_unsynced(path, text.as_bytes(), ReplaceOptions { mode: 0o644 }).is_ok() {
        cache_written_counters(path, doc, text.len());
    } else {
        invalidate_counters_cache(path);
    }
}

/// Checked atomic replace of `<session>/counters.json` (unsynced), refreshing the cache on success
/// or evicting it on error.
pub(super) fn write_counters_checked(path: &Path, doc: &PyJson) -> Result<(), String> {
    let text = format!("{}\n", pyjson::dumps_indented(doc, 2));
    match replace_unsynced(path, text.as_bytes(), ReplaceOptions { mode: 0o644 }) {
        Ok(()) => {
            cache_written_counters(path, doc, text.len());
            Ok(())
        }
        Err(e) => {
            invalidate_counters_cache(path);
            Err(format!("settle.write {}: {e:?}", path.display()))
        }
    }
}

/// A state log opened to append (created as `options` says), through fleetd-infra's no-follow open: a symlinked log is
/// none.
pub(super) fn append_to(path: &Path, options: &mut std::fs::OpenOptions) -> Option<std::fs::File> {
    fleetd_infra::fs::open_no_follow(path, options.append(true).create(true), false).ok()
}

/// When a plain log moves to `path.1` before this append. Each caller's own order, kept. `Before(limit)`: the write
/// itself would carry the log past `limit` (settle/prompt.rs `INJECT_LEDGER_MAX_BYTES`, aftlog.rs
/// `CUTS_MAX_BYTES`). `After(limit)`: the log is already past `limit` when this append finds it (settle/firelog.rs
/// `FIRE_LOG_MAX`, settle/record.rs `LOG_MAX`).
pub(crate) enum Roll {
    Before(u64),
    After(u64),
}

/// The six callers of the old per-file bodies (settle/prompt.rs `append_rotating`, aftlog.rs `append_bounded`,
/// settle/firelog.rs `append`, settle/record.rs `append_rotating`, calibrate/mod.rs `append_jsonl`, ghosttip.rs
/// `append_jsonl`) differ only in the roll, the lock and whether an error is answered; this is that one act, and each
/// caller keeps its own bound, roll order and error as an answer. Fail-open: a log that cannot be written costs only
/// itself, so every failure is `None` and never a hook's answer.
pub(crate) fn append_log(path: &Path, data: &[u8], roll: Option<Roll>, lock: Option<&Path>) -> Option<()> {
    let parent = path.parent()?;
    if fleetd_infra::fs::create_private_dirs(parent).is_err() {
        return None;
    }
    let _held = match lock {
        Some(lp) => match LockGuard::exclusive_until(lp, Instant::now() + APPEND_LOCK_WAIT, APPEND_LOCK_STEP) {
            Ok(held) => Some(held),
            Err(_) => return None,
        },
        None => None,
    };
    let rolls = match roll {
        Some(Roll::Before(limit)) => fs::symlink_metadata(path)
            .is_ok_and(|m| m.is_file() && m.len().saturating_add(data.len() as u64) > limit),
        Some(Roll::After(limit)) => fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() > limit),
        None => false,
    };
    if rolls {
        let _ = fs::rename(path, format!("{}.1", path.display()));
    }
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true).mode(0o600);
    let mut file = match fleetd_infra::fs::open_no_follow(path, &mut options, true) {
        Ok(f) => f,
        Err(_) => return None,
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return None;
    }
    let _ = file.write_all(data);
    Some(())
}

pub(crate) const APPEND_LOCK_WAIT: Duration = Duration::from_secs(5);
pub(crate) const APPEND_LOCK_STEP: Duration = Duration::from_millis(5);

pub(crate) fn atomic_write_no_sync(path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    replace_unsynced(path, data, ReplaceOptions { mode }).map_err(std::io::Error::other)
}

pub(super) fn write(path: &Path, doc: &PyJson) {
    let text = format!("{}\n", pyjson::dumps_indented(doc, 2));
    let _ = replace_unsynced(path, text.as_bytes(), ReplaceOptions { mode: 0o644 });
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

/// Python `str(v)` for a payload scalar (a container as its JSON).
pub(crate) fn py_str(v: &Value) -> String {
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

const FAILURE_FIELDS: &[&str] = &["turn-ended-error", "turn-ended-text", "turn-ended-prompt", "turn-ended-error-streak"];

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
    let Some(mut doc @ PyJson::Object(_)) = read_counters(&path) else {
        return;
    };
    if stamp_of(doc.get("turn-ended-at")) >= at {
        return;
    }
    let prev_error = doc.get("turn-ended-error").and_then(PyJson::as_str).map(str::to_owned);
    let prev_text = doc.get("turn-ended-text").and_then(PyJson::as_str).map(str::to_owned);
    let prev_streak = py_int(doc.get("turn-ended-error-streak"));
    doc.set("turn-ended-at", PyJson::Float(at));
    if let PyJson::Object(pairs) = &mut doc {
        pairs.retain(|(k, _)| !FAILURE_FIELDS.contains(&k.as_str()));
    }
    if let Some(fail) = failure {
        let error: String = fail.error.filter(|v| truthy(v)).map_or_else(|| "unknown".to_string(), py_str).chars().take(80).collect();
        doc.set("turn-ended-error", PyJson::Str(error.clone()));
        let text = fail.text.filter(|v| truthy(v)).map(py_str).unwrap_or_default();
        let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(400).collect();
        doc.set("turn-ended-text", PyJson::Str(text.clone()));
        if let Some(prompt) = fail.prompt.filter(|v| truthy(v)) {
            doc.set("turn-ended-prompt", PyJson::Str(py_str(prompt).chars().take(80).collect()));
        }
        if let Some(prev_err) = prev_error.as_deref() {
            let prev_src = prev_text.as_deref().filter(|s| !s.is_empty()).unwrap_or(prev_err);
            let cur_src = if !text.is_empty() { text.as_str() } else { error.as_str() };
            let prev_sig = fleetd_seats::state::api_error_signature(prev_src);
            let cur_sig = fleetd_seats::state::api_error_signature(cur_src);
            if !cur_sig.is_empty() && prev_sig == cur_sig {
                let streak = prev_streak.max(1) + 1;
                doc.set("turn-ended-error-streak", PyJson::int(streak));
            }
        }
    }
    write_counters(&path, &doc);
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
        match read_counters(&path) {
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
    write_counters(&path, &doc);
}

pub fn tool_open(global_dir: &Path, session: &str, tool: &str, tool_id: &str, at: f64, check_closed: bool) {
    if session.is_empty() || tool.is_empty() || tool_id.is_empty() {
        return;
    }
    let sd = session_dir(global_dir, session);
    let Some(_held) = locked(&sd) else {
        return;
    };
    if check_closed {
        if let Some(PyJson::Array(left)) = read_counters(&sd.join(CLOSED_FILE)) {
            if left.iter().any(|t| t.as_str() == Some(tool_id)) {
                return;
            }
        }
    }
    let path = sd.join(INFLIGHT_FILE);
    let mut inflight = match read_counters(&path) {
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
    write_counters(&path, &inflight);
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
    match read_counters(&path) {
        Some(PyJson::Object(mut pairs)) if pairs.iter().any(|(k, _)| k == tool_id) => {
            pairs.retain(|(k, _)| k != tool_id);
            write_counters(&path, &PyJson::Object(pairs));
        }
        _ if guarded => left(&sd, tool_id),
        _ => {}
    }
}

/// `pretool._left`: `tool_id` among the last CLOSED_KEEP guarded calls that left before they were opened. Under the lock.
fn left(sd: &Path, tool_id: &str) {
    let path = sd.join(CLOSED_FILE);
    let mut kept: Vec<PyJson> = match read_counters(&path) {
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
    write_counters(&path, &PyJson::Array(kept));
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
    let kept = match read_counters(&path) {
        Some(PyJson::Object(pairs)) => pairs
            .into_iter()
            .filter(|(_, v)| matches!(v, PyJson::Object(_)) && stamp(v) > at)
            .collect(),
        _ => Vec::new(),
    };
    write_counters(&path, &PyJson::Object(kept));
}

#[cfg(test)]
mod session_cache_tests {
    use super::*;

    #[test]
    fn rapid_self_written_session_state_reads_stay_cached() {
        let dir = std::env::temp_dir().join(format!("g5-settle-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sid = "sess-rapid-1";
        let sd = session_dir(&dir, sid);
        std::fs::create_dir_all(&sd).unwrap();
        let mut seed = PyJson::obj([("v", PyJson::int(1)), ("note", PyJson::str(&"x".repeat(20_000)))]);
        write_counters(&sd.join("counters.json"), &seed);
        let settings = BTreeMap::new();
        let env = record::Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
        let call = |i: usize| {
            let tid = format!("toolu_{i}");
            tool_open(&dir, sid, "Read", &tid, 1_800_000_000.0 + i as f64, false);
            tool_close(&dir, sid, "Read", &tid);
            let mut p = Map::new();
            p.insert("session_id".into(), Value::String(sid.into()));
            p.insert("tool_name".into(), Value::String("Read".into()));
            p.insert("tool_use_id".into(), Value::String(tid));
            p.insert("hook_event_name".into(), Value::String("PostToolUse".into()));
            record::record(&env, &p, 1_800_000_000.0 + i as f64, Some(&format!("k{i}"))).unwrap();
        };
        call(0);
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for i in 1..20 {
            call(i);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(warm_rchar < 16_384, "19 rapid settle cycles read {warm_rchar} B");
        seed.set("passive-streak", PyJson::int(77));
        let text = format!("{}\n", pyjson::dumps_indented(&seed, 2));
        replace_unsynced(&sd.join("counters.json"), text.as_bytes(), ReplaceOptions { mode: 0o644 }).unwrap();
        assert_eq!(py_int(read_counters(&sd.join("counters.json")).unwrap().get("passive-streak")), 77);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: refusal: a refused or undelivered spawn leaks its reservation for 120s and falsely refuses the seat's next start
    #[test]
    fn refused_spawn_releases_reservation_under_hooks_trap_root() {
        let dir = std::env::temp_dir().join(format!("g5-settle-reserve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let front = dir.join("front");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&front).unwrap();
        let hooks_root = crate::hubcost::trap_root(&global);
        let at = 1_800_000_000.0;
        let payload = serde_json::json!({"session_id": "s", "tool_use_id": "devin-refused-1"})
            .as_object()
            .unwrap()
            .clone();
        let take = crate::spawnreserve::reserve(&hooks_root, 2, || Some(0), &payload, Some("dv"), 120.0, at)
            .unwrap()
            .expect("reservation succeeds");
        assert_eq!(fleetd_infra::spawnreserve::takes(&hooks_root, 120.0, at).unwrap().len(), 1);
        let settings = BTreeMap::new();
        let env = record::Env { global_dir: &global, state_root: &front, settings: &settings, home: None };
        let mut args = Map::new();
        args.insert("id".into(), Value::String(take.id));
        let settlement = Settlement {
            call_id: "c1".into(),
            event: Event::PreToolUse,
            payload: payload.into(),
            stderr: String::new(),
            action: String::new(),
            exit: 0,
            denied: true,
            at,
            after: vec![ValidatedEffect { op: "spawn_reservation".into(), args }],
            friction: Default::default(),
            chat_name: None,
            chat_dir: None,
            canonical: None,
            held_notes: Vec::new(),
        };
        answered(&env, &settlement, true, std::time::Duration::from_millis(1));
        assert!(
            fleetd_infra::spawnreserve::takes(&hooks_root, 120.0, at).unwrap().is_empty(),
            "refused spawn must release its reservation under hooks trap_root, not only front state_root"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod append_log_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    /// The log a caller names is written whole and kept private: the file it creates is 0600.
    #[test]
    fn append_log_writes_the_line_and_keeps_the_file_private() {
        let dir = std::env::temp_dir().join(format!("g5-settle-appendlog-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = dir.join("ledger.jsonl");
        assert_eq!(append_log(&log, b"first\n", None, None), Some(()));
        assert_eq!(append_log(&log, b"second\n", None, None), Some(()));
        let mode = std::fs::metadata(&log).unwrap().permissions().mode() & 0o777;
        let body = std::fs::read_to_string(&log).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(mode, 0o600, "the log must be 0600, not the umask's");
        assert_eq!(body, "first\nsecond\n", "both lines must land in the log");
    }

    /// A log path that is a symlink is refused: the link is not followed, and its target is untouched.
    #[test]
    fn append_log_refuses_a_link_and_never_follows_it() {
        let dir = std::env::temp_dir().join(format!("g5-settle-appendlog-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("real.log");
        std::fs::write(&target, b"kept\n").unwrap();
        let link = dir.join("ledger.jsonl");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let refused = append_log(&link, b"leaked\n", None, None);
        let body = std::fs::read_to_string(&target).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(refused, None, "a symlinked log must be refused, not written through");
        assert_eq!(body, "kept\n", "the link's target must be untouched");
    }

    /// A log path that is a FIFO is refused without hanging: the append returns, and nothing is written into it.
    #[test]
    fn append_log_refuses_a_fifo_without_hanging() {
        let dir = std::env::temp_dir().join(format!("g5-settle-appendlog-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("ledger.jsonl");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let (tx, rx) = std::sync::mpsc::channel();
        let fifo_clone = fifo.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(append_log(&fifo_clone, b"leaked\n", None, None).is_none());
        });
        let refused = match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(refused) => {
                let _ = handle.join();
                refused
            }
            Err(_) => {
                // Unblock a hung writer the way the sibling tests do, then fail loudly.
                let _ = std::fs::OpenOptions::new().read(true).open(&fifo);
                let _ = handle.join();
                let _ = std::fs::remove_dir_all(&dir);
                panic!("append_log blocked on a FIFO");
            }
        };
        let _ = std::fs::remove_dir_all(&dir);
        assert!(refused, "a FIFO log must be refused, not written into");
    }
}
