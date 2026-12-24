//! A question a seat put to the owner in the last text of its turn, where he reads it in the pane, and what he said
//! on it before (fleetd_chat::askedbefore::turn_notes). A Stop's own answer carries no note and nothing here holds
//! a turn: the lookup runs once that answer has left, its notes wait in the session's state, and the seat's next
//! answer that carries notes gives each once.

use std::path::{Path, PathBuf};

use fleetd_chat::askedbefore::{turn_notes, Asker};
use serde_json::{json, Map, Value};

use crate::effects::ValidatedEffect;
use crate::settle::{atomic_write_no_sync, record::Env, session_dir, Settlement};

const OWED: &str = "asked-before-owed.json";

fn steer(key: &str) -> String {
    format!("asked-before.{key}")
}

fn session(payload: &Map<String, Value>) -> Option<&str> {
    let helper = payload.get("agent_id").and_then(Value::as_str).is_some_and(|a| !a.is_empty());
    payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty() && !helper)
}

/// The turn ended: keep the notes on the questions in its last text, or drop what the turn before left.
pub fn at_stop(env: &Env<'_>, s: &Settlement) {
    let (Some(session), Some(seat)) = (session(&s.payload), s.chat_name.as_ref()) else { return };
    let path = session_dir(env.global_dir, session).join(OWED);
    let text = s.payload.get("last_assistant_message").and_then(Value::as_str).unwrap_or("");
    let asker = Asker { global: env.global_dir.to_path_buf(), seats: env.state_root.to_path_buf(), seat: Some(seat.clone()) };
    let notes = turn_notes(&asker, text);
    if notes.is_empty() {
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        return;
    }
    let rows: Vec<Value> = notes.iter().map(|(key, text)| json!({"key": key, "text": text})).collect();
    let _ = atomic_write_no_sync(&path, Value::from(rows).to_string().as_bytes(), 0o600);
}

/// The kept notes this session was not given yet, with the mark that gives each once however often the question is put.
pub fn deliver(global_dir: &Path, state_root: &Path, payload: &Map<String, Value>, notes: &mut Vec<String>, after: &mut Vec<ValidatedEffect>) {
    let Some(session) = session(payload) else { return };
    let path: PathBuf = session_dir(global_dir, session).join(OWED);
    let Ok(raw) = fleetd_infra::fs::read_regular(&path) else { return };
    let Ok(Value::Array(rows)) = serde_json::from_slice::<Value>(&raw) else { return };
    for row in &rows {
        let word = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("");
        let steer = steer(word("key"));
        if word("text").is_empty() || crate::facts::lane_stop::scope_spent(state_root, session, None, &steer) {
            continue;
        }
        let Ok(mark) = ValidatedEffect::from_value(&json!({"op": "mark_scope_note", "args": {"session": session, "agent": null, "steer": steer}})) else { continue };
        notes.push(word("text").to_string());
        after.push(mark);
    }
}
