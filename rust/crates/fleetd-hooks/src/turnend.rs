//! A turn nobody reads ends with its last command, not with a model step that only says ".".

use std::collections::BTreeMap;
use std::path::Path;

use fleetd_infra::shell;
use serde_json::{json, Value};

use crate::Object;

/// What an agent writes behind its last command: a shell word that does nothing.
pub(crate) const SIGN: &str = ": turn end";
pub(crate) const SETTING: &str = "chat.turn_ends_at_command";
/// What teaches it, behind the line on how turns end (`prompt_lanes::ending_lane`).
pub(crate) const TAUGHT: &str = "The command: `&& : turn end` behind the last one (in a REPL script the last line runs `: turn end` with $), or `: turn end` alone. Then write nothing, no `.` either.";
pub(crate) const WITH_A_GOAL: &str = " Only when nothing of your goal can be done now: a goal is paused there until something wakes you.";
/// Claude Code pauses a goal when a hook ends the turn, and the next wake takes it up again (seen with 2.1.358): an agent with
/// a goal that nothing wakes would lie still.
pub(crate) const GOAL_LIES_STILL: &str = "[fleet] This turn goes on: you have a goal, and no watch stands that would wake you, so it would lie still. Do its next step.";
/// How a row of chat begins beside a command: a turn that was just handed one goes on, so that it is read.
const ROWS: [&str; 2] = ["[fleet chat", "[fab chat"];

/// What a command asks: nothing, the turn's end, or an end that would hide whether the command went well.
#[derive(Debug, PartialEq)]
pub(crate) enum Asked {
    No,
    End,
    Hidden(&'static str),
}

pub(crate) fn asked(command: &str) -> Asked {
    let Some(head) = command.trim_end().strip_suffix(SIGN) else { return Asked::No };
    let before = head.trim_end_matches([' ', '\t']);
    if before.trim().is_empty() {
        return Asked::End;
    }
    if let Some(ran) = before.trim_end().strip_suffix("&&") {
        let read = shell::read(ran, None, &BTreeMap::new(), 2);
        if read.commands.iter().any(|c| c.piped_from.is_some()) {
            return Asked::Hidden("a pipe before `: turn end` hides whether the command went well; leave the pipe out");
        }
        return Asked::End;
    }
    if before.ends_with([';', '\n']) {
        return Asked::Hidden("`: turn end` stands behind `&&`, so that a command that fails is still seen");
    }
    Asked::No
}

/// Per-session state for the current turn: whether a REPL script asked `: turn end`, and whether Stop already refused once.
#[derive(Default)]
struct TurnState {
    prompt: Option<Value>,
    script_asked: bool,
    refused: bool,
}

/// The turn a script asked to end, and whether Stop already refused once, kept separate so a Stop refusal never causes an
/// unrelated Poll/REPL call to close the turn and a deferred end never drops `stop_hook_active`.
#[derive(Default)]
pub(crate) struct Waiting(BTreeMap<String, TurnState>);

const WAITING_MAX: usize = 256;

impl Waiting {
    fn entry(&mut self, session: &str, payload: &Object) -> &mut TurnState {
        let prompt = payload.get("prompt_id").cloned();
        if self.0.len() >= WAITING_MAX && !self.0.contains_key(session) {
            self.0.pop_first();
        }
        let state = self.0.entry(session.to_owned()).or_default();
        if state.prompt != prompt {
            *state = TurnState { prompt, script_asked: false, refused: false };
        }
        state
    }

    pub(crate) fn mark_script(&mut self, session: &str, payload: &Object) {
        self.entry(session, payload).script_asked = true;
    }

    /// Consume a pending script `: turn end` for this turn, keeping `refused` if Stop already held once.
    pub(crate) fn take_script(&mut self, session: &str, payload: &Object) -> Option<bool> {
        let state = self.0.get_mut(session)?;
        if state.prompt.as_ref() != payload.get("prompt_id") || !state.script_asked {
            return None;
        }
        state.script_asked = false;
        let refused = state.refused;
        if !refused {
            self.0.remove(session);
        }
        Some(refused)
    }

    /// Whether Stop already refused in this turn (clearing any stale script flag while preserving `refused`).
    pub(crate) fn refused(&mut self, session: &str, payload: &Object) -> bool {
        let Some(state) = self.0.get_mut(session) else { return false };
        if state.prompt.as_ref() != payload.get("prompt_id") {
            self.0.remove(session);
            return false;
        }
        state.script_asked = false;
        let refused = state.refused;
        if !refused {
            self.0.remove(session);
        }
        refused
    }

    pub(crate) fn mark_refused(&mut self, session: &str, payload: &Object) {
        let state = self.entry(session, payload);
        state.script_asked = false;
        state.refused = true;
    }

    pub(crate) fn clear(&mut self, session: &str) {
        self.0.remove(session);
    }
}

/// Whether this call is one a REPL script made.
pub(crate) fn inside_script(payload: &Object) -> bool {
    payload.get("tool_use_id").and_then(Value::as_str).is_some_and(|id| id.starts_with("repl_"))
}

/// Whether the result of a script came back with something else the agent has not seen: a message, another task's end.
pub(crate) fn brings_more(payload: &Object) -> bool {
    // The hook's client cuts a long result: what stands behind the cut is unknown.
    if payload.get("tool_response").is_some_and(|r| r.get("head").is_some() && r.get("sha256").is_some()) {
        return true;
    }
    let said = payload.get("tool_response").map(Value::to_string).unwrap_or_default().replace('\\', "");
    said.split("<event ").skip(1).any(|event| {
        let head = event.split('>').next().unwrap_or("");
        !head.contains("kind=\"repl-eval\"") && !head.contains("kind=\"repl-status\"")
    })
}

/// Whether the session has a `/goal` that is not met, from its transcript when readable, else `refocus_goal.json`.
pub(crate) fn has_goal(global_dir: &Path, settings: &BTreeMap<String, Value>, payload: &Object, session: &str) -> bool {
    if let Some(transcript) = payload.get("transcript_path").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        if let Some(live) = crate::facts::refocus_goal::live_goal(global_dir, settings, transcript, session) {
            return live;
        }
    }
    let kept = crate::settle::session_dir(global_dir, session).join("refocus_goal.json");
    // fail-open-allow: without a readable goal the turn ends as in a session that has none
    std::fs::read(kept).ok().and_then(|raw| serde_json::from_slice::<Value>(&raw).ok()).is_some_and(|doc| doc.get("goal").is_some_and(|goal| !goal.is_null()))
}

/// Whether a watch of `seat` stands that would wake it.
pub(crate) fn watched(global_dir: &Path, seat: &str, proc_root: &Path) -> bool {
    let settings = fleetd_chat::settings::Settings::new(global_dir);
    !fleetd_chat::beacons::registered_waits(&fleetd_chat::beacons::registry_dir(global_dir), seat, fleetd_infra::time::now_epoch(), proc_root, &settings).is_empty()
}

pub(crate) fn on(settings: &BTreeMap<String, Value>) -> bool {
    settings.get(SETTING).and_then(Value::as_bool).unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_bool(SETTING))
}

pub(crate) fn hands_rows(notes: &[String]) -> bool {
    notes.iter().any(|note| ROWS.iter().any(|prefix| note.contains(prefix)))
}

/// The Stop Claude Code would have asked, made of the call that ends the turn.
pub(crate) fn stop_payload(payload: &Object, refused_before: bool) -> Object {
    let mut stop = payload.clone();
    for key in ["tool_name", "tool_input", "tool_response", "tool_use_id", "duration_ms"] {
        stop.remove(key);
    }
    stop.insert("hook_event_name".into(), json!("Stop"));
    stop.insert("stop_hook_active".into(), json!(refused_before));
    stop.insert("last_assistant_message".into(), json!("."));
    stop
}

/// Why a Stop's answer keeps the turn open, or None where it lets it end.
pub(crate) fn held(action: &str, stderr: &str, exit: i64) -> Option<String> {
    if !crate::settle::stop_blocks(action, exit) {
        return None;
    }
    let reason = serde_json::from_str::<Value>(action.trim()).ok().and_then(|doc| doc.get("reason").and_then(Value::as_str).map(str::to_owned));
    Some(reason.filter(|r| !r.trim().is_empty()).unwrap_or_else(|| stderr.trim().to_owned()))
}

/// The command as the agent wrote it: the hub's cost guard wraps it on the way.
pub(crate) fn written(trap_root: &Path, payload: &Object) -> Option<String> {
    let command = payload.get("tool_input")?.get("command")?.as_str()?;
    Some(crate::hubcost::trap_payload(trap_root, command).unwrap_or_else(|| command.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: reached-people: an end asked behind a pipe or a semicolon would close the turn on a command that failed
    // unseen: the message that was refused would count as sent.
    #[test]
    fn a_turn_ends_only_behind_a_command_whose_failure_would_show() {
        for (command, want) in [
            (": turn end", Asked::End),
            ("fleet dm a -- 'x | y' && : turn end", Asked::End),
            ("cd /w\nfleet chat ack 1 done --task task/2 &&\n  : turn end\n", Asked::End),
            ("echo ': turn end'", Asked::No),
            ("echo : turn end", Asked::No),
            ("git status", Asked::No),
        ] {
            assert_eq!(asked(command), want, "{command}");
        }
        for command in ["fleet dm a -- x 2>&1 | tail -1 && : turn end", "fleet dm a -- x; : turn end", "fleet dm a -- x\n: turn end"] {
            assert!(matches!(asked(command), Asked::Hidden(_)), "{command}");
        }
    }

    #[test]
    fn what_a_script_asked_ends_only_its_own_turn() {
        let turn = |id: &str| json!({"prompt_id": id}).as_object().unwrap().clone();
        let mut waiting = Waiting::default();
        waiting.mark_script("s", &turn("one"));
        assert_eq!(waiting.take_script("s", &turn("two")), None);
        waiting.mark_script("s", &turn("two"));
        assert_eq!(waiting.take_script("s", &turn("two")), Some(false));
        assert_eq!(waiting.take_script("s", &turn("two")), None);
        waiting.mark_refused("s", &turn("two"));
        assert_eq!(waiting.take_script("s", &turn("two")), None);
        assert!(waiting.refused("s", &turn("two")));
        assert!(hands_rows(&["[fab chat dm -> a] b: hi".into()]));
        let result = |kinds: &[&str]| json!({"tool_response": kinds.iter().map(|k| format!("<event nonce=\"a\" kind=\"{k}\">x</event>")).collect::<String>()}).as_object().unwrap().clone();
        assert!(!brings_more(&result(&["repl-eval", "repl-status"])));
        assert!(brings_more(&result(&["repl-eval", "task-notification"])));
    }
}
