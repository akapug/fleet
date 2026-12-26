//! Vendor hook event & payload adapters (`agy:*`, `devin:*`, `opencode:*`, Cursor camelCase, Grok's payload)
//! and canonical harness gate rendering.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use fleetd_infra::json;
use fleetd_seats::seathooks::{CURSOR_TOOLS, DEVIN_TOOLS, GROK_TOOLS};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::{Event, Judgment, Object, Verdict};
use fleetd_infra::json::truthy as json_truthy;

pub const ARGV_GUARD_PREFIX: &str = "[fleet argv-guard] BLOCKED: ";

/// The agy spellings answered locally when not dynamically routed (`agy.py ANSWERED_HERE`).
pub const ANSWERED_HERE: &[&str] = &["agy:PreInvocation"];

/// Extract the spoken event name from a hook request (`event` or `payload.hook_event_name`).
pub fn extract_hook_event(request: &Object) -> Option<&str> {
    request
        .get("event")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            request
                .get("payload")
                .and_then(Value::as_object)
                .and_then(|p| p.get("hook_event_name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
}

/// Configurable bounds for the agy adapter's held-context and transcript-proof caches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterConfig {
    pub agy_held_conversations: usize,
    pub agy_held_chars: usize,
    pub agy_served_conversations: usize,
    pub agy_proof_bytes: usize,
    /// Render `PreToolUse` refusals as JSON deny with exit 0 instead of exit 2 + stderr.
    pub json_deny_pretool: bool,
    /// Render `Stop` refusals as JSON `{"decision":"block","reason":...}` exit 0 instead of exit 2.
    pub json_block_stop: bool,
}

impl Default for AdapterConfig {
    fn default() -> Self {
        Self {
            agy_held_conversations: 256,
            agy_held_chars: 16_000,
            agy_served_conversations: 256,
            agy_proof_bytes: 1_048_576,
            json_deny_pretool: false,
            json_block_stop: false,
        }
    }
}

/// Which vendor adapter owns a spoken event name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdapterKind {
    Cursor,
    Agy,
    Devin,
    Grok,
    OpenCode,
}

impl AdapterKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Cursor => "cursor",
            Self::Agy => "agy",
            Self::Devin => "devin",
            Self::Grok => "grok",
            Self::OpenCode => "opencode",
        }
    }

    pub fn is_answered_here(self, spoken: &str) -> bool {
        matches!(self, Self::Agy) && ANSWERED_HERE.contains(&spoken)
    }

    pub fn importing_claude_hooks(harness: &str) -> Option<Self> {
        matches!(harness.trim().to_ascii_lowercase().as_str(), "devin").then_some(Self::Devin)
    }
}

/// Identify the vendor adapter for `event`, or `None` for canonical / unrecognized names.
pub fn adapter_of(event: &str) -> Option<AdapterKind> {
    if cursor_canonical(event).is_some() {
        return Some(AdapterKind::Cursor);
    }
    if agy_canonical(event).is_some() || ANSWERED_HERE.contains(&event) {
        return Some(AdapterKind::Agy);
    }
    if devin_canonical(event).is_some() {
        return Some(AdapterKind::Devin);
    }
    if opencode_canonical(event).is_some() {
        return Some(AdapterKind::OpenCode);
    }
    None
}

/// The vendor adapter of one call: its event name's, else Grok's when a payload under Claude's event name carries the key
/// only Grok writes (`hookEventName`, on every event: xai-org/grok-build xai-grok-hooks/src/event.rs). Never a seat's name.
pub fn adapter_for(spoken: &str, payload: &Object) -> Option<AdapterKind> {
    adapter_of(spoken).or_else(|| {
        (spoken.parse::<Event>().is_ok() && payload.get("hookEventName").is_some_and(Value::is_string)).then_some(AdapterKind::Grok)
    })
}

/// Rendered harness response before vendor translation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedAnswer {
    pub action: String,
    pub stderr: String,
    pub exit: i64,
    pub denied: bool,
}

/// Translated vendor response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdaptedAnswer {
    pub action: String,
    pub stderr: String,
    pub exit: i64,
    pub context_dropped: bool,
}

pub fn detect_harness(environ: &BTreeMap<String, String>) -> Option<String> {
    if let Some(named) = environ
        .get("FLEET_AGENT_HARNESS")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        return Some(named);
    }
    if environ
        .get("CLAUDE_CODE_SESSION_ID")
        .is_some_and(|s| !s.is_empty())
        || environ.get("CLAUDECODE").is_some_and(|s| !s.is_empty())
    {
        return Some("claude".to_string());
    }
    None
}

pub fn should_deny_json(
    environ: &BTreeMap<String, String>,
    settings: &BTreeMap<String, Value>,
) -> bool {
    let Some(harness) = detect_harness(environ) else {
        return false;
    };
    settings
        .get("judge.deny_json_harnesses")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(harness.as_str())))
}

/// Render a canonical [`Judgment`] into harness stdout (`action`), `stderr`, and `exit`.
pub fn render_judgment(event: Event, judgment: &Judgment, cfg: &AdapterConfig) -> RenderedAnswer {
    let is_context_event = event.renders_notes();
    let aside: String = if is_context_event {
        String::new()
    } else {
        judgment
            .notes
            .iter()
            .filter(|s| !s.is_empty())
            .map(|n| format!("{n}\n"))
            .collect()
    };
    let opens = if event == Event::PreToolUse {
        ARGV_GUARD_PREFIX
    } else {
        ""
    };
    match &judgment.verdict {
        Verdict::Refuse { reason } | Verdict::Missing { reason, .. } => {
            if event == Event::PreToolUse && cfg.json_deny_pretool {
                let why = if reason.starts_with("[fleet ") {
                    reason.clone()
                } else {
                    format!("{opens}{reason}")
                };
                return RenderedAnswer {
                    action: deny_json(event, &why),
                    stderr: aside,
                    exit: 0,
                    denied: true,
                };
            }
            if event == Event::Stop && cfg.json_block_stop {
                let body = encode_json(&json!({
                    "decision": "block",
                    "reason": reason,
                }));
                return RenderedAnswer {
                    action: body,
                    stderr: String::new(),
                    exit: 0,
                    denied: true,
                };
            }
            if event.is_gate() {
                RenderedAnswer {
                    action: String::new(),
                    stderr: format!("{aside}{opens}{reason}\n"),
                    exit: 2,
                    denied: true,
                }
            } else {
                let body = encode_json(&json!({
                    "decision": "block",
                    "reason": reason,
                }));
                RenderedAnswer {
                    action: body,
                    stderr: String::new(),
                    exit: 0,
                    denied: true,
                }
            }
        }
        Verdict::Allow { updated_input } => {
            let mut spec = Map::new();
            if event == Event::PreToolUse {
                if let Some(updated) = updated_input {
                    spec.insert("permissionDecision".to_string(), Value::String("allow".into()));
                    spec.insert("updatedInput".to_string(), Value::Object(updated.clone()));
                }
            }
            if is_context_event && !judgment.notes.is_empty() {
                let separator = if event == Event::PreToolUse { "\n" } else { "\n\n" };
                spec.insert(
                    "additionalContext".to_string(),
                    Value::String(judgment.notes.join(separator)),
                );
            }
            let action = if event == Event::PreCompact {
                let said = judgment.notes.iter().filter(|n| !n.is_empty()).cloned().collect::<Vec<_>>().join("\n");
                return RenderedAnswer { action: if said.is_empty() { said } else { said + "\n" }, stderr: String::new(), exit: 0, denied: false };
            } else if spec.is_empty() {
                String::new()
            } else {
                spec.insert(
                    "hookEventName".to_string(),
                    Value::String(event.as_str().to_string()),
                );
                encode_json(&json!({ "hookSpecificOutput": Value::Object(spec) }))
            };
            RenderedAnswer {
                action,
                stderr: aside,
                exit: 0,
                denied: false,
            }
        }
    }
}

/// The title a Claude call's main session reads now, at a prompt or a session start (Claude Code sends it with both), and
/// whether fleet's own carry message gave it. A start names its session; a copy or a fork made inside the running process has
/// none to carry, so Claude Code titles it from its first message, the carry's after a compaction. Whether the title owes the
/// seat its name is duty 2's rule ([`fleetd_seats::duty::owed_session_title`]). A subagent's call has no title to give.
pub(crate) fn main_session_title(event: Event, payload: &Object) -> Option<(&str, bool)> {
    if !matches!(event, Event::UserPromptSubmit | Event::SessionStart) || payload.get("agent_id").is_some_and(json::truthy) {
        return None;
    }
    let title = payload.get("session_title").and_then(Value::as_str)?;
    Some((title, title.starts_with(crate::powercompact::CARRY_TAG)))
}

/// `action`, a Claude answer of `event`, with `title` as the session's name (Claude Code's `sessionTitle`, the same as a
/// `/rename`) beside all it already says.
pub(crate) fn with_session_title(event: Event, action: String, title: &str) -> String {
    let mut doc = if action.is_empty() {
        Map::from_iter([("hookSpecificOutput".to_string(), json!({ "hookEventName": event.as_str() }))])
    } else {
        match json::decode::<Value>(action.as_bytes()) {
            Ok(Value::Object(doc)) => doc,
            _ => return action,
        }
    };
    let Some(spec) = doc.get_mut("hookSpecificOutput").and_then(Value::as_object_mut) else { return action };
    spec.insert("sessionTitle".to_string(), Value::String(title.to_string()));
    encode_json(&Value::Object(doc))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AgyInvocationKey {
    Steps(i64),
    Record(i64),
}

/// Process-local state owned by a [`HooksDuty`] or host instance for `agy:*` adapters.
#[derive(Default)]
struct AgyMemory {
    held: VecDeque<(String, String)>,
    served: VecDeque<(String, i64)>,
    pending: VecDeque<(String, i64)>,
    woken: VecDeque<(String, Option<AgyInvocationKey>)>,
}

/// Stateful vendor adapter coordinator (`agy:PreInvocation` routing, held context, and translation).
pub struct AdapterRuntime {
    cfg: AdapterConfig,
    agy: Mutex<AgyMemory>,
}

impl AdapterRuntime {
    pub fn new(cfg: AdapterConfig) -> Self {
        Self {
            cfg,
            agy: Mutex::new(AgyMemory::default()),
        }
    }

    pub fn config(&self) -> &AdapterConfig {
        &self.cfg
    }

    /// Dynamically route `agy:PreInvocation` to `UserPromptSubmit` when transcript proof shows
    /// an unserved opener (a `USER_INPUT` step or a delivered notice), or return `None` to answer locally.
    pub fn route(&self, kind: AdapterKind, spoken: &str, payload: &Object) -> Option<(Event, Object)> {
        if !matches!(kind, AdapterKind::Agy) || spoken != "agy:PreInvocation" {
            return None;
        }
        let (text, step) = self.agy_prompt_proof(payload)?;
        let mut out = payload.clone();
        out.insert(
            "hook_event_name".to_string(),
            Value::String(Event::UserPromptSubmit.as_str().to_string()),
        );
        out.insert("prompt".to_string(), Value::String(text));
        let conversation = non_empty_str(&out, "conversationId").map(str::to_string);
        if non_empty_str(&out, "session_id").is_none() {
            if let Some(ref conv) = conversation {
                out.insert("session_id".to_string(), Value::String(conv.clone()));
            }
        }
        if non_empty_str(&out, "cwd").is_none() {
            if let Some(root) = first_string(&out, "workspacePaths") {
                out.insert("cwd".to_string(), Value::String(root));
            }
        }
        normalize_agy_transcript_fields(&mut out);
        if let Some(conv) = conversation {
            let mut guard = self.agy.lock().unwrap_or_else(|e| e.into_inner());
            guard.pending.retain(|(c, _)| c != &conv);
            guard.pending.push_back((conv, step));
            while guard.pending.len() > self.cfg.agy_served_conversations {
                guard.pending.pop_front();
            }
        }
        if let Some(opened) = self.agy_invocation(payload) {
            self.agy_mark_woken(&opened);
        }
        Some((Event::UserPromptSubmit, out))
    }

    /// Answer an `ANSWERED_HERE` vendor event locally (draining any held agy context).
    pub fn answer_here(&self, kind: AdapterKind, spoken: &str, payload: &Object) -> String {
        self.answer_here_with_wake(kind, spoken, payload, String::new())
    }

    /// Answer an `ANSWERED_HERE` vendor event locally, placing an opening wake's pinned lane ahead of held context.
    pub(crate) fn answer_here_with_wake(&self, kind: AdapterKind, spoken: &str, payload: &Object, wake_pinned: String) -> String {
        if !matches!(kind, AdapterKind::Agy) { return "{}".to_string(); }
        let held = self.agy_take(non_empty_str(payload, "conversationId"));
        let said = match (wake_pinned.is_empty(), held.is_empty()) {
            (true, true) => String::new(),
            (false, true) => wake_pinned,
            (true, false) => held,
            (false, false) => format!("{wake_pinned}\n\n{held}"),
        };
        if !said.is_empty() { agy_steps_json(&said) } else { agy_neutral(spoken) }
    }

    pub(crate) fn agy_invocation(&self, payload: &Object) -> Option<(String, Option<AgyInvocationKey>)> {
        if payload.get("invocationNum").and_then(Value::as_i64) != Some(0) { return None; }
        let conv = non_empty_str(payload, "conversationId")?.to_string();
        if let Some(start) = payload.get("initialNumSteps").and_then(Value::as_i64) {
            return Some((conv, Some(AgyInvocationKey::Steps(start))));
        }
        let key = non_empty_str(payload, "transcriptPath")
            .map(resolve_agy_transcript_path)
            .and_then(|p| last_non_system_sdk_object(&p, self.cfg.agy_proof_bytes))
            .and_then(|r| r.get("step_index").and_then(Value::as_i64))
            .map(AgyInvocationKey::Record);
        Some((conv, key))
    }

    /// Mark an invocation as woken once (`agy._woken`); returns `false` if already marked with the same key.
    pub(crate) fn agy_mark_woken(&self, opened: &(String, Option<AgyInvocationKey>)) -> bool {
        let (conv, key) = opened;
        let mut g = self.agy.lock().unwrap_or_else(|e| e.into_inner());
        if key.is_some() && g.woken.iter().any(|(c, k)| c == conv && k == key) { return false; }
        g.woken.retain(|(c, _)| c != conv);
        g.woken.push_back((conv.clone(), key.clone()));
        while g.woken.len() > self.cfg.agy_served_conversations { g.woken.pop_front(); }
        true
    }

    pub(crate) fn agy_unmark_woken(&self, opened: &(String, Option<AgyInvocationKey>)) {
        let mut g = self.agy.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = g.woken.iter().position(|(c, k)| c == &opened.0 && k == &opened.1) { g.woken.remove(pos); }
    }

    /// Clear in-memory wake marks for a conversation after a context boundary (fold, compaction, or session start).
    pub(crate) fn agy_forget_conversation(&self, conv: &str) {
        if conv.is_empty() { return; }
        let mut g = self.agy.lock().unwrap_or_else(|e| e.into_inner());
        g.woken.retain(|(c, _)| c != conv);
    }

    /// Mark a routed `agy:PreInvocation` step as served once its answer has been produced.
    pub fn settle(&self, kind: AdapterKind, spoken: &str, payload: &Object) {
        if !matches!(kind, AdapterKind::Agy) || spoken != "agy:PreInvocation" {
            return;
        }
        let Some(conv) = non_empty_str(payload, "conversationId") else {
            return;
        };
        let mut guard = self.agy.lock().unwrap_or_else(|e| e.into_inner());
        let step = guard
            .pending
            .iter()
            .position(|(c, _)| c == conv)
            .and_then(|pos| guard.pending.remove(pos))
            .map(|(_, s)| s);
        if let Some(step) = step {
            guard.served.retain(|(c, _)| c != conv);
            guard.served.push_back((conv.to_string(), step));
            while guard.served.len() > self.cfg.agy_served_conversations {
                guard.served.pop_front();
            }
        }
    }

    /// Normalize a vendor request into a canonical `(Event, Object)`.
    pub fn normalize_request(
        &self,
        kind: AdapterKind,
        spoken: &str,
        payload: &Object,
    ) -> Result<(Event, Object), String> {
        match kind {
            AdapterKind::Devin => devin_request(spoken, payload),
            AdapterKind::Cursor => cursor_request(spoken, payload),
            AdapterKind::Agy => agy_request(spoken, payload),
            AdapterKind::Grok => grok_request(spoken, payload),
            AdapterKind::OpenCode => opencode_request(spoken, payload),
        }
    }

    /// Translate a rendered canonical answer into the vendor CLI's wire format.
    pub fn translate_answer(
        &self,
        kind: AdapterKind,
        event: Event,
        rendered: &RenderedAnswer,
        normalized_payload: Option<&Object>,
    ) -> AdaptedAnswer {
        match kind {
            AdapterKind::Devin => devin_answer(
                event,
                &rendered.action,
                &rendered.stderr,
                rendered.exit,
                normalized_payload,
            ),
            AdapterKind::Cursor => {
                cursor_answer(event, &rendered.action, &rendered.stderr, rendered.exit)
            }
            AdapterKind::Grok => grok_answer(event, rendered, normalized_payload),
            AdapterKind::OpenCode => opencode_answer(event, rendered, normalized_payload),
            AdapterKind::Agy => self.agy_answer(
                event,
                &rendered.action,
                &rendered.stderr,
                rendered.exit,
                normalized_payload,
            ),
        }
    }

    fn agy_hold(&self, conversation: Option<&str>, text: &str) -> bool {
        let Some(conv) = conversation.filter(|s| !s.is_empty()) else {
            return false;
        };
        if text.is_empty() {
            return false;
        }
        let mut guard = self.agy.lock().unwrap_or_else(|e| e.into_inner());
        let prev = guard
            .held
            .iter()
            .position(|(c, _)| c == conv)
            .and_then(|pos| guard.held.remove(pos))
            .map(|(_, t)| t)
            .unwrap_or_default();
        let combined = if prev.is_empty() {
            text.to_string()
        } else {
            format!("{prev}\n\n{text}")
        };
        let total = combined.chars().count();
        let trimmed = if total > self.cfg.agy_held_chars {
            combined
                .chars()
                .skip(total - self.cfg.agy_held_chars)
                .collect()
        } else {
            combined
        };
        guard.held.push_back((conv.to_string(), trimmed));
        while guard.held.len() > self.cfg.agy_held_conversations {
            guard.held.pop_front();
        }
        true
    }

    fn agy_take(&self, conversation: Option<&str>) -> String {
        let Some(conv) = conversation.filter(|s| !s.is_empty()) else {
            return String::new();
        };
        let mut guard = self.agy.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .held
            .iter()
            .position(|(c, _)| c == conv)
            .and_then(|pos| guard.held.remove(pos))
            .map(|(_, t)| t)
            .unwrap_or_default()
    }

    fn agy_prompt_proof(&self, payload: &Object) -> Option<(String, i64)> {
        match payload.get("invocationNum") {
            None | Some(Value::Null) => {}
            Some(v) if v.as_i64() == Some(0) => {}
            _ => return None,
        }
        let conversation = non_empty_str(payload, "conversationId")?;
        let raw_path = non_empty_str(payload, "transcriptPath")?;
        let path = resolve_agy_transcript_path(raw_path);
        let last = last_non_system_sdk_object(&path, self.cfg.agy_proof_bytes)?;
        let step = last.get("step_index").and_then(Value::as_i64)?;
        let content = last.get("content").and_then(Value::as_str).unwrap_or("");
        let text = match last.get("type").and_then(Value::as_str) {
            Some("USER_INPUT") => extract_user_request_words(content),
            // A delivered notice (a chat wake, a finished background task) opens a turn on its own words.
            Some("SYSTEM_MESSAGE") if content.contains(AGY_DELIVERED) => agy_notice(content),
            _ => return None,
        };
        if text.trim().is_empty() {
            return None;
        }
        let guard = self.agy.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, served_step)) = guard.served.iter().find(|(c, _)| c == conversation) {
            if step <= *served_step {
                return None;
            }
        }
        Some((text, step))
    }

    fn agy_answer(
        &self,
        event: Event,
        out: &str,
        err: &str,
        code: i64,
        payload: Option<&Object>,
    ) -> AdaptedAnswer {
        let (doc, text) = read_out_json(out);
        let spec = doc.get("hookSpecificOutput").and_then(Value::as_object);
        let (context, blocked) = extract_context_and_blocked(&doc, &text);
        let conversation = payload.and_then(|m| non_empty_str(m, "session_id"));
        let mut out_err = err.to_string();
        let mut dropped = false;
        let reply = match event {
            Event::PreToolUse => {
                let decision = spec
                    .and_then(|s| s.get("permissionDecision"))
                    .and_then(Value::as_str);
                let body = if code == 2 || decision == Some("deny") {
                    let why = if code == 2 {
                        err.trim().to_string()
                    } else {
                        spec.and_then(|s| s.get("permissionDecisionReason"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string()
                    };
                    out_err.clear();
                    py_json_obj(&[
                        ("decision", Value::String("deny".to_string())),
                        ("reason", Value::String(why)),
                    ])
                } else if decision == Some("ask") {
                    let why = spec
                        .and_then(|s| s.get("permissionDecisionReason"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    py_json_obj(&[
                        ("decision", Value::String("ask".to_string())),
                        ("reason", Value::String(why)),
                    ])
                } else if let Some(upd) = spec
                    .and_then(|s| s.get("updatedInput"))
                    .and_then(Value::as_object)
                {
                    let mut given = upd.clone();
                    if let Some(Value::String(cmd)) = given.remove("command") {
                        given.insert("CommandLine".to_string(), Value::String(cmd));
                    }
                    py_json_obj(&[
                        ("decision", Value::String("allow".to_string())),
                        ("overwrite", Value::Object(given)),
                    ])
                } else {
                    py_json_obj(&[("decision", Value::String("ask".to_string()))])
                };
                if let Some(ref ctx) = context {
                    if !ctx.is_empty() {
                        dropped = !self.agy_hold(conversation, ctx);
                    }
                }
                body
            }
            Event::PostToolUse => {
                let said = join_non_empty(&[context.as_deref(), blocked.as_deref()]);
                if !said.is_empty() {
                    dropped = !self.agy_hold(conversation, &said);
                }
                "{}".to_string()
            }
            Event::SessionStart => {
                let said = join_non_empty(&[context.as_deref(), blocked.as_deref()]);
                if !said.is_empty() {
                    agy_steps_json(&said)
                } else {
                    "{}".to_string()
                }
            }
            Event::UserPromptSubmit => {
                let held = self.agy_take(conversation);
                let held_opt = (!held.is_empty()).then_some(held.as_str());
                let said = join_non_empty(&[held_opt, context.as_deref()]);
                if let Some(reason) = blocked {
                    encode_json(&json!({
                        "errorMessage": { "userMessage": reason },
                        "terminationBehavior": "terminate",
                    }))
                } else if !said.is_empty() {
                    agy_steps_json(&said)
                } else {
                    "{}".to_string()
                }
            }
            Event::Stop => {
                let why = if code == 2 {
                    err.trim().to_string()
                } else {
                    blocked.unwrap_or_default()
                };
                if !why.is_empty() {
                    out_err.clear();
                    py_json_obj(&[
                        ("decision", Value::String("continue".to_string())),
                        ("reason", Value::String(why)),
                    ])
                } else {
                    dropped = context.as_deref().is_some_and(|s| !s.is_empty());
                    py_json_obj(&[("decision", Value::String(String::new()))])
                }
            }
            _ => {
                dropped = context.as_deref().is_some_and(|s| !s.is_empty());
                "{}".to_string()
            }
        };
        AdaptedAnswer {
            action: reply,
            stderr: out_err,
            exit: 0,
            context_dropped: dropped,
        }
    }
}


const DEVIN_EXEC_FIELDS: &[&str] = &[
    "command",
    "shell_id",
    "workdir",
    "timeout",
    "tty",
    "shell_flavor",
    "env",
];

fn devin_canonical(spoken: &str) -> Option<Event> {
    match spoken {
        "devin:SessionStart" => Some(Event::SessionStart),
        "devin:UserPromptSubmit" => Some(Event::UserPromptSubmit),
        "devin:PreToolUse" => Some(Event::PreToolUse),
        "devin:PostToolUse" => Some(Event::PostToolUse),
        "devin:Stop" => Some(Event::Stop),
        "devin:SubagentStart" => Some(Event::SubagentStart),
        "devin:SubagentStop" => Some(Event::SubagentStop),
        "devin:PreCompact" => Some(Event::PreCompact),
        "devin:PostCompact" => Some(Event::PostCompact),
        "devin:SessionEnd" => Some(Event::SessionEnd),
        _ => None,
    }
}

/// The call's `cwd` is the folder its shell tool names, a relative one from the call's own.
fn enter_workdir(out: &mut Object, wd: &str) {
    let resolved = if wd.starts_with('/') {
        Some(fleetd_infra::shell::normpath(wd))
    } else {
        out.get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| s.starts_with('/'))
            .map(|base| fleetd_infra::shell::normpath(&format!("{base}/{wd}")))
    };
    if let Some(cwd) = resolved {
        out.insert("cwd".to_string(), Value::String(cwd));
    }
}

fn devin_request(spoken: &str, payload: &Object) -> Result<(Event, Object), String> {
    let event = devin_canonical(spoken).ok_or_else(|| format!("unknown devin event: {spoken}"))?;
    let mut out = payload.clone();
    out.insert(
        "hook_event_name".to_string(),
        Value::String(event.as_str().to_string()),
    );
    if out.get("tool_name").and_then(Value::as_str) == Some("exec") {
        let tool_input = out.get("tool_input").and_then(Value::as_object);
        let has_cmd = tool_input.and_then(|m| m.get("command")).and_then(Value::as_str).is_some();
        if has_cmd {
            let workdir = tool_input
                .and_then(|m| m.get("workdir"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            out.insert("tool_name".to_string(), Value::String("Bash".to_string()));
            if let Some(wd) = workdir {
                enter_workdir(&mut out, &wd);
            }
        }
    } else if let Some((tool, name)) = non_empty_str(&out, "tool_name").and_then(|tool| DEVIN_TOOLS.iter().find(|(spoken, _)| *spoken == tool)) {
        let mut given = match out.remove("tool_input") {
            Some(Value::Object(given)) => given,
            _ => Map::new(),
        };
        let (name, read) = vendor_args(tool, name, &mut given);
        if let (Err(why), Event::PreToolUse, "Bash" | "Write" | "Edit" | "NotebookEdit") = (read, event, name) {
            out.insert(UNREAD_WRITE.to_string(), Value::String(why));
        }
        out.insert("tool_name".to_string(), Value::String(name.to_string()));
        out.insert("tool_input".to_string(), Value::Object(given));
    }
    Ok((event, out))
}

/// The fields Devin's `write_to_process` sends one of (its own words for them, CLI 3000.15.14): `text_input` as it stands, and
/// `bytes_input` with keys in angle brackets, `y<CR>`. The adapter leaves the one it read beside the line the rules judge.
const DEVIN_TYPED: [&str; 2] = ["text_input", "bytes_input"];

/// What is typed, as the lines a shell reads: Enter ends one, and no other key is a word of it.
fn typed_lines(given: &Object) -> Option<String> {
    if let Some(text) = given.get(DEVIN_TYPED[0]).and_then(Value::as_str) {
        return Some(text.to_string());
    }
    let mut rest = given.get(DEVIN_TYPED[1]).and_then(Value::as_str)?;
    let mut lines = String::with_capacity(rest.len());
    while let Some(at) = rest.find('<') {
        lines.push_str(&rest[..at]);
        let key = rest[at + 1..].split('>').next().filter(|key| {
            rest.len() > at + 1 + key.len() && (matches!(*key, "CR" | "LF" | "BS" | "ESC" | "UP" | "DOWN" | "LEFT" | "RIGHT") || key.starts_with("C-"))
        });
        if matches!(key, Some("CR" | "LF")) {
            lines.push('\n');
        } else if key.is_none() {
            lines.push('<');
        }
        rest = &rest[at + 1 + key.map_or(0, |key| key.len() + 1)..];
    }
    lines.push_str(rest);
    Some(lines)
}

fn devin_answer(
    event: Event,
    out: &str,
    err: &str,
    code: i64,
    payload: Option<&Object>,
) -> AdaptedAnswer {
    if event == Event::PreToolUse && code == 2 && !err.trim().is_empty() {
        let body = encode_json(&json!({
            "hookSpecificOutput": {
                "hookEventName": event.as_str(),
                "permissionDecision": "deny",
                "permissionDecisionReason": err.trim(),
            }
        }));
        return AdaptedAnswer {
            action: body,
            stderr: String::new(),
            exit: 0,
            context_dropped: false,
        };
    }
    let said = out.trim();
    if matches!(event, Event::SessionStart | Event::UserPromptSubmit | Event::SubagentStart) && code == 0 && !said.is_empty() && !said.starts_with('{') {
        let inner = py_json_obj(&[
            ("hookEventName", Value::String(event.as_str().to_string())),
            ("additionalContext", Value::String(said.to_string())),
        ]);
        return AdaptedAnswer {
            action: format!("{{\"hookSpecificOutput\": {inner}}}"),
            stderr: err.to_string(),
            exit: code,
            context_dropped: false,
        };
    }
    if event == Event::PreToolUse && said.starts_with('{') {
        if let Ok(Value::Object(mut doc)) = json::decode::<Value>(said.as_bytes()) {
            // A changed input goes back in the fields the tool takes. Only `exec` takes the ones the rules read it under.
            let exec = payload.is_some_and(|p| {
                non_empty_str(p, "tool_name") == Some("Bash")
                    && !p.get("tool_input").and_then(Value::as_object).is_some_and(|given| DEVIN_TYPED.iter().any(|key| given.contains_key(*key)))
            });
            let changed = match doc.get_mut("hookSpecificOutput").and_then(Value::as_object_mut) {
                Some(spec) if !exec => spec.remove("updatedInput").is_some(),
                Some(spec) => spec.get_mut("updatedInput").and_then(Value::as_object_mut).is_some_and(|given| {
                    let all = given.len();
                    given.retain(|key, _| DEVIN_EXEC_FIELDS.contains(&key.as_str()));
                    given.len() != all
                }),
                None => false,
            };
            if changed {
                return AdaptedAnswer {
                    action: py_json_dumps(&Value::Object(doc)),
                    stderr: err.to_string(),
                    exit: code,
                    context_dropped: false,
                };
            }
        }
    }
    AdaptedAnswer {
        action: out.to_string(),
        stderr: err.to_string(),
        exit: code,
        context_dropped: false,
    }
}


fn cursor_canonical(spoken: &str) -> Option<Event> {
    match spoken {
        "preToolUse" => Some(Event::PreToolUse),
        "postToolUse" => Some(Event::PostToolUse),
        "beforeSubmitPrompt" => Some(Event::UserPromptSubmit),
        "stop" => Some(Event::Stop),
        "preCompact" => Some(Event::PreCompact),
        "sessionStart" => Some(Event::SessionStart),
        "sessionEnd" => Some(Event::SessionEnd),
        "subagentStop" => Some(Event::SubagentStop),
        _ => None,
    }
}

fn cursor_request(spoken: &str, payload: &Object) -> Result<(Event, Object), String> {
    let event = cursor_canonical(spoken).ok_or_else(|| format!("unknown cursor event: {spoken}"))?;
    let mut out = payload.clone();
    out.insert(
        "hook_event_name".to_string(),
        Value::String(event.as_str().to_string()),
    );
    if non_empty_str(&out, "session_id").is_none() {
        if let Some(conv) = non_empty_str(&out, "conversation_id").map(str::to_string) {
            out.insert("session_id".to_string(), Value::String(conv));
        }
    }
    if non_empty_str(&out, "cwd").is_none() {
        if let Some(root) = first_string(&out, "workspace_roots") {
            out.insert("cwd".to_string(), Value::String(root));
        }
    }
    if matches!(event, Event::PreToolUse | Event::PostToolUse) {
        let tool = non_empty_str(&out, "tool_name")
            .map(str::to_string)
            .ok_or_else(|| "no tool_name".to_string())?;
        let mut given = match out.get("tool_input") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(m)) => m.clone(),
            Some(Value::String(s)) => match json::decode::<Value>(s.as_bytes()) {
                Ok(Value::Object(m)) => m,
                Ok(_) => return Err("tool_input is not an object".to_string()),
                Err(_) => return Err("tool_input is not JSON".to_string()),
            },
            Some(_) => return Err("tool_input is not an object".to_string()),
        };
        if let Some((_, name)) = CURSOR_TOOLS.iter().find(|(spoken, _)| *spoken == tool) {
            let (name, read) = vendor_args(&tool, name, &mut given);
            if let (Err(why), Event::PreToolUse) = (read, event) {
                out.insert(UNREAD_WRITE.to_string(), Value::String(why));
            }
            if name == "Bash" {
                if let Some(wd) = non_empty_str(&given, "cwd").map(str::to_string) {
                    enter_workdir(&mut out, &wd);
                }
            }
            out.insert("tool_name".to_string(), Value::String(name.to_string()));
        }
        out.insert("tool_input".to_string(), Value::Object(given));
        if event == Event::PostToolUse && !out.contains_key("tool_response") {
            if let Some(resp) = out.get("tool_output").cloned() {
                let parsed = match resp {
                    Value::String(ref s) => json::decode::<Value>(s.as_bytes()).unwrap_or(resp),
                    other => other,
                };
                out.insert("tool_response".to_string(), parsed);
            }
        }
    }
    if event == Event::Stop && !out.contains_key("stop_hook_active") {
        let active = out.get("loop_count").is_some_and(json_truthy);
        out.insert("stop_hook_active".to_string(), Value::Bool(active));
    }
    Ok((event, out))
}

fn cursor_answer(event: Event, out: &str, err: &str, code: i64) -> AdaptedAnswer {
    let (doc, text) = read_out_json(out);
    let spec = doc.get("hookSpecificOutput").and_then(Value::as_object);
    let (context, blocked) = extract_context_and_blocked(&doc, &text);
    let mut out_err = err.to_string();
    let mut dropped = false;
    let reply = match event {
        Event::PreToolUse => {
            let decision = spec
                .and_then(|s| s.get("permissionDecision"))
                .and_then(Value::as_str);
            let body = if code == 2 || decision == Some("deny") {
                let why = if code == 2 {
                    err.trim().to_string()
                } else {
                    spec.and_then(|s| s.get("permissionDecisionReason"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                };
                out_err.clear();
                py_json_obj(&[
                    ("permission", Value::String("deny".to_string())),
                    ("user_message", Value::String(why.clone())),
                    ("agent_message", Value::String(why)),
                ])
            } else if decision == Some("ask") {
                let why = spec
                    .and_then(|s| s.get("permissionDecisionReason"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                py_json_obj(&[
                    ("permission", Value::String("ask".to_string())),
                    ("user_message", Value::String(why.clone())),
                    ("agent_message", Value::String(why)),
                ])
            } else if let Some(upd) = spec
                .and_then(|s| s.get("updatedInput"))
                .filter(|v| v.is_object())
            {
                py_json_obj(&[
                    ("permission", Value::String("allow".to_string())),
                    ("updated_input", upd.clone()),
                ])
            } else {
                py_json_obj(&[("permission", Value::String("allow".to_string()))])
            };
            dropped = context.as_deref().is_some_and(|s| !s.is_empty());
            body
        }
        Event::PostToolUse | Event::SessionStart => {
            let said = join_non_empty(&[context.as_deref(), blocked.as_deref()]);
            if !said.is_empty() {
                py_json_obj(&[("additional_context", Value::String(said))])
            } else {
                "{}".to_string()
            }
        }
        Event::UserPromptSubmit => {
            if let Some(reason) = blocked {
                py_json_obj(&[
                    ("continue", Value::Bool(false)),
                    ("user_message", Value::String(reason)),
                ])
            } else {
                dropped = context.as_deref().is_some_and(|s| !s.is_empty());
                py_json_obj(&[("continue", Value::Bool(true))])
            }
        }
        Event::Stop => {
            let why = if code == 2 {
                err.trim().to_string()
            } else {
                blocked.unwrap_or_default()
            };
            if !why.is_empty() {
                out_err.clear();
                py_json_obj(&[("followup_message", Value::String(why))])
            } else {
                "{}".to_string()
            }
        }
        _ => {
            dropped = context.as_deref().is_some_and(|s| !s.is_empty());
            "{}".to_string()
        }
    };
    AdaptedAnswer {
        action: reply,
        stderr: out_err,
        exit: 0,
        context_dropped: dropped,
    }
}


/// The other tools Grok has: none writes a file or runs a command in the seat's tree, and no rule is bound to one.
const GROK_PLAIN: &[&str] = &[
    "list_dir", "lsp", "web_search", "web_fetch", "ask_user_question", "get_command_or_subagent_output", "get_terminal_command_output",
    "get_task_output", "wait_commands_or_subagents", "wait_tasks", "search_tool", "use_tool", "enter_plan_mode", "exit_plan_mode",
    "scheduler_create", "scheduler_delete", "scheduler_list", "memory_search", "memory_get", "image_gen", "image_edit", "image_to_video",
    "reference_to_video", "update_goal", "workflow", "send_feedback", "send_subagent_message", "ListMcpResources",
];

/// Grok's payload key in Claude's spelling: snake case, and the names Claude gives four of them.
fn grok_key(key: &str) -> String {
    match key {
        "toolResult" => "tool_response".to_string(),
        "subagentId" => "agent_id".to_string(),
        "subagentType" => "agent_type".to_string(),
        "modelId" => "model".to_string(),
        _ => key.chars().fold(String::with_capacity(key.len() + 4), |mut out, c| {
            if c.is_ascii_uppercase() {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
            out
        }),
    }
}

fn grok_request(spoken: &str, payload: &Object) -> Result<(Event, Object), String> {
    let event: Event = spoken.parse().map_err(|_| format!("unknown grok event: {spoken}"))?;
    let camel = |key: &str| key.contains(|c: char| c.is_ascii_uppercase());
    // Grok's current source copies some keys to snake case; its own camel-case key is the one it keeps true.
    let mut out: Object = payload.iter().filter(|(key, _)| !camel(key)).map(|(key, value)| (key.clone(), value.clone())).collect();
    out.extend(payload.iter().filter(|(key, _)| camel(key)).map(|(key, value)| (grok_key(key), value.clone())));
    out.insert("hook_event_name".to_string(), Value::String(event.as_str().to_string()));
    // A helper's own call names the helper's kind and runs in the helper's own session.
    if payload.contains_key("subagentType") && non_empty_str(&out, "agent_id").is_none() {
        if let Some(session) = out.get("session_id").cloned() {
            out.insert("agent_id".to_string(), session);
        }
    }
    if non_empty_str(&out, "cwd").is_none() {
        if let Some(root) = out.get("workspace_root").cloned() {
            out.insert("cwd".to_string(), root);
        }
    }
    if matches!(event, Event::PreToolUse | Event::PostToolUse | Event::PostToolUseFailure) {
        let tool = non_empty_str(&out, "tool_name").map(str::to_string).ok_or_else(|| "no toolName".to_string())?;
        let (mut given, whole) = match out.remove("tool_input") {
            Some(Value::Object(given)) => (given, true),
            Some(Value::String(text)) => json::decode::<Object>(text.as_bytes()).map_or((Map::new(), false), |given| (given, true)),
            _ => (Map::new(), true),
        };
        let known = GROK_TOOLS.iter().find(|(grok, rules)| *grok == tool || *rules == tool).map(|(_, rules)| *rules);
        let (name, read) = match known {
            Some(name) if whole => vendor_args(&tool, name, &mut given),
            Some(name) => (name, Err(format!("{tool} came with its arguments cut at Grok's 128 KiB hook limit (make it in smaller parts)"))),
            // An MCP tool comes as `<server>__<tool>`, the dispatcher's own name left out.
            None if tool.contains("__") && !tool.starts_with("mcp__") => {
                out.insert("tool_name".to_string(), Value::String(format!("mcp__{tool}")));
                ("", Ok(()))
            }
            None => {
                if event == Event::PreToolUse && !tool.starts_with("mcp__") && !GROK_PLAIN.contains(&tool.as_str()) {
                    out.insert(UNKNOWN_TOOL.to_string(), Value::String(format!("grok:{tool}")));
                }
                ("", Ok(()))
            }
        };
        if !name.is_empty() {
            out.insert("tool_name".to_string(), Value::String(name.to_string()));
        }
        if matches!(name, "Bash" | "Monitor") {
            if let Some(wd) = non_empty_str(&given, "workdir").or_else(|| non_empty_str(&given, "working_directory")).map(str::to_string) {
                enter_workdir(&mut out, &wd);
            }
        }
        if let (Err(why), true, "Bash" | "Monitor" | "Write" | "Edit") = (read, event == Event::PreToolUse, name) {
            out.insert(UNREAD_WRITE.to_string(), Value::String(why));
        }
        out.insert("tool_input".to_string(), Value::Object(given));
    }
    Ok((event, out))
}

/// A Grok, Devin or Cursor call's arguments in the fields the rules read: the tool's name there, and whether every argument read.
fn vendor_args(tool: &str, name: &'static str, given: &mut Object) -> (&'static str, Result<(), String>) {
    // The texts move and are not copied, as [`agy_write_fields`]'s do.
    let text = |from: &mut Object, spellings: [&str; 2], rules: &str| match spellings.iter().find_map(|key| from.remove(*key)) {
        Some(text @ Value::String(_)) => {
            from.insert(rules.to_string(), text);
            Ok(())
        }
        _ => Err(format!("{tool} has no {}", spellings[0])),
    };
    let path = |from: &mut Object, spellings: &[&str]| {
        let mut named: Vec<String> = spellings.iter().filter_map(|key| non_empty_str(from, key).map(str::to_string)).collect();
        named.dedup();
        match named.len() {
            0 => Err(format!("{tool} has no {}", spellings[0])),
            1 => {
                spellings.iter().for_each(|key| drop(from.remove(*key)));
                from.insert("file_path".to_string(), Value::String(named.remove(0)));
                Ok(())
            }
            _ => Err(format!("{tool} names two files")),
        }
    };
    const FILE: &[&str] = &["file_path", "filePath", "path"];
    match (tool, name) {
        ("write_to_process", _) => {
            let line = typed_lines(given).ok_or_else(|| format!("{tool} has no {}", DEVIN_TYPED[0]));
            (name, line.map(|line| drop(given.insert("command".to_string(), Value::String(line)))))
        }
        (_, "Bash" | "Monitor") => {
            let command = given.get("command").is_some_and(Value::is_string);
            (name, command.then_some(()).ok_or_else(|| format!("{tool} has no command")))
        }
        ("apply_patch" | "patch", _) => (name, one_file_patch(given)),
        ("hashline_edit", _) => match path(given, FILE).and_then(|()| hashline(given)) {
            Ok(name) => (name, Ok(())),
            Err(why) => (name, Err(why)),
        },
        // What a delete leaves is an empty file, and the path rules judge it as that write.
        ("Delete", _) => {
            given.insert("content".to_string(), Value::String(String::new()));
            (name, path(given, FILE))
        }
        (_, "Write") => (name, path(given, FILE).and_then(|()| text(given, ["content", "contents"], "content"))),
        (_, "Edit") => (name, path(given, FILE)
            .and_then(|()| text(given, ["old_string", "oldString"], "old_string"))
            .and_then(|()| text(given, ["new_string", "newString"], "new_string"))),
        // The one write tool whose file the rules read elsewhere.
        (_, "NotebookEdit") => (name, path(given, &["notebook_path", "file_path", "path"]).map(|()| {
            let file = given.remove("file_path").unwrap_or_default();
            given.insert("notebook_path".to_string(), file);
        })),
        (_, "Read") => (name, path(given, &["target_file", "file_path", "filePath", "path"])),
        (_, "Agent") => {
            if let Some(background) = given.remove("background") {
                given.insert("run_in_background".to_string(), background);
            }
            // OpenCode's `subagent` names its kind in `agent`; the brief rules read Claude's `subagent_type`.
            if tool == "subagent" && non_empty_str(given, "subagent_type").is_none() {
                if let Some(agent) = non_empty_str(given, "agent").map(str::to_string) {
                    given.insert("subagent_type".to_string(), Value::String(opencode_agent_kind(&agent).to_string()));
                }
            }
            (name, Ok(()))
        }
        _ => (name, Ok(())),
    }
}

/// `apply_patch`'s one text, `*** Update File: <path>` and the lines it takes out and puts in, as the Edit of the file it names.
/// A patch that changes several files is no one Edit, and a rule judges one file a call, so it is said and held.
fn one_file_patch(given: &mut Object) -> Result<(), String> {
    let Some(Value::String(patch)) = ["patch", "input", "patchText"].iter().find_map(|key| given.remove(*key)) else {
        return Err("apply_patch has no patch".to_string());
    };
    const HEADS: [&str; 4] = ["*** Add File:", "*** Update File:", "*** Delete File:", "*** Move to:"];
    let mut files: Vec<&str> = patch.lines().filter_map(|line| HEADS.iter().find_map(|head| line.trim_start().strip_prefix(head))).map(str::trim).collect();
    files.dedup();
    let file = match files[..] {
        [] | [""] => return Err("apply_patch names no file".to_string()),
        [file] => file.to_string(),
        _ => return Err("apply_patch changes more than one file (send one patch a file)".to_string()),
    };
    let side = |sign: char| patch.lines().filter_map(|line| line.strip_prefix(sign)).collect::<Vec<_>>().join("\n");
    let (old, new) = (side('-'), side('+'));
    for (key, text) in [("file_path", file), ("old_string", old), ("new_string", new)] {
        given.insert(key.to_string(), Value::String(text));
    }
    Ok(())
}

/// `hashline_edit`'s `edits` name lines by anchor and carry no old text. The operation that writes the whole file is a
/// Write; any other set is an Edit that adds its texts, so a rule that counts what a file grows to counts every one.
fn hashline(given: &mut Object) -> Result<&'static str, String> {
    let listed = match given.remove("edits") {
        Some(Value::String(text)) => json::decode::<Value>(text.as_bytes()).unwrap_or(Value::Null),
        other => other.unwrap_or(Value::Null),
    };
    let ops = match listed {
        Value::Array(ops) => ops,
        one @ Value::Object(_) => vec![one],
        _ => return Err("hashline_edit has no edits".to_string()),
    };
    let mut texts = Vec::with_capacity(ops.len());
    for op in &ops {
        let text = op.get("content").and_then(Value::as_str).ok_or_else(|| "hashline_edit has no content".to_string())?;
        if op.get("op").and_then(Value::as_str) == Some("write") {
            given.insert("content".to_string(), Value::String(text.to_string()));
            return Ok("Write");
        }
        texts.push(text);
    }
    given.insert("old_string".to_string(), Value::String(String::new()));
    given.insert("new_string".to_string(), Value::String(texts.join("\n")));
    Ok("Edit")
}

/// Claude's own answer, which Grok reads (xai-grok-hooks/src/runner), but for three things. A refusal is said twice: exit 2,
/// whose stderr Grok shows one line of, and the decision that keeps the reason's other lines. Grok puts an `updatedInput`
/// in place of the whole call, so only a shell tool's goes back: the others' fields were renamed on the way in. And it
/// reads no context from the events it only reports.
fn grok_answer(event: Event, rendered: &RenderedAnswer, payload: Option<&Object>) -> AdaptedAnswer {
    let mut action = rendered.action.clone();
    let mut context_dropped = false;
    match event {
        Event::PreToolUse if rendered.exit == 2 && action.is_empty() => action = deny_json(event, rendered.stderr.trim()),
        Event::PreToolUse if !matches!(payload.and_then(|p| non_empty_str(p, "tool_name")), Some("Bash" | "Monitor")) => {
            let (mut doc, _) = read_out_json(&action);
            let rewrite = doc.get_mut("hookSpecificOutput").and_then(Value::as_object_mut).and_then(|spec| spec.remove("updatedInput"));
            if rewrite.is_some() {
                action = encode_json(&Value::Object(doc));
            }
        }
        Event::SessionStart | Event::UserPromptSubmit | Event::SubagentStart | Event::PreCompact => context_dropped = rendered.exit == 0 && !action.is_empty(),
        _ => {}
    }
    AdaptedAnswer { action, stderr: rendered.stderr.clone(), exit: rendered.exit, context_dropped }
}

// ---------------------------------------------------------------------------
// OpenCode adapter (2.4.4; the payload is fleet's own plugin's, fleetd-seats opencode_plugin.js)
// ---------------------------------------------------------------------------

fn opencode_canonical(spoken: &str) -> Option<Event> {
    match spoken {
        "opencode:PreToolUse" => Some(Event::PreToolUse),
        "opencode:SessionStart" => Some(Event::SessionStart),
        _ => None,
    }
}

/// OpenCode's built-in subagent kind -> the brief's kind name the spawn rules read (classbrief.agent_types,
/// READ_ONLY_TYPES): `general` is the working helper a builder brief starts; `explore` is the read-only one (`Explore`).
/// Any other agent name is passed as the seat configured it.
fn opencode_agent_kind(agent: &str) -> &str {
    match agent {
        "general" => "builder",
        "explore" => "Explore",
        other => other,
    }
}

fn opencode_request(spoken: &str, payload: &Object) -> Result<(Event, Object), String> {
    let event = opencode_canonical(spoken).ok_or_else(|| format!("unknown opencode event: {spoken}"))?;
    let mut out = payload.clone();
    out.insert("hook_event_name".to_string(), Value::String(event.as_str().to_string()));
    // A SessionStart carries no tool: the compaction carry asks it with the session and the source alone.
    if event == Event::SessionStart {
        return Ok((event, out));
    }
    let tool = non_empty_str(&out, "tool_name").map(str::to_string).ok_or_else(|| "no tool_name".to_string())?;
    if let Some((_, name)) = fleetd_seats::seathooks::OPENCODE_TOOLS.iter().find(|(spoken, _)| *spoken == tool) {
        let mut given = match out.remove("tool_input") {
            Some(Value::Object(given)) => given,
            _ => Map::new(),
        };
        let (name, read) = vendor_args(&tool, name, &mut given);
        if let (Err(why), "Bash" | "Write" | "Edit") = (read, name) {
            out.insert(UNREAD_WRITE.to_string(), Value::String(why));
        }
        if let ("Bash", Some(wd)) = (name, non_empty_str(&given, "workdir").map(str::to_string)) {
            enter_workdir(&mut out, &wd);
        }
        out.insert("tool_name".to_string(), Value::String(name.to_string()));
        out.insert("tool_input".to_string(), Value::Object(given));
    }
    Ok((event, out))
}

/// OpenCode's answer is Grok's, and its plugin keeps a rule's advice from the before-call answer and appends it to the
/// call's result content in execute.after (fleetd-seats opencode_plugin.js), so the advice is not dropped.
fn opencode_answer(event: Event, rendered: &RenderedAnswer, payload: Option<&Object>) -> AdaptedAnswer {
    let mut adapted = grok_answer(event, rendered, payload);
    // Grok reads no SessionStart context; OpenCode's plugin reads the answer's additionalContext, so it is not dropped.
    if event == Event::SessionStart && !rendered.action.is_empty() {
        adapted.context_dropped = false;
    }
    adapted
}


fn agy_canonical(spoken: &str) -> Option<Event> {
    match spoken {
        "agy:SessionStart" => Some(Event::SessionStart),
        "agy:PreToolUse" => Some(Event::PreToolUse),
        "agy:PostToolUse" => Some(Event::PostToolUse),
        "agy:Stop" => Some(Event::Stop),
        _ => None,
    }
}

fn agy_neutral(spoken: &str) -> String {
    match spoken {
        "agy:PreToolUse" => py_json_obj(&[("decision", Value::String("ask".to_string()))]),
        "agy:Stop" => py_json_obj(&[("decision", Value::String(String::new()))]),
        _ => "{}".to_string(),
    }
}

fn agy_steps_json(text: &str) -> String {
    encode_json(&json!({
        "injectSteps": [{ "systemMessage": { "systemMessage": text } }]
    }))
}

/// Where an adapter says why a write's or a command's arguments did not read; [`unread_write`] refuses the call on it.
const UNREAD_WRITE: &str = "_fleet_unread_write";

/// Where an adapter names a tool its CLI has and fleet has never heard of, `<cli>:<tool>`: the call runs, and is counted.
const UNKNOWN_TOOL: &str = "_fleet_unknown_tool";

/// The tool [`UNKNOWN_TOOL`] names for this call.
pub(crate) fn unknown_tool(payload: &Object) -> Option<&str> {
    non_empty_str(payload, UNKNOWN_TOOL)
}

/// The refusal of a call whose arguments the adapter could not put in the rules' fields. Answering it
/// `hook_unavailable` would let the client run it with no write or command rule asked.
pub(crate) fn unread_write(payload: &Object) -> Option<String> {
    let why = non_empty_str(payload, UNREAD_WRITE)?;
    Some(format!("{why}: no rule can judge it, so it is held. Send the call again with each argument it takes."))
}

/// agy's own write tools under the names and fields the write rules are bound to:
/// - `write_file {Path, Content, Overwrite}` -> `Write`
/// - `edit_file {Path, Target, Replacement}` -> `Edit` or `{Path, Edits: [{Target, Replacement}]}` -> `MultiEdit`
/// - `write_to_file {TargetFile, CodeContent}` -> `Write`
/// - `replace_file_content {TargetFile, TargetContent, ReplacementContent}` -> `Edit`
/// - `multi_replace_file_content {TargetFile, ReplacementChunks: [{TargetContent, ReplacementContent}]}` -> `MultiEdit`
/// - `notebook_edit {NotebookPath | Path | TargetFile | notebook_path, NewSource?}` -> `NotebookEdit`
///
/// Returns the rule-facing name and whether every required argument read. None for any other tool.
fn agy_write(tool: &str, given: &mut Object) -> Option<(&'static str, Result<(), String>)> {
    let name = match tool {
        "write_file" | "write_to_file" => "Write",
        "edit_file" if given.get("Edits").is_some_and(|edits| !edits.is_null()) => "MultiEdit",
        "edit_file" | "replace_file_content" => "Edit",
        "multi_replace_file_content" => "MultiEdit",
        "notebook_edit" => "NotebookEdit",
        _ => return None,
    };
    Some((name, agy_write_fields(tool, name, given)))
}

fn agy_write_fields(tool: &str, name: &str, given: &mut Object) -> Result<(), String> {
    // The texts move and are not copied: a second copy would put a large write over the payload fact's cap, and an
    // answer past that cap leaves the call unchecked.
    let text = |from: &mut Object, agys: &str, rules: &str| match from.remove(agys) {
        Some(text @ Value::String(_)) => {
            from.insert(rules.to_string(), text);
            Ok(())
        }
        _ => Err(format!("{tool} has no {agys}")),
    };
    if name == "NotebookEdit" {
        given.remove("file_path");
        let path = non_empty_str(given, "NotebookPath")
            .or_else(|| non_empty_str(given, "Path"))
            .or_else(|| non_empty_str(given, "TargetFile"))
            .or_else(|| non_empty_str(given, "notebook_path"))
            .map(str::to_string)
            .ok_or_else(|| format!("{tool} has no NotebookPath"))?;
        given.insert("notebook_path".to_string(), Value::String(path));
        let new_source = if given.get("new_source").is_some_and(Value::is_string) {
            None
        } else {
            ["NewSource", "CodeContent", "Content"]
                .iter()
                .find_map(|key| given.remove(*key).filter(Value::is_string))
        };
        if let Some(src) = new_source {
            given.insert("new_source".to_string(), src);
        }
        return Ok(());
    }
    // The path agy writes is its own path key (`Path` or `TargetFile`): a `file_path` the agent sent beside it names nothing.
    given.remove("file_path");
    let path_key = match tool {
        "write_to_file" | "replace_file_content" | "multi_replace_file_content" => "TargetFile",
        _ => "Path",
    };
    let path = non_empty_str(given, path_key)
        .map(str::to_string)
        .ok_or_else(|| format!("{tool} has no {path_key}"))?;
    given.insert("file_path".to_string(), Value::String(path));
    match (tool, name) {
        ("write_file", "Write") => text(given, "Content", "content"),
        ("write_to_file", "Write") => match given.remove("CodeContent").or_else(|| given.remove("Content")) {
            Some(content @ Value::String(_)) => {
                given.insert("content".to_string(), content);
                Ok(())
            }
            _ => Err(format!("{tool} has no CodeContent")),
        },
        ("edit_file", "Edit") => text(given, "Target", "old_string").and_then(|()| text(given, "Replacement", "new_string")),
        ("replace_file_content", "Edit") => {
            text(given, "TargetContent", "old_string").and_then(|()| text(given, "ReplacementContent", "new_string"))
        }
        _ => {
            let (list_key, old_key, new_key) = if tool == "multi_replace_file_content" {
                ("ReplacementChunks", "TargetContent", "ReplacementContent")
            } else {
                ("Edits", "Target", "Replacement")
            };
            let listed = match given.remove(list_key) {
                Some(Value::String(raw)) => json::decode::<Value>(raw.as_bytes())
                    .map_err(|_| format!("{tool} has {list_key} that do not read as JSON"))?,
                other => other.unwrap_or(Value::Null),
            };
            let Value::Array(mut edits) = listed else {
                return Err(format!("{tool} has {list_key} that are no list"));
            };
            for row in &mut edits {
                let obj = row
                    .as_object_mut()
                    .ok_or_else(|| format!("{tool} has {list_key} that hold something other than an edit"))?;
                text(obj, old_key, "old_string").and_then(|()| text(obj, new_key, "new_string"))?;
            }
            given.insert("edits".to_string(), Value::Array(edits));
            Ok(())
        }
    }
}

fn agy_request(spoken: &str, payload: &Object) -> Result<(Event, Object), String> {
    let event = agy_canonical(spoken).ok_or_else(|| format!("unknown agy event: {spoken}"))?;
    let mut out = payload.clone();
    out.insert(
        "hook_event_name".to_string(),
        Value::String(event.as_str().to_string()),
    );
    if non_empty_str(&out, "session_id").is_none() {
        if let Some(conv) = non_empty_str(&out, "conversationId").map(str::to_string) {
            out.insert("session_id".to_string(), Value::String(conv));
        }
    }
    if non_empty_str(&out, "cwd").is_none() {
        if let Some(root) = first_string(&out, "workspacePaths") {
            out.insert("cwd".to_string(), Value::String(root));
        }
    }
    if matches!(event, Event::PreToolUse | Event::PostToolUse) {
        let call = out
            .get("toolCall")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| "no toolCall".to_string())?;
        let tool = non_empty_str(&call, "name")
            .map(str::to_string)
            .ok_or_else(|| "no toolCall.name".to_string())?;
        let args = match call.get("args") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(m)) => m.clone(),
            // Held below for its missing Path / CommandLine: unanswered, the write or command would run unchecked.
            Some(_)
                if matches!(
                    tool.as_str(),
                    "run_command"
                        | "write_file"
                        | "edit_file"
                        | "write_to_file"
                        | "replace_file_content"
                        | "multi_replace_file_content"
                        | "notebook_edit"
                ) =>
            {
                Map::new()
            }
            Some(_) => return Err("toolCall.args is not an object".to_string()),
        };
        let mut given = args.clone();
        let written = agy_write(&tool, &mut given);
        let mapped = match tool.as_str() {
            "run_command" => "Bash".to_string(),
            "read_file" | "view_file" => "Read".to_string(),
            "invoke_subagent" => "Agent".to_string(),
            // agy's own schema of `manage_subagents` names four actions, none a start; an action it does not name is judged as one.
            "manage_subagents" if !matches!(args.get("Action").and_then(Value::as_str), Some("list" | "list_peers" | "kill" | "kill_all")) => "Agent".to_string(),
            "send_message" => "SendMessage".to_string(),
            _ => written.as_ref().map_or_else(|| tool.clone(), |(name, _)| (*name).to_string()),
        };
        if let Some((_, Err(why))) = written {
            out.insert(UNREAD_WRITE.to_string(), Value::String(why));
        }
        if mapped == "Bash" {
            given.remove("command");
            match args.get("CommandLine").and_then(Value::as_str) {
                Some(line) => {
                    given.insert("command".to_string(), Value::String(line.to_string()));
                }
                None => {
                    out.insert(UNREAD_WRITE.to_string(), Value::String(format!("{tool} has no CommandLine")));
                }
            }
        } else if mapped == "Read" {
            let path = non_empty_str(&args, "Path")
                .or_else(|| non_empty_str(&args, "AbsolutePath"))
                .or_else(|| non_empty_str(&args, "path"));
            if let Some(p) = path {
                given.insert("file_path".to_string(), Value::String(p.to_string()));
            }
        } else if mapped == "Agent" {
            // Map agy's `invoke_subagent` fields (`Prompt`, `Role`, `TypeName`, `Model`) into Claude's `Agent` fields
            // so spawn rules (`subagent-cap`, `class-brief`, `door-notes`, `fable-spawn`, `spawn-wip`) see them.
            given.remove("prompt");
            given.remove("description");
            given.remove("subagent_type");
            given.remove("model");
            if let Some(prompt @ Value::String(_)) = given.remove("Prompt") {
                given.insert("prompt".to_string(), prompt);
            }
            if let Some(role @ Value::String(_)) = given.remove("Role") {
                given.insert("description".to_string(), role);
            }
            if let Some(kind @ Value::String(_)) = given.remove("TypeName") {
                given.insert("subagent_type".to_string(), kind);
            }
            if let Some(model @ Value::String(_)) = given.remove("Model") {
                given.insert("model".to_string(), model);
            }
        } else if mapped == "SendMessage" {
            // Map agy's `send_message` fields (`Recipient`, `Message`) into Claude's `SendMessage` fields (`to`,
            // `message`) so message and resume-cap rules (`subagent-cap`, `door-notes`) see them.
            given.remove("to");
            given.remove("recipient");
            given.remove("message");
            if let Some(to @ Value::String(_)) = given.remove("Recipient") {
                given.insert("to".to_string(), to);
            }
            if let Some(msg @ Value::String(_)) = given.remove("Message") {
                given.insert("message".to_string(), msg);
            }
        }
        out.insert("tool_name".to_string(), Value::String(mapped));
        out.insert("tool_input".to_string(), Value::Object(given));
        if let Some(id) = call.get("id").and_then(Value::as_str) {
            out.insert("tool_use_id".to_string(), Value::String(id.to_string()));
        }
        if event == Event::PostToolUse && !out.contains_key("tool_response") {
            let mut tr = Map::new();
            if let Some(err_val) = out.get("error").filter(|v| json_truthy(v)).cloned() {
                tr.insert("error".to_string(), err_val);
            }
            out.insert("tool_response".to_string(), Value::Object(tr));
        }
    }
    if event == Event::Stop && !out.contains_key("stop_hook_active") {
        let active = out.get("continuationActive").is_some_and(json_truthy);
        out.insert("stop_hook_active".to_string(), Value::Bool(active));
    }
    normalize_agy_transcript_fields(&mut out);
    Ok((event, out))
}

/// Map `<root>/conversations/<id>.{db,pb}` to its sibling `<root>/brain/<id>/.system_generated/logs/transcript.jsonl`
/// when that canonical transcript file exists on disk.
fn resolve_agy_conversations_sibling(path: &str) -> Option<String> {
    if path.is_empty() || path.ends_with('/') {
        return None;
    }
    let is_abs = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let n = parts.len();
    if n < 2 || parts[n - 2] != "conversations" {
        return None;
    }
    let id = parts[n - 1]
        .strip_suffix(".db")
        .or_else(|| parts[n - 1].strip_suffix(".pb"))?;
    if id.is_empty() || id == "." || id == ".." || id.contains(['\\', '\0']) {
        return None;
    }
    parts.truncate(n - 2);
    parts.extend(["brain", id, ".system_generated", "logs", "transcript.jsonl"]);
    let joined = parts.join("/");
    let candidate = if is_abs { format!("/{joined}") } else { joined };
    let norm = fleetd_tasks::lane_census::agy_transcript_of(&candidate)?;
    Path::new(&norm).is_file().then_some(norm)
}

fn resolve_agy_transcript_path(raw: &str) -> String {
    if let Some(norm) = fleetd_tasks::lane_census::agy_transcript_of(raw) {
        norm
    } else if let Some(sibling) = resolve_agy_conversations_sibling(raw) {
        sibling
    } else {
        raw.to_string()
    }
}

fn normalize_agy_transcript_fields(out: &mut Object) {
    let raw = non_empty_str(out, "transcript_path")
        .or_else(|| non_empty_str(out, "transcriptPath"))
        .map(str::to_string);
    let resolved = match raw {
        Some(tp) => Some(resolve_agy_transcript_path(&tp)),
        None => non_empty_str(out, "artifactDirectoryPath")
            .or_else(|| non_empty_str(out, "artifact_directory_path"))
            .and_then(|dir| {
                let candidate = format!("{}/.system_generated/logs/transcript.jsonl", dir.trim_end_matches('/'));
                fleetd_tasks::lane_census::agy_transcript_of(&candidate)
            }),
    };
    if let Some(normalized) = resolved {
        out.insert("transcript_path".to_string(), Value::String(normalized));
    }
}

/// agy's own hook-written transcript records (a SessionStart's or PreInvocation's injectSteps) carry this source.
const AGY_SDK_SOURCE: &str = "SYSTEM_SDK";
/// A notice the harness delivers into an agy conversation (source SYSTEM): `[Message] timestamp=... content=...`.
const AGY_DELIVERED: &str = "[Message] timestamp=";
const AGY_NOTICE_CLOSE: &str = "</SYSTEM_MESSAGE>";

/// A delivered notice's own text: from its `[Message]` marker, without the system wrapper agy puts around it.
fn agy_notice(content: &str) -> String {
    let body = content.find("[Message]").map_or(content, |i| &content[i..]);
    let body = body.find(AGY_NOTICE_CLOSE).map_or(body, |i| &body[..i]);
    body.trim().to_string()
}

pub(crate) fn extract_user_request_words(content: &str) -> String {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    let Some(start_idx) = content.find(OPEN) else {
        return content.to_string();
    };
    let after = &content[start_idx + OPEN.len()..];
    let body = match after.find(CLOSE) {
        Some(end_idx) => &after[..end_idx],
        None => after,
    };
    body.trim().to_string()
}

/// Scan backwards progressively (`64 KiB -> 256 KiB -> limit`) for the newest JSON object that is
/// not an agy `SYSTEM_MESSAGE` with `source == SYSTEM_SDK`, avoiding a 1 MiB cold read and full
/// multi-hundred-line JSON parse on every `agy:PreInvocation`.
fn last_non_system_sdk_object(path: &str, limit: usize) -> Option<Object> {
    if limit == 0 {
        return None;
    }
    let steps = [65_536usize.min(limit), 262_144usize.min(limit), limit];
    let mut tried = 0usize;
    for win in steps {
        if win <= tried {
            continue;
        }
        tried = win;
        // fail-open-allow: an unreadable or non-regular agy transcript answers no tail objects rather than stalling the hook
        let tail = crate::transcript_tail::read_tail_default(Path::new(path), win as u64).ok()?;
        let (raw, cut) = (tail.as_slice(), tail.truncated);
        let slice = if cut {
            match raw.iter().position(|&b| b == b'\n') {
                Some(nl) => &raw[nl + 1..],
                None => &[],
            }
        } else {
            raw
        };
        let text = String::from_utf8_lossy(slice);
        for line in text.lines().rev() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(Value::Object(map)) = json::decode::<Value>(trimmed.as_bytes()) {
                let is_sdk = map.get("type").and_then(Value::as_str) == Some("SYSTEM_MESSAGE")
                    && map.get("source").and_then(Value::as_str) == Some(AGY_SDK_SOURCE);
                if !is_sdk {
                    return Some(map);
                }
            }
        }
        if !cut {
            return None;
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Python-compatible JSON formatting & shared helpers
// ---------------------------------------------------------------------------

fn non_empty_str<'a>(map: &'a Object, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn first_string(map: &Object, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn json_as_py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => py_json_dumps(other),
    }
}

fn read_out_json(out: &str) -> (Object, String) {
    let text = out.trim();
    if text.starts_with('{') {
        if let Ok(Value::Object(doc)) = json::decode::<Value>(text.as_bytes()) {
            return (doc, String::new());
        }
    }
    (Map::new(), text.to_string())
}

fn extract_context_and_blocked(doc: &Object, text: &str) -> (Option<String>, Option<String>) {
    let spec = doc.get("hookSpecificOutput").and_then(Value::as_object);
    let ctx_val = spec
        .and_then(|s| s.get("additionalContext"))
        .filter(|v| json_truthy(v))
        .or_else(|| doc.get("additionalContext").filter(|v| json_truthy(v)));
    let context = if let Some(v) = ctx_val {
        Some(json_as_py_str(v))
    } else if !text.is_empty() {
        Some(text.to_string())
    } else {
        None
    };
    let blocked = if doc.get("decision").and_then(Value::as_str) == Some("block") {
        doc.get("reason").map(|v| match v {
            Value::Null => String::new(),
            other => json_as_py_str(other),
        })
    } else {
        None
    };
    (context, blocked)
}

fn join_non_empty(parts: &[Option<&str>]) -> String {
    parts
        .iter()
        .flatten()
        .copied()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Encode a JSON value via `fleetd_infra::json::encode`.
pub fn encode_json(v: &Value) -> String {
    json::encode(v)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_else(|| "{}".to_string())
}

pub fn deny_json(event: Event, why: &str) -> String {
    use fleetd_infra::pyjson::{dumps_spaced, PyJson};
    dumps_spaced(&PyJson::obj([(
        "hookSpecificOutput",
        PyJson::obj([
            ("hookEventName", PyJson::str(event.as_str())),
            ("permissionDecision", PyJson::str("deny")),
            ("permissionDecisionReason", PyJson::str(why)),
        ]),
    )]))
}

/// Alias for [`encode_json`].
pub fn py_json_dumps(v: &Value) -> String {
    encode_json(v)
}

fn py_json_obj(pairs: &[(&str, Value)]) -> String {
    let mut map = Map::new();
    for (k, v) in pairs {
        map.insert((*k).to_string(), v.clone());
    }
    encode_json(&Value::Object(map))
}

/// Bounded tail read window for AGY `CHECKPOINT` compaction-boundary detection (4 MiB).
const AGY_CHECKPOINT_TAIL_BYTES: u64 = 4 * 1024 * 1024;
/// Progressive cold-read initial tail window (64 KiB) before reading the remaining prefix.
const AGY_CHECKPOINT_FAST_TAIL: u64 = 64 * 1024;
/// Maximum conversations held in the incremental AGY checkpoint cache.
const AGY_CHECKPOINT_CACHE_MAX: usize = 128;
/// Heap byte ceiling for the incremental AGY checkpoint cache.
const AGY_CHECKPOINT_CACHE_MAX_BYTES: usize = 1 << 20;
/// Tail overlap bytes verified before accepting an append-only advance.
const AGY_CHECKPOINT_VERIFY_BYTES: usize = 4096;
/// Head probe bytes verified at `window_start` inside the 2 s racy window.
const AGY_CHECKPOINT_HEAD_PROBE: usize = 256;
/// Maximum trailing partial line retained between append-only advances.
const AGY_CHECKPOINT_MAX_TRAILING: usize = 64 * 1024;
/// Idle eviction TTL for cached AGY checkpoint entries (10 min).
const AGY_CHECKPOINT_IDLE: Duration = Duration::from_secs(600);
/// Git racy-clean window (2 s).
const AGY_CHECKPOINT_RACY_NS: i64 = 2_000_000_000;

/// Observation of AGY's `transcript.jsonl` compaction checkpoints (`type == "CHECKPOINT"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgyTranscriptCheckpoint {
    /// Transcript was readable: newest `CHECKPOINT` step index (if any in the tail),
    /// newest step index observed, earliest complete step index observed when truncated,
    /// and whether the tail was truncated before BOF.
    Read {
        latest_checkpoint: Option<i64>,
        latest_step: Option<i64>,
        earliest_step: Option<i64>,
        truncated: bool,
    },
    /// Transcript path was named in the payload, but could not be read (fail-safe: re-deliver).
    Unread,
}

#[derive(Clone)]
struct AgyCheckpointEntry {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    settled_proof: bool,
    window_start: u64,
    truncated: bool,
    head_probe: Vec<u8>,
    tail_overlap: Vec<u8>,
    trailing_partial: Vec<u8>,
    scanned_end: u64,
    latest_checkpoint: Option<(u64, i64)>,
    latest_step: Option<(u64, i64)>,
    earliest_step: Option<(u64, i64)>,
    last_access: Instant,
}

impl AgyCheckpointEntry {
    fn to_observation(&self) -> AgyTranscriptCheckpoint {
        AgyTranscriptCheckpoint::Read {
            latest_checkpoint: self.latest_checkpoint.map(|(_, step)| step),
            latest_step: self.latest_step.map(|(_, step)| step),
            earliest_step: self.earliest_step.map(|(_, step)| step),
            truncated: self.truncated,
        }
    }

    fn approx_bytes(&self) -> usize {
        self.head_probe.capacity()
            + self.tail_overlap.capacity()
            + self.trailing_partial.capacity()
            + 256
    }
}

#[derive(Default)]
struct AgyCheckpointCache {
    tick: u64,
    total_bytes: usize,
    entries: HashMap<PathBuf, (u64, AgyCheckpointEntry)>,
    order: BTreeMap<u64, PathBuf>,
}

impl AgyCheckpointCache {
    fn prune_idle(&mut self, now: Instant) {
        while let Some((&oldest_tick, oldest_path)) = self.order.first_key_value() {
            let expired = self
                .entries
                .get(oldest_path)
                .is_none_or(|(_, e)| now.saturating_duration_since(e.last_access) >= AGY_CHECKPOINT_IDLE);
            if !expired {
                break;
            }
            if let Some(path) = self.order.remove(&oldest_tick) {
                if let Some((_, entry)) = self.entries.remove(&path) {
                    self.total_bytes = self.total_bytes.saturating_sub(entry.approx_bytes());
                }
            }
        }
    }

    fn touch_and_clone(&mut self, path: &Path, now: Instant) -> Option<AgyCheckpointEntry> {
        self.prune_idle(now);
        let old_tick = self.entries.get(path)?.0;
        self.tick = self.tick.wrapping_add(1);
        if let Some(k) = self.order.remove(&old_tick) {
            self.order.insert(self.tick, k);
        }
        let slot = self.entries.get_mut(path)?;
        slot.0 = self.tick;
        slot.1.last_access = now;
        Some(slot.1.clone())
    }

    fn remove(&mut self, path: &Path) {
        if let Some((old_tick, entry)) = self.entries.remove(path) {
            self.order.remove(&old_tick);
            self.total_bytes = self.total_bytes.saturating_sub(entry.approx_bytes());
        }
    }

    fn put(&mut self, path: PathBuf, entry: AgyCheckpointEntry, now: Instant) {
        self.prune_idle(now);
        self.remove(&path);
        let cost = entry.approx_bytes();
        if cost > AGY_CHECKPOINT_CACHE_MAX_BYTES / 2 {
            return;
        }
        while self.entries.len() >= AGY_CHECKPOINT_CACHE_MAX
            || self.total_bytes.saturating_add(cost) > AGY_CHECKPOINT_CACHE_MAX_BYTES
        {
            let Some((_, oldest_path)) = self.order.pop_first() else {
                break;
            };
            if let Some((_, old)) = self.entries.remove(&oldest_path) {
                self.total_bytes = self.total_bytes.saturating_sub(old.approx_bytes());
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.order.insert(self.tick, path.clone());
        self.entries.insert(path, (self.tick, entry));
        self.total_bytes = self.total_bytes.saturating_add(cost);
    }
}

static AGY_CHECKPOINT_CACHE: OnceLock<Mutex<AgyCheckpointCache>> = OnceLock::new();

fn agy_checkpoint_cache() -> &'static Mutex<AgyCheckpointCache> {
    AGY_CHECKPOINT_CACHE.get_or_init(Default::default)
}

/// Process-wide heap census reading for the bounded incremental AGY checkpoint cache.
pub(crate) fn checkpoint_census() -> fleetd_infra::heap::Reading {
    let reading = fleetd_infra::heap::Reading::new(
        "hooks.adapters.agy_checkpoint",
        "adapters.rs:AGY_CHECKPOINT_CACHE",
        "bounded incremental AGY transcript checkpoint cache",
    )
    .bound(AGY_CHECKPOINT_CACHE_MAX)
    .bound_bytes(AGY_CHECKPOINT_CACHE_MAX_BYTES as u64);
    let Some(cache) = AGY_CHECKPOINT_CACHE.get() else {
        return reading.entries(0).bytes(0);
    };
    match fleetd_infra::heap::peek(cache) {
        Ok(mut held) => {
            held.prune_idle(Instant::now());
            reading
                .entries(held.entries.len())
                .bytes(held.total_bytes as u64)
        }
        Err(why) => reading.skipped(why),
    }
}

fn cp_stat_ns(secs: i64, nsec: i64) -> Option<i64> {
    secs.checked_mul(1_000_000_000)?.checked_add(nsec)
}

fn cp_is_settled(mtime_ns: Option<i64>, ctime_ns: Option<i64>) -> bool {
    let Some(now_ns) = fleetd_infra::time::unix_now_ns().and_then(|n| i64::try_from(n).ok()) else {
        return false;
    };
    let (Some(m), Some(c)) = (mtime_ns, ctime_ns) else {
        return false;
    };
    i128::from(now_ns) - i128::from(m.max(c)) > i128::from(AGY_CHECKPOINT_RACY_NS)
}

fn cp_read_exact(fh: &mut std::fs::File, offset: u64, len: usize) -> Option<Vec<u8>> {
    if len == 0 {
        return Some(Vec::new());
    }
    fh.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = Vec::with_capacity(len);
    fh.by_ref().take(len as u64).read_to_end(&mut buf).ok()?;
    (buf.len() == len).then_some(buf)
}

type StepAt = (u64, i64);
type HeadAndEarliest = (Vec<u8>, Option<StepAt>);

/// Scan `raw` (starting at file byte `base_offset`) in reverse for the newest `CHECKPOINT`
/// `(line_lo, step_index)` and newest `step_index` `(line_lo, step_index)`. When `skip_first` is
/// true, the first partial line up to and including the first `\n` is skipped.
fn cp_scan_slice_rev(
    raw: &[u8],
    base_offset: u64,
    skip_first: bool,
) -> (Option<StepAt>, Option<StepAt>) {
    let start_idx = if skip_first {
        match raw.iter().position(|&b| b == b'\n') {
            Some(nl) => nl + 1,
            None => return (None, None),
        }
    } else {
        0
    };
    let mut latest_checkpoint: Option<(u64, i64)> = None;
    let mut latest_step: Option<(u64, i64)> = None;
    let mut end = raw.len();
    while end > start_idx {
        let line_start = raw[start_idx..end]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(start_idx, |p| start_idx + p + 1);
        let line = &raw[line_start..end];
        end = line_start.saturating_sub(1);
        if line.is_empty() {
            continue;
        }
        let has_cp = line.windows(b"CHECKPOINT".len()).any(|w| w == b"CHECKPOINT");
        if latest_step.is_some() && !has_cp {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let step = obj.get("step_index").and_then(Value::as_i64);
        let file_lo = base_offset.saturating_add(line_start as u64);
        if latest_step.is_none() {
            if let Some(s) = step {
                latest_step = Some((file_lo, s));
            }
        }
        if has_cp && obj.get("type").and_then(Value::as_str) == Some("CHECKPOINT") {
            if let Some(s) = step {
                latest_checkpoint = Some((file_lo, s));
                if latest_step.is_some() {
                    break;
                }
            }
        }
    }
    (latest_checkpoint, latest_step)
}

fn cp_first_step_in_slice(
    raw: &[u8],
    base_offset: u64,
    skip_first: bool,
) -> Option<(u64, i64)> {
    let mut cursor = if skip_first {
        raw.iter().position(|&b| b == b'\n').map(|nl| nl + 1)?
    } else {
        0
    };
    while cursor < raw.len() {
        let rel_nl = raw[cursor..].iter().position(|&b| b == b'\n');
        let line_end = rel_nl.map_or(raw.len(), |p| cursor + p);
        let line = &raw[cursor..line_end];
        let file_lo = base_offset.saturating_add(cursor as u64);
        if !line.is_empty() {
            if let Some(step) = serde_json::from_slice::<Value>(line)
                .ok()
                .and_then(|v| v.get("step_index").and_then(Value::as_i64))
            {
                return Some((file_lo, step));
            }
        }
        match rel_nl {
            Some(p) => cursor += p + 1,
            None => break,
        }
    }
    None
}

/// Read the head probe (`<= 256 B`) and the first complete line's `step_index` at `window_start`
/// without reading the entire 4 MiB window. Returns `None` if a single line spans > 256 KiB so the
/// caller falls back to a full bounded tail read.
fn cp_read_earliest_at(
    fh: &mut std::fs::File,
    window_start: u64,
    file_size: u64,
) -> Option<HeadAndEarliest> {
    let avail = file_size.saturating_sub(window_start);
    if avail == 0 {
        return Some((Vec::new(), None));
    }
    let steps = [16_384u64, 65_536u64, 262_144u64];
    for want in steps {
        let read_len = usize::try_from(avail.min(want)).ok()?;
        let buf = cp_read_exact(fh, window_start, read_len)?;
        let head_probe = buf[..buf.len().min(AGY_CHECKPOINT_HEAD_PROBE)].to_vec();
        let reached_eof = window_start.saturating_add(read_len as u64) >= file_size;
        if let Some(first_nl) = buf.iter().position(|&b| b == b'\n') {
            let after = &buf[first_nl + 1..];
            // Only parse lines that are complete within `buf` (or up to EOF).
            let complete_end = if reached_eof {
                after.len()
            } else {
                match after.iter().rposition(|&b| b == b'\n') {
                    Some(last_nl) => last_nl + 1,
                    None => 0,
                }
            };
            if complete_end > 0 {
                if let Some(found) = cp_first_step_in_slice(
                    &after[..complete_end],
                    window_start.saturating_add(first_nl as u64 + 1),
                    false,
                ) {
                    return Some((head_probe, Some(found)));
                }
            }
            if reached_eof {
                return Some((head_probe, None));
            }
        } else if reached_eof {
            return Some((head_probe, None));
        }
    }
    None
}

fn cp_trailing_bounds(raw: &[u8], base_offset: u64) -> (u64, Vec<u8>) {
    match raw.iter().rposition(|&b| b == b'\n') {
        Some(last_nl) => {
            let scanned_end = base_offset.saturating_add(last_nl as u64 + 1);
            let rem = &raw[last_nl + 1..];
            let trailing = if rem.len() <= AGY_CHECKPOINT_MAX_TRAILING {
                rem.to_vec()
            } else {
                Vec::new()
            };
            (scanned_end, trailing)
        }
        None => {
            let trailing = if raw.len() <= AGY_CHECKPOINT_MAX_TRAILING {
                raw.to_vec()
            } else {
                Vec::new()
            };
            (base_offset, trailing)
        }
    }
}

/// Inspect the AGY transcript named by `transcriptPath` or `transcript_path` (if any) for the
/// latest `CHECKPOINT` compaction step. Returns `None` when the payload names no transcript path.
///
/// Uses a bounded, stat-and-append-keyed cache (`AGY_CHECKPOINT_CACHE`) with progressive cold reads
/// (`64 KiB` fast tail -> remaining prefix up to `4 MiB`) so steady-state `agy:PreInvocation` calls
/// read 0 B (settled), <= 512 B (racy probe), or `4 KiB + delta` (append) instead of re-reading or
/// pinning 4 MiB buffers in `TailCache`.
pub(crate) fn agy_transcript_checkpoint(payload: &Object) -> Option<AgyTranscriptCheckpoint> {
    let raw = non_empty_str(payload, "transcriptPath")
        .or_else(|| non_empty_str(payload, "transcript_path"))?;
    let normalized = resolve_agy_transcript_path(raw);
    let path = Path::new(&normalized);

    let mut opts = OpenOptions::new();
    opts.read(true);
    // fail-open-allow: unreadable or non-regular transcript returns AgyTranscriptCheckpoint::Unread (fail-safe re-delivery)
    let Ok(mut fh) = fleetd_infra::fs::open_no_follow(path, &mut opts, true) else {
        return Some(AgyTranscriptCheckpoint::Unread);
    };
    let Ok(meta) = fh.metadata() else {
        return Some(AgyTranscriptCheckpoint::Unread);
    };
    if !meta.is_file() {
        return Some(AgyTranscriptCheckpoint::Unread);
    }

    let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
    let mtime_opt = cp_stat_ns(meta.mtime(), meta.mtime_nsec());
    let ctime_opt = cp_stat_ns(meta.ctime(), meta.ctime_nsec());
    let settled = cp_is_settled(mtime_opt, ctime_opt);
    let now = Instant::now();

    if size == 0 {
        return Some(AgyTranscriptCheckpoint::Read {
            latest_checkpoint: None,
            latest_step: None,
            earliest_step: None,
            truncated: false,
        });
    }

    let cached = agy_checkpoint_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .touch_and_clone(path, now);

    if let Some(mut entry) = cached {
        if entry.dev == dev && entry.ino == ino {
            // Case 1: unchanged size & stat.
            if size == entry.size
                && mtime_opt == Some(entry.mtime_ns)
                && ctime_opt == Some(entry.ctime_ns)
            {
                if entry.settled_proof && settled {
                    return Some(entry.to_observation());
                }
                let head_ok = entry.head_probe.is_empty()
                    || cp_read_exact(&mut fh, entry.window_start, entry.head_probe.len())
                        .is_some_and(|b| b == entry.head_probe);
                let tail_vlen = entry.tail_overlap.len().min(AGY_CHECKPOINT_HEAD_PROBE);
                let tail_ok = head_ok
                    && (tail_vlen == 0
                        || cp_read_exact(&mut fh, size - tail_vlen as u64, tail_vlen).is_some_and(
                            |b| b.as_slice() == &entry.tail_overlap[entry.tail_overlap.len() - tail_vlen..],
                        ));
                let still_same = tail_ok
                    && fh
                        .metadata()
                        .is_ok_and(|m| m.len() == size && m.dev() == dev && m.ino() == ino);
                if still_same {
                    if settled && !entry.settled_proof {
                        entry.settled_proof = true;
                        entry.last_access = now;
                        agy_checkpoint_cache()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .put(path.to_path_buf(), entry.clone(), now);
                    }
                    return Some(entry.to_observation());
                }
            }

            // Case 2: append-only growth — verify overlap and scan only appended bytes.
            if size > entry.size {
                let delta = size - entry.size;
                let complete_trailing = entry
                    .scanned_end
                    .saturating_add(entry.trailing_partial.len() as u64)
                    == entry.size;
                if delta < AGY_CHECKPOINT_TAIL_BYTES && complete_trailing && !entry.tail_overlap.is_empty() {
                    let vlen = entry.tail_overlap.len();
                    if let Ok(need) = usize::try_from((vlen as u64).saturating_add(delta)) {
                        if let Some(patch) = cp_read_exact(&mut fh, entry.size - vlen as u64, need) {
                            if patch[..vlen] == entry.tail_overlap[..] {
                                let appended = &patch[vlen..];
                                let mut combined =
                                    Vec::with_capacity(entry.trailing_partial.len() + appended.len());
                                combined.extend_from_slice(&entry.trailing_partial);
                                combined.extend_from_slice(appended);
                                let scan_base = entry.scanned_end;
                                let (new_cp, new_step) = cp_scan_slice_rev(&combined, scan_base, false);
                                let (new_scanned_end, new_trailing) =
                                    cp_trailing_bounds(&combined, scan_base);
                                let new_window_start = size.saturating_sub(AGY_CHECKPOINT_TAIL_BYTES);
                                let new_truncated = new_window_start > 0;
                                let latest_checkpoint = new_cp
                                    .or(entry.latest_checkpoint)
                                    .filter(|&(lo, _)| !new_truncated || lo > new_window_start);
                                let latest_step = new_step
                                    .or(entry.latest_step)
                                    .filter(|&(lo, _)| !new_truncated || lo > new_window_start);
                                let head_and_earliest = if !new_truncated {
                                    if entry.head_probe.len() == AGY_CHECKPOINT_HEAD_PROBE
                                        || entry.head_probe.len() as u64 == size
                                    {
                                        Some((entry.head_probe.clone(), None))
                                    } else {
                                        let hlen = (size as usize).min(AGY_CHECKPOINT_HEAD_PROBE);
                                        cp_read_exact(&mut fh, 0, hlen).map(|h| (h, None))
                                    }
                                } else if entry.truncated
                                    && entry.earliest_step.is_some_and(|(es_lo, _)| es_lo > new_window_start)
                                {
                                    let hlen = usize::try_from(
                                        size.saturating_sub(new_window_start)
                                            .min(AGY_CHECKPOINT_HEAD_PROBE as u64),
                                    )
                                    .unwrap_or(0);
                                    cp_read_exact(&mut fh, new_window_start, hlen)
                                        .map(|h| (h, entry.earliest_step))
                                } else {
                                    cp_read_earliest_at(&mut fh, new_window_start, size)
                                };
                                if let Some((head_probe, earliest_step)) = head_and_earliest {
                                    let new_vlen = AGY_CHECKPOINT_VERIFY_BYTES.min(size as usize);
                                    let new_overlap = if patch.len() >= new_vlen {
                                        patch[patch.len() - new_vlen..].to_vec()
                                    } else {
                                        patch.clone()
                                    };
                                    let updated = AgyCheckpointEntry {
                                        dev,
                                        ino,
                                        size,
                                        mtime_ns: mtime_opt.unwrap_or(0),
                                        ctime_ns: ctime_opt.unwrap_or(0),
                                        settled_proof: settled,
                                        window_start: new_window_start,
                                        truncated: new_truncated,
                                        head_probe,
                                        tail_overlap: new_overlap,
                                        trailing_partial: new_trailing,
                                        scanned_end: new_scanned_end,
                                        latest_checkpoint,
                                        latest_step,
                                        earliest_step,
                                        last_access: now,
                                    };
                                    let obs = updated.to_observation();
                                    if mtime_opt.is_some() && ctime_opt.is_some() {
                                        agy_checkpoint_cache()
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .put(path.to_path_buf(), updated, now);
                                    }
                                    return Some(obs);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Case 3: cold/rotated/truncated miss — progressive tail scan (64 KiB fast tail first; read
    // remaining prefix up to 4 MiB only when no CHECKPOINT was found in the last 64 KiB).
    let window_start = size.saturating_sub(AGY_CHECKPOINT_TAIL_BYTES);
    let truncated = window_start > 0;
    let fast_len = usize::try_from(size.min(AGY_CHECKPOINT_FAST_TAIL)).unwrap_or(0);
    let fast_start = size - fast_len as u64;
    let Some(fast_buf) = cp_read_exact(&mut fh, fast_start, fast_len) else {
        return Some(AgyTranscriptCheckpoint::Unread);
    };
    let fast_cut = fast_start > 0;
    let (fast_cp, fast_step) = cp_scan_slice_rev(&fast_buf, fast_start, fast_cut);
    let (scanned_end, trailing_partial) = cp_trailing_bounds(&fast_buf, fast_start);
    let ov_len = AGY_CHECKPOINT_VERIFY_BYTES.min(fast_buf.len());
    let tail_overlap = fast_buf[fast_buf.len() - ov_len..].to_vec();

    if !fast_cut || (fast_cp.is_some() && fast_step.is_some()) {
        let head_and_earliest = if !fast_cut {
            let head_probe = fast_buf[..fast_buf.len().min(AGY_CHECKPOINT_HEAD_PROBE)].to_vec();
            Some((head_probe, None))
        } else if truncated {
            cp_read_earliest_at(&mut fh, window_start, size)
        } else {
            let hlen = usize::try_from(size.min(AGY_CHECKPOINT_HEAD_PROBE as u64)).unwrap_or(0);
            cp_read_exact(&mut fh, 0, hlen).map(|h| (h, None))
        };
        if let Some((head_probe, earliest_step)) = head_and_earliest {
            let built = AgyCheckpointEntry {
                dev,
                ino,
                size,
                mtime_ns: mtime_opt.unwrap_or(0),
                ctime_ns: ctime_opt.unwrap_or(0),
                settled_proof: settled,
                window_start,
                truncated,
                head_probe,
                tail_overlap,
                trailing_partial,
                scanned_end,
                latest_checkpoint: fast_cp,
                latest_step: fast_step,
                earliest_step,
                last_access: now,
            };
            let obs = built.to_observation();
            if mtime_opt.is_some() && ctime_opt.is_some() {
                agy_checkpoint_cache()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .put(path.to_path_buf(), built, now);
            }
            return Some(obs);
        }
    }

    // No CHECKPOINT in the last 64 KiB (or huge first line at window_start): read only the missing
    // prefix `[window_start .. fast_start]` without re-reading `fast_buf`.
    let prefix_len = usize::try_from(fast_start.saturating_sub(window_start)).unwrap_or(0);
    let Some(mut full_buf) = cp_read_exact(&mut fh, window_start, prefix_len) else {
        return Some(AgyTranscriptCheckpoint::Unread);
    };
    full_buf.extend_from_slice(&fast_buf);
    let (latest_checkpoint, latest_step) = cp_scan_slice_rev(&full_buf, window_start, truncated);
    let earliest_step = if truncated {
        cp_first_step_in_slice(&full_buf, window_start, true)
    } else {
        None
    };
    let head_probe = full_buf[..full_buf.len().min(AGY_CHECKPOINT_HEAD_PROBE)].to_vec();
    let built = AgyCheckpointEntry {
        dev,
        ino,
        size,
        mtime_ns: mtime_opt.unwrap_or(0),
        ctime_ns: ctime_opt.unwrap_or(0),
        settled_proof: settled,
        window_start,
        truncated,
        head_probe,
        tail_overlap,
        trailing_partial,
        scanned_end,
        latest_checkpoint,
        latest_step,
        earliest_step,
        last_access: now,
    };
    let obs = built.to_observation();
    if mtime_opt.is_some() && ctime_opt.is_some() {
        agy_checkpoint_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put(path.to_path_buf(), built, now);
    }
    Some(obs)
}

impl AdapterRuntime {
    /// The agy adapter's memory: held, served, pending and woken invocations.
    pub fn census(&self) -> fleetd_infra::heap::Reading {
        use fleetd_infra::heap::{bytes_of, shallow_vec};
        fleetd_infra::heap::Reading::new("hooks.adapters.agy", "adapters.rs:AdapterRuntime::agy", "agy invocations").read(&self.agy, |r, m| {
            let woken: Vec<&String> = m.woken.iter().map(|(s, _)| s).collect();
            let bytes = bytes_of(&m.held) + bytes_of(&m.served) + bytes_of(&m.pending) + shallow_vec(&woken) as u64 + woken.iter().map(|s| s.capacity() as u64 + 64).sum::<u64>();
            r.entries(m.held.len() + m.served.len() + m.pending.len() + m.woken.len()).bytes(bytes)
        })
    }
}

#[cfg(test)]
fn tail_json_objects(path: &str, limit: usize) -> Option<Vec<Object>> {
    let tail = crate::transcript_tail::read_tail_default(Path::new(path), limit as u64).ok()?;
    let (raw, cut) = (tail.as_slice(), tail.truncated);
    let slice = if cut {
        match raw.iter().position(|&b| b == b'\n') {
            Some(nl) => &raw[nl + 1..],
            None => &[],
        }
    } else {
        raw
    };
    let mut rows = Vec::new();
    for line in slice.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(line) {
            rows.push(obj);
        }
    }
    Some(rows)
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn tail_json_objects_refuses_symlinks_and_handles_max_limit() {
        let root = std::env::temp_dir().join(format!("fleet-adapters-hardening-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("transcript.jsonl");
        std::fs::write(&file, "{\"type\":\"USER_INPUT\",\"content\":\"hi\"}\n").unwrap();
        let link = root.join("link.jsonl");
        symlink(&file, &link).unwrap();

        assert!(tail_json_objects(&link.to_string_lossy(), 4096).is_none(), "must refuse symlink");
        let rows = tail_json_objects(&file.to_string_lossy(), usize::MAX).expect("regular file reads");
        assert_eq!(rows.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agy_hook_transcript_spelling_normalizes_route_invocation_and_request() {
        let root = std::env::temp_dir().join(format!("fleet-adapters-agy-spelling-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let logs = root.join("brain").join("conv-1234").join(".system_generated").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let canonical = logs.join("transcript.jsonl");
        let row = json!({
            "step_index": 5,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "content": "<USER_REQUEST>\nhello from agy\n</USER_REQUEST>"
        });
        std::fs::write(&canonical, format!("{row}\n")).unwrap();

        let canonical_s = canonical.to_string_lossy().into_owned();
        let hook_s = logs.join("conv-1234.jsonl").to_string_lossy().into_owned();
        let dotdot_s = format!(
            "{}/brain/conv-1234/./.system_generated/logs/sub/../conv-1234.jsonl",
            root.to_string_lossy()
        );
        let other_s = logs.join("other.jsonl").to_string_lossy().into_owned();
        let trav_s = "../../.system_generated/logs/...jsonl".to_string();
        let claude_s = "/tmp/claude/sess.jsonl".to_string();

        let make_payload = |tp: &str| {
            json!({
                "conversationId": "conv-1234",
                "invocationNum": 0,
                "transcriptPath": tp,
            })
            .as_object()
            .unwrap()
            .clone()
        };

        // 1. route() / agy_prompt_proof reads real transcript.jsonl and emits normalized transcript_path.
        let rt = AdapterRuntime::new(AdapterConfig::default());
        let (ev, mapped) = rt
            .route(AdapterKind::Agy, "agy:PreInvocation", &make_payload(&hook_s))
            .expect("hook spelling <id>.jsonl must route via real transcript.jsonl");
        assert_eq!(ev, Event::UserPromptSubmit);
        assert_eq!(mapped.get("prompt").and_then(Value::as_str), Some("hello from agy"));
        assert_eq!(mapped.get("transcript_path").and_then(Value::as_str), Some(canonical_s.as_str()));

        // 2. agy_invocation fallback (no initialNumSteps) reads real transcript.jsonl for both direct and ./.. forms.
        assert_eq!(
            rt.agy_invocation(&make_payload(&hook_s)),
            Some(("conv-1234".to_string(), Some(AgyInvocationKey::Record(5))))
        );
        assert_eq!(
            rt.agy_invocation(&make_payload(&dotdot_s)),
            Some(("conv-1234".to_string(), Some(AgyInvocationKey::Record(5))))
        );

        // 3. normalize_request (agy_request) names the written file for every .jsonl of the conversation's logs, however
        // agy spells it, and leaves a path outside one unchanged.
        for (input, expected) in [
            (hook_s.as_str(), canonical_s.as_str()),
            (dotdot_s.as_str(), canonical_s.as_str()),
            (canonical_s.as_str(), canonical_s.as_str()),
            (other_s.as_str(), canonical_s.as_str()),
            (trav_s.as_str(), trav_s.as_str()),
            (claude_s.as_str(), claude_s.as_str()),
        ] {
            let (stop_ev, norm) = rt
                .normalize_request(AdapterKind::Agy, "agy:Stop", &make_payload(input))
                .expect("agy:Stop normalizes");
            assert_eq!(stop_ev, Event::Stop);
            assert_eq!(
                norm.get("transcript_path").and_then(Value::as_str),
                Some(expected),
                "input={input}"
            );
        }

        // 4. `..` traversal must NOT resolve to transcript.jsonl.
        let rt_fresh = AdapterRuntime::new(AdapterConfig::default());
        let p = make_payload(&trav_s);
        assert!(rt_fresh.route(AdapterKind::Agy, "agy:PreInvocation", &p).is_none(), "rejected path must not route: {trav_s}");
        assert_eq!(
            rt_fresh.agy_invocation(&p),
            Some(("conv-1234".to_string(), None)),
            "rejected path must not read transcript.jsonl: {trav_s}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agy_adapter_normalizes_transcript_full_chunks_and_artifact_dir_fallback() {
        let root = std::env::temp_dir().join(format!(
            "agy-adapter-transcript-full-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let brain_conv = root.join("brain/conv-5678");
        let logs = brain_conv.join(".system_generated/logs");
        let chunks = logs.join("chunks/transcript");
        let convs = root.join("conversations");
        std::fs::create_dir_all(&chunks).unwrap();
        std::fs::create_dir_all(&convs).unwrap();
        let canonical = logs.join("transcript.jsonl");
        let full = logs.join("transcript_full.jsonl");
        let chunk = chunks.join("00000002.jsonl");
        let db = convs.join("conv-5678.db");
        std::fs::write(&canonical, "{\"step_index\":1}\n").unwrap();
        std::fs::write(&full, "{\"step_index\":1}\n").unwrap();
        std::fs::write(&chunk, "{\"step_index\":1}\n").unwrap();
        std::fs::write(&db, b"sqlite").unwrap();
        let canonical_s = canonical.to_string_lossy().into_owned();

        let rt = AdapterRuntime::new(AdapterConfig::default());
        for raw in [
            full.to_string_lossy().into_owned(),
            chunk.to_string_lossy().into_owned(),
            db.to_string_lossy().into_owned(),
        ] {
            let payload = json!({
                "conversationId": "conv-5678",
                "transcriptPath": raw,
                "toolCall": {
                    "name": "invoke_subagent",
                    "args": { "TypeName": "self", "Role": "Worker", "Prompt": "go" }
                }
            })
            .as_object()
            .unwrap()
            .clone();
            let (ev, norm) = rt
                .normalize_request(AdapterKind::Agy, "agy:PreToolUse", &payload)
                .expect("agy:PreToolUse normalizes");
            assert_eq!(ev, Event::PreToolUse);
            assert_eq!(
                norm.get("transcript_path").and_then(Value::as_str),
                Some(canonical_s.as_str()),
                "must normalize {raw} -> {canonical_s}"
            );
        }

        // Artifact directory fallback when transcriptPath is absent.
        let payload_art = json!({
            "conversationId": "conv-5678",
            "artifactDirectoryPath": brain_conv.to_string_lossy(),
            "toolCall": {
                "name": "invoke_subagent",
                "args": { "TypeName": "self", "Role": "Worker", "Prompt": "go" }
            }
        })
        .as_object()
        .unwrap()
        .clone();
        let (_, norm_art) = rt
            .normalize_request(AdapterKind::Agy, "agy:PreToolUse", &payload_art)
            .expect("artifactDirectoryPath normalizes");
        assert_eq!(
            norm_art.get("transcript_path").and_then(Value::as_str),
            Some(canonical_s.as_str()),
            "artifactDirectoryPath fallback must resolve canonical transcript.jsonl"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
