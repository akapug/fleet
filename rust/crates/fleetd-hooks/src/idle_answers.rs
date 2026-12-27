//! Positive proof only:
//! - A person's prompt or a passive turn on a chat row is NEVER counted and resets the streak.
//! - Any tool call (`PreToolUse` / `PostToolUse` / `PostToolUseFailure` or a `tool_use` block in
//!   the turn's transcript segment) resets the streak.
//! - No wake of its own: timer/watch stops never block; their warning rides `UserPromptSubmit`
//!   beside the next check prompt. Harness `/goal` checks never fire `UserPromptSubmit` (Claude
//!   Code runs `/goal` as a Stop hook that continues the turn on `Stop hook feedback:`), so the
//!   warning rides `Stop` ONCE on the N-th unmet `/goal` check when `/goal` is already continuing.
//! - Programs without our hooks never invoke this tracker and read as unknown.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde_json::{Map, Value};

/// Catalogued setting: consecutive no-tool-call answers to checks before warning once (0 = off).
pub const KEY: &str = "hooks.idle_answers_max";
const DEFAULT_MAX: usize = 3;
const MAX_SESSIONS: usize = 4096;
const STOP_TAIL_BYTES: u64 = 256 << 10;

#[derive(Default, Clone, Copy)]
struct SessionState {
    consecutive: usize,
    told: bool,
    open_check: bool,
    saw_tool: bool,
    streak_id: u64,
    touched: u64,
}

fleetd_infra::heap_size!(SessionState;);

#[derive(Default)]
struct Inner {
    tick: u64,
    sessions: BTreeMap<String, SessionState>,
}

/// Process-local bounded tracker of consecutive idle check answers per main session.
#[derive(Default)]
pub(crate) struct IdleAnswers {
    inner: Mutex<Inner>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PromptKind {
    Check,
    Other,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StopAction {
    None,
    Warn(String),
    Halt(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopTurnKind {
    GoalCheck,
    TimerOrWatch,
    Other,
}

struct StopScan {
    kind: StopTurnKind,
    tool_uses: usize,
}

fn hold<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn max_answers(settings: &BTreeMap<String, Value>) -> usize {
    let raw = settings
        .get(KEY)
        .filter(|v| !v.is_null())
        .or_else(|| crate::facts::catalog_default(KEY))
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)))
        .unwrap_or(DEFAULT_MAX as i64);
    usize::try_from(raw.max(0)).unwrap_or(DEFAULT_MAX)
}

/// The one self-runnable command that ends a seat's running `/goal` and rests it cleanly:
/// `fleet seat close` is permitted on self (`may_act_on_seat`), records the rest + session for
/// `fleet seat resume`, stops wakes/timers, and closes the pane so `/goal` stops firing (`--force`
/// is needed because the seat invokes it mid-turn). `fleet seat type` prepends `[from <seat>]` and
/// cannot run `/goal clear`, and `fleet seat rest` leaves the pane and `/goal` running.
pub(crate) fn end_command(seat: Option<&str>) -> String {
    match seat.filter(|s| !s.is_empty()) {
        Some(s) => format!("fleet seat close {s} --because \"waiting\" --force"),
        None => "fleet seat close <your-seat> --because \"waiting\" --force".to_string(),
    }
}

fn agent_line(count: usize, seat: Option<&str>) -> String {
    let cmd = end_command(seat);
    format!(
        "You have answered {count} checks without doing anything. Work now, or end your goal with `{cmd}` and rest."
    )
}

fn halt_reason(count: usize, seat: Option<&str>) -> String {
    let cmd = end_command(seat);
    format!(
        "Paused after {count} checks without doing anything; end your goal with `{cmd}` or send a message to continue."
    )
}

fn session_id(payload: &Map<String, Value>) -> Option<&str> {
    payload.get("session_id").and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

fn contains_chat_row(text: &str) -> bool {
    let lead = text.trim_start();
    if lead.starts_with("[fleet chat")
        || lead.starts_with("[fab chat")
        || lead.starts_with("[from ")
        || lead.starts_with("[ghost tip]")
        || lead.starts_with("Rows addressed to you from ")
    {
        return true;
    }
    text.lines()
        .map(str::trim)
        .any(|line| (line.contains("[fleet chat") || line.contains("[fab chat")) && line.contains('→'))
}

fn is_subagent_handback(text: &str) -> bool {
    let lead = text.trim_start();
    lead.starts_with("<agent-message")
        || lead.starts_with("<cross-session-message")
        || (text.contains("<summary>Agent \"")
            && (text.contains("\" finished</summary>") || text.contains("\" completed</summary>")))
}

// Unlike settle's beacon_timeout_rows, any Monitor can expire, including one without a summary.
fn is_expired_watch(body: &str) -> bool {
    if body.contains("<task-notification>") || body.contains("<summary>Agent ") {
        return false;
    }
    if let Some((_, event)) = body.split_once("<event>") {
        return !body.contains("<result>") && event.trim().strip_suffix("</event>").is_some_and(|text| {
            let text = text.trim();
            text.starts_with("[Monitor expired after ") && text.ends_with(']') && !text.contains("</event>")
        });
    }
    let Some((header, result)) = body.split_once("<result>") else { return false };
    let Some((_, summary)) = header.split_once("<summary>Background command \"") else { return false };
    let Some((command, _)) = summary.split_once("\" completed (exit code 0)</summary>") else { return false };
    let mut words = command.split_whitespace();
    matches!(words.next(), Some("fleet" | "fab")) && words.next() == Some("chat") && words.next() == Some("wait")
        && result.trim() == "</result>"
}

fn is_goal_checkin(body: &str, tail: &str) -> bool {
    if body.contains("<task-notification>") || body.contains("<event>") || body.contains("<result>") {
        return false;
    }
    let summary = body.trim();
    if !summary.starts_with("<summary>Goal check-in:") || !summary.ends_with("</summary>") {
        return false;
    }
    let rest = tail.trim();
    rest.is_empty() || (rest.starts_with("<system-reminder>") && rest.ends_with("</system-reminder>"))
}

// A typed message or a notification decides the turn before any generic system/timer fallback.
fn watch_turn(doc: &Map<String, Value>, text: &str) -> Option<bool> {
    if doc.get("promptSource").and_then(Value::as_str) == Some("typed")
        || doc.get("origin").and_then(|o| o.get("kind")).and_then(Value::as_str) == Some("human")
        || contains_chat_row(text) || is_subagent_handback(text)
    {
        return Some(false);
    }
    let rest = text.trim().strip_prefix("<task-notification>")?;
    let Some((body, tail)) = rest.split_once("</task-notification>") else {
        return Some(false);
    };
    Some((tail.trim().is_empty() && is_expired_watch(body)) || is_goal_checkin(body, tail))
}

fn classify_prompt(payload: &Map<String, Value>, prompt: &str, now: f64) -> PromptKind {
    if watch_turn(payload, prompt).unwrap_or_else(|| {
        crate::prompt_hold::fired_by_schedule(payload, now)
            || matches!(payload.get("turnOrigin").and_then(Value::as_str), Some("cron" | "scheduled"))
            || (payload.get("promptSource").and_then(Value::as_str) == Some("system")
                && payload.get("wakeupSource").and_then(Value::as_str) == Some("schedule_wakeup"))
    }) {
        PromptKind::Check
    } else {
        PromptKind::Other
    }
}

fn is_tool_result_only(content: Option<&Value>) -> bool {
    content
        .and_then(Value::as_array)
        .is_some_and(|blocks| !blocks.is_empty() && blocks.iter().all(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")))
}

fn user_text(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(s) => Some(s.clone()),
        Value::Array(blocks) => {
            let mut out = Vec::new();
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(t) = b.get("text").and_then(Value::as_str) {
                        out.push(t);
                    }
                }
            }
            (!out.is_empty()).then(|| out.join("\n"))
        }
        _ => None,
    }
}

fn parse_stop_segment(session: &str, raw: &[u8], truncated: bool) -> Option<StopScan> {
    let (begin, end) = crate::transcript_tail::complete_line_bounds(raw, truncated);
    let lines = std::str::from_utf8(&raw[begin..end]).ok()?;
    let mut tool_uses = 0usize;
    let mut saw_unmet_goal = false;
    let mut saw_met_goal = false;

    for line in lines.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(trimmed) else { continue };
        if doc.get("isSidechain").is_some_and(crate::facts::truthy) {
            continue;
        }
        if let Some(sid) = doc.get("sessionId").and_then(Value::as_str) {
            if sid != session {
                continue;
            }
        }
        match doc.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                if let Some(blocks) = doc.get("message").and_then(|m| m.get("content")).and_then(Value::as_array) {
                    tool_uses += blocks.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use")).count();
                }
            }
            Some("attachment") => {
                if let Some(att) = doc.get("attachment").and_then(Value::as_object) {
                    if att.get("type").and_then(Value::as_str) == Some("goal_status") {
                        if att.get("met").and_then(Value::as_bool) == Some(true) {
                            saw_met_goal = true;
                        } else {
                            saw_unmet_goal = true;
                        }
                    }
                }
            }
            Some("user") => {
                let content = doc.get("message").and_then(|m| m.get("content"));
                if doc.contains_key("toolUseResult") || is_tool_result_only(content) {
                    continue;
                }
                let is_meta = doc.get("isMeta").and_then(Value::as_bool) == Some(true);
                let text = user_text(content).unwrap_or_default();
                let kind = if is_meta && text.starts_with("Stop hook feedback:\n") {
                    if saw_unmet_goal && !saw_met_goal {
                        StopTurnKind::GoalCheck
                    } else {
                        StopTurnKind::Other
                    }
                } else if watch_turn(&doc, &text).unwrap_or_else(|| {
                    is_meta && (doc.get("promptSource").and_then(Value::as_str) == Some("system")
                        || doc.get("wakeupSource").and_then(Value::as_str) == Some("schedule_wakeup"))
                }) {
                    StopTurnKind::TimerOrWatch
                } else {
                    StopTurnKind::Other
                };
                return Some(StopScan { kind, tool_uses });
            }
            _ => {}
        }
    }
    None
}

fn inspect_stop_turn(payload: &Map<String, Value>, settings: &BTreeMap<String, Value>) -> Option<StopScan> {
    let session = session_id(payload)?;
    let path = payload.get("transcript_path").and_then(Value::as_str).filter(|p| !p.is_empty())?;
    let path = Path::new(path);
    if let Some(warm) = crate::transcript_tail::read_warm_suffix(path, settings) {
        let full = warm.as_slice();
        let take = full.len().min(STOP_TAIL_BYTES as usize);
        let skip = full.len() - take;
        let truncated = warm.file_start.saturating_add(skip as u64) > 0;
        if let Some(scan) = parse_stop_segment(session, &full[skip..], truncated) {
            return Some(scan);
        }
    }
    let tail = crate::transcript_tail::read_tail(path, STOP_TAIL_BYTES, settings).ok()?;
    parse_stop_segment(session, tail.as_slice(), tail.truncated)
}

#[allow(clippy::too_many_arguments)]
fn notify_lead(
    global: &Path,
    state_root: &Path,
    chat_dir: &Path,
    settings: &BTreeMap<String, Value>,
    seat: &str,
    session: &str,
    streak_id: u64,
    count: usize,
    now: f64,
) {
    let register = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats"))
        .with_global_dir(global.to_path_buf());
    let record = register.get_map(seat).ok().flatten().unwrap_or_default();
    let Some(lead) = fleetd_seats::lead::candidates(
        global,
        Some(chat_dir),
        &record,
        &|k| settings.get(k).cloned(),
        now,
    )
    .into_iter()
    .find(|cand| !cand.eq_ignore_ascii_case(seat))
    else {
        return;
    };
    let store = fleetd_chat::store::resolve_chat_store(global, Some((chat_dir, state_root)));
    let seed = fleetd_chat::agreement::load_machine_seed(&store).ok().flatten();
    let Ok(lane) = store.resolve_dm_target(&fleetd_chat::store::dm_room(&lead)) else {
        return;
    };
    let cmd = end_command(Some(seat));
    let text = format!(
        "[FYI] {seat} answered {count} checks in a row without doing anything; told once to work or end its goal with `{cmd}` and rest."
    );
    let addressed = fleetd_chat::store::address_dm_text(&lead, &text);
    let key = format!("idle-answers:{seat}:{session}:{streak_id}");
    let _ = fleetd_chat::post::machine_row(&store, &lane, "seat-events", &addressed, seed.as_ref(), Some(&key));
}

impl IdleAnswers {
    pub(crate) fn census(&self) -> fleetd_infra::heap::Reading {
        fleetd_infra::heap::Reading::new("hooks.idle_answers.sessions", "idle_answers.rs:IdleAnswers::inner", "MAX_SESSIONS (4096)")
            .bound(MAX_SESSIONS)
            .read(&self.inner, |r, s| r.of(s.sessions.len(), &s.sessions))
    }

    fn touch<'a>(inner: &'a mut Inner, sid: &str) -> &'a mut SessionState {
        inner.tick = inner.tick.wrapping_add(1);
        let tick = inner.tick;
        if !inner.sessions.contains_key(sid) && inner.sessions.len() >= MAX_SESSIONS {
            if let Some(oldest) = inner.sessions.iter().min_by_key(|(_, s)| s.touched).map(|(k, _)| k.clone()) {
                inner.sessions.remove(&oldest);
            }
        }
        let entry = inner.sessions.entry(sid.to_owned()).or_default();
        entry.touched = tick;
        entry
    }

    /// Any main-session tool call resets the idle-answers streak immediately.
    pub(crate) fn on_tool(&self, payload: &Map<String, Value>) {
        if crate::history::stamped_machine(payload) {
            return;
        }
        let Some(sid) = session_id(payload) else { return };
        let mut inner = hold(&self.inner);
        let st = Self::touch(&mut inner, sid);
        st.consecutive = 0;
        st.told = false;
        st.saw_tool = true;
    }

    /// Handle `UserPromptSubmit`: reset on person/agent/chat prompts, or mark a check prompt open
    /// and deliver the warning ONCE when `consecutive >= max`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on_prompt(
        &self,
        global: &Path,
        state_root: &Path,
        chat_dir: &Path,
        settings: &BTreeMap<String, Value>,
        payload: &Map<String, Value>,
        seat: Option<&str>,
        prompt: &str,
        now: f64,
    ) -> Option<String> {
        if crate::history::stamped_machine(payload) {
            return None;
        }
        let sid = session_id(payload)?;
        let max = max_answers(settings);
        let kind = classify_prompt(payload, prompt, now);
        let warn = {
            let mut inner = hold(&self.inner);
            let st = Self::touch(&mut inner, sid);
            st.saw_tool = false;
            match kind {
                PromptKind::Other => {
                    st.consecutive = 0;
                    st.told = false;
                    st.open_check = false;
                    None
                }
                PromptKind::Check => {
                    st.open_check = true;
                    if max > 0 && st.consecutive >= max && !st.told {
                        st.told = true;
                        Some((st.consecutive, st.streak_id))
                    } else {
                        None
                    }
                }
            }
        };
        let (count, streak_id) = warn?;
        if let Some(seat_name) = seat.filter(|s| !s.is_empty()) {
            notify_lead(global, state_root, chat_dir, settings, seat_name, sid, streak_id, count, now);
        }
        Some(agent_line(count, seat))
    }

    /// Handle `Stop`: count consecutive no-tool-call answers to checks even when another Stop
    /// guard already refused this Stop (`can_block == false`); reset on tools or non-check turns.
    /// When `can_block == true` on a harness `/goal` check, reaching `max` for the first time in a
    /// streak warns ONCE and notifies the lead ONCE; answering again with zero tool calls after
    /// already being told returns `StopAction::Halt` (`{"continue": false, "stopReason": ...}`) so
    /// Claude Code halts the `/goal` loop without another model request or lead DM.
    /// Timer/watch stops always return `StopAction::None` so they never add a wake of their own.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on_stop(
        &self,
        global: &Path,
        state_root: &Path,
        chat_dir: &Path,
        settings: &BTreeMap<String, Value>,
        payload: &Map<String, Value>,
        seat: Option<&str>,
        now: f64,
        can_block: bool,
    ) -> StopAction {
        if crate::history::stamped_machine(payload) {
            return StopAction::None;
        }
        let Some(sid) = session_id(payload) else { return StopAction::None };
        let max = max_answers(settings);
        let scan = inspect_stop_turn(payload, settings);
        enum Outcome { None, Warn(usize, u64), Halt(usize) }
        let outcome = {
            let mut inner = hold(&self.inner);
            let st = Self::touch(&mut inner, sid);
            let saw_tool = std::mem::replace(&mut st.saw_tool, false);
            let open_check = std::mem::replace(&mut st.open_check, false);
            let (kind, tool_uses) = match scan {
                Some(s) => (s.kind, s.tool_uses),
                None if open_check => (StopTurnKind::TimerOrWatch, 0),
                None => (StopTurnKind::Other, 0),
            };
            if saw_tool || tool_uses > 0 {
                st.consecutive = 0;
                st.told = false;
                Outcome::None
            } else {
                match kind {
                    StopTurnKind::Other => {
                        st.consecutive = 0;
                        st.told = false;
                        Outcome::None
                    }
                    StopTurnKind::TimerOrWatch => {
                        if st.consecutive == 0 {
                            st.streak_id = st.streak_id.wrapping_add(1);
                        }
                        st.consecutive = st.consecutive.saturating_add(1);
                        Outcome::None // never block a timer/watch stop: no wake of our own
                    }
                    StopTurnKind::GoalCheck => {
                        if st.consecutive == 0 {
                            st.streak_id = st.streak_id.wrapping_add(1);
                        }
                        st.consecutive = st.consecutive.saturating_add(1);
                        if max > 0 && st.consecutive >= max && can_block {
                            if !st.told {
                                st.told = true;
                                Outcome::Warn(st.consecutive, st.streak_id)
                            } else {
                                Outcome::Halt(st.consecutive)
                            }
                        } else {
                            Outcome::None
                        }
                    }
                }
            }
        };
        match outcome {
            Outcome::None => StopAction::None,
            Outcome::Warn(count, streak_id) => {
                if let Some(seat_name) = seat.filter(|s| !s.is_empty()) {
                    notify_lead(global, state_root, chat_dir, settings, seat_name, sid, streak_id, count, now);
                }
                StopAction::Warn(agent_line(count, seat))
            }
            Outcome::Halt(count) => StopAction::Halt(halt_reason(count, seat)),
        }
    }
}
