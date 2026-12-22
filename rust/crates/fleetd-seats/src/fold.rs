//! # What this module ports, with citations
//!
//! # What this module does NOT cover (named, not silently dropped)
//!
//! `calibrate`/`estimate` are ported as pure math (they are pure over the records); their caller
//! `fold_session` is not.
//!
//! # MAP cut (a finding, for the coordinator — budget is too small)

use crate::pytext::truthy;
use crate::Error;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;


/// The marker a fold writes at the head of anything it replaced.
pub const MARK: &str = "[folded ";
/// The marker a fold's own notice record starts with.
pub const NOTICE: &str = "[fleet fold ";
/// Tokens per sent char the fold prices with when it cannot fit a rate.
pub const COEF: f64 = 0.4004;
/// Tokens per reasoning-signature char, the fitted fallback.
pub const SIG_COEF: f64 = 0.25;
/// How long the lean recipe keeps a reply whole.
pub const LEAN_REPLY_WHOLE_HOURS: i64 = 24;
/// The arithmetic ceiling on any size a fold or its record names.
pub const TOKEN_CEILING: i64 = 1_000_000_000;
/// The models the harness counts at chars/4 (LEGACY4).
pub const LEGACY4: [&str; 9] = [
    "claude-3-", "claude-opus-4-0", "claude-opus-4-1", "claude-opus-4-5", "claude-opus-4-6",
    "claude-sonnet-4-0", "claude-sonnet-4-5", "claude-sonnet-4-6", "claude-haiku-4-5",
];
/// Repeated harness attachments, newest copy kept.
pub const REPEATED: [&str; 16] = [
    "instructions", "deferred_tools_delta", "agent_listing_delta", "skill_listing",
    "mcp_instructions_delta", "environment", "silent_turn_reminder", "session_context", "date",
    "model", "credential_org", "auto_mode", "command_permissions", "nested_memory", "output_style",
    "output_style_instructions",
];
/// Hook attachments a fold may replace with a pointer.
pub const HOOK_FOLD: [&str; 3] = ["hook_success", "hook_additional_context", "hook_non_blocking_error"];
/// Standing-style attachments Lean keeps newest wherever they sit.
pub const STANDING_STYLE: [&str; 2] = ["output_style", "output_style_instructions"];
/// Per-turn status reminders only the newest copy is true.
pub const PER_TURN_STATUS: [&str; 1] = ["total_tokens_reminder"];
/// A harmless Bash command's input keys, per tool.
pub const INPUT_KEYS_AGENT: [&str; 1] = ["prompt"];
/// A beacon wake's ending that says nothing.
pub fn passive(text: &str) -> bool {
    text.chars().all(|c| c.is_whitespace() || c == '.' || c == '\u{2026}' || c == '\u{00b7}')
}
/// The shell chaining/substitution a beacon call never carries.
pub fn shell_chained(command: &str) -> bool {
    let b = command.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'&' if i + 1 < b.len() && b[i + 1] == b'&' => return true,
            b'|' if i + 1 < b.len() && b[i + 1] == b'|' => return true,
            b';' | b'|' | b'\n' | b'`' => return true,
            b'$' if i + 1 < b.len() && b[i + 1] == b'(' => return true,
            _ => {}
        }
        i += 1;
    }
    false
}
/// Attachments allowed to disappear inside a pure beacon wake.
pub const WAKE_ATTACHMENTS: [&str; 20] = [
    "hook_success", "hook_additional_context", "hook_non_blocking_error", "instructions",
    "deferred_tools_delta", "agent_listing_delta", "skill_listing", "mcp_instructions_delta",
    "environment", "silent_turn_reminder", "session_context", "date", "model", "credential_org",
    "auto_mode", "command_permissions", "nested_memory", "output_style",
    "output_style_instructions", "task_status",
];
/// Non-human harness attachments Lean folds outside the recency tail.
pub const LEAN_EXTRA_ATTACHMENTS: [&str; 9] = [
    "edited_text_file", "advisor_tool", "file", "skill_mention", "repl_mcp_servers",
    "thinking_drop", "prompt_snapshot", "deferred_tools_record", "compact_file_reference",
];
/// The lean recipe's omission-policy defaults.
pub const LEAN_OPTIONS: [(&str, f64); 15] = [
    ("pointer_merge_s", 3600.0),
    ("recent_hook_dedup", 1.0),
    ("notice_lines", 1.0),
    ("status_endings_s", 3600.0),
    ("poll_events", 1.0),
    ("typed_notes", 1.0),
    ("owner_recall", 1.0),
    ("recall_budget_tokens", 16000.0),
    ("non_human_recall_budget_tokens", 12000.0),
    ("lookback_hours", 24.0),
    ("lookback_turns", 50.0),
    ("trim_owner_pastes", 1.0),
    ("whole_turns", 1.0),
    ("recent_verbatim_share", 0.5),
    ("tail_result_chars", 3000.0),
];
pub const LOOKBACK_TURNS_SETTING: &str = "fold.lookback_turns";
pub const LOOKBACK_MIN_TURNS: i64 = 1;
pub const LOOKBACK_MAX_TURNS: i64 = 2000;
pub const DEFAULT_LOOKBACK_TURNS: i64 = 50;

pub fn valid_lookback(value: &Value) -> Option<i64> {
    let turns = match value {
        Value::Bool(_) => return None,
        Value::Number(n) => {
            if n.is_f64() {
                return None;
            }
            n.as_i64()?
        }
        Value::String(s) => {
            let text = s.trim();
            let digits = text.trim_start_matches(['+', '-']);
            if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            text.parse::<i64>().ok()?
        }
        _ => return None,
    };
    (LOOKBACK_MIN_TURNS..=LOOKBACK_MAX_TURNS).contains(&turns).then_some(turns)
}

pub fn resolve_lookback_turns(setting: &dyn Fn(&str) -> Option<Value>) -> i64 {
    resolve_lookback_turns_for(setting, None, None)
}

const LOOKBACK_BY_ROLE_SETTING: &str = "fold.lookback_by_role";
const LOOKBACK_BY_PROJECT_SETTING: &str = "fold.lookback_by_project";
const REPLY_WHOLE_HOURS_SETTING: &str = "fold.reply_whole_hours";
const LEAN_TYPED_NOTES_SETTING: &str = "fold.lean_typed_notes";
const LEAN_OWNER_RECALL_SETTING: &str = "fold.lean_owner_recall";
const LEAN_RECALL_BUDGET_SETTING: &str = "fold.lean_recall_budget_tokens";
const LEAN_LOOKBACK_HOURS_SETTING: &str = "fold.lean_lookback_hours";
const RECENT_VERBATIM_SHARE_SETTING: &str = "fold.recent_verbatim_share";
const EXPERT_PACK_MAX_BYTES_SETTING: &str = "fold.expert_pack_max_bytes";
const DEFAULT_EXPERT_PACK_MAX_BYTES: usize = 120_000;

fn parse_lookback_entries(raw: Option<&Value>) -> HashMap<String, i64> {
    let mut parsed = HashMap::new();
    let Some(raw) = raw else {
        return parsed;
    };
    match raw {
        Value::Object(map) => {
            for (target, val) in map {
                let key = target.trim().to_lowercase();
                if !key.is_empty() {
                    if let Some(turns) = valid_lookback(val) {
                        parsed.insert(key, turns);
                    }
                }
            }
        }
        Value::Array(arr) => {
            for word in arr {
                let Some(text) = word.as_str() else {
                    continue;
                };
                let Some((target, val)) = text.split_once('=') else {
                    continue;
                };
                let key = target.trim().to_lowercase();
                if !key.is_empty() {
                    if let Some(turns) = valid_lookback(&Value::String(val.to_owned())) {
                        parsed.insert(key, turns);
                    }
                }
            }
        }
        _ => {}
    }
    parsed
}

pub(crate) fn resolve_lookback_turns_for(
    setting: &dyn Fn(&str) -> Option<Value>,
    role: Option<&str>,
    project: Option<&str>,
) -> i64 {
    let role_key = role.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());
    let project_key = project.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());
    let by_role = parse_lookback_entries(setting(LOOKBACK_BY_ROLE_SETTING).as_ref());
    let by_project = parse_lookback_entries(setting(LOOKBACK_BY_PROJECT_SETTING).as_ref());
    if let (Some(r), Some(p)) = (role_key.as_deref(), project_key.as_deref()) {
        let compound = format!("{r}@{p}");
        if let Some(&turns) = by_project.get(&compound).or_else(|| by_role.get(&compound)) {
            return turns;
        }
    }
    if let Some(p) = project_key.as_deref() {
        if let Some(&turns) = by_project.get(p) {
            return turns;
        }
    }
    if let Some(r) = role_key.as_deref() {
        if let Some(&turns) = by_role.get(r) {
            return turns;
        }
    }
    valid_lookback(&setting(LOOKBACK_TURNS_SETTING).unwrap_or(Value::Null)).unwrap_or(DEFAULT_LOOKBACK_TURNS)
}

fn setting_bool(setting: &dyn Fn(&str) -> Option<Value>, key: &str, default: bool) -> bool {
    match setting(key) {
        Some(Value::Bool(b)) => b,
        _ => default,
    }
}

fn setting_i64(setting: &dyn Fn(&str) -> Option<Value>, key: &str, default: i64, min: i64, max: i64) -> i64 {
    setting(key)
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
        .filter(|&n| (min..=max).contains(&n))
        .unwrap_or(default)
}

fn setting_f64(setting: &dyn Fn(&str) -> Option<Value>, key: &str, default: f64, min: f64, max: f64) -> f64 {
    setting(key)
        .and_then(|v| if v.is_boolean() { None } else { v.as_f64() })
        .filter(|f| f.is_finite() && *f >= min && *f <= max)
        .unwrap_or(default)
}

pub(crate) fn lean_selection_options(
    setting: &dyn Fn(&str) -> Option<Value>,
    role: Option<&str>,
    project: Option<&str>,
) -> Value {
    let reply_whole_hours = setting_i64(setting, REPLY_WHOLE_HOURS_SETTING, LEAN_REPLY_WHOLE_HOURS, 0, 8760);
    let typed_notes = setting_bool(setting, LEAN_TYPED_NOTES_SETTING, true);
    let owner_recall = setting_bool(setting, LEAN_OWNER_RECALL_SETTING, true);
    let recall_budget_tokens = setting_i64(setting, LEAN_RECALL_BUDGET_SETTING, 16_000, 0, 200_000);
    let lookback_hours = setting_f64(setting, LEAN_LOOKBACK_HOURS_SETTING, 24.0, 0.0, 8760.0);
    let lookback_turns = if role.is_none() && project.is_none() {
        resolve_lookback_turns(setting)
    } else {
        resolve_lookback_turns_for(setting, role, project)
    };
    let recent_verbatim_share = setting_f64(setting, RECENT_VERBATIM_SHARE_SETTING, 0.5, 0.0, 1.0);
    serde_json::json!({
        "reply_whole_hours": reply_whole_hours,
        "typed_notes": typed_notes,
        "owner_recall": owner_recall,
        "recall_budget_tokens": recall_budget_tokens,
        "lookback_hours": lookback_hours,
        "lookback_turns": lookback_turns,
        "recent_verbatim_share": recent_verbatim_share,
    })
}

pub(crate) fn expert_pack_max_bytes(setting: &dyn Fn(&str) -> Option<Value>) -> usize {
    setting_i64(setting, EXPERT_PACK_MAX_BYTES_SETTING, DEFAULT_EXPERT_PACK_MAX_BYTES as i64, 1024, 4_000_000) as usize
}

#[allow(dead_code)]
pub(crate) fn clip_expert_pack(pack: &str, max_bytes: usize, topic: &str) -> String {
    if pack.len() <= max_bytes {
        return pack.to_owned();
    }
    let marker = format!(
        "\n[expert pack cut at {max_bytes} of {} bytes | cv pack {topic}]",
        pack.len()
    );
    let keep = max_bytes.saturating_sub(marker.len());
    let mut end = keep.min(pack.len());
    while end > 0 && !pack.is_char_boundary(end) {
        end -= 1;
    }
    let slice = &pack[..end];
    let line_end = slice.rfind('\n').unwrap_or(end);
    format!("{}{marker}", &pack[..line_end])
}

/// Structured envelope key for a Lean typed note.
pub const TYPED_NOTE_KEY: &str = "fleetTypedNote";
/// Structured envelope key for a grouped pointer record.
pub const POINTER_GROUP_KEY: &str = "fleetFoldPointerGroup";
/// Structured envelope key for a range pointer record.
pub const FOLD_RANGE_KEY: &str = "fleetFoldRange";
/// The recipes a selection may name.
pub const RECIPES: [&str; 2] = ["lean", "expert"];

// ---------------------------------------------------------------- errors and three-way answers

/// The fold could not be made or failed its own proof; nothing was placed.
pub fn refused(why: impl Into<String>) -> Error {
    Error::refused(why)
}

/// Every word was kept and the proof held, but the fold reads at or over its bound: a size, not a fault.
#[derive(Debug, Clone, PartialEq)]
pub struct OverBound {
    pub why: String,
    pub numbers: BTreeMap<String, Value>,
}

impl fmt::Display for OverBound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.why)
    }
}

/// A value read to its answer, or the reason it could not be. `Known` and `Unknown` never compare
/// equal, even when the unknown's reason is empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Known<T> {
    Known(T),
    Unknown(String),
}

impl<T> Known<T> {
    pub fn is_known(&self) -> bool {
        matches!(self, Known::Known(_))
    }

    pub fn known(self) -> Option<T> {
        match self {
            Known::Known(v) => Some(v),
            Known::Unknown(_) => None,
        }
    }

    pub fn why(&self) -> Option<&str> {
        match self {
            Known::Known(_) => None,
            Known::Unknown(why) => Some(why),
        }
    }
}

/// Provenance of a read: read and trusted, read and untrusted, absent, or unreadable. The four are
/// distinct; `Unreadable` is never `Absent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trust<T> {
    Trusted(T),
    Untrusted(T),
    Absent,
    Unreadable(String),
}

/// A hold decision: held, not held, or the hold could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hold {
    Held,
    NotHeld,
    Unreadable(String),
}

/// What a fold attempt answers, keeping "nothing to fold" apart from "could not fold".
#[derive(Debug, Clone, PartialEq)]
pub enum FoldAnswer {
    /// There is no session content to fold (an empty transcript). A benign answer, not a failure.
    Nothing,
    /// The fold ran and produced these records.
    Folded(Vec<Value>),
    /// The fold could not be made: the reason is named.
    Unknown(String),
}

// ---------------------------------------------------------------- python value helpers

/// `d.get(key)` as `Option<&Value>` for a record.
pub fn get<'a>(d: &'a Value, key: &str) -> Option<&'a Value> {
    d.as_object().and_then(|o| o.get(key))
}

/// `d.get(key)` when it is a string.
pub fn get_str<'a>(d: &'a Value, key: &str) -> Option<&'a str> {
    get(d, key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// `isinstance(x, dict)`.
pub fn is_obj(v: &Value) -> bool {
    v.is_object()
}

/// `_content(d)` — `d["message"]["content"]` when `message` is a dict, else `None`.
pub fn content(d: &Value) -> Option<&Value> {
    get(d, "message").and_then(|m| get(m, "content"))
}

/// The `origin.kind` of a record, when `origin` is a dict.
pub fn origin_kind(d: &Value) -> Option<&str> {
    get(d, "origin").and_then(|o| get(o, "kind")).and_then(Value::as_str)
}

/// `_text_of(c)` — a string as-is, or the newline-join of its text blocks.
pub fn text_of(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| get_str(b, "type").filter(|t| *t == "text").map(|_| b))
            .map(|b| get_str(b, "text").unwrap_or("").to_owned())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// `_result_text(b)` — a tool result's text when it is text alone, else `None`.
pub fn result_text(b: &Value) -> Option<String> {
    if get_str(b, "type") != Some("tool_result") {
        return None;
    }
    match get(b, "content") {
        Some(Value::Array(items)) => {
            if items.iter().all(|x| get_str(x, "type") == Some("text")) {
                Some(text_of(get(b, "content").unwrap()))
            } else {
                None
            }
        }
        Some(Value::String(_)) => Some(text_of(get(b, "content").unwrap())),
        _ => None,
    }
}

/// `_is_marker(text)` — does this text open a fold marker.
pub fn is_marker(text: &str) -> bool {
    let s = text.trim_start();
    s.starts_with(MARK) || s.starts_with("[FOLDED") || s.starts_with("[PRUNED")
}

/// `_has_marker(text)` — any line, ignoring a leading `:"`, opens a marker.
pub fn has_marker(text: &str) -> bool {
    text.split('\n')
        .any(|line| is_marker(line.trim_start_matches([' ', ':', '"']).trim_start_matches(' ')))
}

/// `assistant_texts(d)` — the text blocks of an assistant record.
pub fn assistant_texts(d: &Value) -> Vec<&Value> {
    match content(d) {
        Some(Value::Array(blocks)) if get_str(d, "type") == Some("assistant") => blocks
            .iter()
            .filter(|b| get_str(b, "type") == Some("text"))
            .collect(),
        _ => Vec::new(),
    }
}

/// `_uses(d)` — the tool_use ids of an assistant record.
pub fn uses(d: &Value) -> BTreeSet<String> {
    block_ids(d, "assistant", "tool_use", "id")
}

/// `_results(d)` — the tool_use_id of each tool_result in a user record.
pub fn results(d: &Value) -> BTreeSet<String> {
    block_ids(d, "user", "tool_result", "tool_use_id")
}

/// The `key` of each `block`-typed content block in a `kind` record.
fn block_ids(d: &Value, kind: &str, block: &str, key: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if get_str(d, "type") != Some(kind) {
        return out;
    }
    if let Some(Value::Array(blocks)) = content(d) {
        for b in blocks.iter().filter(|b| get_str(b, "type") == Some(block)) {
            if let Some(id) = get_str(b, key) {
                out.insert(id.to_owned());
            }
        }
    }
    out
}


/// A typed human prompt: `origin.kind == "human"`, not a compaction summary.
pub fn is_human(d: &Value) -> bool {
    get_str(d, "type") == Some("user")
        && origin_kind(d) == Some("human")
        && !truthy(get(d, "isCompactSummary").unwrap_or(&Value::Null))
}

fn attachment(d: &Value) -> Option<&Value> {
    if get_str(d, "type") == Some("attachment") {
        get(d, "attachment").filter(|a| a.is_object())
    } else {
        None
    }
}

/// A person's queued mid-turn message.
pub fn is_midturn(d: &Value) -> bool {
    let Some(a) = attachment(d) else { return false };
    if get_str(a, "type") != Some("queued_command") || get_str(a, "commandMode") != Some("prompt") {
        return false;
    }
    match origin_kind(a) {
        Some("human") => true,
        None => !truthy(get(a, "isMeta").unwrap_or(&Value::Null)),
        _ => false,
    }
}

/// A machine message queued into the turn (not `is_midturn`).
pub fn is_delivery(d: &Value) -> bool {
    match attachment(d) {
        Some(a) => {
            get_str(a, "type") == Some("queued_command")
                && matches!(get_str(a, "commandMode"), Some("prompt") | Some("task-notification"))
                && !is_midturn(d)
        }
        None => false,
    }
}

/// A compaction summary, an earlier fold's notice, or a mement record: kept whole.
pub fn is_kept_note(d: &Value) -> bool {
    if get_str(d, "type") != Some("user") {
        return false;
    }
    if truthy(get(d, "isCompactSummary").unwrap_or(&Value::Null)) {
        return true;
    }
    let head: String = match content(d) {
        Some(Value::String(s)) => s.chars().take(300).collect(),
        _ => String::new(),
    };
    head.starts_with(NOTICE) || head.contains("mement-no")
}

/// A harness-injected skill body or tool-call companion.
pub fn is_injected_skill_body(d: &Value) -> bool {
    if get_str(d, "type") != Some("user") || get(d, "isMeta") != Some(&Value::Bool(true)) {
        return false;
    }
    if get(d, "origin").is_some() || get(d, "humanTurn") == Some(&Value::Bool(true)) {
        return false;
    }
    if is_human(d) || is_midturn(d) || is_kept_note(d) || goal_evidence(d) {
        return false;
    }
    let txt = block_text(content(d).unwrap_or(&Value::Null));
    let txt = txt.trim_start();
    if txt.is_empty() {
        return false;
    }
    if get(d, "turnCompanion") == Some(&Value::Bool(true)) && get_str(d, "sourceToolUseID").is_some() {
        return true;
    }
    txt.starts_with("Base directory for this skill:")
        || (txt.starts_with("(Re-invocation of /")
            && txt.chars().take(240).collect::<String>().contains("skill instructions were previously loaded"))
}

/// `_block_text(content)` — a string, or the newline-join of its text blocks.
pub fn block_text(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        _ => text_of(c),
    }
}

/// Native goal evidence: a goal_status attachment or the harness's "Goal cleared" system row.
pub fn goal_evidence(d: &Value) -> bool {
    if get_str(d, "type") == Some("attachment") {
        return get(d, "attachment").map(|a| get_str(a, "type") == Some("goal_status")).unwrap_or(false);
    }
    get_str(d, "type") == Some("system")
        && get_str(d, "subtype") == Some("informational")
        && get_str(d, "content")
            .map(|c| c.starts_with("Goal cleared after an unrecoverable error"))
            .unwrap_or(false)
}

/// An assistant record of text alone: a reply, protected inside the recent window.
pub fn pure_reply(d: &Value) -> bool {
    if get_str(d, "type") != Some("assistant") {
        return false;
    }
    let Some(Value::Array(blocks)) = content(d) else { return false };
    if assistant_texts(d).is_empty() {
        return false;
    }
    !blocks
        .iter()
        .any(|b| matches!(get_str(b, "type"), Some("tool_use") | Some("tool_result")))
}

/// A Stop hook's feedback row.
pub fn stop_feedback(d: &Value) -> bool {
    get_str(d, "type") == Some("user")
        && truthy(get(d, "isMeta").unwrap_or(&Value::Null))
        && matches!(content(d), Some(Value::String(c)) if c.starts_with("Stop hook feedback"))
}

/// A machine prompt by its positive native stamps.
pub fn machine_prompt(d: &Value) -> bool {
    let kind = origin_kind(d);
    let turn = get_str(d, "turnOrigin");
    let source = get_str(d, "promptSource");
    if get_str(d, "type") != Some("user")
        || is_kept_note(d)
        || !matches!(content(d), Some(Value::String(_)))
        || truthy(get(d, "humanTurn").unwrap_or(&Value::Null))
        || turn == Some("human")
        || !matches!(source, None | Some("system"))
    {
        return false;
    }
    let native = |k: &str| match k {
        "task-notification" => Some("task_notification"),
        "peer" => Some("peer"),
        "auto-continuation" => Some("auto_continuation"),
        _ => None,
    };
    if let Some(kind) = kind {
        if let Some(native) = native(kind) {
            return turn.is_none() || turn == Some(native);
        }
    }
    if get(d, "origin").is_some() {
        return false;
    }
    (turn == Some("scheduled") && get_str(d, "scheduledTaskId").is_some() && get_str(d, "scheduledFireId").is_some())
        || (turn == Some("system") && source == Some("system") && get(d, "isMeta") == Some(&Value::Bool(true)))
}

/// A Stop hook's feedback row, by its native stamp or its absent turn stamps.
pub fn lean_status(d: &Value) -> bool {
    if !stop_feedback(d) || get(d, "origin").is_some() {
        return false;
    }
    if get_str(d, "rowSource") == Some("hook") && get(d, "hookText") == Some(&Value::Bool(true)) {
        return true;
    }
    !["promptId", "turnOrigin", "humanTurn", "promptSource"]
        .iter()
        .any(|k| truthy(get(d, k).unwrap_or(&Value::Null)))
}

/// On the tight rung one pointer stands for a whole stretch of omissions.
pub fn tight_joins(d: &Value) -> bool {
    !(is_human(d) || is_midturn(d) || is_kept_note(d) || truthy(get(d, "isCompactSummary").unwrap_or(&Value::Null)))
}

/// A machine queued delivery the lean recipe folds.
pub fn lean_delivery(a: &Value) -> bool {
    if get_str(a, "type") != Some("queued_command") || truthy(get(a, "humanTurn").unwrap_or(&Value::Null)) {
        return false;
    }
    if get_str(a, "commandMode") == Some("task-notification") && get(a, "origin").is_none() {
        return true;
    }
    matches!(get_str(a, "commandMode"), Some("prompt") | Some("task-notification"))
        && matches!(origin_kind(a), Some("task-notification") | Some("peer") | Some("auto-continuation"))
}

/// Positive human authorship, not a generic user record.
pub fn lean_owner(d: &Value) -> bool {
    origin_kind(d) == Some("human")
        && matches!(get_str(d, "turnOrigin"), None | Some("human"))
        && matches!(get_str(d, "promptSource"), None | Some("typed") | Some("queued") | Some("suggestion_accepted"))
}


/// `_jslen` — a string's length in UTF-16 code units, as the harness counts it.
pub fn jslen(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `_jslen(None)` is 0; the callers pass a missing string through this.
fn jslen_opt(s: Option<&str>) -> usize {
    s.map(jslen).unwrap_or(0)
}

fn py_len(s: &str) -> usize {
    s.chars().count()
}

/// Python's `len(x or "")` for an optional string: 0 when absent. The py-code-point twin of [`jslen_opt`].
fn py_len_opt(s: Option<&str>) -> usize {
    s.map(py_len).unwrap_or(0)
}

/// `_round` — Python's `int(math.floor(x + 0.5))`, not Rust's round-half-away.
pub fn round_half_up(x: f64) -> i64 {
    (x + 0.5).floor() as i64
}

/// Python's `repr(float)`, the number `json.dumps` writes. Rust's `Debug` gives the same shortest round-trip digits;
/// only the exponent's shape differs (`1e16` vs Python's `1e+16`, `1e-7` vs `1e-07`). sessionfold.py uses
/// `json.dumps(..., separators=(",", ":"), ensure_ascii=False)` for a block's size, so its *length* is what matters.
fn py_float(x: f64) -> String {
    if x.is_nan() {
        return "NaN".to_owned();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity".to_owned() } else { "-Infinity".to_owned() };
    }
    let d = format!("{x:?}");
    if let Some(at) = d.find(['e', 'E']) {
        let (mant, exp) = d.split_at(at);
        let exp = &exp[1..];
        let (sign, digits) = match exp.strip_prefix('-') {
            Some(rest) => ("-", rest),
            None => ("+", exp.strip_prefix('+').unwrap_or(exp)),
        };
        let digits = if digits.len() < 2 { format!("0{digits}") } else { digits.to_owned() };
        format!("{mant}e{sign}{digits}")
    } else if d.contains('.') {
        d
    } else {
        format!("{d}.0")
    }
}

/// The UTF-16 length of one JSON string as `json.dumps(..., ensure_ascii=False)` writes it, quotes included.
fn json_str_len(s: &str) -> usize {
    let mut n = 2;
    for c in s.chars() {
        match c {
            '"' | '\\' => n += 2,
            '\u{08}' | '\u{0c}' | '\n' | '\r' | '\t' => n += 2,
            c if (c as u32) < 0x20 => n += 6,
            c => n += c.len_utf16(),
        }
    }
    n
}

/// The UTF-16 length of `json.dumps(value, separators=(",", ":"), ensure_ascii=False)`, without building it: key order is irrelevant to a length, and no float's digits change under either encoder.
pub fn py_json_len(v: &Value) -> usize {
    match v {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string().len()
            } else if let Some(u) = n.as_u64() {
                u.to_string().len()
            } else {
                py_float(n.as_f64().unwrap_or(0.0)).len()
            }
        }
        Value::String(s) => json_str_len(s),
        Value::Array(a) => {
            2 + a.iter().map(py_json_len).sum::<usize>() + a.len().saturating_sub(1)
        }
        Value::Object(o) => {
            2 + o.iter().map(|(k, v)| json_str_len(k) + 1 + py_json_len(v)).sum::<usize>()
                + o.len().saturating_sub(1)
        }
    }
}

/// The UTF-16 length of a compact JSON encoding, for one value. Test-facing shorthand for [`py_json_len`].
pub fn json_compact_len(v: &Value) -> usize {
    py_json_len(v)
}

/// The UTF-16 length of `json.dumps(value, ensure_ascii=False)` with Python's DEFAULT separators (`", "` between items, `": "` after a key) — the encoding `_without_cancelled_crons` measures to count the chars it drops.
pub fn py_json_len_spaced(v: &Value) -> usize {
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => py_json_len(v),
        Value::Array(a) => 2 + a.iter().map(py_json_len_spaced).sum::<usize>() + a.len().saturating_sub(1) * 2,
        Value::Object(o) => {
            2 + o.iter()
                .map(|(k, v)| json_str_len(k) + 2 + py_json_len_spaced(v))
                .sum::<usize>()
                + o.len().saturating_sub(1) * 2
        }
    }
}

/// `_block_chars` — one content block's characters as the harness counts them.
pub fn block_chars(b: &Value) -> usize {
    if let Value::String(s) = b {
        return jslen(s);
    }
    let Some(obj) = b.as_object() else { return 0 };
    match get_str(b, "type") {
        Some("text") => jslen_opt(get_str(b, "text")),
        Some("tool_result") => chars(get(b, "content").unwrap_or(&Value::Null)),
        Some("tool_use") => {
            jslen_opt(get_str(b, "name"))
                + py_json_len(get(b, "input").unwrap_or(&Value::Null))
        }
        Some("thinking") | Some("redacted_thinking") => 0,
        Some("image") | Some("document") => 6000,
        _ => {
            let _ = obj;
            py_json_len(b)
        }
    }
}

/// `_chars` — a content value's characters: a string, or the sum of its blocks.
pub fn chars(c: &Value) -> usize {
    match c {
        Value::String(s) => jslen(s),
        Value::Array(blocks) => blocks.iter().map(block_chars).sum(),
        _ => 0,
    }
}

/// `rendered_chars` — what an attachment's rendered rows put in front of the model.
pub fn rendered_chars(d: &Value) -> usize {
    if let Some(Value::Array(r)) = get(d, "rendered") {
        if !r.is_empty()
            && r.iter().all(|x| is_obj(x) && truthy(get(x, "content").unwrap_or(&Value::Null)))
        {
            return r.iter().map(|x| chars(get(x, "content").unwrap_or(&Value::Null))).sum();
        }
    }
    let a = get(d, "attachment").cloned().unwrap_or(Value::Null);
    match get_str(&a, "type") {
        Some("hook_success") => {
            if matches!(
                get_str(&a, "hookEvent"),
                Some("SessionStart") | Some("UserPromptSubmit") | Some("UserPromptExpansion")
            ) && truthy(get(&a, "content").unwrap_or(&Value::Null))
            {
                let name = get_str(&a, "hookName").unwrap_or("");
                let body = get_str(&a, "content").unwrap_or("");
                return jslen(&format!("{name} hook success: {body}")) + 39;
            }
            0
        }
        Some("hook_additional_context") => {
            let joined = get(&a, "content")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            jslen(&joined) + 39
        }
        _ => 0,
    }
}

/// `sent_chars` — what one record puts in front of the model, in characters (0 for harness state).
pub fn sent_chars(d: &Value) -> usize {
    if get(d, "isVirtual") == Some(&Value::Bool(true)) {
        return 0;
    }
    match get_str(d, "type") {
        Some("user") | Some("assistant") => chars(content(d).unwrap_or(&Value::Null)),
        Some("attachment") => rendered_chars(d),
        _ => 0,
    }
}

/// `signature_chars` — the reasoning-signature characters of an assistant record.
pub fn signature_chars(d: &Value) -> usize {
    if get_str(d, "type") != Some("assistant") {
        return 0;
    }
    let Some(Value::Array(c)) = content(d) else { return 0 };
    c.iter()
        .filter(|b| matches!(get_str(b, "type"), Some("thinking") | Some("redacted_thinking")))
        .map(|b| py_len_opt(get_str(b, "signature")) + py_len_opt(get_str(b, "data")))
        .sum()
}


/// Where a counted usage number came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageFrom {
    IterationsLast,
    TopLevel,
}

impl UsageFrom {
    pub fn as_str(self) -> &'static str {
        match self {
            UsageFrom::IterationsLast => "iterations[-1]",
            UsageFrom::TopLevel => "top-level",
        }
    }
}

/// A counted assistant usage: (prompt tokens, output tokens, where).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub prompt: i64,
    pub output: i64,
    pub from: UsageFrom,
}

fn usage_numbers(row: &Value) -> Option<(i64, i64)> {
    let keys = [
        "input_tokens",
        "output_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ];
    let mut vals = [0i64; 4];
    for (i, key) in keys.iter().enumerate() {
        match get(row, key) {
            None | Some(Value::Null) => vals[i] = 0,
            Some(Value::Number(n)) => match n.as_i64() {
                Some(v) if v >= 0 => vals[i] = v,
                _ => return None,
            },
            _ => return None,
        }
    }
    let prompt = vals[0] + vals[2] + vals[3];
    let _total = prompt + vals[1];
    Some((prompt, vals[1]))
}

/// `counted_usage` — (tokens the harness reads, where from) for an assistant record that counts, else None.
pub fn counted_usage(d: &Value, strict: bool) -> Result<Option<Usage>, Error> {
    if get_str(d, "type") != Some("assistant") {
        return Ok(None);
    }
    let Some(m) = get(d, "message").filter(|m| is_obj(m)) else {
        return Ok(None);
    };
    let u = get(m, "usage");
    let bad_usage = !matches!(u, Some(Value::Object(_)));
    if bad_usage || get_str(m, "model") == Some("<synthetic>") || get(d, "isUnmetered") == Some(&Value::Bool(true))
    {
        return Ok(None);
    }
    if let Some(Value::Array(c)) = get(m, "content") {
        if let Some(first) = c.first() {
            if get_str(first, "text") == Some("No response requested.") {
                return Ok(None);
            }
        }
    }
    let u = u.unwrap();
    let read = |row: &Value| -> Result<Option<(i64, i64)>, Error> {
        match usage_numbers(row) {
            Some(v) => Ok(Some(v)),
            None if strict => Err(refused("usage must be a finite number")),
            None => Ok(None),
        }
    };
    let Some(top) = read(u)? else { return Ok(None) };
    if top.0 == 0 {
        return Ok(None);
    }
    if let Some(Value::Array(iterations)) = get(u, "iterations") {
        let its: Vec<&Value> = iterations
            .iter()
            .filter(|x| !matches!(get_str(x, "type"), Some("advisor_message") | Some("compaction")))
            .collect();
        if let Some(last) = its.last() {
            if matches!(get_str(last, "type"), Some("message") | Some("fallback_message")) {
                if let Some(v) = read(last)? {
                    let keys = [
                        "input_tokens",
                        "output_tokens",
                        "cache_creation_input_tokens",
                        "cache_read_input_tokens",
                    ];
                    if v.0 > 0 && keys.iter().all(|k| get(last, k).map(|x| !x.is_null()).unwrap_or(false)) {
                        return Ok(Some(Usage { prompt: v.0, output: v.1, from: UsageFrom::IterationsLast }));
                    }
                }
            }
        }
    }
    Ok(Some(Usage { prompt: top.0, output: top.1, from: UsageFrom::TopLevel }))
}


/// `limits` — (compacts at, refuses at) for a session, as Claude Code decides before each request.
pub fn limits(window: f64, pct: f64, max_out: i64) -> (i64, i64) {
    let u = window.max(100000.0) as i64 - max_out.min(20000);
    let compact = if pct > 0.0 && pct <= 100.0 {
        ((u as f64 * pct / 100.0) as i64).min(u - 13000)
    } else {
        u - 13000
    };
    (compact, u - 3000)
}

/// `chain` — the records a resume loads: the parent walk from the newest message, cut at its newest compact_boundary.
pub fn chain(recs: &[(i64, Value)]) -> Vec<&(i64, Value)> {
    let mut by: HashMap<String, usize> = HashMap::new();
    for (idx, (_, d)) in recs.iter().enumerate() {
        if let Some(u) = get_str(d, "uuid") {
            by.insert(u.to_owned(), idx);
        }
    }
    let msgs: Vec<usize> = recs
        .iter()
        .enumerate()
        .filter(|(_, (_, d))| {
            get_str(d, "uuid").is_some()
                && matches!(
                    get_str(d, "type"),
                    Some("user") | Some("assistant") | Some("attachment") | Some("system")
                )
        })
        .map(|(i, _)| i)
        .collect();
    let floor = recs
        .iter()
        .filter(|(_, d)| get_str(d, "subtype") == Some("compact_boundary"))
        .map(|(i, _)| *i)
        .max();
    let mut out: Vec<usize> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut cur = msgs.last().copied();
    while let Some(idx) = cur {
        let (line, d) = &recs[idx];
        let Some(uid) = get_str(d, "uuid") else { break };
        if seen.contains(uid) {
            break;
        }
        if let Some(floor) = floor {
            if *line < floor {
                break;
            }
        }
        seen.insert(uid.to_owned());
        out.push(idx);
        if get_str(d, "subtype") == Some("compact_boundary") {
            break;
        }
        cur = get_str(d, "parentUuid").and_then(|p| by.get(p).copied());
    }
    out.reverse();
    out.into_iter().map(|i| &recs[i]).collect()
}

/// `harness_size` — the decision Claude Code makes on resuming a file, dry: (size, threshold, where).
pub fn harness_size(
    recs: &[(i64, Value)],
    window: f64,
    pct: f64,
    max_out: i64,
    ch: Option<&[&(i64, Value)]>,
    strict_usage: bool,
) -> Result<(i64, i64, String), Error> {
    let owned;
    let ch = match ch {
        Some(c) => c,
        None => {
            owned = chain(recs);
            &owned[..]
        }
    };
    let mut anchor: i64 = -1;
    let mut tokens: i64 = 0;
    let mut where_ = "no usage".to_owned();
    let mut model = String::new();
    for k in (0..ch.len()).rev() {
        let (i, d) = &ch[k];
        if get_str(d, "subtype") == Some("compact_boundary") {
            anchor = k as i64;
            where_ = format!("compact_boundary at line {i}");
            break;
        }
        if let Some(cu) = counted_usage(d, strict_usage)? {
            let mid = get(d, "message").and_then(|m| get_str(m, "id")).map(str::to_owned);
            let mut j = k as i64;
            for y in (0..k).rev() {
                let dm = &ch[y].1;
                let vid = if get_str(dm, "type") == Some("assistant") {
                    get(dm, "message").and_then(|m| get_str(m, "id"))
                } else {
                    None
                };
                if vid.is_some() && vid == mid.as_deref() {
                    j = y as i64;
                } else if vid.is_some() {
                    break;
                }
            }
            anchor = j;
            tokens = cu.prompt + cu.output;
            where_ = format!("line {i} {}", cu.from.as_str());
            model = get(d, "message")
                .and_then(|m| get_str(m, "model"))
                .unwrap_or("")
                .to_owned();
            break;
        }
    }
    let bpt: i64 = if LEGACY4.iter().any(|x| model.starts_with(x)) { 4 } else { 3 };
    let mut tail: i64 = 0;
    let start = (anchor + 1).max(0) as usize;
    for (_, d) in ch.iter().skip(start) {
        tail += round_half_up(sent_chars(d) as f64 / bpt as f64);
    }
    Ok((tokens + tail, limits(window, pct, max_out).0, where_))
}

/// `resumable` — (size, refuses at, source of the number) for the session file at `path`, read from its last `tail_bytes`; size is None when the tail holds no counted request and the file is longer than the tail.
pub fn resumable(path: &str, tail_bytes: u64, window: f64) -> Result<(Option<i64>, i64, String), Error> {
    let (raw, cut) = fleetd_infra::fs::read_no_follow(std::path::Path::new(path), tail_bytes, true)
        .map_err(|e| Error::unreadable(format!("{path}: {e}")))?;
    let whole = !cut;
    let lines: Vec<&[u8]> = {
        let split: Vec<&[u8]> = raw.split(|b| *b == b'\n').collect();
        if whole { split } else { split.into_iter().skip(1).collect() }
    };
    let mut recs: Vec<(i64, Value)> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if let Ok(d) = serde_json::from_slice::<Value>(line) {
            if d.is_object() {
                recs.push((i as i64 + 1, d));
            }
        }
    }
    let (size_out, _thr, where_) = harness_size(&recs, window, 93.0, 20000, None, false)?;
    Ok((if where_ == "no usage" && !whole { None } else { Some(size_out) }, limits(window, 93.0, 20000).1, where_))
}


/// `fold_target` — the one target contract: `min(target, bound)`, with `None` a zero target.
pub fn fold_target(target: Option<i64>, bound: i64) -> Result<i64, Error> {
    let target = target.unwrap_or(0);
    if !(1..=TOKEN_CEILING).contains(&bound) {
        return Err(refused(format!(
            "a fold's bound must be a whole number of tokens from 1 to {TOKEN_CEILING}"
        )));
    }
    if !(0..=TOKEN_CEILING).contains(&target) {
        return Err(refused(format!(
            "a fold target must be a whole number of tokens from 0 to {TOKEN_CEILING}"
        )));
    }
    Ok(target.min(bound))
}

/// `fill_kinds` — [[kind, tokens, records]] of the `top` record kinds that fill a fold, largest first.
pub fn fill_kinds(records: &[Value], per_char: f64, top: usize) -> Vec<(String, i64, i64)> {
    let mut tally: Vec<(String, [i64; 2])> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for d in records {
        let kind = match get_str(d, "type") {
            Some("attachment") => {
                let ty = get(d, "attachment")
                    .filter(|a| is_obj(a))
                    .and_then(|a| get_str(a, "type"))
                    .unwrap_or("?");
                format!("attachment {ty}")
            }
            _ if get(d, FOLD_RANGE_KEY).is_some() || get(d, POINTER_GROUP_KEY).is_some() => {
                "fold pointer".to_owned()
            }
            Some("assistant") => {
                if assistant_texts(d).is_empty() {
                    "assistant tool call or reasoning".to_owned()
                } else {
                    "assistant text".to_owned()
                }
            }
            Some("user") => {
                if is_human(d) {
                    "human message".to_owned()
                } else if !results(d).is_empty() {
                    "tool result".to_owned()
                } else {
                    "meta or injected user text".to_owned()
                }
            }
            other => {
                let t = other.unwrap_or("");
                let sub = get_str(d, "subtype").unwrap_or("");
                format!("{t} {sub}")
            }
        };
        let kind = kind.trim().to_owned();
        let n = sent_chars(d) as i64;
        if let Some(&at) = index.get(&kind) {
            tally[at].1[0] += n;
            tally[at].1[1] += 1;
        } else {
            index.insert(kind.clone(), tally.len());
            tally.push((kind, [n, 1]));
        }
    }
    tally.sort_by(|a, b| b.1[0].cmp(&a.1[0]));
    tally
        .into_iter()
        .take(top)
        .map(|(kind, [chars, n])| (kind, round_half_up(per_char * chars as f64), n))
        .collect()
}


pub const BOUND_SETTING: &str = "compaction.fold_bound_tokens";
pub const BOUND_DEFAULT: i64 = 650_000;
pub const KEEP_RECENT_SETTING: &str = "compaction.fold_keep_recent_s";
pub const KEEP_RECENT_TOKENS_SETTING: &str = "compaction.fold_keep_recent_tokens";
pub const COLLAPSE_AFTER_SETTING: &str = "compaction.fold_collapse_after_s";
pub const BEACON_PATTERNS_SETTING: &str = "compaction.fold_beacon_patterns";
pub const JOURNAL_DIRS_SETTING: &str = "compaction.fold_journal_dirs";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FoldKnobs {
    pub bound: i64,
    pub keep_recent_s: Option<i64>,
    pub keep_recent_tokens: Option<i64>,
    pub collapse_after_s: Option<i64>,
    pub beacon_patterns: Option<Vec<String>>,
    pub journal_dir: Option<String>,
    /// `compaction.fold_source_tail_bytes`: when set and positive, a source longer than this folds from its last this
    /// many bytes, cut at a line boundary, instead of the whole file (an over-bound fold's window; `None` folds whole).
    pub source_tail_bytes: Option<u64>,
}

impl FoldKnobs {
    /// Only a bound: every other knob at the fold's own value.
    pub fn bound(bound: i64) -> Self {
        FoldKnobs { bound, ..FoldKnobs::default() }
    }

    pub fn of_job(job: &Value) -> Result<Self, String> {
        let Some(bound) = job.pointer("/knobs/bound").and_then(Value::as_i64) else {
            return Err("the job names no fold bound (knobs.bound)".to_owned());
        };
        let whole = |key: &str| -> Result<Option<i64>, String> {
            match job.pointer(&format!("/knobs/{key}")) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => v.as_i64().map(Some).ok_or_else(|| format!("the job's knobs.{key} is not a whole number: {v}")),
            }
        };
        let beacon_patterns = match job.pointer("/knobs/beacon_patterns") {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) => Some(
                items
                    .iter()
                    .map(|p| p.as_str().map(str::to_owned).ok_or_else(|| format!("the job's knobs.beacon_patterns holds a non-text pattern: {p}")))
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            Some(v) => return Err(format!("the job's knobs.beacon_patterns is not a list: {v}")),
        };
        let source_tail_bytes = match whole("source_tail_bytes")? {
            Some(n) if n >= 0 => u64::try_from(n).ok(),
            Some(n) => return Err(format!("the job's knobs.source_tail_bytes is negative: {n}")),
            None => None,
        };
        let journal_dir = match job.pointer("/knobs/journal_dir") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(v) => return Err(format!("the job's knobs.journal_dir is not text: {v}")),
        };
        Ok(FoldKnobs {
            bound,
            keep_recent_s: whole("keep_recent_s")?,
            keep_recent_tokens: whole("keep_recent_tokens")?,
            collapse_after_s: whole("collapse_after_s")?,
            beacon_patterns,
            journal_dir,
            source_tail_bytes,
        })
    }

    pub fn apply(&self, fold: &mut Fold) {
        if let Some(n) = self.keep_recent_s {
            fold.keep_recent_s = n;
        }
        if let Some(n) = self.keep_recent_tokens {
            fold.keep_recent_tokens = n;
        }
        if let Some(n) = self.collapse_after_s {
            fold.collapse_after_s = n;
        }
        if let Some(p) = &self.beacon_patterns {
            fold.beacon_patterns = p.clone();
        }
        if let Some(j) = &self.journal_dir {
            fold.journal = j.clone();
        }
    }
}
pub const STAT_REPLIES_CONDENSED: &str = "assistant replies condensed (over bound)";
pub const STAT_OWNERS_CONDENSED: &str = "owner words condensed (over bound)";
/// Maximum characters kept in the one-line head of a condensed over-bound reply or owner message.
const OWNER_SHED_HEAD_CHARS: usize = 120;
pub const MAKE_WINDOW: f64 = 1_000_000.0;

/// Condense an older assistant reply into a single-line marker carrying its stable id, source session id,
/// original UTF-16 char count, retrieval command (`cv show <session> --around <id> --context 0`), and
/// whitespace-collapsed one-line head.
pub fn condense_reply_line(source_id: &str, id: &str, text: &str, orig_chars: usize) -> String {
    condense_line("reply", source_id, id, text, orig_chars)
}

/// Condense an older owner word into a single-line marker carrying its stable id, source session id,
/// original UTF-16 char count, retrieval command (`cv show <session> --around <id> --context 0`), and
/// whitespace-collapsed one-line head.
pub fn condense_owner_line(source_id: &str, id: &str, text: &str, orig_chars: usize) -> String {
    condense_line("owner word", source_id, id, text, orig_chars)
}

fn condense_line(kind: &str, source_id: &str, id: &str, text: &str, orig_chars: usize) -> String {
    let clean_src = one_line_words(source_id);
    let clean_id = one_line_words(id);
    let collapsed = one_line_words(text);
    let head = if collapsed.chars().count() > OWNER_SHED_HEAD_CHARS {
        let prefix: String = collapsed.chars().take(OWNER_SHED_HEAD_CHARS).collect();
        format!("{prefix}\u{2026}")
    } else {
        collapsed
    };
    if head.is_empty() {
        format!("{MARK}{kind} {clean_id}, {orig_chars} chars | cv show {clean_src} --around {clean_id} --context 0]")
    } else {
        format!(
            "{MARK}{kind} {clean_id}, {orig_chars} chars | cv show {clean_src} --around {clean_id} --context 0 \u{2014} {head}]"
        )
    }
}

fn one_line_words(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn assistant_text_chars(d: &Value) -> usize {
    assistant_texts(d)
        .into_iter()
        .map(|b| jslen_opt(get(b, "text").and_then(Value::as_str)))
        .sum()
}

fn assistant_joined_text(d: &Value) -> String {
    assistant_texts(d)
        .into_iter()
        .filter_map(|b| get(b, "text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Replace all `type == "text"` blocks in an assistant record's `message.content` array with one
/// `{"type": "text", "text": line}` block at the first text block's position, preserving every
/// non-text block (`tool_use`, `thinking`, `redacted_thinking`, etc.) in order.
fn set_assistant_text(d: &mut Value, line: &str) {
    let Some(Value::Array(blocks)) = d
        .get_mut("message")
        .and_then(Value::as_object_mut)
        .and_then(|m| m.get_mut("content"))
    else {
        return;
    };
    let mut out = Vec::with_capacity(blocks.len());
    let mut placed = false;
    for b in blocks.drain(..) {
        if get_str(&b, "type") == Some("text") {
            if !placed {
                out.push(serde_json::json!({"type": "text", "text": line}));
                placed = true;
            }
        } else {
            out.push(b);
        }
    }
    *blocks = out;
}

fn midturn_text(d: &Value) -> String {
    if let Some(Value::Array(r)) = get(d, "rendered") {
        let joined = r
            .iter()
            .filter_map(|x| get(x, "content"))
            .map(block_text)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if !joined.is_empty() {
            return joined;
        }
    }
    attachment(d).and_then(|a| get_str(a, "prompt")).unwrap_or("").to_owned()
}

/// Find the usage anchor index (start of the last counted assistant message group) and its chars-per-token
/// divisor (`4` for `LEGACY4`, `3` otherwise), matching [`harness_size`] and [`set_usage`].
fn usage_anchor(records: &[Value]) -> Result<Option<(usize, i64)>, Error> {
    for k in (0..records.len()).rev() {
        let d = &records[k];
        if counted_usage(d, true)?.is_some() {
            let mid = get(d, "message").and_then(|m| get_str(m, "id")).map(str::to_owned);
            let mut j = k;
            for y in (0..k).rev() {
                let dm = &records[y];
                let vid = if get_str(dm, "type") == Some("assistant") {
                    get(dm, "message").and_then(|m| get_str(m, "id"))
                } else {
                    None
                };
                if vid.is_some() && vid == mid.as_deref() {
                    j = y;
                } else if vid.is_some() {
                    break;
                }
            }
            let model = get(d, "message").and_then(|m| get_str(m, "model")).unwrap_or("");
            let bpt: i64 = if LEGACY4.iter().any(|x| model.starts_with(x)) { 4 } else { 3 };
            return Ok(Some((j, bpt)));
        }
    }
    Ok(None)
}

/// What [`check_bound`] (`harness_size` after `set_usage`) will read for `records` followed by a notice of
/// `note_chars` UTF-16 code units, without cloning `records`.
pub fn projected_size_with_notice(records: &[Value], est_total: i64, note_chars: usize) -> Result<i64, Error> {
    match usage_anchor(records)? {
        Some((j, bpt)) => {
            let mut tail: i64 = records
                .iter()
                .skip(j + 1)
                .map(|d| round_half_up(sent_chars(d) as f64 / bpt as f64))
                .sum();
            tail += round_half_up(note_chars as f64 / bpt as f64);
            Ok(est_total.max(1 + tail))
        }
        None => {
            let mut total: i64 = records
                .iter()
                .map(|d| round_half_up(sent_chars(d) as f64 / 3.0))
                .sum();
            total += round_half_up(note_chars as f64 / 3.0);
            Ok(total)
        }
    }
}

struct FoldSizer {
    use_source_model: bool,
    source_overhead_f: f64,
    cal_per_char: f64,
    per_char: f64,
    note_tokens: i64,
    anchor: Option<(usize, i64)>,
    cur_fold_chars: i64,
    cur_tail_tokens: i64,
}

impl FoldSizer {
    fn from_records(
        records: &[Value],
        per_char: f64,
        source: Option<(&SourceSize, usize)>,
    ) -> Result<Self, Error> {
        let cur_fold_chars: i64 = records.iter().map(sent_chars).map(|n| n as i64).sum();
        let Some((src, note_chars)) = source else {
            return Ok(Self {
                use_source_model: false,
                source_overhead_f: 0.0,
                cal_per_char: per_char,
                per_char,
                note_tokens: 0,
                anchor: None,
                cur_fold_chars,
                cur_tail_tokens: 0,
            });
        };
        let fold_sig: i64 = records.iter().map(signature_chars).map(|n| n as i64).sum();
        let source_overhead_f = (src.real as f64
            - src.cal.per_char * src.src_chars as f64
            + src.cal.per_sig * (fold_sig - src.src_sig) as f64)
            .max(0.0);
        let note_delta = per_char * note_chars as f64;
        if !note_delta.is_finite() {
            return Err(refused("fold notice size estimate is non-finite"));
        }
        let note_tokens = round_half_up(note_delta);
        let anchor = usage_anchor(records)?;
        let cur_tail_tokens = match anchor {
            Some((j, bpt)) => {
                records
                    .iter()
                    .skip(j + 1)
                    .map(|d| round_half_up(sent_chars(d) as f64 / bpt as f64))
                    .sum::<i64>()
                    + round_half_up(note_chars as f64 / bpt as f64)
            }
            None => {
                records
                    .iter()
                    .map(|d| round_half_up(sent_chars(d) as f64 / 3.0))
                    .sum::<i64>()
                    + round_half_up(note_chars as f64 / 3.0)
            }
        };
        Ok(Self {
            use_source_model: true,
            source_overhead_f,
            cal_per_char: src.cal.per_char,
            per_char,
            note_tokens,
            anchor,
            cur_fold_chars,
            cur_tail_tokens,
        })
    }

    fn current_tokens(&self) -> i64 {
        if !self.use_source_model {
            return round_half_up(self.per_char * self.cur_fold_chars as f64);
        }
        match self.anchor {
            Some(_) => {
                let est = (self.source_overhead_f + self.cal_per_char * self.cur_fold_chars as f64).round() as i64;
                est.saturating_add(self.note_tokens).max(1 + self.cur_tail_tokens)
            }
            None => self.cur_tail_tokens,
        }
    }

    fn on_record_shrunk(&mut self, idx: usize, orig_rec_sent: usize, after_rec_sent: usize) {
        self.cur_fold_chars = self
            .cur_fold_chars
            .saturating_sub(orig_rec_sent as i64)
            .saturating_add(after_rec_sent as i64);
        if !self.use_source_model {
            return;
        }
        match self.anchor {
            Some((j, bpt)) if idx > j => {
                self.cur_tail_tokens = self
                    .cur_tail_tokens
                    .saturating_sub(round_half_up(orig_rec_sent as f64 / bpt as f64))
                    .saturating_add(round_half_up(after_rec_sent as f64 / bpt as f64));
            }
            None => {
                self.cur_tail_tokens = self
                    .cur_tail_tokens
                    .saturating_sub(round_half_up(orig_rec_sent as f64 / 3.0))
                    .saturating_add(round_half_up(after_rec_sent as f64 / 3.0));
            }
            _ => {}
        }
    }
}

/// What [`shed_over_bound`] condensed when a fold exceeded its bound.
/// Every shortened line stands once in place in the chain — never duplicated into the fold notice carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerShed {
    pub limit_tokens: i64,
    pub fold_before: i64,
    pub fold_after: i64,
    pub protected_before: i64,
    pub protected_after: i64,
    pub replies_condensed: usize,
    pub replies_kept_whole: usize,
    pub condensed_reply_ids: BTreeSet<String>,
    pub reply_chars_before: i64,
    pub reply_chars_after: i64,
    pub condensed: usize,
    pub kept_whole: usize,
    pub condensed_ids: BTreeSet<String>,
    pub chars_before: i64,
    pub chars_after: i64,
}

/// Pass `Some((source, note_chars))` to price the fold with its exact source calibration and notice size,
/// or `None` to price `records` directly at `per_char`.
pub fn shed_over_bound(
    records: &mut [Value],
    source_id: &str,
    per_char: f64,
    bound: i64,
    source: Option<(&SourceSize, usize)>,
) -> Result<OwnerShed, Error> {
    fold_target(None, bound)?;
    if !per_char.is_finite() || per_char <= 0.0 {
        return Err(refused(format!(
            "over-bound shedding requires a positive finite per_char rate, got {per_char}"
        )));
    }
    let limit_tokens = bound.min(limits(MAKE_WINDOW, 93.0, 20_000).0);
    let mut sizer = FoldSizer::from_records(records, per_char, source)?;
    let fold_before = sizer.current_tokens();
    let mut cur_protected_chars = protected_chars(records);
    let protected_before = round_half_up(per_char * cur_protected_chars as f64);

    let reply_indices: Vec<usize> = records
        .iter()
        .enumerate()
        .filter(|(_, d)| !assistant_texts(d).is_empty())
        .map(|(i, _)| i)
        .collect();
    let owner_indices: Vec<usize> = records
        .iter()
        .enumerate()
        .filter(|(_, d)| !is_kept_note(d) && (is_human(d) || is_midturn(d)))
        .map(|(i, _)| i)
        .collect();

    // 1. Nothing is shortened while the fold is under its bound.
    if fold_before < limit_tokens {
        return Ok(OwnerShed {
            limit_tokens,
            fold_before,
            fold_after: fold_before,
            protected_before,
            protected_after: protected_before,
            replies_condensed: 0,
            replies_kept_whole: reply_indices.len(),
            condensed_reply_ids: BTreeSet::new(),
            reply_chars_before: 0,
            reply_chars_after: 0,
            condensed: 0,
            kept_whole: owner_indices.len(),
            condensed_ids: BTreeSet::new(),
            chars_before: 0,
            chars_after: 0,
        });
    }

    // 2. Over the bound: the seat's own oldest replies go first, one line each with their id.
    let mut condensed_reply_ids = BTreeSet::new();
    let mut reply_chars_before = 0i64;
    let mut reply_chars_after = 0i64;
    for &idx in &reply_indices {
        if sizer.current_tokens() < limit_tokens {
            break;
        }
        let rec = &mut records[idx];
        if get(rec, "isVirtual") == Some(&Value::Bool(true)) {
            continue;
        }
        let Some(id) = get_str(rec, "uuid").map(str::to_owned) else { continue };
        let orig_text_chars = assistant_text_chars(rec);
        if orig_text_chars == 0 {
            continue;
        }
        let text = assistant_joined_text(rec);
        if is_marker(&text) {
            continue;
        }
        let line = condense_reply_line(source_id, &id, &text, orig_text_chars);
        let new_chars = jslen(&line);
        if new_chars >= orig_text_chars {
            continue;
        }
        let orig_rec_sent = sent_chars(rec);
        set_assistant_text(rec, &line);
        let after_rec_sent = sent_chars(rec);
        let after_text_chars = assistant_text_chars(rec);
        sizer.on_record_shrunk(idx, orig_rec_sent, after_rec_sent);
        cur_protected_chars = cur_protected_chars
            .saturating_sub(orig_text_chars as i64)
            .saturating_add(after_text_chars as i64);
        reply_chars_before += orig_text_chars as i64;
        reply_chars_after += after_text_chars as i64;
        condensed_reply_ids.insert(id);
    }

    // 3. Owner words only when shortening replies was not enough, oldest first, stopping as soon as it fits.
    let mut condensed_ids = BTreeSet::new();
    let mut chars_before = 0i64;
    let mut chars_after = 0i64;
    if sizer.current_tokens() >= limit_tokens && owner_indices.len() > 1 {
        let max_candidates = owner_indices.len().saturating_sub(1);
        for &idx in owner_indices.iter().take(max_candidates) {
            if sizer.current_tokens() < limit_tokens {
                break;
            }
            let rec = &mut records[idx];
            let Some(id) = get_str(rec, "uuid").map(str::to_owned) else { continue };
            let orig_chars = sent_chars(rec);
            if orig_chars == 0 {
                continue;
            }
            let (is_mid, text) = if is_midturn(rec) {
                (true, midturn_text(rec))
            } else {
                // Never strip a user record carrying tool_result blocks or missing a message object.
                if !results(rec).is_empty() || !rec.get("message").is_some_and(Value::is_object) {
                    continue;
                }
                (false, content(rec).map(block_text).unwrap_or_default())
            };
            if is_marker(&text) {
                continue;
            }
            let line = condense_owner_line(source_id, &id, &text, orig_chars);
            let new_chars = jslen(&line);
            // Never bloat a tiny owner message whose marker would be longer than the original.
            if new_chars >= orig_chars {
                continue;
            }
            if is_mid {
                set_rendered(rec, &line);
            } else {
                set_message_content(rec, &line);
            }
            let after_rec_chars = sent_chars(rec);
            sizer.on_record_shrunk(idx, orig_chars, after_rec_chars);
            cur_protected_chars = cur_protected_chars
                .saturating_sub(orig_chars as i64)
                .saturating_add(after_rec_chars as i64);
            chars_before += orig_chars as i64;
            chars_after += after_rec_chars as i64;
            condensed_ids.insert(id);
        }
    }

    let replies_condensed = condensed_reply_ids.len();
    let condensed = condensed_ids.len();
    let fold_after = sizer.current_tokens();
    let protected_after = round_half_up(per_char * cur_protected_chars as f64);
    Ok(OwnerShed {
        limit_tokens,
        fold_before,
        fold_after,
        protected_before,
        protected_after,
        replies_condensed,
        replies_kept_whole: reply_indices.len().saturating_sub(replies_condensed),
        condensed_reply_ids,
        reply_chars_before,
        reply_chars_after,
        condensed,
        kept_whole: owner_indices.len().saturating_sub(condensed),
        condensed_ids,
        chars_before,
        chars_after,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct SizeReading {
    /// `harness_size(written)[0]`: what the harness would read on resuming the fold.
    pub harness_size: i64,
    /// `harness_size(written)[1]`: the compaction threshold at [`MAKE_WINDOW`].
    pub threshold: i64,
    pub anchor: String,
    pub bound: i64,
    /// The words kept whole, at the fold's own price: the floor no rung goes under.
    pub protected_tokens: i64,
}

/// `make`'s answer on size: within the bound, or over it.
#[derive(Debug, Clone, PartialEq)]
pub enum Bound {
    Within(SizeReading),
    Over(OverBound, SizeReading),
}

pub fn protected_chars(written: &[Value]) -> i64 {
    let whole: usize = written.iter().filter(|d| is_human(d) || is_midturn(d) || is_kept_note(d)).map(sent_chars).sum();
    let texts: usize =
        written.iter().flat_map(assistant_texts).map(|b| jslen_opt(get(b, "text").and_then(Value::as_str))).sum();
    (whole + texts) as i64
}

pub fn check_bound(written: &[Value], per_char: f64, bound: i64) -> Result<Bound, Error> {
    fold_target(None, bound)?;
    let numbered: Vec<(i64, Value)> = written.iter().cloned().zip(1..).map(|(d, i)| (i, d)).collect();
    let (size, thr, anchor) = harness_size(&numbered, MAKE_WINDOW, 93.0, 20_000, None, false)?;
    let protected_tokens = round_half_up(per_char * protected_chars(written) as f64);
    let reading = SizeReading { harness_size: size, threshold: thr, anchor, bound, protected_tokens };
    let limit = bound.min(thr);
    if size < limit {
        return Ok(Bound::Within(reading));
    }
    let why = fleetd_infra::json::encode_compact_sorted(&serde_json::json!({
        "harness_size": size, "bound": bound, "threshold": thr, "protected_tokens": protected_tokens,
        "violation_count": 0, "violations": [],
    }))
    .map_err(|e| refused(format!("the over-bound numbers did not encode: {e}")))?;
    let fill: Vec<Value> =
        fill_kinds(written, per_char, 3).into_iter().map(|(k, t, n)| Value::from(vec![Value::from(k), t.into(), n.into()])).collect();
    let numbers: BTreeMap<String, Value> = [
        ("harness_size".to_owned(), Value::from(size)),
        ("protected_tokens".to_owned(), Value::from(protected_tokens)),
        ("bound".to_owned(), Value::from(limit)),
        ("fill".to_owned(), Value::from(fill)),
    ]
    .into_iter()
    .collect();
    Ok(Bound::Over(OverBound { why, numbers }, reading))
}


/// What a withheld tool result reads: the refusal's code, never the result's words.
pub fn withheld_result(code: &str) -> String {
    format!(
        "[fleet withheld this tool result: the provider refused the request that carried it (content refusal: \
         {code}). Do not fetch it again and do not re-send it to this provider; the result is still in this \
         session's file on disk, and the work goes to a seat or subagent of another family pointed at it.]"
    )
}

/// `_provider_answer` — an assistant record the provider answered (not an API error, not a `<synthetic>` local reply).
pub fn provider_answer(d: &Value) -> bool {
    if get_str(d, "type") != Some("assistant") || truthy(get(d, "isApiErrorMessage").unwrap_or(&Value::Null)) {
        return false;
    }
    !matches!(get(d, "message"), Some(m) if get_str(m, "model") == Some("<synthetic>"))
}

/// `refusal_code` — the proxy's typed content-refusal code, or None.
pub use fleetd_bones::seat_passes::health::refusal_code;

/// The report `withhold_refused_turn` returns.
#[derive(Debug, Clone, PartialEq)]
pub struct WithholdReport {
    pub code: String,
    pub error_line: i64,
    pub lines: Vec<i64>,
}

/// `withhold_refused_turn` — the session with the turn a provider REFUSED withheld, and what was withheld (None when the newest answer is not a content refusal).
pub fn withhold_refused_turn(recs: &[(i64, Value)]) -> (Vec<(i64, Value)>, Option<WithholdReport>) {
    let mut refusal_at: Option<usize> = None;
    let mut code: Option<String> = None;
    for k in (0..recs.len()).rev() {
        let d = &recs[k].1;
        if get_str(d, "type") != Some("assistant") {
            continue;
        }
        if provider_answer(d) {
            return (recs.to_vec(), None);
        }
        if !truthy(get(d, "isApiErrorMessage").unwrap_or(&Value::Null)) {
            continue;
        }
        if let Some(c) = refusal_code(&text_of(content(d).unwrap_or(&Value::Null))) {
            refusal_at = Some(k);
            code = Some(c);
            break;
        }
    }
    let Some(refusal_at) = refusal_at else { return (recs.to_vec(), None) };
    let code = code.unwrap();
    let start = (0..refusal_at)
        .rev()
        .find(|&k| provider_answer(&recs[k].1))
        .map(|k| k + 1)
        .unwrap_or(0);
    let mut out = recs.to_vec();
    let mut lines = Vec::new();
    for k in start..refusal_at {
        let (line, d) = &recs[k];
        let Some(c) = content(d) else { continue };
        let is_user = get_str(d, "type") == Some("user");
        if !is_user || is_human(d) || !c.is_array() {
            continue;
        }
        let blocks = c.as_array().unwrap();
        if !blocks
            .iter()
            .any(|b| get_str(b, "type") == Some("tool_result"))
        {
            continue;
        }
        let replaced = withheld_result(&code);
        let new_blocks: Vec<Value> = blocks
            .iter()
            .map(|b| {
                if get_str(b, "type") == Some("tool_result") {
                    let mut nb = b.clone();
                    if let Some(o) = nb.as_object_mut() {
                        o.insert("content".to_owned(), Value::String(replaced.clone()));
                    }
                    nb
                } else {
                    b.clone()
                }
            })
            .collect();
        let mut changed = d.clone();
        if let Some(o) = changed.as_object_mut() {
            o.remove("toolUseResult");
            if let Some(msg) = o.get_mut("message").and_then(|m| m.as_object_mut()) {
                msg.insert("content".to_owned(), Value::Array(new_blocks));
            }
        }
        out[k] = (*line, changed);
        lines.push(*line);
    }
    (
        out,
        Some(WithholdReport { code, error_line: recs[refusal_at].0, lines }),
    )
}


/// `_source_session` — the owning session id: the newest record's `sessionId` that is not a sidechain, repl-mode or goal.
pub fn source_session(recs: &[(i64, Value)]) -> Option<String> {
    recs.iter().rev().find_map(|(_, d)| {
        get_str(d, "uuid")?;
        let sid = get_str(d, "sessionId")?;
        if truthy(get(d, "isSidechain").unwrap_or(&Value::Null))
            || get_str(d, "type") == Some("repl-mode")
            || goal_evidence(d)
        {
            return None;
        }
        Some(sid.to_owned())
    })
}

/// Whether a transcript record speaks for a session other than `source`: its own `sessionId` decides.
pub fn foreign_session(d: &Value, source: &str) -> bool {
    let claim = match d.get("sessionId") {
        None | Some(Value::Null) => d.get("session_id"),
        own => own,
    };
    match claim {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => s != source,
        Some(_) => true,
    }
}

/// The added-record counters `history` reports.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Added {
    pub human: i64,
    pub midturn: i64,
    pub result: i64,
    pub goal: i64,
    pub sibling: i64,
}

impl Added {
    fn total(&self) -> i64 {
        self.human + self.midturn + self.result + self.goal + self.sibling
    }
}

/// The report `history` returns.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WalkReport {
    pub walked: i64,
    pub boundaries_crossed: i64,
    pub added: Added,
    pub summaries_superseded: i64,
    pub records: i64,
    pub compaction_rejoins: Vec<(i64, i64)>,
}

/// `_owned_goal` — a goal record owned by the source session.
pub fn owned_goal(d: &Value, source_id: Option<&str>) -> bool {
    match source_id {
        Some(sid) => {
            get_str(d, "uuid").is_some() && get_str(d, "sessionId") == Some(sid) && !truthy(get(d, "isSidechain").unwrap_or(&Value::Null))
        }
        None => false,
    }
}

/// `_history_parent` — the parent, or a compact boundary's logical parent when it names none.
fn history_parent(d: &Value) -> Option<String> {
    let parent = get_str(d, "parentUuid");
    if parent.is_none() && get_str(d, "subtype") == Some("compact_boundary") {
        return get_str(d, "logicalParentUuid").map(str::to_owned);
    }
    parent.map(str::to_owned)
}

/// Each record by its uuid, BORROWED from the source records: the walk never copies a record.
type ByMap<'a> = HashMap<&'a str, (i64, &'a Value)>;

/// `_dangling_compaction_parents` — infer an edge for ordinary fold history where a boundary's named parent was never written.
fn dangling_compaction_parents(recs: &[(i64, Value)], by: &ByMap<'_>, source_id: Option<&str>) -> HashMap<String, String> {
    let uuid_count = recs.iter().filter(|(_, d)| get_str(d, "uuid").is_some()).count();
    let unambiguous = match source_id {
        Some(_) => by.len() == uuid_count,
        None => false,
    };
    if !unambiguous {
        return HashMap::new();
    }
    let source_id = source_id.unwrap();
    let mut rooted: HashSet<String> = HashSet::new();
    let mut repairs: HashMap<String, String> = HashMap::new();
    let mut previous: Option<String> = None;
    for (_, row) in recs {
        let Some(uid) = get_str(row, "uuid") else { continue };
        if uid.is_empty()
            || get_str(row, "sessionId") != Some(source_id)
            || truthy(get(row, "isSidechain").unwrap_or(&Value::Null))
            || !matches!(
                get_str(row, "type"),
                Some("user") | Some("assistant") | Some("attachment") | Some("system")
            )
        {
            continue;
        }
        let boundary = get_str(row, "subtype") == Some("compact_boundary");
        let goal = goal_evidence(row);
        let mut parent = history_parent(row);
        let prev_rooted = previous.as_ref().map(|p| rooted.contains(p)).unwrap_or(false);
        if boundary
            && get_str(row, "type") == Some("system")
            && get_str(row, "parentUuid").is_none()
        {
            if let Some(p) = parent.as_deref() {
                if !p.is_empty() && !by.contains_key(p) && prev_rooted {
                    parent = previous.clone();
                    repairs.insert(uid.to_owned(), previous.clone().unwrap());
                }
            }
        }
        let parent_is_none = parent.is_none();
        let parent_rooted = parent.as_ref().map(|p| rooted.contains(p)).unwrap_or(false);
        let compact_summary = truthy(get(row, "isCompactSummary").unwrap_or(&Value::Null));
        if (parent_is_none && previous.is_none() && !boundary && !goal && !compact_summary)
            || parent_rooted
        {
            rooted.insert(uid.to_owned());
        }
        if !boundary && !goal {
            previous = Some(uid.to_owned());
        }
    }
    repairs
}

/// `_preserved_parent` — where the walk goes on from a partial compaction's boundary at file line `line`, or None.
fn preserved_parent(d: &Value, by: &ByMap<'_>, line: i64) -> Option<String> {
    let meta = get(d, "compactMetadata").cloned().unwrap_or(Value::Null);
    let kept = get(&meta, "preservedMessages").cloned().unwrap_or(Value::Null);
    let seg = get(&meta, "preservedSegment").cloned().unwrap_or(Value::Null);
    let mut named: Vec<&str> = Vec::new();
    for key in ["allUuids", "uuids"] {
        if let Some(arr) = get(&kept, key).and_then(Value::as_array) {
            named.extend(arr.iter().filter_map(Value::as_str));
        }
    }
    for key in ["headUuid", "tailUuid"] {
        if let Some(s) = get_str(&seg, key) {
            named.push(s);
        }
    }
    let mut best: Option<(i64, String)> = None;
    for u in named {
        if let Some((idx, row)) = by.get(u) {
            if *idx < line {
                let uid = get_str(row, "uuid").unwrap_or(u).to_owned();
                if best.as_ref().map(|(b, _)| *idx > *b).unwrap_or(true) {
                    best = Some((*idx, uid));
                }
            }
        }
    }
    best.map(|(_, u)| u)
}

/// `history` — the logical history in file order: the walk from the newest record back through every compact_boundary, plus what the walk cannot reach and must not lose.
pub fn history(recs: &[(i64, Value)], source_id: Option<&str>) -> Result<(Vec<(i64, Value)>, WalkReport), Error> {
    let (kept, report) = history_positions(recs, source_id)?;
    Ok((kept.into_iter().map(|i| recs[i].clone()).collect(), report))
}

/// [`history`], MOVING each record it keeps out of `recs` (a null is left in its place) instead of copying it: the
/// fold holds one copy of the session, not two. The records the history did not keep stay in `recs` as they were.
pub fn history_take(recs: &mut [(i64, Value)], source_id: Option<&str>) -> Result<(Vec<(i64, Value)>, WalkReport), Error> {
    let (kept, report) = history_positions(recs, source_id)?;
    Ok((kept.into_iter().map(|i| (recs[i].0, std::mem::take(&mut recs[i].1))).collect(), report))
}

/// The walk itself: the positions in `recs` of the history's records, in file order, and its report.
fn history_positions(recs: &[(i64, Value)], source_id: Option<&str>) -> Result<(Vec<usize>, WalkReport), Error> {
    let source_owned = source_id.map(str::to_owned).or_else(|| source_session(recs));
    let mut by: ByMap = HashMap::new();
    let mut goals: HashMap<String, bool> = HashMap::new();
    let mut bounds: Vec<(i64, String)> = Vec::new();
    let mut tip: Option<(i64, String)> = None;
    for (i, d) in recs {
        if get_str(d, "subtype") == Some("compact_boundary") {
            if let Some(u) = get_str(d, "uuid") {
                bounds.push((*i, u.to_owned()));
            }
        }
        let Some(u) = get_str(d, "uuid") else { continue };
        by.insert(u, (*i, d));
        if goal_evidence(d) {
            goals.insert(u.to_owned(), owned_goal(d, source_owned.as_deref()));
        }
        if *goals.get(u).unwrap_or(&true)
            && matches!(
                get_str(d, "type"),
                Some("user") | Some("assistant") | Some("attachment") | Some("system")
            )
        {
            tip = Some((*i, u.to_owned()));
        }
    }
    let Some((_tip_line, tip_uid)) = tip else {
        return Err(refused("the session holds no messages"));
    };
    let any_dangling = bounds.iter().any(|(_, _)| {
        recs.iter().any(|(_, row)| {
            history_parent(row)
                .map(|p| !p.is_empty() && !by.contains_key(p.as_str()))
                .unwrap_or(false)
        })
    });
    let repairs = if any_dangling {
        dangling_compaction_parents(recs, &by, source_owned.as_deref())
    } else {
        HashMap::new()
    };
    let mut on: HashSet<String> = HashSet::new();
    let mut jumps = 0i64;
    let mut rejoined: Vec<(i64, i64)> = Vec::new();
    let mut cur = by.get(tip_uid.as_str()).copied();
    while let Some((cur_line, d)) = cur {
        let Some(uid) = get_str(d, "uuid").map(str::to_owned) else { break };
        if on.contains(&uid) {
            break;
        }
        on.insert(uid.clone());
        let mut parent = history_parent(d);
        if let Some(rep) = repairs.get(&uid) {
            parent = Some(rep.clone());
            if let Some((pline, _)) = by.get(rep.as_str()) {
                rejoined.push((cur_line, *pline));
            }
        } else if get_str(d, "subtype") == Some("compact_boundary") {
            if let Some(p) = parent.clone() {
                if let Some((pline, _)) = by.get(p.as_str()) {
                    if *pline > cur_line {
                        parent = Some(preserved_parent(d, &by, cur_line).unwrap_or(p));
                    }
                }
            }
        }
        let nxt = parent.as_ref().and_then(|p| by.get(p.as_str())).copied();
        if let Some((nline, _)) = nxt {
            for (bline, _) in &bounds {
                if nline < *bline && *bline <= cur_line {
                    jumps += 1;
                }
            }
        }
        cur = nxt;
    }
    let mut uses: HashSet<String> = HashSet::new();
    let mut messages: HashSet<String> = HashSet::new();
    for (_, d) in recs {
        let Some(u) = get_str(d, "uuid") else { continue };
        if on.contains(u) && get_str(d, "type") == Some("assistant") {
            if let Some(Value::Array(c)) = content(d) {
                for b in c {
                    if get_str(b, "type") == Some("tool_use") {
                        if let Some(id) = get_str(b, "id") {
                            uses.insert(id.to_owned());
                        }
                    }
                }
            }
            if let Some(mid) = get(d, "message").and_then(|m| get_str(m, "id")) {
                if !mid.is_empty() {
                    messages.insert(mid.to_owned());
                }
            }
        }
    }
    let mut added = Added::default();
    let mut superseded = 0i64;
    for (_, d) in recs {
        let Some(u) = get_str(d, "uuid") else { continue };
        if on.contains(u) {
            continue;
        }
        if *goals.get(u).unwrap_or(&false) {
            on.insert(u.to_owned());
            added.goal += 1;
        } else if truthy(get(d, "isCompactSummary").unwrap_or(&Value::Null)) {
            superseded += 1;
        } else if is_human(d) || is_kept_note(d) || is_midturn(d) {
            on.insert(u.to_owned());
            if is_midturn(d) {
                added.midturn += 1;
            } else {
                added.human += 1;
            }
        } else if get_str(d, "type") == Some("user")
            && content(d).map(Value::is_array).unwrap_or(false)
        {
            let hit = content(d)
                .and_then(Value::as_array)
                .map(|c| {
                    c.iter().any(|b| {
                        get_str(b, "type") == Some("tool_result")
                            && get_str(b, "tool_use_id").map(|id| uses.contains(id)).unwrap_or(false)
                    })
                })
                .unwrap_or(false);
            if hit {
                on.insert(u.to_owned());
                added.result += 1;
            }
        } else if get_str(d, "type") == Some("assistant")
            && !truthy(get(d, "isSidechain").unwrap_or(&Value::Null))
            && get(d, "message")
                .and_then(|m| get_str(m, "id"))
                .map(|id| messages.contains(id))
                .unwrap_or(false)
        {
            on.insert(u.to_owned());
            added.sibling += 1;
            uses.extend(crate::fold::uses(d));
        }
    }
    let mut seen_results: HashSet<String> = HashSet::new();
    let mut out: Vec<usize> = Vec::new();
    for (at, (_, d)) in recs.iter().enumerate() {
        let Some(u) = get_str(d, "uuid") else { continue };
        if !on.contains(u)
            || !*goals.get(u).unwrap_or(&true)
            || get_str(d, "subtype") == Some("compact_boundary")
        {
            continue;
        }
        if get_str(d, "type") == Some("user") {
            if let Some(Value::Array(c)) = content(d) {
                let ids: HashSet<String> = c
                    .iter()
                    .filter(|b| get_str(b, "type") == Some("tool_result"))
                    .filter_map(|b| get_str(b, "tool_use_id").map(str::to_owned))
                    .collect();
                if !ids.is_empty() && ids.is_subset(&seen_results) {
                    continue;
                }
                seen_results.extend(ids);
            }
        }
        out.push(at);
    }
    let report = WalkReport {
        walked: on.len() as i64 - added.total(),
        boundaries_crossed: jumps,
        added,
        summaries_superseded: superseded,
        records: out.len() as i64,
        compaction_rejoins: rejoined,
    };
    Ok((out, report))
}


/// `_line_spans` — sorted lines as compact ranges ('3, 7-9, 12'); the whole min-max span past `cap` ranges.
pub fn line_spans(lines: &[i64], cap: usize) -> String {
    let mut ordered: Vec<i64> = lines.to_vec();
    ordered.sort_unstable();
    ordered.dedup();
    let mut spans: Vec<(i64, i64)> = Vec::new();
    let mut start: Option<i64> = None;
    let mut prev = 0i64;
    for n in &ordered {
        match start {
            None => {
                start = Some(*n);
                prev = *n;
            }
            Some(_) if *n == prev + 1 => prev = *n,
            Some(s) => {
                spans.push((s, prev));
                start = Some(*n);
                prev = *n;
            }
        }
    }
    if let Some(s) = start {
        spans.push((s, prev));
    }
    if spans.len() > cap {
        return format!("{}-{}", ordered[0], ordered[ordered.len() - 1]);
    }
    spans
        .iter()
        .map(|(a, b)| if a == b { a.to_string() } else { format!("{a}-{b}") })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `_parse_line_ranges` — '3, 7-9, 12' -> [(3,3),(7,9),(12,12)], or None when malformed.
pub fn parse_line_ranges(spec: &str) -> Result<Option<Vec<(i64, i64)>>, Error> {
    let mut out = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Ok(None);
        }
        if let Some((a_s, b_s)) = part.split_once('-') {
            let a: i64 = a_s
                .trim()
                .parse()
                .map_err(|_| refused(format!("invalid literal for int() with base 10: '{a_s}'")))?;
            let b: i64 = b_s
                .trim()
                .parse()
                .map_err(|_| refused(format!("invalid literal for int() with base 10: '{b_s}'")))?;
            if a <= 0 || b < a {
                return Ok(None);
            }
            out.push((a, b));
        } else {
            let a: i64 = part
                .parse()
                .map_err(|_| refused(format!("invalid literal for int() with base 10: '{part}'")))?;
            if a <= 0 {
                return Ok(None);
            }
            out.push((a, a));
        }
    }
    Ok(if out.is_empty() { None } else { Some(out) })
}

/// `merge_line_ranges` — sort and coalesce overlapping or adjacent intervals, without lossy widening.
pub fn merge_line_ranges(ranges: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut ordered: Vec<(i64, i64)> = ranges
        .iter()
        .copied()
        .filter(|(a, b)| *a > 0 && *b >= *a)
        .collect();
    ordered.sort_unstable();
    let Some(first) = ordered.first().copied() else { return Vec::new() };
    let mut merged = vec![first];
    for (a, b) in ordered.into_iter().skip(1) {
        let (pa, pb) = *merged.last().unwrap();
        if a <= pb + 1 {
            let last = merged.last_mut().unwrap();
            *last = (pa, pb.max(b));
        } else {
            merged.push((a, b));
        }
    }
    merged
}

/// `format_line_ranges` — coalesced intervals as '3, 7-9, 12'.
pub fn format_line_ranges(ranges: &[(i64, i64)]) -> String {
    format_ranges(ranges, ", ")
}

/// `format_compact_ranges` — coalesced intervals as '3,7-9,12'.
pub fn format_compact_ranges(ranges: &[(i64, i64)]) -> String {
    format_ranges(ranges, ",")
}

fn format_ranges(ranges: &[(i64, i64)], sep: &str) -> String {
    merge_line_ranges(ranges).iter().map(|(a, b)| if a == b { a.to_string() } else { format!("{a}-{b}") }).collect::<Vec<_>>().join(sep)
}

/// `compact_pointer_text` — compact aliased pointer text.
pub fn compact_pointer_text(alias: &str, ranges: &[(i64, i64)]) -> String {
    format!("{MARK}{alias}:L{}]", format_compact_ranges(ranges))
}

/// `compact_reply_pointer_text` — compact aliased trimmed-reply pointer.
pub fn compact_reply_pointer_text(alias: &str, line: i64) -> String {
    format!("{MARK}reply {alias}:L{line}]")
}

/// `grouped_pointer_text` — canonical grouped pointer text: compact alias form when `alias` is set, else full-session.
pub fn grouped_pointer_text(source: &str, ranges: &[(i64, i64)], count: i64, alias: Option<&str>) -> String {
    if let Some(a) = alias {
        return compact_pointer_text(a, ranges);
    }
    format!("{MARK}{count} pointers; source lines {} of {source}]", format_line_ranges(ranges))
}

/// One entry of a grouped pointer ('source', ranges, alias).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointerEntry {
    pub source: String,
    pub ranges: Vec<(i64, i64)>,
    pub alias: Option<String>,
}

/// `grouped_multi_pointer_text` — canonical multi-session grouped pointer text.
pub fn grouped_multi_pointer_text(entries: &[PointerEntry], count: i64) -> String {
    if !entries.is_empty() && entries.iter().all(|e| e.alias.is_some()) {
        let body = entries
            .iter()
            .map(|e| format!("{}:L{}", e.alias.as_deref().unwrap_or(""), format_compact_ranges(&e.ranges)))
            .collect::<Vec<_>>()
            .join("; ");
        return format!("{MARK}{body}]");
    }
    let parts = entries
        .iter()
        .map(|e| format!("source lines {} of {}", format_line_ranges(&e.ranges), e.source))
        .collect::<Vec<_>>()
        .join("; ");
    format!("{MARK}{count} pointers; {parts}]")
}

/// A parsed fold pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPointer {
    pub source: String,
    pub ranges: Vec<(i64, i64)>,
    pub entries: Vec<(String, Vec<(i64, i64)>)>,
    pub count: i64,
    pub text: String,
}

/// `_aliases` lookup as a closure: `{alias: session_id}`.
pub type AliasMap = HashMap<String, String>;

fn alias_token_ok(s: &str) -> bool {
    // ^\$S[1-9]\d*$
    let Some(rest) = s.strip_prefix("$S") else { return false };
    let b = rest.as_bytes();
    if b.is_empty() || !b[0].is_ascii_digit() || b[0] == b'0' {
        return false;
    }
    b.iter().all(u8::is_ascii_digit)
}

// A hand-rolled matcher for `^(\$S[1-9]\d*):L(\d+(?:-\d+)?(?:,\s*\d+(?:-\d+)?)*)$` and its segment twin.
fn match_alias_pointer(s: &str) -> Option<(String, String)> {
    let (tok, rest) = s.split_once(":L")?;
    if !alias_token_ok(tok) {
        return None;
    }
    if !ranges_token_ok(rest) {
        return None;
    }
    Some((tok.to_owned(), rest.to_owned()))
}

/// `^\[folded\s+(\$S[1-9]\d*):L(ranges)\]$` — the standalone single-session aliased pointer.
fn match_bracket_alias_pointer(s: &str) -> Option<(String, String)> {
    let inner = s.strip_prefix(MARK)?.strip_suffix(']')?;
    // `\s+` between the mark and the token: MARK already ends in a space, so an extra space may follow or not.
    let inner = inner.trim_start();
    match_alias_pointer(inner)
}

fn ranges_token_ok(s: &str) -> bool {
    // \d+(?:-\d+)?(?:,\s*\d+(?:-\d+)?)*
    let mut first = true;
    for part in s.split(',') {
        let part = part.trim_start();
        if !first && part.is_empty() {
            return false;
        }
        first = false;
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (a, Some(b)),
            None => (part, None),
        };
        if a.is_empty() || !a.bytes().all(|c| c.is_ascii_digit()) {
            return false;
        }
        if let Some(b) = b {
            if b.is_empty() || !b.bytes().all(|c| c.is_ascii_digit()) {
                return false;
            }
        }
    }
    true
}

/// A source id used by a pointer: an 8-hex stub or a full UUID. Used by the source regex.
fn source_uuid_ok(s: &str) -> bool {
    let b = s.as_bytes();
    match b.len() {
        8 => b.iter().all(u8::is_ascii_hexdigit),
        36 => {
            b.iter().enumerate().all(|(i, c)| match i {
                8 | 13 | 18 | 23 => *c == b'-',
                _ => c.is_ascii_hexdigit(),
            })
        }
        _ => false,
    }
}

/// Search `\bsource lines?\s+(ranges)\s+of\s+(uuid8|uuid36)\b` in `text`, returning (ranges-spec, source).
fn search_pointer_source(text: &str) -> Option<(String, String)> {
    let bytes = text.as_bytes();
    let mut i = 0;
    let needle = "source line";
    while let Some(at) = text[i..].find(needle) {
        let pos = i + at;
        let before_ok = pos == 0 || !is_word_byte(bytes[pos - 1]);
        let mut p = pos + needle.len();
        // "s?" plural
        if text[p..].starts_with('s') {
            p += 1;
        }
        if !before_ok || !text[p..].starts_with(char::is_whitespace) {
            i = pos + needle.len();
            continue;
        }
        let mut q = p;
        while q < bytes.len() && bytes[q].is_ascii_whitespace() {
            q += 1;
        }
        // \d+(?:-\d+)?(?:\s*,\s*\d+(?:-\d+)?)*
        let rstart = q;
        let Some(rend) = consume_ranges_list(text, q) else {
            i = pos + needle.len();
            continue;
        };
        let ranges_spec = text[rstart..rend].to_owned();
        let mut r = rend;
        while r < bytes.len() && bytes[r].is_ascii_whitespace() {
            r += 1;
        }
        if !text[r..].starts_with("of") {
            i = pos + needle.len();
            continue;
        }
        r += 2;
        if r >= bytes.len() || !bytes[r].is_ascii_whitespace() {
            i = pos + needle.len();
            continue;
        }
        while r < bytes.len() && bytes[r].is_ascii_whitespace() {
            r += 1;
        }
        let sstart = r;
        let mut send = r;
        while send < bytes.len() && (bytes[send].is_ascii_hexdigit() || bytes[send] == b'-') {
            send += 1;
        }
        let source = &text[sstart..send];
        if source_uuid_ok(source) {
            return Some((ranges_spec, source.to_owned()));
        }
        i = pos + needle.len();
    }
    None
}

fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// Consume `\d+(?:-\d+)?(?:\s*,\s*\d+(?:-\d+)?)*` at `start`; return the end index or None.
fn consume_ranges_list(text: &str, start: usize) -> Option<usize> {
    let b = text.as_bytes();
    let mut i = start;
    loop {
        let seg_start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == seg_start {
            return None;
        }
        if i < b.len() && b[i] == b'-' {
            i += 1;
            let dash_end = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i == dash_end {
                return None;
            }
        }
        // optional ", <digits>"
        let mut j = i;
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        if j < b.len() && b[j] == b',' {
            let mut k = j + 1;
            while k < b.len() && b[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < b.len() && b[k].is_ascii_digit() {
                i = k;
                continue;
            }
        }
        return Some(i);
    }
}

/// `parse_alias_legend` — extract `{alias: session_id}` from fold notice legend lines (newest wins).
pub fn parse_alias_legend(records: &[Value]) -> AliasMap {
    let mut mapping = AliasMap::new();
    for d in records {
        if !is_obj(d) || !is_kept_note(d) {
            continue;
        }
        let Some(Value::String(c)) = content(d) else { continue };
        if !c.contains("Fold pointer aliases:") {
            continue;
        }
        for line in c.split('\n') {
            if !line.contains("Fold pointer aliases:") {
                continue;
            }
            for (alias, sid) in find_alias_legend(line) {
                mapping.insert(alias, sid);
            }
        }
    }
    mapping
}

/// `_ALIAS_LEGEND_RE` — `(\$S[1-9]\d*)=(uuid36|uuid8)\b`, findAll.
fn find_alias_legend(line: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let b = line.as_bytes();
    let mut i = 0;
    while i + 3 <= b.len() {
        if b[i] == b'$' && b[i + 1] == b'S' {
            let start = i;
            let mut p = i + 2;
            if p < b.len() && b[p].is_ascii_digit() && b[p] != b'0' {
                p += 1;
                while p < b.len() && b[p].is_ascii_digit() {
                    p += 1;
                }
                if p < b.len() && b[p] == b'=' {
                    let alias = line[start..p].to_owned();
                    let sid_start = p + 1;
                    let mut q = sid_start;
                    while q < b.len() && (b[q].is_ascii_hexdigit() || b[q] == b'-') {
                        q += 1;
                    }
                    let sid = &line[sid_start..q];
                    if source_uuid_ok(sid) {
                        out.push((alias, sid.to_owned()));
                        i = q;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    out
}

/// `parse_pointer_marker` — parse a standalone single-line fold pointer record, or None.
pub fn parse_pointer_marker(d: &Value, aliases: Option<&AliasMap>) -> Option<ParsedPointer> {
    if !is_obj(d) || get_str(d, "type") != Some("user") {
        return None;
    }
    if is_human(d)
        || is_midturn(d)
        || is_kept_note(d)
        || goal_evidence(d)
        || truthy(get(d, "isCompactSummary").unwrap_or(&Value::Null))
    {
        return None;
    }
    let Some(Value::String(c)) = content(d) else { return None };
    let stripped = c.trim();
    if stripped.contains('\n') || !(stripped.starts_with(MARK) && stripped.ends_with(']')) {
        return None;
    }
    if let Some(grp) = get(d, POINTER_GROUP_KEY) {
        if is_obj(grp) {
            // multi-session: sources list
            if let Some(Value::Array(sources)) = get(grp, "sources") {
                if !sources.is_empty() {
                    let mut entries: Vec<(String, Vec<(i64, i64)>)> = Vec::new();
                    let mut ok = true;
                    for item in sources {
                        let Some(src) = get_str(item, "source").filter(|s| !s.is_empty()) else {
                            ok = false;
                            break;
                        };
                        let Some(Value::Array(ranges)) = get(item, "ranges") else {
                            ok = false;
                            break;
                        };
                        let parsed = parse_range_pairs(ranges);
                        if parsed.is_empty() {
                            ok = false;
                            break;
                        }
                        entries.push((src.to_owned(), merge_line_ranges(&parsed)));
                    }
                    if ok && !entries.is_empty() {
                        let count = grp
                            .get("count")
                            .and_then(as_int)
                            .unwrap_or(entries.len() as i64)
                            .max(entries.len() as i64);
                        return Some(ParsedPointer {
                            source: entries[0].0.clone(),
                            ranges: entries[0].1.clone(),
                            entries,
                            count,
                            text: stripped.to_owned(),
                        });
                    }
                }
            }
            if get_str(grp, "source").is_some() {
                if let Some(Value::Array(ranges_v)) = get(grp, "ranges") {
                    let parsed = parse_range_pairs(ranges_v);
                    if !parsed.is_empty() {
                        let merged = merge_line_ranges(&parsed);
                        let src = get_str(grp, "source").unwrap().to_owned();
                        let count = grp.get("count").and_then(as_int).unwrap_or(1).max(1);
                        return Some(ParsedPointer {
                            source: src.clone(),
                            ranges: merged.clone(),
                            entries: vec![(src, merged)],
                            count,
                            text: stripped.to_owned(),
                        });
                    }
                }
            }
        }
    }
    if let Some(rng) = get(d, FOLD_RANGE_KEY) {
        if is_obj(rng) {
            if let (Some(src), Some(start), Some(end)) = (
                get_str(rng, "source"),
                rng.get("start").and_then(as_int),
                rng.get("end").and_then(as_int),
            ) {
                if start > 0 && start <= end {
                    let rngs = vec![(start, end)];
                    return Some(ParsedPointer {
                        source: src.to_owned(),
                        ranges: rngs.clone(),
                        entries: vec![(src.to_owned(), rngs)],
                        count: 1,
                        text: stripped.to_owned(),
                    });
                }
            }
        }
    }
    if let Some((alias_tok, ranges_spec)) = match_bracket_alias_pointer(stripped) {
        if let Ok(Some(ranges)) = parse_line_ranges(&ranges_spec) {
            let source = aliases.and_then(|a| a.get(&alias_tok)).cloned();
            if let Some(source) = source {
                let merged = merge_line_ranges(&ranges);
                return Some(ParsedPointer {
                    source: source.clone(),
                    ranges: merged.clone(),
                    entries: vec![(source, merged)],
                    count: 1,
                    text: stripped.to_owned(),
                });
            }
        }
    }
    let inner = stripped[MARK.len()..stripped.len() - 1].trim();
    if inner.contains(';') {
        let segs: Vec<&str> = inner.split(';').map(str::trim).collect();
        let mut entries: Vec<(String, Vec<(i64, i64)>)> = Vec::new();
        let mut ok = true;
        for seg in &segs {
            let Some((alias_tok, ranges_spec)) = match_alias_pointer(seg) else {
                ok = false;
                break;
            };
            let ranges = match parse_line_ranges(&ranges_spec) {
                Ok(Some(r)) => r,
                _ => {
                    ok = false;
                    break;
                }
            };
            let Some(source) = aliases.and_then(|a| a.get(&alias_tok)).cloned() else {
                ok = false;
                break;
            };
            entries.push((source, merge_line_ranges(&ranges)));
        }
        if ok && entries.len() >= 2 {
            return Some(ParsedPointer {
                source: entries[0].0.clone(),
                ranges: entries[0].1.clone(),
                count: entries.len() as i64,
                entries,
                text: stripped.to_owned(),
            });
        }
    }
    let (ranges_spec, source) = search_pointer_source(stripped)?;
    let ranges = parse_line_ranges(&ranges_spec).ok().flatten()?;
    let merged = merge_line_ranges(&ranges);
    Some(ParsedPointer {
        source: source.clone(),
        ranges: merged.clone(),
        entries: vec![(source, merged)],
        count: 1,
        text: stripped.to_owned(),
    })
}

/// Parse `[[a,b], ...]` line pairs, keeping only well-formed positive ones (`int(r[0]) > 0 and int(r[1]) >= int(r[0])`).
fn parse_range_pairs(ranges: &[Value]) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    for r in ranges {
        if let Some(arr) = r.as_array() {
            if arr.len() == 2 {
                if let (Some(a), Some(b)) = (arr[0].as_i64(), arr[1].as_i64()) {
                    if a > 0 && b >= a {
                        out.push((a, b));
                    }
                }
            }
        }
    }
    out
}

/// `as_int` — Python `int(v)` for a JSON integer (or a whole float); `None` for a bool (which Python's `type() is int`
/// rejects where the fixture does). A bool is excluded to match `type(...) is int`.
fn as_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}


/// `recipe_of` — the selection's recipe, or None; an unknown recipe is a refusal.
pub fn recipe_of(selection: Option<&Value>) -> Result<Option<String>, Error> {
    let name = selection.and_then(|s| get(s, "recipe"));
    match name {
        None => Ok(None),
        Some(Value::String(s)) if RECIPES.contains(&s.as_str()) => Ok(Some(s.clone())),
        Some(other) => {
            let shown = match other {
                Value::String(s) => format!("'{s}'"),
                v => format!("{v}"),
            };
            Err(refused(format!("unknown fold recipe {shown}; available: {}", RECIPES.join(", "))))
        }
    }
}

/// `topic_of` — the selection's topic; only the expert recipe takes one, and it requires one.
pub fn topic_of(selection: Option<&Value>) -> Result<Option<String>, Error> {
    let sel = selection.unwrap_or(&Value::Null);
    let recipe = recipe_of(selection)?;
    let topic = get(sel, "topic");
    if recipe.as_deref() == Some("expert") {
        match topic {
            Some(Value::String(s)) if !s.trim().is_empty() => return Ok(Some(s.trim().to_owned())),
            _ => return Err(refused("expert recipe requires a non-empty --topic")),
        }
    }
    if topic.map(|t| !t.is_null()).unwrap_or(false) {
        return Err(refused("--topic is only valid with --recipe expert"));
    }
    Ok(None)
}


/// `opening` — the kept head of a journal report: through the end of FOR THE NEXT STEP, else its opening block (at most 40 lines).
pub fn opening(text: &str, numbered: bool) -> (String, usize, bool) {
    let lines: Vec<&str> = text.split('\n').collect();
    let plain: Vec<String> = lines
        .iter()
        .map(|x| if numbered { strip_numbered_prefix(x) } else { (*x).to_owned() })
        .collect();
    if let Some(f) = plain.iter().position(|x| is_next_step(x.trim())) {
        let e = (f + 1..plain.len())
            .find(|&k| {
                let s = plain[k].trim();
                s.starts_with('#') && (s.starts_with("# ") || s.starts_with("## ") || s == "#" || s.starts_with("###"))
                    || s.starts_with("---")
                    || heading1_or_2(s)
                    || is_dash_rule(s)
            })
            .unwrap_or(plain.len());
        return (lines[..e].join("\n"), e, true);
    }
    let e0 = (1..plain.len())
        .find(|&k| is_h2(plain[k].trim()))
        .unwrap_or(plain.len().min(40));
    let e = e0.min(40);
    (lines[..e].join("\n"), e, false)
}

/// `NUMBERED.sub("", x, count=1)` — drop one leading `^\s*\d+\t`.
fn strip_numbered_prefix(s: &str) -> String {
    let t = s.trim_start();
    let n_ws = s.len() - t.len();
    let digits: usize = t.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 && t.as_bytes().get(digits) == Some(&b'\t') {
        return t[digits + 1..].to_owned();
    }
    format!("{}{}", &s[..n_ws], t)
}

/// `NEXT_STEP.match(x.strip())` — `#+\s*FOR THE NEXT STEP`, case-insensitive, at the start.
fn is_next_step(s: &str) -> bool {
    let hashes = s.bytes().take_while(|c| *c == b'#').count();
    if hashes == 0 {
        return false;
    }
    let rest = s[hashes..].trim_start();
    rest.get(.."FOR THE NEXT STEP".len())
        .is_some_and(|head| head.eq_ignore_ascii_case("FOR THE NEXT STEP"))
}

/// `re.match(r"(#{1,2}\s|---\s*$)", plain[k].strip())` — a '#'-heading or a `---` rule at the start.
fn heading1_or_2(s: &str) -> bool {
    let hashes = s.bytes().take_while(|c| *c == b'#').count();
    if (1..=2).contains(&hashes) {
        return s.as_bytes().get(hashes).map(|c| c.is_ascii_whitespace()).unwrap_or(false);
    }
    false
}

fn is_dash_rule(s: &str) -> bool {
    s.starts_with("---") && s[3..].chars().all(char::is_whitespace)
}

/// `re.match(r"##\s", plain[k].strip())` — a level-2 heading.
fn is_h2(s: &str) -> bool {
    s.starts_with("##") && s.as_bytes().get(2).map(|c| c.is_ascii_whitespace()).unwrap_or(false)
}


pub fn is_marker_opt(text: Option<&str>) -> Option<bool> {
    text.map(is_marker)
}


/// `_epoch_ms` — a timestamp's epoch milliseconds, or 0.
pub fn epoch_ms(value: Option<&str>) -> i64 {
    let Some(v) = value else { return 0 };
    let Some(stamp) = parse_aware_timestamp(v) else { return 0 };
    (stamp * 1000.0) as i64
}

/// `_aware_timestamp` — seconds since the epoch of an ISO timestamp, only when it carries a zone.
pub fn parse_aware_timestamp(value: &str) -> Option<f64> {
    parse_iso8601(value)
}

/// Parse `YYYY-MM-DDTHH:MM:SS[.fff][Z|±HH:MM]` to epoch seconds; `None` when it carries no zone (Python's `_aware_timestamp`).
pub fn parse_iso8601(value: &str) -> Option<f64> {
    let s = value.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let num = |a: usize, b: usize| -> Option<i64> {
        let part = s.get(a..b)?;
        if part.bytes().all(|c| c.is_ascii_digit()) && !part.is_empty() {
            part.parse::<i64>().ok()
        } else {
            None
        }
    };
    let year = num(0, 4)?;
    if bytes.get(4) != Some(&b'-') {
        return None;
    }
    let month = num(5, 7)?;
    if bytes.get(7) != Some(&b'-') {
        return None;
    }
    let day = num(8, 10)?;
    if !matches!(bytes.get(10), Some(b'T') | Some(b't') | Some(b' ')) {
        return None;
    }
    let hour = num(11, 13)?;
    if bytes.get(13) != Some(&b':') {
        return None;
    }
    let minute = num(14, 16)?;
    if bytes.get(16) != Some(&b':') {
        return None;
    }
    let second = num(17, 19)?;
    let mut i = 19;
    let mut frac = 0.0;
    if bytes.get(i) == Some(&b'.') {
        let start = i + 1;
        let mut j = start;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j > start {
            let digits = &s[start..j];
            frac = format!("0.{digits}").parse::<f64>().ok()?;
        }
        i = j;
    }
    let offset_secs: i64 = if i >= bytes.len() {
        return None; // no zone: not aware
    } else if matches!(bytes[i], b'Z' | b'z') {
        i += 1;
        0
    } else if matches!(bytes[i], b'+' | b'-') {
        let sign = if bytes[i] == b'-' { -1 } else { 1 };
        i += 1;
        let oh = num_at(s, i, 2)?;
        i += 2;
        let om = if bytes.get(i) == Some(&b':') {
            i += 1;
            let m = num_at(s, i, 2)?;
            i += 2;
            m
        } else {
            0
        };
        sign * (oh * 3600 + om * 60)
    } else {
        return None;
    };
    if i != bytes.len() {
        return None;
    }
    let days = fleetd_infra::time::days_from_civil(year, month, day);
    let secs = days * 86400 + hour * 3600 + minute * 60 + second - offset_secs;
    Some(secs as f64 + frac)
}

fn num_at(s: &str, at: usize, len: usize) -> Option<i64> {
    let part = s.get(at..at + len)?;
    if part.bytes().all(|c| c.is_ascii_digit()) && part.len() == len {
        part.parse().ok()
    } else {
        None
    }
}

/// `datetime.fromtimestamp(t, timezone.utc).isoformat(timespec="seconds")` — `YYYY-MM-DDTHH:MM:SS+00:00`.
pub fn iso_utc_seconds(epoch: f64) -> String {
    let secs = epoch.floor() as i64;
    let rem = secs.rem_euclid(86400);
    let (y, m, d) = fleetd_infra::time::civil_from_days(secs.div_euclid(86400));
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}+00:00", rem / 3600, (rem % 3600) / 60, rem % 60)
}


/// `_without_cancelled_crons` — drop a CronCreate, its carry entries, its fires and wakes when a later CronDelete on this chain cancelled that generation.
pub fn without_cancelled_crons_owned(hist: Vec<(i64, Value)>) -> (Vec<(i64, Value)>, i64) {
    let deletes = hist.iter().any(|(_, d)| match content(d) {
        Some(Value::Array(a)) if get_str(d, "type").is_some() => {
            a.iter().any(|b| get_str(b, "type") == Some("tool_use") && get_str(b, "name") == Some("CronDelete"))
        }
        _ => false,
    });
    if !deletes {
        return (hist, 0);
    }
    without_cancelled_crons(&hist)
}

pub fn without_cancelled_crons(hist: &[(i64, Value)]) -> (Vec<(i64, Value)>, i64) {
    let content_list = |d: &Value| -> Vec<Value> {
        match content(d) {
            Some(Value::Array(a)) if get_str(d, "type").is_some() => a.clone(),
            _ => Vec::new(),
        }
    };
    let mut delete_jobs: Vec<String> = Vec::new();
    let mut create_tids: HashSet<String> = HashSet::new();
    for (_, d) in hist {
        for b in content_list(d) {
            if get_str(&b, "type") != Some("tool_use") {
                continue;
            }
            match get_str(&b, "name") {
                Some("CronDelete") => {
                    if let Some(job) = get(&b, "input").and_then(|i| get_str(i, "id")) {
                        delete_jobs.push(job.to_owned());
                    }
                }
                Some("CronCreate") => {
                    if let Some(id) = get_str(&b, "id") {
                        create_tids.insert(id.to_owned());
                    }
                }
                _ => {}
            }
        }
    }
    if delete_jobs.is_empty() {
        return (hist.to_vec(), 0);
    }
    let known: HashSet<String> = delete_jobs.iter().cloned().collect();
    let mut tid_job: HashMap<String, String> = HashMap::new();
    for (_, d) in hist {
        let blocks: Vec<Value> = match content(d) {
            Some(Value::Array(a)) => a
                .iter()
                .filter(|b| {
                    get_str(b, "type") == Some("tool_result")
                        && get_str(b, "tool_use_id").map(|id| create_tids.contains(id)).unwrap_or(false)
                })
                .cloned()
                .collect(),
            _ => Vec::new(),
        };
        if blocks.is_empty() {
            continue;
        }
        let explicit = get(d, "toolUseResult")
            .and_then(|t| get_str(t, "id"))
            .map(str::to_owned);
        for b in &blocks {
            if let Some(explicit) = &explicit {
                if blocks.len() == 1 {
                    if let Some(tid) = get_str(b, "tool_use_id") {
                        tid_job.insert(tid.to_owned(), explicit.clone());
                    }
                    continue;
                }
            }
            let body = block_text(get(b, "content").unwrap_or(&Value::Null));
            let hits: Vec<&String> = known.iter().filter(|job| job_named(job, &body)).collect();
            if hits.len() == 1 {
                if let Some(tid) = get_str(b, "tool_use_id") {
                    tid_job.insert(tid.to_owned(), hits[0].clone());
                }
            }
        }
    }
    // events: (index, job, kind, payload)
    #[derive(Clone)]
    enum Ev {
        Create(String),
        Delete,
        Fire,
        Carry(usize),
    }
    let mut events: Vec<(usize, String, Ev)> = Vec::new();
    for (i, (_, d)) in hist.iter().enumerate() {
        for b in content_list(d) {
            if get_str(&b, "type") != Some("tool_use") {
                continue;
            }
            if get_str(&b, "name") == Some("CronCreate") {
                if let Some(id) = get_str(&b, "id") {
                    if let Some(job) = tid_job.get(id) {
                        events.push((i, job.clone(), Ev::Create(id.to_owned())));
                    }
                }
            } else if get_str(&b, "name") == Some("CronDelete") {
                if let Some(job) = get(&b, "input").and_then(|i| get_str(i, "id")) {
                    events.push((i, job.to_owned(), Ev::Delete));
                }
            }
        }
        if get_str(d, "type") == Some("system") && get_str(d, "subtype") == Some("scheduled_task_fire") {
            if let Some(tid) = get_str(d, "taskId") {
                events.push((i, tid.to_owned(), Ev::Fire));
            }
        } else if get_str(d, "type") == Some("user") && get_str(d, "turnOrigin") == Some("scheduled") {
            if let Some(tid) = get_str(d, "scheduledTaskId") {
                events.push((i, tid.to_owned(), Ev::Fire));
            }
        } else if get_str(d, "type") == Some("attachment") {
            let att = get(d, "attachment").cloned().unwrap_or(Value::Null);
            if get_str(&att, "type") == Some("session_cron_carry") {
                if let Some(Value::Array(tasks)) = get(&att, "tasks") {
                    for (ti, task) in tasks.iter().enumerate() {
                        if let Some(id) = get_str(task, "id").filter(|s| !s.is_empty()) {
                            events.push((i, id.to_owned(), Ev::Carry(ti)));
                        }
                    }
                }
            }
        }
    }
    #[derive(Default)]
    struct State {
        tids: Vec<String>,
        fires: Vec<usize>,
        carries: Vec<(usize, usize)>,
    }
    let mut state: HashMap<String, State> = HashMap::new();
    let mut cancelled_tids: HashSet<String> = HashSet::new();
    let mut cancelled_at: HashSet<usize> = HashSet::new();
    let mut cancelled_carries: HashMap<usize, HashSet<usize>> = HashMap::new();
    for (i, job, kind) in events {
        let st = state.entry(job).or_default();
        match kind {
            Ev::Create(tid) => st.tids.push(tid),
            Ev::Fire => st.fires.push(i),
            Ev::Carry(ti) => st.carries.push((i, ti)),
            Ev::Delete => {
                cancelled_tids.extend(st.tids.drain(..));
                cancelled_at.extend(st.fires.drain(..));
                for (ci, ti) in st.carries.drain(..) {
                    cancelled_carries.entry(ci).or_default().insert(ti);
                }
            }
        }
    }
    if cancelled_tids.is_empty() && cancelled_at.is_empty() && cancelled_carries.is_empty() {
        return (hist.to_vec(), 0);
    }
    let mut out: Vec<(i64, Value)> = Vec::new();
    let mut chars = 0i64;
    for (i, (line, d)) in hist.iter().enumerate() {
        if cancelled_at.contains(&i) {
            chars += py_json_len_spaced(d) as i64;
            continue;
        }
        if let Some(drop_idx) = cancelled_carries.get(&i) {
            let att = get(d, "attachment").cloned().unwrap_or(Value::Null);
            chars += py_json_len_spaced(d) as i64;
            let tasks: Vec<Value> = get(&att, "tasks")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .enumerate()
                        .filter(|(ti, _)| !drop_idx.contains(ti))
                        .map(|(_, t)| t.clone())
                        .collect()
                })
                .unwrap_or_default();
            if tasks.is_empty() {
                continue;
            }
            let mut nxt = d.clone();
            if let Some(o) = nxt.as_object_mut() {
                if let Some(a) = o.get_mut("attachment").and_then(|a| a.as_object_mut()) {
                    a.insert("tasks".to_owned(), Value::Array(tasks));
                }
            }
            chars -= py_json_len_spaced(&nxt) as i64;
            out.push((*line, nxt));
            continue;
        }
        let c = content(d);
        if cancelled_tids.is_empty() || !c.map(Value::is_array).unwrap_or(false) {
            out.push((*line, d.clone()));
            continue;
        }
        let blocks = c.unwrap().as_array().unwrap();
        let kept: Vec<Value> = blocks
            .iter()
            .filter(|b| {
                !((get_str(b, "type") == Some("tool_use")
                    && get_str(b, "id").map(|id| cancelled_tids.contains(id)).unwrap_or(false))
                    || (get_str(b, "type") == Some("tool_result")
                        && get_str(b, "tool_use_id").map(|id| cancelled_tids.contains(id)).unwrap_or(false)))
            })
            .cloned()
            .collect();
        if kept.len() == blocks.len() {
            out.push((*line, d.clone()));
            continue;
        }
        chars += py_json_len_spaced(d) as i64;
        if kept.is_empty() {
            continue;
        }
        let mut nxt = d.clone();
        if let Some(o) = nxt.as_object_mut() {
            if let Some(msg) = o.get_mut("message").and_then(|m| m.as_object_mut()) {
                msg.insert("content".to_owned(), Value::Array(kept));
            }
            if let Some(w) = o.get_mut("wireToolInputs").and_then(|w| w.as_object_mut()) {
                for tid in &cancelled_tids {
                    w.remove(tid);
                }
            }
        }
        chars -= py_json_len_spaced(&nxt) as i64;
        out.push((*line, nxt));
    }
    (out, chars)
}

/// `_job_named` — a job id as a whole word inside `text`.
fn job_named(job: &str, text: &str) -> bool {
    let bytes = text.as_bytes();
    let jb = job.as_bytes();
    if jb.is_empty() {
        return false;
    }
    let mut i = 0;
    while i + jb.len() <= bytes.len() {
        if &bytes[i..i + jb.len()] == jb {
            let before_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let after = i + jb.len();
            let after_ok = after >= bytes.len() || !bytes[after].is_ascii_alphanumeric();
            if before_ok && after_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// One pending one-shot.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingOneshot {
    pub id: String,
    pub cron: String,
    pub prompt: String,
    pub created_at: i64,
    pub next: Option<i64>,
    /// The hist index of the create record.
    pub at: usize,
}

impl PendingOneshot {
    /// The `session_cron_carry` task dict this one-shot is carried as: `{id, cron, prompt, createdAt, recurring:false}`, dropping `_next` and `at`.
    pub fn as_carry_value(&self) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("id".into(), Value::String(self.id.clone()));
        m.insert("cron".into(), Value::String(self.cron.clone()));
        m.insert("prompt".into(), Value::String(self.prompt.clone()));
        m.insert("createdAt".into(), Value::from(self.created_at));
        m.insert("recurring".into(), Value::Bool(false));
        Value::Object(m)
    }
}

/// `_pending_oneshots` — the one-shot session crons still owed on this chain.
pub fn pending_oneshots(hist: &[(i64, Value)]) -> Vec<PendingOneshot> {
    let mut creates: HashMap<String, (usize, Value)> = HashMap::new();
    let mut jobs: Vec<(String, PendingOneshot, Option<i64>)> = Vec::new();
    let mut jobs_seen: HashSet<String> = HashSet::new();
    let mut events: Vec<(usize, String, &'static str)> = Vec::new();
    let mut by_tid: HashMap<String, usize> = HashMap::new();
    for (i, (_, d)) in hist.iter().enumerate() {
        if let Some(Value::Array(c)) = content(d) {
            for b in c {
                if get_str(b, "type") == Some("tool_use") && get_str(b, "name") == Some("CronCreate") {
                    if let Some(id) = get_str(b, "id") {
                        creates.insert(id.to_owned(), (i, get(b, "input").cloned().unwrap_or(Value::Null)));
                    }
                } else if get_str(b, "type") == Some("tool_use") && get_str(b, "name") == Some("CronDelete") {
                    if let Some(jid) = get(b, "input").and_then(|inp| get_str(inp, "id")) {
                        events.push((i, jid.to_owned(), "delete"));
                    }
                } else if get_str(b, "type") == Some("tool_result") {
                    if let Some(tid) = get_str(b, "tool_use_id") {
                        if let Some((ci, inp)) = creates.get(tid) {
                            if by_tid.contains_key(tid) {
                                continue;
                            }
                            let tur = get(d, "toolUseResult").cloned().unwrap_or(Value::Null);
                            let job = get_str(&tur, "id").filter(|s| !s.is_empty()).map(str::to_owned).or_else(|| {
                                scheduled_job_id(&text_of(get(b, "content").unwrap_or(&Value::Null)))
                            });
                            let schedule = get_str(&tur, "humanSchedule")
                                .map(str::to_owned)
                                .or_else(|| inp.get("cron").and_then(Value::as_str).map(str::to_owned));
                            let recurring = get(&tur, "recurring").cloned().or_else(|| inp.get("recurring").cloned());
                            let recurring_false = matches!(recurring, Some(Value::Bool(false)));
                            let (Some(job), Some(schedule)) = (job, schedule) else { continue };
                            if !recurring_false {
                                continue;
                            }
                            let created_at = {
                                let a = epoch_ms(get_str(d, "timestamp"));
                                if a != 0 { a } else { epoch_ms(hist[*ci].1.get("timestamp").and_then(Value::as_str)) }
                            };
                            let next = get(&tur, "nextFireAt").and_then(|v| v.as_i64());
                            by_tid.insert(tid.to_owned(), jobs.len());
                            jobs.push((
                                tid.to_owned(),
                                PendingOneshot {
                                    id: job,
                                    cron: schedule,
                                    prompt: inp.get("prompt").and_then(Value::as_str).unwrap_or("").to_owned(),
                                    created_at,
                                    next,
                                    at: *ci,
                                },
                                Some(*ci as i64),
                            ));
                            let _ = jobs_seen.insert(tid.to_owned());
                        }
                    }
                }
            }
        }
        if get_str(d, "type") == Some("system") && get_str(d, "subtype") == Some("scheduled_task_fire") {
            if let Some(tid) = get_str(d, "taskId") {
                events.push((i, tid.to_owned(), "fire"));
            }
        } else if get_str(d, "type") == Some("user") && get_str(d, "turnOrigin") == Some("scheduled") {
            if let Some(tid) = get_str(d, "scheduledTaskId") {
                events.push((i, tid.to_owned(), "fire"));
            }
        }
    }
    let mut ordered: Vec<&PendingOneshot> = jobs.iter().map(|(_, t, _)| t).collect();
    ordered.sort_by_key(|t| t.at);
    let mut out = Vec::new();
    for task in ordered {
        let later: Vec<&str> = events
            .iter()
            .filter(|(i, jid, _)| *jid == task.id && *i > task.at)
            .map(|(_, _, kind)| *kind)
            .collect();
        if later.contains(&"delete") || later.contains(&"fire") {
            continue;
        }
        out.push(task.clone());
    }
    out
}

/// The job id out of a scheduled-task result's text: `(?:Scheduled (?:one-shot|recurring) task|Created job)\s+([0-9A-Za-z_-]+)`.
fn scheduled_job_id(text: &str) -> Option<String> {
    for head in ["Scheduled one-shot task", "Scheduled recurring task", "Created job"] {
        if let Some(at) = text.find(head) {
            let mut i = at + head.len();
            let b = text.as_bytes();
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'-') {
                i += 1;
            }
            if i > start {
                return Some(text[start..i].to_owned());
            }
        }
    }
    None
}

/// One session timer a Claude Code session holds armed: the CronCreate input that arms it again (`cron`, `prompt` and
/// `recurring`, verbatim) and its job id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArmedTimer {
    pub id: String,
    pub cron: String,
    pub prompt: String,
    pub recurring: bool,
}

/// The session timers (CronCreate jobs) still armed at the end of `hist`, a Claude Code transcript's records in order, for a relaunch to name (crate::duty::relaunch `stopped_timers`).
///
/// Claude Code's own `session_cron_carry` attachment, written at every compaction, after a CronCreate and at the exit,
/// lists the jobs live when it was written (`{id, cron, prompt, recurring, createdAt, maxAgeMs}`). The newest one is the
/// base; after it a CronCreate's result arms a job (its `toolUseResult.id`, else the id in its text), a CronDelete ends
/// it, and a fire (`scheduled_task_fire`, a `turnOrigin: scheduled` turn) spends a one-shot (`recurring: false`). With
/// no carry the whole of `hist` is walked. A durable job (`durable: true`) lives in the project's
/// .claude/scheduled_tasks.json and survives a restart, so it is never named; a recurring job past its `maxAgeMs` from
/// its `createdAt` (`now_ms`; 0 = never) has ended by Claude Code's own age bound and is not named either.
pub fn armed_timers(hist: &[(i64, Value)], now_ms: i64) -> Vec<ArmedTimer> {
    let number = |v: Option<&Value>| v.and_then(Value::as_f64).map_or(0, |n| n as i64);
    let carried = |d: &Value| -> Option<Vec<Value>> {
        let a = get(d, "attachment").filter(|_| get_str(d, "type") == Some("attachment"))?;
        match (get_str(a, "type"), get(a, "tasks")) {
            (Some("session_cron_carry"), Some(Value::Array(tasks))) => Some(tasks.clone()),
            _ => None,
        }
    };
    // (the timer, its createdAt ms, its maxAgeMs)
    let mut jobs: Vec<(ArmedTimer, i64, i64)> = Vec::new();
    let base = hist.iter().rposition(|(_, d)| carried(d).is_some());
    for t in base.and_then(|at| carried(&hist[at].1)).unwrap_or_default() {
        let (Some(id), Some(cron)) = (get_str(&t, "id"), get_str(&t, "cron")) else { continue };
        if get(&t, "durable") == Some(&Value::Bool(true)) {
            continue;
        }
        let timer = ArmedTimer {
            id: id.to_owned(),
            cron: cron.to_owned(),
            prompt: get_str(&t, "prompt").unwrap_or("").to_owned(),
            recurring: get(&t, "recurring") != Some(&Value::Bool(false)),
        };
        jobs.push((timer, number(get(&t, "createdAt")), number(get(&t, "maxAgeMs"))));
    }
    let mut creates: HashMap<String, Value> = HashMap::new();
    for (_, d) in &hist[base.map_or(0, |at| at + 1)..] {
        if let Some(Value::Array(c)) = content(d) {
            for b in c {
                match (get_str(b, "type"), get_str(b, "name")) {
                    (Some("tool_use"), Some("CronCreate")) => {
                        if let Some(id) = get_str(b, "id") {
                            creates.insert(id.to_owned(), get(b, "input").cloned().unwrap_or(Value::Null));
                        }
                    }
                    (Some("tool_use"), Some("CronDelete")) => {
                        if let Some(jid) = get(b, "input").and_then(|i| get_str(i, "id")) {
                            jobs.retain(|(j, _, _)| j.id != jid);
                        }
                    }
                    (Some("tool_result"), _) => {
                        let Some(inp) = get_str(b, "tool_use_id").and_then(|t| creates.remove(t)) else { continue };
                        let tur = get(d, "toolUseResult").filter(|t| is_obj(t));
                        let field = |k: &str| tur.and_then(|t| get(t, k)).or_else(|| get(&inp, k));
                        if field("durable") == Some(&Value::Bool(true)) {
                            continue;
                        }
                        let job = tur.and_then(|t| get_str(t, "id")).map(str::to_owned)
                            .or_else(|| scheduled_job_id(&text_of(get(b, "content").unwrap_or(&Value::Null))));
                        let (Some(id), Some(cron)) = (job, get_str(&inp, "cron")) else { continue };
                        jobs.retain(|(j, _, _)| j.id != id);
                        let timer = ArmedTimer {
                            id,
                            cron: cron.to_owned(),
                            prompt: get_str(&inp, "prompt").unwrap_or("").to_owned(),
                            recurring: field("recurring") != Some(&Value::Bool(false)),
                        };
                        jobs.push((timer, epoch_ms(get_str(d, "timestamp")), number(tur.and_then(|t| get(t, "maxAgeMs")))));
                    }
                    _ => {}
                }
            }
        }
        let fired = match (get_str(d, "type"), get_str(d, "subtype")) {
            (Some("system"), Some("scheduled_task_fire")) => get_str(d, "taskId"),
            (Some("user"), _) if get_str(d, "turnOrigin") == Some("scheduled") => get_str(d, "scheduledTaskId"),
            _ => None,
        };
        if let Some(fired) = fired {
            jobs.retain(|(j, _, _)| j.recurring || j.id != fired);
        }
    }
    jobs.into_iter()
        .filter(|(_, born, max_age)| *max_age <= 0 || *born <= 0 || born.saturating_add(*max_age) > now_ms)
        .map(|(t, _, _)| t)
        .collect()
}


/// One fold rung: the knobs a targeted fold tries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub keep_recent_s: i64,
    pub keep_recent_tokens: i64,
    pub collapse_after_s: i64,
    pub drop_summaries: bool,
    pub tight: bool,
}

impl Window {
    pub fn as_value(&self) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("keep_recent_s".into(), Value::from(self.keep_recent_s));
        m.insert("keep_recent_tokens".into(), Value::from(self.keep_recent_tokens));
        m.insert("collapse_after_s".into(), Value::from(self.collapse_after_s));
        m.insert("drop_summaries".into(), Value::Bool(self.drop_summaries));
        m.insert("tight".into(), Value::Bool(self.tight));
        Value::Object(m)
    }
}

/// `windows` — the knobs a targeted fold tries, in order, each keeping less than the one before, deduped.
pub fn windows(
    keep_recent_s: i64,
    keep_recent_tokens: i64,
    collapse_after_s: i64,
    drop_summaries: bool,
    tight: bool,
    recipe: Option<&str>,
) -> Vec<Window> {
    let collapse = if collapse_after_s != 0 {
        collapse_after_s.min(1800)
    } else {
        1800
    };
    let w0 = Window {
        keep_recent_s,
        keep_recent_tokens,
        collapse_after_s,
        drop_summaries,
        tight,
    };
    let w1 = Window { drop_summaries: true, ..w0.clone() };
    let w2 = Window {
        keep_recent_s: keep_recent_s / 2,
        keep_recent_tokens: keep_recent_tokens / 2,
        ..w1.clone()
    };
    let w3 = Window {
        keep_recent_s: keep_recent_s.min(300),
        keep_recent_tokens: 0,
        collapse_after_s: collapse,
        ..w1.clone()
    };
    let w4 = Window { tight: true, ..w3.clone() };
    let mut out = vec![w0, w1, w2, w3, w4];
    if matches!(recipe, Some("lean") | Some("expert")) {
        let ws: Vec<Window> = [out[0].clone(), out[2].clone(), out[3].clone()]
            .into_iter()
            .map(|w| Window {
                keep_recent_s: w.keep_recent_s,
                keep_recent_tokens: w.keep_recent_tokens,
                ..out[0].clone()
            })
            .collect();
        let mut ws = ws;
        if recipe == Some("lean") {
            let last = ws.last().cloned().unwrap();
            ws.push(Window { tight: true, ..last });
        }
        out = ws;
    }
    let mut seen: BTreeSet<(i64, i64, i64, bool, bool)> = BTreeSet::new();
    let mut kept = Vec::new();
    for w in out {
        let key = (w.keep_recent_s, w.keep_recent_tokens, w.collapse_after_s, w.drop_summaries, w.tight);
        if seen.insert(key) {
            kept.push(w);
        }
    }
    kept
}

/// `paired` — move interrupted user turns after the matching tool results.
pub fn paired(records: &[Value], made_at: &str, close: bool, uuid: &dyn Fn() -> String) -> (Vec<Value>, i64, i64) {
    let mut out: Vec<Value> = Vec::new();
    let mut pending: BTreeSet<String> = BTreeSet::new();
    let mut held: Vec<Value> = Vec::new();
    let mut moved = 0i64;
    for d in records {
        let is_user_no_results = get_str(d, "type") == Some("user") && results(d).is_empty();
        if !pending.is_empty() && (is_user_no_results || is_midturn(d)) {
            held.push(d.clone());
            moved += 1;
            continue;
        }
        out.push(d.clone());
        for u in crate::fold::uses(d) {
            pending.insert(u);
        }
        for r in results(d) {
            pending.remove(&r);
        }
        if pending.is_empty() && !held.is_empty() {
            out.append(&mut held);
        }
    }
    let closed_ids: Vec<String> = if close { pending.iter().filter(|i| !i.is_empty()).cloned().collect() } else { Vec::new() };
    if !closed_ids.is_empty() {
        let last_ts = out
            .iter()
            .rev()
            .find(|d| get_str(d, "type") == Some("assistant"))
            .and_then(|d| get_str(d, "timestamp"))
            .unwrap_or("");
        let blocks: Vec<Value> = closed_ids
            .iter()
            .map(|i| {
                let mut b = serde_json::Map::new();
                b.insert("type".into(), Value::from("tool_result"));
                b.insert("tool_use_id".into(), Value::from(i.clone()));
                b.insert("is_error".into(), Value::Bool(true));
                b.insert(
                    "content".into(),
                    Value::from(format!(
                        "{MARK}this call was still running when the copy was taken at {last_ts}; its result is not in this session]"
                    )),
                );
                Value::Object(b)
            })
            .collect();
        let mut m = serde_json::Map::new();
        m.insert("type".into(), Value::from("user"));
        m.insert("uuid".into(), Value::from(uuid()));
        m.insert("timestamp".into(), Value::from(made_at));
        m.insert("isMeta".into(), Value::Bool(false));
        let mut msg = serde_json::Map::new();
        msg.insert("role".into(), Value::from("user"));
        msg.insert("content".into(), Value::Array(blocks));
        m.insert("message".into(), Value::Object(msg));
        out.push(Value::Object(m));
    }
    let closed = closed_ids.len() as i64;
    out.extend(held);
    (out, moved, closed)
}

/// `linear` — one chain in order: each record's parent is the one before it; boundaries gone, session id one.
pub fn linear(records: &[Value], session_id: &str) -> Vec<Value> {
    let mut parent: Option<String> = None;
    let mut out = Vec::with_capacity(records.len());
    for d0 in records {
        let mut d = d0.clone();
        if let Some(o) = d.as_object_mut() {
            match &parent {
                Some(p) => {
                    o.insert("parentUuid".into(), Value::from(p.clone()));
                }
                None => {
                    o.insert("parentUuid".into(), Value::Null);
                }
            }
            o.remove("logicalParentUuid");
            o.insert("isSidechain".into(), Value::Bool(false));
            o.insert("sessionId".into(), Value::from(session_id));
        }
        if let Some(u) = get_str(&d, "uuid") {
            parent = Some(u.to_owned());
        }
        out.push(d);
    }
    out
}


/// A least-squares fit result: the coefficients (`[intercept, x1, ..., xk]`) or None when singular.
fn solve(rows: &[(Vec<f64>, f64)], k: usize) -> Option<Vec<f64>> {
    let n = k + 1;
    let mut m = vec![vec![0.0f64; n + 1]; n];
    for (xs, y) in rows {
        let mut v = vec![1.0f64];
        v.extend(xs.iter().take(k).copied());
        for p in 0..n {
            m[p][n] += v[p] * y;
            for q in 0..n {
                m[p][q] += v[p] * v[q];
            }
        }
    }
    for p in 0..n {
        let mut piv = p;
        for x in p..n {
            if m[x][p].abs() > m[piv][p].abs() {
                piv = x;
            }
        }
        m.swap(p, piv);
        if m[p][p] == 0.0 {
            return None;
        }
        let row_p = m[p].clone();
        for (x, row_x) in m.iter_mut().enumerate().take(n) {
            if x != p {
                let f = row_x[p] / row_p[p];
                for (a, b) in row_x.iter_mut().zip(row_p.iter()) {
                    *a -= f * b;
                }
            }
        }
    }
    Some((0..n).map(|p| m[p][n] / m[p][p]).collect())
}

/// The outcome of `calibrate`: per-char rate, per-signature rate, requests fitted, worst error (or the fallback).
#[derive(Debug, Clone, PartialEq)]
pub struct Calibration {
    pub per_char: f64,
    pub per_sig: f64,
    pub requests: i64,
    pub worst: Option<i64>,
}

/// `calibrate` — fit tokens-per-char and tokens-per-signature-char on the source's own requests.
pub fn calibrate(src_recs: &[(i64, Value)]) -> Calibration {
    calibrate_on(src_recs, None, 20)
}

/// `calibrate(src_recs, least=20, ch=None)` with an optional precomputed chain.
pub fn calibrate_on(src_recs: &[(i64, Value)], ch: Option<&[&(i64, Value)]>, least: usize) -> Calibration {
    let owned;
    let ch = match ch {
        Some(c) => c,
        None => {
            owned = chain(src_recs);
            &owned[..]
        }
    };
    let mut rows: Vec<(Vec<f64>, f64)> = Vec::new();
    let mut sent = 0i64;
    let mut sig = 0i64;
    let mut seen: HashSet<String> = HashSet::new();
    for (_, d) in ch {
        let cu = counted_usage(d, false).ok().flatten();
        let mid = get(d, "message").and_then(|m| get_str(m, "id")).map(str::to_owned);
        if let Some(cu) = cu {
            let key = mid.clone().unwrap_or_default();
            if !seen.contains(&key) {
                seen.insert(key);
                rows.push((vec![sent as f64, sig as f64], cu.prompt as f64));
            }
        }
        sent += sent_chars(d) as i64;
        sig += signature_chars(d) as i64;
    }
    if !rows.is_empty() {
        rows.remove(0);
    }
    if !rows.is_empty() && !rows.iter().any(|(xs, _)| xs[1] != 0.0) {
        return plain_rate(&rows, least);
    }
    let co = if rows.len() >= least { solve(&rows, 2) } else { None };
    match co {
        Some(co) if (0.2..0.8).contains(&co[1]) && (0.0..0.6).contains(&co[2]) => {
            let worst = rows
                .iter()
                .map(|(xs, y)| (y - (co[0] + co[1] * xs[0] + co[2] * xs[1])).abs())
                .fold(0.0f64, f64::max);
            Calibration { per_char: co[1], per_sig: co[2], requests: rows.len() as i64, worst: Some(worst as i64) }
        }
        _ => Calibration { per_char: COEF, per_sig: 0.25, requests: rows.len() as i64, worst: None },
    }
}

/// `_plain_rate` — calibrate for a source that sends no reasoning signatures.
fn plain_rate(rows: &[(Vec<f64>, f64)], least: usize) -> Calibration {
    let mut i = rows.len() - 1;
    while i > 0 && rows[i - 1].1 <= rows[i].1 * 1.02 + 1000.0 {
        i -= 1;
    }
    let run: Vec<(Vec<f64>, f64)> = rows[i..].iter().map(|(xs, y)| (vec![xs[0]], *y)).collect();
    let co = if run.len() >= least { solve(&run, 1) } else { None };
    match co {
        Some(co) if (0.2..0.8).contains(&co[1]) => {
            let worst = run
                .iter()
                .map(|(xs, y)| (y - (co[0] + co[1] * xs[0])).abs())
                .fold(0.0f64, f64::max);
            Calibration { per_char: co[1], per_sig: 0.25, requests: run.len() as i64, worst: Some(worst as i64) }
        }
        _ => Calibration { per_char: COEF, per_sig: 0.25, requests: rows.len() as i64, worst: None },
    }
}

/// The size an estimate reads.
#[derive(Debug, Clone, PartialEq)]
pub struct Estimate {
    pub est: i64,
    pub real: i64,
    pub src_chars: i64,
    pub fold_chars: i64,
    pub cal: Calibration,
}

impl Estimate {
    /// The `cal` dict `estimate` returns (rounded rates, signature char totals).
    pub fn cal_dict(&self, src_sig: i64, fold_sig: i64) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("per_char".into(), round4(self.cal.per_char));
        m.insert("per_signature_char".into(), round4(self.cal.per_sig));
        m.insert("requests".into(), Value::from(self.cal.requests));
        m.insert(
            "worst_error".into(),
            match self.cal.worst {
                Some(w) => Value::from(w),
                None => Value::Null,
            },
        );
        m.insert("source_signature_chars".into(), Value::from(src_sig));
        m.insert("fold_signature_chars".into(), Value::from(fold_sig));
        Value::Object(m)
    }
}

fn round4(x: f64) -> Value {
    Value::from((x * 10_000.0).round() / 10_000.0)
}

/// `estimate` — the source's last real request plus the fitted cost of the difference the fold makes.
pub fn estimate(
    src_recs: &[(i64, Value)],
    fold_records: &[Value],
    coef: Option<f64>,
    window: f64,
    pct: f64,
    max_out: i64,
) -> Result<Estimate, Error> {
    estimate_from(&source_size(src_recs, window, pct, max_out)?, fold_records, coef)
}

/// The source's half of [`estimate`], read from the source records alone: what the harness reads now, the rates fitted on
/// its requests and its chain's chars. A fold that moves its records out of the source reads this first.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceSize {
    pub real: i64,
    pub cal: Calibration,
    pub src_chars: i64,
    pub src_sig: i64,
}

/// [`SourceSize`] of `src_recs`, at the harness's `window`, `pct` and `max_out`.
pub fn source_size(src_recs: &[(i64, Value)], window: f64, pct: f64, max_out: i64) -> Result<SourceSize, Error> {
    let src_chain = chain(src_recs);
    let (real, _thr, _where) = harness_size(src_recs, window, pct, max_out, Some(&src_chain), true)?;
    let cal = calibrate_on(src_recs, Some(&src_chain), 20);
    let src_chars: i64 = src_chain.iter().map(|(_, d)| sent_chars(d) as i64).sum();
    let src_sig: i64 = src_chain.iter().map(|(_, d)| signature_chars(d) as i64).sum();
    Ok(SourceSize { real, cal, src_chars, src_sig })
}

/// [`estimate`]'s second half: the source's size plus the fitted cost of what the fold changed.
pub fn estimate_from(src: &SourceSize, fold_records: &[Value], coef: Option<f64>) -> Result<Estimate, Error> {
    let (real, cal, src_chars, src_sig) = (src.real, src.cal.clone(), src.src_chars, src.src_sig);
    let a = coef.unwrap_or(cal.per_char);
    let b = cal.per_sig;
    let fold_chars: i64 = fold_records.iter().map(sent_chars).map(|n| n as i64).sum();
    let fold_sig: i64 = fold_records.iter().map(signature_chars).map(|n| n as i64).sum();
    let mut est_f = real as f64 + a * (fold_chars - src_chars) as f64 + b * (fold_sig - src_sig) as f64;
    est_f = est_f.max(a * fold_chars as f64);
    if !est_f.is_finite() {
        return Err(refused("fold size estimate is non-finite"));
    }
    Ok(Estimate { est: est_f.round() as i64, real, src_chars, fold_chars, cal })
}

/// `set_usage` — stamp the one chain so the harness reads `tokens` for the whole of it.
pub fn set_usage(
    records: &mut [Value],
    tokens: i64,
    window: f64,
    pct: f64,
    max_out: i64,
    uuid: &dyn Fn() -> String,
) -> Result<i64, Error> {
    let _ = uuid;
    if tokens <= 0 {
        return Err(refused(format!("usage stamp requires a positive integer token count, got {tokens}")));
    }
    let anchor_idx = records
        .iter()
        .rposition(|d| matches!(counted_usage(d, true), Ok(Some(_))))
        .ok_or_else(|| refused("no assistant record with counted usage to carry the size"))?;
    let mid = get(&records[anchor_idx], "message")
        .and_then(|m| get_str(m, "id"))
        .map(str::to_owned);

    let stamp = |records: &mut [Value], value: i64| -> i64 {
        let mut n = 0i64;
        for d in records.iter_mut() {
            let is_assistant = get_str(d, "type") == Some("assistant");
            let m = get(d, "message").cloned();
            let m = m.as_ref().filter(|m| m.is_object());
            let same_id = m.and_then(|m| get_str(m, "id")).map(str::to_owned) == mid;
            let has_usage = m.and_then(|m| get(m, "usage")).map(Value::is_object).unwrap_or(false);
            if !is_assistant || !same_id || !has_usage {
                continue;
            }
            let Some(o) = d.as_object_mut() else { continue };
            let Some(msg) = o.get_mut("message").and_then(|m| m.as_object_mut()) else { continue };
            let Some(usage) = msg.get_mut("usage").and_then(|u| u.as_object_mut()) else { continue };
            let its_last_idx: Option<usize> = usage
                .get("iterations")
                .and_then(Value::as_array)
                .and_then(|a| {
                    a.iter()
                        .enumerate()
                        .filter(|(_, x)| matches!(get_str(x, "type"), Some("message") | Some("fallback_message")))
                        .map(|(i, _)| i)
                        .next_back()
                });
            let its_keys: Vec<String> = usage
                .get("iterations")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .enumerate()
                        .filter(|(_, x)| matches!(get_str(x, "type"), Some("message") | Some("fallback_message")))
                        .map(|(i, _)| i.to_string())
                        .collect()
                })
                .unwrap_or_default();
            let stamp_one = |u: &mut serde_json::Map<String, Value>, is_last: bool| {
                let val = if is_last { value } else { 0 };
                u.insert("input_tokens".into(), Value::from(val));
                u.insert("cache_read_input_tokens".into(), Value::from(0));
                u.insert("cache_creation_input_tokens".into(), Value::from(0));
                u.insert("output_tokens".into(), Value::from(0));
                if let Some(cc) = u.get_mut("cache_creation").and_then(|c| c.as_object_mut()) {
                    for k in cc.keys().cloned().collect::<Vec<_>>() {
                        cc.insert(k, Value::from(0));
                    }
                }
            };
            stamp_one(usage, its_last_idx.is_none());
            let _ = its_keys;
            if let Some(its) = usage.get_mut("iterations").and_then(|i| i.as_array_mut()) {
                let last = its_last_idx;
                for (i, item) in its.iter_mut().enumerate() {
                    if !matches!(get_str(item, "type"), Some("message") | Some("fallback_message")) {
                        continue;
                    }
                    if let Some(u) = item.as_object_mut() {
                        stamp_one(u, Some(i) == last);
                    }
                }
            }
            n += 1;
        }
        n
    };

    stamp(records, tokens);
    let numbered: Vec<(i64, Value)> = records.iter().cloned().enumerate().map(|(i, d)| (i as i64 + 1, d)).collect();
    let after = (harness_size(&numbered, window, pct, max_out, None, false)?.0 - tokens).max(0);
    Ok(stamp(records, (tokens - after).max(1)))
}

// ---------------------------------------------------------------- calibrate and the harness as a fold's own readers


/// `compaction.fold_auto`.
pub const AUTO: &str = "compaction.fold_auto";
/// `compaction.fold_seat_words`.
pub const SEAT_WORDS: &str = "compaction.fold_seat_words";
/// `compaction.fold_skip_harnesses`.
pub const SKIP_HARNESSES: &str = "compaction.fold_skip_harnesses";
/// `compaction.fold_off_max_s`.
pub const OFF_MAX: &str = "compaction.fold_off_max_s";
/// The keys that may carry an off-window sidecar.
pub const OFF_KEYS: [&str; 2] = [AUTO, SEAT_WORDS];
/// The sidecar within the same override document.
pub const OFF_RECORDS: &str = "_autofold_off";
/// The settings keys the `KNOBS` dict maps each word name to.
pub const KNOB_AUTO: &str = AUTO;
pub const KNOB_TRIGGER_SHARE: &str = "compaction.fold_trigger_share";
pub const KNOB_TARGET_TOKENS: &str = "compaction.fold_target_tokens";
/// The seat-only knob names.
pub const OPTIONAL_KNOBS: [&str; 1] = ["range_tokens"];
pub const MIN_RANGE_TOKENS: i64 = 20000;
/// Harness name aliases.
pub const HARNESS_ALIASES: [(&str, &str); 1] = [("claude-code", "claude-native")];

/// `_off_word` — a `<seat>:auto=off|false` word.
fn off_word(word: &Value) -> bool {
    let Some(w) = word.as_str() else { return false };
    let (seat, rest) = match w.split_once(':') {
        Some(x) => x,
        None => return false,
    };
    let (name, value) = match rest.split_once('=') {
        Some(x) => x,
        None => return false,
    };
    !seat.is_empty() && !rest.is_empty() && name == "auto" && matches!(value.to_ascii_lowercase().as_str(), "off" | "false")
}

/// `requests_off` — does this settings value ask the fold to stand down.
pub fn requests_off(key: &str, value: &Value) -> bool {
    (key == AUTO && value == &Value::Bool(false))
        || (key == SEAT_WORDS
            && value
                .as_array()
                .map(|a| a.iter().any(off_word))
                .unwrap_or(false))
}

/// `without_off` — the value with this seat's off words removed (the `AUTO` key answers `true`).
pub fn without_off(key: &str, value: &Value) -> Value {
    if key == AUTO {
        return Value::Bool(true);
    }
    let words: Vec<Value> = value
        .as_array()
        .map(|a| a.iter().filter(|w| !off_word(w)).cloned().collect())
        .unwrap_or_default();
    Value::Array(words)
}

/// `effective` — the effective value and a source suffix, over an off-window sidecar.
pub fn effective(
    key: &str,
    value: &Value,
    doc: &Value,
    default: Option<&Value>,
    now: Option<f64>,
) -> (Value, String) {
    let records = get(doc, OFF_RECORDS);
    let record = if OFF_KEYS.contains(&key) {
        records.and_then(|r| if is_obj(r) { get(r, key) } else { None })
    } else {
        None
    };
    let Some(record) = record.filter(|r| is_obj(r)) else {
        return (value.clone(), String::new());
    };
    if get(record, "value") != Some(value) || !requests_off(key, value) {
        return (value.clone(), String::new());
    }
    let until = match get(record, "until") {
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f > 0.0 && f.is_finite() => f,
            _ => return (value.clone(), String::new()),
        },
        _ => return (value.clone(), String::new()),
    };
    let text = iso_utc_seconds(until);
    let now = now.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    });
    if now < until {
        return (value.clone(), format!(" (off until {text})"));
    }
    let out = if key == AUTO {
        default.cloned().unwrap_or(Value::Null)
    } else {
        without_off(key, value)
    };
    (out, format!(" (off expired at {text})"))
}

/// `_normalize_harness` — a harness word, casefolded with its alias.
fn normalize_harness(word: Option<&str>) -> String {
    let cleaned = word.unwrap_or("").trim().to_lowercase();
    HARNESS_ALIASES
        .iter()
        .find(|(k, _)| *k == cleaned)
        .map(|(_, v)| (*v).to_owned())
        .unwrap_or(cleaned)
}

/// `powercompact_hooks_installed` — `config_home/settings.json` installs fleet hooks for PreCompact and SessionStart(compact).
pub fn powercompact_hooks_installed(config_home: Option<&str>) -> bool {
    let Some(home) = config_home.filter(|h| !h.is_empty()) else { return false };
    let path = std::path::Path::new(home).join("settings.json");
    let Ok(bytes) = fleetd_infra::fs::read_regular(&path) else { return false };
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else { return false };
    let Some(hooks) = get(&doc, "hooks").filter(|h| is_obj(h)) else { return false };
    let group_hooks = |rows: &[Value]| -> Vec<Value> {
        let mut out = Vec::new();
        for group in rows {
            if !is_obj(group) {
                continue;
            }
            if let Some(Value::Array(hs)) = get(group, "hooks") {
                out.extend(hs.iter().cloned());
            }
        }
        out
    };
    let is_fleet_hook = |hook: &Value| -> bool {
        let Some(text) = get_str(hook, "command") else { return false };
        text.starts_with(": fleet move_seat front-seats;")
            || hook_wrapper(text)
            || hook_fleet_cmd(text)
            || text.contains("/bin/fleet-hook") && !following_word_char(text, "/bin/fleet-hook")
    };
    let has_pre = match get(hooks, "PreCompact") {
        Some(Value::Array(rows)) => group_hooks(rows).iter().any(is_fleet_hook),
        _ => false,
    };
    if !has_pre {
        return false;
    }
    let matcher_matches_compact = |m: Option<&Value>| -> bool {
        match m {
            None => true,
            Some(Value::String(s)) if s.is_empty() || s == "*" => true,
            Some(Value::String(s)) => substring_present(s, "compact"),
            _ => false,
        }
    };
    match get(hooks, "SessionStart") {
        Some(Value::Array(rows)) => rows.iter().any(|group| {
            is_obj(group)
                && matcher_matches_compact(get(group, "matcher"))
                && group_hooks(std::slice::from_ref(group)).iter().any(is_fleet_hook)
        }),
        _ => false,
    }
}

fn following_word_char(text: &str, needle: &str) -> bool {
    // True when a word char immediately follows `needle` (so the (?![\w-]) lookahead fails).
    if let Some(at) = text.find(needle) {
        let after = at + needle.len();
        return text[after..].chars().next().map(|c| c.is_alphanumeric() || c == '_' || c == '-').unwrap_or(false);
    }
    false
}

fn substring_present(haystack: &str, needle: &str) -> bool {
    haystack.contains(needle)
}

/// `^: fleet move_seat front-seats;` is the marker, checked above.
fn hook_wrapper(text: &str) -> bool {
    // Strip leading `NAME=value ` assignments, then require `<path>/bin/fleet-seat-hook` then whitespace or end.
    let rest = strip_env_assignments(text);
    let r = rest.trim_start();
    let trimmed = if (r.starts_with('\'') && r.contains("'/bin/fleet-seat-hook'")) || r.contains("/bin/fleet-seat-hook") {
        r
    } else {
        return false;
    };
    // The quoted form: '<...>/bin/fleet-seat-hook' followed by whitespace/end.
    if let Some(inner) = trimmed.strip_prefix('\'') {
        if let Some(end) = inner.find("'/bin/fleet-seat-hook'") {
            let after = &inner[end + "'/bin/fleet-seat-hook'".len()..];
            return after.is_empty() || after.starts_with(char::is_whitespace);
        }
    }
    // The bare form: a non-space path ending in /bin/fleet-seat-hook, then whitespace/end.
    if let Some(at) = trimmed.find("/bin/fleet-seat-hook") {
        let before = &trimmed[..at];
        let path_ok = !before.contains(char::is_whitespace) && (before.ends_with('/') || before.is_empty() || before.contains('/'));
        let after = &trimmed[at + "/bin/fleet-seat-hook".len()..];
        return path_ok && (after.is_empty() || after.starts_with(char::is_whitespace));
    }
    false
}

/// `_HOOK_FLEET_CMD`: env assignments then `exec <path>/bin/(fleet-hook|fleetc) `.
fn hook_fleet_cmd(text: &str) -> bool {
    let rest = strip_env_assignments(text);
    let Some(body) = rest.strip_prefix("exec ") else { return false };
    if body.contains(char::is_whitespace) {
        for cmd in ["/bin/fleet-hook", "/bin/fleetc"] {
            if let Some(at) = body.find(cmd) {
                let path = &body[..at];
                let no_space = !path.trim_end().contains(char::is_whitespace);
                let after = &body[at + cmd.len()..];
                if no_space && after.starts_with(' ') {
                    return true;
                }
            }
        }
    }
    false
}

fn strip_env_assignments(text: &str) -> &str {
    let mut rest = text;
    loop {
        let trimmed = rest;
        let Some(sp) = trimmed.find(' ') else { return trimmed };
        let word = &trimmed[..sp];
        if let Some(eq) = word.find('=') {
            let (name, val) = (&word[..eq], &word[eq + 1..]);
            let name_ok = !name.is_empty()
                && name.chars().next().map(|c| c.is_ascii_alphabetic() || c == '_').unwrap_or(false)
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if name_ok && !val.is_empty() && !val.contains(char::is_whitespace) {
                rest = &trimmed[sp + 1..];
                continue;
            }
        }
        return trimmed;
    }
}

/// `harness_skipped` — the seat's harness is in `compaction.fold_skip_harnesses` and its config home has both hooks.
pub fn harness_skipped(record: Option<&Value>, setting: &dyn Fn(&str) -> Option<Value>) -> bool {
    let Some(record) = record.filter(|r| is_obj(r)) else { return false };
    let raw = setting(SKIP_HARNESSES);
    let Some(raw) = raw else { return false };
    let skip: HashSet<String> = match &raw {
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .filter(|w| !w.trim().is_empty())
            .map(|w| normalize_harness(Some(w)))
            .collect(),
        _ => HashSet::new(),
    };
    if skip.is_empty() {
        return false;
    }
    let harness = normalize_harness(get_str(record, "harness"));
    if harness.is_empty() || !skip.contains(&harness) {
        return false;
    }
    powercompact_hooks_installed(get_str(record, "config_home"))
}

/// One seat's fold knobs.
#[derive(Debug, Clone, PartialEq)]
pub struct SeatKnobs {
    pub auto: Value,
    pub trigger_share: Value,
    pub target_tokens: Value,
    pub range_tokens: Value,
    pub powercompact: bool,
    pub duty_held: bool,
    pub bad: Vec<Value>,
}

impl SeatKnobs {
    pub fn as_value(&self) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("auto".into(), self.auto.clone());
        m.insert("trigger_share".into(), self.trigger_share.clone());
        m.insert("target_tokens".into(), self.target_tokens.clone());
        m.insert("range_tokens".into(), self.range_tokens.clone());
        m.insert("bad".into(), Value::Array(self.bad.clone()));
        m.insert("powercompact".into(), Value::Bool(self.powercompact));
        m.insert("duty_held".into(), Value::Bool(self.duty_held));
        Value::Object(m)
    }
}

/// `seat_knobs` — the settings with this seat's `compaction.fold_seat_words` laid over them.
pub fn seat_knobs(setting: &dyn Fn(&str) -> Option<Value>, seat: &str, record: Option<&Value>) -> SeatKnobs {
    let value_or = |key: &str| setting(key).unwrap_or(Value::Null);
    let mut out = SeatKnobs {
        auto: value_or(KNOB_AUTO),
        trigger_share: value_or(KNOB_TRIGGER_SHARE),
        target_tokens: value_or(KNOB_TARGET_TOKENS),
        range_tokens: Value::Null,
        powercompact: false,
        duty_held: false,
        bad: Vec::new(),
    };
    let mut auto_explicit = false;
    let words = setting(SEAT_WORDS);
    let words = match words {
        Some(Value::Array(a)) => a,
        _ => Vec::new(),
    };
    for word in &words {
        let w = scalar_word(word);
        let (who, rest) = match w.split_once(':') {
            Some(x) => x,
            None => (w.as_str(), ""),
        };
        let colon = w.contains(':');
        let (name, value) = match rest.split_once('=') {
            Some(x) => x,
            None => (rest, ""),
        };
        let eq = rest.contains('=');
        if who != seat {
            continue;
        }
        let known = matches!(name, "auto" | "trigger_share" | "target_tokens") || OPTIONAL_KNOBS.contains(&name);
        if !(colon && eq) || !known {
            out.bad.push(word.clone());
            continue;
        }
        match name {
            "auto" => {
                let lv = value.to_ascii_lowercase();
                if !matches!(lv.as_str(), "on" | "off" | "true" | "false") {
                    out.bad.push(word.clone());
                } else {
                    out.auto = Value::Bool(matches!(lv.as_str(), "on" | "true"));
                    auto_explicit = true;
                }
            }
            "trigger_share" => match value.parse::<f64>() {
                Ok(share) if (0.1..=0.95).contains(&share) => out.trigger_share = Value::from(share),
                _ => out.bad.push(word.clone()),
            },
            "range_tokens" => match value.parse::<i64>() {
                Ok(tokens) if tokens >= MIN_RANGE_TOKENS => out.range_tokens = Value::from(tokens),
                _ => out.bad.push(word.clone()),
            },
            _ => match value.parse::<i64>() {
                Ok(tokens) if tokens >= 50000 => out.target_tokens = Value::from(tokens),
                _ => out.bad.push(word.clone()),
            },
        }
    }
    let pc = harness_skipped(record, setting);
    if pc && !auto_explicit {
        out.auto = Value::Bool(false);
    }
    out.powercompact = pc;
    out.duty_held = truthy(&out.auto) || pc;
    out
}

/// Python `str(word)` for a knob word (a string as-is; other scalars rendered).
fn scalar_word(word: &Value) -> String {
    match word {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_owned(),
        other => other.to_string(),
    }
}


/// What the gate answers when it cannot name either side's pool.
pub const UNKNOWN_POOL: &str = "<unknown>";

/// `same_pool` — whether two seats' routes are the same pool.
pub fn same_pool(mine: Option<&str>, other: Option<&str>) -> bool {
    let a = mine.filter(|s| !s.is_empty());
    let b = other.filter(|s| !s.is_empty());
    match (a, b) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// `gap_holds` — why the gap holds a seat, else `None`.
pub fn gap_holds(
    now: i64,
    since: Option<i64>,
    gap_s: i64,
    mine: Option<&str>,
    other: Option<&str>,
    over_trigger: bool,
) -> Option<String> {
    if over_trigger {
        return None;
    }
    let since = since.filter(|s| *s != 0)?;
    if now - since >= gap_s {
        return None;
    }
    if !same_pool(mine, other) {
        return None;
    }
    Some(format!(
        "gap: the last move was {} s ago (compaction.fold_gap_s {}), same pool",
        now - since,
        gap_s
    ))
}


/// `seats.rescuer`.
pub const RESCUER: &str = "seats.rescuer";
/// `seats.breakglass_fold_seats`.
pub const INFRA: &str = "seats.breakglass_fold_seats";

pub use crate::record::valid_name;

/// `rescuer_for` — the exact rescuer for `seat`, or None.
pub fn rescuer_for(value: &Value, seat: &str) -> Option<String> {
    if let Value::Object(_) = value {
        let named = get(value, seat).and_then(Value::as_str);
        return named.map(str::trim).filter(|s| valid_name(s)).map(str::to_owned);
    }
    let words = value.as_array()?;
    let mut table: HashMap<String, String> = HashMap::new();
    for word in words {
        let w = word.as_str()?;
        let (target, rescuer) = match w.split_once('=') {
            Some((t, r)) => (t, r),
            None => ("", ""),
        };
        if !valid_name(target) || !valid_name(rescuer) || table.contains_key(target) {
            return None;
        }
        table.insert(target.to_owned(), rescuer.to_owned());
    }
    table.get(seat).cloned()
}

/// `infra_seats` — the seats `seats.breakglass_fold_seats` names; a malformed word grants nothing.
pub fn infra_seats(setting: &dyn Fn(&str) -> Option<Value>) -> BTreeSet<String> {
    let Some(words) = setting(INFRA) else { return BTreeSet::new() };
    let Some(list) = words.as_array() else { return BTreeSet::new() };
    list.iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|w| valid_name(w))
        .map(str::to_owned)
        .collect()
}



/// What to do when the stand-down/freeze record cannot be read.
pub fn fold_action_for_unreadable_freeze(why: &str) -> bool {
    let _ = why;
    true // treat as resting: do not fold
}

/// What to do when a seat's pool cannot be named.
pub fn fold_action_for_unreadable_capacity(why: &str) -> bool {
    let _ = why;
    true // same pool: the gap holds
}

/// What to do when the caller's selection cannot be resolved.
pub fn fold_action_for_unreadable_selection(why: &str) -> Result<(), Error> {
    Err(refused(format!("the fold selection could not be resolved: {why}")))
}


/// A random v4 UUID, as Python's `str(uuid.uuid4())`. Mirrors `uuid.uuid4()`.
pub(crate) fn uuid4() -> String {
    let bytes = fleetd_infra::crypto::random_bytes::<16>().unwrap_or([0u8; 16]);
    let b = bytes;
    let variant = (b[8] & 0x3f) | 0x80;
    let version = (b[6] & 0x0f) | 0x40;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], version, b[7], variant, b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// `stats` by kind: [count, chars before, chars after].
pub type FoldStats = BTreeMap<String, [i64; 3]>;

fn add_stat(stats: &mut FoldStats, kind: &str, before: usize, after: usize) {
    let s = stats.entry(kind.to_owned()).or_insert([0, 0, 0]);
    s[0] += 1;
    s[1] += before as i64;
    s[2] += after as i64;
}

/// The `TASK_ID` regex `^\s*(\d+)\t`-free: `<task-id>([^<\s]{1,80})</task-id>`.
fn task_id(text: &str) -> Option<String> {
    tag_body(text, "task-id")
}

/// The body of the first `<tag>([^<\s]{1,80})</tag>` in `text`.
fn tag_body(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let rest = &text[text.find(&open)? + open.len()..];
    let body = &rest[..rest.find(&format!("</{tag}>"))?];
    if body.is_empty() || body.chars().any(|c| c == '<' || c.is_whitespace()) || body.chars().count() > 80 {
        return None;
    }
    Some(body.to_owned())
}

/// `TOOL_USE_ID` — `<tool-use-id>([^<\s]{1,80})</tool-use-id>`.
fn tool_use_id_tag(text: &str) -> Option<String> {
    tag_body(text, "tool-use-id")
}

/// `NUMBERED` — `^\s*(\d+)\t`.
fn numbered_match(s: &str) -> bool {
    let t = s.trim_start();
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && t.as_bytes().get(digits) == Some(&b'\t')
}

/// One chat row a record surfaced: `(key, first 100 chars)`.
fn chat_rows(d: &Value) -> Vec<(String, String)> {
    let a = attachment(d);
    let texts: Vec<String> = match a.and_then(|a| get(a, "content")) {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for text in &texts {
        for raw in text.split('\n') {
            // CHAT_ROW: \[fleet chat ([^\]]*)\]\s*(.*)
            let Some(open) = raw.find("[fleet chat ") else { continue };
            let start = open + "[fleet chat ".len();
            let rest = &raw[start..];
            let Some(close) = rest.find(']') else { continue };
            let group1 = &rest[..close];
            let group2 = &rest[close + 1..];
            let group2 = group2.trim_start();
            let ident = chat_id(raw);
            let at = chat_at(group1);
            let room = group1.split(' ').next().unwrap_or("");
            let key = match ident {
                Some(id) => id,
                None => {
                    let atpart = match &at {
                        Some(a) => a.get(11..).unwrap_or(""),
                        None => "?",
                    };
                    format!("{room}@{atpart}")
                }
            };
            let text = group2.split_whitespace().collect::<Vec<_>>().join(" ");
            let text: String = text.chars().take(100).collect();
            out.push((key, text));
        }
    }
    out
}

/// `CHAT_ID` — `--id ([0-9a-f]{6,40})\b`.
fn chat_id(raw: &str) -> Option<String> {
    let marker = "--id ";
    let at = raw.find(marker)?;
    let rest = &raw[at + marker.len()..];
    let hexlen = rest.bytes().take_while(|b| b.is_ascii_hexdigit()).count();
    // case: [0-9a-f] only lowercase hex per the pattern
    let hexlen = rest
        .bytes()
        .take_while(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        .count()
        .min(hexlen);
    if (6..=40).contains(&hexlen) {
        Some(rest[..hexlen].to_owned())
    } else {
        None
    }
}

/// `CHAT_AT` — `@(\d{4}-\d\d-\d\dT\d\d:\d\d(?::\d\d)?Z)`; returns the captured stamp.
fn chat_at(text: &str) -> Option<String> {
    let at = text.find('@')?;
    let rest = &text[at + 1..];
    // YYYY-MM-DDTHH:MM(:SS)?Z
    let b = rest.as_bytes();
    let shape = b.len() >= 16
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
        && (b[10] == b'T' || b[10] == b' ')
        && b[11..13].iter().all(u8::is_ascii_digit)
        && b[13] == b':'
        && b[14..16].iter().all(u8::is_ascii_digit);
    if !shape {
        return None;
    }
    let mut end = 16;
    if b.len() >= 19 && b[16] == b':' && b[17..19].iter().all(u8::is_ascii_digit) {
        end = 19;
    }
    if b.get(end) == Some(&b'Z') {
        Some(rest[..end + 1].to_owned())
    } else {
        None
    }
}

/// `_is_beacon_call` — a Bash call whose command matches one beacon pattern and carries no shell chaining.
fn is_beacon_call(block: &Value, beacon: &[String]) -> bool {
    if get_str(block, "type") != Some("tool_use") || get_str(block, "name") != Some("Bash") {
        return false;
    }
    let cmd = get(block, "input")
        .and_then(|inp| get_str(inp, "command"))
        .map(str::to_owned)
        .unwrap_or_else(|| {
            get(block, "input")
                .and_then(|inp| get(inp, "command"))
                .map(scalar_word)
                .filter(|s| s != "None")
                .unwrap_or_default()
        });
    if shell_chained(&cmd) {
        return false;
    }
    beacon.iter().any(|p| !p.trim().is_empty() && cmd.contains(p.as_str()))
}

/// `_chat_rows` is [`chat_rows`].
#[allow(clippy::too_many_arguments)]
fn wake_turn(
    turn: &[(usize, i64, Value)],
    tools: &HashMap<String, (Option<String>, Value)>,
    protected: &HashSet<usize>,
    keep_lines: &HashSet<i64>,
    pointer_lines: &HashSet<i64>,
    suffix_from: usize,
    cut: &str,
    stop_feedback_fn: &dyn Fn(&Value) -> bool,
    beacon: &[String],
) -> bool {
    let head = &turn[0].2;
    if origin_kind(head) != Some("task-notification") {
        return false;
    }
    let Some(head_content) = content(head).and_then(|c| c.as_str()) else { return false };
    let launch = tool_use_id_tag(head_content);
    let (name, inp) = match launch {
        Some(tid) => tools.get(&tid).cloned().unwrap_or((None, Value::Object(Default::default()))),
        None => (None, Value::Object(Default::default())),
    };
    let probe = {
        let mut m = serde_json::Map::new();
        m.insert("type".into(), Value::String("tool_use".into()));
        m.insert("name".into(), name.map(Value::String).unwrap_or(Value::Null));
        m.insert("input".into(), inp);
        Value::Object(m)
    };
    if !is_beacon_call(&probe, beacon) {
        return false;
    }
    let mut calls: HashSet<String> = HashSet::new();
    let mut results: HashSet<String> = HashSet::new();
    for (k, line, d) in turn {
        if protected.contains(k)
            || keep_lines.contains(line)
            || pointer_lines.contains(line)
            || *k >= suffix_from
            || timestamp_or_nine(d).as_str() >= cut
        {
            return false;
        }
        if is_human(d) || is_midturn(d) || is_kept_note(d) || goal_evidence(d) || truthy(get(d, "isCompactSummary").unwrap_or(&Value::Null)) {
            return false;
        }
        let t = get_str(d, "type").unwrap_or("");
        let c = content(d).cloned().unwrap_or(Value::Null);
        if std::ptr::eq(d, head) {
            continue;
        }
        match t {
            "assistant" => {
                let blocks: Vec<Value> = match &c {
                    Value::Array(a) => a.clone(),
                    other => vec![other.clone()],
                };
                for b in &blocks {
                    if !is_obj(b) {
                        return false;
                    }
                    match get_str(b, "type") {
                        Some("thinking") | Some("redacted_thinking") => continue,
                        Some("text") => {
                            if passive(get_str(b, "text").unwrap_or("")) {
                                continue;
                            }
                            return false;
                        }
                        _ => {
                            if is_beacon_call(b, beacon) {
                                if let Some(id) = get_str(b, "id") {
                                    calls.insert(id.to_owned());
                                }
                                continue;
                            }
                            return false;
                        }
                    }
                }
            }
            "user" => {
                if stop_feedback_fn(d) {
                    continue;
                }
                let all_results = matches!(&c, Value::Array(a) if !a.is_empty()
                    && a.iter().all(|b| is_obj(b) && get_str(b, "type") == Some("tool_result")));
                if !all_results {
                    return false;
                }
                if let Value::Array(a) = &c {
                    for b in a {
                        if let Some(tid) = get_str(b, "tool_use_id") {
                            results.insert(tid.to_owned());
                        }
                    }
                }
            }
            "attachment" => {
                let ty = attachment(d).and_then(|a| get_str(a, "type")).unwrap_or("");
                if !WAKE_ATTACHMENTS.contains(&ty) {
                    return false;
                }
            }
            "system" => {}
            _ => return false,
        }
    }
    results == calls
}

/// The record's timestamp, or "9" when absent (sorts after any real stamp). Used by `_legacy`/`_collapse` comparisons.
fn timestamp_or_nine(d: &Value) -> String {
    get_str(d, "timestamp").map(str::to_owned).unwrap_or_else(|| "9".to_owned())
}

/// The hour markers `_beacon_wakes` produced: hist index -> marker record, plus the dropped indices.
#[allow(clippy::too_many_arguments)]
fn beacon_wakes(
    hist: &[(i64, Value)],
    tools: &HashMap<String, (Option<String>, Value)>,
    newest: &HashMap<String, usize>,
    keep_lines: &HashSet<i64>,
    pointer_lines: &HashSet<i64>,
    suffix_from: usize,
    cut: &str,
    stop_feedback_fn: &dyn Fn(&Value) -> bool,
    beacon: &[String],
    src: &str,
    stats: &mut FoldStats,
    dropped: &mut HashSet<String>,
) -> (HashSet<usize>, HashMap<usize, Value>, i64) {
    if beacon.is_empty() {
        return (HashSet::new(), HashMap::new(), 0);
    }
    let starts: Vec<usize> = hist
        .iter()
        .enumerate()
        .filter(|(_, (_, d))| {
            is_human(d)
                || (get_str(d, "type") == Some("user")
                    && content(d).and_then(|c| c.as_str()).is_some()
                    && !get(d, "isMeta").map(truthy).unwrap_or(false))
        })
        .map(|(k, _)| k)
        .collect();
    let protected: HashSet<usize> = newest.values().copied().collect();
    struct Hour {
        first: usize,
        count: i64,
        lines: Vec<i64>,
        rows: Vec<(String, String)>,
        seen: HashSet<(String, String)>,
        chars: usize,
        ts: String,
    }
    let mut hours: BTreeMap<String, Hour> = BTreeMap::new();
    let mut drop: HashSet<usize> = HashSet::new();
    let mut bounds: Vec<usize> = starts.clone();
    bounds.push(hist.len());
    for pair in bounds.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let turn: Vec<(usize, i64, Value)> = (a..b).map(|k| (k, hist[k].0, hist[k].1.clone())).collect();
        if !wake_turn(&turn, tools, &protected, keep_lines, pointer_lines, suffix_from, cut, stop_feedback_fn, beacon) {
            continue;
        }
        let stamp = get_str(&hist[a].1, "timestamp").unwrap_or("").to_owned();
        let hour_key: String = stamp.chars().take(13).collect();
        let hour = hours.entry(hour_key).or_insert_with(|| Hour {
            first: a,
            count: 0,
            lines: Vec::new(),
            rows: Vec::new(),
            seen: HashSet::new(),
            chars: 0,
            ts: stamp.clone(),
        });
        hour.count += 1;
        for (k, line, d) in &turn {
            drop.insert(*k);
            hour.lines.push(*line);
            hour.chars += sent_chars(d);
            if let Some(u) = get_str(d, "uuid") {
                dropped.insert(u.to_owned());
            }
            for row in chat_rows(d) {
                if hour.seen.insert(row.clone()) {
                    hour.rows.push(row);
                }
            }
        }
    }
    let mut marks: HashMap<usize, Value> = HashMap::new();
    let mut total = 0i64;
    for (key, hour) in &hours {
        let hh: i64 = key.chars().skip(11).take(2).collect::<String>().parse().unwrap_or(0);
        let src8: String = src.chars().take(8).collect();
        let _ = &src8;
        let plural = if hour.count == 1 { "" } else { "s" };
        let mut text = format!(
            "{}{} beacon wake{}, {:02}:00-{:02}:00Z, source lines {}-{} of {}]",
            MARK,
            hour.count,
            plural,
            hh,
            (hh + 1) % 24,
            hour.lines.iter().min().copied().unwrap_or(0),
            hour.lines.iter().max().copied().unwrap_or(0),
            src
        );
        if !hour.rows.is_empty() {
            text.push_str("\nchat rows they surfaced:");
            for (id, head) in &hour.rows {
                text.push_str(&format!("\n- {id} {head}"));
            }
        }
        let mut m = serde_json::Map::new();
        m.insert("type".into(), Value::String("user".into()));
        m.insert("uuid".into(), Value::String(uuid4()));
        m.insert("timestamp".into(), Value::String(hour.ts.clone()));
        m.insert("isMeta".into(), Value::Bool(false));
        let mut msg = serde_json::Map::new();
        msg.insert("role".into(), Value::String("user".into()));
        msg.insert("content".into(), Value::String(text.clone()));
        m.insert("message".into(), Value::Object(msg));
        marks.insert(hour.first, Value::Object(m));
        add_stat(stats, "beacon wakes (one marker an hour)", hour.chars, jslen(&text));
        total += hour.count;
    }
    (drop, marks, total)
}

/// `_stop_feedback` (instance method) — a Stop hook's feedback row.
fn stop_feedback_rec(d: &Value) -> bool {
    let c = content(d);
    get_str(d, "type") == Some("user")
        && get(d, "isMeta").map(truthy).unwrap_or(false)
        && matches!(c, Some(Value::String(s)) if s.starts_with("Stop hook feedback"))
}

/// `_mark`.
fn mark_text(src: &str, kind: &str, ident: &str, what: &str, n: usize) -> String {
    let head: String = what.chars().take(80).collect();
    format!("{MARK}{kind}, {n} chars: {head} | cv cat {src} {ident}]")
}

/// The `Fold` engine: one fold of one session copy.
#[derive(Debug, Clone)]
pub struct Fold {
    pub recs: Vec<(i64, Value)>,
    pub src: String,
    pub journal: String,
    pub min_chars: usize,
    pub input_chars: usize,
    pub keep_recent_s: i64,
    pub keep_skills: Vec<String>,
    pub coef: f64,
    pub notice_chars: usize,
    pub drop_thinking: bool,
    pub collapse_after_s: i64,
    pub keep_recent_tokens: i64,
    pub drop_summaries: bool,
    pub selection: Value,
    pub tight: bool,
    pub beacon_patterns: Vec<String>,
    pub narration: bool,
    pub target: i64,
    // derived during run()
    pub recipe: Option<String>,
    pub topic: Option<String>,
    pub keep_lines: HashSet<i64>,
    pub pointer_groups: Vec<HashSet<i64>>,
    pub pointer_lines: HashSet<i64>,
    pub suffix_from: usize,
    pub cut: String,
    pub old_cut: String,
    pub turn_start: i64,
    pub stats: FoldStats,
    pub walk: Value,
    pub cron_carry: Vec<PendingOneshot>,
    pub carried_crons: Vec<PendingOneshot>,
    pub rep: Vec<String>,
    pub dropped: HashSet<String>,
    pub narrated: HashSet<String>,
    pub hist_ids: HashSet<String>,
}

impl Default for Fold {
    fn default() -> Self {
        Fold {
            recs: Vec::new(),
            src: String::new(),
            journal: String::new(),
            min_chars: 400,
            input_chars: 400,
            keep_recent_s: 2400,
            keep_skills: vec!["loop".to_owned(), "away".to_owned()],
            coef: COEF,
            notice_chars: 1000,
            drop_thinking: true,
            collapse_after_s: 0,
            keep_recent_tokens: 0,
            drop_summaries: false,
            selection: Value::Object(Default::default()),
            tight: false,
            beacon_patterns: Vec::new(),
            narration: false,
            target: 0,
            recipe: None,
            topic: None,
            keep_lines: HashSet::new(),
            pointer_groups: Vec::new(),
            pointer_lines: HashSet::new(),
            suffix_from: 0,
            cut: String::new(),
            old_cut: String::new(),
            turn_start: -1,
            stats: FoldStats::new(),
            walk: Value::Object(Default::default()),
            cron_carry: Vec::new(),
            carried_crons: Vec::new(),
            rep: Vec::new(),
            dropped: HashSet::new(),
            narrated: HashSet::new(),
            hist_ids: HashSet::new(),
        }
    }
}

impl Fold {
    pub fn new(recs: Vec<(i64, Value)>, src: impl Into<String>) -> Fold {
        Fold { recs, src: src.into(), ..Fold::default() }
    }

    /// `run` — the folded records plus the `walk`/`stats`.
    pub fn run(&mut self) -> Result<FoldAnswer, Error> {
        // The run reads the source records again after the walk only for a caller's pointer selection (the collapse's
        // pointers) and for narration (hist_texts); otherwise the history MOVES out of them, so the fold holds the session
        // once. After a moving run `recs` holds only the records the history did not keep.
        let rereads = self.narration
            || get(&self.selection, "pointer").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
        let (mut hist, walk) =
            if rereads { history(&self.recs, Some(&self.src))? } else { history_take(&mut self.recs, Some(&self.src))? };
        if !self.src.is_empty() {
            for (line, d) in &hist {
                if foreign_session(d, &self.src) {
                    return Err(refused(format!(
                        "fold source has a different session ID at source line {line}"
                    )));
                }
            }
        }
        self.walk = serde_json::to_value(&walk).unwrap_or(Value::Null);
        self.hist_ids = hist.iter().filter_map(|(_, d)| get_str(d, "uuid").map(str::to_owned)).collect();
        let (h, cron_chars) = without_cancelled_crons_owned(hist);
        hist = h;
        if cron_chars != 0 {
            add_stat(&mut self.stats, "cancelled session cron", cron_chars as usize, 0);
            if let Value::Object(m) = &mut self.walk {
                m.insert("crons_cancelled_chars".into(), Value::from(cron_chars));
            }
        }
        if self.drop_summaries {
            let before = hist.len();
            hist.retain(|(_, d)| !truthy(get(d, "isCompactSummary").unwrap_or(&Value::Null)));
            if let Value::Object(m) = &mut self.walk {
                m.insert("summaries_dropped".into(), Value::from((before - hist.len()) as i64));
            }
        }
        self.recipe = recipe_of(Some(&self.selection))?;
        if self.recipe.is_some() {
            hist.retain(|(_, d)| get_str(d, "type") != Some("repl-mode"));
        }
        if hist.is_empty() {
            return Ok(FoldAnswer::Nothing);
        }
        self.cron_carry = pending_oneshots(&hist);
        if self.recipe.is_some() {
            // The lean and expert recipes are not ported here; refuse rather than fold without their plan.
            return Err(refused(format!(
                "the {} recipe is not ported in this module; only the legacy fold is",
                self.recipe.as_deref().unwrap_or("")
            )));
        }
        let last_ts = hist
            .iter()
            .map(|(_, d)| get_str(d, "timestamp").unwrap_or("").to_owned())
            .max()
            .unwrap_or_default();
        let end = parse_aware_timestamp(&last_ts).unwrap_or(0.0);
        self.cut = iso_utc_seconds(end - self.keep_recent_s as f64).chars().take(19).collect();
        // the legacy cut is printed without the offset
        if let Some(dot) = last_ts.find('T') {
            let _ = dot;
        }
        self.select(&hist)?;
        // The rolling token suffix preserves full records.
        self.suffix_from = hist.len();
        let mut spent = 0.0f64;
        for k in (0..hist.len()).rev() {
            spent += self.coef * sent_chars(&hist[k].1) as f64 + 0.25 * signature_chars(&hist[k].1) as f64;
            if spent > self.keep_recent_tokens as f64 {
                break;
            }
            self.suffix_from = k;
        }
        let out = self.legacy(hist, end)?;
        Ok(FoldAnswer::Folded(self.carry_oneshots(out)))
    }

    /// `_count`.
    fn count(&mut self, kind: &str, before: usize, after: usize) {
        add_stat(&mut self.stats, kind, before, after);
    }

    /// `_mark`.
    fn mark(&self, kind: &str, ident: &str, what: &str, n: usize) -> String {
        mark_text(&self.src, kind, ident, what, n)
    }

    /// `_select` — resolve caller lines once against the same history the fold consumes.
    fn select(&mut self, hist: &[(i64, Value)]) -> Result<(), Error> {
        let lines: HashSet<i64> = hist.iter().map(|(l, _)| *l).collect();
        let mut requested: HashMap<&str, HashSet<i64>> = HashMap::new();
        for kind in ["keep", "pointer"] {
            let sel = get(&self.selection, kind).unwrap_or(&Value::Null);
            if matches!(sel, Value::String(_)) {
                return Err(refused("caller selection wants source line numbers, not text"));
            }
            let mut set = HashSet::new();
            if let Value::Array(items) = sel {
                for line in items {
                    let ok = match line {
                        Value::Bool(_) => false,
                        Value::Number(n) => n.as_i64().map(|i| lines.contains(&i)).unwrap_or(false),
                        _ => false,
                    };
                    if !ok {
                        let shown = match line {
                            Value::Number(n) => n.to_string(),
                            other => format!("{other}"),
                        };
                        return Err(refused(format!(
                            "caller {kind} line {shown} is outside this fold's copied history"
                        )));
                    }
                    set.insert(line.as_i64().unwrap());
                }
            }
            requested.insert(kind, set);
        }
        if !requested["keep"].is_disjoint(&requested["pointer"]) {
            return Err(refused("the same caller-selected record cannot stay whole and become a pointer"));
        }
        if self.recipe.is_some()
            && requested.values().all(HashSet::is_empty)
        {
            self.selection = {
                let mut m = serde_json::Map::new();
                m.insert("keep".into(), Value::Array(Vec::new()));
                m.insert("pointer".into(), Value::Array(Vec::new()));
                Value::Object(m)
            };
            return Ok(());
        }
        // connected tool-id components
        let mut by_tool: HashMap<String, Vec<i64>> = HashMap::new();
        for (line, d) in hist {
            let mut ids: Vec<String> = uses(d).into_iter().collect();
            ids.extend(results(d));
            for tid in ids {
                by_tool.entry(tid).or_default().push(*line);
            }
        }
        let mut pairs: Vec<HashSet<i64>> = Vec::new();
        for tool_lines in by_tool.values() {
            let mut selected_lines: HashSet<i64> = tool_lines.iter().copied().collect();
            let (joined, rest): (Vec<_>, Vec<_>) =
                pairs.drain(..).partition(|pair| !selected_lines.is_disjoint(pair));
            for pair in joined {
                selected_lines.extend(pair);
            }
            pairs = rest;
            pairs.push(selected_lines);
        }
        let paired: HashSet<i64> = pairs.iter().flatten().copied().collect();
        let source: HashMap<i64, Value> = hist.iter().cloned().collect();
        for line in requested["keep"].difference(&paired) {
            let d = &source[line];
            let attach = get_str(d, "type") == Some("attachment");
            let tn = get_str(d, "type") == Some("user")
                && (origin_kind(d) == Some("task-notification") || stop_feedback_rec(d));
            if (attach || tn) && !(is_human(d) || is_kept_note(d) || is_midturn(d)) {
                let mut singleton = HashSet::new();
                singleton.insert(*line);
                pairs.push(singleton);
            }
        }
        let expand = |kind: &str| -> HashSet<i64> {
            let req = &requested[kind];
            let mut out = HashSet::new();
            for pair in &pairs {
                if !req.is_disjoint(pair) {
                    out.extend(pair.iter().copied());
                }
            }
            out
        };
        let mut keep = expand("keep");
        let pointer = expand("pointer");
        if self.recipe.is_some() {
            keep.extend(requested["keep"].iter().copied());
            if !requested["pointer"].is_subset(&pointer) {
                return Err(refused(format!(
                    "{} pointer selection must name a tool call or result; other old noise is selected by the recipe",
                    self.recipe.as_deref().unwrap_or("")
                )));
            }
        }
        if !keep.is_disjoint(&pointer) {
            return Err(refused("the same caller-selected tool pair cannot stay whole and become a pointer"));
        }
        let mut sorted_pointer: Vec<i64> = requested["pointer"].iter().copied().collect();
        sorted_pointer.sort();
        for line in &sorted_pointer {
            let d = &source[line];
            let text = format!(
                "{}{}",
                text_of(get(d, "rendered").unwrap_or(&Value::Null)),
                text_of(
                    get(d, "message")
                        .and_then(|m| if is_obj(m) { get(m, "content") } else { None })
                        .unwrap_or(&Value::Null)
                )
            );
            if is_human(d)
                || is_kept_note(d)
                || is_midturn(d)
                || !assistant_texts(d).is_empty()
                || truthy(get(d, "isCompactSummary").unwrap_or(&Value::Null))
                || text.contains(MARK)
            {
                return Err(refused(format!("caller pointer line {line} holds protected words or is already a pointer")));
            }
        }
        self.keep_lines = keep;
        self.pointer_groups = pairs.iter().filter(|g| !g.is_disjoint(&pointer)).cloned().collect();
        for group in &self.pointer_groups {
            for line in group {
                let d = &source[line];
                if uses(d).len() > 1 || results(d).len() > 1 {
                    return Err(refused("caller pointer on a shared tool record is ambiguous; keep that record whole"));
                }
            }
        }
        for line in &sorted_pointer {
            let d = &source[line];
            if is_human(d)
                || is_kept_note(d)
                || is_midturn(d)
                || !assistant_texts(d).is_empty()
                || truthy(get(d, "isCompactSummary").unwrap_or(&Value::Null))
            {
                return Err(refused(format!("caller pointer line {line} holds protected verbatim words")));
            }
        }
        self.pointer_lines = pointer;
        Ok(())
    }

    /// `_carry_oneshots` — carry each pending one-shot cron into the folded session as a `session_cron_carry` attachment.
    fn carry_oneshots(&mut self, mut records: Vec<Value>) -> Vec<Value> {
        if self.cron_carry.is_empty() {
            return records;
        }
        let mut surviving: HashSet<String> = HashSet::new();
        let mut surviving_calls: HashSet<(String, String)> = HashSet::new();
        for d in &records {
            let tur = get(d, "toolUseResult");
            if let Some(tur) = tur.filter(|t| is_obj(t)) {
                if get(tur, "recurring") == Some(&Value::Bool(false)) {
                    if let Some(id) = get_str(tur, "id") {
                        surviving.insert(id.to_owned());
                    }
                }
            }
            if let Some(Value::Array(c)) = content(d) {
                for b in c {
                    if get_str(b, "type") == Some("tool_use") && get_str(b, "name") == Some("CronCreate") {
                        let recurring_false = get(b, "input")
                            .and_then(|inp| get(inp, "recurring"))
                            .map(|r| r == &Value::Bool(false))
                            .unwrap_or(false);
                        if recurring_false {
                            let inp = get(b, "input").cloned().unwrap_or(Value::Object(Default::default()));
                            let cron = get_str(&inp, "cron").unwrap_or("").to_owned();
                            let prompt = get_str(&inp, "prompt").unwrap_or("").to_owned();
                            surviving_calls.insert((cron, prompt));
                        }
                    }
                }
            }
        }
        let kept: Vec<&PendingOneshot> = self
            .cron_carry
            .iter()
            .filter(|t| !surviving.contains(&t.id) && !surviving_calls.contains(&(t.cron.clone(), t.prompt.clone())))
            .collect();
        if kept.is_empty() {
            return records;
        }
        let tasks: Vec<Value> = kept.iter().map(|t| t.as_carry_value()).collect();
        self.carried_crons = kept.into_iter().cloned().collect();
        for d in records.iter_mut().rev() {
            let a = if get_str(d, "type") == Some("attachment") { get(d, "attachment").cloned() } else { None };
            if let Some(a) = a.filter(|a| is_obj(a) && get_str(a, "type") == Some("session_cron_carry")) {
                if let Some(Value::Array(existing)) = get(&a, "tasks").cloned() {
                    let have: HashSet<String> =
                        existing.iter().filter_map(|t| get_str(t, "id").map(str::to_owned)).collect();
                    let mut merged = existing.clone();
                    for t in &tasks {
                        if let Some(id) = get_str(t, "id") {
                            if !have.contains(id) {
                                merged.push(t.clone());
                            }
                        }
                    }
                    if let Some(obj) = d.get_mut("attachment").and_then(|a| a.as_object_mut()) {
                        obj.insert("tasks".into(), Value::Array(merged));
                    }
                    return records;
                }
            }
        }
        let stamp = records
            .iter()
            .map(|d| get_str(d, "timestamp").unwrap_or("").to_owned())
            .max()
            .unwrap_or_default();
        let mut attach = serde_json::Map::new();
        attach.insert("type".into(), Value::String("session_cron_carry".into()));
        attach.insert("tasks".into(), Value::Array(tasks));
        let mut m = serde_json::Map::new();
        m.insert("type".into(), Value::String("attachment".into()));
        m.insert("uuid".into(), Value::String(uuid4()));
        m.insert("timestamp".into(), Value::String(stamp));
        m.insert("attachment".into(), Value::Object(attach));
        records.push(Value::Object(m));
        records
    }


    /// `_legacy` — the whole pre-lean fold walk.
    fn legacy(&mut self, hist: Vec<(i64, Value)>, end: f64) -> Result<Vec<Value>, Error> {
        self.old_cut = if self.collapse_after_s != 0 {
            iso_utc_seconds(end - self.collapse_after_s as f64).chars().take(19).collect()
        } else {
            String::new()
        };
        // The API wants the reasoning of the last assistant message in an open tool loop.
        self.turn_start = hist
            .iter()
            .enumerate()
            .filter(|(_, (_, d))| {
                (get_str(d, "type") == Some("user")
                    && matches!(content(d), Some(Value::String(_)))
                    && !get(d, "isMeta").map(truthy).unwrap_or(false))
                    || is_human(d)
            })
            .map(|(k, _)| k as i64)
            .max()
            .unwrap_or(-1);
        let mut tools: HashMap<String, (Option<String>, Value)> = HashMap::new();
        for (_, d) in &hist {
            if get_str(d, "type") == Some("assistant") {
                if let Some(Value::Array(c)) = content(d) {
                    for b in c {
                        if get_str(b, "type") == Some("tool_use") {
                            if let Some(id) = get_str(b, "id") {
                                tools.insert(
                                    id.to_owned(),
                                    (
                                        get_str(b, "name").map(str::to_owned),
                                        get(b, "input").cloned().unwrap_or(Value::Object(Default::default())),
                                    ),
                                );
                            }
                        }
                    }
                }
            }
        }
        let mut newest: HashMap<String, usize> = HashMap::new();
        for (k, (_, d)) in hist.iter().enumerate() {
            if get_str(d, "type") == Some("attachment") {
                let ty = attachment(d).and_then(|a| get_str(a, "type")).unwrap_or("");
                if REPEATED.contains(&ty) || ty == "invoked_skills" {
                    newest.insert(ty.to_owned(), k);
                }
            }
            if stop_feedback_rec(d) {
                newest.insert("stop".to_owned(), k);
            }
        }
        let suffix_lines: HashSet<i64> = hist[self.suffix_from..].iter().map(|(l, _)| *l).collect();
        if !self.pointer_lines.is_disjoint(&suffix_lines) {
            return Err(refused("pointer selection includes a record in the protected whole suffix"));
        }
        let (drop, beacon_marks, wakes) = beacon_wakes(
            &hist,
            &tools,
            &newest,
            &self.keep_lines,
            &self.pointer_lines,
            self.suffix_from,
            &self.cut,
            &stop_feedback_rec,
            &self.beacon_patterns,
            &self.src,
            &mut self.stats,
            &mut self.dropped,
        );
        if let Value::Object(m) = &mut self.walk {
            m.insert("beacon_wakes".into(), Value::from(wakes));
        }
        let mut out: Vec<(i64, Value)> = Vec::new();
        let mut opened: HashSet<String> = HashSet::new();
        for (k, (line, mut d)) in hist.into_iter().enumerate() {
            if let Some(mark) = beacon_marks.get(&k) {
                out.push((k as i64, mark.clone()));
            }
            if drop.contains(&k) {
                continue;
            }
            if k >= self.suffix_from || self.keep_lines.contains(&line) {
                out.push((line, d));
                continue;
            }
            if timestamp_or_nine(&d).as_str() >= self.cut.as_str()
                || is_human(&d)
                || is_kept_note(&d)
                || is_midturn(&d)
            {
                if get_str(&d, "type") == Some("assistant") && self.drop_thinking {
                    self.reasoning(&mut d, k);
                    if content(&d).map(is_empty_content).unwrap_or(true) {
                        continue;
                    }
                }
                out.push((line, d));
                continue;
            }
            let t = get_str(&d, "type").unwrap_or("").to_owned();
            match t.as_str() {
                "user" => {
                    self.user(&mut d, line, k, &newest, &tools, &mut opened);
                    out.push((line, d));
                }
                "assistant" => {
                    self.assistant(&mut d, k);
                    if !content(&d).map(is_empty_content).unwrap_or(true) {
                        out.push((line, d));
                    }
                }
                "attachment" => {
                    self.attachment(&mut d, line, k, &newest);
                    out.push((line, d));
                }
                _ => out.push((line, d)),
            }
        }
        Ok(self.collapse(out))
    }

    /// `_reasoning` — reasoning blocks older than the last opener are left out.
    fn reasoning(&mut self, d: &mut Value, k: usize) {
        if k as i64 > self.turn_start {
            return;
        }
        let Some(Value::Array(c)) = content(d).cloned() else { return };
        let thinking: Vec<Value> = c
            .iter()
            .filter(|b| is_obj(b) && matches!(get_str(b, "type"), Some("thinking") | Some("redacted_thinking")))
            .cloned()
            .collect();
        if thinking.is_empty() {
            return;
        }
        let n: usize = thinking
            .iter()
            .map(|b| py_len_opt(get_str(b, "signature")) + py_len_opt(get_str(b, "thinking")) + py_len_opt(get_str(b, "data")))
            .sum();
        let kept: Vec<Value> = c.iter().filter(|b| !thinking.contains(b)).cloned().collect();
        if let Some(obj) = d.get_mut("message").and_then(|m| m.as_object_mut()) {
            obj.insert("content".into(), Value::Array(kept));
        }
        self.count("assistant: reasoning left out (signature chars)", n, 0);
    }

    /// `_notification` — a task notification keeps its head and points at the rest; on the tight rung, the pointer alone.
    fn notification(&self, text: &str, line: i64, kind: &str) -> Option<String> {
        if has_marker(text) {
            return None;
        }
        if self.tight {
            let task = task_id(text);
            let taskpart = task.map(|t| format!(" {t}")).unwrap_or_default();
            let short = format!("{MARK}{kind}{taskpart}, {} chars, source line {line} of {}]", py_len(text), self.src);
            return if py_len(&short) < py_len(text) { Some(short) } else { None };
        }
        if py_len(text) <= self.notice_chars + 200 {
            return None;
        }
        let head: String = text.chars().take(self.notice_chars).collect();
        let src8: String = self.src.chars().take(8).collect();
        Some(format!(
            "{head}\n{MARK}rest of the {kind}, {} chars, source line {line} of {src8}]",
            py_len(text) - self.notice_chars
        ))
    }

    /// `_user`.
    fn user(
        &mut self,
        d: &mut Value,
        line: i64,
        k: usize,
        newest: &HashMap<String, usize>,
        tools: &HashMap<String, (Option<String>, Value)>,
        opened: &mut HashSet<String>,
    ) {
        let Some(c) = content(d).cloned() else { return };
        if stop_feedback_rec(d) {
            if newest.get("stop") != Some(&k) {
                if let Value::String(s) = &c {
                    let n = py_len(s);
                    let src8: String = self.src.chars().take(8).collect();
                    let replacement = format!(
                        "{MARK}repeated Stop-hook feedback, {n} chars, source line {line} of {src8}; the newest copy is kept]"
                    );
                    set_message_content(d, &replacement);
                    self.count("system: repeated Stop-hook feedback", n, py_len(&replacement));
                }
            }
            return;
        }
        if let Value::String(s) = &c {
            if origin_kind(d) == Some("task-notification") {
                if let Some(short) = self.notification(s, line, "task notification") {
                    let before = jslen(s);
                    set_message_content(d, &short);
                    self.count("task notification (head kept)", before, jslen(&short));
                }
                return;
            }
        }
        let Some(Value::Array(blocks)) = content(d).cloned() else { return };
        for b in &blocks {
            if !is_obj(b) || get_str(b, "type") != Some("tool_result") {
                continue;
            }
            let contentv = get(b, "content").cloned().unwrap_or(Value::Null);
            let n = chars(&contentv);
            let s = text_of(&contentv);
            if n < self.min_chars || has_marker(&s) {
                continue;
            }
            let tid = get_str(b, "tool_use_id").unwrap_or("").to_owned();
            let (name, inp) = tools
                .get(&tid)
                .cloned()
                .unwrap_or((Some("?".to_owned()), Value::Object(Default::default())));
            let name = name.unwrap_or_else(|| "?".to_owned());
            let fp = get_str(&inp, "file_path").unwrap_or("").to_owned();
            let what = match name.as_str() {
                "Read" => {
                    if self.journal_hit(&fp) && !opened.contains(&fp) && numbered_match(&s) {
                        let (kept, e, ftns) = opening(&s, true);
                        if kept.chars().count() < s.chars().count() {
                            let label = format!(
                                "Read {fp} from line {}",
                                s.split('\n').take(e + 1).count()
                            );
                            let marker = self.mark("rest of journal report", &tid, &label, s.chars().count() - kept.chars().count());
                            let combined = format!("{kept}\n{marker}");
                            set_block_content(d, &tid, &combined);
                            opened.insert(fp.clone());
                            self.rep.push(basename(&fp));
                            let after = jslen(&combined);
                            let ftns_label = if ftns { " + FOR THE NEXT STEP" } else { "" };
                            self.count(&format!("result: journal report (opening{ftns_label} kept)"), n, after);
                            continue;
                        }
                    }
                    format!("Read {fp}")
                }
                "Bash" => {
                    let desc = get_str(&inp, "description").unwrap_or("");
                    format!("Bash: {}", first_n(desc, 90))
                }
                _ => {
                    let detail = get_str(&inp, "description")
                        .or_else(|| get_str(&inp, "file_path"))
                        .or_else(|| get_str(&inp, "pattern"))
                        .unwrap_or("");
                    format!("{name}: {}", first_n(detail, 90))
                }
            };
            let what = what.replace('|', "/").replace('\n', " ");
            let marker = self.mark(&format!("{name} result"), &tid, &what, n);
            let after = jslen(&marker);
            set_block_content(d, &tid, &marker);
            let kind = if name == "Read" && self.journal_hit(&fp) { "journal read".to_owned() } else { name.clone() };
            self.count(&format!("result: {kind}"), n, after);
        }
        if let Some(obj) = d.as_object_mut() {
            obj.remove("toolUseResult");
        }
    }

    /// Whether `fp` lies under this fold's journal folder (`journal_dir`, default empty).
    fn journal_hit(&self, fp: &str) -> bool {
        if self.journal.is_empty() {
            return false;
        }
        let prefix = format!("{}/", self.journal.trim_end_matches('/'));
        fp.starts_with(&prefix)
    }

    /// `_assistant` — long string input fields become a marker.
    fn assistant(&mut self, d: &mut Value, k: usize) {
        if !matches!(content(d), Some(Value::Array(_))) {
            return;
        }
        if self.drop_thinking {
            self.reasoning(d, k);
        }
        let Some(Value::Array(c)) = content(d).cloned() else { return };
        for (idx, b) in c.iter().enumerate() {
            if !is_obj(b) || get_str(b, "type") != Some("tool_use") {
                continue;
            }
            let Some(inp) = get(b, "input").cloned().filter(is_obj) else { continue };
            let name = get_str(b, "name").unwrap_or("").to_owned();
            let id = get_str(b, "id").unwrap_or("").to_owned();
            let mut keys: Vec<String> = inp.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
            keys.sort();
            for key in keys {
                let v = get(&inp, &key).cloned().unwrap_or(Value::Null);
                let Some(vs) = v.as_str() else { continue };
                if py_len(vs) <= self.input_chars {
                    continue;
                }
                let stripped = vs.trim_start_matches([':', ' ']);
                if is_marker(stripped) {
                    continue;
                }
                let n0 = block_chars(b);
                let m = format!("{MARK}{name} {key}, {} chars | cv cat --input {} {id}]", py_len(vs), self.src);
                let newval = if (name.as_str(), key.as_str()) == ("Bash", "command") {
                    format!(": \"{}\"", m.replace('"', "'"))
                } else {
                    m
                };
                let mut probe = serde_json::Map::new();
                probe.insert("type".into(), Value::String("tool_use".into()));
                probe.insert("name".into(), Value::String(name.clone()));
                let mut inpm = serde_json::Map::new();
                inpm.insert(key.clone(), Value::String(newval.clone()));
                probe.insert("input".into(), Value::Object(inpm));
                let after = block_chars(&Value::Object(probe));
                if let Some(blocks) = d
                    .get_mut("message")
                    .and_then(|m| m.as_object_mut())
                    .and_then(|m| m.get_mut("content"))
                    .and_then(Value::as_array_mut)
                {
                    if let Some(bm) = blocks.get_mut(idx).and_then(Value::as_object_mut) {
                        if let Some(inpm) = bm.get_mut("input").and_then(Value::as_object_mut) {
                            inpm.insert(key.clone(), Value::String(newval));
                        }
                    }
                }
                self.count(&format!("input: {name}"), n0, after);
            }
        }
    }

    /// `_attachment`.
    fn attachment(&mut self, d: &mut Value, line: i64, k: usize, newest: &HashMap<String, usize>) {
        let a = get(d, "attachment").cloned().unwrap_or(Value::Object(Default::default()));
        let ty = get_str(&a, "type").unwrap_or("").to_owned();
        let ev = get_str(&a, "hookEvent").unwrap_or("").to_owned();
        let n = rendered_chars(d);
        if self.tight && ty == "task_status" && n > 120 {
            let text = format!("{MARK}task status, {n} chars, source line {line} of {}]", self.src);
            set_rendered(d, &text);
            let after = rendered_chars(d);
            self.count("tight: task status", n, after);
            return;
        }
        let machine = self.tight && (HOOK_FOLD.contains(&ty.as_str()) || is_delivery(d));
        let rendered_ok = matches!(get(d, "rendered"), Some(Value::Array(_)));
        if (n < self.min_chars && !(machine && n > 120)) || !rendered_ok {
            return;
        }
        let r = match get(d, "rendered").cloned() {
            Some(Value::Array(r)) => r,
            _ => return,
        };
        if r.iter().any(|x| is_obj(x) && has_marker(&text_of(get(x, "content").unwrap_or(&Value::Null)))) {
            return;
        }
        let src8: String = self.src.chars().take(8).collect();
        if is_delivery(d) {
            let kind = if get_str(&a, "commandMode") == Some("task-notification") {
                "queued task notification"
            } else {
                "peer message"
            };
            let text = if r.len() == 1 && is_obj(&r[0]) {
                text_of(get(&r[0], "content").unwrap_or(&Value::Null))
            } else {
                String::new()
            };
            if !text.is_empty() {
                if let Some(short) = self.notification(&text, line, kind) {
                    set_rendered(d, &short);
                    let after = rendered_chars(d);
                    self.count(&format!("{kind} (head kept)"), n, after);
                }
            }
        } else if HOOK_FOLD.contains(&ty.as_str()) {
            let label = if ev.is_empty() { ty.clone() } else { ev.clone() };
            let text = format!("{MARK}{label} hook text, {n} chars, source line {line} of {src8}]");
            set_rendered(d, &text);
            let after = rendered_chars(d);
            self.count(&format!("hook: {ty} ({ev})"), n, after);
        } else if ty == "invoked_skills" {
            if newest.get(&ty) != Some(&k) {
                let text =
                    format!("{MARK}invoked-skills dump, {n} chars, source line {line} of {src8}; the newest copy is kept]");
                set_rendered(d, &text);
                let after = rendered_chars(d);
                self.count("system: repeated invoked_skills", n, after);
                return;
            }
            let body = if !r.is_empty() { text_of(get(&r[0], "content").unwrap_or(&Value::Null)) } else { String::new() };
            let mut keep: Vec<String> = Vec::new();
            if let Some(Value::Array(skills)) = get(&a, "skills") {
                for s in skills {
                    let nm = get_str(s, "name").unwrap_or("");
                    if self.keep_skills.iter().any(|kk| kk == nm) {
                        if let Some(ct) = get_str(s, "content") {
                            keep.push(ct.to_owned());
                        }
                    }
                }
            }
            let mut spans: Vec<(usize, usize)> = keep
                .iter()
                .filter_map(|x| body.find(x.as_str()).map(|at| (at, x.len())))
                .collect();
            spans.sort();
            let kept: String = spans.iter().map(|(at, ln)| &body[*at..*at + *ln]).collect::<Vec<_>>().join("\n");
            if kept.chars().count() < body.chars().count() {
                let text = format!(
                    "{kept}\n{MARK}the rest of the invoked-skills dump, every skill but {} | source line {line} of {} | {} chars]",
                    self.keep_skills.join(", "),
                    self.src,
                    body.chars().count() - kept.chars().count()
                );
                set_rendered(d, &text);
                let after = rendered_chars(d);
                self.count("system: invoked-skills dump", n, after);
            }
        } else if REPEATED.contains(&ty.as_str()) {
            if newest.get(&ty) != Some(&k) {
                let text = format!("{MARK}repeated {ty} block, {n} chars, source line {line} of {src8}; the newest copy is kept]");
                set_rendered(d, &text);
                let after = rendered_chars(d);
                self.count(&format!("system: repeated {ty}"), n, after);
            }
        } else if ty == "file" {
            let fp = get_str(&a, "filename").unwrap_or("").to_owned();
            if n > self.input_chars {
                let text = format!("{MARK}file attachment {fp}, {n} chars, source line {line} of {src8}]");
                set_rendered(d, &text);
                let after = rendered_chars(d);
                self.count("file attachment: other", n, after);
            }
        }
    }

    /// `_earlier` — a block holding a marker naming ANOTHER session.
    fn earlier(&self, block: &Value) -> bool {
        let text = if get_str(block, "type") == Some("tool_use") {
            let mut parts: Vec<String> = Vec::new();
            if let Some(obj) = get(block, "input").and_then(Value::as_object) {
                let mut keys: Vec<&String> = obj.keys().collect();
                keys.sort();
                for kk in keys {
                    if let Some(v) = obj.get(kk).and_then(Value::as_str) {
                        parts.push(v.to_owned());
                    }
                }
            }
            parts.join("\n")
        } else {
            text_of(get(block, "content").unwrap_or(&Value::Null))
        };
        has_marker(&text)
            && !text.contains(&format!("cv cat {} ", self.src))
            && !text.contains(&format!("cv cat --input {} ", self.src))
    }

    /// `_earlier_attachment`.
    fn earlier_attachment(&self, d: &Value) -> bool {
        let r = get(d, "rendered").cloned().unwrap_or(Value::Null);
        let text = r
            .as_array()
            .and_then(|a| a.first())
            .filter(|x| is_obj(x))
            .and_then(|x| get_str(x, "content"))
            .unwrap_or("");
        let src8: String = self.src.chars().take(8).collect();
        is_marker(text) && !text.contains(&format!(" of {src8}"))
    }

    /// `_collapse` — runs of older tool calls become one marker each.
    fn collapse(&mut self, records: Vec<(i64, Value)>) -> Vec<Value> {
        let mut keep_ids: HashSet<String> = HashSet::new();
        for (_, d) in &records {
            if get_str(d, "type") == Some("assistant") {
                if let Some(Value::Array(c)) = content(d) {
                    for b in c {
                        if get_str(b, "type") == Some("tool_use") && self.earlier(b) {
                            if let Some(id) = get_str(b, "id") {
                                keep_ids.insert(id.to_owned());
                            }
                        }
                    }
                }
            }
            if get_str(d, "type") == Some("user") {
                if let Some(Value::Array(c)) = content(d) {
                    for b in c {
                        if get_str(b, "type") == Some("tool_result") {
                            let t = text_of(get(b, "content").unwrap_or(&Value::Null));
                            if t.contains(&format!("{MARK}rest of journal report")) || self.earlier(b) {
                                if let Some(id) = get_str(b, "tool_use_id") {
                                    keep_ids.insert(id.to_owned());
                                }
                            }
                        }
                    }
                }
            }
        }
        if !self.keep_lines.is_empty() {
            for (ln, d) in &records {
                if self.keep_lines.contains(ln) {
                    let mut ids: Vec<String> = uses(d).into_iter().collect();
                    ids.extend(results(d));
                    for tid in ids {
                        keep_ids.insert(tid);
                    }
                }
            }
        }
        let selected: HashSet<i64> = self.pointer_groups.iter().flatten().copied().collect();
        let record_lines: HashSet<i64> = records.iter().map(|(ln, _)| *ln).collect();
        let mut missing: Vec<i64> = selected.difference(&record_lines).copied().collect();
        if !missing.is_empty() {
            missing.sort();
            // Kept as a refusal signal: return the records unchanged rather than fabricating a pointer.
            return records.into_iter().map(|(_, d)| d).collect();
        }
        let mut out: Vec<Option<Value>> = Vec::new();
        let mut run: Vec<(i64, usize, Option<String>)> = Vec::new();
        let mut gone: HashSet<String> = HashSet::new();
        let mut emitted: HashSet<Vec<i64>> = HashSet::new();
        let mut slot: Vec<usize> = Vec::new();
        let tight = self.tight;
        let src = self.src.clone();
        let mut stats = std::mem::take(&mut self.stats);

        let flush = |run: &mut Vec<(i64, usize, Option<String>)>,
                     out: &mut Vec<Option<Value>>,
                     slot: &mut Vec<usize>,
                     stats: &mut FoldStats| {
            if run.is_empty() {
                return;
            }
            let lines: Vec<i64> = run.iter().map(|x| x.0).collect();
            let calls: usize = run.iter().map(|x| x.1).sum();
            let mut marker = None;
            if calls > 0 {
                let ts: Vec<&String> = run.iter().filter_map(|x| x.2.as_ref()).collect();
                let first = ts.first().map(|s| s.get(11..16).unwrap_or("?")).unwrap_or("?");
                let last = ts.last().map(|s| s.get(11..16).unwrap_or("?")).unwrap_or("?");
                let text = format!(
                    "{MARK}{calls} tool calls and their results, {first}Z to {last}Z, source lines {}-{} of {src} | each call: cv cat {src} <tool_use_id>]",
                    lines.iter().min().copied().unwrap_or(0),
                    lines.iter().max().copied().unwrap_or(0)
                );
                let stamp = if !slot.is_empty() {
                    ts.first().map(|s| (*s).clone()).unwrap_or_default()
                } else {
                    ts.last().map(|s| (*s).clone()).unwrap_or_default()
                };
                let mut m = serde_json::Map::new();
                m.insert("type".into(), Value::String("user".into()));
                m.insert("uuid".into(), Value::String(uuid4()));
                m.insert("timestamp".into(), Value::String(stamp));
                m.insert("isMeta".into(), Value::Bool(false));
                let mut msg = serde_json::Map::new();
                msg.insert("role".into(), Value::String("user".into()));
                msg.insert("content".into(), Value::String(text.clone()));
                m.insert("message".into(), Value::Object(msg));
                add_stat(stats, "collapsed: runs of older tool calls (one marker each)", 0, jslen(&text));
                marker = Some(Value::Object(m));
            }
            if let Some(idx) = slot.pop() {
                out[idx] = marker;
            } else if let Some(marker) = marker {
                out.push(Some(marker));
            }
            run.clear();
        };

        let narration = self.narration && !self.old_cut.is_empty();
        let narrating = if narration { self.narration_plan(&records, &keep_ids) } else { HashSet::new() };
        // The source records the pointers read, lent out of the fold for this walk and handed back after it.
        let hist = std::mem::take(&mut self.recs);

        for (line, mut d) in records {
            let uuid = get_str(&d, "uuid").map(str::to_owned);
            if let Some(u) = &uuid {
                if narrating.contains(u) {
                    self.narrated.insert(u.clone());
                    let ch = chars(&content(&d).cloned().unwrap_or(Value::Null));
                    add_stat(&mut stats, "collapsed: narration beside a collapsed tool call", ch, 0);
                    if tight && run.is_empty() {
                        slot.push(out.len());
                        out.push(None);
                    }
                    run.push((line, 0, get_str(&d, "timestamp").map(str::to_owned)));
                    continue;
                }
            }
            if selected.contains(&line) {
                flush(&mut run, &mut out, &mut slot, &mut stats);
                let group = self.pointer_groups.iter().find(|g| g.contains(&line)).cloned();
                if let Some(group) = group {
                    let mut sorted: Vec<i64> = group.iter().copied().collect();
                    sorted.sort();
                    if !emitted.contains(&sorted) {
                        out.push(Some(self.pointer(&group, &hist)));
                        emitted.insert(sorted);
                    }
                }
                continue;
            }
            let old = !self.old_cut.is_empty() && timestamp_or_nine(&d).as_str() < self.old_cut.as_str();
            let c = content(&d).cloned().unwrap_or(Value::Null);
            let t = get_str(&d, "type").unwrap_or("");
            let all_tool_use = matches!(&c, Value::Array(a) if !a.is_empty()
                && a.iter().all(|b| is_obj(b) && get_str(b, "type") == Some("tool_use")));
            if old && t == "assistant" && all_tool_use {
                let ids: HashSet<String> = c
                    .as_array()
                    .map(|a| a.iter().filter_map(|b| get_str(b, "id").map(str::to_owned)).collect())
                    .unwrap_or_default();
                if ids.is_disjoint(&keep_ids) {
                    let n = chars(&c);
                    gone.extend(ids.iter().cloned());
                    add_stat(&mut stats, "collapsed: tool calls", n, 0);
                    let calls = c.as_array().map(|a| a.len()).unwrap_or(0);
                    if tight && run.is_empty() {
                        slot.push(out.len());
                        out.push(None);
                    }
                    run.push((line, calls, get_str(&d, "timestamp").map(str::to_owned)));
                    continue;
                }
            }
            let all_gone_results = matches!(&c, Value::Array(a) if !a.is_empty()
                && a.iter().all(|b| is_obj(b)
                    && get_str(b, "type") == Some("tool_result")
                    && get_str(b, "tool_use_id").map(|t| gone.contains(t)).unwrap_or(false)));
            if t == "user" && all_gone_results {
                let n = chars(&c);
                add_stat(&mut stats, "collapsed: tool results", n, 0);
                if tight && run.is_empty() {
                    slot.push(out.len());
                    out.push(None);
                }
                run.push((line, 0, get_str(&d, "timestamp").map(str::to_owned)));
                continue;
            }
            let ty_attach = attachment(&d).and_then(|a| get_str(a, "type")).unwrap_or("");
            if old && t == "attachment" && HOOK_FOLD.contains(&ty_attach) && !run.is_empty() && !self.earlier_attachment(&d) {
                let n = rendered_chars(&d);
                add_stat(&mut stats, "collapsed: hook text inside a run", n, 0);
                continue;
            }
            let joins = tight_joins(&d);
            let close_here = if tight { !joins } else { matches!(t, "user" | "assistant") };
            if close_here {
                flush(&mut run, &mut out, &mut slot, &mut stats);
            }
            let _ = d.as_object_mut().map(|o| o.remove("_line"));
            out.push(Some(d));
        }
        flush(&mut run, &mut out, &mut slot, &mut stats);
        self.recs = hist;
        self.stats = stats;
        let flat: Vec<Value> = out.into_iter().flatten().collect();
        compact_pointer_runs(flat, &mut self.stats, &self.src)
    }

    /// The pointer record for a caller-selected tool pair.
    fn pointer(&self, group: &HashSet<i64>, hist: &[(i64, Value)]) -> Value {
        let mut count = 0usize;
        let mut seen: HashSet<String> = HashSet::new();
        for (line0, d) in hist {
            if group.contains(line0) {
                if let Some(Value::Array(c)) = content(d) {
                    for b in c {
                        if is_obj(b) && get_str(b, "type") == Some("tool_use") {
                            if let Some(id) = get_str(b, "id") {
                                if seen.insert(id.to_owned()) {
                                    count += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        let grammar = if count > 1 {
            format!("{count} tool calls and their results")
        } else {
            "1 tool call and its result".to_owned()
        };
        let min = group.iter().min().copied().unwrap_or(0);
        let max = group.iter().max().copied().unwrap_or(0);
        let text = format!("{MARK}{grammar}, selected by the caller, source lines {min}-{max} of {} | cv cat {} <tool_use_id>]", self.src, self.src);
        let ts = hist
            .iter()
            .find(|(l, _)| *l == min)
            .and_then(|(_, d)| get_str(d, "timestamp"))
            .unwrap_or("")
            .to_owned();
        let mut m = serde_json::Map::new();
        m.insert("type".into(), Value::String("user".into()));
        m.insert("uuid".into(), Value::String(uuid4()));
        m.insert("timestamp".into(), Value::String(ts));
        m.insert("isMeta".into(), Value::Bool(false));
        let mut msg = serde_json::Map::new();
        msg.insert("role".into(), Value::String("user".into()));
        msg.insert("content".into(), Value::String(text));
        m.insert("message".into(), Value::Object(msg));
        Value::Object(m)
    }

    /// `_narration_plan` — the uuids of narration records that go with their message's collapsed tool calls.
    fn narration_plan(&self, records: &[(i64, Value)], keep_ids: &HashSet<String>) -> HashSet<String> {
        let collapses = |d: &Value| -> bool {
            let c = content(d).cloned().unwrap_or(Value::Null);
            matches!(&c, Value::Array(a) if !a.is_empty()
                && a.iter().all(|b| is_obj(b) && get_str(b, "type") == Some("tool_use")))
                && {
                    let ids: HashSet<String> = c
                        .as_array()
                        .map(|a| a.iter().filter_map(|b| get_str(b, "id").map(str::to_owned)).collect())
                        .unwrap_or_default();
                    ids.is_disjoint(keep_ids)
                }
                && timestamp_or_nine(d).as_str() < self.old_cut.as_str()
        };
        let mids: HashSet<String> = records
            .iter()
            .filter(|(_, d)| get_str(d, "type") == Some("assistant") && collapses(d))
            .filter_map(|(_, d)| get(d, "message").and_then(|m| get_str(m, "id")).map(str::to_owned))
            .collect();
        let said: Vec<String> = hist_texts(&self.recs);
        let mut out = HashSet::new();
        for (_, d) in records {
            let c = content(d).cloned().unwrap_or(Value::Null);
            let is_text_only = matches!(&c, Value::Array(a) if !a.is_empty()
                && a.iter().all(|b| is_obj(b) && get_str(b, "type") == Some("text")));
            let mid = get(d, "message").and_then(|m| get_str(m, "id")).unwrap_or("");
            if get_str(d, "type") != Some("assistant")
                || !is_text_only
                || !mids.contains(mid)
                || timestamp_or_nine(d).as_str() >= self.old_cut.as_str()
            {
                continue;
            }
            let text: String = c
                .as_array()
                .map(|a| a.iter().filter_map(|b| get_str(b, "text")).collect::<Vec<_>>().join(""))
                .unwrap_or_default();
            if said.iter().any(|q| !q.trim().is_empty() && text.contains(q.trim())) {
                continue;
            }
            if let Some(u) = get_str(d, "uuid") {
                out.insert(u.to_owned());
            }
        }
        out
    }
}

fn hist_texts(recs: &[(i64, Value)]) -> Vec<String> {
    let mut out = Vec::new();
    for (_, h) in recs {
        if is_human(h) || is_midturn(h) {
            let c = content(h).cloned().unwrap_or(Value::Null);
            let t = match &c {
                Value::String(s) => Some(s.clone()),
                other => Some(text_of(other)),
            };
            if let Some(t) = t {
                if t.trim().chars().count() >= 24 {
                    out.push(t);
                }
            }
        }
    }
    out
}

fn is_empty_content(c: &Value) -> bool {
    match c {
        Value::Array(a) => a.is_empty(),
        Value::String(s) => s.is_empty(),
        _ => true,
    }
}

fn first_n(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn basename(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_owned()
}

fn set_message_content(d: &mut Value, text: &str) {
    if let Some(msg) = d.get_mut("message").and_then(|m| m.as_object_mut()) {
        msg.insert("content".into(), Value::String(text.to_owned()));
    }
}

fn set_block_content(d: &mut Value, tid: &str, text: &str) {
    if let Some(Value::Array(blocks)) = d.get_mut("message").and_then(|m| m.as_object_mut()).and_then(|m| m.get_mut("content")) {
        for b in blocks.iter_mut() {
            if get_str(b, "tool_use_id") == Some(tid) {
                if let Some(obj) = b.as_object_mut() {
                    obj.insert("content".into(), Value::String(text.to_owned()));
                }
            }
        }
    }
}

fn set_rendered(d: &mut Value, text: &str) {
    let mut row = serde_json::Map::new();
    row.insert("content".into(), Value::String(text.to_owned()));
    if let Some(obj) = d.as_object_mut() {
        obj.insert("rendered".into(), Value::Array(vec![Value::Object(row)]));
    }
}

/// `compact_pointer_runs` — collapse consecutive fold pointer markers into grouped pointers.
fn compact_pointer_runs(records: Vec<Value>, stats: &mut FoldStats, _src: &str) -> Vec<Value> {
    /// The two running totals one flush updates.
    #[derive(Default)]
    struct Totals {
        chars_after: usize,
        runs_compacted: i64,
    }

    let mut out: Vec<Value> = Vec::new();
    let mut run_recs: Vec<Value> = Vec::new();
    let mut run_parsed: Vec<ParsedPointer> = Vec::new();
    let mut chars_before = 0usize;
    let mut totals = Totals::default();

    fn flush(
        run_recs: &mut Vec<Value>,
        run_parsed: &mut Vec<ParsedPointer>,
        out: &mut Vec<Value>,
        totals: &mut Totals,
    ) {
        if run_recs.is_empty() {
            return;
        }
        if run_recs.len() == 1 {
            chars_after_add(run_parsed, &mut totals.chars_after);
            out.push(run_recs[0].clone());
            run_recs.clear();
            run_parsed.clear();
            return;
        }
        let mut by_src: BTreeMap<String, Vec<(i64, i64)>> = BTreeMap::new();
        let mut src_order: Vec<String> = Vec::new();
        let mut total_count = 0i64;
        for p in run_parsed.iter() {
            total_count += p.count;
            for (src, rngs) in &p.entries {
                if !by_src.contains_key(src) {
                    src_order.push(src.clone());
                }
                by_src.entry(src.clone()).or_default().extend(rngs.iter().copied());
            }
        }
        let first = run_recs[0].clone();
        let text = if src_order.len() == 1 {
            let src0 = src_order[0].clone();
            let merged = merge_line_ranges(&by_src[&src0]);
            let text = grouped_pointer_text(&src0, &merged, total_count, None);
            let mut meta = serde_json::Map::new();
            meta.insert("source".into(), Value::String(src0));
            meta.insert("ranges".into(), ranges_value(&merged));
            meta.insert("count".into(), Value::from(total_count));
            make_group_record(&first, &text, Value::Object(meta), out, run_recs, run_parsed, totals);
            return;
        } else {
            let mut entries: Vec<PointerEntry> = Vec::new();
            for src in &src_order {
                let merged = merge_line_ranges(&by_src[src]);
                entries.push(PointerEntry { source: src.clone(), ranges: merged, alias: None });
            }
            grouped_multi_pointer_text(&entries, total_count)
        };
        let mut meta_sources: Vec<Value> = Vec::new();
        for src in &src_order {
            let merged = merge_line_ranges(&by_src[src]);
            let mut e = serde_json::Map::new();
            e.insert("source".into(), Value::String(src.clone()));
            e.insert("ranges".into(), ranges_value(&merged));
            meta_sources.push(Value::Object(e));
        }
        let mut meta = serde_json::Map::new();
        meta.insert("sources".into(), Value::Array(meta_sources));
        meta.insert("count".into(), Value::from(total_count));
        make_group_record(&first, &text, Value::Object(meta), out, run_recs, run_parsed, totals);
    }

    fn make_group_record(
        first: &Value,
        text: &str,
        meta: Value,
        out: &mut Vec<Value>,
        run_recs: &mut Vec<Value>,
        run_parsed: &mut Vec<ParsedPointer>,
        totals: &mut Totals,
    ) {
        let all_meta = run_recs.iter().all(|r| get(r, "isMeta").map(truthy).unwrap_or(false));
        let mut m = serde_json::Map::new();
        m.insert("type".into(), Value::String("user".into()));
        m.insert("uuid".into(), Value::String(uuid4()));
        m.insert("timestamp".into(), Value::String(get_str(first, "timestamp").unwrap_or("").to_owned()));
        m.insert("isMeta".into(), Value::Bool(all_meta));
        m.insert(POINTER_GROUP_KEY.into(), meta);
        let mut msg = serde_json::Map::new();
        msg.insert("role".into(), Value::String("user".into()));
        msg.insert("content".into(), Value::String(text.to_owned()));
        m.insert("message".into(), Value::Object(msg));
        out.push(Value::Object(m));
        totals.runs_compacted += 1;
        totals.chars_after += py_len(text);
        run_recs.clear();
        run_parsed.clear();
    }

    fn chars_after_add(run_parsed: &[ParsedPointer], chars_after: &mut usize) {
        if let Some(p) = run_parsed.first() {
            *chars_after += py_len(&p.text);
        }
    }

    for rec in records {
        match parse_pointer_marker(&rec, None) {
            None => {
                flush(&mut run_recs, &mut run_parsed, &mut out, &mut totals);
                out.push(rec);
            }
            Some(p) => {
                chars_before += py_len(&p.text);
                run_recs.push(rec);
                run_parsed.push(p);
            }
        }
    }
    flush(&mut run_recs, &mut run_parsed, &mut out, &mut totals);
    if totals.runs_compacted > 0 {
        add_stat(stats, "pointer compaction (grouped same-session runs)", chars_before, totals.chars_after);
    }
    out
}

fn ranges_value(ranges: &[(i64, i64)]) -> Value {
    Value::Array(
        ranges
            .iter()
            .map(|(a, b)| Value::Array(vec![Value::from(*a), Value::from(*b)]))
            .collect(),
    )
}

#[cfg(test)]
mod pointer_compaction_stats_tooth {
    use super::*;

    //   D OUT=['[folded 1 pointers; source lines 3 of 11111111-... — note: 😀]', 'a human line',
    //          '[folded 2 pointers; source lines 3, 5 of 11111111-...]']
    //   D STATS={"chars_after": 163, "chars_before": 235, "chars_saved": 72, "markers_after": 2,
    //            "markers_before": 3, "runs_compacted": 1, "singletons_aliased": 0}
    //
    // `chars_after` 163 = the singleton marker's own text (85 Python chars, the 😀 counting ONCE) plus the
    // grouped pointer's text (78). A port that omits the grouped text reports 85; one that counts UTF-16
    // instead of Python characters reports 86 for the singleton. Both are RED here.

    const U: &str = "11111111-1111-1111-1111-111111111111";

    fn marker(uuid: &str, text: &str) -> Value {
        serde_json::json!({
            "type": "user",
            "uuid": uuid,
            "timestamp": "2026-12-01T00:00:00Z",
            "isMeta": true,
            "message": {"role": "user", "content": text},
        })
    }

    #[test]
    fn grouped_pointer_chars_after_uses_scalar_char_len() {
        let singleton = format!("[folded 1 pointers; source lines 3 of {U} \u{2014} note: \u{1F600}]");
        let human = serde_json::json!({
            "type": "user",
            "uuid": "h",
            "timestamp": "2026-12-01T00:00:00Z",
            "message": {"role": "user", "content": "a human line"},
        });
        let records = vec![
            marker("a", &singleton),
            human,
            marker("b", &format!("[folded 1 pointers; source lines 3 of {U}]")),
            marker("c", &format!("[folded 1 pointers; source lines 5 of {U}]")),
        ];
        let mut stats = FoldStats::new();
        let out = compact_pointer_runs(records, &mut stats, U);

        // The grouped record is the only one that carries a pointer group; its text is the oracle's.
        let grouped: Vec<&Value> = out.iter().filter(|d| get(d, POINTER_GROUP_KEY).is_some()).collect();
        assert_eq!(grouped.len(), 1, "one grouped pointer from the run of two");
        let grouped_text = get(grouped[0], "message")
            .and_then(|m| get_str(m, "content"))
            .unwrap_or("");
        assert_eq!(
            grouped_text,
            format!("[folded 2 pointers; source lines 3, 5 of {U}]"),
            "the grouped pointer text matches the expected format"
        );

        let row = stats
            .get("pointer compaction (grouped same-session runs)")
            .copied()
            .expect("the grouped-run stat is recorded");
        assert_eq!(row, [1, 235, 163], "expected [1, 235, 163] for this fixture");
    }
}

#[cfg(test)]
mod len_unit_sweep_tooth {
    use super::*;

    // U+1F600: 1 Python char, 2 UTF-16 units.
    const E: &str = "\u{1F600}";

    #[test]
    fn signature_chars_counts_python_code_points() {
        let rec = serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [
                {"type": "thinking", "signature": format!("sig{E}"), "thinking": format!("th{E}")},
                {"type": "redacted_thinking", "data": format!("d{E}")},
            ]},
        });
        assert_eq!(signature_chars(&rec), 6, "signature_chars counts 6 Unicode scalars (sig\u{1F600}=4, d\u{1F600}=2)");
    }

    #[test]
    fn reasoning_stat_counts_python_code_points() {
        let mut f = Fold::new(Vec::new(), "src");
        f.turn_start = 5;
        let mut d = serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [
                {"type": "thinking", "signature": format!("sig{E}"), "thinking": format!("th{E}")},
                {"type": "redacted_thinking", "data": format!("d{E}")},
                {"type": "text", "text": "keep"},
            ]},
        });
        f.reasoning(&mut d, 0);
        let row = f.stats.get("assistant: reasoning left out (signature chars)").copied().expect("stat recorded");
        assert_eq!(row, [1, 9, 0], "expected [1, 9, 0] (sig\u{1F600}+th\u{1F600}+d\u{1F600})");
    }

    #[test]
    fn stop_feedback_stat_counts_python_code_points() {
        let mut f = Fold::new(Vec::new(), "src");
        let mut d = serde_json::json!({
            "type": "user",
            "isMeta": true,
            "message": {"role": "user", "content": format!("Stop hook feedback {E} padding")},
        });
        // k=0 differs from newest["stop"]=1, so this is not the newest copy and gets replaced.
        f.user(&mut d, 3, 0, &HashMap::from([("stop".to_owned(), 1usize)]), &HashMap::new(), &mut HashSet::new());
        let row = f.stats.get("system: repeated Stop-hook feedback").copied().expect("stat recorded");
        assert_eq!(row, [1, 28, 93], "expected [1, 28, 93] (content scalar len 28, replacement 93)");
    }

    #[test]
    fn notification_rest_count_and_threshold_use_python_len() {
        let mut f = Fold::new(Vec::new(), "src");
        f.notice_chars = 10;
        let text = format!("HEAD{E}{E}{E}TAIL{}", "x".repeat(250));
        let out = f.notification(&text, 7, "task notification").expect("over the threshold, so trimmed");
        assert_eq!(
            out,
            format!("HEAD{E}{E}{E}TAI\n{MARK}rest of the task notification, 251 chars, source line 7 of src]"),
            "expected 251 (= scalar len 261 - notice_chars 10)"
        );
    }

    #[test]
    fn tight_notification_size_uses_python_len() {
        let mut f = Fold::new(Vec::new(), "src");
        f.tight = true;
        let text = format!("hi <task-id>abc</task-id> {E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}{E}");
        let out = f.notification(&text, 9, "task notification").expect("shorter than the text, so trimmed");
        assert_eq!(
            out,
            format!("{MARK}task notification abc, 66 chars, source line 9 of src]"),
            "expected 66 (scalar len of the 40-emoji notification)"
        );
    }

    #[test]
    fn assistant_input_bound_uses_python_len() {
        let mut f = Fold::new(Vec::new(), "src");
        f.input_chars = 8;
        f.drop_thinking = false;
        let cmd = format!("{E}{E}{E}{E}abc"); // py 7, utf16 11
        let mut d = serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [
                {"type": "tool_use", "name": "Bash", "id": "t9", "input": {"command": cmd.clone()}},
            ]},
        });
        f.assistant(&mut d, 0);
        let got = get(&d["message"]["content"][0], "input").and_then(|i| get_str(i, "command")).unwrap_or("");
        assert_eq!(got, cmd, "keeps an input of scalar len 7 at input_chars 8; UTF-16 len would fold it");
        assert!(f.stats.is_empty(), "records no input stat for this record");
    }

    #[test]
    fn assistant_input_emit_uses_python_len() {
        let mut f = Fold::new(Vec::new(), "src");
        f.input_chars = 5;
        f.drop_thinking = false;
        let mut d = serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [
                {"type": "tool_use", "name": "Bash", "id": "t2", "input": {"command": format!("echo {E}{E}{E}")}},
            ]},
        });
        f.assistant(&mut d, 0);
        let got = get(&d["message"]["content"][0], "input").and_then(|i| get_str(i, "command")).unwrap_or("");
        assert_eq!(
            got,
            format!(": \"{MARK}Bash command, 8 chars | cv cat --input src t2]\""),
            "emits 8 (scalar len of \"echo 😀😀😀\"); UTF-16 len would emit 11"
        );
    }

    #[test]
    fn prod_panic_audit2_opening_utf8_heading_no_panic() {
        let (kept, end, ftns) = opening("# ééééééééé\nbody", false);
        assert!(!ftns);
        assert_eq!(end, 2);
        assert_eq!(kept, "# ééééééééé\nbody");
    }

    #[test]
    fn wave6_symlink_reads_fail_closed() {
        let dir = std::env::temp_dir().join(format!("fleetd-seats-fold-w6-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. resumable must refuse a symlinked session file.
        let real_sess = dir.join("real-session.jsonl");
        std::fs::write(
            &real_sess,
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":100}}}\n",
        )
        .unwrap();
        let link_sess = dir.join("link-session.jsonl");
        std::os::unix::fs::symlink(&real_sess, &link_sess).unwrap();
        assert!(
            resumable(real_sess.to_str().unwrap(), 65_536, 200_000.0).is_ok(),
            "regular session file must be readable"
        );
        assert!(
            resumable(link_sess.to_str().unwrap(), 65_536, 200_000.0).is_err(),
            "resumable must refuse a symlinked session file"
        );

        // 2. powercompact_hooks_installed must refuse a symlinked settings.json.
        let hooks_json = serde_json::json!({
            "hooks": {
                "PreCompact": [{"hooks": [{"command": "/usr/local/bin/fleet-hook"}]}],
                "SessionStart": [{"matcher": "compact", "hooks": [{"command": "/usr/local/bin/fleet-hook"}]}]
            }
        })
        .to_string();
        let reg_home = dir.join("reg-home");
        let sym_home = dir.join("sym-home");
        std::fs::create_dir_all(&reg_home).unwrap();
        std::fs::create_dir_all(&sym_home).unwrap();
        std::fs::write(reg_home.join("settings.json"), &hooks_json).unwrap();
        std::os::unix::fs::symlink(reg_home.join("settings.json"), sym_home.join("settings.json")).unwrap();
        assert!(
            powercompact_hooks_installed(Some(reg_home.to_str().unwrap())),
            "regular settings.json with fleet hooks must return true"
        );
        assert!(
            !powercompact_hooks_installed(Some(sym_home.to_str().unwrap())),
            "powercompact_hooks_installed must refuse a symlinked settings.json"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
