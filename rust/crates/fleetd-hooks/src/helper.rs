//! Whether a hook call speaks for its seat's main session or for a helper of it, decided in one place for every program.
//!
//! duty.rs also writes an Antigravity helper's id into the call's own payload, which the native chat pass and settlement
//! read. Not on PreToolUse: the nested-spawn guard (holds.rs) reads that payload and finds a spawner's depth in Claude's
//! `subagents/` files, so an Antigravity helper named to it would be refused every spawn of its own.

use serde_json::{Map, Value};

use crate::adapters::AdapterKind;
use crate::facts::ExternalFact;

/// The fact another duty answers for an Antigravity conversation (fleetd-planner census.rs `caller_parent`): `{"parent": id}`,
/// `{"parent": null}` for a main conversation, or `{"unread": why}`.
pub const PARENT_FACT: &str = "subagents.parent";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Caller {
    /// A helper, by the id its call is known under.
    Helper(String),
    Main,
    /// Neither is proved, and why.
    Untold(&'static str),
}

/// Who `payload`'s call speaks for. A new program must be given its answer here: the match has no other arm.
pub fn of(program: Option<AdapterKind>, payload: &Map<String, Value>, external: &[(String, ExternalFact)]) -> Caller {
    let word = |key: &str| payload.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    if let Some(agent) = word("agent_id") {
        return Caller::Helper(agent.to_owned());
    }
    match program {
        // Claude Code, the CLIs that speak its hooks (Codex), and Grok name a helper on each of its calls.
        None | Some(AdapterKind::Grok) => Caller::Main,
        Some(AdapterKind::Agy) => {
            let Some((_, read)) = external.iter().find(|(name, _)| name == PARENT_FACT) else {
                return Caller::Untold("no census is wired");
            };
            let answer = read(&Value::Null, &Value::Object(payload.clone())).unwrap_or(Value::Null);
            match (answer.get("parent"), word("session_id")) {
                (Some(Value::String(_)), Some(own)) => Caller::Helper(own.to_owned()),
                (Some(Value::Null), _) => Caller::Main,
                _ => Caller::Untold("its parent does not read"),
            }
        }
        Some(AdapterKind::Devin | AdapterKind::Cursor | AdapterKind::OpenCode) => Caller::Untold("its hooks name no helper"),
    }
}
