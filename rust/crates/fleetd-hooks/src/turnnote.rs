//! A rule's note at Stop (state-claim's correction, any other rung's note) held once the turn's answer has left, and handed to the seat at its next answer that carries notes — the way [`crate::editcheck::deliver`] and [`crate::askedpane::deliver`] do.
//!
//! The steer is the rule's own (`state-claim.<key>`), marked with the `mark_scope_note` effect the rule already emitted
//! and spent here too, so the same claim is never said twice across contexts.

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::effects::ValidatedEffect;
use crate::settle::{atomic_write_no_sync, record::Env, session_dir, Settlement};

const HELD: &str = "turn-note-held.json";

/// The state-dir key a payload's held notes or findings belong to: the session alone for the seat's own turns (byte-identical
/// to `session_dir(sid)`), and `sid/agents/<agent>` for a subagent, whose notes or findings are its own to hear.
pub(crate) fn owner_key(sid: &str, agent: &str) -> String {
    if agent.is_empty() {
        sid.to_string()
    } else {
        format!("{sid}/agents/{agent}")
    }
}

fn session(payload: &Map<String, Value>) -> Option<(&str, String)> {
    let sid = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let agent = payload.get("agent_id").and_then(Value::as_str).filter(|a| !a.is_empty()).unwrap_or("");
    Some((sid, owner_key(sid, agent)))
}

/// The turn ended: keep the rule's notes of the answer that just left, for the seat's next answer that carries notes
/// to give. A note whose steer was already spent (door.said / scope-notes) is not held: it was said in another
/// context already.
pub fn at_stop(env: &Env<'_>, s: &Settlement) {
    let Some((_, key)) = session(&s.payload) else { return };
    let path = session_dir(env.global_dir, &key).join(HELD);
    if s.held_notes.is_empty() {
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        return;
    }
    let rows: Vec<Value> = s
        .held_notes
        .iter()
        .filter(|text| !text.is_empty())
        .map(|text| json!({"text": text}))
        .collect();
    let _ = atomic_write_no_sync(&path, Value::from(rows).to_string().as_bytes(), 0o600);
}

/// The kept notes this session was not given yet, with the mark that gives each once however often the turn ends.
pub fn deliver(global_dir: &Path, state_root: &Path, payload: &Map<String, Value>, notes: &mut Vec<String>, after: &mut Vec<ValidatedEffect>) {
    let Some((sid, key)) = session(payload) else { return };
    let path: PathBuf = session_dir(global_dir, &key).join(HELD);
    let Ok(raw) = fleetd_infra::fs::read_regular(&path) else { return };
    let Ok(Value::Array(rows)) = serde_json::from_slice::<Value>(&raw) else { return };
    let agent = payload.get("agent_id").and_then(Value::as_str).filter(|a| !a.is_empty()).unwrap_or("");
    for row in &rows {
        let text = row.get("text").and_then(Value::as_str).unwrap_or("");
        if text.is_empty() {
            continue;
        }
        // A held note carries no steer of its own: the rule's `mark_scope_note` already marked its steer at the
        // turn that said it, so `door.said`/`scope_spent` would skip it here. Give it once and mark it said under
        // this session's own steer, so a second turn-end holding the same text does not say it twice.
        let steer = format!("turn-note.{text}");
        if crate::facts::lane_stop::scope_spent(state_root, sid, Some(agent), &steer) {
            continue;
        }
        let Ok(mark) = ValidatedEffect::from_value(&json!({"op": "mark_scope_note", "args": {"session": sid, "agent": if agent.is_empty() { Value::Null } else { json!(agent) }, "steer": steer}})) else { continue };
        notes.push(text.to_string());
        after.push(mark);
    }
    let _ = std::fs::remove_file(&path);
}