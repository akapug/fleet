//! A workspace's note in Orca's window: the line under its name in the sidebar, and its row's subtitle on the phone
//! (`worktree.show`'s `comment`, written by `worktree.set`). Asked over the runtime socket only, under a short limit: a
//! note is never worth starting Orca's program, nor holding the pass that writes it.

use super::*;
use serde_json::{json, Value};

/// How long one note call may take.
const NOTE_WAIT_S: f64 = 3.0;

impl Orca {
    fn note_call(&self, method: &str, params: Value) -> Result<Value, HostError> {
        let runtime = self.runtime().ok_or_else(|| HostError::unreadable("Orca's runtime is not here"))?;
        runtime_call(&runtime, method, Some(params), self.cap(Some(NOTE_WAIT_S)).max(0.1))
    }

    pub(super) fn note_at(&self, folder: &str) -> Result<Option<String>, HostError> {
        match self.note_call("worktree.show", json!({"worktree": format!("path:{folder}")})) {
            Ok(reply) => reply.get("worktree").and_then(|w| w.get("comment")).and_then(Value::as_str).map(|c| Some(c.to_owned()))
                .ok_or_else(|| HostError::unreadable("Orca's worktree.show names no comment")),
            Err(err) if err.code() == Some("selector_not_found") => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub(super) fn write_note(&self, folder: &str, note: &str) -> Result<(), HostError> {
        self.note_call("worktree.set", json!({"worktree": format!("path:{folder}"), "comment": note})).map(|_| ())
    }
}
